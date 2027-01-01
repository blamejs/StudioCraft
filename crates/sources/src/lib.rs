//! StudioCraft's built-in sources and filters.
//!
//! | Id | What it shows or plays |
//! |---|---|
//! | `color` | a solid color of a size |
//! | `image` | a picture file |
//! | `text` | text in an installed font, with an outline and a background |
//! | `media` | a video or audio file, played through ffmpeg |
//! | `display_capture` | a display |
//! | `window_capture` | one program window |
//! | `staged_windows` | one of up to six windows or displays captured at once, swapped by `present.*` commands (Windows and macOS) |
//! | `camera` | a video capture device, such as a webcam or a capture card |
//! | `audio_input` | a microphone or line input |
//! | `audio_output` | what a speaker or headphone device plays (Windows) |
//! | `app_audio` | what one application plays (Windows 11, Windows Server 2022 and Linux with PipeWire) |
//! | `captions` | the live captions of the program audio, from the studio's [`CaptionBoard`] |
//!
//! Filters: `gain`, `noise_gate`, `compressor`, `limiter`, `equalizer` (audio), `color_correction`,
//! `chroma_key`, `color_key`, `crop_pad`, `sharpen`, `image_mask`, `scroll`, `apply_lut` (video).

mod app_audio;
mod audio;
mod camera;
pub mod captions;
mod capture;
mod color;
mod drift;
pub mod filters;
mod image;
mod media;
mod staged;
mod text;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use studiocraft_media::Tick;
use studiocraft_media::audio::{BLOCK_FRAMES, MAX_ADJUST_FRAMES, MAX_RATIO_OFFSET, PooledBlock, Reblocker, SAMPLE_RATE};
use studiocraft_media::clock::MasterClock;
use studiocraft_model::Settings;
use studiocraft_platform::PlatformError;
use studiocraft_plugin::{AUDIO_QUEUE_BLOCKS, AudioOut, PluginError, Registry};

pub use app_audio::AppAudioSource;
pub use audio::{AudioInput, AudioOutput};
pub use camera::CameraSource;
pub use captions::{CaptionBoard, CaptionsSource};
pub use capture::{DisplayCapture, WindowCapture};
pub use color::ColorSource;
pub use image::ImageSource;
pub use media::MediaSource;
pub use staged::StagedWindows;
pub use text::TextSource;

/// The ffmpeg location from Settings › Output (empty: search for it), shared with the sources
/// that run ffmpeg.
pub type FfmpegSetting = Arc<RwLock<String>>;

/// `e` as the error of a source that cannot start. The values of its text stay apart from it.
fn unavailable(e: PlatformError) -> PluginError {
    match e {
        PlatformError::Message(m) => PluginError::Message(m),
        e => PluginError::Unavailable(e.into()),
    }
}

/// `e` as the error of a source that stopped working, like [`unavailable`].
fn stopped(e: PlatformError) -> PluginError {
    match e {
        PlatformError::Message(m) => PluginError::Message(m),
        e => PluginError::Failed(e.to_string()),
    }
}

/// Register every built-in source and filter. The Live Captions sources draw the text on `captions`.
pub fn register_all(reg: &mut Registry, ffmpeg: &FfmpegSetting, captions: &Arc<CaptionBoard>) -> Result<(), PluginError> {
    reg.register_source(Arc::new(ColorSource))?;
    reg.register_source(Arc::new(ImageSource))?;
    reg.register_source(Arc::new(TextSource))?;
    reg.register_source(Arc::new(MediaSource::new(Arc::clone(ffmpeg))))?;
    reg.register_source(Arc::new(DisplayCapture))?;
    reg.register_source(Arc::new(WindowCapture))?;
    // Elsewhere the system picker chooses each captured window, so there is no window list to stage from.
    if cfg!(any(windows, target_os = "macos")) {
        reg.register_source(Arc::new(StagedWindows))?;
    }
    reg.register_source(Arc::new(CameraSource))?;
    reg.register_source(Arc::new(AudioInput))?;
    reg.register_source(Arc::new(AudioOutput))?;
    reg.register_source(Arc::new(AppAudioSource::new(craft_app_audio::Discovery::system())))?;
    reg.register_source(Arc::new(CaptionsSource::new(Arc::clone(captions))))?;
    reg.register_filter(Arc::new(filters::Gain))?;
    reg.register_filter(Arc::new(filters::NoiseGate))?;
    reg.register_filter(Arc::new(filters::Compressor))?;
    reg.register_filter(Arc::new(filters::Limiter))?;
    reg.register_filter(Arc::new(filters::Equalizer))?;
    reg.register_filter(Arc::new(filters::ColorCorrection))?;
    reg.register_filter(Arc::new(filters::ChromaKey))?;
    reg.register_filter(Arc::new(filters::CropPad))?;
    reg.register_filter(Arc::new(filters::Sharpen))?;
    reg.register_filter(Arc::new(filters::ColorKey))?;
    reg.register_filter(Arc::new(filters::ImageMask))?;
    reg.register_filter(Arc::new(filters::Scroll))?;
    reg.register_filter(Arc::new(filters::ApplyLut))?;
    Ok(())
}

/// A whole-number setting as `u32`, clamped to `min..=max`.
pub(crate) fn uint(s: &Settings, key: &str, default: u32, min: u32, max: u32) -> u32 {
    s.i64(key).map_or(default, |v| u32::try_from(v.clamp(i64::from(min), i64::from(max))).unwrap_or(default))
}

/// A feed's counters, shared with the source that reports them.
#[derive(Debug, Default)]
pub struct FeedStats {
    /// Blocks dropped because one call completed more than [`AUDIO_QUEUE_BLOCKS`].
    pub dropped: AtomicU64,
    /// Blocks made past the block pool's capacity because every block it keeps was in use. The
    /// blocks the pool makes while it fills up to its capacity are not counted.
    pub pool_exhausted: AtomicU64,
    /// Short runs of frames dropped at a quiet point because the device runs more than
    /// [`MAX_RATIO_OFFSET`] fast for the feed's ratio to follow.
    pub drift_drops: AtomicU64,
    /// Short runs of frames inserted at a quiet point because the device runs more than
    /// [`MAX_RATIO_OFFSET`] slow for the feed's ratio to follow.
    pub drift_inserts: AtomicU64,
    /// Milliseconds for which the device has kept up a pace past the ratio's limit, less those since
    /// in which its pace was back within the limit: below 0 for a fast device and above 0 for a slow
    /// one, and at most 90,000 either way. A device that loses or gains some audio once passes the
    /// limit only for as long as the ratio needs to make up for it.
    pub drift_held_ms: AtomicI64,
}

/// The queue depth, in blocks, that a feed keeping in step holds on average: halfway between an
/// empty queue and the four blocks the mixer keeps.
const DRIFT_TARGET_BLOCKS: f64 = 2.5;
/// A queue deeper than this means the mixer is not reading the source, and the feed keeps its ratio.
const DRIFT_UNREAD_BLOCKS: usize = 8;
/// Seconds over which the measured queue depth is averaged.
const DRIFT_SMOOTHING_SECONDS: f64 = 2.0;
/// Ratio change per block of queue error.
const DRIFT_GAIN: f64 = 8.5e-4;
/// Ratio change per second per block of queue error.
const DRIFT_INTEGRAL_GAIN: f64 = 8.5e-6;
/// The fastest the ratio moves: 20 parts per million per second.
const DRIFT_SLEW_PER_SECOND: f64 = 20e-6;
/// The longest gap between two pushes that counts in full.
const DRIFT_MAX_STEP_SECONDS: f64 = 1.0;
/// How far, in blocks, the queue depth a push measures may stray from [`DRIFT_TARGET_BLOCKS`] for a
/// device past the ratio's limit before the feed drops or inserts a run of frames.
const DRIFT_ADJUST_BAND: f64 = 0.5;
/// How far, in blocks, the smoothed pace may move beyond where it would have been with the ratio
/// at its limit all along: the most a [`LimitWatch`] counts.
const DRIFT_BEYOND_MOST_BLOCKS: f64 = 0.4;
/// How far, in blocks, the smoothed pace must move beyond the pace at the limit before the device
/// counts as running past the limit.
const DRIFT_PAST_LIMIT_BLOCKS: f64 = 0.2;
/// How far, in blocks, the smoothed pace must stay beyond the pace at the limit for the device to
/// count as keeping up a pace past it. The pace of a device past the limit stays at
/// [`DRIFT_BEYOND_MOST_BLOCKS`], and that of a device within the limit falls from there after a loss
/// or gain of audio.
const DRIFT_HELD_BLOCKS: f64 = 0.3;
/// The most seconds a device counts as keeping up a pace past the limit: half a minute more than
/// its notice needs, so late callbacks do not hold the notice back.
const DRIFT_HELD_MOST_SECONDS: f64 = 90.0;
/// Seconds after the measurement starts before the feed checks for a device past the limit, for
/// the smoothed pace to settle.
const DRIFT_SETTLE_SECONDS: f64 = 2.0 * DRIFT_SMOOTHING_SECONDS;

/// Finds a device that runs further off than one of the ratio's limits: one whose blocks gain on
/// the mixer's pace, or fall behind it, even when counted as if the ratio had been at that limit
/// all along. A device within the limit moves that way only while the ratio is still on its way
/// there.
#[derive(Debug, Default)]
struct LimitWatch {
    /// How far, in blocks, the smoothed sum of the frames the limit would have moved trails their
    /// sum, so that it is smoothed as the pace is.
    lag: f64,
    /// How far, in blocks, the smoothed pace has moved beyond the pace at the limit, counted from
    /// the nearest point since, and at most [`DRIFT_BEYOND_MOST_BLOCKS`].
    beyond: f64,
}

impl LimitWatch {
    /// Count a step in which the smoothed pace moved `change` blocks away from the mixer's, the
    /// limit would have moved it back `back` blocks more than the ratio did, and the smoothing took
    /// `share` of the way to the new pace. While not `counting`, only the smoothing is followed.
    fn step(&mut self, change: f64, back: f64, share: f64, counting: bool) {
        let smoothed = share * (self.lag + back);
        self.lag += back - smoothed;
        if counting {
            self.beyond = (self.beyond + change - smoothed).clamp(0.0, DRIFT_BEYOND_MOST_BLOCKS);
        }
    }

    /// The device runs past this watch's limit.
    fn past(&self) -> bool {
        self.beyond >= DRIFT_PAST_LIMIT_BLOCKS
    }

    /// The device keeps up a pace past this watch's limit.
    fn holds(&self) -> bool {
        self.beyond >= DRIFT_HELD_BLOCKS
    }
}

/// Keeps a feed's queue for the mixer at [`DRIFT_TARGET_BLOCKS`] by nudging its reblocker's ratio,
/// for a device whose clock runs a little fast or slow against the mix.
#[derive(Debug, Default)]
struct DriftLoop {
    /// The smoothed queue depth in blocks, and the time of the push that measured it. `None` until
    /// the mixer reads the queue, and again after it stops.
    measured: Option<(f64, Tick)>,
    /// When the measurement started.
    since: Tick,
    /// The blocks the reblocker made since the measurement started, not counting the runs it
    /// dropped or inserted, less the blocks the mixer reads at the mix rate in the same time: how
    /// far the device's clock and the ratio have moved the queue, whatever the mixer did with it.
    /// It does not depend on when the mixer reads, and keeps counting while the mixer drops blocks
    /// from a full queue or finds an empty one.
    pace: f64,
    /// [`DriftLoop::pace`] smoothed as the depth is.
    smoothed_pace: f64,
    integral: f64,
    /// A device faster than the lower limit: the queue grows deeper.
    fast: LimitWatch,
    /// A device slower than the upper limit: the queue grows shallower.
    slow: LimitWatch,
    /// -1 for a device found to run past the limit fast, 1 for one past it slow, and 0 otherwise.
    /// It is set when a watch finds the device past its limit, and cleared when that watch's
    /// pace comes back to the pace at the limit.
    past_limit: i32,
    /// Seconds for which a watch [`LimitWatch::holds`], less the seconds measured since in which its
    /// pace was back at the limit or the other watch held: below 0 for the fast watch and above 0
    /// for the slow one, and at most [`DRIFT_HELD_MOST_SECONDS`] either way. Callbacks that arrive
    /// late take a few seconds off it. A measurement that starts again keeps it.
    held: f64,
}

impl DriftLoop {
    /// Blocks to add (positive) or take away (negative) before the first measurement is used, to
    /// start the queue at the target.
    fn start(level: f64) -> i64 {
        let off = DRIFT_TARGET_BLOCKS - level;
        if off.abs() > 0.5 { off.round() as i64 } else { 0 }
    }

    /// The ratio after a push that measured `level` blocks on average at `now` and made `made`
    /// blocks, not counting runs, from `ratio`.
    fn update(&mut self, level: f64, made: f64, now: Tick, ratio: f64) -> f64 {
        let Some((before, at)) = self.measured else {
            self.measured = Some((level, now));
            (self.since, self.fast, self.slow, self.past_limit) = (now, LimitWatch::default(), LimitWatch::default(), 0);
            (self.pace, self.smoothed_pace) = (0.0, 0.0);
            return ratio;
        };
        self.pace += made;
        let dt = now.saturating_sub(at).seconds();
        if dt <= 0.0 {
            return ratio;
        }
        let dt = dt.min(DRIFT_MAX_STEP_SECONDS);
        let share = (dt / DRIFT_SMOOTHING_SECONDS).min(1.0);
        let smoothed = before + (level - before) * share;
        self.measured = Some((smoothed, now));
        // The blocks the mixer reads in `dt`. At its lower limit the ratio would have made
        // `MAX_RATIO_OFFSET + (ratio - 1)` of them fewer than it did, and at its upper limit
        // `MAX_RATIO_OFFSET - (ratio - 1)` more.
        let blocks = f64::from(SAMPLE_RATE) / BLOCK_FRAMES as f64 * dt;
        self.pace -= blocks;
        let pace_before = self.smoothed_pace;
        self.smoothed_pace += (self.pace - pace_before) * share;
        let (change, offset) = (self.smoothed_pace - pace_before, ratio - 1.0);
        let counting = now.saturating_sub(self.since).seconds() >= DRIFT_SETTLE_SECONDS;
        self.fast.step(change, blocks * (MAX_RATIO_OFFSET + offset), share, counting);
        self.slow.step(-change, blocks * (MAX_RATIO_OFFSET - offset), share, counting);
        self.past_limit = if self.fast.past() {
            -1
        } else if self.slow.past() {
            1
        } else if (self.past_limit < 0 && self.fast.beyond <= 0.0) || (self.past_limit > 0 && self.slow.beyond <= 0.0) {
            0
        } else {
            self.past_limit
        };
        if counting {
            // While the pace is on its way up to where a watch holds, as after a pause, or on its way
            // down from there, the time stands still.
            let on_the_way = if self.held < 0.0 { self.fast.beyond > 0.0 } else { self.slow.beyond > 0.0 };
            let step = if self.fast.holds() {
                -dt
            } else if self.slow.holds() {
                dt
            } else if on_the_way {
                0.0
            } else {
                -self.held.clamp(-dt, dt)
            };
            self.held = (self.held + step).clamp(-DRIFT_HELD_MOST_SECONDS, DRIFT_HELD_MOST_SECONDS);
        }
        let error = DRIFT_TARGET_BLOCKS - smoothed;
        self.integral = (self.integral + DRIFT_INTEGRAL_GAIN * error * dt).clamp(-MAX_RATIO_OFFSET, MAX_RATIO_OFFSET);
        // A device past the limit needs the ratio at that limit for as long as it stays past it. The
        // ratio still moves there at the slew limit, since a device that loses or gains a few
        // milliseconds of audio at once also counts as past it for a few seconds.
        let wanted = match self.past_limit {
            0 => DRIFT_GAIN * error + self.integral,
            past => f64::from(past) * MAX_RATIO_OFFSET,
        };
        let wanted = 1.0 + wanted.clamp(-MAX_RATIO_OFFSET, MAX_RATIO_OFFSET);
        let slew = DRIFT_SLEW_PER_SECOND * dt;
        ratio + (wanted - ratio).clamp(-slew, slew)
    }
}

/// Device samples to pipeline blocks. The last block a callback completes is stamped with the
/// clock, and each earlier one a block's duration before the one after it. After the block pool
/// has warmed up, a push does not allocate.
pub struct AudioFeed {
    reblocker: Reblocker,
    audio: Arc<AudioOut>,
    clock: MasterClock,
    /// The blocks of one callback, at most [`AUDIO_QUEUE_BLOCKS`]: the newest ones.
    pending: VecDeque<PooledBlock>,
    stats: Arc<FeedStats>,
    /// Set by [`AudioFeed::keep_in_step`].
    drift: Option<DriftLoop>,
}

impl AudioFeed {
    /// A feed of interleaved samples at `rate` with `channels` channels into `audio`.
    pub fn new(rate: u32, channels: usize, audio: Arc<AudioOut>, clock: MasterClock) -> Self {
        Self {
            reblocker: Reblocker::new(rate, channels),
            audio,
            clock,
            pending: VecDeque::with_capacity(AUDIO_QUEUE_BLOCKS),
            stats: Arc::default(),
            drift: None,
        }
    }

    /// Keep the feed in step with the mixer, for a device that runs on its own clock. While the
    /// mixer reads the queue, the feed keeps 2.5 blocks waiting on average. When the mixer starts
    /// reading, the feed adds silent blocks or drops the oldest ones to start there. After that it
    /// makes up to 0.1% more or fewer frames from the device's samples, and changes that amount by
    /// at most 20 parts per million per second. A device counts as past that limit once the blocks
    /// the feed made from it, not counting runs, have gained on or fallen behind the mixer's pace
    /// by 0.2 blocks more than they would have with the ratio at the limit all along, checked from
    /// 4 seconds after the mixer starts reading. That count does not depend on when the mixer
    /// reads or on the blocks it drops from a full queue. A device that loses or gains that much
    /// audio at once counts too, for a few seconds. For such a device the ratio moves
    /// to its limit at the same 20 parts per million per second, and while the queue a push measures is more than half a block away from 2.5
    /// blocks the feed drops or inserts a run of up to [`MAX_ADJUST_FRAMES`] frames at the
    /// quietest point of a block (for an insert, the quietest point that leaves room for the whole
    /// run before the end of the block), at most once a block, and counts it in
    /// [`FeedStats::drift_drops`] or [`FeedStats::drift_inserts`]. While the mixer is not
    /// reading, or the queue is held ([`AudioOut::hold`]), the feed keeps the ratio it had.
    pub fn keep_in_step(mut self) -> Self {
        self.drift = Some(DriftLoop::default());
        self
    }

    /// Count into `stats` instead of counters of the feed's own, for a source that holds them
    /// before its first samples arrive.
    pub fn with_stats(mut self, stats: Arc<FeedStats>) -> Self {
        self.stats = stats;
        self
    }

    /// The ratio of output frames to the device's frames at its stated rate: 1 for a feed that does
    /// not keep in step.
    pub fn ratio(&self) -> f64 {
        self.reblocker.ratio()
    }

    /// The feed's counters.
    pub fn stats(&self) -> Arc<FeedStats> {
        Arc::clone(&self.stats)
    }

    /// Turn `samples` into blocks and queue them for the mixer.
    pub fn push(&mut self, samples: &[f32]) {
        let now = self.clock.now();
        self.push_at(samples, now);
    }

    /// [`AudioFeed::push`] with the clock read as `now`.
    fn push_at(&mut self, samples: &[f32], now: Tick) {
        let queued = self.audio.queued();
        let frames_before = self.reblocker.pending_frames();
        let (audio, pending, stats) = (&self.audio, &mut self.pending, &self.stats);
        self.reblocker.push(samples, |b| {
            // The queue keeps only its newest blocks, so the older blocks of a callback that
            // completes more are dropped here, and the block goes back to the pool.
            if pending.len() >= AUDIO_QUEUE_BLOCKS {
                pending.pop_front();
                stats.dropped.fetch_add(1, Ordering::Relaxed);
            }
            // Checked after a dropped block went back to the pool, so it counts only real misses.
            if audio.pool_exhausted() {
                stats.pool_exhausted.fetch_add(1, Ordering::Relaxed);
            }
            let mut block = audio.block();
            block.samples.clear();
            block.samples.extend_from_slice(b);
            pending.push_back(block);
        });
        if self.drift.is_some() {
            let adjusted = self.reblocker.take_adjusted();
            let held = self.keep_step(queued, frames_before, now, adjusted);
            self.stats.drift_held_ms.store((held * 1000.0) as i64, Ordering::Relaxed);
            if adjusted != 0 {
                // The watch reads the counter before the held pace. Publish the pace first.
                let counter = if adjusted < 0 { &self.stats.drift_drops } else { &self.stats.drift_inserts };
                counter.fetch_add(1, Ordering::Release);
            }
        }
        let step = Tick::from_units(BLOCK_FRAMES as i64, i64::from(SAMPLE_RATE));
        let last = self.pending.len().saturating_sub(1);
        for (i, mut block) in self.pending.drain(..).enumerate() {
            let back = i64::try_from(last - i).unwrap_or(i64::MAX);
            block.pts = now.saturating_sub(step.saturating_mul(back));
            self.audio.push(block);
        }
    }

    /// Measure the queue for this push's blocks and steer the ratio. `queued` blocks waited before
    /// the push and the reblocker held `frames_before` frames.
    fn keep_step(&mut self, queued: usize, frames_before: usize, now: Tick, adjusted: i32) -> f64 {
        let Some(drift) = self.drift.as_mut() else { return 0.0 };
        let block = BLOCK_FRAMES as f64;
        // A held queue reads as empty while the mixer reads none of it, so it is not measured.
        if self.audio.is_held() {
            drift.measured = None;
            self.reblocker.adjust(0);
            return drift.held;
        }
        if queued > DRIFT_UNREAD_BLOCKS {
            drift.measured = None;
            self.reblocker.adjust(0);
            return drift.held;
        }
        // A device that sent nothing for longer than a step starts again at the target, as when the
        // mixer starts reading.
        if drift.measured.is_some_and(|(_, at)| now.saturating_sub(at).seconds() > DRIFT_MAX_STEP_SECONDS) {
            drift.measured = None;
        }
        let before = queued as f64 + frames_before as f64 / block;
        let made = self.pending.len() as f64 + (self.reblocker.pending_frames() as f64 - frames_before as f64) / block;
        let mut level = before + made / 2.0;
        if drift.measured.is_none() {
            let mut change = DriftLoop::start(level);
            // Silent blocks go ahead of this push's blocks, so the times stay in order.
            while change > 0 && self.pending.len() < AUDIO_QUEUE_BLOCKS {
                let mut silent = self.audio.block();
                silent.clear();
                self.pending.push_front(silent);
                change -= 1;
                level += 1.0;
            }
            while change < 0 && self.audio.pop().is_some() {
                change += 1;
                level -= 1.0;
            }
        }
        let unadjusted = made - f64::from(adjusted) / block;
        let ratio = drift.update(level, unadjusted, now, self.reblocker.ratio());
        self.reblocker.set_ratio(ratio);
        // The ratio cannot follow a device further off than its limit: past it, a run of frames
        // is dropped (a fast device) or inserted (a slow one) at a quiet point. The depth this push
        // measured decides it: the smoothed depth trails it by too much for a device far past the
        // limit, which needs a run every few blocks.
        let error = DRIFT_TARGET_BLOCKS - level;
        let max = MAX_ADJUST_FRAMES as i32;
        let run = match drift.past_limit {
            -1 if error < -DRIFT_ADJUST_BAND => -max,
            1 if error > DRIFT_ADJUST_BAND => max,
            _ => 0,
        };
        self.reblocker.adjust(run);
        drift.held
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_registers_once() {
        let mut reg = Registry::new();
        let ffmpeg = FfmpegSetting::default();
        let board = Arc::new(CaptionBoard::new());
        register_all(&mut reg, &ffmpeg, &board).unwrap();
        assert!(register_all(&mut reg, &ffmpeg, &board).is_err(), "a second registration is refused");
        for id in
            ["color", "image", "text", "media", "display_capture", "window_capture", "camera", "audio_input", "audio_output", "app_audio", "captions"]
        {
            assert!(reg.source(id).is_ok(), "{id}");
        }
        assert_eq!(reg.source("staged_windows").is_ok(), cfg!(any(windows, target_os = "macos")), "Staged windows where windows are listed");
    }

    #[test]
    fn blocks_from_one_callback_get_consecutive_times() {
        let audio = Arc::new(AudioOut::default());
        let clock = MasterClock::new();
        let mut feed = AudioFeed::new(SAMPLE_RATE, 2, Arc::clone(&audio), clock);
        let before = clock.now();
        // Three and a half blocks of stereo samples in one callback.
        feed.push(&vec![0.25; BLOCK_FRAMES * 2 * 7 / 2 + 2]);
        let after = clock.now();
        let pts: Vec<Tick> = std::iter::from_fn(|| audio.pop()).map(|b| b.pts).collect();
        assert_eq!(pts.len(), 3);
        let step = Tick::from_units(BLOCK_FRAMES as i64, i64::from(SAMPLE_RATE));
        assert_eq!(pts[1] - pts[0], step);
        assert_eq!(pts[2] - pts[1], step);
        assert!(pts[2] >= before && pts[2] <= after, "the last block is stamped when the callback ends");
    }

    #[test]
    fn a_callback_past_the_feed_capacity_drops_the_oldest_blocks_and_counts_them() {
        let audio = Arc::new(AudioOut::default());
        let mut feed = AudioFeed::new(SAMPLE_RATE, 2, Arc::clone(&audio), MasterClock::new());
        let capacity = feed.pending.capacity();
        // Four blocks more than the feed keeps in one callback, each filled with its own number, and
        // one frame more, since the reblocker holds the last frame back.
        let blocks = AUDIO_QUEUE_BLOCKS + 4;
        let samples: Vec<f32> = (0..=blocks).flat_map(|k| std::iter::repeat_n(k as f32 / 100.0, BLOCK_FRAMES * 2)).collect();
        feed.push(&samples);
        let kept: Vec<f32> = std::iter::from_fn(|| audio.pop()).map(|b| b.samples[0]).collect();
        assert_eq!(kept, (4..blocks).map(|k| k as f32 / 100.0).collect::<Vec<_>>(), "the newest blocks are kept");
        assert_eq!(feed.stats().dropped.load(Ordering::Relaxed), 4);
        assert_eq!(feed.pending.capacity(), capacity, "the buffer did not grow");
        assert_eq!(capacity, AUDIO_QUEUE_BLOCKS);
    }

    #[test]
    fn a_feed_counts_blocks_made_after_the_pool_ran_dry() {
        let audio = Arc::new(AudioOut::default());
        let mut feed = AudioFeed::new(SAMPLE_RATE, 2, Arc::clone(&audio), MasterClock::new());
        // Hold every block the pool keeps, so the next push finds it empty.
        let held: Vec<_> = std::iter::from_fn(|| (!audio.pool_exhausted()).then(|| audio.block())).collect();
        assert!(!held.is_empty());
        // Two blocks, and the frame the reblocker holds back.
        feed.push(&vec![0.0; (BLOCK_FRAMES * 2 + 1) * 2]);
        assert_eq!(feed.stats().pool_exhausted.load(Ordering::Relaxed), 2);
        drop(held);
    }

    #[test]
    fn a_block_dropped_for_capacity_is_reused_without_counting_a_miss() {
        let audio = Arc::new(AudioOut::default());
        let mut feed = AudioFeed::new(SAMPLE_RATE, 2, Arc::clone(&audio), MasterClock::new());
        // Leave exactly as many free blocks as the feed keeps.
        let mut held: Vec<_> = std::iter::from_fn(|| (!audio.pool_exhausted()).then(|| audio.block())).collect();
        held.truncate(held.len() - AUDIO_QUEUE_BLOCKS);
        // One block more than the feed keeps: the last one reuses the block the oldest one returns.
        feed.push(&vec![0.0; (BLOCK_FRAMES * (AUDIO_QUEUE_BLOCKS + 1) + 1) * 2]);
        assert_eq!(feed.stats().dropped.load(Ordering::Relaxed), 1);
        assert_eq!(feed.stats().pool_exhausted.load(Ordering::Relaxed), 0);
        drop(held);
    }

    #[test]
    fn a_callback_holds_at_most_a_queue_of_blocks() {
        let audio = Arc::new(AudioOut::default());
        let mut feed = AudioFeed::new(SAMPLE_RATE, 2, Arc::clone(&audio), MasterClock::new());
        let capacity = feed.pending.capacity();
        // Ten queues' worth of blocks in one callback, each block's samples set to its number over
        // 1000, within the range the reblocker keeps.
        let blocks = AUDIO_QUEUE_BLOCKS * 10;
        let level = |n: usize| n as f32 / 1000.0;
        let samples: Vec<f32> = (0..blocks * BLOCK_FRAMES * 2).map(|i| level(i / (BLOCK_FRAMES * 2))).collect();
        feed.push(&samples);
        // One frame more completes the last block: the reblocker holds one back.
        feed.push(&[0.0; 2]);
        assert_eq!(feed.pending.capacity(), capacity, "the callback's blocks are not all held at once");
        let first: Vec<f32> = std::iter::from_fn(|| audio.pop()).map(|b| b.samples[0]).collect();
        let newest = (blocks - AUDIO_QUEUE_BLOCKS..blocks).map(level).collect::<Vec<_>>();
        assert_eq!(first, newest, "the newest blocks are kept, in order");
    }

    /// The blocks the mixer keeps waiting (`studiocraft_engine::mixer::MAX_QUEUED_BLOCKS`).
    const MIXER_KEEPS: usize = 4;

    /// What a mixer reading a drifting device's feed saw over the last half of a run.
    struct DriftRun {
        feed: AudioFeed,
        /// Mixer ticks that found the queue empty.
        missing: u32,
        /// Blocks the mixer dropped because more than [`MIXER_KEEPS`] waited.
        dropped: u32,
        /// The runs the feed had dropped and inserted halfway through.
        runs_at_half: (u64, u64),
        /// The first notice a watch on the feed, checked once a second, gave, and the second it
        /// gave it.
        noticed: Option<(&'static str, f64)>,
    }

    /// A device `ppm` parts per million fast (negative: slow) sends callbacks of `chunk` frames to
    /// `feed` for `seconds` of test-clock time. From `read_from` seconds on, a mixer reads one block
    /// per block period and drops the oldest while more than [`MIXER_KEEPS`] wait. Counts start
    /// halfway through the run.
    fn drift_run(feed: AudioFeed, audio: &AudioOut, ppm: f64, chunk: usize, seconds: f64, read_from: f64) -> DriftRun {
        drift_run_with(feed, audio, ppm, chunk, seconds, read_from, Disturbance::default())
    }

    /// What goes wrong with the device's callbacks in a [`drift_run_with`].
    #[derive(Clone, Copy, Default)]
    struct Disturbance {
        /// Seconds of device time from which the device sends nothing, and for how long.
        gap: Option<(f64, f64)>,
        /// Seconds of device time at which the device gains (positive) or loses (negative) this many
        /// seconds of audio.
        jumps: &'static [(f64, f64)],
        /// How often, in seconds of device time, the device sends nothing, and for how long.
        pauses: Option<(f64, f64)>,
        /// How often, in seconds of device time, the callbacks are held up, and for how long; they
        /// all arrive at the end of it.
        stalls: Option<(f64, f64)>,
        /// Each callback arrives up to this many seconds late, by an amount that varies from one
        /// callback to the next, and never before the one ahead of it.
        jitter: f64,
        /// Seconds of device time from which the device runs this many parts per million fast
        /// (negative: slow) instead.
        change: Option<(f64, f64)>,
    }

    /// [`drift_run`] with the device's callbacks disturbed. Blocks the mixer misses during a gap,
    /// and in the block period after it, are not counted.
    fn drift_run_with(mut feed: AudioFeed, audio: &AudioOut, ppm: f64, chunk: usize, seconds: f64, read_from: f64, d: Disturbance) -> DriftRun {
        let device_rate = |t: f64| {
            let ppm = d.change.filter(|(from, _)| t >= *from).map_or(ppm, |(_, later)| later);
            f64::from(SAMPLE_RATE) * (1.0 + ppm * 1e-6)
        };
        let period = BLOCK_FRAMES as f64 / f64::from(SAMPLE_RATE);
        let mut samples = Vec::new();
        let (mut device, mut mixer) = (0.0, read_from);
        let (mut missing, mut dropped) = (0, 0);
        // The seconds left of a pause or stall at `t`, 0 outside one.
        let left = |every: Option<(f64, f64)>, t: f64| every.map_or(0.0, |(every, long)| (long - t % every).max(0.0));
        let in_gap = |t: f64, grace: f64| d.gap.is_some_and(|(from, long)| t >= from && t < from + long + grace) || left(d.pauses, t) > 0.0;
        // A small linear congruential generator, so the lateness is the same on every run.
        let mut seed: u32 = 0x2545_f491;
        let (mut late, mut arrived) = (0.0, 0.0f64);
        let mut runs_at_half = None;
        let (mut watch, mut checked, mut noticed) = (drift::DriftWatch::new("a device".into(), 1, feed.stats()), 0.0, None);
        // The frames the device sends on top of its next callbacks, or leaves out of them.
        let (mut jumps, mut extra) = (d.jumps, 0i64);
        while device < seconds {
            if device >= checked + 1.0 {
                checked += 1.0;
                watch.check();
                noticed = noticed.or(watch.notice().map(|n| (n, checked)));
            }
            if let [(at, long), rest @ ..] = jumps
                && device >= *at
            {
                extra += (long * f64::from(SAMPLE_RATE)) as i64;
                jumps = rest;
            }
            let counted = device > seconds / 2.0;
            if counted && runs_at_half.is_none() {
                runs_at_half = Some(runs(&feed));
            }
            let arrives = (device + left(d.stalls, device) + late).max(arrived);
            if mixer <= arrives {
                let counted = counted && !in_gap(mixer, period);
                while audio.queued() > MIXER_KEEPS {
                    drop(audio.pop());
                    dropped += u32::from(counted);
                }
                if audio.pop().is_none() {
                    missing += u32::from(counted);
                }
                mixer += period;
            } else {
                if !in_gap(device, 0.0) {
                    let sent = (chunk as i64 + extra).max(0);
                    extra += chunk as i64 - sent;
                    samples.resize(sent as usize * 2, 0.25);
                    feed.push_at(&samples, Tick::from_seconds_f64(arrives));
                    arrived = arrives;
                }
                device += chunk as f64 / device_rate(device);
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                late = d.jitter * f64::from(seed >> 8) / f64::from(1u32 << 24);
            }
        }
        DriftRun { runs_at_half: runs_at_half.unwrap_or_else(|| runs(&feed)), feed, missing, dropped, noticed }
    }

    fn drifting_feed(keep_in_step: bool) -> (AudioFeed, Arc<AudioOut>) {
        let audio = Arc::new(AudioOut::default());
        let feed = AudioFeed::new(SAMPLE_RATE, 2, Arc::clone(&audio), MasterClock::new());
        (if keep_in_step { feed.keep_in_step() } else { feed }, audio)
    }

    /// The feed's ratio is within `within` parts per million of the one that matches a device `ppm`
    /// fast, its smoothed queue depth is within a block of the target, and the mixer found every
    /// block it read in the last half.
    fn assert_settled(run: &DriftRun, ppm: f64, within: f64) {
        let true_ratio = 1.0 / (1.0 + ppm * 1e-6);
        let off = (run.feed.ratio() - true_ratio) * 1e6;
        assert!(off.abs() < within, "ratio {} is {off:.1} ppm from {true_ratio}", run.feed.ratio());
        let level = run.feed.drift.as_ref().and_then(|d| d.measured).map(|(level, _)| level);
        assert!(level.is_some_and(|l| (l - DRIFT_TARGET_BLOCKS).abs() <= 1.0), "queue depth {level:?}");
        assert_eq!((run.missing, run.dropped), (0, 0), "blocks missing and dropped in the last half");
    }

    #[test]
    fn a_fast_device_stays_in_step_with_the_mixer() {
        let (feed, audio) = drifting_feed(true);
        let run = drift_run(feed, &audio, 300.0, 480, 400.0, 0.0);
        assert_settled(&run, 300.0, 50.0);
    }

    #[test]
    fn a_slow_device_stays_in_step_with_the_mixer() {
        let (feed, audio) = drifting_feed(true);
        let run = drift_run(feed, &audio, -300.0, 480, 400.0, 0.0);
        assert_settled(&run, -300.0, 50.0);
    }

    #[test]
    fn a_device_near_the_limit_with_two_block_callbacks_stays_in_step() {
        // Two blocks a callback beat against the mixer's reads, so the ratio wanders more.
        let (feed, audio) = drifting_feed(true);
        let run = drift_run(feed, &audio, 900.0, 2048, 400.0, 0.0);
        assert_settled(&run, 900.0, 100.0);
    }

    #[test]
    fn a_feed_that_does_not_keep_in_step_loses_blocks_to_a_fast_device() {
        let (feed, audio) = drifting_feed(false);
        let run = drift_run(feed, &audio, 300.0, 480, 400.0, 0.0);
        assert_eq!(run.feed.ratio(), 1.0);
        assert!(run.dropped > 0, "the mixer dropped the extra blocks");
    }

    #[test]
    fn a_feed_starts_at_the_target_depth() {
        let (mut feed, audio) = drifting_feed(true);
        // The mixer is reading, and the queue is empty.
        feed.push_at(&[0.25; 480 * 2], Tick::ZERO);
        assert_eq!(audio.queued(), 2, "two silent blocks wait ahead of the first audio");
        let first = audio.pop().unwrap();
        assert!(first.samples.iter().all(|s| *s == 0.0));
        assert_eq!(first.samples.len(), studiocraft_media::audio::BLOCK_SAMPLES);
    }

    #[test]
    fn a_feed_the_mixer_is_not_reading_keeps_its_ratio_and_its_pushes_carry_on() {
        let (feed, audio) = drifting_feed(true);
        // The mixer is late: it starts reading after 60 s. Until then every push returns and the
        // queue fills to its capacity.
        let run = drift_run(feed, &audio, 300.0, 480, 60.0, f64::INFINITY);
        assert_eq!(audio.queued(), AUDIO_QUEUE_BLOCKS);
        // The ratio moved only while the first few blocks filled the queue.
        assert!((run.feed.ratio() - 1.0).abs() < 10e-6, "the ratio is kept while nothing reads the queue: {}", run.feed.ratio());
        assert!(run.feed.drift.as_ref().is_some_and(|d| d.measured.is_none()));
        // Once the mixer reads, the feed comes back to the target and stays in step.
        let run = drift_run(run.feed, &audio, 300.0, 480, 400.0, 0.0);
        assert_settled(&run, 300.0, 50.0);
    }

    #[test]
    fn a_held_queue_makes_no_drift_readings() {
        let (feed, audio) = drifting_feed(true);
        // The queue is held for 60 s while the mixer tries to read it every block period.
        audio.hold(true);
        let run = drift_run(feed, &audio, 300.0, 480, 60.0, 0.0);
        assert_eq!(run.feed.ratio(), 1.0, "the ratio is kept while the queue is held");
        assert!(run.feed.drift.as_ref().is_some_and(|d| d.measured.is_none()), "nothing was measured");
        // Once the hold ends, the feed comes back to the target and stays in step.
        audio.hold(false);
        let run = drift_run(run.feed, &audio, 300.0, 480, 400.0, 0.0);
        assert_settled(&run, 300.0, 50.0);
    }

    #[test]
    fn application_audio_stays_in_step_with_the_mixer() {
        // An application playing on a device 900 parts per million fast, near the 0.1% the feed
        // corrects, in 10 ms packets.
        let io = studiocraft_plugin::SourceIo::new(MasterClock::new());
        let run = drift_run(app_audio::feed(&io), &io.audio, 900.0, 480, 400.0, 0.0);
        assert_settled(&run, 900.0, 50.0);
    }

    #[test]
    fn application_audio_starts_two_silent_blocks_ahead_of_its_first_block() {
        // The capture sends 480-frame packets 10 ms apart; the third one completes a block.
        let io = studiocraft_plugin::SourceIo::new(MasterClock::new());
        let mut feed = app_audio::feed(&io);
        for i in 0..3 {
            feed.push_at(&[0.25; 480 * 2], Tick::from_seconds_f64(0.01 * f64::from(i)));
        }
        let firsts: Vec<f32> = std::iter::from_fn(|| io.audio.pop()).map(|b| b.samples[0]).collect();
        assert_eq!(firsts, [0.0, 0.0, 0.25]);
    }

    #[test]
    fn a_clock_that_stands_still_or_goes_back_leaves_the_ratio_alone() {
        let mut drift = DriftLoop::default();
        assert_eq!(drift.update(0.0, 0.0, Tick::from_seconds_f64(1.0), 1.0), 1.0, "the first measurement only starts the loop");
        assert_eq!(drift.update(0.0, 0.0, Tick::from_seconds_f64(1.0), 1.0), 1.0);
        assert_eq!(drift.update(0.0, 0.0, Tick::from_seconds_f64(0.5), 1.0), 1.0);
        // A long gap counts as one second: the ratio moves by 20 parts per million at most.
        let r = drift.update(0.0, 0.0, Tick::from_seconds_f64(100.0), 1.0);
        assert!((r - 1.0 - DRIFT_SLEW_PER_SECOND).abs() < 1e-12, "{r}");
    }

    /// The runs a feed dropped and inserted.
    fn runs(feed: &AudioFeed) -> (u64, u64) {
        let s = feed.stats();
        (s.drift_drops.load(Ordering::Relaxed), s.drift_inserts.load(Ordering::Relaxed))
    }

    /// A device `ppm` parts per million fast (negative: slow), past what the ratio can follow,
    /// sends callbacks of `chunk` frames for 400 s while the mixer reads. The ratio ends at its
    /// limit, the mixer neither misses nor drops a block in the last half, and the runs dropped or
    /// inserted in the last half make up the frames the ratio could not, within 5%. Returns the
    /// runs dropped and inserted.
    fn assert_past_the_limit(ppm: f64, chunk: usize, d: Disturbance) -> (u64, u64) {
        let (feed, audio) = drifting_feed(true);
        let seconds = 400.0;
        let run = drift_run_with(feed, &audio, ppm, chunk, seconds, 0.0, d);
        let at = format!("{ppm} ppm, {chunk}-frame callbacks");
        let limit = 1.0 - MAX_RATIO_OFFSET * ppm.signum();
        assert!((run.feed.ratio() - limit).abs() < 1e-9, "{at}: the ratio {} is at its limit {limit}", run.feed.ratio());
        assert_eq!((run.missing, run.dropped), (0, 0), "{at}: blocks missing and dropped in the last half");
        let level = run.feed.drift.as_ref().and_then(|d| d.measured).map(|(level, _)| level);
        assert!(level.is_some_and(|l| (l - DRIFT_TARGET_BLOCKS).abs() <= 1.0), "{at}: queue depth {level:?}");
        let made = f64::from(SAMPLE_RATE) * (1.0 + ppm * 1e-6) * limit;
        let per_second = (made - f64::from(SAMPLE_RATE)).abs() / MAX_ADJUST_FRAMES as f64;
        let (drops, inserts) = runs(&run.feed);
        let late = (drops + inserts - run.runs_at_half.0 - run.runs_at_half.1) as f64;
        let expected = per_second * seconds / 2.0;
        assert!((late - expected).abs() <= expected * 0.05, "{at}: {late} runs in the last half, {expected:.0} expected");
        (drops, inserts)
    }

    #[test]
    fn a_device_too_fast_for_the_ratio_has_short_runs_dropped_and_counted() {
        for ppm in [2000.0, 5000.0] {
            let (drops, inserts) = assert_past_the_limit(ppm, 480, Disturbance::default());
            assert!(drops > 0 && inserts == 0, "{ppm} ppm: {drops} dropped, {inserts} inserted");
        }
    }

    #[test]
    fn a_device_too_slow_for_the_ratio_has_short_runs_inserted_and_counted() {
        for ppm in [-2000.0, -5000.0] {
            let (drops, inserts) = assert_past_the_limit(ppm, 480, Disturbance::default());
            assert!(drops == 0 && inserts > 0, "{ppm} ppm: {drops} dropped, {inserts} inserted");
        }
    }

    #[test]
    fn a_device_far_past_the_limit_has_runs_with_any_callback_size() {
        // A queue held full by the mixer's drops, or empty, does not change depth, so the device
        // is found by the blocks it makes against the mixer's pace.
        for (ppm, chunk) in [(20_000.0, 480), (50_000.0, 480), (20_000.0, 1024), (50_000.0, 1024), (5000.0, 2048), (20_000.0, 2048)] {
            for ppm in [ppm, -ppm] {
                let (drops, inserts) = assert_past_the_limit(ppm, chunk, Disturbance::default());
                assert_eq!(drops > 0, ppm > 0.0, "{ppm} ppm, {chunk}-frame callbacks: {drops} dropped, {inserts} inserted");
                assert_eq!(inserts > 0, ppm < 0.0, "{ppm} ppm, {chunk}-frame callbacks: {drops} dropped, {inserts} inserted");
            }
        }
    }

    #[test]
    fn a_device_the_ratio_can_follow_has_no_runs_dropped_or_inserted() {
        // Near the limit the queue strays furthest while the ratio is still on its way there, and
        // the ratio, at its limit, takes the longest to bring the queue back and settle. Callbacks
        // of one or two blocks beat against the mixer's reads, so the depth the mixer leaves
        // swings by a block or more as they drift past each other.
        let late = Disturbance { jitter: 0.015, ..Disturbance::default() };
        let cases = [800.0, 900.0, 950.0, 990.0]
            .into_iter()
            .flat_map(|ppm| [(ppm, 480, Disturbance::default()), (ppm, 1024, Disturbance::default()), (ppm, 2048, Disturbance::default())])
            .chain([(950.0, 480, late), (950.0, 1024, late)]);
        for (ppm, chunk, d) in cases {
            for ppm in [ppm, -ppm] {
                let (feed, audio) = drifting_feed(true);
                let run = drift_run_with(feed, &audio, ppm, chunk, 400.0, 0.0, d);
                let at = format!("{ppm} ppm, {chunk}-frame callbacks, up to {} s late", d.jitter);
                assert_eq!(runs(&run.feed), (0, 0), "{at}: no runs over the whole run");
                assert_eq!(run.feed.drift.as_ref().map(|d| d.past_limit), Some(0), "{at}");
                if chunk == 480 && ppm.abs() <= 950.0 {
                    assert_settled(&run, ppm, 100.0);
                }
            }
        }
    }

    #[test]
    fn a_device_far_past_the_limit_loses_no_block_while_the_ratio_moves_to_its_limit() {
        // The ratio takes 50 s to reach its limit; the runs start long before that.
        for ppm in [5000.0, -5000.0] {
            let (feed, audio) = drifting_feed(true);
            let run = drift_run(feed, &audio, ppm, 480, 60.0, 0.0);
            assert_eq!((run.missing, run.dropped), (0, 0), "{ppm} ppm: blocks missing and dropped from 30 s to 60 s");
            assert!(run.runs_at_half.0 + run.runs_at_half.1 > 0, "{ppm} ppm: runs in the first 30 s");
            // Once the device is found past the limit, the ratio moves there at its slew limit.
            let limit = 1.0 - MAX_RATIO_OFFSET * ppm.signum();
            assert!((run.feed.ratio() - limit).abs() < 1e-9, "{ppm} ppm: the ratio {} is at its limit {limit}", run.feed.ratio());
        }
    }

    #[test]
    fn a_device_exactly_at_the_limit_does_not_count_as_past_it_while_the_ratio_moves() {
        // A device exactly at the lower limit while the ratio moves there at its slew limit: the
        // queue grows by just what the limit would have taken back, and its smoothed depth lags.
        let (dt, blocks_per_second) = (0.01, f64::from(SAMPLE_RATE) / BLOCK_FRAMES as f64);
        let share = dt / DRIFT_SMOOTHING_SECONDS;
        let (mut watch, mut smoothed, mut depth) = (LimitWatch::default(), 0.0, 0.0);
        for step in 0..6000 {
            let offset = (-DRIFT_SLEW_PER_SECOND * f64::from(step) * dt).max(-MAX_RATIO_OFFSET);
            let back = blocks_per_second * (MAX_RATIO_OFFSET + offset) * dt;
            depth += back;
            let before = smoothed;
            smoothed += (depth - smoothed) * share;
            watch.step(smoothed - before, back, share, true);
            assert!(watch.beyond < 0.01, "step {step}: {} blocks beyond", watch.beyond);
        }
    }

    #[test]
    fn a_device_that_loses_a_few_blocks_once_comes_back_to_the_target_and_has_no_more_runs() {
        // The device sends nothing for 10, 30 or 50 ms (half a block, or one or two blocks and a
        // bit) and then carries on, so the queue is that much shallower, with the device's clock
        // unchanged. The runs that bring the queue back are all inserted within the next 20 s, and
        // the ratio, moved toward its limit while the device counted as past it, comes back.
        for (ppm, long) in [(0.0, 0.01), (0.0, 0.03), (300.0, 0.05), (-300.0, 0.05), (900.0, 0.05)] {
            let lost = Disturbance { gap: Some((190.0, long)), ..Disturbance::default() };
            let (feed, audio) = drifting_feed(true);
            let run = drift_run_with(feed, &audio, ppm, 480, 420.0, 0.0, lost);
            assert_settled(&run, ppm, 50.0);
            assert_eq!(run.feed.drift.as_ref().map(|d| d.past_limit), Some(0), "{ppm} ppm, {long} s lost");
            let (drops, inserts) = runs(&run.feed);
            assert_eq!(drops, 0, "{ppm} ppm, {long} s lost");
            assert!(inserts <= (long * 48_000.0 / MAX_ADJUST_FRAMES as f64) as u64, "{ppm} ppm, {long} s lost: {inserts} runs inserted");
            assert_eq!((drops, inserts), run.runs_at_half, "{ppm} ppm, {long} s lost: no runs after 210 s");
        }
    }

    #[test]
    fn a_device_that_drifts_past_the_limit_later_has_runs_from_then_on() {
        // 300 ppm fast for 100 s, then past the limit.
        for later in [2000.0, 5000.0, -2000.0, -5000.0] {
            let past = Disturbance { change: Some((100.0, later)), ..Disturbance::default() };
            let (feed, audio) = drifting_feed(true);
            let run = drift_run_with(feed, &audio, 300.0, 480, 400.0, 0.0, past);
            assert_eq!((run.missing, run.dropped), (0, 0), "{later} ppm: blocks missing and dropped in the last half");
            let limit = 1.0 - MAX_RATIO_OFFSET * f64::signum(later);
            assert!((run.feed.ratio() - limit).abs() < 1e-9, "{later} ppm: the ratio {} is at its limit {limit}", run.feed.ratio());
            let (drops, inserts) = runs(&run.feed);
            assert!(
                if later > 0.0 { drops > 0 && inserts == 0 } else { inserts > 0 && drops == 0 },
                "{later} ppm: {drops} dropped, {inserts} inserted"
            );
        }
    }

    #[test]
    fn a_device_that_comes_back_within_the_limit_stops_having_runs() {
        // 2000 ppm fast for 150 s, then 300 ppm fast.
        let back = Disturbance { change: Some((150.0, 300.0)), ..Disturbance::default() };
        let (feed, audio) = drifting_feed(true);
        let run = drift_run_with(feed, &audio, 2000.0, 480, 400.0, 0.0, back);
        assert!(run.runs_at_half.0 > 0, "runs while the device was past the limit");
        assert_eq!(run.feed.drift.as_ref().map(|d| d.past_limit), Some(0));
        assert_settled(&run, 300.0, 50.0);
        assert_eq!(runs(&run.feed), run.runs_at_half, "no runs in the last half");
    }

    #[test]
    fn a_device_that_stops_and_sends_again_starts_again_at_the_target_depth() {
        let (feed, audio) = drifting_feed(true);
        // The device sends nothing for 5 s from 300 s on while the mixer reads, and the run ends a
        // second after it sends again.
        let gap = Disturbance { gap: Some((300.0, 5.0)), ..Disturbance::default() };
        let run = drift_run_with(feed, &audio, 300.0, 480, 306.0, 0.0, gap);
        assert_eq!((run.missing, run.dropped), (0, 0), "blocks missing and dropped in the last half, out of the gap");
        // The feed starts again with whole blocks of silence, so the depth is within a block of the
        // target, and not left short of it.
        let level = run.feed.drift.as_ref().and_then(|d| d.measured).map(|(level, _)| level - DRIFT_TARGET_BLOCKS);
        assert!(level.is_some_and(|off| (-0.5..=1.0).contains(&off)), "the queue is back at the target: {level:?} blocks off");
        let true_ratio = 1.0 / (1.0 + 300e-6);
        assert!((run.feed.ratio() - true_ratio).abs() < 50e-6, "the gap left the ratio alone: {}", run.feed.ratio());
    }

    #[test]
    fn a_device_whose_callbacks_arrive_unevenly_stays_in_step() {
        // Callbacks 10 ms apart each arrive up to 15 ms late, some in bursts.
        let late = Disturbance { jitter: 0.015, ..Disturbance::default() };
        let (feed, audio) = drifting_feed(true);
        let run = drift_run_with(feed, &audio, 300.0, 480, 400.0, 0.0, late);
        assert_settled(&run, 300.0, 50.0);
        // Past the limit, the uneven depth does not set off runs the drift does not need.
        for ppm in [2000.0, -2000.0] {
            assert_past_the_limit(ppm, 480, late);
        }
    }

    #[test]
    fn a_device_just_past_the_limit_has_a_notice() {
        // One 0.11% off has a run about every 20 s, and one 0.101% off about every 200 s.
        let late = Disturbance { jitter: 0.015, ..Disturbance::default() };
        for (ppm, chunk, seconds, d) in
            [(1100.0, 480, 400.0, Disturbance::default()), (1100.0, 1024, 400.0, late), (1010.0, 480, 1500.0, Disturbance::default())]
        {
            for (ppm, notice) in [(ppm, drift::RUNS_FAST), (-ppm, drift::RUNS_SLOW)] {
                let (feed, audio) = drifting_feed(true);
                let run = drift_run_with(feed, &audio, ppm, chunk, seconds, 0.0, d);
                assert_eq!(run.noticed.map(|(n, _)| n), Some(notice), "{ppm} ppm, {chunk}-frame callbacks: {:?} runs", runs(&run.feed));
            }
        }
    }

    #[test]
    fn a_device_that_loses_or_gains_audio_twice_has_runs_and_no_notice() {
        // The two are 35 s or four minutes apart. The notice says the clock is off, and it is not.
        const CASES: [(f64, &[(f64, f64)]); 7] = [
            (0.0, &[(100.0, -0.05), (135.0, -0.05)]),
            (0.0, &[(100.0, -0.05), (340.0, -0.05)]),
            (0.0, &[(100.0, -0.5), (135.0, -0.5)]),
            (-900.0, &[(100.0, -0.05), (135.0, -0.05)]),
            (0.0, &[(100.0, 0.05), (135.0, 0.05)]),
            (0.0, &[(100.0, 0.05), (340.0, 0.05)]),
            (900.0, &[(100.0, 0.05), (135.0, 0.05)]),
        ];
        for (ppm, jumps) in CASES {
            let (feed, audio) = drifting_feed(true);
            let at = jumps[1].0;
            // The first run ends just before the second loss or gain, and counts the runs so far.
            let first = drift_run_with(feed, &audio, ppm, 480, at, 0.0, Disturbance { jumps, ..Disturbance::default() });
            let (drops, inserts) = runs(&first.feed);
            assert!(if jumps[0].1 > 0.0 { drops > 0 && inserts == 0 } else { inserts > 0 && drops == 0 }, "{ppm} ppm, {jumps:?}: {drops}, {inserts}");
            let (feed, audio) = drifting_feed(true);
            let both = drift_run_with(feed, &audio, ppm, 480, at + 200.0, 0.0, Disturbance { jumps, ..Disturbance::default() });
            let all = runs(&both.feed);
            assert!(all.0 + all.1 > drops + inserts, "{ppm} ppm, {jumps:?}: runs for the second one too, {all:?}");
            assert_eq!(both.noticed, None, "{ppm} ppm, {jumps:?}: a notice for losses or gains");
        }
    }

    #[test]
    fn a_device_past_the_limit_has_a_notice_though_its_callbacks_stall_or_pause() {
        // The callbacks of 0.3 s arrive together, or the device sends nothing for 2 s, after which
        // the measurement starts again.
        let stalls = Disturbance { stalls: Some((30.0, 0.3)), ..Disturbance::default() };
        let pauses = |every: f64| Disturbance { pauses: Some((every, 2.0)), ..Disturbance::default() };
        for (ppm, d) in [(2000.0, stalls), (2000.0, pauses(45.0)), (1100.0, pauses(100.0))] {
            for (ppm, notice) in [(ppm, drift::RUNS_FAST), (-ppm, drift::RUNS_SLOW)] {
                let (feed, audio) = drifting_feed(true);
                let run = drift_run_with(feed, &audio, ppm, 480, 400.0, 0.0, d);
                assert_eq!(run.noticed.map(|(n, _)| n), Some(notice), "{ppm} ppm, stalls {:?}, pauses {:?}", d.stalls, d.pauses);
            }
        }
    }

    #[test]
    fn the_time_past_the_limit_runs_down_within_it_and_past_the_other_limit() {
        let mut drift = DriftLoop::default();
        let blocks = f64::from(SAMPLE_RATE) / BLOCK_FRAMES as f64;
        let mut second = 0;
        let mut step = |made: f64| {
            drift.update(DRIFT_TARGET_BLOCKS, made, Tick::from_seconds_f64(f64::from(second)), 1.0);
            second += 1;
            drift.held
        };
        // Half a block a second too many for two minutes, and then a second without any.
        let fast = (0..120).map(|_| step(blocks + 0.5)).last();
        assert_eq!(fast, Some(-DRIFT_HELD_MOST_SECONDS), "fast for longer than the most that counts");
        assert_eq!(step(0.0), 1.0 - DRIFT_HELD_MOST_SECONDS, "slow for one second");
        // The device keeps the mixer's pace.
        let accurate = (0..200).map(|_| step(blocks)).last();
        assert_eq!(accurate, Some(0.0), "neither fast nor slow for longer than the most that counts");
    }

    #[test]
    fn uint_clamps() {
        let s = Settings::new().with("w", -5).with("h", 99_999);
        assert_eq!(uint(&s, "w", 10, 1, 100), 1);
        assert_eq!(uint(&s, "h", 10, 1, 100), 100);
        assert_eq!(uint(&s, "x", 10, 1, 100), 10);
    }
}

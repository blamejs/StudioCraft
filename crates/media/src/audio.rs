//! Audio in the pipeline: 48 kHz stereo `f32`, moved in blocks of [`BLOCK_FRAMES`] frames.
//! Capture devices deliver whatever chunk sizes, rates and channel counts they like; a
//! [`Reblocker`] turns that into pipeline blocks.

use std::sync::Arc;

use craft_time::{FrameRate, Tick};

use crate::pool::{Pool, Pooled};

/// Sample rate of the mix.
pub const SAMPLE_RATE: u32 = 48_000;
/// Channels of the mix (left, right).
pub const CHANNELS: usize = 2;
/// Sample frames per block (21.3 ms at 48 kHz).
pub const BLOCK_FRAMES: usize = 1024;
/// Interleaved samples per block.
pub const BLOCK_SAMPLES: usize = BLOCK_FRAMES * CHANNELS;

/// Blocks per second as a rate, for pacing the mixer.
pub fn block_rate() -> FrameRate {
    FrameRate::new(i64::from(SAMPLE_RATE), BLOCK_FRAMES as i64)
}

/// One block of interleaved stereo samples.
#[derive(Clone, Debug, Default)]
pub struct AudioBlock {
    /// [`BLOCK_SAMPLES`] samples once filled.
    pub samples: Vec<f32>,
    pub pts: Tick,
}

impl AudioBlock {
    /// Make the block full length and silent, reusing its buffer.
    pub fn clear(&mut self) {
        self.samples.clear();
        self.samples.resize(BLOCK_SAMPLES, 0.0);
    }
}

pub type AudioPool = Pool<AudioBlock>;
pub type PooledBlock = Pooled<AudioBlock>;

/// A pool of blocks for one source or output (about a second's worth may be in flight).
pub fn block_pool() -> Arc<AudioPool> {
    Pool::new(64, || AudioBlock { samples: vec![0.0; BLOCK_SAMPLES], pts: Tick(0) })
}

/// The furthest [`Reblocker::set_ratio`] moves the conversion from the device's stated rate: 1000
/// parts per million.
pub const MAX_RATIO_OFFSET: f64 = 0.001;

/// The most frames [`Reblocker::adjust`] drops or inserts in one block: 2 ms at 48 kHz.
pub const MAX_ADJUST_FRAMES: usize = 96;

/// Turns device chunks of any size, channel count and rate into 48 kHz stereo blocks.
///
/// Rate conversion is linear interpolation: enough for speech and monitoring, below what a
/// mastering resampler does.
pub struct Reblocker {
    in_rate: u32,
    in_channels: usize,
    /// Position of the next output sample between input frames `prev` and `cur`.
    phase: f64,
    /// Input frames per output frame at the device's stated rate.
    base_step: f64,
    ratio: f64,
    step: f64,
    prev: [f32; 2],
    cur: [f32; 2],
    have_cur: bool,
    /// The block being filled. Its capacity holds a block and [`MAX_ADJUST_FRAMES`] more frames.
    block: Vec<f32>,
    /// Frames to drop (below 0) or insert (above 0) in the next block that completes.
    adjust: i32,
    /// Frames dropped (below 0) or inserted (above 0) since [`Reblocker::take_adjusted`].
    adjusted: i32,
    /// The block being filled already had a run dropped from it.
    shortened: bool,
}

impl Reblocker {
    /// For a device at `in_rate` Hz with `in_channels` channels (both at least 1).
    pub fn new(in_rate: u32, in_channels: usize) -> Self {
        let in_rate = in_rate.max(1);
        let base_step = f64::from(in_rate) / f64::from(SAMPLE_RATE);
        Self {
            in_rate,
            in_channels: in_channels.max(1),
            phase: 0.0,
            base_step,
            ratio: 1.0,
            step: base_step,
            prev: [0.0; 2],
            cur: [0.0; 2],
            have_cur: false,
            block: Vec::with_capacity(BLOCK_SAMPLES + MAX_ADJUST_FRAMES * CHANNELS),
            adjust: 0,
            adjusted: 0,
            shortened: false,
        }
    }

    pub fn input_rate(&self) -> u32 {
        self.in_rate
    }

    /// Make `ratio` times as many output frames from each input frame as the device's stated rate
    /// gives, so that a device whose clock runs fast or slow keeps pace with the mix. A ratio below
    /// 1 suits a fast device. The ratio is kept within 1 ± [`MAX_RATIO_OFFSET`], and a value that
    /// is not a number sets it back to 1.
    pub fn set_ratio(&mut self, ratio: f64) {
        self.ratio = if ratio.is_finite() { ratio.clamp(1.0 - MAX_RATIO_OFFSET, 1.0 + MAX_RATIO_OFFSET) } else { 1.0 };
        self.step = self.base_step / self.ratio;
    }

    /// The ratio [`Reblocker::set_ratio`] last set: 1 until then.
    pub fn ratio(&self) -> f64 {
        self.ratio
    }

    /// Output frames made but not yet sent in a block.
    pub fn pending_frames(&self) -> usize {
        self.block.len() / CHANNELS
    }

    /// Drop `frames` frames (below 0) or insert them (above 0) in the next block that completes,
    /// at its quietest point. A block that already lost a run while it was being filled keeps the
    /// request for the block after it, and an inserted run ends within its block, so no block has
    /// more than one run. The amount is kept
    /// within ± [`MAX_ADJUST_FRAMES`], and a later call replaces a request that has not run yet; 0
    /// cancels it.
    pub fn adjust(&mut self, frames: i32) {
        let max = MAX_ADJUST_FRAMES as i32;
        self.adjust = frames.clamp(-max, max);
    }

    /// Frames dropped (below 0) or inserted (above 0) since the last call.
    pub fn take_adjusted(&mut self) -> i32 {
        std::mem::take(&mut self.adjusted)
    }

    /// Feed interleaved device samples; `emit` gets each completed block (a slice of
    /// [`BLOCK_SAMPLES`] samples).
    pub fn push(&mut self, input: &[f32], mut emit: impl FnMut(&[f32])) {
        let ch = self.in_channels;
        for frame in input.chunks_exact(ch) {
            let l = frame.first().copied().unwrap_or(0.0);
            let r = if ch >= 2 { frame.get(1).copied().unwrap_or(l) } else { l };
            let next = [sanitize(l), sanitize(r)];
            if !self.have_cur {
                self.cur = next;
                self.prev = next;
                self.have_cur = true;
                continue;
            }
            self.prev = self.cur;
            self.cur = next;
            // Emit every output sample that falls between prev (0) and cur (1).
            while self.phase < 1.0 {
                let t = self.phase as f32;
                self.block.push(self.prev[0] + (self.cur[0] - self.prev[0]) * t);
                self.block.push(self.prev[1] + (self.cur[1] - self.prev[1]) * t);
                if self.block.len() >= BLOCK_SAMPLES {
                    self.run_adjust();
                    // A drop leaves the block short, to be filled by the frames that follow; an
                    // insert leaves frames over for the next block.
                    if let Some(full) = self.block.get(..BLOCK_SAMPLES) {
                        emit(full);
                        self.shortened = false;
                        let rest = self.block.len() - BLOCK_SAMPLES;
                        self.block.copy_within(BLOCK_SAMPLES.., 0);
                        self.block.truncate(rest);
                    }
                }
                self.phase += self.step;
            }
            self.phase -= 1.0;
        }
    }

    /// Carry out the request [`Reblocker::adjust`] left on the full block. The quietest stretch of
    /// the run's length and two frames more is found in one pass over the block. A drop takes out
    /// the run between that stretch's first and last frames, which then meet. An insert puts the
    /// run in the middle of the stretch, as a straight line between the frames on either side; it
    /// looks only at stretches whose middle leaves room for the run before the end of the block,
    /// so the whole run is in this block and none of it is carried into the next one. The block's
    /// capacity holds the inserted frames, so nothing is allocated.
    fn run_adjust(&mut self) {
        if self.shortened {
            return;
        }
        let want = std::mem::take(&mut self.adjust);
        let run = want.unsigned_abs() as usize;
        let frames = self.block.len() / CHANNELS;
        let span = run + 2;
        if run == 0 || frames < span {
            return;
        }
        let energy = |b: &[f32], f: usize| -> f64 {
            let l = f64::from(b.get(f * CHANNELS).copied().unwrap_or(0.0));
            let r = f64::from(b.get(f * CHANNELS + 1).copied().unwrap_or(0.0));
            l * l + r * r
        };
        let mut sum: f64 = (0..span).map(|f| energy(&self.block, f)).sum();
        let (mut best, mut best_sum) = (0, sum);
        let last = if want > 0 { (frames - run).saturating_sub(span / 2).min(frames - span) } else { frames - span };
        for start in 1..=last {
            sum += energy(&self.block, start + span - 1) - energy(&self.block, start - 1);
            if sum < best_sum {
                (best, best_sum) = (start, sum);
            }
        }
        let len = self.block.len();
        if want < 0 {
            let from = (best + 1) * CHANNELS;
            self.block.copy_within(from + run * CHANNELS.., from);
            self.block.truncate(len - run * CHANNELS);
            self.shortened = true;
        } else {
            // The run goes in after the frame `at - 1` and before the frame now at `at`.
            let at = best + span / 2;
            self.block.resize(len + run * CHANNELS, 0.0);
            self.block.copy_within(at * CHANNELS..len, (at + run) * CHANNELS);
            for c in 0..CHANNELS {
                let a = self.block.get((at - 1) * CHANNELS + c).copied().unwrap_or(0.0);
                let b = self.block.get((at + run) * CHANNELS + c).copied().unwrap_or(0.0);
                for i in 0..run {
                    let t = (i + 1) as f32 / (run + 1) as f32;
                    if let Some(s) = self.block.get_mut((at + i) * CHANNELS + c) {
                        *s = a + (b - a) * t;
                    }
                }
            }
        }
        self.adjusted += want;
    }
}

/// Non-finite samples become silence; others are kept within -1..1 (with headroom up to 4 so a
/// hot input is clipped by the meter, not here).
fn sanitize(s: f32) -> f32 {
    if s.is_finite() { s.clamp(-4.0, 4.0) } else { 0.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks(r: &mut Reblocker, input: &[f32]) -> Vec<Vec<f32>> {
        let mut out = Vec::new();
        r.push(input, |b| out.push(b.to_vec()));
        out
    }

    #[test]
    fn same_rate_stereo_passes_through() {
        let mut r = Reblocker::new(48_000, 2);
        let input: Vec<f32> = (0..(BLOCK_SAMPLES * 2 + 2)).map(|i| (i % 7) as f32 * 0.1).collect();
        let out = blocks(&mut r, &input);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].len(), BLOCK_SAMPLES);
        assert_eq!(&out[0][..6], &input[..6]);
    }

    #[test]
    fn mono_is_copied_to_both_channels() {
        let mut r = Reblocker::new(48_000, 1);
        let input: Vec<f32> = (0..(BLOCK_FRAMES + 1)).map(|i| i as f32 / 2048.0).collect();
        let out = blocks(&mut r, &input);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0][10], out[0][11]);
    }

    #[test]
    fn resampling_keeps_duration() {
        // One second at 44.1 kHz makes about one second at 48 kHz.
        let mut r = Reblocker::new(44_100, 2);
        let input = vec![0.25f32; 44_100 * 2];
        let out = blocks(&mut r, &input);
        let frames = out.len() * BLOCK_FRAMES;
        assert!((47_000..=48_000).contains(&frames), "{frames}");
        assert!(out.iter().flatten().all(|s| (*s - 0.25).abs() < 1e-6));
    }

    /// Output frames made from `seconds` of stereo input at 48 kHz with `ratio` set.
    fn frames_made(ratio: f64, seconds: usize) -> usize {
        let mut r = Reblocker::new(48_000, 2);
        r.set_ratio(ratio);
        let input = vec![0.5f32; 48_000 * 2 * seconds];
        let n = blocks(&mut r, &input).len();
        n * BLOCK_FRAMES + r.pending_frames()
    }

    #[test]
    fn a_ratio_makes_that_many_more_or_fewer_frames() {
        // Ten seconds of input: 480,000 frames, less the frame the reblocker holds back.
        assert_eq!(frames_made(1.0, 10), 479_999);
        assert!(frames_made(1.0005, 10).abs_diff(480_240) <= 2, "{}", frames_made(1.0005, 10));
        assert!(frames_made(0.9995, 10).abs_diff(479_760) <= 2, "{}", frames_made(0.9995, 10));
    }

    #[test]
    fn a_ratio_is_kept_within_its_limit_and_one_that_is_not_a_number_resets_it() {
        let mut r = Reblocker::new(44_100, 2);
        assert_eq!(r.ratio(), 1.0);
        r.set_ratio(1.5);
        assert_eq!(r.ratio(), 1.0 + MAX_RATIO_OFFSET);
        r.set_ratio(-3.0);
        assert_eq!(r.ratio(), 1.0 - MAX_RATIO_OFFSET);
        r.set_ratio(f64::NAN);
        assert_eq!(r.ratio(), 1.0);
        r.set_ratio(f64::INFINITY);
        assert_eq!(r.ratio(), 1.0);
        // Ten seconds at the upper limit make 0.1% more than at the stated rate.
        assert!(frames_made(2.0, 10).abs_diff(480_480) <= 2, "{}", frames_made(2.0, 10));
    }

    /// Two blocks and one frame of stereo input at 48 kHz, loud (±0.8, the sign changing every
    /// frame) except for silent frames 500 to 699.
    fn loud_with_a_quiet_stretch() -> Vec<f32> {
        (0..=BLOCK_FRAMES * 2)
            .flat_map(|f| {
                let loud = if f % 2 == 0 { 0.8 } else { -0.8 };
                let s = if (500..700).contains(&f) { 0.0 } else { loud };
                [s, s]
            })
            .collect()
    }

    #[test]
    fn a_dropped_run_comes_out_of_the_quietest_stretch() {
        let input = loud_with_a_quiet_stretch();
        let mut r = Reblocker::new(48_000, 2);
        r.adjust(-(MAX_ADJUST_FRAMES as i32));
        let out = blocks(&mut r, &input);
        assert_eq!(r.take_adjusted(), -(MAX_ADJUST_FRAMES as i32));
        assert_eq!(r.take_adjusted(), 0, "taking the count clears it");
        // The quietest stretch of 98 frames starts at frame 500: frames 501 to 596 go, and 500
        // meets 597.
        let kept: Vec<f32> = input[..501 * 2].iter().chain(&input[597 * 2..]).copied().collect();
        assert_eq!(out.len(), 1, "the block that lost the run waits for more frames");
        assert_eq!(out[0], kept[..BLOCK_SAMPLES]);
        assert_eq!(r.pending_frames(), BLOCK_FRAMES * 2 - MAX_ADJUST_FRAMES - BLOCK_FRAMES);
    }

    #[test]
    fn a_block_that_lost_a_run_keeps_the_next_request_for_the_block_after_it() {
        let input = loud_with_a_quiet_stretch();
        let max = MAX_ADJUST_FRAMES as i32;
        let mut r = Reblocker::new(48_000, 2);
        r.adjust(-max);
        // The first input frame only starts the interpolation, so a block and one frame fill it.
        let (first, rest) = input.split_at((BLOCK_FRAMES + 1) * 2);
        assert!(blocks(&mut r, first).is_empty(), "the block that lost the run waits for more frames");
        assert_eq!(r.take_adjusted(), -max);
        // A second request while that block is still short does not take a run out of it too.
        r.adjust(-max);
        let out = blocks(&mut r, rest);
        let kept: Vec<f32> = input[..501 * 2].iter().chain(&input[597 * 2..]).copied().collect();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], kept[..BLOCK_SAMPLES]);
        assert_eq!(r.take_adjusted(), 0, "one run in that block");
        // The request runs in the next block.
        let _ = blocks(&mut r, &input);
        assert_eq!(r.take_adjusted(), -max);
    }

    #[test]
    fn an_inserted_run_goes_into_the_quietest_stretch_and_the_frames_it_pushes_out_start_the_next_block() {
        let input = loud_with_a_quiet_stretch();
        let mut r = Reblocker::new(48_000, 2);
        r.adjust(MAX_ADJUST_FRAMES as i32);
        let out = blocks(&mut r, &input);
        assert_eq!(r.take_adjusted(), MAX_ADJUST_FRAMES as i32);
        // The run goes in the middle of the quietest stretch (frames 500 to 597), between frames
        // 548 and 549, both silent, so it is silent too.
        let silent = vec![0.0f32; MAX_ADJUST_FRAMES * 2];
        let longer: Vec<f32> = input[..549 * 2].iter().chain(&silent).chain(&input[549 * 2..]).copied().collect();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], longer[..BLOCK_SAMPLES]);
        assert_eq!(out[1], longer[BLOCK_SAMPLES..BLOCK_SAMPLES * 2], "the next block starts with the frames the run pushed out");
    }

    #[test]
    fn a_run_inserted_at_the_end_of_a_block_ends_with_it_and_the_next_block_takes_the_next_request() {
        // Loud except for the last 98 frames of the first block, a faint ramp. A run in the middle
        // of that stretch would carry 47 frames into the second block, so the run goes in the
        // middle of the quietest stretch that leaves room for it, after frame 927, and ends with
        // the first block.
        let quiet = BLOCK_FRAMES - MAX_ADJUST_FRAMES - 2..BLOCK_FRAMES;
        let input: Vec<f32> = (0..=BLOCK_FRAMES * 2)
            .flat_map(|f| {
                let loud = if f % 2 == 0 { 0.8 } else { -0.8 };
                let s = if quiet.contains(&f) { (f - quiet.start) as f32 * 1e-5 } else { loud };
                [s, s]
            })
            .collect();
        // The input with a run inserted between frames `at - 1` and `at`.
        let with_run_at = |at: usize| -> Vec<f32> {
            let (a, b) = (input[(at - 1) * 2], input[at * 2]);
            let run = (0..MAX_ADJUST_FRAMES).flat_map(|i| {
                let t = (i + 1) as f32 / (MAX_ADJUST_FRAMES + 1) as f32;
                [a + (b - a) * t; 2]
            });
            input[..at * 2].iter().copied().chain(run).chain(input[at * 2..].iter().copied()).collect()
        };
        let max = MAX_ADJUST_FRAMES as i32;
        let mut r = Reblocker::new(48_000, 2);
        r.adjust(max);
        let (first, rest) = input.split_at((BLOCK_FRAMES + 1) * 2);
        let out = blocks(&mut r, first);
        assert_eq!(r.take_adjusted(), max);
        let at = BLOCK_FRAMES - MAX_ADJUST_FRAMES;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], with_run_at(at)[..BLOCK_SAMPLES], "the whole run is in the first block");
        // The frames the run pushed out start the second block, which holds only the next run: it
        // goes in the middle of the 96 silent frames at its start and the 2 loud frames after them.
        r.adjust(max);
        let out = blocks(&mut r, &rest[..(BLOCK_FRAMES - MAX_ADJUST_FRAMES) * 2]);
        assert_eq!(r.take_adjusted(), max);
        let second = with_run_at(at + (MAX_ADJUST_FRAMES + 2) / 2);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], second[at * 2..at * 2 + BLOCK_SAMPLES], "one run in the second block");
    }

    #[test]
    fn an_inserted_run_is_a_straight_line_between_its_neighbors() {
        // A ramp is quietest at its start; the run there joins the frames on either side.
        let input: Vec<f32> = (0..=BLOCK_FRAMES).flat_map(|f| [f as f32 / 4096.0, -(f as f32) / 4096.0]).collect();
        let mut r = Reblocker::new(48_000, 2);
        r.adjust(3);
        let out = blocks(&mut r, &input);
        // The quietest 5 frames are 0 to 4; the run goes between frames 1 and 2.
        let step = 1.0 / 4096.0 / 4.0;
        let expected = [0.0, 1.0 / 4096.0, 1.0 / 4096.0 + step, 1.0 / 4096.0 + 2.0 * step, 1.0 / 4096.0 + 3.0 * step, 2.0 / 4096.0];
        for (f, want) in expected.iter().enumerate() {
            assert!((out[0][f * 2] - want).abs() < 1e-7, "frame {f}: {} not {want}", out[0][f * 2]);
            assert!((out[0][f * 2 + 1] + want).abs() < 1e-7, "frame {f}, right");
        }
    }

    #[test]
    fn an_adjustment_is_kept_within_its_limit_and_zero_cancels_it() {
        let mut r = Reblocker::new(48_000, 2);
        r.adjust(10_000);
        let _ = blocks(&mut r, &loud_with_a_quiet_stretch());
        assert_eq!(r.take_adjusted(), MAX_ADJUST_FRAMES as i32);
        r.adjust(-5);
        r.adjust(0);
        let _ = blocks(&mut r, &loud_with_a_quiet_stretch());
        assert_eq!(r.take_adjusted(), 0);
    }

    #[test]
    fn adjusting_every_block_keeps_the_same_buffer() {
        let mut r = Reblocker::new(48_000, 2);
        let (capacity, at) = (r.block.capacity(), r.block.as_ptr());
        let input = loud_with_a_quiet_stretch();
        for i in 0..200 {
            r.adjust(if i % 2 == 0 { MAX_ADJUST_FRAMES as i32 } else { -(MAX_ADJUST_FRAMES as i32) });
            r.push(&input, |b| assert_eq!(b.len(), BLOCK_SAMPLES));
            assert_eq!((r.block.capacity(), r.block.as_ptr()), (capacity, at), "after {i} pushes");
        }
    }

    #[test]
    fn many_channels_take_the_first_two_and_bad_samples_are_silenced() {
        let mut r = Reblocker::new(48_000, 6);
        let mut input = Vec::new();
        for _ in 0..=BLOCK_FRAMES {
            input.extend_from_slice(&[0.5, f32::NAN, 0.9, 0.9, 0.9, 0.9]);
        }
        let out = blocks(&mut r, &input);
        assert_eq!(out[0][0], 0.5);
        assert_eq!(out[0][1], 0.0);
    }
}

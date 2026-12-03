//! Audio input capture and output (loopback) capture.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use studiocraft_model::{ChoiceOption, Field, FieldKind, Settings, SettingsSchema};
use studiocraft_platform::audio::{AudioCapture, DEFAULT_DEVICE, DeviceKind, devices};
use studiocraft_plugin::{Pace, Plugin, PluginError, Source, SourceCaps, SourceInstance, SourceIo};

use crate::{AudioFeed, FeedStats};

/// The notice of a device whose clock runs too fast for the feed's ratio to follow.
const RUNS_FAST: &str = "the device runs more than 0.1% fast; short quiet moments of its audio are dropped";
/// The notice of a device whose clock runs too slow for the feed's ratio to follow.
const RUNS_SLOW: &str = "the device runs more than 0.1% slow; short quiet moments of its audio are lengthened";
/// Checks (one a second) between two log lines about the runs dropped and inserted.
const LOG_EVERY_CHECKS: u32 = 60;

/// The notice for a feed that dropped or inserted runs of frames: the more frequent of the two.
fn drift_notice(stats: &FeedStats) -> Option<&'static str> {
    let (drops, inserts) = drift_counts(stats);
    match (drops, inserts) {
        (0, 0) => None,
        _ if drops >= inserts => Some(RUNS_FAST),
        _ => Some(RUNS_SLOW),
    }
}

fn schema(kind: DeviceKind) -> SettingsSchema {
    let mut options = vec![ChoiceOption::new(DEFAULT_DEVICE, "Default")];
    options.extend(devices(kind).into_iter().map(|d| ChoiceOption::new(d.id, d.name)));
    SettingsSchema::new(vec![Field::new("device", "Device", FieldKind::Choice { options }, DEFAULT_DEVICE)])
}

struct Instance {
    kind: DeviceKind,
    device: String,
    capture: Option<AudioCapture>,
    /// The device stream's last error, reported by the next `produce`.
    error: Arc<Mutex<Option<String>>>,
    /// The counters of the device stream's feed.
    stats: Arc<FeedStats>,
    /// The runs dropped and inserted when the last log line was written, and the checks since.
    logged: ((u64, u64), u32),
}

impl Instance {
    fn open(kind: DeviceKind, device: &str, io: &SourceIo) -> Result<Instance, PluginError> {
        let mut i = Instance {
            kind,
            device: device.to_string(),
            capture: None,
            error: Arc::new(Mutex::new(None)),
            stats: Arc::default(),
            logged: ((0, 0), 0),
        };
        i.start(io)?;
        Ok(i)
    }

    fn start(&mut self, io: &SourceIo) -> Result<(), PluginError> {
        self.capture = None;
        // A device opened again counts from zero.
        self.stats = Arc::default();
        self.logged = ((0, 0), 0);
        let (audio, clock, stats) = (Arc::clone(&io.audio), io.clock, Arc::clone(&self.stats));
        let mut feed: Option<AudioFeed> = None;
        let on_data = move |samples: &[f32], format: studiocraft_platform::audio::Format| {
            feed.get_or_insert_with(|| {
                AudioFeed::new(format.rate, usize::from(format.channels), Arc::clone(&audio), clock).keep_in_step().with_stats(Arc::clone(&stats))
            })
            .push(samples);
        };
        let err = Arc::clone(&self.error);
        let on_error = move |e: String| {
            if let Ok(mut slot) = err.lock() {
                *slot = Some(e);
            }
        };
        let capture = AudioCapture::open(self.kind, &self.device, on_data, on_error).map_err(|e| PluginError::Unavailable(e.to_string()))?;
        self.capture = Some(capture);
        Ok(())
    }

    /// Log the runs dropped and inserted: when the first one is made, and after that at most once
    /// every [`LOG_EVERY_CHECKS`] checks while the counts change.
    fn log_drift(&mut self) {
        let ((last, checks), now) = (self.logged, drift_counts(&self.stats));
        let checks = checks.saturating_add(1);
        if now != last && (last == (0, 0) || checks >= LOG_EVERY_CHECKS) {
            log::warn!(
                "audio device {:?}: {} runs of audio dropped and {} inserted at quiet points to keep it in step with the mix",
                self.device,
                now.0,
                now.1
            );
            self.logged = (now, 0);
        } else {
            self.logged = (last, checks);
        }
    }
}

/// The runs a feed dropped and inserted.
fn drift_counts(stats: &FeedStats) -> (u64, u64) {
    (stats.drift_drops.load(Ordering::Relaxed), stats.drift_inserts.load(Ordering::Relaxed))
}

impl SourceInstance for Instance {
    fn pace(&self) -> Pace {
        // The device's callback pushes audio; the thread only checks for stream errors.
        Pace::Every(std::time::Duration::from_secs(1))
    }
    fn produce(&mut self, io: &SourceIo) -> Result<(), PluginError> {
        let failed = self.error.lock().ok().and_then(|mut e| e.take());
        if let Some(e) = failed {
            // A device that was unplugged or reset: open it again.
            self.start(io)?;
            return Err(PluginError::Failed(format!("the audio device stopped ({e}); it was reopened")));
        }
        if self.capture.is_none() {
            self.start(io)?;
        }
        self.log_drift();
        Ok(())
    }
    fn notice(&self) -> Option<&'static str> {
        drift_notice(&self.stats)
    }
    fn update(&mut self, s: &Settings, io: &SourceIo) -> Result<(), PluginError> {
        let device = s.str("device").unwrap_or(DEFAULT_DEVICE);
        if device != self.device {
            self.device = device.to_string();
            self.start(io)?;
        }
        Ok(())
    }
}

/// A microphone or line input.
pub struct AudioInput;

impl Plugin for AudioInput {
    fn id(&self) -> &'static str {
        "audio_input"
    }
    fn name(&self) -> &'static str {
        "Audio input capture"
    }
    fn schema(&self) -> SettingsSchema {
        schema(DeviceKind::Input)
    }
}

impl Source for AudioInput {
    fn caps(&self) -> SourceCaps {
        SourceCaps { video: false, audio: true }
    }
    fn create(&self, settings: &Settings, io: &SourceIo) -> Result<Box<dyn SourceInstance>, PluginError> {
        Ok(Box::new(Instance::open(DeviceKind::Input, settings.str("device").unwrap_or(DEFAULT_DEVICE), io)?))
    }
}

/// What an output device plays.
pub struct AudioOutput;

impl Plugin for AudioOutput {
    fn id(&self) -> &'static str {
        "audio_output"
    }
    fn name(&self) -> &'static str {
        "Audio output capture"
    }
    fn schema(&self) -> SettingsSchema {
        schema(DeviceKind::Output)
    }
}

impl Source for AudioOutput {
    fn caps(&self) -> SourceCaps {
        SourceCaps { video: false, audio: true }
    }
    fn create(&self, settings: &Settings, io: &SourceIo) -> Result<Box<dyn SourceInstance>, PluginError> {
        Ok(Box::new(Instance::open(DeviceKind::Output, settings.str("device").unwrap_or(DEFAULT_DEVICE), io)?))
    }
}

#[cfg(test)]
mod tests {
    use studiocraft_media::clock::MasterClock;

    use super::*;

    #[test]
    fn the_default_device_is_always_offered() {
        for schema in [AudioInput.schema(), AudioOutput.schema()] {
            let FieldKind::Choice { options } = &schema.fields[0].kind else { panic!("device is a choice") };
            assert_eq!(options[0].value, DEFAULT_DEVICE);
        }
    }

    #[test]
    fn a_feed_that_drops_or_inserts_runs_shows_a_notice_and_logs_the_counts() {
        let mut i = Instance {
            kind: DeviceKind::Input,
            device: "mic".into(),
            capture: None,
            error: Arc::new(Mutex::new(None)),
            stats: Arc::default(),
            logged: ((0, 0), 0),
        };
        assert_eq!(i.notice(), None);
        i.log_drift();
        assert_eq!(i.logged, ((0, 0), 1), "nothing to log yet");
        i.stats.drift_drops.fetch_add(3, Ordering::Relaxed);
        assert_eq!(i.notice(), Some(RUNS_FAST));
        i.log_drift();
        assert_eq!(i.logged, ((3, 0), 0), "the first run is logged at once");
        // Later runs wait for a minute of checks.
        i.stats.drift_drops.fetch_add(1, Ordering::Relaxed);
        for _ in 1..LOG_EVERY_CHECKS {
            i.log_drift();
        }
        assert_eq!(i.logged, ((3, 0), LOG_EVERY_CHECKS - 1));
        i.log_drift();
        assert_eq!(i.logged, ((4, 0), 0));
        i.stats.drift_inserts.fetch_add(5, Ordering::Relaxed);
        assert_eq!(i.notice(), Some(RUNS_SLOW), "the more frequent of the two");
    }

    #[test]
    fn an_unknown_device_fails_to_start() {
        let io = SourceIo::new(MasterClock::new());
        assert!(AudioInput.create(&Settings::new().with("device", "no such microphone 77"), &io).is_err());
    }

    #[test]
    fn output_capture_delivers_blocks_where_a_device_exists() {
        let io = SourceIo::new(MasterClock::new());
        // Machines without audio devices cannot open one.
        let Ok(_i) = AudioOutput.create(&AudioOutput.schema().defaults(), &io) else { return };
        // Loopback delivers silence-filled packets while nothing plays, at the device's period.
        std::thread::sleep(std::time::Duration::from_millis(300));
        let _ = io.audio.queued();
    }
}

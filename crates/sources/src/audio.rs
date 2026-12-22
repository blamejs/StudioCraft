//! Audio input capture and output (loopback) capture.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use studiocraft_model::{ChoiceOption, Field, FieldKind, Settings, SettingsSchema};
use studiocraft_platform::audio::{AudioCapture, DEFAULT_DEVICE, DeviceInfo, DeviceKind, devices};
use studiocraft_plugin::{Pace, Plugin, PluginError, Source, SourceCaps, SourceInstance, SourceIo};

use crate::{AudioFeed, FeedStats};

/// The notice of a device whose clock runs too fast for the feed's ratio to follow.
const RUNS_FAST: &str = "the device runs more than 0.1% fast; short quiet moments of its audio are dropped";
/// The notice of a device whose clock runs too slow for the feed's ratio to follow.
const RUNS_SLOW: &str = "the device runs more than 0.1% slow; short quiet moments of its audio are lengthened";
/// Checks (one a second) between two log lines about the runs dropped and inserted.
const LOG_EVERY_CHECKS: u32 = 60;
/// Checks (one a second) from the first run to a later one before the notice is shown. A device
/// that loses or gains a few blocks of audio once has its runs made within a few seconds.
const NOTICE_AFTER_CHECKS: u32 = 30;
/// Checks (one a second) without a run dropped or inserted after which the notice goes away.
const NOTICE_CHECKS: u32 = 300;

/// Runs dropped or inserted at checks no more than [`NOTICE_CHECKS`] apart.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Runs {
    /// The notice for the runs the last check found.
    notice: &'static str,
    /// Checks from the first of these runs to the last.
    span: u32,
    /// Checks since the last of them.
    quiet: u32,
}

/// The settings with `list` as the devices.
fn schema(list: Vec<DeviceInfo>) -> SettingsSchema {
    let mut options = vec![ChoiceOption::new(DEFAULT_DEVICE, "Default")];
    options.extend(list.into_iter().map(|d| ChoiceOption::new(d.id, d.name)));
    SettingsSchema::new(vec![Field::new("device", "Device", FieldKind::Choice { options }, DEFAULT_DEVICE)])
}

/// A value for a list of devices that changes when the Device list [`schema`] gives for it does.
fn stamp(list: &[DeviceInfo]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for d in list {
        (&d.id, &d.name).hash(&mut h);
    }
    h.finish()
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
    /// The runs dropped and inserted at the last check.
    seen: (u64, u64),
    /// The runs seen lately.
    runs: Option<Runs>,
}

impl Instance {
    fn new(kind: DeviceKind, device: &str) -> Instance {
        Instance {
            kind,
            device: device.to_string(),
            capture: None,
            error: Arc::new(Mutex::new(None)),
            stats: Arc::default(),
            logged: ((0, 0), 0),
            seen: (0, 0),
            runs: None,
        }
    }

    fn open(kind: DeviceKind, device: &str, io: &SourceIo) -> Result<Instance, PluginError> {
        let mut i = Instance::new(kind, device);
        i.start(io)?;
        Ok(i)
    }

    fn start(&mut self, io: &SourceIo) -> Result<(), PluginError> {
        self.capture = None;
        // A device opened again counts from zero.
        self.stats = Arc::default();
        (self.logged, self.seen, self.runs) = (((0, 0), 0), (0, 0), None);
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

    /// Note runs dropped or inserted since the last check: the device runs fast when more were
    /// dropped than inserted, and slow otherwise. Runs [`NOTICE_CHECKS`] checks after the last
    /// ones start a new stretch.
    fn watch_drift(&mut self) {
        let now = drift_counts(&self.stats);
        if now != self.seen {
            let (drops, inserts) = (now.0.saturating_sub(self.seen.0), now.1.saturating_sub(self.seen.1));
            let notice = if drops >= inserts { RUNS_FAST } else { RUNS_SLOW };
            let span = self.runs.map_or(0, |r| r.span.saturating_add(r.quiet).saturating_add(1));
            self.runs = Some(Runs { notice, span, quiet: 0 });
            self.seen = now;
        } else if let Some(runs) = self.runs.as_mut() {
            runs.quiet += 1;
            if runs.quiet >= NOTICE_CHECKS {
                self.runs = None;
            }
        }
    }

    /// The notice for runs that have gone on for [`NOTICE_AFTER_CHECKS`] checks or more.
    fn drift_notice(&self) -> Option<&'static str> {
        self.runs.filter(|r| r.span >= NOTICE_AFTER_CHECKS).map(|r| r.notice)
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
        self.watch_drift();
        Ok(())
    }
    fn notice(&self) -> Option<&'static str> {
        self.drift_notice()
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
        schema(devices(DeviceKind::Input))
    }
    /// Changes when an input device is plugged in or out.
    fn lists_stamp(&self) -> Option<u64> {
        self.stamp_with(devices)
    }
}

impl AudioInput {
    /// The stamp of the input devices `list` gives for each kind.
    fn stamp_with(&self, list: impl FnOnce(DeviceKind) -> Vec<DeviceInfo>) -> Option<u64> {
        Some(stamp(&list(DeviceKind::Input)))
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
        schema(devices(DeviceKind::Output))
    }
    /// Changes when an output device is plugged in or out.
    fn lists_stamp(&self) -> Option<u64> {
        self.stamp_with(devices)
    }
}

impl AudioOutput {
    /// The stamp of the output devices `list` gives for each kind.
    fn stamp_with(&self, list: impl FnOnce(DeviceKind) -> Vec<DeviceInfo>) -> Option<u64> {
        Some(stamp(&list(DeviceKind::Output)))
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
    fn a_feed_that_drops_or_inserts_runs_logs_the_counts() {
        let mut i = Instance::new(DeviceKind::Input, "mic");
        i.log_drift();
        assert_eq!(i.logged, ((0, 0), 1), "nothing to log yet");
        i.stats.drift_drops.fetch_add(3, Ordering::Relaxed);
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
    }

    #[test]
    fn the_notice_names_the_latest_runs_and_goes_away_once_they_stop() {
        let mut i = Instance::new(DeviceKind::Input, "mic");
        i.watch_drift();
        assert_eq!(i.notice(), None, "no runs yet");
        // Runs made over a few checks only, as for a device that lost some audio once.
        for _ in 0..5 {
            i.stats.drift_inserts.fetch_add(2, Ordering::Relaxed);
            i.watch_drift();
        }
        assert_eq!(i.notice(), None, "runs over 4 checks");
        for _ in 0..NOTICE_CHECKS {
            i.watch_drift();
        }
        assert_eq!(i.runs, None, "the stretch of runs is over");
        // Runs that go on: one every 10 checks.
        i.stats.drift_drops.fetch_add(3, Ordering::Relaxed);
        i.watch_drift();
        for n in 1..=3 {
            assert_eq!(i.notice(), None, "runs over {} checks", (n - 1) * 10);
            for _ in 1..10 {
                i.watch_drift();
            }
            i.stats.drift_drops.fetch_add(1, Ordering::Relaxed);
            i.watch_drift();
        }
        assert_eq!(i.notice(), Some(RUNS_FAST), "runs over 30 checks");
        // Runs inserted since the last check, though fewer than were dropped in all, mean slow.
        i.stats.drift_inserts.fetch_add(2, Ordering::Relaxed);
        i.watch_drift();
        assert_eq!(i.notice(), Some(RUNS_SLOW));
        // A device back within the limit makes no more runs, and the notice goes away.
        for _ in 1..NOTICE_CHECKS {
            i.watch_drift();
        }
        assert_eq!(i.notice(), Some(RUNS_SLOW), "until the checks without a run add up");
        i.watch_drift();
        assert_eq!(i.notice(), None);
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

    fn device(id: &str, name: &str) -> DeviceInfo {
        DeviceInfo { id: id.into(), name: name.into(), default: false }
    }

    /// The device ids the Device list offers for `list`.
    fn offered(list: &[DeviceInfo]) -> Vec<String> {
        let schema = schema(list.to_vec());
        let FieldKind::Choice { options } = &schema.fields[0].kind else { panic!("device is a choice") };
        options.iter().map(|o| o.value.as_str().unwrap_or_default().to_string()).collect()
    }

    /// A system with one input device and one output device.
    fn system(kind: DeviceKind) -> Vec<DeviceInfo> {
        match kind {
            DeviceKind::Input => vec![device("mic", "Microphone")],
            DeviceKind::Output => vec![device("speakers", "Speakers")],
        }
    }

    #[test]
    fn the_audio_sources_are_watched_for_devices_plugged_in_or_out() {
        let (inputs, outputs) = (Some(stamp(&system(DeviceKind::Input))), Some(stamp(&system(DeviceKind::Output))));
        assert_eq!([AudioInput.stamp_with(system), AudioOutput.stamp_with(system)], [inputs, outputs], "each source stamps its own kind");
        // The system's lists can change between two calls, so the sources' own stamps are only
        // checked for a value.
        assert_eq!([AudioInput.lists_stamp().is_some(), AudioOutput.lists_stamp().is_some()], [true, true], "input and output devices");
    }

    #[test]
    fn a_device_plugged_in_while_the_window_is_open_is_listed() {
        let mut list = vec![device("mic", "Microphone")];
        let seen = stamp(&list);
        list.push(device("usb", "USB headset"));
        assert_ne!(stamp(&list), seen, "the window reads the lists again");
        assert_eq!(offered(&list), [DEFAULT_DEVICE, "mic", "usb"]);
    }

    #[test]
    fn a_device_unplugged_while_the_window_is_open_leaves_the_list() {
        let mut list = vec![device("mic", "Microphone"), device("usb", "USB headset")];
        let seen = stamp(&list);
        list.retain(|d| d.id != "usb");
        assert_ne!(stamp(&list), seen, "the window reads the lists again");
        assert_eq!(offered(&list), [DEFAULT_DEVICE, "mic"]);
        assert_ne!(stamp(&[]), seen, "the last device unplugged");
    }

    #[test]
    fn the_same_devices_listed_again_do_not_read_the_lists_again() {
        let seen = stamp(&[device("mic", "Microphone"), device("usb", "USB headset")]);
        assert_eq!(stamp(&[device("mic", "Microphone"), device("usb", "USB headset")]), seen);
        assert_ne!(stamp(&[device("mic", "Microphone"), device("usb", "Headset")]), seen, "a name the list shows changed");
        assert_ne!(stamp(&[device("usb", "USB headset"), device("mic", "Microphone")]), seen, "another default device comes first");
    }
}

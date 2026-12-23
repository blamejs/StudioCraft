//! Audio input capture and output (loopback) capture.

use std::sync::{Arc, Mutex};

use studiocraft_media::message;
use studiocraft_media::message::Value;
use studiocraft_model::{ChoiceOption, Field, FieldKind, Settings, SettingsSchema};
use studiocraft_platform::PlatformError;
use studiocraft_platform::audio::{AudioCapture, DEFAULT_DEVICE, DeviceInfo, DeviceKind, Format, devices};
use studiocraft_plugin::{Message, Pace, Plugin, PluginError, Source, SourceCaps, SourceInstance, SourceIo};

use crate::drift::DriftWatch;
use crate::{AudioFeed, unavailable};

/// Why a capture on Linux stopped, given in place of the sound server's own text.
const OWN_REASONS: [&str; 2] = ["the audio stream failed", "the audio stream ended"];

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

/// An open device; [`AudioCapture`] in the app. Dropping it closes the device.
trait Capture: Sized {
    fn open(
        kind: DeviceKind,
        device: &str,
        on_data: impl FnMut(&[f32], Format) + Send + 'static,
        on_error: impl FnMut(String) + Send + 'static,
    ) -> Result<Self, PlatformError>;
}

impl Capture for AudioCapture {
    fn open(
        kind: DeviceKind,
        device: &str,
        on_data: impl FnMut(&[f32], Format) + Send + 'static,
        on_error: impl FnMut(String) + Send + 'static,
    ) -> Result<Self, PlatformError> {
        AudioCapture::open(kind, device, on_data, on_error)
    }
}

struct Instance<C: Capture> {
    kind: DeviceKind,
    device: String,
    capture: Option<C>,
    /// The device stream's last error, reported by the next `produce`.
    error: Arc<Mutex<Option<String>>>,
    /// The watch on the runs the device stream's feed drops and inserts.
    drift: DriftWatch,
}

/// The watch on a new stream of `device`, which `produce` checks once a second.
fn drift_watch(device: &str) -> DriftWatch {
    DriftWatch::new(format!("audio device {device:?}"), 1, Arc::default())
}

impl<C: Capture> Instance<C> {
    fn new(kind: DeviceKind, device: &str) -> Self {
        Instance { kind, device: device.to_string(), capture: None, error: Arc::new(Mutex::new(None)), drift: drift_watch(device) }
    }

    /// The source of `settings` on a device of `kind`, with the device open.
    fn open(kind: DeviceKind, settings: &Settings, io: &SourceIo) -> Result<Self, PluginError> {
        let mut i = Instance::new(kind, settings.str("device").unwrap_or(DEFAULT_DEVICE));
        i.start(io)?;
        Ok(i)
    }

    fn start(&mut self, io: &SourceIo) -> Result<(), PluginError> {
        self.capture = None;
        // A device opened again counts from zero.
        self.drift = drift_watch(&self.device);
        let (audio, clock, stats) = (Arc::clone(&io.audio), io.clock, Arc::clone(&self.drift.stats));
        let mut feed: Option<AudioFeed> = None;
        let on_data = move |samples: &[f32], format: Format| {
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
        let capture = C::open(self.kind, &self.device, on_data, on_error).map_err(unavailable)?;
        self.capture = Some(capture);
        Ok(())
    }
}

impl<C: Capture> SourceInstance for Instance<C> {
    fn pace(&self) -> Pace {
        // The device's callback pushes audio; the thread only checks for stream errors.
        Pace::Every(std::time::Duration::from_secs(1))
    }
    fn produce(&mut self, io: &SourceIo) -> Result<(), PluginError> {
        let failed = self.error.lock().ok().and_then(|mut e| e.take());
        if let Some(e) = failed {
            // A device that was unplugged or reset: open it again.
            self.start(io)?;
            // The reason is the system's text, or one of the app's own, which is translated.
            let why = if OWN_REASONS.contains(&e.as_str()) { Message::plain(e).into() } else { Value::Text(e) };
            return Err(PluginError::Message(message!("the audio device stopped ({error}); it was reopened").with("error", why)));
        }
        if self.capture.is_none() {
            self.start(io)?;
        }
        self.drift.check();
        Ok(())
    }
    fn notice(&self) -> Option<&'static str> {
        self.drift.notice()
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

    fn instance<C: Capture>(settings: &Settings, io: &SourceIo) -> Result<Instance<C>, PluginError> {
        Instance::open(DeviceKind::Input, settings, io)
    }
}

impl Source for AudioInput {
    fn caps(&self) -> SourceCaps {
        SourceCaps { video: false, audio: true }
    }
    fn create(&self, settings: &Settings, io: &SourceIo) -> Result<Box<dyn SourceInstance>, PluginError> {
        Ok(Box::new(AudioInput::instance::<AudioCapture>(settings, io)?))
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

    fn instance<C: Capture>(settings: &Settings, io: &SourceIo) -> Result<Instance<C>, PluginError> {
        Instance::open(DeviceKind::Output, settings, io)
    }
}

impl Source for AudioOutput {
    fn caps(&self) -> SourceCaps {
        SourceCaps { video: false, audio: true }
    }
    fn create(&self, settings: &Settings, io: &SourceIo) -> Result<Box<dyn SourceInstance>, PluginError> {
        Ok(Box::new(AudioOutput::instance::<AudioCapture>(settings, io)?))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::Ordering;

    use studiocraft_media::audio::{BLOCK_FRAMES, SAMPLE_RATE};
    use studiocraft_media::clock::MasterClock;

    use super::*;
    use crate::drift::{NOTICE_AFTER_SECONDS, RUNS_SLOW};

    /// A device that sends what a test gives it, while the source keeps it open and until it stops.
    struct FakeDevice {
        kind: DeviceKind,
        id: String,
        on_data: RefCell<Box<dyn FnMut(&[f32], Format)>>,
        on_error: RefCell<Box<dyn FnMut(String)>>,
        stopped: Cell<bool>,
    }

    impl FakeDevice {
        /// Send one packet of interleaved samples, as a device's thread does.
        fn send(&self, samples: &[f32], format: Format) {
            assert!(!self.stopped.get(), "a device that stopped sends nothing");
            (self.on_data.borrow_mut())(samples, format);
        }

        /// Stop for good, as a device that was unplugged does.
        fn stop(&self, why: &str) {
            self.stopped.set(true);
            (self.on_error.borrow_mut())(why.into());
        }
    }

    impl Capture for FakeDevice {
        fn open(
            kind: DeviceKind,
            device: &str,
            on_data: impl FnMut(&[f32], Format) + Send + 'static,
            on_error: impl FnMut(String) + Send + 'static,
        ) -> Result<Self, PlatformError> {
            let (on_data, on_error) = (RefCell::new(Box::new(on_data) as _), RefCell::new(Box::new(on_error) as _));
            Ok(FakeDevice { kind, id: device.into(), on_data, on_error, stopped: Cell::new(false) })
        }
    }

    #[test]
    fn the_default_device_is_always_offered() {
        for schema in [AudioInput.schema(), AudioOutput.schema()] {
            let FieldKind::Choice { options } = &schema.fields[0].kind else { panic!("device is a choice") };
            assert_eq!(options[0].value, DEFAULT_DEVICE);
        }
    }

    #[test]
    fn a_device_whose_runs_go_on_has_a_notice_until_it_is_opened_again() {
        let io = SourceIo::new(MasterClock::new());
        let mut source = AudioInput::instance::<FakeDevice>(&Settings::new().with("device", "mic"), &io).unwrap();
        // One run a second, and one check, while the device keeps up its pace.
        for second in 0..NOTICE_AFTER_SECONDS {
            source.drift.stats.drift_inserts.fetch_add(1, Ordering::Relaxed);
            source.drift.stats.drift_held_ms.store(i64::from(second) * 1000, Ordering::Relaxed);
            source.produce(&io).unwrap();
            assert_eq!(source.notice(), None, "runs over {second} seconds");
        }
        source.drift.stats.drift_inserts.fetch_add(1, Ordering::Relaxed);
        source.drift.stats.drift_held_ms.store(i64::from(NOTICE_AFTER_SECONDS) * 1000, Ordering::Relaxed);
        source.produce(&io).unwrap();
        assert_eq!(source.notice(), Some(RUNS_SLOW), "runs over a minute");
        source.update(&Settings::new().with("device", "headset"), &io).unwrap();
        source.produce(&io).unwrap();
        assert_eq!((source.notice(), source.drift.counts()), (None, (0, 0)), "another device starts at zero");
    }

    #[test]
    fn an_unknown_device_fails_to_start() {
        let io = SourceIo::new(MasterClock::new());
        assert!(AudioInput.create(&Settings::new().with("device", "no such microphone 77"), &io).is_err());
    }

    /// The blocks in [`sound`]. With five blocks in one packet the queue holds two and a half on
    /// average, where a feed that keeps in step starts it, so the feed adds no silent blocks and
    /// drops none.
    const SENT_BLOCKS: usize = 5;

    /// The left and right samples a device sends, different in every frame.
    fn sound() -> Vec<[f32; 2]> {
        (1..=SENT_BLOCKS * BLOCK_FRAMES).map(|f| f as f32 / 8192.0).map(|v| [v, -v]).collect()
    }

    /// The packet of a device that sends the first `channels` channels of [`sound`]. It ends with
    /// one more frame, since the feed keeps the last frame it was sent until the next one arrives.
    fn packet(channels: usize) -> Vec<f32> {
        sound().iter().chain([&[0.0; 2]]).flat_map(|f| f[..channels].to_vec()).collect()
    }

    /// The samples of every block the mixer can read, a frame at a time.
    fn heard(io: &SourceIo) -> Vec<[f32; 2]> {
        let blocks: Vec<_> = std::iter::from_fn(|| io.audio.pop()).collect();
        blocks.iter().flat_map(|b| b.samples.as_chunks().0).copied().collect()
    }

    #[test]
    fn output_capture_delivers_blocks_where_a_device_exists() {
        let io = SourceIo::new(MasterClock::new());
        let source = AudioOutput::instance::<FakeDevice>(&Settings::new().with("device", "speakers"), &io).unwrap();
        let device = source.capture.as_ref().unwrap();
        assert_eq!((device.kind, device.id.as_str()), (DeviceKind::Output, "speakers"));
        assert_eq!(heard(&io), Vec::<[f32; 2]>::new(), "the device has sent nothing");
        device.send(&packet(2), Format { rate: SAMPLE_RATE, channels: 2 });
        assert_eq!(heard(&io), sound());
    }

    #[test]
    fn input_capture_plays_a_one_channel_microphone_on_both_sides() {
        let io = SourceIo::new(MasterClock::new());
        let source = AudioInput::instance::<FakeDevice>(&Settings::new().with("device", "mic"), &io).unwrap();
        let device = source.capture.as_ref().unwrap();
        assert_eq!((device.kind, device.id.as_str()), (DeviceKind::Input, "mic"));
        device.send(&packet(1), Format { rate: SAMPLE_RATE, channels: 1 });
        let both: Vec<[f32; 2]> = sound().iter().map(|f| [f[0], f[0]]).collect();
        assert_eq!(heard(&io), both);
    }

    #[test]
    fn a_device_that_stops_is_reported_and_opened_again() {
        let io = SourceIo::new(MasterClock::new());
        let mut source = AudioOutput::instance::<FakeDevice>(&Settings::new().with("device", "speakers"), &io).unwrap();
        assert_eq!(source.produce(&io), Ok(()));
        source.capture.as_ref().unwrap().stop("unplugged");
        let why = source.produce(&io).map_err(Message::from);
        let stopped = message!("the audio device stopped ({error}); it was reopened");
        assert_eq!(why, Err(stopped.clone().with("error", "unplugged".to_string())), "the system's reason is a value");
        assert_eq!(why.map_err(|e| e.to_string()), Err("the audio device stopped (unplugged); it was reopened".into()));
        source.capture.as_ref().unwrap().stop("the audio stream ended");
        let own = stopped.with("error", Message::plain("the audio stream ended"));
        assert_eq!(source.produce(&io), Err(PluginError::Message(own)), "the app's own reason is a message");
        let device = source.capture.as_ref().unwrap();
        assert_eq!((device.kind, device.id.as_str()), (DeviceKind::Output, "speakers"));
        device.send(&packet(2), Format { rate: SAMPLE_RATE, channels: 2 });
        assert_eq!(heard(&io), sound(), "the sound of the device opened again");
        assert_eq!(source.produce(&io), Ok(()), "reported once");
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

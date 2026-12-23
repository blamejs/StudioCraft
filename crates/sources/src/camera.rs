//! Camera capture.

use std::sync::Arc;
use std::time::{Duration, Instant};

use studiocraft_media::video::VideoFrame;
use studiocraft_model::{ChoiceOption, Field, FieldKind, Settings, SettingsSchema};
use studiocraft_platform::PlatformError;
use studiocraft_platform::camera::{self, CameraCapture, CameraFormat, CameraInfo, Watch, best_match};
use studiocraft_plugin::{Pace, Plugin, PluginError, Source, SourceCaps, SourceInstance, SourceIo, VideoContent};

/// How long a camera that failed waits before it is opened again.
const REOPEN: Duration = Duration::from_secs(2);

/// How long a streaming camera may send nothing before it counts as lost.
const STALL: Duration = Duration::from_secs(5);

/// How often per second the source looks for a new frame when no format is chosen, unless its
/// camera streams faster.
const DEFAULT_FPS: u32 = 60;

/// The format setting, `None` for the camera's default.
fn format_of(s: &Settings) -> Option<CameraFormat> {
    s.str("format").and_then(CameraFormat::parse)
}

/// What the source does with its camera; [`CameraCapture`] in the app.
trait Camera: Sized {
    fn open(device: &str, format: Option<CameraFormat>) -> Result<Self, PlatformError>;
    fn grab(&mut self, frame: &mut VideoFrame) -> Result<(), PlatformError>;
    /// The format the camera is open in, when it differs from the one asked for.
    fn other_format(&self) -> Option<CameraFormat>;
    /// The frames per second the camera streams at, once known.
    fn fps(&self) -> Option<u32>;
    /// What tells when a camera is plugged in or out, where the system reports it.
    fn watch() -> Option<Arc<Watch>>;
    /// The listed camera the capture chose, once it has.
    fn camera(&self) -> Option<CameraInfo>;
}

impl Camera for CameraCapture {
    fn watch() -> Option<Arc<Watch>> {
        camera::watch()
    }
    fn camera(&self) -> Option<CameraInfo> {
        CameraCapture::camera(self).cloned()
    }
    fn open(device: &str, format: Option<CameraFormat>) -> Result<Self, PlatformError> {
        CameraCapture::open(device, format)
    }
    fn grab(&mut self, frame: &mut VideoFrame) -> Result<(), PlatformError> {
        CameraCapture::grab(self, frame)
    }
    fn other_format(&self) -> Option<CameraFormat> {
        CameraCapture::other_format(self)
    }
    fn fps(&self) -> Option<u32> {
        CameraCapture::fps(self)
    }
}

/// The note the source shows while its camera is open in another format than its own: another
/// source opened the camera first, and both show it in that format. The source keeps working.
const SHARED_FORMAT: &str = "the camera is already open in another format";

/// Why the source shows nothing while the system does not list its camera.
const NOT_CONNECTED: &str = "the camera is not connected";

/// A camera that is opened again while it fails. Where the system reports cameras plugged in or
/// out, an unplugged camera is closed at once and opened when it is plugged in again.
struct Instance<C: Camera> {
    device: String,
    format: Option<CameraFormat>,
    cap: Option<C>,
    retry_at: Instant,
    /// When the last frame arrived, or when the camera started sending.
    last_frame: Instant,
    /// Why the camera is closed, reported until it opens again.
    error: Option<PluginError>,
    watch: Option<Arc<Watch>>,
    /// The watch's generation `listed` was read at; `None` to read it again.
    seen: Option<u64>,
    /// Whether the watch lists the camera: the one the open capture chose, or while the camera is
    /// closed or the capture has not chosen yet, one that matches the setting. `None` when the
    /// watch does not know.
    listed: Option<bool>,
    /// Whether `listed` was read for the camera the open capture chose. Until the capture has
    /// chosen, `listed` is read again at every frame where it then has.
    by_choice: bool,
    /// The watch's count of unplug notices just before the camera was last opened or tried at
    /// once, so a notice that arrives while the camera opens counts after it.
    unplugs: Option<u64>,
}

impl<C: Camera> Instance<C> {
    fn new(s: &Settings, now: Instant) -> Self {
        let mut i = Instance {
            device: String::new(),
            format: None,
            cap: None,
            retry_at: now,
            last_frame: now,
            error: None,
            watch: C::watch(),
            seen: None,
            listed: None,
            by_choice: false,
            unplugs: None,
        };
        i.set(s, now);
        i
    }

    /// Read again whether the watch lists the camera, when the cameras changed since the last
    /// read or `seen` was cleared, and when an open capture has chosen its camera since the last
    /// read. Otherwise only an atomic is read. Gives whether a closed source just found a camera
    /// that matches its setting listed. An open capture's camera that is unplugged counts as not
    /// listed even when another camera matches the setting.
    fn look(&mut self) -> bool {
        let Some(watch) = &self.watch else { return false };
        let generation = watch.generation();
        let chosen = match &self.cap {
            Some(cap) if self.seen != Some(generation) || !self.by_choice => C::camera(cap),
            _ => None,
        };
        if self.seen == Some(generation) && (self.by_choice || chosen.is_none()) {
            return false;
        }
        self.seen = Some(generation);
        self.by_choice = chosen.is_some();
        let before = self.listed;
        self.listed = watch.cameras().map(|list| match chosen {
            Some(chosen) => list.contains(&chosen),
            None => best_match(&list, &CameraInfo::parse_key(&self.device)).is_some(),
        });
        // A list that was not known in between does not hide that the camera came back.
        self.cap.is_none() && before != Some(true) && self.listed == Some(true)
    }

    /// The camera opened; the next frame reads the watch again.
    fn opened(&mut self, c: C) {
        self.cap = Some(c);
        self.error = None;
        self.seen = None;
    }

    /// Whether a camera may have been unplugged since the camera was last opened or tried at
    /// once. A camera unplugged and plugged in again before the system lists the cameras leaves
    /// the list as it was, so a closed camera is then tried at once, one time for each such
    /// notice.
    fn unplugged_since(&mut self) -> bool {
        let Some(now) = self.watch.as_ref().map(|w| w.unplugs()) else { return false };
        let before = self.unplugs.replace(now);
        before.is_some_and(|before| before != now)
    }

    /// Take the settings and open the camera they name.
    fn set(&mut self, s: &Settings, now: Instant) {
        self.device = s.str("device").unwrap_or_default().to_string();
        self.format = format_of(s);
        self.retry_at = now + REOPEN;
        self.last_frame = now;
        self.seen = None;
        self.listed = None;
        self.unplugs = self.watch.as_ref().map(|w| w.unplugs());
        self.look();
        if self.listed == Some(false) {
            self.cap = None;
            self.error = Some(PluginError::Unavailable(NOT_CONNECTED.into()));
            return;
        }
        match C::open(&self.device, self.format) {
            Ok(c) => self.opened(c),
            Err(e) => {
                self.cap = None;
                self.error = Some(PluginError::Unavailable(e.to_string()));
            }
        }
    }

    fn lost(&mut self, io: &SourceIo, now: Instant, e: PluginError) -> Result<(), PluginError> {
        self.cap = None;
        // Closed, the source looks for any camera that matches the setting.
        self.seen = None;
        self.retry_at = now + REOPEN;
        self.error = Some(e.clone());
        // The last picture of a camera that went away is not kept on screen.
        io.video.publish(VideoContent::Empty);
        Err(e)
    }

    fn produce_at(&mut self, io: &SourceIo, now: Instant) -> Result<(), PluginError> {
        if self.look() {
            // Plugged in again: open it now rather than at the next try.
            self.retry_at = now;
        }
        if self.listed == Some(false) {
            // Unplugged: closed at once, and not tried again until the system lists it. A closed
            // camera's picture was cleared when it closed.
            if self.cap.is_some() {
                return self.lost(io, now, PluginError::Unavailable(NOT_CONNECTED.into()));
            }
            if !matches!(&self.error, Some(PluginError::Unavailable(why)) if why == NOT_CONNECTED) {
                self.error = Some(PluginError::Unavailable(NOT_CONNECTED.into()));
            }
            return Err(self.error.clone().unwrap_or_else(|| PluginError::Unavailable(NOT_CONNECTED.into())));
        }
        if self.cap.is_none() {
            if self.unplugged_since() {
                self.retry_at = now;
            }
            if now < self.retry_at {
                return Err(self.error.clone().unwrap_or_else(|| PluginError::Unavailable("waiting to open the camera again".into())));
            }
            self.retry_at = now + REOPEN;
            match C::open(&self.device, self.format) {
                Ok(c) => {
                    self.opened(c);
                    self.last_frame = now;
                }
                Err(e) => return self.lost(io, now, PluginError::Unavailable(e.to_string())),
            }
        }
        let Some(cap) = self.cap.as_mut() else { return Ok(()) };
        let mut frame = io.video.frame();
        match cap.grab(&mut frame) {
            Ok(()) => {
                self.last_frame = now;
                frame.pts = io.clock.now();
                io.video.publish(VideoContent::Frame(frame));
                Ok(())
            }
            // The camera is opening, or has not sent its first picture yet.
            Err(PlatformError::Waiting) if now.saturating_duration_since(self.last_frame) < STALL => {
                Err(PluginError::Unavailable("waiting for the camera".into()))
            }
            Err(PlatformError::Waiting) => self.lost(io, now, PluginError::Failed("the camera sent no picture".into())),
            Err(PlatformError::Unchanged) if now.saturating_duration_since(self.last_frame) < STALL => Ok(()),
            Err(PlatformError::Unchanged) => self.lost(io, now, PluginError::Failed("the camera stopped sending pictures".into())),
            Err(e) => self.lost(io, now, PluginError::Failed(e.to_string())),
        }
    }
}

impl<C: Camera> SourceInstance for Instance<C> {
    fn pace(&self) -> Pace {
        // Another source can have opened the camera, at a rate this source did not ask for.
        let streams = self.cap.as_ref().and_then(C::fps);
        let fps = match self.format {
            Some(f) => streams.unwrap_or(f.fps),
            None => streams.unwrap_or(DEFAULT_FPS).max(DEFAULT_FPS),
        };
        Pace::Every(Duration::from_secs_f64(1.0 / f64::from(fps.clamp(1, 240))))
    }
    /// The camera shows the picture in the format another source opened it in.
    fn notice(&self) -> Option<&'static str> {
        self.cap.as_ref().and_then(C::other_format).map(|_| SHARED_FORMAT)
    }
    fn produce(&mut self, io: &SourceIo) -> Result<(), PluginError> {
        self.produce_at(io, Instant::now())
    }
    fn update(&mut self, s: &Settings, io: &SourceIo) -> Result<(), PluginError> {
        if s.str("device").unwrap_or_default() != self.device || format_of(s) != self.format {
            // The earlier camera or format closes before the new one opens.
            self.cap = None;
            self.set(s, Instant::now());
            io.video.publish(VideoContent::Empty);
        }
        Ok(())
    }
}

/// The settings with `list` as the cameras and `formats` as the chosen camera's formats.
fn schema(list: &[CameraInfo], formats: &[CameraFormat]) -> SettingsSchema {
    let mut devices = vec![ChoiceOption::new("", "Default")];
    devices.extend(list.iter().map(|c| ChoiceOption::new(c.key(), c.name.clone())));
    let mut modes = vec![ChoiceOption::new("", "Default")];
    modes.extend(formats.iter().map(|f| ChoiceOption::new(f.key(), f.label())));
    SettingsSchema::new(vec![
        Field::new("device", "Device", FieldKind::Choice { options: devices }, ""),
        Field::new("format", "Format", FieldKind::Choice { options: modes }, ""),
    ])
}

/// A video capture device: a webcam, a capture card or a camera's video output.
pub struct CameraSource;

impl Plugin for CameraSource {
    fn id(&self) -> &'static str {
        "camera"
    }
    fn name(&self) -> &'static str {
        "Camera"
    }
    fn schema(&self) -> SettingsSchema {
        self.schema_for(&Settings::new())
    }
    /// The formats listed are those of the camera `settings` choose.
    fn schema_for(&self, settings: &Settings) -> SettingsSchema {
        let list = watched_cameras(camera::watch().as_deref(), camera::cameras);
        let want = CameraInfo::parse_key(settings.str("device").unwrap_or_default());
        let formats = best_match(&list, &want).and_then(|i| list.get(i)).map(camera::formats).unwrap_or_default();
        schema(&list, &formats)
    }
    /// Changes when a camera is plugged in or out. Listing the cameras does not open them.
    fn lists_stamp(&self) -> Option<u64> {
        Some(watched_stamp(camera::watch().as_deref(), camera::cameras))
    }
    /// The watch's generation on Windows and Linux. `None` on macOS and the other systems, which
    /// have no watch, while the watch has not listed the cameras or its last listing failed, and
    /// once its notices have stopped.
    fn lists_generation(&self) -> Option<u64> {
        watched_generation(camera::watch().as_deref())
    }
}

/// The generation of `watch` while its notices arrive and it knows the cameras. While it does
/// not, the window looks at [`watched_stamp`], which asks the system, so a listing that works
/// again shows up without a notice.
fn watched_generation(watch: Option<&Watch>) -> Option<u64> {
    watch.filter(|w| w.cameras().is_some()).map(Watch::generation)
}

/// [`stamp`] of the cameras `watch` lists, or of the ones `list` gives where the watch does not
/// know them. A known list is read without asking the system.
fn watched_stamp(watch: Option<&Watch>, list: impl FnOnce() -> Vec<CameraInfo>) -> u64 {
    match watch.and_then(Watch::cameras) {
        Some(watched) => stamp(&watched),
        None => stamp(&list()),
    }
}

/// The cameras `watch` lists, or the ones `list` gives where the watch does not know them: the
/// list [`watched_stamp`] stamps, so the Properties window shows the list its stamp is for.
fn watched_cameras(watch: Option<&Watch>, list: impl FnOnce() -> Vec<CameraInfo>) -> Vec<CameraInfo> {
    match watch.and_then(Watch::cameras) {
        Some(watched) => watched.as_ref().clone(),
        None => list(),
    }
}

/// A value for a list of cameras that changes when the list does.
fn stamp(list: &[CameraInfo]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for c in list {
        c.key().hash(&mut h);
    }
    h.finish()
}

impl Source for CameraSource {
    fn caps(&self) -> SourceCaps {
        SourceCaps { video: true, audio: false }
    }
    fn create(&self, settings: &Settings, _io: &SourceIo) -> Result<Box<dyn SourceInstance>, PluginError> {
        Ok(Box::new(Instance::<CameraCapture>::new(settings, Instant::now())))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::{Mutex, mpsc};

    use studiocraft_media::clock::MasterClock;
    use studiocraft_media::video::PixelFormat;
    use studiocraft_platform::camera::{CameraBackend, CameraEvents, CameraPixel, CameraStream};

    use super::*;

    thread_local! {
        /// What the next grabs give, and every open (device, format).
        static SCRIPT: RefCell<Vec<Result<(), PlatformError>>> = const { RefCell::new(Vec::new()) };
        static OPENED: RefCell<Vec<(String, Option<CameraFormat>)>> = const { RefCell::new(Vec::new()) };
        static OPEN_FAILS: RefCell<bool> = const { RefCell::new(false) };
        /// The format another source opened the camera in.
        static OTHER: RefCell<Option<CameraFormat>> = const { RefCell::new(None) };
        /// The rate the camera streams at in the format asked for, `None` while it is not known.
        static FPS: RefCell<Option<u32>> = const { RefCell::new(None) };
        /// What tells the sources of this test when a camera is plugged in or out.
        static WATCH: RefCell<Option<Arc<Watch>>> = const { RefCell::new(None) };
        /// What happens while the next camera opens.
        static WHILE_OPENING: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
        /// Set while the open cameras' capture threads have not said which camera they chose.
        static UNCHOSEN: RefCell<bool> = const { RefCell::new(false) };
    }

    fn script(steps: Vec<Result<(), PlatformError>>) {
        SCRIPT.with(|s| *s.borrow_mut() = steps.into_iter().rev().collect());
    }

    fn opened() -> Vec<(String, Option<CameraFormat>)> {
        OPENED.with(|o| o.borrow().clone())
    }

    /// A camera that plays the script; an empty script gives unchanged pictures.
    struct Scripted {
        /// The camera of the test's watch it chose, as a capture's thread chooses one.
        chosen: Option<CameraInfo>,
    }

    impl Camera for Scripted {
        fn open(device: &str, format: Option<CameraFormat>) -> Result<Self, PlatformError> {
            OPENED.with(|o| o.borrow_mut().push((device.to_string(), format)));
            if OPEN_FAILS.with(|f| *f.borrow()) {
                return Err(PlatformError::Failed("the camera could not be opened (in use)".into()));
            }
            if let Some(meanwhile) = WHILE_OPENING.with(|w| w.borrow_mut().take()) {
                meanwhile();
            }
            let list = Self::watch().and_then(|w| w.cameras());
            let chosen = list.and_then(|list| best_match(&list, &CameraInfo::parse_key(device)).and_then(|i| list.get(i)).cloned());
            Ok(Scripted { chosen })
        }
        fn camera(&self) -> Option<CameraInfo> {
            if UNCHOSEN.with(|u| *u.borrow()) {
                return None;
            }
            self.chosen.clone()
        }
        fn grab(&mut self, frame: &mut VideoFrame) -> Result<(), PlatformError> {
            let step = SCRIPT.with(|s| s.borrow_mut().pop()).unwrap_or(Err(PlatformError::Unchanged));
            if step.is_ok() {
                frame.reshape(4, 2, PixelFormat::Rgba8);
            }
            step
        }
        fn other_format(&self) -> Option<CameraFormat> {
            OTHER.with(|o| *o.borrow())
        }
        fn fps(&self) -> Option<u32> {
            OTHER.with(|o| *o.borrow()).map(|f| f.fps).or(FPS.with(|f| *f.borrow()))
        }
        fn watch() -> Option<Arc<Watch>> {
            WATCH.with(|w| w.borrow().clone())
        }
    }

    /// The cameras a test plugs in and out, as the system lists them; `None` when they cannot be
    /// listed.
    struct Plugs(Mutex<Option<Vec<CameraInfo>>>);

    impl CameraBackend for Plugs {
        fn cameras(&self) -> Result<Vec<CameraInfo>, PlatformError> {
            self.0.lock().unwrap().clone().ok_or(PlatformError::Failed("the cameras could not be listed".into()))
        }
        fn formats(&self, _camera: &CameraInfo) -> Result<Vec<CameraFormat>, PlatformError> {
            Err(PlatformError::Unsupported)
        }
        fn open(&self, _camera: &CameraInfo, _format: CameraFormat) -> Result<Box<dyn CameraStream>, PlatformError> {
            Err(PlatformError::Unsupported)
        }
    }

    /// The system's notices of cameras plugged in or out, each saying whether it can include a
    /// camera unplugged; dropping the sender ends them.
    struct Told(mpsc::Receiver<bool>, bool);

    impl CameraEvents for Told {
        fn wait(&mut self) -> Result<(), PlatformError> {
            self.1 = self.0.recv().map_err(|_| PlatformError::Failed("stopped".into()))?;
            Ok(())
        }
        fn unplugged(&mut self) -> bool {
            self.1
        }
    }

    /// A system that reports cameras plugged in or out, with `list` plugged in. The sources this
    /// test makes use it.
    struct System {
        plugs: Arc<Plugs>,
        watch: Arc<Watch>,
        tell: mpsc::Sender<bool>,
    }

    impl System {
        fn new(list: Vec<CameraInfo>) -> System {
            let plugs = Arc::new(Plugs(Mutex::new(Some(list))));
            let (tell, told) = mpsc::channel();
            let backend: Arc<dyn CameraBackend> = plugs.clone();
            let watch = camera::watch_with(backend, move || Ok(Box::new(Told(told, false)) as Box<dyn CameraEvents>));
            while watch.generation() == 0 {
                std::thread::yield_now();
            }
            WATCH.with(|w| *w.borrow_mut() = Some(Arc::clone(&watch)));
            System { plugs, watch, tell }
        }

        /// Plug in `list` and wait until the watch has handled the notice.
        fn plug(&self, list: Vec<CameraInfo>) {
            self.list(Some(list));
        }

        /// Make the next listing give `list`, or fail for `None`, and wait until the watch has
        /// handled the notice.
        fn list(&self, list: Option<Vec<CameraInfo>>) {
            *self.plugs.0.lock().unwrap() = list;
            self.notice(false);
        }

        /// Report a camera unplugged and plugged in again before the cameras are listed, which
        /// leaves the list as it was, and wait until the watch has handled the notice.
        fn replug(&self) {
            self.notice(true);
        }

        /// What [`System::replug`] does, for a test to run while a camera opens.
        fn replugger(&self) -> impl FnOnce() + 'static {
            let (watch, tell) = (Arc::clone(&self.watch), self.tell.clone());
            move || notify(&watch, &tell, true)
        }

        fn notice(&self, unplugged: bool) {
            notify(&self.watch, &self.tell, unplugged);
        }

        /// End the notices and wait until the watch has stopped.
        fn stop(&mut self) {
            self.tell = mpsc::channel().0;
            while self.watch.live() {
                std::thread::yield_now();
            }
        }
    }

    impl Drop for System {
        fn drop(&mut self) {
            WATCH.with(|w| *w.borrow_mut() = None);
        }
    }

    /// Send `watch` a notice and wait until it has handled it.
    fn notify(watch: &Watch, tell: &mpsc::Sender<bool>, unplugged: bool) {
        let before = watch.handled();
        tell.send(unplugged).unwrap();
        while watch.handled() == before {
            std::thread::yield_now();
        }
    }

    fn desk() -> CameraInfo {
        CameraInfo { name: "Desk".into(), id: "1".into() }
    }

    const HD: CameraFormat = CameraFormat { width: 1280, height: 720, fps: 30, pixel: CameraPixel::Mjpeg };

    fn settings() -> Settings {
        Settings::new().with("device", "Desk\u{1f}1").with("format", HD.key())
    }

    #[test]
    fn frames_are_shown_and_an_unchanged_picture_stays() {
        let io = SourceIo::new(MasterClock::new());
        let t = Instant::now();
        script(vec![Err(PlatformError::Waiting), Ok(()), Err(PlatformError::Unchanged)]);
        let mut c = Instance::<Scripted>::new(&settings(), t);
        assert_eq!(opened().last(), Some(&("Desk\u{1f}1".to_string(), Some(HD))));
        assert_eq!(c.pace(), Pace::Every(Duration::from_secs_f64(1.0 / 30.0)), "polled at the format's rate");
        assert_eq!(c.produce_at(&io, t), Err(PluginError::Unavailable("waiting for the camera".into())));
        c.produce_at(&io, t).unwrap();
        assert!(matches!(io.video.take(), Some(VideoContent::Frame(_))));
        c.produce_at(&io, t + Duration::from_secs(1)).unwrap();
        assert!(io.video.take().is_none());
        assert_eq!(io.video.size(), Some((4, 2)), "the last picture stays on screen");
    }

    #[test]
    fn a_camera_that_never_sends_its_first_picture_is_lost_and_opened_again() {
        let io = SourceIo::new(MasterClock::new());
        let t = Instant::now();
        script(vec![Err(PlatformError::Waiting), Err(PlatformError::Waiting)]);
        let mut c = Instance::<Scripted>::new(&settings(), t);
        assert_eq!(c.produce_at(&io, t + STALL - Duration::from_millis(1)), Err(PluginError::Unavailable("waiting for the camera".into())));
        assert_eq!(c.produce_at(&io, t + STALL), Err(PluginError::Failed("the camera sent no picture".into())));
        assert!(c.cap.is_none());
        let before = opened().len();
        script(vec![Ok(())]);
        c.produce_at(&io, t + STALL + REOPEN).unwrap();
        assert_eq!(opened().len(), before + 1);
    }

    #[test]
    fn a_camera_that_stops_sending_is_lost_and_opened_again() {
        let io = SourceIo::new(MasterClock::new());
        let t = Instant::now();
        script(vec![Ok(())]);
        let mut c = Instance::<Scripted>::new(&settings(), t);
        c.produce_at(&io, t).unwrap();
        let _ = io.video.take();
        assert!(c.produce_at(&io, t + STALL - Duration::from_millis(1)).is_ok(), "a short gap is not a loss");
        assert_eq!(c.produce_at(&io, t + STALL), Err(PluginError::Failed("the camera stopped sending pictures".into())));
        assert!(matches!(io.video.take(), Some(VideoContent::Empty)), "the last picture is cleared");
        let before = opened().len();
        let later = t + STALL;
        let waiting = c.produce_at(&io, later + REOPEN - Duration::from_millis(1));
        assert_eq!(waiting, Err(PluginError::Failed("the camera stopped sending pictures".into())), "the reason stays shown");
        assert_eq!(opened().len(), before, "not opened again before the wait");
        script(vec![Ok(())]);
        c.produce_at(&io, later + REOPEN).unwrap();
        assert_eq!(opened().len(), before + 1, "opened again after the wait");
        assert!(matches!(io.video.take(), Some(VideoContent::Frame(_))));
    }

    #[test]
    fn a_failed_or_busy_camera_is_tried_again_while_the_source_runs() {
        let io = SourceIo::new(MasterClock::new());
        let t = Instant::now();
        script(vec![Err(PlatformError::Failed("the camera stopped (unplugged)".into()))]);
        let mut c = Instance::<Scripted>::new(&settings(), t);
        assert_eq!(c.produce_at(&io, t), Err(PluginError::Failed("the camera stopped (unplugged)".into())));
        assert!(c.cap.is_none());
        OPEN_FAILS.with(|f| *f.borrow_mut() = true);
        let busy = c.produce_at(&io, t + REOPEN);
        OPEN_FAILS.with(|f| *f.borrow_mut() = false);
        assert_eq!(busy, Err(PluginError::Unavailable("the camera could not be opened (in use)".into())));
        assert!(matches!(io.video.take(), Some(VideoContent::Empty)));
        script(vec![Ok(())]);
        c.produce_at(&io, t + REOPEN + REOPEN).unwrap();
        assert!(matches!(io.video.take(), Some(VideoContent::Frame(_))));
    }

    #[test]
    fn a_camera_shared_in_another_format_shows_its_pictures_and_says_so() {
        let io = SourceIo::new(MasterClock::new());
        let t = Instant::now();
        let sd = CameraFormat { width: 640, height: 480, fps: 15, pixel: CameraPixel::Yuyv };
        OTHER.with(|o| *o.borrow_mut() = Some(sd));
        script(vec![Ok(()), Err(PlatformError::Unchanged)]);
        let mut c = Instance::<Scripted>::new(&settings(), t);
        let note = Some("the camera is already open in another format");
        assert_eq!(c.produce_at(&io, t), Ok(()), "the source is working, not failing");
        assert_eq!(c.notice(), note);
        assert!(matches!(io.video.take(), Some(VideoContent::Frame(_))), "the picture is shown");
        assert_eq!(c.produce_at(&io, t + Duration::from_secs(1)), Ok(()));
        assert_eq!(c.notice(), note, "and the note stays while the picture does");
        assert!(io.video.take().is_none());
        assert_eq!(c.pace(), Pace::Every(Duration::from_secs_f64(1.0 / 15.0)), "polled at the rate the camera sends");
        OTHER.with(|o| *o.borrow_mut() = None);
        assert_eq!(c.produce_at(&io, t + Duration::from_secs(2)), Ok(()));
        assert_eq!(c.notice(), None);
        assert_eq!(c.pace(), Pace::Every(Duration::from_secs_f64(1.0 / 30.0)));
    }

    #[test]
    fn a_source_looks_for_frames_as_often_as_its_camera_sends_them() {
        let paces = |s: &Settings, rates: [Option<u32>; 4]| {
            let c = Instance::<Scripted>::new(s, Instant::now());
            rates.map(|fps| {
                FPS.with(|f| *f.borrow_mut() = fps);
                assert_eq!(c.notice(), None, "no other format to tell of");
                c.pace()
            })
        };
        let every = |fps: [u32; 4]| fps.map(|fps| Pace::Every(Duration::from_secs_f64(1.0 / f64::from(fps))));
        // The rate becomes known, then changes, while the source shows the camera.
        let default = settings().with("format", "");
        assert_eq!(paces(&default, [None, Some(120), Some(30), Some(u32::MAX)]), every([60, 120, 60, 240]), "never less often than 60");
        assert_eq!(paces(&settings(), [None, Some(30), Some(60), Some(15)]), every([30, 30, 60, 15]), "a chosen format gives way to the real rate");
    }

    #[test]
    fn a_new_device_or_format_opens_the_camera_again_and_clears_the_picture() {
        let io = SourceIo::new(MasterClock::new());
        script(vec![Ok(())]);
        let mut c = Instance::<Scripted>::new(&settings(), Instant::now());
        c.produce_at(&io, Instant::now()).unwrap();
        let _ = io.video.take();
        let before = opened().len();
        c.update(&settings(), &io).unwrap();
        assert_eq!(opened().len(), before, "the same settings keep the camera");
        assert!(io.video.take().is_none());
        c.update(&settings().with("format", ""), &io).unwrap();
        assert_eq!(opened().last(), Some(&("Desk\u{1f}1".to_string(), None)));
        assert!(matches!(io.video.take(), Some(VideoContent::Empty)));
        assert_eq!(c.pace(), Pace::Every(Duration::from_secs_f64(1.0 / 60.0)));
        c.update(&settings().with("device", "Room\u{1f}2"), &io).unwrap();
        assert_eq!(opened().last(), Some(&("Room\u{1f}2".to_string(), Some(HD))));
    }

    #[test]
    fn the_schema_lists_cameras_and_the_chosen_cameras_formats() {
        let list = [CameraInfo { name: "Desk".into(), id: "1".into() }];
        let s = schema(&list, &[HD]);
        let FieldKind::Choice { options } = &s.fields[0].kind else { panic!("device is a choice") };
        assert_eq!(options[1], ChoiceOption::new("Desk\u{1f}1", "Desk"));
        let FieldKind::Choice { options } = &s.fields[1].kind else { panic!("format is a choice") };
        assert_eq!(options[1], ChoiceOption::new("1280x720@30:MJPG", "1280 x 720, 30 fps, MJPEG"));
        assert!(s.problems(&Settings::new().with("format", "1280x720@30:MJPG")).is_empty());
        assert_eq!(s.problems(&Settings::new().with("format", "640x480@30:MJPG")).len(), 1, "a format the camera does not offer");
        // A saved camera that is not connected keeps its value.
        assert_eq!(s.normalize(&Settings::new().with("device", "Gone\u{1f}9")).str("device"), Some("Gone\u{1f}9"));
    }

    #[test]
    fn the_lists_stamp_changes_when_a_camera_is_plugged_in_or_out() {
        let desk = CameraInfo { name: "Desk".into(), id: "1".into() };
        let room = CameraInfo { name: "Room".into(), id: "2".into() };
        let both = stamp(&[desk.clone(), room.clone()]);
        assert_eq!(both, stamp(&[desk.clone(), room.clone()]));
        assert_ne!(both, stamp(std::slice::from_ref(&desk)), "one unplugged");
        assert_ne!(stamp(&[]), stamp(std::slice::from_ref(&desk)), "the first plugged in");
        assert_ne!(both, stamp(&[desk, CameraInfo { name: "Room".into(), id: "3".into() }]), "another camera of the same name");
    }

    #[test]
    fn an_unplugged_camera_closes_at_once_and_opens_as_soon_as_it_is_plugged_in() {
        let system = System::new(vec![desk()]);
        let io = SourceIo::new(MasterClock::new());
        let t = Instant::now();
        script(vec![Ok(())]);
        let mut c = Instance::<Scripted>::new(&settings(), t);
        c.produce_at(&io, t).unwrap();
        assert!(matches!(io.video.take(), Some(VideoContent::Frame(_))));
        system.plug(Vec::new());
        let gone = t + Duration::from_millis(10);
        let not_connected = Err(PluginError::Unavailable("the camera is not connected".into()));
        assert_eq!(c.produce_at(&io, gone), not_connected, "closed at the next frame, well before the 5 s with no picture");
        assert!(c.cap.is_none());
        assert!(matches!(io.video.take(), Some(VideoContent::Empty)), "the last picture is cleared");
        let before = opened().len();
        assert_eq!(c.produce_at(&io, gone + REOPEN + REOPEN), not_connected, "the reason stays shown");
        assert_eq!(opened().len(), before, "a camera the system does not list is not tried every 2 s");
        system.plug(vec![desk()]);
        script(vec![Ok(())]);
        let back = gone + REOPEN + REOPEN + Duration::from_millis(10);
        c.produce_at(&io, back).unwrap();
        assert_eq!(opened().len(), before + 1, "opened at the next frame, without waiting for the next try");
        assert!(matches!(io.video.take(), Some(VideoContent::Frame(_))));
    }

    #[test]
    fn a_camera_unplugged_and_plugged_in_again_before_it_is_listed_opens_at_once() {
        let system = System::new(vec![desk()]);
        let io = SourceIo::new(MasterClock::new());
        let t = Instant::now();
        script(vec![Ok(()), Err(PlatformError::Failed("the camera stopped (unplugged)".into()))]);
        let mut c = Instance::<Scripted>::new(&settings(), t);
        c.produce_at(&io, t).unwrap();
        system.replug();
        let gone = t + Duration::from_millis(10);
        assert_eq!(c.produce_at(&io, gone), Err(PluginError::Failed("the camera stopped (unplugged)".into())));
        let before = opened().len();
        script(vec![Ok(())]);
        c.produce_at(&io, gone + Duration::from_millis(10)).unwrap();
        assert_eq!(opened().len(), before + 1, "opened at the next frame, without waiting for the next try");
        assert!(matches!(io.video.take(), Some(VideoContent::Frame(_))));
        // One notice gives one try at once; a camera that keeps failing waits for the next try.
        script(vec![Err(PlatformError::Failed("the camera stopped".into()))]);
        let failed = gone + Duration::from_millis(20);
        assert!(c.produce_at(&io, failed).is_err());
        let after = opened().len();
        assert!(c.produce_at(&io, failed + Duration::from_millis(10)).is_err());
        assert_eq!(opened().len(), after, "not tried again before the next try");
    }

    #[test]
    fn a_camera_unplugged_and_plugged_in_again_while_it_opens_opens_again_at_once() {
        let system = System::new(vec![desk()]);
        let io = SourceIo::new(MasterClock::new());
        let t = Instant::now();
        WHILE_OPENING.with(|w| *w.borrow_mut() = Some(Box::new(system.replugger())));
        script(vec![Err(PlatformError::Failed("the camera stopped (unplugged)".into()))]);
        let mut c = Instance::<Scripted>::new(&settings(), t);
        assert_eq!(c.produce_at(&io, t), Err(PluginError::Failed("the camera stopped (unplugged)".into())));
        let before = opened().len();
        script(vec![Ok(())]);
        c.produce_at(&io, t + Duration::from_millis(10)).unwrap();
        assert_eq!(opened().len(), before + 1, "opened at the next frame, without waiting for the next try");
    }

    #[test]
    fn a_new_device_opens_when_the_old_camera_was_unplugged_before_the_next_frame() {
        let room = CameraInfo { name: "Room".into(), id: "2".into() };
        let system = System::new(vec![desk(), room.clone()]);
        let io = SourceIo::new(MasterClock::new());
        let t = Instant::now();
        script(vec![Ok(())]);
        let mut c = Instance::<Scripted>::new(&settings(), t);
        c.produce_at(&io, t).unwrap();
        let _ = io.video.take();
        system.plug(vec![room]);
        c.update(&settings().with("device", "Room\u{1f}2"), &io).unwrap();
        assert_eq!(opened().last(), Some(&("Room\u{1f}2".to_string(), Some(HD))), "the listed camera the setting names opens");
        script(vec![Ok(())]);
        c.produce_at(&io, t + Duration::from_millis(1)).unwrap();
        assert!(matches!(io.video.take(), Some(VideoContent::Frame(_))));
    }

    #[test]
    fn a_camera_plugged_in_after_a_failed_listing_opens_at_once() {
        let system = System::new(vec![desk()]);
        let io = SourceIo::new(MasterClock::new());
        let t = Instant::now();
        script(vec![Ok(())]);
        let mut c = Instance::<Scripted>::new(&settings(), t);
        c.produce_at(&io, t).unwrap();
        system.plug(Vec::new());
        assert!(c.produce_at(&io, t).is_err());
        system.list(None);
        let before = opened().len();
        assert!(c.produce_at(&io, t + Duration::from_millis(1)).is_err(), "waits for the next try while the list is not known");
        assert_eq!(opened().len(), before);
        system.plug(vec![desk()]);
        script(vec![Ok(())]);
        c.produce_at(&io, t + Duration::from_millis(2)).unwrap();
        assert_eq!(opened().len(), before + 1, "opened at the next frame once the list holds it again");
    }

    #[test]
    fn an_unplugged_camera_is_closed_while_another_camera_of_its_name_stays() {
        let spare = CameraInfo { name: "Desk".into(), id: "7".into() };
        let system = System::new(vec![desk(), spare.clone()]);
        let io = SourceIo::new(MasterClock::new());
        let t = Instant::now();
        script(vec![Ok(())]);
        let mut c = Instance::<Scripted>::new(&settings(), t);
        c.produce_at(&io, t).unwrap();
        let _ = io.video.take();
        system.plug(vec![spare]);
        let not_connected = Err(PluginError::Unavailable("the camera is not connected".into()));
        assert_eq!(c.produce_at(&io, t), not_connected, "the camera the source showed is gone");
        assert!(matches!(io.video.take(), Some(VideoContent::Empty)));
        let before = opened().len();
        script(vec![Ok(())]);
        c.produce_at(&io, t + Duration::from_millis(1)).unwrap();
        assert_eq!(opened().len(), before + 1, "the other camera of that name opens at the next frame");
        assert!(matches!(io.video.take(), Some(VideoContent::Frame(_))));
        // A camera plugged in that the setting would also match leaves the open camera alone.
        system.plug(vec![CameraInfo { name: "Desk".into(), id: "7".into() }, desk()]);
        assert_eq!(c.produce_at(&io, t + Duration::from_millis(2)), Ok(()));
        assert_eq!(opened().len(), before + 1);
    }

    #[test]
    fn a_camera_unplugged_before_its_capture_says_it_chose_it_closes_once_it_does() {
        let spare = CameraInfo { name: "Desk".into(), id: "7".into() };
        let system = System::new(vec![desk(), spare.clone()]);
        let io = SourceIo::new(MasterClock::new());
        let t = Instant::now();
        UNCHOSEN.with(|u| *u.borrow_mut() = true);
        script(vec![Ok(()), Ok(())]);
        let mut c = Instance::<Scripted>::new(&settings(), t);
        c.produce_at(&io, t).unwrap();
        system.plug(vec![spare]);
        assert_eq!(c.produce_at(&io, t), Ok(()), "the setting still matches the other camera of that name");
        UNCHOSEN.with(|u| *u.borrow_mut() = false);
        let not_connected = Err(PluginError::Unavailable("the camera is not connected".into()));
        assert_eq!(c.produce_at(&io, t + Duration::from_millis(1)), not_connected, "the camera the capture chose is gone");
    }

    #[test]
    fn a_failed_listing_does_not_change_which_camera_an_open_source_shows() {
        let room = CameraInfo { name: "Room".into(), id: "2".into() };
        let system = System::new(vec![desk(), room.clone()]);
        let io = SourceIo::new(MasterClock::new());
        let t = Instant::now();
        script(vec![Ok(())]);
        let mut c = Instance::<Scripted>::new(&Settings::new(), t);
        c.produce_at(&io, t).unwrap();
        let _ = io.video.take();
        system.list(None);
        assert_eq!(c.produce_at(&io, t), Ok(()), "a list that is not known closes nothing");
        // Listed again with another camera first, which Default would choose now.
        system.plug(vec![room.clone(), desk()]);
        assert_eq!(c.produce_at(&io, t), Ok(()));
        system.plug(vec![room]);
        assert_eq!(c.produce_at(&io, t), Err(PluginError::Unavailable("the camera is not connected".into())), "the camera it showed is gone");
    }

    #[test]
    fn a_camera_plugged_in_while_its_source_waits_to_try_again_opens_at_once() {
        let system = System::new(Vec::new());
        let io = SourceIo::new(MasterClock::new());
        let t = Instant::now();
        let before = opened().len();
        let mut c = Instance::<Scripted>::new(&settings(), t);
        assert_eq!(opened().len(), before, "a saved camera that is not plugged in is not opened");
        assert_eq!(c.produce_at(&io, t), Err(PluginError::Unavailable("the camera is not connected".into())));
        // Another camera changes nothing for this source.
        system.plug(vec![CameraInfo { name: "Room".into(), id: "2".into() }]);
        assert_eq!(c.produce_at(&io, t), Err(PluginError::Unavailable("the camera is not connected".into())));
        assert_eq!(opened().len(), before);
        system.plug(vec![desk()]);
        script(vec![Ok(())]);
        c.produce_at(&io, t + Duration::from_millis(1)).unwrap();
        assert_eq!(opened().len(), before + 1);
        assert!(matches!(io.video.take(), Some(VideoContent::Frame(_))));
    }

    #[test]
    fn a_source_whose_camera_notices_stop_opens_the_camera_every_2_seconds() {
        let mut system = System::new(Vec::new());
        let io = SourceIo::new(MasterClock::new());
        let t = Instant::now();
        let mut c = Instance::<Scripted>::new(&settings(), t);
        let before = opened().len();
        system.stop();
        assert!(c.produce_at(&io, t).is_err());
        assert_eq!(opened().len(), before, "not before the next try");
        script(vec![Ok(())]);
        c.produce_at(&io, t + REOPEN).unwrap();
        assert_eq!(opened().len(), before + 1, "tried again on the timer, as where the system sends no notices");
    }

    #[test]
    fn the_lists_stamp_reads_a_known_list_without_asking_the_system() {
        let system = System::new(vec![desk()]);
        let asked = || -> Vec<CameraInfo> { panic!("the system was asked") };
        assert_eq!(watched_stamp(Some(&system.watch), asked), stamp(&[desk()]));
        system.plug(Vec::new());
        assert_eq!(watched_stamp(Some(&system.watch), asked), stamp(&[]), "unplugged");
        assert_eq!(watched_stamp(None, || vec![desk()]), stamp(&[desk()]), "without a watch the system is asked");
    }

    #[test]
    fn the_lists_generation_follows_the_watch_while_its_notices_arrive() {
        let mut system = System::new(vec![desk()]);
        let first = watched_generation(Some(&system.watch));
        assert_eq!(first, Some(system.watch.generation()));
        system.notice(false);
        assert_eq!(watched_generation(Some(&system.watch)), first, "a notice that changes nothing keeps it");
        system.plug(Vec::new());
        let unplugged = watched_generation(Some(&system.watch));
        assert_ne!(unplugged, first, "unplugged");
        assert_eq!(unplugged, Some(system.watch.generation()));
        system.list(None);
        assert_eq!(watched_generation(Some(&system.watch)), None, "a failed listing is looked at on the timer until it works again");
        system.plug(vec![desk()]);
        assert_eq!(watched_generation(Some(&system.watch)), Some(system.watch.generation()), "listed again");
        assert_ne!(watched_generation(Some(&system.watch)), unplugged);
        system.stop();
        assert_eq!(watched_generation(Some(&system.watch)), None, "the window looks at the stamp again once the notices stop");
        assert_eq!(watched_generation(None), None, "without a watch the window looks at the stamp");
    }

    #[test]
    fn the_properties_list_is_the_list_its_stamp_is_for() {
        let system = System::new(vec![desk()]);
        let failed = || -> Vec<CameraInfo> { Vec::new() };
        let shown = watched_cameras(Some(&system.watch), failed);
        assert_eq!(shown, vec![desk()], "a failed listing does not empty a list the watch knows");
        assert_eq!(stamp(&shown), watched_stamp(Some(&system.watch), failed));
        assert_eq!(watched_cameras(None, || vec![desk()]), vec![desk()], "without a watch the system is asked");
    }

    #[test]
    fn a_hostile_format_setting_opens_the_default_format() {
        let io = SourceIo::new(MasterClock::new());
        let c = Instance::<Scripted>::new(&Settings::new().with("format", "99999999999x0@-1:XX"), Instant::now());
        assert_eq!(opened().last(), Some(&(String::new(), None)));
        assert_eq!(c.pace(), Pace::Every(Duration::from_secs_f64(1.0 / 60.0)));
        let _ = io;
    }

    /// A system without cameras. A capture's thread holds it until the thread ends, which drops the
    /// sender.
    struct NoCameras {
        _ended: mpsc::Sender<()>,
    }

    impl CameraBackend for NoCameras {
        fn cameras(&self) -> Result<Vec<CameraInfo>, PlatformError> {
            Ok(Vec::new())
        }
        fn formats(&self, _camera: &CameraInfo) -> Result<Vec<CameraFormat>, PlatformError> {
            Err(PlatformError::Unsupported)
        }
        fn open(&self, _camera: &CameraInfo, _format: CameraFormat) -> Result<Box<dyn CameraStream>, PlatformError> {
            Err(PlatformError::Unsupported)
        }
    }

    /// The app's capture on a system without cameras.
    struct Searching {
        capture: CameraCapture,
        /// Disconnected once the capture's thread has ended.
        ended: mpsc::Receiver<()>,
    }

    impl Camera for Searching {
        fn open(device: &str, format: Option<CameraFormat>) -> Result<Self, PlatformError> {
            let (tx, ended) = mpsc::channel();
            Ok(Searching { capture: CameraCapture::open_with(Arc::new(NoCameras { _ended: tx }), device, format)?, ended })
        }
        fn grab(&mut self, frame: &mut VideoFrame) -> Result<(), PlatformError> {
            Camera::grab(&mut self.capture, frame)
        }
        fn other_format(&self) -> Option<CameraFormat> {
            Camera::other_format(&self.capture)
        }
        fn fps(&self) -> Option<u32> {
            Camera::fps(&self.capture)
        }
        fn watch() -> Option<Arc<Watch>> {
            None
        }
        fn camera(&self) -> Option<CameraInfo> {
            Camera::camera(&self.capture)
        }
    }

    #[test]
    fn the_real_source_starts_without_a_camera() {
        let io = SourceIo::new(MasterClock::new());
        let t = Instant::now();
        let mut c = Instance::<Searching>::new(&Settings::new(), t);
        // The capture's thread looks for a camera and ends.
        assert_eq!(c.cap.as_ref().unwrap().ended.recv(), Err(mpsc::RecvError));
        assert_eq!(c.produce_at(&io, t), Err(PluginError::Failed("a camera was not found".into())));
        assert!(matches!(io.video.take(), Some(VideoContent::Empty)));
        // The source the app makes starts whether the system has cameras or not. None has this name,
        // so none is turned on.
        let settings = Settings::new().with("device", "no such camera 77").with("format", HD.key());
        let source = CameraSource.create(&settings, &io).unwrap();
        assert_eq!(source.pace(), Pace::Every(Duration::from_secs_f64(1.0 / 30.0)), "polled at the format's rate");
    }
}

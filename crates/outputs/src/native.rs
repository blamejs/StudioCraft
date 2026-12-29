//! A recording through the built-in encoders, written to a Matroska file by this process.
//!
//! Three threads run for each recording:
//!
//! - The video thread places each NV12 frame on the same timeline as the ffmpeg writer
//!   ([`crate::writer`]): a late frame is dropped, and a gap is filled by repeating the previous
//!   frame. It encodes the frames with the built-in video encoder's session.
//! - The audio thread places the mixer's blocks the same way, fills gaps with silence, and
//!   encodes AAC. A recording of several mix tracks writes one AAC track for each; the thread
//!   joins the tracks' blocks by their time ([`crate::writer::Gather`]) and encodes a track that
//!   has no block at that time as silence, so every track keeps the same timeline.
//! - The file thread writes the packets of both streams to the file in time order. A packet of
//!   one stream waits until the other stream has a packet at the same time or later, or has
//!   ended. When one encoder falls more than [`MAX_LAG_NS`] nanoseconds behind the other, the
//!   recording fails.
//!
//! The encoders hand packets to the file thread through a queue. The packets in the queue and
//! those the file thread holds back come to at most [`QUEUE_BYTES`] bytes (a single packet larger
//! than that is let through alone), and the queue spans at most [`QUEUE_SPAN_NS`] nanoseconds of
//! media. An encoder that finds no room waits for up to [`DISK_WAIT`], and then the recording
//! fails.
//!
//! The file thread writes each cluster of the file whole. The first cluster starts with the
//! encoder's delay of the sound, just before the first keyframe; every later cluster starts at a
//! video keyframe, so a cluster spans at most the keyframe interval (at most
//! [`RECORDING_KEYFRAME_S`] seconds). The size of the segment is written last. A recording that
//! is not finished (the app was ended, or finishing took longer than [`FINISH_TIMEOUT`]) still
//! plays up to its last whole cluster.
//!
//! The replay buffer ([`crate::replay`]) runs the same two encoder threads; its third thread keeps
//! the packets in memory instead of writing them ([`Sink`]).

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use craft_media::matroska::{Color, MkvWriter, MuxOptions, TrackKind, TrackSpec};
use crossbeam_queue::ArrayQueue;
use studiocraft_encode::AacSession;
use studiocraft_encode::h264::RECORDING_KEYFRAME_S;
use studiocraft_media::Tick;
use studiocraft_media::audio::{BLOCK_FRAMES, CHANNELS, PooledBlock, SAMPLE_RATE};
use studiocraft_media::message;
use studiocraft_media::queue::Fifo;
use studiocraft_media::stats::EncoderStats;
use studiocraft_media::video::{PixelFormat, PooledFrame};
use studiocraft_plugin::{Codec, Message, OutputJob, OutputStatus, Packet, PluginError, RateControl, VideoParams, VideoSession};

use crate::writer::{
    FINISH_TIMEOUT, Gather, IDLE, Timeline, audio_queues, audio_step, audio_stream_count, first_queue, seconds_since, video_step, wrong_frame_size,
};

/// Most bytes of packets waiting for the file thread.
pub const QUEUE_BYTES: usize = 64 << 20;
/// Most media time waiting for the file thread, in nanoseconds.
pub const QUEUE_SPAN_NS: i64 = 3_000_000_000;
/// How long an encoder waits for room in a full packet queue.
pub const DISK_WAIT: Duration = Duration::from_secs(2);
/// How long the file thread of a recording that was not finished in time gets to leave its file.
pub(crate) const END_GRACE: Duration = Duration::from_secs(2);
/// How far one stream may run ahead in the file thread while it waits for the other, in
/// nanoseconds. Past that the recording fails, because the other stream's encoder cannot keep up.
pub const MAX_LAG_NS: i64 = 10_000_000_000;
const NS: i128 = 1_000_000_000;

/// The kinds of the file's tracks: the video track comes first, then the audio tracks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Track {
    Video = 0,
    Audio = 1,
}

/// One packet on its way to the file.
pub(crate) struct Item {
    pub(crate) track: Track,
    /// Which audio track a sound packet belongs to, 0 for the first; 0 for video.
    pub(crate) audio: usize,
    /// When the packet is written relative to the other track: its decoding time, or for a
    /// video keyframe its presentation time.
    pub(crate) order_ns: i64,
    pub(crate) pts_ns: i64,
    /// The decoding time; the presentation time for sound.
    pub(crate) dts_ns: i64,
    pub(crate) keyframe: bool,
    pub(crate) data: Vec<u8>,
}

impl Item {
    /// The packet's track in the file: 0 for video, then 1 for each audio track in order.
    pub(crate) fn file_track(&self) -> usize {
        match self.track {
            Track::Video => 0,
            Track::Audio => 1 + self.audio,
        }
    }
}

/// Where the third thread puts the packets, in file order: a Matroska file, or the replay
/// buffer's memory.
pub(crate) trait Sink: Send {
    /// Take the next packet.
    fn write(&mut self, item: Item) -> Result<(), Message>;
    /// Called on every turn of the thread's loop, also when no packet came.
    fn poll(&mut self) {}
    /// Both encoders have ended and every packet was written.
    fn finish(self: Box<Self>) -> Result<(), Message>;
}

/// A recording's file.
struct FileSink(Mux);

impl Sink for FileSink {
    fn write(&mut self, item: Item) -> Result<(), Message> {
        self.0
            .write_frame(item.file_track(), item.pts_ns, item.keyframe, &item.data, None)
            .map_err(|e| message!("the recording could not be written: {error}", error = e))
    }
    fn finish(self: Box<Self>) -> Result<(), Message> {
        let mut w = self.0.finish().map_err(|e| message!("the recording could not be finished: {error}", error = e))?;
        w.flush().map_err(|e| message!("the recording could not be finished: {error}", error = e))
    }
}

/// Packets from the two encoder threads to the file thread, bounded by bytes and media time.
pub(crate) struct PacketQueue {
    q: ArrayQueue<Item>,
    /// Bytes of the packets in the queue and of those the file thread has taken and not yet
    /// written ([`PacketQueue::written`]).
    bytes: AtomicUsize,
    /// Order time of the newest packet taken, or of the first one queued before any was taken.
    taken_ns: AtomicI64,
    max_bytes: usize,
    max_span_ns: i64,
}

impl PacketQueue {
    pub(crate) fn new(max_bytes: usize, max_span_ns: i64) -> Self {
        PacketQueue { q: ArrayQueue::new(4096), bytes: AtomicUsize::new(0), taken_ns: AtomicI64::new(i64::MIN), max_bytes, max_span_ns }
    }

    /// Queue `item` if there is room; it comes back when there is not. When no packet is waiting
    /// to be written, any packet is taken, so one packet larger than the limit still gets through.
    fn try_push(&self, item: Item) -> Result<(), Item> {
        let _ = self.taken_ns.compare_exchange(i64::MIN, item.order_ns, Ordering::Relaxed, Ordering::Relaxed);
        let len = item.data.len();
        let span = item.order_ns.saturating_sub(self.taken_ns.load(Ordering::Relaxed));
        // The limit is checked and the bytes are counted in one step, so the two encoder threads
        // cannot both pass the check and go past the limit together. The bytes are counted before
        // the packet can be taken, so `written` never subtracts bytes that were not added yet.
        let room = |bytes: usize| (bytes == 0 || (bytes.saturating_add(len) <= self.max_bytes && span <= self.max_span_ns)).then_some(bytes + len);
        if self.bytes.try_update(Ordering::SeqCst, Ordering::SeqCst, room).is_err() {
            return Err(item);
        }
        self.q.push(item).inspect_err(|_| {
            self.bytes.fetch_sub(len, Ordering::SeqCst);
        })
    }

    /// Take the oldest packet. Its bytes count against the limit until [`PacketQueue::written`].
    fn pop(&self) -> Option<Item> {
        let item = self.q.pop()?;
        // The two streams arrive interleaved, so a packet taken can be older than one taken
        // before it; the span counts from the newest.
        self.taken_ns.fetch_max(item.order_ns, Ordering::Relaxed);
        Some(item)
    }

    /// A taken packet of `len` bytes has been written, or dropped.
    fn written(&self, len: usize) {
        self.bytes.fetch_sub(len, Ordering::SeqCst);
    }

    fn is_empty(&self) -> bool {
        self.q.is_empty()
    }
}

struct Shared {
    /// The inputs have ended: the encoders finish what they hold.
    stop: AtomicBool,
    /// Leave the file as it is: the encoders stop and the file thread does not finish the file.
    abandon: AtomicBool,
    /// The file has its first audio.
    started: AtomicBool,
    /// Late frames dropped by the video thread (queue overflows are counted by the queue).
    late: AtomicU64,
    /// Whether the video and the audio encoder thread are still running, by [`Track`].
    producing: [AtomicBool; 2],
    /// A failure is recorded in [`Shared::failure`]; the encoder threads test this for each
    /// frame and block instead of taking the lock.
    failed: AtomicBool,
    failure: Mutex<Option<Message>>,
    /// Where the two encoder threads are; see [`crate::writer`].
    timeline: Timeline,
    packets: PacketQueue,
    disk_wait: Duration,
}

impl Shared {
    fn new(packets: PacketQueue, disk_wait: Duration) -> Self {
        Shared {
            stop: AtomicBool::new(false),
            abandon: AtomicBool::new(false),
            started: AtomicBool::new(false),
            late: AtomicU64::new(0),
            producing: [AtomicBool::new(true), AtomicBool::new(true)],
            failed: AtomicBool::new(false),
            failure: Mutex::new(None),
            timeline: Timeline::default(),
            packets,
            disk_wait,
        }
    }

    /// Record `message` unless an earlier failure is recorded.
    fn fail(&self, message: Message) {
        let mut f = self.failure.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if f.is_none() {
            *f = Some(message);
        }
        self.failed.store(true, Ordering::SeqCst);
    }

    /// Whether the encoders stop: the recording is abandoned or has failed.
    fn halted(&self) -> bool {
        self.abandon.load(Ordering::SeqCst) || self.failed.load(Ordering::SeqCst)
    }

    fn failure(&self) -> Option<Message> {
        self.failure.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Hand `item` to the file thread, waiting for room for up to `disk_wait`. `false` when the
    /// recording is abandoned or the queue stayed full, which fails the recording.
    fn send(&self, mut item: Item) -> bool {
        let mut deadline = None;
        loop {
            match self.packets.try_push(item) {
                Ok(()) => return true,
                Err(back) => item = back,
            }
            if self.abandon.load(Ordering::SeqCst) {
                return false;
            }
            let now = Instant::now();
            if now >= *deadline.get_or_insert(now + self.disk_wait) {
                self.fail("the disk or an encoder could not keep up with the recording".into());
                return false;
            }
            std::thread::sleep(IDLE);
        }
    }

    /// Whether an encoder whose input queue is empty ends: the inputs have ended, or the
    /// recording is abandoned.
    fn ending(&self) -> bool {
        self.abandon.load(Ordering::SeqCst) || self.stop.load(Ordering::SeqCst)
    }
}

/// Marks the encoder thread of a track as ended when it ends, also when it ends by a panic.
struct Producing<'a>(&'a Shared, Track);

impl Drop for Producing<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.fail("an encoder stopped unexpectedly".into());
        }
        self.0.producing[self.1 as usize].store(false, Ordering::SeqCst);
    }
}

/// Fails the recording when the file thread ends by a panic.
struct Writing<'a>(&'a Shared);

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.fail("the recording could not be written".into());
            self.0.abandon.store(true, Ordering::SeqCst);
        }
    }
}

/// A file writer that counts the bytes in the file into [`EncoderStats::bytes`].
pub(crate) struct Counted<W> {
    inner: W,
    pos: u64,
    stats: Arc<EncoderStats>,
}

impl<W> Counted<W> {
    /// `inner`, counting into `stats` from its start.
    pub(crate) fn new(inner: W, stats: Arc<EncoderStats>) -> Self {
        Counted { inner, pos: 0, stats }
    }
}

impl<W: Write> Write for Counted<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.pos += n as u64;
        self.stats.bytes.fetch_max(self.pos, Ordering::Relaxed);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Seek> Seek for Counted<W> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        self.pos = self.inner.seek(to)?;
        Ok(self.pos)
    }
}

type Mux = MkvWriter<Counted<BufWriter<File>>>;

/// Nanoseconds of `n` frames at `fps_num / fps_den` frames per second.
fn frames_ns(n: i64, fps_num: u32, fps_den: u32) -> i64 {
    (i128::from(n) * NS * i128::from(fps_den) / i128::from(fps_num.max(1))) as i64
}

/// Nanoseconds of `n` samples at 48 kHz.
fn samples_ns(n: i64) -> i64 {
    (i128::from(n) * NS / i128::from(SAMPLE_RATE)) as i64
}

/// The file's tracks: H.264, HEVC or AV1 video (`record` is its `avcC`, `hvcC` or `av1C` record,
/// as the encoder's codec is), then an AAC audio track for each of the job's audio streams, named
/// as the job names them.
pub(crate) fn tracks(job: &OutputJob, record: Vec<u8>, aac: &AacSession) -> Vec<TrackSpec> {
    let v = job.video;
    let codec_id = match job.video_encoder.codec() {
        Codec::Hevc => "V_MPEGH/ISO/HEVC",
        Codec::Av1 => "V_AV1",
        _ => "V_MPEG4/ISO/AVC",
    };
    let mut video = TrackSpec::new(TrackKind::Video, codec_id);
    video.codec_private = record;
    video.default_duration_ns = u64::try_from(frames_ns(1, v.fps_num, v.fps_den)).ok();
    video.video_size = Some((v.width, v.height));
    // BT.709 at limited range, as the NV12 conversion writes it (H.273 code points; Range 1 is limited).
    video.color =
        Some(Color { matrix_coefficients: Some(1), range: Some(1), transfer_characteristics: Some(1), primaries: Some(1), ..Color::default() });
    let mut audio = TrackSpec::new(TrackKind::Audio, "A_AAC");
    audio.codec_private = aac.audio_specific_config();
    audio.audio = Some((f64::from(SAMPLE_RATE), CHANNELS as u64, None));
    audio.codec_delay_ns = u64::try_from(samples_ns(i64::from(aac.priming_samples()))).unwrap_or(0);
    let mut list = vec![video];
    if job.audio_streams.is_empty() {
        list.push(audio);
    } else {
        list.extend(job.audio_streams.iter().map(|name| TrackSpec { name: (!name.is_empty()).then(|| name.clone()), ..audio.clone() }));
    }
    list
}

/// Why the encoders of a [`Native`] failed, read without holding it.
pub(crate) struct FailureWatch(Arc<Shared>);

impl FailureWatch {
    /// The first failure; `None` while they run, or when they ended without one.
    pub(crate) fn get(&self) -> Option<Message> {
        self.0.failure()
    }
}

/// A recording through the built-in encoders.
pub struct Native {
    video: Arc<Fifo<Arc<PooledFrame>>>,
    /// One queue for each audio track; the first is [`Native::audio`].
    audio: Vec<Arc<Fifo<PooledBlock>>>,
    shared: Arc<Shared>,
    /// The video, audio and file threads.
    threads: Vec<JoinHandle<()>>,
    /// Upgradable while any of `threads` runs.
    alive: Weak<()>,
    stats: Arc<EncoderStats>,
    finished: Option<OutputStatus>,
}

#[cfg(test)]
thread_local! {
    /// The name of a thread [`Native::start_counted`] on this thread does not start in a test, as
    /// when the system has no thread to give.
    pub(crate) static NO_THREAD: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// Whether the threads of a [`Native`] are still running; see [`Native::workers`].
pub(crate) struct Workers(Weak<()>);

impl Workers {
    /// Whether any of the threads has not returned yet.
    pub(crate) fn running(&self) -> bool {
        self.0.strong_count() > 0
    }

    /// Threads that count as running while `alive` has a strong reference.
    #[cfg(test)]
    pub(crate) fn held_by(alive: &Arc<()>) -> Workers {
        Workers(Arc::downgrade(alive))
    }
}

impl Native {
    /// Open the encoders for `job` and start writing a Matroska file at `path`.
    pub fn start(job: &OutputJob, path: &Path) -> Result<Native, PluginError> {
        Self::start_file(job, path, PacketQueue::new(QUEUE_BYTES, QUEUE_SPAN_NS), DISK_WAIT)
    }

    fn start_file(job: &OutputJob, path: &Path, packets: PacketQueue, disk_wait: Duration) -> Result<Native, PluginError> {
        // A cluster ends at a keyframe, so the keyframe interval bounds what a file cut short loses
        // and what the writer holds in memory.
        if let RateControl::Bitrate { keyframe_s, .. } = job.rate
            && keyframe_s > RECORDING_KEYFRAME_S
        {
            return Err(PluginError::Message(message!(
                "an MKV recording through the built-in encoders needs a keyframe at least every {most} seconds, not every {seconds}",
                most = RECORDING_KEYFRAME_S,
                seconds = keyframe_s
            )));
        }
        let failed =
            |e: &dyn std::fmt::Display| PluginError::Message(message!("{file} could not be written: {error}", file = path.display(), error = e));
        let open = |tracks: Vec<TrackSpec>| -> Result<Box<dyn Sink>, PluginError> {
            let file = File::create(path).map_err(|e| failed(&e))?;
            let out = Counted { inner: BufWriter::with_capacity(1 << 20, file), pos: 0, stats: Arc::clone(&job.stats) };
            let opts = MuxOptions { writing_app: writing_app(), ..MuxOptions::default() };
            let mux = MkvWriter::new(out, tracks, opts).map_err(|e| failed(&e))?;
            Ok(Box::new(FileSink(mux)))
        };
        Self::start_with(job, open, packets, disk_wait)
    }

    /// Open the encoders for `job` and start them, with the packets going to the sink `open`
    /// makes from the file's tracks.
    pub(crate) fn start_with(
        job: &OutputJob,
        open: impl FnOnce(Vec<TrackSpec>) -> Result<Box<dyn Sink>, PluginError>,
        packets: PacketQueue,
        disk_wait: Duration,
    ) -> Result<Native, PluginError> {
        Self::start_counted(job, open, packets, disk_wait, &mut None)
    }

    /// [`Native::start_with`]. When a thread cannot start after another has, `left` gets the
    /// [`Workers`] of the threads that started: they are told to end, and each holds its encoder
    /// until it returns.
    pub(crate) fn start_counted(
        job: &OutputJob,
        open: impl FnOnce(Vec<TrackSpec>) -> Result<Box<dyn Sink>, PluginError>,
        packets: PacketQueue,
        disk_wait: Duration,
        left: &mut Option<Workers>,
    ) -> Result<Native, PluginError> {
        let v = job.video;
        if job.sample_rate != SAMPLE_RATE {
            return Err(PluginError::Message(message!(
                "the built-in encoders take audio at {rate} Hz, not {job_rate} Hz",
                rate = SAMPLE_RATE,
                job_rate = job.sample_rate
            )));
        }
        if v.pixel != PixelFormat::Nv12 {
            return Err(PluginError::Failed("the built-in encoders take NV12 frames".into()));
        }
        let streams = audio_stream_count(job)?;
        let params = VideoParams { width: v.width, height: v.height, fps_num: v.fps_num, fps_den: v.fps_den, rate: job.rate };
        let session = job.video_encoder.open(&job.video_encoder_settings, &params)?;
        let aac = (0..streams).map(|_| AacSession::new(job.audio_bitrate_kbps)).collect::<Result<Vec<_>, _>>()?;
        let first = aac.first().ok_or_else(|| PluginError::Failed("the recording has no audio encoder".into()))?;
        let sink = open(tracks(job, session.codec_private(), first))?;

        let fps = f64::from(v.fps_num) / f64::from(v.fps_den.max(1));
        let video = Arc::new(Fifo::new((fps.ceil() as usize).clamp(8, 240)));
        let audio = audio_queues(streams);
        let shared = Arc::new(Shared { timeline: Timeline::noting(Arc::clone(&job.stats)), ..Shared::new(packets, disk_wait) });
        let frame_bytes = PixelFormat::Nv12.frame_bytes(v.width, v.height).unwrap_or(0);
        // Each thread holds a strong reference until it returns; Native keeps only a weak one.
        let alive = Arc::new(());
        let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| {
            #[cfg(test)]
            if NO_THREAD.with(std::cell::Cell::get) == Some(name) {
                return Err(PluginError::Failed(format!("no thread for the {name}")));
            }
            let held = Arc::clone(&alive);
            std::thread::Builder::new()
                .name(name.into())
                .spawn(move || {
                    let _held = held;
                    f();
                })
                .map_err(PluginError::failed)
        };
        let mut threads = Vec::new();
        let (q, sh, st, start, rate) = (Arc::clone(&video), Arc::clone(&shared), Arc::clone(&job.stats), job.start, (v.fps_num, v.fps_den));
        let started = spawn("encoder video", Box::new(move || encode_video(session, &q, &sh, &st, start, rate, frame_bytes)));
        let started = started.and_then(|t| {
            threads.push(t);
            let (q, sh) = (audio.clone(), Arc::clone(&shared));
            spawn("encoder audio", Box::new(move || encode_audio(aac, &q, &sh, start)))
        });
        let started = started.and_then(|t| {
            threads.push(t);
            let sh = Arc::clone(&shared);
            spawn("encoder file", Box::new(move || write_file(sink, &sh)))
        });
        match started {
            Ok(t) => threads.push(t),
            Err(e) => {
                shared.abandon.store(true, Ordering::SeqCst);
                shared.stop.store(true, Ordering::SeqCst);
                *left = Some(Workers(Arc::downgrade(&alive)));
                return Err(e);
            }
        }
        let alive = Arc::downgrade(&alive);
        Ok(Native { video, audio, shared, threads, alive, stats: Arc::clone(&job.stats), finished: None })
    }

    /// Tells whether its video, audio and file threads are still running, also after it was
    /// dropped and a thread that did not end in time was left to end on its own.
    pub(crate) fn workers(&self) -> Workers {
        Workers(Weak::clone(&self.alive))
    }

    pub fn video(&self) -> Arc<Fifo<Arc<PooledFrame>>> {
        Arc::clone(&self.video)
    }

    /// What reads why the encoders failed, for a holder that does not hold them.
    pub(crate) fn failure_watch(&self) -> FailureWatch {
        FailureWatch(Arc::clone(&self.shared))
    }

    pub fn audio(&self) -> Arc<Fifo<PooledBlock>> {
        first_queue(&self.audio)
    }

    /// A queue for each audio track, in the job's order.
    pub fn audio_streams(&self) -> Vec<Arc<Fifo<PooledBlock>>> {
        self.audio.clone()
    }

    pub fn status(&self) -> OutputStatus {
        if let Some(s) = &self.finished {
            return s.clone();
        }
        self.stats.queued.store(self.video.len() as u64, Ordering::Relaxed);
        self.stats.dropped.store(self.dropped(), Ordering::Relaxed);
        if let Some(f) = self.shared.failure() {
            return OutputStatus::Failed(f);
        }
        if self.shared.started.load(Ordering::Relaxed) { OutputStatus::Running } else { OutputStatus::Starting }
    }

    /// Frames the encoders lost: dropped from the full video queue, or dropped late.
    pub(crate) fn dropped(&self) -> u64 {
        self.video.dropped() + self.shared.late.load(Ordering::Relaxed)
    }

    /// End the inputs and wait for the file to be finished.
    pub fn stop(&mut self) -> Result<(), PluginError> {
        self.end(FINISH_TIMEOUT)
    }

    /// End the inputs and wait up to `timeout` for the file to be finished. A file that is not
    /// finished by then is left as it is.
    fn end(&mut self, timeout: Duration) -> Result<(), PluginError> {
        let deadline = Instant::now() + timeout;
        self.end_by(deadline, deadline + END_GRACE)
    }

    /// Ends the inputs without waiting, so several encoders that stop together finish at once.
    pub(crate) fn ask_end(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
    }

    /// End the inputs and wait until `deadline` for the file to be finished. A file that is not
    /// finished by then is left as it is, and its file thread gets until `grace` to leave it.
    pub(crate) fn end_by(&mut self, deadline: Instant, grace: Instant) -> Result<(), PluginError> {
        let mut one = [self];
        end_together(&mut one, deadline, grace, &SystemEnd).pop().unwrap_or(Ok(()))
    }

    /// End the inputs and wait until `deadline`, read from `clock`, for the file to be finished.
    /// When it is not, the threads are told to leave the file as it is, and this says `false`.
    fn finish_by(&mut self, deadline: Instant, clock: &dyn EndClock) -> bool {
        if self.finished.is_some() {
            return true;
        }
        self.ask_end();
        let running = |threads: &[JoinHandle<()>]| threads.iter().any(|t| !t.is_finished());
        while running(&self.threads) && clock.now() < deadline {
            clock.pause();
        }
        let in_time = !running(&self.threads);
        if !in_time {
            // The file thread leaves the file as it is once it sees this; an encoder busy with a
            // frame ends when the frame is done.
            self.shared.abandon.store(true, Ordering::SeqCst);
        }
        in_time
    }

    /// After [`Native::finish_by`] said `in_time`: when the file was not finished in time, waits
    /// until `grace`, read from `clock`, for the file thread to leave it. Then gives how it ended.
    fn settle(&mut self, in_time: bool, grace: Instant, clock: &dyn EndClock) -> Result<(), PluginError> {
        if let Some(s) = &self.finished {
            return match s {
                OutputStatus::Failed(e) => Err(PluginError::Message(e.clone())),
                _ => Ok(()),
            };
        }
        if !in_time {
            while self.threads.last().is_some_and(|t| !t.is_finished()) && clock.now() < grace {
                clock.pause();
            }
        }
        for t in std::mem::take(&mut self.threads) {
            // A thread still running is left to end on its own.
            if t.is_finished() {
                let _ = t.join();
            }
        }
        let result = match self.shared.failure() {
            Some(f) => Err(PluginError::Message(f)),
            None if !in_time => {
                Err(PluginError::Failed("the recording was not finished in time; the file plays up to the last part written before the stop".into()))
            }
            None => Ok(()),
        };
        self.finished = Some(match &result {
            Ok(()) => OutputStatus::Stopped,
            Err(e) => OutputStatus::Failed(e.clone().into()),
        });
        result
    }
}

/// The time an end of encoders reads, and the pause between its looks at their threads.
pub(crate) trait EndClock {
    fn now(&self) -> Instant;
    fn pause(&self);
}

/// The system's clock, with a pause of 20 ms.
pub(crate) struct SystemEnd;

impl EndClock for SystemEnd {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn pause(&self) {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Ends `natives` together, reading the time from `clock`: each one's inputs end, all of them get
/// until `deadline` to finish their files, every one that has not is then told to leave its file as
/// it is, and they all get until `grace` for that. Gives each one's result, in order. One whose
/// wait runs to `deadline` does not take the others' time after it.
pub(crate) fn end_together(natives: &mut [&mut Native], deadline: Instant, grace: Instant, clock: &dyn EndClock) -> Vec<Result<(), PluginError>> {
    for n in natives.iter() {
        n.ask_end();
    }
    let in_time: Vec<bool> = natives.iter_mut().map(|n| n.finish_by(deadline, clock)).collect();
    natives.iter_mut().zip(in_time).map(|(n, in_time)| n.settle(in_time, grace, clock)).collect()
}

impl Drop for Native {
    fn drop(&mut self) {
        if self.finished.is_none() {
            let _ = self.stop();
        }
    }
}

/// When the video packet `p` is written relative to the sound, in frames. `last` is the order of
/// the packet before it and is moved on.
fn video_order(p: &Packet, last: &mut i64) -> i64 {
    // A keyframe starts a cluster at its presentation time, so the sound before that time goes
    // into the cluster before it. The frames after a keyframe in decoding order are shown after
    // it; one whose decoding time comes before the keyframe's presentation time is written with
    // the keyframe, so the order never goes back.
    let order = if p.keyframe { p.pts.max(p.dts) } else { p.dts };
    *last = order.max(*last);
    *last
}

/// Hand the video packets in `out` to the file thread; `false` when the recording cannot go on.
/// `last` is the order of the last packet handed over ([`video_order`]).
fn send_video(out: &mut Vec<Packet>, shared: &Shared, rate: (u32, u32), last: &mut i64) -> bool {
    for p in out.drain(..) {
        let order = video_order(&p, last);
        let item = Item {
            track: Track::Video,
            audio: 0,
            order_ns: frames_ns(order, rate.0, rate.1),
            pts_ns: frames_ns(p.pts, rate.0, rate.1),
            dts_ns: frames_ns(p.dts, rate.0, rate.1),
            keyframe: p.keyframe,
            data: p.data,
        };
        if !shared.send(item) {
            return false;
        }
    }
    true
}

fn encode_video(
    mut session: Box<dyn VideoSession>,
    q: &Fifo<Arc<PooledFrame>>,
    shared: &Shared,
    stats: &EncoderStats,
    start: Tick,
    rate: (u32, u32),
    frame_bytes: usize,
) {
    let _producing = Producing(shared, Track::Video);
    let fps = f64::from(rate.0) / f64::from(rate.1.max(1));
    let (mut next, mut coded, mut order) = (0u64, 0i64, i64::MIN);
    let mut last: Option<Arc<PooledFrame>> = None;
    let mut out = Vec::new();
    'frames: loop {
        if shared.halted() {
            return;
        }
        let Some(frame) = q.pop() else {
            if shared.ending() {
                break;
            }
            std::thread::sleep(IDLE);
            continue;
        };
        if frame.data.len() != frame_bytes {
            shared.fail(wrong_frame_size(frame.data.len(), frame_bytes));
            break;
        }
        let Some(secs) = seconds_since(start, frame.pts) else { continue };
        let Some((n, after)) = video_step(secs, next, fps, &shared.timeline) else {
            shared.late.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let fill = last.clone().unwrap_or_else(|| Arc::clone(&frame));
        for f in std::iter::repeat_n(&fill, n as usize).chain(std::iter::once(&frame)) {
            if let Err(e) = session.encode(&f.data, coded, &mut out) {
                shared.fail(e.into());
                break 'frames;
            }
            coded += 1;
            stats.frames.fetch_add(1, Ordering::Relaxed);
            if !send_video(&mut out, shared, rate, &mut order) {
                return;
            }
        }
        next = after;
        last = Some(frame);
    }
    // The packets that came out before a failure are still written.
    if let Err(e) = session.flush(&mut out) {
        shared.fail(e.into());
    }
    send_video(&mut out, shared, rate, &mut order);
}

/// Encode `frames` sample frames of silence, a block at a time.
fn encode_silence(session: &mut AacSession, mut frames: usize, silence: &[f32], out: &mut Vec<Vec<u8>>) {
    while frames > 0 {
        let n = frames.min(BLOCK_FRAMES);
        session.encode(silence.get(..n * CHANNELS).unwrap_or(silence), out);
        frames -= n;
    }
}

/// One audio track's encoder, and the packets it has made.
struct AudioTrack {
    session: AacSession,
    /// Access units handed to the file thread so far.
    units: i64,
    out: Vec<Vec<u8>>,
}

/// Hand the packets the tracks' encoders made to the file thread, merged by time: the earliest
/// packet of any track goes first, and packets of the same time go in track order. `false` when
/// the recording cannot go on.
fn send_audio(tracks: &mut [AudioTrack], delay_ns: i64, shared: &Shared) -> bool {
    let mut made: Vec<VecDeque<Vec<u8>>> = tracks.iter_mut().map(|t| VecDeque::from(std::mem::take(&mut t.out))).collect();
    loop {
        // Every access unit holds 1024 samples, so the track that has handed over the fewest
        // units has the earliest packet.
        let next = tracks.iter().zip(&made).enumerate().filter(|(_, (_, m))| !m.is_empty()).min_by_key(|(i, (t, _))| (t.units, *i));
        let Some((index, _)) = next else { return true };
        let (Some(t), Some(data)) = (tracks.get_mut(index), made.get_mut(index).and_then(VecDeque::pop_front)) else { return true };
        // The first units are the encoder's delay.
        let at = samples_ns(t.units * 1024) - delay_ns;
        t.units += 1;
        if !shared.send(Item { track: Track::Audio, audio: index, order_ns: at, pts_ns: at, dts_ns: at, keyframe: true, data }) {
            return false;
        }
    }
}

fn encode_audio(sessions: Vec<AacSession>, queues: &[Arc<Fifo<PooledBlock>>], shared: &Shared, start: Tick) {
    let _producing = Producing(shared, Track::Audio);
    let rate = f64::from(SAMPLE_RATE);
    let delay_ns = sessions.first().map_or(0, |s| samples_ns(i64::from(s.priming_samples())));
    let silence = vec![0f32; BLOCK_FRAMES * CHANNELS];
    let mut written = 0i64;
    let mut tracks: Vec<AudioTrack> = sessions.into_iter().map(|session| AudioTrack { session, units: 0, out: Vec::new() }).collect();
    let mut gather = Gather::new(queues);
    // Each track's packets go to the file thread after every track has taken the same block of
    // time, merged by time, so the packets of all tracks arrive in time order.
    loop {
        if shared.halted() {
            return;
        }
        let ending = shared.ending();
        let Some(at) = gather.ready(ending) else {
            if ending {
                break;
            }
            std::thread::sleep(IDLE);
            continue;
        };
        let frames = gather.frames(at);
        let placed = seconds_since(start, at).and_then(|secs| audio_step(secs, written, frames as i64, rate, &shared.timeline));
        let Some(gap) = placed else {
            gather.done(at);
            continue;
        };
        for (i, t) in tracks.iter_mut().enumerate() {
            encode_silence(&mut t.session, usize::try_from(gap).unwrap_or(0), &silence, &mut t.out);
            match gather.block(i, at) {
                Some(b) if b.samples.len() == frames * CHANNELS => t.session.encode(&b.samples, &mut t.out),
                // A track without a block at this time, or with a shorter one, is silent there.
                _ => encode_silence(&mut t.session, frames, &silence, &mut t.out),
            }
        }
        gather.done(at);
        written += gap + frames as i64;
        if !send_audio(&mut tracks, delay_ns, shared) {
            return;
        }
    }
    for t in &mut tracks {
        t.session.flush(&mut t.out);
    }
    send_audio(&mut tracks, delay_ns, shared);
}

/// The next packet to write from `pending` (video, then audio): the one with the earlier
/// decoding time. When only one stream has packets waiting, they wait for the other stream
/// unless its encoder has ended (`ended`, by [`Track`]). `Err` names the stream whose encoder fell
/// more than [`MAX_LAG_NS`] behind.
fn next_item(pending: &mut [VecDeque<Item>; 2], ended: [bool; 2]) -> Result<Option<Item>, Track> {
    let pick = match (pending[0].front(), pending[1].front()) {
        (Some(v), Some(a)) => usize::from(a.order_ns < v.order_ns),
        (None, None) => return Ok(None),
        (v, _) => {
            let (t, other) = if v.is_some() { (0, Track::Audio) } else { (1, Track::Video) };
            if !ended[other as usize] {
                let span = match (pending[t].front(), pending[t].back()) {
                    (Some(first), Some(last)) => last.order_ns.saturating_sub(first.order_ns),
                    _ => 0,
                };
                return if span > MAX_LAG_NS { Err(other) } else { Ok(None) };
            }
            t
        }
    };
    Ok(pending[pick].pop_front())
}

fn write_file(mut sink: Box<dyn Sink>, shared: &Shared) {
    let _writing = Writing(shared);
    let mut pending: [VecDeque<Item>; 2] = [VecDeque::new(), VecDeque::new()];
    let write = |sink: &mut Box<dyn Sink>, item: Item| -> Result<(), Message> {
        let audio = item.track == Track::Audio;
        sink.write(item)?;
        if audio {
            shared.started.store(true, Ordering::Relaxed);
        }
        Ok(())
    };
    loop {
        sink.poll();
        if shared.abandon.load(Ordering::SeqCst) {
            // Dropping the writer writes out what it has buffered, without finishing the file.
            return;
        }
        // Read the flags before the queue: a thread that has ended queued its last packet first.
        let ended = [0, 1].map(|t| !shared.producing[t].load(Ordering::SeqCst));
        let mut idle = true;
        while let Some(item) = shared.packets.pop() {
            pending[item.track as usize].push_back(item);
            idle = false;
        }
        let done = ended == [true, true] && shared.packets.is_empty();
        loop {
            let item = match next_item(&mut pending, ended) {
                Ok(Some(item)) => item,
                Ok(None) => break,
                Err(behind) => {
                    // The encoders end at the failure, and then the packets held here are written
                    // and the file is finished.
                    let seconds = MAX_LAG_NS / 1_000_000_000;
                    shared.fail(match behind {
                        Track::Video => message!(
                            "the video encoder fell more than {seconds} seconds behind; choose a faster preset or a smaller output size in Settings",
                            seconds = seconds
                        ),
                        Track::Audio => message!(
                            "the audio encoder fell more than {seconds} seconds behind; choose a faster preset or a smaller output size in Settings",
                            seconds = seconds
                        ),
                    });
                    break;
                }
            };
            let len = item.data.len();
            let wrote = write(&mut sink, item);
            shared.packets.written(len);
            if let Err(e) = wrote {
                shared.fail(e);
                shared.abandon.store(true, Ordering::SeqCst);
                return;
            }
            idle = false;
        }
        if done && pending.iter().all(VecDeque::is_empty) {
            break;
        }
        if idle {
            std::thread::sleep(IDLE);
        }
    }
    if let Err(e) = sink.finish() {
        shared.fail(e);
    }
}

/// The name a file written by the built-in encoders gives for the program that wrote it.
pub(crate) fn writing_app() -> String {
    format!("StudioCraft {}", env!("CARGO_PKG_VERSION"))
}

#[cfg(test)]
pub(crate) mod tests;

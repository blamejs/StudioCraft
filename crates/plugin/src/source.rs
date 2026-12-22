//! Sources: what scenes show and the mixer hears.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering, fence};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use studiocraft_media::audio::{AudioPool, PooledBlock, block_pool};
use studiocraft_media::clock::MasterClock;
use studiocraft_media::queue::{Fifo, Latest};
use studiocraft_media::video::{FramePool, PooledFrame, frame_pool};
use studiocraft_model::Settings;

use crate::{Plugin, PluginError};

/// What a source produces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceCaps {
    pub video: bool,
    pub audio: bool,
}

/// A source type.
pub trait Source: Plugin {
    fn caps(&self) -> SourceCaps;

    /// A running instance. Called on the source's own thread, which then calls
    /// [`SourceInstance::produce`] at the instance's [`Pace`]; the instance never leaves that
    /// thread, so it may hold handles that are not `Send` (audio streams, OS capture objects).
    fn create(&self, settings: &Settings, io: &SourceIo) -> Result<Box<dyn SourceInstance>, PluginError>;
}

/// How often a source's thread calls [`SourceInstance::produce`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pace {
    /// At a fixed interval (capture sources, media playback).
    Every(Duration),
    /// Once after creation and after each settings change (colors, images, text, and sources
    /// whose own callbacks push their output, like audio devices).
    Static,
}

/// A running source.
pub trait SourceInstance {
    fn pace(&self) -> Pace;
    /// Publish what is current into `io`.
    fn produce(&mut self, io: &SourceIo) -> Result<(), PluginError>;
    /// New settings (already normalized against the schema).
    fn update(&mut self, settings: &Settings, io: &SourceIo) -> Result<(), PluginError>;
    /// A note shown beside a source that works, such as a setting it cannot follow right now. It
    /// is read after each [`SourceInstance::produce`] and is not an error. `None` by default.
    fn notice(&self) -> Option<&'static str> {
        None
    }
}

/// What a video source shows.
pub enum VideoContent {
    /// A frame from the source's pool.
    Frame(PooledFrame),
    /// A solid color, `[r, g, b, a]`, of a size (drawn by the GPU; no pixels move).
    Solid { rgba: [u8; 4], width: u32, height: u32 },
    /// A captured picture that stays on the GPU: a texture shared by the capture's device. The
    /// compositor draws it opaque, or records on its ring why it cannot, and the source then
    /// publishes frames from memory instead.
    Shared(craft_gpu_interop::SharedFrame),
    /// Nothing (the source is not ready, or lost its device).
    Empty,
}

/// Where a source publishes video: a newest-wins mailbox the compositor reads, and the pool its
/// frames come from.
pub struct VideoOut {
    mailbox: Latest<VideoContent>,
    pool: Arc<FramePool>,
    /// Width in the high half, height in the low half.
    size: AtomicU64,
    /// Whether anything has been published, a picture or nothing.
    published: AtomicBool,
    /// Whether the source publishes nothing more until its next content ([`VideoOut::end`]).
    ended: AtomicBool,
    /// Whether the source is failing ([`VideoOut::set_failed`]).
    failed: AtomicBool,
    /// Told when the first content is published and when the source fails
    /// ([`VideoOut::notify_published`]).
    first: OnceLock<SyncSender<()>>,
}

impl Default for VideoOut {
    fn default() -> Self {
        Self {
            mailbox: Latest::new(),
            pool: frame_pool(),
            size: AtomicU64::new(0),
            published: AtomicBool::new(false),
            ended: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            first: OnceLock::new(),
        }
    }
}

impl VideoOut {
    /// A frame to fill, reused from the pool.
    pub fn frame(&self) -> PooledFrame {
        self.pool.take()
    }

    pub fn publish(&self, content: VideoContent) {
        let size = match &content {
            VideoContent::Frame(f) => (f.width, f.height),
            VideoContent::Solid { width, height, .. } => (*width, *height),
            VideoContent::Shared(f) => (f.width(), f.height()),
            // Nothing is shown, so there is no size.
            VideoContent::Empty => (0, 0),
        };
        self.ended.store(false, Ordering::Release);
        self.size.store((u64::from(size.0) << 32) | u64::from(size.1), Ordering::Relaxed);
        self.mailbox.publish(content);
        if !self.published.load(Ordering::Acquire) && !self.published.swap(true, Ordering::SeqCst) {
            self.tell();
        }
    }

    /// Marks whether the source's last start, picture or settings change failed. A source that
    /// begins to fail tells the waiter given to [`VideoOut::notify_published`], since it may
    /// never publish anything. The source's thread calls this after each of them, once the error
    /// can be read.
    pub fn set_failed(&self, failed: bool) {
        if self.failed.load(Ordering::Acquire) != failed {
            self.failed.store(failed, Ordering::SeqCst);
            if failed {
                self.tell();
            }
        }
    }

    /// Whether the source is failing ([`VideoOut::set_failed`]).
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// Wake the waiter, if there is one, about a flag that was just set.
    fn tell(&self) {
        fence(Ordering::SeqCst);
        if let Some(tx) = self.first.get() {
            let _ = tx.try_send(());
        }
    }

    /// Whether the source has published its first content, `Empty` included.
    pub fn published(&self) -> bool {
        self.published.load(Ordering::Acquire)
    }

    /// Marks that the source publishes nothing more until its next content, as for a file without
    /// video. The next [`VideoOut::publish`] clears the mark.
    pub fn end(&self) {
        self.ended.store(true, Ordering::Release);
    }

    /// Whether the source has called [`VideoOut::end`] since it last published.
    pub fn ended(&self) -> bool {
        self.ended.load(Ordering::Acquire)
    }

    /// Sends `()` on `tx` when the first content is published and each time the source begins to
    /// fail, or at once when it has published or is failing now. [`VideoOut::published`] and
    /// [`VideoOut::failed`] tell which; a source that recovers still sends for its first content.
    /// The call does not wait, and the source does not wait on the receiver: a full channel drops
    /// the message. The message can arrive twice when the first content or the failure comes
    /// during the call. Returns `false`, without sending, when a channel was already given.
    pub fn notify_published(&self, tx: SyncSender<()>) -> bool {
        if self.first.set(tx).is_err() {
            return false;
        }
        fence(Ordering::SeqCst);
        if (self.published.load(Ordering::SeqCst) || self.failed.load(Ordering::SeqCst))
            && let Some(tx) = self.first.get()
        {
            let _ = tx.try_send(());
        }
        true
    }

    /// The newest content since the last call (compositor side).
    pub fn take(&self) -> Option<VideoContent> {
        self.mailbox.take()
    }

    /// The size of the last content published, if any.
    pub fn size(&self) -> Option<(u32, u32)> {
        let v = self.size.load(Ordering::Relaxed);
        let (w, h) = ((v >> 32) as u32, (v & 0xffff_ffff) as u32);
        (w > 0 && h > 0).then_some((w, h))
    }

    /// Frames the compositor never showed because a newer one replaced them.
    pub fn replaced(&self) -> u64 {
        self.mailbox.replaced()
    }

    pub fn pool(&self) -> &Arc<FramePool> {
        &self.pool
    }
}

/// Where a source publishes audio: a queue of 48 kHz stereo blocks the mixer drains.
pub struct AudioOut {
    queue: Fifo<PooledBlock>,
    pool: Arc<AudioPool>,
    /// While set, the mixer reads nothing from the queue.
    held: AtomicBool,
}

/// Blocks of audio a source may queue before the oldest is dropped (about 0.7 s).
pub const AUDIO_QUEUE_BLOCKS: usize = 32;

impl Default for AudioOut {
    fn default() -> Self {
        Self { queue: Fifo::new(AUDIO_QUEUE_BLOCKS), pool: block_pool(), held: AtomicBool::new(false) }
    }
}

impl AudioOut {
    /// A block to fill, reused from the pool.
    pub fn block(&self) -> PooledBlock {
        self.pool.take()
    }

    pub fn push(&self, block: PooledBlock) {
        self.queue.push(block);
    }

    /// The oldest queued block (mixer side), or `None` while the queue is held.
    pub fn pop(&self) -> Option<PooledBlock> {
        if self.held.load(Ordering::Acquire) {
            return None;
        }
        self.queue.pop()
    }

    /// The blocks the mixer can read: 0 while the queue is held.
    pub fn queued(&self) -> usize {
        if self.held.load(Ordering::Acquire) {
            return 0;
        }
        self.queue.len()
    }

    /// Hold the queue, or release it. While it is held the mixer reads nothing, and blocks pushed
    /// in the meantime wait in the queue (the oldest are dropped when it is full) until
    /// [`AudioOut::clear`] throws them away or the hold is released.
    pub fn hold(&self, on: bool) {
        self.held.store(on, Ordering::Release);
    }

    /// Whether the queue is held ([`AudioOut::hold`]).
    pub fn is_held(&self) -> bool {
        self.held.load(Ordering::Acquire)
    }

    /// Throw away every queued block, held or not (source side).
    pub fn clear(&self) {
        while self.queue.pop().is_some() {}
    }

    /// Blocks dropped because the mixer fell behind.
    pub fn dropped(&self) -> u64 {
        self.queue.dropped()
    }

    /// Whether [`AudioOut::block`] would have to make a new block: the pool has made all it keeps
    /// and none is free.
    pub fn pool_exhausted(&self) -> bool {
        self.pool.exhausted()
    }
}

/// A source's outputs and the master clock, shared between its thread, any callback threads it
/// starts, the compositor and the mixer.
#[derive(Clone)]
pub struct SourceIo {
    pub clock: MasterClock,
    pub video: Arc<VideoOut>,
    pub audio: Arc<AudioOut>,
}

impl SourceIo {
    pub fn new(clock: MasterClock) -> Self {
        Self { clock, video: Arc::new(VideoOut::default()), audio: Arc::new(AudioOut::default()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_out_reports_the_size_of_the_last_content() {
        let v = VideoOut::default();
        assert_eq!(v.size(), None);
        v.publish(VideoContent::Solid { rgba: [0; 4], width: 640, height: 360 });
        assert_eq!(v.size(), Some((640, 360)));
        let mut f = v.frame();
        f.reshape(8, 4, studiocraft_media::video::PixelFormat::Rgba8);
        v.publish(VideoContent::Frame(f));
        assert_eq!(v.size(), Some((8, 4)));
        assert!(matches!(v.take(), Some(VideoContent::Frame(_))));
        assert_eq!(v.replaced(), 1);
    }

    #[test]
    fn a_held_audio_queue_gives_the_mixer_nothing() {
        let a = AudioOut::default();
        a.push(a.block());
        assert!(!a.is_held());
        a.hold(true);
        assert!(a.is_held());
        a.push(a.block());
        assert_eq!(a.queued(), 0);
        assert!(a.pop().is_none(), "the mixer reads nothing while the queue is held");
        a.hold(false);
        assert_eq!(a.queued(), 2, "the blocks waited in the queue");
        a.hold(true);
        a.clear();
        a.hold(false);
        assert!(a.pop().is_none(), "clear throws the blocks away while the queue is held");
    }

    #[test]
    fn video_out_reports_its_first_content_even_when_it_is_empty() {
        let v = VideoOut::default();
        assert!(!v.published());
        v.publish(VideoContent::Empty);
        assert!(v.published(), "a source with nothing to show has still answered");
        assert_eq!(v.size(), None);
    }

    #[test]
    fn video_out_is_ended_until_its_next_content() {
        let v = VideoOut::default();
        assert!(!v.ended());
        v.publish(VideoContent::Empty);
        v.end();
        assert!(v.ended(), "a file without video ends with nothing shown");
        v.publish(VideoContent::Empty);
        assert!(!v.ended(), "the next file's content clears the end");
    }

    #[test]
    fn video_out_tells_a_waiter_about_its_first_content_without_waiting() {
        use std::sync::mpsc::{TryRecvError, sync_channel};
        // Given before the first content: nothing arrives until it is published, and the caller
        // carries on in the meantime.
        let v = VideoOut::default();
        let (tx, rx) = sync_channel(1);
        assert!(v.notify_published(tx));
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty), "the content is late");
        v.publish(VideoContent::Solid { rgba: [0; 4], width: 640, height: 360 });
        assert_eq!(rx.try_recv(), Ok(()));
        assert_eq!(v.size(), Some((640, 360)), "the size is known when the message arrives");
        // Later content sends nothing more, and a full channel does not hold up `publish`.
        v.publish(VideoContent::Empty);
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
        // Given after the first content: the message is sent at once.
        let (tx, rx) = sync_channel(1);
        let late = VideoOut::default();
        late.publish(VideoContent::Empty);
        assert!(late.notify_published(tx));
        assert_eq!(rx.try_recv(), Ok(()));
        // A second channel is refused.
        let (tx, rx) = sync_channel(1);
        assert!(!late.notify_published(tx));
        assert_eq!(rx.try_recv(), Err(TryRecvError::Disconnected));
    }

    #[test]
    fn video_out_tells_a_waiter_when_the_source_fails_before_its_first_content() {
        use std::sync::mpsc::{TryRecvError, sync_channel};
        let v = VideoOut::default();
        let (tx, rx) = sync_channel(1);
        assert!(v.notify_published(tx));
        v.set_failed(true);
        assert_eq!(rx.try_recv(), Ok(()));
        assert!(v.failed() && !v.published(), "a failure is not content");
        v.set_failed(true);
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty), "the same failure is told once");
        // The source recovers, and its first content is still told.
        v.set_failed(false);
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
        v.publish(VideoContent::Empty);
        assert_eq!(rx.try_recv(), Ok(()));
        // Given while the source is failing: the message is sent at once.
        let failing = VideoOut::default();
        failing.set_failed(true);
        let (tx, rx) = sync_channel(1);
        assert!(failing.notify_published(tx));
        assert_eq!(rx.try_recv(), Ok(()));
        // Given after the source recovered: nothing arrives until its first content.
        let recovered = VideoOut::default();
        recovered.set_failed(true);
        recovered.set_failed(false);
        let (tx, rx) = sync_channel(1);
        assert!(recovered.notify_published(tx));
        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
        recovered.publish(VideoContent::Empty);
        assert_eq!(rx.try_recv(), Ok(()));
    }

    #[test]
    fn video_out_tells_a_waiter_on_another_thread() {
        let v = Arc::new(VideoOut::default());
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let source = Arc::clone(&v);
        let t = std::thread::spawn(move || source.publish(VideoContent::Solid { rgba: [0; 4], width: 8, height: 2 }));
        assert!(v.notify_published(tx));
        rx.recv().unwrap();
        assert_eq!(v.size(), Some((8, 2)));
        t.join().unwrap();
    }

    #[test]
    fn empty_content_clears_the_size() {
        let v = VideoOut::default();
        v.publish(VideoContent::Solid { rgba: [0; 4], width: 640, height: 360 });
        assert_eq!(v.size(), Some((640, 360)));
        v.publish(VideoContent::Empty);
        assert_eq!(v.size(), None, "a source that lost its picture has no size");
    }

    #[test]
    fn audio_out_is_a_bounded_queue() {
        let a = AudioOut::default();
        for _ in 0..(AUDIO_QUEUE_BLOCKS + 3) {
            let b = a.block();
            a.push(b);
        }
        assert_eq!(a.queued(), AUDIO_QUEUE_BLOCKS);
        assert_eq!(a.dropped(), 3);
    }
}

//! The parts of Linux screen capture that need no desktop: copying a stream buffer into a frame, and
//! handing the newest frame from the stream thread to the source thread. Camera capture hands its
//! frames over the same way on every system.

use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use crossbeam_queue::ArrayQueue;
use studiocraft_media::video::{MAX_FRAME_SIDE, PixelFormat, VideoFrame};

/// The byte order of a 4-byte pixel in a stream buffer. The `x` layouts carry no alpha.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    Rgba,
    Rgbx,
    Bgra,
    Bgrx,
}

/// Copy a `width` x `height` picture with rows `stride` bytes apart, starting `offset` bytes into
/// `bytes` (modulo its length) and `size` bytes long, into `frame`. A layout without alpha is made opaque. Returns
/// `false` and leaves `frame` alone when the picture does not fit in the buffer.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn copy_frame(bytes: &[u8], offset: u32, size: u32, stride: i32, width: u32, height: u32, layout: Layout, frame: &mut VideoFrame) -> bool {
    let (Ok(w), Ok(h), Ok(stride)) = (usize::try_from(width), usize::try_from(height), usize::try_from(stride)) else { return false };
    let Some(row) = w.checked_mul(4) else { return false };
    if w == 0 || h == 0 || stride < row {
        return false;
    }
    if bytes.is_empty() {
        return false;
    }
    // PipeWire chunk offsets are taken modulo the buffer's length.
    let start = usize::try_from(offset).map_or(0, |o| o % bytes.len());
    let end = start.saturating_add(usize::try_from(size).unwrap_or(usize::MAX)).min(bytes.len());
    let Some(region) = bytes.get(start..end) else { return false };
    // The last row needs only its pixels, not a whole stride.
    let Some(needed) = (h - 1).checked_mul(stride).and_then(|n| n.checked_add(row)) else { return false };
    if region.len() < needed {
        return false;
    }
    let format = match layout {
        Layout::Rgba | Layout::Rgbx => PixelFormat::Rgba8,
        Layout::Bgra | Layout::Bgrx => PixelFormat::Bgra8,
    };
    if !frame.reshape(width, height, format) {
        return false;
    }
    let opaque = matches!(layout, Layout::Rgbx | Layout::Bgrx);
    for (dst, src) in frame.data.chunks_exact_mut(row).zip(region.chunks(stride)) {
        let Some(src) = src.get(..row) else { return false };
        dst.copy_from_slice(src);
        if opaque {
            dst.iter_mut().skip(3).step_by(4).for_each(|a| *a = 255);
        }
    }
    true
}

/// Where a screen capture stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// The system picker is open, or the stream has not delivered a picture yet.
    Waiting,
    Streaming,
    /// The person canceled the system picker.
    Canceled,
    /// The stream ended: sharing was stopped from the desktop, or the shared window closed.
    Ended,
    Failed,
    /// The desktop has no screen-cast portal, or its session bus could not be reached.
    NoPortal,
}

impl State {
    fn from_u8(v: u8) -> State {
        match v {
            1 => State::Streaming,
            2 => State::Canceled,
            3 => State::Ended,
            4 => State::Failed,
            5 => State::NoPortal,
            _ => State::Waiting,
        }
    }
}

/// Hands the newest picture from the stream thread to the source thread without locks. The stream
/// thread fills a spare frame and publishes it; a picture the source thread has not taken yet is
/// replaced by the newer one and goes back to the spares.
pub struct FrameSlot {
    newest: ArrayQueue<VideoFrame>,
    spare: ArrayQueue<VideoFrame>,
    /// The bytes a spare has room for, from [`FrameSlot::prepare`]; 0 before it.
    room: AtomicUsize,
    state: AtomicU8,
}

/// Buffers the capture keeps for publishing, including the newest picture. A consumer may
/// temporarily hold that picture while its prior buffer is on the way back, leaving two for the
/// producer to fill and exchange.
pub(crate) const SPARE_FRAMES: usize = 3;

/// Passes [`FrameSlot::prepare`] makes over the spares at most: one that finds small spares, one
/// that a `take` disturbs, and one that puts that right.
const PREPARE_PASSES: usize = 3;

impl Default for FrameSlot {
    fn default() -> Self {
        FrameSlot { newest: ArrayQueue::new(1), spare: ArrayQueue::new(SPARE_FRAMES), room: AtomicUsize::new(0), state: AtomicU8::new(0) }
    }
}

impl FrameSlot {
    pub fn state(&self) -> State {
        State::from_u8(self.state.load(Ordering::Acquire))
    }

    /// Set the state; a capture that was canceled, ended or failed stays that way.
    pub fn set_state(&self, s: State) {
        let v = match s {
            State::Waiting => 0,
            State::Streaming => 1,
            State::Canceled => 2,
            State::Ended => 3,
            State::Failed => 4,
            State::NoPortal => 5,
        };
        let mut old = self.state.load(Ordering::Acquire);
        while old <= 1 {
            match self.state.compare_exchange_weak(old, v, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return,
                Err(now) => old = now,
            }
        }
    }

    /// A frame for the stream thread to fill: a spare one, or a new one when there is none. A spare
    /// from before [`FrameSlot::prepare`] asked for more room is dropped.
    pub fn spare(&self) -> VideoFrame {
        let room = self.room.load(Ordering::Acquire);
        std::iter::from_fn(|| self.spare.pop()).take(SPARE_FRAMES).find(|f| f.data.capacity() >= room).unwrap_or_default()
    }

    /// Give back a frame from [`FrameSlot::spare`] that was not filled.
    pub fn recycle(&self, frame: VideoFrame) {
        let _ = self.spare.push(frame);
    }

    /// Publish a filled frame.
    pub fn publish(&self, frame: VideoFrame) {
        if let Some(old) = self.newest.force_push(frame) {
            let _ = self.spare.push(old);
        }
        self.set_state(State::Streaming);
    }

    /// Give the spares room for a picture of `bytes`, adding spares until [`SPARE_FRAMES`] frames
    /// are in the slot, so the stream thread fills pictures of that size without allocating. Call it
    /// before frames arrive or between two frames, never while a frame is being filled.
    pub fn prepare(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        // The newest picture counts only when it cannot be one from before the size grew.
        let grew = self.room.swap(bytes, Ordering::AcqRel) < bytes;
        // A `take` that runs at the same time can put back one frame with the room asked for
        // before, in the place of a frame pushed here. Another pass then gives that one room.
        for _ in 0..PREPARE_PASSES {
            let mut settled = true;
            // A frame pushed back goes behind the others, so every spare comes out.
            for _ in 0..SPARE_FRAMES {
                let Some(mut frame) = self.spare.pop() else { break };
                settled &= frame.data.capacity() >= bytes;
                make_room(&mut frame, bytes);
                settled &= self.spare.push(frame).is_ok();
            }
            let newest = if grew { 0 } else { self.newest.len() };
            for _ in self.spare.len() + newest..SPARE_FRAMES {
                let mut frame = VideoFrame::default();
                make_room(&mut frame, bytes);
                settled &= self.spare.push(frame).is_ok();
            }
            if settled {
                break;
            }
        }
    }

    /// Swap the newest picture into `frame`, keeping `frame`'s old buffer as a spare with the room
    /// [`FrameSlot::prepare`] asked for. Returns `false` when no new picture has arrived since the
    /// last call.
    pub fn take(&self, frame: &mut VideoFrame) -> bool {
        let Some(mut newest) = self.newest.pop() else { return false };
        std::mem::swap(frame, &mut newest);
        make_room(&mut newest, self.room.load(Ordering::Acquire));
        let _ = self.spare.push(newest);
        true
    }
}

/// Bytes of a `width` x `height` picture in a 4-byte layout; 0 for a size no frame can have.
pub fn picture_bytes(width: u32, height: u32) -> usize {
    if width.max(height) > MAX_FRAME_SIDE {
        return 0;
    }
    PixelFormat::Rgba8.frame_bytes(width, height).unwrap_or(0)
}

/// Replace `frame` with an empty one that has room for `bytes` when its own buffer is smaller. The
/// frame stays as it is when there is no memory for that.
fn make_room(frame: &mut VideoFrame, bytes: usize) {
    if frame.data.capacity() >= bytes {
        return;
    }
    let mut data = Vec::new();
    if data.try_reserve_exact(bytes).is_ok() {
        *frame = VideoFrame { data, ..VideoFrame::default() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 2 x 2 picture with 12-byte rows (4 bytes of padding), pixels numbered from 1.
    fn padded() -> Vec<u8> {
        let mut b = Vec::new();
        for y in 0..2u8 {
            for x in 0..2u8 {
                let p = 1 + y * 2 + x;
                b.extend([p, p + 10, p + 20, 0]);
            }
            b.extend([99; 4]);
        }
        b
    }

    #[test]
    fn rows_are_copied_without_their_padding_and_x_layouts_are_opaque() {
        let b = padded();
        let mut f = VideoFrame::default();
        assert!(copy_frame(&b, 0, 24, 12, 2, 2, Layout::Bgrx, &mut f));
        assert_eq!((f.width, f.height, f.format), (2, 2, PixelFormat::Bgra8));
        assert_eq!(f.data, [1, 11, 21, 255, 2, 12, 22, 255, 3, 13, 23, 255, 4, 14, 24, 255]);
        assert!(copy_frame(&b, 0, 24, 12, 2, 2, Layout::Rgba, &mut f));
        assert_eq!(f.format, PixelFormat::Rgba8);
        assert_eq!(f.data, [1, 11, 21, 0, 2, 12, 22, 0, 3, 13, 23, 0, 4, 14, 24, 0]);
        assert!(copy_frame(&b, 0, 24, 12, 2, 2, Layout::Bgra, &mut f));
        assert_eq!(f.format, PixelFormat::Bgra8);
        assert_eq!(f.data[3], 0, "a layout with alpha keeps it");
    }

    #[test]
    fn the_last_row_needs_no_padding() {
        let b = padded();
        let mut f = VideoFrame::default();
        assert!(copy_frame(&b, 0, 20, 12, 2, 2, Layout::Rgbx, &mut f));
        assert!(!copy_frame(&b, 0, 19, 12, 2, 2, Layout::Rgbx, &mut f));
    }

    #[test]
    fn a_picture_that_does_not_fit_is_refused() {
        let b = padded();
        let mut f = VideoFrame::default();
        assert!(copy_frame(&b, 0, 24, 12, 2, 2, Layout::Rgba, &mut f));
        let before = f.data.clone();
        // Rows shorter than the pixels, negative strides, empty and oversized pictures, offsets
        // past the end, and a size that the buffer cuts short.
        assert!(!copy_frame(&b, 0, 24, 4, 2, 2, Layout::Rgba, &mut f));
        assert!(!copy_frame(&b, 0, 24, -12, 2, 2, Layout::Rgba, &mut f));
        assert!(!copy_frame(&b, 0, 24, 12, 0, 2, Layout::Rgba, &mut f));
        assert!(!copy_frame(&b, 0, 24, 12, 2, 0, Layout::Rgba, &mut f));
        assert!(!copy_frame(&b, 0, 24, 12, 2, 3, Layout::Rgba, &mut f));
        assert!(!copy_frame(&b, 8, 24, 12, 2, 2, Layout::Rgba, &mut f));
        assert!(!copy_frame(&b, 8, u32::MAX, 12, 2, 2, Layout::Rgba, &mut f));
        assert!(!copy_frame(&[], 0, 24, 12, 2, 2, Layout::Rgba, &mut f));
        assert!(!copy_frame(&b, 0, u32::MAX, i32::MAX, u32::MAX, u32::MAX, Layout::Rgba, &mut f));
        assert_eq!(f.data, before, "a refused picture leaves the frame alone");
    }

    #[test]
    fn a_chunk_size_past_the_buffer_is_cut_to_the_buffer() {
        let b = padded();
        let mut f = VideoFrame::default();
        assert!(copy_frame(&b, 0, u32::MAX, 12, 2, 2, Layout::Rgba, &mut f));
        assert_eq!(f.data[12], 4);
    }

    #[test]
    fn an_offset_is_taken_modulo_the_buffer_length() {
        let b = padded();
        let mut f = VideoFrame::default();
        assert!(copy_frame(&b, 24, 24, 12, 2, 2, Layout::Rgba, &mut f));
        assert_eq!(f.data[0], 1);
        assert!(copy_frame(&b, 36, 12, 12, 2, 1, Layout::Rgba, &mut f));
        assert_eq!(f.data[0], 3);
    }

    #[test]
    fn a_resized_stream_reshapes_the_frame() {
        let mut f = VideoFrame::default();
        assert!(copy_frame(&[7; 16], 0, 16, 8, 2, 2, Layout::Rgba, &mut f));
        assert_eq!((f.width, f.height), (2, 2));
        assert!(copy_frame(&[7; 12], 0, 12, 12, 3, 1, Layout::Rgba, &mut f));
        assert_eq!((f.width, f.height, f.data.len()), (3, 1, 12));
    }

    fn frame(w: u32) -> VideoFrame {
        let mut f = VideoFrame::default();
        assert!(f.reshape(w, 1, PixelFormat::Rgba8));
        f
    }

    #[test]
    fn the_newest_picture_replaces_one_not_taken_yet() {
        let slot = FrameSlot::default();
        let mut out = VideoFrame::default();
        assert!(!slot.take(&mut out), "nothing published yet");
        assert_eq!(slot.state(), State::Waiting);
        slot.publish(frame(1));
        slot.publish(frame(2));
        assert_eq!(slot.state(), State::Streaming);
        assert!(slot.take(&mut out));
        assert_eq!(out.width, 2);
        assert!(!slot.take(&mut out), "each picture is taken once");
        // The replaced picture and the taken frame's old buffer are reused.
        assert_eq!(slot.spare().width, 1);
        assert_eq!(slot.spare().width, 0);
    }

    #[test]
    fn a_capture_that_stopped_stays_stopped() {
        for end in [State::Canceled, State::Ended, State::Failed, State::NoPortal] {
            let slot = FrameSlot::default();
            slot.set_state(end);
            slot.publish(frame(1));
            slot.set_state(State::Waiting);
            assert_eq!(slot.state(), end);
        }
    }

    #[test]
    fn spares_are_bounded() {
        let slot = FrameSlot::default();
        let mut out = VideoFrame::default();
        for w in 1..10 {
            slot.publish(frame(w));
            assert!(slot.take(&mut out));
        }
        let mut count = 0;
        while slot.spare.pop().is_some() {
            count += 1;
        }
        assert!(count <= SPARE_FRAMES);
    }

    #[test]
    fn a_prepared_slot_has_room_for_every_picture() {
        let slot = FrameSlot::default();
        slot.prepare(picture_bytes(4, 1));
        for round in 0..6 {
            let mut f = slot.spare();
            assert!(f.data.capacity() >= 16, "picture {round} needs no new buffer");
            assert!(f.reshape(4, 1, PixelFormat::Rgba8));
            slot.publish(f);
            // The source takes some of the pictures, each into a frame that never held one.
            if round != 1 {
                assert!(slot.take(&mut VideoFrame::default()));
            }
        }
    }

    #[test]
    fn pictures_from_before_the_size_grew_do_not_come_back_as_spares() {
        let slot = FrameSlot::default();
        slot.prepare(picture_bytes(1, 1));
        let mut f = slot.spare();
        assert!(f.reshape(1, 1, PixelFormat::Rgba8));
        slot.publish(f);
        // The small picture is still the newest one, and the source takes none of the larger ones.
        slot.prepare(picture_bytes(4, 1));
        for round in 0..5 {
            let mut f = slot.spare();
            assert!(f.data.capacity() >= 16, "picture {round} needs no new buffer");
            assert!(f.reshape(4, 1, PixelFormat::Rgba8));
            slot.publish(f);
        }
    }

    #[test]
    fn preparing_again_for_the_same_size_counts_the_newest_picture() {
        let slot = FrameSlot::default();
        slot.prepare(picture_bytes(4, 1));
        slot.publish(slot.spare());
        slot.prepare(picture_bytes(4, 1));
        assert_eq!((slot.newest.len(), slot.spare.len()), (1, SPARE_FRAMES - 1));
    }

    #[test]
    fn publishing_reuses_buffers_while_a_taken_picture_is_in_flight() {
        let slot = FrameSlot::default();
        let bytes = picture_bytes(4, 1);
        slot.prepare(bytes);
        slot.publish(slot.spare());
        slot.prepare(bytes);

        // Pause the consumer after it takes the picture, before it can return a spare.
        let taken = slot.newest.pop().unwrap();
        for _ in 0..5 {
            let mut frame = slot.spare();
            assert!(frame.data.capacity() >= bytes);
            assert!(frame.reshape(4, 1, PixelFormat::Rgba8));
            slot.publish(frame);
        }
        slot.recycle(taken);
    }

    #[test]
    fn a_size_no_frame_can_have_prepares_nothing() {
        assert_eq!(picture_bytes(3840, 2160), 33_177_600);
        for (w, h) in [(0, 9), (MAX_FRAME_SIDE + 1, 1), (1, u32::MAX), (u32::MAX, u32::MAX)] {
            let slot = FrameSlot::default();
            slot.prepare(picture_bytes(w, h));
            assert_eq!(slot.spare.len(), 0, "{w} x {h}");
        }
    }
}

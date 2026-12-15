//! Still pictures of the canvas: asking the compositor for one, and PNG files of them for render
//! previews.

use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};

use image::imageops::FilterType;
use image::{ExtendedColorType, ImageBuffer, ImageEncoder, Rgba};
use studiocraft_render::{CaptureRequest, RenderError, RenderShared, View};

use crate::{Capture, StudioError};

/// Where the compositor's answer to one still capture request arrives.
pub(crate) type Answer = Receiver<Result<Capture, RenderError>>;

/// Ask the compositor for a still picture of `view` after its next frame, and wait at most
/// `timeout` for it.
///
/// A request whose wait ran out keeps its place in [`RenderShared::captures`] until the frame
/// thread takes it, so its answer is kept in `given_up`. The next call first waits for those
/// answers, which arrive once the frame thread has read the pictures back, and drops them. Only
/// then does it ask again, so a caller that tries again after a timeout gets a picture drawn
/// after its new request instead of [`StudioError::CaptureBusy`]. Answers that have not arrived
/// when `timeout` ends stay in `given_up`. When a positive `timeout` has run out by the time those
/// answers are dropped, the call returns [`StudioError::CaptureTimeout`] without asking again.
pub(crate) fn ask(shared: &RenderShared, given_up: &Mutex<Vec<Answer>>, view: View, timeout: Duration) -> Result<Capture, StudioError> {
    // A wait too long to add to the current time has no end.
    ask_by(shared, given_up, view, timeout, Instant::now().checked_add(timeout))
}

/// [`ask`] with its end given as `deadline` (`None` for no end); `timeout` is the wait reported in
/// [`StudioError::CaptureTimeout`].
pub(crate) fn ask_by(
    shared: &RenderShared,
    given_up: &Mutex<Vec<Answer>>,
    view: View,
    timeout: Duration,
    deadline: Option<Instant>,
) -> Result<Capture, StudioError> {
    let left = || deadline.map_or(Duration::MAX, |d| d.saturating_duration_since(Instant::now()));
    // The lock is not held while waiting, so another caller is not kept waiting for this one.
    let mut earlier = std::mem::take(&mut *given_up.lock().unwrap_or_else(|e| e.into_inner()));
    while let Some(answer) = earlier.first() {
        if let Err(RecvTimeoutError::Timeout) = answer.recv_timeout(left()) {
            given_up.lock().unwrap_or_else(|e| e.into_inner()).append(&mut earlier);
            return Err(StudioError::CaptureTimeout(timeout));
        }
        // Answered, or dropped unanswered because the frame thread stopped after taking it.
        earlier.remove(0);
    }
    // An answer that was already waiting is taken even when no time is left, so check again: a
    // request made now could not be waited for and would only hold a place in the queue. A zero
    // `timeout` still asks, so that a later call can collect the answer.
    if !timeout.is_zero() && left().is_zero() {
        return Err(StudioError::CaptureTimeout(timeout));
    }
    let (reply, answer) = sync_channel(1);
    if shared.captures.push(CaptureRequest { view, reply }).is_err() {
        return Err(StudioError::CaptureBusy);
    }
    match answer.recv_timeout(left()) {
        Ok(Ok(capture)) => Ok(capture),
        Ok(Err(e)) => Err(StudioError::Gpu(e.to_string())),
        Err(RecvTimeoutError::Timeout) => {
            given_up.lock().unwrap_or_else(|e| e.into_inner()).push(answer);
            Err(StudioError::CaptureTimeout(timeout))
        }
        Err(RecvTimeoutError::Disconnected) => Err(StudioError::Gpu("the compositor stopped".into())),
    }
}

/// Largest side of an encoded picture.
pub const MAX_PNG_SIDE: u32 = 4096;

/// The size a `width` x `height` picture is scaled to so that its longer side is at most
/// `max_side` (0 means full size), keeping its aspect. Neither side is capped above
/// [`MAX_PNG_SIDE`], and neither side drops below 1.
pub fn scaled_size(width: u32, height: u32, max_side: u32) -> (u32, u32) {
    let limit = if max_side == 0 { MAX_PNG_SIDE } else { max_side.min(MAX_PNG_SIDE) };
    let longer = width.max(height).max(1);
    if longer <= limit {
        return (width.max(1), height.max(1));
    }
    let scale = f64::from(limit) / f64::from(longer);
    let side = |v: u32| ((f64::from(v) * scale).round() as u32).clamp(1, limit);
    (side(width), side(height))
}

/// Encode `capture` as PNG, scaled down so its longer side is at most `max_side` (0 means full
/// size; at most [`MAX_PNG_SIDE`] either way).
pub fn png(capture: &Capture, max_side: u32) -> Result<Vec<u8>, StudioError> {
    let (w, h) = (capture.width, capture.height);
    let expected = u64::from(w).checked_mul(u64::from(h)).and_then(|n| n.checked_mul(4));
    if w == 0 || h == 0 || expected != Some(capture.rgba.len() as u64) {
        return Err(StudioError::Image(format!("a {w} x {h} picture cannot hold {} bytes", capture.rgba.len())));
    }
    let Some(full) = ImageBuffer::<Rgba<u8>, &[u8]>::from_raw(w, h, capture.rgba.as_slice()) else {
        return Err(StudioError::Image(format!("a {w} x {h} picture cannot hold {} bytes", capture.rgba.len())));
    };
    let (tw, th) = scaled_size(w, h, max_side);
    let mut out = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut out);
    let written = if (tw, th) == (w, h) {
        encoder.write_image(full.as_raw(), w, h, ExtendedColorType::Rgba8)
    } else {
        let small = image::imageops::resize(&full, tw, th, FilterType::Triangle);
        encoder.write_image(small.as_raw(), tw, th, ExtendedColorType::Rgba8)
    };
    written.map_err(|e| StudioError::Image(e.to_string()))?;
    Ok(out)
}

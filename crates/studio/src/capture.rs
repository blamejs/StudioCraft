//! Still pictures of the canvas: asking the compositor for one, and PNG files of them for render
//! previews.

use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError, sync_channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use image::imageops::FilterType;
use image::{ExtendedColorType, ImageBuffer, ImageEncoder, Rgba};
use studiocraft_render::{CaptureRequest, RenderError, RenderShared, View};

use crate::{Capture, StudioError};

/// Where the compositor's answer to one still capture request arrives.
pub(crate) type Answer = Receiver<Result<Capture, RenderError>>;

/// Disconnects once the frame thread has taken a still capture request, whose caller stopped
/// waiting for it, from the queue: [`CaptureRequest::done`]'s receiver.
pub(crate) type Pending = Receiver<()>;

/// One caller's series of still captures, each tried again after the one before it timed out.
///
/// A capture asked with [`crate::Studio::capture_try`] takes the answer to an earlier try of the
/// same series and view when that answer arrives within its wait, instead of dropping it and
/// asking again. Use a new `Tries` for each picture: a series that started before a change shows
/// the canvas from before it. The answers to its tries are kept until it is dropped.
#[derive(Debug)]
pub struct Tries(Arc<()>);

impl Tries {
    /// A series no earlier capture belongs to.
    pub fn new() -> Self {
        Self(Arc::new(()))
    }

    /// Whether `kept` was a try of this series.
    fn asked(&self, kept: &Kept) -> bool {
        kept.tries.as_ref().is_some_and(|series| series.ptr_eq(&Arc::downgrade(&self.0)))
    }
}

impl Default for Tries {
    fn default() -> Self {
        Self::new()
    }
}

/// A still capture request whose caller stopped waiting before its answer arrived, and what it
/// was asked for.
pub(crate) struct Kept {
    pending: Pending,
    /// Where the answer arrives, kept only for a try of a series so that a later try can take it.
    answer: Option<Answer>,
    view: View,
    /// The series the request was a try of, if any.
    tries: Option<Weak<()>>,
}

impl Kept {
    /// Whether the request is still in the queue, holding a place there.
    fn queued(&self) -> bool {
        matches!(self.pending.try_recv(), Err(TryRecvError::Empty))
    }

    /// Whether a later try of the request's series can still take its answer.
    fn wanted(&self) -> bool {
        self.answer.is_some() && self.tries.as_ref().is_some_and(|series| series.strong_count() > 0)
    }
}

/// Ask the compositor for a still picture of `view` after its next frame, and wait at most
/// `timeout` for it.
///
/// A request whose wait ran out keeps its place in [`RenderShared::captures`] until the frame
/// thread takes it. Its caller drops the receiver of the picture, so a picture that arrives late
/// is freed at once, and keeps only the request's [`Pending`] in `given_up`. When the queue is
/// full, the next call waits for the frame thread to take those requests before it asks again,
/// so a caller that tries again after a timeout gets a picture drawn after its new request instead
/// of [`StudioError::CaptureBusy`]. While the queue has room, it asks at once. Requests still in
/// the queue when `timeout` ends stay in `given_up`. When a positive `timeout` has run out before
/// the request is made, the call returns [`StudioError::CaptureTimeout`] without asking.
pub(crate) fn ask(shared: &RenderShared, given_up: &Mutex<Vec<Kept>>, view: View, timeout: Duration) -> Result<Capture, StudioError> {
    // A wait too long to add to the current time has no end.
    ask_by(shared, given_up, view, timeout, Instant::now().checked_add(timeout))
}

/// [`ask`] with its end given as `deadline` (`None` for no end); `timeout` is the wait reported in
/// [`StudioError::CaptureTimeout`].
pub(crate) fn ask_by(
    shared: &RenderShared,
    given_up: &Mutex<Vec<Kept>>,
    view: View,
    timeout: Duration,
    deadline: Option<Instant>,
) -> Result<Capture, StudioError> {
    ask_as(shared, given_up, view, timeout, deadline, None)
}

/// [`ask`] as a try of `tries`. A try that times out keeps the receiver of its picture. When an
/// earlier try of the same series and view timed out, the next try waits within `timeout` for
/// that answer and returns it, and makes no new request.
pub(crate) fn ask_again(
    shared: &RenderShared,
    given_up: &Mutex<Vec<Kept>>,
    view: View,
    timeout: Duration,
    tries: &Tries,
) -> Result<Capture, StudioError> {
    // A wait too long to add to the current time has no end.
    ask_as(shared, given_up, view, timeout, Instant::now().checked_add(timeout), Some(tries))
}

fn ask_as(
    shared: &RenderShared,
    given_up: &Mutex<Vec<Kept>>,
    view: View,
    timeout: Duration,
    deadline: Option<Instant>,
    tries: Option<&Tries>,
) -> Result<Capture, StudioError> {
    let left = || deadline.map_or(Duration::MAX, |d| d.saturating_duration_since(Instant::now()));
    let give_back = |mut rest: Vec<Kept>| given_up.lock().unwrap_or_else(|e| e.into_inner()).append(&mut rest);
    // The lock is not held while waiting, so another caller is not kept waiting for this one.
    let mut earlier = std::mem::take(&mut *given_up.lock().unwrap_or_else(|e| e.into_inner()));
    let own = earlier.iter().position(|kept| tries.is_some_and(|t| t.asked(kept)) && kept.view == view && kept.answer.is_some());
    if let Some(at) = own {
        let kept = earlier.remove(at);
        if let Some(answer) = &kept.answer {
            match answer.recv_timeout(left()) {
                Ok(got) => {
                    give_back(earlier);
                    return got.map_err(|e| StudioError::Gpu(e.to_string()));
                }
                Err(RecvTimeoutError::Timeout) => {
                    earlier.insert(at, kept);
                    give_back(earlier);
                    return Err(StudioError::CaptureTimeout(timeout));
                }
                // Dropped unanswered because the frame thread stopped after taking it: ask again.
                Err(RecvTimeoutError::Disconnected) => {}
            }
        }
    }
    // Requests the frame thread has taken hold no place. Their answers are kept only for a later
    // try of a series that still exists.
    let (queued, taken): (Vec<Kept>, Vec<Kept>) = earlier.into_iter().partition(Kept::queued);
    let mut earlier = queued;
    give_back(taken.into_iter().filter(Kept::wanted).collect());
    let (reply, answer) = sync_channel(1);
    let (done, pending) = sync_channel(1);
    let mut request = CaptureRequest { view, reply, done: Some(done) };
    loop {
        // A taken request is noticed even when no time is left, so the time is checked before
        // each try: a request made now could not be waited for and would only hold a place in the
        // queue. A zero `timeout` still asks.
        if !timeout.is_zero() && left().is_zero() {
            give_back(earlier);
            return Err(StudioError::CaptureTimeout(timeout));
        }
        match shared.captures.push(request) {
            Ok(()) => break,
            Err(back) => request = back,
        }
        // The queue is full: wait for the frame thread to take a request given up earlier, which
        // frees its place.
        let Some(first) = earlier.first() else {
            return Err(StudioError::CaptureBusy);
        };
        if let Err(RecvTimeoutError::Timeout) = first.pending.recv_timeout(left()) {
            give_back(earlier);
            return Err(StudioError::CaptureTimeout(timeout));
        }
        let taken = earlier.remove(0);
        if taken.wanted() {
            give_back(vec![taken]);
        }
    }
    give_back(earlier);
    match answer.recv_timeout(left()) {
        Ok(Ok(capture)) => Ok(capture),
        Ok(Err(e)) => Err(StudioError::Gpu(e.to_string())),
        Err(RecvTimeoutError::Timeout) => {
            // A capture that is not a try drops the receiver, so a late picture is freed at once.
            let answer = tries.map(|_| answer);
            given_up.lock().unwrap_or_else(|e| e.into_inner()).push(Kept { pending, answer, view, tries: tries.map(|t| Arc::downgrade(&t.0)) });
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

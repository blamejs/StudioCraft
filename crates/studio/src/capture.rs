//! Still pictures of the canvas: asking the compositor for one, and PNG files of them for render
//! previews.

use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError, sync_channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use image::imageops::FilterType;
use image::{ExtendedColorType, ImageBuffer, ImageEncoder, Rgba};
use studiocraft_media::message;
use studiocraft_render::{CaptureRequest, RenderError, RenderShared, View};

use crate::{Capture, StudioError};

/// Where the compositor's answer to one still capture request arrives. Dropping it tells the frame
/// thread that nobody waits for the picture.
#[derive(Debug)]
struct Answer {
    picture: Receiver<Result<Capture, RenderError>>,
    /// Kept for [`CaptureRequest::waiter`], which watches it.
    _waiter: Arc<()>,
}

/// Disconnects once the frame thread has taken a still capture request, whose caller stopped
/// waiting for it, from the queue: [`CaptureRequest::done`]'s receiver.
pub(crate) type Pending = Receiver<()>;

/// One caller's series of still captures, each tried again after the one before it timed out.
///
/// A capture asked with [`crate::Studio::capture_try`] takes the answer to an earlier try of the
/// same series, view, and compositor when that answer arrives within its wait. Use a new `Tries`
/// for each picture. A series can return a picture drawn before the latest change to the canvas.
/// Dropping the series frees the pictures held by its receivers.
#[derive(Debug, Default)]
pub struct Tries(Mutex<Vec<Kept>>);

/// The receiver of a try that timed out, with the compositor mailbox and view it asked.
#[derive(Debug)]
struct Kept {
    shared: Weak<RenderShared>,
    view: View,
    answer: Answer,
}

impl Tries {
    /// A series no earlier capture belongs to.
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop receivers of compositors that no longer run and take the earliest one for `shared`
    /// and `view`.
    fn take(&self, shared: &Weak<RenderShared>, view: View) -> Option<Answer> {
        let mut kept = self.0.lock().unwrap_or_else(|e| e.into_inner());
        kept.retain(|entry| entry.shared.strong_count() > 0);
        let at = kept.iter().position(|entry| entry.shared.ptr_eq(shared) && entry.view == view)?;
        Some(kept.remove(at).answer)
    }

    /// Keep the receiver of a try of `view` that timed out, ahead of later ones when `first`.
    fn keep(&self, shared: &Weak<RenderShared>, view: View, answer: Answer, first: bool) {
        let mut kept = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let entry = Kept { shared: shared.clone(), view, answer };
        if first {
            kept.insert(0, entry);
        } else {
            kept.push(entry);
        }
    }
}

/// Ask the compositor for a still picture of `view` after its next frame, and wait at most
/// `timeout` for it.
///
/// A request whose wait ran out keeps its place in [`RenderShared::captures`] until the frame
/// thread takes it. Its caller drops the receiver of the picture, so the frame thread copies no
/// picture for a request it takes after that, and a picture that arrives late is freed at once.
/// The caller keeps only the request's [`Pending`] in `given_up`. When the queue is full, the next
/// call waits for the frame thread to take those requests before it asks again, so a caller that
/// tries again after a timeout gets a picture drawn after its new request instead of
/// [`StudioError::CaptureBusy`]. While the queue has room, it asks at once. Requests still in the
/// queue when `timeout` ends stay in `given_up`. When a positive `timeout` has run out before the
/// request is made, the call returns [`StudioError::CaptureTimeout`] without asking.
pub(crate) fn ask(shared: &RenderShared, given_up: &Mutex<Vec<Pending>>, view: View, timeout: Duration) -> Result<Capture, StudioError> {
    // A wait too long to add to the current time has no end.
    ask_by(shared, given_up, view, timeout, Instant::now().checked_add(timeout))
}

/// [`ask`] with its end given as `deadline` (`None` for no end); `timeout` is the wait reported in
/// [`StudioError::CaptureTimeout`].
pub(crate) fn ask_by(
    shared: &RenderShared,
    given_up: &Mutex<Vec<Pending>>,
    view: View,
    timeout: Duration,
    deadline: Option<Instant>,
) -> Result<Capture, StudioError> {
    ask_as(shared, given_up, view, timeout, deadline, None)
}

/// [`ask`] as a try of `tries`. A try that times out leaves the receiver of its picture in
/// `tries`. When an earlier try of the same series, view, and compositor timed out, the next try
/// waits within `timeout` for that answer.
pub(crate) fn ask_again(
    shared: &Arc<RenderShared>,
    given_up: &Mutex<Vec<Pending>>,
    view: View,
    timeout: Duration,
    tries: &Tries,
) -> Result<Capture, StudioError> {
    // A wait too long to add to the current time has no end.
    ask_as(shared, given_up, view, timeout, Instant::now().checked_add(timeout), Some((tries, Arc::downgrade(shared))))
}

fn ask_as(
    shared: &RenderShared,
    given_up: &Mutex<Vec<Pending>>,
    view: View,
    timeout: Duration,
    deadline: Option<Instant>,
    tries: Option<(&Tries, Weak<RenderShared>)>,
) -> Result<Capture, StudioError> {
    let left = || deadline.map_or(Duration::MAX, |d| d.saturating_duration_since(Instant::now()));
    if let Some((tries, shared)) = &tries
        && let Some(answer) = tries.take(shared, view)
    {
        match answer.picture.recv_timeout(left()) {
            Ok(got) => return got.map_err(|e| StudioError::Gpu(e.to_string())),
            Err(RecvTimeoutError::Timeout) => {
                tries.keep(shared, view, answer, true);
                return Err(StudioError::CaptureTimeout(timeout));
            }
            // Dropped unanswered because the frame thread stopped after taking it: ask again.
            Err(RecvTimeoutError::Disconnected) => {}
        }
    }
    let give_back = |mut rest: Vec<Pending>| given_up.lock().unwrap_or_else(|e| e.into_inner()).append(&mut rest);
    // The lock is not held while waiting, so another caller is not kept waiting for this one.
    let mut earlier = std::mem::take(&mut *given_up.lock().unwrap_or_else(|e| e.into_inner()));
    // Requests the frame thread has taken hold no place.
    earlier.retain(|pending| matches!(pending.try_recv(), Err(TryRecvError::Empty)));
    let (reply, picture) = sync_channel(1);
    let (done, pending) = sync_channel(1);
    let waiter = Arc::new(());
    let mut request = CaptureRequest { view, reply, done: Some(done), waiter: Some(Arc::downgrade(&waiter)) };
    let answer = Answer { picture, _waiter: waiter };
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
        if let Err(RecvTimeoutError::Timeout) = first.recv_timeout(left()) {
            give_back(earlier);
            return Err(StudioError::CaptureTimeout(timeout));
        }
        earlier.remove(0);
    }
    give_back(earlier);
    match answer.picture.recv_timeout(left()) {
        Ok(Ok(capture)) => Ok(capture),
        Ok(Err(e)) => Err(StudioError::Gpu(e.to_string())),
        Err(RecvTimeoutError::Timeout) => {
            given_up.lock().unwrap_or_else(|e| e.into_inner()).push(pending);
            // A capture that is not a try drops the receiver: a request still in the queue is not
            // copied, and a late picture is freed at once.
            if let Some((tries, shared)) = &tries {
                tries.keep(shared, view, answer, false);
            }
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
    let wrong_length = || {
        let count = capture.rgba.len();
        StudioError::Image(message!("a {width} x {height} picture cannot hold {count} bytes", width = w, height = h, count = count))
    };
    if w == 0 || h == 0 || expected != Some(capture.rgba.len() as u64) {
        return Err(wrong_length());
    }
    let Some(full) = ImageBuffer::<Rgba<u8>, &[u8]>::from_raw(w, h, capture.rgba.as_slice()) else {
        return Err(wrong_length());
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
    written.map_err(|e| StudioError::Image(e.to_string().into()))?;
    Ok(out)
}

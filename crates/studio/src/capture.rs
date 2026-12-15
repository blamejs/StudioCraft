//! Still pictures of the canvas: asking the compositor for one, and PNG files of them for render
//! previews.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use image::imageops::FilterType;
use image::{ExtendedColorType, ImageBuffer, ImageEncoder, Rgba};
use studiocraft_render::{CaptureRequest, RenderError, RenderShared, View};

use crate::{Capture, StudioError};

/// Where the compositor's answer to one still capture request arrives.
pub(crate) type Answer = Receiver<Result<Capture, RenderError>>;

/// One caller's series of still captures, each tried again after the one before it timed out.
///
/// A capture asked with [`crate::Studio::capture_try`] takes the answer to an earlier try of the
/// same series and view when that answer arrives within its wait, instead of dropping it and
/// asking again. Use a new `Tries` for each picture: a series that started before a change shows
/// the canvas from before it.
#[derive(Debug)]
pub struct Tries(u64);

impl Tries {
    /// A series no earlier capture belongs to.
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

impl Default for Tries {
    fn default() -> Self {
        Self::new()
    }
}

/// The answer to a request whose caller stopped waiting, and what it was asked for.
struct Kept {
    answer: Answer,
    view: View,
    /// The series the request was a try of, if any.
    tries: Option<u64>,
}

/// The answers to still captures whose callers stopped waiting before the answer arrived, and
/// which caller's turn it is to ask the compositor.
#[derive(Default)]
pub(crate) struct GivenUp {
    state: Mutex<Turns>,
    /// Signaled when a caller's turn ends.
    turn_ended: Condvar,
    /// How far tests have moved this clock past [`Instant::now`], in nanoseconds.
    #[cfg(test)]
    ahead: AtomicU64,
}

#[derive(Default)]
struct Turns {
    /// Set while a caller waits for the given-up answers or for its own.
    taken: bool,
    /// Callers waiting for their turn.
    #[cfg(test)]
    waiting: usize,
    answers: Vec<Kept>,
}

impl GivenUp {
    fn lock(&self) -> MutexGuard<'_, Turns> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The time capture deadlines are measured against.
    fn now(&self) -> Instant {
        let now = Instant::now();
        #[cfg(test)]
        let now = now.checked_add(Duration::from_nanos(self.ahead.load(Ordering::Acquire))).unwrap_or(now);
        now
    }

    /// How many given-up answers are kept while no caller has taken them.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().answers.len()
    }

    /// How many callers wait for another caller's turn to end.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.lock().waiting
    }

    /// Once a caller waits for the turn, and while it cannot look at the turn again, move the
    /// deadline clock on by `time_left` and end the turn, so a caller that asked with at most
    /// `time_left` finds the turn free after its time ran out. Returns `false` without ending the
    /// turn when `stop` returns `true` before a caller is seen waiting.
    #[cfg(test)]
    pub(crate) fn end_turn_after(&self, time_left: Duration, stop: impl Fn() -> bool) -> bool {
        let mut turns = loop {
            let turns = self.lock();
            if turns.waiting > 0 {
                break turns;
            }
            drop(turns);
            if stop() {
                return false;
            }
            std::thread::yield_now();
        };
        let step = u64::try_from(time_left.as_nanos()).unwrap_or(u64::MAX);
        self.ahead.fetch_add(step, Ordering::AcqRel);
        turns.taken = false;
        drop(turns);
        self.turn_ended.notify_all();
        true
    }
}

/// Ends the turn of the caller that holds it when dropped, and wakes the callers waiting for it.
struct Turn<'a>(&'a GivenUp);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.lock().taken = false;
        self.0.turn_ended.notify_all();
    }
}

/// Wait until no other caller holds the turn and take it, or return `None` when `deadline`
/// passes first. `None` for `deadline` waits as long as it takes. A caller that had to wait and
/// whose `deadline` passed before it took the turn gets `None` too, even when the turn has ended.
fn take_turn(given_up: &GivenUp, deadline: Option<Instant>) -> Option<(Turn<'_>, Vec<Kept>)> {
    let mut turns = given_up.lock();
    let mut waited = false;
    while turns.taken {
        waited = true;
        let left = deadline.map(|d| d.saturating_duration_since(given_up.now()));
        if left == Some(Duration::ZERO) {
            return None;
        }
        #[cfg(test)]
        {
            turns.waiting += 1;
        }
        turns = match left {
            Some(left) => given_up.turn_ended.wait_timeout(turns, left).map_or_else(|e| e.into_inner().0, |(turns, _)| turns),
            None => given_up.turn_ended.wait(turns).unwrap_or_else(|e| e.into_inner()),
        };
        #[cfg(test)]
        {
            turns.waiting -= 1;
        }
    }
    if waited && deadline.is_some_and(|d| given_up.now() >= d) {
        return None;
    }
    turns.taken = true;
    let answers = std::mem::take(&mut turns.answers);
    Some((Turn(given_up), answers))
}

/// Ask the compositor for a still picture of `view` after its next frame, and wait at most
/// `timeout` for it.
///
/// A request whose wait ran out keeps its place in [`RenderShared::captures`] until the frame
/// thread takes it, so its answer is kept in `given_up`. The next call first waits for those
/// answers, which arrive once the frame thread has read the pictures back, and drops them. Only
/// then does it ask again, so a caller that tries again after a timeout gets a picture drawn
/// after its new request instead of [`StudioError::CaptureBusy`]. Answers that have not arrived
/// when `timeout` ends stay in `given_up`.
///
/// Callers take turns: while one waits for the given-up answers or for its own, another waits
/// within its own `timeout` for that turn to end before it asks.
pub(crate) fn ask(shared: &RenderShared, given_up: &GivenUp, view: View, timeout: Duration) -> Result<Capture, StudioError> {
    ask_as(shared, given_up, view, timeout, None)
}

/// [`ask`] as a try of `tries`: the answer to an earlier try of the same series and view that
/// arrives within `timeout` is the result, and no new request is made.
pub(crate) fn ask_again(shared: &RenderShared, given_up: &GivenUp, view: View, timeout: Duration, tries: &Tries) -> Result<Capture, StudioError> {
    ask_as(shared, given_up, view, timeout, Some(tries.0))
}

fn ask_as(shared: &RenderShared, given_up: &GivenUp, view: View, timeout: Duration, tries: Option<u64>) -> Result<Capture, StudioError> {
    // A wait too long to add to the current time has no end.
    let deadline = given_up.now().checked_add(timeout);
    let left = || deadline.map_or(Duration::MAX, |d| d.saturating_duration_since(given_up.now()));
    let Some((_turn, mut earlier)) = take_turn(given_up, deadline) else {
        return Err(StudioError::CaptureTimeout(timeout));
    };
    // The lock is not held while waiting; the turn keeps other callers from asking meanwhile.
    while let Some(kept) = earlier.first() {
        let own = tries.is_some() && kept.tries == tries && kept.view == view;
        let got = match kept.answer.recv_timeout(left()) {
            Err(RecvTimeoutError::Timeout) => {
                given_up.lock().answers.append(&mut earlier);
                return Err(StudioError::CaptureTimeout(timeout));
            }
            Ok(Ok(capture)) if own => Ok(capture),
            Ok(Err(e)) if own => Err(StudioError::Gpu(e.to_string())),
            // Another caller's answer, or dropped unanswered because the frame thread stopped
            // after taking it.
            _ => {
                earlier.remove(0);
                continue;
            }
        };
        earlier.remove(0);
        // Later requests keep their places until the next caller waits for them.
        given_up.lock().answers.append(&mut earlier);
        return got;
    }
    let (reply, answer) = sync_channel(1);
    if shared.captures.push(CaptureRequest { view, reply }).is_err() {
        return Err(StudioError::CaptureBusy);
    }
    match answer.recv_timeout(left()) {
        Ok(Ok(capture)) => Ok(capture),
        Ok(Err(e)) => Err(StudioError::Gpu(e.to_string())),
        Err(RecvTimeoutError::Timeout) => {
            given_up.lock().answers.push(Kept { answer, view, tries });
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

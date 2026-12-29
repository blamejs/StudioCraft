//! A channel whose messages carry the time they were sent, for a reader that gives up at a
//! deadline.
//!
//! A message is timed and then queued, and its thread can be held up between the two. A reader
//! that finds the queue empty at its deadline could then give up on a message timed before it.
//! [`TimedSender::send`] therefore counts itself while it runs, and [`TimedReceiver::poll`] says
//! whether a message was being sent. A reader that gives up only when none was sees every message
//! timed before the deadline, and every message it gives up on is timed at or after it. Its wait
//! past the deadline is as long as a send takes, which is one read of the clock and one push onto a
//! queue with room.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::time::{Duration, Instant};

use super::Clock;

/// A channel whose messages are timed by `clock`. It holds `capacity` messages, which is the most
/// its senders send: with more, a send would wait for the reader.
pub(super) fn channel<T>(clock: &Arc<dyn Clock>, capacity: usize) -> (TimedSender<T>, TimedReceiver<T>) {
    let (tx, rx) = mpsc::sync_channel(capacity);
    let sending = Arc::new(AtomicU32::new(0));
    (TimedSender { tx, clock: Arc::clone(clock), sending: Arc::clone(&sending) }, TimedReceiver { rx, clock: Arc::clone(clock), sending })
}

/// Sends messages with the time they are sent.
pub(super) struct TimedSender<T> {
    tx: SyncSender<(T, Instant)>,
    clock: Arc<dyn Clock>,
    /// How many sends have started and not queued their message yet.
    sending: Arc<AtomicU32>,
}

impl<T> Clone for TimedSender<T> {
    fn clone(&self) -> Self {
        TimedSender { tx: self.tx.clone(), clock: Arc::clone(&self.clock), sending: Arc::clone(&self.sending) }
    }
}

impl<T> TimedSender<T> {
    /// Times `message` and queues it. It is dropped when the reader has stopped waiting.
    pub(super) fn send(&self, message: T) {
        // Counted before the clock is read; see `TimedReceiver::poll`.
        self.sending.fetch_add(1, Ordering::SeqCst);
        let _ = self.tx.send((message, self.clock.now()));
        self.sending.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Reads the messages of the [`TimedSender`]s.
pub(super) struct TimedReceiver<T> {
    rx: Receiver<(T, Instant)>,
    clock: Arc<dyn Clock>,
    sending: Arc<AtomicU32>,
}

/// What [`TimedReceiver::poll`] found.
pub(super) enum Polled<T> {
    /// A message and the time it was sent.
    Message(T, Instant),
    /// No message was queued. `now` is the time read before the queue. With `sending`, a message
    /// timed before `now` may still come; without it, every later message is timed at `now` or
    /// after.
    Nothing { now: Instant, sending: bool },
    /// Every sender is gone and the queue is empty.
    Ended,
}

impl<T> TimedReceiver<T> {
    /// The next message, without waiting.
    pub(super) fn poll(&self) -> Polled<T> {
        // In this order: a send that is not counted here has either queued its message, which the
        // read below finds, or has not started, and then it reads the clock after `now`.
        let now = self.clock.now();
        let sending = self.sending.load(Ordering::SeqCst) > 0;
        match self.rx.try_recv() {
            Ok((message, at)) => Polled::Message(message, at),
            Err(TryRecvError::Empty) => Polled::Nothing { now, sending },
            Err(TryRecvError::Disconnected) => Polled::Ended,
        }
    }

    /// Waits up to `timeout` for a message, which comes with the time it was sent.
    pub(super) fn wait(&self, timeout: Duration) -> Result<(T, Instant), RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }
}

#[cfg(test)]
pub(super) mod tests;

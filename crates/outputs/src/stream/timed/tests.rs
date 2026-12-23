use std::sync::Mutex;
use std::sync::mpsc::Sender;
use std::thread::ThreadId;

use super::super::lock;
use super::*;

/// How long a test waits for something that should happen at once before it fails. Only a broken
/// build waits this long.
const GUARD: Duration = Duration::from_secs(60);

/// What a [`SendClock`] or the test's own thread tells the test.
#[derive(Debug, PartialEq)]
pub(crate) enum Note {
    /// The message was timed, and its sender is held before it queues it.
    Timed,
    /// The reader read the clock at or after the limit.
    PastLimit,
    /// The reader stopped waiting.
    Ended,
}

/// The test's side of a [`SendClock`].
pub(crate) struct Notes {
    pub(crate) tx: Sender<Note>,
    rx: Receiver<Note>,
    go: Sender<()>,
}

/// A clock the test moves on that can hold a sender between timing its message and queuing it.
pub(crate) struct SendClock {
    base: Instant,
    ahead: Mutex<Duration>,
    limit: Duration,
    held: Mutex<Option<ThreadId>>,
    notes: Mutex<Sender<Note>>,
    go: Mutex<Receiver<()>>,
}

impl SendClock {
    /// A clock whose reader gives up `limit` after now.
    pub(crate) fn new(limit: Duration) -> (Arc<SendClock>, Notes) {
        let (tx, rx) = mpsc::channel();
        let (go, wait) = mpsc::channel();
        let clock = SendClock {
            base: Instant::now(),
            ahead: Mutex::new(Duration::ZERO),
            limit,
            held: Mutex::new(None),
            notes: Mutex::new(tx.clone()),
            go: Mutex::new(wait),
        };
        (Arc::new(clock), Notes { tx, rx, go })
    }

    /// Holds the calling thread at its next read of the clock, which times the message it sends.
    pub(crate) fn hold_this_thread(&self) {
        *lock(&self.held) = Some(std::thread::current().id());
    }
}

impl Clock for SendClock {
    fn now(&self) -> Instant {
        let ahead = *lock(&self.ahead);
        let thread = std::thread::current();
        if lock(&self.held).take_if(|id| *id == thread.id()).is_some() {
            let _ = lock(&self.notes).send(Note::Timed);
            let _ = lock(&self.go).recv();
        } else if ahead >= self.limit && !matches!(thread.name(), Some("stream lookup" | "stream check step")) {
            let _ = lock(&self.notes).send(Note::PastLimit);
        }
        self.base + ahead
    }
}

impl Notes {
    fn next(&self) -> Note {
        self.rx.recv_timeout(GUARD).unwrap_or_else(|e| panic!("nothing more happened: {e}"))
    }

    /// Moves the clock to its limit while the message is timed and not queued, checks that the
    /// reader looks at the clock past the limit and goes on waiting, and lets the message go.
    pub(crate) fn pass_the_limit_while_sending(&self, clock: &SendClock) {
        assert_eq!(self.next(), Note::Timed);
        *lock(&clock.ahead) = clock.limit;
        assert_eq!(self.next(), Note::PastLimit);
        assert_eq!(self.next(), Note::PastLimit, "the reader gave up on a message timed before its deadline");
        self.go.send(()).unwrap();
        while self.next() != Note::Ended {}
    }
}

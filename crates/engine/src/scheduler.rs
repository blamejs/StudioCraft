//! The frame scheduler: a thread that wakes once per frame on the master clock and runs the
//! compositor's frame. Frames the compositor could not make in time are skipped and counted, so
//! a slow frame never delays the ones after it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Instant;

use studiocraft_media::FrameRate;
use studiocraft_media::clock::{MasterClock, PaceTick, Pacer};
use studiocraft_media::stats::RenderStats;

/// A running frame thread; dropping it wakes the thread from its wait for the next tick (within
/// 20 ms of it, the thread sleeps out the rest), or stops it after its current frame, and waits
/// for it to end, so no frame is still drawing while the process exits.
pub struct Scheduler {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Scheduler {
    /// Call `frame` at `rate` on `clock` on a new thread named `name`.
    pub fn spawn<F>(name: &str, clock: MasterClock, rate: FrameRate, stats: Arc<RenderStats>, frame: F) -> std::io::Result<Scheduler>
    where
        F: FnMut(PaceTick) + Send + 'static,
    {
        let mut pacer: Option<Pacer> = None;
        Self::start(name, stats, move |stop| pacer.get_or_insert_with(|| Pacer::new(clock, rate)).wait_unless(stop), frame)
    }

    /// Run `frame` once per tick that `wait` returns on a new thread named `name`. `wait` gets the
    /// stop flag and returns `None` once it is set; a drop sets it and then unparks the thread.
    fn start<W, F>(name: &str, stats: Arc<RenderStats>, mut wait: W, mut frame: F) -> std::io::Result<Scheduler>
    where
        W: FnMut(&AtomicBool) -> Option<PaceTick> + Send + 'static,
        F: FnMut(PaceTick) + Send + 'static,
    {
        let stop = Arc::new(AtomicBool::new(false));
        let s = Arc::clone(&stop);
        let thread = std::thread::Builder::new().name(name.into()).spawn(move || run_frames(&s, || wait(&s), &stats, &mut frame))?;
        Ok(Scheduler { stop, thread: Some(thread) })
    }
}

/// Run `frame` once per tick that `wait` returns, until `stop` is set or `wait` returns `None`. A
/// stop set while `wait` sleeps ends the loop without running the frame for the tick it returns.
fn run_frames(stop: &AtomicBool, mut wait: impl FnMut() -> Option<PaceTick>, stats: &RenderStats, frame: &mut impl FnMut(PaceTick)) {
    while !stop.load(Ordering::Relaxed) {
        let Some(t) = wait() else { break };
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let start = Instant::now();
        frame(t);
        stats.record(start.elapsed(), t.skipped);
    }
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            // The pacer parks the thread until 20 ms before the next tick; this ends that wait.
            t.thread().unpark();
            // A frame that panicked has already ended the thread.
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_at_the_rate_and_counts_frames() {
        let clock = MasterClock::new();
        let rate = FrameRate::new(100, 1);
        let stats = Arc::new(RenderStats::default());
        let (tx, rx) = std::sync::mpsc::channel();
        let mut slow = false;
        let s = Scheduler::spawn("test frames", clock, rate, Arc::clone(&stats), move |t| {
            // Every other frame, the first included, is slow: it returns only once the clock is
            // past the tick three after it, so the thread wakes too late for at least the two
            // ticks in between.
            slow = !slow;
            let _ = tx.send((t, Instant::now() >= clock.instant_of(t.pts), slow));
            if slow {
                while clock.now() <= rate.tick_of(t.index + 3) {
                    std::thread::yield_now();
                }
            }
        })
        .unwrap();
        let mut ran: Vec<(PaceTick, bool, bool)> = (0..5).map(|_| rx.recv().unwrap()).collect();
        drop(s);
        // The thread has ended and dropped the sender, so this adds the rest of the frames it ran.
        ran.extend(rx.try_iter());
        assert_eq!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected));
        let mut prev: Option<(PaceTick, bool)> = None;
        for &(t, on_time, slow) in &ran {
            assert!(on_time, "{t:?} ran before it was due");
            assert_eq!(t.pts, rate.tick_of(t.index), "{t:?}");
            if let Some((p, p_slow)) = prev {
                // Each frame is the next tick, after the ticks the thread woke too late for.
                assert_eq!(t.index, p.index + 1 + i64::try_from(t.skipped).unwrap_or(i64::MAX), "{p:?} then {t:?}");
                if p_slow {
                    assert!(t.skipped >= 2, "{p:?} was slow, then {t:?}");
                }
            }
            prev = Some((t, slow));
        }
        assert_eq!(stats.frames.load(Ordering::Relaxed), u64::try_from(ran.len()).unwrap_or(u64::MAX));
        assert_eq!(stats.lagged.load(Ordering::Relaxed), ran.iter().map(|(t, _, _)| t.skipped).sum::<u64>());
    }

    #[test]
    fn dropping_waits_for_the_frame_thread_to_end() {
        let alive = Arc::new(());
        let held = Arc::clone(&alive);
        let (tx, rx) = std::sync::mpsc::channel();
        let s = Scheduler::spawn("test stop", MasterClock::new(), FrameRate::new(1000, 1), Arc::new(RenderStats::default()), move |_| {
            let _ = (&held, tx.send(()));
        })
        .unwrap();
        // A frame has run, so the thread is in its loop.
        rx.recv().unwrap();
        drop(s);
        // The thread has ended and dropped the frame closure with it.
        assert_eq!(Arc::strong_count(&alive), 1);
        while rx.try_recv().is_ok() {}
        assert_eq!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected));
    }

    #[test]
    fn dropping_wakes_the_frame_thread_from_its_wait() {
        // One frame a day: the first tick is due about a day from now, so the drop below returns
        // only because it wakes the thread from the pacer's wait.
        let mut pacer = Pacer::new(MasterClock::new(), FrameRate::new(1, 86_400));
        let stats = Arc::new(RenderStats::default());
        let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let wait = move |stop: &AtomicBool| {
            let _ = waiting_tx.send(());
            pacer.wait_unless(stop)
        };
        let s = Scheduler::start("test wake", Arc::clone(&stats), wait, move |t| {
            let _ = frame_tx.send(t);
        })
        .unwrap();
        // The thread has started its wait for the first tick.
        waiting_rx.recv().unwrap();
        drop(s);
        // The thread has ended and dropped the frame closure without running a frame.
        assert_eq!(frame_rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected));
        assert_eq!(stats.frames.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_stop_during_the_wait_runs_no_more_frames() {
        let rate = FrameRate::new(30, 1);
        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(RenderStats::default());
        let (waiting_tx, waiting_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (frame_tx, frame_rx) = std::sync::mpsc::channel();
        let (s, st) = (Arc::clone(&stop), Arc::clone(&stats));
        let thread = std::thread::spawn(move || {
            let mut index = 0;
            let wait = || {
                index += 1;
                // From the second tick on, the wait tells the test it has started and returns
                // only once the test has stopped the scheduler.
                if index > 1 {
                    let _ = waiting_tx.send(());
                    let _ = go_rx.recv();
                }
                Some(PaceTick { index, pts: rate.tick_of(index), skipped: 0 })
            };
            run_frames(&s, wait, &st, &mut |t| {
                let _ = frame_tx.send(t);
            });
        });
        assert_eq!(frame_rx.recv().unwrap().index, 1);
        // The thread is waiting for the second tick.
        waiting_rx.recv().unwrap();
        stop.store(true, Ordering::Relaxed);
        go_tx.send(()).unwrap();
        thread.join().unwrap();
        // The thread has ended and dropped the frame closure without running the second tick.
        assert_eq!(frame_rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected));
        assert_eq!(stats.frames.load(Ordering::Relaxed), 1);
    }
}

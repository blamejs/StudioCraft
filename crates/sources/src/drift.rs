//! What an audio source says about the runs its feed drops and inserts to keep a device past the
//! ratio's limit in step with the mix: lines in the log, and a notice beside the source.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::FeedStats;

/// The notice of a device whose clock runs too fast for the feed's ratio to follow.
pub(crate) const RUNS_FAST: &str = "the device runs more than 0.1% fast; short quiet moments of its audio are dropped";
/// The notice of a device whose clock runs too slow for the feed's ratio to follow.
pub(crate) const RUNS_SLOW: &str = "the device runs more than 0.1% slow; short quiet moments of its audio are lengthened";
/// Seconds of checks between two log lines about the runs dropped and inserted.
const LOG_EVERY_SECONDS: u32 = 60;
/// Seconds of checks from the first run to a later one before the notice is shown. A device that
/// loses or gains a few blocks of audio once has its runs made within a few seconds.
pub(crate) const NOTICE_AFTER_SECONDS: u32 = 30;
/// Seconds of checks without a run dropped or inserted after which the notice goes away. A device
/// just past the ratio's limit needs a run only now and then: one 0.11% off needs one of 96 frames
/// every 20 seconds, and one 0.101% off every 200 seconds.
const NOTICE_SECONDS: u32 = 300;

/// Runs dropped or inserted at checks no more than [`NOTICE_SECONDS`] apart.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Runs {
    /// The notice for the runs the last check found.
    notice: &'static str,
    /// Checks from the first of these runs to the last.
    span: u32,
    /// Checks since the last of them.
    quiet: u32,
}

/// Watches the counters of one feed, and is made anew with each feed, so its counts start at zero.
pub(crate) struct DriftWatch {
    /// What the log calls the source of the feed's audio.
    name: String,
    /// The checks its owner makes in a second.
    per_second: u32,
    /// The counters of the feed.
    pub(crate) stats: Arc<FeedStats>,
    /// The runs dropped and inserted when the last log line was written, and the checks since.
    logged: ((u64, u64), u32),
    /// The runs dropped and inserted at the last check.
    seen: (u64, u64),
    /// The runs seen lately.
    runs: Option<Runs>,
}

impl DriftWatch {
    /// A watch on `stats` that is checked `per_second` times a second. The log calls the source of
    /// the audio `name`.
    pub(crate) fn new(name: String, per_second: u32, stats: Arc<FeedStats>) -> Self {
        DriftWatch { name, per_second, stats, logged: ((0, 0), 0), seen: (0, 0), runs: None }
    }

    /// The runs the feed dropped and inserted.
    pub(crate) fn counts(&self) -> (u64, u64) {
        (self.stats.drift_drops.load(Ordering::Relaxed), self.stats.drift_inserts.load(Ordering::Relaxed))
    }

    /// One check of the feed's counters.
    pub(crate) fn check(&mut self) {
        self.log();
        self.watch();
    }

    /// Log the runs dropped and inserted: when the first one is made, and after that at most once
    /// every [`LOG_EVERY_SECONDS`] while the counts change.
    fn log(&mut self) {
        let ((last, checks), now) = (self.logged, self.counts());
        let checks = checks.saturating_add(1);
        if now != last && (last == (0, 0) || checks >= self.checks_in(LOG_EVERY_SECONDS)) {
            log::warn!("{}: {} runs of audio dropped and {} inserted at quiet points to keep it in step with the mix", self.name, now.0, now.1);
            self.logged = (now, 0);
        } else {
            self.logged = (last, checks);
        }
    }

    /// Note runs dropped or inserted since the last check: the device runs fast when more were
    /// dropped than inserted, and slow otherwise. Runs [`NOTICE_SECONDS`] after the last ones
    /// start a new stretch.
    fn watch(&mut self) {
        let (now, gone_after) = (self.counts(), self.checks_in(NOTICE_SECONDS));
        if now != self.seen {
            let (drops, inserts) = (now.0.saturating_sub(self.seen.0), now.1.saturating_sub(self.seen.1));
            let notice = if drops >= inserts { RUNS_FAST } else { RUNS_SLOW };
            let span = self.runs.map_or(0, |r| r.span.saturating_add(r.quiet).saturating_add(1));
            self.runs = Some(Runs { notice, span, quiet: 0 });
            self.seen = now;
        } else if let Some(runs) = self.runs.as_mut() {
            runs.quiet += 1;
            if runs.quiet >= gone_after {
                self.runs = None;
            }
        }
    }

    /// The notice for runs that have gone on for [`NOTICE_AFTER_SECONDS`] or more.
    pub(crate) fn notice(&self) -> Option<&'static str> {
        self.runs.filter(|r| r.span >= self.checks_in(NOTICE_AFTER_SECONDS)).map(|r| r.notice)
    }

    /// The checks made in `seconds`.
    fn checks_in(&self, seconds: u32) -> u32 {
        seconds.saturating_mul(self.per_second)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A watch on a feed's counters that is checked `per_second` times a second.
    fn watch(per_second: u32) -> DriftWatch {
        DriftWatch::new("a device".into(), per_second, Arc::default())
    }

    #[test]
    fn a_feed_that_drops_or_inserts_runs_logs_the_counts() {
        for per_second in [1, 4] {
            let mut w = watch(per_second);
            w.log();
            assert_eq!(w.logged, ((0, 0), 1), "nothing to log yet");
            w.stats.drift_drops.fetch_add(3, Ordering::Relaxed);
            w.log();
            assert_eq!(w.logged, ((3, 0), 0), "the first run is logged at once");
            // Later runs wait for a minute of checks.
            w.stats.drift_drops.fetch_add(1, Ordering::Relaxed);
            let minute = LOG_EVERY_SECONDS * per_second;
            for _ in 1..minute {
                w.log();
            }
            assert_eq!(w.logged, ((3, 0), minute - 1), "{per_second} checks a second");
            w.log();
            assert_eq!(w.logged, ((4, 0), 0), "{per_second} checks a second");
        }
    }

    #[test]
    fn the_notice_names_the_latest_runs_and_goes_away_once_they_stop() {
        for per_second in [1, 4] {
            let mut w = watch(per_second);
            let seconds = |w: &mut DriftWatch, n: u32| (0..n * per_second).for_each(|_| w.watch());
            w.watch();
            assert_eq!(w.notice(), None, "no runs yet");
            // Runs made over a few seconds only, as for a device that lost some audio once.
            for _ in 0..5 {
                w.stats.drift_inserts.fetch_add(2, Ordering::Relaxed);
                seconds(&mut w, 1);
            }
            assert_eq!(w.notice(), None, "runs over 4 seconds");
            seconds(&mut w, NOTICE_SECONDS);
            assert_eq!(w.runs, None, "the stretch of runs is over");
            // Runs that go on: one every 10 seconds.
            w.stats.drift_drops.fetch_add(3, Ordering::Relaxed);
            w.watch();
            for n in 1..=3 {
                assert_eq!(w.notice(), None, "runs over {} seconds", (n - 1) * 10);
                for _ in 1..10 * per_second {
                    w.watch();
                }
                w.stats.drift_drops.fetch_add(1, Ordering::Relaxed);
                w.watch();
            }
            assert_eq!(w.notice(), Some(RUNS_FAST), "runs over 30 seconds");
            // Runs inserted since the last check, though fewer than were dropped in all, mean slow.
            w.stats.drift_inserts.fetch_add(2, Ordering::Relaxed);
            w.watch();
            assert_eq!(w.notice(), Some(RUNS_SLOW));
            // A device back within the limit makes no more runs, and the notice goes away.
            for _ in 1..NOTICE_SECONDS * per_second {
                w.watch();
            }
            assert_eq!(w.notice(), Some(RUNS_SLOW), "until the checks without a run add up");
            w.watch();
            assert_eq!(w.notice(), None);
        }
    }
}

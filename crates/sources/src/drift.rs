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
/// Seconds for which the device keeps up a pace past the ratio's limit before a run counts for the
/// notice. A device that loses or gains some audio at once also has runs, but its pace comes back
/// within seconds when its clock is accurate, and within about 45 seconds when its clock is 0.095%
/// off. The feed takes the time after that off again, so another loss later does not add up to it.
pub(crate) const NOTICE_AFTER_SECONDS: u32 = 60;
/// The same for a run that keeps a notice already shown. Late callbacks take some of the time off,
/// and a device just past the limit has few runs.
const NOTICE_KEPT_SECONDS: u32 = 30;
/// Seconds of checks without such a run after which the notice goes away. A device just past the
/// ratio's limit needs a run only now and then: one 0.11% off needs one of 96 frames every 20
/// seconds, and one 0.101% off every 200 seconds.
const NOTICE_SECONDS: u32 = 300;

/// The last runs made for a device that had kept up its pace for [`NOTICE_AFTER_SECONDS`].
#[derive(Clone, Copy, Debug, PartialEq)]
struct Runs {
    /// The notice for these runs.
    notice: &'static str,
    /// Checks since they were found.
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
    /// The runs the notice is about, while it is shown.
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

    /// Note runs dropped since the last check for a device that has kept up a fast pace for
    /// [`NOTICE_AFTER_SECONDS`], and runs inserted for one that has kept up a slow one. Other runs
    /// neither show the notice nor keep it longer, and a pace kept up the other way ends it.
    fn watch(&mut self) {
        let (now, gone_after) = (self.counts(), self.checks_in(NOTICE_SECONDS));
        let held = self.stats.drift_held_ms.load(Ordering::Relaxed);
        let (notice, more) = if held < 0 { (RUNS_FAST, now.0 > self.seen.0) } else { (RUNS_SLOW, now.1 > self.seen.1) };
        self.runs = self.runs.filter(|r| held == 0 || r.notice == notice);
        let after = if self.runs.is_some() { NOTICE_KEPT_SECONDS } else { NOTICE_AFTER_SECONDS };
        if more && held.unsigned_abs() >= u64::from(after) * 1000 {
            self.runs = Some(Runs { notice, quiet: 0 });
        } else if let Some(runs) = self.runs.as_mut() {
            runs.quiet += 1;
            if runs.quiet >= gone_after {
                self.runs = None;
            }
        }
        self.seen = now;
    }

    /// The notice for the runs of a device that keeps up a pace past the ratio's limit.
    pub(crate) fn notice(&self) -> Option<&'static str> {
        self.runs.map(|r| r.notice)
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
            let held = |w: &DriftWatch, ms: i64| w.stats.drift_held_ms.store(ms, Ordering::Relaxed);
            let after = i64::from(NOTICE_AFTER_SECONDS) * 1000;
            w.watch();
            assert_eq!(w.notice(), None, "no runs yet");
            w.stats.drift_drops.fetch_add(3, Ordering::Relaxed);
            held(&w, 1 - after);
            w.watch();
            assert_eq!(w.notice(), None, "the pace has been kept up for less than a minute");
            held(&w, -after);
            w.watch();
            assert_eq!(w.notice(), None, "no run since the pace has been kept up for a minute");
            w.stats.drift_inserts.fetch_add(1, Ordering::Relaxed);
            w.watch();
            assert_eq!(w.notice(), None, "a run inserted for a fast device makes up for a loss");
            w.stats.drift_drops.fetch_add(1, Ordering::Relaxed);
            w.watch();
            assert_eq!(w.notice(), Some(RUNS_FAST), "a run after a minute");
            // The device runs slow from now on.
            held(&w, 1);
            w.watch();
            assert_eq!(w.notice(), None, "no longer fast");
            held(&w, after);
            w.stats.drift_inserts.fetch_add(2, Ordering::Relaxed);
            w.watch();
            assert_eq!(w.notice(), Some(RUNS_SLOW), "the direction of the latest runs");
            // Late callbacks took half the time off, and a run still keeps the notice.
            let quiet = |w: &mut DriftWatch, insert: u64| {
                for _ in 1..NOTICE_SECONDS * per_second {
                    w.stats.drift_inserts.fetch_add(insert, Ordering::Relaxed);
                    w.watch();
                }
            };
            quiet(&mut w, 0);
            let kept = i64::from(NOTICE_KEPT_SECONDS) * 1000;
            held(&w, kept);
            w.stats.drift_inserts.fetch_add(1, Ordering::Relaxed);
            w.watch();
            // The runs of a device back within the limit, for a loss of audio, do not keep it.
            held(&w, kept - 1);
            quiet(&mut w, 1);
            assert_eq!(w.notice(), Some(RUNS_SLOW), "until the checks without such a run add up");
            w.watch();
            assert_eq!(w.notice(), None);
        }
    }
}

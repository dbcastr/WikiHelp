//! Progress reports and cancellation for a database build.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::error::{BuildError, Result};

/// The stages of a build, in the order they run (which is also their `Ord` order).
///
/// Recipes have no stage of their own: they are read from the same HTML as the page text, in
/// [`Phase::Pages`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Phase {
    /// Reading the ZIM's directory (every entry: pages, redirects, images). Counts entries.
    Reading,
    /// Parsing the HTML pages and writing their sections and recipes. Counts the ZIM clusters
    /// that hold the pages (449 in the 2026-10 file; each is about the same amount of HTML,
    /// so they track time better than a page count would).
    Pages,
    /// Resolving redirects and old names into aliases. Counts redirects.
    Aliases,
    /// Writing the vocabulary. Counts terms.
    Vocabulary,
    /// Building the full-text index, committing and moving the database into place. Counts steps.
    Finishing,
}

impl Phase {
    /// Every phase, in build order.
    pub const ALL: [Phase; 5] = [
        Phase::Reading,
        Phase::Pages,
        Phase::Aliases,
        Phase::Vocabulary,
        Phase::Finishing,
    ];

    /// A short description for a progress bar, e.g. "Reading pages and recipes".
    pub fn label(self) -> &'static str {
        match self {
            Phase::Reading => "Opening the wiki file",
            Phase::Pages => "Reading pages and recipes",
            Phase::Aliases => "Linking redirects and old names",
            Phase::Vocabulary => "Writing the vocabulary",
            Phase::Finishing => "Building the search index",
        }
    }

    /// Share of a full build's time spent in this phase, in percent (they add up to 100).
    /// Measured on the 2026-10 Terraria wiki ZIM with a release build (6 s in all on a
    /// 12-thread desktop): reading 0.3 %, pages 90 %, aliases 0.6 %, vocabulary 0.1 %,
    /// finishing 9 % (mostly the full-text index). Every phase gets at least 1.
    pub fn weight(self) -> u32 {
        match self {
            Phase::Reading => 1,
            Phase::Pages => 89,
            Phase::Aliases => 1,
            Phase::Vocabulary => 1,
            Phase::Finishing => 8,
        }
    }
}

/// A progress report: the current phase and how far it is.
///
/// Reports arrive in phase order and, within a phase, with growing `done`; the first report of
/// each phase has `done == 0`. For one progress bar over the whole build, use
/// [`Progress::fraction`] (or [`Progress::percent`]): each phase covers a slice of the bar sized
/// by its [`Phase::weight`], and `done / total` moves through that slice. The value never goes
/// down during a build, and the last report of a successful build is exactly 1.0 (100 %).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub phase: Phase,
    /// Units finished in this phase (entries, pages, redirects, terms or steps).
    pub done: u64,
    /// Units in this phase; `done <= total`. Can be 0 for an empty phase.
    pub total: u64,
}

impl Progress {
    /// How far the whole build is, from 0.0 to 1.0.
    pub fn fraction(&self) -> f64 {
        let all: u32 = Phase::ALL.iter().map(|p| p.weight()).sum();
        let before: u32 = Phase::ALL
            .iter()
            .take_while(|p| **p != self.phase)
            .map(|p| p.weight())
            .sum();
        let within = if self.total == 0 {
            0.0
        } else {
            self.done.min(self.total) as f64 / self.total as f64
        };
        let f = (f64::from(before) + f64::from(self.phase.weight()) * within) / f64::from(all);
        f.clamp(0.0, 1.0)
    }

    /// [`Progress::fraction`] as a whole percentage, 0 to 100 (rounded down, so 100 means done).
    pub fn percent(&self) -> u8 {
        (self.fraction() * 100.0).floor() as u8
    }
}

/// Smallest time between two reports within one phase (so at most four a second).
const REPORT_INTERVAL: Duration = Duration::from_millis(250);

/// Sends throttled [`Progress`] reports and checks the cancel flag.
pub(crate) struct Reporter<'a> {
    sink: &'a (dyn Fn(Progress) + Sync),
    cancel: &'a AtomicBool,
    phase: Phase,
    total: u64,
    last: Option<Instant>,
}

impl<'a> Reporter<'a> {
    pub fn new(sink: &'a (dyn Fn(Progress) + Sync), cancel: &'a AtomicBool) -> Self {
        Self {
            sink,
            cancel,
            phase: Phase::Reading,
            total: 0,
            last: None,
        }
    }

    /// The cancel flag, for work that checks it itself (parallel parsing, long SQL statements).
    pub fn cancel_flag(&self) -> &'a AtomicBool {
        self.cancel
    }

    /// `Err(Cancelled)` once the cancel flag is set.
    pub fn check(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            Err(BuildError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// Starts a phase of `total` units and reports it at 0.
    pub fn start(&mut self, phase: Phase, total: usize) -> Result<()> {
        self.check()?;
        self.phase = phase;
        self.total = total as u64;
        self.send(0);
        Ok(())
    }

    /// Reports `done` units of the current phase, unless the last report was too recent.
    /// Checks the cancel flag on every call.
    pub fn update(&mut self, done: usize) -> Result<()> {
        self.check()?;
        if self.last.is_none_or(|t| t.elapsed() >= REPORT_INTERVAL) {
            self.send(done as u64);
        }
        Ok(())
    }

    /// Reports the current phase as complete, whatever the time since the last report.
    pub fn complete(&mut self) {
        self.send(self.total);
    }

    fn send(&mut self, done: u64) {
        self.last = Some(Instant::now());
        (self.sink)(Progress {
            phase: self.phase,
            done: done.min(self.total),
            total: self.total,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(phase: Phase, done: u64, total: u64) -> Progress {
        Progress { phase, done, total }
    }

    #[test]
    fn weights_add_up_to_100() {
        assert_eq!(Phase::ALL.iter().map(|p| p.weight()).sum::<u32>(), 100);
    }

    #[test]
    fn fraction_runs_from_0_to_1_across_phases() {
        assert_eq!(at(Phase::Reading, 0, 45_888).fraction(), 0.0);
        let mut last = 0.0;
        for phase in Phase::ALL {
            for done in [0, 1, 50, 99, 100] {
                let f = at(phase, done, 100).fraction();
                assert!(f >= last, "{phase:?} {done}: {f} < {last}");
                last = f;
            }
        }
        assert_eq!(at(Phase::Finishing, 3, 3).fraction(), 1.0);
        assert_eq!(at(Phase::Finishing, 3, 3).percent(), 100);
        assert_eq!(at(Phase::Finishing, 2, 3).percent(), 97);
        // Pages halfway: Reading (1) + half of Pages (44.5).
        assert_eq!(at(Phase::Pages, 5, 10).percent(), 45);
        // An empty phase sits at its start; `done` past `total` is capped.
        assert_eq!(at(Phase::Aliases, 0, 0).percent(), 90);
        assert_eq!(at(Phase::Aliases, 9, 3).percent(), 91);
    }

    #[test]
    fn reporter_throttles_and_stops_on_cancel() {
        use std::sync::Mutex;
        let seen = Mutex::new(Vec::new());
        let sink = |p: Progress| seen.lock().unwrap().push(p);
        let cancel = AtomicBool::new(false);
        let mut r = Reporter::new(&sink, &cancel);
        r.start(Phase::Pages, 1000).unwrap();
        for i in 1..=1000 {
            r.update(i).unwrap();
        }
        r.complete();
        r.start(Phase::Aliases, 10).unwrap();
        // Phase start, the (throttled) first update and the completion: far fewer than 1000.
        let n = seen.lock().unwrap().len();
        assert!((3..10).contains(&n), "{n} reports");
        assert_eq!(seen.lock().unwrap()[n - 2], at(Phase::Pages, 1000, 1000));
        assert_eq!(seen.lock().unwrap()[n - 1], at(Phase::Aliases, 0, 10));

        cancel.store(true, Ordering::Relaxed);
        assert!(matches!(r.update(1), Err(BuildError::Cancelled)));
        assert!(matches!(
            r.start(Phase::Vocabulary, 1),
            Err(BuildError::Cancelled)
        ));
    }
}

//! The first index sync's progress, for the Index view's bar (web::wizard::index): the steps a sync has before its indices
//! are listed, each counted in units it ticks off (a venue's tickers, a CoinGecko request, a category), and an estimate of
//! what is left from the units' measured pace (a prior until a step has measured some). In this process's memory: a
//! restart restarts the run that feeds it, and the bar with it.
use std::sync::Mutex;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase { Tickers, Assets, Indices }

/// Seconds per unit before a step measures its own: a venue's tickers on CoinGecko (its catalogue, then a crawl of the
/// venue's pages at the key's rate: 13 venues took 19 minutes on a Demo key, 2026-11-30), then one CoinGecko request (a
/// Demo key's 30 a minute).
pub const VENUE_SECS: f64 = 90.0;
pub const REQUEST_SECS: f64 = 2.0;
/// CoinGecko categories a first pass asks before the list says how many (447 with a description in 2026-11, the 4
/// stablecoin ones left out).
pub const CATEGORIES_PRIOR: usize = 445;
/// Units a step measures before its own pace replaces the prior.
const MEASURED_AFTER: usize = 3;

#[derive(Clone, Debug)]
struct Step { phase: Phase, total: usize, done: usize, unit: f64, started: Option<f64>, ended: Option<f64>,
              /// When the last unit was done: the pace is measured to it, the unit under way from it.
              last: Option<f64> }

#[derive(Debug)]
pub struct Run { at: Instant, steps: Vec<Step>, shown: f64 }

/// What the bar shows: the share done (never less than shown before), the seconds left, and whether a step outran its
/// estimate.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot { pub fraction: f64, pub remaining: f64, pub late: bool }

static RUN: Mutex<Option<Run>> = Mutex::new(None);

fn with<T>(f: impl FnOnce(&mut Option<Run>) -> T) -> T { f(&mut RUN.lock().unwrap_or_else(std::sync::PoisonError::into_inner)) }

impl Run {
    /// A run of `steps`, each (phase, units, prior seconds per unit).
    pub fn new(at: Instant, steps: &[(Phase, usize, f64)]) -> Self {
        Self { at, steps: steps.iter().map(|&(phase, total, unit)| Step { phase, total: total.max(1), done: 0, unit, started: None, ended: None, last: None }).collect(), shown: 0.0 }
    }
    fn secs(&self, now: Instant) -> f64 { now.saturating_duration_since(self.at).as_secs_f64() }
    fn step(&mut self, phase: Phase) -> Option<&mut Step> { self.steps.iter_mut().find(|s| s.phase == phase) }

    /// `phase` begins now; the steps before it are over.
    pub fn enter(&mut self, phase: Phase, now: Instant) {
        let t = self.secs(now);
        let Some(i) = self.steps.iter().position(|s| s.phase == phase) else { return };
        for s in &mut self.steps[..i] { s.started.get_or_insert(t); s.ended.get_or_insert(t); }
        self.steps[i].started.get_or_insert(t);
    }
    pub fn tick(&mut self, phase: Phase, now: Instant) {
        self.enter(phase, now);
        let t = self.secs(now);
        if let Some(s) = self.step(phase) { s.done += 1; s.total = s.total.max(s.done); s.last = Some(t); }
    }
    /// `phase` has `left` units still to do.
    pub fn left(&mut self, phase: Phase, left: usize) {
        if let Some(s) = self.step(phase) { s.total = (s.done + left).max(1); }
    }

    /// Seconds per unit of `s`: its measured pace once it has some, else a CoinGecko request's measured on an earlier step,
    /// else its prior.
    fn unit(&self, s: &Step) -> f64 {
        // To the last unit done, so a stall in the one under way never slows the measured pace (it shows as late instead).
        let measured = |s: &Step| s.started.zip(s.last).filter(|_| s.done >= MEASURED_AFTER).map(|(at, last)| (last - at) / s.done as f64);
        measured(s).or_else(|| (s.phase == Phase::Indices).then(|| self.steps.iter().find(|o| o.phase == Phase::Assets).and_then(measured)).flatten())
            .unwrap_or(s.unit).max(0.05)
    }

    pub fn snapshot(&mut self, now: Instant) -> Snapshot {
        let t = self.secs(now);
        let (mut remaining, mut late) = (0.0, false);
        for s in self.steps.iter().filter(|s| s.ended.is_none()) {
            let unit = self.unit(s);
            let expected = unit * (s.total - s.done.min(s.total)) as f64;
            remaining += match s.started {
                // The unit under way: its time so far counts against the next one.
                Some(at) => {
                    let into = t - s.last.unwrap_or(at);
                    // Late: the unit under way well past the pace (a venue's crawl varies a lot), and never before two minutes.
                    if into > (unit * 3.0).max(120.0) { late = true; }
                    (expected - into.max(0.0)).max(unit.min(5.0))
                }
                None => expected,
            };
        }
        let fraction = if t + remaining > 0.0 { (t / (t + remaining)).min(0.99) } else { 0.0 };
        self.shown = self.shown.max(fraction);
        Snapshot { fraction: self.shown, remaining, late }
    }
}

/// The run a `begin` started: ended when dropped, so a job cut at its deadline (its future dropped) ends it too.
#[must_use]
pub struct Owned(());
impl Drop for Owned { fn drop(&mut self) { with(|run| *run = None) } }

/// Starts the run of `steps` unless one is under way; Some for the caller that owns it.
pub fn begin(steps: &[(Phase, usize, f64)]) -> Option<Owned> {
    with(|run| { if run.is_some() { return None } *run = Some(Run::new(Instant::now(), steps)); Some(Owned(())) })
}
pub fn enter(phase: Phase) { with(|run| if let Some(r) = run { r.enter(phase, Instant::now()) }) }
pub fn tick(phase: Phase) { with(|run| if let Some(r) = run { r.tick(phase, Instant::now()) }) }
/// The first CoinGecko pass knows its categories: `due` more requests (plus the ones done).
pub fn categories(due: usize) { with(|run| if let Some(r) = run { r.left(Phase::Indices, due) }) }
pub fn snapshot() -> Option<Snapshot> { with(|run| run.as_mut().map(|r| r.snapshot(Instant::now()))) }

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_estimate_follows_the_measured_pace_and_the_bar_never_goes_back() {
        let at = Instant::now();
        let s = |secs: u64| at + Duration::from_secs(secs);
        let mut run = Run::new(at, &[(Phase::Tickers, 10, VENUE_SECS), (Phase::Assets, 4, REQUEST_SECS), (Phase::Indices, 2 + CATEGORIES_PRIOR, REQUEST_SECS)]);
        let first = run.snapshot(at);
        assert!((first.remaining - (10.0 * VENUE_SECS + 8.0 + 894.0)).abs() < 1e-6, "the priors: {first:?}");
        assert_eq!(first.fraction, 0.0);
        // Venues at 30 s each, faster than the prior: the rest is re-estimated from them.
        run.enter(Phase::Tickers, at);
        for i in 1..=4 { run.tick(Phase::Tickers, s(30 * i)); }
        let venues = run.snapshot(s(120));
        assert!((venues.remaining - (6.0 * 30.0 + 8.0 + 894.0)).abs() < 1e-6, "{venues:?}");
        // The list says 100 categories; requests at the Assets step's pace (1 s) carry over to the indices.
        for i in 0..6 { run.tick(Phase::Tickers, s(300 + 30 * i)); }
        run.enter(Phase::Assets, s(480));
        for i in 1..=4 { run.tick(Phase::Assets, s(480 + i)); }
        run.tick(Phase::Indices, s(485));
        run.tick(Phase::Indices, s(486));
        run.left(Phase::Indices, 100);
        let indices = run.snapshot(s(486));
        assert!((indices.remaining - 100.0).abs() < 1.0, "{indices:?}");
        assert!(indices.fraction > venues.fraction && indices.fraction < 0.99);
        // A slower minute does not move the bar back.
        let later = run.snapshot(s(600));
        assert!(later.fraction >= indices.fraction);
    }

    #[test]
    fn a_step_far_past_its_estimate_is_late() {
        let at = Instant::now();
        let mut run = Run::new(at, &[(Phase::Tickers, 1, 60.0)]);
        run.enter(Phase::Tickers, at);
        assert!(!run.snapshot(at + Duration::from_secs(100)).late);
        let late = run.snapshot(at + Duration::from_secs(200));
        assert!(late.late && late.remaining >= 5.0, "{late:?}");
    }
}

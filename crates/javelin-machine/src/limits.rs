//! Adaptive limits on concurrent clones, full scans and build slots (vcs.md section 4,
//! "Adaptive limits"). The rule is a pure state machine over an injected clock and probe
//! samples ([`Controller`]); the limits and the idle baseline live in a small limits file;
//! each limit is enforced across processes by [`Slots`], whose slots free themselves when
//! a holder dies.

use std::{
    collections::VecDeque,
    fs, io,
    io::Write,
    time::{Duration, Instant},
};

use javelin_os::FileLock;
use serde::{Deserialize, Serialize};

use crate::{Error, Layout, Result, sys};

/// The three limited kinds of work. The hook path is never limited.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitKind {
    Clones,
    Scans,
    Builds,
}

impl LimitKind {
    pub const ALL: [Self; 3] = [Self::Clones, Self::Scans, Self::Builds];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clones => "clones",
            Self::Scans => "scans",
            Self::Builds => "builds",
        }
    }
}

/// The rule's constants, exactly as the spec states them.
pub mod rule {
    use std::time::Duration;

    /// Growth needs a full quiet minute.
    pub const QUIET: Duration = Duration::from_secs(60);
    /// At most one halving per 10 s.
    pub const HALVING_GAP: Duration = Duration::from_secs(10);
    /// The target never drops below 50 ms.
    pub const TARGET_FLOOR: Duration = Duration::from_millis(50);
    /// The p99 is taken over the samples of this window. The spec says "the probe's p99"
    /// without a window; 10 s matches the halving gap, so one spike halves once.
    pub const WINDOW: Duration = Duration::from_secs(10);
    pub const CLONES: u32 = 4;
    pub const SCANS: u32 = 2;
}

/// Current limits, one per kind.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    pub clones: u32,
    pub scans: u32,
    pub builds: u32,
}

impl Limits {
    /// The starting values: clones 4, scans 2, builds a quarter of the cores (at least 1).
    pub fn defaults(cores: u32) -> Self {
        Self {
            clones: rule::CLONES,
            scans: rule::SCANS,
            builds: (cores / 4).max(1),
        }
    }

    pub fn get(&self, kind: LimitKind) -> u32 {
        match kind {
            LimitKind::Clones => self.clones,
            LimitKind::Scans => self.scans,
            LimitKind::Builds => self.builds,
        }
    }

    fn map(self, f: impl Fn(LimitKind, u32) -> u32) -> Self {
        Self {
            clones: f(LimitKind::Clones, self.clones),
            scans: f(LimitKind::Scans, self.scans),
            builds: f(LimitKind::Builds, self.builds),
        }
    }
}

/// Each limit's ceiling: the core count, and for builds also the slots the free build
/// headroom can carry (free headroom divided by one slot's slack), never below 1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ceilings {
    pub cores: u32,
    pub build_headroom_slots: u32,
}

impl Ceilings {
    pub fn get(&self, kind: LimitKind) -> u32 {
        let ceiling = match kind {
            LimitKind::Builds => self.cores.min(self.build_headroom_slots),
            _ => self.cores,
        };
        ceiling.max(1)
    }

    fn clamp(&self, limits: Limits) -> Limits {
        limits.map(|kind, value| value.clamp(1, self.get(kind)))
    }
}

/// One probe result.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Sample {
    pub latency: Duration,
    /// Free CPU now; `None` (unknown) counts as busy, so limits never grow on a guess.
    pub cpu_free: Option<bool>,
}

/// What one observation did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Change {
    Grew(Limits),
    Halved(Limits),
}

/// The rule as a state machine. Time is whatever monotonic clock the caller passes (the
/// sender passes time since it started; tests pass made-up instants).
#[derive(Clone, Debug)]
pub struct Controller {
    limits: Limits,
    ceilings: Ceilings,
    baseline: Option<Duration>,
    samples: VecDeque<(Duration, Duration)>,
    quiet_since: Option<Duration>,
    last_halving: Option<Duration>,
}

impl Controller {
    /// Starts from stored limits (the last values, or the defaults) and baseline.
    pub fn new(limits: Limits, baseline: Option<Duration>, ceilings: Ceilings) -> Self {
        Self {
            limits: ceilings.clamp(limits),
            ceilings,
            baseline,
            samples: VecDeque::new(),
            quiet_since: None,
            last_halving: None,
        }
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// The larger of twice the idle baseline and 50 ms; 50 ms alone with no baseline.
    pub fn target(&self) -> Duration {
        self.baseline.map_or(rule::TARGET_FLOOR, |idle| {
            (idle * 2).max(rule::TARGET_FLOOR)
        })
    }

    /// New ceilings (the build headroom moved). A limit above its ceiling comes down to it.
    pub fn set_ceilings(&mut self, ceilings: Ceilings) {
        self.ceilings = ceilings;
        self.limits = ceilings.clamp(self.limits);
    }

    /// The nearest-rank p99 of the samples in the window.
    pub fn p99(&self) -> Option<Duration> {
        let mut values: Vec<Duration> = self.samples.iter().map(|(_, v)| *v).collect();
        if values.is_empty() {
            return None;
        }
        values.sort();
        let rank = (values.len() * 99).div_ceil(100);
        Some(values[rank.max(1) - 1])
    }

    /// Feeds one probe sample taken at `now`.
    pub fn observe(&mut self, now: Duration, sample: Sample) -> Option<Change> {
        self.samples.push_back((now, sample.latency));
        while self
            .samples
            .front()
            .is_some_and(|(at, _)| now.saturating_sub(*at) >= rule::WINDOW)
        {
            self.samples.pop_front();
        }
        let p99 = self.p99()?;
        let target = self.target();
        if p99 > target {
            self.quiet_since = None;
            let may_halve = self
                .last_halving
                .is_none_or(|at| now.saturating_sub(at) >= rule::HALVING_GAP);
            let halved = self.limits.map(|_, value| (value / 2).max(1));
            if may_halve && halved != self.limits {
                self.limits = halved;
                self.last_halving = Some(now);
                return Some(Change::Halved(halved));
            }
            if may_halve {
                self.last_halving = Some(now);
            }
            return None;
        }
        if p99 < target / 2 && sample.cpu_free == Some(true) {
            let since = *self.quiet_since.get_or_insert(now);
            if now.saturating_sub(since) >= rule::QUIET {
                self.quiet_since = Some(now);
                let grown = self
                    .limits
                    .map(|kind, value| (value + 1).min(self.ceilings.get(kind)));
                if grown != self.limits {
                    self.limits = grown;
                    return Some(Change::Grew(grown));
                }
            }
            return None;
        }
        self.quiet_since = None;
        None
    }
}

/// The limits file: the last limits and the idle probe baseline. With no sender running,
/// these limits apply.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LimitsFile {
    pub format: u32,
    pub limits: Limits,
    /// The idle probe time in microseconds, taken only when no work was admitted.
    pub baseline_us: Option<u64>,
}

/// Whether an idle baseline was taken.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Baseline {
    Recorded(Duration),
    /// Work was admitted or a turn was open; the stored value was kept.
    KeptBusy(Option<Duration>),
}

impl LimitsFile {
    pub fn load(layout: &Layout) -> Result<Self> {
        match fs::read(layout.limits_file()) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| Error::Corrupt(format!("limits file: {e}"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self {
                format: 1,
                limits: Limits::defaults(sys::cores()),
                baseline_us: None,
            }),
            Err(e) => Err(e.into()),
        }
    }

    /// Writes the file whole. Losing it to a crash costs only the learned limits.
    pub fn store(&self, layout: &Layout) -> Result<()> {
        let _lock = FileLock::acquire(&layout.limits_lock())?;
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        javelin_os::write_atomic(&layout.limits_file(), &bytes, false)?;
        Ok(())
    }

    pub fn baseline(&self) -> Option<Duration> {
        self.baseline_us.map(Duration::from_micros)
    }

    /// Records `measured` as the idle baseline, but only when `idle` (no admitted work,
    /// no open turn); otherwise keeps the stored value and says so. `javelin hooks install`,
    /// `setup` and `doctor` call this; an idle doctor run is the reset.
    pub fn record_baseline(layout: &Layout, measured: Duration, idle: bool) -> Result<Baseline> {
        let mut file = Self::load(layout)?;
        if !idle {
            return Ok(Baseline::KeptBusy(file.baseline()));
        }
        file.baseline_us = Some(measured.as_micros() as u64);
        file.store(layout)?;
        Ok(Baseline::Recorded(measured))
    }
}

/// The load probe: a stat, a small write and a flush in the Javelin root, timed.
pub fn probe(layout: &Layout) -> Result<Sample> {
    let started = Instant::now();
    fs::metadata(layout.root())?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(layout.probe_file())?;
    file.write_all(b"javelin probe\n")?;
    javelin_os::full_flush(&file)?;
    Ok(Sample {
        latency: started.elapsed(),
        cpu_free: sys::cpu_free(),
    })
}

/// No admitted work: no slot of any kind is held and no reservation is live.
pub fn machine_is_idle(layout: &Layout, budget: &crate::Budget) -> Result<bool> {
    for kind in LimitKind::ALL {
        if Slots::new(layout, kind).held()? > 0 {
            return Ok(false);
        }
    }
    Ok(budget.record()?.reservations.is_empty())
}

/// A cross-process limit: one lock file per slot. A slot is held by holding its lock, so it
/// frees itself when its holder exits for any reason.
#[derive(Clone, Debug)]
pub struct Slots {
    dir: std::path::PathBuf,
    kind: LimitKind,
    ceiling: u32,
}

/// One held slot; dropping it frees the slot.
#[derive(Debug)]
pub struct Slot {
    pub kind: LimitKind,
    pub index: u32,
    _lock: FileLock,
}

/// How often the head of the queue re-checks the slots while all are taken. Only the one
/// process at the head polls; the rest wait on the queue lock without CPU.
const POLL: Duration = Duration::from_millis(5);

impl Slots {
    pub fn new(layout: &Layout, kind: LimitKind) -> Self {
        Self {
            dir: layout.slots_dir(kind),
            kind,
            // Slot files exist up to the highest ceiling a limit can reach.
            ceiling: sys::cores().max(rule::CLONES),
        }
    }

    fn slot_path(&self, index: u32) -> std::path::PathBuf {
        self.dir.join(format!("{index}.lock"))
    }

    /// Slots held right now, by anyone. A snapshot: it can change the moment it returns.
    pub fn held(&self) -> Result<u32> {
        let mut held = 0;
        for index in 0..self.ceiling {
            if FileLock::try_acquire(&self.slot_path(index))?.is_none() {
                held += 1;
            }
        }
        Ok(held)
    }

    /// Takes a slot if fewer than `limit` are held, without waiting. Slots above the limit
    /// still held by running work count: a lowered limit holds back only new work.
    fn take(&self, limit: u32) -> Result<Option<Slot>> {
        let mut held = 0;
        let mut free = None;
        for index in 0..self.ceiling {
            match FileLock::try_acquire(&self.slot_path(index))? {
                Some(lock) if free.is_none() => free = Some((index, lock)),
                Some(_) => {}
                None => held += 1,
            }
        }
        Ok(free.filter(|_| held < limit).map(|(index, lock)| Slot {
            kind: self.kind,
            index,
            _lock: lock,
        }))
    }

    /// Takes a slot under the stored limit now, or `None`.
    pub fn try_acquire(&self, layout: &Layout) -> Result<Option<Slot>> {
        let _queue = FileLock::try_acquire(&self.dir.join("queue.lock"))?;
        if _queue.is_none() {
            return Ok(None);
        }
        self.take(LimitsFile::load(layout)?.limits.get(self.kind))
    }

    /// Waits its turn for a slot. Waiters line up on the queue lock; the head re-reads the
    /// stored limit each time it looks, so a changed limit applies at once.
    pub fn acquire(&self, layout: &Layout) -> Result<Slot> {
        let _queue = FileLock::acquire(&self.dir.join("queue.lock"))?;
        loop {
            if let Some(slot) = self.take(LimitsFile::load(layout)?.limits.get(self.kind))? {
                return Ok(slot);
            }
            std::thread::sleep(POLL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);
    const S: Duration = Duration::from_secs(1);

    fn ceilings() -> Ceilings {
        Ceilings {
            cores: 8,
            build_headroom_slots: 8,
        }
    }

    fn calm(ms: u32) -> Sample {
        Sample {
            latency: ms * MS,
            cpu_free: Some(true),
        }
    }

    #[test]
    fn defaults_are_clones_4_scans_2_builds_a_quarter_of_the_cores() {
        assert_eq!(
            Limits::defaults(8),
            Limits {
                clones: 4,
                scans: 2,
                builds: 2
            }
        );
        assert_eq!(Limits::defaults(2).builds, 1);
        assert_eq!(Limits::defaults(16).builds, 4);
        // On a 2-core machine the core ceiling caps clones at 2.
        let two = Ceilings {
            cores: 2,
            build_headroom_slots: 4,
        };
        assert_eq!(
            Controller::new(Limits::defaults(2), None, two)
                .limits()
                .clones,
            2
        );
    }

    #[test]
    fn the_target_is_twice_the_idle_baseline_with_a_50ms_floor() {
        let c = |b| Controller::new(Limits::defaults(8), b, ceilings()).target();
        assert_eq!(c(None), 50 * MS);
        assert_eq!(c(Some(10 * MS)), 50 * MS);
        assert_eq!(c(Some(40 * MS)), 80 * MS);
    }

    #[test]
    fn growth_needs_a_full_quiet_minute_under_half_the_target_with_free_cpu() {
        let mut c = Controller::new(Limits::defaults(8), None, ceilings());
        // Probes every 2 s, all at 10 ms (under 25 ms, half of 50).
        let mut t = Duration::ZERO;
        while t < 60 * S {
            assert_eq!(c.observe(t, calm(10)), None, "{t:?}");
            t += 2 * S;
        }
        assert_eq!(
            c.observe(t, calm(10)),
            Some(Change::Grew(Limits {
                clones: 5,
                scans: 3,
                builds: 3
            }))
        );
        // The next growth needs another full minute.
        assert_eq!(c.observe(t + 59 * S, calm(10)), None);
        assert!(matches!(
            c.observe(t + 60 * S, calm(10)),
            Some(Change::Grew(_))
        ));
    }

    #[test]
    fn no_growth_without_free_cpu_or_above_half_the_target() {
        let mut c = Controller::new(Limits::defaults(8), None, ceilings());
        let busy = Sample {
            latency: 10 * MS,
            cpu_free: Some(false),
        };
        let unknown = Sample {
            latency: 10 * MS,
            cpu_free: None,
        };
        for i in 0..100u32 {
            let sample = match i % 3 {
                0 => busy,
                1 => unknown,
                _ => calm(30),
            };
            assert_eq!(c.observe(i * S, sample), None);
        }
        // A quiet stretch broken in the middle by a 30 ms sample (above half the target)
        // starts the minute over.
        let mut c = Controller::new(Limits::defaults(8), None, ceilings());
        for s in 0..40 {
            c.observe(s * S, calm(5));
        }
        c.observe(40 * S, calm(30));
        for s in 41..=99 {
            assert_eq!(c.observe(s * S + 10 * S, calm(5)), None, "{s}");
        }
    }

    #[test]
    fn past_the_target_limits_halve_at_most_once_per_10s_never_below_1() {
        let limits = Limits {
            clones: 8,
            scans: 2,
            builds: 1,
        };
        let mut c = Controller::new(limits, None, ceilings());
        let slow = calm(60);
        assert_eq!(
            c.observe(Duration::ZERO, slow),
            Some(Change::Halved(Limits {
                clones: 4,
                scans: 1,
                builds: 1
            }))
        );
        for ms in (500..10_000).step_by(500) {
            assert_eq!(c.observe(ms * MS, slow), None, "{ms}");
        }
        assert_eq!(
            c.observe(10 * S, slow),
            Some(Change::Halved(Limits {
                clones: 2,
                scans: 1,
                builds: 1
            }))
        );
        assert!(matches!(c.observe(20 * S, slow), Some(Change::Halved(_))));
        // At 1 everywhere nothing halves further.
        assert_eq!(c.observe(30 * S, slow), None);
        assert_eq!(
            c.limits(),
            Limits {
                clones: 1,
                scans: 1,
                builds: 1
            }
        );
        // Exactly the target is not past it.
        let mut c = Controller::new(limits, None, ceilings());
        assert_eq!(c.observe(Duration::ZERO, calm(50)), None);
    }

    #[test]
    fn a_spike_ages_out_of_the_window() {
        let mut c = Controller::new(Limits::defaults(8), None, ceilings());
        assert!(matches!(
            c.observe(Duration::ZERO, calm(200)),
            Some(Change::Halved(_))
        ));
        assert_eq!(c.p99(), Some(200 * MS));
        c.observe(10 * S, calm(5));
        assert_eq!(c.p99(), Some(5 * MS));
    }

    #[test]
    fn ceilings_cap_growth_and_build_headroom_caps_builds() {
        let tight = Ceilings {
            cores: 5,
            build_headroom_slots: 2,
        };
        let mut c = Controller::new(
            Limits {
                clones: 5,
                scans: 5,
                builds: 2,
            },
            None,
            tight,
        );
        let mut t = Duration::ZERO;
        for _ in 0..200 {
            assert_eq!(c.observe(t, calm(1)), None);
            t += 2 * S;
        }
        assert_eq!(
            c.limits(),
            Limits {
                clones: 5,
                scans: 5,
                builds: 2
            }
        );
        // Headroom shrinks to nothing: builds come down to the floor of 1.
        c.set_ceilings(Ceilings {
            cores: 5,
            build_headroom_slots: 0,
        });
        assert_eq!(c.limits().builds, 1);
    }

    #[test]
    fn a_stored_baseline_sets_the_target() {
        let mut c = Controller::new(Limits::defaults(8), Some(100 * MS), ceilings());
        // 150 ms is under the 200 ms target: no halving.
        assert_eq!(c.observe(Duration::ZERO, calm(150)), None);
        assert!(matches!(c.observe(S, calm(400)), Some(Change::Halved(_))));
    }

    #[test]
    fn the_limits_file_keeps_limits_and_takes_a_baseline_only_when_idle() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path());
        layout.create().unwrap();
        let fresh = LimitsFile::load(&layout).unwrap();
        assert_eq!(fresh.limits, Limits::defaults(sys::cores()));
        assert_eq!(fresh.baseline(), None);
        assert_eq!(
            LimitsFile::record_baseline(&layout, 3 * MS, false).unwrap(),
            Baseline::KeptBusy(None)
        );
        assert_eq!(
            LimitsFile::record_baseline(&layout, 3 * MS, true).unwrap(),
            Baseline::Recorded(3 * MS)
        );
        assert_eq!(
            LimitsFile::record_baseline(&layout, 9 * MS, false).unwrap(),
            Baseline::KeptBusy(Some(3 * MS))
        );
        let probe = probe(&layout).unwrap();
        assert!(probe.latency > Duration::ZERO);
    }

    #[test]
    fn slots_enforce_the_limit_and_a_lowered_limit_holds_back_only_new_work() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path());
        layout.create().unwrap();
        let set = |clones| {
            let mut file = LimitsFile::load(&layout).unwrap();
            file.limits.clones = clones;
            file.store(&layout).unwrap();
        };
        set(2);
        let slots = Slots::new(&layout, LimitKind::Clones);
        let a = slots.acquire(&layout).unwrap();
        let b = slots.try_acquire(&layout).unwrap().unwrap();
        assert_ne!(a.index, b.index);
        assert!(slots.try_acquire(&layout).unwrap().is_none());
        assert_eq!(slots.held().unwrap(), 2);
        // Halved to 1 while two run: both keep running, and new work waits until none runs.
        set(1);
        drop(a);
        assert!(slots.try_acquire(&layout).unwrap().is_none());
        drop(b);
        let c = slots.try_acquire(&layout).unwrap().unwrap();
        // A waiter gets the slot when its holder lets go.
        let waiter = std::thread::spawn({
            let (slots, layout) = (slots.clone(), layout.clone());
            move || slots.acquire(&layout).map(|slot| slot.index)
        });
        drop(c);
        waiter.join().unwrap().unwrap();
    }
}

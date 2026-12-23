//! A daemon that alone was killed, on a computer that went on: the next start
//! finds the same boot, blames nothing and only takes the values left behind
//! off the hardware. A computer that restarted, or a boot that cannot be told,
//! counts as a crash.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use aituner_hw_api::{HwError, HwModule};
use aituner_hw_sim::{SimConfig, build};
use aituner_platform::{BootScan, KernelLog, PlatformError};
use aituner_schema::{
    Event, EventKind, Goal, KernelError, KnobChange, KnobId, KnobSpec, RevertReason, Sample,
    ThermalLimit,
};
use tempfile::TempDir;

use crate::config::HwdConfig;
use crate::core::Hwd;
use crate::store::{self, ConsentFile, FailuresFile, GuardFile, ReadOutcome, Store, crash};

const C3: &str = "cpu.co.core3";
const C4: &str = "cpu.co.core4";

fn k(s: &str) -> KnobId {
    s.parse().unwrap()
}

/// What the hardware holds; it outlives a daemon, and a restart of the
/// computer empties it.
#[derive(Clone, Default)]
struct Board {
    values: Arc<Mutex<BTreeMap<KnobId, i32>>>,
    /// The hardware takes no value now.
    not_ready: Arc<Mutex<bool>>,
}

impl Board {
    fn value(&self, knob: &str) -> Option<i32> {
        self.values.lock().unwrap().get(&k(knob)).copied()
    }

    fn set_not_ready(&self, on: bool) {
        *self.not_ready.lock().unwrap() = on;
    }
}

/// A simulated module that says it is real hardware, on a [`Board`].
struct OnBoard {
    inner: Box<dyn HwModule>,
    board: Board,
    real: bool,
}

impl HwModule for OnBoard {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn hardware_id(&self) -> String {
        self.inner.hardware_id()
    }
    fn real_hardware(&self) -> bool {
        self.real
    }
    fn writable(&self) -> bool {
        self.inner.writable()
    }
    fn knobs(&self) -> Vec<KnobSpec> {
        self.inner.knobs()
    }
    fn read_knob(&mut self, id: &KnobId) -> Result<i32, HwError> {
        let held = self.board.values.lock().unwrap().get(id).copied();
        held.map_or_else(|| self.inner.read_knob(id), Ok)
    }
    fn write_knob(&mut self, id: &KnobId, value: i32) -> Result<(), HwError> {
        crash::step();
        if *self.board.not_ready.lock().unwrap() {
            return Err(HwError::NotReady("busy".into()));
        }
        self.board.values.lock().unwrap().insert(id.clone(), value);
        Ok(())
    }
    fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
        self.inner.telemetry()
    }
    fn thermal_limits(&self) -> Vec<ThermalLimit> {
        self.inner.thermal_limits()
    }
}

struct Boot(Option<String>);

impl KernelLog for Boot {
    fn scan_previous_boot(&self) -> Result<Option<BootScan>, PlatformError> {
        Ok(None)
    }
    fn errors_since(&self, _since_unix_ms: u64) -> Result<Vec<KernelError>, PlatformError> {
        Ok(vec![])
    }
    fn boot_id(&self) -> Option<String> {
        self.0.clone()
    }
}

/// A computer on which daemons come and go.
struct Computer {
    dir: TempDir,
    board: Board,
    boot: Option<u32>,
    real: bool,
}

impl Computer {
    fn new(real: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let computer = Self {
            dir,
            board: Board::default(),
            boot: Some(1),
            real,
        };
        computer
            .state()
            .write_json(
                store::CONSENT,
                &ConsentFile {
                    text_version: aituner_schema::RISK_TEXT_VERSION,
                    accepted_at_unix_ms: 1,
                },
            )
            .unwrap();
        computer
    }

    fn state(&self) -> Store {
        Store::open(&self.dir.path().join("state")).unwrap()
    }

    fn start(&self) -> Hwd {
        let cfg = HwdConfig {
            socket_path: self.dir.path().join("hwd.sock"),
            state_dir: self.dir.path().join("state"),
            runtime_dir: self.dir.path().join("run"),
            ..HwdConfig::default()
        };
        let (modules, _sim) = build(&SimConfig::default());
        let modules = modules.into_iter().map(|inner| {
            Box::new(OnBoard {
                inner,
                board: self.board.clone(),
                real: self.real,
            }) as Box<dyn HwModule>
        });
        let log = Boot(self.boot.map(|n| format!("boot-{n}")));
        Hwd::start(&cfg, modules.collect(), &log, Instant::now()).expect("hwd starts")
    }

    fn restarts(&mut self) {
        self.board.values.lock().unwrap().clear();
        self.boot = self.boot.map(|n| n + 1);
    }

    fn failures(&self) -> BTreeMap<KnobId, Vec<i32>> {
        match self.state().read_json::<FailuresFile>(store::FAILURES) {
            ReadOutcome::Ok(file) => file.values,
            _ => BTreeMap::new(),
        }
    }

    fn quick_crashes(&self) -> u32 {
        match self.state().read_json::<GuardFile>(store::GUARD) {
            ReadOutcome::Ok(file) => file.quick_crash_count,
            _ => panic!("no guard file"),
        }
    }

    /// Core 3 kept at -5 and core 4 on trial at -5 when the daemon dies.
    fn killed_on_trial(&self) {
        let now = Instant::now();
        let mut h = self.start();
        h.set_goal(Goal::CoolPerformance).unwrap();
        h.apply_candidate(&[change(C3)], now).unwrap();
        h.promote_candidate(now).unwrap();
        h.apply_candidate_with_owner(&[change(C4)], now, Some("trial".into()))
            .unwrap();
    }

    /// Core 3 kept at -5, and nothing on trial.
    fn killed_at_kept_values(&self) {
        let now = Instant::now();
        let mut h = self.start();
        h.set_goal(Goal::CoolPerformance).unwrap();
        h.apply_candidate(&[change(C3)], now).unwrap();
        h.promote_candidate(now).unwrap();
    }
}

fn change(knob: &str) -> KnobChange {
    KnobChange {
        knob: k(knob),
        value: -5,
    }
}

fn events_of(h: &Hwd, wanted: fn(&EventKind) -> bool) -> Vec<Event> {
    let events = h.events_since(0).into_iter();
    events.filter(|e| wanted(&e.kind)).collect()
}

fn crashes(h: &Hwd) -> Vec<Event> {
    events_of(h, |kind| {
        matches!(
            kind,
            EventKind::CandidateCrashed { .. }
                | EventKind::UncleanBootAtLkg { .. }
                | EventKind::BootLoopGuardTripped
        )
    })
}

fn ends(h: &Hwd) -> Vec<Event> {
    events_of(h, |kind| {
        matches!(
            kind,
            EventKind::CandidateReverted {
                reason: RevertReason::Shutdown
            }
        )
    })
}

#[test]
fn a_daemon_killed_on_a_trial_blames_no_value() {
    let computer = Computer::new(true);
    computer.killed_on_trial();
    let marker = computer
        .state()
        .read_json::<store::CandidateFile>(store::CANDIDATE);
    let ReadOutcome::Ok(marker) = marker else {
        panic!("no marker of the trial: {marker:?}");
    };
    assert_eq!(computer.board.value(C4), Some(-5));

    let h = computer.start();
    assert_eq!(crashes(&h), []);
    assert!(computer.failures().is_empty(), "{:?}", computer.failures());
    assert_eq!(computer.quick_crashes(), 0);
    let ends = ends(&h);
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!(marker.candidate_id.as_deref(), Some("trial"));
    assert_eq!(ends[0].candidate_id, marker.candidate_id);
    assert!(!computer.state().exists(store::CANDIDATE));
    assert_eq!(computer.board.value(C4), Some(0));
    assert_eq!(computer.board.value(C3), Some(-5));
}

#[test]
fn a_daemon_killed_at_kept_values_is_no_crash_of_them() {
    let computer = Computer::new(true);
    computer.killed_at_kept_values();
    for _ in 0..4 {
        let h = computer.start();
        assert_eq!(crashes(&h), []);
        assert!(!h.status().guard_tripped);
        assert_eq!(computer.quick_crashes(), 0);
    }
}

#[test]
fn a_killed_daemon_leaves_the_count_of_crashes_as_it_was() {
    let mut computer = Computer::new(true);
    computer.killed_at_kept_values();
    computer.restarts();
    drop(computer.start());
    assert_eq!(computer.quick_crashes(), 1);
    // Neither counted nor forgotten.
    drop(computer.start());
    assert_eq!(computer.quick_crashes(), 1);
    computer.restarts();
    assert!(computer.start().status().guard_tripped);
}

#[test]
fn a_computer_that_restarted_crashed_on_the_trial() {
    let mut computer = Computer::new(true);
    computer.killed_on_trial();
    computer.restarts();
    let h = computer.start();
    let crashes = crashes(&h);
    assert!(
        matches!(
            crashes[..],
            [Event {
                kind: EventKind::CandidateCrashed { .. },
                ..
            }]
        ),
        "{crashes:?}"
    );
    assert_eq!(ends(&h), []);
    assert_eq!(computer.failures(), BTreeMap::from([(k(C4), vec![-5])]));
}

#[test]
fn a_boot_that_cannot_be_told_counts_as_a_crash() {
    for (before, after) in [(None, None), (None, Some(1)), (Some(1), None)] {
        let mut computer = Computer::new(true);
        computer.boot = before;
        computer.killed_on_trial();
        computer.boot = after;
        let h = computer.start();
        assert_eq!(crashes(&h).len(), 1, "{before:?} {after:?}");
        assert_eq!(computer.failures(), BTreeMap::from([(k(C4), vec![-5])]));

        computer.boot = before;
        computer.killed_at_kept_values();
        computer.boot = after;
        let before_last = crashes(&computer.start()).len();
        assert!(before_last > 1, "{before:?} {after:?}");
    }
}

/// The simulated computer crashes with the daemon that simulates it, whatever
/// the boot of the real one.
#[test]
fn a_simulated_crash_stays_one() {
    let computer = Computer::new(false);
    computer.killed_on_trial();
    let h = computer.start();
    assert_eq!(crashes(&h).len(), 1);
    assert_eq!(computer.failures(), BTreeMap::from([(k(C4), vec![-5])]));
}

/// The daemon is killed in the start that follows a crash of the computer,
/// before each of its steps: the crash is never taken for its own death.
#[test]
fn a_start_that_is_killed_hides_no_crash() {
    for stop_before in 0..200 {
        let mut computer = Computer::new(true);
        computer.killed_on_trial();
        computer.restarts();
        crash::arm(stop_before);
        let died = catch_unwind(AssertUnwindSafe(|| drop(computer.start()))).is_err();
        crash::disarm().expect("armed");
        let h = computer.start();
        let crashed = events_of(&h, |kind| {
            matches!(kind, EventKind::CandidateCrashed { .. })
        });
        assert!(!crashed.is_empty(), "killed before step {stop_before}");
        assert_eq!(computer.failures(), BTreeMap::from([(k(C4), vec![-5])]));
        if !died {
            assert!(stop_before > 8, "only {stop_before} steps");
            return;
        }
    }
    panic!("the start never completed");
}

/// The values of the trial stay on the hardware until the start has written
/// the kept ones: a crash of the computer up to then is theirs.
#[test]
fn a_crash_before_the_left_values_are_gone_is_theirs() {
    let mut blamed = 0;
    for stop_before in 0..200 {
        let mut computer = Computer::new(true);
        computer.killed_on_trial();
        crash::arm(stop_before);
        let died = catch_unwind(AssertUnwindSafe(|| drop(computer.start()))).is_err();
        crash::disarm().expect("armed");
        let on = computer.board.value(C4) == Some(-5);
        computer.restarts();
        drop(computer.start());
        let found = !computer.failures().is_empty();
        assert!(!on || found, "killed before step {stop_before}: not blamed");
        blamed += u32::from(found);
        if !died {
            assert!(!found, "blamed after the values were gone");
            assert!(blamed > 0);
            return;
        }
    }
    panic!("the start never completed");
}

/// A device that is not ready at the start keeps the values: they end only
/// once the kept ones are written.
#[test]
fn left_values_end_when_the_device_takes_the_kept_ones() {
    let computer = Computer::new(true);
    computer.killed_on_trial();
    computer.board.set_not_ready(true);
    let mut h = computer.start();
    assert_eq!(ends(&h), []);
    assert!(computer.state().exists(store::CANDIDATE));
    computer.board.set_not_ready(false);
    h.reapply(Instant::now(), false);
    assert_eq!(ends(&h).len(), 1);
    assert!(!computer.state().exists(store::CANDIDATE));
    assert_eq!(crashes(&h), []);
}

/// The device takes nothing at the next start, and the daemon is stopped in an
/// orderly way with the values of the trial still on.
fn stopped_with_values_left(ready_by_then: bool) -> Computer {
    let computer = Computer::new(true);
    computer.killed_on_trial();
    computer.board.set_not_ready(true);
    let mut h = computer.start();
    assert_eq!(computer.board.value(C4), Some(-5));
    computer.board.set_not_ready(!ready_by_then);
    h.shutdown();
    computer.board.set_not_ready(false);
    computer
}

#[test]
fn an_orderly_stop_with_the_values_still_on_is_not_clean() {
    let mut computer = stopped_with_values_left(false);
    assert_eq!(computer.board.value(C4), Some(-5));
    assert!(!computer.state().exists(store::CLEAN));
    computer.restarts();
    let h = computer.start();
    assert_eq!(crashes(&h).len(), 1);
    assert_eq!(computer.failures(), BTreeMap::from([(k(C4), vec![-5])]));
}

#[test]
fn a_start_in_the_same_boot_after_such_a_stop_blames_nothing() {
    let computer = stopped_with_values_left(false);
    let h = computer.start();
    assert_eq!(crashes(&h), []);
    assert_eq!(ends(&h).len(), 1);
    assert_eq!(computer.board.value(C4), Some(0));
}

#[test]
fn an_orderly_stop_takes_the_values_left_behind_off_if_it_can() {
    let mut computer = stopped_with_values_left(true);
    assert_eq!(computer.board.value(C4), Some(0));
    assert_eq!(computer.board.value(C3), Some(-5));
    assert!(computer.state().exists(store::CLEAN));
    computer.restarts();
    assert_eq!(crashes(&computer.start()), []);
    assert!(computer.failures().is_empty());
}

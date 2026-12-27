//! Crash-point tests: an operation that changes state files and hardware is
//! stopped before each of its steps in turn, as if the daemon died there,
//! and hwd is started again on the same state directory. After every one
//! of those boots, the failure points recorded for the crashed candidate must
//! be the candidate's own changes, never a value it only inherited from
//! LKG or took from factory.
//!
//! A step is a change of a state file (save, remove, stop marker) or a
//! hardware write; see [`crate::store::crash`]. Each test runs its operation
//! once for every crash point, plus once to completion (the daemon dying
//! right after the last step), and states how many steps the operation has so
//! that a changed sequence of steps is noticed.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use aituner_hw_api::{HwError, HwModule};
use aituner_hw_sim::{SimConfig, build};
use aituner_platform::NoKernelLog;
use aituner_schema::{
    EventKind, Goal, KnobChange, KnobId, KnobSpec, RevertReason, Sample, ThermalLimit,
};
use tempfile::TempDir;

use crate::config::HwdConfig;
use crate::core::Hwd;
use crate::store::{self, FailuresFile, ReadOutcome, Store, crash};

const C3: &str = "cpu.co.core3";
const C4: &str = "cpu.co.core4";
const BOOST: &str = "cpu.boost_override_mhz";

type Failures = BTreeMap<KnobId, Vec<i32>>;

fn k(s: &str) -> KnobId {
    s.parse().unwrap()
}

fn ch(knob: &str, value: i32) -> KnobChange {
    KnobChange {
        knob: k(knob),
        value,
    }
}

fn cfg(dir: &TempDir) -> HwdConfig {
    HwdConfig {
        socket_path: dir.path().join("hwd.sock"),
        state_dir: dir.path().join("state"),
        ..HwdConfig::default()
    }
}

fn state(dir: &TempDir) -> Store {
    Store::open(&dir.path().join("state")).unwrap()
}

/// Writes of these knob values fail, shared with [`Rigged`].
type Faults = Arc<Mutex<Vec<(KnobId, i32)>>>;

/// Wraps a simulated module: every write is a crash step, and writing one
/// rigged value to one knob fails, which the simulator cannot do per value.
struct Rigged {
    inner: Box<dyn HwModule>,
    faults: Faults,
}

impl HwModule for Rigged {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn hardware_id(&self) -> String {
        self.inner.hardware_id()
    }
    fn real_hardware(&self) -> bool {
        self.inner.real_hardware()
    }
    fn writable(&self) -> bool {
        self.inner.writable()
    }
    fn knobs(&self) -> Vec<KnobSpec> {
        self.inner.knobs()
    }
    fn read_knob(&mut self, id: &KnobId) -> Result<i32, HwError> {
        self.inner.read_knob(id)
    }
    fn write_knob(&mut self, id: &KnobId, value: i32) -> Result<(), HwError> {
        crash::step();
        if self.faults.lock().unwrap().contains(&(id.clone(), value)) {
            return Err(HwError::Device("rigged write failure".into()));
        }
        self.inner.write_knob(id, value)
    }
    fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
        self.inner.telemetry()
    }
    fn thermal_limits(&self) -> Vec<ThermalLimit> {
        self.inner.thermal_limits()
    }
}

/// Starts hwd on simulated hardware whose writes are crash steps.
fn start(dir: &TempDir, faults: &Faults) -> Hwd {
    let (modules, _sim) = build(&SimConfig::default());
    let modules: Vec<Box<dyn HwModule>> = modules
        .into_iter()
        .map(|inner| {
            Box::new(Rigged {
                inner,
                faults: faults.clone(),
            }) as Box<dyn HwModule>
        })
        .collect();
    Hwd::start(&cfg(dir), modules, &NoKernelLog, Instant::now()).expect("hwd starts")
}

/// One operation to be stopped at every step.
struct Scenario {
    /// Brings hwd to the state the operation starts from.
    setup: fn(&mut Hwd, &Faults),
    /// The operation that is stopped part-way.
    op: fn(&mut Hwd),
    /// Checks the state the operation leaves when it runs to the end, so the
    /// test knows it took the path it is meant to cover.
    done: fn(&TempDir),
    /// Failure points the candidate's own changes may give.
    allowed: Failures,
    /// Failure points that must be recorded whenever the candidate marker
    /// is still on disk at the crash.
    required: Failures,
    /// States of the state directory at the crash in which nothing may be
    /// blamed, whatever `allowed` says.
    blameless: fn(&TempDir) -> bool,
    /// Number of steps of `op`.
    steps: usize,
}

fn read_failures(dir: &TempDir) -> Failures {
    match state(dir).read_json::<FailuresFile>(store::FAILURES) {
        ReadOutcome::Ok(v) => v.values,
        ReadOutcome::Missing => Failures::new(),
        ReadOutcome::Corrupt => panic!("failures.json is damaged"),
    }
}

impl Scenario {
    fn run(&self) {
        for stop_before in 0..200 {
            let dir = tempfile::tempdir().unwrap();
            let faults = Faults::default();
            let mut h = start(&dir, &faults);
            (self.setup)(&mut h, &faults);

            crash::arm(stop_before);
            let died = catch_unwind(AssertUnwindSafe(|| (self.op)(&mut h))).is_err();
            let left = crash::disarm().expect("armed");
            let marker = state(&dir).exists(store::CANDIDATE);
            let blameless = (self.blameless)(&dir);
            drop(h);

            self.check_boot(&dir, marker, blameless, stop_before);
            if !died {
                (self.done)(&dir);
                assert_eq!(
                    stop_before - left,
                    self.steps,
                    "the operation has a different number of steps; \
                     review the crash points and update the count"
                );
                return;
            }
        }
        panic!("the operation never completed");
    }

    /// Restarts hwd on the state the crash left and checks what it blamed.
    fn check_boot(&self, dir: &TempDir, marker: bool, blameless: bool, stop_before: usize) {
        let (modules, _sim) = build(&SimConfig::default());
        let h = Hwd::start(&cfg(dir), modules, &NoKernelLog, Instant::now()).expect("hwd restarts");
        let at = format!("crash before step {stop_before}");

        let failures = read_failures(dir);
        assert!(
            !blameless || failures.is_empty(),
            "{at}: nothing should be blamed here; failures {failures:?}"
        );
        for (knob, values) in &failures {
            let own = self.allowed.get(knob).map(Vec::as_slice).unwrap_or(&[]);
            for value in values {
                assert!(
                    own.contains(value),
                    "{at}: {knob} blamed at {value}, which the candidate did not set; \
                     failures {failures:?}"
                );
            }
        }
        let crashed: Vec<_> = h
            .events_since(0)
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::CandidateCrashed { values } => Some(values),
                _ => None,
            })
            .collect();
        if !marker {
            assert!(crashed.is_empty(), "{at}: {crashed:?}");
            return;
        }
        for (knob, values) in &self.required {
            for value in values {
                assert!(
                    failures.get(knob).is_some_and(|v| v.contains(value)),
                    "{at}: {knob}:{value} not recorded; failures {failures:?}"
                );
            }
        }
        assert_eq!(crashed.len(), 1, "{at}: {crashed:?}");
        for (knob, value) in &crashed[0] {
            assert!(
                self.allowed.get(knob).is_some_and(|v| v.contains(value)),
                "{at}: CandidateCrashed lists {knob}:{value}; {crashed:?}"
            );
        }
        for (knob, values) in &self.required {
            for value in values {
                assert_eq!(crashed[0].get(knob), Some(value), "{at}: {crashed:?}");
            }
        }
    }
}

fn file_lkg(dir: &TempDir) -> BTreeMap<KnobId, i32> {
    match state(dir).read_json(store::LKG) {
        ReadOutcome::Ok(v) => v,
        other => panic!("lkg.json not readable: {other:?}"),
    }
}

/// Core 3 promoted to `-5` as LKG, then core 4 at `-5` applied as the
/// candidate: its only own change. Core 3's `-5` is inherited.
fn lkg_core3_candidate_core4(h: &mut Hwd, _faults: &Faults) {
    h.set_goal(Goal::CoolPerformance).unwrap();
    let now = Instant::now();
    h.apply_candidate(&[ch(C3, -5)], now).unwrap();
    h.promote_candidate(now).unwrap();
    h.apply_candidate(&[ch(C4, -5)], now).unwrap();
}

fn core4_failed_at_minus5() -> Failures {
    Failures::from([(k(C4), vec![-5])])
}

#[test]
fn factory_reset_blames_only_own_changes_at_every_step() {
    Scenario {
        setup: lkg_core3_candidate_core4,
        op: |h| {
            let _ = h.factory_reset();
        },
        done: |dir| assert_eq!(file_lkg(dir)[&k(C3)], 0),
        allowed: core4_failed_at_minus5(),
        required: core4_failed_at_minus5(),
        blameless: |_| false,
        steps: 14,
    }
    .run();
}

#[test]
fn fall_back_to_factory_blames_only_own_changes_at_every_step() {
    Scenario {
        setup: |h, faults| {
            lkg_core3_candidate_core4(h, faults);
            // Putting LKG back fails at core 3, so factory values follow.
            faults.lock().unwrap().push((k(C3), -5));
        },
        op: |h| {
            let _ = h.revert_to_lkg(RevertReason::MarkedFailed);
        },
        done: |dir| assert_eq!(file_lkg(dir)[&k(C3)], 0),
        allowed: core4_failed_at_minus5(),
        required: core4_failed_at_minus5(),
        blameless: |_| false,
        steps: 24,
    }
    .run();
}

#[test]
fn promote_blames_nothing_at_every_step() {
    // Once the candidate is LKG, what it changed is no longer its own: a
    // crash between saving LKG and removing the marker must not record the
    // values that boot applies as LKG.
    Scenario {
        setup: lkg_core3_candidate_core4,
        op: |h| {
            let _ = h.promote_candidate(Instant::now());
        },
        done: |dir| assert_eq!(file_lkg(dir)[&k(C4)], -5),
        allowed: core4_failed_at_minus5(),
        required: Failures::new(),
        blameless: |dir| file_lkg(dir)[&k(C4)] == -5,
        steps: 4,
    }
    .run();
}

#[test]
fn goal_switch_blames_only_own_changes_at_every_step() {
    // The boost override 50 is raised in LKG and only inherited by the
    // candidate, which changes core 4. The goal switch lowers it in both.
    Scenario {
        setup: |h, _| {
            h.set_goal(Goal::HighestPerformance).unwrap();
            let now = Instant::now();
            h.apply_candidate(&[ch(BOOST, 50)], now).unwrap();
            h.promote_candidate(now).unwrap();
            h.apply_candidate(&[ch(C4, -5)], now).unwrap();
        },
        op: |h| {
            let _ = h.set_goal(Goal::CoolQuiet);
        },
        done: |dir| assert_eq!(file_lkg(dir)[&k(BOOST)], 0),
        allowed: core4_failed_at_minus5(),
        required: core4_failed_at_minus5(),
        blameless: |_| false,
        // Invalidating the old stable marker is an additional durable step.
        steps: 6,
    }
    .run();
}

#[test]
fn goal_switch_lowering_a_raised_candidate_value_blames_no_inherited_value() {
    // This time the candidate itself raised the boost override and changed
    // core 4. Before the goal switch lowers the limit in the candidate,
    // both are its own changes; afterwards only core 4 is.
    Scenario {
        setup: |h, _| {
            h.set_goal(Goal::HighestPerformance).unwrap();
            h.apply_candidate(&[ch(BOOST, 50), ch(C4, -5)], Instant::now())
                .unwrap();
        },
        op: |h| {
            let _ = h.set_goal(Goal::CoolQuiet);
        },
        done: |dir| assert_eq!(file_lkg(dir)[&k(BOOST)], 0),
        allowed: Failures::from([(k(C4), vec![-5]), (k(BOOST), vec![50])]),
        required: core4_failed_at_minus5(),
        blameless: |_| false,
        steps: 5,
    }
    .run();
}

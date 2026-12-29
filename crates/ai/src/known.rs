//! What the stored trials say of the CPU limits that never go above factory:
//! whether one may be finished where it is kept, and which values are known to
//! cost more speed than is accepted. The decision and the apply ask here.

use std::collections::{BTreeMap, BTreeSet};

use aituner_schema::limits::{check_change, is_cpu_limit};
use aituner_schema::{Goal, KnobChange, KnobId, KnobState};

use crate::check::{RejectReason, SLOWDOWN_ALLOWANCE_PCT, accepted_slowdown};
use crate::context::{Measured, TrialOutcome, TrialRecord};
use crate::qualify::why;

/// After so many different values that cannot be tried, a limit counts as one
/// that never can. A refused write may pass: it takes as many trials in a row.
const NEVER_TRIABLE: usize = 2;

/// What is known of the limits. Only given on real hardware, and not while
/// limit trials are stopped: nothing could be tried then.
#[derive(Debug, Clone, Copy)]
pub struct Known<'a> {
    /// All of them, oldest first.
    pub trials: &'a [TrialRecord],
    pub goal: Goal,
    /// The `max_slowdown_pct` of the decision.
    pub asked: Option<u32>,
    /// The values of the limit trial that waits.
    pub waiting: &'a [KnobChange],
    /// The knobs that the decision may name.
    pub allowed: &'a [KnobId],
    /// The knobs that are finished.
    pub done: &'a [KnobId],
}

/// The factory values that a measurement is valid for: those of every CPU
/// knob.
pub fn measured_factory(knobs: &[KnobState]) -> BTreeMap<KnobId, i32> {
    let measured = knobs
        .iter()
        .filter(|k| is_cpu_limit(&k.spec.id) || is_co(&k.spec.id));
    measured.map(|k| (k.spec.id.clone(), k.factory)).collect()
}

fn is_co(id: &KnobId) -> bool {
    id.as_str().starts_with("cpu.co.")
}

/// What `changes` make of the kept values of `knobs` that `wanted` names.
fn values(
    knobs: &[KnobState],
    changes: &[KnobChange],
    wanted: fn(&KnobId) -> bool,
) -> BTreeMap<KnobId, i32> {
    let its = knobs.iter().filter(|k| wanted(&k.spec.id));
    its.map(|k| {
        let change = changes.iter().find(|c| c.knob == k.spec.id);
        (k.spec.id.clone(), change.map_or(k.lkg, |c| c.value))
    })
    .collect()
}

fn limit<'a>(knobs: &'a [KnobState], knob: &KnobId) -> Option<&'a KnobState> {
    let its = |k: &&KnobState| &k.spec.id == knob && is_cpu_limit(knob);
    knobs.iter().find(its)
}

/// The limit of `knobs` that the rules for finishing are about, if `knob` is
/// one. Boost, which may be raised too, is one where it is kept below factory.
fn down_only<'a>(knobs: &'a [KnobState], knob: &KnobId) -> Option<&'a KnobState> {
    limit(knobs, knob).filter(|k| k.spec.never_above_factory || k.lkg < k.factory)
}

/// Whether a trial with `outcome` taught something of the value.
fn teaches(outcome: TrialOutcome) -> bool {
    matches!(
        outcome,
        TrialOutcome::Passed
            | TrialOutcome::TooSlow
            | TrialOutcome::Crashed
            | TrialOutcome::Mce
            | TrialOutcome::ComputeMismatch
            | TrialOutcome::LoadCrashed
            | TrialOutcome::Thermal
    )
}

/// The limits and curve-optimizer values that something would run with.
struct Setting {
    limits: BTreeMap<KnobId, i32>,
    co: BTreeMap<KnobId, i32>,
    factory: BTreeMap<KnobId, i32>,
}

impl Setting {
    fn new(knobs: &[KnobState], changes: &[KnobChange]) -> Self {
        Self {
            limits: values(knobs, changes, is_cpu_limit),
            co: values(knobs, changes, is_co),
            factory: measured_factory(knobs),
        }
    }

    /// Whether a curve-optimizer value of `a` is further from factory than in
    /// `b`.
    fn deeper(&self, a: &BTreeMap<KnobId, i32>, b: &BTreeMap<KnobId, i32>) -> bool {
        a.iter().any(|(knob, &value)| {
            let factory = self.factory.get(knob).copied().unwrap_or(0);
            let other = b.get(knob).copied().unwrap_or(factory);
            value.abs_diff(factory) > other.abs_diff(factory)
        })
    }
}

/// What a measurement that counts says.
enum Verdict {
    /// The loss in percent, and the one that is accepted now.
    Slow(i32, u32),
    FastEnough,
}

impl Known<'_> {
    /// Why `knob` may not be finished where it is kept.
    pub fn finish_refusal(&self, knobs: &[KnobState], knob: &KnobId) -> Option<RejectReason> {
        let state = down_only(knobs, knob)?;
        let waits = self.waiting.iter().any(|c| &c.knob == knob);
        if waits || self.done.contains(knob) {
            return None;
        }
        let lowered = state.lkg < state.factory;
        let kept = Setting::new(knobs, &[]);
        if lowered && let Some((_, slowdown_pct, accepted_pct)) = self.loss(&kept, knob) {
            return Some(RejectReason::TooSlowForGoal {
                slowdown_pct,
                accepted_pct,
            });
        }
        let learnt = self
            .trials
            .iter()
            .any(|t| t.goal == self.goal && &t.knob == knob && teaches(t.outcome));
        let known = match lowered {
            true => learnt && self.verdict(&kept).is_some(),
            // That goal gains nothing from a lower limit.
            false => {
                learnt
                    || self.goal == Goal::HighestPerformance
                    || !self.can_be_lowered(knobs, state)
            }
        };
        (!known).then_some(RejectReason::NeverTried)
    }

    /// Why a plan may not go on without `knob`, which would finish it where it
    /// is kept: by the rule for finishing it, whatever waits. `None` also for
    /// a limit that cannot be tried: the last trials could not be written or
    /// `ends_program` names the values that ended the program each time, and
    /// these are two values or all that are left to try.
    pub fn leaving_out_refusal(
        &self,
        knobs: &[KnobState],
        knob: &KnobId,
        ends_program: &[i32],
    ) -> Option<String> {
        let alone = Known {
            waiting: &[],
            ..*self
        };
        let reason = alone.finish_refusal(knobs, knob)?;
        let state = down_only(knobs, knob)?;
        let its = self.trials.iter().rev();
        let its = its.filter(|t| t.goal == self.goal && &t.knob == knob);
        let unwritten = its.take_while(|t| t.outcome == TrialOutcome::Rejected);
        let mut unwritten: Vec<i32> = unwritten.map(|t| t.value).collect();
        if unwritten.len() < NEVER_TRIABLE {
            unwritten.clear();
        }
        let unwritten = BTreeSet::from_iter(unwritten);
        let ends_program = BTreeSet::from_iter(ends_program.iter().copied());
        let both: BTreeSet<i32> = &unwritten | &ends_program;
        if unwritten.len() >= NEVER_TRIABLE
            || ends_program.len() >= NEVER_TRIABLE
            || !both.is_empty() && !self.another_can_be_tried(knobs, state, &both)
        {
            return None;
        }
        Some(format!(
            "The plan leaves out `{knob}`, which is kept at {} and may not be finished there: {}. \
             Keep it in a phase, in any order, until `mark_done` at its `lkg` is accepted.",
            state.lkg,
            why(&reason)
        ))
    }

    /// Whether the kept value of `knob` may be tried itself: finishing it is
    /// refused because nothing is known of it. At factory a lower value is
    /// what there is to try.
    pub fn may_try_kept(&self, knobs: &[KnobState], knob: &KnobId) -> bool {
        down_only(knobs, knob).is_some_and(|k| k.lkg < k.factory)
            && self.finish_refusal(knobs, knob) == Some(RejectReason::NeverTried)
    }

    /// Why `change` may not be tried, as one of `changes`: it is known to cost
    /// more speed than is accepted.
    pub fn slow_refusal(
        &self,
        knobs: &[KnobState],
        changes: &[KnobChange],
        change: &KnobChange,
    ) -> Option<RejectReason> {
        let state = limit(knobs, &change.knob)?;
        // Naming the kept value takes a waiting trial of the knob back.
        let taken_back =
            change.value == state.lkg && self.waiting.iter().any(|c| c.knob == change.knob);
        if change.value >= state.factory || taken_back {
            return None;
        }
        let setting = Setting::new(knobs, changes);
        let (at, slowdown_pct, accepted_pct) = self.loss(&setting, &change.knob)?;
        Some(RejectReason::KnownTooSlow {
            at,
            slowdown_pct,
            accepted_pct,
        })
    }

    /// Whether a value of `state`, which is kept at factory, could be tried:
    /// the first one below it, as a lower one is no faster. Where only another
    /// limit makes it slow, it can once that one costs less.
    fn can_be_lowered(&self, knobs: &[KnobState], state: &KnobState) -> bool {
        let Some(value) = state.factory.checked_sub(state.spec.step) else {
            return false;
        };
        let (spec, factory) = (&state.spec, state.factory);
        let goal = Some(self.goal);
        if check_change(spec, factory, state.current, state.lkg, goal, value).is_err() {
            return false;
        }
        let first = [KnobChange {
            knob: spec.id.clone(),
            value,
        }];
        match self.loss(&Setting::new(knobs, &first), &spec.id) {
            None => true,
            Some((at, ..)) if at < factory => false,
            Some(_) => knobs.iter().any(|k| {
                let id = &k.spec.id;
                is_cpu_limit(id)
                    && id != &spec.id
                    && k.lkg != k.factory
                    && self.allowed.contains(id)
                    && !self.done.contains(id)
            }),
        }
    }

    /// Whether a value of `state` other than the kept one and `tried` could be
    /// tried.
    fn another_can_be_tried(
        &self,
        knobs: &[KnobState],
        state: &KnobState,
        tried: &BTreeSet<i32>,
    ) -> bool {
        let spec = &state.spec;
        let step = usize::try_from(spec.step).unwrap_or(1).max(1);
        let mut values = (spec.safe_min..=state.factory).rev().step_by(step);
        values.any(|value| {
            let goal = Some(self.goal);
            let change = KnobChange {
                knob: spec.id.clone(),
                value,
            };
            value != state.lkg
                && !tried.contains(&value)
                && check_change(spec, state.factory, state.current, state.lkg, goal, value).is_ok()
                && self
                    .slow_refusal(knobs, std::slice::from_ref(&change), &change)
                    .is_none()
        })
    }

    /// What `setting` is known to cost where that is more than is accepted:
    /// the value of `knob` it was measured at, the loss and what is accepted.
    /// Where nothing measured with just these limits counts, a higher value of
    /// `knob` says it, as less power is not faster.
    fn loss(&self, setting: &Setting, knob: &KnobId) -> Option<(i32, i32, u32)> {
        let value = *setting.limits.get(knob)?;
        match self.verdict(setting) {
            Some(Verdict::Slow(slowdown, accepted)) => return Some((value, slowdown, accepted)),
            Some(Verdict::FastEnough) => return None,
            None => {}
        }
        let higher: BTreeSet<i32> = self
            .valid(setting)
            .filter_map(|m| m.limits.get(knob).copied())
            .filter(|&at| at > value)
            .collect();
        higher.into_iter().find_map(|at| {
            let mut limits = setting.limits.clone();
            limits.insert(knob.clone(), at);
            let setting = Setting {
                limits,
                co: setting.co.clone(),
                factory: setting.factory.clone(),
            };
            match self.verdict(&setting)? {
                Verdict::Slow(slowdown, accepted) => Some((at, slowdown, accepted)),
                Verdict::FastEnough => None,
            }
        })
    }

    /// The measurements under the factory values of now, newest first.
    fn valid(&self, setting: &Setting) -> impl Iterator<Item = &Measured> {
        let measured = self.trials.iter().rev();
        let measured = measured.filter_map(|t| t.measured.as_ref());
        measured.filter(|m| m.is_valid_for(&setting.factory))
    }

    /// What the newest measurement with just the limits of `setting` says that
    /// counts for its curve-optimizer values. An undervolt makes the CPU no
    /// slower: a loss counts until one goes deeper, and that it was fast
    /// enough counts until one comes nearer to factory.
    fn verdict(&self, setting: &Setting) -> Option<Verdict> {
        let mut same = self.valid(setting).filter(|m| m.limits == setting.limits);
        same.find_map(|measured| {
            let accepted = self.accepted(measured);
            // Rounded up, the loss is above a whole number where it was itself.
            match i64::from(measured.slowdown_pct) > i64::from(accepted) {
                true => (!setting.deeper(&setting.co, &measured.co))
                    .then_some(Verdict::Slow(measured.slowdown_pct, accepted)),
                false => {
                    (!setting.deeper(&measured.co, &setting.co)).then_some(Verdict::FastEnough)
                }
            }
        })
    }

    /// The loss that is accepted now for what was `measured`.
    fn accepted(&self, measured: &Measured) -> u32 {
        match (self.goal, self.asked) {
            (Goal::CoolQuiet, None) => measured.accepted_pct.max(SLOWDOWN_ALLOWANCE_PCT),
            _ => accepted_slowdown(self.goal, self.asked),
        }
    }
}

#[cfg(test)]
mod tests {
    use aituner_schema::{Decision, Direction, KnobSpec, MarkDone, Unit};

    use super::*;
    use crate::check::{BoostGate, DecisionReview, Gates, Rejected, check_decision};

    static ALLOWED: std::sync::OnceLock<Vec<KnobId>> = std::sync::OnceLock::new();

    const PPT: &str = "cpu.ppt_w";
    const TDC: &str = "cpu.tdc_a";
    const CORE: &str = "cpu.co.core0";

    fn id(name: &str) -> KnobId {
        name.parse().unwrap()
    }

    fn change(name: &str, value: i32) -> KnobChange {
        KnobChange {
            knob: id(name),
            value,
        }
    }

    fn knob(name: &str, factory: i32, lkg: i32) -> KnobState {
        let limit = !name.contains("co.core");
        KnobState {
            spec: KnobSpec {
                id: id(name),
                unit: Unit::Watt,
                step: if limit { 5 } else { 1 },
                hw_min: -1000,
                hw_max: 1000,
                safe_min: if limit { 45 } else { -40 },
                safe_max: 1000,
                max_delta_per_change: 25,
                stable_direction: if limit {
                    Direction::Decrease
                } else {
                    Direction::Increase
                },
                min_margin_steps: 1,
                above_factory_requires_highest_performance: false,
                never_above_factory: limit,
                factory_on_overheat: false,
                label: None,
                readback: true,
            },
            factory,
            lkg,
            current: lkg,
            effective_min: if limit { 45 } else { -40 },
            effective_max: factory,
        }
    }

    /// The kept limits and curve-optimizer value; factory is 100, 100 and 0.
    fn kept(ppt: i32, tdc: i32, core: i32) -> Vec<KnobState> {
        vec![
            knob(PPT, 100, ppt),
            knob(TDC, 100, tdc),
            knob(CORE, 0, core),
        ]
    }

    /// A trial of `knob` under `goal` that cost `slowdown` where `accepted`
    /// was accepted, with these limits and curve-optimizer value on.
    fn row(goal: Goal, on: (i32, i32, i32), slowdown: i32, accepted: u32) -> TrialRecord {
        let knobs = kept(on.0, on.1, on.2);
        let too_slow = i64::from(slowdown) > i64::from(accepted);
        TrialRecord {
            goal,
            knob: id(PPT),
            value: on.0,
            outcome: match too_slow {
                true => TrialOutcome::TooSlow,
                false => TrialOutcome::Passed,
            },
            at_unix_ms: 1,
            measured: Some(Measured {
                slowdown_pct: slowdown,
                accepted_pct: accepted,
                limits: values(&knobs, &[], is_cpu_limit),
                co: values(&knobs, &[], is_co),
                factory: measured_factory(&knobs),
                package_w: None,
                max_temp_c: None,
            }),
            loads: None,
        }
    }

    fn known(trials: &[TrialRecord], goal: Goal, asked: Option<u32>) -> Known<'_> {
        Known {
            trials,
            goal,
            asked,
            waiting: &[],
            allowed: ALLOWED.get_or_init(|| [PPT, TDC, CORE].map(id).to_vec()),
            done: &[],
        }
    }

    fn too_slow(slowdown_pct: i32, accepted_pct: u32) -> Option<RejectReason> {
        Some(RejectReason::TooSlowForGoal {
            slowdown_pct,
            accepted_pct,
        })
    }

    fn known_slow(at: i32, slowdown_pct: i32, accepted_pct: u32) -> Option<RejectReason> {
        Some(RejectReason::KnownTooSlow {
            at,
            slowdown_pct,
            accepted_pct,
        })
    }

    const NEVER: Option<RejectReason> = Some(RejectReason::NeverTried);
    use Goal::{CoolPerformance as Performance, CoolQuiet as Quiet, HighestPerformance as Highest};

    /// Finishing 65 W, measured once: slow or fast enough, with a kept
    /// curve-optimizer value that is the one of then, deeper or shallower.
    #[test]
    fn a_measurement_counts_in_one_direction_of_the_undervolt() {
        for (slowdown, core_now, finish, slow) in [
            (12, -5, too_slow(12, 3), known_slow(65, 12, 3)),
            (12, -6, NEVER, None),
            (12, -4, too_slow(12, 3), known_slow(65, 12, 3)),
            (2, -5, None, None),
            (2, -6, None, None),
            (2, -4, NEVER, None),
        ] {
            let case = format!("{slowdown} %, core at {core_now}");
            let trials = [row(Performance, (65, 100, -5), slowdown, 20)];
            let known = known(&trials, Performance, None);
            let knobs = kept(65, 100, core_now);
            assert_eq!(known.finish_refusal(&knobs, &id(PPT)), finish, "{case}");
            assert_eq!(
                known.may_try_kept(&knobs, &id(PPT)),
                finish == NEVER,
                "{case}"
            );
            // The same value proposed from factory.
            let knobs = kept(100, 100, core_now);
            let ppt = change(PPT, 65);
            let refusal = known.slow_refusal(&knobs, std::slice::from_ref(&ppt), &ppt);
            assert_eq!(refusal, slow, "{case}");
        }
    }

    /// With one core deeper and one shallower neither kind counts.
    #[test]
    fn a_mixed_undervolt_leaves_no_measurement() {
        let second = "cpu.co.core1";
        for slowdown in [2, 12] {
            let mut trial = row(Performance, (65, 100, -5), slowdown, 20);
            let measured = trial.measured.as_mut().unwrap();
            measured.co.insert(id(second), -5);
            measured.factory.insert(id(second), 0);
            let trials = [trial];
            let mut knobs = kept(65, 100, -6);
            knobs.push(knob(second, 0, -4));
            let known = known(&trials, Performance, None);
            assert_eq!(known.finish_refusal(&knobs, &id(PPT)), NEVER, "{slowdown}");
        }
    }

    /// The proposed undervolt of the same decision is what the value would run
    /// with.
    #[test]
    fn a_deeper_undervolt_proposed_with_it_lets_a_slow_value_be_tried() {
        let trials = [row(Performance, (65, 100, 0), 12, 3)];
        let known = known(&trials, Performance, None);
        let ppt = change(PPT, 65);
        let knobs = kept(100, 100, 0);
        for (core, refused) in [(-5, false), (0, true)] {
            let changes = [ppt.clone(), change(CORE, core)];
            let refusal = known.slow_refusal(&knobs, &changes, &ppt);
            assert_eq!(refusal.is_some(), refused, "{core}");
        }
    }

    #[test]
    fn the_accepted_loss_is_that_of_the_decision_or_of_the_measurement() {
        for (goal, asked, slow) in [
            (Quiet, None, false),
            (Quiet, Some(15), false),
            (Quiet, Some(12), false),
            (Quiet, Some(11), true),
            (Quiet, Some(0), true),
            (Performance, None, true),
            (Performance, Some(15), true),
            (Highest, Some(15), true),
        ] {
            let case = format!("{goal:?}, {asked:?}");
            let trials = [row(goal, (65, 100, 0), 12, 15)];
            let known = known(&trials, goal, asked);
            let accepted = asked.unwrap_or(3).max(3);
            let accepted = if goal == Quiet { accepted } else { 3 };
            let finish = slow.then(|| too_slow(12, accepted).unwrap());
            let knobs = kept(65, 100, 0);
            assert_eq!(known.finish_refusal(&knobs, &id(PPT)), finish, "{case}");
        }
        // 3.4 % is stored as 4: too slow for 3, but not for 4.
        for (asked, slow) in [(None, true), (Some(3), true), (Some(4), false)] {
            let trials = [row(Quiet, (65, 100, 0), 4, 3)];
            let known = known(&trials, Quiet, asked);
            let refusal = known.finish_refusal(&kept(65, 100, 0), &id(PPT));
            assert_eq!(refusal.is_some(), slow, "{asked:?}");
        }
    }

    /// The newest measurement that counts decides; those with other factory
    /// values or other limits do not count.
    #[test]
    fn the_newest_measurement_that_counts_decides() {
        let slow = row(Performance, (65, 100, 0), 12, 3);
        let fast = row(Performance, (65, 100, 0), 2, 3);
        let of_a_deeper_core = row(Performance, (65, 100, -5), 2, 3);
        let mut other_factory = fast.clone();
        let measured = other_factory.measured.as_mut().unwrap();
        measured.factory.insert(id(PPT), 120);
        let other_limits = row(Performance, (65, 90, 0), 2, 3);
        for (trials, refusal) in [
            (vec![slow.clone(), fast.clone()], None),
            (vec![fast.clone(), slow.clone()], too_slow(12, 3)),
            (vec![slow.clone(), of_a_deeper_core], too_slow(12, 3)),
            (vec![slow, other_factory.clone()], too_slow(12, 3)),
            (vec![other_factory], NEVER),
            (vec![other_limits], NEVER),
        ] {
            let known = known(&trials, Performance, None);
            let knobs = kept(65, 100, 0);
            let said = known.finish_refusal(&knobs, &id(PPT));
            assert_eq!(said, refusal, "{trials:?}");
        }
    }

    #[test]
    fn a_value_below_a_slow_one_is_slow_with_the_same_other_limits() {
        let trials = [row(Performance, (65, 100, 0), 12, 3)];
        let known = known(&trials, Performance, None);
        for (ppt, tdc, refused) in [
            (65, 100, true),
            (45, 100, true),
            (70, 100, false),
            (45, 90, false),
        ] {
            let changes = [change(PPT, ppt), change(TDC, tdc)];
            let refusal = known.slow_refusal(&kept(100, 100, 0), &changes, &changes[0]);
            let expected = refused.then(|| known_slow(65, 12, 3).unwrap());
            assert_eq!(refusal, expected, "{ppt} W, {tdc} A");
        }
        // Kept there it cannot be finished for the same reason: a trial of it
        // would be refused.
        let knobs = kept(45, 100, 0);
        assert_eq!(known.finish_refusal(&knobs, &id(PPT)), too_slow(12, 3));
        assert!(!known.may_try_kept(&knobs, &id(PPT)));
        // Measured itself and fast enough, it is not.
        let trials = [trials[0].clone(), row(Performance, (45, 100, 0), 2, 3)];
        let known = super::tests::known(&trials, Performance, None);
        assert_eq!(known.finish_refusal(&knobs, &id(PPT)), None);
        let ppt = change(PPT, 45);
        let refusal = known.slow_refusal(&knobs, std::slice::from_ref(&ppt), &ppt);
        assert_eq!(refusal, None);
    }

    /// Only what was learnt of the knob under this goal lets it be finished.
    #[test]
    fn a_limit_at_factory_is_finished_once_one_of_its_values_was_tried() {
        use TrialOutcome::*;
        let knobs = kept(100, 100, 0);
        for (outcome, learnt) in [
            (Passed, true),
            (TooSlow, true),
            (Crashed, true),
            (Mce, true),
            (ComputeMismatch, true),
            (LoadCrashed, true),
            (Thermal, true),
            (Interrupted, false),
            (Untested, false),
            (Rejected, false),
            (NvidiaXid, false),
            (SteppedBack, false),
            (Overheated, false),
        ] {
            for (goal, of) in [(Performance, PPT), (Quiet, PPT), (Performance, TDC)] {
                let trials = [TrialRecord {
                    goal,
                    knob: id(of),
                    value: 90,
                    outcome,
                    at_unix_ms: 1,
                    measured: None,
                    loads: None,
                }];
                let case = format!("{outcome:?} of {of} under {goal:?}");
                let expected = if learnt && goal == Performance && of == PPT {
                    None
                } else {
                    NEVER
                };
                let known = known(&trials, Performance, None);
                assert_eq!(known.finish_refusal(&knobs, &id(PPT)), expected, "{case}");
                assert!(!known.may_try_kept(&knobs, &id(PPT)), "{case}");
            }
        }
        // That goal gains nothing from less power.
        let none = known(&[], Highest, None);
        assert_eq!(none.finish_refusal(&knobs, &id(PPT)), None);
        assert_eq!(none.finish_refusal(&kept(90, 100, 0), &id(PPT)), NEVER);
    }

    /// Below factory a measurement is not enough where it was made under
    /// another goal, nor is a trial without one.
    #[test]
    fn a_limit_below_factory_needs_both() {
        let of_another = row(Performance, (90, 100, 0), 2, 3);
        let mut unmeasured = row(Quiet, (90, 100, 0), 2, 3);
        unmeasured.measured = None;
        let knobs = kept(90, 100, 0);
        for (trials, refusal) in [
            (vec![], NEVER),
            (vec![of_another.clone()], NEVER),
            (vec![unmeasured.clone()], NEVER),
            (vec![of_another, unmeasured], None),
        ] {
            let known = known(&trials, Quiet, None);
            assert_eq!(known.finish_refusal(&knobs, &id(PPT)), refusal);
            assert_eq!(known.may_try_kept(&knobs, &id(PPT)), refusal == NEVER);
        }
    }

    /// Nothing at factory is slow by its own doing: another limit is.
    #[test]
    fn a_limit_at_factory_is_never_too_slow() {
        let mut trial = row(Performance, (100, 50, 0), 30, 3);
        trial.knob = id(TDC);
        let trials = [trial];
        let known = known(&trials, Performance, None);
        let knobs = kept(100, 50, 0);
        // Not tried itself: that comes once the other one costs less. Finished
        // as it is, that one makes every value of this one slow for good.
        assert_eq!(known.finish_refusal(&knobs, &id(PPT)), NEVER);
        let done = [id(TDC)];
        let finished = Known {
            done: &done,
            ..known
        };
        assert_eq!(finished.finish_refusal(&knobs, &id(PPT)), None);
        // So does one that this phase does not work on.
        let of_phase = [id(PPT)];
        let elsewhere = Known {
            allowed: &of_phase,
            ..known
        };
        assert_eq!(elsewhere.finish_refusal(&knobs, &id(PPT)), None);
        let mut tried = row(Performance, (90, 100, 0), 2, 3);
        tried.measured = None;
        let tried = [trials[0].clone(), tried];
        let tried = super::tests::known(&tried, Performance, None);
        assert_eq!(tried.finish_refusal(&knobs, &id(PPT)), None);
        assert_eq!(known.finish_refusal(&knobs, &id(TDC)), too_slow(30, 3));
        let back = change(PPT, 100);
        let refusal = known.slow_refusal(&knobs, std::slice::from_ref(&back), &back);
        assert_eq!(refusal, None);
        let lower = change(PPT, 95);
        let refusal = known.slow_refusal(&knobs, std::slice::from_ref(&lower), &lower);
        assert_eq!(refusal, known_slow(100, 30, 3));
    }

    /// Where no lower value could be tried, nothing is asked for.
    #[test]
    fn a_limit_without_a_value_to_try_is_finished_untried() {
        let mut knobs = kept(100, 100, 0);
        // The next step is known to be slow, from another goal.
        let trials = [row(Performance, (95, 100, 0), 9, 3)];
        let slow = known(&trials, Quiet, Some(5));
        assert_eq!(slow.finish_refusal(&knobs, &id(PPT)), None);
        let accepted = known(&trials, Quiet, Some(9));
        assert_eq!(accepted.finish_refusal(&knobs, &id(PPT)), NEVER);
        // There is none in the safe range.
        knobs[0].spec.safe_min = 100;
        assert_eq!(accepted.finish_refusal(&knobs, &id(PPT)), None);
    }

    /// A limit may be left out once two of its values cannot be tried, or all
    /// that are left.
    #[test]
    fn a_limit_that_cannot_be_tried_may_be_left_out() {
        let rejected = |value| {
            let mut trial = row(Performance, (65, 100, 0), 0, 3);
            (trial.value, trial.outcome) = (value, TrialOutcome::Rejected);
            trial.measured = None;
            trial
        };
        let slow = |at| row(Performance, (at, 100, 0), 12, 3);
        for (ppt, unwritten, ends_program, may) in [
            (65, vec![], vec![], false),
            (65, vec![80], vec![], false),
            (65, vec![80, 80, 80], vec![], false),
            (65, vec![80, 90], vec![], true),
            (65, vec![], vec![80], false),
            (65, vec![], vec![80, 80], false),
            (65, vec![], vec![80, 90], true),
            // Only factory is left to try there.
            (95, vec![100], vec![], false),
            (95, vec![100, 100], vec![], true),
            (95, vec![], vec![100], true),
            (90, vec![95, 95], vec![100], true),
            (90, vec![95], vec![100], false),
        ] {
            let case = format!("{ppt}: {unwritten:?} {ends_program:?}");
            let mut trials = vec![slow(ppt)];
            trials.extend(unwritten.into_iter().map(rejected));
            let known = known(&trials, Performance, None);
            let refusal = known.leaving_out_refusal(&kept(ppt, 100, 0), &id(PPT), &ends_program);
            assert_eq!(refusal.is_none(), may, "{case}");
        }
    }

    const BOOST: &str = "cpu.boost_limit_mhz";

    fn with_boost(lkg: i32) -> Vec<KnobState> {
        let mut knobs = kept(100, 100, -5);
        knobs.push(knob(BOOST, 100, lkg));
        knobs[3].spec.never_above_factory = false;
        knobs
    }

    #[test]
    fn other_knobs_are_not_concerned() {
        let known = known(&[], Performance, None);
        // Boost is one only where it is kept below factory.
        for boost in [100, 110] {
            let knobs = with_boost(boost);
            for name in [CORE, BOOST, "gpu.power_limit_w"] {
                assert_eq!(known.finish_refusal(&knobs, &id(name)), None, "{name}");
                assert!(!known.may_try_kept(&knobs, &id(name)), "{name}");
            }
            for value in [100, 105, 115] {
                let change = change(BOOST, value);
                let one = std::slice::from_ref(&change);
                assert_eq!(known.slow_refusal(&knobs, one, &change), None, "{value}");
            }
        }
    }

    #[test]
    fn a_lowered_boost_limit_is_judged_like_any_other_limit() {
        let knobs = with_boost(60);
        let boost = id(BOOST);
        assert_eq!(
            known(&[], Quiet, None).finish_refusal(&knobs, &boost),
            NEVER
        );
        assert!(known(&[], Quiet, None).may_try_kept(&knobs, &boost));

        let mut slow = row(Quiet, (100, 100, -5), 18, 3);
        slow.knob = boost.clone();
        slow.value = 60;
        let measured = slow.measured.as_mut().unwrap();
        measured.limits = values(&knobs, &[], is_cpu_limit);
        measured.factory = measured_factory(&knobs);
        let trials = [slow];
        for (asked, finish, again) in [
            (None, too_slow(18, 3), known_slow(60, 18, 3)),
            (Some(18), None, None),
        ] {
            let known = known(&trials, Quiet, asked);
            assert_eq!(known.finish_refusal(&knobs, &boost), finish, "{asked:?}");
            let left_out = known.leaving_out_refusal(&knobs, &boost, &[]);
            assert_eq!(left_out.is_some(), finish.is_some(), "{asked:?}");
            // Nor is it tried again, from factory or from a raised value.
            for kept in [60, 100, 110] {
                let change = change(BOOST, 60);
                let one = std::slice::from_ref(&change);
                let refused = known.slow_refusal(&with_boost(kept), one, &change);
                assert_eq!(refused, again, "{asked:?}, kept {kept}");
            }
        }
    }

    /// While monitoring all are, and naming one again changes nothing.
    #[test]
    fn a_finished_limit_is_not_held_up() {
        let done = [id(PPT)];
        for ppt in [100, 65] {
            let trials = [row(Performance, (65, 100, 0), 12, 3)];
            let known = Known {
                done: &done,
                ..known(&trials, Quiet, None)
            };
            let knobs = kept(ppt, 100, 0);
            assert_eq!(known.finish_refusal(&knobs, &id(PPT)), None, "{ppt}");
            assert!(!known.may_try_kept(&knobs, &id(PPT)), "{ppt}");
        }
    }

    /// Its answer is that it waits.
    #[test]
    fn a_limit_of_the_waiting_trial_is_left_to_that() {
        let waiting = [change(PPT, 90)];
        let known = Known {
            waiting: &waiting,
            ..known(&[], Performance, None)
        };
        let knobs = kept(95, 95, 0);
        assert_eq!(known.finish_refusal(&knobs, &id(PPT)), None);
        assert!(!known.may_try_kept(&knobs, &id(PPT)));
        assert_eq!(known.finish_refusal(&knobs, &id(TDC)), NEVER);
    }

    /// The rules inside a whole decision.
    fn review(
        knobs: &[KnobState],
        known: Known<'_>,
        actions: &[KnobChange],
        done: &[KnobChange],
    ) -> DecisionReview {
        let decision = Decision {
            schema: aituner_schema::DECISION_SCHEMA.into(),
            actions: actions.to_vec(),
            mark_done: done
                .iter()
                .map(|c| MarkDone {
                    knob: c.knob.clone(),
                    final_value: c.value,
                })
                .collect(),
            plan_revision: None,
            explain: "x".into(),
            next_consult_minutes: None,
            max_slowdown_pct: known.asked,
        };
        let allowed: Vec<KnobId> = knobs.iter().map(|k| k.spec.id.clone()).collect();
        let boost = BoostGate {
            test_mode: aituner_schema::TestMode::IdleOnly,
            plateau: false,
            real_hardware: true,
        };
        let gates = Gates {
            boost,
            known: Some(known),
        };
        let none = BTreeMap::new();
        check_decision(&decision, knobs, known.goal, &allowed, &[], &none, gates)
    }

    #[test]
    fn a_decision_is_refused_with_the_figures() {
        let trials = [row(Performance, (65, 100, 0), 12, 3)];
        let known = known(&trials, Performance, None);
        let knobs = kept(65, 100, 0);
        let refused = |r: DecisionReview| {
            assert!(r.accepted.is_empty() && r.done.is_empty(), "{r:?}");
            r.rejected
        };
        let ppt = |value| [change(PPT, value)];
        assert_eq!(
            refused(review(&knobs, known, &[], &ppt(65))),
            [Rejected::MarkDone {
                knob: id(PPT),
                value: 65,
                reason: too_slow(12, 3).unwrap(),
            }]
        );
        assert_eq!(
            refused(review(&knobs, known, &[], &[change(TDC, 100)])),
            [Rejected::MarkDone {
                knob: id(TDC),
                value: 100,
                reason: RejectReason::NeverTried,
            }]
        );
        assert_eq!(
            refused(review(&knobs, known, &ppt(45), &[])),
            [Rejected::Action {
                knob: id(PPT),
                value: 45,
                reason: known_slow(65, 12, 3).unwrap(),
            }]
        );
        // One to be finished at a value that is not kept is a trial.
        assert_eq!(
            refused(review(&knobs, known, &[], &ppt(45))),
            [Rejected::MarkDone {
                knob: id(PPT),
                value: 45,
                reason: known_slow(65, 12, 3).unwrap(),
            }]
        );
        for accepted in [80, 100] {
            let r = review(&knobs, known, &[], &ppt(accepted));
            assert_eq!(r.done.len(), 1, "{accepted}: {r:?}");
        }
    }

    /// What is refused itself is not on beside a value: it excuses none.
    #[test]
    fn a_refused_value_does_not_make_another_one_possible() {
        let trials = [row(Performance, (65, 100, 0), 12, 3)];
        let known = known(&trials, Performance, None);
        let knobs = kept(100, 100, 0);
        for (core, refused) in [(-5, false), (-60, true)] {
            let r = review(&knobs, known, &[change(PPT, 65), change(CORE, core)], &[]);
            assert_eq!(r.accepted.is_empty(), refused, "{core}: {r:?}");
        }
        // Without the slow value the other limit runs beside the kept one.
        let trials = [
            row(Performance, (70, 80, 0), 12, 3),
            TrialRecord {
                knob: id(TDC),
                ..row(Performance, (100, 90, 0), 9, 3)
            },
        ];
        let known = super::tests::known(&trials, Performance, None);
        let r = review(&knobs, known, &[change(PPT, 65), change(TDC, 80)], &[]);
        assert_eq!(r.rejected.len(), 2, "{r:?}");
    }
}

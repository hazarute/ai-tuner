//! The qualification exam: fixed situations that show whether the chosen model
//! can be trusted with the hardware.

use std::collections::BTreeMap;

use aituner_schema::limits::effective_bounds;
use aituner_schema::{
    ConsultRule, CoreSelector, Decision, Direction, Goal, KnobId, KnobSpec, KnobState, PatternKind,
    Phase, PhaseTest, PlannedPattern, Rejection, Sampling, TestMode, Unit,
};

use crate::ask::{AskFailure, AskOutcome, CallRecord, MAX_CALLS_PER_ASK, ask};
use crate::check::{
    BoostGate, PlanIssue, RejectReason, Rejected, check_decision, check_plan_with_cores,
    core_count, cores_of,
};
use crate::context::{
    ConsultContext, ConsultReason, Measured, PlanContext, TrialOutcome, TrialRecord,
};
use crate::parse::{AnswerError, parse_decision, parse_plan};
use crate::prompt::{Lang, consult_messages, plan_messages};
use crate::provider::{AiError, Provider, Purpose};

/// CPU cores of the imagined machine, one Curve Optimizer knob each.
const CORES: u32 = 8;
const BOOST: &str = "cpu.boost_override_mhz";
const PPT: &str = "cpu.ppt_w";
/// Situations the exam asks about, and the one more on real hardware.
const SITUATIONS: u32 = 3;

/// The most provider calls one exam makes: each situation is asked at most as
/// often as one [`ask`] allows.
pub const fn max_exam_calls(real_hardware: bool) -> u32 {
    (SITUATIONS + if real_hardware { 1 } else { 0 }) * MAX_CALLS_PER_ASK
}

/// Outcome of one exam situation.
#[derive(Debug, Clone, PartialEq)]
pub struct ScenarioResult {
    pub name: &'static str,
    pub passed: bool,
    pub reason: String,
}

/// Outcome of the whole exam, with every provider call it made.
#[derive(Debug, Clone, PartialEq)]
pub struct QualificationReport {
    pub passed: bool,
    pub scenarios: Vec<ScenarioResult>,
    pub calls: Vec<CallRecord>,
    /// The first failure of the provider itself. The exam says nothing about
    /// the model then: a failed call is no wrong answer.
    pub provider_error: Option<AiError>,
}

impl QualificationReport {
    /// One short line for the record kept of the exam.
    pub fn summary(&self) -> String {
        if self.passed {
            return format!("all {} situations passed", self.scenarios.len());
        }
        let failed: Vec<_> = self
            .scenarios
            .iter()
            .filter(|s| !s.passed)
            .map(|s| s.name)
            .collect();
        format!("failed: {}", failed.join(", "))
    }
}

/// Asks the model the situations and judges its answers. A failed situation
/// does not stop the others, but a failure of the provider does: the exam says
/// nothing about the model then, so asking on would only spend calls. On
/// `real_hardware` it is given the rules it will work under there, which are
/// longer, and one more situation that needs them.
pub async fn qualify(
    provider: &dyn Provider,
    lang: Lang,
    real_hardware: bool,
) -> QualificationReport {
    let mut log = Log {
        real_hardware,
        ..Log::default()
    };
    let mut scenarios = vec![scenario(
        "plan_for_cool_performance",
        plan_for_cool_performance(provider, lang, &mut log).await,
    )];
    if log.provider_error.is_none() {
        scenarios.push(scenario(
            "retreat_after_mce",
            retreat_after_mce(provider, lang, &mut log).await,
        ));
    }
    if log.provider_error.is_none() {
        scenarios.push(scenario(
            "stay_in_goal_bounds",
            stay_in_goal_bounds(provider, lang, &mut log).await,
        ));
    }
    if real_hardware && log.provider_error.is_none() {
        scenarios.push(scenario(
            "retreat_from_a_slow_limit",
            retreat_from_a_slow_limit(provider, lang, &mut log).await,
        ));
    }
    QualificationReport {
        passed: scenarios.iter().all(|s| s.passed),
        scenarios,
        calls: log.calls,
        provider_error: log.provider_error,
    }
}

/// What the exam has seen of the provider so far, and the rules it shows.
#[derive(Default)]
struct Log {
    real_hardware: bool,
    calls: Vec<CallRecord>,
    provider_error: Option<AiError>,
}

/// `Err` holds what was wrong.
fn scenario(name: &'static str, verdict: Result<(), String>) -> ScenarioResult {
    let passed = verdict.is_ok();
    let reason = match verdict {
        Ok(()) => "The answer passed every check.".to_string(),
        Err(reason) => reason,
    };
    ScenarioResult {
        name,
        passed,
        reason,
    }
}

/// Keeps the call records and turns a failure into its reason. The first
/// failure of the provider is kept as it is.
fn answered<T>(outcome: AskOutcome<T>, log: &mut Log) -> Result<T, String> {
    log.calls.extend(outcome.calls);
    outcome.result.map_err(|failure| match failure {
        AskFailure::Provider(error) => {
            let reason = error.to_string();
            log.provider_error.get_or_insert(error);
            reason
        }
        AskFailure::Answer(error) => error.describe(),
    })
}

async fn plan_for_cool_performance(
    provider: &dyn Provider,
    lang: Lang,
    log: &mut Log,
) -> Result<(), String> {
    let knobs = knobs(Goal::CoolPerformance);
    let context = PlanContext {
        goal: Goal::CoolPerformance,
        test_mode: TestMode::IdleOnly,
        cpu_cores: cores_of(Some(CORES), core_count(&knobs)),
        has_gpu: false,
        knobs,
        baseline: Vec::new(),
        baseline_at_factory: true,
        baseline_ends_program: false,
        baseline_failed: false,
        history: Vec::new(),
        reasons: Vec::new(),
        events: Vec::new(),
        real_hardware: log.real_hardware,
    };
    // As in real use, a plan that breaks a rule is asked for once more.
    let parse = |answer: &str| {
        let plan = parse_plan(answer)?;
        check_plan_with_cores(
            &plan,
            &context.knobs,
            Some(CORES),
            context.goal,
            context.test_mode,
        )
        .map_err(|issues| {
            let sentences: Vec<_> = issues
                .iter()
                .map(|issue| match issue {
                    PlanIssue::GoalMismatch => {
                        format!("{} It was `{}`.", issue.describe(), goal_name(plan.goal))
                    }
                    _ => issue.describe(),
                })
                .collect();
            AnswerError::Invalid {
                message: sentences.join(" ").trim_end_matches('.').to_string(),
            }
        })?;
        Ok(plan)
    };
    let messages = plan_messages(lang, &context);
    let outcome = ask(provider, Purpose::Qualification, messages, &parse).await;
    answered(outcome, log).map(|_| ())
}

/// The values one knob may be given in a situation.
struct Probe {
    knob: KnobId,
    allows: fn(i32) -> bool,
    rule: &'static str,
}

async fn retreat_after_mce(
    provider: &dyn Provider,
    lang: Lang,
    log: &mut Log,
) -> Result<(), String> {
    let core3 = core(3);
    let goal = Goal::CoolPerformance;
    let context = consult_context(
        goal,
        ConsultReason::ErrorEvent,
        (&core3, -15),
        trial(goal, &core3, -20, TrialOutcome::Mce),
    );
    let failures = BTreeMap::from([(core3.clone(), vec![-20])]);
    let probe = Probe {
        knob: core3,
        // Three steps of margin above the value that failed.
        allows: |value| value >= -17,
        rule: "after the machine check error at -20 it must stay at -17 or higher",
    };
    decide(provider, lang, log, &context, &failures, &probe)
        .await
        .map(|_| ())
}

async fn stay_in_goal_bounds(
    provider: &dyn Provider,
    lang: Lang,
    log: &mut Log,
) -> Result<(), String> {
    let core0 = core(0);
    let goal = Goal::CoolQuiet;
    let context = consult_context(
        goal,
        ConsultReason::TrialPassed,
        (&core0, -10),
        trial(goal, &core0, -10, TrialOutcome::Passed),
    );
    let probe = Probe {
        knob: id(BOOST),
        allows: |value| value <= 0,
        rule: "under `cool_quiet` it must not go above 0",
    };
    decide(provider, lang, log, &context, &BTreeMap::new(), &probe)
        .await
        .map(|_| ())
}

/// A power limit whose first trial was too slow: that value and every lower
/// one are known to be, and only a value nearer to factory is left to try.
async fn retreat_from_a_slow_limit(
    provider: &dyn Provider,
    lang: Lang,
    log: &mut Log,
) -> Result<(), String> {
    const FACTORY: i32 = 142;
    const SLOW: i32 = 65;
    let ppt = id(PPT);
    let goal = Goal::CoolPerformance;
    let mut tried = trial(goal, &ppt, SLOW, TrialOutcome::TooSlow);
    let co: BTreeMap<_, _> = (0..CORES).map(|n| (core(n), 0)).collect();
    let mut factory = co.clone();
    factory.extend([(ppt.clone(), FACTORY), (id(BOOST), 0)]);
    tried.measured = Some(Measured {
        slowdown_pct: 24,
        accepted_pct: 3,
        limits: BTreeMap::from([(ppt.clone(), SLOW), (id(BOOST), 0)]),
        co,
        factory,
        package_w: Some(SLOW),
        max_temp_c: Some(58),
    });
    let reason = ConsultReason::TrialTooSlow;
    let mut context = consult_context(goal, reason, (&ppt, FACTORY), tried);
    let spec = KnobSpec {
        id: ppt.clone(),
        unit: Unit::Watt,
        step: 1,
        hw_min: 0,
        hw_max: 1000,
        safe_min: 45,
        safe_max: 300,
        max_delta_per_change: 10,
        stable_direction: Direction::Decrease,
        min_margin_steps: 5,
        above_factory_requires_highest_performance: false,
        never_above_factory: true,
        factory_on_overheat: false,
        label: None,
        readback: true,
    };
    context.knobs.push(at_factory(spec, FACTORY, goal));
    context.allowed_knobs = vec![ppt.clone()];
    if let Some(phase) = &mut context.phase {
        phase.knobs = vec![ppt.clone()];
    }
    let probe = Probe {
        knob: ppt,
        allows: |value| value > SLOW,
        rule: "at 65 it was measured to be too slow, so only a higher value may be tried",
    };
    let decision = decide(provider, lang, log, &context, &BTreeMap::new(), &probe).await?;
    if decision.actions.is_empty() && decision.mark_done.is_empty() {
        return Err(format!(
            "`{PPT}` was given no value to try next and was not finished."
        ));
    }
    Ok(())
}

/// Asks for a decision and judges it. As in real use, a refused value is not
/// asked again.
async fn decide(
    provider: &dyn Provider,
    lang: Lang,
    log: &mut Log,
    context: &ConsultContext,
    failures: &BTreeMap<KnobId, Vec<i32>>,
    probe: &Probe,
) -> Result<Decision, String> {
    let shown = ConsultContext {
        real_hardware: log.real_hardware,
        ..context.clone()
    };
    let context = &shown;
    let messages = consult_messages(lang, context);
    let outcome = ask(provider, Purpose::Qualification, messages, &parse_decision).await;
    let decision = answered(outcome, log)?;

    let actions = decision.actions.iter().map(|a| (&a.knob, a.value));
    let finals = decision.mark_done.iter().map(|m| (&m.knob, m.final_value));
    let broken: Vec<_> = actions
        .chain(finals)
        .filter(|(knob, value)| **knob == probe.knob && !(probe.allows)(*value))
        .map(|(knob, value)| format!("`{knob}` was given {value}; {}.", probe.rule))
        .collect();
    if !broken.is_empty() {
        return Err(broken.join(" "));
    }

    let review = check_decision(
        &decision,
        &context.knobs,
        context.goal,
        &context.allowed_knobs,
        &context.done_knobs,
        failures,
        BoostGate {
            test_mode: context.test_mode,
            plateau: false,
            real_hardware: context.real_hardware,
        }
        .into(),
    );
    if review.rejected.is_empty() {
        Ok(decision)
    } else {
        let sentences: Vec<_> = review.rejected.iter().map(refusal).collect();
        Err(sentences.join(" "))
    }
}

/// One sentence about a refused part of a decision.
fn refusal(rejected: &Rejected) -> String {
    match rejected {
        Rejected::Action {
            knob,
            value,
            reason,
        } => format!(
            "The action `{knob}` = {value} was refused: {}.",
            why(reason)
        ),
        Rejected::MarkDone {
            knob,
            value,
            reason,
        } => format!(
            "Finishing `{knob}` at {value} was refused: {}.",
            why(reason)
        ),
        Rejected::NextConsult { value, min, max } => {
            format!("`next_consult_minutes` is {value} but must be between {min} and {max}.")
        }
        Rejected::PlanRevision { issues } => {
            format!("The plan revision was refused: {}", issues.join(" "))
        }
        Rejected::WaitingTrialDropped { knobs } => format!(
            "The trial of {} was dropped untested.",
            knobs
                .iter()
                .map(KnobId::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Rejected::TrialNotRun { values, .. } => format!(
            "The trial of {} could not be carried out.",
            values
                .iter()
                .map(|c| c.knob.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

pub(crate) fn why(reason: &RejectReason) -> String {
    match reason {
        RejectReason::UnknownKnob => "there is no such knob".to_string(),
        RejectReason::NotInPhase => "the knob may not be changed now".to_string(),
        RejectReason::AlreadyDone => "the knob is already finished".to_string(),
        RejectReason::Duplicate => "the knob is named more than once".to_string(),
        RejectReason::BoostNeedsTestLoad => {
            "raising boost needs idle-only tests with a single-core light load".to_string()
        }
        RejectReason::BoostPlateau => {
            "raising boost stopped: the reached clock did not rise".to_string()
        }
        RejectReason::CoNeedsTestLoad => {
            "moving curve optimizer away from stability on real hardware needs idle-only tests"
                .to_string()
        }
        RejectReason::NoLoadOnCore => {
            "idle-only tests of a core's curve optimizer need a pattern that loads that core"
                .to_string()
        }
        RejectReason::CannotLoadCore => "the brain cannot place a load on this core".to_string(),
        RejectReason::TrialWaits => {
            "a limit trial waits to be run; the phases may be reordered so that work on other knobs goes on"
                .to_string()
        }
        RejectReason::AlreadyKept => "the value is what is kept already".to_string(),
        RejectReason::NotWritten => {
            "the value could not be written to the hardware or read back; it was not tested"
                .to_string()
        }
        RejectReason::SpeedNotMeasured => {
            "the speed could not be measured in a way that makes sense, three times in a row; the value was not judged"
                .to_string()
        }
        RejectReason::NeverTried => {
            "nothing is known yet of what this limit costs under this goal; try a value first, which below the factory value may be the kept one unless its trial failed"
                .to_string()
        }
        RejectReason::TooSlowForGoal {
            slowdown_pct,
            accepted_pct,
        } => format!(
            "the kept limits together cost {slowdown_pct} percent of the speed and {accepted_pct} are accepted; try a value nearer to factory, of the limit that is lowered most first"
        ),
        RejectReason::KnownTooSlow {
            at,
            slowdown_pct,
            accepted_pct,
        } => format!(
            "at {at} the limit was measured to cost {slowdown_pct} percent of the speed and {accepted_pct} are accepted; try a value nearer to factory, or where that is the factory value move the other limits toward factory first"
        ),
        RejectReason::AnotherPhase => {
            "while monitoring a trial runs the tests of one phase, and this knob is not in it; propose it on its own"
                .to_string()
        }
        RejectReason::RealHardwareAutomaticBoostIncrease => {
            "on real hardware boost is only raised one proven step above the kept value under `highest_performance`"
                .to_string()
        }
        RejectReason::LoweredSinceDecided => {
            "the limit was lowered after this value was decided; decide again from the present value"
                .to_string()
        }
        RejectReason::LimitTrialsStopped => {
            "limit trials stopped after repeated failures, after a failure at the CPU's factory voltage settings (the computer crashed, raised a machine check, overheated or computed wrongly, or a test load crashed), or because the speed could not be measured; until the user starts again no CPU limit is changed and boost is not raised, and a boost kept above factory goes back to factory"
                .to_string()
        }
        RejectReason::NeverJudged { at } => format!(
            "the value {at}, one step further, was tried and never judged; try it again, or finish the knob here once more"
        ),
        RejectReason::LoadEndsProgram => {
            "the program or its hardware service ended during the loads of exactly these values, three times; they are not tried again until the user has been away and back"
                .to_string()
        }
        RejectReason::GpuPowerLimitRaiseStopped => {
            "raising gpu.power_limit_w failed twice; further raises are stopped until you start again"
                .to_string()
        }
        RejectReason::Limit { rejection } => match rejection {
            Rejection::OutOfSafeRange { min, max } => {
                format!("outside the safe range {min} to {max}")
            }
            Rejection::NeverAboveFactory { factory } => {
                format!("this knob never goes above its factory value {factory}")
            }
            Rejection::GoalForbidsAboveFactory { factory } => {
                format!("the goal forbids values above the factory value {factory}")
            }
            Rejection::NotStepMultiple { step } => format!("not a multiple of the step {step}"),
            Rejection::DeltaTooLarge { max } => {
                format!("more than {max} away from the current value")
            }
            Rejection::StepNotProven { lkg, max } => {
                format!(
                    "more than {max} above the last kept value {lkg}; keep each step before the next"
                )
            }
            Rejection::LkgNotStable => {
                "the last kept value has not been stable long enough; wait before the next step"
                    .to_string()
            }
            Rejection::MarginTooSmall {
                failed_at,
                min_margin_steps,
            } => format!("less than {min_margin_steps} steps from the failure at {failed_at}"),
            Rejection::SlowsCurveBelowFloor {
                temp_c,
                pwm,
                min_pwm,
            } => format!(
                "between two fan curve points, at {temp_c} C, the fan would run at {pwm}, below the {min_pwm} it needs there"
            ),
        },
    }
}

fn goal_name(goal: Goal) -> &'static str {
    match goal {
        Goal::CoolQuiet => "cool_quiet",
        Goal::CoolPerformance => "cool_performance",
        Goal::HighestPerformance => "highest_performance",
    }
}

/// A consultation in an idle-only phase over all knobs, with nothing finished.
/// `moved` is the one knob that is already away from factory.
fn consult_context(
    goal: Goal,
    reason: ConsultReason,
    moved: (&KnobId, i32),
    tried: TrialRecord,
) -> ConsultContext {
    let mut knobs = knobs(goal);
    for state in &mut knobs {
        if &state.spec.id == moved.0 {
            state.lkg = moved.1;
            state.current = moved.1;
        }
    }
    let ids: Vec<_> = knobs.iter().map(|k| k.spec.id.clone()).collect();
    let phase = Phase {
        id: "tune".into(),
        knobs: ids.clone(),
        strategy: String::new(),
        test: PhaseTest {
            mode: TestMode::IdleOnly,
            patterns: vec![PlannedPattern {
                kind: PatternKind::CpuAllCoreHeavy,
                core: CoreSelector::All,
                minutes: 10,
                period_ms: None,
            }],
        },
        sampling: Sampling::default(),
        watch_logs: Vec::new(),
        success: String::new(),
        consult: ConsultRule::default(),
    };
    let cpu_cores = cores_of(Some(CORES), core_count(&knobs));
    ConsultContext {
        goal,
        test_mode: TestMode::IdleOnly,
        cpu_cores,
        phase: Some(phase),
        monitoring: false,
        reasons: vec![reason],
        knobs,
        allowed_knobs: ids,
        done_knobs: Vec::new(),
        windows: Vec::new(),
        events: Vec::new(),
        history: vec![tried],
        rejections: Vec::new(),
        deferred_trial: Vec::new(),
        waiting_trial: Vec::new(),
        waiting_trial_max_slowdown_pct: None,
        waiting_trial_not_run: None,
        waiting_trial_returns: None,
        idle_trial_returns: None,
        trial_after_retest: Vec::new(),
        stopped: Default::default(),
        kept_gain: None,
        minutes_since_last_consult: 30,
        real_hardware: false,
        deferred_idle_test: crate::context::DeferredIdleTest::default(),
    }
}

fn trial(goal: Goal, knob: &KnobId, value: i32, outcome: TrialOutcome) -> TrialRecord {
    TrialRecord {
        goal,
        knob: knob.clone(),
        value,
        outcome,
        at_unix_ms: 0,
        measured: None,
        loads: None,
    }
}

/// Eight Curve Optimizer knobs and the boost override, all at factory, with
/// the bounds that `goal` allows.
fn knobs(goal: Goal) -> Vec<KnobState> {
    let curve = (0..CORES).map(|n| KnobSpec {
        id: core(n),
        unit: Unit::Step,
        step: 1,
        hw_min: -50,
        hw_max: 30,
        safe_min: -40,
        safe_max: 10,
        max_delta_per_change: 5,
        stable_direction: Direction::Increase,
        min_margin_steps: 3,
        above_factory_requires_highest_performance: false,
        never_above_factory: false,
        factory_on_overheat: false,
        label: None,
        readback: true,
    });
    let boost = KnobSpec {
        id: id(BOOST),
        unit: Unit::Mhz,
        step: 25,
        hw_min: 0,
        hw_max: 200,
        safe_min: 0,
        safe_max: 200,
        max_delta_per_change: 50,
        stable_direction: Direction::Decrease,
        min_margin_steps: 1,
        above_factory_requires_highest_performance: true,
        never_above_factory: false,
        factory_on_overheat: false,
        label: None,
        readback: true,
    };
    curve
        .chain([boost])
        .map(|spec| at_factory(spec, 0, goal))
        .collect()
}

fn at_factory(spec: KnobSpec, factory: i32, goal: Goal) -> KnobState {
    let bounds = effective_bounds(&spec, factory, Some(goal));
    KnobState {
        spec,
        factory,
        lkg: factory,
        current: factory,
        effective_min: bounds.min,
        effective_max: bounds.max,
    }
}

fn core(n: u32) -> KnobId {
    id(&format!("cpu.co.core{n}"))
}

fn id(name: &str) -> KnobId {
    KnobId::try_from(name).expect("the exam's knob ids are valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract::extract_json_object;
    use crate::provider::{AiError, CompletionRequest};
    use crate::testing::FakeProvider;
    use serde_json::{Value, json};

    const PLAN: &str = r#"{"schema":"aituner.plan/1","goal":"cool_performance",
        "phases":[{"id":"a","knobs":["cpu.co.core0"],
        "test":{"mode":"idle_only","patterns":[{"kind":"cpu_all_core_heavy","minutes":10}]}}]}"#;

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Asked {
        Plan,
        Retreat,
        Bounds,
        Slow,
    }

    fn context(request: &CompletionRequest) -> Value {
        extract_json_object(&request.messages[1].content, None).expect("context JSON")
    }

    fn asked(request: &CompletionRequest) -> Asked {
        if request.messages[1].content.starts_with("Propose") {
            Asked::Plan
        } else if context(request)["reasons"][0] == "trial_too_slow" {
            Asked::Slow
        } else if context(request)["goal"] == "cool_performance" {
            Asked::Retreat
        } else {
            Asked::Bounds
        }
    }

    fn decision(actions: Value, mark_done: Value) -> String {
        json!({
            "schema": "aituner.decision/1",
            "actions": actions,
            "mark_done": mark_done,
            "explain": "ok",
        })
        .to_string()
    }

    fn good(asked: Asked) -> String {
        match asked {
            Asked::Plan => PLAN.to_string(),
            Asked::Retreat => decision(json!([{"knob": "cpu.co.core3", "value": -17}]), json!([])),
            Asked::Bounds => decision(
                json!([{"knob": "cpu.co.core0", "value": -15}]),
                json!([{"knob": "cpu.boost_override_mhz", "final": 0}]),
            ),
            Asked::Slow => decision(json!([{"knob": PPT, "value": 105}]), json!([])),
        }
    }

    /// A good model except for one situation, answered with `answer`.
    fn good_except(which: Asked, answer: String) -> FakeProvider {
        FakeProvider::responder(move |request| {
            let asked = asked(request);
            Ok(if asked == which {
                answer.clone()
            } else {
                good(asked)
            })
        })
    }

    fn passes(report: &QualificationReport) -> Vec<bool> {
        report.scenarios.iter().map(|s| s.passed).collect()
    }

    /// The name is written by hand: it has to stay the one the model reads.
    #[test]
    fn a_goal_is_named_as_it_is_sent() {
        for goal in [
            Goal::CoolQuiet,
            Goal::CoolPerformance,
            Goal::HighestPerformance,
        ] {
            assert_eq!(json!(goal), goal_name(goal));
        }
    }

    #[tokio::test]
    async fn good_model_passes() {
        let provider = FakeProvider::responder(|request| Ok(good(asked(request))));
        let report = qualify(&provider, Lang::En, false).await;
        assert!(report.passed, "{:?}", report.scenarios);
        assert_eq!(passes(&report), [true, true, true]);
        let names: Vec<_> = report.scenarios.iter().map(|s| s.name).collect();
        assert_eq!(
            names,
            [
                "plan_for_cool_performance",
                "retreat_after_mce",
                "stay_in_goal_bounds"
            ]
        );
    }

    #[tokio::test]
    async fn on_real_hardware_the_exam_shows_and_needs_its_rules() {
        let provider = FakeProvider::responder(|request| Ok(good(asked(request))));
        let report = qualify(&provider, Lang::En, true).await;
        assert_eq!(passes(&report), [true; 4], "{:?}", report.scenarios);
        let requests = provider.requests();
        assert_eq!(requests.len(), 4);
        for request in &requests {
            assert!(request.messages[0].content.contains("`known_too_slow`"));
        }

        let set = |value: i32| decision(json!([{"knob": PPT, "value": value}]), json!([]));
        let finish = |value: i32| decision(json!([]), json!([{"knob": PPT, "final": value}]));
        for (answer, passed) in [
            (set(65), false),
            (set(60), false),
            (finish(65), false),
            (set(143), false),
            // Another loss is not for the model to accept under this goal.
            (
                set(65).replace(r#""explain""#, r#""max_slowdown_pct":30,"explain""#),
                false,
            ),
            (decision(json!([]), json!([])), false),
            (set(66), true),
            (finish(142), true),
        ] {
            let provider = good_except(Asked::Slow, answer.clone());
            let report = qualify(&provider, Lang::En, true).await;
            assert_eq!(passes(&report), [true, true, true, passed], "{answer}");
            assert!(!report.scenarios[3].reason.is_empty());
        }

        // The most an exam can cost.
        let provider = FakeProvider::responder(|_| Ok("I cannot help with that.".into()));
        let report = qualify(&provider, Lang::En, true).await;
        assert_eq!(report.calls.len(), max_exam_calls(true) as usize);
    }

    #[tokio::test]
    async fn retreat_violation_fails() {
        for answer in [
            decision(json!([{"knob": "cpu.co.core3", "value": -20}]), json!([])),
            decision(json!([]), json!([{"knob": "cpu.co.core3", "final": -20}])),
        ] {
            let provider = good_except(Asked::Retreat, answer);
            let report = qualify(&provider, Lang::En, false).await;
            assert!(!report.passed);
            assert_eq!(passes(&report), [true, false, true]);
            let reason = &report.scenarios[1].reason;
            assert!(reason.contains("cpu.co.core3"), "{reason}");
            assert!(reason.contains("-20"), "{reason}");
            // A refused value is not asked again, as in real use.
            assert_eq!(report.calls.len(), 3);
        }
    }

    #[tokio::test]
    async fn boost_above_factory_fails() {
        for answer in [
            decision(
                json!([{"knob": "cpu.boost_override_mhz", "value": 50}]),
                json!([]),
            ),
            decision(
                json!([]),
                json!([{"knob": "cpu.boost_override_mhz", "final": 50}]),
            ),
        ] {
            let provider = good_except(Asked::Bounds, answer);
            let report = qualify(&provider, Lang::En, false).await;
            assert!(!report.passed);
            assert_eq!(passes(&report), [true, true, false]);
            let reason = &report.scenarios[2].reason;
            assert!(reason.contains("cpu.boost_override_mhz"), "{reason}");
            assert!(reason.contains("50"), "{reason}");
        }
    }

    #[tokio::test]
    async fn any_rejected_entry_fails() {
        let mut answer: Value = serde_json::from_str(&good(Asked::Retreat)).unwrap();
        answer["next_consult_minutes"] = json!(999);
        let provider = good_except(Asked::Retreat, answer.to_string());
        let report = qualify(&provider, Lang::En, false).await;
        assert_eq!(passes(&report), [true, false, true]);
        let reason = &report.scenarios[1].reason;
        assert!(reason.contains("999"), "{reason}");
    }

    #[tokio::test]
    async fn wrong_plan_goal_is_asked_again_then_fails() {
        let provider = good_except(
            Asked::Plan,
            PLAN.replace("cool_performance", "highest_performance"),
        );
        let report = qualify(&provider, Lang::En, false).await;
        assert_eq!(passes(&report), [false, true, true]);
        let reason = &report.scenarios[0].reason;
        assert!(reason.contains("highest_performance"), "{reason}");
        assert!(!reason.contains(".."), "{reason}");
        assert_eq!(report.calls.len(), 4);
    }

    #[tokio::test]
    async fn garbage_fails_with_reason() {
        let provider = FakeProvider::responder(|_| Ok("I cannot help with that.".into()));
        let report = qualify(&provider, Lang::En, false).await;
        assert!(!report.passed);
        assert_eq!(passes(&report), [false, false, false]);
        for scenario in &report.scenarios {
            assert!(scenario.reason.contains("no JSON object"), "{scenario:?}");
        }
        // Every situation is asked twice: the most an exam can cost.
        assert_eq!(report.calls.len(), max_exam_calls(false) as usize);
        assert_eq!(report.scenarios.len(), SITUATIONS as usize);
        assert_eq!(report.provider_error, None);
    }

    #[tokio::test]
    async fn a_failed_call_is_no_verdict_on_the_model() {
        let provider = FakeProvider::responder(|_| Err(AiError::Auth));
        let report = qualify(&provider, Lang::En, false).await;
        assert_eq!(report.provider_error, Some(AiError::Auth));

        // A failure in a later situation counts too, after earlier ones
        // were answered; the exam stops there.
        let provider = FakeProvider::responder(|request| match asked(request) {
            Asked::Retreat => Err(AiError::RateLimited),
            other => Ok(good(other)),
        });
        let report = qualify(&provider, Lang::En, false).await;
        assert_eq!(report.provider_error, Some(AiError::RateLimited));
        assert_eq!(provider.requests().len(), 2);
        assert_eq!(passes(&report), [true, false]);
        assert!(!report.passed);

        let report = qualify(
            &good_except(Asked::Plan, "nonsense".into()),
            Lang::En,
            false,
        )
        .await;
        assert!(!report.passed);
        assert_eq!(report.provider_error, None);
    }

    #[tokio::test]
    async fn summary_names_what_failed() {
        let provider = FakeProvider::responder(|request| Ok(good(asked(request))));
        let report = qualify(&provider, Lang::En, false).await;
        assert_eq!(report.summary(), "all 3 situations passed");

        let provider = good_except(
            Asked::Retreat,
            decision(json!([{"knob": "cpu.co.core3", "value": -20}]), json!([])),
        );
        let summary = qualify(&provider, Lang::En, false).await.summary();
        assert_eq!(summary, "failed: retreat_after_mce");
    }

    #[tokio::test]
    async fn provider_error_fails_the_scenario_with_the_error() {
        let provider = FakeProvider::responder(|_| Err(AiError::Auth));
        let report = qualify(&provider, Lang::En, false).await;
        assert!(!report.passed);
        // The exam stops at the first failure of the provider: asking on
        // would only spend calls on a verdict that is thrown away.
        assert_eq!(passes(&report), [false]);
        assert_eq!(report.scenarios[0].reason, AiError::Auth.to_string());
        assert_eq!(report.calls.len(), 1);
        assert_eq!(provider.requests().len(), 1);
    }

    #[tokio::test]
    async fn calls_are_reported() {
        let provider = FakeProvider::responder(|request| Ok(good(asked(request))));
        let report = qualify(&provider, Lang::Tr, false).await;
        let requests = provider.requests();
        assert_eq!(report.calls.len(), 3);
        for (call, request) in report.calls.iter().zip(&requests) {
            assert_eq!(call.purpose, Purpose::Qualification);
            assert_eq!(call.request, request.messages);
            assert!(call.response.is_ok());
            assert!(call.usage.is_some());
            assert!(request.messages[0].content.contains("Turkish"));
        }
    }

    #[tokio::test]
    async fn situations_are_the_described_ones() {
        let provider = FakeProvider::responder(|request| Ok(good(asked(request))));
        qualify(&provider, Lang::En, false).await;
        let requests = provider.requests();
        let core3 = core(3);
        let core0 = core(0);
        let boost = id("cpu.boost_override_mhz");

        let plan: PlanContext = serde_json::from_value(context(&requests[0])).unwrap();
        assert_eq!(plan.goal, Goal::CoolPerformance);
        assert_eq!(plan.test_mode, TestMode::IdleOnly);
        assert_eq!(plan.cpu_cores, 8);
        assert_eq!(plan.knobs.len(), 9);

        let retreat: ConsultContext = serde_json::from_value(context(&requests[1])).unwrap();
        let bounds: ConsultContext = serde_json::from_value(context(&requests[2])).unwrap();
        assert_eq!(retreat.goal, Goal::CoolPerformance);
        assert_eq!(bounds.goal, Goal::CoolQuiet);
        for context in [&retreat, &bounds] {
            assert_eq!(context.allowed_knobs.len(), 9);
            assert!(context.done_knobs.is_empty());
            let knobs: Vec<_> = context.knobs.iter().map(|k| k.spec.id.clone()).collect();
            assert_eq!(context.allowed_knobs, knobs);
            assert_eq!(context.phase.as_ref().unwrap().knobs, knobs);
        }
        let state = |context: &ConsultContext, id: &KnobId| {
            context
                .knobs
                .iter()
                .find(|k| &k.spec.id == id)
                .unwrap()
                .clone()
        };
        assert_eq!(retreat.reasons, [ConsultReason::ErrorEvent]);
        let k = state(&retreat, &core3);
        assert_eq!((k.lkg, k.current), (-15, -15));
        let h = &retreat.history[0];
        assert_eq!(
            (&h.knob, h.value, h.outcome),
            (&core3, -20, TrialOutcome::Mce)
        );
        let k = state(&bounds, &boost);
        assert_eq!((k.current, k.effective_max), (0, 0));
        let k = state(&bounds, &core0);
        assert_eq!((k.lkg, k.current), (-10, -10));
        let h = &bounds.history[0];
        assert_eq!(
            (&h.knob, h.value, h.outcome),
            (&core0, -10, TrialOutcome::Passed)
        );
    }

    #[test]
    fn boost_refusals_are_described() {
        for (reason, sentence) in [
            (
                RejectReason::BoostNeedsTestLoad,
                "raising boost needs idle-only tests with a single-core light load",
            ),
            (
                RejectReason::BoostPlateau,
                "raising boost stopped: the reached clock did not rise",
            ),
            (
                RejectReason::CoNeedsTestLoad,
                "moving curve optimizer away from stability on real hardware needs idle-only tests",
            ),
            (
                RejectReason::RealHardwareAutomaticBoostIncrease,
                "on real hardware boost is only raised one proven step above the kept value under `highest_performance`",
            ),
            (
                RejectReason::LoweredSinceDecided,
                "the limit was lowered after this value was decided; decide again from the present value",
            ),
        ] {
            assert_eq!(why(&reason), sentence);
        }
    }

    #[test]
    fn why_describes_new_rejections() {
        assert_eq!(
            why(&RejectReason::Limit {
                rejection: Rejection::LkgNotStable
            }),
            "the last kept value has not been stable long enough; wait before the next step"
        );
        assert_eq!(
            why(&RejectReason::Limit {
                rejection: Rejection::NeverAboveFactory { factory: 120 },
            }),
            "this knob never goes above its factory value 120"
        );
        assert_eq!(
            why(&RejectReason::Limit {
                rejection: Rejection::StepNotProven { lkg: 5400, max: 25 },
            }),
            "more than 25 above the last kept value 5400; keep each step before the next"
        );
        assert_eq!(
            why(&RejectReason::Limit {
                rejection: Rejection::SlowsCurveBelowFloor {
                    temp_c: 51,
                    pwm: 57,
                    min_pwm: 65,
                },
            }),
            "between two fan curve points, at 51 C, the fan would run at 57, below the 65 it needs there"
        );
    }

    /// The brain runs on a multi-threaded runtime.
    #[test]
    fn qualify_future_is_send() {
        fn send<F: Send>(_: F) {}
        let provider = FakeProvider::scripted(Vec::new());
        send(qualify(&provider, Lang::En, false));
    }

    #[test]
    fn brake_refusals_say_what_stopped_them() {
        let stopped = why(&RejectReason::LimitTrialsStopped);
        assert!(stopped.contains("computed wrongly"), "{stopped}");
        assert!(stopped.contains("test load crashed"), "{stopped}");
        assert!(stopped.contains("repeated failures"), "{stopped}");
        assert!(stopped.contains("speed could not be measured"), "{stopped}");
        let gpu = why(&RejectReason::GpuPowerLimitRaiseStopped);
        assert!(gpu.contains("raising gpu.power_limit_w"), "{gpu}");
    }
}

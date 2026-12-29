//! One run through the whole path of a CPU limit on a computer that claims to
//! be real, from the user's start to the kept value, under two goals. What
//! the model is asked and shown, what runs under which values and what the
//! hardware holds at the end are all checked.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use aituner_ai::{
    ConsultContext, ConsultReason, Measured, PlanContext, Purpose, TrialOutcome, TrialRecord,
    WindowBrief,
};
use aituner_brain::Command;
use aituner_schema::{EventKind, Goal, PatternKind, TestMode};

use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::support::{REAL_PPT, REAL_PPT_FACTORY, RealHwdOptions, start_real_hwd};

/// The core that is undervolted before the scenario begins, as an earlier run
/// of the program may have left it.
const CORE: &str = "cpu.co.core3";
const KEPT_CO: i32 = -5;
/// Costs 21 % on the rig: more than the model accepts.
const TOO_LOW: i32 = 90;
/// Costs 14 % on the rig.
const MILDER: i32 = 400;
const ACCEPTED: u32 = 15;

/// One call to the model: what it was shown and the rules it was told.
#[derive(Debug, Clone)]
enum Call {
    Plan(Box<PlanContext>, String),
    Decision(Box<ConsultContext>, String),
}

type Calls = Arc<Mutex<Vec<Call>>>;

/// An answer that asks for no time of its own, so that no consultation is
/// scheduled once the plan is done.
fn answer(actions: &[(&str, i32)], mark_done: &[(&str, i32)]) -> String {
    let timed = decision_json(actions, mark_done, "next");
    timed.replace(r#","next_consult_minutes":5"#, "")
}

fn accepting(answer: String) -> String {
    let field = format!(r#""max_slowdown_pct":{ACCEPTED},"explain""#);
    answer.replace(r#""explain""#, &field)
}

/// A model that plans the power limit for whatever goal it is asked about and
/// gives `decisions` in turn. Past their end it proposes nothing, and the call
/// is on record like any other.
fn model(calls: Calls, decisions: Vec<String>) -> RealEnv {
    let decisions = Mutex::new(VecDeque::from(decisions));
    RealEnv::new(EN, move |req| match req.purpose {
        Purpose::Plan => {
            let asked: PlanContext = embedded(req);
            let plan = plan_with(asked.goal, asked.test_mode, &[REAL_PPT], ALL_CORE);
            let rules = req.messages[0].content.clone();
            let call = Call::Plan(Box::new(asked), rules);
            calls.lock().unwrap().push(call);
            Ok(serde_json::to_string(&plan).unwrap())
        }
        Purpose::Decision => {
            let asked = Box::new(embedded(req));
            let rules = req.messages[0].content.clone();
            calls.lock().unwrap().push(Call::Decision(asked, rules));
            let next = decisions.lock().unwrap().pop_front();
            Ok(next.unwrap_or_else(|| answer(&[], &[])))
        }
        Purpose::Qualification => panic!("the model has passed its exam already"),
    })
}

/// A run under load: the power limit and the undervolt that were on the
/// hardware, what ran, and how many values had been kept by then.
#[derive(Debug, Clone, PartialEq)]
struct Ran {
    ppt: i32,
    co: i32,
    phase: String,
    kind: PatternKind,
    cpu: Option<u32>,
    seconds: u64,
    kept_before: usize,
}

fn ran(
    (ppt, co): (i32, i32),
    phase: &str,
    kind: PatternKind,
    cpu: Option<u32>,
    kept_before: usize,
) -> Ran {
    Ran {
        ppt,
        co,
        phase: phase.to_owned(),
        kind,
        cpu,
        seconds: 60,
        kept_before,
    }
}

/// A warm-up, all cores and one core: what tells the speed under `values`.
/// Those at factory values are of no phase.
fn measuring(phase: &str, values: (i32, i32), kept_before: usize) -> Vec<Ran> {
    let heavy = PatternKind::CpuAllCoreHeavy;
    let light = PatternKind::CpuSingleCoreLight;
    vec![
        ran(values, phase, heavy, None, kept_before),
        ran(values, phase, heavy, None, kept_before),
        ran(values, phase, light, Some(0), kept_before),
    ]
}

/// The pattern of the plan's phase.
fn planned(values: (i32, i32), kept_before: usize) -> Ran {
    let heavy = PatternKind::CpuAllCoreHeavy;
    ran(values, "p1", heavy, None, kept_before)
}

/// The test of the kept undervolt: its core alone, then all cores.
fn retest(values: (i32, i32), kept_before: usize) -> Vec<Ran> {
    let heavy = PatternKind::CpuAllCoreHeavy;
    let light = PatternKind::CpuSingleCoreLight;
    vec![
        ran(values, "co_recheck", light, Some(3), kept_before),
        ran(values, "co_recheck", heavy, None, kept_before),
    ]
}

/// A history entry of the power limit, measured next to the kept undervolt.
fn record(
    goal: Goal,
    value: i32,
    outcome: TrialOutcome,
    (slowdown_pct, accepted_pct): (i32, u32),
    (package_w, max_temp_c): (i32, i32),
) -> TrialRecord {
    // Only what was off factory is told.
    let limits: BTreeMap<_, _> = (value != REAL_PPT_FACTORY)
        .then(|| (id(REAL_PPT), value))
        .into_iter()
        .collect();
    TrialRecord {
        goal,
        knob: id(REAL_PPT),
        value,
        outcome,
        at_unix_ms: 0,
        measured: Some(Measured {
            slowdown_pct,
            accepted_pct,
            limits,
            co: BTreeMap::from([(id(CORE), KEPT_CO)]),
            factory: BTreeMap::new(),
            package_w: Some(package_w),
            max_temp_c: Some(max_temp_c),
        }),
        loads: None,
    }
}

/// `history` without the times, which the test does not set.
fn untimed(history: &[TrialRecord]) -> Vec<TrialRecord> {
    let history = history.iter().cloned();
    history
        .map(|record| TrialRecord {
            at_unix_ms: 0,
            ..record
        })
        .collect()
}

/// A run under load as a consultation shows it: phase, pattern, core, and
/// package power and temperature.
type Load = (String, PatternKind, Option<u32>, (i32, i32));

/// The runs under load among `windows`. How many windows only watch the
/// computer depends on how long the test waited.
fn loads_in(windows: &[WindowBrief]) -> Vec<Load> {
    let loads = windows.iter().filter_map(|window| match window {
        WindowBrief::Load(load) => Some(load),
        WindowBrief::Observation(_) => None,
    });
    loads
        .map(|load| {
            let shown = |name: &str| {
                let mut metrics = load.metrics.iter();
                let metric = metrics.find(|m| m.metric.as_str() == name);
                metric.map_or(0, |m| m.avg as i32)
            };
            let figures = (shown("cpu.package_w"), shown("cpu.temp_c"));
            (load.phase_id.clone(), load.pattern, load.cpu, figures)
        })
        .collect()
}

/// What [`measuring`] looks like to the model.
fn measured_loads(figures: (i32, i32)) -> Vec<Load> {
    let heavy = PatternKind::CpuAllCoreHeavy;
    let light = PatternKind::CpuSingleCoreLight;
    vec![
        ("p1".into(), heavy, None, figures),
        ("p1".into(), heavy, None, figures),
        ("p1".into(), light, Some(0), figures),
    ]
}

/// What [`planned`] looks like to the model.
fn planned_load(figures: (i32, i32)) -> Load {
    ("p1".into(), PatternKind::CpuAllCoreHeavy, None, figures)
}

/// What [`retest`] looks like to the model.
fn retest_loads(figures: (i32, i32)) -> Vec<Load> {
    let heavy = PatternKind::CpuAllCoreHeavy;
    let light = PatternKind::CpuSingleCoreLight;
    vec![
        ("co_recheck".into(), light, Some(3), figures),
        ("co_recheck".into(), heavy, None, figures),
    ]
}

/// What a consultation was asked for and showed.
#[derive(Debug, PartialEq)]
struct Shown {
    goal: Goal,
    reasons: Vec<ConsultReason>,
    /// Whether the plan is done and only watched.
    monitoring: bool,
    /// The kept power limit and undervolt.
    kept: (i32, i32),
    done: usize,
    history: Vec<TrialRecord>,
    loads: Vec<Load>,
}

fn kept_in(knobs: &[aituner_schema::KnobState]) -> (i32, i32) {
    let lkg = |name: &str| knobs.iter().find(|k| k.spec.id == id(name)).unwrap().lkg;
    (lkg(REAL_PPT), lkg(CORE))
}

/// `real_hardware` is not sent: it only picks the rules that the model is
/// told. Only those of real hardware name limit trials as the exception to
/// running no load of its own in normal use.
fn assert_told_of_real_hardware(rules: &str) {
    assert!(
        rules.contains("except for a limit trial"),
        "told the rules of the simulator"
    );
}

fn consultation(call: &Call) -> Shown {
    let Call::Decision(asked, told) = call else {
        panic!("a consultation was expected: {call:?}");
    };
    assert_told_of_real_hardware(told);
    assert_eq!(asked.test_mode, TestMode::NormalUse);
    assert_eq!(asked.allowed_knobs, [id(REAL_PPT)]);
    assert_eq!(asked.waiting_trial, []);
    assert_eq!(asked.rejections, []);
    Shown {
        goal: asked.goal,
        reasons: asked.reasons.clone(),
        monitoring: asked.monitoring,
        kept: kept_in(&asked.knobs),
        done: asked.done_knobs.len(),
        history: untimed(&asked.history),
        loads: loads_in(&asked.windows),
    }
}

fn plan_request(call: &Call) -> Shown {
    let Call::Plan(asked, told) = call else {
        panic!("a plan request was expected: {call:?}");
    };
    assert_told_of_real_hardware(told);
    assert_eq!(asked.test_mode, TestMode::NormalUse);
    Shown {
        goal: asked.goal,
        reasons: asked.reasons.clone(),
        monitoring: false,
        kept: kept_in(&asked.knobs),
        done: 0,
        history: untimed(&asked.history),
        loads: vec![],
    }
}

#[tokio::test]
async fn a_power_limit_goes_from_the_plan_to_the_kept_value_under_both_goals() {
    let calls = Calls::default();
    let decisions = vec![
        accepting(answer(&[(REAL_PPT, TOO_LOW)], &[])),
        accepting(answer(&[(REAL_PPT, MILDER)], &[])),
        accepting(answer(&[], &[(REAL_PPT, MILDER)])),
        // The plan is done: nothing to add.
        answer(&[], &[]),
        answer(&[(REAL_PPT, REAL_PPT_FACTORY)], &[]),
        answer(&[], &[(REAL_PPT, REAL_PPT_FACTORY)]),
    ];
    let env = model(calls.clone(), decisions);
    let hwd = start_real_hwd(env.dir.path(), RealHwdOptions::default()).await;
    {
        let mut core = hwd.hwd.lock().await;
        let now = std::time::Instant::now();
        core.accept_risk(aituner_schema::RISK_TEXT_VERSION, now)
            .unwrap();
        core.set_goal(Goal::CoolQuiet).unwrap();
    }
    keep_real_step(&hwd, &[(CORE, KEPT_CO)]).await;
    let scene = Scene::unstarted(env, hwd, TestMode::NormalUse);

    // What runs under load, and what the all-core run shows of power and heat.
    let runs: Arc<Mutex<Vec<Ran>>> = Arc::default();
    let (seen, cpu, daemon) = (runs.clone(), scene.hwd.cpu.clone(), scene.client.clone());
    scene.bench.on_run(Box::new(move |_, run| {
        if run.load {
            seen.lock().unwrap().push(Ran {
                ppt: cpu.value_of(REAL_PPT),
                co: cpu.value_of(CORE),
                phase: run.phase_id.clone(),
                kind: run.kind,
                cpu: run.cpu,
                seconds: run.duration.as_secs(),
                kept_before: daemon.count("promote"),
            });
        }
    }));
    scene.bench.on_window(Box::new(|cpu, window| {
        let (watts, degrees) = match cpu.value_of(REAL_PPT) {
            TOO_LOW => (90.0, 58.0),
            MILDER => (400.0, 72.0),
            _ => (130.0, 88.0),
        };
        let shown = |metric: &str, value: f64| aituner_ai::MetricSummary {
            metric: metric.parse().unwrap(),
            min: value,
            avg: value,
            max: value,
            p95: value,
        };
        window.metrics = vec![shown("cpu.package_w", watts), shown("cpu.temp_c", degrees)];
    }));
    let asked = || calls.lock().unwrap().clone();
    // What the kept undervolt gains is measured too, at the very end.
    let loads = || {
        let mut runs = runs.lock().unwrap().clone();
        runs.retain(|run| run.phase != "co_gain");
        runs
    };
    let trial_applies = || scene.applies();

    let h = scene.spawn();
    let start = |goal| Command::Start {
        goal,
        test_mode: TestMode::NormalUse,
    };
    h.send(start(Goal::CoolQuiet)).await;

    // The plan and the first value, with the user at the computer.
    wait_for(|| asked().len() >= 2).await;
    pass_time(&h, 8 * HOUR).await;
    assert_eq!(trial_applies(), 0, "applied while the user was there");
    assert_eq!(loads(), [], "a load ran while the user was there");
    assert_eq!(
        scene.waiting_changes(),
        Some(vec![change(REAL_PPT, TOO_LOW)])
    );
    assert_eq!(asked().len(), 2, "asked again while the trial waits");
    assert_eq!(
        plan_request(&asked()[0]),
        Shown {
            goal: Goal::CoolQuiet,
            reasons: vec![],
            monitoring: false,
            kept: (1000, KEPT_CO),
            done: 0,
            history: vec![],
            loads: vec![],
        }
    );
    assert_eq!(
        consultation(&asked()[1]),
        Shown {
            goal: Goal::CoolQuiet,
            reasons: vec![ConsultReason::PhaseStart],
            monitoring: false,
            kept: (1000, KEPT_CO),
            done: 0,
            history: vec![],
            loads: vec![],
        }
    );

    // A pause: the speed at factory, the trial, too slow, a milder value.
    scene.away();
    wait_for(|| asked().len() >= 5 && !scene.env.session().co_recheck).await;
    pass_time(&h, HOUR).await;
    let too_slow = record(
        Goal::CoolQuiet,
        TOO_LOW,
        TrialOutcome::TooSlow,
        (21, ACCEPTED),
        (90, 58),
    );
    let passed = record(
        Goal::CoolQuiet,
        MILDER,
        TrialOutcome::Passed,
        (14, ACCEPTED),
        (400, 72),
    );
    assert_eq!(asked().len(), 5, "more was asked than the steps call for");
    assert_eq!(
        consultation(&asked()[2]),
        Shown {
            goal: Goal::CoolQuiet,
            reasons: vec![ConsultReason::TrialTooSlow],
            monitoring: false,
            kept: (1000, KEPT_CO),
            done: 0,
            history: vec![too_slow.clone()],
            loads: measured_loads((90, 58)),
        }
    );
    // No time passes on the rig between the last run and the question that it
    // leads to, so the next question shows that run once more.
    let mut since = vec![measured_loads((90, 58)).remove(2)];
    since.extend(measured_loads((400, 72)));
    since.push(planned_load((400, 72)));
    assert_eq!(
        consultation(&asked()[3]),
        Shown {
            goal: Goal::CoolQuiet,
            reasons: vec![ConsultReason::TrialPassed],
            monitoring: false,
            kept: (MILDER, KEPT_CO),
            done: 0,
            history: vec![passed.clone(), too_slow.clone()],
            loads: since,
        }
    );
    // The finished plan is told once, and nothing is asked after it.
    assert_eq!(
        consultation(&asked()[4]),
        Shown {
            goal: Goal::CoolQuiet,
            reasons: vec![ConsultReason::PhaseStart],
            monitoring: true,
            kept: (MILDER, KEPT_CO),
            done: 0,
            history: vec![passed.clone(), too_slow.clone()],
            loads: vec![planned_load((400, 72))],
        }
    );
    let mut expected = measuring("", (REAL_PPT_FACTORY, 0), 0);
    expected.extend(measuring("p1", (TOO_LOW, KEPT_CO), 0));
    // The speed at factory serves the next value too.
    expected.extend(measuring("p1", (MILDER, KEPT_CO), 0));
    expected.push(planned((MILDER, KEPT_CO), 0));
    // A lowered limit has the kept undervolt tested again, after the trial.
    expected.extend(retest((MILDER, KEPT_CO), 1));
    assert_eq!(loads(), expected);
    assert!(scene.env.session().is_monitoring(), "not finished");
    assert_eq!(scene.lkg(REAL_PPT).await, MILDER);

    // Another goal, with the user back: the low limit stays until a test.
    scene.back();
    let (applied, ran_before) = (trial_applies(), loads().len());
    h.send(start(Goal::HighestPerformance)).await;
    wait_for(|| asked().len() >= 7).await;
    pass_time(&h, 8 * HOUR).await;
    assert_eq!(trial_applies(), applied, "applied while the user was there");
    assert_eq!(loads().len(), ran_before);
    assert_eq!(scene.hwd.cpu.value_of(REAL_PPT), MILDER);
    assert_eq!(
        scene.waiting_changes(),
        Some(vec![change(REAL_PPT, REAL_PPT_FACTORY)])
    );
    assert_eq!(asked().len(), 7, "asked again while the trial waits");
    assert_eq!(
        plan_request(&asked()[5]),
        Shown {
            goal: Goal::HighestPerformance,
            reasons: vec![ConsultReason::GoalChanged],
            monitoring: false,
            kept: (MILDER, KEPT_CO),
            done: 0,
            history: vec![passed.clone(), too_slow.clone()],
            loads: vec![],
        }
    );
    // The test of the undervolt ran after the last question.
    let mut since = vec![planned_load((400, 72))];
    since.extend(retest_loads((400, 72)));
    assert_eq!(
        consultation(&asked()[6]),
        Shown {
            goal: Goal::HighestPerformance,
            reasons: vec![ConsultReason::PhaseStart],
            monitoring: false,
            kept: (MILDER, KEPT_CO),
            done: 0,
            history: vec![passed.clone(), too_slow.clone()],
            loads: since,
        }
    );

    // The next pause: the whole way back in one trial, with the test of the
    // undervolt under the raised limit inside it.
    scene.away();
    wait_for(|| asked().len() >= 9).await;
    pass_time(&h, 8 * HOUR).await;
    h.close().await;
    let back = record(
        Goal::HighestPerformance,
        REAL_PPT_FACTORY,
        TrialOutcome::Passed,
        (0, 3),
        (130, 88),
    );
    assert_eq!(asked().len(), 9, "more was asked than the steps call for");
    let mut since = measured_loads((130, 88));
    since.push(planned_load((130, 88)));
    since.extend(retest_loads((130, 88)));
    assert_eq!(
        consultation(&asked()[7]),
        Shown {
            goal: Goal::HighestPerformance,
            reasons: vec![ConsultReason::TrialPassed],
            monitoring: false,
            kept: (REAL_PPT_FACTORY, KEPT_CO),
            done: 0,
            history: vec![back.clone(), passed.clone(), too_slow.clone()],
            loads: since,
        }
    );
    assert_eq!(
        consultation(&asked()[8]),
        Shown {
            goal: Goal::HighestPerformance,
            reasons: vec![ConsultReason::PhaseStart],
            monitoring: true,
            kept: (REAL_PPT_FACTORY, KEPT_CO),
            done: 0,
            history: vec![back.clone(), passed.clone(), too_slow.clone()],
            loads: vec![retest_loads((130, 88)).remove(1)],
        }
    );
    let at_factory = (REAL_PPT_FACTORY, KEPT_CO);
    let mut expected = measuring("p1", at_factory, 1);
    expected.push(planned(at_factory, 1));
    // Before the value is kept, and not once more after it.
    expected.extend(retest(at_factory, 1));
    assert_eq!(loads()[ran_before..], expected);
    let session = scene.env.session();
    assert!(session.is_monitoring(), "not finished");
    assert!(!session.co_recheck);
    assert_eq!(untimed(&scene.env.trials()).len(), 3);

    let core = scene.hwd.hwd.lock().await;
    assert!(!core.status().candidate_active);
    for knob in core.knobs() {
        let name = knob.spec.id.as_str();
        let expected = if name == CORE { KEPT_CO } else { knob.factory };
        assert_eq!(scene.hwd.cpu.value_of(name), expected, "{name}");
        assert_eq!(knob.lkg, expected, "{name}");
    }
    let kept: Vec<_> = core
        .events_since(0)
        .into_iter()
        .filter_map(|event| match event.kind {
            EventKind::CandidatePromoted { values } => Some(values),
            _ => None,
        })
        .collect();
    let values = [
        (CORE, KEPT_CO),
        (REAL_PPT, MILDER),
        (REAL_PPT, REAL_PPT_FACTORY),
    ];
    assert_eq!(
        kept,
        values.map(|(knob, value)| BTreeMap::from([(id(knob), value)]))
    );
}

//! Two weeks of a user who works all day and leaves the computer for short
//! pauses only.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aituner_ai::{
    BoxFuture, ConsultContext, ConsultReason, PlanContext, Purpose, RejectReason, Rejected,
    TrialOutcome,
};
use aituner_brain::{Clock, Command, LoadDeaths, ManualClock};
use aituner_platform::Activity;
use aituner_schema::{Goal, KnobId, Plan, RISK_TEXT_VERSION, TestMode};

use crate::executor::START_MS;
use crate::limit_blame::*;
use crate::limit_slot::*;
use crate::support::*;
use crate::usage::{FakeUse, Reading};

pub(crate) const MINUTE: u64 = 60_000;
pub(crate) const DAY: u64 = 24 * 60 * MINUTE;
/// The computer sleeps for the rest of the day.
const HOURS_AWAKE: u64 = 15;

/// Time that brings the user with it: at the computer but for the `pauses`,
/// given as minutes of the day in which it counts as idle.
#[derive(Clone)]
pub(crate) struct Days {
    clock: Arc<ManualClock>,
    user: Arc<FakeActivity>,
    hwd: aituner_hwd::server::Shared,
    pauses: Arc<Vec<(u64, u64)>>,
}

fn left_of_pause(pauses: &[(u64, u64)], ms: u64) -> Option<u64> {
    let at = (ms - START_MS) % DAY;
    let mut now = pauses.iter();
    let now = now.find(|(from, to)| (from * MINUTE..to * MINUTE).contains(&at));
    now.map(|(_, to)| to * MINUTE - at)
}

impl Days {
    pub(crate) fn new(scene: &Scene, pauses: Vec<(u64, u64)>) -> Self {
        let days = Self {
            clock: scene.env.clock.clone(),
            user: scene.user.clone(),
            hwd: scene.hwd.hwd.clone(),
            pauses: Arc::new(pauses),
        };
        days.move_user();
        days
    }

    /// The time until the user is back, if they are away.
    pub(crate) fn left(&self) -> Option<u64> {
        left_of_pause(&self.pauses, self.clock.now_unix_ms())
    }

    fn move_user(&self) {
        self.user.set(match self.left() {
            Some(_) => IDLE,
            None => Activity::Active,
        });
    }

    fn time_of_day(&self) -> u64 {
        (self.clock.now_unix_ms() - START_MS) % DAY
    }

    fn until_change(&self) -> u64 {
        let at = self.time_of_day();
        let pauses = self.pauses.iter().flat_map(|(from, to)| [*from, *to]);
        let changes = pauses.chain([HOURS_AWAKE * 60]).map(|m| m * MINUTE);
        changes.filter(|ms| *ms > at).min().unwrap_or(DAY) - at
    }

    /// What a load comes to: cut where the user is back before its end.
    pub(crate) fn cut(&self, run: &aituner_brain::BenchRun) -> Option<RunFault> {
        let left = Duration::from_millis(self.left().unwrap_or(0));
        let cut = run.load && left < run.duration;
        cut.then(|| {
            self.user.set(Activity::Active);
            RunFault::ReturnedAfter(left)
        })
    }

    /// Lets the time go on where the brain waits for the user alone.
    pub(crate) fn tick(&self) -> tokio::task::JoinHandle<()> {
        let days = self.clone();
        tokio::spawn(async move {
            loop {
                if days.user.is_waited_for(&*days.clock).await {
                    // Nothing but the wait for the user is slept over whole.
                    let step = match days.left() {
                        Some(_) => MINUTE,
                        None => days.until_change(),
                    };
                    days.sleep(Duration::from_millis(step)).await;
                }
            }
        })
    }
}

impl Clock for Days {
    fn now_unix_ms(&self) -> u64 {
        self.clock.now_unix_ms()
    }

    fn awake_ms(&self) -> u64 {
        self.clock.awake_ms()
    }

    fn sleep(&self, d: Duration) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let mut left = d.as_millis() as u64;
            loop {
                if self.time_of_day() >= HOURS_AWAKE * 60 * MINUTE {
                    self.hwd.lock().await.prepare_for_sleep();
                    let night = DAY - self.time_of_day();
                    self.clock.suspend(Duration::from_millis(night));
                    self.hwd.lock().await.resume_after_sleep(Instant::now());
                }
                let step = left.min(self.until_change()).min(MINUTE / 2);
                self.clock.advance(Duration::from_millis(step));
                left -= step;
                self.move_user();
                for _ in 0..3 {
                    tokio::task::yield_now().await;
                }
                if left == 0 {
                    return;
                }
            }
        })
    }
}

/// A pause of so many idle minutes in each hour.
pub(crate) fn hourly(minutes: u64) -> Vec<(u64, u64)> {
    let start = |hour| hour * 60 + 40;
    let hours = 0..HOURS_AWAKE;
    hours.map(|h| (start(h), start(h) + minutes)).collect()
}

/// Two cores with patterns of `core_minutes`, then two limits.
fn plan_of(goal: Goal, mode: TestMode, core_minutes: u32) -> Plan {
    let core = |n: u32| {
        format!(r#"{{"kind":"cpu_single_core_heavy","core":{n},"minutes":{core_minutes}}}"#)
    };
    let all = format!(r#"{{"kind":"cpu_all_core_heavy","minutes":{core_minutes}}}"#);
    let cores = [core(0), core(1), all].join(",");
    let limits = [
        r#"{"kind":"cpu_all_core_heavy","minutes":5}"#,
        r#"{"kind":"cpu_single_core_light","core":0,"minutes":3}"#,
        r#"{"kind":"cpu_transitions","period_ms":500,"minutes":3}"#,
    ];
    let limits = limits.join(",");
    let mut plan = plan_with(goal, mode, &[&co(0), &co(1)], &cores);
    let mut second = plan_with(goal, mode, &[REAL_PPT, REAL_TDC], &limits);
    let mut second = second.phases.remove(0);
    second.id = "p2".into();
    plan.phases.push(second);
    plan
}

/// The values a sensible model tries, in order.
fn ladder(knob: &KnobId) -> &'static [i32] {
    match knob.as_str() {
        REAL_PPT => &[800, 600, 300],
        REAL_TDC => &[900, 800],
        _ => &[-5, -10, -15],
    }
}

/// A model that reads what it is told: it proposes the next value of a knob,
/// and finishes the knob where that is no use.
fn sensible(context: &ConsultContext) -> String {
    let waits = |knob: &KnobId| {
        let mut waiting = context.waiting_trial.iter().chain(&context.deferred_trial);
        waiting.any(|w| &w.knob == knob)
    };
    let mut trial = Vec::new();
    let mut done = Vec::new();
    for knob in &context.allowed_knobs {
        if context.monitoring || context.done_knobs.contains(knob) || waits(knob) {
            continue;
        }
        let lkg = context.knobs.iter().find(|k| k.spec.id == *knob);
        let lkg = lkg.unwrap().lkg;
        let failed = context.history.iter().filter(|t| t.knob == *knob);
        let failed: BTreeSet<i32> = failed
            .filter(|t| {
                !matches!(
                    t.outcome,
                    TrialOutcome::Passed | TrialOutcome::Untested | TrialOutcome::Interrupted
                )
            })
            .map(|t| t.value)
            .collect();
        let needs_load = context.rejections.iter().any(|r| {
            matches!(
                r,
                Rejected::Action { knob: k, reason: RejectReason::CoNeedsTestLoad, .. } if k == knob
            )
        });
        let next = ladder(knob).iter().find(|value| **value < lkg);
        match next {
            Some(value) if !needs_load && !failed.iter().any(|f| f >= value) => {
                if trial.is_empty() {
                    trial.push((knob.as_str(), *value));
                }
            }
            _ => done.push((knob.as_str(), lkg)),
        }
    }
    decision_json(&trial, &done, "next")
        .replace(
            r#""next_consult_minutes":5"#,
            r#""next_consult_minutes":120"#,
        )
        .replace(r#""explain""#, r#""max_slowdown_pct":10,"explain""#)
}

/// What the two weeks came to.
struct Weeks {
    scene: Scene,
    /// The questions of each day.
    asked: Vec<usize>,
    /// Loads that were finished and that were cut, by phase.
    loads: BTreeMap<String, (u32, u32)>,
}

/// Plays `days` of a user with `pauses` from the start on. Core 0 computes
/// wrongly at -15.
async fn play(
    goal: Goal,
    mode: TestMode,
    pauses: Vec<(u64, u64)>,
    core_minutes: u32,
    days: usize,
) -> Weeks {
    let env = RealEnv::new(EN, move |req| match req.purpose {
        Purpose::Plan => {
            let asked: PlanContext = embedded(req);
            let plan = plan_of(asked.goal, asked.test_mode, core_minutes);
            Ok(serde_json::to_string(&plan).unwrap())
        }
        Purpose::Decision => Ok(sensible(&embedded(req))),
        Purpose::Qualification => panic!("the model passed its exam"),
    });
    let hwd = start_real_hwd(env.dir.path(), RealHwdOptions::default()).await;
    {
        let mut core = hwd.hwd.lock().await;
        core.accept_risk(RISK_TEXT_VERSION, Instant::now()).unwrap();
        core.set_goal(goal).unwrap();
    }
    let mut scene = Scene::unstarted(env, hwd, mode);
    let time = Days::new(&scene, pauses.clone());
    // As on the user's computer.
    scene.retest = Some(Duration::from_secs(600));
    scene.looks = Some(HOUR);
    scene.cpu_use = Some(FakeUse::new(
        &scene.env.clock,
        move |minute| match left_of_pause(&pauses, START_MS + minute * MINUTE) {
            Some(_) => Reading::Idle,
            None => Reading::Busy,
        },
    ));
    let loads: Arc<Mutex<BTreeMap<String, (u32, u32)>>> = Arc::default();
    let (made, days_of) = (loads.clone(), time.clone());
    scene.bench.on_fault(Box::new(move |_, run, cpu| {
        let cut = days_of.cut(run);
        if run.load {
            let mut made = made.lock().unwrap();
            let (finished, broken) = made.entry(run.phase_id.clone()).or_default();
            *(if cut.is_some() { broken } else { finished }) += 1;
        }
        let wrong = run.load && cpu.value_of(&co(0)) <= -15 && run.cpu.is_none_or(|c| c % 8 == 0);
        cut.or(wrong.then(|| RunFault::Mismatch {
            count: 1,
            cpus: vec![0],
        }))
    }));
    let tick = time.tick();
    scene.time = Some(Arc::new(time));
    let h = scene.spawn();
    h.send(Command::Start {
        goal,
        test_mode: mode,
    })
    .await;
    let mut asked = Vec::new();
    for _ in 0..days {
        let before = scene.env.provider.requests().len();
        pass_time(&h, Duration::from_millis(DAY)).await;
        asked.push(scene.env.provider.requests().len() - before);
    }
    tick.abort();
    h.close().await;
    let loads = loads.lock().unwrap().clone();
    Weeks {
        scene,
        asked,
        loads,
    }
}

impl Weeks {
    fn has_verdict(&self, knob: &str) -> bool {
        self.scene.env.trials().iter().any(|t| {
            t.knob == id(knob)
                && !matches!(
                    t.outcome,
                    TrialOutcome::Untested | TrialOutcome::Interrupted | TrialOutcome::Rejected
                )
        })
    }
}

/// The pauses are shorter than the patterns of a phase together, so every
/// trial takes several of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_user_with_short_pauses_gets_a_verdict_for_every_knob() {
    let cases = [
        (Goal::CoolQuiet, TestMode::IdleOnly, 2),
        (Goal::CoolQuiet, TestMode::IdleOnly, 3),
        (Goal::HighestPerformance, TestMode::NormalUse, 3),
    ];
    for (goal, mode, core_minutes) in cases {
        let weeks = play(goal, mode, hourly(8), core_minutes, 14).await;
        let case = format!(
            "{goal:?} {mode:?} {core_minutes}: asked {:?}, loads {:?}",
            weeks.asked, weeks.loads
        );
        // In normal use a core is undervolted by no trial of the plan.
        let cores = [co(0), co(1)];
        let cores = cores.iter().filter(|_| mode == TestMode::IdleOnly);
        for knob in cores.map(String::as_str).chain([REAL_PPT, REAL_TDC]) {
            assert!(weeks.has_verdict(knob), "{knob}, {case}");
        }
        let session = weeks.scene.env.session();
        // What was tried and ended well leaves nothing behind.
        let quiet = |d: &&LoadDeaths| d.deaths == 0 && d.repeats == Default::default();
        let quiet = session.load_deaths.iter().filter(quiet).count();
        assert_eq!(quiet, 0, "{case}");
        let phases = session.plan.as_ref().unwrap().phases.len();
        assert_eq!(session.phase_index, phases, "{case}");
        assert!(!session.co_recheck, "{case}");
        let most = weeks.asked.iter().max().unwrap();
        assert!(*most <= 16, "{case}");
        println!("{case}");
    }
}

/// Six days of a user who is away for four idle minutes an hour, with a limit
/// trial whose next pattern takes five, or what `edit` puts in its place.
async fn beside_a_trial_that_never_fits(
    names: Note,
    edit: impl FnOnce(&mut aituner_brain::Session),
) -> (Weeks, String) {
    beside_one_that_takes(5, names, edit).await
}

/// [`beside_a_trial_that_never_fits`] for a pattern of `minutes`, which are
/// one more than the user is away.
async fn beside_one_that_takes(
    minutes: u64,
    names: Note,
    edit: impl FnOnce(&mut aituner_brain::Session),
) -> (Weeks, String) {
    let env = RealEnv::new(EN, |req| match req.purpose {
        Purpose::Decision => Ok(decision_json(&[], &[], "wait").replace(
            r#""next_consult_minutes":5"#,
            r#""next_consult_minutes":120"#,
        )),
        _ => crate::executor::good_model(req),
    });
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    for value in [-5, -10] {
        keep_real_step(&hwd, &[(&co(0), value)]).await;
    }
    let mut scene = Scene::unstarted(env, hwd, TestMode::IdleOnly);
    let long = format!(r#"{{"kind":"cpu_all_core_heavy","minutes":{minutes}}}"#);
    let mut session = scene.session(&[REAL_TDC], &long).await;
    let mut trial = waiting_ppt_trial();
    trial.changes = vec![change(REAL_TDC, 900)];
    trial.base = [(id(REAL_TDC), 1000)].into();
    session.load_trial = Some(trial);
    edit(&mut session);
    scene.save(&session);
    let (loads, note) = live(&mut scene, hourly(minutes - 1), 6, Some(names)).await;
    let asked = vec![scene.env.consults().len()];
    let weeks = Weeks {
        scene,
        asked,
        loads,
    };
    (weeks, note.expect("the status names the trial"))
}

type Note = fn(&aituner_schema::BrainStatus) -> Option<String>;

/// Lets the brain work for `days` of a user with `pauses`. Returns the loads
/// that were finished and that were cut, by phase, and the note of the status
/// that `names` picks, once it is there.
pub(crate) async fn live(
    scene: &mut Scene,
    pauses: Vec<(u64, u64)>,
    days: u32,
    names: Option<Note>,
) -> (BTreeMap<String, (u32, u32)>, Option<String>) {
    let time = Days::new(scene, pauses);
    scene.retest = Some(Duration::from_secs(600));
    let loads: Arc<Mutex<BTreeMap<String, (u32, u32)>>> = Arc::default();
    let (made, days_of) = (loads.clone(), time.clone());
    scene.bench.on_fault(Box::new(move |_, run, _| {
        let cut = days_of.cut(run);
        if run.load {
            let mut made = made.lock().unwrap();
            let (finished, broken) = made.entry(run.phase_id.clone()).or_default();
            *(if cut.is_some() { broken } else { finished }) += 1;
        }
        cut
    }));
    let tick = time.tick();
    scene.time = Some(Arc::new(time));
    let h = scene.spawn();
    pass_time(&h, days * Duration::from_millis(DAY)).await;
    let mut note = None;
    if let Some(names) = names {
        wait_for(|| {
            let status = h.status.borrow();
            note = names(&status);
            note.is_some()
        })
        .await;
    }
    tick.abort();
    h.close().await;
    let loads = loads.lock().unwrap().clone();
    (loads, note)
}

/// The note of the limit trial that waits.
fn of_the_slot(status: &aituner_schema::BrainStatus) -> Option<String> {
    status.limit_trial_wait.clone()
}

/// The user is told how long a pause it takes.
fn names_the_minutes(note: &str) -> bool {
    note.contains("at least 5 more minutes")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_limit_trial_that_never_fits_lets_the_due_retest_go_first() {
    for phase in [0, 1] {
        let (weeks, note) = beside_a_trial_that_never_fits(of_the_slot, |s| {
            s.co_recheck = true;
            s.phase_index = phase;
        })
        .await;
        let session = weeks.scene.env.session();
        let case = format!("{phase}: {:?} {:?}", weeks.asked, weeks.loads);
        assert!(!session.co_recheck, "{case}");
        assert_eq!(session.load_trial.unwrap().changes, [change(REAL_TDC, 900)]);
        // Told once of the pauses, and once more where one came out longer.
        let told = weeks.scene.env.consults();
        let told = told.iter().filter(|c| c.waiting_trial_returns.is_some());
        assert!((1..=2).contains(&told.count()), "{case}");
        assert!(weeks.asked[0] <= 3, "{case}");
        assert!(names_the_minutes(&note), "{note}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_limit_trial_that_never_fits_lets_a_core_trial_that_does_go_first() {
    let (weeks, note) = beside_one_that_takes(7, of_the_slot, |s| {
        let short = r#"{"kind":"cpu_single_core_heavy","core":1,"minutes":3}"#;
        let mode = TestMode::IdleOnly;
        let mut first = plan_with(Goal::HighestPerformance, mode, &[&co(1)], short);
        let second = s.plan.take().unwrap().phases.into_iter().map(|mut p| {
            p.id = "p2".into();
            p
        });
        first.phases.extend(second);
        s.plan = Some(first);
        let mut trial = waiting_ppt_trial();
        trial.limit_trial = false;
        trial.changes = vec![change(&co(1), -5)];
        trial.base = [(id(&co(1)), 0)].into();
        s.trial = Some(trial);
    })
    .await;
    let case = format!("{:?} {:?}", weeks.asked, weeks.loads);
    assert!(weeks.scene.passed(&co(1), -5), "{case}");
    assert!(weeks.scene.waiting().is_some(), "{case}");
    assert!(note.contains("at least 7 more minutes"), "{note}");
}

/// Where both could start, the one that fits goes first.
#[tokio::test]
async fn a_core_trial_goes_before_a_limit_trial_that_fits_no_pause() {
    for fits_none in [false, true] {
        let core = co(1);
        let knobs = [core.as_str(), REAL_PPT];
        let scene = Scene::new(TestMode::IdleOnly, &knobs, Vec::new()).await;
        let mut session = scene.session(&knobs, ALL_CORE).await;
        let mut limit = waiting_ppt_trial();
        limit.returns.in_a_row = if fits_none { 3 } else { 0 };
        let mut trial = waiting_ppt_trial();
        trial.limit_trial = false;
        trial.changes = vec![change(&core, -5)];
        trial.base = [(id(&core), 0)].into();
        session.load_trial = Some(limit);
        session.trial = Some(trial);
        scene.save(&session);
        let first = Arc::new(Mutex::new(None));
        let (seen, tuned) = (first.clone(), core.clone());
        scene.bench.on_fault(Box::new(move |_, run, cpu| {
            if run.load {
                let core_trial = cpu.value_of(&tuned) == -5;
                seen.lock().unwrap().get_or_insert(core_trial);
            }
            None
        }));
        scene.away();
        let h = scene.spawn();
        wait_for(|| first.lock().unwrap().is_some()).await;
        h.close().await;
        assert_eq!(*first.lock().unwrap(), Some(fits_none));
    }
}

/// A trial of core 1 with a pattern of one minute and one of five, beside core
/// 0, which is kept.
pub(crate) fn core_trial_that_never_fits(session: &mut aituner_brain::Session) {
    let patterns = [
        r#"{"kind":"cpu_single_core_light","core":1,"minutes":1}"#,
        r#"{"kind":"cpu_single_core_heavy","core":1,"minutes":5}"#,
    ];
    let mode = TestMode::IdleOnly;
    let plan = plan_with(
        Goal::HighestPerformance,
        mode,
        &[&co(1)],
        &patterns.join(","),
    );
    session.plan = Some(plan);
    session.load_trial = None;
    let mut trial = waiting_ppt_trial();
    trial.limit_trial = false;
    trial.changes = vec![change(&co(1), -5)];
    trial.base = [(id(&co(1)), 0)].into();
    session.trial = Some(trial);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_core_trial_that_never_fits_lets_the_due_retest_go_first() {
    for phase in [0, 1] {
        let (mut weeks, note) = beside_a_trial_that_never_fits(
            |status| status.trial_trouble.clone(),
            |s| {
                core_trial_that_never_fits(s);
                s.co_recheck = true;
                s.phase_index = phase;
            },
        )
        .await;
        let session = weeks.scene.env.session();
        let case = format!("{phase}: {:?} {:?}", weeks.asked, weeks.loads);
        assert!(!session.co_recheck, "{case}");
        assert!(names_the_minutes(&note), "{note}");
        // The trial is still there with what it has shown, and a pause that is
        // long enough gets it done.
        let trial = session.trial.expect("the trial waits");
        assert_eq!(trial.changes, [change(&co(1), -5)], "{case}");
        assert_eq!(trial.progress.done.runs.len(), 1, "{case}");
        assert_eq!(weeks.loads["p1"].0, 1, "{case}");
        let (loads, _) = live(&mut weeks.scene, hourly(15), 1, None).await;
        assert!(weeks.scene.passed(&co(1), -5), "{phase}: {loads:?}");
        // The pattern of five minutes and what the program adds.
        assert_eq!(loads["p1"], (3, 0), "{phase}");
    }
}

/// The model goes on being asked as if the trial were not there, and hears of
/// it each time.
#[tokio::test(flavor = "multi_thread")]
async fn a_core_trial_that_never_fits_does_not_keep_the_model_from_being_asked() {
    for phase in [0, 1] {
        let mut asked = Vec::new();
        for waits in [false, true] {
            let env = RealEnv::new(EN, |req| match req.purpose {
                Purpose::Decision => Ok(decision_json(&[], &[], "wait").replace(
                    r#""next_consult_minutes":5"#,
                    r#""next_consult_minutes":120"#,
                )),
                _ => crate::executor::good_model(req),
            });
            let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
            let mut scene = Scene::unstarted(env, hwd, TestMode::IdleOnly);
            let mut session = scene.session(&[&co(1)], ALL_CORE).await;
            core_trial_that_never_fits(&mut session);
            session.phase_index = phase;
            session.next_consult_minutes = Some(120);
            if !waits {
                session.trial = None;
            }
            scene.save(&session);
            live(&mut scene, hourly(4), 6, None).await;
            asked.push(scene.env.consults());
        }
        let [without, with] = &asked[..] else {
            unreachable!()
        };
        let case = format!("phase {phase}: {} and {}", without.len(), with.len());
        assert!(without.len() > 6, "{case}");
        // One question was over the pauses; the pace is that of the user.
        assert!(with.len() + 2 >= without.len(), "{case}");
        assert!(with.len() <= without.len() + 1, "{case}");
        assert_eq!(with[0].reasons, [ConsultReason::Interrupted], "{case}");
        for consult in &with[1..] {
            assert_eq!(consult.reasons, [ConsultReason::Scheduled], "{case}");
        }
        for consult in with {
            let trial = consult.idle_trial_returns.as_ref();
            let trial = trial.expect("the model knows that a trial waits");
            assert_eq!(trial.values, [change(&co(1), -5)], "{case}");
            assert_eq!(trial.returns.needed_minutes, 5, "{case}");
        }
    }
}

/// The question is due and cannot be asked: today's calls are used up.
#[tokio::test(flavor = "multi_thread")]
async fn a_core_trial_that_never_fits_goes_on_where_the_model_cannot_be_asked() {
    for phase in [0, 1] {
        let mut scene = Scene::new(TestMode::IdleOnly, &[&co(1)], Vec::new()).await;
        let mut session = scene.session(&[&co(1)], ALL_CORE).await;
        core_trial_that_never_fits(&mut session);
        session.phase_index = phase;
        scene.save(&session);
        let day = START_MS / DAY;
        let store = scene.env.store();
        for _ in 0..48 {
            store
                .record_call(
                    "openrouter",
                    &crate::qualification::call(Purpose::Plan, 0.0),
                    START_MS,
                )
                .unwrap();
        }
        // Three pauses are too short, and the fifth is not.
        let mut pauses = hourly(4);
        pauses[4].1 += 11;
        pauses.truncate(5);
        let time = Days::new(&scene, pauses);
        let days = time.clone();
        scene
            .bench
            .on_fault(Box::new(move |_, run, _| days.cut(run)));
        let tick = time.tick();
        scene.time = Some(Arc::new(time));
        let h = scene.spawn();
        pass_time(&h, 6 * HOUR).await;
        tick.abort();
        h.close().await;
        assert_eq!(scene.env.clock.now_unix_ms() / DAY, day);
        assert!(
            scene.passed(&co(1), -5),
            "{phase}: {:?}",
            scene.env.trials()
        );
        assert!(scene.env.consults().is_empty(), "{phase}");
    }
}

/// The value of core 0 is due to be tested and the core is not offered: there
/// is nothing that the trial would have to let go first.
#[tokio::test(flavor = "multi_thread")]
async fn a_core_trial_that_never_fits_does_not_wait_for_a_retest_that_cannot_be_made() {
    let scene = Scene::new(TestMode::IdleOnly, &[&co(1)], Vec::new()).await;
    keep_real_step(&scene.hwd, &[(&co(0), -5)]).await;
    let mut session = scene.session(&[&co(1)], ALL_CORE).await;
    core_trial_that_never_fits(&mut session);
    session.co_recheck = true;
    session.co_recheck_kept = vec![change(&co(0), -5)];
    let trial = session.trial.as_mut().unwrap();
    trial.returns.in_a_row = 3;
    trial.returns.needs_ms = 5 * MINUTE;
    scene.save(&session);
    let mut scene = crate::chains::boots_without(scene, true, "boot-1", Some(0)).await;
    live(&mut scene, hourly(15), 1, None).await;
    assert!(scene.passed(&co(1), -5), "{:?}", scene.env.trials());
    assert!(scene.env.session().co_recheck);
}

/// What a model answers to every question.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Answer {
    /// A value that the knob does not have.
    OutOfRange,
    /// Finishes the knob at a value that was never kept.
    FinishesUnkept,
    /// Another value of the trial's knob each time.
    OtherValue,
    /// Another plan each time.
    OtherPlan,
}

impl Answer {
    fn text(self, count: usize) -> String {
        let core = co(1);
        match self {
            Self::OutOfRange => decision_json(&[(&core, -300)], &[], "too far"),
            Self::FinishesUnkept => decision_json(&[], &[(&core, -7)], "done"),
            Self::OtherValue => {
                let value = [-3, -4, -5][count % 3];
                decision_json(&[(&core, value)], &[], "try")
            }
            Self::OtherPlan => {
                let minutes = 5 + count % 2;
                let long =
                    format!(r#"{{"kind":"cpu_single_core_heavy","core":1,"minutes":{minutes}}}"#);
                let mode = TestMode::IdleOnly;
                let plan = plan_with(Goal::HighestPerformance, mode, &[&core], &long);
                let plan = serde_json::to_string(&plan).unwrap();
                let with = format!(r#""plan_revision":{plan},"explain""#);
                decision_json(&[], &[], "revise").replacen(r#""explain""#, &with, 1)
            }
        }
    }
}

/// Six days of pauses of four minutes with a model that always answers like
/// `answer` and asks to be asked again after `minutes`, beside a core trial
/// that fits none of them if one `waits`. On a busy computer the time runs on
/// before the brain is stopped, so `asked` counts the questions of the six days
/// alone.
async fn six_days_of(
    answer: Answer,
    (pace, minutes): (&str, u32),
    waits: bool,
    edit: impl FnOnce(&mut aituner_brain::Session),
) -> Weeks {
    const DAYS: u32 = 6;
    let count = std::sync::atomic::AtomicUsize::new(0);
    let clock = Arc::new(std::sync::OnceLock::<Arc<ManualClock>>::new());
    let in_time = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (time, asked) = (clock.clone(), in_time.clone());
    let env = RealEnv::new(EN, move |req| match req.purpose {
        Purpose::Decision => {
            let now = time.get().map_or(0, |clock| clock.now_unix_ms());
            if now < START_MS + u64::from(DAYS) * DAY {
                asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            let count = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let next = format!(r#""next_consult_minutes":{minutes}"#);
            let text = answer.text(count + 1);
            Ok(text.replace(r#""next_consult_minutes":5"#, &next))
        }
        _ => crate::executor::good_model(req),
    });
    clock.set(env.clock.clone()).ok().unwrap();
    std::fs::write(env.dir.path().join("consult_pace"), pace).unwrap();
    let hwd = setup_real_hwd(env.dir.path(), Goal::HighestPerformance).await;
    for value in [-5, -10] {
        keep_real_step(&hwd, &[(&co(0), value)]).await;
    }
    let mut scene = Scene::unstarted(env, hwd, TestMode::IdleOnly);
    let mut session = scene.session(&[&co(1)], ALL_CORE).await;
    core_trial_that_never_fits(&mut session);
    session.next_consult_minutes = Some(minutes);
    if !waits {
        session.trial = None;
    }
    edit(&mut session);
    scene.save(&session);
    let (loads, _) = live(&mut scene, hourly(4), DAYS, None).await;
    let asked = vec![in_time.load(std::sync::atomic::Ordering::SeqCst)];
    Weeks {
        scene,
        asked,
        loads,
    }
}

/// A refused answer is asked again at once a few times, and then only when the
/// next question is due. The trial that goes on in every pause is no progress
/// that begins the count anew.
#[tokio::test(flavor = "multi_thread")]
async fn refusals_beside_a_core_trial_that_never_fits_bring_no_more_questions() {
    for answer in [Answer::OutOfRange, Answer::FinishesUnkept] {
        for pace in ["gradual", "frequent"] {
            let mut asked = Vec::new();
            for waits in [false, true] {
                let weeks = six_days_of(answer, (pace, 120), waits, |_| ()).await;
                let mut its = weeks.scene.env.consults();
                its.truncate(weeks.asked[0]);
                asked.push(its);
            }
            let repeats = |i: usize| {
                let asked: &Vec<ConsultContext> = &asked[i];
                let at_once = |c: &&ConsultContext| c.reasons.contains(&ConsultReason::Rejected);
                asked.iter().filter(at_once).count()
            };
            let case = format!(
                "{answer:?}, {pace}: {} with {} repeats, and {} with {}",
                asked[0].len(),
                repeats(0),
                asked[1].len(),
                repeats(1)
            );
            assert!(asked[0].len() > 6, "{case}");
            assert_eq!(repeats(0), 2, "{case}");
            assert_eq!(repeats(1), 2, "{case}");
            assert!(asked[1].len() <= asked[0].len() + 1, "{case}");
        }
    }
}

/// The question that is due comes at the very moment the trial counts as one
/// that fits no pause, and its answer changes the trial or the plan.
async fn the_due_retest_is_made(answer: Answer, pace: &str) {
    for (minutes, phase) in [(30, 0), (120, 1)] {
        let weeks = six_days_of(answer, (pace, minutes), true, |s| {
            s.co_recheck = true;
            s.phase_index = phase;
        })
        .await;
        let session = weeks.scene.env.session();
        let case = format!(
            "{answer:?}, {pace} {minutes}, phase {phase}: {:?} {:?}",
            weeks.asked, weeks.loads
        );
        assert!(!session.co_recheck, "{case}");
        assert!(session.trial.is_some(), "{case}");
        // The model knows of the trial with every question, and
        // hears of returns only where the trial itself was cut.
        let asked = weeks.scene.env.consults();
        let after = asked.iter().filter(|c| !c.trial_after_retest.is_empty());
        assert!(after.count() > 0, "{case}");
        for c in &asked {
            let returns = c.idle_trial_returns.is_some();
            assert_eq!(returns, c.trial_after_retest.is_empty(), "{case}");
        }
        // The trial has its turn again after it.
        assert!(weeks.loads["p1"].1 > 6, "{case}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_due_retest_is_made_though_the_model_gives_another_value_each_time() {
    for pace in ["frequent", "gradual", "rare"] {
        the_due_retest_is_made(Answer::OtherValue, pace).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_due_retest_is_made_though_the_model_gives_another_plan_each_time() {
    for pace in ["frequent", "gradual", "rare"] {
        the_due_retest_is_made(Answer::OtherPlan, pace).await;
    }
}

/// A limit trial that is held until the user was seen holds the re-test of the
/// kept values up, but not a core trial that lets the re-test go first.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_limit_trial_does_not_block_a_core_trial_that_never_fitted() {
    for retest in [false, true] {
        let scene = Scene::new(TestMode::IdleOnly, &[&co(1)], Vec::new()).await;
        keep_real_step(&scene.hwd, &[(&co(0), -5)]).await;
        let mut session = scene.session(&[&co(1)], ALL_CORE).await;
        core_trial_that_never_fits(&mut session);
        let mut plan = session.plan.take().unwrap();
        plan.phases[0].knobs.push(id(REAL_PPT));
        session.plan = Some(plan);
        session.co_recheck = retest;
        session.load_trial = Some(waiting_ppt_trial());
        session.slot_held = true;
        let trial = session.trial.as_mut().unwrap();
        trial.returns.in_a_row = 3;
        trial.returns.needs_ms = 5 * MINUTE;
        scene.save(&session);
        scene.away();
        let h = scene.spawn();
        pass_time(&h, 10 * HOUR).await;
        h.close().await;
        let session = scene.env.session();
        assert!(scene.passed(&co(1), -5), "re-test due {retest}");
        // It is still held, and the re-test waits for it as before.
        assert!(session.slot_held && session.load_trial.is_some());
        assert_eq!(session.co_recheck, retest);
    }
}

//! How long the brain waits for the next consultation while consulting leads
//! to nothing, with the simulated clock.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use aituner_ai::testing::FakeProvider;
use aituner_ai::{AiError, CompletionRequest, ConsultContext, ConsultReason, Purpose};
use aituner_brain::{
    BenchError, Clock, Command, HistoryStore, IdleGate, ManualClock, PaceSetting, Session,
};
use aituner_platform::{Activity, KernelError, KernelErrorKind};
use aituner_schema::{ConsultPace, Goal, KnobChange, Stage, TestMode};
use tokio::sync::mpsc;

use crate::executor::{
    Answer, C0, Parts, Rig, START_MS, config, consult_of, decision, plan_json, plan_over,
};
use crate::support::{ExecHarness, FakeActivity, FakeAwake, ScriptedBench, SimHwd};
use crate::trial::{act, goal_set, planned};

const MINUTE: u64 = 60_000;
const ASKED: u64 = 30;
const PACES: [ConsultPace; 3] = [
    ConsultPace::Frequent,
    ConsultPace::Gradual,
    ConsultPace::Rare,
];
const MODES: [TestMode; 2] = [TestMode::NormalUse, TestMode::IdleOnly];

/// What the model said, and when: the time of every consultation.
#[derive(Clone, Default)]
struct Recorder {
    times: Arc<Mutex<Vec<u64>>>,
    /// The number of consultations in a row that led to nothing, as the
    /// saved session held it when each consultation was asked for: the
    /// outcome of the one before.
    idle: Arc<Mutex<Vec<u32>>>,
    clock: Arc<OnceLock<Arc<ManualClock>>>,
    db: Arc<OnceLock<PathBuf>>,
    /// The way to send a command from inside the model's answer; used once.
    commands: Arc<Mutex<Option<mpsc::Sender<Command>>>>,
    /// What the model proposes as a plan, if not the usual one-phase plan.
    plan: Arc<Mutex<Option<String>>>,
    pace: Arc<Mutex<Option<Arc<PaceSetting>>>>,
}

impl Recorder {
    /// Tells the recorder whose clock to read, once the rig exists.
    fn attach(&self, rig: &Rig) {
        let _ = self.clock.set(rig.clock.clone());
        let _ = self.db.set(rig.db());
    }

    fn times(&self) -> Vec<u64> {
        self.times.lock().unwrap().clone()
    }

    fn idle(&self) -> Vec<u32> {
        self.idle.lock().unwrap().clone()
    }

    fn now(&self) -> u64 {
        self.clock.get().expect("attached").now_unix_ms()
    }

    /// A model whose consultations all lead to nothing, unless `script`
    /// answers otherwise for its `n`th consultation (from 0).
    fn model(
        &self,
        mode: TestMode,
        script: impl Fn(usize, &ConsultContext) -> Option<Answer> + Send + Sync + 'static,
    ) -> FakeProvider {
        let recorder = self.clone();
        FakeProvider::responder(move |request: &CompletionRequest| {
            if request.purpose != Purpose::Decision {
                let plan = recorder.plan.lock().unwrap().clone();
                return Ok(plan.unwrap_or_else(|| plan_json(Goal::CoolQuiet, mode, ASKED as u32)));
            }
            let now = recorder.now();
            let idle = HistoryStore::open(recorder.db.get().expect("attached"))
                .and_then(|store| store.load_session())
                .ok()
                .flatten()
                .map_or(0, |session| session.idle_consults);
            recorder.idle.lock().unwrap().push(idle);
            let n = {
                let mut times = recorder.times.lock().unwrap();
                times.push(now);
                times.len() - 1
            };
            script(n, &consult_of(request)).unwrap_or_else(|| Ok(decision("[]", "")))
        })
    }
}

fn start(mode: TestMode) -> Command {
    Command::Start {
        goal: Goal::CoolQuiet,
        test_mode: mode,
    }
}

/// Lets the simulated clock run until it is `minutes` past `from`.
async fn run_to(h: &ExecHarness, from: u64, minutes: u64) {
    let end = from + minutes * MINUTE;
    let wait = async {
        while h.clock.now_unix_ms() < end {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .expect("the clock reaches the time");
}

/// Minutes between the first consultation and each one.
fn offsets(times: &[u64]) -> Vec<u64> {
    times.iter().map(|t| (t - times[0]) / MINUTE).collect()
}

/// The parts of an executor in `mode`, with the daily limit lifted, so that
/// what is counted is the wait.
fn parts_of(rig: &Rig, hwd: &SimHwd, mode: TestMode, bench: ScriptedBench) -> Parts {
    let mut parts = rig.parts(hwd);
    parts.cfg.max_calls_per_day = u32::MAX;
    parts.bench = Box::new(bench);
    if mode == TestMode::IdleOnly {
        // The user is away all the time.
        let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
        parts.gate = Some(IdleGate::new(user, Arc::new(FakeAwake::default())));
    }
    parts
}

/// A rig with `model`, and the parts of its first executor.
async fn rig_with(
    recorder: &Recorder,
    mode: TestMode,
    model: FakeProvider,
    bench: ScriptedBench,
) -> (Rig, SimHwd, Parts) {
    let (rig, hwd) = Rig::new(model).await;
    recorder.attach(&rig);
    let parts = parts_of(&rig, &hwd, mode, bench);
    (rig, hwd, parts)
}

#[tokio::test]
async fn a_model_that_never_acts_is_asked_less_often_as_the_pace_says() {
    // A day of a model that leads to nothing, 30 minutes asked: each pace
    // in each test mode. The counts are what the model was asked in the 24
    // hours after its first consultation.
    let mut counted = Vec::new();
    for mode in MODES {
        for pace in PACES {
            let recorder = Recorder::default();
            let (rig, _hwd, parts) = rig_with(
                &recorder,
                mode,
                recorder.model(mode, |_, _| None),
                ScriptedBench::new(Vec::new()),
            )
            .await;
            rig.pace_in_advance(pace);
            let h = rig.spawn(parts);
            h.send(start(mode)).await;
            let started = h.clock.now_unix_ms();
            run_to(&h, started, 25 * 60).await;
            h.close().await;
            let times = recorder.times();
            let first = times[0];
            let within = times
                .iter()
                .filter(|t| **t < first + 24 * 60 * MINUTE)
                .count();
            let offs = offsets(&times);
            eprintln!(
                "pace {pace:?}, {mode:?}: {within} consultations in 24 h, at minutes {offs:?}"
            );
            counted.push((mode, pace, within));
        }
    }
    // The wait after the first idle consultation is the asked one for the
    // often and the growing pace, and 120 minutes for the rare one.
    let expected = |pace| match pace {
        ConsultPace::Frequent => 48,
        ConsultPace::Gradual => 9,
        ConsultPace::Rare => 6,
    };
    for (mode, pace, within) in counted {
        assert_eq!(within, expected(pace), "{pace:?} {mode:?}");
    }
}

/// Runs the model through `minutes` after its first consultation in `mode`
/// and gives what was recorded.
async fn day_of(rig: &Rig, parts: Parts, mode: TestMode, minutes: u64) -> ExecHarness {
    let h = rig.spawn(parts);
    h.send(start(mode)).await;
    run_to(&h, h.clock.now_unix_ms(), minutes).await;
    h
}

fn kernel_error(at_unix_ms: u64) -> KernelError {
    KernelError {
        kind: KernelErrorKind::Mce,
        at_unix_ms,
        line: "mce".into(),
        cpu: None,
    }
}

#[tokio::test]
async fn a_kernel_error_during_a_long_wait_is_consulted_at_once_within_the_asked_interval() {
    for mode in MODES {
        let recorder = Recorder::default();
        let mut bench = ScriptedBench::new(Vec::new());
        let log = bench.log();
        // The error is logged at the first look after the wait has grown
        // long, and is found by the next one.
        let injected = Arc::new(Mutex::new(None));
        let (clock, flag) = (recorder.clone(), injected.clone());
        bench.on_look(Box::new(move |_| {
            let mut at = flag.lock().unwrap();
            let first = clock.times().first().copied().unwrap_or(u64::MAX);
            if at.is_none() && clock.now() >= first.saturating_add(300 * MINUTE) {
                *at = Some(clock.now());
                // Stamped just after the look that is under way.
                log.lock().unwrap().push(kernel_error(clock.now() + 1));
            }
        }));
        let (rig, _hwd, parts) =
            rig_with(&recorder, mode, recorder.model(mode, |_, _| None), bench).await;
        rig.pace_in_advance(ConsultPace::Gradual);
        let h = day_of(&rig, parts, mode, 12 * 60).await;
        h.close().await;

        let error_at = injected.lock().unwrap().expect("the error was logged");
        let times = recorder.times();
        let found = times.iter().position(|t| *t > error_at).expect("consulted");
        let late = (times[found] - error_at) / MINUTE;
        eprintln!(
            "{mode:?}: error at minute {}, consulted {late} minutes later",
            (error_at - times[0]) / MINUTE
        );
        assert!(late <= ASKED, "{mode:?}: {late} minutes");
        assert_eq!(
            rig.consults()[found].reasons,
            [ConsultReason::ErrorEvent],
            "{mode:?}"
        );
        // The wait had grown when the error came, and the error was taken
        // up inside it; consulting about it starts the count again.
        let idle = recorder.idle();
        assert!(idle[found] >= 4, "{mode:?}: {idle:?}");
        assert_eq!(idle[found + 1], 0, "{mode:?}: {idle:?}");
    }
}

fn finish_c0_where_it_is() -> Answer {
    Ok(decision(
        "[]",
        &format!(r#","mark_done":[{{"knob":"{C0}","final":0}}]"#),
    ))
}

/// The plan the model proposes: a phase over `C0` and `core1`.
fn two_knobs() -> String {
    serde_json::to_string(&plan_over(&[C0, "cpu.co.core1"])).unwrap()
}

/// The plan the model proposes: a phase over `C0` and another over `core1`.
fn two_phases() -> String {
    let mut plan = plan_over(&[C0]);
    let mut second = plan.phases[0].clone();
    second.id = "next".into();
    second.knobs = vec!["cpu.co.core1".parse().unwrap()];
    plan.phases.push(second);
    serde_json::to_string(&plan).unwrap()
}

fn revised() -> String {
    let mut plan = plan_over(&[C0]);
    plan.phases[0].consult.after_minutes = 60;
    serde_json::to_string(&plan).unwrap()
}

/// Four consultations in a row lead to nothing, the fifth is `script`'s
/// answer. What the executor then holds as the count shows in `idle`.
async fn after_four_idle(
    plan: Option<String>,
    fifth: impl Fn(&Recorder) -> Option<Answer> + Send + Sync + 'static,
) -> (Recorder, Rig) {
    let recorder = Recorder::default();
    *recorder.plan.lock().unwrap() = plan;
    let seen = recorder.clone();
    let model = recorder.model(TestMode::NormalUse, move |n, _| {
        if n == 4 { fifth(&seen) } else { None }
    });
    let (rig, _hwd, parts) = rig_with(
        &recorder,
        TestMode::NormalUse,
        model,
        ScriptedBench::new(Vec::new()),
    )
    .await;
    rig.pace_in_advance(ConsultPace::Gradual);
    let h = day_of(&rig, parts, TestMode::NormalUse, 12 * 60).await;
    h.close().await;
    (recorder, rig)
}

#[tokio::test]
async fn the_count_goes_back_to_zero_on_a_trial() {
    let (recorder, _rig) = after_four_idle(None, |_| Some(act(-5))).await;
    assert_eq!(&recorder.idle()[..6], [0, 0, 1, 2, 3, 0]);
}

#[tokio::test]
async fn a_refusal_at_a_scheduled_consultation_counts_as_idle_and_its_quick_repeats_do_not_count() {
    let (recorder, rig) = after_four_idle(None, |_| Some(act(-41))).await;
    // The fifth consultation was refused; the quick repeat that follows
    // neither adds to the count nor takes it back to zero.
    assert_eq!(&recorder.idle()[..7], [0, 0, 1, 2, 3, 4, 4]);
    assert_eq!(rig.consults()[5].reasons, [ConsultReason::Rejected]);
}

#[tokio::test]
async fn the_count_goes_back_to_zero_on_a_finished_knob() {
    let (recorder, _rig) =
        after_four_idle(Some(two_knobs()), |_| Some(finish_c0_where_it_is())).await;
    let (idle, times) = (recorder.idle(), recorder.times());
    assert_eq!(&idle[..6], [0, 0, 1, 2, 3, 0]);
    // Nothing but the time is the reason of the next one, and it comes after
    // the interval the model asked for.
    assert_eq!((times[5] - times[4]) / MINUTE, ASKED);
}

#[tokio::test]
async fn the_count_goes_back_to_zero_on_a_move_to_another_phase() {
    let (recorder, rig) =
        after_four_idle(Some(two_phases()), |_| Some(finish_c0_where_it_is())).await;
    assert_eq!(&recorder.idle()[..6], [0, 0, 1, 2, 3, 0]);
    assert_eq!(rig.consults()[5].reasons, [ConsultReason::PhaseStart]);
}

#[tokio::test]
async fn the_count_goes_back_to_zero_on_a_revision_of_the_plan() {
    let (recorder, _rig) = after_four_idle(None, |_| {
        Some(Ok(decision(
            "[]",
            &format!(r#","plan_revision":{}"#, revised()),
        )))
    })
    .await;
    let (idle, times) = (recorder.idle(), recorder.times());
    assert_eq!(&idle[..6], [0, 0, 1, 2, 3, 0]);
    // The revision asks for 60 minutes.
    assert_eq!((times[5] - times[4]) / MINUTE, 60);
}

#[tokio::test]
async fn the_count_goes_back_to_zero_on_a_start_by_the_user() {
    let (recorder, _rig) = after_four_idle(None, |_| None).await;
    // Without the start the count keeps growing.
    assert_eq!(&recorder.idle()[..6], [0, 0, 1, 2, 3, 4]);

    let recorder = Recorder::default();
    let (seen, tell) = (recorder.clone(), recorder.clone());
    let model = recorder.model(TestMode::NormalUse, move |n, _| {
        if n == 4
            && let Some(commands) = seen.commands.lock().unwrap().take()
        {
            commands.try_send(start(TestMode::NormalUse)).unwrap();
        }
        None
    });
    let (rig, _hwd, parts) = rig_with(
        &recorder,
        TestMode::NormalUse,
        model,
        ScriptedBench::new(Vec::new()),
    )
    .await;
    rig.pace_in_advance(ConsultPace::Gradual);
    let h = rig.spawn(parts);
    *tell.commands.lock().unwrap() = Some(h.commands.clone());
    h.send(start(TestMode::NormalUse)).await;
    run_to(&h, h.clock.now_unix_ms(), 12 * 60).await;
    h.close().await;
    assert_eq!(&recorder.idle()[..6], [0, 0, 1, 2, 3, 0]);
}

#[tokio::test]
async fn a_restart_in_the_middle_of_a_long_wait_keeps_the_count() {
    for mode in MODES {
        let recorder = Recorder::default();
        let (rig, hwd, parts) = rig_with(
            &recorder,
            mode,
            recorder.model(mode, |_, _| None),
            ScriptedBench::new(Vec::new()),
        )
        .await;
        rig.pace_in_advance(ConsultPace::Gradual);
        let h = rig.spawn(parts);
        h.send(start(mode)).await;
        while recorder.times().len() < 5 {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
        h.close().await;
        // Four consultations in a row led to nothing; the 240 minutes the
        // pace asks for now have not passed.
        assert_eq!(rig.session().idle_consults, 4, "{mode:?}");
        assert!(rig.session().pending_reasons.is_empty());

        let h = rig.spawn(parts_of(&rig, &hwd, mode, ScriptedBench::new(Vec::new())));
        run_to(&h, h.clock.now_unix_ms(), 6 * 60).await;
        h.close().await;
        let (times, idle) = (recorder.times(), recorder.idle());
        assert_eq!(idle[5], 4, "{mode:?}: {idle:?}");
        assert_eq!((times[5] - times[4]) / MINUTE, 240, "{mode:?}");
    }
}

#[tokio::test]
async fn a_change_of_pace_applies_to_the_wait_in_progress_and_keeps_the_count() {
    for mode in MODES {
        let recorder = Recorder::default();
        let mut bench = ScriptedBench::new(Vec::new());
        // At the first look after minute 270, in the middle of the wait of
        // 240 minutes that began at minute 150, the user asks for the often
        // pace.
        let (clock, slot) = (recorder.clone(), recorder.pace.clone());
        let changed = Arc::new(Mutex::new(None));
        let at = changed.clone();
        bench.on_look(Box::new(move |_| {
            let first = clock.times().first().copied().unwrap_or(u64::MAX);
            let mut at = at.lock().unwrap();
            if at.is_none() && clock.now() >= first.saturating_add(270 * MINUTE) {
                *at = Some(clock.now());
                let pace = slot.lock().unwrap().clone().expect("running");
                pace.set(ConsultPace::Frequent).unwrap();
            }
        }));
        let (rig, _hwd, parts) =
            rig_with(&recorder, mode, recorder.model(mode, |_, _| None), bench).await;
        rig.pace_in_advance(ConsultPace::Rare);
        let h = rig.spawn(parts);
        *recorder.pace.lock().unwrap() = Some(rig.pace());
        h.send(start(mode)).await;
        run_to(&h, h.clock.now_unix_ms(), 8 * 60).await;
        h.close().await;

        let changed_at = changed.lock().unwrap().expect("the pace was changed");
        let (times, idle) = (recorder.times(), recorder.idle());
        eprintln!("{mode:?}: consultations at {:?}", offsets(&times));
        // The rare pace waited 120 and then 240 minutes; the often pace asks
        // again at the next look, and the count it had goes on.
        assert_eq!(&offsets(&times)[..3], [0, 30, 150], "{mode:?}");
        assert!(
            times[3] >= changed_at && times[3] - changed_at <= ASKED * MINUTE,
            "{mode:?}"
        );
        assert!((times[3] - times[0]) / MINUTE < 390, "{mode:?}");
        assert_eq!(idle[3], 2, "{mode:?}: {idle:?}");
        assert_eq!(idle[4], 3, "{mode:?}: {idle:?}");
        assert_eq!((times[4] - times[3]) / MINUTE, ASKED, "{mode:?}");
    }
}

#[tokio::test]
async fn a_change_of_pace_does_not_interrupt_a_trial_or_the_baseline() {
    for mode in MODES {
        let recorder = Recorder::default();
        let mut bench = ScriptedBench::new(Vec::new());
        let slot = recorder.pace.clone();
        let changes = Arc::new(Mutex::new(Vec::new()));
        let seen = changes.clone();
        bench.on_run(Box::new(move |run| {
            // The first run of the baseline, and the first run of the phase
            // that the trial is made in.
            let first_of_its_kind = {
                let mut seen = seen.lock().unwrap();
                let new = !seen.contains(&run.phase_id);
                if new {
                    seen.push(run.phase_id.clone());
                }
                new
            };
            if first_of_its_kind && let Some(pace) = slot.lock().unwrap().clone() {
                let next = if seen.lock().unwrap().len() == 1 {
                    ConsultPace::Rare
                } else {
                    ConsultPace::Frequent
                };
                pace.set(next).unwrap();
            }
        }));
        let model = recorder.model(mode, |n, _| (n == 0).then(|| act(-5)));
        let (rig, hwd, parts) = rig_with(&recorder, mode, model, bench).await;
        let h = rig.spawn(parts);
        *recorder.pace.lock().unwrap() = Some(rig.pace());
        h.send(start(mode)).await;
        run_to(&h, h.clock.now_unix_ms(), 6 * 60).await;
        h.close().await;

        assert_eq!(
            changes.lock().unwrap().len(),
            2,
            "{mode:?}: baseline and trial both ran"
        );
        // The baseline ended in a plan, and the trial in a kept value.
        assert_eq!(rig.plans(), 1, "{mode:?}");
        assert_eq!(
            hwd.sim.value(&"cpu.co.core0".parse().unwrap()),
            -5,
            "{mode:?}"
        );
        assert_eq!(
            rig.consults()[1].reasons,
            [ConsultReason::TrialPassed],
            "{mode:?}"
        );
        assert_eq!(rig.pace().current(), ConsultPace::Frequent);
    }
}

#[tokio::test]
async fn a_log_that_cannot_be_read_between_consultations_neither_consults_nor_spins() {
    let recorder = Recorder::default();
    let mut bench = ScriptedBench::new(Vec::new());
    for _ in 0..12 {
        bench.push_errors_since(Err(BenchError::CutShort));
    }
    let (rig, _hwd, parts) = rig_with(
        &recorder,
        TestMode::NormalUse,
        recorder.model(TestMode::NormalUse, |_, _| None),
        bench,
    )
    .await;
    rig.pace_in_advance(ConsultPace::Gradual);
    let h = day_of(&rig, parts, TestMode::NormalUse, 10 * 60).await;
    h.close().await;
    // As without the failures: they change nothing about when it asks.
    assert_eq!(&offsets(&recorder.times())[..6], [0, 30, 60, 120, 240, 480]);
}

#[tokio::test]
async fn the_daily_limit_still_holds_for_the_often_pace() {
    let recorder = Recorder::default();
    let (rig, hwd) = Rig::new(recorder.model(TestMode::NormalUse, |_, _| None)).await;
    recorder.attach(&rig);
    rig.pace_in_advance(ConsultPace::Frequent);
    // The default limit of the config.
    let mut parts = rig.parts(&hwd);
    parts.bench = Box::new(ScriptedBench::new(Vec::new()));
    assert_eq!(parts.cfg.max_calls_per_day, 48);
    let h = rig.spawn(parts);
    h.send(start(TestMode::NormalUse)).await;
    // Two UTC days from the start, a little over.
    run_to(&h, START_MS, 2 * 24 * 60).await;
    h.close().await;

    let store = rig.store();
    let day = 86_400_000;
    let first_day = START_MS - START_MS % day;
    let per_day: Vec<u32> = (0..3)
        .map(|d| store.calls_on_day(first_day + d * day).unwrap())
        .collect();
    eprintln!("calls per day: {per_day:?}");
    assert!(per_day.iter().all(|calls| *calls <= 48), "{per_day:?}");
    // It was held back, not just never reached: the often pace would have
    // made 49 calls in the first day (the plan and 48 consultations).
    assert!(per_day[0] >= 45 && per_day[1] >= 45, "{per_day:?}");
}

#[tokio::test]
async fn the_observation_goes_on_in_slices_of_the_asked_interval_during_a_long_wait() {
    let recorder = Recorder::default();
    let bench = ScriptedBench::new(Vec::new());
    let runs = bench.runs();
    let (rig, _hwd, parts) = rig_with(
        &recorder,
        TestMode::NormalUse,
        recorder.model(TestMode::NormalUse, |_, _| None),
        bench,
    )
    .await;
    rig.pace_in_advance(ConsultPace::Rare);
    let h = day_of(&rig, parts, TestMode::NormalUse, 10 * 60).await;
    h.close().await;

    // Without an artificial load, in the phase the plan is in.
    let watched: Vec<Duration> = runs
        .lock()
        .unwrap()
        .iter()
        .filter(|run| run.phase_id == "co" && !run.load)
        .map(|run| run.duration)
        .collect();
    let longest = watched.iter().max().copied().unwrap_or_default();
    let total: Duration = watched.iter().sum();
    eprintln!(
        "{} observation runs, the longest {longest:?}, {total:?} in all",
        watched.len()
    );
    assert!(longest <= Duration::from_secs(ASKED * 60), "{longest:?}");
    // The consultations are at minutes 0, 30, 150 and 390: all of the time
    // up to the last of them is watched.
    assert!(total >= Duration::from_secs(380 * 60), "{total:?}");
}

/// The answer of a model that does nothing and asks again in `asked` minutes.
fn asking(asked: u32) -> Option<Answer> {
    Some(Ok(decision(
        "[]",
        &format!(r#","next_consult_minutes":{asked}"#),
    )))
}

/// A session whose plan is finished, as the model last asked to be consulted
/// again in `asked` minutes, saved in the store of `rig`.
async fn monitoring_since_now(rig: &Rig, hwd: &SimHwd, asked: u32) {
    let seq = goal_set(hwd).await;
    let session = Session {
        next_consult_minutes: Some(asked),
        phase_index: 1,
        stage: Stage::Monitoring,
        done_knobs: vec![C0.parse().unwrap()],
        ..planned(seq, &[C0])
    };
    rig.store().save_session(&session).unwrap();
}

#[tokio::test]
async fn a_kernel_error_while_monitoring_is_consulted_within_the_asked_interval() {
    for asked in [5u32, 15, 30] {
        let recorder = Recorder::default();
        let mut bench = ScriptedBench::new(Vec::new());
        let log = bench.log();
        let injected = Arc::new(Mutex::new(None));
        let (clock, flag) = (recorder.clone(), injected.clone());
        bench.on_look(Box::new(move |_| {
            let mut at = flag.lock().unwrap();
            if at.is_none() && clock.now() >= START_MS + 400 * MINUTE {
                *at = Some(clock.now());
                log.lock().unwrap().push(kernel_error(clock.now() + 1));
            }
        }));
        let model = recorder.model(TestMode::NormalUse, move |_, _| asking(asked));
        let (rig, hwd, parts) = rig_with(&recorder, TestMode::NormalUse, model, bench).await;
        monitoring_since_now(&rig, &hwd, asked).await;
        let h = rig.spawn(parts);
        run_to(&h, START_MS, 16 * 60).await;
        h.close().await;

        let error_at = injected.lock().unwrap().expect("the error was logged");
        let times = recorder.times();
        let found = times.iter().position(|t| *t > error_at).expect("consulted");
        let late = (times[found] - error_at) / MINUTE;
        eprintln!("monitoring, asked {asked}: consulted {late} minutes after the error");
        assert!(late <= u64::from(asked), "asked {asked}: {late} minutes");
        assert_eq!(rig.consults()[found].reasons, [ConsultReason::Monitoring]);
    }
}

#[tokio::test]
async fn a_change_of_pace_while_monitoring_is_taken_up_at_a_look_within_the_asked_interval() {
    let recorder = Recorder::default();
    let mut bench = ScriptedBench::new(Vec::new());
    let (clock, slot) = (recorder.clone(), recorder.pace.clone());
    let changed = Arc::new(Mutex::new(None));
    let at = changed.clone();
    let looks = Arc::new(Mutex::new(Vec::new()));
    let seen = looks.clone();
    bench.on_look(Box::new(move |_| {
        seen.lock().unwrap().push(clock.now());
        let mut at = at.lock().unwrap();
        if at.is_none() && clock.now() >= START_MS + 255 * MINUTE {
            *at = Some(clock.now());
            let pace = slot.lock().unwrap().clone().expect("running");
            pace.set(ConsultPace::Frequent).unwrap();
        }
    }));
    let model = recorder.model(TestMode::NormalUse, |_, _| asking(30));
    let (rig, hwd, mut parts) = rig_with(&recorder, TestMode::NormalUse, model, bench).await;
    // The rounds of monitoring are far apart: the asked interval, not this,
    // must decide when it looks.
    parts.cfg.monitor_interval = Duration::from_secs(100 * 60);
    rig.pace_in_advance(ConsultPace::Rare);
    monitoring_since_now(&rig, &hwd, 30).await;
    let h = rig.spawn(parts);
    *recorder.pace.lock().unwrap() = Some(rig.pace());
    run_to(&h, START_MS, 8 * 60).await;
    h.close().await;

    let changed_at = changed.lock().unwrap().expect("the pace was changed");
    let times = recorder.times();
    let offs: Vec<u64> = times.iter().map(|t| (t - START_MS) / MINUTE).collect();
    eprintln!(
        "monitoring, consultations at {offs:?}, changed at {}",
        (changed_at - START_MS) / MINUTE
    );
    // Rare: minute 30, then 120 and 240 minutes after; the change is made
    // inside the wait that ends at 390 and is taken up at once.
    assert_eq!(&offs[..2], [30, 150]);
    assert!(
        times[2] >= changed_at && times[2] - changed_at <= 30 * MINUTE,
        "{offs:?}"
    );
    // Every look is within the asked interval of the one before, however
    // long the rounds of monitoring would be.
    let looks = looks.lock().unwrap().clone();
    let widest = looks
        .windows(2)
        .map(|w| (w[1] - w[0]) / MINUTE)
        .max()
        .unwrap();
    assert!(widest <= 30, "widest gap between looks {widest} minutes");
}

#[tokio::test]
async fn what_the_daemon_logs_without_a_reason_of_its_own_is_told_at_the_asked_interval() {
    let recorder = Recorder::default();
    let mut bench = ScriptedBench::new(Vec::new());
    // The user keeps a value by hand at the first look after minute 500,
    // in the middle of a wait of 240 minutes. The daemon logs it, and asks
    // for no consultation.
    let told = Arc::new(Mutex::new(None));
    let seen = told.clone();
    let model = recorder.model(TestMode::NormalUse, move |_, context| {
        if !context.events.is_empty() && seen.lock().unwrap().is_none() {
            *seen.lock().unwrap() = Some(format!("{:?}", context.events));
        }
        None
    });
    let (rig, hwd, mut parts) = rig_with(
        &recorder,
        TestMode::NormalUse,
        model,
        ScriptedBench::new(Vec::new()),
    )
    .await;
    let _ = &mut parts;
    let seq = goal_set(&hwd).await;
    rig.store()
        .save_session(&Session {
            next_consult_minutes: Some(30),
            ..planned(seq, &[C0])
        })
        .unwrap();
    let (clock, core) = (recorder.clone(), hwd.hwd.clone());
    let kept = Arc::new(Mutex::new(None));
    let at = kept.clone();
    bench.on_look(Box::new(move |_| {
        let mut at = at.lock().unwrap();
        if at.is_none() && clock.now() >= START_MS + 500 * MINUTE {
            *at = Some(clock.now());
            let mut core = core.try_lock().expect("the daemon is idle");
            let change = [KnobChange {
                knob: "cpu.co.core1".parse().unwrap(),
                value: -5,
            }];
            core.apply_candidate(&change, Instant::now()).unwrap();
            core.promote_candidate(Instant::now()).unwrap();
        }
    }));
    parts.bench = Box::new(bench);
    rig.pace_in_advance(ConsultPace::Gradual);
    let h = rig.spawn(parts);
    run_to(&h, START_MS, 14 * 60).await;
    h.close().await;

    let kept_at = kept.lock().unwrap().expect("the value was kept");
    let times = recorder.times();
    let offs: Vec<u64> = times.iter().map(|t| (t - START_MS) / MINUTE).collect();
    eprintln!(
        "consultations at {offs:?}, kept at {}",
        (kept_at - START_MS) / MINUTE
    );
    assert!(told.lock().unwrap().is_some(), "the model was never told");
    // The consultation after the event comes one asked interval after the
    // one before it, not when the grown wait ends.
    let next = times.iter().find(|t| **t >= kept_at).unwrap();
    assert!(next - kept_at <= 30 * MINUTE, "{offs:?}");
}

/// How many times a model that always answers with `extra` (fields of a
/// decision) is consulted in the 24 hours after its first consultation, with
/// the plan in a phase or finished, 30 minutes asked and the gradual pace.
async fn consultations_of(extra: String, monitoring: bool) -> usize {
    consultations_of_each(move |_| extra.clone(), monitoring).await
}

/// The same, with the fields of the `n`th answer made by `extra`.
async fn consultations_of_each(
    extra: impl Fn(usize) -> String + Send + Sync + 'static,
    monitoring: bool,
) -> usize {
    let recorder = Recorder::default();
    let model = recorder.model(TestMode::NormalUse, move |n, _| {
        Some(Ok(decision(
            "[]",
            &format!(r#"{},"next_consult_minutes":30"#, extra(n)),
        )))
    });
    let (rig, hwd, parts) = rig_with(
        &recorder,
        TestMode::NormalUse,
        model,
        ScriptedBench::new(Vec::new()),
    )
    .await;
    if monitoring {
        monitoring_since_now(&rig, &hwd, 30).await;
    } else {
        let seq = goal_set(&hwd).await;
        let session = Session {
            next_consult_minutes: Some(30),
            ..planned(seq, &[C0])
        };
        rig.store().save_session(&session).unwrap();
    }
    rig.pace_in_advance(ConsultPace::Gradual);
    let h = rig.spawn(parts);
    run_to(&h, START_MS, 26 * 60).await;
    h.close().await;
    let times = recorder.times();
    let within = times
        .iter()
        .filter(|t| **t < times[0] + 24 * 60 * MINUTE)
        .count();
    eprintln!("monitoring {monitoring}: {within} consultations in 24 h");
    within
}

#[tokio::test]
async fn finishing_a_knob_again_while_monitoring_is_still_an_idle_consultation() {
    let again = format!(r#","mark_done":[{{"knob":"{C0}","final":0}}]"#);
    assert_eq!(consultations_of(again, true).await, 9);
}

#[tokio::test]
async fn a_revision_equal_to_the_plan_is_still_an_idle_consultation() {
    let same = format!(
        r#","plan_revision":{}"#,
        serde_json::to_string(&plan_over(&[C0])).unwrap()
    );
    for monitoring in [true, false] {
        assert_eq!(
            consultations_of(same.clone(), monitoring).await,
            9,
            "monitoring {monitoring}"
        );
    }
}

/// Consultations in the 24 hours after the first one, of a model that always
/// answers with `answer`, in a phase that asks again after 30 minutes.
async fn consultations_in_a_phase(answer: fn() -> Answer, pace: ConsultPace) -> (usize, Vec<u64>) {
    let recorder = Recorder::default();
    let model = recorder.model(TestMode::NormalUse, move |_, _| Some(answer()));
    let (rig, _hwd, parts) = rig_with(
        &recorder,
        TestMode::NormalUse,
        model,
        ScriptedBench::new(Vec::new()),
    )
    .await;
    rig.pace_in_advance(pace);
    let h = day_of(&rig, parts, TestMode::NormalUse, 26 * 60).await;
    h.close().await;
    let times = recorder.times();
    let within = times
        .iter()
        .filter(|t| **t < times[0] + 24 * 60 * MINUTE)
        .count();
    (within, offsets(&times))
}

fn refused_value() -> Answer {
    act(-41)
}

fn refused_wait() -> Answer {
    Ok(decision("[]", r#","next_consult_minutes":720"#))
}

#[tokio::test]
async fn a_model_that_keeps_being_refused_is_asked_less_often_too() {
    // The quick repeats right after a refusal are three in the first round
    // and do not count; every scheduled consultation that ends in a refusal
    // does.
    for (name, answer) in [
        ("a refused value", refused_value as fn() -> Answer),
        ("a refused wait", refused_wait),
    ] {
        for (pace, expected) in [
            (ConsultPace::Frequent, 50),
            (ConsultPace::Gradual, 11),
            (ConsultPace::Rare, 8),
        ] {
            let (within, offs) = consultations_in_a_phase(answer, pace).await;
            eprintln!("{name}, {pace:?}: {within} consultations in 24 h, at minutes {offs:?}");
            assert_eq!(within, expected, "{name}, {pace:?}");
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Blocker {
    RefusedKey,
    FailedExam,
}

/// The plan is finished, a consultation is overdue, the kept values are to be
/// tested again, and the model cannot be asked until the user starts again.
/// Gives how often the log was looked at in six simulated hours, and
/// whether the model was asked at once after the start.
async fn looks_while_blocked(blocker: Blocker, tuned_core: bool, user_present: bool) -> usize {
    let model = FakeProvider::responder(|request: &CompletionRequest| {
        if request.purpose == Purpose::Plan {
            return crate::executor::good_model(request);
        }
        Err(AiError::Http {
            status: 402,
            body: "pay".into(),
        })
    });
    let (rig, hwd) = Rig::new(model).await;
    let seq = goal_set(&hwd).await;
    if tuned_core {
        let mut core = hwd.hwd.lock().await;
        let change = [KnobChange {
            knob: C0.parse().unwrap(),
            value: -5,
        }];
        core.apply_candidate(&change, Instant::now()).unwrap();
        core.promote_candidate(Instant::now()).unwrap();
    }
    let session = Session {
        next_consult_minutes: Some(30),
        phase_index: 1,
        stage: Stage::Monitoring,
        done_knobs: vec![C0.parse().unwrap()],
        co_recheck: true,
        pending_reasons: vec![ConsultReason::Scheduled],
        ..planned(seq, &[C0])
    };
    rig.store().save_session(&session).unwrap();
    if let Blocker::FailedExam = blocker {
        let cfg = config();
        rig.store()
            .record_qualification(
                &cfg.provider,
                &cfg.model,
                false,
                true,
                "failed",
                START_MS + 1,
            )
            .unwrap();
    }
    let mut bench = ScriptedBench::new(Vec::new());
    let looks = Arc::new(Mutex::new(0usize));
    let counted = looks.clone();
    bench.on_look(Box::new(move |_| *counted.lock().unwrap() += 1));
    let mut parts = rig.parts(&hwd);
    parts.bench = Box::new(bench);
    let user = Arc::new(FakeActivity::new(if user_present {
        Activity::Active
    } else {
        Activity::Idle { since_unix_ms: 1 }
    }));
    parts.gate = Some(IdleGate::new(user, Arc::new(FakeAwake::default())));
    let h = rig.spawn(parts);

    // Six simulated hours, or an executor that does not let time pass.
    let end = START_MS + 6 * 60 * MINUTE;
    let counting = looks.clone();
    let wait = async {
        while h.clock.now_unix_ms() < end && *counting.lock().unwrap() < 2_000 {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .expect("six hours or two thousand looks");
    let counted = *looks.lock().unwrap();
    let asked_before = rig.requests();

    // A start asks the model at once.
    h.send(start(TestMode::NormalUse)).await;
    let wait = async {
        while rig.requests() == asked_before {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .unwrap_or_else(|_| panic!("{blocker:?}: the model was not asked after the start"));
    h.close().await;
    counted
}

#[tokio::test]
async fn a_blocked_model_while_monitoring_does_not_make_the_brain_look_without_waiting() {
    let mut all = Vec::new();
    for blocker in [Blocker::RefusedKey, Blocker::FailedExam] {
        for (tuned_core, user_present) in [(false, false), (true, true)] {
            let looks = looks_while_blocked(blocker, tuned_core, user_present).await;
            eprintln!(
                "{blocker:?}, tuned core {tuned_core}, user present {user_present}: {looks} looks in six hours"
            );
            all.push((blocker, tuned_core, user_present, looks));
        }
    }
    // One every asked interval, which is 30 minutes, and none without a wait.
    for (blocker, tuned_core, user_present, looks) in all {
        assert!(
            (5..=14).contains(&looks),
            "{blocker:?}, tuned core {tuned_core}, user present {user_present}: {looks} looks"
        );
    }
}

#[tokio::test]
async fn the_test_of_the_kept_values_waits_for_the_user_in_slices_of_the_asked_interval() {
    // The plan is finished, the kept values are to be tested again and the
    // user is at the computer: the wait for them is a round of monitoring
    // at the time, and the log is looked at as often as the model asked.
    let recorder = Recorder::default();
    let mut bench = ScriptedBench::new(Vec::new());
    let log = bench.log();
    let looks = Arc::new(Mutex::new(Vec::new()));
    let injected = Arc::new(Mutex::new(None));
    let (clock, seen, flag) = (recorder.clone(), looks.clone(), injected.clone());
    bench.on_look(Box::new(move |_| {
        seen.lock().unwrap().push(clock.now());
        let mut at = flag.lock().unwrap();
        if at.is_none() && clock.now() >= START_MS + 400 * MINUTE {
            *at = Some(clock.now());
            log.lock().unwrap().push(kernel_error(clock.now() + 1));
        }
    }));
    let model = recorder.model(TestMode::NormalUse, |_, _| asking(30));
    let (rig, hwd, mut parts) = rig_with(&recorder, TestMode::NormalUse, model, bench).await;
    let seq = goal_set(&hwd).await;
    {
        let mut core = hwd.hwd.lock().await;
        let change = [KnobChange {
            knob: C0.parse().unwrap(),
            value: -5,
        }];
        core.apply_candidate(&change, Instant::now()).unwrap();
        core.promote_candidate(Instant::now()).unwrap();
    }
    let session = Session {
        next_consult_minutes: Some(30),
        phase_index: 1,
        stage: Stage::Monitoring,
        done_knobs: vec![C0.parse().unwrap()],
        co_recheck: true,
        ..planned(seq, &[C0])
    };
    rig.store().save_session(&session).unwrap();
    rig.pace_in_advance(ConsultPace::Rare);
    parts.cfg.monitor_interval = Duration::from_secs(100 * 60);
    let user = Arc::new(FakeActivity::new(Activity::Active));
    parts.gate = Some(IdleGate::new(user, Arc::new(FakeAwake::default())));
    let h = rig.spawn(parts);
    run_to(&h, START_MS, 12 * 60).await;
    h.close().await;

    let looks = looks.lock().unwrap().clone();
    let widest = looks
        .windows(2)
        .map(|w| (w[1] - w[0]) / MINUTE)
        .max()
        .unwrap();
    assert!(widest <= 30, "widest gap between looks {widest} minutes");
    let error_at = injected.lock().unwrap().expect("the error was logged");
    let times = recorder.times();
    let found = times.iter().position(|t| *t > error_at).expect("consulted");
    assert!((times[found] - error_at) / MINUTE <= 30);
}

#[tokio::test]
async fn a_revision_that_only_rewords_the_plan_is_still_an_idle_consultation() {
    // A model rarely says the same words twice: each answer words the same
    // plan another way.
    let reworded = |n: usize| {
        let mut plan = plan_over(&[C0]);
        plan.rationale = format!("the same plan, said in way {n}");
        plan.phases[0].strategy = format!("look at the first core, version {n}");
        plan.phases[0].success = format!("no error in the log, version {n}");
        format!(
            r#","plan_revision":{}"#,
            serde_json::to_string(&plan).unwrap()
        )
    };
    for monitoring in [true, false] {
        assert_eq!(
            consultations_of_each(reworded, monitoring).await,
            9,
            "monitoring {monitoring}"
        );
    }
}

/// How often the log was looked at in six simulated hours by a brain that
/// cannot ask the model, with `asked` minutes asked for and `interval`
/// minutes of monitoring. The plan is finished, or a phase is still open.
/// Also checks that a start asks the model at once.
async fn looks_of_a_blocked_brain(
    blocker: Blocker,
    open_phase: bool,
    asked: u32,
    interval: u64,
) -> usize {
    let model = FakeProvider::responder(|request: &CompletionRequest| {
        if request.purpose == Purpose::Plan {
            return crate::executor::good_model(request);
        }
        Err(AiError::Http {
            status: 402,
            body: "pay".into(),
        })
    });
    let (rig, hwd) = Rig::new(model).await;
    let seq = goal_set(&hwd).await;
    let session = Session {
        next_consult_minutes: Some(asked),
        phase_index: usize::from(!open_phase),
        stage: if open_phase {
            Stage::Testing
        } else {
            Stage::Monitoring
        },
        done_knobs: if open_phase {
            Vec::new()
        } else {
            vec![C0.parse().unwrap()]
        },
        pending_reasons: vec![ConsultReason::Scheduled],
        ..planned(seq, &[C0])
    };
    rig.store().save_session(&session).unwrap();
    if let Blocker::FailedExam = blocker {
        let cfg = config();
        rig.store()
            .record_qualification(
                &cfg.provider,
                &cfg.model,
                false,
                true,
                "failed",
                START_MS + 1,
            )
            .unwrap();
    }
    let mut bench = ScriptedBench::new(Vec::new());
    let looks = Arc::new(Mutex::new(0usize));
    let counted = looks.clone();
    bench.on_look(Box::new(move |_| *counted.lock().unwrap() += 1));
    let mut parts = rig.parts(&hwd);
    parts.bench = Box::new(bench);
    parts.cfg.monitor_interval = Duration::from_secs(interval * 60);
    let h = rig.spawn(parts);

    let end = START_MS + 6 * 60 * MINUTE;
    let counting = looks.clone();
    let wait = async {
        while h.clock.now_unix_ms() < end && *counting.lock().unwrap() < 2_000 {
            assert!(!h.task.is_finished(), "the executor ended");
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .expect("six hours or two thousand looks");
    let counted = *looks.lock().unwrap();
    let asked_before = rig.requests();

    h.send(start(TestMode::NormalUse)).await;
    let wait = async {
        while rig.requests() == asked_before {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), wait)
        .await
        .unwrap_or_else(|_| panic!("{blocker:?}: the model was not asked after the start"));
    h.close().await;
    counted
}

#[tokio::test]
async fn a_blocked_model_with_a_phase_open_looks_at_the_log_at_the_asked_interval() {
    for blocker in [Blocker::RefusedKey, Blocker::FailedExam] {
        let looks = looks_of_a_blocked_brain(blocker, true, 30, 60).await;
        eprintln!("{blocker:?}, phase open: {looks} looks in six hours");
        // One every 30 minutes, and none without a wait.
        assert!((11..=14).contains(&looks), "{blocker:?}: {looks} looks");
    }
}

#[tokio::test]
async fn a_blocked_model_while_monitoring_with_a_consultation_waiting_looks_at_the_asked_interval()
{
    for blocker in [Blocker::RefusedKey, Blocker::FailedExam] {
        let looks = looks_of_a_blocked_brain(blocker, false, 10, 60).await;
        eprintln!("{blocker:?}, monitoring: {looks} looks in six hours");
        // One every 10 minutes, where it used to be one every 60.
        assert!((34..=38).contains(&looks), "{blocker:?}: {looks} looks");
    }
}

#[tokio::test]
async fn a_blocked_brain_looks_at_least_every_monitoring_interval() {
    for open_phase in [true, false] {
        for blocker in [Blocker::RefusedKey, Blocker::FailedExam] {
            // Two hours asked for, an hour of monitoring.
            let looks = looks_of_a_blocked_brain(blocker, open_phase, 120, 60).await;
            eprintln!("{blocker:?}, phase open {open_phase}: {looks} looks in six hours");
            assert!(
                (5..=8).contains(&looks),
                "{blocker:?}, phase open {open_phase}: {looks} looks"
            );
        }
    }
}

/// A plan of one phase called `id` that tests an idle pattern for `minutes`.
fn phase_named(id: &str, minutes: u32) -> String {
    let mut plan = plan_over(&[C0]);
    plan.phases[0].id = id.into();
    plan.phases[0].test.patterns[0].minutes = minutes;
    serde_json::to_string(&plan).unwrap()
}

/// Minutes after the first consultation of every consultation in 24 hours,
/// of a model whose `n`th answer revises the plan into `plan(n)`.
async fn offsets_of_a_model_that_revises(plan: fn(usize) -> String) -> Vec<u64> {
    let recorder = Recorder::default();
    let model = recorder.model(TestMode::NormalUse, move |n, _| {
        Some(Ok(decision(
            "[]",
            &format!(r#","plan_revision":{},"next_consult_minutes":30"#, plan(n)),
        )))
    });
    let (rig, _hwd, parts) = rig_with(
        &recorder,
        TestMode::NormalUse,
        model,
        ScriptedBench::new(Vec::new()),
    )
    .await;
    rig.pace_in_advance(ConsultPace::Gradual);
    let h = day_of(&rig, parts, TestMode::NormalUse, 26 * 60).await;
    h.close().await;
    let times = recorder.times();
    let mut offsets = offsets(&times);
    offsets.retain(|offset| *offset < 24 * 60);
    offsets
}

#[tokio::test]
async fn a_model_that_renames_the_phase_every_time_is_asked_like_one_that_does_nothing() {
    let offsets = offsets_of_a_model_that_revises(|n| phase_named(&format!("p{n}"), 1)).await;
    eprintln!(
        "renaming: {} consultations in 24 h, at {offsets:?}",
        offsets.len()
    );
    // Nine, as for any model whose consultations lead to nothing, and none
    // of them in the same minute as the one before.
    assert_eq!(offsets.len(), 9, "{offsets:?}");
    assert!(offsets.windows(2).all(|w| w[1] > w[0]), "{offsets:?}");
}

#[tokio::test]
async fn a_model_that_changes_the_work_of_the_phase_every_time_is_asked_three_times_in_a_row() {
    // Each answer is another piece of work, so each is a new phase; but a
    // model that only ever does that gets three quick consultations, and
    // then the next one waits for its time, and each after it counts as idle.
    let offsets =
        offsets_of_a_model_that_revises(|n| phase_named("work", 2 + u32::try_from(n % 2).unwrap()))
            .await;
    eprintln!(
        "changing work: {} consultations in 24 h, at {offsets:?}",
        offsets.len()
    );
    // Three at once, then the wait grows as it does for any idle model.
    assert_eq!(
        offsets,
        [0, 0, 0, 30, 60, 120, 240, 480, 720, 960, 1200],
        "{offsets:?}"
    );
}

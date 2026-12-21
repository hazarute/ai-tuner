//! Asking the model, in normal use, only when the computer has been used:
//! real use as evidence, with the simulated clock.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aituner_ai::testing::FakeProvider;
use aituner_ai::{CompletionRequest, ConsultReason, ObservationBrief, Purpose, WindowBrief};
use aituner_brain::{Clock, Command, IdleGate, ManualClock, Session};
use aituner_platform::{Activity, CpuUsage, CpuUtilisation, PlatformError};
use aituner_schema::{ConsultPace, EventKind, Goal, KnobChange, Stage, TestMode, WaitReason};

use crate::executor::{C0, Parts, Rig, START_MS, decision, plan_json, until};
use crate::support::{CountingHwd, ExecHarness, FakeActivity, FakeAwake, ScriptedBench, SimHwd};
use crate::trial::{act, consulting, goal_set, planned};

pub(crate) const MINUTE: u64 = 60_000;
const ASKED: u32 = 30;
const PACES: [ConsultPace; 3] = [
    ConsultPace::Frequent,
    ConsultPace::Gradual,
    ConsultPace::Rare,
];

/// What the computer is doing in a minute.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Reading {
    /// Nothing but the system itself, with per-CPU shares.
    Idle,
    /// Used: 50 percent of all CPUs, every logical CPU at 90.
    Busy,
    /// Used on the whole computer, without per-CPU shares.
    BusyWholeOnly,
    /// Idle on the whole computer, without per-CPU shares.
    IdleWholeOnly,
    /// Used on the whole computer, with only the listed logical CPUs busy.
    BusyOn(&'static [u32]),
    /// The counters cannot be read.
    Unreadable,
}

/// A source of use that follows the simulated clock: the reading for a
/// stretch is the one for the minute in the middle of it, counted from the
/// start of the test.
pub(crate) struct FakeUse {
    clock: Arc<ManualClock>,
    pattern: Box<dyn Fn(u64) -> Reading + Send + Sync>,
    last: Mutex<Option<u64>>,
    reads: AtomicUsize,
}

impl FakeUse {
    pub(crate) fn new(
        clock: &Arc<ManualClock>,
        pattern: impl Fn(u64) -> Reading + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            clock: clock.clone(),
            pattern: Box::new(pattern),
            last: Mutex::new(None),
            reads: AtomicUsize::new(0),
        })
    }
}

impl CpuUsage for FakeUse {
    fn since_last_reading(&self) -> Result<Option<CpuUtilisation>, PlatformError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let now = self.clock.now_unix_ms();
        let before = self.last.lock().unwrap().replace(now);
        let Some(before) = before else {
            return Ok(None);
        };
        let middle = (before + now) / 2;
        let minute = middle.saturating_sub(START_MS) / MINUTE;
        match (self.pattern)(minute) {
            Reading::Idle => Ok(Some(CpuUtilisation {
                whole: 0.02,
                busiest: 0.1,
                cpus: (0..16).map(|cpu| (cpu, 0.02)).collect(),
            })),
            Reading::Busy => Ok(Some(CpuUtilisation {
                whole: 0.5,
                busiest: 0.9,
                cpus: (0..16).map(|cpu| (cpu, 0.9)).collect(),
            })),
            Reading::BusyWholeOnly => Ok(Some(CpuUtilisation {
                whole: 0.5,
                busiest: 0.9,
                cpus: std::collections::BTreeMap::new(),
            })),
            Reading::IdleWholeOnly => Ok(Some(CpuUtilisation {
                whole: 0.02,
                busiest: 0.1,
                cpus: std::collections::BTreeMap::new(),
            })),
            Reading::BusyOn(list) => Ok(Some(CpuUtilisation {
                whole: 0.5,
                busiest: 0.9,
                cpus: (0..16)
                    .map(|cpu| (cpu, if list.contains(&cpu) { 0.9 } else { 0.02 }))
                    .collect(),
            })),
            Reading::Unreadable => Err(PlatformError::Io("cannot read the counters".into())),
        }
    }
}

/// What the model was asked, and when. It does nothing, and asks again in
/// [`ASKED`] minutes.
#[derive(Clone, Default)]
struct Asked {
    times: Arc<Mutex<Vec<u64>>>,
    clock: Arc<Mutex<Option<Arc<ManualClock>>>>,
}

impl Asked {
    fn model(&self) -> FakeProvider {
        let this = self.clone();
        FakeProvider::responder(move |request: &CompletionRequest| {
            if request.purpose != Purpose::Decision {
                return Ok(plan_json(Goal::CoolQuiet, TestMode::NormalUse, ASKED));
            }
            if let Some(clock) = &*this.clock.lock().unwrap() {
                this.times.lock().unwrap().push(clock.now_unix_ms());
            }
            Ok(decision(
                "[]",
                &format!(r#","next_consult_minutes":{ASKED}"#),
            ))
        })
    }

    fn count(&self) -> usize {
        self.times.lock().unwrap().len()
    }

    /// Minutes after the first question of every question in the first
    /// `minutes` minutes after it.
    fn offsets(&self, minutes: u64) -> Vec<u64> {
        let times = self.times.lock().unwrap().clone();
        let Some(first) = times.first().copied() else {
            return Vec::new();
        };
        times
            .iter()
            .map(|t| (t - first) / MINUTE)
            .filter(|offset| *offset < minutes)
            .collect()
    }
}

/// A rig whose model is asked as `asked` says, and its first parts.
async fn rig_asking(asked: &Asked, pace: ConsultPace) -> (Rig, SimHwd, Parts) {
    let (rig, hwd) = Rig::new(asked.model()).await;
    *asked.clock.lock().unwrap() = Some(rig.clock.clone());
    rig.pace_in_advance(pace);
    let mut parts = rig.parts(&hwd);
    parts.cfg.max_calls_per_day = u32::MAX;
    (rig, hwd, parts)
}

const START: Command = Command::Start {
    goal: Goal::CoolQuiet,
    test_mode: TestMode::NormalUse,
};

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

/// Makes the source of use of a rig.
type Source = dyn Fn(&Rig) -> Arc<FakeUse>;

/// The consultations in the 24 hours after the first one, for a computer
/// whose use is read by `source`, or cannot be read.
async fn a_day(pace: ConsultPace, source: Option<&Source>) -> Vec<u64> {
    let asked = Asked::default();
    let (rig, _hwd, mut parts) = rig_asking(&asked, pace).await;
    if let Some(source) = source {
        parts.cpu_use = Some(source(&rig));
    }
    let h = rig.spawn(parts);
    h.send(START).await;
    run_to(&h, START_MS, 25 * 60).await;
    h.close().await;
    asked.offsets(24 * 60)
}

#[tokio::test]
async fn an_unused_computer_is_not_asked_again_and_an_unmeasured_one_is_paced_as_before() {
    let idle = |rig: &Rig| FakeUse::new(&rig.clock, |_| Reading::Idle);
    for (pace, before) in [
        (ConsultPace::Frequent, 48),
        (ConsultPace::Gradual, 9),
        (ConsultPace::Rare, 6),
    ] {
        let paced = a_day(pace, None).await;
        let held = a_day(pace, Some(&idle)).await;
        eprintln!(
            "{pace:?}: {} consultations in 24 h without a reading of use, {} with an idle computer",
            paced.len(),
            held.len()
        );
        assert_eq!(paced.len(), before, "{pace:?}: {paced:?}");
        // Only the first one, which the start of the session asks for.
        assert_eq!(held, [0], "{pace:?}");
    }
}

#[tokio::test]
async fn use_that_is_enough_is_asked_when_the_pace_allows() {
    let busy = |rig: &Rig| FakeUse::new(&rig.clock, |_| Reading::Busy);
    for pace in PACES {
        let paced = a_day(pace, None).await;
        let used = a_day(pace, Some(&busy)).await;
        assert_eq!(used, paced, "{pace:?}");
    }
}

#[tokio::test]
async fn use_in_short_pieces_adds_up() {
    // Two busy minutes in every ten: six by the time the pace allows the
    // next consultation, and the tenth comes a little before the look after.
    let pieces = |rig: &Rig| {
        FakeUse::new(&rig.clock, |minute| {
            if minute % 10 < 2 {
                Reading::Busy
            } else {
                Reading::Idle
            }
        })
    };
    let offsets = a_day(ConsultPace::Gradual, Some(&pieces)).await;
    // The tenth busy minute comes before the look at minute 60, and the
    // model is asked then.
    assert!((40..60).contains(&offsets[1]), "{offsets:?}");
}

#[tokio::test]
async fn use_that_was_told_to_the_model_is_not_counted_again() {
    // Used for the first half hour, idle after: the consultation after that
    // half hour has its use, and the one after it has none.
    let then_idle = |rig: &Rig| {
        FakeUse::new(&rig.clock, |minute| {
            if minute < 30 {
                Reading::Busy
            } else {
                Reading::Idle
            }
        })
    };
    let offsets = a_day(ConsultPace::Gradual, Some(&then_idle)).await;
    assert_eq!(offsets, [0, 30], "{offsets:?}");
}

#[tokio::test]
async fn a_computer_that_cannot_be_read_is_paced_as_before() {
    let unreadable = |rig: &Rig| FakeUse::new(&rig.clock, |_| Reading::Unreadable);
    for pace in PACES {
        let paced = a_day(pace, None).await;
        let unread = a_day(pace, Some(&unreadable)).await;
        assert_eq!(unread, paced, "{pace:?}");
    }
}

#[tokio::test]
async fn a_computer_that_stops_being_readable_is_paced_again() {
    // Idle and readable for the first two hours, unreadable after.
    let stops = |rig: &Rig| {
        FakeUse::new(&rig.clock, |minute| {
            if minute < 120 {
                Reading::Idle
            } else {
                Reading::Unreadable
            }
        })
    };
    let offsets = a_day(ConsultPace::Gradual, Some(&stops)).await;
    // Held for two hours with nothing, then asked as the pace says.
    assert_eq!(offsets[0], 0);
    assert!(offsets[1] >= 120, "{offsets:?}");
    assert!(offsets.len() >= 4, "{offsets:?}");
}

/// A session over the knobs `knobs`, consulted just now; with `monitoring`
/// every one of them is finished.
async fn saved_over(rig: &Rig, hwd: &SimHwd, knobs: &[&str], monitoring: bool) {
    let seq = goal_set(hwd).await;
    let mut session = planned(seq, knobs);
    session.next_consult_minutes = Some(ASKED);
    if monitoring {
        session.phase_index = 1;
        session.stage = Stage::Monitoring;
        session.done_knobs = knobs.iter().map(|k| k.parse().unwrap()).collect();
    }
    rig.store().save_session(&session).unwrap();
}

/// How often the model was asked in a day by an idle computer whose plan is
/// over `knobs`.
async fn asked_in_a_day_over(knobs: &[&str], monitoring: bool) -> usize {
    let asked = Asked::default();
    let (rig, hwd, mut parts) = rig_asking(&asked, ConsultPace::Gradual).await;
    saved_over(&rig, &hwd, knobs, monitoring).await;
    parts.cpu_use = Some(FakeUse::new(&rig.clock, |_| Reading::Idle));
    let h = rig.spawn(parts);
    run_to(&h, START_MS, 24 * 60).await;
    h.close().await;
    asked.count()
}

#[tokio::test]
async fn a_phase_with_only_gpu_knobs_is_paced_as_before_and_one_with_a_cpu_knob_is_held() {
    let gpu = "gpu.power_limit_w";
    for monitoring in [false, true] {
        assert_eq!(
            asked_in_a_day_over(&[C0], monitoring).await,
            0,
            "monitoring {monitoring}"
        );
        assert!(
            asked_in_a_day_over(&[gpu], monitoring).await >= 8,
            "monitoring {monitoring}"
        );
        // One knob of the CPU is enough to make use evidence.
        assert_eq!(
            asked_in_a_day_over(&[gpu, C0], monitoring).await,
            0,
            "monitoring {monitoring}"
        );
    }
}

#[tokio::test]
async fn idle_only_mode_is_not_held() {
    let asked = Asked::default();
    let (rig, hwd, mut parts) = rig_asking(&asked, ConsultPace::Gradual).await;
    let seq = goal_set(&hwd).await;
    let mut session = planned(seq, &[C0]);
    session.test_mode = TestMode::IdleOnly;
    session.plan.as_mut().unwrap().phases[0].test.mode = TestMode::IdleOnly;
    session.next_consult_minutes = Some(ASKED);
    rig.store().save_session(&session).unwrap();
    parts.cpu_use = Some(FakeUse::new(&rig.clock, |_| Reading::Idle));
    let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
    parts.gate = Some(IdleGate::new(user, Arc::new(FakeAwake::default())));
    let h = rig.spawn(parts);
    run_to(&h, START_MS, 24 * 60).await;
    h.close().await;
    assert!(asked.times.lock().unwrap().len() >= 8);
}

#[tokio::test]
async fn the_status_says_why_it_waits_and_stops_saying_it_once_the_computer_is_used() {
    let asked = Asked::default();
    let (rig, _hwd, mut parts) = rig_asking(&asked, ConsultPace::Gradual).await;
    let used = Arc::new(AtomicBool::new(false));
    let flag = used.clone();
    parts.cpu_use = Some(FakeUse::new(&rig.clock, move |_| {
        if flag.load(Ordering::SeqCst) {
            Reading::Busy
        } else {
            Reading::Idle
        }
    }));
    let mut h = rig.spawn(parts);
    h.send(START).await;
    until(&mut h, |s| {
        s.stage == Stage::Waiting && s.waiting == Some(WaitReason::NotEnoughUse)
    })
    .await;
    let after_the_first = rig.consults().len();
    assert_eq!(after_the_first, 1);
    // Held for hours: nothing was asked.
    run_to(&h, h.clock.now_unix_ms(), 5 * 60).await;
    assert_eq!(rig.consults().len(), 1);

    used.store(true, Ordering::SeqCst);
    until(&mut h, |_| rig.consults().len() == 2).await;
    assert_eq!(rig.consults()[1].reasons, [ConsultReason::Scheduled]);
    h.close().await;
}

#[tokio::test]
async fn a_restart_while_held_stays_held() {
    let asked = Asked::default();
    let (rig, hwd, parts) = rig_asking(&asked, ConsultPace::Gradual).await;
    let idle = |rig: &Rig| FakeUse::new(&rig.clock, |_| Reading::Idle);
    let mut first = parts;
    first.cpu_use = Some(idle(&rig));
    let mut h = rig.spawn(first);
    h.send(START).await;
    until(&mut h, |s| s.waiting == Some(WaitReason::NotEnoughUse)).await;
    h.close().await;

    let mut second = rig.parts(&hwd);
    second.cfg.max_calls_per_day = u32::MAX;
    second.cpu_use = Some(idle(&rig));
    let mut h = rig.spawn(second);
    until(&mut h, |s| s.waiting == Some(WaitReason::NotEnoughUse)).await;
    run_to(&h, h.clock.now_unix_ms(), 6 * 60).await;
    assert_eq!(rig.consults().len(), 1);
    h.close().await;
}

#[tokio::test]
async fn an_error_in_the_log_is_told_at_once_while_held() {
    let mut bench = ScriptedBench::new(Vec::new());
    let log = bench.log();
    let clock: Arc<Mutex<Option<Arc<ManualClock>>>> = Arc::default();
    let seen = clock.clone();
    let logged = Arc::new(AtomicBool::new(false));
    let when: Arc<Mutex<u64>> = Arc::default();
    let at = when.clone();
    bench.on_look(Box::new(move |_| {
        let Some(clock) = seen.lock().unwrap().clone() else {
            return;
        };
        if clock.now_unix_ms() >= START_MS + 200 * MINUTE && !logged.swap(true, Ordering::SeqCst) {
            *at.lock().unwrap() = clock.now_unix_ms();
            // Stamped after the look that is under way.
            log.lock().unwrap().push(aituner_platform::KernelError {
                kind: aituner_platform::KernelErrorKind::Mce,
                at_unix_ms: clock.now_unix_ms() + 1,
                line: "mce".into(),
                cpu: None,
            });
        }
    }));
    let asked = Asked::default();
    let (rig, _hwd, mut parts) = rig_asking(&asked, ConsultPace::Gradual).await;
    *clock.lock().unwrap() = Some(rig.clock.clone());
    parts.cpu_use = Some(FakeUse::new(&rig.clock, |_| Reading::Idle));
    parts.bench = Box::new(bench);
    let h = rig.spawn(parts);
    h.send(START).await;
    run_to(&h, START_MS, 400).await;
    h.close().await;

    let offsets = asked.offsets(400);
    assert_eq!(offsets.len(), 2, "{offsets:?}");
    // Found at the next look, which is within the asked interval.
    let first = asked.times.lock().unwrap()[0];
    let logged_at = (*when.lock().unwrap() - first) / MINUTE;
    assert!(
        (logged_at..=logged_at + u64::from(ASKED) + 1).contains(&offsets[1]),
        "logged at {logged_at}, asked at {offsets:?}"
    );
    assert_eq!(rig.consults()[1].reasons, [ConsultReason::ErrorEvent]);
}

#[tokio::test]
async fn an_event_of_the_daemon_is_told_at_once_while_held() {
    let mut bench = ScriptedBench::new(Vec::new());
    let calls: Arc<Mutex<Option<Arc<CountingHwd>>>> = Arc::default();
    let seen = calls.clone();
    let clock: Arc<Mutex<Option<Arc<ManualClock>>>> = Arc::default();
    let at = clock.clone();
    let injected = Arc::new(AtomicBool::new(false));
    let when: Arc<Mutex<u64>> = Arc::default();
    let at_time = when.clone();
    bench.on_look(Box::new(move |_| {
        let (Some(calls), Some(clock)) = (seen.lock().unwrap().clone(), at.lock().unwrap().clone())
        else {
            return;
        };
        if clock.now_unix_ms() >= START_MS + 200 * MINUTE && !injected.swap(true, Ordering::SeqCst)
        {
            *at_time.lock().unwrap() = clock.now_unix_ms();
            calls.inject_event(EventKind::BootLoopGuardTripped);
        }
    }));
    let asked = Asked::default();
    let (rig, _hwd, mut parts) = rig_asking(&asked, ConsultPace::Gradual).await;
    *clock.lock().unwrap() = Some(rig.clock.clone());
    let counting = Arc::new(CountingHwd::new(parts.hwd.clone()));
    *calls.lock().unwrap() = Some(counting.clone());
    parts.hwd = counting;
    parts.cpu_use = Some(FakeUse::new(&rig.clock, |_| Reading::Idle));
    parts.bench = Box::new(bench);
    let h = rig.spawn(parts);
    h.send(START).await;
    run_to(&h, START_MS, 400).await;
    h.close().await;

    let offsets = asked.offsets(400);
    assert_eq!(offsets.len(), 2, "{offsets:?}");
    let first = asked.times.lock().unwrap()[0];
    let injected_at = (*when.lock().unwrap() - first) / MINUTE;
    assert!(
        (injected_at..=injected_at + u64::from(ASKED) + 1).contains(&offsets[1]),
        "injected at {injected_at}, asked at {offsets:?}"
    );
    assert_eq!(rig.consults()[1].reasons, [ConsultReason::ErrorEvent]);
}

#[tokio::test]
async fn the_brains_own_load_is_not_use() {
    // The plan is finished, the kept value is to be tested again and the
    // user is away: the test loads the computer for twelve minutes, which a
    // source of use sees as busy. It is not use, and the model is not asked.
    let asked = Asked::default();
    let (rig, hwd, mut parts) = rig_asking(&asked, ConsultPace::Gradual).await;
    let seq = goal_set(&hwd).await;
    {
        let mut core = hwd.hwd.lock().await;
        let change = [KnobChange {
            knob: C0.parse().unwrap(),
            value: -5,
        }];
        core.apply_candidate(&change, std::time::Instant::now())
            .unwrap();
        core.promote_candidate(std::time::Instant::now()).unwrap();
    }
    let session = Session {
        next_consult_minutes: Some(ASKED),
        phase_index: 1,
        stage: Stage::Monitoring,
        done_knobs: vec![C0.parse().unwrap()],
        co_recheck: true,
        ..planned(seq, &[C0])
    };
    rig.store().save_session(&session).unwrap();
    // A run takes its time, and the computer is busy for as long.
    let loaded: Arc<Mutex<Vec<(u64, u64)>>> = Arc::default();
    let mut bench = ScriptedBench::new(Vec::new());
    let (clock, ran) = (rig.clock.clone(), loaded.clone());
    bench.on_run(Box::new(move |run| {
        let now = clock.now_unix_ms();
        let end = now + run.duration.as_millis() as u64;
        if run.load {
            ran.lock().unwrap().push((now, end));
            clock.advance(run.duration);
        }
    }));
    parts.bench = Box::new(bench);
    parts.cfg.co_recheck = Duration::from_secs(6 * 60);
    let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
    parts.gate = Some(IdleGate::new(user, Arc::new(FakeAwake::default())));
    let ran = loaded.clone();
    let clock = rig.clock.clone();
    parts.cpu_use = Some(FakeUse::new(&rig.clock, move |minute| {
        let at = START_MS + minute * MINUTE;
        let _ = &clock;
        if ran
            .lock()
            .unwrap()
            .iter()
            .any(|(a, b)| (*a..*b).contains(&at))
        {
            Reading::Busy
        } else {
            Reading::Idle
        }
    }));
    let h = rig.spawn(parts);
    run_to(&h, START_MS, 6 * 60).await;
    h.close().await;

    assert!(
        loaded.lock().unwrap().len() >= 2,
        "the test of the kept value ran"
    );
    assert!(asked.times.lock().unwrap().is_empty());
}

/// The windows the `n`th question was told, as the model reads them.
fn told_windows(rig: &Rig, n: usize) -> Vec<WindowBrief> {
    rig.consults()[n].windows.clone()
}

fn observation(brief: &WindowBrief) -> &ObservationBrief {
    match brief {
        WindowBrief::Observation(seen) => seen,
        WindowBrief::Load(window) => panic!("a window with a load: {window:?}"),
    }
}

#[tokio::test]
async fn the_model_is_told_observations_of_normal_use_with_their_busy_minutes() {
    // Two busy minutes in every ten: the two half hours before the
    // consultation at minute 60 were watched one after the other, and six
    // minutes of each were used.
    let asked = Asked::default();
    let (rig, _hwd, mut parts) = rig_asking(&asked, ConsultPace::Gradual).await;
    parts.cpu_use = Some(FakeUse::new(&rig.clock, |minute| {
        if minute % 10 < 2 {
            Reading::Busy
        } else {
            Reading::Idle
        }
    }));
    let h = rig.spawn(parts);
    h.send(START).await;
    run_to(&h, START_MS, 90).await;
    h.close().await;

    let windows = told_windows(&rig, 1);
    let seen: Vec<_> = windows
        .iter()
        .map(|w| (observation(w).minutes, observation(w).busy_minutes))
        .collect();
    // The second half hour was cut short by the tenth busy minute, which
    // is when the model is asked.
    assert_eq!(seen, [(30, Some(6)), (30, Some(4))]);
    // As the model reads it: no pattern, no iterations, no load.
    let request = rig.model.requests().last().unwrap().messages[1]
        .content
        .clone();
    assert!(
        request.contains(r#""observation":"normal_use""#),
        "{request}"
    );
    assert!(!request.contains(r#""load""#), "{request}");
    assert!(!request.contains("iterations_per_s"), "{request}");
}

#[tokio::test]
async fn the_busy_minutes_are_left_out_where_use_cannot_be_told() {
    for source in [None, Some(Reading::Unreadable)] {
        let asked = Asked::default();
        let (rig, _hwd, mut parts) = rig_asking(&asked, ConsultPace::Gradual).await;
        parts.cpu_use = source.map(|reading| {
            let source: Arc<dyn CpuUsage> = FakeUse::new(&rig.clock, move |_| reading);
            source
        });
        let h = rig.spawn(parts);
        h.send(START).await;
        run_to(&h, START_MS, 40).await;
        h.close().await;

        let windows = told_windows(&rig, 1);
        assert_eq!(windows.len(), 1, "{source:?}");
        assert_eq!(observation(&windows[0]).busy_minutes, None, "{source:?}");
        let request = rig.model.requests().last().unwrap().messages[1]
            .content
            .clone();
        assert!(!request.contains("busy_minutes"), "{source:?}: {request}");
    }
}

#[tokio::test]
async fn a_window_with_a_load_keeps_its_shape_in_what_the_model_is_told() {
    let (rig, hwd) = Rig::new(consulting(vec![act(-5)])).await;
    let mut parts = rig.parts(&hwd);
    let user = Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 }));
    parts.gate = Some(IdleGate::new(user, Arc::new(FakeAwake::default())));
    let mut h = rig.spawn(parts);
    h.send(Command::Start {
        goal: Goal::CoolQuiet,
        test_mode: TestMode::IdleOnly,
    })
    .await;
    until(&mut h, |s| s.stage == Stage::Monitoring).await;

    let windows = told_windows(&rig, 1);
    assert_eq!(windows.len(), 1);
    let WindowBrief::Load(window) = &windows[0] else {
        panic!("an observation: {windows:?}");
    };
    assert!(window.load);
    let request = rig.model.requests().iter().rev().nth(1).unwrap().messages[1]
        .content
        .clone();
    assert!(request.contains(r#""iterations_per_s""#), "{request}");
    assert!(!request.contains("busy_minutes"), "{request}");
    h.close().await;
}

#[tokio::test]
async fn old_stored_windows_are_told_in_the_new_form() {
    let asked = Asked::default();
    let (rig, hwd, parts) = rig_asking(&asked, ConsultPace::Gradual).await;
    let seq = goal_set(&hwd).await;
    let session = Session {
        pending_reasons: vec![ConsultReason::PhaseStart],
        ..planned(seq, &[C0])
    };
    rig.store().save_session(&session).unwrap();
    // A row as every version before this one wrote it.
    let old = r#"{"phase_id":"co","pattern":"idle","cpu":null,"minutes":25,"load":false,
        "metrics":[],"iterations_per_s":0.0,"mismatches":0,"kernel_errors":[]}"#;
    rusqlite::Connection::open(rig.db())
        .unwrap()
        .execute(
            "INSERT INTO windows (at_ms, phase_id, json) VALUES (?1, 'co', ?2)",
            rusqlite::params![i64::try_from(START_MS).unwrap(), old],
        )
        .unwrap();
    let h = rig.spawn(parts);
    run_to(&h, START_MS, 10).await;
    h.close().await;

    let windows = told_windows(&rig, 0);
    assert_eq!(windows.len(), 1);
    let seen = observation(&windows[0]);
    assert_eq!((seen.minutes, seen.busy_minutes), (25, None));
    let request = rig.model.requests().last().unwrap().messages[1]
        .content
        .clone();
    assert!(
        request.contains(r#""observation":"normal_use""#),
        "{request}"
    );
}

/// A rig whose model proposes `-5` once, with a source of use that reads
/// `reading` all the time, run until the trial is over: either it passed and
/// the model was told, or, on a computer nobody used, it was put off.
async fn trial_with(reading: Option<Reading>) -> Rig {
    let (rig, hwd) = Rig::new(consulting(vec![act(-5)])).await;
    let mut parts = rig.parts(&hwd);
    parts.cpu_use = reading.map(|reading| {
        let source: Arc<dyn CpuUsage> = FakeUse::new(&rig.clock, move |_| reading);
        source
    });
    let h = rig.spawn(parts);
    h.send(START).await;
    let over = async {
        loop {
            let session = rig.store().load_session().unwrap();
            let over = session
                .as_ref()
                .is_some_and(|s| s.stage == Stage::Monitoring || s.deferred_trial.is_some());
            if over {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), over)
        .await
        .expect("the trial is over");
    h.close().await;
    rig
}

#[tokio::test]
async fn the_windows_of_a_trial_and_of_the_baseline_carry_the_busy_minutes() {
    for (reading, used) in [
        (Some(Reading::Busy), true),
        (Some(Reading::Idle), true),
        (Some(Reading::Unreadable), false),
        (None, false),
    ] {
        let rig = trial_with(reading).await;
        let label = format!("{reading:?}");
        // The baseline, as the plan was asked for.
        let baseline = rig.context(0).baseline;
        assert!(!baseline.is_empty(), "{label}");
        for window in &baseline {
            let busy = observation(window).busy_minutes;
            assert_eq!(busy.is_some(), used, "baseline, {label}: {busy:?}");
        }
        // Everything the trial watched, as it would be told to the model: on
        // a computer that is used the trial passed after its minutes and the
        // use that was needed, on an unused one it went on and was put off.
        let windows = rig.store().windows_since(0, 1000).unwrap();
        let trial: Vec<_> = windows.iter().map(WindowBrief::from).collect();
        assert!(!trial.is_empty(), "{label}");
        for window in &trial {
            let busy = observation(window).busy_minutes;
            assert_eq!(busy.is_some(), used, "trial, {label}: {busy:?}");
            if let (Some(Reading::Busy), Some(busy)) = (reading, busy) {
                assert!(busy >= 1, "{label}: {busy}");
            }
            if let (Some(Reading::Idle), Some(busy)) = (reading, busy) {
                assert_eq!(busy, 0, "{label}");
            }
        }
        // Where the trial passed the model was asked after it, and is told
        // the windows of the trial as they are: with their busy minutes where
        // use can be told, without where it cannot. On an unused computer the
        // trial was put off and nobody was asked.
        let asked_after = rig.consults().len() >= 2;
        assert_eq!(
            asked_after,
            !matches!(reading, Some(Reading::Idle)),
            "{label}"
        );
        if asked_after {
            let told = told_windows(&rig, 1);
            assert!(!told.is_empty(), "{label}");
            for window in &told {
                let busy = observation(window).busy_minutes;
                assert_eq!(busy.is_some(), used, "told, {label}: {busy:?}");
            }
        }
    }
}

#[tokio::test]
async fn the_status_stops_saying_not_enough_use_as_soon_as_enough_use_has_come() {
    // Idle for the first 100 minutes, used from then on: ten busy minutes
    // are there at minute 110, which is between two looks.
    for monitoring in [false, true] {
        let asked = Asked::default();
        let (rig, hwd, mut parts) = rig_asking(&asked, ConsultPace::Gradual).await;
        if monitoring {
            saved_over(&rig, &hwd, &[C0], true).await;
        }
        let watched: Arc<Mutex<Option<tokio::sync::watch::Receiver<aituner_schema::BrainStatus>>>> =
            Arc::default();
        // What the status said at every reading after enough use came.
        let said: Arc<Mutex<Vec<Said>>> = Arc::default();
        let (looking, noted) = (watched.clone(), said.clone());
        let source = FakeUse::new(&rig.clock, |minute| {
            if minute < 100 {
                Reading::Idle
            } else {
                Reading::Busy
            }
        });
        let clock = rig.clock.clone();
        let hook: Arc<dyn CpuUsage> = Arc::new(Watching {
            inner: source,
            note: Box::new(move || {
                let minute = (clock.now_unix_ms() - START_MS) / MINUTE;
                if let Some(status) = &*looking.lock().unwrap() {
                    noted
                        .lock()
                        .unwrap()
                        .push((minute, status.borrow().waiting));
                }
            }),
        });
        parts.cpu_use = Some(hook);
        let h = rig.spawn(parts);
        *watched.lock().unwrap() = Some(h.status.clone());
        if !monitoring {
            h.send(START).await;
        }
        run_to(&h, START_MS, 150).await;
        h.close().await;

        let said = said.lock().unwrap().clone();
        let late: Vec<_> = said
            .iter()
            .filter(|(minute, why)| *minute > 112 && *why == Some(WaitReason::NotEnoughUse))
            .collect();
        // Held before, and not after.
        assert!(
            said.iter()
                .any(|(minute, why)| *minute < 100 && *why == Some(WaitReason::NotEnoughUse)),
            "monitoring {monitoring}: {said:?}"
        );
        assert!(late.is_empty(), "monitoring {monitoring}: {late:?}");
        // And the model was told as soon as the use was there.
        let times = asked.times.lock().unwrap().clone();
        let told = times
            .iter()
            .map(|t| (t - START_MS) / MINUTE)
            .find(|minute| *minute >= 100);
        assert!(
            told.is_some_and(|minute| (110..=112).contains(&minute)),
            "monitoring {monitoring}: {told:?}"
        );
    }
}

/// The minute of a reading, and what the status said then.
type Said = (u64, Option<WaitReason>);

/// A source of use that says what the status is whenever it is read.
struct Watching {
    inner: Arc<FakeUse>,
    note: Box<dyn Fn() + Send + Sync>,
}

impl CpuUsage for Watching {
    fn since_last_reading(&self) -> Result<Option<CpuUtilisation>, PlatformError> {
        (self.note)();
        self.inner.since_last_reading()
    }
}

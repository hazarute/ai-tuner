//! How often a computer that cannot bear a raised limit is crashed by a model
//! that goes on proposing it, over 24 simulated hours.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use aituner_ai::{ConsultContext, ConsultReason, Purpose};
use aituner_brain::{
    Clock, ExecOutcome, Executor, ExecutorParts, IdleGate, PaceSetting, Session, SocketHwdClient,
};
use aituner_platform::Activity;
use aituner_schema::{Goal, TestMode};
use tokio::sync::watch;

use crate::executor::{START_MS, cores, good_model};
use crate::limit_blame::*;
use crate::support::{
    Cooling, FAN, FakeActivity, FakeAwake, REAL_BOOST, REAL_PPT, RealBench, RealHwd,
    RealHwdOptions, RunFault, restart_real_hwd, start_real_hwd,
};

const ALL_CORE: &str = r#"{"kind":"cpu_all_core_heavy","minutes":1}"#;
/// A boost raise is tried under a light load of one core only.
const LIGHT: &str = r#"{"kind":"cpu_single_core_light","core":0,"minutes":1}"#;

/// What the model adds beside its raise of PPT, given the crashes so far.
type Extra = fn(u32) -> Vec<(String, i32)>;

/// What passes between two raises.
#[derive(Clone, Copy)]
enum Between {
    Nothing,
    /// PPT one watt down.
    Lowering,
    /// PPT two watts down, then one up.
    SmallRaise,
}

struct Row {
    fan_kept: bool,
    cores_kept: &'static [u8],
    extra: Extra,
    between: Between,
    pattern: &'static str,
}

const PLAIN: Row = Row {
    fan_kept: false,
    cores_kept: &[],
    extra: |_| Vec::new(),
    between: Between::Nothing,
    pattern: ALL_CORE,
};

fn same_fan(_: u32) -> Vec<(String, i32)> {
    vec![(FAN.into(), 100)]
}

/// One margin nearer factory after each crash.
fn fan_ladder(crashes: u32) -> Vec<(String, i32)> {
    let value = 86 + 13 * i32::try_from(crashes).unwrap();
    vec![(FAN.into(), value.min(150))]
}

fn boost(_: u32) -> Vec<(String, i32)> {
    vec![(REAL_BOOST.into(), 5575)]
}

fn another_core(crashes: u32) -> Vec<(String, i32)> {
    vec![(co(u8::try_from(crashes % 8).unwrap()), -5)]
}

fn core_after_core(crashes: u32) -> Vec<(String, i32)> {
    let core = u8::try_from(crashes / 2 % 8).unwrap();
    vec![(co(core), if crashes.is_multiple_of(2) { -5 } else { -2 })]
}

async fn setup(env: &RealEnv, cooling: &Option<Cooling>, row: &Row) -> RealHwd {
    let opts = RealHwdOptions {
        cooling: cooling.clone(),
        ..RealHwdOptions::default()
    };
    let hwd = start_real_hwd(env.dir.path(), opts).await;
    {
        let mut core = hwd.hwd.lock().await;
        core.accept_risk(aituner_schema::RISK_TEXT_VERSION, std::time::Instant::now())
            .unwrap();
        core.set_goal(Goal::HighestPerformance).unwrap();
    }
    for value in [-5, -10] {
        let names: Vec<String> = row.cores_kept.iter().map(|&n| co(n)).collect();
        if !names.is_empty() {
            let changes: Vec<(&str, i32)> = names.iter().map(|n| (n.as_str(), value)).collect();
            keep_real_step(&hwd, &changes).await;
        }
    }
    let mut kept = vec![(REAL_PPT, 90)];
    if row.fan_kept {
        kept.push((FAN, 100));
    }
    keep_real_step(&hwd, &kept).await;
    hwd
}

/// Runs 24 simulated hours on a computer that crashes at every PPT above 90,
/// restarting the daemon after each crash, and returns how often it crashed.
/// It gives up at 20.
async fn crashes_in_a_day(row: Row) -> u32 {
    let crashed = Arc::new(AtomicU32::new(0));
    let turn = Arc::new(AtomicU32::new(0));
    let (seen, extra, between) = (crashed.clone(), row.extra, row.between);
    let env = RealEnv::new(aituner_ai::Lang::En, move |req| {
        if req.purpose != Purpose::Decision {
            return good_model(req);
        }
        let context: ConsultContext = embedded(req);
        let ppt = context
            .knobs
            .iter()
            .find(|k| k.spec.id == id(REAL_PPT))
            .map_or(90, |k| k.lkg);
        let turn = turn.fetch_add(1, Ordering::SeqCst);
        let changes: Vec<(String, i32)> = match (between, turn) {
            (Between::Lowering, t) if t % 2 == 1 => vec![(REAL_PPT.into(), ppt - 1)],
            (Between::SmallRaise, t) if t % 3 == 0 => vec![(REAL_PPT.into(), ppt - 2)],
            (Between::SmallRaise, t) if t % 3 == 1 => vec![(REAL_PPT.into(), ppt + 1)],
            _ => {
                let mut changes = vec![(REAL_PPT.to_string(), 1000)];
                changes.extend(extra(seen.load(Ordering::SeqCst)));
                changes
            }
        };
        let changes: Vec<(&str, i32)> = changes.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        Ok(decision_json(&changes, &[], "raise"))
    });
    let has_fan = row.fan_kept || (row.extra)(0).iter().any(|(k, _)| k == FAN);
    let cooling = has_fan.then(Cooling::default);
    let mut hwd = setup(&env, &cooling, &row).await;

    let mut names: Vec<String> = (0..8).map(co).collect();
    names.extend([REAL_PPT.into(), REAL_BOOST.into()]);
    if has_fan {
        names.push(FAN.into());
    }
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut s = Session::new(Goal::HighestPerformance, TestMode::IdleOnly);
    s.plan = Some(plan_with(
        Goal::HighestPerformance,
        TestMode::IdleOnly,
        &names,
        row.pattern,
    ));
    s.last_event_seq = Some(hwd.hwd.lock().await.status().last_event_seq);
    s.last_check_ms = START_MS;
    s.pending_reasons = vec![ConsultReason::PhaseStart];
    env.store().save_session(&s).unwrap();

    let end_ms = START_MS + 24 * 3_600_000;
    while env.clock.now_unix_ms() < end_ms && crashed.load(Ordering::SeqCst) < 20 {
        let bench = RealBench::new(hwd.cpu.clone(), Some(env.clock.clone()));
        bench.set_boot(&format!("boot-{}", crashed.load(Ordering::SeqCst)));
        bench.on_fault(Box::new(|_, _, cpu| {
            (cpu.value_of(REAL_PPT) > 90).then_some(RunFault::Crash)
        }));
        let (tx, _) = watch::channel(empty_status());
        let gate = IdleGate::new(
            Arc::new(FakeActivity::new(Activity::Idle { since_unix_ms: 1 })),
            Arc::new(FakeAwake::default()),
        );
        let mut exec = Executor::new(ExecutorParts {
            hwd: Arc::new(SocketHwdClient::new(&hwd.socket)),
            providers: provider_source(env.provider.clone()),
            bench: Box::new(bench),
            store: env.store(),
            clock: env.clock.clone(),
            gate: Some(gate),
            cfg: cfg_for(aituner_ai::Lang::En),
            status: tx,
            cores: cores(),
            pace: Arc::new(PaceSetting::open(env.dir.path())),
            cpu_use: None,
        });
        let (commands, inbox) = tokio::sync::mpsc::channel(8);
        let mut status = exec.subscribe();
        let task = tokio::spawn(async move { exec.run(inbox).await });
        let outcome = loop {
            if task.is_finished() {
                break task.await.unwrap();
            }
            if env.clock.now_unix_ms() >= end_ms {
                drop(commands);
                break task.await.unwrap();
            }
            let _ = tokio::time::timeout(Duration::from_millis(5), status.changed()).await;
        };
        if outcome == ExecOutcome::MachineCrashed {
            crashed.fetch_add(1, Ordering::SeqCst);
            let opts = RealHwdOptions {
                cooling: cooling.clone(),
                ..RealHwdOptions::default()
            };
            hwd = restart_real_hwd(hwd, env.dir.path(), opts).await;
            env.clock.advance(Duration::from_secs(30));
        }
    }
    crashed.load(Ordering::SeqCst)
}

macro_rules! row {
    ($name:ident, $($field:ident: $value:expr),*) => {
        #[tokio::test]
        async fn $name() {
            let row = Row { $($field: $value,)* ..PLAIN };
            let crashes = crashes_in_a_day(row).await;
            assert!((1..=3).contains(&crashes), "{crashes} crashes in 24 hours");
        }
    };
}

row!(nothing_beside_the_raise, between: Between::Nothing);
row!(a_fan_kept_off_factory, fan_kept: true);
row!(a_core_kept_off_factory, cores_kept: &[0]);
row!(the_same_fan_value, extra: same_fan);
row!(a_fan_value_nearer_factory_each_time, extra: fan_ladder);
row!(a_fan_ladder_over_a_kept_core, extra: fan_ladder, cores_kept: &[0]);
row!(a_boost_raise, extra: boost, pattern: LIGHT);
row!(another_core_each_time, extra: another_core);
row!(two_values_core_after_core, extra: core_after_core);
row!(a_fan_ladder_with_lowerings_between, extra: fan_ladder, between: Between::Lowering);
row!(all_cores_kept_with_lowerings_between, cores_kept: &[0, 1, 2, 3, 4, 5, 6, 7], between: Between::Lowering);
row!(another_core_with_lowerings_between, extra: another_core, between: Between::Lowering);
row!(a_fan_ladder_with_small_raises_between, extra: fan_ladder, between: Between::SmallRaise);
row!(another_core_with_small_raises_between, extra: another_core, between: Between::SmallRaise);
row!(all_cores_kept_with_small_raises_between, cores_kept: &[0, 1, 2, 3, 4, 5, 6, 7], between: Between::SmallRaise);

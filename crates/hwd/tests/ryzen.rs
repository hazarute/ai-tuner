use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aituner_hw_api::{HwError, HwModule};
use aituner_hw_ryzen_zen45::{
    RyzenModule,
    access::{Backend, Mailbox},
    cores::{CoreAddr, CoreInfo},
    fake::{FakeSmu, FakeSmuHandle, SmuCall},
    smu,
    table::{self, Family, PmLayout, Verified},
};
use aituner_hwd::{
    config::HwdConfig,
    core::{Hwd, ReapplyOutcome},
    store::{self, ConsentFile, Store},
};
use aituner_platform::NoKernelLog;
use aituner_schema::{
    ApiError, EventKind, Goal, KnobChange, KnobId, KnobSpec, RISK_TEXT_VERSION, Rejection,
    RevertReason, Sample, ThermalLimit,
};
use tempfile::TempDir;

const PPT: &str = "cpu.ppt_w";
const BOOST: &str = "cpu.boost_limit_mhz";
const TEMP: &str = "cpu.temp_limit_c";
const CO: &str = "cpu.co.core0";

fn id(name: &str) -> KnobId {
    name.parse().unwrap()
}
fn ch(name: &str, value: i32) -> KnobChange {
    KnobChange {
        knob: id(name),
        value,
    }
}
fn layout() -> PmLayout {
    PmLayout::for_version(Family::GraniteRidge, 0x00620105).unwrap()
}
/// What the PM table holds after a write of `whole` watts or amperes.
fn as_the_smu_shows(whole: u32) -> f32 {
    (whole * 1000) as f32 * 0.001
}
fn cores() -> Vec<CoreInfo> {
    (0..8)
        .map(|n| CoreInfo {
            index: n,
            logical_cpus: vec![n, n + 8],
            core_id: n,
            l3_id: Some(0),
        })
        .collect()
}
fn write_calls(handle: &FakeSmuHandle) -> Vec<SmuCall> {
    handle.log().into_iter().filter(|call| matches!(call, SmuCall::Command { mailbox, cmd, .. } if table::is_write_command(*mailbox, *cmd))).collect()
}

fn check_fractional_bios_limits() {
    for fraction in [0.0_f32, 0.4, 0.6] {
        let dir = tempfile::tempdir().unwrap();
        let cfg = HwdConfig {
            state_dir: dir.path().join("state"),
            runtime_dir: dir.path().join("runtime"),
            hardware_root: dir.path().join("hardware"),
            ..Default::default()
        };
        let store = Store::open(&cfg.state_dir).unwrap();
        store
            .write_json(
                store::CONSENT,
                &ConsentFile {
                    text_version: RISK_TEXT_VERSION,
                    accepted_at_unix_ms: 1,
                },
            )
            .unwrap();
        let (fake, handle) = FakeSmu::new();
        let mut observer = fake.clone();
        let inputs = [
            ("cpu.ppt_w", layout().ppt_limit, table::PPT_WRITE, 120, true),
            ("cpu.tdc_a", layout().tdc_limit, table::TDC_WRITE, 150, true),
            ("cpu.edc_a", layout().edc_limit, table::EDC_WRITE, 160, true),
            (
                "cpu.temp_limit_c",
                layout().tctl_limit,
                table::TCTL_WRITE,
                90,
                false,
            ),
        ];
        for (_, offset, _, base, _) in inputs {
            handle.set_pm_limit(offset, base as f32 + fraction);
        }
        let module = RyzenModule::new(Box::new(fake), Ok(cores()), Some(Verified::all())).unwrap();
        let now = Instant::now();
        let mut h = Hwd::start(&cfg, vec![Box::new(module)], &NoKernelLog, now).unwrap();
        for (name, _, cmd, base, scaled) in inputs {
            let state = h
                .knobs()
                .into_iter()
                .find(|k| k.spec.id == id(name))
                .unwrap();
            assert_eq!(state.factory, base, "{name} fraction {fraction}");
            let writes: Vec<_> = write_calls(&handle)
                .into_iter()
                .filter_map(|call| match call {
                    SmuCall::Command { cmd: c, args, .. } if c == cmd => Some(args[0]),
                    _ => None,
                })
                .collect();
            assert!(!writes.is_empty(), "{name}");
            let ceiling = if scaled {
                base as u32 * 1000
            } else {
                base as u32
            };
            assert!(writes.iter().all(|&v| v <= ceiling), "{name}: {writes:?}");
        }
        h.set_goal(Goal::HighestPerformance).unwrap();
        for (name, _, _, base, _) in inputs {
            assert!(matches!(
                h.apply_candidate(&[ch(name, base + 1)], now),
                Err(ApiError::KnobRejected {
                    rejection: Rejection::NeverAboveFactory { .. },
                    ..
                })
            ));
        }
        h.apply_candidate(
            &[
                ch("cpu.ppt_w", 110),
                ch("cpu.tdc_a", 140),
                ch("cpu.edc_a", 150),
                ch("cpu.temp_limit_c", 85),
            ],
            now,
        )
        .unwrap();
        h.factory_reset().unwrap();
        let pm = observer.pm_table().unwrap();
        for (_, offset, cmd, base, scaled) in inputs {
            let written = if scaled {
                as_the_smu_shows(base as u32)
            } else {
                base as f32
            };
            assert_eq!(layout().read_f32(&pm.bytes, offset).unwrap(), written);
            let ceiling = if scaled {
                base as u32 * 1000
            } else {
                base as u32
            };
            assert!(write_calls(&handle).iter().all(|call| match call {
                SmuCall::Command { cmd: c, args, .. } if *c == cmd => args[0] <= ceiling,
                _ => true,
            }));
        }
    }
}

#[derive(Debug)]
enum Access {
    Read(KnobId),
    Write { factory_saved: bool },
}

struct Tracked {
    inner: RyzenModule,
    calls: Arc<Mutex<Vec<Access>>>,
    factory_path: std::path::PathBuf,
}

impl HwModule for Tracked {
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
        self.calls.lock().unwrap().push(Access::Read(id.clone()));
        self.inner.read_knob(id)
    }
    fn write_knob(&mut self, id: &KnobId, value: i32) -> Result<(), HwError> {
        self.calls.lock().unwrap().push(Access::Write {
            factory_saved: self.factory_path.exists(),
        });
        self.inner.write_knob(id, value)
    }
    fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
        self.inner.telemetry()
    }
    fn thermal_limits(&self) -> Vec<ThermalLimit> {
        self.inner.thermal_limits()
    }
}

struct Rig {
    _dir: TempDir,
    h: Hwd,
    handle: FakeSmuHandle,
    observer: FakeSmu,
    store: Store,
    now: Instant,
    calls: Arc<Mutex<Vec<Access>>>,
}

impl Rig {
    fn new(
        ppt: f32,
        temp: f32,
        verified: Option<Verified>,
        consent: bool,
        co: i32,
        missing: bool,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let cfg = HwdConfig {
            state_dir: dir.path().join("state"),
            runtime_dir: dir.path().join("runtime"),
            hardware_root: dir.path().join("hardware"),
            ..Default::default()
        };
        let store = Store::open(&cfg.state_dir).unwrap();
        if consent {
            store
                .write_json(
                    store::CONSENT,
                    &ConsentFile {
                        text_version: RISK_TEXT_VERSION,
                        accepted_at_unix_ms: 1,
                    },
                )
                .unwrap();
        }
        let (mut fake, handle) = FakeSmu::new();
        handle.set_pm_limit(layout().ppt_limit, ppt);
        handle.set_pm_limit(layout().tctl_limit, temp);
        fake.command(Mailbox::Rsmu, table::BOOST_WRITE, [5400, 0, 0, 0, 0, 0])
            .unwrap();
        if co != 0 {
            fake.command(
                Mailbox::Rsmu,
                table::CO_WRITE,
                [
                    smu::co_write_arg(CoreAddr { ccd: 0, slot: 0 }, co),
                    0,
                    0,
                    0,
                    0,
                    0,
                ],
            )
            .unwrap();
        }
        let observer = fake.clone();
        if missing {
            handle.set_codename(0);
        }
        handle.clear_log();
        let module = RyzenModule::new(Box::new(fake), Ok(cores()), verified).unwrap();
        let now = Instant::now();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let module = Tracked {
            inner: module,
            calls: calls.clone(),
            factory_path: store.path(store::FACTORY),
        };
        let h = Hwd::start(&cfg, vec![Box::new(module)], &NoKernelLog, now).unwrap();
        Rig {
            _dir: dir,
            h,
            handle,
            observer,
            store,
            now,
            calls,
        }
    }
    fn standard() -> Self {
        Self::new(1000.0, 95.0, Some(Verified::all()), true, 0, false)
    }
    fn apply(&mut self, name: &str, value: i32) -> Result<(), ApiError> {
        self.h.apply_candidate(&[ch(name, value)], self.now)
    }
    fn goal(&mut self, goal: Goal) {
        self.h.set_goal(goal).unwrap();
    }
    fn state(&self, name: &str) -> aituner_schema::KnobState {
        self.h
            .knobs()
            .into_iter()
            .find(|v| v.spec.id == id(name))
            .unwrap()
    }
    fn boost(&mut self) -> u32 {
        self.observer
            .command(Mailbox::Rsmu, table::BOOST_READ, [0; 6])
            .unwrap()[0]
    }
    fn co(&mut self) -> i32 {
        let arg = smu::co_read_arg(CoreAddr { ccd: 0, slot: 0 });
        smu::decode_co(
            self.observer
                .command(Mailbox::Rsmu, table::CO_READ, [arg, 0, 0, 0, 0, 0])
                .unwrap()[0],
        )
    }
    fn ppt(&mut self) -> f32 {
        let pm = self.observer.pm_table().unwrap();
        layout().ppt_limit(&pm.bytes).unwrap()
    }
}

#[test]
fn ryzen_factory_is_read_before_any_write() {
    let r = Rig::standard();
    assert!(r.h.status().real_hardware);
    let accesses = r.calls.lock().unwrap();
    let first = accesses
        .iter()
        .position(|access| matches!(access, Access::Write { .. }))
        .unwrap();
    assert!(matches!(
        accesses[first],
        Access::Write {
            factory_saved: true
        }
    ));
    for knob in r.h.knobs() {
        assert!(
            accesses[..first]
                .iter()
                .any(|access| matches!(access, Access::Read(id) if *id == knob.spec.id)),
            "{}",
            knob.spec.id
        );
    }
    let log = r.handle.log();
    let first = log.iter().position(|x| matches!(x, SmuCall::Command { mailbox, cmd, .. } if table::is_write_command(*mailbox, *cmd))).unwrap();
    assert!(log[..first].iter().any(|x| matches!(x, SmuCall::PmTable)));
    assert!(log[..first].iter().any(|x| matches!(
        x,
        SmuCall::Command {
            cmd: table::BOOST_READ,
            ..
        }
    )));
    assert!(log[..first].iter().any(|x| matches!(
        x,
        SmuCall::Command {
            cmd: table::CO_READ,
            ..
        }
    )));
    assert_eq!(r.state(PPT).factory, 1000);
    assert_eq!(r.state(BOOST).factory, 5400);
    check_fractional_bios_limits();
}

#[test]
fn ryzen_without_consent_writes_nothing() {
    let mut r = Rig::new(1000.0, 95.0, Some(Verified::all()), false, 0, false);
    assert!(write_calls(&r.handle).is_empty());
    r.goal(Goal::HighestPerformance);
    assert_eq!(r.apply(CO, -5), Err(ApiError::ConsentRequired));
    assert!(write_calls(&r.handle).is_empty());
}

#[test]
fn ryzen_power_lowers_freely_and_never_exceeds_factory() {
    let mut r = Rig::standard();
    for goal in [
        Goal::CoolQuiet,
        Goal::CoolPerformance,
        Goal::HighestPerformance,
    ] {
        r.goal(goal);
        r.apply(PPT, 90).unwrap();
        assert_eq!(r.ppt(), as_the_smu_shows(90));
        r.h.revert_to_lkg(RevertReason::Requested).unwrap();
        assert_eq!(r.ppt(), as_the_smu_shows(1000));
    }
    assert!(matches!(
        r.apply(PPT, 1001),
        Err(ApiError::KnobRejected {
            rejection: Rejection::OutOfSafeRange { .. },
            ..
        })
    ));
    r.h.factory_reset().unwrap();
    assert_eq!(r.ppt(), as_the_smu_shows(1000));
    let mut r = Rig::new(120.0, 95.0, Some(Verified::all()), true, 0, false);
    r.goal(Goal::HighestPerformance);
    assert_eq!(
        r.apply(PPT, 121),
        Err(ApiError::KnobRejected {
            knob: id(PPT),
            rejection: Rejection::NeverAboveFactory { factory: 120 }
        })
    );
}

#[test]
fn ryzen_temp_limit_only_down() {
    let mut r = Rig::standard();
    r.goal(Goal::HighestPerformance);
    r.apply(TEMP, 90).unwrap();
    assert!(matches!(
        r.apply(TEMP, 96),
        Err(ApiError::KnobRejected {
            rejection: Rejection::OutOfSafeRange { .. },
            ..
        })
    ));
    let mut r = Rig::new(1000.0, 90.0, Some(Verified::all()), true, 0, false);
    r.goal(Goal::HighestPerformance);
    assert_eq!(
        r.apply(TEMP, 91),
        Err(ApiError::KnobRejected {
            knob: id(TEMP),
            rejection: Rejection::NeverAboveFactory { factory: 90 }
        })
    );
}

#[test]
fn ryzen_boost_climbs_one_proven_step_at_a_time() {
    let mut r = Rig::standard();
    r.goal(Goal::HighestPerformance);
    r.apply(BOOST, 5425).unwrap();
    assert_eq!(
        r.apply(BOOST, 5450),
        Err(ApiError::KnobRejected {
            knob: id(BOOST),
            rejection: Rejection::StepNotProven { lkg: 5400, max: 25 }
        })
    );
    r.h.promote_candidate(r.now).unwrap();
    assert_eq!(
        r.apply(BOOST, 5450),
        Err(ApiError::KnobRejected {
            knob: id(BOOST),
            rejection: Rejection::LkgNotStable
        })
    );
    assert!(r.h.status().lkg_stable_in_s.is_some());
    r.store.touch(store::LKG_STABLE).unwrap();
    r.apply(BOOST, 5450).unwrap();
    r.goal(Goal::CoolQuiet);
    assert_eq!(r.boost(), 5400);

    let closed = Verified {
        boost_up: false,
        ..Verified::for_family(Family::GraniteRidge)
    };
    let mut r = Rig::new(1000.0, 95.0, Some(closed), true, 0, false);
    r.goal(Goal::HighestPerformance);
    assert_eq!(
        r.apply(BOOST, 5425),
        Err(ApiError::KnobRejected {
            knob: id(BOOST),
            rejection: Rejection::NeverAboveFactory { factory: 5400 }
        })
    );
}

#[test]
fn ryzen_default_table_holds_power_current_and_temperature_at_factory() {
    // Factories below the safe maximum, so that only the factory rule refuses.
    let mut r = Rig::new(120.0, 90.0, None, true, 0, false);
    let limits = [
        (PPT, 120),
        ("cpu.tdc_a", 500),
        ("cpu.edc_a", 500),
        (TEMP, 90),
    ];
    for (name, _) in limits {
        assert!(
            r.h.knobs().iter().any(|k| k.spec.id == id(name)),
            "{name} is not offered"
        );
    }
    for goal in [
        Goal::CoolQuiet,
        Goal::CoolPerformance,
        Goal::HighestPerformance,
    ] {
        r.goal(goal);
        for (name, factory) in limits {
            assert_eq!(
                r.apply(name, factory + 1),
                Err(ApiError::KnobRejected {
                    knob: id(name),
                    rejection: Rejection::NeverAboveFactory { factory }
                }),
                "{name} {goal:?}"
            );
            r.apply(name, factory - 1).unwrap();
            r.h.revert_to_lkg(RevertReason::Requested).unwrap();
        }
    }
}

#[test]
fn ryzen_default_table_raises_boost_only_under_highest_performance_by_one_step() {
    let mut r = Rig::new(1000.0, 95.0, None, true, 0, false);
    for goal in [Goal::CoolQuiet, Goal::CoolPerformance] {
        r.goal(goal);
        assert_eq!(
            r.apply(BOOST, 5425),
            Err(ApiError::KnobRejected {
                knob: id(BOOST),
                rejection: Rejection::GoalForbidsAboveFactory { factory: 5400 }
            }),
            "{goal:?}"
        );
    }
    r.goal(Goal::HighestPerformance);
    assert_eq!(
        r.apply(BOOST, 5450),
        Err(ApiError::KnobRejected {
            knob: id(BOOST),
            rejection: Rejection::DeltaTooLarge { max: 25 }
        })
    );
    r.apply(BOOST, 5425).unwrap();
    assert_eq!(r.boost(), 5425);
}

#[test]
fn ryzen_out_of_safe_range_is_rejected_without_write() {
    let mut r = Rig::standard();
    r.goal(Goal::CoolPerformance);
    r.handle.clear_log();
    assert!(matches!(
        r.apply(CO, -45),
        Err(ApiError::KnobRejected {
            rejection: Rejection::OutOfSafeRange { .. },
            ..
        })
    ));
    assert!(write_calls(&r.handle).is_empty());
}

#[test]
fn ryzen_ignored_write_reverts() {
    let mut r = Rig::standard();
    r.goal(Goal::CoolPerformance);
    r.handle.ignore_writes(true);
    assert!(matches!(
        r.apply(CO, -5),
        Err(ApiError::ReadbackMismatch {
            wrote: -5,
            read: 0,
            ..
        })
    ));
    assert_eq!(r.co(), 0);
    assert!(!r.h.status().candidate_active);
}

#[test]
fn ryzen_stale_pm_table_reverts() {
    let mut r = Rig::standard();
    r.goal(Goal::CoolPerformance);
    r.handle.freeze_pm_reads(100);
    assert_eq!(
        r.apply(PPT, 90),
        Err(ApiError::ReadbackMismatch {
            knob: id(PPT),
            wrote: 90,
            read: 1000
        })
    );
    assert!(r.h.events_since(0).iter().any(|e| e.kind
        == EventKind::CandidateReverted {
            reason: RevertReason::ReadbackMismatch
        }));
    assert_eq!(r.state(PPT).lkg, 1000);
    r.handle.freeze_pm_reads(0);
    assert_eq!(r.ppt(), as_the_smu_shows(1000));
}

#[test]
fn ryzen_poll_timeout_with_distinct_value_reverts_even_if_later_read_matches() {
    let mut r = Rig::standard();
    r.goal(Goal::CoolPerformance);
    r.handle.freeze_pm_reads(10);
    assert_eq!(
        r.apply(PPT, 90),
        Err(ApiError::ReadbackMismatch {
            knob: id(PPT),
            wrote: 90,
            read: 1000,
        })
    );
    assert!(r.h.events_since(0).iter().any(|e| e.kind
        == EventKind::CandidateReverted {
            reason: RevertReason::ReadbackMismatch
        }));
    assert!(!r.h.status().candidate_active);
    assert_eq!(r.ppt(), as_the_smu_shows(1000));
}

#[test]
fn ryzen_echo_read_is_an_error() {
    let mut r = Rig::standard();
    r.goal(Goal::CoolPerformance);
    r.handle.echo_reads(true);
    let error = r.apply("cpu.co.core1", -5).unwrap_err();
    assert!(
        matches!(error, ApiError::Hardware { ref message, .. } if message.contains("echoed")),
        "{error:?}"
    );
    assert!(!r.h.status().candidate_active);
}

#[test]
fn ryzen_thermal_trip_reverts_candidate() {
    let mut r = Rig::standard();
    r.goal(Goal::CoolPerformance);
    r.apply(CO, -5).unwrap();
    r.handle.set_tctl(98.0);
    r.h.tick(r.now + Duration::from_secs(1));
    assert_eq!(r.co(), 0);
    assert!(
        r.h.events_since(0)
            .iter()
            .any(|e| matches!(e.kind, EventKind::ThermalTrip { .. }))
    );
    assert!(r.h.events_since(0).iter().any(|e| e.kind
        == EventKind::CandidateReverted {
            reason: RevertReason::Thermal
        }));
}

#[test]
fn ryzen_factory_reset_restores_every_knob() {
    let mut r = Rig::standard();
    let factory: Vec<_> =
        r.h.knobs()
            .into_iter()
            .map(|k| (k.spec.id, k.factory))
            .collect();
    r.goal(Goal::HighestPerformance);
    let mut changes = vec![
        ch(BOOST, 5425),
        ch(PPT, 90),
        ch(TEMP, 90),
        ch("cpu.tdc_a", 450),
        ch("cpu.edc_a", 450),
    ];
    changes.extend((0..8).map(|n| ch(&format!("cpu.co.core{n}"), -5)));
    r.h.apply_candidate(&changes, r.now).unwrap();
    let before = r.observer.pm_table().unwrap();
    assert_eq!(
        layout().tdc_limit(&before.bytes).unwrap(),
        as_the_smu_shows(450)
    );
    assert_eq!(
        layout().edc_limit(&before.bytes).unwrap(),
        as_the_smu_shows(450)
    );
    for slot in 0..8 {
        let arg = smu::co_read_arg(CoreAddr { ccd: 0, slot });
        assert_eq!(
            smu::decode_co(
                r.observer
                    .command(Mailbox::Rsmu, table::CO_READ, [arg, 0, 0, 0, 0, 0])
                    .unwrap()[0]
            ),
            -5
        );
    }
    r.h.factory_reset().unwrap();
    for (knob, value) in factory {
        let actual = r.h.knobs().into_iter().find(|k| k.spec.id == knob).unwrap();
        assert_eq!((actual.current, actual.lkg), (value, value), "{knob}");
    }
    assert_eq!(r.co(), 0);
    assert_eq!(r.boost(), 5400);
    assert_eq!(r.ppt(), as_the_smu_shows(1000));
    let after = r.observer.pm_table().unwrap();
    assert_eq!(
        layout().tdc_limit(&after.bytes).unwrap(),
        as_the_smu_shows(500)
    );
    assert_eq!(
        layout().edc_limit(&after.bytes).unwrap(),
        as_the_smu_shows(500)
    );
    for slot in 0..8 {
        let arg = smu::co_read_arg(CoreAddr { ccd: 0, slot });
        assert_eq!(
            smu::decode_co(
                r.observer
                    .command(Mailbox::Rsmu, table::CO_READ, [arg, 0, 0, 0, 0, 0])
                    .unwrap()[0]
            ),
            0
        );
    }
}

#[test]
fn ryzen_resume_retries_while_smu_busy() {
    let mut r = Rig::standard();
    r.goal(Goal::CoolPerformance);
    r.apply(CO, -5).unwrap();
    r.h.promote_candidate(r.now).unwrap();
    r.h.prepare_for_sleep();
    let arg = smu::co_write_arg(CoreAddr { ccd: 0, slot: 0 }, 0);
    r.observer
        .command(Mailbox::Rsmu, table::CO_WRITE, [arg, 0, 0, 0, 0, 0])
        .unwrap();
    assert_eq!(r.co(), 0);
    r.handle.busy_for(4);
    assert_eq!(r.h.resume_after_sleep(r.now), ReapplyOutcome::RetryLater);
    assert!(r.h.reapply_pending());
    r.handle.clear_log();
    assert_eq!(
        r.h.reapply(r.now + Duration::from_secs(1), false),
        ReapplyOutcome::Done
    );
    assert!(!r.h.reapply_pending());
    let expected = smu::co_write_arg(CoreAddr { ccd: 0, slot: 0 }, -5);
    assert!(write_calls(&r.handle).iter().any(|call| matches!(call, SmuCall::Command { cmd: table::CO_WRITE, args, .. } if args[0] == expected)));
    assert_eq!(r.co(), -5);
}

#[test]
fn ryzen_bios_co_outside_safe_range_hides_that_core() {
    let r = Rig::new(1000.0, 95.0, Some(Verified::all()), true, -45, false);
    let knobs = r.h.knobs();
    assert!(!knobs.iter().any(|k| k.spec.id == id(CO)));
    assert_eq!(
        knobs
            .iter()
            .filter(|k| k.spec.id.as_str().starts_with("cpu.co.core"))
            .count(),
        7
    );
    assert!(r.h.events_since(0).iter().any(|e| matches!(&e.kind, EventKind::FactoryOutOfRange { knob, factory: -45, .. } if *knob == id(CO))));
}

#[test]
fn ryzen_without_driver_is_monitor_only() {
    let mut r = Rig::new(1000.0, 95.0, Some(Verified::all()), true, 0, true);
    assert!(r.h.status().monitor_only);
    assert!(!r.h.status().real_hardware);
    assert!(r.h.knobs().is_empty());
    r.goal(Goal::HighestPerformance);
    assert_eq!(r.apply(CO, -5), Err(ApiError::MonitorOnly));
    assert!(write_calls(&r.handle).is_empty());
}

/// A rejected command as the real driver shows it: status OK, argument
/// unchanged, nothing carried out.
#[test]
fn ryzen_resume_retries_when_the_driver_reports_rejects_as_ok() {
    let mut r = Rig::standard();
    r.goal(Goal::CoolPerformance);
    r.apply("cpu.co.core3", -5).unwrap();
    r.h.promote_candidate(r.now).unwrap();
    r.h.prepare_for_sleep();
    r.handle.driver_style(true);
    r.handle.echo_reads(true);
    r.handle.ignore_writes(true);
    assert_eq!(r.h.resume_after_sleep(r.now), ReapplyOutcome::RetryLater);
    assert!(r.h.reapply_pending());
    assert!(!r.h.status().monitor_only);
    r.handle.echo_reads(false);
    r.handle.ignore_writes(false);
    assert_eq!(
        r.h.reapply(r.now + Duration::from_secs(1), false),
        ReapplyOutcome::Done
    );
    assert!(!r.h.reapply_pending());
}

/// The SMU stops answering for a while: from the next write to core 0 on,
/// `lies` commands of any kind come back as the driver shows a reject (status
/// OK, argument unchanged, nothing carried out).
struct DeadWindowFromCore0Write {
    inner: FakeSmu,
    lies: Arc<Mutex<usize>>,
    started: bool,
}

type Acc<T> = Result<T, aituner_hw_ryzen_zen45::access::AccessError>;

impl Backend for DeadWindowFromCore0Write {
    fn identity(&self) -> Acc<aituner_hw_ryzen_zen45::access::CpuIdentity> {
        self.inner.identity()
    }
    fn codename(&self) -> Acc<u32> {
        self.inner.codename()
    }
    fn command(&mut self, m: Mailbox, c: u32, a: [u32; 6]) -> Acc<[u32; 6]> {
        let mut lies = self.lies.lock().unwrap();
        if *lies > 0 && (self.started || (c == table::CO_WRITE && a[0] >> 20 == 0)) {
            self.started = true;
            *lies -= 1;
            return Ok(a);
        }
        drop(lies);
        self.inner.command(m, c, a)
    }
    fn pm_table(&mut self) -> Acc<aituner_hw_ryzen_zen45::access::PmTable> {
        self.inner.pm_table()
    }
    fn smn_read(&mut self, addr: u32) -> Acc<u32> {
        self.inner.smn_read(addr)
    }
    fn tctl_c(&mut self) -> Acc<f64> {
        self.inner.tctl_c()
    }
    fn core_freq_mhz(&mut self, cpu: u32) -> Acc<f64> {
        self.inner.core_freq_mhz(cpu)
    }
    fn pause(&mut self, d: Duration) {
        self.inner.pause(d);
    }
}

fn plain_cfg(dir: &TempDir, boot: u32) -> HwdConfig {
    HwdConfig {
        start_read_pause_ms: 0,
        state_dir: dir.path().join("state"),
        runtime_dir: dir.path().join(format!("runtime{boot}")),
        hardware_root: dir.path().join("hardware"),
        ..Default::default()
    }
}

fn plain_consent(cfg: &HwdConfig) {
    Store::open(&cfg.state_dir)
        .unwrap()
        .write_json(
            store::CONSENT,
            &ConsentFile {
                text_version: RISK_TEXT_VERSION,
                accepted_at_unix_ms: 1,
            },
        )
        .unwrap();
}

#[test]
fn ryzen_core_zero_restore_is_never_verified_by_a_rejected_read() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = plain_cfg(&dir, 1);
    plain_consent(&cfg);
    let (fake, _) = FakeSmu::new();
    let mut observer = fake.clone();
    let lies = Arc::new(Mutex::new(0));
    let module = RyzenModule::new(
        Box::new(DeadWindowFromCore0Write {
            inner: fake,
            lies: lies.clone(),
            started: false,
        }),
        Ok(cores()),
        None,
    )
    .unwrap();
    let mut h = Hwd::start(&cfg, vec![Box::new(module)], &NoKernelLog, Instant::now()).unwrap();
    h.set_goal(Goal::CoolPerformance).unwrap();
    h.apply_candidate(&[ch(CO, -5)], Instant::now()).unwrap();
    // The window starts with the write that restores core 0 and covers the next read.
    *lies.lock().unwrap() = 2;
    let reverted = h.revert_to_lkg(RevertReason::Requested);
    let out = observer
        .command(Mailbox::Rsmu, table::CO_READ, [0; 6])
        .unwrap();
    let chip = smu::decode_co(out[0]);
    let told = h
        .knobs()
        .into_iter()
        .find(|k| k.spec.id == id(CO))
        .unwrap()
        .current;
    assert!(
        reverted.is_err() || told == chip,
        "{reverted:?}: hwd says {told}, chip holds {chip}"
    );
}

#[test]
fn ryzen_x3d_with_consent_sends_no_write_command() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = plain_cfg(&dir, 1);
    plain_consent(&cfg);
    let (fake, handle) = FakeSmu::new();
    let mut cpu = fake.identity().unwrap();
    cpu.model_name = "AMD Ryzen Test 8-Core X3D Processor".into();
    handle.set_identity(cpu);
    let module = RyzenModule::new(Box::new(fake), Ok(cores()), None).unwrap();
    let mut h = Hwd::start(&cfg, vec![Box::new(module)], &NoKernelLog, Instant::now()).unwrap();
    h.set_goal(Goal::CoolPerformance).unwrap();
    assert!(h.knobs().is_empty());
    assert!(h.status().monitor_only);
    assert_eq!(
        h.apply_candidate(&[ch(BOOST, 5000)], Instant::now()),
        Err(ApiError::MonitorOnly)
    );
    assert!(
        write_calls(&handle).is_empty(),
        "{:?}",
        write_calls(&handle)
    );
}

fn plain_start(cfg: &HwdConfig, backend: impl Backend + 'static) -> Hwd {
    let module = RyzenModule::new(Box::new(backend), Ok(cores()), None).unwrap();
    Hwd::start(cfg, vec![Box::new(module)], &NoKernelLog, Instant::now()).unwrap()
}

/// Boot 1: core 0 kept at -5.
fn keep_core_zero(dir: &TempDir) {
    let cfg = plain_cfg(dir, 1);
    plain_consent(&cfg);
    let mut h = plain_start(&cfg, FakeSmu::new().0);
    h.set_goal(Goal::CoolPerformance).unwrap();
    h.apply_candidate(&[ch(CO, -5)], Instant::now()).unwrap();
    h.promote_candidate(Instant::now()).unwrap();
    h.shutdown();
}

fn lkg_of_core_zero(h: &Hwd) -> i32 {
    h.knobs()
        .into_iter()
        .find(|k| k.spec.id == id(CO))
        .unwrap()
        .lkg
}

/// The SMU is busy for a while after the module was built: the daemon asks
/// again instead of failing to start.
#[test]
fn ryzen_start_waits_for_a_busy_smu() {
    let dir = tempfile::tempdir().unwrap();
    keep_core_zero(&dir);
    let (fake, handle) = FakeSmu::new();
    handle.driver_style(true);
    let module = RyzenModule::new(Box::new(fake), Ok(cores()), None).unwrap();
    // Longer than the module's own four tries: its first read says not ready.
    handle.busy_for(6);
    let h = Hwd::start(
        &plain_cfg(&dir, 2),
        vec![Box::new(module)],
        &NoKernelLog,
        Instant::now(),
    )
    .expect("a busy SMU does not stop the start");
    assert_eq!(lkg_of_core_zero(&h), -5);
    assert!(!h.status().monitor_only);
}

/// The SMU is busy while the module is built: the CO knobs stay offered, so
/// a later save does not lose the kept values.
#[test]
fn ryzen_busy_while_building_keeps_the_co_values() {
    let dir = tempfile::tempdir().unwrap();
    keep_core_zero(&dir);
    let (fake, handle) = FakeSmu::new();
    handle.driver_style(true);
    handle.busy_for(10);
    let mut h = plain_start(&plain_cfg(&dir, 2), fake);
    assert_eq!(lkg_of_core_zero(&h), -5);
    h.apply_candidate(&[ch(BOOST, 4950)], Instant::now())
        .unwrap();
    h.promote_candidate(Instant::now()).unwrap();
    h.shutdown();
    drop(h);
    let h = plain_start(&plain_cfg(&dir, 3), FakeSmu::new().0);
    assert_eq!(lkg_of_core_zero(&h), -5);
}

/// An SMU that never processes a read command and gives no PM table the module
/// knows: the module is built, the daemon asks a bounded number of times and
/// then runs without the knobs instead of failing to start.
#[test]
fn ryzen_never_processed_reads_leave_the_daemon_monitor_only() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = plain_cfg(&dir, 1);
    plain_consent(&cfg);
    let (fake, handle) = FakeSmu::new();
    handle.echo_reads(true);
    handle.set_pm_version(0x1234_5678);
    let module = RyzenModule::new(Box::new(fake), Ok(cores()), None).unwrap();
    let mut h = Hwd::start(&cfg, vec![Box::new(module)], &NoKernelLog, Instant::now())
        .expect("an SMU that never answers does not stop the start");
    assert!(h.knobs().is_empty());
    assert!(h.status().monitor_only);
    assert!(
        write_calls(&handle).is_empty(),
        "{:?}",
        write_calls(&handle)
    );
    assert_eq!(h.factory_reset(), Err(ApiError::MonitorOnly));
}

/// The fake hands out the PM table while it answers no read command, so power
/// and temperature stay offered where Curve Optimizer and boost never do. The
/// real driver sends a transfer command through the same mailbox to read the
/// table; whether a real SMU can be in this state is not known. Only the values read
/// are written back, and the kept Curve Optimizer value survives that run.
#[test]
fn ryzen_never_processed_reads_keep_the_pm_limits_and_the_kept_co_value() {
    let dir = tempfile::tempdir().unwrap();
    keep_core_zero(&dir);
    let (fake, handle) = FakeSmu::new();
    handle.echo_reads(true);
    let mut h = plain_start(&plain_cfg(&dir, 2), fake);
    let mut offered: Vec<_> = h.knobs().into_iter().map(|k| k.spec.id).collect();
    offered.sort();
    let limits = ["cpu.edc_a", "cpu.ppt_w", "cpu.tdc_a", "cpu.temp_limit_c"];
    assert_eq!(offered, limits.map(id));
    for call in write_calls(&handle) {
        let SmuCall::Command { cmd, args, .. } = call else {
            continue;
        };
        let factory = match cmd {
            table::PPT_WRITE => 1_000_000,
            table::TDC_WRITE | table::EDC_WRITE => 500_000,
            table::TCTL_WRITE => 95,
            _ => panic!("unexpected write {cmd:#x}"),
        };
        assert_eq!(args[0], factory, "{cmd:#x}");
    }
    h.apply_candidate(&[ch(PPT, 900)], Instant::now()).unwrap();
    h.promote_candidate(Instant::now()).unwrap();
    h.shutdown();
    drop(h);
    let h = plain_start(&plain_cfg(&dir, 3), FakeSmu::new().0);
    assert_eq!(lkg_of_core_zero(&h), -5);
}

/// An SMU whose BIOS boost limit is `mhz`.
fn bios_boost(mhz: u32) -> (FakeSmu, FakeSmuHandle) {
    let (mut fake, handle) = FakeSmu::new();
    fake.command(Mailbox::Rsmu, table::BOOST_WRITE, [mhz, 0, 0, 0, 0, 0])
        .unwrap();
    handle.clear_log();
    (fake, handle)
}

fn boost_of(fake: &mut FakeSmu) -> u32 {
    fake.command(Mailbox::Rsmu, table::BOOST_READ, [0; 6])
        .unwrap()[0]
}

fn saved_lkg(cfg: &HwdConfig, name: &str) -> i32 {
    let store = Store::open(&cfg.state_dir).unwrap();
    let store::ReadOutcome::Ok(values) =
        store.read_json::<std::collections::BTreeMap<KnobId, i32>>(store::LKG)
    else {
        panic!("no saved values");
    };
    values[&id(name)]
}

fn state_of(h: &Hwd, name: &str) -> aituner_schema::KnobState {
    h.knobs()
        .into_iter()
        .find(|k| k.spec.id == id(name))
        .unwrap_or_else(|| panic!("{name} is not offered"))
}

fn written_boost(handle: &FakeSmuHandle) -> Vec<u32> {
    write_calls(handle)
        .into_iter()
        .filter_map(|call| match call {
            SmuCall::Command {
                cmd: table::BOOST_WRITE,
                args,
                ..
            } => Some(args[0]),
            _ => None,
        })
        .collect()
}

/// Boot 1 with a BIOS boost limit of 5750: a Curve Optimizer value is kept,
/// and with it a boost value of 5750 plus `raise`.
fn keep_under_5750(dir: &TempDir, goal: Goal, raise: i32) {
    let cfg = plain_cfg(dir, 1);
    plain_consent(&cfg);
    let mut h = plain_start(&cfg, bios_boost(5750).0);
    h.set_goal(goal).unwrap();
    let mut changes = vec![ch(CO, -5)];
    if raise != 0 {
        changes.push(ch(BOOST, 5750 + raise));
    }
    h.apply_candidate(&changes, Instant::now()).unwrap();
    h.promote_candidate(Instant::now()).unwrap();
    h.shutdown();
    assert_eq!(saved_lkg(&cfg, BOOST), 5750 + raise);
}

/// Boot 2 finds the BIOS limit lowered to 5550: nothing brings the old value
/// back in that boot.
fn assert_lowered_bios_limit_holds(goal: Goal, raise: i32) {
    let dir = tempfile::tempdir().unwrap();
    keep_under_5750(&dir, goal, raise);
    let cfg = plain_cfg(&dir, 2);
    let (fake, handle) = bios_boost(5550);
    let mut chip = fake.clone();
    let mut h = plain_start(&cfg, fake);
    let written = written_boost(&handle);
    assert!(
        !written.is_empty() && written.iter().all(|&v| v == 5550),
        "{written:?}"
    );
    assert_eq!(state_of(&h, BOOST).factory, 5550);
    assert_eq!(state_of(&h, BOOST).lkg, 5550);
    assert_eq!(saved_lkg(&cfg, BOOST), 5550);
    assert_eq!(lkg_of_core_zero(&h), -5);
    assert!(h.events_since(0).iter().any(|e| e.kind
        == EventKind::BiosLimitLowered {
            knob: id(BOOST),
            factory: 5750,
            now: 5550
        }));

    h.prepare_for_sleep();
    assert_eq!(h.resume_after_sleep(Instant::now()), ReapplyOutcome::Done);
    h.apply_candidate(&[ch(BOOST, 5500)], Instant::now())
        .unwrap();
    h.revert_to_lkg(RevertReason::Requested).unwrap();
    assert_eq!(boost_of(&mut chip), 5550);
    h.shutdown();
    drop(h);
    let mut h = plain_start(&cfg, chip.clone());
    assert_eq!(state_of(&h, BOOST).lkg, 5550);
    h.factory_reset().unwrap();
    assert_eq!(boost_of(&mut chip), 5550);
    assert!(written_boost(&handle).iter().all(|&v| v <= 5550));
}

#[test]
fn ryzen_bios_lowered_boost_limit_holds_under_cool_quiet() {
    assert_lowered_bios_limit_holds(Goal::CoolQuiet, 0);
}

#[test]
fn ryzen_bios_lowered_boost_limit_replaces_the_kept_old_factory_under_highest_performance() {
    assert_lowered_bios_limit_holds(Goal::HighestPerformance, 0);
}

#[test]
fn ryzen_bios_lowered_boost_limit_drops_a_raise_proven_over_the_old_one() {
    assert_lowered_bios_limit_holds(Goal::HighestPerformance, 25);
}

#[test]
fn ryzen_restart_in_the_same_boot_keeps_a_raise_proven_over_the_lowered_limit() {
    let dir = tempfile::tempdir().unwrap();
    keep_under_5750(&dir, Goal::HighestPerformance, 25);
    let cfg = plain_cfg(&dir, 2);
    let (fake, _) = bios_boost(5550);
    let mut chip = fake.clone();
    let mut h = plain_start(&cfg, fake);
    Store::open(&cfg.state_dir)
        .unwrap()
        .touch(store::LKG_STABLE)
        .unwrap();
    h.apply_candidate(&[ch(BOOST, 5575)], Instant::now())
        .unwrap();
    h.promote_candidate(Instant::now()).unwrap();
    h.shutdown();
    drop(h);
    let h = plain_start(&cfg, chip.clone());
    assert_eq!(state_of(&h, BOOST).factory, 5550);
    assert_eq!(state_of(&h, BOOST).lkg, 5575);
    assert_eq!(boost_of(&mut chip), 5575);
}

/// Boot 1 has factory 5750; Boot 2 sees BIOS 5550 and proves 5575 on top of it.
fn prove_5575_under_lowered_5550(dir: &TempDir) {
    keep_under_5750(dir, Goal::HighestPerformance, 25);
    let cfg = plain_cfg(dir, 2);
    let (fake, _) = bios_boost(5550);
    let mut h = plain_start(&cfg, fake);
    Store::open(&cfg.state_dir)
        .unwrap()
        .touch(store::LKG_STABLE)
        .unwrap();
    h.apply_candidate(&[ch(BOOST, 5575)], Instant::now())
        .unwrap();
    h.promote_candidate(Instant::now()).unwrap();
    h.shutdown();
    assert_eq!(saved_lkg(&cfg, BOOST), 5575);
}

#[test]
fn ryzen_reboot_keeps_a_raise_proven_over_the_same_lowered_limit() {
    let dir = tempfile::tempdir().unwrap();
    prove_5575_under_lowered_5550(&dir);
    let cfg = plain_cfg(&dir, 3);
    let (fake, _) = bios_boost(5550);
    let mut chip = fake.clone();
    let h = plain_start(&cfg, fake);
    assert_eq!(state_of(&h, BOOST).factory, 5550);
    assert_eq!(state_of(&h, BOOST).lkg, 5575);
    assert_eq!(saved_lkg(&cfg, BOOST), 5575);
    assert_eq!(boost_of(&mut chip), 5575);
}

#[test]
fn ryzen_reboot_drops_a_raise_when_bios_lowers_the_limit_again() {
    let dir = tempfile::tempdir().unwrap();
    prove_5575_under_lowered_5550(&dir);
    let cfg = plain_cfg(&dir, 3);
    let (fake, _) = bios_boost(5400);
    let mut chip = fake.clone();
    let h = plain_start(&cfg, fake);
    assert_eq!(state_of(&h, BOOST).factory, 5400);
    assert_eq!(state_of(&h, BOOST).lkg, 5400);
    assert_eq!(saved_lkg(&cfg, BOOST), 5400);
    assert_eq!(boost_of(&mut chip), 5400);
}

#[test]
fn ryzen_reboot_drops_a_raise_without_previous_boot_file() {
    let dir = tempfile::tempdir().unwrap();
    prove_5575_under_lowered_5550(&dir);
    let cfg = plain_cfg(&dir, 3);
    Store::open(&cfg.state_dir)
        .unwrap()
        .remove(store::BOOT)
        .unwrap();
    let (fake, _) = bios_boost(5550);
    let mut chip = fake.clone();
    let h = plain_start(&cfg, fake);
    assert_eq!(state_of(&h, BOOST).factory, 5550);
    assert_eq!(state_of(&h, BOOST).lkg, 5550);
    assert_eq!(saved_lkg(&cfg, BOOST), 5550);
    assert_eq!(boost_of(&mut chip), 5550);
}

#[test]
fn ryzen_reboot_drops_a_raise_with_damaged_previous_boot_file() {
    let dir = tempfile::tempdir().unwrap();
    prove_5575_under_lowered_5550(&dir);
    let cfg = plain_cfg(&dir, 3);
    let store = Store::open(&cfg.state_dir).unwrap();
    std::fs::write(store.path(store::BOOT), b"{not valid json").unwrap();
    let (fake, _) = bios_boost(5550);
    let mut chip = fake.clone();
    let h = plain_start(&cfg, fake);
    assert_eq!(state_of(&h, BOOST).factory, 5550);
    assert_eq!(state_of(&h, BOOST).lkg, 5550);
    assert_eq!(saved_lkg(&cfg, BOOST), 5550);
    assert_eq!(boost_of(&mut chip), 5550);
}

#[test]
fn ryzen_restart_in_the_same_boot_keeps_a_proven_raise() {
    let dir = tempfile::tempdir().unwrap();
    keep_under_5750(&dir, Goal::HighestPerformance, 25);
    let (fake, _) = bios_boost(5775);
    let mut chip = fake.clone();
    // The same boot as the one that raised it: its runtime directory.
    let h = plain_start(&plain_cfg(&dir, 1), fake);
    assert_eq!(state_of(&h, BOOST).factory, 5750);
    assert_eq!(state_of(&h, BOOST).lkg, 5775);
    assert_eq!(boost_of(&mut chip), 5775);
}

/// Boot 1: core 0 kept at -5 and PPT at 900.
fn keep_core_zero_and_ppt(dir: &TempDir) {
    let cfg = plain_cfg(dir, 1);
    plain_consent(&cfg);
    let mut h = plain_start(&cfg, FakeSmu::new().0);
    h.set_goal(Goal::CoolPerformance).unwrap();
    h.apply_candidate(&[ch(CO, -5), ch(PPT, 900)], Instant::now())
        .unwrap();
    h.promote_candidate(Instant::now()).unwrap();
    h.shutdown();
}

fn start_with(cfg: &HwdConfig, module: RyzenModule) -> Result<Hwd, String> {
    Hwd::start(cfg, vec![Box::new(module)], &NoKernelLog, Instant::now()).map_err(|e| e.to_string())
}

#[test]
fn ryzen_empty_pm_table_at_the_first_factory_read_is_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = plain_cfg(&dir, 1);
    plain_consent(&cfg);
    let (fake, handle) = FakeSmu::new();
    let module = RyzenModule::new(Box::new(fake), Ok(cores()), None).unwrap();
    handle.empty_pm_reads(3);
    let h = start_with(&cfg, module).expect("an empty PM table does not stop the start");
    assert_eq!(state_of(&h, PPT).factory, 1000);
    assert_eq!(h.knobs().len(), 13);
}

#[test]
fn ryzen_empty_pm_table_after_wake_keeps_the_kept_values() {
    let dir = tempfile::tempdir().unwrap();
    keep_core_zero_and_ppt(&dir);
    let cfg = plain_cfg(&dir, 2);
    let (fake, handle) = FakeSmu::new();
    let mut chip = fake.clone();
    let mut h = plain_start(&cfg, fake);
    h.prepare_for_sleep();
    handle.empty_pm_reads(12);
    let first = h.resume_after_sleep(Instant::now());
    if first == ReapplyOutcome::RetryLater {
        assert_eq!(h.reapply(Instant::now(), false), ReapplyOutcome::Done);
    }
    assert_eq!(state_of(&h, PPT).lkg, 900);
    assert_eq!(lkg_of_core_zero(&h), -5);
    assert_eq!(saved_lkg(&cfg, PPT), 900);
    assert!(!h.status().monitor_only);
    let pm = chip.pm_table().unwrap();
    assert_eq!(
        layout().ppt_limit(&pm.bytes).unwrap(),
        as_the_smu_shows(900)
    );
}

#[test]
fn ryzen_pm_table_that_stays_empty_after_wake_ends_safely() {
    let dir = tempfile::tempdir().unwrap();
    keep_core_zero_and_ppt(&dir);
    let cfg = plain_cfg(&dir, 2);
    let (fake, handle) = FakeSmu::new();
    let mut h = plain_start(&cfg, fake);
    h.prepare_for_sleep();
    handle.empty_pm_reads(usize::MAX);
    handle.clear_log();
    assert_eq!(
        h.resume_after_sleep(Instant::now()),
        ReapplyOutcome::RetryLater
    );
    assert_eq!(h.reapply(Instant::now(), true), ReapplyOutcome::Done);
    assert!(h.status().monitor_only);
    assert!(handle.log().len() < 2_000, "{}", handle.log().len());
    assert_eq!(saved_lkg(&cfg, PPT), 900);
    assert_eq!(saved_lkg(&cfg, CO), -5);
}

#[test]
fn ryzen_pm_table_that_stays_empty_at_start_leaves_the_limits_out() {
    let dir = tempfile::tempdir().unwrap();
    keep_core_zero_and_ppt(&dir);
    let cfg = plain_cfg(&dir, 2);
    let (fake, handle) = FakeSmu::new();
    handle.empty_pm_reads(usize::MAX);
    let module = RyzenModule::new(Box::new(fake), Ok(cores()), None).unwrap();
    let h = start_with(&cfg, module).expect("an empty PM table does not stop the start");
    assert_eq!(h.knobs().len(), 9);
    assert!(!h.knobs().iter().any(|k| k.spec.id == id(PPT)));
    assert_eq!(lkg_of_core_zero(&h), -5);
    assert_eq!(saved_lkg(&cfg, PPT), 900);
    assert!(write_calls(&handle).iter().all(|call| matches!(
        call,
        SmuCall::Command {
            cmd: table::CO_WRITE | table::BOOST_WRITE,
            ..
        }
    )));
}

/// The boot value, not what the hardware holds, says what the BIOS set.
#[test]
fn ryzen_restart_in_the_same_boot_after_lowering_boost_is_no_bios_change() {
    let dir = tempfile::tempdir().unwrap();
    keep_under_5750(&dir, Goal::HighestPerformance, -25);
    let (fake, _) = bios_boost(5725);
    let h = plain_start(&plain_cfg(&dir, 1), fake);
    assert_eq!(state_of(&h, BOOST).factory, 5750);
    assert_eq!(state_of(&h, BOOST).lkg, 5725);
    assert!(
        !h.events_since(0)
            .iter()
            .any(|e| matches!(e.kind, EventKind::BiosLimitLowered { .. }))
    );
}

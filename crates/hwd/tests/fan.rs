//! hwd on the real fan module, over a fake `hwmon` tree in a temporary
//! directory.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicI32, Ordering},
};
use std::time::{Duration, Instant};

use aituner_hw_api::{CheckError, HwError, HwModule};
use aituner_hw_hwmon_fan::FanModule;
use aituner_hwd::{
    config::{HardwareSelect, HwdConfig},
    core::{Hwd, ReapplyOutcome},
    registry,
    store::{self, ConsentFile, FailuresFile, ReadOutcome, Store},
};
use aituner_platform::NoKernelLog;
use aituner_schema::{
    ApiError, CoolingEmergency, Direction, EventKind, Goal, KnobChange, KnobId, KnobSpec,
    RISK_TEXT_VERSION, Rejection, RevertReason, Sample, ThermalLimit, Unit,
};
use tempfile::TempDir;

/// The curve point the tests move: 150 from the factory, followed by a point
/// at 60 degrees, so its floor is 77.
const POINT: &str = "fan.nct6799.pwm2_point2";

/// Curve points as (degrees, raw PWM), all above their floors.
const CURVE: [(i32, i32); 5] = [(30, 90), (50, 150), (60, 160), (70, 200), (75, 255)];

fn id(name: &str) -> KnobId {
    name.parse().unwrap()
}

fn change(knob: &str, value: i32) -> [KnobChange; 1] {
    [KnobChange {
        knob: id(knob),
        value,
    }]
}

struct Board(TempDir);

impl Board {
    fn new() -> Board {
        Board::with_curve(CURVE)
    }

    fn with_curve(curve: [(i32, i32); 5]) -> Board {
        let board = Board(tempfile::tempdir().unwrap());
        fs::create_dir_all(board.chip()).unwrap();
        board.write("name", "nct6799");
        board.write("temp1_input", "42000");
        board.write("pwm2", "100");
        board.write("pwm2_enable", "5");
        board.write("pwm2_temp_sel", "1");
        for (index, (temp_c, pwm)) in curve.iter().enumerate() {
            let point = format!("pwm2_auto_point{}", index + 1);
            board.write(&format!("{point}_temp"), &(temp_c * 1000).to_string());
            board.write(&format!("{point}_pwm"), &pwm.to_string());
        }
        store(&board.config())
            .write_json(
                store::CONSENT,
                &ConsentFile {
                    text_version: RISK_TEXT_VERSION,
                    accepted_at_unix_ms: 1,
                },
            )
            .unwrap();
        board
    }

    fn chip(&self) -> PathBuf {
        self.0.path().join("hardware/sys/class/hwmon/hwmon0")
    }

    fn write(&self, file: &str, content: &str) {
        fs::write(self.chip().join(file), format!("{content}\n")).unwrap();
    }

    /// The PWM value of each curve point.
    fn curve(&self) -> Vec<i32> {
        (1..=CURVE.len())
            .map(|point| {
                let file = self.chip().join(format!("pwm2_auto_point{point}_pwm"));
                fs::read_to_string(file).unwrap().trim().parse().unwrap()
            })
            .collect()
    }

    fn config(&self) -> HwdConfig {
        HwdConfig {
            state_dir: self.0.path().join("state"),
            runtime_dir: self.0.path().join("runtime"),
            hardware_root: self.0.path().join("hardware"),
            ..Default::default()
        }
    }

    /// Starts hwd with the fan module as its only module.
    fn start(&self) -> Hwd {
        let cfg = self.config();
        let module = FanModule::detect(&cfg.hardware_root).expect("fan module");
        Hwd::start(&cfg, vec![Box::new(module)], &NoKernelLog, Instant::now()).unwrap()
    }

    /// An hwd that keeps [`POINT`] at 120.
    fn slowed(&self) -> Hwd {
        let mut h = self.start();
        h.set_goal(Goal::CoolPerformance).unwrap();
        h.apply_candidate(&change(POINT, 120), Instant::now())
            .unwrap();
        h.promote_candidate(Instant::now()).unwrap();
        assert_eq!(self.curve(), [90, 120, 160, 200, 255]);
        h
    }
}

fn store(cfg: &HwdConfig) -> Store {
    Store::open(&cfg.state_dir).unwrap()
}

fn lkg(h: &Hwd, knob: &str) -> i32 {
    h.knobs()
        .into_iter()
        .find(|k| k.spec.id == id(knob))
        .expect("knob")
        .lkg
}

#[test]
fn fan_point_below_floor_is_rejected() {
    let board = Board::new();
    let mut h = board.start();
    h.set_goal(Goal::CoolPerformance).unwrap();
    h.apply_candidate(&change(POINT, 90), Instant::now())
        .unwrap();
    assert!(matches!(
        h.apply_candidate(&change(POINT, 76), Instant::now()),
        Err(ApiError::KnobRejected {
            rejection: Rejection::OutOfSafeRange { .. },
            ..
        })
    ));
    assert_eq!(board.curve(), [90, 90, 160, 200, 255]);
}

#[test]
fn fan_sensor_overheat_without_cpu_module_restores_curve() {
    let board = Board::new();
    let mut h = board.slowed();
    let seq = h.status().last_event_seq;
    board.write("temp1_input", "98000");
    h.tick(Instant::now() + Duration::from_secs(1));
    assert_eq!(board.curve(), [90, 150, 160, 200, 255]);
    assert_eq!(lkg(&h, POINT), 150);
    let new: Vec<EventKind> = h.events_since(seq).into_iter().map(|e| e.kind).collect();
    assert!(
        matches!(
            &new[..],
            [
                EventKind::ThermalTrip { value_c, limit_c, .. },
                EventKind::CoolingRestored {
                    knobs,
                    emergency: CoolingEmergency::Overheat,
                    without_consent: false,
                },
            ] if *value_c == 98.0 && *limit_c == 97.0 && knobs == &[id(POINT)]
        ),
        "{new:?}"
    );
}

/// An hwd restarted on a slowed curve after its consent went away.
fn restarted_without_consent(board: &Board) -> Hwd {
    board.slowed().shutdown();
    fs::remove_file(store(&board.config()).path(store::CONSENT)).unwrap();
    board.start()
}

#[test]
fn measured_overheat_without_consent_restores_the_factory_curve() {
    let board = Board::new();
    let mut h = restarted_without_consent(&board);
    let seq = h.status().last_event_seq;
    board.write("temp1_input", "98000");
    h.tick(Instant::now() + Duration::from_secs(1));
    assert_eq!(board.curve(), [90, 150, 160, 200, 255]);
    assert_eq!(lkg(&h, POINT), 150);
    let new: Vec<EventKind> = h.events_since(seq).into_iter().map(|e| e.kind).collect();
    assert!(
        new.contains(&EventKind::CoolingRestored {
            knobs: vec![id(POINT)],
            emergency: CoolingEmergency::Overheat,
            without_consent: true,
        }),
        "{new:?}"
    );
}

#[test]
fn measured_overheat_restores_a_curve_left_by_a_crash_without_consent() {
    let board = Board::new();
    let mut h = board.start();
    h.set_goal(Goal::CoolPerformance).unwrap();
    h.apply_candidate(&change(POINT, 100), Instant::now())
        .unwrap();
    // No shutdown: the candidate stays on the hardware, LKG is factory.
    drop(h);
    fs::remove_file(store(&board.config()).path(store::CONSENT)).unwrap();
    let mut h = board.start();
    assert_eq!(board.curve(), [90, 100, 160, 200, 255]);
    board.write("temp1_input", "98000");
    h.tick(Instant::now() + Duration::from_secs(1));
    assert_eq!(board.curve(), [90, 150, 160, 200, 255]);
}

#[test]
fn unreadable_temperature_without_consent_writes_nothing() {
    let board = Board::new();
    let mut h = restarted_without_consent(&board);
    fs::remove_file(board.chip().join("temp1_input")).unwrap();
    let now = Instant::now();
    for n in 1..=5 {
        h.tick(now + Duration::from_secs(n));
    }
    assert_eq!(board.curve(), [90, 120, 160, 200, 255]);
    assert_eq!(lkg(&h, POINT), 120);
}

#[test]
fn a_start_never_puts_an_overheated_value_back() {
    let board = Board::new();
    let mut h = board.slowed();
    let hardware_id = h.status().hardware_id;
    h.shutdown();
    drop(h);
    // What an overheat leaves when its restore never reached `lkg.json`.
    store(&board.config())
        .write_json(
            store::FAILURES,
            &FailuresFile {
                hardware_id,
                values: [(id(POINT), vec![120])].into(),
            },
        )
        .unwrap();

    let h = board.start();
    assert_eq!(board.curve(), [90, 150, 160, 200, 255]);
    assert_eq!(lkg(&h, POINT), 150);
    assert!(h.events_since(0).iter().any(|e| matches!(
        &e.kind,
        EventKind::LkgOutOfRange { knob, lkg: 120 } if *knob == id(POINT)
    )));
}

#[test]
fn overheated_curve_leaves_factory_usable_after_a_restart() {
    let board = Board::new();
    let mut h = board.slowed();
    board.write("temp1_input", "98000");
    h.tick(Instant::now() + Duration::from_secs(1));
    board.write("temp1_input", "42000");
    h.shutdown();
    drop(h);

    let mut h = board.start();
    assert_eq!(board.curve(), [90, 150, 160, 200, 255]);
    let state = h
        .knobs()
        .into_iter()
        .find(|k| k.spec.id == id(POINT))
        .expect("knob");
    assert_eq!((state.factory, state.lkg), (150, 150));
    assert!(!h.events_since(0).iter().any(|e| matches!(
        e.kind,
        EventKind::FactoryOutOfRange { .. } | EventKind::LkgOutOfRange { .. }
    )));
    h.set_goal(Goal::CoolPerformance).unwrap();
    assert!(matches!(
        h.apply_candidate(&change(POINT, 120), Instant::now()),
        Err(ApiError::KnobRejected {
            rejection: Rejection::MarginTooSmall { failed_at: 120, .. },
            ..
        })
    ));
    h.apply_candidate(&change(POINT, 150), Instant::now())
        .unwrap();
    h.factory_reset().unwrap();
    assert_eq!(board.curve(), [90, 150, 160, 200, 255]);
}

#[test]
fn restore_is_accepted_when_the_next_point_became_hotter_meanwhile() {
    let board = Board::new();
    let mut h = board.slowed();
    // Another program moves the later points up: the floor of the point
    // that was slowed is now far above its factory value.
    board.write("pwm2_auto_point5_temp", "85000");
    board.write("pwm2_auto_point4_temp", "80000");
    board.write("pwm2_auto_point3_temp", "78000");
    let seq = h.status().last_event_seq;
    board.write("temp1_input", "98000");
    for n in 1..4 {
        h.tick(Instant::now() + Duration::from_secs(n));
    }
    assert_eq!(board.curve(), [90, 150, 160, 200, 255]);
    assert!(!h.status().monitor_only);
    let kinds: Vec<EventKind> = h.events_since(seq).into_iter().map(|e| e.kind).collect();
    assert!(
        !kinds
            .iter()
            .any(|k| matches!(k, EventKind::RevertFailed { .. })),
        "{kinds:?}"
    );
    assert!(kinds.iter().any(|k| matches!(
        k,
        EventKind::CoolingRestored {
            emergency: CoolingEmergency::Overheat,
            ..
        }
    )));
}

fn offered(h: &Hwd) -> Vec<String> {
    h.knobs().iter().map(|k| k.spec.id.to_string()).collect()
}

const ALL_POINTS: [&str; 4] = [
    "fan.nct6799.pwm2_point1",
    "fan.nct6799.pwm2_point2",
    "fan.nct6799.pwm2_point3",
    "fan.nct6799.pwm2_point4",
];

/// Moves [`POINT`] to `values` one after the other and keeps the last one.
fn keep_in_steps(h: &mut Hwd, values: &[i32]) {
    h.set_goal(Goal::CoolPerformance).unwrap();
    for &value in values {
        h.apply_candidate(&change(POINT, value), Instant::now())
            .unwrap();
        h.promote_candidate(Instant::now()).unwrap();
    }
}

#[test]
fn a_curve_hwd_slowed_below_the_point_before_it_stays_watched_after_a_restart() {
    let board = Board::new();
    let mut h = board.start();
    // 80 is under the 90 of the point before it: the column now falls.
    keep_in_steps(&mut h, &[100, 80]);
    assert_eq!(board.curve(), [90, 80, 160, 200, 255]);
    h.shutdown();
    drop(h);

    // The same boot: the daemon restarts on the curve it left.
    let mut h = board.start();
    assert_eq!(offered(&h), ALL_POINTS);
    assert!(!h.status().monitor_only);
    let seq = h.status().last_event_seq;
    board.write("temp1_input", "98000");
    h.tick(Instant::now() + Duration::from_secs(1));
    assert_eq!(board.curve(), [90, 150, 160, 200, 255]);
    let new: Vec<EventKind> = h.events_since(seq).into_iter().map(|e| e.kind).collect();
    assert!(
        new.iter()
            .any(|k| matches!(k, EventKind::ThermalTrip { value_c, .. } if *value_c == 98.0)),
        "{new:?}"
    );
    assert!(new.iter().any(|k| matches!(
        k,
        EventKind::CoolingRestored {
            emergency: CoolingEmergency::Overheat,
            ..
        }
    )));
    board.write("temp1_input", "42000");
    h.factory_reset().unwrap();
    assert_eq!(board.curve(), [90, 150, 160, 200, 255]);
}

#[test]
fn a_curve_hwd_raised_above_the_next_point_stays_watched_after_a_restart() {
    let board = Board::new();
    let mut h = board.start();
    // 250 is above the 160 of the point after it: the column now falls.
    keep_in_steps(&mut h, &[210, 250]);
    assert_eq!(board.curve(), [90, 250, 160, 200, 255]);
    h.shutdown();
    drop(h);

    let mut h = board.start();
    assert_eq!(offered(&h), ALL_POINTS);
    let seq = h.status().last_event_seq;
    board.write("temp1_input", "98000");
    h.tick(Instant::now() + Duration::from_secs(1));
    let new: Vec<EventKind> = h.events_since(seq).into_iter().map(|e| e.kind).collect();
    assert!(
        new.iter()
            .any(|k| matches!(k, EventKind::ThermalTrip { value_c, .. } if *value_c == 98.0)),
        "{new:?}"
    );
    board.write("temp1_input", "42000");
    h.factory_reset().unwrap();
    assert_eq!(board.curve(), [90, 150, 160, 200, 255]);
}

#[test]
fn a_kept_point_hidden_as_out_of_range_is_named_by_the_factory_reset() {
    let board = Board::new();
    let mut h = board.slowed();
    h.shutdown();
    drop(h);
    // Another program moves the later points up and makes them faster: the
    // floor of the slowed point is now above its factory value of 150, while
    // the point after it still holds that floor.
    board.write("pwm2_auto_point5_temp", "85000");
    board.write("pwm2_auto_point4_temp", "80000");
    board.write("pwm2_auto_point3_temp", "78000");
    board.write("pwm2_auto_point3_pwm", "200");

    let mut h = board.start();
    let kinds: Vec<EventKind> = h.events_since(0).into_iter().map(|e| e.kind).collect();
    assert!(
        kinds.iter().any(|k| matches!(
            k,
            EventKind::FactoryOutOfRange { knob, factory: 150, .. } if *knob == id(POINT)
        )),
        "{kinds:?}"
    );
    assert!(
        kinds.contains(&EventKind::SavedValuesNotOffered {
            knobs: vec![id(POINT)]
        }),
        "{kinds:?}"
    );
    let first = h.factory_reset();
    let Err(ApiError::Hardware { message, .. }) = first else {
        panic!("expected an error naming the point: {first:?}");
    };
    assert!(message.contains(POINT), "{message}");
    assert!(message.contains("restart"), "{message}");
    // The point was not touched, and the next reset is clean.
    assert_eq!(board.curve(), [90, 120, 200, 200, 255]);
    assert_eq!(h.factory_reset(), Ok(()));
}

/// CPU identity lines of a computer that is on the list.
const LISTED_CPU: &str = "cpu family : 26\nmodel : 68\nstepping : 0\nmodel name : AMD Ryzen Test 8-Core Processor\ncpu cores : 8\n";
/// One that is not (an earlier generation).
const UNLISTED_CPU: &str = "cpu family : 25\nmodel : 33\nstepping : 0\nmodel name : AMD Ryzen Test 8-Core Processor\ncpu cores : 8\n";

impl Board {
    fn set_cpuinfo(&self, text: Option<&str>) {
        let proc_dir = self.0.path().join("hardware/proc");
        let _ = fs::remove_dir_all(&proc_dir);
        if let Some(text) = text {
            fs::create_dir_all(&proc_dir).unwrap();
            fs::write(proc_dir.join("cpuinfo"), text).unwrap();
        }
    }

    /// A `k10temp` chip whose Tctl reads `milli_c`.
    fn set_tctl(&self, milli_c: i32) {
        let dir = self.0.path().join("hardware/sys/class/hwmon/hwmon1");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("name"), "k10temp\n").unwrap();
        fs::write(dir.join("temp1_label"), "Tctl\n").unwrap();
        fs::write(dir.join("temp1_input"), format!("{milli_c}\n")).unwrap();
    }

    /// Starts hwd the way the daemon does: the modules come from the
    /// registry for `hardware = "auto"`.
    fn start_auto(&self) -> Hwd {
        let cfg = self.config();
        assert_eq!(cfg.hardware, HardwareSelect::Auto);
        let cores = aituner_hwd::platform_registry::cpu_cores(&cfg.hardware_root);
        let (modules, _) = registry::modules_for(&cfg.hardware, &cfg.hardware_root, cores, None);
        Hwd::start(&cfg, modules, &NoKernelLog, Instant::now()).unwrap()
    }
}

fn fan_metrics(h: &mut Hwd) -> Vec<String> {
    h.telemetry()
        .into_iter()
        .map(|s| s.metric.to_string())
        .filter(|m| m.starts_with("fan."))
        .collect()
}

#[test]
fn an_unlisted_cpu_gets_no_fan_knob_and_nothing_is_written_even_with_consent() {
    for cpu in [Some(UNLISTED_CPU), None, Some("garbage\n")] {
        let board = Board::new();
        board.set_cpuinfo(cpu);
        let mut h = board.start_auto();
        assert!(offered(&h).is_empty(), "{cpu:?}");
        assert!(h.status().monitor_only, "{cpu:?}");
        let metrics = fan_metrics(&mut h);
        assert!(
            metrics.contains(&"fan.nct6799.pwm2_temp_c".to_string()),
            "{metrics:?}"
        );
        h.set_goal(Goal::CoolPerformance).unwrap();
        let result = h.apply_candidate(&change(POINT, 120), Instant::now());
        assert!(
            matches!(result, Err(ApiError::MonitorOnly)),
            "{cpu:?}: {result:?}"
        );
        assert_eq!(board.curve(), [90, 150, 160, 200, 255], "{cpu:?}");
    }
}

#[test]
fn a_listed_cpu_keeps_the_fan_points_offered() {
    // Granite Ridge, the same with X3D in its model name, and Raphael: all
    // are on the list, also where their own tuning is closed.
    for cpuinfo in [
        LISTED_CPU.to_string(),
        LISTED_CPU.replace("8-Core Processor", "8-Core Processor X3D"),
        LISTED_CPU
            .replace("family : 26", "family : 25")
            .replace("model : 68", "model : 97"),
    ] {
        let board = Board::new();
        board.set_cpuinfo(Some(&cpuinfo));
        let mut h = board.start_auto();
        assert_eq!(offered(&h), ALL_POINTS, "{cpuinfo}");
        h.set_goal(Goal::CoolPerformance).unwrap();
        h.apply_candidate(&change(POINT, 120), Instant::now())
            .unwrap();
        assert_eq!(board.curve(), [90, 120, 160, 200, 255], "{cpuinfo}");
    }
}

#[test]
fn a_listed_cpu_without_the_smu_driver_still_has_its_temperature_watched() {
    let board = Board::new();
    board.set_cpuinfo(Some(LISTED_CPU));
    board.set_tctl(50_000);
    let mut h = board.start_auto();
    h.set_goal(Goal::CoolPerformance).unwrap();
    h.apply_candidate(&change(POINT, 120), Instant::now())
        .unwrap();
    h.promote_candidate(Instant::now()).unwrap();
    assert_eq!(board.curve(), [90, 120, 160, 200, 255]);
    // Only the CPU is hot: the fan sensor stays at 42 degrees.
    board.set_tctl(99_000);
    h.tick(Instant::now() + Duration::from_secs(1));
    assert_eq!(board.curve(), [90, 150, 160, 200, 255]);
    assert!(h.events_since(0).iter().any(|e| matches!(
        &e.kind,
        EventKind::ThermalTrip { metric, value_c, .. }
            if metric.as_str() == "cpu.temp_c" && *value_c == 99.0
    )));
}

#[test]
fn fan_values_saved_before_the_cpu_was_unlisted_are_kept_and_reported() {
    let board = Board::new();
    board.set_cpuinfo(Some(LISTED_CPU));
    let mut h = board.start_auto();
    keep_in_steps(&mut h, &[120]);
    h.shutdown();
    drop(h);
    assert_eq!(board.curve(), [90, 120, 160, 200, 255]);

    board.set_cpuinfo(Some(UNLISTED_CPU));
    let h = board.start_auto();
    assert!(offered(&h).is_empty());
    assert!(h.events_since(0).iter().any(|e| matches!(
        &e.kind,
        EventKind::SavedValuesNotOffered { knobs } if knobs == &[id(POINT)]
    )));
    // Nothing was applied or taken back.
    assert_eq!(board.curve(), [90, 120, 160, 200, 255]);
}

/// A curve whose second point is far below its floor: a chip that draws a
/// straight line between points dips under the floor next to it.
const DIP_CURVE: [(i32, i32); 5] = [(30, 255), (50, 40), (60, 255), (70, 255), (75, 255)];
const POINT1: &str = "fan.nct6799.pwm2_point1";
const POINT3: &str = "fan.nct6799.pwm2_point3";
const POINT4: &str = "fan.nct6799.pwm2_point4";

fn kinds(h: &Hwd) -> Vec<EventKind> {
    h.events_since(0).into_iter().map(|e| e.kind).collect()
}

fn revert_failed(kinds: &[EventKind]) -> bool {
    kinds
        .iter()
        .any(|k| matches!(k, EventKind::RevertFailed { .. }))
}

fn slows_below_floor<T>(result: &Result<T, ApiError>) -> bool {
    matches!(
        result,
        Err(ApiError::KnobRejected {
            rejection: Rejection::SlowsCurveBelowFloor { .. },
            ..
        })
    )
}

#[test]
fn a_change_that_dips_between_two_points_is_refused_and_nothing_is_written() {
    let board = Board::with_curve(DIP_CURVE);
    let mut h = board.start();
    h.set_goal(Goal::CoolPerformance).unwrap();
    let result = h.apply_candidate(&change(POINT3, 191), Instant::now());
    assert!(slows_below_floor(&result), "{result:?}");
    assert_eq!(board.curve(), [255, 40, 255, 255, 255]);
    assert!(!h.status().candidate_active);
    assert!(!h.status().monitor_only);
    let kinds = kinds(&h);
    assert!(
        matches!(kinds.last(), Some(EventKind::ChangeRejected { .. })),
        "{kinds:?}"
    );
    assert!(!store(&board.config()).path(store::CANDIDATE).exists());
}

#[test]
fn a_second_change_is_judged_on_top_of_the_active_candidate() {
    let board = Board::with_curve(DIP_CURVE);
    let mut h = board.start();
    h.set_goal(Goal::CoolPerformance).unwrap();
    h.apply_candidate(&change(POINT4, 200), Instant::now())
        .unwrap();
    let result = h.apply_candidate(&change(POINT3, 191), Instant::now());
    assert!(slows_below_floor(&result), "{result:?}");
    assert!(h.status().candidate_active);
    assert_eq!(board.curve(), [255, 40, 255, 200, 255]);
}

impl Board {
    /// What a firmware update can leave behind: point 2 back at its factory
    /// speed and hotter point temperatures.
    fn heat_up_the_points(&self) {
        for (point, temp_c) in [64, 68, 68, 70, 75].into_iter().enumerate() {
            let file = format!("pwm2_auto_point{}_temp", point + 1);
            self.write(&file, &(temp_c * 1000).to_string());
        }
    }
}

#[test]
fn a_saved_curve_that_no_longer_holds_the_floor_goes_back_to_factory_at_boot() {
    let board = Board::new();
    let mut h = board.slowed();
    h.shutdown();
    drop(h);
    board.write("pwm2_auto_point2_pwm", "150");
    board.heat_up_the_points();
    // The point alone would still take the saved value.
    FanModule::detect(&board.config().hardware_root)
        .expect("fan module")
        .write_knob(&id(POINT), 120)
        .unwrap();
    board.write("pwm2_auto_point2_pwm", "150");

    let h = board.start();
    assert_eq!(board.curve()[1], 150);
    assert_eq!(lkg(&h, POINT), 150);
    assert!(!h.status().monitor_only);
    let kinds = kinds(&h);
    assert!(
        kinds.iter().any(|k| matches!(
            k,
            EventKind::LkgOutOfRange { knob, lkg: 120 } if *knob == id(POINT)
        )),
        "{kinds:?}"
    );
    assert!(!revert_failed(&kinds), "{kinds:?}");
}

const CPU_KNOB: &str = "cpu.co.core0";

/// What the fake CPU holds, across restarts of the daemon.
#[derive(Clone, Default)]
struct CpuState {
    value: Arc<AtomicI32>,
    busy: Arc<AtomicBool>,
    busy_once: Arc<AtomicBool>,
}

struct Cpu(CpuState);

impl HwModule for Cpu {
    fn name(&self) -> &str {
        "fake-cpu"
    }

    fn hardware_id(&self) -> String {
        "fake-cpu".into()
    }

    fn real_hardware(&self) -> bool {
        false
    }

    fn writable(&self) -> bool {
        true
    }

    fn knobs(&self) -> Vec<KnobSpec> {
        vec![KnobSpec {
            id: id(CPU_KNOB),
            unit: Unit::Step,
            step: 1,
            hw_min: -50,
            hw_max: 30,
            safe_min: -30,
            safe_max: 10,
            max_delta_per_change: 10,
            stable_direction: Direction::Increase,
            min_margin_steps: 2,
            above_factory_requires_highest_performance: false,
            never_above_factory: false,
            factory_on_overheat: false,
            label: None,
            readback: true,
        }]
    }

    fn read_knob(&mut self, _id: &KnobId) -> Result<i32, HwError> {
        Ok(self.0.value.load(Ordering::SeqCst))
    }

    fn write_knob(&mut self, _id: &KnobId, value: i32) -> Result<(), HwError> {
        if self.0.busy.load(Ordering::SeqCst) || self.0.busy_once.swap(false, Ordering::SeqCst) {
            return Err(HwError::NotReady("busy".into()));
        }
        self.0.value.store(value, Ordering::SeqCst);
        Ok(())
    }

    fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
        Ok(Vec::new())
    }

    fn thermal_limits(&self) -> Vec<ThermalLimit> {
        Vec::new()
    }
}

impl Board {
    /// Starts hwd with a CPU module beside the fan module.
    fn start_with_cpu(&self, cpu: &CpuState) -> Hwd {
        let cfg = self.config();
        let fan = FanModule::detect(&cfg.hardware_root).expect("fan module");
        let modules: Vec<Box<dyn HwModule>> = vec![Box::new(Cpu(cpu.clone())), Box::new(fan)];
        Hwd::start(&cfg, modules, &NoKernelLog, Instant::now()).unwrap()
    }

    /// An hwd that keeps the CPU at -5 and [`POINT`] at 120.
    fn kept_cpu_and_fan(&self, cpu: &CpuState) -> Hwd {
        let mut h = self.start_with_cpu(cpu);
        h.set_goal(Goal::CoolPerformance).unwrap();
        for (knob, value) in [(CPU_KNOB, -5), (POINT, 120)] {
            h.apply_candidate(&change(knob, value), Instant::now())
                .unwrap();
            h.promote_candidate(Instant::now()).unwrap();
        }
        h
    }
}

#[test]
fn a_refused_fan_curve_leaves_the_saved_cpu_value_alone() {
    // At boot, while the CPU is not ready to be written.
    let board = Board::new();
    let cpu = CpuState::default();
    let mut h = board.kept_cpu_and_fan(&cpu);
    h.shutdown();
    drop(h);
    board.write("pwm2_auto_point2_pwm", "150");
    board.heat_up_the_points();
    cpu.busy.store(true, Ordering::SeqCst);

    let mut h = board.start_with_cpu(&cpu);
    assert_eq!(h.reapply(Instant::now(), false), ReapplyOutcome::RetryLater);
    assert!(!h.status().monitor_only);
    assert_eq!(lkg(&h, POINT), 150);
    assert_eq!(lkg(&h, CPU_KNOB), -5);
    assert_eq!(board.curve()[1], 150);
    let saved: BTreeMap<KnobId, i32> = match store(&board.config()).read_json(store::LKG) {
        ReadOutcome::Ok(values) => values,
        _ => panic!("no saved values"),
    };
    assert_eq!((saved[&id(CPU_KNOB)], saved[&id(POINT)]), (-5, 150));

    // While running, taking back a change of the CPU alone.
    let board = Board::new();
    let cpu = CpuState::default();
    let mut h = board.kept_cpu_and_fan(&cpu);
    board.heat_up_the_points();
    h.apply_candidate(&change(CPU_KNOB, -10), Instant::now())
        .unwrap();
    assert_eq!(h.revert_to_lkg(RevertReason::Requested), Ok(()));
    assert_eq!(cpu.value.load(Ordering::SeqCst), -5);
    assert_eq!(board.curve()[1], 150);
}

#[test]
fn a_raised_factory_stop_keeps_the_saved_curve_after_a_daemon_restart() {
    let board = Board::with_curve([(30, 0), (45, 100), (60, 150), (70, 200), (85, 255)]);
    let mut h = board.start();
    h.set_goal(Goal::CoolPerformance).unwrap();
    for (knob, value) in [(POINT1, 20), (POINT, 77)] {
        h.apply_candidate(&change(knob, value), Instant::now())
            .unwrap();
        h.promote_candidate(Instant::now()).unwrap();
    }
    h.shutdown();
    drop(h);

    let h = board.start();
    assert_eq!(board.curve()[..2], [20, 77]);
    let kinds = kinds(&h);
    assert!(!revert_failed(&kinds), "{kinds:?}");
    assert!(
        !kinds
            .iter()
            .any(|k| matches!(k, EventKind::LkgOutOfRange { .. })),
        "{kinds:?}"
    );
}

#[test]
fn an_unreadable_fan_curve_does_not_stop_a_change_elsewhere() {
    let board = Board::new();
    let other = board.0.path().join("hardware/sys/class/hwmon/hwmon2");
    fs::create_dir_all(&other).unwrap();
    for entry in fs::read_dir(board.chip()).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), other.join(entry.file_name())).unwrap();
    }
    fs::write(other.join("name"), "nct6798\n").unwrap();

    let mut h = board.start();
    keep_in_steps(&mut h, &[120]);
    fs::remove_file(board.chip().join("pwm2_auto_point3_pwm")).unwrap();
    h.apply_candidate(&change("fan.nct6798.pwm2_point2", 120), Instant::now())
        .unwrap();
    assert_eq!(
        fs::read_to_string(other.join("pwm2_auto_point2_pwm")).unwrap(),
        "120\n"
    );
}

#[test]
fn kept_values_come_back_after_a_restart_with_the_rule_in_force() {
    let board = Board::new();
    let mut h = board.start();
    keep_in_steps(&mut h, &[90, 77]);
    h.shutdown();
    drop(h);

    let h = board.start();
    assert_eq!(board.curve()[1], 77);
    assert_eq!(lkg(&h, POINT), 77);
}

/// An hwd that keeps the CPU and the fan, with a change of the CPU alone on
/// trial.
fn trying_the_cpu(board: &Board, cpu: &CpuState) -> Hwd {
    let mut h = board.kept_cpu_and_fan(cpu);
    h.apply_candidate(&change(CPU_KNOB, -10), Instant::now())
        .unwrap();
    assert_eq!(cpu.value.load(Ordering::SeqCst), -10);
    h
}

impl Board {
    fn break_the_curve(&self) {
        fs::remove_file(self.chip().join("pwm2_auto_point3_pwm")).unwrap();
    }
}

fn saved_lkg(board: &Board) -> BTreeMap<KnobId, i32> {
    match store(&board.config()).read_json(store::LKG) {
        ReadOutcome::Ok(values) => values,
        _ => panic!("no saved values"),
    }
}

#[test]
fn an_unreadable_fan_curve_still_takes_the_candidate_off_the_cpu() {
    let board = Board::new();
    let cpu = CpuState::default();
    let mut h = trying_the_cpu(&board, &cpu);
    board.break_the_curve();
    cpu.busy_once.store(true, Ordering::SeqCst);
    let result = h.revert_to_lkg(RevertReason::Requested);
    assert!(result.is_err(), "{result:?}");
    assert_ne!(cpu.value.load(Ordering::SeqCst), -10);
}

#[test]
fn a_change_after_a_raised_factory_stop_is_judged_against_the_true_factory_curve() {
    let board = Board::with_curve([(30, 0), (45, 100), (60, 150), (70, 200), (85, 255)]);
    let mut h = board.start();
    h.set_goal(Goal::CoolPerformance).unwrap();
    h.apply_candidate(&change(POINT1, 20), Instant::now())
        .unwrap();
    h.promote_candidate(Instant::now()).unwrap();
    h.shutdown();
    drop(h);

    let mut h = board.start();
    h.set_goal(Goal::CoolPerformance).unwrap();
    let result = h.apply_candidate(&change(POINT, 77), Instant::now());
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(board.curve()[..2], [20, 77]);
}

const OTHER_KNOB: &str = "gpu.core.offset";

/// What the second fake device holds and how often it was written.
#[derive(Clone, Default)]
struct OtherState {
    device: CpuState,
    writes: Arc<AtomicI32>,
    cannot_judge_once: Arc<AtomicBool>,
}

/// A device that cannot always judge its values.
struct Other {
    inner: Cpu,
    state: OtherState,
}

impl HwModule for Other {
    fn name(&self) -> &str {
        "fake-other"
    }

    fn hardware_id(&self) -> String {
        "fake-other".into()
    }

    fn real_hardware(&self) -> bool {
        false
    }

    fn writable(&self) -> bool {
        true
    }

    fn knobs(&self) -> Vec<KnobSpec> {
        let mut knobs = self.inner.knobs();
        knobs[0].id = id(OTHER_KNOB);
        knobs
    }

    fn read_knob(&mut self, id: &KnobId) -> Result<i32, HwError> {
        self.inner.read_knob(id)
    }

    fn write_knob(&mut self, id: &KnobId, value: i32) -> Result<(), HwError> {
        self.state.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.write_knob(id, value)
    }

    fn check_values(
        &self,
        _factory: &BTreeMap<KnobId, i32>,
        _base: &BTreeMap<KnobId, i32>,
        _next: &BTreeMap<KnobId, i32>,
    ) -> Result<(), CheckError> {
        if self.state.cannot_judge_once.swap(false, Ordering::SeqCst) {
            return Err(HwError::NotReady("busy".into()).into());
        }
        Ok(())
    }

    fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
        self.inner.telemetry()
    }

    fn thermal_limits(&self) -> Vec<ThermalLimit> {
        Vec::new()
    }
}

#[test]
fn saved_values_a_module_cannot_judge_yet_are_retried() {
    let board = Board::new();
    let cpu = CpuState::default();
    let other = OtherState::default();
    let cfg = board.config();
    let modules: Vec<Box<dyn HwModule>> = vec![
        Box::new(Cpu(cpu.clone())),
        Box::new(Other {
            inner: Cpu(other.device.clone()),
            state: other.clone(),
        }),
    ];
    let mut h = Hwd::start(&cfg, modules, &NoKernelLog, Instant::now()).unwrap();
    h.set_goal(Goal::CoolPerformance).unwrap();
    for (knob, value) in [(CPU_KNOB, -5), (OTHER_KNOB, -3)] {
        h.apply_candidate(&change(knob, value), Instant::now())
            .unwrap();
        h.promote_candidate(Instant::now()).unwrap();
    }
    // The devices lost their settings, as after sleep.
    cpu.value.store(0, Ordering::SeqCst);
    other.device.value.store(0, Ordering::SeqCst);
    other.cannot_judge_once.store(true, Ordering::SeqCst);
    let writes = other.writes.load(Ordering::SeqCst);
    let saved = saved_lkg(&board);

    assert_eq!(h.reapply(Instant::now(), false), ReapplyOutcome::RetryLater);
    assert_eq!(other.writes.load(Ordering::SeqCst), writes);
    // The other hardware does not wait for it.
    assert_eq!(cpu.value.load(Ordering::SeqCst), -5);
    assert_eq!((lkg(&h, CPU_KNOB), lkg(&h, OTHER_KNOB)), (-5, -3));
    assert_eq!(saved_lkg(&board), saved);
    let kinds = kinds(&h);
    assert!(!revert_failed(&kinds), "{kinds:?}");
    assert!(!h.status().monitor_only);

    assert_eq!(h.reapply(Instant::now(), false), ReapplyOutcome::Done);
    assert_eq!(cpu.value.load(Ordering::SeqCst), -5);
    assert_eq!(other.device.value.load(Ordering::SeqCst), -3);
}

#[test]
fn an_unreadable_fan_curve_on_a_revert_is_reported_and_keeps_the_saved_file() {
    let board = Board::new();
    let cpu = CpuState::default();
    let mut h = trying_the_cpu(&board, &cpu);
    board.break_the_curve();
    let result = h.revert_to_lkg(RevertReason::Requested);
    let Err(ApiError::Hardware { message, .. }) = result else {
        panic!("expected a hardware error: {result:?}");
    };
    assert!(message.contains("saved values not written: "), "{message}");
    let failed = kinds(&h)
        .iter()
        .filter(|k| matches!(k, EventKind::RevertFailed { .. }))
        .count();
    assert_eq!(failed, 1);
    assert!(h.status().monitor_only);
    assert_ne!(cpu.value.load(Ordering::SeqCst), -10);
    let saved = saved_lkg(&board);
    assert_eq!((saved[&id(CPU_KNOB)], saved[&id(POINT)]), (-5, 120));
}

#[test]
fn slowing_a_point_of_an_unreadable_curve_touches_nothing() {
    let board = Board::new();
    let cpu = CpuState::default();
    let mut h = board.start_with_cpu(&cpu);
    h.set_goal(Goal::CoolPerformance).unwrap();
    board.break_the_curve();
    let changes = [
        change(CPU_KNOB, -5)[0].clone(),
        change(POINT, 120)[0].clone(),
    ];
    let result = h.apply_candidate(&changes, Instant::now());
    assert!(
        matches!(result, Err(ApiError::Hardware { .. })),
        "{result:?}"
    );
    let kinds = kinds(&h);
    assert!(
        matches!(kinds.last(), Some(EventKind::ChangeRejected { .. })),
        "{kinds:?}"
    );
    assert!(!h.status().candidate_active);
    assert!(!store(&board.config()).path(store::CANDIDATE).exists());
    assert!(!h.status().monitor_only);
    assert_eq!(cpu.value.load(Ordering::SeqCst), 0);
}

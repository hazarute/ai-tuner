//! hwd on the real fan module, over a fake `hwmon` tree in a temporary
//! directory.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use aituner_hw_hwmon_fan::FanModule;
use aituner_hwd::{
    config::{HardwareSelect, HwdConfig},
    core::Hwd,
    registry,
    store::{self, ConsentFile, FailuresFile, Store},
};
use aituner_platform::NoKernelLog;
use aituner_schema::{
    ApiError, CoolingEmergency, EventKind, Goal, KnobChange, KnobId, RISK_TEXT_VERSION, Rejection,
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

fn change(value: i32) -> [KnobChange; 1] {
    [KnobChange {
        knob: id(POINT),
        value,
    }]
}

struct Board(TempDir);

impl Board {
    fn new() -> Board {
        let board = Board(tempfile::tempdir().unwrap());
        fs::create_dir_all(board.chip()).unwrap();
        board.write("name", "nct6799");
        board.write("temp1_input", "42000");
        board.write("pwm2", "100");
        board.write("pwm2_enable", "5");
        board.write("pwm2_temp_sel", "1");
        for (index, (temp_c, pwm)) in CURVE.iter().enumerate() {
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
        h.apply_candidate(&change(120), Instant::now()).unwrap();
        h.promote_candidate(Instant::now()).unwrap();
        assert_eq!(self.curve(), [90, 120, 160, 200, 255]);
        h
    }
}

fn store(cfg: &HwdConfig) -> Store {
    Store::open(&cfg.state_dir).unwrap()
}

fn lkg(h: &Hwd) -> i32 {
    h.knobs()
        .into_iter()
        .find(|k| k.spec.id == id(POINT))
        .expect("knob")
        .lkg
}

#[test]
fn fan_point_below_floor_is_rejected() {
    let board = Board::new();
    let mut h = board.start();
    h.set_goal(Goal::CoolPerformance).unwrap();
    h.apply_candidate(&change(90), Instant::now()).unwrap();
    assert!(matches!(
        h.apply_candidate(&change(76), Instant::now()),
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
    assert_eq!(lkg(&h), 150);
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
    assert_eq!(lkg(&h), 150);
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
    h.apply_candidate(&change(100), Instant::now()).unwrap();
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
    assert_eq!(lkg(&h), 120);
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
    assert_eq!(lkg(&h), 150);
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
        h.apply_candidate(&change(120), Instant::now()),
        Err(ApiError::KnobRejected {
            rejection: Rejection::MarginTooSmall { failed_at: 120, .. },
            ..
        })
    ));
    h.apply_candidate(&change(150), Instant::now()).unwrap();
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
        h.apply_candidate(&change(value), Instant::now()).unwrap();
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
    let Err(ApiError::Hardware { message }) = first else {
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
        let result = h.apply_candidate(&change(120), Instant::now());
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
        h.apply_candidate(&change(120), Instant::now()).unwrap();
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
    h.apply_candidate(&change(120), Instant::now()).unwrap();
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

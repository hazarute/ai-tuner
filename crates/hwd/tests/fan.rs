//! hwd on the real fan module, over a fake `hwmon` tree in a temporary
//! directory.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use aituner_hw_hwmon_fan::FanModule;
use aituner_hwd::{
    config::HwdConfig,
    core::Hwd,
    store::{self, ConsentFile, Store},
};
use aituner_platform::NoKernelLog;
use aituner_schema::{ApiError, EventKind, Goal, KnobChange, KnobId, RISK_TEXT_VERSION, Rejection};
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
                EventKind::CoolingRestored { knobs },
            ] if *value_c == 98.0 && *limit_c == 97.0 && knobs == &[id(POINT)]
        ),
        "{new:?}"
    );
}

#[test]
fn cooling_restore_without_consent_writes_nothing() {
    let board = Board::new();
    board.slowed().shutdown();
    fs::remove_file(store(&board.config()).path(store::CONSENT)).unwrap();
    let mut h = board.start();
    board.write("temp1_input", "98000");
    h.tick(Instant::now() + Duration::from_secs(1));
    assert_eq!(board.curve(), [90, 120, 160, 200, 255]);
    assert_eq!(lkg(&h), 120);
}

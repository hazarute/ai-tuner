//! Read-only report of what the machine offers for fan control.
//!
//! A sensor chip shows up only once its driver is loaded. The report lists
//! the candidate drivers next to the chips and does not guess which of them
//! the board needs.

use std::fs;
use std::path::Path;

#[cfg(feature = "probe")]
use serde::Serialize;

use crate::sysfs::{self, Chip};

/// Kernel drivers that may bring up a motherboard's fan sensors.
const DRIVERS: [&str; 4] = ["nct6775", "it87", "asus_ec_sensors", "asus_wmi_sensors"];

/// What a reader of the report has to know about the fan limits.
const NOTES: [&str; 2] = [
    "A curve that follows a motherboard sensor instead of the processor's may never reach the 97 C limit.",
    "The effect of pwmN_temp_tolerance on a curve has not been verified.",
];

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "probe", derive(Serialize))]
pub struct FanReport {
    pub board_vendor: Option<String>,
    pub board_name: Option<String>,
    pub hardware_id: String,
    pub chips: Vec<ChipReport>,
    pub drivers: Vec<DriverReport>,
    pub notes: Vec<&'static str>,
}

/// One loaded `hwmon` device.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "probe", derive(Serialize))]
pub struct ChipReport {
    pub hwmon: String,
    pub name: String,
    pub fans: Vec<FanReading>,
    pub channels: Vec<ChannelReport>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "probe", derive(Serialize))]
pub struct FanReading {
    pub channel: u32,
    pub rpm: Option<i64>,
}

/// State of one PWM output.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "probe", derive(Serialize))]
pub struct ChannelReport {
    pub channel: u32,
    pub enable: Option<i64>,
    pub temp_sel: Option<i64>,
    pub temp_label: Option<String>,
    pub temp_c: Option<f64>,
    pub points: Vec<PointReport>,
    pub writable: bool,
    pub read_only_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "probe", derive(Serialize))]
pub struct PointReport {
    pub temp_c: f64,
    pub pwm: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "probe", derive(Serialize))]
pub struct DriverReport {
    pub name: String,
    pub loaded: bool,
    /// `None` when the running kernel's module directory cannot be listed.
    pub on_disk: Option<bool>,
}

/// Reads the report from the tree below `root`. Writes nothing.
pub fn fan_report(root: &Path) -> FanReport {
    let dmi = |file: &str| {
        sysfs::read_text(&root.join("sys/class/dmi/id").join(file))
            .ok()
            .filter(|text| !text.is_empty())
    };
    FanReport {
        board_vendor: dmi("board_vendor"),
        board_name: dmi("board_name"),
        hardware_id: crate::board_id(root),
        chips: sysfs::chips(root)
            .unwrap_or_default()
            .iter()
            .map(chip_report)
            .collect(),
        drivers: driver_reports(root),
        notes: NOTES.to_vec(),
    }
}

fn chip_report(chip: &Chip) -> ChipReport {
    let fans = sysfs::numbered(&chip.dir, "fan", "_input")
        .into_iter()
        .map(|channel| FanReading {
            channel,
            rpm: sysfs::read_int(&chip.dir.join(format!("fan{channel}_input"))).ok(),
        })
        .collect();
    let channels = sysfs::numbered(&chip.dir, "pwm", "")
        .into_iter()
        .map(|channel| channel_report(chip, channel))
        .collect();
    ChipReport {
        hwmon: chip.hwmon.clone(),
        name: chip.name.clone(),
        fans,
        channels,
    }
}

fn channel_report(chip: &Chip, channel: u32) -> ChannelReport {
    let read = |file: String| sysfs::read_int(&chip.dir.join(file)).ok();
    let temp_sel = read(format!("pwm{channel}_temp_sel"));
    let temp_label =
        temp_sel.and_then(|sel| sysfs::read_text(&chip.dir.join(format!("temp{sel}_label"))).ok());
    let points = sysfs::curve(&chip.dir, channel)
        .unwrap_or_default()
        .into_iter()
        .map(|point| PointReport {
            temp_c: point.temp_c,
            pwm: point.pwm,
        })
        .collect();
    let read_only_reason = sysfs::writable_curve(chip, channel).err();
    ChannelReport {
        channel,
        enable: read(format!("pwm{channel}_enable")),
        temp_sel,
        temp_label,
        temp_c: sysfs::channel_temp_c(&chip.dir, channel).ok(),
        points,
        writable: read_only_reason.is_none(),
        read_only_reason,
    }
}

fn driver_reports(root: &Path) -> Vec<DriverReport> {
    // `-` and `_` mean the same in a module name.
    let normalized = |name: &str| name.replace('-', "_");
    let modules: Option<Vec<String>> = sysfs::read_text(&root.join("proc/sys/kernel/osrelease"))
        .ok()
        .filter(|release| !release.is_empty())
        .and_then(|release| {
            let dir = root
                .join("lib/modules")
                .join(release)
                .join("kernel/drivers/hwmon");
            fs::read_dir(dir).ok()
        })
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .map(|file| normalized(&file))
                .collect()
        });
    let is_module = |file: &str, name: &str| {
        file.strip_prefix(name)
            .is_some_and(|rest| rest == ".ko" || rest.starts_with(".ko."))
    };
    DRIVERS
        .iter()
        .map(|&name| DriverReport {
            name: name.into(),
            loaded: root.join("sys/module").join(name).is_dir(),
            on_disk: modules
                .as_ref()
                .map(|files| files.iter().any(|file| is_module(file, name))),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sysfs::fake::Tree;

    fn board_tree() -> Tree {
        let tree = Tree::new();
        tree.board("Test Boards Inc.", "TEST-BOARD X1");
        tree.chip("hwmon0", "nct6799");
        tree.channel("hwmon0", 2, &[(30, 90), (60, 150), (85, 255)]);
        tree.write("sys/class/hwmon/hwmon0/fan2_input", "900\n");
        tree.write("sys/class/hwmon/hwmon0/temp1_label", "CPUTIN\n");
        tree.chip("hwmon1", "nvme");
        tree.write("proc/sys/kernel/osrelease", "9.9.9-test\n");
        let drivers = "lib/modules/9.9.9-test/kernel/drivers/hwmon";
        tree.write(&format!("{drivers}/nct6775.ko.zst"), "");
        tree.write(&format!("{drivers}/asus-ec-sensors.ko"), "");
        tree.write(&format!("{drivers}/it87-other.ko"), "");
        tree.write("sys/module/asus_ec_sensors/initstate", "live\n");
        tree
    }

    fn driver(name: &str, loaded: bool, on_disk: Option<bool>) -> DriverReport {
        DriverReport {
            name: name.into(),
            loaded,
            on_disk,
        }
    }

    #[test]
    fn fan_report_lists_board_chips_and_drivers() {
        let tree = board_tree();
        let before = tree.snapshot();
        let report = fan_report(tree.root());
        assert_eq!(tree.snapshot(), before);

        assert_eq!(report.board_vendor.as_deref(), Some("Test Boards Inc."));
        assert_eq!(report.board_name.as_deref(), Some("TEST-BOARD X1"));
        assert_eq!(report.hardware_id, "board:test_boards_inc:test_board_x1");
        assert_eq!(
            report.drivers,
            [
                driver("nct6775", false, Some(true)),
                driver("it87", false, Some(false)),
                driver("asus_ec_sensors", true, Some(true)),
                driver("asus_wmi_sensors", false, Some(false)),
            ]
        );
        let names: Vec<_> = report.chips.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["nct6799", "nvme"]);
        assert_eq!(
            report.chips[0].fans,
            [FanReading {
                channel: 2,
                rpm: Some(900)
            }]
        );
        let channel = &report.chips[0].channels[0];
        assert_eq!(channel.channel, 2);
        assert_eq!(channel.enable, Some(5));
        assert_eq!(channel.temp_sel, Some(1));
        assert_eq!(channel.temp_label.as_deref(), Some("CPUTIN"));
        assert_eq!(channel.temp_c, Some(42.0));
        assert_eq!(channel.points.len(), 3);
        assert!(channel.writable);
        assert_eq!(channel.read_only_reason, None);
        assert!(report.notes.iter().any(|n| n.contains("97")));
        assert!(report.notes.iter().any(|n| n.contains("temp_tolerance")));
    }

    #[test]
    fn report_says_why_a_channel_is_only_read() {
        let tree = board_tree();
        tree.write("sys/class/hwmon/hwmon0/pwm2_enable", "1\n");
        let report = fan_report(tree.root());
        let channel = &report.chips[0].channels[0];
        assert!(!channel.writable);
        assert_eq!(
            channel.read_only_reason.as_deref(),
            Some("pwm2_enable is not 5")
        );
    }

    #[test]
    fn report_does_not_guess_about_an_unknown_kernel() {
        let report = fan_report(Tree::new().root());
        assert!(report.chips.is_empty());
        assert_eq!(report.board_name, None);
        assert_eq!(report.hardware_id, "board:unknown");
        assert!(report.drivers.iter().all(|d| d.on_disk.is_none()));
        assert!(report.drivers.iter().all(|d| !d.loaded));
    }
}

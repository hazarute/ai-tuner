//! Which hardware modules hwd loads for a configured hardware selection.

use aituner_hw_api::HwModule;
use aituner_hw_ryzen_zen45::table::Verified;
#[cfg(feature = "sim")]
pub use aituner_hw_sim::SimHandle;
use aituner_platform::PhysicalCore;
use std::path::Path;

use crate::config::HardwareSelect;

/// Stands in for the simulator handle when the crate is built without the
/// `sim` feature. It has no values, so the handle is then always `None`.
#[cfg(not(feature = "sim"))]
#[derive(Debug, Clone, Copy)]
pub enum SimHandle {}

/// Builds the modules for `sel`, and the simulator handle when `sel` is the
/// simulator.
///
pub fn modules_for(
    sel: &HardwareSelect,
    root: &Path,
    cores: Result<Vec<PhysicalCore>, String>,
    verified: Option<Verified>,
) -> (Vec<Box<dyn HwModule>>, Option<SimHandle>) {
    match sel {
        HardwareSelect::Auto => {
            #[cfg(target_os = "linux")]
            {
                use aituner_hw_hwmon_fan::FanModule;
                use aituner_hw_ryzen_zen45::{RyzenModule, cores::CoreInfo, sysfs::SysfsBackend};
                let cores = cores.map(|cores| {
                    cores
                        .into_iter()
                        .map(|core| CoreInfo {
                            index: core.index,
                            logical_cpus: core.logical_cpus,
                            core_id: core.core_id,
                            l3_id: core.l3_id,
                        })
                        .collect()
                });
                let mut modules: Vec<Box<dyn HwModule>> = Vec::new();
                // The Ryzen module exists exactly for the CPUs on the list.
                let cpu_listed =
                    match RyzenModule::new(Box::new(SysfsBackend::new(root)), cores, verified) {
                        Some(module) => {
                            modules.push(Box::new(module));
                            true
                        }
                        None => false,
                    };
                if let Some(module) = FanModule::detect(root) {
                    // Hardware that is not on the list is monitored only:
                    // without a listed (or readable) CPU no fan point is
                    // offered, so nothing is written to the fans either.
                    let module = if cpu_listed {
                        module
                    } else {
                        eprintln!(
                            "aituner-hwd: the CPU is not on the supported list or cannot be identified; fan curves are monitored only"
                        );
                        module.into_read_only()
                    };
                    modules.push(Box::new(module));
                }
                (modules, None)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (root, cores, verified);
                (Vec::new(), None)
            }
        }
        #[cfg(feature = "sim")]
        HardwareSelect::Sim(cfg) => {
            let (modules, handle) = aituner_hw_sim::build(cfg);
            (modules, Some(handle))
        }
    }
}

#[cfg(feature = "ryzen-unverified")]
pub fn verified_for_family(
    family: aituner_hw_ryzen_zen45::table::Family,
    selected: crate::config::UnverifiedFamily,
) -> Verified {
    use aituner_hw_ryzen_zen45::table::UnverifiedFamily as Family;
    let feature = match selected {
        crate::config::UnverifiedFamily::BoostUp => Family::BoostUp,
        crate::config::UnverifiedFamily::PowerLimits => Family::PowerLimits,
        crate::config::UnverifiedFamily::TempLimit => Family::TempLimit,
    };
    Verified::with_one(family, feature)
}

/// Returns an experimental override only when the rooted CPU can be identified.
pub fn selected_verified(cfg: &crate::config::HwdConfig) -> Option<Verified> {
    #[cfg(all(feature = "ryzen-unverified", target_os = "linux"))]
    {
        use aituner_hw_ryzen_zen45::{access::Backend, sysfs::SysfsBackend, table::family_of};
        let selected = cfg.unverified_family?;
        eprintln!(
            "aituner-hwd: manual testing build, {} write path selected (it opens nothing on a family where that path is already measured); at start every exposed knob is written with the value read from it",
            selected.as_str()
        );
        if !matches!(cfg.hardware, HardwareSelect::Auto) {
            return None;
        }
        let id = SysfsBackend::new(&cfg.hardware_root).identity().ok()?;
        Some(verified_for_family(
            family_of(id.family, id.model)?,
            selected,
        ))
    }
    #[cfg(not(all(feature = "ryzen-unverified", target_os = "linux")))]
    {
        let _ = cfg;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_with_empty_root_loads_no_module() {
        let root = tempfile::tempdir().unwrap();
        let cores = crate::platform_registry::cpu_cores(root.path());
        let (mods, sim) = modules_for(&HardwareSelect::Auto, root.path(), cores, None);
        assert!(mods.is_empty());
        assert!(sim.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn auto_with_rooted_cpu_and_no_driver_is_read_only() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("proc")).unwrap();
        std::fs::write(root.path().join("proc/cpuinfo"),
            "cpu family : 26\nmodel : 68\nstepping : 0\nmodel name : AMD Ryzen Test 8-Core Processor\ncpu cores : 8\n").unwrap();
        let cores = crate::platform_registry::cpu_cores(root.path());
        let (modules, sim) = modules_for(&HardwareSelect::Auto, root.path(), cores, None);
        assert_eq!(modules.len(), 1);
        assert!(!modules[0].writable());
        assert!(sim.is_none());
    }

    /// A fake root with one supported fan chip and nothing else.
    #[cfg(target_os = "linux")]
    fn board_with_fan_chip(root: &Path) {
        let chip = root.join("sys/class/hwmon/hwmon0");
        std::fs::create_dir_all(&chip).unwrap();
        let write = |file: &str, content: &str| std::fs::write(chip.join(file), content).unwrap();
        write("name", "nct6799\n");
        write("temp1_input", "42000\n");
        write("fan1_input", "800\n");
        write("pwm1", "100\n");
        write("pwm1_enable", "5\n");
        write("pwm1_temp_sel", "1\n");
        for (point, temp, pwm) in [(1, 40000, 90), (2, 60000, 150), (3, 85000, 255)] {
            write(&format!("pwm1_auto_point{point}_temp"), &temp.to_string());
            write(&format!("pwm1_auto_point{point}_pwm"), &pwm.to_string());
        }
    }

    #[cfg(target_os = "linux")]
    fn cpuinfo(root: &Path, family: u32, model: u32, name: &str) {
        std::fs::create_dir_all(root.join("proc")).unwrap();
        std::fs::write(
            root.join("proc/cpuinfo"),
            format!(
                "cpu family : {family}\nmodel : {model}\nstepping : 0\nmodel name : {name}\ncpu cores : 8\n"
            ),
        )
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    fn auto_modules(root: &Path) -> Vec<Box<dyn HwModule>> {
        let cores = crate::platform_registry::cpu_cores(root);
        let (modules, sim) = modules_for(&HardwareSelect::Auto, root, cores, None);
        assert!(sim.is_none());
        modules
    }

    #[cfg(target_os = "linux")]
    fn fan_of(modules: &mut [Box<dyn HwModule>]) -> &mut Box<dyn HwModule> {
        modules
            .iter_mut()
            .find(|m| m.name() == "hwmon-fan")
            .expect("fan module")
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn auto_offers_fan_points_on_a_listed_cpu() {
        for (family, model, name) in [
            (26, 68, "AMD Ryzen Test 8-Core Processor"),
            (26, 68, "AMD Ryzen Test 8-Core Processor X3D"),
            (25, 97, "AMD Ryzen Test 8-Core Processor"),
        ] {
            let root = tempfile::tempdir().unwrap();
            board_with_fan_chip(root.path());
            cpuinfo(root.path(), family, model, name);
            let mut modules = auto_modules(root.path());
            assert_eq!(modules.len(), 2, "{name} {family}/{model}");
            let fan = fan_of(&mut modules);
            assert_eq!(fan.hardware_id(), "board:unknown");
            assert!(fan.writable(), "{name} {family}/{model}");
            assert_eq!(fan.knobs().len(), 2);
            assert!(!fan.thermal_limits().is_empty());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn auto_with_an_unlisted_cpu_only_reads_the_fans() {
        let root = tempfile::tempdir().unwrap();
        board_with_fan_chip(root.path());
        cpuinfo(root.path(), 25, 33, "AMD Ryzen Test 8-Core Processor");
        let mut modules = auto_modules(root.path());
        assert_eq!(modules.len(), 1);
        let fan = fan_of(&mut modules);
        assert!(!fan.writable());
        assert!(fan.knobs().is_empty());
        let metrics: Vec<String> = fan
            .telemetry()
            .unwrap()
            .into_iter()
            .map(|s| s.metric.to_string())
            .collect();
        assert!(
            metrics.contains(&"fan.nct6799.fan1_rpm".to_string()),
            "{metrics:?}"
        );
        assert!(
            metrics.contains(&"fan.nct6799.pwm1_temp_c".to_string()),
            "{metrics:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn auto_with_no_cpu_identity_only_reads_the_fans() {
        let root = tempfile::tempdir().unwrap();
        board_with_fan_chip(root.path());
        for broken in [
            None,
            Some("model name : AMD Ryzen Test\n"),
            Some("garbage\n"),
        ] {
            let _ = std::fs::remove_dir_all(root.path().join("proc"));
            if let Some(text) = broken {
                std::fs::create_dir_all(root.path().join("proc")).unwrap();
                std::fs::write(root.path().join("proc/cpuinfo"), text).unwrap();
            }
            let mut modules = auto_modules(root.path());
            assert_eq!(modules.len(), 1, "{broken:?}");
            let fan = fan_of(&mut modules);
            assert!(!fan.writable(), "{broken:?}");
            assert!(fan.knobs().is_empty(), "{broken:?}");
            assert!(!fan.telemetry().unwrap().is_empty());
        }
    }

    #[cfg(all(feature = "ryzen-unverified", target_os = "linux"))]
    #[test]
    fn unverified_build_uses_rooted_cpu_family() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("proc")).unwrap();
        std::fs::write(root.path().join("proc/cpuinfo"),
            "cpu family : 25\nmodel : 97\nstepping : 0\nmodel name : AMD Ryzen Test 8-Core Processor\ncpu cores : 8\n").unwrap();
        let cfg = crate::config::HwdConfig {
            hardware_root: root.path().to_path_buf(),
            unverified_family: Some(crate::config::UnverifiedFamily::TempLimit),
            ..Default::default()
        };
        let v = selected_verified(&cfg).unwrap();
        assert!(v.temp_limit);
        assert!(!v.power_limits);
        assert!(!v.boost_up);
    }

    #[cfg(feature = "sim")]
    #[test]
    fn sim_builds_simulated_modules() {
        use aituner_hw_sim::SimConfig;

        let root = tempfile::tempdir().unwrap();
        let (mods, sim) = modules_for(
            &HardwareSelect::Sim(SimConfig::default()),
            root.path(),
            Err("unused".into()),
            None,
        );
        let ids: Vec<_> = mods.iter().map(|m| m.hardware_id()).collect();
        assert_eq!(ids, ["sim-cpu:8c", "sim-gpu"]);
        assert!(sim.is_some());
    }
}

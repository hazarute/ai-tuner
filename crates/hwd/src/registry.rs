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
                if let Some(module) =
                    RyzenModule::new(Box::new(SysfsBackend::new(root)), cores, verified)
                {
                    modules.push(Box::new(module));
                }
                if let Some(module) = FanModule::detect(root) {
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
            "aituner-hwd: UNVERIFIED {} write path enabled (manual testing build); at start every exposed knob is written with the value read from it",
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

    #[cfg(target_os = "linux")]
    #[test]
    fn auto_loads_fan_module_from_fake_root() {
        let root = tempfile::tempdir().unwrap();
        let chip = root.path().join("sys/class/hwmon/hwmon0");
        std::fs::create_dir_all(&chip).unwrap();
        let write = |file: &str, content: &str| std::fs::write(chip.join(file), content).unwrap();
        write("name", "nct6799\n");
        write("temp1_input", "42000\n");
        write("pwm1", "100\n");
        write("pwm1_enable", "5\n");
        write("pwm1_temp_sel", "1\n");
        for (point, temp, pwm) in [(1, 40000, 90), (2, 60000, 150), (3, 85000, 255)] {
            write(&format!("pwm1_auto_point{point}_temp"), &temp.to_string());
            write(&format!("pwm1_auto_point{point}_pwm"), &pwm.to_string());
        }
        let cores = crate::platform_registry::cpu_cores(root.path());
        let (modules, sim) = modules_for(&HardwareSelect::Auto, root.path(), cores, None);
        assert_eq!(modules.len(), 1);
        assert_eq!(modules[0].hardware_id(), "board:unknown");
        assert!(modules[0].writable());
        assert_eq!(modules[0].knobs().len(), 2);
        assert!(sim.is_none());
    }

    #[cfg(all(feature = "ryzen-unverified", target_os = "linux"))]
    #[test]
    fn unverified_build_uses_rooted_cpu_family() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("proc")).unwrap();
        std::fs::write(root.path().join("proc/cpuinfo"),
            "cpu family : 26\nmodel : 68\nstepping : 0\nmodel name : AMD Ryzen Test 8-Core Processor\ncpu cores : 8\n").unwrap();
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

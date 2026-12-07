//! Which hardware modules hwd loads for a configured hardware selection.

use aituner_hw_api::HwModule;
#[cfg(feature = "sim")]
pub use aituner_hw_sim::SimHandle;

use crate::config::HardwareSelect;

/// Stands in for the simulator handle when the crate is built without the
/// `sim` feature. It has no values, so the handle is then always `None`.
#[cfg(not(feature = "sim"))]
#[derive(Debug, Clone, Copy)]
pub enum SimHandle {}

/// Builds the modules for `sel`, and the simulator handle when `sel` is the
/// simulator.
///
/// `Auto` detects no hardware yet and returns no modules, which makes hwd
/// monitor-only. Real hardware modules are added here as they arrive.
pub fn modules_for(sel: &HardwareSelect) -> (Vec<Box<dyn HwModule>>, Option<SimHandle>) {
    match sel {
        HardwareSelect::Auto => (Vec::new(), None),
        #[cfg(feature = "sim")]
        HardwareSelect::Sim(cfg) => {
            let (modules, handle) = aituner_hw_sim::build(cfg);
            (modules, Some(handle))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_is_monitor_only_in_this_release() {
        let (mods, sim) = modules_for(&HardwareSelect::Auto);
        assert!(mods.is_empty());
        assert!(sim.is_none());
    }

    #[cfg(feature = "sim")]
    #[test]
    fn sim_builds_simulated_modules() {
        use aituner_hw_sim::SimConfig;

        let (mods, sim) = modules_for(&HardwareSelect::Sim(SimConfig::default()));
        let ids: Vec<_> = mods.iter().map(|m| m.hardware_id()).collect();
        assert_eq!(ids, ["sim-cpu:8c", "sim-gpu"]);
        assert!(sim.is_some());
    }
}

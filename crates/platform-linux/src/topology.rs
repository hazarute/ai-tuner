//! CPU layout read from sysfs.

use aituner_platform::{PhysicalCore, PlatformError, Topology};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Reads the physical core layout from `sys/devices/system/cpu` under a root.
pub struct SysfsTopology {
    root: PathBuf,
}

impl SysfsTopology {
    /// `root` is `/` on a real machine; tests point it at a fake tree.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

impl Default for SysfsTopology {
    fn default() -> Self {
        Self::new("/")
    }
}

fn read_number(path: &Path) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// A missing `online` file means the CPU is online; `0` means offline.
fn is_online(cpu_dir: &Path) -> bool {
    match fs::read_to_string(cpu_dir.join("online")) {
        Ok(text) => text.trim() != "0",
        Err(_) => true,
    }
}

/// Returns the CPU number for directory names like `cpu12`.
fn cpu_number(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("cpu")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

impl Topology for SysfsTopology {
    fn physical_cores(&self) -> Result<Vec<PhysicalCore>, PlatformError> {
        let cpu_root = self.root.join("sys/devices/system/cpu");
        let entries = fs::read_dir(&cpu_root)
            .map_err(|e| PlatformError::Unsupported(format!("cpu topology unavailable: {e}")))?;
        let mut cores: BTreeMap<(u32, u32), Vec<u32>> = BTreeMap::new();
        for entry in entries {
            let entry = entry.map_err(|e| PlatformError::Io(e.to_string()))?;
            let Some(cpu) = entry.file_name().to_str().and_then(cpu_number) else {
                continue;
            };
            let dir = entry.path();
            if !is_online(&dir) {
                continue;
            }
            let topology = dir.join("topology");
            let (Some(core_id), Some(package)) = (
                read_number(&topology.join("core_id")),
                read_number(&topology.join("physical_package_id")),
            ) else {
                continue;
            };
            cores.entry((package, core_id)).or_default().push(cpu);
        }
        if cores.is_empty() {
            return Err(PlatformError::Unsupported(
                "no readable cpu topology".to_string(),
            ));
        }
        Ok(cores
            .into_values()
            .enumerate()
            .map(|(index, mut logical_cpus)| {
                logical_cpus.sort_unstable();
                PhysicalCore {
                    index: index as u32,
                    logical_cpus,
                }
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add_cpu(root: &Path, cpu: u32, package: u32, core: u32, online: Option<&str>) {
        let dir = root.join(format!("sys/devices/system/cpu/cpu{cpu}"));
        fs::create_dir_all(dir.join("topology")).unwrap();
        fs::write(dir.join("topology/core_id"), format!("{core}\n")).unwrap();
        fs::write(
            dir.join("topology/physical_package_id"),
            format!("{package}\n"),
        )
        .unwrap();
        if let Some(value) = online {
            fs::write(dir.join("online"), value).unwrap();
        }
    }

    fn core(index: u32, cpus: &[u32]) -> PhysicalCore {
        PhysicalCore {
            index,
            logical_cpus: cpus.to_vec(),
        }
    }

    #[test]
    fn fake_tree_two_cores_with_smt() {
        let tmp = tempfile::tempdir().unwrap();
        add_cpu(tmp.path(), 0, 0, 0, None);
        add_cpu(tmp.path(), 1, 0, 1, None);
        add_cpu(tmp.path(), 2, 0, 0, None);
        add_cpu(tmp.path(), 3, 0, 1, None);
        fs::create_dir_all(tmp.path().join("sys/devices/system/cpu/cpufreq")).unwrap();
        let cores = SysfsTopology::new(tmp.path()).physical_cores().unwrap();
        assert_eq!(cores, vec![core(0, &[0, 2]), core(1, &[1, 3])]);
    }

    #[test]
    fn offline_cpu_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        add_cpu(tmp.path(), 0, 0, 0, None);
        add_cpu(tmp.path(), 1, 0, 0, Some("0\n"));
        add_cpu(tmp.path(), 2, 0, 1, Some("1\n"));
        let cores = SysfsTopology::new(tmp.path()).physical_cores().unwrap();
        assert_eq!(cores, vec![core(0, &[0]), core(1, &[2])]);
    }

    #[test]
    fn missing_topology_is_unsupported() {
        let tmp = tempfile::tempdir().unwrap();
        let result = SysfsTopology::new(tmp.path()).physical_cores();
        assert!(matches!(result, Err(PlatformError::Unsupported(_))));
        fs::create_dir_all(tmp.path().join("sys/devices/system/cpu/cpu0")).unwrap();
        let result = SysfsTopology::new(tmp.path()).physical_cores();
        assert!(matches!(result, Err(PlatformError::Unsupported(_))));
    }

    #[test]
    fn cores_are_ordered_by_package_then_core_id() {
        let tmp = tempfile::tempdir().unwrap();
        add_cpu(tmp.path(), 0, 1, 0, None);
        add_cpu(tmp.path(), 1, 0, 5, None);
        add_cpu(tmp.path(), 10, 0, 2, None);
        let cores = SysfsTopology::new(tmp.path()).physical_cores().unwrap();
        assert_eq!(cores, vec![core(0, &[10]), core(1, &[1]), core(2, &[0])]);
    }

    #[test]
    #[ignore = "reads the real /sys"]
    fn real_machine_has_cores() {
        let cores = SysfsTopology::default().physical_cores().unwrap();
        assert!(!cores.is_empty());
        println!("physical cores: {}", cores.len());
    }
}

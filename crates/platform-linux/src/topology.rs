//! CPU layout read from sysfs.

use aituner_platform::{PhysicalCore, PlatformError, Topology};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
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

fn read_u32(path: &Path) -> Result<u32, PlatformError> {
    let text = fs::read_to_string(path)
        .map_err(|e| PlatformError::Io(format!("{}: {e}", path.display())))?;
    text.trim()
        .parse()
        .map_err(|e| PlatformError::Parse(format!("{}: {e}", path.display())))
}

/// A missing `online` file means the CPU is online; `0` means offline; `1` means online.
fn is_online(cpu_dir: &Path) -> Result<bool, PlatformError> {
    let path = cpu_dir.join("online");
    match fs::read_to_string(&path) {
        Ok(text) => match text.trim() {
            "0" => Ok(false),
            "1" => Ok(true),
            other => Err(PlatformError::Parse(format!(
                "{}: unexpected online value {other:?}",
                path.display()
            ))),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
        Err(e) => Err(PlatformError::Io(format!("{}: {e}", path.display()))),
    }
}

fn read_l3_id(cpu_dir: &Path) -> Result<Option<u32>, PlatformError> {
    let index3 = cpu_dir.join("cache/index3");
    match fs::metadata(&index3) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(PlatformError::Io(format!(
                "{}: not a directory",
                index3.display()
            )));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(PlatformError::Io(format!("{}: {e}", index3.display())));
        }
    }
    let level = read_u32(&index3.join("level"))?;
    if level != 3 {
        return Ok(None);
    }
    Ok(Some(read_u32(&index3.join("id"))?))
}

#[derive(Default)]
struct CoreAccum {
    logical_cpus: Vec<u32>,
    l3_id: Option<u32>,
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
        let entries = match fs::read_dir(&cpu_root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(PlatformError::Unsupported(format!(
                    "cpu topology unavailable: {e}"
                )));
            }
            Err(e) => {
                return Err(PlatformError::Io(format!("{}: {e}", cpu_root.display())));
            }
        };
        let mut cores: BTreeMap<(u32, u32), CoreAccum> = BTreeMap::new();
        for entry in entries {
            let entry =
                entry.map_err(|e| PlatformError::Io(format!("{}: {e}", cpu_root.display())))?;
            let Some(cpu) = entry.file_name().to_str().and_then(cpu_number) else {
                continue;
            };
            let dir = entry.path();
            if !is_online(&dir)? {
                continue;
            }
            let topology = dir.join("topology");
            let core_id = read_u32(&topology.join("core_id"))?;
            let package = read_u32(&topology.join("physical_package_id"))?;
            let l3_id = read_l3_id(&dir)?;
            let accum = cores.entry((package, core_id)).or_default();
            accum.logical_cpus.push(cpu);
            match (accum.l3_id, l3_id) {
                (None, some) => accum.l3_id = some,
                (Some(existing), Some(new)) if existing != new => {
                    return Err(PlatformError::Parse(format!(
                        "cpu{cpu}: conflicting L3 cache id {new} (expected {existing}) for package {package} core {core_id}"
                    )));
                }
                _ => {}
            }
        }
        if cores.is_empty() {
            return Err(PlatformError::Unsupported(
                "no readable cpu topology".to_string(),
            ));
        }
        Ok(cores
            .into_iter()
            .enumerate()
            .map(|(index, ((package, core_id), mut accum))| {
                accum.logical_cpus.sort_unstable();
                PhysicalCore {
                    index: index as u32,
                    logical_cpus: accum.logical_cpus,
                    package,
                    core_id,
                    l3_id: accum.l3_id,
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

    fn add_l3(root: &Path, cpu: u32, level: &str, id: &str) {
        let dir = root.join(format!("sys/devices/system/cpu/cpu{cpu}/cache/index3"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("level"), level).unwrap();
        fs::write(dir.join("id"), id).unwrap();
    }

    fn core(
        index: u32,
        package: u32,
        core_id: u32,
        l3_id: Option<u32>,
        cpus: &[u32],
    ) -> PhysicalCore {
        PhysicalCore {
            index,
            logical_cpus: cpus.to_vec(),
            package,
            core_id,
            l3_id,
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
        assert_eq!(
            cores,
            vec![core(0, 0, 0, None, &[0, 2]), core(1, 0, 1, None, &[1, 3])]
        );
    }

    #[test]
    fn missing_online_file_counts_as_online() {
        let tmp = tempfile::tempdir().unwrap();
        add_cpu(tmp.path(), 0, 0, 0, None);
        let cores = SysfsTopology::new(tmp.path()).physical_cores().unwrap();
        assert_eq!(cores, vec![core(0, 0, 0, None, &[0])]);
    }

    #[test]
    fn offline_cpu_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        add_cpu(tmp.path(), 0, 0, 0, None);
        add_cpu(tmp.path(), 1, 0, 0, Some("0\n"));
        add_cpu(tmp.path(), 2, 0, 1, Some("1\n"));
        let cores = SysfsTopology::new(tmp.path()).physical_cores().unwrap();
        assert_eq!(
            cores,
            vec![core(0, 0, 0, None, &[0]), core(1, 0, 1, None, &[2])]
        );
    }

    #[test]
    fn garbage_online_is_parse_error() {
        let tmp = tempfile::tempdir().unwrap();
        add_cpu(tmp.path(), 0, 0, 0, Some("maybe\n"));
        let result = SysfsTopology::new(tmp.path()).physical_cores();
        assert!(matches!(result, Err(PlatformError::Parse(_))), "{result:?}");
    }

    #[test]
    fn unreadable_core_id_is_io_error() {
        let tmp = tempfile::tempdir().unwrap();
        add_cpu(tmp.path(), 0, 0, 0, None);
        add_cpu(tmp.path(), 1, 0, 1, None);
        fs::remove_file(
            tmp.path()
                .join("sys/devices/system/cpu/cpu1/topology/core_id"),
        )
        .unwrap();
        let result = SysfsTopology::new(tmp.path()).physical_cores();
        assert!(
            matches!(&result, Err(PlatformError::Io(msg)) if msg.contains("cpu1")),
            "{result:?}"
        );
    }

    #[test]
    fn non_numeric_topology_is_parse_error() {
        let tmp = tempfile::tempdir().unwrap();
        add_cpu(tmp.path(), 0, 0, 0, None);
        fs::write(
            tmp.path()
                .join("sys/devices/system/cpu/cpu0/topology/core_id"),
            "abc\n",
        )
        .unwrap();
        let result = SysfsTopology::new(tmp.path()).physical_cores();
        assert!(matches!(result, Err(PlatformError::Parse(_))), "{result:?}");
    }

    #[test]
    fn l3_id_is_read() {
        let tmp = tempfile::tempdir().unwrap();
        add_cpu(tmp.path(), 0, 0, 0, None);
        add_l3(tmp.path(), 0, "3\n", "0\n");
        add_cpu(tmp.path(), 1, 0, 1, None);
        add_l3(tmp.path(), 1, "3\n", "1\n");
        let cores = SysfsTopology::new(tmp.path()).physical_cores().unwrap();
        assert_eq!(
            cores,
            vec![core(0, 0, 0, Some(0), &[0]), core(1, 0, 1, Some(1), &[1]),]
        );
    }

    #[test]
    fn missing_l3_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        add_cpu(tmp.path(), 0, 0, 0, None);
        add_cpu(tmp.path(), 1, 0, 1, None);
        add_l3(tmp.path(), 1, "2\n", "9\n");
        let cores = SysfsTopology::new(tmp.path()).physical_cores().unwrap();
        assert_eq!(
            cores,
            vec![core(0, 0, 0, None, &[0]), core(1, 0, 1, None, &[1])]
        );
    }

    #[test]
    fn unreadable_l3_is_io_error() {
        let tmp = tempfile::tempdir().unwrap();
        add_cpu(tmp.path(), 0, 0, 0, None);
        let dir = tmp.path().join("sys/devices/system/cpu/cpu0/cache/index3");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("level"), "3\n").unwrap();
        let result = SysfsTopology::new(tmp.path()).physical_cores();
        assert!(
            matches!(&result, Err(PlatformError::Io(msg)) if msg.contains("cpu0")),
            "{result:?}"
        );
    }

    #[test]
    fn non_numeric_l3_is_parse_error() {
        let tmp = tempfile::tempdir().unwrap();
        add_cpu(tmp.path(), 0, 0, 0, None);
        add_l3(tmp.path(), 0, "3\n", "bad\n");
        let result = SysfsTopology::new(tmp.path()).physical_cores();
        assert!(matches!(result, Err(PlatformError::Parse(_))), "{result:?}");

        add_l3(tmp.path(), 0, "bad\n", "0\n");
        let result = SysfsTopology::new(tmp.path()).physical_cores();
        assert!(matches!(result, Err(PlatformError::Parse(_))), "{result:?}");
    }

    #[test]
    fn unreadable_online_is_io_error() {
        let tmp = tempfile::tempdir().unwrap();
        add_cpu(tmp.path(), 0, 0, 0, None);
        fs::create_dir_all(tmp.path().join("sys/devices/system/cpu/cpu0/online")).unwrap();
        let result = SysfsTopology::new(tmp.path()).physical_cores();
        assert!(
            matches!(&result, Err(PlatformError::Io(msg)) if msg.contains("online")),
            "{result:?}"
        );
    }

    #[test]
    fn conflicting_smt_l3_is_parse_error() {
        let tmp = tempfile::tempdir().unwrap();
        add_cpu(tmp.path(), 0, 0, 0, None);
        add_l3(tmp.path(), 0, "3\n", "0\n");
        add_cpu(tmp.path(), 1, 0, 0, None);
        add_l3(tmp.path(), 1, "3\n", "1\n");
        let result = SysfsTopology::new(tmp.path()).physical_cores();
        assert!(matches!(result, Err(PlatformError::Parse(_))), "{result:?}");
    }

    #[test]
    fn two_ccd_tree_orders_by_package_and_core_id() {
        let tmp = tempfile::tempdir().unwrap();
        for c in (0..16).rev() {
            let l3 = if c < 8 { "0\n" } else { "1\n" };
            add_cpu(tmp.path(), c, 0, c, None);
            add_l3(tmp.path(), c, "3\n", l3);
            add_cpu(tmp.path(), c + 16, 0, c, None);
            add_l3(tmp.path(), c + 16, "3\n", l3);
        }
        let cores = SysfsTopology::new(tmp.path()).physical_cores().unwrap();
        assert_eq!(cores.len(), 16);
        assert_eq!(cores[0], core(0, 0, 0, Some(0), &[0, 16]));
        assert_eq!(cores[8], core(8, 0, 8, Some(1), &[8, 24]));
    }

    #[test]
    fn missing_topology_is_unsupported() {
        let tmp = tempfile::tempdir().unwrap();
        let result = SysfsTopology::new(tmp.path()).physical_cores();
        assert!(matches!(result, Err(PlatformError::Unsupported(_))));
        fs::create_dir_all(tmp.path().join("sys/devices/system/cpu/cpufreq")).unwrap();
        let result = SysfsTopology::new(tmp.path()).physical_cores();
        assert!(matches!(result, Err(PlatformError::Unsupported(_))));
        fs::create_dir_all(tmp.path().join("sys/devices/system/cpu/cpu0")).unwrap();
        let result = SysfsTopology::new(tmp.path()).physical_cores();
        assert!(matches!(result, Err(PlatformError::Io(_))), "{result:?}");
    }

    #[test]
    fn cores_are_ordered_by_package_then_core_id() {
        let tmp = tempfile::tempdir().unwrap();
        add_cpu(tmp.path(), 0, 1, 0, None);
        add_cpu(tmp.path(), 1, 0, 5, None);
        add_cpu(tmp.path(), 10, 0, 2, None);
        let cores = SysfsTopology::new(tmp.path()).physical_cores().unwrap();
        assert_eq!(
            cores,
            vec![
                core(0, 0, 2, None, &[10]),
                core(1, 0, 5, None, &[1]),
                core(2, 1, 0, None, &[0]),
            ]
        );
    }

    #[test]
    #[ignore = "reads the real /sys"]
    fn real_machine_has_cores() {
        let cores = SysfsTopology::default().physical_cores().unwrap();
        assert!(!cores.is_empty());
        println!("physical cores: {}", cores.len());
    }
}

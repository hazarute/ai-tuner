//! How busy the processors are, read from the kernel's time counters.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use aituner_platform::{CpuUsage, CpuUtilisation, PlatformError};

/// Time counters of one processor: the time it was busy and all its time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Counters {
    busy: u64,
    total: u64,
}

/// Utilisation from `proc/stat` below a root.
pub struct ProcStatUsage {
    root: PathBuf,
    previous: Mutex<Option<BTreeMap<String, Counters>>>,
}

impl ProcStatUsage {
    /// `root` is `/` on a real machine; tests point it at a fake tree.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            previous: Mutex::new(None),
        }
    }
}

impl Default for ProcStatUsage {
    fn default() -> Self {
        Self::new("/")
    }
}

/// The line that holds the counters of the whole computer.
const WHOLE: &str = "cpu";

/// Counters of every `cpu` line of `proc/stat` text, by the name on the line:
/// `cpu` for the whole computer and `cpuN` for each logical CPU.
fn parse(text: &str, path: &std::path::Path) -> Result<BTreeMap<String, Counters>, PlatformError> {
    let mut counters = BTreeMap::new();
    for line in text.lines() {
        let mut words = line.split_whitespace();
        let Some(name) = words.next() else { continue };
        let is_cpu = name
            .strip_prefix(WHOLE)
            .is_some_and(|rest| rest.is_empty() || rest.bytes().all(|byte| byte.is_ascii_digit()));
        if !is_cpu {
            continue;
        }
        // user nice system idle iowait irq softirq steal; the guest columns
        // that follow are inside user and nice already.
        let ticks = words
            .take(8)
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| PlatformError::Parse(format!("{}: {line:?}: {e}", path.display())))?;
        if ticks.len() < 4 {
            return Err(PlatformError::Parse(format!(
                "{}: too few columns in {line:?}",
                path.display()
            )));
        }
        let tick = |n: usize| ticks.get(n).copied().unwrap_or(0);
        // Waiting for the disk and time stolen by a host are not use.
        let busy = tick(0) + tick(1) + tick(2) + tick(5) + tick(6);
        let total = busy + tick(3) + tick(4) + tick(7);
        counters.insert(name.to_owned(), Counters { busy, total });
    }
    if !counters.contains_key(WHOLE) {
        return Err(PlatformError::Parse(format!(
            "{}: no line for the whole computer",
            path.display()
        )));
    }
    Ok(counters)
}

/// The share of `now` since `before` that was busy. `Ok(None)` when no time
/// passed, `Err(())` when the counters went backwards.
fn share(before: Counters, now: Counters) -> Result<Option<f64>, ()> {
    let busy = now.busy.checked_sub(before.busy).ok_or(())?;
    let total = now.total.checked_sub(before.total).ok_or(())?;
    if busy > total {
        return Err(());
    }
    Ok((total > 0).then(|| busy as f64 / total as f64))
}

impl CpuUsage for ProcStatUsage {
    fn since_last_reading(&self) -> Result<Option<CpuUtilisation>, PlatformError> {
        let path = self.root.join("proc/stat");
        let text = std::fs::read_to_string(&path)
            .map_err(|e| PlatformError::Io(format!("{}: {e}", path.display())))?;
        let now = parse(&text, &path)?;
        let mut previous = self.previous.lock().unwrap_or_else(|e| e.into_inner());
        let Some(before) = previous.as_ref() else {
            *previous = Some(now);
            return Ok(None);
        };
        let mut whole = None;
        let mut busiest: Option<f64> = None;
        let mut cpus = BTreeMap::new();
        for (name, counters) in &now {
            // A CPU that was not there before has nothing to compare with.
            let Some(&earlier) = before.get(name) else {
                continue;
            };
            match share(earlier, *counters) {
                Ok(Some(share)) if name == WHOLE => whole = Some(share),
                Ok(Some(share)) => {
                    busiest = Some(busiest.map_or(share, |b| b.max(share)));
                    if let Some(index) = name
                        .strip_prefix(WHOLE)
                        .and_then(|rest| rest.parse::<u32>().ok())
                    {
                        cpus.insert(index, share);
                    }
                }
                Ok(None) => {}
                // The counters started over: begin again from here.
                Err(()) => {
                    *previous = Some(now);
                    return Ok(None);
                }
            }
        }
        // No time passed: what was read is not kept, so that the next
        // reading covers the whole stretch.
        let Some(whole) = whole else {
            return Ok(None);
        };
        *previous = Some(now);
        Ok(Some(CpuUtilisation {
            whole,
            busiest: busiest.unwrap_or(whole),
            cpus,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    /// A `proc/stat` with one line for the whole computer and one per CPU,
    /// each as `(user, idle)` ticks; the other columns are zero.
    fn write_stat(root: &Path, whole: (u64, u64), cpus: &[(u64, u64)]) {
        let dir = root.join("proc");
        fs::create_dir_all(&dir).unwrap();
        let mut text = format!("cpu  {} 0 0 {} 0 0 0 0 0 0\n", whole.0, whole.1);
        for (n, (user, idle)) in cpus.iter().enumerate() {
            text += &format!("cpu{n} {user} 0 0 {idle} 0 0 0 0 0 0\n");
        }
        text += "intr 1 2 3\nctxt 4\nbtime 5\n";
        fs::write(dir.join("stat"), text).unwrap();
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn the_first_reading_has_nothing_to_compare_with() {
        let root = tempfile::tempdir().unwrap();
        write_stat(root.path(), (10, 90), &[(5, 45), (5, 45)]);
        let usage = ProcStatUsage::new(root.path());
        assert_eq!(usage.since_last_reading(), Ok(None));
    }

    #[test]
    fn the_whole_and_the_busiest_cpu_come_from_the_ticks_since_the_last_reading() {
        let root = tempfile::tempdir().unwrap();
        write_stat(root.path(), (0, 0), &[(0, 0), (0, 0)]);
        let usage = ProcStatUsage::new(root.path());
        usage.since_last_reading().unwrap();
        // Over the next 100 ticks of each CPU: one was busy for 90 of them,
        // the other for 10.
        write_stat(root.path(), (100, 100), &[(90, 10), (10, 90)]);
        let seen = usage.since_last_reading().unwrap().unwrap();
        assert!(near(seen.whole, 0.5), "{seen:?}");
        assert!(near(seen.busiest, 0.9), "{seen:?}");
        // The next stretch is compared with the one before, not with boot.
        write_stat(root.path(), (100, 300), &[(90, 110), (10, 190)]);
        let seen = usage.since_last_reading().unwrap().unwrap();
        assert!(near(seen.whole, 0.0), "{seen:?}");
        assert!(near(seen.busiest, 0.0), "{seen:?}");
    }

    #[test]
    fn waiting_for_disk_and_stolen_time_are_not_use() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("proc");
        fs::create_dir_all(&dir).unwrap();
        // user nice system idle iowait irq softirq steal guest guest_nice
        let line = |user, system, idle, iowait, softirq, steal| {
            format!("{user} 0 {system} {idle} {iowait} 0 {softirq} {steal} {user} 0")
        };
        let stat = |a: String| format!("cpu  {a}\ncpu0 {a}\n");
        let usage = ProcStatUsage::new(root.path());
        fs::write(dir.join("stat"), stat(line(0, 0, 0, 0, 0, 0))).unwrap();
        usage.since_last_reading().unwrap();
        // 20 user, 10 system and 10 softirq ticks are use, out of 100; the
        // guest ticks inside the user ticks are not counted twice.
        fs::write(dir.join("stat"), stat(line(20, 10, 30, 20, 10, 10))).unwrap();
        let seen = usage.since_last_reading().unwrap().unwrap();
        assert!(near(seen.whole, 0.4), "{seen:?}");
    }

    #[test]
    fn counters_that_started_over_and_a_stretch_without_time_are_not_a_reading() {
        let root = tempfile::tempdir().unwrap();
        write_stat(root.path(), (100, 100), &[(100, 100)]);
        let usage = ProcStatUsage::new(root.path());
        usage.since_last_reading().unwrap();
        // No tick passed.
        assert_eq!(usage.since_last_reading(), Ok(None));
        // The counters are lower than before: the computer restarted them.
        write_stat(root.path(), (1, 1), &[(1, 1)]);
        assert_eq!(usage.since_last_reading(), Ok(None));
        // And they are compared again from there.
        write_stat(root.path(), (11, 11), &[(11, 11)]);
        let seen = usage.since_last_reading().unwrap().unwrap();
        assert!(near(seen.whole, 0.5), "{seen:?}");
    }

    #[test]
    fn a_cpu_that_went_offline_or_came_online_does_not_spoil_the_reading() {
        let root = tempfile::tempdir().unwrap();
        write_stat(root.path(), (0, 0), &[(0, 0), (0, 0)]);
        let usage = ProcStatUsage::new(root.path());
        usage.since_last_reading().unwrap();
        // The second CPU is gone; only the first is compared.
        write_stat(root.path(), (80, 20), &[(80, 20)]);
        let seen = usage.since_last_reading().unwrap().unwrap();
        assert!(near(seen.whole, 0.8), "{seen:?}");
        assert!(near(seen.busiest, 0.8), "{seen:?}");
        assert!(!seen.cpus.contains_key(&1), "{seen:?}");
        assert!(near(seen.cpus[&0], 0.8), "{seen:?}");
        // It is back: it has nothing to compare with yet, the first has.
        write_stat(root.path(), (180, 120), &[(100, 100), (100, 100)]);
        let seen = usage.since_last_reading().unwrap().unwrap();
        assert!(near(seen.busiest, 0.2), "{seen:?}");
        assert!(!seen.cpus.contains_key(&1), "{seen:?}");
        assert!(near(seen.cpus[&0], 0.2), "{seen:?}");
        // A CPU with zero delta has no share in `cpus`.
        write_stat(root.path(), (230, 170), &[(100, 100), (150, 150)]);
        let seen = usage.since_last_reading().unwrap().unwrap();
        assert!(!seen.cpus.contains_key(&0), "{seen:?}");
        assert!(near(seen.cpus[&1], 0.5), "{seen:?}");
    }

    #[test]
    fn what_cannot_be_read_is_an_error_and_not_an_idle_computer() {
        let root = tempfile::tempdir().unwrap();
        let usage = ProcStatUsage::new(root.path());
        assert!(matches!(
            usage.since_last_reading(),
            Err(PlatformError::Io(_))
        ));
        let dir = root.path().join("proc");
        fs::create_dir_all(&dir).unwrap();
        for text in ["", "intr 1 2 3\n", "cpu  1 2 three 4\n", "cpu0 1 1 1 1\n"] {
            fs::write(dir.join("stat"), text).unwrap();
            assert!(
                matches!(usage.since_last_reading(), Err(PlatformError::Parse(_))),
                "{text:?}"
            );
        }
    }

    #[test]
    fn a_failed_reading_keeps_what_was_compared_before() {
        let root = tempfile::tempdir().unwrap();
        write_stat(root.path(), (0, 0), &[(0, 0)]);
        let usage = ProcStatUsage::new(root.path());
        usage.since_last_reading().unwrap();
        fs::write(root.path().join("proc/stat"), "garbage\n").unwrap();
        assert!(usage.since_last_reading().is_err());
        write_stat(root.path(), (50, 50), &[(50, 50)]);
        let seen = usage.since_last_reading().unwrap().unwrap();
        assert!(near(seen.whole, 0.5), "{seen:?}");
    }

    #[test]
    fn each_logical_cpu_has_its_own_share() {
        let root = tempfile::tempdir().unwrap();
        write_stat(root.path(), (0, 0), &[(0, 0), (0, 0), (0, 0)]);
        let usage = ProcStatUsage::new(root.path());
        usage.since_last_reading().unwrap();
        write_stat(root.path(), (100, 200), &[(90, 10), (10, 90), (0, 100)]);
        let seen = usage.since_last_reading().unwrap().unwrap();
        assert_eq!(seen.cpus.len(), 3, "{seen:?}");
        assert!(near(seen.cpus[&0], 0.9), "{seen:?}");
        assert!(near(seen.cpus[&1], 0.1), "{seen:?}");
        assert!(near(seen.cpus[&2], 0.0), "{seen:?}");
        assert!(near(seen.busiest, 0.9), "{seen:?}");
    }

    #[test]
    fn a_cpu_that_was_not_there_before_has_no_share() {
        let root = tempfile::tempdir().unwrap();
        write_stat(root.path(), (0, 0), &[(0, 0), (0, 0)]);
        let usage = ProcStatUsage::new(root.path());
        usage.since_last_reading().unwrap();
        write_stat(root.path(), (100, 200), &[(90, 10), (10, 90), (50, 50)]);
        let seen = usage.since_last_reading().unwrap().unwrap();
        assert!(!seen.cpus.contains_key(&2), "{seen:?}");
        assert_eq!(seen.cpus.len(), 2, "{seen:?}");
    }

    #[test]
    fn the_cpu_numbers_come_from_the_line_names_not_their_position() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("proc");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("stat"),
            "cpu  0 0 0 0 0 0 0 0 0 0\ncpu0 0 0 0 0 0 0 0 0 0 0\ncpu8 0 0 0 0 0 0 0 0 0 0\n",
        )
        .unwrap();
        let usage = ProcStatUsage::new(root.path());
        usage.since_last_reading().unwrap();
        fs::write(
            dir.join("stat"),
            "cpu  100 0 0 100 0 0 0 0 0 0\ncpu0 20 0 0 80 0 0 0 0 0 0\ncpu8 80 0 0 20 0 0 0 0 0 0\n",
        )
        .unwrap();
        let seen = usage.since_last_reading().unwrap().unwrap();
        assert_eq!(seen.cpus.keys().copied().collect::<Vec<_>>(), [0, 8]);
        assert!(near(seen.cpus[&0], 0.2), "{seen:?}");
        assert!(near(seen.cpus[&8], 0.8), "{seen:?}");
    }
}

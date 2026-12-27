//! Persistent state of hwd: factory values, last-known-good, the pending
//! candidate, guard counters and the event log.
//!
//! Every state file is replaced atomically so that a crash or power loss
//! leaves either the old or the new contents on disk, never a mix.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use aituner_schema::{Direction, Event, EventKind, KnobId};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Factory values captured on first start: `FactoryFile`.
pub const FACTORY: &str = "factory.json";
/// Values read from real hardware at the start of this boot: `BootFile`.
pub const BOOT: &str = "boot.json";
/// Last-known-good values: `BTreeMap<KnobId, i32>`.
pub const LKG: &str = "lkg.json";
/// Currently selected goal.
pub const GOAL: &str = "goal.json";
/// Candidate values, the LKG they were built on and each knob's stable
/// direction, as `CandidateFile`; present while a candidate is on hardware.
pub const CANDIDATE: &str = "candidate.pending";
/// Marker written on orderly shutdown.
pub const CLEAN: &str = "clean_shutdown";
/// The identity of the last start that found no `CLEAN`.
pub const UNCLEAN_START: &str = "unclean_start.json";
/// The boot in which the last run on real hardware began: a JSON string.
pub const RUN_BOOT: &str = "run_boot.json";
/// Marker that the last-known-good values have proven stable.
pub const LKG_STABLE: &str = "lkg_stable";
/// The latest factory reset's identity while tuning is stopped.
pub const STOPPED: &str = "stopped";
/// The latest factory reset's identity after a goal has resumed tuning.
pub const LAST_FACTORY_RESET: &str = "last_factory_reset.json";
/// Boot-loop guard state: `GuardFile`.
pub const GUARD: &str = "guard.json";
/// Values that failed per knob: `FailuresFile`.
pub const FAILURES: &str = "failures.json";
/// User risk-consent record for writing to real hardware: `ConsentFile`.
pub const CONSENT: &str = "consent.json";
/// Boot id of the last previous boot whose kernel log was scanned:
/// `KernelScanFile`.
pub const KERNEL_SCAN: &str = "kernel_scan.json";
/// Append-only event log, one JSON object per line.
pub const EVENTS: &str = "events.jsonl";
/// Previous rotated event log, one JSON object per line.
pub const EVENTS_OLD: &str = "events.jsonl.1";

/// Default maximum byte size of `EVENTS` before rotation.
const DEFAULT_EVENT_LOG_MAX_BYTES: u64 = 8_388_608;

/// How many recent events `EventLog` keeps in memory.
const EVENTS_IN_MEMORY: usize = 10_000;

/// Contents of `FACTORY`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactoryFile {
    pub hardware_id: String,
    pub values: BTreeMap<KnobId, i32>,
}

/// Contents of `BOOT`: the boot id and the hardware values captured before
/// any write to real hardware in this boot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootFile {
    pub boot_id: String,
    pub values: BTreeMap<KnobId, i32>,
}

/// Contents of `KERNEL_SCAN`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KernelScanFile {
    pub boot_id: String,
}

/// Contents of `CONSENT`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsentFile {
    pub text_version: u32,
    pub accepted_at_unix_ms: u64,
}

/// Contents of `FAILURES`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailuresFile {
    pub hardware_id: String,
    pub values: BTreeMap<KnobId, Vec<i32>>,
}

/// Failure points as read from disk.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum FailuresMarker {
    /// Current format bound to a hardware id.
    Bound(FailuresFile),
    /// Earlier format: plain map without a hardware id.
    Legacy(BTreeMap<KnobId, Vec<i32>>),
}

/// Contents of `CANDIDATE`: the full set of candidate values and the LKG the
/// candidate was built on when the marker was written. Whatever differs
/// between the two is the candidate's own change; that does not depend on
/// when `lkg.json` was saved. `dirs` holds each knob's stable direction at
/// that time, so a change can still be judged at boot when its knob is no
/// longer exposed. A marker written without `dirs` reads as empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateFile {
    #[serde(default)]
    pub hardware_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate_id: Option<String>,
    pub base: BTreeMap<KnobId, i32>,
    pub values: BTreeMap<KnobId, i32>,
    #[serde(default)]
    pub dirs: BTreeMap<KnobId, Direction>,
}

/// A candidate marker as read from disk.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum CandidateMarker {
    /// The based format, in two on-disk shapes: with the per-knob stable
    /// directions (`dirs`) and without them.
    Based(CandidateFile),
    /// The earlier format: only the full set of candidate values, with no
    /// record of the LKG it was built on.
    Plain(BTreeMap<KnobId, i32>),
}

impl CandidateMarker {
    /// The candidate's identity, where the marker holds one.
    pub(crate) fn into_id(self) -> Option<String> {
        match self {
            Self::Based(file) => file.candidate_id,
            Self::Plain(_) => None,
        }
    }

    /// The candidate's own changes: every value that differs from what the
    /// candidate was built on, with that earlier value, if one is known.
    ///
    /// With a recorded base that is the base's value; a knob the base does
    /// not hold is compared with its value in `factory` (every value of the
    /// factory file). Without a base it is the value in `saved_lkg`, the
    /// saved LKG over every knob the saved files know.
    pub fn own_changes(
        &self,
        factory: &BTreeMap<KnobId, i32>,
        saved_lkg: &BTreeMap<KnobId, i32>,
    ) -> BTreeMap<KnobId, OwnChange> {
        let (values, base, dirs) = match self {
            CandidateMarker::Based(file) => (&file.values, Some(&file.base), Some(&file.dirs)),
            CandidateMarker::Plain(values) => (values, None, None),
        };
        values
            .iter()
            .filter_map(|(id, &value)| {
                let from = match base {
                    Some(base) => base.get(id).or_else(|| factory.get(id)),
                    None => saved_lkg.get(id),
                }
                .copied();
                let dir = dirs.and_then(|d| d.get(id)).copied();
                (from != Some(value)).then(|| (id.clone(), OwnChange { value, from, dir }))
            })
            .collect()
    }
}

/// One value a candidate changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnChange {
    /// The candidate's value.
    pub value: i32,
    /// The value it was changed from, if known.
    pub from: Option<i32>,
    /// The knob's stable direction as the marker recorded it, if it did.
    pub dir: Option<Direction>,
}

/// Contents of `GUARD`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardFile {
    pub quick_crash_count: u32,
    pub tripped: bool,
}

/// Result of reading a state file.
#[derive(Debug, PartialEq)]
pub enum ReadOutcome<T> {
    /// The file does not exist.
    Missing,
    /// The file exists and parsed.
    Ok(T),
    /// The file exists but could not be read or parsed.
    Corrupt,
}

/// Flushes a directory entry change (create, rename, unlink) to disk.
fn sync_dir(dir: &Path) -> io::Result<()> {
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    File::open(dir)?.sync_all()
}

/// Replaces `path` with `bytes` so that readers see either the old or the
/// new contents. Writes `<file name>.tmp` next to it, flushes it, renames it
/// over the target, then flushes the directory so the rename itself survives
/// a power loss.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let mut tmp_name = OsString::from(name);
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);

    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);

    fs::rename(&tmp, path)?;
    sync_dir(path.parent().unwrap_or(Path::new("")))
}

/// Test hook that stands in for the daemon dying between two steps. Every
/// change of a state file and every hardware write of a test module counts
/// as one step; once armed with `n`, the step after the first `n` panics
/// before it does anything. Per thread, so tests do not disturb each other.
#[cfg(test)]
pub(crate) mod crash {
    use std::cell::Cell;

    thread_local! {
        static STEPS_LEFT: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// Lets the next `steps` steps run and panics at the one after.
    pub(crate) fn arm(steps: usize) {
        STEPS_LEFT.set(Some(steps));
    }

    /// Stops counting; returns how many steps were still allowed, if armed.
    pub(crate) fn disarm() -> Option<usize> {
        STEPS_LEFT.take()
    }

    /// One step is about to happen.
    pub(crate) fn step() {
        if let Some(left) = STEPS_LEFT.get() {
            assert!(left > 0, "simulated crash");
            STEPS_LEFT.set(Some(left - 1));
        }
    }
}

/// The state directory.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// Opens the state directory, creating it if needed.
    pub fn open(dir: &Path) -> io::Result<Store> {
        fs::create_dir_all(dir)?;
        Ok(Store {
            dir: dir.to_path_buf(),
        })
    }

    /// Full path of a state file.
    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Reads and parses a JSON state file. Any failure other than the file
    /// being absent, including an unreadable file, counts as corrupt.
    pub fn read_json<T: DeserializeOwned>(&self, name: &str) -> ReadOutcome<T> {
        match fs::read(self.path(name)) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(v) => ReadOutcome::Ok(v),
                Err(_) => ReadOutcome::Corrupt,
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => ReadOutcome::Missing,
            Err(_) => ReadOutcome::Corrupt,
        }
    }

    /// Serializes `v` and replaces the file atomically.
    pub fn write_json<T: Serialize>(&self, name: &str, v: &T) -> io::Result<()> {
        #[cfg(test)]
        crash::step();
        let bytes = serde_json::to_vec_pretty(v)?;
        atomic_write(&self.path(name), &bytes)
    }

    /// Whether the file exists.
    pub fn exists(&self, name: &str) -> bool {
        self.path(name).exists()
    }

    /// Whether the file exists. Unlike [`Store::exists`], a lookup that
    /// fails for a reason other than the file being absent (no permission,
    /// a link loop) is an error, not `false`.
    pub fn try_exists(&self, name: &str) -> io::Result<bool> {
        self.path(name).try_exists()
    }

    /// Creates an empty marker file atomically.
    pub fn touch(&self, name: &str) -> io::Result<()> {
        #[cfg(test)]
        crash::step();
        atomic_write(&self.path(name), b"")
    }

    /// Deletes the file durably. An absent file is not an error.
    pub fn remove(&self, name: &str) -> io::Result<()> {
        #[cfg(test)]
        crash::step();
        match fs::remove_file(self.path(name)) {
            Ok(()) => sync_dir(&self.dir),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// Append-only event log stored in `EVENTS` with single-file rotation to
/// `EVENTS_OLD`.
#[derive(Debug)]
pub struct EventLog {
    store: Store,
    file: File,
    recent: VecDeque<Event>,
    last_seq: u64,
    current_bytes: u64,
    max_bytes: u64,
    /// Set when a write, rotation, or flush failed partway. The file may then
    /// end in a half line or hold an event memory does not know about, so
    /// further pushes are refused until `open` re-reads and repairs the file.
    poisoned: bool,
}

fn parse_events(bytes: &[u8], recent: &mut VecDeque<Event>, last_seq: &mut u64) {
    for line in bytes.split(|&b| b == b'\n') {
        if let Ok(ev) = serde_json::from_slice::<Event>(line) {
            *last_seq = (*last_seq).max(ev.seq);
            recent.push_back(ev);
            if recent.len() > EVENTS_IN_MEMORY {
                recent.pop_front();
            }
        }
    }
}

impl EventLog {
    /// Opens the log with the default size cap (`8 MiB`), creating it if needed.
    /// Reads `EVENTS_OLD` first (if present) and then `EVENTS`. Lines that do
    /// not parse are skipped. If the last line of `EVENTS` was cut short by a
    /// crash, a newline is appended so the next event starts on its own line.
    pub fn open(store: &Store) -> io::Result<EventLog> {
        Self::open_with_limit(store, DEFAULT_EVENT_LOG_MAX_BYTES)
    }

    /// Opens the log with a caller-supplied size cap in bytes before rotating
    /// `EVENTS` to `EVENTS_OLD`.
    pub fn open_with_limit(store: &Store, max_bytes: u64) -> io::Result<EventLog> {
        let mut recent = VecDeque::new();
        let mut last_seq = 0;

        match fs::read(store.path(EVENTS_OLD)) {
            Ok(old_bytes) => parse_events(&old_bytes, &mut recent, &mut last_seq),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(store.path(EVENTS))?;
        let mut bytes = Vec::new();
        file.seek(SeekFrom::Start(0))?;
        file.read_to_end(&mut bytes)?;

        parse_events(&bytes, &mut recent, &mut last_seq);

        let mut current_bytes = bytes.len() as u64;
        if bytes.last().is_some_and(|&b| b != b'\n') {
            file.write_all(b"\n")?;
            file.sync_data()?;
            current_bytes = current_bytes.saturating_add(1);
        }

        Ok(EventLog {
            store: store.clone(),
            file,
            recent,
            last_seq,
            current_bytes,
            max_bytes,
            poisoned: false,
        })
    }

    fn rotate(&mut self) -> io::Result<()> {
        self.file.sync_data()?;
        fs::rename(self.store.path(EVENTS), self.store.path(EVENTS_OLD))?;
        sync_dir(&self.store.dir)?;
        let new_file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(self.store.path(EVENTS))?;
        sync_dir(&self.store.dir)?;
        self.file = new_file;
        self.current_bytes = 0;
        Ok(())
    }

    /// Appends an event with the next sequence number and flushes it to disk.
    /// Rotates `EVENTS` to `EVENTS_OLD` before writing if the current non-empty
    /// file would exceed `max_bytes`.
    /// An event that would not read back (for example a NaN temperature,
    /// which JSON writes as `null`) is refused with `InvalidInput` and
    /// nothing is written.
    ///
    /// If rotating, writing, or flushing fails, the error is returned and the
    /// log is poisoned: every later push fails without writing until the log is
    /// reopened with [`EventLog::open`] or [`EventLog::open_with_limit`].
    pub fn push(&mut self, kind: EventKind) -> io::Result<Event> {
        self.push_with_candidate(kind, None)
    }

    pub(crate) fn push_with_candidate(
        &mut self,
        kind: EventKind,
        candidate_id: Option<String>,
    ) -> io::Result<Event> {
        if self.poisoned {
            return Err(io::Error::other(
                "event log is unusable after an earlier write failure; reopen it",
            ));
        }
        let at_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let ev = Event {
            seq: self.last_seq + 1,
            at_unix_ms,
            candidate_id,
            kind,
        };
        let mut line = serde_json::to_string(&ev)?;
        match serde_json::from_str::<Event>(&line) {
            Ok(back) if back == ev => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "event cannot be read back unchanged from JSON (NaN or infinite number)",
                ));
            }
        }
        line.push('\n');
        let line_len = line.len() as u64;
        if self.current_bytes > 0
            && self.current_bytes.saturating_add(line_len) > self.max_bytes
            && let Err(e) = self.rotate()
        {
            self.poisoned = true;
            return Err(e);
        }
        if let Err(e) = self
            .file
            .write_all(line.as_bytes())
            .and_then(|()| self.file.sync_data())
        {
            self.poisoned = true;
            return Err(e);
        }

        self.current_bytes = self.current_bytes.saturating_add(line_len);
        self.last_seq = ev.seq;
        self.recent.push_back(ev.clone());
        if self.recent.len() > EVENTS_IN_MEMORY {
            self.recent.pop_front();
        }
        Ok(ev)
    }

    /// Events in memory with a sequence number greater than `seq`.
    pub fn since(&self, seq: u64) -> Vec<Event> {
        self.recent
            .iter()
            .filter(|e| e.seq > seq)
            .cloned()
            .collect()
    }

    /// Sequence number of the newest event, 0 if there is none.
    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aituner_schema::{EventKind, KnobId, MetricId, RevertReason};
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::Write;

    fn knob(s: &str) -> KnobId {
        KnobId::try_from(s).unwrap()
    }

    fn values(v: i32) -> BTreeMap<KnobId, i32> {
        BTreeMap::from([(knob("cpu.co.core0"), v), (knob("cpu.co.core1"), v - 1)])
    }

    fn reverted() -> EventKind {
        EventKind::CandidateReverted {
            reason: RevertReason::Requested,
        }
    }

    #[test]
    fn candidate_marker_reads_all_formats() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let file = CandidateFile {
            hardware_id: Some("sim-1".into()),
            candidate_id: Some("candidate".into()),
            base: values(-5),
            values: values(-7),
            dirs: BTreeMap::from([(knob("cpu.co.core0"), Direction::Increase)]),
        };
        store.write_json(CANDIDATE, &file).unwrap();
        assert_eq!(
            store.read_json(CANDIDATE),
            ReadOutcome::Ok(CandidateMarker::Based(file))
        );

        // The format without directions or hardware_id reads with defaults.
        let without_dirs = serde_json::json!({ "base": values(-5), "values": values(-7) });
        store.write_json(CANDIDATE, &without_dirs).unwrap();
        assert_eq!(
            store.read_json(CANDIDATE),
            ReadOutcome::Ok(CandidateMarker::Based(CandidateFile {
                hardware_id: None,
                candidate_id: None,
                base: values(-5),
                values: values(-7),
                dirs: BTreeMap::new(),
            }))
        );

        // The earlier format, a plain map; also an empty one.
        store.write_json(CANDIDATE, &values(-7)).unwrap();
        assert_eq!(
            store.read_json(CANDIDATE),
            ReadOutcome::Ok(CandidateMarker::Plain(values(-7)))
        );
        store
            .write_json(CANDIDATE, &BTreeMap::<KnobId, i32>::new())
            .unwrap();
        assert_eq!(
            store.read_json(CANDIDATE),
            ReadOutcome::Ok(CandidateMarker::Plain(BTreeMap::new()))
        );
    }

    #[test]
    fn json_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.write_json(LKG, &values(-10)).unwrap();
        assert_eq!(
            store.read_json::<BTreeMap<KnobId, i32>>(LKG),
            ReadOutcome::Ok(values(-10))
        );

        let factory = FactoryFile {
            hardware_id: "sim-1".into(),
            values: values(0),
        };
        store.write_json(FACTORY, &factory).unwrap();
        assert_eq!(store.read_json(FACTORY), ReadOutcome::Ok(factory));

        let boot = BootFile {
            boot_id: "boot-1".into(),
            values: values(0),
        };
        store.write_json(BOOT, &boot).unwrap();
        assert_eq!(store.read_json(BOOT), ReadOutcome::Ok(boot));

        let guard = GuardFile {
            quick_crash_count: 1,
            tripped: true,
        };
        store.write_json(GUARD, &guard).unwrap();
        assert_eq!(store.read_json(GUARD), ReadOutcome::Ok(guard));
        assert_eq!(
            GuardFile::default(),
            GuardFile {
                quick_crash_count: 0,
                tripped: false
            }
        );

        let failures = FailuresFile {
            hardware_id: "sim-1".into(),
            values: BTreeMap::from([(knob("cpu.co.core0"), vec![-10])]),
        };
        store.write_json(FAILURES, &failures).unwrap();
        assert_eq!(
            store.read_json(FAILURES),
            ReadOutcome::Ok(FailuresMarker::Bound(failures))
        );
        let legacy_failures = BTreeMap::from([(knob("cpu.co.core0"), vec![-15])]);
        store.write_json(FAILURES, &legacy_failures).unwrap();
        assert_eq!(
            store.read_json(FAILURES),
            ReadOutcome::Ok(FailuresMarker::Legacy(legacy_failures))
        );

        let consent = ConsentFile {
            text_version: 1,
            accepted_at_unix_ms: 1_700_000_000_000,
        };
        store.write_json(CONSENT, &consent).unwrap();
        assert_eq!(store.read_json(CONSENT), ReadOutcome::Ok(consent));
    }

    /// A goal change of an earlier version, last in the log: it is kept and the
    /// next event is numbered after it.
    #[test]
    fn a_goal_change_with_the_former_name_is_kept_in_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        fs::write(
            store.path(EVENTS),
            concat!(
                r#"{"seq":7,"at_unix_ms":1,"type":"goal_changed","from":"push_limits","to":"push_limits"}"#,
                "\n"
            ),
        )
        .unwrap();

        let mut log = EventLog::open(&store).unwrap();

        let events = log.since(0);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(
            events[0].kind,
            EventKind::GoalChanged {
                from: Some(aituner_schema::Goal::HighestPerformance),
                to: aituner_schema::Goal::HighestPerformance
            }
        );
        assert_eq!(log.push(reverted()).unwrap().seq, 8);
    }

    #[test]
    fn open_creates_missing_dir() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("a").join("b");
        let store = Store::open(&nested).unwrap();
        assert!(nested.is_dir());
        store.touch(CLEAN).unwrap();
        assert!(store.exists(CLEAN));
    }

    #[test]
    fn missing_and_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(
            store.read_json::<BTreeMap<KnobId, i32>>(LKG),
            ReadOutcome::Missing
        );
        fs::write(dir.path().join(LKG), "{bozuk").unwrap();
        assert_eq!(
            store.read_json::<BTreeMap<KnobId, i32>>(LKG),
            ReadOutcome::Corrupt
        );
    }

    #[test]
    fn leftover_tmp_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.write_json(LKG, &values(-5)).unwrap();
        let tmp = dir.path().join("lkg.json.tmp");
        fs::write(&tmp, "{\"cpu.co.co").unwrap();

        assert_eq!(store.read_json(LKG), ReadOutcome::Ok(values(-5)));

        store.write_json(LKG, &values(-8)).unwrap();
        assert!(!tmp.exists());
        assert_eq!(store.read_json(LKG), ReadOutcome::Ok(values(-8)));
    }

    #[test]
    fn atomic_write_replaces_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.bin");
        atomic_write(&path, b"first").unwrap();
        atomic_write(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert!(!dir.path().join("x.bin.tmp").exists());
    }

    #[test]
    fn touch_exists_remove() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        assert!(!store.exists(CLEAN));
        store.touch(CLEAN).unwrap();
        assert!(store.exists(CLEAN));
        assert_eq!(fs::read(dir.path().join(CLEAN)).unwrap(), b"");
        store.remove(CLEAN).unwrap();
        assert!(!store.exists(CLEAN));
        store.remove(CLEAN).unwrap();
    }

    #[test]
    fn event_seq_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut log = EventLog::open(&store).unwrap();
        assert_eq!(log.last_seq(), 0);
        for _ in 0..3 {
            log.push(reverted()).unwrap();
        }
        assert_eq!(log.last_seq(), 3);
        drop(log);

        let mut log = EventLog::open(&store).unwrap();
        assert_eq!(log.last_seq(), 3);
        let ev = log.push(EventKind::HeartbeatLost).unwrap();
        assert_eq!(ev.seq, 4);
        assert_eq!(ev.kind, EventKind::HeartbeatLost);
        assert!(ev.at_unix_ms > 0);
        let seqs: Vec<u64> = log.since(2).iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![3, 4]);
    }

    #[test]
    fn event_log_skips_corrupt_line() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut log = EventLog::open(&store).unwrap();
        log.push(reverted()).unwrap();
        log.push(reverted()).unwrap();
        drop(log);

        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(EVENTS))
            .unwrap();
        f.write_all(b"bozuk\n").unwrap();
        drop(f);

        let mut log = EventLog::open(&store).unwrap();
        assert_eq!(log.last_seq(), 2);
        assert_eq!(log.since(0).len(), 2);
        assert_eq!(log.push(reverted()).unwrap().seq, 3);
    }

    #[test]
    fn event_log_repairs_torn_last_line() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut log = EventLog::open(&store).unwrap();
        log.push(reverted()).unwrap();
        drop(log);

        // A crash in the middle of a write leaves a line without its newline.
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(EVENTS))
            .unwrap();
        f.write_all(b"{\"seq\":2,\"at_un").unwrap();
        drop(f);

        let mut log = EventLog::open(&store).unwrap();
        assert_eq!(log.last_seq(), 1);
        log.push(reverted()).unwrap();
        drop(log);

        let log = EventLog::open(&store).unwrap();
        let seqs: Vec<u64> = log.since(0).iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![1, 2]);
    }

    #[test]
    fn event_log_keeps_last_10000_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut text = String::new();
        for seq in 1..=10_005u64 {
            let ev = Event {
                seq,
                at_unix_ms: 1,
                candidate_id: None,
                kind: EventKind::HeartbeatLost,
            };
            text.push_str(&serde_json::to_string(&ev).unwrap());
            text.push('\n');
        }
        fs::write(dir.path().join(EVENTS), text).unwrap();

        let mut log = EventLog::open(&store).unwrap();
        assert_eq!(log.last_seq(), 10_005);
        let all = log.since(0);
        assert_eq!(all.len(), 10_000);
        assert_eq!(all[0].seq, 6);

        log.push(EventKind::HeartbeatLost).unwrap();
        let all = log.since(0);
        assert_eq!(all.len(), 10_000);
        assert_eq!(all[0].seq, 7);
        assert_eq!(all.last().unwrap().seq, 10_006);
    }

    fn trip(value_c: f64) -> EventKind {
        EventKind::ThermalTrip {
            metric: MetricId::try_from("cpu.temp.tctl").unwrap(),
            value_c,
            limit_c: 95.0,
            cooling: BTreeMap::new(),
        }
    }

    #[test]
    fn event_with_ordinary_float_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut log = EventLog::open(&store).unwrap();
        let ev = log.push(trip(97.38147087027349)).unwrap();
        drop(log);

        let log = EventLog::open(&store).unwrap();
        assert_eq!(log.since(0), vec![ev]);
    }

    #[test]
    fn event_with_infinite_float_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut log = EventLog::open(&store).unwrap();
        let err = log.push(trip(f64::INFINITY)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(log.last_seq(), 0);
        drop(log);
        assert_eq!(fs::read(dir.path().join(EVENTS)).unwrap(), b"");
    }

    #[test]
    fn failed_write_poisons_log_until_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let path = dir.path().join(EVENTS);
        let mut log = EventLog::open(&store).unwrap();
        let first = log.push(reverted()).unwrap();
        let len_before = fs::metadata(&path).unwrap().len();

        // Swap in a read-only handle so the next write fails.
        log.file = File::open(&path).unwrap();
        assert!(log.push(reverted()).is_err());

        // Even with a writable handle back, the log refuses until reopened.
        log.file = OpenOptions::new().append(true).open(&path).unwrap();
        let err = log.push(reverted()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert_eq!(fs::metadata(&path).unwrap().len(), len_before);
        drop(log);

        let mut log = EventLog::open(&store).unwrap();
        assert_eq!(log.since(0), vec![first]);
        assert_eq!(log.push(reverted()).unwrap().seq, 2);
        drop(log);
        let log = EventLog::open(&store).unwrap();
        let seqs: Vec<u64> = log.since(0).iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![1, 2]);
    }

    #[test]
    fn event_with_non_finite_float_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut log = EventLog::open(&store).unwrap();
        log.push(reverted()).unwrap();

        let err = log
            .push(EventKind::ThermalTrip {
                metric: MetricId::try_from("cpu.temp.tctl").unwrap(),
                value_c: f64::NAN,
                limit_c: 95.0,
                cooling: BTreeMap::new(),
            })
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(log.last_seq(), 1);
        assert_eq!(log.since(0).len(), 1);

        assert_eq!(log.push(reverted()).unwrap().seq, 2);
        drop(log);

        let log = EventLog::open(&store).unwrap();
        let seqs: Vec<u64> = log.since(0).iter().map(|e| e.seq).collect();
        assert_eq!(seqs, vec![1, 2]);
    }

    fn read_file_seqs(path: &Path) -> Vec<u64> {
        let bytes = fs::read(path).unwrap();
        bytes
            .split(|&b| b == b'\n')
            .filter_map(|line| serde_json::from_slice::<Event>(line).ok())
            .map(|ev| ev.seq)
            .collect()
    }

    #[test]
    fn rotation_keeps_seq_increasing() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut log = EventLog::open_with_limit(&store, 250).unwrap();

        let mut seqs = Vec::new();
        for _ in 0..10 {
            seqs.push(log.push(reverted()).unwrap().seq);
        }
        assert_eq!(seqs, (1..=10).collect::<Vec<_>>());
        assert_eq!(log.last_seq(), 10);
        assert!(dir.path().join(EVENTS_OLD).exists());
        assert!(fs::metadata(dir.path().join(EVENTS)).unwrap().len() <= 250);
        assert!(fs::metadata(dir.path().join(EVENTS_OLD)).unwrap().len() <= 250);
    }

    #[test]
    fn rotation_keeps_one_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut log = EventLog::open_with_limit(&store, 250).unwrap();

        for _ in 0..16 {
            log.push(reverted()).unwrap();
        }
        drop(log);

        let mut names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec![EVENTS.to_string(), EVENTS_OLD.to_string()]);

        let old_seqs = read_file_seqs(&dir.path().join(EVENTS_OLD));
        let cur_seqs = read_file_seqs(&dir.path().join(EVENTS));
        assert!(!old_seqs.is_empty());
        assert!(!cur_seqs.is_empty());
        assert_eq!(*old_seqs.last().unwrap() + 1, cur_seqs[0]);
        assert_eq!(*cur_seqs.last().unwrap(), 16);
    }

    #[test]
    fn open_after_rotation_continues_seq() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut log = EventLog::open_with_limit(&store, 250).unwrap();

        for _ in 0..8 {
            log.push(reverted()).unwrap();
        }
        drop(log);

        let mut reopened = EventLog::open_with_limit(&store, 250).unwrap();
        assert_eq!(reopened.last_seq(), 8);
        assert_eq!(reopened.push(reverted()).unwrap().seq, 9);
        drop(reopened);

        // Simulate crash right after rename when current events.jsonl is empty.
        fs::write(dir.path().join(EVENTS), b"").unwrap();
        let old_last = *read_file_seqs(&dir.path().join(EVENTS_OLD)).last().unwrap();
        let mut after_empty = EventLog::open_with_limit(&store, 250).unwrap();
        assert_eq!(after_empty.last_seq(), old_last);
        assert_eq!(after_empty.push(reverted()).unwrap().seq, old_last + 1);
    }

    #[test]
    fn since_spans_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut log = EventLog::open_with_limit(&store, 250).unwrap();

        for _ in 0..12 {
            log.push(reverted()).unwrap();
        }
        let in_mem: Vec<u64> = log.since(0).iter().map(|e| e.seq).collect();
        assert_eq!(in_mem, (1..=12).collect::<Vec<_>>());
        let in_mem_tail: Vec<u64> = log.since(5).iter().map(|e| e.seq).collect();
        assert_eq!(in_mem_tail, (6..=12).collect::<Vec<_>>());
        drop(log);

        let old_seqs = read_file_seqs(&dir.path().join(EVENTS_OLD));
        let cur_seqs = read_file_seqs(&dir.path().join(EVENTS));
        let mut expected_reopen = old_seqs.clone();
        expected_reopen.extend_from_slice(&cur_seqs);

        let reopened = EventLog::open_with_limit(&store, 250).unwrap();
        let from_zero: Vec<u64> = reopened.since(0).iter().map(|e| e.seq).collect();
        assert_eq!(from_zero, expected_reopen);

        let pivot = old_seqs[0];
        let after_pivot: Vec<u64> = reopened.since(pivot).iter().map(|e| e.seq).collect();
        assert_eq!(after_pivot, expected_reopen[1..].to_vec());
    }

    #[test]
    fn rotation_keeps_last_10000_across_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let write_range = |path: PathBuf, start: u64, end: u64| {
            let mut text = String::new();
            for seq in start..=end {
                let ev = Event {
                    seq,
                    at_unix_ms: 1,
                    candidate_id: None,
                    kind: EventKind::HeartbeatLost,
                };
                text.push_str(&serde_json::to_string(&ev).unwrap());
                text.push('\n');
            }
            fs::write(path, text).unwrap();
        };

        write_range(dir.path().join(EVENTS_OLD), 1, 6_000);
        write_range(dir.path().join(EVENTS), 6_001, 11_000);

        let log = EventLog::open(&store).unwrap();
        assert_eq!(log.last_seq(), 11_000);
        let all = log.since(0);
        assert_eq!(all.len(), 10_000);
        assert_eq!(all[0].seq, 1_001);
        assert_eq!(all.last().unwrap().seq, 11_000);
    }
}

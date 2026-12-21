//! How long the brain waits between two consultations of the model when
//! consulting leads to nothing, and the user's setting of that.

use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use aituner_ai::CONSULT_MINUTES;
use aituner_schema::ConsultPace;
use tokio::sync::watch;

/// One row of the table of paces. Every number of the wait stands here.
#[derive(Debug, Clone, Copy)]
pub struct PaceRow {
    pub pace: ConsultPace,
    /// The wait is never shorter than this once a consultation led to
    /// nothing, and never shorter than the asked time either.
    pub floor_minutes: u32,
    /// Whether the wait doubles with every consultation in a row that led
    /// to nothing.
    pub grows: bool,
    /// The wait stops growing here, unless the asked time is longer.
    pub ceiling_minutes: u32,
}

/// The paces, one row each.
pub const PACE_TABLE: [PaceRow; 3] = [
    PaceRow {
        pace: ConsultPace::Frequent,
        floor_minutes: 15,
        grows: false,
        ceiling_minutes: CONSULT_MINUTES.1,
    },
    PaceRow {
        pace: ConsultPace::Gradual,
        floor_minutes: 0,
        grows: true,
        ceiling_minutes: 240,
    },
    PaceRow {
        pace: ConsultPace::Rare,
        floor_minutes: 120,
        grows: true,
        ceiling_minutes: CONSULT_MINUTES.1,
    },
];

/// The numbers by which real use of the computer counts as evidence. They are
/// estimates, not measurements: nobody has measured what amount of use is
/// enough for a decision about a setting, and they are meant to be changed
/// when experience says so.
#[derive(Debug, Clone, Copy)]
pub struct UseRow {
    /// The longest stretch the computer is watched in one piece. Use is read
    /// at the end of every such stretch (or of a shorter wait), and the
    /// stretch counts as busy time or not as a whole.
    pub sample_seconds: u64,
    /// Longest time between two readings that still counts as one stretch.
    /// A longer one means the computer was asleep or the brain was busy
    /// elsewhere, and what was read is thrown away.
    pub longest_gap_seconds: u64,
    /// A stretch is busy when the processors together were used at least
    /// this much, in percent...
    pub whole_cpu_percent: u32,
    /// ...or when one logical CPU on its own was used at least this much.
    pub one_cpu_percent: u32,
    /// A stretch is busy for a physical core when any of its logical CPUs was
    /// used at least this much, in percent.
    pub core_busy_percent: u32,
    /// Busy minutes that must have come together since the last consultation
    /// before a consultation that only the time asks for is made, in normal
    /// use.
    pub busy_minutes_needed: u32,
    /// A trial in normal use passes only with at least this many busy
    /// minutes of use while its runs lasted, or its share of the trial's
    /// minutes (see below) if that is more.
    pub trial_min_busy_minutes: u32,
    /// The share of the trial's own minutes, in percent, that must have been
    /// busy minutes.
    pub trial_busy_share_percent: u32,
    /// A trial that did not get enough use goes on, with its candidate on the
    /// hardware, for this many minutes after its planned minutes before it is
    /// deferred.
    pub trial_use_wait_minutes: u32,
    /// A source of use counts as unreadable for a trial only after this many
    /// readings in a row failed: one failed reading proves nothing.
    pub unreadable_after_failed_reads: u32,
    /// Fewest minutes an idle test loads a core when the phase has no
    /// single-core pattern for it.
    pub idle_test_min_minutes: u32,
}

/// What counts as use. Next to [`PACE_TABLE`], which says how long to wait.
pub const USE_TABLE: UseRow = UseRow {
    sample_seconds: 60,
    longest_gap_seconds: 150,
    whole_cpu_percent: 30,
    one_cpu_percent: 80,
    core_busy_percent: 50,
    busy_minutes_needed: 10,
    trial_min_busy_minutes: 5,
    trial_busy_share_percent: 50,
    trial_use_wait_minutes: 240,
    unreadable_after_failed_reads: 3,
    idle_test_min_minutes: 5,
};

fn row_of(pace: ConsultPace) -> PaceRow {
    PACE_TABLE
        .iter()
        .copied()
        .find(|row| row.pace == pace)
        .unwrap_or(PACE_TABLE[1])
}

/// Minutes to wait for the next consultation when `idle` consultations in a
/// row led to nothing, `asked` being what the model asked for. Never shorter
/// than `asked` and always within the bounds a model may ask for.
pub fn wait_minutes(pace: ConsultPace, asked: u32, idle: u32) -> u32 {
    let (min, max) = CONSULT_MINUTES;
    let asked = asked.clamp(min, max);
    if idle == 0 {
        return asked;
    }
    let row = row_of(pace);
    let base = asked.max(row.floor_minutes);
    let grown = if row.grows {
        base.saturating_mul(2u32.saturating_pow(idle - 1))
    } else {
        base
    };
    grown.min(row.ceiling_minutes).max(asked).clamp(min, max)
}

/// Name of the file in the data directory.
const PACE_FILE: &str = "consult_pace";

/// The pace the user chose: kept in the data directory, readable by the
/// executor at any time and changeable while it runs.
#[derive(Debug)]
pub struct PaceSetting {
    file: Option<PathBuf>,
    value: watch::Sender<ConsultPace>,
    /// Keeping and putting in force are one step: two requests at the same
    /// moment follow each other, so the file and the value in force agree.
    setting: Mutex<()>,
}

impl PaceSetting {
    /// The pace kept in `data_dir`, or the default if there is none or it
    /// cannot be read.
    pub fn open(data_dir: &Path) -> PaceSetting {
        let file = data_dir.join(PACE_FILE);
        let pace = match fs::read_to_string(&file) {
            Ok(text) => serde_json::from_value(serde_json::Value::String(text.trim().to_owned()))
                .unwrap_or_else(|_| {
                    eprintln!("brain: {} is not a pace; using the default", file.display());
                    ConsultPace::default()
                }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ConsultPace::default(),
            Err(e) => {
                eprintln!(
                    "brain: cannot read {}: {e}; using the default",
                    file.display()
                );
                ConsultPace::default()
            }
        };
        PaceSetting {
            file: Some(file),
            value: watch::channel(pace).0,
            setting: Mutex::new(()),
        }
    }

    /// A setting that is not kept anywhere.
    pub fn in_memory() -> PaceSetting {
        PaceSetting {
            file: None,
            value: watch::channel(ConsultPace::default()).0,
            setting: Mutex::new(()),
        }
    }

    pub fn current(&self) -> ConsultPace {
        *self.value.borrow()
    }

    /// Follows the setting.
    pub fn subscribe(&self) -> watch::Receiver<ConsultPace> {
        self.value.subscribe()
    }

    /// Keeps `pace` and puts it in force. If it cannot be kept the old pace
    /// stays in force.
    pub fn set(&self, pace: ConsultPace) -> Result<(), String> {
        // A panic elsewhere must not make the pace unchangeable.
        let _one_at_a_time = self.setting.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(file) = &self.file {
            save(file, pace)
                .map_err(|e| format!("cannot keep the pace in {}: {e}", file.display()))?;
        }
        self.value.send_replace(pace);
        Ok(())
    }
}

/// Writes the pace to a new file next to `file` and moves it into place, so
/// that the file holds the old pace or the new one, never half of one.
fn save(file: &Path, pace: ConsultPace) -> std::io::Result<()> {
    let text = serde_json::to_value(pace)?
        .as_str()
        .map(str::to_owned)
        .unwrap_or_default();
    let temporary = file.with_extension("tmp");
    let written = (|| {
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)?;
        out.write_all(format!("{text}\n").as_bytes())?;
        out.sync_all()?;
        fs::rename(&temporary, file)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACES: [ConsultPace; 3] = [
        ConsultPace::Frequent,
        ConsultPace::Gradual,
        ConsultPace::Rare,
    ];

    #[test]
    fn waits_of_the_table() {
        let waits = |pace, asked, from: u32, to: u32| -> Vec<u32> {
            (from..=to).map(|n| wait_minutes(pace, asked, n)).collect()
        };
        // No idle consultation yet: the wait the model asked for.
        for pace in PACES {
            assert_eq!(wait_minutes(pace, 30, 0), 30, "{pace:?}");
            assert_eq!(wait_minutes(pace, 5, 0), 5, "{pace:?}");
        }
        assert_eq!(waits(ConsultPace::Frequent, 30, 1, 4), [30, 30, 30, 30]);
        assert_eq!(waits(ConsultPace::Frequent, 5, 1, 3), [15, 15, 15]);
        assert_eq!(
            waits(ConsultPace::Gradual, 30, 1, 6),
            [30, 60, 120, 240, 240, 240]
        );
        assert_eq!(
            waits(ConsultPace::Gradual, 5, 1, 8),
            [5, 10, 20, 40, 80, 160, 240, 240]
        );
        // Never shorter than asked, even where the cap is below it.
        assert_eq!(waits(ConsultPace::Gradual, 300, 1, 3), [300, 300, 300]);
        assert_eq!(
            waits(ConsultPace::Rare, 30, 1, 5),
            [120, 240, 360, 360, 360]
        );
        assert_eq!(waits(ConsultPace::Rare, 200, 1, 3), [200, 360, 360]);
        assert_eq!(waits(ConsultPace::Rare, 360, 1, 2), [360, 360]);
    }

    #[test]
    fn the_wait_stays_in_bounds_and_never_shrinks() {
        let (min, max) = CONSULT_MINUTES;
        let counts = (0..=70u32).chain([1_000, 65_535, 1 << 31, u32::MAX - 1, u32::MAX]);
        for pace in PACES {
            for asked in min..=max {
                let mut last = 0;
                for n in counts.clone() {
                    let wait = wait_minutes(pace, asked, n);
                    assert!(
                        (min..=max).contains(&wait) && wait >= asked,
                        "{pace:?} asked {asked} n {n}: {wait}"
                    );
                    assert!(
                        wait >= last,
                        "{pace:?} asked {asked} n {n}: {wait} < {last}"
                    );
                    last = wait;
                }
            }
        }
    }

    #[test]
    fn an_asked_time_outside_the_bounds_is_brought_inside() {
        let (min, max) = CONSULT_MINUTES;
        for pace in PACES {
            assert!(wait_minutes(pace, 0, 3) >= min);
            assert_eq!(wait_minutes(pace, u32::MAX, 3), max);
        }
    }

    #[test]
    fn every_pace_has_exactly_one_row() {
        for pace in PACES {
            assert_eq!(PACE_TABLE.iter().filter(|row| row.pace == pace).count(), 1);
        }
        assert_eq!(PACE_TABLE.len(), PACES.len());
    }

    #[test]
    fn the_setting_is_kept_and_found_again() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            PaceSetting::open(dir.path()).current(),
            ConsultPace::Gradual
        );
        let setting = PaceSetting::open(dir.path());
        let mut follower = setting.subscribe();
        setting.set(ConsultPace::Rare).unwrap();
        assert_eq!(setting.current(), ConsultPace::Rare);
        assert!(follower.has_changed().unwrap());
        assert_eq!(*follower.borrow_and_update(), ConsultPace::Rare);
        assert_eq!(PaceSetting::open(dir.path()).current(), ConsultPace::Rare);
        // Only the user may read it, and no scrap of a write is left.
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["consult_pace"]);
        let mode = fs::metadata(dir.path().join("consult_pace")).unwrap();
        assert_eq!(std::os::unix::fs::MetadataExt::mode(&mode) & 0o077, 0);
    }

    #[test]
    fn requests_at_the_same_moment_leave_the_file_and_the_value_in_agreement() {
        let dir = tempfile::tempdir().unwrap();
        let setting = std::sync::Arc::new(PaceSetting::open(dir.path()));
        for round in 0..20 {
            let workers: Vec<_> = (0..8)
                .map(|n| {
                    let setting = setting.clone();
                    std::thread::spawn(move || setting.set(PACES[(n + round) % 3]))
                })
                .collect();
            for worker in workers {
                worker.join().unwrap().unwrap();
            }
            assert_eq!(PaceSetting::open(dir.path()).current(), setting.current());
        }
    }

    #[test]
    fn a_file_that_is_not_a_pace_means_the_default() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("consult_pace"), "every 3 minutes\n").unwrap();
        assert_eq!(
            PaceSetting::open(dir.path()).current(),
            ConsultPace::Gradual
        );
    }

    #[test]
    fn a_setting_that_cannot_be_kept_leaves_the_old_pace_in_force() {
        let dir = tempfile::tempdir().unwrap();
        let setting = PaceSetting::open(dir.path());
        setting.set(ConsultPace::Frequent).unwrap();
        let follower = setting.subscribe();
        // The directory is gone: nothing can be written.
        drop(dir);
        let error = setting.set(ConsultPace::Rare).unwrap_err();
        assert!(error.contains("consult_pace"), "{error}");
        assert_eq!(setting.current(), ConsultPace::Frequent);
        assert!(!follower.has_changed().unwrap());
    }
}

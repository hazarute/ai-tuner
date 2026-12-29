//! What the finished runs of a trial under the program's loads and of the
//! re-test are worth in the next pause of the user.
//!
//! A finished run is evidence for the state of the computer it was made in.
//! That state is compared before every use; what speaks against the runs
//! without showing in the state voids them when it is heard of.

use std::time::Duration;

use aituner_ai::{ConsultReason, Measured};
use aituner_platform::KernelError;
use aituner_schema::{EventKind, KnobState, Status, TestMode, TrialMinutes};

use super::deaths::same_changes;
use super::trial::limits_before;
use super::{Executor, add_reason};
use crate::bench::BenchRun;
use crate::store::{FinishedRuns, KnobValues, PendingTrial, Returns, Session};

/// What a run under a trial asks of the user's absence.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Needs {
    /// The undisturbed time until it is finished, with a warm-up before it.
    pub(super) time: Duration,
    /// It is one of the program's own and not of the plan.
    pub(super) own: bool,
}

/// The values that finished runs are held to.
pub(super) fn knob_values(knobs: &[KnobState]) -> KnobValues {
    let values = knobs
        .iter()
        .map(|k| (k.spec.id.clone(), (k.factory, k.lkg)));
    values.collect()
}

/// Whether the daemon logging `event` leaves it in doubt what runs that were
/// finished before are worth: something failed, or its own records are gone.
pub(super) fn casts_doubt(event: &EventKind) -> bool {
    match event {
        EventKind::GoalChanged { .. } => false,
        EventKind::StateCorrupt { .. } | EventKind::StateForOtherHardware { .. } => true,
        event => event.is_mandatory_consult(),
    }
}

/// Every set of finished runs in `session`.
fn finished_runs(session: &mut Session) -> impl Iterator<Item = &mut FinishedRuns> {
    let trials = session.trial.iter_mut().chain(&mut session.load_trial);
    trials
        .chain(&mut session.held_trials)
        .map(|trial| &mut trial.progress.done)
        .chain([&mut session.co_recheck_runs])
}

impl Executor {
    /// Whether the finished runs of `trial` count over the user's returns: it
    /// is tested by the program's loads while the user is away. A trial that is
    /// watched in ordinary use is not.
    pub(super) fn keeps_progress(&self, trial: &PendingTrial) -> bool {
        let session = self.session.as_ref();
        let idle_only = session.is_some_and(|s| s.test_mode == TestMode::IdleOnly);
        self.real_hardware && !trial.idle_test && (trial.limit_trial || idle_only)
    }

    /// No finished run counts any more.
    pub(super) fn void_progress(&mut self) {
        if let Some(session) = &mut self.session {
            let trials = session.trial.iter_mut().chain(&mut session.load_trial);
            for trial in trials.chain(&mut session.held_trials) {
                trial.progress.void();
            }
            session.co_recheck_runs = FinishedRuns::default();
        }
    }

    /// Takes the finished runs over into the present boot, once what the daemon
    /// logged up to now was taken up: an unclean restart is among that, and
    /// has voided them. `lost_log` says that the log it was looked for in is
    /// not the one known before. The daemon does not log every unclean
    /// restart, but its status tells of each. One of the previous version
    /// does not: of the restarts it is known to keep quiet about, none can be
    /// told from a clean one. Nor does one that was stopped in an orderly way
    /// before the computer went down, but then the brain itself did not end.
    /// A daemon that was killed while the computer went on voids nothing.
    pub(super) fn carry_progress_over(&mut self, status: &Status, lost_log: bool) {
        let boot = self.bench.boot_id();
        let same_boot = self.heard_in_this_boot();
        let Some(session) = &mut self.session else {
            return;
        };
        let told = &status.unclean_start_id;
        let restarted = session.unclean_start_id != *told && !same_boot;
        let mut void = lost_log || boot.is_none() || restarted;
        session.unclean_start_id.clone_from(told);
        if self.real_hardware {
            void |= session.running_in.is_some() && session.running_in != boot;
            session.running_in.clone_from(&boot);
            session.heard_in.clone_from(&boot);
        }
        for done in finished_runs(session).filter(|done| done.boot.is_some()) {
            if done.boot != boot {
                void |= status.monitor_only && told.is_none();
                done.boot.clone_from(&boot);
            }
        }
        if void {
            self.void_progress();
        }
    }

    /// What `trial` was found to cost, if it was judged by the loss that is
    /// accepted now.
    pub(super) fn known_cost(&self, trial: &PendingTrial) -> Option<Measured> {
        let measured = trial.progress.measured.as_ref()?;
        (measured.accepted_pct == self.accepted_pct(trial)).then(|| measured.clone())
    }

    /// How long the tests of the trial take that is under way or waits for the
    /// user to be away, and how much of that is finished. `None` where the
    /// runs are not known yet, or do not count over the user's returns.
    pub(super) fn trial_minutes(&self) -> Option<TrialMinutes> {
        let (changes, runs) = &self.trial_runs;
        let session = self.session.as_ref()?;
        let mut trials = session.trial.iter().chain(&session.load_trial);
        let trial = trials.find(|t| same_changes(&t.changes, changes))?;
        if runs.is_empty() || !self.keeps_progress(trial) {
            return None;
        }
        let done = &trial.progress.done;
        let planned: Duration = runs.iter().map(|r| r.duration).sum();
        let left = done.left_of(runs.iter().collect(), |run: &&BenchRun| *run);
        let left: Duration = left.iter().map(|r| r.duration).sum();
        let minutes = |d: Duration| u32::try_from(d.as_secs() / 60).unwrap_or(u32::MAX);
        Some(TrialMinutes {
            planned: minutes(planned),
            finished: minutes(planned.saturating_sub(left)),
        })
    }

    /// Stores that `run` of the running `trial` was finished without an error.
    pub(super) fn keep_run(
        &mut self,
        trial: &mut PendingTrial,
        run: &BenchRun,
        iterations_per_s: f64,
        reached_mhz: Option<i32>,
    ) {
        trial.progress.done.add(run, iterations_per_s);
        trial.progress.reached_mhz = reached_mhz;
        self.store_progress(trial);
        self.note_run_kept(trial.progress.done.boot.is_some());
    }

    /// A run was finished for the trial that runs, or that went back to the
    /// slot, and was stored if `kept`: the count of the user's returns begins
    /// anew, and so does that of the ends of the program where the trial got
    /// farther than ever before.
    pub(super) fn note_run_kept(&mut self, kept: bool) {
        if kept
            && let Some(session) = &mut self.session
            && let Some(trial) = session.trial.as_mut().or(session.load_trial.as_mut())
        {
            trial.returns = Returns::default();
            let reference = match trial.limit_trial {
                true => session.speed.finished_runs(),
                false => 0,
            };
            let far = reference + trial.progress.finished_runs();
            let changes = trial.changes.clone();
            self.run_kept = true;
            self.note_progress(&changes, far);
        }
    }

    /// The user came back and cut a run of the trial that runs, or that went
    /// back to the slot. It `needs` more time than there was since the attempt
    /// began. The trial stays, however often that happens. The model can only
    /// help with a run of its plan, and is told once that it fits no pause:
    /// at once the first time, and when the pace has a question due where
    /// another run fits none, or a longer pause was too short as well.
    pub(super) fn note_return(&mut self, needs: Needs) {
        // Each try waits, or a broken activity source would keep the loop busy.
        self.hold_slot_back();
        // A pause that a run was finished in was long enough.
        if std::mem::take(&mut self.run_kept) {
            return;
        }
        let lasted = self.clock.awake_ms().saturating_sub(self.undisturbed_from);
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(trial) = session.trial.as_mut().or(session.load_trial.as_mut()) else {
            return;
        };
        let returns = &mut trial.returns;
        let needs_ms = u64::try_from(needs.time.as_millis()).unwrap_or(u64::MAX);
        if returns.needs_ms != needs_ms {
            *returns = Returns::default();
        }
        returns.in_a_row = returns.in_a_row.saturating_add(1);
        returns.longest_ms = returns.longest_ms.max(lasted);
        returns.needs_ms = needs_ms;
        returns.own = needs.own;
        let told = session.returns_told.get(&returns.needed_minutes());
        let news = told.is_none_or(|longest| returns.longest_minutes() > *longest);
        returns.tell = !needs.own && returns.fits_none() && news;
        if !returns.tell {
            return;
        }
        if !std::mem::replace(&mut session.returns_asked, true) {
            add_reason(&mut session.pending_reasons, ConsultReason::Interrupted);
        }
    }

    /// The values of every attempt that was cut are off the hardware.
    pub(super) fn note_off_hardware(&mut self) {
        let now = self.clock.now_unix_ms();
        if let Some(session) = &mut self.session {
            session.end_co_tried(now);
            for trial in session.trial.iter_mut().chain(&mut session.load_trial) {
                for time in &mut trial.progress.on_hardware {
                    time.to_ms.get_or_insert(now);
                }
            }
        }
    }

    /// Fails the waiting limit trial over those of `errors` that were raised
    /// while its values were on the hardware and were logged too late for the
    /// attempt to see them. Returns the others, which are not its doing.
    pub(super) fn condemn_late(
        &mut self,
        errors: &[KernelError],
        knobs: &[KnobState],
        began_ms: u64,
    ) -> Vec<KernelError> {
        let boot = self.bench.boot_id();
        let on = |trial: &PendingTrial, e: &KernelError| {
            trial.progress.was_on(e.at_unix_ms, boot.as_deref())
        };
        let Some(session) = &mut self.session else {
            return errors.to_vec();
        };
        let Some(mut trial) = session
            .load_trial
            .take_if(|trial| errors.iter().any(|e| on(trial, e)))
        else {
            return errors.to_vec();
        };
        let (its, others) = errors.iter().cloned().partition(|e| on(&trial, e));
        let its: Vec<KernelError> = its;
        (trial.limit_kept, trial.limit_factory) = limits_before(&trial.changes, knobs);
        // The candidate that is still to be taken back is not that of the trial.
        let running = session.trial.replace(trial.clone());
        let cleanup = session.candidate_cleanup.take();
        self.fail_trial(&trial, knobs, 0, &[], &its, began_ms);
        if let Some(session) = &mut self.session {
            session.trial = running;
            session.candidate_cleanup = cleanup;
        }
        others
    }

    /// Stores the progress of the running `trial`. In a boot that cannot be
    /// told it is good for this attempt only.
    pub(super) fn store_progress(&mut self, trial: &mut PendingTrial) {
        let pending = self.session.as_mut().and_then(|s| s.trial.as_mut());
        // What was voided since the attempt began stays void.
        match pending.filter(|pending| pending.progress.done.boot.is_some()) {
            Some(pending) => {
                pending.progress = trial.progress.clone();
                self.save();
            }
            None => trial.progress.void(),
        }
    }
}

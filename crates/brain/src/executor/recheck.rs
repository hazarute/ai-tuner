//! Testing the kept curve-optimizer values again after a ceiling changed.
//!
//! A power, boost or temperature ceiling decides how much headroom each core
//! has, so a value that was stable under the old one may not be under the
//! new one. Once every phase is done, or waits for a limit trial that fits no
//! pause of the user, and the user is away, each tuned core is
//! driven alone under a light load, then all cores together under a heavy
//! one. The loads are the ones that tell a wrong result, because a value that
//! is too low can compute wrongly long before it crashes.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use aituner_ai::context::KernelErrorBrief;
use aituner_ai::{ConsultReason, TrialOutcome, WindowSummary};
use aituner_platform::KernelError;
use aituner_schema::limits::moved_away;
use aituner_schema::{ApiError, KnobChange, KnobId, KnobState, PatternKind, Sampling, Stage};

use super::deaths::LoadOf;
use super::model::Blocked;
use super::monitor::Look;
use super::plan::IdleWait;
use super::progress::knob_values;
use super::reconcile::Reconciled;
use super::slot::{Start, phase_waits_in_slot};
use super::speed::Part;
use super::trial::first_cpu;
use super::{Executor, MachineCrashed, add_reason, is_ceiling};
use crate::bench::{BenchRun, CancelToken, Interrupt, LoadFault};
use crate::hwd_client::HwdError;
use crate::idle_gate::IdleHold;
use crate::store::{PendingTrial, RetestTrouble, SeenCo};

/// The phase the runs of this test are recorded under.
pub(super) const PHASE_ID: &str = "co_recheck";

/// One run of a sweep, and the core it tests (none for all cores).
struct Step {
    core: Option<u32>,
    run: BenchRun,
}

/// Sweeps in a row cut by a failure of the bench or the daemon, with no run
/// finished between them, before the model is told and the test held back.
const MAX_CUT_SWEEPS: u32 = 3;

/// How a sweep ended.
enum Sweep {
    /// Every run was clean and the kept values stayed as they were tested.
    Clean,
    /// A kept value is owed a step back. The sweep begins again once it has
    /// been taken.
    SteppedBack,
    /// The load failed, and no core with a kept value is named: every kept
    /// value is owed a step back. As after a crash of the computer, that is
    /// the end of the test.
    AllSteppedBack,
    /// Something went wrong that no kept value can be blamed for, or that
    /// keeps the test from being made. Another sweep would find the same.
    Unattributed(Vec<RetestTrouble>),
    /// The daemon reported something that the model is told, or that leaves
    /// it in doubt what the finished runs are worth.
    Consulted,
    /// Over without a verdict: what was kept stays to be tested.
    Cut(Pause),
}

/// How the runs that measure the gain ended on the kept values.
pub(super) enum KeptEnd {
    /// By the user or a command.
    Cut,
    /// With nothing to say about the values.
    Failed,
    /// With an error, which has been taken up.
    Error,
}

/// What the loop waits for after a sweep that was cut.
enum Pause {
    /// Nothing: the loop sees to what came up.
    Nothing,
    UserReturned,
    Blocked(Blocked),
}

impl Executor {
    /// Whether the kept values are to be tested again now, as far as it can
    /// be told without asking the daemon. Nobody else's candidate may be on
    /// the hardware: it would be judged as what is kept. The wait for the
    /// user needs a way to tell when they are away. The test needs no model:
    /// a consultation waiting to be made holds it back only while the model
    /// can be asked (`model_blocked` false).
    pub(super) fn recheck_wanted(&self, candidate_active: bool, model_blocked: bool) -> bool {
        !candidate_active
            && self.gate.is_some()
            // A limit trial that waits for the user to be away goes first, but
            // not one that waits out a pause: that may take hours.
            && (self.slot_pauses()
                || !matches!(
                    self.waiting_start(),
                    Some(Start::WaitsForIdle | Start::HeldAfterBreak)
                ))
            && self.recheck_due()
            && self
                .session
                .as_ref()
                .is_some_and(|s| s.pending_reasons.is_empty() || model_blocked)
    }

    /// Whether the kept values are due to be tested again and no other trial
    /// is at work: once every phase is done, or while the open one waits for
    /// nothing but a trial that fits no pause of the user.
    pub(super) fn recheck_due(&self) -> bool {
        self.session.as_ref().is_some_and(|s| {
            let pending = self.lets_retest_first();
            let waiting = s.load_trial.as_ref();
            let waiting = waiting.is_some_and(|t| self.fits_no_pause(t)) && phase_waits_in_slot(s);
            s.co_recheck
                && !s.co_recheck_hold.holds(self.clock.now_unix_ms())
                && (s.is_monitoring() || waiting || pending)
                && (s.trial.is_none() || pending || self.trial_is_parked())
        })
    }

    /// Whether a trial that fits no pause of the user lets the due test of the
    /// kept values go first. One that has no core to test now holds nothing up,
    /// nor does one that itself waits behind a limit trial that is held.
    pub(super) fn retest_goes_first(&self) -> bool {
        self.recheck_due() && !self.nothing_to_retest && !self.slot_holds_retest()
    }

    /// The test of the kept values when it is due, otherwise a round of
    /// monitoring.
    pub(super) async fn recheck_or_monitor(
        &mut self,
        candidate_active: bool,
    ) -> Result<(), MachineCrashed> {
        let blocked = self.model_still_blocked().is_some();
        if !self.recheck_wanted(candidate_active, blocked) {
            let away = self.gate.as_ref().is_some_and(|gate| gate.is_idle());
            if away && self.gain_due() {
                return self.measure_gain().await;
            }
            self.monitor().await;
            return Ok(());
        }
        let knobs = match self.hwd.knobs().await {
            Ok(knobs) => knobs,
            Err(e) => {
                self.hold_back_noting(self.hwd_blocked(&e)).await;
                return Ok(());
            }
        };
        self.note_seen(&knobs);
        // A core that came back since the step began has its value stepped back
        // before the wait. One that cannot be taken is waited for below.
        if self.absent_step_backs.is_some() && self.step_back_offered(&knobs) {
            let before = self.owed_step_backs();
            if let Err(blocked) = self.settle_step_backs().await {
                self.hold_back_noting(blocked).await;
                return Ok(());
            }
            if self.owed_step_backs() < before {
                return Ok(());
            }
        }
        if self.cores_due(&knobs).is_empty() || self.step_back_offered(&knobs) {
            self.end_empty_recheck(&knobs);
            self.monitor().await;
            return Ok(());
        }
        // While the user is there the wait is a round of monitoring now and
        // then, so that waiting for them does not switch the checks off.
        let interval = self.cfg.monitor_interval;
        let limit = self
            .until_next_round()
            .map_or(interval, |left| left.min(interval));
        let hold = match self
            .wait_for_idle("testing the kept values again", Some(limit))
            .await
        {
            IdleWait::Held(hold) => hold,
            IdleWait::Nothing => return Ok(()),
            // Not a reason to stop looking at what is kept.
            IdleWait::Failed | IdleWait::TooLong => {
                self.monitor_check().await;
                self.note_scheduled();
                return Ok(());
            }
        };
        // The wait can take long: what happened meanwhile comes first.
        let candidate_active = match self.reconcile().await {
            Reconciled::Ready { candidate_active } => candidate_active,
            Reconciled::Stopped => return Ok(()),
            Reconciled::Blocked(blocked) => {
                drop(hold);
                self.wait(blocked).await;
                return Ok(());
            }
        };
        let blocked = self.model_still_blocked().is_some();
        if !self.recheck_wanted(candidate_active, blocked) || self.inbox.is_pending() {
            return Ok(());
        }
        if hold.cancel_token().reason().is_some() {
            drop(hold);
            // Also keeps a broken activity source from spinning.
            self.pause_and_look().await;
            return Ok(());
        }
        // What is tested is what is kept after the wait.
        let knobs = match self.hwd.knobs().await {
            Ok(knobs) => knobs,
            Err(e) => {
                drop(hold);
                self.hold_back_noting(self.hwd_blocked(&e)).await;
                return Ok(());
            }
        };
        self.note_seen(&knobs);
        let tuned = self.cores_due(&knobs);
        if tuned.is_empty() || self.step_back_offered(&knobs) {
            return Ok(());
        }
        self.recheck_co(hold, &knobs, &tuned).await
    }

    /// One sweep over the tuned cores, and what comes of how it ended.
    async fn recheck_co(
        &mut self,
        hold: IdleHold,
        knobs: &[KnobState],
        tuned: &[u32],
    ) -> Result<(), MachineCrashed> {
        // Errors logged before this are not the doing of the test. They are
        // looked at before the flag is set: taking them up may write to the
        // hardware, which the flag must not cover.
        match self.look_at_log().await {
            Look::Clean => {}
            Look::Errors => return Ok(()),
            Look::Unread => {
                drop(hold);
                if let Pause::Blocked(blocked) = self.log_unread() {
                    self.hold_back_noting(blocked).await;
                }
                return Ok(());
            }
        }
        let (steps, untestable) = self.recheck_steps(tuned);
        let mut steps = self.steps_left(steps, knobs);
        if self.real_hardware
            && let Some(session) = &mut self.session
        {
            let hold = &mut session.co_recheck_hold;
            hold.hold_to(&knob_values(knobs));
            steps.sort_by_key(|step| hold.place_of(&step.run));
        }
        // Stored before the first load, with the values that are loaded, so
        // that a crash during the test is told from one at any other time and
        // blamed on them. Without it no load starts.
        self.mark_recheck_running(knobs);
        if !self.save() {
            self.clear_recheck_mark();
            drop(hold);
            self.hold_back_noting(self.bench_blocked()).await;
            return Ok(());
        }
        self.publish(Stage::Testing, None);
        let token = hold.cancel_token();
        // A crash writes nothing: the flag stays as stored.
        // What was waiting to be told when the sweep began, which a refused
        // model could not be told, is not a reason to end it.
        let told = self
            .session
            .as_ref()
            .map(|s| s.pending_reasons.clone())
            .unwrap_or_default();
        let mut ended = self.sweep(&token, knobs, steps, &told).await?;
        drop(hold);
        // What the daemon logged beside an error is of the same sweep.
        if self.real_hardware && matches!(ended, Sweep::Unattributed(_)) {
            let _ = self.consultation_demanded(&told).await;
        }
        // What keeps failing is not tried on and on. A sweep cut by the user
        // or by a command says nothing about that.
        let mut cannot_run = untestable && matches!(ended, Sweep::Clean);
        // A limit that changed meanwhile made every core due again.
        let reopened = self.recheck_reopened();
        match &ended {
            Sweep::Cut(Pause::Blocked(_)) => {
                self.cut_sweeps = self.cut_sweeps.saturating_add(1);
                if self.cut_sweeps >= MAX_CUT_SWEEPS {
                    eprintln!("brain: the kept values could not be tested {MAX_CUT_SWEEPS} times");
                    self.cut_sweeps = 0;
                    cannot_run = true;
                    ended = Sweep::Unattributed(Vec::new());
                }
            }
            Sweep::Cut(_) => {}
            _ => self.cut_sweeps = 0,
        }

        // A core that could not be tested leaves the sweep unfinished.
        let (mut clear, mut reason) = match &ended {
            Sweep::Clean if untestable => (true, Some(ConsultReason::ErrorEvent)),
            Sweep::Clean | Sweep::Consulted => (true, None),
            Sweep::AllSteppedBack | Sweep::Unattributed(_) => {
                (true, Some(ConsultReason::ErrorEvent))
            }
            Sweep::SteppedBack | Sweep::Cut(_) => (false, None),
        };
        // With runs left, or one that cannot be made, it is not done. It is
        // tried again after a while, and that it cannot be run is told once.
        // So is each trouble: what comes back in every sweep is on record, and
        // the model hears of it when it is next asked.
        if self.real_hardware
            && !reopened
            && (cannot_run || matches!(ended, Sweep::Consulted | Sweep::Unattributed(_)))
            && let Some(session) = &mut self.session
        {
            clear = false;
            let hold = &mut session.co_recheck_hold;
            hold.since_ms = Some(self.clock.now_unix_ms());
            let news = match &ended {
                _ if cannot_run => hold.note_not_run(),
                _ => {
                    let mut troubles = match &ended {
                        Sweep::Unattributed(troubles) => troubles.clone(),
                        _ => Vec::new(),
                    };
                    let reasons = &mut session.pending_reasons;
                    let mut new = reasons.iter().filter(|r| !told.contains(r));
                    if new.clone().any(|r| *r == ConsultReason::Thermal) {
                        troubles.push(RetestTrouble::Overheated);
                    }
                    // Whatever else the daemon reports is always told.
                    let other = new.any(|r| *r != ConsultReason::Thermal);
                    let news = hold.note(&troubles) || other;
                    if !news {
                        reasons.retain(|r| told.contains(r));
                    }
                    news
                }
            };
            if !news {
                reason = None;
            }
        }
        if let Some(session) = &mut self.session {
            if clear && !reopened {
                session.finish_recheck();
            } else {
                session.clear_recheck_mark();
            }
            if let Some(reason) = reason {
                add_reason(&mut session.pending_reasons, reason);
            }
        }
        self.save();
        match ended {
            Sweep::Cut(Pause::UserReturned) => {
                // Also keeps a broken activity source from spinning.
                self.sleep(self.cfg.hwd_retry).await;
            }
            Sweep::Cut(Pause::Blocked(blocked)) => self.hold_back_noting(blocked).await,
            _ => {}
        }
        Ok(())
    }

    /// A wait that is a round of monitoring, which also notes the
    /// consultation the model asked for once its time has come.
    async fn hold_back_noting(&mut self, blocked: Blocked) {
        self.hold_back(blocked).await;
        self.note_scheduled();
    }

    /// Whether a step back is owed that can be taken now: it goes before the
    /// test. One of a knob that is not offered holds nothing up.
    pub(super) fn step_back_offered(&self, knobs: &[KnobState]) -> bool {
        self.session.as_ref().is_some_and(|s| {
            s.owed_step_backs
                .iter()
                .any(|owed| knobs.iter().any(|k| k.spec.id == owed.knob))
        })
    }

    /// The tuned cores of `knobs` that the due test is not through with.
    pub(super) fn cores_due(&self, knobs: &[KnobState]) -> Vec<u32> {
        let mut cores = tuned_cores(knobs);
        if let Some(session) = &self.session {
            cores.retain(|&core| {
                !session
                    .co_recheck_done
                    .iter()
                    .any(|id| co_core(id) == Some(core))
            });
        }
        cores
    }

    /// Whether a limit changed since the running test began.
    fn recheck_reopened(&self) -> bool {
        let session = self.session.as_ref();
        session.is_some_and(|s| s.co_recheck_reopened)
    }

    /// Ends the due test where nothing is left to test: every core is offered
    /// that is known to have been tuned, and each is at factory or was tested.
    fn end_empty_recheck(&mut self, knobs: &[KnobState]) {
        let offers_co = knobs.iter().any(|k| co_core(&k.spec.id).is_some());
        if self.real_hardware
            && offers_co
            && self.cores_due(knobs).is_empty()
            && let Some(session) = &mut self.session
            && session
                .co_away(|id| knobs.iter().any(|k| k.spec.id == *id))
                .is_empty()
        {
            session.finish_recheck();
            self.save();
        }
    }

    /// Stores what `knobs` say is kept of every tuned core, for the time when
    /// one of them is not offered. Not before the daemon's events were taken
    /// up: a crash is blamed on what the boot before was seen with.
    pub(super) fn note_seen(&mut self, knobs: &[KnobState]) {
        if !self.real_hardware || knobs.is_empty() {
            return;
        }
        let boot = self.bench.boot_id();
        let Some(session) = &mut self.session else {
            return;
        };
        let offered = |id: &KnobId| knobs.iter().any(|k| k.spec.id == *id);
        // A session of the previous version has only what is due.
        let mut seen = std::mem::take(&mut session.co_seen);
        for due in session
            .co_recheck_kept
            .iter()
            .chain(&session.co_recheck_absent)
        {
            if !seen.iter().any(|s| s.knob == due.knob) {
                seen.push(SeenCo {
                    knob: due.knob.clone(),
                    value: due.value,
                    boot: None,
                });
            }
        }
        seen.retain(|s| !offered(&s.knob));
        let tuned = tuned_changes(knobs);
        // One that is back at factory has nothing to be tested or blamed.
        if !session.co_recheck_running {
            session
                .co_recheck_kept
                .retain(|c| !offered(&c.knob) || tuned.iter().any(|t| t.knob == c.knob));
        }
        seen.extend(tuned.into_iter().map(|c| SeenCo {
            knob: c.knob,
            value: c.value,
            boot: boot.clone(),
        }));
        session.co_seen = seen;
        session.gain.follow(knobs);
        session.co_seen_boot = boot;
        self.seen_noted = true;
    }

    fn mark_recheck_running(&mut self, knobs: &[KnobState]) {
        let boot = self.bench.boot_id();
        if let Some(session) = &mut self.session {
            let mut loaded = tuned_changes(knobs);
            loaded.retain(|c| !session.co_recheck_done.contains(&c.knob));
            let absent = session.co_away(|id| knobs.iter().any(|k| k.spec.id == *id));
            session.mark_recheck_running(boot, loaded, absent);
        }
    }

    fn clear_recheck_mark(&mut self) {
        if let Some(session) = &mut self.session {
            session.clear_recheck_mark();
        }
    }

    /// The runs that test every kept curve-optimizer value on the candidate
    /// of a `trial` that raises a limit above what is kept, and whether they
    /// test each of them. None where the trial raises no limit or no value
    /// is off factory.
    pub(super) fn raise_retest(
        &self,
        trial: &PendingTrial,
        knobs: &[KnobState],
    ) -> (Vec<BenchRun>, bool) {
        let mut tried = knobs.to_vec();
        let mut raises = false;
        for state in &mut tried {
            if let Some(change) = trial.changes.iter().find(|c| c.knob == state.spec.id) {
                raises |= is_ceiling(&change.knob) && change.value > state.lkg;
                state.lkg = change.value;
            }
        }
        let tuned = tuned_cores(&tried);
        if !raises || tuned.is_empty() {
            return (Vec::new(), false);
        }
        let (steps, untestable) = self.recheck_steps(&tuned);
        // A value that is stored for a knob that is not offered, or that the
        // hardware does not hold, is not among what these runs test.
        let hidden = self.session.as_ref().is_some_and(|s| {
            let stored = s.co_recheck_kept.iter().map(|c| &c.knob);
            let mut known = stored.chain(s.co_seen.iter().map(|seen| &seen.knob));
            known.any(|id| !knobs.iter().any(|k| k.spec.id == *id))
        });
        let whole = !untestable && !hidden && on_hardware(knobs);
        (steps.into_iter().map(|step| step.run).collect(), whole)
    }

    /// The runs of a sweep over `tuned`, and whether a core had to be left
    /// out because no logical CPU of it is known.
    fn recheck_steps(&self, tuned: &[u32]) -> (Vec<Step>, bool) {
        // On real hardware each is made up of pieces that fit in the shorter
        // pauses of the user.
        let whole = self.cfg.co_recheck;
        let piece = match self.real_hardware {
            true => self.cfg.baseline,
            false => whole,
        };
        let step = |core, kind, cpu| {
            pieces(whole, piece).map(move |duration| Step {
                core,
                run: BenchRun {
                    phase_id: PHASE_ID.to_owned(),
                    kind,
                    cpu,
                    period_ms: None,
                    duration,
                    sampling: Duration::from_secs(Sampling::default().interval_s.into()),
                    metrics: Vec::new(),
                    load: true,
                },
            })
        };
        let mut steps = Vec::new();
        let mut untestable = false;
        for &core in tuned {
            let Some(cpu) = first_cpu(&self.cores, core) else {
                eprintln!("brain: there is no core {core} to test again");
                untestable = true;
                continue;
            };
            steps.extend(step(Some(core), PatternKind::CpuSingleCoreLight, Some(cpu)));
        }
        steps.extend(step(None, PatternKind::CpuAllCoreHeavy, None));
        (steps, untestable)
    }

    /// Those of `steps` that no earlier pause finished for what is kept in
    /// `knobs`. What it finished for anything else counts no more.
    fn steps_left(&mut self, steps: Vec<Step>, knobs: &[KnobState]) -> Vec<Step> {
        let boot = self.bench.boot_id();
        let Some(session) = self.session.as_mut().filter(|_| self.real_hardware) else {
            return steps;
        };
        let state = knob_values(knobs);
        let done = &mut session.co_recheck_runs;
        done.hold_to(boot.as_deref(), &state);
        done.left_of(steps, |step| &step.run)
    }

    /// Stores that `step` was finished without an error. In a boot that cannot
    /// be told it counts for this sweep only.
    fn keep_step(&mut self, step: &Step, iterations_per_s: f64) {
        if let Some(session) = &mut self.session
            && session.co_recheck_runs.boot.is_some()
        {
            session.co_recheck_runs.add(&step.run, iterations_per_s);
            session.co_recheck_hold.load_works(&step.run);
            let finished = session.co_recheck_runs.runs.len();
            session.co_recheck_hold.note_finished(finished);
            self.cut_sweeps = 0;
            self.save();
        }
    }

    /// Runs `steps` in turn on what is kept, as it was read into `before`.
    async fn sweep(
        &mut self,
        token: &CancelToken,
        before: &[KnobState],
        steps: Vec<Step>,
        told: &[ConsultReason],
    ) -> Result<Sweep, MachineCrashed> {
        for step in steps {
            if let Some(cut) = self.cut_before_run(token, before).await {
                return Ok(Sweep::Cut(cut));
            }
            let of = LoadOf::Retest;
            let iterations_per_s = match self.run_step(token, before, &step, told, of).await? {
                Ok(window) => window.iterations_per_s,
                Err(ended) => return Ok(ended),
            };
            // It counts for the values that are still kept after it.
            if self.real_hardware {
                if let Some(cut) = self.cut_by_change(before).await {
                    return Ok(Sweep::Cut(cut));
                }
                self.end_load();
                self.keep_step(&step, iterations_per_s);
            }
        }
        // Every run is done: only what is kept can still speak against them.
        if let Some(cut) = self.cut_by_change(before).await {
            return Ok(Sweep::Cut(cut));
        }
        Ok(self.look_after_the_runs(before, None).await)
    }

    /// The `runs` that measure what the kept values gain, on what is kept:
    /// `core` is the one of a single-core run. An error in them is taken up
    /// like one of the re-test, and told like one found while nothing was
    /// tested. Their windows are none of a test.
    pub(super) async fn kept_runs(
        &mut self,
        token: &CancelToken,
        before: &[KnobState],
        core: u32,
        runs: Vec<(Part, BenchRun)>,
    ) -> Result<Result<Vec<(Part, WindowSummary)>, KeptEnd>, MachineCrashed> {
        let mut windows = Vec::new();
        let mut ended = None;
        for (part, run) in runs {
            if let Some(cut) = self.cut_before_run(token, before).await {
                ended = Some(Sweep::Cut(cut));
                break;
            }
            let core = run.cpu.map(|_| core);
            let step = Step { core, run };
            match self
                .run_step(token, before, &step, &[], LoadOf::Gain)
                .await?
            {
                Ok(window) => windows.push((part, window)),
                Err(end) => {
                    ended = Some(end);
                    break;
                }
            }
            if let Some(cut) = self.cut_by_change(before).await {
                ended = Some(Sweep::Cut(cut));
                break;
            }
            self.end_load();
        }
        let ended = match ended {
            Some(ended) => ended,
            None => {
                let last = windows.last().map(|(_, window)| window.clone());
                self.look_after_the_runs(before, last).await
            }
        };
        let (end, reason) = match ended {
            Sweep::Clean => return Ok(Ok(windows)),
            Sweep::Cut(Pause::Nothing | Pause::UserReturned) => (KeptEnd::Cut, None),
            Sweep::Cut(Pause::Blocked(_)) | Sweep::Consulted => (KeptEnd::Failed, None),
            Sweep::SteppedBack => (KeptEnd::Error, Some(ConsultReason::Monitoring)),
            Sweep::AllSteppedBack | Sweep::Unattributed(_) => {
                (KeptEnd::Error, Some(ConsultReason::ErrorEvent))
            }
        };
        if let (Some(reason), Some(session)) = (reason, &mut self.session) {
            add_reason(&mut session.pending_reasons, reason);
        }
        Ok(Err(end))
    }

    /// Reads the log once more over the whole sweep, so that errors between
    /// the runs count too. Without a reading the sweep is not clean. `last` is
    /// the last window where it is not on record.
    async fn look_after_the_runs(
        &mut self,
        before: &[KnobState],
        last: Option<WindowSummary>,
    ) -> Sweep {
        let Some(since) = self.session.as_ref().map(|s| s.last_check_ms) else {
            return Sweep::Cut(Pause::Nothing);
        };
        let began = self.clock.now_unix_ms();
        let read = self.bench.errors_since(since);
        let errors = match self.inbox.unless_command(read).await {
            None => return Sweep::Cut(Pause::Nothing),
            Some(Ok(errors)) => errors,
            Some(Err(e)) => {
                eprintln!("brain: cannot look for hardware errors: {e}");
                return Sweep::Cut(self.log_unread());
            }
        };
        if errors.is_empty() {
            self.checked_log(began, &errors);
            return Sweep::Clean;
        }
        if let Some(mut window) = last {
            window.phase_id = PHASE_ID.to_owned();
            window.kernel_errors = briefs(&errors);
            self.record_window(&window);
        } else if self.real_hardware
            && let Err(e) = self.store.add_to_last_window(PHASE_ID, &briefs(&errors))
        {
            eprintln!("brain: cannot record the errors after a run: {e}");
        }
        self.take_up_run_errors(&errors, None, before, began).await
    }

    /// Why the sweep may not go on with the kept values, if it may not: a
    /// candidate is on the hardware, or what is kept is not what was tested.
    async fn cut_by_change(&mut self, before: &[KnobState]) -> Option<Pause> {
        match self.kept_as_tested(before).await {
            Ok(true) => None,
            Ok(false) => {
                let changed = HwdError::Api(ApiError::StateChanged);
                Some(Pause::Blocked(self.hwd_blocked(&changed)))
            }
            Err(e) => Some(Pause::Blocked(self.hwd_blocked(&e))),
        }
    }

    /// Why the next run may not begin, if it may not.
    async fn cut_before_run(&mut self, token: &CancelToken, before: &[KnobState]) -> Option<Pause> {
        if let Some(cut) = self.cut_by_change(before).await {
            return Some(cut);
        }
        if token.reason() == Some(Interrupt::UserReturned) {
            return Some(Pause::UserReturned);
        }
        self.inbox.is_pending().then_some(Pause::Nothing)
    }

    /// One run of a sweep, and what it showed. `Err` ends the sweep.
    async fn run_step(
        &mut self,
        token: &CancelToken,
        before: &[KnobState],
        step: &Step,
        told: &[ConsultReason],
        of: LoadOf,
    ) -> Result<Result<WindowSummary, Sweep>, MachineCrashed> {
        let retest = of == LoadOf::Retest;
        let Some(marked) = self.begin_load(&step.run, of) else {
            return Ok(Err(Sweep::Cut(Pause::Blocked(self.bench_blocked()))));
        };
        // The bench reads the log during the run, so after this.
        let began = self.clock.now_unix_ms();
        let result = self
            .inbox
            .during_run(token, self.bench.run(marked, token.clone()))
            .await;
        let interrupted = result.as_ref().ok().and_then(|seen| seen.interrupted);
        // Nothing is written: the daemon sees the crash at the next boot.
        if interrupted == Some(Interrupt::Crashed) {
            return Err(MachineCrashed);
        }
        // One that nothing cut may have ended the daemon, also if it failed.
        match interrupted {
            None => self.load_is_over(),
            Some(_) => self.end_load(),
        }
        let seen = match result {
            Ok(seen) => seen,
            // Says nothing about the values.
            Err(e) => {
                eprintln!("brain: test run failed: {e}");
                if self.real_hardware
                    && retest
                    && let Some(session) = &mut self.session
                {
                    session
                        .co_recheck_hold
                        .load_failed(step.run.kind, step.run.cpu);
                }
                return Ok(Err(Sweep::Cut(Pause::Blocked(self.bench_blocked()))));
            }
        };
        // An error seen during the run counts whatever cut the run short.
        if seen.shows_error() {
            let fault = seen.load_fault();
            let wrong = fault
                .as_ref()
                .map(|fault| (fault.outcome, self.faulty_cores(step, fault)));
            // Lines logged since the sweep began, which the mark that follows
            // the errors of this run must not skip.
            let errors = self.logged_with(&seen.kernel_errors).await;
            let mut window = seen.window.clone();
            window.phase_id = PHASE_ID.to_owned();
            if self.real_hardware {
                window.kernel_errors = briefs(&errors);
            }
            self.record_window(&window);
            let ended = self
                .take_up_run_errors(&errors, wrong.as_ref(), before, began)
                .await;
            return Ok(Err(match (ended, wrong) {
                // Also where it is not known which core made it.
                (Sweep::Unattributed(mut troubles), Some((outcome, cores))) => {
                    let on = |core| match outcome {
                        TrialOutcome::LoadCrashed => RetestTrouble::LoadCrashed { core },
                        _ => RetestTrouble::ComputeMismatch { core },
                    };
                    match cores.is_empty() {
                        true => troubles.push(on(None)),
                        false => {
                            let cores = cores.iter().map(|&core| usize::try_from(core).ok());
                            troubles.extend(cores.map(on));
                        }
                    }
                    Sweep::Unattributed(troubles)
                }
                (ended, _) => ended,
            }));
        }
        match interrupted {
            Some(Interrupt::UserReturned) => return Ok(Err(Sweep::Cut(Pause::UserReturned))),
            Some(_) => return Ok(Err(Sweep::Cut(Pause::Nothing))),
            None => {}
        }
        if self.inbox.is_pending() {
            return Ok(Err(Sweep::Cut(Pause::Nothing)));
        }
        if retest {
            self.record_window(&seen.window);
        }
        // A computer that overheats on every sweep must not go back and forth
        // between sweeps and consultations.
        Ok(
            match self.consultation_demanded(told).await || retest && self.voided() {
                true => Err(Sweep::Consulted),
                false => Ok(seen.window),
            },
        )
    }

    /// Whether the finished runs were voided since the sweep began: the runs
    /// it left out are to be made again. After a changed limit the test is due
    /// anew however the sweep ends.
    fn voided(&self) -> bool {
        self.real_hardware
            && !self.recheck_reopened()
            && self.bench.boot_id().is_some()
            && self
                .session
                .as_ref()
                .is_some_and(|s| s.co_recheck_runs.boot.is_none())
    }

    /// The cores that computed wrongly in a run or crashed its load: those the
    /// logical CPUs it names belong to. Without any it is the one core that
    /// was tested, if it was one.
    fn faulty_cores(&self, step: &Step, fault: &LoadFault) -> Vec<u32> {
        let cores: BTreeSet<u32> = fault
            .cpus
            .iter()
            .filter_map(|cpu| self.cores.iter().position(|c| c.logical_cpus.contains(cpu)))
            .filter_map(|core| u32::try_from(core).ok())
            .collect();
        match step.core {
            Some(core) if cores.is_empty() => vec![core],
            _ => cores.into_iter().collect(),
        }
    }

    /// `seen` together with what the log holds since the last look.
    async fn logged_with(&mut self, seen: &[KernelError]) -> Vec<KernelError> {
        let mut all = seen.to_vec();
        let Some(since) = self.session.as_ref().map(|s| s.last_check_ms) else {
            return all;
        };
        let read = self.bench.errors_since(since);
        if let Some(Ok(logged)) = self.inbox.unless_command(read).await {
            for error in logged {
                if !all.contains(&error) {
                    all.push(error);
                }
            }
        }
        all
    }

    /// Takes up what a run, or the log after the runs, showed. A machine
    /// check is blamed on the kept value of its core, what the load showed on
    /// that of each core in `wrong`, and each is owed one step back however
    /// many times it was seen. The values are those read before the runs,
    /// which the check before each run confirmed: a daemon that cannot be
    /// asked now loses nothing, and no error is blamed on a value stepped back
    /// for it. Where the load failed and neither names a core with a kept
    /// value, any of those that were on may be why, and each is owed a step.
    /// What no kept value can be blamed for ends the test.
    async fn take_up_run_errors(
        &mut self,
        errors: &[KernelError],
        wrong: Option<&(TrialOutcome, Vec<u32>)>,
        before: &[KnobState],
        began_ms: u64,
    ) -> Sweep {
        let owed_before = self.owed_step_backs();
        self.void_progress();
        if !errors.is_empty() {
            self.take_up_errors(began_ms, errors, Some(before)).await;
        }
        if let Some((outcome, cores)) = wrong {
            for &core in cores {
                self.owe_faulty(core, *outcome, before);
            }
        }
        if self.owed_step_backs() > owed_before {
            return Sweep::SteppedBack;
        }
        if let Some((outcome, cores)) = wrong {
            let logged = self.cores_named(errors);
            let mut named = logged.iter().filter_map(|&core| u32::try_from(core).ok());
            let tuned = tuned_cores(before);
            if !named.any(|core| tuned.contains(&core))
                && !cores.iter().any(|core| tuned.contains(core))
            {
                for kept in tuned_changes(before) {
                    self.owe_step_back(&kept.knob, kept.value, *outcome);
                }
                if self.owed_step_backs() > owed_before {
                    return Sweep::AllSteppedBack;
                }
            }
        }
        let logged = errors.iter().map(|e| RetestTrouble::Logged {
            kind: e.kind.clone(),
            core: e
                .cpu
                .and_then(|cpu| self.cpus_to_cores(&[cpu]).first().copied()),
        });
        Sweep::Unattributed(logged.collect())
    }

    /// Records the kept value of `core` as one that failed with `outcome` and
    /// owes its step back, unless it is owed already.
    fn owe_faulty(&mut self, core: u32, outcome: TrialOutcome, before: &[KnobState]) {
        let name = format!("cpu.co.core{core}");
        if let Some(knob) = before.iter().find(|k| k.spec.id.as_str() == name) {
            self.owe_kept_value(knob, outcome);
        }
    }

    pub(super) fn owed_step_backs(&self) -> usize {
        self.session.as_ref().map_or(0, |s| s.owed_step_backs.len())
    }

    /// What follows a log that could not be read.
    fn log_unread(&mut self) -> Pause {
        if self.inbox.is_pending() {
            Pause::Nothing
        } else {
            Pause::Blocked(self.bench_blocked())
        }
    }

    /// Takes up what the daemon logged during the run. `true` if that
    /// leaves a reason to consult the model that was not there when the sweep
    /// began (`told`), which is not something to run another sweep over.
    async fn consultation_demanded(&mut self, told: &[ConsultReason]) -> bool {
        let Some(since) = self.session.as_ref().and_then(|s| s.last_event_seq) else {
            return false;
        };
        let events = match self.heard_since(since).await {
            Ok(events) => events,
            // The check before the next run finds a daemon that is gone.
            Err(e) => {
                eprintln!("brain: {e}");
                return false;
            }
        };
        let _ = self.take_events(&events, false).await;
        self.session
            .as_ref()
            .is_some_and(|s| s.pending_reasons.iter().any(|r| !told.contains(r)))
    }

    /// Whether no candidate is on the hardware and the kept values are those
    /// of `before`, with the tuned ones on the hardware.
    async fn kept_as_tested(&mut self, before: &[KnobState]) -> Result<bool, HwdError> {
        let status = self.hwd.status().await?;
        // One that was killed and is back may have ended in the load. That of
        // the previous version only logs it.
        let killed = self.daemon_was_killed(&status) || !self.no_crash.is_empty();
        if status.candidate_active || killed {
            return Ok(false);
        }
        let now = self.hwd.knobs().await?;
        Ok(kept_values(before) == kept_values(&now) && on_hardware(&now))
    }
}

/// `errors` as a window shows them.
fn briefs(errors: &[KernelError]) -> Vec<KernelErrorBrief> {
    let brief = |e: &KernelError| KernelErrorBrief {
        kind: e.kind.clone(),
        cpu: e.cpu,
    };
    errors.iter().map(brief).collect()
}

/// `whole` in pieces of `piece`, the last one shorter where it does not divide.
fn pieces(whole: Duration, piece: Duration) -> impl Iterator<Item = Duration> {
    let piece = if piece.is_zero() { whole } else { piece };
    let mut left = whole;
    std::iter::from_fn(move || {
        let next = piece.min(left);
        left -= next;
        (!next.is_zero()).then_some(next)
    })
}

/// The number of the core a curve-optimizer knob belongs to, if it is one of
/// the per-core knobs.
fn co_core(id: &KnobId) -> Option<u32> {
    id.as_str().strip_prefix("cpu.co.core")?.parse().ok()
}

/// The per-core knobs whose kept value is beyond factory, with their cores.
fn tuned_knobs(knobs: &[KnobState]) -> impl Iterator<Item = (u32, &KnobState)> {
    knobs
        .iter()
        .filter(|k| moved_away(&k.spec, k.factory, k.lkg))
        .filter_map(|k| Some((co_core(&k.spec.id)?, k)))
}

/// The cores whose kept value is beyond factory, by number.
fn tuned_cores(knobs: &[KnobState]) -> Vec<u32> {
    let mut cores: Vec<u32> = tuned_knobs(knobs).map(|(core, _)| core).collect();
    cores.sort_unstable();
    cores
}

/// The kept values beyond factory, as a test of them loads them.
pub(super) fn tuned_changes(knobs: &[KnobState]) -> Vec<KnobChange> {
    tuned_knobs(knobs)
        .map(|(_, k)| KnobChange {
            knob: k.spec.id.clone(),
            value: k.lkg,
        })
        .collect()
}

/// Brings `kept` in line with `knobs`, which say what is kept now. What it
/// holds of a knob that is not among them stays.
pub(super) fn note_kept_co(kept: &mut Vec<KnobChange>, knobs: &[KnobState]) {
    kept.retain(|c| !knobs.iter().any(|k| k.spec.id == c.knob));
    kept.extend(tuned_changes(knobs));
}

/// The kept value of every curve-optimizer knob.
fn kept_values(knobs: &[KnobState]) -> BTreeMap<&str, i32> {
    knobs
        .iter()
        .filter(|k| k.spec.id.as_str().starts_with("cpu.co."))
        .map(|k| (k.spec.id.as_str(), k.lkg))
        .collect()
}

/// Whether every kept curve-optimizer value beyond factory is on the hardware.
fn on_hardware(knobs: &[KnobState]) -> bool {
    knobs
        .iter()
        .filter(|k| k.spec.id.as_str().starts_with("cpu.co."))
        .all(|k| !moved_away(&k.spec, k.factory, k.lkg) || k.current == k.lkg)
}

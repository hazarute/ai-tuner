//! A trial in normal use passes only with use to judge it by: the runs are
//! the computer watched as it is, and an unused computer says nothing about a
//! value. A trial that did not get enough use goes on with its candidate on
//! the hardware for a while, and is then put off, not failed.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use aituner_ai::{CONSULT_MINUTES, ConsultReason, NotRunReason, TrialOutcome};
use aituner_schema::{KnobChange, KnobId, KnobState, PatternKind, Stage, TestMode, WaitReason};

use super::plan::IdleWait;
use super::slot::Start;
use super::trial::lowered_since_decided;
use super::trial::{Attempt, loads_every_tuned_core};
use super::usage::Counted;
use super::{Executor, MachineCrashed, is_limit_trial};
use crate::bench::{BenchRun, CancelToken};
use crate::idle_gate::IdleGate;
use crate::pace::USE_TABLE;
use crate::store::{
    PendingTrial, lacking_cores_of, lacking_of, lacking_whole_for, lacking_whole_of,
};

const MINUTE_MS: u64 = 60_000;

/// What use a trial needs before it may pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UseNeed {
    pub(super) cores: Vec<u32>,
    pub(super) whole: bool,
    pub(super) ms: u64,
}

fn need_of(
    changes: &[KnobChange],
    lacking_cores: Option<&[u32]>,
    lacking_whole: Option<bool>,
    per_core: bool,
    ms: u64,
) -> UseNeed {
    if !per_core {
        return UseNeed {
            cores: Vec::new(),
            whole: true,
            ms,
        };
    }
    let cores = lacking_cores_of(changes, lacking_cores);
    let whole = lacking_whole_for(changes, lacking_cores, lacking_whole) || cores.is_empty();
    UseNeed { cores, whole, ms }
}

/// How long the request to keep the computer awake for a test the user asked
/// for may go unanswered before the test is run without the lock.
const AWAKE_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// Busy time a trial of `runs` needs: its share of its own minutes, and at
/// least the least the table sets.
fn needed_ms(runs: &[BenchRun]) -> u64 {
    let total: u64 = runs
        .iter()
        .map(|run| u64::try_from(run.duration.as_millis()).unwrap_or(u64::MAX))
        .fold(0, u64::saturating_add);
    let share = total.saturating_mul(u64::from(USE_TABLE.trial_busy_share_percent)) / 100;
    share.max(u64::from(USE_TABLE.trial_min_busy_minutes) * MINUTE_MS)
}

/// Whether an idle test may run for `trial` based on its remaining need.
/// Only trials whose remaining need is Curve Optimizer cores qualify.
fn idle_eligible_for(trial: &PendingTrial) -> bool {
    !lacking_whole_of(trial) && !lacking_of(trial).is_empty()
}

/// Whether a deferred trial should restart as an idle test rather than by use
/// or `test-now`. Use or `test-now` that is already ready wins.
fn idle_test_wanted(idle_ready: bool, use_ready: bool, test_now: bool) -> bool {
    idle_ready && !use_ready && !test_now
}

/// Whether a deferred trial's use requirement is satisfied.
fn use_ready(
    cores: &[u32],
    whole: bool,
    per_core: bool,
    whole_ms: u64,
    core_ms: impl Fn(u32) -> u64,
) -> bool {
    let need_ms = u64::from(USE_TABLE.busy_minutes_needed) * MINUTE_MS;
    if per_core && !cores.is_empty() {
        let cores_ok = cores.iter().all(|&core| core_ms(core) >= need_ms);
        let whole_ok = !whole || whole_ms >= need_ms;
        cores_ok && whole_ok
    } else {
        whole_ms >= need_ms
    }
}

impl Executor {
    /// Whether the trial whose `runs` were made is to be judged by the use
    /// there was: in normal use, where use can be told, and unless the work
    /// is on the GPU, which the use of the CPU says nothing about. Runs that
    /// put a working load on the computer are evidence of their own: runs
    /// that did none, as the watching of an unused computer, are not.
    pub(super) fn trial_needs_use(&self, runs: &[BenchRun]) -> bool {
        let worked = runs
            .iter()
            .any(|run| run.load && run.kind != PatternKind::Idle);
        self.session
            .as_ref()
            .is_some_and(|s| s.test_mode == TestMode::NormalUse)
            && !worked
            && !self.use_meter.unreadable()
            && !self.only_gpu_knobs()
    }

    /// The use that `trial` needs over `runs`.
    pub(super) fn use_need(
        &self,
        trial: &crate::store::PendingTrial,
        runs: &[BenchRun],
    ) -> UseNeed {
        need_of(
            &trial.changes,
            trial.lacking_cores.as_deref(),
            trial.lacking_whole,
            self.use_meter.per_core_measurable(),
            needed_ms(runs),
        )
    }

    /// Whether there was use enough since `before` for `need`.
    /// A source that cannot be read any more cannot say there was none.
    pub(super) fn used_enough(&self, need: &UseNeed, before: &Counted) -> bool {
        if self.use_meter.unreadable() {
            return true;
        }
        let counted = self.use_meter.counted();
        let whole_ok = !need.whole || counted.busy_ms_since(before) >= need.ms;
        let cores_ok = need
            .cores
            .iter()
            .all(|&core| counted.core_busy_ms_since(before, core) >= need.ms);
        whole_ok && cores_ok
    }

    /// The cores in `need` that still lack enough use since `before`; `None`
    /// when per-core use cannot be told for this attempt.
    pub(super) fn cores_lacking_use(&self, need: &UseNeed, before: &Counted) -> Option<Vec<u32>> {
        if !self.use_meter.per_core_measurable() {
            return None;
        }
        let counted = self.use_meter.counted();
        Some(
            need.cores
                .iter()
                .copied()
                .filter(|&core| counted.core_busy_ms_since(before, core) < need.ms)
                .collect(),
        )
    }

    /// Whether whole-computer use is still owed for `need`; `None` when
    /// per-core use cannot be told for this attempt.
    pub(super) fn whole_lacking_use(&self, need: &UseNeed, before: &Counted) -> Option<bool> {
        if !self.use_meter.per_core_measurable() {
            return None;
        }
        let counted = self.use_meter.counted();
        Some(need.whole && counted.busy_ms_since(before) < need.ms)
    }

    /// How long one round of the wait for use lasts.
    fn look_slice(&self) -> Duration {
        let (min, max) = CONSULT_MINUTES;
        let asked = self.asked_minutes().unwrap_or(min).clamp(min, max);
        Duration::from_secs(u64::from(asked) * 60)
            .min(self.cfg.monitor_interval)
            .max(Duration::from_secs(60))
    }

    /// Goes on watching the computer on the candidate until the use is there
    /// or the time that is set has gone by, or the user asks to test now.
    /// `true`: the candidate was judged well, by use or by the loads, and
    /// nothing else speaks against it. `false`: the trial is over (failed,
    /// put off, given way to a command) and dealt with.
    pub(super) async fn wait_for_use(
        &mut self,
        on: Attempt<'_>,
        runs: &[BenchRun],
        before: &Counted,
        reached: &mut Option<i32>,
    ) -> Result<bool, MachineCrashed> {
        self.extending = true;
        self.publish(Stage::Waiting, Some(WaitReason::TrialNeedsUse));
        let done = self.watch_for_use(on, runs, before, reached).await;
        self.extending = false;
        if matches!(done, Ok(true)) {
            self.publish(Stage::Testing, None);
        }
        done
    }

    async fn watch_for_use(
        &mut self,
        on: Attempt<'_>,
        runs: &[BenchRun],
        before: &Counted,
        reached: &mut Option<i32>,
    ) -> Result<bool, MachineCrashed> {
        let Some(first) = runs.first() else {
            return Ok(true);
        };
        // The wait is cut into the rounds of looking: at the end of each the
        // kernel log, the daemon's events and the use are taken up, within the
        // time the model asked for and never later than a monitoring interval.
        let slice = self.look_slice();
        let limit = Duration::from_secs(u64::from(USE_TABLE.trial_use_wait_minutes) * 60);
        let watch = BenchRun {
            kind: PatternKind::Idle,
            cpu: None,
            period_ms: None,
            load: false,
            ..first.clone()
        };
        let mut waited = Duration::ZERO;
        loop {
            let need = self.use_need(on.trial, runs);
            if self.used_enough(&need, before) {
                return Ok(true);
            }
            if self.inbox.take_test_now() {
                return self.test_on_loads(on, reached).await;
            }
            if waited >= limit {
                let lacking_cores = self.cores_lacking_use(&need, before);
                let lacking_whole = self.whole_lacking_use(&need, before);
                self.defer_trial(on, lacking_cores, lacking_whole);
                return Ok(false);
            }
            if self.inbox.is_pending() {
                self.give_way(on).await;
                return Ok(false);
            }
            let run = BenchRun {
                duration: slice.min(limit - waited),
                ..watch.clone()
            };
            waited += run.duration;
            if !self
                .run_pattern(on, &run, &CancelToken::new(), reached, true)
                .await?
                .is_some()
            {
                return Ok(false);
            }
            if !self.clear_of_errors(on).await {
                return Ok(false);
            }
        }
    }

    /// Runs the verified loads of the phase on the candidate that is on the
    /// hardware, now: the user asked, and is at the computer. What the loads
    /// show is what the candidate is judged by, not the use there was.
    async fn test_on_loads(
        &mut self,
        on: Attempt<'_>,
        reached: &mut Option<i32>,
    ) -> Result<bool, MachineCrashed> {
        self.test_now = true;
        self.extending = false;
        self.publish(Stage::Testing, None);
        let _awake = self.keep_awake_for_test().await;
        let loads = self.phase_runs(&on.trial.changes, on.knobs);
        if loads.is_empty() {
            // What would not be tested may not pass.
            eprintln!("brain: the plan has no test for these changes");
            self.break_trial(ConsultReason::ErrorEvent, NotRunReason::NoTest);
            return Ok(false);
        }
        if !loads_every_tuned_core(&on.trial.changes, &loads, &self.cores) {
            // A core the brain has no place for got no load: nothing was
            // learnt about its value, and it is not kept.
            eprintln!("brain: no load of the test is on a core these changes tune");
            self.record_trials(&on.trial.changes, TrialOutcome::Untested);
            if self.real_hardware {
                self.tell_untried(on.trial, NotRunReason::NoTest, false);
            }
            self.leave_untried();
            return Ok(false);
        }
        self.note_core_loads(&loads, &on.trial.changes);
        for run in &loads {
            if self.inbox.is_pending() {
                self.give_way(on).await;
                return Ok(false);
            }
            if !self
                .run_pattern(on, run, &CancelToken::new(), reached, false)
                .await?
                .is_some()
            {
                return Ok(false);
            }
        }
        Ok(self.clear_of_errors(on).await)
    }

    /// Keeps the computer awake for the loads of a test the user asked for,
    /// where there is a way to. It does not wait for the user to be away.
    pub(super) async fn keep_awake_for_test(&mut self) -> Option<Box<dyn Send>> {
        let gate = self.gate.clone()?;
        self.lock_given_up = false;
        // Not given up for a command, which would leave the loads to a
        // computer that may go to sleep; only a stop, a closed channel (the
        // end of the brain) or the time that is set take the request away.
        // Without the lock the test runs as where there is no idle gate.
        let request = tokio::time::timeout(
            AWAKE_LOCK_TIMEOUT,
            gate.keep_awake("testing a candidate now"),
        );
        tokio::select! {
            biased;
            () = self.inbox.until_stop() => None,
            answer = request => match answer {
                Ok(Ok(awake)) => Some(awake),
                Ok(Err(e)) => {
                    eprintln!("brain: cannot keep the computer awake: {e}");
                    self.lock_given_up_and_told();
                    None
                }
                Err(_) => {
                    eprintln!("brain: the request to keep the computer awake got no answer");
                    self.lock_given_up_and_told();
                    None
                }
            },
        }
    }

    /// The test goes on without the computer being kept awake: the status
    /// says so, for as long as the test is not over.
    fn lock_given_up_and_told(&mut self) {
        self.lock_given_up = true;
        self.publish(Stage::Testing, None);
    }

    /// Notes that the user asked to test now. What is held may be tried again,
    /// also where no trial waits to be tested.
    pub(super) fn note_test_now(&mut self) {
        let stopped = self.session.as_ref().is_none_or(|s| s.user_stopped);
        if stopped {
            return;
        }
        self.release_loads();
        self.end_pauses();
        // The re-test runs whenever the user is away, so only they can say
        // that it is not to wait: seeing them come back says nothing.
        if let Some(session) = &mut self.session {
            session.co_recheck_hold.since_ms = None;
        }
        if self.deferred_waits() || self.limit_trial_waits() {
            self.test_now = true;
            // The speed at factory is measured anew for it.
            self.go_reference = None;
        }
    }

    /// Whether the trial that was put off is to be tested now whether or not
    /// the model can be asked.
    pub(super) fn test_now_goes_on(&self) -> bool {
        self.test_now && self.deferred_waits() && self.deferred_missing.is_empty()
    }

    /// The Curve Optimizer cores that the deferred trial still owes use on,
    /// when per-core use is measurable; empty otherwise.
    pub(super) fn deferred_use_cores(&self) -> Vec<u32> {
        if !self.use_meter.per_core_measurable() {
            return Vec::new();
        }
        self.session
            .as_ref()
            .and_then(|s| s.deferred_trial.as_ref())
            .map(lacking_of)
            .unwrap_or_default()
    }

    /// Whether the deferred trial still owes whole-computer use.
    pub(super) fn deferred_use_whole(&self) -> bool {
        self.session
            .as_ref()
            .and_then(|s| s.deferred_trial.as_ref())
            .is_some_and(lacking_whole_of)
    }

    /// Whether the deferred trial still has lacking Curve Optimizer cores.
    pub(super) fn deferred_has_co_cores(&self) -> bool {
        self.session
            .as_ref()
            .and_then(|s| s.deferred_trial.as_ref())
            .is_some_and(|t| !lacking_of(t).is_empty())
    }

    /// Whether the deferred trial has gathered enough use to restart.
    pub(super) fn deferred_use_ready(&self) -> bool {
        self.deferred_waits()
            && use_ready(
                &self.deferred_use_cores(),
                self.deferred_use_whole(),
                self.use_meter.per_core_measurable(),
                self.use_meter.busy_ms(),
                |core| self.use_meter.core_busy_ms(core),
            )
    }

    /// Whether a deferred trial is allowed to restart on its own right now
    /// (a plan exists, no consultation reason takes priority, every knob of the
    /// trial is offered and no pause after its last tests is left).
    pub(super) fn deferred_restart_allowed(&self) -> bool {
        self.deferred_missing.is_empty()
            && self.session.as_ref().is_some_and(|s| {
                let trial = s.deferred_trial.as_ref();
                let paused = trial.is_some_and(|t| !self.trial_pause(&t.changes).is_zero());
                s.plan.is_some() && s.pending_reasons.is_empty() && !paused
            })
    }

    /// Whether a deferred trial will actually restart on its own right now.
    pub(super) fn deferred_will_restart(&self) -> bool {
        self.deferred_restart_allowed() && self.deferred_ready()
    }

    /// The idle gate that may end a wait: for a limit trial that waits for
    /// the computer to be idle, for a deferred idle test or for the
    /// measurement of what the kept values gain.
    pub(super) fn idle_wake_gate(&self) -> Option<Arc<IdleGate>> {
        let gain = || self.gain_due().then(|| self.gate.clone()).flatten();
        self.limit_wake_gate()
            .or_else(|| self.deferred_wake_gate())
            .or_else(gain)
    }

    pub(super) fn limit_wake_gate(&self) -> Option<Arc<IdleGate>> {
        (self.waiting_start() == Some(Start::WaitsForIdle))
            .then(|| self.gate.clone())
            .flatten()
    }

    /// The idle gate of a deferred idle test, when restarting a deferred
    /// trial is currently allowed.
    fn deferred_wake_gate(&self) -> Option<Arc<IdleGate>> {
        (self.deferred_restart_allowed() && self.deferred_idle_candidate())
            .then(|| self.gate.clone())
            .flatten()
    }

    /// Whether `trial` qualifies for automatic idle testing on this computer
    /// (idle gate exists, per-core use is measurable, and the trial's remaining
    /// need is only Curve Optimizer cores).
    fn idle_test_eligible(&self, trial: &PendingTrial) -> bool {
        self.gate.is_some() && self.use_meter.per_core_measurable() && idle_eligible_for(trial)
    }

    /// Whether the currently waiting trial will actually be tested
    /// automatically while idle right now: derived directly from
    /// [`Executor::idle_wake_gate`] for a deferred trial, or from
    /// `deferred_restart_allowed() && idle_test_eligible` while a trial is
    /// still extended on the hardware.
    pub(super) fn status_idle_test_for_trial(&self) -> bool {
        if self.deferred_wake_gate().is_some() {
            return true;
        }
        self.extending
            && self.deferred_restart_allowed()
            && self
                .session
                .as_ref()
                .and_then(|s| s.trial.as_ref())
                .is_some_and(|t| self.idle_test_eligible(t))
    }

    /// Whether the waiting trial is held back from an idle test only until
    /// the user has been seen again (an earlier idle test of it ended without
    /// a verdict): otherwise it would be tested by itself while idle now.
    pub(super) fn status_idle_test_after_return(&self) -> bool {
        self.idle_rearm && self.deferred_restart_allowed() && self.deferred_idle_eligible()
    }

    /// Which of the three idle-test states applies to `deferred_trial` in the
    /// consultation prompt (ignoring the pending reasons that this very
    /// consultation is answering).
    pub(super) fn deferred_prompt_idle_state(&self) -> aituner_ai::DeferredIdleTest {
        if self.gate.is_none() {
            return aituner_ai::DeferredIdleTest::NoIdleGate;
        }
        if self
            .session
            .as_ref()
            .and_then(|s| s.deferred_trial.as_ref())
            .is_some_and(|t| self.idle_test_eligible(t))
        {
            aituner_ai::DeferredIdleTest::WillTestWhileIdle
        } else {
            aituner_ai::DeferredIdleTest::NotEligible
        }
    }

    /// Whether a deferred trial qualifies for an idle test (ignoring whether
    /// the user is away right now).
    pub(super) fn deferred_idle_candidate(&self) -> bool {
        self.deferred_idle_eligible() && !self.idle_rearm
    }

    /// Whether a deferred trial qualifies for an idle test, leaving aside the
    /// hold after an idle test that ended without a verdict.
    fn deferred_idle_eligible(&self) -> bool {
        self.deferred_waits()
            && !self.test_now
            && self
                .session
                .as_ref()
                .and_then(|s| s.deferred_trial.as_ref())
                .is_some_and(|t| self.idle_test_eligible(t))
    }

    /// Whether a deferred trial may start an idle test right now.
    pub(super) fn deferred_idle_ready(&self) -> bool {
        self.deferred_idle_candidate() && self.gate.as_ref().is_some_and(|g| g.is_idle())
    }

    /// Whether a trial that was put off is to be tried again: the computer has
    /// been used since, or use cannot be told any more, or the computer is
    /// idle and an idle test may run.
    pub(super) fn deferred_ready(&self) -> bool {
        self.deferred_waits()
            && (self.test_now
                || self.use_meter.unreadable()
                || self.deferred_use_ready()
                || self.deferred_idle_ready())
    }

    /// Acquires an idle hold for an already-idle computer without waiting or
    /// entering a `BenchFailed` sleep on lock refusal.
    pub(super) async fn hold_for_idle_test(&mut self, why: &str) -> IdleWait {
        let Some(gate) = self.gate.clone() else {
            return IdleWait::Nothing;
        };
        if !gate.is_idle() {
            return IdleWait::TooLong;
        }
        self.take_hold(&gate, why).await
    }

    /// Asks the system to keep the computer awake while the user is away. A
    /// request without an answer counts as refused: nothing else is done while
    /// it is waited for, not even a look at the log.
    pub(super) async fn take_hold(&mut self, gate: &IdleGate, why: &str) -> IdleWait {
        let request = tokio::time::timeout(AWAKE_LOCK_TIMEOUT, gate.hold(why));
        match self.inbox.unless_command(request).await {
            None => IdleWait::Nothing,
            Some(Ok(Ok(hold))) => IdleWait::Held(hold),
            Some(Ok(Err(e))) => {
                eprintln!("brain: cannot keep the computer awake: {e}");
                IdleWait::Failed
            }
            Some(Err(_)) => {
                eprintln!("brain: the request to keep the computer awake got no answer");
                IdleWait::Failed
            }
        }
    }

    /// Takes the trial that was put off up again, from the beginning: it
    /// becomes the pending trial, which the next step applies anew. What
    /// became of the kept values meanwhile decides what it starts from, and
    /// a knob that is finished or already at the value has nothing to try.
    pub(super) async fn restart_deferred(&mut self) -> Result<(), MachineCrashed> {
        let knobs = match self.hwd.knobs().await {
            Ok(knobs) => knobs,
            Err(e) => {
                self.wait(self.hwd_blocked(&e)).await;
                return Ok(());
            }
        };
        self.refresh_missing_knobs(&knobs);
        if self.inbox.is_pending() || !(self.deferred_will_restart() || self.test_now_goes_on()) {
            return Ok(());
        }
        let changes = self
            .session
            .as_ref()
            .and_then(|s| s.deferred_trial.as_ref())
            .map(|t| t.changes.clone())
            .unwrap_or_default();
        // Gone since the step looked: the trial is not ready after all.
        let missing = self.missing_of(&changes, &knobs);
        if !missing.is_empty() {
            self.deferred_missing = missing;
            return Ok(());
        }
        let idle_test = idle_test_wanted(
            self.deferred_idle_ready(),
            self.deferred_use_ready(),
            self.test_now,
        );
        self.idle_proven.clear();
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        let Some(mut trial) = session.deferred_trial.take() else {
            return Ok(());
        };
        let kept = |knob: &KnobId| knobs.iter().find(|k| &k.spec.id == knob).map(|k| k.lkg);
        // While monitoring every knob is finished, and what was proposed then
        // is to be tried all the same.
        let monitored = self.real_hardware && session.is_monitoring();
        // A limit trial is judged before its apply: of a kept value it may be
        // yet to be learnt what it costs.
        let of_slot = self.real_hardware && is_limit_trial(&trial.changes, &knobs);
        let nothing_to_try = trial.changes.iter().any(|change| {
            !monitored && session.done_knobs.contains(&change.knob)
                || !of_slot && kept(&change.knob) == Some(change.value)
        });
        if nothing_to_try || trial.changes.iter().any(|c| kept(&c.knob).is_none()) {
            // Gone: the status must not go on saying a trial waits.
            self.publish(Stage::Testing, None);
            return Ok(());
        }
        trial.idle_test = idle_test;
        // One that waits for a knob is taken up again after this one.
        if let Some(parked) = session.trial.replace(trial) {
            session.held_trials.push(parked);
        }
        // It no longer waits as a deferred trial.
        self.publish(Stage::Testing, None);
        Ok(())
    }

    /// Returns an unapplied idle-test trial back to deferred without recording
    /// any outcome.
    pub(super) fn back_to_deferred(&mut self) {
        if let Some(session) = &mut self.session
            && let Some(mut trial) = session.trial.take()
        {
            trial.idle_test = false;
            if session.deferred_trial.is_none() {
                session.deferred_trial = Some(trial);
            }
        }
        self.idle_proven.clear();
        self.idle_rearm = self.gate.as_ref().is_some_and(|g| g.is_idle());
        self.publish(Stage::Waiting, Some(WaitReason::TrialNeedsUse));
    }

    /// Lacking cores of `trial` minus the cores already proven in this idle
    /// test attempt.
    pub(super) fn remaining_lacking(&self, trial: &PendingTrial) -> Vec<u32> {
        lacking_of(trial)
            .into_iter()
            .filter(|c| !self.idle_proven.contains(c))
            .collect()
    }

    /// Stops an idle test after the user returned (or graceful close) and puts
    /// the trial back to deferred, keeping any cores whose loads finished.
    pub(super) async fn defer_after_return(&mut self, on: Attempt<'_>) {
        if self.clear_of_errors(on).await {
            match self.tripped_meanwhile(on).await {
                Some(false) => {}
                Some(true) => return,
                // The trial stays for the reconciliation to deal with.
                None => return self.sleep(self.cfg.hwd_retry).await,
            }
            let remaining = self.remaining_lacking(on.trial);
            let whole = on.trial.lacking_whole;
            // Keep the previous lacking cores rather than saving an empty list:
            // no code path expects a deferred trial with nothing left to prove,
            // and one extra load on the next idle test is safer than stranding it.
            let lacking_cores = if remaining.is_empty() && whole != Some(true) {
                on.trial.lacking_cores.clone()
            } else {
                Some(remaining)
            };
            // Set before the deferral publishes the status, which reads it.
            self.idle_rearm = self.gate.as_ref().is_some_and(|g| g.is_idle());
            self.defer_trial(on, lacking_cores, whole);
            self.revert_trial_candidate().await;
        }
    }

    /// Reconciles an idle test cut short by a brain restart or reboot: keeps
    /// the trial deferred as `untested`, preserving its saved lacking cores.
    pub(super) fn defer_unfinished_idle_trial(&mut self) {
        let Some(mut trial) = self.session.as_mut().and_then(|s| s.take_trial()) else {
            return;
        };
        self.record_trials(&trial.changes, TrialOutcome::Untested);
        self.note_verdict(trial.candidate_id.as_deref());
        self.note_carried_out();
        self.use_meter.forget();
        trial.candidate_id = None;
        trial.applied_ms = None;
        trial.applied_boot = None;
        trial.apply_unconfirmed = false;
        trial.interruptions = 0;
        trial.idle_test = false;
        if let Some(session) = &mut self.session
            && session.deferred_trial.is_none()
        {
            session.deferred_trial = Some(trial);
        }
        self.idle_proven.clear();
    }

    /// Puts the trial off: the candidate is taken back, the values are
    /// recorded as untested, which is no failure, and the trial is kept to be
    /// tried again from the beginning.
    pub(super) fn defer_trial(
        &mut self,
        on: Attempt<'_>,
        lacking_cores: Option<Vec<u32>>,
        lacking_whole: Option<bool>,
    ) {
        self.record_trials(&on.trial.changes, TrialOutcome::Untested);
        self.note_verdict(on.trial.candidate_id.as_deref());
        self.note_carried_out();
        // What use there is from here on is what counts for the next try.
        self.use_meter.forget();
        if let Some(session) = &mut self.session
            && let Some(mut trial) = session.take_trial()
        {
            trial.candidate_id = None;
            trial.applied_ms = None;
            trial.applied_boot = None;
            trial.apply_unconfirmed = false;
            trial.interruptions = 0;
            trial.lacking_cores = lacking_cores;
            trial.lacking_whole = lacking_whole;
            trial.idle_test = false;
            // Only a decision takes a trial that was put off out of the
            // session: an older one is never overwritten.
            if session.deferred_trial.is_none() {
                session.deferred_trial = Some(trial);
            }
        }
        // Tell at once that it waits, so that a request to test it is taken.
        self.publish(Stage::Waiting, Some(WaitReason::TrialNeedsUse));
    }
}

/// The kept values that a trial taken up again starts from. On real hardware
/// a limit that was lowered meanwhile keeps its old base, by which the check
/// before the apply sees the lowering.
pub(super) fn base_of(
    trial: &PendingTrial,
    knobs: &[KnobState],
    real_hardware: bool,
) -> BTreeMap<KnobId, i32> {
    trial
        .changes
        .iter()
        .filter_map(|c| {
            let state = knobs.iter().find(|k| k.spec.id == c.knob)?;
            let base = match trial.base.get(&c.knob) {
                Some(&old) if real_hardware && lowered_since_decided(trial, state, c.value) => old,
                _ => state.lkg,
            };
            Some((c.knob.clone(), base))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use aituner_schema::KnobChange;

    use super::*;

    fn change(knob: &str, value: i32) -> KnobChange {
        KnobChange {
            knob: knob.parse().unwrap(),
            value,
        }
    }

    #[test]
    fn the_need_asks_for_the_tuned_cores_and_the_whole_computer_for_other_knobs() {
        let mixed = [change("cpu.co.core2", -5), change("cpu.package_w", 90)];
        let co_only = [change("cpu.co.core2", -5)];
        let two_cores = [change("cpu.co.core2", -5), change("cpu.co.core5", -5)];

        assert_eq!(
            need_of(&mixed, None, None, true, 300_000),
            UseNeed {
                cores: vec![2],
                whole: true,
                ms: 300_000,
            }
        );
        assert_eq!(
            need_of(&co_only, None, None, true, 300_000),
            UseNeed {
                cores: vec![2],
                whole: false,
                ms: 300_000,
            }
        );
        assert_eq!(
            need_of(&two_cores, Some(&[5]), None, true, 300_000),
            UseNeed {
                cores: vec![5],
                whole: false,
                ms: 300_000,
            }
        );
        assert_eq!(
            need_of(&mixed, Some(&[]), None, true, 300_000),
            UseNeed {
                cores: Vec::new(),
                whole: true,
                ms: 300_000,
            }
        );
        assert_eq!(
            need_of(&mixed, Some(&[2]), Some(false), true, 300_000),
            UseNeed {
                cores: vec![2],
                whole: false,
                ms: 300_000,
            }
        );
        assert_eq!(
            need_of(&mixed, Some(&[2]), Some(true), true, 300_000),
            UseNeed {
                cores: vec![2],
                whole: true,
                ms: 300_000,
            }
        );
        assert_eq!(
            need_of(&mixed, None, None, false, 300_000),
            UseNeed {
                cores: Vec::new(),
                whole: true,
                ms: 300_000,
            }
        );
    }

    #[test]
    fn use_ready_asks_each_core_for_ten_minutes_or_the_whole_computer() {
        assert!(use_ready(&[0, 1], false, true, 0, |_| 600_000));
        assert!(!use_ready(&[0, 1], false, true, 0, |c| {
            if c == 1 { 599_999 } else { 600_000 }
        }));
        assert!(!use_ready(&[0, 1], true, true, 599_999, |_| 600_000));
        assert!(use_ready(&[0, 1], true, true, 600_000, |_| 600_000));
        assert!(use_ready(&[0], false, false, 600_000, |_| 0));
        assert!(!use_ready(&[], true, true, 599_999, |_| 600_000));
        assert!(use_ready(&[], true, true, 600_000, |_| 600_000));
    }

    #[test]
    fn use_that_comes_with_the_idle_computer_wins() {
        assert!(idle_test_wanted(true, false, false));
        assert!(!idle_test_wanted(true, true, false));
        assert!(!idle_test_wanted(true, false, true));
        assert!(!idle_test_wanted(false, false, false));
    }

    #[test]
    fn mixed_trial_idle_candidate_obeys_remaining_need() {
        let trial = |lacking_cores, lacking_whole| crate::store::PendingTrial {
            changes: vec![change("cpu.co.core0", -5), change("cpu.package_w", 90)],
            done_after: Vec::new(),
            base: std::collections::BTreeMap::new(),
            interruptions: 0,
            applied_ms: None,
            applied_boot: None,
            candidate_id: None,
            apply_unconfirmed: false,
            lacking_cores,
            lacking_whole,
            idle_test: false,
            limit_trial: false,
            limit_kept: Vec::new(),
            limit_factory: std::collections::BTreeMap::new(),
            max_slowdown_pct: None,
            retests_co: false,
            broken_attempts: 0,
            not_run: Default::default(),
            progress: Default::default(),
            returns: Default::default(),
            attempt: None,
        };
        assert!(!idle_eligible_for(&trial(Some(vec![0]), Some(true))));
        assert!(!idle_eligible_for(&trial(Some(vec![0]), None)));
        assert!(idle_eligible_for(&trial(Some(vec![0]), Some(false))));
        assert!(!idle_eligible_for(&trial(Some(Vec::new()), Some(false))));
    }

    #[test]
    fn empty_lacking_cores_still_asks_for_whole_computer_use() {
        let co_only = [change("cpu.co.core2", -5)];
        assert_eq!(
            need_of(&co_only, Some(&[]), Some(false), true, 300_000),
            UseNeed {
                cores: Vec::new(),
                whole: true,
                ms: 300_000,
            }
        );
        assert!(!use_ready(&[], false, true, 599_999, |_| 600_000));
        assert!(use_ready(&[], false, true, 600_000, |_| 0));
    }
}

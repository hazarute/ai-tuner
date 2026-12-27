//! Carrying out what the user asks.

use aituner_ai::ConsultReason;
use aituner_schema::{ApiError, Goal, Stage, Status, TestMode};

use super::model::Blocked;
use super::{Command, Executor, add_reason, missing_plan_knobs};
use crate::hwd_client::HwdError;
use crate::store::{NotRun, Repeats, RetestHold, Returns, Session, Untried, Verdict};

impl Executor {
    pub(super) async fn handle(&mut self, command: Command) {
        match command {
            Command::Start { goal, test_mode } => self.start(goal, test_mode).await,
            Command::Stop => self.stop().await,
            // Kept apart from the commands that queue: see the inbox.
            Command::TestNow => self.inbox.ask_test_now(),
        }
    }

    async fn stop(&mut self) {
        // A running limit trial waits for the next start.
        self.return_to_slot();
        let Some(session) = &mut self.session else {
            return;
        };
        session.user_stopped = true;
        session.goal_pending = false;
        session.goal_pending_reset = None;
        if let Some(mut trial) = session.take_trial()
            && trial.idle_test
        {
            trial.candidate_id = None;
            trial.applied_ms = None;
            trial.applied_boot = None;
            trial.apply_unconfirmed = false;
            trial.interruptions = 0;
            trial.idle_test = false;
            if session.deferred_trial.is_none() {
                session.deferred_trial = Some(trial);
            }
        }
        self.test_now = false;
        self.idle_rearm = false;
        self.idle_proven.clear();
        // No test of ours runs any more, with or without the lock.
        self.lock_given_up = false;
        self.missing_knobs.clear();
        self.deferred_missing.clear();
        self.slot_missing.clear();
        self.trial_missing.clear();
        self.release_slot();
        // What was set aside was pending like the trial the stop ends.
        let held = self
            .session
            .as_mut()
            .map(|s| std::mem::take(&mut s.held_trials));
        self.tell_given_up(&held.unwrap_or_default());
        // The stop must hold even if the brain ends while the daemon is
        // being asked.
        self.revert_trial_candidate().await;
        self.publish(Stage::Stopped, None);
    }

    /// Takes up the user's choice. The event position stays where it was, so
    /// that what happened while stopped is still seen.
    async fn start(&mut self, goal: Goal, test_mode: TestMode) {
        let status = self.hwd.status().await.ok();
        if let Some(st) = &status {
            self.real_hardware = st.real_hardware;
        }
        let reset_id = status
            .as_ref()
            .map(|status| status.factory_reset_id.clone());
        // What the log has to say of the values of a plan that may be dropped
        // now is taken up while it is known which ones were on. After a boot
        // the daemon's report of a crash comes first, or the log would blame
        // what is kept for it.
        let owned = self.session.as_ref().and_then(|s| s.owned_candidate_id());
        let ours = |st: &Status| !st.candidate_active || st.candidate_id.as_deref() == owned;
        if self.real_hardware && self.heard_in_this_boot() && status.as_ref().is_some_and(ours) {
            let _ = self.judge_unfinished().await;
            let _ = self.look_at_log().await;
        }
        // The key or the model may have changed.
        self.provider = None;
        self.model_wait = None;
        self.broken_trials = 0;
        self.test_now = false;
        self.idle_rearm = false;
        self.idle_proven.clear();
        self.lock_given_up = false;
        self.missing_knobs.clear();
        self.deferred_missing.clear();
        self.slot_missing.clear();
        self.trial_missing.clear();
        self.release_slot();
        self.use_meter.forget();
        let heard = self.heard_in_this_boot();
        let previous = self.session.take();
        // Unreadable knobs leave the plan to be checked by the reconciliation.
        let mut plan_unchecked = false;
        let missing_plan_knob = match previous.as_ref().and_then(|s| s.plan.as_ref()) {
            Some(plan) if self.real_hardware => match self.hwd.knobs().await {
                Ok(knobs) => !missing_plan_knobs(plan, &knobs).is_empty(),
                Err(_) => {
                    plan_unchecked = true;
                    false
                }
            },
            _ => false,
        };
        let was_limit_stopped = previous.as_ref().is_some_and(|s| s.limit_trials_stopped);
        // A first start changes nothing, there being nothing before it.
        let goal_changed = previous.as_ref().is_some_and(|s| s.goal != goal);
        let start_over = previous
            .as_ref()
            .is_some_and(|s| goal_changed || s.test_mode != test_mode || s.factory_reset_seen);
        let mut session = previous.unwrap_or_else(|| Session::new(goal, test_mode));
        session.user_stopped = false;
        let trials = session.load_trial.iter_mut().chain(&mut session.trial);
        for trial in trials.chain(&mut session.held_trials) {
            trial.broken_attempts = 0;
            trial.not_run = NotRun::default();
            trial.returns = Returns::default();
        }
        session.co_recheck_hold = RetestHold::default();
        session.loading = None;
        session.load_deaths.clear();
        session.stopped_crash = None;
        session.baseline_deaths = 0;
        session.baseline_repeats = Repeats::default();
        session.told_reports.clear();
        session.limit_break_asks = 0;
        session.returns_asked = false;
        session.returns_told.clear();
        session.untried = Untried::default();
        session.invalid_answers = 0;
        session.rejected_only_consults = 0;
        session.revision_only_consults = 0;
        session.idle_consults = 0;
        session.limit_crash_streak = 0;
        session.limit_trials_stopped = false;
        session.limit_failures = 0;
        session.gpu_power_return_failures = 0;
        session.speed.factory_failures.clear();
        session.speed.remeasured_over_heat = false;
        session.speed.stop = None;
        session.speed.unclear = 0;
        session.speed.unmeasured_trials = 0;
        session.speed.tell_unmeasured = false;
        session.waiting = None;
        if was_limit_stopped {
            self.last_explain = self.model_explain.take();
        }
        // A model that failed its exam gets one more, because the user asked.
        session.retry_exam =
            match self
                .store
                .latest_verdict(&self.cfg.provider, &self.cfg.model, self.real_hardware)
            {
                Ok((row, Verdict::Failed)) => row,
                _ => None,
            };

        // Not for another test mode alone: the clock a core reached holds.
        if goal_changed || session.factory_reset_seen {
            session.forget_boost_gain();
        }
        // Where the daemon may have a crash to tell of, that is taken up first:
        // its trials say what it is blamed on.
        let heard = heard || !self.real_hardware;
        if (start_over || missing_plan_knob) && heard {
            session.drop_plan();
        } else if start_over || missing_plan_knob {
            session.outdated_plan_of.get_or_insert(session.goal);
        }
        let outdated = session.outdated_plan_of.is_some();
        session.goal = goal;
        session.goal_pending = true;
        session.goal_pending_reset = reset_id.clone();
        session.test_mode = test_mode;
        if goal_changed {
            add_reason(&mut session.pending_reasons, ConsultReason::GoalChanged);
        }
        self.session = Some(session);
        // Also lets a stopped daemon go on. Reconciliation retries a goal
        // change the daemon did not take here.
        if self.revert_trial_candidate().await
            && !outdated
            && let Some(reset_id) = reset_id
            && self
                .hwd
                .set_goal_if_reset_unchanged(goal, reset_id)
                .await
                .is_ok()
            && !plan_unchecked
            && let Some(session) = &mut self.session
        {
            session.goal_pending = false;
            session.goal_pending_reset = None;
        }
        self.save();
    }

    /// Automatic cleanup can only affect the candidate owned by this trial.
    pub(super) async fn revert_trial_candidate(&mut self) -> bool {
        self.cleanup_candidate().await.is_ok()
    }

    pub(super) async fn cleanup_candidate(&mut self) -> Result<(), Blocked> {
        let saved = self.save();
        let Some(session) = &self.session else {
            return Ok(());
        };
        let Some(id) = session.owned_candidate_id().map(str::to_owned) else {
            return if saved {
                Ok(())
            } else {
                Err(self.bench_blocked())
            };
        };
        let note = session
            .candidate_cleanup
            .as_ref()
            .and_then(|cleanup| cleanup.failure_note.clone());
        // A plain rollback can use a previously committed reservation even
        // during a storage outage. A failure verdict must still be saved first.
        if !saved && (note.is_some() || self.durable_candidate_id.as_deref() != Some(&id)) {
            return Err(self.bench_blocked());
        }
        let result = match note {
            Some(note) if !matches!(self.hwd.status().await, Ok(status) if !status.candidate_active) => {
                self.hwd.mark_failed_owned(id.clone(), note).await
            }
            _ => self.hwd.revert_owned(id.clone()).await,
        };
        match result {
            Ok(()) | Err(HwdError::Api(ApiError::NoCandidate | ApiError::StateChanged)) => {}
            Err(e) => return Err(self.hwd_blocked(&e)),
        }
        self.note_off_hardware();
        if let Some(session) = &mut self.session
            && session
                .candidate_cleanup
                .as_ref()
                .is_some_and(|c| c.id == id)
        {
            session.candidate_cleanup = None;
        } else {
            self.forget_apply();
        }
        if saved && self.save() {
            Ok(())
        } else {
            Err(self.bench_blocked())
        }
    }
}

//! Carrying out what the user asks.

use aituner_ai::ConsultReason;
use aituner_schema::{ApiError, Goal, Stage, TestMode};

use super::model::Blocked;
use super::{Command, Executor, add_reason};
use crate::hwd_client::HwdError;
use crate::store::Session;

impl Executor {
    pub(super) async fn handle(&mut self, command: Command) {
        match command {
            Command::Start { goal, test_mode } => self.start(goal, test_mode).await,
            Command::Stop => self.stop().await,
        }
    }

    async fn stop(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        session.user_stopped = true;
        session.goal_pending = false;
        session.take_trial();
        // The stop must hold even if the brain ends while the daemon is
        // being asked.
        self.revert_trial_candidate().await;
        self.publish(Stage::Stopped, None);
    }

    /// Takes up the user's choice. The event position stays where it was, so
    /// that what happened while stopped is still seen.
    async fn start(&mut self, goal: Goal, test_mode: TestMode) {
        // The key or the model may have changed.
        self.provider = None;
        self.model_wait = None;
        self.broken_trials = 0;
        let previous = self.session.take();
        // A first start changes nothing, there being nothing before it.
        let goal_changed = previous.as_ref().is_some_and(|s| s.goal != goal);
        let start_over = previous
            .as_ref()
            .is_some_and(|s| goal_changed || s.test_mode != test_mode || s.factory_reset_seen);
        let mut session = previous.unwrap_or_else(|| Session::new(goal, test_mode));
        session.user_stopped = false;
        session.invalid_answers = 0;
        session.rejected_only_consults = 0;
        session.waiting = None;
        // A model that failed its exam gets one more, because the user asked.
        session.retry_exam = match self
            .store
            .latest_verdict(&self.cfg.provider, &self.cfg.model)
        {
            Ok(Some((row, false))) => Some(row),
            _ => None,
        };

        if start_over {
            session.drop_plan();
        }
        session.goal = goal;
        session.goal_pending = true;
        session.test_mode = test_mode;
        if goal_changed {
            add_reason(&mut session.pending_reasons, ConsultReason::GoalChanged);
        }
        self.session = Some(session);
        // Also lets a stopped daemon go on. Reconciliation retries a goal
        // change deferred while somebody else has a candidate on trial.
        if self.revert_trial_candidate().await
            && self.hwd.set_goal_if_no_candidate(goal).await.is_ok()
            && let Some(session) = &mut self.session
        {
            session.goal_pending = false;
        }
        self.save();
    }

    /// Automatic cleanup can only affect the candidate owned by this trial.
    pub(super) async fn revert_trial_candidate(&mut self) -> bool {
        self.cleanup_candidate().await.is_ok()
    }

    pub(super) async fn cleanup_candidate(&mut self) -> Result<(), Blocked> {
        if !self.save() {
            return Err(self.bench_blocked());
        }
        let Some(session) = &self.session else {
            return Ok(());
        };
        let cleanup = session.candidate_cleanup.clone();
        let id = session.trial.as_ref().and_then(|t| t.candidate_id.clone());
        let (id, note) = match cleanup {
            Some(cleanup) => (cleanup.id, cleanup.failure_note),
            None => match id {
                Some(id) => (id, None),
                None => return Ok(()),
            },
        };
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
        if self.save() {
            Ok(())
        } else {
            Err(self.bench_blocked())
        }
    }
}

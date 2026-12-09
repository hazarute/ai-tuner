//! Carrying out what the user asks.

use aituner_ai::ConsultReason;
use aituner_schema::{ApiError, Goal, Stage, TestMode};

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
        self.goal_unsent = false;
        let Some(session) = &mut self.session else {
            return;
        };
        session.user_stopped = true;
        session.trial = None;
        // The stop must hold even if the brain ends while the daemon is
        // being asked.
        self.save();
        self.revert_owed = !self.revert_candidate().await;
        self.publish(Stage::Stopped, None);
    }

    /// Takes up the user's choice. The event position stays where it was, so
    /// that what happened while stopped is still seen.
    async fn start(&mut self, goal: Goal, test_mode: TestMode) {
        // The key or the model may have changed.
        self.provider = None;
        self.model_wait = None;
        self.revert_owed = false;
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

        // Also lets a stopped daemon go on.
        self.goal_unsent = match self.hwd.set_goal(goal).await {
            Ok(()) => false,
            Err(e) => {
                eprintln!("brain: cannot set the goal yet: {e}");
                true
            }
        };

        if start_over {
            // A candidate that stays is dealt with by the reconciliation.
            self.revert_candidate().await;
            session.drop_plan();
        }
        session.goal = goal;
        session.test_mode = test_mode;
        if goal_changed {
            add_reason(&mut session.pending_reasons, ConsultReason::GoalChanged);
        }
        self.session = Some(session);
        self.save();
    }

    /// Takes a candidate off the hardware, if there is one. `false` means
    /// one may still be on it.
    pub(super) async fn revert_candidate(&mut self) -> bool {
        if let Ok(status) = self.hwd.status().await
            && !status.candidate_active
        {
            return true;
        }
        match self.hwd.revert().await {
            Ok(()) | Err(HwdError::Api(ApiError::NoCandidate)) => true,
            Err(e) => {
                eprintln!("brain: cannot take the candidate back: {e}");
                false
            }
        }
    }
}

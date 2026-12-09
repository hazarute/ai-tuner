//! Everything between the executor and the language model: whether it may be
//! asked, keeping its calls and what its failures mean.

use std::sync::Arc;
use std::time::Duration;

use aituner_ai::{AiError, CallRecord, Provider};
use aituner_schema::{TestMode, WaitReason};

use super::{Executor, ProviderLookup};

/// A question may be asked a second time, so two calls must be left.
const CALLS_PER_QUESTION: u32 = 2;
const DAY_MS: u64 = 86_400_000;

/// How long to wait.
#[derive(Debug, Clone, Copy)]
pub(super) enum Hold {
    For(Duration),
    /// Nothing but the user can change things.
    UntilCommand,
}

/// Why work cannot go on, and when to try again.
#[derive(Debug, Clone, Copy)]
pub(super) struct Blocked {
    pub(super) reason: WaitReason,
    pub(super) hold: Hold,
}

impl Blocked {
    fn after(reason: WaitReason, delay: Duration) -> Self {
        Self {
            reason,
            hold: Hold::For(delay),
        }
    }

    pub(super) fn until_command(reason: WaitReason) -> Self {
        Self {
            reason,
            hold: Hold::UntilCommand,
        }
    }
}

impl Executor {
    /// What must hold before the model is asked. `None` means a command came
    /// while the provider was being looked up.
    pub(super) async fn gates(&mut self) -> Result<Option<Arc<dyn Provider>>, Blocked> {
        let provider = 'provider: {
            if let Some(provider) = self.provider.clone() {
                break 'provider provider;
            }
            let lookup = (self.providers)();
            let reason = match self.inbox.unless_command(lookup).await {
                None => return Ok(None),
                Some(ProviderLookup::Ready(provider)) => {
                    self.provider = Some(provider.clone());
                    break 'provider provider;
                }
                Some(ProviderLookup::NoKey) => WaitReason::NoApiKey,
                Some(ProviderLookup::KeyringUnavailable) => WaitReason::KeyringUnavailable,
                Some(ProviderLookup::NoModel) => WaitReason::NoModel,
            };
            return Err(Blocked::after(reason, self.cfg.no_key_retry));
        };
        self.check_limits()?;
        Ok(Some(provider))
    }

    /// The limits on asking. A history that cannot be read closes them.
    fn check_limits(&self) -> Result<(), Blocked> {
        let now = self.clock.now_unix_ms();
        let calls = self.store.calls_on_day(now).map_err(|e| {
            eprintln!("brain: {e}");
            Blocked::after(WaitReason::CallLimit, self.cfg.hwd_retry)
        })?;
        if calls.saturating_add(CALLS_PER_QUESTION) > self.cfg.max_calls_per_day {
            // Until the next UTC day, looking now and then in case the
            // computer slept through part of the wait.
            let left = Duration::from_millis(DAY_MS - now % DAY_MS);
            return Err(Blocked::after(
                WaitReason::CallLimit,
                left.min(self.cfg.budget_recheck),
            ));
        }
        if let Some(budget) = self.cfg.monthly_budget_usd {
            let spent = self.store.month_cost(now).map(|cost| cost.usd);
            if spent.map_or(true, |usd| usd >= budget) {
                return Err(Blocked::after(
                    WaitReason::BudgetExhausted,
                    self.cfg.budget_recheck,
                ));
            }
        }
        let Some(session) = &self.session else {
            return Ok(());
        };
        if session.invalid_answers >= self.cfg.max_invalid_answers {
            return Err(Blocked::until_command(WaitReason::InvalidAnswer));
        }
        if session.test_mode == TestMode::IdleOnly && self.gate.is_none() {
            return Err(Blocked::until_command(WaitReason::IdleUnsupported));
        }
        Ok(())
    }

    pub(super) fn record_calls(&mut self, provider: &str, calls: &[CallRecord]) {
        let now = self.clock.now_unix_ms();
        for call in calls {
            if let Err(e) = self.store.record_call(provider, call, now) {
                eprintln!("brain: cannot record a model call: {e}");
            }
        }
    }

    /// An answer that cannot be used: nothing changes for a while.
    pub(super) fn invalid_answer(&mut self) -> Blocked {
        if let Some(session) = &mut self.session {
            session.invalid_answers = session.invalid_answers.saturating_add(1);
        }
        Blocked::after(WaitReason::InvalidAnswer, self.cfg.invalid_answer_retry)
    }

    /// What is left of the wait the last failed call asked for.
    pub(super) fn model_still_blocked(&mut self) -> Option<Blocked> {
        let (blocked, since) = self.model_wait?;
        let Hold::For(delay) = blocked.hold else {
            return Some(blocked);
        };
        let passed = self.clock.now_unix_ms().saturating_sub(since);
        let left = delay.saturating_sub(Duration::from_millis(passed));
        if left.is_zero() {
            self.model_wait = None;
            return None;
        }
        Some(Blocked::after(blocked.reason, left))
    }

    /// What a failed call means for the work.
    pub(super) fn provider_failed(&mut self, error: &AiError) -> Blocked {
        eprintln!("brain: {error}");
        let refused = match error {
            AiError::BadResponse(_) | AiError::EmptyAnswer { .. } => return self.invalid_answer(),
            AiError::Auth => true,
            AiError::Http { status, .. } => (400..500).contains(status) && *status != 429,
            AiError::Unreachable(_) | AiError::Timeout(_) | AiError::RateLimited => false,
        };
        if refused {
            self.provider = None;
            Blocked::until_command(WaitReason::ProviderRefused)
        } else {
            Blocked::after(WaitReason::NoConnection, self.cfg.no_connection_retry)
        }
    }
}

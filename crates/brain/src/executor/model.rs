//! Everything between the executor and the language model: whether it may be
//! asked, keeping its calls and what its failures mean.

use std::sync::Arc;
use std::time::Duration;

use aituner_ai::{AiError, CallRecord, Lang, MAX_CALLS_PER_ASK, Provider, max_exam_calls, qualify};
use aituner_schema::{TestMode, WaitReason};

use super::{Executor, ProviderLookup};
use crate::store::{Session, UnsavedCall, Verdict};

/// A question may be asked a second time, so that many calls must be left.
const CALLS_PER_QUESTION: u32 = MAX_CALLS_PER_ASK;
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
    pub(super) fn after(reason: WaitReason, delay: Duration) -> Self {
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
    /// What must hold before the model is asked: a provider, room under the
    /// limits and a passed exam, which is given first if the model has not
    /// had one. `None` means a command came while the provider was being
    /// looked up or the exam was taken.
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
        if !self.store_unsaved_calls() {
            return Err(Blocked::after(WaitReason::CallLimit, self.cfg.hwd_retry));
        }
        self.keep_unsaved_pass()?;
        let (before, latest) = self.latest_verdict()?;
        match latest {
            Verdict::Passed => {
                if let Some(session) = &mut self.session {
                    session.retry_exam = None;
                }
                self.check_limits(CALLS_PER_QUESTION)?;
                return Ok(Some(provider));
            }
            // Only the user's start gives a failed model another exam, and
            // only over the very verdict it saw: neither a restart nor a
            // verdict written since does.
            Verdict::Failed if !self.may_retry_over(before) => {
                let blocked = Blocked::until_command(WaitReason::ModelNotQualified);
                // Kept until a start, so that a verdict written meanwhile
                // does not free a brain that is watching the hardware.
                self.model_wait = Some((blocked, self.clock.now_unix_ms()));
                return Err(blocked);
            }
            Verdict::Failed | Verdict::Unexamined => {}
        }
        // The exam is paid for like any question, so it needs the room for
        // all of it before it is begun.
        self.check_limits(max_exam_calls(self.real_hardware))?;
        self.take_exam(provider.as_ref(), before).await?;
        if self.inbox.is_pending() {
            return Ok(None);
        }
        self.check_limits(CALLS_PER_QUESTION)?;
        Ok(Some(provider))
    }

    /// The latest verdict of the model that is asked, with its row. A history that cannot be read closes the gate.
    fn latest_verdict(&self) -> Result<(Option<i64>, Verdict), Blocked> {
        self.store
            .latest_verdict(&self.cfg.provider, &self.cfg.model, self.real_hardware)
            .map_err(|e| {
                eprintln!("brain: {e}");
                Blocked::after(WaitReason::CallLimit, self.cfg.hwd_retry)
            })
    }

    /// Whether the user started again over the failure in `row`.
    fn may_retry_over(&self, row: Option<i64>) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| s.retry_exam.is_some() && s.retry_exam == row)
    }

    /// Whether the model that is asked has failed its exam. A history that
    /// cannot be read closes the gate here too.
    pub(super) fn has_failed_exam(&self) -> Result<bool, Blocked> {
        Ok(self.latest_verdict()?.1 == Verdict::Failed)
    }

    /// Keeps a passed verdict that could not be written before. The exam is
    /// not given again for it; the gate stays closed until it is written. A
    /// verdict written since is newer and wins: the pass is dropped.
    fn keep_unsaved_pass(&mut self) -> Result<(), Blocked> {
        let Some((summary, before)) = self.unsaved_pass.take() else {
            return Ok(());
        };
        let now = self.latest_verdict().map(|(row, _)| row);
        match now {
            Ok(row) if row != before => return Ok(()),
            Ok(_) => {}
            Err(blocked) => {
                self.unsaved_pass = Some((summary, before));
                return Err(blocked);
            }
        }
        self.record_verdict(true, &summary).inspect_err(|_| {
            self.unsaved_pass = Some((summary, before));
        })
    }

    /// Writes the verdict.
    fn record_verdict(&mut self, passed: bool, summary: &str) -> Result<(), Blocked> {
        let now = self.clock.now_unix_ms();
        self.store
            .record_qualification(
                &self.cfg.provider,
                &self.cfg.model,
                passed,
                self.real_hardware,
                summary,
                now,
            )
            .map_err(|e| {
                eprintln!("brain: cannot record the exam: {e}");
                Blocked::after(WaitReason::CallLimit, self.cfg.hwd_retry)
            })
    }

    /// Gives the model the exam. `Ok` when it passed. Not abandoned for a
    /// command: its calls are paid for and recorded. `before` is the row of
    /// the verdict the exam was given over.
    ///
    /// A failure of the provider says nothing about the model, so no verdict
    /// is kept and the wait is the one any failed call asks for. A model that
    /// failed is not asked anything until the user starts again.
    async fn take_exam(
        &mut self,
        provider: &dyn Provider,
        before: Option<i64>,
    ) -> Result<(), Blocked> {
        let report = qualify(provider, self.cfg.lang, self.real_hardware).await;
        self.record_calls(provider.name(), &report.calls);
        let blocked = match &report.provider_error {
            Some(error) => self.provider_failed(error),
            None => {
                // The exam the start allowed has been given, whether or not
                // its verdict can be kept.
                if let Some(session) = &mut self.session {
                    session.retry_exam = None;
                }
                let summary = report.summary();
                if report.passed {
                    if let Err(blocked) = self.record_verdict(true, &summary) {
                        self.unsaved_pass = Some((summary, before));
                        return Err(blocked);
                    }
                    return Ok(());
                }
                let _ = self.record_verdict(false, &summary);
                eprintln!("brain: the model did not pass the exam ({summary})");
                Blocked::until_command(WaitReason::ModelNotQualified)
            }
        };
        // While monitoring, the loop must not give the exam again before the
        // wait is over.
        self.model_wait = Some((blocked, self.clock.now_unix_ms()));
        Err(blocked)
    }

    /// The limits on asking, with room for `needed` calls. A history that
    /// cannot be read closes them.
    fn check_limits(&self, needed: u32) -> Result<(), Blocked> {
        let now = self.clock.now_unix_ms();
        let calls = self.store.calls_on_day(now).map_err(|e| {
            eprintln!("brain: {e}");
            Blocked::after(WaitReason::CallLimit, self.cfg.hwd_retry)
        })?;
        if calls.saturating_add(needed) > self.cfg.max_calls_per_day {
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

    /// Whether the model cannot be asked for as long as the user does nothing
    /// about it: what it is to be told first would wait for ever.
    pub(super) fn model_is_shut(&self) -> bool {
        let refused = matches!(
            self.model_wait,
            Some((
                Blocked {
                    hold: Hold::UntilCommand,
                    ..
                },
                _
            ))
        );
        refused
            || self.session.as_ref().is_some_and(|s| {
                s.invalid_answers >= self.cfg.max_invalid_answers
                    || (s.test_mode == TestMode::IdleOnly && self.gate.is_none())
            })
    }

    pub(super) fn record_calls(&mut self, provider: &str, calls: &[CallRecord]) {
        let now = self.clock.now_unix_ms();
        for call in calls {
            if let Err(e) = self.store.record_call(provider, call, now) {
                eprintln!("brain: cannot record a model call: {e}");
                if let Some(session) = &mut self.session {
                    let unsaved = UnsavedCall::new(provider, call.clone(), now);
                    session.unsaved_calls.push(unsaved);
                }
            }
        }
        self.save();
    }

    /// Stores the calls that could not be stored as they were made. `false`
    /// while one still cannot: the limits do not count it then, so nothing
    /// more may be asked.
    pub(super) fn store_unsaved_calls(&mut self) -> bool {
        let Some(session) = &mut self.session else {
            return true;
        };
        while let Some(unsaved) = session.unsaved_calls.first() {
            let UnsavedCall {
                provider,
                at_ms,
                call,
            } = unsaved;
            if self.store.record_call(provider, call, *at_ms).is_err() {
                return false;
            }
            session.unsaved_calls.remove(0);
        }
        true
    }

    /// What the status says while a paid call cannot be stored.
    pub(super) fn history_note(&self) -> Option<String> {
        let unsaved = |s: &Session| !s.unsaved_calls.is_empty();
        let text = match self.cfg.lang {
            Lang::Tr => {
                "Modele yapılan bir çağrı kaydedilemedi; disk dolu olabilir. Kayıt yeniden çalışana kadar modele soru sorulmaz."
            }
            Lang::En => {
                "A call to the model could not be stored; the disk may be full. The model is not asked again until storing works."
            }
        };
        let trouble = self.session.as_ref().is_some_and(unsaved);
        trouble.then(|| text.to_owned())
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

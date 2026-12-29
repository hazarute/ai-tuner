//! When the model is consulted again, and what happens until then.

use std::time::Duration;

use aituner_ai::{CONSULT_MINUTES, ConsultReason, EventBrief, NotRunReason};
use aituner_schema::{PatternKind, RevertReason, Stage, TestMode};

use super::deaths::LoadOf;
use super::usage::{Counted, idle_or_never};
use super::{Executor, MachineCrashed, add_reason};
use crate::bench::{CancelToken, Interrupt};
use crate::pace::wait_minutes;

impl Executor {
    /// The wait the model asked for, in minutes: what it said at its last
    /// consultation, or else what the phase says. `None` while monitoring
    /// with no time asked for.
    pub(super) fn asked_minutes(&self) -> Option<u32> {
        let session = self.session.as_ref()?;
        let phase = session.plan.as_ref()?.phases.get(session.phase_index);
        session
            .next_consult_minutes
            .or_else(|| phase.map(|phase| phase.consult.after_minutes))
    }

    /// When the next scheduled consultation is. While monitoring only a time
    /// the model asked for counts. The wait is the asked one, made longer as
    /// the pace says for every consultation in a row that led to nothing.
    pub(super) fn consult_at(&self) -> Option<u64> {
        let session = self.session.as_ref()?;
        // What the daemon logged is told after the asked interval, whatever
        // the wait had grown to. The brain's own apply of a candidate, and
        // the taking back it asked for, are no news: a trial that ended
        // without being tried leaves them, and they must not undo the wait.
        // Nor is it one that the re-test of the kept values was too hot again.
        // Any other overheating has a reason of its own and does not wait.
        let again = |event: &EventBrief| {
            session.co_recheck_hold.repeats > 0
                && matches!(
                    event,
                    EventBrief::ThermalTrip { .. } | EventBrief::CoolingRestored { .. }
                )
        };
        let mut events = session.pending_events.iter();
        let news = events.any(|event| !own_doing(event) && !again(event));
        let idle = if news { 0 } else { session.idle_consults };
        let minutes = wait_minutes(self.pace.current(), self.asked_minutes()?, idle);
        Some(
            session
                .last_consult_ms
                .saturating_add(u64::from(minutes) * 60_000),
        )
    }

    /// When the log and the daemon's events are next looked at: every asked
    /// interval, and at the latest when the consultation is due. Only the
    /// consultation, which is paid for, waits longer than the asked time.
    fn look_at(&self) -> Option<u64> {
        let session = self.session.as_ref()?;
        let (min, max) = CONSULT_MINUTES;
        let asked = u64::from(self.asked_minutes()?.clamp(min, max)) * 60_000;
        let looked = session.last_consult_ms.max(session.last_look_ms);
        let next_look = looked.saturating_add(asked);
        // A consultation that is due but waits for the computer to be used,
        // or that is not made while a limit trial waits, is no reason to look
        // at once; the looks stay on the asked interval.
        if self.held_for_use() || self.quiet_while_waiting() {
            return Some(next_look);
        }
        Some(self.consult_at()?.min(next_look))
    }

    pub(super) fn consult_due(&self) -> bool {
        self.consult_at()
            .is_some_and(|at| at <= self.clock.now_unix_ms())
    }

    pub(super) fn look_due(&self) -> bool {
        self.look_at()
            .is_some_and(|at| at <= self.clock.now_unix_ms())
    }

    /// How long the rounds of monitoring wait before they look again. While
    /// the model cannot be asked, a consultation that is overdue is not a
    /// reason to look at once: only the asked interval since the last look
    /// is, or the loop would not wait at all until the user starts again.
    pub(super) fn until_next_round(&mut self) -> Option<Duration> {
        if self.model_still_blocked().is_none() {
            return self.until_look();
        }
        self.asked_minutes()?;
        Some(self.until_blocked_look())
    }

    /// The time until a brain that cannot ask the model, or that waits for the
    /// user, looks at the kernel log and the daemon's events again: the interval the model asked for
    /// since the last look, and never more than a monitoring interval. It
    /// does not depend on when the consultation is due, which is overdue for
    /// as long as that lasts. Without a time asked for it is the monitoring
    /// interval.
    pub(super) fn until_blocked_look(&self) -> Duration {
        let interval = self.cfg.monitor_interval;
        let Some(session) = self.session.as_ref() else {
            return interval;
        };
        let (min, max) = CONSULT_MINUTES;
        let asked = self.asked_minutes().map_or(interval, |asked| {
            Duration::from_millis(u64::from(asked.clamp(min, max)) * 60_000).min(interval)
        });
        let at = session
            .last_consult_ms
            .max(session.last_look_ms)
            .saturating_add(u64::try_from(asked.as_millis()).unwrap_or(u64::MAX));
        Duration::from_millis(at.saturating_sub(self.clock.now_unix_ms()))
    }

    /// How long the pending trial may wait for the user to be away before the
    /// next look. The questions go on beside one that fits no pause, so the
    /// time of the next one ends its wait too.
    pub(super) fn until_trial_waits_no_more(&mut self) -> Duration {
        let look = self.until_blocked_look();
        if self.stuck_trial().is_none() || self.trial_asks() {
            return look;
        }
        self.until_next_round().map_or(look, |left| left.min(look))
    }

    /// The time until the next look, which is also the time until the
    /// consultation if that comes first, or until a trial that waits out a
    /// pause may go on.
    pub(super) fn until_look(&self) -> Option<Duration> {
        let at = self.look_at()?;
        let look = Duration::from_millis(at.saturating_sub(self.clock.now_unix_ms()));
        Some(self.until_pause_ends().map_or(look, |left| left.min(look)))
    }

    /// Looks for what a consultation would be told about: errors in the
    /// kernel log. A look that finds some gives the consultation its reason
    /// at once, whenever the consultation was due. One that finds nothing
    /// gives it the reason `scheduled` only when its time has come
    /// (`consult_due`); until then the look is noted and the wait goes on.
    pub(super) async fn check_for_errors(&mut self, consult_due: bool) {
        let Some(since) = self.session.as_ref().map(|s| s.last_check_ms) else {
            return;
        };
        let now = self.clock.now_unix_ms();
        let Some(errors) = self
            .inbox
            .unless_command(self.bench.errors_since(since))
            .await
        else {
            return;
        };
        let reason = match errors {
            Ok(errors) if errors.is_empty() => {
                self.checked_log(now, &errors);
                consult_due.then_some(ConsultReason::Scheduled)
            }
            // A kept value that raised a machine check is recorded and owed
            // a step back, as in a round of monitoring.
            Ok(errors) => {
                if !self.take_up_errors(now, &errors, None).await {
                    // What is kept cannot be read: the log stays unmarked,
                    // nothing is told to the model, and the next look finds
                    // the errors again.
                    self.sleep(self.cfg.hwd_retry).await;
                    return;
                }
                self.end_waiting_trial(NotRunReason::ErrorLogged);
                Some(ConsultReason::ErrorEvent)
            }
            Err(e) => {
                eprintln!("brain: cannot look for hardware errors: {e}");
                consult_due.then_some(ConsultReason::Scheduled)
            }
        };
        if let Some(session) = &mut self.session {
            match reason {
                Some(reason) => add_reason(&mut session.pending_reasons, reason),
                // Noted, or a look that could not be made would be made
                // again at once.
                None => session.last_look_ms = now,
            }
        }
        // One save stores the look, the records and the step back owed.
        self.save();
    }

    /// Records the window of an observation with the use that was counted
    /// since `before`.
    fn keep_observation(&self, seen: &mut crate::bench::Observation, before: &Counted) {
        seen.window.busy_minutes = self.use_meter.counted().busy_minutes_since(before);
        self.record_window(&seen.window);
    }

    /// Waits for the next look, or for the consultation if it is due before.
    /// In normal use the wait is an observation of the computer as it is,
    /// one run for every slice of the interval the model asked for, and the
    /// use of the computer is counted meanwhile. A consultation that waits
    /// for the computer to be used says so.
    pub(super) async fn wait_until_consult(&mut self) -> Result<(), MachineCrashed> {
        let Some(left) = self.until_look() else {
            self.inbox.wait().await;
            return Ok(());
        };
        match self.use_wait_reason() {
            Some(reason) => self.publish(Stage::Waiting, Some(reason)),
            None => self.publish(Stage::Testing, None),
        }
        let observe = self
            .session
            .as_ref()
            .is_some_and(|s| s.test_mode == TestMode::NormalUse);
        let run = match observe {
            true => match self.hwd.knobs().await {
                Ok(knobs) => self.phase_runs(&[], &knobs).into_iter().next(),
                Err(e) => {
                    eprintln!("brain: cannot observe: {e}");
                    None
                }
            },
            false => None,
        };
        if let Some(mut run) = run {
            // Nothing is under test, so any command may cut it short. The
            // slice is one run, whatever patterns the phase tests with.
            run.kind = PatternKind::Idle;
            run.cpu = None;
            run.period_ms = None;
            run.duration = left;
            run.load = false;
            let (clock, meter) = (self.clock.clone(), self.use_meter.clone());
            let before = meter.counted();
            let token = CancelToken::new();
            let Some(marked) = self.begin_load(&run, LoadOf::Trial) else {
                return Ok(());
            };
            let wake = self.wake_for_use();
            let idle_gate = self.idle_wake_gate();
            // The use is counted for as long as the run takes; when the wait
            // is for use and enough has come, or the computer goes idle for an
            // idle test, the run ends there.
            let seen = self
                .inbox
                .unless_command(async {
                    let sampling = async {
                        let woke = tokio::select! {
                            biased;
                            () = idle_or_never(idle_gate) => true,
                            woke = async {
                                match wake.as_ref() {
                                    Some(need) => {
                                        meter.sleep_until_used(clock.as_ref(), left, need).await
                                    }
                                    None => {
                                        meter.sleep(clock.as_ref(), left).await;
                                        false
                                    }
                                }
                            } => woke,
                        };
                        if woke {
                            token.cancel(Interrupt::Stopped);
                        }
                        woke
                    };
                    let (seen, woke) =
                        tokio::join!(self.bench.run(marked, token.clone()), sampling);
                    (seen, woke)
                })
                .await;
            let woke = seen.as_ref().is_some_and(|(_, woke)| *woke);
            match seen.map(|(seen, _)| seen) {
                None => return Ok(()),
                Some(Ok(mut seen)) => match seen.interrupted {
                    Some(Interrupt::Crashed) => return Err(MachineCrashed),
                    // Cut short by our own wake, what was seen is a window.
                    Some(Interrupt::Stopped) if woke => self.keep_observation(&mut seen, &before),
                    None => self.keep_observation(&mut seen, &before),
                    Some(_) => {}
                },
                Some(Err(e)) => eprintln!("brain: observation failed: {e}"),
            }
            if woke {
                if self.deferred_will_restart() || self.consult_wanted() {
                    self.publish(Stage::Testing, None);
                }
                return Ok(());
            }
        }
        // A bench that came back early leaves the rest to be waited out.
        if let Some(left) = self.until_look() {
            self.sleep_held(left).await;
        }
        Ok(())
    }
}

/// Whether the daemon logged `event` only because the brain asked for it.
fn own_doing(event: &EventBrief) -> bool {
    matches!(
        event,
        EventBrief::CandidateApplied { .. }
            | EventBrief::CandidateReverted {
                reason: RevertReason::Requested
            }
    )
}

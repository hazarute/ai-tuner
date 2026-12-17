//! When the model is consulted again, and what happens until then.

use std::time::Duration;

use aituner_ai::ConsultReason;
use aituner_schema::{Stage, TestMode};

use super::{Executor, MachineCrashed, add_reason};
use crate::bench::{CancelToken, Interrupt};

impl Executor {
    /// When the next scheduled consultation is. While monitoring only a time
    /// the model asked for counts.
    fn consult_at(&self) -> Option<u64> {
        let session = self.session.as_ref()?;
        let phase = session.plan.as_ref()?.phases.get(session.phase_index);
        let minutes = session
            .next_consult_minutes
            .or_else(|| phase.map(|phase| phase.consult.after_minutes))?;
        Some(
            session
                .last_consult_ms
                .saturating_add(u64::from(minutes) * 60_000),
        )
    }

    pub(super) fn consult_due(&self) -> bool {
        self.consult_at()
            .is_some_and(|at| at <= self.clock.now_unix_ms())
    }

    pub(super) fn until_consult(&self) -> Option<Duration> {
        let at = self.consult_at()?;
        Some(Duration::from_millis(
            at.saturating_sub(self.clock.now_unix_ms()),
        ))
    }

    /// The time has come: gives the consultation its reason.
    pub(super) async fn check_for_errors(&mut self) {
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
                ConsultReason::Scheduled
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
                ConsultReason::ErrorEvent
            }
            Err(e) => {
                eprintln!("brain: cannot look for hardware errors: {e}");
                ConsultReason::Scheduled
            }
        };
        if let Some(session) = &mut self.session {
            add_reason(&mut session.pending_reasons, reason);
        }
        // One save stores the look, the records and the step back owed.
        self.save();
    }

    /// Waits for the time of the next consultation. In normal use the wait
    /// is an observation of the computer as it is.
    pub(super) async fn wait_until_consult(&mut self) -> Result<(), MachineCrashed> {
        let Some(left) = self.until_consult() else {
            self.inbox.wait().await;
            return Ok(());
        };
        self.publish(Stage::Testing, None);
        let observe = self
            .session
            .as_ref()
            .is_some_and(|s| s.test_mode == TestMode::NormalUse);
        let runs = match observe {
            true => match self.hwd.knobs().await {
                Ok(knobs) => self.phase_runs(&[], &knobs),
                Err(e) => {
                    eprintln!("brain: cannot observe: {e}");
                    Vec::new()
                }
            },
            false => Vec::new(),
        };
        // The patterns share the time there is.
        let share = u32::try_from(runs.len())
            .ok()
            .and_then(|count| left.checked_div(count));
        for mut run in runs {
            let Some(share) = share else { break };
            run.duration = share;
            run.load = false;
            // Nothing is under test, so any command may cut it short.
            let seen = self
                .inbox
                .unless_command(self.bench.run(&run, CancelToken::new()))
                .await;
            match seen {
                None => return Ok(()),
                Some(Ok(seen)) => match seen.interrupted {
                    None => self.record_window(&seen.window),
                    Some(Interrupt::Crashed) => return Err(MachineCrashed),
                    Some(_) => break,
                },
                Some(Err(e)) => {
                    eprintln!("brain: observation failed: {e}");
                    break;
                }
            }
        }
        // A bench that came back early leaves the rest to be waited out.
        if let Some(left) = self.until_consult() {
            self.sleep(left).await;
        }
        Ok(())
    }
}

//! What the brain still does while the user has stopped tuning: nothing is
//! tried and nobody is asked, but a crash of the computer takes the kept
//! values back one step as it does at other times.

use std::time::Duration;

use aituner_ai::Lang;
use aituner_schema::Stage;

use super::Executor;
use super::reconcile::Reconciled;

impl Executor {
    pub(super) async fn stay_stopped(&mut self) {
        if !self.return_to_slot()
            && let Some(session) = &mut self.session
        {
            session.take_trial();
        }
        self.missing_knobs.clear();
        let settled = self.revert_trial_candidate().await;
        self.publish(Stage::Stopped, None);
        let heard = self.settle_crash().await;
        self.publish(Stage::Stopped, None);
        if settled && heard {
            self.inbox.wait().await;
        } else {
            // A knob that is not offered is asked for less and less often.
            let absent = self.next_absent_pause(Duration::MAX);
            self.sleep(absent.unwrap_or(self.cfg.hwd_retry)).await;
        }
    }

    /// Takes up once what the daemon logged before this brain began, as every
    /// step does while tuning is on, and the step back that a crash among it
    /// asks for. `false` while something of it is still to be done.
    async fn settle_crash(&mut self) -> bool {
        if self.session.is_none() || self.log_heard && self.owed_step_backs() == 0 {
            return true;
        }
        match self.hwd.status().await {
            Ok(status) => self.real_hardware = status.real_hardware,
            Err(e) => {
                eprintln!("brain: {e}");
                return false;
            }
        }
        if !self.real_hardware {
            return true;
        }
        match self.reconcile().await {
            Reconciled::Ready { .. } => {}
            Reconciled::Stopped => return true,
            Reconciled::Blocked(_) => {
                return self.log_heard && self.owed_step_backs() == 0;
            }
        }
        let free = self.settle_step_backs().await.is_ok();
        // The next crash is blamed on what this boot was seen with.
        if !self.seen_noted
            && let Ok(knobs) = self.hwd.knobs().await
        {
            self.note_seen(&knobs);
        }
        free && self.seen_noted && self.owed_step_backs() == 0
    }

    /// Notes a crash that the daemon told of while tuning is stopped, for the
    /// status.
    pub(super) fn note_stopped_crash(&mut self) {
        let owed = self.owed_step_backs() > 0;
        if self.real_hardware
            && let Some(session) = &mut self.session
            && session.user_stopped
        {
            let before = session.stopped_crash.unwrap_or(false);
            session.stopped_crash = Some(before || owed);
        }
    }

    /// What the status says of a crash while tuning is stopped.
    pub(super) fn stopped_crash_note(&self) -> Option<String> {
        let session = self.session.as_ref().filter(|s| s.user_stopped)?;
        let steps = session.stopped_crash?;
        let owed = !session.owed_step_backs.is_empty();
        let text = match (self.cfg.lang, steps, owed) {
            (Lang::Tr, true, false) => {
                "Bilgisayar çöktü ya da elektrik kesildi; buna yol açabilecek korunan değerler kendiliğinden bir adım geri alındı. Ayarlama hâlâ durdurulmuş durumda."
            }
            (Lang::Tr, true, true) => {
                "Bilgisayar çöktü ya da elektrik kesildi; buna yol açabilecek korunan değerler, donanım servisi kabul eder etmez kendiliğinden bir adım geri alınacak. Ayarlama hâlâ durdurulmuş durumda."
            }
            (Lang::Tr, false, _) => {
                "Bilgisayar çöktü ya da elektrik kesildi; korunan değerlerden hiçbirinin geri alınması gerekmedi. Ayarlama hâlâ durdurulmuş durumda."
            }
            (Lang::En, true, false) => {
                "The computer crashed or lost power; the kept values that may have caused it went back one step by themselves. Tuning is still stopped."
            }
            (Lang::En, true, true) => {
                "The computer crashed or lost power; the kept values that may have caused it go back one step by themselves as soon as the hardware service takes them. Tuning is still stopped."
            }
            (Lang::En, false, _) => {
                "The computer crashed or lost power; nothing that is kept had to go back. Tuning is still stopped."
            }
        };
        Some(text.to_owned())
    }
}

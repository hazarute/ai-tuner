//! Trials that end without having been carried out: what is recorded of them,
//! and what the model and the user are told.

use aituner_ai::{ConsultReason, Lang, NotRunReason, Rejected, TrialOutcome};

use super::{Executor, add_reason};
use crate::store::{PendingTrial, Untried};

/// From so many in a row on the status tells the user.
const TELL_THE_USER: u32 = 3;

impl Executor {
    /// Ends the pending trial, which is none of the slot and could not be
    /// carried out because of `why`. With `record` its values go into the
    /// history here. The model is asked at once the first time something keeps
    /// a trial from being tried; the next time it is no news, and it is read
    /// at the consultation that is due.
    pub(super) fn end_untried(&mut self, reason: ConsultReason, why: NotRunReason, record: bool) {
        let trial = self.session.as_mut().and_then(|s| s.take_trial());
        let Some(trial) = trial else {
            return;
        };
        self.tell_untried(&trial, why, record);
        if let Some(session) = &mut self.session {
            let untried = &mut session.untried;
            untried.in_a_row = untried.in_a_row.saturating_add(1);
            untried.why = Some(why);
            if !untried.told.contains(&why) {
                untried.told.push(why);
                add_reason(&mut session.pending_reasons, reason);
            }
        }
    }

    /// Records that `trial` ended without a verdict, and has the next
    /// consultation told why.
    pub(super) fn tell_untried(&mut self, trial: &PendingTrial, why: NotRunReason, record: bool) {
        if record {
            let was_on = trial.applied_ms.is_some() && !trial.apply_unconfirmed;
            let outcome = match was_on {
                true => TrialOutcome::Interrupted,
                false => TrialOutcome::Untested,
            };
            self.record_trials(&trial.changes, outcome);
            self.note_verdict(trial.candidate_id.as_deref());
        }
        let told = Rejected::TrialNotRun {
            values: trial.changes.clone(),
            why,
        };
        if let Some(session) = &mut self.session
            && !session.pending_rejections.contains(&told)
        {
            session.pending_rejections.push(told);
        }
    }

    /// Ends the pending trial over something that is not its doing, and that
    /// the model is told of anyway: it is recorded as not tried. A limit trial
    /// of the slot waits again.
    pub(super) fn end_waiting_trial(&mut self, why: NotRunReason) {
        if self.return_to_slot() || self.end_parked_by_error() {
            return;
        }
        let trial = self.session.as_mut().and_then(|s| s.take_trial());
        let Some(trial) = trial.filter(|_| self.real_hardware) else {
            return;
        };
        // What just failed late is no value that was not tried.
        let failed = self.session.as_ref().is_some_and(|s| {
            let mut tried = s.tried_co.iter().filter(|tried| tried.failed);
            tried.any(|tried| trial.changes.contains(&tried.change))
        });
        if !failed {
            self.tell_untried(&trial, why, true);
        }
    }

    /// A trial was carried out.
    pub(super) fn note_carried_out(&mut self) {
        self.broken_trials = 0;
        if let Some(session) = &mut self.session {
            session.untried = Untried::default();
        }
    }

    /// What the status says of trials that cannot be carried out, and of a
    /// trial that fits no pause of the user. The slot has a note of its own.
    pub(super) fn trial_trouble_note(&self) -> Option<String> {
        let session = self.session.as_ref().filter(|s| !s.user_stopped)?;
        let tr = self.cfg.lang == Lang::Tr;
        let untried = &session.untried;
        if let Some(why) = untried.why
            && untried.in_a_row >= TELL_THE_USER
        {
            let count = untried.in_a_row;
            let (why_tr, why_en) = cause(why);
            return Some(match tr {
                true => format!(
                    "Son {count} deneme yapılamadı: {why_tr}. Hiçbir değer bu yüzden başarısız sayılmadı; bu neden sürdükçe ayar ilerlemez."
                ),
                false => format!(
                    "The last {count} trials could not be carried out: {why_en}. No value counts as failed because of it, but tuning makes no progress while this goes on."
                ),
            });
        }
        let trial = session.trial.as_ref();
        let trial = trial.filter(|t| !t.limit_trial && t.returns.fits_none())?;
        let minutes = trial.returns.needed_minutes();
        Some(match tr {
            true => format!(
                "Bir denemenin sıradaki testi, bilgisayar boşta sayıldıktan sonra en az {minutes} dakika daha kullanılmamasını gerektiriyor; son molalar buna yetmedi."
            ),
            false => format!(
                "The next test of a trial needs the computer to stay unused for at least {minutes} more minutes once it counts as idle, and the last pauses were too short."
            ),
        })
    }
}

/// `why` in the user's words, in Turkish and in English.
fn cause(why: NotRunReason) -> (&'static str, &'static str) {
    match why {
        NotRunReason::Refused => (
            "donanım servisi değerleri almadı",
            "the hardware service did not take the values",
        ),
        NotRunReason::TakenBack => (
            "donanım servisi değerleri test sırasında geri aldı ya da test sırasında kapandı",
            "the hardware service took the values back during the test, or ended in it",
        ),
        NotRunReason::LoadFailed => (
            "test yükü çalıştırılamadı",
            "the test load could not be run",
        ),
        NotRunReason::LogUnreadable => (
            "sistemin hata kaydı okunamadı",
            "the system's error log could not be read",
        ),
        NotRunReason::NotSaved => (
            "program kendi kaydını yazamadı; disk dolu olabilir",
            "the program could not save its own state; the disk may be full",
        ),
        NotRunReason::NotKept => (
            "testler geçti ama donanım servisi değerleri kalıcı yapmadı",
            "the tests passed, but the hardware service did not keep the values",
        ),
        NotRunReason::NoTest => (
            "yapay zekânın planında bu değerler için bir test yok",
            "the model's plan has no test for these values",
        ),
        NotRunReason::FailedAtFactory => (
            "bilgisayar fabrika değerlerinde ölçüm yapılırken hata verdi",
            "the computer failed while it was measured at factory values",
        ),
        NotRunReason::NoAnswer => (
            "donanım servisi yanıt vermedi",
            "the hardware service did not answer",
        ),
        NotRunReason::ExamFailed => (
            "değerleri öneren yapay zekâ modeli sınavını geçemedi",
            "the model that proposed the values failed its exam",
        ),
        NotRunReason::ErrorLogged => (
            "deneme beklerken bir donanım hatası kaydedildi",
            "a hardware error was logged while the trial waited",
        ),
        NotRunReason::ComputerCrashed => (
            "deneme beklerken bilgisayar çöktü ya da elektrik kesildi",
            "the computer crashed or lost power while the trial waited",
        ),
    }
}

//! A limit trial on real hardware waits in a slot of its own and runs only
//! under the program's loads, while the user is away or when the user asks.
//! While it runs it is the pending trial like any other; what cuts it without
//! saying anything about its values puts it back.

use std::time::Duration;

use aituner_ai::{
    ConsultContext, ConsultReason, Known, Lang, NotRunReason, RejectReason, Rejected, TrialOutcome,
};
use aituner_schema::{KnobChange, KnobId, KnobState, Plan, Stage, TestMode, WaitReason};

use super::model::Blocked;
use super::slot_ends::is_unsorted_limit_trial;
use super::{Executor, add_reason, brake_refusal, has_urgent_reason, is_ceiling, is_limit_trial};
use crate::store::{LoadDeaths, MAX_LOAD_DEATHS, PendingTrial, Session};

/// What stands between a waiting limit trial and its start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Start {
    MissingKnob,
    /// The model has yet to hear of an error. Where it cannot, a request of
    /// the user to test now goes on without it.
    ErrorUntold,
    /// Its attempts could not be carried out: it waits until the user has been
    /// seen again, or asks for the test.
    HeldAfterBreak,
    /// Its tests ended without a result a few times: the next one waits.
    Paused,
    /// Its next run fits none of the last pauses of the user, and there is a
    /// test that may: that one goes first.
    GivesWay,
    WaitsForIdle,
    Now,
}

impl Executor {
    /// Whether `trial` is one that the slot holds or has given out.
    pub(super) fn is_slot_trial(&self, trial: &PendingTrial) -> bool {
        self.real_hardware && trial.limit_trial
    }

    /// Whether the pending trial is a limit trial of the slot.
    pub(super) fn running_limit_trial(&self) -> bool {
        self.session
            .as_ref()
            .and_then(|s| s.trial.as_ref())
            .is_some_and(|t| self.is_slot_trial(t))
    }

    /// Whether a limit trial may start now: the one rule for taking it out of
    /// the slot, for the waits that watch for it and for the apply.
    pub(super) fn may_start(&self) -> Start {
        if let Some(start) = self.start_whatever_else() {
            start
        } else if self.slot_pauses() {
            Start::Paused
        } else if self.slot_gives_way() {
            Start::GivesWay
        } else if self.gate.as_ref().is_some_and(|g| g.is_idle()) {
            Start::Now
        } else {
            Start::WaitsForIdle
        }
    }

    /// The part of [`Executor::may_start`] that other work has no say in.
    fn start_whatever_else(&self) -> Option<Start> {
        let untold = self
            .session
            .as_ref()
            .is_some_and(|s| has_urgent_reason(&s.pending_reasons));
        if !self.slot_missing.is_empty() {
            Some(Start::MissingKnob)
        } else if untold && !(self.test_now && self.model_is_shut()) {
            Some(Start::ErrorUntold)
        } else if self.test_now {
            Some(Start::Now)
        } else if self.slot_held {
            Some(Start::HeldAfterBreak)
        } else {
            None
        }
    }

    /// Whether a limit trial waits until the user was seen. The re-test of the
    /// kept values waits behind it, but not where its next try is put off.
    pub(super) fn slot_holds_retest(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| s.load_trial.is_some())
            && self.start_whatever_else() == Some(Start::HeldAfterBreak)
            && !self.slot_pauses()
    }

    /// Whether the waiting trial, which fits no pause of the user, lets the
    /// due re-test or another trial go first. Its own turn comes once they are
    /// done, which a longer pause has time for as well.
    fn slot_gives_way(&self) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        let waiting = session.load_trial.as_ref();
        if !waiting.is_some_and(|t| self.fits_no_pause(t)) {
            return false;
        }
        let other = session.trial.as_ref().is_some_and(|t| {
            !t.limit_trial
                && self.keeps_progress(t)
                && !t.returns.fits_none()
                && !self.trial_is_parked()
        });
        other || self.retest_goes_first()
    }

    pub(super) fn slot_pauses(&self) -> bool {
        let session = self.session.as_ref();
        let running = session.and_then(|s| s.trial.as_ref());
        let running = running.filter(|t| self.is_slot_trial(t));
        let trial = running.or(session.and_then(|s| s.load_trial.as_ref()));
        trial.is_some_and(|t| !self.trial_pause(&t.changes).is_zero())
    }

    /// [`Executor::may_start`] for the trial in the slot; `None` where none
    /// waits.
    pub(super) fn waiting_start(&self) -> Option<Start> {
        let session = self.session.as_ref()?;
        let waits = !session.user_stopped && session.plan.is_some() && session.load_trial.is_some();
        waits.then(|| self.may_start())
    }

    /// Sorts what a version without a slot left, before anything is applied.
    pub(super) fn adopt_limit_trials(&mut self, knobs: &[KnobState]) {
        if let Some(session) = &mut self.session
            && session.load_trial.is_none()
            && let Some(mut trial) = session
                .deferred_trial
                .take_if(|t| is_unsorted_limit_trial(t, knobs))
        {
            trial.limit_trial = true;
            trial.lacking_cores = None;
            trial.lacking_whole = None;
            session.load_trial = Some(trial);
        }
        self.sort_pending_limit_trial(knobs);
    }

    /// Takes the running limit trial off and lets it wait again. Its values
    /// are neither recorded nor blamed here. `false` where no limit trial of
    /// the slot is pending, and nothing is changed.
    pub(super) fn return_to_slot(&mut self) -> bool {
        if !self.running_limit_trial() {
            return false;
        }
        let Some(session) = &mut self.session else {
            return false;
        };
        let Some(mut trial) = session.take_trial() else {
            return false;
        };
        // Its values were taken and put to the test: what kept it from being
        // run is over, or shows again.
        if trial.applied_ms.is_some() && !trial.apply_unconfirmed {
            trial.not_run.why = None;
            trial.not_run.held = false;
        }
        trial.end_attempt(session.last_check_ms);
        trial.candidate_id = None;
        trial.apply_unconfirmed = false;
        trial.limit_kept.clear();
        trial.limit_factory.clear();
        trial.retests_co = false;
        // The slot is empty for as long as its trial runs.
        session.load_trial.get_or_insert(trial);
        self.go_reference = None;
        true
    }

    /// An attempt of the limit trial could not be carried out: it waits again
    /// and is not repeated at once, and after a few in a row not before the
    /// user has been seen or asks for the test. `held` like that, it gives no
    /// reason to ask at once: a consultation about it is made when one is due.
    pub(super) fn break_limit_trial(
        &mut self,
        reason: ConsultReason,
        why: NotRunReason,
        held: bool,
    ) {
        self.return_to_slot();
        self.hold_slot_back();
        self.test_now = false;
        let Some(session) = &mut self.session else {
            return;
        };
        if let Some(trial) = &mut session.load_trial {
            trial.not_run.why = Some(why);
            trial.not_run.held = held;
        }
        if held {
            self.slot_held = true;
            // A load that takes the daemon down each time may end the brain
            // with it. Other faults may be gone after a restart.
            session.slot_held = why == NotRunReason::TakenBack;
        } else {
            add_reason(&mut session.pending_reasons, reason);
        }
    }

    /// The user was seen or asks for the test: a limit trial that is held
    /// back over broken attempts may be tried again.
    pub(super) fn release_slot(&mut self) {
        self.slot_held = false;
        if let Some(session) = &mut self.session {
            session.slot_held = false;
        }
    }

    /// Drops the waiting trial where it may not be run any more.
    pub(super) fn drop_unwanted_limit_trial(&mut self) {
        let Some(session) = &self.session else {
            return;
        };
        let Some(trial) = &session.load_trial else {
            return;
        };
        if session.limit_trials_stopped {
            let changes = trial.changes.clone();
            self.record_trials(&changes, TrialOutcome::Untested);
            let refused = changes
                .into_iter()
                .filter(|c| is_ceiling(&c.knob))
                .map(|c| Rejected::Action {
                    knob: c.knob,
                    value: c.value,
                    reason: RejectReason::LimitTrialsStopped,
                });
            if let Some(session) = &mut self.session {
                session.pending_rejections.extend(refused);
                session.load_trial = None;
            }
        } else if matches!(self.has_failed_exam(), Ok(true)) {
            let trial = trial.clone();
            self.tell_untried(&trial, NotRunReason::ExamFailed, true);
            if let Some(session) = &mut self.session {
                session.load_trial = None;
            }
        }
    }

    /// Notes the knobs the pending trial is missing. While one is, the trial
    /// is kept where it is and the other work goes on.
    pub(super) fn note_parked_trial(&mut self, knobs: Option<&[KnobState]>) {
        let changes = self
            .session
            .as_ref()
            .filter(|_| self.real_hardware)
            .and_then(|s| s.trial.as_ref())
            // One that may be on the hardware is not parked: what the log
            // says of it is its own.
            .filter(|t| {
                t.applied_ms.is_none() && t.candidate_id.is_none() && !self.is_slot_trial(t)
            })
            .map(|t| t.changes.clone());
        match (changes, knobs) {
            (None, _) => self.trial_missing.clear(),
            (Some(changes), Some(knobs)) => {
                self.trial_missing = self.missing_of(&changes, knobs);
            }
            // Knobs that cannot be read leave what was known.
            (Some(_), None) => {}
        }
    }

    /// Whether the phase is held by its missing knobs `missing`: not where
    /// each of them is one a kept trial waits for and another knob of the
    /// phase can be worked on meanwhile.
    pub(super) fn missing_holds_phase(&self, missing: &[KnobId], offered: &[KnobState]) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        let waits = |knob: &KnobId| {
            let pending = session.trial.iter().chain(&session.load_trial);
            pending
                .chain(&session.held_trials)
                .any(|t| value_of(t, knob).is_some())
        };
        let others = session
            .plan
            .as_ref()
            .and_then(|plan| plan.phases.get(session.phase_index))
            .is_some_and(|phase| {
                phase.knobs.iter().any(|knob| {
                    !session.done_knobs.contains(knob)
                        && !waits(knob)
                        && offered.iter().any(|k| &k.spec.id == knob)
                })
            });
        !missing.is_empty() && !(others && missing.iter().all(waits))
    }

    /// What waits beside the pending trial: an error that the model has yet to
    /// hear of ends what waits for a knob; what was set aside is taken up
    /// again once the pending trial is free and the error told.
    pub(super) fn settle_set_aside(&mut self, knobs: Option<&[KnobState]>) {
        if self
            .session
            .as_ref()
            .is_some_and(|s| has_urgent_reason(&s.pending_reasons))
        {
            self.end_parked_trials(knobs);
            return;
        }
        let real = self.real_hardware;
        let Some(session) = &mut self.session else {
            return;
        };
        if session.trial.is_none()
            && let Some(at) = session.held_trials.iter().position(|t| {
                !real
                    || knobs.is_some_and(|knobs| {
                        t.changes
                            .iter()
                            .all(|c| knobs.iter().any(|k| k.spec.id == c.knob))
                    })
            })
        {
            session.trial = Some(session.held_trials.remove(at));
        }
    }

    /// Takes the waiting trial out of the slot if it may start now, setting a
    /// pending trial aside for it. With `model_blocked` the model cannot be
    /// asked, so only an error it has yet to hear of holds the trial;
    /// otherwise what it is to be told goes first. `true` when this used the
    /// step.
    pub(super) async fn start_limit_trial(&mut self, model_blocked: bool) -> bool {
        let may = if model_blocked {
            self.waiting_start() == Some(Start::Now)
        } else {
            self.limit_trial_ready()
        };
        if !may {
            return false;
        }
        // A broken attempt is not repeated at once. A wait that is over by now
        // takes nothing from the user's next absence.
        if let Some(at) = self.slot_not_before.take() {
            let left = Duration::from_millis(at.saturating_sub(self.clock.now_unix_ms()));
            if !left.is_zero() {
                self.sleep(left.min(self.cfg.hwd_retry)).await;
                return true;
            }
        }
        let knobs = match self.hwd.knobs().await {
            Ok(knobs) => knobs,
            Err(e) => {
                self.wait(self.hwd_blocked(&e)).await;
                return true;
            }
        };
        let changes: Vec<KnobChange> = self
            .session
            .as_ref()
            .and_then(|s| s.load_trial.as_ref())
            .map(|t| t.changes.clone())
            .unwrap_or_default();
        self.refresh_missing_knobs(&knobs);
        if self.misses_knob(&changes, &knobs) {
            self.hold_back(Blocked::after(
                WaitReason::KnobNotOffered,
                self.cfg.hwd_retry,
            ))
            .await;
            return true;
        }
        if self.inbox.is_pending() {
            return true;
        }
        self.take_out_of_slot();
        self.publish(Stage::Testing, None);
        true
    }

    /// The next attempt of the slot does not follow at once.
    pub(super) fn hold_slot_back(&mut self) {
        let wait = u64::try_from(self.cfg.hwd_retry.as_millis()).unwrap_or(u64::MAX);
        self.slot_not_before = Some(self.clock.now_unix_ms().saturating_add(wait));
    }

    /// Makes the waiting trial the pending one.
    pub(super) fn take_out_of_slot(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(trial) = session.load_trial.take() else {
            return;
        };
        if let Some(mut other) = session.take_trial() {
            // A test of a trial that was put off goes back to being put off.
            if std::mem::take(&mut other.idle_test) && session.deferred_trial.is_none() {
                session.deferred_trial = Some(other);
            } else {
                session.held_trials.push(other);
            }
        }
        session.trial = Some(trial);
        self.idle_proven.clear();
        // The trial that waited for a knob is not the pending one now.
        self.trial_missing.clear();
    }

    /// Whether the waiting limit trial is the next thing to run: it may
    /// start, and what the model is to be told does not come first.
    pub(super) fn limit_trial_ready(&self) -> bool {
        self.waiting_start() == Some(Start::Now)
            && self
                .session
                .as_ref()
                .is_some_and(|s| s.pending_reasons.is_empty())
    }

    /// Whether no scheduled consultation is to be made: a limit trial waits,
    /// and there is nothing else to decide meanwhile. In idle-only mode no
    /// other trial runs sooner than it, and where it holds every knob of the
    /// phase that is left there is nothing to ask about. That it is held
    /// because it could not be run is something to decide about, once.
    pub(super) fn quiet_while_waiting(&self) -> bool {
        if matches!(self.waiting_start(), None | Some(Start::MissingKnob)) {
            return false;
        }
        let Some(session) = &self.session else {
            return false;
        };
        let Some(trial) = &session.load_trial else {
            return false;
        };
        if session.plan.is_none() || trial.not_run.asks_for_a_consultation() || trial.returns.tell {
            return false;
        }
        session.test_mode == TestMode::IdleOnly || phase_waits_in_slot(session)
    }

    /// What the status says of the waiting limit trial: whether it could not be
    /// run, what it waits for and what runs it. `None` where none waits, or a
    /// knob of it is missing, which the status names.
    pub(super) fn limit_trial_note(&self) -> Option<String> {
        let Some(start) = self.waiting_start() else {
            return self.unmeasured_note();
        };
        if start == Start::MissingKnob {
            return None;
        }
        let session = self.session.as_ref()?;
        let waiting = session.load_trial.as_ref()?;
        let failed = start == Start::HeldAfterBreak || waiting.not_run.why.is_some();
        let state = match failed {
            true => (
                "Bir sınır denemesi yapılamadı.",
                "A limit trial could not be run.",
            ),
            false => ("Bir sınır denemesi bekliyor.", "A limit trial waits."),
        };
        let next = if start == Start::ErrorUntold {
            if session.test_mode == TestMode::IdleOnly && self.gate.is_none() {
                // The model is asked nothing there.
                (
                    "Modele henüz bildirilmemiş bir hata var; yalnız boştayken test etme modunda bu bilgisayarda modele sorulamadığı için denemeyi yalnız \"şimdi test et\" çalıştırır. Normal kullanım modunda başlatırsanız yeni bir plan yapılır.",
                    "An error has yet to be reported to the model, which cannot be asked on this computer in idle-only mode, so only \"test now\" runs the trial. A start in normal-use mode makes a new plan.",
                )
            } else if self.model_is_shut() {
                (
                    "Modele henüz bildirilmemiş bir hata var ve model şu anda soruları yanıtlamıyor; o zamana kadar denemeyi yalnız \"şimdi test et\" çalıştırır.",
                    "An error has yet to be reported to the model, which cannot be asked now; until it can, only \"test now\" runs the trial.",
                )
            } else {
                (
                    "Modele henüz bildirilmemiş bir hata var; model onu duyduktan sonra sıra denemeye gelir.",
                    "An error has yet to be reported to the model, and the trial runs after that.",
                )
            }
        } else if self.gate.is_none() {
            (
                "Bu bilgisayarda ne zaman uzakta olduğunuz anlaşılamadığı için onu yalnız \"şimdi test et\" dener.",
                "This computer cannot tell when you are away, so only \"test now\" tests it.",
            )
        } else if start == Start::HeldAfterBreak {
            (
                "Bekleyen deneme, bilgisayarı yeniden kullanıp bıraktığınızda ya da \"şimdi test et\" dediğinizde başlatılır.",
                "The waiting one is started after you have been back at the computer and left it, or on \"test now\".",
            )
        } else if start == Start::Paused && self.overheated(&waiting.changes) {
            (
                "Son sınamasında sıcaklık sınırı aşıldı; gittikçe uzayan, en çok altı saatlik aralarla yeniden denenir. \"Şimdi test et\" onu hemen çalıştırır.",
                "Its last test exceeded the temperature limit, so it is tried again after longer and longer pauses of up to six hours. \"Test now\" runs it at once.",
            )
        } else if start == Start::Paused {
            (
                "Sınaması hiçbir şey başarısız olmadan yarıda kaldı; gittikçe uzayan, en çok altı saatlik aralarla kendiliğinden yeniden denenir. \"Şimdi test et\" onu hemen çalıştırır.",
                "Its test was cut short although nothing failed, and is tried again by itself after longer and longer pauses of up to six hours. \"Test now\" runs it at once.",
            )
        } else if waiting.returns.fits_none() {
            let minutes = waiting.returns.needed_minutes();
            let what = match waiting.returns.own {
                true => ("Programın kendi ölçümü", "The program's own measurement"),
                false => ("Sıradaki testi", "Its next test"),
            };
            return Some(match self.cfg.lang {
                Lang::Tr => format!(
                    "{} {}, bilgisayar boşta sayıldıktan sonra en az {minutes} dakika daha kullanılmamasını gerektiriyor; son molalar buna yetmedi. \"Şimdi test et\" onu hemen çalıştırır.",
                    state.0, what.0
                ),
                Lang::En => format!(
                    "{} {} needs the computer to stay unused for at least {minutes} more minutes once it counts as idle, and the last pauses were too short. \"Test now\" runs it at once.",
                    state.1, what.1
                ),
            });
        } else {
            (
                "Başlamak için bilgisayarın boşta kalmasını bekler. \"Şimdi test et\" onu hemen çalıştırır.",
                "It is run once the computer is idle. \"Test now\" runs it at once.",
            )
        };
        let text = match self.cfg.lang {
            Lang::Tr => format!("{} {}", state.0, next.0),
            Lang::En => format!("{} {}", state.1, next.1),
        };
        Some(text)
    }

    /// Whether a limit trial waits to be tested, which a request to test now
    /// is answered by.
    pub(super) fn limit_trial_waits(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| !s.user_stopped && s.load_trial.is_some())
    }
}

/// Whether the waiting limit trial holds every knob of the current phase that
/// is not finished: until it is judged there is nothing to decide there.
pub(super) fn phase_waits_in_slot(session: &Session) -> bool {
    let phase = session.plan.as_ref();
    let phase = phase.and_then(|plan| plan.phases.get(session.phase_index));
    let (Some(phase), Some(trial)) = (phase, &session.load_trial) else {
        return false;
    };
    phase
        .knobs
        .iter()
        .filter(|k| !session.done_knobs.contains(k))
        .all(|k| value_of(trial, k).is_some())
}

/// The value that `trial` has for `knob`.
fn value_of(trial: &PendingTrial, knob: &KnobId) -> Option<i32> {
    trial
        .changes
        .iter()
        .find(|c| &c.knob == knob)
        .map(|c| c.value)
}

/// Whether `changes` replace the `waiting` trial: one of them is another value
/// for a limit of it.
fn replaces<'a>(changes: impl IntoIterator<Item = &'a KnobChange>, waiting: &PendingTrial) -> bool {
    changes.into_iter().any(|c| {
        is_ceiling(&c.knob) && value_of(waiting, &c.knob).is_some_and(|value| value != c.value)
    })
}

/// What a decision proposes, against the limit trial that waits.
pub(super) struct Proposal<'a> {
    /// The values a trial would be made of; emptied where none is to be.
    pub(super) changes: &'a mut Vec<KnobChange>,
    /// The knobs among them that are finished once they pass.
    pub(super) done_after: &'a mut Vec<KnobId>,
    /// Values named that are kept already.
    pub(super) kept: &'a [KnobChange],
    pub(super) knobs: &'a [KnobState],
    pub(super) max_slowdown_pct: Option<u32>,
}

/// Judges `proposal` against the waiting trial, so that there are never two:
/// the same values keep it, another value of one of its limit knobs replaces
/// it, and any other limit trial, or one with a knob of it, is refused. What
/// is returned is told to the model and is no reason to ask it again at once.
pub(super) fn judge_waiting(session: &mut Session, proposal: Proposal<'_>) -> Vec<Rejected> {
    let Proposal {
        changes,
        done_after,
        kept,
        knobs,
        max_slowdown_pct,
    } = proposal;
    let Some(waiting) = &mut session.load_trial else {
        return Vec::new();
    };
    if replaces(changes.iter().chain(kept), waiting) {
        let dropped: Vec<KnobId> = waiting
            .changes
            .iter()
            .filter(|w| !changes.iter().any(|c| c.knob == w.knob))
            .map(|w| w.knob.clone())
            .collect();
        session.load_trial = None;
        return match dropped.is_empty() {
            true => Vec::new(),
            false => vec![Rejected::WaitingTrialDropped { knobs: dropped }],
        };
    }
    let same = changes
        .iter()
        .all(|c| value_of(waiting, &c.knob) == Some(c.value))
        && changes.iter().any(|c| is_ceiling(&c.knob));
    if same {
        waiting.max_slowdown_pct = max_slowdown_pct;
        changes.clear();
        // To finish one of its limits there is no reason to ask again later.
        for knob in done_after.drain(..) {
            if !waiting.done_after.contains(&knob) {
                waiting.done_after.push(knob);
            }
        }
        return Vec::new();
    }
    let shares = changes.iter().any(|c| value_of(waiting, &c.knob).is_some());
    if !shares && !is_limit_trial(changes, knobs) {
        return Vec::new();
    }
    let refused = changes
        .drain(..)
        .map(|c| trial_waits(c.knob.clone(), c.value, done_after.contains(&c.knob)))
        .collect();
    done_after.clear();
    refused
}

/// The refusal of a value because a limit trial waits.
pub(super) fn trial_waits(knob: KnobId, value: i32, marked_done: bool) -> Rejected {
    let reason = RejectReason::TrialWaits;
    match marked_done {
        true => Rejected::MarkDone {
            knob,
            value,
            reason,
        },
        false => Rejected::Action {
            knob,
            value,
            reason,
        },
    }
}

/// The trial that `changes` make, and the values among them that are only
/// named: all are tried where one of them is not kept yet, and otherwise those
/// of which it is yet to be learnt what they cost.
pub(super) fn to_be_tried(
    changes: Vec<KnobChange>,
    knobs: &[KnobState],
    known: Option<&Known<'_>>,
) -> (Vec<KnobChange>, Vec<KnobChange>) {
    let kept = |c: &KnobChange| {
        let state = knobs.iter().find(|k| k.spec.id == c.knob);
        state.is_some_and(|k| k.lkg == c.value)
    };
    if !changes.iter().all(kept) {
        return (changes, Vec::new());
    }
    changes
        .into_iter()
        .partition(|c| known.is_some_and(|known| known.may_try_kept(knobs, &c.knob)))
}

/// Why `plan` may not go on without the limits among `knobs` that it has no
/// phase for: where they are kept they may not be finished. One that is not
/// offered is none of `knobs`. The values in `deaths` that ended the program
/// each time cannot be tried.
pub(super) fn left_out_unfinished(
    plan: &Plan,
    knobs: impl Iterator<Item = KnobId>,
    offered: &[KnobState],
    known: &Known<'_>,
    deaths: &[LoadDeaths],
) -> Vec<String> {
    let ends_program = |knob: &KnobId| -> Vec<i32> {
        let its = deaths.iter().filter(|d| d.deaths >= MAX_LOAD_DEATHS);
        let its = its.flat_map(|d| &d.changes).filter(|c| &c.knob == knob);
        its.map(|c| c.value).collect()
    };
    knobs
        .filter(|knob| !plan.phases.iter().any(|phase| phase.knobs.contains(knob)))
        .filter_map(|knob| known.leaving_out_refusal(offered, &knob, &ends_program(&knob)))
        .collect()
}

/// Whether the revised `plan` may be taken up: it has a phase for every
/// offered knob of the trial that waits once the decision is taken, which is
/// the limit trial made of the `proposed` values where there is none yet or
/// they replace the one there is. What is only named (see [`to_be_tried`]) and
/// what the brake refuses is in no trial. A waiting trial with a knob that is
/// not offered and that the plan leaves out is dropped. What is to be told goes
/// into `told`. It also keeps each limit that may not be finished: a refusal
/// over that goes into `rejected`.
pub(super) fn plan_keeps_waiting(
    session: &mut Session,
    plan: &Plan,
    proposed: &[KnobChange],
    context: &ConsultContext,
    known: Option<&Known<'_>>,
    told: &mut Vec<Rejected>,
    rejected: &mut Vec<Rejected>,
) -> bool {
    let (knobs, real_hardware) = (&context.knobs[..], context.real_hardware);
    let braked = brake_refusal(session, real_hardware, proposed, knobs);
    let proposed: Vec<KnobChange> = proposed
        .iter()
        .filter(|c| !braked.iter().any(|(refused, _)| refused == *c))
        .cloned()
        .collect();
    let waiting = session.load_trial.as_ref();
    let waiting = waiting.filter(|waiting| !replaces(&proposed, waiting));
    let needed: Vec<KnobId> = match waiting {
        Some(waiting) => waiting.changes.iter().map(|c| c.knob.clone()).collect(),
        None => {
            // As the decision makes its trial.
            let (tried, _) = to_be_tried(proposed, knobs, known);
            match real_hardware && is_limit_trial(&tried, knobs) {
                true => tried.into_iter().map(|c| c.knob).collect(),
                false => Vec::new(),
            }
        }
    };
    let left_out: Vec<KnobId> = needed
        .into_iter()
        .filter(|knob| !plan.phases.iter().any(|phase| phase.knobs.contains(knob)))
        .collect();
    let offered: Vec<&str> = left_out
        .iter()
        .filter(|knob| knobs.iter().any(|k| &&k.spec.id == knob))
        .map(KnobId::as_str)
        .collect();
    if !offered.is_empty() {
        told.push(Rejected::PlanRevision {
            issues: vec![format!(
                "trial_waits: the waiting limit trial needs {}; keep each of them in a phase. \
                 The phases may be reordered so that work on other knobs goes on.",
                offered.join(", ")
            )],
        });
        return false;
    }
    if let (Some(known), Some(old)) = (known, &session.plan) {
        let planned = old.phases.iter().flat_map(|phase| phase.knobs.clone());
        let issues = left_out_unfinished(plan, planned, knobs, known, &session.load_deaths);
        if !issues.is_empty() {
            rejected.push(Rejected::PlanRevision { issues });
            return false;
        }
    }
    if !left_out.is_empty() && session.load_trial.take().is_some() {
        told.push(Rejected::WaitingTrialDropped { knobs: left_out });
    }
    true
}

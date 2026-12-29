//! Loads that end the program or the hardware daemon while the computer goes
//! on. That is no failure of a value, and nothing is blamed for it, but the
//! next try may end the same way: the tries are counted in the stored session,
//! and after a few the load is not started again by itself. One that ends
//! without a result again and again although nothing dies is started less and
//! less often.

use std::time::Duration;

use aituner_ai::{ConsultReason, Lang, NotRunReason, Stopped, TrialOutcome};
use aituner_platform::KernelError;
use aituner_schema::{Event, EventKind, KnobChange, Status};

use super::{Executor, add_reason, gpu_raises_stopped, is_ceiling};
use crate::bench::{BenchError, BenchRun, CancelToken, Observation, TestBench};
use crate::store::{LoadDeaths, LoadMark, MAX_LOAD_DEATHS, PendingTrial, Repeats, Session};

/// Whether `a` and `b` are the same values, in whatever order.
pub(super) fn same_changes(a: &[KnobChange], b: &[KnobChange]) -> bool {
    a.len() == b.len() && a.iter().all(|change| b.contains(change))
}

/// Whether a trial of `changes` is held because its loads ended the program.
/// One that waits in the slot is kept there, and is not refused.
pub(super) fn held_after_deaths(session: &Session, changes: &[KnobChange]) -> bool {
    let waits = session
        .load_trial
        .as_ref()
        .is_some_and(|t| same_changes(&t.changes, changes));
    let mut held = session.load_deaths.iter().filter(|d| d.held);
    !waits && held.any(|d| same_changes(&d.changes, changes))
}

/// Whether `trial` put a limit to factory, changed no other limit to another
/// value and moved nothing else away from factory, so that none of its values
/// is why the computer overheated. What is
/// merely kept does not matter: limits kept lower and an undervolt only make
/// less heat, and a boost kept above factory may have a phase of its own, so
/// that it cannot be put back in the same trial.
fn at_factory_limits(trial: &PendingTrial) -> bool {
    // Off the hardware again, only the attempt has what it was judged by.
    let factory = match &trial.attempt {
        Some(attempt) if trial.limit_factory.is_empty() => &attempt.factory,
        _ => &trial.limit_factory,
    };
    let to_factory = |c: &KnobChange| factory.get(&c.knob) == Some(&c.value);
    let stays = |c: &KnobChange| trial.base.get(&c.knob) == Some(&c.value);
    let nearer = |c: &KnobChange| {
        let (factory, base) = (factory.get(&c.knob), trial.base.get(&c.knob));
        factory.zip(base).is_some_and(|(&factory, base)| {
            (factory.min(*base)..=factory.max(*base)).contains(&c.value)
        })
    };
    let mut changes = trial.changes.iter();
    changes
        .clone()
        .any(|c| is_ceiling(&c.knob) && to_factory(c) && !stays(c))
        && changes.all(|c| to_factory(c) || stays(c) || !is_ceiling(&c.knob) && nearer(c))
}

/// Whether a trip among `events` found a fan slower than factory.
pub(super) fn slow_fan_in<'a>(events: impl IntoIterator<Item = &'a Event>) -> bool {
    events
        .into_iter()
        .any(|e| matches!(&e.kind, EventKind::ThermalTrip { cooling, .. } if !cooling.is_empty()))
}

/// How the program or the daemon ended while the computer went on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ended {
    /// In the middle of its work.
    Killed,
    /// As it was told to, with the candidate taken back first.
    Orderly,
}

/// What a load tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LoadOf {
    /// The pending trial, or the reference it is compared with.
    Trial,
    /// The values that are kept.
    Retest,
    /// The computer as it is, before there is a plan.
    Baseline,
    /// What the kept values gain, which counts its tries itself.
    Gain,
}

/// A run that may be made, once. Only [`Executor::begin_load`] gives one, so
/// that no load begins which is not on record.
pub(super) struct Marked(BenchRun);

/// The bench, which runs nothing but what is [`Marked`].
pub(super) struct Bench(Box<dyn TestBench>);

impl Bench {
    pub(super) fn new(bench: Box<dyn TestBench>) -> Self {
        Self(bench)
    }

    pub(super) async fn run(
        &mut self,
        run: Marked,
        cancel: CancelToken,
    ) -> Result<Observation, BenchError> {
        self.0.run(&run.0, cancel).await
    }

    pub(super) async fn errors_since(
        &mut self,
        since_unix_ms: u64,
    ) -> Result<Vec<KernelError>, BenchError> {
        self.0.errors_since(since_unix_ms).await
    }

    pub(super) fn boot_id(&self) -> Option<String> {
        self.0.boot_id()
    }
}

impl Executor {
    /// Stores that `run` begins. `None` if it cannot be stored: the load is
    /// not made then, as nothing would tell that the program ended in it.
    pub(super) fn begin_load(&mut self, run: &BenchRun, of: LoadOf) -> Option<Marked> {
        let marked = Marked(run.clone());
        if !self.real_hardware || !run.load {
            return Some(marked);
        }
        let boot = self.bench.boot_id();
        if let Some(session) = &mut self.session {
            session.loading = Some(LoadMark {
                retest: of == LoadOf::Retest,
                baseline: of == LoadOf::Baseline,
                gain: of == LoadOf::Gain,
                kind: run.kind,
                cpu: run.cpu,
                boot,
                over: false,
            });
        }
        let saved = self.save();
        if !saved && let Some(session) = &mut self.session {
            session.loading = None;
        }
        saved.then_some(marked)
    }

    /// The run is over and the program is there to see it, whatever cut it.
    pub(super) fn end_load(&mut self) {
        if let Some(session) = &mut self.session
            && session.loading.take().is_some()
        {
            self.save();
        }
    }

    /// The run is over: whether the daemon ended in it is told by its next
    /// answer, or by the next reconciliation.
    pub(super) fn load_is_over(&mut self) {
        let mark = self.session.as_mut().and_then(|s| s.loading.as_mut());
        if let Some(mark) = mark {
            mark.over = true;
            self.save();
        }
    }

    /// Whether `status` tells of a start of the daemon in this boot that
    /// followed no shutdown and was not known before.
    pub(super) fn daemon_was_killed(&self, status: &Status) -> bool {
        let known = self.session.as_ref().map(|s| &s.unclean_start_id);
        self.heard_in_this_boot()
            && known.is_some_and(|known| {
                known.is_some()
                    && status.unclean_start_id.is_some()
                    && *known != status.unclean_start_id
            })
    }

    /// Takes the mark of a load that the program or the daemon ended in, if
    /// there is one. It is none where the computer `crashed`, or was started
    /// again since: what that means is told by the daemon. Only the baseline
    /// tests no value that a crash could be blamed on, and counts it too.
    pub(super) fn take_deadly_load(&mut self, crashed: bool, killed: bool) -> Option<LoadMark> {
        let mark = self.session.as_mut()?.loading.take()?;
        let boot = self.bench.boot_id();
        let other_boot = mark.boot.is_some() && boot.is_some() && mark.boot != boot;
        let its = mark.baseline || (!crashed && !other_boot);
        (self.real_hardware && its && (killed || !mark.over)).then_some(mark)
    }

    /// The program, the daemon or the computer ended in a load of the baseline.
    pub(super) fn count_baseline_death(&mut self) {
        if let Some(session) = &mut self.session {
            session.baseline_deaths = session.baseline_deaths.saturating_add(1);
        }
        if self.baseline_ends_program() {
            eprintln!("brain: planning without a baseline, which ended the program each time");
        }
    }

    /// Whether the baseline is not measured again by itself, because its loads
    /// ended the program a few times.
    pub(super) fn baseline_ends_program(&self) -> bool {
        let deaths = self.session.as_ref().map_or(0, |s| s.baseline_deaths);
        self.real_hardware && deaths >= MAX_LOAD_DEATHS
    }

    /// What is counted of the tries of `changes`.
    fn tries_of(&mut self, changes: &[KnobChange]) -> Option<&mut LoadDeaths> {
        let tries = &mut self.session.as_mut()?.load_deaths;
        let known = tries.iter().position(|d| same_changes(&d.changes, changes));
        let at = known.unwrap_or_else(|| {
            tries.push(LoadDeaths {
                changes: changes.to_vec(),
                ..LoadDeaths::default()
            });
            tries.len() - 1
        });
        tries.get_mut(at)
    }

    /// Counts a try of `changes` that ended with the program or the daemon,
    /// and holds them after a few. Returns whether they are held.
    fn count_death(&mut self, changes: &[KnobChange]) -> bool {
        let Some(tries) = self.tries_of(changes) else {
            return false;
        };
        tries.deaths = tries.deaths.saturating_add(1);
        tries.held = tries.deaths >= MAX_LOAD_DEATHS;
        tries.held
    }

    /// The tests of `changes` came `far`, in finished runs that are stored.
    /// Only farther than ever before is progress, which begins the count anew:
    /// what voids the runs at each start has the same ones made again.
    pub(super) fn note_progress(&mut self, changes: &[KnobChange], far: usize) {
        if self.real_hardware
            && let Some(tries) = self.tries_of(changes)
            && far > tries.furthest
        {
            tries.furthest = far;
            tries.deaths = 0;
            tries.repeats = Repeats::default();
        }
    }

    /// The test of `changes` ended without a result and with nothing to blame.
    /// `true` if the model is to hear of it.
    fn note_repeat(&mut self, changes: &[KnobChange], told: bool) -> bool {
        let now = self.clock.now_unix_ms();
        self.tries_of(changes).is_some_and(|tries| {
            tries.repeats.told |= told;
            tries.repeats.note(now)
        })
    }

    /// The daemon was stopped in an orderly way under the test of `changes`, or
    /// under the reference measured for it. A limit trial that waits says so
    /// for as long as it goes on.
    pub(super) fn note_orderly_end(&mut self, changes: &[KnobChange]) {
        let tell = self.note_repeat(changes, false);
        let goes_on = self.tries_of(changes).is_some_and(|t| t.repeats.go_on());
        let Some(session) = &mut self.session else {
            return;
        };
        if let Some(trial) = &mut session.load_trial
            && goes_on
            && same_changes(&trial.changes, changes)
        {
            trial.not_run.why = Some(NotRunReason::TakenBack);
        }
        if tell {
            add_reason(&mut session.pending_reasons, ConsultReason::Interrupted);
        }
    }

    /// The daemon reported something that says nothing about the `changes` it
    /// ended the test of. A report that is news has the model asked already.
    pub(super) fn note_foreign_end(&mut self, changes: &[KnobChange]) {
        let reasons = self.session.as_ref().map(|s| &s.pending_reasons);
        let told = reasons.is_some_and(|r| r.contains(&ConsultReason::ErrorEvent));
        if self.note_repeat(changes, told)
            && let Some(session) = &mut self.session
        {
            add_reason(&mut session.pending_reasons, ConsultReason::Interrupted);
        }
    }

    /// The computer overheated under `trial`, which ends it. The same values
    /// may be proposed again, and wait longer each time before they are tried.
    /// What overheats with one limit may do so with every other one, factory
    /// too: the first time, the speed at factory is measured anew for the next
    /// limit trial. A computer that fails there, or in a trial that is at
    /// factory limits, has limit trials stopped. `slow_fan` says that a fan was
    /// slower than factory.
    pub(super) fn record_overheat(&mut self, trial: &PendingTrial, slow_fan: bool) {
        self.record_trials(&trial.changes, TrialOutcome::Thermal);
        self.note_limit_verdict(trial);
        if !self.real_hardware {
            return;
        }
        let now = self.clock.now_unix_ms();
        if let Some(tries) = self.tries_of(&trial.changes) {
            tries.repeats.note_overheat(now);
        }
        if !trial.limit_trial {
            return;
        }
        if let Some(session) = &mut self.session
            && !std::mem::replace(&mut session.speed.remeasured_over_heat, true)
        {
            self.go_reference = None;
            session.speed.reference = None;
            session.speed.half_reference = None;
        }
        if !slow_fan && at_factory_limits(trial) {
            self.count_factory_failure(TrialOutcome::Thermal);
        }
    }

    /// Whether the last test of `changes` overheated the computer.
    pub(super) fn overheated(&self, changes: &[KnobChange]) -> bool {
        let tries = self.session.as_ref().map(|s| &s.load_deaths);
        tries.is_some_and(|t| {
            t.iter()
                .any(|d| d.repeats.hot && same_changes(&d.changes, changes))
        })
    }

    fn pause_left(&self, repeats: &Repeats) -> Duration {
        let first = u64::try_from(self.cfg.hwd_retry.as_millis()).unwrap_or(u64::MAX);
        Duration::from_millis(repeats.left_ms(self.clock.now_unix_ms(), first))
    }

    /// How long the next test of `changes` still waits because the last ones
    /// ended without a result or overheated the computer.
    pub(super) fn trial_pause(&self, changes: &[KnobChange]) -> Duration {
        let tries = self.session.as_ref().map(|s| &s.load_deaths);
        let its = tries.and_then(|t| t.iter().find(|d| same_changes(&d.changes, changes)));
        its.map_or(Duration::ZERO, |tries| self.pause_left(&tries.repeats))
    }

    /// Whether the model is to be asked before the pending trial, which fits no
    /// pause of the user, is tried again: over the trial, or because the time
    /// of a question or a reason for one has come as it would without the
    /// trial. It goes on where the model cannot be asked.
    pub(super) fn trial_asks(&mut self) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        let tells = session.trial.as_ref().is_some_and(|t| t.returns.tell);
        let due = match tells {
            true => self.consult_due(),
            false => self.stuck_trial().is_some() && self.consult_wanted(),
        };
        let reasons = !session.pending_reasons.is_empty();
        let reasons = reasons && (tells || self.stuck_trial().is_some());
        (due || reasons) && self.model_still_blocked().is_none()
    }

    /// Whether the pending trial waits like that. It stands aside meanwhile.
    pub(super) fn trial_pauses(&self) -> bool {
        let trial = self.session.as_ref().and_then(|s| s.trial.as_ref());
        trial.is_some_and(|t| !self.trial_pause(&t.changes).is_zero())
    }

    /// The time until the first of the trials that wait like that may go on.
    pub(super) fn until_pause_ends(&self) -> Option<Duration> {
        let session = self.session.as_ref()?;
        let trials = session.trial.iter().chain(&session.load_trial);
        let trials = trials.chain(&session.deferred_trial);
        let pauses = trials.map(|t| self.trial_pause(&t.changes));
        pauses.filter(|pause| !pause.is_zero()).min()
    }

    /// The baseline could not be measured, and nothing died.
    pub(super) fn note_baseline_repeat(&mut self) {
        let now = self.clock.now_unix_ms();
        if self.real_hardware
            && let Some(session) = &mut self.session
        {
            session.baseline_repeats.note(now);
        }
    }

    pub(super) fn baseline_pause(&self) -> Duration {
        let session = self.session.as_ref();
        session.map_or(Duration::ZERO, |s| self.pause_left(&s.baseline_repeats))
    }

    /// Whether the baseline is done without because it could not be measured
    /// again and again.
    pub(super) fn baseline_failed(&self) -> bool {
        let session = self.session.as_ref();
        self.real_hardware && session.is_some_and(|s| s.baseline_repeats.go_on())
    }

    /// The user asks for a test: nothing waits out its pause.
    pub(super) fn end_pauses(&mut self) {
        if let Some(session) = &mut self.session {
            for tries in &mut session.load_deaths {
                tries.repeats.since_ms = None;
            }
            session.baseline_repeats.since_ms = None;
        }
    }

    /// The values passed their tests: nothing is counted of them any more.
    pub(super) fn forget_deaths(&mut self, changes: &[KnobChange]) {
        if let Some(session) = &mut self.session {
            session
                .load_deaths
                .retain(|d| !same_changes(&d.changes, changes));
        }
    }

    /// The program or the daemon ended under the test of `changes`, which
    /// failed nothing: it is begun again, with nobody asked. Its load may be
    /// what ends them, so after a few times a limit trial is held and any
    /// other ends. An orderly end is no doing of the load: it holds nothing,
    /// and only has the next try wait.
    pub(super) fn repeat_after_end(&mut self, how: Ended, changes: &[KnobChange]) {
        let held = how == Ended::Killed && self.count_death(changes);
        let Some(session) = &self.session else {
            return;
        };
        // What the daemon reported beside it may have put the trial back into
        // the slot, or ended it.
        let of = |trial: &PendingTrial| same_changes(&trial.changes, changes);
        if session.trial.is_none() && session.load_trial.as_ref().is_some_and(of) {
            self.take_out_of_slot();
        }
        let Some(trial) = self.session.as_ref().and_then(|s| s.trial.clone()) else {
            return;
        };
        let orderly = how == Ended::Orderly;
        if !held && trial.idle_test {
            self.defer_unfinished_idle_trial();
            if orderly {
                self.note_orderly_end(changes);
            }
            return;
        }
        // The reference is measured before the trial has a candidate.
        if trial.candidate_id.is_some() {
            self.record_trials(&trial.changes, TrialOutcome::Interrupted);
            self.note_verdict(trial.candidate_id.as_deref());
        }
        let (reason, why) = (ConsultReason::Interrupted, NotRunReason::TakenBack);
        match (self.running_limit_trial(), held) {
            (true, true) => self.break_limit_trial(reason, why, true),
            (true, false) => {
                self.return_to_slot();
                self.hold_slot_back();
            }
            (false, true) if trial.candidate_id.is_some() => self.break_recorded(reason, why),
            (false, true) => self.break_trial(reason, why),
            (false, false) => self.retire_attempt(),
        }
        if orderly {
            self.note_orderly_end(changes);
        }
    }

    /// The program or the daemon ended in the load `mark` of the re-test. It
    /// stays due, and after a few times it waits like one whose loads cannot
    /// be run.
    pub(super) fn count_retest_death(&mut self, mark: &LoadMark) {
        let now = self.clock.now_unix_ms();
        let Some(session) = &mut self.session else {
            return;
        };
        let hold = &mut session.co_recheck_hold;
        hold.load_failed(mark.kind, mark.cpu);
        hold.deaths = hold.deaths.saturating_add(1);
        if hold.deaths < MAX_LOAD_DEATHS {
            return;
        }
        eprintln!("brain: the program or the daemon ended {MAX_LOAD_DEATHS} times in the re-test");
        hold.since_ms = Some(now);
        if hold.note_not_run() {
            add_reason(&mut session.pending_reasons, ConsultReason::ErrorEvent);
        }
    }

    /// What the brake refuses for now, for the model. The rules it is told only
    /// name it on real hardware.
    pub(super) fn what_is_stopped(&self, session: &Session) -> Stopped {
        if !self.real_hardware {
            return Stopped::default();
        }
        let held = session.load_deaths.iter().map(|d| &d.changes);
        Stopped {
            limit_trials_stopped: session.limit_trials_stopped,
            boost_raises_stopped: session.boost_plateau,
            gpu_power_raises_stopped: gpu_raises_stopped(session),
            held_trials: held
                .filter(|changes| held_after_deaths(session, changes))
                .cloned()
                .collect(),
        }
    }

    /// Forgets the tries of values that nobody tests any more and that nothing
    /// happened with: each set of values that was ever tried left an entry.
    pub(super) fn forget_quiet_tries(&mut self) {
        let Some(session) = &mut self.session else {
            return;
        };
        let trials = session.trial.iter().chain(&session.load_trial);
        let trials = trials.chain(&session.deferred_trial);
        let trials: Vec<_> = trials.chain(&session.held_trials).collect();
        session.load_deaths.retain(|d| {
            d.deaths > 0
                || d.held
                || d.repeats != Repeats::default()
                || trials.iter().any(|t| same_changes(&t.changes, &d.changes))
        });
    }

    /// What was held may be tried again: the user was seen, or asks for it.
    pub(super) fn release_loads(&mut self) {
        self.release_slot();
        if let Some(session) = &mut self.session {
            for held in &mut session.load_deaths {
                held.held = false;
            }
        }
    }

    /// What the status says of values, the re-test and the baseline that wait
    /// over their loads. `None` where nothing is, or tuning is stopped. A limit
    /// trial that waits has its own sentence.
    pub(super) fn held_note(&self) -> Option<String> {
        let session = self.session.as_ref().filter(|s| !s.user_stopped)?;
        let held = session.load_deaths.iter().map(|d| &d.changes);
        let held = held.filter(|changes| held_after_deaths(session, changes));
        let names: Vec<String> = held
            .flatten()
            .map(|change| format!("{} {}", change.knob, change.value))
            .collect();
        let mut said = Vec::new();
        if !names.is_empty() {
            let names = names.join(", ");
            // Without idle detection nobody is seen to come back.
            said.push(match (self.cfg.lang, self.gate.is_some()) {
                (Lang::Tr, true) => format!(
                    "Sınaması programı ya da donanım hizmetini üç kez sonlandıran değerler ({names}), siz uzakta kalıp dönene ya da \"şimdi test et\" diyene kadar yeniden denenmez."
                ),
                (Lang::Tr, false) => format!(
                    "Sınaması programı ya da donanım hizmetini üç kez sonlandıran değerler ({names}), siz \"şimdi test et\" diyene ya da ayarlamayı yeniden başlatana kadar yeniden denenmez."
                ),
                (Lang::En, true) => format!(
                    "Values whose test ended the program or the hardware service three times ({names}) are not tried again until you have been away and are back, or say \"test now\"."
                ),
                (Lang::En, false) => format!(
                    "Values whose test ended the program or the hardware service three times ({names}) are not tried again until you say \"test now\" or start tuning anew."
                ),
            });
        }
        // A limit trial that waits says it in its own sentence.
        let slot = session.load_trial.as_ref().map(|t| &t.changes);
        let paused = session.load_deaths.iter().filter(|d| {
            !d.repeats.hot
                && d.repeats.go_on()
                && !self.pause_left(&d.repeats).is_zero()
                && slot.is_none_or(|slot| !same_changes(slot, &d.changes))
        });
        let names: Vec<String> = paused
            .flat_map(|d| &d.changes)
            .map(|change| format!("{} {}", change.knob, change.value))
            .collect();
        if !names.is_empty() {
            let names = names.join(", ");
            said.push(match self.cfg.lang {
                Lang::Tr => format!(
                    "Sınaması hiçbir şey başarısız olmadan defalarca yarıda kalan değerler ({names}) gittikçe uzayan, en çok altı saatlik aralarla kendiliğinden yeniden denenir. \"Şimdi test et\" beklemeyi bitirir."
                ),
                Lang::En => format!(
                    "Values whose test was cut short again and again although nothing failed ({names}) are tried again by themselves after longer and longer pauses of up to six hours. \"Test now\" ends the wait."
                ),
            });
        }
        // Values that nobody wants to test again wait for nothing.
        let pending = [&session.trial, &session.deferred_trial];
        let hot = pending.into_iter().flatten().find(|trial| {
            self.overheated(&trial.changes) && !self.trial_pause(&trial.changes).is_zero()
        });
        if let Some(trial) = hot {
            let names = trial.changes.iter();
            let names: Vec<String> = names.map(|c| format!("{} {}", c.knob, c.value)).collect();
            let names = names.join(", ");
            said.push(match self.cfg.lang {
                Lang::Tr => format!(
                    "Son sınamasında sıcaklık sınırı aşılan değerler ({names}) gittikçe uzayan, en çok altı saatlik aralarla yeniden denenir. \"Şimdi test et\" beklemeyi bitirir."
                ),
                Lang::En => format!(
                    "Values whose last test exceeded the temperature limit ({names}) are tried again after longer and longer pauses of up to six hours. \"Test now\" ends the wait."
                ),
            });
        }
        let measures = session.plan.is_none() && !self.baseline_failed();
        if self.real_hardware && measures && !self.baseline_pause().is_zero() {
            said.push(
                match self.cfg.lang {
                    Lang::Tr => "İlk plandan önce bilgisayarın ölçülmesi tamamlanamadı; gittikçe uzayan aralarla kendiliğinden yeniden denenir. \"Şimdi test et\" beklemeyi bitirir.",
                    Lang::En => "The measurement of the computer before the first plan could not be finished and is tried again by itself after longer and longer pauses. \"Test now\" ends the wait.",
                }
                .to_owned(),
            );
        }
        let hold = &session.co_recheck_hold;
        if self.gate.is_some() && session.co_recheck && hold.holds(self.clock.now_unix_ms()) {
            let text = match (self.cfg.lang, hold.deaths >= MAX_LOAD_DEATHS) {
                (Lang::Tr, true) => {
                    "Tutulan değerlerin yeniden sınanması programı ya da donanım hizmetini üç kez sonlandırdığı için bekletiliyor; daha sonra kendiliğinden, \"şimdi test et\" derseniz uzakta olduğunuz ilk anda yeniden denenir."
                }
                (Lang::En, true) => {
                    "The re-test of the kept values ended the program or the hardware service three times and is held back; it is tried again later by itself, or as soon as you are away if you say \"test now\"."
                }
                (Lang::Tr, false) => {
                    "Tutulan değerlerin yeniden sınanması tamamlanamadığı için bekletiliyor; daha sonra kendiliğinden, \"şimdi test et\" derseniz uzakta olduğunuz ilk anda yeniden denenir."
                }
                (Lang::En, false) => {
                    "The re-test of the kept values could not be finished and is held back; it is tried again later by itself, or as soon as you are away if you say \"test now\"."
                }
            };
            said.push(text.to_owned());
        }
        (!said.is_empty()).then(|| said.join(" "))
    }

    /// Takes note of whether the user is there. The desktop calls them there
    /// for the first minutes of each start of the program, so what is held
    /// over ends of the program is released only by a user who comes back.
    pub(super) fn note_presence(&mut self) {
        let Some(gate) = self.gate.clone() else {
            return;
        };
        if gate.is_idle() {
            self.seen_away = true;
            return;
        }
        self.idle_rearm = false;
        if gate.is_active() && std::mem::take(&mut self.seen_away) {
            self.release_loads();
        } else if !self.session.as_ref().is_some_and(|s| s.slot_held) {
            self.release_slot();
        }
    }
}

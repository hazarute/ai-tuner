//! Getting a plan: the baseline measurement, then asking the model.

use std::sync::Arc;
use std::time::Duration;

use aituner_ai::{
    AnswerError, AskFailure, ConsultReason, Known, PlanContext, PlanIssue, Provider, Purpose,
    WindowBrief, WindowSummary, ask, check_plan_with_cores, core_count, cores_of, measured_factory,
    parse_plan, plan_messages,
};
use aituner_schema::{Goal, KnobState, PatternKind, Plan, Sampling, Stage, TestMode, WaitReason};

use super::deaths::LoadOf;
use super::model::{Blocked, Hold};
use super::slot::left_out_unfinished;
use super::speed::shows_work;
use super::{Executor, MachineCrashed, add_reason};
use crate::bench::{BenchRun, Interrupt};
use crate::idle_gate::IdleHold;
use crate::store::Repeats;

/// Most trial records sent to the model.
pub(super) const HISTORY_LIMIT: usize = 200;
/// The `phase_id` of the baseline runs.
const BASELINE_ID: &str = "baseline";

/// How a wait for the user to be away ended.
pub(super) enum IdleWait {
    Held(IdleHold),
    /// A command came.
    Nothing,
    /// The computer cannot be kept awake. The wait for the retry is over.
    Failed,
    /// The user stayed longer than the limit given.
    TooLong,
}

impl Executor {
    /// Takes one step toward a plan: measures the baseline if there is none,
    /// otherwise asks for the plan. A baseline whose loads keep ending the
    /// program or keep failing is done without.
    pub(super) async fn make_plan(
        &mut self,
        provider: Arc<dyn Provider>,
    ) -> Result<(), MachineCrashed> {
        match self.store.load_baseline() {
            Ok(None) if self.baseline_ends_program() || self.baseline_failed() => {
                self.ask_plan(provider, None).await;
                Ok(())
            }
            Ok(baseline) if baseline.is_some() => {
                self.ask_plan(provider, baseline).await;
                Ok(())
            }
            // Asked for on the next round, after looking at the daemon again:
            // measuring can take long.
            Ok(_) => self.measure_baseline().await,
            Err(e) => {
                eprintln!("brain: {e}");
                self.hold_back(self.bench_blocked()).await;
                Ok(())
            }
        }
    }

    pub(super) fn bench_blocked(&self) -> Blocked {
        Blocked {
            reason: WaitReason::BenchFailed,
            hold: Hold::For(self.cfg.hwd_retry),
        }
    }

    /// Waits for the user to be away, at most for `limit`, and keeps the
    /// computer awake. A core that a step back is owed for ends a wait with a
    /// limit when it comes back.
    pub(super) async fn wait_for_idle(&mut self, why: &str, limit: Option<Duration>) -> IdleWait {
        let Some(gate) = self.gate.clone() else {
            return IdleWait::Nothing;
        };
        self.publish(Stage::Waiting, Some(WaitReason::NotIdle));
        let (clock, meter) = (self.clock.clone(), self.use_meter.clone());
        let mut left = limit;
        loop {
            let pause = left.and_then(|left| self.next_absent_pause(left));
            let now = pause.or(left);
            let idle = async {
                let Some(now) = now else {
                    gate.wait_idle().await;
                    return true;
                };
                tokio::select! {
                    biased;
                    () = gate.wait_idle() => true,
                    // The user is there meanwhile: their use is counted.
                    () = meter.sleep(clock.as_ref(), now) => false,
                }
            };
            match self.inbox.unless_command(idle).await {
                None => return IdleWait::Nothing,
                Some(true) => break,
                Some(false) => {}
            }
            match (pause, &mut left) {
                (Some(pause), Some(left)) if !self.absent_core_is_back().await => *left -= pause,
                _ => return IdleWait::TooLong,
            }
        }
        let wait = self.take_hold(&gate, why).await;
        if matches!(wait, IdleWait::Failed) {
            self.wait(self.bench_blocked()).await;
        }
        wait
    }

    /// Measures how the computer behaves as it is. Nothing is kept unless
    /// every run went through.
    async fn measure_baseline(&mut self) -> Result<(), MachineCrashed> {
        let Some(mode) = self.session.as_ref().map(|s| s.test_mode) else {
            return Ok(());
        };
        // Not in one piece: what the daemon has to say is looked at meanwhile.
        let pause = self.baseline_pause();
        if !pause.is_zero() {
            let mut blocked = self.bench_blocked();
            blocked.hold = Hold::For(pause.min(self.cfg.hwd_retry));
            self.hold_back(blocked).await;
            return Ok(());
        }
        // A synthetic load only while the user is away.
        let load = mode == TestMode::IdleOnly;
        let hold = if load {
            // What an earlier plan kept is watched over during the wait.
            let limit = self.real_hardware.then(|| self.until_blocked_look());
            match self.wait_for_idle("measuring the baseline", limit).await {
                IdleWait::Held(hold) => Some(hold),
                IdleWait::Nothing => return Ok(()),
                IdleWait::Failed if !self.real_hardware => return Ok(()),
                IdleWait::Failed | IdleWait::TooLong => {
                    self.look_without_a_plan().await;
                    return Ok(());
                }
            }
        } else {
            None
        };
        let at_factory = match self.hwd.knobs().await {
            Ok(knobs) => all_at_factory(&knobs),
            Err(e) => {
                self.wait(self.hwd_blocked(&e)).await;
                return Ok(());
            }
        };
        let Some(&cpu) = self.cores.first().and_then(|c| c.logical_cpus.first()) else {
            eprintln!("brain: no CPU core is known");
            self.hold_back(self.bench_blocked()).await;
            return Ok(());
        };

        self.publish(Stage::Baseline, None);
        let token = hold
            .as_ref()
            .map(IdleHold::cancel_token)
            .unwrap_or_default();
        let mut windows = Vec::new();
        for (kind, cpu) in [
            (PatternKind::Idle, None),
            (PatternKind::CpuSingleCoreLight, Some(cpu)),
            (PatternKind::CpuAllCoreHeavy, None),
        ] {
            if self.inbox.is_pending() {
                return Ok(());
            }
            let run = BenchRun {
                phase_id: BASELINE_ID.into(),
                kind,
                cpu,
                period_ms: None,
                duration: self.cfg.baseline,
                sampling: Duration::from_secs(Sampling::default().interval_s.into()),
                metrics: Vec::new(),
                load,
            };
            let Some(marked) = self.begin_load(&run, LoadOf::Baseline) else {
                self.hold_back(self.bench_blocked()).await;
                return Ok(());
            };
            let (clock, meter) = (self.clock.clone(), self.use_meter.clone());
            let timed = meter.during(
                clock.as_ref(),
                run.load,
                run.duration,
                &[],
                self.bench.run(marked, token.clone()),
            );
            let (result, spent) = self.inbox.during_run(&token, timed).await;
            let result = result.map(|mut seen| {
                seen.window.busy_minutes = spent.busy_minutes;
                seen
            });
            let interrupted = result.as_ref().ok().and_then(|seen| seen.interrupted);
            if interrupted == Some(Interrupt::Crashed) {
                return Err(MachineCrashed);
            }
            // One that nothing cut may have ended the daemon.
            if interrupted.is_none() {
                self.load_is_over();
            } else {
                self.end_load();
            }
            if self.inbox.stop_requested() {
                return Ok(());
            }
            // The speed of a load that crashed is no baseline. Also where the
            // user is back: another try would start with the same load. Nor is
            // that of one that hung, of which only wrong results are known.
            let why = match &result {
                Ok(seen) if seen.load_crash.is_some() => Some("crashed"),
                Ok(seen)
                    if interrupted.is_none()
                        && seen.mismatches > 0
                        && !shows_work(seen.window.iterations_per_s) =>
                {
                    Some("did not come to its end")
                }
                _ => None,
            };
            if let Some(why) = why {
                eprintln!("brain: baseline run failed: its load {why}");
                drop(hold);
                self.note_baseline_repeat();
                self.hold_back(self.bench_blocked()).await;
                return Ok(());
            }
            match (result, interrupted) {
                (Ok(seen), None) => {
                    if self.real_hardware && load {
                        match self.hwd.status().await {
                            Ok(status) if !self.daemon_was_killed(&status) => self.end_load(),
                            // The reconciliation counts it.
                            Ok(_) => return Ok(()),
                            Err(e) => {
                                self.note_baseline_repeat();
                                self.wait(self.hwd_blocked(&e)).await;
                                return Ok(());
                            }
                        }
                    }
                    windows.push(seen.window);
                }
                (Ok(_), Some(Interrupt::UserReturned)) => {
                    drop(hold);
                    // Also keeps a broken activity source from spinning.
                    self.pause_and_look().await;
                    return Ok(());
                }
                (result, _) => {
                    if let Err(e) = result {
                        eprintln!("brain: baseline run failed: {e}");
                        self.note_baseline_repeat();
                    }
                    self.hold_back(self.bench_blocked()).await;
                    return Ok(());
                }
            }
        }
        let now = self.clock.now_unix_ms();
        if let Err(e) = self.store.save_baseline(at_factory, &windows, now) {
            eprintln!("brain: cannot save the baseline: {e}");
            self.hold_back(self.bench_blocked()).await;
        } else if let Some(session) = &mut self.session {
            session.baseline_deaths = 0;
            session.baseline_repeats = Repeats::default();
        }
        Ok(())
    }

    /// Asks for a plan, with the `baseline` and whether it was taken at
    /// factory values, or without one.
    async fn ask_plan(
        &mut self,
        provider: Arc<dyn Provider>,
        baseline: Option<(bool, Vec<WindowSummary>)>,
    ) {
        let knobs = match self.hwd.knobs().await {
            Ok(knobs) => knobs,
            Err(e) => {
                self.wait(self.hwd_blocked(&e)).await;
                return;
            }
        };
        let history = self
            .store
            .history_for_prompt(HISTORY_LIMIT, &measured_factory(&knobs))
            .map(|history| self.name_unknown_loads(history));
        let history = history.unwrap_or_else(|e| {
            eprintln!("brain: {e}");
            Vec::new()
        });
        let trials = match self.store.trials() {
            Ok(trials) => trials,
            Err(e) => {
                eprintln!("brain: {e}");
                self.hold_back(self.bench_blocked()).await;
                return;
            }
        };
        let Some(session) = &self.session else {
            return;
        };
        let (goal, test_mode) = (session.goal, session.test_mode);
        let known = (self.real_hardware && !session.limit_trials_stopped).then_some(Known {
            trials: &trials,
            goal,
            asked: None,
            waiting: &[],
            allowed: &[],
            done: &[],
        });
        let deaths = session.load_deaths.clone();
        let layout_cores = self.layout_cores();
        let baseline_ends_program = baseline.is_none() && self.baseline_ends_program();
        let baseline_failed = baseline.is_none() && !baseline_ends_program;
        let (baseline_at_factory, baseline) =
            baseline.unwrap_or_else(|| (all_at_factory(&knobs), Vec::new()));
        let context = PlanContext {
            goal,
            test_mode,
            cpu_cores: cores_of(layout_cores, core_count(&knobs)),
            has_gpu: knobs.iter().any(|k| k.spec.id.as_str().starts_with("gpu.")),
            knobs: knobs.clone(),
            baseline: baseline.iter().map(WindowBrief::from).collect(),
            baseline_at_factory,
            baseline_ends_program,
            baseline_failed,
            history,
            reasons: session.pending_reasons.clone(),
            events: session.pending_events.clone(),
            real_hardware: self.real_hardware,
        };
        // A stop may have come while the knobs were read.
        if self.inbox.is_pending() {
            return;
        }
        self.publish(Stage::Planning, None);

        let messages = plan_messages(self.cfg.lang, &context);
        // A limit at factory may be left as it is. One that is kept lower
        // would stay so.
        let lowered = || knobs.iter().filter(|k| k.lkg != k.factory);
        let parse = |answer: &str| {
            let plan = checked_plan(answer, &knobs, layout_cores, goal, test_mode)?;
            let issues = known.as_ref().map(|known| {
                let lowered = lowered().map(|k| k.spec.id.clone());
                left_out_unfinished(&plan, lowered, &knobs, known, &deaths)
            });
            match issues.filter(|issues| !issues.is_empty()) {
                Some(issues) => Err(AnswerError::Invalid {
                    message: issues.join(" "),
                }),
                None => Ok(plan),
            }
        };
        // Not abandoned for a command: the call is paid for and recorded.
        let outcome = ask(provider.as_ref(), Purpose::Plan, messages, &parse).await;
        self.record_calls(provider.name(), &outcome.calls);

        let blocked = match outcome.result {
            Ok(plan) => {
                self.accept_plan(plan);
                self.publish(Stage::Planning, None);
                return;
            }
            Err(AskFailure::Answer(e)) => {
                eprintln!("brain: unusable plan: {e}");
                self.invalid_answer()
            }
            Err(AskFailure::Provider(e)) => self.provider_failed(&e),
        };
        self.hold_back(blocked).await;
    }

    fn accept_plan(&mut self, plan: Plan) {
        let now = self.clock.now_unix_ms();
        if let Err(e) = self.store.save_plan(&plan, now) {
            eprintln!("brain: cannot save the plan: {e}");
        }
        let Some(session) = &mut self.session else {
            return;
        };
        // Hardware errors from before there was anything to test are not
        // about this plan. A look that was already made stays where it is:
        // what was logged since is not read yet, and a kept value may be to
        // blame for it, whatever plan comes.
        if session.last_check_ms == 0 {
            session.last_check_ms = now;
        }
        session.plan = Some(plan);
        session.phase_index = 0;
        session.done_knobs.clear();
        session.invalid_answers = 0;
        // These went out with the request.
        session.pending_reasons.clear();
        session.pending_events.clear();
        add_reason(&mut session.pending_reasons, ConsultReason::PhaseStart);
    }
}

/// Whether nothing is kept off its factory value.
fn all_at_factory(knobs: &[KnobState]) -> bool {
    knobs.iter().all(|k| k.lkg == k.factory)
}

/// The plan in `answer`, if it fits the user's choice and the knobs.
fn checked_plan(
    answer: &str,
    knobs: &[KnobState],
    layout_cores: Option<u32>,
    goal: Goal,
    mode: TestMode,
) -> Result<Plan, AnswerError> {
    let plan = parse_plan(answer)?;
    check_plan_with_cores(&plan, knobs, layout_cores, goal, mode).map_err(|issues| {
        AnswerError::Invalid {
            message: issues
                .iter()
                .map(PlanIssue::describe)
                .collect::<Vec<_>>()
                .join(" "),
        }
    })?;
    Ok(plan)
}

//! A trial in normal use passes only with use to judge it by: the runs are
//! the computer watched as it is, and an unused computer says nothing about a
//! value. A trial that did not get enough use goes on with its candidate on
//! the hardware for a while, and is then put off, not failed.

use std::time::Duration;

use aituner_ai::{CONSULT_MINUTES, ConsultReason, TrialOutcome};
use aituner_schema::{KnobId, PatternKind, Stage, TestMode, WaitReason};

use super::trial::{Attempt, loads_every_tuned_core};
use super::usage::Counted;
use super::{Executor, MachineCrashed};
use crate::bench::{BenchRun, CancelToken};
use crate::pace::USE_TABLE;

const MINUTE_MS: u64 = 60_000;

/// How long the request to keep the computer awake for a test the user asked
/// for may go unanswered before the test is run without the lock.
const AWAKE_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// Busy time a trial of `runs` needs: its share of its own minutes, and at
/// least the least the table sets.
fn needed_ms(runs: &[BenchRun]) -> u64 {
    let total: u64 = runs
        .iter()
        .map(|run| u64::try_from(run.duration.as_millis()).unwrap_or(u64::MAX))
        .fold(0, u64::saturating_add);
    let share = total.saturating_mul(u64::from(USE_TABLE.trial_busy_share_percent)) / 100;
    share.max(u64::from(USE_TABLE.trial_min_busy_minutes) * MINUTE_MS)
}

impl Executor {
    /// Whether the trial whose `runs` were made is to be judged by the use
    /// there was: in normal use, where use can be told, and unless the work
    /// is on the GPU, which the use of the CPU says nothing about. Runs that
    /// put a working load on the computer are evidence of their own: runs
    /// that did none, as the watching of an unused computer, are not.
    pub(super) fn trial_needs_use(&self, runs: &[BenchRun]) -> bool {
        let worked = runs
            .iter()
            .any(|run| run.load && run.kind != PatternKind::Idle);
        self.session
            .as_ref()
            .is_some_and(|s| s.test_mode == TestMode::NormalUse)
            && !worked
            && !self.use_meter.unreadable()
            && !self.only_gpu_knobs()
    }

    /// Whether there was use enough since `before` for the trial of `runs`.
    /// A source that cannot be read any more cannot say there was none.
    pub(super) fn used_enough(&self, runs: &[BenchRun], before: Counted) -> bool {
        self.use_meter.unreadable()
            || self.use_meter.counted().busy_ms_since(before) >= needed_ms(runs)
    }

    /// How long one round of the wait for use lasts.
    fn look_slice(&self) -> Duration {
        let (min, max) = CONSULT_MINUTES;
        let asked = self.asked_minutes().unwrap_or(min).clamp(min, max);
        Duration::from_secs(u64::from(asked) * 60)
            .min(self.cfg.monitor_interval)
            .max(Duration::from_secs(60))
    }

    /// Goes on watching the computer on the candidate until the use is there
    /// or the time that is set has gone by, or the user asks to test now.
    /// `true`: the candidate was judged well, by use or by the loads, and
    /// nothing else speaks against it. `false`: the trial is over (failed,
    /// put off, given way to a command) and dealt with.
    pub(super) async fn wait_for_use(
        &mut self,
        on: Attempt<'_>,
        runs: &[BenchRun],
        before: Counted,
        reached: &mut Option<i32>,
    ) -> Result<bool, MachineCrashed> {
        self.extending = true;
        self.publish(Stage::Waiting, Some(WaitReason::TrialNeedsUse));
        let done = self.watch_for_use(on, runs, before, reached).await;
        self.extending = false;
        if matches!(done, Ok(true)) {
            self.publish(Stage::Testing, None);
        }
        done
    }

    async fn watch_for_use(
        &mut self,
        on: Attempt<'_>,
        runs: &[BenchRun],
        before: Counted,
        reached: &mut Option<i32>,
    ) -> Result<bool, MachineCrashed> {
        let Some(first) = runs.first() else {
            return Ok(true);
        };
        // The wait is cut into the rounds of looking: at the end of each the
        // kernel log, the daemon's events and the use are taken up, within the
        // time the model asked for and never later than a monitoring interval.
        let slice = self.look_slice();
        let limit = Duration::from_secs(u64::from(USE_TABLE.trial_use_wait_minutes) * 60);
        let watch = BenchRun {
            kind: PatternKind::Idle,
            cpu: None,
            period_ms: None,
            load: false,
            ..first.clone()
        };
        let mut waited = Duration::ZERO;
        loop {
            if self.used_enough(runs, before) {
                return Ok(true);
            }
            if self.inbox.take_test_now() {
                return self.test_on_loads(on, reached).await;
            }
            if waited >= limit {
                self.defer_trial(on);
                return Ok(false);
            }
            if self.inbox.is_pending() {
                self.give_way(on).await;
                return Ok(false);
            }
            let run = BenchRun {
                duration: slice.min(limit - waited),
                ..watch.clone()
            };
            waited += run.duration;
            if !self
                .run_pattern(on, &run, &CancelToken::new(), reached, true)
                .await?
            {
                return Ok(false);
            }
            if !self.clear_of_errors(on).await {
                return Ok(false);
            }
        }
    }

    /// Runs the verified loads of the phase on the candidate that is on the
    /// hardware, now: the user asked, and is at the computer. What the loads
    /// show is what the candidate is judged by, not the use there was.
    async fn test_on_loads(
        &mut self,
        on: Attempt<'_>,
        reached: &mut Option<i32>,
    ) -> Result<bool, MachineCrashed> {
        self.test_now = true;
        self.extending = false;
        self.publish(Stage::Testing, None);
        let _awake = self.keep_awake_for_test().await;
        let loads = self.phase_runs(&on.trial.changes, on.knobs);
        if loads.is_empty() {
            // What would not be tested may not pass.
            eprintln!("brain: the plan has no test for these changes");
            self.break_trial(ConsultReason::ErrorEvent);
            return Ok(false);
        }
        if !loads_every_tuned_core(&on.trial.changes, &loads, &self.cores) {
            // A core the brain has no place for got no load: nothing was
            // learnt about its value, and it is not kept.
            eprintln!("brain: no load of the test is on a core these changes tune");
            self.record_trials(&on.trial.changes, TrialOutcome::Untested);
            self.break_trial(ConsultReason::Interrupted);
            return Ok(false);
        }
        for run in &loads {
            if self.inbox.is_pending() {
                self.give_way(on).await;
                return Ok(false);
            }
            if !self
                .run_pattern(on, run, &CancelToken::new(), reached, false)
                .await?
            {
                return Ok(false);
            }
        }
        Ok(self.clear_of_errors(on).await)
    }

    /// Keeps the computer awake for the loads of a test the user asked for,
    /// where there is a way to. It does not wait for the user to be away.
    pub(super) async fn keep_awake_for_test(&mut self) -> Option<Box<dyn Send>> {
        let gate = self.gate.clone()?;
        self.lock_given_up = false;
        // Not given up for a command, which would leave the loads to a
        // computer that may go to sleep; only a stop, a closed channel (the
        // end of the brain) or the time that is set take the request away.
        // Without the lock the test runs as where there is no idle gate.
        let request = tokio::time::timeout(
            AWAKE_LOCK_TIMEOUT,
            gate.keep_awake("testing a candidate now"),
        );
        tokio::select! {
            biased;
            () = self.inbox.until_stop() => None,
            answer = request => match answer {
                Ok(Ok(awake)) => Some(awake),
                Ok(Err(e)) => {
                    eprintln!("brain: cannot keep the computer awake: {e}");
                    self.lock_given_up_and_told();
                    None
                }
                Err(_) => {
                    eprintln!("brain: the request to keep the computer awake got no answer");
                    self.lock_given_up_and_told();
                    None
                }
            },
        }
    }

    /// The test goes on without the computer being kept awake: the status
    /// says so, for as long as the test is not over.
    fn lock_given_up_and_told(&mut self) {
        self.lock_given_up = true;
        self.publish(Stage::Testing, None);
    }

    /// Notes that the user asked to test now, if a trial waits to be tested.
    pub(super) fn note_test_now(&mut self) {
        let stopped = self.session.as_ref().is_none_or(|s| s.user_stopped);
        if !stopped && self.deferred_waits() {
            self.test_now = true;
        }
    }

    /// Whether the trial that was put off is to be tested now whether or not
    /// the model can be asked.
    pub(super) fn test_now_goes_on(&self) -> bool {
        self.test_now && self.deferred_waits()
    }

    /// Whether a trial that was put off is to be tried again: the computer has
    /// been used since, or use cannot be told any more and nothing holds it.
    pub(super) fn deferred_ready(&self) -> bool {
        self.deferred_waits()
            && (self.test_now
                || self.use_meter.unreadable()
                || self.use_meter.busy_ms() >= u64::from(USE_TABLE.busy_minutes_needed) * MINUTE_MS)
    }

    /// Takes the trial that was put off up again, from the beginning: it
    /// becomes the pending trial, which the next step applies anew. What
    /// became of the kept values meanwhile decides what it starts from, and
    /// a knob that is finished or already at the value has nothing to try.
    pub(super) async fn restart_deferred(&mut self) -> Result<(), MachineCrashed> {
        let knobs = match self.hwd.knobs().await {
            Ok(knobs) => knobs,
            Err(e) => {
                self.wait(self.hwd_blocked(&e)).await;
                return Ok(());
            }
        };
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        let Some(mut trial) = session.deferred_trial.take() else {
            return Ok(());
        };
        let kept = |knob: &KnobId| knobs.iter().find(|k| &k.spec.id == knob).map(|k| k.lkg);
        let nothing_to_try = trial.changes.iter().any(|change| {
            session.done_knobs.contains(&change.knob) || kept(&change.knob) == Some(change.value)
        });
        if nothing_to_try || trial.changes.iter().any(|c| kept(&c.knob).is_none()) {
            // Gone: the status must not go on saying a trial waits.
            self.publish(Stage::Testing, None);
            return Ok(());
        }
        trial.base = trial
            .changes
            .iter()
            .filter_map(|c| Some((c.knob.clone(), kept(&c.knob)?)))
            .collect();
        session.trial = Some(trial);
        // It no longer waits as a deferred trial.
        self.publish(Stage::Testing, None);
        Ok(())
    }

    /// Puts the trial off: the candidate is taken back, the values are
    /// recorded as untested, which is no failure, and the trial is kept to be
    /// tried again from the beginning.
    pub(super) fn defer_trial(&mut self, on: Attempt<'_>) {
        self.record_trials(&on.trial.changes, TrialOutcome::Untested);
        self.note_verdict(on.trial.candidate_id.as_deref());
        self.broken_trials = 0;
        // What use there is from here on is what counts for the next try.
        self.use_meter.forget();
        if let Some(session) = &mut self.session
            && let Some(mut trial) = session.take_trial()
        {
            trial.candidate_id = None;
            trial.applied_ms = None;
            trial.applied_boot = None;
            trial.apply_unconfirmed = false;
            trial.interruptions = 0;
            // Only a decision takes a trial that was put off out of the
            // session: an older one is never overwritten.
            if session.deferred_trial.is_none() {
                session.deferred_trial = Some(trial);
            }
        }
        // Tell at once that it waits, so that a request to test it is taken.
        self.publish(Stage::Waiting, Some(WaitReason::TrialNeedsUse));
    }
}

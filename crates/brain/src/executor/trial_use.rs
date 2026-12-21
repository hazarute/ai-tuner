//! A trial in normal use passes only with use to judge it by: the runs are
//! the computer watched as it is, and an unused computer says nothing about a
//! value. A trial that did not get enough use goes on with its candidate on
//! the hardware for a while, and is then put off, not failed.

use std::time::Duration;

use aituner_ai::TrialOutcome;
use aituner_schema::{Stage, TestMode, WaitReason};

use super::trial::Attempt;
use super::usage::Counted;
use super::{Executor, MachineCrashed};
use crate::bench::{BenchRun, CancelToken};
use crate::pace::USE_TABLE;
use aituner_schema::PatternKind;

const MINUTE_MS: u64 = 60_000;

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
    /// Whether the trial that was run is to be judged by the use there was:
    /// in normal use, where use can be told, and unless the work is on the
    /// GPU, which the use of the CPU says nothing about.
    pub(super) fn trial_needs_use(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| s.test_mode == TestMode::NormalUse)
            && self.use_meter.measurable()
            && !self.only_gpu_knobs()
    }

    /// Whether there was use enough since `before` for the trial of `runs`.
    /// A source that cannot be read any more cannot say there was none.
    pub(super) fn used_enough(&self, runs: &[BenchRun], before: Counted) -> bool {
        !self.use_meter.measurable()
            || self.use_meter.counted().busy_ms_since(before) >= needed_ms(runs)
    }

    /// Goes on watching the computer on the candidate until the use is there
    /// or the time that is set has gone by. `true`: there was use enough, and
    /// nothing else speaks against the candidate. `false`: the trial is over
    /// (failed, put off, given way to a command) and dealt with.
    pub(super) async fn wait_for_use(
        &mut self,
        on: Attempt<'_>,
        runs: &[BenchRun],
        before: Counted,
        reached: &mut Option<i32>,
    ) -> Result<bool, MachineCrashed> {
        let Some(first) = runs.first() else {
            return Ok(true);
        };
        let planned: Duration = runs.iter().map(|run| run.duration).sum();
        let least = Duration::from_secs(u64::from(USE_TABLE.trial_min_busy_minutes) * 60);
        let slice = planned.max(least);
        let limit = Duration::from_secs(u64::from(USE_TABLE.trial_use_wait_minutes) * 60);
        let watch = BenchRun {
            kind: PatternKind::Idle,
            cpu: None,
            period_ms: None,
            load: false,
            ..first.clone()
        };
        self.publish(Stage::Waiting, Some(WaitReason::TrialNeedsUse));
        let mut waited = Duration::ZERO;
        loop {
            if self.used_enough(runs, before) {
                self.publish(Stage::Testing, None);
                return Ok(true);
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
                .run_pattern(on, &run, &CancelToken::new(), reached)
                .await?
            {
                return Ok(false);
            }
            if !self.clear_of_errors(on).await {
                return Ok(false);
            }
        }
    }

    /// Puts the trial off: the candidate is taken back, the values are
    /// recorded as untested, which is no failure, and the trial is kept to be
    /// tried again from the beginning.
    fn defer_trial(&mut self, on: Attempt<'_>) {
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
            session.deferred_trial = Some(trial);
        }
    }
}

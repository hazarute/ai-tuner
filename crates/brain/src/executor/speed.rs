//! What a limit trial costs in speed.

use std::time::Duration;

use aituner_schema::{KnobChange, PatternKind, Sampling};

use super::trial::{Attempt, first_cpu};
use super::{Executor, MachineCrashed};
use crate::bench::{BenchRun, CancelToken, Interrupt};

/// What the measuring runs sample besides the speed.
const PACKAGE_W: &str = "cpu.package_w";
const TEMP_C: &str = "cpu.temp_c";

impl Executor {
    /// The runs that measure the speed, in order: a warm-up that is not
    /// counted, all cores under the heavy load, and one core under the light
    /// load.
    fn measure_runs(&self, phase_id: &str) -> Vec<BenchRun> {
        let metrics = [PACKAGE_W, TEMP_C].iter().filter_map(|m| m.parse().ok());
        let all_core = BenchRun {
            phase_id: phase_id.to_owned(),
            kind: PatternKind::CpuAllCoreHeavy,
            cpu: None,
            period_ms: None,
            duration: self.cfg.baseline,
            sampling: Duration::from_secs(Sampling::default().interval_s.into()),
            metrics: metrics.collect(),
            load: true,
        };
        let single = BenchRun {
            kind: PatternKind::CpuSingleCoreLight,
            cpu: Some(first_cpu(&self.cores, 0).unwrap_or(0)),
            ..all_core.clone()
        };
        vec![all_core.clone(), all_core, single]
    }

    /// Whether the phase of `changes` asks for nothing but watching: a limit
    /// trial of it is tested by the measuring runs alone.
    pub(super) fn phase_only_watches(&self, changes: &[KnobChange]) -> bool {
        self.phase_for(changes).is_some_and(|phase| {
            let mut asked = phase.test.patterns.iter().filter(|p| p.minutes > 0);
            asked.clone().next().is_some() && asked.all(|p| p.kind == PatternKind::Idle)
        })
    }

    /// Makes the measuring runs on the candidate of a limit trial. `false`
    /// means the trial does not go on, and that has been dealt with.
    pub(super) async fn measure_candidate(
        &mut self,
        on: Attempt<'_>,
        token: &CancelToken,
    ) -> Result<bool, MachineCrashed> {
        let phase_id = self
            .phase_for(&on.trial.changes)
            .map(|phase| phase.id.clone())
            .unwrap_or_default();
        for run in self.measure_runs(&phase_id) {
            if token.reason() == Some(Interrupt::UserReturned) {
                self.interrupt_trial(on).await;
                return Ok(false);
            }
            if self.inbox.is_pending() {
                self.give_way(on).await;
                return Ok(false);
            }
            // The clock of its single core is not that of a tuned one.
            let mut reached = None;
            if !self
                .run_pattern(on, &run, token, &mut reached, false)
                .await?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

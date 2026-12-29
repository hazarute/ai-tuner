//! What a curve-optimizer value has to pass on real hardware before it is
//! kept, whatever loads the plan names ([`CO_CORE_LOADS`]).

use std::time::Duration;

use aituner_ai::{CO_ALL_CORE_MINUTES, CO_CORE_LOADS, CoreLoad};
use aituner_platform::PhysicalCore;
use aituner_schema::{KnobChange, PatternKind, Phase, TestMode};

use super::Executor;
use super::trial::first_cpu;
use crate::bench::BenchRun;
use crate::store::co_cores_of;

/// The floor for all cores, as a load like the others.
const ALL_CORES: CoreLoad = CoreLoad {
    kind: PatternKind::CpuAllCoreHeavy,
    period_ms: None,
    minutes: CO_ALL_CORE_MINUTES,
};

/// The loads asked for over the values of `cores`, each with its CPU.
fn asked_for(cores: &[u32], layout: &[PhysicalCore]) -> Vec<(CoreLoad, Option<u32>)> {
    let cpus = cores.iter().filter_map(|&n| first_cpu(layout, n));
    let single = cpus.flat_map(|cpu| CO_CORE_LOADS.map(|load| (load, Some(cpu))));
    let mut all: Vec<_> = single.collect();
    if !all.is_empty() {
        all.push((ALL_CORES, None));
    }
    all
}

/// Whether `run` is one of `load` on `cpu`.
fn is_load(run: &BenchRun, load: &CoreLoad, cpu: Option<u32>) -> bool {
    let period = load.period_ms.is_none() || run.period_ms == load.period_ms;
    run.load && run.kind == load.kind && run.cpu == cpu && period
}

fn least(load: &CoreLoad) -> Duration {
    Duration::from_secs(u64::from(load.minutes) * 60)
}

/// The runs of the plan with what they lack for the values of `cores`: a load
/// that is too short is made longer, one that is not there is added. The load
/// on all cores comes last, so that a weak core shows in a run of its own
/// before one that may name none. The result depends on nothing but what is
/// given, as finished runs are found again in it.
fn completed(
    mut runs: Vec<BenchRun>,
    phase: &Phase,
    cores: &[u32],
    layout: &[PhysicalCore],
) -> Vec<BenchRun> {
    for (load, cpu) in asked_for(cores, layout) {
        let planned = runs.iter().filter(|r| is_load(r, &load, cpu));
        let planned: Duration = planned.map(|r| r.duration).sum();
        let lacks = least(&load).saturating_sub(planned);
        if lacks.is_zero() {
            continue;
        }
        if let Some(run) = runs.iter_mut().rev().find(|r| is_load(r, &load, cpu)) {
            run.duration += lacks;
            continue;
        }
        runs.push(BenchRun {
            phase_id: phase.id.clone(),
            kind: load.kind,
            cpu,
            period_ms: load.period_ms,
            duration: lacks,
            sampling: Duration::from_secs(phase.sampling.interval_s.max(1).into()),
            metrics: phase.sampling.metrics.clone(),
            load: true,
        });
    }
    runs.sort_by_key(|run| run.kind == PatternKind::CpuAllCoreHeavy);
    runs
}

impl Executor {
    /// The cores of `changes` whose value the program itself sees tested. In
    /// normal use a value may only move toward factory on real hardware, and
    /// is judged by the use of the computer.
    fn proven_cores(&self, changes: &[KnobChange]) -> Vec<u32> {
        let session = self.session.as_ref();
        let idle_only = session.is_some_and(|s| s.test_mode == TestMode::IdleOnly);
        if !self.real_hardware || !idle_only {
            return Vec::new();
        }
        let mut cores = co_cores_of(changes);
        cores.sort_unstable();
        cores
    }

    /// The runs of the plan with those that the program adds for `changes`.
    pub(super) fn with_proof(
        &self,
        planned: Vec<BenchRun>,
        changes: &[KnobChange],
    ) -> Vec<BenchRun> {
        let cores = self.proven_cores(changes);
        match self.phase_for(changes) {
            Some(phase) if !cores.is_empty() => completed(planned, phase, &cores, &self.cores),
            _ => planned,
        }
    }

    /// Whether no plan can make `run` of a trial of `changes` shorter, because
    /// the program asks for it.
    pub(super) fn is_proof(&self, run: &BenchRun, changes: &[KnobChange]) -> bool {
        let asked = asked_for(&self.proven_cores(changes), &self.cores);
        let mut asked = asked.iter();
        asked.any(|(load, cpu)| is_load(run, load, *cpu) && run.duration <= least(load))
    }
}

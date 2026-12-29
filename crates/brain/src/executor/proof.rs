//! What a curve-optimizer value has to pass on real hardware before it is
//! kept, whatever loads the plan names ([`CO_CORE_LOADS`]), and what is on
//! record of the loads that a kept value passed.

use std::collections::BTreeMap;
use std::time::Duration;

use aituner_ai::{
    CO_ALL_CORE_MINUTES, CO_CORE_LOADS, CoreLoad, FinishedLoad, Lang, NotOnRecord, PassedLoads,
    TrialOutcome, TrialRecord,
};
use aituner_platform::PhysicalCore;
use aituner_schema::{KnobChange, KnobId, PatternKind, Phase, TestMode};

use super::Executor;
use super::trial::first_cpu;
use crate::bench::BenchRun;
use crate::store::{StoredTrial, co_core_of, co_cores_of};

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

/// The loads among `runs` that work on the core of `cpu`, those of a kind in
/// one figure.
fn loads_of(runs: &[BenchRun], cpu: u32) -> Vec<FinishedLoad> {
    let kinds = [
        PatternKind::CpuSingleCoreLight,
        PatternKind::CpuSingleCoreHeavy,
        PatternKind::CpuTransitions,
        PatternKind::CpuAllCoreHeavy,
    ];
    let mut minutes: BTreeMap<(usize, Option<u64>), u64> = BTreeMap::new();
    for run in runs.iter().filter(|run| run.load) {
        let its = match run.kind {
            PatternKind::CpuAllCoreHeavy => run.cpu.is_none(),
            _ => run.cpu == Some(cpu),
        };
        if its && let Some(at) = kinds.iter().position(|kind| *kind == run.kind) {
            *minutes.entry((at, run.period_ms)).or_default() += run.duration.as_secs() / 60;
        }
    }
    let loads = minutes
        .into_iter()
        .map(|((at, period_ms), minutes)| FinishedLoad {
            kind: kinds[at],
            period_ms,
            minutes: u32::try_from(minutes).unwrap_or(u32::MAX),
        });
    loads.collect()
}

/// What is on record of the loads that a kept value passed.
#[derive(Clone, Copy, PartialEq)]
enum OnRecord<'a> {
    /// The loads of now; none where it was only watched in use.
    Loads(&'a [FinishedLoad]),
    /// Loads of the program, but of an earlier version of them.
    EarlierLoads,
    Nothing,
}

/// Cores that keep the same value with the same loads on record.
struct Alike<'a> {
    value: i32,
    loads: OnRecord<'a>,
    cores: Vec<u32>,
}

/// `load` in the words of the user.
fn load_text(load: &FinishedLoad, lang: Lang) -> String {
    let (name, unit) = match (lang, load.kind) {
        (Lang::Tr, PatternKind::CpuSingleCoreLight) => ("hafif yük", "dk"),
        (Lang::Tr, PatternKind::CpuSingleCoreHeavy) => ("ağır yük", "dk"),
        (Lang::Tr, PatternKind::CpuTransitions) => ("dönüşümlü yük ve dinlenme", "dk"),
        (Lang::Tr, PatternKind::CpuAllCoreHeavy) => ("bütün çekirdeklerde birlikte ağır yük", "dk"),
        (Lang::Tr, PatternKind::Idle) => ("boşta", "dk"),
        (Lang::En, PatternKind::CpuSingleCoreLight) => ("light load", "min"),
        (Lang::En, PatternKind::CpuSingleCoreHeavy) => ("heavy load", "min"),
        (Lang::En, PatternKind::CpuTransitions) => ("load and rest by turns", "min"),
        (Lang::En, PatternKind::CpuAllCoreHeavy) => ("heavy load on all cores together", "min"),
        (Lang::En, PatternKind::Idle) => ("idle", "min"),
    };
    format!("{name} {} {unit}", load.minutes)
}

/// What a kept value passed, in the words of the user.
fn loads_text(loads: OnRecord<'_>, lang: Lang) -> String {
    match (loads, lang) {
        (OnRecord::Nothing, Lang::Tr) => "bu değerin hangi yükleri geçtiği kayıtlı değil".into(),
        (OnRecord::Nothing, Lang::En) => "it is not on record which loads this value passed".into(),
        (OnRecord::EarlierLoads, Lang::Tr) => {
            "programın önceki bir sürümünün yükleriyle sınandı, şimdiki yüklerle sınanmadı".into()
        }
        (OnRecord::EarlierLoads, Lang::En) => {
            "tested with the loads of an earlier version of the program, not with those of now"
                .into()
        }
        (OnRecord::Loads([]), Lang::Tr) => {
            "programın yüküyle sınanmadı; bilgisayar kullanılırken izlenerek geçti".into()
        }
        (OnRecord::Loads([]), Lang::En) => {
            "not tested with a load of the program; it passed while the computer was in use".into()
        }
        (OnRecord::Loads(loads), lang) => {
            let loads: Vec<String> = loads.iter().map(|load| load_text(load, lang)).collect();
            loads.join(", ")
        }
    }
}

impl Executor {
    /// Notes which loads the attempt under way puts the cores of `changes`
    /// through: `runs` are all of its runs, those finished in earlier absences
    /// among them.
    pub(super) fn note_core_loads(&mut self, runs: &[BenchRun], changes: &[KnobChange]) {
        let cores = co_cores_of(changes).into_iter();
        let cores = cores.filter_map(|n| Some((n, first_cpu(&self.cores, n)?)));
        self.core_loads = cores.map(|(n, cpu)| (n, loads_of(runs, cpu))).collect();
    }

    /// The loads that `change`, which has just passed, finished. `None` for
    /// another knob, and for a core that an earlier attempt tested.
    pub(super) fn loads_passed(&self, change: &KnobChange) -> Option<PassedLoads> {
        let core = co_core_of(&change.knob).filter(|_| self.real_hardware)?;
        let loads = self.core_loads.get(&core)?;
        Some(PassedLoads::Finished(loads.clone()))
    }

    /// `history` for the model: that a value passed says nothing of its loads
    /// where they are not on record, and that is said.
    pub(super) fn name_unknown_loads(&self, mut history: Vec<TrialRecord>) -> Vec<TrialRecord> {
        let passed = history
            .iter_mut()
            .filter(|t| t.outcome == TrialOutcome::Passed && co_core_of(&t.knob).is_some());
        for row in passed.filter(|_| self.real_hardware) {
            row.loads
                .get_or_insert(PassedLoads::NotOnRecord(NotOnRecord::Unknown));
        }
        history
    }

    /// Which loads the kept curve-optimizer values passed, for the status:
    /// from the record of the very value that is kept, whatever the model says
    /// of it.
    pub(super) fn kept_loads_note(&self) -> Option<String> {
        let session = self.session.as_ref()?;
        if session.co_seen.is_empty() {
            return None;
        }
        let trials = self.store.stored_trials().unwrap_or_else(|e| {
            eprintln!("brain: {e}");
            Vec::new()
        });
        let of = |knob: &KnobId, value: i32| {
            let same = |t: &&StoredTrial| t.trial.knob == *knob && t.trial.value == value;
            let rows = || trials.iter().rev().filter(same);
            let newest = rows().find_map(|t| match &t.trial.loads {
                Some(PassedLoads::Finished(loads)) => Some((t, loads.as_slice())),
                _ => None,
            });
            match newest {
                None => OnRecord::Nothing,
                Some((t, _)) if t.passed_other_loads() => OnRecord::EarlierLoads,
                // Watched in use last, which takes back no test before it.
                Some((_, [])) if rows().any(StoredTrial::passed_other_loads) => {
                    OnRecord::EarlierLoads
                }
                Some((_, loads)) => OnRecord::Loads(loads),
            }
        };
        // Cores with the same value and the same record are named together.
        let mut groups: Vec<Alike> = Vec::new();
        let mut seen: Vec<_> = session
            .co_seen
            .iter()
            .filter_map(|s| Some((co_core_of(&s.knob)?, s)))
            .collect();
        seen.sort_by_key(|(core, _)| *core);
        for (core, seen) in seen {
            let loads = of(&seen.knob, seen.value);
            match groups
                .iter_mut()
                .find(|g| g.value == seen.value && g.loads == loads)
            {
                Some(group) => group.cores.push(core),
                None => groups.push(Alike {
                    value: seen.value,
                    loads,
                    cores: vec![core],
                }),
            }
        }
        let lang = self.cfg.lang;
        let mut text = match lang {
            Lang::Tr => "Korunan Curve Optimizer değerleri ve geçtikleri yükler, programın kendi kaydından.",
            Lang::En => "Kept Curve Optimizer values and the loads they passed, from the program's own record.",
        }
        .to_owned();
        for Alike {
            value,
            loads,
            cores,
        } in groups
        {
            let cores: Vec<String> = cores.iter().map(u32::to_string).collect();
            let (cores, loads) = (cores.join(", "), loads_text(loads, lang));
            text += &match lang {
                Lang::Tr => format!(" Çekirdek {cores} için {value}: {loads}."),
                Lang::En => format!(" Core {cores} at {value}: {loads}."),
            };
        }
        Some(text)
    }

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

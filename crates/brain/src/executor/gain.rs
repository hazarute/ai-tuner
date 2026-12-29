//! What the kept curve-optimizer values gain. Once every phase is done and
//! nothing else is owed, the same loads are run with the core values at
//! factory and as they are kept, while the user is away. The half at factory
//! is a candidate of the program's own, with the mark and the crash handling
//! of the reference that limit trials are compared with; the other half loads
//! what is kept, as the re-test does. A failure of the measurement is no
//! reason to ask the model, and after a few it is given up.

use std::collections::BTreeMap;

use aituner_ai::{
    ConsultReason, Difference, KeptGain, Lang, LoadGain, NoDifference, WindowSummary,
};
use aituner_schema::limits::moved_away;
use aituner_schema::{ApiError, KnobChange, KnobId, KnobState, Rejection, Stage};

use super::monitor::{Look, desired_target};
use super::plan::IdleWait;
use super::recheck::{KeptEnd, tuned_changes};
use super::speed::{PACKAGE_W, Part, ReferenceEnd, TEMP_C, is_co, shows_work};
use super::trial::{NotApplied, first_cpu};
use super::{Executor, MachineCrashed, add_reason, is_ceiling};
use crate::bench::CancelToken;
use crate::hwd_client::HwdError;
use crate::store::{Gain, GainReading, GainReadings, GainState, StepBackTarget, co_core_of};

/// The phase its runs are made under. No window of it is stored.
const PHASE_ID: &str = "co_gain";

/// Measurements without a result after which none is begun for the same values.
const MAX_TRIES: u32 = 3;

/// Stands for the tries once an error has ended it for good.
const GIVEN_UP: u32 = u32::MAX;

/// The pause after a measurement that failed, or could not be begun.
const PAUSE_MS: u64 = 60 * 60_000;

/// The pause after the first cut. Each further one doubles it, up to a day.
const CUT_PAUSE_MS: u64 = 30 * 60_000;
const MAX_CUT_PAUSE_MS: u64 = 24 * 60 * 60_000;

/// Differences below these are not told from chance: percent of speed, percent
/// of the package power and degrees.
const MIN_SPEED_PCT: f64 = 2.0;
const MIN_POWER_PCT: f64 = 3.0;
const MIN_TEMP_C: f64 = 2.0;

/// How a measurement ended without a result.
pub(super) enum GainEnd {
    /// The user came back, a command came or the computer slept.
    Cut,
    /// The next one may do better.
    Failed,
    /// So would every other one with these values.
    Hopeless,
}

impl GainState {
    /// Brings the state in line with `knobs`: what was measured, or tried, for
    /// other kept values counts no more. A knob that is not offered now has
    /// not changed.
    pub(super) fn follow(&mut self, knobs: &[KnobState]) {
        let kept = knobs
            .iter()
            .filter(|k| is_co(&k.spec.id) || is_ceiling(&k.spec.id));
        let mut of = self.of.clone();
        of.extend(kept.map(|k| (k.spec.id.clone(), k.lkg)));
        if of != self.of {
            *self = GainState {
                of,
                ..GainState::default()
            };
        }
    }

    fn is_wanted(&self, now: u64) -> bool {
        self.result.is_none() && self.tries < MAX_TRIES && self.not_before_ms <= now
    }

    /// Nothing more is measured for these values, however this one ends.
    pub(super) fn give_up(&mut self) {
        self.tries = GIVEN_UP;
    }
}

fn reading(window: &WindowSummary) -> GainReading {
    let shown = |name: &str| window.metrics.iter().find(|m| m.metric.as_str() == name);
    let sound = |value: f64| value.is_finite().then_some(value);
    GainReading {
        iterations_per_s: window.iterations_per_s,
        package_w: shown(PACKAGE_W).and_then(|m| sound(m.avg)),
        max_temp_c: shown(TEMP_C).and_then(|m| sound(m.max)),
    }
}

/// The two counted runs of a half.
fn readings(windows: &[(Part, WindowSummary)]) -> Option<GainReadings> {
    let of = |part| {
        let window = windows.iter().find(|(its, _)| *its == part);
        window.map(|(_, window)| reading(window))
    };
    let half = GainReadings {
        all_core: of(Part::AllCore)?,
        single_core: of(Part::SingleCore)?,
    };
    let works = |r: &GainReading| shows_work(r.iterations_per_s);
    (works(&half.all_core) && works(&half.single_core)).then_some(half)
}

/// `change`, unless `size` says that it is below `least`.
fn difference(change: f64, size: f64, least: f64) -> Difference {
    // A hair below the edge is the edge.
    if size.abs() + 1e-9 < least {
        return Difference::Not(NoDifference::BelowMeasurable);
    }
    Difference::Of((change * 10.0).round() / 10.0)
}

fn compare(factory: &GainReading, kept: &GainReading) -> LoadGain {
    let missing = Difference::Not(NoDifference::NotMeasured);
    let pct = |from: f64, to: f64| (to - from) / from * 100.0;
    let speed = pct(factory.iterations_per_s, kept.iterations_per_s);
    let watts = factory.package_w.filter(|w| *w > 0.0).zip(kept.package_w);
    let temps = factory.max_temp_c.zip(kept.max_temp_c);
    LoadGain {
        speed_pct: difference(speed, speed, MIN_SPEED_PCT),
        package_w: watts.map_or(missing, |(from, to)| {
            difference(to - from, pct(from, to), MIN_POWER_PCT)
        }),
        max_temp_c: temps.map_or(missing, |(from, to)| {
            difference(to - from, to - from, MIN_TEMP_C)
        }),
    }
}

impl Gain {
    /// What the model is told of it.
    pub(super) fn brief(&self) -> KeptGain {
        KeptGain {
            all_core: compare(&self.factory.all_core, &self.kept.all_core),
            single_core: compare(&self.factory.single_core, &self.kept.single_core),
            core: self.core,
        }
    }

    /// What the user is told of it.
    fn text(&self, lang: Lang) -> String {
        let brief = self.brief();
        let (factory, kept) = (&self.factory, &self.kept);
        let all = load_text(&brief.all_core, &factory.all_core, &kept.all_core, lang);
        let one = load_text(
            &brief.single_core,
            &factory.single_core,
            &kept.single_core,
            lang,
        );
        let core = self.core;
        match lang {
            Lang::Tr => format!(
                "Korunan Curve Optimizer değerlerinin değiştirdiği, programın aynı yükleri fabrika değerlerinde ve korunan değerlerde çalıştırarak ölçtüğü hâliyle. Bütün çekirdeklerde ağır yük: {all}. Çekirdek {core} üzerinde hafif yük: {one}."
            ),
            Lang::En => format!(
                "What the kept Curve Optimizer values change, as the program measured it with the same loads at factory and at the kept values. Heavy load on all cores: {all}. Light load on core {core}: {one}."
            ),
        }
    }
}

/// The figures of one load, in the words of the user.
fn load_text(gain: &LoadGain, factory: &GainReading, kept: &GainReading, lang: Lang) -> String {
    use Difference::{Not, Of};
    use NoDifference::{BelowMeasurable, NotMeasured};
    let speed = match (gain.speed_pct, lang) {
        (Of(pct), Lang::Tr) => {
            let size = format!("{:.1}", pct.abs()).replace('.', ",");
            let way = if pct > 0.0 { "arttı" } else { "azaldı" };
            format!("hız yüzde {size} {way}")
        }
        (Of(pct), Lang::En) => {
            let way = if pct > 0.0 { "higher" } else { "lower" };
            format!("speed {:.1} percent {way}", pct.abs())
        }
        (Not(BelowMeasurable), Lang::Tr) => "hızda ölçülebilir fark yok".into(),
        (Not(BelowMeasurable), Lang::En) => "no measurable difference in speed".into(),
        (Not(NotMeasured), Lang::Tr) => "hız ölçülemedi".into(),
        (Not(NotMeasured), Lang::En) => "speed not measured".into(),
    };
    let both = |from: Option<f64>, to: Option<f64>, unit: &str| {
        let (from, to) = (from.unwrap_or_default(), to.unwrap_or_default());
        match lang {
            Lang::Tr => format!("fabrikada {from:.0} {unit}, şimdi {to:.0} {unit}"),
            Lang::En => format!("{from:.0} {unit} at factory and {to:.0} {unit} now"),
        }
    };
    let power = both(factory.package_w, kept.package_w, "W");
    let power = match (gain.package_w, lang) {
        (Of(_), Lang::Tr) => format!("ortalama işlemci gücü {power}"),
        (Of(_), Lang::En) => format!("average package power {power}"),
        (Not(BelowMeasurable), Lang::Tr) => "işlemci gücünde ölçülebilir fark yok".into(),
        (Not(BelowMeasurable), Lang::En) => "no measurable difference in package power".into(),
        (Not(NotMeasured), Lang::Tr) => "işlemci gücü ölçülemedi".into(),
        (Not(NotMeasured), Lang::En) => "package power not measured".into(),
    };
    let temp = both(factory.max_temp_c, kept.max_temp_c, "°C");
    let temp = match (gain.max_temp_c, lang) {
        (Of(_), Lang::Tr) => format!("en yüksek sıcaklık {temp}"),
        (Of(_), Lang::En) => format!("highest temperature {temp}"),
        (Not(BelowMeasurable), Lang::Tr) => "sıcaklıkta ölçülebilir fark yok".into(),
        (Not(BelowMeasurable), Lang::En) => "no measurable difference in temperature".into(),
        (Not(NotMeasured), Lang::Tr) => "sıcaklık ölçülemedi".into(),
        (Not(NotMeasured), Lang::En) => "temperature not measured".into(),
    };
    [speed, power, temp].join(", ")
}

impl Executor {
    /// Whether the gain is to be measured as soon as the user is away: every
    /// phase is done, nothing else is owed, nobody else's candidate is on the
    /// hardware, and no question comes due before it would be over. The idle
    /// gate ends a wait over this, so it holds only where the next step begins
    /// the measurement.
    pub(super) fn gain_due(&self) -> bool {
        let Some(session) = &self.session else {
            return false;
        };
        let now = self.clock.now_unix_ms();
        let free = session.is_monitoring()
            && !session.user_stopped
            && !session.co_recheck
            && session.trial.is_none()
            && session.load_trial.is_none()
            && session.deferred_trial.is_none()
            && session.held_trials.is_empty()
            && session.owed_step_backs.is_empty()
            && session.pending_reasons.is_empty()
            && !self.reference_is_open()
            && !self.candidate_seen;
        // Six runs, and something for what is between them.
        let length = u64::try_from(self.cfg.baseline.as_millis()).unwrap_or(u64::MAX);
        let over = now.saturating_add(length.saturating_mul(7));
        self.real_hardware
            && self.gate.is_some()
            && free
            && !session.co_seen.is_empty()
            && session.gain.is_wanted(now)
            && self.consult_at().is_none_or(|at| at > over)
    }

    /// Measures the gain. The user is away. However it ends, the next one is
    /// not wanted at once.
    pub(super) async fn measure_gain(&mut self) -> Result<(), MachineCrashed> {
        let Some(gate) = self.gate.clone() else {
            return Ok(());
        };
        let why = "measuring what the kept values gain";
        let hold = match self.take_hold(&gate, why).await {
            IdleWait::Held(hold) => hold,
            IdleWait::Nothing => return Ok(()),
            IdleWait::Failed | IdleWait::TooLong => {
                self.put_gain_off(PAUSE_MS);
                return Ok(());
            }
        };
        let token = hold.cancel_token();
        let knobs = match self.hwd.knobs().await {
            Ok(knobs) => knobs,
            Err(e) => {
                eprintln!("brain: cannot measure the gain: {e}");
                self.put_gain_off(PAUSE_MS);
                return Ok(());
            }
        };
        self.note_seen(&knobs);
        let slow =
            |k: &KnobState| k.spec.factory_on_overheat && moved_away(&k.spec, k.factory, k.lkg);
        let slow_fan = knobs.iter().any(slow);
        if let Some(session) = &mut self.session {
            session.gain.slow_fan = slow_fan;
        }
        let core = self.gain_core(&knobs).filter(|_| !slow_fan);
        // What is logged already is not the doing of these loads.
        let (Some(core), true) = (core, self.gain_due()) else {
            self.put_gain_off(PAUSE_MS);
            return Ok(());
        };
        match self.look_at_log().await {
            Look::Clean => {}
            Look::Errors => return Ok(()),
            Look::Unread => {
                self.put_gain_off(PAUSE_MS);
                return Ok(());
            }
        }
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        // Stored before the first load: one that ends the program counts.
        session.gain.tries += 1;
        let of = session.gain.of.clone();
        self.publish(Stage::Testing, None);
        let measured = self.gain_halves(&token, &knobs, core).await?;
        drop(hold);
        self.end_gain(&of, measured);
        Ok(())
    }

    /// The core for the single-core run: the first tuned one. `None` where a
    /// tuned core is not offered or not known, so that not all is on that is
    /// kept.
    fn gain_core(&self, knobs: &[KnobState]) -> Option<u32> {
        let offered = |id: &KnobId| knobs.iter().any(|k| k.spec.id == *id);
        let seen = &self.session.as_ref()?.co_seen;
        if !seen.iter().all(|s| offered(&s.knob)) {
            return None;
        }
        let tuned = tuned_changes(knobs);
        let cores = tuned.iter().filter_map(|c| co_core_of(&c.knob));
        cores
            .min()
            .filter(|&core| first_cpu(&self.cores, core).is_some())
    }

    fn put_gain_off(&mut self, pause_ms: u64) {
        let now = self.clock.now_unix_ms();
        if let Some(session) = &mut self.session {
            session.gain.not_before_ms = now.saturating_add(pause_ms);
        }
    }

    /// Takes up how the measurement for the values in `of` ended.
    fn end_gain(&mut self, of: &BTreeMap<KnobId, i32>, measured: Result<Gain, GainEnd>) {
        let Some(session) = &mut self.session else {
            return;
        };
        let gain = &mut session.gain;
        // Other values are kept now, or an error has ended it for good.
        if gain.of != *of || gain.tries == GIVEN_UP {
            return;
        }
        let pause = match measured {
            Ok(result) => {
                gain.result = Some(result);
                gain.tries = 0;
                gain.cuts = 0;
                return;
            }
            Err(GainEnd::Cut) => {
                gain.tries = gain.tries.saturating_sub(1);
                let doubled = CUT_PAUSE_MS << gain.cuts.min(6);
                gain.cuts = gain.cuts.saturating_add(1);
                doubled.min(MAX_CUT_PAUSE_MS)
            }
            Err(GainEnd::Failed) => PAUSE_MS,
            Err(GainEnd::Hopeless) => {
                gain.give_up();
                return;
            }
        };
        self.put_gain_off(pause);
    }

    async fn gain_halves(
        &mut self,
        token: &CancelToken,
        knobs: &[KnobState],
        core: u32,
    ) -> Result<Result<Gain, GainEnd>, MachineCrashed> {
        let factory = match self.gain_at_factory(token, knobs, core).await? {
            Ok(factory) => factory,
            Err(end) => return Ok(Err(end)),
        };
        let runs = self.measure_runs(PHASE_ID, [false, false], core);
        let windows = match self.kept_runs(token, knobs, core, runs).await? {
            Ok(windows) => windows,
            Err(KeptEnd::Cut) => return Ok(Err(GainEnd::Cut)),
            Err(KeptEnd::Failed) => return Ok(Err(GainEnd::Failed)),
            Err(KeptEnd::Error) => return Ok(Err(GainEnd::Hopeless)),
        };
        let gain = readings(&windows).map(|kept| Gain {
            factory,
            kept,
            core,
        });
        Ok(gain.ok_or(GainEnd::Failed))
    }

    /// The half at factory: a candidate of the tuned core values alone, so
    /// that the limits and the fans are the same in both.
    async fn gain_at_factory(
        &mut self,
        token: &CancelToken,
        knobs: &[KnobState],
        core: u32,
    ) -> Result<Result<GainReadings, GainEnd>, MachineCrashed> {
        self.closed_reference = None;
        let mut windows = Vec::new();
        let mut end = self.apply_core_factory(knobs).await.err();
        if end.is_none() {
            for (part, run) in self.measure_runs(PHASE_ID, [false, false], core) {
                match self.reference_run(&run, token, knobs, true).await? {
                    Ok(window) => windows.push((part, window)),
                    Err(cut) => {
                        end = Some(match cut {
                            ReferenceEnd::Cut | ReferenceEnd::Returned => GainEnd::Cut,
                            _ => GainEnd::Failed,
                        });
                        break;
                    }
                }
            }
        }
        // Off the hardware again, with what the logs say of it.
        let Ok(closed) = self.shut_reference().await else {
            return Ok(Err(end.unwrap_or(GainEnd::Failed)));
        };
        let slept = closed.as_ref().is_some_and(|run| run.slept);
        let sound = closed
            .as_ref()
            .is_some_and(|run| !(run.failed || run.unread || run.killed || run.stopped));
        let told = self
            .session
            .as_ref()
            .is_none_or(|s| s.user_stopped || !s.pending_reasons.is_empty());
        Ok(match end {
            _ if closed.as_ref().is_some_and(|run| run.failed) => Err(GainEnd::Hopeless),
            // The computer slept: that is no fault of the measurement.
            _ if slept => Err(GainEnd::Cut),
            Some(end) => Err(end),
            None if !sound || told => Err(GainEnd::Failed),
            None => readings(&windows).ok_or(GainEnd::Failed),
        })
    }

    /// Puts every tuned core value to factory, with the mark that tells it
    /// from a trial and from the reference of one.
    async fn apply_core_factory(&mut self, knobs: &[KnobState]) -> Result<(), GainEnd> {
        self.cleanup_candidate()
            .await
            .map_err(|_| GainEnd::Failed)?;
        let failures = self.store.failure_points().map_err(|e| {
            eprintln!("brain: {e}");
            GainEnd::Failed
        })?;
        let mut changes = Vec::new();
        for KnobChange { knob, .. } in tuned_changes(knobs) {
            let Some(state) = knobs.iter().find(|k| k.spec.id == knob) else {
                continue;
            };
            let failed = failures.get(&knob).map_or(&[][..], Vec::as_slice);
            let value = desired_target(state, state.lkg, StepBackTarget::Factory, failed);
            // It would not be measured against factory.
            if value != state.factory {
                return Err(GainEnd::Hopeless);
            }
            changes.push(KnobChange { knob, value });
        }
        let error = match self.apply_reference(&changes, knobs, true).await {
            Ok(None) => return Ok(()),
            Ok(Some(error)) => error,
            Err(ReferenceEnd::Cut) => return Err(GainEnd::Cut),
            Err(ReferenceEnd::NotApplied(NotApplied::Blocked(_)) | _) => {
                return Err(GainEnd::Failed);
            }
        };
        eprintln!("brain: factory core values were not applied: {error}");
        if self.takes_stop(&error) {
            return Err(GainEnd::Cut);
        }
        Err(match error {
            HwdError::Api(ApiError::KnobRejected {
                rejection: Rejection::MarginTooSmall { .. },
                ..
            }) => GainEnd::Hopeless,
            _ => GainEnd::Failed,
        })
    }

    /// The result, if it is of what is kept now.
    fn gain_known(&self) -> Option<&GainState> {
        let session = self.session.as_ref()?;
        let gain = &session.gain;
        let its = |id: &KnobId, value: i32| gain.of.get(id) == Some(&value);
        let seen = &session.co_seen;
        (!seen.is_empty() && seen.iter().all(|s| its(&s.knob, s.value))).then_some(gain)
    }

    pub(super) fn gain_brief(&self) -> Option<KeptGain> {
        Some(self.gain_known()?.result.as_ref()?.brief())
    }

    /// What the status says of the gain.
    pub(super) fn gain_note(&self) -> Option<String> {
        let gain = self.gain_known()?;
        let lang = self.cfg.lang;
        if let Some(result) = &gain.result {
            return Some(result.text(lang));
        }
        // One that is under way has its try counted already.
        let measuring = self.session.as_ref()?.stage == Stage::Testing;
        let text = match (gain.slow_fan, gain.tries >= MAX_TRIES && !measuring, lang) {
            (true, _, Lang::Tr) => {
                "Korunan Curve Optimizer değerlerinin kazancı, bir fan fabrika değerinden yavaş tutulurken ölçülmüyor: bu fan fabrika değerlerindeki işlemciye yetmeyebilir."
            }
            (true, _, Lang::En) => {
                "What the kept Curve Optimizer values gain is not measured while a fan is kept slower than factory: it may not cool the CPU enough at factory values."
            }
            (_, true, Lang::Tr) => "Korunan Curve Optimizer değerlerinin kazancı ölçülemedi.",
            (_, true, Lang::En) => {
                "What the kept Curve Optimizer values gain could not be measured."
            }
            _ => return None,
        };
        Some(text.to_owned())
    }

    /// A hardware error, or a crash, came while the core values were at
    /// factory for this. It is told as any other is, and says nothing of a
    /// limit or of a kept value; the measurement is not made again.
    pub(super) fn note_gain_failure(&mut self, reason: ConsultReason) {
        if let Some(session) = &mut self.session {
            session.gain.give_up();
            add_reason(&mut session.pending_reasons, reason);
        }
        self.void_progress();
    }
}

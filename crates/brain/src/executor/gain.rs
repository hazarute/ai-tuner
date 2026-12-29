//! What the kept curve-optimizer values gain. Once every phase is done and
//! nothing else is owed, the same loads are run with the core values at
//! factory and as they are kept, while the user is away. The half at factory
//! is a candidate of the program's own, with the mark and the crash handling
//! of the reference that limit trials are compared with; the other half loads
//! what is kept, as the re-test does. A measurement that is cut, fails or
//! cannot begin is no reason to ask the model, and after a few without a
//! result it is given up. A hardware error, a crash or an overheat in it is
//! told to the model once, as anywhere else.

use std::collections::BTreeMap;
use std::time::Duration;

use aituner_ai::{
    ConsultReason, Difference, KeptGain, Lang, LoadGain, NoDifference, WindowSummary,
};
use aituner_schema::limits::moved_away;
use aituner_schema::{
    ApiError, GainMeasurement, GainStage, KnobChange, KnobId, KnobState, Rejection, Stage,
};

use super::monitor::{Look, desired_target};
use super::plan::IdleWait;
use super::recheck::{KeptEnd, tuned_changes};
use super::speed::{PACKAGE_W, Part, ReferenceEnd, TEMP_C, is_co, shows_work};
use super::trial::{NotApplied, first_cpu};
use super::{Executor, MachineCrashed, add_reason, is_ceiling};
use crate::bench::CancelToken;
use crate::hwd_client::HwdError;
use crate::store::{
    Gain, GainReading, GainReadings, GainState, GainTrouble, StepBackTarget, co_core_of,
};

/// The phase its runs are made under. No window of it is stored.
const PHASE_ID: &str = "co_gain";

/// Measurements without a result, or tries at beginning one, after which none
/// is made for the same values.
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
    Hopeless(GainTrouble),
}

/// What comes before the measurement.
#[derive(Clone, Copy)]
enum Before {
    /// Tuning is stopped.
    Start,
    Plan,
    /// Somebody else's candidate.
    Candidate,
    /// A kept value is stepped back, or a measurement before is closed.
    Settling,
    Question,
    Retest,
    Trial,
}

impl Before {
    fn text(self, lang: Lang) -> &'static str {
        let (en, tr) = match self {
            Self::Start => ("Tuning is stopped.", "Ayarlama durdurulmuş."),
            Self::Plan => (
                "The trials of the plan are not over.",
                "Plandaki denemeler bitmedi.",
            ),
            Self::Candidate => (
                "A setting that somebody else is trying out is on the hardware.",
                "Donanımda başkasının denediği bir ayar var.",
            ),
            Self::Settling => (
                "The kept values are being brought in order first.",
                "Önce korunan değerler düzene sokuluyor.",
            ),
            Self::Question => ("The model is asked first.", "Önce modele danışılacak."),
            Self::Retest => (
                "The kept values are tested again first, while you are away.",
                "Önce korunan değerler, siz uzaktayken yeniden sınanacak.",
            ),
            Self::Trial => (
                "A trial that waits goes first.",
                "Bekleyen bir deneme önce yapılacak.",
            ),
        };
        said(en, tr, lang)
    }
}

impl GainTrouble {
    fn text(self, lang: Lang) -> &'static str {
        let (en, tr) = match self {
            Self::Cut => (
                "The computer was used, slept or got a command during it.",
                "Ölçüm sırasında bilgisayar kullanıldı, uyudu ya da programa bir komut verildi.",
            ),
            Self::NoResult => ("It ended without a result.", "Ölçüm sonuç vermeden bitti."),
            Self::Hardware => (
                "An error, a crash or an overheat came during it.",
                "Ölçüm sırasında bir hata, çökme ya da aşırı ısınma oldu.",
            ),
            Self::NoFactory => (
                "The factory values cannot be put on for it.",
                "Fabrika değerleri bu ölçüm için uygulanamıyor.",
            ),
            Self::NotAwake => (
                "The computer could not be kept awake for it.",
                "Bilgisayarın ölçüm boyunca uyanık kalması sağlanamadı.",
            ),
            Self::NoCore => (
                "A tuned core is not offered at the moment.",
                "Ayarlanan bir çekirdek şu anda sunulmuyor.",
            ),
            Self::NoAnswer => (
                "The hardware service did not answer.",
                "Donanım servisi yanıt vermedi.",
            ),
            Self::LogUnread => (
                "The log of hardware errors could not be read.",
                "Donanım hatalarının kaydı okunamadı.",
            ),
        };
        said(en, tr, lang)
    }
}

fn said(en: &'static str, tr: &'static str, lang: Lang) -> &'static str {
    match lang {
        Lang::En => en,
        Lang::Tr => tr,
    }
}

fn slow_fan_text(lang: Lang) -> &'static str {
    said(
        "A fan is kept slower than factory and may not cool the CPU enough at factory values.",
        "Bir fan fabrika değerinden yavaş tutuluyor ve fabrika değerlerindeki işlemciye yetmeyebilir.",
        lang,
    )
}

fn no_gate_text(lang: Lang) -> &'static str {
    said(
        "It cannot be told when you are away.",
        "Bilgisayarın başında olup olmadığınız anlaşılamıyor.",
        lang,
    )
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
        self.result.is_none() && !self.is_over() && self.not_before_ms <= now
    }

    /// Whether none is made any more for these values.
    fn is_over(&self) -> bool {
        self.tries >= MAX_TRIES || self.hindered >= MAX_TRIES
    }

    /// Nothing more is measured for these values, however this one ends.
    fn give_up(&mut self, why: GainTrouble) {
        self.tries = GIVEN_UP;
        self.why = Some(why);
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

/// Two figures that differ, with as few decimals as show that they do.
fn apart(from: f64, to: f64) -> (String, String) {
    let with = |decimals: usize| (format!("{from:.decimals$}"), format!("{to:.decimals$}"));
    let shown = (0..3).map(with).find(|(from, to)| from != to);
    shown.unwrap_or_else(|| with(3))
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
        let (from, to) = apart(from.unwrap_or_default(), to.unwrap_or_default());
        match lang {
            Lang::Tr => {
                let (from, to) = (from.replace('.', ","), to.replace('.', ","));
                format!("fabrikada {from} {unit}, şimdi {to} {unit}")
            }
            Lang::En => format!("{from} {unit} at factory and {to} {unit} now"),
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
        let now = self.clock.now_unix_ms();
        self.gain_may_begin() && self.session.as_ref().is_some_and(|s| s.gain.is_wanted(now))
    }

    /// The same, whatever the state of the measurement itself says.
    fn gain_may_begin(&self) -> bool {
        self.real_hardware
            && self.gate.is_some()
            && self.session.as_ref().is_some_and(|s| !s.co_seen.is_empty())
            && self.before_gain().is_none()
    }

    /// The time left until one that was put off may begin.
    pub(super) fn until_gain(&self) -> Option<Duration> {
        let gain = &self.session.as_ref()?.gain;
        let left = gain
            .not_before_ms
            .checked_sub(self.clock.now_unix_ms())
            .filter(|left| *left > 0)?;
        (gain.result.is_none() && !gain.is_over() && self.gain_may_begin())
            .then(|| Duration::from_millis(left))
    }

    /// What comes before the measurement now.
    fn before_gain(&self) -> Option<Before> {
        let session = self.session.as_ref()?;
        // Six runs, and something for what is between them.
        let length = u64::try_from(self.cfg.baseline.as_millis()).unwrap_or(u64::MAX);
        let over = self
            .clock
            .now_unix_ms()
            .saturating_add(length.saturating_mul(7));
        let trials = [&session.trial, &session.load_trial, &session.deferred_trial];
        if session.user_stopped {
            Some(Before::Start)
        } else if !session.is_monitoring() {
            Some(Before::Plan)
        } else if self.candidate_seen {
            Some(Before::Candidate)
        } else if !session.owed_step_backs.is_empty() || self.reference_is_open() {
            Some(Before::Settling)
        } else if !session.pending_reasons.is_empty()
            || self.consult_at().is_some_and(|at| at <= over)
        {
            Some(Before::Question)
        } else if session.co_recheck {
            Some(Before::Retest)
        } else if trials.iter().any(|t| t.is_some()) || !session.held_trials.is_empty() {
            Some(Before::Trial)
        } else {
            None
        }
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
                self.hinder_gain(GainTrouble::NotAwake);
                return Ok(());
            }
        };
        let token = hold.cancel_token();
        let knobs = match self.hwd.knobs().await {
            Ok(knobs) => knobs,
            Err(e) => {
                eprintln!("brain: cannot measure the gain: {e}");
                self.hinder_gain(GainTrouble::NoAnswer);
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
        // What is kept may be something else than before the wait.
        if !self.gain_due() {
            return Ok(());
        }
        if slow_fan {
            self.put_gain_off(PAUSE_MS);
            return Ok(());
        }
        let Some(core) = self.gain_core(&knobs) else {
            self.hinder_gain(GainTrouble::NoCore);
            return Ok(());
        };
        // What is logged already is not the doing of these loads.
        match self.look_at_log().await {
            Look::Clean => {}
            Look::Errors => return Ok(()),
            Look::Unread if self.inbox.is_pending() => return Ok(()),
            Look::Unread => {
                self.hinder_gain(GainTrouble::LogUnread);
                return Ok(());
            }
        }
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        // Stored before the first load: one that ends the program counts.
        session.gain.tries += 1;
        session.gain.why = Some(GainTrouble::NoResult);
        let of = session.gain.of.clone();
        self.gain_running = true;
        self.publish(Stage::Testing, None);
        let measured = self.gain_halves(&token, &knobs, core).await;
        self.gain_running = false;
        let measured = measured?;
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

    /// One could not even be begun, because of `why`.
    fn hinder_gain(&mut self, why: GainTrouble) {
        if let Some(session) = &mut self.session {
            session.gain.hindered += 1;
            session.gain.why = Some(why);
        }
        self.put_gain_off(PAUSE_MS);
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
                gain.why = None;
                return;
            }
            Err(GainEnd::Cut) => {
                gain.tries = gain.tries.saturating_sub(1);
                gain.why = Some(GainTrouble::Cut);
                let doubled = CUT_PAUSE_MS << gain.cuts.min(6);
                gain.cuts = gain.cuts.saturating_add(1);
                doubled.min(MAX_CUT_PAUSE_MS)
            }
            Err(GainEnd::Failed) => PAUSE_MS,
            Err(GainEnd::Hopeless(why)) => {
                gain.give_up(why);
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
            Err(KeptEnd::Error) => return Ok(Err(GainEnd::Hopeless(GainTrouble::Hardware))),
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
            _ if closed.as_ref().is_some_and(|run| run.failed) => {
                Err(GainEnd::Hopeless(GainTrouble::Hardware))
            }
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
                return Err(GainEnd::Hopeless(GainTrouble::NoFactory));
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
            }) => GainEnd::Hopeless(GainTrouble::NoFactory),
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
        let over = gain.is_over() && !self.gain_running;
        let text = match (gain.slow_fan, over, lang) {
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
        let why = gain.why.filter(|_| !gain.slow_fan);
        let why = why.map(|why| format!(" {}", why.text(lang)));
        Some(format!("{text}{}", why.unwrap_or_default()))
    }

    /// How the measurement stands, for the status.
    pub(super) fn gain_measurement(&self) -> Option<GainMeasurement> {
        let session = self.session.as_ref()?;
        if !self.real_hardware || session.co_seen.is_empty() {
            return None;
        }
        let lang = self.cfg.lang;
        let known = self.gain_known();
        let why = known.and_then(|gain| gain.why).map(|why| why.text(lang));
        let now = self.clock.now_unix_ms();
        let mut not_before_ms = None;
        let (state, reason) = if self.gain_running {
            (GainStage::Running, None)
        } else if known.is_some_and(|gain| gain.result.is_some()) {
            (GainStage::Measured, None)
        } else if known.is_some_and(|gain| gain.slow_fan) {
            (GainStage::NotMeasured, Some(slow_fan_text(lang)))
        } else if known.is_some_and(GainState::is_over) {
            (GainStage::NotMeasured, why)
        } else if self.gate.is_none() {
            (GainStage::NotMeasured, Some(no_gate_text(lang)))
        } else if let Some(before) = self.before_gain() {
            (GainStage::Waits, Some(before.text(lang)))
        } else if let Some(gain) = known.filter(|gain| gain.not_before_ms > now) {
            not_before_ms = Some(gain.not_before_ms);
            (GainStage::PutOff, why)
        } else {
            (GainStage::Due, None)
        };
        Some(GainMeasurement {
            state,
            not_before_ms,
            reason: reason.map(str::to_owned),
        })
    }

    /// A hardware error, or a crash, came while the core values were at
    /// factory for this. It is told as any other is, and says nothing of a
    /// limit or of a kept value; the measurement is not made again.
    pub(super) fn note_gain_failure(&mut self, reason: ConsultReason) {
        if let Some(session) = &mut self.session {
            session.gain.give_up(GainTrouble::Hardware);
            add_reason(&mut session.pending_reasons, reason);
        }
        self.void_progress();
    }
}

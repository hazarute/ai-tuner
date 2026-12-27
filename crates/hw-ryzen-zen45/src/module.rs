//! High-level [`HwModule`] implementation for AMD Ryzen Zen 4 / Zen 5 CPUs.

use std::collections::BTreeMap;
use std::time::Duration;

use aituner_hw_api::{HwError, HwModule};
use aituner_schema::{Direction, KnobId, KnobSpec, MetricId, Sample, ThermalLimit, Unit};

use crate::access::{AccessError, Backend, Mailbox, PmTable};
use crate::cores::{self, CoreAddr, CoreInfo};
use crate::smu::{self, SmuStatus};
use crate::table::{self, Family, PmLayout, Verified};

pub(crate) const CO_HW_MIN: i32 = -50;
pub(crate) const CO_HW_MAX: i32 = 50;
const BOOST_HW_MIN: i32 = 2000;
const BOOST_HW_MAX: i32 = 6500;
const PM_POLL_PAUSE: Duration = Duration::from_millis(100);
const PM_POLL_ATTEMPTS: usize = 10;
/// How far a PM table limit may be off a whole number and still mean it. The
/// SMU turns milliwatts and milliamperes into 32-bit floats, so a limit of
/// 1000 reads as 1000.00006. Stays below 0.001, the smallest step a command
/// can carry: a limit that much lower is another limit.
const PM_ROUNDING: f64 = 0.0005;
const THERMAL_LIMIT_C: f64 = 97.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PmKnobKind {
    Ppt,
    Tdc,
    Edc,
    TempLimit,
}

impl PmKnobKind {
    fn read(self, layout: &PmLayout, bytes: &[u8]) -> Result<f32, AccessError> {
        match self {
            Self::Ppt => layout.ppt_limit(bytes),
            Self::Tdc => layout.tdc_limit(bytes),
            Self::Edc => layout.edc_limit(bytes),
            Self::TempLimit => layout.tctl_limit(bytes),
        }
    }
}

struct PmKnobDef {
    kind: PmKnobKind,
    id: &'static str,
    unit: Unit,
    hw_min: i32,
    hw_max: i32,
    safe_min: i32,
    safe_max: i32,
    max_delta: i32,
    margin: u32,
    write_cmd: u32,
    milli_scaled: bool,
}

const PM_KNOB_DEFS: &[PmKnobDef] = &[
    PmKnobDef {
        kind: PmKnobKind::Ppt,
        id: "cpu.ppt_w",
        unit: Unit::Watt,
        hw_min: 10,
        hw_max: 1000,
        safe_min: 45,
        safe_max: 1000,
        max_delta: 25,
        margin: 5,
        write_cmd: table::PPT_WRITE,
        milli_scaled: true,
    },
    PmKnobDef {
        kind: PmKnobKind::Tdc,
        id: "cpu.tdc_a",
        unit: Unit::Ampere,
        hw_min: 10,
        hw_max: 1000,
        safe_min: 30,
        safe_max: 1000,
        max_delta: 15,
        margin: 5,
        write_cmd: table::TDC_WRITE,
        milli_scaled: true,
    },
    PmKnobDef {
        kind: PmKnobKind::Edc,
        id: "cpu.edc_a",
        unit: Unit::Ampere,
        hw_min: 10,
        hw_max: 1000,
        safe_min: 45,
        safe_max: 1000,
        max_delta: 20,
        margin: 5,
        write_cmd: table::EDC_WRITE,
        milli_scaled: true,
    },
    PmKnobDef {
        kind: PmKnobKind::TempLimit,
        id: "cpu.temp_limit_c",
        unit: Unit::Celsius,
        hw_min: 40,
        hw_max: 95,
        safe_min: 60,
        safe_max: 95,
        max_delta: 5,
        margin: 2,
        write_cmd: table::TCTL_WRITE,
        milli_scaled: false,
    },
];

fn parse_knob_id(s: &str) -> KnobId {
    KnobId::try_from(s).expect("valid knob id")
}

fn parse_metric_id(s: &str) -> MetricId {
    MetricId::try_from(s).expect("valid metric id")
}

fn sanitize_model_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_underscore = true;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
    }
    if out.ends_with('_') {
        out.pop();
    }
    out
}

fn map_access_error(err: AccessError) -> HwError {
    match err {
        AccessError::Status {
            status: SmuStatus::RejectedBusy | SmuStatus::Timeout,
            ..
        } => HwError::NotReady(err.to_string()),
        AccessError::NotPresent(m) => HwError::Device(m),
        AccessError::Io(m) => HwError::Io(m),
        other => HwError::Device(other.to_string()),
    }
}

/// The whole number a PM table limit stands for. A real fraction is cut off,
/// so a limit written back is never above what was read.
fn floor_pm_limit(val: f32) -> Result<i32, HwError> {
    if !val.is_finite() {
        return Err(HwError::Device(format!("non-finite PM value: {val}")));
    }
    let floored = (f64::from(val) + PM_ROUNDING).floor();
    if floored < f64::from(i32::MIN) || floored > f64::from(i32::MAX) {
        return Err(HwError::Device(format!(
            "PM value out of i32 range: {floored}"
        )));
    }
    Ok(floored as i32)
}

/// Waits (bounded) while the SMU is shown not to answer: a boost limit of 0
/// is the form of a command the driver did not hand to the SMU.
fn read_boost_raw(backend: &mut dyn Backend) -> Result<u32, HwError> {
    for attempt in 0..=smu::MAX_RETRIES {
        let out = smu::send(backend, Mailbox::Rsmu, table::BOOST_READ, [0; 6])
            .map_err(map_access_error)?;
        if out[0] != 0 {
            return Ok(out[0]);
        }
        if attempt < smu::MAX_RETRIES {
            backend.pause(smu::RETRY_PAUSE);
        }
    }
    Err(HwError::NotReady(
        "SMU did not process BOOST_READ (limit read as 0)".into(),
    ))
}

fn read_co(backend: &mut dyn Backend, addr: CoreAddr) -> Result<i32, HwError> {
    let arg = smu::co_read_arg(addr);
    // The argument word of slot 0 of CCD 0 is 0, so a command the SMU did not
    // process (answer: the argument, unchanged) looks like a margin of 0. That
    // answer counts only when the SMU is shown to answer, before and after.
    let ambiguous = arg == 0;
    if ambiguous {
        read_boost_raw(backend)?;
    }
    let mut answer = None;
    for attempt in 0..=smu::MAX_RETRIES {
        let out = smu::send(backend, Mailbox::Rsmu, table::CO_READ, [arg, 0, 0, 0, 0, 0])
            .map_err(map_access_error)?;
        if !smu::echo_suspect(arg, out[0]) {
            answer = Some(out[0]);
            break;
        }
        if attempt < smu::MAX_RETRIES {
            backend.pause(smu::RETRY_PAUSE);
        }
    }
    let Some(raw) = answer else {
        return Err(HwError::NotReady(format!(
            "SMU did not process CO_READ (argument {arg:#010x} echoed)"
        )));
    };
    if ambiguous && raw == 0 {
        read_boost_raw(backend)?;
    }
    let val = smu::decode_co(raw);
    if !(CO_HW_MIN..=CO_HW_MAX).contains(&val) {
        return Err(HwError::Device(format!(
            "CO value {val} outside hardware range {CO_HW_MIN}..={CO_HW_MAX}"
        )));
    }
    Ok(val)
}

/// The bounded waits of one module construction share one budget: once a
/// read has waited the whole time and the device still was not ready, every
/// later read gets a single try. Otherwise a device that never answers would
/// be waited for once per read.
#[derive(Default)]
struct ReadyBudget {
    spent: bool,
}

impl ReadyBudget {
    /// Pauses before the next ask while `last` says not ready, as long as the
    /// budget holds; returns whether another ask is due.
    fn wait_again<T>(
        &mut self,
        backend: &mut dyn Backend,
        last: &Result<T, HwError>,
        n: usize,
    ) -> bool {
        if !matches!(last, Err(HwError::NotReady(_))) {
            return false;
        }
        if self.spent || n >= smu::READY_WAIT_ATTEMPTS {
            self.spent = true;
            return false;
        }
        backend.pause(smu::READY_WAIT_PAUSE);
        true
    }
}

/// Repeats `read` while it answers [`HwError::NotReady`], for a bounded time
/// that `budget` shares with the other reads of the construction.
fn wait_until_ready<T>(
    backend: &mut dyn Backend,
    budget: &mut ReadyBudget,
    mut read: impl FnMut(&mut dyn Backend) -> Result<T, HwError>,
) -> Result<T, HwError> {
    let mut last = read(backend);
    let mut n = 0;
    while budget.wait_again(backend, &last, n) {
        n += 1;
        last = read(backend);
    }
    last
}

fn read_boost(backend: &mut dyn Backend) -> Result<i32, HwError> {
    let raw = read_boost_raw(backend)?;
    let val = i32::try_from(raw)
        .map_err(|_| HwError::Device(format!("boost limit {raw} overflows i32")))?;
    if !(BOOST_HW_MIN..=BOOST_HW_MAX).contains(&val) {
        return Err(HwError::Device(format!(
            "boost limit {val} outside hardware range {BOOST_HW_MIN}..={BOOST_HW_MAX}"
        )));
    }
    Ok(val)
}

/// The driver hands out an empty table when its transfer command fails: that
/// is an SMU not ready, while any other wrong length is an error.
fn read_pm_table(backend: &mut dyn Backend) -> Result<PmTable, HwError> {
    let pm = backend.pm_table().map_err(map_access_error)?;
    if pm.bytes.is_empty() {
        return Err(HwError::NotReady("PM table read as empty".into()));
    }
    Ok(pm)
}

fn read_raw_pm_for_kind(
    backend: &mut dyn Backend,
    family: Family,
    kind: PmKnobKind,
) -> Result<f32, HwError> {
    let pm = read_pm_table(backend)?;
    let layout = PmLayout::for_version(family, pm.version).ok_or_else(|| {
        HwError::Device(format!("unsupported PM table version {:#010x}", pm.version))
    })?;
    kind.read(&layout, &pm.bytes).map_err(map_access_error)
}

fn read_pm_for_kind(
    backend: &mut dyn Backend,
    family: Family,
    kind: PmKnobKind,
) -> Result<i32, HwError> {
    floor_pm_limit(read_raw_pm_for_kind(backend, family, kind)?)
}

fn co_spec(id: KnobId, label: String) -> KnobSpec {
    KnobSpec {
        id,
        unit: Unit::Step,
        step: 1,
        hw_min: CO_HW_MIN,
        hw_max: CO_HW_MAX,
        safe_min: -40,
        safe_max: 10,
        max_delta_per_change: 5,
        stable_direction: Direction::Increase,
        min_margin_steps: 3,
        above_factory_requires_highest_performance: false,
        never_above_factory: false,
        factory_on_overheat: false,
        label: Some(label),
        readback: true,
    }
}

fn boost_spec(never_above_factory: bool) -> KnobSpec {
    KnobSpec {
        id: parse_knob_id("cpu.boost_limit_mhz"),
        unit: Unit::Mhz,
        step: 25,
        hw_min: BOOST_HW_MIN,
        hw_max: BOOST_HW_MAX,
        safe_min: 3000,
        safe_max: 6500,
        max_delta_per_change: 25,
        stable_direction: Direction::Decrease,
        min_margin_steps: 2,
        above_factory_requires_highest_performance: true,
        never_above_factory,
        factory_on_overheat: false,
        label: None,
        readback: true,
    }
}

fn pm_spec(def: &PmKnobDef) -> KnobSpec {
    KnobSpec {
        id: parse_knob_id(def.id),
        unit: def.unit,
        step: 1,
        hw_min: def.hw_min,
        hw_max: def.hw_max,
        safe_min: def.safe_min,
        safe_max: def.safe_max,
        max_delta_per_change: def.max_delta,
        stable_direction: Direction::Decrease,
        min_margin_steps: def.margin,
        above_factory_requires_highest_performance: false,
        never_above_factory: true,
        factory_on_overheat: false,
        label: None,
        readback: true,
    }
}

/// Write families are offered only on a part whose model name says `Ryzen`
/// and not `X3D`: the X3D write path has not been measured, and a part with
/// the same CPUID but another brand (a server part) is not a desktop Ryzen.
pub fn writes_allowed(model_name: &str) -> bool {
    let upper = model_name.to_ascii_uppercase();
    upper.contains("RYZEN") && !upper.contains("X3D")
}

fn probe_co(
    backend: &mut dyn Backend,
    budget: &mut ReadyBudget,
    family: Family,
    cores_res: &Result<Vec<CoreInfo>, String>,
    verified: Verified,
) -> Result<Vec<(u32, CoreAddr)>, &'static str> {
    if !verified.co {
        return Err("co (unverified)");
    }
    let core_list = match cores_res {
        Ok(list) if !list.is_empty() => list,
        _ => return Err("co (topology unavailable)"),
    };

    let fuse_res = cores::read_fuse_map(backend, family);
    let addrs = cores::core_addresses(core_list, fuse_res.as_ref().map_err(String::as_str))
        .map_err(|_| "co (fuse/topology mismatch)")?;

    if let Ok(ref fuses) = fuse_res
        && fuses.ccds.iter().any(|&(_, mask)| mask != 0)
    {
        let mut probe = cores::probe_slots(backend, fuses);
        let mut n = 0;
        while matches!(probe, Err(cores::SlotProbeError::NotReady(_))) && !budget.spent {
            if n >= smu::READY_WAIT_ATTEMPTS {
                budget.spent = true;
                break;
            }
            n += 1;
            backend.pause(smu::READY_WAIT_PAUSE);
            probe = cores::probe_slots(backend, fuses);
        }
        match probe {
            Ok(()) => {}
            // The mapping is not proven while the slots cannot be probed.
            Err(cores::SlotProbeError::NotReady(_)) => return Err("co (slot probe not ready)"),
            Err(cores::SlotProbeError::Mismatch(_)) => return Err("co (slot probe failed)"),
        }
    }

    let mut indices: Vec<u32> = core_list.iter().map(|c| c.index).collect();
    indices.sort_unstable();

    let mut entries = Vec::with_capacity(indices.len());
    for (index, addr) in indices.into_iter().zip(addrs) {
        // The mapping is known here: a device that stays not ready keeps its
        // knob, and the not-ready answer reaches the daemon's own retry.
        match wait_until_ready(backend, budget, |b| read_co(b, addr)) {
            Ok(_) | Err(HwError::NotReady(_)) => {}
            Err(_) => return Err("co (unreadable or out of range)"),
        }
        entries.push((index, addr));
    }
    Ok(entries)
}

/// What the module start learns from the PM table.
enum PmStart {
    /// A table of a verified version.
    Read(PmTable, PmLayout),
    /// The version is verified, but the table stayed empty: the knobs are
    /// offered and their reads answer not ready, for the daemon's own retry.
    Unfilled,
    /// No PM knob is offered.
    Closed,
}

fn validated_pm_snapshot(
    backend: &mut dyn Backend,
    budget: &mut ReadyBudget,
    family: Family,
    verified: Verified,
) -> PmStart {
    let layout_of = |version: u32| {
        verified
            .pm_versions
            .contains(&version)
            .then(|| PmLayout::for_version(family, version))
            .flatten()
    };
    // Only a table of a verified version is worth waiting for.
    let mut unfilled = false;
    let read = wait_until_ready(backend, budget, |b| {
        let pm = b.pm_table().map_err(map_access_error)?;
        unfilled = pm.bytes.is_empty() && layout_of(pm.version).is_some();
        if unfilled {
            return Err(HwError::NotReady("PM table read as empty".into()));
        }
        Ok(pm)
    });
    match read {
        Ok(pm) => match layout_of(pm.version) {
            Some(layout) => PmStart::Read(pm, layout),
            None => PmStart::Closed,
        },
        Err(HwError::NotReady(_)) if unfilled => PmStart::Unfilled,
        Err(_) => PmStart::Closed,
    }
}

/// Hardware module driving an AMD Ryzen Zen 4 / Zen 5 CPU via a [`Backend`].
pub struct RyzenModule {
    backend: Box<dyn Backend>,
    family: Family,
    hardware_id: String,
    driver_ok: bool,
    knobs: Vec<KnobSpec>,
    co_addrs: BTreeMap<KnobId, CoreAddr>,
    pm_knobs: BTreeMap<KnobId, &'static PmKnobDef>,
    boost_id: KnobId,
    freq_sources: Vec<(MetricId, u32)>,
}

impl RyzenModule {
    /// Probes CPU identity, driver codename, and verified knob capabilities.
    ///
    /// Returns `None` when the CPU cannot be identified or belongs to an
    /// unsupported family. When the driver is absent or its codename disagrees,
    /// returns a read-only module whose `telemetry()` still works.
    pub fn new(
        mut backend: Box<dyn Backend>,
        cores: Result<Vec<CoreInfo>, String>,
        verified: Option<Verified>,
    ) -> Option<RyzenModule> {
        let id = backend.identity().ok()?;
        let family = table::family_of(id.family, id.model)?;
        let verified = verified.unwrap_or_else(|| Verified::for_family(family));

        let hardware_id = format!(
            "ryzen:{:x}-{:x}-{:x}:{}:{}c",
            id.family,
            id.model,
            id.stepping,
            sanitize_model_name(&id.model_name),
            id.cores
        );

        let freq_sources: Vec<(MetricId, u32)> = match &cores {
            Ok(list) => list
                .iter()
                .filter_map(|c| {
                    c.logical_cpus.first().map(|&cpu| {
                        (
                            parse_metric_id(&format!("cpu.core{}.freq_mhz", c.index)),
                            cpu,
                        )
                    })
                })
                .collect(),
            Err(_) => (0..id.cores)
                .map(|n| (parse_metric_id(&format!("cpu.core{n}.freq_mhz")), n))
                .collect(),
        };

        let boost_id = parse_knob_id("cpu.boost_limit_mhz");
        let driver_ok = matches!(backend.codename(), Ok(c) if c == family.codename());
        if !driver_ok {
            eprintln!("ryzen-zen45: driver missing or codename mismatch; running read-only");
            return Some(RyzenModule {
                backend,
                family,
                hardware_id,
                driver_ok: false,
                knobs: Vec::new(),
                co_addrs: BTreeMap::new(),
                pm_knobs: BTreeMap::new(),
                boost_id,
                freq_sources,
            });
        }

        if !writes_allowed(&id.model_name) {
            eprintln!(
                "ryzen-zen45: monitor only: the write path of this model is not measured (X3D, or not a Ryzen model name)"
            );
            return Some(RyzenModule {
                backend,
                family,
                hardware_id,
                driver_ok: true,
                knobs: Vec::new(),
                co_addrs: BTreeMap::new(),
                pm_knobs: BTreeMap::new(),
                boost_id,
                freq_sources,
            });
        }

        let mut knobs = Vec::new();
        let mut co_addrs = BTreeMap::new();
        let mut pm_knobs = BTreeMap::new();
        let mut closed_families: Vec<&'static str> = Vec::new();

        let mut budget = ReadyBudget::default();
        match probe_co(&mut *backend, &mut budget, family, &cores, verified) {
            Ok(entries) => {
                let mut labels = Vec::with_capacity(entries.len());
                for (n, addr) in entries {
                    let kid = parse_knob_id(&format!("cpu.co.core{n}"));
                    let label = cores::co_label(n, addr);
                    labels.push(label.clone());
                    knobs.push(co_spec(kid.clone(), label));
                    co_addrs.insert(kid, addr);
                }
                eprintln!("ryzen-zen45: CO mapping: {}", labels.join(", "));
            }
            Err(reason) => closed_families.push(reason),
        }

        if !verified.boost_down {
            closed_families.push("boost (unverified)");
        } else if matches!(
            wait_until_ready(&mut *backend, &mut budget, read_boost),
            Ok(_) | Err(HwError::NotReady(_))
        ) {
            knobs.push(boost_spec(!verified.boost_up));
        } else {
            closed_families.push("boost (unreadable or out of range)");
        }

        let pm_start = if verified.power_limits || verified.temp_limit {
            validated_pm_snapshot(&mut *backend, &mut budget, family, verified)
        } else {
            PmStart::Closed
        };

        // What a start read says whether a knob can be offered; without a
        // read the daemon's own reads decide.
        let offered = |def: &PmKnobDef| match &pm_start {
            PmStart::Read(pm, layout) => def
                .kind
                .read(layout, &pm.bytes)
                .ok()
                .and_then(|raw| floor_pm_limit(raw).ok())
                .is_some_and(|val| (def.hw_min..=def.hw_max).contains(&val)),
            PmStart::Unfilled => true,
            PmStart::Closed => false,
        };

        if !verified.power_limits {
            closed_families.push("power_limits (unverified)");
        } else if matches!(pm_start, PmStart::Closed) {
            closed_families.push("power_limits (PM version unverified or unreadable)");
        } else {
            let mut exposed_any = false;
            for def in PM_KNOB_DEFS
                .iter()
                .filter(|d| d.kind != PmKnobKind::TempLimit)
            {
                if offered(def) {
                    knobs.push(pm_spec(def));
                    pm_knobs.insert(parse_knob_id(def.id), def);
                    exposed_any = true;
                }
            }
            if !exposed_any {
                closed_families.push("power_limits (unreadable or out of range)");
            }
        }

        if !verified.temp_limit {
            closed_families.push("temp_limit (unverified)");
        } else if matches!(pm_start, PmStart::Closed) {
            closed_families.push("temp_limit (PM version unverified or unreadable)");
        } else {
            let def = PM_KNOB_DEFS
                .iter()
                .find(|d| d.kind == PmKnobKind::TempLimit)
                .expect("temp limit def");
            if offered(def) {
                knobs.push(pm_spec(def));
                pm_knobs.insert(parse_knob_id(def.id), def);
            } else {
                closed_families.push("temp_limit (unreadable or out of range)");
            }
        }

        if !closed_families.is_empty() {
            eprintln!(
                "ryzen-zen45: unexposed knob families: {}",
                closed_families.join(", ")
            );
        }

        Some(RyzenModule {
            backend,
            family,
            hardware_id,
            driver_ok: true,
            knobs,
            co_addrs,
            pm_knobs,
            boost_id,
            freq_sources,
        })
    }

    fn spec(&self, id: &KnobId) -> Option<&KnobSpec> {
        self.knobs.iter().find(|k| &k.id == id)
    }
}

impl HwModule for RyzenModule {
    fn name(&self) -> &str {
        "ryzen-zen45"
    }

    fn hardware_id(&self) -> String {
        self.hardware_id.clone()
    }

    fn writable(&self) -> bool {
        !self.knobs.is_empty()
    }

    fn knobs(&self) -> Vec<KnobSpec> {
        self.knobs.clone()
    }

    fn read_knob(&mut self, id: &KnobId) -> Result<i32, HwError> {
        if !self.writable() || self.spec(id).is_none() {
            return Err(HwError::UnknownKnob(id.clone()));
        }
        if let Some(&addr) = self.co_addrs.get(id) {
            return read_co(&mut *self.backend, addr);
        }
        if id == &self.boost_id {
            return read_boost(&mut *self.backend);
        }
        if let Some(def) = self.pm_knobs.get(id) {
            return read_pm_for_kind(&mut *self.backend, self.family, def.kind);
        }
        Err(HwError::UnknownKnob(id.clone()))
    }

    fn write_knob(&mut self, id: &KnobId, value: i32) -> Result<(), HwError> {
        if !self.writable() {
            return Err(HwError::NotWritable);
        }
        let spec = self
            .spec(id)
            .ok_or_else(|| HwError::UnknownKnob(id.clone()))?;
        if value < spec.hw_min || value > spec.hw_max {
            return Err(HwError::Device(format!(
                "value {value} outside hardware range {}..={} for {id}",
                spec.hw_min, spec.hw_max
            )));
        }

        if let Some(&addr) = self.co_addrs.get(id) {
            let arg = smu::co_write_arg(addr, value);
            smu::send(
                &mut *self.backend,
                Mailbox::Rsmu,
                table::CO_WRITE,
                [arg, 0, 0, 0, 0, 0],
            )
            .map_err(map_access_error)?;
            self.backend.pause(smu::SMU_SETTLE);
            return Ok(());
        }

        if id == &self.boost_id {
            let arg = u32::try_from(value)
                .map_err(|_| HwError::Device(format!("negative boost limit {value}")))?;
            smu::send(
                &mut *self.backend,
                Mailbox::Rsmu,
                table::BOOST_WRITE,
                [arg, 0, 0, 0, 0, 0],
            )
            .map_err(map_access_error)?;
            self.backend.pause(smu::SMU_SETTLE);
            return Ok(());
        }

        if let Some(&def) = self.pm_knobs.get(id) {
            let arg = if def.milli_scaled {
                smu::milli(value).map_err(map_access_error)?
            } else {
                u32::try_from(value)
                    .map_err(|_| HwError::Device(format!("negative PM knob value {value}")))?
            };
            smu::send(
                &mut *self.backend,
                Mailbox::Rsmu,
                def.write_cmd,
                [arg, 0, 0, 0, 0, 0],
            )
            .map_err(map_access_error)?;

            let mut last_error = HwError::Device(format!("no PM readback for {id}"));
            for _ in 0..PM_POLL_ATTEMPTS {
                self.backend.pause(PM_POLL_PAUSE);
                last_error = match read_raw_pm_for_kind(&mut *self.backend, self.family, def.kind) {
                    Ok(current) if (f64::from(current) - f64::from(value)).abs() <= PM_ROUNDING => {
                        return Ok(());
                    }
                    Ok(current) => match floor_pm_limit(current) {
                        Ok(read) if read != value => {
                            HwError::ReadbackMismatch { wrote: value, read }
                        }
                        Ok(_) => HwError::Device(format!(
                            "fractional readback does not confirm {id} = {value}"
                        )),
                        Err(error) => error,
                    },
                    Err(error) => error,
                };
            }
            return Err(last_error);
        }

        Err(HwError::UnknownKnob(id.clone()))
    }

    fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
        let mut samples = Vec::new();

        if let Ok(temp_c) = self.backend.tctl_c()
            && temp_c.is_finite()
        {
            samples.push(Sample {
                metric: parse_metric_id("cpu.temp_c"),
                value: temp_c,
            });
        }

        if self.driver_ok
            && let Ok(pm) = self.backend.pm_table()
            && let Some(layout) = PmLayout::for_version(self.family, pm.version)
            && let Ok(ppt_w) = layout.ppt_value(&pm.bytes)
        {
            let ppt_w = f64::from(ppt_w);
            if ppt_w.is_finite() {
                samples.push(Sample {
                    metric: parse_metric_id("cpu.package_w"),
                    value: ppt_w,
                });
            }
        }

        for (metric, cpu) in &self.freq_sources {
            if let Ok(mhz) = self.backend.core_freq_mhz(*cpu)
                && mhz.is_finite()
            {
                samples.push(Sample {
                    metric: metric.clone(),
                    value: mhz,
                });
            }
        }

        if samples.is_empty() {
            return Err(HwError::Device("no readable telemetry".into()));
        }
        Ok(samples)
    }

    fn thermal_limits(&self) -> Vec<ThermalLimit> {
        vec![ThermalLimit {
            metric: parse_metric_id("cpu.temp_c"),
            max_c: THERMAL_LIMIT_C,
        }]
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Duration;

    use aituner_hw_api::{HwError, HwModule};
    use aituner_schema::{Direction, KnobId, KnobSpec, MetricId, ThermalLimit, Unit};

    use super::*;
    use crate::access::{AccessError, CpuIdentity, Mailbox, PmTable};
    use crate::cores::CoreInfo;
    use crate::fake::{FakeSmu, SmuCall};
    use crate::smu::SMU_SETTLE;
    use crate::table::{
        CODENAME_RAPHAEL, Family, NEVER_SENT, PmLayout, UnverifiedFamily, Verified,
    };

    fn cores8() -> Vec<CoreInfo> {
        (0..8u32)
            .map(|i| CoreInfo {
                index: i,
                logical_cpus: vec![i * 2, i * 2 + 1],
                core_id: i,
                l3_id: Some(0),
            })
            .collect()
    }

    #[test]
    fn every_milli_limit_is_confirmed_despite_the_float_rounding_of_the_smu() {
        let (fake, handle) = FakeSmu::new();
        let layout = PmLayout::for_version(Family::GraniteRidge, 0x00620105).unwrap();
        // As measured: the BIOS limit of 1000 is not a whole number either.
        handle.set_pm_limit(layout.ppt_limit, 1_000.000_06);
        let mut module =
            RyzenModule::new(Box::new(fake), Ok(cores8()), Some(Verified::all())).unwrap();
        let ppt: KnobId = "cpu.ppt_w".parse().unwrap();
        assert_eq!(module.read_knob(&ppt), Ok(1000));
        for watts in (10..=1000).rev() {
            assert_eq!(module.write_knob(&ppt, watts), Ok(()), "{watts}");
            assert_eq!(module.read_knob(&ppt), Ok(watts));
        }
    }

    #[test]
    fn a_limit_a_rounding_error_below_a_whole_number_reads_as_that_number() {
        for (raw, read) in [
            (119.999_99, 120),
            (120.000_01, 120),
            (88.999, 88),
            (119.99, 119),
            (120.6, 120),
        ] {
            assert_eq!(floor_pm_limit(raw), Ok(read), "{raw}");
        }
    }

    #[test]
    fn a_limit_further_off_than_rounding_does_not_confirm_a_write() {
        for raw in [119.99, 119.999, 120.001, 120.01] {
            let (fake, handle) = FakeSmu::new();
            let layout = PmLayout::for_version(Family::GraniteRidge, 0x00620105).unwrap();
            handle.set_pm_limit(layout.ppt_limit, raw);
            let mut module =
                RyzenModule::new(Box::new(fake), Ok(cores8()), Some(Verified::all())).unwrap();
            handle.ignore_writes(true);
            let ppt: KnobId = "cpu.ppt_w".parse().unwrap();
            assert!(module.write_knob(&ppt, 120).is_err(), "{raw}");
        }
    }

    #[test]
    fn fractional_readback_does_not_hide_ignored_write() {
        let (fake, handle) = FakeSmu::new();
        let layout = PmLayout::for_version(Family::GraniteRidge, 0x00620105).unwrap();
        handle.set_pm_limit(layout.ppt_limit, 120.6);
        let mut module =
            RyzenModule::new(Box::new(fake), Ok(cores8()), Some(Verified::all())).unwrap();
        let ppt: KnobId = "cpu.ppt_w".parse().unwrap();
        assert_eq!(module.read_knob(&ppt), Ok(120));
        handle.ignore_writes(true);
        assert!(module.write_knob(&ppt, 120).is_err());
    }

    #[test]
    fn stale_distinct_polls_cannot_confirm_later_fractional_read() {
        let (fake, handle) = FakeSmu::new();
        let layout = PmLayout::for_version(Family::GraniteRidge, 0x00620105).unwrap();
        handle.set_pm_limit(layout.ppt_limit, 130.0);
        let mut module =
            RyzenModule::new(Box::new(fake), Ok(cores8()), Some(Verified::all())).unwrap();
        let ppt: KnobId = "cpu.ppt_w".parse().unwrap();
        handle.freeze_pm_reads(10);
        handle.set_pm_limit(layout.ppt_limit, 120.6);
        handle.ignore_writes(true);
        assert!(module.write_knob(&ppt, 120).is_err());
        assert_eq!(module.read_knob(&ppt), Ok(120));
    }

    struct FailingPmReads {
        inner: FakeSmu,
        remaining: Arc<AtomicUsize>,
        busy: bool,
    }

    impl Backend for FailingPmReads {
        fn identity(&self) -> Result<CpuIdentity, AccessError> {
            self.inner.identity()
        }
        fn codename(&self) -> Result<u32, AccessError> {
            self.inner.codename()
        }
        fn command(
            &mut self,
            mailbox: Mailbox,
            cmd: u32,
            args: [u32; 6],
        ) -> Result<[u32; 6], AccessError> {
            self.inner.command(mailbox, cmd, args)
        }
        fn pm_table(&mut self) -> Result<PmTable, AccessError> {
            if self.remaining.load(Ordering::SeqCst) > 0 {
                self.remaining.fetch_sub(1, Ordering::SeqCst);
                return Err(if self.busy {
                    AccessError::Status {
                        mailbox: Mailbox::Rsmu,
                        cmd: 0,
                        status: SmuStatus::RejectedBusy,
                    }
                } else {
                    AccessError::Io("PM read failed".into())
                });
            }
            self.inner.pm_table()
        }
        fn smn_read(&mut self, addr: u32) -> Result<u32, AccessError> {
            self.inner.smn_read(addr)
        }
        fn tctl_c(&mut self) -> Result<f64, AccessError> {
            self.inner.tctl_c()
        }
        fn core_freq_mhz(&mut self, cpu: u32) -> Result<f64, AccessError> {
            self.inner.core_freq_mhz(cpu)
        }
        fn pause(&mut self, d: Duration) {
            self.inner.pause(d);
        }
    }

    #[test]
    fn failed_pm_polls_cannot_confirm_fractional_ignored_write() {
        let (fake, handle) = FakeSmu::new();
        let layout = PmLayout::for_version(Family::GraniteRidge, 0x00620105).unwrap();
        handle.set_pm_limit(layout.ppt_limit, 120.6);
        let remaining = Arc::new(AtomicUsize::new(0));
        let backend = FailingPmReads {
            inner: fake,
            remaining: remaining.clone(),
            busy: false,
        };
        let mut module =
            RyzenModule::new(Box::new(backend), Ok(cores8()), Some(Verified::all())).unwrap();
        let ppt: KnobId = "cpu.ppt_w".parse().unwrap();
        handle.ignore_writes(true);
        remaining.store(10, Ordering::SeqCst);
        assert!(module.write_knob(&ppt, 120).is_err());
        assert_eq!(module.read_knob(&ppt), Ok(120));
    }

    #[test]
    fn busy_pm_polls_propagate_not_ready_and_transient_failure_recovers() {
        let (fake, _) = FakeSmu::new();
        let remaining = Arc::new(AtomicUsize::new(0));
        let backend = FailingPmReads {
            inner: fake,
            remaining: remaining.clone(),
            busy: true,
        };
        let mut module =
            RyzenModule::new(Box::new(backend), Ok(cores8()), Some(Verified::all())).unwrap();
        let ppt: KnobId = "cpu.ppt_w".parse().unwrap();
        remaining.store(10, Ordering::SeqCst);
        assert!(matches!(
            module.write_knob(&ppt, 120),
            Err(HwError::NotReady(_))
        ));
        remaining.store(1, Ordering::SeqCst);
        assert_eq!(module.write_knob(&ppt, 120), Ok(()));
    }

    #[test]
    fn busy_then_stale_distinct_polls_still_report_mismatch() {
        let (fake, handle) = FakeSmu::new();
        let remaining = Arc::new(AtomicUsize::new(0));
        let backend = FailingPmReads {
            inner: fake,
            remaining: remaining.clone(),
            busy: true,
        };
        let mut module =
            RyzenModule::new(Box::new(backend), Ok(cores8()), Some(Verified::all())).unwrap();
        let ppt: KnobId = "cpu.ppt_w".parse().unwrap();
        handle.freeze_pm_reads(9);
        remaining.store(1, Ordering::SeqCst);
        assert_eq!(
            module.write_knob(&ppt, 120),
            Err(HwError::ReadbackMismatch {
                wrote: 120,
                read: 1000,
            })
        );
    }

    struct MissingDriverBackend {
        inner: FakeSmu,
    }

    impl Backend for MissingDriverBackend {
        fn identity(&self) -> Result<CpuIdentity, AccessError> {
            self.inner.identity()
        }

        fn codename(&self) -> Result<u32, AccessError> {
            Err(AccessError::NotPresent("ryzen_smu_drv missing".into()))
        }

        fn command(
            &mut self,
            _mailbox: Mailbox,
            _cmd: u32,
            _args: [u32; 6],
        ) -> Result<[u32; 6], AccessError> {
            Err(AccessError::NotPresent("ryzen_smu_drv missing".into()))
        }

        fn pm_table(&mut self) -> Result<PmTable, AccessError> {
            Err(AccessError::NotPresent("ryzen_smu_drv missing".into()))
        }

        fn smn_read(&mut self, _addr: u32) -> Result<u32, AccessError> {
            Err(AccessError::NotPresent("ryzen_smu_drv missing".into()))
        }

        fn tctl_c(&mut self) -> Result<f64, AccessError> {
            self.inner.tctl_c()
        }

        fn core_freq_mhz(&mut self, cpu: u32) -> Result<f64, AccessError> {
            self.inner.core_freq_mhz(cpu)
        }

        fn pause(&mut self, d: Duration) {
            self.inner.pause(d);
        }
    }

    #[test]
    fn unsupported_cpu_has_no_module() {
        let (fake, handle) = FakeSmu::new();
        handle.set_identity(CpuIdentity {
            family: 0x19,
            model: 0x21,
            stepping: 0,
            model_name: "Unsupported Test CPU".into(),
            cores: 8,
        });
        assert!(RyzenModule::new(Box::new(fake), Ok(cores8()), None).is_none());

        let (fake2, handle2) = FakeSmu::new();
        handle2.not_present(true);
        assert!(RyzenModule::new(Box::new(fake2), Ok(cores8()), None).is_none());
    }

    #[test]
    fn missing_driver_is_read_only_with_telemetry() {
        let (fake, _handle) = FakeSmu::new();
        let mut module = RyzenModule::new(
            Box::new(MissingDriverBackend { inner: fake }),
            Ok(cores8()),
            Some(Verified::all()),
        )
        .expect("module should exist in read-only mode");

        assert!(!module.writable());
        assert!(module.knobs().is_empty());
        let ppt = KnobId::try_from("cpu.ppt_w").unwrap();
        assert!(matches!(
            module.write_knob(&ppt, 100),
            Err(HwError::NotWritable)
        ));
        assert!(matches!(
            module.read_knob(&ppt),
            Err(HwError::UnknownKnob(_))
        ));

        let samples = module.telemetry().expect("telemetry works without driver");
        assert!(samples.iter().any(|s| s.metric.as_str() == "cpu.temp_c"));
        assert!(!samples.iter().any(|s| s.metric.as_str() == "cpu.package_w"));
        for i in 0..8 {
            let name = format!("cpu.core{i}.freq_mhz");
            assert!(
                samples.iter().any(|s| s.metric.as_str() == name),
                "missing {name}"
            );
        }

        // Codename mismatch also degrades to read-only with telemetry.
        let (fake2, handle2) = FakeSmu::new();
        handle2.set_codename(CODENAME_RAPHAEL);
        let mut module2 = RyzenModule::new(Box::new(fake2), Ok(cores8()), Some(Verified::all()))
            .expect("module should exist when codename mismatches");
        assert!(!module2.writable());
        assert!(module2.knobs().is_empty());
        assert!(module2.telemetry().is_ok());
    }

    #[test]
    fn default_table_exposes_every_measured_family() {
        let (fake, _handle) = FakeSmu::new();
        let module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        assert!(module.writable());

        let knobs = module.knobs();
        let ids: Vec<&str> = knobs.iter().map(|k| k.id.as_str()).collect();
        for i in 0..8 {
            assert!(ids.contains(&format!("cpu.co.core{i}").as_str()));
        }
        assert!(ids.contains(&"cpu.boost_limit_mhz"));
        for limit in ["cpu.ppt_w", "cpu.tdc_a", "cpu.edc_a", "cpu.temp_limit_c"] {
            assert!(ids.contains(&limit), "missing {limit}");
            let spec = knobs.iter().find(|k| k.id.as_str() == limit).unwrap();
            assert!(spec.never_above_factory, "{limit}");
        }
        assert_eq!(knobs.len(), 13);

        let boost = knobs
            .iter()
            .find(|k| k.id.as_str() == "cpu.boost_limit_mhz")
            .unwrap();
        assert!(!boost.never_above_factory);
        assert!(boost.above_factory_requires_highest_performance);
    }

    #[test]
    fn default_table_keeps_power_and_temperature_closed_on_another_pm_version() {
        // Known layouts that were not measured, and an unknown version.
        for version in [
            0x00621101,
            0x00621102,
            0x00620205,
            0x00621201,
            0x00621202,
            0x1234_5678,
        ] {
            let (fake, handle) = FakeSmu::new();
            handle.set_pm_version(version);
            let module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
            let mut expected: Vec<String> = (0..8).map(|i| format!("cpu.co.core{i}")).collect();
            expected.push("cpu.boost_limit_mhz".to_owned());
            assert_eq!(knob_ids(&module), expected, "{version:#010x}");
        }
    }

    #[test]
    fn construction_waits_for_a_pm_table_that_comes_back_empty() {
        let (fake, handle) = FakeSmu::new();
        handle.empty_pm_reads(3);
        let module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        assert_eq!(ready_waits(&handle), 3);
        assert_eq!(knob_ids(&module).len(), 13, "{:?}", knob_ids(&module));
    }

    #[test]
    fn a_pm_table_that_stays_empty_is_waited_for_in_bounded_time_and_is_not_ready() {
        let (fake, handle) = FakeSmu::new();
        handle.empty_pm_reads(usize::MAX);
        let mut module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        assert_eq!(ready_waits(&handle), smu::READY_WAIT_ATTEMPTS);
        assert_eq!(knob_ids(&module).len(), 13, "{:?}", knob_ids(&module));
        for limit in ["cpu.ppt_w", "cpu.tdc_a", "cpu.edc_a", "cpu.temp_limit_c"] {
            let id = KnobId::try_from(limit).unwrap();
            let read = module.read_knob(&id);
            assert!(matches!(read, Err(HwError::NotReady(_))), "{read:?}");
            let write = module.write_knob(&id, 90);
            assert!(matches!(write, Err(HwError::NotReady(_))), "{write:?}");
        }
    }

    #[test]
    fn an_empty_pm_table_of_an_unmeasured_version_is_not_waited_for() {
        let (fake, handle) = FakeSmu::new();
        handle.set_pm_version(0x00621101);
        handle.empty_pm_reads(usize::MAX);
        let module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        assert_eq!(ready_waits(&handle), 0);
        assert_eq!(knob_ids(&module).len(), 9);
    }

    #[test]
    fn a_short_pm_table_is_an_error() {
        let (fake, handle) = FakeSmu::new();
        let mut module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        handle.set_pm_len(16);
        let id = KnobId::try_from("cpu.temp_limit_c").unwrap();
        let read = module.read_knob(&id);
        assert!(matches!(read, Err(HwError::Device(_))), "{read:?}");

        let (fake, handle) = FakeSmu::new();
        handle.set_pm_len(16);
        let module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        assert_eq!(ready_waits(&handle), 0);
        assert_eq!(knob_ids(&module).len(), 9);
    }

    #[test]
    fn default_table_keeps_x3d_and_non_ryzen_models_monitor_only() {
        for name in [
            "AMD Ryzen Test 8-Core X3D Processor",
            "AMD EPYC Test 8-Core Processor",
        ] {
            let (fake, handle) = FakeSmu::new();
            handle.set_identity(CpuIdentity {
                family: 0x1A,
                model: 0x44,
                stepping: 0,
                model_name: name.into(),
                cores: 8,
            });
            let module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
            assert!(!module.writable(), "{name}");
            assert!(module.knobs().is_empty(), "{name}");
        }
    }

    #[test]
    fn all_verified_exposes_every_family() {
        let (fake, _handle) = FakeSmu::new();
        let module =
            RyzenModule::new(Box::new(fake), Ok(cores8()), Some(Verified::all())).expect("module");
        assert!(module.writable());

        let knobs = module.knobs();
        let ids: Vec<&str> = knobs.iter().map(|k| k.id.as_str()).collect();
        assert_eq!(knobs.len(), 13);
        for i in 0..8 {
            assert!(ids.contains(&format!("cpu.co.core{i}").as_str()));
        }
        for expected in [
            "cpu.boost_limit_mhz",
            "cpu.ppt_w",
            "cpu.tdc_a",
            "cpu.edc_a",
            "cpu.temp_limit_c",
        ] {
            assert!(ids.contains(&expected), "missing {expected}");
        }

        let boost = knobs
            .iter()
            .find(|k| k.id.as_str() == "cpu.boost_limit_mhz")
            .unwrap();
        assert!(!boost.never_above_factory);
    }

    #[test]
    fn knob_specs_match_table() {
        let (fake, _handle) = FakeSmu::new();
        let module =
            RyzenModule::new(Box::new(fake), Ok(cores8()), Some(Verified::all())).expect("module");
        let knobs = module.knobs();
        let find = |id: &str| -> &KnobSpec { knobs.iter().find(|k| k.id.as_str() == id).unwrap() };

        let co0 = find("cpu.co.core0");
        assert_eq!(co0.unit, Unit::Step);
        assert_eq!(co0.step, 1);
        assert_eq!((co0.hw_min, co0.hw_max), (-50, 50));
        assert_eq!((co0.safe_min, co0.safe_max), (-40, 10));
        assert_eq!(co0.max_delta_per_change, 5);
        assert_eq!(co0.stable_direction, Direction::Increase);
        assert_eq!(co0.min_margin_steps, 3);
        assert!(!co0.above_factory_requires_highest_performance);
        assert!(!co0.never_above_factory);
        assert!(!co0.factory_on_overheat);
        assert!(co0.readback);
        assert_eq!(co0.label.as_deref(), Some("core 0 (CCD 0, slot 0)"));

        let boost = find("cpu.boost_limit_mhz");
        assert_eq!(boost.unit, Unit::Mhz);
        assert_eq!(boost.step, 25);
        assert_eq!((boost.hw_min, boost.hw_max), (2000, 6500));
        assert_eq!((boost.safe_min, boost.safe_max), (3000, 6500));
        assert_eq!(boost.max_delta_per_change, 25);
        assert_eq!(boost.stable_direction, Direction::Decrease);
        assert_eq!(boost.min_margin_steps, 2);
        assert!(boost.above_factory_requires_highest_performance);
        assert!(!boost.never_above_factory);
        assert!(!boost.factory_on_overheat);
        assert!(boost.readback);
        assert_eq!(boost.label, None);

        let ppt = find("cpu.ppt_w");
        assert_eq!(ppt.unit, Unit::Watt);
        assert_eq!(ppt.step, 1);
        assert_eq!((ppt.hw_min, ppt.hw_max), (10, 1000));
        assert_eq!((ppt.safe_min, ppt.safe_max), (45, 1000));
        assert_eq!(ppt.max_delta_per_change, 25);
        assert_eq!(ppt.stable_direction, Direction::Decrease);
        assert_eq!(ppt.min_margin_steps, 5);
        assert!(!ppt.above_factory_requires_highest_performance);
        assert!(ppt.never_above_factory);
        assert!(!ppt.factory_on_overheat);
        assert!(ppt.readback);
        assert_eq!(ppt.label, None);

        let tdc = find("cpu.tdc_a");
        assert_eq!(tdc.unit, Unit::Ampere);
        assert_eq!(tdc.step, 1);
        assert_eq!((tdc.hw_min, tdc.hw_max), (10, 1000));
        assert_eq!((tdc.safe_min, tdc.safe_max), (30, 1000));
        assert_eq!(tdc.max_delta_per_change, 15);
        assert_eq!(tdc.stable_direction, Direction::Decrease);
        assert_eq!(tdc.min_margin_steps, 5);
        assert!(!tdc.above_factory_requires_highest_performance);
        assert!(tdc.never_above_factory);
        assert!(!tdc.factory_on_overheat);
        assert!(tdc.readback);
        assert_eq!(tdc.label, None);

        let edc = find("cpu.edc_a");
        assert_eq!(edc.unit, Unit::Ampere);
        assert_eq!(edc.step, 1);
        assert_eq!((edc.hw_min, edc.hw_max), (10, 1000));
        assert_eq!((edc.safe_min, edc.safe_max), (45, 1000));
        assert_eq!(edc.max_delta_per_change, 20);
        assert_eq!(edc.stable_direction, Direction::Decrease);
        assert_eq!(edc.min_margin_steps, 5);
        assert!(!edc.above_factory_requires_highest_performance);
        assert!(edc.never_above_factory);
        assert!(!edc.factory_on_overheat);
        assert!(edc.readback);
        assert_eq!(edc.label, None);

        let temp = find("cpu.temp_limit_c");
        assert_eq!(temp.unit, Unit::Celsius);
        assert_eq!(temp.step, 1);
        assert_eq!((temp.hw_min, temp.hw_max), (40, 95));
        assert_eq!((temp.safe_min, temp.safe_max), (60, 95));
        assert_eq!(temp.max_delta_per_change, 5);
        assert_eq!(temp.stable_direction, Direction::Decrease);
        assert_eq!(temp.min_margin_steps, 2);
        assert!(!temp.above_factory_requires_highest_performance);
        assert!(temp.never_above_factory);
        assert!(!temp.factory_on_overheat);
        assert!(temp.readback);
        assert_eq!(temp.label, None);
    }

    #[test]
    fn no_pbo_scalar_knob_and_no_scalar_command() {
        let (fake, handle) = FakeSmu::new();
        let mut module =
            RyzenModule::new(Box::new(fake), Ok(cores8()), Some(Verified::all())).expect("module");

        for k in module.knobs() {
            assert!(!k.id.as_str().contains("scalar"), "unexpected {}", k.id);
            module.read_knob(&k.id).expect("readable knob");
        }

        for call in handle.log() {
            if let SmuCall::Command { mailbox, cmd, .. } = call {
                assert!(
                    !NEVER_SENT.contains(&(mailbox, cmd)),
                    "forbidden command ({mailbox:?}, {cmd:#x}) sent"
                );
            }
        }
    }

    #[test]
    fn power_knobs_need_verified_pm_version() {
        let (fake, handle) = FakeSmu::new();
        handle.set_pm_version(0x1234_5678);
        let module =
            RyzenModule::new(Box::new(fake), Ok(cores8()), Some(Verified::all())).expect("module");
        let ids: Vec<String> = module
            .knobs()
            .into_iter()
            .map(|k| k.id.as_str().to_owned())
            .collect();
        assert!(ids.iter().any(|s| s == "cpu.co.core0"));
        assert!(ids.iter().any(|s| s == "cpu.boost_limit_mhz"));
        assert!(!ids.iter().any(|s| s == "cpu.ppt_w"));
        assert!(!ids.iter().any(|s| s == "cpu.tdc_a"));
        assert!(!ids.iter().any(|s| s == "cpu.edc_a"));
        assert!(!ids.iter().any(|s| s == "cpu.temp_limit_c"));

        // Known layout version, but not in Verified::pm_versions.
        let (fake2, _handle2) = FakeSmu::new();
        let v = Verified {
            pm_versions: &[0x00621101],
            ..Verified::all()
        };
        let module2 = RyzenModule::new(Box::new(fake2), Ok(cores8()), Some(v)).expect("module");
        let ids2: Vec<String> = module2
            .knobs()
            .into_iter()
            .map(|k| k.id.as_str().to_owned())
            .collect();
        assert!(!ids2.iter().any(|s| s == "cpu.ppt_w"));
        assert!(!ids2.iter().any(|s| s == "cpu.temp_limit_c"));
    }

    #[test]
    fn raphael_has_no_power_knobs() {
        let (fake, handle) = FakeSmu::new();
        handle.set_identity(CpuIdentity {
            family: 0x19,
            model: 0x61,
            stepping: 0,
            model_name: "AMD Ryzen Test 8-Core Processor".into(),
            cores: 8,
        });
        handle.set_codename(CODENAME_RAPHAEL);

        let mut module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        assert!(!module.writable());
        assert!(module.knobs().is_empty());
        let samples = module.telemetry().expect("telemetry");
        assert!(samples.iter().any(|s| s.metric.as_str() == "cpu.temp_c"));

        // Even with PowerLimits / TempLimit verified flags enabled, Raphael lacks PM layout.
        let (fake2, handle2) = FakeSmu::new();
        handle2.set_identity(CpuIdentity {
            family: 0x19,
            model: 0x61,
            stepping: 0,
            model_name: "AMD Ryzen Test 8-Core Processor".into(),
            cores: 8,
        });
        handle2.set_codename(CODENAME_RAPHAEL);
        let module2 = RyzenModule::new(
            Box::new(fake2),
            Ok(cores8()),
            Some(Verified::with_one(
                Family::Raphael,
                UnverifiedFamily::PowerLimits,
            )),
        )
        .expect("module");
        let ids: Vec<String> = module2
            .knobs()
            .into_iter()
            .map(|k| k.id.as_str().to_owned())
            .collect();
        assert!(!ids.iter().any(|s| s == "cpu.ppt_w"));
        assert!(!ids.iter().any(|s| s == "cpu.tdc_a"));
        assert!(!ids.iter().any(|s| s == "cpu.edc_a"));
        assert!(!ids.iter().any(|s| s == "cpu.temp_limit_c"));
    }

    #[test]
    fn co_closed_when_fuses_disagree() {
        let (fake, handle) = FakeSmu::new();
        // Topology says 8 cores, fuses say 6 active slots.
        handle.set_disabled_slots(0, 0b1001_0000);
        let module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        let ids: Vec<String> = module
            .knobs()
            .into_iter()
            .map(|k| k.id.as_str().to_owned())
            .collect();
        assert!(!ids.iter().any(|s| s.starts_with("cpu.co.")));
        assert!(ids.iter().any(|s| s == "cpu.boost_limit_mhz"));

        // Harvested CCD where topology agrees (6 cores) but slot probe disagrees.
        let (fake2, handle2) = FakeSmu::new();
        handle2.set_disabled_slots(0, 0b1001_0000);
        handle2.force_slot_ok(0, 4, true);
        let cores6: Vec<CoreInfo> = [0, 1, 2, 3, 5, 6]
            .into_iter()
            .enumerate()
            .map(|(idx, cid)| CoreInfo {
                index: idx as u32,
                logical_cpus: vec![idx as u32 * 2, idx as u32 * 2 + 1],
                core_id: cid,
                l3_id: Some(0),
            })
            .collect();
        let module2 = RyzenModule::new(Box::new(fake2), Ok(cores6), None).expect("module");
        assert!(
            !module2
                .knobs()
                .iter()
                .any(|k| k.id.as_str().starts_with("cpu.co."))
        );
    }

    #[test]
    fn co_label_names_logical_and_physical() {
        let (fake, _handle) = FakeSmu::new();
        let module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        let knobs = module.knobs();
        let core3 = knobs
            .iter()
            .find(|k| k.id.as_str() == "cpu.co.core3")
            .unwrap();
        assert_eq!(core3.label.as_deref(), Some("core 3 (CCD 0, slot 3)"));

        // Harvested CCD where slot 3 is fused off: logical core 3 maps to slot 4.
        let (fake2, handle2) = FakeSmu::new();
        handle2.set_disabled_slots(0, 0b0000_1000);
        let cores7: Vec<CoreInfo> = [0, 1, 2, 4, 5, 6, 7]
            .into_iter()
            .enumerate()
            .map(|(idx, cid)| CoreInfo {
                index: idx as u32,
                logical_cpus: vec![idx as u32 * 2, idx as u32 * 2 + 1],
                core_id: cid,
                l3_id: Some(0),
            })
            .collect();
        let module2 = RyzenModule::new(Box::new(fake2), Ok(cores7), None).expect("module");
        let knobs2 = module2.knobs();
        let core3_harvested = knobs2
            .iter()
            .find(|k| k.id.as_str() == "cpu.co.core3")
            .unwrap();
        assert_eq!(
            core3_harvested.label.as_deref(),
            Some("core 3 (CCD 0, slot 4)")
        );
    }

    #[test]
    fn co_write_then_read() {
        let (fake, handle) = FakeSmu::new();
        let mut module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        let id = KnobId::try_from("cpu.co.core3").unwrap();

        handle.clear_pauses();
        module.write_knob(&id, -15).expect("write co");
        assert!(handle.pauses().contains(&SMU_SETTLE));
        assert_eq!(module.read_knob(&id).expect("read co"), -15);

        assert!(matches!(
            module.write_knob(&id, -51),
            Err(HwError::Device(_))
        ));
        assert!(matches!(
            module.write_knob(&id, 51),
            Err(HwError::Device(_))
        ));

        // An argument echoed for good is a command the SMU did not process.
        handle.echo_reads(true);
        assert!(matches!(module.read_knob(&id), Err(HwError::NotReady(_))));
    }

    #[test]
    fn boost_write_then_read() {
        let (fake, handle) = FakeSmu::new();
        let mut module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        let id = KnobId::try_from("cpu.boost_limit_mhz").unwrap();

        handle.clear_pauses();
        module.write_knob(&id, 4850).expect("write boost");
        assert!(handle.pauses().contains(&SMU_SETTLE));
        assert_eq!(module.read_knob(&id).expect("read boost"), 4850);

        assert!(matches!(
            module.write_knob(&id, 1975),
            Err(HwError::Device(_))
        ));
        assert!(matches!(
            module.write_knob(&id, 6525),
            Err(HwError::Device(_))
        ));

        // A boost limit of 0 is a command the SMU did not process.
        handle.echo_reads(true);
        assert!(matches!(module.read_knob(&id), Err(HwError::NotReady(_))));
    }

    #[test]
    fn pm_write_waits_for_table() {
        let (fake, handle) = FakeSmu::new();
        let mut module =
            RyzenModule::new(Box::new(fake), Ok(cores8()), Some(Verified::all())).expect("module");
        let ppt = KnobId::try_from("cpu.ppt_w").unwrap();

        handle.clear_pauses();
        handle.freeze_pm_reads(3);
        module.write_knob(&ppt, 120).expect("write ppt");
        assert_eq!(handle.pauses(), vec![Duration::from_millis(100); 4]);
        assert_eq!(module.read_knob(&ppt).expect("read ppt"), 120);

        let tdc = KnobId::try_from("cpu.tdc_a").unwrap();
        module.write_knob(&tdc, 85).expect("write tdc");
        assert_eq!(module.read_knob(&tdc).expect("read tdc"), 85);

        let edc = KnobId::try_from("cpu.edc_a").unwrap();
        module.write_knob(&edc, 150).expect("write edc");
        assert_eq!(module.read_knob(&edc).expect("read edc"), 150);

        let tctl = KnobId::try_from("cpu.temp_limit_c").unwrap();
        module.write_knob(&tctl, 80).expect("write temp limit");
        assert_eq!(module.read_knob(&tctl).expect("read temp limit"), 80);

        let log = handle.log();
        assert!(log.iter().any(|c| matches!(
            c,
            SmuCall::Command { mailbox: Mailbox::Rsmu, cmd: table::PPT_WRITE, args } if args[0] == 120_000
        )));
        assert!(log.iter().any(|c| matches!(
            c,
            SmuCall::Command { mailbox: Mailbox::Rsmu, cmd: table::TDC_WRITE, args } if args[0] == 85_000
        )));
        assert!(log.iter().any(|c| matches!(
            c,
            SmuCall::Command { mailbox: Mailbox::Rsmu, cmd: table::EDC_WRITE, args } if args[0] == 150_000
        )));
        assert!(log.iter().any(|c| matches!(
            c,
            SmuCall::Command { mailbox: Mailbox::Rsmu, cmd: table::TCTL_WRITE, args } if args[0] == 80
        )));
    }

    #[test]
    fn pm_write_reports_mismatch_if_table_stays_frozen() {
        let (fake, handle) = FakeSmu::new();
        let mut module =
            RyzenModule::new(Box::new(fake), Ok(cores8()), Some(Verified::all())).expect("module");
        let ppt = KnobId::try_from("cpu.ppt_w").unwrap();

        handle.clear_pauses();
        handle.freeze_pm_reads(20);
        assert_eq!(
            module.write_knob(&ppt, 120),
            Err(HwError::ReadbackMismatch {
                wrote: 120,
                read: 1000,
            })
        );
        assert_eq!(handle.pauses(), vec![Duration::from_millis(100); 10]);
    }

    #[test]
    fn busy_smu_is_not_ready() {
        let (fake, handle) = FakeSmu::new();
        let mut module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        let id = KnobId::try_from("cpu.co.core0").unwrap();

        handle.busy_for(4);
        assert!(matches!(module.read_knob(&id), Err(HwError::NotReady(_))));

        handle.busy_for(4);
        assert!(matches!(
            module.write_knob(&id, -10),
            Err(HwError::NotReady(_))
        ));

        handle.timeout_for(4);
        assert!(matches!(module.read_knob(&id), Err(HwError::NotReady(_))));
    }

    #[test]
    fn hardware_id_is_stable_and_sanitized() {
        let (fake, _handle) = FakeSmu::new();
        let module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        assert_eq!(module.name(), "ryzen-zen45");
        assert!(module.real_hardware());
        assert_eq!(
            module.hardware_id(),
            "ryzen:1a-44-0:amd_ryzen_test_8_core_processor:8c"
        );
    }

    #[test]
    fn telemetry_drops_non_finite() {
        let (fake, handle) = FakeSmu::new();
        let mut module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        let layout = PmLayout::for_version(Family::GraniteRidge, 0x00620105).unwrap();

        handle.set_tctl(f64::NAN);
        handle.set_freq(0, f64::INFINITY);
        handle.set_pm_limit(layout.ppt_value, f32::NAN);

        let samples = module.telemetry().expect("remaining samples valid");
        assert!(!samples.iter().any(|s| s.metric.as_str() == "cpu.temp_c"));
        assert!(!samples.iter().any(|s| s.metric.as_str() == "cpu.package_w"));
        assert!(
            !samples
                .iter()
                .any(|s| s.metric.as_str() == "cpu.core0.freq_mhz")
        );
        assert!(
            samples
                .iter()
                .any(|s| s.metric.as_str() == "cpu.core1.freq_mhz")
        );

        for cpu in 0..16u32 {
            handle.set_freq(cpu, f64::NEG_INFINITY);
        }
        assert!(matches!(module.telemetry(), Err(HwError::Device(_))));
    }

    #[test]
    fn thermal_limit_is_97() {
        let (fake, _handle) = FakeSmu::new();
        let module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        assert_eq!(
            module.thermal_limits(),
            vec![ThermalLimit {
                metric: MetricId::try_from("cpu.temp_c").unwrap(),
                max_c: 97.0,
            }]
        );
    }

    #[test]
    fn unsorted_cores_map_to_matching_physical_slots() {
        use crate::cores::CoreAddr;
        use crate::smu;
        use crate::table::CO_WRITE;

        let (fake, handle) = FakeSmu::new();
        let mut unsorted = cores8();
        unsorted.reverse();

        let mut module = RyzenModule::new(Box::new(fake), Ok(unsorted), None).expect("module");
        let knobs = module.knobs();
        for i in 0..8u32 {
            let name = format!("cpu.co.core{i}");
            let spec = knobs.iter().find(|k| k.id.as_str() == name).unwrap();
            assert_eq!(
                spec.label.as_deref(),
                Some(format!("core {i} (CCD 0, slot {i})").as_str())
            );
        }

        let core2 = KnobId::try_from("cpu.co.core2").unwrap();
        let core5 = KnobId::try_from("cpu.co.core5").unwrap();
        handle.clear_log();
        module.write_knob(&core2, -12).expect("write core2");
        module.write_knob(&core5, -20).expect("write core5");
        assert_eq!(module.read_knob(&core2).expect("read core2"), -12);
        assert_eq!(module.read_knob(&core5).expect("read core5"), -20);

        let log = handle.log();
        let expected_arg2 = smu::co_write_arg(CoreAddr { ccd: 0, slot: 2 }, -12);
        let expected_arg5 = smu::co_write_arg(CoreAddr { ccd: 0, slot: 5 }, -20);
        assert!(log.iter().any(|c| matches!(
            c,
            SmuCall::Command { mailbox: Mailbox::Rsmu, cmd: CO_WRITE, args } if args[0] == expected_arg2
        )));
        assert!(log.iter().any(|c| matches!(
            c,
            SmuCall::Command { mailbox: Mailbox::Rsmu, cmd: CO_WRITE, args } if args[0] == expected_arg5
        )));
    }

    fn knob_ids(module: &RyzenModule) -> Vec<String> {
        module
            .knobs()
            .into_iter()
            .map(|k| k.id.as_str().to_owned())
            .collect()
    }

    #[test]
    fn unprocessed_co_read_is_retried_then_not_ready() {
        let (fake, handle) = FakeSmu::new();
        let mut module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        let id = KnobId::try_from("cpu.co.core3").unwrap();
        handle.driver_style(true);

        // Three unprocessed answers are retried like a busy reject.
        handle.busy_for(3);
        assert_eq!(module.read_knob(&id), Ok(0));

        // Four in a row exhaust the tries and the knob reports not ready.
        handle.busy_for(4);
        assert!(matches!(module.read_knob(&id), Err(HwError::NotReady(_))));

        // An answer that echoes the argument for good is not ready either.
        handle.echo_reads(true);
        assert!(matches!(module.read_knob(&id), Err(HwError::NotReady(_))));
    }

    #[test]
    fn unprocessed_boost_read_is_retried_then_not_ready() {
        let (fake, handle) = FakeSmu::new();
        let mut module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        let id = KnobId::try_from("cpu.boost_limit_mhz").unwrap();
        handle.driver_style(true);

        handle.busy_for(3);
        assert_eq!(module.read_knob(&id), Ok(5000));

        handle.busy_for(4);
        assert!(matches!(module.read_knob(&id), Err(HwError::NotReady(_))));
    }

    #[test]
    fn read_back_after_write_that_was_not_processed_is_not_ready() {
        let (fake, handle) = FakeSmu::new();
        let mut module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        let id = KnobId::try_from("cpu.co.core3").unwrap();
        handle.driver_style(true);
        module.write_knob(&id, -7).expect("write is accepted");
        handle.busy_for(4);
        assert!(matches!(module.read_knob(&id), Err(HwError::NotReady(_))));
        assert_eq!(module.read_knob(&id), Ok(-7));
    }

    #[test]
    fn negative_co_values_survive_the_drivers_sign_extension() {
        let (fake, _handle) = FakeSmu::new();
        let mut module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        let id = KnobId::try_from("cpu.co.core5").unwrap();
        module.write_knob(&id, -12).unwrap();
        assert_eq!(module.read_knob(&id), Ok(-12));
    }

    /// Lets the first `healthy` boost reads through, then echoes the argument.
    struct BoostDiesAfter {
        inner: FakeSmu,
        healthy: usize,
    }

    impl Backend for BoostDiesAfter {
        fn identity(&self) -> Result<CpuIdentity, AccessError> {
            self.inner.identity()
        }
        fn codename(&self) -> Result<u32, AccessError> {
            self.inner.codename()
        }
        fn command(
            &mut self,
            mailbox: Mailbox,
            cmd: u32,
            args: [u32; 6],
        ) -> Result<[u32; 6], AccessError> {
            if cmd == table::BOOST_READ {
                if self.healthy == 0 {
                    return Ok(args);
                }
                self.healthy -= 1;
            }
            self.inner.command(mailbox, cmd, args)
        }
        fn pm_table(&mut self) -> Result<PmTable, AccessError> {
            self.inner.pm_table()
        }
        fn smn_read(&mut self, addr: u32) -> Result<u32, AccessError> {
            self.inner.smn_read(addr)
        }
        fn tctl_c(&mut self) -> Result<f64, AccessError> {
            self.inner.tctl_c()
        }
        fn core_freq_mhz(&mut self, cpu: u32) -> Result<f64, AccessError> {
            self.inner.core_freq_mhz(cpu)
        }
        fn pause(&mut self, d: Duration) {
            self.inner.pause(d);
        }
    }

    #[test]
    fn core_zero_answer_zero_counts_only_with_a_live_smu_before_and_after() {
        let (fake, handle) = FakeSmu::new();
        let mut module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        let id = KnobId::try_from("cpu.co.core0").unwrap();

        // A healthy SMU: a boost read, the CO read, a boost read.
        handle.clear_log();
        assert_eq!(module.read_knob(&id), Ok(0));
        let cmds: Vec<u32> = handle
            .log()
            .into_iter()
            .filter_map(|c| match c {
                SmuCall::Command { cmd, .. } => Some(cmd),
                _ => None,
            })
            .collect();
        assert_eq!(
            cmds,
            vec![table::BOOST_READ, table::CO_READ, table::BOOST_READ]
        );

        // An SMU that answers nothing: the zero is not an answer.
        handle.echo_reads(true);
        assert!(matches!(module.read_knob(&id), Err(HwError::NotReady(_))));
    }

    #[test]
    fn core_zero_answer_zero_needs_the_smu_alive_after_the_read_too() {
        let (fake, _handle) = FakeSmu::new();
        // Construction reads boost twice around the core 0 read and once for
        // the knob; the fourth read is the one before this read, the fifth
        // (after it) gets no answer.
        let backend = BoostDiesAfter {
            inner: fake,
            healthy: 4,
        };
        let mut module = RyzenModule::new(Box::new(backend), Ok(cores8()), None).expect("module");
        let id = KnobId::try_from("cpu.co.core0").unwrap();
        assert!(matches!(module.read_knob(&id), Err(HwError::NotReady(_))));
    }

    #[test]
    fn busy_start_keeps_the_co_and_boost_knobs() {
        let (fake, handle) = FakeSmu::new();
        handle.driver_style(true);
        // Longer than the module's own tries, shorter than its bounded wait.
        handle.busy_for(10);
        let mut module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        let ids = knob_ids(&module);
        for i in 0..8 {
            assert!(ids.contains(&format!("cpu.co.core{i}")), "core {i}");
        }
        assert!(ids.contains(&"cpu.boost_limit_mhz".to_owned()));
        let id = KnobId::try_from("cpu.co.core3").unwrap();
        assert_eq!(module.read_knob(&id), Ok(0));
    }

    #[test]
    fn start_that_stays_busy_keeps_the_knobs_and_gives_up_in_bounded_time() {
        let (fake, handle) = FakeSmu::new();
        handle.driver_style(true);
        handle.busy_for(1_000_000);
        let mut module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        let ids = knob_ids(&module);
        assert!(ids.contains(&"cpu.co.core3".to_owned()));
        assert!(ids.contains(&"cpu.boost_limit_mhz".to_owned()));
        let id = KnobId::try_from("cpu.co.core3").unwrap();
        assert!(matches!(module.read_knob(&id), Err(HwError::NotReady(_))));
        // 9 reads, each at most 30 waits of 4 tries; far fewer than the 1e6.
        assert!(
            handle.log().len() < 9 * 30 * 4 + 100,
            "{}",
            handle.log().len()
        );
    }

    /// How many of the bounded start waits the fake SMU saw.
    fn ready_waits(handle: &crate::fake::FakeSmuHandle) -> usize {
        handle
            .pauses()
            .iter()
            .filter(|d| **d == smu::READY_WAIT_PAUSE)
            .count()
    }

    #[test]
    fn the_start_waits_are_bounded_once_for_the_whole_module() {
        // An SMU that never processes a read: the slot probe uses up the
        // budget, the boost read and the CO reads get a single try.
        let (fake, handle) = FakeSmu::new();
        handle.echo_reads(true);
        let module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        assert!(ready_waits(&handle) <= smu::READY_WAIT_ATTEMPTS);
        // Reads that never become ready still keep their knobs for the
        // daemon's own retry.
        assert!(knob_ids(&module).contains(&"cpu.boost_limit_mhz".to_owned()));
    }

    #[test]
    fn busy_smu_start_waits_are_bounded_once_for_the_whole_module() {
        let (fake, handle) = FakeSmu::new();
        handle.driver_style(true);
        handle.busy_for(1_000_000);
        let _ = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        assert!(ready_waits(&handle) <= smu::READY_WAIT_ATTEMPTS);
    }

    #[test]
    fn start_does_not_keep_a_knob_that_reads_out_of_range() {
        let (fake, mut observer) = {
            let (f, _h) = FakeSmu::new();
            (f.clone(), f)
        };
        // BIOS left core 2 at -45: a permanent condition, not a busy SMU.
        observer
            .command(
                Mailbox::Rsmu,
                table::CO_WRITE,
                [
                    smu::co_write_arg(CoreAddr { ccd: 0, slot: 2 }, -60),
                    0,
                    0,
                    0,
                    0,
                    0,
                ],
            )
            .unwrap();
        let module = RyzenModule::new(Box::new(fake), Ok(cores8()), None).expect("module");
        assert!(!knob_ids(&module).iter().any(|s| s.starts_with("cpu.co.")));
    }

    #[test]
    fn slot_zero_fused_off_still_opens_co_on_the_remaining_cores() {
        let (fake, handle) = FakeSmu::new();
        handle.driver_style(true);
        handle.set_disabled_slots(0, 0b0000_0001);
        let cores7: Vec<CoreInfo> = (0..7u32)
            .map(|i| CoreInfo {
                index: i,
                logical_cpus: vec![i * 2, i * 2 + 1],
                core_id: i + 1,
                l3_id: Some(0),
            })
            .collect();
        let module = RyzenModule::new(Box::new(fake), Ok(cores7), None).expect("module");
        let ids = knob_ids(&module);
        assert!(ids.contains(&"cpu.co.core0".to_owned()));
        assert!(ids.contains(&"cpu.co.core6".to_owned()));
        let core0 = module
            .knobs()
            .into_iter()
            .find(|k| k.id.as_str() == "cpu.co.core0")
            .unwrap();
        assert_eq!(core0.label.as_deref(), Some("core 0 (CCD 0, slot 1)"));
    }

    #[test]
    fn x3d_is_monitor_only_in_every_build() {
        let (fake, handle) = FakeSmu::new();
        handle.set_identity(CpuIdentity {
            family: 0x1A,
            model: 0x44,
            stepping: 0,
            model_name: "AMD Ryzen Test 8-Core X3D Processor".into(),
            cores: 8,
        });
        handle.clear_log();
        let mut module =
            RyzenModule::new(Box::new(fake), Ok(cores8()), Some(Verified::all())).expect("module");
        assert!(!module.writable());
        assert!(module.knobs().is_empty());
        let ppt = KnobId::try_from("cpu.ppt_w").unwrap();
        assert!(matches!(
            module.write_knob(&ppt, 100),
            Err(HwError::NotWritable)
        ));
        let samples = module.telemetry().expect("monitoring still works");
        assert!(samples.iter().any(|s| s.metric.as_str() == "cpu.temp_c"));
        assert!(samples.iter().any(|s| s.metric.as_str() == "cpu.package_w"));
        assert!(
            !handle
                .log()
                .iter()
                .any(|c| matches!(c, SmuCall::Command { cmd, .. } if table::WRITE_COMMANDS.iter().any(|(_, w)| w == cmd)))
        );
    }

    #[test]
    fn a_model_name_without_ryzen_is_monitor_only() {
        let (fake, handle) = FakeSmu::new();
        handle.set_identity(CpuIdentity {
            family: 0x1A,
            model: 0x44,
            stepping: 0,
            model_name: "AMD EPYC Test 8-Core Processor".into(),
            cores: 8,
        });
        let module =
            RyzenModule::new(Box::new(fake), Ok(cores8()), Some(Verified::all())).expect("module");
        assert!(!module.writable());
        assert!(module.knobs().is_empty());
    }
}

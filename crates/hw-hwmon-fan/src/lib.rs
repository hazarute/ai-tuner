//! Motherboard fan curve module on top of the Linux `hwmon` interface.

mod curve_check;
pub mod floor;
pub mod report;
mod sysfs;

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

use aituner_hw_api::{CheckError, HwError, HwModule};
use aituner_schema::{
    Direction, KnobId, KnobSpec, MetricId, Rejection, Sample, ThermalLimit, Unit,
};

use crate::curve_check::worst_shortfall;
use crate::floor::{PWM_FULL, floor_pwm};
use crate::sysfs::{Chip, SysfsError};

/// Hottest a curve's sensor may get while a candidate is being tried.
const THERMAL_LIMIT_C: f64 = 97.0;

/// A curve point offered as a knob.
struct CurvePoint {
    chip: usize,
    channel: u32,
    /// Counted from 1.
    point: usize,
    /// The fan stood still at this point when the module was set up.
    factory_stops: bool,
}

/// Fan curve points of the motherboard's sensor chips.
///
/// Only the PWM files of the offered curve points are ever written. The last
/// point of a curve, the fan control mode, the temperature source, the point
/// temperatures and the manual PWM value are left alone.
pub struct FanModule {
    hardware_id: String,
    chips: Vec<Chip>,
    knobs: Vec<KnobSpec>,
    points: BTreeMap<KnobId, CurvePoint>,
    /// Channels whose curve could be written, as (chip index, channel
    /// number). Their sensors are read, and watched unless the module is
    /// read-only.
    channels: Vec<(usize, u32)>,
    /// Nothing is offered and no sensor limit is held: only readings.
    read_only: bool,
}

impl FanModule {
    /// Looks for fan curves below `root`. `None` only when the system has no
    /// `hwmon` class; without a writable curve the module still reads fans.
    pub fn detect(root: &Path) -> Option<FanModule> {
        let chips = sysfs::chips(root)?;
        let mut knobs = Vec::new();
        let mut points = BTreeMap::new();
        let mut channels = Vec::new();
        for (index, chip) in chips.iter().enumerate() {
            for channel in sysfs::numbered(&chip.dir, "pwm", "") {
                let Ok(curve) = sysfs::writable_curve(chip, channel) else {
                    continue;
                };
                channels.push((index, channel));
                // The last point has no next one to take a floor from.
                for (i, pair) in curve.windows(2).enumerate() {
                    let point = i + 1;
                    let id = knob_id(&format!("fan.{}.pwm{channel}_point{point}", chip.id));
                    let factory_stops = pair[0].pwm == 0;
                    let floor = floor_pwm(pair[1].temp_c, factory_stops);
                    // A floor taken from the next point's temperature holds
                    // up to that point for a chip that steps, and for one
                    // that interpolates only if the next point holds at least
                    // the floor too. The channel stays in `channels` even if
                    // no point is offered, so its sensor is always watched.
                    if pair[1].pwm < floor {
                        continue;
                    }
                    knobs.push(point_spec(id.clone(), floor));
                    points.insert(
                        id,
                        CurvePoint {
                            chip: index,
                            channel,
                            point,
                            factory_stops,
                        },
                    );
                }
            }
        }
        Some(FanModule {
            hardware_id: board_id(root),
            chips,
            knobs,
            points,
            channels,
            read_only: false,
        })
    }

    /// The same module with every curve point withdrawn: it keeps reading
    /// fans and sensors, offers no knob and writes nothing. For a computer
    /// where the caller does not want fan curves tuned; the module itself
    /// knows nothing about why.
    pub fn into_read_only(mut self) -> FanModule {
        self.knobs.clear();
        self.points.clear();
        self.read_only = true;
        self
    }

    /// The curve point behind `id` and its chip, if the chip is still where it
    /// was found.
    fn point(&self, id: &KnobId) -> Result<(&CurvePoint, &Chip), HwError> {
        let point = self
            .points
            .get(id)
            .ok_or_else(|| HwError::UnknownKnob(id.clone()))?;
        let chip = &self.chips[point.chip];
        ensure_present(chip)?;
        Ok((point, chip))
    }

    /// Judges the curve of one channel for [`HwModule::check_values`]. A
    /// channel none of whose points is slowed is not read.
    fn check_channel(
        &self,
        chip: &Chip,
        channel: u32,
        factory: &BTreeMap<KnobId, i32>,
        base: &BTreeMap<KnobId, i32>,
        next: &BTreeMap<KnobId, i32>,
    ) -> Result<(), CheckError> {
        let prefix = format!("fan.{}.pwm{channel}_point", chip.id);
        // A point only one of the sets names may have been slowed.
        let slowed: Vec<(&KnobId, usize)> = next
            .keys()
            .chain(base.keys())
            .filter(|id| !matches!((base.get(id), next.get(id)), (Some(b), Some(n)) if n >= b))
            .filter_map(|id| Some((id, id.to_string().strip_prefix(&prefix)?.parse().ok()?)))
            .collect();
        let Some(&(first, _)) = slowed.first() else {
            return Ok(());
        };
        // The curve must still hold every slowed point, and the next one
        // where the point is offered.
        let reaches = slowed
            .iter()
            .map(|&(id, point)| point + usize::from(self.points.contains_key(id)))
            .max()
            .unwrap_or(0);
        ensure_present(chip)?;
        let curve = live_curve(chip, channel, first, reaches)?;
        let filled = |set: &BTreeMap<KnobId, i32>| -> Vec<i32> {
            curve
                .iter()
                .enumerate()
                .map(|(i, point)| {
                    let id = knob_id(&format!("{prefix}{}", i + 1));
                    set.get(&id).copied().unwrap_or(point.pwm)
                })
                .collect()
        };
        let temps: Vec<f64> = curve.iter().map(|point| point.temp_c).collect();
        let (base, next) = (filled(base), filled(next));
        let Some(worst) = worst_shortfall(&temps, &filled(factory), &base, &next) else {
            return Ok(());
        };
        // One end was slowed, or there would be no shortfall.
        let upper = worst.segment + 1;
        let blamed = if next[upper] < base[upper] {
            upper
        } else {
            worst.segment
        };
        Err(CheckError::Refused {
            knob: knob_id(&format!("{prefix}{}", blamed + 1)),
            rejection: Rejection::SlowsCurveBelowFloor {
                temp_c: worst.temp_c.floor() as i32,
                pwm: worst.speed.floor() as i32,
                min_pwm: worst.needed.ceil() as i32,
            },
        })
    }
}

/// Fails when the directory of `chip` now holds something else.
fn ensure_present(chip: &Chip) -> Result<(), HwError> {
    if chip.is_present() {
        return Ok(());
    }
    Err(HwError::Device(format!(
        "{} no longer holds the chip {}",
        chip.hwmon, chip.name
    )))
}

/// The curve of `channel` as it is now. It must still have at least `reaches`
/// points and no falling temperature; `knob` is named when it does not.
fn live_curve(
    chip: &Chip,
    channel: u32,
    knob: &KnobId,
    reaches: usize,
) -> Result<Vec<sysfs::Point>, HwError> {
    let curve = sysfs::curve(&chip.dir, channel).map_err(io_error)?;
    if curve.len() < reaches || !sysfs::temps_rise(&curve) {
        return Err(HwError::Device(format!(
            "the curve of {knob} has changed shape"
        )));
    }
    Ok(curve)
}

/// `board:<vendor>:<name>` from DMI, or `board:unknown`.
fn board_id(root: &Path) -> String {
    let field = |file: &str| {
        sysfs::read_text(&root.join("sys/class/dmi/id").join(file))
            .ok()
            .map(|text| sysfs::slug(&text))
            .filter(|text| !text.is_empty())
    };
    match (field("board_vendor"), field("board_name")) {
        (Some(vendor), Some(name)) => format!("board:{vendor}:{name}"),
        _ => "board:unknown".into(),
    }
}

fn knob_id(s: &str) -> KnobId {
    KnobId::try_from(s).expect("valid knob id")
}

fn metric_id(s: &str) -> MetricId {
    MetricId::try_from(s).expect("valid metric id")
}

fn temp_metric(chip: &Chip, channel: u32) -> MetricId {
    metric_id(&format!("fan.{}.pwm{channel}_temp_c", chip.id))
}

fn point_spec(id: KnobId, floor: i32) -> KnobSpec {
    KnobSpec {
        id,
        unit: Unit::Pwm,
        step: 1,
        hw_min: 0,
        hw_max: PWM_FULL,
        safe_min: floor,
        safe_max: PWM_FULL,
        max_delta_per_change: 64,
        stable_direction: Direction::Increase,
        min_margin_steps: 13,
        above_factory_requires_push_limits: false,
        never_above_factory: false,
        factory_on_overheat: true,
        label: None,
        readback: true,
    }
}

fn io_error(error: SysfsError) -> HwError {
    HwError::Io(error.to_string())
}

impl HwModule for FanModule {
    fn name(&self) -> &str {
        "hwmon-fan"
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
        let (point, chip) = self.point(id)?;
        let path = chip
            .dir
            .join(sysfs::point_pwm_file(point.channel, point.point));
        let raw = sysfs::read_int(&path).map_err(io_error)?;
        i32::try_from(raw).map_err(|_| HwError::Device(format!("{id} reads {raw}")))
    }

    fn write_knob(&mut self, id: &KnobId, value: i32) -> Result<(), HwError> {
        let (point, chip) = self.point(id)?;
        // The point temperatures may have changed since the module was set
        // up: the floor in force now counts as well as the offered one.
        let curve = live_curve(chip, point.channel, id, point.point + 1)?;
        // Counted from 0, this is the point after the one written.
        let next = &curve[point.point];
        let offered = self.knobs.iter().find(|k| &k.id == id);
        let floor = floor_pwm(next.temp_c, point.factory_stops)
            .max(offered.map_or(PWM_FULL, |k| k.safe_min));
        let path = chip
            .dir
            .join(sysfs::point_pwm_file(point.channel, point.point));
        // A write at least as fast as what the point holds now is always
        // accepted: it cannot slow the fan, and it is how factory comes
        // back when the next point has become hotter since.
        let holds = sysfs::read_int(&path).map_err(io_error)?;
        let not_slower = i64::from(value) >= holds;
        let wanted = if not_slower { 0 } else { floor };
        if !(wanted..=PWM_FULL).contains(&value) {
            return Err(HwError::Device(format!(
                "value {value} outside {wanted}..={PWM_FULL} for {id}"
            )));
        }
        // The file must exist already: nothing is ever created.
        OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .and_then(|mut file| file.write_all(format!("{value}\n").as_bytes()))
            .map_err(|e| HwError::Io(format!("{}: {e}", path.display())))
    }

    fn check_values(
        &self,
        factory: &BTreeMap<KnobId, i32>,
        base: &BTreeMap<KnobId, i32>,
        next: &BTreeMap<KnobId, i32>,
    ) -> Result<(), CheckError> {
        for &(chip, channel) in &self.channels {
            self.check_channel(&self.chips[chip], channel, factory, base, next)?;
        }
        Ok(())
    }

    fn telemetry(&mut self) -> Result<Vec<Sample>, HwError> {
        let mut samples = Vec::new();
        for (index, chip) in self.chips.iter().enumerate() {
            if !chip.is_present() {
                continue;
            }
            for fan in sysfs::numbered(&chip.dir, "fan", "_input") {
                if let Ok(rpm) = sysfs::read_int(&chip.dir.join(format!("fan{fan}_input"))) {
                    samples.push(Sample {
                        metric: metric_id(&format!("fan.{}.fan{fan}_rpm", chip.id)),
                        value: rpm as f64,
                    });
                }
            }
            for &(_, channel) in self.channels.iter().filter(|(of, _)| *of == index) {
                // An unreadable sensor stays out, so the watchdog sees it gone.
                if let Ok(value) = sysfs::channel_temp_c(&chip.dir, channel) {
                    samples.push(Sample {
                        metric: temp_metric(chip, channel),
                        value,
                    });
                }
            }
        }
        Ok(samples)
    }

    fn thermal_limits(&self) -> Vec<ThermalLimit> {
        if self.read_only {
            return Vec::new();
        }
        self.channels
            .iter()
            .map(|&(chip, channel)| ThermalLimit {
                metric: temp_metric(&self.chips[chip], channel),
                max_c: THERMAL_LIMIT_C,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use aituner_schema::{Direction, Unit};

    use super::*;
    use crate::sysfs::fake::Tree;

    /// Five points as (degrees, raw PWM), all above their floors.
    const CURVE: [(i32, i32); 5] = [(30, 90), (50, 110), (60, 150), (75, 200), (85, 255)];

    fn nct(curve: &[(i32, i32)]) -> Tree {
        let tree = Tree::new();
        tree.chip("hwmon0", "nct6799");
        tree.channel("hwmon0", 2, curve);
        tree
    }

    fn module(tree: &Tree) -> FanModule {
        FanModule::detect(tree.root()).expect("module")
    }

    fn id(s: &str) -> KnobId {
        s.parse().unwrap()
    }

    fn ids(module: &FanModule) -> Vec<String> {
        module.knobs().iter().map(|k| k.id.to_string()).collect()
    }

    fn safe_min(module: &FanModule, knob: &str) -> i32 {
        module
            .knobs()
            .iter()
            .find(|k| k.id == id(knob))
            .expect("knob")
            .safe_min
    }

    fn point_file(point: usize) -> String {
        format!("sys/class/hwmon/hwmon0/pwm2_auto_point{point}_pwm")
    }

    fn samples(module: &mut FanModule) -> BTreeMap<String, f64> {
        module
            .telemetry()
            .unwrap()
            .into_iter()
            .map(|s| (s.metric.to_string(), s.value))
            .collect()
    }

    fn assert_read_only(tree: &Tree) {
        let module = module(tree);
        assert!(!module.writable());
        assert!(module.knobs().is_empty());
        assert!(module.thermal_limits().is_empty());
    }

    #[test]
    fn nuvoton_smart_fan_iv_exposes_points() {
        let tree = nct(&CURVE);
        let module = module(&tree);
        assert!(module.writable());
        assert!(module.real_hardware());
        assert_eq!(
            ids(&module),
            [
                "fan.nct6799.pwm2_point1",
                "fan.nct6799.pwm2_point2",
                "fan.nct6799.pwm2_point3",
                "fan.nct6799.pwm2_point4",
            ]
        );
        assert_eq!(
            module.knobs()[0],
            KnobSpec {
                id: id("fan.nct6799.pwm2_point1"),
                unit: Unit::Pwm,
                step: 1,
                hw_min: 0,
                hw_max: 255,
                safe_min: 64,
                safe_max: 255,
                max_delta_per_change: 64,
                stable_direction: Direction::Increase,
                min_margin_steps: 13,
                above_factory_requires_push_limits: false,
                never_above_factory: false,
                factory_on_overheat: true,
                label: None,
                readback: true,
            }
        );
    }

    #[test]
    fn point_floor_uses_next_point_temperature() {
        let tree = nct(&[(40, 200), (70, 255), (85, 255)]);
        let module = module(&tree);
        assert_eq!(
            ids(&module),
            ["fan.nct6799.pwm2_point1", "fan.nct6799.pwm2_point2"]
        );
        assert_eq!(safe_min(&module, "fan.nct6799.pwm2_point1"), 128);
        assert_eq!(safe_min(&module, "fan.nct6799.pwm2_point2"), 255);
    }

    #[test]
    fn manual_mode_channel_is_read_only() {
        let tree = nct(&CURVE);
        tree.write("sys/class/hwmon/hwmon0/pwm2_enable", "1\n");
        assert_read_only(&tree);
    }

    #[test]
    fn unknown_chip_is_read_only() {
        let tree = nct(&CURVE);
        tree.write("sys/class/hwmon/hwmon0/name", "it8688\n");
        assert_read_only(&tree);
    }

    #[test]
    fn unreadable_temp_sel_is_read_only() {
        for sel in ["7\n", "0\n", "x\n"] {
            let tree = nct(&CURVE);
            tree.write("sys/class/hwmon/hwmon0/pwm2_temp_sel", sel);
            assert_read_only(&tree);
        }
        let tree = nct(&CURVE);
        tree.remove("sys/class/hwmon/hwmon0/pwm2_temp_sel");
        assert_read_only(&tree);
    }

    #[test]
    fn point_files_must_be_owner_writable() {
        let tree = nct(&CURVE);
        tree.set_mode(&point_file(3), 0o444);
        assert_read_only(&tree);
    }

    #[test]
    fn falling_temperatures_are_read_only() {
        assert_read_only(&nct(&[(30, 90), (60, 110), (55, 150), (85, 255)]));
    }

    /// The point number a knob id names, counted from 1.
    fn point_number(knob: &KnobId) -> usize {
        knob.to_string()
            .rsplit_once("_point")
            .and_then(|(_, n)| n.parse().ok())
            .expect("point number")
    }

    fn offered_points(module: &FanModule) -> Vec<usize> {
        module.knobs().iter().map(|k| point_number(&k.id)).collect()
    }

    #[test]
    fn a_falling_factory_curve_offers_no_point_that_could_dip_under_its_floor() {
        // Point 1 would be followed by a point at 40, under the floor of 64
        // at 50 degrees, so a chip that interpolates would drop the fan far
        // below the floor between them.
        let curve = [255, 40, 255, 255, 255];
        let pairs: Vec<(i32, i32)> = [30, 50, 60, 70, 75].into_iter().zip(curve).collect();
        let tree = nct(&pairs);
        let module = module(&tree);
        assert_eq!(offered_points(&module), [2, 3, 4]);
        // The channel is still watched and the factory reset can reach it.
        assert!(module.writable());
        assert_eq!(module.thermal_limits().len(), 1);
        // Whatever is offered is followed by a point at or above its floor.
        for knob in module.knobs() {
            assert!(
                curve[point_number(&knob.id)] >= knob.safe_min,
                "{}",
                knob.id
            );
        }
    }

    #[test]
    fn a_curve_falling_at_the_very_end_hides_only_the_last_offered_point() {
        let tree = nct(&[(30, 90), (50, 110), (60, 150), (75, 200), (85, 100)]);
        let module = module(&tree);
        assert_eq!(offered_points(&module), [1, 2, 3]);
        assert_eq!(module.thermal_limits().len(), 1);
    }

    #[test]
    fn a_curve_hwd_made_fall_keeps_every_point_offered() {
        // Point 2 slowed to its floor of 77, below point 1; point 3 raised to
        // full speed, above point 4. Both are writes the module itself allows.
        let tree = nct(&[(30, 90), (50, 77), (60, 255), (70, 200), (75, 255)]);
        let module = module(&tree);
        assert_eq!(offered_points(&module), [1, 2, 3, 4]);
    }

    #[test]
    fn a_flat_stretch_of_speeds_is_writable() {
        let tree = nct(&[(30, 90), (50, 90), (60, 150), (85, 255)]);
        assert!(module(&tree).writable());
    }

    #[test]
    fn fewer_than_three_points_are_read_only() {
        assert_read_only(&nct(&[(40, 200), (85, 255)]));
    }

    #[test]
    fn stop_only_at_low_temp_where_factory_stops() {
        let knob = "fan.nct6799.pwm2_point1";
        let stops = nct(&[(30, 0), (45, 100), (85, 255)]);
        assert_eq!(safe_min(&module(&stops), knob), 0);
        let too_warm = nct(&[(30, 0), (50, 100), (85, 255)]);
        assert_eq!(safe_min(&module(&too_warm), knob), 64);
        let spinning = nct(&[(30, 60), (40, 100), (85, 255)]);
        assert_eq!(safe_min(&module(&spinning), knob), 51);
    }

    #[test]
    fn write_then_read_point() {
        let tree = nct(&CURVE);
        let mut module = module(&tree);
        let knob = id("fan.nct6799.pwm2_point2");
        assert_eq!(module.read_knob(&knob), Ok(110));
        module.write_knob(&knob, 140).unwrap();
        assert_eq!(module.read_knob(&knob), Ok(140));
        assert_eq!(tree.read(&point_file(2)).trim(), "140");
    }

    #[test]
    fn writes_never_touch_enable_temps_or_last_point() {
        let tree = nct(&CURVE);
        let mut module = module(&tree);
        let before = tree.snapshot();
        for knob in module.knobs() {
            module.write_knob(&knob.id, 255).unwrap();
        }
        for other in ["fan.nct6799.pwm2_point5", "fan.nct6799.pwm2_enable"] {
            assert_eq!(
                module.write_knob(&id(other), 254),
                Err(HwError::UnknownKnob(id(other)))
            );
        }
        let changed: Vec<String> = tree
            .snapshot()
            .into_iter()
            .filter(|(path, content)| before.get(path) != Some(content))
            .map(|(path, _)| path)
            .collect();
        assert_eq!(changed, (1..=4).map(point_file).collect::<Vec<_>>());
        assert_eq!(tree.snapshot().len(), before.len());
    }

    #[test]
    fn values_outside_the_range_are_never_written() {
        let tree = nct(&CURVE);
        let mut module = module(&tree);
        let knob = id("fan.nct6799.pwm2_point1");
        for value in [63, 0, -1, 256] {
            assert!(
                matches!(module.write_knob(&knob, value), Err(HwError::Device(_))),
                "{value}"
            );
        }
        assert_eq!(tree.read(&point_file(1)).trim(), "90");
    }

    #[test]
    fn floor_follows_a_next_point_that_became_hotter() {
        let tree = nct(&CURVE);
        let mut module = module(&tree);
        let knob = id("fan.nct6799.pwm2_point1");
        tree.write("sys/class/hwmon/hwmon0/pwm2_auto_point2_temp", "60000\n");
        assert!(matches!(
            module.write_knob(&knob, 70),
            Err(HwError::Device(_))
        ));
        assert_eq!(tree.read(&point_file(1)).trim(), "90");
        module.write_knob(&knob, 77).unwrap();
    }

    #[test]
    fn a_write_at_least_as_fast_as_the_point_holds_is_always_accepted() {
        let tree = nct(&CURVE);
        let mut module = module(&tree);
        let knob = id("fan.nct6799.pwm2_point1");
        // The point was slowed, then another program made the next point
        // hotter: the floor is now above the factory value of 90.
        module.write_knob(&knob, 70).unwrap();
        tree.write("sys/class/hwmon/hwmon0/pwm2_auto_point2_temp", "80000\n");
        tree.write("sys/class/hwmon/hwmon0/pwm2_auto_point3_temp", "82000\n");
        tree.write("sys/class/hwmon/hwmon0/pwm2_auto_point4_temp", "84000\n");
        // Slower than it holds and under the floor: refused.
        assert!(matches!(
            module.write_knob(&knob, 69),
            Err(HwError::Device(_))
        ));
        assert_eq!(tree.read(&point_file(1)).trim(), "70");
        // Factory (faster than the 70 it holds) and the same value: accepted.
        module.write_knob(&knob, 70).unwrap();
        module.write_knob(&knob, 90).unwrap();
        assert_eq!(tree.read(&point_file(1)).trim(), "90");
        // Still within the hardware range.
        assert!(matches!(
            module.write_knob(&knob, 256),
            Err(HwError::Device(_))
        ));
    }

    #[test]
    fn another_chip_in_the_same_directory_is_not_written() {
        let tree = nct(&CURVE);
        let mut module = module(&tree);
        let knob = id("fan.nct6799.pwm2_point1");
        tree.write("sys/class/hwmon/hwmon0/name", "nct6798\n");
        assert!(matches!(
            module.write_knob(&knob, 200),
            Err(HwError::Device(_))
        ));
        assert!(matches!(module.read_knob(&knob), Err(HwError::Device(_))));
        assert!(samples(&mut module).is_empty());
        assert_eq!(tree.read(&point_file(1)).trim(), "90");
    }

    #[test]
    fn chips_sharing_a_name_are_read_only() {
        let tree = nct(&CURVE);
        tree.chip("hwmon1", "nct6799");
        tree.channel("hwmon1", 2, &CURVE);
        tree.write("sys/class/hwmon/hwmon0/fan1_input", "800\n");
        tree.write("sys/class/hwmon/hwmon1/fan1_input", "900\n");
        assert_read_only(&tree);
        let mut module = module(&tree);
        let samples = samples(&mut module);
        assert_eq!(samples["fan.nct6799.fan1_rpm"], 800.0);
        assert_eq!(samples["fan.nct6799_2.fan1_rpm"], 900.0);
    }

    #[test]
    fn fan_rpm_telemetry_from_read_only_chip() {
        let tree = Tree::new();
        tree.chip("hwmon3", "it8688");
        tree.write("sys/class/hwmon/hwmon3/fan1_input", "1200\n");
        tree.write("sys/class/hwmon/hwmon3/fan4_input", "0\n");
        tree.write("sys/class/hwmon/hwmon3/fan5_input", "bad\n");
        let mut module = module(&tree);
        assert!(!module.writable());
        assert_eq!(
            samples(&mut module),
            BTreeMap::from([
                ("fan.it8688.fan1_rpm".to_string(), 1200.0),
                ("fan.it8688.fan4_rpm".to_string(), 0.0),
            ])
        );
    }

    #[test]
    fn sensor_limit_is_reported() {
        let tree = nct(&CURVE);
        let mut module = module(&tree);
        assert_eq!(samples(&mut module)["fan.nct6799.pwm2_temp_c"], 42.0);
        assert_eq!(
            module.thermal_limits(),
            [ThermalLimit {
                metric: "fan.nct6799.pwm2_temp_c".parse().unwrap(),
                max_c: 97.0,
            }]
        );
    }

    #[test]
    fn unreadable_sensor_is_left_out_of_telemetry() {
        let tree = nct(&CURVE);
        let mut module = module(&tree);
        tree.remove("sys/class/hwmon/hwmon0/temp1_input");
        assert!(!samples(&mut module).contains_key("fan.nct6799.pwm2_temp_c"));
    }

    #[test]
    fn hardware_id_from_board_dmi() {
        let tree = nct(&CURVE);
        assert_eq!(module(&tree).hardware_id(), "board:unknown");
        tree.board("Test Boards Inc.", "TEST-BOARD X1 (REV-A)");
        assert_eq!(
            module(&tree).hardware_id(),
            "board:test_boards_inc:test_board_x1_rev_a"
        );
        tree.board("Test Boards Inc.", "  ");
        assert_eq!(module(&tree).hardware_id(), "board:unknown");
    }

    #[test]
    fn read_only_module_offers_no_knob_but_keeps_reading() {
        let tree = nct(&CURVE);
        tree.write("sys/class/hwmon/hwmon0/fan1_input", "800\n");
        let before = tree.snapshot();
        let mut module = module(&tree).into_read_only();
        assert!(!module.writable());
        assert!(module.knobs().is_empty());
        assert!(module.thermal_limits().is_empty());
        assert!(module.real_hardware());
        let samples = samples(&mut module);
        assert_eq!(samples["fan.nct6799.fan1_rpm"], 800.0);
        assert_eq!(samples["fan.nct6799.pwm2_temp_c"], 42.0);
        assert!(matches!(
            module.write_knob(&id("fan.nct6799.pwm2_point1"), 255),
            Err(HwError::UnknownKnob(_))
        ));
        assert_eq!(tree.snapshot(), before);
    }

    /// Point 2 is so slow that its neighbours cannot be slowed much.
    const DIPPING: [(i32, i32); 5] = [(30, 255), (50, 40), (60, 255), (70, 255), (75, 255)];

    fn point_id(point: usize) -> KnobId {
        id(&format!("fan.nct6799.pwm2_point{point}"))
    }

    /// A value for every point of `curve`, as it was when written.
    fn values(curve: &[(i32, i32)]) -> BTreeMap<KnobId, i32> {
        curve
            .iter()
            .enumerate()
            .map(|(i, &(_, pwm))| (point_id(i + 1), pwm))
            .collect()
    }

    fn with(set: &BTreeMap<KnobId, i32>, point: usize, value: i32) -> BTreeMap<KnobId, i32> {
        let mut set = set.clone();
        set.insert(point_id(point), value);
        set
    }

    fn refused(point: usize, temp_c: i32, pwm: i32, min_pwm: i32) -> Result<(), CheckError> {
        Err(CheckError::Refused {
            knob: point_id(point),
            rejection: Rejection::SlowsCurveBelowFloor {
                temp_c,
                pwm,
                min_pwm,
            },
        })
    }

    #[test]
    fn a_change_that_dips_between_two_points_is_refused_by_name() {
        let tree = nct(&DIPPING);
        let module = module(&tree);
        let factory = values(&DIPPING);
        let before = tree.snapshot();
        assert_eq!(
            module.check_values(&factory, &factory, &with(&factory, 3, 191)),
            refused(3, 51, 56, 65)
        );
        assert_eq!(tree.snapshot(), before);
    }

    #[test]
    fn a_point_that_is_not_in_the_sets_counts_with_its_live_value() {
        let tree = nct(&DIPPING);
        let module = module(&tree);
        let mut factory = values(&DIPPING);
        factory.remove(&point_id(2));
        assert_eq!(
            module.check_values(&factory, &factory, &with(&factory, 3, 191)),
            refused(3, 51, 56, 65)
        );
    }

    #[test]
    fn the_point_named_is_one_that_was_slowed_and_of_two_the_upper_one() {
        let curve = [(30, 255), (50, 255), (60, 40), (70, 255), (75, 255)];
        let tree = nct(&curve);
        let module = module(&tree);
        let factory = values(&curve);
        let lower = with(&factory, 2, 191);
        assert!(matches!(
            module.check_values(&factory, &factory, &lower),
            Err(CheckError::Refused { knob, .. }) if knob == point_id(2)
        ));
        let both = with(&lower, 3, 30);
        assert!(matches!(
            module.check_values(&factory, &factory, &both),
            Err(CheckError::Refused { knob, .. }) if knob == point_id(3)
        ));
    }

    #[test]
    fn a_curve_that_is_not_slowed_is_not_even_read() {
        let tree = nct(&DIPPING);
        let module = module(&tree);
        let factory = values(&DIPPING);
        let base = with(&factory, 3, 250);
        tree.remove("sys/class/hwmon/hwmon0/pwm2_auto_point1_temp");
        assert_eq!(module.check_values(&factory, &base, &base), Ok(()));
        assert_eq!(
            module.check_values(&factory, &base, &with(&base, 3, 255)),
            Ok(())
        );
        assert!(matches!(
            module.check_values(&factory, &base, &with(&base, 3, 249)),
            Err(CheckError::Hardware(_))
        ));
        // A point only one of the sets names may have been slowed.
        let mut silent = base.clone();
        silent.remove(&point_id(3));
        for (from, to) in [(&base, &silent), (&silent, &base)] {
            assert!(matches!(
                module.check_values(&factory, from, to),
                Err(CheckError::Hardware(_))
            ));
        }
    }

    #[test]
    fn a_slowed_curve_that_cannot_be_judged_is_a_hardware_error() {
        let error = |message: &str| Err(CheckError::Hardware(HwError::Device(message.into())));
        let changed = "the curve of fan.nct6799.pwm2_point3 has changed shape";
        let factory = values(&CURVE);
        let next = with(&factory, 3, 140);
        let check = |tree: &Tree, module: &FanModule| {
            let result = module.check_values(&factory, &factory, &next);
            assert_eq!(tree.read(&point_file(1)).trim(), "90");
            result
        };

        let tree = nct(&CURVE);
        let falling = module(&tree);
        tree.write("sys/class/hwmon/hwmon0/pwm2_auto_point3_temp", "45000\n");
        assert_eq!(check(&tree, &falling), error(changed));

        // The curve now ends at the slowed point, or before it.
        for gone in [4, 1] {
            let tree = nct(&CURVE);
            let short = module(&tree);
            for point in gone..=5 {
                for file in ["temp", "pwm"] {
                    if point != 1 || file != "pwm" {
                        tree.remove(&format!(
                            "sys/class/hwmon/hwmon0/pwm2_auto_point{point}_{file}"
                        ));
                    }
                }
            }
            if gone == 1 {
                tree.remove(&point_file(1));
            }
            assert_eq!(
                short.check_values(&factory, &factory, &next),
                error(changed),
                "{gone}"
            );
        }

        let tree = nct(&CURVE);
        let replaced = module(&tree);
        tree.write("sys/class/hwmon/hwmon0/name", "nct6798\n");
        assert!(matches!(
            check(&tree, &replaced),
            Err(CheckError::Hardware(HwError::Device(message))) if message.contains("no longer holds")
        ));
    }

    #[test]
    fn hotter_point_temperatures_count_as_they_are_now() {
        let tree = nct(&CURVE);
        let module = module(&tree);
        let factory = values(&CURVE);
        let next = with(&factory, 2, 77);
        assert_eq!(module.check_values(&factory, &factory, &next), Ok(()));
        tree.write("sys/class/hwmon/hwmon0/pwm2_auto_point2_temp", "65000\n");
        tree.write("sys/class/hwmon/hwmon0/pwm2_auto_point3_temp", "70000\n");
        assert_eq!(
            module.check_values(&factory, &factory, &next),
            refused(2, 65, 77, 102)
        );
    }

    #[test]
    fn missing_hwmon_gives_no_module() {
        let dir = tempfile::tempdir().unwrap();
        assert!(FanModule::detect(dir.path()).is_none());
        fs::create_dir_all(dir.path().join("sys/class/hwmon")).unwrap();
        let module = FanModule::detect(dir.path()).expect("module");
        assert!(!module.writable());
    }
}

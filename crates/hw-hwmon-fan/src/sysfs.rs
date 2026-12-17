//! Reading the `hwmon` tree beneath a filesystem root.

use std::fs;
use std::path::{Path, PathBuf};

/// Sensor chips whose fan curve points may be written.
const NUVOTON_CHIPS: [&str; 11] = [
    "nct6775", "nct6776", "nct6779", "nct6791", "nct6792", "nct6793", "nct6795", "nct6796",
    "nct6797", "nct6798", "nct6799",
];

/// `pwmN_enable` value of the chip's automatic multi-point curve.
const CURVE_MODE: i64 = 5;

/// Fewest curve points a writable channel has.
const MIN_POINTS: usize = 3;

/// Error reading an attribute file.
#[derive(Debug, thiserror::Error)]
pub(crate) enum SysfsError {
    #[error("{}: {source}", path.display())]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{}: unexpected value {text:?}", path.display())]
    Value { path: PathBuf, text: String },
}

pub(crate) fn read_text(path: &Path) -> Result<String, SysfsError> {
    fs::read_to_string(path)
        .map(|text| text.trim().to_string())
        .map_err(|source| SysfsError::Io {
            path: path.to_path_buf(),
            source,
        })
}

pub(crate) fn read_int(path: &Path) -> Result<i64, SysfsError> {
    let text = read_text(path)?;
    text.parse().map_err(|_| SysfsError::Value {
        path: path.to_path_buf(),
        text,
    })
}

/// Lower-case letters and digits of `text`, every other run of characters
/// turned into one underscore. Usable as part of an identifier.
pub(crate) fn slug(text: &str) -> String {
    let words: Vec<String> = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    words.join("_")
}

/// One `hwmon` device.
#[derive(Debug, Clone)]
pub(crate) struct Chip {
    pub(crate) dir: PathBuf,
    /// Directory name, e.g. `hwmon3`. It may change from one boot to the next.
    pub(crate) hwmon: String,
    /// What the `name` file says.
    pub(crate) name: String,
    /// The name as used in identifiers, unique among the chips.
    pub(crate) id: String,
    /// Another chip has the same name, so neither can be told apart from the
    /// other after a restart.
    shared_name: bool,
}

impl Chip {
    /// Whether the directory still belongs to this chip.
    pub(crate) fn is_present(&self) -> bool {
        read_text(&self.dir.join("name")).is_ok_and(|name| name == self.name)
    }
}

fn file_names(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

/// The numbers `N` for which `dir` holds a file `<prefix>N<suffix>`.
pub(crate) fn numbered(dir: &Path, prefix: &str, suffix: &str) -> Vec<u32> {
    let mut numbers: Vec<u32> = file_names(dir)
        .iter()
        .filter_map(|name| name.strip_prefix(prefix)?.strip_suffix(suffix))
        .filter(|digits| digits.bytes().all(|b| b.is_ascii_digit()))
        .filter_map(|digits| digits.parse().ok())
        .collect();
    numbers.sort_unstable();
    numbers
}

/// The chips below `root` in `hwmon` order, or `None` when the system has no
/// `hwmon` class. A device without a usable name is left out.
pub(crate) fn chips(root: &Path) -> Option<Vec<Chip>> {
    let class = root.join("sys/class/hwmon");
    if !class.is_dir() {
        return None;
    }
    let named: Vec<(String, String)> = numbered(&class, "hwmon", "")
        .into_iter()
        .filter_map(|number| {
            let hwmon = format!("hwmon{number}");
            let name = read_text(&class.join(&hwmon).join("name")).ok()?;
            (!slug(&name).is_empty()).then_some((hwmon, name))
        })
        .collect();

    let mut chips: Vec<Chip> = Vec::with_capacity(named.len());
    for (hwmon, name) in &named {
        let base = slug(name);
        let mut id = base.clone();
        let mut next = 2;
        while chips.iter().any(|chip| chip.id == id) {
            id = format!("{base}_{next}");
            next += 1;
        }
        chips.push(Chip {
            dir: class.join(hwmon),
            hwmon: hwmon.clone(),
            name: name.clone(),
            id,
            shared_name: named.iter().filter(|(_, other)| other == name).count() > 1,
        });
    }
    Some(chips)
}

/// One point of a channel's curve.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Point {
    pub(crate) temp_c: f64,
    pub(crate) pwm: i32,
}

/// Name of the PWM file of curve point `point` (counted from 1).
pub(crate) fn point_pwm_file(channel: u32, point: usize) -> String {
    format!("pwm{channel}_auto_point{point}_pwm")
}

/// The curve of `channel`: its points from the first one up to the first
/// number that has no file.
pub(crate) fn curve(dir: &Path, channel: u32) -> Result<Vec<Point>, SysfsError> {
    let mut points = Vec::new();
    loop {
        let number = points.len() + 1;
        let pwm_path = dir.join(point_pwm_file(channel, number));
        let temp_path = dir.join(format!("pwm{channel}_auto_point{number}_temp"));
        if !pwm_path.exists() && !temp_path.exists() {
            return Ok(points);
        }
        let millidegrees = read_int(&temp_path)?;
        let raw = read_int(&pwm_path)?;
        let pwm = i32::try_from(raw)
            .ok()
            .filter(|pwm| (0..=255).contains(pwm))
            .ok_or_else(|| SysfsError::Value {
                path: pwm_path,
                text: raw.to_string(),
            })?;
        points.push(Point {
            temp_c: millidegrees as f64 / 1000.0,
            pwm,
        });
    }
}

/// Whether no point of the curve is colder than the one before it.
pub(crate) fn temps_rise(points: &[Point]) -> bool {
    points.windows(2).all(|p| p[0].temp_c <= p[1].temp_c)
}

/// The sensor number the curve of `channel` follows.
fn temp_source(dir: &Path, channel: u32) -> Result<i64, SysfsError> {
    read_int(&dir.join(format!("pwm{channel}_temp_sel")))
}

/// Temperature of the sensor the curve of `channel` follows, in degrees.
pub(crate) fn channel_temp_c(dir: &Path, channel: u32) -> Result<f64, SysfsError> {
    let source = temp_source(dir, channel)?;
    let millidegrees = read_int(&dir.join(format!("temp{source}_input")))?;
    Ok(millidegrees as f64 / 1000.0)
}

#[cfg(unix)]
fn owner_can_write(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o200 != 0)
}

#[cfg(not(unix))]
fn owner_can_write(_path: &Path) -> bool {
    false
}

/// The curve of a channel whose points may be written, or why the channel is
/// only read. Nothing is opened for writing to find out.
pub(crate) fn writable_curve(chip: &Chip, channel: u32) -> Result<Vec<Point>, String> {
    if !NUVOTON_CHIPS.contains(&chip.name.as_str()) {
        return Err("chip is not a supported Nuvoton chip".into());
    }
    if chip.shared_name {
        return Err("two chips carry this name".into());
    }
    let mode = read_int(&chip.dir.join(format!("pwm{channel}_enable")));
    if mode.ok() != Some(CURVE_MODE) {
        return Err(format!("pwm{channel}_enable is not {CURVE_MODE}"));
    }
    channel_temp_c(&chip.dir, channel)
        .map_err(|e| format!("the curve's temperature is unreadable: {e}"))?;
    let points = curve(&chip.dir, channel).map_err(|e| format!("unreadable curve: {e}"))?;
    if points.len() < MIN_POINTS {
        return Err(format!("fewer than {MIN_POINTS} curve points"));
    }
    if !temps_rise(&points) {
        return Err("curve temperatures fall".into());
    }
    // A floor taken from the next point's temperature holds for a chip that
    // steps, and for one that interpolates only if speeds never fall.
    if points.windows(2).any(|p| p[1].pwm < p[0].pwm) {
        return Err("curve speeds fall".into());
    }
    let locked = (1..points.len())
        .any(|point| !owner_can_write(&chip.dir.join(point_pwm_file(channel, point))));
    if locked {
        return Err("a curve point is not writable".into());
    }
    Ok(points)
}

#[cfg(test)]
pub(crate) mod fake {
    //! A `sys`, `proc` and `lib` tree in a temporary directory.

    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;

    pub(crate) struct Tree(TempDir);

    impl Tree {
        pub(crate) fn new() -> Tree {
            let tree = Tree(tempfile::tempdir().unwrap());
            fs::create_dir_all(tree.path("sys/class/hwmon")).unwrap();
            tree
        }

        pub(crate) fn root(&self) -> &Path {
            self.0.path()
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.0.path().join(relative)
        }

        pub(crate) fn write(&self, relative: &str, content: &str) {
            let path = self.path(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }

        pub(crate) fn read(&self, relative: &str) -> String {
            fs::read_to_string(self.path(relative)).unwrap()
        }

        pub(crate) fn remove(&self, relative: &str) {
            fs::remove_file(self.path(relative)).unwrap();
        }

        pub(crate) fn set_mode(&self, relative: &str, mode: u32) {
            let path = self.path(relative);
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }

        pub(crate) fn chip(&self, hwmon: &str, name: &str) {
            self.write(
                &format!("sys/class/hwmon/{hwmon}/name"),
                &format!("{name}\n"),
            );
        }

        /// A channel in automatic curve mode that follows `temp1_input`
        /// (42 degrees), with `curve` as (degrees, raw PWM) points.
        pub(crate) fn channel(&self, hwmon: &str, channel: u32, curve: &[(i32, i32)]) {
            let dir = format!("sys/class/hwmon/{hwmon}");
            self.write(&format!("{dir}/temp1_input"), "42000\n");
            self.write(&format!("{dir}/pwm{channel}"), "100\n");
            self.write(&format!("{dir}/pwm{channel}_enable"), "5\n");
            self.write(&format!("{dir}/pwm{channel}_temp_sel"), "1\n");
            for (index, (temp_c, pwm)) in curve.iter().enumerate() {
                let point = format!("{dir}/pwm{channel}_auto_point{}", index + 1);
                self.write(&format!("{point}_temp"), &format!("{}\n", temp_c * 1000));
                self.write(&format!("{point}_pwm"), &format!("{pwm}\n"));
            }
        }

        pub(crate) fn board(&self, vendor: &str, name: &str) {
            self.write("sys/class/dmi/id/board_vendor", &format!("{vendor}\n"));
            self.write("sys/class/dmi/id/board_name", &format!("{name}\n"));
        }

        /// Every file beneath the root with its content.
        pub(crate) fn snapshot(&self) -> BTreeMap<String, String> {
            let mut files = BTreeMap::new();
            let mut dirs = vec![self.0.path().to_path_buf()];
            while let Some(dir) = dirs.pop() {
                for entry in fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        dirs.push(path);
                    } else {
                        let relative = path.strip_prefix(self.0.path()).unwrap();
                        files.insert(
                            relative.to_string_lossy().into_owned(),
                            fs::read_to_string(&path).unwrap(),
                        );
                    }
                }
            }
            files
        }
    }
}

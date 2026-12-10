//! Linux sysfs/procfs backend for `ryzen_smu_drv`, `k10temp`, `cpuinfo`, and `cpufreq`.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::access::{AccessError, Backend, CpuIdentity, Mailbox, PmTable};
use crate::smu::SmuStatus;

/// Real Linux sysfs/procfs backend rooted at `root` (normally `/`, or a temporary tree in tests).
#[derive(Debug, Clone)]
pub struct SysfsBackend {
    root: PathBuf,
}

impl SysfsBackend {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn drv_path(&self, file: &str) -> PathBuf {
        self.root.join("sys/kernel/ryzen_smu_drv").join(file)
    }
}

fn map_io_err(path: &Path, err: std::io::Error) -> AccessError {
    if err.kind() == ErrorKind::NotFound {
        AccessError::NotPresent(format!("missing {}", path.display()))
    } else {
        AccessError::Io(format!("{}: {err}", path.display()))
    }
}

fn read_bytes(path: &Path) -> Result<Vec<u8>, AccessError> {
    fs::read(path).map_err(|e| map_io_err(path, e))
}

fn read_text(path: &Path) -> Result<String, AccessError> {
    fs::read_to_string(path).map_err(|e| map_io_err(path, e))
}

fn write_exact_existing(path: &Path, bytes: &[u8]) -> Result<(), AccessError> {
    let mut file = OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .map_err(|e| map_io_err(path, e))?;
    file.write_all(bytes)
        .map_err(|e| AccessError::Io(format!("{}: {e}", path.display())))
}

fn read_u32_le(path: &Path) -> Result<u32, AccessError> {
    let bytes = read_bytes(path)?;
    let arr: [u8; 4] = bytes.try_into().map_err(|v: Vec<u8>| {
        AccessError::Malformed(format!(
            "expected 4 bytes from {}, got {}",
            path.display(),
            v.len()
        ))
    })?;
    Ok(u32::from_le_bytes(arr))
}

/// Encodes six 32-bit SMU arguments into the 24-byte little-endian layout expected by `smu_args`.
pub fn encode_args(args: [u32; 6]) -> [u8; 24] {
    let mut out = [0u8; 24];
    for (i, word) in args.into_iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    out
}

/// Decodes 24 little-endian bytes from `smu_args` into six 32-bit words.
pub fn decode_args(bytes: &[u8]) -> Result<[u32; 6], AccessError> {
    if bytes.len() != 24 {
        return Err(AccessError::Malformed(format!(
            "expected 24 bytes from smu_args, got {}",
            bytes.len()
        )));
    }
    let mut out = [0u32; 6];
    for (i, slot) in out.iter_mut().enumerate() {
        let arr: [u8; 4] = bytes[i * 4..i * 4 + 4]
            .try_into()
            .map_err(|_| AccessError::Malformed("smu_args slice mismatch".into()))?;
        *slot = u32::from_le_bytes(arr);
    }
    Ok(out)
}

fn parse_u32_field(val: Option<&str>, name: &str) -> Result<u32, AccessError> {
    let raw =
        val.ok_or_else(|| AccessError::Malformed(format!("missing '{name}' in proc/cpuinfo")))?;
    raw.parse::<u32>()
        .map_err(|e| AccessError::Malformed(format!("invalid '{name}' in proc/cpuinfo: {e}")))
}

impl Backend for SysfsBackend {
    fn identity(&self) -> Result<CpuIdentity, AccessError> {
        let path = self.root.join("proc/cpuinfo");
        let text = read_text(&path)?;

        let mut family = None;
        let mut model = None;
        let mut stepping = None;
        let mut model_name = None;
        let mut cores = None;

        for line in text.lines() {
            if line.trim().is_empty() && family.is_some() {
                break;
            }
            let Some((key, val)) = line.split_once(':') else {
                continue;
            };
            let key = key.trim();
            let val = val.trim();
            match key {
                "cpu family" if family.is_none() => family = Some(val.to_string()),
                "model" if model.is_none() => model = Some(val.to_string()),
                "stepping" if stepping.is_none() => stepping = Some(val.to_string()),
                "model name" if model_name.is_none() => model_name = Some(val.to_string()),
                "cpu cores" if cores.is_none() => cores = Some(val.to_string()),
                _ => {}
            }
        }

        Ok(CpuIdentity {
            family: parse_u32_field(family.as_deref(), "cpu family")?,
            model: parse_u32_field(model.as_deref(), "model")?,
            stepping: parse_u32_field(stepping.as_deref(), "stepping")?,
            model_name: model_name.ok_or_else(|| {
                AccessError::Malformed("missing 'model name' in proc/cpuinfo".into())
            })?,
            cores: parse_u32_field(cores.as_deref(), "cpu cores")?,
        })
    }

    fn codename(&self) -> Result<u32, AccessError> {
        let path = self.drv_path("codename");
        let text = read_text(&path)?;
        text.trim().parse::<u32>().map_err(|e| {
            AccessError::Malformed(format!("invalid codename in {}: {e}", path.display()))
        })
    }

    fn command(
        &mut self,
        mailbox: Mailbox,
        cmd: u32,
        args: [u32; 6],
    ) -> Result<[u32; 6], AccessError> {
        let args_path = self.drv_path("smu_args");
        let cmd_file = match mailbox {
            Mailbox::Rsmu => "rsmu_cmd",
            Mailbox::Mp1 => "mp1_smu_cmd",
        };
        let cmd_path = self.drv_path(cmd_file);

        write_exact_existing(&args_path, &encode_args(args))?;
        write_exact_existing(&cmd_path, &cmd.to_le_bytes())?;

        let status_raw = read_u32_le(&cmd_path)?;
        let status = SmuStatus::from_u32(status_raw);
        if status != SmuStatus::Ok {
            return Err(AccessError::Status {
                mailbox,
                cmd,
                status,
            });
        }

        let out_bytes = read_bytes(&args_path)?;
        decode_args(&out_bytes)
    }

    fn pm_table(&mut self) -> Result<PmTable, AccessError> {
        let version = read_u32_le(&self.drv_path("pm_table_version"))?;
        let bytes = read_bytes(&self.drv_path("pm_table"))?;
        Ok(PmTable { version, bytes })
    }

    fn smn_read(&mut self, addr: u32) -> Result<u32, AccessError> {
        let smn_path = self.drv_path("smn");
        write_exact_existing(&smn_path, &addr.to_le_bytes())?;
        read_u32_le(&smn_path)
    }

    fn tctl_c(&mut self) -> Result<f64, AccessError> {
        let hwmon_dir = self.root.join("sys/class/hwmon");
        let entries = fs::read_dir(&hwmon_dir).map_err(|e| map_io_err(&hwmon_dir, e))?;

        for entry in entries {
            let entry = entry.map_err(|e| AccessError::Io(e.to_string()))?;
            let dir = entry.path();
            let Ok(name) = fs::read_to_string(dir.join("name")) else {
                continue;
            };
            if name.trim() != "k10temp" {
                continue;
            }
            let files = fs::read_dir(&dir).map_err(|e| AccessError::Io(e.to_string()))?;
            for f in files {
                let f = f.map_err(|e| AccessError::Io(e.to_string()))?;
                let fname = f.file_name();
                let fname = fname.to_string_lossy();
                let Some(stem) = fname.strip_suffix("_label") else {
                    continue;
                };
                if !stem.starts_with("temp") {
                    continue;
                }
                let Ok(label) = fs::read_to_string(f.path()) else {
                    continue;
                };
                if label.trim() != "Tctl" {
                    continue;
                }
                let input_path = dir.join(format!("{stem}_input"));
                let raw = read_text(&input_path)?;
                let millic = raw.trim().parse::<f64>().map_err(|e| {
                    AccessError::Malformed(format!("invalid Tctl in {}: {e}", input_path.display()))
                })?;
                let c = millic / 1000.0;
                if !c.is_finite() {
                    return Err(AccessError::Malformed(format!(
                        "non-finite Tctl in {}",
                        input_path.display()
                    )));
                }
                return Ok(c);
            }
        }

        Err(AccessError::NotPresent(
            "k10temp Tctl sensor not found under sys/class/hwmon".into(),
        ))
    }

    fn core_freq_mhz(&mut self, cpu: u32) -> Result<f64, AccessError> {
        let path = self.root.join(format!(
            "sys/devices/system/cpu/cpu{cpu}/cpufreq/scaling_cur_freq"
        ));
        let raw = read_text(&path)?;
        let khz = raw.trim().parse::<f64>().map_err(|e| {
            AccessError::Malformed(format!("invalid frequency in {}: {e}", path.display()))
        })?;
        let mhz = khz / 1000.0;
        if !mhz.is_finite() {
            return Err(AccessError::Malformed(format!(
                "non-finite frequency in {}",
                path.display()
            )));
        }
        Ok(mhz)
    }

    fn pause(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn reads_codename_and_pm_version() {
        let tmp = TempDir::new().unwrap();
        let drv = tmp.path().join("sys/kernel/ryzen_smu_drv");
        write_file(&drv.join("codename"), b"23\n");
        write_file(&drv.join("pm_table_version"), &0x00620105u32.to_le_bytes());
        write_file(&drv.join("pm_table"), &[0u8; 0x724]);

        let mut backend = SysfsBackend::new(tmp.path());
        assert_eq!(backend.codename().unwrap(), 23);
        let pm = backend.pm_table().unwrap();
        assert_eq!(pm.version, 0x00620105);
        assert_eq!(pm.bytes.len(), 0x724);
    }

    #[test]
    fn reads_identity_from_cpuinfo() {
        let tmp = TempDir::new().unwrap();
        let cpuinfo = "\
processor\t: 0
vendor_id\t: AuthenticAMD
cpu family\t: 26
model\t\t: 68
model name\t: AMD Ryzen Test 8-Core Processor
stepping\t: 0
cpu cores\t: 8

processor\t: 1
cpu family\t: 26
model\t\t: 68
model name\t: AMD Ryzen Test 8-Core Processor
stepping\t: 0
cpu cores\t: 8
";
        write_file(&tmp.path().join("proc/cpuinfo"), cpuinfo.as_bytes());
        let backend = SysfsBackend::new(tmp.path());
        let id = backend.identity().unwrap();
        assert_eq!(id.family, 26);
        assert_eq!(id.model, 68);
        assert_eq!(id.stepping, 0);
        assert_eq!(id.model_name, "AMD Ryzen Test 8-Core Processor");
        assert_eq!(id.cores, 8);
    }

    #[test]
    fn finds_tctl_by_label() {
        let tmp = TempDir::new().unwrap();
        let hwmon0 = tmp.path().join("sys/class/hwmon/hwmon0");
        write_file(&hwmon0.join("name"), b"nvme\n");
        write_file(&hwmon0.join("temp1_label"), b"Composite\n");
        write_file(&hwmon0.join("temp1_input"), b"41000\n");

        let hwmon1 = tmp.path().join("sys/class/hwmon/hwmon1");
        write_file(&hwmon1.join("name"), b"k10temp\n");
        write_file(&hwmon1.join("temp1_label"), b"Tdie\n");
        write_file(&hwmon1.join("temp1_input"), b"50000\n");
        write_file(&hwmon1.join("temp2_label"), b"Tctl\n");
        write_file(&hwmon1.join("temp2_input"), b"63500\n");

        let mut backend = SysfsBackend::new(tmp.path());
        let tctl = backend.tctl_c().unwrap();
        assert!((tctl - 63.5).abs() < 1e-6);
    }

    #[test]
    fn reads_core_freq() {
        let tmp = TempDir::new().unwrap();
        write_file(
            &tmp.path()
                .join("sys/devices/system/cpu/cpu3/cpufreq/scaling_cur_freq"),
            b"4850000\n",
        );
        let mut backend = SysfsBackend::new(tmp.path());
        let mhz = backend.core_freq_mhz(3).unwrap();
        assert!((mhz - 4850.0).abs() < 1e-6);
    }

    #[test]
    fn missing_driver_is_not_present() {
        let tmp = TempDir::new().unwrap();
        let mut backend = SysfsBackend::new(tmp.path());
        assert!(matches!(
            backend.codename(),
            Err(AccessError::NotPresent(_))
        ));
        assert!(matches!(
            backend.pm_table(),
            Err(AccessError::NotPresent(_))
        ));
        assert!(matches!(
            backend.smn_read(0x5D3BC),
            Err(AccessError::NotPresent(_))
        ));
        assert!(matches!(
            backend.command(Mailbox::Rsmu, 0xD5, [0; 6]),
            Err(AccessError::NotPresent(_))
        ));
    }

    #[test]
    fn encode_args_layout() {
        let args = [
            0x0102_0304,
            0x1112_1314,
            0x2122_2324,
            0x3132_3334,
            0x4142_4344,
            0x5152_5354,
        ];
        let encoded = encode_args(args);
        assert_eq!(&encoded[0..4], &0x0102_0304u32.to_le_bytes());
        assert_eq!(&encoded[20..24], &0x5152_5354u32.to_le_bytes());
        assert_eq!(decode_args(&encoded).unwrap(), args);
    }

    #[test]
    fn smn_read_writes_exactly_four_bytes() {
        let tmp = TempDir::new().unwrap();
        let smn_path = tmp.path().join("sys/kernel/ryzen_smu_drv/smn");
        write_file(&smn_path, &[0xAAu8; 8]);

        let mut backend = SysfsBackend::new(tmp.path());
        let val = backend.smn_read(0x0005_D3BC).unwrap();
        let raw = fs::read(&smn_path).unwrap();
        assert_eq!(raw.len(), 4);
        assert_eq!(raw, 0x0005_D3BCu32.to_le_bytes());
        assert_eq!(val, 0x0005_D3BC);
    }

    #[test]
    fn command_writes_args_and_checks_status() {
        let tmp = TempDir::new().unwrap();
        let drv = tmp.path().join("sys/kernel/ryzen_smu_drv");
        write_file(&drv.join("smu_args"), &[0u8; 24]);
        // Pre-populate rsmu_cmd with Ok (1) so reading after writing returns Ok in tempfile test.
        // Wait: writing cmd overwrites rsmu_cmd with cmd bytes, so status read sees cmd bytes!
        // Thus writing cmd=1 simulates Ok status=1 in a plain-file test, and cmd=0xFC simulates RejectedBusy.
        write_file(&drv.join("rsmu_cmd"), &1u32.to_le_bytes());

        let mut backend = SysfsBackend::new(tmp.path());
        let out = backend
            .command(Mailbox::Rsmu, 1, [0x0030_0000, 2, 3, 4, 5, 6])
            .unwrap();
        assert_eq!(out, [0x0030_0000, 2, 3, 4, 5, 6]);

        let err = backend.command(Mailbox::Rsmu, 0xFC, [0; 6]).unwrap_err();
        assert_eq!(
            err,
            AccessError::Status {
                mailbox: Mailbox::Rsmu,
                cmd: 0xFC,
                status: SmuStatus::RejectedBusy,
            }
        );
    }
}

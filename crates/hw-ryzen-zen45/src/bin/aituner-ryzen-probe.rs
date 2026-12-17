//! Read-only Ryzen SMU diagnostic probe CLI (`aituner-ryzen-probe`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use aituner_hw_ryzen_zen45::cores::CoreInfo;
use aituner_hw_ryzen_zen45::probe::{effective_uid_from_status, probe_report};
use aituner_hw_ryzen_zen45::sysfs::SysfsBackend;
use aituner_platform::Topology;
use aituner_platform_linux::SysfsTopology;
use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "aituner-ryzen-probe",
    version,
    about = "Read-only AMD Ryzen SMU diagnostic probe",
    after_help = "Stop aituner-hwd first. The ryzen_smu driver has one shared argument buffer, so a probe that runs beside the daemon can change what the daemon's command carries."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Read CPU identity, fuses, topology mapping, CO, boost, and PM table snapshot.
    Read {
        /// Sysfs/procfs root path.
        #[arg(long, value_name = "PATH", default_value = "/")]
        root: PathBuf,
    },
}

fn run_read(root: &Path, status_path: &Path) -> Result<String, (ExitCode, String)> {
    let status = fs::read_to_string(status_path).map_err(|e| {
        (
            ExitCode::from(2),
            format!(
                "aituner-ryzen-probe: cannot read {}: {e}",
                status_path.display()
            ),
        )
    })?;
    if effective_uid_from_status(&status) != Some(0) {
        return Err((
            ExitCode::from(2),
            "aituner-ryzen-probe: root privileges required (effective UID must be 0)".into(),
        ));
    }

    let core_infos_res: Result<Vec<CoreInfo>, String> = SysfsTopology::new(root)
        .physical_cores()
        .map(|cores| {
            cores
                .into_iter()
                .map(|c| CoreInfo {
                    index: c.index,
                    logical_cpus: c.logical_cpus,
                    core_id: c.core_id,
                    l3_id: c.l3_id,
                })
                .collect()
        })
        .map_err(|e| e.to_string());

    let mut backend = SysfsBackend::new(root);
    let report = probe_report(
        &mut backend,
        core_infos_res.as_deref().map_err(String::as_str),
    );
    serde_json::to_string_pretty(&report).map_err(|e| {
        (
            ExitCode::FAILURE,
            format!("aituner-ryzen-probe: JSON error: {e}"),
        )
    })
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Read { root } => match run_read(&root, Path::new("/proc/self/status")) {
            Ok(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            Err((code, msg)) => {
                eprintln!("{msg}");
                code
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn probe_cli_parses_read_default_and_custom_root_and_rejects_write() {
        let cli = Cli::try_parse_from(["aituner-ryzen-probe", "read"]).expect("read parses");
        match cli.command {
            Command::Read { root } => assert_eq!(root, PathBuf::from("/")),
        }

        let cli_custom =
            Cli::try_parse_from(["aituner-ryzen-probe", "read", "--root", "/tmp/fake"])
                .expect("read --root parses");
        match cli_custom.command {
            Command::Read { root } => assert_eq!(root, PathBuf::from("/tmp/fake")),
        }

        assert!(Cli::try_parse_from(["aituner-ryzen-probe", "write"]).is_err());
        assert!(Cli::try_parse_from(["aituner-ryzen-probe"]).is_err());
    }

    #[test]
    fn probe_help_says_to_stop_the_daemon_first() {
        use clap::CommandFactory;
        let help = Cli::command().render_help().to_string();
        assert!(help.contains("Stop aituner-hwd first"), "{help}");
    }

    #[test]
    fn probe_cli_non_root_exits_2() {
        let tmp = TempDir::new().unwrap();
        let status_path = tmp.path().join("status");
        write_file(
            &status_path,
            b"Name:\tprobe\nUid:\t1000\t1000\t1000\t1000\n",
        );

        let err = run_read(tmp.path(), &status_path).unwrap_err();
        assert_eq!(err.0, ExitCode::from(2));
        assert!(err.1.contains("root"));
    }

    #[test]
    fn probe_cli_root_reads_fake_sysfs_tree_and_outputs_json() {
        let tmp = TempDir::new().unwrap();
        let status_path = tmp.path().join("status");
        write_file(&status_path, b"Name:\tprobe\nUid:\t1000\t0\t0\t0\n");

        let cpuinfo = "\
processor\t: 0
cpu family\t: 26
model\t\t: 68
model name\t: AMD Ryzen Test 8-Core Processor
stepping\t: 0
cpu cores\t: 1
";
        write_file(&tmp.path().join("proc/cpuinfo"), cpuinfo.as_bytes());
        let drv = tmp.path().join("sys/kernel/ryzen_smu_drv");
        write_file(&drv.join("codename"), b"23\n");
        write_file(&drv.join("pm_table_version"), &0x00620105u32.to_le_bytes());
        write_file(&drv.join("pm_table"), &[0u8; 0x724]);

        let json = run_read(tmp.path(), &status_path).expect("json report");
        assert!(json.contains("AMD Ryzen Test 8-Core Processor"));
        assert!(json.contains("GraniteRidge"));
    }
}

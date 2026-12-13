//! Read-only fan hardware report (`aituner-fan-probe`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use aituner_hw_hwmon_fan::report::fan_report;

const USAGE: &str = "usage: aituner-fan-probe [--root <PATH>]";

fn parse_root(args: Vec<OsString>) -> Result<PathBuf, &'static str> {
    match args.as_slice() {
        [] => Ok(PathBuf::from("/")),
        [flag, path] if flag == "--root" => Ok(PathBuf::from(path)),
        _ => Err(USAGE),
    }
}

fn run(root: &Path) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(&fan_report(root))
}

fn main() -> ExitCode {
    let root = match parse_root(std::env::args_os().skip(1).collect()) {
        Ok(root) => root,
        Err(usage) => {
            eprintln!("{usage}");
            return ExitCode::from(2);
        }
    };
    match run(&root) {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("aituner-fan-probe: JSON error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    #[test]
    fn root_defaults_to_the_system_and_can_be_moved() {
        assert_eq!(parse_root(args(&[])), Ok(PathBuf::from("/")));
        assert_eq!(
            parse_root(args(&["--root", "/tmp/fake"])),
            Ok(PathBuf::from("/tmp/fake"))
        );
        for bad in [
            &["--root"][..],
            &["write"][..],
            &["--root", "a", "b"][..],
            &["--other", "a"][..],
        ] {
            assert!(parse_root(args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn report_is_written_as_json() {
        let dir = tempfile::tempdir().unwrap();
        let dmi = dir.path().join("sys/class/dmi/id");
        fs::create_dir_all(&dmi).unwrap();
        fs::write(dmi.join("board_vendor"), "Test Boards Inc.\n").unwrap();
        fs::write(dmi.join("board_name"), "TEST-BOARD X1\n").unwrap();

        let json: serde_json::Value = serde_json::from_str(&run(dir.path()).unwrap()).unwrap();
        assert_eq!(json["hardware_id"], "board:test_boards_inc:test_board_x1");
        assert_eq!(json["drivers"][0]["name"], "nct6775");
        assert_eq!(json["drivers"][0]["on_disk"], serde_json::Value::Null);
        assert_eq!(json["chips"], serde_json::json!([]));
    }
}

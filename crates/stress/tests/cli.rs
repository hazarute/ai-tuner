//! End-to-end checks of the built `aituner-stress` binary.

use std::process::Command;

fn stress() -> Command {
    Command::new(env!("CARGO_BIN_EXE_aituner-stress"))
}

#[test]
fn single_core_light_reports_clean_json() {
    let out = stress()
        .args(["single-core-light", "--seconds", "1", "--cpu", "0"])
        .output()
        .expect("binary runs");
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8(out.stdout).expect("utf-8");
    assert_eq!(stdout.trim_end().lines().count(), 1, "one JSON line");
    let json: serde_json::Value = serde_json::from_str(stdout.trim_end()).expect("json");
    assert_eq!(json["pattern"]["kind"], "single_core_light");
    assert_eq!(json["pattern"]["cpu"], 0);
    assert!(json["ran_ms"].as_u64().expect("ran_ms") >= 900);
    assert!(json["iterations"].as_u64().expect("iterations") > 0);
    assert_eq!(json["mismatch_count"], 0);
    assert_eq!(json["mismatches"], serde_json::json!([]));
}

#[test]
fn usage_errors_exit_with_2() {
    let out = stress()
        .args(["single-core-light", "--seconds", "1"])
        .output()
        .expect("binary runs");
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
}

#[test]
fn nonexistent_cpu_exits_with_2() {
    let out = stress()
        .args(["single-core-light", "--seconds", "1", "--cpu", "4294967295"])
        .output()
        .expect("binary runs");
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(!out.stderr.is_empty());
}

//! Phase-G flag-completion tests for `create` / `import` / `export` (C
//! `zpool` flag parity).
//!
//! Each test runs in wire mode (no `OFS_ROOT`) with `--json`, so the command
//! emits its `CommandDescriptor` — the payload is the contract the engine /
//! FUSE backend will consume. These pin the Phase-G completion criteria
//! (plan 80):
//!
//! * `opool create -R /alt tank /dev/sda` → payload `altroot == "/alt"`
//! * `opool import -x pool2 tank`          → payload `exclude == ["pool2"]`
//! * `opool export -l tank`                → payload `load_keys == true`
//!
//! The engine deliberately leaves these flag *behaviors* to the backend; these
//! tests pin the *CLI surface* — flag parsing + the descriptor it emits.

use std::process::Command;

fn exe() -> &'static str {
    env!("CARGO_BIN_EXE_opool")
}

/// Run `opool` in wire mode (no `OFS_ROOT`) with the given args.
fn opool(args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(exe());
    cmd.args(args);
    cmd.env_remove("OFS_ROOT");
    cmd.output()
        .unwrap_or_else(|e| panic!("failed to run opool: {e}"))
}

/// Run `opool --json <args…>` (wire mode) and parse the emitted descriptor.
fn json_of(args: &[&str]) -> serde_json::Value {
    let all: Vec<&str> = std::iter::once("--json")
        .chain(args.iter().copied())
        .collect();
    let got = opool(&all);
    assert!(
        got.status.success(),
        "opool {} failed: {}",
        all.join(" "),
        String::from_utf8_lossy(&got.stderr)
    );
    serde_json::from_slice(&got.stdout).unwrap_or_else(|e| {
        panic!(
            "opool {} must emit valid JSON: {e}\n{}",
            all.join(" "),
            String::from_utf8_lossy(&got.stdout)
        )
    })
}

// ── create ────────────────────────────────────────────────────────────────

#[test]
fn create_altroot_is_in_the_payload() {
    let v = json_of(&["create", "-R", "/alt", "tank", "/dev/sda"]);
    assert_eq!(v["command"], "PoolCreate");
    assert_eq!(v["payload"]["name"], "tank");
    assert_eq!(v["payload"]["altroot"], "/alt");
}

#[test]
fn create_mntopts_is_in_the_payload() {
    let v = json_of(&["create", "-m", "noatime", "tank", "/dev/sda"]);
    assert_eq!(v["payload"]["mntopts"], "noatime");
}

// ── import ────────────────────────────────────────────────────────────────

#[test]
fn import_exclude_is_in_the_payload() {
    let v = json_of(&["import", "-x", "pool2", "tank"]);
    assert_eq!(v["command"], "PoolImport");
    assert_eq!(v["payload"]["name"], "tank");
    assert_eq!(v["payload"]["exclude"][0], "pool2");
}

#[test]
fn import_load_keys_is_in_the_payload() {
    let v = json_of(&["import", "-l", "tank"]);
    assert_eq!(v["payload"]["load_keys"], true);
}

#[test]
fn import_props_are_in_the_payload() {
    let v = json_of(&["import", "-o", "compression=lz4", "tank"]);
    assert_eq!(v["payload"]["props"][0], "compression=lz4");
}

// ── export ────────────────────────────────────────────────────────────────

#[test]
fn export_load_keys_is_in_the_payload() {
    let v = json_of(&["export", "-l", "tank"]);
    assert_eq!(v["command"], "PoolExport");
    assert_eq!(v["payload"]["names"][0], "tank");
    assert_eq!(v["payload"]["load_keys"], true);
}

#[test]
fn export_exclude_and_altroot_are_in_the_payload() {
    let v = json_of(&["export", "-x", "pool2", "-R", "/alt", "tank"]);
    assert_eq!(v["payload"]["exclude"][0], "pool2");
    assert_eq!(v["payload"]["altroot"], "/alt");
}

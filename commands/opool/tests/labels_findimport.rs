//! End-to-end tests for the `opool labels` diagnostic (C `zpool labels`) and
//! the `opool findimport` alias (C `zpool findimport`, a deprecated alias of
//! `zpool import` list mode).
//!
//! Self-contained: a real pool is created in engine mode (`OFS_ROOT` → a
//! tempdir) over a file-image vdev, then its four labels are dumped. No live
//! OpenZFS is needed.

use std::fs::File;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::process::Command;

fn exe() -> &'static str {
    env!("CARGO_BIN_EXE_opool")
}

fn opool(root: Option<&Path>, args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new(exe());
    cmd.args(args);
    if let Some(r) = root {
        cmd.env("OFS_ROOT", r);
    } else {
        cmd.env_remove("OFS_ROOT");
    }
    cmd.output()
        .unwrap_or_else(|e| panic!("failed to run opool: {e}"))
}

/// A 128 MiB sparse file image to use as a single-disk vdev.
fn make_vdev(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("tank0.img");
    let mut f = File::options()
        .create(true)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    f.set_len(128 * 1024 * 1024).unwrap();
    let _ = f.seek(SeekFrom::Start(0));
    path
}

/// `opool labels` dumps the pool's four labels: the C header, each device's
/// per-label config, and the uberblock written by `opool create`.
#[test]
fn labels_dumps_config_and_uberblock() {
    let dir = tempfile::tempdir().unwrap();
    let img = make_vdev(dir.path());

    let create = opool(Some(dir.path()), &["create", "tank", img.to_str().unwrap()]);
    assert!(
        create.status.success(),
        "create failed: {} {}",
        String::from_utf8_lossy(&create.stdout),
        String::from_utf8_lossy(&create.stderr)
    );

    let labels = opool(Some(dir.path()), &["labels", "tank", img.to_str().unwrap()]);
    assert!(
        labels.status.success(),
        "labels failed: {}",
        String::from_utf8_lossy(&labels.stderr)
    );
    let out = String::from_utf8_lossy(&labels.stdout);
    assert!(out.contains("Labels for tank:"), "missing header: {out}");
    assert!(
        out.contains(&format!("device: {}", img.display())),
        "missing device: {out}"
    );
    // All four labels are reported (even if some carry no uberblock yet).
    for l in 0..4u64 {
        assert!(
            out.contains(&format!("label {l}:")),
            "missing label {l}: {out}"
        );
    }
    // `opool create` config-syncs the MOS, so the labels carry a valid
    // uberblock (magic 0x00bab10c) and its txg.
    assert!(
        out.contains("magic:      0x00bab10c"),
        "missing uberblock magic: {out}"
    );
    assert!(out.contains("config:"), "missing config section: {out}");

    // JSON mode is a valid, parseable document keyed by device path.
    let json = opool(
        Some(dir.path()),
        &["--json", "labels", "tank", img.to_str().unwrap()],
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&json.stdout).expect("labels --json must be valid JSON");
    assert_eq!(parsed["pool"], "tank");
    assert!(
        parsed.get(img.to_str().unwrap()).is_some(),
        "JSON missing device key"
    );
}

/// A device that cannot be read is an error (unlike the lenient `tryimport`
/// scan): non-zero exit and a message naming the device.
#[test]
fn labels_missing_device_is_error() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("does-not-exist.img");
    let out = opool(
        Some(dir.path()),
        &["labels", "tank", missing.to_str().unwrap()],
    );
    assert!(!out.status.success(), "missing device should fail");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("cannot read labels of"),
        "expected a 'cannot read labels of' message, got: {err}"
    );
}

/// `opool findimport` is a deprecated alias of `opool tryimport` (C
/// `zpool findimport` == `zpool import` list mode): identical behaviour on an
/// empty probe directory (C parity: "no pools available to import", rc 0).
#[test]
fn findimport_is_an_alias_of_tryimport() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_str().unwrap();

    let fi = opool(Some(dir.path()), &["findimport", "-d", d]);
    let ti = opool(Some(dir.path()), &["tryimport", "-d", d]);

    // Both report no importable pools (rc 0, C parity).
    assert_eq!(fi.status.code(), Some(0), "findimport rc");
    assert_eq!(ti.status.code(), Some(0), "tryimport rc");
    // And the stderr is byte-identical — the alias delegates to the same handler.
    assert_eq!(
        String::from_utf8_lossy(&fi.stderr),
        String::from_utf8_lossy(&ti.stderr),
        "findimport and tryimport must agree"
    );
    assert!(
        String::from_utf8_lossy(&fi.stderr).contains("no pools available to import"),
        "expected C parity message"
    );
}

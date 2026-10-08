//! Phase-C completion test for `opool labelclear` (C `zpool labelclear`):
//! zero a leaf device's four ZFS labels so it can host a fresh pool.
//!
//! Self-contained: a real pool is created in engine mode (`OFS_ROOT` → a
//! tempdir) over a file-image vdev, its four labels are confirmed to carry a
//! config + a valid uberblock, then `labelclear` is run and the labels are
//! confirmed to be wiped. No live OpenZFS is needed.

use std::fs::File;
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
    let path = dir.join("lc0.img");
    let f = File::options()
        .create(true)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    f.set_len(128 * 1024 * 1024).unwrap();
    path
}

/// `opool labelclear` wipes all four labels: before, the pool's labels carry a
/// config nvlist and a valid uberblock (magic `0x00bab10c`); after, every
/// label has neither — C `zpool labelclear` zeroes the four label slots.
#[test]
fn labelclear_wipes_all_four_labels() {
    let dir = tempfile::tempdir().unwrap();
    let img = make_vdev(dir.path());
    let img_s = img.to_str().unwrap();

    // Create the pool so the labels carry a real config + uberblock.
    let create = opool(Some(dir.path()), &["create", "tank", img_s]);
    assert!(
        create.status.success(),
        "create failed: {} {}",
        String::from_utf8_lossy(&create.stdout),
        String::from_utf8_lossy(&create.stderr)
    );

    // Pre-state: the labels carry a config and a valid uberblock.
    let before = opool(Some(dir.path()), &["--json", "labels", "tank", img_s]);
    assert!(
        before.status.success(),
        "labels (pre) failed: {}",
        String::from_utf8_lossy(&before.stderr)
    );
    let before_text = String::from_utf8_lossy(&before.stdout).into_owned();
    let before: serde_json::Value = serde_json::from_slice(&before.stdout).expect("valid JSON");
    assert!(
        before_text.contains("0x00bab10c"),
        "pre-state should carry a valid uberblock: {before_text}"
    );
    let before_labels = before[img_s].as_array().expect("4 labels");
    assert!(
        before_labels.iter().any(|l| l["config"].is_object()),
        "pre-state should carry a config"
    );

    // Clear the labels (a plain device op — no pool is opened or required).
    let clear = opool(Some(dir.path()), &["labelclear", img_s]);
    assert!(
        clear.status.success(),
        "labelclear failed: {}",
        String::from_utf8_lossy(&clear.stderr)
    );

    // Post-state: every label is wiped — no config, no valid uberblock.
    let after = opool(Some(dir.path()), &["--json", "labels", "tank", img_s]);
    assert!(
        after.status.success(),
        "labels (post) failed: {}",
        String::from_utf8_lossy(&after.stderr)
    );
    let after_text = String::from_utf8_lossy(&after.stdout).into_owned();
    let after: serde_json::Value = serde_json::from_slice(&after.stdout).expect("valid JSON");
    assert!(
        !after_text.contains("0x00bab10c"),
        "post-state uberblocks should be gone: {after_text}"
    );
    let after_labels = after[img_s].as_array().expect("4 labels");
    assert_eq!(after_labels.len(), 4);
    for label in after_labels {
        assert!(
            label["config"].is_null(),
            "post-state config should be null: {label:?}"
        );
    }
}

/// `opool labelclear` on a device that cannot be opened is an error: non-zero
/// exit and a message naming the device.
#[test]
fn labelclear_missing_device_is_error() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("does-not-exist.img");
    let out = opool(Some(dir.path()), &["labelclear", missing.to_str().unwrap()]);
    assert!(!out.status.success(), "missing device should fail");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("cannot clear labels of"),
        "expected a 'cannot clear labels of' message, got: {err}"
    );
}

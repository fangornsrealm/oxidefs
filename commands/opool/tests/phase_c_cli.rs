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

/// A 128 MiB sparse file image to use as a disk vdev.
fn make_vdev(dir: &Path, name: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    let f = File::options()
        .create(true)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    f.set_len(128 * 1024 * 1024).unwrap();
    path
}

fn assert_ok(out: &std::process::Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `opool labelclear` wipes all four labels: before, the pool's labels carry a
/// config nvlist and a valid uberblock (magic `0x00bab10c`); after, every
/// label has neither — C `zpool labelclear` zeroes the four label slots.
#[test]
fn labelclear_wipes_all_four_labels() {
    let dir = tempfile::tempdir().unwrap();
    let img = make_vdev(dir.path(), "lc0.img");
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

/// `opool detach` (C `zpool detach`): attach a second leg to a single-disk
/// pool, settle the attach RESILVER (C `zpool attach` runs one; K7-D8's
/// `opool wait` drives it to completion), then detach the leg — the pool
/// collapses back to a single disk (`status` names only the survivor), the
/// detached leg's labels are cleared (the device is freed), and a
/// *subsequent* `opool status` still re-imports the pool (the registry no
/// longer lists the freed leg).
#[test]
fn detach_collapses_mirror_to_single() {
    let dir = tempfile::tempdir().unwrap();
    let img0 = make_vdev(dir.path(), "dt0.img");
    let img1 = make_vdev(dir.path(), "dt1.img");
    let s0 = img0.to_str().unwrap();
    let s1 = img1.to_str().unwrap();

    // A single-disk pool, then a second leg attached — a two-leg mirror once
    // the attach RESILVER settles.
    assert_ok(&opool(Some(dir.path()), &["create", "tank", s0]), "create");
    assert_ok(
        &opool(Some(dir.path()), &["attach", "tank", s0, s1]),
        "attach",
    );
    assert_ok(&opool(Some(dir.path()), &["wait", "tank"]), "wait");

    // The pool is a two-leg mirror: both legs named in the tree.
    let mirror = opool(Some(dir.path()), &["status", "tank"]);
    assert_ok(&mirror, "status (mirror)");
    let mirror_text = String::from_utf8_lossy(&mirror.stdout);
    assert!(
        mirror_text.contains(s0),
        "original leg present: {mirror_text}"
    );
    assert!(mirror_text.contains(s1), "fresh leg present: {mirror_text}");

    // Detach the fresh leg: mirror → single disk.
    assert_ok(&opool(Some(dir.path()), &["detach", "tank", s1]), "detach");

    // A *subsequent* invocation re-imports the pool fine (the registry no
    // longer lists the freed leg) and shows only the surviving disk.
    let single = opool(Some(dir.path()), &["status", "tank"]);
    assert_ok(&single, "status (single)");
    let single_text = String::from_utf8_lossy(&single.stdout);
    assert!(single_text.contains(s0), "survivor named: {single_text}");
    assert!(
        !single_text.contains(s1),
        "the freed leg is gone from the tree: {single_text}"
    );

    // The detached leg's labels are wiped (the device is freed — C `zpool
    // detach` unlabels the leg).
    let labels = opool(Some(dir.path()), &["--json", "labels", "tank", s1]);
    assert_ok(&labels, "labels (detached leg)");
    let labels_text = String::from_utf8_lossy(&labels.stdout);
    assert!(
        !labels_text.contains("0x00bab10c"),
        "the detached leg's uberblocks should be gone: {labels_text}"
    );
}

/// `opool detach` with an unknown leg path is an error: non-zero exit and a
/// message naming the pool (C's `zpool detach` target miss).
#[test]
fn detach_unknown_leg_is_error() {
    let dir = tempfile::tempdir().unwrap();
    let img0 = make_vdev(dir.path(), "du0.img");
    let s0 = img0.to_str().unwrap();

    assert_ok(&opool(Some(dir.path()), &["create", "tank", s0]), "create");

    // A single-disk top has no detachable leg — refused (C ENOTSUP).
    let out = opool(Some(dir.path()), &["detach", "tank", s0]);
    assert!(
        !out.status.success(),
        "detach of a non-mirror top should fail"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("tank"),
        "expected the pool name in the error, got: {err}"
    );
}

/// `opool replace` (C `zpool replace`): replace a single-disk pool's disk
/// with a new one. C runs a RESILVER: until it settles, `status` names BOTH
/// disks under a `replacing` top (the new leg is still unreplicated). After
/// the RESILVER settles (`opool wait`, K7-D8) the pool is a single disk
/// again — `status` names the new disk (not the old one), the old disk's
/// labels are cleared (the device is freed), and a *subsequent* `opool
/// status` still re-imports the pool (the registry now lists the new disk,
/// not the freed one).
#[test]
fn replace_single_disk_swaps_the_top() {
    let dir = tempfile::tempdir().unwrap();
    let img0 = make_vdev(dir.path(), "rp0.img");
    let img1 = make_vdev(dir.path(), "rp1.img");
    let s0 = img0.to_str().unwrap();
    let s1 = img1.to_str().unwrap();

    assert_ok(&opool(Some(dir.path()), &["create", "tank", s0]), "create");

    // Replace the pool's single disk with a new one (starts a RESILVER).
    assert_ok(
        &opool(Some(dir.path()), &["replace", "tank", s0, s1]),
        "replace",
    );

    // Mid-RESILVER, C `zpool status` names both disks under the `replacing`
    // top.
    let replacing = opool(Some(dir.path()), &["status", "tank"]);
    assert_ok(&replacing, "status (replacing)");
    let replacing_text = String::from_utf8_lossy(&replacing.stdout);
    assert!(
        replacing_text.contains(s0),
        "original disk present: {replacing_text}"
    );
    assert!(
        replacing_text.contains(s1),
        "fresh disk present: {replacing_text}"
    );

    // Settle the RESILVER (K7-D8, C `zpool wait`).
    assert_ok(&opool(Some(dir.path()), &["wait", "tank"]), "wait");

    // A *subsequent* invocation re-imports the pool fine (the registry now
    // lists the new disk) and shows only the new disk.
    let single = opool(Some(dir.path()), &["status", "tank"]);
    assert_ok(&single, "status (replaced)");
    let single_text = String::from_utf8_lossy(&single.stdout);
    assert!(
        single_text.contains(s1),
        "the new disk is named: {single_text}"
    );
    assert!(
        !single_text.contains(s0),
        "the old disk is gone from the tree: {single_text}"
    );

    // The old disk's labels are wiped (the device is freed — C `zpool
    // replace` unlabels the replaced disk).
    let labels = opool(Some(dir.path()), &["--json", "labels", "tank", s0]);
    assert_ok(&labels, "labels (old disk)");
    let labels_text = String::from_utf8_lossy(&labels.stdout);
    assert!(
        !labels_text.contains("0x00bab10c"),
        "the replaced disk's uberblocks should be gone: {labels_text}"
    );
}

/// `opool replace` with an unknown old-device path is an error: non-zero
/// exit and a message naming the pool (C's `zpool replace` target miss).
#[test]
fn replace_unknown_old_device_is_error() {
    let dir = tempfile::tempdir().unwrap();
    let img0 = make_vdev(dir.path(), "ru0.img");
    let img1 = make_vdev(dir.path(), "ru1.img");
    let s0 = img0.to_str().unwrap();
    let s1 = img1.to_str().unwrap();

    assert_ok(&opool(Some(dir.path()), &["create", "tank", s0]), "create");

    // No vdev with this path is in the pool — refused (C EINVAL).
    let out = opool(
        Some(dir.path()),
        &["replace", "tank", "no-such-disk.img", s1],
    );
    assert!(
        !out.status.success(),
        "replace of an unknown old device should fail"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("tank"),
        "expected the pool name in the error, got: {err}"
    );

    // The pool is untouched and still importable with its disk intact.
    let still = opool(Some(dir.path()), &["status", "tank"]);
    assert_ok(&still, "status (still importable)");
    let still_text = String::from_utf8_lossy(&still.stdout);
    assert!(still_text.contains(s0), "disk intact: {still_text}");
}

/// `opool remove` (C `zpool remove`): add a second top-level vdev to a
/// pool, then remove it — `status` names only the original top, the removed
/// top's labels are cleared (the device is freed), and a *subsequent*
/// `opool status` still re-imports the pool (the registry no longer lists the
/// freed top).
#[test]
fn remove_drops_the_added_top() {
    let dir = tempfile::tempdir().unwrap();
    let img0 = make_vdev(dir.path(), "rm0.img");
    let img1 = make_vdev(dir.path(), "rm1.img");
    let s0 = img0.to_str().unwrap();
    let s1 = img1.to_str().unwrap();

    // A single-disk pool, then a second top added (C `zpool add` → K7-4).
    assert_ok(&opool(Some(dir.path()), &["create", "tank", s0]), "create");
    assert_ok(&opool(Some(dir.path()), &["add", "tank", s1]), "add");

    // Both tops are named in the tree.
    let two = opool(Some(dir.path()), &["status", "tank"]);
    assert_ok(&two, "status (two tops)");
    let two_text = String::from_utf8_lossy(&two.stdout);
    assert!(two_text.contains(s0), "original top present: {two_text}");
    assert!(two_text.contains(s1), "added top present: {two_text}");

    // Remove the added top.
    assert_ok(&opool(Some(dir.path()), &["remove", "tank", s1]), "remove");

    // A *subsequent* invocation re-imports the pool fine (the registry no
    // longer lists the freed top) and shows only the original disk.
    let single = opool(Some(dir.path()), &["status", "tank"]);
    assert_ok(&single, "status (single)");
    let single_text = String::from_utf8_lossy(&single.stdout);
    assert!(
        single_text.contains(s0),
        "original top named: {single_text}"
    );
    assert!(
        !single_text.contains(s1),
        "the removed top is gone from the tree: {single_text}"
    );

    // The removed top's labels are wiped (the device is freed — C `zpool
    // remove` unlabels the freed leaves).
    let labels = opool(Some(dir.path()), &["--json", "labels", "tank", s1]);
    assert_ok(&labels, "labels (removed top)");
    let labels_text = String::from_utf8_lossy(&labels.stdout);
    assert!(
        !labels_text.contains("0x00bab10c"),
        "the removed top's uberblocks should be gone: {labels_text}"
    );
}

/// `opool remove` of the pool's only top (the data-holding top) is refused:
/// a pool without any vdev is a destroyed pool, not a removed one (C `zpool
/// remove` ENOTSUP).
#[test]
fn remove_refuses_the_last_top() {
    let dir = tempfile::tempdir().unwrap();
    let img0 = make_vdev(dir.path(), "rl0.img");
    let s0 = img0.to_str().unwrap();

    assert_ok(&opool(Some(dir.path()), &["create", "tank", s0]), "create");

    // The single top holds the pool's data — removing it is refused.
    let out = opool(Some(dir.path()), &["remove", "tank", s0]);
    assert!(!out.status.success(), "removing the last top should fail");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("tank"),
        "expected the pool name in the error, got: {err}"
    );

    // The pool is untouched and still importable with its top intact.
    let still = opool(Some(dir.path()), &["status", "tank"]);
    assert_ok(&still, "status (still importable)");
    let still_text = String::from_utf8_lossy(&still.stdout);
    assert!(still_text.contains(s0), "top intact: {still_text}");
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

/// `opool split` (C `zpool split`): split a pool's two-leg mirror into two
/// independent single-disk pools — the original pool keeps its first leg (and
/// its identity); the second leg becomes a fresh pool `tank2` over the same
/// data. A *subsequent* `opool status` of either pool re-imports it over
/// exactly its own device, and the split leg's labels carry the new pool's
/// identity. (C `zpool attach` runs a RESILVER, so the attach is settled
/// with `opool wait` — K7-D8 — before the split.)
#[test]
fn split_creates_two_pools() {
    let dir = tempfile::tempdir().unwrap();
    let img0 = make_vdev(dir.path(), "sp0.img");
    let img1 = make_vdev(dir.path(), "sp1.img");
    let s0 = img0.to_str().unwrap();
    let s1 = img1.to_str().unwrap();

    // A single-disk pool, then a second leg attached — a two-leg mirror once
    // the attach RESILVER settles.
    assert_ok(&opool(Some(dir.path()), &["create", "tank", s0]), "create");
    assert_ok(
        &opool(Some(dir.path()), &["attach", "tank", s0, s1]),
        "attach",
    );
    assert_ok(&opool(Some(dir.path()), &["wait", "tank"]), "wait");

    // The pool is a two-leg mirror: both legs named in the tree.
    let mirror = opool(Some(dir.path()), &["status", "tank"]);
    assert_ok(&mirror, "status (mirror)");
    let mirror_text = String::from_utf8_lossy(&mirror.stdout);
    assert!(
        mirror_text.contains(s0),
        "original leg present: {mirror_text}"
    );
    assert!(mirror_text.contains(s1), "fresh leg present: {mirror_text}");

    // Split the mirror into two pools.
    assert_ok(
        &opool(Some(dir.path()), &["split", "tank", "tank2"]),
        "split",
    );

    // The original pool is now a single disk (s0, not s1).
    let single = opool(Some(dir.path()), &["status", "tank"]);
    assert_ok(&single, "status (tank single)");
    let single_text = String::from_utf8_lossy(&single.stdout);
    assert!(single_text.contains(s0), "survivor named: {single_text}");
    assert!(
        !single_text.contains(s1),
        "the split leg is gone from the original pool: {single_text}"
    );

    // The new pool imports over the split leg (s1, not s0).
    let fresh = opool(Some(dir.path()), &["status", "tank2"]);
    assert_ok(&fresh, "status (tank2)");
    let fresh_text = String::from_utf8_lossy(&fresh.stdout);
    assert!(fresh_text.contains(s1), "split leg named: {fresh_text}");
    assert!(
        !fresh_text.contains(s0),
        "the original leg is not in the new pool: {fresh_text}"
    );

    // The split leg's labels now carry the NEW pool's identity (config name
    // "tank2"), while the surviving leg keeps the original pool's identity.
    let labels1 = opool(Some(dir.path()), &["--json", "labels", "tank2", s1]);
    assert_ok(&labels1, "labels (split leg)");
    let labels1: serde_json::Value = serde_json::from_slice(&labels1.stdout).expect("valid JSON");
    let leg_labels = labels1[s1].as_array().expect("4 labels");
    assert!(
        leg_labels.iter().any(|l| l["config"]["name"] == "tank2"),
        "the split leg's labels should name the new pool: {labels1:?}"
    );

    let labels0 = opool(Some(dir.path()), &["--json", "labels", "tank", s0]);
    assert_ok(&labels0, "labels (survivor)");
    let labels0: serde_json::Value = serde_json::from_slice(&labels0.stdout).expect("valid JSON");
    let surv_labels = labels0[s0].as_array().expect("4 labels");
    assert!(
        surv_labels.iter().any(|l| l["config"]["name"] == "tank"),
        "the surviving leg's labels should still name the original pool: {labels0:?}"
    );
}

/// `opool split` into a name that is already a registered pool is refused
/// (C `zpool split` EEXIST): non-zero exit and a message naming the existing
/// pool — and the original mirror pool is untouched.
#[test]
fn split_existing_newpool_is_error() {
    let dir = tempfile::tempdir().unwrap();
    let img0 = make_vdev(dir.path(), "se0.img");
    let img1 = make_vdev(dir.path(), "se1.img");
    let img2 = make_vdev(dir.path(), "se2.img");
    let s0 = img0.to_str().unwrap();
    let s1 = img1.to_str().unwrap();
    let s2 = img2.to_str().unwrap();

    // A two-leg mirror pool "tank", plus a separate pool "tank2".
    assert_ok(
        &opool(Some(dir.path()), &["create", "tank", s0]),
        "create tank",
    );
    assert_ok(
        &opool(Some(dir.path()), &["attach", "tank", s0, s1]),
        "attach",
    );
    assert_ok(
        &opool(Some(dir.path()), &["create", "tank2", s2]),
        "create tank2",
    );

    // "tank2" is already a pool — the split is refused (C EEXIST).
    let out = opool(Some(dir.path()), &["split", "tank", "tank2"]);
    assert!(
        !out.status.success(),
        "split into an existing pool should fail"
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("tank2"),
        "expected the existing pool name in the error, got: {err}"
    );

    // The original mirror pool is untouched and still a two-leg mirror.
    let still = opool(Some(dir.path()), &["status", "tank"]);
    assert_ok(&still, "status (tank untouched)");
    let still_text = String::from_utf8_lossy(&still.stdout);
    assert!(still_text.contains(s0), "original leg intact: {still_text}");
    assert!(still_text.contains(s1), "fresh leg intact: {still_text}");
}

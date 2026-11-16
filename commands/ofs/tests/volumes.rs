//! O16 (zvol) CLI parity pins — `ofs create -V` / `ofs set volsize` on a
//! C-compatible SPA pool (the L4 logic bar for `99_PLAN_parity_ops_matrix.md`
//! O16). C is the fixed oracle (`zfs-2.4.4/`, file:line in each comment).
//!
//! Fixture: a 64 MiB SPA pool (a 512-byte-sector file vdev — C's
//! `vdev_file.c` ashift 9, so `spa_max_alloc` = 512) plus one plain
//! filesystem (the `set volsize` fs-type gate target):
//!
//! ```text
//! spapool      (pool head, all defaults)
//! spapool/fs   (filesystem — the volsize fs-type refusal)
//! ```
//!
//! The sizing is C-exact: `create -V -s 300k` (307200 B) → round up to a
//! multiple of the pool-aware default `volblocksize` (C `default_volblocksize`,
//! cmd/zfs/zfs_main.c:1024-1025 — the `ZVOL_DEFAULT_BLOCKSIZE` 16 KiB floor,
//! `include/sys/fs/zfs.h:1437`, doubled while `2 * tgt <= max_alloc`, never
//! clamped to the request) = **16384**, so `volsize` = 311296; and the
//! synthetic `refreservation` = C `zvol_volsize_to_reservation`
//! (lib/libzfs/libzfs_dataset.c:5590-5631, ncopies 1) = **2408448** (rendered
//! `2.30M`, the `quota`/`reservation` family nicenum — the OX `-p` surface
//! renders `volsize` / `volblocksize` raw). `set volsize` gates run in C's
//! order (multiple, then zero, `libzfs_dataset.c:1509-1543`); the grow/shrink
//! recomputes the synthetic `refreservation` (C `zfs_add_synthetic_resv`,
//! `libzfs_dataset.c:1603-1646`); the ENOSPC wordings are the C
//! `zfs_standard_error` `out of space` (`libzfs_util.c:167`, `create`) and the
//! reservation aux `size is greater than available space`
//! (`libzfs_util.c:551-556`, `set volsize`).

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use oxidefs_server::spa_engine::{RealTime, SpaPool};

const EXE: &str = env!("CARGO_BIN_EXE_ofs");
const DEV_SIZE: u64 = 64 << 20; // 64 MiB

/// Run `ofs` in engine mode rooted at `dir` (stdin nulled).
fn ofs(dir: &Path, args: &[&str]) -> Output {
    Command::new(EXE)
        .env("OFS_ROOT", dir)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|e| panic!("running `ofs {args:?}`: {e}"))
}

/// Build the SPA fixture (a 512-byte-sector file vdev → `max_alloc` 512, so
/// the pool-aware default `volblocksize` is the C 16 KiB floor).
fn make_fixture(dir: &Path) {
    let dev = dir.join("spapool.vdev");
    fs::File::create(&dev)
        .expect("create vdev")
        .set_len(DEV_SIZE)
        .expect("size vdev");
    SpaPool::create(dir, "spapool", &[dev]).expect("create spa pool");
    let mut pool = SpaPool::open(dir, "spapool").expect("open spa pool");
    pool.spa
        .create_dataset("fs", &RealTime)
        .expect("create spapool/fs");
    pool.sync().expect("sync");
}

/// rc 0 and silent (C `zfs create` / `zfs set` print nothing on success).
fn expect_success(out: &Output, args: &[&str]) {
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected rc 0 for `ofs {args:?}`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "expected no stdout for `ofs {args:?}`: {:?}",
        out.stdout
    );
    assert!(
        out.stderr.is_empty(),
        "expected no stderr for `ofs {args:?}`: {:?}",
        out.stderr
    );
}

/// rc `code`, empty stdout, and the exact single-line C-parity stderr text.
fn expect_fail(out: &Output, args: &[&str], code: i32, stderr_line: &str) {
    assert_eq!(
        out.status.code(),
        Some(code),
        "expected rc {code} for `ofs {args:?}`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "expected no stdout for `ofs {args:?}`: {:?}",
        out.stdout
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        format!("{stderr_line}\n"),
        "stderr for `ofs {args:?}`"
    );
}

/// rc 0 and the exact stdout text (the `get -H -o <field> <prop>` value pin).
fn expect_value(out: &Output, args: &[&str], stdout_text: &str) {
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected rc 0 for `ofs {args:?}`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        stdout_text,
        "stdout for `ofs {args:?}`"
    );
}

/// The value of `ds`'s `prop` row (C `zfs get -p -H -o value`).
fn value_of(dir: &Path, ds: &str, prop: &str) -> String {
    let out = ofs(dir, &["get", "-H", "-o", "value", prop, ds]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected rc 0 for `ofs get {prop} {ds}`; stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn create_volume_sizing_and_refresv() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_vol_create")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_fixture(dir);

    // C `zfs create -V -s 300k spapool/vol` (cmd/zfs/zfs_main.c:987-1272):
    // silent on success. 307200 B rounds up to a multiple of the pool-aware
    // default `volblocksize` 16384 (no clamp to the request) → volsize 311296;
    // the synthetic `refreservation` is set in the same create.
    let create = &["create", "spapool/vol", "--volume", "--size", "300k"];
    expect_success(&ofs(dir, create), create);

    // `volsize` / `volblocksize` render raw (the OX `-p` surface); the
    // `refreservation` is the `quota` / `reservation` family nicenum.
    expect_value(
        &ofs(dir, &["get", "-H", "-o", "value", "volsize", "spapool/vol"]),
        &["get", "volsize", "spapool/vol"],
        "311296\n",
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "volblocksize", "spapool/vol"],
        ),
        &["get", "volblocksize", "spapool/vol"],
        "16384\n",
    );
    // `zvol_volsize_to_reservation(311296, 16384, 1)` = 2408448 → `2.30M`.
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "refreservation", "spapool/vol"],
        ),
        &["get", "refreservation", "spapool/vol"],
        "2.30M\n",
    );
    // The dataset is a `volume` type, never a filesystem.
    expect_value(
        &ofs(dir, &["get", "-H", "-o", "value", "type", "spapool/vol"]),
        &["get", "type", "spapool/vol"],
        "volume\n",
    );
}

#[test]
fn set_volsize_gates() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_vol_set_gates")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_fixture(dir);
    let create = &["create", "spapool/vol", "--volume", "--size", "300k"];
    expect_success(&ofs(dir, create), create);

    // fs-type gate (C `zfs_prop_valid_for_type`, EZFS_PROPTYPE — the `volsize`
    // registry entry is `PROP_TYPE_VOL` only; `libzfs_dataset.c:1194`).
    expect_fail(
        &ofs(dir, &["set", "volsize=1m", "spapool/fs"]),
        &["set", "volsize=1m", "spapool/fs"],
        255,
        "cannot set property for 'spapool/fs': 'volsize' does not apply to datasets of this type",
    );

    // Non-multiple (C `libzfs_dataset.c:1517-1528`, `zfs_nicebytes` → `16K`):
    // 17408 % 16384 != 0.
    expect_fail(
        &ofs(dir, &["set", "volsize=17k", "spapool/vol"]),
        &["set", "volsize=17k", "spapool/vol"],
        255,
        "cannot set property for 'spapool/vol': 'volsize' must be a multiple of volume block size (16K)",
    );

    // Zero (C `libzfs_dataset.c:1530-1537`).
    expect_fail(
        &ofs(dir, &["set", "volsize=0", "spapool/vol"]),
        &["set", "volsize=0", "spapool/vol"],
        255,
        "cannot set property for 'spapool/vol': 'volsize' cannot be zero",
    );

    // Bad numeric value (C `zfs_nicestrtonum`; the `set` caller's rc 255).
    expect_fail(
        &ofs(dir, &["set", "volsize=abc", "spapool/vol"]),
        &["set", "volsize=abc", "spapool/vol"],
        255,
        "cannot set property for 'spapool/vol': bad numeric value 'abc'",
    );
}

#[test]
fn set_volsize_grow_shrink_roundtrip() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_vol_grow")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_fixture(dir);
    let create = &["create", "spapool/vol", "--volume", "--size", "300k"];
    expect_success(&ofs(dir, create), create);

    // Grow to 512k (524288): C `zfs set volsize` is silent; the `refreservation`
    // that was still the create-time synthetic tracks the new volsize (C
    // `zfs_add_synthetic_resv`, libzfs_dataset.c:1603-1646) → synthetic(524288)
    // = 2621440 → `2.50M`.
    expect_success(
        &ofs(dir, &["set", "volsize=512k", "spapool/vol"]),
        &["set", "volsize=512k", "spapool/vol"],
    );
    expect_value(
        &ofs(dir, &["get", "-H", "-o", "value", "volsize", "spapool/vol"]),
        &["get", "volsize", "spapool/vol"],
        "524288\n",
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "refreservation", "spapool/vol"],
        ),
        &["get", "refreservation", "spapool/vol"],
        "2.50M\n",
    );

    // Shrink back to 311296: the `refreservation` tracks it again →
    // synthetic(311296) = 2408448 → `2.30M`.
    expect_success(
        &ofs(dir, &["set", "volsize=311296", "spapool/vol"]),
        &["set", "volsize=311296", "spapool/vol"],
    );
    expect_value(
        &ofs(dir, &["get", "-H", "-o", "value", "volsize", "spapool/vol"]),
        &["get", "volsize", "spapool/vol"],
        "311296\n",
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "refreservation", "spapool/vol"],
        ),
        &["get", "refreservation", "spapool/vol"],
        "2.30M\n",
    );
}

#[test]
fn create_volume_enospc() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_vol_create_enospc")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_fixture(dir);

    // A 1 GiB volume does not fit a 64 MiB pool: C's create-path ENOSPC is
    // the generic `out of space` (`zfs_standard_error` → EZFS_NOSPC,
    // libzfs_util.c:167/463), rc 1, and leaves no volume behind (all-or-
    // nothing).
    let args = &["create", "spapool/big", "--volume", "--size", "1g"];
    expect_fail(
        &ofs(dir, args),
        args,
        1,
        "cannot create 'spapool/big': out of space",
    );
    // No volume was created (the `cannot open` missing-dataset wording).
    expect_fail(
        &ofs(dir, &["get", "volsize", "spapool/big"]),
        &["get", "volsize", "spapool/big"],
        1,
        "cannot open 'spapool/big': dataset does not exist",
    );
}

#[test]
fn set_volsize_enospc() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_vol_set_enospc")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_fixture(dir);
    let create = &["create", "spapool/vol", "--volume", "--size", "300k"];
    expect_success(&ofs(dir, create), create);

    // A grow past the pool's available space: C reports the `set volsize`
    // ENOSPC against the `refreservation` prop (C `zfs_setprop_error`,
    // libzfs_util.c:551-556), so it carries the reservation aux — NOT the
    // generic `out of space`. The volsize is restored (C cleanup,
    // libzfs_dataset.c:1871-1887).
    let args = &["set", "volsize=1g", "spapool/vol"];
    expect_fail(
        &ofs(dir, args),
        args,
        255,
        "cannot set property for 'spapool/vol': size is greater than available space",
    );
    // The volsize is unchanged (the set was rolled back).
    assert_eq!(
        value_of(dir, "spapool/vol", "volsize").trim(),
        "311296",
        "the volsize is restored after the ENOSPC set"
    );
}

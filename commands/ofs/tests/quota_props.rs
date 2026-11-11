//! K4 D10 end-to-end: the quota property family — `userquota@` /
//! `groupquota@` / `userobjquota@` / `groupobjquota@` (settable) and the
//! `*used@` counters (read-only) — routed through `ofs set` / `ofs get` to
//! the dataset's ZPL (C `zfs_valid_proplist` / `zfs_prop_get_userquota`
//! semantics): the set → get round-trip, the C `zfs set` gate wordings
//! (readonly / invalid owner / project ENOTSUP / bad value — all rc 255),
//! and the C `zfs get` fetch-failure row (`-` / `-`).
//!
//! P2.46: the dataset `reservation=` (pool-space hold with the C ENOSPC
//! set-gate, C-style `none`/nicenum render) and the plain-`quota` set gates
//! (`quota=0` refused — only `none` clears; a non-zero quota below the
//! used space refused) on the same C-wording surface.
//!
//! P2.47: the `refquota` / `refreservation` pair — C's siblings of
//! `quota` / `reservation` (`dsl_dataset_set_refquota` /
//! `dsl_dataset_set_refreservation`): the same set-gate wordings and
//! C-style `none`/nicenum render, stored in their own records (a `refquota`
//! set leaves `quota` untouched, and vice versa).
//!
//! P2.48: the `available=` reporting surface — a child's `reservation`
//! rolls up into the parent's `used` (C `dsl_dir_set_reservation_sync_impl`
//! → `dsl_dir_diduse_space_impl`), so the root's `USED` rises and `AVAIL`
//! falls by the same delta, and `none` restores both.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use oxidefs_core::Txg;
use oxidefs_server::engine::{self, Pool};

const EXE: &str = env!("CARGO_BIN_EXE_ofs");
const VDEV_SIZE: u64 = 8 << 20; // 8 MiB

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

/// A `tank/data` dataset with a formatted ZPL — the quota limits live on the
/// dataset's ZPL, not the DSL (C `zfs set userquota@…`'s target).
fn make_dataset(dir: &Path) {
    let mut pool = Pool::create(dir, "tank", VDEV_SIZE, Txg::MINIMUM).expect("create pool");
    pool.create_dataset("data", Txg::MINIMUM)
        .expect("create dataset");
    engine::zpl_create(dir, "tank/data", VDEV_SIZE, Txg::MINIMUM).expect("format zpl");
}

/// rc 0 and silent (C `zfs set`'s success path prints nothing).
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
    );
}

/// rc 0 and the exact stdout text (the `get -H -o <field>` value / source pin).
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
        "for `ofs {args:?}`"
    );
}

#[test]
fn set_get_quota_roundtrip() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_quota")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_dataset(dir);

    // Byte quota: `zfs set userquota@<uid>=<size>` (silent) → the nicenum
    // value on `get`, source `local` (C always reports a local source for
    // the quota family).
    expect_success(
        &ofs(dir, &["set", "userquota@1000=1G", "tank/data"]),
        &["set", "userquota@1000=1G"],
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "userquota@1000", "tank/data"],
        ),
        &["get", "userquota@1000"],
        "1G\n",
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "source", "userquota@1000", "tank/data"],
        ),
        &["get", "userquota@1000"],
        "local\n",
    );

    // The byte counter reads the (zero) usage — `0B`, never `none` (C
    // `zfs_prop_get_userquota`'s byte-family render).
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "userused@1000", "tank/data"],
        ),
        &["get", "userused@1000"],
        "0B\n",
    );

    // The group family and the object family (object counts render through
    // `zfs_nicenum` — `0` objects → `0`, a set count → the bare number).
    expect_success(
        &ofs(dir, &["set", "groupquota@1000=4M", "tank/data"]),
        &["set", "groupquota@1000=4M"],
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "groupquota@1000", "tank/data"],
        ),
        &["get", "groupquota@1000"],
        "4M\n",
    );
    expect_success(
        &ofs(dir, &["set", "userobjquota@1000=100", "tank/data"]),
        &["set", "userobjquota@1000=100"],
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "userobjquota@1000", "tank/data"],
        ),
        &["get", "userobjquota@1000"],
        "100\n",
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "userobjused@1000", "tank/data"],
        ),
        &["get", "userobjused@1000"],
        "0\n",
    );

    // `none` and `0` both clear the limit (the entry reads back `none`).
    expect_success(
        &ofs(dir, &["set", "userquota@1000=none", "tank/data"]),
        &["set", "userquota@1000=none"],
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "userquota@1000", "tank/data"],
        ),
        &["get", "userquota@1000"],
        "none\n",
    );
    expect_success(
        &ofs(dir, &["set", "userquota@1000=0", "tank/data"]),
        &["set", "userquota@1000=0"],
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "userquota@1000", "tank/data"],
        ),
        &["get", "userquota@1000"],
        "none\n",
    );
}

#[test]
fn set_get_dataset_quota_roundtrip() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_dataset_quota")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_dataset(dir);

    // The plain `quota` property is the dataset's space budget (C `zfs set
    // quota=`): set is silent, the budget lands on both the DSL record (the
    // property-of-record surface) and the ZPL (the ENOSPC enforcement half).
    expect_success(
        &ofs(dir, &["set", "quota=1G", "tank/data"]),
        &["set", "quota=1G"],
    );
    // `get quota` reads the DSL record (the family's C-style render —
    // `1G`, the get_full `quota  none  default` pin's non-zero sibling),
    // source `local`.
    expect_value(
        &ofs(dir, &["get", "-H", "-o", "value", "quota", "tank/data"]),
        &["get", "quota"],
        "1G\n",
    );
    expect_value(
        &ofs(dir, &["get", "-H", "-o", "source", "quota", "tank/data"]),
        &["get", "quota"],
        "local\n",
    );

    // A literal `0` is refused (C's value-decode gate: only the string
    // `none` clears the budget — `use 'none' to disable quota/refquota`,
    // rc 255).
    expect_fail(
        &ofs(dir, &["set", "quota=0", "tank/data"]),
        &["set", "quota=0"],
        255,
        "cannot set property for 'tank/data': use 'none' to disable quota/refquota",
    );

    // `quota=none` clears it: the DSL record carries 0 (rendered C-style
    // `none`, the get_full `quota  none  default` pin's non-zero sibling)
    // and the source stays `local` (C-probed: the set-none writes a local
    // 0 record).
    expect_success(
        &ofs(dir, &["set", "quota=none", "tank/data"]),
        &["set", "quota=none"],
    );
    expect_value(
        &ofs(dir, &["get", "-H", "-o", "value", "quota", "tank/data"]),
        &["get", "quota"],
        "none\n",
    );
    expect_value(
        &ofs(dir, &["get", "-H", "-o", "source", "quota", "tank/data"]),
        &["get", "quota"],
        "local\n",
    );
}

#[test]
fn set_reservation_roundtrip() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_reservation")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_dataset(dir);

    // `reservation` is the pool-space hold (C `dsl_dataset_set_reservation`):
    // set is silent, the value renders C-style (C `zfs get` non-`-p`,
    // probed: `1M`; `0` renders `none`) — the same `quota` /
    // `refquota` / `refreservation` family render, source `local`.
    expect_success(
        &ofs(dir, &["set", "reservation=1m", "tank/data"]),
        &["set", "reservation=1m"],
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "reservation", "tank/data"],
        ),
        &["get", "reservation"],
        "1M\n",
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "source", "reservation", "tank/data"],
        ),
        &["get", "reservation"],
        "local\n",
    );

    // A hold past the pool's available space is the C ENOSPC (rc 255) —
    // the 8 MiB vdev leaves no room for 999 MiB.
    expect_fail(
        &ofs(dir, &["set", "reservation=999m", "tank/data"]),
        &["set", "reservation=999m"],
        255,
        "cannot set property for 'tank/data': size is greater than available space",
    );

    // `none` releases the hold (value back to `0`, rendered C-style `none`,
    // source stays `local` — C's set-none writes a local 0 record); a
    // literal `0` is also accepted (C's quota-0 gate does not cover
    // `reservation`) and renders the same `none`.
    expect_success(
        &ofs(dir, &["set", "reservation=none", "tank/data"]),
        &["set", "reservation=none"],
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "reservation", "tank/data"],
        ),
        &["get", "reservation"],
        "none\n",
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "source", "reservation", "tank/data"],
        ),
        &["get", "reservation"],
        "local\n",
    );
    expect_success(
        &ofs(dir, &["set", "reservation=0", "tank/data"]),
        &["set", "reservation=0"],
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "reservation", "tank/data"],
        ),
        &["get", "reservation"],
        "none\n",
    );

    // Bad numeric value → the C `zfs set` wording (rc 255).
    expect_fail(
        &ofs(dir, &["set", "reservation=abc", "tank/data"]),
        &["set", "reservation=abc"],
        255,
        "cannot set property for 'tank/data': bad numeric value 'abc'",
    );
}

#[test]
fn set_reservation_rolls_up_into_parent_used() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_resrollup")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_dataset(dir);

    // `get -H -o value <prop> <ds>` as a raw u64 (the MVP renders the
    // literal form — the C `-p` is a no-op here).
    let value = |prop: &str, ds: &str| -> u64 {
        let args: Vec<&str> = ["get", "-H", "-o", "value", prop, ds].into_iter().collect();
        let out = ofs(dir, &args);
        assert_eq!(
            out.status.code(),
            Some(0),
            "expected rc 0 for `ofs {args:?}`; stderr: {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .unwrap_or_else(|e| panic!("stdout of `ofs {args:?}` is not a number: {e}"))
    };

    // Baseline: the root's used + available (raw bytes).
    let root_used0 = value("used", "tank");
    let root_avail0 = value("available", "tank");

    // A reservation on the child is a pool-space hold: C
    // `dsl_dir_set_reservation_sync_impl` rolls the delta
    // `MAX(used, new) - MAX(used, old)` into the parent's used (class
    // `DD_USED_CHILD_RSRV`), so the root's `USED` rises and its `AVAIL`
    // falls by the SAME delta (the hold covers the child's used space —
    // the delta is at most the 1 MiB hold, above 0).
    expect_success(
        &ofs(dir, &["set", "reservation=1m", "tank/data"]),
        &["set", "reservation=1m"],
    );
    let root_used1 = value("used", "tank");
    let root_avail1 = value("available", "tank");
    assert!(
        root_used1 > root_used0,
        "the child's hold charges the root's used: {root_used0} → {root_used1}"
    );
    assert!(
        root_avail1 < root_avail0,
        "the same hold leaves the root's available: {root_avail0} → {root_avail1}"
    );
    assert_eq!(
        root_used1 - root_used0,
        root_avail0 - root_avail1,
        "the used rise and the available fall are the same delta"
    );
    // The hold covers the child's used space, so the delta is at most the
    // full 1 MiB hold (and above 0).
    let delta = root_used1 - root_used0;
    assert!(
        delta > 0 && delta <= (1 << 20),
        "the delta is within (0, the 1 MiB hold]"
    );

    // `none` unwinds the rollup exactly (C: the negative delta).
    expect_success(
        &ofs(dir, &["set", "reservation=none", "tank/data"]),
        &["set", "reservation=none"],
    );
    assert_eq!(
        value("used", "tank"),
        root_used0,
        "the release restores the root's used"
    );
    assert_eq!(
        value("available", "tank"),
        root_avail0,
        "the release restores the root's available"
    );
}

#[test]
fn set_refquota_roundtrip() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_refquota")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_dataset(dir);

    // `refquota` is the dataset's referenced-space budget (C `zfs set
    // refquota=` → `dsl_dataset_set_refquota`): a *separate store* from
    // `quota` (C `dsl_dir_set_quota`), but the same C-style nicenum/`none`
    // render (all four are the C `ZPROP_IN64` quota family).
    expect_success(
        &ofs(dir, &["set", "refquota=1G", "tank/data"]),
        &["set", "refquota=1G"],
    );
    expect_value(
        &ofs(dir, &["get", "-H", "-o", "value", "refquota", "tank/data"]),
        &["get", "refquota"],
        "1G\n",
    );
    expect_value(
        &ofs(dir, &["get", "-H", "-o", "source", "refquota", "tank/data"]),
        &["get", "refquota"],
        "local\n",
    );
    // `quota` is a distinct store: untouched by the `refquota` set, still
    // `0` (rendered C-style `none`, the get_full `quota  none  default`
    // pin's sibling).
    expect_value(
        &ofs(dir, &["get", "-H", "-o", "value", "quota", "tank/data"]),
        &["get", "quota"],
        "none\n",
    );

    // A literal `0` is refused (C's value-decode gate: only the string
    // `none` clears the budget — `use 'none' to disable quota/refquota`,
    // rc 255).
    expect_fail(
        &ofs(dir, &["set", "refquota=0", "tank/data"]),
        &["set", "refquota=0"],
        255,
        "cannot set property for 'tank/data': use 'none' to disable quota/refquota",
    );

    // Bad numeric value → the C `zfs set` wording (rc 255).
    expect_fail(
        &ofs(dir, &["set", "refquota=abc", "tank/data"]),
        &["set", "refquota=abc"],
        255,
        "cannot set property for 'tank/data': bad numeric value 'abc'",
    );

    // `none` clears it: the record carries 0 (rendered C-style `none`, the
    // `quota=none` sibling's pin) and the source stays `local` (C-probed:
    // the set-none writes a local 0 record).
    expect_success(
        &ofs(dir, &["set", "refquota=none", "tank/data"]),
        &["set", "refquota=none"],
    );
    expect_value(
        &ofs(dir, &["get", "-H", "-o", "value", "refquota", "tank/data"]),
        &["get", "refquota"],
        "none\n",
    );
    expect_value(
        &ofs(dir, &["get", "-H", "-o", "source", "refquota", "tank/data"]),
        &["get", "refquota"],
        "local\n",
    );
}

#[test]
fn set_refquota_below_used_gate() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_refquota_below_used")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_dataset(dir);

    // A 1 MiB file (the ZPL's used space) so a 1 KiB budget is below used.
    let payload = dir.join("payload-1m.bin");
    std::fs::write(&payload, vec![0u8; 1 << 20]).expect("write payload");
    expect_success(
        &ofs(dir, &["fs", "create", "tank/data", "f1k"]),
        &["fs", "create", "tank/data", "f1k"],
    );
    expect_success(
        &ofs(
            dir,
            &[
                "fs",
                "write",
                "tank/data",
                "f1k",
                "--file",
                payload.to_str().unwrap(),
            ],
        ),
        &["fs", "write", "tank/data", "f1k"],
    );

    // A non-zero refquota below the used space is the C ENOSPC (rc 255, C
    // `dsl_dataset_set_refquota_check` — the same gate as `quota`).
    expect_fail(
        &ofs(dir, &["set", "refquota=1k", "tank/data"]),
        &["set", "refquota=1k"],
        255,
        "cannot set property for 'tank/data': size is less than current used or reserved space",
    );

    // `none` bypasses the gate (C: `newval == 0` returns 0 ahead of the
    // check) and clears the budget.
    expect_success(
        &ofs(dir, &["set", "refquota=none", "tank/data"]),
        &["set", "refquota=none"],
    );
}

#[test]
fn set_refreservation_roundtrip() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_refreservation")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_dataset(dir);

    // `refreservation` is the dataset's referenced-space pool hold (C `zfs
    // set refreservation=` → `dsl_dataset_set_refreservation`): the sibling
    // of `reservation` (the directory reservation), the same C-style
    // nicenum/`none` render, and the same space-available ENOSPC set-gate.
    expect_success(
        &ofs(dir, &["set", "refreservation=1m", "tank/data"]),
        &["set", "refreservation=1m"],
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "refreservation", "tank/data"],
        ),
        &["get", "refreservation"],
        "1M\n",
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "source", "refreservation", "tank/data"],
        ),
        &["get", "refreservation"],
        "local\n",
    );

    // A hold past the pool's available space is the C ENOSPC (rc 255) —
    // the 8 MiB vdev leaves no room for 999 MiB.
    expect_fail(
        &ofs(dir, &["set", "refreservation=999m", "tank/data"]),
        &["set", "refreservation=999m"],
        255,
        "cannot set property for 'tank/data': size is greater than available space",
    );

    // `none` releases the hold (value back to raw `0`, source stays `local`).
    expect_success(
        &ofs(dir, &["set", "refreservation=none", "tank/data"]),
        &["set", "refreservation=none"],
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "refreservation", "tank/data"],
        ),
        &["get", "refreservation"],
        "none\n",
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "source", "refreservation", "tank/data"],
        ),
        &["get", "refreservation"],
        "local\n",
    );

    // A literal `0` is accepted (C's quota-0 gate does not cover
    // `refreservation`) and renders the same `none`.
    expect_success(
        &ofs(dir, &["set", "refreservation=0", "tank/data"]),
        &["set", "refreservation=0"],
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "refreservation", "tank/data"],
        ),
        &["get", "refreservation"],
        "none\n",
    );

    // Bad numeric value → the C `zfs set` wording (rc 255).
    expect_fail(
        &ofs(dir, &["set", "refreservation=abc", "tank/data"]),
        &["set", "refreservation=abc"],
        255,
        "cannot set property for 'tank/data': bad numeric value 'abc'",
    );
}

#[test]
fn set_quota_below_used_gate() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_quota_below_used")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_dataset(dir);

    // A 1 MiB file (the ZPL's used space) so a 1 KiB budget is below used.
    let payload = dir.join("payload-1m.bin");
    std::fs::write(&payload, vec![0u8; 1 << 20]).expect("write payload");
    expect_success(
        &ofs(dir, &["fs", "create", "tank/data", "f1k"]),
        &["fs", "create", "tank/data", "f1k"],
    );
    expect_success(
        &ofs(
            dir,
            &[
                "fs",
                "write",
                "tank/data",
                "f1k",
                "--file",
                payload.to_str().unwrap(),
            ],
        ),
        &["fs", "write", "tank/data", "f1k"],
    );

    // A non-zero quota below the used space is the C ENOSPC (rc 255, C
    // `dsl_dataset_set_refquota_check`).
    expect_fail(
        &ofs(dir, &["set", "quota=1k", "tank/data"]),
        &["set", "quota=1k"],
        255,
        "cannot set property for 'tank/data': size is less than current used or reserved space",
    );

    // `none` bypasses the gate (C: `newval == 0` returns 0 ahead of the
    // check) and clears the budget.
    expect_success(
        &ofs(dir, &["set", "quota=none", "tank/data"]),
        &["set", "quota=none"],
    );

    // A non-zero budget above the used space is accepted.
    expect_success(
        &ofs(dir, &["set", "quota=1G", "tank/data"]),
        &["set", "quota=1G"],
    );
    expect_value(
        &ofs(dir, &["get", "-H", "-o", "value", "quota", "tank/data"]),
        &["get", "quota"],
        "1G\n",
    );
    // Release (C's gate order: only `none` clears).
    expect_success(
        &ofs(dir, &["set", "quota=none", "tank/data"]),
        &["set", "quota=none"],
    );
}

#[test]
fn set_quota_gate_wording() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_quota_set_err")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_dataset(dir);

    // Read-only counter → `'userused@1' is readonly` (C rc 255).
    expect_fail(
        &ofs(dir, &["set", "userused@1=1G", "tank/data"]),
        &["set", "userused@1=1G"],
        255,
        "cannot set property for 'tank/data': 'userused@1' is readonly",
    );

    // Undecodable owner → C `'<prop>' has an invalid user/group name` (rc
    // 255) — C `userquota_propname_decode`'s failure branch.
    expect_fail(
        &ofs(dir, &["set", "userquota@abc=1G", "tank/data"]),
        &["set", "userquota@abc=1G"],
        255,
        "cannot set property for 'tank/data': 'userquota@abc' has an invalid user/group name",
    );

    // Project family (no engine support): the settable pair → the C ENOTSUP
    // wording (rc 255); the counter is readonly first (C's gate order puts
    // the readonly check ahead of the project-quota kernel call).
    expect_fail(
        &ofs(dir, &["set", "projectquota@0=1G", "tank/data"]),
        &["set", "projectquota@0=1G"],
        255,
        "cannot set property for 'tank/data': operation not supported on this dataset",
    );
    expect_fail(
        &ofs(dir, &["set", "projectused@0=1G", "tank/data"]),
        &["set", "projectused@0=1G"],
        255,
        "cannot set property for 'tank/data': 'projectused@0' is readonly",
    );

    // Bad numeric value → `bad numeric value 'abc'` (C rc 255; C
    // `zfs_nicestrtonum`'s wording).
    expect_fail(
        &ofs(dir, &["set", "userquota@1=abc", "tank/data"]),
        &["set", "userquota@1=abc"],
        255,
        "cannot set property for 'tank/data': bad numeric value 'abc'",
    );

    // Missing dataset → the C `zfs_open` `cannot open` path (rc 1), ahead
    // of the property gates (C `zfs set` opens the dataset first).
    expect_fail(
        &ofs(dir, &["set", "userquota@1000=1G", "tank/nodst"]),
        &["set", "userquota@1000=1G", "tank/nodst"],
        1,
        "cannot open 'tank/nodst': dataset does not exist",
    );
}

#[test]
fn get_quota_wording() {
    let dir = tempfile::Builder::new()
        .prefix("ofs_quota_get")
        .tempdir()
        .expect("tempdir");
    let dir = dir.path();
    make_dataset(dir);

    // Undecodable owner → C's fetch-failure row (value `-`, source `-`,
    // rc 0 — the property-list gate accepts the quota prefixes, the
    // failure is at the fetch).
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "userquota@abc", "tank/data"],
        ),
        &["get", "userquota@abc"],
        "-\n",
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "source", "userquota@abc", "tank/data"],
        ),
        &["get", "userquota@abc"],
        "-\n",
    );

    // Project family → C's disabled-pool row (the MVP has no project
    // quotas — exactly what C prints on a pool without them).
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "projectquota@0", "tank/data"],
        ),
        &["get", "projectquota@0"],
        "-\n",
    );
    expect_value(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "projectused@0", "tank/data"],
        ),
        &["get", "projectused@0"],
        "-\n",
    );

    // A non-quota unknown property → C `zfs get` `bad property list` (rc
    // 2). C also dumps its usage/property table here; oxide does not (the
    // MVP registry is a subset — a documented deviation), so assert the
    // leading line only.
    let out = ofs(dir, &["get", "-H", "-o", "value", "bogus", "tank/data"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .starts_with("bad property list: invalid property 'bogus'"),
        "stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Missing dataset → C `zfs get` `cannot open` (rc 1) — the pool opens
    // (it exists), the dataset does not.
    expect_fail(
        &ofs(
            dir,
            &["get", "-H", "-o", "value", "userquota@1000", "tank/nodst"],
        ),
        &["get", "userquota@1000", "tank/nodst"],
        1,
        "cannot open 'tank/nodst': dataset does not exist",
    );
}

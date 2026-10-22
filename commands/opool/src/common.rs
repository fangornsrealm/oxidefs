//! Shared plumbing for the `opool` command modules.
//!
//! Holds the wire-command [`CommandDescriptor`] and its FUSE/JSON dispatch,
//! engine-mode detection, the C-`zpool` parity error helpers (usage errors,
//! the per-command "no such pool" stderr + exit-code contracts, and the
//! shared `emit_cmd` body), and the `zpool list` table renderer.

use anyhow::Result;
use oxidefs_core::format::zfs_nicenum;
use oxidefs_core::Error;
use oxidefs_ioctl::IocCmd;
use oxidefs_user::pool::vdev_state_to_name;
use oxidefs_user::pool_names;
use serde::{Deserialize, Serialize};

/// A serialisable command descriptor: the `IocCmd` number + a JSON payload.
#[derive(Serialize, Deserialize, Debug)]
pub(crate) struct CommandDescriptor {
    /// The control-plane command (e.g. `PoolCreate`).
    pub(crate) command: String,
    /// Raw numeric command code (e.g. `0x5a01`).
    #[serde(rename = "cmd_num")]
    pub(crate) cmd_num: u32,
    /// Arbitrary JSON payload the backend consumes.
    pub(crate) payload: serde_json::Value,
}

/// Dispatch a command through the FUSE backend when `--mount` is active.
///
/// Creates a fresh [`FuseContext`], normalises the CLI payload via
/// [`oxidefs_server::control::normalize_payload`], dispatches the command
/// through [`oxidefs_server::control::dispatch_control`], and prints the
/// result (JSON or human-readable).
pub(crate) fn dispatch_via_fuse(cmd: IocCmd, desc: &CommandDescriptor, json: bool) -> Result<()> {
    let ctx = oxidefs_server::context::FuseContext::new();
    let payload_str = desc.payload.to_string();
    let normalized =
        oxidefs_server::control::normalize_payload(cmd, &payload_str).unwrap_or(payload_str);
    let result = oxidefs_server::control::dispatch_control(&ctx, cmd, &normalized)
        .map_err(|e| anyhow::anyhow!("FUSE dispatch failed: {e}"))?;
    if json {
        let payload_val: serde_json::Value = serde_json::from_str(&result.payload)
            .unwrap_or(serde_json::Value::String(result.payload.clone()));
        let out = serde_json::json!({
            "command": result.command,
            "cmd_num": format!("0x{:06x}", result.cmd_num),
            "result": payload_val,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!("{}", result.payload);
    }
    Ok(())
}

/// Engine mode is active when the caller points `OFS_ROOT` at the engine
/// root (the Layer-8/9 bridge).  When unset the CLI stays in the wire-parity
/// (live `zpool`) backend — the path the byte-parity contract tests exercise.
pub(crate) fn engine_mode() -> bool {
    std::env::var_os("OFS_ROOT").is_some()
}

/// Map an engine [`oxidefs_core::Error`] from a scrub/add/attach verb to a
/// C-`zpool`-style error text (C `zpool_do_scrub` / `zpool_do_add` /
/// `zpool_do_attach` stderr).
pub(crate) fn engine_err_text(name: &str, verb: &str, err: &Error) -> String {
    match err {
        Error::PoolNotFound => format!("cannot open '{name}': no such pool"),
        Error::NotPermitted => format!("cannot {verb} '{name}': no scan in progress"),
        Error::PoolStateError => {
            format!("cannot {verb} '{name}': scrub or resilver in progress")
        }
        Error::AlreadyExists => format!("cannot {verb} '{name}': device already exists in pool"),
        Error::NotSupported => format!("cannot {verb} '{name}': unsupported vdev configuration"),
        Error::VdevNotFound => format!("cannot {verb} '{name}': invalid target vdev"),
        Error::NoSpaceLeft => format!("cannot {verb} '{name}': insufficient capacity in pool"),
        Error::InvalidArgument => format!("cannot {verb} '{name}': invalid vdev"),
        other => format!("cannot {verb} '{name}': {other}"),
    }
}

/// Print a C-`zpool` usage error — the error line, then `usage:` and the
/// usage body — to stderr, and exit 2 (C `usage(B_FALSE)` contract).
pub(crate) fn usage_error(line: &str, usage_lines: &[&str]) -> ! {
    eprintln!("{line}");
    eprint!("usage:\n");
    eprint!("{}", usage_lines.join("\n"));
    eprintln!();
    std::process::exit(2);
}

/// True when `pool` is an active pool: the engine registry (engine mode) or
/// the live wire pool list (default mode).  In mount mode the FUSE backend
/// performs its own check, so callers should not call this.
pub(crate) fn pool_exists(pool: &str) -> bool {
    if engine_mode() {
        let root = oxidefs_server::engine::default_root();
        return oxidefs_server::spa_engine::spa_pool_registered(&root, pool)
            || oxidefs_server::engine::pool_registered(&root, pool);
    }
    pool_names()
        .map(|names| names.iter().any(|n| n == pool))
        .unwrap_or(false)
}

/// `get`: `Cannot get properties of <pool>: no such pool available.` (rc 1).
pub(crate) fn get_no_pool(pool: &str) -> ! {
    eprintln!("Cannot get properties of {pool}: no such pool available.");
    std::process::exit(1);
}

/// `set`: `cannot open '<pool>': is not a pool` (rc 22).
pub(crate) fn set_no_pool(pool: &str) -> ! {
    eprintln!("cannot open '{pool}': is not a pool");
    std::process::exit(22);
}

/// `online` / `offline`: `cannot open '<pool>': no such pool` then
/// `failed to open pool "<pool>"` (the second line has **no** trailing
/// newline), rc 1.
pub(crate) fn vdev_state_no_pool(pool: &str) -> ! {
    eprintln!("cannot open '{pool}': no such pool");
    eprint!("failed to open pool \"{pool}\"");
    std::process::exit(1);
}

/// `clear` / `reguid`: `cannot open '<pool>': no such pool` (rc 1).
pub(crate) fn open_no_pool(pool: &str) -> ! {
    eprintln!("cannot open '{pool}': no such pool");
    std::process::exit(1);
}

/// `reopen` / `sync` (multi-pool): report each missing named pool as
/// `cannot open '<pool>': no such pool` (C `zf_open` order) and return
/// `true` only if every named pool exists (an empty list — "all pools" —
/// is always fine). Callers `exit(1)` when this returns `false`.
pub(crate) fn check_named_pools_exist(pools: &[String]) -> bool {
    let mut all_exist = true;
    for pool in pools {
        if !pool_exists(pool) {
            eprintln!("cannot open '{pool}': no such pool");
            all_exist = false;
        }
    }
    all_exist
}

/// Shared body for the thin Phase-B dummies: emit the [`CommandDescriptor`]
/// through FUSE (when `--mount` is set) or as JSON / a short human line.
pub(crate) fn emit_cmd(
    cmd: IocCmd,
    desc: CommandDescriptor,
    mount: Option<&str>,
    json: bool,
) -> Result<()> {
    if let Some(_mp) = mount {
        return dispatch_via_fuse(cmd, &desc, json);
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        println!("  command:  {cmd} (0x{:06x})", desc.cmd_num);
    }
    Ok(())
}

/// A single `zpool list` row: the raw property values (formatted at render
/// time so the formatting is unit-testable in isolation).
#[derive(Debug, Clone)]
pub(crate) struct ListRow {
    pub(crate) name: String,
    pub(crate) size: u64,
    pub(crate) allocated: u64,
    pub(crate) free: u64,
    /// 0 renders as `"-"` (C `zpool_get_prop` checkpoint/expandsize).
    pub(crate) checkpoint: u64,
    /// 0 renders as `"-"`.
    pub(crate) expandsize: u64,
    /// `u64::MAX` (`ZFS_FRAG_INVALID`) renders as `"-"`; else `{n}%`.
    pub(crate) fragmentation: u64,
    /// Integer percent (`{n}%`).
    pub(crate) capacity: u64,
    /// `dedupratio` × 100 (`"1.00x"` for 100).
    pub(crate) dedupratio: u64,
    /// The root vdev state (7 == `VDEV_STATE_HEALTHY` → `"ONLINE"`).
    pub(crate) health: u64,
    /// `None` renders as `"-"` (a pool with no `altroot` set).
    pub(crate) altroot: Option<String>,
}

/// Render the `zpool list` table (header + one row per pool), byte-for-byte
/// identical to C `zpool list` (non-verbose, non-scripted).
///
/// Column widths: `NAME` is left-justified to `max(4, longest name)`; the
/// numeric columns are **fixed** (`SIZE`/`ALLOC`/`FREE`/`FRAG`/`CAP`/`DEDUP`
/// = 5, `CKPOINT` = 7, `EXPANDSZ` = 8, `HEALTH` = 8) and right-justified —
/// they are *not* value-expanded in C (numeric props are `pl_fixed`); `ALTROOT`
/// (the last, left-justified column) prints raw. Values longer than their
/// width overflow (no truncation), matching C `printf("%*s", w, v)`.
pub(crate) fn render_list(rows: &[ListRow]) -> String {
    // Every column after NAME is fixed-width, right-justified (numeric props are
    // `pl_fixed` in C and are *not* value-expanded); only the last column
    // (ALTROOT, left-justified) prints raw with no width specifier.
    let name_w = rows.iter().map(|r| r.name.len()).max().unwrap_or(0).max(4);

    let mut out = String::new();
    // Header: the column names, aligned exactly as the data rows.
    out.push_str(&format!("{:<1$}", "NAME", name_w));
    out.push_str(&format!(
        "  {:>5}  {:>5}  {:>5}  {:>7}  {:>8}  {:>5}  {:>5}  {:>5}  {:>8}  {}",
        "SIZE", "ALLOC", "FREE", "CKPOINT", "EXPANDSZ", "FRAG", "CAP", "DEDUP", "HEALTH", "ALTROOT"
    ));
    out.push('\n');

    for r in rows {
        let size = fmt_size(r.size);
        let alloc = fmt_size(r.allocated);
        let free = fmt_size(r.free);
        let ckpt = fmt_ckpt(r.checkpoint);
        let expand = fmt_ckpt(r.expandsize);
        let frag = fmt_frag(r.fragmentation);
        let cap = fmt_cap(r.capacity);
        let dedup = fmt_dedup(r.dedupratio);
        let health = fmt_health(r.health);
        let altroot = r.altroot.clone().unwrap_or_else(|| "-".to_string());
        out.push_str(&format!("{:<1$}", r.name, name_w));
        out.push_str(&format!(
            "  {:>5}  {:>5}  {:>5}  {:>7}  {:>8}  {:>5}  {:>5}  {:>5}  {:>8}  {}",
            size, alloc, free, ckpt, expand, frag, cap, dedup, health, altroot
        ));
        out.push('\n');
    }

    out
}

/// `size` / `allocated` / `free` → `zfs_nicenum` (0 → `"0"`, never `-`).
fn fmt_size(v: u64) -> String {
    zfs_nicenum(v)
}

/// `checkpoint` / `expandsize` → `-` when 0, else `zfs_nicenum`.
fn fmt_ckpt(v: u64) -> String {
    if v == 0 {
        "-".to_string()
    } else {
        zfs_nicenum(v)
    }
}

/// `fragmentation` → `-` when `ZFS_FRAG_INVALID` (`u64::MAX`), else `{n}%`.
fn fmt_frag(v: u64) -> String {
    if v == u64::MAX {
        "-".to_string()
    } else {
        format!("{v}%")
    }
}

/// `capacity` → `{n}%`.
fn fmt_cap(v: u64) -> String {
    format!("{v}%")
}

/// `dedupratio` (×100) → `{v/100}.{v%100:02}x` (100 → `"1.00x"`).
fn fmt_dedup(v: u64) -> String {
    format!("{}.{:02}x", v / 100, v % 100)
}

/// `health` (root vdev state) → `ONLINE` / `DEGRADED` / `FAULTED` / ...
fn fmt_health(v: u64) -> &'static str {
    vdev_state_to_name(v, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxidefs_ioctl::{
        ZFS_IOC_POOL_CREATE, ZFS_IOC_POOL_DESTROY, ZFS_IOC_POOL_EXPORT, ZFS_IOC_POOL_IMPORT,
        ZFS_IOC_POOL_SCRUB, ZFS_IOC_POOL_STATS,
    };
    use oxidefs_user::pool::VDEV_STATE_HEALTHY;

    #[test]
    fn zzz_probe_get_props() {
        let props = match oxidefs_user::pool_get_props("pb") {
            Ok(p) => p,
            Err(_) => {
                eprintln!("SKIP: no live 'pb' pool (probe needs it)");
                return;
            }
        };
        for (name, _val) in props.iter() {
            let sub = props.get_nvlist(name);
            let value = sub
                .and_then(|n| n.get_string("value").map(|s| s.to_string()))
                .or_else(|| sub.and_then(|n| n.get_u64("value").map(|v| v.to_string())))
                .or_else(|| sub.and_then(|n| n.get_bool("value").map(|b| (b).to_string())))
                .unwrap_or_else(|| "?NOTYPE".into());
            let source = sub
                .and_then(|n| n.get_string("source").map(|s| s.to_string()))
                .or_else(|| sub.and_then(|n| n.get_u64("source").map(|v| v.to_string())))
                .unwrap_or_else(|| "?NOSRC".into());
            eprintln!("{name} | value={value} | source={source}");
        }
    }

    #[test]
    fn ioc_pool_cmd_numbers() {
        assert_eq!(
            IocCmd::from_u32(ZFS_IOC_POOL_CREATE).unwrap(),
            IocCmd::PoolCreate
        );
        assert_eq!(
            IocCmd::from_u32(ZFS_IOC_POOL_DESTROY).unwrap(),
            IocCmd::PoolDestroy
        );
        assert_eq!(
            IocCmd::from_u32(ZFS_IOC_POOL_IMPORT).unwrap(),
            IocCmd::PoolImport
        );
        assert_eq!(
            IocCmd::from_u32(ZFS_IOC_POOL_EXPORT).unwrap(),
            IocCmd::PoolExport
        );
        assert_eq!(
            IocCmd::from_u32(ZFS_IOC_POOL_STATS).unwrap(),
            IocCmd::PoolStats
        );
        assert_eq!(
            IocCmd::from_u32(ZFS_IOC_POOL_SCRUB).unwrap(),
            IocCmd::PoolScrub
        );
    }

    #[test]
    fn command_descriptor_serializes() {
        let desc = CommandDescriptor {
            command: "PoolCreate".to_string(),
            cmd_num: ZFS_IOC_POOL_CREATE,
            payload: serde_json::json!({ "name": "tank" }),
        };
        let json = serde_json::to_string(&desc).unwrap();
        assert!(json.contains("PoolCreate"));
        assert!(json.contains("tank"));
        let back: CommandDescriptor = serde_json::from_str(&json).unwrap();
        assert_eq!(back.command, "PoolCreate");
        assert_eq!(back.cmd_num, ZFS_IOC_POOL_CREATE);
    }

    /// A `zpool list` row pinned to the live `tank` pool's exact values
    /// (`ZFS_IOC_POOL_GET_PROPS`), used to byte-compare the table.
    fn tank_row() -> ListRow {
        ListRow {
            name: "tank".to_string(),
            size: 2_013_265_920,
            allocated: 247_296,
            free: 2_013_018_624,
            checkpoint: 0,
            expandsize: 0,
            fragmentation: 7,
            capacity: 0,
            dedupratio: 100,
            health: VDEV_STATE_HEALTHY,
            altroot: Some("/zfs".to_string()),
        }
    }

    /// Byte-for-byte match of `render_list` against a live `zpool list tank`
    /// (nameW = 4, the single pool's name length).
    #[test]
    fn render_list_tank_matches_zpool() {
        let got = render_list(&[tank_row()]);
        let want = concat!(
            "NAME   SIZE  ALLOC   FREE  CKPOINT  EXPANDSZ   FRAG    CAP  DEDUP    HEALTH  ALTROOT\n",
            "tank  1.88G   242K  1.87G        -         -     7%     0%  1.00x    ONLINE  /zfs\n"
        );
        assert_eq!(got, want);
    }

    /// The `NAME` column widens to the longest pool name (`max(4, maxlen)`);
    /// the numeric columns stay fixed.
    #[test]
    fn render_list_name_width_follows_longest_name() {
        let mut long = tank_row();
        long.name = "p03abcdefghij".to_string(); // 13 chars
        let got = render_list(&[long.clone(), tank_row()]);
        let lines: Vec<&str> = got.lines().collect();
        assert_eq!(lines.len(), 3);

        let name_w = 13usize; // max(4, 13)
        for line in &lines[1..] {
            // Byte `name_w` is the start of the "  " separator for every row.
            let ch: Vec<char> = line.chars().collect();
            assert_eq!(ch[name_w], ' ');
        }
        // Long name fills the column exactly; the short one is left-padded.
        assert_eq!(&lines[1][..name_w], "p03abcdefghij");
        assert_eq!(&lines[2][..4], "tank");
        for c in lines[2].chars().skip(4).take(name_w - 4) {
            assert_eq!(c, ' ');
        }
        // The header's `NAME` is padded to the same width.
        assert_eq!(&lines[0][..4], "NAME");
        for c in lines[0].chars().skip(4).take(name_w - 4) {
            assert_eq!(c, ' ');
        }
    }

    /// Value formatting (C `zpool_get_prop`): `-` sentinels, percentages,
    /// the `dedupratio` ×100 → `x` form, and the vdev-state health names.
    #[test]
    fn list_value_formats() {
        assert_eq!(fmt_size(0), "0");
        assert_eq!(fmt_size(247_296), "242K");
        assert_eq!(fmt_ckpt(0), "-");
        assert_eq!(fmt_ckpt(247_296), "242K");
        assert_eq!(fmt_frag(u64::MAX), "-");
        assert_eq!(fmt_frag(7), "7%");
        assert_eq!(fmt_cap(0), "0%");
        assert_eq!(fmt_cap(42), "42%");
        assert_eq!(fmt_dedup(100), "1.00x");
        assert_eq!(fmt_dedup(150), "1.50x");
        assert_eq!(fmt_dedup(1_234), "12.34x");
        assert_eq!(fmt_health(7), "ONLINE");
        assert_eq!(fmt_health(6), "DEGRADED");
        assert_eq!(fmt_health(5), "FAULTED");
    }

    /// A pool with no `altroot` renders `-` in the (raw) last column, and a
    /// `fragmentation` of `u64::MAX` renders `-` in its fixed column.
    #[test]
    fn render_list_no_altroot_and_invalid_frag() {
        let row = ListRow {
            name: "x".to_string(),
            size: 2_013_265_920,
            allocated: 247_296,
            free: 2_013_018_624,
            checkpoint: 0,
            expandsize: 0,
            fragmentation: u64::MAX,
            capacity: 0,
            dedupratio: 100,
            health: VDEV_STATE_HEALTHY,
            altroot: None,
        };
        let got = render_list(&[row]);
        // Byte-exact: `FRAG` = `-` (invalid), `ALTROOT` = `-` (raw, last col).
        let want = concat!(
            "NAME   SIZE  ALLOC   FREE  CKPOINT  EXPANDSZ   FRAG    CAP  DEDUP    HEALTH  ALTROOT\n",
            "x     1.88G   242K  1.87G        -         -      -     0%  1.00x    ONLINE  -\n"
        );
        assert_eq!(got, want);
    }

    /// Dedicated [`oxidefs_core::Error`] arms map to C-`zpool`-style messages
    /// (C `zpool_do_scrub` / `zpool_do_add` / `zpool_do_attach`).
    #[test]
    fn engine_err_text_maps_variants() {
        assert_eq!(
            engine_err_text("tank", "scrub", &Error::PoolNotFound),
            "cannot open 'tank': no such pool"
        );
        assert_eq!(
            engine_err_text("tank", "add", &Error::AlreadyExists),
            "cannot add 'tank': device already exists in pool"
        );
        assert_eq!(
            engine_err_text("tank", "attach", &Error::VdevNotFound),
            "cannot attach 'tank': invalid target vdev"
        );
        assert_eq!(
            engine_err_text("tank", "add", &Error::NotSupported),
            "cannot add 'tank': unsupported vdev configuration"
        );
        assert_eq!(
            engine_err_text("tank", "attach", &Error::InvalidArgument),
            "cannot attach 'tank': invalid vdev"
        );
        assert_eq!(
            engine_err_text("tank", "cancel scrub", &Error::NotPermitted),
            "cannot cancel scrub 'tank': no scan in progress"
        );
        assert_eq!(
            engine_err_text("tank", "scrub", &Error::PoolStateError),
            "cannot scrub 'tank': scrub or resilver in progress"
        );
        assert_eq!(
            engine_err_text("tank", "scrub", &Error::NoSpaceLeft),
            "cannot scrub 'tank': insufficient capacity in pool"
        );
    }

    /// A variant without a dedicated arm (e.g. `Io`) falls through to the
    /// `Error::Display` text.
    #[test]
    fn engine_err_text_fallback_uses_display() {
        assert_eq!(
            engine_err_text("tank", "scrub", &Error::Io),
            "cannot scrub 'tank': I/O error"
        );
    }
}

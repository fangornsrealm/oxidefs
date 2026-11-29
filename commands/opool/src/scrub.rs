//! `opool scrub` (C `zpool scrub`): start / wait / cancel / status / pause /
//! resume.

use anyhow::{bail, Result};
use oxidefs_core::pool::PoolConfig;
use oxidefs_core::Error;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_SCRUB};

use crate::common::{
    dispatch_via_fuse, dispatch_via_kernel, driver_is_kernel, engine_err_text, engine_mode,
    kernel_unsupported, CommandDescriptor,
};
use crate::status::spa_pool_status;

pub(crate) fn cmd_scrub(
    name: &str,
    offline: bool,
    resilver: bool,
    wait: bool,
    status: bool,
    cancel: bool,
    pause: bool,
    resume: bool,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    PoolConfig::validate_name(name)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{name}': {e}"))?;
    validate_scrub_flags(offline, resilver, wait, status, cancel, pause, resume)?;

    // M3 kernel driver (18_PLAN §4.1): the kernel runs the full scrub
    // synchronously (start + wait — C `zpool scrub -w` semantics), so the
    // plain start and `-w` share one command; the control forms (`-s` / `-c`
    // / `-p` / `-r`) and `-o` / `-T` have no kernel command.
    if driver_is_kernel() {
        if status || cancel || pause || resume || offline || resilver {
            kernel_unsupported("scrub (control / offline / resilver forms)");
        }
        return dispatch_via_kernel(IocCmd::PoolScrub, name, None, json);
    }

    // Engine path (C `zpool scrub`): a real start / wait / cancel / status on
    // the SPA pool. Prints nothing on success (matching C `zpool scrub`).
    if engine_mode() {
        return scrub_engine(name, wait, status, cancel, pause, resume);
    }

    // Stub / wire path (no `OFS_ROOT`): describe the command.
    let desc = CommandDescriptor {
        command: IocCmd::PoolScrub.to_string(),
        cmd_num: ZFS_IOC_POOL_SCRUB,
        payload: serde_json::json!({
            "name": name,
            "offline": offline,
            "resilver": resilver,
            "wait": wait,
            "status": status,
            "cancel": cancel,
            "pause": pause,
            "resume": resume,
        }),
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::PoolScrub, &desc, json);
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
        return Ok(());
    }

    let (verb, is_status) = if status {
        ("status", true)
    } else if cancel {
        ("cancel scrub", false)
    } else if wait {
        ("scrub (wait)", false)
    } else if pause {
        ("pause scrub", false)
    } else if resume {
        ("resume scrub", false)
    } else if resilver {
        ("resilver", false)
    } else if offline {
        ("offline scrub", false)
    } else {
        ("scrub", false)
    };
    if is_status {
        println!("show {verb} of pool '{name}'");
    } else {
        println!("start {verb} of pool '{name}'");
    }
    println!(
        "  command:  {} (0x{:06x})",
        IocCmd::PoolScrub,
        ZFS_IOC_POOL_SCRUB
    );
    Ok(())
}

/// Engine-mode `opool scrub` (C `zpool scrub`): start / wait / cancel a real
/// scan, print the scan status, or pause / resume an active scrub, on the SPA
/// pool.
///
/// C error parity (libzfs `zpool_scan_range` + `dsl_scan.c`):
/// - start while a scrub runs → `cannot scrub <pool>: currently scrubbing;
///   use 'zpool scrub -s' to cancel scrub` (C `EZFS_SCRUBBING`);
/// - start while a **paused** scrub is active → **resumes it, rc 0** (C
///   `dsl_scan`, dsl_scan.c:1043 — the start command is the resume);
/// - pause with no scrub in progress → **silent success** (C swallows the
///   kernel ENOENT, libzfs_pool.c);
/// - pause a paused scrub → `cannot pause scrubbing <pool>: scrub is paused;
///   use 'zpool scrub' to resume scrub` (C `EZFS_SCRUB_PAUSED`);
/// - cancel with no scan in progress (or a finished one) → `cannot cancel
///   scrubbing <pool>: there is no active scrub` (C `EZFS_NO_SCRUB`).
///
/// `-p` (pause) and `-r` (resume) drive the scan's `DSF_SCRUB_PAUSED` flag
/// (C `dsl_scrub_set_pause_resume`); resume is a silent no-op when nothing
/// is paused.
fn scrub_engine(
    name: &str,
    wait: bool,
    status: bool,
    cancel: bool,
    pause: bool,
    resume: bool,
) -> Result<()> {
    let root = oxidefs_server::engine::default_root();
    if !oxidefs_server::spa_engine::spa_pool_registered(&root, name) {
        eprintln!("cannot open '{name}': no such pool");
        std::process::exit(1);
    }

    if status {
        // C `zpool scrub -s`: print the `scan:` block (nothing when idle).
        let ps = spa_pool_status(&root, name)
            .map_err(|e| anyhow::anyhow!(engine_err_text(name, "scrub", &e)))?;
        print!("{}", oxidefs_user::pool::render_scan_status(&ps));
        return Ok(());
    }

    let mut pool = oxidefs_server::spa_engine::SpaPool::open(&root, name)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "scrub", &e)))?;

    if cancel {
        if let Err(e) = pool.cancel_scrub() {
            // C `dsl_scan_cancel_check` ENOENT (a finished scan included) →
            // `EZFS_NO_SCRUB` — C's exact text (clean stderr, no CLI prefix).
            if matches!(e, Error::NotFound) {
                eprintln!("cannot cancel scrubbing {name}: there is no active scrub");
                std::process::exit(1);
            }
            bail!("{}", engine_err_text(name, "cancel scrub", &e));
        }
        return Ok(());
    }

    if pause {
        if let Err(e) = pool.pause_scrub() {
            match e {
                // C `zpool_scrub` (libzfs_pool.c): a PAUSE with no scrub in
                // progress is an ENOENT libzfs swallows → success.
                Error::NotFound => return Ok(()),
                // C `EZFS_SCRUB_PAUSED` — C's exact text.
                Error::TemporarilyUnavailable => {
                    eprintln!(
                        "cannot pause scrubbing {name}: scrub is paused; use 'zpool scrub' to resume scrub"
                    );
                    std::process::exit(1);
                }
                other => bail!("{}", engine_err_text(name, "pause scrub", &other)),
            }
        }
        return Ok(());
    }

    if resume {
        pool.resume_scrub();
        return Ok(());
    }

    if wait {
        // C `zpool scrub -w`: the start command first (C `dsl_scan` resumes
        // a paused scrub; a running scan is an EBUSY refusal), then wait.
        start_scrub(&mut pool, name)?;
        pool.wait_op()
            .map_err(|e| anyhow::anyhow!(engine_err_text(name, "wait for scrub", &e)))?;
        return Ok(());
    }

    // Default: start a scrub (C `zpool scrub`).
    start_scrub(&mut pool, name)
}

/// The C `zpool scrub` start command (C `zpool_scan_range`'s EBUSY block,
/// libzfs_pool.c): on success prints nothing; a busy pool reports C's exact
/// auxiliary — `EZFS_SCRUBBING` (a scrub running) or `EZFS_RESILVERING`
/// (a resilver running, `zs_state` 4) — to stderr with rc 1 (clean stderr,
/// no CLI prefix). The pool name is **not** quoted (C errbuf
/// `cannot scrub %s`).
fn start_scrub(pool: &mut oxidefs_server::spa_engine::SpaPool, name: &str) -> Result<()> {
    match pool.scrub() {
        Ok(()) => Ok(()),
        Err(Error::PoolStateError) => {
            let zs_state = pool.scan_status().map(|s| s.zs_state);
            eprintln!("{}", scrub_busy_text(name, zs_state));
            std::process::exit(1);
        }
        Err(e) => bail!("{}", engine_err_text(name, "scrub", &e)),
    }
}

/// C `zpool scrub` busy-pool text (C `zpool_scan_range`'s EBUSY block):
/// `zs_state` 4 (resilver) → `EZFS_RESILVERING`; anything else →
/// `EZFS_SCRUBBING`.
fn scrub_busy_text(name: &str, zs_state: Option<u32>) -> String {
    match zs_state {
        Some(4) => format!("cannot scrub {name}: currently resilvering"),
        _ => format!(
            "cannot scrub {name}: currently scrubbing; use 'zpool scrub -s' to cancel scrub"
        ),
    }
}

/// Validate the `opool scrub` flag combination: `-o`/`-T` are mutually
/// exclusive, the control verbs (`-s`/`-c`/`-p`/`-r`) are mutually exclusive,
/// and `-w` cannot be combined with a control verb.
fn validate_scrub_flags(
    offline: bool,
    resilver: bool,
    wait: bool,
    status: bool,
    cancel: bool,
    pause: bool,
    resume: bool,
) -> Result<()> {
    if offline && resilver {
        bail!("-o (offline) and -T (resilver) are mutually exclusive");
    }
    let controls = [status, cancel, pause, resume];
    if controls.iter().filter(|b| **b).count() > 1 {
        bail!("invalid option combination: -s, -c, -p, and -r are mutually exclusive");
    }
    if wait && (status || cancel || pause || resume) {
        bail!("invalid option combination: -w cannot be used with -s, -c, -p, or -r");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Acceptable `opool scrub` flag combinations (C `zpool scrub`): no flags,
    /// and each of `-w` / `-s` / `-c` / `-p` / `-r` / `-o` / `-T` alone.
    #[test]
    fn scrub_flags_valid_combos() {
        assert!(validate_scrub_flags(false, false, false, false, false, false, false).is_ok());
        assert!(validate_scrub_flags(false, false, true, false, false, false, false).is_ok()); // -w
        assert!(validate_scrub_flags(false, false, false, true, false, false, false).is_ok()); // -s
        assert!(validate_scrub_flags(false, false, false, false, true, false, false).is_ok()); // -c
        assert!(validate_scrub_flags(false, false, false, false, false, true, false).is_ok()); // -p
        assert!(validate_scrub_flags(false, false, false, false, false, false, true).is_ok()); // -r
        assert!(validate_scrub_flags(true, false, false, false, false, false, false).is_ok()); // -o
        assert!(validate_scrub_flags(false, true, false, false, false, false, false).is_ok());
        // -T
    }

    /// The mutually-exclusive `opool scrub` combinations: `-o`+`-T`; any two of
    /// the control verbs (`-s`/`-c`/`-p`/`-r`); and `-w` with a control verb.
    #[test]
    fn scrub_flags_mutual_exclusions() {
        let e = validate_scrub_flags(true, true, false, false, false, false, false).unwrap_err();
        assert!(e.to_string().contains("-o (offline) and -T (resilver)"));

        let e = validate_scrub_flags(false, false, false, true, true, false, false).unwrap_err();
        assert!(e
            .to_string()
            .contains("-s, -c, -p, and -r are mutually exclusive"));

        let e = validate_scrub_flags(false, false, true, true, false, false, false).unwrap_err();
        assert!(e
            .to_string()
            .contains("-w cannot be used with -s, -c, -p, or -r"));

        let e = validate_scrub_flags(false, false, true, false, false, true, false).unwrap_err();
        assert!(e
            .to_string()
            .contains("-w cannot be used with -s, -c, -p, or -r"));
    }

    /// C `zpool scrub` busy-pool text (C `zpool_scan_range`'s EBUSY block,
    /// libzfs_pool.c — `EZFS_SCRUBBING` / `EZFS_RESILVERING`): byte-exact,
    /// pool name **unquoted**.
    #[test]
    fn scrub_busy_text_matches_c() {
        assert_eq!(
            scrub_busy_text("tank", Some(3)),
            "cannot scrub tank: currently scrubbing; use 'zpool scrub -s' to cancel scrub"
        );
        // A running scrub and the no-stat fallback both report the scrub
        // auxiliary (C case 1).
        assert_eq!(
            scrub_busy_text("tank", None),
            "cannot scrub tank: currently scrubbing; use 'zpool scrub -s' to cancel scrub"
        );
        // A running resilver (zs_state 4) reports `EZFS_RESILVERING`
        // (C case 6).
        assert_eq!(
            scrub_busy_text("tank", Some(4)),
            "cannot scrub tank: currently resilvering"
        );
    }
}

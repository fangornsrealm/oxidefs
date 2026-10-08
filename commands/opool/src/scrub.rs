//! `opool scrub` (C `zpool scrub`): start / wait / cancel / status.

use anyhow::{bail, Result};
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_SCRUB};

use crate::common::{CommandDescriptor, dispatch_via_fuse, engine_err_text, engine_mode};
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
/// scan, or print the scan status, on the SPA pool. `-p` (pause) and `-r`
/// (resume) are accepted for C-parity but the MVP engine implements only the
/// SCRUB scan verb (K7-6 scope), so they report "not supported".
fn scrub_engine(
    name: &str,
    wait: bool,
    status: bool,
    cancel: bool,
    pause: bool,
    resume: bool,
) -> Result<()> {
    let root = oxidefs_fuse::engine::default_root();
    if !oxidefs_fuse::spa_engine::spa_pool_registered(&root, name) {
        eprintln!("cannot open '{name}': no such pool");
        std::process::exit(1);
    }

    // The MVP engine implements only the SCRUB scan verb; pause/resume map to
    // a `SUSPENDED` state it does not track yet (K7-6 scope).
    if pause || resume {
        let flag = if pause { "-p (pause)" } else { "-r (resume)" };
        eprintln!("cannot scrub '{name}': {flag} is not supported by the engine");
        std::process::exit(1);
    }

    if status {
        // C `zpool scrub -s`: print the `scan:` block (nothing when idle).
        let ps = spa_pool_status(&root, name)
            .map_err(|e| anyhow::anyhow!(engine_err_text(name, "scrub", &e)))?;
        print!("{}", oxidefs_user::pool::render_scan_status(&ps));
        return Ok(());
    }

    let mut pool = oxidefs_fuse::spa_engine::SpaPool::open(&root, name)
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "scrub", &e)))?;

    if cancel {
        pool.cancel_scrub()
            .map_err(|e| anyhow::anyhow!(engine_err_text(name, "cancel scrub", &e)))?;
        return Ok(());
    }

    if wait {
        // C `zpool scrub -w`: start (if not already scanning), then wait.
        if pool.scan_status().is_none() {
            pool.scrub()
                .map_err(|e| anyhow::anyhow!(engine_err_text(name, "scrub", &e)))?;
        }
        pool.wait_op()
            .map_err(|e| anyhow::anyhow!(engine_err_text(name, "wait for scrub", &e)))?;
        return Ok(());
    }

    // Default: start a scrub (C `zpool scrub`).
    pool.scrub()
        .map_err(|e| anyhow::anyhow!(engine_err_text(name, "scrub", &e)))?;
    Ok(())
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

}

//! K1 dispatch-table probe: issue all 44 MVP `IocCmd` variants and assert
//! each returns `ENOSYS`.

use anyhow::{bail, Result};
use oxidefs_ioctl::IocCmd;

/// K1 gate probe: issue **all 44** `IocCmd` variants against `dev` and
/// assert each returns `ENOSYS` (errno 38).
///
/// Must be run as root (or with `CAP_SYS_ADMIN`); otherwise the K1
/// secpolicy check returns `EPERM` before the `ENOSYS` handler stub.
pub(crate) fn probe_dispatch(dev: &str, json: bool) -> Result<()> {
    const EXPECTED: i32 = libc::ENOSYS; // 38

    // Fail fast with a clear message if the device cannot be opened.
    if let Err(oxidefs_user::IoctlError::OpenFailed { path, .. }) =
        oxidefs_user::ioctl_call_on(dev, "probe", IocCmd::PoolStats, 0)
    {
        bail!("cannot open '{path}': device missing (is the oxidefs module loaded?)");
    }

    let mut rows: Vec<(IocCmd, i32)> = Vec::new();
    for cmd in IocCmd::ALL {
        // `zc_name` = "probe": a valid NUL-terminated name (kernel namecheck).
        let errno = match oxidefs_user::ioctl_call_on(dev, "probe", cmd, 0) {
            Ok(_) => -1, // success is not expected in K1
            Err(e) => e.errno().unwrap_or(-1),
        };
        rows.push((cmd, errno));
    }
    let all_enosys = rows.iter().all(|(_, errno)| *errno == EXPECTED);

    if json {
        let out = serde_json::json!({
            "device": dev,
            "expected_errno": EXPECTED,
            "result": if all_enosys { "PASS" } else { "FAIL" },
            "commands": rows.iter().map(|(cmd, errno)| serde_json::json!({
                "command": cmd.to_string(),
                "code": format!("0x{:06x}", cmd.to_u32()),
                "errno": *errno,
                "ok": *errno == EXPECTED,
            })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!(
            "K1 dispatch probe against {dev} ({} commands, expecting errno {} = ENOSYS):",
            rows.len(),
            EXPECTED
        );
        for (cmd, errno) in &rows {
            println!(
                "  {:<16} 0x{:06x}  errno={:<4} {}",
                cmd,
                cmd.to_u32(),
                errno,
                if *errno == EXPECTED { "ok" } else { "MISMATCH" },
            );
        }
    }

    if !all_enosys {
        bail!("K1 gate failed: not all commands returned ENOSYS against {dev}");
    }
    Ok(())
}

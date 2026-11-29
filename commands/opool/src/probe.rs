//! M2 dispatch-table probe: issue all 58 `IocCmd` variants and assert the
//! M2 errno classification against the loaded module.

use anyhow::{bail, Result};
use oxidefs_ioctl::IocCmd;

/// The 25 `IocCmd` variants the M2 module implements (routed to the real
/// `oxidefs-zfs` engine through `oxidefs_kmod_adapter`): the original 10
/// (pool lifecycle + dataset/snapshot ops), M2.5 Group 1 (Clone /
/// DestroySnaps / TmpSnapshot), Group 2 (PoolExport / PoolTryImport /
/// PoolScrub), Group 3 (VdevAdd / VdevRemove / VdevAttach), and Group 4
/// (Send / Receive / SetProp / InheritProp / PoolGetProps / PoolSetProps).
/// A loaded
/// M2 module must return an errno *other than* `ENOSYS` (38) for these —
/// the engine path ran (e.g. `ENOENT` for the "probe" pool name, or `EIO`
/// for a create with no `vdev_root`).
const IMPLEMENTED: [IocCmd; 25] = [
    IocCmd::PoolCreate,
    IocCmd::PoolDestroy,
    IocCmd::PoolImport,
    IocCmd::PoolExport,
    IocCmd::PoolTryImport,
    IocCmd::PoolConfigs,
    IocCmd::PoolStats,
    IocCmd::PoolScrub,
    IocCmd::DatasetListNext,
    IocCmd::SnapshotListNext,
    IocCmd::Create,
    IocCmd::Destroy,
    IocCmd::Snapshot,
    IocCmd::Clone,
    IocCmd::DestroySnaps,
    IocCmd::TmpSnapshot,
    IocCmd::VdevAdd,
    IocCmd::VdevRemove,
    IocCmd::VdevAttach,
    IocCmd::Send,
    IocCmd::Receive,
    IocCmd::SetProp,
    IocCmd::InheritProp,
    IocCmd::PoolGetProps,
    IocCmd::PoolSetProps,
];

/// The 14 `IocCmd` variants with **no** `IOC_TABLE` slot in the module (the
/// dispatch returns `ENOTTY`, errno 25, before the engine is consulted).
const UNREGISTERED: [IocCmd; 14] = [
    IocCmd::PoolCheckpoint,
    IocCmd::PoolDiscardCheckpoint,
    IocCmd::PoolInitialize,
    IocCmd::PoolTrim,
    IocCmd::PoolPrefetch,
    IocCmd::PoolReguid,
    IocCmd::PoolReopen,
    IocCmd::PoolSync,
    IocCmd::PoolWait,
    IocCmd::PoolCondense,
    IocCmd::PoolDdtPrune,
    IocCmd::VdevSplit,
    IocCmd::Clear,
    IocCmd::ErrorLog,
];

/// The M2 errno class of a command (the 25 / 19 / 14 partition).
#[derive(Clone, Copy, PartialEq)]
enum Class {
    /// Registered and engine-implemented: any errno other than `ENOSYS`
    /// proves the engine path ran.
    Implemented,
    /// Registered but not engine-implemented: `ENOTSUP` (95).
    NotSupported,
    /// No dispatch-table slot: `ENOTTY` (25).
    Unregistered,
}

/// Classify a command (the 19 `NotSupported` commands are the complement of
/// the other two sets).
fn class_of(cmd: IocCmd) -> Class {
    if IMPLEMENTED.contains(&cmd) {
        Class::Implemented
    } else if UNREGISTERED.contains(&cmd) {
        Class::Unregistered
    } else {
        Class::NotSupported
    }
}

/// Whether an observed errno satisfies the class's expectation.
fn class_ok(class: Class, errno: i32) -> bool {
    match class {
        Class::Implemented => errno != libc::ENOSYS,
        Class::NotSupported => errno == libc::ENOTSUP,
        Class::Unregistered => errno == libc::ENOTTY,
    }
}

fn class_name(class: Class) -> &'static str {
    match class {
        Class::Implemented => "implemented",
        Class::NotSupported => "notsupported",
        Class::Unregistered => "unregistered",
    }
}

/// M2 gate probe: issue **all 58** `IocCmd` variants against `dev` and assert
/// the M2 classification — the 25 implemented commands return an errno other
/// than `ENOSYS` (the engine ran), the 19 registered-but-unimplemented
/// commands return `ENOTSUP` (95), and the 14 unregistered codes return
/// `ENOTTY` (25).
///
/// Must be run as root (or with `CAP_SYS_ADMIN`); otherwise the secpolicy
/// check returns `EPERM` before any handler.
pub(crate) fn probe_dispatch(dev: &str, json: bool) -> Result<()> {
    // Fail fast with a clear message if the device cannot be opened.
    if let Err(oxidefs_user::IoctlError::OpenFailed { path, .. }) =
        oxidefs_user::ioctl_call_on(dev, "probe", IocCmd::PoolStats, 0)
    {
        bail!("cannot open '{path}': device missing (is the oxidefs module loaded?)");
    }

    let mut rows: Vec<(IocCmd, Class, i32)> = Vec::new();
    for cmd in IocCmd::ALL {
        // `zc_name` = "probe": a valid NUL-terminated name (kernel namecheck).
        let errno = match oxidefs_user::ioctl_call_on(dev, "probe", cmd, 0) {
            Ok(_) => 0, // a success (a live pool op) also satisfies "engine ran"
            Err(e) => e.errno().unwrap_or(-1),
        };
        let class = class_of(cmd);
        rows.push((cmd, class, errno));
    }
    let all_ok = rows
        .iter()
        .all(|(_, class, errno)| class_ok(*class, *errno));

    if json {
        let out = serde_json::json!({
            "device": dev,
            "expectations": {
                "implemented": "errno != 38 (the engine path ran)",
                "notsupported": 95,
                "unregistered": 25,
            },
            "result": if all_ok { "PASS" } else { "FAIL" },
            "commands": rows.iter().map(|(cmd, class, errno)| serde_json::json!({
                "command": cmd.to_string(),
                "code": format!("0x{:06x}", cmd.to_u32()),
                "class": class_name(*class),
                "errno": *errno,
                "ok": class_ok(*class, *errno),
            })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!(
            "M2 dispatch probe against {dev} ({} commands; 25 implemented / 19 ENOTSUP / 14 ENOTTY):",
            rows.len()
        );
        for (cmd, class, errno) in &rows {
            println!(
                "  {:<16} 0x{:06x}  [{:<12}] errno={:<4} {}",
                cmd,
                cmd.to_u32(),
                class_name(*class),
                errno,
                if class_ok(*class, *errno) {
                    "ok"
                } else {
                    "MISMATCH"
                },
            );
        }
    }

    if !all_ok {
        bail!(
            "M2 gate failed: {} of {} commands returned an unexpected errno against {dev}",
            rows.iter().filter(|(_, c, e)| !class_ok(*c, *e)).count(),
            rows.len()
        );
    }
    Ok(())
}

//! M3 driver option (`fuse | kernel | auto`) — the single knob that selects
//! how the control plane is routed (`18_Integrate_..._Lifecycle_Tests.md` §4.1).
//!
//! - **`fuse`** — the control-plane driver the CLI uses today: the in-process
//!   `dispatch_control` / engine-mode path (behind `--mount` / `OFS_ROOT`).
//!   This is "what works today"; a real FUSE-daemon control transport is a
//!   separate, larger piece (the `oxidefs-fuse` crate is a *data-plane* daemon,
//!   not a control-plane transport — see the plan's Q2 resolution).
//! - **`kernel`** — the in-kernel OxideFS module: the command is routed
//!   through `/dev/oxidefs` via the existing ioctl surface.
//! - **`auto`** (the default on Linux) — FUSE available? (`/dev/fuse` present)
//!   → `fuse`; else the kernel module is present? (`/sys/module/oxidefs` +
//!   `/dev/oxidefs`) → `kernel`; else an error with a clear message.
//!
//! The resolver is pure (it reads the spec string + the device table, no
//! process-global), so the CLI binaries cache the result once at startup and
//! every control verb consults the cached value when deciding its dispatch
//! path. `resolve_driver` is `no_std`-independent: it only touches the
//! filesystem table via `std::path::Path::exists`.

/// The resolved control-plane driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Driver {
    /// The in-process control-plane path (engine mode / `--mount`).
    /// This is the FUSE *backend* (the control-plane dispatch over
    /// `oxidefs-server::control`); the data plane (ZPL file I/O) runs
    /// through the same in-process engine.
    Fuse,
    /// The **full** FUSE loadable filesystem driver: the oxidefsd daemon
    /// (`oxidefs-fuse::full`) over `/dev/fuse` — a real FUSE mount
    /// (lookup / getattr / setattr / open / read / write / mkdir / rmdir /
    /// unlink / rename / link / readdir / statfs) driven by POSIX
    /// syscalls. The control plane (pool/dataset management) still goes
    /// through the engine in-process.
    ///
    /// Linux-only.  This is the option the lifecycle suite's "full FUSE
    /// driver" leg uses.
    FuseFull,
    /// The in-kernel OxideFS module (`/dev/oxidefs` ioctl surface).
    Kernel,
    /// The FreeBSD in-kernel OxideFS kernel module (not yet implemented —
    /// a placeholder that will be wired in when the FreeBSD module lands).
    /// Selecting this driver on Linux is a hard error (it is not a
    /// transport that can be routed on this host).
    FreeBSD,
}

impl Driver {
    /// The canonical lowercase name (for diagnostics / `--driver` echoing).
    pub const fn as_str(self) -> &'static str {
        match self {
            Driver::Fuse => "fuse",
            Driver::FuseFull => "fuse_full",
            Driver::Kernel => "kernel",
            Driver::FreeBSD => "freebsd",
        }
    }

    /// True for the FreeBSD in-kernel OxideFS module option. This is a
    /// **prepared, not-yet-implemented** option: the transport exists only
    /// on FreeBSD (the `geom`-based module driver), so it cannot be routed
    /// on a Linux host. The CLI resolves it (so the option is recognized and
    /// documented) but must refuse to dispatch through it with a clear
    /// "not implemented / FreeBSD-only" message.
    pub const fn is_freebsd(self) -> bool {
        matches!(self, Driver::FreeBSD)
    }
}

/// The default kernel device path (overridable per-invocation via `--dev`).
pub const OXIDEFS_DEV: &str = "/dev/oxidefs";

/// Resolve a driver spec (`fuse` / `kernel` / `auto`) to a [`Driver`].
///
/// `spec` is the explicit `--driver` value, or the `OFS_DRIVER` environment
/// variable, or `None` (treated as `auto`). Auto-detection follows the
/// plan's Linux rule: `/dev/fuse` present → `fuse`; else the module is
/// loaded (its `/sys/module` entry + `/dev/oxidefs` node) → `kernel`; else an
/// error naming both the missing prerequisites and the fix.
pub fn resolve_driver(spec: Option<&str>) -> Result<Driver, String> {
    let s = spec
        .map(str::to_lowercase)
        .unwrap_or_else(|| "auto".to_string());
    match s.as_str() {
        "fuse" => Ok(Driver::Fuse),
        "fuse_full" => Ok(Driver::FuseFull),
        "kernel" => Ok(Driver::Kernel),
        "freebsd" => Ok(Driver::FreeBSD),
        "auto" => {
            use std::path::Path;
            if Path::new("/dev/fuse").exists() {
                Ok(Driver::Fuse)
            } else if Path::new("/sys/module/oxidefs").exists() && Path::new(OXIDEFS_DEV).exists() {
                Ok(Driver::Kernel)
            } else {
                Err(
                    "no OxideFS driver available: /dev/fuse is missing (FUSE) and the oxidefs \
                     kernel module is not loaded (no /sys/module/oxidefs or /dev/oxidefs). \
                     Select one explicitly with --driver=fuse or --driver=kernel, or load the \
                     module (insmod kernel/oxidefs-kmodule/oxidefs.ko)."
                        .to_string(),
                )
            }
        }
        other => Err(format!(
            "invalid driver '{other}' (expected fuse, fuse_full, kernel, freebsd, or auto)"
        )),
    }
}

/// True when the error errno (from [`super::ioctl::IoctlError::errno`]) is one
/// of the "not yet implemented / no dispatch slot" codes the M3 kernel leg
/// classifies as **SKIP** rather than FAIL:
///
/// - `ENOTSUP` (95)  — registered but the engine does not implement it;
/// - `ENOSYS` (38)   — the K1 skeleton stub (the module is not the M2+ build);
/// - `ENOTTY` (25)   — the command has no `IOC_TABLE` slot at all.
pub fn is_unsupported_errno(errno: Option<i32>) -> bool {
    matches!(
        errno,
        Some(e) if e == libc::ENOTSUP || e == libc::ENOSYS || e == libc::ENOTTY
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_specs() {
        assert_eq!(resolve_driver(Some("fuse")).unwrap(), Driver::Fuse);
        assert_eq!(resolve_driver(Some("fuse_full")).unwrap(), Driver::FuseFull);
        assert_eq!(resolve_driver(Some("kernel")).unwrap(), Driver::Kernel);
        assert_eq!(resolve_driver(Some("freebsd")).unwrap(), Driver::FreeBSD);
        // Case-insensitive.
        assert_eq!(resolve_driver(Some("FUSE")).unwrap(), Driver::Fuse);
        assert_eq!(resolve_driver(Some("FUSE_FULL")).unwrap(), Driver::FuseFull);
        assert_eq!(resolve_driver(Some("KERNEL")).unwrap(), Driver::Kernel);
        assert_eq!(resolve_driver(Some("FREEBSD")).unwrap(), Driver::FreeBSD);
    }

    #[test]
    fn bad_spec() {
        assert!(resolve_driver(Some("bogus")).is_err());
        assert!(resolve_driver(Some("")).is_err());
    }

    #[test]
    fn driver_as_str() {
        assert_eq!(Driver::Fuse.as_str(), "fuse");
        assert_eq!(Driver::FuseFull.as_str(), "fuse_full");
        assert_eq!(Driver::Kernel.as_str(), "kernel");
        assert_eq!(Driver::FreeBSD.as_str(), "freebsd");
    }

    #[test]
    fn unsupported_errno_class() {
        // Assert against the platform's OWN libc constants, not one OS's
        // numeric values. errno numbers differ between ABIs (Linux
        // ENOTSUP=95 / ENOSYS=38; FreeBSD ENOTSUP=135 / ENOSYS=78), so the
        // invariant under test is "the function recognises the platform's
        // ENOTSUP/ENOSYS/ENOTTY" — which is exactly what the function
        // encodes by comparing against `libc::ENOTSUP || libc::ENOSYS ||
        // libc::ENOTTY`. Hardcoding Linux's 95/38 made this test pass on
        // Linux and fail on FreeBSD (where 95 is ERESTART, not ENOTSUP).
        assert!(is_unsupported_errno(Some(libc::ENOTSUP)));
        assert!(is_unsupported_errno(Some(libc::ENOSYS)));
        assert!(is_unsupported_errno(Some(libc::ENOTTY)));
        // The "not-yet-implemented" set must NOT swallow ordinary errors.
        assert!(!is_unsupported_errno(Some(0))); // success
        assert!(!is_unsupported_errno(Some(libc::ENOENT)));
        assert!(!is_unsupported_errno(None));
    }
}

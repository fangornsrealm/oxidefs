//! FreeBSD tunables provider.
//!
//! | Mode      | Mechanism                                             |
//! |-----------|-------------------------------------------------------|
//! | userspace | `get` = spec default (the same contract as the Linux M2 provider's MVP shape: the live value lives in the C-shim); `set` enforces `Perm::Ro` → `Err(Error::ReadOnly)` |
//! | in-kernel | same trait contract; the C-shim (`oxidefs_tunable_get_u64` / `…_set_u64`) is the actual `SYSCTL_*` entry point (see `mod.rs` `ffi`) |
//!
//! C reference (ZFS FreeBSD port): tunables are exposed as `SYSCTL_INT` /
//! `SYSCTL_ULONG` under `vfs.zfs.*` — see
//! `module/os/freebsd/zfs/sysctl_os.c`:
//!
//! ```c
//! SYSCTL_INT(vfs_zfs_arc, OID_AUTO, free_target, CTLFLAG_RW,
//!     &arc_free_target, 0, "Free memory threshold (KiB)");
//! SYSCTL_UINT64(vfs_zfs_arc, OID_AUTO, target, CTLFLAG_RW,
//!     &zfs_arc_max, 0, "Maximum size of the ARC in bytes");
//! ```
//!
//! and the SPL's `spl_kstat.c` builds the same shape for every
//! Solaris `kstat_create` (a `sysctl_oid` with `CTLFLAG_RW`).
//!
//! The OxideFS MVP pair (`log_level` / `enforce_secpolicy`) is declared
//! on the C-shim as sysctls under `vfs.oxidefs.*` (FreeBSD) or as
//! `module_param_named(…)` (Linux) — the C-shim source is shared and the
//! Rust side only sees the `TunableProvider` trait.

use oxidefs_core::tunables::{
    mvp_spec_panic, TunableId, TunableProvider, TunableSpec, TunableValue,
};
use oxidefs_core::{Error, OxideResult};

/// FreeBSD tunables provider.
///
/// * **`get(id)`** — returns the spec's default.  (The live value lives in
///   the C-shim's backing `SYSCTL_*` entry; the in-kernel C-shim's
///   `oxidefs_tunable_get_u64` is the FFI the M2 provider uses for the
///   hot path — this Rust provider is the trait-shape reference and the
///   userspace test fixture.)
/// * **`set(id, v)`** — enforces `Perm::Ro` → `Err(Error::ReadOnly)`
///   (the trait invariant), otherwise returns `Ok(())`.  (The actual
///   write goes through the C-shim's `SYSCTL_*` write handler.)
/// * **`spec(id)`** / **`all()`** — the `'static` MVP spec table
///   ([`mvp_spec_panic`] / [`oxidefs_core::tunables::MVP_SPECS`]).
#[derive(Debug, Default, Clone, Copy)]
pub struct FreeBsdTunablesProvider;

impl FreeBsdTunablesProvider {
    /// Create a new FreeBSD tunables provider.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl TunableProvider for FreeBsdTunablesProvider {
    fn get(&self, id: TunableId) -> TunableValue {
        let spec = mvp_spec_panic(id);
        spec.default
    }

    fn set(&self, id: TunableId, _v: TunableValue) -> OxideResult<()> {
        let spec = mvp_spec_panic(id);
        if !spec.is_writable() {
            return Err(Error::ReadOnly);
        }
        // The actual write goes through the C-shim's `SYSCTL_*` write
        // handler (in-kernel) or is a no-op (userspace test fixture).
        Ok(())
    }

    fn spec(&self, id: TunableId) -> &'static TunableSpec {
        mvp_spec_panic(id)
    }

    fn all(&self) -> &'static [TunableSpec] {
        oxidefs_core::tunables::MVP_SPECS
    }
}

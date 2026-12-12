//! Linux tunables provider.
//!
//! | Mode      | Mechanism                                              |
//! |-----------|-------------------------------------------------------|
//! | userspace | `get` = spec default (the live value lives in the C-shim); `set` enforces `Perm::Ro` → `Err(Error::ReadOnly)` |
//! | in-kernel | same trait contract; the C-shim's `module_param` variables are the live storage (the M2 provider's in-kernel hot path is expected to add an `oxidefs_tunable_get_u64` / `…_set_u64` pair to `kernel/oxidefs-kmodule/params.c`) |
//!
//! C reference (ZFS Linux port): tunables are exposed as
//! `module_param_named` in `module/zfs/*` and `module/spl/*`:
//!
//! ```c
//! int zfs_arc_max = 0;
//! MODULE_PARM_DESC(zfs_arc_max, "Maximum size of the ARC in bytes");
//! ZFS_MODULE_PARAM(zfs, zfs_, arc_max, "d", 0644);
//! ```
//!
//! The OxideFS MVP pair (`log_level` / `enforce_secpolicy`) is declared
//! on the kmodule's C-shim as `module_param_named(…)` (see
//! `kernel/oxidefs-kmodule/params.c`); this Rust provider is the
//! trait-shape reference and the userspace test fixture.

use oxidefs_core::tunables::{
    mvp_spec_panic, TunableId, TunableProvider, TunableSpec, TunableValue,
};
use oxidefs_core::{Error, OxideResult};

/// Linux tunables provider.
///
/// * **`get(id)`** — returns the spec's default.  (The live value lives
///   in the C-shim's backing `module_param` variable; the in-kernel
///   C-shim's `oxidefs_tunable_get_u64` is the FFI the M2 provider uses
///   for the hot path — this Rust provider is the trait-shape reference
///   and the userspace test fixture.)
/// * **`set(id, v)`** — enforces `Perm::Ro` → `Err(Error::ReadOnly)`
///   (the trait invariant), otherwise returns `Ok(())`.  (The actual
///   write goes through the C-shim's `module_param` write handler.)
/// * **`spec(id)`** / **`all()`** — the `'static` MVP spec table
///   ([`mvp_spec_panic`] / [`oxidefs_core::tunables::MVP_SPECS`]).
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxTunablesProvider;

impl LinuxTunablesProvider {
    /// Create a new Linux tunables provider.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl TunableProvider for LinuxTunablesProvider {
    fn get(&self, id: TunableId) -> TunableValue {
        let spec = mvp_spec_panic(id);
        spec.default
    }

    fn set(&self, id: TunableId, _v: TunableValue) -> OxideResult<()> {
        let spec = mvp_spec_panic(id);
        if !spec.is_writable() {
            return Err(Error::ReadOnly);
        }
        // The actual write goes through the C-shim's `module_param`
        // write handler (in-kernel) or is a no-op (userspace test
        // fixture).
        Ok(())
    }

    fn spec(&self, id: TunableId) -> &'static TunableSpec {
        mvp_spec_panic(id)
    }

    fn all(&self) -> &'static [TunableSpec] {
        oxidefs_core::tunables::MVP_SPECS
    }
}

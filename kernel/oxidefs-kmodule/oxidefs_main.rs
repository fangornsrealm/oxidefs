// SPDX-License-Identifier: GPL-2.0

//! OxideFS in-kernel Rust module — **K1 skeleton, Part A (compat-routed)**.
//!
//! Exposes a character device `/dev/oxidefs` and a `zfs_ioc_vec`-style
//! dispatch table over the `ZFS_IOC_*` control plane. **Every MVP handler is a
//! stub that returns `ENOSYS`** (the real engine lands in Part B). This file is
//! the *stable* half of the module: it contains only the version-independent
//! logic (dispatch table, errno precedence, name check, secpolicy) and routes
//! **every** version-sensitive `kernel`-crate API through the `compat` module
//! (`compat.rs`). That is Gate A (PLAN_KMOD_ENGINE.md §1.4/§1.6): the volatile
//! APIs — the misc-device vtable, the user-space copy helpers, the `CStr`
//! device name, `ENOSYS`, and pinned-heap `KBox` construction — are named only
//! in `compat.rs`, so a kernel-series API shift is a one-file change and this
//! file is untouched.
//!
//! # Gate A grep gate
//!
//! This file must contain **no** direct reference to any (b)-class,
//! version-sensitive kernel API:
//!
//! ```text
//! ! grep -nE '<volatile-api-names>' oxidefs_main.rs    (the §1.6 gate)
//! ```
//!
//! (The `module!` macro below uses a plain `"oxidefs"` string literal for its
//! `name:` field, which the kernel expands internally — it does not call the
//! version-volatile C-string literal macro; the device name `CStr` used by the
//! `compat` layer is `compat::cstr::NAME`.)
//!
//! # ABI surface
//!
//! - **Device:** `/dev/oxidefs` via the misc-device API (opaque
//!   `compat::misc::Registration<OxidefsOps>`). 6.18 has no Rust `cdev` API;
//!   the misc device is the idiomatic in-kernel Rust char device and has
//!   identical `ioctl` semantics.
//! - **Wire struct:** `zfs_cmd_t` — 13744 bytes, `zc_name` at offset 0.
//! - **Dispatch:** `vecnum = cmd - ZFS_IOC_FIRST (0x5a00)`; a sparse table of
//!   the **43 unique** MVP codes (44 `IocCmd` variants — `VdevGetProp` and
//!   `VdevGetProps` share code `0x5a55`). Unregistered slots → `ENOTTY`.
//! - **secpolicy:** `CAP_SYS_ADMIN` for every command (the dominant Linux
//!   OpenZFS policy); gated by the `enforce_secpolicy` module parameter.
//! - **errno:** unknown / unregistered code → `ENOTTY`; all MVP commands →
//!   `ENOSYS`.
//!
//! # errno precedence (per ioctl, mirroring C `zfsdev_ioctl_common`)
//!
//! 1. range check (outside `[ZFS_IOC_FIRST, ZFS_IOC_LAST)`) → `ENOTTY`
//! 2. unregistered table slot → `ENOTTY`
//! 3. `copy_from_user` of `zc_name` (bad user ptr) → `EFAULT`
//! 4. `zc_name` not NUL-terminated within `MAXNAMELEN` → `EINVAL`
//! 5. secpolicy (`CAP_SYS_ADMIN` absent) → `EPERM`
//! 6. handler stub → `ENOSYS`

mod compat;

// TEMP probe: force rustc to load the adapter's full metadata chain.
#[allow(dead_code)]
fn _adapter_probe() -> &'static str {
    core::any::type_name::<oxidefs_kmod_adapter::OxidefsContext>()
}

#[allow(dead_code)]
fn _crypto_probe() -> u8 {
    use hmac::Mac;
    use sha2::digest::Update;
    type HmacSha256 = hmac::Hmac<sha2::Sha256>;
    let mut m = HmacSha256::new_from_slice(b"key").unwrap();
    Update::update(&mut m, b"message");
    m.finalize().into_bytes()[0]
}

use kernel::device::Device;
use kernel::prelude::*;
use kernel::sync::aref::ARef;

// ─────────────────────────────────────────────────────────────────────
// ABI constants (mirrors `include/sys/fs/zfs.h` + `oxidefs-core::cabi`).
// These are version-independent wire facts, not kernel APIs.
// ─────────────────────────────────────────────────────────────────────

/// `ZFS_IOC_FIRST = ('Z' << 8)` → `0x5a00`.
const ZFS_IOC_FIRST: u32 = 0x5a_00;
/// `ZFS_IOC_LAST = 0x5a89`. The dispatch table spans
/// `ZFS_IOC_LAST - ZFS_IOC_FIRST` = 137 slots.
const ZFS_IOC_LAST: u32 = 0x5a_89;
/// Number of dispatch slots (indices `0 .. ZFS_IOC_LAST - ZFS_IOC_FIRST`).
const IOC_TABLE_LEN: usize = (ZFS_IOC_LAST - ZFS_IOC_FIRST) as usize; // 137
/// `sizeof(zfs_cmd_t)` — C `_Static_assert(sizeof(zfs_cmd_t) == MAXPATHLEN*3
/// + MAXNAMELEN + 1200)` = 13744. (K1 reads only the `zc_name` prefix; Part B
/// reads the whole struct.)
const ZFS_CMD_T_SIZE: usize = 4096 * 3 + 256 + 1200; // 13744
/// `MAXNAMELEN` — pool/dataset name max (bytes, incl. NUL).
const MAXNAMELEN: usize = 256;
/// Linux `CAP_SYS_ADMIN` capability number.
const CAP_SYS_ADMIN: i32 = 21;

// ─────────────────────────────────────────────────────────────────────
// `zfs_ioc_vec` dispatch table
//
// A sparse mirror of C `zfs_ioc_vec[]`: index = `cmd - ZFS_IOC_FIRST`, entry
// = the command name (used for kmsg logging and as the "registered" marker).
// In Part B the entry grows into a handler function pointer; in K1 every
// registered entry routes to the same `ENOSYS` stub. `None` = the slot is
// not part of the MVP set → `ENOTTY`.
// ─────────────────────────────────────────────────────────────────────
const IOC_TABLE: [Option<&'static str>; IOC_TABLE_LEN] = {
    let mut t = [None; IOC_TABLE_LEN];

    // Dense core block 0x00–0x1c (POOL_* / VDEV_* / dataset / send-receive).
    t[0x00] = Some("POOL_CREATE");
    t[0x01] = Some("POOL_DESTROY");
    t[0x02] = Some("POOL_IMPORT");
    t[0x03] = Some("POOL_EXPORT");
    t[0x04] = Some("POOL_CONFIGS");
    t[0x05] = Some("POOL_STATS");
    t[0x06] = Some("POOL_TRYIMPORT");
    t[0x07] = Some("POOL_SCAN");
    t[0x08] = Some("POOL_FREEZE");
    t[0x09] = Some("POOL_UPGRADE");
    t[0x0a] = Some("POOL_GET_HISTORY");
    t[0x0b] = Some("VDEV_ADD");
    t[0x0c] = Some("VDEV_REMOVE");
    t[0x0d] = Some("VDEV_SET_STATE");
    t[0x0e] = Some("VDEV_ATTACH");
    t[0x0f] = Some("VDEV_DETACH");
    t[0x10] = Some("VDEV_SETPATH");
    t[0x11] = Some("VDEV_SETFRU");
    t[0x12] = Some("OBJSET_STATS");
    t[0x13] = Some("OBJSET_ZPLPROPS");
    t[0x14] = Some("DATASET_LIST_NEXT");
    t[0x15] = Some("SNAPSHOT_LIST_NEXT");
    t[0x16] = Some("SET_PROP");
    t[0x17] = Some("CREATE");
    t[0x18] = Some("DESTROY");
    t[0x19] = Some("ROLLBACK");
    t[0x1a] = Some("RENAME");
    t[0x1b] = Some("RECV");
    t[0x1c] = Some("SEND");

    // Sparse tail (platform / later-allocated commands).
    t[0x23] = Some("SNAPSHOT");
    t[0x26] = Some("POOL_SET_PROPS");
    t[0x27] = Some("POOL_GET_PROPS");
    t[0x2b] = Some("INHERIT_PROP");
    t[0x37] = Some("TMP_SNAPSHOT");
    t[0x38] = Some("OBJ_TO_STATS");
    t[0x3a] = Some("SPACE_SNAPS");
    t[0x3b] = Some("DESTROY_SNAPS");
    t[0x3e] = Some("SEND_PROGRESS");
    t[0x40] = Some("SEND_NEW");
    t[0x41] = Some("SEND_SPACE");
    t[0x42] = Some("CLONE");
    t[0x55] = Some("VDEV_GET_PROPS"); // VdevGetProp and VdevGetProps share this code
    t[0x57] = Some("POOL_SCRUB");

    t
};

// Sanity: exactly 43 registered MVP codes (44 IocCmd variants, 43 unique).
const fn ioc_table_count(t: &[Option<&str>]) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i < t.len() {
        if t[i].is_some() {
            n += 1;
        }
        i += 1;
    }
    n
}
const _IOC_COUNT: usize = ioc_table_count(&IOC_TABLE);
const _: () = assert!(_IOC_COUNT == 43);

// ─────────────────────────────────────────────────────────────────────
// C-shim externs
//
// `params.c` (linked into this module) defines the `module_param` variables
// with external linkage so they can be read here. `capable()` is an exported
// kernel C symbol used for the `CAP_SYS_ADMIN` secpolicy check — the in-kernel
// Rust API for capability checks is absent in the target series. These are
// stable C bindings, not the version-volatile `kernel`-crate APIs that
// `compat` isolates.
// ─────────────────────────────────────────────────────────────────────
extern "C" {
    /// `log_level` module parameter (`uint`, default 6).
    static oxidefs_log_level: u32;
    /// `enforce_secpolicy` module parameter (`bool`, default 1).
    static oxidefs_enforce_secpolicy: u8;
    /// `int capable(int cap)` — 1 if the current cred holds `cap`, else 0.
    fn capable(cap: i32) -> i32;
}

/// Read the current `log_level` module parameter.
unsafe fn ox_loglevel() -> u32 {
    unsafe { oxidefs_log_level }
}

/// Emit a message at the given severity, honouring the `log_level` module
/// parameter. Kernel log priorities (lower = more severe): 3 = ERR, 4 =
/// WARNING, 6 = INFO, 7 = DEBUG. A message of severity `S` fires when
/// `log_level >= S`. (The kernel's own console loglevel is separate; this
/// param is the *user*-controllable gate.)
///
/// The kernel printk call itself is isolated in `compat::log` (Gate A §1.4): the
/// `pr_*!` macros re-route a captured (non-literal) format token differently on
/// the 7.x series than on 6.18, so the format string is built with `format_args!`
/// here (where it is still a literal) and the level function in `compat::log`
/// issues the single, uniform kernel printk call.
macro_rules! oxlog {
    (err,  $fmt:literal $(, $arg:tt)*) => { if unsafe { ox_loglevel() } >= 3 { compat::log::err  (format_args!($fmt $(, $arg)*)) } };
    (warn, $fmt:literal $(, $arg:tt)*) => { if unsafe { ox_loglevel() } >= 4 { compat::log::warn (format_args!($fmt $(, $arg)*)) } };
    (info, $fmt:literal $(, $arg:tt)*) => { if unsafe { ox_loglevel() } >= 6 { compat::log::info (format_args!($fmt $(, $arg)*)) } };
    (dbg,  $fmt:literal $(, $arg:tt)*) => { if unsafe { ox_loglevel() } >= 7 { compat::log::debug(format_args!($fmt $(, $arg)*)) } };
}

// ─────────────────────────────────────────────────────────────────────
// Core ioctl dispatch (version-independent; the K1 logic lives here).
//
// Every user<->kernel copy goes through `compat::uaccess` and every errno
// through `compat::err`, so this body is stable across 6.18 / 6.19 / 7.x.
// ─────────────────────────────────────────────────────────────────────
fn dispatch(me: &OxidefsOps, cmd: u32, arg: usize) -> Result<isize> {
    let _dev = &me.dev; // (kept for `dev_info!`-style logging in later phases)

    // 1. Range check.
    if cmd < ZFS_IOC_FIRST || cmd >= ZFS_IOC_LAST {
        oxlog!(dbg, "ioctl: cmd 0x{:06x} out of range -> ENOTTY", cmd);
        return Err(compat::err::ENOTTY);
    }
    let vecnum = (cmd - ZFS_IOC_FIRST) as usize;

    // 2. Sparse table lookup.
    let Some(name) = IOC_TABLE[vecnum] else {
        oxlog!(
            dbg,
            "ioctl: cmd 0x{:06x} (vecnum {vecnum}) unregistered -> ENOTTY",
            cmd
        );
        return Err(compat::err::ENOTTY);
    };

    // 3. Copy in the `zc_name` prefix (proves `arg` is a readable user ptr
    //    -> `EFAULT`). Part B will copy the full `ZFS_CMD_T_SIZE`-byte struct
    //    through the same `compat::uaccess::read_bytes` (const-generic `N`).
    let _cmd_size = ZFS_CMD_T_SIZE; // (documented intent; see Part B)
    let mut zc_name = [0u8; MAXNAMELEN];
    compat::uaccess::read_bytes(&mut zc_name, arg)?;

    // 4. `zc_name` must be NUL-terminated within MAXNAMELEN (C `zfs_namecheck`).
    if zc_name.iter().position(|&b| b == 0).is_none() {
        oxlog!(
            err,
            "ioctl: {name} zc_name not NUL-terminated in MAXNAMELEN -> EINVAL"
        );
        return Err(compat::err::EINVAL);
    }

    // 5. secpolicy: CAP_SYS_ADMIN for every command (gated by the module
    //    parameter so local testing can bypass it).
    if unsafe { oxidefs_enforce_secpolicy } != 0 && unsafe { capable(CAP_SYS_ADMIN) } == 0 {
        oxlog!(warn, "ioctl: {name} denied (no CAP_SYS_ADMIN) -> EPERM");
        return Err(compat::err::EPERM);
    }

    // 6. Handler stub: K1 has no engine — every MVP command is unimplemented.
    oxlog!(dbg, "ioctl: {name} (vecnum {vecnum}) -> ENOSYS");
    Err(compat::err::enosys())
}

// ─────────────────────────────────────────────────────────────────────
// Per-open device state (the "private data" for an open `/dev/oxidefs`).
//
// `OxidefsOps` implements `compat::misc::DeviceOps`; `compat` wraps it in its
// `CompatDevice` vtable impl. This struct is the stable, version-independent
// half: it holds only the owning device reference.
// ─────────────────────────────────────────────────────────────────────
struct OxidefsOps {
    /// Owning reference to the misc device (for `dev_info!`-style logging).
    dev: ARef<Device>,
}

impl compat::misc::DeviceOps for OxidefsOps {
    /// Build the per-open state from the misc device's reference (the
    /// access-check / open factory the kernel `open` vtable hook runs).
    fn create(device: &Device) -> Result<Self, Error> {
        let dev = ARef::from(device);
        oxlog!(dbg, "/dev/oxidefs opened");
        Ok(OxidefsOps { dev })
    }

    /// Per-command dispatch — the K1 `dispatch` body. The vtable hands us
    /// `&self`; the `dispatch` body works directly off that stable view.
    fn ioctl(&self, cmd: u32, arg: usize) -> Result<isize> {
        dispatch(self, cmd, arg)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Module
// ─────────────────────────────────────────────────────────────────────
module! {
    type: OxidefsModule,
    name: "oxidefs",
    authors: ["OxideFS"],
    description: "OxideFS: ZFS-compatible char device (K1 skeleton)",
    license: "GPL",
}

/// Logs the module unload. (The `#[pin_data]` module struct itself may not
/// implement `Drop`; a plain field's `Drop` fires when the module is dropped.)
struct UnloadLog;

impl Drop for UnloadLog {
    fn drop(&mut self) {
        oxlog!(info, "K1 skeleton module unloading\n");
    }
}

#[pin_data]
struct OxidefsModule {
    /// The registered `/dev/oxidefs` misc device, opaque to this file: its
    /// concrete type is `compat::misc::Registration<OxidefsOps>` (a
    /// the kernel's concrete misc-device registration type on the kernel path),
    /// so the volatile `miscdevice` API is named only in `compat.rs`.
    #[pin]
    _miscdev: compat::misc::Registration<OxidefsOps>,
    _unload_log: UnloadLog,
}

impl kernel::InPlaceModule for OxidefsModule {
    fn init(_module: &'static ThisModule) -> impl PinInit<Self, Error> {
        // NB: the kernel already prefixes the module name ("oxidefs:"), so
        // don't repeat it in the message.
        //
        // E0.1 (Part B §2.1): the OxideFS engine core (`oxidefs_core`, built
        // against this tree's `core` rmeta by `rust/build-libs.sh`) is linked
        // into this module; Part B dispatches the MVP commands through it
        // instead of the `ENOSYS` stubs. Until then this probe pins the
        // engine's errno mapping at the module boundary and proves the rlib
        // chain (`oxidefs_core` -> `serde` -> `serde_core` -> host
        // `serde_derive`, `alloc`, `libc` shim) links and runs.
        let probe = oxidefs_core::Error::NotFound.to_errno();
        oxlog!(
            info,
            "K1 skeleton module loading (engine errno probe = {probe})\n"
        );

        // Register the device through `compat` (the version-sensitive
        // misc-device options / `register` call is isolated there).
        try_pin_init! {
            Self {
                _miscdev <- compat::misc::register::<OxidefsOps>(),
                _unload_log: UnloadLog,
            }
        }
    }
}

// SPDX-License-Identifier: GPL-2.0

//! OxideFS FreeBSD in-kernel module — the Rust half.
//!
//! The FreeBSD companion to `kernel/oxidefs-kmodule/oxidefs_main.rs`.
//! The two are structurally identical in the parts that matter for
//! correctness — the dispatch table, the errno precedence chain, and the
//! engine dispatch — because they drive the *same*
//! `oxidefs_kmod_adapter::dispatch::dispatch` over the *same*
//! `PoolBackend` and `OxidefsContext`. The differences are OS-specific:
//!
//! | Concern              | Linux module                          | FreeBSD module (this file)                  |
//! |----------------------|---------------------------------------|---------------------------------------------|
//! | User↔kernel copy     | `copy_from_user` / `copy_to_user`     | `copyin` / `copyout` (C-shim)                |
//! | Secpolicy            | `capable(CAP_SYS_ADMIN)`              | `priv_check_cred(PRIV_VFS_MOUNT)` (in the C-shim's `d_ioctl`) |
//! | Device registration  | `miscdevice` via the `kernel` crate   | `cdevsw` / `make_dev_s` (C-shim `oxidefs_cdev.c`) |
//! | Allocator            | `kmalloc` + pre-pinned pool           | `malloc(M_SOLARIS)` / `free(M_SOLARIS)`      |
//! | Module entry         | `module!` macro + `InPlaceModule`     | `DECLARE_MODULE` + `MOD_LOAD`/`MOD_UNLOAD`   |
//!
//! # Testable under `std`
//!
//! The pure control-plane logic (the `IOC_TABLE`, the `dispatch`
//! function, the nvlist pointer rewrite) is written against a
//! `UserAccess` trait. The std test build provides a `memcpy`-backed
//! `UserAccess` impl (the test pointers are in-process addresses); the
//! kernel build provides the real impl (the `copyin` / `copyout` C-shim
//! symbols in `oxidefs_backend.c`). This is what makes the logic
//! unit-testable without a kernel.
//!
//! The kernel-only glue (the `#[global_allocator]`, the
//! `#[alloc_error_handler]` OOM path, the `#[no_mangle]`
//! `oxidefs_engine_init` / `_dispatch` / `_shutdown` entry points, and
//! the `extern "C"` FFI declarations) is gated behind `#[cfg(kernel)]`
//! (the Makefile passes `--cfg kernel`) and is **never** compiled in
//! the std test build.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec::Vec;

use oxidefs_core::Txg;
use oxidefs_kmod_adapter::dispatch::PoolBackend;
use oxidefs_kmod_adapter::wire::ZfsCmdWire;
use oxidefs_kmod_adapter::OxidefsContext;

mod backend;

// ─────────────────────────────────────────────────────────────────────
// ABI constants (version-independent wire facts).
// ─────────────────────────────────────────────────────────────────────

/// `ZFS_IOC_FIRST = ('Z' << 8)` → `0x5a00`.
const ZFS_IOC_FIRST: u32 = 0x5a_00;
/// `ZFS_IOC_LAST = 0x5a89` (the adapter's dispatch table spans this
/// inclusive range; the wire constants in
/// `crates/oxidefs-kmod-adapter/src/dispatch.rs` define the same).
const ZFS_IOC_LAST: u32 = 0x5a_89;
/// Number of dispatch slots (indices `0 .. ZFS_IOC_LAST - ZFS_IOC_FIRST`).
const IOC_TABLE_LEN: usize = (ZFS_IOC_LAST - ZFS_IOC_FIRST) as usize;
/// `MAXNAMELEN` — pool/dataset name max (bytes, incl. NUL).
const MAXNAMELEN: usize = oxidefs_core::cabi::MAXNAMELEN;
/// `MAXPATHLEN` (the `zc_name` field's length — 4096 bytes). Test-only:
/// the std test build's control-plane harness uses it to place the
/// `zc_nvlist_*` pointer/size fields at their `zfs_cmd_t` offsets.
#[cfg(test)]
const MAXPATHLEN: usize = oxidefs_core::cabi::MAXPATHLEN;
/// `oxidefs_kmod_adapter::wire::MAX_NVLIST_SRC_SIZE` (1 MiB — the
/// input nvlist's bound; a user-declared larger size is `EINVAL`).
const MAX_NVLIST_SRC_SIZE: usize = 1 << 20;

// ─────────────────────────────────────────────────────────────────────
// `zfs_ioc_vec` dispatch table (identical to the Linux module).
//
// A sparse mirror of C `zfs_ioc_vec[]`: index = `cmd - ZFS_IOC_FIRST`,
// entry = the command name (used for logging and as the "registered"
// marker). Every registered entry routes to the M2 engine dispatch
// (the implemented commands run for real; the registered-but-unimplemented
// ones come back as the engine's `ENOTSUP`). `None` = the slot is not
// part of the MVP set → `ENOTTY`.
// ─────────────────────────────────────────────────────────────────────

const IOC_TABLE: [Option<&'static str>; IOC_TABLE_LEN] = {
    let mut t = [None; IOC_TABLE_LEN];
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
    t[0x55] = Some("VDEV_GET_PROPS");
    t[0x57] = Some("POOL_SCRUB");
    t
};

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
// The user↔kernel copy seam (the OS-specific half).
//
// The engine (`oxidefs_kmod_adapter::dispatch::dispatch`) dereferences
// the wire's `zc_nvlist_src` / `zc_nvlist_dst` pointers **directly**
// (the `nvlist_src_bytes()` in `oxidefs-kmod-adapter/src/wire.rs` does
// `core::slice::from_raw_parts(self.nvlist_src(), size)`). In the
// kernel build those are *user* addresses, so the `dispatch` below
// copies the payloads to/from kernel buffers and rewrites the wire's
// pointers before the engine runs. In the std test build the pointers
// are in-process addresses and the same `memcpy` seam works
// identically — the two builds exercise the *same* control-plane
// code.
// ─────────────────────────────────────────────────────────────────────

/// The user↔kernel byte copy (Linux `copy_from_user` / `copy_to_user`;
/// FreeBSD `copyin` / `copyout`; the std test build a plain `memcpy`).
trait UserAccess {
    /// Copy `dst.len()` bytes from address `src_addr` into kernel
    /// buffer `dst`. Returns `Ok(())` on success, or `Err(14)`
    /// (`EFAULT`) on a bad source pointer.
    fn read(&self, dst: &mut [u8], src_addr: usize) -> Result<(), i32>;
    /// Copy `src.len()` bytes from kernel buffer `src` into address
    /// `dst_addr`. Returns `Ok(())` on success, or `Err(14)` (`EFAULT`)
    /// on a bad destination pointer.
    fn write(&self, dst_addr: usize, src: &[u8]) -> Result<(), i32>;
}

/// `EFAULT` (14 on both Linux and FreeBSD).
const EFAULT: i32 = 14;
/// `ENOTTY` (25 on both).
const ENOTTY: i32 = 25;
/// `EINVAL` (22 on both).
const EINVAL: i32 = 22;

/// The engine's canonical errno table (`oxidefs_kernel::errno`) carries
/// **Linux** values (its module doc is explicit about this: "a FreeBSD
/// front-end must translate via its own errno mapping layer rather than
/// consuming these numbers directly"). The numbers in the set this
/// module's dispatch path returns that *differ* on FreeBSD (verified
/// against `sys/sys/errno.h` in `kernel/freebsd-src-15.0`):
///
///   | errno             | Linux | FreeBSD |
///   |-------------------|-------|---------|
///   | `ENAMETOOLONG`    |    36 |      63 |
///   | `ENOSYS`          |    38 |      78 |
///   | `ENOTEMPTY`       |    39 |      66 |
///   | `ELOOP`           |    40 |      62 |
///   | `ENOTSUP`         |    95 |      45 |
///   | `EPROTONOSUPPORT` |    93 |      43 |
///   | `ECONNABORTED`    |   103 |      53 |
///   | `ETIMEDOUT`       |   110 |      60 |
///   | `ESTALE`          |   116 |      70 |
///   | `EDQUOT`          |   122 |      69 |
///
/// All the others the engine reports (`EPERM`, `ENOENT`, `EINTR`,
/// `EIO`, `ENXIO`, `EACCES`, `EBUSY`, `EEXIST`, `ENOTDIR`, `EISDIR`,
/// `EINVAL`, `ENOTTY`, `ENODEV`, `ENOSPC`, `EROFS`, `EPIPE`,
/// `EFAULT`, `ENOMEM`) are identical on both OSes and pass through
/// unchanged. This table is the single place the translation lives;
/// `dispatch` calls `to_freebsd_errno` on every errno it is about to
/// return (and on the one it stores in `zc_cookie`).
const fn to_freebsd_errno(e: i32) -> i32 {
    match e {
        36 => 63, // ENAMETOOLONG
        38 => 78, // ENOSYS
        39 => 66, // ENOTEMPTY
        40 => 62, // ELOOP
        95 => 45, // ENOTSUP
        93 => 43, // EPROTONOSUPPORT
        103 => 53, // ECONNABORTED
        110 => 60, // ETIMEDOUT
        116 => 70, // ESTALE
        122 => 69, // EDQUOT
        _ => e,
    }
}

// ─────────────────────────────────────────────────────────────────────
// The pure control plane (testable under `std`).
//
// This function implements the exact same logic as the Linux module's
// `dispatch` + `engine_dispatch` in
// `kernel/oxidefs-kmodule/oxidefs_main.rs`. The errno precedence is:
//
//   1. range check (outside `[ZFS_IOC_FIRST, ZFS_IOC_LAST)`) → `ENOTTY`
//   2. unregistered table slot → `ENOTTY`
//   3. `zc_name` not NUL-terminated within `MAXNAMELEN` → `EINVAL`
//   4. `zc_nvlist_src_size` exceeds `MAX_NVLIST_SRC_SIZE` → `EINVAL`
//   5. copy the input nvlist (user → kernel), rewrite the wire pointer
//   6. engine dispatch (`oxidefs_kmod_adapter::dispatch::dispatch`) →
//      the command's errno (the adapter's `errno_of` table maps
//      `oxidefs_core::Error` to a positive errno; `dispatch` returns
//      the **negative** of that)
//   7. on success: copy the reply nvlist (kernel → user), restore the
//      wire's `zc_nvlist_dst` to the user's original pointer, set
//      `zc_cookie` = 0, write the `zfs_cmd_t` back to the buffer
//   8. on failure: translate the errno to the FreeBSD value, set
//      `zc_cookie` to the errno, write the `zfs_cmd_t` back
//      (best-effort — the errno is authoritative), return the errno
//
// The `copyin` / `copyout` of the *`zfs_cmd_t` itself* is the C-shim's
// job (its `d_ioctl` handler — it owns the user address and the
// kernel buffer); this function receives the already-copied kernel
// buffer `zc` and writes its result back to it.
//
// The secpolicy check is **not** in this chain — the C-shim's
// `d_ioctl` handler runs it *before* calling the Rust engine (the C
// side owns the `struct thread *` + `ucred *`).
// ─────────────────────────────────────────────────────────────────────

/// The control-plane entry point.
///
/// @ctx:      the module's `OxidefsContext` registry.
/// @backend:  the module's `PoolBackend` (the `OxidefsKernelBackend` in
///            the kernel build; a test double in the std test build —
///            the trait is the seam, the engine dispatch is the same
///            either way).
/// @uaccess:  the user↔kernel copy seam.
/// @cmd:      the ioctl command code.
/// @zc:       the **kernel** buffer holding the `zfs_cmd_t` (the
///            C-shim `copyin`'d the user's `zfs_cmd_t` into it). The
///            input/reply nvlist addresses come from the wire's own
///            `zc_nvlist_src` / `zc_nvlist_dst` fields (user addresses
///            in the kernel build, in-process pointers in the std test
///            build) — no separate parameters.
///
/// Returns `Ok(0)` on success (the `zfs_cmd_t` in `zc` holds the
/// reply — `zc_cookie == 0`, `zc_nvlist_dst_filled == 1`), or
/// `Err(errno)` (a **positive** errno — the FreeBSD `d_ioctl`
/// convention; the C-shim returns it as the `errno` the user's
/// `ioctl(2)` syscall sees — and the `zfs_cmd_t` in `zc` holds
/// `zc_cookie == errno`).
fn dispatch(
    ctx: &OxidefsContext,
    backend: &dyn PoolBackend,
    uaccess: &dyn UserAccess,
    cmd: u32,
    zc: *mut u8,
) -> Result<i32, i32> {
    // 1. Range check.
    if cmd < ZFS_IOC_FIRST || cmd >= ZFS_IOC_LAST {
        return Err(ENOTTY);
    }
    let vecnum = (cmd - ZFS_IOC_FIRST) as usize;

    // 2. Sparse table lookup.
    let name = IOC_TABLE[vecnum].ok_or(ENOTTY)?;

    // 3. Reconstitute the `ZfsCmdWire` from the kernel buffer `zc`.
    //    `ZfsCmd` is pure POD (only `[c_char; N]` arrays + integers, no
    //    `Drop`), so `copy_nonoverlapping` into a fresh `Box` is sound and
    //    — critically — never materializes the 13 848-byte value as a stack
    //    temporary. `read_unaligned` would: its return value is the whole
    //    struct, and the 2026-12-20 PANIC was exactly that 13 KiB stack
    //    local (+ the engine frames below) overflowing the 8 KiB FreeBSD
    //    kernel stack on the ioctl path. A `copy_nonoverlapping` keeps
    //    `dispatch`'s frame tiny (just the two heap-backed `Vec<u8>` nvlist
    //    scratch buffers below).
    // SAFETY: `zc` is a valid, readable buffer of at least
    // `size_of::<ZfsCmdWire>()` bytes (the C-shim's
    // `malloc(OXFS_ZFS_CMD_T_SIZE)` — the size const assert in
    // `oxidefs-kmod-adapter/src/wire.rs` pins the two equal); `ZfsCmd` is
    // trivially copyable (POD), so the raw byte copy constructs a valid
    // `ZfsCmdWire`.
    let mut wire: Box<ZfsCmdWire> = {
        // `ManuallyDrop` keeps the source `Box<MaybeUninit<ZfsCmdWire>>` from
        // being dropped (which would free the same memory that
        // `Box::from_raw(raw)` below takes ownership of).
        let mut boxed = core::mem::ManuallyDrop::new(Box::<ZfsCmdWire>::new_uninit());
        // The `Box`'s *pointee* (the heap buffer), NOT the address of the
        // `Box` smart-pointer value. The old `addr_of_mut!(*boxed)` yielded
        // the 8-byte stack slot that *holds* the pointer (proven: it lowered
        // to `leaq 0x9f0(%rsp),%rdi`, so the 13 848-byte `copy_nonoverlapping`
        // wrote the wire onto the 2 664-byte stack frame — the 2026-12-20
        // 15:08 NOFAULT-guard-page panic). `as_mut_ptr()` on the `Box` yields
        // the pointee (heap); `ManuallyDrop<Box<_>>` derefs to `Box<_>`.
        let raw: *mut ZfsCmdWire = boxed.as_mut_ptr().cast::<ZfsCmdWire>();
        unsafe {
            core::ptr::copy_nonoverlapping(
                zc,
                raw.cast::<u8>(),
                core::mem::size_of::<ZfsCmdWire>(),
            );
            Box::from_raw(raw)
        }
    };

    // 4. `zc_name` NUL-termination check (the C `zfs_namecheck`): the
    //    first `MAXNAMELEN` bytes of the wire must contain a NUL byte
    //    (a name of >= `MAXNAMELEN` bytes is too long — no room for
    //    the NUL).
    if wire.as_bytes()[..MAXNAMELEN].iter().position(|&b| b == 0).is_none() {
        return Err(EINVAL);
    }

    // 5. `zc_nvlist_src_size` bound check.
    let src_size = wire.nvlist_src_size() as usize;
    if src_size > MAX_NVLIST_SRC_SIZE {
        return Err(EINVAL);
    }

    // 6. Copy the input nvlist (caller address → kernel buffer) and
    //    rewrite the wire's pointer (the engine dereferences the wire
    //    pointer directly — see the `nvlist_src_bytes()` safety note in
    //    `oxidefs-kmod-adapter/src/wire.rs`). The caller's input
    //    nvlist address is the wire's own `zc_nvlist_src` field (the
    //    C-shim copied the user's `zfs_cmd_t` into `zc` verbatim,
    //    pointer fields included).
    let user_src = wire.nvlist_src();
    let mut src_buf = Vec::with_capacity(src_size);
    src_buf.resize(src_size, 0);
    if src_size > 0 {
        uaccess.read(&mut src_buf, user_src as usize)?;
        wire.set_nvlist_src(src_buf.as_ptr() as u64, src_size as u64);
    }

    // 7. A kernel buffer for the reply nvlist (the engine's
    //    `copy_out_nvlist` writes into the wire's `zc_nvlist_dst`
    //    pointer directly — the `write_user_bytes(self.nvlist_dst(),
    //    &packed)` in `oxidefs-kmod-adapter/src/wire.rs`). Capture the
    //    caller's reply address (the wire's own `zc_nvlist_dst` field)
    //    *before* rewriting it to the kernel buffer.
    let user_dst = wire.nvlist_dst();
    let dst_cap = (wire.nvlist_dst_size() as usize).min(MAX_NVLIST_SRC_SIZE);
    let mut dst_buf = Vec::with_capacity(dst_cap);
    dst_buf.resize(dst_cap, 0);
    if dst_cap > 0 {
        wire.set_nvlist_dst(dst_buf.as_ptr() as u64, dst_cap as u64);
    }

    // 8. Engine dispatch. The `oxidefs_kmod_adapter::dispatch::dispatch`
    //    returns 0 on success or the **negative** errno on failure
    //    (the `errno_of` table maps `oxidefs_core::Error` to a positive
    //    errno; `dispatch` negates it).
    let result = oxidefs_kmod_adapter::dispatch::dispatch(
        ctx,
        backend,
        cmd,
        &mut wire,
        Txg::MINIMUM,
    );

    // 9. On success: copy the reply nvlist (kernel buffer → caller
    //    address), restore the wire's `zc_nvlist_dst` to the caller's
    //    original pointer, set `zc_cookie = 0`.
    if result >= 0 {
        let reply_len = wire.nvlist_dst_size() as usize;
        if dst_cap > 0 && reply_len > 0 {
            uaccess.write(user_dst as usize, &dst_buf[..reply_len])?;
        }
        if dst_cap > 0 {
            wire.set_nvlist_dst(user_dst, wire.nvlist_dst_size());
        }
        wire.set_cookie(0);
        // SAFETY: `zc` is a valid, writable buffer of at least
        // `size_of::<ZfsCmdWire>()` bytes (same contract as step 3);
        // `wire.as_bytes()` is exactly that length.
        unsafe {
            core::ptr::copy_nonoverlapping(
                wire.as_bytes().as_ptr(),
                zc,
                core::mem::size_of::<ZfsCmdWire>(),
            );
        }
        let _ = name;
        return Ok(0);
    }

    // 10. On failure: translate to the FreeBSD errno, `zc_cookie = errno`,
    //     the caller's reply pointer is restored, the `zfs_cmd_t` is
    //     written back (best-effort — the errno is authoritative).
    let errno = to_freebsd_errno(result.unsigned_abs() as i32);
    wire.set_cookie(errno as u64);
    if dst_cap > 0 {
        wire.set_nvlist_dst(user_dst, wire.nvlist_dst_size());
    }
    unsafe {
        core::ptr::copy_nonoverlapping(
            wire.as_bytes().as_ptr(),
            zc,
            core::mem::size_of::<ZfsCmdWire>(),
        );
    }
    let _ = name;
    Err(errno)
}

// ─────────────────────────────────────────────────────────────────────
// The kernel-only half (never compiled in the std test build).
//
// The `--cfg kernel` gate (passed by the Makefile in this directory)
// enables: the `KernelUserAccess` (the `copyin` / `copyout` C-shim
// impl), the module-lifetime `static mut` state slots, the
// `#[global_allocator]` over `oxidefs_kmalloc` / `oxidefs_kfree`, the
// `#[alloc_error_handler]` OOM path (the 15.17 fix — halt + log +
// yield-until-unload), and the three `#[no_mangle]` C entry points
// the C-shim (`oxidefs_cdev.c`) calls.
// ─────────────────────────────────────────────────────────────────────

#[cfg(kernel)]
mod kernel {
    use super::*;
    use alloc::alloc::{GlobalAlloc, Layout};

    // The C-shim's FFI surface (in `oxidefs_backend.c`).
    extern "C" {
        fn oxidefs_uaccess_read(dst: *mut u8, src_addr: usize, len: usize) -> i32;
        fn oxidefs_uaccess_write(dst_addr: usize, src: *const u8, len: usize) -> i32;
        fn oxidefs_kmalloc(size: usize, align: usize) -> *mut core::ffi::c_void;
        fn oxidefs_kfree(ptr: *mut core::ffi::c_void, align: usize);
        fn oxidefs_alloc_failed(size: usize, align: usize);
        fn oxidefs_yield_wait();
        fn oxidefs_unloading() -> i32;
    }

    /// The kernel's `UserAccess` impl (the `copyin` / `copyout` C-shim
    /// symbols in `oxidefs_backend.c`).
    pub struct KernelUserAccess;

    impl UserAccess for KernelUserAccess {
        fn read(&self, dst: &mut [u8], src_addr: usize) -> Result<(), i32> {
            let rc =
                unsafe { oxidefs_uaccess_read(dst.as_mut_ptr(), src_addr, dst.len()) };
            if rc == 0 {
                Ok(())
            } else {
                Err(EFAULT)
            }
        }

        fn write(&self, dst_addr: usize, src: &[u8]) -> Result<(), i32> {
            let rc = unsafe { oxidefs_uaccess_write(dst_addr, src.as_ptr(), src.len()) };
            if rc == 0 {
                Ok(())
            } else {
                Err(EFAULT)
            }
        }
    }

    static KERNEL_UACCESS: KernelUserAccess = KernelUserAccess;

    // The module-lifetime engine state. The `static mut` slots are the
    // stable surface (the C-shim's `MOD_LOAD` handler —
    // `oxidefs_engine_init` below — is the single initialiser, so the
    // slots are written exactly once).
    static mut CTX_SLOT: *const u8 = core::ptr::null();
    static mut BACKEND_SLOT: *const u8 = core::ptr::null();

    #[allow(static_mut_refs)]
    fn ctx_slot() -> &'static OxidefsContext {
        unsafe { &*(CTX_SLOT as *const OxidefsContext) }
    }
    #[allow(static_mut_refs)]
    fn backend_slot() -> &'static backend::OxidefsKernelBackend {
        unsafe { &*(BACKEND_SLOT as *const backend::OxidefsKernelBackend) }
    }

    /// The module's `#[global_allocator]` (the engine closure's `alloc`
    /// chain routes `Box` / `Vec` / `String` through here — over
    /// `oxidefs_kmalloc` / `oxidefs_kfree`, the `M_SOLARIS` pair in
    /// `oxidefs_backend.c`).
    pub struct KmallocGlobal;
    unsafe impl GlobalAlloc for KmallocGlobal {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let p = unsafe {
                oxidefs_kmalloc(layout.size().max(1), layout.align().max(16))
            };
            if p.is_null() {
                alloc::alloc::handle_alloc_error(layout);
            }
            p as *mut u8
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // Pass the *same* normalized alignment `alloc` used (`max(16)`)
            // so the C `oxidefs_kfree` picks the matching free path
            // (fast: `align <= 16`; slow: `align > 16` → the base stashed
            // one word before `ptr`). `dealloc`'s `Layout.align()` is the
            // allocation's, so the two agree exactly.
            unsafe {
                oxidefs_kfree(
                    ptr as *mut core::ffi::c_void,
                    layout.align().max(16),
                )
            };
        }
    }
    #[global_allocator]
    static OXIDEFS_GLOBAL_ALLOC: KmallocGlobal = KmallocGlobal;

    /// The Rust runtime hooks the closure's `alloc` chain references.
    ///
    /// The closure (built `no_std` + `panic=abort` against the host
    /// `core`/`alloc`) references the `___rustc` allocator-shim symbols
    /// by their *mangled* name (crate-hash `CshfJ12k0ydlO` = the host
    /// `core`'s disambiguator, stable across the toolchain). Two of them
    /// are **not** generated by `#[global_allocator]` (which produces the
    /// four `___rust_alloc` / `dealloc` / `realloc` / `alloc_zeroed`
    /// shims that route into `KmallocGlobal`), so they are defined here by
    /// their exact linker name (the proven in-repo pattern — the Linux
    /// module's `oxidefs_main.rs` does the same with the Linux kernel's
    /// `core` hash):
    ///
    ///  * `___rust_no_alloc_shim_is_unstable_v2` — a no-op **canary** that
    ///    must *return* (rustc's stable `alloc` free functions call it
    ///    unconditionally before the real `___rust_alloc`; an `!`-typed
    ///    body would inline into every allocation call site as `unreachable`
    ///    and collapse them — the Linux module's `insmod`-oops regression).
    ///  * `___rust_alloc_error_handler` — the OOM path (the 15.17 fix):
    ///    an unrecoverable allocation failure **halts** the engine (every
    ///    further ioctl gets `EIO`), calls the C-shim's diagnostic hook
    ///    (the single `dmesg` line a post-mortem reader sees), and parks
    ///    the task in a yielding loop that breaks out when the C-shim's
    ///    unload path sets the `ox_unloading` flag (the `MOD_UNLOAD`
    ///    handler calls `oxidefs_engine_unload_begin` **first**) — the
    ///    diverge then frees the task (a UD2).
    ///
    /// The crate-hash `CshfJ12k0ydlO` is the host toolchain's `core`
    /// disambiguator (verified by `nm` against the linked closure); if a
    /// future rustc build fails with "undefined `___rustc`…", re-extract
    /// it from the linked closure (`nm -u | grep alloc_error_handler`) and
    /// update both symbols here. (`#[alloc_error_handler]` would be
    /// cleaner but is an unstable feature not enabled in this build — the
    /// hand-pinned symbol is stable and toolchain-pinned.)
    #[no_mangle]
    #[allow(non_snake_case)]
    fn _RNvCshfJ12k0ydlO_7___rustc35___rust_no_alloc_shim_is_unstable_v2() {
        // NO-OP on purpose: this must *return* so the stable `alloc` free
        // functions can proceed to `___rust_alloc`.
    }

    #[no_mangle]
    #[allow(non_snake_case, unused_variables)]
    fn _RNvCshfJ12k0ydlO_7___rustc26___rust_alloc_error_handler(
        size: usize,
        align: usize,
    ) -> ! {
        unsafe {
            if !CTX_SLOT.is_null() {
                let ctx = &*(CTX_SLOT as *const OxidefsContext);
                ctx.halt();
            }
            oxidefs_alloc_failed(size, align);
        }
        loop {
            unsafe { oxidefs_yield_wait() };
            if unsafe { oxidefs_unloading() } == 1 {
                unsafe { core::hint::unreachable_unchecked() };
            }
        }
    }

    /// The `#![no_std]` panic handler. The closure is built
    /// `panic=abort` (the `#[panic_handler]` is *still* required by the
    /// compiler, even with `panic=abort` — the abort runtime's trap is
    /// what it lowers to). A panic here is an unrecoverable engine bug:
    /// log nothing that can allocate, then trap (a UD2). The module has
    /// no `std`, so this is the single place the abort path lands.
    #[panic_handler]
    fn ox_panic_handler(_info: &core::panic::PanicInfo) -> ! {
        // `unreachable_unchecked` lowers to a `ud2` (the `!` contract:
        // never returns — the kernel's trap handler takes it from there).
        unsafe { core::hint::unreachable_unchecked() };
    }

    /// `MOD_LOAD` entry (called by the C-shim after the
    /// `root_mount_hold` + the sysctls are registered). Allocates the
    /// `OxidefsContext` + the `OxidefsKernelBackend` through the
    /// module's `#[global_allocator]` and parks them in the `static
    /// mut` slots. Returns 0 on success (an OOM here fires the
    /// `#[alloc_error_handler]` above — the return is unreachable).
    #[no_mangle]
    pub extern "C" fn oxidefs_engine_init() -> i32 {
        let ctx = Box::new(OxidefsContext::new());
        let backend = Box::new(backend::OxidefsKernelBackend::new());
        unsafe {
            CTX_SLOT = Box::into_raw(ctx) as *const u8;
            BACKEND_SLOT = Box::into_raw(backend) as *const u8;
        }
        0
    }

    /// The `d_ioctl` entry (called by the C-shim after the secpolicy
    /// check + the `copyin` of the `zfs_cmd_t` into the kernel buffer
    /// `zc`). Runs the pure control plane above and writes the
    /// mutated `zfs_cmd_t` back to `zc` (the C-shim's `copyout`
    /// delivers it to user space).
    #[no_mangle]
    pub extern "C" fn oxidefs_engine_dispatch(cmd: u32, zc: *mut u8) -> i32 {
        match dispatch(ctx_slot(), backend_slot(), &KERNEL_UACCESS, cmd, zc) {
            Ok(0) => 0,
            Ok(e) => e,
            Err(e) => e,
        }
    }

    /// The `MOD_UNLOAD` entry (called by the C-shim after
    /// `oxidefs_engine_unload_begin` + the `destroy_dev`). Drops the
    /// `OxidefsContext` + the `OxidefsKernelBackend`. Returns 0 on
    /// success, or `EBUSY` (16) if the context still holds open pools
    /// (the `pool_count() > 0` check — the C ZFS `zfs_busy()`
    /// contract).
    #[no_mangle]
    pub extern "C" fn oxidefs_engine_shutdown() -> i32 {
        const EBUSY: i32 = 16;
        unsafe {
            if !CTX_SLOT.is_null() {
                let ctx = &*(CTX_SLOT as *const OxidefsContext);
                if ctx.pool_count() > 0 {
                    return EBUSY;
                }
                core::ptr::drop_in_place(CTX_SLOT as *mut OxidefsContext);
                CTX_SLOT = core::ptr::null();
            }
            if !BACKEND_SLOT.is_null() {
                core::ptr::drop_in_place(
                    BACKEND_SLOT as *mut backend::OxidefsKernelBackend,
                );
                BACKEND_SLOT = core::ptr::null();
            }
        }
        0
    }
}

// ─────────────────────────────────────────────────────────────────────
// The std test harness (compiled only when this file is built as a
// `--test` crate — see `build-tests.sh` in this directory).
//
// The tests exercise the pure control plane above (the `IOC_TABLE`,
// the `dispatch` errno precedence chain, the nvlist pointer rewrite,
// the errno translation) with:
//
// - a `memcpy`-backed `UserAccess` (in-process buffers stand in for
//   the user/kernel address space — the same `copyin` / `copyout`
//   the C-shim does in the kernel build, as a plain
//   `core::ptr::copy_nonoverlapping`);
// - a `RefusingBackend` that implements `PoolBackend` (the
//   C-shim-dependent methods refuse immediately with `Error::Io` —
//   no `oxidefs_vdev_*` C symbol is ever *called*, so the test
//   needs no C-shim at link time).
//
// What this does NOT verify (deferred to the FreeBSD VM):
//
// - the C-shim (`oxidefs_backend.c` / `oxidefs_cdev.c`) — it only
//   compiles in-kernel (the `cdevsw` / `make_dev_s` / `copyin` /
//   `copyout` / `priv_check_cred` / `fo_read` / `fo_write` /
//   `M_SOLARIS` surface); its logic mirrors the OpenZFS FreeBSD
//   `zfs_file_os.c` / `spl_policy.c` paths verbatim (see the header
//   comments in each file) and is exercised by the module's own
//   `kldload` + `ioctl` lifecycle on the VM.
// - the `#[global_allocator]` + `#[alloc_error_handler]` + the
//   `#[no_mangle]` C entry points (the `#[cfg(kernel)]` half above)
//   — kernel-only.
// - the `FreeBsdTime` `no_std` path (the `nanouptime` /
//   `getnanotime` FFI) — the `std` test build uses the `std::time`
//   path, which the `oxidefs-kernel` crate's own test suite already
//   covers.
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use oxidefs_core::{Error as EngineError, OxideResult};
    use oxidefs_kernel::blockio::{BlockIo, BlockIoError};
    use oxidefs_kernel::sync::Arc;
    use oxidefs_kernel::time::TimeSource;
    use oxidefs_nvpair::Nvlist;
    use oxidefs_zfs::Spa;

    // ── test doubles ─────────────────────────────────────────────

    /// A `memcpy`-backed `UserAccess` (the test's stand-in for the
    /// `copyin` / `copyout` C-shim). The "user" address is an
    /// in-process pointer (a `Vec<u8>` the test owns); the copy is a
    /// plain `core::ptr::copy_nonoverlapping`.
    struct MemcpyUserAccess;

    impl UserAccess for MemcpyUserAccess {
        fn read(&self, dst: &mut [u8], src_addr: usize) -> Result<(), i32> {
            // SAFETY: the tests only call this with a valid
            // in-process `src_addr` of at least `dst.len()` bytes
            // (a `Vec<u8>`'s allocation).
            unsafe {
                core::ptr::copy_nonoverlapping(
                    src_addr as *const u8,
                    dst.as_mut_ptr(),
                    dst.len(),
                );
            }
            Ok(())
        }
        fn write(&self, dst_addr: usize, src: &[u8]) -> Result<(), i32> {
            unsafe {
                core::ptr::copy_nonoverlapping(src.as_ptr(), dst_addr as *mut u8, src.len());
            }
            Ok(())
        }
    }

    /// A `TimeSource` for the `RefusingBackend`'s `time()` (never
    /// reached — the pool verbs refuse before stamping a timestamp).
    struct StubTime;
    impl TimeSource for StubTime {
        fn monotonic_ns(&self) -> u64 {
            0
        }
        fn wallclock_ns(&self) -> u64 {
            0
        }
        fn name(&self) -> &'static str {
            "stub"
        }
    }
    static STUB_TIME: StubTime = StubTime;

    /// A `PoolBackend` that refuses every pool verb with
    /// `Error::Io` — the C-shim-dependent path. The control-plane
    /// tests never need a real pool (the engine's `dispatch` maps
    /// `Error::Io` to `-EIO` (5), which is the errno the tests
    /// assert); no `oxidefs_vdev_*` C symbol is ever called, so the
    /// test needs no C-shim at link time.
    struct RefusingBackend;

    impl PoolBackend for RefusingBackend {
        fn create_pool(&self, _name: &str, _vdev_spec: &[u8]) -> OxideResult<Box<Spa>> {
            Err(EngineError::Io)
        }
        fn open_pool(&self, _name: &str, _vdev_spec: &[u8], _force: bool) -> OxideResult<Box<Spa>> {
            Err(EngineError::Io)
        }
        fn probe_pool(&self, _vdev_spec: &[u8]) -> OxideResult<Vec<Nvlist>> {
            Err(EngineError::Io)
        }
        fn open_vdev(&self, _path: &str) -> OxideResult<(Arc<dyn BlockIo>, u64)> {
            Err(EngineError::Io)
        }
        fn time(&self) -> &dyn TimeSource {
            &STUB_TIME
        }
    }

    // ── helpers ──────────────────────────────────────────────────

    /// A zeroed `zfs_cmd_t` with `zc_name` set (NUL-terminated) and
    /// the `zc_nvlist_*` pointers/sizes left at their default 0 (the
    /// "no input / no reply buffer" state the C client uses for most
    /// commands).
    fn zc_with(name: &str) -> ZfsCmdWire {
        ZfsCmdWire::new(name)
    }

    /// Run the control plane with the test doubles, on a caller-
    /// supplied `zc` (the "kernel buffer" the C-shim would have
    /// `copyin`'d into — here an in-process `Vec<u8>`), with the
    /// given `user_src` / `user_dst` pointers (in-process addresses
    /// of the caller's nvlist buffers — `None` for the "no input /
    /// no reply" state). Returns the errno the control plane
    /// returned (the same value the C-shim would hand to the user's
    /// `ioctl(2)` syscall).
    fn run(cmd: u32, zc: &mut [u8], user_src: Option<&[u8]>, user_dst: Option<&mut [u8]>) -> Result<i32, i32> {
        let ctx = OxidefsContext::new();
        let backend = RefusingBackend;
        let uaccess = MemcpyUserAccess;
        // Extract the raw pointers up front (avoids a second borrow of
        // `user_dst` further down — `&[u8]` and `&mut [u8]` on the
        // same backing allocation). The `match` (not `.map`) keeps
        // the `Option<&mut [u8]>` borrowed, not moved.
        let (src_ptr, src_len) = match user_src {
            Some(b) => (b.as_ptr() as u64, b.len()),
            None => (0, 0),
        };
        let (dst_ptr, dst_len) = match user_dst {
            Some(b) => (b.as_mut_ptr() as u64, b.len()),
            None => (0, 0),
        };
        // Also set the wire's `zc_nvlist_src_size` / `zc_nvlist_dst_size`
        // to the caller's buffer sizes (the control plane reads them
        // from the wire, not from the pointer directly — the pointer
        // is the address, the size is the wire field).
        {
            // The wire layout (offsets from the `ZfsCmd` struct,
            // `include/sys/fs/zfs.h`): `zc_name` [0, MAXPATHLEN),
            // `zc_nvlist_src` at MAXPATHLEN, `zc_nvlist_src_size` at
            // MAXPATHLEN + 8, `zc_nvlist_dst` at MAXPATHLEN + 16,
            // `zc_nvlist_dst_size` at MAXPATHLEN + 24.
            let base = zc.as_mut_ptr();
            let m = MAXPATHLEN;
            if src_len > 0 {
                unsafe {
                    core::ptr::write(base.add(m) as *mut u64, src_ptr);
                    core::ptr::write(base.add(m + 8) as *mut u64, src_len as u64);
                }
            }
            if dst_len > 0 {
                unsafe {
                    core::ptr::write(base.add(m + 16) as *mut u64, dst_ptr);
                    core::ptr::write(base.add(m + 24) as *mut u64, dst_len as u64);
                }
            }
        }
        dispatch(&ctx, &backend, &uaccess, cmd, zc.as_mut_ptr())
    }

    // ── `IOC_TABLE` invariants ───────────────────────────────────

    #[test]
    fn ioc_table_has_exactly_43_registered_codes() {
        let n = IOC_TABLE.iter().filter(|s| s.is_some()).count();
        assert_eq!(n, 43, "the MVP set is 44 IocCmd variants, 43 unique codes");
    }

    #[test]
    fn ioc_table_known_slots() {
        assert_eq!(IOC_TABLE[0x00], Some("POOL_CREATE"));
        assert_eq!(IOC_TABLE[0x17], Some("CREATE"));
        assert_eq!(IOC_TABLE[0x42], Some("CLONE"));
        assert_eq!(IOC_TABLE[0x55], Some("VDEV_GET_PROPS"));
        assert_eq!(IOC_TABLE[0x57], Some("POOL_SCRUB"));
        // Unregistered slots (a spot-check of the "gap" set).
        assert_eq!(IOC_TABLE[0x1d], None);
        assert_eq!(IOC_TABLE[0x22], None);
        assert_eq!(IOC_TABLE[0x28], None);
        assert_eq!(IOC_TABLE[0x3c], None);
        assert_eq!(IOC_TABLE[0x43], None);
        assert_eq!(IOC_TABLE[0x56], None);
        assert_eq!(IOC_TABLE[0x88], None); // the last slot of the range
    }

    // ── `dispatch` errno precedence chain ────────────────────────

    #[test]
    fn dispatch_cmd_out_of_range_low_is_enotty() {
        let mut zc = zc_with("tank");
        let mut zc_bytes = zc.as_bytes().to_vec();
        let r = run(ZFS_IOC_FIRST - 1, &mut zc_bytes, None, None);
        assert_eq!(r, Err(ENOTTY));
    }

    #[test]
    fn dispatch_cmd_out_of_range_high_is_enotty() {
        let mut zc = zc_with("tank");
        let mut zc_bytes = zc.as_bytes().to_vec();
        let r = run(ZFS_IOC_LAST, &mut zc_bytes, None, None);
        assert_eq!(r, Err(ENOTTY));
    }

    #[test]
    fn dispatch_unregistered_slot_is_enotty() {
        // `0x5a1d` (index 0x1d) is a gap in the table (between
        // `0x5a1c` `SEND` and `0x5a23` `SNAPSHOT`).
        let mut zc = zc_with("tank");
        let mut zc_bytes = zc.as_bytes().to_vec();
        let r = run(0x5a1d, &mut zc_bytes, None, None);
        assert_eq!(r, Err(ENOTTY));
    }

    #[test]
    fn dispatch_dataset_create_without_pool_is_enoent() {
        // `ZFS_IOC_CREATE` (index 0x17, *dataset* creation) on a
        // context with no pools: the adapter's `handle_create` looks
        // the pool up first and finds none → `PoolNotFound` →
        // `-ENOENT` (2) → the control plane returns the positive 2.
        // `ENOENT` is 2 on both Linux and FreeBSD (identity in
        // `to_freebsd_errno`). This exercises the full chain:
        // registered slot → engine dispatch → errno table →
        // `zc_cookie` → write-back.
        let mut zc = zc_with("tank/ds");
        let mut zc_bytes = zc.as_bytes().to_vec();
        let r = run(ZFS_IOC_FIRST + 0x17, &mut zc_bytes, None, None);
        assert_eq!(r, Err(2));
        let wire_back: ZfsCmdWire =
            unsafe { core::ptr::read_unaligned(zc_bytes.as_ptr() as *const ZfsCmdWire) };
        assert_eq!(wire_back.cookie(), 2);
    }

    #[test]
    fn dispatch_name_not_nul_terminated_is_einval() {
        // A `zc_name` with no NUL in its first `MAXNAMELEN` bytes is
        // `EINVAL` (the C `zfs_namecheck` contract — the name must
        // be NUL-terminated within `MAXNAMELEN`).
        let mut zc = zc_with("tank");
        // Overwrite the `zc_name` region (offset 0, `MAXPATHLEN`
        // bytes) with non-NUL bytes (no NUL in the first
        // `MAXNAMELEN`).
        for b in zc.as_bytes_mut()[..MAXPATHLEN].iter_mut() {
            *b = b'x';
        }
        let mut zc_bytes = zc.as_bytes().to_vec();
        let r = run(ZFS_IOC_FIRST + 0x17, &mut zc_bytes, None, None);
        assert_eq!(r, Err(EINVAL));
    }

    #[test]
    fn dispatch_nvlist_src_size_too_large_is_einval() {
        let mut zc = zc_with("tank");
        zc.set_nvlist_src(0xdeadbeef, (MAX_NVLIST_SRC_SIZE + 1) as u64);
        let mut zc_bytes = zc.as_bytes().to_vec();
        let r = run(ZFS_IOC_FIRST + 0x17, &mut zc_bytes, None, None);
        assert_eq!(r, Err(EINVAL));
    }

    #[test]
    fn adapter_pool_create_refused_by_backend_is_eio() {
        // Drives the engine's `dispatch` directly (bypassing the
        // control plane) with the `RefusingBackend`: `ZFS_IOC_POOL_CREATE`
        // routes to `handle_pool_create` → `backend.create_pool`
        // (`RefusingBackend` refuses with `Error::Io`) →
        // `errno_of(&Error::Io)` = `-EIO` (5). This pins the
        // backend → `errno_of` → negative-errno contract the control
        // plane's step 8 relies on.
        let ctx = OxidefsContext::new();
        let backend = RefusingBackend;
        let mut wire = zc_with("tank");
        let r = oxidefs_kmod_adapter::dispatch::dispatch(
            &ctx,
            &backend,
            ZFS_IOC_FIRST + 0x00, // ZFS_IOC_POOL_CREATE
            &mut wire,
            Txg::MINIMUM,
        );
        assert_eq!(r, -5);
    }

    // ── the errno translation table (Linux → FreeBSD) ────────────

    #[test]
    fn errno_translation_identity_for_matching_values() {
        // The values identical on both OSes pass through unchanged.
        for e in [1i32, 2, 4, 5, 6, 13, 16, 17, 19, 20, 21, 22, 25, 28, 30, 32, 12, 14] {
            assert_eq!(to_freebsd_errno(e), e);
        }
    }

    #[test]
    fn errno_translation_maps_the_differing_values() {
        // The values that differ (Linux → FreeBSD), verified against
        // `sys/sys/errno.h` in `kernel/freebsd-src-15.0`:
        assert_eq!(to_freebsd_errno(36), 63); // ENAMETOOLONG
        assert_eq!(to_freebsd_errno(38), 78); // ENOSYS
        assert_eq!(to_freebsd_errno(39), 66); // ENOTEMPTY
        assert_eq!(to_freebsd_errno(40), 62); // ELOOP
        assert_eq!(to_freebsd_errno(95), 45); // ENOTSUP
        assert_eq!(to_freebsd_errno(93), 43); // EPROTONOSUPPORT
        assert_eq!(to_freebsd_errno(103), 53); // ECONNABORTED
        assert_eq!(to_freebsd_errno(110), 60); // ETIMEDOUT
        assert_eq!(to_freebsd_errno(116), 70); // ESTALE
        assert_eq!(to_freebsd_errno(122), 69); // EDQUOT
    }

    // ── the wire size invariant ──────────────────────────────────

    #[test]
    fn zfs_cmd_t_size_is_13744() {
        // `MAXPATHLEN*3 + MAXNAMELEN + 1200` = `4096*3 + 256 + 1200`
        // = 13744 (the C `_Static_assert` in
        // `include/sys/fs/zfs.h`; the Rust const assert
        // `_ZFS_CMD_T_SIZE_ASSERT` in
        // `oxidefs-kmod-adapter/src/wire.rs` pins the same value).
        assert_eq!(
            core::mem::size_of::<ZfsCmdWire>(),
            MAXPATHLEN * 3 + MAXNAMELEN + 1200,
        );
        assert_eq!(
            core::mem::size_of::<ZfsCmdWire>(),
            oxidefs_kmod_adapter::wire::ZFS_CMD_T_SIZE,
        );
    }
}

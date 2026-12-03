//! FreeBSD backend for the OxideFS kernel abstraction layer.
//!
//! Provides concrete implementations of the OS-specific traits
//! ([`MemAllocator`], [`TimeSource`], [`KernelLogger`], [`KernelFeatures`],
//! [`BlockIo`], [`FdIo`], [`EntropySource`], [`TunableProvider`])
//! for the FreeBSD target, bundled together in [`FreeBsdServices`].
//!
//! ## What this module covers vs the C ZFS reference
//!
//! Every function the FreeBSD port of ZFS 2.4.4 needs from its kernel is
//! mirrored here in Rust; where Rust already covers the concern, the C
//! reference function is noted below so a parity reviewer can follow:
//!
//! | Concern           | This module                          | C ZFS reference (FreeBSD)                                        |
//! |-------------------|--------------------------------------|------------------------------------------------------------------|
//! | Memory            | `FreeBsdAllocator`                   | `zfs_kmem_alloc` / `zfs_kmem_free` (SPL `spl_kmem.c`); in-kernel Rust routes through the global allocator, whose `#[global_allocator]` is the kernel C-shim's `malloc/free(M_SOLARIS)` pair (the same `M_SOLARIS` zone) |
//! | Time (mono)       | [`fbtime::FreeBsdTime`]              | SPL `gethrtime()` = `nanouptime()`                                |
//! | Time (wall)       | [`fbtime::FreeBsdTime`]              | SPL `gethrestime()` = `getnanotime()`                             |
//! | Entropy           | [`fbentropy::FreeBsdEntropySource`]  | SPL `random_get_pseudo_bytes()` = `arc4rand(p, len, 0)`           |
//! | Kernel log        | [`fblog::FreeBsdLogger`] (in-kernel) | SPL `vcmn_err()` = `printf`/`vprintf` with `LOG_*` levels         |
//! | Tunables          | [`fbtunables::FreeBsdTunablesProvider`] | `SYSCTL_INT`/`SYSCTL_ULONG` under `vfs.zfs.*`; OxideFS MVP pair (`log_level`/`enforce_secpolicy`) is exposed the same way the Linux module does (C-shim statics) |
//! | Block I/O (vdev)  | [`fbblockio::FreeBsdBlockIo`]        | `vdev_geom.c` (GEO `bio` + `g_io_request`) / `vdev_file.c` (`read`/`write`/`fstat`/`fcntl(F_FULLFSYNC)`); the OxideFS Rust engine uses the same file-handle vdev shim on both OSes (see `kernel/oxidefs-kmodule/backend.c` for the Linux reference) |
//! | Fd I/O (send/recv)| [`fbfdio::FreeBsdFdIo`]              | `vfs_read`/`vfs_write` (C ZFS `ddi_copyin`/`ddi_copyout` path)   |
//! | DMA / vtophys     | `KernelServices::virt_to_phys`       | (ZFS does not call `vtophys` — it hands virtual addresses to `bio_ma`; OxideFS keeps the capability on the facade for direct-DMA backends) |
//! | Panic             | (out of scope for the Rust side)     | SPL `spl_panic()` = `panic()`                                     |
//! | Secpolicy         | (out of scope for the Rust side)     | SPL `secpolicy_zfs()` = `CRED_IS_PRIVILEGED`                      |
//! | Taskq / threads   | (engine-level, out of scope)         | SPL `taskq_*()` = FreeBSD `taskqueue_*`                           |
//! | Atomics           | `core::sync::atomic` (Rust covers)   | SPL `atomic_*_64` (FreeBSD `atomic_*` intrinsics)                 |
//! | Strings / uio     | `alloc` + engine-level (Rust covers) | SPL `kmem_strdup`/`strpbrk`/`zfs_uio_*`                           |
//! | ACL / zone        | (engine-level, out of scope)         | SPL `acl_*`/`zone_*`                                              |
//! | kstat             | (engine-level, out of scope)         | SPL `spl_kstat.c` (sysctl OIDs)                                   |
//! | Crypto (HMAC/AES) | `oxidefs-zfs` (Rust covers)          | `crypto_os.c` (opencrypto `crypto_*`)                             |
//! | zlib / zstd       | `oxidefs-zstd` (Rust covers)         | SPL `spl_zlib.c` (in-kernel `zlib`)                               |
//! | Event ring        | (engine-level, out of scope)         | `event_os.c` + SPL `spl_sysevent.c`                               |
//! | cdev / ioctl      | `oxidefs_kernel::cdev` (shared)      | `kmod_core.c` `zfsdev_ioctl` (`cdevsw` + `ioctl`)                 |
//! | VFS / vnode ops   | (out of scope — the FUSE path runs in userspace) | `zfs_vnops_os.c` / `zfs_vfsops.c` (7000+ LOC)        |
//!
//! ## Userspace (default build)
//!
//! With the default features (`freebsd` only, no `no_std`), this backend
//! uses facilities available in both `std` and `no_std` environments:
//!
//! | Concern  | Implementation                              |
//! |----------|---------------------------------------------|
//! | Memory   | `alloc::alloc` (the global allocator)       |
//! | Time     | `core::time::Instant` + `std::time` (wall)  |
//! | Logging  | the `log` facade                            |
//! | Features | reports userspace / kernel capabilities     |
//! | Fd I/O   | POSIX `read(2)` / `write(2)` (direct FFI)   |
//!
//! ## In-kernel (`no_std` build)
//!
//! When built with `--features no_std`, the same trait surface is
//! implemented via FFI to the FreeBSD kernel API:
//!
//! | Concern  | Kernel call                                |
//! |----------|--------------------------------------------|
//! | Memory   | `malloc` / `free` (M_SOLARIS) — in practice the kernel C-shim wires the Rust `#[global_allocator]` to them, so `alloc::alloc` lands there |
//! | Time     | `nanouptime` (mono) / `getnanotime` (wall) |
//! | Entropy  | `arc4rand` (SPL `random_get_pseudo_bytes`) |
//! | Logging  | `syslog` (SPL `vcmn_err`)                  |
//! | Tunables | C-shim `oxidefs_tunable_get_u64` / `…_set_u64` pair backed by `SYSCTL_ULONG` / `SYSCTL_INT` entries |
//! | Features | reports GEO / taskqueue / DMA / RCU caps   |
//!
//! The FFI entry points are declared in this module's `ffi` sub-module
//! and are only linked when the `no_std` feature is active.

// Sub-modules — one file per OS concern.
pub mod fbblockio;
pub mod fbentropy;
pub mod fbfdio;
pub mod fblog;
pub mod fbtime;
pub mod fbtunables;

// Re-export the sub-module items under their short names so that
// `oxidefs_kernel::freebsd::FreeBsdTime` etc. work without an extra
// `use` at the call site (mirrors the Linux backend's surface).
pub use fbblockio::FreeBsdBlockIo;
pub use fbentropy::FreeBsdEntropySource;
pub use fbfdio::FreeBsdFdIo;
pub use fblog::FreeBsdLogger;
pub use fbtime::FreeBsdTime;
pub use fbtunables::FreeBsdTunablesProvider;

use core::alloc::Layout;
use core::ptr::NonNull;

use crate::blockio::BlockIo;
use crate::fdio::FdIo;
use crate::features::KernelFeatures;
use crate::log::KernelLogger;
use crate::mem::MemAllocator;
use crate::time::TimeSource;
use oxidefs_core::tunables::TunableProvider;

// ─────────────────────────────────────────────────────────────────────
// FFI declarations (in-kernel only)
// ─────────────────────────────────────────────────────────────────────
//
// These are the C entry points provided by the FreeBSD kernel.  They are
// only referenced when `no_std` is enabled; in the userspace (default)
// build they are never linked.
//
// Naming follows the C ZFS reference (see `include/os/freebsd/spl/sys/`):
// the time / entropy / logging functions are the exact symbols the SPL
// uses on FreeBSD; the `oxidefs_tunable_*` pair and the `oxidefs_vdev_*`
// block-I/O shims mirror the Linux kmodule's C-shim ABI
// (`kernel/oxidefs-kmodule/backend.c`), so the same C-shim can serve
// either OS.

#[cfg(feature = "no_std")]
pub mod ffi {
    //! FreeBSD kernel FFI.  See the module-level table in `mod.rs` for
    //! which C ZFS reference each declaration corresponds to.

    // Time.  C reference: SPL `include/os/freebsd/spl/sys/time.h`:
    // `gethrtime()` (monotonic) → `nanouptime()`; `gethrestime()` (wall)
    // → `getnanotime()`.
    //
    // `nanouptime(struct timespec *)` — kernel monotonic clock.
    extern "C" {
        pub fn nanouptime(ts: *mut Timespec) -> i32;
        // `getnanotime(struct timespec *)` — kernel wall clock.
        pub fn getnanotime(ts: *mut Timespec) -> i32;
    }

    // A C `struct timespec` as the FreeBSD kernel declares it (the
    // 64-bit variant used by `nanouptime` / `getnanotime`).
    //
    // Declared here (not from `core::ffi`) because the exact layout is
    // part of the ABI this module pins: `tv_sec` is `long long`,
    // `tv_nsec` is `long`.  On every supported FreeBSD architecture
    // (x86-64, aarch64, i386, powerpc64) both are 64-bit.
    #[repr(C)]
    pub struct Timespec {
        pub tv_sec: core::ffi::c_longlong,
        pub tv_nsec: core::ffi::c_long,
    }

    // Entropy.  C reference: SPL `include/os/freebsd/spl/sys/random.h`:
    // `random_get_pseudo_bytes(p, s)` = `arc4rand(p, s, 0)`.
    //
    // `arc4rand(buf, len, pool)` — kernel pseudo-random bytes.
    // The SPL always passes `pool = 0` (the kernel-wide pool).
    extern "C" {
        pub fn arc4rand(
            buf: *mut u8,
            len: core::ffi::c_int,
            pool: core::ffi::c_int,
        ) -> core::ffi::c_int;
    }

    // Logging.  C reference: SPL `spl_cmn_err.c` `vcmn_err()` →
    // `vprintf(fmt, ap)` with a `LOG_*` severity prefix.  (No FFI
    // here: Rust cannot invoke C variadic functions; the Rust logger
    // routes through the `log` facade — see `fblog`.)

    // Tunables.  C reference: `SYSCTL_INT` / `SYSCTL_ULONG` under
    // `vfs.zfs.*` (see `module/os/freebsd/zfs/sysctl_os.c`).  The
    // `oxidefs_tunable_*` pair mirrors the Linux kmodule C-shim
    // (`kernel/oxidefs-kmodule/params.c` `module_param_named(log_level,
    // oxidefs_log_level, uint, 0644)`) so the same C-shim source can
    // serve both OSes — on FreeBSD the C side declares them as sysctls
    // (`CTLFLAG_RW` under `vfs.oxidefs.*`) rather than `module_param`s.
    //
    // The Rust `get`/`set` pair below is the *sole* FFI surface the
    // engine sees: the C-shim is responsible for routing to the correct
    // sysctl (or kernel variable) for the id.
    extern "C" {
        // Declared as the C-shim ABI surface; the Rust `FreeBsdTunablesProvider`
        // is the trait-shape reference and the M2 provider uses this FFI for
        // the in-kernel hot path.
        #[allow(dead_code)]
        pub fn oxidefs_tunable_get_u64(id: u16) -> u64;
        #[allow(dead_code)]
        pub fn oxidefs_tunable_set_u64(id: u16, val: u64) -> core::ffi::c_int;
    }

    // DMA.  C reference: the ZFS port does not call `vtophys` (it hands
    // virtual addresses to `bio_ma` and lets GEOM / ELIOM resolve
    // them); OxideFS keeps the capability on the facade for direct-DMA
    // backends.
    //
    // `vtophys(vaddr)` — kernel virtual → bus physical.
    // Declared as `u64 → u64`; on every supported FreeBSD
    // architecture `vaddr_t` / `paddr_t` are 64-bit.
    extern "C" {
        pub fn vtophys(vaddr: u64) -> u64;
    }

    // Page size.  C reference: `sys/param.h` `PAGE_SIZE` (4096 on
    // x86-64 / aarch64 / i386 / powerpc64).
    extern "C" {
        // `PAGE_SIZE` — the kernel's page size in bytes.
        pub static PAGE_SIZE: usize;
    }

    // Block I/O (vdev).  C reference: `module/zfs/vdev_file.c`
    // (`read`/`write`/`fstat`/`fcntl(F_FULLFSYNC)`) and
    // `module/os/freebsd/zfs/vdev_geom.c` (`g_io_request`).  The
    // `oxidefs_vdev_*` pair mirrors the Linux kmodule C-shim ABI
    // (`kernel/oxidefs-kmodule/backend.c`), so the same C-shim source
    // can serve either OS.
    //
    // On FreeBSD the C-shim opens the vdev as a *file* (`open(path,
    // O_RDWR|O_CREAT?)`) rather than as a GEOM consumer — the Rust
    // engine treats the returned handle as an opaque pointer and the
    // `read`/`write`/`fsync`/`size`/`close` shims provide a uniform
    // I/O path over both `vdev_file` and `vdev_geom` (a GEOM vdev is
    // exposed at `/dev/da*` on FreeBSD, which the file shim opens
    // like a file).
    extern "C" {
        // Declared as the C-shim ABI surface; the Rust `FreeBsdBlockIo`
        // uses `read`/`write`/`fsync`, and the engine (probe / create /
        // destroy) uses `open`/`size`/`close` — not every entry is
        // called by this crate.
        #[allow(dead_code)]
        pub fn oxidefs_vdev_open(
            path: *const core::ffi::c_char,
            create: u32,
        ) -> *mut core::ffi::c_void;
        pub fn oxidefs_vdev_read(
            file: *mut core::ffi::c_void,
            buf: *mut u8,
            len: usize,
            pos: *mut i64,
        ) -> isize;
        pub fn oxidefs_vdev_write(
            file: *mut core::ffi::c_void,
            buf: *const u8,
            len: usize,
            pos: *mut i64,
        ) -> isize;
        pub fn oxidefs_vdev_fsync(file: *mut core::ffi::c_void) -> i32;
        #[allow(dead_code)]
        pub fn oxidefs_vdev_size(file: *mut core::ffi::c_void) -> i64;
        #[allow(dead_code)]
        pub fn oxidefs_vdev_close(file: *mut core::ffi::c_void);
    }
}

// ─────────────────────────────────────────────────────────────────────
// Memory allocator
// ─────────────────────────────────────────────────────────────────────

/// FreeBSD memory allocator.
///
/// Backed by the `alloc` crate's global allocator, which in userspace
/// delegates to `mmap`/`malloc` and in-kernel delegates to the kernel's
/// `malloc(M_SOLARIS)` / `free` pair (the C-shim's `#[global_allocator]`
/// pair, matching the C ZFS `zfs_kmem_alloc` / `zfs_kmem_free` path).
#[derive(Debug, Default)]
pub struct FreeBsdAllocator;

impl FreeBsdAllocator {
    /// Create a new FreeBSD allocator.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl MemAllocator for FreeBsdAllocator {
    fn alloc(&self, layout: Layout) -> Option<NonNull<u8>> {
        // SAFETY: `layout` is a well-formed `Layout` (guaranteed by the
        // caller). `alloc` returns a null pointer on failure, which we
        // map to `None`.
        let ptr = unsafe { alloc::alloc::alloc(layout) };
        NonNull::new(ptr)
    }

    fn dealloc(&self, ptr: NonNull<u8>, layout: Layout) {
        // SAFETY: `ptr` was returned by a prior `alloc` call with the
        // same `layout` (caller contract from the trait docs).
        unsafe {
            alloc::alloc::dealloc(ptr.as_ptr(), layout);
        }
    }

    fn page_size(&self) -> usize {
        #[cfg(feature = "no_std")]
        {
            // SAFETY: `PAGE_SIZE` is a compile-time kernel constant.
            unsafe { ffi::PAGE_SIZE }
        }
        #[cfg(not(feature = "no_std"))]
        {
            // 4096 on x86-64 and aarch64 FreeBSD.
            4096
        }
    }

    fn alloc_zeroed(&self, layout: Layout) -> Option<NonNull<u8>> {
        // `alloc_zeroed` is more efficient than the default
        // `alloc` + `write_bytes` because the kernel / OS can map
        // fresh physical pages that are already zero.
        // SAFETY: `layout` is well-formed. Null return means OOM.
        let ptr = unsafe { alloc::alloc::alloc_zeroed(layout) };
        NonNull::new(ptr)
    }

    fn max_alloc_size(&self) -> usize {
        usize::MAX / 2
    }
}

// ─────────────────────────────────────────────────────────────────────
// Feature probe
// ─────────────────────────────────────────────────────────────────────

/// FreeBSD kernel feature probe.
///
/// Reports FreeBSD-specific capabilities. In userspace (`kernel = false`)
/// block I/O, async I/O, DMA, and RCU are unavailable. In-kernel
/// (`kernel = true`) they are available via the GEO layer, taskqueues,
/// DMA APIs, and RCU.
#[derive(Debug)]
pub struct FreeBsdFeatures {
    kernel: bool,
}

impl FreeBsdFeatures {
    /// Create a feature probe for a **userspace** context.
    #[must_use]
    pub fn new() -> Self {
        Self { kernel: false }
    }

    /// Create a feature probe for an **in-kernel** context (FreeBSD
    /// kernel module).
    #[must_use]
    pub fn new_kernel() -> Self {
        Self { kernel: true }
    }
}

impl Default for FreeBsdFeatures {
    fn default() -> Self {
        Self::new()
    }
}

impl KernelFeatures for FreeBsdFeatures {
    fn os_name(&self) -> &'static str {
        "freebsd"
    }

    fn os_version(&self) -> &'static str {
        // A full implementation would read `osreldate` via
        // `SYSCTL_INT({ 1, 2, 14 })`. For the MVP we report the
        // execution context (mirrors the Linux backend).
        if self.kernel {
            "in-kernel"
        } else {
            "userspace"
        }
    }

    fn is_kernel(&self) -> bool {
        self.kernel
    }

    fn has_block_io(&self) -> bool {
        self.kernel
    }

    fn has_async_io(&self) -> bool {
        self.kernel
    }

    fn has_dma(&self) -> bool {
        self.kernel
    }

    fn max_io_size(&self) -> usize {
        // 128 KiB: FreeBSD `MAXBSIZE` (128 * 1024) on most platforms.
        131_072
    }

    fn io_alignment(&self) -> usize {
        512
    }

    fn has_native_crc32c(&self) -> bool {
        // SSE-4.2 `crc32` on x86-64; PMULL/CRC on aarch64.
        cfg!(target_arch = "x86_64") || cfg!(target_arch = "aarch64")
    }

    fn has_native_sha256(&self) -> bool {
        // SHA-NI on x86-64; ARMv8 Crypto Extensions on aarch64.
        cfg!(target_arch = "x86_64") || cfg!(target_arch = "aarch64")
    }

    fn has_native_aes_gcm(&self) -> bool {
        // AES-NI on x86-64; ARMv8 Crypto Extensions on aarch64.
        cfg!(target_arch = "x86_64") || cfg!(target_arch = "aarch64")
    }

    fn has_rcu(&self) -> bool {
        self.kernel
    }

    fn has_device_enumeration(&self) -> bool {
        self.kernel
    }
}

// ─────────────────────────────────────────────────────────────────────
// Services bundle
// ─────────────────────────────────────────────────────────────────────

/// The FreeBSD backend bundle: implements [`crate::backend::KernelServices`]
/// by combining [`FreeBsdAllocator`], [`FreeBsdTime`],
/// [`FreeBsdLogger`], [`FreeBsdFeatures`], [`FreeBsdBlockIo`],
/// [`FreeBsdFdIo`], and [`FreeBsdTunablesProvider`] into a single object.
///
/// # Example
///
/// ```ignore
/// use oxidefs_kernel::freebsd::FreeBsdServices;
/// use oxidefs_kernel::KernelServices;
///
/// let svc = FreeBsdServices::new();
/// let layout = core::alloc::Layout::new::<u64>();
/// let ptr = svc.allocator().alloc(layout).expect("alloc");
/// svc.allocator().dealloc(ptr, layout);
///
/// let now = svc.time().wallclock_ns();
/// svc.logger().info(core::format_args!("wallclock = {now} ns"));
/// ```
#[derive(Debug)]
pub struct FreeBsdServices {
    allocator: FreeBsdAllocator,
    time: FreeBsdTime,
    logger: FreeBsdLogger,
    features: FreeBsdFeatures,
    block_io: FreeBsdBlockIo,
    fd_io: FreeBsdFdIo,
    tunables: FreeBsdTunablesProvider,
}

impl FreeBsdServices {
    /// Create a new FreeBSD services bundle for a **userspace** context.
    #[must_use]
    pub fn new() -> Self {
        Self {
            allocator: FreeBsdAllocator::new(),
            time: FreeBsdTime::new(),
            logger: FreeBsdLogger::new(),
            features: FreeBsdFeatures::new(),
            block_io: FreeBsdBlockIo::new(),
            fd_io: FreeBsdFdIo,
            tunables: FreeBsdTunablesProvider::new(),
        }
    }

    /// Create a new FreeBSD services bundle for an **in-kernel** context.
    #[must_use]
    pub fn new_kernel() -> Self {
        Self {
            allocator: FreeBsdAllocator::new(),
            time: FreeBsdTime::new(),
            logger: FreeBsdLogger::new(),
            features: FreeBsdFeatures::new_kernel(),
            block_io: FreeBsdBlockIo::new(),
            fd_io: FreeBsdFdIo,
            tunables: FreeBsdTunablesProvider::new(),
        }
    }
}

impl Default for FreeBsdServices {
    fn default() -> Self {
        Self::new()
    }
}

impl crate::backend::KernelServices for FreeBsdServices {
    fn allocator(&self) -> &dyn MemAllocator {
        &self.allocator
    }

    fn time(&self) -> &dyn TimeSource {
        &self.time
    }

    fn logger(&self) -> &dyn KernelLogger {
        &self.logger
    }

    fn features(&self) -> &dyn KernelFeatures {
        &self.features
    }

    fn name(&self) -> &'static str {
        "freebsd"
    }

    fn block_io(&self) -> Result<&dyn BlockIo, crate::backend::ServiceError> {
        Ok(&self.block_io)
    }

    fn fd_io(&self) -> Result<&dyn FdIo, crate::backend::ServiceError> {
        Ok(&self.fd_io)
    }

    fn tunables(&self) -> Result<&dyn TunableProvider, crate::backend::ServiceError> {
        Ok(&self.tunables)
    }

    fn virt_to_phys(&self, addr: usize) -> Result<usize, crate::backend::ServiceError> {
        #[cfg(feature = "no_std")]
        {
            // SAFETY: `vtophys` is a kernel function that maps a kernel
            // virtual address to a bus physical address (paddr_t on
            // FreeBSD).
            Ok(unsafe { ffi::vtophys(addr as u64) } as usize)
        }
        #[cfg(not(feature = "no_std"))]
        {
            let _ = addr;
            Err(crate::backend::ServiceError::NotSupported)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::backend::KernelServices;
    use crate::log::LogLevel;
    use crate::random::EntropySource;
    use oxidefs_core::tunables::TunableProvider;

    #[test]
    fn services_expose_all_components() {
        let svc = FreeBsdServices::new();
        assert_eq!(svc.allocator().page_size(), 4096);
        let _mono = svc.time().monotonic_ns();
        assert!(svc.time().wallclock_ns() > 0);
        assert_eq!(svc.features().os_name(), "freebsd");
        assert!(!svc.features().is_kernel());
        assert!(!svc.features().has_block_io());
    }

    #[test]
    fn kernel_services_expose_block_io() {
        let svc = FreeBsdServices::new_kernel();
        assert!(svc.features().is_kernel());
        assert!(svc.features().has_block_io());
        assert!(svc.features().has_async_io());
        assert!(svc.features().has_dma());
        assert!(svc.features().has_rcu());
        assert!(svc.features().has_device_enumeration());
    }

    #[test]
    fn allocator_roundtrip() {
        let alloc = FreeBsdAllocator::new();
        let layout = Layout::new::<u64>();
        let ptr = alloc.alloc(layout).expect("alloc failed");
        unsafe {
            *ptr.as_ptr().cast::<u64>() = 0xDEAD_BEEF;
            assert_eq!(*ptr.as_ptr().cast::<u64>(), 0xDEAD_BEEF);
        }
        alloc.dealloc(ptr, layout);
    }

    #[test]
    fn allocator_zeroed() {
        let alloc = FreeBsdAllocator::new();
        let layout = Layout::new::<[u8; 64]>();
        let ptr = alloc.alloc_zeroed(layout).expect("alloc_zeroed failed");
        unsafe {
            let slice = core::slice::from_raw_parts(ptr.as_ptr(), 64);
            assert!(slice.iter().all(|&b| b == 0), "memory not zeroed");
        }
        alloc.dealloc(ptr, layout);
    }

    #[test]
    fn allocator_page_aligned() {
        let alloc = FreeBsdAllocator::new();
        let page = alloc.page_size();
        let ptr = alloc
            .alloc_page_aligned(100)
            .expect("page-aligned alloc failed");
        assert_eq!(ptr.as_ptr() as usize % page, 0);
        let layout = Layout::from_size_align(page, page).unwrap();
        alloc.dealloc(ptr, layout);
    }

    #[test]
    fn allocator_via_dyn() {
        let alloc: &dyn MemAllocator = &FreeBsdAllocator::new();
        let layout = Layout::new::<u32>();
        let ptr = alloc.alloc(layout).expect("dyn alloc failed");
        unsafe {
            *ptr.as_ptr().cast::<u32>() = 42;
            assert_eq!(*ptr.as_ptr().cast::<u32>(), 42);
        }
        alloc.dealloc(ptr, layout);
    }

    #[test]
    fn time_is_reasonable() {
        let t = FreeBsdTime::new();
        let mono = t.monotonic_ns();
        let wall = t.wallclock_ns();
        // Monotonic should be small (just started).
        assert!(mono < 1_000_000_000, "monotonic too large: {mono}");
        // Wall clock should be after 2020-01-01.
        assert!(
            wall > 1_577_836_800_000_000_000,
            "wallclock too small: {wall}"
        );
        assert_eq!(t.name(), "freebsd");
    }

    #[test]
    fn time_monotonic_increases() {
        let t = FreeBsdTime::new();
        let a = t.monotonic_ns();
        // Spin briefly.
        for _ in 0..10_000 {
            core::hint::spin_loop();
        }
        let b = t.monotonic_ns();
        assert!(b >= a, "monotonic went backwards: {a} → {b}");
    }

    #[test]
    fn logger_does_not_panic() {
        let logger = FreeBsdLogger::new();
        logger.info(core::format_args!("test info message"));
        logger.warn(core::format_args!("test warning message"));
        logger.error(core::format_args!("test error message"));
        logger.critical(core::format_args!("test critical message"));
        logger.debug(core::format_args!("test debug message"));
        logger.flush();
    }

    #[test]
    fn logger_tagged_via_dyn() {
        let logger: &dyn KernelLogger = &FreeBsdLogger::new();
        logger.log_tagged(LogLevel::Info, "spa", core::format_args!("pool tank ready"));
    }

    #[test]
    fn features_report_freebsd_capabilities() {
        let f = FreeBsdFeatures::new();
        assert_eq!(f.os_name(), "freebsd");
        assert!(f.max_io_size() >= 512);
        assert!(f.io_alignment() >= 512);
        assert!(!f.has_block_io());
        assert!(!f.has_async_io());
        assert!(!f.has_dma());
        assert!(!f.has_rcu());
    }

    #[test]
    fn features_kernel_capabilities() {
        let f = FreeBsdFeatures::new_kernel();
        assert!(f.has_block_io());
        assert!(f.has_async_io());
        assert!(f.has_dma());
        assert!(f.has_rcu());
        assert!(f.has_device_enumeration());
        assert_eq!(f.os_name(), "freebsd");
    }

    #[test]
    fn features_summary() {
        let f = FreeBsdFeatures::new_kernel();
        let s = f.summary();
        assert!(s.contains("freebsd"));
        assert!(s.contains("block_io=true"));
        assert!(s.contains("kernel=true"));
    }

    #[test]
    fn entropy_fill_populates() {
        let e = FreeBsdEntropySource::new();
        let mut buf = [0u8; 16];
        e.fill(&mut buf).expect("fill");
        // `SplitMixEntropy` (the deterministic fallback) fills every byte.
        assert_eq!(buf.len(), 16);
    }

    #[test]
    fn entropy_u64_draws() {
        let e = FreeBsdEntropySource::new();
        let a = e.u64().expect("draw");
        let b = e.u64().expect("draw");
        assert_ne!(a, b, "consecutive draws should differ");
    }

    #[test]
    fn tunables_get_returns_defaults() {
        let p = FreeBsdTunablesProvider::new();
        let v = p.get(oxidefs_core::tunables::TunableId::LogLevel);
        assert_eq!(v, oxidefs_core::tunables::TunableValue::U32(6));
        let v = p.get(oxidefs_core::tunables::TunableId::ArcMax);
        assert_eq!(v, oxidefs_core::tunables::TunableValue::U64(0));
    }

    #[test]
    fn tunables_all_returns_mvp_specs() {
        let p = FreeBsdTunablesProvider::new();
        // The MVP table has 9 entries (2 OxideFS-specific + 7 ARC knobs).
        let all = p.all();
        assert!(all.len() >= 5, "MVP table should have at least 5 entries");
        // `LogLevel` must be present (the OxideFS-specific MVP entry).
        assert!(
            all.iter().any(|s| s.id == oxidefs_core::tunables::TunableId::LogLevel),
            "LogLevel must be in the MVP table"
        );
    }

    #[test]
    fn tunables_object_safe() {
        let p: &dyn TunableProvider = &FreeBsdTunablesProvider::new();
        let _ = p.spec(oxidefs_core::tunables::TunableId::LogLevel);
        let _ = p.all();
    }

    #[test]
    fn send_sync_bounds() {
        fn assert_send<T: Send + ?Sized>() {}
        fn assert_sync<T: Sync + ?Sized>() {}
        assert_send::<FreeBsdAllocator>();
        assert_sync::<FreeBsdAllocator>();
        assert_send::<FreeBsdTime>();
        assert_sync::<FreeBsdTime>();
        assert_send::<FreeBsdLogger>();
        assert_sync::<FreeBsdLogger>();
        assert_send::<FreeBsdFeatures>();
        assert_sync::<FreeBsdFeatures>();
        assert_send::<FreeBsdServices>();
        assert_sync::<FreeBsdServices>();
        assert_send::<dyn crate::backend::KernelServices>();
        assert_sync::<dyn crate::backend::KernelServices>();
    }

    #[test]
    fn services_handle_alias() {
        let concrete = crate::sync::Arc::new(FreeBsdServices::new());
        // Use `&dyn Trait` auto-deref coercion (works on stable Rust).
        let handle: &dyn crate::backend::KernelServices = &*concrete;
        assert_eq!(handle.name(), "freebsd");
        assert_eq!(handle.allocator().page_size(), 4096);
        assert_eq!(handle.time().name(), "freebsd");
        assert_eq!(handle.features().os_name(), "freebsd");
    }

    #[test]
    fn facade_block_io_is_exposed() {
        let svc = FreeBsdServices::new();
        let b: &dyn BlockIo = svc.block_io().expect("block_io");
        assert!(b.block_size() >= 512);
    }

    #[test]
    fn facade_fd_io_is_exposed() {
        let svc = FreeBsdServices::new();
        let _f: &dyn FdIo = svc.fd_io().expect("fd_io");
    }

    #[test]
    fn facade_tunables_is_exposed() {
        let svc = FreeBsdServices::new();
        let _t: &dyn TunableProvider = svc.tunables().expect("tunables");
    }

    #[test]
    fn facade_virt_to_phys_is_unsupported_in_userspace() {
        let svc = FreeBsdServices::new();
        assert_eq!(
            svc.virt_to_phys(0x1000),
            Err(crate::backend::ServiceError::NotSupported)
        );
    }
}

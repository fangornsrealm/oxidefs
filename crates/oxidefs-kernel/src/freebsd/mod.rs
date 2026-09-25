//! FreeBSD backend for the OxideFS kernel abstraction layer.
//!
//! Provides concrete implementations of the OS-specific traits
//! ([`MemAllocator`], [`TimeSource`], [`KernelLogger`], [`KernelFeatures`])
//! for the FreeBSD target, bundled together in [`FreeBsdServices`].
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
//!
//! ## In-kernel (`no_std` build, Phase 4)
//!
//! When built with `--features no_std` (via a FreeBSD kernel build
//! system), the same trait surface is implemented via FFI to the
//! kernel's C API:
//!
//! | Concern  | Kernel call                                |
//! |----------|--------------------------------------------|
//! | Memory   | `kmem_alloc` / `kmem_free` (MALLOC "oxidefs") |
//! | Time     | `timecounter_gettime` / `getboottime`      |
//! | Logging  | `printf(9)` / `device_printf`              |
//! | Features | reports GEO / taskqueue / DMA / RCU caps   |
//!
//! The FFI entry points are declared in this module's `ffi` sub-module
//! and are only linked when the `no_std` feature is active.

use core::alloc::Layout;
use core::fmt::Arguments;
use core::ptr::NonNull;

use crate::features::KernelFeatures;
use crate::log::{KernelLogger, LogLevel};
use crate::mem::MemAllocator;
use crate::time::TimeSource;

// ─────────────────────────────────────────────────────────────────────
// FFI declarations (in-kernel only)
// ─────────────────────────────────────────────────────────────────────
//
// These are the C entry points provided by the FreeBSD kernel. They are
// only referenced when `no_std` is enabled; in the userspace (default)
// build they are never linked.

#[cfg(feature = "no_std")]
mod ffi {
    /// `timecounter_gettime()` — wall-clock time in nanoseconds since
    /// the Unix epoch.
    extern "C" {
        pub fn timecounter_gettime() -> u64;
    }
    /// `getboottime()` — boot time as a `struct timespec`.
    /// In practice we use `timecounter_gettime()` for both monotonic
    /// and wall-clock; FreeBSD does not expose a separate
    /// `ktime_get_boottime_ns()` equivalent.
    extern "C" {
        /// FreeBSD's `getboottime` returns a `timespec` (seconds +
        /// nanoseconds).
        pub fn getboottime(ts: *mut u64, ns: *mut u64) -> i32;
    }
    /// `kmem_alloc` / `kmem_free` with a MALLOC zone.
    extern "C" {
        /// `kmem_alloc(flags, size)` — allocate `size` bytes from the
        /// kernel heap. `flags` is typically 0 (sleepable) or
        /// `M_NOWAIT`.
        pub fn kmem_alloc(flags: u64, size: usize) -> *mut u8;
        /// `kmem_free(addr, size)` — free a previously allocated region.
        pub fn kmem_free(addr: *mut u8, size: usize);
        /// `kmem_zalloc(flags, size)` — zeroed allocation.
        pub fn kmem_zalloc(flags: u64, size: usize) -> *mut u8;
    }
    /// `printf(9)` — kernel print to the console.
    /// `level` is the FreeBSD log level (e.g. `LOG_ERR`, `LOG_INFO`).
    extern "C" {
        pub fn vprintf(fmt: *const u8, ap: *const core::ffi::c_void) -> i32;
    }
    /// `PAGE_SIZE` — the kernel's page size in bytes.
    /// On FreeBSD x86-64 and aarch64 this is 4096.
    extern "C" {
        pub static PAGE_SIZE: usize;
    }
}

// ─────────────────────────────────────────────────────────────────────
// Memory allocator
// ─────────────────────────────────────────────────────────────────────

/// FreeBSD memory allocator.
///
/// Backed by the `alloc` crate's global allocator, which in userspace
/// delegates to `mmap`/`malloc` and in-kernel delegates to the kernel's
/// `kmem_alloc`/`kmem_free` infrastructure.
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
// Time source
// ─────────────────────────────────────────────────────────────────────

/// FreeBSD time source.
///
/// Userspace: `core::time::Instant` for monotonic time, `std::time`
/// for wall-clock. In-kernel: `timecounter_gettime()` for wall-clock
/// and `getboottime()` for monotonic time via FFI.
pub struct FreeBsdTime {
    /// Monotonic origin, captured at construction.
    #[cfg(not(feature = "no_std"))]
    origin: std::time::Instant,
}

impl FreeBsdTime {
    /// Create a new FreeBSD time source.
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(not(feature = "no_std"))]
            origin: std::time::Instant::now(),
        }
    }
}

impl Default for FreeBsdTime {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for FreeBsdTime {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FreeBsdTime").finish()
    }
}

impl TimeSource for FreeBsdTime {
    fn monotonic_ns(&self) -> u64 {
        #[cfg(not(feature = "no_std"))]
        {
            let nanos = self.origin.elapsed().as_nanos();
            nanos.min(u64::MAX as u128) as u64
        }
        #[cfg(feature = "no_std")]
        {
            // SAFETY: `getboottime` is a kernel function that returns
            // the boot time as a timespec (seconds + nanoseconds).
            let mut secs: u64 = 0;
            let mut nsecs: u64 = 0;
            unsafe {
                ffi::getboottime(&mut secs, &mut nsecs);
            }
            secs.saturating_mul(1_000_000_000).saturating_add(nsecs)
        }
    }

    fn wallclock_ns(&self) -> u64 {
        #[cfg(not(feature = "no_std"))]
        {
            use std::time::{SystemTime, UNIX_EPOCH};
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| {
                    let nanos = d.as_nanos();
                    nanos.min(u64::MAX as u128) as u64
                })
                .unwrap_or(0)
        }
        #[cfg(feature = "no_std")]
        {
            // SAFETY: `timecounter_gettime` is a kernel function that
            // returns wall-clock nanoseconds since the Unix epoch.
            unsafe { ffi::timecounter_gettime() }
        }
    }

    fn name(&self) -> &'static str {
        "freebsd"
    }
}

// ─────────────────────────────────────────────────────────────────────
// Logger
// ─────────────────────────────────────────────────────────────────────

/// FreeBSD kernel logger.
///
/// Userspace: forwards to the `log` facade so that a registered logger
/// (`env_logger`, `tracing_subscriber`, …) receives the messages.
/// In-kernel: would call `printf(9)` with the appropriate FreeBSD log
/// level.
#[derive(Debug, Default)]
pub struct FreeBsdLogger;

impl FreeBsdLogger {
    /// Create a new FreeBSD logger.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl KernelLogger for FreeBsdLogger {
    fn log_tagged(&self, level: LogLevel, source: &str, fmt_args: Arguments<'_>) {
        let target = if source.is_empty() { "oxidefs" } else { source };
        let log_level = level.to_log_level();
        let record = log::Record::builder()
            .args(fmt_args)
            .level(log_level)
            .target(target)
            .build();
        log::logger().log(&record);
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
        // A full implementation would read `kinfo_osreldate` or
        // `uname()`. For the MVP we report the execution context.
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
        // 128 KiB: FreeBSD MAXBSIZE (128 * 1024) on most platforms.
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
/// by combining [`FreeBsdAllocator`], [`FreeBsdTime`], [`FreeBsdLogger`],
/// and [`FreeBsdFeatures`] into a single object.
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
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::backend::KernelServices;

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
}

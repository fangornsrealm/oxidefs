//! Linux backend for the OxideFS kernel abstraction layer.
//!
//! Provides concrete implementations of the OS-specific traits
//! ([`MemAllocator`], [`TimeSource`], [`KernelLogger`], [`KernelFeatures`])
//! for the Linux target, bundled together in [`LinuxServices`].
//!
//! ## Userspace (default build)
//!
//! With the default features (`linux` only, no `no_std`), this backend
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
//! When built with `--features no_std` (via `cargo-kbuild` for the
//! Linux kernel's Rust support), the same trait surface is implemented
//! via FFI to the kernel's C API:
//!
//! | Concern  | Kernel call                                |
//! |----------|--------------------------------------------|
//! | Memory   | `kmalloc` / `kfree` (or `alloc_pages`)     |
//! | Time     | `ktime_get_boottime_ns()` / `…_realtime_ns`|
//! | Logging  | `printk` with `KERN_*` levels              |
//! | Features | reports in-kernel block/DMA/RCU caps       |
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
// These are the C entry points provided by the Linux kernel's Rust
// support layer. They are only referenced when `no_std` is enabled;
// in the userspace (default) build they are never linked.

#[cfg(feature = "no_std")]
mod ffi {
    extern "C" {
        /// `ktime_get_boottime_ns()` — monotonic nanoseconds since boot.
        pub fn ktime_get_boottime_ns() -> u64;
        /// `ktime_get_realtime_ns()` — wall-clock nanoseconds since the
        /// Unix epoch.
        pub fn ktime_get_realtime_ns() -> u64;
        /// `printk` with a pre-formatted level prefix.
        /// `level` is the `KERN_*` numeric value (0 = ALERT … 7 = DEBUG).
        ///
        /// Declared for the in-kernel logging path (`LinuxLogger` today
        /// forwards to the `log` facade); not yet called from Rust.
        #[allow(dead_code)]
        pub fn printk(level: u32, fmt: *const u8) -> u32;
        /// `PAGE_SIZE` — the kernel's page size in bytes.
        pub static PAGE_SIZE: usize;
    }
}

// ─────────────────────────────────────────────────────────────────────
// Memory allocator
// ─────────────────────────────────────────────────────────────────────

/// Linux memory allocator.
///
/// Backed by the `alloc` crate's global allocator, which in userspace
/// delegates to `mmap`/`malloc` and in-kernel (Rust) delegates to the
/// kernel's `kmalloc`/`kfree` or `alloc_pages` infrastructure.
#[derive(Debug, Default)]
pub struct LinuxAllocator;

impl LinuxAllocator {
    /// Create a new Linux allocator.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl MemAllocator for LinuxAllocator {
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
            // 4096 on x86-64 and aarch64 Linux. A full userspace
            // implementation could query `sysconf(_SC_PAGESIZE)`, but
            // 4096 is correct for every mainstream Linux target.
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

/// Linux time source.
///
/// Userspace: `core::time::Instant` for monotonic time, `std::time`
/// for wall-clock. In-kernel: `ktime_get_boottime_ns()` and
/// `ktime_get_realtime_ns()` via FFI.
pub struct LinuxTime {
    /// Monotonic origin, captured at construction.
    #[cfg(not(feature = "no_std"))]
    origin: std::time::Instant,
}

impl LinuxTime {
    /// Create a new Linux time source.
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(not(feature = "no_std"))]
            origin: std::time::Instant::now(),
        }
    }
}

impl Default for LinuxTime {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for LinuxTime {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LinuxTime").finish()
    }
}

impl TimeSource for LinuxTime {
    fn monotonic_ns(&self) -> u64 {
        #[cfg(not(feature = "no_std"))]
        {
            let nanos = self.origin.elapsed().as_nanos();
            nanos.min(u64::MAX as u128) as u64
        }
        #[cfg(feature = "no_std")]
        {
            // SAFETY: `ktime_get_boottime_ns` is a kernel function that
            // returns a u64 nanosecond counter since boot.
            unsafe { ffi::ktime_get_boottime_ns() }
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
            // SAFETY: `ktime_get_realtime_ns` is a kernel function that
            // returns wall-clock nanoseconds since the Unix epoch.
            unsafe { ffi::ktime_get_realtime_ns() }
        }
    }

    fn name(&self) -> &'static str {
        "linux"
    }
}

// ─────────────────────────────────────────────────────────────────────
// Logger
// ─────────────────────────────────────────────────────────────────────

/// Linux kernel logger.
///
/// Userspace: forwards to the `log` facade so that a registered logger
/// (`env_logger`, `tracing_subscriber`, …) receives the messages.
/// In-kernel: would call `printk` with the appropriate `KERN_*` level.
#[derive(Debug, Default)]
pub struct LinuxLogger;

impl LinuxLogger {
    /// Create a new Linux logger.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl KernelLogger for LinuxLogger {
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

/// Linux kernel feature probe.
///
/// Reports Linux-specific capabilities. In userspace (`kernel = false`)
/// block I/O, async I/O, DMA, and RCU are unavailable. In-kernel
/// (`kernel = true`) they are available via the block layer, workqueues,
/// DMA APIs, and RCU.
#[derive(Debug)]
pub struct LinuxFeatures {
    kernel: bool,
}

impl LinuxFeatures {
    /// Create a feature probe for a **userspace** context (FUSE daemon,
    /// CLI tools, unit tests).
    #[must_use]
    pub fn new() -> Self {
        Self { kernel: false }
    }

    /// Create a feature probe for an **in-kernel** context (Linux kernel
    /// module).
    #[must_use]
    pub fn new_kernel() -> Self {
        Self { kernel: true }
    }
}

impl Default for LinuxFeatures {
    fn default() -> Self {
        Self::new()
    }
}

impl KernelFeatures for LinuxFeatures {
    fn os_name(&self) -> &'static str {
        "linux"
    }

    fn os_version(&self) -> &'static str {
        // A full implementation would read `uname()` (userspace) or
        // `init_utsname()->release` (in-kernel). For the MVP we report
        // the execution context.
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
        // 128 KiB: Linux block layer BIO_MAX_SECTORS (256) × 512-byte
        // sectors. Larger requests must be split by the caller.
        131_072
    }

    fn io_alignment(&self) -> usize {
        512
    }

    fn has_native_crc32c(&self) -> bool {
        // SSE-4.2 `crc32` on x86-64; PMULL/CRC on aarch64.
        // A production build would check CPUID at runtime.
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

/// The Linux backend bundle: implements [`crate::backend::KernelServices`]
/// by combining [`LinuxAllocator`], [`LinuxTime`], [`LinuxLogger`], and
/// [`LinuxFeatures`] into a single object.
///
/// # Example
///
/// ```ignore
/// use oxidefs_kernel::linux::LinuxServices;
/// use oxidefs_kernel::KernelServices;
///
/// let svc = LinuxServices::new();
/// let layout = core::alloc::Layout::new::<u64>().unwrap();
/// let ptr = svc.allocator().alloc(layout).expect("alloc");
/// svc.allocator().dealloc(ptr, layout);
///
/// let now = svc.time().wallclock_ns();
/// svc.logger().info("wallclock = {now} ns");
/// ```
#[derive(Debug)]
pub struct LinuxServices {
    allocator: LinuxAllocator,
    time: LinuxTime,
    logger: LinuxLogger,
    features: LinuxFeatures,
}

impl LinuxServices {
    /// Create a new Linux services bundle for a **userspace** context.
    #[must_use]
    pub fn new() -> Self {
        Self {
            allocator: LinuxAllocator::new(),
            time: LinuxTime::new(),
            logger: LinuxLogger::new(),
            features: LinuxFeatures::new(),
        }
    }

    /// Create a new Linux services bundle for an **in-kernel** context.
    #[must_use]
    pub fn new_kernel() -> Self {
        Self {
            allocator: LinuxAllocator::new(),
            time: LinuxTime::new(),
            logger: LinuxLogger::new(),
            features: LinuxFeatures::new_kernel(),
        }
    }
}

impl Default for LinuxServices {
    fn default() -> Self {
        Self::new()
    }
}

impl crate::backend::KernelServices for LinuxServices {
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
        "linux"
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
        let svc = LinuxServices::new();
        assert_eq!(svc.allocator().page_size(), 4096);
        let _mono = svc.time().monotonic_ns();
        assert!(svc.time().wallclock_ns() > 0);
        assert_eq!(svc.features().os_name(), "linux");
        assert!(!svc.features().is_kernel());
        assert!(!svc.features().has_block_io());
    }

    #[test]
    fn kernel_services_expose_block_io() {
        let svc = LinuxServices::new_kernel();
        assert!(svc.features().is_kernel());
        assert!(svc.features().has_block_io());
        assert!(svc.features().has_async_io());
        assert!(svc.features().has_dma());
        assert!(svc.features().has_rcu());
        assert!(svc.features().has_device_enumeration());
    }

    #[test]
    fn allocator_roundtrip() {
        let alloc = LinuxAllocator::new();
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
        let alloc = LinuxAllocator::new();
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
        let alloc = LinuxAllocator::new();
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
        let alloc: &dyn MemAllocator = &LinuxAllocator::new();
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
        let t = LinuxTime::new();
        let mono = t.monotonic_ns();
        let wall = t.wallclock_ns();
        // Monotonic should be small (just started).
        assert!(mono < 1_000_000_000, "monotonic too large: {mono}");
        // Wall clock should be after 2020-01-01.
        assert!(
            wall > 1_577_836_800_000_000_000,
            "wallclock too small: {wall}"
        );
        assert_eq!(t.name(), "linux");
    }

    #[test]
    fn time_monotonic_increases() {
        let t = LinuxTime::new();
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
        let logger = LinuxLogger::new();
        logger.info(core::format_args!("test info message"));
        logger.warn(core::format_args!("test warning message"));
        logger.error(core::format_args!("test error message"));
        logger.critical(core::format_args!("test critical message"));
        logger.debug(core::format_args!("test debug message"));
        logger.flush();
    }

    #[test]
    fn logger_tagged_via_dyn() {
        let logger: &dyn KernelLogger = &LinuxLogger::new();
        logger.log_tagged(LogLevel::Info, "spa", core::format_args!("pool tank ready"));
    }

    #[test]
    fn features_report_linux_capabilities() {
        let f = LinuxFeatures::new();
        assert_eq!(f.os_name(), "linux");
        assert!(f.max_io_size() >= 512);
        assert!(f.io_alignment() >= 512);
        assert!(!f.has_block_io());
        assert!(!f.has_async_io());
        assert!(!f.has_dma());
        assert!(!f.has_rcu());
    }

    #[test]
    fn features_kernel_capabilities() {
        let f = LinuxFeatures::new_kernel();
        assert!(f.has_block_io());
        assert!(f.has_async_io());
        assert!(f.has_dma());
        assert!(f.has_rcu());
        assert!(f.has_device_enumeration());
        assert_eq!(f.os_name(), "linux");
    }

    #[test]
    fn features_summary() {
        let f = LinuxFeatures::new_kernel();
        let s = f.summary();
        assert!(s.contains("linux"));
        assert!(s.contains("block_io=true"));
        assert!(s.contains("kernel=true"));
    }

    #[test]
    fn send_sync_bounds() {
        fn assert_send<T: Send + ?Sized>() {}
        fn assert_sync<T: Sync + ?Sized>() {}
        assert_send::<LinuxAllocator>();
        assert_sync::<LinuxAllocator>();
        assert_send::<LinuxTime>();
        assert_sync::<LinuxTime>();
        assert_send::<LinuxLogger>();
        assert_sync::<LinuxLogger>();
        assert_send::<LinuxFeatures>();
        assert_sync::<LinuxFeatures>();
        assert_send::<LinuxServices>();
        assert_sync::<LinuxServices>();
        assert_send::<dyn crate::backend::KernelServices>();
        assert_sync::<dyn crate::backend::KernelServices>();
    }

    #[test]
    fn services_handle_alias() {
        let concrete = crate::sync::Arc::new(LinuxServices::new());
        // Use `&dyn Trait` auto-deref coercion (works on stable Rust).
        let handle: &dyn crate::backend::KernelServices = &*concrete;
        assert_eq!(handle.name(), "linux");
        assert_eq!(handle.allocator().page_size(), 4096);
        assert_eq!(handle.time().name(), "linux");
        assert_eq!(handle.features().os_name(), "linux");
    }
}

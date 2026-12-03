//! FreeBSD kernel logger.
//!
//! | Mode      | Mechanism                                              |
//! |-----------|--------------------------------------------------------|
//! | userspace | the `log` facade (so `env_logger` / `tracing` receive the message) |
//! | in-kernel | the `log` facade — the `no_std` build provides a `log` backend (e.g. a kernel logger backed by the C-shim's `vprintf`) or a `NullLogger` for performance-critical paths |
//!
//! C reference (ZFS SPL): `spl_cmn_err.c` `vcmn_err(ce_mask, fmt, ap)`:
//!
//! ```c
//! void
//! vcmn_err(ce_mask_t ce_mask, const char *fmt, va_list ap)
//! {
//! 	char *buf;
//! 	size_t len;
//!
//! 	if (ce_mask == CE_PANIC) {
//! 		vpanic(fmt, ap);
//! 		return;
//! 	}
//!
//! 	len = vsnprintf(NULL, 0, fmt, ap) + 1;
//! 	buf = kmem_alloc(len, KM_SLEEP);
//! 	(void) vsnprintf(buf, len, fmt, ap);
//! 	buf[len - 1] = '\n';
//! 	vprintf("%s", buf);   /* → syslog(level, ...) with a LOG_* level */
//! 	kmem_strfree(buf);
//! }
//! ```
//!
//! The kernel's actual "write to the console" call is `vprintf(fmt, ap)`
//! (or `syslog(level, fmt, ...)` on FreeBSD).  Rust's `extern "C"` FFI
//! **cannot invoke C variadic functions** (the call convention does not
//! match), so this Rust logger routes through the `log` facade in both
//! build modes:
//!
//! * In **userspace**, the registered `env_logger` / `tracing` backend
//!   does the console write.
//! * In **in-kernel**, the kernel build provides a `log` backend (the
//!   natural place for the C-shim's `vprintf` lives) or uses a
//!   `NullLogger` on hot paths.  The `KernelLogger` trait is object-safe
//!   and `Send + Sync`, so the kernel's own backend can be swapped in
//!   without touching this code.
//!
//! This keeps the Rust side free of any variadic FFI (which is impossible
//! in stable Rust) while still matching the C reference's *shape*
//! (level + tagged message → kernel console).

use crate::log::{KernelLogger, LogLevel};
use core::fmt::Arguments;

/// FreeBSD kernel logger.
///
/// Routes to the `log` facade in both build modes (see the module
/// docs for why).  The `LogLevel` → `log::Level` mapping follows the
/// table in `crate::log`: Critical/Error→Error, Warning→Warn,
/// Info→Info, Debug→Debug.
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

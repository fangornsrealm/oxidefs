//! Kernel logging abstraction.
//!
//! This module defines the [`KernelLogger`] trait, which provides a
//! uniform, OS-agnostic logging interface for kernel-level diagnostics.
//!
//! ## Design
//!
//! The trait is intentionally minimal:
//!
//! * **Object-safe** – can be used as `dyn KernelLogger` (via
//!   `Arc<dyn KernelLogger>` or `Box<dyn KernelLogger>`).
//! * **`Send + Sync`** – required because kernel logging may be
//!   invoked from any thread or execution context (softirq, tasklet,
//!   worker thread, etc.).
//! * **`no_std`-clean** – uses only `core::fmt` and the `log` facade;
//!   no `std` types are required.
//!
//! ## Log levels
//!
//! Levels map to platform-specific kernel log facilities:
//!
//! | [`LogLevel`] | Linux `printk` | FreeBSD       |
//! |---|---|---|
//! | `Critical` | `KERN_CRIT`    | `CRIT`        |
//! | `Error`    | `KERN_ERR`     | `ERR`         |
//! | `Warning`  | `KERN_WARNING` | `WARNING`     |
//! | `Info`     | `KERN_INFO`    | `INFO`        |
//! | `Debug`    | `KERN_DEBUG`   | `DEBUG`       |
//!
//! ## Example
//!
//! ```ignore
//! use oxidefs_kernel::{KernelLogger, LogLevel, NullLogger};
//!
//! struct SpaLogger;
//!
//! impl KernelLogger for SpaLogger {
//!     fn log_tagged(&self, level: LogLevel, source: &str, fmt_args: core::fmt::Arguments<'_>) {
//!         // Call platform-specific kernel print (printk, printf, ...).
//!         let _ = (level, source, fmt_args);
//!     }
//! }
//!
//! let logger = SpaLogger;
//! logger.error("pool {name} import failed", name = "tank");
//! logger.info("scrub started on vdev 0");
//! ```

use core::fmt::Arguments;

use crate::sync::Mutex;
use alloc::string::{String, ToString};

/// Log severity levels for kernel diagnostics.
///
/// These levels are deliberately independent of any particular logging
/// facade so that the kernel abstraction layer remains `no_std`-clean
/// and portable.  In practice, backends map these to platform-specific
/// kernel log levels (e.g. Linux `KERN_*`, FreeBSD `DPRINTF` levels).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LogLevel {
    /// Critical error – the condition may cause data loss or kernel
    /// panic.  Should be logged immediately and unconditionally.
    ///
    /// Linux: `KERN_CRIT` / FreeBSD: `CRIT`
    Critical,
    /// Error – an operation failed but the system can continue.
    ///
    /// Linux: `KERN_ERR` / FreeBSD: `ERR`
    Error,
    /// Warning – something unexpected happened that may warrant
    /// investigation but is not fatal.
    ///
    /// Linux: `KERN_WARNING` / FreeBSD: `WARNING`
    Warning,
    /// Informational – normal operational messages (pool created,
    /// scrub started, etc.).
    ///
    /// Linux: `KERN_INFO` / FreeBSD: `INFO`
    Info,
    /// Debug – verbose diagnostic output.  Usually suppressed in
    /// production; enable via a module parameter or build flag.
    ///
    /// Linux: `KERN_DEBUG` / FreeBSD: `DEBUG`
    Debug,
}

impl LogLevel {
    /// Returns the short, human-readable name of this level
    /// (suitable for log-line prefixes).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Critical => "CRIT",
            Self::Error => "ERR",
            Self::Warning => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
        }
    }

    /// Returns `true` if this level represents a condition that should
    /// be logged by default (i.e. without explicitly enabling verbose
    /// logging).
    ///
    /// `Critical`, `Error`, and `Warning` return `true`; `Info` and
    /// `Debug` return `false`.
    #[must_use]
    pub const fn is_severe(self) -> bool {
        matches!(self, Self::Critical | Self::Error | Self::Warning)
    }

    /// Convert to the [`log::Level`] equivalent (for forwarding to the
    /// `log` facade in the default trait implementation).
    #[must_use]
    pub const fn to_log_level(self) -> log::Level {
        match self {
            Self::Critical => log::Level::Error,
            Self::Error => log::Level::Error,
            Self::Warning => log::Level::Warn,
            Self::Info => log::Level::Info,
            Self::Debug => log::Level::Debug,
        }
    }
}

impl core::fmt::Display for LogLevel {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.name())
    }
}

/// A uniform, OS-agnostic logging interface for kernel-level
/// diagnostics.
///
/// # Object safety
///
/// This trait is object-safe and can be used behind a trait object:
///
/// ```ignore
/// use oxidefs_kernel::{KernelLogger, NullLogger};
/// let logger: &dyn KernelLogger = &NullLogger;
/// ```
///
/// # `Send + Sync`
///
/// The supertrait bounds require `Send + Sync` because kernel logging
/// may be invoked from any thread or execution context.
///
/// # Default behaviour
///
/// The default implementation of [`log_tagged`](Self::log_tagged)
/// forwards the message to the [`log`](https://docs.rs/log) facade.
/// In-kernel backends (Linux, FreeBSD, …) should **override**
/// `log_tagged` to call the platform's native kernel print facility
/// (`printk`, `device_printf`, …) directly, bypassing the `log`
/// facade entirely.
pub trait KernelLogger: Send + Sync {
    /// Emit a log message at the given [`LogLevel`] with a subsystem
    /// tag.
    ///
    /// # Arguments
    ///
    /// * `level`    – the severity of the message.
    /// * `source`   – a short subsystem identifier (e.g. `"spa"`,
    ///   `"dsl"`, `"vdev"`).  An empty string means "untagged" and is
    ///   rendered as the crate name `"oxidefs"` in the default
    ///   implementation.
    /// * `fmt_args` – a pre-built [`core::fmt::Arguments`] value
    ///   (produced by `format_args!`, same mechanism as `println!`).
    fn log_tagged(&self, level: LogLevel, source: &str, fmt_args: Arguments<'_>) {
        // Default: forward to the `log` facade so that a registered
        // logger (e.g. `env_logger` in userspace tests) receives the
        // message.  In-kernel backends override this to call `printk`
        // / `printf` directly.
        //
        // `Logger::log` performs its own enabled-level check, so we do
        // not need a separate `log_enabled!` guard here.  The builder
        // API is preferred over a struct literal because it stays
        // source-compatible across `log` 0.4.x releases and keeps this
        // method `no_std`-clean.
        let target = if source.is_empty() { "oxidefs" } else { source };
        let level = level.to_log_level();
        let record = log::Record::builder()
            .args(fmt_args)
            .level(level)
            .target(target)
            .build();
        log::logger().log(&record);
    }

    /// Emit a log message without a subsystem tag.
    ///
    /// This is the primary entry point; it delegates to
    /// [`log_tagged`](Self::log_tagged) with an empty source string.
    fn log(&self, level: LogLevel, fmt_args: Arguments<'_>) {
        self.log_tagged(level, "", fmt_args);
    }

    // ── Level-specific convenience methods ─────────────────────────

    /// Log a `Critical`-level message.
    ///
    /// # Example
    /// ```ignore
    /// logger.critical(format_args!("pool {name} lost quorum", name = "tank"));
    /// ```
    fn critical(&self, fmt_args: Arguments<'_>) {
        self.log(LogLevel::Critical, fmt_args);
    }

    /// Log an `Error`-level message.
    ///
    /// # Example
    /// ```ignore
    /// logger.error(format_args!("I/O error on vdev 0"));
    /// ```
    fn error(&self, fmt_args: Arguments<'_>) {
        self.log(LogLevel::Error, fmt_args);
    }

    /// Log a `Warning`-level message.
    ///
    /// # Example
    /// ```ignore
    /// logger.warn(format_args!("retrying scrub after timeout"));
    /// ```
    fn warn(&self, fmt_args: Arguments<'_>) {
        self.log(LogLevel::Warning, fmt_args);
    }

    /// Log an `Info`-level message.
    ///
    /// # Example
    /// ```ignore
    /// logger.info(format_args!("pool tank imported, TXG 42"));
    /// ```
    fn info(&self, fmt_args: Arguments<'_>) {
        self.log(LogLevel::Info, fmt_args);
    }

    /// Log a `Debug`-level message.
    ///
    /// # Example
    /// ```ignore
    /// logger.debug(format_args!("vdev 0: read LBA {lba} len {len}", lba = 1024, len = 512));
    /// ```
    fn debug(&self, fmt_args: Arguments<'_>) {
        self.log(LogLevel::Debug, fmt_args);
    }

    /// Flush any buffered log entries.
    ///
    /// Most kernel environments write log messages synchronously, so
    /// this is a no-op by default.  Backends that buffer (e.g. to
    /// reduce syscall overhead in tight loops) should override this to
    /// drain their buffer.
    ///
    /// This is called before a panic handler runs to ensure all
    /// pending messages are delivered.
    fn flush(&self) {}
}

/// A [`KernelLogger`] that discards all messages.
///
/// Useful in performance-critical paths, during early boot before the
/// real logger is available, or as a placeholder in tests.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullLogger;

impl KernelLogger for NullLogger {
    fn log_tagged(&self, _level: LogLevel, _source: &str, _fmt_args: Arguments<'_>) {
        // Intentionally empty.
    }
}

/// A [`KernelLogger`] that captures messages into an in-memory buffer.
///
/// Intended for **unit tests** and integration harnesses that need to
/// assert on the messages a code path emits.  Not suitable for
/// production use (unbounded memory growth).
///
/// # Example
///
/// ```ignore
/// use oxidefs_kernel::log::{KernelLogger, CapturingLogger, LogLevel};
///
/// let logger = CapturingLogger::new();
/// logger.error("pool {name} failed", name = "tank");
/// logger.warn("retrying");
///
/// let msgs = logger.messages();
/// assert_eq!(msgs.len(), 2);
/// assert_eq!(msgs[0].level, LogLevel::Error);
/// assert_eq!(msgs[0].source, "");
/// assert_eq!(msgs[0].text, "pool tank failed");
/// ```
#[derive(Debug)]
pub struct CapturingLogger {
    messages: Mutex<alloc::vec::Vec<CapturedMessage>>,
}

/// A single captured log entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedMessage {
    /// The severity level of the message.
    pub level: LogLevel,
    /// The subsystem tag (empty string if untagged).
    pub source: String,
    /// The formatted message text.
    pub text: String,
}

impl CapturingLogger {
    /// Create a new empty capturing logger.
    #[must_use]
    pub fn new() -> Self {
        Self {
            messages: Mutex::new(alloc::vec::Vec::new()),
        }
    }

    /// Return a snapshot (clone) of all captured messages.
    ///
    /// A clone is returned (rather than a reference) because the
    /// messages live behind a mutex; the guard would be dropped before
    /// the caller could hold a stable `&[CapturedMessage]`.
    #[must_use]
    pub fn messages(&self) -> alloc::vec::Vec<CapturedMessage> {
        self.messages
            .lock()
            .expect("capturing logger poisoned")
            .clone()
    }

    /// Return the number of captured messages.
    #[must_use]
    pub fn len(&self) -> usize {
        self.messages
            .lock()
            .expect("capturing logger poisoned")
            .len()
    }

    /// Return `true` if no messages have been captured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.messages
            .lock()
            .expect("capturing logger poisoned")
            .is_empty()
    }

    /// Clear all captured messages.
    pub fn clear(&self) {
        self.messages
            .lock()
            .expect("capturing logger poisoned")
            .clear();
    }
}

impl Default for CapturingLogger {
    fn default() -> Self {
        Self::new()
    }
}

impl KernelLogger for CapturingLogger {
    fn log_tagged(&self, level: LogLevel, source: &str, fmt_args: Arguments<'_>) {
        let text = alloc::format!("{}", fmt_args);
        let source = if source.is_empty() { "oxidefs" } else { source };
        self.messages
            .lock()
            .expect("capturing logger poisoned")
            .push(CapturedMessage {
                level,
                source: source.to_string(),
                text,
            });
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn log_level_ordering() {
        assert!(LogLevel::Critical < LogLevel::Error);
        assert!(LogLevel::Error < LogLevel::Warning);
        assert!(LogLevel::Warning < LogLevel::Info);
        assert!(LogLevel::Info < LogLevel::Debug);
    }

    #[test]
    fn log_level_names() {
        assert_eq!(LogLevel::Critical.name(), "CRIT");
        assert_eq!(LogLevel::Error.name(), "ERR");
        assert_eq!(LogLevel::Warning.name(), "WARN");
        assert_eq!(LogLevel::Info.name(), "INFO");
        assert_eq!(LogLevel::Debug.name(), "DEBUG");
    }

    #[test]
    fn log_level_is_severe() {
        assert!(LogLevel::Critical.is_severe());
        assert!(LogLevel::Error.is_severe());
        assert!(LogLevel::Warning.is_severe());
        assert!(!LogLevel::Info.is_severe());
        assert!(!LogLevel::Debug.is_severe());
    }

    #[test]
    fn log_level_display() {
        assert_eq!(LogLevel::Critical.to_string(), "CRIT");
        assert_eq!(LogLevel::Error.to_string(), "ERR");
        assert_eq!(LogLevel::Warning.to_string(), "WARN");
        assert_eq!(LogLevel::Info.to_string(), "INFO");
        assert_eq!(LogLevel::Debug.to_string(), "DEBUG");
    }

    #[test]
    fn null_logger_is_object_safe() {
        fn take(_: &dyn KernelLogger) {}
        take(&NullLogger);
    }

    #[test]
    fn capturing_logger_stores_messages() {
        let logger = CapturingLogger::new();
        logger.error(core::format_args!("pool {name} failed", name = "tank"));
        logger.warn(core::format_args!("retrying"));
        logger.info(core::format_args!("recovered"));

        let msgs = logger.messages();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0].level, LogLevel::Error);
        assert_eq!(msgs[0].source, "oxidefs");
        assert_eq!(msgs[0].text, "pool tank failed");
        assert_eq!(msgs[1].level, LogLevel::Warning);
        assert_eq!(msgs[2].level, LogLevel::Info);
        assert!(!logger.is_empty());

        logger.clear();
        assert!(logger.is_empty());
        assert_eq!(logger.len(), 0);
    }

    #[test]
    fn logger_is_object_safe() {
        fn take(_: &dyn KernelLogger) {}
        let logger = CapturingLogger::new();
        take(&logger);
    }

    #[test]
    fn logger_send_sync() {
        fn assert_send<T: Send + ?Sized>() {}
        fn assert_sync<T: Sync + ?Sized>() {}
        assert_send::<NullLogger>();
        assert_sync::<NullLogger>();
        assert_send::<dyn KernelLogger>();
        assert_sync::<dyn KernelLogger>();
    }
}

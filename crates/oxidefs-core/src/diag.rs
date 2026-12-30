//! Diagnostic message sink (kernel-leg observability).
//!
//! The engine's `p07ab!` macro and the adapter's `dispatch_payload!`
//! macro abort at specific points during a dispatch and carry a human-
//! readable message. In `no_std` mode (the kernel build) those messages
//! had no destination — `p07ab!` was a no-op and `dispatch_payload!`
//! dropped the `Error` at the crate boundary, so every kernel-leg engine
//! failure returned a bare errno with no reason (the 2026-12-30 G-6
//! data-bar diagnosis was blocked exactly here).
//!
//! This module provides a single global sink (a raw function pointer in
//! a `core::sync::atomic`) that the host install (the kernel module's
//! `init`) sets once and both the engine and the adapter call through.
//! The host install is a one-liner that formats the message and calls
//! `pr_err` (via `compat::log::err`), so the message appears in dmesg.
//!
//! `no_std`-clean: only `core::fmt` + a raw atomic. The host install
//! supplies the C-ABI sink function (the kernel module's `backend.c`
//! `oxidefs_diag_emit`); a userspace `no_std` build that never calls
//! [`set_sink`] stays silent (the default).

use alloc::string::ToString;
use core::fmt;
use core::sync::atomic::{AtomicPtr, Ordering};

type SinkFn = extern "C" fn(*const u8, usize);

/// The global sink: a raw pointer to a `fn(*const u8, usize)` C-ABI
/// function. `null` = not installed (the message is silently dropped —
/// the safe default for a user-space `no_std` build that never sets it).
static SINK: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());

/// Install the diagnostic sink. `f` is a raw function pointer (the host
/// install is a stable `fn`, so the pointer is valid for the lifetime
/// of the process / kernel module). Passing a `null` pointer removes
/// the sink.
///
/// # Safety
///
/// The caller must ensure `f` points to a valid function with the
/// signature `extern "C" fn(*const u8, usize)`. A `null` value is
/// always safe (removes the sink).
pub unsafe fn set_sink(f: *const core::ffi::c_void) {
    SINK.store(f as *mut u8, Ordering::SeqCst);
}

/// True if a sink is installed (callers use this to avoid the
/// `to_string()` cost when no sink is active).
pub fn is_installed() -> bool {
    !SINK.load(Ordering::Acquire).is_null()
}

/// Emit a formatted diagnostic message to the installed sink (if any).
/// `no_std`-clean: no `std`, no `eprintln!`, no env-var gate. The
/// message is a `core::fmt::Arguments` (a `format_args!` expression at
/// the call site, so the format string stays a literal there) — the
/// `to_string()` is only paid when a sink is installed. Newlines in the
/// formatted output are flattened to spaces (kernel log lines are
/// single-line; a multi-line abort reason would interleave with other
/// dmesg traffic and become unreadable).
pub fn log(args: fmt::Arguments<'_>) {
    if !is_installed() {
        return;
    }
    let mut s = args.to_string();
    // Flatten newlines (a kernel log line is single-line).
    if s.contains('\n') {
        let mut flat = alloc::string::String::with_capacity(s.len());
        for c in s.chars() {
            if c == '\n' {
                flat.push(' ');
            } else {
                flat.push(c);
            }
        }
        s = flat;
    }
    let sink_ptr = SINK.load(Ordering::Acquire);
    if sink_ptr.is_null() {
        return;
    }
    let sink: SinkFn = unsafe { core::mem::transmute::<*const u8, SinkFn>(sink_ptr) };
    sink(s.as_ptr(), s.len());
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    // These tests run in std mode only (the kernel build uses
    // `build-libs.sh`/rustc directly, not `cargo test`), so `std::sync::Mutex`
    // is available and `Send + Sync` (a shared `static` must be both).
    use super::*;
    use alloc::string::String;
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;

    static RECEIVED: AtomicBool = AtomicBool::new(false);
    static LAST: Mutex<Option<String>> = Mutex::new(None);

    extern "C" fn capture(ptr: *const u8, len: usize) {
        let bytes = unsafe { core::slice::from_raw_parts(ptr, len) };
        let s = core::str::from_utf8(bytes).unwrap().to_string();
        *LAST.lock().unwrap() = Some(s);
        RECEIVED.store(true, core::sync::atomic::Ordering::SeqCst);
    }

    #[test]
    fn log_delivers_when_installed() {
        unsafe {
            set_sink(capture as *const core::ffi::c_void);
        }
        RECEIVED.store(false, core::sync::atomic::Ordering::SeqCst);
        log(format_args!("hello {}", "kernel"));
        assert!(RECEIVED.load(core::sync::atomic::Ordering::SeqCst));
        assert_eq!(LAST.lock().unwrap().as_deref(), Some("hello kernel"));
        unsafe {
            set_sink(core::ptr::null_mut());
        }
    }

    #[test]
    fn log_flattens_newlines() {
        unsafe {
            set_sink(capture as *const core::ffi::c_void);
        }
        RECEIVED.store(false, core::sync::atomic::Ordering::SeqCst);
        log(format_args!("line1\nline2"));
        assert_eq!(LAST.lock().unwrap().as_deref(), Some("line1 line2"));
        unsafe {
            set_sink(core::ptr::null_mut());
        }
    }
}

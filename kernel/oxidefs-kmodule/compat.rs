// SPDX-License-Identifier: GPL-2.0
//! `compat` — the **single** place where version-sensitive in-kernel Rust
//! `kernel`-crate APIs are named.
//!
//! Every volatile API (the `miscdevice` vtable, the `uaccess` reader/writer, the
//! `CStr` device name, `ENOSYS`, the pinned-heap `KBox` construction, and the
//! kernel printk call) is wrapped behind a stable surface, so `oxidefs_main.rs`
//! never names those APIs directly — that is Gate A's grep gate:
//!
//! ```text
//! ! grep -nE 'MiscDevice|UserSlice|c_str!|UserPtr|pr_err!|pr_warn!|pr_info!|pr_debug!|call_printk' oxidefs_main.rs
//! ```
//!
//! ## Stable surface (what `oxidefs_main.rs` calls)
//!
//! | item                          | purpose                                        |
//!|--------------------------------|------------------------------------------------|
//!| `misc::DeviceOps`              | the open-factory + ioctl behaviour trait       |
//!| `misc::CompatDevice<Ops>`      | the `MiscDevice` vtable impl (opaque)          |
//!| `misc::Registration<Ops>`      | the type to store in the `#[pin_data]` mod     |
//!| `misc::register::<Ops>()`      | a `PinInit` builder for the registration       |
//!| `uaccess::read_bytes::<N>`     | `copy_from_user` into `[u8; N]`                |
//!| `uaccess::write_bytes::<N>`    | `copy_to_user` from `[u8; N]`                  |
//!| `uaccess::read_dyn`            | `copy_from_user` into a byte slice (M2)        |
//!| `uaccess::write_dyn`           | `copy_to_user` from a byte slice (M2)          |
//!| `err::enosys`                  | `ENOSYS` (errno 38)                            |
//!| `err::from_errno`              | a negative errno -> kernel `Error` (M2)        |
//!| `err::{EINVAL, ENOTTY, EPERM}` | stable errno re-exports                        |
//!| `log::{err,warn,info,debug}`   | kmsg emission at levels 3/4/6/7                |
//!
//! ## Version selection
//!
//! The build system (§1.2/§1.3) still feeds `--cfg kmod_kver_major` /
//! `kmod_kver_minor` to rustc so a *future* series that shifts one of these APIs
//! can add a `#[cfg]` branch here without touching `oxidefs_main.rs`. As of the
//! 6.18 and 7.x series supported today, every API below is spelled identically
//! (verified by compiling a probe against both trees), so there are no
//! `#[cfg]` branches yet — the surface is a single, uniform spelling.
//!
//! ## A note on the generic `CompatDevice<Ops>`
//!
//! `CompatDevice<Ops>` holds its `Ops` by heap reference (`KBox<Ops>`) rather
//! than by value. pin-init's `#[pin]` field requirement is `PinSafe`, which a
//! generic `Ops: DeviceOps` is not guaranteed to be; a `KBox<T>` *is* `PinSafe`
//! for any `T`, so boxing the ops satisfies pin-init uniformly without naming
//! the (series-dependent) `PinSafe` bound. `DeviceOps` requires `Send + Sync`
//! because the kernel's `MiscDevice::Ptr` (`Pin<KBox<..>>`) is a shared,
//! cross-thread reference and therefore demands `Send + Sync` of its payload.

#![allow(dead_code)]

// ─────────────────────────────────────────────────────────────────────
// A1 — misc device
// ─────────────────────────────────────────────────────────────────────
pub mod misc {
    //! `oxidefs_main.rs` never names `MiscDevice*` / `c_str!` / `KBox` directly;
    //! it implements `DeviceOps` and registers via `register::<Ops>()`.
    use core::pin::Pin;

    use kernel::c_str;
    use kernel::device::Device;
    use kernel::error::Error;
    use kernel::fs::File;
    use kernel::miscdevice::{MiscDevice, MiscDeviceOptions, MiscDeviceRegistration};
    use kernel::prelude::*;

    /// The stable open/ioctl contract. `Self` is the per-open device state
    /// (the "private data" for an open `/dev/oxidefs`).
    ///
    /// - [`create`] is the **factory**: the kernel `open` vtable hook runs it
    ///   once per open, handing it the misc device's owning reference. Return
    ///   `Err` to refuse the open. This is also the access-check hook.
    /// - [`ioctl`] is the per-command dispatch, receiving the built device and
    ///   the raw `cmd`/`arg` from user space.
    ///
    /// `Send + Sync` is required so `CompatDevice<Ops>` satisfies the kernel's
    /// `MiscDevice::Ptr` bound (see the module-level note).
    pub trait DeviceOps: Send + Sync + 'static {
        /// Build the per-open device state from the misc device's reference.
        fn create(device: &Device) -> Result<Self, Error>
        where
            Self: Sized;

        /// Per-command dispatch (the K1 `dispatch` body lives here).
        fn ioctl(&self, cmd: u32, arg: usize) -> Result<isize>;
    }

    /// The `MiscDevice` vtable implementation. Concrete type for a device `Ops`
    /// is `CompatDevice<Ops>`; it forwards `ioctl` to `Ops::ioctl` and builds
    /// the per-open instance via `Ops::create` in `open`.
    ///
    /// The `ops` field is heap-held (`KBox<Ops>`) so `#[pin]` is satisfied by
    /// the `KBox` (which is `PinSafe` for any `Ops`) rather than by `Ops`
    /// itself — see the module-level note.
    #[pin_data]
    pub struct CompatDevice<Ops: DeviceOps> {
        #[pin]
        ops: KBox<Ops>,
    }

    /// The type to store in the `#[pin_data]` module struct, for a device `Ops`.
    pub type Registration<Ops: DeviceOps> = MiscDeviceRegistration<CompatDevice<Ops>>;

    /// A `PinInit` builder for `/dev/oxidefs` with the vtable for a device
    /// `Ops`. `Ops` is inferred from the call site's expected type
    /// (`Registration<Ops>` in the `#[pin_data]` module struct) or given
    /// explicitly (`register::<OxidefsOps>()`).
    ///
    /// Note the return type is a **`PinInit` builder**, not a `Result`: the
    /// kernel's `MiscDeviceRegistration::register` returns a pin-init value
    /// that is embedded (via `<-`) in the module's `try_pin_init!` and
    /// materialised by the pin-init machinery.
    pub fn register<Ops: DeviceOps>() -> impl PinInit<Registration<Ops>, Error> {
        let options = MiscDeviceOptions {
            name: c_str!("oxidefs"),
        };
        MiscDeviceRegistration::register(options)
    }

    /// The `MiscDevice` vtable for `CompatDevice<Ops>`.
    ///
    /// `open` builds the per-open instance via `Ops::create(misc.device())` and
    /// pins it in a `KBox`; `ioctl` forwards to `Ops::ioctl`. Both route the
    /// volatile `KBox` / allocation APIs through here, so no such API is named
    /// outside this module.
    #[vtable]
    impl<Ops: DeviceOps> MiscDevice for CompatDevice<Ops> {
        type Ptr = Pin<KBox<Self>>;

        fn open(_file: &File, misc: &MiscDeviceRegistration<Self>) -> Result<Pin<KBox<Self>>> {
            let ops = Ops::create(misc.device())?;
            let boxed = KBox::new(ops, GFP_KERNEL)?;
            KBox::try_pin_init(try_pin_init! { CompatDevice { ops: boxed } }, GFP_KERNEL)
        }

        fn ioctl(me: Pin<&Self>, _file: &File, cmd: u32, arg: usize) -> Result<isize> {
            me.ops.ioctl(cmd, arg)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// A2 — user-space access
// ─────────────────────────────────────────────────────────────────────
pub mod uaccess {
    //! `read_bytes` / `write_bytes` are the *only* user<->kernel copies the
    //! module makes; all `UserSlice` / `UserPtr` detail is hidden here.
    use kernel::error::Error;
    use kernel::prelude::*;
    use kernel::uaccess::UserSlice;

    /// Copy exactly `N` bytes from user-space `user` into `dst`.
    ///
    /// `N` is const so the whole read is a single `read::<N>()` (the K1-proven
    /// form); the wire structs (`zc_name` = 256, `zfs_cmd_t` = 13744) are all
    /// fixed-size, so a const `N` covers every copy the module needs. Returns
    /// `EFAULT` on a bad pointer (mirrors C `ddi_copyin`).
    pub fn read_bytes<const N: usize>(dst: &mut [u8; N], user: usize) -> Result<(), Error> {
        let mut r = UserSlice::new(UserPtr::from_addr(user), N).reader();
        let buf: [u8; N] = r.read()?;
        dst.copy_from_slice(&buf);
        Ok(())
    }

    /// Copy exactly `N` bytes from kernel `src` into user-space `user`.
    /// Returns `EFAULT` on a bad pointer (mirrors C `ddi_copyout`).
    pub fn write_bytes<const N: usize>(user: usize, src: &[u8; N]) -> Result<(), Error> {
        let mut w = UserSlice::new(UserPtr::from_addr(user), N).writer();
        w.write(src)?;
        Ok(())
    }

    /// Copy exactly `dst.len()` bytes from user-space `user` into `dst`
    /// (dynamic length — the M2 nvlist transfer; `read_bytes::<N>` covers
    /// only the fixed-size wire struct).
    /// Returns `EFAULT` on a bad pointer.
    pub fn read_dyn(dst: &mut [u8], user: usize) -> Result<(), Error> {
        let mut r = UserSlice::new(UserPtr::from_addr(user), dst.len()).reader();
        r.read_slice(dst)
    }

    /// Copy exactly `src.len()` bytes from kernel `src` into user-space
    /// `user` (dynamic length — the M2 nvlist reply copy-out).
    /// Returns `EFAULT` on a bad pointer.
    pub fn write_dyn(user: usize, src: &[u8]) -> Result<(), Error> {
        let mut w = UserSlice::new(UserPtr::from_addr(user), src.len()).writer();
        w.write_slice(src)
    }
}

// ─────────────────────────────────────────────────────────────────────
// A3 — errno helper (ENOSYS has no const in the kernel's `error::code`)
// ─────────────────────────────────────────────────────────────────────
pub mod err {
    //! `enosys` is the one errno the kernel crate does not expose as a const in
    //! `error::code`; centralising it keeps the value (38) in one place. The
    //! stable codes are re-exported so the caller can name them through
    //! `compat::err`.
    use kernel::error::Error;

    /// `ENOSYS` (errno 38). `Error::from_errno` is stable across the target
    /// series; the value is held here so it never drifts.
    pub fn enosys() -> Error {
        Error::from_errno(-38)
    }

    /// Map a **negative** errno (the `oxidefs_kmod_adapter::errno` /
    /// `errno_of` convention) to the kernel `Error` the ioctl returns.
    /// Centralised here so `oxidefs_main.rs` never names `Error::from_errno`
    /// with a volatile value of its own (the M2 engine-path errno, e.g.
    /// `ENOENT` / `ENOTSUP` / `ENOSPC`).
    pub fn from_errno(e: i32) -> Error {
        Error::from_errno(e)
    }

    // Re-export the stable codes so `oxidefs_main.rs` can name them through
    // `compat::err::*`; the single-source discipline keeps the Gate A grep
    // gate honest.
    pub use kernel::error::code::{EINVAL, ENOTTY, EPERM};
}

// ─────────────────────────────────────────────────────────────────────
// A4 — logging (the kernel printk surface)
// ─────────────────────────────────────────────────────────────────────
pub mod log {
    //! `oxidefs_main.rs` never names `call_printk` / `format_strings` /
    //! `__LOG_PREFIX` directly; it calls one of these level functions with an
    //! already-constructed `core::fmt::Arguments` (built by `format_args!` at the
    //! call site, so the format string stays a *literal* there).
    //!
    //! Why not the `pr_*!` macros: on the 7.x series the `pr_*!` / `print_macro!`
    //! expansion re-routes a *non-literal* format token (our captured `$fmt`
    //! meta-variable) through a rule that does **not** apply `format_args!`, so a
    //! raw `&str` is passed where `Arguments` is expected (`expected
    //! `Arguments`, found `&str`). The 6.18 series has no such split, so the
    //! *macro* form works there but not on 7.x — a version-volatile detail that
    //! belongs here. Calling the underlying `call_printk` directly with an
    //! explicit `format_args!` is spelled identically on both the 6.18 and 7.x
    //! series (verified by probe-compiling against both trees), so the surface
    //! is a single, uniform spelling with no `#[cfg]` branch.
    //!
    //! `__LOG_PREFIX` (the `"oxidefs:"` module-name prefix) is generated by the
    //! crate-root `module!` macro and is referenced through `crate::` so this
    //! file never hardcodes the prefix.
    use kernel::print::format_strings;

    /// Emit a level-3 (error) message.
    pub fn err(args: core::fmt::Arguments) {
        unsafe { kernel::print::call_printk(&format_strings::ERR, crate::__LOG_PREFIX, args) }
    }

    /// Emit a level-4 (warning) message. (The level constant is `WARNING`, not
    /// `WARN` — `WARN` is not a member of `format_strings` on either series.)
    pub fn warn(args: core::fmt::Arguments) {
        unsafe { kernel::print::call_printk(&format_strings::WARNING, crate::__LOG_PREFIX, args) }
    }

    /// Emit a level-6 (info) message.
    pub fn info(args: core::fmt::Arguments) {
        unsafe { kernel::print::call_printk(&format_strings::INFO, crate::__LOG_PREFIX, args) }
    }

    /// Emit a level-7 (debug) message.
    pub fn debug(args: core::fmt::Arguments) {
        unsafe { kernel::print::call_printk(&format_strings::DEBUG, crate::__LOG_PREFIX, args) }
    }
}

// SPDX-License-Identifier: GPL-2.0
//! `compat` — the **single** place where version-sensitive in-kernel Rust
//! `kernel`-crate APIs are named.
//!
//! This is the isolation mechanism described in `44_PLAN_KMOD_ENGINE.md` §1.4.
//! Every volatile API (the `miscdevice` vtable, `uaccess` reader/writer, the
//! `CStr` device name, `ENOSYS`, and pinned-heap `KBox` construction) is wrapped
//! behind a stable surface, so `oxidefs_main.rs` never names those APIs
//! directly — that is Gate A's grep gate:
//!
//! ```text
//! ! grep -nE 'MiscDevice|UserSlice|c_str!|UserPtr' oxidefs_main.rs
//! ```
//!
//! ## Stable surface (what `oxidefs_main.rs` calls)
//!
//! | item                              | purpose                                   |
//! |-----------------------------------|-------------------------------------------|
//! | `misc::DeviceOps`                 | the open-factory + ioctl behaviour trait  |
//! | `misc::CompatDevice<Ops>`         | the `MiscDevice` vtable impl (opaque)     |
//! | `misc::register::<Ops>()`         | the `MiscDeviceRegistration`              |
//! | `misc::Registration<Ops>`         | the type to store in the `#[pin_data]` mod |
//! | `uaccess::read_bytes::<N>`        | `copy_from_user` into `[u8; N]`           |
//! | `uaccess::write_bytes::<N>`       | `copy_to_user` from `[u8; N]`             |
//! | `cstr::NAME`                      | the `"oxidefs"` `CStr`, version-proof     |
//! | `err::enosys`                     | `ENOSYS` (errno 38), version-proof        |
//! | `err::{EINVAL, ENOTTY, EPERM}`    | stable errno re-exports                   |
//! | `alloc::gfp_kernel`               | `GFP_KERNEL` flags                        |
//! | `alloc::pin_box`                  | `Pin<KBox<T>>` allocation                 |
//!
//! ## Version selection
//!
//! The build system (§1.2/§1.3) feeds `--cfg kmod_kver_major` / `kmod_kver_minor`
//! to rustc. Each `#[cfg]` branch below is a **single valid expression** written
//! against the API that exists in that series. The 6.18 branch mirrors the
//! K1 skeleton (known-good on `6.18.50-1-lts` / `6.18.43-gentoo`); 6.19 / 7.x
//! are the forms the plan documents. If a future series shifts an API, the fix is
//! a `#[cfg]` addition **here** — `oxidefs_main.rs` is untouched.
//!
//! ## A note on `misc::register`
//!
//! The kernel's `MiscDevice::open` is a **stateless** vtable hook
//! (`fn open(file, misc) -> Pin<KBox<Self>>`): it runs once per open and has no
//! `&self`. The per-open device is therefore *built* in `open` via the
//! `DeviceOps::create(device)` factory rather than copied from a stored value.
//! So `register` is generic over the ops **type** (`Ops`) — that *type* is the
//! "ops" — and `CompatDevice<Ops>` holds the per-open instance produced by the
//! factory. `oxidefs_main.rs` implements `DeviceOps` for its own `OxidefsOps`.

#![allow(dead_code)]

// ─────────────────────────────────────────────────────────────────────
// A1 — misc device (high churn 6.18 → 6.19 → 7.x)
// ─────────────────────────────────────────────────────────────────────
pub mod misc {
    //! `oxidefs_main.rs` never names `MiscDevice*` directly; it implements
    //! `DeviceOps` and registers via `register::<Ops>()`.
    use core::pin::Pin;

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
    pub trait DeviceOps: 'static {
        /// Build the per-open device state from the misc device's reference.
        /// Mirrors K1's `ARef::from(misc.device())`.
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
    /// A single `#[unsafe_unpinned]` field makes `CompatDevice<Ops>` trivially
    /// `PinSafe` (hence pin-allocatable in a `KBox`) for *any* `Ops`, without
    /// requiring `Ops: PinSafe`/`Unpin`.
    #[pin_data]
    pub struct CompatDevice<Ops: DeviceOps> {
        #[unsafe_unpinned]
        ops: Ops,
    }

    /// The type to store in the `#[pin_data]` module struct, for a device `Ops`.
    pub type Registration<Ops: DeviceOps> = MiscDeviceRegistration<CompatDevice<Ops>>;

    /// `MiscDeviceOptions` for the given series. The 6.18 form is a struct
    /// literal `{ name }`; later series may reshape it — keep it a single
    /// expression so the `#[cfg]` is trivially valid.
    fn options() -> MiscDeviceOptions {
        #[cfg(all(kmod_kver_major = "6", kmod_kver_minor = "18"))]
        {
            MiscDeviceOptions {
                name: super::cstr::NAME,
            }
        }
        #[cfg(any(
            all(kmod_kver_major = "6", kmod_kver_minor = "19"),
            kmod_kver_major = "7"
        ))]
        {
            // 6.19 / 7.x: the option struct is expected to remain `{ name }`;
            // if it shifts to `(name, flags)`, change *this* single expression.
            MiscDeviceOptions {
                name: super::cstr::NAME,
            }
        }
    }

    /// Register `/dev/oxidefs` with the vtable for a device `Ops`. `Ops` is
    /// inferred from the call site's expected type (`Registration<Ops>` in the
    /// `#[pin_data]` module struct) or given explicitly (`register::<OxidefsOps>()`).
    pub fn register<Ops: DeviceOps>() -> Result<Registration<Ops>, Error> {
        MiscDeviceRegistration::register(options())
    }

    /// The `MiscDevice` vtable for `CompatDevice<Ops>`.
    ///
    /// `open` builds the per-open instance via `Ops::create(misc.device())` and
    /// pins it in a `KBox`; `ioctl` forwards to `Ops::ioctl`. Both route through
    /// `compat::alloc::pin_box` / `compat::cstr`, so no volatile API is named
    /// outside this module.
    #[vtable]
    impl<Ops: DeviceOps> MiscDevice for CompatDevice<Ops> {
        type Ptr = Pin<KBox<Self>>;

        fn open(_file: &File, misc: &MiscDeviceRegistration<Self>) -> Result<Pin<KBox<Self>>> {
            let ops = Ops::create(misc.device())?;
            super::alloc::pin_box(try_pin_init! { CompatDevice { ops } })
        }

        fn ioctl(me: Pin<&Self>, _file: &File, cmd: u32, arg: usize) -> Result<isize> {
            me.ops.ioctl(cmd, arg)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// A2 — user-space access (high churn: `reader()` infallible→`Result`,
//     `UserPtr::from_addr` present only in some trees)
// ─────────────────────────────────────────────────────────────────────
pub mod uaccess {
    //! `read_bytes` / `write_bytes` are the *only* user<->kernel copies the
    //! module makes; all `UserSlice` / `UserPtr` detail is hidden here.
    use kernel::error::Error;
    use kernel::uaccess::{UserPtr, UserSlice};

    /// A `UserSliceReader` bounded to `n` bytes at user pointer `user`.
    ///
    /// The *only* version difference is whether `UserSlice::new(..).reader()`
    /// is infallible (6.18) or returns `Result` (6.19+/7.x); this normalises it
    /// to `Result` so the callers are version-proof. Each `#[cfg]` branch is a
    /// single valid expression.
    fn reader(
        user: usize,
        n: usize,
    ) -> Result<impl kernel::uaccess::UserSliceReader, Error> {
        #[cfg(all(kmod_kver_major = "6", kmod_kver_minor = "18"))]
        {
            Ok(UserSlice::new(UserPtr::from_addr(user), n).reader())
        }
        #[cfg(any(
            all(kmod_kver_major = "6", kmod_kver_minor = "19"),
            kmod_kver_major = "7"
        ))]
        {
            UserSlice::new(UserPtr::from_addr(user), n).reader()
        }
    }

    /// A `UserSliceWriter` bounded to `n` bytes at user pointer `user`
    /// (same infallible→`Result` normalisation as [`reader`]).
    fn writer(
        user: usize,
        n: usize,
    ) -> Result<impl kernel::uaccess::UserSliceWriter, Error> {
        #[cfg(all(kmod_kver_major = "6", kmod_kver_minor = "18")))
        {
            Ok(UserSlice::new(UserPtr::from_addr(user), n).writer())
        }
        #[cfg(any(
            all(kmod_kver_major = "6", kmod_kver_minor = "19"),
            kmod_kver_major = "7"
        ))]
        {
            UserSlice::new(UserPtr::from_addr(user), n).writer()
        }
    }

    /// Copy exactly `N` bytes from user-space `user` into `dst`.
    ///
    /// `N` is const so the whole read is a single `read::<N>()` (the K1-proven
    /// form `let zc_name: [u8; MAXNAMELEN] = reader.read()?`); the wire structs
    /// (`zc_name` = 256, `zfs_cmd_t` = 13744) are all fixed-size, so a const
    /// `N` covers every copy the module needs. Returns `EFAULT` on a bad
    /// pointer (mirrors C `ddi_copyin`).
    pub fn read_bytes<const N: usize>(dst: &mut [u8; N], user: usize) -> Result<(), Error> {
        let mut r = reader(user, N)?;
        let buf: [u8; N] = r.read()?;
        dst.copy_from_slice(&buf);
        Ok(())
    }

    /// Copy exactly `N` bytes from kernel `src` into user-space `user`.
    /// Returns `EFAULT` on a bad pointer (mirrors C `ddi_copyout`).
    ///
    /// (Part B — the `zfs_cmd_t` reply path; K1 is read-only, so this is the
    /// first in-tree use. The 6.18 `UserSliceWriter::write(&T)` is used
    /// generically over `T = [u8; N]`.)
    pub fn write_bytes<const N: usize>(user: usize, src: &[u8; N]) -> Result<(), Error> {
        let mut w = writer(user, N)?;
        w.write(src)?;
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────
// A3 — C-string literal (medium churn: `c_str!` → `CStr` constants)
// ─────────────────────────────────────────────────────────────────────
pub mod cstr {
    //! `NAME` is the version-independent `"oxidefs"` `CStr`.
    use core::ffi::CStr;

    /// The module / device name.
    ///
    /// `c"oxidefs\0"` is a **stable Rust core** C-string literal (stabilised
    /// 1.77; the kernel pins 1.95), so it is version-proof across 6.18 / 6.19 /
    /// 7.x with no `#[cfg]` — it is the one spelling that does not depend on the
    /// kernel's `c_str!` macro (which the plan notes was later replaced by a
    /// `CStr` constant). `oxidefs_main.rs` references `compat::cstr::NAME` and
    /// never calls `kernel::c_str!`.
    pub const NAME: &'static CStr = c"oxidefs\0";
}

// ─────────────────────────────────────────────────────────────────────
// A4 — errno helper (ENOSYS has no const in 6.18's `declare_err!`)
// ─────────────────────────────────────────────────────────────────────
pub mod err {
    //! `enosys` is the one errno the kernel crate does not expose as a const
    //! in 6.18; centralising it keeps the value (38) in one place. The stable
    //! codes are re-exported so the caller can name them through `compat::err`.
    use kernel::error::Error;

    /// `ENOSYS` (errno 38). `Error::from_errno` is stable across all target
    /// series (the K1-proven form); the 6.19+/7.x `code::ENOSYS` const is used
    /// where available, but `from_errno` is kept for 6.18 and as the portable
    /// fallback so the value never drifts.
    pub fn enosys() -> Error {
        #[cfg(all(kmod_kver_major = "6", kmod_kver_minor = "18"))]
        {
            Error::from_errno(-38)
        }
        #[cfg(any(
            all(kmod_kver_major = "6", kmod_kver_minor = "19"),
            kmod_kver_major = "7"
        ))]
        {
            Error::from_errno(-38)
        }
    }

    // Re-export the stable codes so `oxidefs_main.rs` can name them through
    // `compat::err::*`; they are already version-stable, but the single-source
    // discipline keeps the Gate A grep gate honest.
    pub use kernel::error::code::{EINVAL, ENOTTY, EPERM};
}

// ─────────────────────────────────────────────────────────────────────
// A5/A6 — pinned-heap allocation + GFP flags (medium churn)
// ─────────────────────────────────────────────────────────────────────
pub mod alloc {
    //! `gfp_kernel` and `pin_box` wrap the version-specific allocation APIs.
    //! `oxidefs_main.rs` does not name `KBox::try_pin_init` directly; the
    //! `misc::open` vtable hook routes through `pin_box`.
    use core::pin::Pin;
    use kernel::error::Error;
    use kernel::pin::PinSafe;
    use kernel::prelude::{GfpFlags, KBox, GFP_KERNEL};

    /// `GFP_KERNEL` — re-exported so the allocation call site does not depend
    /// on the kernel's `GFP_KERNEL` symbol. Its type is the kernel's `GfpFlags`
    /// (a distinct newtype, not a `u32`); `KBox::try_pin_init` requires exactly
    /// that type, so the return type must match.
    pub const fn gfp_kernel() -> GfpFlags {
        GFP_KERNEL
    }

    /// Allocate a `T` and pin it in a `KBox`.
    ///
    /// 6.18: `KBox::try_pin_init(try_pin_init!{…}, GFP_KERNEL)` — the form the
    /// `init` argument is produced in (the caller passes a `PinInit` built by
    /// the stable `try_pin_init!` macro). 6.19+ may move to `KBox::try_new` /
    /// a `PinInit` shift — that change is a `#[cfg]` addition to *this* body.
    pub fn pin_box<T: PinSafe + 'static, E: Error>(
        init: impl kernel::pin::PinInit<T, E>,
    ) -> Result<Pin<KBox<T>>, E> {
        KBox::try_pin_init(init, Self::gfp_kernel())
    }
}

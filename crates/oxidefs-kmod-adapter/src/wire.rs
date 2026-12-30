//! # wire — `zfs_cmd_t` + nvlist copy-in / copy-out (`44_PLAN_KMOD_ENGINE.md` §2.3)
//!
//! The `zfs_cmd_t` wire struct and the two nvlist transfers that travel with it.
//!
//! ## The layout
//!
//! The ioctl boundary carries the C `zfs_cmd_t` (OpenZFS
//! `include/sys/fs/zfs.h`; `_Static_assert(sizeof(zfs_cmd_t) ==
//! (MAXPATHLEN*3)+MAXNAMELEN+1200)` = 13848 bytes). [`oxidefs_core::cabi::ZfsCmd`]
//! is the `#[repr(C)]` Rust mirror of that struct — its size and offsets are
//! golden-tested in `oxidefs-core` (`zfs_cmd_size_matches_c_static_assert`,
//! `zfs_cmd_name_offset`, …). This module does **not** re-declare the layout:
//! it wraps that exact struct in a `#[repr(transparent)]` newtype
//! ([`ZfsCmdWire`]), so the adapter's wire type is *identical* to the C struct
//! by construction, and the `oxidefs-core` golden tests remain the single
//! source of truth for layout. The kernel module (`oxidefs-kmodule`) reads the
//! whole 13848 bytes out of user space via `compat::uaccess::read_bytes` and
//! hands the bytes to [`ZfsCmdWire::from_bytes`]; the same type is written back
//! via `compat::uaccess::write_bytes`.
//!
//! ## The two nvlist transfers
//!
//! `zfs_cmd_t` carries user-space **pointers** (`zc_nvlist_src` /
//! `zc_nvlist_dst`) rather than inline buffers: the caller allocates the buffer
//! and passes its address + size. The in-kernel path resolves those pointers
//! (via the C shim / `ddi_copyin`-equivalent); the host path reads/writes them
//! directly. This module owns the *translation* between those packed byte
//! buffers and the [`Nvlist`] object the dispatch layer consumes:
//!
//! | direction | entry point                     | what it does                                                            |
//! |-----------|---------------------------------|-------------------------------------------------------------------------|
//! | in        | [`ZfsCmdWire::src_nvlist`]      | read `zc_nvlist_src` (+ size), bounds-check, `Nvlist::unpack`            |
//! | out       | [`ZfsCmdWire::copy_out_nvlist`] | `Nvlist::pack`, bounds-check vs `zc_nvlist_dst_size`, write, set `zc_nvlist_dst_filled` |
//!
//! Both reject an insane `zc_nvlist_src_size` with
//! [`oxidefs_core::Error::InvalidArgument`] (mirroring C
//! `zfsdev_ioctl_common`'s `zfs_max_nvlist_src_size` cap, §2.3 step 2) and a
//! `zc_nvlist_dst_size` that is too small for the reply with
//! [`oxidefs_core::Error::NoSpaceLeft`] (the C path reports `ENOMEM`; the
//! table in [`crate::errno`] maps `NoSpaceLeft` → `-ENOSPC`, which is the
//! errno the K0 client already expects for a too-small reply buffer).
//!
//! ## no_std
//!
//! `no_std`-clean: the packed nvlist is `alloc`ated (a `Vec<u8>`), which is
//! the one heap this adapter is allowed to use; everything else is `core`.
//! The `std` build (host tests) exercises the same functions against the real
//! [`oxidefs_zfs::DslPool`] engine.

use oxidefs_core::cabi::ZfsCmd;
use oxidefs_core::{Error, OxideResult};
use oxidefs_nvpair::{BorrowedNvlist, BorrowedNvlistError, Nvlist, NvpairError};

/// A valid empty native nvlist (16 bytes: the 12-byte header — encoding 0,
/// endian little-endian (1), version 0, nvflag 0 — plus the 4-byte trailing
/// NUL pair terminator `nvp_size == 0`). Used for the "no input"
/// (`zc_nvlist_src_size == 0`) state of [`ZfsCmdWire::src_nvlist_view`] — a
/// `BorrowedNvlist` needs a 12-byte header *plus* the NUL pair to `parse`;
/// this static empty nvlist yields an empty view. (A `static` so it's
/// allocation-free — no per-call buffer.)
static EMPTY_NVLIST: [u8; 16] = [0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

#[cfg(feature = "no_std")]
use alloc::vec::Vec;

#[cfg(not(feature = "no_std"))]
use std::vec::Vec;

// ─────────────────────────────────────────────────────────────────────
// Wire constants
// ─────────────────────────────────────────────────────────────────────

/// `sizeof(zfs_cmd_t)` in bytes: `MAXPATHLEN*3 + MAXNAMELEN + 1200` with
/// `MAXPATHLEN == 4096` and `MAXNAMELEN == 256` (the C `_Static_assert` in
/// `include/sys/fs/zfs.h`, mirrored in `oxidefs-core`'s golden test).
///
/// This is the single size the in-kernel module must `read_bytes` /
/// `write_bytes` across the ioctl boundary.
pub const ZFS_CMD_T_SIZE: usize = 4096 * 3 + 256 + 1200; // 13848

/// The cap on `zc_nvlist_src_size` / the reply buffer the adapter will
/// accept (§2.3 step 2). The C `zfs_max_nvlist_src_size_os` is `1 MiB` on
/// Linux, but the G-5 ZPL data plane carries a **write payload** in the
/// input nvlist and a **read payload** in the reply nvlist, both of which
/// can be many MiB (the harness's `zz_scrub.bin` is 4 MiB). A 1 MiB cap
/// rejects any write ≥ ~1 MiB (kernel → `EINVAL` → the CLI surfaces it as
/// `NotFound`) and any read ≥ ~240 KiB (the reply overflows the 256 KiB
/// buffer the CLI declared) — both are G-5 data-plane regressions.
///
/// 16 MiB is generous (the engine's largest single-block write is 128 KiB;
/// the payload here is the *file* size the CLI hands over, not a block),
/// still bounded (a hostile `zfs_cmd_t` cannot drive an unbounded kernel
/// allocation), and the kernel allocates it from the module page-pool on
/// the kworker (process context, not fault context — legal).
pub const MAX_NVLIST_SRC_SIZE: usize = 1 << 24;

// ─────────────────────────────────────────────────────────────────────
// ZfsCmdWire — the adapter's view of `zfs_cmd_t`
// ─────────────────────────────────────────────────────────────────────

/// The `zfs_cmd_t` ioctl payload, wrapped in a `#[repr(transparent)]` newtype
/// over [`oxidefs_core::cabi::ZfsCmd`] so its in-memory layout is *identical*
/// to the C struct by construction.
///
/// Use the accessors below (`name`, `src_nvlist`, `copy_out_nvlist`, …)
/// rather than the raw fields: they carry the bounds checks and the
/// `Nvlist` translation that the bare struct does not.
#[repr(transparent)]
#[derive(Debug)]
pub struct ZfsCmdWire(ZfsCmd);

impl ZfsCmdWire {
    /// Construct a zeroed `zfs_cmd_t` with `zc_name` set to `name`
    /// (NUL-terminated). Panics if `name` is at least `MAXPATHLEN` bytes.
    ///
    /// This is the host-side builder used by the test harness; the in-kernel
    /// path instead builds the struct from user-space bytes via
    /// [`from_bytes`](Self::from_bytes).
    pub fn new(name: &str) -> Self {
        Self(ZfsCmd::new(name))
    }

    /// Wrap a borrowed (already-constructed) `zfs_cmd_t`. Used by the kernel
    /// module, which reads the whole struct from user space into a byte
    /// buffer and then transmutes it into this type.
    #[must_use]
    pub fn from_zfs_cmd(cmd: ZfsCmd) -> Self {
        Self(cmd)
    }

    /// Consume the wrapper and hand back the underlying `zfs_cmd_t` (for
    /// writing the whole struct back to user space via
    /// `compat::uaccess::write_bytes`).
    #[must_use]
    pub fn into_zfs_cmd(self) -> ZfsCmd {
        self.0
    }

    /// The whole struct viewed as an immutable byte slice — the exact
    /// 13744 bytes of the underlying `zfs_cmd_t` (`#[repr(transparent)]` over
    /// the `#[repr(C)]` `ZfsCmd`, so this is the same memory, no copy).
    ///
    /// This is the in-kernel copy-out surface: a `zfs_cmd_t` is larger than the
    /// kernel task stack budget, so the module keeps it heap-resident (a
    /// `Box<ZfsCmdWire>` built from a `Layout::new::<ZfsCmdWire>()` allocation)
    /// and copies it to user space through this slice via `uaccess::write_dyn`,
    /// instead of materialising a 13744-byte value on the stack.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        let start = core::ptr::addr_of!(self.0).cast::<u8>();
        unsafe { core::slice::from_raw_parts(start, core::mem::size_of::<ZfsCmd>()) }
    }

    /// The whole struct viewed as a mutable byte slice (see [`as_bytes`](Self::as_bytes)).
    ///
    /// This is the in-kernel copy-in surface: `uaccess::read_dyn` writes the
    /// user's `zfs_cmd_t` straight into the heap-resident `Box<ZfsCmdWire>`.
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        let start = core::ptr::addr_of_mut!(self.0).cast::<u8>();
        unsafe { core::slice::from_raw_parts_mut(start, core::mem::size_of::<ZfsCmd>()) }
    }

    // -- zc_name ----------------------------------------------------------

    /// `zc_name` as a UTF-8 string, truncated at the first NUL byte.
    ///
    /// `None` if the buffer is all-zero (the "empty name" state), or if the
    /// bytes up to the NUL are not valid UTF-8 (malformed caller — the
    /// dispatch layer maps this to `EINVAL`).
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        let bytes: &[u8] = unsafe {
            core::slice::from_raw_parts(self.0.zc_name.as_ptr().cast::<u8>(), self.0.zc_name.len())
        };
        let end = (0..bytes.len()).find(|&i| bytes[i] == 0)?;
        if end == 0 {
            return None;
        }
        core::str::from_utf8(&bytes[..end]).ok()
    }

    /// Set `zc_name` from a UTF-8 string (NUL-terminated). Panics if
    /// `name.len() + 1 > MAXPATHLEN`.
    pub fn set_name(&mut self, name: &str) {
        let bytes = name.as_bytes();
        let max = self.0.zc_name.len();
        assert!(
            bytes.len() < max,
            "zc_name too long: {} (max {})",
            bytes.len(),
            max - 1
        );
        let dest: &mut [u8] = unsafe {
            core::slice::from_raw_parts_mut(self.0.zc_name.as_mut_ptr().cast::<u8>(), max)
        };
        dest[..bytes.len()].copy_from_slice(bytes);
        dest[bytes.len()] = 0;
        for b in dest.iter_mut().skip(bytes.len() + 1) {
            *b = 0;
        }
    }

    // -- zc_nvlist_src (in) ----------------------------------------------

    /// Address of the packed source nvlist buffer in user space (the C
    /// `zc_nvlist_src` field, a user-space pointer).
    #[must_use]
    pub fn nvlist_src(&self) -> u64 {
        self.0.zc_nvlist_src
    }

    /// Size of the packed source nvlist buffer (the C `zc_nvlist_src_size`).
    #[must_use]
    pub fn nvlist_src_size(&self) -> u64 {
        self.0.zc_nvlist_src_size
    }

    /// Point the source nvlist at user-space buffer `ptr` of `size` bytes.
    ///
    /// Used by the kernel module (after the C shim has `ddi_copyin`'d the
    /// buffer into a kernel address) and by the host test harness (to point
    /// the wire struct at a `Vec` it owns).
    pub fn set_nvlist_src(&mut self, ptr: u64, size: u64) {
        self.0.zc_nvlist_src = ptr;
        self.0.zc_nvlist_src_size = size;
    }

    // -- zc_nvlist_dst (out) ---------------------------------------------

    /// Address of the packed destination nvlist buffer in user space.
    #[must_use]
    pub fn nvlist_dst(&self) -> u64 {
        self.0.zc_nvlist_dst
    }

    /// Point the destination nvlist at a buffer of `size` bytes at address
    /// `ptr`.
    ///
    /// Used by the kernel module (the caller allocates the reply buffer) and
    /// by the host test harness (a `Vec` the test owns).
    pub fn set_nvlist_dst(&mut self, ptr: u64, size: u64) {
        self.0.zc_nvlist_dst = ptr;
        self.0.zc_nvlist_dst_size = size;
    }

    /// Size of the packed destination nvlist buffer (updated by
    /// [`copy_out_nvlist`](Self::copy_out_nvlist) to the actual bytes written).
    #[must_use]
    pub fn nvlist_dst_size(&self) -> u64 {
        self.0.zc_nvlist_dst_size
    }

    /// `zc_nvlist_dst_filled`: `true` once [`copy_out_nvlist`](Self::copy_out_nvlist)
    /// has written a reply into the destination buffer.
    #[must_use]
    pub fn nvlist_dst_filled(&self) -> bool {
        self.0.zc_nvlist_dst_filled != 0
    }

    /// The 64-bit cookie (a zap cursor for iteration, or a status value for
    /// some commands).
    #[must_use]
    pub fn cookie(&self) -> u64 {
        self.0.zc_cookie
    }

    /// Set the cookie (e.g. the next zap cursor for a `_list_next` command).
    pub fn set_cookie(&mut self, cookie: u64) {
        self.0.zc_cookie = cookie;
    }

    /// `zc_objset_id` — the dataset object id the command resolved to (or the
    /// source object for send/receive).
    #[must_use]
    pub fn objset_id(&self) -> u64 {
        self.0.zc_obj
    }

    /// Set `zc_objset_id`.
    pub fn set_objset_id(&mut self, id: u64) {
        self.0.zc_obj = id;
    }

    // -- nvlist translation ------------------------------------------------

    /// Decode the packed source nvlist (`zc_nvlist_src` /
    /// `zc_nvlist_src_size`) into an [`Nvlist`].
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `zc_nvlist_src_size` exceeds
    ///   [`MAX_NVLIST_SRC_SIZE`], or `Nvlist::unpack` rejects the buffer.
    /// - [`Error::Io`] — the source pointer is not readable (host path).
    pub fn src_nvlist(&self) -> OxideResult<Nvlist> {
        let size = self.nvlist_src_size();
        if size == 0 {
            return Ok(Nvlist::new());
        }
        if size > MAX_NVLIST_SRC_SIZE as u64 {
            return Err(Error::InvalidArgument);
        }
        let bytes = read_user_bytes(self.nvlist_src(), size as usize)?;
        Nvlist::unpack(&bytes).map_err(|_e: NvpairError| Error::InvalidArgument)
    }

    /// Decode the packed source nvlist (`zc_nvlist_src` /
    /// `zc_nvlist_src_size`) into an **allocation-free** [`BorrowedNvlist`]
    /// (a view over the `zc_nvlist_src` buffer — no `Vec`, no `String`, no
    /// `GFP_KERNEL`).
    ///
    /// # The box-panic fix (2026-12-12, 13:25 bluescreen)
    ///
    /// The owned [`src_nvlist`](Self::src_nvlist) decodes the input nvlist
    /// into an owned `Nvlist` (a `String` per field) — a `GFP_KERNEL` alloc in
    /// the ioctl (fault/atomic) context, which is illegal and panics the
    /// kernel. `src_nvlist_view` returns a `BorrowedNvlist` (a view over the
    /// user buffer, allocation-free) instead. The `'a` lifetime ties the view
    /// to the `zc_nvlist_src` buffer (the user's ioctl argument, valid for the
    /// duration of the ioctl), so the view is safe to use within the handler
    /// and must be dropped before the buffer is released.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `zc_nvlist_src_size` exceeds
    ///   [`MAX_NVLIST_SRC_SIZE`], or the nvlist is malformed / unsupported.
    pub fn src_nvlist_view<'a>(&'a self) -> OxideResult<BorrowedNvlist<'a>> {
        let size = self.nvlist_src_size();
        if size == 0 {
            // An empty nvlist (no input) — a valid "no input" state. Use a
            // static empty nvlist (header + NUL pair) so the view is
            // allocation-free.
            return BorrowedNvlist::parse(&EMPTY_NVLIST).map_err(|_| Error::InvalidArgument);
        }
        if size > MAX_NVLIST_SRC_SIZE as u64 {
            return Err(Error::InvalidArgument);
        }
        // A view over the user buffer (no copy, no alloc). The buffer is the
        // user's `zc_nvlist_src`, valid for the duration of the ioctl.
        let buf = unsafe { core::slice::from_raw_parts(self.nvlist_src() as *const u8, size as usize) };
        BorrowedNvlist::parse(buf).map_err(|_e: BorrowedNvlistError| Error::InvalidArgument)
    }

    /// The raw packed source nvlist bytes (`zc_nvlist_src` /
    /// `zc_nvlist_src_size`) as a `&[u8]` (no copy, no alloc) — for the
    /// `PoolBackend` trait methods (`create_pool`/`open_pool`/`probe_pool`)
    /// that decode the vdev spec allocation-free via `BorrowedNvlist` (the
    /// box-panic fix). Returns an empty slice if `zc_nvlist_src_size == 0`.
    ///
    /// # Safety
    ///
    /// The buffer is the user's `zc_nvlist_src`, valid for the duration of
    /// the ioctl (the caller must not use the slice after the ioctl returns).
    #[must_use]
    pub fn nvlist_src_bytes(&self) -> &[u8] {
        let size = self.nvlist_src_size() as usize;
        if size == 0 {
            return &[];
        }
        let capped = size.min(MAX_NVLIST_SRC_SIZE);
        unsafe { core::slice::from_raw_parts(self.nvlist_src() as *const u8, capped) }
    }

    /// Encode `nv` as a packed nvlist into the destination buffer
    /// (`zc_nvlist_dst` / `zc_nvlist_dst_size`) and mark
    /// `zc_nvlist_dst_filled`. `zc_nvlist_dst_size` is updated to the actual
    /// number of bytes written.
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the packed nvlist does not fit in
    ///   `zc_nvlist_dst_size` (the caller must grow the buffer and retry; the
    ///   C path reports `ENOMEM`).
    /// - [`Error::Io`] — the destination pointer is not writable (host path).
    pub fn copy_out_nvlist(&mut self, nv: &Nvlist) -> OxideResult<()> {
        let packed = nv.pack();
        let cap = self.nvlist_dst_size() as usize;
        if packed.len() > cap {
            // Leave `zc_nvlist_dst_size` reporting the *need* so the caller
            // can size the next attempt (C behaviour on ENOMEM).
            self.0.zc_nvlist_dst_size = packed.len() as u64;
            self.0.zc_nvlist_dst_filled = 0;
            return Err(Error::NoSpaceLeft);
        }
        write_user_bytes(self.nvlist_dst(), &packed)?;
        self.0.zc_nvlist_dst_size = packed.len() as u64;
        self.0.zc_nvlist_dst_filled = 1;
        Ok(())
    }
}

// ─────────────────────────────────────────────────────────────────────
// Pointer resolution (host vs. kernel)
//
// In-kernel, `zc_nvlist_src` / `zc_nvlist_dst` are user-space addresses
// resolved by the C shim (the `ddi_copyin` / `ddi_copyout` equivalent); the
// adapter then receives plain byte slices through these two functions. In the
// host test harness the same two functions are called with kernel-side
// addresses (a `Box<[u8]>` the test built), which resolves identically — the
// `no_std` path and the `std` path therefore exercise the *same* code.
// ─────────────────────────────────────────────────────────────────────

/// Read `len` bytes from kernel-side address `ptr` into a fresh `Vec<u8>`.
///
/// The kernel build supplies the resolved bytes through this same entry point
/// (the C shim `ddi_copyin`s into a kernel buffer and the shim calls
/// `read_user_bytes` with a kernel pointer); the host path resolves the
/// pointer directly.
fn read_user_bytes(ptr: u64, len: usize) -> OxideResult<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let src = unsafe { core::slice::from_raw_parts(ptr as *const u8, len) };
    Ok(src.to_vec())
}

/// Write `bytes` to kernel-side address `ptr`.
fn write_user_bytes(ptr: u64, bytes: &[u8]) -> OxideResult<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let dst = unsafe { core::slice::from_raw_parts_mut(ptr as *mut u8, bytes.len()) };
    dst.copy_from_slice(bytes);
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// Compile-time layout guard
//
// The whole point of this module is that `ZfsCmdWire` is layout-identical to
// the C `zfs_cmd_t`. If `oxidefs_core::cabi::ZfsCmd` ever drifts (a field
// added, reordered, or re-typed), this assertion fails at compile time — the
// same guard the K1 golden test (`zfs_cmd_size_matches_c_static_assert`)
// asserts for the raw struct, duplicated here so the *adapter* is the one that
// breaks loudly rather than the module silently misreading `zc_name`.
// ─────────────────────────────────────────────────────────────────────
const _ZFS_CMD_T_SIZE_ASSERT: () = {
    // `core::mem::size_of` is a const fn; the message uses `#[track_caller]`
    // only in non-const contexts, so a bare comparison is the const-safe form.
    const _CHECK: bool = core::mem::size_of::<ZfsCmdWire>() == ZFS_CMD_T_SIZE;
    assert!(_CHECK);
};

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a packed nvlist with the given (string → u64) and (string →
    /// string) pairs. Test helper only.
    fn pack(pairs: &[(&str, u64)], strings: &[(&str, &str)]) -> Vec<u8> {
        let mut nv = Nvlist::new();
        for (k, v) in pairs {
            nv.set_u64(k, *v);
        }
        for (k, v) in strings {
            nv.set_string(k, v);
        }
        nv.pack()
    }

    #[test]
    fn layout_is_c_static_assert_size() {
        assert_eq!(core::mem::size_of::<ZfsCmdWire>(), 4096 * 3 + 256 + 1200);
    }

    #[test]
    fn name_round_trip() {
        let mut cmd = ZfsCmdWire::new("tank");
        assert_eq!(cmd.name(), Some("tank"));
        cmd.set_name("tank/data");
        assert_eq!(cmd.name(), Some("tank/data"));
    }

    #[test]
    fn name_empty_buffer_is_none() {
        // A zeroed `zc_name` is the "no name" state (C leaves it empty when
        // the command does not carry a dataset name).
        let cmd = ZfsCmdWire::new("");
        assert_eq!(cmd.name(), None);
    }

    #[test]
    fn src_nvlist_round_trip() {
        let bytes = pack(&[("capacity", 4096), ("txg", 2333)], &[("name", "tank")]);

        // `bytes` stays alive for the test's lifetime; the wire struct points
        // at the packed data itself (not the `Vec` header — the in-kernel path
        // points at the shim's `ddi_copyin`'d buffer, which is the data).
        let ptr = bytes.as_ptr() as u64;
        let len = bytes.len() as u64;

        let mut cmd = ZfsCmdWire::new("tank");
        cmd.0.zc_nvlist_src = ptr;
        cmd.0.zc_nvlist_src_size = len;

        let nv = cmd.src_nvlist().expect("unpack should succeed");
        assert_eq!(nv.get_u64("capacity"), Some(4096));
        assert_eq!(nv.get_u64("txg"), Some(2333));
        assert_eq!(nv.get_string("name"), Some("tank"));
    }

    #[test]
    fn src_nvlist_rejects_oversized() {
        let mut cmd = ZfsCmdWire::new("tank");
        cmd.0.zc_nvlist_src = 0; // pointer irrelevant — the size check fires first
        cmd.0.zc_nvlist_src_size = (MAX_NVLIST_SRC_SIZE as u64) + 1;
        assert!(matches!(cmd.src_nvlist(), Err(Error::InvalidArgument)));
    }

    #[test]
    fn copy_out_nvlist_writes_and_sets_filled() {
        let bytes = pack(&[("reply", 1)], &[("status", "ok")]);

        // Backing buffer for the destination (host path).
        let cap = bytes.len() + 64;
        let mut buf = vec![0u8; cap];
        let ptr = buf.as_mut_ptr() as u64;

        let mut cmd = ZfsCmdWire::new("");
        cmd.0.zc_nvlist_dst = ptr;
        cmd.0.zc_nvlist_dst_size = cap as u64;

        let mut reply = Nvlist::new();
        reply.set_u64("reply", 1);
        reply.set_string("status", "ok");

        cmd.copy_out_nvlist(&reply).expect("copy-out should fit");
        assert!(cmd.nvlist_dst_filled());
        assert_eq!(cmd.nvlist_dst_size(), reply.pack().len() as u64);

        // The destination buffer now holds the packed bytes — read them back
        // through the same `read_user_bytes` path the in-kernel shim uses.
        let n = cmd.nvlist_dst_size() as usize;
        let got = read_user_bytes(cmd.nvlist_dst(), n).expect("read back");
        let unpacked = Nvlist::unpack(&got).expect("repack should unpack");
        assert_eq!(unpacked.get_u64("reply"), Some(1));
        assert_eq!(unpacked.get_string("status"), Some("ok"));
    }

    #[test]
    fn copy_out_nvlist_rejects_small_destination() {
        let mut buf = vec![0u8; 8]; // smaller than any non-trivial nvlist
        let ptr = buf.as_mut_ptr() as u64;

        let mut cmd = ZfsCmdWire::new("");
        cmd.0.zc_nvlist_dst = ptr;
        cmd.0.zc_nvlist_dst_size = 8;

        let mut reply = Nvlist::new();
        reply.set_u64("k", 1);
        reply.set_string("s", "value");

        let err = cmd.copy_out_nvlist(&reply).expect_err("should not fit");
        assert!(matches!(err, Error::NoSpaceLeft));
        assert!(!cmd.nvlist_dst_filled());
        // C behaviour: on ENOMEM the dst size field is updated to the *need*
        // so the caller can grow the buffer and retry.
        assert!(cmd.nvlist_dst_size() >= reply.pack().len() as u64);
    }

    #[test]
    fn cookie_and_objset_id_round_trip() {
        let mut cmd = ZfsCmdWire::new("tank");
        cmd.set_cookie(0xdead_beef_cafe);
        cmd.set_objset_id(42);
        assert_eq!(cmd.cookie(), 0xdead_beef_cafe);
        assert_eq!(cmd.objset_id(), 42);
    }

    #[test]
    fn from_and_into_zfs_cmd_preserve_fields() {
        let mut zfs_cmd = ZfsCmd::new("roundtrip");
        zfs_cmd.zc_cookie = 7;
        let wire = ZfsCmdWire::from_zfs_cmd(zfs_cmd);
        assert_eq!(wire.name(), Some("roundtrip"));
        assert_eq!(wire.cookie(), 7);
        let back = wire.into_zfs_cmd();
        assert_eq!(back.zc_cookie, 7);
    }
}

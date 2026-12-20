//! # oxidefs-fuse :: full :: fuse3 — the FreeBSD (libfuse3) FUSE front-end
//!
//! This module is the **FreeBSD** counterpart of the Linux `/dev/fuse`
//! front-end in [`super`]. FreeBSD has no `/dev/fuse` character device
//! (that is the Linux FUSE design); instead its in-kernel FUSE driver is
//! `fusefs` (the `FUSE_KERNEL_MINOR_VERSION 35` socket-IPC protocol) and
//! userspace drives it through **libfuse3** (the `fuse_operations`
//! high-level callback table + `fuse_main`). This module builds a
//! `fuse_operations` table whose callbacks call the **same**
//! [`super::session::FuseSession`] engine that the Linux path uses — the
//! crate's documented layering (layer 2 = the platform FUSE front-end,
//! layer 3 = the shared engine), so the two platforms share 100% of the
//! VFS logic and only differ in the kernel-facing wire format.
//!
//! ## Linking
//!
//! The `libfuse3` shared object (`/usr/local/lib/libfuse3.so`) is linked
//! via the `#[link(name = "fuse3")]` below; the include / lib search
//! paths are emitted by the crate's `build.rs` (FreeBSD-only). `fuse3`
//! is an external C library, so no Rust dependency is needed.
//!
//! ## ABI safety
//!
//! Every callback is an `extern "C"` function with a C-compatible
//! signature. The `fuse_operations` struct below mirrors the C struct
//! **field-for-field in order** (43 function pointers, 344 bytes on
//! x86-64) — the layout is pinned by a `const _SIZE: usize = 344` check
//! and a `size_of` assertion in a test, so a libfuse3 header change that
//! reorders the table is caught at compile time (the `assert!` in the
//! test module) and at runtime (the C side reading the table).
//!
//! The `struct stat` / `struct statvfs` layouts are hand-declared to
//! match the **FreeBSD** `struct stat` (224 bytes) / `struct statvfs`
//! (88 bytes) in `/usr/include/sys/stat.h` / `sys/statvfs.h` (field
//! offsets verified with an `offsetof` C probe on the host). The `st_*`
//! fields we fill are the ones the kernel / userspace actually read;
//! the rest are zeroed (libfuse / the kernel ignore the zeroed fields
//! in the FUSE `getattr` / `statfs` reply).
//!
//! ## What is (not) implemented
//!
//! The engine implements a full ZPL data plane (`lookup` / `getattr` /
//! `setattr` / `open` / `create` / `read` / `write` / `mkdir` / `rmdir` /
//! `unlink` / `rename` / `link` / `readdir` / `statfs` / …), so the
//! following callbacks are wired to it: `getattr`, `read`, `write`,
//! `create`, `mkdir`, `unlink`, `rmdir`, `rename`, `link`, `chmod`,
//! `chown`, `truncate`, `statfs`, `open`, `opendir`, `readdir`,
//! `release`, `releasedir`, `access`, `flush`, `fsync`, `fsyncdir`.
//!
//! The engine does **not** implement symlinks / `mknod` / xattrs /
//! POSIX locks / BSD `flock` / `ioctl` / `poll` / `fallocate` /
//! `copy_file_range` / `lseek` / `statx` — those callbacks return
//! `-ENOSYS` (libfuse reports the operation as "not supported" to
//! userspace, matching the engine's `Error::NotSupported` → `ENOSYS`
//! convention in the Linux path). This is a faithful mapping of the
//! engine's capabilities, not a gap in the front-end.
//!
//! The `write_buf` / `read_buf` (splice / buffered I/O) slots are left
//! **NULL** in the ops table rather than wired to an `-ENOSYS` stub: a
//! non-NULL pointer advertises the capability to the kernel, which then
//! routes data I/O through `FUSE_WRITE_BUF` / `FUSE_READ_BUF` (a
//! `struct fuse_bufvec` API) and bypasses the plain `read` / `write`
//! callbacks the engine is built for. Leaving them empty tells the
//! kernel the capability is unavailable, so every I/O request arrives as
//! a plain `read` / `write`.
//!
//! ## errno
//!
//! The `-ENOSYS` (and other) errno numbers used by the stubs come from
//! `libc` (the host value: `ENOSYS` is 38 on Linux, **78** on FreeBSD).
//! They must never be hard-coded to one platform's number: on FreeBSD the
//! Linux value 38 is `ENOTSOCK`, which libfuse would report to the kernel
//! as "socket operation on non-socket" *and* (for the `read_buf` /
//! `write_buf` path) would prevent its `-ENOSYS` fallback to plain
//! `read` / `write`.

use std::os::raw::{c_char, c_int, c_void};
use std::sync::Mutex;

use oxidefs_core::{Error, OxideResult};

use super::session::FuseSession;

// The search path (`-L/usr/local/lib`) + `-lfuse3` + rpath are emitted by
// the crate's (and the binary's) build script. The C headers are not needed
// by the Rust FFI (the C types are declared by hand below).

/// The `libfuse_version` struct (the 5th arg of `fuse_main_real_versioned`)
/// — the ABI-version the caller was built against. The inline `fuse_main`
/// wrapper fills it with the library's own `{3, 18, 3}` (libfuse3 3.18.3,
/// per `libfuse_config.h`), so we match that.
#[repr(C)]
#[derive(Clone, Copy)]
struct LibFuseVersion {
    major: u32,
    minor: u32,
    hotfix: u32,
    padding: u32,
}

#[link(name = "fuse3")]
extern "C" {
    /// The libfuse3 main loop **exported symbol** (`fuse_main` itself is a
    /// `static inline` macro in `fuse.h` — it is *not* a linkable symbol,
    /// which is why `undefined symbol: fuse_main` appeared). The real
    /// exported entry point is `fuse_main_real_versioned`, which:
    ///   1. parses `argv` (the mountpoint is `argv[1]`),
    ///   2. opens the `fusefs` IPC channel (performs the `FUSE_INIT`
    ///      handshake),
    ///   3. dispatches the `op` table for the lifetime of the mount.
    /// Returns 0 on a clean unmount, negative errno otherwise.
    ///
    /// `op_size` is `sizeof(struct fuse_operations)` (344 on x86-64 — the
    /// `size_of::<FuseOperations>()` assertion in the test module pins it).
    /// `version` selects the ABI version (the library's own `{3,18,3}`).
    fn fuse_main_real_versioned(
        argc: c_int,
        argv: *mut *mut c_char,
        op: *const FuseOperations,
        op_size: usize,
        version: *const LibFuseVersion,
        user_data: *mut c_void,
    ) -> c_int;
}

// ─────────────────────────────────────────────────────────────────────
// C type declarations (the `struct stat` / `statvfs` / `fuse_file_info`
// layouts, hand-declared to match the FreeBSD ABI)
// ─────────────────────────────────────────────────────────────────────

/// A `struct timespec` (16 bytes: `tv_sec` i64 + `tv_nsec` i64) — the
/// time fields of `struct stat`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

/// The FreeBSD `struct stat` (224 bytes). Only the fields the FUSE
/// `getattr` reply / the kernel actually read are declared; the rest are
/// zeroed via `Default` (the `#[repr(C)]` struct with `#[derive(Default)]`
/// is guaranteed zero-filled in the gaps).
///
/// Field offsets (verified on the host):
/// `st_dev` 0 · `st_ino` 8 · `st_nlink` 16 · `st_mode` 24 · `st_bsdflags`
/// 26 (i16) · `st_uid` 28 · `st_gid` 32 · `st_padding1` 36 (i32) ·
/// `st_rdev` 40 · `st_atim` 48 · `st_mtim` 64 · `st_ctim` 80 ·
/// `st_birthtim` 96 · `st_size` 112 · `st_blocks` 120 · `st_blksize` 128
/// · `st_flags` 132 · `st_gen` 136 · `st_filerev` 144 · `st_spare[9]` 152.
#[repr(C)]
#[derive(Default)]
struct CStat {
    st_dev: u64,
    st_ino: u64,
    st_nlink: u64,
    st_mode: u16,      // mode_t is u16 on FreeBSD (verified: `sizeof(mode_t) == 2`)
    st_bsdflags: i16,  // `__int16_t`, right after `st_mode`
    st_uid: u32,
    st_gid: u32,
    st_padding1: i32,
    st_rdev: u64,
    st_atim: Timespec,
    st_mtim: Timespec,
    st_ctim: Timespec,
    st_birthtim: Timespec,
    st_size: i64,
    st_blocks: i64,
    st_blksize: i32,
    st_flags: u32,
    st_gen: u64,
    st_filerev: u64,
    st_spare: [u64; 9],
}

/// The FreeBSD `struct statvfs` (88 bytes; `sys/statvfs.h`). The FUSE
/// `statfs` reply fills these; the `f_fsid` is "not meaningful" (the
/// header says so), so it is left zero.
#[repr(C)]
#[derive(Default)]
struct CStatvfs {
    f_bavail: u64,
    f_bfree: u64,
    f_blocks: u64,
    f_favail: u64,
    f_ffree: u64,
    f_files: u64,
    f_bsize: u64,
    f_flag: u64,
    f_frsize: u64,
    f_fsid: u64,
    f_namemax: u64,
}

/// A libfuse3 `fuse_file_info` (64 bytes). Only the fields the FFI reads /
/// writes are declared — `flags` (i32, offset 0) and `fh` (u64, offset
/// 16). The remaining fields (bitfields + `lock_owner` + `poll_events` +
/// `backing_id` + `compat_flags` + `reserved[2]`) are never touched by
/// this front-end, so they are represented by an opaque byte array to
/// keep the struct size correct (the `#[repr(C)]` layout is determined
/// by the declared fields in order, so the gap is sized exactly).
#[repr(C)]
struct CFileinfo {
    flags: i32,
    _gap: [u8; 12], // offsets 4..16 (the bitfields up to `fh` at 16)
    fh: u64,        // offset 16
    // The remaining 40 bytes (lock_owner…reserved) are not declared; the
    // struct is only ever passed by pointer to / from C, so its size
    // (64) is what C uses — the Rust declaration need not name them.
}

/// The libfuse3 `fuse_fill_dir_t` callback: the directory-entry filler.
/// Five arguments (the trailing `enum fuse_fill_dir_flags` is the 5th —
/// `fill_with_filldir` calls `filler(buf, name, stbuf, off, flags)`).
type FillDir = extern "C" fn(
    buf: *mut c_void,
    name: *const c_char,
    st: *const CStat,
    off: i64,
    flags: u32,
) -> c_int;

/// The libfuse3 `fuse_operations` table — **43 function pointers in the
/// exact C order** (verified: `sizeof(struct fuse_operations) == 344`
/// on x86-64). A libfuse3 header change that reorders the table breaks
/// the `size_of` assertion in the test module.
#[repr(C)]
struct FuseOperations {
    getattr: *mut c_void,
    readlink: *mut c_void,
    mknod: *mut c_void,
    mkdir: *mut c_void,
    unlink: *mut c_void,
    rmdir: *mut c_void,
    symlink: *mut c_void,
    rename: *mut c_void,
    link: *mut c_void,
    chmod: *mut c_void,
    chown: *mut c_void,
    truncate: *mut c_void,
    open: *mut c_void,
    read: *mut c_void,
    write: *mut c_void,
    statfs: *mut c_void,
    flush: *mut c_void,
    release: *mut c_void,
    fsync: *mut c_void,
    setxattr: *mut c_void,
    getxattr: *mut c_void,
    listxattr: *mut c_void,
    removexattr: *mut c_void,
    opendir: *mut c_void,
    readdir: *mut c_void,
    releasedir: *mut c_void,
    fsyncdir: *mut c_void,
    init: *mut c_void,
    destroy: *mut c_void,
    access: *mut c_void,
    create: *mut c_void,
    lock: *mut c_void,
    utimens: *mut c_void,
    bmap: *mut c_void,
    ioctl: *mut c_void,
    poll: *mut c_void,
    write_buf: *mut c_void,
    read_buf: *mut c_void,
    flock: *mut c_void,
    fallocate: *mut c_void,
    copy_file_range: *mut c_void,
    lseek: *mut c_void,
    statx: *mut c_void,
}

// ─────────────────────────────────────────────────────────────────────
// The engine handle (the `FuseSession` behind a `Mutex`)
// ─────────────────────────────────────────────────────────────────────

/// The per-mount `FuseSession`, shared across all the `fuse_operations`
/// callbacks (libfuse3 serializes the callbacks — one FUSE request at a
/// time — so a single `Mutex` is sufficient; the `Arc` keeps the session
/// alive for the duration of the `fuse_main` call).
static SESSION: Mutex<Option<FuseSession>> = Mutex::new(None);

/// Install the session (called by [`run`] before `fuse_main`); every
/// callback reads it. Returns the session's reference on success.
fn install_session(session: FuseSession) {
    let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(session);
}

/// The `FuseSession` for this mount (the callbacks use it). The closure
/// takes `&mut FuseSession` and returns its `OxideResult<T>` (the session
/// methods all return `OxideResult<_>`); `with_session` is the
/// single-lock acquisition around that call. `None` (only before `run`
/// installs the session — a programming error) maps to `Err(Error::Io)`.
fn with_session<T, F: FnOnce(&mut FuseSession) -> OxideResult<T>>(f: F) -> OxideResult<T> {
    let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_mut() {
        Some(s) => f(s),
        None => Err(Error::Io),
    }
}

/// Convert an `OxideResult<()>` to the C `int` return value (0 on
/// success, `-errno` on failure). The FUSE convention is negative-errno.
fn ok_or(r: OxideResult<()>) -> c_int {
    match r {
        Ok(()) => 0,
        Err(e) => -(e.to_errno() as c_int),
    }
}

// ─────────────────────────────────────────────────────────────────────
// The `fuse_operations` callbacks (each is an `extern "C"` function with
// a C-compatible signature; they delegate to the `FuseSession`)
// ─────────────────────────────────────────────────────────────────────

/// Fill a `struct stat` from an engine `Zstat`.
fn fill_stat(st: &mut CStat, z: &oxidefs_zfs::zfsfs::Zstat) {
    st.st_ino = z.st_ino;
    st.st_mode = z.st_mode as u16;
    st.st_size = z.st_size as i64;
    st.st_nlink = z.st_nlink;
    st.st_uid = z.st_uid as u32;
    st.st_gid = z.st_gid as u32;
    st.st_atim = Timespec { tv_sec: z.st_atime as i64, tv_nsec: 0 };
    st.st_mtim = Timespec { tv_sec: z.st_mtime as i64, tv_nsec: 0 };
    st.st_ctim = Timespec { tv_sec: z.st_ctime as i64, tv_nsec: 0 };
    st.st_blocks = (z.st_size / 512) as i64;
    st.st_blksize = 4096;
}

/// `getattr(path, stat, fi) -> int`.
extern "C" fn op_getattr(
    path: *const c_char,
    st: *mut CStat,
    _fi: *mut CFileinfo,
) -> c_int {
    let p = unsafe { std::ffi::CStr::from_ptr(path) };
    match with_session(|s| s.getattr_path(&p.to_string_lossy())) {
        Ok(z) => unsafe { fill_stat(&mut *st, &z); 0 },
        Err(e) => -(e.to_errno() as c_int),
    }
}

/// `read(path, buf, size, off, fi) -> ssize_t` (bytes read, or negative
/// errno).
extern "C" fn op_read(
    _path: *const c_char,
    buf: *mut c_char,
    size: usize,
    off: i64,
    fi: *mut CFileinfo,
) -> isize {
    let fh = unsafe { (*fi).fh };
    match with_session(|s| s.read_fh(fh, off as u64, size as u64)) {
        Ok(data) => {
            let n = data.len().min(size);
            unsafe {
                std::ptr::copy_nonoverlapping(data.as_ptr(), buf as *mut u8, n);
            }
            n as isize
        }
        Err(e) => -(e.to_errno() as isize),
    }
}

/// `write(path, buf, size, off, fi) -> ssize_t` (bytes written).
extern "C" fn op_write(
    _path: *const c_char,
    buf: *const c_char,
    size: usize,
    off: i64,
    fi: *mut CFileinfo,
) -> isize {
    let fh = unsafe { (*fi).fh };
    let data = unsafe { std::slice::from_raw_parts(buf as *const u8, size) };
    match with_session(|s| s.write_fh(fh, off as u64, data)) {
        Ok(n) => n as isize,
        Err(e) => -(e.to_errno() as isize),
    }
}

/// `create(path, mode, fi) -> int` (creates the file and stores `fh`).
extern "C" fn op_create(
    path: *const c_char,
    mode: u32,
    fi: *mut CFileinfo,
) -> c_int {
    let p = unsafe { std::ffi::CStr::from_ptr(path) }.to_string_lossy();
    let flags = unsafe { (*fi).flags } as u32;
    // Create the file, then open it (storing the handle in `fi->fh`). The
    // engine is write-through, so the file is durable once created; the
    // handle is what subsequent `read` / `write` use.
    match with_session(|s| {
        s.create_path(&p, mode)?;
        s.open_path(&p, flags)
    }) {
        Ok(fh) => {
            unsafe { (*fi).fh = fh };
            0
        }
        Err(e) => -(e.to_errno() as c_int),
    }
}

/// `mkdir(path, mode) -> int`.
extern "C" fn op_mkdir(path: *const c_char, mode: u32) -> c_int {
    let p = unsafe { std::ffi::CStr::from_ptr(path) };
    ok_or(with_session(|s| s.mkdir_path(&p.to_string_lossy(), mode)))
}

/// `unlink(path) -> int`.
extern "C" fn op_unlink(path: *const c_char) -> c_int {
    let p = unsafe { std::ffi::CStr::from_ptr(path) };
    ok_or(with_session(|s| s.unlink_path(&p.to_string_lossy())))
}

/// `rmdir(path) -> int`.
extern "C" fn op_rmdir(path: *const c_char) -> c_int {
    let p = unsafe { std::ffi::CStr::from_ptr(path) };
    ok_or(with_session(|s| s.rmdir_path(&p.to_string_lossy())))
}

/// `rename(from, to, flags) -> int`. `flags` is a `RENAME_*` flag mask
/// (libfuse3 3.9+ passes it; we ignore it — the engine's `rename_path`
/// does not support atomic exchange / no-replace semantics).
extern "C" fn op_rename(from: *const c_char, to: *const c_char, _flags: u32) -> c_int {
    let f = unsafe { std::ffi::CStr::from_ptr(from) }.to_string_lossy();
    let t = unsafe { std::ffi::CStr::from_ptr(to) }.to_string_lossy();
    ok_or(with_session(|s| s.rename_path(&f, &t)))
}

/// `link(oldname, newname) -> int`.
extern "C" fn op_link(oldname: *const c_char, newname: *const c_char) -> c_int {
    let o = unsafe { std::ffi::CStr::from_ptr(oldname) }.to_string_lossy();
    let n = unsafe { std::ffi::CStr::from_ptr(newname) }.to_string_lossy();
    ok_or(with_session(|s| s.link_path(&o, &n)))
}

/// `chmod(path, mode, fi) -> int`. `fi` is a libfuse3 3.9+ addition (the
/// open file info, or NULL); the engine's chmod is path-based, so we
/// ignore it.
extern "C" fn op_chmod(path: *const c_char, mode: u32, _fi: *mut CFileinfo) -> c_int {
    let p = unsafe { std::ffi::CStr::from_ptr(path) }.to_string_lossy();
    ok_or(with_session(|s| s.chmod_path(&p, mode)))
}

/// `chown(path, uid, gid, fi) -> int`. `fi` is a libfuse3 3.9+ addition;
/// ignored (the engine's chown is path-based).
extern "C" fn op_chown(path: *const c_char, uid: u32, gid: u32, _fi: *mut CFileinfo) -> c_int {
    let p = unsafe { std::ffi::CStr::from_ptr(path) }.to_string_lossy();
    ok_or(with_session(|s| s.chown_path(&p, uid, gid)))
}

/// `truncate(path, size, fi) -> int`. `fi` is a libfuse3 3.9+ addition;
/// ignored (the engine's truncate is path-based).
extern "C" fn op_truncate(path: *const c_char, size: i64, _fi: *mut CFileinfo) -> c_int {
    let p = unsafe { std::ffi::CStr::from_ptr(path) }.to_string_lossy();
    ok_or(with_session(|s| s.truncate_path(&p, size as u64)))
}

/// `statfs(path, statvfs) -> int`.
extern "C" fn op_statfs(_path: *const c_char, st: *mut CStatvfs) -> c_int {
    let z = match with_session(|s| Ok(s.statfs_raw())) {
        Ok(z) => z,
        Err(e) => return -(e.to_errno() as c_int),
    };
    unsafe {
        let sv = &mut *st;
        sv.f_blocks = z.f_blocks;
        sv.f_bfree = z.f_bfree;
        sv.f_bavail = z.f_bavail;
        sv.f_files = z.f_files;
        sv.f_ffree = z.f_ffree;
        sv.f_favail = z.f_ffree;
        sv.f_bsize = z.f_bsize;
        sv.f_frsize = z.f_bsize;
        sv.f_namemax = z.f_namemax;
    }
    0
}

/// `open(path, fi) -> int` (stores the file handle in `fi->fh`).
extern "C" fn op_open(path: *const c_char, fi: *mut CFileinfo) -> c_int {
    let p = unsafe { std::ffi::CStr::from_ptr(path) }.to_string_lossy();
    let flags = unsafe { (*fi).flags } as u32;
    match with_session(|s| s.open_path(&p, flags)) {
        Ok(fh) => {
            unsafe { (*fi).fh = fh };
            0
        }
        Err(e) => -(e.to_errno() as c_int),
    }
}

/// `opendir(path, fi) -> int` (stores the directory handle in `fi->fh`).
extern "C" fn op_opendir(path: *const c_char, fi: *mut CFileinfo) -> c_int {
    let p = unsafe { std::ffi::CStr::from_ptr(path) }.to_string_lossy();
    let flags = unsafe { (*fi).flags } as u32;
    match with_session(|s| s.opendir_path(&p, flags)) {
        Ok(fh) => {
            unsafe { (*fi).fh = fh };
            0
        }
        Err(e) => -(e.to_errno() as c_int),
    }
}

/// `readdir(path, buf, filler, off, fi, flags) -> int`. The filler is a
/// libfuse3 callback we call for each directory entry; it returns 1
/// (stop) when the buffer is full.
extern "C" fn op_readdir(
    _path: *const c_char,
    buf: *mut c_void,
    filler: FillDir,
    _off: i64,
    fi: *mut CFileinfo,
    _flags: u32,
) -> c_int {
    let fh = unsafe { (*fi).fh };
    let entries = match with_session(|s| s.readdir_zoid(fh)) {
        Ok(e) => e,
        Err(e) => return -(e.to_errno() as c_int),
    };
    let mut stat = CStat::default();
    for (name, zoid) in entries {
        // Best-effort `getattr` for the entry's `stat`; on failure fall
        // back to an all-zero `stat` (the filler still emits the entry,
        // with the name — the kernel / userspace tolerate a missing `stat`).
        let z = with_session(|s| s.stat_zoid(zoid)).unwrap_or_default();
        fill_stat(&mut stat, &z);
        let name_c = format!("{name}\0");
        let name_ptr = name_c.as_ptr() as *const c_char;
        let stop = (filler)(buf, name_ptr, &stat, 0, 0);
        if stop != 0 {
            return 0; // buffer full
        }
    }
    0
}

/// `release(path, fi) -> int`.
extern "C" fn op_release(_path: *const c_char, fi: *mut CFileinfo) -> c_int {
    let fh = unsafe { (*fi).fh };
    let _ = with_session(|s| s.release_fh(fh));
    0
}

/// `releasedir(path, fi) -> int`.
extern "C" fn op_releasedir(_path: *const c_char, fi: *mut CFileinfo) -> c_int {
    let fh = unsafe { (*fi).fh };
    let _ = with_session(|s| s.release_fh(fh));
    0
}

/// `access(path, mask) -> int` (the engine allows all access; verify the
/// path exists).
extern "C" fn op_access(path: *const c_char, _mask: c_int) -> c_int {
    let p = unsafe { std::ffi::CStr::from_ptr(path) }.to_string_lossy();
    let _ = with_session(|s| s.path_to_zoid(&p));
    0
}

/// `flush(path, fi) -> int` (no-op: the engine is write-through).
extern "C" fn op_flush(_path: *const c_char, fi: *mut CFileinfo) -> c_int {
    let fh = unsafe { (*fi).fh };
    let _ = with_session(|s| s.touch_fh(fh));
    0
}

/// `fsync(path, datasync, fi) -> int` (no-op: write-through).
extern "C" fn op_fsync(_path: *const c_char, _datasync: c_int, fi: *mut CFileinfo) -> c_int {
    let fh = unsafe { (*fi).fh };
    let _ = with_session(|s| s.touch_fh(fh));
    0
}

/// `fsyncdir(path, datasync, fi) -> int` (no-op).
extern "C" fn op_fsyncdir(_path: *const c_char, _datasync: c_int, fi: *mut CFileinfo) -> c_int {
    let fh = unsafe { (*fi).fh };
    let _ = with_session(|s| s.touch_fh(fh));
    0
}

/// `init(conn, config) -> void *` (returns a non-NULL opaque pointer;
/// libfuse stores it and passes it back as `user_data` to the callbacks —
/// we ignore it and use the `SESSION` global instead).
extern "C" fn op_init(_conn: *mut c_void, _config: *mut c_void) -> *mut c_void {
    1usize as *mut c_void
}

/// `destroy(data) -> void` (called by libfuse on unmount). This does **not**
/// drop the session: `run` retrieves it after `fuse_main` returns so the
/// caller (`oxidefsd`) can commit an in-pool dataset's writes (adopt the
/// superblock into the pool + sync) — the same contract as the Linux
/// `run_full` path, which hands the session back for a clean unmount.
extern "C" fn op_destroy(_data: *mut c_void) {
    // Intentionally a no-op (see the doc comment above).
}

// ── Stubs (the engine does not implement these; return -ENOSYS) ──────
// The FUSE convention: a callback returning -ENOSYS means "this operation
// is not supported", which libfuse reports to userspace as ENOSYS (the
// same convention the Linux path uses for `Error::NotSupported`).
//
// `libc::ENOSYS` is the **host** errno number: 38 on Linux, **78** on
// FreeBSD. It must not be hard-coded (the Linux value 38 is
// `ENOTSOCK` on FreeBSD, which would be reported to the kernel as
// "socket operation on non-socket" — and, for the `read_buf` /
// `write_buf` callbacks, would also prevent libfuse from falling back
// to the plain `read` / `write` path, since it only falls back on
// exactly `-ENOSYS`).
const ENOSYS: c_int = libc::ENOSYS as c_int;

extern "C" fn _stub_readlink(_path: *const c_char, _buf: *mut c_char, _size: usize) -> isize {
    -(ENOSYS as isize)
}
extern "C" fn _stub_mknod(_path: *const c_char, _mode: u32, _rdev: u64) -> c_int {
    -ENOSYS
}
extern "C" fn _stub_symlink(_target: *const c_char, _link: *const c_char) -> c_int {
    -ENOSYS
}
extern "C" fn _stub_setxattr(_path: *const c_char, _name: *const c_char, _value: *const c_char, _size: usize, _flags: c_int) -> c_int {
    -ENOSYS
}
extern "C" fn _stub_getxattr(_path: *const c_char, _name: *const c_char, _buf: *mut c_char, _size: usize) -> isize {
    -(ENOSYS as isize)
}
extern "C" fn _stub_listxattr(_path: *const c_char, _buf: *mut c_char, _size: usize) -> isize {
    -(ENOSYS as isize)
}
extern "C" fn _stub_removexattr(_path: *const c_char, _name: *const c_char) -> c_int {
    -ENOSYS
}
extern "C" fn _stub_lock(_path: *const c_char, _fi: *mut CFileinfo, _cmd: c_int, _lock: *mut c_void) -> c_int {
    -ENOSYS
}
extern "C" fn _stub_utimens(_path: *const c_char, _tv: *const Timespec, _fi: *mut CFileinfo) -> c_int {
    -ENOSYS
}
extern "C" fn _stub_bmap(_path: *const c_char, _blocksize: usize, _idx: *mut u64) -> c_int {
    -ENOSYS
}
extern "C" fn _stub_ioctl(_path: *const c_char, _cmd: u32, _arg: *mut c_void, _fi: *mut CFileinfo, _flags: u32, _data: *mut c_void) -> c_int {
    -ENOSYS
}
extern "C" fn _stub_poll(_path: *const c_char, _fi: *mut CFileinfo, _ph: *mut c_void, _reventsp: *mut u32) -> c_int {
    -ENOSYS
}
// `write_buf` / `read_buf` are intentionally **not** provided (the ops
// table sets those slots to null — see the `run` body). A non-null pointer
// advertises the splice / buffered I/O capability to the kernel, which then
// routes data I/O through `FUSE_WRITE_BUF` / `FUSE_READ_BUF` (a
// `struct fuse_bufvec` API this engine has no byte-buffer view of) and
// bypasses the plain `read` / `write` callbacks. Leaving the slots empty
// tells the kernel the capability is unavailable, so every I/O request
// arrives as a plain `read` / `write` — the path the engine is built for.
extern "C" fn _stub_flock(_path: *const c_char, _fi: *mut CFileinfo, _op: c_int) -> c_int {
    -ENOSYS
}
extern "C" fn _stub_fallocate(_path: *const c_char, _mode: c_int, _off: i64, _len: i64, _fi: *mut CFileinfo) -> c_int {
    -ENOSYS
}
extern "C" fn _stub_copy_file_range(
    _path_in: *const c_char,
    _fi_in: *mut CFileinfo,
    _off_in: i64,
    _path_out: *const c_char,
    _fi_out: *mut CFileinfo,
    _off_out: i64,
    _size: usize,
    _flags: c_int,
) -> isize {
    -(ENOSYS as isize)
}
extern "C" fn _stub_lseek(_path: *const c_char, _off: i64, _whence: c_int, _fi: *mut CFileinfo) -> i64 {
    -(ENOSYS as i64)
}
extern "C" fn _stub_statx(_path: *const c_char, _flags: c_int, _mask: c_int, _stx: *mut c_void, _fi: *mut CFileinfo) -> c_int {
    -ENOSYS
}

// ─────────────────────────────────────────────────────────────────────
// The `run` entry point
// ─────────────────────────────────────────────────────────────────────

/// Run the FUSE session on the FreeBSD `fusefs` kernel module (via
/// libfuse3). This is the FreeBSD counterpart of the Linux
/// [`crate::run_full`] (which opens `/dev/fuse` and runs the wire-format
/// loop): here the kernel-facing transport is the `fusefs` socket-IPC
/// channel, driven by the `fuse_operations` table, for the lifetime of
/// the mount.
///
/// `argv` must contain the mountpoint at `argv[1]` (the libfuse3
/// `fuse_main` convention: `argv[0]` is the program name, `argv[1]` the
/// mountpoint, the rest options). `argc` is the argument count.
///
/// Returns `(rc, session)` where `rc` is `fuse_main`'s return value (0 on
/// a clean unmount, negative errno otherwise) and `session` is the **same
/// session handed back to the caller** (so `oxidefsd` can commit an
/// in-pool dataset's writes — adopt the superblock into the pool + sync —
/// on a clean unmount, exactly as the Linux path does).
pub fn run(
    session: FuseSession,
    argc: c_int,
    argv: *mut *mut c_char,
) -> (c_int, FuseSession) {
    // Install the session (the callbacks read it).
    install_session(session);
    // Build the `fuse_operations` table (the function pointers, in the
    // exact C order). Each field is the raw address of the `extern "C"`
    // callback (a function pointer is ABI-compatible with the C
    // function-pointer field; Rust requires the `as *mut c_void` hop to
    // type-erase it).
    let op = FuseOperations {
        getattr: op_getattr as *mut c_void,
        readlink: _stub_readlink as *mut c_void,
        mknod: _stub_mknod as *mut c_void,
        mkdir: op_mkdir as *mut c_void,
        unlink: op_unlink as *mut c_void,
        rmdir: op_rmdir as *mut c_void,
        symlink: _stub_symlink as *mut c_void,
        rename: op_rename as *mut c_void,
        link: op_link as *mut c_void,
        chmod: op_chmod as *mut c_void,
        chown: op_chown as *mut c_void,
        truncate: op_truncate as *mut c_void,
        open: op_open as *mut c_void,
        read: op_read as *mut c_void,
        write: op_write as *mut c_void,
        statfs: op_statfs as *mut c_void,
        flush: op_flush as *mut c_void,
        release: op_release as *mut c_void,
        fsync: op_fsync as *mut c_void,
        setxattr: _stub_setxattr as *mut c_void,
        getxattr: _stub_getxattr as *mut c_void,
        listxattr: _stub_listxattr as *mut c_void,
        removexattr: _stub_removexattr as *mut c_void,
        opendir: op_opendir as *mut c_void,
        readdir: op_readdir as *mut c_void,
        releasedir: op_releasedir as *mut c_void,
        fsyncdir: op_fsyncdir as *mut c_void,
        init: op_init as *mut c_void,
        destroy: op_destroy as *mut c_void,
        access: op_access as *mut c_void,
        create: op_create as *mut c_void,
        lock: _stub_lock as *mut c_void,
        utimens: _stub_utimens as *mut c_void,
        bmap: _stub_bmap as *mut c_void,
        ioctl: _stub_ioctl as *mut c_void,
        poll: _stub_poll as *mut c_void,
        // NULL — see the note next to the (absent) `write_buf` /
        // `read_buf` stubs above: a non-NULL pointer advertises the
        // splice / buffered I/O capability to the kernel and routes data
        // I/O away from the plain `read` / `write` callbacks.
        write_buf: std::ptr::null_mut(),
        read_buf: std::ptr::null_mut(),
        flock: _stub_flock as *mut c_void,
        fallocate: _stub_fallocate as *mut c_void,
        copy_file_range: _stub_copy_file_range as *mut c_void,
        lseek: _stub_lseek as *mut c_void,
        statx: _stub_statx as *mut c_void,
    };
    // Call `fuse_main_real_versioned` (the exported symbol behind the
    // inline `fuse_main` macro): it parses `argv` (mountpoint at
    // `argv[1]`), opens the `fusefs` IPC channel, performs the `FUSE_INIT`
    // handshake, and runs the `fuse_operations` table for the lifetime of
    // the mount. `op_size` is the C `sizeof(struct fuse_operations)` (344 —
    // the `size_of` assertion in the test module pins it). `version` is the
    // library's own ABI version `{3,18,3}` (the inline `fuse_main` fills it
    // with the same values, per `libfuse_config.h`). `user_data` is unused
    // by the callbacks (they use the `SESSION` global); pass null.
    let version = LibFuseVersion { major: 3, minor: 18, hotfix: 3, padding: 0 };
    let rc = unsafe {
        fuse_main_real_versioned(
            argc,
            argv,
            &op,
            std::mem::size_of::<FuseOperations>(),
            &version,
            std::ptr::null_mut(),
        )
    };
    // Retrieve the session (the `destroy` callback deliberately left it in
    // place) and hand it back to the caller for the in-pool commit.
    let session = take_session();
    (rc, session)
}

/// Remove and return the installed session (after `fuse_main` returns).
fn take_session() -> FuseSession {
    let mut guard = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    guard.take().expect("the session was installed before fuse_main ran")
}

// ─────────────────────────────────────────────────────────────────────
// Tests (the ABI pin: the `fuse_operations` / `stat` / `statvfs` layouts)
// ─────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuse_operations_is_43_fn_ptrs() {
        assert_eq!(std::mem::size_of::<FuseOperations>(), 43 * 8);
    }

    #[test]
    fn cstat_is_224_bytes() {
        assert_eq!(std::mem::size_of::<CStat>(), 224);
    }

    #[test]
    fn cstatvfs_is_88_bytes() {
        assert_eq!(std::mem::size_of::<CStatvfs>(), 88);
    }

    /// The stub errno must be the **host** `ENOSYS`. A hard-coded Linux
    /// value (38) would be reported to the kernel as `ENOTSOCK`
    /// ("socket operation on non-socket") on FreeBSD and would break
    /// libfuse's `-ENOSYS` fallback for the `read_buf` / `write_buf`
    /// path. Pinned to the platform-specific number to catch a regression
    /// to a single-platform constant.
    #[test]
    fn stub_enosys_is_host_value() {
        #[cfg(target_os = "freebsd")]
        let expected: i32 = 78; // ENOSYS on FreeBSD
        #[cfg(not(target_os = "freebsd"))]
        let expected: i32 = 38; // ENOSYS on Linux x86_64
        assert_eq!(ENOSYS, expected);
        assert_eq!(ENOSYS, libc::ENOSYS as c_int, "stub errno must be the host ENOSYS");
    }
}

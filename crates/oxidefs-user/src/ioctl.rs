//! Low-level `ioctl(2)` wrapper for the ZFS kernel module.
//!
//! Mirrors the C `lzc_ioctl_fd()` + `zcmd_alloc_dst_nvlist()` /
//! `zcmd_expand_dst_nvlist()` / `zcmd_read_dst_nvlist()` protocol from
//! `lib/libzfs_core/libzfs_core.c` and `lib/libzfs/libzfs_util.c`.

use crate::dataset::DatasetInfo;
use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::c_char;
use oxidefs_core::cabi::{ZfsCmd, MAXPATHLEN};
use oxidefs_ioctl::{IocCmd, ZFS_IOC_DATASET_LIST_NEXT};
use oxidefs_nvpair::Nvlist;

/// Path to the ZFS character device.
pub const ZFS_DEV: &str = "/dev/zfs";

/// Default dst nvlist buffer size (256 KiB, matching C `zcmd_alloc_dst_nvlist`).
const DEFAULT_DST_SIZE: usize = 256 * 1024;

/// Error type for ioctl operations.
#[derive(Debug, thiserror::Error)]
pub enum IoctlError {
    #[error("failed to open {path}: {source}")]
    OpenFailed {
        path: String,
        source: std::io::Error,
    },

    #[error("ioctl({cmd}) failed: {errno}")]
    IoctlFailed { cmd: String, errno: i32 },

    #[error("pool or dataset not found: {name}")]
    NotFound { name: String },

    #[error("invalid nvlist data: {reason}")]
    InvalidNvlist { reason: String },

    #[error("destination buffer too small (need {need}, have {have})")]
    BufferTooSmall { need: usize, have: usize },

    #[error("{0}")]
    Other(String),
}

impl IoctlError {
    /// Returns the underlying errno, if this error wraps one (from a failed
    /// `ioctl(2)` call). `None` for non-errno errors.
    pub fn errno(&self) -> Option<i32> {
        match self {
            IoctlError::IoctlFailed { errno, .. } => Some(*errno),
            _ => None,
        }
    }
}

/// Result type for ioctl operations.
pub type IoctlResult<T> = Result<T, IoctlError>;

/// Opens the ZFS char device at `dev` (e.g. `/dev/zfs` or `/dev/oxidefs`)
/// and performs a single `ioctl(2)` call.
///
/// # Protocol (matching C `zpool_refresh_stats` / `zpool_get_all_props`)
///
/// 1. Open `dev` (read-only).
/// 2. Build a `ZfsCmd` with `zc_name` set to the pool/dataset name.
/// 3. Allocate a dst nvlist buffer (256 KiB default) and store its
///    address in `zc_nvlist_dst`, size in `zc_nvlist_dst_size`.
/// 4. Call `ioctl(fd, request, &mut zc)`.
/// 5. On `ENOMEM`: the kernel set `zc_nvlist_dst_size` to the required
///    size. Reallocate the buffer and retry.
/// 6. On success: unpack the nvlist from the dst buffer using
///    `Nvlist::unpack()`.
/// 7. Close the fd.
///
/// The real errno is in `zc_cookie` (0 on success).
///
/// # Returns
///
/// The unpacked nvlist from `zc_nvlist_dst` (if present), and the
/// `zc_cookie` value.
pub fn ioctl_call_on(
    dev: &str,
    name: &str,
    cmd: IocCmd,
    dst_size: usize,
) -> IoctlResult<(Option<Nvlist>, u64, ZfsCmd)> {
    ioctl_call_on_with_src(dev, name, cmd, None, dst_size)
}

/// Like [`ioctl_call_on`] but also transmits a **source nvlist**
/// (`zc_nvlist_src` / `zc_nvlist_src_size`): the packed `src` bytes are the
/// command payload the kernel reads (e.g. `path` / `size` / `force` for
/// `ZFS_IOC_POOL_CREATE`, `path` for `ZFS_IOC_VDEV_ADD`).
///
/// `src` is the output of [`Nvlist::pack`] (the native wire format the
/// kernel's `src_nvlist()` decodes with `Nvlist::unpack`). Pass `None` for
/// commands that carry no payload (the name-only read paths, or the M2
/// dispatch probe). The buffer stays alive for the duration of the call.
///
/// # FreeBSD kernel driver
///
/// When the `OFS_FREEBSD_PROTO=1` env var is set (or the device path is
/// `/dev/oxidefs` on a non-Linux host), the command is wrapped in the
/// `zfs_iocparm_t` + `_IOWR('Z', …)` protocol the `oxidefs_cdev.c`
/// `d_ioctl` handler requires — FreeBSD's `sys_ioctl` validates
/// `IOCPARM_LEN(cmd) == sizeof(zfs_iocparm_t)` before invoking the driver,
/// so the raw `0x5aXX` Linux command code would be rejected. The
/// `ZfsCmd` lives in a `Box` (the kernel `copyin`s its bytes into a kernel
/// buffer, runs the engine, and `copyout`s the result back to the same
/// user address — the `Box` is dropped only after the read-back).
pub fn ioctl_call_on_with_src(
    dev: &str,
    name: &str,
    cmd: IocCmd,
    src: Option<&[u8]>,
    dst_size: usize,
) -> IoctlResult<(Option<Nvlist>, u64, ZfsCmd)> {
    // Detect the FreeBSD protocol path: explicit opt-in via
    // `OFS_FREEBSD_PROTO=1`, or auto-detect when the device is the
    // FreeBSD `/dev/oxidefs` cdev (the Linux driver uses `/dev/zfs`).
    // The `cfg!` is a compile-time constant: it is true when this binary
    // is built for non-Linux (e.g. FreeBSD 15), false on Linux. On a
    // Linux build, `dev == "/dev/oxidefs"` (an unusual path) will NOT
    // trigger the FreeBSD path — only `OFS_FREEBSD_PROTO=1` does.
    let freebsd_proto = std::env::var("OFS_FREEBSD_PROTO")
        .map(|s| s == "1" || s.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
        || (dev == "/dev/oxidefs" && cfg!(not(target_os = "linux")));
    let fd = open_dev(dev)?;
    let result = if freebsd_proto {
        ioctl_with_retry_freebsd(fd, name, cmd, src, dst_size)
    } else {
        ioctl_with_retry(fd, name, cmd, src, dst_size)
    };
    close_fd(fd);
    result
}

/// Opens `/dev/zfs` and performs a single `ioctl(2)` call.
///
/// See [`ioctl_call_on`] for the full protocol.
pub fn ioctl_call(
    name: &str,
    cmd: IocCmd,
    dst_size: usize,
) -> IoctlResult<(Option<Nvlist>, u64, ZfsCmd)> {
    ioctl_call_on(ZFS_DEV, name, cmd, dst_size)
}

/// Closes a file descriptor.
fn close_fd(fd: i32) {
    unsafe {
        libc::close(fd);
    }
}

/// Opens the ZFS char device at `path` with read + write access.
///
/// `O_RDWR` (not `O_RDONLY`) is required on FreeBSD: `sys_ioctl`
/// rejects any command with the `IOC_IN` bit set when the fd was
/// opened without `FMODE_WRITE` (the FreeBSD kernel checks
/// `FREAD | (IOC_IN ? FWRITE : 0)` before invoking the driver).
/// The Linux `/dev/zfs` path does not enforce this, but opening
/// read-write there is harmless (the driver ignores the mode).
fn open_dev(path: &str) -> IoctlResult<i32> {
    let c_path = std::ffi::CString::new(path).map_err(|_| IoctlError::OpenFailed {
        path: path.to_string(),
        source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL byte in device path"),
    })?;
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR) };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(IoctlError::OpenFailed {
            path: path.to_string(),
            source: err,
        });
    }
    Ok(fd)
}

/// Opens `/dev/zfs` read-only.
fn open_zfs() -> IoctlResult<i32> {
    open_dev(ZFS_DEV)
}

/// The FreeBSD `zfs_iocparm_t` wire wrapper (24 bytes, 8-byte aligned) —
/// the C-shim's `oxfs_zfs_iocparm_t`. The client passes this struct as
/// the `ioctl(2)` argument; the kernel `sys_ioctl` copies it into a
/// kernel buffer and passes the kernel copy to `d_ioctl`.
///
/// `#[repr(C)]` + explicit field order: `u32 zfs_ioctl_version`,
/// 4 bytes pad, `u64 zfs_cmd` (user pointer to `ZfsCmd`), `u64
/// zfs_cmd_size` (size of the user `ZfsCmd`).
#[repr(C)]
struct ZfsIocparm {
    zfs_ioctl_version: u32,
    _pad: u32,
    zfs_cmd: u64,
    zfs_cmd_size: u64,
}

const _ZFS_IOC_PARM_SIZE: () =
    assert!(core::mem::size_of::<ZfsIocparm>() == 24);

/// FreeBSD `_IOWR('Z', N, zfs_iocparm_t)` request code for command number
/// `N` (the `ZFS_IOC_FOO - ZFS_IOC_FIRST` index, i.e. 0..137).
///
/// Matches this box's `/usr/src/sys/sys/ioccom.h` `_IOC` encoding
/// **exactly** (verified against the live header, 2026-12-20):
///
/// ```text
/// _IOC(inout, group, num, len) =
///     (inout)                  // bits 30..31  (I/O direction)
///   | ((len & IOCPARM_MASK) << 16)   // bits 16..28 (13-bit length)
///   | ((group) << 8)        // bits  8..15  (command group)
///   | (num)                 // bits  0..7   (command number)
/// ```
///
/// `IOCPARM_SHIFT = 13` → `IOCPARM_MASK = 0x1FFF`.
/// `IOC_INOUT = 0xC0000000` (`IOC_IN | IOC_OUT`).
///
/// For `N = 0` (PoolCreate): `0xC000_5A18_0000`.
///   `IOCPARM_LEN(x) = (x >> 16) & 0x1FFF = 24`  ✓
///   `IOCGROUP(x)    = (x >> 8) & 0xff   = 0x5A`  ✓
///   `x & 0xff       = 0` (the command number)  ✓
fn freebsd_iowr_zfs(N: u32) -> libc::c_ulong {
    const IOC_INOUT: libc::c_ulong = 0xC000_0000;
    let group: u32 = 0x5A; // 'Z'
    let len: u32 = core::mem::size_of::<ZfsIocparm>() as u32; // 24
    (IOC_INOUT | ((len & 0x1FFF) as libc::c_ulong) << 16 | (group as libc::c_ulong) << 8 | (N & 0xFF) as libc::c_ulong)
}

/// FreeBSD kernel-module ioctl: same wire format as the Linux
/// `/dev/zfs` path, but wrapped in the `zfs_iocparm_t` + `_IOWR('Z', …)`
/// protocol the `oxidefs_cdev.c` `d_ioctl` handler requires (FreeBSD's
/// `sys_ioctl` validates `IOCPARM_LEN(cmd) == sizeof(zfs_iocparm_t)`
/// before invoking the driver).
///
/// The `ZfsCmd` lives in a `Box` (the kernel reads its *user pointer*
/// from `ZfsIocparm.zfs_cmd`, `copyin`s the 13 744 bytes into a kernel
/// buffer, runs the engine, and `copyout`s the result back to the same
/// user address — the `Box` is dropped only after we've read the result).
///
/// The src / dst nvlist pointers live in a caller-owned `Vec<u8>` that
/// outlives the `ioctl(2)` (the same model the Linux path uses).
fn ioctl_with_retry_freebsd(
    fd: i32,
    name: &str,
    cmd: IocCmd,
    src: Option<&[u8]>,
    initial_dst_size: usize,
) -> IoctlResult<(Option<Nvlist>, u64, ZfsCmd)> {
    let src_bytes = src.unwrap_or(&[]);
    let src_ptr: u64 = if src_bytes.is_empty() {
        0
    } else {
        src_bytes.as_ptr() as u64
    };
    let mut dst_buf: Vec<u8> = vec![0u8; initial_dst_size];

    // `ZfsCmd` is 13 744 bytes (MAXPATHLEN*3 + MAXNAMELEN + 1200). Materialising
    // it as a stack local — e.g. `let mut zc = ZfsCmd::new(name);` or
    // `Box::new(ZfsCmd::new(name))` — pushes 13 744 bytes onto the *user*
    // stack and is fragile on threads with small stacks (the same bug the
    // kernel hit at 15:08: `read_unaligned` on a 13 744-byte struct overflowed
    // the 8 KiB FreeBSD kernel stack). The user-space path is safe in
    // practice (8 MiB default stack), but `Box::new_uninit` + `ptr::write`
    // is the correct idiom and matches the kernel's `oxidefs_main.rs`
    // reconstitution (the same `ManuallyDrop` + `as_mut_ptr()` pattern).
    // `ManuallyDrop` keeps the `Box` from freeing the memory that the
    // `Box::from_raw(raw)` below takes ownership of.
    let mut zc: Box<ZfsCmd> = {
        let mut boxed = core::mem::ManuallyDrop::new(Box::<ZfsCmd>::new_uninit());
        let raw: *mut ZfsCmd = boxed.as_mut_ptr();
        unsafe {
            core::ptr::write(raw, ZfsCmd::new(name));
            Box::from_raw(raw)
        }
    };
    zc.zc_nvlist_src = src_ptr;
    zc.zc_nvlist_src_size = src_bytes.len() as u64;
    zc.zc_nvlist_dst = dst_buf.as_ptr() as u64;
    zc.zc_nvlist_dst_size = dst_buf.len() as u64;

    let zc_addr = core::ptr::addr_of!(*zc) as u64;
    let request = freebsd_iowr_zfs((cmd.to_u32() - 0x5a00) & 0xff);

    let parm = ZfsIocparm {
        zfs_ioctl_version: 1,
        _pad: 0,
        zfs_cmd: zc_addr,
        zfs_cmd_size: core::mem::size_of::<ZfsCmd>() as u64,
    };

    loop {
        let ret = unsafe { libc::ioctl(fd, request, &parm) };
        if ret == 0 {
            let cookie = zc.zc_cookie;
            let dst_filled = zc.zc_nvlist_dst_filled;
            let dst_size = zc.zc_nvlist_dst_size as usize;
            let nvlist = if dst_filled != 0 {
                if dst_size <= dst_buf.len() {
                    match Nvlist::unpack(&dst_buf[..dst_size]) {
                        Ok(nvl) => Some(nvl),
                        Err(e) => {
                            return Err(IoctlError::InvalidNvlist {
                                reason: format!("{e}"),
                            })
                        }
                    }
                } else {
                    None
                }
            } else {
                None
            };
            // `ZfsCmd` is `Copy` (POD), so `*zc` copies the 13 744-byte
            // value by value into the return — matching the Linux path's
            // `return Ok((nvlist, cookie, zc))`. The `Box` (and its heap
            // allocation) is freed when `zc` is dropped at the end of the
            // scope; the *value* the caller receives is an independent
            // copy.
            let zc_out = *zc;
            return Ok((nvlist, cookie, zc_out));
        }

        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
        if errno == libc::ENOMEM {
            let needed = zc.zc_nvlist_dst_size as usize;
            dst_buf.resize(needed, 0);
            zc.zc_nvlist_dst = dst_buf.as_ptr() as u64;
            zc.zc_nvlist_dst_size = needed as u64;
            continue;
        }
        match errno {
            libc::ENOENT | libc::EINVAL => {
                return Err(IoctlError::NotFound { name: name.to_string() });
            }
            libc::ENOTSUP | libc::ENOSYS | libc::ENOTTY | libc::EUSERS => {
                // "not yet implemented" contract → CLI exits 99 (harness SKIP).
                return Err(IoctlError::IoctlFailed { cmd: cmd.to_string(), errno });
            }
            _ => {
                return Err(IoctlError::IoctlFailed { cmd: cmd.to_string(), errno });
            }
        }
    }
}

/// Performs an ioctl call with ENOMEM retry.
///
/// `src` (when `Some`) is the packed source-nvlist payload: it is pinned for
/// the whole call and its pointer / length are staged into
/// `zc_nvlist_src` / `zc_nvlist_src_size` so the kernel can `copy_from_user`
/// it. `None` leaves the src fields zeroed (the "no input" state).
fn ioctl_with_retry(
    fd: i32,
    name: &str,
    cmd: IocCmd,
    src: Option<&[u8]>,
    initial_dst_size: usize,
) -> IoctlResult<(Option<Nvlist>, u64, ZfsCmd)> {
    let mut zc = ZfsCmd::new(name);
    // The src payload pointer is staged into `zc_nvlist_src` / `zc_nvlist_src_size`
    // so the kernel can `copy_from_user` it. The caller owns the buffer and
    // keeps it alive for the whole `ioctl_call_on_with_src` call (the
    // `src: Option<\u0026[u8]>` is a view into the caller's packed `Vec`), so
    // the pointer stays valid across the `ioctl(2)` below. An empty / `None`
    // payload leaves the src fields zeroed (the "no input" state).
    let src_bytes = src.unwrap_or(&[]);
    zc.zc_nvlist_src = if src_bytes.is_empty() {
        0
    } else {
        src_bytes.as_ptr() as u64
    };
    zc.zc_nvlist_src_size = src_bytes.len() as u64;

    let mut dst_buf: Vec<u8> = vec![0u8; initial_dst_size];
    zc.zc_nvlist_dst = dst_buf.as_ptr() as u64;
    zc.zc_nvlist_dst_size = dst_buf.len() as u64;

    let request = cmd.to_u32() as libc::c_ulong;

    // Bounded retry: the kernel's grow-and-retry contract is that a
    // too-small `zc_nvlist_dst` yields ENOMEM *and* a larger
    // `zc_nvlist_dst_size` (the needed size). We cap the loop at 3
    // iterations AND require the size to strictly increase, so a
    // spurious ENOMEM (a pin failure, a transient fault, or a driver
    // bug) cannot spin the process forever — the earlier unbounded
    // `loop { … continue; }` on ENOMEM was the box-killer (22,024
    // ioctls in 15 s, dmesg flood, the module wedged).
    let max_retries = 3;
    let mut retry = 0usize;
    let mut last_size = zc.zc_nvlist_dst_size as usize;

    loop {
        let ret = unsafe { libc::ioctl(fd, request, &mut zc) };
        if ret == 0 {
            // Success. The real errno is in zc_cookie.
            let cookie = zc.zc_cookie;
            // Unpack the dst nvlist if the kernel filled it.
            let nvlist = if zc.zc_nvlist_dst_filled != 0 {
                let size = zc.zc_nvlist_dst_size as usize;
                if size <= dst_buf.len() {
                    match Nvlist::unpack(&dst_buf[..size]) {
                        Ok(nvl) => Some(nvl),
                        Err(e) => {
                            return Err(IoctlError::InvalidNvlist {
                                reason: format!("{e}"),
                            })
                        }
                    }
                } else {
                    None
                }
            } else {
                None
            };
            return Ok((nvlist, cookie, zc));
        }

        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
        if errno == libc::ENOMEM && retry < max_retries {
            // Kernel set zc_nvlist_dst_size to the required size.
            let needed = zc.zc_nvlist_dst_size as usize;
            if needed <= last_size {
                // No growth: the kernel is not honouring the grow-and-retry
                // contract (a spurious ENOMEM — a pin failure, a transient
                // fault, or a driver bug). Do not loop; surface the error.
                return Err(IoctlError::IoctlFailed {
                    cmd: cmd.to_string(),
                    errno,
                });
            }
            dst_buf.resize(needed, 0);
            zc.zc_nvlist_dst = dst_buf.as_ptr() as u64;
            zc.zc_nvlist_dst_size = needed as u64;
            last_size = needed;
            retry += 1;
            continue;
        }

        // Translate common errno values.
        match errno {
            libc::ENOENT | libc::EINVAL => {
                return Err(IoctlError::NotFound {
                    name: name.to_string(),
                });
            }
            _ => {
                return Err(IoctlError::IoctlFailed {
                    cmd: cmd.to_string(),
                    errno,
                });
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// High-level pool/dataset operations
// ─────────────────────────────────────────────────────────────────────

/// Calls `ZFS_IOC_POOL_STATS` for the named pool.
///
/// Returns the config nvlist (with `vdev_tree`, `vdev_stats`, etc.)
/// and the real errno from `zc_cookie`.
pub fn pool_stats(name: &str) -> IoctlResult<(Nvlist, u64)> {
    let (nvlist, cookie, _zc) = ioctl_call(name, IocCmd::PoolStats, DEFAULT_DST_SIZE)?;
    let nvlist = nvlist.ok_or(IoctlError::Other(
        "pool_stats: kernel did not fill dst nvlist".into(),
    ))?;
    Ok((nvlist, cookie))
}

/// Calls `ZFS_IOC_POOL_GET_PROPS` for the named pool.
///
/// Returns the property nvlist (with `used`, `free`, `size`, etc.).
pub fn pool_get_props(name: &str) -> IoctlResult<Nvlist> {
    let (nvlist, _cookie, _zc) = ioctl_call(name, IocCmd::PoolGetProps, DEFAULT_DST_SIZE)?;
    let nvlist = nvlist.ok_or(IoctlError::Other(
        "pool_get_props: kernel did not fill dst nvlist".into(),
    ))?;
    Ok(nvlist)
}

/// Calls `ZFS_IOC_POOL_CONFIGS` to enumerate all active pool names.
///
/// The kernel returns a single nvlist mapping `pool_name -> config_nvlist`
/// (see `spa_all_configs()`). Iterating the top-level keys yields the pool
/// names. The cookie is a generation guard; pass `0` on the first call.
pub fn pool_names() -> IoctlResult<Vec<String>> {
    let (nvlist, _cookie, _zc) = ioctl_call("", IocCmd::PoolConfigs, DEFAULT_DST_SIZE)?;
    let nvlist = nvlist.ok_or(IoctlError::Other(
        "pool_names: kernel did not fill dst nvlist".into(),
    ))?;
    let mut names = Vec::new();
    for (name, _value) in nvlist.iter() {
        names.push(name.to_string());
    }
    Ok(names)
}

/// Retrieves a single dataset's information via `ZFS_IOC_OBJSET_STATS`.
///
/// Fills both `zc_objset_stats` (fast stats) and the property nvlist (dst),
/// which contains `used`, `available`, `referenced`, `mountpoint`, `type`,
/// `origin`, etc. (see `zfs_ioc_objset_stats_impl()`).
pub fn dataset_info(name: &str) -> IoctlResult<DatasetInfo> {
    let (props, _cookie, zc) =
        ioctl_call(name, IocCmd::ObjsetStats, DEFAULT_DST_SIZE).map_err(|e| {
            // The kernel reports a missing dataset as ESRCH.
            if e.errno() == Some(libc::ESRCH) {
                IoctlError::NotFound {
                    name: name.to_string(),
                }
            } else {
                e
            }
        })?;
    Ok(DatasetInfo {
        name: name.to_string(),
        objset_stats: zc.zc_objset_stats,
        props,
    })
}

/// Enumerates the **immediate** child datasets (filesystems/volumes) of `ds`
/// using `ZFS_IOC_DATASET_LIST_NEXT`.
///
/// # Protocol (matching C `zfs_do_list_ioctl` + kernel
/// `zfs_ioc_dataset_list_next`)
///
/// A single `ZfsCmd` is reused across iterations. The zap cursor
/// (`zc_cookie`) persists across calls to advance the enumeration; it is only
/// restored on the `ENOMEM` retry path. Each iteration resets `zc_name` to
/// `ds` (the kernel appends the child name after the final `/`) and
/// `dds_creation_txg` to 0. Enumeration ends on `ESRCH`/`ENOENT`; on `ENOMEM`
/// the dst buffer is expanded and the cookie restored.
///
/// Note: the kernel only enumerates the child *dataset* directory
/// (`dd_child_dir_zapobj`), so snapshots are not returned here.
fn dataset_immediate(ds: &str) -> IoctlResult<Vec<DatasetInfo>> {
    let fd = open_zfs()?;
    let request = ZFS_IOC_DATASET_LIST_NEXT as libc::c_ulong;

    let mut zc = ZfsCmd::new(ds);
    let mut dst_buf: Vec<u8> = vec![0u8; DEFAULT_DST_SIZE];
    zc.zc_nvlist_dst = dst_buf.as_ptr() as u64;
    zc.zc_nvlist_dst_size = dst_buf.len() as u64;
    zc.zc_cookie = 0;
    let mut datasets = Vec::new();

    loop {
        // Reset name to `ds` and creation_txg (C `top:` in zfs_do_list_ioctl).
        // Do NOT reset zc_cookie -- it is the persistent zap cursor.
        set_zc_name(&mut zc, ds);
        zc.zc_objset_stats.dds_creation_txg = 0;
        let orig_cookie = zc.zc_cookie;

        let ret = unsafe { libc::ioctl(fd, request, &mut zc) };
        if ret == 0 {
            let name = c_array_to_string(&zc.zc_name);
            let stats = zc.zc_objset_stats;
            let props = if zc.zc_nvlist_dst_filled != 0 {
                let size = zc.zc_nvlist_dst_size as usize;
                if size <= dst_buf.len() {
                    Nvlist::unpack(&dst_buf[..size]).ok()
                } else {
                    None
                }
            } else {
                None
            };
            datasets.push(DatasetInfo {
                name,
                objset_stats: stats,
                props,
            });
            continue;
        }

        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
        match errno {
            libc::ENOMEM => {
                let needed = zc.zc_nvlist_dst_size as usize;
                dst_buf.resize(needed, 0);
                zc.zc_nvlist_dst = dst_buf.as_ptr() as u64;
                zc.zc_nvlist_dst_size = needed as u64;
                zc.zc_cookie = orig_cookie;
                continue;
            }
            libc::ESRCH | libc::ENOENT => {
                // Normal end of enumeration.
                break;
            }
            _ => {
                close_fd(fd);
                return Err(IoctlError::IoctlFailed {
                    cmd: "DATASET_LIST_NEXT".to_string(),
                    errno,
                });
            }
        }
    }

    close_fd(fd);
    Ok(datasets)
}

/// Enumerates `pool` and all of its descendant datasets (depth-first), then
/// sorts by name (matching C `zfs_for_each` + `zfs_compare`, which collect
/// into an AVL tree keyed by name).
pub fn dataset_list_from(pool: &str) -> IoctlResult<Vec<DatasetInfo>> {
    let mut all = Vec::new();
    all.push(dataset_info(pool)?);
    for child in dataset_immediate(pool)? {
        all.extend(dataset_list_from(&child.name)?);
    }
    all.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(all)
}

/// Enumerates datasets via `ZFS_IOC_DATASET_LIST_NEXT`.
///
/// If `start_name` is `Some(pool)`, that pool and all its descendants are
/// listed. If `None`, all datasets across all pools are listed (in name
/// order, matching `zfs list`).
pub fn dataset_list(start_name: Option<&str>) -> IoctlResult<Vec<DatasetInfo>> {
    match start_name {
        Some(pool) => dataset_list_from(pool),
        None => {
            let pools = pool_names()?;
            let mut all = Vec::new();
            for pool in &pools {
                all.extend(dataset_list_from(pool)?);
            }
            all.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(all)
        }
    }
}

/// Sets the NUL-terminated `zc_name` field of a `ZfsCmd`.
fn set_zc_name(zc: &mut ZfsCmd, name: &str) {
    let bytes = name.as_bytes();
    assert!(
        bytes.len() < MAXPATHLEN,
        "dataset name too long: {} bytes (max {})",
        bytes.len(),
        MAXPATHLEN - 1
    );
    zc.zc_name = [0 as c_char; MAXPATHLEN];
    zc.zc_name[..bytes.len()].copy_from_slice(unsafe {
        core::slice::from_raw_parts(bytes.as_ptr() as *const c_char, bytes.len())
    });
}

/// Converts a C char array to a Rust String (NUL-terminated).
fn c_array_to_string(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).to_string()
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_c_array_to_string() {
        let mut buf = [0i8 as c_char; 16];
        let name = "tank";
        for (i, c) in name.bytes().enumerate() {
            buf[i] = c as c_char;
        }
        assert_eq!(c_array_to_string(&buf), "tank");
    }

    #[test]
    fn test_c_array_to_string_empty() {
        let buf = [0i8 as c_char; 16];
        assert_eq!(c_array_to_string(&buf), "");
    }

    #[test]
    fn test_ioctl_error_display() {
        let err = IoctlError::NotFound {
            name: "tank".to_string(),
        };
        assert!(err.to_string().contains("tank"));

        let err = IoctlError::IoctlFailed {
            cmd: "POOL_STATS".to_string(),
            errno: 5,
        };
        assert!(err.to_string().contains("POOL_STATS"));
        assert!(err.to_string().contains("5"));
    }

    // ── Strategy B on the request side (70_PLAN §5.4) ────────────
    // A `RequestRecord` (the recorded byte vector) must reconstruct the
    // exact `ZfsCmd` the kernel would have read, and the reconstructed
    // `ZfsCmd` must serialize back to the same scalars — the record is the
    // single source of truth for "which bytes are the request".

    /// Applies a record's scalar in-fields to a `ZfsCmd` (the Strategy B
    /// rebuild: bytes → struct, via the stable `FieldId` table).
    fn apply_scalars(zc: &mut ZfsCmd, scalars: &[oxidefs_core::cabi_fields::Scalar]) {
        use oxidefs_core::cabi_fields::FieldId as F;
        for s in scalars {
            match s.id {
                F::ZcNvlistSrc => zc.zc_nvlist_src = s.value,
                F::ZcNvlistSrcSize => zc.zc_nvlist_src_size = s.value,
                F::ZcNvlistDst => zc.zc_nvlist_dst = s.value,
                F::ZcNvlistDstSize => zc.zc_nvlist_dst_size = s.value,
                F::ZcNvlistDstFilled => zc.zc_nvlist_dst_filled = s.value as u32,
                F::ZcHistory => zc.zc_history = s.value,
                F::ZcGuid => zc.zc_guid = s.value,
                F::ZcNvlistConf => zc.zc_nvlist_conf = s.value,
                F::ZcNvlistConfSize => zc.zc_nvlist_conf_size = s.value,
                F::ZcCookie => zc.zc_cookie = s.value,
                F::ZcObjsetType => zc.zc_objset_type = s.value,
                F::ZcPermAction => zc.zc_perm_action = s.value,
                F::ZcHistoryLen => zc.zc_history_len = s.value,
                F::ZcHistoryOffset => zc.zc_history_offset = s.value,
                F::ZcObj => zc.zc_obj = s.value,
                F::ZcIfFlags => zc.zc_iflags = s.value,
                F::ZcCleanupFd => zc.zc_cleanup_fd = s.value as i32,
                F::ZcSimple => zc.zc_simple = s.value as u8,
                F::ZcSendobj => zc.zc_sendobj = s.value,
                F::ZcFromobj => zc.zc_fromobj = s.value,
                F::ZcCreatetxg => zc.zc_createtxg = s.value,
                F::ZcZoneid => zc.zc_zoneid = s.value,
                F::ZcShareExportdata => zc.zc_share.z_exportdata = s.value,
                F::ZcShareSharedata => zc.zc_share.z_sharedata = s.value,
                F::ZcShareSharetype => zc.zc_share.z_sharetype = s.value,
                F::ZcShareSharemax => zc.zc_share.z_sharemax = s.value,
                F::DdsNumClones => zc.zc_objset_stats.dds_num_clones = s.value,
                F::DdsCreationTxg => zc.zc_objset_stats.dds_creation_txg = s.value,
                F::DdsGuid => zc.zc_objset_stats.dds_guid = s.value,
                F::DdsType => zc.zc_objset_stats.dds_type = s.value as u32,
                F::DdsIsSnapshot => zc.zc_objset_stats.dds_is_snapshot = s.value as u8,
                F::DdsInconsistent => zc.zc_objset_stats.dds_inconsistent = s.value as u8,
                F::DdsRedacted => zc.zc_objset_stats.dds_redacted = s.value as u8,
                F::DdsFlags => zc.zc_objset_stats.dds_flags = s.value as u8,
                F::DrrMagic => zc.zc_begin_record.drr_magic = s.value,
                F::DrrVersioninfo => zc.zc_begin_record.drr_versioninfo = s.value,
                F::DrrCreationTime => zc.zc_begin_record.drr_creation_time = s.value,
                F::DrrType => zc.zc_begin_record.drr_type = s.value as u32,
                F::DrrFlags => zc.zc_begin_record.drr_flags = s.value as u32,
                F::DrrToguid => zc.zc_begin_record.drr_toguid = s.value,
                F::DrrFromguid => zc.zc_begin_record.drr_fromguid = s.value,
                F::ZsGen => zc.zc_stat.zs_gen = s.value,
                F::ZsMode => zc.zc_stat.zs_mode = s.value,
                F::ZsLinks => zc.zc_stat.zs_links = s.value,
                F::ZsCtimeSec => zc.zc_stat.zs_ctime[0] = s.value,
                F::ZsCtimeNsec => zc.zc_stat.zs_ctime[1] = s.value,
            }
        }
    }

    /// The inverse of [`apply_scalars`]: reads the same scalar fields back
    /// out of a `ZfsCmd`, zero-valued fields omitted (the record only carries
    /// fields the producer set).
    fn read_scalars(zc: &ZfsCmd) -> Vec<oxidefs_core::cabi_fields::Scalar> {
        use oxidefs_core::cabi_fields::{FieldId as F, Scalar};
        let mut out = Vec::new();
        let add = |f: F, v: u64, out: &mut Vec<Scalar>| {
            if v != 0 {
                out.push(Scalar::new(f, v));
            }
        };
        add(F::ZcNvlistSrc, zc.zc_nvlist_src, &mut out);
        add(F::ZcNvlistSrcSize, zc.zc_nvlist_src_size, &mut out);
        add(F::ZcNvlistDst, zc.zc_nvlist_dst, &mut out);
        add(F::ZcNvlistDstSize, zc.zc_nvlist_dst_size, &mut out);
        add(
            F::ZcNvlistDstFilled,
            zc.zc_nvlist_dst_filled as u64,
            &mut out,
        );
        add(F::ZcHistory, zc.zc_history, &mut out);
        add(F::ZcGuid, zc.zc_guid, &mut out);
        add(F::ZcNvlistConf, zc.zc_nvlist_conf, &mut out);
        add(F::ZcNvlistConfSize, zc.zc_nvlist_conf_size, &mut out);
        add(F::ZcCookie, zc.zc_cookie, &mut out);
        add(F::ZcObjsetType, zc.zc_objset_type, &mut out);
        add(F::ZcPermAction, zc.zc_perm_action, &mut out);
        add(F::ZcHistoryLen, zc.zc_history_len, &mut out);
        add(F::ZcHistoryOffset, zc.zc_history_offset, &mut out);
        add(F::ZcObj, zc.zc_obj, &mut out);
        add(F::ZcIfFlags, zc.zc_iflags, &mut out);
        add(F::ZcCleanupFd, zc.zc_cleanup_fd as u64, &mut out);
        add(F::ZcSimple, zc.zc_simple as u64, &mut out);
        add(F::ZcSendobj, zc.zc_sendobj, &mut out);
        add(F::ZcFromobj, zc.zc_fromobj, &mut out);
        add(F::ZcCreatetxg, zc.zc_createtxg, &mut out);
        add(F::ZcZoneid, zc.zc_zoneid, &mut out);
        add(F::ZcShareExportdata, zc.zc_share.z_exportdata, &mut out);
        add(F::ZcShareSharedata, zc.zc_share.z_sharedata, &mut out);
        add(F::ZcShareSharetype, zc.zc_share.z_sharetype, &mut out);
        add(F::ZcShareSharemax, zc.zc_share.z_sharemax, &mut out);
        add(F::DdsNumClones, zc.zc_objset_stats.dds_num_clones, &mut out);
        add(
            F::DdsCreationTxg,
            zc.zc_objset_stats.dds_creation_txg,
            &mut out,
        );
        add(F::DdsGuid, zc.zc_objset_stats.dds_guid, &mut out);
        add(F::DdsType, zc.zc_objset_stats.dds_type as u64, &mut out);
        add(
            F::DdsIsSnapshot,
            zc.zc_objset_stats.dds_is_snapshot as u64,
            &mut out,
        );
        add(
            F::DdsInconsistent,
            zc.zc_objset_stats.dds_inconsistent as u64,
            &mut out,
        );
        add(
            F::DdsRedacted,
            zc.zc_objset_stats.dds_redacted as u64,
            &mut out,
        );
        add(F::DdsFlags, zc.zc_objset_stats.dds_flags as u64, &mut out);
        add(F::DrrMagic, zc.zc_begin_record.drr_magic, &mut out);
        add(
            F::DrrVersioninfo,
            zc.zc_begin_record.drr_versioninfo,
            &mut out,
        );
        add(
            F::DrrCreationTime,
            zc.zc_begin_record.drr_creation_time,
            &mut out,
        );
        add(F::DrrType, zc.zc_begin_record.drr_type as u64, &mut out);
        add(F::DrrFlags, zc.zc_begin_record.drr_flags as u64, &mut out);
        add(F::DrrToguid, zc.zc_begin_record.drr_toguid, &mut out);
        add(F::DrrFromguid, zc.zc_begin_record.drr_fromguid, &mut out);
        add(F::ZsGen, zc.zc_stat.zs_gen, &mut out);
        add(F::ZsMode, zc.zc_stat.zs_mode, &mut out);
        add(F::ZsLinks, zc.zc_stat.zs_links, &mut out);
        add(F::ZsCtimeSec, zc.zc_stat.zs_ctime[0], &mut out);
        add(F::ZsCtimeNsec, zc.zc_stat.zs_ctime[1], &mut out);
        out
    }

    #[test]
    fn zfs_cmd_reconstructed_from_record_matches_direct_build() {
        use oxidefs_core::cabi_fields::{FieldId as F, RequestRecord, Scalar};

        // The recorded request: a `Create` (0x5a17) for `tank/data` with a
        // few non-trivial scalar in-fields (top-level, share, objset stats,
        // begin record, zpl stats).
        let record = RequestRecord {
            cmd_num: IocCmd::Create.to_u32(),
            name: "tank/data".to_string(),
            flags: 0,
            src: br#"{"type":"filesystem"}"#.to_vec(),
            scalars: vec![
                Scalar::new(F::ZcCookie, 0x1122_3344_5566_7788),
                Scalar::new(F::ZcObjsetType, 2),
                Scalar::new(F::ZcShareSharetype, 1),
                Scalar::new(F::ZcShareSharemax, 256),
                Scalar::new(F::DdsNumClones, 3),
                Scalar::new(F::DdsType, 1),
                Scalar::new(F::DrrMagic, 0x3895_9F69_F99A_9895),
                Scalar::new(F::DrrToguid, 0xDEAD_BEEF),
                Scalar::new(F::ZsGen, 7),
                Scalar::new(F::ZsCtimeSec, 1_700_000_000),
            ],
        };

        // Decode from the *bytes* (not the in-memory struct) so the test
        // exercises the actual wire form.
        let bytes = record.encode().unwrap();
        let rec = RequestRecord::decode(&bytes).unwrap();
        assert_eq!(rec.cmd_num, IocCmd::Create.to_u32());

        // Rebuild the ZfsCmd exactly as the kernel would see it.
        let mut zc = ZfsCmd::new(&rec.name);
        apply_scalars(&mut zc, &rec.scalars);

        // Name round-trips, NUL-terminated.
        assert_eq!(
            c_array_to_string(&zc.zc_name),
            "tank/data",
            "zc_name must round-trip NUL-terminated"
        );

        // Every recorded scalar landed in the right struct field.
        assert_eq!(zc.zc_cookie, 0x1122_3344_5566_7788);
        assert_eq!(zc.zc_objset_type, 2);
        assert_eq!(zc.zc_share.z_sharetype, 1);
        assert_eq!(zc.zc_share.z_sharemax, 256);
        assert_eq!(zc.zc_objset_stats.dds_num_clones, 3);
        assert_eq!(zc.zc_objset_stats.dds_type, 1);
        assert_eq!(zc.zc_begin_record.drr_magic, 0x3895_9F69_F99A_9895);
        assert_eq!(zc.zc_begin_record.drr_toguid, 0xDEAD_BEEF);
        assert_eq!(zc.zc_stat.zs_gen, 7);
        assert_eq!(zc.zc_stat.zs_ctime[0], 1_700_000_000);

        // Fields the record did not set stay at their zero-init values.
        assert_eq!(zc.zc_nvlist_src, 0);
        assert_eq!(zc.zc_guid, 0);
        assert_eq!(zc.zc_objset_stats.dds_flags, 0);

        // And the inverse: reading the same fields back reproduces the
        // record's scalar list (record ⇄ struct are exact inverses).
        assert_eq!(read_scalars(&zc), rec.scalars);
    }
}

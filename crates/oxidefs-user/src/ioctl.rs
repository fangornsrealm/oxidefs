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
    let fd = open_dev(dev)?;
    let result = ioctl_with_retry(fd, name, cmd, dst_size);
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

/// Opens the ZFS char device at `path` read-only.
fn open_dev(path: &str) -> IoctlResult<i32> {
    let c_path = std::ffi::CString::new(path).map_err(|_| IoctlError::OpenFailed {
        path: path.to_string(),
        source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL byte in device path"),
    })?;
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY) };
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

/// Performs an ioctl call with ENOMEM retry.
fn ioctl_with_retry(
    fd: i32,
    name: &str,
    cmd: IocCmd,
    initial_dst_size: usize,
) -> IoctlResult<(Option<Nvlist>, u64, ZfsCmd)> {
    let mut zc = ZfsCmd::new(name);
    let mut dst_buf: Vec<u8> = vec![0u8; initial_dst_size];
    zc.zc_nvlist_dst = dst_buf.as_ptr() as u64;
    zc.zc_nvlist_dst_size = dst_buf.len() as u64;

    let request = cmd.to_u32() as libc::c_ulong;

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
        if errno == libc::ENOMEM {
            // Kernel set zc_nvlist_dst_size to the required size.
            let needed = zc.zc_nvlist_dst_size as usize;
            dst_buf.resize(needed, 0);
            zc.zc_nvlist_dst = dst_buf.as_ptr() as u64;
            zc.zc_nvlist_dst_size = needed as u64;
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
}

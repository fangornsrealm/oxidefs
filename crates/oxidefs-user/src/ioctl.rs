//! Low-level `ioctl(2)` wrapper for the ZFS kernel module.
//!
//! Mirrors the C `lzc_ioctl_fd()` + `zcmd_alloc_dst_nvlist()` /
//! `zcmd_expand_dst_nvlist()` / `zcmd_read_dst_nvlist()` protocol from
//! `lib/libzfs_core/libzfs_core.c` and `lib/libzfs/libzfs_util.c`.

use crate::dataset::DatasetInfo;
use alloc::string::String;
use alloc::vec::Vec;
use core::ffi::c_char;
use oxidefs_core::cabi::ZfsCmd;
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

/// Result type for ioctl operations.
pub type IoctlResult<T> = Result<T, IoctlError>;

/// Opens `/dev/zfs` and performs a single `ioctl(2)` call.
///
/// # Protocol (matching C `zpool_refresh_stats` / `zpool_get_all_props`)
///
/// 1. Open `/dev/zfs` (read-only).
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
pub fn ioctl_call(
    name: &str,
    cmd: IocCmd,
    dst_size: usize,
) -> IoctlResult<(Option<Nvlist>, u64, ZfsCmd)> {
    let fd = open_zfs()?;
    let result = ioctl_with_retry(fd, name, cmd, dst_size);
    close_fd(fd);
    result
}

/// Closes a file descriptor.
fn close_fd(fd: i32) {
    unsafe {
        libc::close(fd);
    }
}

/// Opens `/dev/zfs` read-only.
fn open_zfs() -> IoctlResult<i32> {
    let path = ZFS_DEV;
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

/// Calls `ZFS_IOC_DATASET_LIST_NEXT` in a loop to enumerate all datasets.
///
/// If `start_name` is `Some`, enumeration begins after that name.
/// If `None`, all datasets across all pools are listed.
///
/// Returns a vector of `DatasetInfo` structs.
pub fn dataset_list(start_name: Option<&str>) -> IoctlResult<Vec<DatasetInfo>> {
    let mut datasets = Vec::new();
    let mut name_buf: String = start_name.unwrap_or("").to_string();
    let first = start_name.is_none();

    if !first && name_buf.is_empty() {
        name_buf = "/".to_string();
    }

    loop {
        // Build the starting name.
        let start = if first && name_buf.is_empty() {
            // Use "/" to enumerate from the root.
            "/"
        } else {
            &name_buf
        };

        let fd = open_zfs()?;
        let result = dataset_list_next(fd, start);
        close_fd(fd);

        match result {
            Ok((ds_name, objset_stats, props_nvlist)) => {
                datasets.push(DatasetInfo {
                    name: ds_name,
                    objset_stats,
                    props: props_nvlist,
                });
            }
            Err(IoctlError::NotFound { .. }) => {
                // ESRCH = no more datasets.
                break;
            }
            Err(e) => return Err(e),
        }
    }

    Ok(datasets)
}

/// Performs a single `ZFS_IOC_DATASET_LIST_NEXT` call.
fn dataset_list_next(
    fd: i32,
    start_name: &str,
) -> IoctlResult<(String, oxidefs_core::cabi::DmuObjsetStats, Option<Nvlist>)> {
    let mut zc = ZfsCmd::new(start_name);
    let dst_buf: Vec<u8> = vec![0u8; DEFAULT_DST_SIZE];
    zc.zc_nvlist_dst = dst_buf.as_ptr() as u64;
    zc.zc_nvlist_dst_size = dst_buf.len() as u64;
    zc.zc_cookie = 0; // reset zap cursor

    let request = ZFS_IOC_DATASET_LIST_NEXT as libc::c_ulong;

    loop {
        let ret = unsafe { libc::ioctl(fd, request, &mut zc) };
        if ret == 0 {
            // Success.
            // Read the dataset name back from zc_name.
            let name = c_array_to_string(&zc.zc_name);

            // Read objset_stats.
            let stats = zc.zc_objset_stats;

            // Unpack the property nvlist if present.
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

            return Ok((name, stats, props));
        }

        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(-1);
        if errno == libc::ESRCH {
            return Err(IoctlError::NotFound {
                name: start_name.to_string(),
            });
        }
        if errno == libc::ENOMEM {
            let needed = zc.zc_nvlist_dst_size as usize;
            let mut new_buf = vec![0u8; needed];
            // Copy existing data.
            let copy_len = core::cmp::min(dst_buf.len(), needed);
            new_buf[..copy_len].copy_from_slice(&dst_buf[..copy_len]);
            zc.zc_nvlist_dst = new_buf.as_ptr() as u64;
            zc.zc_nvlist_dst_size = needed as u64;
            // Leak the new buffer for the duration of this call.
            core::mem::forget(new_buf);
            continue;
        }
        if errno == libc::ENOENT {
            return Err(IoctlError::NotFound {
                name: start_name.to_string(),
            });
        }
        return Err(IoctlError::IoctlFailed {
            cmd: "DATASET_LIST_NEXT".to_string(),
            errno,
        });
    }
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

/* SPDX-License-Identifier: GPL-2.0 */
/*
 * oxidefs_freebsd — the C↔Rust wire ABI (shared by `oxidefs_cdev.c` and
 * `oxidefs_backend.c`).
 *
 * The single source of truth for the `zfs_cmd_t` size the C-shim uses for
 * its `copyin` / `copyout` is the Rust engine's
 * `oxidefs_kmod_adapter::wire::ZFS_CMD_T_SIZE` — `MAXPATHLEN*3 + MAXNAMELEN
 * + 1200` with `MAXPATHLEN = 4096` and `MAXNAMELEN = 256` (the C
 * `_Static_assert(sizeof(zfs_cmd_t) == MAXPATHLEN*3 + MAXNAMELEN + 1200)`
 * in `include/sys/fs/zfs.h`) = `4096*3 + 256 + 1200` = **13744** bytes.
 * The Rust side has a const assert (`_ZFS_CMD_T_SIZE_ASSERT` in
 * `oxidefs-kmod-adapter/src/wire.rs`) pinning `size_of::<ZfsCmdWire>()`
 * to the same value. The C-shim copies exactly that many bytes in and out;
 * the Rust side reads the same `#[repr(C)]` struct.
 *
 * Keep in sync with `crates/oxidefs-kmod-adapter/src/wire.rs`
 * (`ZFS_CMD_T_SIZE`).
 */
#ifndef _OXIDEFS_WIRE_H
#define _OXIDEFS_WIRE_H

/*
 * The `zfs_cmd_t` byte size — must equal the Rust `ZFS_CMD_T_SIZE`
 * (`crates/oxidefs-kmod-adapter/src/wire.rs`) EXACTLY: the C-shim and the
 * Rust engine share one 13744-byte wire (`zc_nvlist_dst` at offset 4112).
 *
 * DO NOT derive this from `MAXPATHLEN`: the kernel's `sys/param.h` already
 * defines `MAXPATHLEN = PATH_MAX = 1024`, so an `#ifndef MAXPATHLEN` guard
 * silently loses to it and the size collapses to 4528 while the Rust
 * `ZfsCmdWire` stays 13744 — the engine then reads/writes 9216 bytes past
 * the end of the C-shim's `zc` buffer (kernel heap OOB). Hardcode the
 * canonical value (4096*3 + 256 + 1200) instead.
 */
#define OXFS_ZFS_CMD_T_SIZE	(4096 * 3 + 256 + 1200) /* 13744 */

/*
 * `ZFS_IOC_FIRST` — the base value for all ZFS ioctl command codes.
 *
 * In the real ZFS, each command `ZFS_IOC_FOO` is defined as
 * `ZFS_IOC_FIRST + N` where `N` is the command number (0, 1, 2, ...).
 * The client wraps the command as `_IOWR('Z', N, zfs_iocparm_t)`:
 * the low 8 bits carry `N`, bits 8..16 carry the `zfs_iocparm_t`
 * size, and the group bits carry `'Z'` — so the C-shim recovers
 * `N = (cmd >> 8) & 0xff` (the `_IOC_NR` field).
 *
 * The Rust engine's dispatch function expects the full command code
 * (e.g. `0x5a00` for `POOL_CREATE`), so the C-shim reconstructs it as
 * `ZFS_IOC_FIRST + vecnum`.
 *
 * `ZFS_IOC_FIRST = ('Z' << 8) = 0x5a00`.
 */
#define OXFS_ZFS_IOC_FIRST	(('Z' << 8))	/* 0x5a00 */

/*
 * `zfs_iocparm_t` — the user-space wrapper struct that the client passes
 * to `ioctl(2)`. The kernel's `sys_ioctl` copies it into a kernel buffer
 * and passes the kernel copy to `d_ioctl` as `arg`.
 *
 * This matches the real ZFS definition in
 * `include/os/freebsd/zfs/sys/zfs_ioctl_compat.h`:
 *
 * ```c
 * typedef struct zfs_iocparm {
 *     uint32_t	zfs_ioctl_version;
 *     uint64_t	zfs_cmd;        // user pointer to zfs_cmd_t
 *     uint64_t	zfs_cmd_size;   // size of the user's zfs_cmd_t
 * } zfs_iocparm_t;               // 24 bytes
 * ```
 *
 * Layout (x86-64, 8-byte alignment):
 *   offset  0: zfs_ioctl_version (uint32_t, 4 bytes)
 *   offset  4: padding           (4 bytes, to align zfs_cmd to 8)
 *   offset  8: zfs_cmd           (uint64_t,  8 bytes)
 *   offset 16: zfs_cmd_size      (uint64_t,  8 bytes)
 *   total: 24 bytes
 *
 * The Rust side's `ZfsCmdWire` is 13744 bytes (the real `zfs_cmd_t`);
 * the `zfs_cmd` field holds a *user-space pointer* to that buffer.
 */
typedef struct oxfs_zfs_iocparm {
	uint32_t zfs_ioctl_version;
	uint64_t zfs_cmd;
	uint64_t zfs_cmd_size;
} oxfs_zfs_iocparm_t;	/* 24 bytes — must match the client's zfs_iocparm_t */

#endif /* _OXIDEFS_WIRE_H */

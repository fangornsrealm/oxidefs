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
 * to the same value. The C-shim copies
 * exactly that many bytes in and out; the Rust side reads the same
 * `#[repr(C)]` struct. This header defines the constant for the C side so
 * the two halves agree without the C code naming a Rust symbol.
 *
 * Keep in sync with `crates/oxidefs-kmod-adapter/src/wire.rs`
 * (`ZFS_CMD_T_SIZE`). The Rust side has a `const` assert
 * (`_ZFS_CMD_T_SIZE_ASSERT`) that `size_of::<ZfsCmdWire>() == 13744`, so a
 * drift is caught on the Rust side; the C side relies on this constant.
 */
#ifndef _OXIDEFS_WIRE_H
#define _OXIDEFS_WIRE_H

/* `MAXPATHLEN` / `MAXNAMELEN` (the C `_Static_assert` in `include/sys/fs/zfs.h`). */
#ifndef MAXPATHLEN
#define MAXPATHLEN 4096
#endif
#ifndef MAXNAMELEN
#define MAXNAMELEN 256
#endif

/* The `zfs_cmd_t` byte size (must equal the Rust `ZFS_CMD_T_SIZE`). */
#define OXFS_ZFS_CMD_T_SIZE	(MAXPATHLEN * 3 + MAXNAMELEN + 1200) /* 13744 */



#endif /* _OXIDEFS_WIRE_H */

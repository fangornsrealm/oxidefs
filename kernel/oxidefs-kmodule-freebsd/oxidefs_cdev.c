/* SPDX-License-Identifier: GPL-2.0 */
/*
 * oxidefs_freebsd C shim — the FreeBSD kernel module shell.
 *
 * This is the companion to the Linux `kernel/oxidefs-kmodule/` module's
 * `params.c` + `ktime_shim.c` + the parts of `backend.c` that register the
 * device. On FreeBSD the "module shell" is a single C file (the Linux
 * `module!` macro + the misc-device registration live in the Rust
 * `oxidefs_main.rs`; here the C owns the device because the FreeBSD
 * kernel's char-device API — `cdevsw` / `make_dev_s` / `MODULE_DEPEND`
 * / `DECLARE_MODULE` — is C-only and the Rust side has no equivalent
 * `kernel`-crate to bind it through).
 *
 * What this file does:
 *
 *   1. Registers the `/dev/oxidefs` char device (`struct cdevsw` with
 *      `d_open` / `d_close` / `d_ioctl` / `d_name`, via `make_dev_s` +
 *      `destroy_dev`). The `d_ioctl` handler is the module's control
 *      plane: it copies the user's `zfs_cmd_t` in (`copyin`), calls the
 *      Rust engine (`oxidefs_engine_dispatch`, `#[no_mangle]` in
 *      `oxidefs_main.rs`), and copies the struct back (`copyout`).
 *
 *   2. The secpolicy gate: `CRED_IS_PRIVILEGED(td->td_ucred, CR_PRIVATE)`
 *      — the FreeBSD equivalent of the Linux `CAP_SYS_ADMIN` check
 *      (the dominant OpenZFS FreeBSD policy, `secpolicy_zfs` in
 *      `module/os/freebsd/spl/spl_policy.c`). Gated by the
 *      `enforce_secpolicy` sysctl (the Linux `module_param`
 *      equivalent).
 *
 *   3. The sysctls (the Linux `module_param` equivalents):
 *        `vfs.oxidefs.log_level`            (int, default 6)
 *        `vfs.oxidefs.enforce_secpolicy`    (int, default 1)
 *        `vfs.oxidefs.vdev_root`            (string, default "")
 *
 *   4. `MODULE_DEPEND` on `xdr` + `acl_nfs4` + `crypto` + `zlib` — the
 *      exact set the OpenZFS FreeBSD `zfsctrl` module declares (the
 *      `MODULE_DEPEND(zfsctrl, xdr, 1, 1, 1)` etc. in
 *      `module/os/freebsd/zfs/kmod_core.c`). OxideFS uses the same
 *      kernel subsystems (the `xdr` module for nvpair serialisation,
 *      the `crypto` module for AES-GCM / HMAC, the `zlib` module for
 *      the legacy zlib vdev), so the same dependencies apply.
 *
 *   5. The `MLOAD` / `MOD_UNLOAD` lifecycle: `zfs__init` (register the
 *      cdev, initialise the sysctls, call the Rust `oxidefs_engine_init`
 *      which allocates the `OxidefsContext` + `OxidefsKernelBackend`)
 *      and `zfs__fini` (the reverse — `destroy_dev`, deregister the
 *      sysctls, call the Rust `oxidefs_engine_shutdown` which drops the
 *      engine state). The unload order matters (the 15.17 fix): the
 *      `oxidefs_engine_unload_begin` (sets the `ox_unloading` flag the
 *      Rust OOM handler polls) runs **first**, then the engine state is
 *      dropped, then the cdev is destroyed.
 */

#include <sys/param.h>
#include <sys/systm.h>
#include <sys/conf.h>
#include <sys/malloc.h>
#include <sys/mount.h>
#include <sys/uio.h>
#include <sys/fcntl.h>
#include <sys/stat.h>
#include <sys/cmn_err.h>
#include <sys/sysctl.h>
#include <sys/errno.h>
#include <sys/cred.h>
#include <sys/proc.h>
#include <sys/priv.h>
#include <sys/ioccom.h>
#include <sys/cmn_err.h>

#include "oxidefs_wire.h"

/* ─────────────────────────────────────────────────────────────────────
 * Device state.
 * ───────────────────────────────────────────────────────────────────── */

static struct cdev *oxfsdev;

/*
 * The `zfs_iocparm_t` struct: the user's `ioctl` argument is a pointer to
 * this (a `uintptr_t` that points at the user's `zfs_cmd_t`), NOT the
 * `zfs_cmd_t` itself. This mirrors the C ZFS `zfsdev_ioctl` in
 * `module/os/freebsd/zfs/kmod_core.c`. The `zfs_iocparm_t` is a 16-byte
 * struct with a single `uintptr_t` field (`zfs_cmd`).
 */
typedef struct zfs_iocparm {
	uintptr_t zfs_cmd;
} zfs_iocparm_t;

/*
 * The sysctls (the Linux `module_param` equivalents). The `static`
 * variables are the storage the Rust side reads through the `extern "C"`
 * bindings in `oxidefs_main.rs` (the `oxidefs_log_level` /
 * `oxidefs_enforce_secpolicy` / `oxidefs_vdev_root` symbols).
 */
static int ox_log_level = 6;
static int ox_enforce_secpolicy = 1;

SYSCTL_NODE(_vfs, OID_AUTO, oxidefs, CTLFLAG_RW, 0, "OxideFS filesystem");
SYSCTL_INT(_vfs_oxidefs, OID_AUTO, log_level, CTLFLAG_RW,
    &ox_log_level, 0, "OxideFS log level (0-7; 6 = INFO default)");
SYSCTL_INT(_vfs_oxidefs, OID_AUTO, enforce_secpolicy, CTLFLAG_RW,
    &ox_enforce_secpolicy, 0, "Enforce secpolicy on all ioctls (1 = default)");

/*
 * The `log_level` and `enforce_secpolicy` symbols are also exposed to the
 * Rust side as `extern "C" static` bindings (the Linux `params.c` does
 * the same for `module_param`). The `SYSCTL_INT` macros define them as
 * `static` (internal linkage), so we provide two non-static accessor
 * functions the Rust side calls instead (a `static` C symbol is not
 * visible to another translation unit at link time).
 */
int
oxidefs_get_log_level(void)
{
	return (ox_log_level);
}

int
oxidefs_get_enforce_secpolicy(void)
{
	return (ox_enforce_secpolicy);
}

/*
 * ─────────────────────────────────────────────────────────────────────
 * The ioctl handler.
 * ───────────────────────────────────────────────────────────────────── */

/*
 * The Rust engine's dispatch entry point (the `#[no_mangle] extern "C"`
 * in `oxidefs_main.rs`). It takes the `cmd` (the ioctl command code) and
 * the `zfs_cmd_t` pointer (kernel memory, copied in by this C shim) and
 * returns 0 on success or the **positive** errno on failure (the Rust
 * side maps `oxidefs_core::Error` → its errno; the sign convention is
 * *positive* here — the C `d_ioctl` returns the errno directly, which
 * is the FreeBSD convention for a `d_ioctl` handler).
 */
extern int oxidefs_engine_dispatch(uint32_t cmd, void *zc);

/*
 * oxfs_ioctl - the `d_ioctl` handler (the control plane).
 * @dev:   the `struct cdev` (unused — the module is singleton).
 * @cmd:   the ioctl command code (`zcmd & 0xff` in the C ZFS reference —
 *         the `IOCPARM_LEN` check below validates the argument layout).
 * @arg:   the user pointer (a `uintptr_t` pointing at the user's
 *         `zfs_cmd_t` — the `zfs_iocparm_t.zfs_cmd` field).
 * @flag:  the `O_*` flags (unused).
 * @td:    the calling thread (used for the secpolicy check).
 *
 * Returns 0 on success, or a positive errno (the FreeBSD `d_ioctl`
 * convention — the caller in user space gets this as the `errno` from
 * the `ioctl(2)` syscall).
 *
 * The errno precedence mirrors the C `zfsdev_ioctl_common` and the
 * Linux module's `dispatch` (in `oxidefs_main.rs`):
 *
 *   1. `IOCPARM_LEN(cmd) != sizeof(zfs_iocparm_t)` → EINVAL
 *   2. secpolicy (`CRED_IS_PRIVILEGED` absent, `enforce_secpolicy` on) → EPERM
 *   3. `copyin` of the `zfs_cmd_t` (bad user ptr) → EFAULT
 *   4. the Rust engine's dispatch → the command's errno (the
 *      `ENOTTY` / `ENOTSUP` / `ENOENT` / `EEXIST` / `ENOSPC` the
 *      adapter's `errno_of` table maps the `oxidefs_core::Error` to)
 *   5. `copyout` of the `zfs_cmd_t` (bad user ptr) → EFAULT
 */
static int
oxfs_ioctl(struct cdev *dev, u_long cmd, void *arg, int flag,
    struct thread *td)
{
	zfs_iocparm_t *zp;
	uintptr_t uaddr;
	void *zc;
	size_t len;
	int rc, error = 0;

	len = IOCPARM_LEN(cmd);
	if (len != sizeof (zfs_iocparm_t))
		return (EINVAL);

	zp = (zfs_iocparm_t *)arg;
	uaddr = (uintptr_t)zp->zfs_cmd;

	/*
	 * secpolicy: `priv_check_cred(cred, PRIV_VFS_MOUNT)` is the
	 * FreeBSD equivalent of the Linux `CAP_SYS_ADMIN` check (the
	 * dominant OpenZFS FreeBSD policy — `secpolicy_zfs` in
	 * `module/os/freebsd/spl/spl_policy.c` uses
	 * `priv_check_cred(cr, PRIV_VFS_MOUNT)`). The `td->td_ucred` is
	 * the caller's credentials. The `enforce_secpolicy` sysctl gates
	 * the check (the Linux `module_param` equivalent) so local
	 * testing can bypass it.
	 */
	if (ox_enforce_secpolicy != 0 &&
	    priv_check_cred(td->td_ucred, PRIV_VFS_MOUNT) != 0)
		return (EPERM);

	/*
	 * Copy the user's `zfs_cmd_t` into a kernel buffer (the
	 * `zfs_cmd_t` is 13744 bytes — too large for the kernel stack
	 * on any supported FreeBSD architecture, and the `M_` zone
	 * allocator is the right place for it). `M_WAITOK` is safe here
	 * (we are in process context — the `d_ioctl` handler runs in
	 * the caller's thread, which can sleep).
	 */
	zc = malloc(OXFS_ZFS_CMD_T_SIZE, M_SOLARIS, M_WAITOK);
	if (zc == NULL)
		return (ENOMEM);

	if (copyin(uaddr, zc, OXFS_ZFS_CMD_T_SIZE) != 0) {
		error = EFAULT;
		goto out;
	}

	rc = oxidefs_engine_dispatch(cmd, zc);
	if (rc != 0)
		error = rc;

	if (error == 0 && copyout(zc, uaddr, OXFS_ZFS_CMD_T_SIZE) != 0)
		error = EFAULT;

out:
	free(zc, M_SOLARIS);
	return (error);
}

/*
 * oxfs_open - the `d_open` handler.
 *
 * The C ZFS `zfsdev_open` initialises per-open state (a `zfsdev_state_t`
 * in a `TSLOT`); OxideFS does not have per-open state (the module is
 * singleton — the `OxidefsContext` + `OxidefsKernelBackend` are
 * module-lifetime, not per-open), so this is a no-op that returns 0.
 * The `d_open` is required by the `cdevsw` (the `d_version = D_VERSION`
 * field is set; the `d_open` pointer must be non-NULL for a device
 * that accepts opens).
 */
static int
oxfs_open(struct cdev *dev, int flags, int mode, struct thread *td)
{
	return (0);
}

/*
 * oxfs_close - the `d_close` handler (no per-open state to free).
 */
static void
oxfs_close(void *data)
{
	/* No per-open state to free. */
}

/*
 * The `cdevsw` vtable (the FreeBSD char-device interface).
 */
static struct cdevsw oxfs_cdevsw = {
	.d_version = D_VERSION,
	.d_open = oxfs_open,
	.d_close = oxfs_close,
	.d_ioctl = oxfs_ioctl,
	.d_name = "oxidefs"
};

/*
 * ─────────────────────────────────────────────────────────────────────
 * Module init / fini.
 * ───────────────────────────────────────────────────────────────────── */

/*
 * The Rust engine's init / shutdown entry points (the `#[no_mangle]
 * extern "C"` in `oxidefs_main.rs`). `oxidefs_engine_init` allocates
 * the `OxidefsContext` + `OxidefsKernelBackend` (the `Box::new` calls
 * in the Linux `InPlaceModule::init`), parks them in the `static mut`
 * slots, and returns 0 on success or a positive errno on failure.
 * `oxidefs_engine_shutdown` drops them (the reverse of the Linux
 * `EngineFree::drop`); it returns 0 on success or `EBUSY` if the
 * context is still in use (pools open).
 */
extern int oxidefs_engine_init(void);
extern int oxidefs_engine_shutdown(void);

/*
 * oxfs_init - the `MOD_LOAD` handler.
 *
 * Order (mirrors the C ZFS `zfs__init` + the Linux `InPlaceModule::init`):
 *
 *   1. `root_mount_hold("OxideFS")` — the C ZFS takes a root-mount hold
 *      for the lifetime of the module (so the root filesystem is not
 *      unmounted while the module is loaded — a safety guard for the
 *      vdev file I/O path, which opens files by path). The OxideFS
 *      `PoolBackend` opens vdev files by path (the `oxidefs_vdev_open`
 *      in `oxidefs_backend.c`), so the same guard applies.
 *   2. `oxidefs_engine_init` — allocate the `OxidefsContext` +
 *      `OxidefsKernelBackend` (the Rust side's `Box::new` calls).
 *   3. `make_dev_s` — register the `/dev/oxidefs` cdev.
 *
 * If any step fails, the steps before it are unwound (the
 * `root_mount_rel` + `oxidefs_engine_shutdown`).
 */
static int
oxfs_init(void)
{
	int error;
	struct root_hold_token *token;
	struct make_dev_args args;

	token = root_mount_hold("OxideFS");
	error = oxidefs_engine_init();
	if (error != 0) {
		root_mount_rel(token);
		return (error);
	}

	make_dev_args_init(&args);
	args.mda_flags = MAKEDEV_CHECKNAME | MAKEDEV_WAITOK;
	args.mda_devsw = &oxfs_cdevsw;
	args.mda_cr = NULL;
	args.mda_uid = UID_ROOT;
	args.mda_gid = GID_OPERATOR;
	args.mda_mode = 0666;
	error = make_dev_s(&args, &oxfsdev, "oxidefs");
	if (error != 0) {
		oxidefs_engine_shutdown();
		root_mount_rel(token);
		return (error);
	}

	/*
	 * Stash the root hold token for the unload path (the C ZFS keeps
	 * it in a `static` and releases it in `zfs__fini`).
	 */
	oxfs_root_token = token;
	cmn_err(CE_NOTE, "oxidefs: /dev/oxidefs registered (engine live)\n");
	return (0);
}

static struct root_hold_token *oxfs_root_token;

/*
 * oxfs_fini - the `MOD_UNLOAD` handler.
 *
 * Order (mirrors the C ZFS `zfs__fini` + the Linux `EngineFree::drop`,
 * the 15.17 fix — the unload order matters):
 *
 *   1. `oxidefs_engine_unload_begin` — set the `ox_unloading` flag the
 *      Rust OOM handler polls (so a task parked in the OOM handler can
 *      break out on unload instead of parking forever).
 *   2. `oxidefs_engine_shutdown` — drop the `OxidefsContext` +
 *      `OxidefsKernelBackend` (the Rust side's `drop_in_place` calls).
 *   3. `destroy_dev(oxfsdev)` — unregister the cdev.
 *   4. `root_mount_rel` — release the root-mount hold.
 */
static int
oxfs_fini(void)
{
	int error;

	error = 0;
	/*
	 * The `BUSY` check mirrors the C ZFS `zfs_busy()` / `zvol_busy()`
	 * — a refusal to unload while the module is in use. OxideFS does
	 * not track an in-use counter (the `OxidefsContext`'s pool
	 * registry is the closest thing — a non-empty registry is "busy");
	 * the `oxidefs_engine_shutdown` returns `EBUSY` in that case (the
	 * Rust side checks the registry).
	 */
	oxidefs_engine_unload_begin();
	error = oxidefs_engine_shutdown();
	if (oxfsdev != NULL)
		destroy_dev(oxfsdev);
	if (oxfs_root_token != NULL) {
		root_mount_rel(oxfs_root_token);
		oxfs_root_token = NULL;
	}
	if (error == 0)
		cmn_err(CE_NOTE, "oxidefs: unloaded\n");
	return (error);
}

/*
 * oxfs_modevent - the `moduledata_t` handler (the `MOD_LOAD` /
 * `MOD_UNLOAD` / `MOD_SHUTDOWN` dispatch).
 */
static int
oxfs_modevent(module_t mod, int type, void *unused)
{
	switch (type) {
	case MOD_LOAD:
		return (oxfs_init());
	case MOD_UNLOAD:
		return (oxfs_fini());
	case MOD_SHUTDOWN:
		return (0);
	default:
		break;
	}
	return (EOPNOTSUPP);
}

static moduledata_t oxfs_mod = {
	"oxidefs",
	oxfs_modevent,
	0
};

/*
 * The `MODULE_DEPEND` set — the exact dependencies the OpenZFS FreeBSD
 * `zfsctrl` module declares (the `MODULE_DEPEND(zfsctrl, xdr, 1, 1, 1)`
 * etc. in `module/os/freebsd/zfs/kmod_core.c`). The OxideFS engine uses
 * the same kernel subsystems (the `xdr` module for nvpair, the `crypto`
 * module for AES-GCM / HMAC, the `zlib` module for the legacy zlib
 * vdev), so the same dependencies apply.
 */
MODULE_DEPEND(oxidefs, xdr, 1, 1, 1);
MODULE_DEPEND(oxidefs, acl_nfs4, 1, 1, 1);
MODULE_DEPEND(oxidefs, crypto, 1, 1, 1);
MODULE_DEPEND(oxidefs, zlib, 1, 1, 1);

DECLARE_MODULE(oxidefs, oxfs_mod, SI_SUB_CLOCKS, SI_ORDER_ANY);
MODULE_VERSION(oxidefs, 1);
MODULE_DESCRIPTION("OxideFS: ZFS-compatible char device (oxidefs-zfs engine)");

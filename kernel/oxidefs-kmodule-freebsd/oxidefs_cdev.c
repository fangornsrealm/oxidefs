/* SPDX-License-Identifier: GPL-2.0 */
/*
 * oxidefs_freebsd C shim — the FreeBSD kernel module shell.
 *
 * This is the companion to the Linux `kernel/oxidefs-kmodule/` module's
 * `params.c` + the parts of `backend.c` that register the device. On
 * FreeBSD the "module shell" is a single C file (the Linux `module!`
 * macro + misc-device registration live in the Rust `oxidefs_main.rs`;
 * here the C owns the device because the FreeBSD kernel's char-device
 * API — `cdevsw` / `make_dev_s` / `MODULE_DEPEND` / `DECLARE_MODULE` —
 * is C-only).
 *
 * What this file does:
 *
 *   1. Registers the `/dev/oxidefs` char device (`struct cdevsw` with
 *      `d_open` / `d_ioctl` / `d_name`, via `make_dev_s` +
 *      `destroy_dev`). The `d_ioctl` handler is the module's control
 *      plane.
 *
 *   2. Implements the **FreeBSD ZFS ioctl protocol** — the same two-
 *      level scheme the real OpenZFS FreeBSD port uses
 *      (`module/os/freebsd/zfs/kmod_core.c` `zfsdev_ioctl`):
 *
 *        - the client wraps the command as
 *          `_IOWR('Z', vecnum, zfs_iocparm_t)` (so `vecnum = cmd & 0xff`,
 *          `cmd & 0xff00 == 'Z' << 8 == 0x5a00`), and passes a
 *          `zfs_iocparm_t { zfs_ioctl_version; zfs_cmd (user ptr);
 *          zfs_cmd_size }` (24 bytes).
 *        - `sys_ioctl` copies that 24-byte wrapper into a kernel buffer
 *          (`M_IOCTLOPS`) and passes the *kernel* copy to `d_ioctl` as
 *          `data` — the handler dereferences it directly (no copyin of
 *          the wrapper), exactly as real ZFS does (`zp = (void *)arg`).
 *        - the handler `copyin`s the user's `zfs_cmd_t` (pointed to by
 *          `zp->zfs_cmd`) into a kernel buffer, runs the engine on it,
 *          and `copyout`s the result back to the same user address.
 *
 *      The Rust engine's dispatch table is indexed by the full command
 *      code (`0x5a00 + vecnum`, see `oxidefs_kmod_adapter`), so the
 *      handler reconstructs it as `OXFS_ZFS_IOC_FIRST + (cmd & 0xff)`.
 *
 *   3. The secpolicy gate: `priv_check_cred(td->td_ucred,
 *      PRIV_VFS_MOUNT)` — the FreeBSD equivalent of the Linux
 *      `CAP_SYS_ADMIN` check (the dominant OpenZFS FreeBSD policy,
 *      `secpolicy_zfs`). Gated by the `enforce_secpolicy` sysctl.
 *
 *   4. The sysctls (the Linux `module_param` equivalents), under
 *      `vfs.oxidefs`:
 *        `vfs.oxidefs.log_level`            (int, default 6)
 *        `vfs.oxidefs.enforce_secpolicy`    (int, default 1)
 *        `vfs.oxidefs.vdev_root`            (string, default "")
 *
 *      The `log_level` / `enforce_secpolicy` values are read by the
 *      Rust side through the accessor functions below (`SYSCTL_INT`
 *      storage is `static`, invisible to other translation units).
 *
 *   5. The `MOD_LOAD` / `MOD_UNLOAD` lifecycle: `oxfs_init` (register
 *      the cdev, then call the Rust `oxidefs_engine_init`) and
 *      `oxfs_fini` (the reverse — `oxidefs_engine_unload_begin`
 *      *first* (sets the `ox_unloading` flag the Rust OOM handler
 *      polls), then `oxidefs_engine_shutdown`, then `destroy_dev`).
 *      The unload order matters (the 15.17 fix carried over from the
 *      Linux module).
 *
 * NOTE: the earlier draft declared `MODULE_DEPEND` on `xdr` /
 * `acl_nfs4` / `crypto` / `zlib`. Those dependencies are unnecessary
 * (the module references none of their symbols — the engine implements
 * its own crypto in Rust), a required (`1,1,1`) dependency on `crypto`
 * would make the module unloadable on a kernel without the `crypto`
 * kld, and they would only add load-order constraints. This module
 * needs no other kld: everything it calls (`malloc`/`free`, `printf`,
 * `falloc_noinstall`, `vn_open_cred`, `fo_*`, `copyin`/`copyout`,
 * `sched_yield`, `kdb_backtrace`, `make_dev_s`/`destroy_dev`, the
 * `SYSCTL` machinery) is base kernel.
 */

#include <sys/param.h>
#include <sys/systm.h>
#include <sys/conf.h>
#include <sys/kernel.h>	/* SI_SUB_EXEC / SI_ORDER_ANY (the SYSINIT enum) */
#include <sys/malloc.h>
#include <sys/stat.h>
#include <sys/errno.h>
#include <sys/ucred.h>
#include <sys/proc.h>
#include <sys/priv.h>
#include <sys/sysctl.h>
#include <sys/module.h>
#include <sys/ioccom.h>

#include "oxidefs_wire.h"

MALLOC_DECLARE(M_OXIDEFS);	/* defined in `oxidefs_backend.c` */

/* ─────────────────────────────────────────────────────────────────────
 * Device state.
 * ───────────────────────────────────────────────────────────────────── */

static struct cdev *oxfsdev;

/*
 * The sysctls (the Linux `module_param` equivalents).
 */
static int ox_log_level = 6;
static int ox_enforce_secpolicy = 1;

/* `vdev_root` backing storage lives in `oxidefs_backend.c`
 * (`ox_vdev_root` — exposed via `oxidefs_vdev_root_path` /
 * `oxidefs_set_vdev_root`). We `extern` the backing buffer and register
 * a `SYSCTL_STRING` over it directly: the sysctl read/write handlers
 * (`sysctl_handle_string`) operate on the buffer, and the Rust side
 * (through `oxidefs_vdev_root_path`) always reads the same canonical
 * string. One storage, one source of truth. */
extern char ox_vdev_root[];

SYSCTL_NODE(_vfs, OID_AUTO, oxidefs, CTLFLAG_RW, 0, "OxideFS filesystem");
SYSCTL_INT(_vfs_oxidefs, OID_AUTO, log_level, CTLFLAG_RW,
    &ox_log_level, 0, "OxideFS log level (0-7; 6 = INFO default)");
SYSCTL_INT(_vfs_oxidefs, OID_AUTO, enforce_secpolicy, CTLFLAG_RW,
    &ox_enforce_secpolicy, 0, "Enforce secpolicy on all ioctls (1 = default)");
SYSCTL_STRING(_vfs_oxidefs, OID_AUTO, vdev_root, CTLFLAG_RW,
    ox_vdev_root, MAXPATHLEN, "Root directory for vdev files");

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
 * ─────────────────────────────────────────────────────────────────────
 */

/*
 * The Rust engine's dispatch entry point (the `#[no_mangle] extern "C"`
 * in `oxidefs_main.rs`). It takes the `cmd` (the **full** command code,
 * `0x5a00 + vecnum`) and the `zfs_cmd_t` pointer (kernel memory,
 * copied in by this C shim) and returns 0 on success or the **positive**
 * errno on failure (the FreeBSD `d_ioctl` convention — the value is
 * handed back to user space as `errno` from `ioctl(2)`).
 */
extern int oxidefs_engine_dispatch(uint32_t cmd, void *zc);

/*
 * oxfs_ioctl - the `d_ioctl` handler (the control plane).
 * @dev:   the `struct cdev` (unused — the module is singleton).
 * @cmd:   the wrapped command (`_IOWR('Z', vecnum, zfs_iocparm_t)`);
 *         `vecnum = cmd & 0xff`.
 * @arg:   the **kernel** copy of the user's `zfs_iocparm_t` (24 bytes)
 *         — `sys_ioctl` copyin'ed it (the `IOC_IN` bit is set in the
 *         client's command) into an `M_IOCTLOPS` buffer and passes it
 *         here; after the handler returns, `sys_ioctl` copyout's the
 *         same 24 bytes back to the user (`IOC_OUT` is also set).
 * @flag:  the `FREAD`/`FWRITE` flags (unused).
 * @td:    the calling thread (used for the secpolicy check).
 *
 * Returns 0 on success, or a positive errno.
 *
 * The errno precedence (mirroring C `zfsdev_ioctl_common`):
 *
 *   1. `IOCPARM_LEN(cmd) != sizeof(zfs_iocparm_t)` → EINVAL
 *   2. `zcmd & 0xff00 != OXFS_ZFS_IOC_FIRST` → ENOTTY
 *   3. secpolicy (`priv_check_cred` absent, `enforce_secpolicy` on) → EPERM
 *   4. `copyin` of the `zfs_cmd_t` (bad user ptr) → EFAULT
 *   5. the Rust engine's dispatch → the command's errno
 *   6. `copyout` of the `zfs_cmd_t` (bad user ptr) → EFAULT
 */
static int
oxfs_ioctl(struct cdev *dev, u_long cmd, caddr_t arg, int flag,
    struct thread *td)
{
	oxfs_zfs_iocparm_t *zp;
	uintptr_t uaddr;
	uint32_t zcmd;
	void *zc;
	int rc, error = 0;

	(void)dev;
	(void)flag;

	if (IOCPARM_LEN(cmd) != sizeof(oxfs_zfs_iocparm_t))
		return (EINVAL);

	/*
	 * `sys_ioctl` validated that the command carries the `IOC_IN` /
	 * `IOC_OUT` bits (the client used `_IOWR`) and copyin'ed the
	 * 24-byte `zfs_iocparm_t` into `arg`. Dereference it directly —
	 * exactly the real-ZFS `zfsdev_ioctl` pattern
	 * (`zp = (void *)arg`).
	 */
	zp = (oxfs_zfs_iocparm_t *)arg;
	zcmd = (uint32_t)cmd;

	/*
	 * The command group must be `'Z'` (`ZFS_IOC_FIRST = 'Z' << 8`);
	 * the low byte is the command number. Reconstruct the full
	 * command code the Rust dispatch table is indexed by.
	 */
	if (IOCGROUP(zcmd) != ('Z'))
		return (ENOTTY);
	zcmd = OXFS_ZFS_IOC_FIRST + (zcmd & 0xff);

	/*
	 * secpolicy: `priv_check_cred(cred, PRIV_VFS_MOUNT)` is the
	 * FreeBSD equivalent of the Linux `CAP_SYS_ADMIN` check (the
	 * dominant OpenZFS FreeBSD policy — `secpolicy_zfs` in
	 * `module/os/freebsd/spl/spl_policy.c`). The `enforce_secpolicy`
	 * sysctl gates the check (the Linux `module_param` equivalent)
	 * so local testing can bypass it.
	 */
	if (ox_enforce_secpolicy != 0 &&
	    priv_check_cred(td->td_ucred, PRIV_VFS_MOUNT) != 0)
		return (EPERM);

	uaddr = (uintptr_t)zp->zfs_cmd;
	if (uaddr == 0)
		return (EINVAL);

	/*
	 * Copy the user's `zfs_cmd_t` into a kernel buffer (the
	 * `zfs_cmd_t` is 13744 bytes — too large for the stack; the
	 * `M_` zone allocator is the right place for it). `M_WAITOK` is
	 * safe here (the `d_ioctl` handler runs in the caller's thread,
	 * which can sleep). Trust `zp->zfs_cmd_size` only as a sanity
	 * bound: we always copy the canonical `OXFS_ZFS_CMD_T_SIZE`
	 * (the wire contract — both ends must agree on the layout).
	 */
	zc = malloc(OXFS_ZFS_CMD_T_SIZE, M_OXIDEFS, M_WAITOK);
	if (zc == NULL)
		return (ENOMEM);

	if (copyin((void *)uaddr, zc, OXFS_ZFS_CMD_T_SIZE) != 0) {
		error = EFAULT;
		goto out;
	}

	rc = oxidefs_engine_dispatch(zcmd, zc);
	if (rc != 0)
		error = rc;

	if (error == 0 && copyout(zc, (void *)uaddr, OXFS_ZFS_CMD_T_SIZE) != 0)
		error = EFAULT;

out:
	free(zc, M_OXIDEFS);
	return (error);
}

/*
 * oxfs_open - the `d_open` handler.
 *
 * The C ZFS `zfsdev_open` initialises per-open state (a `zfsdev_state_t`);
 * OxideFS does not have per-open state (the module is singleton — the
 * `OxidefsContext` + `OxidefsKernelBackend` are module-lifetime, not
 * per-open), so this is a no-op that returns 0.
 */
static int
oxfs_open(struct cdev *dev, int flags, int mode, struct thread *td)
{
	(void)dev;
	(void)flags;
	(void)mode;
	(void)td;
	return (0);
}

/*
 * The `cdevsw` vtable (the FreeBSD char-device interface). `d_close` is
 * omitted (as in the real ZFS `zfs_cdevsw`): there is no per-open state
 * to free, and the `d_close_t` signature in 15.x changed relative to the
 * older `void (void *)` form the earlier draft used.
 */
static struct cdevsw oxfs_cdevsw = {
	.d_version = D_VERSION,
	.d_open = oxfs_open,
	.d_ioctl = oxfs_ioctl,
	.d_name = "oxidefs"
};

/*
 * ─────────────────────────────────────────────────────────────────────
 * Module init / fini.
 * ─────────────────────────────────────────────────────────────────────
 */

extern int oxidefs_engine_init(void);
extern int oxidefs_engine_shutdown(void);
extern void oxidefs_engine_unload_begin(void);
extern int  oxidefs_deep_workqueue_init(void);
extern void oxidefs_deep_workqueue_destroy(void);
extern int  oxidefs_deep_worker_count(void);
extern int  oxidefs_sync_workqueue_init(void);
extern void oxidefs_sync_workqueue_destroy(void);

/*
 * oxfs_init - the `MOD_LOAD` handler.
 *
 * Order (mirrors the C ZFS `zfs__init` + the Linux `InPlaceModule::init`):
 *
 *   1. `root_mount_hold("OxideFS")` — the C ZFS takes a root-mount hold
 *      for the lifetime of the module (a safety guard for the vdev file
 *      I/O path, which opens files by path). The OxideFS `PoolBackend`
 *      opens vdev files by path (`oxidefs_vdev_open` in
 *      `oxidefs_backend.c`), so the same guard applies.
 *   2. `make_dev_s` — register the `/dev/oxidefs` cdev.
 *   3. `oxidefs_engine_init` — allocate the `OxidefsContext` +
 *      `OxidefsKernelBackend` (the Rust side's `Box::new` calls).
 *   4. `oxidefs_deep_workqueue_init` — create the deep-worker pool (the
 *      15.18 seam: the engine's deep callee chains run on these worker
 *      threads' fresh 8 KiB kernel stacks, not the caller's). Eagerly
 *      built at load (no lazy init — a static uninitialized mutex
 *      would be a kernel corruption bug); the module refuses to load
 *      if the pool cannot be created (a missing deep worker would let
 *      the engine's deep paths self-deadlock).
 *
 * If a later step fails, the steps before it are unwound.
 */
static struct root_hold_token *oxfs_root_token;

static int
oxfs_init(void)
{
	int error;
	struct make_dev_args args;

	oxfs_root_token = root_mount_hold("OxideFS");

	make_dev_args_init(&args);
	args.mda_flags = MAKEDEV_CHECKNAME | MAKEDEV_WAITOK;
	args.mda_devsw = &oxfs_cdevsw;
	args.mda_cr = NULL;
	args.mda_uid = UID_ROOT;
	args.mda_gid = GID_OPERATOR;
	args.mda_mode = 0666;
	error = make_dev_s(&args, &oxfsdev, "oxidefs");
	if (error != 0) {
		if (oxfs_root_token != NULL) {
			root_mount_rel(oxfs_root_token);
			oxfs_root_token = NULL;
		}
		return (error);
	}

	error = oxidefs_engine_init();
	if (error != 0) {
		destroy_dev(oxfsdev);
		oxfsdev = NULL;
		if (oxfs_root_token != NULL) {
			root_mount_rel(oxfs_root_token);
			oxfs_root_token = NULL;
		}
		return (error);
	}

	/* The deep-worker pool (the 15.18 seam). Eager init at load —
	 * the engine's deep callee chains (open/sync/zio/child-zio) run
	 * on these workers' fresh 8 KiB kernel stacks, so the ioctl
	 * thread's own 8 KiB stack never sees them (the 2026-12-20
	 * double-fault class). A pool-creation failure is a hard
	 * load failure: unwinding now rather than self-deadlocking on
	 * the first deep dispatch later. */
	error = oxidefs_deep_workqueue_init();
	if (error != 0) {
		printf("oxidefs: FATAL — deep-worker pool init failed "
		    "(%d); refusing to load\n", error);
		oxidefs_engine_shutdown();
		destroy_dev(oxfsdev);
		oxfsdev = NULL;
		if (oxfs_root_token != NULL) {
			root_mount_rel(oxfs_root_token);
			oxfs_root_token = NULL;
		}
		return (error);
	}

	/* The sync-worker pool (the 2026-12-20 stack-frame class, the
	 * `dp_sync_taskq` equivalent): the `Spa::sync` deep body
	 * (`DslPool::sync → write_dataset → DslExecutor → Objset / Dnode
	 * → ArcCache`, 10–17 KiB of chain) runs on its fresh 8 KiB
	 * worker stack, so the ioctl thread's own 8 KiB stack only pays
	 * the dispatch + wait frame. Same load-failure contract as the
	 * deep pool: a missing sync worker would let the engine's sync
	 * paths self-deadlock on a single busy worker, so a pool-creation
	 * failure is a hard load failure. */
	error = oxidefs_sync_workqueue_init();
	if (error != 0) {
		printf("oxidefs: FATAL — sync-worker pool init failed "
		    "(%d); refusing to load\n", error);
		oxidefs_deep_workqueue_destroy();
		oxidefs_engine_shutdown();
		destroy_dev(oxfsdev);
		oxfsdev = NULL;
		if (oxfs_root_token != NULL) {
			root_mount_rel(oxfs_root_token);
			oxfs_root_token = NULL;
		}
		return (error);
	}

	printf("oxidefs: /dev/oxidefs registered (engine live, "
	    "%d deep workers, 1 sync worker)\n",
	    oxidefs_deep_worker_count());
	return (0);
}

/*
 * oxfs_fini - the `MOD_UNLOAD` handler.
 *
 * Order (mirrors the C ZFS `zfs__fini` + the Linux `EngineFree::drop`,
 * the 15.17 fix — the unload order matters):
 *
 *   1. `oxidefs_engine_unload_begin` — set the `ox_unloading` flag the
 *      Rust OOM handler polls (so a task parked in the OOM handler can
 *      break out on unload instead of parking forever).
 *   2. `oxidefs_deep_workqueue_destroy` — flush + destroy the deep
 *      worker pool (the 15.18 teardown, before the pools / ctx are
 *      dropped — `taskqueue_free` drains in-flight deep work, so no
 *      worker can still be running an engine trampoline that references
 *      the `OxidefsContext` / pool we are about to free).
 *   3. `oxidefs_engine_shutdown` — drop the `OxidefsContext` +
 *      `OxidefsKernelBackend` (returns `EBUSY` if pools are still open).
 *   4. `destroy_dev(oxfsdev)` — unregister the cdev (only if the engine
 *      shutdown succeeded; a `EBUSY` means the module is in use and the
 *      device must stay for the pending work).
 *   5. `root_mount_rel` — release the root-mount hold.
 */
static int
oxfs_fini(void)
{
	int error;

	oxidefs_engine_unload_begin();
	/* Order: sync pool *before* deep pool (the sync worker may be in
	 * a cross-pool wait on the deep pool's `Zio::execute` at unload;
	 * `taskqueue_free` drains in-flight sync work first, so by the
	 * time the deep pool is freed no worker can reference it). */
	oxidefs_sync_workqueue_destroy();
	oxidefs_deep_workqueue_destroy();
	error = oxidefs_engine_shutdown();
	if (error == 0) {
		if (oxfsdev != NULL) {
			destroy_dev(oxfsdev);
			oxfsdev = NULL;
		}
		if (oxfs_root_token != NULL) {
			root_mount_rel(oxfs_root_token);
			oxfs_root_token = NULL;
		}
		printf("oxidefs: unloaded\n");
	}
	return (error);
}

/*
 * oxfs_modevent - the `moduledata_t` handler (the `MOD_LOAD` /
 * `MOD_UNLOAD` / `MOD_SHUTDOWN` dispatch).
 */
static int
oxfs_modevent(module_t mod, int type, void *unused)
{
	(void)mod;
	(void)unused;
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

DECLARE_MODULE(oxidefs, oxfs_mod, SI_SUB_EXEC, SI_ORDER_ANY);
MODULE_VERSION(oxidefs, 1);
/* NOTE: there is no `MODULE_DESCRIPTION` on FreeBSD (that is a Linux
 * `module!` macro). The module's description is the `FEATURE(...)` string
 * or the `MODULE_DEPEND`/`MODULE_METADATA` records; the real OpenZFS
 * FreeBSD port uses `FEATURE(zfs, "OpenZFS support")`. We carry no
 * load-bearing description here. */

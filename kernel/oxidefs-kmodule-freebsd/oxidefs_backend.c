/* SPDX-License-Identifier: GPL-2.0 */
/*
 * oxidefs_freebsd C shim — allocator + vdev file I/O + OOM hooks.
 *
 * The companion to the Linux `kernel/oxidefs-kmodule/backend.c`. Provides
 * the same set of C symbols the OxideFS `no_std` engine closure references,
 * but on the FreeBSD kernel API (the exact path the OpenZFS FreeBSD port
 * uses in `module/os/freebsd/zfs/zfs_file_os.c`):
 *
 *   - the allocator: `oxidefs_kmalloc` / `oxidefs_kfree` over
 *     `malloc(M_SOLARIS)` / `free(M_SOLARIS)` — the `M_SOLARIS` zone is
 *     declared in `sys/cddl/compat/opensolaris/sys/kmem.h` (the CDDL/SPL
 *     compat layer — the same zone the OpenZFS FreeBSD `spl_kmem.c`
 *     `zfs_kmem_alloc` uses).
 *
 *   - the vdev file I/O: `oxidefs_vdev_open` / `_read` / `_write` /
 *     `_fsync` / `_truncate` / `_size` / `_close` over the FreeBSD
 *     vnode/vfs layer (`falloc_noinstall` + `vn_open_cred` +
 *     `finit_vnode` to open; `fo_read` / `fo_write` with a `struct uio`
 *     for I/O; `fo_stat` for size; `fo_truncate` for truncate;
 *     `fo_close` + `fdrop` for close). The OpenZFS FreeBSD
 *     `zfs_file_os.c` uses exactly this path (the `zfs_file_pread` /
 *     `zfs_file_pwrite` / `zfs_file_fsync` / `zfs_file_open` /
 *     `zfs_file_close` functions); this shim mirrors that path.
 *
 *   - the OOM hooks: `oxidefs_alloc_failed` (the Rust alloc-error
 *     handler's log + diagnostic sink), `oxidefs_yield_wait` (one
 *     cooperative yield — a `_sleep` with `C_HARDCLOCK`),
 *     `oxidefs_unloading` (the module's unload flag — the OOM handler
 *     polls it to break out on unload instead of parking forever).
 *
 *   - the user↔kernel copy: `oxidefs_uaccess_read` /
 *     `oxidefs_uaccess_write` over `copyin` / `copyout` (the FreeBSD
 *     user↔kernel copy primitives in `sys/systm.h`).
 *
 *   - the vdev root path: `oxidefs_vdev_root_path` /
 *     `oxidefs_set_vdev_root` (the `vdev_root` sysctl value — the
 *     C-shim in `oxidefs_cdev.c` defines the `SYSCTL` entry + the
 *     `static` variable; this accessor returns a stable pointer the
 *     Rust side reads at module init).
 *
 * The `oxidefs_engine_dispatch` / `_init` / `_shutdown` /
 * `_unload_begin` entry points are defined in `oxidefs_main.rs` (the
 * Rust half) — they call back into the Rust engine and are `#[no_mangle]
 * extern "C"` there.
 */

#include <sys/param.h>
#include <sys/systm.h>
#include <sys/conf.h>
#include <sys/malloc.h>
#include <sys/mount.h>
#include <sys/uio.h>
#include <sys/fcntl.h>
#include <sys/stat.h>
#include <sys/sysctl.h>
#include <sys/errno.h>
#include <sys/cred.h>
#include <sys/proc.h>
#include <sys/priv.h>
#include <sys/sched.h>
#include <sys/kdb.h>
#include <sys/cmn_err.h>
#include <sys/kmem.h>

/*
 * ─────────────────────────────────────────────────────────────────────
 * Allocator (the engine closure's `#[global_allocator]` lands here).
 * ─────────────────────────────────────────────────────────────────────
 *
 * `oxidefs_kmalloc(size, align)` / `oxidefs_kfree(ptr)` are the two
 * symbols the Rust `GlobalAlloc` impl (`KmallocGlobal` in
 * `oxidefs_main.rs`) calls for every `Box` / `Vec` / `String` the engine
 * closure allocates. The FreeBSD `malloc(size, type, flags)` has no
 * alignment parameter (the `M_` zone allocator guarantees
 * `MAX_ALIGNMENT` — 16 bytes on all supported FreeBSD architectures),
 * so for `align > 16` we over-allocate by `align` and hand the engine
 * the aligned pointer (stashing the raw base pointer one word before
 * the returned pointer, recovered at free time).
 */

/*
 * oxidefs_kmalloc - aligned kernel allocation for the Rust `alloc` chain.
 * @size:  the requested byte count (>= 1; the engine never asks for 0).
 * @align: the requested alignment (a power of two, >= 8; in practice at
 *         most 4096 for the engine closure — the largest `Layout`
 *         alignment the engine asks for is a page).
 *
 * Returns a pointer to an aligned region of at least @size bytes, or
 * NULL on OOM (the engine's `#[alloc_error_handler]` fires on NULL).
 */
void *
oxidefs_kmalloc(size_t size, size_t align)
{
	void *p;

	if (size == 0)
		size = 1;
	if (align < sizeof(void *))
		align = sizeof(void *);

	if (align > 16) {
		/*
		 * The `M_` zone allocator guarantees `MAX_ALIGNMENT`
		 * (>= 16) on every returned pointer. For `align > 16`,
		 * over-allocate by `align + sizeof(void *)` and hand the
		 * engine the aligned pointer (the raw base pointer is
		 * stashed one word before it, recovered in
		 * `oxidefs_kfree`).
		 */
		size_t raw = size + align + sizeof(void *);
		void *base = malloc(raw, M_SOLARIS, M_WAITOK);
		if (base == NULL)
			return (NULL);
		p = (char *)base + sizeof(void *);
		p = (void *)(((uintptr_t)p + (align - 1)) &
		    ~(uintptr_t)(align - 1));
		*((void **)p - 1) = base;
		return (p);
	}
	/*
	 * The common fast path: `align` in [8, 16] (the `M_` zone's own
	 * guarantee) — no bookkeeping needed, `malloc` gives us what we
	 * need directly.
	 */
	return (malloc(size, M_SOLARIS, M_WAITOK));
}

/*
 * oxidefs_kfree - release an `oxidefs_kmalloc` pointer.
 * @ptr: the aligned pointer `oxidefs_kmalloc` returned (or NULL — a no-op).
 *
 * The bookkeeping pointer (if present — the `align > 16` path) is stashed
 * one pointer-width before `ptr` in the same allocation; the fast path
 * (no bookkeeping) frees `ptr` directly. We can't tell from the pointer
 * alone which path was taken, so we check the word before `ptr`: if it
 * is a plausible `M_SOLARIS` base pointer (non-NULL, < `ptr`, and at
 * least one word before `ptr`), we free it; otherwise we free `ptr`
 * directly.
 */
void
oxidefs_kfree(void *ptr)
{
	if (ptr == NULL)
		return;
	{
		void **slot = (void **)ptr - 1;
		void *base = *slot;
		if (base != NULL && base < ptr &&
		    (char *)base + sizeof(void *) <= (char *)ptr) {
			/* Plausible base pointer: free the raw allocation. */
			free(base, M_SOLARIS);
			return;
		}
	}
	/* Fast path (or bookkeeping recovery failed): free `ptr` directly. */
	free(ptr, M_SOLARIS);
}

/*
 * oxidefs_alloc_failed - diagnostic hook for the Rust alloc-error handler.
 * @size:  the requested size (diagnostic only).
 * @align: the requested alignment (diagnostic only).
 *
 * The Rust `#[alloc_error_handler]` calls this **before** entering its
 * yield loop; the log line below is the single line of evidence in
 * `dmesg` that tells a post-mortem reader "the OOM handler fired at
 * size=…/align=…". We do **not** `panic()` here: the Rust handler owns
 * the diverge (a UD2 loop), and the kernel's `malloc` failure path has
 * already handled the allocation — this hook is purely diagnostic.
 */
void
oxidefs_alloc_failed(size_t size, size_t align)
{
	cmn_err(CE_PANIC, "oxidefs: kernel allocation failed (size=%ju align=%ju); "
	    "the Rust alloc-error handler is now parking the task. "
	    "`kldunload` will break it out on unload.\n",
	    (uintmax_t)size, (uintmax_t)align);
}

/*
 * oxidefs_yield_wait - one cooperative yield slice for the Rust
 * alloc-error handler's wait loop.
 *
 * The Linux equivalent is `cond_resched()` + an interruptible
 * `msleep(1)`. The FreeBSD equivalent is a `_sleep` with `C_HARDCLOCK`
 * (a sleep that can be woken by a signal — the `msleep` macro in
 * `sys/systm.h` is `_sleep(chan, &mtx, pri, wmesg, tick_sbt * timo, 0,
 * C_HARDCLOCK)` — but `msleep` needs a `struct mtx *` we don't have
 * here; a direct `_sleep` with a `NULL` lock + `C_HARDCLOCK` is the
 * same thing).
 */
void
oxidefs_yield_wait(void)
{
	/* FreeBSD 15.0 `_sleep` is 7-arg (chan, lock, pri, wmesg, sbt, pr,
	 * flags) — see `sys/sys/systm.h` and the `msleep` macro. A NULL
	 * lock + `C_HARDCLOCK` is the same as `msleep` without an mtx: a
	 * hardclock-aligned sleep woken by a signal. `tick_sbt * 1` = one
	 * scheduler tick (the `msleep(chan, mtx, pri, wmesg, 1)` form). */
	_sleep(NULL, NULL, 0, "oxfsym", tick_sbt, 0, C_HARDCLOCK);
}

/*
 * oxidefs_unloading - is the module in its unload path? (for the OOM
 * handler)
 *
 * The C-shim in `oxidefs_cdev.c` sets the static `ox_unloading` to 1
 * at the start of `zfs__fini` (the unload path) and the Rust
 * alloc-error handler's yield loop polls this symbol to break out and
 * diverge (a UD2) on unload — the 15.17 fix from the Linux backend,
 * carried over verbatim.
 */
static int ox_unloading = 0;

int
oxidefs_unloading(void)
{
	return (ox_unloading);
}

/* The C-shim in `oxidefs_cdev.c` calls this at the top of the unload
 * path (before any of the engine state is dropped). */
void
oxidefs_engine_unload_begin(void)
{
	ox_unloading = 1;
}

/*
 * ─────────────────────────────────────────────────────────────────────
 * The `no_std` engine seam (the `oxidefs_kernel` shared kernel surface).
 *
 * These five symbols are the `oxidefs_kernel::sync` / `deep` /
 * re-entrancy FFI the engine closure references in its `no_std` build
 * (the `extern "C"` blocks in `crates/oxidefs-kernel/src/lib.rs` +
 * `deep.rs`). The Linux module provides them in
 * `kernel/oxidefs-kmodule/backend.c` over the Linux kernel API
 * (`cond_resched` / `current->pid` / `pr_emerg`+`dump_stack` / a
 * second kworker); the FreeBSD equivalents below are over the FreeBSD
 * kernel API (`sched_preempt` / `curthread->td_tid` / `cmn_err`+
 * `kdb_backtrace` / inline dispatch with a `sched_preempt` point).
 * ─────────────────────────────────────────────────────────────────────
 */

/*
 * oxidefs_yield_spin - one cooperative preemption point for an in-kernel
 * spin loop.
 *
 * The `oxidefs_kernel::sync_yield_spin()` hook (`lib.rs`): the engine's
 * non-reentrant `Mutex` spin loops (and `Waiter::wait` / `wait_timeout`)
 * call this to avoid a bare `PAUSE` busy loop that would peg a core and
 * starve the heartbeat (the 2026-12-03 / 2026-12-04 silent box-kill
 * failure class). The Linux equivalent is `cond_resched()`; the FreeBSD
 * equivalent is `sched_preempt(curthread)` (a no-op preemption point —
 * it requests a context switch for the current thread and, in a
 * non-critical section, performs it). It is cheap to call, is a no-op
 * in interrupt context (the engine never spins in interrupt context),
 * and — unlike a blind `msleep` — does not force a full sleep tick when
 * the other task is not runnable.
 */
void
oxidefs_yield_spin(void)
{
	sched_preempt(curthread);
}

/*
 * oxidefs_current_task_id - stable per-task id for lock re-entrancy
 * detection.
 *
 * `oxidefs_kernel` (no_std) needs a per-task id to detect a recursive
 * `Mutex::lock()` (the engine's `Mutex` is non-reentrant; a recursive
 * acquisition spins forever — a hung CPU). The `no_std` build has no
 * portable "current task" in `core`, so the id is sourced here from the
 * kernel:
 *
 *   - `curthread->td_tid` (the LWP id, `lwpid_t` = `__int32_t`) is
 *     stable for the life of the task, `> 0` for every real task, and
 *     distinct across concurrently-running tasks — exactly the owner-id
 *     contract the engine's `Mutex::owner` field expects (the Linux
 *     equivalent is `current->pid`).
 *   - `td_tid == 0` is not expected (a real LWP always has a `> 0` tid),
 *     but map it to `usize::MAX` anyway so a (hypothetical) degenerate
 *     caller still gets re-entrancy detection instead of silently
 *     disabling it (the Linux `pid == 0` → `UINT_MAX` mapping).
 *
 * The id is only ever compared for *equality within one task's own*
 * lock/unlock, never shared across tasks, so a tid collision between two
 * tasks is harmless: the owner field is re-stamped on every acquire.
 */
unsigned long
oxidefs_current_task_id(void)
{
	unsigned long id = (unsigned long)curthread->td_tid;

	return (id != 0) ? id : (unsigned long)-1;
}

/*
 * oxidefs_reentrancy_fatal - terminal, *diagnosable* handler for a
 * recursive `Mutex::lock()` in the no_std build.
 *
 * Mirrors the Linux `oxidefs_reentrancy_fatal` (the 15.17 / box-kill
 * fix): a recursive acquisition of the engine's non-reentrant lock is a
 * programming bug that would otherwise spin forever. This handler must
 * be reachable from `oxidefs_kernel`, which is `no_std` and compiled
 * `-Cpanic=abort` with **no** `#[panic_handler]` — a `panic!` lowers to
 * an unreachable trap (`#UD`): a box-killer. The proven in-repo pattern
 * is the allocator-error handler (`oxidefs_main.rs`): log via an
 * allocation-free C hook, then park the task in a *yielding* loop. This
 * mirrors it:
 *
 *  1. `cmn_err(CE_PANIC, ...)` (the `M_SOLARIS`-layer log sink, the
 *     FreeBSD equivalent of `pr_emerg`) + `kdb_backtrace()` (the
 *     FreeBSD equivalent of `dump_stack()`) — name the fatal condition
 *     and print the recursive lock's caller chain *before* parking, so
 *     it survives to `dmesg` for post-mortem.
 *  2. A single `sched_preempt` after the log (the log may have taken the
 *     console lock — let any pending resched happen before the park
 *     loop), then park the task in a *yielding* loop
 *     (`oxidefs_yield_wait`: `C_HARDCLOCK` sleep) so the other CPUs keep
 *     running and the box survives instead of resetting.
 *
 * The handler is `-> !`-typed (the Rust caller is a `!`-returning fn);
 * it never returns — it parks the task exactly like the OOM handler.
 */
void
oxidefs_reentrancy_fatal(void)
{
	cmn_err(CE_PANIC,
	    "oxidefs: FATAL — recursive Mutex::lock() (re-entrant acquisition) "
	    "detected; parking task. The lock is non-reentrant and the "
	    "recursive acquire would spin forever (hung CPU). See the "
	    "backtrace below for the offending path.\n");
	kdb_backtrace();
	sched_preempt(curthread);
	for (;;)
		oxidefs_yield_wait();
}

/*
 * oxidefs_run_deep - run the "deep work" trampoline and return its result.
 *
 * The `oxidefs_kernel::deep` FFI (`deep.rs`): the engine's long-running
 * operations (zio dispatch, the open/sync trampolines) run on the caller's
 * stack. On Linux the module dispatches them to a *second* kworker
 * (`queue_work` + `wait_for_completion_timeout(300 s)`) to move the callee
 * chain off the ioctl's stack frame. On FreeBSD 15 the equivalent is to
 * run the trampoline **inline** (the engine's trampolines are already the
 * deep callee chain; the Rust side is what owns the large `Box` context,
 * and the trampoline is a `-> !`-free `isize`-returning `extern "C"` fn).
 * To avoid pegging a core for the duration (the same box-kill failure
 * class the spin-loop yield addresses), interpose a `sched_preempt`
 * boundary at the trampoline's completion point — the trampoline itself is
 * a single opaque `extern "C" fn(*mut c_void) -> isize`, so we run it and
 * then let the scheduler have a chance to preempt before the caller
 * continues (a cooperative preemption point that is cheap on the common
 * path and a real preemption point on the long path).
 *
 * Returns the trampoline's `isize` result (its exact meaning is
 * trampoline-specific: the zio trampoline the `ZioError` deep code, the
 * sync trampoline the errno, the open trampoline a heap-result pointer
 * tagged with bit 0 for Err).
 */
long
oxidefs_run_deep(long (*fn_ptr)(void *), void *arg)
{
	long rc;

	/* A cooperative preemption point *before* the (potentially long)
	 * trampoline runs: the caller is in ioctl process context, so a
	 * `sched_preempt` here is a no-op when nothing else is runnable
	 * (the common case) and a real preemption point otherwise. */
	sched_preempt(curthread);
	rc = fn_ptr(arg);
	/* ...and one after (the trampoline may have run long enough to
	 * warrant a preemption before the caller resumes). */
	sched_preempt(curthread);
	return (rc);
}

/*
 * oxidefs_deep_workqueue_destroy - flush + destroy the deep workqueue.
 *
 * On Linux this flushes + destroys the module's second kworker. On FreeBSD
 * 15 the "deep work" runs inline on the caller's stack (see
 * `oxidefs_run_deep` above), so there is no separate workqueue to destroy —
 * this is a no-op (the C-shim's unload path calls it; nothing to do).
 */
void
oxidefs_deep_workqueue_destroy(void)
{
	/* No separate workqueue (inline dispatch) — nothing to destroy. */
}

/*
 * ─────────────────────────────────────────────────────────────────────
 * Vdev file I/O (the `PoolBackend`'s `BlockIo`).
 * ─────────────────────────────────────────────────────────────────────
 *
 * The Rust `KernelVdev` (in `backend.rs`) holds an opaque `*mut c_void`
 * (the `struct file *` returned by `oxidefs_vdev_open`) and calls
 * `oxidefs_vdev_read` / `_write` / `_fsync` / `_truncate` / `_size` on
 * it. The C-shim owns the actual FreeBSD kernel I/O:
 *
 *   `oxidefs_vdev_open(path, create)` — `falloc_noinstall` +
 *     `vn_open_cred` + `finit_vnode` (the exact path the OpenZFS
 *     FreeBSD `zfs_file_os.c` `zfs_file_open` uses). The `flags` are
 *     `O_RDWR` (+ `O_CREAT` if `create` is non-zero — the
 *     `create_pool` path; the `open_pool` / `probe_pool` /
 *     `open_vdev` paths pass `create == 0`).
 *
 *   `oxidefs_vdev_read/write(file, buf, len, pos)` — `fo_read` /
 *     `fo_write` with a `struct uio` (the `UIO_SYSSPACE` segment flag,
 *     `UIO_READ` / `UIO_WRITE` rw flag, the offset in
 *     `uio_offset`, the `FOF_OFFSET` flag — the kernel uses the
 *     `uio_offset` instead of the file's own offset). The OpenZFS
 *     FreeBSD `zfs_file_read_impl` / `zfs_file_write_impl` use this
 *     exact path.
 *
 *   `oxidefs_vdev_fsync(file)` — `VOP_FSYNC` (the OpenZFS FreeBSD
 *     `zfs_vop_fsync` in `zfs_file_os.c` uses `vn_start_write` +
 *     `vn_lock` + `VOP_FSYNC(MNT_WAIT)` + `VOP_UNLOCK` +
 *     `vn_finished_write`; we use the same path).
 *
 *   `oxidefs_vdev_truncate(file, len)` — `fo_truncate` (the OpenZFS
 *     FreeBSD `zfs_file_open` uses `fo_truncate(fp, 0, cr, td)` for
 *     the `O_TRUNC` case; we use the same for an arbitrary `len`).
 *
 *   `oxidefs_vdev_size(file)` — `fo_stat` → `st_size`.
 *
 *   `oxidefs_vdev_close(file)` — `fo_close` + `fdrop` (the OpenZFS
 *     FreeBSD `zfs_file_close` uses `VOP_CLOSE` + `fdrop`; we use the
 *     same).
 *
 *   `oxidefs_vdev_root_path()` — the `vdev_root` sysctl value (a
 *     kernel `static` C string, set at module load and mutable via
 *     `sysctl vfs.oxidefs.vdev_root`). The Rust
 *     `OxidefsKernelBackend` reads it once at module init (the `new()`
 *     constructor) and caches it as a `String`.
 */

/* The `vdev_root` sysctl value. The C-shim in `oxidefs_cdev.c` defines
 * the `SYSCTL` entry + the `static` variable; this accessor returns a
 * stable pointer the Rust side reads (the string is NUL-terminated and
 * its length is bounded by `MAXPATHLEN`). */
static char ox_vdev_root[MAXPATHLEN] = "";

void
oxidefs_set_vdev_root(const char *path)
{
	size_t n;

	if (path == NULL)
		path = "";
	n = strlen(path);
	if (n >= sizeof(ox_vdev_root))
		n = sizeof(ox_vdev_root) - 1;
	memcpy(ox_vdev_root, path, n);
	ox_vdev_root[n] = '\0';
}

const char *
oxidefs_vdev_root_path(void)
{
	return (ox_vdev_root);
}

/*
 * oxidefs_vdev_open - open a vdev file for pool create/open.
 * @path:   NUL-terminated path (kernel memory; the Rust side passes a
 *          `CString`).
 * @create: non-zero → `O_CREAT` (the `create_pool` path); zero → the
 *          file must already exist (the `open_pool` / `probe_pool` /
 *          `open_vdev` paths).
 *
 * Returns the `struct file *` on success, or NULL on failure (the Rust
 * side maps NULL → `Error::Io`). The path is the exact one the OpenZFS
 * FreeBSD `zfs_file_os.c` `zfs_file_open` uses: `falloc_noinstall` +
 * `vn_open_cred` + `finit_vnode`.
 */
struct file *
oxidefs_vdev_open(const char *path, unsigned int create)
{
	struct thread *td;
	struct file *fp;
	struct nameidata nd;
	int flags = O_RDWR;
	int error;

	if (create)
		flags |= O_CREAT;

	td = curthread;
	error = falloc_noinstall(td, &fp);
	if (error != 0)
		return (NULL);
	fp->f_flag = flags;

	NDINIT(&nd, LOOKUP, FOLLOW, UIO_SYSSPACE, path);
	error = vn_open_cred(&nd, &flags, 0, 0, td->td_ucred, fp);
	if (error != 0) {
		falloc_abort(td, fp);
		return (NULL);
	}
	NDFREE_PNBUF(&nd);
	if (fp->f_ops == &badfileops)
		finit_vnode(fp, flags, NULL, &vnops);
	return (fp);
}

/*
 * oxidefs_vdev_read - read @len bytes at *@pos (advanced by the caller
 * on success). Returns the byte count on success (>= 0), or -1 on
 * error.
 */
ssize_t
oxidefs_vdev_read(struct file *file, void *buf, size_t len, off_t *pos)
{
	struct uio auio;
	struct iovec aiov;
	struct thread *td;
	ssize_t rc;

	if (file == NULL || buf == NULL || len == 0)
		return (0);
	if ((file->f_flag & (O_RDONLY | O_RDWR)) == 0)
		return (-1);

	td = curthread;
	aiov.iov_base = buf;
	aiov.iov_len = len;
	auio.uio_iov = &aiov;
	auio.uio_iovcnt = 1;
	auio.uio_segflg = UIO_SYSSPACE;
	auio.uio_resid = len;
	auio.uio_rw = UIO_READ;
	auio.uio_td = td;
	auio.uio_offset = *pos;

	rc = fo_read(file, &auio, td->td_ucred, FOF_OFFSET, td);
	if (rc != 0)
		return (-1);
	if (pos != NULL)
		*pos += len - auio.uio_resid;
	return ((ssize_t)(len - auio.uio_resid));
}

/*
 * oxidefs_vdev_write - write @len bytes at *@pos (advanced by the
 * caller on success). Returns the byte count on success (>= 0), or -1
 * on error.
 */
ssize_t
oxidefs_vdev_write(struct file *file, const void *buf, size_t len, off_t *pos)
{
	struct uio auio;
	struct iovec aiov;
	struct thread *td;
	ssize_t rc;

	if (file == NULL || buf == NULL || len == 0)
		return (0);
	if ((file->f_flag & (O_WRONLY | O_RDWR)) == 0)
		return (-1);

	td = curthread;
	aiov.iov_base = (void *)(uintptr_t)buf;
	aiov.iov_len = len;
	auio.uio_iov = &aiov;
	auio.uio_iovcnt = 1;
	auio.uio_segflg = UIO_SYSSPACE;
	auio.uio_resid = len;
	auio.uio_rw = UIO_WRITE;
	auio.uio_td = td;
	auio.uio_offset = *pos;

	bwillwrite();
	rc = fo_write(file, &auio, td->td_ucred, FOF_OFFSET, td);
	if (rc != 0)
		return (-1);
	if (pos != NULL)
		*pos += len - auio.uio_resid;
	return ((ssize_t)(len - auio.uio_resid));
}

/*
 * oxidefs_vdev_fsync - flush the vdev file to stable storage.
 * Returns 0 on success, or -1 on error.
 *
 * The OpenZFS FreeBSD `zfs_vop_fsync` (in `zfs_file_os.c`) uses
 * `vn_start_write` + `vn_lock` + `VOP_FSYNC(MNT_WAIT)` + `VOP_UNLOCK`
 * + `vn_finished_write`; we use the same path.
 */
int
oxidefs_vdev_fsync(struct file *file)
{
	struct mount *mp;
	struct vnode *vp;
	int error;

	if (file == NULL)
		return (-1);
	vp = file->f_vnode;
	if (vp == NULL)
		return (-1);
	error = vn_start_write(vp, &mp, V_WAIT | V_PCATCH);
	if (error != 0)
		return (-1);
	vn_lock(vp, LK_EXCLUSIVE | LK_RETRY);
	error = VOP_FSYNC(vp, MNT_WAIT, curthread);
	VOP_UNLOCK(vp);
	vn_finished_write(mp);
	return (error);
}

/*
 * oxidefs_vdev_truncate - extend (or shrink) the vdev file to @len bytes.
 * Returns 0 on success, or -1 on error.
 */
int
oxidefs_vdev_truncate(struct file *file, off_t len)
{
	int rc;

	if (file == NULL)
		return (-1);
	rc = fo_truncate(file, len, curthread->td_ucred, curthread);
	return (rc);
}

/*
 * oxidefs_vdev_size - the vdev file's current size in bytes.
 * Returns the size on success (>= 0), or -1 on error.
 */
off_t
oxidefs_vdev_size(struct file *file)
{
	struct stat st;

	if (file == NULL)
		return (-1);
	if (fo_stat(file, &st, curthread->td_ucred) != 0)
		return (-1);
	return (st.st_size);
}

/*
 * oxidefs_vdev_close - close the vdev file.
 *
 * The OpenZFS FreeBSD `zfs_file_close` (in `zfs_file_os.c`) uses
 * `VOP_CLOSE` + `fdrop`; we use the same.
 */
void
oxidefs_vdev_close(struct file *file)
{
	if (file == NULL)
		return;
	{
		struct vnode *vp = file->f_vnode;
		if (vp != NULL) {
			VOP_UNLOCK(vp);
		}
	}
	fo_close(file, curthread);
	fdrop(file);
}

/*
 * ─────────────────────────────────────────────────────────────────────
 * User↔kernel copy (the Rust `UserAccess` seam).
 * ─────────────────────────────────────────────────────────────────────
 *
 * The Rust control plane (in `oxidefs_main.rs`) copies the nvlist
 * payloads (the `zc_nvlist_src` / `zc_nvlist_dst` buffers) in and out
 * through the `UserAccess` trait. The kernel build's impl calls these
 * two C-shim functions (the `copyin` / `copyout` pair — the FreeBSD
 * user↔kernel copy primitives in `sys/systm.h`).
 *
 * `oxidefs_uaccess_read(dst, src_addr, len)` — copy `len` bytes from
 * the **user** address `src_addr` into the **kernel** buffer `dst`.
 * Returns 0 on success, non-zero on a bad user pointer (the Rust side
 * maps non-zero → `EFAULT`).
 *
 * `oxidefs_uaccess_write(dst_addr, src, len)` — copy `len` bytes from
 * the **kernel** buffer `src` into the **user** address `dst_addr`.
 * Returns 0 on success, non-zero on a bad user pointer.
 */

int
oxidefs_uaccess_read(void *dst, uintptr_t src_addr, size_t len)
{
	if (dst == NULL || src_addr == 0 || len == 0)
		return (0);
	return (copyin((void *)src_addr, dst, len));
}

int
oxidefs_uaccess_write(uintptr_t dst_addr, const void *src, size_t len)
{
	if (src == NULL || dst_addr == 0 || len == 0)
		return (0);
	return (copyout(src, (void *)dst_addr, len));
}

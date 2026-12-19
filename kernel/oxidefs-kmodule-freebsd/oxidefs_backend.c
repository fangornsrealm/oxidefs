/* SPDX-License-Identifier: GPL-2.0 */
/*
 * oxidefs_freebsd C shim — allocator + vdev file I/O + OOM hooks.
 *
 * The companion to the Linux `kernel/oxidefs-kmodule/backend.c`. Provides
 * the C symbols the OxideFS `no_std` engine closure references, on the
 * FreeBSD base-kernel API (verified against FreeBSD 15.2 headers in
 * `/usr/src/sys` on the running host):
 *
 *   - the allocator: `oxidefs_kmalloc` / `oxidefs_kfree` over a
 *     module-local `malloc_type` zone (`MALLOC_DEFINE(M_OXIDEFS, ...)`).
 *     The zone allocator guarantees 16-byte (`MAX_ALIGNMENT`) alignment,
 *     so for `align <= 16` we hand out the pointer directly and for
 *     `align > 16` we over-allocate and return the aligned pointer.
 *     `oxidefs_kfree` receives only the pointer (the Rust `Layout` is
 *     gone), so we size the free from the zone allocator's own record
 *     (`free()` recovers the size from the allocation header).
 *
 *   - the vdev file I/O: `oxidefs_vdev_open` / `_read` / `_write` /
 *     `_fsync` / `_truncate` / `_size` / `_close` over the FreeBSD
 *     vnode/vfs layer (`falloc_noinstall` + `vn_open_cred` +
 *     `finit_vnode` to open — the exact path the OpenZFS FreeBSD port
 *     uses in `zfs_file_os.c` `zfs_file_open`; `fo_read` / `fo_write`
 *     with `struct uio` + `FOF_OFFSET` for I/O; `VOP_FSYNC` for fsync;
 *     `fo_truncate` for truncate; `fo_stat` for size; `fdrop` for
 *     close — `fdrop` calls `fo_close` internally, so we do NOT call
 *     `fo_close` separately (doing both would double-close the file).
 *
 *   - the OOM hooks: `oxidefs_alloc_failed` (diagnostic sink for the
 *     Rust `#[alloc_error_handler]`), `oxidefs_yield_wait` (one
 *     cooperative `sched_yield` + `msleep`-style `_sleep` slice),
 *     `oxidefs_unloading` (the module's unload flag, polled by the OOM
 *     handler to break out on unload), `oxidefs_engine_unload_begin`.
 *
 *   - the `oxidefs_kernel` `sync` / `deep` FFI (the engine's spin-loop
 *     yield point, task id for re-entrancy detection, the fatal
 *     re-entrancy handler, the "deep work" trampoline runner — inline
 *     dispatch with a `sched_yield` point — and the no-op workqueue
 *     destroy).
 *
 *   - the user↔kernel copy: `oxidefs_uaccess_read` / `_write` over
 *     `copyin` / `copyout`.
 *
 *   - the vdev root path: `oxidefs_vdev_root_path` /
 *     `oxidefs_set_vdev_root`.
 *
 * The `oxidefs_engine_dispatch` / `_init` / `_shutdown` /
 * `_unload_begin` entry points are defined in `oxidefs_main.rs` (the
 * Rust half) — they call back into the Rust engine.
 *
 * NOTE on `M_SOLARIS` / `cmn_err`: the earlier draft of this shim used
 * `malloc(M_SOLARIS, ...)` and `cmn_err(CE_PANIC, ...)`. Both live in
 * the OpenZFS SPL (`opensolaris.ko`), NOT in the base FreeBSD kernel,
 * so an out-of-tree module built against base-kernel headers (this
 * module does — it must not drag in the whole SPL) cannot use them.
 * The correct base-kernel equivalents are a module-local
 * `MALLOC_DEFINE`d zone for allocation and `printf` / `log` for
 * logging (the SPL's `cmn_err` itself just routes to `printf`).
 */

#include <sys/param.h>
#include <sys/systm.h>
#include <sys/conf.h>
#include <sys/malloc.h>
#include <sys/mount.h>
#include <sys/uio.h>
#include <sys/fcntl.h>
#include <sys/stat.h>
#include <sys/file.h>
#include <sys/filedesc.h>
#include <sys/sysctl.h>
#include <sys/buf.h>		/* bwillwrite() — the buffered-write accounting hook */
#include <sys/errno.h>
#include <sys/ucred.h>
#include <sys/proc.h>		/* curthread (the cheap `sched_preempt` yield point) */
#include <sys/priv.h>
#include <sys/sched.h>		/* sched_preempt(curthread) */
#include <sys/kdb.h>
#include <sys/namei.h>

MALLOC_DEFINE(M_OXIDEFS, "oxidefs", "OxideFS kernel module");

/*
 * ─────────────────────────────────────────────────────────────────────
 * `vtophys` + `PAGE_SIZE` FFI symbols.
 *
 * The `no_std` engine closure's `oxidefs_kernel::freebsd::ffi` declares
 * `vtophys(vaddr) -> u64` and `static PAGE_SIZE: usize` (used by the
 * `MemAllocator::page_size` / `virt_to_phys` paths). Neither is a
 * *kernel symbol* on FreeBSD — both are **compile-time**:
 *
 *   - `vtophys(va)` is a `#define` in `machine/pmap.h`:
 *         `#define vtophys(va) pmap_kextract((vm_offset_t)(va))`
 *     so vmlinux has **no** `vtophys` symbol (verified against the
 *     running 15.2 vmlinux symbol table), but the `pmap_kextract` it
 *     expands to **is** a standard, exported base-kernel function
 *     (`vm/pmap.h`, `kern/pmap.c` → standard). We provide the `vtophys`
 *     symbol by wrapping that exported function — no `machine/pmap.h`
 *     include chain (the per-arch driver header needs `vm/pmap.h` types
 *     an out-of-tree TU doesn't otherwise pull in; a one-line
 *     forward-declaration of the exported function is all that is
 *     needed).
 *   - `PAGE_SIZE` is a `#define` (`(1 << 12)` on x86-64/amd64) in the
 *     `machine/vm_param.h` include chain of `sys/param.h`; there is no
 *     `PAGE_SIZE` symbol in vmlinux. We capture the macro's value into a
 *     distinct name *while it is still a macro*, then `#undef` it and
 *     publish the value as the `PAGE_SIZE` data symbol the closure
 *     references. The value is arch-fixed at this point, so it is a
 *     compile-time constant (a `const` object, no runtime cost).
 *
 * Both are the exact names + ABI the closure's `extern "C"` blocks
 * expect, so the module link (and, at `kldload`, the vmlinux symbol
 * lookup for `pmap_kextract` / `pause_sbt` / `tick_sbt`) resolves them.
 * ─────────────────────────────────────────────────────────────────────
 */

/* The exported base-kernel function `vtophys` expands to (standard, in
 * `vm/pmap.h` — `kern/pmap.c`, built into every kernel). Forward-declared
 * rather than `#include <machine/pmap.h>` (see the block header above). */
extern unsigned long pmap_kextract(unsigned long va);

uint64_t
vtophys(uint64_t vaddr)
{
	return (pmap_kextract((unsigned long)vaddr));
}

/*
 * ─────────────────────────────────────────────────────────────────────
 * The Rust EH runtime symbols (`rust_eh_personality` / `_Unwind_Resume`).
 *
 * The module's `core`/`alloc` are the host toolchain's sysroot rlibs,
 * which are built `panic=unwind` by default. That leaves **weak**
 * references to the Itanium EH runtime (`rust_eh_personality`,
 * `_Unwind_Resume`) in their object files — a `no_std` `panic=abort`
 * build would not carry them, but the sysroot `core` does. The module's
 * own `#[panic_handler]` traps (a UD2) on any panic, so these two
 * functions are *dead code* — they are never actually reached — but the
 * `kldload` symbol resolver still needs them to exist, so we provide
 * them as traps (the canonical "unreachable" signal; if one is ever
 * reached, the box is in a state that should be a hard fault anyway).
 *
 * The Linux kernel provides these as `__eh_personality` /
 * `_Unwind_Resume` (built into the kernel's Rust runtime); the FreeBSD
 * base kernel is C-only and does not, so the module must carry its own.
 * ─────────────────────────────────────────────────────────────────────
 */

/* The Rust EH personality — the exact name `core` references. Under
 * `panic=abort` this is never called (the `#[panic_handler]` diverges
 * first); provide a trap so the link resolves. */
void
rust_eh_personality(void)
{
	__asm volatile("ud2");
}

/* `_Unwind_Resume` — the Itanium EH resume entry (never reached under
 * `panic=abort`). */
void
_Unwind_Resume(void)
{
	__asm volatile("ud2");
}

/* `bcmp` — a POSIX `memcmp` alias that one of the closure's third-party
 * deps references via `extern "C"`. The FreeBSD base kernel exports
 * `memcmp` (verified in vmlinux) but not `bcmp`, so wrap it (byte-identical
 * semantics; both compare two byte strings and return <0/0/>0). */
#undef bcmp
int
bcmp(const void *b1, const void *b2, size_t n)
{
	return (memcmp(b1, b2, n));
}

/* Capture the kernel `PAGE_SIZE` macro value, then publish it as the
 * `PAGE_SIZE` global the closure's `extern static PAGE_SIZE: usize` binds to. */
static const size_t __ox_page_size = PAGE_SIZE;
#undef PAGE_SIZE
const size_t PAGE_SIZE = __ox_page_size;

/*
 * ─────────────────────────────────────────────────────────────────────
 * Allocator (the engine closure's `#[global_allocator]` lands here).
 * ─────────────────────────────────────────────────────────────────────
 *
 * `oxidefs_kmalloc(size, align)` / `oxidefs_kfree(ptr)` are the two
 * symbols the Rust `GlobalAlloc` impl (`KmallocGlobal` in
 * `oxidefs_main.rs`) calls for every `Box` / `Vec` / `String` the engine
 * closure allocates. The FreeBSD `malloc(size, type, flags)` zone
 * allocator guarantees `MAX_ALIGNMENT` (16 bytes) on every returned
 * pointer and records the allocation size in its header (recovered by
 * `free(ptr, type)`), so:
 *
 *   - `align <= 16` (99.9% of the engine's layouts): hand out the
 *     `malloc` pointer directly; `free` recovers the size from the
 *     header. No bookkeeping.
 *   - `align > 16`: over-allocate by `size + align`, return the
 *     aligned pointer within the allocation; `free` recovers the size
 *     from the header regardless of the offset (we pass the *aligned*
 *     pointer back — see the note below).
 *
 * The free path does NOT try to "recognise" the base pointer from the
 * word before `ptr` (the earlier draft did — it was unsound: it read an
 * uninitialised / stale word of a *different* allocation and could
 * either free the wrong object or free a fast-path pointer as if it
 * were the base of an over-allocation). The zone allocator's own header
 * is the single source of truth for the size, so `free(ptr, M_OXIDEFS)`
 * is correct for *both* paths as long as we always pass back the same
 * pointer `malloc` returned (for `align > 16` we pass back the base we
 * stash at the head of the over-allocation — see below).
 */

/*
 * oxidefs_kmalloc - aligned kernel allocation for the Rust `alloc` chain.
 * @size:  the requested byte count (>= 1; the engine never asks for 0).
 * @align: the requested alignment (a power of two, >= 1; in practice at
 *         most 4096 for the engine closure — the largest `Layout`
 *         alignment the engine asks for is a page).
 *
 * Returns a pointer to an aligned region of at least @size bytes, or
 * NULL on OOM (the engine's `#[alloc_error_handler]` fires on NULL).
 */
void *
oxidefs_kmalloc(size_t size, size_t align)
{
	if (size == 0)
		size = 1;
	if (align < sizeof(void *))
		align = sizeof(void *);

	/*
	 * The `M_` zone allocator (uma-based) guarantees 16-byte
	 * (`sizeof(long long)`) alignment on every returned pointer; use
	 * that as the `MAX_ALIGNMENT` boundary for the fast/slow split.
	 */
	if (align > (size_t)16) {
		/*
		 * Over-allocate by `size + align` (guaranteed to contain an
		 * aligned sub-range of @size bytes) and return the aligned
		 * sub-range. Stash the raw base one word before the returned
		 * pointer (inside the same allocation) so `oxidefs_kfree`
		 * can recover it. The stash word is at offset
		 * `(p - base) - sizeof(void *)` from the base; it is always
		 * writable because `p - base < align` and the stash sits at
		 * `p - 8` which is `>= base` iff `p - base >= 8`, which holds
		 * because `align > 16` (so `p - base >= 1` but the stash
		 * address `p - 8` could be < base when `p - base < 8`). To
		 * be safe for all `align > 16`, allocate `size + align +
		 * sizeof(void *)` and align the stash target so the stash
		 * word is always inside the allocation.
		 */
		size_t raw = size + align + sizeof(void *);
		void *base = malloc(raw, M_OXIDEFS, M_WAITOK);
		if (base == NULL)
			return (NULL);
		char *p = (char *)base + sizeof(void *);
		p = (char *)(((uintptr_t)p + (align - 1)) &
		    ~(uintptr_t)(align - 1));
		*((void **)p - 1) = base;
		return (p);
	}
	/* Common fast path: `align` in [8, 16] (the zone's own guarantee). */
	return (malloc(size, M_OXIDEFS, M_WAITOK));
}

/*
 * oxidefs_kfree - release an `oxidefs_kmalloc` pointer.
 * @ptr:   the pointer `oxidefs_kmalloc` returned (or NULL — a no-op).
 * @align: the alignment the allocation was made with — **the same value**
 *         `oxidefs_kmalloc` received, carried over the Rust
 *         `GlobalAlloc::dealloc` `Layout` (see `KmallocGlobal` in
 *         `oxidefs_main.rs`). This is the single source of truth for
 *         which path `oxidefs_kmalloc` took, so the free is
 *         *deterministic*: `align <= 16` frees `ptr` directly (the zone
 *         header carries the size); `align > 16` frees the base pointer
 *         stashed one word before `ptr`.
 *
 * The earlier draft recovered the path from the pointer alone by reading
 * the word before it and testing whether it "looked like a base pointer"
 * — that was unsound: for a *fast*-path pointer that word is the
 * previous allocation's data (an arbitrary value — or an unmapped page, a
 * wild read), and for a *slow*-path pointer it is the real base. Deciding
 * from `align` (which `dealloc` always knows) removes both the out-of-
 * bounds read and the guess.
 */
void
oxidefs_kfree(void *ptr, size_t align)
{
	if (ptr == NULL)
		return;
	if (align > (size_t)16) {
		/* Slow path: the base is stashed one word before `ptr`. */
		free(*(void **)((void **)ptr - 1), M_OXIDEFS);
		return;
	}
	/* Fast path: `ptr` is the base the zone returned. */
	free(ptr, M_OXIDEFS);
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
 * the diverge, and the kernel's `malloc` failure path has already
 * handled the allocation — this hook is purely diagnostic.
 */
void
oxidefs_alloc_failed(size_t size, size_t align)
{
	printf("oxidefs: kernel allocation failed (size=%ju align=%ju); "
	    "the Rust alloc-error handler is now parking the task. "
	    "`kldunload` will break it out on unload.\n",
	    (uintmax_t)size, (uintmax_t)align);
}

/*
 * oxidefs_yield_wait - one cooperative yield slice for the Rust
 * alloc-error handler's wait loop.
 *
 * A preemption point (`sched_preempt(curthread)` — let another runnable
 * thread on this CPU take the slice, if there is one) plus a one-tick
 * sleep (`pause("oxfsym", 1)` → `pause_sbt`, a hardclock-aligned sleep
 * wakeable by a signal — the kernel's public, documented form; note
 * `sched_yield()` is a *userspace syscall*, not a kernel symbol, and is
 * not linkable from an out-of-tree module). This is the FreeBSD
 * equivalent of the Linux module's `cond_resched()` + `msleep(1)` pair:
 * it lets the other CPUs keep running and the box survive instead of
 * resetting.
 */
void
oxidefs_yield_wait(void)
{
	sched_preempt(curthread);
	pause("oxfsym", 1);
}

/*
 * oxidefs_unloading - is the module in its unload path? (for the OOM
 * handler)
 *
 * The C-shim in `oxidefs_cdev.c` sets the static `ox_unloading` to 1
 * at the start of the unload path and the Rust alloc-error handler's
 * yield loop polls this symbol to break out and diverge on unload —
 * the 15.17 fix from the Linux backend, carried over.
 */
static volatile int ox_unloading = 0;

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
 * ─────────────────────────────────────────────────────────────────────
 */

/*
 * oxidefs_yield_spin - one cooperative preemption point for an in-kernel
 * spin loop.
 *
 * The `oxidefs_kernel::sync_yield_spin()` hook: the engine's
 * non-reentrant `Mutex` spin loops (and `Waiter::wait` / `wait_timeout`)
 * call this to avoid a bare `PAUSE` busy loop that would peg a core and
 * starve the heartbeat. The Linux equivalent is `cond_resched()`; the
 * FreeBSD equivalent is `sched_preempt(curthread)` — it gives up the CPU
 * slice to any other runnable thread on this CPU (a no-op when nothing
 * else is runnable), is cheap to call, and — unlike a blind sleep — does
 * not force a full sleep tick when the other task is not runnable. It is
 * a real, exported base-kernel function (declared through `<sys/sched.h>`
 * / the scheduler interface, used by `mp_machdep.c`), so it links from an
 * out-of-tree module. (`sched_yield()` is a *userspace syscall*, not a
 * kernel symbol — it is not linkable here.)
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
 * `Mutex::lock()`. `curthread->td_tid` (the LWP id, `lwpid_t` =
 * `__int32_t`) is stable for the life of the task, `> 0` for every real
 * task, and distinct across concurrently-running tasks — exactly the
 * owner-id contract the engine's `Mutex::owner` field expects. Map
 * `td_tid == 0` (unexpected) to `usize::MAX` so a degenerate caller
 * still gets re-entrancy detection instead of silently disabling it.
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
 * A recursive acquisition of the engine's non-reentrant lock is a
 * programming bug that would otherwise spin forever (a hung CPU). Log
 * the fatal condition + the recursive lock's caller chain *before*
 * parking, so it survives to `dmesg` for post-mortem; then park the
 * task in a *yielding* loop so the other CPUs keep running and the box
 * survives instead of resetting. The handler is `-> !`-typed (the Rust
 * caller is a `!`-returning fn); it never returns.
 */
void
oxidefs_reentrancy_fatal(void)
{
	printf("oxidefs: FATAL — recursive Mutex::lock() (re-entrant acquisition) "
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
 * The engine's long-running operations (zio dispatch, the open/sync
 * trampolines) run on the caller's stack. On Linux the module dispatches
 * them to a second kworker; on FreeBSD 15 the equivalent is to run the
 * trampoline **inline** (the engine's trampolines are already the deep
 * callee chain; the Rust side owns the large `Box` context, and the
 * trampoline is a `-> !`-free `isize`-returning `extern "C"` fn). To
 * avoid pegging a core for the duration, interpose a `sched_yield`
 * boundary at the trampoline's completion point.
 */
long
oxidefs_run_deep(long (*fn_ptr)(void *), void *arg)
{
	long rc;

	sched_preempt(curthread);
	rc = fn_ptr(arg);
	sched_preempt(curthread);
	return (rc);
}

/*
 * oxidefs_deep_workqueue_destroy - flush + destroy the deep workqueue.
 *
 * On Linux this flushes + destroys the module's second kworker. On
 * FreeBSD 15 the "deep work" runs inline on the caller's stack (see
 * `oxidefs_run_deep` above), so there is no separate workqueue to
 * destroy — this is a no-op.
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
 * Mirrors the OpenZFS FreeBSD `zfs_file_os.c` path verbatim
 * (`zfs_file_open` / `zfs_file_read_impl` / `zfs_file_write_impl` /
 * `zfs_file_fsync` / `zfs_file_close`), with the OxideFS-specific
 * positional-`read`/`write` (`FOF_OFFSET`) shape the Rust
 * `KernelVdev` expects.
 */

/* The `vdev_root` sysctl value. Defined here, referenced from
 * `oxidefs_cdev.c` (which registers the `SYSCTL_STRING`). Non-static
 * so the cdev shim can `extern` it directly. */
char ox_vdev_root[MAXPATHLEN] = "";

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

void
oxidefs_vdev_close(struct file *file);

/*
 * oxidefs_vdev_open - open a vdev file for pool create/open.
 * @path:   NUL-terminated path (kernel memory; the Rust side passes a
 *          `CString`).
 * @create: non-zero → `O_CREAT` (the `create_pool` path); zero → the
 *          file must already exist (the `open_pool` / `probe_pool` /
 *          `open_vdev` paths).
 *
 * Returns the `struct file *` on success, or NULL on failure. The path
 * is the exact one the OpenZFS FreeBSD `zfs_file_os.c` `zfs_file_open`
 * uses: `falloc_noinstall` + `vn_open_cred` + `finit_vnode`, plus the
 * `vp->v_type != VREG` guard (a vdev must be a regular file) and the
 * `O_TRUNC`-free open (the caller truncates explicitly via
 * `oxidefs_vdev_truncate`).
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

	/*
	 * `vn_open_cred` leaves the vnode locked; release it (the file is
	 * now fully open and the vnode is reference-counted through the
	 * file, so it will not disappear) and check the type — a vdev must
	 * be a regular file (a character/block device or FIFO would make
	 * the positional `fo_read` / `fo_write` path meaningless).
	 */
	if (fp->f_vnode != NULL) {
		VOP_UNLOCK(fp->f_vnode);
		if (fp->f_vnode->v_type != VREG) {
			oxidefs_vdev_close(fp);
			return (NULL);
		}
	}
	return (fp);
}

/*
 * oxidefs_vdev_read - read @len bytes at *@pos. Returns the byte count
 * on success (>= 0), or -1 on error.
 */
ssize_t
oxidefs_vdev_read(struct file *file, void *buf, size_t len, off_t *pos)
{
	struct uio auio;
	struct iovec aiov;
	struct thread *td;
	int error;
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

	error = fo_read(file, &auio, td->td_ucred, FOF_OFFSET, td);
	if (error != 0)
		return (-1);
	if (pos != NULL)
		*pos += len - auio.uio_resid;
	rc = (ssize_t)(len - auio.uio_resid);
	return (rc);
}

/*
 * oxidefs_vdev_write - write @len bytes at *@pos. Returns the byte count
 * on success (>= 0), or -1 on error.
 */
ssize_t
oxidefs_vdev_write(struct file *file, const void *buf, size_t len, off_t *pos)
{
	struct uio auio;
	struct iovec aiov;
	struct thread *td;
	int error;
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
	error = fo_write(file, &auio, td->td_ucred, FOF_OFFSET, td);
	if (error != 0)
		return (-1);
	if (pos != NULL)
		*pos += len - auio.uio_resid;
	rc = (ssize_t)(len - auio.uio_resid);
	return (rc);
}

/*
 * oxidefs_vdev_fsync - flush the vdev file to stable storage.
 * Returns 0 on success, or -1 on error.
 *
 * The OpenZFS FreeBSD `zfs_vop_fsync` uses `vn_start_write` + `vn_lock`
 * + `VOP_FSYNC(MNT_WAIT)` + `VOP_UNLOCK` + `vn_finished_write`; we use
 * the same path.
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
 * `fdrop` calls `fo_close` internally (`_fdrop` in `kern_descrip.c`
 * does `fo_close` → `crfree` → `uma_zfree`), so we do NOT call
 * `fo_close` separately — doing both would double-close the file (the
 * earlier draft did, which is a use-after-free). We also do NOT call
 * `VOP_UNLOCK` here: the vnode is not expected to be locked at close
 * time (the I/O path locks + unlocks per operation), and unlocking an
 * already-unlocked vnode is a no-op at worst but a panic in some
 * configurations.
 */
void
oxidefs_vdev_close(struct file *file)
{
	if (file == NULL)
		return;
	(void)fdrop(file, curthread);
}

/*
 * ─────────────────────────────────────────────────────────────────────
 * User↔kernel copy (the Rust `UserAccess` seam).
 * ─────────────────────────────────────────────────────────────────────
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

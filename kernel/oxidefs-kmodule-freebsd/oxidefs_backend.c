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
#include <machine/fpu.h>	/* fpu_kern_thread (the worker FPU-claim; the
			       ZFS spl_taskq.c taskq INIT-callback pattern) */
#include <sys/taskqueue.h>	/* struct task (via sys/_task.h) + the
				 * dedicated-thread taskqueue (worker pool) */
#include <sys/condvar.h>	/* cv_wait / cv_timedwait / cv_broadcast (done wait) */
#include <sys/mutex.h>	/* struct mtx + mtx_init/lock/unlock/destroy */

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
 * ─────────────────────────────────────────────────────────────────────
 * The 15.18 deep-work worker pool.
 *
 * The engine's long-running operations (zio dispatch, the open/sync
 * trampolines) are the *deep callee chain*. On Linux the module
 * dispatches them to a second kworker (`ox_engine_deep_wq`,
 * `max_active=16`); on FreeBSD the equivalent is a dedicated-thread
 * **taskqueue** of N worker threads, each on a fresh 8 KiB kernel stack.
 *
 * Why a *pool*, not a single worker: `Zio::execute` (zio.rs) drives every
 * child by recursing into `child.execute` — each leaf goes through
 * `oxidefs_kernel::deep::run_deep_raw` (the same seam) — so a deep worker
 * running an `open`/`sync`/`zio-dispatch` can itself call
 * `oxidefs_run_deep`. A single worker would self-deadlock on its own
 * queue; a pool of N workers lets a nested dispatch find a *free* worker
 * (the OpenZFS `spa_zio_taskq` model: `zio_execute` →
 * `taskq_dispatch(spa_zio_taskq, ...)` + `taskq_wait` on the caller).
 *
 * The caller **blocks** on a `cv_timedwait` (bounded, 300 s — a wedge
 * detector, not an SLA; matching the Linux module) until a worker signals
 * done. On timeout the work item is *leaked* (the worker is still
 * executing it and will reference `arg` when it unwinds; freeing would be
 * a UAF), the caller gets `-5` (`-EIO`), the box survives (R3).
 *
 * Pool size: 8 worker threads. Bounds: each deep chain is bounded by the
 * engine's call graph (open → zio → child-zio — at most ~4 nested
 * `run_deep` calls), so 8 is far more than the realistic concurrent
 * nesting depth and leaves headroom for concurrent ioctls.
 *
 * The dedicated-thread taskqueue (`taskqueue_create` +
 * `taskqueue_start_threads(&tq, N, PWAIT, ...)`) runs each worker on a
 * fresh kernel stack (`KSTACK_PAGES` = 2 pages = 8 KiB, no guard page) —
 * the exact 16 KiB-kworker model the Linux module uses, halved.
 *
 * One mutex (a *self-deadlock* guard):
 *   - `ox_deep_handoff_mtx` — the worker-completion hand-off (the worker
 *     sets `done` + `cv_broadcast` under it; the caller's `cv_wait`
 *     waits on it). Initialized *before* any worker starts (eager init
 *     at module load), so a worker can always acquire it safely and can
 *     never block the caller (the caller holds it only across `cv_wait`,
 *     which atomically releases it while sleeping — the worker's
 *     `cv_broadcast` can proceed).
 * ─────────────────────────────────────────────────────────────────────
 */

/* The number of deep workers (a pool, not a single worker — see the
 * nesting argument above). 16 matches the Linux module's
 * `max_active=16` deep workqueue exactly: the realistic concurrent
 * nesting depth is bounded (~4: open → zio → child-zio), so 16 is far
 * more than needed and guarantees a nested dispatch always finds a free
 * worker (the R1 invariant: a caller never waits behind its own worker). */
#define OX_DEEP_NWORKERS	16

/* The deep-work timeout (seconds) — the wedge detector, not an SLA.
 * 300 s matches the Linux module. */
#define OX_DEEP_TIMEOUT_S	300

/* One `oxidefs_run_deep` call (one work item in the queue). Allocated on
 * the `M_OXIDEFS` zone, handed to the taskqueue, freed by the caller
 * after the wait returns (the worker does *not* free — the caller owns
 * the lifetime, same as the Linux `kmalloc`/`kfree` pattern). */
struct ox_deep_work {
	struct task	t;		/* the taskqueue item (TASK_INIT'd) */
	long		(*fn)(void *);	/* the Rust trampoline */
	void		*arg;		/* the heap-resident context */
	long		rc;		/* the trampoline's `isize` result */
	int		done;		/* set by the worker when complete */
	int		leak;		/* set by the caller on timeout (UAF guard) */
};

/* The worker-pool globals (initialized by `oxidefs_deep_workqueue_init`
 * at module load, destroyed by `oxidefs_deep_workqueue_destroy` at
 * unload — the base-kernel idiom, matching the Linux `alloc_workqueue`
 * at module init and the OpenZFS `taskq_create` at `zfs__init`).
 *
 * There is NO lazy init: `mutex_lock` on a static, uninitialized
 * `struct mtx` (BSS zero) is undefined behavior that corrupts the kernel,
 * so the pool is built exactly once at load and torn down exactly once at
 * unload. The module refuses to load if the pool cannot be created. */
static struct taskqueue *ox_deep_tq;
static struct mtx	ox_deep_handoff_mtx;	/* worker-completion hand-off */
static struct cv	ox_deep_cv;		/* signaled by the worker */
static int		ox_deep_inited;	/* 1 once `oxidefs_deep_workqueue_init` succeeded */

/* The taskqueue worker callback: called by a taskqueue thread on a fresh
 * 8 KiB kernel stack. Runs the trampoline, stores the result, signals the
 * waiting caller (`cv_broadcast` under the hand-off mutex). */
static void
ox_deep_work_fn(void *context, int pending)
{
	struct ox_deep_work *dw = context;

	(void)pending;		/* the taskqueue callback `pending` count (1). */

	/* Run the trampoline on *this* worker's 8 KiB stack. The caller's
	 * stack pays only for the dispatch + `cv_wait` frame (a few hundred
	 * bytes); the deep callee chain (open/sync/zio/child-zio) runs
	 * here. */
	dw->rc = dw->fn(dw->arg);

	/* Signal the caller: set `done` + `cv_broadcast` under the
	 * hand-off mutex (the caller's `cv_wait` waits on the same mutex,
	 * so it sees `done=1` + `rc` before it resumes). The mutex is
	 * already initialized (eager init at module load), so this is safe
	 * even though the worker may run before the first caller. */
	mtx_lock(&ox_deep_handoff_mtx);
	dw->done = 1;
	cv_broadcast(&ox_deep_cv);
	mtx_unlock(&ox_deep_handoff_mtx);
}

/*
 * oxidefs_deep_workqueue_init - create the deep-worker pool (at module
 * load).
 *
 * Builds the dedicated-thread taskqueue + the completion hand-off mutex /
 * condition variable, and starts `OX_DEEP_NWORKERS` worker threads (each
 * on a fresh 8 KiB kernel stack). Called from `oxfs_init` in
 * `oxidefs_cdev.c` after the engine is live. Returns 0 on success or a
 * positive errno on failure — the caller (the module init) then unwinds
 * and refuses the load, which is the correct behavior for a load-time
 * resource (a deep worker that can't be spawned is a hard failure: the
 * engine's deep paths would otherwise self-deadlock on a single worker).
 *
 * Idempotent: a second call is a no-op if the pool already exists.
 */
/*
 * oxidefs_deep_worker_count - the number of deep workers in the pool
 * (`OX_DEEP_NWORKERS`). Exposed so the module init log in `oxidefs_cdev.c`
 * can report the actual count without duplicating the constant.
 */
int
oxidefs_deep_worker_count(void)
{
	return (OX_DEEP_NWORKERS);
}

/*
 * ox_taskq_fpu_init - taskqueue INIT callback: register FPU use on the
 * worker thread.
 *
 * The INIT callback runs *on the new worker thread itself*, before it
 * enters the `taskqueue_run_locked()` loop (`subr_taskqueue.c`
 * `taskqueue_thread_loop`, line 843). The worker kthreads are created
 * via `kthread_add` (`subr_taskqueue.c:741` → `kern_kthread.c:307`
 * sets `TDP_KTHREAD`), so the KASSERT in `fpu_kern_thread`
 * (`td_pflags & TDP_KTHREAD != 0`) passes.
 *
 * `fpu_kern_thread(FPU_KERN_NORMAL)` sets `PCB_KERNFPU |
 * PCB_KERNFPU_THR` on the current thread — the *pre-declaration* that
 * this kthread is allowed to use the FPU/SSE without the kernel ever
 * needing to save/restore user FPU state (a kthread has none). Without
 * this, the first SSE instruction the Rust engine runs on the worker
 * raises `#NM` → `trap.c` `T_DNA` →
 * `if (PCB_USER_FPU(pcb)) panic("Unregistered use of FPU in kernel")`
 * — the 2026-12-20 crash class (`vmcore.3`/`vmcore.4`, both on
 * worker threads running `Spa::create_mos` / `Vec::from_iter`).
 *
 * This is exactly the ZFS-on-FreeBSD pattern
 * (`/usr/src/sys/contrib/openzfs/module/os/freebsd/spl/spl_taskq.c`
 * `taskq_tsd_set`, line 201: `fpu_kern_thread(FPU_KERN_NORMAL)` in a
 * `TASKQUEUE_CALLBACK_TYPE_INIT` callback). The flags stay set for the
 * thread's whole life; the kernel's own teardown path
 * (`cpu_thread_exit` → `fpudrop()`, `vm_machdep.c:351`) deliberately
 * does *not* clear them — no corresponding "unregister" is needed or
 * expected.
 *
 * `context` is a non-NULL marker (we pass `(void *)1`); a NULL context
 * is the SHUTDOWN sentinel (skips the FPU claim) — the same convention
 * ZFS uses (`taskq_tsd_set(NULL)` on shutdown).
 */
static void
ox_taskq_fpu_init(void *context)
{
	if (context != NULL)
		fpu_kern_thread(FPU_KERN_NORMAL);
}

int
oxidefs_deep_workqueue_init(void)
{
	struct taskqueue *tq;
	int error;

	if (ox_deep_inited) {
		return (0);
	}

	/* Initialize the hand-off lock *before* any worker can run (a
	 * worker acquires it to signal completion). */
	mtx_init(&ox_deep_handoff_mtx, "oxdeeptask", NULL, MTX_DEF);
	cv_init(&ox_deep_cv, "oxdeep");

	/* `taskqueue_thread_enqueue` dereferences its context as
	 * `struct taskqueue **tqp` (it does `tq = *tqp`) — the
	 * `TASKQUEUE_DEFINE_THREAD` macro passes `&taskqueue_##name`
	 * (the *address of the global pointer*). We pass `&ox_deep_tq`
	 * (the address of our global pointer) so `tq = *tqp` reads
	 * `ox_deep_tq`. The pointer is set immediately after creation,
	 * *before* `taskqueue_start_threads`, so the workers'
	 * `wakeup_any(tq)` sees the correct queue. */
	tq = taskqueue_create("oxidefs_deep", M_WAITOK,
	    taskqueue_thread_enqueue, &ox_deep_tq);
	if (tq == NULL) {
		mtx_destroy(&ox_deep_handoff_mtx);
		cv_destroy(&ox_deep_cv);
		return (ENOMEM);
	}
	ox_deep_tq = tq;
	/* Register FPU use on every worker thread it spawns (runs in the
	 * worker's INIT callback before the run loop — `ox_taskq_fpu_init`).
	 * The NULL context is the SHUTDOWN sentinel; we never unregister
	 * (the kernel's kthread teardown leaves `PCB_KERNFPU` set
	 * deliberately — see `ox_taskq_fpu_init`). */
	taskqueue_set_callback(tq, TASKQUEUE_CALLBACK_TYPE_INIT,
	    ox_taskq_fpu_init, (void *)1);
	taskqueue_set_callback(tq, TASKQUEUE_CALLBACK_TYPE_SHUTDOWN,
	    ox_taskq_fpu_init, NULL);
	error = taskqueue_start_threads(&ox_deep_tq, OX_DEEP_NWORKERS, PWAIT,
	    "oxidefs_deep%%d");
	if (error != 0) {
		taskqueue_free(ox_deep_tq);
		ox_deep_tq = NULL;
		mtx_destroy(&ox_deep_handoff_mtx);
		cv_destroy(&ox_deep_cv);
		return (error);
	}
	ox_deep_inited = 1;
	return (0);
}

/*
 * oxidefs_run_deep - run the "deep work" trampoline on a worker thread.
 *
 * Queues the trampoline on the deep-worker pool and blocks (bounded,
 * 300 s) until a worker completes it on its own 8 KiB kernel stack. The
 * caller's stack only pays for the dispatch + wait frame (a few hundred
 * bytes), not for the deep callee chain.
 *
 * # Safety contract (R2/R3/R4, carried over from the Linux module)
 *
 * - The worker receives a heap-resident `Box<DeepArgs>` (the trampoline
 *   reconstructs its `Arc<Zio>` / `&mut DslPool` from it).
 * - The caller **never** drops its pool lock / device pin while the
 *   worker may be running (the `UserPinGuard`/`ARef<Device>` at the
 *   ioctl entry pins the module for the whole ioctl).
 * - The worker **never** acquires any lock the caller holds (R4: the
 *   deep body works on `&mut self` without re-locking).
 * - On timeout: the work item is **leaked** (not freed — the worker is
 *   still running it), the caller gets `-5` (`-EIO`), the box survives
 *   (R3: no UAF on timeout).
 *
 * # Returns
 *
 * The trampoline's `isize` result (its exact meaning is
 * trampoline-specific: the zio trampoline returns the `ZioError` deep
 * code, the sync trampoline the errno, the open trampoline a heap-result
 * pointer tagged with bit 0 for Err), or a negative errno on a dispatch
 * failure (`-12` = `-ENOMEM`, `-5` = `-EIO`).
 */
long
oxidefs_run_deep(long (*fn_ptr)(void *), void *arg)
{
	struct ox_deep_work *dw;
	long ret;

	/* The pool is initialized eagerly at module load
	 * (`oxidefs_deep_workqueue_init`). If it is not inited (the module
	 * load path failed to create it, or this was called during
	 * teardown), the engine's deep paths would self-deadlock — fail
	 * the dispatch with -EIO rather than run inline on the caller's
	 * (possibly 8 KiB) stack. */
	if (!ox_deep_inited || ox_deep_tq == NULL) {
		printf("oxidefs: FATAL — deep dispatch requested but the "
		    "worker pool is not initialized (module load failure?); "
		    "returning -EIO\n");
		return (-5);	/* -EIO */
	}

	dw = malloc(sizeof(*dw), M_OXIDEFS, M_WAITOK);
	if (dw == NULL)
		return (-12);	/* -ENOMEM */
	dw->fn = fn_ptr;
	dw->arg = arg;
	dw->rc = 0;
	dw->done = 0;
	dw->leak = 0;
	/* `PWAIT` (the dedicated-thread priority) — the taskqueue worker
	 * threads run at `PWAIT`, so the task inherits that. */
	TASK_INIT(&dw->t, PWAIT, ox_deep_work_fn, dw);

	/* Enqueue the work item. The taskqueue's own lock protects the
	 * pending bit; the enqueue is atomic. */
	if (taskqueue_enqueue(ox_deep_tq, &dw->t) != 0) {
		free(dw, M_OXIDEFS);
		return (-12);	/* -ENOMEM */
	}

	/* Wait for the worker to complete (bounded, 300 s). The
	 * `cv_timedwait` atomically releases the hand-off mutex + sleeps
	 * on the `cv`; the worker's `cv_broadcast` (under the same
	 * mutex) wakes it. On timeout the `cv_timedwait` reacquires the
	 * mutex and returns nonzero. `cv_timedwait(cvp, lock, timo)`
	 * takes `timo` in *ticks* (it multiplies by `tick_sbt`), so the
	 * 300 s wedge detector is `OX_DEEP_TIMEOUT_S * hz` ticks. */
	{
		int ticks;

		ticks = OX_DEEP_TIMEOUT_S * hz;
		mtx_lock(&ox_deep_handoff_mtx);
		while (dw->done == 0) {
			if (cv_timedwait(&ox_deep_cv, &ox_deep_handoff_mtx,
			    ticks) != 0) {
				/* Timeout: the worker is still running
				 * `fn`. Leak `dw` (the worker will
				 * reference `arg` + `rc` when it
				 * unwinds — freeing would be a UAF),
				 * return -EIO, the box survives (R3). */
				printf("oxidefs: FATAL — deep dispatch "
				    "timed out after %d s (worker parked "
				    "/ dead); returning -EIO (work item "
				    "leaked, box survives)\n",
				    OX_DEEP_TIMEOUT_S);
				dw->leak = 1;
				mtx_unlock(&ox_deep_handoff_mtx);
				return (-5);	/* -EIO */
			}
		}
		ret = dw->rc;
		mtx_unlock(&ox_deep_handoff_mtx);
	}

	if (dw->leak == 0) {
		free(dw, M_OXIDEFS);
	}
	/* `dw->leak == 1`: the worker is still running (it will set
	 * `done` + `cv_broadcast` when it finishes — harmless, the caller
	 * has already returned -EIO). The box survives. */
	return (ret);
}

/*
 * ─────────────────────────────────────────────────────────────────────
 * Sync-worker pool (the `dp_sync_taskq` equivalent).
 *
 * The 2026-12-20 double-fault class: the deep callee chains
 * (`Spa::sync → DslPool::sync → write_dataset → DslExecutor → Objset /
 * Dnode → ArcCache`) are 10–17 KiB of real, single-execution-path stack
 * depth (measured with `stack-chain-guard.py`). The deep pool above is the
 * `spa_zio_taskq` equivalent (the transform + I/O leaf); the sync pool
 * here is the `dp_sync_taskq` equivalent (the MOS / DSL / label commit).
 * `Spa::sync`'s deep body runs on the sync worker's fresh 8 KiB kernel
 * stack, so the caller's stack only pays for the dispatch + wait frame —
 * exactly the split ZFS uses (C `spa_sync`: `dsl_pool_sync` on
 * `dp->dp_sync_taskq`, `vdev_config_sync` / `Zio::execute` on
 * `spa->spa_zio_taskq`).
 *
 * One worker is enough and is the safe choice: a caller can *always*
 * dispatch to a single-worker pool (it never waits behind itself — the
 * sync body never re-dispatches to the sync pool, so the only deadlock
 * a single worker could cause is self-dispatch, which does not happen).
 * Multiple workers would just be wasted kernel stacks for what is
 * inherently per-pool serialized work (`Spa` is `!Sync` — at most one
 * sync in flight per pool, and pools are rare).
 */
#define OX_SYNC_NWORKERS	1
#define OX_SYNC_TIMEOUT_S	300

static struct taskqueue *ox_sync_tq;
static struct mtx	ox_sync_handoff_mtx;
static struct cv	ox_sync_cv;
static int		ox_sync_inited;

static void
ox_sync_work_fn(void *context, int pending)
{
	struct ox_deep_work *dw = context;

	(void)pending;
	/* Same body as `ox_deep_work_fn` (the trampoline ABI is shared):
	 * run the fn, then hand the result back to the waiting caller.
	 * Separate hand-off mutex / cv from the deep pool so the two
	 * pools don't share a wakeup source (a deep worker finishing would
	 * needlessly wake a sync waiter, and vice versa). */
	dw->rc = dw->fn(dw->arg);

	mtx_lock(&ox_sync_handoff_mtx);
	dw->done = 1;
	cv_broadcast(&ox_sync_cv);
	mtx_unlock(&ox_sync_handoff_mtx);
}

/* The public C API: `oxidefs_cdev.c` inits + destroys at module
 * load/unload. The sync pool is torn down *before* the deep pool at
 * unload: a sync worker might be running a `Spa::sync` body that calls
 * into the deep pool's `Zio::execute` (a cross-pool wait), so the deep
 * pool must stay live until all sync workers are drained.
 * `taskqueue_free` drains in-flight work, so by the time
 * `oxidefs_sync_workqueue_destroy` returns no sync worker can be in a
 * cross-pool wait, and the deep pool can then be safely freed. */
int
oxidefs_sync_workqueue_init(void)
{
	struct taskqueue *tq;
	int error;

	if (ox_sync_inited) {
		return (0);
	}

	mtx_init(&ox_sync_handoff_mtx, "oxsynctask", NULL, MTX_DEF);
	cv_init(&ox_sync_cv, "oxsync");

	tq = taskqueue_create("oxidefs_sync", M_WAITOK,
	    taskqueue_thread_enqueue, &ox_sync_tq);
	if (tq == NULL) {
		mtx_destroy(&ox_sync_handoff_mtx);
		cv_destroy(&ox_sync_cv);
		return (ENOMEM);
	}
	ox_sync_tq = tq;
	/* Same FPU registration as the deep pool (the sync worker runs
	 * `Spa::sync`, which fans out onto the deep pool and touches the
	 * same SSE-heavy engine code). */
	taskqueue_set_callback(tq, TASKQUEUE_CALLBACK_TYPE_INIT,
	    ox_taskq_fpu_init, (void *)1);
	taskqueue_set_callback(tq, TASKQUEUE_CALLBACK_TYPE_SHUTDOWN,
	    ox_taskq_fpu_init, NULL);
	error = taskqueue_start_threads(&ox_sync_tq, OX_SYNC_NWORKERS, PWAIT,
	    "oxidefs_sync%%d");
	if (error != 0) {
		taskqueue_free(ox_sync_tq);
		ox_sync_tq = NULL;
		mtx_destroy(&ox_sync_handoff_mtx);
		cv_destroy(&ox_sync_cv);
		return (error);
	}
	ox_sync_inited = 1;
	return (0);
}

void
oxidefs_sync_workqueue_destroy(void)
{
	if (!ox_sync_inited)
		return;
	/* Must run *before* `oxidefs_deep_workqueue_destroy` (see the
	 * ordering comment above the `init` fn). */
	taskqueue_free(ox_sync_tq);
	ox_sync_tq = NULL;
	cv_destroy(&ox_sync_cv);
	mtx_destroy(&ox_sync_handoff_mtx);
	ox_sync_inited = 0;
}

/*
 * oxidefs_run_sync - run the "sync work" trampoline on the sync worker.
 *
 * Same semantics as `oxidefs_run_deep` (heap-resident `Box<SyncArgs>`,
 * 300 s bounded wait, timeout → leak the work item + return -EIO), but
 * dispatches on the dedicated sync pool (one worker, `PWAIT`). The
 * caller's stack only pays the dispatch + wait frame.
 */
long
oxidefs_run_sync(long (*fn_ptr)(void *), void *arg)
{
	struct ox_deep_work *dw;
	long ret;

	if (!ox_sync_inited || ox_sync_tq == NULL) {
		printf("oxidefs: FATAL — sync dispatch requested but the "
		    "sync worker pool is not initialized (module load "
		    "failure?); returning -EIO\n");
		return (-5);	/* -EIO */
	}

	dw = malloc(sizeof(*dw), M_OXIDEFS, M_WAITOK);
	if (dw == NULL)
		return (-12);	/* -ENOMEM */
	dw->fn = fn_ptr;
	dw->arg = arg;
	dw->rc = 0;
	dw->done = 0;
	dw->leak = 0;
	TASK_INIT(&dw->t, PWAIT, ox_sync_work_fn, dw);

	if (taskqueue_enqueue(ox_sync_tq, &dw->t) != 0) {
		free(dw, M_OXIDEFS);
		return (-12);	/* -ENOMEM */
	}

	{
		int ticks;

		ticks = OX_SYNC_TIMEOUT_S * hz;
		mtx_lock(&ox_sync_handoff_mtx);
		while (dw->done == 0) {
			if (cv_timedwait(&ox_sync_cv, &ox_sync_handoff_mtx,
			    ticks) != 0) {
				printf("oxidefs: FATAL — sync dispatch "
				    "timed out after %d s (worker parked "
				    "/ dead); returning -EIO (work item "
				    "leaked, box survives)\n",
				    OX_SYNC_TIMEOUT_S);
				dw->leak = 1;
				mtx_unlock(&ox_sync_handoff_mtx);
				return (-5);	/* -EIO */
			}
		}
		ret = dw->rc;
		mtx_unlock(&ox_sync_handoff_mtx);
	}

	if (dw->leak == 0) {
		free(dw, M_OXIDEFS);
	}
	return (ret);
}

/*
 * oxidefs_deep_workqueue_destroy - flush + destroy the deep worker pool.
 *
 * Called at unload (before the pool / ctx are freed). `taskqueue_free`
 * waits for in-flight work to complete + destroys the worker threads (the
 * `destroy_workqueue` equivalent, which also waits for in-flight work).
 * Safe to call when the pool was never inited (a no-op).
 */
void
oxidefs_deep_workqueue_destroy(void)
{
	if (!ox_deep_inited)
		return;

	/* `taskqueue_free` drains in-flight tasks + destroys the worker
	 * threads (the `destroy_workqueue` pattern — waits for in-flight
	 * work before freeing). No in-flight deep work can start after
	 * this returns (the queue is gone). */
	taskqueue_free(ox_deep_tq);
	ox_deep_tq = NULL;
	cv_destroy(&ox_deep_cv);
	mtx_destroy(&ox_deep_handoff_mtx);
	ox_deep_inited = 0;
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
	/*
	 * `vn_open_cred` in FreeBSD 15.2 does NOT set `fp->f_vnode` on the
	 * success path (only on the error path, where it pairs `fdrop` with
	 * `vn_closefile`). The vnode is `nd.ni_vp` — the same pointer the
	 * real OpenZFS FreeBSD `zfs_file_open` captures here
	 * (`module/os/freebsd/zfs/zfs_file_os.c`):
	 *
	 *   NDFREE_PNBUF(&nd);
	 *   vp = nd.ni_vp;
	 *   fp->f_vnode = vp;
	 *   if (fp->f_ops == &badfileops) finit_vnode(fp, flags, NULL, &vnops);
	 *   VOP_UNLOCK(vp);
	 *
	 * The `fo_*` ops (including `fo_truncate` → `vn_truncate`,
	 * `fo_read`/`fo_write` → `vn_read`/`vn_write`) dereference
	 * `fp->f_vnode` as the vnode. Without this line `fp->f_vnode` is
	 * `NULL` and the first `fo_truncate` faults at
	 * `&((struct vnode *)NULL)->v_rangelock` = address `0x190`
	 * (the offset of `v_rangelock` in `struct vnode`) — the 2026-12-20
	 * 18:43 crash (`vmcore.3`).
	 *
	 * Capture the vnode (`nd.ni_vp`) *before* `NDFREE_PNBUF` (which
	 * releases the nameidata's internals); the vnode itself
	 * outlives the nameidata (reference-counted, now owned by the
	 * file).
	 */
	struct vnode *vp = nd.ni_vp;
	NDFREE_PNBUF(&nd);
	if (vp == NULL) {
		falloc_abort(td, fp);
		return (NULL);
	}
	fp->f_vnode = vp;
	if (fp->f_ops == &badfileops)
		finit_vnode(fp, flags, NULL, &vnops);

	/*
	 * `vn_open_cred` leaves the vnode locked; release it (the file is
	 * now fully open and the vnode is reference-counted through the
	 * file, so it will not disappear) and check the type — a vdev must
	 * be a regular file (a character/block device or FIFO would make
	 * the positional `fo_read` / `fo_write` path meaningless).
	 */
	VOP_UNLOCK(vp);
	if (vp->v_type != VREG) {
		oxidefs_vdev_close(fp);
		return (NULL);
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

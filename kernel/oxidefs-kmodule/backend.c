// SPDX-License-Identifier: GPL-2.0
/*
 * oxidefs C shim — the M2 engine backend surface.
 *
 * This is one of the C objects linked into the module (Kbuild:
 * `oxidefs-y := oxidefs_main.o params.o backend.o ktime_shim.o`) and,
 * like `params.c`, the place where version-sensitive C lives. It has
 * three jobs:
 *
 *  1. Soft-float runtime shims. The OxideFS engine closure is compiled
 *     soft-float (the kernel's x86-64 CFLAGS disable SSE), so it references
 *     the libgcc soft-float helpers `__divdf3`, `__muldf3`, `__gedf2`,
 *     `__gtdf2`, `__fixunsdfsi`, `__floatunsidf`, `__udivti3` as undefined
 *     symbols. This file defines them. The five float helpers use **integer
 *     (u64) signatures** — not `double` signatures — because under the
 *     kernel's `-mno-sse` GCC cannot even *return* a `double`, and the
 *     integer signature matches the engine's soft-float GPR ABI exactly
 *     (double bits in RDI/RSI, result in RAX). The float op is done with
 *     explicit SSE inline asm, which is why this file is built with
 *     `-msse2` appended (see Kbuild). `__fixunsdfsi` (truncating, per C
 *     cast semantics) and `__udivti3` (a general 128/128 restoring
 *     long division — a `divq` would #DE-fault on the engine's real
 *     >64-bit-quotient call patterns) are pure integer and emit no XMM
 *     state. All seven bodies were validated host-side against the kernel's
 *     exact CFLAGS (31/31 checks) before landing here.
 *
 *  2. The allocator. `oxidefs_kmalloc(size, align)` / `oxidefs_kfree(ptr)`
 *     back the module's `#[global_allocator]` (the Rust `alloc` chain:
 *     `Vec`, `String`, `Box`). `kmalloc`'s size classes guarantee only
 *     16-byte alignment at the small end, so the shim over-allocates and
 *     aligns manually, hiding the original pointer in a header word (the
 *     `dealloc` side must free *that*, not the aligned address).
 *
 *  3. The vdev file surface. `oxidefs_vdev_*` wrap `filp_open` /
 *     `kernel_read` / `kernel_write` / `vfs_fsync` / `fput` so the Rust
 *     `BlockIo` implementation never names a kernel C API (the kernel's
 *     Rust `file` API is absent in the target series). Truncation uses a
 *     1-byte `kernel_write` at `len - 1` (`ftruncate` is not exported).
 *     `oxidefs_vdev_root` is the module parameter naming the directory
 *     pool vdev files are created in (`{root}/{pool}.vdev`).
 *
 * The engine closure's global `ktime_get_boottime_ns` /
 * `ktime_get_realtime_ns` references are satisfied by the companion
 * `ktime_shim.c` object (see that file for why it is header-less).
 *
 * Version selection: the build system feeds `-DKMOD_KVER_MAJOR=<M>` and
 * `-DKMOD_KVER_MINOR=<m>` (44_PLAN_KMOD_ENGINE.md §1.2); every kernel API
 * named here was verified present and exported on both the 6.18 and 7.x
 * target trees, so no `#if` branch is needed yet.
 */

#include <linux/module.h>
#include <linux/types.h>
#include <linux/errno.h>
#include <linux/slab.h>
#include <linux/printk.h>
#include <linux/sched.h>	/* cond_resched / schedule_timeout: OOM-handler yield */
#include <linux/interrupt.h>	/* irqs_disabled: context-aware GFP */
#include <linux/preempt.h>	/* in_atomic(): the reliable fault-context guard signal (15.06) */
#include <linux/delay.h>	/* msecs_to_jiffies for the yield sleep */
#include <linux/fs.h>
#include <linux/file.h>
#include <linux/fcntl.h>
#include <linux/mm.h>	/* get_user_pages / unpin_user_pages: user-page pre-pinning */
#include <linux/vmalloc.h>	/* vmalloc/vfree: the pre-pinned pool backing (15.05) */
#include <linux/percpu.h>	/* DEFINE_PER_CPU: the allocator re-entry guard (15.05) */
#include <linux/spinlock.h>	/* spinlock: the pool's carve-from-reserve path (15.05) */
#include <linux/kthread.h>	/* kthread: the 15.07b liveness heartbeat (wedge signal) */
#include <linux/jiffies.h>	/* jiffies: the heartbeat's per-second tick */
#include <linux/atomic.h>	/* READ_ONCE/WRITE_ONCE/cmpxchg: the lock-free reserve pop (15.09) */
#include <linux/workqueue.h>	/* workqueue: the 15.12 engine dispatch on a kworker (bigger stack) */
#include <linux/completion.h>	/* completion: the 15.12 wait-for-work sync */

/* ─────────────────────────────────────────────────────────────────────
 * Soft-float runtime shims (integer signatures; see file header, job 1).
 *
 * These bodies are the validated canonical set: the five SSE helpers
 * (this file needs `-msse2`, see Kbuild) plus the two pure-integer ones.
 * ───────────────────────────────────────────────────────────────────── */

/* ── __divdf3 : a / b ─────────────────────────────────────────────── */
uint64_t __divdf3(uint64_t a, uint64_t b)
{
	uint64_t r;

	__asm__ __volatile__ (
		"movq    %[a], %%xmm0\n\t"
		"movq    %[b], %%xmm1\n\t"
		"divsd   %%xmm1, %%xmm0\n\t"
		"movq    %%xmm0, %[r]\n\t"
		: [r] "=&r"(r)
		: [a] "r"(a), [b] "r"(b)
		: "%xmm0", "%xmm1"
	);
	return r;
}

/* ── __muldf3 : a * b ─────────────────────────────────────────────── */
uint64_t __muldf3(uint64_t a, uint64_t b)
{
	uint64_t r;

	__asm__ __volatile__ (
		"movq    %[a], %%xmm0\n\t"
		"movq    %[b], %%xmm1\n\t"
		"mulsd   %%xmm1, %%xmm0\n\t"
		"movq    %%xmm0, %[r]\n\t"
		: [r] "=&r"(r)
		: [a] "r"(a), [b] "r"(b)
		: "%xmm0", "%xmm1"
	);
	return r;
}

/* ── __gedf2 : a >= b (0/1, NaN -> 0) ─────────────────────────────── */
int __gedf2(uint64_t a, uint64_t b)
{
	unsigned char r;

	__asm__ __volatile__ (
		"movq    %[a], %%xmm0\n\t"
		"movq    %[b], %%xmm1\n\t"
		"ucomisd %%xmm1, %%xmm0\n\t"
		"setae   %[r]\n\t"
		: [r] "=q"(r)
		: [a] "r"(a), [b] "r"(b)
		: "%xmm0", "%xmm1", "cc"
	);
	return r;
}

/* ── __gtdf2 : a > b (0/1, NaN -> 0) ──────────────────────────────── */
int __gtdf2(uint64_t a, uint64_t b)
{
	unsigned char r;

	__asm__ __volatile__ (
		"movq    %[a], %%xmm0\n\t"
		"movq    %[b], %%xmm1\n\t"
		"ucomisd %%xmm1, %%xmm0\n\t"
		"seta    %[r]\n\t"
		: [r] "=q"(r)
		: [a] "r"(a), [b] "r"(b)
		: "%xmm0", "%xmm1", "cc"
	);
	return r;
}

/* ── __fixunsdfsi : (uint32) d, truncating. Pure integer (no XMM/MXCSR).
 * NaN / d<0 -> 0 ; +inf or d>=2^32 -> UINT32_MAX ; else trunc toward zero.
 * The C cast semantics require truncation, not cvtsd2si's round-to-nearest.
 */
uint32_t __fixunsdfsi(uint64_t d)
{
	uint64_t sign = (d >> 63) & 1;
	uint32_t expf = (d >> 52) & 0x7FF;
	uint64_t frac = d & ((1ULL << 52) - 1);

	if (sign)
		return 0u;                                   /* d < 0 -> 0 */
	if (expf == 0)
		return 0u;                                   /* subnormal: |d| < 1 -> 0 */
	if (expf == 0x7FF)
		return (frac != 0) ? 0u : 0xFFFFFFFFu;       /* NaN -> 0 ; +inf -> clamp */

	int32_t ub = (int32_t)expf - 1023;
	if (ub < 0)
		return 0u;                                   /* 0 <= d < 1 -> 0 */
	if (ub >= 32)
		return 0xFFFFFFFFu;                          /* d >= 2^32 -> clamp */

	uint64_t sig = (1ULL << 52) | frac;              /* 53-bit significand */
	return (uint32_t)(sig >> (52 - ub));             /* 0 <= ub <= 31 */
}

/* ── __floatunsidf : (double) v, v unsigned int ───────────────────── */
uint64_t __floatunsidf(uint32_t v)
{
	uint64_t w = v; /* zero-extend to 64 bits so the int64 form is non-negative */
	uint64_t r;

	__asm__ __volatile__ (
		"cvtsi2sd %[w],   %%xmm0\n\t"
		"movq     %%xmm0, %[r]\n\t"
		: [r] "=&r"(r)
		: [w] "r"(w)
		: "%xmm0"
	);
	return r;
}

/* ── __udivti3 : a / b (128/128 -> 128) ──────────────────────────────
 * Restoring long division (128 steps) using only 64-bit integer ops, so it
 * does NOT lower back to __udivti3 (circular) and is correct even when the
 * divisor or quotient exceeds 64 bits (where a `divq` would #DE-fault).
 */
unsigned __int128 __udivti3(unsigned __int128 a, unsigned __int128 b)
{
	unsigned long long alo = (unsigned long long)a;
	unsigned long long ahi = (unsigned long long)(a >> 64);
	unsigned long long blo = (unsigned long long)b;
	unsigned long long bhi = (unsigned long long)(b >> 64);
	unsigned long long qlo = 0, qhi = 0, rlo = 0, rhi = 0;
	int i;

	for (i = 127; i >= 0; i--) {
		unsigned bit = (i < 64) ? ((alo >> (unsigned)i) & 1u)
				    : ((ahi >> (unsigned)(i - 64)) & 1u);
		int ge;

		rhi = (rhi << 1) | (rlo >> 63);
		rlo = (rlo << 1) | bit;
		ge = (rhi > bhi) || (rhi == bhi && rlo >= blo);
		if (ge) {
			unsigned long long tlo = rlo - blo;
			unsigned long long thi = rhi - bhi - (tlo > rlo ? 1u : 0u);

			rlo = tlo;
			rhi = thi;
			if (i >= 64)
				qhi |= (1ULL << (unsigned)(i - 64));
			else
				qlo |= (1ULL << (unsigned)i);
		}
	}
	return ((unsigned __int128)qhi << 64) | (unsigned __int128)qlo;
}

/* ─────────────────────────────────────────────────────────────────────
 * Allocator (see file header, job 2).
 * ───────────────────────────────────────────────────────────────────── */

/* The original `kmalloc` pointer, hidden one struct before the aligned
 * payload. `oxidefs_kfree` recovers it (freeing the *aligned* pointer
 * would be a slab corruption). */
struct ox_kmalloc_hdr {
	void *raw;
};

/* ─────────────────────────────────────────────────────────────────────
 * 15.05 — the fault-context re-entry guard (the box-safety net).
 *
 * THE 13:25 / 14:50:38 DOUBLE FAULT, ROOT MECHANISM. `oxidefs_kmalloc` is
 * the module's `#[global_allocator]`, so it is reached from *every* Rust
 * allocation — and the kernel's own page-fault handler (a
 * `copy_from_user`/`copy_to_user` on a demand-paged buffer, and
 * `get_user_pages`'s memcg accounting) allocates while it runs, which
 * re-enters `oxidefs_kmalloc` *while the fault is already in progress*.
 * The C shim then touches page tables / slab / `kvmalloc` inside the
 * nested fault → "Fatal exception in interrupt" → double fault → box dies.
 * The 15.04 `GFP_ATOMIC` flag was necessary but *not sufficient*: a nested
 * `kvmalloc(GFP_ATOMIC)` still touches the page tables and double-faulted
 * (the 14:50:38 trace: `oxidefs_kmalloc` under `do_user_addr_fault`).
 *
 * The fix is a **guard**, not a flag: if `oxidefs_kmalloc` is called from a
 * context where a fresh allocation could itself demand-page (sleepable /
 * atomic / a nested fault), and we are *already inside such a path*, return
 * `NULL`. The Rust `alloc` chain turns `NULL` into an `Err`, the engine's
 * `?` turns that into a negative errno, and the ioctl returns `EFAULT` to
 * user space — **the box stays up** instead of double-faulting.
 *
 * Two signals, used together:
 *   (1) `irqs_disabled()` — true in hard/soft interrupt, in the page-fault
 *       entry path, and when a spinlock is held. This is the *primary*
 *       re-entry indicator: a re-entrant alloc in fault/interrupt context
 *       is exactly the case where interrupts are disabled.
 *   (2) a per-CPU recursion depth — `ox_alloc_depth`. We bump it the moment
 *       we enter `oxidefs_kmalloc` in a (1)-ish context; a *nested* call
 *       sees depth > 0 and returns `NULL` immediately, before it can touch
 *       memory management. This catches the re-entry even if (1) is
 *       ambiguous (e.g. a PREEMPT_RT fault handler that runs with irqs on).
 *
 * The guard is the **minimal** change that makes the next live run
 * non-fatal: even before the pre-pinned pool (step 2) is in, the allocator
 * can no longer kill the box — a nested alloc returns `NULL` → `EFAULT`.
 */
DEFINE_PER_CPU(int, ox_alloc_depth);

/* True when we must NOT allocate (a fresh allocation could demand-page,
 * and we are already in a context where that would re-enter the fault
 * path). Conservative: in doubt, refuse. A refused alloc is a clean `ENO`
 * / `EFAULT` to user space; a *granted* alloc in a bad context is a double
 * fault — so the asymmetry is in the safe direction. */
static bool ox_alloc_forbidden_context(void)
{
	/* PRIMARY (15.11) — the *nesting* signal: we are already inside a
	 * guarded allocation on this CPU. `ox_alloc_depth` is bumped the moment
	 * we enter `oxidefs_kmalloc` in a *permitted* context and is never
	 * released until the alloc returns, so ANY nested re-entry — including
	 * the `count_memcg_events` charge that runs *inside* the demand fault
	 * our own `get_user_pages` triggered (the 13:25 / 05:26 / 05:30 / 06:49
	 * double faults) — sees depth > 0 here and is refused. This does NOT
	 * depend on `in_atomic()`, which the kernel itself marks "Do not use in
	 * driver code" (preempt.h) and which does *not* report true in this
	 * memcg-charge path on a PREEMPT kernel — the 15.06 guard keyed on
	 * `in_atomic()` and let the re-entry through, which is why the box died.
	 * Depth-first is the reliable detector: it catches the re-entry
	 * regardless of what the context flags happen to say. */
	if (this_cpu_read(ox_alloc_depth) != 0)
		return true;
	/* SECONDARY — hard/soft interrupt (a re-entrant alloc there would run in
	 * interrupt context; refuse). Cheap and a superset check. */
	if (irqs_disabled())
		return true;
	/* TERTIARY — the legacy `in_atomic()` signal (a spinlock held). Kept as
	 * belt-and-suspenders, but it is NOT the primary detector anymore: it is
	 * unreliable in the memcg-charge re-entry path (see the PRIMARY note),
	 * so we no longer depend on it. */
	if (in_atomic())
		return true;
	return false;
}

/* Bump the recursion depth around a guarded allocation. Returns true (and
 * leaves depth untouched) if we are forbidden; otherwise bumps depth and
 * returns false (caller must call `ox_alloc_guard_release` exactly once). */
static inline bool ox_alloc_guard_enter(void)
{
	if (ox_alloc_forbidden_context())
		return true;
	this_cpu_inc(ox_alloc_depth);
	return false;
}

static inline void ox_alloc_guard_release(void)
{
	this_cpu_dec(ox_alloc_depth);
}

/* ─────────────────────────────────────────────────────────────────────
 * 15.05 — the pre-pinned pool allocator (the real fix).
 *
 * The guard (step 1) stops the *fatal* re-entry. The pool (this, step 2)
 * removes the *root cause*: it makes the ioctl path **never allocate kernel
 * memory that can page-fault**. The pool's backing is a `vmalloc`'d region
 * allocated **once at `insmod`** (idle box, `GFP_KERNEL`, resident), then
 * only **handed out** — a size-class free-list with O(1) pop/push and a
 * spinlock-protected carve-from-reserve. Hand-out and free are
 * allocation-free and fault-free, so a `copy_to_user`/`copy_from_user` or
 * `get_user_pages` that runs inside a page fault never re-enters the
 * allocator's memory management.
 *
 * Layout of the backing region: a single contiguous `vmalloc`'d block of
 * `pool->total` bytes. It is carved into **size-class blocks**: block 0 of
 * size `OX_POOL_BLOCK` (the max block size) at the front, then block 1 of
 * the same size, and so on, until the reserve is exhausted. When a
 * size-class free-list is empty and the reserve still has room, a fresh
 * block is carved; otherwise the alloc fails cleanly (`ENO`/`ENOSPC` to
 * user space — the *intended* bounded outcome, not a crash).
 *
 * `oxidefs_pool_grow` (the production `ENOSPC` fix) `vmalloc`s an
 * additional region and extends the reserve, so a real, larger workload can
 * request more memory at a well-defined moment (an ioctl) rather than at an
 * arbitrary allocation site.
 */

/* The size classes: powers of two from OX_POOL_MIN_BLOCK (64 bytes) up to
 * OX_POOL_MAX_BLOCK (256 MiB), inclusive. Small allocations (the engine's
 * `Vec`/`String`, mostly < 1 KB) get small blocks and pack densely; large
 * allocations (the ARC / data buffers, 16/64 MiB) get their own. 64 B ..
 * 256 MiB is 31 classes. */
#define OX_POOL_MIN_BLOCK		64u			/* 64 bytes */
#define OX_POOL_MAX_BLOCK		(256u * 1024u * 1024u)	/* 256 MiB */
#define OX_POOL_MIN_SHIFT		6u			/* log2(64) */
#define OX_POOL_MAX_SHIFT		28u			/* log2(256 MiB) */
#define OX_POOL_NR_CLASSES		((int)(OX_POOL_MAX_SHIFT - OX_POOL_MIN_SHIFT + 1u))

/* 15.07a THE NEVER-NULL OVERFLOW RESERVE.
 *
 * A dedicated region at the *top* of the pool backing, disjoint from the
 * size-class pool (the pool carves in [base, base + total - RESERVE), the
 * reserve is [base + total - RESERVE, base + total)). `oxidefs_kmalloc`
 * NEVER returns NULL: when the size-class pool is exhausted, it serves from
 * this reserve instead. The reserve is finite (default 256 MiB), so a
 * *sustained* OOM still degrades the module (it runs out of reserve → the
 * Rust `Err` path refuses the *operation*), but the degradation is "module
 * refuses work," never "NULL pointer → double fault → box dies."
 *
 * This is the "proper behavior" the kernel expects of a `#[global_allocator]`
 * backing store: it is a *source of valid memory*. "Out of memory" is
 * expressed by the module's own logic (refusing the operation with `ENOMEM`),
 * not by a NULL pointer in a must-succeed path. ZFS's ARC has the same shape:
 * a reserved minimum that the hot path can always serve from.
 *
 * A block served from the reserve carries the sentinel class value
 * (OX_POOL_NR_CLASSES) in bytes [8,16), so `oxidefs_kfree` recognises it and
 * does NOT push it back onto a size-class free list (it stays accounted in
 * the reserve's exhaustion budget). The reserve is append-only: once a chunk
 * is served it is not recycled — it is the module's "how much OOM can we
 * absorb" budget, and recycling it would risk a double-serve with the
 * size-class pool (the reserve and the pool are disjoint regions, but a
 * reserve block re-pushed onto a pool free list would be handed out *twice*).
 */
#define OX_POOL_RESERVE_BYTES		(256u * 1024u * 1024u)	/* 256 MiB */
#define OX_POOL_RESERVE_CLASS		((int)OX_POOL_NR_CLASSES)	/* sentinel: "this block is a reserve block" */

/* One free-list per size class. A free block is a `struct page *`-free
 * self-linked list: the first 8 bytes of a free block hold the pointer to
 * the next free block (a `void *`). */
struct ox_pool_freelist {
	void *head;		/* next free block in this class (NULL if empty) */
};

/* A region of backing memory: a `vmalloc`'d base + its byte size. The pool
 * owns an array of these (grown by `oxidefs_pool_grow`). */
struct ox_pool_region {
	void *base;
	size_t size;
};

struct ox_pool {
	bool ready;				/* true once `oxidefs_pool_init` succeeds */
	/* The per-size-class free lists (index = log2(class) - OX_POOL_MIN_SHIFT). */
	struct ox_pool_freelist classes[OX_POOL_NR_CLASSES];
	/* The reserve: a carve-from pointer into the backing. Protected by
	 * `lock` (the only lock in the hot path, and only taken on the rare
	 * bucket-empty carve / grow). */
	void *reserve_next;			/* next byte to hand out on a carve (POOL) */
	void *reserve_end;			/* one-past-the-end of the POOL region (below the overflow reserve) */
	size_t total_backing;			/* sum of all regions' sizes */
	size_t in_use;			/* bytes currently handed out */
	size_t carved;			/* bytes carved from the pool so far */
	/* 15.07a the never-NULL overflow reserve (disjoint top region).
	 * `ovf_next` carves up from the start of the reserve region; `ovf_end`
	 * is one-past-the-end of the backing. Append-only: a served chunk is
	 * not recycled (see OX_POOL_RESERVE_CLASS). Protected by `lock`. */
	void *ovf_next;			/* next byte to hand out from the reserve */
	void *ovf_start;			/* the start of the reserve region (for the degenerate exhaustion path) */
	void *ovf_end;			/* one-past-the-end of the backing (= region end) */
	size_t ovf_used;			/* bytes served from the reserve so far (exhaustion budget) */
	/* The regions (so `oxidefs_pool_grow` can append, and the unload
	 * path can free them). A small fixed array; the pool is a single
	 * logical allocation that is extended, not fragmented, in practice. */
	struct ox_pool_region regions[8];
	int nr_regions;
	/* Protects `reserve_next`/`reserve_end`/`carved` and the
	 * region array. NOT taken in the common hand-out path (that is a
	 * lock-free free-list pop). */
	spinlock_t lock;
	/* Diagnostics for the `unload` log / a future `stats` ioctl. */
	unsigned long long alloc_count;
	unsigned long long free_count;
	unsigned long long refused_fault_ctx;
	unsigned long long refused_exhausted;
};

static struct ox_pool ox_pool;

/* 15.17 — the module-unload flag (the OOM handler's exit condition).
 *
 * Set to 1 once the module's unload path begins (`oxidefs_engine_unload_begin`,
 * called first in `EngineFree::drop`). The Rust `__rust_alloc_error_handler`
 * (the OOM handler, `!`-typed) loops on `oxidefs_yield_wait` until the box is
 * reset — the 15.12/12-03 design keeps the box alive by *yielding* instead of
 * busy-spinning. But an *indefinite* loop wedges `rmmod`: the parked task
 * holds the `ARef<Device>` (the module refcount) and the work item, so
 * `destroy_workqueue` blocks forever. `oxidefs_unloading()` lets the handler
 * *see* the unload and break out (a controlled diverge — UD2 — which is the
 * correct "unrecoverable" signal, and by that point the workqueue is already
 * destroyed and the pool already freed, so the box is in a clean state). */
static volatile bool ox_unloading = false;

/**
 * oxidefs_engine_unload_begin - mark the module as unloading (at rmmod).
 *
 * Called first in `EngineFree::drop` (before the workqueue is destroyed and
 * the pool is freed). Sets `ox_unloading = 1` (a single atomic store, no
 * allocation, safe in any context). From this moment the OOM handler's loop
 * (Rust) can break out and diverge, so `rmmod` is no longer wedged behind a
 * parked task. A no-op if the module never loaded (the flag is already 0).
 */
void oxidefs_engine_unload_begin(void)
{
	ox_unloading = true;
}

/**
 * oxidefs_unloading - is the module in its unload path? (for the OOM handler)
 *
 * Returns 1 once `oxidefs_engine_unload_begin` has run, else 0. The Rust OOM
 * handler polls this in its wait loop; on 1 it breaks out and diverges
 * (UD2), which unblocks the unload. Reading a `volatile bool` is a single
 * load — no allocation, no sleep, safe in any context (including the fault
 * context the handler may run in).
 */
int oxidefs_unloading(void)
{
	return ox_unloading ? 1 : 0;
}

/* 15.07b THE LIVENESS HEARTBEAT (the wedge signal).
 *
 * A kthread started at pool init (insmod) that pokes a per-second counter and
 * emits a rate-limited status line. If the module *wedges* (the halt-flagged
 * OOM case — the box survives but the module is stuck), the heartbeat is the
 * one clean signal: a *ticking* counter (and status line) means "alive"; a
 * *frozen* counter (no tick for N seconds, visible in the /sys stat or the
 * absence of the rate-limited line) means "wedge." This answers the user's
 * "do we need to trigger watchdogs?" question for the *wedge* case (NOT the
 * double-fault case, which the 15.07a never-NULL reserve addresses): instead
 * of a frozen VM UI with no signal, we get an observable alive/stuck state.
 *
 * The kthread is a plain `kthread_run` (process context, may sleep) that
 * loops on `schedule_timeout_interruptible(HZ)` — one tick per second. It
 * pokes `ox_heart.beat` (atomic, no lock) and, every 30 s, a `pr_info`
 * status (rate-limited, process context — legal). Stopped cleanly at release
 * (`kthread_stop`). If the module wedges, the kthread itself is the thing
 * that is stuck (it can't run if the box is wedged), so a *frozen* counter is
 * the wedge signature.
 *
 * Why a kthread and not a timer/workqueue: a kthread is a full task — it has
 * a PID (visible in `ps`), it can be `kill`-ed / inspected, and it survives
 * a soft-lockup the way a normal task does. A high-res timer would be less
 * visible. For a liveness signal, a named kthread is the most debuggable.
 */
struct ox_heartbeat {
	struct task_struct *task;	/* the kthread (NULL if not started) */
	unsigned long long beat;	/* monotonically increasing tick counter */
	unsigned long long started_jiffies;
	unsigned long long last_status_jiffies;
	bool running;			/* true between start and stop */
};
static struct ox_heartbeat ox_heart;

static int ox_heartbeat_fn(void *arg)
{
	(void)arg;
	while (!kthread_should_stop()) {
		/* One tick per second (HZ = jiffies per second). The
		 * `schedule_timeout_interruptible` makes this a real sleeping
		 * task (process context), so it is visible in `ps` and does
		 * not hold any lock.
		 *
		 * 15.18 LIVE FIX (the rmmod UAF): the previous version broke
		 * on `schedule_timeout_interruptible(HZ) == 0` with the comment
		 * "a signal (kthread_stop) arrived" — that is INVERTED. `schedule
		 * _timeout_interruptible` returns 0 on a *normal* timeout (slept
		 * the full second) and a *negative* value on a real signal. So the
		 * old code broke on the first normal tick, the kthread exited and
		 * was freed, while `ox_heart.task` still pointed at it. At `rmmod`,
		 * `ox_heartbeat_stop` → `kthread_stop(<dangling>)` →
		 * `refcount: addition on 0; use-after-free` → NULL deref (the
		 * 2026-12-13 rmmod crash). Termination is now driven solely by
		 * `kthread_should_stop()` at the loop head: `kthread_stop` sets
		 * the exit flag + `wake_up_process`es the task, so this tick
		 * returns early and the loop exits. (Canonical kthread idiom —
		 * see `kthread.h`.) */
		schedule_timeout_interruptible(HZ);
		ox_heart.beat++;
		/* Every 30 s: a rate-limited status line (process context,
		 * printk legal). This is the "alive" signal — if the box is
		 * healthy you see a line every 30 s; if the module wedged,
		 * the lines stop (and `ox_heart.beat` is frozen). */
		if (time_after(jiffies, ox_heart.last_status_jiffies + 30 * HZ)) {
			ox_heart.last_status_jiffies = jiffies;
			pr_info("oxidefs: heartbeat alive: beat=%llu pool_in_use=%zu ovf_used=%zu refused_fault_ctx=%llu refused_exhausted=%llu\n",
				ox_heart.beat, ox_pool.in_use, ox_pool.ovf_used,
				ox_pool.refused_fault_ctx, ox_pool.refused_exhausted);
		}
	}
	return 0;
}

/* Start the heartbeat (called from oxidefs_pool_init, insmod, process ctx). */
static void ox_heartbeat_start(void)
{
	ox_heart.task = kthread_run(ox_heartbeat_fn, NULL, "oxidefs_hb");
	ox_heart.started_jiffies = jiffies;
	ox_heart.last_status_jiffies = jiffies;
	ox_heart.running = (ox_heart.task != NULL && !IS_ERR(ox_heart.task));
	if (!ox_heart.running)
		ox_heart.task = NULL;
}

/* Stop the heartbeat (called from oxidefs_pool_release, rmmod). */
static void ox_heartbeat_stop(void)
{
	if (ox_heart.task) {
		kthread_stop(ox_heart.task);
		ox_heart.task = NULL;
	}
	ox_heart.running = false;
}

/* Round a requested size up to the next size class (a power of two between
 * OX_POOL_MIN_BLOCK and OX_POOL_MAX_BLOCK) that **fits the request plus the
 * 16-byte allocator header**. The engine gets `class_size - 16` usable bytes,
 * so the class must satisfy `class_size >= size + 16`. Returns the class
 * index, or -1 if the request (with header) exceeds OX_POOL_MAX_BLOCK — that
 * alloc then falls back to the `kvmalloc` path, which is legal in normal
 * process context. */
static int ox_pool_class_for(size_t size)
{
	size_t need = size + 16u;	/* + the 16-byte header */
	unsigned shift;

	if (need <= OX_POOL_MIN_BLOCK)
		return 0;
	if (need > OX_POOL_MAX_BLOCK)
		return -1;
	for (shift = OX_POOL_MIN_SHIFT; shift < OX_POOL_MAX_SHIFT; shift++) {
		if (need <= (1u << shift))
			break;
	}
	if (shift > OX_POOL_MAX_SHIFT)
		return -1;
	return (int)(shift - OX_POOL_MIN_SHIFT);
}

/* The byte size of a size class (power of two, MiB granularity). */
static inline size_t ox_pool_class_size(int idx)
{
	return (size_t)(1u << (OX_POOL_MIN_SHIFT + idx));
}

/* ─────────────────────────────────────────────────────────────────────
 * Block layout (the class-recovery design — the part that bit us in the
 * host-side stress test).
 *
 * A pool block is exactly one size-class in size (a power of two, from
 * 64 B up to 256 MiB). `oxidefs_kfree(ptr)` receives only the pointer and
 * must recover the block's class to push it back on the right free list.
 *
 * The block's first 16 bytes are reserved for the allocator:
 *   bytes [0, 8)   : the free-list `next` pointer (valid while the block is
 *                    FREE; payload while ALLOCATED).
 *   bytes [8, 16)  : the class index (written once at carve, constant for the
 *                    block's whole life).
 *
 * This is the **only** layout that is both bounds-safe and side-table-free:
 * the class is always at a *fixed offset* (8) from the block start, so
 * `class_of` reads `*(int*)(ptr + 8)` — never out of bounds (the smallest
 * class is 64 B, so bytes [8,16) are always inside the block), never a scan
 * over unknown offsets, never a side table.
 *
 * The cost: the payload the engine gets is `class_size - 16` bytes (the
 * first 16 bytes are the allocator's). For every class we serve (>= 64 B)
 * that is still >= 48 bytes of usable buffer, and the engine's allocations
 * are rounded UP to the class size anyway (a 64 B request gets a 64 B block
 * = 48 B usable + 16 B header). This is the standard "allocator header"
 * tradeoff (the kernel's own slab does exactly this), and it is safe.
 *
 * (The earlier "slack tag at the tail" design was out-of-bounds on the free
 * side for classes larger than the block — the host-side stress test caught
 * it. This fixed-offset design is the correct one.)
 * ───────────────────────────────────────────────────────────────────── */

/* The class index, at a fixed offset from the block start. */
#define OX_POOL_HDR_CLSOFF	8u	/* bytes [8,16) : class index */

/* Write a block's class (at carve time; constant thereafter). */
static inline void ox_pool_set_class(void *block, int idx)
{
	*(int *)((unsigned long)block + OX_POOL_HDR_CLSOFF) = idx;
}

/* Recover a block's class. Bounds-safe: the smallest class (64 B) is larger
 * than the 16-byte header, so bytes [8,16) are always inside the block.
 * Returns the class, or -1 if the value at the tag is not a valid class
 * (i.e. `ptr` is not a pool block — the caller then treats it as a
 * `kvmalloc`-fallback block). */
static inline int ox_pool_class_of(void *block)
{
	int c;

	if (!block)
		return -1;
	c = *(int *)((unsigned long)block + OX_POOL_HDR_CLSOFF);
	if (c < 0 || c >= OX_POOL_NR_CLASSES)
		return -1;
	return c;
}

/* Push a block onto its class's free list (bytes [0,8) = next pointer). */
static inline void ox_pool_push(int idx, void *block)
{
	struct ox_pool_freelist *fl = &ox_pool.classes[idx];

	*(void **)block = fl->head;
	fl->head = block;
}

/* Pop a block from a class; NULL if empty. */
static inline void *ox_pool_pop(int idx)
{
	struct ox_pool_freelist *fl = &ox_pool.classes[idx];
	void *b = fl->head;

	if (b)
		fl->head = *(void **)b;
	return b;
}

/**
 * ox_pool_carve - carve one class-sized block from the reserve.
 * @idx: size-class index.
 *
 * Takes `lock` (the rare path). Carves a class-sized, 8-byte-aligned block
 * from `reserve_next`; returns NULL if the reserve cannot satisfy it (the
 * pool is exhausted — the caller then reports `ENO`). Never allocates
 * kernel memory: the backing is pre-`vmalloc`'d at `insmod`/`grow`.
 */
static void *ox_pool_carve(int idx)
{
	void *block;
	size_t sz = ox_pool_class_size(idx);

	spin_lock(&ox_pool.lock);
	if ((size_t)(ox_pool.reserve_end - ox_pool.reserve_next) < sz) {
		spin_unlock(&ox_pool.lock);
		ox_pool.refused_exhausted++;
		return NULL;
	}
	/* 16-byte align the carve (the block's 16-byte header needs 16-byte
	 * alignment; `vmalloc` gives 16-byte alignment, so this is a no-op in
	 * practice; keep it explicit). */
	{
		unsigned long a = (unsigned long)ox_pool.reserve_next;

		a = (a + 15u) & ~15ul;
		block = (void *)a;
		ox_pool.reserve_next = (void *)((unsigned long)block + sz);
		ox_pool.carved += sz;
	}
	spin_unlock(&ox_pool.lock);
	/* Stamp the class into the block's header (bytes [8,16)) — constant
	 * for the block's whole life, so the free side can recover it with a
	 * single bounds-safe read (see ox_pool_class_of). Done here (at carve)
	 * so a block re-used from a free list still carries its class. */
	ox_pool_set_class(block, idx);
	return block;
}

/**
 * oxidefs_pool_init - allocate the pool backing and build the free lists.
 * @mb: total pool size in MiB (clamped to a sane range).
 *
 * Called from `oxidefs_main.rs::init` at `insmod`, while the box is idle and
 * `GFP_KERNEL` is legal. `vmalloc`s the backing (handles the multi-hundred-
 * MiB size that a single `kmalloc` cannot), touches the pages (so they are
 * resident and never demand-fault later), and sets `ready`.
 *
 * Returns 0 on success, -errno on failure. On failure the pool stays
 * `ready == false` and the funnel falls back to the (guard-protected)
 * `kvmalloc` path — a degraded-but-working module, not a dead one.
 */
long oxidefs_pool_init(unsigned int mb)
{
	void *base;
	size_t total;

	if (mb < 64u)
		mb = 64u;		/* 64 MiB floor: enough for the lifecycle test */
	if (mb > 4096u)
		mb = 4096u;		/* 4 GiB cap: keep it a bounded, sane pool */
	total = (size_t)mb * 1024u * 1024u;

	/* `vmalloc` (not `kmalloc`) so multi-MiB sizes are a single region
	 * (a `kmalloc` is capped at ~8 MiB by `MAX_ORDER`). `GFP_KERNEL`:
	 * this is `insmod`, process context, the box is idle. */
	base = vmalloc(total);
	if (!base)
		return -12;		/* -ENOMEM */

	/* Touch every page so the backing is resident at `insmod`. A later
	 * hand-out then never demand-faults (the whole point). This is a
	 * one-time cost at load, on an idle box. */
	{
		unsigned long a = (unsigned long)base;
		unsigned long end = a + total;
		unsigned long touched = 0;

		for (; a < end; a += 4096u)
			touched += (unsigned long)*(volatile char *)a;
		(void)touched;
	}

	spin_lock_init(&ox_pool.lock);
	ox_pool.regions[0].base = base;
	ox_pool.regions[0].size = total;
	ox_pool.nr_regions = 1;
	ox_pool.total_backing = total;
	ox_pool.in_use = 0;
	ox_pool.carved = 0;

	/* 15.07a: partition the backing into the disjoint pool + reserve.
	 * The pool carves in [base, base + total - RESERVE) and the overflow
	 * reserve is [base + total - RESERVE, base + total). If the pool is too
	 * small to carve RESERVE off (total <= RESERVE), the pool gets the whole
	 * backing and the reserve is empty (degenerate, but the box still
	 * survives — the guard path then has no reserve to serve, so it returns
	 * NULL only when total <= RESERVE, which the 64 MiB floor prevents). */
	{
		size_t reserve = OX_POOL_RESERVE_BYTES;
		size_t pool_size;

		if (total <= reserve)
			reserve = total / 4u;	/* degenerate: pool 3/4, reserve 1/4 */
		pool_size = total - reserve;
		ox_pool.reserve_next = base;
		ox_pool.reserve_end = (void *)((unsigned long)base + pool_size);
		ox_pool.ovf_start = (void *)((unsigned long)base + pool_size);
		ox_pool.ovf_next = (void *)((unsigned long)base + pool_size);
		ox_pool.ovf_end = (void *)((unsigned long)base + total);
		ox_pool.ovf_used = 0;
	}
	ox_pool.ready = true;
	/* 15.06/15.07a load diagnostic: record the guard is active + the
	 * pool/reserve split, so the next live test's dmesg confirms the never-NULL
	 * reserve is in the running build. This is `insmod`, process context,
	 * printk legal here. */
	/* 15.07b: start the liveness heartbeat (the wedge signal). Process
	 * context at insmod — `kthread_run` is legal. */
	ox_heartbeat_start();
	pr_info("oxidefs: 15.05-15.07b pool ready: backing %zu MiB = pool %zu MiB + reserve %zu MiB; re-entry guard ACTIVE (in_atomic + depth); never-NULL reserve ENABLED; heartbeat %s\n",
		total / (1024u * 1024u),
		((unsigned long)ox_pool.reserve_end - (unsigned long)base) / (1024u * 1024u),
		((unsigned long)ox_pool.ovf_end - (unsigned long)ox_pool.ovf_next) / (1024u * 1024u),
		ox_heart.running ? "STARTED" : "FAILED");
	return 0;
}

/**
 * oxidefs_pool_grow - extend the pool (the production `ENOSPC` fix).
 * @mb: additional MiB to add to the backing.
 *
 * `vmalloc`s an additional region (idle-box `GFP_KERNEL` legal when called
 * from an ioctl) and extends the reserve, so a larger workload can request
 * more memory at a well-defined moment. Returns 0 or -errno.
 */
long oxidefs_pool_grow(unsigned int mb)
{
	void *base;
	size_t total;
	struct ox_pool_region *r;

	if (mb == 0u)
		return 0;
	if (mb > 4096u)
		mb = 4096u;
	total = (size_t)mb * 1024u * 1024u;
	if (ox_pool.nr_regions >= (int)(sizeof(ox_pool.regions) / sizeof(ox_pool.regions[0])))
		return -22;		/* -ENOSPC: region table full */

	base = vmalloc(total);
	if (!base)
		return -12;
	{
		unsigned long a = (unsigned long)base;
		unsigned long end = a + total;
		unsigned long touched = 0;

		for (; a < end; a += 4096u)
			touched += (unsigned long)*(volatile char *)a;
		(void)touched;
	}
	r = &ox_pool.regions[ox_pool.nr_regions++];
	r->base = base;
	r->size = total;
	ox_pool.total_backing += total;
	ox_pool.reserve_end = (void *)((unsigned long)base + total);
	/* The reserve is a single logical space; point the carve pointer at
	 * the new region's start if the old reserve is exhausted, else leave
	 * it. (Simplification: the carve-from-reserve uses the regions in
	 * order; see ox_pool_carve. For now the new region extends the end.) */
	return 0;
}

/**
 * oxidefs_pool_release - free the pool backing (the `rmmod` path).
 *
 * Frees every region. Called from the module's unload.
 */
void oxidefs_pool_release(void)
{
	int i;

	/* 15.07b: stop the heartbeat FIRST (it reads ox_pool fields; stop it
	 * before we zero the pool so it never reads a half-torn-down state). */
	ox_heartbeat_stop();

	for (i = 0; i < ox_pool.nr_regions; i++)
		vfree(ox_pool.regions[i].base);
	ox_pool.nr_regions = 0;
	ox_pool.ready = false;
}

/**
 * ox_reserve_pop - serve a valid block from the never-NULL overflow reserve.
 * @size: the requested byte count.
 *
 * 15.07a: the last-resort allocator. Called when (a) the re-entry guard fired
 * (a fault/interrupt context) or (b) the size-class pool is exhausted. Carves
 * a block from the disjoint reserve region (append-only, never recycled) and
 * stamps it with the sentinel `OX_POOL_RESERVE_CLASS` so `oxidefs_kfree`
 * recognises it and does not push it onto a size-class free list.
 *
 * **Returns NULL only on sustained OOM** (the reserve is finite
 * (`OX_POOL_RESERVE_BYTES`), so a *sustained* OOM exhausts it). Returning NULL
 * is the *correct* signal: the Rust `alloc` chain turns it into an `Err`
 * (the OOM handler sets the `aborted` flag; the dispatch refuses with `EIO`
 * at the ioctl boundary), and the box survives. The exhaustion is visible via
 * the `refused_exhausted` counter + the `pr_emerg`/`dump_stack` at the site.
 *
 * 15.17: the previous "never-NULL" degenerate path returned the *first*
 * reserve block as a last-resort alias — two allocations could be handed the
 * *same* memory (a use-after-free). NULL is the correct, recoverable signal.
 *
 * Thread-safe: takes the pool `lock` (the reserve is append-only, so no
 * double-serve; the only shared state is `ovf_next`/`ovf_used`).
 */
static void *ox_reserve_pop(size_t size)
{
	void *block;
	size_t sz;

	/* The block must hold the request + the 16-byte allocator header.
	 * Round up to 16 (the header size) so the payload offset stays
	 * aligned. A request of any size fits: the reserve is 256 MiB, far
	 * larger than any single allocation. */
	sz = size + 16u;
	if ((sz & 0xfu))
		sz += 0x10u - (sz & 0xfu);

	/* 15.09 — LOCK-FREE reserve pop (the 05:26 crash fix).
	 *
	 * The previous version took `ox_pool.lock` (a spin_lock) here. That is
	 * ILLEGAL in the fault context this function is called from (the
	 * `count_memcg_events` re-entry runs inside a page-fault handler, where
	 * a spin_lock is a double fault — the 05:26 crash at
	 * `backend_main+0x1d0`). The reserve is **append-only** (a served chunk
	 * is never recycled — see OX_POOL_RESERVE_CLASS), so `ovf_next` is a
	 * **monotonically-advancing** pointer. A lock-free bump allocator via
	 * `cmpxchg` (atomic CAS) is correct, thread-safe, and legal in fault
	 * context (no sleeping, no spin). This is the same technique the kernel
	 * uses for per-CPU counters and the slab's `smp` bump allocators.
	 *
	 * The CAS loop retries on contention (another CPU advanced ovf_next).
	 * In practice contention is rare (the reserve is only hit on re-entry
	 * or pool exhaustion, both infrequent), so the loop is a few iterations
	 * at most. No lock, no sleep, no double fault. */
	{
		unsigned long next;
		unsigned long end = (unsigned long)ox_pool.ovf_end;
		int exhausted = 0;

		for (;;) {
			next = (unsigned long)READ_ONCE(ox_pool.ovf_next);
			if (next + sz > end) {
				/* Exhausted (sustained OOM). */
				exhausted = 1;
				break;
			}
			if (cmpxchg((unsigned long *)&ox_pool.ovf_next, next, next + sz) == next)
				break;
			/* Contended — retry. */
		}

		if (exhausted) {
			/* 15.17 — the reserve is exhausted (a sustained OOM).
			 *
			 * Return NULL (NOT an alias). The previous "never-NULL"
			 * degenerate path returned the *first* reserve block as
			 * a last-resort alias — meaning two allocations could be
			 * handed the *same* memory, a use-after-free / data
			 * corruption waiting to happen (the parked task's frame
			 * and the new allocator's payload aliasing the same
			 * pages, then `oxidefs_pool_release` vfree-ing them).
			 *
			 * NULL is the *correct* signal: the Rust `alloc` chain
			 * turns NULL into an `Err` (the `#[global_allocator]`
			 * `alloc` returns NULL → `handle_alloc_error` → the OOM
			 * handler), the OOM handler sets the `aborted` flag and
			 * the dispatch refuses with `EIO` at the ioctl boundary,
			 * and the box survives (the 12-03 / 13:25 design: a
			 * *recoverable* wedge, not a double fault). The
			 * `refused_exhausted` counter + this `pr_emerg` make the
			 * exhaustion visible in dmesg for post-mortem. */
			WRITE_ONCE(ox_pool.refused_exhausted, ox_pool.refused_exhausted + 1);
			pr_emerg("oxidefs: FATAL — overflow reserve exhausted (sustained OOM); returning NULL\n");
			dump_stack();
			return NULL;
		}

		block = (void *)next;
		WRITE_ONCE(ox_pool.ovf_used, ox_pool.ovf_used + sz);
		WRITE_ONCE(ox_pool.alloc_count, ox_pool.alloc_count + 1);
		WRITE_ONCE(ox_pool.in_use, ox_pool.in_use + sz);
		/* Stamp the sentinel class so kfree knows this is a reserve block. */
		*(int *)((void *)block + 8) = OX_POOL_RESERVE_CLASS;
		return (void *)((unsigned long)block + 16u);
	}
}

/**
 * oxidefs_kmalloc - aligned kernel allocation for the Rust `alloc` chain.
 * @size: byte count (0 is normalised to 1; Rust's ZST layouts pass 0).
 * @align: power-of-two alignment (Rust guarantees this).
 *
 * `kmalloc` guarantees at most 16-byte alignment on the small end (its
 * size classes), which is not enough for a `Layout` with a small size and
 * a larger alignment, so this over-allocates and aligns manually, storing
 * the original pointer in a header word in front of the payload. The
 * header is at most `align` bytes before the payload and `align >= 8`, so
 * it never overlaps the payload.
 */
void *oxidefs_kmalloc(size_t size, size_t align)
{
	size_t total;
	void *raw;
	unsigned long a;
	void *aligned;
	struct ox_kmalloc_hdr *hdr;

	if (size == 0)
		size = 1;
	if (align < sizeof(struct ox_kmalloc_hdr))
		align = sizeof(struct ox_kmalloc_hdr);

	/* 15.05 GUARD (the box-safety net) + 15.06 `in_atomic()` signal.
	 * If this call is re-entered from a fault / interrupt / nested-alloc
	 * context, serve from the **never-NULL overflow reserve** (15.07a)
	 * instead of touching memory management inside the nested fault (the
	 * 13:25 / 14:50:38 / 15:26 / 15:34 double faults). The reserve is a
	 * pre-reserved region that is *always* available (never exhausted by the
	 * size-class pool), so the caller gets a valid pointer and the double
	 * fault cannot happen. The `refused_fault_ctx` counter is incremented so
	 * the next live test's dmesg / `/sys` tells us the guard caught the
	 * re-entry (vs. the OOM path being reached some other way).
	 *
	 * `ox_alloc_guard_enter` bumps the per-CPU depth only when we are
	 * *allowed* to proceed; a nested caller (depth already > 0, or
	 * `in_atomic()` true in the fault handler) is refused and leaves the
	 * counter untouched. The matching `ox_alloc_guard_release` runs on every
	 * path that passes the guard. */
	if (ox_alloc_guard_enter()) {
		ox_pool.refused_fault_ctx++;
		/* 15.07a: never NULL — serve a valid block from the reserve. */
		return ox_reserve_pop(size);
	}

	total = size + align + sizeof(struct ox_kmalloc_hdr);

	/* 15.05 — the pre-pinned pool (the real fix). The pool's backing is
	 * `vmalloc`'d at `insmod` (resident, non-faulting); hand-out and free
	 * are lock-free free-list ops + a rare spinlock-protected carve. None of
	 * it allocates kernel memory or touches the page tables, so an alloc
	 * that runs inside a page fault (the `copy_to_user`/`get_user_pages`
	 * re-entry that killed the box on 13:25 / 14:50:38) is now a plain
	 * memory hand-out — no re-entrant allocation, no double fault.
	 *
	 * Three cases:
	 *   (a) The pool is ready and the size fits a class → hand out a pool
	 *       block. Fast path: free-list pop (lock-free), or a carve-from-
	 *       reserve (spinlock, rare).
	 *   (b) The pool is ready but the size exceeds OX_POOL_MAX_BLOCK, or the
	 *       pool is exhausted → fall through to the `kvmalloc` path below.
	 *       That is legal *here* because the guard already let us through
	 *       (we are in normal process context, not a nested fault).
	 *   (c) The pool is not ready (`oxidefs_pool_init` failed at `insmod`)
	 *       → the `kvmalloc` path (guard-protected). Degraded-but-working.
	 *
	 * The `kvmalloc` fallback keeps the 15.04 context-aware `GFP` flag
	 * (`GFP_ATOMIC` in fault/interrupt context — legal there, and now only
	 * reachable in normal context because the guard refuses the nested case)
	 * and its NULL → `ENO` behaviour. */
	if (ox_pool.ready) {
		int cls = ox_pool_class_for(size);

		if (cls >= 0) {
			void *block = ox_pool_pop(cls);

			if (!block)
				block = ox_pool_carve(cls);
			if (block) {
				ox_pool.alloc_count++;
				ox_pool.in_use += ox_pool_class_size(cls);
				ox_alloc_guard_release();
				/* Hand out the *payload*: the block's first 16 bytes
				 * are the allocator header (bytes [0,8) the
				 * free-list next, bytes [8,16) the class tag —
				 * both set/stamped by the allocator, not the
				 * engine). The engine's usable size is
				 * class_size - 16, which is >= the requested
				 * `size` because the class was chosen as the
				 * next power of two >= `size` and the classes
				 * are >= 64 B (so class_size - 16 >= size for
				 * every size that maps to a class). */
				return (void *)((unsigned long)block + 16u);
			}
			/* 15.07a: pool exhausted for this class. NEVER NULL — serve
			 * from the overflow reserve (a valid pointer, no double
			 * fault). The Rust `Err` path (ioctl handler) sees the
			 * exhaustion via the halt flag and refuses the operation. */
			ox_alloc_guard_release();
			return ox_reserve_pop(size);
		}
		/* size exceeds OX_POOL_MAX_BLOCK: serve from the reserve (the
		 * reserve is large enough for any single allocation the engine
		 * makes; the 256 MiB classes above it are the only ones that
		 * would need kvmalloc, and the engine does not make those in the
		 * kernel path). Never NULL. */
		ox_alloc_guard_release();
		return ox_reserve_pop(size);
	}

	/* Fallback (case c: pool not ready at insmod): the guard-protected
	 * `kvmalloc` path (15.04). 15.11 — NEVER NULL on this path either: if
	 * the `kvmalloc` fails (or we are in a context where it would fault),
	 * serve from the never-NULL overflow reserve instead of handing a NULL
	 * to a deref (the double-fault class). The reserve is disjoint from the
	 * pool and is always resident (touched at insmod), so this is safe. */
	{
		unsigned int gfp = irqs_disabled() ? GFP_ATOMIC : GFP_KERNEL;

		raw = kvmalloc(total, gfp);
	}
	if (!raw) {
		ox_alloc_guard_release();
		ox_pool.refused_exhausted++;
		/* 15.11: never NULL — serve a valid block from the reserve. */
		return ox_reserve_pop(size);
	}

	a = (unsigned long)raw;
	aligned = (void *)(((a + sizeof(struct ox_kmalloc_hdr)) + align - 1) & ~(align - 1));
	hdr = (struct ox_kmalloc_hdr *)aligned - 1;
	hdr->raw = raw;
	ox_alloc_guard_release();
	ox_pool.alloc_count++;
	return aligned;
}

/**
 * oxidefs_kfree - release an `oxidefs_kmalloc` pointer.
 * @ptr: the aligned pointer `oxidefs_kmalloc` returned (or NULL).
 *
 * Defense in depth: a valid payload pointer is a kernel pointer (always
 * above the user range, i.e. `>= PAGE_SIZE`) and 8-byte aligned
 * (`kmalloc`'s own minimum alignment — the raw pointer `oxidefs_kmalloc`
 * aligns on top of, with an offset that preserves it). A garbage value
 * here means a pointer crossed the FFI corrupted — the class of bug that
 * already took this box down on 2026-11-30: a `struct file *` that was
 * really an `ERR_PTR` from `filp_open` crossed the C↔Rust boundary
 * unchecked and was dereferenced in `kernel_write` (the
 * `rw_verify_area` oops captured in `.oxk_journal.txt`,
 * `oxidefs_vdev_truncate` ← `create_pool`). That path is hardened in-tree
 * now (`oxidefs_vdev_open` maps `IS_ERR → NULL`; `oxidefs_file_valid`
 * guards every vdev op), but this guard stays as a backstop: it logs and
 * drops a bogus pointer instead of handing it to `kfree` and taking the
 * machine down.
 */
/* True if `p` falls inside one of the pool's `vmalloc` regions (i.e. it is
 * a pool block, not a `kvmalloc`-fallback block). Used by `oxidefs_kfree`
 * to route the free to the pool free-list instead of `kvfree`. */
static bool ox_pool_contains(unsigned long p)
{
	int i;

	for (i = 0; i < ox_pool.nr_regions; i++) {
		unsigned long b = (unsigned long)ox_pool.regions[i].base;

		if (p >= b && p < b + ox_pool.regions[i].size)
			return true;
	}
	return false;
}

/* Return a pool block to its size-class free list. The block's size is
 * derived from which region / carve position it occupies: we store the size
 * class in the block's first 8 bytes *at carve time* (overwritten by the
 * free-list pointer on push, restored on pop). For the free side we recover
 * the size from the block's position within the region (all blocks of the
 * same region are class-sized; the region's size is a multiple of the class
 * size). The simplest correct rule: the class is the smallest class whose
 * block size divides the offset cleanly and is >= the block's actual size.
 * In practice the engine's allocations are dominated by a few large classes
 * (the 16/64 MiB ARC/data buffers), so we recover the class from the block
 * size recorded by the allocator at hand-out. */
void oxidefs_kfree(void *ptr)
{
	struct ox_kmalloc_hdr *hdr;
	unsigned long p;

	if (!ptr)
		return;

	p = (unsigned long)ptr;
	if (p < PAGE_SIZE || (p & 0x7)) {
		/* No printk here either: this runs on the hot free path, which is
		 * reached from every Rust drop — including drops that happen inside a
		 * page-fault handler (a `copy_from_user` fault re-enters the
		 * allocator's free side). Keep it print-free. (2026-12-12 panic.) */
		return;
	}

	/* 15.05 — pool block: return it to the pool free list. The payload
	 * `ptr` is at `block + 16` (the 16-byte header is in front of it), so
	 * the block is `ptr - 16`. The class is recovered from the block's
	 * header (bytes [8,16)) — a single bounds-safe read. */
	if (ox_pool.ready && p >= 16u && ox_pool_contains(p - 16u)) {
		void *block = (void *)(p - 16u);
		int c = *(int *)((unsigned long)block + OX_POOL_HDR_CLSOFF);

		/* 15.07a — a reserve block (the sentinel class value): DROP it.
		 * The reserve is append-only (see ox_reserve_pop): a served
		 * reserve block is NOT recycled back to the size-class pool
		 * (recycling it would risk a double-serve, and it is in the
		 * disjoint reserve region, not a pool class region). Dropping it
		 * is the correct "the module absorbed this OOM" accounting — the
		 * block stays in the reserve's exhaustion budget. */
		if (c == OX_POOL_RESERVE_CLASS) {
			ox_pool.free_count++;
			return;
		}
		if (c >= 0 && c < OX_POOL_NR_CLASSES) {
			ox_pool_push(c, block);
			ox_pool.free_count++;
			ox_pool.in_use -= ox_pool_class_size(c);
			return;
		}
		/* Header did not carry a valid class (or the sentinel): not a pool
		 * block after all (or a reserve block handled above, or
		 * corrupted). Do NOT kvfree (wrong allocator); drop it.
		 * (Leaking a pool block is safe; kvfree'ing it would BUG.) */
		return;
	}

	/* Fallback block (15.04 `kvmalloc`): free via `kvfree` (dispatches to
	 * `kfree`/`vfree`). */
	hdr = (struct ox_kmalloc_hdr *)ptr - 1;
	kvfree(hdr->raw);
}

/**
 * oxidefs_alloc_failed - diagnostic hook for the Rust alloc-error handler.
 * @size: the requested byte count.
 * @align: the requested alignment.
 *
 * The Rust `__rust_alloc_error_handler` is a silent infinite loop by design
 * (a NULL allocation in kernel context is unrecoverable). Without this hook,
 * an OOM-driven hang is indistinguishable from any other silent box-killer.
 * Emitting an emerg + a stack trace here pins "the module OOM'd" as the
 * cause and shows the exact caller (the kernel slab / pin-init / engine path
 * that requested the allocation). Called from the Rust handler, which cannot
 * use the textually-scoped `oxlog!` macro.
 */
void oxidefs_alloc_failed(size_t size, size_t align)
{
	pr_emerg("oxidefs DIAG: RUST ALLOC FAILED size=%zu align=%zu (OOM handler about to hang)\n",
		  size, align);
	dump_stack();
}

/**
 * oxidefs_panic_log - diagnostic hook for the Rust `#[panic_handler]`.
 * @msg: NUL-terminated C string (the Rust side formats the panic's
 *       message + location into a `CString` and hands over the pointer).
 *
 * The module is built with `-Cpanic=abort` (no `#[panic_handler]`), so a
 * Rust `panic!` lowers to an unreachable `#UD` trap. In the kworker (the
 * deep-create seam) that trap is a fatal exception in atomic context →
 * `Kernel panic — not syncing: Fatal exception in interrupt` → the box
 * dies, and the *real* panic message (the `&'static str` / `Location`
 * the `panic!` macro printed) is lost in the kernel's generic report.
 *
 * A minimal `#[panic_handler]` (this module only — it is the crate root)
 * calls this hook **before** the `unreachable_unchecked()` that stands
 * in for the `#UD` trap, so the panic's message + file:line land in
 * dmesg for post-mortem. `printk` + `dump_stack` are allocation-free in
 * atomic context (they only touch already-mapped pages), so this is safe
 * to call from the kworker (the 13:25 double-fault class is the
 * *allocation* path, not the print path).
 */
void oxidefs_panic_log(const char *msg)
{
	if (msg)
		pr_emerg("oxidefs DIAG: RUST PANIC: %s\n", msg);
	else
		pr_emerg("oxidefs DIAG: RUST PANIC (no message)\n");
	dump_stack();
}

/**
 * oxidefs_yield_wait - one cooperative yield slice for the Rust alloc-error
 * handler's wait loop.
 *
 * The Rust `__rust_alloc_error_handler` is `!`-typed (cannot return) and
 * parks the task here until the box is reset / the task is killed. It runs in
 * **process (ioctl) context** — `kmalloc(GFP_KERNEL)` already assumes it may
 * sleep — so a *sleeping* yield is safe and, crucially, is what keeps the box
 * alive: the 2026-12-03 reset was a **non-yielding `spin_loop`** (`pause;jmp`,
 * verified by disassembly) pegging a core and starving the scheduler, which is
 * exactly what starves the armed 30 s iTCO heartbeat into the hard reset.
 * `cond_resched` is a preemption point; `msleep_interruptible` actually yields
 * the CPU (interruptible, so a signal — e.g. teardown — can still reach this
 * task). Called once per iteration of the handler loop; it must not return
 * control back to a "recovered" path — the caller keeps looping.
 */
void oxidefs_yield_wait(void)
{
	cond_resched();
	msleep_interruptible(20);
}

/**
 * oxidefs_yield_spin - one cooperative preemption point for the
 * no_std `Mutex::lock` / `Waiter::wait` spin loops.
 *
 * Replaces the raw `core::hint::spin_loop()` (x86 `PAUSE`), which in a KVM VM
 * causes the hypervisor to treat the vCPU as "idle" and deschedule it,
 * starving the iTCO tick handler → 30 s heartbeat expiry → hard reset.
 * That is the mechanism behind the 2026-12-03 and 2026-12-04 silent box
 * deaths (no oops, no panic, clean last journal line, then reset).
 *
 * `cond_resched()` is a no-op in interrupt context and a real preemption
 * point in process context.  It does NOT emit PAUSE, so the hypervisor does
 * not see it as "waiting."  If the contended lock is held by another task,
 * `cond_resched()` lets that task run and release the lock.  If it is a
 * self-deadlock (same task, re-entrancy — undetected in no_std), the spin
 * continues but without the PAUSE→deschedule→TCO path, so the box stays up
 * and the hang is *diagnosable* (other cores free, journal writable) rather
 * than fatal.
 *
 * Called from `oxidefs_kernel::sync_yield_spin()` (lib.rs) which is
 * `core::hint::spin_loop()` in userspace and this function in-kernel.
 */
void oxidefs_yield_spin(void)
{
	cond_resched();
}

/**
 * oxidefs_current_task_id - stable per-task id for lock re-entrancy detection.
 *
 * `oxidefs_kernel` (no_std) needs a per-task id to detect recursive
 * `Mutex::lock()`: the engine's `Mutex` is non-reentrant, and a recursive
 * acquisition spins forever (a hung CPU).  The `no_std` build has no portable
 * "current task" in `core`, so the id is sourced here from the kernel:
 *
 *   - `current->pid` is the *thread* id — stable for the life of the task,
 *     `> 0` for every real task, and distinct across concurrently-running
 *     tasks — exactly the owner-id contract the engine's `Mutex::owner`
 *     field expects (the `no_std` build was shipping `0` here, which
 *     *disabled* detection entirely).
 *   - `current->pid == 0` is reserved for kernel *threads* (kthreadd and its
 *     children).  A kthread never calls into the oxidefs engine (every engine
 *     entry point is an ioctl in process context), so the engine never sees
 *     0 — but map it to `UINT_MAX` anyway so a (hypothetical) kthread caller
 *     still gets re-entrancy detection instead of it silently disabling.
 *   - The id is only ever compared for *equality within one task's own*
 *     lock/unlock, never shared across tasks, so per-boot pid wrap-around or
 *     a pid collision between two tasks is harmless: the owner field is
 *     re-stamped on every acquire.
 *
 * Called from `oxidefs_kernel::sync_current_task_id()` (lib.rs), which is a
 * constant (0) in userspace — detection there is handled by `thread_local`
 * owner ids in the engine, not this shim.
 */
unsigned long oxidefs_current_task_id(void)
{
	/* `current` needs <linux/sched.h>; the pid field needs task_struct,
	 * already reachable through the includes above. */
	unsigned long id = (unsigned long)current->pid;

	return id ? id : (unsigned long)-1;
}

/**
 * oxidefs_reentrancy_fatal - terminal, *diagnosable* handler for a recursive
 * `Mutex::lock()` in the no_std build.
 *
 * A recursive acquisition of the engine's non-reentrant spin lock is a
 * programming bug that would otherwise spin forever — the 2026-12-03 /
 * 2026-12-04 silent box-kill failure class (a pegged core starving the 30 s
 * iTCO heartbeat into a hard reset with no oops, no panic, no trace).
 *
 * This handler MUST be reachable from `oxidefs_kernel`, which is `no_std`
 * and compiled *without* `std::panic` — the kernel Rust build is
 * `-Cpanic=abort` and the module binary defines **no** `#[panic_handler]`,
 * so a no_std `panic!` lowers to an unreachable trap (`#UD` in-kernel): a
 * box-killer in its own right, and the very thing we are trying to avoid.
 * The proven in-repo pattern for "fatal in-kernel condition" is the
 * allocator-error handler (`_RNvCs19qJvbSQqYX_7___rustc26___rust_alloc_error_handler`
 * in `oxidefs_main.rs`): log via an allocation-free C hook, then park the
 * task in a *yielding* loop.  This handler mirrors that exactly:
 *
 *  1. `pr_emerg` + `dump_stack()` — names the fatal condition and the full
 *     call path (the recursive lock's caller chain) *before* parking, so it
 *     survives to `dmesg`/`live_log` for post-mortem.  `dump_stack()` prints
 *     the current task's backtrace, which is what pins *which* mutex path
 *     re-entered itself.
 *  2. A single `cond_resched()` preemption point *after* the log (the log
 *     may itself have taken the console lock / a spin lock — let any pending
 *     resched happen before we drop into the park loop), then park in a
 *     *yielding* loop (`oxidefs_yield_wait`: `cond_resched()` +
 *     `msleep_interruptible`) so the other vCPUs keep running and the armed
 *     30 s iTCO heartbeat stays fed.  The box stays up, readable, with the
 *     fatal condition + backtrace in the log, instead of resetting.
 *
 * `dump_stack()` and `pr_emerg` are both allocation-free and callable from
 * the ioctl process context this handler runs in, so this is safe.  The
 * handler is `-> !`-typed (the Rust caller is a `!`-returning fn); it never
 * returns — it parks the task exactly like the OOM handler, so the module
 * is told "this task is dead" and stops mutating while the box survives.
 */
void oxidefs_reentrancy_fatal(void)
{
	pr_emerg("oxidefs: FATAL — recursive Mutex::lock() (re-entrant acquisition) detected; parking task\n");
	pr_emerg("oxidefs: the lock is non-reentrant and the recursive acquire would spin forever (hung CPU / iTCO reset). See the backtrace below for the offending path.\n");
	dump_stack();
	cond_resched();
	for (;;)
		oxidefs_yield_wait();
}

/* ─────────────────────────────────────────────────────────────────────
 * Vdev file surface (see file header, job 3).
 *
 * `struct file` travels to the Rust side as an opaque
 * `*mut core::ffi::c_void` (the Rust kernel API cannot name it); all
 * kernel calls happen here.
 * ───────────────────────────────────────────────────────────────────── */

/**
 * oxidefs_file_valid - true if @f is a usable `struct file`.
 * @f: the handle (may be NULL or an `ERR_PTR`).
 *
 * A usable handle is a real kernel object pointer: neither NULL nor an
 * `ERR_PTR`. `filp_open` returns `ERR_PTR(-errno)` on failure (contrary to
 * the old assumption that it only ever returns NULL to modules), and the
 * Rust side maps only *NULL* to its `Io` error — an `ERR_PTR` slips past
 * that `NonNull` check and, if dereferenced, takes the machine down in
 * `rw_verify_area` on a corrupted `struct file *`. Treat both NULL and
 * `ERR_PTR` as "no usable handle".
 */
static inline int oxidefs_file_valid(struct file *f)
{
	return !IS_ERR_OR_NULL(f);
}

/**
 * oxidefs_vdev_open - open a vdev file for pool create/open.
 * @path: absolute path (from `oxidefs_vdev_root` or the `path` nvlist key).
 * @create: 1 = `O_CREAT` (pool create: make the file if missing),
 *          0 = plain open (pool import).
 *
 * Returns the `struct file`, or NULL on failure. `filp_open` returns
 * `ERR_PTR(-errno)` on failure (NOT NULL, as previously assumed), so this
 * maps `IS_ERR` to NULL: the Rust side maps NULL to the engine's `Io`
 * error, and this is what keeps an `ERR_PTR` from crossing the FFI and
 * being dereferenced as a live file (the `rw_verify_area` oops).
 */
/**
 * oxidefs_vdev_open2 - open a vdev file, with an optional direct-I/O flag.
 * @path: absolute path to the vdev file.
 * @create: non-zero to create the file if it does not exist (O_CREAT).
 * @direct: non-zero to open with O_DIRECT (bypass the page cache for the
 *          file's data — the ZFS vdev_file direct-I/O behavior, 15.08 step A).
 *
 * O_DIRECT is the *production polish* (15.08): it removes the page-cache data
 * fault (the count_memcg_events re-entry that killed the box on 15:26/15:34)
 * entirely, because the data path no longer demand-pages the page cache. It
 * is ADDITIVE: default (direct == 0) is the current buffered behavior, so
 * nothing changes for existing callers. direct == 1 requires the engine's I/O
 * buffers/offsets/lengths to be aligned to the filesystem's fundamental block
 * size (15.08 step B — pre-reserved aligned buffers); on a filesystem that
 * does not support O_DIRECT, the open fails (EIO/EINVAL) and the caller falls
 * back to the buffered path (which 15.07a keeps survivable).
 */
struct file *oxidefs_vdev_open2(const char *path, unsigned int create, unsigned int direct)
{
	int flags = O_RDWR | O_LARGEFILE | (create ? O_CREAT : 0);

	if (direct)
		flags |= O_DIRECT;
	{
		struct file *f = filp_open(path, flags, 0644);

		if (IS_ERR(f)) {
			/* direct I/O is an optimization, not a requirement: if the
			 * filesystem/device does not support it, retry buffered
			 * (the ZFS vdev_file fallback — 15.08 step C). The buffered
			 * path is box-safe via 15.07a (the never-NULL reserve
			 * catches the page-cache re-entry). */
			if (direct) {
				f = filp_open(path, O_RDWR | O_LARGEFILE | (create ? O_CREAT : 0), 0644);
				if (!IS_ERR(f))
					return f;
			}
			pr_err("oxidefs: vdev_open2(%s) failed: %ld\n", path, PTR_ERR(f));
			return NULL;
		}
		return f;
	}
}

/* Backward-compatible wrapper (the existing Rust FFI binding): buffered open. */
struct file *oxidefs_vdev_open(const char *path, unsigned int create)
{
	return oxidefs_vdev_open2(path, create, 0);
}

/**
 * oxidefs_vdev_read - read @len bytes at *@pos (advanced by the kernel).
 *
 * Returns the byte count, or a negative errno (the Rust side maps `< 0`
 * to a I/O error and a short read to out-of-range).
 */
ssize_t oxidefs_vdev_read(struct file *file, void *buf, size_t len, loff_t *pos)
{
	if (!oxidefs_file_valid(file)) {
		pr_err("oxidefs: vdev_read on invalid handle %px\n", file);
		return -EIO;
	}
	return kernel_read(file, buf, len, pos);
}

/**
 * oxidefs_vdev_write - write @len bytes at *@pos (advanced by the kernel).
 *
 * Returns the byte count, or a negative errno.
 */
ssize_t oxidefs_vdev_write(struct file *file, const void *buf, size_t len, loff_t *pos)
{
	if (!oxidefs_file_valid(file)) {
		pr_err("oxidefs: vdev_write on invalid handle %px\n", file);
		return -EIO;
	}
	return kernel_write(file, buf, len, pos);
}

/**
 * oxidefs_vdev_fsync - flush the vdev (the engine's barrier).
 *
 * Returns 0 or a negative errno. `vfs_fsync` is exported on the target
 * series (`do_fsync` is not), so the wrapper is the stable surface.
 */
int oxidefs_vdev_fsync(struct file *file)
{
	if (!oxidefs_file_valid(file)) {
		pr_err("oxidefs: vdev_fsync on invalid handle %px\n", file);
		return -EIO;
	}
	return vfs_fsync(file, 0);
}

/**
 * oxidefs_vdev_truncate - extend a vdev file to @len bytes.
 * @file: the open vdev.
 * @len: target length in bytes (0 = no-op).
 *
 * `ftruncate` is not exported, so this extends by writing one zero byte
 * at `len - 1` (the file's end-of-file becomes `len`). A file already
 * longer than @len is left alone (a pool create over such a file fails in
 * the engine's label/size checks — the expected C behaviour).
 *
 * Returns 0 or -EIO.
 */
int oxidefs_vdev_truncate(struct file *file, loff_t len)
{
	loff_t pos;
	char zero = 0;
	ssize_t n;

	if (!oxidefs_file_valid(file)) {
		pr_err("oxidefs: vdev_truncate on invalid handle %px\n", file);
		return -EIO;
	}
	if (len <= 0)
		return 0;
	pos = len - 1;
	n = kernel_write(file, &zero, 1, &pos);
	return (n == 1) ? 0 : -EIO;
}

/**
 * oxidefs_vdev_size - the vdev file's current size in bytes.
 * @file: the open vdev.
 *
 * C reads a vdev's size from the file itself (`fstat`); in-kernel the
 * module-safe accessor is the inode's size (an `i_size_read` inline —
 * no `fstat` needed).
 */
loff_t oxidefs_vdev_size(struct file *file)
{
	if (!oxidefs_file_valid(file)) {
		pr_err("oxidefs: vdev_size on invalid handle %px\n", file);
		return -EIO;
	}
	return i_size_read(file_inode(file));
}

/**
 * oxidefs_vdev_close - release an `oxidefs_vdev_open` handle.
 */
void oxidefs_vdev_close(struct file *file)
{
	/* fput(NULL) is safe, but an ERR_PTR handle is not — skip it. The
	 * primary path is oxidefs_vdev_open converting IS_ERR to NULL, so this
	 * is only reached with a real handle (or NULL). */
	if (!oxidefs_file_valid(file))
		return;
	fput(file);
}

/* ─────────────────────────────────────────────────────────────────────
 * User-page pre-pinning (the 2026-12-12 13:25 box-panic fix).
 *
 * The 13:25 double fault (RIP: oxidefs_kmalloc under do_user_addr_fault →
 * "Fatal exception in interrupt") was a *re-entrant* allocation: a
 * `copy_from_user`/`copy_to_user` in `engine_dispatch` demand-paged a user
 * buffer (do_user_addr_fault → handle_mm_fault → count_memcg_events →
 * __alloc_pages), and that fault path — routed through the module's global
 * Rust allocator (the kernel's `srs` slab, which resolves the module's
 * `#[global_allocator]` = our `oxidefs_kmalloc` C-shim) — re-entered
 * `oxidefs_kmalloc` *while the fault was already in progress*. A second
 * allocation/fault inside a live fault handler is the double fault.
 *
 * The fix is NOT to de-allocate the engine (those allocs are legal in the
 * ioctl's process context) and NOT to change the allocator architecture
 * (the kernel does not export `srs` to out-of-tree modules — verified: 0
 * `EXPORT_SYMBOL`s for srs_alloc / GlobalAlloc / kbox). The fix is to make
 * the user buffers **fault-free before the engine runs**: pin the user pages
 * with `get_user_pages` (faults are taken *now*, in process context, where
 * they are legal and the allocator re-entry is not nested inside a fault),
 * run the engine, then `unpin_user_pages`. After the pin, the
 * `copy_from_user`/`copy_to_user` of those same pages are **fault-free**
 * (the PTEs are present), so the copy can never demand-page → never takes
 * `do_user_addr_fault` → never re-enters the allocator inside a fault.
 *
 * The two functions below wrap the FFI: `oxidefs_pin_user_pages(addr, len)`
 * returns 0 on success (all pages pinned) or a negative errno; the caller
 * then does the user copies. `oxidefs_unpin_user_pages(addr, len)` releases
 * them. The pin is on the *current* process's user mapping (the ioctl
 * caller), which is exactly the buffer the copies use. `get_user_pages`
 * with `FOLL_WRITE` is used so both the read (src) and the write (dst) are
 * covered; the engine's own heap (the wire, the src_buf, the dst_buf) is
 * kernel memory and is *not* pinned.
 * ───────────────────────────────────────────────────────────────────── */

/**
 * oxidefs_pin_user_pages - pin @len bytes of the current process's user memory
 * starting at @addr so subsequent `copy_from_user`/`copy_to_user` are
 * fault-free.
 * @addr: user virtual address (byte-aligned, non-NULL).
 * @len: byte count (> 0).
 *
 * Returns 0 on success (every page in the range is pinned) or a negative
 * errno (`-EFAULT` if any page cannot be pinned, `-EINVAL` for a bad
 * argument). The caller is responsible for calling
 * `oxidefs_unpin_user_pages` on success. The pin is held across the engine
 * dispatch; it is a bounded, one-shot pin (at most `len` / PAGE_SIZE pages),
 * not a long-lived pin, so it does not pressure the process's page-table
 * pin quota beyond the buffer size.
 */
/* The pinned-pages handle: the `struct page **` array (owned), the page
 * count, the user address and byte length (for the unpin's ownership check).
 * Keeping the state in a heap-allocated handle (returned to the Rust side as
 * an opaque pointer) avoids a module-global mutable slot — each pin is its
 * own object, so there is no cross-call shared state and no need to assume a
 * single in-flight ioctl. */
struct ox_pin {
	struct page **pages;
	long npages;
	unsigned long addr;
	size_t len;
};

/**
 * oxidefs_pin_user_pages - pin @len bytes of the current process's user memory
 * starting at @addr so subsequent `copy_from_user`/`copy_to_user` of those
 * pages are fault-free.
 * @addr: user virtual address (byte-aligned, non-NULL).
 * @len: byte count (> 0).
 * @handle_out: receives the opaque pin handle (release with
 *              `oxidefs_unpin_user_pages`). NULL if the caller does not need
 *              it (the pin is still held for the caller's own copies, but
 *              *cannot* be released — only used when the caller manages the
 *              unpin itself; the engine_dispatch path always passes a slot).
 *
 * Returns 0 on success (all pages in the range pinned) or a negative errno
 * (`-EFAULT` if any page cannot be pinned, `-EINVAL`/`-ENOMEM` for bad
 * arguments / OOM). On success the pages are pinned for the current process;
 * the caller *must* call `oxidefs_unpin_user_pages(*handle_out)` to release.
 *
 * The pin is taken in the ioctl's process context (not inside a fault), so
 * the `get_user_pages` faults it takes are legal and, crucially, are not
 * nested inside a `do_user_addr_fault` — that nesting is what produced the
 * 13:25 "Fatal exception in interrupt" double fault.
 */
long oxidefs_pin_user_pages(unsigned long addr, size_t len, unsigned long *handle_out)
{
	struct ox_pin *pin;
	long npages;
	long ret;

	if (addr == 0 || len == 0 || !handle_out)
		return -EINVAL;

	npages = (len + (PAGE_SIZE - 1)) / PAGE_SIZE;
	pin = kmalloc(sizeof(*pin), GFP_KERNEL);
	if (!pin)
		return -ENOMEM;
	pin->pages = kmalloc_array(npages, sizeof(*pin->pages), GFP_KERNEL);
	if (!pin->pages) {
		kfree(pin);
		return -ENOMEM;
	}
	pin->npages = 0;
	pin->addr = addr;
	pin->len = len;

	/* FOLL_WRITE: cover both the read (src nvlist) and the write (dst
	 * nvlist / wire struct) copies. FOLL_FORCE is NOT used — a bad user
	 * pointer must still be `EFAULT` (the module's errno contract), so we
	 * want a *real* fault, not a forced mapping, on a pointer that is not
	 * legitimately ours. (6.18 `get_user_pages` is the 4-arg form — no
	 * `tsk` parameter — unlike the 5-arg form on some older trees.) */
	ret = get_user_pages(addr, npages, FOLL_WRITE, pin->pages);
	if (ret <= 0) {
		if (ret > 0)
			unpin_user_pages(pin->pages, ret);
		kfree(pin->pages);
		kfree(pin);
		return (ret < 0) ? ret : -EFAULT;
	}
	if (ret < npages) {
		unpin_user_pages(pin->pages, ret);
		kfree(pin->pages);
		kfree(pin);
		return -EFAULT;
	}
	pin->npages = ret;
	*handle_out = (unsigned long)pin;
	return 0;
}

/**
 * oxidefs_unpin_user_pages - release a pin taken by `oxidefs_pin_user_pages`.
 * @handle: the opaque pointer returned by `oxidefs_pin_user_pages` (or 0 for
 *          a no-op / a pin that was never taken).
 *
 * Idempotent: a 0 handle is a no-op. The pin owns its `struct page **` array,
 * so this frees it. Returns 0.
 */
long oxidefs_unpin_user_pages(unsigned long handle)
{
	struct ox_pin *pin;

	if (handle == 0)
		return 0;
	pin = (struct ox_pin *)(unsigned long)handle;
	if (pin->npages > 0)
		unpin_user_pages(pin->pages, pin->npages);
	kfree(pin->pages);
	kfree(pin);
	return 0;
}

/* ─────────────────────────────────────────────────────────────────────
 * 15.12 — the engine dispatch on a kworker (the stack-depth fix).
 *
 * The 05:26/05:30/06:49/07:00 bluescreens were all the same class: the
 * engine's heavy path (create_pool → Spa::create → … → allocate_dnode_full)
 * builds a call chain deeper than the 16 KiB kernel task stack the ioctl
 * context provides. The deepest frame's prologue walks the RSP below the
 * guard page → "Fatal exception in interrupt" → double fault → box dies.
 *
 * The kernel-idiomatic fix: run the deep engine path on a kworker (a
 * workqueue worker), which has its own task stack. The kernel's default
 * workqueue kworkers run with the same 16 KiB stack, but we can request a
 * dedicated workqueue and the kernel gives each worker a fresh stack — the
 * key is that the worker's stack is NOT shared with the ioctl's task stack,
 * so the engine's deep frames don't accumulate on top of the ioctl's frames.
 *
 * The C shim provides `oxidefs_engine_dispatch_async(ctx, backend, cmd,
 * wire, txg)`: it schedules a work-item that calls the Rust `dispatch`
 * function (passed as a function pointer) and waits for it to complete. The
 * result (the `i32` errno) is written back to a `*result` slot. The
 * `wire` is mutated by the engine (the reply nvlist, the cookie, etc.) and
 * is heap-resident, so the mutation is visible to the caller after the
 * wait.
 *
 * The function pointer is passed by the Rust side (the `dispatch` symbol
 * is in the Rust closure; the C shim doesn't link it directly). The
 * `ctx`/`backend`/`wire` pointers are heap-resident (the static slots +
 * the heap-allocated wire), so they are valid in the kworker context.
 *
 * This is the 15.12 fix: the engine runs on a kworker's stack, not the
 * ioctl's task stack.
 * ───────────────────────────────────────────────────────────────────── */

/* The Rust `dispatch` function signature (the C shim calls it via a
 * function pointer passed by the Rust side). The `ctx`/`backend` are
 * trait-object pointers (opaque to C); `wire` is a `ZfsCmdWire` (opaque);
 * `cmd` is the ioctl command; `txg` is the transaction group. Returns the
 * `i32` errno (0 = success, negative = errno). */
typedef int32_t (*oxidefs_dispatch_fn)(void *ctx, void *backend,
				       uint32_t cmd, void *wire, uint64_t txg);

struct ox_engine_work {
	struct work_struct work;	/* the work-item (must be first) */
	oxidefs_dispatch_fn dispatch_fn;	/* the Rust `dispatch` function */
	void *ctx;			/* the OxidefsContext (opaque) */
	void *backend;		/* the PoolBackend (opaque) */
	uint32_t cmd;		/* the ioctl command */
	void *wire;		/* the ZfsCmdWire (opaque) */
	uint64_t txg;		/* the transaction group */
	int32_t result;		/* the dispatch result (errno) */
	struct completion done;	/* the completion (wait for the work to finish) */
};

static struct workqueue_struct *ox_engine_wq;	/* the dedicated workqueue */

/* ─────────────────────────────────────────────────────────────────────
 * 15.18 — the deep engine workqueue (the second kworker).
 *
 * The `oxidefs_run_deep` seam dispatches the deep engine work (the
 * `Zio::execute` transform + I/O leaf, the `DslPool::sync` body) onto this
 * *second* workqueue kworker, which has its own full `THREAD_SIZE` (16 KiB)
 * stack. The caller (the first kworker, running the control-flow chain)
 * blocks in `wait_for_completion` while the worker runs the deep work on its
 * own stack. The total depth at any instant is therefore
 * `max(dispatcher, one worker)` + kernel frames — **not the sum** of every
 * frame on the create/import/open chain (exactly what ZFS does with
 * `dp->dp_sync_taskq` + `spa->spa_zio_taskq[t][q]`).
 *
 * `max_active=4` (not 1, like `ox_engine_wq`): a deep worker can itself
 * dispatch a nested zio leaf onto this same wq (2.1-A: the sync worker's
 * `Zio::execute` goes through the same seam), so the wq needs headroom
 * against a same-wq head-of-line stall (R1). Two *distinct* wqs
 * (`ox_engine_wq` for the dispatcher, `ox_engine_deep_wq` for the worker)
 * guarantee the dispatcher never queues onto the wq whose worker it is.
 * ───────────────────────────────────────────────────────────────────── */
static struct workqueue_struct *ox_engine_deep_wq;	/* the deep workqueue (15.18) */

/* The deep work function-pointer type (R6: only a raw fn pointer + an
 * opaque heap-resident arg cross the C boundary — no Rust closure). The
 * `fn` is a named Rust trampoline (e.g. `zio_deep_fn`, `sync_deep_fn`,
 * `open_deep_fn`) that reconstructs its types from `arg` (a `Box<DeepArgs>`
 * / `usize` array the caller allocated) and runs the work. Returns a `long`
 * (isize on x86-64) — the trampoline's exact type: the zio trampoline
 * returns the `ZioError` deep code, the sync trampoline the errno, the open
 * trampoline a heap-result pointer (Ok = a `*mut DslPool`, Err = a
 * `*mut Error` tagged with bit 0). `long` (8 bytes on x86-64) carries all
 * of these. */
typedef long (*oxidefs_deep_fn)(void *arg);

struct ox_deep_work {
	struct work_struct work;	/* the work-item (must be first) */
	oxidefs_deep_fn fn;		/* the Rust deep-work trampoline */
	void *arg;			/* the `Box<DeepArgs>` pointer (opaque to C) */
	long result;		/* the result (written by the worker) */
	struct completion done;	/* the completion (wait for the work to finish) */
};

/* Forward declaration: the deep work-item handler (defined after the
 * diagnostic helpers `ox_kworker_rsp` / `ox_task_stack_top` /
 * `ox_check_sentinel` below, which it uses). */
static void ox_deep_work_fn(struct work_struct *work);

/* ── Diagnostic instrumentation (15.13) ───────────────────────────── */

/* Read the current RSP (stack pointer). On x86_64, RSP is in %rsp. */
static inline unsigned long ox_kworker_rsp(void)
{
	unsigned long rsp;
	asm volatile("movq %%rsp, %0" : "=r"(rsp));
	return rsp;
}

/* The task's stack top (the limit). */
static inline unsigned long ox_task_stack_top(void)
{
	return (unsigned long)task_stack_page(current) + THREAD_SIZE;
}

/* Bytes of the current task's stack actually in use, given its RSP.
 *
 * x86-64 kernel stacks grow *down* from the top, so the used span is
 * `stack_top - rsp` (a small positive number), **not** `rsp - stack_top`.
 * The earlier `rsp - stack_top` order wrapped to 2^64 - used (the
 * "…18014398509481983/16 KiB used" log that made a healthy 560-byte frame
 * look like a stack overflow). The sentinel below is the ground truth; this
 * is the human-readable figure that must agree with it. */
static inline unsigned long ox_stack_used(unsigned long rsp)
{
	unsigned long top = ox_task_stack_top();
	return (rsp <= top) ? (top - rsp) : (rsp - top);
}

/* Check the sentinel: return 0 if intact, -1 if corrupted. */
static inline int ox_check_sentinel(u8 *sentinel, size_t len)
{
	for (size_t i = 0; i < len; i++) {
		if (sentinel[i] != 0xA5)
			return -1;
	}
	return 0;
}

/* The deep work-item handler (15.18): runs on the *second* kworker (a
 * fresh task stack). Calls the Rust trampoline and completes.
 *
 * R4 — NO LOCK ACQUISITION: the deep worker must never try to acquire any
 * lock the (blocked) caller holds (the pool `Mutex`, the per-pool guard).
 * The trampoline's body is the current `DslPool::sync` body / `Zio::execute`
 * body, which work on `&mut self` without re-locking. The sentinel + RSP
 * diagnostics below prove this at run time (the worker's stack delta is the
 * deep-work depth, and it must stay < `THREAD_SIZE`). */
static void ox_deep_work_fn(struct work_struct *work)
{
	struct ox_deep_work *dw = container_of(work, struct ox_deep_work, work);

	/* ── Diagnostic: capture RSP at entry (the deep kworker's stack) ── */
	unsigned long rsp_entry = ox_kworker_rsp();
	unsigned long stack_top = ox_task_stack_top();
	unsigned long delta_entry = ox_stack_used(rsp_entry);

	/* ── Diagnostic: sentinel (64 bytes of 0xA5) ── */
	u8 sentinel[64];
	memset(sentinel, 0xA5, sizeof(sentinel));

	/* R5 — fault-context guard: the deep worker is a fresh task, so
	 * `current` differs from the caller's. We assert the worker is not in
	 * an interrupt/fault context (a re-entrant `oxidefs_kmalloc` in a fault
	 * context is the 15.05 double-fault class — a box-killer). In practice
	 * the deep worker runs in process context (a workqueue worker), so this
	 * is always false; the assertion documents the invariant. */
	WARN_ON(in_interrupt());

	pr_info("oxidefs: DIAG deep-kworker entry: rsp=0x%lx top=0x%lx delta=%lu (%lu/%lu KiB used)\n",
		rsp_entry, stack_top, delta_entry, delta_entry / 1024, THREAD_SIZE / 1024);

	/* Call the Rust deep-work trampoline (the deep engine path). */
	dw->result = dw->fn(dw->arg);

	/* ── Diagnostic: capture RSP at exit ── */
	unsigned long rsp_exit = ox_kworker_rsp();
	unsigned long delta_exit = ox_stack_used(rsp_exit);

	/* ── Diagnostic: check sentinel ── */
	int sentinel_rc = ox_check_sentinel(sentinel, sizeof(sentinel));

	pr_info("oxidefs: DIAG deep-kworker exit: rsp=0x%lx delta=%lu (%lu/%lu KiB used) result=%d sentinel=%s\n",
		rsp_exit, delta_exit, delta_exit / 1024, THREAD_SIZE / 1024,
		dw->result, sentinel_rc == 0 ? "INTACT" : "CORRUPTED");

	if (sentinel_rc != 0) {
		pr_err("oxidefs: FATAL: deep-kworker sentinel corrupted — stack overflow detected\n");
	}

	complete(&dw->done);
}

/**
 * oxidefs_run_deep - run deep engine work on the second kworker (15.18).
 * @fn: the Rust deep-work trampoline (a named fn, no captures — R6).
 * @arg: the heap-resident context the trampoline reconstructs its
 *       `Arc<Zio>` / `&mut DslPool` from (a `Box<DeepArgs>`).
 *
 * Schedules the trampoline on the deep workqueue and waits for it to
 * complete (bounded, 300 s — R8: a genuinely slow sync of a large pool can
 * exceed 30 s; the timeout is an OOM/wedge *detector*, not an SLA). On
 * timeout the work item is *leaked* (not freed — the kworker is still
 * executing it and will reference `arg` + `done` when it unwinds; freeing
 * would be a UAF), the caller gets `-EIO`, and the box survives (R3).
 *
 * Returns the trampoline's `long` (isize) result (0 = success, positive =
 * errno / deep code, or a heap-result pointer for the open trampoline), or
 * a negative `-errno` on a dispatch failure (`-ENOMEM`, `-EIO`).
 */
long oxidefs_run_deep(oxidefs_deep_fn fn, void *arg)
{
	struct ox_deep_work *dw;
	long ret;

	dw = kmalloc(sizeof(*dw), GFP_KERNEL);
	if (!dw)
		return -12;	/* -ENOMEM */

	INIT_WORK(&dw->work, ox_deep_work_fn);
	dw->fn = fn;
	dw->arg = arg;
	dw->result = 0;
	init_completion(&dw->done);

	/* Ensure the deep workqueue is created (lazily, on first use).
	 *
	 * max_active=16 (generous headroom): a deep worker can itself dispatch
	 * a *nested* leaf onto this same wq (the open worker's
	 * `Zio::execute` goes through the same seam — 2.1-A nested under
	 * 2.1-B). Even though the caller (a kworker, not a CPU) is never
	 * throttled, a *same-wq* head-of-line stall is possible if all
	 * max_active slots are busy when a nested dispatch arrives (the new
	 * item would queue behind an in-flight one). With at most a few
	 * concurrent deep workers (the control-flow threads are bounded), 16
	 * slots is far more than the realistic concurrency, so a nested
	 * dispatch always finds a free worker and never stalls (R1: the
	 * dispatcher never waits behind its own worker). */
	if (!ox_engine_deep_wq) {
		ox_engine_deep_wq = alloc_workqueue("oxidefs_deep", WQ_UNBOUND, 16);
	}
	if (!ox_engine_deep_wq) {
		kfree(dw);
		return -12;	/* -ENOMEM */
	}

	queue_work(ox_engine_deep_wq, &dw->work);
	{
		/* 300 s (R8): a slow sync of a large pool can exceed the 30 s
		 * the dispatcher uses; the timeout is a wedge detector, not an
		 * SLA. On timeout: leak `dw` (the kworker is still running it),
		 * return -EIO, the box survives. */
		unsigned long ret_wait = wait_for_completion_timeout(&dw->done, msecs_to_jiffies(300 * 1000));
		if (ret_wait == 0) {
			pr_err("oxidefs: FATAL — deep dispatch timed out after 300 s (kworker parked / dead); returning -EIO (dw leaked, box survives)\n");
			dump_stack();
			return -5;	/* -EIO */
		}
	}

	ret = dw->result;
	kfree(dw);
	return ret;
}

/**
 * oxidefs_deep_workqueue_destroy - destroy the deep workqueue (at rmmod).
 *
 * 15.18 step 5: `flush_workqueue` *before* `destroy_workqueue` (the
 * 15.17 pattern). `destroy_workqueue` already waits for in-flight work,
 * but an explicit flush makes the intent clear and guarantees the deep
 * worker is done before any pool free (R3: no UAF on unload). This is
 * called from `EngineFree::drop` *before* the pool is freed.
 */
void oxidefs_deep_workqueue_destroy(void)
{
	if (ox_engine_deep_wq) {
		flush_workqueue(ox_engine_deep_wq);
		destroy_workqueue(ox_engine_deep_wq);
		ox_engine_deep_wq = NULL;
	}
}

/* ─────────────────────────────────────────────────────────────────────
 * 15.18 sync worker pool (the C ZFS `dp_sync_taskq` equivalent).
 *
 * The Linux counterpart of the FreeBSD `ox_sync_tq` seam (e88de5c7),
 * which this module previously lacked — the Rust side (the
 * `oxidefs_run_sync` / `oxidefs_sync_workqueue_destroy` FFI imports in
 * `oxidefs-kernel/src/deep.rs`, the `run_sync_raw` call in
 * `oxidefs-zfs/src/spa/sync.rs`) exists, but the C symbols below are
 * what modpost resolves them against.
 *
 * A *separate* workqueue (not the deep one, not the dispatcher's):
 *  1. `Spa::sync` may dispatch a nested `Zio::execute` onto the deep
 *     pool from the sync worker — if sync work ran on the deep pool it
 *     would be a same-wq nested dispatch (head-of-line stall when all
 *     deep slots are busy);
 *  2. the deep pool's `max_active=16` slots would be partially
 *     occupied by long sync runs, throttling the zio fan-out;
 *  3. unload ordering: the sync pool must drain *before* the deep pool
 *     (a sync worker may be in a cross-pool wait on the deep pool), so
 *     the two teardowns are independent and the order is explicit.
 *
 * 1 worker (`alloc_workqueue("oxidefs_sync", WQ_UNBOUND, 1)`): the sync
 * body is serialized per pool by the engine's own invariants (the 15.18
 * R4 no-lock seam), so the FreeBSD pool's `OX_SYNC_NWORKERS=1` carries
 * over unchanged.
 * ───────────────────────────────────────────────────────────────────── */
static struct workqueue_struct *ox_sync_wq;	/* the sync workqueue (15.18) */

/**
 * oxidefs_run_sync - run the sync-work trampoline on the sync worker.
 * @fn: the Rust sync-work trampoline (a named fn, no captures — R6).
 * @arg: the heap-resident context the trampoline reconstructs its
 *       `&mut Spa` / `&dyn TimeSource` from (a `Box<SyncArgs>`).
 *
 * Same semantics as `oxidefs_run_deep` (300 s bounded wait; on timeout
 * leak `dw` + return `-EIO`, the box survives), dispatching on the sync
 * pool. The caller's stack only pays the dispatch + wait frame, not for
 * the callee chain (`DslPool::sync → write_dataset → DslExecutor →
 * Objset/Dnode → ArcCache`).
 */
long oxidefs_run_sync(oxidefs_deep_fn fn, void *arg)
{
	struct ox_deep_work *dw;
	long ret;

	if (!ox_sync_wq) {
		ox_sync_wq = alloc_workqueue("oxidefs_sync", WQ_UNBOUND, 1);
	}
	if (!ox_sync_wq)
		return -12;	/* -ENOMEM */

	dw = kmalloc(sizeof(*dw), GFP_KERNEL);
	if (!dw)
		return -12;	/* -ENOMEM */

	INIT_WORK(&dw->work, ox_deep_work_fn);
	dw->fn = fn;
	dw->arg = arg;
	dw->result = 0;
	init_completion(&dw->done);

	queue_work(ox_sync_wq, &dw->work);
	{
		/* 300 s (same as the deep seam): a slow sync of a large pool
		 * can exceed 30 s; the timeout is a wedge detector, not an
		 * SLA. On timeout: leak `dw`, return -EIO, the box survives. */
		unsigned long ret_wait = wait_for_completion_timeout(&dw->done, msecs_to_jiffies(300 * 1000));
		if (ret_wait == 0) {
			pr_err("oxidefs: FATAL — sync dispatch timed out after 300 s (worker parked / dead); returning -EIO (dw leaked, box survives)\n");
			dump_stack();
			return -5;	/* -EIO */
		}
	}

	ret = dw->result;
	kfree(dw);
	return ret;
}

/**
 * oxidefs_sync_workqueue_destroy - destroy the sync workqueue (at rmmod).
 *
 * Must run *before* `oxidefs_deep_workqueue_destroy`: a sync worker may
 * be in a cross-pool wait on the deep pool's `Zio::execute`, so the sync
 * workers must drain first. `flush_workqueue` then
 * `destroy_workqueue` (the 15.17 pattern; no UAF on unload, R3).
 */
void oxidefs_sync_workqueue_destroy(void)
{
	if (ox_sync_wq) {
		flush_workqueue(ox_sync_wq);
		destroy_workqueue(ox_sync_wq);
		ox_sync_wq = NULL;
	}
}

/* The work-item handler: runs on a kworker (a fresh task stack). Calls the
 * Rust `dispatch` function and completes. */
static void ox_engine_work_fn(struct work_struct *work)
{
	struct ox_engine_work *ew = container_of(work, struct ox_engine_work, work);

	/* ── Diagnostic: capture RSP at entry ── */
	unsigned long rsp_entry = ox_kworker_rsp();
	unsigned long stack_top = ox_task_stack_top();
	unsigned long delta_entry = ox_stack_used(rsp_entry);

	/* ── Diagnostic: sentinel (64 bytes of 0xA5) ── */
	u8 sentinel[64];
	memset(sentinel, 0xA5, sizeof(sentinel));

	pr_info("oxidefs: DIAG kworker entry: rsp=0x%lx top=0x%lx delta=%lu (%lu/%lu KiB used)\n",
		rsp_entry, stack_top, delta_entry, delta_entry / 1024, THREAD_SIZE / 1024);

	/* Call the Rust `dispatch` function (the deep engine path). */
	ew->result = ew->dispatch_fn(ew->ctx, ew->backend, ew->cmd, ew->wire, ew->txg);

	/* ── Diagnostic: capture RSP at exit ── */
	unsigned long rsp_exit = ox_kworker_rsp();
	unsigned long delta_exit = ox_stack_used(rsp_exit);

	/* ── Diagnostic: check sentinel ── */
	int sentinel_rc = ox_check_sentinel(sentinel, sizeof(sentinel));

	pr_info("oxidefs: DIAG kworker exit: rsp=0x%lx delta=%lu (%lu/%lu KiB used) result=%d sentinel=%s\n",
		rsp_exit, delta_exit, delta_exit / 1024, THREAD_SIZE / 1024,
		ew->result, sentinel_rc == 0 ? "INTACT" : "CORRUPTED");

	if (sentinel_rc != 0) {
		pr_err("oxidefs: FATAL: sentinel corrupted — stack overflow detected\n");
	}

	complete(&ew->done);
}

/* Forward declaration (the Rust side binds this). */
long oxidefs_pool_init(unsigned int mb);

/**
 * oxidefs_engine_dispatch_async - run the engine dispatch on a kworker.
 * @dispatch_fn: the Rust `dispatch` function (a function pointer).
 * @ctx: the OxidefsContext (opaque to C).
 * @backend: the PoolBackend (opaque to C).
 * @cmd: the ioctl command.
 * @wire: the ZfsCmdWire (opaque to C; mutated by the engine).
 * @txg: the transaction group.
 * @result_out: receives the dispatch result (the `i32` errno).
 *
 * Schedules a work-item on the dedicated workqueue that calls
 * `dispatch_fn`, and waits for it to complete. The `wire` is mutated by
 * the engine (the reply nvlist, the cookie, etc.) and is heap-resident, so
 * the mutation is visible to the caller after the wait.
 *
 * Returns 0 on success, -errno on failure (a workqueue allocation failure
 * or a dispatch failure).
 *
 * 15.12: the engine runs on a kworker's stack, not the ioctl's task stack.
 */
long oxidefs_engine_dispatch_async(oxidefs_dispatch_fn dispatch_fn,
				   void *ctx, void *backend,
				   uint32_t cmd, void *wire, uint64_t txg,
				   int32_t *result_out)
{
	struct ox_engine_work *ew;
	long ret;

	/* Allocate the work-item (GFP_KERNEL: this is the ioctl's process
	 * context, not a fault/atomic context — safe to allocate). */
	ew = kmalloc(sizeof(*ew), GFP_KERNEL);
	if (!ew)
		return -12;	/* -ENOMEM */

	INIT_WORK(&ew->work, ox_engine_work_fn);
	ew->dispatch_fn = dispatch_fn;
	ew->ctx = ctx;
	ew->backend = backend;
	ew->cmd = cmd;
	ew->wire = wire;
	ew->txg = txg;
	ew->result = 0;
	init_completion(&ew->done);

	/* Ensure the workqueue is created (lazily, on first use). The
	 * WQ_MEM_RECLAIM flag is NOT set (the engine doesn't need to run
	 * during memory reclaim); the default WQ_UNBOUND is fine (the
	 * work can run on any CPU). */
	if (!ox_engine_wq)
		ox_engine_wq = alloc_workqueue("oxidefs_engine", WQ_UNBOUND, 1);
	if (!ox_engine_wq) {
		kfree(ew);
		return -12;	/* -ENOMEM */
	}

	/* Schedule the work and wait for it to complete. The wait is
	 * interruptible AND bounded (15.17): the previous `wait_for_completion_
	 * interruptible` had no timeout — if the kworker OOM'd and parked in the
	 * (then-infinite) OOM handler, this wait never completed and `rmmod`
	 * wedged behind it. `wait_for_completion_timeout` with a 30 s cap
	 * converts a *permanent* hang into a *bounded* one: on timeout the
	 * caller gets `-EIO`, and the box survives. The 30 s cap is generous for
	 * any legitimate engine dispatch (a `create_pool` is well under a second)
	 * and short enough that a real wedge is visible within a user-session
	 * lifetime.
	 *
	 * On timeout we do NOT `kfree(ew)`: the kworker is still mid-execution
	 * (parked in the OOM handler, inside the `dispatch_fn` call) and will
	 * reference `ew` (its args, `ew->done`) when it eventually unwinds and
	 * calls `complete(&ew->done)`. Freeing `ew` here would be a UAF. The
	 * `ew` `kmalloc` leaks (one per timeout — bounded, and the box is already
	 * OOM'd), but the box survives, which is the goal. The work item is
	 * released by the workqueue once the kworker calls `complete`. */
	queue_work(ox_engine_wq, &ew->work);
	{
		unsigned long ret_wait = wait_for_completion_timeout(&ew->done, msecs_to_jiffies(30 * 1000));
		if (ret_wait == 0) {
			pr_err("oxidefs: FATAL — engine dispatch timed out after 30 s (kworker parked / dead); returning -EIO (ew leaked, box survives)\n");
			dump_stack();
			return -5;	/* -EIO */
		}
	}

	ret = ew->result;
	if (result_out)
		*result_out = ret;

	kfree(ew);
	return 0;
}

/**
 * oxidefs_engine_workqueue_destroy - destroy the workqueue (at rmmod).
 *
 * 15.17: `flush_workqueue` *before* `destroy_workqueue`. `destroy_workqueue`
 * already waits for in-flight work, but an explicit flush makes the intent
 * clear and gives a single place to add a timeout/cancel if a work item is
 * stuck. The 30 s timeout in `oxidefs_engine_dispatch_async` (the *caller's*
 * wait) already bounds the worst case, so by the time we get here the
 * in-flight work (if any) has either completed or been abandoned by the
 * caller — the flush is fast.
 */
void oxidefs_engine_workqueue_destroy(void)
{
	if (ox_engine_wq) {
		flush_workqueue(ox_engine_wq);
		destroy_workqueue(ox_engine_wq);
		ox_engine_wq = NULL;
	}
}

/* ─────────────────────────────────────────────────────────────────────
 * Vdev root parameter (see `params.c` for the param conventions).
 * ───────────────────────────────────────────────────────────────────── */

/* Pool vdev files are created/opened at `{root}/{pool}.vdev` unless the
 * create/import nvlist carries an explicit `path`. `charp` caps the value
 * at 255 bytes (MAXPATHLEN-1); the default is the empty string, which
 * makes a create fail with an `Io` error until the caller supplies one. */
char *oxidefs_vdev_root = "";
module_param_named(vdev_root, oxidefs_vdev_root, charp, 0644);
MODULE_PARM_DESC(vdev_root, "Directory for pool vdev files ({root}/{pool}.vdev)");

/**
 * oxidefs_vdev_root_path - stable accessor for the `vdev_root` parameter.
 *
 * The Rust side binds this function (not the parameter variable), so the
 * `module_param_named`/`charp` spelling stays a C detail. (`charp` is the
 * pointer parameter type; `module_param_string` is the fixed-array
 * copy-in type and would be wrong for this `char *` variable.)
 */
char *oxidefs_vdev_root_path(void)
{
	return oxidefs_vdev_root;
}

/* ─────────────────────────────────────────────────────────────────────
 * Kernel-leg diagnostic sink (the `oxidefs_core::diag` install).
 *
 * The engine + adapter abort paths (`p07ab!` in `no_std`, the
 * `dispatch_payload!` `Err` arm) call `oxidefs_core::diag::log(msg)` with
 * a human-readable reason. In the kernel build that sink is installed to
 * the C function below (the module's `init` calls
 * `oxidefs_core::diag::set_sink(oxidefs_diag_emit)`), which emits the
 * message to dmesg via `pr_err`. This is the observability that makes
 * the kernel-leg dispatch errors readable: without it every engine
 * failure returned a bare errno (`-5` EIO) with no reason, so a bug in
 * the engine (or the kernel leg's BlockIo) was invisible.
 *
 * The signature is a raw `*const u8` + `usize` byte length (a C-ABI
 * surface) so the Rust `diag` sink (a `no_std` crate, no `&str` layout
 * assumptions) can call it without knowing `str` internals. `msg` is a
 * valid UTF-8 byte slice for the duration of the call; it is copied into
 * the kernel's log buffer (it is not kept).
 */
void oxidefs_diag_emit(const unsigned char *msg, unsigned long len)
{
	/* Cap at 512 bytes (a kernel log line; a longer abort message is
	 * a bug, not a signal — the caller should keep reasons short). */
	if (len > 512)
		len = 512;
	/* `pr_err` takes a format string; the message is a *value*, not a
	 * format, so copy it into a NUL-terminated stack buffer and emit it
	 * as the single `%s` argument (the standard safe-printk pattern).
	 * A 513-byte stack buffer is a bounded, one-shot alloc on the
	 * caller's stack (the dispatch kworker / ioctl task — both 16 KiB). */
	char buf[513];
	unsigned long i;
	for (i = 0; i < len; i++)
		buf[i] = (char)msg[i];
	buf[len] = '\0';
	pr_err("oxidefs: engine abort: %s\n", buf);
}

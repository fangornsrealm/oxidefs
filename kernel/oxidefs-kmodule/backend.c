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
#include <linux/interrupt.h>	/* irqs_disabled: context-aware GFP + fault-context guard */
#include <linux/delay.h>	/* msecs_to_jiffies for the yield sleep */
#include <linux/fs.h>
#include <linux/file.h>
#include <linux/fcntl.h>
#include <linux/mm.h>	/* get_user_pages / unpin_user_pages: user-page pre-pinning */
#include <linux/percpu.h>	/* DEFINE_PER_CPU: the allocator re-entry guard (15.05) */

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
	/* Primary signal: an atomic / fault / interrupt context, where a
	 * sleepable (or even `GFP_ATOMIC` `kvmalloc`) allocation is the
	 * double-fault trigger. */
	if (irqs_disabled())
		return true;
	/* Secondary signal: we are already inside a guarded allocation on
	 * this CPU (a nested call). */
	if (this_cpu_read(ox_alloc_depth) != 0)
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

	/* 15.05 GUARD (the box-safety net). If this call is re-entered from a
	 * fault / interrupt / nested-alloc context, refuse *now* — return NULL
	 * (→ Rust Err → ioctl `EFAULT`) instead of touching memory management
	 * inside the nested fault (the 13:25 / 14:50:38 double fault).
	 *
	 * `ox_alloc_guard_enter` bumps the per-CPU depth only when we are
	 * *allowed* to proceed; a nested caller (depth already > 0, or
	 * `irqs_disabled()` true in the fault handler) is refused and leaves the
	 * counter untouched. The matching `ox_alloc_guard_release` runs on every
	 * path that passes the guard. */
	if (ox_alloc_guard_enter())
		return NULL;

	total = size + align + sizeof(struct ox_kmalloc_hdr);
	/* The engine allocates real pool/ARC/data buffers whose sizes (16/64 MiB,
	 * and the ARC's total footprint) exceed the `kmalloc` order-based ceiling
	 * (x86_64 `MAX_ORDER`, ~8 MiB). A plain `kmalloc` of an over-order size
	 * returns NULL (no slab cache), which was the "immediately OOM" the box
	 * hit mid real-op (2026-12-03, the armed lifecycle leg) — NOT the box
	 * being out of RAM (20 GiB free) and NOT the disk. Route the whole
	 * allocation through `kvmalloc`: it uses the slab path for small sizes and
	 * transparently falls back to `vmalloc` (its own order cap, far above the
	 * engine's needs) for large ones. See `oxkfree` for the free side.
	 *
	 * GFP FLAG — THE 2026-12-12 PANIC FIX (do not "simplify" back to a bare
	 * `GFP_KERNEL`). `oxidefs_kmalloc` is the module's `#[global_allocator]`,
	 * so it is reached from *every* Rust allocation in the module — including
	 * `Nvlist::pack`/`Vec` growth that runs while a `copy_to_user` of the
	 * reply is demand-paging a user buffer. That user page fault is handled
	 * by the kernel's `do_anonymous_page`/`alloc_frozen_pages` (the 07:22
	 * panic: `RIP:0033` + `oxidefs_kmalloc` under `do_anonymous_page` +
	 * `Fatal exception in interrupt`). A *sleepable* `GFP_KERNEL` allocation
	 * re-entered from that fault/atomic context is **illegal** — it schedules
	 * / faults while a fault is already in progress → the panic.
	 *
	 * So the flag is context-aware: `GFP_KERNEL` in normal process (ioctl)
	 * context (sleepable — fine), but `GFP_ATOMIC` when we are already in an
	 * atomic/fault context (`irqs_disabled()` is true there — hard/soft
	 * interrupt, page-fault, spinlock-held). `GFP_ATOMIC` never sleeps, so it
	 * is legal in *any* context; if the slab path cannot satisfy it (or the
	 * size needs the `vmalloc` fallback, which is unreachable under
	 * `GFP_ATOMIC`), `kvmalloc` returns NULL and our `alloc_error_handler`
	 * (which now yields instead of panicking) takes over — a clean, readable
	 * "oxidefs is dead" instead of a box-panic. */
	{
		unsigned int gfp = irqs_disabled() ? GFP_ATOMIC : GFP_KERNEL;
		raw = kvmalloc(total, gfp);
	}
	if (!raw) {
		ox_alloc_guard_release();
		/* No printk here either: this can run in the fault/atomic
		 * context (see the flag note above) and `pr_emerg`/`dump_stack`
		 * are themselves illegal there. Surface it through the sticky
		 * abort flag + the Rust alloc-error handler (which is the
		 * sanctioned OOM path and *does* yield). */
		return NULL;
	}

	a = (unsigned long)raw;
	aligned = (void *)(((a + sizeof(struct ox_kmalloc_hdr)) + align - 1) & ~(align - 1));
	hdr = (struct ox_kmalloc_hdr *)aligned - 1;
	hdr->raw = raw;
	ox_alloc_guard_release();
	/* NOTE: no printk here. `oxidefs_kmalloc` is the module's
	 * `#[global_allocator]` — it is reached from *every* Rust allocation,
	 * including allocations that run inside a page-fault handler (a
	 * `copy_from_user`/`copy_to_user` on a demand-paged buffer faults, and
	 * the fault handler's own PTE/anon-page allocation re-enters this).
	 * `pr_info` in that fault/interrupt context is itself a known
	 * panic source (it can schedule/touch a console buffer while a fault
	 * is in progress → "Fatal exception in interrupt"). Keep this path
	 * allocation- and print-free. (2026-12-12: the 07:14 panic
	 * `RIP:0033` + `oxidefs_kmalloc_cold` + `do_anonymous_page` was this.) */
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

	hdr = (struct ox_kmalloc_hdr *)ptr - 1;
	/* `oxkmalloc` may have taken the `vmalloc` fallback (large `kvmalloc`);
	 * `kvfree` dispatches to `kfree` for slab pointers and `vfree` for
	 * `vmalloc` ones, so it is safe either way. A plain `kfree` on a
	 * `vmalloc` pointer would BUG. */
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
struct file *oxidefs_vdev_open(const char *path, unsigned int create)
{
	int flags = O_RDWR | O_LARGEFILE | (create ? O_CREAT : 0);
	struct file *f = filp_open(path, flags, 0644);

	if (IS_ERR(f)) {
		pr_err("oxidefs: vdev_open(%s) failed: %ld\n", path, PTR_ERR(f));
		return NULL;
	}
	return f;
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

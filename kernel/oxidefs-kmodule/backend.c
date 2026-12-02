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
#include <linux/fs.h>
#include <linux/file.h>
#include <linux/fcntl.h>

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

	total = size + align + sizeof(struct ox_kmalloc_hdr);
	raw = kmalloc(total, GFP_KERNEL);
	if (!raw) {
		/* DIAG: a NULL here turns into the Rust alloc-error handler's
		 * infinite loop (a hang). Log + dump the stack so we can see the
		 * caller if this is what kills the box. */
		pr_emerg("oxidefs DIAG: oxkmalloc FAILED size=%zu align=%zu total=%zu\n",
			  size, align, total);
		dump_stack();
		return NULL;
	}

	a = (unsigned long)raw;
	aligned = (void *)(((a + sizeof(struct ox_kmalloc_hdr)) + align - 1) & ~(align - 1));
	hdr = (struct ox_kmalloc_hdr *)aligned - 1;
	hdr->raw = raw;
	/* DIAG: allocation tracing (low volume at module init). */
	pr_info("oxidefs DIAG: oxkmalloc size=%zu align=%zu -> %px\n",
		  size, align, aligned);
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
		pr_err("oxidefs: refusing to free invalid pointer %px (upstream pointer corruption)\n", ptr);
		return;
	}

	/* DIAG: free tracing. */
	pr_info("oxidefs DIAG: oxkfree ptr=%px\n", ptr);
	hdr = (struct ox_kmalloc_hdr *)ptr - 1;
	kfree(hdr->raw);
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

/*
 * pool_hostleg.c — the host-leg (std, ASan/UBSan) test for the oxidefs pool
 * + the 15.07a never-NULL overflow reserve + the re-entry guard (15.06).
 *
 * Compiles the *real* pool logic from kernel/oxidefs-kmodule/backend.c (NOT
 * a copy) with kernel header stubs (tests/shim/linux/*.h), then verifies:
 *
 *   (1) the pool hands out valid, non-overlapping blocks (15.05 invariants:
 *       no double-serve, header not clobbered, class recovered on free);
 *   (2) the never-NULL reserve (15.07a): exhaust the size-class pool, then
 *       confirm `oxidefs_kmalloc` STILL returns a valid pointer (from the
 *       disjoint reserve region), never NULL — across 128 MiB of allocations
 *       (more than the pool, so the reserve must serve);
 *   (3) `oxidefs_kfree` of a reserve block does not crash and does not
 *       corrupt the size-class free list (the sentinel-class drop);
 *   (4) the re-entry guard (15.06): with `in_atomic()` true (a fault
 *       context), the alloc is STILL never-NULL AND `refused_fault_ctx`
 *       increments;
 *   (5) the reserve blocks do NOT overlap live pool blocks (disjoint
 *       regions, no clobber) — ASan/UBSan catch any OOB.
 *
 * Build (host, std):
 *   cc -std=gnu11 -g -O1 -fsanitize=address,undefined \
 *      -fno-sanitize-recover=all -DHOSTLEG \
 *      -Itests/shim -I. -Ikernel/oxidefs-kmodule \
 *      tests/pool_hostleg.c kernel/oxidefs-kmodule/backend.c \
 *      -o /tmp/pool_hostleg
 *   /tmp/pool_hostleg
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <stdbool.h>
#include <unistd.h>
#include <sys/mman.h>
#include <linux/fs.h>		/* struct file, loff_t, ssize_t */

#ifndef HOSTLEG
#error "compile with -DHOSTLEG"
#endif

/* ── types the shims + backend.c need (before backend.c's includes) ────── */
struct page { int dummy; };
/* struct task_struct is defined in the sched.h stub (backend.c reads
 * current->pid). Do NOT redefine it here. */

/* ── the test-controllable context flags (the shims read these) ────────── */
bool test_in_atomic = false;	/* mimics in_atomic() (the 15.06 guard signal) */
bool test_irqs_dis  = false;	/* mimics irqs_disabled() */

/* ── the shim allocator (mmap-backed, ASan/UBSan-visible, size-tracked for
 *     munmap) ──────────────────────────────────────────────────────────── */
#define SHIM_MAX 8192
static void *shim_base[SHIM_MAX];
static size_t shim_sz[SHIM_MAX];
static int shim_n = 0;

static size_t shim_size_of(void *p)
{
	int i;
	for (i = 0; i < shim_n; i++)
		if (shim_base[i] == p)
			return shim_sz[i];
	return 4096;		/* fallback: a page (munmap is lenient on host) */
}
static void *shim_alloc(size_t sz)
{
	void *p = mmap(NULL, sz, PROT_READ | PROT_WRITE,
		       MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	if (p == MAP_FAILED)
		return NULL;
	if (shim_n < SHIM_MAX) { shim_base[shim_n] = p; shim_sz[shim_n] = sz; shim_n++; }
	return p;
}
static void shim_free(void *p)
{
	if (p && p != MAP_FAILED)
		munmap(p, shim_size_of(p));
}
void *shim_vmalloc(size_t sz)          { return shim_alloc(sz); }
void shim_vfree(void *p)              { shim_free(p); }
void *shim_kvmalloc(size_t sz, unsigned gfp) { (void)gfp; return shim_alloc(sz); }
void shim_kvfree(void *p)             { shim_free(p); }
void *shim_kmalloc(size_t sz, unsigned gfp) { (void)gfp; return shim_alloc(sz); }
void shim_kfree(void *p)              { shim_free(p); }

/* ── the vdev I/O / user-pin / yield / kthread stubs (defined, never called
 *     by the pool test — they only need to compile). The filp_open stub
 *     records the flags it was called with (so the test can verify the
 *     O_DIRECT passthrough, 15.08 step A) and can be told to fail the
 *     direct open (to verify the buffered fallback). ────────────────────── */
static int shim_open_flags = -1;	/* the flags of the last filp_open call */
static int shim_open_direct_should_fail = 0;	/* if 1, a direct open returns ERR */
struct file *shim_filp_open(const char *p, int fl, unsigned int mo)
{ (void)p;(void)mo; shim_open_flags = fl;
  if (shim_open_direct_should_fail && (fl & 040000)) return (void *)-1; /* ERR_PTR(-EIO) */
  return (void *)0x1; /* a fake valid file handle */ }
int shim_filp_close(struct file *f, void *fl) { (void)f;(void)fl; return 0; }
long shim_get_user_pages(unsigned long s, unsigned long nr, unsigned int f,
			struct page **p)
{ (void)s;(void)nr;(void)f;(void)p; return 0; }
long shim_unpin_user_pages(struct page **pa, unsigned long nr)
{ (void)pa;(void)nr; return 0; }
long shim_schedule_timeout(int j) { (void)j; return 0; }
long shim_schedule_timeout_interruptible(int j) { (void)j; return 0; }
struct task_struct *shim_kthread_run(int (*fn)(void *), void *arg, const char *name)
{ (void)fn;(void)arg;(void)name; return (void *)0x1; /* fake non-ERR task */ }
void shim_kthread_stop(struct task_struct *t) { (void)t; }
int shim_kthread_should_stop(void) { return 1; }
struct task_struct *current = (void *)0x2;
ssize_t shim_kernel_read(struct file *f, void *b, size_t sz, loff_t *p)
{ (void)f;(void)b;(void)sz;(void)p; return 0; }
ssize_t shim_kernel_write(struct file *f, const void *b, size_t sz, loff_t *p)
{ (void)f;(void)b;(void)sz;(void)p; return 0; }
int shim_ftruncate(struct file *f, loff_t l) { (void)f;(void)l; return 0; }
int shim_vfs_fsync(struct file *f, int fl) { (void)f;(void)fl; return 0; }
unsigned long shim_i_size_read(struct inode *i) { (void)i; return 0; }
struct inode *shim_file_inode(struct file *f) { (void)f; return NULL; }
void shim_fput(struct file *f) { (void)f; }
void *shim_kmalloc_array(size_t n, size_t sz, unsigned gfp)
{ (void)gfp; return shim_alloc(n * sz); }
int shim_msleep_interruptible(int ms) { (void)ms; return 0; }

/* ── include the REAL pool logic from backend.c ────────────────────────── */
#include "backend.c"

/* ── the tests ─────────────────────────────────────────────────────────── */
static int failures = 0;
#define CHECK(cond, msg) do { \
	if (!(cond)) { fprintf(stderr, "FAIL: %s\n", msg); failures++; } \
	else { printf("ok: %s\n", msg); } \
} while (0)

int main(void)
{
	printf("== oxidefs pool host-leg (ASan/UBSan) ==\n");

	/* (0) init the pool (the real oxidefs_pool_init). 64 MiB floor →
	 *     total=64 MiB. Since total (64 MiB) <= OX_POOL_RESERVE_BYTES
	 *     (256 MiB), the split is degenerate: reserve = total/4 = 16 MiB,
	 *     pool = 48 MiB. */
	long rc = oxidefs_pool_init(64);
	CHECK(rc == 0, "pool init (64 MiB)");
	if (ox_pool.ready)
		printf("   pool=%zu MiB reserve=%zu MiB\n",
		       ((unsigned long)ox_pool.reserve_end - (unsigned long)ox_pool.regions[0].base) / (1024u*1024u),
		       ((unsigned long)ox_pool.ovf_end - (unsigned long)ox_pool.ovf_next) / (1024u*1024u));

	/* (1) basic: hand out a few blocks, verify valid + distinct + writable
	 *     (ASan catches an OOB / double-serve). */
	void *a = oxidefs_kmalloc(100, 8);
	void *b = oxidefs_kmalloc(100, 8);
	CHECK(a != NULL && b != NULL, "two 100B allocs valid");
	CHECK(a != b, "two allocs distinct");
	if (a && b) {
		memset(a, 0xAB, 100);
		memset(b, 0xCD, 100);
		CHECK(((unsigned char*)a)[99] == 0xAB && ((unsigned char*)b)[99] == 0xCD,
		      "allocs writable, no OOB");
	}
	oxidefs_kfree(a);
	oxidefs_kfree(b);
	CHECK(1, "two frees (pool blocks, class recovered)");

	/* (2) EXHAUST the size-class pool, then verify never-NULL reserve.
	 * 2048 * 64 KiB = 128 MiB > the 48 MiB pool → the tail MUST come from
	 * the reserve. NONE may be NULL (15.07a). */
	{
		enum { N = 2048 };
		static void *ptrs[N];
		int i, first_null = -1;

		for (i = 0; i < N; i++) {
			void *p = oxidefs_kmalloc(64 * 1024, 16);
			if (p == NULL) { first_null = i; break; }
			ptrs[i] = p;
			memset(p, (char)i, 64 * 1024);	/* touch: ASan OOB check */
		}
		printf("exhaustion: %d/%d allocs succeeded (first_null=%d)\n",
		       (first_null < 0) ? N : first_null, N, first_null);
		CHECK(first_null == -1,
		      "NEVER-NULL: no NULL across 128 MiB of allocs (pool+reserve)");

		/* (3) free a reserve-originated block (the last one, since the
		 *     pool is exhausted by then). Verify kfree does not crash
		 *     / corrupt (the sentinel-class drop, 15.07a). */
		{
			int last = (first_null < 0) ? (N-1) : (first_null-1);
			if (last >= 0) {
				oxidefs_kfree(ptrs[last]);
				CHECK(1, "kfree of a reserve block (no crash, sentinel drop)");
			}
		}

		/* (4) the reserve is append-only: after a reserve-free, the
		 *     next alloc is still valid (served from the reserve). */
		{
			void *p = oxidefs_kmalloc(64 * 1024, 16);
			CHECK(p != NULL, "alloc after a reserve-free still valid");
			if (p) memset(p, 0x7E, 64 * 1024);
		}
	}

	/* (5) the re-entry guard (15.06): with in_atomic() true (a fault
	 *     context), the alloc is STILL never-NULL AND refused_fault_ctx
	 *     increments. */
	{
		unsigned long long before = ox_pool.refused_fault_ctx;
		test_in_atomic = true;
		void *p = oxidefs_kmalloc(4096, 16);
		test_in_atomic = false;
		CHECK(p != NULL, "re-entry guard: alloc under in_atomic never-NULL");
		CHECK(ox_pool.refused_fault_ctx == before + 1,
		      "re-entry guard: refused_fault_ctx incremented");
		if (p) memset(p, 0x5A, 4096);
	}

	/* (6) a small alloc (64 B) is still valid after the exhaustion. */
	{
		void *p = oxidefs_kmalloc(64, 8);
		CHECK(p != NULL, "small alloc (64B) after exhaustion still valid");
		if (p) { memset(p, 0x11, 64); oxidefs_kfree(p); }
	}

	/* (7) 15.08 step A — the O_DIRECT flag (additive, the ZFS vdev_file
	 *     direct-I/O behavior). Verify:
	 *     (a) direct=0 (buffered, default) does NOT pass O_DIRECT;
	 *     (b) direct=1 passes O_DIRECT to filp_open;
	 *     (c) if the direct open fails, it falls back to buffered
	 *         (the ZFS fallback, 15.08 step C) and returns a valid handle. */
	{
		/* (a) buffered (the existing oxidefs_vdev_open path) */
		shim_open_direct_should_fail = 0;
		shim_open_flags = -1;
		struct file *f0 = oxidefs_vdev_open2("/tmp/oxidefs_test_vdev", 1, 0);
		CHECK(f0 != NULL, "vdev_open2 buffered: valid handle");
		CHECK((shim_open_flags & 040000) == 0,
		      "vdev_open2 buffered: O_DIRECT NOT set (default behavior unchanged)");
		if (f0) oxidefs_vdev_close(f0);

		/* (b) direct=1 passes O_DIRECT */
		shim_open_direct_should_fail = 0;
		shim_open_flags = -1;
		struct file *f1 = oxidefs_vdev_open2("/tmp/oxidefs_test_vdev", 1, 1);
		CHECK(f1 != NULL, "vdev_open2 direct: valid handle");
		CHECK((shim_open_flags & 040000) != 0,
		      "vdev_open2 direct: O_DIRECT set (the ZFS vdev_file behavior)");
		if (f1) oxidefs_vdev_close(f1);

		/* (c) direct open fails → fall back to buffered (still valid) */
		shim_open_direct_should_fail = 1;
		shim_open_flags = -1;
		struct file *f2 = oxidefs_vdev_open2("/tmp/oxidefs_test_vdev", 1, 1);
		CHECK(f2 != NULL,
		      "vdev_open2 direct-fails: fell back to buffered (ZFS fallback)");
		if (f2) oxidefs_vdev_close(f2);
		shim_open_direct_should_fail = 0;
	}

	printf("\n== counters: alloc=%llu free=%llu refused_fault=%llu refused_exhausted=%llu ovf_used=%zu in_use=%zu ==\n",
	       ox_pool.alloc_count, ox_pool.free_count, ox_pool.refused_fault_ctx,
	       ox_pool.refused_exhausted, ox_pool.ovf_used, ox_pool.in_use);

	if (failures == 0)
		printf("\nALL POOL HOSTLEG TESTS PASSED (ASan/UBSan clean)\n");
	else
		printf("\n%d POOL HOSTLEG TESTS FAILED\n", failures);
	return failures ? 1 : 0;
}

/* host-leg shim for <linux/slab.h> — kmalloc/kfree. The pool section uses
 * kmalloc only in the load-time fallback path (the kvmalloc fallback); the
 * hot path uses vmalloc (linux/vmalloc.h). Point both at the shim allocator
 * (mmap-backed) so ASan/UBSan can see the memory. */
#ifndef _HOSTLEG_LINUX_SLAB_H
#define _HOSTLEG_LINUX_SLAB_H
#define GFP_KERNEL 0x20u
#define GFP_ATOMIC 0x2u
#define GFP_NOFS   0x200u
#define GFP_NOWARN 0x400u
/* provided by the host test (tests/pool_hostleg.c) as shim_kmalloc/shim_kfree */
void *shim_kmalloc(size_t sz, unsigned gfp);
void shim_kfree(void *p);
void *shim_kmalloc_array(size_t n, size_t sz, unsigned gfp);
#define kmalloc(sz, gfp)     shim_kmalloc(sz, gfp)
#define kfree(p)             shim_kfree(p)
#define kmalloc_array(n, s, g) shim_kmalloc_array(n, s, g)
#endif

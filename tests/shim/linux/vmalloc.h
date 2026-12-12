/* host-leg shim for <linux/vmalloc.h> — vmalloc/vfree. The pool backing is a
 * vmalloc'd region (multi-MiB). Point at the shim allocator (mmap-backed). */
#ifndef _HOSTLEG_LINUX_VMALLOC_H
#define _HOSTLEG_LINUX_VMALLOC_H
void *shim_vmalloc(size_t sz);
void shim_vfree(void *p);
void *shim_kvmalloc(size_t sz, unsigned gfp);
void shim_kvfree(void *p);
#define vmalloc(sz)    shim_vmalloc(sz)
#define vfree(p)       shim_vfree(p)
#define kvmalloc(sz, g) shim_kvmalloc(sz, g)
#define kvfree(p)      shim_kvfree(p)
#endif

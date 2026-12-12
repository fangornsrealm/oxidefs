/* host-leg shim for <linux/fs.h> — struct file, loff_t, ssize_t, IS_ERR,
 * ERR_PTR, PTR_ERR. The vdev I/O section of backend.c references these; the
 * pool test does not call them, but they must compile. */
#ifndef _HOSTLEG_LINUX_FS_H
#define _HOSTLEG_LINUX_FS_H
#include <sys/types.h>
/* loff_t: the kernel's is `long long`; glibc's sys/types.h already typedefs
 * it as `long` (64-bit on this host). Do NOT re-define it (conflict). */
typedef __ssize_t ssize_t;
struct file;
struct inode;
struct path;
#define IS_ERR(ptr)        ((unsigned long)(void *)(ptr) >= (unsigned long)-4095)
#define IS_ERR_OR_NULL(p)  ((p) == NULL || IS_ERR(p))
#define ERR_PTR(v)         ((void *)(long)(v))
#define PTR_ERR(ptr)       ((long)(void *)(ptr))
#define MAXPATHLEN 4096
#define O_LARGEFILE 0u
#endif

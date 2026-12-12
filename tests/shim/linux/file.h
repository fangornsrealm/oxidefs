/* host-leg shim for <linux/file.h> — filp_open/filp_close. Stubs (the pool
 * test does not call the vdev I/O paths). */
#ifndef _HOSTLEG_LINUX_FILE_H
#define _HOSTLEG_LINUX_FILE_H
struct file;
#include <linux/fs.h>		/* loff_t, ssize_t */
struct file *shim_filp_open(const char *path, int flags, unsigned int mode);
int shim_filp_close(struct file *f, void *flags);
#define filp_open(p, fl, mo)  shim_filp_open(p, fl, mo)
#define filp_close(f, fl)     shim_filp_close(f, fl)
/* the vdev I/O section calls these by their real names (kernel_read/write,
 * ftruncate) — map to the shims defined in pool_hostleg.c. */
ssize_t shim_kernel_read(struct file *f, void *buf, size_t len, loff_t *pos);
ssize_t shim_kernel_write(struct file *f, const void *buf, size_t len, loff_t *pos);
int shim_ftruncate(struct file *f, loff_t len);
#define kernel_read(f, b, l, p)   shim_kernel_read(f, b, l, p)
#define kernel_write(f, b, l, p)  shim_kernel_write(f, b, l, p)
#define ftruncate(f, l)           shim_ftruncate(f, l)
/* the vdev section also calls these by their real names */
struct inode { long i_size; };
int shim_vfs_fsync(struct file *f, int flags);
unsigned long shim_i_size_read(struct inode *i);
struct inode *shim_file_inode(struct file *f);
void shim_fput(struct file *f);
#define vfs_fsync(f, fl)   shim_vfs_fsync(f, fl)
#define i_size_read(i)     shim_i_size_read(i)
#define file_inode(f)      shim_file_inode(f)
#define fput(f)            shim_fput(f)
#endif

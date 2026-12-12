/* host-leg shim for <linux/errno.h> — the errno constants backend.c uses
 * (EIO, ENOSPC, ENOMEM, EINVAL, EBADF, EFAULT, ENOTSUP, EAGAIN, EIO, ...).
 * The host <errno.h> has most; ensure the kernel-specific ones too. */
#ifndef _HOSTLEG_LINUX_ERRNO_H
#define _HOSTLEG_LINUX_ERRNO_H
#include <errno.h>
#ifndef EIO
#define EIO 5
#endif
#ifndef EINVAL
#define EINVAL 22
#endif
#ifndef ENOMEM
#define ENOMEM 12
#endif
#ifndef ENOSPC
#define ENOSPC 28
#endif
#ifndef EBADF
#define EBADF 9
#endif
#ifndef EFAULT
#define EFAULT 14
#endif
#ifndef ENOTSUP
#define ENOTSUP 95
#endif
#ifndef EAGAIN
#define EAGAIN 11
#endif
#endif

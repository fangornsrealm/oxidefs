/* host-leg shim for <linux/fcntl.h> — O_* flags. */
#ifndef _HOSTLEG_LINUX_FCNTL_H
#define _HOSTLEG_LINUX_FCNTL_H
#include <fcntl.h>
#ifndef O_DIRECT
#define O_DIRECT 040000
#endif
#endif

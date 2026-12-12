/* host-leg shim for <linux/types.h> — the base integer types backend.c's pool
 * section uses. Mirrors the kernel's fixed-width types. */
#ifndef _HOSTLEG_LINUX_TYPES_H
#define _HOSTLEG_LINUX_TYPES_H
#include <stdint.h>
#include <stddef.h>
#include <stdbool.h>
typedef int bool_t;
#endif

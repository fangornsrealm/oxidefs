/* host-leg shim for <linux/printk.h> — pr_info/pr_warn/pr_emerg. Route to
 * stderr (the load diagnostic + heartbeat status are useful to see; the hot
 * path is print-free, so no flood). */
#ifndef _HOSTLEG_LINUX_PRINTK_H
#define _HOSTLEG_LINUX_PRINTK_H
#include <stdio.h>
#define pr_info(...)   do { fprintf(stderr, __VA_ARGS__); } while (0)
#define pr_warn(...)   do { fprintf(stderr, __VA_ARGS__); } while (0)
#define pr_err(...)    do { fprintf(stderr, __VA_ARGS__); } while (0)
#define pr_emerg(...)  do { fprintf(stderr, __VA_ARGS__); } while (0)
static inline void dump_stack(void) { }
#endif

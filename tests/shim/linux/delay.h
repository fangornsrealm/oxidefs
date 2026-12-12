/* host-leg shim for <linux/delay.h> — msecs_to_jiffies. */
#ifndef _HOSTLEG_LINUX_DELAY_H
#define _HOSTLEG_LINUX_DELAY_H
static inline int msecs_to_jiffies(int ms) { (void)ms; return 1; }
#endif

/* host-leg shim for <linux/jiffies.h> — jiffies, HZ, time_after. The
 * heartbeat uses these; in the host test the heartbeat is NOT started (the
 * pool test drives oxidefs_pool_init, which starts it — so provide a
 * functional-enough jiffies that doesn't sleep forever). */
#ifndef _HOSTLEG_LINUX_JIFFIES_H
#define _HOSTLEG_LINUX_JIFFIES_H
#include <time.h>
#ifndef HZ
#define HZ 100
#endif
static inline unsigned long long _hostleg_jiffies_now(void)
{
	struct timespec ts;
	clock_gettime(CLOCK_MONOTONIC, &ts);
	return (unsigned long long)ts.tv_sec * HZ + (unsigned long long)ts.tv_nsec / (1000000000LL / HZ);
}
#define jiffies _hostleg_jiffies_now()
static inline int time_after(unsigned long long a, unsigned long long b)
{ return (int)(a - b) > 0; }
#endif

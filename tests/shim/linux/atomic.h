/* host-leg shim for <linux/atomic.h> — atomic ops for the lock-free
 * ox_reserve_pop. The kernel's READ_ONCE/WRITE_ONCE are compiler barriers;
 * cmpxchg is an atomic compare-and-swap. For the host-leg test (single-threaded
 * or lightly-threaded under ASan), a plain load/store + a CAS loop is
 * sufficient. */
#ifndef _HOSTLEG_LINUX_ATOMIC_H
#define _HOSTLEG_LINUX_ATOMIC_H

#include <stdatomic.h>

#define READ_ONCE(x)  ({ typeof(x) __v; __v = (x); __v; })
#define WRITE_ONCE(x, v) ({ (x) = (v); })

static inline long cmpxchg(volatile long *ptr, long old, long new)
{
    return atomic_compare_exchange_strong((atomic_long *)ptr, &old, new) ? new : old;
}

#endif

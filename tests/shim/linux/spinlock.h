/* host-leg shim for <linux/spinlock.h> — spinlock_t + lock/unlock/init.
 * The host test is single-threaded, so a no-op lock is correct (the pool's
 * spinlock is only taken on the rare carve path, and the test is single-
 * threaded, so there is no contention to serialize). */
#ifndef _HOSTLEG_LINUX_SPINLOCK_H
#define _HOSTLEG_LINUX_SPINLOCK_H
typedef int spinlock_t;
static inline void spin_lock(spinlock_t *l)   { (void)l; }
static inline void spin_unlock(spinlock_t *l) { (void)l; }
static inline void spin_lock_init(spinlock_t *l) { *l = 0; }
#endif

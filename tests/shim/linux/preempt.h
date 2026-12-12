/* host-leg shim for <linux/preempt.h> — in_atomic(). The host test
 * controls the fault context via a global flag (test_in_atomic), so the shim
 * reads that flag. This is what lets the test exercise the re-entry guard
 * path (the 15:26/15:34 class) deterministically. */
#ifndef _HOSTLEG_LINUX_PREEMPT_H
#define _HOSTLEG_LINUX_PREEMPT_H
extern bool test_in_atomic;
static inline bool in_atomic(void) { return test_in_atomic; }
#endif

/* host-leg shim for <linux/sched.h> — cond_resched, schedule_timeout,
 * current/task_struct. Stubs (the pool test does not call the OOM-yield
 * path). */
#ifndef _HOSTLEG_LINUX_SCHED_H
#define _HOSTLEG_LINUX_SCHED_H
struct task_struct { long pid; };	/* backend.c reads current->pid */
extern struct task_struct *current;
static inline void cond_resched(void) { }
long shim_schedule_timeout(int jiffies);
#define schedule_timeout(j) shim_schedule_timeout(j)
long shim_schedule_timeout_interruptible(int jiffies);
#define schedule_timeout_interruptible(j) shim_schedule_timeout_interruptible(j)
int shim_msleep_interruptible(int ms);
#define msleep_interruptible(ms) shim_msleep_interruptible(ms)
#endif

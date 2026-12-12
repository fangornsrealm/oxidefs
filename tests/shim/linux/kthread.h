/* host-leg shim for <linux/kthread.h> — kthread_run/stop/should_stop.
 * The heartbeat uses these. In the host test we provide a NO-OP heartbeat:
 * kthread_run returns a fake task (non-NULL, non-ERR) so oxidefs_pool_init
 * succeeds and ox_heart.running is true, but the kthread body is never run
 * (the test doesn't need the heartbeat — it needs the pool + reserve). This
 * avoids the test hanging on schedule_timeout. */
#ifndef _HOSTLEG_LINUX_KTHREAD_H
#define _HOSTLEG_LINUX_KTHREAD_H
struct task_struct;
struct task_struct *shim_kthread_run(int (*fn)(void *), void *arg, const char *name);
void shim_kthread_stop(struct task_struct *t);
int shim_kthread_should_stop(void);
#define kthread_run(fn, arg, name)  shim_kthread_run(fn, arg, name)
#define kthread_stop(t)             shim_kthread_stop(t)
#define kthread_should_stop()       shim_kthread_should_stop()
#endif

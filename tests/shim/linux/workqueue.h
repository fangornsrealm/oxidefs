/* host-leg shim for <linux/workqueue.h> — the 15.12 engine dispatch on a
 * kworker. The host-leg test doesn't exercise the workqueue path (it tests
 * the allocator + vdev surface), so this shim provides just enough for
 * backend.c to compile. */
#ifndef _HOSTLEG_LINUX_WORKQUEUE_H
#define _HOSTLEG_LINUX_WORKQUEUE_H

#include <stddef.h>

#define WQ_UNBOUND 0x0001u

typedef struct workqueue_struct workqueue_struct;
typedef struct work_struct work_struct;

typedef void (*work_func_t)(struct work_struct *work);

struct work_struct {
    work_func_t func;
    void *data;
};

static inline void container_of_check(void) {}

#define container_of(ptr, type, member) \
    ((type *)((char *)(ptr) - offsetof(type, member)))

static inline void INIT_WORK(struct work_struct *work, work_func_t func)
{
    work->func = func;
    work->data = NULL;
}

static inline struct workqueue_struct *alloc_workqueue(const char *name, unsigned int flags, int max_active)
{
    (void)name; (void)flags; (void)max_active;
    return (void *)1; /* a non-NULL sentinel (the host-leg test doesn't use it) */
}

static inline void destroy_workqueue(struct workqueue_struct *wq)
{
    (void)wq;
}

static inline int queue_work(struct workqueue_struct *wq, struct work_struct *work)
{
    (void)wq; (void)work;
    return 1;
}

#endif

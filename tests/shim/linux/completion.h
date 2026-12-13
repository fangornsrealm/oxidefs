/* host-leg shim for <linux/completion.h> — the 15.12 wait-for-work sync.
 * The host-leg test doesn't exercise the workqueue path, so this shim
 * provides just enough for backend.c to compile. backend.c uses
 * `struct completion` (a struct tag), so this shim defines that. */
#ifndef _HOSTLEG_LINUX_COMPLETION_H
#define _HOSTLEG_LINUX_COMPLETION_H

struct completion {
    int done;
};

static inline void init_completion(struct completion *c)
{
    c->done = 0;
}

static inline void complete(struct completion *c)
{
    c->done = 1;
}

static inline long wait_for_completion_interruptible(struct completion *c)
{
    (void)c;
    return 0;
}

#endif

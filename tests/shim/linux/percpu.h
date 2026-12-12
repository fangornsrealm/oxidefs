/* host-leg shim for <linux/percpu.h> — DEFINE_PER_CPU + this_cpu_*.
 * The pool's re-entry guard uses a per-CPU depth counter (multiple CPUs can
 * be in oxidefs_kmalloc concurrently). In the single-threaded host test, a
 * plain static is a faithful stand-in (no concurrency to isolate). */
#ifndef _HOSTLEG_LINUX_PERCPU_H
#define _HOSTLEG_LINUX_PERCPU_H
#define DEFINE_PER_CPU(t, n)   static t n
#define this_cpu_read(n)      (n)
#define this_cpu_inc(n)       ((void)(n)++)
#define this_cpu_dec(n)       ((void)(n)--)
#endif

/* host-leg shim for <linux/module.h> — module macros + EXPORT_SYMBOL. The
 * pool section uses EXPORT_SYMBOL for its entry points (no-op in the host
 * test). */
#ifndef _HOSTLEG_LINUX_MODULE_H
#define _HOSTLEG_LINUX_MODULE_H
#define EXPORT_SYMBOL(sym)
#define EXPORT_SYMBOL_GPL(sym)
#define MODULE_LICENSE(l)
#define MODULE_AUTHOR(a)
#define MODULE_DESCRIPTION(d)
#define MODULE_VERSION(v)
/* module_param_named(name, var, type, perm) — backend.c's pool_mb / vdev_root
 * params. No-op in the host test (the params are set by the test calling
 * oxidefs_pool_init directly). */
#define module_param_named(name, var, type, perm)
#define MODULE_PARM_DESC(name, d)
#define charp char *
#endif

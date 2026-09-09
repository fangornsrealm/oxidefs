// SPDX-License-Identifier: GPL-2.0
/*
 * oxidefs module parameters (C shim).
 *
 * The 6.18 in-kernel Rust `module!` macro has **no module-parameter support**,
 * so the MVP tunables live in this small C object and are linked into the same
 * kernel module (Kbuild: `oxidefs-y := oxidefs_main.o params.o`).
 *
 * The Rust side reads the live value through an `extern "C" { static ... }`
 * binding, so each parameter variable is declared **non-static** (external
 * linkage) — unlike the usual `static` module-param idiom — to let the Rust
 * object resolve the symbol at link time.
 *
 * The `module!` macro owns `license`/`author`/`description`/`init`/`exit`, so
 * they are deliberately *not* repeated here (only `MODULE_PARM_DESC`, which
 * has no conflicting symbol, is used).
 */

#include <linux/module.h>
#include <linux/param.h>

/* kmsg log level (0-7, kernel priority scale; default 6 = KERN_INFO).
 * A message of severity S is emitted when log_level >= S (3=ERR, 4=WARN,
 * 6=INFO, 7=DEBUG). See the `oxlog!` macro in oxidefs_main.rs.
 */
unsigned int oxidefs_log_level = 6;
/* `module_param_named` gives the parameter the user-visible name `log_level`
 * (the C variable keeps the `oxidefs_` prefix for the Rust `extern "C"`
 * binding, and to avoid collisions with other modules' parameters).
 */
module_param_named(log_level, oxidefs_log_level, uint, 0644);
MODULE_PARM_DESC(log_level,
		 "OxideFS kmsg log level (0-7; 6 = KERN_INFO default)");

/* Enforce the CAP_SYS_ADMIN secpolicy on every ioctl (matches the dominant
 * Linux OpenZFS policy). 0 disables the check (useful for local testing).
 */
bool oxidefs_enforce_secpolicy = 1;
module_param_named(enforce_secpolicy, oxidefs_enforce_secpolicy, bool, 0644);
MODULE_PARM_DESC(enforce_secpolicy,
		 "Enforce CAP_SYS_ADMIN secpolicy on all ioctls (1 = default)");

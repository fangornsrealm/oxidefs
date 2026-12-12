// SPDX-License-Identifier: GPL-2.0
/*
 * oxidefs C shim — module parameters + version-isolated secpolicy.
 *
 * This is the single C object linked into the module (Kbuild:
 * `oxidefs-y := oxidefs_main.o params.o`) and, per 44_PLAN_KMOD_ENGINE.md §1.4,
 * the one place where *version-sensitive C* lives. It has two jobs:
 *
 *  1. Module parameters. The in-kernel Rust `module!` macro has no
 *     module-parameter support in the target series, so the MVP tunables live
 *     here and are read from the Rust side through `extern "C" { static ... }`
 *     bindings. Each parameter variable is declared **non-static** (external
 *     linkage) so the Rust object resolves the symbol at link time. The
 *     `module!` macro owns license/author/description/init/exit, so they are
 *     deliberately not repeated here (only `MODULE_PARM_DESC`, which has no
 *     conflicting symbol).
 *
 *  2. Secpolicy (the `CAP_SYS_ADMIN` check). The kernel's `capable()` symbol
 *     is stable, but its *header/declaration* has moved across kernel series
 *     (6.18 → 6.19 → 7.x). To keep the FFI surface version-proof, the C shim
 *     owns the check: it guards the version-sensitive `#include` and exposes
 *     a **stable** wrapper `oxidefs_capable(int)` that the Rust side can bind
 *     without naming the volatile symbol. A future include-path or symbol
 *     shift is a one-line change *here* — `oxidefs_main.rs` is untouched.
 *
 * Version selection: the build system feeds `-DKMOD_KVER_MAJOR=<M>` and
 * `-DKMOD_KVER_MINOR=<m>` on the C command line (44_PLAN_KMOD_ENGINE.md §1.2),
 * so the `#if` below resolves against the target kernel's major/minor.
 */

#include <linux/module.h>
#include <linux/param.h>

/* ─────────────────────────────────────────────────────────────────────
 * Secpolicy — the `CAP_SYS_ADMIN` check, isolated from the Rust side.
 * ───────────────────────────────────────────────────────────────────── */

/* `capable()` (and `CAP_SYS_ADMIN`) are declared by the kernel capability
 * header. On every target series (6.18, 6.19, 7.x) that header is
 * <linux/capability.h>; the per-series `#if` is the single change point should
 * a future series relocate the declaration (e.g. to <linux/cred.h>). This
 * mirrors the `#[cfg(kmod_kver_* = "...")]` branches in `compat.rs`. */
#if defined(KMOD_KVER_MAJOR) && KMOD_KVER_MAJOR == 6 && \
    defined(KMOD_KVER_MINOR) && KMOD_KVER_MINOR == 18
#include <linux/capability.h>	/* 6.18 */
#elif defined(KMOD_KVER_MAJOR) && KMOD_KVER_MAJOR == 6
#include <linux/capability.h>	/* 6.19+ */
#elif defined(KMOD_KVER_MAJOR) && KMOD_KVER_MAJOR == 7
#include <linux/capability.h>	/* 7.x */
#else
#include <linux/capability.h>	/* unknown / unspecified series */
#endif

/* `CAP_SYS_ADMIN` is defined by the header above; the fallback keeps this
 * shim self-contained if a header ever drops it. Stable at 21 across the
 * target series. */
#ifndef CAP_SYS_ADMIN
#define CAP_SYS_ADMIN 21
#endif

/**
 * oxidefs_capable - stable secpolicy probe for the Rust side.
 * @cap: capability number to test (e.g. CAP_SYS_ADMIN).
 *
 * Returns the same 0/1 the kernel's `capable()` returns for the current task's
 * credentials, wrapped so the FFI symbol is version-proof. This is the single
 * point that names the version-volatile `capable()` symbol; `oxidefs_main.rs`
 * binds only `oxidefs_capable` (the current K1 build may still bind the
 * kernel's exported `capable` directly — both resolve to the same symbol).
 */
int oxidefs_capable(int cap)
{
	return capable(cap);
}

/* ─────────────────────────────────────────────────────────────────────
 * Module parameters (external linkage for the Rust `extern "C"` statics).
 * ───────────────────────────────────────────────────────────────────── */

/* kmsg log level (0-7, kernel priority scale; default 6 = KERN_INFO).
 * A message of severity S is emitted when log_level >= S (3=ERR, 4=WARN,
 * 6=INFO, 7=DEBUG). See the `oxlog!` macro in oxidefs_main.rs. */
unsigned int oxidefs_log_level = 6;
/* `module_param_named` gives the parameter the user-visible name `log_level`
 * (the C variable keeps the `oxidefs_` prefix for the Rust `extern "C"`
 * binding, and to avoid collisions with other modules' parameters). */
module_param_named(log_level, oxidefs_log_level, uint, 0644);
MODULE_PARM_DESC(log_level,
		 "OxideFS kmsg log level (0-7; 6 = KERN_INFO default)");

/* Enforce the CAP_SYS_ADMIN secpolicy on every ioctl (matches the dominant
 * Linux OpenZFS policy). 0 disables the check (useful for local testing). */
bool oxidefs_enforce_secpolicy = 1;
module_param_named(enforce_secpolicy, oxidefs_enforce_secpolicy, bool, 0644);
MODULE_PARM_DESC(enforce_secpolicy,
		 "Enforce CAP_SYS_ADMIN secpolicy on all ioctls (1 = default)");

/* 15.05: the pre-pinned pool size in MiB (default 512). The pool backing is
 * allocated at `insmod` (idle box, `GFP_KERNEL`), sized to this, and serves
 * the engine's `Vec`/`String`/ARC/data-buffer allocations without ever
 * allocating kernel memory in the ioctl path (the 13:25 / 14:50:38
 * double-fault fix). Clamped to [64, 4096] by `oxidefs_pool_init`. */
unsigned int oxidefs_pool_mb = 512;
module_param_named(pool_mb, oxidefs_pool_mb, uint, 0644);
MODULE_PARM_DESC(pool_mb,
		 "OxideFS pre-pinned pool size in MiB (default 512; clamped 64..4096)");

/* Stable accessor for the Rust side (the parameter variable is external, but
 * the accessor keeps the FFI surface explicit and lets us apply the clamp
 * default if needed). */
unsigned int oxidefs_get_pool_mb(void)
{
	return oxidefs_pool_mb;
}
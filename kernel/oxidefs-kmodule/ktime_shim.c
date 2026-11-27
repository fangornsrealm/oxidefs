// SPDX-License-Identifier: GPL-2.0
/*
 * oxidefs timekeeping shims — global `ktime_get_*_ns` for the M2 engine
 * closure.
 *
 * The engine closure (rust/oxlibs-*) references `ktime_get_boottime_ns`
 * and `ktime_get_realtime_ns` as **global** undefined symbols, but the
 * kernel only provides them as `static inline` in
 * `<linux/timekeeping.h>` (not exported). The static inline exists in
 * *every* translation unit that touches the kernel headers — it is
 * pulled in transitively even without a direct include
 * (`linux/module.h` -> `linux/kmod.h` -> ... -> `linux/ktime.h` ->
 * `linux/timekeeping.h`) — so a global definition with the same name in
 * any header-including TU would be a redefinition error, and a local
 * (static) copy could not satisfy the closure's *global* reference
 * anyway.
 *
 * This file is therefore deliberately **header-less**: it defines the
 * two globals as plain C over the *exported* `ktime_get_with_offset`
 * (declared by hand below). Its `enum tk_offsets` parameter
 * (TK_OFFS_REAL=0, TK_OFFS_BOOT=1) is ABI-identical to `int` on x86-64,
 * so the local declaration is exact. The return type is the same
 * `u64` (unsigned long long in RAX) the kernel typedefs use.
 *
 * Both symbols were verified present and exported on the 6.18 and 7.x
 * target trees, so no `#if` branch is needed.
 */

long long ktime_get_with_offset(int tkoff);

/* Monotonic since-boot nanoseconds. */
unsigned long long ktime_get_boottime_ns(void)
{
	return (unsigned long long)ktime_get_with_offset(1); /* TK_OFFS_BOOT */
}

/* Wall-clock nanoseconds. */
unsigned long long ktime_get_realtime_ns(void)
{
	return (unsigned long long)ktime_get_with_offset(0); /* TK_OFFS_REAL */
}

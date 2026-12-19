/* SPDX-License-Identifier: GPL-2.0 */
/*
 * oxidefs_libcalls.c — the 4 libgcc libcalls the engine closure references
 * but that neither the running kernel nor our rust-src `compiler_builtins`
 * (the host one ships them as weak stubs from the C-based compiler-rt
 * fallback) provides:
 *
 *   __udivti3 / __umodti3      unsigned 128-bit divide / modulo
 *   __extendhfsf2              float  -> double
 *   __truncsfhf2               double -> float
 *
 * Each is defined `__attribute__((weak))` so that if the real (strong)
 * definition is ever present (the kernel's own libgcc, a future
 * `compiler_builtins` that emits them, …) the strong one wins at link time.
 * The two float conversions are pure casts (no-fp-strict-aliasing concern:
 * these are the standard libgcc entry points, defined as the C casts the
 * GCC/Clang front-end lower them to). The 128-bit div/mod is a straight
 * long-division loop — the engine's 128-bit integer math (the ZFS
 * checksum / space-map paths) hits these only on the rare 128-bit
 * divisor; correctness, not speed, is the goal.
 *
 * `unsigned __int128` is a clang/gcc extension available to the `cc` we
 * build with (the kernel's own `libgcc` uses the same).
 */

/* unsigned __int128 div: returns quotient; *rem (if non-NULL) gets the
 * remainder.  a/b with b != 0. */
static unsigned __int128
udivti128(unsigned __int128 a, unsigned __int128 b, unsigned __int128 *rem)
{
	unsigned __int128 q = 0, r = 0;
	int i;

	/* Bring the remainder up into range for the MSB bit of the dividend. */
	for (i = 127; i >= 0; i--) {
		r <<= 1;
		r |= (a >> i) & 1;
		if (r >= b) {
			r -= b;
			q |= (1U << i);
		}
	}
	if (rem != 0)
		*rem = r;
	return (q);
}

__attribute__((weak))
unsigned __int128 __udivti3(unsigned __int128 a, unsigned __int128 b)
{
	return (udivti128(a, b, 0));
}

__attribute__((weak))
unsigned __int128 __umodti3(unsigned __int128 a, unsigned __int128 b)
{
	unsigned __int128 r;

	udivti128(a, b, &r);
	return (r);
}

__attribute__((weak))
double __extendhfsf2(float x)
{
	return ((double)x);
}

__attribute__((weak))
float __truncsfhf2(double x)
{
	return ((float)x);
}

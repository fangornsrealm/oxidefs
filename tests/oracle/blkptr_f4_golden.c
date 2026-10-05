/*
 * Standalone C oracle + golden-vector template for the `blkptr_t` on-disk
 * layout and the fletcher-4 checksum (ZIO_CHECKSUM_FLETCHER4 = 7, the pool
 * default).
 *
 * Two jobs (both byte-for-byte against the C reference):
 *
 *   1. **Layout probe** — mirrors the exact `blkptr_t` field order from
 *      `include/sys/spa.h` (L375-383) *without* pulling the full header
 *      chain, and prints `sizeof` + the `offsetof` of every field. This is
 *      the pattern for the ABI golden tests in `tests/abi/` (a struct that
 *      is field-for-field identical to the C definition: `dva_t` =
 *      `uint64_t[2]`, `zio_cksum_t` = `uint64_t[4]`).
 *   2. **fletcher-4 vectors** — a 1:1 copy of the C scalar loop
 *      (`module/zcommon/zfs_fletcher.c` `fletcher_4_scalar_native`):
 *      little-endian 32-bit words, `a += w; b += a; c += b; d += c;` over
 *      `size/4` words (trailing partial word ignored). Emits a small fixed
 *      vector set (16-byte sequence, 64 bytes of 0xff, 64 bytes zeroed +
 *      one, all-zero) plus a fully-populated `blkptr_t` as hex.
 *
 * Build and run (no external dependencies):
 *
 *     cc -O2 tests/oracle/blkptr_f4_golden.c -o /tmp/blkptr_f4 && /tmp/blkptr_f4
 *
 * Status: **superseded — not wired into `make golden`.** The fletcher-4
 * vectors are now emitted by the wired `fletcher4_golden.c` (consumed by
 * `fletcher4_matches_c_oracle` in `crates/oxidefs-zfs/src/chksum/mod.rs`);
 * this file is kept only as the **standalone-oracle pattern** reference for
 * new C oracles in this directory (see
 * `43_PLAN_LAYER_01_missing_algorithms.md` §6 layer 2 and
 * `63_PLAN_vdev_types.md` for the raidz-math oracle planned on this
 * pattern): mirror the C type layout, self-check against a known vector,
 * emit hex via `printf`, and let a `make golden`-style target regenerate
 * the Rust golden module from stdout. Do not delete — `63_PLAN_vdev_types.md`
 * links to it.
 *
 * (Promoted from the repo-root temporary `_golden_gen.c`, 2026-10 cleanup.)
 */
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef struct { uint64_t dva_word[2]; } dva_t;
typedef struct { uint64_t zc_word[4]; } zio_cksum_t;
typedef struct {
	dva_t		blk_dva[3];
	uint64_t	blk_prop;
	uint64_t	blk_prop2;
	uint64_t	blk_pad;
	uint64_t	blk_birth_word[2];
	uint64_t	blk_fill;
	zio_cksum_t	blk_cksum;
} blkptr_t;

#define ZIO_SET_CHECKSUM(zcp,a,b,c,d) do {	\
	(zcp)->zc_word[0] = (uint64_t)(a);	\
	(zcp)->zc_word[1] = (uint64_t)(b);	\
	(zcp)->zc_word[2] = (uint64_t)(c);	\
	(zcp)->zc_word[3] = (uint64_t)(d);	\
} while (0)

static void
fletcher4(const void *buf, uint64_t size, uint64_t *out)
{
	const uint32_t *ip = buf;
	const uint32_t *ipend = ip + (size / sizeof (uint32_t));
	uint64_t a = 0, b = 0, c = 0, d = 0;
	for (; ip < ipend; ip++) {
		a += ip[0];
		b += a;
		c += b;
		d += c;
	}
	out[0] = a; out[1] = b; out[2] = c; out[3] = d;
}

int
main(void)
{
	printf("sizeof(blkptr_t)=%zu\n", sizeof (blkptr_t));
	printf("offsetof(blk_prop)=%zu blk_prop2=%zu blk_pad=%zu\n",
	    offsetof(blkptr_t, blk_prop), offsetof(blkptr_t, blk_prop2),
	    offsetof(blkptr_t, blk_pad));
	printf("offsetof(blk_birth_word)=%zu blk_fill=%zu blk_cksum=%zu\n",
	    offsetof(blkptr_t, blk_birth_word), offsetof(blkptr_t, blk_fill),
	    offsetof(blkptr_t, blk_cksum));

	blkptr_t bp;
	memset(&bp, 0, sizeof (bp));
	bp.blk_dva[0].dva_word[0] = 0x1111;
	bp.blk_dva[0].dva_word[1] = 0x2222;
	bp.blk_dva[1].dva_word[0] = 0x3333;
	bp.blk_dva[1].dva_word[1] = 0x4444;
	bp.blk_prop = 0xabcd;
	bp.blk_prop2 = 0xdef0;
	bp.blk_birth_word[0] = 0x0a5a5a;
	bp.blk_birth_word[1] = 0x0b5b5b;
	bp.blk_fill = 0x42;

	uint8_t seq16[16];
	for (int i = 0; i < 16; i++)
		seq16[i] = (uint8_t)i;
	uint64_t f4[4];
	fletcher4(seq16, 16, f4);
	ZIO_SET_CHECKSUM(&bp.blk_cksum, f4[0], f4[1], f4[2], f4[3]);
	printf("fletcher4(seq16)=%lx %lx %lx %lx\n", f4[0], f4[1], f4[2], f4[3]);

	/* extra fletcher4 vectors */
	uint8_t ff64[64]; for (int i = 0; i < 64; i++) ff64[i] = 0xff;
	uint64_t g[4]; fletcher4(ff64, 64, g);
	printf("fletcher4(ff64)=%lx %lx %lx %lx\n", g[0], g[1], g[2], g[3]);
	uint8_t one[64]; memset(one, 0, 64); one[0] = 1;
	fletcher4(one, 64, g);
	printf("fletcher4(one)=%lx %lx %lx %lx\n", g[0], g[1], g[2], g[3]);
	uint8_t z[64]; memset(z, 0, 64);
	fletcher4(z, 64, g);
	printf("fletcher4(zero)=%lx %lx %lx %lx\n", g[0], g[1], g[2], g[3]);

	printf("golden_hex=");
	const unsigned char *p = (const unsigned char *)&bp;
	for (size_t i = 0; i < sizeof (bp); i++)
		printf("%02x", p[i]);
	printf("\n");
	return 0;
}

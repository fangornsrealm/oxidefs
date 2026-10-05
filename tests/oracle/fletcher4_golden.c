/*
 * Standalone golden-vector oracle for the OpenZFS fletcher-4 checksum
 * (ZIO_CHECKSUM_FLETCHER4 = 7 — the pool default, and what the `on` option
 * resolves to).
 *
 * This is a 1:1 userspace port of the scalar references
 * `fletcher_4_scalar_native` / `fletcher_4_scalar_byteswap`
 * (`module/zcommon/zfs_fletcher.c`): little-endian 32-bit words,
 *
 *     a += w;
 *     b += a;
 *     c += b;
 *     d += c;
 *
 * over `size/4` words (a trailing partial word is ignored — the C reference
 * only ever reads whole 32-bit words). The byteswap variant folds
 * `BSWAP_32(w)` instead of `w` (on a little-endian host: the words are read
 * big-endian). digest = { a, b, c, d } (`ZIO_SET_CHECKSUM(zcp, a, b, c, d)`).
 *
 * Input. The input byte at index `i` is
 *
 *     b[i] = (i * 7) ^ (i >> 3)      (mod 256)
 *
 * — the *same* deterministic formula shared with the fletcher-2 oracle
 * (`tests/oracle/fletcher2_golden.c` `input_byte()` / the Rust
 * `chksum::golden_vectors::fletcher2_input_byte`), so there is no literal
 * array to keep in sync between the two implementations, and the same 1024-
 * byte input drives both the f2 and the f4 golden tables.
 *
 * Self-check. Before emitting anything, the oracle verifies itself against
 * the two hand-derived anchors already trusted by the Rust unit tests
 * (`chksum::mod` `fletcher4_known_vector_single_word` / `_two_words`):
 *
 *     one word  0x01000000  ->  { 1, 1, 1, 1 }
 *     words {1,2}           ->  { 3, 4, 5, 6 }
 *
 * and aborts non-zero on a mismatch, so a corrupted build can never pin a
 * bad vector.
 *
 * Usage:  fletcher4_golden
 *
 * Output: one `key=value` line per length in the canonical size list
 * (boundary + near-boundary sizes around 4-byte and 256-byte multiples —
 * the same list as the fletcher-2 oracle):
 *
 *     len=N native=<32 hex> byteswap=<32 hex>
 *
 * The digests are the `zio_cksum_t` words { a, b, c, d } emitted as their
 * on-disk (little-endian) byte sequence, i.e. the exact 32 bytes of
 * `zc_word[]`.
 *
 * Wired into `tests/oracle/generate_golden.py` (the `FLETCHER4_VECTORS`
 * table in `crates/oxidefs-zfs/src/chksum/golden_vectors.rs`) + `make golden`.
 */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
	uint64_t zc_word[4];
} zio_cksum_t;

static inline uint32_t
load_le32(const uint8_t *p)
{
	uint32_t w = 0;
	for (int i = 3; i >= 0; i--)
		w = (w << 8) | p[i];
	return (w);
}

static inline uint32_t
bswap_32(uint32_t x)
{
	return (((x & 0x000000FFu) << 24) |
	    ((x & 0x0000FF00u) << 8) |
	    ((x & 0x00FF0000u) >> 8) |
	    ((x & 0xFF000000u) >> 24));
}

static void
fletcher4(const void *buf, uint64_t size, int byteswap, zio_cksum_t *zcp)
{
	const uint8_t *p = buf;
	uint64_t n_words = size / sizeof (uint32_t);
	uint64_t a = 0, b = 0, c = 0, d = 0;
	uint64_t i;

	for (i = 0; i < n_words; i++) {
		uint32_t w = load_le32(p + i * 4);
		if (byteswap)
			w = bswap_32(w);
		a += w;
		b += a;
		c += b;
		d += c;
	}

	zcp->zc_word[0] = a;
	zcp->zc_word[1] = b;
	zcp->zc_word[2] = c;
	zcp->zc_word[3] = d;
}

static uint8_t
input_byte(size_t i)
{
	return (uint8_t)(((uint32_t)i * 7u) ^ ((uint32_t)i >> 3));
}

static void
print_digest(const zio_cksum_t *zcp)
{
	for (int w = 0; w < 4; w++)
		for (int b = 0; b < 8; b++)
			(void) printf("%02x",
			    (unsigned)(uint8_t)(zcp->zc_word[w] >> (8 * b)));
}

static void
die(const char *why)
{
	fprintf(stderr, "fletcher4_golden: %s\n", why);
	exit(1);
}

int
main(void)
{
	static const size_t lens[] = {
	    0, 1, 7, 8, 9, 15, 16, 17,
	    31, 32, 63, 64, 127, 128,
	    255, 256, 511, 512, 1024
	};
	static uint8_t input[1024];
	zio_cksum_t native, swapped;

	/* -- Self-check: two anchors already trusted by the Rust unit tests. */
	{
		uint8_t one[4] = { 0x01, 0x00, 0x00, 0x00 };
		zio_cksum_t zc;
		fletcher4(one, 4, 0, &zc);
		if (zc.zc_word[0] != 1 || zc.zc_word[1] != 1 ||
		    zc.zc_word[2] != 1 || zc.zc_word[3] != 1)
			die("single-word anchor mismatch — refusing to emit");
		(void) one;
	}
	{
		/* words {1,2} -> a=3 b=4 c=5 d=6. */
		uint8_t two[8] = {
		    0x01, 0x00, 0x00, 0x00,
		    0x02, 0x00, 0x00, 0x00
		};
		zio_cksum_t zc;
		fletcher4(two, 8, 0, &zc);
		if (zc.zc_word[0] != 3 || zc.zc_word[1] != 4 ||
		    zc.zc_word[2] != 5 || zc.zc_word[3] != 6)
			die("two-word anchor mismatch — refusing to emit");
	}

	for (size_t i = 0; i < sizeof (input); i++)
		input[i] = input_byte(i);

	for (size_t k = 0; k < sizeof (lens) / sizeof (lens[0]); k++) {
		fletcher4(input, lens[k], 0, &native);
		fletcher4(input, lens[k], 1, &swapped);
		printf("len=%zu native=", lens[k]);
		print_digest(&native);
		printf(" byteswap=");
		print_digest(&swapped);
		printf("\n");
	}
	return (0);
}

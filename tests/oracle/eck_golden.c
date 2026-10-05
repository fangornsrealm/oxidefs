/*
 * Standalone golden-vector oracle for the OpenZFS embedded-checksum
 * trailer (`zio_eck_t`, `include/sys/zio.h`) — 90-register §3.8.
 *
 * The ECK trailer is exactly two fields, 40 bytes:
 *
 *     typedef struct zio_eck {
 *         uint64_t  zec_magic;    // ZEC_MAGIC
 *         zio_cksum_t zec_cksum;  // 32 bytes (4 × u64 words)
 *     } zio_eck_t;
 *
 * with
 *
 *     #define ZEC_MAGIC 0x210da7ab10c7a11ULL
 *
 * The checksum is always computed over the **plaintext** (the logical
 * block contents) — even when the dataset is encrypted, because the ECK
 * trailer follows the ciphertext and is itself unencrypted. The per-block
 * IV / MAC are carried in the `blkptr` (the `blkptr_auth_buf_t`), not in
 * this trailer, so they are out of scope here (already pinned by
 * `aes_gcm_golden.c` / `ccm_golden.c`).
 *
 * The Rust port (`crates/oxidefs-zfs/src/io/eck.rs` `ZioEck` /
 * `ZioEckRaw`) must build a byte-identical 40-byte trailer from the same
 * checksum, and `fletcher4_compute` must produce the same 32-byte digest
 * over the same 512-byte plaintext.
 *
 * This is a 1:1 userspace port of the scalar fletcher-4 reference
 * (`module/zcommon/zfs_fletcher.c`) — the same little-endian 32-bit-word
 * accumulation as `tests/oracle/fletcher4_golden.c` — over a canonical
 * 512-byte plaintext whose byte `i` is
 *
 *     b[i] = (i * 7) ^ (i >> 3)      (mod 256)
 *
 * (the formula shared with the fletcher-2 / fletcher-4 oracles and the
 * Rust `chksum::golden_vectors`), so no literal array has to stay in sync.
 *
 * Self-check. Before emitting anything the oracle verifies the two
 * hand-derived fletcher-4 anchors already trusted by the Rust unit tests
 * (`fletcher4_known_vector_single_word` / `_two_words`) and the
 * `ZEC_MAGIC` literal, and aborts non-zero on a mismatch.
 *
 * Usage:  eck_golden
 *
 * Output: one line
 *
 *     len=512 cksum=<64 hex> trailer=<80 hex>
 *
 * where `cksum` is the 32-byte `zio_cksum_t` (the on-disk little-endian
 * byte sequence of the 4 words) and `trailer` is the full 40-byte
 * `zio_eck_t`: the 8-byte `ZEC_MAGIC` (little-endian) immediately
 * followed by the 32-byte `cksum`.
 */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define ZEC_MAGIC 0x210da7ab10c7a11ull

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
print_le64(uint64_t v)
{
	for (int b = 0; b < 8; b++)
		(void) printf("%02x", (unsigned)(uint8_t)(v >> (8 * b)));
}

static void
die(const char *why)
{
	fprintf(stderr, "eck_golden: %s\n", why);
	exit(1);
}

int
main(void)
{
	/* -- Self-check: the two fletcher-4 anchors (shared with the
	 *    fletcher4 oracle and the Rust unit tests). */
	{
		uint8_t one[4] = { 0x01, 0x00, 0x00, 0x00 };
		zio_cksum_t zc;

		fletcher4(one, 4, 0, &zc);
		if (zc.zc_word[0] != 1 || zc.zc_word[1] != 1 ||
		    zc.zc_word[2] != 1 || zc.zc_word[3] != 1)
			die("single-word anchor mismatch — refusing to emit");
	}
	{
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
	/* -- Self-check: the magic literal. */
	if (ZEC_MAGIC != 0x210da7ab10c7a11ull)
		die("ZEC_MAGIC literal mismatch — refusing to emit");

	/* -- Canonical 512-byte plaintext. */
	static uint8_t input[512];
	zio_cksum_t zc;

	for (int i = 0; i < 512; i++)
		input[i] = input_byte(i);

	fletcher4(input, 512, 0, &zc);

	(void) printf("len=512 cksum=");
	print_digest(&zc);
	(void) printf(" trailer=");
	print_le64(ZEC_MAGIC);
	print_digest(&zc);
	(void) printf("\n");
	return (0);
}

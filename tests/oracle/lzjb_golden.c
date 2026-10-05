/*
 * Standalone golden-vector oracle for the OpenZFS LZJB ("Jabberback")
 * compression codec (ZIO_COMPRESS_LZJB).
 *
 * This is a 1:1 userspace port of `zfs_lzjb_compress_buf` /
 * `zfs_lzjb_decompress_buf` (`module/zfs/lzjb.c`) with the C constants:
 * MATCH_BITS = 6, MATCH_MIN = 3, MATCH_MAX = (1 << 6) + 2 = 66,
 * OFFSET_MASK = (1 << 10) - 1 = 1023, LEMPEL_SIZE = 1024, and the
 * deterministic lempel seed (the C `kmem_zalloc`, i.e. zero-init, which makes
 * identical blocks compress identically and deduplicate).
 *
 * Parity claim: **format + decompressed-data identity**, NOT byte-for-byte
 * compressed-bytes equality. The on-disk token stream (groups of eight
 * tokens, each group prefixed by a copy-map byte; a token is a literal byte
 * or a two-byte copy with match length 3..=66 and offset 1..=1023) is the
 * interop contract — OpenZFS must be able to decompress our blocks and
 * vice-versa. The *compressed* bytes are deliberately not asserted equal:
 * Lempel-table seeding / match-extension can differ by one token between a
 * faithful port and the kernel build without changing the decoded data
 * (cf. `compress.rs` L81-87). The Rust test `lzjb_matches_c_oracle`
 * (compress.rs) asserts that the C oracle's compressed bytes **decode to
 * exactly the input** with the pure-Rust `lzjb_decompress` (the direction
 * that must interop), plus the on-disk format invariants.
 *
 * Usage:  lzjb_golden
 *
 * Output: one `key=value ...` line per canonical payload —
 *
 *     name=<token> slen=<N> clen=<M> compressed=<hex>
 *     name=<token> slen=<N> stored=1            (would not fit the bound)
 *
 * The payload formulas are deterministic (no literal arrays), shared with
 * the Rust test so there is no source to keep in sync.
 */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define MATCH_BITS 6
#define MATCH_MIN 3
#define MATCH_MAX ((1 << MATCH_BITS) + (MATCH_MIN - 1))
#define OFFSET_MASK ((1 << (16 - MATCH_BITS)) - 1)
#define LEMPEL_SIZE 1024

typedef unsigned char uchar_t;

/* 1:1 of `zfs_lzjb_compress_buf` (`module/zfs/lzjb.c`). Returns the
 * compressed length, or `s_len` (the "store uncompressed" signal) if a full
 * group would not fit the destination capacity — exactly the C contract. */
static size_t
lzjb_compress(const uchar_t *s_start, uchar_t *d_start, size_t s_len, size_t d_len)
{
	const uchar_t *src = s_start;
	uchar_t *dst = d_start;
	uchar_t *cpy;
	uchar_t *copymap = NULL;
	int copymask = 1 << 7; /* NBBY - 1 */
	int mlen, offset, hash;
	uint16_t *hp;
	uint16_t *lempel;

	lempel = (uint16_t *)calloc(LEMPEL_SIZE, sizeof (uint16_t)); /* zero-init */
	while (src < s_start + s_len) {
		if ((copymask <<= 1) == (1 << 8)) {
			if (dst >= d_start + d_len - 1 - 2 * 8) {
				free(lempel);
				return (s_len);
			}
			copymask = 1;
			copymap = dst;
			*dst++ = 0;
		}
		if (src > s_start + s_len - MATCH_MAX) {
			*dst++ = *src++;
			continue;
		}
		hash = (src[0] << 16) + (src[1] << 8) + src[2];
		hash += hash >> 9;
		hash += hash >> 5;
		hp = &lempel[hash & (LEMPEL_SIZE - 1)];
		offset = (int)(src - (const uchar_t *)(intptr_t)*hp) & OFFSET_MASK;
		*hp = (uint16_t)(intptr_t)src;
		cpy = (uchar_t *)src - offset;
		if ((intptr_t)cpy >= (intptr_t)s_start && cpy != (uchar_t *)src &&
		    src[0] == cpy[0] && src[1] == cpy[1] && src[2] == cpy[2]) {
			*copymap |= (uchar_t)copymask;
			for (mlen = MATCH_MIN; mlen < MATCH_MAX; mlen++)
				if (src[mlen] != cpy[mlen])
					break;
			*dst++ = (uchar_t)(((mlen - MATCH_MIN) << (8 - MATCH_BITS)) |
			    (offset >> 8));
			*dst++ = (uchar_t)offset;
			src += mlen;
		} else {
			*dst++ = *src++;
		}
	}
	free(lempel);
	return (dst - d_start);
}

static size_t
lzjb_decompress(const uchar_t *s_start, size_t s_len, uchar_t *d_start, size_t d_len)
{
	const uchar_t *src = s_start;
	const uchar_t *s_end = s_start + s_len;
	uchar_t *dst = d_start;
	const uchar_t *d_end = d_start + d_len;
	uchar_t *cpy;
	uchar_t copymap = 0;
	int copymask = 1 << 7;
	int mlen, offset;

	while (dst < d_end) {
		if ((copymask <<= 1) == (1 << 8)) {
			copymask = 1;
			if (src >= s_end)
				return (d_len);
			copymap = *src++;
		}
		if (copymap & (uchar_t)copymask) {
			if (src + 2 > s_end)
				return (d_len);
			mlen = (src[0] >> (8 - MATCH_BITS)) + MATCH_MIN;
			offset = ((src[0] << 8) | src[1]) & OFFSET_MASK;
			src += 2;
			if ((cpy = dst - offset) < d_start)
				return (d_len);
			while (--mlen >= 0 && dst < d_end)
				*dst++ = *cpy++;
		} else {
			if (src >= s_end)
				return (d_len);
			*dst++ = *src++;
		}
	}
	return (d_len);
}

static void
print_hex(const uchar_t *p, size_t n)
{
	for (size_t i = 0; i < n; i++)
		(void) printf("%02x", p[i]);
}

/* Deterministic payload builder (mirrored by the Rust test). */
static size_t
build_payload(int kind, uchar_t *out, size_t cap)
{
	size_t n = 0;
	switch (kind) {
	case 0: {
		/* repetitive_4k: "oxidefs compression block pattern " tiled
		 * to 4096 bytes (matches the Rust round-trip test input). */
		static const char *unit = "oxidefs compression block pattern ";
		size_t ul = strlen(unit);
		while (n < 4096 && n < cap) {
			for (size_t i = 0; i < ul && n < cap; i++)
				out[n++] = (uchar_t)unit[i];
		}
		break;
	}
	case 1: {
		/* abcabc_2k: "abcabc" tiled to exactly 2048 bytes (2048 % 6 != 0 —
		 * the trailing tile is "ab"). */
		static const char unit[] = "abcabc";
		while (n < 2048 && n < cap) {
			out[n] = (uchar_t)unit[n % 6];
			n++;
		}
		break;
	}
	}
	return n;
}

int
main(void)
{
	static const char *names[] = { "repetitive_4k", "abcabc_2k" };
	static uchar_t plain[4096];
	static uchar_t comp[4096];

	for (int kind = 0; kind < 2; kind++) {
		size_t s_len = build_payload(kind, plain, sizeof (plain));
		size_t d_len = s_len - (s_len >> 3); /* zio_get_compression_max_size */
		size_t rlen = lzjb_compress(plain, comp, s_len, d_len);
		if (rlen == s_len) {
			printf("name=%s slen=%zu stored=1\n", names[kind], s_len);
			continue;
		}
		/* Self-check: the oracle's own decoder must expand the block
		 * to exactly the input — a bad port cannot pin a bad vector. */
		static uchar_t round[4096];
		if (lzjb_decompress(comp, rlen, round, s_len) != s_len ||
		    memcmp(round, plain, s_len) != 0) {
			fprintf(stderr, "lzjb_golden: %s round-trip self-check failed\n",
			    names[kind]);
			return (1);
		}
		printf("name=%s slen=%zu clen=%zu compressed=", names[kind], s_len, rlen);
		print_hex(comp, rlen);
		printf("\n");
	}
	return (0);
}

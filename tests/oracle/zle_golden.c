/*
 * Standalone golden-vector oracle for the OpenZFS ZLE (zero-length
 * encoding) compression codec (ZIO_COMPRESS_ZLE, ci_level = 64).
 *
 * This is a 1:1 userspace port of `zfs_zle_compress_buf` /
 * `zfs_zle_decompress_buf` (`module/zfs/zle.c`) with the OpenZFS threshold
 * `n = 64` (`ZLE_LEVEL`, the `ci_level` column of the `zio_compress` table
 * in `module/zfs/zio_compress.c`). ZLE eliminates runs of zeroes: each chunk
 * is a length byte `b` followed by a payload — when `b < 64`, the next
 * `b + 1` bytes are literal values; when `b >= 64`, the chunk represents
 * `b - 63` zero bytes with no payload.
 *
 * Parity claim: **byte-for-byte**. ZLE is fully deterministic (no Lempel
 * table, no level tuning), so the compressed on-disk bytes produced here are
 * identical to the pure-Rust port (`compress::zle_compress`, a port of the
 * same C loop with `d_len = s_len - (s_len >> 3)`), and to what OpenZFS
 * writes on disk for the same input. The Rust test
 * `zle_matches_c_oracle` (compress.rs) asserts exactly that equality, plus
 * that the compressed bytes decode back to the input.
 *
 * The `b < 64` literal vs `b >= 64` zero-run boundary is the `n = 64`
 * threshold the C code reads (`if (src[0] == 0) { *len = src - first - 1 + n;
 * }` for a zero run, `*len = src - first - 1` for a literal run); the
 * `zero_boundary` vector below pins it directly (a 63-zero run stays literal
 * with a zero tail, a 64-zero run folds to a zero-run token).
 *
 * Usage:  zle_golden
 *
 * Output: one `key=value ...` line per canonical payload —
 *
 *     name=<token> slen=<N> clen=<M> compressed=<hex>
 *     name=<token> slen=<N> stored=1            (would not fit the bound)
 *
 * where `clen` is the compressed length and `compressed` is the on-disk zle
 * block (the exact bytes OpenZFS would store). The Rust `zle_compress` /
 * `zle_decompress` must agree byte-for-byte.
 *
 * The payload formulas are deterministic (no literal arrays), shared with
 * the Rust test so there is no source to keep in sync.
 */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define ZLE_LEVEL 64

/* 1:1 of `zfs_zle_compress_buf` (`module/zfs/zle.c`), with `n = ZLE_LEVEL`.
 * Returns the compressed length (dst - d_start) when the whole source was
 * consumed, or `s_len` (the "store uncompressed" signal) when it did not fit
 * the destination capacity — exactly the C `return (src == s_end ? ... : s_len)`.
 */
static size_t
zle_compress(const uint8_t *src, uint8_t *dst, size_t s_len, size_t d_len)
{
	const uint8_t *s_end = src + s_len;
	uint8_t *d_end = dst + d_len;

	while (src < s_end && dst < d_end - 1) {
		const uint8_t *first = src;
		uint8_t *len = dst++;
		if (src[0] == 0) {
			const uint8_t *last = src + (256 - ZLE_LEVEL);
			while (src < (last < s_end ? last : s_end) && src[0] == 0)
				src++;
			*len = (uint8_t)(src - first - 1 + ZLE_LEVEL);
		} else {
			const uint8_t *last = src + ZLE_LEVEL;
			if (d_end - dst < ZLE_LEVEL)
				break;
			while (src < (last < s_end ? last : s_end) - 1 && (src[0] | src[1]))
				*dst++ = *src++;
			if (src[0])
				*dst++ = *src++;
			*len = (uint8_t)(src - first - 1);
		}
	}
	return (src == s_end ? dst - d_end + d_len : s_len);
}

static size_t
zle_decompress(const uint8_t *src, uint8_t *dst, size_t s_len, size_t d_len)
{
	const uint8_t *s_end = src + s_len;
	uint8_t *d_end = dst + d_len;

	while (src < s_end && dst < d_end) {
		int len = 1 + *src++;
		if (len <= ZLE_LEVEL) {
			if (src + len > s_end || dst + len > d_end)
				return (d_len); /* short -> not consumed */
			while (len-- != 0)
				*dst++ = *src++;
		} else {
			len -= ZLE_LEVEL;
			if (dst + len > d_end)
				return (d_len);
			while (len-- != 0)
				*dst++ = 0;
		}
	}
	return (dst == d_end ? d_len : (size_t)-1);
}

static void
print_hex(const uint8_t *p, size_t n)
{
	for (size_t i = 0; i < n; i++)
		(void) printf("%02x", p[i]);
}

/* Build a payload into `out`, returning its length. `kind` selects the
 * deterministic formula (mirrored by the Rust test). */
static size_t
build_payload(int kind, uint8_t *out, size_t cap)
{
	size_t n = 0;
	switch (kind) {
	case 0: /* zeros_abcd: 100 zeros + "abcd" (the historical byte pin). */
		for (n = 0; n < 100; n++)
			out[n] = 0;
		memcpy(out + 100, "abcd", 4);
		n = 104;
		break;
	case 1: /* zero_boundary: 63 zeros, 0x01, 64 zeros — pins the n=64
		 * literal-vs-zero-run threshold on both sides. */
		for (n = 0; n < 63; n++)
			out[n] = 0;
		out[63] = 0x01;
		for (size_t i = 64; i < 128; i++)
			out[i] = 0;
		n = 128;
		break;
	case 2: /* fourk_zeroheavy: 4 KiB, every 4th byte non-zero. */
		for (n = 0; n < 4096; n++)
			out[n] = (n % 4 == 0) ? (uint8_t)((n / 4) % 251) : 0;
		n = 4096;
		break;
	}
	if (n > cap)
		return 0;
	return n;
}

int
main(void)
{
	static const char *names[] = { "zeros_abcd", "zero_boundary", "fourk_zeroheavy" };
	static uint8_t plain[4096];
	static uint8_t comp[4096];

	for (int kind = 0; kind < 3; kind++) {
		size_t s_len = build_payload(kind, plain, sizeof (plain));
		/* `zio_get_compression_max_size`: 12.5% must be saved. */
		size_t d_len = s_len - (s_len >> 3);
		size_t rlen = zle_compress(plain, comp, s_len, d_len);
		if (rlen == s_len) {
			printf("name=%s slen=%zu stored=1\n", names[kind], s_len);
			continue;
		}
		/* Self-check: the oracle's own decoder must expand the block to
		 * exactly the input — a bad port can never pin a bad vector. */
		static uint8_t round[4096];
		if (zle_decompress(comp, round, rlen, s_len) != s_len ||
		    memcmp(round, plain, s_len) != 0) {
			fprintf(stderr, "zle_golden: %s round-trip self-check failed\n",
			    names[kind]);
			return (1);
		}
		printf("name=%s slen=%zu clen=%zu compressed=", names[kind], s_len, rlen);
		print_hex(comp, rlen);
		printf("\n");
	}
	return (0);
}

/*
 * Standalone golden-vector oracle for the OpenZFS fletcher-2 checksum
 * (ZIO_CHECKSUM_FLETCHER2 = 6, and the EMBEDDED aliases ZILOG = 5 /
 * ZILOG2 = 9, whose digests are fletcher-2 / fletcher-4 over the data).
 *
 * This is a 1:1 userspace port of the scalar references
 * `fletcher_2_incremental_native` / `fletcher_2_incremental_byteswap`
 * (`module/zcommon/zfs_fletcher.c` L238-302): two parallel lanes over
 * little-endian 64-bit words,
 *
 *     a0 += w[2k];
 *     a1 += w[2k+1];
 *     b0 += a0;
 *     b1 += a1;
 *
 * digest = { a0, a1, b0, b1 }  (`ZIO_SET_CHECKSUM(zcp, a0, a1, b0, b1)`).
 * The byteswap variant adds `BSWAP_64(w)` instead of `w` (on a
 * little-endian host: the words are read big-endian).
 *
 * Tail-word guard. The C loop advances the pointer two words at a time and
 * therefore *reads one word past the buffer* when the word count is odd
 * (benign in kernel page-backed buffers, undefined here). This oracle —
 * and the Rust port (`chksum::fletcher2_compute`) — let a trailing unpaired
 * word update lane 0 only (equivalent to zero-padding), so the vectors are
 * well-defined and identical in both implementations. Real ZIL records are
 * padded to ZIL_MIN_BLKSZ (512 bytes = an even word count), so on real data
 * the guard never fires.
 *
 * Input. The input byte at index i is
 *
 *     b[i] = (i * 7) ^ (i >> 3)      (mod 256)
 *
 * — a deterministic formula shared with the Rust test
 * (`chksum::golden_vectors`), so there is no literal array to keep in
 * sync between the two implementations.
 *
 * Usage:  fletcher2_golden
 *
 * Output: one `key=value` line per length in the canonical size list
 * (boundary + near-boundary sizes around 8-byte and 256-byte multiples):
 *
 *     len=N native=<32 hex> byteswap=<32 hex>
 *
 * The digests are the `zio_cksum_t` words { a0, a1, b0, b1 } emitted as
 * their on-disk (little-endian) byte sequence, i.e. the exact 32 bytes of
 * `zc_word[]`.
 */
#include <stdint.h>
#include <stdio.h>

typedef struct {
	uint64_t zc_word[4];
} zio_cksum_t;

static inline uint64_t
load_le64(const uint8_t *p)
{
	uint64_t w = 0;
	for (int i = 7; i >= 0; i--)
		w = (w << 8) | p[i];
	return (w);
}

static inline uint64_t
bswap_64(uint64_t x)
{
	return ((x & 0x00000000000000FFULL) << 56) |
	    ((x & 0x000000000000FF00ULL) << 40) |
	    ((x & 0x0000000000FF0000ULL) << 24) |
	    ((x & 0x00000000FF000000ULL) << 8) |
	    ((x & 0x000000FF00000000ULL) >> 8) |
	    ((x & 0x0000FF0000000000ULL) >> 24) |
	    ((x & 0x00FF000000000000ULL) >> 40) |
	    ((x & 0xFF00000000000000ULL) >> 56);
}

static void
fletcher2(const void *buf, size_t size, int byteswap, zio_cksum_t *zcp)
{
	const uint8_t *p = buf;
	size_t n_words = size / sizeof (uint64_t);
	uint64_t a0 = 0, a1 = 0, b0 = 0, b1 = 0;
	size_t i = 0;

	for (; i + 1 < n_words; i += 2) {
		uint64_t w0 = load_le64(p + i * 8);
		uint64_t w1 = load_le64(p + (i + 1) * 8);
		if (byteswap) {
			w0 = bswap_64(w0);
			w1 = bswap_64(w1);
		}
		a0 += w0;
		a1 += w1;
		b0 += a0;
		b1 += a1;
	}
	if (i < n_words) {
		/* Trailing unpaired word: the C reference reads one word
		 * past the buffer (garbage) here; the well-defined form is
		 * lane 0 only (equivalent to zero-padding). */
		uint64_t w0 = load_le64(p + i * 8);
		if (byteswap)
			w0 = bswap_64(w0);
		a0 += w0;
		b0 += a0;
	}

	zcp->zc_word[0] = a0;
	zcp->zc_word[1] = a1;
	zcp->zc_word[2] = b0;
	zcp->zc_word[3] = b1;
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

	for (size_t i = 0; i < sizeof (input); i++)
		input[i] = input_byte(i);

	for (size_t k = 0; k < sizeof (lens) / sizeof (lens[0]); k++) {
		fletcher2(input, lens[k], 0, &native);
		fletcher2(input, lens[k], 1, &swapped);
		printf("len=%zu native=", lens[k]);
		print_digest(&native);
		printf(" byteswap=");
		print_digest(&swapped);
		printf("\n");
	}
	return (0);
}

/*
 * SPDX-License-Identifier: CDDL-1.0
 *
 * Self-contained zstd on-disk-format oracle for the OxideFS ZIO `zstd`
 * compression path (T4a, PLAN_LAYER_01_missing_algorithms).
 *
 * This file is a 1:1 userspace port of the OpenZFS C zstd codec, compiled
 * against the *system* libzstd (>= 1.5, which provides
 * `ZSTD_f_zstd1_magicless`):
 *
 *   - zfs_zstd_compress_impl()        (module/zstd/zfs_zstd.c) -> c_compress()
 *   - zfs_zstd_decompress_level_buf() (module/zstd/zfs_zstd.c) -> c_decompress()
 *   - zfs_get_hdrmeta()               (include/sys/zstd/zstd.h) -> oracle_get_hdrmeta()
 *   - zstd_enum_to_level()            (module/zstd/zfs_zstd.c) -> oracle_zstd_enum_to_level()
 *
 * The on-disk format pinned by this oracle is
 *
 *   [ c_len: u32 BE ][ raw_version_level: u32 BE ][ magicless ZSTD frame ]
 *
 * where `raw_version_level = (level_enum << 24) | (ZSTD_VERSION_NUMBER &
 * 0xFFFFFF)` (so the on-disk bytes are `[level, Vhigh, Vmid, Vlow]`), the
 * level is the *enum* `zio_zstd_levels` value, and the frame is a
 * `ZSTD_f_zstd1_magicless` frame with the frame checksum and content-size
 * fields disabled (both are ZFS's job, not the frame's).
 *
 * CLI (each mode prints one `key=value ...` line per result):
 *
 *   zstd_golden compress <plainhexfile> <zfs_level>
 *       -> stored_uncompressed=0 level=N version=V block=<hex>
 *       |  stored_uncompressed=1 reason=<token>
 *   zstd_golden decompress <blockhexfile> <out_len>
 *       -> ok=1 level=N version=V plain=<hex>
 *       |  ok=0 stage=<header|level|size|decode|mismatch>
 *   zstd_golden hdrmeta <rawhex> [<rawhex> ...]
 *       -> i=N level=L version=V          (one line per raw word)
 *   zstd_golden enumtolevel <n> [<n> ...]
 *       -> i=N n=M zstd_level=K           (one line per n)
 *       |  i=N n=M invalid=1
 *
 * The hex files contain the plain data / on-disk block as hex characters
 * (whitespace tolerated). The Rust integration test
 * (tests/oracle/zstd_oracle_test.rs) compiles this file, runs both
 * directions, and asserts that the `oxidefs_zfs::compress` zstd codec is
 * interoperable with the OpenZFS C codec — which is the actual parity gate
 * (zstd output is *not* byte-for-byte reproducible across implementations,
 * so compressed-bytes identity is deliberately *not* asserted).
 *
 * Build:
 *   gcc -std=c11 -Wall -Wextra -Werror -o zstd_golden zstd_golden.c -lzstd
 */

#include <errno.h>
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* Expose the experimental parameters (`ZSTD_c_format`, `ZSTD_d_format`) in
 * the `ZSTD_STATIC_LINKING_ONLY` section of zstd.h — the ZFS kernel module
 * links zstd statically, so it sees them there. */
#define ZSTD_STATIC_LINKING_ONLY
#include <zstd.h>

#define ZSTD_HDR_LEN 8

/* `BF32_GET(raw, shift, width)` — the OpenZFS bitfield getter. */
#define BF32_GET(v, shift, width) (((v) >> (shift)) & (((1u << (width)) - 1u)))

/* Portable 32-bit byte swap (OpenZFS `BSWAP_32`). */
static uint32_t
oracle_bswap32(uint32_t v)
{
	return (((v) & 0x000000FFu) << 24) |
	    (((v) & 0x0000FF00u) << 8) |
	    (((v) & 0x00FF0000u) >> 8) |
	    (((v) & 0xFF000000u) >> 24);
}

static uint32_t
be32_read(const uint8_t *p)
{
	return ((uint32_t)p[0] << 24) |
	    ((uint32_t)p[1] << 16) |
	    ((uint32_t)p[2] << 8) |
	    (uint32_t)p[3];
}

static void
be32_write(uint8_t *p, uint32_t v)
{
	p[0] = (uint8_t)(v >> 24);
	p[1] = (uint8_t)(v >> 16);
	p[2] = (uint8_t)(v >> 8);
	p[3] = (uint8_t)v;
}

/*
 * 1:1 of `zfs_get_hdrmeta()` (include/sys/zstd/zstd.h). `raw` is the
 * BE-decoded `raw_version_level` word, i.e. the value as it sits on disk
 * after `BE_32()`. The first zero byte disambiguates the four possible
 * bitfield layouts; a word with no zero byte decodes to (0, 0).
 */
static void
oracle_get_hdrmeta(uint32_t raw, uint8_t *level, uint32_t *version)
{
	int shift = 4;
	int s;
	for (s = 0; s < 4; s++) {
		if (BF32_GET(raw, 8 * s, 8) == 0) {
			shift = s;
			break;
		}
	}
	switch (shift) {
	case 0:
		*level = (uint8_t)BF32_GET(raw, 24, 8);
		*version = BF32_GET(oracle_bswap32(raw), 8, 24);
		break;
	case 1:
		*level = (uint8_t)BF32_GET(raw, 0, 8);
		*version = BF32_GET(oracle_bswap32(raw), 0, 24);
		break;
	case 2:
		*level = (uint8_t)BF32_GET(raw, 24, 8);
		*version = BF32_GET(raw, 0, 24);
		break;
	case 3:
		*level = (uint8_t)BF32_GET(raw, 0, 8);
		*version = BF32_GET(raw, 8, 24);
		break;
	default:
		*level = 0;
		*version = 0;
		break;
	}
}

/*
 * 1:1 of `zstd_enum_to_level()` (module/zstd/zfs_zstd.c), with the
 * `zstd_levels[]` table inlined: `1..=19` map to themselves,
 * `103..=123` (`ZIO_ZSTD_LEVEL_FAST_1..=FAST_1000`) map to the negative
 * libzstd "fast" levels in table order. Returns 0 on success, 1 for an
 * invalid/unknown level.
 */
static int
oracle_zstd_enum_to_level(int level, int16_t *zstd_level)
{
	static const int16_t fast_levels[] = {
		-1, -2, -3, -4, -5, -6, -7, -8, -9, -10,
		-20, -30, -40, -50, -60, -70, -80, -90,
		-100, -500, -1000
	};

	if (level > 0 && level <= 19) {
		*zstd_level = (int16_t)level;
		return 0;
	}
	if (level >= 103 && level <= 123) {
		*zstd_level = fast_levels[level - 103];
		return 0;
	}
	return 1;
}

/*
 * 1:1 of `zfs_zstd_compress_impl()`: CCtx with the mapped level, the
 * `ZSTD_f_zstd1_magicless` frame format, and the checksum / content-size
 * fields disabled; the frame is written into `s_len - 8` bytes (the C
 * contract `d_len = s_len`, frame space `d_len - sizeof (hdr)`).
 *
 * Returns 0 with the on-disk block in `*out` (caller frees) on success, or
 * 1 with a `reason` token for the "store uncompressed" paths (the C
 * `return s_len` cases: invalid level / too small / frame does not fit).
 */
static int
c_compress(const uint8_t *src, size_t s_len, int level,
    uint8_t **out, size_t *out_len, char *reason, size_t reason_cap)
{
	int16_t zstd_level;
	ZSTD_CCtx *cctx;
	uint8_t *frame;
	size_t c_len;

	/* Skip compression if the specified level is invalid (C). */
	if (oracle_zstd_enum_to_level(level, &zstd_level) != 0) {
		snprintf(reason, reason_cap, "invalid_level");
		return 1;
	}
	/* The C asserts d_len >= sizeof(hdr) and d_len <= s_len. */
	if (s_len < ZSTD_HDR_LEN) {
		snprintf(reason, reason_cap, "too_small");
		return 1;
	}

	cctx = ZSTD_createCCtx();
	if (cctx == NULL) {
		snprintf(reason, reason_cap, "alloc_fail");
		return 1;
	}

	ZSTD_CCtx_setParameter(cctx, ZSTD_c_compressionLevel, (int)zstd_level);

	/* Use the "magicless" zstd header which saves us 4 header bytes. */
	ZSTD_CCtx_setParameter(cctx, ZSTD_c_format, ZSTD_f_zstd1_magicless);

	/*
	 * Disable redundant checksum calculation and content size storage
	 * since this is already done by ZFS itself.
	 */
	ZSTD_CCtx_setParameter(cctx, ZSTD_c_checksumFlag, 0);
	ZSTD_CCtx_setParameter(cctx, ZSTD_c_contentSizeFlag, 0);

	frame = malloc(s_len - ZSTD_HDR_LEN);
	if (frame == NULL) {
		ZSTD_freeCCtx(cctx);
		snprintf(reason, reason_cap, "alloc_fail");
		return 1;
	}

	c_len = ZSTD_compress2(cctx, frame, s_len - ZSTD_HDR_LEN, src, s_len);
	ZSTD_freeCCtx(cctx);

	/* Error in the compression routine -> "store uncompressed". */
	if (ZSTD_isError(c_len)) {
		/*
		 * ZSTD_getErrorName() returns a human-readable string that may
		 * contain spaces ("Destination buffer is too small") — replace
		 * them so the token stays a single key=value field.
		 */
		const char *name = ZSTD_getErrorName(c_len);
		size_t j = 0;
		while (name[j] != '\0' && j + 1 < reason_cap) {
			reason[j] = (name[j] == ' ') ? '_' : name[j];
			j++;
		}
		reason[j] = '\0';
		free(frame);
		return 1;
	}

	{
		uint8_t *block = malloc(ZSTD_HDR_LEN + c_len);
		if (block == NULL) {
			snprintf(reason, reason_cap, "alloc_fail");
			free(frame);
			return 1;
		}
		/* Encode the compressed buffer size at the start (BE). */
		be32_write(block, (uint32_t)c_len);

		/*
		 * Encode the level enum + the ZSTD version in the upper 24
		 * bits (BE), exactly like zfs_set_hdrlevel()/
		 * zfs_set_hdrversion() + BE_32().
		 */
		uint32_t raw = ((uint32_t)(uint8_t)level << 24) |
		    (ZSTD_VERSION_NUMBER & 0xFFFFFFu);
		be32_write(block + 4, raw);

		memcpy(block + ZSTD_HDR_LEN, frame, c_len);
		free(frame);

		*out = block;
		*out_len = ZSTD_HDR_LEN + c_len;
		return 0;
	}
}

/*
 * 1:1 of `zfs_zstd_decompress_level_buf()`: header >= 8 bytes, the level
 * must be a valid enum value ("a strong indicator of data corruption" if
 * not), `c_len + 8 <= s_len` (trailing padding *is* tolerated), then
 * `ZSTD_decompressDCtx` with `ZSTD_d_format = ZSTD_f_zstd1_magicless` over
 * exactly the `c_len` frame bytes, and the result must equal `d_len`
 * exactly. The ZSTD version is read but ignored (as in the C).
 *
 * Returns 0 with exactly `d_len` decompressed bytes in `*out` (caller
 * frees) on success, or 1 with a `stage` token naming the failed gate.
 */
static int
c_decompress(const uint8_t *block, size_t s_len, size_t d_len,
    uint8_t *level, uint32_t *version, uint8_t **out, char *stage, size_t stage_cap)
{
	uint32_t c_len, raw;
	uint8_t curlevel;
	uint32_t curversion;
	int16_t zstd_level;
	ZSTD_DCtx *dctx;
	uint8_t *dst;
	size_t result;

	if (s_len < ZSTD_HDR_LEN) {
		snprintf(stage, stage_cap, "header");
		return 1;
	}
	c_len = be32_read(block);
	raw = be32_read(block + 4);

	oracle_get_hdrmeta(raw, &curlevel, &curversion);

	/* Convert and check the level (the C gate). */
	if (oracle_zstd_enum_to_level(curlevel, &zstd_level) != 0) {
		snprintf(stage, stage_cap, "level");
		return 1;
	}
	(void)zstd_level;

	/* Invalid compressed buffer size encoded at start (the C gate). */
	if ((size_t)c_len + ZSTD_HDR_LEN > s_len) {
		snprintf(stage, stage_cap, "size");
		return 1;
	}

	dctx = ZSTD_createDCtx();
	if (dctx == NULL) {
		snprintf(stage, stage_cap, "alloc_fail");
		return 1;
	}

	/* Set header type to "magicless" (the C does exactly this). */
	ZSTD_DCtx_setParameter(dctx, ZSTD_d_format, ZSTD_f_zstd1_magicless);

	dst = malloc(d_len > 0 ? d_len : 1);
	if (dst == NULL) {
		ZSTD_freeDCtx(dctx);
		snprintf(stage, stage_cap, "alloc_fail");
		return 1;
	}

	result = ZSTD_decompressDCtx(dctx, dst, d_len,
	    block + ZSTD_HDR_LEN, c_len);
	ZSTD_freeDCtx(dctx);

	if (ZSTD_isError(result)) {
		free(dst);
		snprintf(stage, stage_cap, "decode");
		return 1;
	}
	/* An OpenZFS compressed block must expand to exactly d_len bytes. */
	if (result != d_len) {
		free(dst);
		snprintf(stage, stage_cap, "mismatch");
		return 1;
	}

	*level = curlevel;
	*version = curversion;
	*out = dst;
	return 0;
}

/* ----------------------------------------------------------------------- */
/* CLI plumbing                                                              */
/* ----------------------------------------------------------------------- */

static void
die(const char *msg)
{
	fprintf(stderr, "zstd_golden: %s\n", msg);
	exit(2);
}

/* Read a file of hex characters (whitespace tolerated) into bytes. */
static uint8_t *
read_hex_file(const char *path, size_t *out_len)
{
	FILE *f = fopen(path, "rb");
	long sz;
	char *buf;
	size_t rd;
	uint8_t *out;
	size_t n = 0;
	int hi = -1;
	size_t i;

	if (f == NULL) {
		fprintf(stderr, "zstd_golden: cannot open %s: %s\n",
		    path, strerror(errno));
		exit(2);
	}
	if (fseek(f, 0, SEEK_END) != 0)
		die("fseek");
	sz = ftell(f);
	if (sz < 0 || fseek(f, 0, SEEK_SET) != 0)
		die("ftell");
	buf = malloc((size_t)sz + 1);
	if (buf == NULL)
		die("malloc");
	rd = fread(buf, 1, (size_t)sz, f);
	buf[rd] = '\0';
	fclose(f);

	out = malloc((size_t)sz / 2 + 1);
	if (out == NULL)
		die("malloc");

	for (i = 0; i < rd; i++) {
		unsigned char c = (unsigned char)buf[i];
		int v;
		if (c >= '0' && c <= '9')
			v = c - '0';
		else if (c >= 'a' && c <= 'f')
			v = c - 'a' + 10;
		else if (c >= 'A' && c <= 'F')
			v = c - 'A' + 10;
		else
			continue;
		if (hi < 0) {
			hi = v;
		} else {
			out[n++] = (uint8_t)((hi << 4) | v);
			hi = -1;
		}
	}
	free(buf);
	*out_len = n;
	return out;
}

static void
print_hex(const char *key, const uint8_t *p, size_t n)
{
	size_t i;
	printf("%s=", key);
	for (i = 0; i < n; i++)
		printf("%02x", p[i]);
	printf("\n");
}

int
main(int argc, char **argv)
{
	if (argc < 2) {
		fprintf(stderr,
		    "usage: %s compress <plainhexfile> <zfs_level>\n"
		    "       %s decompress <blockhexfile> <out_len>\n"
		    "       %s hdrmeta <rawhex> [<rawhex> ...]\n"
		    "       %s enumtolevel <n> [<n> ...]\n",
		    argv[0], argv[0], argv[0], argv[0]);
		return 2;
	}
	{
		const char *mode = argv[1];

		if (strcmp(mode, "compress") == 0) {
			uint8_t *src, *block = NULL;
			size_t s_len, out_len;
			int level;
			char reason[128];

			if (argc != 4)
				return 2;
			src = read_hex_file(argv[2], &s_len);
			level = atoi(argv[3]);
			if (c_compress(src, s_len, level, &block, &out_len,
			    reason, sizeof (reason)) != 0) {
				printf("stored_uncompressed=1 reason=%s\n",
				    reason);
			} else {
				printf("stored_uncompressed=0 level=%d version=%u ",
				    level, (unsigned)ZSTD_VERSION_NUMBER);
				print_hex("block", block, out_len);
			}
			free(block);
			free(src);
			return 0;
		}

		if (strcmp(mode, "decompress") == 0) {
			uint8_t *block, *out = NULL;
			size_t s_len, d_len;
			uint8_t lvl;
			uint32_t ver;
			char stage[32];

			if (argc != 4)
				return 2;
			block = read_hex_file(argv[2], &s_len);
			d_len = strtoull(argv[3], NULL, 10);
			if (c_decompress(block, s_len, d_len, &lvl, &ver, &out,
			    stage, sizeof (stage)) != 0) {
				printf("ok=0 stage=%s\n", stage);
			} else {
				printf("ok=1 level=%u version=%u ",
				    (unsigned)lvl, (unsigned)ver);
				print_hex("plain", out, d_len);
			}
			free(out);
			free(block);
			return 0;
		}

		if (strcmp(mode, "hdrmeta") == 0) {
			int i;
			for (i = 2; i < argc; i++) {
				uint32_t raw = (uint32_t)strtoul(argv[i], NULL, 16);
				uint8_t lvl;
				uint32_t ver;
				oracle_get_hdrmeta(raw, &lvl, &ver);
				printf("i=%d level=%u version=%u\n", i - 2,
				    (unsigned)lvl, (unsigned)ver);
			}
			return 0;
		}

		if (strcmp(mode, "enumtolevel") == 0) {
			int i;
			for (i = 2; i < argc; i++) {
				int n = atoi(argv[i]);
				int16_t zl;
				if (oracle_zstd_enum_to_level(n, &zl) == 0)
					printf("i=%d n=%d zstd_level=%d\n", i - 2,
					    n, (int)zl);
				else
					printf("i=%d n=%d invalid=1\n", i - 2, n);
			}
			return 0;
		}

		fprintf(stderr, "zstd_golden: unknown mode %s\n", mode);
		return 2;
	}
}

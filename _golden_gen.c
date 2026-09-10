/* Parity oracle: mirror the exact blkptr_t layout from include/sys/spa.h
 * (lines 375-383) without pulling the full header chain, and emit golden
 * bytes + a fletcher4 digest. The struct below is field-for-field identical
 * to the C definition (dva_t = uint64_t[2], zio_cksum_t = uint64_t[4]). */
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

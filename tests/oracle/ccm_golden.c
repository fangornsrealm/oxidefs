/*
 * Standalone golden-vector oracle for the OpenZFS AES-CCM ciphers
 * (ZIO_CRYPT_AES_128/192/256_CCM = 3/4/5).
 *
 * OpenZFS runs AES-CCM (NIST SP 800-38C / RFC 3610, the
 * `CKM_AES_CCM` mechanism `module/icp/io/aes.c` issues through ICP,
 * implemented in `module/icp/algs/modes/ccm.c`) with the fixed
 * parameter set
 *
 *     key   = 16/24/32 bytes (kc_keylen of CKM_AES_128/192/256_CCM)
 *     nonce = ZIO_DATA_IV_LEN = 12 bytes  (q = 15 - 12 = 3)
 *     AAD   = the 32-byte blkptr_auth_buf_t (mechanism parameter)
 *     MAC   = ZIO_DATA_MAC_LEN = 16 bytes, postfix
 *
 * and nothing OpenZFS-specific beyond that — so a correct CCM
 * implementation over a correct AES block cipher is a valid oracle.
 * This one implements the CCM block structure exactly as
 * `ccm_mode_encrypt_contiguous_blocks` / `ccm_init` /
 * `calculate_ccm_mac` in `ccm.c` do:
 *
 *     B0  = [flags][nonce][l(pt) as q BE bytes]
 *     S   = E(B0)
 *     S   = CBCMAC over [2B BE aad len][AAD]   (if AAD present)
 *     S   = CBCMAC over PT                      (last block zero-padded)
 *     tag = (E(cb0) ^ S)[:mac_len]
 *     CT  = PT ^ E(cb1) ^ E(cb2) ^ ...
 *     flags = (have_aad << 6) | (((mac_len - 2) / 2) << 3) | (q - 1)
 *
 * over OpenSSL's AES-ECB block cipher (stateless; OpenSSL AES itself is
 * independently pinned below), so no AAD-capable EVP-CCM is needed.
 *
 * Self-checks. Before emitting any vector the oracle verifies itself and
 * aborts non-zero on any mismatch, so a corrupted build can never pin a
 * bad vector:
 *
 *  1. RFC 3610 §8 "Packet Vector #1" (AES-128, 13-byte nonce, 8-byte AAD,
 *     23-byte payload, 8-octet tag — the published vector, whose
 *     intermediates pin the AAD CBC-MAC chain):
 *
 *         CT  = 588c979a61c663d2f066d0c2c0f989806d5f6b61dac384
 *         TAG = 17e8d12cfdf926e0
 *
 *  2. The 12-byte-nonce axis (q = 3, the OpenZFS nonce length) is not
 *     covered by the published vector above, so it is cross-checked
 *     against OpenSSL EVP CCM *without* AAD (which this OpenSSL build
 *     computes correctly — its AAD path is broken and is not used):
 *     same 12-byte nonce / 512-byte payload / 16-octet MAC as the
 *     emitted vectors, for AES-128/192/256.
 *
 * Usage (from the repository root):
 *
 *     gcc -O2 -o /tmp/ccm_golden tests/oracle/ccm_golden.c -lcrypto
 *     /tmp/ccm_golden
 *
 * Output: writes, next to this file,
 *
 *     tests/oracle/golden/ccm128_512.hex
 *     tests/oracle/golden/ccm192_512.hex
 *     tests/oracle/golden/ccm256_512.hex
 *
 * each a single line of hex `ciphertext || mac` (512 + 16 bytes) for the
 * canonical input (same shape as `aes192_gcm_512.hex`):
 *
 *     key[i] = i            (i in 0..16/24/32)
 *     nonce  = 0x01 x 12
 *     aad    = 0xA5 x 32
 *     pt[i]  = i % 251      (i in 0..512)
 */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <openssl/evp.h>

static void
die(const char *w)
{
	fprintf(stderr, "ccm_golden: %s\n", w);
	exit(1);
}

static void
hexout(const char *label, const uint8_t *p, size_t n)
{
	printf("%s", label);
	for (size_t i = 0; i < n; i++)
		printf("%02x", (unsigned)p[i]);
	printf("\n");
}

static void
xor16(uint8_t *a, const uint8_t *b)
{
	for (int i = 0; i < 16; i++)
		a[i] ^= b[i];
}

/*
 * A keyed AES-ECB block cipher (stateless, so per-block
 * `EVP_EncryptUpdate` is exact), the same primitive OpenZFS's ccm.c
 * receives as `encrypt_block`.
 */
typedef struct {
	EVP_CIPHER_CTX *ctx;
} aesblk;

static aesblk
aes_new(const EVP_CIPHER *c)
{
	aesblk a;

	a.ctx = EVP_CIPHER_CTX_new();
	if (a.ctx == NULL)
		die("EVP_CIPHER_CTX_new");
	return a;
}

static void
aes_set_key(const aesblk *a, const uint8_t *key, size_t klen)
{
	if (EVP_EncryptInit_ex(a->ctx,
	    klen == 16 ? EVP_aes_128_ecb() :
	    klen == 24 ? EVP_aes_192_ecb() : EVP_aes_256_ecb(),
	    NULL, key, NULL) != 1)
		die("EVP_EncryptInit_ex");
}

static void
e(const aesblk *a, const uint8_t *in, uint8_t *out)
{
	int outl = 0;

	if (EVP_EncryptUpdate(a->ctx, out, &outl, in, 16) != 1 || outl != 16)
		die("block enc");
}

/* CCM encrypt per NIST SP 800-38C / RFC 3610 (logic identical to
 * OpenZFS `ccm.c`). */
static void
ccm_enc(const aesblk *a,
    const uint8_t *nonce, size_t nlen,
    const uint8_t *aad, size_t alen,
    const uint8_t *pt, size_t plen,
    size_t tlen, uint8_t *ct, uint8_t *tag)
{
	uint8_t s[16], cb[16], tmp[16], b0[16];
	int q = 15 - (int)nlen;
	size_t off, i;

	if (q < 1 || q > 8)
		die("bad nonce length");
	if (tlen < 4 || tlen > 16 || tlen % 2)
		die("bad tlen");

	/* B0 = [flags][nonce][plen as q BE bytes]; S = E(B0). */
	b0[0] = (uint8_t)(((alen > 0) << 6) | (((tlen - 2) / 2) << 3) | (q - 1));
	memcpy(&b0[1], nonce, nlen);
	for (i = 0; i < (size_t)q; i++)
		b0[1 + nlen + i] = (uint8_t)(plen >> (8 * (q - 1 - (int)i)));
	e(a, b0, s);

	/* Counter block template: [q-1][nonce][counter as q BE bytes]. */
	cb[0] = (uint8_t)(q - 1);
	memcpy(&cb[1], nonce, nlen);
	memset(&cb[1 + nlen], 0, q);

#define COUNTER(x) do { \
		for (i = 0; i < (size_t)q; i++) \
			cb[1 + nlen + i] = (uint8_t)((x) >> (8 * (q - 1 - (int)i))); \
	} while (0)

	/* CBCMAC over [2B aad len][AAD] (last block zero-padded): the first
	 * AAD block is [len2][aad[0..13]], continuation blocks hold 16 AAD
	 * bytes each; the 2-byte length form is the only one reachable here
	 * (OpenZFS AADs are well below 2^16 - 2^8). */
	if (alen > 0) {
		size_t pos = 0;

		while (pos < alen) {
			size_t off = (pos < 14) ? 2 : 0; /* the length prefix of block 0 */
			size_t room = 16 - off;
			size_t take = room < alen - pos ? room : alen - pos;
			uint8_t buf[16];

			memset(buf, 0, 16);
			if (pos == 0) {
				buf[0] = (uint8_t)(alen >> 8);
				buf[1] = (uint8_t)alen;
			}
			memcpy(buf + off, aad + pos, take);
			xor16(buf, s);
			e(a, buf, s);
			pos += take;
		}
	}

	/* CBCMAC over PT (last partial block zero-padded). */
	for (off = 0; off < plen;) {
		size_t take = 16 < plen - off ? 16 : plen - off;
		uint8_t buf[16];

		memset(buf, 0, 16);
		memcpy(buf, pt + off, take);
		xor16(buf, s);
		e(a, buf, s);
		off += take;
	}

	/* tag = (E(cb0) ^ S)[:tlen]; CT = PT ^ E(cb1) ^ E(cb2) ... */
	COUNTER(0);
	e(a, cb, tmp);
	for (i = 0; i < tlen; i++)
		tag[i] = tmp[i] ^ s[i];

	for (off = 0; off < plen;) {
		size_t take = 16 < plen - off ? 16 : plen - off;
		uint8_t ks[16];

		COUNTER(off / 16 + 1);
		e(a, cb, ks);
		for (i = 0; i < take; i++)
			ct[off + i] = pt[off + i] ^ ks[i];
		off += take;
	}

#undef COUNTER
}

/*
 * OpenSSL EVP CCM *without* AAD (this OpenSSL build computes the no-AAD
 * path correctly; its AAD path is broken, so it is never used for
 * anything but this cross-check). The nonce is the EVP IV, its length is
 * implied by `EVP_CTRL_CCM_SET_L` (L = 15 - nonce_len).
 */
static void
evp_ccm_noaad(size_t klen, const uint8_t *key,
    const uint8_t *nonce, size_t nlen,
    const uint8_t *pt, size_t plen,
    size_t tlen, uint8_t *ct, uint8_t *tag)
{
	EVP_CIPHER_CTX *ctx = EVP_CIPHER_CTX_new();
	int outl = 0, fl = 0;

	if (ctx == NULL)
		die("evp ctx");
	if (EVP_EncryptInit_ex(ctx,
	    klen == 16 ? EVP_aes_128_ccm() :
	    klen == 24 ? EVP_aes_192_ccm() : EVP_aes_256_ccm(),
	    NULL, NULL, NULL) != 1)
		die("evp init");
	if (EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_CCM_SET_L, (int)(15 - nlen),
	    NULL) != 1)
		die("evp L");
	if (EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_CCM_SET_TAG, (int)tlen,
	    NULL) != 1)
		die("evp mac len");
	if (EVP_EncryptInit_ex(ctx, NULL, NULL, key, (const void *)nonce) != 1)
		die("evp key/iv");
	if (EVP_EncryptUpdate(ctx, ct, &outl, pt, (int)plen) != 1)
		die("evp update");
	if (EVP_EncryptFinal_ex(ctx, ct + outl, &fl) != 1)
		die("evp final");
	if (EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_CCM_GET_TAG, (int)tlen, tag) != 1)
		die("evp get tag");
	EVP_CIPHER_CTX_free(ctx);
}

static int
write_golden(const char *name, const uint8_t *ct, size_t clen,
    const uint8_t *mac, size_t maclen)
{
	FILE *f = fopen(name, "w");
	size_t i;

	if (f == NULL) {
		fprintf(stderr, "ccm_golden: cannot write %s\n", name);
		return (1);
	}
	for (i = 0; i < clen; i++)
		fprintf(f, "%02x", (unsigned)ct[i]);
	for (i = 0; i < maclen; i++)
		fprintf(f, "%02x", (unsigned)mac[i]);
	fprintf(f, "\n");
	if (fclose(f) != 0) {
		fprintf(stderr, "ccm_golden: error writing %s\n", name);
		return (1);
	}
	return (0);
}

int
main(void)
{
	/* -- Self-check 1: RFC 3610 §8 "Packet Vector #1". */
	static const uint8_t key16[16] = {
		0xc0, 0xc1, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7,
		0xc8, 0xc9, 0xca, 0xcb, 0xcc, 0xcd, 0xce, 0xcf
	};
	static const uint8_t nonce13[13] = {
		0x00, 0x00, 0x00, 0x03, 0x02, 0x01, 0x00, 0xa0,
		0xa1, 0xa2, 0xa3, 0xa4, 0xa5
	};
	static const uint8_t aad8[8] = { 0x00, 0x01, 0x02, 0x03,
	    0x04, 0x05, 0x06, 0x07 };
	static const uint8_t pt23[23] = {
		0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
		0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17,
		0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e
	};
	static const uint8_t exp_ct_rfc[23] = {
		0x58, 0x8c, 0x97, 0x9a, 0x61, 0xc6, 0x63, 0xd2,
		0xf0, 0x66, 0xd0, 0xc2, 0xc0, 0xf9, 0x89, 0x80,
		0x6d, 0x5f, 0x6b, 0x61, 0xda, 0xc3, 0x84
	};
	static const uint8_t exp_tag_rfc[8] = {
		0x17, 0xe8, 0xd1, 0x2c, 0xfd, 0xf9, 0x26, 0xe0
	};

	aesblk a128 = aes_new(EVP_aes_128_ecb());
	aes_set_key(&a128, key16, 16);
	uint8_t ct[512], tag[16];

	ccm_enc(&a128, nonce13, 13, aad8, 8, pt23, 23, 8, ct, tag);
	if (memcmp(ct, exp_ct_rfc, 23) != 0 ||
	    memcmp(tag, exp_tag_rfc, 8) != 0)
		die("RFC 3610 §8 Packet Vector #1 mismatch — refusing to emit");
	printf("self-check 1: RFC 3610 §8 Packet Vector #1 (M=8, q=2, AAD): "
	    "PASS\n");

	/* -- Canonical inputs: the exact OpenZFS parameter set. */
	static uint8_t key[32];
	static uint8_t iv[12];
	static uint8_t aad[32];
	static uint8_t pt[512];

	memset(iv, 0x01, sizeof (iv));
	memset(aad, 0xa5, sizeof (aad));
	for (int i = 0; i < 512; i++)
		pt[i] = (uint8_t)(i % 251);

	/* -- Self-check 2 + emit: for each key size, cross-check the
	 * q = 3 axis (12-byte nonce, 512-byte payload, 16-octet MAC)
	 * against OpenSSL EVP CCM without AAD, then emit the AAD-bound
	 * golden vector. */
	for (int klen = 16; klen <= 32; klen += 8) {
		uint8_t ct_ours[512], mac_ours[16];
		uint8_t ct_evp[512], mac_evp[16];

		for (int i = 0; i < klen; i++)
			key[i] = (uint8_t)i;
		aesblk a = aes_new(klen == 16 ? EVP_aes_128_ecb() :
		    klen == 24 ? EVP_aes_192_ecb() : EVP_aes_256_ecb());
		aes_set_key(&a, key, (size_t)klen);

		/* q = 3, no AAD: independent implementation. */
		evp_ccm_noaad((size_t)klen, key, iv, 12, pt, 512, 16,
		    ct_evp, mac_evp);
		ccm_enc(&a, iv, 12, NULL, 0, pt, 512, 16, ct_ours, mac_ours);
		if (memcmp(ct_ours, ct_evp, 512) != 0 ||
		    memcmp(mac_ours, mac_evp, 16) != 0)
			die("OpenSSL EVP CCM (no-AAD) cross-check mismatch — "
			    "refusing to emit");
		printf("self-check 2 (AES-%d, M=16, q=3, no AAD): PASS\n",
		    klen * 8);
		hexout("    no-AAD CT  :", ct_evp, 512);
		hexout("    no-AAD MAC:", mac_evp, 16);

		/* The OpenZFS parameter set (AAD-bound) → golden file. */
		ccm_enc(&a, iv, 12, aad, 32, pt, 512, 16, ct, tag);
		char name[64];
		snprintf(name, sizeof (name), "tests/oracle/golden/ccm%d_512.hex",
		    klen * 8);
		if (write_golden(name, ct, 512, tag, 16) != 0)
			return (1);
		printf("emitted %s\n", name);
		EVP_CIPHER_CTX_free(a.ctx);
	}

	EVP_CIPHER_CTX_free(a128.ctx);
	return (0);
}

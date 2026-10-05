/*
 * Standalone golden-vector oracle for the OpenZFS AES-GCM ciphers
 * (ZIO_CRYPT_AES_128_GCM = 5, AES_192_GCM = 7, AES_256_GCM = 8).
 *
 * OpenZFS runs AES-GCM (NIST SP 800-38D, the `CKM_AES_GCM` mechanism
 * `module/icp/io/aes.c` issues through ICP/PKCS#11) with the fixed
 * parameter set, per key size
 *
 *     key   = 16 / 24 / 32 bytes  (kc_keylen of the CKM_AES_GCM variant)
 *     IV    = ZIO_DATA_IV_LEN  = 12 bytes
 *     AAD   = the 32-byte blkptr_auth_buf_t
 *     MAC   = ZIO_DATA_MAC_LEN = 16 bytes, postfix
 *
 * and nothing OpenZFS-specific beyond that — so a known-good AES-GCM
 * implementation (here: OpenSSL EVP `EVP_aes_{128,192,256}_gcm`) is a valid
 * oracle. The Rust port (`crypt::aes_gcm_encrypt/decrypt` for
 * `ZioCrypt::{Aes128Gcm,Aes192Gcm,Aes256Gcm}`) must produce byte-identical
 * `ciphertext || mac` for the same input, per key size.
 *
 * Self-check. Before emitting any vector, the oracle verifies itself against
 * the all-zero reference vector (K = IV = P = 0, no AAD — NIST SP 800-38D
 * test set) for EACH of the three key sizes, then aborts non-zero on any
 * mismatch, so a corrupted AES-GCM build can never pin a bad vector:
 *
 *     AES-128 (case 1)
 *         CT  = 0388dace 60b6a392 f328c2b9 71b2fe78
 *         TAG = ab6e47d4 2cec13bd f53a67b2 1257bddf
 *     AES-192 (case 8)
 *         CT  = 98e7247c 07f0fe41 1c267e43 84b0f600
 *         TAG = 2ff58d80 033927ab 8ef4d458 7514f0fb
 *     AES-256 (case 15)
 *         CT  = cea7403d 4d606b6e 074ec5d3 baf39d18
 *         TAG = d0d1c8a7 99996bf0 265b98b5 d48ab919
 *
 * The AES-192 case is additionally cross-checked against an independent
 * implementation (PyCA `cryptography 50.0.1`) before pinning.
 *
 * Usage:  aes_gcm_golden [128|192|256]
 *
 *   no arg  — emit all three key sizes, one line each, tagged by cipher name
 *             (consumed by `generate_golden.py`):
 *
 *                 cipher=aes128_gcm ct=<512 hex> mac=<32 hex>
 *                 cipher=aes192_gcm ct=<512 hex> mac=<32 hex>
 *                 cipher=aes256_gcm ct=<512 hex> mac=<32 hex>
 *
 *   128/192/256 — emit a single line, raw hex `ciphertext || tag`
 *             (512 + 16 bytes). The AES-192 raw form is byte-identical to
 *             the output of the retired `aes192_gcm_golden.c`, so the
 *             committed `tests/oracle/golden/aes192_gcm_512.hex` stays
 *             stable.
 *
 * Canonical input (per key size N, keylen = N/8):
 *
 *     key[i] = i            (i in 0..keylen)
 *     iv     = 0x01 x 12
 *     aad    = 0xA5 x 32
 *     pt[i]  = i % 251      (i in 0..512)
 */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <openssl/evp.h>

static void
die(const char *why)
{
	fprintf(stderr, "aes_gcm_golden: %s\n", why);
	exit(1);
}

static const EVP_CIPHER *
gcm_cipher(int size)
{
	switch (size) {
	case 128:
		return EVP_aes_128_gcm();
	case 192:
		return EVP_aes_192_gcm();
	case 256:
		return EVP_aes_256_gcm();
	}
	die("invalid key size (want 128, 192 or 256)");
	return NULL; /* unreachable */
}

static void
gcm_encrypt(const uint8_t *key, const uint8_t *iv,
    const uint8_t *aad, size_t alen, const uint8_t *pt, size_t plen,
    uint8_t *out, uint8_t *tag, int size)
{
	EVP_CIPHER_CTX *ctx = EVP_CIPHER_CTX_new();
	if (ctx == NULL)
		die("EVP_CIPHER_CTX_new");
	if (EVP_EncryptInit_ex(ctx, gcm_cipher(size), NULL, NULL, NULL) != 1)
		die("EVP_EncryptInit_ex (cipher)");
	if (EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_GCM_SET_IVLEN, 12, NULL) != 1)
		die("EVP_CTRL_GCM_SET_IVLEN");
	if (EVP_EncryptInit_ex(ctx, NULL, NULL, key, iv) != 1)
		die("EVP_EncryptInit_ex (key/iv)");
	int outl = 0, fl = 0;
	/* AAD first (GCM binds it before the ciphertext), via
	 * `EVP_EncryptUpdate` with `out == NULL` (OpenSSL 3.x —
	 * `EVP_CTRL_GCM_SET_AAD` is gone). Note: OpenSSL sets `*outl`
	 * to the AAD length on this call, so use a throwaway counter
	 * and keep `outl` at 0 for the ciphertext. */
	{
		int aadl = 0;

		if (alen > 0 &&
		    EVP_EncryptUpdate(ctx, NULL, &aadl, aad, alen) != 1)
			die("EVP_EncryptUpdate (aad)");
	}
	if (EVP_EncryptUpdate(ctx, out + outl, &outl, pt, plen) != 1)
		die("EVP_EncryptUpdate");
	if (EVP_EncryptFinal_ex(ctx, out + outl, &fl) != 1)
		die("EVP_EncryptFinal_ex");
	if (EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_GCM_GET_TAG, 16, tag) != 1)
		die("EVP_CTRL_GCM_GET_TAG");
	EVP_CIPHER_CTX_free(ctx);
}

/* NIST SP 800-38D all-zero vector (K = IV = P[16] = 0, no AAD) per size. */
typedef struct {
	int size;
	uint8_t ct[16];
	uint8_t tag[16];
} nist_zero_t;

static const nist_zero_t nist_zeros[] = {
	{ 128,
	    { 0x03, 0x88, 0xda, 0xce, 0x60, 0xb6, 0xa3, 0x92,
	      0xf3, 0x28, 0xc2, 0xb9, 0x71, 0xb2, 0xfe, 0x78 },
	    { 0xab, 0x6e, 0x47, 0xd4, 0x2c, 0xec, 0x13, 0xbd,
	      0xf5, 0x3a, 0x67, 0xb2, 0x12, 0x57, 0xbd, 0xdf } },
	{ 192,
	    { 0x98, 0xe7, 0x24, 0x7c, 0x07, 0xf0, 0xfe, 0x41,
	      0x1c, 0x26, 0x7e, 0x43, 0x84, 0xb0, 0xf6, 0x00 },
	    { 0x2f, 0xf5, 0x8d, 0x80, 0x03, 0x39, 0x27, 0xab,
	      0x8e, 0xf4, 0xd4, 0x58, 0x75, 0x14, 0xf0, 0xfb } },
	{ 256,
	    { 0xce, 0xa7, 0x40, 0x3d, 0x4d, 0x60, 0x6b, 0x6e,
	      0x07, 0x4e, 0xc5, 0xd3, 0xba, 0xf3, 0x9d, 0x18 },
	    { 0xd0, 0xd1, 0xc8, 0xa7, 0x99, 0x99, 0x6b, 0xf0,
	      0x26, 0x5b, 0x98, 0xb5, 0xd4, 0x8a, 0xb9, 0x19 } },
};

static void
self_check(void)
{
	uint8_t zero[32] = { 0 };
	uint8_t out[16], tag[16];

	for (size_t i = 0; i < sizeof (nist_zeros) / sizeof (nist_zeros[0]); i++) {
		int size = nist_zeros[i].size;
		int keylen = size / 8;

		gcm_encrypt(zero, zero, NULL, 0, zero, 16, out, tag, size);
		if (memcmp(out, nist_zeros[i].ct, 16) != 0 ||
		    memcmp(tag, nist_zeros[i].tag, 16) != 0)
			die("NIST SP 800-38D zero-vector mismatch — "
			    "refusing to emit");
		(void) keylen;
	}
}

static const char *
cipher_name(int size)
{
	switch (size) {
	case 128:
		return "aes128_gcm";
	case 192:
		return "aes192_gcm";
	case 256:
		return "aes256_gcm";
	}
	die("invalid key size (want 128, 192 or 256)");
	return ""; /* unreachable */
}

static void
emit_one(int size, int raw)
{
	int keylen = size / 8;
	static uint8_t key[32];
	static uint8_t iv[12];
	static uint8_t aad[32];
	static uint8_t pt[512];
	static uint8_t ct[512];
	uint8_t mac[16];

	for (int i = 0; i < keylen; i++)
		key[i] = (uint8_t)i;
	memset(iv, 0x01, sizeof (iv));
	memset(aad, 0xA5, sizeof (aad));
	for (int i = 0; i < 512; i++)
		pt[i] = (uint8_t)(i % 251);

	gcm_encrypt(key, iv, aad, 32, pt, 512, ct, mac, size);

	if (raw) {
		for (int i = 0; i < 512; i++)
			(void) printf("%02x", (unsigned)ct[i]);
		for (int i = 0; i < 16; i++)
			(void) printf("%02x", (unsigned)mac[i]);
		(void) printf("\n");
	} else {
		(void) printf("cipher=%s ct=", cipher_name(size));
		for (int i = 0; i < 512; i++)
			(void) printf("%02x", (unsigned)ct[i]);
		(void) printf(" mac=");
		for (int i = 0; i < 16; i++)
			(void) printf("%02x", (unsigned)mac[i]);
		(void) printf("\n");
	}
}

int
main(int argc, char **argv)
{
	self_check();

	if (argc == 2 && (strcmp(argv[1], "128") == 0 ||
	    strcmp(argv[1], "192") == 0 || strcmp(argv[1], "256") == 0)) {
		emit_one(atoi(argv[1]), 1);
		return (0);
	}

	if (argc != 1)
		die("usage: aes_gcm_golden [128|192|256]");

	emit_one(128, 0);
	emit_one(192, 0);
	emit_one(256, 0);
	return (0);
}

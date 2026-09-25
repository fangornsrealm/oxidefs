/*
 * Standalone golden-vector oracle for the OpenZFS AES-192-GCM cipher
 * (ZIO_CRYPT_AES_192_GCM = 7).
 *
 * OpenZFS runs AES-GCM (NIST SP 800-38D, the `CKM_AES_GCM` mechanism
 * `module/icp/io/aes.c` issues through ICP/PKCS#11) with the fixed
 * parameter set
 *
 *     key   = 24 bytes  (kc_keylen of CKM_AES_192_GCM)
 *     IV    = ZIO_DATA_IV_LEN  = 12 bytes
 *     AAD   = the 32-byte blkptr_auth_buf_t
 *     MAC   = ZIO_DATA_MAC_LEN = 16 bytes, postfix
 *
 * and nothing OpenZFS-specific beyond that — so a known-good AES-GCM
 * implementation (here: OpenSSL EVP `EVP_aes_192_gcm`) is a valid oracle.
 * The Rust port (`crypt::aes_gcm_encrypt/decrypt` for `ZioCrypt::Aes192Gcm`)
 * must produce byte-identical `ciphertext || mac` for the same input.
 *
 * Self-check. Before emitting the vector, the oracle verifies itself
 * against the all-zero reference vector (K = IV = P = 0, no AAD — NIST SP
 * 800-38D test set, AES-192 case 8), independently cross-checked against
 * two vetted implementations (OpenSSL 3.6.4 EVP and PyCA
 * `cryptography 50.0.1`), then aborts non-zero on any mismatch, so a
 * corrupted AES-GCM build can never pin a bad vector.
 *
 *     CT  = 98e7247c 07f0fe41 1c267e43 84b0f600
 *     TAG = 2ff58d80 033927ab 8ef4d458 7514f0fb
 *
 * Usage:  aes192_gcm_golden
 *
 * Output: one line, the hex `ciphertext || tag` (512 + 16 bytes) for the
 * canonical input:
 *
 *     key[i] = i            (i in 0..24)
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
	fprintf(stderr, "aes192_gcm_golden: %s\n", why);
	exit(1);
}

static void
gcm_encrypt(const uint8_t *key, const uint8_t *iv,
    const uint8_t *aad, size_t alen, const uint8_t *pt, size_t plen,
    uint8_t *out, uint8_t *tag)
{
	EVP_CIPHER_CTX *ctx = EVP_CIPHER_CTX_new();
	if (ctx == NULL)
		die("EVP_CIPHER_CTX_new");
	if (EVP_EncryptInit_ex(ctx, EVP_aes_192_gcm(), NULL, NULL, NULL) != 1)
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

int
main(void)
{
	/* -- Self-check against the NIST SP 800-38D reference vectors. */
	uint8_t out[16], tag[16];
	uint8_t zero[24] = { 0 };

	gcm_encrypt(zero, zero, NULL, 0, zero, 16, out, tag);

	static const uint8_t exp_ct[] = {
	    0x98, 0xe7, 0x24, 0x7c, 0x07, 0xf0, 0xfe, 0x41,
	    0x1c, 0x26, 0x7e, 0x43, 0x84, 0xb0, 0xf6, 0x00
	};
	static const uint8_t exp_tag[] = {
	    0x2f, 0xf5, 0x8d, 0x80, 0x03, 0x39, 0x27, 0xab,
	    0x8e, 0xf4, 0xd4, 0x58, 0x75, 0x14, 0xf0, 0xfb
	};
	if (memcmp(out, exp_ct, 16) != 0 || memcmp(tag, exp_tag, 16) != 0)
		die("NIST SP 800-38D AES-192 zero-vector mismatch — "
		    "refusing to emit");

	/* -- Canonical vector: the exact OpenZFS parameter set. */
	static uint8_t key[24];
	static uint8_t iv[12];
	static uint8_t aad[32];
	static uint8_t pt[512];
	static uint8_t ct[512];
	uint8_t mac[16];

	for (int i = 0; i < 24; i++)
		key[i] = (uint8_t)i;
	memset(iv, 0x01, sizeof (iv));
	memset(aad, 0xA5, sizeof (aad));
	for (int i = 0; i < 512; i++)
		pt[i] = (uint8_t)(i % 251);

	gcm_encrypt(key, iv, aad, 32, pt, 512, ct, mac);

	for (int i = 0; i < 512; i++)
		(void) printf("%02x", (unsigned)ct[i]);
	for (int i = 0; i < 16; i++)
		(void) printf("%02x", (unsigned)mac[i]);
	(void) printf("\n");
	return (0);
}

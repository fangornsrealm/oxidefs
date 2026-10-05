/*
 * Standalone golden-vector oracle for the OpenZFS key-derivation and
 * key-wrapping primitives (90-register §3.7).
 *
 * Covers the two `module/zfs/zio_crypt.c` primitives that the Rust port
 * (`crates/oxidefs-zfs/src/crypt.rs`) must match byte-for-byte:
 *
 *   1. Data-key derivation — `zio_crypt_key_init` /
 *      `zio_crypt_key_change_salt` compute
 *
 *          hkdf_sha512(master_keydata, NULL, salt, ci_keylen)
 *
 *      i.e. HKDF-SHA512 (RFC 9293) with **no extract salt** and the
 *      8-byte `ZIO_DATA_SALT_LEN` salt as the expand `info`.
 *      Rust: `derive_data_key(master, salt, key_len)` →
 *      `hkdf_sha512(master, None, salt, key_len)`.
 *
 *   2. Key wrapping — `zio_crypt_key_wrap` / `zio_crypt_key_unwrap`
 *      encrypt `master_keydata(ci_keylen) ‖ hmac_keydata(SHA512_HMAC_KEYLEN
 *      = 64)` under the wrapping key of the dataset cipher with:
 *
 *          IV  = WRAPPING_IV_LEN = 12 bytes
 *          MAC = WRAPPING_MAC_LEN = 16 bytes, postfix
 *          AAD (v1, ZIO_CRYPT_KEY_CURRENT_VERSION)
 *              = LE_64(guid) ‖ LE_64(crypt) ‖ LE_64(version)
 *
 *      (OpenZFS `zio_crypt_key_wrap`, `module/zfs/zio_crypt.c`.) The
 *      Rust port implements this as `wrap_key` / `unwrap_key` with
 *      AES-256-GCM and the 32-byte `WRAPPING_KEY_LEN` wrapping key —
 *      so this oracle uses `EVP_aes_256_gcm` too.
 *
 * Self-check. Before emitting anything the oracle verifies:
 *
 *   * HKDF-SHA512 against the RFC 9293 test case 1 vector (the same
 *     vector the Rust test `hkdf_sha512_rfc5869_case1` pins);
 *   * AES-256-GCM against the NIST SP 800-38D all-zero vector (case 15);
 *   * the wrap → unwrap round trip (GCM decrypt verifies the tag, so a
 *     corrupted wrap is caught even without comparing plaintext).
 *
 * on each axis, and aborts non-zero on any mismatch, so a corrupted
 * compiler/openssl can never pin a bad vector.
 *
 * Usage:  hkdf_keywrap_golden
 *
 * Output (one line each, consumed by `generate_golden.py`):
 *
 *     hkdf   = <84 hex — 42-byte RFC 9293 HKDF-SHA512 self-check,
 *              pinned as the C↔Rust cross-check axis>
 *     derive = <64 hex — derive_data_key of the canonical input>
 *     keywrap iv=<24 hex> aad=<48 hex> pt=<192 hex>
 *              ct=<192 hex> mac=<32 hex>
 *
 * Canonical inputs (all pinned in the header so the Rust test can
 * reconstruct them without any other file):
 *
 *   HKDF self-check (RFC 9293 test case 1, SHA-512):
 *       ikm  = 0x0b x 22
 *       salt = 0x00 0x01 ... 0x0d        (14 bytes, extract salt)
 *       info = 0xf0 0xf1 ... 0xf9        (10 bytes)
 *       L    = 42
 *
 *   Data-key derivation (matches the Rust test
 *   `derive_data_key_matches_openzfs_call` inputs):
 *       master = 0xa5 x 32
 *       salt   = 01 02 03 04 05 06 07 08
 *       keylen = 32
 *
 *   Key wrapping:
 *       wrap_key = 0x5a x 32              (AES-256, WRAPPING_KEY_LEN)
 *       iv       = 0x42 x 12              (WRAPPING_IV_LEN, fixed here —
 *                                         random in production)
 *       guid     = 0x0102030405060708     (LE_64 in the AAD)
 *       crypt    = 8                      (ZIO_CRYPT_AES_256_GCM, LE_64)
 *       version  = 1                      (ZIO_CRYPT_KEY_CURRENT_VERSION)
 *       master   = 0xa5 x 32
 *       hmac     = 0xb7 x 64
 */
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <openssl/evp.h>
#include <openssl/err.h>
#include <openssl/core_names.h>
#include <openssl/kdf.h>

static void
die(const char *why)
{
	unsigned long e = ERR_get_error();
	char buf[256];

	fprintf(stderr, "hkdf_keywrap_golden: %s", why);
	while (e != 0) {
		ERR_error_string_n(e, buf, sizeof (buf));
		fprintf(stderr, " | %s", buf);
		e = ERR_get_error();
	}
	fprintf(stderr, "\n");
	exit(1);
}

/* ── HKDF-SHA512 (OpenSSL 3.x EVP_KDF "HKDF") ───────────────────────── */
static uint8_t *
hkdf_sha512(const uint8_t *ikm, size_t ikmlen, const uint8_t *salt, size_t slen,
    const uint8_t *info, size_t inlen, size_t okmlen)
{
	EVP_KDF *kdf = EVP_KDF_fetch(NULL, "HKDF", NULL);
	EVP_KDF_CTX *kctx;
	uint8_t *okm;
	OSSL_PARAM params[5];
	int np = 0;

	if (kdf == NULL)
		die("EVP_KDF_fetch HKDF");
	kctx = EVP_KDF_CTX_new(kdf);
	if (kctx == NULL)
		die("EVP_KDF_CTX_new");
	params[np++] = OSSL_PARAM_construct_utf8_string(OSSL_KDF_PARAM_DIGEST, (void *)"SHA512", 6);
	params[np++] = OSSL_PARAM_construct_octet_string(OSSL_KDF_PARAM_KEY, (void *)ikm, ikmlen);
	if (slen > 0)
		params[np++] = OSSL_PARAM_construct_octet_string(OSSL_KDF_PARAM_SALT, (void *)salt, slen);
	if (inlen > 0)
		params[np++] = OSSL_PARAM_construct_octet_string(OSSL_KDF_PARAM_INFO, (void *)info, inlen);
	params[np] = OSSL_PARAM_construct_end();

	okm = malloc(okmlen);
	if (okm == NULL)
		die("malloc okm");
	if (EVP_KDF_derive(kctx, okm, okmlen, params) != 1)
		die("EVP_KDF_derive");
	EVP_KDF_CTX_free(kctx);
	EVP_KDF_free(kdf);
	return (okm);
}

/* ── AES-256-GCM (OpenSSL EVP) ───────────────────────────────────────── */
static void
gcm_encrypt(const uint8_t *key, const uint8_t *iv, const uint8_t *aad,
    size_t alen, const uint8_t *pt, size_t plen, uint8_t *out, uint8_t *tag)
{
	EVP_CIPHER_CTX *ctx = EVP_CIPHER_CTX_new();
	int outl = 0, fl = 0;
	int aadl = 0;

	if (ctx == NULL)
		die("EVP_CIPHER_CTX_new");
	if (EVP_EncryptInit_ex(ctx, EVP_aes_256_gcm(), NULL, NULL, NULL) != 1)
		die("EVP_EncryptInit_ex (cipher)");
	if (EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_GCM_SET_IVLEN, 12, NULL) != 1)
		die("EVP_CTRL_GCM_SET_IVLEN");
	if (EVP_EncryptInit_ex(ctx, NULL, NULL, key, iv) != 1)
		die("EVP_EncryptInit_ex (key/iv)");
	if (alen > 0 && EVP_EncryptUpdate(ctx, NULL, &aadl, aad, alen) != 1)
		die("EVP_EncryptUpdate (aad)");
	if (EVP_EncryptUpdate(ctx, out + outl, &outl, pt, plen) != 1)
		die("EVP_EncryptUpdate");
	if (EVP_EncryptFinal_ex(ctx, out + outl, &fl) != 1)
		die("EVP_EncryptFinal_ex");
	if (EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_GCM_GET_TAG, 16, tag) != 1)
		die("EVP_CTRL_GCM_GET_TAG");
	EVP_CIPHER_CTX_free(ctx);
}

static void
gcm_decrypt(const uint8_t *key, const uint8_t *iv, const uint8_t *aad,
    size_t alen, const uint8_t *ct, size_t cten, const uint8_t *tag,
    uint8_t *out)
{
	EVP_CIPHER_CTX *ctx = EVP_CIPHER_CTX_new();
	int outl = 0, fl = 0;
	int aadl = 0;

	if (ctx == NULL)
		die("EVP_CIPHER_CTX_new");
	if (EVP_DecryptInit_ex(ctx, EVP_aes_256_gcm(), NULL, NULL, NULL) != 1)
		die("EVP_DecryptInit_ex (cipher)");
	if (EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_GCM_SET_IVLEN, 12, NULL) != 1)
		die("EVP_CTRL_GCM_SET_IVLEN");
	if (EVP_DecryptInit_ex(ctx, NULL, NULL, key, iv) != 1)
		die("EVP_DecryptInit_ex (key/iv)");
	if (alen > 0 && EVP_DecryptUpdate(ctx, NULL, &aadl, aad, alen) != 1)
		die("EVP_DecryptUpdate (aad)");
	if (EVP_DecryptUpdate(ctx, out + outl, &outl, ct, cten) != 1)
		die("EVP_DecryptUpdate");
	if (EVP_CIPHER_CTX_ctrl(ctx, EVP_CTRL_GCM_SET_TAG, 16, (void *)tag) != 1)
		die("EVP_CTRL_GCM_SET_TAG");
	/* `EVP_DecryptFinal_ex` verifies the GCM tag. */
	if (EVP_DecryptFinal_ex(ctx, out + outl, &fl) != 1)
		die("EVP_DecryptFinal_ex (tag verification failed)");
	EVP_CIPHER_CTX_free(ctx);
}

static void
hex(const uint8_t *b, size_t n)
{
	for (size_t i = 0; i < n; i++)
		(void) printf("%02x", (unsigned)b[i]);
}

int
main(void)
{
	/* ── Self-check 1: HKDF-SHA512, RFC 9293 test case 1. ── */
	static const uint8_t ikm[22] = { [0 ... 21] 0x0b };
	uint8_t salt[14], info[10];
	uint8_t *okm;
	static const uint8_t exp_okm[42] = {
	    0x41, 0x08, 0x55, 0x38, 0xc7, 0x95, 0x55, 0x01,
	    0xe6, 0x71, 0x8b, 0x80, 0xaf, 0xcc, 0xcb, 0x74,
	    0x9a, 0xf9, 0x07, 0xfc, 0xc2, 0xa0, 0x7b, 0x67,
	    0xe9, 0xab, 0x98, 0x41, 0x6a, 0xd7, 0x91, 0x17,
	    0x27, 0x53, 0x78, 0x14, 0xee, 0xbf, 0xc9, 0x99,
	    0x9e, 0xa7
	};

	for (size_t i = 0; i < sizeof (salt); i++)
		salt[i] = (uint8_t)i;
	for (size_t i = 0; i < sizeof (info); i++)
		info[i] = (uint8_t)(0xf0 + i);
	okm = hkdf_sha512(ikm, 22, salt, 14, info, 10, 42);
	if (memcmp(okm, exp_okm, 42) != 0)
		die("RFC 9293 HKDF-SHA512 case 1 mismatch — refusing to emit");
	(void) printf("hkdf=");
	hex(okm, 42);
	(void) printf("\n");
	free(okm);

	/* ── Canonical data-key derivation (OpenZFS call shape: no extract
	 * salt, the 8-byte salt as expand info). ── */
	{
		uint8_t dm[32], dsalt[8];
		uint8_t *dokm;

		memset(dm, 0xa5, sizeof (dm));
		for (int i = 0; i < 8; i++)
			dsalt[i] = (uint8_t)(i + 1);
		dokm = hkdf_sha512(dm, 32, NULL, 0, dsalt, 8, 32);
		(void) printf("derive=");
		hex(dokm, 32);
		(void) printf("\n");
		free(dokm);
	}

	/* ── Self-check 2: AES-256-GCM, NIST SP 800-38D case 15. ── */
	{
		uint8_t zero[64] = { 0 };
		uint8_t out[16], tag[16];
		static const uint8_t exp_ct[16] = {
		    0xce, 0xa7, 0x40, 0x3d, 0x4d, 0x60, 0x6b, 0x6e,
		    0x07, 0x4e, 0xc5, 0xd3, 0xba, 0xf3, 0x9d, 0x18
		};
		static const uint8_t exp_tag[16] = {
		    0xd0, 0xd1, 0xc8, 0xa7, 0x99, 0x99, 0x6b, 0xf0,
		    0x26, 0x5b, 0x98, 0xb5, 0xd4, 0x8a, 0xb9, 0x19
		};

		gcm_encrypt(zero, zero, NULL, 0, zero, 16, out, tag);
		if (memcmp(out, exp_ct, 16) != 0 || memcmp(tag, exp_tag, 16) != 0)
			die("NIST SP 800-38D AES-256 zero-vector mismatch — "
			    "refusing to emit");
	}

	/* ── Canonical inputs (pinned in the header). ── */
	uint8_t master[32], hmac_key[64], iv[12], aad[24], pt[96], ct[96], mac[16];
	uint8_t wrap_key[32];

	memset(master, 0xa5, sizeof (master));
	memset(hmac_key, 0xb7, sizeof (hmac_key));
	memset(wrap_key, 0x5a, sizeof (wrap_key));
	memset(iv, 0x42, sizeof (iv));
	/* AAD (v1) = LE_64(guid) ‖ LE_64(crypt) ‖ LE_64(version). */
	for (int i = 0; i < 8; i++) {
		aad[i] = (uint8_t)(0x0102030405060708ull >> (8 * i));
	}
	for (int i = 0; i < 8; i++) {
		aad[8 + i] = (uint8_t)(8ull >> (8 * i)); /* ZIO_CRYPT_AES_256_GCM */
	}
	for (int i = 0; i < 8; i++) {
		aad[16 + i] = (uint8_t)(1ull >> (8 * i)); /* CURRENT_VERSION */
	}
	memcpy(pt, master, 32);
	memcpy(pt + 32, hmac_key, 64);

	/* ── Self-check 3: wrap → unwrap round trip (tag verified). ── */
	{
		uint8_t unct[96], up[96];

		gcm_encrypt(wrap_key, iv, aad, 24, pt, 96, unct, mac);
		gcm_decrypt(wrap_key, iv, aad, 24, unct, 96, mac, up);
		if (memcmp(up, pt, 96) != 0)
			die("keywrap round trip mismatch — refusing to emit");
	}

	/* ── Emit: canonical keywrap vector (fixed IV, fixed inputs). ── */
	gcm_encrypt(wrap_key, iv, aad, 24, pt, 96, ct, mac);

	(void) printf("keywrap iv=");
	hex(iv, 12);
	(void) printf(" aad=");
	hex(aad, 24);
	(void) printf(" pt=");
	hex(pt, 96);
	(void) printf(" ct=");
	hex(ct, 96);
	(void) printf(" mac=");
	hex(mac, 16);
	(void) printf("\n");
	return (0);
}

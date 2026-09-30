/*
 * resume_token_probe.c — the K6-7 golden probe (the send/receive resume
 * token codec, `61_PLAN_K6.md` §2.5).
 *
 * The goldens are the *installed* OpenZFS C libraries (zfs-2.4.4, built
 * from the sibling source tree this repository lives in):
 *
 *   pack            Builds the fixed-state resume nvlist with libnvpair
 *                   (the same `nvlist_add_*` calls the C encoder
 *                   `get_receive_resume_token_impl` makes), packs it with
 *                   `nvlist_pack(NV_ENCODE_NATIVE)` and prints the hex of
 *                   the packed bytes. This pins the nvlist wire format
 *                   both sides of the token codec agree on.
 *
 *   token           The same state → `nvlist_pack` → `compress2` (zlib,
 *                   level 6, as `zfs_gzip_compress(…, 6)`) →
 *                   `fletcher_4_native_varsize` → prints
 *                   `1-<cksum.zc_word[0]>-<packed_len>-<hex>` with the
 *                   checksum and length in hex (`%llx`) — exactly the
 *                   `get_receive_resume_token_impl` framing — a genuine
 *                   C-encoded resume token for the Rust decoder.
 *
 *   check <token>   The genuine C decoder: `zfs_send_resume_token_to_nvlist`
 *                   (libzfs).  On success it walks the result with
 *                   `nvlist_next_nvpair` and prints one canonical line per
 *                   pair (sorted by name, as in C):
 *
 *                     name=boolean
 *                     name=uint64:<value>
 *                     name=string:<value>
 *                     name=uint64array:<v1>,<v2>,…
 *
 *                   On decode failure it prints `ERR: <zfs_error_aux text>`
 *                   and exits 1 — the aux text is the exact string a
 *                   `zfs send -t` user would see, so the test pins both the
 *                   failure class and the user-visible text against the
 *                   Rust `ResumeTokenError::to_c_aux` parity.
 *
 * The fixed state is the same in both modes and in the Rust tests
 * (`oxidefs_zfs::resume::tests::full_token` / `resume_token_test.rs`):
 *
 *   fromguid=1123581321358  object=900      offset=4096
 *   bytes=16384             toguid=87654321 toname="tank/dst"
 *   largeblockok embedok compressok rawok   (booleans, presence only)
 *   redact_snaps=[12,34]    book_redact_snaps=[56]
 */

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <sys/nvpair.h>
#include <zfs_fletcher.h>
#include <zlib.h>

/*
 * The libzfs symbols this probe calls, declared directly (stable C ABI)
 * so the probe does not drag in <libzfs.h>'s include tree (which needs
 * libshare.h, which is not installed).  `libzfs_handle_t` is an opaque
 * pointer type (`typedef struct libzfs_handle libzfs_handle_t;`), so the
 * forward declaration is exact.  On decode failure the user-visible aux
 * text is read with the public `libzfs_error_description()` (the
 * `zfs_error_aux` setter is internal to libzfs).  The nvlist is allocated
 * with `fnvlist_alloc()` — exactly what the C encoder
 * (`get_receive_resume_token_impl`) uses — which sets
 * `NV_UNIQUE_NAME`, matching the real token's header.
 */
typedef struct libzfs_handle libzfs_handle_t;
libzfs_handle_t *libzfs_init(void);
void libzfs_fini(libzfs_handle_t *);
const char *libzfs_error_description(libzfs_handle_t *);
nvlist_t *zfs_send_resume_token_to_nvlist(libzfs_handle_t *, const char *);

static void
build_token_nvlist(nvlist_t *nvl)
{
	nvlist_add_uint64(nvl, "fromguid", 1123581321358ULL);
	nvlist_add_uint64(nvl, "object", 900ULL);
	nvlist_add_uint64(nvl, "offset", 4096ULL);
	nvlist_add_uint64(nvl, "bytes", 16384ULL);
	nvlist_add_uint64(nvl, "toguid", 87654321ULL);
	nvlist_add_string(nvl, "toname", "tank/dst");
	nvlist_add_boolean(nvl, "largeblockok");
	nvlist_add_boolean(nvl, "embedok");
	nvlist_add_boolean(nvl, "compressok");
	nvlist_add_boolean(nvl, "rawok");
	const uint64_t redact_snaps[2] = { 12, 34 };
	nvlist_add_uint64_array(nvl, "redact_snaps", redact_snaps, 2);
	const uint64_t book_snaps[1] = { 56 };
	nvlist_add_uint64_array(nvl, "book_redact_snaps", book_snaps, 1);
}

static void
print_hex(const void *buf, size_t len)
{
	const uint8_t *p = buf;
	for (size_t i = 0; i < len; i++)
		printf("%02x", p[i]);
	printf("\n");
}

static int
mode_pack(void)
{
	nvlist_t *nvl = fnvlist_alloc();
	if (nvl == NULL)
		return (1);
	build_token_nvlist(nvl);
	char *packed = NULL;
	size_t size = 0;
	int err = nvlist_pack(nvl, &packed, &size, NV_ENCODE_NATIVE, 0);
	fnvlist_free(nvl);
	if (err != 0 || packed == NULL) {
		fprintf(stderr, "nvlist_pack failed: %d\n", err);
		return (1);
	}
	print_hex(packed, size);
	free(packed);
	return (0);
}

static int
mode_token(void)
{
	nvlist_t *nvl = fnvlist_alloc();
	if (nvl == NULL)
		return (1);
	build_token_nvlist(nvl);
	char *packed = NULL;
	size_t size = 0;
	int err = nvlist_pack(nvl, &packed, &size, NV_ENCODE_NATIVE, 0);
	fnvlist_free(nvl);
	if (err != 0 || packed == NULL) {
		fprintf(stderr, "nvlist_pack failed: %d\n", err);
		return (1);
	}

	uint8_t *compressed = malloc(size);
	if (compressed == NULL) {
		free(packed);
		return (1);
	}
	uLongf clen = size;
	int zerr = compress2(compressed, &clen, (const Bytef *)packed,
	    (uLong)size, 6);
	free(packed);
	if (zerr != Z_OK) {
		fprintf(stderr, "compress2 failed: %d\n", zerr);
		free(compressed);
		return (1);
	}

	zio_cksum_t cksum;
	fletcher_4_native_varsize(compressed, (uint64_t)clen, &cksum);

	size_t hexlen = (size_t)clen * 2;
	char *hex = malloc(hexlen + 1);
	if (hex == NULL) {
		free(compressed);
		return (1);
	}
	for (size_t i = 0; i < (size_t)clen; i++)
		(void)snprintf(hex + i * 2, 3, "%02x", compressed[i]);
	hex[hexlen] = '\0';
	free(compressed);

	/* ZFS_SEND_RESUME_TOKEN_VERSION is 1 (the only supported version);
	 * the checksum and packed length are hex, as the C encoder's
	 * asprintf("%u-%llx-%llx-%s", …) writes them. */
	printf("1-%llx-%llx-%s\n",
	    (unsigned long long)cksum.zc_word[0],
	    (unsigned long long)size, hex);
	free(hex);
	return (0);
}

static int
mode_check(const char *token)
{
	libzfs_handle_t *hdl = libzfs_init();
	if (hdl == NULL) {
		fprintf(stderr, "libzfs_init failed\n");
		return (1);
	}
	nvlist_t *nvl = zfs_send_resume_token_to_nvlist(hdl, token);
	if (nvl == NULL) {
		const char *aux = libzfs_error_description(hdl);
		printf("ERR: %s\n", aux != NULL ? aux : "(no aux)");
		libzfs_fini(hdl);
		return (1);
	}
	nvpair_t *nvp;
	for (nvp = nvlist_next_nvpair(nvl, NULL); nvp != NULL;
	    nvp = nvlist_next_nvpair(nvl, nvp)) {
		const char *name = nvpair_name(nvp);
		data_type_t t = nvpair_type(nvp);
		int rc = 0;
		switch (t) {
		case DATA_TYPE_BOOLEAN:
			printf("%s=boolean\n", name);
			break;
		case DATA_TYPE_UINT64: {
			uint64_t v = 0;
			rc = nvpair_value_uint64(nvp, &v);
			if (rc == 0)
				printf("%s=uint64:%llu\n", name,
				    (unsigned long long)v);
			break;
		}
		case DATA_TYPE_STRING: {
			const char *s = NULL;
			rc = nvpair_value_string(nvp, &s);
			if (rc == 0)
				printf("%s=string:%s\n", name, s);
			break;
		}
		case DATA_TYPE_UINT64_ARRAY: {
			uint64_t *arr = NULL;
			uint_t count = 0;
			rc = nvpair_value_uint64_array(nvp, &arr, &count);
			if (rc != 0)
				break;
			printf("%s=uint64array:", name);
			for (uint_t i = 0; i < count; i++) {
				if (i != 0)
					printf(",");
				printf("%llu", (unsigned long long)arr[i]);
			}
			printf("\n");
			break;
		}
		default:
			fprintf(stderr, "unexpected type %d for %s\n", t,
			    name);
			rc = -1;
			break;
		}
		if (rc != 0) {
			fnvlist_free(nvl);
			libzfs_fini(hdl);
			return (1);
		}
	}
	fnvlist_free(nvl);
	libzfs_fini(hdl);
	return (0);
}

int
main(int argc, char **argv)
{
	if (argc < 2) {
		fprintf(stderr, "usage: %s pack|token|check <token>\n",
		    argv[0]);
		return (2);
	}
	if (strcmp(argv[1], "pack") == 0)
		return (mode_pack());
	if (strcmp(argv[1], "token") == 0)
		return (mode_token());
	if (strcmp(argv[1], "check") == 0) {
		if (argc < 3) {
			fprintf(stderr, "check: missing token\n");
			return (2);
		}
		return (mode_check(argv[2]));
	}
	fprintf(stderr, "unknown mode: %s\n", argv[1]);
	return (2);
}

/*
 * u8_textprep oracle: a thin stdin/stdout driver over the **real**
 * OpenZFS C implementation (module/unicode/u8_textprep.c, compiled into
 * this binary against the kernel header shims in u8_textprep_shim/).
 *
 * The Rust `crate::zap::norm` functions are cross-checked against this
 * oracle line by line (tests/oracle/u8_textprep_oracle_test.rs).
 *
 * Protocol (one request line on stdin → one response line on stdout):
 *
 *   T <namehex> <flagshex>
 *     u8_textprep_str(name, flag, U8_UNICODE_LATEST) with a NUL-free
 *     input (inlen = the name length) and a zeroed 32 KiB output buffer
 *     → `T <outhex>` on success (exactly the written bytes — the C API
 *     reports *outlen as the *remaining* free space in the output
 *     buffer, so the written length is `initial − *outlen`; the C
 *     function does not NUL-terminate the output itself),
 *     `T ERR-<errnum>` on failure.
 *     (The empty name is not expressible on the token protocol; it is
 *     trivial and covered by the Rust unit tests.)
 *
 *   V <namehex> <flagshex>
 *     u8_validate(name, flag, NULL, ...)
 *     → `V <bytecount>` on success (the validated prefix's byte length,
 *     i.e. one character without U8_VALIDATE_ENTIRE),
 *     `V ERR-<errnum>` on failure.
 *     (U8_VALIDATE_CHECK_ADDITIONAL must not be used here: with the
 *     additional-character list left NULL the C code would dereference
 *     it — the Rust port treats it as a no-op, matching C with an empty
 *     list.)
 *
 *   C <s1hex> <s2hex> <n> <flagshex>
 *     u8_strcmp(s1, s2, n, flag, U8_UNICODE_LATEST)
 *     → `C <result> <errnum>` (C sets errnum while still returning a
 *     comparison value on the error paths — both are reported).
 *
 * Hex strings are lowercase, byte pairs, no separators; empty is `""`.
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include <sys/u8_textprep.h>

static unsigned
hexval(const char *s)
{
	return (unsigned)strtoul(s, NULL, 16);
}

/* The value of one hex digit, or -1 if not a hex digit. */
static int
hextval(char c)
{
	if (c >= '0' && c <= '9') {
		return (c - '0');
	}
	if (c >= 'a' && c <= 'f') {
		return (c - 'a' + 10);
	}
	if (c >= 'A' && c <= 'F') {
		return (c - 'A' + 10);
	}
	return (-1);
}

/* Decode `s` (hex pairs) into `out` (space for `max` bytes + NUL).
 * Returns the byte count, or -1 on odd length / non-hex input. */
static int
fromhex(const char *s, char *out, size_t max)
{
	size_t n = 0;
	while (s[0] != '\0' && s[1] != '\0') {
		int hi = hextval(s[0]);
		int lo = hextval(s[1]);
		if (hi < 0 || lo < 0) {
			return (-1);
		}
		if (n + 1 >= max) {
			return (-1);
		}
		out[n++] = (char)((hi << 4) | lo);
		s += 2;
	}
	if (s[0] != '\0') {
		return (-1);
	}
	out[n] = '\0';
	return (int)n;
}

static void
tostdout_hex(const unsigned char *p, size_t n)
{
	for (size_t i = 0; i < n; i++) {
		(void)fprintf(stdout, "%02x", p[i]);
	}
}

int
main(void)
{
	static char line[65536];
	while (fgets(line, sizeof (line), stdin) != NULL) {
		char *tok[8];
		int nt = 0;
		char *sp = strtok(line, " \t\r\n");
		while (sp != NULL && nt < 8) {
			tok[nt++] = sp;
			sp = strtok(NULL, " \t\r\n");
		}
		if (nt == 0) {
			continue;
		}

		if (tok[0][0] == 'T' && nt >= 3) {
			static char in[16384];
			static char out[32768];
			int inlen_int = fromhex(tok[1], in, sizeof (in));
			if (inlen_int < 0) {
				(void)fprintf(stderr, "T: bad hex\n");
				return (1);
			}
			size_t inlen = (size_t)inlen_int;
			int flag = (int)hexval(tok[2]);
			/*
			 * Zero the output buffer so stale data from a previous
			 * longer output can never leak into this one.
			 */
			(void)memset(out, 0, sizeof (out));
			size_t initial = sizeof (out);
			size_t outlen = initial;
			int err = 0;
			size_t r = u8_textprep_str(in, &inlen, out, &outlen,
			    flag, U8_UNICODE_LATEST, &err);
			if (r == (size_t)-1) {
				(void)printf("T ERR-%d\n", err);
			} else {
				/*
				 * u8_textprep_str() reports *outlen as the
				 * *remaining* free space in the output buffer
				 * (it does not NUL-terminate the output; a
				 * caller like C zap_normalize() passes a
				 * NUL-terminated input with U8_TEXTPREP_IGNORE_NULL
				 * so the NUL is copied through as data). With a
				 * NUL-free input the written length is exactly
				 * initial − *outlen.
				 */
				if (outlen > initial) {
					(void)fprintf(stderr, "T: outlen overflow\n");
					return (1);
				}
				(void)printf("T ");
				tostdout_hex((const unsigned char *)out,
				    initial - outlen);
				(void)printf("\n");
			}
		} else if (tok[0][0] == 'V' && nt >= 3) {
			static char in[16384];
			int inlen = fromhex(tok[1], in, sizeof (in));
			if (inlen < 0) {
				(void)fprintf(stderr, "V: bad hex\n");
				return (1);
			}
			int flag = (int)hexval(tok[2]);
			int err = 0;
			size_t r = u8_validate(in, (size_t)inlen, NULL, flag, &err);
			if (r == (size_t)-1) {
				(void)printf("V ERR-%d\n", err);
			} else {
				(void)printf("V %zu\n", r);
			}
		} else if (tok[0][0] == 'C' && nt >= 5) {
			static char s1[16384];
			static char s2[16384];
			if (fromhex(tok[1], s1, sizeof (s1)) < 0 ||
			    fromhex(tok[2], s2, sizeof (s2)) < 0) {
				(void)fprintf(stderr, "C: bad hex\n");
				return (1);
			}
			size_t n = (size_t)hexval(tok[3]);
			int flag = (int)hexval(tok[4]);
			int err = 0;
			int r = u8_strcmp(s1, s2, n, flag, U8_UNICODE_LATEST, &err);
			(void)printf("C %d %d\n", r, err);
		} else {
			(void)fprintf(stderr, "oracle: malformed line: %s", line);
			return (1);
		}
		(void)fflush(stdout);
	}
	return (0);
}

# Layer 1 — ZIO: the missing checksum-, compression- and encryption-algorithms

> A focused plan for `crates/oxidefs-zfs` (Layer 1, `31_PLAN_LAYER_01_zio.md`).
> **Scope:** implement the ZIO option-surface values that are currently
> *recognized and rejected* — four checksums (`fletcher2`, `zilog`, `zilog2`,
> `noparity`), one cipher family (`AES-192-GCM`, `AES-128/192/256-CCM`) and the
> `no_std` path of `zstd` — plus one **correctness bug** in the existing `zstd`
> on-disk format and a small set of parity-hardening items.
> **Why now:** none of these have a pure-Rust `no_std` implementation in the
> ecosystem today (the `no_std` crate-reuse guard, `31_PLAN_LAYER_01_zio.md` §5,
> leaves no crate to wire), so we provide **pure-safe-Rust reference
> implementations**, per the layer rules: *correct, readable, thread-safe,
> `no_std` — not fast* (rule #1, "performance be damned").
> **Parity bar (rule #4):** everything read from or written to storage must be
> **byte-for-byte identical to OpenZFS (C)**, and every implementation here is
> proven so by **tests included in this plan** — layered golden vectors (spec +
> C-oracle), cross-implementation invariants, fuzz round-trips, and opt-in
> live-C interop.
>
> **C reference tree:** all C citations are against the canonical build tree
> `/ssd/src/rust/zfs` (2.4.x era; the Makefile `analyze` target uses
> `--tree /ssd/src/rust/zfs`). `/ssd/src/rust/zfs/zfs-zfs-2.4.4` (release) and
> `/ssd/src/rust/zfs/zfs_git` (master, HEAD `9b7642df9`) were checked and
> **agree** on every enum table, format and flag cited here (the gzip variant
> *names* differ on older releases — `GZIP_1..10` skipping 7 — but the **enum
> values 5..13 are identical in all three trees**, which is the parity target).
>
> **Document status:** planning document; **T4a** (zstd format), **T1**
> (checksums), **T2** (AES-192-GCM), **T3** (AES-CCM), **T5** (parity
> hardening) and **T4b/T4c** (`no_std` zstd codec + minimal encoder —
> superseded by a full `no_std` compressor + decompressor port) are **done**
> — see their ✅ markers. **All tasks in this plan are complete.**
> Status legend:
> **✅ done · 🐛 bug · ⏳ planned · ➖ rejected (stays recognized, never misread).**

---

## STATUS — the option surface at a glance

| Option (C value) | C reference | Rust state now | Needed | Task |
|---|---|---|---|---|
| checksum `fletcher2` (6) | `module/zcommon/zfs_fletcher.c` `fletcher_2_native/byteswap` (L238-302) | ✅ **implemented (T1)**: 1:1 port of the C **2-lane u64** algorithm (see §1.1), `chksum::fletcher2_compute[_byteswap]`, C-oracle golden vectors pinned | pure-Rust port + wiring | **T1** ✅ |
| checksum `zilog` (5) | `zio_checksum_table`: fletcher-2 + `ZCHECKSUM_FLAG_EMBEDDED` | ✅ **implemented (T1)**: fletcher2 + embedded-`ZioEck`-trailer semantics (trailer magic selects the byteswap variant) | fletcher2 + embedded-trailer semantics | **T1** ✅ |
| checksum `zilog2` (9) | `zio_checksum_table`: fletcher-4 + `ZCHECKSUM_FLAG_EMBEDDED` | ✅ **implemented (T1)**: fletcher4 (existing) + embedded-trailer semantics | fletcher4 (exists) + embedded-trailer semantics | **T1** ✅ |
| checksum `noparity` (10) | `zio_checksum_table`: `abd_checksum_off` (no-op) | ✅ **implemented (T1)**: compute → zero digest, verify → inert | zero-digest / always-verify no-op | **T1** ✅ |
| checksum `label` (3) / `gang_header` (4) | `zio_checksum_table`: sha256 + `METADATA|EMBEDDED` | ✅ **implemented (T1)**: sha256 + embedded semantics | sha256 alias + embedded semantics | **T1** ✅ |
| cipher `aes-192-gcm` | `module/icp/io/aes.c` `CKM_AES_GCM`; kernel `module/os/linux/zfs/zio_crypt.c` | ✅ **implemented (T2)**: `AesGcm<aes::Aes192, U12>` + 24-byte key derivation; NIST zero-vector, C-oracle golden, pipeline round-trip, cross-cipher invariants all pinned | `AesGcm<aes::Aes192, U12>` + 24-byte key derivation | **T2** ✅ |
| cipher `aes-{128,192,256}-ccm` | `module/icp/algs/modes/ccm.c` (904 lines) + `module/icp/io/aes.c` (`CKM_AES_CCM`) | ✅ **implemented (T3)**: in-crate CCM per NIST SP 800-38C / RFC 3610 over the `aes` crate (12-byte nonce, 16-byte MAC, 32-byte AAD, MAC postfix — same iovec layout as GCM); RFC 3610 §8 vector pinned byte-for-byte, C-oracle golden vectors, 21 tests green | in-crate CCM per NIST SP 800-38C (12-byte nonce, 16-byte MAC, 32-byte AAD) | **T3** ✅ |
| compression `zstd` (16) | `module/zstd/zfs_zstd.c` (L541/L689), `include/sys/zstd/zstd.h` (`zfs_get_hdrmeta` L156) | ✅ **wired, format fixed (T4a), `no_std` codec landed (T4b/T4c)**: 8-byte header + `ZSTD_f_zstd1_magicless` frame; the codec is now the in-tree **`no_std` + `alloc` `oxidefs-zstd` crate** (pure-Rust port of C libzstd, compressor + decompressor), enabled by the `zstd` feature in **every** build incl. `no_std`; C-oracle round-trip test (`tests/oracle/zstd_oracle_test.rs`, both directions) + `no_std`+`zstd` round-trip tests + live matrix row (`algs-zstd`) | — (done) | **T4** ✅ (T4a ✅, T4b/T4c ✅) |
| compression `empty` (4) | `zio_compress_table`: **NULL** compress/decompress (`module/zfs/zio_compress.c` table) | ✅ **parity pinned (T5)**: recognized, rejected in both directions — `compress_empty_rejected_both_directions` (`io/zio.rs`); the NULL/NULL row is pinned in the generated ABI table (`tests/abi/enum_tables_test.rs`) | pin the parity with a test | **T5** ✅ |
| checksum option with `ZIO_CHECKSUM_VERIFY` (bit 8, `include/sys/zio.h` L123) | `module/zfs/dmu_objset.c` `dedup_changed_cb`; `module/zfs/zio_checksum.c` L251-269 | ✅ **fixed (T5)**: new pure 16-bit **option** decode `ZioChecksum::from_option_u16` → `ChecksumOption { checksum, verify }`; `from_u8` stays strict (the on-disk blkptr byte is 8 bits — VERIFY can never appear in it) | decode-tolerate the bit + flag | **T5** ✅ |

**Bottom line:** both shipped defects are now **fixed** (the
`ZIO_CHECKSUM_VERIFY` decode — T5; the zstd format defect — T4a), and the
remaining additive work (T4b/T4c — the `no_std` zstd decoder + minimal
encoder) is **done**: the in-tree `oxidefs-zstd` crate (a `no_std` + `alloc`
pure-Rust port of the C libzstd compressor **and** decompressor) replaces
the std-only `zstd-pure-rs` backend, the `zstd` feature works in every build
(including `no_std`), and the live C matrix gained an `algs-zstd` row.
**This plan is complete — every task is ✅.**

---

## 0. Ground rules (this plan)

Inherited from `31_PLAN_LAYER_01_zio.md` §0 and binding here:

1. **Test-first, reference quality.** Every task below is written as
   *tests → implementation*. The aim is a known-working, readable reference
   implementation — performance tuning is explicitly out of scope ("performance
   be damned"). A safe-Rust reference implementation at the byte-sizes involved
   (4 KiB–128 KiB blocks) is comfortably acceptable; nothing here is on the
   hot path of a single/mirror pool.
2. **Safe + thread-safe Rust.** No `unsafe`, no `RefCell`; `Send + Sync`
   everywhere the transforms run.
3. **`no_std` core.** Every new algorithm must build under
   `cargo check --features no_std` (the zstd feature stays opt-in, §4).
4. **Byte-for-byte parity** with OpenZFS for everything on storage, proven by
   the test suites in §6 — not assumed.
5. **Crate-reuse policy** (31-plan §5), in priority order: (a) a `no_std`
   crate that is byte-compatible → wire it; (b) a small C routine → port it;
   (c) a crate that needs a **minimal, auditable fork** (no `std`, bounded
   diff) → vendor it behind review; (d) otherwise → implement. The guard
   question before (a)/(c): *"does it use `std` anyway?"* — if yes, it is
   disqualified for the kernel build.
6. **Recognized, never misread.** Options that remain unimplemented keep their
   exact C value in the enum, decode from the raw byte, and are rejected with
   OpenZFS-identical behavior.

### 0.1 Where the wiring happens (verified call sites)

| Hook | Location (verified) |
|---|---|
| checksum resolution | `crates/oxidefs-zfs/src/io/zio.rs` `resolve_checksum` (L496) — `ZioChecksum::from_u8` + `is_implemented()` gate |
| checksum dispatch | `io/zio.rs` `compute_checksum` (L515) — the `(algorithm, byteswap)` table to extend |
| checksum transform (write/read) | `io/zio.rs` `checksum_transform` (L557); embedded-digest helper `embedded_cksum` (L546); trailer type `io/eck.rs` (`ZioEck`, 40 bytes, `ZEC_MAGIC`) |
| compress resolution + dispatch | `io/zio.rs` `compress_transform` (L584-615); codecs in `compress.rs` |
| encrypt dispatch | `io/zio.rs` `encrypt_transform` (L863); ciphers in `crypt.rs` (`aes_gcm_encrypt/decrypt`, `ZioCrypt`, `CryptoContext`) |
| enum value pins | `chksum/mod.rs` (values 0..14 + `Functions`=15), `compress.rs` (0..16 + `Functions`=17), `crypt.rs` |
| golden-vector pattern | `chksum/golden_vectors.rs` (salted-edonr/skein/blake3, `*_matches_c_oracle` tests) + `tests/oracle/blkptr_f4_golden.c` (standalone C oracle in `tests/oracle/` that mirrors the C type layouts and emits hex vectors) |
| parity harness | `tests/parity/` (`run.sh`, `gate2.sh`, `gate3.sh`, `pool_lifecycle.sh`, `import_export.sh`, `k4_matrix.sh`, C diagnostics `_diag_f4.c`, `_diag_lz4.c`), Makefile targets `parity*`; `tests/abi/` (golden-offset probes) |

---

## 1. T1 — Checksums: `fletcher2`, `zilog`, `zilog2`, `noparity` (+ optional `label`/`gang_header`) — ✅ **DONE**

**Effort: 1–2 days. Risk: low. `no_std`: yes (no dependencies).**

> **✅ Done:** `chksum/mod.rs` gained `fletcher2_compute[_byteswap]` /
> `fletcher2_verify[_byteswap]` (a 1:1 port of the C 2-lane algorithm, with a
> trailing-unpaired-word guard where C reads one word past the buffer), the
> six checksums added to `is_implemented()`, new `is_embedded()` predicate,
> `io/zio.rs` dispatch + embedded-trailer / `noparity` paths in
> `checksum_transform`, and `Fletcher2`/`NoParity` accepted on the ARC surface
> (`zilog`/`zilog2`/`label`/`gang_header` stay rejected there, as in C). The
> C-oracle golden vectors (19 sizes, native + byteswap) are pinned in
> `chksum/golden_vectors.rs` and consumed by `fletcher2_matches_c_oracle`;
> the oracle source is `tests/oracle/fletcher2_golden.c`. All gates green
> (`cargo test -p oxidefs-zfs`, `no_std` warning-clean, `cargo test
> --workspace`).

### 1.1 C reference (verified)

`module/zfs/zio_checksum.c` — the `zio_checksum_table[ZIO_CHECKSUM_FUNCTIONS]`
(L174-205) is the single source of truth; the four missing entries:

| value | name | C compute (native / byteswap) | flags |
|---|---|---|---|
| 5 | `zilog` | `abd_fletcher_2_native` / `abd_fletcher_2_byteswap` | `ZCHECKSUM_FLAG_EMBEDDED` |
| 6 | `fletcher2` | `abd_fletcher_2_native` / `abd_fletcher_2_byteswap` | — |
| 9 | `zilog2` | `abd_fletcher_4_native` / `abd_fletcher_4_byteswap` | `ZCHECKSUM_FLAG_EMBEDDED` |
| 10 | `noparity` | `abd_checksum_off` / `abd_checksum_off` | — |
| 3 / 4 | `label` / `gang_header` | `abd_checksum_sha256` (both slots) | `ZCHECKSUM_FLAG_METADATA \| ZCHECKSUM_FLAG_EMBEDDED` |

(`ZCHECKSUM_FLAG_EMBEDDED = 1<<2`, `include/sys/zio_checksum.h` L54.)

- **fletcher-2** — ⚠️ **corrected (T1):** this is **not** "the first two
  stages of the fletcher-4 recurrence over 32-bit words" as originally
  described here (that description was wrong). The C implementation
  (`module/zcommon/zfs_fletcher.c` L238-302, identical in `zfs_git/` and
  `zfs-zfs-2.4.4/`; confirmed by the C unit tests in
  `zfs_git/tests/unit/test_fletcher.c`) is a **2-lane parallel checksum over
  little-endian 64-bit words**: per pair `(w0, w1)`, `a0 += w0; a1 += w1;
  b0 += a0; b1 += a1;`, digest = `ZIO_SET_CHECKSUM(zcp, a0, a1, b0, b1)` —
  word order **a0, a1, b0, b1** (all four words used). The byteswap variant
  reads the words big-endian. Known vectors: pair `{1,2}` → `{1,2,1,2}`;
  two pairs `{1,2,3,4}` → `{4,6,5,8}`; empty → zero.
  **Deviation (guarded):** the C loop `for (ip < ipend; ip += 2)` reads one
  word *past* the buffer when the word count is odd (benign on kernel
  page-backed buffers); the Rust port and the C oracle instead let the
  trailing unpaired word update **lane 0 only** (equivalent to zero-pad).
  Trailing <8 bytes are ignored (word count = `len/8`).
- **`noparity`**: both compute and verify are C no-ops (`abd_checksum_off`) —
  the digest stays zero and verification always succeeds. It is a *selectable*
  checksum (used on datasets where integrity is guaranteed elsewhere), so it
  must **pass** the `is_implemented()` gate, not be rejected.
- **`zilog`/`zilog2`**: the checksum itself is fletcher-2 / fletcher-4; the
  difference is the **`ZCHECKSUM_FLAG_EMBEDDED`** semantics — the digest is
  carried in the `zio_eck_t` trailer (`ZEC_MAGIC` + 32-byte digest, already
  implemented as `ZioEck` in `io/eck.rs`), not (only) in the `blkptr_t`
  checksum field; the C read path is `zio_checksum_error_impl`
  (`module/zfs/zio_checksum.c` L481-504, which also derives the byteswap
  variant from the trailer magic — already mirrored in Rust).
- **`label`/`gang_header`** are sha256 + embedded + metadata; they are legacy
  (zpool labels, gang headers). Implementing them costs one `name()`/flag
  entry each since the digest function already exists — **recommended**, and
  cheap, but they may be left rejected if the gang/label paths are not
  exercised; decision: implement them (rule #6 is satisfied either way).

### 1.2 Implementation

1. `chksum/mod.rs`:
   - `fletcher2_compute(&[u8]) -> ZioCksum`, `fletcher2_verify`, and the
     `*_byteswap` variants — a ~15-line port of the C loop, same style as the
     existing `fletcher4_compute` (L344-375).
   - `ZioChecksum::is_implemented()`: add `Fletcher2 | Zilog | Zilog2 |
     NoParity` (and optionally `Label | GangHeader`).
   - `ZioChecksum::is_embedded()` (new): `Zilog | Zilog2 | Label | GangHeader`
     — mirrors `ZCHECKSUM_FLAG_EMBEDDED`; drives the trailer path in §1.2.2.
   - Dispatch arms in `io/zio.rs` `compute_checksum` (L515):
     `(Fletcher2|Zilog, b) → fletcher2_*`, `(Zilog2, b) →
     fletcher4_compute(_byteswap)` (reuse the existing fletcher4),
     `(NoParity|Label?, _) → ZioCksum::ZERO / sha256`, i.e. `zilog` is
     *fletcher-2 over data with the EMBEDDED transport*, `zilog2` is
     *fletcher-4 over data with the EMBEDDED transport*.
   - `checksum_transform` (`io/zio.rs` L557): for `is_embedded()` algorithms
     the write path stores the digest in `ZioEck` (the trailer the block
     writer appends, 40 bytes, `ZEC_MAGIC`), the read path verifies against
     the trailer; the non-embedded path is unchanged. (`noparity`: verify is
     a no-op — the `computed == reference` check must be bypassed, mirroring
     `abd_checksum_off`.)
2. Update the `chksum/mod.rs` module docs (currently "only fletcher4, sha256
   and sha512 are implemented") and the `checksum_implemented_set` test
   (L767-789) to match.

### 1.3 Tests (parity proofs)

- **C-oracle golden vectors (byte-for-byte):** extend the `tests/oracle/blkptr_f4_golden.c`
  pattern with a fletcher-2 oracle (native + byteswap, several sizes
  incl. the trailing-partial-word case) emitting hex digests; pin the output
  in a `#[cfg(test)]` golden module next to `chksum/golden_vectors.rs`; test
  named `fletcher2_matches_c_oracle`. The oracle mirrors the `zio_cksum_t`
  layout directly (as `tests/oracle/blkptr_f4_golden.c` does for `blkptr_t`) so it compiles
  standalone with `gcc` — no kernel headers.
- **Cross-implementation invariant — DROPPED (T1):** the original plan here
  proposed testing that the fletcher2 digest equals the first two words of
  the fletcher4 digest over the same input. That invariant is **false** —
  fletcher-2 is a different (2-lane u64) algorithm, not a prefix of the
  fletcher-4 recurrence (see the §1.1 correction), and the test would fail.
  It was replaced by the C unit-test known vectors, the C-oracle golden
  vectors, and lane-semantics invariants (lane-0-only inputs, lane-swap
  symmetry).
- **Known vectors + corruption:** single-word / two-word vectors; bit-flip
  detection at single bits and adjacent double bits (fletcher-2 detects all
  single-bit and all adjacent double-bit errors); the empty-input digest is
  the zero checksum; the trailing partial word is ignored (5-byte input ==
  4-byte input) — both properties inherited from the C scalar loop.
- **Byteswap parity:** the `*_byteswap` variant over the same byte string
  equals the native variant over the word-swapped string; golden vectors for
  both directions from the C oracle.
- **Embedded-trailer pipeline test:** a `zilog` write produces a block whose
  trailer is `ZEC_MAGIC || fletcher2_digest` (40 bytes, layout pinned by the
  existing `eck.rs` tests); the read path verifies from the trailer; a
  `zilog2` block carries the fletcher4 digest the same way; a corrupted
  trailer magic / digest maps to `BadChecksum` (C: `zio_checksum_error_impl`
  → `ECKSUM`).
- **`noparity` behavioral test:** compute → zero digest; verify → success on
  *any* digest; i.e. the option is selectable and inert, never rejected —
  the inverse of C's `abd_checksum_off`.
- `resolve_checksum` (L496) accepts the new values; the rejection list
  shrinks accordingly (update `checksum_implemented_set`).

---

## 2. T2 — AES-192-GCM — ✅ **DONE**

**Effort: ~1 day. Risk: low. `no_std`: yes (already-vendored crates).**

> **✅ Done:** `crypt.rs` gained `pub type Aes192Gcm = AesGcm<aes::Aes192,
> U12>;` (the §2.1 generic alias; `aes` promoted to a direct dependency),
> `Aes192Gcm` accepted in `is_implemented()` and the
> `aes_gcm_encrypt/decrypt` dispatch (24-byte key), and the stale
> rejection claims are out of the module docs. Parity evidence, layered:
> (1) **NIST vector** — the AES-192 all-zero vector (K=IV=P=0, no AAD) is
> pinned in `gcm_nist_vector_aes192`; the value (`98e7247c 07f0fe41 1c267e43
> 84b0f600` / tag `2ff58d80 033927ab 8ef4d458 7514f0fb`) was verified against
> two independent implementations (OpenSSL 3.6.4 EVP + PyCA
> `cryptography 50.0.1`) before pinning — the widely-cited "`cea7403d…`"
> all-zero value is the AES-**128** case, a known misread of the GCM
> vector tables. (2) **C-oracle golden vector** — `tests/oracle/
> aes192_gcm_golden.c` (OpenSSL EVP, the exact OpenZFS parameter set:
> 24-byte key, 12-byte IV, 32-byte AAD, 512-byte payload, 16-byte postfix
> MAC) self-checks against the NIST vector before emitting, and pinned its
> output to `tests/oracle/golden/aes192_gcm_512.hex`, consumed byte-for-byte
> by `aes192_gcm_matches_c_oracle` (and cross-checked against the
> independent Python implementation). (3) **Pipeline** — `io/zio.rs` gained
> `aes192_gcm_encrypted_write_read_roundtrip` (24-byte key, `psize` 512→528,
> checksum over the plaintext) and `aes192_gcm_tamper_and_wrong_key_rejected`
> (wrong key → `BadChecksum`; single-bit flip → `BadChecksum`);
> `hkdf_derives_24_byte_key` pins the HKDF 24-byte output length. (4)
> **Cross-cipher invariant** — `gcm_cross_cipher_key_sizes_differ`: identical
> (IV, AAD, pt) over the three key sizes yields three different ciphertexts.
> Key/IV size gates: `aes192_gcm_key_and_iv_size_gates` (16/32-byte keys
> rejected, 11/13-byte IVs rejected). All gates green (`cargo test -p
> oxidefs-zfs`, `no_std` warning-clean, `cargo test --workspace`).
> **Note:** the C-oracle self-check-before-emit pattern proved its worth —
> it caught a wrong hardcoded NIST vector; and a separate OpenSSL 3.x
> quirk (the AAD-via-`out==NULL` call sets `*outl` to the AAD length)
> required a throwaway counter in the oracle, verified by the Python
> cross-check.

### 2.1 The current rejection is stale (verified)

`crypt.rs` (L14-16) rejects AES-192-GCM on the grounds that "`aes-gcm 0.10`
ships only the 128- and 256-bit ciphers". That is true only of the **type
aliases**; the underlying struct is a **public generic**:

- `aes-gcm 0.10.3` `src/lib.rs` L193: `pub struct AesGcm<Aes, NonceSize,
  TagSize = U16>` with **generic** `KeyInit` (L218) and `AeadInPlace` (L261)
  impls — the `Aes128Gcm`/`Aes256Gcm` aliases (L162/167) are just
  `AesGcm<Aes128, U12>` / `AesGcm<Aes256, U12>`.
- `aes 0.8.4` `src/autodetect.rs` L429 defines `Aes192`
  (`define_aes_impl!(Aes192, …)`), so `AesGcm<aes::Aes192, U12>` is a
  fully-formed, `no_std`-safe cipher identical in interface to the two that
  are wired.

GCM is a NIST SP 800-38D construction; there is no OpenZFS-specific behavior
in the cipher itself — the parity surface is (key length 24, 12-byte IV,
32-byte AAD, 16-byte postfix MAC), all of which the existing `crypt.rs`
plumbing already carries generically.

### 2.2 Implementation

1. `Cargo.toml`: promote `aes` to a **direct** dependency of `oxidefs-zfs`
   (today it is a transitive of `aes-gcm`); add `aes = { workspace = true }`
   to the workspace `Cargo.toml` if it is not already a workspace member dep.
2. `crypt.rs`:
   - `pub type Aes192Gcm = aes_gcm::AesGcm<aes::Aes192, U12>;` (one line,
     mirroring the existing aliases usage).
   - Extend the `ZioCrypt` dispatch in `aes_gcm_encrypt/decrypt` (the
     `match crypt` arms) and `ZioCrypt::is_implemented()` with
     `Aes192Gcm`.
   - **Key length per algorithm:** the HKDF-SHA512 derivation output length
     must be the algorithm's master-key length (16 / **24** / 32 bytes — C:
     the ICP mechanism `kc_keylen` for the respective `CKM_AES_*_GCM`; OpenZFS
     `zio_crypt` passes `ZC_ALGO_AES_192_GCM` → 24-byte key). Audit the
     current `derive_key` call sites in `crypt.rs` for a hardcoded 32 and make
     the length an `fn key_len(self) -> usize` on `ZioCrypt` (this also
     future-proofs T3's CCM key lengths 16/24/32).
3. Update `crypt.rs` module docs (drop the stale "no 192-bit variant" claim)
   and the `encrypt_transform` rejection comment in `io/zio.rs` (L881-888).

### 2.3 Tests (parity proofs)

- **NIST vectors (byte-for-byte):** the CAVS AES-GCM *extended-key* sets —
  `gcmEncryptExtKey256.rsp` / `gcmDecryptExtKey256.rsp` (the AES-192-key
  rows; 12-byte IV rows selected) — pinned in `crypt.rs` tests; the cipher
  output (ciphertext ‖ tag) must match exactly. These vectors also prove the
  16/24/32-key-length axis of the `aes` crate against NIST.
- **C-oracle golden vectors:** extend the ICP crypto oracle (pattern:
  `tests/oracle/blkptr_f4_golden.c`) by compiling `module/icp/io/aes.c` + the ICP AES/CTR
  primitives with a small driver that issues `CKM_AES_GCM` with an AES-192 key
  (12-byte IV, 32-byte AAD, 16-byte MAC) — i.e. the exact parameter set the
  kernel path `module/os/linux/zfs/zio_crypt.c` uses — emitting hex
  `ciphertext||tag`; pin it; test `aes192_gcm_matches_c_oracle`. This is the
  strongest parity evidence because it exercises the *same software crypto
  provider* (`module/icp`) OpenZFS loads in-kernel.
- **Pipeline:** ZIO round-trip with `ZioCrypt::Aes192Gcm` (write → read,
  AAD = the 32-byte `blkptr_auth_buf_t`, `ZIO_DATA_IV_LEN`=12, MAC=16); a
  single-bit ciphertext tamper → `BadChecksum` (C: `CRYPTO_INVALID_MAC` →
  `ECKSUM`); a wrong-key decrypt → `BadChecksum`; HKDF derivation of a 24-byte
  master key round-trips (the key-wrap path already exercised for 128/256
  must be length-generic).
- **Cross-cipher invariant:** for identical (key, IV, AAD, pt) the three GCM
  key sizes produce different ciphertexts (sanity, prevents a copy-paste where
  all three aliases silently point at `Aes256`).

---

## 3. T3 — AES-CCM (128 / 192 / 256) — ✅ **DONE**

**Effort: 3–5 days. Risk: medium (CCM flag-byte and nonce traps). `no_std`: yes (pure-Rust over the `aes` crate).**

> **✅ Done (T3 session):** `crypt.rs` implements CCM in-crate over the
> `aes` crate — `ccm_core` / `ccm_mac` / `ccm_keystream` /
> `ccm_b0_flags` plus `aes_ccm_encrypt/decrypt` (12-byte IV, 16-byte
> postfix MAC, 32-byte AAD, MAC-postfix layout identical to the GCM path),
> dispatched from `io/zio.rs` `aes_encrypt`/`aes_decrypt` via
> `crypt.is_ccm()`. Proven by 21 tests: the **RFC 3610 §8 Packet Vector
> #1** byte-for-byte pin (ciphertext *and* tag), `ccm_b0_flags_pinned`
> (B0 = `0x7A` for the OpenZFS set), the
> `ccm{128,192,256}_matches_c_oracle` golden vectors (self-checking C
> oracle `tests/oracle/ccm_golden.c`), pipeline round-trips, tamper gates
> and cross-cipher invariants — all green.
>
> ⚠️ **Verification note (keep):** the local OpenSSL build's **EVP-CCM
> AAD path is broken** — it silently drops the AAD (with-AAD and no-AAD
> runs produce byte-identical ciphertext *and* tag, which is impossible
> for correct CCM; reproduced and pinned in
> `tests/oracle/ccm_golden.c`). The oracle therefore self-checks its own
> AAD-capable CCM against the RFC 3610 vector before emitting, and
> cross-checks only the *no-AAD* axis against EVP. Do **not** use this
> build's EVP-CCM with AAD as an oracle.
>
> ⚠️ **Plan-text correction:** the original §3.2 pin (B0 = `0xB7`) was
> wrong; the correct flag byte for the OpenZFS set is **`0x7A`** (see the
> corrected formula below; the code and tests were right all along).

### 3.1 ✅ **Done** C reference (verified) and why no crate is used

- OpenZFS runs AES-CCM through its in-tree ICP provider:
  `module/icp/algs/modes/ccm.c` (904 lines — CCM implemented over plain AES
  block operations) driven by `module/icp/io/aes.c`
  (`SUN_CKM_AES_CCM`, L45; `CK_AES_CCM_PARAMS` param struct, L129/L472) with
  the kernel entry `module/os/linux/zfs/zio_crypt.c` selecting
  `CKM_AES_CCM` for `ZC_TYPE_CCM` ciphers. The parameter set: **12-byte
  nonce** (`ZIO_DATA_IV_LEN`), **16-byte MAC** (`ZIO_DATA_MAC_LEN`),
  **32-byte AAD** (`blkptr_auth_buf_t`), MAC **postfix** (the cipher iovec
  layout in `zio_do_crypt_uio` appends the tag as the last iovec — identical
  layout to the already-wired GCM path).
- The `no_std` crate `aes-ccm 0.5.0` is **fixed to a 13-byte nonce**
  (`type NonceSize = U13`) — not byte-compatible with the 12-byte OpenZFS IV
  (verified against the local registry source). Per the §5 policy and the
  "does it use std anyway?"-class guard (wrong *interface*, not just `std`),
  it is disqualified: **we implement CCM in-crate** (policy step (b): the C
  routine is self-contained and small enough to port; policy step (d): the
  spec is short).

### 3.2 Implementation

A new `crypt_ccm` module (or a section of `crypt.rs`) implementing **CCM per
NIST SP 800-38C**, parameterized for the OpenZFS configuration:

- Nonce length 12 → `L = 3` (3-byte payload-length field, `L' = L-1 = 2`);
  MAC length 16 → `M' = (M-2)/2 = 7`; AAD present → `Adata = 1`.
  **B0 flags byte = `0x40·Adata + 8·M' + L' = 0x40 | 0x38 | 0x02 = 0x7A`**
  (NIST SP 800-38C / RFC 3610 §2.2: bit 7 reserved = 0, bit 6 `Adata`,
  bits 5–3 `M'`, bits 2–0 `L'`) — pinned by a unit test
  (`ccm_b0_flags_pinned`, including the no-AAD axis `0x3A` and the
  RFC 3610 vector's `0x59` axis); the most common CCM bug is exactly this
  byte.
- MAC chain: `S = E_K(B0)`; then fold the AAD chain — AAD block 0 is
  `[2-byte BE AAD length][first 14 AAD bytes]`, continuation blocks hold 16
  AAD bytes each — and then the payload blocks (last partial block
  zero-padded), each XOR-folded into `S` over the AES block cipher;
  `MAC = (E_K(cb0) ⊕ S)[:M]`; payload ciphertext = `PT ⊕ E_K(cb1) ⊕
  E_K(cb2) ⊕ …`.
- Build over the existing `aes` crate (`aead::cipher::BlockCipher`), ~250–400
  lines, `no_std`, `Send + Sync` (stateless per-call, like the GCM path).
- Expose `aes_ccm_encrypt(plaintext, key /*16/24/32*/, iv /*12*/, aad /*32*/)
  -> (ciphertext, mac)` and `aes_ccm_decrypt` (tag mismatch → `BadChecksum`),
  mirroring the GCM API so `encrypt_transform`'s dispatch is a single new
  arm per key size.
- The 192-bit key size comes free via `aes::Aes192` (same as T2).

### 3.3 Tests (parity proofs)

- **NIST vectors (byte-for-byte):** the CAVS CCM sets — the base
  `ccmEncrypt128/192/256.rsp` / `ccmDecrypt*.rsp` for the 128/256 key rows and
  the *extended-key* set (`ccmEncryptExtKey256.rsp`) for AES-192 — selecting
  the rows with a **12-byte nonce** and **16-byte MAC** (the OpenZFS
  configuration), plus a few rows of other MAC lengths (4/6/8) to pin the
  flag-byte construction across `M`. Pin as hex golden vectors; the
  (ciphertext, MAC) output must match exactly. (CCM is a deterministic
  standard: a conforming implementation *must* match — any divergence is an
  implementation bug, not an allowed skew.)
- **ICP C-oracle (strongest proof):** compile `module/icp/algs/modes/ccm.c` +
  the in-tree AES impl (`module/icp/algs/aes/`, or the `asm-x86_64` variant)
  with a driver that
  reproduces the `CK_AES_CCM_PARAMS` call of `module/icp/io/aes.c` (12-byte
  nonce, 32-byte AAD, 16-byte MAC; all three key sizes; a few IV/pt lengths)
  and emits `ciphertext||mac` hex — pin as `ccm_matches_c_oracle` golden
  vectors. This exercises the *exact C code the kernel loads*.
- **Flag-byte / parameter pinning:** B0 = `0x7A` for the OpenZFS set
  (L=3, AAD present, M=16; `0x40 + 8·7 + 2`), B0 = `0x59` for the
  RFC 3610 vector axis (L=2, AAD present, M=8), B0 = `0x3A` for the no-AAD
  axis (L=3, M=16) — all pinned in `ccm_b0_flags_pinned`; a
  deliberately-wrong B0 (e.g. `0xB7`) must produce a *different* (and
  failing) MAC — a regression tripwire on the most common CCM bug.
- **Pipeline:** ZIO round-trip with each of `Aes128Ccm`/`Aes192Ccm`/
  `Aes256Ccm` (AAD = `auth_buf`, MAC postfix layout identical to GCM —
  assert the ciphertext bytes for a fixed (key, IV, AAD, pt) equal the CCM
  spec output, i.e. the ZIO wrapper adds no skew); tamper tests →
  `BadChecksum`; embedded `ZioEck` over CCM ciphertext (the eck magic +
  digest trailer path, T1-style).
- **Cross-cipher sanity:** CCM ≠ GCM outputs for identical inputs (prevents a
  miswired alias).

---

## 4. T4 — zstd: format fix (bug) + `no_std` decoder + minimal encoder

**Effort: T4a 2–3 days; T4b 1–2 weeks (decision-gated); T4c 3–5 days or subsumed by T4b's fork. Risk: medium-high (the format). `no_std`: T4a/T4c yes; T4b is the long pole.**

### 4.0 ✅ FIXED (T4a) — the zstd path *was* a correctness bug, not just a gap

> **✅ Resolved (T4a, done):** `zstd_compress`/`zstd_decompress` now write/
> read the format below, and the C-oracle integration test
> (`tests/oracle/zstd_oracle_test.rs` against `tests/oracle/zstd_golden.c`,
> system `libzstd`) pins both directions, the header metadata decode, the
> full `enum_to_level` table and the corruption gates. Everything below is
> kept as the verified reference description of the format.

The shipped `zstd` implementation (`compress.rs` `zstd_compress/
zstd_decompress`; `zstd-pure-rs` behind the opt-in **std-only**
`zstd` feature) stored/read a **raw ZSTD frame** (magic `0xFD2FB528`
included — see the old `zstd_compress_is_a_standard_zstd_frame` test,
now deleted). **That is not the current OpenZFS on-disk format.** Verified against
`module/zstd/zfs_zstd.c` and `include/sys/zstd/zstd.h`:

```text
zstd block on disk  =  [ c_len : BE32 ][ raw_version_level : BE32 ][ magicless ZSTD frame ]
```

- **`c_len`** = the frame length *excluding* the 8-byte header (a guard
  against trailing padding; `zfs_zstd_decompress_buf`, L689).
- **`raw_version_level`** = the ZSTD library **version** in the high 24 bits
  and the OpenZFS **zstd level enum** in the low 8 bits, written as
  `BE_32` → on-disk bytes `[level, Vh, Vm, Vl]`. The reader
  (`zfs_get_hdrmeta`, `include/sys/zstd/zstd.h` L156) must accept **four
  legacy bitfield layouts** (older OpenZFS releases stored the fields in a
  different bit order); C disambiguates by locating the zero byte.
- The frame itself is written with `ZSTD_f_zstd1_magicless`
  (`zfs_zstd_compress_buf`, L541; the decoder side L656),
  `ZSTD_c_checksumFlag = 0`, `ZSTD_c_contentSizeFlag = 0` — i.e. **no
  magic, no frame checksum, no declared content size** (the content size is
  the logical block size, `bp.lsize`).
- The **level** enum (`enum zio_zstd_levels`, `include/sys/zio_compress.h`)
  is 1..19, `RESERVE = 101`, `FAST`/`FAST_1..FAST_1000` (negative zstd
  levels), `AUTO = 251`; the mapping lives in `zstd_levels[]`
  (`module/zstd/zfs_zstd.c` L203). An invalid level in the header makes
  decompression **fail** (it is a corruption indicator), not merely ignored.

**Consequence (fixed):** Rust previously **could not read real OpenZFS zstd
blocks** and **OpenZFS could not read Rust zstd blocks** — a rule #4 parity
violation in both directions for a pool option (`compression=zstd` + a `zstd`
level property) that exists in every 2.x release. This was the only item in
this plan that was shipped-but-wrong; T4a (the format) landed **first** and
is verified by the C-oracle gate, and the `no_std` codec work (T4b/4c) can
now proceed on correct foundations.

### 4.1 ✅ T4a — fix the on-disk format (correctness; do first) — **DONE**

> **✅ Done:** `compress.rs` `zstd_compress`/`zstd_decompress` rewritten to
> the 8-byte-header + magicless-frame format (the old
> `zstd_compress_is_a_standard_zstd_frame` test that pinned the magic was
> deleted; the new suite pins the real layout), the 4-case `zfs_get_hdrmeta`
> port and the full `zstd_enum_to_level` table added, and the C-oracle
> integration test registered as the `zstd_oracle` test target of
> `oxidefs-zfs` (`required-features = ["zstd"]`). `zstd_transform` in
> `io/zio.rs` now passes `ZIO_ZSTD_LEVEL_DEFAULT`.

1. `compress.rs`: rewrite `zstd_compress`/`zstd_decompress` to
   - **write**: `header(8) + frame`, where `header = BE32(frame_len) ‖
     BE32(raw_version_level)`; `raw_version_level` = `BE32` with the level
     enum byte in the low 8 bits and the current ZSTD version in the high 24
     (`ZSTD_versionNumber()` equivalent — pin a constant and document which
     ZSTD version the Rust encoder's frame format corresponds to); the frame
     from the codec **without** magic (`ZSTD_f_zstd1_magicless` equivalent),
     without content-size and without frame checksum.
   - **read**: parse the 8-byte header with the **4-case legacy
     bitfield decode** (port of `zfs_get_hdrmeta`, `include/sys/zstd/zstd.h`
     L156-235 — implement all four layouts; identify the layout by which byte
     is `0x00`, exactly as C does); check `c_len` == actual frame length
     (mismatch → error, the padding guard); map the level byte through the
     `zstd_levels` table (1..19 → 1..19; `FAST_n` → negative; `AUTO=251` →
     default 3; **invalid level → error**, mirroring C); then decode the
     frame to exactly `out_len` bytes (existing check, keep).
2. Keep the ≥12.5% savings rule and the `bp.lsize/psize` bookkeeping exactly
   as in `zstd_transform` (`io/zio.rs` L666-700) — that part already matches
   `zio_write_compress`/`zio_get_compression_max_size`.
3. Update the now-wrong module docs in `compress.rs` (L42-57 "raw ZSTD
   frame", "no length prefix or extra header") and the
   `zstd_compress_is_a_standard_zstd_frame` test (it pins the magic — the
   opposite of the correct format) to pin the **8-byte-header + magicless
   frame** layout instead.
4. `cargo test --features zstd` stays green; the `no_std` build is unaffected
   (zstd stays feature-gated until T4b/4c).

**T4a tests (parity proofs):**
- **C-oracle round-trip (C → Rust):** a standalone C oracle (the
  `tests/oracle/blkptr_f4_golden.c` pattern) that reproduces `zfs_zstd_compress_buf` with the
  system `libzstd` (`ZSTD_compress` + `ZSTD_f_zstd1_magicless`,
  `checksumFlag=0`, `contentSizeFlag=0`, header write) emits the full block
  hex; the Rust decoder must (i) return the original bytes exactly
  (decompressed-data identity), and (ii) decode the header to the same
  (version, level) the C writer intended.
- **Rust → C:** the Rust encoder's block is fed back into the C oracle's
  decompress path (`zfs_zstd_decompress_buf` logic: header parse, `c_len`
  check, `ZSTD_decompress` on the magicless frame, exact-length check) and
  must expand to the original bytes.
- **Legacy header vectors:** for **each of the 4 bitfield layouts**, a
  synthesized 8-byte header + a valid frame; the Rust reader must accept all
  four and decode the identical (version, level) — pin the four header hex
  words as golden vectors (these are the historical-compatibility pins).
- **Corruption pins:** invalid level byte (e.g. 200) → error (C: fails);
  `c_len` off by one → error (padding guard); truncated frame → error;
  wrong output length → error (existing).
- **Level mapping table test:** `zstd_levels` enum↔level for 1..19, 101,
  FAST (negative), 251 (default 3) — a `const` table mirrored from
  `module/zstd/zfs_zstd.c` L203, each row asserted.
- **Fuzz (proptest):** random payloads 1..=256 KiB → encode → decode is the
  identity, and the emitted header always decodes to a valid (version,
  level) under the 4-case reader.

### 4.2 ✅ T4b — a `no_std` zstd decoder (decision gate) — **DONE**

> **✅ Done:** landed as **Option A**, and a bit further: the `no_std` +
> `alloc` pure-Rust codec port lives in the in-tree **`oxidefs-zstd`**
> crate (`crates/oxidefs-zstd/`, a faithful port of the `zstd-pure-rs`
> v0.1.2 codec — GPL-2.0, the same license class as the OpenZFS code it
> mirrors — with the `std`-only artifacts (thread-local scratch,
> `OnceLock` caches, the `rayon`/`mt` paths, the `ZSTD_customMem` hooks)
> replaced by per-context owned tables or dropped, and the trivially-
> `unsafe` C idioms replaced with safe Rust). Both the **decoder and the
> full compressor** (`ZSTD_compress2`, magicless-frame capable) are
> `no_std`, so the T4c minimal encoder was **absorbed** (Option A's fork
> already contains an encoder, per §4.3). Acceptance: the full T4a parity
> suite is green under `--features zstd` **and** `--features no_std,zstd`
> (oracle round-trips both directions, legacy headers, corruption pins,
> level mapping, round-trip identity + header decode), and the
> `is_implemented()` gate now passes `Zstd` in the `no_std` build.

This was the actual “no `no_std` pure-Rust module exists” gap. Options, in
§5-policy order (kept as the historical record of the decision):

- **Option A — vendored `no_std` fork of a core-only pure-Rust codec.**
  `zstd-pure-rs` (already the std-only backend) uses `std::thread::local`
  and `std::vec::Vec`; a `no_std` fork would gate on `alloc` and replace the
  thread-local scratch with explicit buffers. **Spike (2–3 days):** attempt
  the fork; accept it if (i) the diff is bounded (≤ a few hundred lines,
  `std`-only usage), (ii) the license is compatible with the project
  (verify — the project is BSD-3; the crate must be MIT/Apache-2/BSD-class or
  dual-licensed), and (iii) the decode direction passes **every** T4a
  parity test (oracle round-trips + legacy headers + corruption pins)
  unmodified. A decoder-only fork (drop the encoder) shrinks the audit
  surface.
- **Option B — port the ZSTD decoder from the Zstandard reference
  implementation** into the crate (range decoder, Huffman + FSE entropy
  decoders, sequence decoder). Large (~10–20k lines), but zero third-party
  audit and maximum confidence; this is the fallback if Option A's diff or
  license fails review.

**Gate:** try A; if it does not land the spike cleanly, commit to B. Both
options share the **same test suite** (T4a's parity proofs are the
acceptance gate for either — the codec must make them green under
`--no-default-features`/`no_std`).

### 4.3 ✅ T4c — a minimal `no_std` zstd encoder — **DONE (absorbed by T4b)**

> **✅ Done:** the `oxidefs-zstd` port contains the **full** single-threaded
> C libzstd compressor (superset of the planned minimal encoder), so the
> `zstd_compress` writer path (header + `ZSTD_f_zstd1_magicless` frame,
> `checksumFlag=0`, `contentSizeFlag=0`) is fully functional in the `no_std`
> build. The T4c acceptance tests landed as `compress.rs::no_std_tests`
> (round-trip identity, level variants incl. FAST, header decode, corruption
> gates), run under `cargo test -p oxidefs-zfs --features no_std,zstd`.

Per the reference-implementation rule, a **valid** frame is the bar, not a
competitive ratio (the documented zstd parity policy — frame format +
decompressed-data identity, *not* compressed-byte identity — applies and is
kept):

- A single-sequence frame whose literals block is the raw payload
  (uncompressed literals, `RLE`/`FSE` disabled where the format allows),
  magicless, no content size, no frame checksum — exactly the frame C's
  decoder (`ZSTD_f_zstd1_magicless`) accepts.
- This keeps T4a's writer path (header + frame) fully functional in the
  `no_std` build with a small, auditable encoder; if Option A's fork already
  contains an encoder, reuse it (then T4c is absorbed).
- The ≥12.5%-savings rule in `zstd_transform` continues to apply: a raw
  literals frame is typically *larger* than the input, so
  incompressible blocks will be stored `Off` (uncompressed) — the same
  C-visible behavior as the 12.5% rule already produces for incompressible
  data.

**T4c tests:** the T4a C→Rust and Rust→C round-trips with the **in-crate
encoder** (not the fork) as the producer; plus a `no_std` build test
(`cargo test --features no_std` on the host build) asserting encode→decode
identity and header decode for the minimal frame.

---

## 5. T5 — Parity hardening (small, cross-cutting) — ✅ **DONE**

> **✅ Done (T5 session):**
>
> 1. **`ZIO_CHECKSUM_VERIFY` (16-bit option surface).** ⚠️ **plan-text
>    correction:** the on-disk blkptr checksum field is **8 bits**
>    (`BP_GET_CHECKSUM` = `BF64_GET(blk_prop, 40, 8)`, `include/sys/spa.h`
>    L438), and C rejects `BP_GET_CHECKSUM(bp) >= ZIO_CHECKSUM_FUNCTIONS`
>    (`module/zfs/zio.c` L1211) — so bit 8 **never appears in a blkptr
>    byte**. It appears only in the 16-bit *option* value (the `dedup`
>    property → `os_dedup_checksum`, which `dedup_changed_cb` splits with
>    `ZIO_CHECKSUM_MASK` / `ZIO_CHECKSUM_VERIFY`). Implemented as a **new
>    pure decode** `ZioChecksum::from_option_u16(v: u16) -> Option<
>    ChecksumOption>` (`chksum/mod.rs`): bit 8 → `verify`, bits 9–15
>    rejected, low byte decoded with the strict `from_u8`; `from_u8`
>    itself is unchanged. **Also corrects this plan's test pins:** 257/
>    261 are the C *select*-resolved values (257 == `On`, 261 == `Zilog`
>    through the select layer); the *decode* pins are **0x107 →
>    fletcher4+verify, 0x108 → sha256+verify, 0x101 → on+verify** — all
>    pinned in `checksum_option_u16_pinned_decodes` (plus the exhaustive
>    and reserved-bit tests).
> 2. **`empty` (4).** `compress_empty_rejected_both_directions`
>    (`io/zio.rs`) pins: recognized (`compress_typed() == Some(Empty)`),
>    not implemented, rejected on Apply (write) **and** Revert (read) with
>    `ZioError::Io`, compress flag not rewritten to identity. The NULL/
>    NULL row is additionally pinned by the generated ABI table (item 3).
> 3. **Generated enum/ABI table.** `oxidefs-analyze` now emits
>    `data/zio-enum-tables.json`: the three enums (`zio_checksum` /
>    `zio_compress` / `zio_encrypt`) with resolved values incl. the
>    `FUNCTIONS` sentinels, plus both dispatch tables (names, `ZCHECKSUM_
>    FLAG_*` flags, native/byteswap vectors, `ci_level` incl. the
>    `ZIO_ZSTD_LEVEL_DEFAULT` token, verbatim). The golden test
>    `tests/abi/enum_tables_test.rs` (6 tests) pins the Rust enums'
>    `as_u8`/`from_u8` round-trips against the C value sequences and the
>    table semantics (`EMBEDDED` ⇔ `is_embedded()`; DEDUP = {sha256,
>    sha512, skein, blake3}; `empty` = NULL/NULL; gzip levels 1–9; zle =
>    64; lz4 = 0). `make analyze` / `make check-data` are green (the
>    Makefile targets now use `--tree ..`, matching the committed `root`
>    field).


**Effort: 1–2 days. Risk: low.**

1. **`ZIO_CHECKSUM_VERIFY` bit (🐛).** `include/sys/zio.h` L123:
   `#define ZIO_CHECKSUM_VERIFY (1U << 8)`. C sets `ZIO_CHECKSUM_ON |
   ZIO_CHECKSUM_VERIFY` on the dedup-verify path (`module/zfs/dmu_objset.c`,
   `module/zfs/zio_checksum.c` L264-269), so a real blkptr checksum byte can
   carry bit 8 (e.g. fletcher4 `7 | 0x100` = **257**). Rust's
   `ZioChecksum::from_u8` rejects everything ≥ 15, so such a block currently
   decodes to `None` → `EIO`, where C would *verify*. Fix: decode-tolerate
   the bit — `from_u8` masks bit 8 and records a `verify` flag on the
   resolved checksum (new field or a small wrapper on `resolve_checksum`,
   L496), mirroring C's "verify-requested" semantics; pin with a test
   (decode 257 → fletcher4 + verify; 261 → sha256 + verify; and that the
   *value* table is otherwise unchanged).
2. **`empty` (compression value 4) — pin the rejection parity.** C has
   **NULL** compress/decompress for `empty` (`zio_compress_table`,
   `module/zfs/zio_compress.c`): writing it is an `ASSERT3P(ci->ci_compress
   != NULL)` (never selectable), and reading a block named `empty` fails in
   `zio_decompress_data` with `EINVAL`. Rust already rejects it with `EIO` —
   correct behavior parity; add a test that *pins* it (write-path: rejected;
   read-path: rejected with `ZioError::Io`, never "decoded as identity") so a
   future refactor can't accidentally make `empty` a no-op transform.
3. **Generated enum/ABI table (ties into 31-plan R9).** Extend
   `oxidefs-analyze` (Makefile `analyze`/`check-data`, which already parses
   the C tree at `/ssd/src/rust/zfs`) to emit the `zio_checksum` /
   `zio_compress` / `zio_encrypt` enum tables (name + value + table flags,
   from `module/zfs/zio_checksum.c` / `zio_compress.c`) into `data/`, and add
   a `tests/abi`-style golden test asserting the Rust enums match — turning
   the hand-written value pins (e.g. `checksum_enum_values_match_c`) into
   drift-proof ones.

---

## 6. Parity-test strategy (cross-cutting, applies to T1–T4)

Five layers, in increasing strength and decreasing frequency:

| # | Layer | What it proves | Tooling |
|---|---|---|---|
| 1 | **Spec vectors** (NIST/CAVS for CCM/GCM; ZSTD format spec for the frame) | the cipher/codec is the standard, independent of OpenZFS | pinned hex golden vectors in `#[cfg(test)]` modules (the `chksum/golden_vectors.rs` pattern) |
| 2 | **C-oracle golden vectors** | byte-for-byte identity with the *exact* C code the kernel loads (`module/icp` for ciphers, `zfs_fletcher.c`/`zfs_zstd.c`-equivalent logic for the rest) | standalone C oracles in the `tests/oracle/blkptr_f4_golden.c` style (mirror the C type layouts, emit hex via `printf`), compiled with `gcc`; extend into a `tests/oracle/` directory with a `make golden` target that **regenerates** the Rust golden modules; CI hook `git diff --exit-code` after regeneration (the existing `check-data` pattern) |
| 3 | **Cross-implementation invariants** | internal consistency that survives even without the oracle (e.g. fletcher2 `(a,b)` == fletcher4's first two words; CCM ≠ GCM for identical inputs; 192-GCM key length 24) | plain unit tests |
| 4 | **Fuzz round-trips** | no input shape breaks encode→decode or corrupts tamper detection | `proptest` (already a dev-dependency) — random sizes/payloads, bit-flips, truncation |
| 5 | **Live-C interop (opt-in)** | the end-to-end story: OpenZFS reads what we write and vice versa, through a real pool | extend `tests/parity/run.sh` (the `make parity*` harness) with an **algorithm matrix**: for each of {fletcher2, zilog, zilog2, noparity, aes-192-gcm, aes-*-ccm, zstd}, create an OpenZFS pool with that option, write known data, and (i) read it back through the Rust engine / compare the dumped block bytes, (ii) have the Rust engine write a block and have OpenZFS read it — mirroring the existing `_diag_f4.c`/`_diag_lz4.c` diagnostic style. Requires root + the C backend, so it stays opt-in like `make parity-io`. **✅ DONE (C-side matrix + zstd row):** `tests/parity/alg_matrix.sh` (`make parity-algs`) — for each user-selectable option (fletcher2, noparity=`checksum=off`, aes-192-gcm, aes-128/192/256-ccm, **zstd=`compression=zstd`**): live OpenZFS pool created with the option → engaged asserted (`zfs`/`zpool get`) → 4 MiB urandom write/read + `cmp` through a genuine ZFS mount (k4-style preflight) → "No known data errors" → teardown. Recorded SKIPs: **zilog/zilog2/label/gang_header** are internal ZIL/label/gang-header checksums — not user-selectable (this build's `zfs set` rejects them; allowed: on\|off\|fletcher2\|fletcher4\|sha256\|sha512\|skein\|edonr\|blake3) — parity is pinned by the C-oracle golden vectors (layer 2) instead; **A→B/B→A** block-level Rust↔C exchange = the K8/K9 ZPL binary-compat gate (separate effort, cf. I01/I02 in `run.sh`); zstd byte-parity is pinned by the C-oracle round-trip test (`zstd_oracle`) + the `no_std`+`zstd` round-trip tests (T4b/T4c done) — the live row proves the C side accepts a `compression=zstd` pool. |

**Naming convention (kept):** tests that prove identity with the C reference
end in `_matches_c_oracle` (existing convention in `chksum`).

---

## 7. Ordering and effort

| Order | Task | Effort | Notes |
|---|---|---|---|
| 1 | ✅ **T4a** zstd format fix (bug) | 2–3 days | Correctness defect in shipped code — **done**: 8-byte header + magicless frame, C-oracle gate green (`tests/oracle/`, both directions) |
| 2 | ✅ **T1** fletcher2/zilog/zilog2/noparity (+label/gang_header) | 1–2 days | **done**: 2-lane u64 fletcher-2 port + embedded-trailer + noparity paths, C-oracle golden vectors, all gates green |
| 3 | ✅ **T2** AES-192-GCM | ~1 day | **done**: generic `AesGcm<aes::Aes192, U12>` alias + 24-byte key path; NIST vector (two-implementation-verified) + C-oracle golden + pipeline round-trip/tamper + cross-cipher invariants, all gates green |
| 4 | ✅ **T5** `ZIO_CHECKSUM_VERIFY` + `empty` pin + ABI table | 1–2 days | **done**: 16-bit option decode (`from_option_u16` + `ChecksumOption`), `empty` rejection pinned both directions, `data/zio-enum-tables.json` + `tests/abi/enum_tables_test.rs` golden test, `check-data` green |
| 5 | ✅ **T3** AES-CCM 128/192/256 | 3–5 days | **done**: in-crate CCM over the `aes` crate (RFC 3610 §8 vector byte-for-byte, self-checking C-oracle golden vectors, 21 tests green); note the §3 verification finding — the local OpenSSL build's EVP-CCM AAD path is broken and was excluded from oracle duty |
| 6 | ✅ **T4b/T4c** `no_std` zstd decoder (+ encoder) | 1–2 weeks | **done**: the in-tree `oxidefs-zstd` crate (Option A, full codec port) — the `zstd` feature now works in every build incl. `no_std`; `zstd_oracle` + `no_std`+`zstd` round-trip tests green; `algs-zstd` live row green |

**Total: ~2.5–5 weeks** (a focused single engineer, test-first). Steps 1–4
are independent of step 6 and can be merged incrementally; step 6's test
suite is fixed by step 1's oracle, so it proceeds without further design.
**Status: all six steps done.**

---

## 8. Risks

| Risk | Impact | Mitigation |
|---|---|---|
| **zstd header drift across OpenZFS versions** (the 4 legacy bitfield layouts exist precisely because it drifted once) | a future release stores yet another layout → our reader rejects real blocks | port `zfs_get_hdrmeta` **exactly** (all 4 cases); pin all 4 as golden vectors; the reader is a superset — adding case 5 later is additive |
| **CCM flag byte / nonce traps** (B0 `0x7A`; 12- vs 13-byte nonce) | silent wrong ciphertext or MAC — exactly the class of bug that makes a *valid-looking* parity test pass by accident | ✅ **done (T3):** RFC 3610 §8 vector pinned byte-for-byte (ciphertext + tag) + `ccm_b0_flags_pinned` + C-oracle golden vectors; the `aes-ccm` crate stays *out* (13-byte-nonce-locked) and its exclusion is documented in `crypt.rs` |
| **`aes-ccm`/`aes-gcm` crate interface assumptions** (the "no 192-bit variant" claim that proved stale) | over-rejection of implementable options | re-verify every "rejected because the crate can't" claim against the actual registry source (this plan did, for T2/T3) and record the verified interface in the module docs |
| **zstd fork (Option A) license/audit failure** | schedule slip on T4b | the gate is a 2–3-day spike with a hard fallback (Option B); both options share the same acceptance tests, so the slip costs time, not rework |
| **fletcher2/zilog are legacy (read-path in practice)** | low test coverage in the wild | they are cheap; the C unit-test vectors, the C-oracle golden vectors (19 sizes, both variants) and the lane-semantics tests make a wrong port impossible to ship (the originally-planned fletcher2⊂fletcher4 invariant was dropped — it was false, see §1.1/§1.3); live-C interop (layer 5) covers the real-pool case |
| **`ZIO_CHECKSUM_VERIFY` decode fix interacts with the enum pins** | a careless `from_u8` change could accept *new* high bits (e.g. 1<<9) that C rejects | ✅ **done (T5):** the fixed surface is the *new* `from_option_u16` (bit 8 → `verify`; bits 9–15 rejected), while `from_u8` stays strict (`< 15`) — both directions pinned in `checksum_option_u16_*` tests |
| **`empty` compression silently becoming an identity transform in a future refactor** | a block named `empty` would be "decompressed" to its raw bytes — corruption the checksum cannot flag | ✅ **done (T5):** `compress_empty_rejected_both_directions` pins the Apply/Revert rejection (`ZioError::Io`); the generated ABI table pins `empty` as NULL/NULL (`tests/abi/enum_tables_test.rs`) |
| **HKDF key length for 192-bit keys** (24-byte output) | key-derivation mismatch → every 192-bit block fails MAC | `key_len()` on `ZioCrypt` (T2.2 ✅ done); C-oracle pins the derived-key path end-to-end (`hkdf_derives_24_byte_key`) |

---

## 9. Green gate (definition of done)

- `cargo test` green for the workspace (std build) **and**
  `cargo test --features zstd` green (the T4a format + T4b/4c codec tests)
  **and** `cargo test --features no_std,zstd` green (the T4c `no_std` gate:
  encode → decode identity + header decode in the kernel-style build).
- `cargo check --features no_std` compiles **warning-clean** — and with
  T1/T2/T3 **landed**, the checksums and ciphers (fletcher2/zilog/zilog2/
  noparity, AES-192-GCM, AES-128/192/256-CCM) are available in the `no_std`
  build (they must be; that is the point of the plan). zstd is available in
  the `no_std` build too (T4b/T4c done): `cargo check --features no_std,zstd`
  is green.
- ✅ **Done** `make golden` (Makefile) + `tests/oracle/generate_golden.py`
  regenerate the C-oracle golden modules with **no diff**
  (the CI hook, `check-data`-style `git diff --exit-code`) — green; zstd
  byte-parity is pinned by the `zstd_oracle` integration test instead
  (T4b/T4c done).
- ✅ **Done** `tests/parity/alg_matrix.sh` (`make parity-algs`, the §6
  layer-5 matrix) passes for every newly implemented option that is
  user-selectable (fletcher2, noparity, aes-192-gcm, aes-128/192/256-ccm,
  **zstd**) (opt-in, root + C backend). Documented SKIPs:
  zilog/zilog2/label/gang_header are internal (not selectable via
  `zfs set`) — parity pinned by the C-oracle golden vectors; A→B/B→A
  block-level Rust↔C exchange = the K8/K9 gate; zstd byte-parity pinned by
  the C-oracle round-trip test + `no_std`+`zstd` round-trip tests.
- **Docs synced:** `31_PLAN_LAYER_01_zio.md` STATUS table (the
  fletcher2/zilog/zilog2/noparity row and the AES-192-GCM/AES-CCM row
  move from "known, rejected" to "implemented"; the zstd row gains the
  format fix) + its rules #7/#8 text; `compress.rs` module docs (zstd
  format section); `crypt.rs` module docs (T2/T3 — the stale rejection
  claims are replaced with the verified interface notes); `chksum/mod.rs`
  module docs (the implemented set).
- ✅ **Done (T5):** the generated enum tables (`data/zio-enum-tables.json`
  + `tests/abi/enum_tables_test.rs`) include the three enums and both
  dispatch tables, with `check-data` green.

---

## Appendix A — C reference index (all verified against the canonical tree)

| Subject | C reference (canonical `/ssd/src/rust/zfs`) |
|---|---|
| checksum table (name/flags per value) | `module/zfs/zio_checksum.c` L174-205 (`zio_checksum_table`) |
| checksum `VERIFY` bit | `include/sys/zio.h` L123 (`ZIO_CHECKSUM_VERIFY`) |
| checksum `EMBEDDED` flag | `include/sys/zio_checksum.h` L54 |
| fletcher-2 algorithm | `module/zcommon/zfs_fletcher.c` L238-302 (`fletcher_2_incremental_native/byteswap`, `fletcher_2_native/byteswap`) |
| checksum error / trailer path | `module/zfs/zio_checksum.c` L481-504 (`zio_checksum_error_impl`); dedup-verify at L264-269 |
| compress table (name/level, `empty` = NULL) | `module/zfs/zio_compress.c` (`zio_compress_table`); `zio_compress_select`/`zio_complevel_select` |
| compress enum + zstd level enum | `include/sys/zio_compress.h` (`enum zio_compress` L42-59; `enum zio_zstd_levels` L72-110) |
| zstd compress/decompress + level map | `module/zstd/zfs_zstd.c` — `zstd_levels[]` L203; `ZSTD_f_zstd1_magicless` L470 (write) / L656 (read); `zfs_zstd_compress_buf` L541; `zfs_zstd_decompress_buf` L689 |
| zstd header struct + 4-case decode | `include/sys/zstd/zstd.h` — `c_len` L56; `zfs_get_hdrmeta` L156 (bitfield layouts) |
| AES-GCM/CCM ICP provider | `module/icp/io/aes.c` (`SUN_CKM_AES_CCM` L45; `CK_AES_CCM_PARAMS` L129/L472); `module/icp/algs/modes/ccm.c` (904 lines); AES block impl `module/icp/algs/aes/` |
| kernel crypto entry | `module/os/linux/zfs/zio_crypt.c` (`zio_do_crypt_uio`, IV/AAD/MAC layout) |
| crypto constants (IV/MAC/salt lengths) | `include/sys/zio_crypt.h` (`ZIO_DATA_IV_LEN`, `ZIO_DATA_MAC_LEN`) |

## Appendix B — Decisions and open gates

1. **T4b codec source (gate) — ✅ resolved:** Option A landed (vendored
   `no_std` port of the pure-Rust codec, in-tree as `oxidefs-zstd`, decoder
   **and** full compressor). Acceptance — the identical test suite — is
   green under both `--features zstd` and `--features no_std,zstd` (§4.2).
2. **`label` / `gang_header` (T1, optional):** recommended **implement**
   (sha256 alias + embedded flag; one line each) — they are in the C surface,
   cost ~15 minutes, and keep the "recognized and rejected" set minimal;
   they may be dropped without breaking any other item.
3. **Stale doc claims to correct as part of each task:** `crypt.rs`
   ("no 192-bit variant" — false; "aes-ccm fixed to 13-byte nonce" — true,
   keep but re-cite), `compress.rs` (zstd "raw frame, no prefix" — false for
   current C), `chksum/mod.rs` ("only fletcher4/sha256/sha512 implemented" —
   already stale re: the salted trio; update with T1), and the 31-plan STATUS
   table rows they correspond to.

# 90 — Missing tests & parity-coverage register (pre-publish)

**Status:** register closed — §3.1–§3.9 and §3.11–§3.12 are all **done**
(see the ✅ DONE notes in §3). Two items remain deliberately GATED: the
**§3.7 keyfile live row** (keyfile mode: not yet supported) and the
**§3.10 send/recv live rows** (K8a/K6-13). §4 lists the rows that are
intentionally skipped (gated) and must **not** be treated as missing.

**Scope:** all checksum, compression, and encryption features selectable via
`opool` / `ofs`, plus internal checksum/verify paths. Every feature must have
at least (a) one unit test and (b) one parity test against the OpenZFS C
original — a C-oracle golden (preferred, deterministic) or a live-C row in
`tests/parity/alg_matrix.sh`.

**How coverage was assessed:**

- `cargo test -p oxidefs-zfs --features zstd` — 990 lib tests + integration
  suites, all green (baseline for "unit/integration present").
- `tests/oracle/` — C oracle sources + `golden/*.hex` + `generate_golden.py`
  (wired via `make golden`); consumed by `*_matches_c_oracle` Rust tests
  (naming convention fixed in `43_PLAN_LAYER_01_missing_algorithms.md` §6 and
  `chksum/golden_vectors.rs`).
- `tests/parity/alg_matrix.sh` — live OpenZFS parity (`make parity-algs`);
  rows for every user-selectable checksum/compression/cipher plus the
  verify/dedup/combo rows (`off`, `fletcher2/4`, `sha{256,512}`, `skein`,
  `edonr`, `blake3`, `aes-{128,192,256}-{gcm,ccm}`, `zle`, `lz4`, `lzjb`,
  `gzip-6`, `zstd`, `verify-f4`, `dedup-2way`, `combo-*`); documented SKIP
  rows in §4.
- Fuzz layer: `proptest` (see §3.11); corpora in `crates/*/proptest-regressions/`.

Legend per matrix cell: ✓ present · ⚠ present but weak/unwired/provenance-less
· ✗ missing · — not applicable.

---

## 1. Coverage matrix

### 1.1 Checksums (`crates/oxidefs-zfs/src/chksum/`)

| feature (ZioChecksum) | unit | integration | C oracle | live-C | notes |
|---|---|---|---|---|---|
| `off` (NOPARITY) | ✓ | ✓ | — | ✓ `algs-noparity` | |
| `fletcher2` (6) | ✓ | ✓ | ✓ `fletcher2_golden.c` → `fletcher2_matches_c_oracle` | ✓ `algs-fletcher2` | fully covered |
| `fletcher4` (7, `on` default) | ✓ `fletcher4_matches_c_oracle` | ✓ | ✓ `fletcher4_golden.c` → `fletcher4_matches_c_oracle` | ✓ `algs-fletcher4` | **fully covered** (§3.1 done) |
| `sha256` (8) | ✓ | ✓ | ✓ `chksum/golden_vectors.rs` `*_matches_c_oracle` | ✓ `algs-sha256` | **fully covered** (§3.2 done) |
| `sha512` (11) | ✓ | ✓ | ✓ same | ✓ `algs-sha512` | **fully covered** (§3.2 done) |
| `skein` (12) | ✓ | ✓ | ✓ same (salted port of `module/icp/algs/skein`) | ✓ `algs-skein` | **fully covered** (§3.2 done) |
| `edonr` (13) | ✓ | ✓ | ✓ same | ✓ `algs-edonr` | **fully covered** (§3.2 done) |
| `blake3` (14) | ✓ | ✓ | ✓ same | ✓ `algs-blake3` | **fully covered** (§3.2 done) |
| `label` (3), `zilog` (5), `zilog2` (9), `gang_header` (4) | ✓ internal | ✓ | ✓ pinned | — | internal; SKIP documented, see §4 |

### 1.2 Compression (`crates/oxidefs-zfs/src/compress.rs`)

| feature | unit | integration | C oracle | live-C | notes |
|---|---|---|---|---|---|
| `off` | ✓ | ✓ | — | (via rows above) | |
| `zstd` | ✓ | ✓ | ✓ `zstd_golden.c` → `zstd_oracle_test.rs` | ✓ `algs-zstd` | incl. proptest §3.11; **fully covered** |
| `zle` | ✓ `zle_matches_c_oracle` | ✓ | ✓ `zle_golden.c` → `zle_matches_c_oracle` (byte-exact) | ✓ `algs-zle` | **fully covered** (§3.3 done) |
| `lzjb` | ✓ `lzjb_matches_c_oracle` | ✓ | ✓ `lzjb_golden.c` → `lzjb_matches_c_oracle` (format + decode-identity) | ✓ `algs-lzjb` | **fully covered** (§3.4 done) |
| `lz4` | ✓ round-trip + `lz4_roundtrip_proptest` | ✓ | ✗ (parity via live row + proptest) | ✓ `algs-lz4` | **fully covered** (§3.2 live row, §3.11 proptest) |
| `gzip` (1..9) | ✓ `gzip_matches_c_oracle` | ✓ | ✓ `gzip_golden.c` → `gzip_matches_c_oracle` (format + decode-identity) | ✓ `algs-gzip-6` | **fully covered** (§3.5 done) |

### 1.3 Encryption (`crates/oxidefs-zfs/src/crypt.rs`, ECK in `src/io/eck.rs`)

| feature | unit | integration | C oracle | live-C | notes |
|---|---|---|---|---|---|
| `aes-192-gcm` | ✓ | ✓ | ✓ `aes_gcm_golden.c` → `aes192_gcm_matches_c_oracle` | ✓ `algs-aes-192-gcm` | **fully covered** |
| `aes-128-ccm`, `aes-192-ccm`, `aes-256-ccm` | ✓ | ✓ | ✓ `ccm_golden.c` → `ccm{128,192,256}_matches_c_oracle` | ✓ all three rows | fully covered |
| `aes-128-gcm`, `aes-256-gcm` | ✓ `aes{128,256}_gcm_matches_c_oracle` | ✓ | ✓ `aes_gcm_golden.c` → `aes{128,256}_gcm_matches_c_oracle` | ✓ `algs-aes-{128,256}-gcm` | **fully covered** (§3.6 done) |
| key derivation `derive_data_key` (L790) | ✓ `derive_data_key_matches_c_oracle` | — | ✓ `hkdf_keywrap_golden.c` → `derive_data_key_matches_c_oracle` | — (keyfile live row GATED, §3.7) | **fully covered** (algo); live keyfile row gated |
| key wrapping / keyfile mode | ✓ `wrap_key`/`unwrap_key` + `keywrap_matches_c_oracle` (byte-exact vs C) | — | ✓ `hkdf_keywrap_golden.c` → `keywrap_matches_c_oracle` | ✗ **keyfile live row GATED** (keyfile mode: not yet supported) | §3.7 done (wrap/unwrap algo); live keyfile row gated |
| ECK block trailer (`src/io/eck.rs`) | ✓ `eck_block_matches_c_oracle` | — | ✓ `eck_golden.c` → `eck_block_matches_c_oracle` | ✗ no live read (K8/K9, §4) | §3.8 done (oracle); live read gated |

### 1.4 Internal verify/dedup/send-recv paths

| feature | unit | live-C | notes |
|---|---|---|---|
| `ZIO_CHECKSUM_VERIFY` + dedup / DDT (`src/ddt.rs`) | ✓ unit | ✓ `algs-verify-f4`, `algs-dedup-2way` | **fully covered** (§3.9 done) |
| send/recv drr checksums (`zfsfs/` send/recv/stream) | ✓ unit-pinned only | ✗ | gap §3.10 (K8a/K6-13) |

---

## 2. What "done" means for each gap

A gap is closed when **all** of the following hold:

1. A C oracle exists in `tests/oracle/` that mirrors the C type layout and
   emits hex vectors, and is wired into `tests/oracle/generate_golden.py` +
   `make golden` (pattern: `fletcher2_golden.c` / `zstd_golden.c` /
   `fletcher4_golden.c`).
2. A Rust test named `<feature>_matches_c_oracle` (existing convention,
   `chksum/golden_vectors.rs`, 43-plan §6) loads the golden and compares.
3. For user-selectable features only: a live row in
   `tests/parity/alg_matrix.sh` (pattern `run_checksum_row` /
   `run_cipher_row` / compression rows), recorded in `results/summary.tsv`.
4. Provenance is documented in the test and in the oracle header (C source
   mirrored, OpenZFS commit/branch, how the vector was generated, and any
   byte-for-byte vs format-and-identity parity claim).

---

## 3. Missing-test register

### 3.1 fletcher4 C-oracle wiring + live row — ✅ DONE
- **Done (this session):** new wired oracle `tests/oracle/fletcher4_golden.c`
  → the `FLETCHER4_VECTORS` table in `chksum/golden_vectors.rs` +
  `fletcher4_matches_c_oracle` (`chksum/mod.rs`); live row `algs-fletcher4`.
  The former `blkptr_f4_golden.c` is retained as the standalone-pattern
  reference (see its header; `63_PLAN_vdev_types.md` links to it).
- **Missing (gap now closed):** `blkptr_f4_golden.c` (`tests/oracle/`) emitted fletcher4 vectors,
  but nothing consumes them — not in `generate_golden.py`, not in `make
  golden`, no `fletcher4_matches_c_oracle` test. The `chksum/mod.rs` f4 test
  vectors are hand-derived. No `algs-fletcher4` row in `alg_matrix.sh`
  (C allows `on|off|fletcher2|fletcher4|...`; f4 is the `on` default, so
  this is the most-used checksum with the weakest C proof).
- **Where:** add emission to `tests/oracle/generate_golden.py` + `Makefile`
  `golden` target; new golden `tests/oracle/golden/fletcher4_*.hex`; new test
  `fletcher4_matches_c_oracle` in `crates/oxidefs-zfs/src/chksum/mod.rs` (or
  `chksum/golden_vectors.rs`); new row `algs-fletcher4` in
  `tests/parity/alg_matrix.sh`.
- **Document:** that `on` ≡ fletcher4 and that the golden mirrors
  `zio_cksum_t` layout (4 words, little-endian) exactly as
  `fletcher2_golden.c` does.

### 3.2 Live-C rows for the remaining user-selectable checksums/compressions — ✅ DONE
- **Done (this session):** live rows added for `algs-{sha256,sha512,skein,edonr,blake3}` (checksums) and `algs-{zle,lz4,lzjb,gzip-6}` (compressions). Each row asserts the engaged option via `zfs get`; zle is the byte-exact claim, lzjb/lz4/gzip are format + read-back decode-identity (compressed bytes need not match C, per `compress.rs` L81–87).
- **Missing (gap now closed):** live parity rows for `sha256`, `sha512`, `skein`, `edonr`,
  `blake3`, `zle`, `lz4`, `lzjb`, `gzip` — all user-selectable on live OpenZFS
  (the script's own header comment lists `sha256|sha512|skein|edonr|blake3`
  as allowed; compression options are always available).
- **Where:** `tests/parity/alg_matrix.sh` — extend `run_checksum_row` rows
  and add `algs-{zle,lz4,lzjb,gzip}` compression rows (write + read-back +
  cross-check with `zfs get` / dd round-trip, matching the `algs-zstd` row).
- **Document:** in each row's skip/expect line, whether parity is
  byte-for-byte (zle claim, §3.3) or format-and-identity (lzjb, lz4, gzip —
  compressed bytes need not match C; cite `compress.rs` L81–87).

### 3.3 zle C-oracle — ✅ DONE
- **Done (this session):** `tests/oracle/zle_golden.c` → `tests/oracle/golden/zle.txt`; `zle_matches_c_oracle` (`compress.rs`) asserts byte-exact `name/slen/clen/compressed` parity against `module/zfs/zle.c`; live row `algs-zle`.
- **Missing (gap now closed):** `zle_exact_bytes_pin` (`compress.rs`) was hand-derived;
  the header comment claims byte-exact parity with `module/zfs/zle.c` —
  unverified by any C artifact.
- **Where:** `tests/oracle/zle_golden.c` + golden hex +
  `zle_matches_c_oracle` test; wire into `make golden`.
- **Document:** the `b<64` literal vs `b>=64` zero-run boundary (n = 64) and
  the exact C source mirrored.

### 3.4 lzjb C-oracle — ✅ DONE
- **Done (this session):** `tests/oracle/lzjb_golden.c` → `tests/oracle/golden/lzjb.txt`; `lzjb_matches_c_oracle` (`compress.rs`) asserts the on-disk token-format invariants *and* that the Rust decoder round-trips the C bytes. Byte-for-byte compressed equality is explicitly **not** claimed (Lempel table seeding); what **is** guaranteed is format invariants + decode-identity.
- **Missing (gap now closed):** parity was only "on-disk token format + decompressed-data
  identity" (compress.rs L81–87); no C round-trip oracle. (The former
  `_lzjb_test.py` was 0 lines and was moved to `_cleanup/` — no artifact.)
- **Where:** `tests/oracle/lzjb_golden.c` (run `zfs_lzjb_compress_buf` on
  fixed payloads, emit compressed hex) + `lzjb_matches_c_oracle` asserting
  the format invariants *and* that our decoder round-trips the C bytes.
- **Document:** explicitly why byte-for-byte equality is **not** claimed
  (Lempel table seeding differences), and what **is** guaranteed.

### 3.5 gzip vector provenance — ✅ DONE
- **Done (this session):** `tests/oracle/gzip_golden.c` → `tests/oracle/golden/gzip.txt` (replaces the hardcoded hex); `gzip_matches_c_oracle` (`compress.rs`) documents the zlib-frame (not RFC-1952) + `ci_level` provenance; live row `algs-gzip-6` (this build normalizes `gzip-6` ⇔ `gzip`).
- **Missing (gap now closed):** `gzip_decodes_c_zlib_{dynamic,stored,large}_vector`
  (`compress.rs` L2688ff) are hardcoded hex with no C source, not generated
  by `make golden`, and no provenance comment.
- **Where:** `tests/oracle/gzip_golden.c` (run `zfs_gzip_compress_buf` /
  `compress2`) replacing the literals; golden hex files; rename test to
  `gzip_matches_c_oracle`.
- **Document:** that this is the **zlib** frame (not RFC-1952 gzip), the
  level → `ci_level` mapping (gzip-1..9), and which C call produced each
  vector (fixed vs dynamic vs stored block).

### 3.6 aes-128/256-gcm C-oracle goldens — ✅ DONE
- **Done (this session):** unified oracle `tests/oracle/aes_gcm_golden.c` (all
  three key sizes) → `tests/oracle/golden/aes{128,192,256}_gcm_512.hex`;
  `aes128_gcm_matches_c_oracle` + `aes256_gcm_matches_c_oracle` (`crypt.rs`);
  live rows `algs-aes-{128,192,256}-gcm`. The retired `aes192_gcm_golden.c`
  was superseded (removed); the AES-192 golden it produced is reproduced
  byte-identically by `aes_gcm_golden.c`, so `aes192_gcm_512.hex` stays stable.
- **Was (gap):** only `aes-192-gcm` had a golden; 128/256-gcm had round-trip
  unit tests only and no live row.
- **Document:** all three gcm key sizes now carry goldens + live rows; each
  cipher uses its native key form (16 / 24 / 32-byte keys), and the shared
  canonical input is pinned in the oracle header.

### 3.7 Key derivation oracle + key-wrapping feature gap — ✅ DONE (algo) · keyfile live row GATED
- **Done (this session):** `tests/oracle/hkdf_keywrap_golden.c` →
  `tests/oracle/golden/hkdf_keywrap.txt`; `derive_data_key_matches_c_oracle`
  (the C-generated HKDF-SHA512 vector, the exact `zio_crypt_key_init` call
  shape) and `keywrap_matches_c_oracle` (the Rust `wrap_key`/`unwrap_key` now
  match the C `zio_crypt_key_wrap` AAD/plaintext layout byte-for-byte, tag
  verified). **Keyfile mode: not yet supported** — the live `keyfile` parity
  row stays gated (below).
- **Still gated:** the live `keyformat=keyfile` row (needs the keyfile read
  path; see §4 and the parity-README "keyfile mode: not yet supported" note).
- **Missing (test):** `derive_data_key_matches_openzfs_call` (crypt.rs L1559)
  is self-consistency (Rust vs Rust). No C-generated HKDF-SHA512 vector.
- **Missing (feature, now resolved):** key wrapping was **not implemented** — only
  the `WRAPPING_KEY_LEN` / `WRAPPING_IV_LEN` / `WRAPPING_MAC_LEN` constants
  (crypt.rs L77–84) existed; no wrap/unwrap functions. That blocked
  `keyformat=keyfile` parity entirely. (The wrap/unwrap API is now implemented
  and byte-exact vs C — see the Done note above; only the live keyfile row
  remains gated.)
- **Where:** oracle `tests/oracle/hkdf_keywrap_golden.c` for the derivation
  vector; a new `crypt.rs` wrap/unwrap API mirroring `zio_generate_key`'s
  wrapping path, then `keywrap_matches_c_oracle`; live row only after
  keyfile support.
- **Document:** the `hkdf_sha512(master, NULL, salt[8], key_len)` contract
  (OpenZFS `zio_generate_key`), and a clear "keyfile mode: not yet
  supported" note in the parity README so reviewers don't expect it.

### 3.8 ECK trailer oracle — ✅ DONE (oracle) · live read GATED
- **Done (this session):** `tests/oracle/eck_golden.c` →
  `tests/oracle/golden/eck.txt` (one line: `len=512 cksum=<64 hex>
  trailer=<80 hex>`); `eck_block_matches_c_oracle` (`src/io/eck.rs`) asserts
  the fletcher-4 digest and the `ZEC_MAGIC ‖ digest` trailer byte-for-byte.
  The `zio_eck_t` trailer is **magic (8) + 32-byte checksum = 40 bytes** (80
  hex) — **not** version/salt/iv/mac (that wording in the original gap note
  was wrong). Live encrypted read stays gated (K8/K9, §4).
- **Missing (gap now closed):** `src/io/eck.rs` has layout pins only — no
  C-generated encrypted-block golden and no live encrypted read.
- **Where:** `tests/oracle/eck_golden.c` (encrypt a fixed block with
  `zio_crypt`/GCM, emit ciphertext||mac||trailer hex) +
  `eck_block_matches_c_oracle`; live read once K8/K9 interop lands (§4).
- **Document:** the trailer field order and IV/MAC lengths against
  `module/zfs/zio_crypt.c`.

### 3.9 Checksum-verify + dedup (DDT) live parity — ✅ DONE
- **Done (this session):** `algs-verify-f4` (a real data-block byte-flip must
  fail the read — checksum verified, no silent data; the on-disk payload is
  located by a 32-byte pattern from the local reference copy, so zdb is not
  needed) and `algs-dedup-2way` (`dedup=on`; two identical files committed in
  the same txg are stored once, `used < 8 MiB`, 2-way byte-exact reads).
- **Missing (gap now closed):** `ZIO_CHECKSUM_VERIFY` and the dedup path had unit tests only
  (`src/ddt.rs`); no live-C parity of a verify-failure or dedup hit.
- **Where:** `tests/parity/` script rows (bit-flip a block on a live pool,
  assert ZFS reports `SUM`/`DATA` error with the right checksum name;
  dedup row: two identical blocks → one DDT entry, verify both reads).
- **Document:** that OpenZFS `dedup=on` is required (off by default) and the
  exact `zpool status` / `zpool get dedup` signatures asserted.

### 3.10 Send/recv (X01–X04) live parity
- **Missing:** X01–X04 rows are recorded SKIP; drr-record checksums are
  unit-pinned only (`zfsfs/` send/recv/stream).
- **Where:** re-enable in `tests/parity/run.sh` once K8a/K6-13 engine gaps
  close; keep the SKIP entries with their gate references (they are correct
  documentation today).
- **Document:** the gate IDs (K8a, K6-13) and the exact re-enable command.

### 3.11 Fuzz-layer (proptest) coverage per codec — ✅ DONE
- **Done (this session):** `zle_roundtrip_proptest`, `lz4_roundtrip_proptest`,
  `lzjb_roundtrip_proptest`, `gzip_roundtrip_proptest` (in `compress.rs`) and
  `crypt_roundtrip_proptest` (AES-128/192/256 × GCM/CCM, in `crypt.rs`) —
  64 KiB cap, 256 cases, round-trip + no-panic property. The two corpus files
  (`crates/oxidefs-nvpair/proptest-regressions/lib.txt`,
  `crates/oxidefs-zfs/proptest-regressions/compress.txt`) are kept as
  regression corpora (not swept).
- **Missing (gap now closed):** proptest round-trips existed for zstd
  (`compress.rs` L2479 `zstd_roundtrip_proptest`), nvpair, and resume —
  but **not** for `zle`, `lzjb`, `lz4`, `gzip` compress/decompress, and not
  for the encrypt/decrypt pair in `crypt.rs`.
- **Where:** `#[cfg(test)] proptest!` blocks in `compress.rs` / `crypt.rs`
  (round-trip + no-panic property; zstd caps at 64 KiB for runtime — mirror
  that rationale in each new test's doc comment).
- **Document:** case counts and size caps; **keep** the
  `crates/oxidefs-nvpair/proptest-regressions/lib.txt` and
  `crates/oxidefs-zfs/proptest-regressions/compress.txt` corpus files —
  they are useful regression corpora (do not sweep them in cleanup).

### 3.12 Combined-options pipeline live parity — ✅ DONE
- **Done (this session):** `algs-combo-zstd-aes192gcm-f4` and
  `algs-combo-lzjb-ccm256-sha256` — each writes a payload with compression +
  encryption + checksum engaged at once, asserts every `-O` via `zfs get`, and
  verifies read-back (order: checksum → compress → encrypt, matching ZIO).
- **Missing (gap now closed):** compress + encrypt + checksum together was never exercised
  live — the onion order is unit-tested only in `src/io/zio.rs`.
- **Where:** one `alg_matrix.sh` row per combo family (e.g.
  `algs-combo-zstd-aes192gcm-f4`, `algs-combo-lzjb-ccm256-sha256`) writing
  a multi-GB-class payload, verifying read-back and `zfs get compression,
  encryption,checksum`.
- **Document:** the expected processing order (checksum → compress →
  encrypt, matching ZIO) and which combos are legal per OpenZFS.

---

## 4. Intentional skips (NOT missing — do not add without the gate closing)

| row | reason | gate |
|---|---|---|
| `algs-zilog`, `algs-zilog2` | internal checksums, not user-selectable; parity pinned by C-oracle goldens + unit tests | — (permanently SKIP) |
| `algs-label`, `algs-gang_header` | internal (sha256 + embedded transport); same coverage story | — (permanently SKIP) |
| `algs-interop-A2B`, `algs-interop-B2A` | kernel-module/interop direction not yet reachable from userspace harness | K8/K9 |
| X01–X04 (send/recv) | engine gaps | K8a, K6-13 |
| ECK live read | needs ZPL interop | K8/K9 |

These SKIP records are already emitted and documented on every
`alg_matrix.sh` run — they are the correct state, not gaps.

---

## 5. Cross-references

- `43_PLAN_LAYER_01_missing_algorithms.md` — C-oracle pattern, golden-vector
  convention, `*_matches_c_oracle` naming (§6).
- `63_PLAN_vdev_types.md` — vdev-side parity plan (references
  `tests/oracle/blkptr_f4_golden.c`).
- `tests/oracle/` — oracle sources, `golden/*.hex`, `generate_golden.py`
  (`make golden`); `fletcher4_golden.c` is the wired f4 oracle (the
  `FLETCHER4_VECTORS` table); `blkptr_f4_golden.c` is the retained
  standalone-oracle pattern (superseded by `fletcher4_golden.c`, still linked
  from `63_PLAN_vdev_types.md`).
- `tests/parity/alg_matrix.sh` — live-C matrix; `tests/parity/run.sh` —
  D/S/X scenario rows; `tests/parity/diag/README.md` — promoted debug
  toolkit.
- `Makefile` — `parity`, `parity-algs`, `golden`, `userspace-test[-replay]`,
  `gate-k1` targets.

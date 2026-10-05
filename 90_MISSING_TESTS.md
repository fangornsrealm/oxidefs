# 90 — Missing tests & parity-coverage register (pre-publish)

**Status:** open register — every item below is a *known, verified* coverage gap,
not a bug report. Items 1–12 are actionable; §4 lists rows that are
intentionally skipped (gated) and must **not** be treated as missing.

**Scope:** all checksum, compression, and encryption features selectable via
`opool` / `ofs`, plus internal checksum/verify paths. Every feature must have
at least (a) one unit test and (b) one parity test against the OpenZFS C
original — a C-oracle golden (preferred, deterministic) or a live-C row in
`tests/parity/alg_matrix.sh`.

**How coverage was assessed:**

- `cargo test -p oxidefs-zfs --features zstd` — 978 lib tests + integration
  suites, all green (baseline for "unit/integration present").
- `tests/oracle/` — C oracle sources + `golden/*.hex` + `generate_golden.py`
  (wired via `make golden`); consumed by `*_matches_c_oracle` Rust tests
  (naming convention fixed in `43_PLAN_LAYER_01_missing_algorithms.md` §6 and
  `chksum/golden_vectors.rs`).
- `tests/parity/alg_matrix.sh` — live OpenZFS parity (`make parity-algs`);
  current rows: `off`, `fletcher2`, `aes-192-gcm`, `aes-{128,192,256}-ccm`,
  `zstd`; documented SKIP rows in §4.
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
| `fletcher4` (7, `on` default) | ✓ (hand-derived vectors) | ✓ | ⚠ `blkptr_f4_golden.c` emits vectors but is **not wired** | ✗ no `algs-fletcher4` row | gaps §3.1 |
| `sha256` (8) | ✓ | ✓ | ✓ `chksum/golden_vectors.rs` `*_matches_c_oracle` | ✗ | gap §3.2 |
| `sha512` (11) | ✓ | ✓ | ✓ same | ✗ | gap §3.2 |
| `skein` (12) | ✓ | ✓ | ✓ same (salted port of `module/icp/algs/skein`) | ✗ | gap §3.2 |
| `edonr` (13) | ✓ | ✓ | ✓ same | ✗ | gap §3.2 |
| `blake3` (14) | ✓ | ✓ | ✓ same | ✗ | gap §3.2 |
| `label` (3), `zilog` (5), `zilog2` (9), `gang_header` (4) | ✓ internal | ✓ | ✓ pinned | — | internal; SKIP documented, see §4 |

### 1.2 Compression (`crates/oxidefs-zfs/src/compress.rs`)

| feature | unit | integration | C oracle | live-C | notes |
|---|---|---|---|---|---|
| `off` | ✓ | ✓ | — | (via rows above) | |
| `zstd` | ✓ | ✓ | ✓ `zstd_golden.c` → `zstd_oracle_test.rs` | ✓ `algs-zstd` | incl. proptest §3.11; **fully covered** |
| `zle` | ✓ `zle_exact_bytes_pin` (hand-derived) | ✓ | ✗ | ✗ no `algs-zle` row | gaps §3.3, §3.2 |
| `lzjb` | ✓ format + decompressed-identity only | ✓ | ✗ | ✗ | gaps §3.4, §3.2 |
| `lz4` | ✓ round-trip | ✓ | ✗ | ✗ | gaps §3.2, §3.11 |
| `gzip` (1..9) | ✓ incl. `gzip_decodes_c_zlib_{dynamic,stored,large}_vector` — **hardcoded hex, no C source, no provenance** | ✓ | ⚠ unwired/unprovenanced | ✗ | gaps §3.5, §3.2 |

### 1.3 Encryption (`crates/oxidefs-zfs/src/crypt.rs`, ECK in `src/io/eck.rs`)

| feature | unit | integration | C oracle | live-C | notes |
|---|---|---|---|---|---|
| `aes-192-gcm` | ✓ | ✓ | ✓ `aes192_gcm_golden.c` → `aes192_gcm_matches_c_oracle` | ✓ `algs-aes-192-gcm` | **fully covered** (sole gcm live row) |
| `aes-128-ccm`, `aes-192-ccm`, `aes-256-ccm` | ✓ | ✓ | ✓ `ccm_golden.c` → `ccm{128,192,256}_matches_c_oracle` | ✓ all three rows | fully covered |
| `aes-128-gcm`, `aes-256-gcm` | ✓ round-trip | ✓ | ✗ no goldens | ✗ no rows | gap §3.6 |
| key derivation `derive_data_key` (L784) | ✓ `derive_data_key_matches_openzfs_call` — **self-consistency only**, not C-generated | — | ✗ | ✗ | gap §3.7 |
| key wrapping / keyfile mode | ✗ **not implemented** (`WRAPPING_*` consts only, L77–84) | — | ✗ | ✗ | feature gap §3.7 |
| ECK block trailer (`src/io/eck.rs`) | ✓ layout pins only | — | ✗ no C oracle | ✗ no live read | gaps §3.8, §4 (K8/K9) |

### 1.4 Internal verify/dedup/send-recv paths

| feature | unit | live-C | notes |
|---|---|---|---|
| `ZIO_CHECKSUM_VERIFY` + dedup / DDT (`src/ddt.rs`) | ✓ unit only | ✗ | gap §3.9 |
| send/recv drr checksums (`zfsfs/` send/recv/stream) | ✓ unit-pinned only | ✗ | gap §3.10 (K8a/K6-13) |

---

## 2. What "done" means for each gap

A gap is closed when **all** of the following hold:

1. A C oracle exists in `tests/oracle/` that mirrors the C type layout and
   emits hex vectors, and is wired into `tests/oracle/generate_golden.py` +
   `make golden` (pattern: `fletcher2_golden.c` / `zstd_golden.c`;
   `blkptr_f4_golden.c` shows the standalone variant to be folded in).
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

### 3.1 fletcher4 C-oracle wiring + live row
- **Missing:** `blkptr_f4_golden.c` (`tests/oracle/`) emits fletcher4 vectors,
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

### 3.2 Live-C rows for the remaining user-selectable checksums/compressions
- **Missing:** live parity rows for `sha256`, `sha512`, `skein`, `edonr`,
  `blake3`, `zle`, `lz4`, `lzjb`, `gzip` — all user-selectable on live OpenZFS
  (the script's own header comment lists `sha256|sha512|skein|edonr|blake3`
  as allowed; compression options are always available).
- **Where:** `tests/parity/alg_matrix.sh` — extend `run_checksum_row` rows
  and add `algs-{zle,lz4,lzjb,gzip}` compression rows (write + read-back +
  cross-check with `zfs get` / dd round-trip, matching the `algs-zstd` row).
- **Document:** in each row's skip/expect line, whether parity is
  byte-for-byte (zle claim, §3.3) or format-and-identity (lzjb, lz4, gzip —
  compressed bytes need not match C; cite `compress.rs` L81–87).

### 3.3 zle C-oracle
- **Missing:** `zle_exact_bytes_pin` (`compress.rs` L2574) is hand-derived;
  the header comment claims byte-exact parity with `module/zfs/zle.c` —
  unverified by any C artifact.
- **Where:** `tests/oracle/zle_golden.c` + golden hex +
  `zle_matches_c_oracle` test; wire into `make golden`.
- **Document:** the `b<64` literal vs `b>=64` zero-run boundary (n = 64) and
  the exact C source mirrored.

### 3.4 lzjb C-oracle
- **Missing:** parity is only "on-disk token format + decompressed-data
  identity" (compress.rs L81–87); no C round-trip oracle. (The former
  `_lzjb_test.py` was 0 lines and was moved to `_cleanup/` — no artifact.)
- **Where:** `tests/oracle/lzjb_golden.c` (run `zfs_lzjb_compress_buf` on
  fixed payloads, emit compressed hex) + `lzjb_matches_c_oracle` asserting
  the format invariants *and* that our decoder round-trips the C bytes.
- **Document:** explicitly why byte-for-byte equality is **not** claimed
  (Lempel table seeding differences), and what **is** guaranteed.

### 3.5 gzip vector provenance
- **Missing:** `gzip_decodes_c_zlib_{dynamic,stored,large}_vector`
  (`compress.rs` L2688ff) are hardcoded hex with no C source, not generated
  by `make golden`, and no provenance comment.
- **Where:** `tests/oracle/gzip_golden.c` (run `zfs_gzip_compress_buf` /
  `compress2`) replacing the literals; golden hex files; rename test to
  `gzip_matches_c_oracle`.
- **Document:** that this is the **zlib** frame (not RFC-1952 gzip), the
  level → `ci_level` mapping (gzip-1..9), and which C call produced each
  vector (fixed vs dynamic vs stored block).

### 3.6 aes-128/256-gcm C-oracle goldens
- **Missing:** only `aes-192-gcm` has a golden (`aes192_gcm_golden.c`);
  128/256-gcm have round-trip unit tests only and no live row.
- **Where:** extend `tests/oracle/aes192_gcm_golden.c` (or new
  `aes_gcm_golden.c`) to all three key sizes → `aes{128,256}_gcm_matches_c_oracle`;
  rows `algs-aes-128-gcm`, `algs-aes-256-gcm` in `alg_matrix.sh`.
- **Document:** why aes-192-gcm is currently the sole gcm live row (raw
  32-byte key prerequisite at `alg_matrix.sh` L16) and that 128/256 need the
  16/32-byte keyform.

### 3.7 Key derivation oracle + key-wrapping feature gap
- **Missing (test):** `derive_data_key_matches_openzfs_call` (crypt.rs L1559)
  is self-consistency (Rust vs Rust). No C-generated HKDF-SHA512 vector.
- **Missing (feature):** key wrapping is **not implemented** — only the
  `WRAPPING_KEY_LEN` / `WRAPPING_IV_LEN` / `WRAPPING_MAC_LEN` constants
  (crypt.rs L77–84) exist; no wrap/unwrap functions. This blocks
  `keyformat=keyfile` parity entirely.
- **Where:** oracle `tests/oracle/hkdf_keywrap_golden.c` for the derivation
  vector; a new `crypt.rs` wrap/unwrap API mirroring `zio_generate_key`'s
  wrapping path, then `keywrap_matches_c_oracle`; live row only after
  keyfile support.
- **Document:** the `hkdf_sha512(master, NULL, salt[8], key_len)` contract
  (OpenZFS `zio_generate_key`), and a clear "keyfile mode: not yet
  supported" note in the parity README so reviewers don't expect it.

### 3.8 ECK trailer oracle
- **Missing:** `src/io/eck.rs` has layout pins only — no C-generated
  encrypted-block golden (trailer: version/salt/iv/mac) and no live
  encrypted read.
- **Where:** `tests/oracle/eck_golden.c` (encrypt a fixed block with
  `zio_crypt`/GCM, emit ciphertext||mac||trailer hex) +
  `eck_block_matches_c_oracle`; live read once K8/K9 interop lands (§4).
- **Document:** the trailer field order and IV/MAC lengths against
  `module/zfs/zio_crypt.c`.

### 3.9 Checksum-verify + dedup (DDT) live parity
- **Missing:** `ZIO_CHECKSUM_VERIFY` and the dedup path have unit tests only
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

### 3.11 Fuzz-layer (proptest) coverage per codec
- **Missing:** proptest round-trips exist for zstd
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

### 3.12 Combined-options pipeline live parity
- **Missing:** compress + encrypt + checksum together is never exercised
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
  (`make golden`); `tests/oracle/blkptr_f4_golden.c` header documents the
  standalone-oracle pattern.
- `tests/parity/alg_matrix.sh` — live-C matrix; `tests/parity/run.sh` —
  D/S/X scenario rows; `tests/parity/diag/README.md` — promoted debug
  toolkit.
- `Makefile` — `parity`, `parity-algs`, `golden`, `userspace-test[-replay]`,
  `gate-k1` targets.

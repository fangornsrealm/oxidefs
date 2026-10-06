# Layer 1 — ZIO: the I/O object model

> One of the 9 layer plans in the ZFS-compatible engine (`PLAN_LAYERS.md`).
> **Build order:** 1 of 9 (bottom — fewest dependencies, most broadly reused).
> **Depends on:** `oxidefs-core` (types, error), `oxidefs-nvpair` (config), the
> `oxidefs-kernel` `BlockIo`/alloc traits (physical I/O), `oxidefs-safe` (locking).
> **Depended on by:** every other layer (ARC, DMU, SPA, ZIL, DSL, ZPL, ZVOL).
> **K-phase gate(s) this unblocks:** P01/P02 (via SPA), and underpins all I/O.
>
> **Scope lens (single + mirror):** ZIO itself is vdev-type *agnostic* — it is the
> request/completion framework. But it must provide the two primitives the mirror
> vdev is built on: **fan-out** (one parent → N children, `vdev_io_start`) and
> **error aggregation** (worst-of, retry/skip, first-success). See §4.3. RAIDZ/draid
> need extra ZIO features (see §2 Deferred) — not here.
>
> **Document status:** this plan has been **updated to reflect the shipped code**
> in `crates/oxidefs-zfs`. The original document read as a pure TODO; that is no
> longer true. §STATUS records what is done vs. what remains; §5 is the crate-reuse
> policy (a direct answer to "port it, reuse a crate, or modify an existing crate?");
> §9 is the ordered roadmap for the remaining gaps. Status legend:
> **✅ implemented · ⏳ planned/next · ➖ deferred (out of single/mirror scope).**

---

## STATUS — implementation at a glance

The `oxidefs-zfs` crate **exists and is green** (160 unit tests + 2 doc-tests pass;
`cargo check --features no_std` compiles, warning-clean). The layer is *complete* and
in fact *ahead of the original plan* on the optional-algorithm axis
(sha256/sha512/lz4/AES-GCM are all wired, not merely "optional"); **zstd** is
additionally wired behind an opt-in, std-only `zstd` feature (the
`zstd-pure-rs` crate is std-only, so it is excluded from the `no_std` build). What is left is:
the **ABI-hardening table test** and the **later SPA interop gate**.

| Area | Original plan | Actual state | Status |
|---|---|---|---|
| fletcher4 | implement (rule #7) | ported scalar reference, `chksum::fletcher4_compute/verify` | ✅ |
| sha256 / sha512 (SHA-512/256) | optional (rule #10) | implemented via `sha2` `no_std` crate | ✅ *(beyond plan)* |
| fletcher2 / zilog / zilog2 / noparity | known, rejected | implemented (T1): **fletcher-2** is a 2-lane parallel checksum over 64-bit words (`chksum::fletcher2_compute[_byteswap]`, C-oracle golden vectors `tests/oracle/fletcher2_golden.c`); **zilog** = fletcher-2 + embedded `ZioEck` trailer; **zilog2** = fletcher-4 + embedded trailer; **noparity** = `abd_checksum_off` (compute → zero digest, verify → inert) | ✅ *(beyond plan)* |
| skein / edonr / blake3 | known, rejected | implemented at the `chksum` level (salted digests ported + C-oracle verified), but the I/O path stores a zero digest for them and the ARC surface (`arc_cksum_needed`) still rejects them — the keyed digests need the pool salt, which is outside the ZIO/ARC data path (recognized, never misread) | ✅ |
| lz4 | optional (rule #10) | implemented via `lz4_flex` (v1 block + 4-byte BE prefix) | ✅ *(beyond plan)* |
| zstd | optional (rule #10) | implemented via `zstd-pure-rs` (OpenZFS's 8-byte header + `ZSTD_f_zstd1_magicless` frame) behind an **opt-in, std-only `zstd` feature** (the crate is std-only, so it never enters the `no_std` build); parity = on-disk format + **decompressed-byte identity** (compressed bytes need not match C zstd), C-oracle verified (`tests/oracle/`) | ✅ *(beyond plan)* |
| zle / lzjb | known, rejected | implemented as pure-Rust ports (no deps, `no_std`-safe) | ✅ *(beyond plan)* |
| gzip | known, rejected | implemented as a pure-Rust port of `module/zfs/gzip.c` (zlib frame: 2-byte header + DEFLATE + adler-32), unconditional/`no_std`-safe; parity = zlib frame format + **decompressed-byte identity** | ✅ *(beyond plan)* |
| AES-128/256-GCM | optional (rule #10) | implemented via `aes-gcm` (12-byte IV, 16-byte MAC) | ✅ *(beyond plan)* |
| AES-192-GCM | known, rejected | implemented (T2) via `aes-gcm`'s generic `AesGcm<aes::Aes192, U12>` (24-byte key; NIST vector + C-oracle golden + pipeline parity — see `43_PLAN_LAYER_01_missing_algorithms.md` §2) | ✅ |
| AES-CCM | known, rejected | implemented (T3) as an in-crate NIST SP 800-38C / RFC 3610 block-structure core over the `aes` crate (12-byte nonce, 16-byte MAC, 32-byte AAD, MAC postfix — the same on-disk layout as GCM; RFC 3610 §8 vector pinned byte-for-byte + self-checking C-oracle golden — see `43_PLAN_LAYER_01_missing_algorithms.md` §3; the `aes-ccm` crate is 13-byte-nonce-locked and was never used) | ✅ |
| HKDF-SHA512 / HMAC-SHA512 key derivation | (implied by crypt) | implemented via `hkdf` + `hmac` + `sha2` | ✅ |
| **encrypt transform wired into the ZIO pipeline** | slot present, rejected | wired: `encrypt_transform` (AES-128/256-GCM, AAD = `auth_buf`, `bp.crypt`, `ZioEck` for embedded, `InvalidTag → BadChecksum`), 8 pipeline tests | ✅ *(beyond plan)* |
| `BlkPtr` / `Dva` dual-rep (raw ↔ safe) | implement | implemented + round-trip tested | ✅ |
| `ZioEck` (embedded checksum trailer) | implement | implemented, 40-byte layout + magic pinned | ✅ |
| `ZioBuf` (buffer, contig + multi-segment) | implement | implemented (the `abd_t` seam: `connect`/`split`/`num_segments`/`is_linear`) | ✅ |
| `Zio` request object + parent/child DAG | implement | implemented (`Zio`, `ZioWaitType`, `ZioExecutor`, `MockExecutor`, `BlockIoExecutor`) | ✅ |
| async / multi-threaded completion (R3) | (SPA scheduler waits on ZIO) | implemented: kernel `Waiter` + `Zio::start` (spawns leaves, parents aggregate via `on_child_done`) + idempotent `complete` + `attach_waiter`, 6 async tests | ✅ |
| error model (`zio_error_t`) + worst-of | implement | implemented (`ZioError` severity rank + `worst_error`) | ✅ |
| `zio_read/write/free/free_sync/claim/rewrite/root/null` | implement | implemented | ✅ |
| `zio_subblock` | implement | implemented | ✅ |
| `zio_push_transform` / `zio_pop_transforms` | implement | implemented | ✅ |
| `zio_read_phys` / `zio_write_phys` / `zio_write_override` | in port list | implemented (full `write_override`: blkptr override + `ZioProp` copies/nopwrite/brtwrite pinning, R11) | ✅ |
| `zio_add_child_first` / `zio_remove_child` / `zio_walk_*` / `zio_unique_parent` | in port list | implemented (bidirectional `zio_link_t` parent/child links) | ✅ |
| `no_std` build | required | works (`--features no_std`), warning-clean (R10 done) | ✅ |
| unit + doc tests | green gate | 160 + 2 (zfs), all pass; +3 kernel `Waiter` tests | ✅ |
| ABI enum tables generated from the C header (K0 W1) | generated-table test | manual value tests (correct, not drift-proof) | ⏳ |
| interop: import on OpenZFS via SPA P01/P02 | later (via SPA) | not started (needs Layer 2) | ⏳ |
| gang I/O (`zio_gang_*`) — multi-copy/raidz grouped writes (R8) | deferred | implemented: classic `zio_gang_set`/`start`/`stop`/`is_active` on the ZIO DAG + per-leg addressing + split/assemble (`io::gang`) | ✅ *(beyond plan)* |
| DDT (dedup table) core (R8) | deferred | implemented: in-memory port of the OpenZFS DDT core over a `no_std` `BTreeMap` (`ddt::Ddt` `lookup`/`insert`/`remove`/`walk`/`stats` + `DdtKey`/`DdtEntry`/`DdtStats`); persistence, dedup-log, quota, histogram deferred | ✅ *(beyond plan)* |
| `abd_t` multi-segment buffer (R8) | deferred | implemented: `ZioBuf` is multi-segment (`connect`/`split`/`num_segments`/`is_linear`) | ✅ *(beyond plan)* |
| BE byte-order conversion | deferred | implemented: `blk_prop` bit-63 `byteorder` on `BlkPtr` + fletcher4/sha512 byteswap variants + eck magic predicate + ZIO dispatch (`chksum`/`io::blkptr`/`io::eck`/`io::zio`), std-thread tested | ✅ *(R7)* |

**Bottom line:** the layer is a *working reference implementation* and already covers
more of the optional-algorithm surface than the original plan required — including the
async completion protocol the SPA will wait on. The remaining
work is narrow and well-scoped (ABI hardening, later interop), and
is itemized in §9.

---

## 0. General rules (this layer)

These are the project-wide ground rules (from `CHANGELOG_SETUP.md` and
`PLAN_LAYERS.md` §4), stated as the **ZIO-specific cut** this layer must satisfy.
Every task in this file is done **test-first**, and the goal is a **correct,
readable reference implementation** — not a fast one. (All rules below are
**satisfied** by the shipped code except where marked.)

1. **Test-driven, reference-first.** Develop strictly by testing (red → green →
   refactor). The aim is a *known-working* reference implementation with tests;
   performance tuning is a later step, only where still needed ("performance be
   damned").
2. **Safe + thread-safe Rust by default.** Prefer **safe Rust** and make it
   **thread-safe** wherever possible (no `unsafe` at the call sites, no `RefCell`,
   no raw mutation of shared state; `Send + Sync` with `oxidefs-safe` /
   `oxidefs-kernel::sync` spinlocks and atomics). `unsafe` is confined to the
   narrow `Send`/`Sync` self-implementations and the `no_std`/kernel boundary,
   and only where unavoidable. (Satisfied: `Zio` is `unsafe impl Send + Sync` with
   every mutable field behind a `Mutex` or atomic — see §4.1.)
3. **`no_std` core.** This code compiles into a Linux kernel module, so it must
   build `no_std`. We may replace C functionality with **pure-Rust crates**, but
   **only crates that support `no_std`** may be used in the kernel module (policy
   in §5). The std build is for unit tests only (in-memory `BlockIo`, K1).
   (Satisfied: `#![cfg_attr(feature = "no_std", no_std)]`; `alloc` for buffers.)
4. **One-to-one, byte-for-byte parity.** OxideFS must prove it is a drop-in
   replacement for ZFS. **Everything read from or written to storage must be
   byte-for-byte identical to OpenZFS (C).** ZIO is the prime candidate — its
   on-disk bytes are the parity target (see §6).
5. **Dual representation: raw (C-ABI) ↔ safe/thread-safe.** Structures that touch
   the disk or the C/kernel API keep a **memory layout identical to the C type**
   (the `raw`/ABI mirror). Everything used *inside* the safe, thread-safe Rust
   code keeps the **safe/thread-safe** form (pointers → atomic-guarded opaque,
   shared state `Send + Sync`). When a value crosses that boundary — or it is
   unclear which side a struct belongs to — implement **`from_raw()` / `to_raw()`**
   to convert between the two. See §4.6.
6. **All ZIO options known; only the necessary implemented.** ZIO carries many
   optional feature axes — **checksums, compression, encryption, byte-order
   conversion**, … . This layer implements the **full option surface** (every enum
   value / registry slot is *known* and representable) but **only implements the
   transforms it needs**. An unimplemented option is *recognized and rejected* with
   OpenZFS-identical behavior — never silently misread.
7. **Checksum = fletcher4 (required); fletcher2/sha256/sha512 (added).**
   **fletcher4 is the one we implement for parity** (OpenZFS pool default).
   It is implemented by a small pure-Rust port (no dependency). **fletcher-2**
   is implemented as a 1:1 port of the C 2-lane (`a0,a1,b0,b1`) algorithm
   (T1 — see `43_PLAN_LAYER_01_missing_algorithms.md`), with `zilog`
   (fletcher-2 + embedded trailer), `zilog2` (fletcher-4 + embedded trailer),
   `label` / `gang_header` (sha256 + embedded trailer) and `noparity`
   (`abd_checksum_off`: zero digest, inert verify). **sha256 / sha512
   (SHA-512/256) are additionally implemented** behind the same thin interface
   via the `sha2` `no_std` crate (rule #10), so pools using those checksums
   also work. See §4.2.
8. **Compression + encryption = implemented where a byte-compatible crate exists
   (or the C routine is small enough to port); otherwise known, not
   implemented.** **lz4** (the OpenZFS pool default) is implemented via
   `lz4_flex`; **zstd** is implemented via `zstd-pure-rs` behind the opt-in,
   **std-only** `zstd` feature (rule #10; when off — e.g. in the `no_std`
   build — it stays recognized-and-rejected); **zle / lzjb** are pure-Rust ports
   of the C routines (no deps, `no_std`-safe); **gzip** is a pure-Rust port of
   `module/zfs/gzip.c` (zlib frame, no deps, `no_std`-safe, unconditional);
   **AES-128/256-GCM** is implemented via `aes-gcm` (plus
   HKDF/HMAC key derivation); **AES-192-GCM** is implemented (T2) via
   `aes-gcm`'s public generic `AesGcm<aes::Aes192, U12>` (the earlier
   "no 192-bit variant" claim was true only of the type aliases).
   **AES-CCM** is implemented (T3) as an in-crate NIST SP 800-38C / RFC 3610
   block-structure core over the `aes` crate (the `aes-ccm` crate is
   13-byte-nonce-locked — it does not match OpenZFS's 12-byte nonce, so it is
   not used). See §4.3.
9. **Little-endian native.** Target **little-endian hosts** (x86_64, aarch64-LE);
   native little-endian is the on-the-wire default. The byte-order field is
   represented (`BlkPtr.byteorder`) and the big-endian/byteswap *conversion*
   path is implemented (R7): a `bp_byteorder` block is checksummed with the
   big-endian variant rather than misread.
10. **Optional tasks for `no_std`-crate-backed features.** Where a **pure-Rust
    `no_std` crate** already implements a ZFS feature, wire it up through the ZFS
    interface (a drop-in once the interface exists). §5 formalizes *how* to decide
    between "use a crate", "port it", and "modify/fork a crate", and §9 lists the
    still-open optional tasks.

---

## 1. Role & stack position

ZIO is the single path through which **all** pool I/O flows. A `zio_t` is a tagged
I/O request with a priority, a checksum spec, a transform pipeline (checksum →
compress → encrypt), a data buffer (an ABT/ABD-style buffer), a target (`blkptr_t`),
a parent/child DAG, and a completion callback. The rest of the engine does not
touch disks; it builds ZIOs and lets the vdev layer (SPA) route them.

Two responsibilities, cleanly separated:

- **The ZIO framework** (this file): request lifecycle, buffer management,
  checksum, compression, encryption transforms, the parent/child DAG, error
  propagation, and the `zio_read`/`zio_write`/`zio_free`/`zio_claim` public API.
- **The physical I/O** (`vdev_io_start`/`vdev_io_done` in `oxidefs-zfs::vdev`):
  turns a ZIO into a `BlockIo` read/write against one leaf. ZIO *calls into* the
  vdev through the **`ZioExecutor`** trait; ZIO does not know whether the leaf is a
  single disk or one leg of a mirror.

```crates/oxidefs-zfs/src/io/mod.rs#L1-20
 dmu/arc/dsl  ──▶  zio_read / zio_write / zio_free / zio_claim
                        │  (parent zio, with checksum + compress + crypt spec)
                        ▼
                 zio_add_child (per vdev)          ◀── SPA vdev layer owns this
                        │
                        ▼
                 ZioExecutor::read/write/flush     ◀── SPA layer (Layer 2) supplies
                        │
                        ▼
                 BlockIo read/write (oxidefs-kernel)  ◀── the disk
```

> **Design note (implemented, deviates from the original §4.1 sketch):** the
> `Zio` request object does **not** store `spa` / `vdev` fields. Instead the
> physical target is abstracted behind the **`ZioExecutor`** trait
> (`read(&Zio)`, `write(&Zio)`, `flush()`), injected at `execute()` time. This is
> *more* faithful to the stated rule "ZIO is vdev-type agnostic" — the leaf target
> is resolved and owned by the SPA layer, not baked into the request. Two
> executors ship with the layer: `MockExecutor` (in-memory, `std`/`alloc` test
> backend) and `BlockIoExecutor` (wraps a `Box<dyn BlockIo>` from the kernel).
> See §4.1.

---

## 2. In-scope (single + mirror) vs. deferred

The **status** column records what is shipped today.

| In scope (needed for single + mirror) | Status | Deferred (not in the single+mirror core) | Status |
|---|---|---|---|
| `zio_t` request object: state, flags, priority, error, callback, private | ✅ | Gang I/O (`zio_gang_*`) — multi-copy/raidz-style grouped writes | ✅ (R8) |
| Parent/child DAG: `add_child`/`add_child_first`/`remove_child`, `walk_parents`/`walk_children`/`unique_parent`, `wait` (execute), `notify` (complete), `inherit_child_errors` | ✅ | `zio_gang_clone` / gang read-repair (raidz only) | ➖ |
| `zio_read` / `zio_write` / `zio_rewrite` / `zio_free` / `zio_free_sync` / `zio_claim` / `zio_read_phys` / `zio_write_phys` / `zio_write_override` (full) | ✅ | full `zio_write_override` (copies/nopwrite/gang aspects) — DDT core landed (R8); the override write path (`ZioProp` pinning) landed (R11) | ✅ (R11) |
| Buffer: `zio_buf_alloc/free`, `ZioBuf` (contig + multi-segment), data copy-out | ✅ | `abd_t` multi-segment (contig + non-contig) — implemented (R8, `ZioBuf::connect`/`split`) | ✅ (R8) |
| Checksum: **fletcher4 + sha256 + sha512 implemented**; full `ZIO_CHECKSUM_*` surface known | ✅ | skein / edonr / blake3 / fletcher4a — recognized, **rejected** (no byte-compatible `no_std` crate yet) | ⏳ |
| Compress: **lz4 + zstd + zle + lzjb + gzip implemented** (zstd behind the std-only `zstd` feature; zle/lzjb/gzip pure-Rust, `no_std`-safe); full `zio_compress` surface known | ✅ | (none — all five algorithms accepted) | — |
| Encrypt: **AES-128/192/256-GCM + AES-128/192/256-CCM primitives + HKDF/HMAC implemented** (AES-192 via the generic `AesGcm<aes::Aes192, U12>`, T2; CCM in-crate per NIST SP 800-38C / RFC 3610 over the `aes` crate, T3); full `zio_encrypt` surface known | ✅ | (none — all ciphers implemented) | — |
| Transform pipeline: `push_transform`/`pop_transforms`, onion Apply/Revert | ✅ | `zio_decompress` as a *named* entry point — landed: `io::api::zio_decompress` (EIO squash, inert-when-failed) + `compress::zio_decompress_data` dispatcher (R11) | ✅ (R11) |
| `subblock` (per-block fan-out + per-block checksum) | ✅ | `zio_wait` on a *specific* child subset (raidz select) | ➖ |
| Error classes (§4.4) so the vdev can retry/skip/repair | ✅ | DDT (dedup table): core `ddt_*` landed (R8, in-memory); ZIO read/write integration — `io::api::zio_dedup` (R11) | ✅ (R8 core) / ✅ (R11 integration) |
| Root I/O (`zio_root`) + null I/O (`zio_null`) | ✅ | Byte-order (BE) conversion path (rule #9) | ✅ (R7) |

**Feature posture (rules #6–#9):** the *full option surface* is known and
recognized — checksums (fletcher4/sha256/sha512 implemented; the rest rejected),
compress (lz4 implemented; the rest rejected), encrypt (AES-128/192/256-GCM
+ AES-128/192/256-CCM implemented, transform wired),
and **byte order** (little-endian native; the big-endian/byteswap conversion
path is implemented — R7, so a `bp_byteorder` block is checksummed with the
big-endian variant). Only the necessary
transforms are implemented; unimplemented ones are rejected, never misread.

The key mirror-coupling: **the parent's completion must support "wait for all
children then aggregate the worst error" and "wait until ≥1 child succeeds then
fail the rest" semantics** (see §4.3). That is the whole of the mirror-relevant ZIO
surface, and it is implemented via `ZioWaitType::{WaitAll, WaitAnyOk}`.

---

## 3. Port list (C → Rust) — with status

Rust home: `oxidefs-zfs::io` (with `::chksum`, `::compress`, `::crypt` submodules) and `oxidefs-zfs::ddt`.
The crate exists in the workspace; these modules are what landed.

```crates/oxidefs-zfs/src/lib.rs#L40-46
module/zfs/zio.c            → oxidefs-zfs::io
  zio_t (struct)              → io::Zio                          ✅
  zio_link_t / zio_child_t    → io::Zio (children + parents: Vec<Arc<Zio>>) ✅
  zio_create / zio_destroy / zio_null / zio_root
                               → io::api::{zio_root, zio_null}     ✅
  zio_read / zio_write / zio_rewrite / zio_write_override
                               → read/write/rewrite ✅ · write_override (full: ZioProp pinning) ✅ (R11)
  zio_free / zio_free_sync / zio_claim
                               → io::api::{zio_free, zio_free_sync, zio_claim} ✅
  zio_read_phys / zio_write_phys
                               → io::api::{zio_read_phys, zio_write_phys} ✅
  zio_add_child(_first) / zio_remove_child
                               → add_child/add_child_first/remove_child ✅
  zio_walk_parents / zio_walk_children / zio_unique_parent
                               → parents()/children()/walk_parents()/walk_children()
                                 /unique_parent() ✅
  zio_wait_for_children / zio_notify_parent / zio_inherit_child_errors
                               → execute()/complete()/inherit_child_errors() ✅
  zio_buf_alloc / zio_buf_free / zio_data_buf_alloc / zio_data_buf_free
                               → io::api::{zio_buf_alloc, zio_buf_free} ✅
  zio_push_transform / zio_pop_transforms / zio_subblock / zio_decompress
                               → zio_push_transform/zio_pop_transforms/zio_subblock ✅
                               → zio_decompress (named entry: io::api::zio_decompress) ✅ (R11)
  zio_eck_t (embedded checksum) → io::ZioEck                      ✅

module/zfs/zio_checksum.c   → oxidefs-zfs::chksum                 ✅
  zio_checksum_compute/verify, zio_checksum_type (ZIO_CHECKSUM_*)

module/zfs/zfs_chksum.c     → oxidefs-zfs::chksum (algorithms)
  fletcher4 (✅, ported); sha256/sha512 (✅, `sha2`);
  fletcher2/zilog/zilog2/noparity/skein/edonr/blake3 (⏳ recognized, rejected)

module/zfs/zio_compress.c   → oxidefs-zfs::compress (dispatch + registry)
  zio_compress_* (dispatch ✅ in transform), registry ✅
  lz4 (✅, `lz4_flex`); zstd (✅, `zstd-pure-rs`, std-only feature); zle (✅ pure-Rust port);
  lzjb (✅ pure-Rust port); gzip (✅, pure-Rust port of module/zfs/gzip.c)

module/zfs/zio_crypt.c      → oxidefs-zfs::crypt
  AES-128/256-GCM (✅, `aes-gcm`), AES-192-GCM (✅, `aes-gcm` generic `AesGcm<aes::Aes192, U12>`, T2),
  HKDF-SHA512/HMAC-SHA512 (✅, `hkdf`/`hmac`)
  AES-128/192/256-CCM (✅, in-crate NIST SP 800-38C / RFC 3610 core over the `aes` crate, T3)
  **wiring the encrypt transform into the ZIO pipeline ✅ (R1)**

include/sys/zio_impl.h      → oxidefs-zfs::io (ZioType, ZioPriority, ZioFlags) ✅
include/sys/zio_checksum.h  → oxidefs-zfs::chksum (ZioChecksum)              ✅
include/sys/fs/zfs.h        → oxidefs-zfs::crypt (ZioCrypt, ZioCryptType)    ✅

module/zfs/ddt.c            → oxidefs-zfs::ddt (in-memory core)                ✅ (R8)
  ddt_key_t / ddt_univ_phys_t → ddt::DdtKey / ddt::DdtEntry
  ddt_lookup / ddt_insert / ddt_remove / ddt_walk / ddt_get_dedup_stats
                               → Ddt::{lookup, insert, remove, walk, stats}  ✅
  (ZAP persistence / dedup-log / quota / histogram — deferred ⏳)

module/zfs/zio.c (gang)     → oxidefs-zfs::io::gang                            ✅ (R8)
  zio_gang_set / zio_gang_start / zio_gang_stop / zio_gang_is_active
                               → Zio::{gang_set, gang_start, gang_stop, gang_is_active} ✅
  (per-leg `GangLeg` split/assemble addressing)
  (zio_gang_clone / zio_gang_assemble / gang_issue — newer design, deferred ⏳)
```

---

## 4. Design

### 4.1 The `Zio` request object

Port `zio_t` to `io::Zio`, keeping the **enum values** of the opcode, priority, and
flag surface ABI-stable (these appear in on-disk structures and kstat/parity
surfaces — treat them as data, not Rust idioms). The **as-implemented** object
(`crates/oxidefs-zfs/src/io/zio.rs`) is:

```crates/oxidefs-zfs/src/io/zio.rs#L148-175
pub struct Zio {
    op: ZioType,                    // Null|Read|Write|Free|Claim|Flush|Trim
    txg: Txg,
    priority: ZioPriority,
    size: AtomicU64,
    offset: AtomicU64,              // physical offset (vdev layer)
    wait_type: AtomicU8,            // ZioWaitType::WaitAll | WaitAnyOk
    bp: Mutex<BlkPtr>,             // target block pointer (offset, size, cksum, compress, crypt)
    data: Mutex<ZioBuf>,           // the I/O payload (see §4.2)
    flags: Mutex<ZioFlags>,
    cksum: Mutex<ZioCksum>,        // computed/verified digest (32 bytes)
    error: Mutex<ZioError>,        // accumulated error (see §4.4)
    done: Mutex<Option<ZioDoneFn>>,
    private: AtomicPtr<u8>,        // layer-private opaque pointer
    transforms: Mutex<Vec<ZioTransform>>,
    children: Mutex<Vec<Arc<Zio>>>,
    outstanding: AtomicUsize,
    done_flag: AtomicBool,
}

unsafe impl Send for Zio {}
unsafe impl Sync for Zio {}
```

**How this differs from the original sketch (and why):** the original §4.1 carried
`spa: Arc<SpaRef>` and `vdev: Option<VdevRef>` *on the request*. The shipped design
removes both: the target is injected via **`ZioExecutor`** at `execute()` time (see
§1 note). This is the cleaner reading of "ZIO is vdev-agnostic" and keeps `Zio`
independent of any SPA type — so the crate genuinely has zero SPA dependency. The
`private` field is an `AtomicPtr<u8>` (opaque, atomic) rather than a bare `*mut u8`,
so the C-visible pointer surface stays raw and the internal use stays safe.

**Invariants (match OpenZFS; all covered by tests):**
- A child inherits the parent's `txg`, `bp` (unless a `rewrite`), and the parent's
  checksum/compress/crypt spec (carried on the shared `BlkPtr`).
- `execute()` blocks (runs to completion) until the children settle; each finishing
  child calls `complete()`, which fires the `done` callback; `inherit_child_errors`
  folds the **worst** error across children; the parent's `done` fires when all are
  in (or immediately on the first OK under `WaitAnyOk`).
- A ZIO with no children is a **root/leaf** (`zio_root` / `zio_null` / `zio_*`).
- `Zio` is `Send + Sync`; the "all children in" counter (`outstanding`) and
  completion flag (`done_flag`) are atomics.

**Execution model (implemented):** `execute(&self, executor)` is the synchronous
"run-to-completion" driver. With children it drives each child in order, aggregating
the worst error, and under `ZioWaitType::WaitAnyOk` it **short-circuits on the first
successful child** (later children are never executed — that is the "fail the rest"
mirror-read semantic). A leaf performs its I/O and runs its transform pipeline
(revert on read, apply on write). This satisfies §4.5's "single-threaded run-to-
completion executor" for tests. The **asynchronous / multi-threaded** completion
path is now implemented too (R3, §9): `Zio::start` fans the leaves out to a caller
`spawn` closure, parents aggregate via `on_child_done` (idempotent `complete`),
and the caller waits on a kernel `Waiter` attached with `attach_waiter`.

### 4.2 Buffer + embedded checksum (`ZioBuf`, `ZioEck`)

- `ZioBuf` = the I/O data buffer, **multi-segment** (the `abd_t` seam): one segment is
  the contiguous case; `connect`/`split` build and carve multi-segment buffers (segments
  are never merged — preserving segmentation is the point). `Deref<[u8]>` / `as_slice`
  cover the linear case (they panic on the multi-segment case); use `segment(i)` /
  `as_flat` there. Provides `copy_from_slice`/`copy_to_slice`, `resize`, `as_slice`.
  The gang reassembly (`io::gang::Zio::gang_assemble`) composes a multi-segment result
  from its legs.
- `ZioEck` (`zio_eck_t`) is the **on-disk embedded checksum** trailer that travels
  with compressed/encrypted/blocked data. Its layout is ABI
  (`[zec_magic u64][zec_cksum 32B]` = 40 bytes, `ZEC_MAGIC =
  0x210da7ab10c7a11`); dual-representation via `from_raw`/`to_raw`; golden-layout
  test pins `size_of == 40` and the magic.
- On write, ZIO computes the checksum over the final data (**fletcher4**, or
  sha256/sha512 per the `blkptr`), records it in `bp`'s checksum. On read, verify.

**Checksum (implemented, rule #7 + #10):**
- **fletcher4** — ported scalar reference (`fletcher_4_scalar_native`): four 64-bit
  accumulators over little-endian 32-bit words. No external dependency.
- **sha256** and **sha512** (SHA-512/256) — via the `sha2` `no_std` crate
  (`default-features = false`). Digests stored in canonical byte order.
- **Interface:** `chksum::fletcher4_compute/verify`, `chksum::sha256_compute/verify`,
  `chksum::sha512_compute/verify`, all returning the shared 32-byte `ZioCksum`
  container — so the ZFS surface is crate-independent.
- **Full surface known, only these implemented:** the `ZIO_CHECKSUM_*` values are all
  present (they appear in `blkptr_t` and must be recognized on read); any value not
  in {fletcher4, sha256, sha512} is **rejected** on the I/O path
  (`checksum_transform` → `ZioError::Io`), never misread. `BlkPtr` stores the raw
  `u8` so *any* on-disk checksum value round-trips byte-identically even when
  unknown (see §4.6).

**Optional tasks (rule #10) — `no_std`-crate-backed checksums (⏳, §9 R4):**
- **skein512 / edonr / blake3 / fletcher4a:** implement only when a **`no_std`**
  crate provides them with byte-for-byte parity (policy §5). Until then: rejected.

### 4.3 Transform pipeline (checksum + lz4 done; encrypt primitives done, slot open) — and the mirror hooks

`zio_push_transform` installs transforms; `zio_pop_transforms` runs them in reverse
on the way back (onion order: apply in push order, revert in reverse). The **option
surface is complete**; the implemented transforms today are:

- **checksum — implemented (fletcher4 / sha256 / sha512):** applied on write over
  the final data, verified on read. ✅
- **compress — implemented (lz4):** on the write path `lz4_transform(Apply)`
  compresses, stores the block only if it saves ≥ 12.5% (else stores uncompressed
  and clears `bp.compress` to `Off`), sets `lsize`/`psize`; on the read path
  `lz4_transform(Revert)` decompresses to exactly `lsize`, mapping a corrupt block
  to `ZioError::Io` (OpenZFS `zfs_lz4_decompress_buf` → `EIO`). The on-disk form is
  the OpenZFS `zfs_lz4_compress_buf` layout (4-byte BE payload length + LZ4 v1 block
  payload). ✅
- **encrypt — implemented (AES-128/256-GCM):** `crypt::` provides
  `aes_gcm_encrypt`/`aes_gcm_decrypt` (12-byte IV, 16-byte postfix MAC, AAD = the
  `blkptr_auth_buf_t`) plus `hkdf_sha512`/`derive_data_key`/`hmac_sha512` key
  derivation, and a `CryptoContext`. The ZIO pipeline calls them:
  `apply_transform(ZioTransform::Encrypt, Apply)` → `aes_gcm_encrypt` (sets
  `bp.crypt`/`lsize`/`psize = lsize+16`, emits the `ZioEck` trailer over the
  ciphertext for encrypted embedded blocks) and `Revert` → `aes_gcm_decrypt`
  (verifies the `ZioEck` trailer first; `CryptoError::InvalidTag →
  `ZioError::BadChecksum`). The AAD is caller-attached (`CryptoContext.aad`,
  built from `BlkPtr::auth_buf()` with the plaintext checksum in place), binding
  the plaintext checksum — plus the portable `blk_prop` — to the ciphertext.
  `On`/`Inherit` resolve to `ZIO_CRYPT_ON_VALUE` (AES-256-GCM); AES-128/192/256-GCM
  are implemented (AES-192 via the generic alias, T2); AES-128/192/256-CCM is
  implemented (T3, in-crate NIST SP 800-38C / RFC 3610 core over the `aes` crate).
  10 pipeline tests (round-trips, bit-flip,
  AAD/IV tamper, AES-128, AES-192 round-trip + tamper/wrong-key,
  embedded `ZioEck`, no-context). ✅
- **zstd — implemented** (rule #10, via `zstd-pure-rs` behind the opt-in, std-only
  `zstd` feature; OpenZFS's 8-byte header (`c_len` BE + `raw_version_level` BE)
  + `ZSTD_f_zstd1_magicless` frame per `zfs_zstd_compress_impl`/
  `zfs_zstd_decompress_level_buf`, C-oracle verified in `tests/oracle/`;
  parity is decompressed-data byte-for-byte identity, not compressed-bytes): the
  transform slot resolves the `bp.compress` value and compresses on `Apply` /
  decompresses on `Revert`; when the feature is off it stays recognized-and-rejected.
  ✅
- **zle / lzjb — implemented** (pure-Rust ports of the OpenZFS C routines, no
  dependency, `no_std`-safe, unconditional): the transform slot resolves the
  `bp.compress` value and compresses on `Apply` / decompresses on `Revert`;
  genuinely-unsupported algorithms still rejected with OpenZFS-identical
  behavior. During verification two hand-port decoder bugs were found (via a
  token-dump diff against a reference decoder) and fixed, regression-pinned:
  `lzjb_decompress` must advance the copy source (`*dst++ = *cpy++` in C), and
  `zle_decompress` must advance the source past a literal run. ✅
- **gzip — implemented** (rule #10, pure-Rust port of `module/zfs/gzip.c`;
  the zlib `compress2`/`uncompress` frame — not RFC-1952 `GzEncoder` —
  matching `zfs_gzip_compress_buf`; unconditional, `no_std`-safe). ✅

`subblock` splits a large buffer into blocksize-sized child ZIOs (each checksummed
independently) — this is how a `dmu_write` of N KiB becomes blocksize-aligned
on-disk writes. In scope (per-block checksums need it) and independent of
compression. ✅

**Mirror-relevant ZIO surface (the only mirror-specific thing in this layer):**

1. **Fan-out:** `vdev_io_start` (SPA layer) calls `add_child` once per mirror child.
   A parent has N children and completes when all report in. ✅
2. **Error aggregation:** `inherit_child_errors` takes the **worst** error class
   across children. For a mirror *read*, the parent completes on the **first** good
   child then drops the rest — `execute()` with `ZioWaitType::WaitAnyOk` + the
   short-circuit. ✅
3. **Rewrite/claim:** mirror scrub/repair (K7) uses `zio_rewrite` (write carrying
   `ZIO_FLAG_IO_REWRITE`) and `zio_claim` (re-own space). Both present; their
   *policy* lives in SPA. ✅

**Optional tasks (rule #10) — crate-backed transforms (compression all ✅; encryption: AES-GCM 128/192/256 ✅, AES-CCM 128/192/256 ✅ (T3, in-crate); §9 R4–R6):**
- **zstd:** implemented (✅) behind the opt-in, std-only `zstd` feature via
  `zstd-pure-rs` (OpenZFS 8-byte header + `ZSTD_f_zstd1_magicless` frame,
  decompressed-data parity, C-oracle verified); stays
  recognized-and-rejected when the feature is off (e.g. the `no_std` build). §9 R5.
- **zle / lzjb:** implemented (✅) as pure-Rust ports (no deps, `no_std`-safe);
  round-trip, corrupt-block, and determinism tests. §9 R5.
- **gzip:** implemented (✅) as a pure-Rust port of `module/zfs/gzip.c`
  (zlib frame, no deps, `no_std`-safe). §9 R5.
- **encryption (AES-CCM):** implemented (T3) as an in-crate NIST SP 800-38C /
  RFC 3610 block-structure core over the `aes` crate — the `aes-ccm` crate is
  13-byte-nonce-locked (OpenZFS uses a 12-byte nonce), so it was never used.
  (AES-192-GCM is already implemented, T2, via the generic `AesGcm` alias.)

### 4.4 Error model (the mirror's retry/skip/repair depends on this) — ✅

`ZioError` (in `io/error.rs`) is the classifiable `zio_error_t` with a **strict
severity rank** used by `worst_error` / `worst_error_all`:

| rank | class(es) | Mirror/repair reaction (SPA layer) |
|---|---|---|
| 0 | `Ok` | — |
| 1 | `Redacted`, `BadChecksum` | use the *other* leg; log + count; repair (K7) |
| 3 | `Io`, `Again`, `Intr`, `NoMem` | retry (bounded), then fail |
| 5 | `Faulted`, `NoXio`, `NameTooLong`, `NoDev`, `Stale` | fail this leg, promote the other; `vdev_fault` / skip |

`ZioError` also provides `is_retryable`, `to_errno`, `to_oxidefs_error` (maps to
`oxidefs_core::Error`), `from_blockio_error` (maps a kernel `BlockIoError` to a
class), and a `name()` (the `E_*` symbol). `Ord`/`PartialOrd` are defined by rank.

**Invariants (unit-tested, all passing):**
- `inherit_child_errors` returns the worst class (strict ordering pinned).
- `ZIO_WAIT_ANY_OK` returns the moment ≥1 child is `Ok` and drops the rest.
- Checksum verify fails on a single-bit flip (fletcher4 **and** sha256/sha512) —
  deterministic → `E_BADCKSUM`.
- `subblock` of 128 KiB at 128 KiB = 1 child; at 16 KiB = 8 children.
- compress round-trip: `decompress(compress(x)) == x` (lz4); an incompressible
  block is stored uncompressed (the `bp.compress` flag is cleared).

### 4.5 no_std + threads — ✅

- `Zio` is `no_std`-friendly; the `done` callback is a `fn(&Zio, *mut u8)` that runs
  on whichever context completes the child. DAG manipulation is guarded by
  `oxidefs-kernel::sync` (spinlocks) + atomics; the "all children in" counter
  (`outstanding`) and `done_flag` are atomic.
- The **asynchronous completion protocol** (R3) is implemented: a kernel
  `oxidefs_kernel::sync::Waiter` (atomic flag, `wake`/`is_ready`/`wait`) is the
  scheduler the SPA waits on. `Zio::start(zio, &spawn)` hands every leaf to a
  caller `spawn` closure (thread pool / taskq / kernel worker — the caller's
  choice); each parent is armed and completes on whichever worker finishes its
  last (`WAIT_ALL`) or first successful (`WAIT_ANY_OK`) child via `on_child_done`,
  waking the DAG toward the root. `complete` is idempotent (first completion
  wins), so racing legs are race-free. `attach_waiter` closes the
  attach-vs-complete race. The synchronous `execute()` path is unchanged.
- For **std unit tests**, the synchronous in-memory backends (`MockExecutor`, and a
  `MemBlockIo` `BlockIo` in the API tests) plus the "run to completion" `execute()`
  make the DAG/error logic fully testable without a kernel; the async protocol is
  tested with real OS threads (one per leaf) against the same in-memory backend.

### 4.6 Dual representation: raw (C-ABI) ↔ safe/thread-safe — ✅

Every on-disk struct has a `#[repr(C)]` **raw** mirror with the exact C layout, and a
**safe** view bridged by `from_raw` / `to_raw` (+ `From` both ways):

- **`DvaRaw` ↔ `Dva`** — `dva_t` (two `u64` words; `asize`/`vdev`/`offset`/`gang`
  bit-packed). Round-trip tested.
- **`BlkPtrRaw` ↔ `BlkPtr`** — `blkptr_t` (128 bytes: `blk_dva[3]`, `blk_prop`,
  `blk_prop2`, `blk_pad`, `blk_birth_word[2]`, `blk_fill`, `blk_cksum`). The safe
  view stores the *decoded* fields, and the option-valued fields (`compress`,
  `checksum`, `type`, `level`) as **raw `u8`** so any on-disk value round-trips
  byte-identically (an out-of-range value decodes to `None` via the typed accessor
  but is preserved exactly). The `blk_prop` bit-field layout is documented in the
  module and pinned by a full-surface round-trip test including an unknown checksum.
- **`ZioEckRaw` ↔ `ZioEck`** — the 40-byte embedded-checksum trailer.

**Bridge invariant (unit-tested):** `X::from_raw(x.to_raw()) == x` for `Dva`,
`BlkPtr`, and `ZioEck`, and the raw layout is pinned by size + field-offset checks
(the `blkptr`/`eck` golden-layout tests) — the raw form round-trips without changing
a single byte. `unsafe` is confined to the `Send`/`Sync` self-implementations and
the `AtomicPtr` (`private`) seam.

---

## 5. Crate-reuse policy — "port it, reuse a crate, or modify a crate?"

This section is the decision rule for rules #7/#8/#10. **We do not write a full
implementation from scratch when a byte-compatible `no_std` crate already exists** —
that is the whole point of the optional-task model. The decision order, with what we
have already done as the worked examples:

| # | Strategy | When | Worked example (shipped) |
|---|----------|------|---------------------------|
| 1 | **Use an existing `no_std` crate** | A pure-Rust `no_std` (or `std`-feature) crate exists **and** is byte-compatible with OpenZFS on-disk | `sha2` (sha256/sha512), `lz4_flex` (lz4 v1 block), `aes-gcm` (AES-128/256-GCM), `hkdf`+`hmac` (HKDF/HMAC), `zstd-pure-rs` (zstd — std-only, so opt-in behind the `zstd` feature) |
| 2 | **Port the small C routine** | The feature is tiny and self-contained (a few hundred lines), so a port is lower-risk than any dependency (no version/API drift) | `fletcher4` (ported scalar, zero deps), the `BF64_GET` bit helpers (in `blkptr`) |
| 3 | **Vendor + patch a fork** | The crate is actually `core`/`alloc`-only but is **missing** the `no_std` attribute (see the "does it use std?" test below) | (none yet — reserved for §9 R4–R6 candidates) |
| 4 | **Recognize-and-reject** | No crate is byte-compatible or `no_std`-able without pulling in `std` | skein/edonr/blake3 in the I/O path (until the pool salt reaches the ZIO/ARC data path); AES-CCM was in this column until T3 — now implemented in-crate (NIST SP 800-38C / RFC 3610 over the `aes` crate; the `aes-ccm` crate is 13-byte-nonce-locked) |

**Prefer #1, then #2; #3 only with the guard in the box; #4 is the safe floor.**
Every dependency we add must keep `default-features = false` (so the defaults don't
pull `std`/`getrandom`/`rand`), and must sit on one consistent `digest 0.10`
ecosystem so the checksum and key-derivation code compose on a single `sha2`.

### The "does it use std anyway?" test (answering the specific question)

**Yes — a crate that *doesn't advertise* `no_std` but *only* uses `core`/`alloc`
can be made to work, but it must be done as a vendored fork, not a bare
`cargo` dependency, and it has to pass every check in the box:**

- [ ] The crate (and its **transitive** closure) has **no `extern crate std`** and
      no `use std::…` in source.
- [ ] Its `Cargo.toml` has **no `std` in `[dependencies]`** and no default feature
      that enables a `std`-only dep.
- [ ] It is safe to pin with `default-features = false`.

**Why a fork, not a direct dependency:** a crate that is not `#![no_std]`-annotated
still *implicitly links the platform `std`* on a hosted target. That compiles on
`x86_64-unknown-linux-gnu`, but it then **pulls `std`/`libc` into the Linux kernel
module link**, where it fails (the module cannot link libc, and our build targets the
`no_std` environment regardless). So "it never *calls* std" is not sufficient — the
crate must actually *link* without `std`. The robust fix is to **vendor a copy**,
add:

```crates/oxidefs-zfs/…/forked-crate/lib.rs#L1-3
#![cfg_attr(not(feature = "std"), no_std)]
extern crate alloc;
```

pin `default-features = false`, and lock the transitive closure — at which point it
is a first-class `no_std` dependency. If the crate is small and self-contained, a
direct **port** (strategy #2) is even lower-risk than a fork and is what we did for
fletcher4.

**Do NOT** "just depend on it and hope" — that is exactly the class of failure that
breaks the kernel-module build only at link time, where it is expensive to debug.

---

## 6. Binary-compatibility obligations

**The rule (rule #4):** everything ZIO reads from / writes to storage is
**byte-for-byte identical** to OpenZFS (C). Concretely, the on-disk pieces ZIO
touches must byte-match:

1. **`zio_eck_t`** (embedded checksum trailer) — layout pinned (40 bytes, magic
   `0x210da7ab10c7a11`); golden-layout test green. ✅
2. **The checksum digest in `blkptr_t`** (computed here, written by DMU/SPA) —
   **fletcher4** digest bytes must equal OpenZFS's for identical input
   (known-vector + single-bit-flip tests green); **sha256/sha512** digests match
   standard vectors. ✅
3. **`ZIO_CHECKSUM_*` / `zio_compress` / `zio_encrypt` enum values** used in
   `blkptr_t` fields — must match the C enum exactly (ABI); value tests green for
   checksum, compress, crypt, `ZioType`, `ZioPriority`, and the `ZioFlags` bit
   positions. ✅ — **hardened (T5#3):** the hand-written value pins are now backed
   by the C-generated `data/zio-enum-tables.json`, pinned by
   `tests/abi/enum_tables_test.rs` (`make check-data` is the freshness hook)
4. **`blkptr_t` / `dva_t` bit-field layout** — `from_raw`/`to_raw` round-trip +
   full-surface (incl. unknown-checksum preservation) tests green. ✅
5. **Byte order** — little-endian native (rule #9); the byte-order field
   (`blk_prop` bit 63) round-trips and the big-endian/byteswap conversion path is
   implemented (R7: `should_byteswap` + fletcher4/sha512 byteswap variants). ✅

The raw C-ABI mirror (§4.6) is what is written; the `from_raw`/`to_raw` pair is
unit-tested to round-trip without changing a byte.

---

## 7. Checking (green gate)

**Currently green (the layer is done for these):**
1. **Unit tests (std, in-memory backend) all green — 160 unit + 2 doc-tests pass:**
   - checksum: **fletcher4** compute+verify + single-bit-flip detection;
     **sha256**/**sha512** round-trips + bit-flip. ✅
   - **dual-rep round-trip (rule #5):** `Dva`/`BlkPtr`/`ZioEck` `from_raw(&x.to_raw())
     == x` + layout pins. ✅
   - **unknown-checksum rejection:** a `blkptr` naming an unimplemented checksum is
     recognized and rejected — not misread (preserved raw). ✅
   - **lz4** compress/decompress round-trip + incompressible-stored-uncompressed +
     corrupt-block rejection. ✅
   - **AES-GCM** NIST vectors + round-trip + tamper → invalid tag;
     AES-192-GCM NIST + C-oracle golden + pipeline round-trip/tamper (T2);
     **AES-CCM** RFC 3610 §8 vector byte-for-byte + C-oracle golden +
     pipeline round-trips/tamper (T3);
     HKDF-SHA512 (RFC 5869) + HMAC-SHA512 vectors. ✅
   - `subblock` split counts at 16 KiB/128 KiB/32 KiB (per-block checksums). ✅
   - DAG: parent with N children completes when all report in; `WaitAnyOk` returns
     on first success and drops losers; `inherit_child_errors` picks worst. ✅
   - `zio_read`/`zio_write`/`zio_free`/`zio_free_sync`/`zio_claim`/`zio_rewrite`
     against the `BlockIo` backend; data lands byte-identical (round-trip); a
     corrupted read → `E_BADCKSUM`. ✅
   - `zio_root` / `zio_null` synchronous completion. ✅
2. **`no_std` build compiles** (`cargo check --features no_std`), warning-clean. ✅ (R10 done)
3. **ABI value tests** for all enums + flags green. ✅

**Still pending (gate close-out):**
4. **ABI hardening:** replace the hand-written value tests with a **generated table
   from the C header** (K0 W1 style) so the values cannot drift; ✅ **done (T5#3):**
   `oxidefs-analyze` emits `data/zio-enum-tables.json`, pinned by
   `tests/abi/enum_tables_test.rs` (the remaining **live cross-check** of a
   fletcher4/sha256 digest against an OpenZFS pool is the interop item, ⏳,
   gated on Layer 2). (§9 R9)
5. **Interop (later, via SPA P01/P02):** a pool created here imports on OpenZFS and
   reads back identical data — proving the checksum/compress **on-disk** bytes are
   OpenZFS-compatible. Gated on Layer 2. ⏳
6. **Encrypt through the pipeline:** an encrypted block writes/reads correctly via
   `execute()` (tamper → `E_BADCKSUM`). ✅ (done — §9 R1; 8 tests in
   `io::zio::tests`) 

**Harness IDs exercised (via SPA):** P01 (single create) and P02 (mirror create)
read/write the pool, so every ZIO read/write/compress/checksum/encrypt path is
covered once SPA lands.

---

## 8. Risks & mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| `abd_t` multi-segment I/O | some real pools use non-contig buffers | **Implemented (R8):** `ZioBuf` is multi-segment (`connect`/`split`/`num_segments`/`is_linear`); gang reassembly (`io::gang`) composes a multi-segment buffer from its legs. |
| Error-class ordering wrong | mirror picks the wrong leg to trust | Ordering pinned in unit tests + `worst_error` fold; cross-checked against `zio_inherit_child_errors`; the mirror gate (P02 + K7 P07) exercises corrupt-leg repair. |
| `blkptr_t` / `zio_eck_t` layout drift | silent mismatch vs OpenZFS | Round-trip + layout tests now; **hardened by a C-header-generated table** (§9 R9) + a live cross-check on a shared pool. |
| Threading / lock-free DAG in `no_std` | deadlock / use-after-free on cancel | All state under spinlocks + atomics; the `WaitAnyOk` short-circuit path is std-tested; the async path (R3) is implemented — event-driven aggregation via `Waiter` + `on_child_done` — and std-thread tested. |
| Transform ordering (checksum vs compress vs encrypt) | verify against wrong data | Onion order (apply push-order, revert reverse-order); the stored checksum is over the *final* data; compress is a transport layer. lz4 round-trip and the encrypt pipeline (checksum over plaintext, `ZioEck` over ciphertext) are both tested. |
| `no_std` crate availability / parity | parity for sha256/encrypt blocked if no byte-compatible `no_std` crate | **Policy §5:** prefer existing crates (done), else port (done for fletcher4), else a vetted fork, else reject. CCM implemented in-crate (T3 — NIST SP 800-38C / RFC 3610 over the `aes` crate; the `aes-ccm` crate is 13-byte-nonce-locked); AES-192-GCM unblocked by T2 — the `aes-gcm` crate had the cipher all along; the "no 192-bit variant" claim was stale, true only of the type aliases. |
| Depending on a crate that *links* `std` even if it never *calls* it | kernel-module link failure only at link time | The "does it use std?" test in §5: vendor+patch as a fork with `#![no_std]`, or port; never a bare `cargo` dep on a non-`no_std` crate. |

---

## 9. Roadmap for the remaining gaps (ordered)

Ordered by value-to-risk; each item is scoped to land cleanly on the current code.

**R1 — Wire the encrypt transform into the ZIO pipeline (✅ done).**
The crypto primitives already existed and are NIST-verified (`crypt::aes_gcm_*`,
`CryptoContext`, `hkdf_sha512`/`derive_data_key`/`hmac_sha512`); the loop is now
closed:
- `CryptoContext` (key/IV/AAD) slot on the ZIO: `Zio::crypto()` / `Zio::set_crypto()`
  (the AAD is caller-built from `BlkPtr::auth_buf()` — the 32-byte
  `blkptr_auth_buf_t` — with the plaintext checksum already in the bp);
- `apply_transform(ZioTransform::Encrypt, Apply)` → `aes_gcm_encrypt` and
  `Revert` → `aes_gcm_decrypt` (`Zio::encrypt_transform`);
- `bp.crypt` set on the blkptr; `lsize`/`psize` (`psize = lsize + 16`); the
  `ZioEck` trailer (`Zio::eck()` / `Zio::set_eck()`) emitted over the ciphertext
  for encrypted embedded blocks and verified before decrypting;
  `CryptoError::InvalidTag → ZioError::BadChecksum`; AES-192-GCM implemented
  in T2 (generic `AesGcm<aes::Aes192, U12>`); AES-128/192/256-CCM implemented
  in T3 (in-crate NIST SP 800-38C / RFC 3610 core over the `aes` crate).
- **Tests (8, all in `io::zio::tests`, all green):** AES-256-GCM encrypted
  write→read round-trip through `execute()` (ciphertext ≠ plaintext on the
  device, `bp.crypt` set, checksum over the plaintext); a single-bit flip →
  `E_BADCKSUM`; AAD/IV tamper → invalid tag
  (`E_BADCKSUM`); AES-128-GCM round-trip; AES-192-GCM round-trip +
  tamper/wrong-key rejection (T2); embedded block → valid `ZioEck` over
  the ciphertext + stale trailer → `E_BADCKSUM`; `bp.crypt` with no context →
  `E_IO`. (T3 added the CCM pipeline round-trips/tamper per key size in
  `crypt.rs`.)

**R2 — Add the missing `zio_*` constructor / DAG entry points SPA will call (✅ done).**
All of them are consumed by the Layer 2 fan-out/repair path, so all landed:
- **Bidirectional DAG links (the C `zio_link_t` pair):** `Zio` now also carries
  `parents: Mutex<Vec<Arc<Zio>>>`; `Zio::add_child(parent, child)` /
  `Zio::add_child_first(parent, child)` register the child plus the reciprocal
  parent link (lock order parent-first/child-second, matching the C `io_lock`
  discipline; self-parenting asserted against; `add_child_first` front-inserts and
  asserts the child has no parent yet, per the C `ASSERT(list_is_empty(...))`);
  `Zio::remove_child(child)` detaches the link on both sides (idempotent;
  decrements the parent's `outstanding` counter only when a link was removed);
- **Traversal:** `Zio::parents()` / `num_parents()` / `walk_parents(F)` /
  `walk_children(F)` (list iteration, as in C) and
  `Zio::unique_parent() -> Arc<Zio>` (panics unless there is exactly one parent,
  mirroring the C `VERIFY3P`);
- **Explicit-offset I/O:** `zio_read_phys(txg, priority, offset, size)` /
  `zio_write_phys(...)` — constructors that set `ZIO_FLAG_PHYSICAL`, for the
  `vdev_label.c` label I/O that Layer 2 owns;
- **`zio_write_override(zio, bp)`** — minimal form: asserts the ZIO is a write and
  installs the blkptr override; the C copies/nopwrite/gang aspects stay deferred
  with DDT (§2/§8);
- `zio_subblock` now takes an owned `Arc<Zio>` and fans out via
  `Zio::add_child` (the kernel `Arc` cannot be a method receiver, so the DAG
  mutators are associated functions, C-style);
- **Tests (10 new, all green):** `add_child_links_both_sides`,
  `add_child_first_prepends_and_requires_no_parent`,
  `remove_child_detaches_both_sides`, `walk_visits_every_parent_and_child`,
  `unique_parent_panics_without_or_with_two_parents`,
  `mirror_retry_replaces_a_failed_child` (drop a failed leg, re-attach a good one,
  re-execute under `WaitAnyOk`), plus `phys_constructors_carry_the_physical_flag`,
  `phys_write_read_roundtrip_via_blockio`, `write_override_sets_the_blkptr`,
  `write_override_requires_a_write_zio`.

**R3 — Asynchronous / multi-threaded completion (✅ done).**
Option (b) landed: the `done` callbacks + `outstanding` counter + `done_flag`
now drive a scheduler the SPA waits on, so a child completing on thread N wakes
the parent on that same thread — no blocking parent driver needed:
- **`oxidefs_kernel::sync::Waiter`** (new, `no_std`): an atomic readiness flag
  with `wake` (idempotent, release) / `is_ready` (acquire) / `wait` (spin) /
  `reset`. This is what the SPA (or any caller) blocks on. 3 kernel tests.
- **Idempotent `Zio::complete`**: `done_flag.swap(true)` makes the first
  completion win and the rest no-ops — which is what keeps racing
  `WAIT_ANY_OK` legs race-free. Once, in this order: record error → fire the
  `done` callback (locks released) → propagate to every parent via
  `on_child_done` → wake the attached `Waiter`.
- **`Zio::on_child_done`** (the async aggregation): under `WAIT_ANY_OK` the
  first successful child completes the parent with `Ok`; under `WAIT_ALL` the
  last child to finish completes it with `inherit_child_errors`. Live only
  while armed by `Zio::start`, so the synchronous `execute()` path is
  untouched.
- **`Zio::start(zio, &spawn)`** (C-style associated function, like
  `Zio::add_child` — the kernel `Arc` can't be a `self` receiver on stable):
  hands every leaf to the caller `spawn` closure (thread pool / taskq /
  kernel worker), arming each parent before any leaf can run.
- **`Zio::attach_waiter`**: stores the `Arc<Waiter>` and re-checks
  `is_complete()` to close the attach-vs-complete race (a double-wake is
  harmless — `wake` is idempotent).
- `remove_child` now only decrements `outstanding` for a still-incomplete
  child (a completed one has already been counted), so the mirror
  retry/repair path stays correct under the async protocol.
- **Tests (6 new, all green, real OS threads × in-memory backend):**
  `async_leaf_completes_and_wakes_waiter`,
  `async_waitall_aggregates_worst_across_workers`,
  `async_wait_any_ok_first_success_wins_over_late_failure`,
  `async_completion_propagates_up_the_dag`,
  `async_parent_done_callback_fires_once`,
  `async_waiter_attached_after_completion_is_woken`.
- SPA now has both models to choose from at the boundary: spawn one task per
  child and join (sync `execute()`), or the event-driven fan-out above.

**R4 — Optional checksums: fletcher4a ✅ / skein512 ✅ / edonr ✅ / blake3 ✅.**
Only via a byte-compatible `no_std` crate (or a small self-contained port for
fletcher4a). Until one lands, they stay recognized-and-rejected. Flip
`ZioChecksum::is_implemented` and add the `checksum_transform` arm when wired.

**R5 — Optional compression: all done (lz4 ✅, zstd ✅, zle ✅, lzjb ✅, gzip ✅).**
**zstd** is **implemented** behind the opt-in, std-only `zstd` feature (via
`zstd-pure-rs`; OpenZFS 8-byte header + `ZSTD_f_zstd1_magicless` frame;
decompressed-data parity, not compressed-bytes parity; C-oracle verified in
`tests/oracle/`) — it stays recognized-and-rejected when the feature is off, e.g. in the
`no_std` build. **zle** and **lzjb** are **implemented** as pure-Rust ports of
the OpenZFS C routines (no deps, `no_std`-safe, unconditional). **gzip** is
**implemented** as a pure-Rust port of the OpenZFS C routines
(`module/zfs/gzip.c`; zlib `compress2`/`uncompress` frame — not RFC-1952 — to
match `zfs_gzip_compress_buf`; no deps, `no_std`-safe, unconditional).
All five are wired behind the same `compress_transform` slot. During
verification two hand-port decoder bugs were found and fixed (regression-pinned
in the test suite): `lzjb_decompress`'s copy loop must advance the copy source,
and `zle_decompress`'s literal branch must advance the source past the run.

**R6 — Optional encryption: AES-192-GCM (✅ implemented, T2) · AES-CCM (✅ implemented, T3).**
AES-192-GCM is implemented via `aes-gcm`'s public generic
`AesGcm<aes::Aes192, U12>` (24-byte key; NIST + C-oracle + pipeline parity —
the earlier "no 192-bit variant" claim was true only of the type aliases).
AES-CCM is implemented (T3) as an in-crate NIST SP 800-38C / RFC 3610
block-structure core over the `aes` crate (12-byte nonce, 16-byte postfix
MAC, 32-byte AAD; RFC 3610 §8 vector byte-for-byte + self-checking C-oracle
golden — see `43_PLAN_LAYER_01_missing_algorithms.md` §3). The `aes-ccm`
crate is fixed to a 13-byte nonce and was never used.

**R7 — Byte-order (BE) conversion path (✅ done).**
Rule #9 pins *native* little-endian as the on-the-wire default, but the
big-endian/byteswap *conversion* path is now implemented so a `bp_byteorder`
block is checksummed correctly on this LE host (rather than silently
misread). It lands on the existing seams without a rewrite:
- **`BlkPtr.byteorder`** (`io::blkptr`, the previously-dropped `blk_prop` bit 63
  / `bp_byteorder`): `from_raw` / `to_raw` now round-trip the bit byte-
  identically, and `should_byteswap()` is `BP_SHOULD_BYTESWAP` on this LE host
  (true ⇔ the block is big-endian-originated). C: `include/sys/spa.h`
  L476 (`BP_GET_BYTEORDER`) / L629-636 (`ZFS_HOST_BYTEORDER`,
  `BP_SHOULD_BYTESWAP`).
- **`chksum` byteswap variants** (pure Rust, `no_std`-safe):
  `fletcher4_compute_byteswap` (port of `fletcher_4_scalar_byteswap`,
  `zfs_fletcher.c` L344), `sha512_compute_byteswap` (port of
  `abd_checksum_sha512_byteswap`, `sha2_zfs.c` L96 = native then `BSWAP_64` the
  four words), `ZioCksum::bswap` and `byteswap_uint64_array` (the
  `ZIO_CHECKSUM_BSWAP` / `byteswap_uint64_array` word swaps, `dmu.c` L2948 /
  `spa_checksum.h` L62). SHA-256 needs **no** variant — C registers the *same*
  function in both table slots (`sha2_zfs.c` L47-79 force canonical BE word
  order), so `sha256_compute` serves both.
- **`io::eck`**: `ZEC_MAGIC_BYTESWAPPED` (= `BSWAP_64(ZEC_MAGIC)`) plus
  `ZioEck::is_byteswapped` / `new_byteswapped` — the "the trailer magic
  encodes the byte order" rule (`zio_checksum_error_impl`, `zio_checksum.c`
  L481-504).
- **`io::zio`**: `cksum_of` / `checksum_transform` / `embedded_cksum` now
  dispatch on `bp.should_byteswap()` (read *before* re-locking `bp`, per the
  non-reentrant spinlock), running the byteswap variant in **both** Apply and
  Revert so a big-endian block round-trips: `byteswap_variant(host_bytes) ≡
  native(stored_bytes)` for fletcher4 and sha512.
- **Deferred (DMU/SPA, Layer 2+):** the full raw-encrypt/dnode *data-swap*
  write path (`dmu_ot_byteswap`, `zp_byteorder`, `zio.c` L5091-5104) — the
  host-LE model here keeps the block bytes host-order and selects the digest
  variant instead; the data-swap itself is the DMU/SPA concern.
- **Tests (12 new, std):** `fletcher4_byteswap_known_vector`,
  `fletcher4_byteswap_cross_impl_invariant`,
  `fletcher4_byteswap_differs_from_native_on_asymmetric_data`,
  `fletcher4_byteswap_verify_bitflip`, `sha512_byteswap_equals_word_swapped_native`,
  `cksum_bswap_is_involution`, `byteswap_uint64_array_involution` (chksum);
  `blkptr_byteorder_bit63_roundtrip` (blkptr); `magic_byteswapped_predicate`
  (eck); `zio_write_read_byteswapped_fletcher4_roundtrip`,
  `zio_write_read_byteswapped_sha512_roundtrip`,
  `zio_read_wrong_byteorder_is_bad_checksum` (zio).

**R8 — `abd_t` multi-segment / DDT / gang I/O (✅ done).**
The `ZioBuf` + `Zio` seams are now in place, and R8 lands on them without a rewrite:
- **`ZioBuf` multi-segment (the `abd_t` seam):** `connect` / `split` / `num_segments` /
  `is_linear` build and carve multi-segment buffers (segments are never merged).
- **Gang I/O** (`io::gang`): the classic `zio_gang_set` / `start` / `stop` / `is_active`
  object model on the existing parent/child DAG, plus per-leg addressing (`GangLeg`,
  `Zio::gang_leg`), data `gang_split` on write and `gang_assemble` on read, and
  worst-of error aggregation in `gang_stop`. Multi-copy and raidz (stripe) leg
  addressing, std-thread tested.
- **DDT core** (`oxidefs-zfs::ddt`): a self-contained, in-memory port of the OpenZFS
  DDT core over a `no_std` `BTreeMap` — `DdtKey` (the `ddt_key_t` checksum + encoded
  property word, byte-compatible `ddk_prop` layout), `DdtEntry` (the
  `ddt_univ_phys_t` DVAs / refcount / birth), and `Ddt` (`lookup` / `insert` /
  `remove` / `walk` / `stats` + `DdtStats`, `DdtInsert`).
- **Deferred (out of this reference impl):** DDT ZAP persistence, the dedup log,
  quota, the histogram; and the newer C gang-block design (`zio_gang_assemble` /
  `gang_issue` / `zio_gang_clone`, gang read-repair). The classic surface above is
  what the single/mirror + DDT/dedup write path build on.

**R9 — ABI hardening (generated table ✅ T5#3; live cross-check ⏳).** Replace the
hand-written enum/flag value tests with a **build-time table generated from the C
header** (K0 W1 style) so the values cannot drift; ✅ **done (T5#3):**
`oxidefs-analyze` (Makefile `analyze`/`check-data`) emits
`data/zio-enum-tables.json` (the three enums with resolved values incl. the
`FUNCTIONS` sentinels, plus both dispatch tables with flags/levels), pinned by
the `tests/abi/enum_tables_test.rs` golden test. The **live cross-check** of a
fletcher4/sha256 digest and an encrypted block against an OpenZFS pool is the
strongest remaining guarantee and the last "done" item before the SPA interop
gate (⏳, gated on Layer 2).

**R10 — Cleanup (✅ done).** Removed the `unused import: Digest` warning under the
`no_std` build in `crypt.rs` — the `no_std` build is now warning-clean.

**R11 — Missing ZIO surface: full `zio_write_override`, `zio_decompress` named
entry, DDT ZIO read/write integration (✅ done).** The three deferred ZIO-layer
features from §2/§3 landed on the existing seams without a rewrite:
- **Full `zio_write_override`** (`io::api`): asserts the ZIO is a write and
  `!brtwrite || !nopwrite` (the C `ASSERT`s, `zio.c` L1399), then pins the full
  `ZioProp` (`io::types::ZioProp` — a `zp_*` subset of C `zio_prop_t`:
  `dedup` / `dedup_verify` / `nopwrite` / `brtwrite` / `copies` /
  `gang_copies`) plus the `bp` override. `dedup` is preserved unless `nopwrite`
  clears it, matching `zp_dedup = nopwrite ? B_FALSE : zp_dedup`.
- **`zio_decompress` named entry point** (`io::api` + `compress`): a new free
  function `compress::zio_decompress_data(compress, block, lsize)` maps each
  `ZioCompress` to its decompressor and squashes `Inherit`/`On`/`Off`/`Empty`/
  `Functions` (the C NULL-decompressor rows) to `ZioError::Io`. The five
  `Revert` transform arms (lz4/zstd/zle/lzjb/gzip) now route through it instead
  of their per-algorithm decompress fns; `zstd` stays `#[cfg(feature = "zstd")]`.
  `io::api::zio_decompress(zio, size)` is the named stage entry: inert if the ZIO
  already errored (mirrors `if (zio->io_error == 0)`), on failure squashes to
  `ZioError::Io` and records it via a new `Zio::set_error` (records a stage
  error without completing — `complete()` remains the completion path), and
  returns a fresh `ZioBuf`. (There is no EINVAL class in `ZioError`; the C
  `EINVAL`/`EIO` rows both squash to `ZioError::Io`.)
- **DDT ZIO read/write integration** (`io::api`): `ZioDedup::{Miss,Hit}` +
  `zio_dedup(zio, ddt)` (the C `zio_ddt_write`, `zio.c` ~L3793): asserts WRITE
  + `BP_GET_DEDUP(bp)`; a **miss** clears `prop.dedup` + `bp.dedup` and returns
  `Miss` (normal write; the new-block insert happens at free via `Ddt::insert`),
  a **hit** fills `bp.blk_dva` from the entry's DVAs (`ddt_bp_fill`) and returns
  `Hit` (write skipped).
- **Tests (all in `io::api::tests`, std, green):** prop-pinning,
  nopwrite-clears-dedup, brtwrite+nopwrite `should_panic`, decompress
  round-trip per algorithm (+ a `zstd`-gated one), Off/corrupt-block → EIO +
  recorded, inert-when-already-failed, and dedup miss-then-hit /
  disabled-miss + two `should_panic` asserts. The `compressible_block` helper
  was fixed so **every** codec (incl. ZLE) saves >12.5% (ZLE stored the all-
  literal `b"OxidFS\x00"` payload uncompressed — the payload now alternates 256
  zero-bytes with a repeated pattern).
- **Gate close-out:** `cargo test -p oxidefs-zfs` 1006 passed / 0 failed;
  `--features zstd` 1027 passed / 0 failed; `--features no_std` warning-clean
  for `oxidefs-zfs` (only the vendored `oxidefs-zstd` crate warns, out of scope).

---

## 10. See also

- `PLAN_LAYERS.md` — stack map, build order, scope lens, `oxidefs-zfs` crate.
- `PLAN_LAYER_02_spa.md` — the consumer of ZIO; owns `vdev_io_start/done` and the
  single/mirror fan-out (consumes R2; drives R3).
- `PLAN_binary_compatibility.md` — method #1 (golden offsets) for `zio_eck_t` and
  the §9 R9 generated-table hardening.
- `PLAN_K0.md` — ABI enum regeneration (W1) that this layer's enums plug into.

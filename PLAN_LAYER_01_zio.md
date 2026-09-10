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

---

## 0. General rules (this layer)

These are the project-wide ground rules (from `CHANGELOG_SETUP.md` and
`PLAN_LAYERS.md` §4), stated as the **ZIO-specific cut** this layer must satisfy.
Every task in this file is done **test-first**, and the goal is a **correct,
readable reference implementation** — not a fast one.

1. **Test-driven, reference-first.** Develop strictly by testing (red → green →
   refactor). The aim is a *known-working* reference implementation with tests;
   performance tuning is a later step, only where still needed ("performance be
   damned").
2. **Safe + thread-safe Rust by default.** Prefer **safe Rust** and make it
   **thread-safe** wherever possible (no `unsafe`, no `RefCell`, no raw mutation of
   shared state; `Send + Sync` with `oxidefs-safe` spinlocks). `unsafe` is confined
   to the narrow C-ABI / `no_std` / kernel boundary, and only where unavoidable.
3. **`no_std` core.** This code compiles into a Linux kernel module, so it must
   build `no_std`. We may replace C functionality with **pure-Rust crates**, but
   **only crates that support `no_std`** may be used in the kernel module. The std
   build is for unit tests only (in-memory `BlockIo`, K1).
4. **One-to-one, byte-for-byte parity.** OxideFS must prove it is a drop-in
   replacement for ZFS. **Everything read from or written to storage must be
   byte-for-byte identical to OpenZFS (C).** ZIO is the prime candidate — its
   on-disk bytes are the parity target (see §5).
5. **Dual representation: raw (C-ABI) ↔ safe/thread-safe.** Structures that touch
   the disk or the C/kernel API keep a **memory layout identical to the C type**
   (the `raw`/ABI mirror). Everything used *inside* the safe, thread-safe Rust
   code keeps the **safe/thread-safe** form (pointers →
   `Option<Arc<Mutex<T>>>`, per `CHANGELOG_SETUP.md`). When a value crosses that
   boundary — or it is unclear which side a struct belongs to — implement
   **`from_raw()` / `to_raw()`** to convert between the two. See §4.6.
6. **All ZIO options known; only the necessary implemented.** ZIO carries many
   optional feature axes — **checksums, compression, encryption, byte-order
   conversion**, … . This layer implements the **full option surface** (every enum
   value / registry slot is *known* and representable) but **only implements the
   transforms it needs**. An unimplemented option is *recognized and rejected* with
   OpenZFS-identical behavior — never silently misread.
7. **Checksum = fletcher4 (implemented now).** We need a checksum, so **fletcher4
   is the one we implement** (OpenZFS pool default; required for parity). Prefer a
   **pure-Rust `no_std` crate** if one is available; otherwise port the small
   fletcher4 routine. Either way, hide it behind a thin **interface** so the ZFS
   call surface doesn't depend on the crate. See §4.2.
8. **Compression + encryption = known, not implemented.** We *know* the
   compression and encryption options (enums/registry present) but do **not**
   implement them now — the transform slot is present and rejects unsupported
   blocks with OpenZFS-identical error text. See §4.3.
9. **Little-endian only (for now).** Target **little-endian hosts** (x86_64,
   aarch64-LE). The byte-order field/option is represented, but no byte-order
   *conversion* path is implemented.
10. **Optional tasks for `no_std`-crate-backed features.** Where a **pure-Rust
    `no_std` crate** already implements a ZFS feature, add an **optional task** to
    wire it up through the ZFS interface (a drop-in once the interface exists).
    See the optional-task lists in §4.2 / §4.3.

---

## 1. Role & stack position

ZIO is the single path through which **all** pool I/O flows. A `zio_t` is a tagged
I/O request with a priority, a checksum spec, a transform pipeline (compress →
checksum → [encrypt, deferred]), a data buffer (an ABT/ABD-style buffer), a target
(`blkptr_t`), a parent/child DAG, and a completion callback. The rest of the engine
does not touch disks; it builds ZIOs and lets the vdev layer (SPA) route them.

Two responsibilities, cleanly separated:

- **The ZIO framework** (this file): request lifecycle, buffer management,
  checksum, compression, transforms, the parent/child DAG, error propagation, and
  the `zio_read`/`zio_write`/`zio_free`/`zio_claim` public API.
- **The physical I/O** (`vdev_io_start`/`vdev_io_done` in `oxidefs-zfs::vdev`):
  turns a ZIO into a `BlockIo` read/write against one leaf. ZIO *calls into* the
  vdev; ZIO does not know whether the leaf is a single disk or one leg of a mirror.

```
 dmu/arc/dsl  ──▶  zio_read / zio_write / zio_free / zio_claim
                        │  (parent zio, with checksum + compress spec)
                        ▼
                 zio_add_child (per vdev)          ◀── SPA vdev layer owns this
                        │
                        ▼
                 vdev_io_start (single | mirror)   ◀── SPA layer (Layer 2)
                        │
                        ▼
                 BlockIo read/write (oxidefs-kernel)  ◀── the disk
```

---

## 2. In-scope (single + mirror) vs. deferred

| In scope (needed for single + mirror) | Deferred (returns unsupported / not built) |
|---|---|
| `zio_t` request object: state, flags, priority, error, callback, private | Gang I/O (`zio_gang_*`) — multi-copy/raidz-style grouped writes |
| Parent/child DAG: `add_child`, `wait_for_children`, `notify_parent`, `inherit_child_errors` | `zio_gang_clone` / gang read-repair (raidz only) |
| `zio_read` / `zio_write` / `zio_rewrite` / `zio_free` / `zio_free_sync` / `zio_claim` | DDT (dedup table) read/write integration (`ddt_*`) |
| Buffer: `zio_buf_alloc/free`, data buffer copy-out, `abd`-equivalent | `abd_t` multi-segment (contig + non-contig) — start contig-only |
| Checksum: **fletcher4 implemented** (via `no_std` crate + interface); full `ZIO_CHECKSUM_*` option surface known (sha256/512, skein, fletcher4a — **not implemented**, rejected) | Encryption (`zio_decrypt`, salt/IV) — option surface known, **not implemented now** (K2 §1.3) |
| Compress: **option surface known** (`zio_compress.c` + `lz4`/`zle`/`zstd` enums/registry) — **not implemented now** (rejected) | — |
| Transform pipeline: `push_transform`/`pop_transforms`, `subblock` — **checksum (fletcher4) only**; compress/encrypt slots present but unimplemented | `zio_decompress` / real compress+encrypt transforms — deferred (optional tasks, §4.3) |
| Error classes (see §4.4) so the vdev can retry/skip/repair | `zio_wait` on a *specific* child subset (raidz select) |
| Root I/O (`zio_root`) + null I/O (`zio_null`) + rewrite | — |

**Feature posture (rules #6–#9):** the *full option surface* is known and
recognized — checksums (fletcher4 implemented; others rejected), compress
(lz4/zle/zstd — rejected), encrypt (AES — rejected), and **byte order (little-endian
only; no conversion path)**. Only the necessary transforms are implemented now;
unimplemented ones are rejected, never misread.

The key mirror-coupling: **`zio_wait_for_children` must support the "wait for all
children then aggregate errors" and "wait until ≥1 child succeeds then fail the
rest" semantics** (see §4.3). That is the whole of the mirror-relevant ZIO surface.

---

## 3. Port list (C → Rust)

```
module/zfs/zio.c            → oxidefs-zfs::io
  zio_t (struct)              → io::Zio (the request object)
  zio_link_t / zio_child_t    → io::ZioLink / child state
  zio_create / zio_destroy / zio_null / zio_root
  zio_read / zio_write / zio_rewrite / zio_write_override
  zio_free / zio_free_sync / zio_claim
  zio_read_phys / zio_write_phys
  zio_add_child(_first) / zio_remove_child
  zio_walk_parents / zio_walk_children / zio_unique_parent
  zio_wait_for_children / zio_notify_parent / zio_inherit_child_errors
  zio_buf_alloc / zio_buf_free / zio_data_buf_alloc / zio_data_buf_free
  zio_push_transform / zio_pop_transforms / zio_subblock / zio_decompress
  zio_eck_t (embedded checksum) → io::ZioEck (see §4.2)

module/zfs/zio_checksum.c   → oxidefs-zfs::chksum
  zio_checksum_compute / verify, zio_checksum_type (ZIO_CHECKSUM_* enum)

module/zfs/zfs_chksum.c     → oxidefs-zfs::chksum (algorithms)
  fletcher4 (IMPLEMENTED — via no_std crate + interface); fletcher4a/sha256/sha512/skein
  (option surface known, not implemented — optional tasks)

module/zfs/zio_compress.c   → oxidefs-zfs::compress (dispatch + registry only)
  zio_compress_* (dispatch), compress_init (registry) — OPTION SURFACE, not implemented

module/zfs/lz4.c            → oxidefs-zfs::compress::lz4 — DEFERRED (optional task)

include/sys/zio_impl.h      → oxidefs-zfs::io (zio_t, zio_flags_t, zio_priority_t,
  zio_error_t, zio_transform_func_t) — exact enum/struct values (ABI)
include/sys/zio_checksum.h  → oxidefs-zfs::chksum (ZIO_CHECKSUM_NONE/FLETCHER4/…)
```

Rust home: `oxidefs-zfs::io` (with `::chksum`, `::compress` submodules). New crate
per `PLAN_LAYERS.md` §6 — ZIO is the first module to land in it.

---

## 4. Design

### 4.1 The `Zio` request object

Port `zio_t` to `io::Zio`, keeping the **enum values** of `zio_flags_t`,
`zio_priority_t`, `zio_error_t`, and the read/write opcodes ABI-stable (these appear
in on-disk structures and kstat/parity surfaces — treat them as data, not as Rust
idioms). Core fields (mirrors `include/sys/zio_impl.h` `zio_t`):

```rust
pub struct Zio {
    pub op: ZioOp,            // ZIO_READ | ZIO_WRITE | ZIO_FREE | ZIO_CLAIM | ZIO_NULL | ZIO_REWRITE
    pub spa: Arc<SpaRef>,     // weak ref to the pool (see §4.5 for no_std/threads)
    pub vdev: Option<VdevRef>,// leaf target (set by vdev layer); None at creation
    pub txg: Txg,
    pub bp: BlkPtr,           // target block pointer (offset, size, checksum, compress)
    pub data: ZioBuf,         // see §4.2
    pub size: u64,
    pub offset: u64,          // physical offset (vdev layer)
    pub priority: ZioPriority,
    pub flags: ZioFlags,      // ZIO_FLAG_IO_RETRY, SKIP, NO_REMAP, NO_FUA, DIO_VERIFY, …
    pub error: io::Result<()>,// accumulated error (see §4.4)
    pub done: Option<ZioDoneFn>,
    pub private: *mut u8,     // layer-private pointer (opaque)
    // DAG
    pub parent: Option<ZioLink>,
    pub children: Vec<ZioLink>,
    pub child_count: u8,      // how many children outstanding
}
```

This `Zio` is the **safe/thread-safe** view (rule #5). The **raw C-ABI**
counterparts (`blkptr_t` / `zio_eck_t`, and any field on a C-visible surface) keep
the C layout, with `from_raw()` / `to_raw()` bridging the two — see §4.6.

**Rules (match OpenZFS invariants — these are testable):**
- A child always inherits the parent's `spa`, `bp` (unless a `rewrite`), and the
  parent's checksum/compress spec.
- `zio_wait_for_children` blocks until `child_count == 0`; each finishing child
  calls `zio_notify_parent`, which does `zio_inherit_child_errors` (worst-error
  wins) and fires the parent's `done` when all are in.
- A ZIO with no parent is a **root** (`zio_root`) — used to batch an operation and
  await completion synchronously.
- Exactly one of `data` (read/write payload) or a `bp`-only op (free/claim) is set.

### 4.2 Buffer + embedded checksum (`ZioBuf`, `ZioEck`)

- `ZioBuf` = MVP: one contiguous allocation (the `abd_t` contiguous case). The
  non-contiguous `abd` (multiple segments) is deferred — none of single/mirror
  needs it. Provide `copy_from/copy_to`, `alloc/free` via `oxidefs-kernel` alloc.
- `ZioEck` (`zio_eck_t`) is the **on-disk embedded checksum** trailer that travels
  with compressed/blocked data. Its exact layout is ABI (`include/sys/zio_checksum.h`);
  it carries checksum type + digest. Golden-offset test it (binary-compat method,
  check #1 style) so it can't drift.
- On write, ZIO computes the checksum over the final data (**fletcher4**), records
  it in `bp`'s checksum + writes `ZioEck` when blocksize ≠ lsize. On read, verify.
  This is where `zfs_chksum` + `zio_checksum` live.

**Checksum — implement fletcher4 via a `no_std` crate + interface (rule #7):**
- The **one checksum we implement** is **fletcher4** (OpenZFS pool default;
  required for parity). Prefer a **pure-Rust `no_std` crate** (a fletcher4/fletcher
  implementation) if one is available in the workspace; otherwise port the small
  fletcher4 routine from `zfs_chksum.c` into a `no_std` module. Either way, hide it
  behind a thin interface so the ZFS surface is crate-independent:
  `chksum::fletcher4_compute(&[u8]) -> [u8; 4]`,
  `chksum::fletcher4_verify(&[u8], &[u8; 4]) -> bool`, consumed by
  `zio_checksum_compute` / `zio_checksum_verify`.
- The **full option surface is known, only fletcher4 implemented**: the
  `ZIO_CHECKSUM_{NONE,FLETCHER4,FLETCHER4A,SHA256,SHA512,SKEIN512,…}` values are
  present (they appear in `blkptr_t` and must be recognized on read), but any value
  other than fletcher4 is **rejected** with OpenZFS-identical text (never misread).

**Optional tasks (rule #10) — `no_std`-crate-backed checksums:**
- `sha256` / `sha512`: if a **`no_std`** `sha2`/`digest` (RustCrypto) crate is
  available, add `chksum::sha256` / `sha512` behind the same interface and enable
  the option — a drop-in once the interface exists.
- `fletcher4a` / `skein512`: implement only if a `no_std` crate provides them.

### 4.3 Transform pipeline (checksum now; compress/encrypt slots known) — and the mirror hooks

`zio_push_transform` installs transforms in a fixed order; `zio_pop_transforms`
runs them in reverse on the way back. The **option surface is complete** (all
checksum / compress / encrypt slots are known), but **only checksum is implemented
now (rules #7–#8):**

- **checksum — implemented (fletcher4):** applied on write over the final data,
  verified on read. This is the required transform.
- **compress — known, not implemented:** the slot is present and the algorithm
  enum (`lz4` / `zle` / `zstd` / …) is recognized, but the transform is **not
  implemented now** — a compressed block is rejected with OpenZFS-identical
  "unsupported" text (optional task below).
- **encrypt — known, not implemented:** the slot is present and the cipher
  (AES-128/192/256-CTR/CMAC/GCM) is recognized, but **not implemented now**;
  encrypted blocks are rejected identically (optional task below).

`zio_subblock` splits a large buffer into blocksize-sized ZIOs (each checksummed
independently) — this is how a `dmu_write` of N KiB becomes blocksize-aligned
on-disk writes. It is in scope (per-block checksums need it) and is independent of
compression.

**Mirror-relevant ZIO surface (the only mirror-specific thing in this layer):**

1. **Fan-out**: `vdev_io_start` (SPA layer) calls `zio_add_child` once per mirror
   child. ZIO must let a parent have N children and complete when all report in.
   (`zio_wait_for_children` with a per-child completion counter.)
2. **Error aggregation**: `zio_inherit_child_errors` takes the **worst** error class
   across children. For a mirror *read*, the SPA layer completes the parent on the
   **first** good child (then fails the rest) — this is `zio_wait_for_children`
   with `wait = ZIO_WAIT_ANY_OK` plus `zio_remove_child`/`zio_drop` on losers.
   Provide the `ZIO_WAIT_ALL` / `ZIO_WAIT_ANY_OK` wait types.
3. **Rewrite/claim**: mirror scrub/repair (K7) uses `zio_rewrite` (read data, write
   to the failing leg) and `zio_claim` (re-own space after a faulted leg). Keep
   these present but their *policy* lives in SPA.

**Optional tasks (rule #10) — `no_std`-crate-backed transforms:**
- **lz4** (OpenZFS pool default): if a **`no_std`** `lz4` crate is available, add
  `compress::lz4` behind the transform slot + `zio_compress` dispatch — a drop-in
  once the interface exists. Until then, lz4 pools are rejected.
- **zle**: pure-Rust and `no_std`-friendly; a natural optional candidate (bind a
  crate or port ~100 lines) behind the same slot.
- **zstd**: only if a `no_std` `zstd` binding is available.
- **encryption (AES-GCM/CCM/CTR + CMAC)**: only if a **`no_std`** RustCrypto crate
  (`aes-gcm`, `ctr`, `cmac`, `sha2`) is available; wire salt/IV + cipher behind the
  encrypt slot.

### 4.4 Error model (the mirror's retry/skip/repair depends on this)

Mirror I/O is correct only if ZIO carries a **classifiable** error, not just an
errno. Port `zio_error_t` semantics into `oxidefs-core::error` as a ZIO error class:

| Class | Meaning | Mirror/repair reaction (SPA layer) |
|---|---|---|
| `E_OK` | success | — |
| `E_REDACTED` / `E_BADCKSUM` | checksum failed | mirror: use the *other* leg; log + count; repair (K7) |
| `E_FAULTED` / `E_NXIO` / `E_NAMETOOLONG` | device gone | mirror: fail this leg, promote the other; `vdev_fault` |
| `E_INTR` / `E_NOMEM` | transient | retry (bounded), then fail |
| `E_IO` / `E_AGAIN` | I/O retry-able | retry with backoff; count `retry_count` |
| `E_NODEV` / `E_STALE` | device offline | skip leg; use sibling |

**Invariants (unit-test these):**
- `zio_inherit_child_errors` returns the worst class (define a strict ordering:
  success < redacted/badcksum < io/again < faulted/nxio).
- `ZIO_WAIT_ANY_OK` returns the moment ≥1 child is `E_OK`, and cancels/skips the
  remainder (no use-after-free of a skipped child).
- Checksum verify fails on a single-bit flip (fletcher4) — deterministic.
- `subblock` of a 128KiB write at blocksize 128KiB = 1 child; at 16KiB = 8 children.
- *(optional, only if the lz4 task is done)* compress round-trip: `decompress(compress(x)) == x`,
  and the decompressed data checksums equal to `x`'s (the on-disk parity guarantee).

### 4.5 no_std + threads

- `Zio` must be `no_std`-friendly; the `done` callback runs on whichever thread
  completes the child. The SPA layer (mirror) fans out to a thread pool / taskq via
  `oxidefs-kernel`. Keep the DAG manipulation lock-free or guarded by
  `oxidefs-safe` spinlocks; the "all children in" counter must be atomic.
- For **std unit tests**, provide a synchronous in-memory `BlockIo` backend and a
  single-threaded "run to completion" executor so the DAG/error logic is fully
  testable without a kernel. (K1 already established the `BlockIo` trait +
  `MemFdIo`/in-memory backends.)

### 4.6 Dual representation: raw (C-ABI) ↔ safe/thread-safe

ZIO straddles two worlds; every struct here belongs to one, or is a bridge
(rule #5):

- **`raw` (C-ABI) side** — must have a **memory layout identical to the C type**:
  `#[repr(C)]`, exact field order / size / alignment, C enum values. This is what is
  read/written to storage or passed across the C/kernel API. For ZIO the on-disk /
  ABI pieces are `blkptr_t` (the target; checksummed here, written by DMU/SPA) and
  `zio_eck_t` (embedded checksum trailer). The in-memory `zio_t` is C, not on-disk,
  but any field on a C-visible surface keeps the C value.
- **safe/thread-safe side** — the internal `Zio` / `ZioBuf` / `ZioEck` used by the
  rest of the Rust engine: pointers → `Option<Arc<Mutex<T>>>`, shared state
  `Send + Sync` (`oxidefs-safe` spinlocks, never `RefCell`), owned/fixed-capacity
  buffers.

**Bridge rule:** when a value crosses the boundary — a `blkptr_t` / `zio_eck_t` is
read from disk and handed to safe code, or safe code produces one to write —
implement `from_raw()` (C-ABI → safe) and `to_raw()` (safe → C-ABI) on the safe
type. When it is **unclear which side a struct belongs to, implement the pair** and
route all access through it. `unsafe` is confined to the `from_raw` / `to_raw`
decode/encode seam and the `no_std` alloc boundary.

```rust
// sketch
#[repr(C)]
pub struct BlkPtrRaw { /* exact layout of blkptr_t — byte-identical to C */ }

pub struct BlkPtr { /* safe/thread-safe view */ inner: Mutex<BlkPtrData> }
impl BlkPtr {
    pub fn from_raw(r: &BlkPtrRaw) -> Self { /* decode enums/pointers → safe form */ }
    pub fn to_raw(&self) -> BlkPtrRaw { /* encode back, byte-identical */ }
}
```

**Invariant (unit-test):** `BlkPtr::from_raw(&x.to_raw()) == x` and
`x.to_raw().bytes() == original_c_bytes` — the raw form round-trips without changing
a single byte (same guarantee as §5's golden-offset check).

---

## 5. Binary-compatibility obligations

**The rule (rule #4):** everything ZIO reads from / writes to storage is
**byte-for-byte identical** to OpenZFS (C). Concretely, the on-disk pieces ZIO
touches must byte-match:

1. **`zio_eck_t`** (embedded checksum trailer) — golden-offset test (method #1).
2. **The checksum digest in `blkptr_t`** (computed here, written by DMU/SPA) — the
   **fletcher4** digest bytes must equal OpenZFS's for identical input (cross-check:
   compute in Rust over a fixed buffer; compare to an OpenZFS pool's `blkptr`
   checksum for the same data).
3. **`ZIO_CHECKSUM_*` / compress / encrypt enum values** used in
   `blkptr_t.bp_...` fields — must match the C enum exactly (ABI); the *full option
   surface* is recognized even where the transform is unimplemented.
4. **Byte order** — little-endian hosts only (rule #9); the byte-order field is
   represented but no conversion path is implemented.

The raw C-ABI mirror (§4.6) is what is written; the `from_raw` / `to_raw` pair is
unit-tested to round-trip without changing a byte.

---

## 6. Checking (green gate)

**Gate — Layer 1 is done when:**
1. **Unit tests (std, in-memory backend) all green:**
   - checksum: **fletcher4** compute+verify; single-bit-flip detection
     (deterministic fail → `E_BADCKSUM`). *(sha256/sha512 only if that optional
     task is done.)*
   - **dual-rep round-trip (rule #5):** `BlkPtr::from_raw(&x.to_raw()) == x` and
     `x.to_raw().bytes() == C bytes` for `blkptr_t` / `zio_eck_t`.
   - **unknown-checksum rejection:** a `blkptr` naming sha256 (unimplemented) is
     recognized and rejected as "unsupported" — not misread.
   - `subblock` split counts at 16KiB/128KiB (per-block checksums).
   - DAG: parent with N children completes when all report in; `ZIO_WAIT_ANY_OK`
     returns on first success and drops losers; `inherit_child_errors` picks worst.
   - `zio_read`/`zio_write`/`zio_free`/`zio_claim` against the mock `BlockIo`;
     data lands byte-identical (round-trip).
   - `zio_root` synchronous completion; `zio_null` no-op.
2. **ABI:** `zio_eck_t` golden-offset test green; `ZIO_CHECKSUM_*` / compress /
   encrypt enum values equal the C header (generated-table test, K0 W1 style) —
   proving the **full option surface is known** even where a transform is
   unimplemented.
3. **Interop (later, via SPA P01/P02):** a pool created here with **fletcher4 + no
   compress** imports on OpenZFS and reads back identical data — proving the
   checksum *on-disk* bytes are OpenZFS-compatible. (Compressed-pool interop is
   optional-task-gated: only once lz4/zle is wired.)

**Harness IDs exercised (via SPA):** P01 (single create) and P02 (mirror create)
read/write the pool, so every ZIO read/write/compress/checksum path is covered.

---

## 7. Risks & mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| `abd_t` multi-segment I/O | some real pools use non-contig buffers | Start contig-only (none of single/mirror needs multi-seg); add `abd` later; keep the `ZioBuf` seam so it drops in. |
| Error-class ordering wrong | mirror picks the wrong leg to trust | Pin the ordering in a unit test + cross-check against OpenZFS `zio_inherit_child_errors` semantics; the mirror gate (P02 + K7 P07) exercises corrupt-leg repair. |
| `zio_eck_t` layout drift | silent checksum mismatch vs OpenZFS | Golden-offset test (method #1) + a live cross-check on a shared pool. |
| Threading / lock-free DAG in `no_std` | deadlock / use-after-free on cancel | Keep the DAG under `oxidefs-safe` spinlocks for MVP; make "all children in" an atomic; test the `ZIO_WAIT_ANY_OK` drop path in std. |
| Transform ordering (checksum vs compress) | verify against wrong data | Fixed order: the stored checksum is over the *final (uncompressed)* data; compress is a transport layer. For now fletcher4 single-bit-flip detection covers the invariant; once lz4 lands (optional task), a flipped compressed byte must assert `E_BADCKSUM`. |
| `no_std` crate availability (fletcher4 / sha2 / aes-gcm) | parity for pools using sha256/encrypt is blocked if no `no_std` crate exists | Prefer existing pure-Rust `no_std` crates; fletcher4 falls back to porting the small C routine; sha256/encrypt are optional tasks gated on crate availability (rejected until then). |

---

## 8. See also

- `PLAN_LAYERS.md` — stack map, build order, scope lens, `oxidefs-zfs` crate.
- `PLAN_LAYER_02_spa.md` — the consumer of ZIO; owns `vdev_io_start/done` and the
  single/mirror fan-out.
- `PLAN_binary_compatibility.md` — method #1 (golden offsets) for `zio_eck_t`.
- `PLAN_K0.md` — ABI enum regeneration (W1) that this layer's enums plug into.

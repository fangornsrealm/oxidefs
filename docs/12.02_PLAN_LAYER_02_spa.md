# Layer 2 — SPA: vdevs (single + mirror), labels, metaslab, txg, pool

> One of the 9 layer plans in the ZFS-compatible engine (`PLAN_LAYERS.md`).
> **Build order:** 2 of 9. This plan is **split by dependency** so each unit below
> can be implemented, unit-tested, and proven byte-compatible *independently* before
> it is composed into the pool (`spa`). Build order: **vdev → labels → metaslab →
> txg → pool**. §4–§8 are the five self-contained dependency sub-plans.
> **Depends on:** `oxidefs-zfs::io` (ZIO, Layer 1) for the engine units; the pool
> unit additionally depends on `::arc`, `::dmu`, `::zap`, `::zil`.
> **Depended on by:** ARC, ZIL, DSL, ZPL, ZVOL.
> **K-phase gate(s) this unblocks:** P01 (single), P02 (mirror), P03
> (status/config tree), P04 (destroy/labels cleared); P05/P06 (import/export, K3);
> P07–P09 (scrub/attach, K7).
>
> **Physical split:** §4–§8 are written to be dropped out 1:1 into
> `PLAN_LAYER_02_vdev.md`, `PLAN_LAYER_02_labels.md`, `PLAN_LAYER_02_metaslab.md`,
> `PLAN_LAYER_02_txg.md`, `PLAN_LAYER_02_pool.md`. Each sub-plan is self-contained
> `PLAN_LAYER_02_pool.md`. Each sub-plan is self-contained
> (own C source, own port/ignore list, own invariants) so it can be owned and
> landed independently.

---

## Implementation status (as of the Layer 2 build-out)

Green gate passes: `cargo check -p oxidefs-zfs`, `cargo test -p oxidefs-zfs`
(257 lib + 3 doc-tests green), and `cargo check -p oxidefs-zfs --features no_std`
all compile clean.

| Unit (§)  | Status   | Note |
|-----------|----------|------|
| vdev — disk + mirror (§4) | **done** | `vdev/{disk,mirror,root,missing}.rs` + the ops surface; the fixed foundation. |
| labels (§5) | **done** | `vdev/label.rs`: layout, `uberblock_t`, XDR config, ring, init/clear/config-sync, all C-verified. |
| metaslab (§6) | **partial** | In-memory `RangeList` free/alloc/claim + region/group; **no on-disk space map** (`Metaslab::sync` is a documented no-op MVP), no byte-for-byte alloc-policy parity with `metaslab_alloc` yet. |
| txg (§7) | **done** | `txg/mod.rs`: open/sync/quiesce phases, `TxgManager`, `TransactionGroup`. |
| pool / `spa` (§8) | **done (MVP)** | `spa/mod.rs`: create (single + mirror), import, sync, export, destroy, status — over the fixed foundation. Refused types remain refused (§13). |

**Refused / deferred** (recognized, OpenZFS-identical refusal): all non-`root`/
`disk`/`mirror` vdev types, the metaslab `log`/`special` classes, and the
scrub/attach/replace/resilver/checkpoint/errlog/history surfaces — see §13 for
the ranked refuse→implement roadmap (the `file` vdev is #1, as the test-real-pools
enabler).

---

## 0. General rules (read first — these bind every sub-plan)

### 0.1 Test-driven development

We are doing **TDD**. Every function is introduced by a *failing* test first, then
implemented to green. The invariant lists at the end of §4.8, §5.7, §6.6, §7.5,
§8.7 are the **red-green contracts**: they are written as tests before the code.
Rules:

- No function in §4–§8 is "done" until its invariants are green.
- The **engine units** (vdev, labels, metaslab policy, txg) are tested in
  **userspace (`std`)** against an in-memory `BlockIo` so they run fast, hermetically,
  and in CI without a kernel.
- The **same crate code** compiles `no_std` for the kernel module (§0.3). A test
  that passes in `std` with the in-memory `BlockIo` must pass in `no_std` against
  the real `BlockIo` (verified by the K-gate interop tests).
- Byte-compat oracles (§9) are *tests too*: a golden C artifact (labels/config/
  space_map bytes) is generated once with OpenZFS and diffed against OxideFS.

### 0.2 Safe, thread-safe Rust — performance be damned

- **No `unsafe` in the engine.** `oxidefs-zfs::vdev|labels|metaslab|txg|spa`
  compile with `-D unsafe_op_in_unsafe_fn` and no `unsafe` blocks. The only
  `unsafe` boundary in the whole stack is the thin `oxidefs-kernel` FFI shim that
  talks to the Linux block layer; it is *not* in this layer's code.
- **Thread-safe by construction.** All shared state is `Send + Sync`. Concurrency is
  expressed with `oxidefs-safe` primitives only (`RwLock`, `Mutex`, `Atomic*`,
  refcounts / holds). No raw atomics, no lock-free hacks, no `ManuallyDrop` of live
  objects.
- **Correctness over speed.** If a safe lock or an extra allocation is the clean way
  to express a mirror fan-out or a state transition, take it. We are writing a
  *reference implementation*; do not micro-optimize. (Performance notes may be
  recorded in the code as `// perf:` comments for a later pass.)
- Prefer `enum`-dispatch over `dyn`/vtables so the compiler proves every op is
  handled for the closed in-scope vdev set (see §4.4).

### 0.3 `no_std` for anything that ships in the kernel module

- **Every crate that compiles into the Linux module is `no_std`.** That includes
  `oxidefs-zfs::vdev`, `::labels`, `::metaslab`, `::txg`, `::spa`, and
  `oxidefs-kernel`.
- You may use **pure-Rust crates** to replace C functionality (range trees, hashing,
  checksums, smallvec-like containers, etc.) — **but only if the crate supports
  `no_std`** (no `extern crate std`, no implicit `alloc` unless the crate is
  `#![no_std]` + an `extern crate alloc` that we wire to the kernel's allocator).
- **`std` is allowed only in the userspace tooling** (`oxidefs-core` status
  rendering, the Python/golden test harness, the CLI). The kernel-side code path
  never links `std`.
- Heap allocation in the kernel path goes through `oxidefs-kernel`'s allocator
  shim (the kernel's `kmalloc`), never `alloc` directly.

### 0.4 Byte-for-byte OpenZFS parity — the one-to-one replacement proof

> **OxideFS is a new version of ZFS and must prove it is a one-to-one replacement
> for ZFS. Everything read from or written to storage must be byte-for-byte
> identical to what the OpenZFS C implementation produces.**

This is a *hard* requirement, not a goal:

- The **label bytes** (4 labels × 256 KiB, config nvlist, `vp_zbt`, the
  `uberblock_t` ring) we write must be **byte-identical** to OpenZFS for the same
  pool shape (guid/path/txg/timestamp masked — §9).
- The **config nvlist** we emit for `status` must **pack to the same bytes** as
  OpenZFS (`ZPOOL_CONFIG_*` / `ZPOOL_VDEV_*` keys, same ordering, same values).
- The **metaslab allocation policy** must select the **same offsets** for the same
  workload, so a `blkptr_t` (vdev id + offset) produced by OxideFS equals the one
  OpenZFS would produce.
- The **MOS** contents (written by the pool unit once DMU/ZAP exist) must be
  byte-identical.
- C reference for the byte layout: `/ssd/src/rust/zfs` (the OpenZFS tree). The
  authoritative headers are `include/sys/vdev_impl.h`,
  `include/sys/uberblock_impl.h`, `include/sys/fs/zfs.h`, and the `module/zfs`
  sources listed in each sub-plan.

### 0.5 Recognize every option — refuse what is not implemented

> **All options have to be recognized but are refused until they are implemented.**

"Recognized" means: the config-nvlist / type-string / property parser **accepts**
the token, so reading an OpenZFS-produced config (import) never fails to parse
because we do not know a key. "Refused" means: the functional path returns
`ENOSYS`/`ENOTSUP` (or the feature check returns `EFEATURE_DISABLED`) with
**OpenZFS-identical text**, so a user sees the same message OpenZFS would.

Concretely:

- **Vdev types:** all of `VDEV_TYPE_*` (root, mirror, disk, raidz, draid, dspare,
  file, missing, hole, spare, log, l2cache, indirect, replacing, top, vdev) are
  *recognized* by the type table. Only `root`/`disk`/`mirror` have functional ops.
  See the type table in §2.
- **Vdev options / properties:** any `vdev_prop_t` / `vdev_option` we have not
  implemented is accepted by the parser and refused with OpenZFS text.
- **Features:** only the baseline feature set is enabled; a newer feature found on
  import is refused with `VDEV_AUX_UNSUP_FEAT` / `VERSION_NEWER` (identical text),
  never guessed at (§8.6).
- **Metaslab classes:** only the **primary** class is implemented; `log`/`special`
  classes are recognized and refused.
- The recognition table is the **single source of truth**; the "refuse" path is
  implemented *once* and reused by create/attach/import/property-set.

### 0.6 C reference

- Root: `/ssd/src/rust/zfs`.
- `module/zfs/vdev.c` (7124 L), `vdev_mirror.c` (1064 L), `vdev_root.c` (169 L),
  `vdev_label.c` (2238 L), `metaslab.c` (6510 L), `txg.c` (1098 L), `spa.c`
  (12028 L). Linux leaf: `module/os/linux/zfs/vdev_disk.c`.
- Headers: `include/sys/fs/zfs.h` (`VDEV_TYPE_*` at :1034–1047, `VDEV_STATE_*` at
  :1143–1153), `include/sys/vdev_impl.h`, `include/sys/uberblock_impl.h`.

### 0.7 How this plan is split by dependency

Five self-contained sub-plans, each with its own C source, port list, **ignore
list** (functions *not* needed to implement the disk + mirror vdevs), and TDD
invariants:

| §  | Unit        | C source            | Rust home                  | Byte-compat oracle        |
|----|-------------|---------------------|----------------------------|---------------------------|
| 4  | **vdev**    | `vdev*.c`           | `oxidefs-zfs::vdev`        | config nvlist (engine)    |
| 5  | **labels**  | `vdev_label.c`      | `oxidefs-zfs::vdev::label` | label bytes + uberblock   |
| 6  | **metaslab**| `metaslab.c`        | `oxidefs-zfs::metaslab`    | alloc offsets / space_map |
| 7  | **txg**     | `txg.c`             | `oxidefs-zfs::txg`         | uberblock ring after sync |
| 8  | **pool**    | `spa*.c`            | `oxidefs-zfs::spa`         | MOS + full interop        |

Each unit is implemented and unit-tested **before** it is used by the next. The
pool (§8) is the only unit that composes them.

---

## 1. Role & stack position

SPA turns a tree of leaf devices into one addressable, replicated, durable pool:

- **Vdev tree** — `root → mirror(s) → leaf(s)`. Each leaf owns 4 labels
  (§5) and a data region; the root vdev is the pool's single entry point for ZIO.
- **Allocation** — per-leaf `metaslab` (§6), a range tree of allocatable/free
  ranges, so a `blkptr` (vdev, offset) is stable across import.
- **Commit** — the `txg` engine (§7) that flushes dirty state each sync, updates
  the uberblock(s), and advances the txg; it calls into `dsl_pool_sync` (§8).
- **Pool object** — `spa` (§8): config (nvlist), the top/root vdev, metaobjset,
  create/import/destroy/status paths.

```/dev/null/ascii#L1-8
                       spa (pool object)
                          │
                     VDEV_TYPE_ROOT   (vdev_root_*)
                          │
          ┌────────────────┼────────────────┐
     VDEV_TYPE_MIRROR   VDEV_TYPE_MIRROR  VDEV_TYPE_DISK   ← single: root→leaf
          │  (N legs)                             │
     VDEV_TYPE_DISK   VDEV_TYPE_DISK            │  (label wrapper, §5)
     (leaf+labels)    (leaf+labels)
```

The **config nvlist** (`ZPOOL_CONFIG_*`, `ZPOOL_VDEV_*`) is the wire surface
`opool status -v` reads and the interop oracle — it must enumerate the tree exactly
as OpenZFS does, including both mirror legs and the single leaf.

---

## 2. Scope: implemented vs recognized-but-refused (the type table)

Per rule §0.5, **all** types are recognized. Only `root`/`disk`/`mirror` are
functional for this MVP. `missing`/`hole` are **passive config placeholders**
(OpenZFS itself writes them into a config when a leg is gone, so import of a
degraded pool must parse them) — they are non-allocatable and never opened as a
device. Everything else is **recognized + refused** with OpenZFS-identical text.

| Type string            | `VDEV_TYPE_*`        | Disposition                                  | Refusal (OpenZFS text)            |
|------------------------|----------------------|----------------------------------------------|-----------------------------------|
| `root`                 | `VDEV_TYPE_ROOT`     | **Implemented** (always present, top)         | —                                 |
| `disk`                 | `VDEV_TYPE_DISK`     | **Implemented** (single; leaf = disk+label)   | —                                 |
| `mirror`               | `VDEV_TYPE_MIRROR`   | **Implemented** (2…N legs)                    | —                                 |
| `file`                 | `VDEV_TYPE_FILE`     | **Implemented** (leaf = file+label, §13.2)    | —                                 |
| `missing`              | `VDEV_TYPE_MISSING`  | Recognized, **passive placeholder**           | non-allocatable; never opened     |
| `hole`                 | `VDEV_TYPE_HOLE`     | Recognized, **passive placeholder**           | non-allocatable; never opened     |
| `raidz`                | `VDEV_TYPE_RAIDZ`    | Recognized + **refused**                      | `ENOSYS`/OpenZFS "unsupported"    |
| `draid`                | `VDEV_TYPE_DRAID`    | Recognized + **refused**                      | `ENOSYS`/OpenZFS "unsupported"    |
| `dspare`               | `VDEV_TYPE_DRAID_SPARE` | Recognized + **refused**                   | `ENOSYS`/OpenZFS "unsupported"    |
| `spare`                | `VDEV_TYPE_SPARE`    | Recognized + **refused**                      | `ENOSYS`/OpenZFS "unsupported"    |
| `log`                  | `VDEV_TYPE_LOG`      | Recognized + **refused** (SLOG)               | `ENOSYS`/OpenZFS "unsupported"    |
| `l2cache`              | `VDEV_TYPE_L2CACHE`  | Recognized + **refused** (L2ARC)              | `ENOSYS`/OpenZFS "unsupported"    |
| `indirect`             | `VDEV_TYPE_INDIRECT` | Recognized + **refused**                      | `ENOSYS`/OpenZFS "unsupported"    |
| `replacing`            | `VDEV_TYPE_REPLACING`| Recognized + **refused** (topology mutation)  | `ENOSYS`/OpenZFS "unsupported"    |
| `top`                  | `VDEV_TYPE_TOP`      | Recognized + **refused** (attach)             | `ENOSYS`/OpenZFS "unsupported"    |
| `vdev`                 | `VDEV_TYPE_VDEV`     | Recognized + **refused**                      | `ENOSYS`/OpenZFS "unsupported"    |

**Mirror depth rule for MVP:** the root has ≥1 child; each child is a `disk`
(single) or a `mirror` (2…N disks). No deeper nesting, no mixed topologies — that
covers P01/P02 and is the shippable subset.

**Metaslab classes:** only the **primary** class is implemented; `log`/`special`
are recognized + refused (§6.5).

---

## 3. Dependency graph & build order

Why each unit is independent and the order they land:

```/dev/null/ascii#L1-7
   ZIO (Layer 1)
      │
      ▼
   ┌─────────────────────────────────────────────────┐
   │  §4 vdev (root/disk/mirror) — the I/O engine      │  testable in std,
   │     uses: ZIO, BlockIo                            │  no DMU needed
   │  §5 labels — the on-disk identity                 │  testable in std
   │     uses: BlockIo, nvpair                          │
   │  §6 metaslab — alloc policy (+space_map backing)  │  testable in std
   │     uses: range tree, (pool→DMU) for persistence   │
   │  §7 txg — commit engine                           │  testable in std
   │     uses: vdev, labels, metaslab, (pool→dsl_sync)  │
   │  ─────────────────────────────────────────────    │
   │  §8 pool (spa) — COMPOSER                         │  needs DMU/ZAP/ZIL/ARC
   │     uses: vdev, labels, metaslab, txg, dsl, dmu    │
   └─────────────────────────────────────────────────┘
```

- **§4 vdev + §5 labels** are the engine; they depend only on ZIO + `BlockIo` +
  `nvpair`. They can be written and unit-tested **first**, entirely in `std`,
  against an in-memory `BlockIo`. This is the focus of the MVP.
- **§6 metaslab** is independent of DMU for its *alloc policy* (in-memory range
  tree). Its *on-disk form* (space_map in the MOS) is realized in §8 once DMU/ZAP
  exist — the policy itself is byte-compatible and unit-testable now.
- **§7 txg** is vdev-type agnostic; it drives §4 (config sync) + §5 (label write) +
  §6 (metaslab sync) each cycle.
- **§8 pool** composes them and adds the MOS (`dsl_pool_create`/`sync`). This is
  the only unit that requires the data layers (DMU/ZAP/ZIL/ARC).

**Rule:** do not let §8 pull a dependency forward. Each §N unit's public API is
defined so §8 can consume it without the unit knowing §8 exists.

---

## 4. Dependency unit: **vdev** (disk + mirror) — the I/O engine

### 4.1 Purpose & Rust home

- **Purpose:** the vdev tree + I/O dispatch + state machine. The *only* unit that
  touches the device. Implements `root`, `disk`, `mirror`; recognizes + refuses the
  rest (§2).
- **Rust home:** `oxidefs-zfs::vdev` (with `::vdev::disk`, `::vdev::mirror`,
  `::vdev::root`). `no_std`, `Send + Sync`, no `unsafe`.
- **Depends on:** `oxidefs-zfs::io` (ZIO, Layer 1), `oxidefs-kernel::BlockIo`.
- **Depended on by:** §5 labels, §7 txg, §8 pool.

### 4.2 C source & port list

C source: `module/zfs/vdev.c` (7124 L), `module/zfs/vdev_root.c` (169 L),
`module/os/linux/zfs/vdev_disk.c`, `module/zfs/vdev_mirror.c` (1064 L).

Port (implement) for disk + mirror:

```/ssd/src/rust/zfs/module/zfs/vdev.c#L1-30
// vdev.c → oxidefs-zfs::vdev
vdev_t (struct)                → vdev::Vdev
vdev_ops_t (vtable)            → vdev::VdevKind  (enum dispatch, §4.4)
vdev_getops                    → vdev::ops_for_type   (the recognition table, §2)
vdev_open / vdev_close / vdev_reopen / vdev_probe / vdev_probe_done
vdev_open_children(_impl) / vdev_default_open_children_func
vdev_io_start / vdev_io_done / vdev_accessible      // the generic dispatcher
vdev_set_state / vdev_propagate_state / vdev_state_dirty / vdev_state_clean
vdev_readable / vdev_is_online / vdev_fault / vdev_online / vdev_offline(_locked)
vdev_config_dirty / vdev_config_clean
vdev_space_update / vdev_update_nonallocating_space / vdev_metaslab_set_size
vdev_dtl_*   (init/add_range/get_alloc/get_free/need_resilver/txg_sync — minimal, §6)
vdev_asize_to_psize / vdev_psize_to_asize / vdev_default_{xlate,asize,psize,min_asize}
vdev_name / vdev_prop_add_list / vdev_prop_*         // status property set
vdev_lookup_top / vdev_top_update                     // root bookkeeping
vdev_validate                       // import validation (needed for interop)
vdev_ishole / vdev_ismissing                 // passive-placeholder handling

// vdev_root.c → oxidefs-zfs::vdev::root
vdev_root_open / vdev_root_close / vdev_root_state_change / vdev_root_too_many_errors
vdev_root_core_tvds  (minimal; error-logging only)

// vdev_disk.c (Linux) → oxidefs-zfs::vdev::disk   (maps to BlockIo)
vdev_disk_open / vdev_disk_close / vdev_disk_io_start / vdev_disk_io_done / vdev_disk_error
(ashift/geometry discovery; offset translation; stat accounting)

// vdev_mirror.c → oxidefs-zfs::vdev::mirror
vdev_mirror_open / vdev_mirror_close
vdev_mirror_io_start / vdev_mirror_io_done       // the mirror I/O engine
vdev_mirror_state_change
vdev_mirror_dva_select / vdev_mirror_child_select / vdev_mirror_child_readable /
    vdev_mirror_child_missing / vdev_mirror_worst_error / vdev_mirror_child_done
vdev_mirror_map_*  (mirror_map_t / mirror_child_t — per-ZIO child tracking)
```

### 4.3 Functions to **IGNORE** for the disk + mirror MVP

These are in the C sources but are **not required** to implement single + mirror.
Do not port them; where the call graph reaches them, return the §2 refusal. (If a
later K-phase needs one, add it then — do not speculatively port.)

- **Resilver / scan (K7):** `vdev_resilver`, `vdev_resilver_done`,
  `vdev_resilver_wait`, `vdev_resilver_txg`, `vdev_scan*`, `vdev_degrade`,
  `vdev_degrade_done`, `vdev_degrade_txg`.
- **Topology mutation (K7):** `vdev_removal*`, `vdev_rebuild*`
  (`vdev_rebuild.c`), `vdev_replacing*`, `vdev_top_transfer`, `vdev_spare*`.
- **Maintenance:** `vdev_trim*` (`vdev_trim.c`), `vdev_initialize*`
  (`vdev_initialize.c`).
- **Size-window variants (re-silvering only):**
  `vdev_asize_to_psize_txg`, `vdev_psize_to_asize_txg` — the base
  `vdev_asize_to_psize`/`vdev_psize_to_asize` (non-`_txg`) are sufficient for
  disk + mirror.
- **DTL heavy path:** `vdev_dtl_reassign`, `vdev_dtl_get_dtl` (cross-txg
  claim/reassign window math) — keep only the record + `dtl_need_resilver` query
  so mirror can *count* unreplicated space (§4.6); active reassignment is K7.
- **Zvol / queue:** `vdev_uses_zvols`, `vdev_zvol*`, and the `vdev_queue*`
  per-vdev read/write throttling — the MVP mirror dispatches children directly;
  the wait semantics (`ZIO_WAIT_ALL`/`ANY_OK`) already live in Layer 1 ZIO.
- **Spare/replacing vdevs that share `vdev_mirror.c`:** `vdev_replacing_ops`
  (vdev_mirror.c:1019) and `vdev_spare_ops` (vdev_mirror.c:1045) — these are *not*
  the mirror; refuse them (§2).
- **Special-vdev / log / l2cache branches** anywhere in `vdev.c`.

### 4.4 The `vdev` struct + the ops dispatch

The C code dispatches through a `vdev_ops_t` vtable (16+ function pointers).
Because the in-scope vdev set is *closed* (root, disk, mirror, plus the recognized
placeholders), use **enum dispatch** — no `dyn`, trivially `no_std`, and the
compiler proves every op is handled per type:

```/ssd/src/rust/zfs/module/zfs/vdev.c#L1-34
enum VdevKind { Root, Disk, Mirror, Missing, Hole }   // Missing/Hole = passive
struct Vdev {
    kind: VdevKind,
    // identity / ABI
    guid: u64, guid_sum: u64, orig_guid: u64,
    type: VdevType,        // string id, for the config nvlist (recognized set, §2)
    path: Option<String>,  // /dev/loopX (leaf only)
    // state machine (§4.7)
    state: VdevState, prevstate: VdevState, aux: VdevAux, open_error: i32,
    // geometry
    ashift: u32,           // log2(blocksize), typically 12
    top: Option<VdevId>,   // parent up to root
    parent: Option<VdevId>,
    children: Vec<VdevId>,
    // allocation
    meta_size: u64, min_asize: u64,
    metaslab: Option<MetaslabId>,   // leaf only
    // stats (mirror to oxidefs-core::vdev::VdevStats for status)
    stats: VdevStats,
    // dirty txg list (unreplicated tracking)
    dtl: Dtl,
}
```

Implement the ops as `fn vdev_open(&mut self)`, `fn vdev_io_start(self, zio)`,
etc., with a `match self.kind { Root | Disk | Mirror | Missing | Hole }` dispatch —
`oxidefs-zfs::vdev` owns the shared logic, `vdev::mirror` owns the mirror body,
`vdev::disk` owns the leaf body. `Missing`/`Hole` arms return non-allocatable /
refused.

**Locking / ordering (rule §0.2):** a per-pool **config lock** (`oxidefs-safe`
`RwLock`) guards the vdev tree + state. I/O holds a per-vdev **hold** (refcount),
not the config lock. Deadlock rule: acquire parent before child; never take the
config lock while holding a ZIO. Mirror fan-out increments each child's hold
*before* releasing the parent's config lock.

### 4.5 The disk vdev (single; leaf = disk + label)

For `zpool create tank /dev/loopX` the tree is `ROOT → DISK`:

- `vdev_open` (root) → `vdev_open_children` → the disk leaf. `vdev_disk_open`
  discovers geometry (`ashift`) and maps the device to `oxidefs-kernel::BlockIo`.
- `vdev_disk_io_start` translates the pool offset into a device offset (offset +
  `VDEV_LABEL_START_SIZE`) and issues a `BlockIo` read/write. **No fan-out.**
- `vdev_disk_io_done` records stats + checksums; on error drives `vdev_fault`.
- `vdev_root_io_start` for a single-child root is a pass-through (root delegates to
  its single child). MVP keeps the pool to one top-level vdev, so root = pass-through.
- The **label** wrapper is provided by §5 (the leaf reads/writes its 4 labels via
  `BlockIo`; the vdev calls into `vdev::label`).

**Invariants (unit tests, in-memory `BlockIo`):**
- `vdev_open` on a loop file sets `asize` = filesize − label regions; a too-small
  file → `VDEV_AUX_TOO_SMALL`, state `CANT_OPEN` (matches OpenZFS error text).
- A 4 KiB write to offset `X` lands at device offset `X + 4 MiB` (label start
  size); round-trips byte-identical.
- Single disk: `ZIO_WAIT_ALL`, one child, error maps 1:1 to the device errno.

### 4.6 The mirror vdev (root → mirror → N disks) — **the focus**

`vdev_mirror.c` is ported almost verbatim (pure logic over ZIO + child state; the
only I/O is the child fan-out). Key pieces:

**`vdev_mirror_io_start` (fan-out):**
1. Allocate a `mirror_map_t` (per-ZIO) with one `mirror_child_t` per leg, plus the
   `mm_preferred[]` array (preferred-child hint from the ZIO's `dva`/`vdev` field).
2. For each leg that is `vdev_mirror_child_readable` (online + not rebuilding),
   `vdev_dva_select` computes that leg's physical offset and `zio_add_child` a
   child ZIO on the leg. (Mirror read: target the **preferred** leg if given, else
   the first readable; all readable legs get a child so `io_done` can pick a winner.)
3. Mirror write: a child on **every** readable leg.
4. If a leg is `CANT_OPEN`/`OFFLINE`/`FAULTED`, mark it in the map (`mc_state`) and
   skip it; remember it as a failure candidate for the worst-error decision.

**`vdev_mirror_io_done` (aggregation) — the correctness core:**
- On each child completion, `vdev_mirror_child_done` records the result.
- **Read:** complete the parent on the **first** `E_OK` child (that leg wins); drop
  the losing legs. If *all* legs fail, `vdev_mirror_worst_error` picks the worst
  class and returns it; if one leg failed with `E_BADCKSUM`/`E_REDACTED` but another
  succeeded, count `correctable_error_count` — this is what makes a corrupted-leg
  pool still read correctly (P07's repair depends on it).
- **Write:** complete on **all** legs (`ZIO_WAIT_ALL`); worst-error wins. A write
  that succeeded on some legs and failed on others → `E_PARTIAL_WRITE` → the pool
  is `DEGRADED` (or `FAULTED` if all fail); the failed leg is `vdev_fault`'d and its
  `dtl` records the unreplicated range (for K7 repair).
- `vdev_mirror_state_change` recomputes the mirror's `vdev_state`:
  all legs healthy → `HEALTHY`; ≥1 leg usable, some not → `DEGRADED`; no usable leg
  → `FAULTED`; and `vdev_propagate_state` walks up to root (single-disk pool → root
  mirrors the leaf state directly).

**`vdev_mirror_child_select/readable/missing`:**
- `child_readable(mc)` = leg state is `HEALTHY` and not `CANT_OPEN`.
- `child_missing(mc, txg, size)` = leg offline and `dtl_need_resilver` says this
  block was written while it was down (K7). For MVP, `missing` is only consulted to
  *count* unreplicated space, not to actively resilver.
- `dva_select(zio, p)` = pick leg `p`'s offset; used by the preferred-child read and
  the per-leg write fan-out.

**MVP mirror invariants (unit tests with a mock `BlockIo` per leg):**
- 2-leg, both up: read hits the preferred leg first; write lands on both; a byte on
  leg A equals leg B.
- 2-leg, leg A corrupt (flip a byte in A): read still returns correct data (from B),
  `correctable_error_count` increments, leg A flagged — the OpenZFS P07 pre-repair
  state.
- 2-leg, leg A device gone (`E_NXIO`): read from B succeeds; write fails with
  `E_PARTIAL_WRITE`/`E_IO`, leg A → `FAULTED`, mirror → `DEGRADED`.
- 2-leg, both legs gone: read `E_IO`, mirror → `FAULTED`, root → `FAULTED`.
- `vdev_mirror_state_change` table: 0/1/2 faults → ONLINE/DEGRADED/FAULTED
  (assert the exact `vdev_state_t` values, ABI-stable).
- Fan-out concurrency: N=4 legs, one slow (injected delay) + one failing; read
  returns the good leg's data; no child is freed while still in the DAG (no UAF).

### 4.7 The vdev state machine (drives `zpool status` + interop)

Port `vdev_state_t` exactly (values are ABI — `include/sys/fs/zfs.h:1143–1153`):

```/ssd/src/rust/zfs/include/sys/fs/zfs.h#L1143-1153
VDEV_STATE_UNKNOWN=0, CLOSED, OFFLINE, REMOVED, CANT_OPEN, FAULTED, DEGRADED,
HEALTHY   (VDEV_STATE_ONLINE == HEALTHY)
```

plus the `vdev_aux` reasons (`VDEV_AUX_OPEN_FAILED`, `CORRUPT_DATA`, `NO_REPLICAS`,
`BAD_GUID_SUM`, `TOO_SMALL`, `BAD_LABEL`, `VERSION_NEWER/OLDER`, `UNSUP_FEAT`, …) —
these populate the `status` "reason" text and must match OpenZFS. The existing
`oxidefs-core::vdev::VdevState` already has this enum (with the legal-transition
table) — **reuse it** as the canonical enum; `oxidefs-zfs::vdev` maps to/from it.

**Transitions that matter for single + mirror:** `HEALTHY ⇄ DEGRADED` (mirror leg
fault/restore), `DEGRADED → FAULTED` (last leg dies), `HEALTHY → CANT_OPEN →
FAULTED` (leaf device loss), `* → OFFLINE` (field read by status). Every transition
goes through `vdev_set_state` which marks `vdev_state_dirty` (→ the config must be
re-synced to the labels) and `vdev_propagate_state` up to root.

### 4.8 TDD invariants (red-green contract for §4)

1. **Recognize+refuse:** for each refused type in §2, a config with that type
   parses (recognized) and the create/attach path returns `ENOSYS`/`ENOTSUP` with
   OpenZFS-identical text. `missing`/`hole` parse as non-allocatable placeholders.
2. **Single-disk** round-trip at the label offset (§4.5) — green.
3. **Mirror** fan-out + aggregation matrix (§4.6) — green.
4. **State table:** the exact `vdev_state_t`/`vdev_aux` values for the fault matrix
   (§4.7) — green (ABI-stable).
5. **No UAF:** the "first-success drop losers" path, N-leg concurrent — green.

---

## 5. Dependency unit: **labels** — the on-disk identity

### 5.1 Purpose & Rust home

- **Purpose:** the **on-disk identity** of a pool. Reads/writes the 4 labels
  (config nvlist + `vp_zbt` + `uberblock_t` ring) that make an OxideFS-created pool
  importable on OpenZFS and vice versa. **Binary-compat oracle #3** lives here.
- **Rust home:** `oxidefs-zfs::vdev::label`. `no_std`, `Send + Sync`, no `unsafe`.
- **Depends on:** `oxidefs-kernel::BlockIo`, `oxidefs-nvpair` (nvlist codec),
  the vdev (§4) for the tree it serializes.
- **Depended on by:** §7 txg (the label write path each sync), §8 pool
  (import/destroy).

### 5.2 C source & port list

C source: `module/zfs/vdev_label.c` (2238 L); headers
`include/sys/vdev_impl.h`, `include/sys/uberblock_impl.h`.

Port (implement):

```/ssd/src/rust/zfs/module/zfs/vdev_label.c#L1-14
vdev_label_offset / vdev_label_number
vdev_label_read / vdev_label_write
vdev_label_init / vdev_label_read_config
vdev_uberblock_compare / vdev_uberblock_load / vdev_uberblock_sync / vdev_uberblock_sync_list
vdev_label_sync / vdev_label_sync_list / vdev_config_sync
vdev_config_generate            // the pool config nvlist — the `zpool status` tree
vdev_label_read_bootenv         // boot env; MVP: read only
vdev_inuse
```

### 5.3 Functions to **IGNORE** for the disk + mirror MVP

- `vdev_label_write_bootenv` — boot-env *write*; MVP is read-only (rule §2).
- `vdev_label_sync_dtl` — the DTL label *persistence* heavy path; keep only if an
  interop test of a degraded pool requires reading a stored DTL; otherwise defer to
  K7 (the in-memory DTL record in §4.6 is enough for MVP).
- The **extreme-rewind** / checkpoint label paths (`spa_extreme_rewind` branches in
  `vdev_label.c`).
- The **special-vdev / log-vdev / l2cache** label branches (all refused, §2).

### 5.4 Label layout (exact — from `include/sys/vdev_impl.h`)

Per leaf, **4 labels × 256 KiB**:

```/ssd/src/rust/zfs/include/sys/vdev_impl.h#L1-12
vdev_label_t  (256 KiB total):
  vl_pad1          [8 KiB]
  vl_be            (vdev_boot_envblock_t)  [8 KiB]   (boot env; empty for non-boot)
  vl_vdev_phys     (vdev_phys_t)          [112 KiB]
      vp_nvlist    [112K - sizeof(zio_eck_t)]   ← the packed pool config nvlist
      vp_zbt       (zio_eck_t)                          ← checksum of the nvlist
  vl_uberblock     [128 KiB]                    ← the uberblock ring
      VDEV_UBERBLOCK_COUNT = 128K / (1<<ashift), each slot = one uberblock_t
```

Region sizes on a leaf:

```/ssd/src/rust/zfs/include/sys/vdev_impl.h#L1-4
VDEV_LABEL_START_SIZE = 2 * 256K + 3.5M = 4 MiB   (2 labels at offset 0 + boot region)
VDEV_LABEL_END_SIZE   = 2 * 256K = 512 KiB        (2 labels at end of device)
VDEV_LABELS = 4                                    (2 at start + 2 at end)
```

> Note: earlier docs described "4 labels × 1 MiB" — that is a simplification. The
> **actual** region is the 256 K-label + boot layout above. The label-structural
> compare oracle (§9) must use these real numbers (mask the fields in §9). This does
> not affect interop (OpenZFS and OxideFS both use this layout) — it only affects
> the *documented* size. Keep the docs consistent when updated.

### 5.5 `uberblock_t` (the per-label pool state — `include/sys/uberblock_impl.h`)

```/ssd/src/rust/zfs/include/sys/uberblock_impl.h#L1-6
ub_magic (UBERBLOCK_MAGIC), ub_version (SPA_VERSION), ub_txg (last sync txg),
ub_guid_sum (sum of all vdev guids), ub_timestamp (UTC), ub_rootbp (blkptr_t → MOS
objset), ub_software_version, ub_mmp_*, ub_checkpoint_txg, ub_raidz_reflow_info
```

The `ub_rootbp` is the `blkptr_t` to the MOS objset; it is only *meaningful* once
the pool unit (§8) has created the MOS. The label unit stores/compares it opaquely.

### 5.6 Label operations (read / write / destroy)

- **Init (create):** `vdev_label_init(vd, txg, isreplacing)` — write the 4 labels
  with the initial config nvlist + an uberblock at the chosen slot; sets `vdev_guid`
  (random) and `vdev_guid_sum` (sum of self + children — the **guid_sum** interop
  check: a child's `guid_sum` must equal the parent's when read back, else
  `VDEV_AUX_BAD_GUID_SUM`).
- **Write (each sync):** `vdev_uberblock_sync` / `vdev_label_sync`
  (vdev_label.c:1812/1970), driven per txg from §7 (`spa_sync`) via
  `vdev_config_sync` (vdev_label.c:2114; called at spa.c:5958 on create and
  spa.c:~10893 in the sync loop) — update the uberblock (highest-txg slot wins) +
  config on each leaf's 4 labels. This is the label write path.
- **Read (import):** `vdev_label_read_config(vd, txg)` (vdev_label.c:845) +
  `vdev_uberblock_load` (vdev_label.c:1671) + `vdev_uberblock_compare`
  (vdev_label.c:1570) — read all 4 labels, pick the best (highest txg), unpack the
  config nvlist, verify `vp_zbt` + `ub_guid_sum` matches the loaded tree. This is
  the import entry and the **interop** proof.
- **Destroy state:** (this tree has no zeroing `vdev_label_clear`) — §8
  `spa_destroy` → `spa_export_common(POOL_STATE_DESTROYED)` (spa.c:7728) sets the
  pool state, `vdev_config_dirty(rvd)`, `spa_final_txg = last_synced_txg +
  TXG_DEFER_SIZE + 1`; `spa_unload()`'s final sync writes that destroyed state into
  every leaf's labels (P04: "labels cleared" = a subsequent `zpool import` finds
  state=destroyed and rejects it).

### 5.7 TDD invariants (red-green contract for §5)

1. **Label round-trip:** `init` → read back → config nvlist + uberblock
   byte-identical (modulo masked fields); 4 labels all present at the correct
   offsets (§5.4).
2. **`ub_guid_sum` self-consistency:** root `guid_sum` == Σ(all leaf guids); a
   mismatch on import → `VDEV_AUX_BAD_GUID_SUM` (reject).
3. **Destroy-state round-trip:** after the final sync of a destroy, every leaf's
   labels carry `POOL_STATE_DESTROYED`; `vdev_label_read_config` + the state check
   reject the pool (P04 outcome).
4. **`vp_zbt` — written zero, never verified.** The 40-byte `vp_zbt` field
   immediately after the `vp_nvlist` config is **zeroed on write and never
   checksummed or verified on read** — matching the C reference, which does not
   populate or check it. Writing a real checksum here would **break byte
   parity** with OpenZFS (which leaves the bytes zero), so we deliberately do
   not. (Earlier draft of this plan claimed a config-nvlist checksum verified
   on read; that was incorrect and is retracted.) Label-selection fallback is
   driven by `ub_guid_sum` + txg/timestamp ordering (invariants #1–#3), not by
   `vp_zbt`.
5. **Byte-parity oracle:** for a single pool and a mirror pool, the 4 label regions
   byte-diff to zero vs the OpenZFS golden (mask guid/path/txg/timestamp — §9).

---

## 6. Dependency unit: **metaslab** — stable allocation

### 6.1 Purpose & Rust home

- **Purpose:** per-leaf **allocation**: a range tree of allocatable/free ranges so
  a `blkptr_t` (vdev id, offset) is stable across import and *byte-identical* to
  OpenZFS for the same workload.
- **Rust home:** `oxidefs-zfs::metaslab`. `no_std`, `Send + Sync`, no `unsafe`.
- **Depends on:** `oxidefs-zfs::util::range_tree`, (pool→DMU for on-disk
  persistence).
- **Depended on by:** §7 txg (metaslab sync each cycle), §8 pool (MOS write).

### 6.2 C source & port list

C source: `module/zfs/metaslab.c` (6510 L). Backing store (byte-compat):
`module/zfs/space_map.c`, `module/zfs/space_reftree.c`.

Port (implement):

```/ssd/src/rust/zfs/module/zfs/metaslab.c#L1-12
metaslab_init / metaslab_add / metaslab_remove
metaslab_alloc / metaslab_alloc_sync
metaslab_free / metaslab_free_sync
metaslab_claim / metaslab_unclaim / metaslab_reassign      (minimal, mirror claim)
metaslab_space / metaslab_rebalance / metaslab_get_alloc / metaslab_get_free
metaslab_set_size / metaslab_txg_sync
// backing store (byte-compat): space_map_alloc/free, space_reftree_* (MOS form)
```

### 6.3 Functions to **IGNORE** for the disk + mirror MVP

- `metaslab_load` / `metaslab_sync` — the **space_map-backed persistence**; the
  on-disk (MOS) form is realized in §8 once DMU/ZAP exist. The *alloc policy*
  (offset selection) is byte-compatible and unit-testable now, in-memory.
- The **metaslab_group / metaslab_class** multi-class machinery for **special vdev /
  embedded log / l2cache** classes — only the **primary** class is implemented
  (rule §2). The single-disk / single-mirror-group path is the MVP.
- The **full** `metaslab_rebalance` reassignment across many txgs — keep the minimal
  version needed for mirror `claim`/`reassign` correctness (§6.4); the K7-scale
  rebalance is deferred.
- `metaslab_alloc` "near" preference + the hash-based *group* selection beyond what
  a single leaf needs (see §6.5 for the byte-compat requirement on the policy).

### 6.4 Alloc / free / claim

A `metaslab_t` per **leaf** vdev: a **range tree** of allocatable ranges plus
per-txg dirty/claim tracking.

- `metaslab_init` / `metaslab_add` / `metaslab_remove` — build the free range from
  `[meta_size, size)` (data region minus meta region), respecting `min_asize` and
  `min_alloc` (`vdev_metaslab_set_size` sets the meta region size from the leaf
  `asize`).
- `metaslab_alloc` / `metaslab_alloc_sync` — claim a range of `asize` bytes, return
  a pool offset; `metaslab_free(_sync)` returns it. These produce the **offset** in
  a `blkptr_t` (vdev id = leaf, offset = this). **This is what makes a pool's data
  layout stable across import** (binary-compat: same alloc policy ⇒ same `blkptr`
  offsets for the same workload).
- `metaslab_claim` / `metaslab_unclaim` / `metaslab_reassign` — ownership transfer
  across txg boundaries (a block written by one leg before a fault is "claimed" by
  the survivor); needed for mirror `E_PARTIAL_WRITE` correctness + K7 repair.
- `metaslab_space` / `metaslab_get_alloc/get_free` / `metaslab_rebalance` —
  free/used accounting surfaced in `zpool status` (`free`/`allocated`).
- `metaslab_txg_sync` — flush dirty ranges into the metaobjset (via DMU, Layer 4)
  during `spa_sync`.

**MVP invariants:** alloc is monotone within a txg; a mirror leg's free range is
independent per leaf (each leg allocates its own copy of the same logical offset —
`metaslab_reassign`/`claim` keep them consistent after a fault); free+alloc == total
data size; a 0-byte free after full alloc (P01 "capacity within tolerance").

### 6.5 Region & group policy (byte-compat — do not skip)

OpenZFS divides a leaf into **metaslab regions** (default 256 MiB each, capped) and
holds them in a `metaslab_group`; `metaslab_alloc` first picks a region, then finds
a hole within it via the `space_map`. For **byte-for-byte parity** (§0.4) the same
workload must yield the **same region and the same offset**:

- Reproduce the region size and the group's region list exactly.
- Reproduce the region-selection order (`metaslab_alloc` → `metaslab_group_alloc`)
  exactly.
- Reproduce the within-region hole-finding (`space_map` allocation order) exactly —
  this is why `space_map.c`/`space_reftree.c` are the **byte-compat backing store**
  of this unit (their *in-memory* allocation order is unit-testable now; their
  *MOS persistence* is deferred to §8).

> Performance be damned (§0.2): if a naive scan of the range tree gives the correct
> offset, prefer it over a premature `space_map` port. But the **resulting offset**
> must match OpenZFS — that is the test, not the implementation.

### 6.6 TDD invariants (red-green contract for §6)

1. **Alloc monotonicity** within a txg; free+alloc == total data size.
2. **Same-workload offset parity:** a deterministic alloc/free sequence yields the
   same `blkptr` offsets as the OpenZFS golden (the strongest byte-compat signal).
3. **Claim/unclaim/reassign** correctness for a mirror leg that faults mid-write
   (`E_PARTIAL_WRITE` path, §4.6).
4. **0-byte free** after full alloc (P01 capacity within tolerance).
5. **Single-leaf group** reduction: the multi-class/group machinery is provably
   unused for a single disk / single mirror (only the primary class).

---

## 7. Dependency unit: **txg** — the commit engine

### 7.1 Purpose & Rust home

- **Purpose:** the **commit engine**. Three phases per sync cycle, driven by a
  `spa_sync` callback (the pool's commit point): quiesce dirty state, run the sync
  callbacks (metaslab → MOS, vdev config → labels), then write the uberblock at the
  new txg slot and advance the txg.
- **Rust home:** `oxidefs-zfs::txg`. `no_std`, `Send + Sync`, no `unsafe`.
- **Depends on:** vdev (§4), labels (§5), metaslab (§6); (pool→`dsl_pool_sync`
  for the MOS sync callback).
- **Depended on by:** §8 pool (`spa_sync`), ZIL/fsync (`txg_wait_synced`).

### 7.2 C source & port list

C source: `module/zfs/txg.c` (1098 L).

Port (implement):

```/ssd/src/rust/zfs/module/zfs/txg.c#L1-6
spa_txg_open / spa_txg_sync / spa_txg_quiesce / spa_txg_wait_synced / spa_txg_sync_callbacks
```

### 7.3 Functions to **IGNORE** for the disk + mirror MVP

- The **`dsl_pool_sync` body itself** — that is §8 / Layer 7 (DSL). This unit only
  *calls* the registered sync callback; it does not implement the MOS sync.
- The **scan/resilver txg hooks** (`txg` branches that call into the K7 scan engine)
  — keep the seams, return the §2 refusal for the scan work.
- The **log (SLOG) / l2cache** txg paths — refused (§2).

### 7.4 Open / sync / quiesce

```/ssd/src/rust/zfs/module/zfs/txg.c#L1-9
txg_open()        → sp_sync = dsl_pool_sync (§8); vdev_config_dirty
txg_sync()        → 1. quiesce dirty (dmu_tx, arc write-back)
                    2. spa_txg_sync_callbacks (metaslab sync → MOS, vdev config → labels)
                    3. vdev_label_write (uberblock at new txg slot) + txg++
txg_quiesce()     → wait for in-flight I/O / async work to drain
txg_wait_synced() → block until a given txg is closed (used by ZIL/fsync)
```

**Single/mirror relevance:** the txg is vdev-type *agnostic*, but the **config
sync** step writes the per-vdev state (§4.7) into each leaf's label (§5), and the
**metaslab sync** writes each leaf's allocation (§6). A mirror's `DEGRADED`/`FAULTED`
state must be durably recorded (labels) so `status` after a reload shows it — and so
OpenZFS sees the same state (interop).

### 7.5 TDD invariants (red-green contract for §7)

1. A **create → sync → import** cycle preserves the txg, the config, and the
   allocation.
2. A **state change** (fault) is reflected in the labels after the next sync.
3. `txg_wait_synced` returns only after the uberblock at that txg is on disk.
4. **Phase ordering:** config-sync → metaslab-sync → uberblock-write is asserted by
   the order of mock `BlockIo` writes (the golden oracle for the write order).

---

## 8. Dependency unit: **pool** (`spa`) — the composer

### 8.1 Purpose & Rust home

- **Purpose:** composes vdev + labels + metaslab + txg into a **pool**: create /
  import / destroy / status, the metaobjset (MOS), and the feature set. This is the
  only unit that needs the data layers (DMU/ZAP/ZIL/ARC).
- **Rust home:** `oxidefs-zfs::spa`. `no_std`, `Send + Sync`, no `unsafe`.
- **Depends on:** `oxidefs-zfs::vdev` (§4), `::labels` (§5), `::metaslab` (§6),
  `::txg` (§7), `::arc`, `::dmu`, `::zap`, `::zil`.
- **Depended on by:** ZIL, DSL, ZPL, ZVOL.

### 8.2 C source & port list

C source: `module/zfs/spa.c` (12028 L), plus `spa_stats.c`, `spa_config.c`,
`spa_misc.c` (the status/config bookkeeping). Refuse `spa_checkpoint.c`,
`spa_errlog.c`, `spa_history.c`, `spa_log_spacemap.c` (see §8.3).

Port (implement):

```/ssd/src/rust/zfs/module/zfs/spa.c#L1-16
spa_create (spa.c:7072) / spa_load / spa_activate / spa_add
spa_get_stats / spa_all_configs / spa_load_common / spa_import / spa_export
spa_destroy / spa_destroy_state / spa_sync / spa_sync_ready / spa_sync_done
spa_pool_size / spa_free / spa_space_update / spa_load_impl / spa_vdev_*
spa_feature_*      // MVP: enable the baseline features only (§8.6)
// spa_stats.c / spa_config.c / spa_misc.c: the status/config bookkeeping for §8.5
```

### 8.3 Functions to **IGNORE** for the disk + mirror MVP

- `spa_checkpoint*` (`spa_checkpoint.c`) — checkpoint/rollback; refused (§2).
- `spa_errlog*` (`spa_errlog.c`) — the event/error log; recognize the property,
  defer the store.
- `spa_history*` (`spa_history.c`) — the `zpool history` log; defer.
- `spa_log_spacemap*` (`spa_log_spacemap.c`) — SLOG spacemaps; refused (§2).
- The **raidz/draid/indirect/rebuild/removal/top/attach** branches in `spa.c`
  (e.g. `spa_vdev_reattach`, `spa_vdev_remove`, `spa_vdev_top_*`) — refused (§2).
- The **special-vdev / l2cache / embedded-log** branches in `spa.c`.

### 8.4 create / import / destroy / status

```/ssd/src/rust/zfs/module/zfs/spa.c#L1-9
struct Spa {
    name: String, guid: u64,
    top: VdevId,                // the ROOT vdev
    config: Nvlist,             // ZPOOL_CONFIG_* tree (the wire surface)
    mos: Option<ObjsetId>,      // metaobjset (MOS), from ub_rootbp
    features: FeatureSet,       // MVP baseline set only
    txg_state: TxgState,
    state: SpaState,            // ACTIVE / IMPORTED / CREATING / DESTROYING
}
```

- **`spa_create(spa, zplprops)`** (spa.c:7072): parse the config nvlist (single or
  mirror) → build the vdev tree (root→mirror(s)→disk(s)) → `vdev_open` (labels
  initialized, §5) → `metaslab_init` per leaf (§6) → create the metaobjset
  (`dsl_pool_create`, Layer 7, via DMU) → first `txg_sync` (§7; labels + MOS +
  metaslab all committed). **This is P01/P02's core.**
- **`spa_import` / `spa_load`**: `vdev_label_read_config` (§5) on each candidate
  leaf → build the tree from the **label** config (not the passed nvlist) → verify
  `ub_guid_sum` + version + features → `vdev_open` (read-only) → `metaslab` from
  labels → `dsl_pool_init` (Layer 7). **This is the interop proof.**
- **`spa_destroy`**: `spa_export_common(POOL_STATE_DESTROYED)` (spa.c:7728) — set
  the destroyed state, dirty the config, push `spa_final_txg`, then `spa_unload()`
  does the final sync that writes the state into every leaf's labels
  (`vdev_config_sync`, vdev_label.c:2114). P04 outcome: `zpool import` finds the
  destroyed state and rejects it → "labels cleared" from the user's POV → drop the
  tree.
- **`spa_get_stats`**: build the config nvlist exactly as OpenZFS
  (`ZPOOL_CONFIG_*`, `ZPOOL_VDEV_*`: type, guid, path, state, aux, size, allocated,
  free, children, …) so `opool status -v` renders identically (P03).
- **`spa_pool_size` / `spa_free` / `spa_space_update`**: capacity/used math for
  status; mirror "size" = one leg's size (not N×), "free" = the min across legs
  (the pool's usable space is bounded by the smallest leg).

### 8.5 Status / config rendering (interop surface)

`spa_stats.c` / `spa_config.c` / `spa_misc.c` produce the `ZPOOL_CONFIG_*` /
`ZPOOL_VDEV_*` nvlist tree. Rules:

- Keys, ordering, and values must match OpenZFS **byte-for-byte** after masking
  (§9). The nvlist codec is `oxidefs-nvpair` (shared with §5).
- The existing `oxidefs-core::vdev::Vdev`/`VdevState` model is reused for the
  `opool status` **rendering** (K0) — the in-kernel `oxidefs-zfs::vdev` is the real
  engine; map one to the other at the ioctl boundary so `status` output is
  unchanged.

### 8.6 Features (recognize + refuse, §0.5)

Enable only the **baseline** feature set (`spa_feature_*`) that a 2.4-era OpenZFS
pool uses by default (e.g. `embedded_data`/`empty_bpobj` as appropriate, `lz4`
compress). Return `VDEV_AUX_UNSUP_FEAT`/`VERSION_NEWER` for anything newer, with
OpenZFS-identical text (interop safety: refuse to import a pool using a feature we
do not understand, rather than misread it).

### 8.7 TDD invariants (red-green contract for §8)

- **P01:** `create single` → `status` ONLINE, capacity within tolerance, one disk
  child.
- **P02:** `create mirror` → `status -v` shows the mirror + 2 disk children,
  ONLINE; `free` = leg size; data round-trips with both legs present.
- **P03:** normalized `status`/`status -v`/`list` diff vs OpenZFS is empty (mask
  guid/path/txg-counters).
- **P04:** `destroy` → labels cleared (verified by OpenZFS `zpool import` failing
  to find it); `-f` required if datasets remain.
- **Interop:** create on OxideFS → `rmmod oxidefs`, `insmod zfs`, `zpool status`
  reports the pool ONLINE with the same config tree (label byte-compat, §9).
- **Refuse matrix:** a config using a refused type/feature (§2/§8.6) is recognized
  and refused with OpenZFS-identical text (create, attach, and import paths).

---

## 9. Binary-compatibility obligations (the label oracle)

This layer carries **binary-compat check #3 (label structural compare)** and most of
the on-disk identity. Concretely, a Python script parses both label sets and asserts
field-for-field equality **after masking**:

| Field | Mask / expected |
|---|---|
| `spa_guid`, per-`vdev_guid` | masked (random per create) |
| `ub_guid_sum` | **not** masked *within* a pool — it must be self-consistent (Σ leaf guids) on both backends |
| `vdev_path` / device path | masked (loop device names differ) |
| `ub_txg`, `ub_timestamp` | masked (sync-time dependent) |
| config nvlist keys/values, `vdev_state`, `vdev_aux`, `asize`/`min_asize`/`min_alloc`, metaslab free/alloc | **must be equal** for the same pool shape (single vs mirror) |
| `vl_vdev_phys.vp_zbt` (nvlist checksum) | verifies (not compared bytewise) |

Plus: **`opool status -v` (P03) normalized diff empty** vs `zpool status -v` for the
same pool (the config nvlist is the wire surface), **same-workload metaslab offset
parity** (§6.6), and **import interop** (an OxideFS-created pool imports clean on
OpenZFS and reports ONLINE — K3 gate).

---

## 10. Checking (green gate)

**Gate — Layer 2 is done when ALL hold:**
1. **Unit tests (std, in-memory `BlockIo` per leg) all green** (§4.8, §5.7, §6.6,
   §7.5, §8.7).
2. **P01 / P02 / P03 / P04 green** (`PLAN_integration_test_harness.md`): single
   create+status, mirror create+status (2 legs), normalized status/list diff empty,
   destroy with labels cleared.
3. **Label structural compare (binary-compat check #3) green** for a single pool and
   a mirror pool (mask per §9).
4. **Interop:** OxideFS `create` → OpenZFS `import`/`status` reports ONLINE +
   identical config tree (and the reverse). The strongest proof the labels + config
   + metaslab are byte-compatible.
5. **Refuse matrix green:** every refused type/feature (§2/§8.6) is recognized and
   refused with OpenZFS-identical text (create, attach, import).
6. **ABI:** `vdev_state_t`/`vdev_aux`/`VDEV_TYPE_*`/`uberblock_t` values/offsets
   match the C headers (generated-table + golden-offset tests).
7. **`no_std` build green:** `oxidefs-zfs::vdev|labels|metaslab|txg|spa` +
   `oxidefs-kernel` compile `no_std` with no `std` link and no `unsafe`.

**Consuming gates:** K2 (P01/P03/P04), K3 (P05/P06 import/export), K7 (P07–P09
scrub/attach build on the mirror state machine + `dtl`/`claim` seams here).

---

## 11. Risks & mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| Mirror error aggregation / drop path wrong | silent data loss or a healthy pool reported faulted | The `ZIO_WAIT_ANY_OK` + `inherit_child_errors` logic is unit-tested in Layer 1; the corrupt-leg / device-loss matrix in §4.6 is the mirror gate; cross-check against OpenZFS P07 (corrupt a leg, scrub, repair). |
| Label layout/offset mismatch | import interop fails (the #1 risk for the whole plan) | Use the **exact** `vdev_label_t`/`uberblock_t`/region sizes from the C headers (§5.4); the label round-trip + `ub_guid_sum` + cross-backend import tests are the oracle; add a byte-diff of the 4 label regions between backends (K3). |
| `metaslab` alloc offset differs from OpenZFS | two pools with the same workload have different `blkptr` layouts → not interchangeable byte-for-byte | Reproduce the **same** region/alloc policy verbatim (§6.5); the same-workload offset-parity test (§6.6) is the oracle. |
| Config nvlist drift | `status -v` diverges; interop config read fails | Build the config nvlist with the exact `ZPOOL_CONFIG_*`/`ZPOOL_VDEV_*` keys; P03 normalized-diff is the test; K0's nvlist codec guarantees the pack format. |
| Concurrency in mirror fan-out (`no_std`) | UAF on a dropped child, deadlock | DAG under `oxidefs-safe` locks + atomic counters (Layer 1); the "first-success drop losers" path is a dedicated std test; config-lock ordering pinned in §4.4. |
| `unsafe` sneaks in (rule §0.2) | unsoundness in the kernel module | `-D unsafe_op_in_unsafe_fn`; no `unsafe` blocks in the engine; the only FFI boundary is the `oxidefs-kernel` shim. |
| `std` linked into a kernel crate (rule §0.3) | module fails to load | `no_std` + `extern crate alloc` wired to the kernel allocator; CI asserts no `std` link for the module crates. |
| Feature/version skew on import | misread a newer pool | Refuse on `VERSION_NEWER`/`UNSUP_FEAT` (identical OpenZFS text) instead of guessing (§8.6); enable only the baseline feature set. |
| Recognizing a type but *not* refusing it (rule §0.5) | a half-implemented vdev silently misbehaves | The §2 recognition table is the single source of truth; the refuse matrix test (§10.5) covers create/attach/import. |

---

## 12. See also

- `PLAN_LAYERS.md` — stack map, scope lens, cross-cutting constraints, `oxidefs-zfs` crate.
- `PLAN_LAYER_01_zio.md` — the I/O object, `ZIO_WAIT_*`, error classes this layer drives.
- `PLAN_LAYER_03_arc.md` … `PLAN_LAYER_06_zil.md` — the data/metadata layers the pool
  layer (mos) is built on.
- `PLAN_LAYER_07_dsl.md` — `dsl_pool_create`/`dsl_pool_sync` that `spa_create`/
  `txg_sync` call into.
- `PLAN_K2.md` (the operation this layer implements), `PLAN_K3.md` (import/export),
  `PLAN_K7.md` (scrub/attach — the mirror repair policy on top of this layer).
- `PLAN_binary_compatibility.md` check #3 (label structural compare), #1 (golden
  offsets for `uberblock_t`/config).
- `PLAN_integration_test_harness.md` — P01–P04, P07–P09.
- C reference root: `/ssd/src/rust/zfs`.

---

## 13. Deliberately not implemented — and how to implement each

The build-out deliberately lands the shippable `root`/`disk`/`mirror` core and
refuses everything else with OpenZFS-identical text (rule §0.5). This section is
the **implementation roadmap**: it lists every deliberately-missing surface
**in order of importance**, leads with the **`file` vdev** (the prerequisite for
testing *real* pools), and for each gives a concrete, code-grounded path — what
to build, which functions/files to touch, the C reference (§0.6), the red-green
tests (§0.1), and the byte-compat oracle (§9) that flips it from *refused* to
*done*.

> Every entry below is **still refused today** — the §2 type table is the live
> source of truth and is not changed by this section. This section is what each
> entry *becomes* and *how*; a feature is marked *implemented* only when its §10
> green gate passes and its §9 oracle is in.

### 13.1 What is deliberately out of the MVP, ranked by importance

Importance is ordered by **what unblocks the next real capability** (a *real
pool* = persistent, cross-process, OpenZFS-byte-identical) and by how commonly
the surface is used in production. The `file` vdev is #1 because without it we
cannot test real pools at all.

| # | Feature (still refused) | C reference | Unblocked by / blocks | Why it matters |
|---|-------------------------|-------------|-----------------------|----------------|
| 1 | **`file` vdev** (file-backed leaf) — ✅ **implemented** (§13.2) | `vdev_file.c` | needs `BlockIo` (exists) | test real pools in CI without root/loop devices; byte-compat with OpenZFS file pools |
| 2 | **on-disk metaslab space map** | `space_map.c`, `space_reftree.c` | needs DMU/ZAP (L4/L5) | a pool must survive import/restart with allocated blocks |
| 3 | **`raidz` vdev** | `vdev_raidz.c`, `vdev_raidz_io.c` | needs the vdev data path | most common production topology after mirror |
| 4 | **`spare`/`replacing`/`top` + attach/replace/detach** | `vdev_spare.c`, `vdev_replace.c`, `vdev_top.c`, `spa_attach*` | needs resilver (#5) | topology mutation: `zpool attach`/`replace`/`offline`/`online` (K7) |
| 5 | **resilver / scrub / scan** | `vdev_resilver.c`, `spa_resilver.c`, `dsl_scan.c` | needs mirror DTL + DSL (L7) | data repair + integrity: `zpool scrub` (K7) |
| 6 | **`log` (SLOG) + metaslab `log` class** | `vdev_log.c`, ZIL (L6) | needs ZIL | `zfs sync` write durability |
| 7 | **`l2cache` (L2ARC)** | `vdev_l2cache.c`, ARC (L3) | needs ARC | read cache on SSD |
| 8 | **special vdevs + metaslab `special` class** | `spa_add_special*` | needs the metaslab classes | `-o special` / special-allocation classes |
| 9 | **checkpoint** | `spa_checkpoint*`, `dsl_pool_checkpoint` | needs DSL (L7) | `zpool checkpoint` / `zfs rollback` |
| 10 | **errlog / history / feature negotiation** | `spa_errlog*`, `zfs_feature_*` | needs ZAP (L5) | `zpool status` errlog, `zpool history`, version/feature gates |
| 11 | **`draid` / `dspare`** | `vdev_draid.c`, `vdev_draid_spare.c` | needs raidz (#3) | DRAID — next-gen raidz |
| 12 | **`indirect` vdev (DMR / zbs)** | `vdev_indirect.c` | needs everything above | dynamic migration remapping |

The rest of this section details each entry in that order.

### 13.2 (1) `file` vdev — ✅ **implemented**

**Why first.** Every other missing *vdev* type is a data-path feature (raidz
parity, DRAID geometry…). The `file` vdev is the **only** one that turns the
in-memory test harness into a *real* pool: a create → label → config → metaslab
→ txg → import round-trip against a **persistent, cross-process backing file**,
with no root, no loop devices, and full byte-compat against OpenZFS (which is
exactly what `zpool create tank /tmp/pool.img` produces). Until it lands,
"real pools" means only the in-memory `MemDevice` the `spa` tests use.

**What exists today (verified in code).**

- `vdev/file.rs`: `file_new()` exists; `file_open()` and `file_io_start()` both
  return `Error::NotSupported`. `VdevKind::File` sits in the *refused* arm of
  `vdev_open`/`vdev_close`/`vdev_io_start`/`vdev_io_done`/`vdev_asize_to_psize`/
  `vdev_psize_to_asize`/`vdev_validate` in `vdev/mod.rs`.
- `vdev/mod.rs` has `new_disk`/`new_root`/`new_mirror` but **no `new_file`**.
- `spa/mod.rs::Spa::create` takes `leaves: Vec<(String, &'a dyn BlockIo, u64)>`
  (path, device, psize) and builds **every** leaf as `Vdev::new_disk` — it cannot
  produce a `File` vdev at all.
- `spa/mod.rs::build_node` (import) *recognizes* `File` as a leaf but coerces it
  to `Vdev::new_disk`, so re-syncing an imported file pool would emit
  `type:"disk"` — a **byte-compat bug**.
- `vdev/label.rs::node_config` already emits `"type": vd.kind.name()` (a `File`
  kind → `"file"`) and `"rotational": 1` for leaves.
- The I/O plumbing is **ready**: `oxidefs_kernel::blockio::BlockIo` (object-safe,
  `Send + Sync`), wrapped by `io::zio::BlockIoExecutor`; a real `std::fs::File`-
  backed `BlockIo` (`FileBlockIo`) already exists in `blockio.rs`'s tests.
- `vdev/disk.rs` is the leaf template to copy: `disk_open` (geometry / `ashift` /
  `VDEV_LABEL_START_SIZE`), `disk_io_start` (offset translate +
  `zio.execute(executor)` + stats), `disk_io_done` (stats + fault).

**How to implement.**

1. **Promote a production `FileBlockIo`** into `oxidefs_kernel::blockio`.
   Userspace: `std::fs::File` + `seek`/`read_exact`/`write_all`/`flush` (the
   existing test impl, `std`-gated). Kernel: open the path and serve
   `read`/`write`/`flush` from `pread`/`pwrite`/`fdatasync` (the same `BlockIo`
   surface). Keep the OS detail in `oxidefs-kernel`, never in the leaf logic —
   this is the "leaf behind `BlockIo`" the rest of the plan assumes.
2. **Implement the leaf body in `vdev/file.rs`** as a near-copy of
   `vdev/disk.rs`, with `kind: File`:
   - `file_open`: read the file size (the leaf `psize` is already carried in the
     `Spa::create` `leaves` tuple), set `ashift` (backing-fs block size, else
     default 12), set `meta_size = psize − VDEV_LABEL_START_SIZE` (a file vdev
     has the **identical** 4-label layout to disk), `min_asize = 1 << ashift`,
     state `HEALTHY`.
   - `file_io_start`: **same** offset translation as disk
     (`offset + VDEV_LABEL_START_SIZE`), then `zio.execute(executor)`; record
     stats.
   - `file_io_done`: **same** as disk (on error → stats +
     `vdev_set_state(Faulted, IoFailure)`).
   - `file_asize_to_psize` / `file_psize_to_asize`: **same**
     `VDEV_LABEL_START_SIZE` as disk.
   - `file_validate`: like disk (size ≥ minimum; label magic on import).
3. **Wire the dispatch in `vdev/mod.rs`**: pull `VdevKind::File` out of the
   refused arm into `vdev_open`/`vdev_close`/`vdev_io_start`/`vdev_io_done`/
   `vdev_asize_to_psize`/`vdev_psize_to_asize`/`vdev_validate`, delegating to
   `file::*` exactly as `Disk` delegates to `disk::*`.
4. **Let `Spa::create` produce a `File` leaf.** The `leaves` tuple is
   `(path, &dyn BlockIo, psize)` — give it the leaf **kind**:
   - *(a) Path inference (OpenZFS-faithful MVP):* block device (`/dev/…`) →
     `Disk`; regular file → `File` (OpenZFS keys this off `S_ISBLK` vs `S_ISREG`).
   - *(b) Explicit kind:* extend the leaf to `(path, kind, &dyn BlockIo, psize)`
     so the CLI/tool that opened the file declares it. Cleanest and unambiguous.

   Either way, add `Vdev::new_file` in `vdev/mod.rs` (mirroring `new_disk`) and
   have `Spa::create` call the right constructor.
5. **Fix `build_node` (import)**: in the `match kind` arm, use
   `VdevKind::File => Vdev::new_file(path, guid)?` (not `new_disk`), so an
   imported file pool keeps `kind: File` and `node_config` re-emits `type:"file"`.
6. **`rotational` parity:** OpenZFS records the backing device's rotational flag
   on a file vdev; match the reported value (confirmed against the golden in step
   8).

**Red-green tests (§0.1) + byte-compat oracle (§9).**

- **Round-trip (the "real pool" smoke test):** `Spa::create` over a `FileBlockIo`
  temp file → labels on all 4 slots → `Spa::import` over the *same file* →
  `type == "file"`, `path == <file>`, `guid` stable, state `HEALTHY`.
- **Cross-process persistence:** an integration test that creates a pool at a
  path, drops it, and re-imports the same file (the property the in-memory tests
  lack).
- **Byte-compat oracle:** golden `zpool create -f tank /tmp/golden.img` (guid /
  path / txg / time masked, §9) vs. OxideFS `Spa::create("tank", [file])` — config
  key order, `type:"file"`, and the label set must diff clean.
- **Error parity:** a file smaller than (label regions + minimum data) →
  `VDEV_AUX_TOO_SMALL`, `CANT_OPEN`, OpenZFS text.
- **`no_std`:** the `vdev/file.rs` body compiles `no_std`; only the `FileBlockIo`
  backend needs `std` / the kernel `fdio` shim (kept in `oxidefs-kernel`).

**Gate.** Once green: `file` flips from *refused* to *implemented* in the §2
type table and in this table (#1). From here on, every later feature is tested
against a real file-backed pool.

### 13.3 (2) On-disk metaslab space map (durability)

**Why #2.** The file vdev gives a persistent backing, but a *real* pool only
means something if the **allocated blocks survive import**. Today
`Metaslab::sync` is a documented in-memory no-op and `Metaslab::rebalance` is a
no-op (`metaslab/mod.rs`), so a restarted pool re-opens with everything free.
This is the second half of "real pools" and the biggest single blocker to writing
data and reading it back across a restart.

**How to implement.**

1. Add the `space_map` object model (`metaslab/space_map.rs`): OpenZFS
   `space_map_t` (MVCC segment list) + `space_reftree` (MV reference tree) as the
   byte-compat backing (C: `space_map.c`, `space_reftree.c`).
2. `metaslab_load`: on import, read the space-map object from the MOS
   (DMU/ZAP, L4/L5) and rebuild each `Metaslab`'s free ranges.
3. `Metaslab::sync` (replace the no-op): on `spa_sync`, flush the dirty segments
   into the space-map object.
4. Wire `metaslab_txg_sync` into the txg engine (§7): the sync phase calls
   `metaslab_sync` for each leaf **before** the uberblock advances.
5. This is the one feature with a **hard dependency** on DMU/ZAP (L4/L5). Until
   then the file-pool tests are "create + re-import an unmodified pool"; after,
   they are "create + write + close + reopen, data intact."

**Tests/oracle.** Restart durability (allocate N blocks, sync, drop, re-import →
the same offsets still allocated, `status` free/allocated match); space-map
object byte-compat for the same alloc/free sequence (§9); sync-before-uberblock
ordering.

**Gate.** Requires DMU/ZAP (L4/L5). After it, a file-backed pool is genuinely
durable → the "real pool" bar is met.

### 13.4 (3) `raidz` vdev

**Why #3.** The most common production topology after mirror
(`zpool create … raidz1 …`); a byte-compat engine must round-trip a raidz
pool's config **and** data path.

**Today.** `VdevKind::Raidz` is refused; `vdev/raidz.rs` is a stub. C:
`vdev_raidz.c`, `vdev_raidz_io.c`.

**How to implement.**

1. Port the `vdev_raidz` state machine + `vdev_raidz_state_change`, and the raidz
   ops (open/close/io_start/io_done).
2. Add the parity **data transform** as a ZIO transform
   (`io::zio::ZioTransform`, via `zio_push_transform`): `vdev_raidz_transform`
   computes the parity legs from the data legs (XOR for raidz1; Reed–Solomon for
   raidz2/3).
3. `vdev_raidz_alloc`: allocation is one parity row (`asize`) at a time.
4. Pull `VdevKind::Raidz` out of the refused arm; `Spa::create`/`build_node`
   produce `Raidz` nodes.

**Tests/oracle.** 3-disk raidz create/import; a parity row written + read back;
one leg faulted → data recovered from parity (the raidz analog of §4.6's "corrupt
leg still reads"); golden raidz config (`type:"raidz"`, `columns`, per-leg
`psize`/`asize`) + parity bytes match OpenZFS (§9).

**Gate.** vdev data path (L1) ready; the parity math is a pure function of the
data (no DMU needed for the encoding itself).

### 13.5 (4) `spare` / `replacing` / `top` + attach / replace / detach

**Why #4.** Topology mutation is core operations: `zpool attach`, `zpool
replace`, `zpool offline`/`online`, `zpool detach`. C: `vdev_spare.c`,
`vdev_replace.c`, `vdev_top.c`, `spa_attach*`.

**How to implement.** `vdev_top` (the parent-of-children wrapper that makes a
child set swappable atomically) → `vdev_replacing` + `vdev_spare` (a
spare/replacement that resilvers into a faulted leg) → `spa_attach` /
`spa_detach` / `spa_replacedevice` (the mutation + in-use check + config-dirty +
label re-sync, under the config lock of §4.4). All ride on **resilver (#5)** to
fill the new leg.

**Tests/oracle.** mirror leg swap parity (the replaced leg's bytes == the
original); config `type:"spare"`/`"replacing"`/`"top"` round-trips.

**Gate.** needs resilver (#5). K7.

### 13.6 (5) resilver / scrub / scan

**Why #5.** Data repair + integrity: `zpool scrub`, `zpool status -v` repair,
corrupt-leg recovery. C: `vdev_resilver.c`, `spa_resilver.c`, `dsl_scan.c`.

**Today.** `vdev/mod.rs::Dtl` only has `add_range`/`need_resilver`;
`Metaslab::rebalance` is a no-op; there is no scan engine.

**How to implement.**

1. Complete the DTL: `vdev_dtl_get_alloc`/`get_free`/`need_resilver`/`txg_sync`,
   so a leg knows which blocks it is behind on.
2. `vdev_resilver` state machine + the `vdev_scan`/`dsl_scan` scrub walker (L7
   DSL) that rewrites each lagging region to the behind leg and verifies
   checksums.
3. `Metaslab::rebalance`: claim/reassign unreplicated space on leg restore.
4. Transitions: `DEGRADED → HEALTHY` on resilver completion; scrub progress in
   `status`.

**Tests/oracle.** corrupt-leg repair oracle (flip a byte in leg A → scrub restores
it from B; leg back `HEALTHY`); a `zpool status -v` byte-compat diff. K7.

**Gate.** full mirror data path + DSL (L7) for scrub.

### 13.7 (6) `log` (SLOG) + metaslab `log` class

**Why #6.** `zfs sync` write durability — ZIL commits to a low-latency log
device. C: `vdev_log.c` + ZIL (L6).

**How to implement.** Port `vdev_log` (a leaf with its own metaslab `log`
class) + the `log` metaslab class (refused today) + wire ZIL (L6) to log ZIOs.

**Tests/oracle.** a sync write lands on the SLOG vdev and is read back;
`type:"log"` + the `is_log=1` config key round-trips.

**Gate.** requires ZIL (L6).

### 13.8 (7) `l2cache` (L2ARC)

**Why #7.** Read cache on SSD. C: `vdev_l2cache.c` + ARC (L3).

**How to implement.** Port `vdev_l2cache`; the L2ARC writer/reader (L3) streams
evicted ARC entries.

**Tests/oracle.** an evicted entry is served from L2ARC on re-read;
`type:"l2cache"` round-trips.

**Gate.** requires ARC (L3).

### 13.9 (8) special vdevs + metaslab `special` class

**Why #8.** `zpool create -o special=…` / `-o special_small_blocks` — a dedicated
device for special allocation classes (compression metadata, encryption, small
blocks). C: `spa_add_special*`.

**How to implement.** Add the `special` metaslab class + the special-vdev
allocator + `spa_add_special` (attach the device + reserve space).

**Tests/oracle.** a small-block write lands on the special device;
`type:"special"` config round-trips.

**Gate.** metaslab classes (#6/#7 area) + the special allocator.

### 13.10 (9) checkpoint

**Why #9.** `zpool checkpoint` / `zfs rollback` — a second uberblock generation
+ DSL rollback. C: `spa_checkpoint*`, `dsl_pool_checkpoint`.

**How to implement.** The second (checkpoint) uberblock generation that keeps the
pool importable at an older txg + the DSL sync path that writes it.

**Tests/oracle.** create → write → `checkpoint` → import at the checkpoint txg →
data intact at that txg.

**Gate.** DSL sync path (L7).

### 13.11 (10) errlog / history / feature negotiation

**Why #10.** `zpool status` error log (ZAP-backed), `zpool history`, and the
feature/version negotiation surface (a newer feature on import →
`VDEV_AUX_UNSUP_FEAT` / `VERSION_NEWER`, §0.5/§8.6). C: `spa_errlog*`,
`zfs_feature_*`, `zpool history`.

**How to implement.** errlog as a ZAP object (L5); history log; harden import's
feature/version check to refuse with OpenZFS-identical text.

**Tests/oracle.** `zpool status` errlog byte-compat; an OpenZFS config carrying a
newer feature is recognized and refused with exact text.

**Gate.** ZAP (L5) for errlog/history; import hardening (K3) for features.

### 13.12 (11) `draid` / `dspare`

**Why #11.** DRAID — next-gen raidz with variable column widths + spare
columns. C: `vdev_draid.c`, `vdev_draid_spare.c`.

**How to implement.** After raidz (#3), port the DRAID geometry (variable column
widths, per-column `psize`) and the spare-column logic.

**Tests/oracle.** a draid pool's config (`type:"draid"`, column descriptors) +
data path round-trip vs. OpenZFS.

**Gate.** raidz (#3).

### 13.13 (12) `indirect` vdev (DMR / zbs)

**Why #12.** Dynamic Migration Remapping — the most complex topology; remaps
blocks across the pool. C: `vdev_indirect.c`.

**How to implement.** The DMR / zbs indirection model; the `indirect` vdev is the
leaf that records the remap; last because it depends on everything above.

**Tests/oracle.** a remapped block resolves through the `indirect` vdev to the
right physical offset, matching OpenZFS.

**Gate.** everything above.

### 13.14 Landing order (keep each step independently green)

Land in the order of §13.1 so every step stays green on its own:

1. **`file` vdev** — the real-pool enabler (no data-path change; a leaf behind
   `BlockIo`).
2. **on-disk metaslab space map** — with #1, a file-backed pool becomes genuinely
   durable ("real pools").
3. **`raidz`** — data path, no topology mutation.
4. **`spare`/`replacing`/`top` + attach/replace/detach** — K7.
5. **resilver / scrub** — K7 repair.
6. **`log`/`l2cache`** — with ARC/ZIL.
7. **special vdevs.**
8. **checkpoint / errlog / history / features** — with DSL/ZAP.
9. **`draid`/`dspare`.**
10. **`indirect`.**

Every step re-runs the §10 green gate and adds its own oracle to §9 before it is
marked *implemented* in the §2 type table and in this section.

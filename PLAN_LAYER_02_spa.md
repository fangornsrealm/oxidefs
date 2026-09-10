# Layer 2 — SPA: vdevs (single + mirror), labels, metaslab, txg, pool

> One of the 9 layer plans in the ZFS-compatible engine (`PLAN_LAYERS.md`).
> **Build order:** 2 of 9. The **vdev I/O engine** (single + mirror + labels) is
> built and unit-tested *first* (depends only on ZIO). The **pool layer** (metaslab
> + txg + `spa_create/import/destroy` on top of a metaobjset) is layered on *after*
> DMU/ZAP/ZIL exist. This one file covers both halves; §4.1–4.5 are the engine,
> §4.6–4.9 are the pool layer.
> **Depends on:** `oxidefs-zfs::io` (ZIO), and for the pool layer: `::arc`, `::dmu`,
> `::zap`, `::zil`. **Depended on by:** ARC, ZIL, DSL, ZPL, ZVOL.
> **K-phase gate(s) this unblocks:** **P01** (single), **P02** (mirror), **P03**
> (status/config tree), **P04** (destroy/labels cleared); P05/P06 (import/export,
> K3); P07–P09 (scrub/attach, K7).
>
> **Scope lens (this is the focus file):** implement `VDEV_TYPE_ROOT`, the per-leaf
> **label** wrapper, `VDEV_TYPE_DISK` (single), and `VDEV_TYPE_MIRROR`. **Do not**
> implement raidz/draid/concat/log/l2cache/spare or topology mutation — return
> `ENOSYS`/`ENOTSUP` with OpenZFS-identical text (see §2).

---

## 1. Role & stack position

SPA turns a tree of leaf devices into one addressable, replicated, durable pool:

- **Vdev tree** — `root → mirror(s) → leaf(s)`. Each leaf owns a set of 4 labels
  (v2 layout, §4.5) and a data region; the root vdev is the pool's single entry
  point for ZIO.
- **Allocation** — per-leaf `metaslab` (a range tree of allocatable/free ranges) so
  a `blkptr` (vdev, offset) is stable across import.
- **Commit** — the `txg` engine (`txg.c`) that flushes dirty state each sync, updates
  the uberblock(s), and advances the txg; it calls into `dsl_pool_sync` (Layer 7).
- **Pool object** — `spa_t`: config (nvlist), the top/root vdev, metaobjset,
  create/import/destroy/status paths.

```
                       spa_t (pool object)
                          │
                     VDEV_TYPE_ROOT   (vdev_root_* in vdev_root.c)
                          │
          ┌────────────────┼────────────────┐
     VDEV_TYPE_MIRROR   VDEV_TYPE_MIRROR  VDEV_TYPE_DISK   ← single: root→leaf directly
          │  (N legs)                             │
     VDEV_TYPE_DISK   VDEV_TYPE_DISK            │  (label wrapper, §4.5)
     (leaf+labels)    (leaf+labels)
```

The **config nvlist** (`ZPOOL_CONFIG_*`, `ZPOOL_VDEV_*`) is the wire surface that
`opool status -v` reads (K0/K2) and the interop oracle (K3) — it must enumerate the
tree exactly as OpenZFS does, including both mirror legs and the single leaf.

---

## 2. In-scope (single + mirror) vs. deferred

| In scope | Deferred (unsupported, `ENOSYS`/`ENOTSUP`) |
|---|---|
| `VDEV_TYPE_ROOT` (always present, top) | `VDEV_TYPE_RAIDZ` / `VDEV_TYPE_DRAID` (+ `dspare`) |
| `VDEV_TYPE_DISK` (single; leaf = disk + label) | `VDEV_TYPE_CONCAT` |
| `VDEV_TYPE_MIRROR` (2…N legs, incl. the 2-leg MVP case) | `VDEV_TYPE_LOG` (SLOG), `VDEV_TYPE_L2CACHE` (L2ARC) |
| Per-leaf **label** wrapper (always present) | `VDEV_TYPE_SPARE` (hot-spare) |
| vdev state machine (`vdev_state_t`: healthy/degraded/faulted/offline/…) | `attach`/`replace`/`detach`/`remove`/`add` topology mutation (K7) |
| Mirror fan-out + error aggregation + **degraded** semantics | resilver/repair *policy* (K7 — but keep the `io_remap`/`claim` ZIO seams) |
| Per-leaf `metaslab` (alloc/free/claim/reassign) + space accounting | DDT/dedup integration, special vdev |
| `txg` open/sync/close + `spa_sync` | scrub *engine* (K7); keep the scan-state fields in the config so P07 can read them |
| `spa_create` / `spa_import` / `spa_destroy` / `spa_get_stats` | `vdev_top_transfer`, `vdev_rebuild.*` |

**Mirror depth rule for MVP:** the root has ≥1 child; each child is either a `disk`
(single) or a `mirror` (2…N disks). No deeper nesting, no mixed topologies — that
covers P01/P02 and is the shippable subset.

---

## 3. Port list (C → Rust)

```
module/zfs/vdev.c            → oxidefs-zfs::vdev
  vdev_t (struct)             → vdev::Vdev
  vdev_ops_t (vtable)         → vdev::VdevOps  (trait OR enum dispatch — see §4.1)
  vdev_getops                 → vdev::ops_for_type
  vdev_open / vdev_close / vdev_reopen / vdev_probe / vdev_probe_done
  vdev_open_children(_impl) / vdev_default_open_children_func
  vdev_io_start / vdev_io_done / vdev_accessible / vdev_io_* (dispatch)
  vdev_set_state / vdev_propagate_state / vdev_state_dirty / vdev_state_clean
  vdev_config_dirty / vdev_config_clean / vdev_config_update / vdev_rt_name(_dtl)
  vdev_space_update / vdev_update_nonallocating_space / vdev_metaslab_set_size
  vdev_dtl_*  (dirty txg list — needed for "which blocks are unreplicated")
  vdev_asize_to_psize_txg / vdev_psize_to_asize(_txg) / vdev_default_{xlate,asize,psize,min_asize}
  vdev_name / vdev_prop_add_list / vdev_fault / vdev_online / vdev_offline(_locked)
  vdev_lookup_top / vdev_top_update (root bookkeeping)
module/zfs/vdev_label.c      → oxidefs-zfs::vdev::label
  vdev_label_offset / vdev_label_number / vdev_label_read / vdev_label_write
  vdev_label_init / vdev_label_read_config
  vdev_uberblock_compare / vdev_uberblock_load / vdev_copy_uberblocks /
    vdev_uberblock_sync / vdev_uberblock_sync_list
  vdev_label_sync / vdev_label_sync_list / vdev_config_sync
  vdev_config_generate (the pool config nvlist — the `zpool status` tree)
  vdev_label_read_bootenv / vdev_label_write_bootenv (boot env; MVP: read only)
  vdev_inuse

module/zfs/vdev_root.c       → oxidefs-zfs::vdev::root
  vdev_root_open / vdev_root_close / vdev_root_state_change / too_many_errors /
    vdev_root_core_tvds
  (root vtable: `vdev_op_io_start`/`vdev_op_io_done` are NULL — the generic
   vdev_io_start/vdev_io_done in vdev.c dispatches straight to the single child)

module/os/linux/zfs/vdev_disk.c → oxidefs-zfs::vdev::disk (OS leaf)
  vdev_disk_open / vdev_disk_close / vdev_disk_io_start / vdev_disk_io_done /
    vdev_disk_error
  (Linux bio plumbing — vdev_submit_bio / vbio_* / vdev_bdev_* — maps in Rust to
   the oxidefs-kernel BlockIo backend; keep the offset translation + stat
   accounting, drop the bio specifics)

module/zfs/vdev_mirror.c     → oxidefs-zfs::vdev::mirror
  vdev_mirror_open / vdev_mirror_close
  vdev_mirror_io_start / vdev_mirror_io_done   ← the mirror I/O engine
  vdev_mirror_state_change / vdev_mirror_rebuilding
  vdev_mirror_dva_select / vdev_mirror_child_select / vdev_mirror_child_readable /
    vdev_mirror_child_missing / vdev_mirror_worst_error / vdev_mirror_child_done
  vdev_mirror_map_* (mirror_map_t / mirror_child_t — per-ZIO child tracking)

module/zfs/vdev_impl.h / sys/vdev.h / sys/vdev_impl.h / sys/uberblock.h
  vdev_label_t (vl_pad1[8K], vl_be[8K], vl_vdev_phys[112K], vl_uberblock[128K]) = 256K
  VDEV_LABELS=4, VDEV_LABEL_START_SIZE=4M (2 labels+boot), VDEV_LABEL_END_SIZE=512K
  uberblock_t (ub_magic/version/txg/guid_sum/timestamp/rootbp/…)
  vdev_state_t / vdev_aux / VDEV_TYPE_* strings (include/sys/fs/zfs.h:1034-1046)

module/zfs/metaslab.c        → oxidefs-zfs::metaslab
  metaslab_init / metaslab_add / metaslab_remove
  metaslab_alloc / metaslab_alloc_sync / metaslab_free / metaslab_free_sync
  metaslab_claim / metaslab_unclaim / metaslab_reassign
  metaslab_space / metaslab_rebalance / metaslab_get_alloc / metaslab_get_free
  metaslab_set_size / metaslab_txg_sync

module/zfs/txg.c             → oxidefs-zfs::txg
  spa_txg_* : txg_open / txg_sync / txg_quiesce / txg_wait_synced / txg_sync_callbacks

module/zfs/spa.c             → oxidefs-zfs::spa
  spa_create (spa.c:7072) / spa_load / spa_activate / spa_add
  spa_get_stats / spa_all_configs / spa_load_common / spa_import / spa_export
  spa_destroy / spa_destroy_state / spa_sync / spa_sync_ready / spa_sync_done
  spa_pool_size / spa_free / spa_space_update / spa_load_impl / spa_vdev_*
  spa_feature_* (MVP: enable the baseline features only; see §4.9)
```

Rust home: `oxidefs-zfs::vdev`, `::metaslab`, `::txg`, `::spa`. Reuse the existing
*userspace* model `oxidefs-core::vdev::Vdev`/`VdevState` for the `opool status`
rendering (K0) — the **in-kernel** `oxidefs-zfs::vdev` is the real engine; map one
to the other at the ioctl boundary so `status` output is unchanged.

---

## 4. Design

### 4.1 `vdev_t` + the ops dispatch

Port `vdev_t` to `vdev::Vdev`. The C code dispatches behavior through a `vdev_ops_t`
vtable (16+ function pointers: `op_open/close`, `op_io_start/io_done`,
`op_state_change`, `op_leaf`, `op_top`, `op_asize/psize/min_asize/min_alloc`,
`op_xlate`, `op_need_resilver`, `op_hold/rele`, `op_remap`, `op_update`, …).

**Rust choice:** because the in-scope vdev set is *closed* (root, mirror, disk),
use **enum dispatch** rather than a vtable — no vtables, no `dyn`, trivially `no_std`,
and the compiler proves every op is handled per type:

```rust
enum VdevKind { Root, Mirror, Disk }          // == VDEV_TYPE_* for in-scope set
struct Vdev {
    kind: VdevKind,
    // identity / ABI
    guid: u64, guid_sum: u64, orig_guid: u64,
    type: VdevType,                            // string id, for the config nvlist
    path: String,                               // /dev/loopX (leaf only)
    // state machine (§4.9)
    state: VdevState, prevstate: VdevState, aux: VdevAux, open_error: i32,
    // geometry
    ashift: u32,                              // log2(blocksize), typically 12
    top: Option<NonNull<Vdev>>,               // parent up to root
    parent: Option<NonNull<Vdev>>,
    children: Vec<NonNull<Vdev>>,
    // allocation
    meta_size: u64, min_asize: u64,           // min_alloc / min_asize (§4.3)
    metaslab: Option<Metaslab>,               // leaf only
    // stats (mirror to oxidefs-core::vdev::VdevStats for status)
    stats: VdevStats,
    // dirty txg list (unreplicated tracking)
    dtl: Dtl,
}
```

Implement the ops as `fn vdev_open(&mut self)`, `fn vdev_io_start(self, zio)`, etc.,
with a `match self.kind { Root | Mirror | Disk }` dispatch — `oxidefs-zfs::vdev`
owns the logic, `vdev::mirror` owns the mirror body.

**Locking / ordering:** a per-pool **config lock** (`oxidefs-safe` rwlock) guards
the vdev tree + state. I/O holds a per-vdev hold (refcount), not the config lock.
Deadlock rule: acquire parent before child; never take the config lock while holding
a ZIO. Mirror fan-out increments each child's hold count *before* releasing the
parent's config lock.

### 4.2 The single-disk pool (root → disk leaf)

For `zpool create tank /dev/loopX` the tree is `ROOT → DISK`:

- `vdev_open` (root) → opens children (`vdev_open_children`) → the disk leaf.
- `vdev_disk_io_start` translates the pool offset into a device offset (offset +
  `VDEV_LABEL_START_SIZE`) and issues a `BlockIo` read/write (`BlockIo` trait from
  `oxidefs-kernel`). No fan-out — one child.
- `vdev_disk_io_done` records stats + checksums; on error drives `vdev_fault`.
- `vdev_root_io_start` for a single-child root is a pass-through (root delegates to
  its single child); for N children (multiple top-level vdevs) it fans out like a
  mirror but *without* replication semantics (each offset maps to a specific
  child) — the MVP keeps the pool to one top-level vdev, so root = pass-through.

**Invariants (unit tests):**
- `vdev_open` on a loop file sets `asize` = filesize − label regions; a too-small
  file → `VDEV_AUX_TOO_SMALL`, state `CANT_OPEN` (matches OpenZFS error text).
- A 4KiB write to offset `X` lands at device offset `X + 4MiB` (label start size);
  round-trips byte-identical.
- Single disk: `ZIO_WAIT_ALL`, one child, error maps 1:1 to the device errno.

### 4.3 The mirror pool (root → mirror → N disks) — **the focus**

`vdev_mirror.c` is ported almost verbatim (it is pure logic over ZIO + child state;
the only I/O is the child fan-out). Key pieces:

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
- **Read:** complete the parent on the **first** `E_OK` child (that leg wins);
  for the losing legs, drop them (`zio_drop`/`zio_remove_child`). If *all* legs
  fail, `vdev_mirror_worst_error` picks the worst class and returns it; if one leg
  failed with `E_BADCKSUM`/`E_REDACTED` but another succeeded, count
  `correctable_error_count` (the data is still good) — this is what makes a
  corrupted-leg pool still read correctly (P07's repair depends on it).
- **Write:** complete on **all** legs (`ZIO_WAIT_ALL`); worst-error wins. A write
  that succeeded on some legs and failed on others → `E_PARTIAL_WRITE` → the pool
  is `DEGRADED` (or `FAULTED` if all fail); the failed leg is `vdev_fault`'d and
  its `dtl` (dirty-txg-list) records the unreplicated range (for K7 repair).
- `vdev_mirror_state_change` recomputes the mirror's `vdev_state`:
  - all legs healthy → `HEALTHY` (ONLINE)
  - ≥1 leg usable, some not → `DEGRADED`
  - no usable leg → `FAULTED`
  and `vdev_propagate_state` walks up to root (single-disk pool → root mirrors the
  leaf state directly).

**`vdev_mirror_child_select/readable/missing`:**
- `child_readable(mc)` = leg state is `HEALTHY` (or `DEGRADED` for a nested
  mirror — not in MVP) and not `CANT_OPEN`.
- `child_missing(mc, txg, size)` = the leg is offline and `dtl_need_resilver` says
  this block was written while it was down (K7 repair). For MVP, `missing` is only
  consulted to *count* unreplicated space, not to actively resilver.
- `dva_select(zio, p)` = pick leg `p`'s offset; used by both the preferred-child
  read and the per-leg write fan-out.

**MVP mirror invariants (unit tests with a mock `BlockIo` per leg):**
- 2-leg mirror, both up: read hits the preferred leg first; write lands on both;
  a byte on leg A equals leg B.
- 2-leg, leg A corrupt (flip a byte in A): read still returns correct data (from B),
  `correctable_error_count` increments, mirror stays `HEGRADED`-free (stays HEALTHY
  for reads but the leg is flagged) — *exactly* the OpenZFS P07 pre-repair state.
- 2-leg, leg A device gone (`E_NXIO`): read from B succeeds; write fails with
  `E_PARTIAL_WRITE`/`E_IO`, leg A → `FAULTED`, mirror → `DEGRADED`.
- 2-leg, both legs gone: read `E_IO`, mirror → `FAULTED`, root → `FAULTED`.
- `vdev_mirror_state_change` table: 0/1/2 faults → ONLINE/DEGRADED/FAULTED (assert
  the exact `vdev_state_t` values, ABI-stable).
- Fan-out concurrency: N=4 legs, one slow (injected delay) + one failing; read
  returns the good leg's data; no child is freed while still in the DAG (no UAF).

### 4.4 The vdev state machine (drives `zpool status` + interop)

Port `vdev_state_t` exactly (values are ABI — `include/sys/fs/zfs.h:1143-1153`):

```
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
FAULTED` (leaf device loss), `* → OFFLINE` (`zpool offline`, out of MVP core but
the field is read by status). Every transition goes through `vdev_set_state` which
marks `vdev_state_dirty` (→ the config must be re-synced to the labels) and
`vdev_propagate_state` up to root.

### 4.5 v2 labels — the on-disk identity (binary-compat oracle #3)

**Exact layout** (`include/sys/vdev_impl.h`), per leaf, 4 labels × 256 KiB:

```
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
```
VDEV_LABEL_START_SIZE = 2 * 256K + 3.5M = 4 MiB   (2 labels at offset 0 + boot region)
VDEV_LABEL_END_SIZE   = 2 * 256K = 512 KiB        (2 labels at end of device)
VDEV_LABELS = 4                                    (2 at start + 2 at end)
```
> Note: the K0/K2/binary-compat docs describe "4 labels × 1 MiB" — that is a
> simplification. The **actual** region is the 256K-label + boot layout above. The
> label-structural-compare oracle must use these real numbers (mask the fields in §5).
> This does not affect interop (OpenZFS and OxideFS both use this layout) — it only
> affects the *documented* size. Keep both consistent when the docs are updated.

**`uberblock_t`** (the per-label pool state — `include/sys/uberblock_impl.h`):
```
ub_magic (UBERBLOCK_MAGIC), ub_version (SPA_VERSION), ub_txg (last sync txg),
ub_guid_sum (sum of all vdev guids), ub_timestamp (UTC), ub_rootbp (blkptr_t → MOS
objset), ub_software_version, ub_mmp_*, ub_checkpoint_txg, ub_raidz_reflow_info
```

**Label operations to port:**
- `vdev_label_init(vd, txg, isreplacing)` — on create: write the 4 labels with the
  initial config nvlist + uberblock at the chosen uberblock slot; sets `vdev_guid`
  (random) and `vdev_guid_sum` (sum of self + children — this is the **guid_sum**
  interop check: a child's `guid_sum` must equal the parent's `guid_sum` when read
  back, else `VDEV_AUX_BAD_GUID_SUM`).
- `vdev_uberblock_sync` / `vdev_label_sync` (vdev_label.c:1812/1970), driven per
  txg from `spa_sync` via `vdev_config_sync` (vdev_label.c:2114; called at
  spa.c:5958 on create and spa.c:~10893 in the sync loop) — update the uberblock
  (highest-txg slot wins) + config on each leaf's 4 labels. This is the label
  write path.
- `vdev_label_read_config(vd, txg)` (vdev_label.c:845) + `vdev_uberblock_load`
  (vdev_label.c:1671) + `vdev_uberblock_compare` (vdev_label.c:1570) — read all 4
  labels, pick the best (highest txg), unpack the config nvlist, verify `vp_zbt`
  checksum + `ub_guid_sum` matches the loaded tree. This is `spa_import`/`spa_open`
  's entry and the **interop** proof: an OxideFS-created pool's labels must
  unpack on OpenZFS and vice versa.
- **Destroy state** (this tree has no zeroing `vdev_label_clear`) —
  `spa_destroy` (spa.c:7930) → `spa_export_common(POOL_STATE_DESTROYED)`
  (spa.c:7728) sets the pool state, `vdev_config_dirty(rvd)`,
  `spa_final_txg = last_synced_txg + TXG_DEFER_SIZE + 1`; `spa_unload()`'s final
  sync writes that destroyed state into every leaf's labels (P04: "labels
  cleared" = the user-visible outcome — a subsequent `zpool import` finds the
  state=destroyed and rejects it).

**MVP invariants (unit tests):**
- label round-trip: `init` → read back → config nvlist + uberblock byte-identical
  (modulo masked fields); 4 labels all present at the correct offsets.
- `ub_guid_sum` self-consistency: root guid_sum == Σ(all leaf guids); a mismatch on
  import → `VDEV_AUX_BAD_GUID_SUM` (reject).
- destroy-state round-trip: after the final sync of a destroy, every leaf's
  labels carry `POOL_STATE_DESTROYED`; `vdev_label_read_config` + the state check
  reject the pool (P04 outcome).
- `vp_zbt` (checksum of the config nvlist) verifies on read; a single-bit flip →
  reject that label and fall back to the next-highest-txg label.

### 4.6 Per-leaf `metaslab` — stable allocation

Port `metaslab.c` to `oxidefs-zfs::metaslab`. A `metaslab_t` per **leaf** vdev:
a **range tree** (`oxidefs-zfs::util::range_tree`) of allocatable ranges plus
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
- `metaslab_space` / `metaslab_get_alloc/get_free` / `metaslab_rebalance` — free/used
  accounting surfaced in `zpool status` (`free`/`allocated`).
- `metaslab_txg_sync` — flush dirty ranges into the metaobjset (via DMU, Layer 4)
  during `spa_sync`.

**MVP invariants:** alloc is monotone within a txg; a mirror leg's free range is
independent per leaf (each leg allocates its own copy of the same logical offset —
`metaslab_reassign`/`claim` keep them consistent after a fault); free+alloc == total
data size; a 0-byte free after full alloc (P01 "capacity within tolerance").

### 4.7 `txg` — the commit engine

Port `txg.c` to `oxidefs-zfs::txg`. Three phases per sync cycle, driven by a
`spa_sync` callback (the pool's commit point):

```
txg_open()        → sp_sync = dsl_pool_sync (Layer 7) ; vdev_config_dirty
txg_sync()        → 1. quiesce dirty (dmu_tx, arc write-back)
                    2. spa_sync_callbacks (metaslab sync → MOS, vdev config → labels)
                    3. vdev_label_write (uberblock at new txg slot) + txg++
txg_quiesce()     → wait for in-flight I/O / async work to drain
txg_wait_synced() → block until a given txg is closed (used by ZIL/fsync)
```

**Single/mirror relevance:** the txg is vdev-type *agnostic*, but the **config
sync** step writes the per-vdev state (from §4.4) into each leaf's label, and the
**metaslab sync** writes each leaf's allocation. A mirror's `DEGRADED`/`FAULTED`
state must be durably recorded (labels) so `status` after a reload shows it — and so
OpenZFS sees the same state (interop).

**MVP invariants:** a create→sync→import cycle preserves the txg, the config, and
the allocation; a state change (fault) is reflected in the labels after the next
sync; `txg_wait_synced` returns only after the uberblock at that txg is on disk.

### 4.8 `spa_t` — create / import / destroy / status

```rust
struct Spa {
    name: String, guid: u64,
    top: NonNull<Vdev>,            // the ROOT vdev
    config: Nvlist,                // ZPOOL_CONFIG_* tree (the wire surface)
    mos: Option<Objset>,           // metaobjset (MOS), from ub_rootbp
    features: FeatureSet,          // MVP baseline set only
    txg_state: TxgState,
    state: SpaState,               // ACTIVE / IMPORTED / CREATING / DESTROYING
}
```

- **`spa_create(spa, zplprops)`** (`spa.c:7072`): parse the config nvlist
  (single or mirror) → build the vdev tree (root→mirror(s)→disk(s)) → `vdev_open`
  (labels initialized, §4.5) → `metaslab_init` per leaf → create the metaobjset
  (`dsl_pool_create`, Layer 7, via DMU) → first `txg_sync` (labels + MOS + metaslab
  all committed). **This is P01/P02's core.**
- **`spa_import` / `spa_load`**: `vdev_label_read_config` on each candidate leaf →
  build the tree from the **label** config (not the passed nvlist) → verify
  `ub_guid_sum` + version + features → `vdev_open` (read-only) → `metaslab` from
  labels → `dsl_pool_init` (Layer 7). **This is the interop proof** (OxideFS-created
  pool imported by OpenZFS, and vice versa).
- **`spa_destroy`**: `spa_export_common(POOL_STATE_DESTROYED)` (spa.c:7728) — set
  the destroyed state, dirty the config, push `spa_final_txg`, then `spa_unload()`
  does the final sync that writes the state into every leaf's labels
  (`vdev_config_sync`, vdev_label.c:2114). P04 outcome: `zpool import` finds the
  destroyed state and rejects it → "labels cleared" from the user's POV → drop
  the tree.
- **`spa_get_stats`**: build the config nvlist exactly as OpenZFS (`ZPOOL_CONFIG_*`,
  `ZPOOL_VDEV_*`: type, guid, path, state, aux, size, allocated, free, children, …)
  so `opool status -v` renders identically (P03).
- **`spa_pool_size` / `spa_free` / `spa_space_update`**: capacity/used math for
  status; mirror "size" = one leg's size (not N×), "free" = the min across legs
  (the pool's usable space is bounded by the smallest leg).

**MVP invariants (integration):**
- P01: `create single` → `status` ONLINE, capacity within tolerance, one disk child.
- P02: `create mirror` → `status -v` shows the mirror + 2 disk children, ONLINE;
  `free` = leg size; data round-trips with both legs present.
- P03: normalized `status`/`status -v`/`list` diff vs OpenZFS is empty (mask
  guid/path/txg-counters).
- P04: `destroy` → labels cleared (verified by OpenZFS `zpool import` failing to
  find it); `-f` required if datasets remain.
- Interop: create on OxideFS → `rmmod oxidefs`, `insmod zfs`, `zpool status` reports
  the pool ONLINE with the same config tree (label byte-compat, §5).

### 4.9 no_std / concurrency / features

- **`no_std`:** all of `vdev`/`metaslab`/`txg`/`spa` compile `no_std`; I/O via
  `oxidefs-kernel::BlockIo`; alloc via `oxidefs-kernel`. The config nvlist and
  range tree are `oxidefs-nvpair` + `oxidefs-zfs::util` (both no_std).
- **Concurrency:** mirror fan-out runs child I/O concurrently (taskq / thread pool
  from `oxidefs-kernel`). The "all children in" + "first-success" logic lives in
  ZIO (`ZIO_WAIT_ALL`/`ANY_OK`, Layer 1) so the mirror layer just drives it. Config
  lock is per-pool; per-vdev holds for I/O. Keep the lock order: pool → vdev →
  child; never a ZIO while holding the config lock.
- **Features:** enable only the **baseline** feature set (`spa_feature_*`) that a
  2.4-era OpenZFS pool uses by default (e.g. `embedded_data`/`empty_bpobj` as
  appropriate, `lz4` compress). Return `VDEV_AUX_UNSUP_FEAT`/`VERSION_NEWER` for
  anything newer, with OpenZFS-identical text (interop safety: refuse to import a
  pool using a feature we don't understand, rather than misread it).

---

## 5. Binary-compatibility obligations (the label oracle)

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
same pool (the config nvlist is the wire surface), and **import interop** (an
OxideFS-created pool imports clean on OpenZFS and reports ONLINE — K3 gate).

---

## 6. Checking (green gate)

**Gate — Layer 2 is done when ALL hold:**
1. **Unit tests (std, in-memory `BlockIo` per leg) all green** (from §4): single-disk
   I/O round-trip at the label-offset; mirror fan-out + aggregation;
   corrupt-leg read returns good data + `correctable_error_count`; device-loss →
   `DEGRADED`/`FAULTED` state table; label round-trip + `ub_guid_sum` consistency +
   `label_clear`; metaslab alloc/free/claim accounting; txg create→sync→import
   preserves txg/config/alloc.
2. **P01 / P02 / P03 / P04 green** (`PLAN_integration_test_harness.md`): single
   create+status, mirror create+status (2 legs), normalized status/list diff empty,
   destroy with labels cleared.
3. **Label structural compare (binary-compat check #3) green** for a single pool and
   a mirror pool (mask per §5).
4. **Interop:** OxideFS `create` → OpenZFS `import`/`status` reports ONLINE +
   identical config tree (and the reverse). This is the strongest proof the labels +
   config + metaslab are byte-compatible.
5. **ABI:** `vdev_state_t`/`vdev_aux`/`VDEV_TYPE_*`/`uberblock_t` values/offsets match
   the C headers (generated-table + golden-offset tests).

**Consuming gates:** K2 (P01/P03/P04), K3 (P05/P06 import/export), K7 (P07–P09
scrub/attach build on the mirror state machine + `dtl`/`claim` seams here).

---

## 7. Risks & mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| Mirror error aggregation / drop path wrong | silent data loss or a healthy pool reported faulted | The `ZIO_WAIT_ANY_OK` + `inherit_child_errors` logic is unit-tested in Layer 1; the corrupt-leg / device-loss matrix in §4.3 is the mirror gate; cross-check against OpenZFS P07 (corrupt a leg, scrub, repair). |
| Label layout/offset mismatch | import interop fails (the #1 risk for the whole plan) | Use the **exact** `vdev_label_t`/`uberblock_t`/region sizes from the C headers (§4.5); the label round-trip + `ub_guid_sum` + cross-backend import tests are the oracle; add a byte-diff of the 4 label regions between backends (K3). |
| `metaslab` alloc offset differs from OpenZFS | two pools with the same workload have different `blkptr` layouts → not interchangeable byte-for-byte | Port the **same** alloc policy (`min_asize`/`min_alloc`/`metaslab_alloc` order) verbatim; the interop test asserts data reads back, and a *same-workload* pool on both backends has equal `blkptr` offsets (a stronger oracle, optional). |
| Config nvlist drift | `status -v` diverges; interop config read fails | Build the config nvlist with the exact `ZPOOL_CONFIG_*`/`ZPOOL_VDEV_*` keys; P03 normalized-diff is the test; K0's nvlist codec guarantees the pack format. |
| Concurrency in mirror fan-out (`no_std`) | UAF on a dropped child, deadlock | DAG under `oxidefs-safe` spinlocks + atomic counters (Layer 1); the "first-success drop losers" path is a dedicated std test; config-lock ordering pinned in §4.1. |
| Feature/version skew on import | misread a newer pool | Refuse on `VERSION_NEWER`/`UNSUP_FEAT` (identical OpenZFS text) instead of guessing; enable only the baseline feature set. |

---

## 8. See also

- `PLAN_LAYERS.md` — stack map, scope lens, cross-cutting constraints, `oxidefs-zfs` crate.
- `PLAN_LAYER_01_zio.md` — the I/O object, `ZIO_WAIT_*`, error classes this layer drives.
- `PLAN_LAYER_03_arc.md` … `PLAN_LAYER_06_zil.md` — the data/metadata layers the pool
  layer (mos) is built on.
- `PLAN_LAYER_07_dsl.md` — `dsl_pool_create`/`dsl_pool_sync` that `spa_create`/
  `txg_sync` call into.
- `PLAN_K2.md` (the operation this layer implements), `PLAN_K3.md` (import/export),
  `PLAN_K7.md` (scrub/attach — the mirror repair policy on top of this layer).
- `PLAN_binary_compatibility.md` check #3 (label structural compare), `#1` (golden
  offsets for `uberblock_t`/config).
- `PLAN_integration_test_harness.md` — P01–P04, P07–P09.

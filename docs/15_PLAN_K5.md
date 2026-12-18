# K5 — Snapshots / clones

> One part of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §5/§7-K5).
> **Prerequisite: K4 green** (dataset lifecycle working, including mount/I/O).
> **Interop caveat:** the cross-backend tests where **OpenZFS reads an
> OxideFS-created pool** (e.g. cloning a snapshot taken by OxideFS) are gated on
> **K8a** (MOS persistence, `PLAN_K8.md` §2).

**Phase goal / scope**
- Immutable point-in-time state and copy-on-write clones on top of a dataset:
  create/destroy snapshots, user holds, clone, and promote.
- On-disk state must be OpenZFS-interchangeable: a snapshot/clone set created
  here must be readable, clonable, and promotable by OpenZFS (modulo K8a), and
  vice versa.

---

## 0. Baseline — what already exists (verified against the tree, 2026-09-25)

K5 is built on these K2–K4 pieces that are already in the tree:

| Piece | State | Where |
|-------|-------|-------|
| DSL pool / dataset registry, dataset create/destroy, sync-task engine, space accounting | present (MVP model: dataset record = block-0 "header + extras" of one MOS object, not dnode bonus + ZAPs — a documented deviation) | `oxidefs/crates/oxidefs-zfs/src/dsl/{pool,dataset,prop,synctask,abi}.rs` |
| Named user holds (`hold`/`release`/`get_holds`/destroy-side `EBUSY` check + `busy_message`) | present, persists across reopen | `oxidefs/crates/oxidefs-zfs/src/dsl/userhold.rs`; `Pool::hold/release/holds` in `oxidefs/crates/oxidefs-server/src/engine.rs` |
| Deadlist (insert / space / merge / regenerate / `process_sub_livelist`) | present | `oxidefs/crates/oxidefs-zfs/src/dsl/deadlist.rs` |
| DMU dnode: allocate / `sync_block` (blkptrs carry **logical birth = txg**) / `free_all` / `free_range` / `try_claim` | present — but frees are **unconditional** (no birth check, no sharing), and there is **no clone machinery** | `oxidefs/crates/oxidefs-zfs/src/dmu/dnode.rs` |
| ZPL dataset create + mount/I-O (K4 D04) | present | `oxidefs/crates/oxidefs-zfs/src/zfsfs/*` |
| CLI verbs | `ofs snapshot / clone / hold / release / list --snaps / destroy` exist; **`ofs promote` is missing** | `oxidefs/commands/ofs/src/main.rs` |
| Control plane | `IocCmd::Snapshot` / `IocCmd::Clone` dispatch to **stubs** that push a fake in-memory `SafeDataset` (`dataset_snapshot` / `dataset_clone`, `oxidefs/crates/oxidefs-server/src/control.rs:789/832`); `IocCmd::SnapshotListNext` likewise lists the fake set | `oxidefs/crates/oxidefs-server/src/control.rs` |
| Dataset ABI records (`dsl_dataset_phys_t` 320 B with `ds_prev_snap_obj/txg`, `ds_next_snap_obj`, `ds_snapnames_zapobj`, `ds_num_children`, `ds_next_clones_obj`; `dsl_dir_phys_t` 256 B with `dd_origin_obj`, `dd_used_breakdown[]`, `dd_clones`) | present, byte-exact with golden-offset oracles | `oxidefs/crates/oxidefs-zfs/src/dsl/abi.rs` |

**Consequence:** the CLI verbs exist but have no engine behind them, and the
engine has no snapshot/clone data path at all. K5 = build the engine path
(DMU clone mechanics → DSL snapshot/clone/promote ops) and route the existing
control-plane verbs at it.

---

## 1. Semantics — what K5 must get right

**Snapshot (point-in-time state).** A snapshot is a new dataset object on the
*head* dataset's snapshot chain:
- the head's `ds_next_snap_obj` moves to the new object, and the new object's
  `ds_prev_snap_obj` / `ds_prev_snap_txg` back-link it (C `dsl_dataset_phys_t`,
  mirrored in `dsl/abi.rs`); the head gains a `snapnames` entry (`tag → dsobj`)
  and its `ds_num_children` increments.
- a snapshot costs one dataset's worth of space (`DSL_DATASET_SPACE`,
  `dsl/dataset.rs:51`), charged to the head's dir (`dd_used` breakdown
  `DD_USED_SNAP`, `dsl/abi.rs:54`).
- **The sharing rule (the whole game):** a data block written at txg `T` is
  shared with a snapshot iff its **birth txg ≤ the snapshot's creation txg**.
  Freeing on snapshot destroy therefore needs the per-block birth, which the
  MVP blkptrs already carry (`blk_birth_word[1]`, `dmu/dnode.rs`
  `sync_block`/`write_regular`). Today nothing reads it back — that is gap D1.

**Clone (COW view of a snapshot).** A clone is a *new writable dataset* whose
dnode initially maps the origin snapshot's blocks:
- in C the clone's dnode is linked to the origin's dnode
  (`dnode_sync_clone`, `dnode->dn_dnext`); a write to a shared block
  copy-on-writes it into the clone (`dnode_block_remapped`); `promote` makes
  the clone the head and claims the shared blocks
  (`dnode_block_claim`), turning the old head into a clone of the new one.
- the clone records `dd_origin_obj`; the `origin` property resolves to the
  snapshot name; the clone's *referenced* space is charged to the origin head's
  dir (`usedrefreserv`, `dd_used_breakdown[DD_USED_DS]`).
- none of `sync_clone` / `block_remapped` / `block_claim` exists in
  `dmu/dnode.rs` — gap D2.

**Space accounting parity.** `zfs list -o used,refer,usedsnap,usedrefreserv`
on a head-with-snapshots-and-clones must match OpenZFS for the same operation
sequence. That requires the `dsl_dataset_block_born` / `_kill` / `_remapped`
hooks (C `dsl_dataset.c:139/254/220`) to do real accounting — they exist as
counter stubs in `dsl/dataset.rs` ("the slots the K5 snapshot `try_claim` and
K6 send hang off") — and the derived props `usedsnap` / `usedrefreserv` /
`usedchild`, which are **not** in `KNOWN_PROPS` yet — gap D3.

**Error-text parity (S01/S03):** `EBUSY` on snapshot destroy with holds
("cannot destroy snapshot … because it has holds" — `busy_message` already in
`dsl/userhold.rs`), `EBUSY` on destroying a snapshot that has clones,
`ENOTSUP`-equivalents ("cannot clone, it is not a snapshot", "cannot promote,
it is not a clone", "cannot create snapshot … already exists").

---

## 2. Implementation (work items)

Order matters: **D (DMU clone mechanics) before E (DSL snapshot/clone),
E before F (engine/CLI routing).** Unit-test each seam before wiring the next.

### 2.1 DMU — shared-block + clone mechanics (gap D1/D2)

```
C source (reference, module/zfs/):
  dnode.c        — dnode_block_remapped (COW into a clone),
                   dnode_block_claim (promote: take shared blocks),
                   dnode_free / dnode_free_children (shared-aware free)
  dnode_sync.c   — dnode_sync_clone (clone dnode → origin dnode link),
                   dnode_block_kill (free only if bp birth > last snap txg),
                   dnode_free_object (free dnode record, keep shared blocks)
  include/sys/dnode.h — dn_flags: DNODE_CLONE, DNODE_CLONED,
                   DNODE_CLONED_OBJECT, DNODE_CLONE_OBJECT
Rust target (all in oxidefs/crates/oxidefs-zfs/src/dmu/dnode.rs):
  Dnode::sync_clone(&mut self, origin: &Dnode)        — clone maps origin's block layout
  Dnode::block_remapped(&mut self, level, blkid, ...)  — COW: alloc + copy (decompress if
                                                      embedded/LZ4) before first write
  Dnode::block_claim(&mut self, level, blkid)          — promote: adopt shared blocks
  Dnode::block_kill(&mut self, level, blkid, snap_txg) — birth-gated free (gap D1)
  Dnode::free_object(txg)                              — replace the unconditional
                                                      free_all/free_range path for
                                                      datasets that have snapshots;
                                                      shared blocks survive
  dnode record: persist the four DNODE_* flags (MVP: the dnode's stored
  phys block, alongside the existing dblksz/dn_type/dn_bonus fields)
  read path: a CLONED_OBJECT dnode resolves missing blocks through the
  origin dnode (dn_dnext equivalent)
  wire dsl_dataset_block_born/kill/remapped (dsl/dataset.rs) to real
  referenced/unique/usedsnap accounting (gap D3, part 1)
```

Unit tests (dmu, std build): clone maps origin blocks and reads them; a COW
write to a shared block leaves the origin's copy untouched (embedded *and*
regular/LZ4 blocks); `block_kill` with `snap_txg` below birth frees, at/above
keeps; claim transfers ownership; free-object keeps shared blocks on disk and
reclaims unique ones.

### 2.2 DSL — snapshot create / destroy (gap D4)

```
C path:
  zfs_do_snapshot → ZFS_IOC_SNAPSHOT (0x5a23) → zfs_ioc_snapshot (zfs_ioctl.c:4194)
    → dsl_dataset.c dsl_dataset_snapshot (dsl sync task; dnode birth txg; dnode_sync.c)
  zfs_do_destroy_snap → ZFS_IOC_DESTROY_SNAPS (0x5a3b)
    → zfs_ioc_destroy_snaps (zfs_ioctl.c:4429) → dsl_destroy.c dsl_dataset_destroy_snaps
  holds: dsl_userhold.c (ZFS_IOC_HOLD 0x5a30 — already present in Rust)
Rust targets:
  oxidefs-zfs::dsl::dataset::{snapshot, destroy_snaps}   (or a new dsl/snapshot.rs
    module re-exported from dsl/mod.rs)
  name resolution: dsl_dataset_get_snapname (dsl_dataset.c:506) /
    dsl_dataset_snap_lookup (dsl_dataset.c:538) / dsl_dataset_snap_remove
    (dsl_dataset.c:556) — `@tag` resolution in DslPool::dataset_by_name
    (dsl/pool.rs), which today is datasets-only
```

Work items:
1. `snapshot(dsobj, tag, txg)`: check (`tag` valid + not present, head is a
   dataset not a snapshot) → sync: allocate dsobj, create the snapshot
   dataset (zeroed ZIL — `dsl_dataset_zero_zil` equivalent already in
   `dsl/dataset.rs::new`), chain links + `snapnames` + `ds_num_children`,
   charge `DSL_DATASET_SPACE` to the head, persist (block-0 extras + name
   registry). Multiple datasets per CLI call run as one txg batch (C: one
   `zfs_ioc_snapshot` carries the nvlist of names).
2. `destroy_snaps(head_dsobj, tags|wildcard, txg)`: check — EBUSY holds
   (`user_hold_check`, already in `dsl/userhold.rs`), EBUSY if the snapshot
   has clones (count `ds_num_children` / clone dirs referencing it), not
   found → `NotFound`. Sync: unchain (fix `ds_prev/next` neighbors),
   `snap_remove`, free the snapshot's **unique** blocks via the 2.1
   birth-gated free, reclaim the charged space, `dd_clones` /
   `ds_num_children` decrements. Wildcard (`@*`) = all of the head's
   snapshots, deepest-first order (S03 "order independence": destroying
   s1..sN in any order converges to the same space state).
3. Error messages byte-match C (the harness diffs stderr, `PLAN_integration_test_harness.md` S01/S03).

### 2.3 DSL — clone + promote (gap D4/D5)

```
C path:
  zfs_do_clone → ZFS_IOC_CLONE (0x5a42) → zfs_ioc_clone (zfs_ioctl.c:4138)
    → dsl_dataset.c dsl_dataset_clone (origin prop; dnode clone flags;
       dnode_sync clone path; dsl_dataset_promote for promote)
Rust targets:
  oxidefs-zfs::dsl::dataset::{clone, promote}
```

Work items:
1. `clone(snapshot_dsobj, target_name, txg)`: check — origin exists and is a
   snapshot (`ENOTSUP`: "cannot clone, it is not a snapshot"), target absent
   (`ENOTSUP`: "already exists"), parent dir exists. Sync: create the clone
   dataset (ZPL root via the K4 `zfsfs` create path — the clone must be
   *mountable*; K4 `Pool` create machinery, not a new surface), set
   `dd_origin_obj` + `origin` prop, `dnode::sync_clone` (2.1), charge the
   clone's referenced space to the origin head's dir (`DD_USED_DS`,
   `usedrefreserv`), inherit the head's stored props (C applies the head's
   local props to the clone).
2. `promote(clone_dsobj, txg)`: check — is a clone (else "cannot promote, it
   is not a clone"). Sync: `block_claim` the shared blocks (2.1), swap roles —
   old head becomes a clone of the promoted one (`dd_origin_obj` repointed,
   head's `snapnames`/chain adjusted, holds on the old head preserved),
   `usedrefreserv` accounting flips, `origin` prop clears on the new head.
3. Destroy interaction (C `dsl_destroy.c`, the K5-deferred items listed in
   `PLAN_LAYER_07_dsl.md` §3): `remove_clones_key` (dsl_destroy.c:250),
   `clone_destroy_assert` (dsl_destroy.c:821), `async_clone_destroy`
   (dsl_destroy.c:846) — a clone must not outlive its origin mid-destroy,
   and a head with pending clone-destroys needs the assertion path. Home:
   the existing destroy path in `dsl/pool.rs` (MVP has no separate
   `dsl/destroy.rs` yet — split it out when adding this).
4. `dsl_deadlist_clone` (dsl_deadlist.c:711, deferred-to-K5 in
   `PLAN_LAYER_07_dsl.md` §3): the clone inherits the origin's pending-free
   deadlist entries so a later origin destroy attributes the free to the
   right dir. Home: `dsl/deadlist.rs`.

### 2.4 DSL — bookkeeping (gap D3/D6)

1. **Derived props** (`dsl/prop.rs`): add `usedsnap`, `usedrefreserv`,
   `usedchild` to `KNOWN_PROPS` and resolve them from
   `dd_used_breakdown[DD_USED_SNAP|DS|CHILD]` (`dsl/abi.rs` already mirrors
   the breakdown + indices). Wire `origin` for real (`dsl/dataset.rs`
   `prop_origin` is currently "MVP: empty") from `dd_origin_obj` + the
   snapshot name map.
2. **Space transfer** (C `dsl_dir.c:1513/1611/1619`
   `dsl_dir_willuse_space`/`diduse_space`/`transfer_space`): the clone-charge
   and snapshot-charge paths of 2.2/2.3 call these; in the MVP they operate
   on the `DslDirPhys` carried in `dsl/dataset.rs` — check ENOSPC
   (`NoSpaceLeft`) before reserving clone space against the head.
3. **Space accounting callbacks**: promote the `block_born` / `block_kill` /
   `block_remapped` stubs in `dsl/dataset.rs` ("the slots the K5 snapshot
   `try_claim` and K6 send hang off") from counters to the
   `referenced` / `unique` / `usedsnap` math above; K6 send will rely on the
   same seams — do not close them off.

   **Status (done, D3.3/D3.4):** the `block_born` / `block_kill` /
   `block_remapped` counters are wired through
   `DslPool::diduse_block` / `unduse_block` / `remap_block` (pool-level dir
   accounting — the dataset's own `DD_USED_HEAD` / `DD_USED_SNAP` slots, so
   the C `ZFS_DEBUG` sum invariant holds — plus the pool's dirty space),
   driven from the ZPL data plane by the `SpaceSink` trait
   (`zfsfs/fs.rs`): `write_data` reports a new hole-slot as
   `diduse_space(blocksize)` (in-place rewrites charge 0), `free_zoid`
   reports the freed data bytes as `unduse_space`. `zpl_mount` wires the
   sink for pool-backed datasets and persists the moved dataset record
   (each CLI process is short-lived; the in-memory pool dies with it).

   **C-conformance (decision, 2026-10-11):** clone writes are accounted in
   C's model — `dsl_dataset_apply_deltas` →
   `dsl_dir_diduse_transfer_space_impl` (`dsl_dataset.c` / `dsl_dir.c`):
   a clone's born block grows the **clone's own** dir (`dd_used_bytes` +
   `DD_USED_HEAD`); the origin head is untouched. `usedrefreserv` is in C
   charged only by `set refreservation` / snapshot / clone-swap
   (`dsl_dataset_set_refreservation_sync_impl` /
   `dsl_dataset_snapshot_sync_impl` / `dsl_dataset_clone_swap_sync_impl`) and
   consumed as a clone writes; the MVP does not model those, so it stays
   `0`. Consequences: promote is accounting-neutral (the pre-refactor
   "owner flip" is removed), and clone destroy releases only the pool's
   dirty space (the clone's own dir goes with its record; the origin is
   untouched).

### 2.5 Engine + control plane (gap D7) — `oxidefs/crates/oxidefs-server/src/`

1. **`engine.rs`** — real `Pool` verbs mirroring the existing
   `Pool::hold/release/holds` (which already drive `dsl/userhold`):
   `Pool::snapshot(names, tag, txg)`, `Pool::destroy_snapshot(name, tags, txg)`,
   `Pool::clone(snapshot, clone_name, txg)`, `Pool::promote(name, txg)`;
   extend `dataset_rows` (today: `name/type/used/available/refer/mountpoint/origin`)
   to include snapshot + clone rows (`type` = `snapshot` / `clone`, `origin`
   from `prop_origin`) and snapshot `refer`/`usedsnap`.
2. **`control.rs`** — reroute the stubs to the engine:
   `dataset_snapshot` (control.rs:789) and `dataset_clone` (control.rs:832)
   currently `pool.push_dataset(Arc::new(SafeDataset))` — a fake in-memory
   row; replace with the 2.5.1 verbs (payload normalization already exists:
   `normalize_payload` handles `tag`+`names` and `origin_snapshot`+`name`).
   `dataset_snapshot_list` (control.rs:1097) must enumerate the *engine*
   snapshots; `IocCmd::TmpSnapshot` (dispatch_control, control.rs:108) reuses
   the snapshot verb.
3. Error mapping: engine `OxideResult` errnos → the CLI stderr text parity
   (S01/S03 gate diffs stderr + rc).

   **Status (done, D7.2, 2026-10-11):** the control plane's K5 verbs now
   drive the engine instead of pushing a fake `SafeDataset` row. `FuseContext`
   gained an injected engine root (`with_engine_root(root)` / `engine_root()`,
   `context.rs` — `None` by default, so the MVP wire-parity data-model path is
   unchanged and its tests stay green). When the root is set, `control.rs`'s
   `dataset_snapshot` / `dataset_clone` / `dataset_snapshot_list` open the real
   `engine::Pool` (`Pool::open` + the 2.5.1 verbs `pool.snapshot` / `pool.clone`
   / `ds.snapnames`) and return the same `DispatchResult` shape; the fake
   `pool.push_dataset` path is the fallback only when no engine root is set.
   The 2.5.1 engine verbs already existed (driven by the CLI engine path and
   pinned by S01–S03); this is what lets a `FuseContext`-bound control plane —
   e.g. an in-daemon or test harness — reach the engine without a second, fake
   registry. Three new `control.rs` tests
   (`control_plane_{snapshot,clone,snapshot_list}_drives_the_engine`) prove the
   verb lands in the engine (reopened) and that the data-model registry is
   untouched. The CLI itself already called these same verbs directly in
   engine mode (`commands/ofs/src/{snapshot,clone}.rs`), so this closes the
   *control-plane* half of D7 without touching the gate-relevant CLI path.

### 2.6 CLI (gap D8) — `oxidefs/commands/ofs/src/main.rs`

1. **Add `ofs promote <CLONE>`** (C `zfs_do_promote`; the verb does not
   exist today) — S02's gate explicitly exercises `promote`.
2. **`ofs destroy`** must accept `@tag` and wildcard `@*` names (S03:
   "destroy by name, wildcard"); today destroy targets dataset names only —
   route `@`-names to the destroy-snapshot verb, pass EBUSY text through.
3. **`ofs list`** — `--snaps`/`-t snapshot` filters already exist; verify the
   snapshot rows carry correct `origin` (`-` for non-clones) and that
   `ofs get origin` (if present) resolves. No new columns required for S01–S03.
4. Multi-dataset snapshot (`ofs snapshot -n tag ds1 ds2`) already parses a
   `names` vec — the engine batches them (2.5.1); per-name failure reporting
   must match C (first error wins, rc=1).

### 2.7 Tests

- **Unit** (std build, `oxidefs-zfs`): the 2.1 dnode seam tests; snapshot
  chain link/unchain (create → destroy s1 → destroy s2, and reverse order —
  S03 order independence at the engine level); clone COW isolation (write to
  clone, read origin unchanged); promote idempotence guards; space
  accounting convergence (`used`/`refer`/`usedsnap` after each op).
- **Integration** (`tests/parity/`, IDs from `PLAN_integration_test_harness.md`):
  S01–S03 per §3 below, both backends + cross, including the K8a-gated half.

---

## 3. Unmet dependencies — and where they have to be implemented

Every K5 work item traces to one of these gaps. "Where" is the file/module in
*this repo* that must change (the C function is the reference to port from).

| # | Unmet dependency (C reference) | State today | Where to implement | Blocks |
|---|--------------------------------|-------------|--------------------|--------|
| D1 | Birth-gated block free — `dnode_block_kill` / shared-aware `dnode_free_object` (`dnode_sync.c`) | ✅ DMU primitives built + tested (`Dnode::block_kill` birth-gated, `free_object` shared-aware; `block_kill_is_birth_gated` / `free_object_keeps_shared_blocks_and_reclaims_unique`); DSL destroy still on the MVP copy model (no physical sharing) — the shared-aware wiring is a documented deviation, tracked to K8a | `oxidefs/crates/oxidefs-zfs/src/dmu/dnode.rs` | snapshot destroy reclaims the right space; clone destroy doesn't free shared blocks |
| D2 | Clone mechanics — `dnode_sync_clone` / `dnode_block_remapped` / `dnode_block_claim` + `DNODE_CLONE*` flags (`dnode.c`, `dnode_sync.c`, `dnode.h`) | ✅ DMU COW primitives built + tested (`Dnode::block_remapped` regular + embedded-LZ4, `block_claim`; `block_remapped_cows_a_regular_block` / `..._embedded_lz4_block` / `block_claim_transfers_ownership`); DSL clone still on the MVP copy model — the COW wiring is a documented deviation, tracked to K8a | `oxidefs/crates/oxidefs-zfs/src/dmu/dnode.rs` | everything in §2.3 (clone, promote); COW write isolation |
| D3 | Shared-block space accounting — `dsl_dataset_block_born` (`dsl_dataset.c:139`) / `_kill` (`:254`) / `_remapped` (`:220`) + derived props `usedsnap`/`usedrefreserv`/`usedchild` (C `dsl_dir.c:1042`, `dsl_prop.c`) | ✅ done (`DslPool::diduse_block`/`unduse_block`/`remap_block` + the ZPL `SpaceSink` charge points; `usedsnap` in the `DatasetRow`/`list` surface, `commands/ofs/src/list.rs`); `usedrefreserv` stays `0` — the MVP does not model the C refreservation charge (documented) | `oxidefs/crates/oxidefs-zfs/src/dsl/{dataset,prop,pool}.rs` | — (S02 `list -o` parity + ENOSPC for clones) |
| D4 | Snapshot/clone/promote DSL ops — `dsl_dataset_snapshot` / `dsl_dataset_clone` / `dsl_dataset_promote` (`dsl_dataset.c`), `dsl_destroy_snapshot(_check/_sync/_nvl)` (`dsl_destroy.c:636/91/570/602`), `dsl_dataset_get_snapname/snap_lookup/snap_remove` (`dsl_dataset.c:506/538/556`) | ✅ done (`dsl/pool/snaps.rs` snapshot/clone + destroy chain; `dsl/pool/destroy.rs`; the L4 pins in `dsl/pool/tests/{snaps,clones}.rs` — 9 + 8 tests, `14.12_O11`/`o13` decision tables PARITY) | `oxidefs/crates/oxidefs-zfs/src/dsl/pool/{snaps,destroy}.rs` | — (S01–S03) |
| D5 | Clone destroy path + deadlist clone — `remove_clones_key` (`dsl_destroy.c:250`), `clone_destroy_assert` (`:821`), `async_clone_destroy` (`:846`), `dsl_deadlist_clone` (`dsl_deadlist.c:711`) | ✅ done (verified 2026-11-16): `Deadlist::clone_from` (`dsl/deadlist.rs`, `clone_from_copies_the_origin_entries`); clone destroy + `dd_clones` ref-release (`clone_destroy_decrements_dd_clones_and_unblocks_snapshot`); G2 rmorigin reclaim in `dsl/pool/destroy.rs::free_dataset_new` (`ox_shape_last_clone_destroy_reclaims_parked_snapshot` / `ox_shape_two_clones_first_keeps_parked_second_reclaims`, `14.12_O11` Phase 2 — C import → OX destroy → C re-import **PASS 22/0**); `async_clone_destroy` remains the sync-MVP deviation (no background txg) | `oxidefs/crates/oxidefs-zfs/src/dsl/{pool/destroy.rs, deadlist.rs}` | — (clone/origin destroy interplay) |
| D6 | Snapshot name resolution (`@tag`) in the pool | ✅ done (`resolve_name`/snapshot-name handling in `dsl/pool.rs` + `dsl/pool/access.rs` `descendants_of`; S01–S03 green) | `oxidefs/crates/oxidefs-zfs/src/dsl/pool.rs` | — (hold/release/clone/destroy by snapshot name) |
| D7 | Engine + control-plane routing of snapshot/clone/promote | ✅ done (D7.2): `Pool::snapshot/clone/promote` verbs existed (2.5.1); control-plane `dataset_snapshot`/`dataset_clone`/`dataset_snapshot_list` now drive `engine::Pool` via injected `FuseContext::with_engine_root`, data-model fallback kept | `oxidefs/crates/oxidefs-server/src/{engine.rs, control.rs}` | CLI verbs reach the engine at all |
| D8 | `ofs promote` CLI verb + `@tag`/`@*` destroy names | ✅ done (`commands/ofs/src/{promote,destroy}.rs`; destroy `-r`/`-R`/`-d`/`@*` routing in `main.rs`; S02/S03 green) | `oxidefs/commands/ofs/src/main.rs` (+ control routing, D7) | — (S02 gate `promote`, S03 gate wildcard) |
| D9 | **K8a — MOS persistence** (`PLAN_K8.md` §2): OpenZFS reads an OxideFS pool | ✅ done (K8a: ZFS-format MOS + `ub_rootbp` **NON-HOLE** — `mos_dump.py` shows the obj-0 meta dnode, `label_compare.py --compare-rootbp` clean, `gate3.sh` DISCOVERED bar PASS) | `PLAN_K8.md` §2 (SPA/MOS layer) — **external to K5**, K5 does not implement it | the **OpenZFS-reads-OxideFS half** of S01–S03 interop (`gate3.sh G3_IMPORT=1`) |
| D10 | Bookmarks — `dsl_bookmark.c` | deferred to **K6** (`PLAN_LAYER_07_dsl.md` §3); the `ds_phys` fields + callback slots already exist in `dsl/abi.rs` / `dsl/dataset.rs` as no-op seams | n/a for K5 — `dsl/dataset.rs` (only if a K6 pull-forward is ever requested) | nothing for K5; K6 send/recv anchors. Keep the seams open (see §2.4.3) |
| D11 | ZPL clone root — the clone must be a mountable dataset (K4 `zfsfs` create + ZIL `zero_zil`) | K4 machinery present | reuse, not rebuild: `oxidefs/crates/oxidefs-zfs/src/zfsfs/*` via the 2.3.1 clone sync | S02 "modify clone; origin unchanged" (I/O on the clone) |

> Note: the correct `ZFS_IOC_SNAPSHOT` / `ZFS_IOC_CLONE` / `ZFS_IOC_DESTROY_SNAPS`
> / `ZFS_IOC_HOLD` values come from K0's regenerated table (they are among the
> values that were wrong before K0). Do not hard-code pre-K0 constants here.

---

## 4. Checking (green gate)

**Status (gate green, 2026-10-11; re-verified 2026-11-16):** the full
`tests/parity/run.sh` (both backends, live OpenZFS 2.4.4 + oxide) is green —
D01–D11, S01–S08, X01–X04 PASS on both; X05 (the OpenZFS-reads-OxideFS half)
and the P07 interop row are the documented K8a SKIPs.

**Re-verification (2026-11-16):** the §3 table was stale at this date —
D3/D4/D5/D6/D8 are all implemented and pinned (see the rows above); D5's
clone-destroy/rmorigin half is C-import-accepted (`14.12_O11` Phase 2, live
PASS 22/0). The only remaining §3 partials are the D1/D2 **DSL-level**
COW/free wiring (the DMU primitives are built + tested; the DSL still runs
the record model — snapshots/clones are records, data blocks stay in the
head's dnode, `dsl/pool/snaps.rs` header) and D5's `async_clone_destroy`
(sync MVP). Both are documented record-model deviations tracked to K8a
(`13.01_PLAN_K8.md`), not gate blockers.

**Fix (2026-10-15, `260fe5f`): the large-write 'Corrupt' regression.**
`assemble_data_root`'s objset-root re-read used a **zero blkptr** (checksum
`Inherit`), so it verified the computed digest against the zero digest and
failed `BadChecksum` on **every ARC miss** — the commit only worked while the
same-process `open_dataset_objset` cache entry survived, and a large write
enough to evict the 4 KiB root buffer turned the commit into a spurious
`Error::Corrupt`. Now the root is re-read under the dataset's **current
`ds_bp`** (the checksum the block was last written with; `Corrupt` on a hole
`ds_bp`). Pinned by `a_to_b_write_path_re_reads_the_root_on_arc_miss` (forces
the ARC miss on the root re-read; fails `Corrupt` on the zero-blkptr code).

**Gate — K5 is done when ALL of the following hold:**
1. **S01–S03** (test IDs in `PLAN_integration_test_harness.md`) green **both backends
   + cross**:
   - **S01** snapshot: create; appears in list; hold blocks destroy; same error text.
   - **S02** clone: clone; modify clone; origin unchanged; `promote`; **interop X (snap cross)**.
   - **S03** snapshot destroy: destroy by name, wildcard; order independence.
2. **Cross-backend requirement:** clone a snapshot **taken by the other backend**
   — the **OpenZFS-reads-OxideFS** half is **gated on K8a** (`PLAN_K8.md` §2;
   `gate3.sh G3_IMPORT=1` must be green).
3. **Acceptance detail (from the operation plans):**
   - snapshot appears in `list -t snapshot`; hold blocks destroy with identical
     errno/message; destroy by name + wildcard identical.
   - `ofs clone tank/data@snap tank/clone` → modifications to clone do not affect
     origin; `origin` property set; `promote` works.
   - numeric parity on the shared head: `list -o used,refer,usedsnap,usedrefreserv`
     matches `zfs list` for the same operation sequence (masking only the
     K-determinism fields, `PLAN_LAYERS.md` §4.6).

**Success criteria this phase satisfies:**
- **CLI parity** for `snapshot, clone, destroy, promote, hold, release` (snapshot family).
- **On-disk parity** — snapshot/clone state is interchangeable across backends.

---

## 5. Risks & mitigations

| Risk | Mitigation |
|------|------------|
| **COW on embedded/LZ4 blocks** — `block_remapped` must materialize shared blocks that were stored compressed/embedded | decompress-on-copy in `dmu/dnode.rs`; unit-test both storage forms (2.1) before DSL wiring |
| **Space double-counting** — shared blocks referenced by head + clones; `usedsnap` is the hardest parity number | implement D3's accounting once, driven by the `block_born/kill/remapped` hooks; assert `list` numeric parity (gate 3) rather than trusting any single op |
| **S03 order independence** — destroying s1..sN in different orders must converge | deadlist `merge`/`first`/`last` (already in `dsl/deadlist.rs`) + birth-gated free (D1); the unit test destroys in both orders and compares `used` |
| **Promote with pre-existing clones of the clone** — C allows it; the naive swap breaks the chain | scope decision for 2.3.2: implement the swap with chain repointing, or return C's exact errno if the MVP can't express it — **do not** silently succeed with wrong state |
| **MVP persistence deviation** (block-0 extras, not dnode bonus + ZAPs) | keep the deviation documented (`dsl/dataset.rs` header) until K8a forces the real MOS layout; the ABI records in `dsl/abi.rs` are already byte-exact so the swap is contained |
| **Crash consistency** — snapshot mid-creation | snapshot creation stays one `dmu_tx` (like K4 dataset create, `dsl/pool.rs::create_dataset`); the ZIL is zeroed for the snapshot (`zero_zil` already in `DslDataset::new`) |

---

## 6. Suggested sequencing

1. **D1/D2** — `dmu/dnode.rs` clone mechanics + unit tests (standalone, no DSL changes).
2. **D6 + D4** — `@tag` resolution, then snapshot create/destroy in `dsl` + unit tests.
3. **D3/D5** — accounting hooks, derived props, clone + promote, deadlist/destroy interaction.
4. **D11** — clone ZPL root + mount/I-O round-trip test (S02 core).
5. **D7/D8** — engine verbs, control-plane reroute, `ofs promote`, destroy `@`-names.
6. **Gate** — S01–S03 both backends; interop half once K8a is green.

## 7. Reference anchors (verified)

- `module/zfs/zfs_ioctl.c:4194` — `zfs_ioc_snapshot`
- `module/zfs/zfs_ioctl.c:4429` — `zfs_ioc_destroy_snaps`
- `module/zfs/zfs_ioctl.c:4138` — `zfs_ioc_clone`
- `module/zfs/dsl_dataset.c` — `dsl_dataset_snapshot` / `dsl_dataset_clone` / `dsl_dataset_promote` / `dsl_dataset_block_born` (:139) / `_block_remapped` (:220) / `_block_kill` (:254) / `dsl_dataset_get_snapname` (:506) / `dsl_dataset_snap_lookup` (:538) / `dsl_dataset_snap_remove` (:556)
- `module/zfs/dsl_userhold.c` — holds (already ported: `dsl/userhold.rs`)
- `module/zfs/dsl_destroy.c` — `dsl_destroy_snapshot` (:636) / `_check` (:91) / `_sync` (:570) / `dsl_destroy_snapshots_nvl` (:602) / `remove_clones_key` (:250) / `clone_destroy_assert` (:821) / `async_clone_destroy` (:846)
- `module/zfs/dsl_deadlist.c:711` — `dsl_deadlist_clone`
- `module/zfs/dsl_dir.c` — `dsl_dir_is_clone` (:994) / `dsl_dir_get_usedsnap` (:1042) / `dsl_dir_get_origin` (:1067) / `dsl_dir_willuse_space` (:1513) / `dsl_dir_diduse_space` (:1611) / `dsl_dir_transfer_space` (:1619)
- `module/zfs/dnode.c`, `module/zfs/dnode_sync.c` — `dnode_sync_clone` / `dnode_block_remapped` / `dnode_block_claim` / `dnode_block_kill` / `dnode_free_object`

## 8. Missing snapshot-related features — hold / release / holds / recursive / defer

> The §0 baseline records `hold` / `release` / `holds` as "present". That is
> accurate only of the **single-snapshot, single-dataset** MVP surface.
> Cross-referencing the Rust tree against the OpenZFS C surface
> (`cmd/zfs/zfs_main.c`, `lib/libzfs/libzfs_dataset.c`) shows a set of
> **snapshot-related features that were originally missing, or only
> half-present**: recursive hold/release, the `holds` listing verb, recursive
> snapshot, defer-destroy, and tag-validation / error-text parity. This
> section planned each one, with implementation steps and the dependencies
> that must land first. New gap IDs **D12–D18** continue the §3 table.
>
> **Status (2026-11-16): all of D12–D18 are implemented and gate-pinned**
> (S04–S08 green, both backends). The per-feature "Where to implement" text
> below is kept as the implementation record.

### 8.1 Gap table — C surface vs Rust surface

| Feature | C reference | Rust today | Gap |
|---|---|---|---|
| `zfs hold <tag> <snap>` | `zfs_do_hold` (zfs_main.c:6770) → `zfs_hold` (libzfs_dataset.c:4828) | ✅ `Command::Hold{tag,dataset}` + `Pool::hold` (`engine/datasets.rs`) + `user_hold` (`dsl/userhold.rs`) | — |
| `zfs hold -r <tag> <snap>` | recursive: `zfs_hold` / `zfs_hold_one` (libzfs_dataset.c:4828/4808) | ✅ `Pool::hold_recursive` (`engine/datasets.rs`, `commands/ofs/src/hold.rs`) | **D12** ✅ done |
| `zfs release <tag> <snap>` | `zfs_do_release` (zfs_main.c:6783) → `zfs_release` (libzfs_dataset.c:4959) | ✅ `Command::Release{tag,dataset}` + `Pool::release` + `user_release` | — |
| `zfs release -r <tag> <snap>` | recursive: `zfs_release` / `zfs_release_one` (libzfs_dataset.c:4959/4928) | ✅ `Pool::release_recursive` + `user_release_many` (`engine/datasets.rs`, `commands/ofs/src/release.rs`) | **D13** ✅ done |
| `zfs holds [-rHp] <snap>…` | `zfs_do_holds` (zfs_main.c:6910) → `zfs_get_holds` | ✅ `Command::Holds{snap,recursive,scripted,parsable}` + `Pool::holds_on` (`commands/ofs/src/holds.rs`, `engine/datasets.rs`) | **D14** ✅ done |
| `zfs snapshot -r <snap>…` | `zfs_do_snapshot` (zfs_main.c:4675, `sd.recursive`) → `zfs_snapshot` recursive (libzfs_dataset.c:4112) | ✅ `Pool::snapshot_recursive` + `AnyPool::descendants_of` (`engine/datasets.rs`, `engine/anypool.rs`, `commands/ofs/src/snapshot.rs`) | **D15** ✅ done |
| `zfs destroy -d <snap>` | `zfs_do_destroy` (zfs_main.c:1726, `cb_defer_destroy`) → `zfs_destroy` / `zfs_destroy_snaps_nvl(defer)` (libzfs_dataset.c:3701/3793) | ✅ `Command::Destroy{-d}` + `DslPool::destroy_snaps(head, tags, txg, defer)` with the G1 park branch (`dsl/pool/snaps.rs`); G2 rmorigin reclaim (`dsl/pool/destroy.rs`) | **D16** ✅ done (verified 2026-11-16) |
| `.`-reserved tag / tag-too-long | "tag may not start with '.'" (zfs_main.c:6723); E2BIG → `EZFS_TAGTOOLONG` (libzfs_dataset.c, `zfs_hold_nvl`) | ✅ `validate_hold_tag` (`dsl/userhold.rs`) + the `.`-tag usage (rc 2) in `commands/ofs/src/hold.rs` | **D17** ✅ done |
| hold-already = **EEXIST** | EEXIST → `EZFS_REFTAG_HOLD` (libzfs_dataset.c, `zfs_hold_nvl`) | ✅ `user_hold`/`user_hold_many` map the duplicate tag to `Error::AlreadyExists` (EEXIST) | **D18** ✅ done |

### 8.2 Per-feature plan

#### D12 — recursive hold (`zfs hold -r`) ✅ done (verified 2026-11-16: `Pool::hold_recursive` in `engine/datasets.rs` over `dsl/pool/access.rs::descendants_of`; CLI `commands/ofs/src/hold.rs` incl. the per-snapshot error wording; S05 gate green)

**C semantics** (`zfs_hold` / `zfs_hold_one`, `libzfs_dataset.c:4808–4858`):
for the named head, add `head@snapname` to the hold nvlist **if it exists**
(C `lzc_exists`); then, when `recursive`, iterate the **child filesystems**
(`zfs_iter_filesystems_v2`) and, for each child `C`, add `C@snapname` if that
snapshot exists. So recursive hold = "hold `tag` on `snapname` at the named
head **and** at every descendant that has that snapshot". Per-snapshot errors
are aggregated into an `errors` nvlist and reported by `zfs_hold_nvl`
(`cannot hold snapshot '<name>'`).

**Where to implement:**
- **DSL**: a helper in `dsl/pool.rs` to enumerate *head + descendants* — the
  pattern already exists inline in `cmd_destroy`
  (`datasets().values().filter(|d| d.name.starts_with(prefix))`, main.rs:1203
  / main.rs:1346). Promote it to a testable:
  ```oxidefs/crates/oxidefs-zfs/src/dsl/pool.rs#L1
  impl DslPool {
      pub fn descendants_of(&self, name: &str) -> Vec<String>; // head + all nested children, name order
  }
  ```
- **`dsl/userhold.rs`**: `user_hold_many(pool, head, snapname, tag, recursive,
  txg)` — the check phase resolves each `head@snapname` / `child@snapname`
  that exists and rejects the missing ones with the C text (`cannot hold
  snapshot '<head>@<snapname>'`, ENOENT); the sync phase inserts the hold on
  each resolved dsobj and persists. One `sync_task` batch (C: one `lzc_hold`
  nvlist → one ioctl).
- **`engine.rs`**: a `hold_recursive(head, snapname, tag, txg)` overload (or a
  `recursive: bool` on `Pool::hold`).
- **CLI (`main.rs`)**: add `-r/--recursive` to `Command::Hold`; route to the
  recursive verb. Silent on success (C `zfs hold`).

**Dependencies (land first):** the `descendants_of` helper (new, small);
**D6** (`@tag` resolution in the pool, §3) so `head@snapname` resolves to a
dsobj. No DMU/DSL snapshot-op dependency — a hold attaches to an existing
snapshot dataset object, which is already a first-class `DslDataset` (§0
baseline).

**Error text:** per-snapshot failures print the C `cannot hold snapshot
'<name>'` wording; the aggregate is `errors != 0` → rc=1 with each failure on
stderr (C `zfs_hold_nvl` loop).

#### D13 — recursive release (`zfs release -r`) ✅ done (verified 2026-11-16: `Pool::release_recursive` + `user_release_many` in `dsl/userhold.rs`; CLI `commands/ofs/src/release.rs` with the ESRCH wording; S05 gate green)

Mirror of D12. **C** (`zfs_release` / `zfs_release_one`,
`libzfs_dataset.c:4928–5030`): for the named head, `lzc_get_holds`; if the
snapshot is missing → ENOENT, if the tag is not held → **ESRCH** (maps to
`EZFS_REFTAG_RELE`, "hold does not exist"); else add to the release nvlist;
then recurse into children. **Where:** `dsl/userhold.rs::user_release_many`
(reusing the D12 `descendants_of` helper); `Pool::release_recursive(...)`;
CLI `-r/--recursive` on `Command::Release`. **Dependencies:** D12's
`descendants_of`; the ESRCH mapping — today `user_release` returns
`Error::NotFound` and the CLI already prints "hold does not exist"
(main.rs:1445); keep that and just extend it to the multi-snapshot set.

#### D14 — `zfs holds` listing (recursive, scripted, parsable) ✅ done (verified 2026-11-16: `Command::Holds{snap,recursive,scripted,parsable}` + `Pool::holds_on` in `engine/datasets.rs`; CLI `commands/ofs/src/holds.rs` incl. the `NAME/TAG/TIMESTAMP` columns and `-H -p` parsable form; S04 gate green)

**Entirely missing** as a CLI verb. **C** (`zfs_do_holds`, zfs_main.c:6910 →
`zfs_get_holds`): options `-r` (recursive: list holds on `head@snapname`
**and** every descendant's `snapname` that has holds), `-H` (scripted: elide
header, tab-separated), `-p` (parsable: raw epoch instead of the formatted
timestamp). Output columns are `NAME`, `TAG`, `TIMESTAMP`; the timestamp is
`strftime(STRFTIME_FMT_STR)` with `STRFTIME_FMT_STR = "%a %b %e %H:%M %Y"`
(zfs_main.c, `zfs_do_holds`). The data source is the snapshot dataset's
holds — already present: `DslDataset.userholds: BTreeMap<tag, time>`
(dataset.rs:83) and `Pool::holds` (engine.rs:424).

**Where to implement:**
- **CLI (`main.rs`)**: new `Command::Holds { recursive, scripted, parsable,
  snaps: Vec<String> }` → `cmd_holds`; parse `@` names exactly like the C
  (each arg must be `head@snapname`; C enforces `delim = strchr(path,'@')`,
  else `'<x>' is not a snapshot`); for `-r`, also walk `descendants_of` (D12);
  collect `(name, tag, time)` rows.
- **Formatting**: a `hold_timestamp(t) -> String` helper (Rust port of the C
  `strftime` — `%a %b %e %H:%M %Y`; note `%e` is a **space-padded** day; use
  the workspace date/time crate — verify `Cargo.toml`) for non-parsable, raw
  epoch for `-p`; `-H` → tab-separated no header; default → `NAME   TAG
   TIMESTAMP` right-aligned to the max column width (C `print_holds` computes
  `max_namelen` / `max_taglen`).
- **Engine**: `Pool::holds_recursive(head, snapname)` reusing `descendants_of`.

**Dependencies:** D12's `descendants_of`; a timestamp-formatting helper (new,
small). No DSL/DMU work.

#### D15 — recursive snapshot (`zfs snapshot -r`) ✅ done (verified 2026-11-16: `Pool::snapshot_recursive` in `engine/datasets.rs` (+ `AnyPool::snapshot_recursive`), head + `descendants_of` in one txg batch; CLI `commands/ofs/src/snapshot.rs` `-r`; S06 gate green)

**C** (`zfs_do_snapshot` `sd.recursive`, zfs_main.c:4675; `zfs_snapshot`
recursive, libzfs_dataset.c:4112): create `head@snap` **and** `child@snap`
for every descendant filesystem `C`. One `zfs_snapshot_nvl` nvlist → one
batched ioctl. **Where:** `dsl/pool.rs::snapshot` currently snapshots a single
head (pool.rs:2821); add `snapshot_recursive(head, tag, txg)` that resolves
`head` + `descendants_of(head)` and issues one txg batch of snapshot ops — the
existing `snapshot` sync already allocates the dsobj, chains the links, inserts
`snapnames`, and charges `DSL_DATASET_SPACE` (pool.rs:2887 / pool.rs:3072).
CLI: `-r/--recursive` on `Command::Snapshot`. **Dependencies:** D12's
`descendants_of`; the existing D4 snapshot op (already present). Per-name
failure = first error wins, rc=1, and `no snapshots were created` on the
multi-snapshot path (C `zfs_do_snapshot`, zfs_main.c:4746).

#### D16 — defer destroy (`zfs destroy -d`) ✅ done (verified 2026-11-16 — **not** a no-op equivalent, see below): `Command::Destroy{-d}` + `DslPool::destroy_snaps(head, tags, txg, defer)` (`dsl/pool/snaps.rs`). The G1 park branch is real: a deferred destroy of a held or cloned snap sets `DS_FLAG_DEFER_DESTROY`, persists, and the record **survives** (nothing freed); the last clone's later destroy reclaims it via the G2 rmorigin in `dsl/pool/destroy.rs::free_dataset_new`. Pinned by `c_shape_defer_parks_the_origin_snap` (`dsl/pool/tests/destroy.rs`) + `clone_destroy_decrements_dd_clones_and_unblocks_snapshot` (`dsl/pool/tests/clones.rs`) + the O10-era two-clone ordering tests; S07 gate green. The remaining nuance (C reclaims on a later pool txg — the `async_clone_destroy` background path) is the sync-MVP deviation tracked with D5.

> Earlier note (superseded): the plan text below described defer as a
> no-op-equivalent over the MVP inline reclaim. That was accurate as of the
> initial K5 landing; the full C park/rmorigin shape landed afterwards
> (O10/O13 phases, `14.12_O11_destroy_hard_mimic.md`) and is the state
> verified on 2026-11-16.

**C** (`zfs_do_destroy` `cb_defer_destroy`, zfs_main.c:1726;
`zfs_destroy(zhp, defer)` / `zfs_destroy_snaps_nvl(defer)`,
libzfs_dataset.c:3701/3793 → `lzc_destroy_snaps(nv, defer, &err)`): the
snapshot name is removed now, but **block reclamation is deferred** to a later
pool txg (the C `dsl_destroy_snapshot_sync` `defer` flag hands the free to the
deadlist, `dsl_destroy.c:570`). In the MVP there is **no background txg
reclamation pressure**, so reclamation is already inline — defer is a
**no-op-equivalent** here.

**Where:** `Command::Destroy` in `main.rs` gains `-d/--defer`; parse it and
route to the existing `destroy_dataset` / `destroy_snaps` path. Document in the
`dsl` header that true deferred reclamation (a distinct C path) is out of MVP
scope and tracks to **D5** (the deadlist clone/destroy path) — **do not**
invent a fake defer that changes space timing.

**Dependencies:** none for the flag-accept + route (the destroy path exists,
§2.2). True deferred-reclaim parity is gated on D5 and is **not** a K5
blocker — track it as a parity nuance (S03 still passes because the MVP's
inline reclaim converges to the same `used`).

#### D17 — tag validation (`.`-reserved, tag-too-long)

**C:** `tag[0] == '.'` → `tag may not start with '.'` + usage (zfs_main.c:6723);
a tag that overflows the on-disk width → **E2BIG** → `EZFS_TAGTOOLONG`
(`cannot hold snapshot '<name>'`, `zfs_hold_nvl` in libzfs_dataset.c).

**Where:** a `validate_hold_tag(tag) -> OxideResult<()>` in `dsl/userhold.rs`
(empty is already rejected in `user_hold`; add the `.`-prefix check and the
length cap matching the on-disk tag field). Call it at the top of
`user_hold` / the D12/D13 batch check phase. The `.` check lives in the C
*cmd* (prints usage, not a dataset error) — add it to `cmd_hold` /
`cmd_release` too so the `usage` text matches.

**Dependencies:** none (pure validation).

**Status (done):** `validate_hold_tag` rejects an empty/`.`-prefixed tag
(`InvalidArgument`) and a tag wider than 255 bytes (`TagTooLong`, C E2BIG →
`tag too long`); the CLI prints the `tag too long` wording for the latter and
the `.`-tag `usage` (rc 2) for the former. Gated by **S08**.

#### D18 — hold-already errno + error-text parity

**C:** holding a tag that already exists on a snapshot returns **EEXIST** →
`EZFS_REFTAG_HOLD` (`cannot hold snapshot '<name>'`, `zfs_hold_nvl` in
libzfs_dataset.c).

**Rust today:** `user_hold`'s duplicate-tag branch returns
`Error::TemporarilyUnavailable` (EBUSY) with "dataset is busy"
(`dsl/userhold.rs`) — the wrong errno class and the wrong message for
"already held".

**Where:**
- **`dsl/userhold.rs`**: add an `Error::AlreadyHeld` (or reuse `AlreadyExists`)
  and map the duplicate-tag branch to it; keep `busy_message` **only** for the
  destroy-side EBUSY (`user_hold_check`), where C does use EBUSY.
- **CLI (`main.rs`)**: map the new errno to `cannot hold snapshot
  '<head>@<snap>'` (matching C `EZFS_REFTAG_HOLD`), distinct from the
  destroy-gate EBUSY text (main.rs:1287, already correct: "it's being held.
  Run 'zfs holds -r …'").
- **`engine.rs`** `error_message`: add the `AlreadyHeld` arm.

**Dependencies:** a new/mapped variant in `oxidefs_core::Error` (verify the
existing `AlreadyExists` is distinct enough; if not, add `AlreadyHeld` in
`oxidefs_core`).

**Status (done):** the duplicate-tag branch maps to `Error::AlreadyExists`
(EEXIST) → `cannot hold snapshot '<name>': tag already exists on this dataset`;
`busy_message` (EBUSY) is kept only for the destroy-side gate. Gated by **S05**.

### 8.3 Dependencies that must land first (ordering)

```/dev/null/k5_missing_deps.txt#L1-16
            D17 (tag validation, pure) ─────────────┐
            D18 (errno + text parity) ──────────────┤
                                                    ▼
   D6 (@tag resolution, §3) ──► D12 (recursive hold: needs descendants_of)
                                        │
                       ┌────────────────┼────────────────┐
                       ▼                ▼                ▼
                  D13 (rec.        D14 (holds       D15 (rec.
                      release)      listing)         snapshot)
   D5 (deadlist clone/destroy, §3) ──► D16 (defer destroy, parity nuance)
```

Concretely, sequence: **D17 + D18** (validation & error text — small, no new
data path) → **`descendants_of` helper** (the shared prerequisite for
D12/D13/D14/D15) → **D12** → **D13 / D14 / D15** in any order (all reuse the
helper + existing verbs) → **D16** (flag-accept + route; true defer tracks
D5). Nothing here depends on the DMU clone mechanics (D1/D2) or on K8a —
these are DSL/CLI surface features over already-present snapshot dataset
objects.

### 8.4 Tests (extend §2.7)

- **Unit** (`dsl`, std build): `descendants_of` returns head + all nested
  children (3-deep tree); `user_hold_many` holds the head + a present child
  snap and reports `cannot hold snapshot '<absent>@<tag>'` for a child that
  lacks it; the duplicate-tag branch returns the **already-held** errno (not
  EBUSY); `validate_hold_tag` rejects `""`, `.x`, overlong, and accepts `x`,
  `x.y`; recursive release returns the not-held errno for a snapshot without
  the tag.
- **Unit** (`engine`, std build): `Pool::holds` / `holds_recursive` rows carry
  `(name, tag, time)`; the timestamp formatter matches `"%a %b %e %H:%M %Y"`
  for a fixed epoch (guard against `%e` space-padding).
- **Integration** (`tests/parity/`, new IDs S04–S08 per §8.6):
  - **S04** `holds` listing: `zfs hold t snap` → `zfs holds -r snap` lists it
    with the same `NAME/TAG/TIMESTAMP` columns both backends; `-H -p` parsable
    form byte-matches.
  - **S05** recursive hold/release: `hold -r t snap` on a 2-deep tree; the
    hold appears on every descendant snap; `release -r t snap` clears all;
    `destroy` each snap → EBUSY while held (same text), succeeds after
    release; `hold` on an already-held tag returns the C EEXIST text, not the
    EBUSY "busy" text.
  - **S06** recursive snapshot: `snapshot -r snap` creates `snap` on head +
    every descendant (all-or-nothing on pre-existing nodes).
  - **S07** defer destroy: `destroy -d head@snap` bypasses the hold and
    dependent-clone gates (silent rc 0; the plain-`destroy` refusal wordings
    stay pinned); flag/name-level refusals byte-match; a clean snapshot is
    destroyed immediately. Reclaim nuance (C defers to a later txg) tracks
    to D5 and is **not** asserted.
  - **S08** tag validation: `hold .t snap` is refused before the kernel with
    the `.`-tag `usage` (rc 2, byte-exact, both backends); a 256-byte tag is
    `tag too long` (E2BIG) and a 255-byte tag is accepted (oxide branch only —
    the live C 256-byte probe wedged the kernel, so it is pinned out of the
    zfs branch).

### 8.5 Extended unmet-dependency table (D12–D18)

| # | Unmet dependency (C reference) | State today | Where to implement | Blocks / gates |
|---|--------------------------------|-------------|--------------------|----------------|
| D12 | Recursive hold — `zfs_hold` / `zfs_hold_one` (libzfs_dataset.c:4828/4808) | ✅ `Pool::hold_recursive` (`engine/datasets.rs`) + `descendants_of` (`dsl/pool/access.rs`) | — (done; S05) |
| D13 | Recursive release — `zfs_release` / `zfs_release_one` (libzfs_dataset.c:4959/4928) | ✅ `Pool::release_recursive` + `user_release_many` (`dsl/userhold.rs`) | — (done; S05) |
| D14 | `zfs holds` listing — `zfs_do_holds` (zfs_main.c:6910) → `zfs_get_holds` | ✅ `Command::Holds` + `Pool::holds_on` (`commands/ofs/src/holds.rs`, `engine/datasets.rs`) | — (done; S04) |
| D15 | Recursive snapshot — `zfs_snapshot` recursive (libzfs_dataset.c:4112) | ✅ `Pool::snapshot_recursive` (`engine/datasets.rs`) + CLI `-r` | — (done; S06) |
| D16 | Defer destroy — `zfs_destroy(defer)` / `zfs_destroy_snaps_nvl(defer)` (libzfs_dataset.c:3701/3793) | ✅ `Destroy -d` + `destroy_snaps(defer)` G1 park + G2 rmorigin (`dsl/pool/snaps.rs`, `dsl/pool/destroy.rs`) | — (done; S07; the `async_clone_destroy` background-reclaim nuance → D5, sync MVP) |
| D17 | Tag validation (`.`-reserved, E2BIG) — zfs_main.c:6723; libzfs_dataset.c (`zfs_hold_nvl`) | ✅ `validate_hold_tag` (`dsl/userhold.rs`) + the `.`-tag usage in `commands/ofs/src/hold.rs` | — (done; S08) |
| D18 | hold-already **EEXIST** + text — libzfs_dataset.c (`zfs_hold_nvl`) | ✅ `Error::AlreadyExists` (EEXIST) + `cannot hold snapshot '<name>': tag already exists on this dataset` | — (done; S05) |

### 8.6 Extended gate (add to §4)

**Gate additions (K5 is also done when):**
4. **S04** holds listing: `zfs holds -r <snap>` byte-matches `zfs holds -r`
   on the same pool (NAME/TAG/TIMESTAMP columns; `-H -p` parsable form
   matches) both backends.
5. **S05** recursive hold/release: `zfs hold -r` / `release -r` over a 2-deep
   tree — the hold lands on every descendant snap; a held snap refuses
   `destroy` with the **identical** EBUSY text; `release -r` clears all and
   `destroy` then succeeds; `hold` on an already-held tag returns the C
   `cannot hold snapshot '<name>'` (EEXIST) text, not the EBUSY "busy" text.
6. **S06** recursive snapshot: `zfs snapshot -r <snap>` creates the snap on
   head + every descendant; **S07** defer destroy: `zfs destroy -d <snap>`
   bypasses the hold/clone gates (silent rc 0) while the plain-`destroy`
   refusals keep the pinned S03 wordings (reclaim nuance → D5, not asserted).
7. **S08** tag validation: `hold .t <snap>` is refused with the `.`-tag
   `usage` (rc 2, byte-exact) on both backends; on the oxide branch a
   256-byte tag is `tag too long` (E2BIG) and a 255-byte tag is accepted
   (the live C 256-byte probe wedged the kernel, so it is pinned out of the
   zfs branch).

These extend, not replace, the §4 S01–S03 gate. They are **not** gated on
K8a (no OpenZFS-reads-OxideFS interop) — they run both backends + cross on an
OxideFS-created pool.

## 9. See also

`PLAN_integration_test_harness.md` (S01–S03, plus the new **S04–S08** from §8.6),
`PLAN_K4.md` (datasets it builds on), `PLAN_LAYER_07_dsl.md` (DSL design + the
K5-deferred items; §4.4 is the userhold D03 surface extended by D12–D18),
`PLAN_LAYER_04_dmu.md` (dnode/txg), `PLAN_K8.md` §2
(K8a — gates the OpenZFS-reads-OxideFS interop half), `PLAN_K6.md` (send/recv
next — hangs off the K5 block-accounting seams; send/recv's auto-hold also
touches the D12/D14 hold seams, so keep the `userholds` storage open).
`dsl/userhold.rs` (the MVP hold/release surface being extended), `dsl/pool.rs`
(the snapshot/destroy verbs D15/D16 route to), `commands/ofs/src/main.rs`
(`cmd_hold` :1398 / `cmd_release` :1429 / `cmd_destroy` :1165 — the verbs
D12–D18 extend).

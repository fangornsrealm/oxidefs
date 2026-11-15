# L0 — O13 `zfs snapshot` / `zfs clone` / `zfs promote` decision table — Phase 4 (2026-11-15)

> Part of the OxideFS ZFS parity program (see
> `99_PLAN_parity_ops_matrix.md`). O1–O12 are complete at L4 (O12
> closed 2026-11-15). O13 is the first **Phase 4** op: snapshots and
> clones — `zfs snapshot <snap>…` (incl. recursive), `zfs clone
> <origin@snap> <target>`, `zfs promote <clone>`, `zfs destroy` of a
> snapshot (incl. the **rmorigin** completion), and the
> `zfs list -o used,referenced` per-snapshot accounting
> (`zfs_ioc_space_snaps`).
>
> **The two halves, up front:**
> * **DSL surface (snapshot / clone / promote / destroy / rmorigin)** —
>   ✅ **already implemented** (pre-existing, code-verified this session):
>   `DslPool::snapshot` / `clone_dataset` / `promote_dataset` /
>   `destroy_snaps` in `dsl/pool/{snaps,clones,destroy}.rs`, mirroring C
>   `dsl_dataset_snapshot_sync_impl` / `dsl_dataset_create_sync_dd` (the
>   clone branch) / `dsl_dataset_promote_sync` /
>   `dsl_destroy_snapshot_sync_impl` + the G2 rmorigin. Every layer is in
>   place: Spa → engine `Pool` → `AnyPool` → CLI (`ofs snapshot/clone/
>   promote`) → control plane (`IocCmd::Snapshot/Clone/…`) → FUSE userspace
>   rows 28/29/30/38.
> * **This session's work:** (a) **D3 fix** — the missing **promote
>   conflict check** (C `dsl_dataset_promote_check`'s EEXIST "conflicting
>   snapshot" refusal): `promote_dataset` now refuses with
>   `Error::AlreadyExists` before any role swap, and `ofs promote` renders
>   C's exact auxiliary text, pinned by the new L4 test
>   `promote_refuses_when_the_clone_has_a_conflicting_snapshot`; (b) **this
>   table** (L0).
>
> **What is still open:** the three **live-C gates** — L1 (snapshot/clone
> on-disk **byte-parity** on a golden C pool: the ds record fields, the
> `NEXT_CLONES` / `DSL_CLONES` ZAPs, the prev-snap chain), L2 (real C
> `zfs snapshot`/`clone`/`promote` on an OX pool), L3 (OX import + read of
> a real C pool with a snapshot/clone chain). These require a live OpenZFS
> kernel and are deliberately **not** run in a session with reboot/wedge
> risk. The L4 pins close the **logic**; the live bars close the **bytes**.

## 0. C's authoritative path (O13)

### 0a. `zfs snapshot` — snapshot create

`zfs_snapshot_cb` (`cmd/zfs/zfs_main.c:4618`) → `zfs_do_snapshot`
(`:4650`) → `zfs_snapshot_nvl` (`lib/libzfs/libzfs_dataset.c:4186`,
validates the `@tag` names + the proplist) → `lzc_snapshot`
(`lib/libzfs_core/libzfs_core.c:407`) → ioctl → `zfs_ioc_snapshot`
(`module/zfs/zfs_ioctl.c:3900`).

Per-snapshot checks in `zfs_ioc_snapshot`: the name must be `@`-prefixed
and valid; the head must be in the pool (`EXDEV`); a **second snapshot of
the same filesystem in one call** is refused (`EXDEV`). Each entry queues
`dsl_dataset_snapshot` (`module/zfs/dsl_dataset.c:1937`), which queues
`dsl_sync_task(ds, dsl_dataset_snapshot_check,
dsl_dataset_snapshot_sync, ..., ZFS_SPACE_CHECK_NORMAL)` (`:1991-1994`).

**Check** — `dsl_dataset_snapshot_check_impl` (`dsl_dataset.c:1523`):

1. **EAGAIN** if `ds->ds_prev_snap_txg >= tx->tx_txg` — one snapshot per
   txg per head (`:1538-1539`);
2. **EEXIST** if a snapshot of that name exists (`:1544-1546`);
3. **EBUSY** if the head is `DS_IS_INCONSISTENT` (`:1559-1560`);
4. space: `dsl_dataset_snapshot_reserve_space` (`:1495`) →
   `dsl_dir_willuse_space` (`dsl_dir.c:1307`) →
   `dsl_dataset_check_quota` (`:4397`, `EDQUOT` / `ERESTART`).

**Sync** — `dsl_dataset_snapshot_sync_impl` (`dsl_dataset.c:1725`), in
order:

1. `ss_count_adjust` (`:1750`);
2. the **`$ORIGIN` special case**: `crtxg = 1` (`:1755-1758`) — a
   snapshot named `$ORIGIN` records creation txg 1 (the rollback
   target's bookkeeping);
3. `dmu_object_alloc` the ds record (`:1762`);
4. **`ds_dir_obj` = the head's dir** (`:1767`, the snapshot **shares**
   the head's dir — no new dir is allocated);
5. `ds_fsid_guid = unique_create()` (`:1767`), random `ds_guid`
   (`:1768`);
6. `ds_prev_snap_obj` / `ds_prev_snap_txg` **copied from the head**
   (`:1770-1771`) — the snapshot's prev pointer is the head's prev
   snapshot;
7. `ds_next_snap_obj` = the head (`:1772`);
8. **`ds_num_children = 1`** (`:1773`);
9. `ds_creation_time` (`:1774`), `ds_creation_txg = crtxg` (`:1775`);
10. **prev-swap chain rewire** (`~1796-1814`): the head's prev snapshot
    (if any) gains a next pointer into the new snapshot — the snapshot
    list is a doubly-linked chain `prev ↔ head`;
11. the head's `ds_prev_snap_obj` / `ds_prev_snap_txg` = the snapshot
    (`:1882-1883`), the head's `ds_unique_bytes = 0` (`:1884`) +
    `DS_FLAG_UNIQUE_ACCURATE` — the head's unique space is now the
    snapshot's;
12. `zap_add` the tag into the head's `ds_snapnames_zapobj`
    (`:1889-1891`).

**Not created here:** the snapshot's `ds_props_obj` / `ds_userrefs_obj`
(lazy) and its DMU objset (lazy, `dmu_objset.c:1342` on first use). The
snapshot is a **dataset record + dir sharing**, not a copy.

### 0b. `zfs clone` — clone create

`zfs_ioc_clone` (`zfs_ioctl.c:3844`; props are applied **non-atomically
after** the clone) → `dsl_dataset_clone` (`dsl_dataset.c:3402`), which
queues check + sync (`:3413`).

**Check** — `dsl_dataset_clone_check` (`dsl_dataset.c:3326`):

1. **EEXIST** if the target exists (`:3346`);
2. **EINVAL** if the origin is not a snapshot (`:3358-3363`).

**Sync** — `dsl_dataset_clone_sync` (`:3376`) →
`dsl_dataset_create_sync(pdd, tail, origin, 0, ...)` (`:3389`) → the
clone branch of `dsl_dataset_create_sync` (`:1315`) →
`dsl_dataset_create_sync_dd` (`:1177`), in order:

1. `ds_dir_obj` — a **new** dir for the clone (a clone is a head);
2. **`ds_fsid_guid = unique_create()`** (`:1202`), random `ds_guid`
   (`:1203-1204`);
3. the `ds_snapnames_zapobj` ZAP (`:1205-1207`);
4. clone branch: `ds_prev_snap_obj` / `ds_prev_snap_txg` = **the
   origin's** (`:1216-1218`) — the clone's prev-snap chain starts at the
   origin snapshot;
5. copy the bytes / `ds_bp` from the origin (the clone's bonus +
   `ds_dnode` are seeded from the origin's);
6. **`origin->ds_num_children++`** (`:1244`) — the origin now has a
   child;
7. `ds_deadlist_obj = dsl_deadlist_clone` of the head's (`:1247-1249`);
8. the **`NEXT_CLONES` ZAP** (`DMU_OT_NEXT_CLONES`, type 37):
   `zap_add_int(clone dsobj)` (`:1253-1262`) — the origin snapshot's
   list of the clone heads it spawned;
9. **`dd->dd_origin_obj = origin`** (`:1265`) + the origin dir's
   **`dd_clones` ZAP** (`DMU_OT_DSL_CLONES`, `:1266-1275`) — the clone
   bookkeeping both ways (K5 D5, pinned at O1);
10. `dd->dd_head_dataset_obj = dsobj` (`:1288`).

### 0c. `zfs promote` — role swap

`zfs_do_promote` (`cmd/zfs/zfs_main.c:4176`) → `zfs_promote`
(`lib/libzfs/libzfs_dataset.c:4097`) → `lzc_promote`
(`lib/libzfs_core/libzfs_core.c:344`) — the legacy ioctl form; on EEXIST
the kernel's `zc.zc_string` (the **conflicting snapshot name**) is copied
back to the caller (`:358-361`).

**Kernel** — `zfs_ioc_promote` (`zfs_ioctl.c:6358`, requires
`dsl_dir_is_clone`) → `dsl_dataset_promote` (`dsl_dataset.c:4023`), which
queues check + sync (`:4052`, `ZFS_SPACE_CHECK_RESERVED`).

**Check** — `dsl_dataset_promote_check` (`dsl_dataset.c:3436`): walk the
origin head's shared snapshots; for each, if
`dsl_dataset_snap_lookup(hds, ds->ds_snapname)` **finds a snapshot of the
same name on the clone head** → conflict (`:3531-3590` loop; after the
loop `conflicting_snaps → SET_ERROR(EEXIST)` `:3589-3590`, with the
conflicting name in `zc_string`). Moving it over would **overwrite** the
clone's own snapshot — the promote must be refused whole.

**Sync** — `dsl_dataset_promote_sync` (`dsl_dataset.c:3660`), in order:

1. swap the origin chain (`:3701-3714`);
2. swap `dd_origin_obj` / `dd_origin_txg` + the `dd_clones` ZAPs
   (`:3716-3749`) — the clone becomes the head; the origin head becomes
   a clone of the (renamed) snapshot;
3. move each shared snapshot: evict the objset, `zap_remove` from the
   origin head's snapnames + `zap_add` into the clone's, rewrite
   `ds_dir_obj` (`:3770-3832`);
4. space deltas (`:3843-3859`); `origin_ds->ds_unique_bytes =
   ddpa->unique` (`:3861`); history (`:3873`).

**Userspace errors** (`zfs_promote`, libzfs_dataset.c:4097-4148):

- target is a snapshot → `EZFS_BADTYPE`, aux **"snapshots can not be
  promoted"**;
- no origin → `EZFS_BADTYPE`, aux **"not a cloned filesystem"**;
- EEXIST → `EZFS_EXISTS`, aux **"conflicting snapshot '%s' from parent
  '%s'"** — the name from `zc_string`, the parent = the clone's origin
  (`dds_origin`).

### 0d. `zfs destroy` of a snapshot + rmorigin

**Check** — `dsl_destroy_snapshot_check_impl`
(`module/zfs/dsl_destroy.c:56`): a **user hold** → `EBUSY` (`:78-79`); a
snapshot with **`ds_num_children > 1`** (a clone lives) → `EEXIST`
(`:82-83`); queued by `dsl_destroy_snapshot_check` (`:92`).

**Sync** — `dsl_destroy_snapshot_sync_impl` (`dsl_destroy.c:308`): if a
clone still references it, the snapshot is **not freed** — it gets
`DS_FLAG_DEFER_DESTROY` (`:327`) + the "defer_destroy" history entry, and
the destroy returns; otherwise the full unlink: deadlist +
`dsl_dataset_snap_remove` + the ZAP frees + `dmu_object_free_zapified`.

**rmorigin** (in `dsl_destroy_head_sync_impl`): the condition
(`:1028-1031`) —
`rmorigin = dsl_dir_is_clone(ds->ds_dir) && DS_IS_DEFER_DESTROY(ds->ds_prev)
&& ds_prev->ds_num_children == 2 && ds_prev->ds_userrefs == 0`; the effect
(`:1169-1175`) — destroying the **clone head** completes the **deferred
destroy of its origin snapshot** in the same sync: the snapshot is
destroyed directly (`dsl_destroy_snapshot_sync_impl(prev, B_FALSE, tx)`
`:1172`) instead of being parked again.

### 0e. `zfs list -o used,referenced` — the per-snapshot space

`zfs_ioc_space_snaps` (`zfs_ioctl.c:6959`): the **incremental**
used / compressed / uncompressed between two adjacent snapshots — what
the per-snapshot `used` / `referenced` rows report (a snapshot's `used`
= the head's space up to it; `referenced` = the delta from its prev
snapshot). The live-C O5/O6 cells pin the render; OX renders `-` for
AVAIL/USEDSNAP/USEDREFRESERV on snapshot rows (C's live behavior, pinned
in `oxidefs-user`).

## 1. OX's current state (code-verified)

| concern | OX site | behavior |
|---------|---------|----------|
| snapshot (DSL) | `crates/oxidefs-zfs/src/dsl/pool/snaps.rs:41` `DslPool::snapshot`; `:192` `snapshot_new`, `:137` `snapshot_old` | C `dsl_dataset_snapshot_sync_impl` shape: **shares the head's dir**, the prev-swap chain rewire, `num_children = 1`, `$ORIGIN` → creation txg 1, the head re-clones its deadlist + seed bpobj, the head `unique = 0` + `UNIQUE_ACCURATE`, the snapnames map |
| snapshot space | `snaps.rs:676` `snapshot_diduse_space`, `:690` `snapshot_unduse_space` | NEW layout charges only `dirty_space` |
| snapshot destroy | `snaps.rs:414` `destroy_snaps`, `:472` `destroy_one_snap`, `:536` `free_snapshot_new` | the defer half parks via `DS_FLAG_DEFER_DESTROY` (G2); a hold or a live clone → `Error::TemporarilyUnavailable` (C's EBUSY class — the documented O11 divergence, `snaps.rs:470-471`: C reports EEXIST for the cloned case); the free half (G4 shared-dir discrimination, G7 `next_clones` empty check) |
| clone (DSL) | `crates/oxidefs-zfs/src/dsl/pool/clones.rs:416` `clone_dataset`; `:479` `clone_dataset_new` | the 7 objects (dir / dsobj / childmap / props / snapmap / deadlist / dl_bpobj); the dir `dd_origin_obj = snap`; the ds `prev = snap`, `prevtxg` = the origin's creation txg; the `NEXT_CLONES` + `dd_clones` ZAPs via `ensure_clone_bookkeeping_zaps` (`:52`); `snap_clone_count` (`:170`); `destroy_clone_bookkeeping` (`:208`) |
| clone (OLD layout) | `clones.rs:701` `clone_dataset_old` | the name-ZAP variant |
| **promote (DSL)** | `clones.rs:761` `promote_dataset` | the role swap (origin bookkeeping, the snapshot move + rename, the snapnames-map move, the record writes) + the **conflict check** (this session, `:818-829`): the clone head already owns a snapshot under the moved tag → `Error::AlreadyExists` before any mutation (C `dsl_dataset_promote_check` EEXIST) |
| snapshot list ops | `clones.rs:251` `free_snap_and_unchain` | the unchain + free of a parked/destroyed snapshot |
| Spa | `crates/oxidefs-zfs/src/spa/access.rs:146` `Spa::snapshot`, `:174` `Spa::clone` | the commit seam |
| engine | `crates/oxidefs-server/src/engine/datasets.rs:680` `Pool::snapshot`, `:702` `snapshot_recursive`, `:739` `Pool::clone` (COW vdev-file copy), `:782` `Pool::promote` | the in-process API |
| AnyPool | `crates/oxidefs-server/src/engine/anypool.rs:121/142/185` `snapshot` / `snapshot_recursive` / `clone` | the wire-agnostic surface |
| CLI | `commands/ofs/src/{snapshot,clone,promote}.rs` | C stderr messages + rc (engine mode + wire-parity mode); `promote.rs` maps `NotSupported` → "not a cloned filesystem", `AlreadyExists` → "conflicting snapshot '<tag>' from parent '<origin>'" (this session), `DatasetNotFound` → "dataset does not exist" |
| control plane | `crates/oxidefs-server/src/control.rs:76-104` | `IocCmd::Snapshot` / `Clone` / `DestroySnaps` / `SpaceSnaps` / `SnapshotListNext` handlers |
| render | `crates/oxidefs-user/src/dataset.rs` | `usedsnap` / `usedrefreserv` / `origin`; snapshot rows show `-` for AVAIL / USEDSNAP / USEDREFRESERV (live-C pinned) |
| rmorigin (G2) | `crates/oxidefs-zfs/src/dsl/pool/destroy.rs:586` `free_dataset_new` | computed `:648-657` (pre-decrement count), fires `:719-727` — destroying the clone head completes the origin snapshot's deferred destroy (C `dsl_destroy_head_sync_impl` `:1028-1031` / `:1169-1175`) |
| **L4 pins (snapshot)** | `dsl/pool/tests/snaps.rs` (9) | `snapshot_create_charges_head_and_links_the_chain`, `snapshot_rejects_bad_tags_existing_and_snapshot_heads`, `snapshot_destroy_by_tag_unchains_and_returns_the_charge`, `snapshot_destroy_wildcard_and_at_name_routing`, `snapshot_destroy_is_busy_for_holds_and_clones`, `snapshot_destroy_is_order_independent`, `new_layout_snapshot_roundtrip`, `new_layout_snapshot_chain_survives_reopen`, `new_layout_snapshot_survives_reopen` |
| **L4 pins (clone/promote)** | `dsl/pool/tests/clones.rs` (8) | `clone_create_sets_origin_and_gates_snapshot_destroy`, `clone_create_rejects_bad_origin_and_existing_target`, `clone_destroy_decrements_dd_clones_and_unblocks_snapshot`, `promote_swaps_roles_and_renames_the_snapshot`, `promote_rejects_non_clone_and_snapshot`, **`promote_refuses_when_the_clone_has_a_conflicting_snapshot`** (new this session), `promote_is_neutral_on_used`, `new_layout_clone_and_promote_roundtrip` |

## 2. DELTA clusters (D1–D5)

D1–D5 are all **✅ PARITY on code** — the C path is mirrored and each is
L4-pinned. The one genuine gap found this session (D3, the promote
conflict check) is **closed** (code + pin + CLI message). The
accepted-class (99.06) notes are documented inline.

### D1 — snapshot create + destroy (+ the defer/rmorigin machinery)  ✅ PARITY

`DslPool::snapshot_new` (snaps.rs:192) mirrors C
`dsl_dataset_snapshot_sync_impl` (dsl_dataset.c:1725) in the load-bearing
order: the **shared dir** (no new dir allocation), the prev-swap chain
rewire (the head's prev snapshot gains a next into the new snap),
`num_children = 1`, the `$ORIGIN` → txg 1 special case, the head
`unique = 0` + `UNIQUE_ACCURATE`, and the snapnames registration. Destroy
mirrors `dsl_destroy_snapshot_*` (dsl_destroy.c:56/:308): a hold or a
live clone refuses (the EBUSY class — **accepted-class note:** OX reports
`TemporarilyUnavailable` where C reports `EEXIST` for the *cloned* case;
documented at `snaps.rs:470-471` as the O11 divergence, not a bug to
"fix"); the defer half parks `DS_FLAG_DEFER_DESTROY` and the rmorigin
(G2, destroy.rs:586) completes a parked origin when its clone head dies
— the C `:1028-1031` condition and `:1169-1175` effect. **Accepted-class
note:** C's **EAGAIN** "one snapshot per txg per head" (dsl_dataset.c
`:1538-1539`) is N/A in OX's single-commit model (no two concurrent
txgs). **Pinned** by the nine `snaps.rs` L4 tests (create/chain/charge,
the bad-tag/existing/snapshot-head refusals, destroy-by-tag,
wildcard/`@`-name routing, the hold/clone EBUSY, order-independence, and
the three NEW-layout roundtrips incl. chain-survives-reopen).

### D2 — clone create  ✅ PARITY

`clone_dataset_new` (clones.rs:479) mirrors the clone branch of
`dsl_dataset_create_sync_dd` (dsl_dataset.c:1177): the **new** dir,
`dd_origin_obj = the origin snap`, `ds_prev = the origin` + `prevtxg` =
the origin's creation txg, the `NEXT_CLONES` + `dd_clones` ZAPs
(K5 D5 — the O1-pinned clone bookkeeping), the origin's
`num_children++`, and the deadlist clone. Refusals match
`dsl_dataset_clone_check` (dsl_dataset.c:3326): existing target →
`AlreadyExists`, non-snapshot origin → `NotSupported` (C's EINVAL class
rendered at the CLI). **Pinned** by
`clone_create_sets_origin_and_gates_snapshot_destroy`,
`clone_create_rejects_bad_origin_and_existing_target`, and
`clone_destroy_decrements_dd_clones_and_unblocks_snapshot`.

### D3 — promote (role swap)  ✅ PARITY (conflict check closed this session)

`promote_dataset` (clones.rs:761) mirrors C `dsl_dataset_promote_sync`
(dsl_dataset.c:3660): the origin bookkeeping swap, the snapshot move +
rename (the snap name is derived from the containing head, which is now
the promoted clone), the snapnames-map move both ways, the NEW-layout
`ds_snapnames_zapobj` `zap_remove`/`zap_add` (the OLD-layout
name-map variant), and the used-accounting **neutrality** (C
`dsl_dataset_apply_deltas` / `dsl_dir_diduse_transfer_space` — each dir
already holds its own space; promoting moves no space). Refusals match
`zfs_promote` (libzfs_dataset.c:4097): a snapshot → "snapshots can not be
promoted" (`NotSupported`), a non-clone → "not a cloned filesystem"
(`NotSupported`), a missing dataset → `DatasetNotFound`.

**Closed this session:** C's `dsl_dataset_promote_check`
(dsl_dataset.c:3436, the `:3531-3590` conflict loop) — if the clone head
already owns a snapshot under the moved tag, the promote is refused
whole (EEXIST; `zfs_promote` renders "conflicting snapshot '<tag>' from
parent '<origin>'"). OX previously had **no** check: the `clone.
snapnames.insert(tag, …)` step would have silently **overwritten** the
clone's own snapshot record — a refuse-never-corrupt violation. Now
`promote_dataset` returns `Error::AlreadyExists` before any mutation, and
`ofs promote` renders C's exact auxiliary text (the conflicting tag
derived from the clone's origin name). **Pinned** by the new
`promote_refuses_when_the_clone_has_a_conflicting_snapshot` (refusal +
pool-unchanged: 4 datasets, the clone's own snapshot intact, the shared
snapshot still under the origin, no role swap).

### D4 — snapshot destroy / rmorigin interplay  ✅ PARITY

Covered by D1's destroy half + the G2 rmorigin (destroy.rs:586): the
parked-then-completed sequence (`destroy_snaps` on a cloned head parks
`DEFER_DESTROY`; the clone head's `free_dataset_new` then destroys the
origin snapshot in the same commit — the C `:1028-1031` condition +
`:1169-1175` effect). **Pinned** by
`clone_destroy_decrements_dd_clones_and_unblocks_snapshot` (the unblock
half), `snapshot_destroy_is_busy_for_holds_and_clones` (the refuse half),
and the O10-era `ox_shape_two_clones_first_keeps_parked_second_reclaims`
(the two-clone rmorigin ordering).

### D5 — the per-snapshot space + render  ✅ PARITY (MVP)

`snapshot_diduse_space` / `snapshot_unduse_space` (snaps.rs:676/:690)
charge only the `dirty_space` (NEW layout), and the render
(`oxidefs-user/src/dataset.rs`) shows `-` for AVAIL / USEDSNAP /
USEDREFRESERV on snapshot rows — C's live-C pinned behavior. C's exact
incremental deltas (`zfs_ioc_space_snaps`, zfs_ioctl.c:6959) are the
**live-C L1/L3** bar (the bytes), not an L4 concern. **Accepted-class
note:** C's `snapshot_limit` / `filesystem_limit` quota gates (the
`EDQUOT` half of `dsl_dataset_snapshot_check_impl`'s step 4) are not
modeled — an accepted-MVP gap (the limits are not part of the byte-parity
surface OX models).

## 3. Corrections to prior pins (this session)

- **The promote conflict check was missing** (the one genuine OX gap in
  O13). C `dsl_dataset_promote_check` (dsl_dataset.c:3436) refuses a
  promote whose clone head already has a snapshot under the moved tag —
  EEXIST, "conflicting snapshot '<tag>' from parent '<origin>'". OX's
  `promote_dataset` performed no such check; its `snapnames.insert(tag, …)`
  would have silently overwritten the clone's own snapshot. Closed: the
  check at `clones.rs:818-829` (`Error::AlreadyExists`), the CLI mapping
  in `commands/ofs/src/promote.rs`, and the L4 pin
  `promote_refuses_when_the_clone_has_a_conflicting_snapshot`. No other
  O13 surface changed.
- The O13 C paths were re-verified against the Klaras fork this session
  (the O13 write/read surface itself was pre-existing — unlike O12, no
  write-path build was needed).

## 4. Close order — Phase 4 (snapshots/clones) — L4 ✅ PASS / L1–L3 ⏳ pending (live C)

### L4 — the logic bar — ✅ PASS

The O13 logic (snapshot create/destroy + defer/rmorigin + clone +
promote + the conflict refusal) is fully L4-pinned and green:

| surface | L4 pin | status |
|---------|--------|--------|
| snapshot create (chain + charge + `$ORIGIN` + refusals) | `snaps.rs` × 3 | ✅ |
| snapshot destroy (tag / wildcard / `@`-name / order / EBUSY) | `snaps.rs` × 4 | ✅ |
| NEW-layout snapshot roundtrip (reopen, chain survives) | `snaps.rs` × 3 | ✅ |
| clone create (origin + bookkeeping + refusals) | `clones.rs` × 3 | ✅ |
| promote (role swap + rename + used-neutral + refusals) | `clones.rs` × 3 | ✅ |
| **promote conflict check (new this session)** | `clones.rs::promote_refuses_when_the_clone_has_a_conflicting_snapshot` | ✅ (new) |
| NEW-layout clone+promote roundtrip | `clones.rs::new_layout_clone_and_promote_roundtrip` | ✅ |
| rmorigin (two-clone parking/reclaim ordering) | `destroy.rs::ox_shape_two_clones_first_keeps_parked_second_reclaims` | ✅ |

### L1 / L2 / L3 — the live-C bars — ⏳ pending

These require a live OpenZFS kernel (the Wedge discipline in `99_PLAN`
forbids running them with reboot risk). Each is **logic-ready** (D1–D5
are ✅ parity on code), so the live bars only verify the **bytes** against
a real C pool:

- **L1** — snapshot/clone on-disk **byte-parity** on a golden C pool: the
  snapshot ds record fields (shared dir, the prev/next chain,
  `num_children`, `creation_txg`), the `NEXT_CLONES` / `DSL_CLONES` ZAP
  contents, the `dd_origin_obj` / `dd_clones` bookkeeping, and the
  deferred-destroy flag on a cloned snapshot — `zdb`-diffed against OX's.
- **L2** — real C `zfs snapshot` / `zfs clone` / `zfs promote` on an OX
  pool: rc=0, dmesg clean, C re-reads the chain / the snapnames / the
  clone bookkeeping it wrote (and the promote-conflict EEXIST with the
  exact auxiliary text).
- **L3** — real C pool with a snapshot/clone chain (incl. a parked
  deferred-destroy + rmorigin) → OX import + read: OX reads the chain
  (the prev/next pointers, the shared dir, the `origin` prop) and the
  per-snapshot rows render per C.

## 5. Status roll-up

- **Snapshot create/destroy (+ defer + rmorigin)**: ✅ parity on code +
  L4 pins (9 `snaps.rs` tests + the O10 rmorigin ordering test).
- **Clone create (+ bookkeeping)**: ✅ parity on code + L4 pins.
- **Promote (role swap + the conflict refusal)**: ✅ parity on code —
  the conflict check + the CLI message closed this session, pinned.
- **Space/render**: ✅ parity on code (the `-` rows live-C pinned; the
  exact deltas are the L1/L3 bytes).
- **Decision table (L0)**: ✅ this file.
- **L1 / L2 / L3 (live-C byte bars)**: ⏳ pending — logic-ready, awaiting
  a live OpenZFS kernel (Wedge discipline).

**O13 is green at L4 (logic).** The three live-C bars are the remaining
Phase 4 work and are deliberately deferred to a supervised C session.

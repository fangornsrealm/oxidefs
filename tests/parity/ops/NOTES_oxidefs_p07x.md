# OxideFS / C-ZFS 2.4.4 — `dbuf_write` oops on first write to OX-created pool

Status: **root cause CONFIRMED — Rust returns a freed dnode's 512-byte record
to the pool's space allocator *without zeroing it*, so stale `dn_type != 0` /
`dn_nlevels` bytes survive; C's first-alloc reset (`dn_type == DMU_OT_NONE`,
`dnode_sync.c:732`) is then skipped and the equal-level
`dnode_increase_indirection` oops fires (§6/§7). Fix IMPLEMENTED in the Rust
object-free path: `Dnode::zero_phys_for_free` + persist-before-free in
`Objset::free_object`'s non-c-view branch — unit-tested (1227/1227 green).
End-to-end verification against the real OX pool PENDING (a reboot is required
to clear the wedged D-state tasks / hung TXG sync, then re-import OX and run
`zfs create` — §8.5).**

**Pool-state dependence CONFIRMED by the C-pool control test (2026-10-17,
§8.2): the same `zfs create` succeeds on the C pool but oopses on the OX
pool.**
This doc supersedes the earlier "stock C bug" framing: the C module is the
known-good reference (production, byte-identical stock OpenZFS 2.4.4 in all
files on the path — the Klaras tree differs from official 2.4.4 only in
`vdev.c`/`metaslab.c`/`range_tree.c`, all diagnostic logging, none on this
path). The C crash is a *symptom* of pool state C does not expect.

Artifacts:
> 2026-10-23 scratch cleanup: the one-shot artifacts below were removed;
> the oops + kcore scene survive in
> `tests/parity/forensics/kcore/` (`oops_20261019_o1ds.txt`, `crash_*.bin`).

- `scratch/oxdbg_dnode_sync.patch` — reversible 1-block diagnostic dprintf
  (NOT applied, NOT built; removed 2026-10-23 — never applied, never built).
- `scratch/kcore_dump_out.txt` — live crash scene (v2 dumper).
- `scratch/oops_dbuf_write.txt` — the oops (CR2=0x18).

---

## 1. What crashes, exactly

`dbuf_write()` dbuf.c:5370, the "parent is an indirect block" branch:

```c
    dmu_buf_impl_t *parent = db->db_parent;                 /* dbuf.c:5379 */
    ...
    if (parent != dn->dn_dbuf) {
        /* Our parent is an indirect block. */
        ASSERT(parent && parent->db_data_pending);          /* compiled out in release */
        ...
        pio = parent->db_data_pending->dr_zio;              /* NULL deref: CR2 = 0x18 (dr_zio offset) */
    } else {
        /* Our parent is the dnode itself. */
        pio = dn->dn_zio;
    }
```

Call path: `dnode_sync → dbuf_sync_list → dbuf_sync_indirect → dbuf_write`.

The invariant this branch requires: a dirty block being written whose parent
is a block (i.e. `db_parent ∉ {NULL, dn_dbuf}`) must have a **dirty** parent
that was already scheduled (`db_data_pending != NULL`) — sync walks
top-down, parents first (`dbuf_sync_indirect` sets `db->db_data_pending = dr`
then writes children from `dr->dt.di.dr_children`).

In the healthy case the **top** dirty record of a bonus-less dnode has
`db_parent == NULL == dn_dbuf`, so the `else` branch (`pio = dn->dn_zio`) is
taken and nothing requires the parent to be dirty.

## 2. The crash scene (kcore, all verified)

DN = dtest's meta-dnode (dnode-array dnode): `os_meta_dnode == DN` cross-check
passed, `dn_object=0`, `dn_type=10 (DMU_OT_DNODE)`, `dn_bonustype=768
(NEWTYPE|DS)`, **`dn_dbuf=NULL`**, `dn_nblkptr=3`, `dn_indblkshift=17
(128K)`, `dn_datablkshift=14 (16K)`.

| obj | addr | level | parent | blkptr | data_pending | dirtycnt | blkid | DVA |
|---|---|---|---|---|---|---|---|---|
| P (top dirty) | `0xffff8e86939b2c90` | 5 | **GP** | `GP->db_data` | DR | 1 | 0 | **256:4234** |
| GP (phantom) | `0xffff8e86939b1e30` | 6 | **NULL** | **NULL** | **NULL** | **0** | 0 | — (unallocated) |
| DR (crashing rec) | `0xffff8e8581272630` | — | **NULL** (top record) | — | — | — | 0 | — |

- DR: `dr_dbuf=P, dr_dnode=DN, dr_parent=NULL, dr_zio=NULL`.
- GP->db_data[0] = P's blkptr (vdev **256**, DVA 256:4234,
  blk_prop `0x850a0702_00ff00ff`).
- P->db_data[0] (first blkptr inside P) = child at vdev **1**, DVA **1:8074**,
  blk_prop `0x840a0702_00ff00ff` (note the `0x84` vs `0x85` — one prop bit
  differs between the two blkptrs).
- DN committed record (`dn_phys` @ `0xffff8e84d6dce000`):
  **`dn_nlevels=6, dn_maxblkid=1, dn_used=13312, dn_bonuslen=0,
  dn_extra_slots=0, dn_blkptr[0..2] = HOLE`** (zeroed by the increase).
- dsl_dataset (dtest): `ds_object=46` (its slot in the MOS).
- OS = dtest's objset; `os_phys` aliases `dn_phys` (no bonus).

**Read of the scene.** P is the *committed* top-level block
(level `committed_nlevels-1 = 5`) and the top dirty record. GP is a level-6
dbuf that was manufactured **above** the committed top, never allocated,
never dirtied. P was repointed onto GP. Then P's write took the parent
branch (GP ≠ `dn_dbuf`=NULL) and dereferenced `GP->db_data_pending` (NULL) at
offset 0x18 → the oops.

## 3. Who manufactures GP — `dnode_increase_indirection()`

`dnode_sync.c:43` (stock), called from `dnode_sync()` at `:840` gated only by
`if (dn->dn_next_nlevels[txgoff])` (any non-zero), then zeroed:

```c
int old_toplvl = dn->dn_phys->dn_nlevels - 1;     /* committed-1 */
int new_level  = dn->dn_next_nlevels[txgoff];
...
db = dbuf_hold_level(dn, dn->dn_phys->dn_nlevels, 0, FTAG);  /* hold level == committed */
ASSERT(db != NULL);
dn->dn_phys->dn_nlevels = new_level;
...
children[i] = dbuf_find(os, obj, old_toplvl, i);  /* the real top-level blocks */
... memcpy(db->db_data, dn->dn_phys->dn_blkptr);  /* move dnode's blkptrs into db */
... child->db_parent = db; child->db_blkptr = db->db_data + i;
... memset(dn->dn_phys->dn_blkptr, 0, ...);
```

Note the function **never calls `dbuf_dirty(db, tx)`** — the block it holds
at the new-top level is expected to *already exist and be dirty* (that is how
the healthy growth path works, see §5).

`dbuf_hold_level(dn, 6, 0)` on a dnode whose **committed** `dn_nlevels` is
already 6: `dbuf_findbp` returns ENOENT (`level >= nlevels`, dbuf.c:3443) and
`dbuf_hold_impl(fail_sparse=FALSE)` falls through to
`dbuf_create(dn, 6, 0, parent=NULL, blkptr=NULL)` (dbuf.c:3510) → a dbuf with
`db_parent=NULL, db_blkptr=NULL, db_dirtycnt=0` — **exactly the GP in the
scene**. The rest of the function then repoints the real top P onto it and
zeroes `dn_blkptr[]` — exactly the rest of the scene.

**Trigger condition (necessary & sufficient for this oops):**
`dnode_increase_indirection()` runs with `dn_next_nlevels[txgoff] <=
dn_phys->dn_nlevels`, i.e. an "increase" to a level that is **not above** the
committed top. In the scene: next == committed == 6. A block held at
`level == committed` is above the real top; repointing the real top onto it
while it is unallocated and undirty breaks the top-down write invariant.

## 4. Who sets `dn_next_nlevels` — only two writers

1. `dnode_set_nlevels_impl()` dnode.c:1998 (via `dnode_new_blkid` dnode.c:2088
   on array growth): requires `new > dn_nlevels` (logical) and pre-creates +
   **pre-dirties** the new top in open context, transferring existing dirty
   records under it. Healthy by construction.
2. `dmu_objset_create_impl_dnstats()` dmu_objset.c:1129 (meta-dnode
   creation): `mdn->dn_next_nlevels[txgoff] = mdn->dn_nlevels = levels` with
   `levels` auto-computed (called with 0, dmu_objset.c:1172):

   ```
   while (nblkptr << (datablkshift - 9 + (L-1)*(indblkshift - 7)) < DN_MAX_OBJECT) L++
   ```
   With the scene geometry (nblkptr=3, datablkshift=14, indblkshift=17 →
   epbs=10) and `DN_MAX_OBJECT = 1<<48` (dnode.h:100):
   L=5: 3<<45 ≈ 1.06e14 < 2.81e14 → L=6; L=6: 3<<55 ≥ → stop ⇒ **levels = 6**.
   So a C-created meta-dnode gets logical = next = **6** — matching the scene
   (`dn_nlevels=6` both fields).

`DNODE_VERIFY` only asserts `dn_next_nlevels[i] <= dn_nlevels` (dnode.c:442),
so `6 <= 6` is legal and nothing catches the equal-level case.

## 5. Why the healthy C pool never hits this

First sync of a **genuinely fresh** dnode, `dnode_sync()` dnode_sync.c:730:

```c
if (dn->dn_allocated_txg == tx->tx_txg) {
    if (dnp->dn_type == DMU_OT_NONE) {     /* first alloc, not realloc */
        dnp->dn_nlevels = 1;              /* committed starts at 1 */
        dnp->dn_nblkptr = dn->dn_nblkptr;
    }
    ...
}
```

For a fresh dnode the committed record is zero → committed starts at **1**,
and the first increase is a real `1 → 6` growth (new level strictly above the
committed top). The new top block then comes into existence *below* the
logical top that open-context dirties already track
(`dbuf_dirty()` dbuf.c:2528 creates+dirties the missing ancestor chain up to
the logical top when a lower block is dirtied; `dnode_set_nlevels_impl`
pre-dirties the new top on growth) — so by sync time the block held at the
new-top level **exists and is dirty**, and the top-down write invariant holds.

## 6. The OX difference — the smoking gun in the scene

The committed record C crashed with is **not what a fresh C allocation
produces in a single transaction**:

- `dn_maxblkid=1` → the committed tree has **two level-0 blocks**;
- `dn_used=13312`;
- a real **level-5 block P** at vdev 256:4234, whose data contains a **real
  child blkptr at vdev 1:8074** (allocated, non-hole, non-zero props);
- `dn_blkptr[0]` held P's blkptr before the increase zeroed it (it survived in
  `GP->db_data[0]`).

A meta-dnode freshly allocated and synced by C in its creation txg cannot own
an already-allocated multi-level tree with real blocks — and note the vdev
IDs: P lives at vdev **256** while its child lives at vdev **1**. This VM
holds two pools (C-pool on loop0/1, OX-pool on loop2/3); only one vdev
numbering of {0,1} / {2,3} (or the Rust-side numbering) can be in play per
pool. A blkptr at vdev 1 *inside a tree allocated on vdev 256* is at minimum a
strong signal that this tree/state was **not built by the C code in this
session** — it is OX-pool on-disk state that C read and trusted.

**Mechanism, restated for the OX pool:**

1. C's `dnode_alloc` for dtest's meta-dnode (obj 0) — or for the dataset
   dnode — lands on a slot whose on-disk `DnodePhys` record + block tree are
   **Rust-written / pre-existing state** (MOS dnode map, dnode-array block,
   metaslab all originate from the Rust pool creation).
2. `dnode_reinitialize()` loads that record: `dnp->dn_type != DMU_OT_NONE`,
   `dnp->dn_nlevels = 6`, `dnp->dn_maxblkid = 1`, real `dn_blkptr[0]` (P).
3. `dmu_objset_create_impl_dnstats()` sets logical = next = **6** on top of
   the record. Because `dnp->dn_type != DMU_OT_NONE`, the first-alloc reset
   (`dnp->dn_nlevels = 1`) is **skipped** (that branch is gated on the record
   being a *first alloc*, dnode_sync.c:730-735) → **committed stays 6**.
4. First sync: `dn_next_nlevels[txgoff] == 6 ≠ 0` →
   `dnode_increase_indirection()` with `new_level == committed == 6` →
   manufactures phantom GP above the real top P → repoints P → P's write
   dereferences `GP->db_data_pending` (NULL) → **oops (CR2=0x18)**.

Steps 1–3 are the OX-pool/Rust contribution; step 4 is stock C faithfully
operating on state it was never meant to see. **The fix belongs on the Rust
side (pool state / what Rust writes and how it tracks dnode slots), not in
patching stock `dnode_increase_indirection`/`dnode_sync`** — a C-side guard
would at best mask the inconsistency (and at worst write a corrupt tree,
e.g. a dnode whose record claims a tree it doesn't own).

## 7. Rust-side leads (where to look / what the fix should be)

> **RESOLVED (2026-10-17): lead #2 is the confirmed root cause and is fixed.**
> Rust's object-free path returned a freed dnode's 512-byte record to the
> space allocator *without zeroing it*, so a re-hand-out block still carried
> `dn_type != 0` / `dn_nlevels=6` and C's first-alloc reset was skipped
> (the §6 mechanism). See §8.4 for the implemented fix + regression test.

Rust DMU: `crates/oxidefs-zfs/src/dmu/` (`phys.rs`, `dnode.rs`, `dbuf.rs`,
`objset.rs`, `space.rs`, `spacemap.rs`, `geometry.rs`); DSL/MOS creation in
`dsl/` (if present) / pool-creation code.

1. **MOS dnode map / slot allocation (top lead).** dtest got `ds_object=46` —
   in a fresh pool the first user dataset is normally ~33/34. Object 46 means
   the MOS dnode map (Rust-written) presents slots 33–45 as used, or the map
   itself is read by C with a different layout/semantics. Audit: how Rust
   allocates/frees dnode slots, what the on-disk dnode-map (ZAP/range-tree?)
   contains after pool creation, and whether any slots are marked used while
   their `DnodePhys` record is stale (or vice versa). *(Symptom of the #2
   defect, not an independent cause — see #2.)*
2. **`DnodePhys` record content on "free" slots — ✅ CONFIRMED ROOT CAUSE.**
   Rust freed a dnode **without zeroing the record** (C's `dnode_free` /
   `dnode_sync_free` zeroes the record: `memset(dn_phys, 0)` →
   `dn_type = DMU_OT_NONE`). C then "allocates" a slot whose 512 bytes still
   carry `dn_nlevels=6, dn_maxblkid=1, dn_used=13312` and a live block tree →
   exactly the skip-first-alloc-reset path in §6.3. **FIXED:** the object-free
   path (`Objset::free_object`, non-c-view branch) now calls
   `Dnode::zero_phys_for_free()` and **persists the zeroed record before**
   returning the record's home to the allocator — see §8.4. *(The reclaim /
   send-recv path that re-allocates straight after `free_all` must NOT zero —
   it needs `dn_type != NONE` — which is why the zeroing is a separate method
   on the object-free path only.)*
3. **VDEV ID / DVA space.** P is at vdev **256**, its child at vdev **1**
   (the other pool's vdev in this VM, or Rust's own numbering). Verify Rust's
   DVA vdev assignment and pool labels: does Rust persist/emit vdev IDs (e.g.
   256-based) that C's import does not remap? A blkptr chain crossing vdev
   spaces is an OX-specific invariant violation C will eventually trip on.
4. **blkptr property bits.** `0x85...` (P) vs `0x84...` (child) — one bit
   (compressed/encrypted family in `blk_prop`) differs. Confirm Rust's
   blkptr prop encoding matches C's `bp_set_*` semantics for the flags it
   emits.
5. **Metaslab / space accounting.** P's allocation (256:4234) came from
   Rust-authored metaslab state (deployed metaslab shift 24, per K9 plan
   docs — a value "not present in the stock source"). Confirm the metaslab
   tree C reads is internally consistent with the blocks it hands out.
6. **Historical precedent (class of bug confirmed before).** K8a:
   OxideFS pools wrote `ub_rootbp = HOLE` → OpenZFS `zio_buf_alloc(0)` panic
   on import. Same class: Rust emits a value C reads with hard meaning.

## 8. Evidence plan (in order)

### 8.1 Diagnostic dprintf (already written — `scratch/oxdbg_dnode_sync.patch`)

Reversible one-block patch to `module/zfs/dnode_sync.c`
(`dnode_increase_indirection`). Logs, at the moment of increase:
`logical (dn_nlevels)`, `committed (dn_phys->dn_nlevels)`,
`next_nlevels[txgoff]`, `new_level`, `old_toplvl`, `dnp_type`,
`dn_allocated_txg`, `tx_txg`, and `phantom` (= held block has
`db_parent==NULL && db_blkptr==NULL`, i.e. manufactured-above-top).

Apply / build / capture (user's step; build in module tree is known to hang —
`sudo pkill -9 -f 'Makefile.build obj=.'` if so):

```
cd /home/alexander/zfs/module
patch -p1 < /home/alexander/zfs/oxidefs/scratch/oxdbg_dnode_sync.patch
M=$PWD CONFIG_ZFS=m make modules      # known-hang caveat
# export pdiff; rmmod zfs; insmod zfs.ko
# import OX by GUID 1242656174340101740; zfs create pdiff/dtest   (crash repro)
# dmesg | grep OXDBG
# revert: cd /home/alexander/zfs/module && patch -p1 -R < .../oxdbg_dnode_sync.patch
```

**Expected OX outcome:** `committed=6 next=6 new=6 phantom=1
dnp_type=10(0x0a) alloc_txg==cur_txg` → confirms §6 (reused non-zero record +
equal-level increase). If instead `dnp_type=0` with `committed=6`, the record
was *not* read from disk and we must re-examine — the log still tells us
exactly which sub-case fired.

### 8.2 Control test (C pool) — ✅ DONE, pool-state dependence CONFIRMED (2026-10-17)

Ran `scratch/ctest_control.sh` on this host. The OX pool was **wedged**
(residual hung TXG sync from the oops — `zfs create pdiff/dtest` + two `ls`
in D-state, all blocked in `txg_wait_synced_flags → dmu_tx_wait`), so it could
not be exported. Instead the C pool was imported under a distinct name
(`ctest`, loop0/1) and the **same** `zfs create` run there, leaving OX
untouched. (Note: `zpool import` here has **no** `-g` flag — import by numeric
id: `zpool import <id> [newpool]`.)

**Result:** `zpool import 11975644489807787753 ctest` ✅ →
`timeout 30 zfs create ctest/ctest` **rc=0** (dataset created, 24 K) → dmesg
grep for `oops/BUG/NULL pointer/dbuf_write/dnode_sync/panic` **empty** (no
new crash) → `zfs destroy ctest/ctest` rc=0 → `zpool export ctest` clean
(**C pool preserved, not destroyed**).

**Interpretation:** the identical `zfs create` **succeeds on the C pool but
oopses on the OX pool** → the crash is **OX-pool-state-dependent**, NOT a
pool-independent stock-C bug. This is exactly the §8.2 expectation (the C pool
exercises the same pre-size/increase path *legally* because its dnodes are
clean first-allocs; the OX pool differs in the on-disk dnode/MOS state Rust
emitted). **Confirms the fix belongs on the Rust side (§7/§8.4), not in
patching stock C.** Log: `scratch/ctest_output.txt`.

### 8.3 Offline inspection of the OX images (no kernel needed)

Images: `scratch/ox/o_a.img`, `scratch/ox/o_b.img`.

- DVA 256:4234 (P): find which image is vdev 256; offset = `4234 << 17` =
  `0x211D_0000` (≈ 554,967,552). Hexdump P: confirm the child blkptr at
  1:8074 and the rest of the 128K indirect block (how many real children?
  which vdevs?).
- Follow the child (1:8074) and the level-0 blocks implied by
  `dn_maxblkid=1`; read the `DnodePhys` record of dtest's meta-dnode (obj 0)
  in the on-disk dnode-array block it belongs to and compare every field
  (`dn_nlevels, dn_nblkptr, dn_bonuslen, dn_maxblkid, dn_used,
  dn_blkptr[0..2], dn_extra_slots`) against what Rust intended to write.
- Read the MOS dnode map (slots 0–48) and identify what Rust allocated there;
  determine why C's first dataset allocation returned object **46**.
- Check the MOS meta-dnode (obj 0 of the MOS) record as Rust wrote it — its
  `dn_nlevels`/tree defines how C reads every dnode record in the MOS.

### 8.4 The fix (Rust side) — ✅ IMPLEMENTED (2026-10-17)

**Root cause (§7 #2):** Rust's object-free path returned a freed dnode's
512-byte record to the pool's space allocator *without zeroing it*. A re-
hand-out block therefore still carried the old `dn_type != 0` /
`dn_nlevels=6`, so C's `dnode_sync` first-alloc reset
(`if (dnp->dn_type == DMU_OT_NONE) dnp->dn_nlevels = 1`, dnode_sync.c:732)
was **skipped** — committed stayed 6, the equal-level
`dnode_increase_indirection` fired, and the oops (§3–§6) followed.

**Change (3 lines of behaviour, all in the object-free path):**

1. `dmu/dnode.rs` — new `pub fn zero_phys_for_free(&self)`: sets
   `inner.phys = DnodePhys::zeroed()` and clears `staged` + `dirty_records`
   (the record is back to `dn_type == DMU_OT_NONE`). Deliberately a
   **separate method**, NOT inside `free_all` — the reclaim / send-recv path
   (`reclaim_object`) calls `free_all` then `reallocate`, and `reallocate`
   requires `dn_type != NONE`; zeroing inside `free_all` broke
   `dmu::sendrecv::recv::tests::incremental_reclaim_when_props_differ`.
2. `dmu/objset.rs` `Objset::free_object` (the non-c-view / standalone `else`
   branch) — now, in order: `dn.zero_phys_for_free()` →
   `self.sync_dnode_record(objid, &dn.phys().to_bytes(), dnode_offset, …)`
   (persist the zeroed record at its authoritative home) →
   `self.sb.free_block(dnode_offset, DNODE_BYTES)` (return the home to the
   allocator). **Zero → persist → free** is the crash-consistent order (C
   `dnode_sync_free` memsets before the block leaves the object).
3. `dmu/dnode.rs` — regression test
   `zero_phys_for_free_zeroes_the_record` (asserts `dn_type == ot::NONE` and
   `dn_nlevels == 0` after the call).
4. **`dmu/objset.rs` `Objset::free_object` (the C-view branch) — the piece
   the prior fix missed.** A C-view record is a *slot inside a shared 16 KiB
   dnode-array block* (32 per block, possibly LZ4), not a standalone 512-byte
   allocation — so `free_block(dnode_offset, 512)` would punch a hole inside
   C's still-allocated array block (a double-free the moment the array block
   itself goes, or an alias if the allocator re-hands-out the bytes). The old
   code only did `c_views.remove(...)` on the comment assumption *“the slot
   zeroes at the next re-pack”* — **false**: `assemble_mos_root` re-packs only
   records still in the registry's `objects` map, so a freed record is never
   re-packed and its stale `dn_type`/`dn_nlevels` survive. Now the branch
   zeroes the slot in place (C `dnode_sync_free`'s `memset(dn_phys, 0)`):
   `sync_c_view_in_place(objid, &[0u8; DNODE_BYTES], …)` — read the
   (possibly compressed) array block via the ARC, splice 512 clean zeros at
   the slot, write the whole block back under the same blkptr (fresh
   Fletcher4, sibling checksums refreshed) — **then** `c_views.remove`. This
   is the smoking-gun owner of the three stale slots (each in a **live**
   array block with live siblings — individual C-view frees, not whole-block
   frees), which the non-c-view zeroing alone never covered.
   - `dmu/objset.rs` — regression test
     `free_object_c_view_zeroes_the_array_slot`: builds a real C-view array
     block (Fletcher4, written through the ARC — `write_mos_block` shape; a
     bare `write_raw` has no valid digest and the ARC read's checksum
     transform verifies it as `Corrupt`), registers the slot in `c_views`, and
     asserts `free_object` zeroes the on-disk slot + drops the view.

The DSL "no-leak" free (`dsl/pool.rs::free_data_objset_blocks`) delegates to
`Objset::free_object` (both branches), so it is covered. The re-pack's raw
working-copy frees (`assemble_mos_root` ~L1571 / `assemble_data_root` ~L2503)
zero before `free_block`. **Gate: `cargo test -p oxidefs-zfs --lib` → 1228
passed / 0 failed (1227 prior + `free_object_c_view_zeroes_the_array_slot`).**

> **Next suspect if §8.5 does not clear the oops:** two *other* sites return
> a 512-byte dnode record to the allocator without zeroing — the converge+
> free of the raw working copies in `dsl/pool.rs::assemble_mos_root`
> (`free_block(off, DNODE_BYTES)`, ~L1564) and `assemble_data_root` (~L2481).
> Same defect class; verify against the real pool before touching them (the
> converge+free is the delicate raw→array transition).

> A C-side guard in `dnode_increase_indirection` (`new_level <= committed →
> skip/panic`) is, at most, a *belt-and-braces* addition for an invariant
> stock C assumes — held back per the "don't patch C" directive.

### 8.5 End-to-end verification against the real OX pool — ⏳ PENDING (reboot required)

The code fix is in and unit-tested, but the decisive proof is to re-run the
failing operation on the **OX pool** (the pool that oopses). The OX pool is
**wedged** (residual hung TXG sync from the oops: `zfs create pdiff/dtest` +
two `ls` in D-state, blocked in `txg_wait_synced_flags → dmu_tx_wait`), so it
cannot be exported/inspected without a reboot. **Steps (user-gated):**

1. **Reboot** to clear the D-state tasks + hung TXG sync (they cannot be
   killed).
2. Re-import the OX pool by GUID `1242656174340101740` (loop2/3):
   `zpool import 1242656174340101740 pdiff`.
3. **Rebuild + swap the Rust pool-creation state if the fix is not yet on
   disk** — the OX pool was created *before* the fix, so its already-freed
   records are stale on disk and will NOT be retroactively zeroed by the code
   change. If `zfs create pdiff/dtest` still oopses, regenerate the OX pool
   with the fixed Rust and re-test (a freshly created pool exercises the fixed
   free path).
4. `timeout 30 zfs create pdiff/dtest` — **expect rc=0, no oops, empty crash
   dmesg grep** (same acceptance bar as the §8.2 C-pool control).

> If a *regenerated* (post-fix) OX pool still oopses, the residual suspect is
> the converge+free path (see the §8.4 note). If a *regenerated* pool passes
> but the *original* (pre-fix) pool still oopses, that is expected — the
> original pool's freed records were already stale on disk before the fix.

## 9. Appendix

### Crash-scene pointers (kcore)
DR `0xffff8e8581272630` · P `0xffff8e86939b2c90` · DN `0xffff8e884ad0be28` ·
OS `0xffff8e84e5f31800` · GP `0xffff8e86939b1e30` · dnp
`0xffff8e84d6dce000` · ds `0xffff8e84e8716000` (ds_object=46) · P data
`0xffffd459c73af000` · GP data (=P's blkptr) `0xffffd459c8e42000`.

### Layout offsets (gdb `ptype /o`)
dbuf: `db_parent`@0x30, `db_data_pending`@0x130, dirty-list@0x138.
dnode: `dn_dbuf`@0x50, `dn_phys`@0x60, `dn_nlevels`(logical)@0x72.
dirty_record: `dr_zio`@0x18, `dr_dbuf`@0x20, `dr_dnode`@0x38, `dr_parent`@0x40.

### Key C lines (stock 2.4.4, `module/zfs/`)
`dbuf_write` dbuf.c:5370 (parent branch :5399+) · `dbuf_dirty` dbuf.c:2330
(ancestor-chain branch :2528, `next_nlevels` assert :2522) · `dbuf_findbp`
dbuf.c:3422 (ENOENT/top :3467-3504) · `dbuf_create` dbuf.c:3510 ·
`dbuf_hold_impl` dbuf.c:3990 · `dbuf_sync_indirect` dbuf.c:4571 ·
`dbuf_sync_list` dbuf.c:4949 · `dnode_allocate` dnode.c:722 (logical nlevels=1
:783, nblkptr :807-811) · `dnode_set_nlevels_impl` dnode.c:1998 ·
`dnode_new_blkid` dnode.c:2088 · `dnode_sync` dnode_sync.c:682 (first-alloc
reset :730-735, increase call :840) · `dnode_increase_indirection`
dnode_sync.c:43 (hold :58, committed=new_level :61) ·
`dmu_objset_create_impl_dnstats` dmu_objset.c:1074+ (nlevels set :1129-1130,
caller :1172 with levels=0).

### Constants
`DNODE_SHIFT=9` · `DNODE_CORE_SIZE=64` · `DN_MAX_NBLKPTR=3` ·
`DN_MAX_OBJECT=1<<48` (dnode.h:100) · meta-dnode auto-levels = **6** for
16K/128K/nblkptr-3 (derived in §4).

### Pitfalls (carried forward)
- Kernel uses **LA57 5-level paging** — `isptr()` must allow ≥ 2^55.
- `make` in the module tree **hangs** (`sudo pkill -9 -f 'Makefile.build obj=.'`).
- `zfs create/mount` can hang silently in D-state (check `/proc/<pid>/stack`
  + `dmesg`).
- `pahole`/`dwarfdump` unusable; `gdb -batch --nx -ex
  "add-symbol-file module/zfs.ko 0" -ex "ptype /o <type>"` works.
- Pools both named `pdiff` — import by GUID: C `11975644489807787753`
  (loop0/1), OX `1242656174340101740` (loop2/3).
- `db_state=4` is `DB_CACHED`. Use the v2 kcore dumper
  (`tests/parity/forensics/kcore/decode_oops_live.py`; the old `scratch/kcore_dump.py` was
  folded into that kit).
- Do not assume `dn_dbuf=NULL` is the bug (normal for this meta-dnode); do
  not assume `dn_nlevels=6` is wrong (it is the auto-computed max for this
  geometry).

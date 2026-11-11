# OxideFS `dbuf_write` oops — corrected smoking gun (verified against disk)

Date: 2026-10-17
Pool: OX `1242656174340101740` (`scratch/ox/o_a.img`, 64 MB, loop2/3 — disposable)
Crash: NULL deref `CR2=0x18` in `dbuf_write+0xe5 [zfs]`, `ds_object=46` (dtest)
Directive: fix on the **Rust side / on-disk state Rust emits** — not by patching stock C.

## 0. CORRECTION (2026-10-17) — "Klaras fork" is a misunderstanding for this oops

The C module running on this VM is **official OpenZFS 2.4.4**. The files on the
oops path — `module/zfs/{dbuf.c, dnode_sync.c, dmu_objset.c, dnode.c}` and
`include/sys/{dnode.h, dbuf.h}` — are **byte-identical** to the official 2.4.4 tree
(`diff -q` clean against `/home/alexander/zfs/zfs-zfs-2.4.4/`, which itself matches
upstream `openzfs/zfs@zfs-2.4.4`). Verified 2026-10-17.

The Klaras tree (`/home/alexander/zfs`) differs from official 2.4.4 in **exactly
three** source files, and **all three are diagnostic logging only** (no behavioural
change on the DMU/dnode/dbuf path):

| File | Change | On the oops path? |
|---|---|---|
| `module/zfs/vdev.c` | `zfs_dbgmsg()` on the `vdev_alloc` failure paths | **No** |
| `module/zfs/metaslab.c` | `metaslab_load_apply_remove()` — *loud* (logged) metaslab-load reconciliation instead of a silent skip | **No** |
| `module/zfs/range_tree.c` | the range-tree helper(s) the above use | **No** |

**Conclusion:** this oops is **stock OpenZFS 2.4.4 faithfully operating on OX-pool
state it does not expect** — *not* a "Klaras fork bug." "Klaras" is only a working
name for this host's deployed C ZFS. The earlier framing that attributed the crash
to a fork modification is retracted.

Sections 3–5 below are the **source-verified crash chain** (they replace the earlier
"Rust emitted an unwritten L5" narrative, which is **retracted as the primary cause**
— the all-zero L5 targets are consistent with crash/retry cycles, not the root
cause). Authoritative detail + kcore scene: `NOTES_oxidefs_p07x.md` (this directory).

---

## 1. C ground truth (verified against `include/sys/spa.h`, `dmu.h`, `dmu_objset.h`)

**`blkptr_t` = 128 bytes** (`spa.h` `struct blkptr`):

| field | offset |
|---|---|
| `blk_dva[0].w0/.w1` | 0 / 8 |
| `blk_dva[1].w0/.w1` | 16 / 24 |
| `blk_dva[2].w0/.w1` | 32 / 40 |
| **`blk_prop`** | **48** |
| `blk_prop2` | 56 |
| `blk_pad` | 64 |
| `blk_birth_word[0]` | 72 |
| `blk_birth_word[1]` | 80 |
| `blk_fill` | 88 |
| `blk_cksum` | 96..128 |

**DVA** (`dva[0]`, `SPA_VDEVBITS=24`):
- `vdev   = (w0 >> 32) & 0xFFFFFF`
- `asize  = (w0 & 0xFFFFFF) << 9`
- `offset = (w1 & 0x7FFFFFFFFFFFFFFF) << 9`
- `gang   = (w1 >> 63) & 1`

**`blk_prop` bits** (`BP_GET_*`): lsize[0:16), psize[16:32), compress[32:39) (7b),
embedded(39), cksum[40:48), **type[48:56)**, **level[56:61)**, crypt(61), dedup(62), byteorder(63).

**DMU_OT**: 10 = `DMU_OT_DNODE`, 11 = `DMU_OT_OBJSET`, 16 = `DMU_OT_DSL_DATASET` (dmu.h:173+).

**`os_meta_dnode`** is at **offset 0** of `objset_phys_t` (`dmu_objset.h:81`) — the first field.

### Tooling bug fixed (this session)
`oxscan_smoking_gun.py` read `blk_prop` at offset **32** (== `blk_dva[2].w0`) and used
`vdev=w0>>24` / 31-bit offset mask. Corrected to offset **48** and `vdev=w0>>32` / 63-bit mask.
**All prior "prop=0 / uninitialized" conclusions were artifacts of the offset-32 read and are void.**

---

## 2. The stale records (verified, corrected decode)

Four **`dn_type=10` (DMU_OT_DNODE) meta-dnode** records — byte-identical signature to the
golden C-created ZPL meta-dnode (`zpl_fixture.rs`): `dn_nlevels=6`, `dn_nblkptr=3`
(bp0 valid, **bp1/bp2 hole slots**), `dn_indblkshift=17` (128K interior), `dn_datablkszsec=32`
(16K data), `dn_maxblkid=1`.

| record @ | bp0 target | target non-zero bytes | bp1/bp2 | used |
|---|---|---|---|---|
| `0x418a00` | `0xaa400`  | **0 / 131072** (all zero) | holes | `0x3400` |
| `0x4cf400` | `0x160400` | **0 / 131072** (all zero) | holes | `0x3400` |
| `0x580400` | `0x211400` | **0 / 131072** (all zero) | holes | `0x3400` |
| `0x655400` | `0x2e6a00` | **0 / 131072** (all zero) | holes | `0x429db0` |

Corrected `blkptr[0]` decode (identical on all four):
```
vdev=0  off=<target>  asize=131072 (128K)  level=5  lsize=psize=130560
comp=2  cksum=7 (skein512)  type=10 (DNODE)  birth=0/1 or 0/4  fill=6 or 7
prop=0x850a070200ff00ff
```

The crashing `DN` in the kcore dump has **exactly this signature** (`dn_nlevels=6, dn_nblkptr=3,
dn_maxblkid=1, dn_used=0x3400`, `dn_blkptr[0..2]` zero in-memory) — `DN` is one of these records.
`P` (the level-5 block C faults on) = `0x211400`, **all zero on disk**.

---

## 3. Root cause — source-verified crash chain (stock OpenZFS 2.4.4)

All anchors below are verified against the official 2.4.4 tree
(`/home/alexander/zfs/zfs-zfs-2.4.4/module/zfs/`, `include/sys/`), which is
byte-identical to the deployed tree on every oops-path file.

**1. Trigger — pre-size the new dataset's meta-dnode.**
`dmu_objset_create()` → `dmu_objset_create_impl_dnstats()` (`dmu_objset.c:1074`,
called with `levels=0` at `:1172`). For every new dataset it pre-sizes the
meta-dnode (`dmu_objset.c:1129-1130`):

```c
mdn->dn_next_nlevels[tx->tx_txg & TXG_MASK] = mdn->dn_nlevels = levels;  /* = 6 */
```

`levels` is auto-computed (`:1116-1127`) to 6 for this geometry
(nblkptr=3, datablkshift=14, indblkshift=17 → epbs=10, `DN_MAX_OBJECT=1<<48`).
The per-txg `dn_next_nlevels[TXG_SIZE]` array is **stock**
(`include/sys/dnode.h:316`).

**2. Sync — a bare truthiness guard fires the increase.**
`dnode_sync()` (`dnode_sync.c`), the first-alloc reset at `:730-735`:

```c
if (dn->dn_allocated_txg == tx->tx_txg) {
    if (dnp->dn_type == DMU_OT_NONE) {   /* first alloc, not realloc */
        dnp->dn_nlevels = 1;             /* committed starts at 1 */
        dnp->dn_nblkptr = dn->dn_nblkptr;
    }
    ...
}
```

then the guard at `:840-842`:

```c
if (dn->dn_next_nlevels[txgoff]) {              /* any non-zero — NOT a > committed check */
    dnode_increase_indirection(dn, tx);
    dn->dn_next_nlevels[txgoff] = 0;
}
```

A genuine `1 → 6` growth is legal. But when the committed record is **already 6**
(the OX case), `next == committed == 6` and the guard still fires — a **no-op
level change** that the function is not built to handle.

**3. The defect — `dnode_increase_indirection()` manufactures an undirty phantom top.**
`dnode_sync.c:43`:

```c
int old_toplvl = dn->dn_phys->dn_nlevels - 1;        /* committed-1 = 5 */
int new_level  = dn->dn_next_nlevels[txgoff];        /* 6 */
...
db = dbuf_hold_level(dn, dn->dn_phys->dn_nlevels, 0, FTAG);  /* hold level == committed (6) */
ASSERT(db != NULL);
dn->dn_phys->dn_nlevels = new_level;
... children[i] = dbuf_find(os, obj, old_toplvl, i);   /* the real top-level blocks (P) */
... memcpy(db->db_data, dn->dn_phys->dn_blkptr, ...);  /* move dnode's blkptrs into db */
... child->db_parent = db; child->db_blkptr = db->db_data + i;   /* repoint real top P -> GP */
... memset(dn->dn_phys->dn_blkptr, 0, ...);
```

`dbuf_hold_level(dn, 6, 0)` on a dnode whose committed `dn_nlevels` is **already 6**:
`dbuf_findbp` returns ENOENT (`level >= nlevels`, `dbuf.c:3443`), so
`dbuf_hold_impl(fail_sparse=FALSE)` falls through to
`dbuf_create(dn, 6, 0, parent=NULL, blkptr=NULL)` (`dbuf.c:3510`) → a dbuf with
`db_parent=NULL, db_blkptr=NULL, db_dirtycnt=0` — **the phantom GP**. The function
then repoints the real top P onto GP and zeroes `dn_blkptr[]`, but **never calls
`dbuf_dirty(db, tx)`** — there is no `dbuf_dirty` anywhere in `dnode_sync.c`. So GP
is never allocated and never dirtied.

> The healthy growth path (fresh dnode, committed=1) works because by sync time the
> block at the new-top level **already exists and is dirty** (open-context
> `dbuf_dirty()` / `dnode_set_nlevels_impl()` create + pre-dirty the ancestor
> chain). The OX case breaks that precondition by starting already at the target
> level.

**4. The crash — `dbuf_write()` dereferences the phantom's NULL `db_data_pending`.**
`dnode_sync.c:883` → `dbuf_sync_list()` (`dbuf.c:4949`) →
`dbuf_sync_indirect()` (`dbuf.c:4571`) → `dbuf_write()` (`dbuf.c:5370`):

```c
dmu_buf_impl_t *parent = db->db_parent;              /* = GP (repointed), non-NULL */
...
if (parent != dn->dn_dbuf) {                          /* GP != NULL (meta-dnode dn_dbuf==NULL) */
    ASSERT(parent && parent->db_data_pending);        /* compiled out in this build */
    pio = parent->db_data_pending->dr_zio;            /* GP->db_data_pending == NULL */
} else {
    pio = dn->dn_zio;
}
```

`GP->db_data_pending` is NULL (GP was never dirtied) → dereferencing `->dr_zio`
faults. `dr_zio` sits at **offset 0x18** of `dbuf_dirty_record_t`
(`include/sys/dbuf.h:109`: `list_node_t`=16 B @0x00, `dr_txg` 8 B @0x10, `dr_zio`
@0x18) → **`CR2 = 0x18`**, matching the oops (`mov r14,[rax+0x18]`, RAX=0).

**Chain, one line:** pre-size sets `next=6` → truthiness guard fires the increase
even at `next==committed==6` → `dnode_increase_indirection` manufactures an
undirty, unallocated level-6 top (GP) and repoints the real top P onto it →
P's `dbuf_write` takes the parent branch and derefs `GP->db_data_pending` (NULL)
at `dr_zio` (offset 0x18) → oops.

> `nlevels=6` itself is *not* the bug — it is the correct pre-sized shape for this
> geometry. The bug is that the increase runs **at or below** the committed level
> (a no-op level change) on a dnode whose committed record already owns a real
> multi-level tree, manufacturing an undirty phantom top.

---

## 4. The OX contribution — pool state C does not expect

The crashing dnode's committed record is **not what a fresh C allocation produces
in one transaction** (kcore scene, `NOTES_oxidefs_p07x.md` §2/§6):
`dn_nlevels=6, dn_maxblkid=1, dn_used=13312`, a real **level-5 block P** at
vdev **256**:4234 whose data holds a real child blkptr at vdev **1**:8074.
A block at vdev 256 with a child at vdev 1 is a strong signal this tree was
**not built by the C code in this session** — it is OX-pool on-disk state (Rust
origin) that C read and trusted, so the first-alloc reset (`dnp->dn_nlevels = 1`)
was skipped and committed stayed 6.

Rust emission path (for the fix, `crates/oxidefs-zfs/src/`):
`dsl/pool.rs::assemble_mos_root` (L1437), `write_data_objset_root_at` (L1794),
`zpl_block` (L1887), `write_mos_block` (L2750), `zpl_patch_bp` (L5648);
`dmu/{dnode.rs, phys.rs}` (slot allocation / free + `DnodePhys` zeroing).

> The four stale all-zero L5 targets (§2) are **consistent with crash/retry
> cycles** (C's meta-dnode write crashed before the L5 landed) and are
> **not** the root cause. The root cause is the equal-level increase in stock C,
> reached because of the OX pool state.

---

## 5. CONTROL TEST RESULT — pool-state dependence CONFIRMED (2026-10-17)

Ran `scratch/ctest_control.sh` on this host (kernel taint 12417, module
`v2.4.4-1`). The OX pool was **wedged** (residual hung TXG sync from the oops:
`zfs create pdiff/dtest` + two `ls` in D-state, all blocked in
`txg_wait_synced_flags → dmu_tx_wait`), so it could not be exported. The C pool
was instead imported under a distinct name (`ctest`, loop0/1) and the **same**
`zfs create` run there, leaving the OX pool untouched.

| Step | Result |
|---|---|
| `zpool import 11975644489807787753 ctest` | ✅ imported ONLINE (mirror loop0/1) |
| `timeout 30 zfs create ctest/ctest` | ✅ **rc=0** — dataset created (24 K) |
| dmesg grep `oops\|BUG\|NULL pointer\|dbuf_write\|dnode_sync\|panic` | **empty** — no new crash |
| `zfs destroy ctest/ctest` | ✅ rc=0 |
| `zpool export ctest` (NOT destroy) | ✅ exported cleanly — **C pool preserved** |

**Interpretation:** the identical `zfs create` **succeeds on the C pool but
oopses on the OX pool**. The crash is therefore **OX-pool-state-dependent** —
not a pool-independent stock-OpenZFS-2.4.4 bug. This confirms the §3/§4
mechanism: stock C faithfully operating on OX-pool state it does not expect.

> **Note on the "C pool" baseline:** the C pool (GUID 11975644489807787753,
> `scratch/c/freeze/c_{a,b}.img`) is a C-created pool. Its `zfs create` works
> because the dnode(s) it allocates for the new dataset are clean first-allocs
> (committed starts at 1 → a genuine 1→6 growth, the healthy path in §3 note).
> The OX pool differs in the on-disk dnode/MOS state Rust emitted (§4).

**Conclusion (settles the directive question):** the fix belongs on the **Rust
side / the on-disk pool state Rust emits** — not by patching stock C. Proceed
with the Rust-side fix leads below.

---

## 6. FIX (Rust side) — ✅ IMPLEMENTED (2026-10-17), E2E PENDING (reboot)

**Confirmed root cause = §7 lead #2** (`NOTES_oxidefs_p07x.md`): Rust's
object-free path returned a freed dnode's 512-byte record to the space
allocator **without zeroing it** — a re-hand-out block still carried
`dn_type != 0` / `dn_nlevels=6`, so C's first-alloc reset
(`dnode_sync.c:732`) was skipped → equal-level `dnode_increase_indirection`
oops. The other leads (dnode-map/slot allocation → object 46; vdev-ID/DVA;
blkptr prop bits) are **symptoms of the stale-record defect**, not independent
causes.

**Change (2 pieces, both in the object-free path):**
1. `dmu/dnode.rs::Dnode::zero_phys_for_free` (new) + `dmu/objset.rs`
   `Objset::free_object` **non-c-view branch** now calls it and **persists
   the zeroed record before** `sb.free_block(dnode_offset, DNODE_BYTES)`
   (zero → persist → free, matching C `dnode_sync_free`). Deliberately NOT
   in `free_all` (the reclaim / send-recv path re-allocates and needs
   `dn_type != NONE`).
2. **`Objset::free_object` C-view branch — the piece the prior fix missed and
   the smoking-gun owner of the 3 stale slots.** A C-view record is a *slot
   inside a shared 16 KiB dnode-array block*, not a standalone allocation: the
   old code only `c_views.remove`'d on the (false) assumption *“the slot
   zeroes at the next re-pack”* — but `assemble_mos_root` re-packs only records
   still in the registry, so a freed slot keeps its stale `dn_type`/`dn_nlevels`.
   Now it zeroes the slot in place
   (`sync_c_view_in_place(objid, &[0u8; DNODE_BYTES], …)` — ARC read → splice
   512 zeros → write back under the same blkptr, sibling checksums refreshed)
   **then** `c_views.remove`. Regression tests: `zero_phys_for_free_zeroes_the_
   record` + `free_object_c_view_zeroes_the_array_slot` (the latter drives the
   real C-view path through a Fletcher4 array block written via the ARC — a
   bare `write_raw` has no valid digest, so the ARC read's checksum transform
   verifies it as `Corrupt`). **Gate: `cargo test -p oxidefs-zfs --lib` → 1228
   passed / 0 failed (1227 prior + the new C-view test).**

**Still to do:**
1. **E2E verification (decisive gate, user-gated — reboot required).**
   Reboot to clear the wedged OX pool's D-state tasks / hung TXG sync →
   re-import OX `1242656174340101740` → `timeout 30 zfs create pdiff/dtest`
   → expect rc=0 + empty crash dmesg. **Note:** the OX pool was created
   *before* the fix, so its already-freed records are stale on disk and are
   NOT retroactively zeroed — if it still oopses, regenerate the OX pool with
   the fixed Rust and re-test (see `NOTES_oxidefs_p07x.md` §8.5).
2. **Residual suspects (ruled out for *this* crash — the 3 stale slots are in
   *live* array blocks with live siblings, not freed whole blocks):** the two
   *whole-block* frees — `assemble_mos_root`'s excess tail
   (`free_block(off, DNODE_ARRAY_BLK)`, ~L1543) and `free_data_objset_blocks`'
   level-0 array blocks (~L3666) — return a 16 KiB block to the allocator
   without zeroing its slots. The re-pack's raw *working-copy* frees
   (`~L1571` / `~L2503`) already zero before `free_block`, so they are **not**
   a suspect. If a post-fix pool still oopses, re-scan for stale slots in
   *freed* blocks (not just live ones) and consider zeroing those whole-block
   frees.
3. (User-gated, for confirmation) OXDBG diagnostic: apply
   `oxdbg_dnode_sync.patch`, rebuild, swap, OX repro — expect
   `committed=6 next=6 new=6 phantom=1 dnp_type=10`.

## Artifacts
> 2026-10-23 scratch cleanup: the one-shot scripts / dmesg copies below
> (`oxscan_smoking_gun.py`, `kcore_dump_out.txt`, `oops_dbuf_write.txt`,
> `RUNBOOK_p07x.md`) were removed; the oops text survives as
> `tests/parity/forensics/kcore/oops_20261019_o1ds.txt` and the kcore scene
> as `crash_*.bin` + `dmesg_crash_20261020.txt` in the same kit.

- Scan (fixed): the one-shot `oxscan_smoking_gun.py` was removed in the 2026-10-23 cleanup; its capability (blkptr / blk_prop decode) now lives in `tests/parity/forensics/decode_mos.py` (single leg) and `mosdump.py` (multi-leg).
- Crash: `tests/parity/forensics/kcore/` — `oops_20261019_o1ds.txt`, `dmesg_crash_20261020.txt`, `crash_*.bin`, `dbuf_write_disasm.txt`.
- Notes/runbook: `tests/parity/ops/NOTES_oxidefs_p07x.md` (authoritative; §7/§8.4/§8.5) — the runbook was folded into the ops notes.
- C tree: `/home/alexander/zfs` (OpenZFS 2.4.4). Rust: `crates/oxidefs-zfs/src/`.

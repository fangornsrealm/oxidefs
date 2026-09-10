# Layer 5 — ZAP: the on-disk dictionary (micro-zap, fat-zap, leaves)

> One of the 9 layer plans in the ZFS-compatible engine (`PLAN_LAYERS.md`).
> **Build order:** 5 of 9. **Depends on:** DMU (Layer 4 — dnode/dbuf/objset; ZAP
> stores everything as DMU blocks of an objset). **Depended on by:** `sa`
> (Layer 4's overflow table — build it immediately after), DSL (Layer 7 — the MOS
> name→dsobj map, dir child maps, props, snapnames, userref links), SPA pool layer
> (feature ZAPs created in `dsl_pool_create`), ZPL (znode link bookkeeping).
> **K-phase gate(s) this unblocks:** K2 P01/P02 (feature ZAP objects at pool
> create), K4 D01/D02 (dataset name map + props), K5 S01–S03 (snapname ZAPs).
>
> **Scope lens (single + mirror):** ZAP is **vdev-transparent** — it addresses
> DMU blocks of an objset and never touches a vdev directly; whether those blocks
> land on a single disk or a mirror leg is the SPA layer's job (Layer 2). The
> single/mirror-relevant parts here are: (a) every ZAP block is allocated through
> the `metaslab` of a single/mirror pool, so ZAP exercises the pool's allocation
> under realistic metadata churn; (b) the **feature ZAPs** are created during
> `dsl_pool_create` (K2 P01/P02) — a broken ZAP breaks pool create on both pool
> shapes; (c) the ZAP on-disk ABI is what an OpenZFS host reads when it lists
> datasets/props on our pool (D01/D02 interop).

---

## 1. Role & stack position

ZAP ("ZFS attribute processor") is the key→value dictionary of the stack. It is
the on-disk substrate for:

- **the pool's name map** — MOS object 1 (`DMU_POOL_DIRECTORY_OBJECT`,
  `include/sys/dmu.h:382`) is a ZAP: dataset name → dsobj;
- **dataset metadata** — props (`dsl_prop`), snapnames, userref links, delegation;
- **`sa` overflow** — attribute records too big for the dnode bonus;
- **pool features** — one ZAP per enabled feature (value = feature txg).

A ZAP dnode takes one of **three on-disk shapes**, selected by the
`*_block_type` field:

```
objset dnode (DMU_OT_OBJECT_DIRECTORY / DMU_OT_ZAP / DMU_OT_DSL_PROPS / …)
  │
  ├─ MICRO (ZBT_MICRO) — one block
  │     mzap_phys_t: mz_block_type, mz_salt, mz_normflags, mz_pad[5],
  │                  mz_chunk[]  (inline mzap_ent_phys_t entries)
  │
  ├─ HEADER (ZBT_HEADER) — fat-zap header block (+ pointer table)
  │     zap_phys_t: zap_block_type, zap_magic,
  │                 zap_ptrtbl { zt_blk, zt_numblks, zt_shift, zt_nextblk,
  │                              zt_blks_copied },
  │                 zap_freeblk, zap_num_leafs, zap_num_entries,
  │                 zap_salt, zap_normflags, zap_flags
  │     + embedded pointer table in the 2nd half of the first block
  │       (or in separate blocks when it no longer fits)
  │
  └─ LEAF (ZBT_LEAF) — one or more leaf blocks
        zap_leaf_phys_t: l_hdr { lh_block_type, lh_prefix, lh_magic,
                                 lh_nfree, lh_nentries, lh_prefix_len,
                                 lh_freelist, lh_flags },
                         l_hash[]  (hash table),
                         zap_leaf_chunk_t array
        chunk types: ZAP_CHUNK_ENTRY=252 (inline entry) /
                     ZAP_CHUNK_ARRAY=251 (array of zap_entry_t) /
                     free-list chunk (250)
```

Growth path: a ZAP starts as **micro**; when it cannot fit the next entry it
**upgrades to fat** (single leaf); leaves **split** (prefix extension) and entries
**transfer/rehash** as the table grows.

---

## 2. In-scope (MVP) vs. deferred

| In scope (MVP — needed for the single + mirror stack) | Deferred |
|---|---|
| micro: create / lookup / add / update / remove / count / **upgrade to fat** | Unicode NFC name normalization (`u8_textprep`); keep `zap_normflags` in the ABI, compare names byte-exact (K4 gates are ASCII names) |
| fat: header + embedded & external pointer table; leaf create/copy/read | `zap_value_search` (find-by-value; zfs idmap path — K8 parity) |
| leaf: entry create/read/update/remove; cd (collision) allocation; **split + transfer + rehash** | `zap_cursor_serialize` (K6 send/recv) |
| cursor: init / retrieve / advance / fini (sequential enumeration) | `ZAP_FLAG_HASH64`, pre-hashed keys (not used by any MVP path) |
| int-key & int-value tables (`zap_*_int*`) — the feature ZAPs use them | `sa` ZAP cache optimization (Layer 4 concern) |
| `zap_create_link` (`ZAP_FLAG_TYPE_LINK`) — DSL userref link table (D03 "EBUSY on hold") | `zap_prefetch*` heuristics (keep the no-op hooks, drop the stream logic) |
| `zap_get_stats`, `zap_contains`, `zap_length`, `zap_increment` | `zap_create_claim_norm_dnsize` and other dnsize variants beyond 512B/8K |

**MVP surface:** create → add/lookup/update/remove (micro), upgrade → fat,
split → many leaves, enumerate via cursor, int-key tables, link tables. That is
the full dictionary surface D01–D03 + K2 feature ZAPs + `sa` overflow need.

---

## 3. Port list (C → Rust)

```
module/zfs/zap.c          → oxidefs-zfs::zap
  zap_create (zap.c:70) / zap_create_norm (85) / zap_create_flags (101) /
    zap_create_hold (122) / zap_create_claim (158) / zap_create_link (135)
  zap_destroy (210)
  zap_lookup (275) / zap_lookup_by_dnode (283) / zap_lookup_uint64 (333)
  zap_contains (367) / zap_prefetch (402) / zap_prefetch_object (452)
  zap_add (509) / zap_add_uint64 (549) / zap_update (609) / zap_update_uint64 (646)
  zap_length (697) / zap_remove (781) / zap_remove_uint64 (829)
  zap_count (861) / zap_increment (895)
  zap_add_int (957) / zap_remove_int (970) / zap_lookup_int (983) /
    zap_add_int_key (999) / zap_update_int_key (1014) / zap_lookup_int_key (1029)
    (+ _by_dnode variants 963/976/990/1006/1021/1035 — same core, share code)
  zap_cursor_init (1094) / zap_cursor_init_by_dnode (1106) /
    zap_cursor_retrieve (1140) / zap_cursor_advance (1193) / zap_cursor_fini (1126)
  zap_get_stats (1246)

module/zfs/zap_leaf.c     → oxidefs-zfs::zap::leaf
  zap_leaf_byteswap (97) / zap_leaf_init (152)
  zap_leaf_chunk_alloc (176) / zap_leaf_chunk_free (193)
  zap_leaf_array_create (213) / zap_leaf_array_copy (256) /
    zap_leaf_array_free (286) / zap_leaf_array_read (313) / zap_leaf_array_match (371)
  zap_leaf_lookup (425) / zap_leaf_lookup_closest (469)
  zap_entry_read (509) / zap_entry_read_name (530) / zap_entry_update (550) /
    zap_entry_remove (571) / zap_entry_create (592) /
    zap_entry_normalization_conflict (689)
  zap_leaf_rehash_entry (727) / zap_leaf_transfer_entry (750) /
    zap_leaf_split (777) / zap_leaf_stats (818)

module/zfs/zap_micro.c    → oxidefs-zfs::zap::micro
  mze_compare (101) / mze_insert (114) / mze_find (131) /
    mze_find_unused_cd (158) / mze_canfit_fzap_leaf (196) / mze_destroy (222)
  mzap_byteswap (85) / mzap_open (229) / mzap_upgrade (327) /
    mzap_create_impl (391) / mzap_normalization_conflict (421) / mzap_addent (469)
  zap_get_micro_max_size (73)

include/sys/zap.h, include/sys/zap_impl.h, include/sys/zap_leaf.h
  ZAP_MAGIC (zap_impl.h:44) / ZAP_LEAF_MAGIC (zap_leaf.h:40)
  ZBT_LEAF / ZBT_HEADER / ZBT_MICRO (zap_impl.h)
  ZAP_FLAG_HASH64 (zap.h:107) / ZAP_FLAG_UINT64_KEY (109) /
    ZAP_FLAG_PRE_HASHED_KEY (114) / ZAP_NEED_CD (zap_impl.h)
  mzap_ent_phys_t (zap_impl.h:53-58) / mzap_phys_t (60-68) / mzap_ent_t (70-74)
  zap_phys_t (zap_impl.h:118-142) + embedded ptrtbl math
    (ZAP_EMBEDDED_PTRTBL_SHIFT / ZAP_EMBEDDED_PTRTBL_ENT, zap_impl.h:144+)
  zap_leaf_phys_t (zap_leaf.h:111-140) / zap_leaf_chunk_t (140-161) /
    zap_leaf_t (163-169) / zap_entry_handle_t (177-188)
  ZAP_CHUNK_ENTRY=252 / ZAP_CHUNK_ARRAY=251 / ZAP_CHUNK_TYPE_MAX=250 (zap_leaf.h:100-103)
```

Rust home: `oxidefs-zfs::zap` — `abi.rs` (the `*_phys_t` structs, byteswap),
`core.rs` (shape dispatch, cursor, int tables), `micro.rs`, `leaf.rs`.

---

## 4. Design

### 4.1 One API, two shapes

- `Zap { os, obj, shape: Shape }`; `Shape::{Micro(Micro), Fat(Fat)}` chosen by
  reading the first block's `*_block_type` at open (`mzap_open`, or `zap_phys_t`
  header parse). Every public op (`lookup/add/update/remove/count/length/
  increment/cursor`) dispatches on shape; the `_by_dnode` variants are the same
  core (the C code already funnels both families into `*_by_dnode`
  implementations).
- All mutation goes through `dmu_buf_write` on the owning dnode buffer, then
  `dmu_tx_commit` — durability is the DMU/SPA txg machinery (Layers 2/4). ZAP
  itself issues **no** I/O directly.
- `ZapTx { os, tx, dn, db }` is the working handle passed to every mutating call
  (mirrors `zap_create_impl`'s args).

### 4.2 micro-zap (small tables — the common case for props/snapnames/userrefs)

- One block: `mzap_phys_t` with inline `mzap_ent_phys_t` entries.
- In-memory index: C keeps a `zfs_btree` of `mze` (hash, cd → chunkid). Rust
  MVP: a sorted `Vec<(hash, cd) → chunkid>` under the zap lock — the tables in
  scope (props ≤ ~30, snapnames ≤ a few hundred, userrefs small) never stress
  this; the index is rebuilt on open. (Upgrade to the btree later if churn
  tests show it matters — the API doesn't change.)
- Add: `mze_find_unused_cd` (collision discriminator search) → fit check
  (`mze_canfit_fzap_leaf` decides micro vs. leaf placement) → `mzap_addent` →
  dirty the dnode buffer.
- **Upgrade** (`mzap_upgrade`): allocate the fat header + first leaf, transfer
  every entry (hash+cd preserved), rewrite the dnode's first block as the fat
  header. This is the single most-tested path in the layer (see §6).

### 4.3 fat-zap (large tables — the MOS name map on a busy pool)

- **Header** (`zap_phys_t`): pointer table maps hash prefix → leaf blkid.
  Embedded in the 2nd half of the first block when it fits
  (`ZAP_EMBEDDED_PTRTBL_SHIFT`); otherwise in `zt_blk`/`zt_numblks` separate
  blocks. Both layouts must be supported for interop (an OpenZFS-created table
  may use either).
- **Leaf** (`zap_leaf_phys_t`): 24-byte chunks. Entry chunks (type 252) hold one
  `zap_leaf_chunk.l_entry` (hash, cd, name chunk chain, value chunk chain); array
  chunks (type 251) hold `zap_entry_t` records in `l_array[252]`; freed chunks
  form the `lh_freelist`. Long names/values chain across array chunks via
  `le_name_chunk`/`le_value_chunk`.
- **Split** (`zap_leaf_split`): new leaf with a longer `lh_prefix`; entries whose
  hash falls in the new prefix move via `zap_leaf_transfer_entry`; the rest are
  `zap_leaf_rehash_entry`'d back into the right leaf; the pointer table gains the
  new entry. Split + transfer + rehash is where ZAP bugs corrupt metadata —
  §6 pins it with a hash-map oracle.
- **cd (collision differentiator)**: `ZAP_NEED_CD` sentinel → first-free scan
  (`mze_find_unused_cd` equivalent in the fat path, `zap_leaf_lookup_closest` for
  the near-hash walk). Same-hash different names must coexist.

### 4.4 Cursor (enumeration — `list`/`destroy -R` walks)

- `zap_cursor_init` gathers the leaf list (fat) or the entry vector (micro);
  `zap_cursor_retrieve` yields `zap_attribute_t` (name, value, intlen) in
  hash order; `zap_cursor_advance` steps. MVP: snapshot-at-init semantics (the
  table is not mutated under a live cursor in the MVP paths — DSL list walks and
  `sa` overflow scans are the consumers). `zap_cursor_serialize` is deferred
  (K6 only).

### 4.5 no_std / locking / ordering

- One `oxidefs-safe` spinlock **rw** per `Zap` (C: `zk_lock`). Read ops take the
  shared half (micro lookups can be lock-free-free — MVP keeps the lock; the cost
  is negligible at these sizes); mutation takes the exclusive half.
- Leaf operations: zap lock → `dbuf_hold`/`dbuf_write` (DMU lock inside). Order
  is always **zap lock → dmu buf lock → (commit) release-all**; ZAP never holds
  the zap lock across `dmu_tx_commit`, and never blocks on I/O while holding it
  (reads are ARC-backed; a cache miss returns the block before the lock is
  released). No other ZFS lock sits inside the zap lock.
- `ZAP` blocks use the objset's dnode blksize (512B default); `no_std` allocation
  is the standard `oxidefs-kernel` alloc (K1). No threads inside the layer —
  commit is driven by the caller's `dmu_tx`.

---

## 5. Binary-compatibility obligations

| Structure | Oracle |
|---|---|
| `mzap_ent_phys_t` / `mzap_phys_t` (zap_impl.h:53-68) | golden-offset (method #1) + micro round-trip |
| `zap_phys_t` + embedded/external ptrtbl offset math (zap_impl.h:118+) | golden-offset (method #1) + cross-backend open of a fat table |
| `zap_leaf_phys_t` (l_hdr + l_hash) + `zap_leaf_chunk_t` (zap_leaf.h:111-161) | golden-offset (method #1) |
| `zap_entry_handle_t` semantics (hash+cd identity) | behavioral: same key resolves on both backends |
| feature ZAPs (`zap_*_int_key`) | K2 P01/P02: pool create on OxideFS → `zpool status` + feature read on OpenZFS |
| MOS name map (object 1) | D01/D02 interop: `ofs create tank/data` ↔ `zfs list` identical row |

The hash function + `zap_salt` must reproduce OpenZFS's value for a given
name+salt (the salt is per-table, stored in the header, so the interop risk is
the *hash algorithm*, not the salt) — pin it with a known-vector unit test.

---

## 6. Checking (green gate)

**Gate — Layer 5 is done when:**
1. **Unit tests (std) all green:**
   - micro: add/lookup/update/remove/count round-trip; ENOENT / EEXIST /
     ENAMETOOLONG error parity; int-key table add/lookup/remove; `zap_increment`.
   - **upgrade**: fill a 512B micro to the brim → upgrade → fat with one leaf →
     every key still resolves (compare against a std `HashMap` oracle at every
     step, random keys, ≥ 10k ops).
   - **split/transfer/rehash**: force ≥ 8 leaves (small blocksize) → oracle
     compare → cursor order stable → remove until one leaf → no stale entries.
   - **collisions**: crafted same-hash names (fixed salt) coexist; cd wraparound
     (`ZAP_NEED_CD` exhaustion) returns a sane error.
   - byteswap round-trip on every `*_phys_t` (endian).
   - pointer table: embedded layout (small table) **and** external-block layout
     (large `zt_numblks`) both open correctly.
2. **ABI:** golden-offset tests green for the five structures above.
3. **Behavioral parity (via higher layers):** K2 P01/P02 (feature ZAPs created at
   pool create on both single and mirror), K4 D01 (name-map write) / D02 (props
   read + list), K5 S01 (snapname ZAP) — all green on both pool shapes and
   cross-backend.

**Consuming gates:** K2 (feature ZAPs), K4 (name map, props, userref),
K5 (snapnames), K6 (cursor serialize — deferred seam).

---

## 7. Risks & mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| split/transfer/rehash off-by-one | entry loss → dataset name or prop vanishes on import | property-based test vs. a `HashMap` oracle after every op; cross-backend open of a ≥8-leaf table (D01 interop) is the end-to-end oracle. |
| embedded vs external pointer-table offset math drift | leaf not found → whole table unreadable | unit-test both layouts at 512B / 4K / 16K blocksize; golden-offset on `zap_phys_t` + a dedicated "open an OpenZFS-created fat table" fixture test. |
| hash function or cd semantics mismatch | interop: OpenZFS can't resolve our entries (or vice versa) | known-vector hash test (name+salt → hash, cross-checked against OpenZFS on the same table); collision coexistence test. |
| upgrade path corrupts the dnode's first block | pool metadata corruption | upgrade is atomic within one `dmu_tx` (single buffer rewrite + leaf blocks written before commit); a reload-after-crash unit test replays the pre-commit state and asserts the old micro is still consistent. |
| normalization deferred | non-ASCII names behave differently from OpenZFS in edge cases | D01–D04 gates are ASCII; document the deviation (K8 parity sweep); `zap_normflags` still stored so future upgrade is a behavior flip, not an ABI change. |

---

## 8. See also

- `PLAN_LAYERS.md` — stack map, scope lens, shared type homes.
- `PLAN_LAYER_04_dmu.md` — the dnode/dbuf/objset ZAP stores in; `sa` (built on ZAP).
- `PLAN_LAYER_02_spa.md` — the `metaslab` every ZAP block allocates from; feature ZAPs in `dsl_pool_create`.
- `PLAN_LAYER_07_dsl.md` — the main consumer (name map, props, snapnames, userref).
- `PLAN_K2.md` (feature ZAPs at create), `PLAN_K4.md` (D01–D03), `PLAN_K5.md` (snapname ZAPs).
- `PLAN_binary_compatibility.md` — golden-offset + cross-backend oracles.
- `PLAN_integration_test_harness.md` — P01/P02, D01–D03, S01 test IDs.

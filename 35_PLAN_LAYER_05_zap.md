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

## 0. Current implementation status

> Status of `oxidefs-zfs::zap` against this plan. **Overall: the ZAP MVP is
> implemented as a self-contained dictionary** — it creates a fresh table (micro
> or fat), supports add/lookup/update/remove/count/cursor/increment for both
> string keys and u64 keys, transparently upgrades micro→fat, splits leaves,
> grows the pointer table (embedded→external), and round-trips through
> close/reopen. The S3 completeness items are in: `create_link` (U6),
> `destroy` (U7), `length` (U9), multi-integer byte values (U10), and
> `create_claim` (U11 — see §0 table and §0.2). It is **not yet wired to the rest of the stack**: it runs on
> the MVP `Objset` (custom `DmuSuperblock` format), not on a Layer-2 `Spa` MOS,
> and no other crate depends on it. The parity path (K2/K4/K5 gates) requires
> the DMU parity items D1–D4 (see `PLAN_LAYER_04_dmu.md` §8) and Layer 7 DSL
> before ZAP can be exercised through the K gates.

| Plan item (§) | Status | Where | Notes |
|---|---|---|---|
| ABI: `mzap_ent_phys_t` / `mzap_phys_t` / `zap_phys_t` / `zap_leaf_phys_t` / `zap_leaf_chunk_t` (§3, §5) | **Done (MVP)** | `zap/abi.rs` | All five structures ported with `to_bytes`/`from_bytes`, byteswap round-trip tests, and size/offset asserts. **Not yet in `tests/abi/abi_probe.c`** (the shared golden-offset gate §6.2 is not met). |
| Hash: CRC64 + salt + mask (§5) | **Done** | `zap/hash.rs` | `zap_hash_str`, `zap_hash_u64`, `zap_hashbits` ported. Known-vector tests pin the algorithm against an independent implementation. `ZAP_FLAG_HASH64` (48-bit) is recognized in `zap_hashbits` but no consumer creates such tables. |
| Micro: parse/serialize/find/add/remove/count (§4.2) | **Done (MVP)** | `zap/micro.rs` | `Micro::parse`/`serialize`/`find`/`add`/`remove`/`count`. Linear entry scan (the C `zfs_btree` is replaced by a derived `hashes` vector rebuilt on each parse). |
| Micro→fat upgrade (§4.2) | **Done (MVP)** | `zap/core.rs` (`micro_upgrade`) | Re-drives every entry through the split-capable fat add path. Preserves insertion order (hence collision discriminators). Tested with 20 keys forcing upgrade + splits. |
| Fat: header + embedded/external pointer table (§4.3) | **Done (MVP)** | `zap/core.rs` (`Fat`) | `Fat::load`/`read_pt`/`write_header`/`write_pt`/`grow`/`expand`. Both embedded and external layouts are read and written. `grow` handles embedded→external and external→bigger. `zt_nextblk`/`zt_blks_copied` incremental-copy protocol is in the ABI but not used (full copy every time). |
| Fat: leaf entry ops (§4.3) | **Done (MVP)** | `zap/leaf.rs` | `entry_create`/`entry_update`/`entry_remove`/`entry_value`, `chunk_alloc`/`chunk_free`, `array_create`/`array_read`/`array_free`/`array_copy`/`array_match`, `find_unused_cd`, `lookup`, `rehash_entry`, `transfer_entry`, `split`. All unit-tested. |
| Fat: split + transfer + rehash (§4.3) | **Done (MVP)** | `zap/leaf.rs` (`split`) | `Leaf::split` extends the prefix, moves entries, rehashes. `Fat::expand` grows the pointer table if needed, allocates the new leaf, splits, and repoints. Tested with 300 u64 keys forcing ≥8 leaves. |
| Cursor: init/retrieve/advance/fini (§4.4) | **Done (MVP)** | `zap/core.rs` (`ZapCursor`) | `Zap::cursor_init` materializes a snapshot at init (all entries, sorted by `(hash, cd)`). `ZapCursor::next`/`remaining`. `zap_cursor_serialize` is absent (K6 only). |
| u64-key tables (§2, §3) | **Done (MVP)** | `zap/core.rs` | `add_int_key`/`update_int_key`/`remove_int_key`/`lookup_int_key`. Fat-only. Round-trip tested. |
| `zap_count` / `zap_contains` / `zap_increment` (§3) | **Done (MVP)** | `zap/core.rs` | `count`, `contains`, `increment`. Tested. |
| `zap_get_stats` (§3) | **Done (MVP)** | `zap/core.rs` | `get_stats` returns total, num_leafs, histogram. Tested. |
| `no_std` / locking (§4.5) | **Partial** | all `zap/*` | `no_std`-clean (uses `alloc`, no `RefCell`). **No per-ZAP rwlock** — the MVP is single-threaded (`&mut self`). The plan's "one `oxidefs-safe` spinlock rw per `Zap`" is not implemented. |
| `zap_create` / `zap_open` / `close` / `zap_destroy` / `zap_create_link` / `zap_create_claim` (§3) | **Done (MVP)** | `zap/core.rs` | `Zap::create` (fresh micro or fat), `Zap::create_claim` (**U11 done**: claims an existing object id in the pool — C `zap_create_claim`, the MVP's `zap_create_hold`; taken ids are rejected), `Zap::create_link` (**U6 done**: `ZAP_FLAG_TYPE_LINK`), `Zap::open` (from `DmuSuperblock`), `Zap::close` (returns `DmuSuperblock`), `Zap::destroy` (**U7 done**: frees the object and its space). |
| Unit tests (§6.1) | **Mostly done** | `zap/*` `mod tests` | `abi` (23), `hash` (5), `micro` (7), `core` (20, incl. upgrade, splits/oracle, collisions, close/reopen, link/destroy/length/bytes/claim), `leaf` (10, incl. split + multi-integer values). All under the std build. |
| ABI golden-offset gate (§6.2) | **Not met** | `tests/abi/` | The five ZAP structures are **not** in `abi_probe.c`/`abi_golden.txt`. The in-crate asserts in `abi.rs::tests` are a substitute but not the shared cross-check. |
| Behavioral parity gate (§6.3) | **Not met** | — | Requires K2 P01/P02 (feature ZAPs at pool create), K4 D01/D02 (name map + props), K5 S01 (snapname ZAPs). All of these require the DMU parity path (D1–D4) + Layer 7 DSL + Layer 8 ZPL, which are not present. |
| Consumers / integration | **Not wired** | — | `oxidefs-zfs` is a leaf crate: no other crate in the workspace depends on it. `oxidefs-fuse`, `oxidefs-user`, `commands/ofs`, `commands/opool` do not import it. The `ofs`/`opool` CLI and `oxidefs-fuse` therefore do not exercise this ZAP at all. |

### 0.1 What works end-to-end today (std, in-memory `MockExecutor`)

```text
Zap::create(vdev_size, blocksize, salt, flags, io)
  → Objset::create + block 0 (micro header or fat header + leaf)
  → block 1 (fat leaf, if fat)

Zap::add(name, value, io)
  → read block 0 → shape dispatch
  → micro: scan entries → add or upgrade
  → fat: fat_load_leaf → lookup → entry_create (split if full)
  → write leaf → write header

Zap::lookup / remove / update / contains / increment
  → read block 0 → shape dispatch → micro or fat path

Zap::add_int_key / lookup_int_key / update_int_key / remove_int_key
  → fat path (u64 keys)

Zap::count / cursor_init / get_stats
  → read block 0 → micro count or fat header count
  → cursor: read all leaves → collect entries → sort by (hash, cd)

Zap::add_bytes / update_bytes / lookup_bytes  (U10)
  → read block 0 → shape dispatch
  → micro (8-byte value): the ordinary u64 path
  → micro (other size): micro→fat upgrade, then the fat bytes path
  → fat: fat_add_bytes / fat_lookup_bytes

Zap::length / create_link / create_claim / destroy  (U9 / U6 / U11 / U7)
  → length: micro count or the max fat value length
  → create_link: create with ZAP_FLAG_TYPE_LINK
  → create_claim: open the pool, claim the id (taken id → AlreadyExists)
  → destroy: os.free_object(obj)

Zap::close → DmuSuperblock
Zap::open(sb, os_id, zap_obj, io) → rebuilt handle
```

Multi-leaf growth (300 u64 keys → ≥8 leaves, embedded→external pointer table)
and close→reopen round-trip are unit-tested.

### 0.2 Unimplemented features (deferred)

The following features are in the plan (§2 "In-scope" or §3 port list); at
the first review they were **not yet implemented** in the Rust code. The
Status column tracks completion (the S3 items U6/U7/U9/U10/U11 are now
Done). Each entry lists the C reference, the implementation, and what it
unblocks.

| # | Feature | C reference | Status | How to implement | Blocks |
|---|---------|-------------|--------|-----------------|--------|
| U1 | **Unicode NFC name normalization** | `zap.c` (`zap_norm_check`), `u8_textprep.c` | **Absent** — `zap_normflags != 0` is rejected with `NotSupported` | Port `u8_textprep` (NFC compose/decompose + canonical order) as `oxidefs-zfs::zap::norm`. Wire it into `check_name` (replace the `normflags != 0` reject with a normalize-then-compare path), `mzap_addent` (store the normalized form), and `leaf::entry_create` (the `ZLF_ENTRIES_CDSORTED` flag is already tied to `normflags` in the ABI). The hash function is unchanged (it hashes the stored bytes). | K8 parity (non-ASCII dataset names, `zfs list` with Unicode names) |
| U2 | **`zap_value_search`** (find-by-value) | `zap.c` (`zap_value_search`) | **Absent** | Add `Zap::lookup_by_value(value: u64) -> OxideResult<ZapAttribute>`: walk the cursor (or iterate all leaves) and return the first entry whose `value == target`. O(n) scan; no index needed (the C implementation is also a full walk). | K8 parity (`zfs idmap` path) |
| U3 | **`zap_cursor_serialize`** | `zap.c` (`zap_cursor_serialize` / `_unserialize`) | **Absent** | Port the serialize/unserialize pair: the C cursor serializes the current `(leaf_blkid, chunk_id, hash, cd)` position into a byte stream. The Rust `ZapCursor` would gain a `serialize() -> Vec<u8>` and `ZapCursor::from_serialized(os, &bytes) -> Self`. Requires the cursor to track its position in the leaf/chunk space rather than a flat `Vec` snapshot. | K6 send/recv (X01) |
| U4 | **`ZAP_FLAG_HASH64`** (48-bit hash tables) | `zap.h:107`, `zap_impl.c` | **Partially present** — `zap_hashbits(48)` works, but no consumer creates such tables and the ABI test doesn't exercise the 48-bit mask | Add a `Zap::create` variant that sets `ZAP_FLAG_HASH64`. The hash function already supports it (`zap_hashbits` returns 48). The pointer table and leaf geometry are unchanged (they use `bs`, not `hashbits`). The main work is a test: create a 48-bit table, add/lookup keys, verify the hash uses 48 bits. | Not MVP-critical (no K gate uses it); K8 parity completeness |
| U5 | **`ZAP_FLAG_PRE_HASHED_KEY`** | `zap.h:114`, `zap.c` | **Absent** | The C `zap_add_by_dnode` accepts a pre-computed hash when this flag is set (the caller skips the `zap_hash` call). In Rust, add `Zap::add_prehashed(hash: u64, name: &[u8], value: u64)` that skips the `zap_hash_str` call and uses `hash` directly. The leaf entry ops are unchanged (they take `hash` as a parameter already). | K8 parity (the `sa` layer pre-hashes some attribute names) |
| U6 | **`zap_create_link`** (`ZAP_FLAG_TYPE_LINK`) | `zap.c:135`, `zap.h:108` | **Done (MVP)** | **Done.** `ZAP_FLAG_TYPE_LINK = 1<<3` in `abi.rs`; `Zap::create_link(vdev_size, blocksize, salt, io)` delegates to `create` with the flag. The flag lives in the fat header and persists across close → open. Verified: `create_link_sets_and_persists_the_flag`. | K4 D03 (DSL userref link table, "EBUSY on hold") |
| U7 | **`zap_destroy`** | `zap.c:210` | **Done (MVP)** | **Done.** `Zap::destroy(io)` → `os.free_object(self.obj)` (the C `dmu_free_long_object` path): header, pointer-table, leaf blocks, and the dnode record return to the pool allocator. `Zap::free_space()` accessor added for the verification. Verified: `destroy_frees_the_object_and_releases_its_space` (free space grows; a reopened objset cannot read the object). | K4 D03 (dataset destroy frees the props ZAP), K5 S02 (snapshot destroy) |
| U8 | **`zap_prefetch` / `zap_prefetch_object`** | `zap.c:402`, `zap.c:452` | **Absent** (the plan §2 defers this) | Port the C `zap_prefetch` (read the leaf block into the ARC without a `dbuf_hold`): `Zap::prefetch(name: &[u8])` → compute hash → `leaf_block` → `io.read` (discard the result, the ARC retains it). `zap_prefetch_object` prefetches a range of consecutive keys. This is a performance optimization, not a correctness requirement. | Performance (large-table cursor walks); not a K gate |
| U9 | **`zap_length`** (longest value length) | `zap.c:697` | **Done (MVP)** | **Done.** `Zap::length(io) -> OxideResult<u64>`: micro returns 8 if any entry exists, else 0; fat returns the max `le_value_intlen * le_value_numints` across all leaves. Verified: `length_tracks_the_longest_value` (8 for u64 values, 12 after a 12-byte multi-integer value, 0 when empty). | K8 parity (the C API surface; `zfs get` uses it to size buffers) |
| U10 | **Multi-integer values** (`le_value_intlen ≠ 8`, `le_value_numints > 1`) | `zap_leaf.c` (`zap_entry_create`) | **Done (MVP)** | **Done.** `Leaf::entry_create`/`entry_update` take `(value: &[u8], value_intlen ∈ {1,2,4,8}, value_numints)`; values stay big-endian on disk via `array_create`, a growing value that no longer fits the free chunks is `NoSpaceLeft`; `Leaf::entry_value_bytes` reads them back. Public: `Zap::add_bytes`/`update_bytes`/`lookup_bytes` — `value_shape` requires 4 ≤ len ≤ `ZAP_MAXVALUELEN` with len % 4 == 0, intlen is 8 when len % 8 == 0 else 4. Micro holds u64 values only, so a non-8-byte value forces the micro→fat upgrade. `ZapAttribute` gains `value_bytes: Vec<u8>` (consumers read the field; `dsl/pool.rs`, `zfsfs/fs.rs` unaffected). Verified: `entry_with_multinteger_value_roundtrips`, `bytes_value_roundtrips_and_length_tracks_it`, `mixing_u64_and_bytes_values`, `update_bytes_resizes_the_value`, `update_bytes_on_micro_upgrades_and_preserves_entries`, `add_bytes_rejects_bad_shapes`. | K4 D02 (props that store multi-integer values), K8 parity |
| U11 | **`zap_create_hold` / `zap_create_claim`** | `zap.c:122`, `zap.c:158` | **Done (MVP)** | **Done.** `Zap::create_claim(sb, os_id, claimed_obj, salt, flags, io)` (the MVP's `zap_create_hold`): opens the pool, rejects a taken id (`Objset::contains_object`) with `AlreadyExists`, and writes a fresh micro/fat table at exactly the claimed id — the table initialization is shared with `create` (`init_table`). Verified: `create_claim_places_the_table_at_the_claimed_id` (the table lands on obj 7 and reopens there, not at the next free id) and `create_claim_rejects_an_already_claimed_id` (a ZAP-owned or a DMU-owned id is `AlreadyExists`). | K4 D01 (dataset re-claim after crash recovery), K5 S02 (snapshot re-claim) |
| U12 | **Per-ZAP rwlock** (§4.5) | C: `zk_lock` (rwlock) | **Absent** — the MVP is single-threaded | Add an `oxidefs-safe` `RwLock` to `Zap`. Read ops (`lookup`, `contains`, `count`, `cursor_init`) take the shared half; mutation ops (`add`, `update`, `remove`, `increment`) take the exclusive half. The `&mut self` signature stays (the lock guards against concurrent access from different `Zap` handles that share the same objset/object). | K4/K5 (concurrent dataset operations) |
| U13 | **`sa` overflow** (C `sa_resize_spill` sizing) | `sa.c` (`sa_resize_spill`, `sa_handle_get`) | **✅ Done (sa engine, P0.8)** | The C `sa` overflow is a DMU **spill block** (`sa_resize_spill` → `dbuf_spill_set_blksz`), **not** a ZAP — the “ZAP as `sa` spill” premise and `SA_LAYOUT_ZFS` / `ZFS_SA_ZPL_*` do not exist in C 2.4.4 (zero matches in `module/`+`include/`). Implemented in `oxidefs-zfs::sa` with exact sizing parity: `size==0 → 512`, `> 128 KiB` → C `EFBIG` (→ `InvalidArgument`), else `P2ROUNDUP(size, 512)`; the rejection fires before any write so a too-large update leaves the object intact. Verified against C 2.4.4 `sa.c`+`sys/fs/zfs.h` (2026-10-10); test `sa_spill_block_sized_to_content`. | K4 D02/D03 (dataset get/set), K4 D04 (znode metadata) |
| U14 | **DMU parity path** (real `dmu_objset_phys_t`, metaslab, txg commit) | DMU plan D1–D4 | **Absent** — ZAP runs on the MVP `Objset` | Complete the DMU parity items (see `PLAN_LAYER_04_dmu.md` §8.2): D1 (real objset header), D2 (metaslab allocations), D3 (txg-driven commit), D4 (golden-offset ABI). Then re-point `Zap::open`/`Zap::create` to the real `Spa` MOS instead of `DmuSuperblock`. | K2 P01/P02, K4 D01–D03, K5 S01–S03 (all K gates) |
| U15 | **ABI golden-offset in shared probe** (§6.2) | `tests/abi/abi_probe.c` | **Absent** — in-crate only | Extend `tests/abi/abi_probe.c` to emit `sizeof`/`offsetof` for `mzap_ent_phys_t` (64 B), `mzap_phys_t` (64 B), `zap_phys_t` (104 B), `zap_leaf_phys_t` (48 B + hash + chunks), `zap_leaf_chunk_t` (24 B). Add the corresponding Rust asserts in `abi.rs` (they already exist as in-crate tests; move them to the shared probe). | §6.2 gate (cross-ABI verification) |

### 0.3 Requirements (prerequisites to start the parity path)

The ZAP MVP is self-contained and correct against the on-disk ABI, but it cannot
be exercised through the K gates until the following prerequisites are met.
These are the DMU plan's D1–D4 items (see `PLAN_LAYER_04_dmu.md` §8.2) plus the
Layer 7 DSL and the `sa` module.

| # | Requirement | Current state | Source | Blocks |
|---|-------------|---------------|--------|--------|
| R1 | **Real `dmu_objset_phys_t` as the durable objset header** | `DmuSuperblock` (custom `OXDMU412` format) | DMU §8.2 D1 | R2, R3, all K gates |
| R2 | **Metaslab-backed allocations** | `DmuSpace` (bump + first-fit free-list) | DMU §8.2 D2 | R3, K2 P01/P02 (pool create allocates feature ZAP blocks through metaslab) |
| R3 | **txg-driven commit** | Synchronous `Tx::commit` (writes superblock at offset 0) | DMU §8.2 D3 | R1, R2, K2/K4/K5 (durability boundary) |
| R4 | **Golden-offset ABI for DMU records** | Not in `abi_probe.c` | DMU §8.2 D4 | R1 (the on-disk format must be pinned before the ZAP can be verified against it) |
| R5 | **Layer 7 DSL** (`dsl_pool`/`dsl_dataset`/`dsl_dir`/`dsl_prop`) | Absent | DMU §8.3 E4 | K2 P01/P02 (feature ZAPs at pool create), K4 D01–D03 (name map, props, userref), K5 S01–S03 (snapname ZAPs) |
| R6 | **`sa` module** (C overflow = DMU spill block, `sa_resize_spill`) | ✅ Done (sa engine, P0.8) | DMU §8.3 E1 | K4 D02/D03 (dataset get/set), K4 D04 (znode metadata) |
| R7 | **Workspace wiring** (`oxidefs-zfs` as a dependency) | Leaf crate (no dependents) | DMU §8.3 E5 | All CLI/FUSE parity gates |

**Critical path (shortest route to a K-gate-exercised ZAP):**

```text
R4 (golden-offset DMU ABI)
  → R1 (real objset header)
    → R2 (metaslab)
      → R3 (txg commit)
        → R5 (DSL)
          → R6 (sa)
            → K2 P01/P02 (feature ZAPs)
              → K4 D01–D03 (name map, props, userref)
                → K5 S01–S03 (snapname ZAPs)
```

U1–U15 can be implemented in parallel with or after the critical path,
depending on which K gate they unblock.

### 0.4 Completion path (suggested sequencing)

> Ordered by dependency. "MVP-core" items make the existing ZAP complete
> against §2/§4; "parity" items make it exercisable through the K gates;
> "integration" items wire it to the rest of the engine.

| Sprint | Items | What it delivers |
|--------|-------|-----------------|
| **S1 — ABI lock** | U15 (golden-offset in shared probe) | The ZAP on-disk format is pinned by the cross-ABI test harness. A 1-byte offset drift is caught immediately. |
| **S2 — DMU parity** (parallel to S3) | R1, R2, R3, R4 (DMU plan §8.2 D1–D4) | The DMU writes OpenZFS-readable pools. ZAP's `Objset` is the real MOS objset. |
| **S3 — ZAP completeness** | U6 (`ZAP_FLAG_TYPE_LINK`), U7 (`zap_destroy`), U9 (`zap_length`), U11 (`zap_create_claim`), U10 (multi-integer values) | The ZAP API surface is complete against §2/§3. All K-gate consumers have the functions they need. — **Sprint done** (U6/U7/U9/U10/U11 green; §0.2). |
| **S4 — Upper layers** | R5 (DSL), R6 (`sa`) | The K gates become runnable: feature ZAPs at pool create, name map, props, userref, snapnames. |
| **S5 — Parity gates** | K2 P01/P02, K4 D01–D03, K5 S01–S03 (run against both backends) | The §6.3 behavioral gate is met. Cross-backend interop is verified. |
| **S6 — Deferred features** | U1 (NFC normalization), U2 (`zap_value_search`), U3 (`zap_cursor_serialize`), U4 (HASH64), U5 (PRE_HASHED), U8 (prefetch), U12 (rwlock) | K8 parity completeness, K6 send/recv (U3), performance (U8, U12). |
| **S7 — Workspace wiring** | R7 (wire `oxidefs-zfs` into the CLI/FUSE crates) | The `ofs`/`opool` CLI and `oxidefs-fuse` exercise the real ZAP end-to-end. |

### 0.5 Verification per unimplemented item

| Item | Test that proves it |
|------|---------------------|
| U1 (NFC) | `ofs create tank/Ünïcode` → `zfs list` shows `tank/Ünïcode`; `ofs destroy` works; cross-backend: create on OxideFS → `zfs list` on OpenZFS, and vice versa. |
| U2 (value_search) | A ZAP with 1000 entries; `lookup_by_value(target)` returns the correct name; `NotFound` for a missing value. |
| U3 (cursor_serialize) | Create a 1000-entry ZAP; `cursor_init` → advance 500 → `serialize` → `from_serialized` → continue to end; the entries match a fresh `cursor_init`. (K6 X01 end-to-end.) |
| U4 (HASH64) | Create a `ZAP_FLAG_HASH64` table; add/lookup keys; assert `zap_hash_str(name, salt, ZAP_FLAG_HASH64)` uses 48 bits (the low 16 bits are zero). |
| U5 (PRE_HASHED) | Create a table with `ZAP_FLAG_PRE_HASHED_KEY`; `add_prehashed(hash, name, value)` → `lookup(name)` succeeds; the hash used is the caller's, not `zap_hash_str`. |
| U6 (TYPE_LINK) | `Zap::create_link` → the header's `zap_flags` includes `ZAP_FLAG_TYPE_LINK`; OpenZFS reads the table and reports it as a link table. (K4 D03.) |
| U7 (destroy) | Create a 100-entry ZAP → `destroy` → the objset's object count decreases; the blocks are freed (metaslab free count increases). |
| U9 (length) | `Zap::length` returns 8 for a u64-value table; after adding a multi-integer value (U10), it returns the correct byte count. |
| U10 (multi-int) | `add_bytes(name, [1,2,3,4,5,6,7,8,9,10])` → `lookup_bytes(name)` returns the same bytes; the entry's `le_value_intlen` and `le_value_numints` are correct on disk (golden-offset). |
| U11 (claim) | Create a ZAP on obj 5 → `close` → `create_claim(obj=5)` → the table is on obj 5 (not a new id); OpenZFS sees the table at the expected location. |
| U12 (rwlock) | Two threads: one `lookup` (shared), one `add` (exclusive); no data race (Miri or a stress test with 100k ops). |
| U13 (sa) | A dedicated `sa` object with one variable-length attr: set a 600 B value → the spill block is 1024 B; set a 2000 B value → 2048 B (C `sa_resize_spill` sizing); a 131073 B value (past `SPA_OLD_MAXBLOCKSIZE`) is rejected (`InvalidArgument`, C `EFBIG`) and leaves the prior value intact — `sa_spill_block_sized_to_content`. (K4 D02.) |
| U14 (DMU parity) | A pool created by `Zap::create` on a `Spa` is importable by OpenZFS (`zpool import` + `zfs list` + `zfs get all`), and the same holds for a pool created by OpenZFS and opened by this ZAP. |
| U15 (golden-offset) | `tests/abi/abi_test.rs` green (the new probe entries for all five ZAP structures). |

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

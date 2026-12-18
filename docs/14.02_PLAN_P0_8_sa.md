# P0.8 — `sa` (the system-attribute engine): the C `sa_os_t` / `sa_handle_t` over the DMU

> **Scope:** Build the `oxidefs-zfs::sa` module (95 register P0.8): the
> on-disk `sa_hdr_phys_t` header + the TOC / ATTR / layout encodings (the ABI
> obligation), the in-memory `sa_os_t` (attribute table + layouts + the
> refcounted index tables) and `sa_handle_t` (bonus / spill buffers + their
> index tables), and the public surface `sa_setup` / `sa_tear_down` /
> `sa_enabled` / `sa_handle_get` / `sa_lookup` / `sa_size` / `sa_update` /
> `sa_remove` / `sa_byteswap` / `sa_hdrsize` — driving the existing `Objset`
> bonus/spill + `Zap` registry/layout/master ZAPs, all within one pool.
>
> **Reference:** C source at `../include/sys/sa.h` + `../include/sys/sa_impl.h`
> + `../module/zfs/sa.c` (OpenZFS 2.4.4, 2299 lines); the fixed ZPL legacy
> attribute set at `../module/zfs/sa.c:184`.
>
> **Current state:** **DONE (2026-10-10).** The `oxidefs-zfs::sa` module
> (`sa/abi.rs`, `sa/core.rs`, `sa/mod.rs`) is built and passes 17 tests. The
> dedicated-SA write path sizes the bonus via `Objset::set_bonuslen` (C
> `dmu_set_bonus` → `dnode_setbonuslen`) before filling it with `set_bonus` —
> a dedicated `DMU_OT_SA` object is created empty (the C `dnode_allocate`
> pairing: `bonustype == DMU_OT_SA` requires `bonuslen == 0`) and grown to fit
> its attrs (bounded to the 320-byte bonus region; the overflow spills).
> The substrate used: bonus/spill I/O (`Objset::bonus` / `set_bonus` /
> `set_bonuslen` / `write_spill` / `rm_spill`), the `Zap` registry/layout/master
> ZAPs (P0.7 ✅), and the `ot::SA` / `SA_MASTER_NODE` /
> `SA_ATTR_REGISTRATION` / `SA_ATTR_LAYOUTS` constants.

---

## 1. C reference (what the target has to do)

### 1.1 Public surface (`sa.h`)

| C function | Meaning | Rust target |
|---|---|---|
| `sa_setup(os, sa_obj, reg, n, &user)` | attach an `sa_os_t` to the objset (idempotent) | `SaOs::setup(&mut self, master_obj, reg_attrs, io)` — idempotent via a `state_loaded` flag |
| `sa_tear_down(os)` | free the `sa_os_t` | `SaOs::tear_down(&mut self)` |
| `sa_enabled(os)` | `os->os_sa == NULL` | `SaOs::is_enabled(&self)` = `!state_loaded` |
| `sa_handle_get(os, objid, userp, type, &hdl)` | `dmu_bonus_hold` + build the index | `SaOs::handle_get(&mut self, objid, io) -> SaHandle` |
| `sa_lookup(hdl, attr, buf, len)` | copy one attr's bytes | `SaOs::lookup(&self, hdl, attr, out)` — pure |
| `sa_size(hdl, attr, &size)` | one attr's length | `SaOs::size(&self, hdl, attr)` — pure |
| `sa_update(hdl, attr, buf, len, tx)` | rewrite / add one attr | `SaOs::update(&mut self, hdl, attr, data, io)` |
| `sa_remove(hdl, attr, tx)` | drop one attr | `SaOs::remove(&mut self, hdl, attr, io)` |
| `sa_byteswap(hdl, type)` (internal) | bswap the header + attrs | `SaOs::sa_byteswap(&self, hdl, buftype)` — exposed |
| `sa_hdrsize(hdr)` | the header's byte size | `sa_hdrsize(buf: &[u8]) -> u32` (free fn) |
| `sa_attr_register_sync(hdl, tx)` (internal) | register new attrs to the registry ZAP | `SaOs::sa_attr_register_sync(&mut self, io)` — private |

### 1.2 On-disk encodings (the ABI obligation — `sa_impl.h`)

- **`sa_hdr_phys_t`** = `u32 sa_magic (0x2F505A "ZFS SA")` + `u16 sa_layout_info`
  + `u16 sa_lengths[1]` (the rest of the `sa_lengths[]` array extends the
  header). **`sa_layout_info`**: bits 0–9 = layout number (0–1023), bits 10–15
  = the header size **in 8-byte units** (`size/8`). `SA_HDR_SIZE` recovers the
  byte size (`<< 3`). Confirmed against `BF32_GET_SB` / `BF32_SET_SB`
  (`include/sys/bitops.h:65,75`): the raw value stored is `size_bytes/8`.
- **ATTR** (registry ZAP value, a u64): bits 0–15 = attr number, 16–23 =
  bswap enum, 24–39 = length, 40–63 unused.
  (`ATTR_ENCODE` = `BF64_SET(x,24,16,len); BF64_SET(x,16,8,bswap); BF64_SET(x,0,16,attr)`)
- **TOC** (the per-attr offset entry in an index tab, a u32): bits 0–23 =
  offset into the buffer, 24–30 = length-index, 31 = present.
  (`TOC_ATTR_ENCODE(x, len_idx, off)` = `SET(x,31,1,1); SET(x,24,7,len_idx); SET(x,0,24,off)`)
- **Layouts ZAP**: name = decimal layout number, value = an array of 2-byte
  attr numbers (`zap_update(..., name, 2, attr_count, attrs, tx)`).
- **3 ZAPs + SA objects, all in the same objset**: the **master** (a ZAP, e.g.
  obj 4) holds `SA_LAYOUTS` → layout-ZAP obj id, `SA_REGISTRY` → registry-ZAP
  obj id. The **registry** ZAP: attr name (string) → ATTR-encoded u64. The
  **layout** ZAP: layout num (decimal string) → 2-byte attr array. **SA
  objects** carry the SA header in their bonus/spill.
- **5 bswap types** (enum order): `SA_UINT64_ARRAY, SA_UINT32_ARRAY,
  SA_UINT16_ARRAY, SA_UINT8_ARRAY, SA_ACL`.
- **`SA_LAYOUT_NUM(hdr, type)`**: non-SA bonustype → 0; SA with stored num 0 →
  1 (dummy); else the stored num. (ZFS legacy: layout 0 = the 16-attr ZPL
  layout, layout 1 = dummy empty.)
- **`SA_HDR_SIZE_MATCH_LAYOUT(hdr, tb)`**: `SA_HDR_SIZE(hdr) ==
  sizeof(sa_hdr_phys_t) + (lot_var_sizes > 1 ? P2ROUNDUP((var-1)*2, 8) : 0)` —
  the header must size the `sa_lengths[]` slots for the layout's variable
  attrs. `sa_find_idx_tab` asserts this (SA bonustype only).
- **`sa_attr_iter`** (walks a layout's attrs): for the SA bonustype the data
  area starts at `P2ROUNDUP(hdr + offsetof(sa_lengths) + var_sizes*2, 8)`; for
  a non-SA (ZNODE) bonustype it starts at `hdr` (offset 0). Each attr is
  8-aligned; a variable-length attr (registered len 0) reads its length from
  `sa_lengths[len_idx]`.
- **`sa_find_idx_tab`**: look up the layout by num; reuse an existing
  `sa_idx_tab` if its `sa_lengths[]` match (refcounted), else build one (2
  holds) via `sa_attr_iter` + `sa_build_idx_tab`.
- **ZPL legacy attrs** (`sa.c:184`, names / len / bswap / attr#): ZPL_ATIME 16,
  ZPL_MTIME 16, ZPL_CTIME 16, ZPL_CRTIME 16, ZPL_GEN 8, ZPL_MODE 8, ZPL_SIZE 8,
  ZPL_PARENT 8, ZPL_LINKS 8, ZPL_XATTR 8, ZPL_RDEV 8, ZPL_FLAGS 8, ZPL_UID 8,
  ZPL_GID 8, ZPL_PAD 32 (all `SA_UINT64_ARRAY`), ZPL_ZNODE_ACL 88
  (`SA_UINT8_ARRAY`). Total bonus = 264 bytes. `sa_legacy_zpl_layout =
  [0..15]` (layout 0), `sa_dummy_zpl_layout` empty (layout 1).
- **`sa_layout_info_hash`**: `crc = -1; for attr: crc ^= zfs_crc64_table[255 -
  (attr & 0xFF)]` — the same `zfs_crc64_table` the ZAP hash uses
  (`ZFS_CRC64_POLY`); an in-memory dedup key (not on-disk).

### 1.3 Documented MVP deviations (stated in the module docs)

1. **No `dmu_tx_t`.** C stages the rewrite and commits it in the tx; the Rust
   MVP writes durably inline (`set_bonus` / `write_spill` + the ZAP updates) —
   the same crash-consistent order (blocks, then the dnode record, then the
   superblock), just not batched in a txg. The DSL sync engine remains the
   real txg driver.
2. **`sa_handle_get` loads the spill eagerly** when the dnode carries a spill
   block (C loads it lazily on first lookup of a spilled attr). Same result,
   one extra read when unused.
3. **The ZAPs' dnode types** (`SA_MASTER_NODE` / `SA_ATTR_REGISTRATION` /
   `SA_ATTR_LAYOUTS`) are not set by the MVP `Zap::create_claim` (it writes a
   ZAP at a claimed id with the default type). The sa logic is type-agnostic;
   the C-faithful types are a K4/interop concern, tracked not blocked.
4. **`SA_ACL` byteswap is a pass-through** (the `zfs_acl_t` field bswap is
   deferred); the four array bswaps are exact. A real big-endian ACL buffer
   would need the field bswap before it is correct — documented.
5. **Bulk / template / callback / uio / projid** (`sa_bulk_*`,
   `sa_replace_all_by_template`, `sa_register_update_callback`, `sa_lookup_uio`,
   `sa_add_projid`, `sa_object_info` / `_size`, `sa_buf_hold` / `_rele`) are not
   modeled — the single-attr surface is the P0.8 gate; the bulk forms are thin
   wrappers over it and land with K4 D04.

## 2. Design

```rust
/// The SA context for one objset (the C `sa_os_t`, plus the pool it owns).
pub struct SaOs {
    /// The pool (moved out and restored around every I/O op — `Zap` / `Objset`
    /// both take it by value and `close()` returns it; a `Clone` would drop the
    /// space-accounting side effects, so the take/restore is the by-value path).
    sb: Option<DmuSuperblock>,
    /// The objset id (C: implicit in `objset_t *`).
    os_id: u64,
    /// SA master object (C `sa_master_obj`) — 0 if none.
    master_obj: u64,
    /// Registry ZAP object (C `sa_reg_attr_obj`) — 0 if none.
    reg_obj: u64,
    /// Layouts ZAP object (C `sa_layout_attr_obj`) — 0 if none.
    layout_obj: u64,
    /// Number of known attrs (C `sa_num_attrs`).
    num_attrs: u16,
    /// Attribute table, indexed by attr# (C `sa_attr_table`).
    attr_table: Vec<SaAttrTableEntry>,
    /// Layouts keyed by layout number (C `sa_layout_num_tree`).
    layouts: BTreeMap<u64, SaLot>,
    /// User name → attr# (C `sa_user_table`).
    user_table: Vec<u16>,
    /// The attr table needs registration (C `sa_need_attr_registration`).
    need_attr_registration: bool,
    /// Force every attr into the spill (C `sa_force_spill`).
    force_spill: bool,
    /// `setup` ran (C `os->os_sa != NULL`) — the idempotency gate.
    state_loaded: bool,
}

/// One layout (the C `sa_lot_t`).
pub struct SaLot {
    pub lot_num: u64,          // C lot_num
    pub attrs: Vec<u16>,       // C lot_attrs (array of attr numbers)
    pub var_sizes: u16,        // C lot_var_sizes (how many are variable-length)
    pub hash: u64,             // C lot_hash
    /// The index tables for this layout (C `lot_idx_tab`), refcounted.
    idx_tabs: Vec<SaIdxTab>,
}

/// A table-of-contents: the per-attr offset (the C `sa_idx_tab_t`).
pub struct SaIdxTab {
    pub offsets: Vec<u32>,          // C sa_idx_tab[attr] = TOC entry
    pub variable_lengths: Vec<u16>, // C sa_variable_lengths (var attr sizes)
    pub layout: u64,                // C sa_layout->lot_num
}

/// One object's SA state (the C `sa_handle_t` data portion, owned).
pub struct SaHandle {
    pub objid: u64,
    pub bonustype: u8,      // C: from the dnode (`dn_bonustype`)
    pub bonus: Vec<u8>,     // C sa_bonus db_data (byteswapped to host order)
    pub spill: Option<Vec<u8>>, // C sa_spill db_data (if present)
    pub bonus_tab: SaIdxTab,
    pub spill_tab: Option<SaIdxTab>,
}
```

`SaOs` **owns the pool** and re-opens `Zap` / `Objset` per operation
(take the `sb` out, `Zap::open` / `Objset::open`, …, `close()` back). The
in-memory SA state (attr table + layouts + idx tabs) lives in `SaOs`; the
per-object buffers live in `SaHandle` (owned by the caller, no borrow of
`SaOs` — so many handles coexist, and `lookup` / `size` are pure `&self`).

**Read path** (`handle_get` → `lookup` / `size`): `Objset::bonus` reads the
bonus bytes; if the dnode has `DNODE_FLAG_SPILL_BLKPTR`, the spill block is
read through the ARC at `SPILL_BLKID`; `sa_build_index` (the
`sa_find_idx_tab` + `sa_attr_iter` + `sa_build_idx_tab` body) builds the TOC,
applying `sa_byteswap` first if `sa_magic` is not host order. `lookup` /
`size` are then pure copies from the TOC (bonus first, then spill).

**Write path** (`update` / `remove`): the in-bonus, same-size fast path
copies into `hdl.bonus` and `set_bonus`; otherwise `sa_build_layouts`
(`sa_find_sizes` → lay down the data → `set_bonus` the in-bonus portion →
`write_spill` the overflow → `sa_find_layout` (find or add, creating the
layout ZAP if needed) → `SA_SET_HDR` → rebuild the index tabs), with
`sa_attr_register_sync` run first when `need_attr_registration`.

Key invariants (asserted in tests):

- **ABI**: `sa_magic` / `sa_layout_info` / each `sa_lengths[i]` and every
  attr are byteswapped exactly as C does; the header size is `size/8` in bits
  10–15; the TOC / ATTR bit fields match the C macros bit-for-bit.
- **`sa_setup` idempotency**: a second `setup` returns the existing
  `user_table` and does not re-register.
- **ZNODE legacy**: a `DMU_OT_ZNODE` object uses layout 0 (the 16-attr ZPL
  layout), data at bonus offset 0, no SA header.
- **Bonus/spill split**: attrs that do not fit in the `dn_bonuslen` land in
  the spill block; `lookup` finds them there; the bonus is bounded to
  `dn_bonuslen` (no growth — `set_bonus`'s contract).
- `Send + Sync` preserved (no `RefCell`; the idx tabs are owned / shared by
  value).

## 3. Work items (step-by-step)

| # | Item | File(s) |
|---|------|---------|
| W1 | `sa/abi.rs`: `SA_MAGIC`, the header accessors (`sa_magic` / `sa_layout_num` / `sa_hdr_size_bytes` / `sa_set_hdr` / `sa_bswap_hdr`), the TOC + ATTR encode/decode fns (C bit-exact), `SaBswapType` (5), `SaAttrReg`, the 4 exact array `sa_byteswap` fns + the `SA_ACL` pass-through, the fixed ZPL legacy attr table + layout 0/1, `sa_layout_info_hash`, `sa_hdrsize` | `sa/abi.rs` |
| W2 | `sa/core.rs` — types (`SaOs` / `SaLot` / `SaIdxTab` / `SaHandle`) + `SaOs::new` / `setup` (idempotent; reads master ZAP `SA_LAYOUTS` / `SA_REGISTRY`, builds the attr table, adds the legacy ZPL layouts 0 & 1) / `tear_down` / `is_enabled` / `user_table` | `sa/core.rs` |
| W3 | `sa/core.rs` — read path: `handle_get` (bonus + eager spill load, `sa_build_index` = `sa_find_idx_tab` + `sa_attr_iter` + `sa_build_idx_tab`, `sa_byteswap`), `sa_byteswap`, `lookup`, `size` | `sa/core.rs` |
| W4 | `sa/core.rs` — write path: `update`, `remove`, `sa_build_layouts` (`sa_find_sizes` + lay-down + `set_bonus` / `write_spill` + `sa_find_layout` + `SA_SET_HDR` + rebuild index), `sa_attr_register_sync`, `sa_find_layout` (find-or-add; creates the layout ZAP) | `sa/core.rs` |
| W5 | `sa/mod.rs` module docs (C refs + the §1.3 deviations) + `pub use`; `lib.rs` `pub mod sa;` + re-exports (`SaOs`, `SaHandle`, `SaAttrReg`, `SaBswapType`, `sa_hdrsize`) | `sa/mod.rs`, `lib.rs` |
| W6 | Tests: ABI (header / TOC / ATTR encode-decode + byteswap round-trip, the 4 array bswaps, the legacy ZPL table = 264 B, the layout hash); `sa_setup` idempotency; ZNODE round-trip (create a 264 B-bonus ZNODE, `handle_get` + `lookup` + in-place `update` + re-read); an SA-object bonus round-trip (register, `handle_get`, `lookup`, rebuild `update`, the layout ZAP gains the entry); a spill round-trip (attrs past the bonus → `write_spill` → `lookup` from spill); `sa_byteswap` round-trip | `sa/abi.rs` + `sa/core.rs` `mod tests` |
| W7 | Register: P0.8 → ✅ done with evidence; P1.13 (sa-overflow) if present; refresh the boundary bullet L421–424 ("`sa` **not started** … still the key gap") | `95_MISSING_FEATURES_PRIORITY.md` |

## 4. Verification

- `cargo test -p oxidefs-zfs --lib` — all green, including the new `sa` ABI +
  round-trip tests and the existing dnode `Send + Sync` assertion.
- `ABI_ZFS_ROOT=/home/alexander/zfs cargo test -p oxidefs-core --test abi_test`
  — the dnode / objset / blkptr goldens stay green (the `sa` header is not
  part of the `dnode_phys_t` golden — it lives in the bonus region — so the
  goldens are unaffected; the `sa` ABI is pinned by its own tests).
- 95 register: P0.8 → ✅ done with evidence (code location + tests).
- **Live cross-backend verification (2026-10-30)**: the C-layout SA read
  path was exercised end-to-end in the lifecycle z2ox interop
  (`tests/parity/lifecycle`): a live OpenZFS 2.4.4–built pool imports into
  OxideFS, `ofs fs stat` decodes mode/size/uid/gid correctly (d1 = zoid 2,
  layout 2, correct TOC), and `ofs fs read` returns byte-exact content
  (md5 == C-side md5). The C↔engine SA attr numbering is **identical** (C's
  `sa_legacy_attrs[]` + `zfs_attr_table` registration order == the engine's
  `SA_LEGACY_ATTRS` + `C_ZPL_DYNAMIC_ATTRS`) — the earlier
  "attr-number translation" theory for the `fs stat d1` defect was
  **disproved**; that defect was test-harness bugs (see
  `tests/parity/lifecycle/README.md` §"`fs stat d1` interop defect").

## 5. Status

| Item | Status |
|------|--------|
| W1 `sa/abi.rs` encodings + bswap + ZPL table | ✅ done (13/13 ABI tests) |
| W2 `SaOs` setup / teardown / enabled | ✅ done |
| W3 read path (`handle_get` / `lookup` / `size` / `sa_byteswap`) | ✅ done |
| W4 write path (`update` / `remove` / `sa_build_layouts` / registration) | ✅ done (bonus sized via `Objset::set_bonuslen`; per-region layouts) |
| W5 `sa/mod.rs` + `lib.rs` wiring | ✅ done |
| W6 tests (ABI + ZNODE + SA-bonus + spill + byteswap) | ✅ done (17/17 `sa::` tests) |
| W7 register P0.8 ✅ + boundary bullet | ✅ done (95 register P0.8 ✅ + DMU boundary bullet) |

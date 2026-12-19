# FINDINGS — Layer 9: ZVOL (volume) implementation

> Implementation record for `PLAN_LAYER_08_09_zpl_zvol.md` §4.5 / §7.2 in
> `oxidefs/crates/oxidefs-zfs`. Updated as decisions change; the per-piece
> status table at the bottom is the source of truth for what is done.
>
> Baseline (pre-change): `cargo test -p oxidefs-zfs` → **526 passed, 0
> failed** (plus 4 doc-tests). Final (all pieces done): **540 passed,
> 0 failed** (+3 DMU, +2 DSL, +1 dnode regression, +5 ZVOL; the scratch
> debug test was removed). `cargo check -p oxidefs-zfs --features no_std`
> is clean.

## 1. Model (verified against the substrate)

A **volume** is a DSL dataset plus one MOS data object:

```
pool (DmuSuperblock, one MOS objset = id 1)
├── name ZAP (MOS object 1):  full name → dsobj
├── dsobj (MOS object N):     block 0 = 768-byte dataset header + extras
│                              … + trailing `vol_obj: u64` (0 = filesystem)
│                              props: volsize, volblocksize, mountpoint="none"
└── vol_obj (MOS object N+1): dnode: dn_type = DMU_OT_ZVOL (23)
                              dn_dblksz = volblocksize   (per-dnode block size)
                              bonus   = 16 B LE {volsize, volblocksize}
                              dn_bonustype = DMU_OT_UINT64_OTHER (26)
                              data blocks (blkid 0,1,2,…) = the volume blocks
```

- **Read:** `blkid = offset / volblocksize`, `in_blk = offset % volblocksize`;
  a hole block reads as `volblocksize` zeros (DMU's existing `dn_dblksz`-
  sized hole read — the C `zvol_read` guarantee).
- **Write:** a partial block is read-modify-write (DMU writes whole blocks);
  a full block is written directly.
- **Reservation:** the *whole* `volsize` is reserved at create (PLAN §4.5):
  `volsize > space_available()` → `NoSpaceLeft`; at birth the dataset's
  `dd_used_bytes`/`ds_referenced_bytes` include `volsize` (C
  `dsl_dataset_diduse_space(ds, vsize)` → `zfs list` shows `used == volsize`).
  Actual blocks are still allocated lazily on write (C behavior: the
  reservation and the real allocation both count — safe over-approximation).

### Deviations from C (documented)

| # | C ZFS | This engine (MVP) |
|---|-------|-------------------|
| D1 | the volume's data **is** the dataset object (`ds_object`; one dnode holds both the dataset phys (bonus/SA) and the volume blocks) | **two** MOS objects: the dataset record object (`dsobj`, 4096-byte block 0, per this engine's custom dataset layout) + a separate volume data object (`vol_obj`), linked by a new trailing `vol_obj` field in the dataset's block-0 extras |
| D2 | bonus = SA layout (`sa_handle_phys_t` prefix + "ZVOL" slot layout) | **raw** 16-byte bonus `{volsize, volblocksize}` LE, `dn_bonustype = DMU_OT_UINT64_OTHER` (the engine has no `sa` module; `validate_attributes` forbids `DMU_OT_SA` + nonzero bonuslen, and the C SA pairing is the only alternative the MVP dnode accepts) |
| D3 | `volsize`/`volblocksize` read back from the dnode bonus | the **props** (`volsize`, `volblocksize` in `DslProps`, persisted in the dataset block-0 extras) are the authoritative source; the bonus is written for C-parity on-disk metadata. Nothing in the MVP parses the bonus back (pinned by the DMU round-trip tests) |
| D4 | C's default `volblocksize` is **pool-dependent**: `default_volblocksize` (cmd/zfs/zfs_main.c:1023-1025) — the `ZVOL_DEFAULT_BLOCKSIZE` = 16 KiB floor (include/sys/fs/zfs.h:1437) doubled while `2 * tgt <= spa_max_alloc`, **never** clamped to the request size | the `zvol::ZVOL_DEFAULT_VOLBLOCKSIZE` (128 KiB) constant is OX-legacy, **not** a C default — kept only because the engine tests pass it explicitly; the CLI default path now applies C's exact formula via `zvol::zvol_default_volblocksize(max_alloc)` over the pool's `spa_max_alloc` (O16 L4, `tests/parity/ops/o16_zvol.md`) |
| D5 | block-device surface (`losetup`, kmodule) | userspace read/write API only (`Volume::read`/`Volume::write`); the CLI/kmodule wiring is the K8 surface work (PLAN §4.5 "Surface") |

C-parity properties that **do** hold (PLAN §5): the volume data dnode's
`dn_datablkszsec == volblocksize`, hole-block-reads-as-zeros, and the
full-`volsize` reservation.

## 2. Substrate fixes made while landing Piece 2 (dnode)

**S1 — bonus/blkptr tail overlap (the root cause of the `write: Io`
crash).** The 448-byte dnode tail is a union: `BlkPtrRaw` is 128 bytes,
`DN_MAX_NBLKPTR = 3`, so `blkptr(i)` reads at fixed offsets `i*128` —
but `bonus()` occupies `tail[128..448]`, i.e. it **overlaps
`blkptr[1]` and `blkptr[2]`**. A bonus-holding dnode must therefore
expose only `blkptr[0]` in the tail; its data blocks must live in an
interior (level-1) block. The ZVOL crash was exactly this: a 16-byte
bonus `{volsize, volblocksize}` was misdecoded as a non-hole
`blkptr[1]` (`DVA.offset = volblocksize << SPA_MINBLOCKSHIFT(9)` — the
bogus 32 MiB offset, zero sizes, since the DVA encoding has no bias-1).
Fix (`dmu/dnode.rs`), no layout change, no format change:

- `Dnode::tail_nblkptr(bonuslen) -> u64`: `1` if `bonuslen > 0`, else
  `DN_MAX_NBLKPTR` (the cap on *valid* tail slots).
- `alloc_block_locked`: the one-level (direct) layout now requires
  `dn_bonuslen == 0` (bonus-holding dnodes always use the interior
  path); the top-slot bound uses the cap.
- `load_blocks`: the decoded top-slot count is capped by
  `tail_nblkptr(dn_bonuslen)` — the bonus bytes are never read as
  blkptrs.
- `dnode_sync`: `ntop` is capped the same way, so the on-disk phys
  never claims more tail slots than the cap allows.

Pinned by the new regression test
`dmu::dnode::tests::bonus_dnode_routes_blocks_through_interior`
(16-byte bonus + 4 data blocks → two-level tree, `dn_nblkptr == 1`,
`blkptr[0]` = the interior pointer, bonus intact, load round-trip).

**S2 — `DslPool::adopt_superblock(sb)` (`dsl/pool.rs`, `pub(crate)`)** —
seam for the zvol layer: after an `Objset` session over the pool's MOS,
the refreshed superblock (with the updated space map) is handed back
into the pool, because `zvol` cannot touch the private `sb` field. This
is what keeps `DslPool::used_space()` / `space_available()` accurate
across volume writes (previously the in-memory `pool.sb` went stale
after a MOS session — the "blocks are allocated" assertion in
destroy_volume_frees_the_vol_obj failed for exactly this reason, and
the same staleness would have corrupted `space_available()` checks
inside `Volume::write` after the first MOS session).

## 3. API surface

### DMU (`dmu/objset.rs`) — Piece 1
- `Objset::create_object(objid, dblksz, ot, bonustype, bonus, txg, arc, executor)`
  — allocate a dnode with a **per-dnode** block size + bonus and make it
  durable (dnode record → superblock). Empty object (no data blocks).
  Errors: `AlreadyExists`, `InvalidArgument` (bad dblksz/ot/bonus pairing),
  `NoSpaceLeft`.
- The existing `allocate_dnode` (objset-default block size,
  `PLAIN_FILE_CONTENTS`) now delegates to the generalized
  `allocate_dnode_full`.

### DSL (`dsl/*`) — Piece 2
- `DslDataset.vol_obj: u64` — 0 = filesystem, else the volume data object.
  Serialized as the **last** field of the block-0 extras (after the
  deadlist). Old-format blocks (no trailing u64) read as `vol_obj = 0` —
  the block is zero-padded, so the extension is backward-compatible.
- `KNOWN_PROPS` += `volsize`, `volblocksize` (both `Int`, default 0).
- `DslDataset::prop_type()` → `"volume"` when `vol_obj != 0` (C: `zfs list`
  shows `type=volume`); else `"filesystem"` (as before).
- `DslPool::create_volume(name, volsize, volblocksize, txg) -> OxideResult<u64>`
  (returns dsobj). Validates: name shape; `volsize != 0 && volsize %
  volblocksize == 0`; `volblocksize` power of two in
  `[MIN_BLKSIZE, SPA_MAXBLOCKSIZE]`; parent exists; `volsize <=
  space_available()`. Durable order: volume data object → dataset block 0 →
  name entry (last); rollback (map remove + `undirty_space`) on failure.
- `DslPool::free_dataset` also frees `vol_obj` when non-zero (before the
  dsobj — child before parent, C order).
- `DslPool::resolve_name` made `pub` (volume open/destroy need normalization).
- `pub(crate)` accessors `sb()` / `arc()` / `exec()` on `DslPool` (the
  zvol layer runs the same open→use→close dance over the pool's MOS).

### ZVOL (`zvol/`) — Piece 3
- `Volume { name, dsobj, volobj, volsize, volblocksize }`:
  - `Volume::create(pool: &mut DslPool, name, volsize, volblocksize, txg)`
    → `DslPool::create_volume` + re-open (the round-trip check).
  - `Volume::open(pool: &DslPool, name) -> OxideResult<Volume>`
    — `DatasetNotFound` if missing, `InvalidArgument` if the dataset is a
    filesystem (`vol_obj == 0`), `Corrupt` if the props lost their values.
  - `read(pool: &DslPool, offset, len, txg) -> OxideResult<Vec<u8>>`
    — `InvalidArgument` if `offset + len > volsize`; holes read as zeros.
  - `write(pool: &mut DslPool, offset, data, txg) -> OxideResult<()>`
    — `InvalidArgument` past the end; RMW at block boundaries; refreshes the
    pool's superblock after each MOS session.
  - `volsize()`, `volblocksize()`, `dsobj()`, `volobj()`,
    `used(pool)` (the dataset's `dd_used_bytes` — volsize + born blocks).
- `ZVOL_DEFAULT_VOLBLOCKSIZE: u64 = 128 * 1024`.
- Wired: `pub mod zvol;` in `src/lib.rs` + re-exports.
- **No ZIL integration** (PLAN §4.5: the data path is pure DMU; the volume
  is not mounted, so no itx vectors are registered).

## 4. Test matrix

| Piece | Test | Asserts |
|-------|------|---------|
| 1 (DMU) | `create_object_roundtrips_dblksz_and_bonus` | create w/ `dblksz=128KiB` + 16-byte bonus → close → reopen → `dblksz`, `dn_type`, `bonustype`, bonus bytes all survive |
| 1 (DMU) | `create_object_rejects_bad_attributes` | duplicate objid → `AlreadyExists`; non-power-of-2 dblksz → `InvalidArgument`; bonus/`bonustype` mismatch → `InvalidArgument` |
| 1 (DMU) | `create_object_writes_at_blocksize` | write a 128 KiB block to the object, read back byte-equal; a hole read returns `volblocksize` zeros |
| 1 (DMU) | `bonus_dnode_routes_blocks_through_interior` | **substrate regression (S1)**: bonus-holding dnode + 4 data blocks → two-level tree, `dn_nblkptr == 1`, `blkptr[0]` = interior pointer, bonus bytes intact, load round-trip |
| 2 (DSL) | `volume_dataset_roundtrip_preserves_vol_obj` | `vol_obj` + `volsize`/`volblocksize` props survive `header_bytes` → `from_block` byte-identically |
| 2 (DSL) | `create_volume_reserves_and_links` | ds exists; `type == "volume"`; `mountpoint == "none"`; `vol_obj != 0`; `used == volsize`; `space_available()` shrank by ≥ volsize |
| 2 (DSL) | `create_volume_validates` | `volsize % volblocksize != 0` → `InvalidArgument`; non-power-of-2 → `InvalidArgument`; bad parent → `DatasetNotFound`; duplicate → `AlreadyExists`; `volsize > free` → `NoSpaceLeft` |
| 2 (DSL) | `close_and_open_roundtrip_preserves_volume` | write → close → `DslPool::open` → volume still resolves, data still readable |
| 2 (DSL) | `destroy_volume_frees_the_vol_obj` | after destroy, the MOS object is gone and used space reclaimed |
| 3 (ZVOL) | `create_then_read_write_roundtrip` | create 1 MiB/64 KiB; write a pattern crossing block boundaries (RMW); read back byte-equal |
| 3 (ZVOL) | `sparse_read_is_zeros` | never-written tail reads as zeros |
| 3 (ZVOL) | `bounds_are_enforced` | read/write past `volsize` → `InvalidArgument` |
| 3 (ZVOL) | `open_rejects_a_filesystem` | `Volume::open` on a plain dataset → `InvalidArgument` |
| 3 (ZVOL) | `close_reopen_keeps_volume_data` | pool close/reopen → `Volume::open` → written data intact |

## 5. Piece status

| Piece | Status | Notes |
|-------|--------|-------|
| 1 — `Objset::create_object` + tests | **done** | signature: no `arc` (raw dnode-record I/O only); tests: round-trip / bad-attrs / blocksize write |
| 2 — DSL: `vol_obj` field, props, `create_volume`, `free_dataset` fix + tests | **done** | plus substrate fixes S1 (`tail_nblkptr` cap) and S2 (`adopt_superblock` seam) — §2 |
| 3 — `zvol` module + `lib.rs` wiring + tests | **done** | `zvol/mod.rs`: `Volume` create/open/read/write + `ZVOL_DEFAULT_VOLBLOCKSIZE`; 5 tests green; `no_std` check clean |

Full `cargo test -p oxidefs-zfs` after each piece: 526 → 529 → 539 →
**540** (all green), `cargo check -p oxidefs-zfs --features no_std` clean.

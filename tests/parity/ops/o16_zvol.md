# L0 — O16 `zvol` decision table — Phase 4 (2026-11-16)

> Part of the OxideFS ZFS parity program (see
> `99_PLAN_parity_ops_matrix.md`). O1–O15 are complete at L4 (O15 closed
> 2026-11-15). O16 is the **zvol (volume)** op: `zfs create -V -s` (the
> pool-aware default `volblocksize`, the round-up, the synthetic
> `refreservation`, the all-or-nothing ENOSPC), `zfs set volsize` (the
> gate order, the synthetic-`refreservation` tracking, the ENOSPC
> rollback), and the volume **data** surface (read / write /
> hole-reads-as-zeros / bounds / the whole-`volsize` reservation —
> already implemented + L4-pinned).
>
> **The two halves, up front:**
> * **The volume data surface** — ✅ **already implemented** + L4-pinned
>   (pre-existing, code-verified this session): `Volume::create` /
>   `open` / `read` / `write` in `zvol/mod.rs`, `DslPool::create_volume`
>   / `set_volsize` in `dsl/pool/create_ds.rs`, `Spa::create_volume` /
>   `set_refreservation` in `spa/access.rs`.
> * **The `create -V` / `set volsize` CLI contract** — the **genuine OX
>   gaps** found and **closed this session**: (a) the CLI's default
>   `volblocksize` was OX's **legacy 128 KiB constant**, not C's
>   pool-aware `default_volblocksize` (16 KiB floor, doubled on a large
>   pool, **never** clamped to the request) — a `create -V -s 300k` on a
>   512B-sector pool used to create a 128 KiB-block volume where C
>   creates a **16 KiB**-block one; (b) the create-time **synthetic
>   `refreservation`** (`zvol_volsize_to_reservation`) was never set on
>   the CLI path, and a `set volsize` did not track it (C
>   `zfs_add_synthetic_resv`) nor roll it back on ENOSPC (C's
>   `added_resv && errno == ENOSPC` cleanup); (c) the ENOSPC wordings
>   were non-C (`no space left on device` on create) and the
>   set-volsize ENOSPC was not carried through the C `refreservation`
>   aux at all.
>   Each is now C-exact + L4-pinned (unit + CLI).
>
> **What is still open:** the three **live-C gates** — L1 (volume
> dataset on-disk **byte-parity** against a golden C pool: the dataset
> record / props / `ZVOL_OBJ` dnode + bonus), L2 (real C `zfs create -V`
> / `zfs set volsize` on an OX pool — C reads the OX volume's props and
> data — + the C error texts with rc), L3 (OX import of a pool C created
> a volume on: the props, the synthetic resv, a C-written volume block
> read back by OX). These require a live OpenZFS kernel and are
> deliberately **not** run in a session with reboot/wedge risk. The L4
> pins close the **logic**; the live bars close the **bytes**.

## 0. C's authoritative path (O16)

### 0a. The path

**create:** `zfs_do_create` (cmd/zfs/zfs_main.c:1088, `ret = 1` at
:1099) → the volume branch (:1219-1251): `default_volblocksize`
(:1221) + the `P2ROUNDUP_TYPED` round-up (:1239) → the
`!noreserve` synthetic-resv branch (:1250-1278):
`zvol_volsize_to_reservation(zph, volsize, real_props)` (:1261) →
`zfs_create` → kernel `dsl_dataset_create` + the prop sets (the
`volsize` / `volblocksize` / `refreservation`) → `zvol_create`
(materializes `ZVOL_OBJ`).

**set:** `zfs_do_set` (zfs_main.c:4535, `ret = -1` → **255** at :4598)
→ `zfs_prop_set_list_flags` (libzfs_dataset.c:1752,
`errbuf = "cannot set property for '%s'"` :1765) →
`zfs_valid_proplist` (the gate, :1773; the volsize gate at :1509-1543;
the type gate `zfs_prop_valid_for_type` at :1194) → the `VOLSIZE`
element's `zfs_add_synthetic_resv` (:1780-1786 → :1603-1646) → a **single**
zcmd `ZFS_IOC_SET_PROP` → on error `zfs_setprop_error` (the aux) + the
`added_resv && errno == ENOSPC` **old-volsize restore** (:1871-1887).

**kernel:** `zvol_check_volsize` (module/zfs/zvol.c:286: zero → EINVAL,
multiple → EINVAL); `zvol_set_volsize` (zvol.c:339: readonly → EROFS +
the `zvol_check_volsize` gate **only — no ENOSPC gate**; a `set volsize`
ENOSPC comes from the synthetic `refreservation`'s
`dsl_dataset_set_refreservation_check`, dsl_dataset.c:4581-4589:
`delta > dsl_dir_space_available` → ENOSPC).

### 0b. The sizing (C-exact, re-verified)

| fact | source | value |
|------|--------|-------|
| default `volblocksize` | `zfs_main.c:1023-1025` (`default_volblocksize`, :993) | `tgt = ZVOL_DEFAULT_BLOCKSIZE; while (tgt * 2 <= asize) tgt *= 2;` — **never** clamped to the request |
| the floor | `include/sys/fs/zfs.h:1437` | `ZVOL_DEFAULT_BLOCKSIZE` = **16384** (16 KiB) |
| `asize` | `ZPOOL_CONFIG_MAX_ALLOC` (`spa_config.c`); `vdev_spa_set_alloc` (vdev.c:1593/2422) | the pool's `spa_max_alloc` = the max over its top vdevs of `vdev_get_min_alloc` — `1 << ashift` for every top kind OX builds (file / disk / mirror / RAID-Z all carry `vdev_op_min_alloc == NULL`, vdev_raidz.c:5489; only dRAID overrides — OX refuses dRAID) |
| create round-up | `zfs_main.c:1238-1247` | `volsize = P2ROUNDUP_TYPED(volsize, volblocksize, uint64_t)` when `volsize % volblocksize` |
| create refreservation | `zfs_main.c:1250-1278` | `!noreserve` only; `refreservation` (spa ≥ `SPA_VERSION_REFRESERVATION` = 9, zfs.h:650; else `reservation`); value = `zvol_volsize_to_reservation(zph, volsize, real_props)` with `ncopies` = the `copies` prop or **1** |
| reservation formula | `libzfs_dataset.c:5587-5631` | `nblocks = volsize / volblocksize`; `volsize = volsize_from_vdevs(zph, nblocks, volblocksize)` (the **identity** `nblocks * volblocksize` for non-RAID-Z / non-dRAID tops); `numdb = 7` (the metadnode L0-L6); while `nblocks > 1`: `nblocks += DNODES_PER_LEVEL - 1; nblocks /= DNODES_PER_LEVEL; numdb += nblocks`; `numdb *= MIN(SPA_DVAS_PER_BP, ncopies + 1)`; `volsize *= ncopies`; `numdb *= 1 << DN_MAX_INDBLKSHIFT`; `return volsize + numdb` |
| the constants | `dnode.h:71` `DN_MAX_INDBLKSHIFT` = 17 (128 KiB); `dnode.h:118` `DNODES_PER_LEVEL` = `1 << (17 - 7)` = 1024; `spa.h:361` `SPA_DVAS_PER_BP` = 3 | |

**The pin fixture worked through (a 512B-sector file vdev):**
`spa_max_alloc = 512` → `default_volblocksize(512) = 16384`
(16384 × 2 > 512 — the loop body never runs) → `307200` (300k) rounds up
to `311296` (19 × 16384) →
`zvol_volsize_to_reservation(311296, 16384, 1)`:
`nblocks 19 → volsize 311296`; `numdb 7 → (19+1023)/1024 = 1 → numdb 8`
`× MIN(3, 2) = 16 → × 131072 = 2097152` → **2408448** (rendered
`2.30M`). Grow to 524288: `nblocks 32` → same `numdb` 2097152 →
**2621440** (rendered `2.50M`).

**Registry types** (`module/zcommon/zfs_prop.c`): `volblocksize`
(`:641`, `PROP_ONETIME`, `ZFS_TYPE_VOLUME` only, default
`ZVOL_DEFAULT_BLOCKSIZE`); `volsize` (`:696`,
`ZFS_TYPE_SNAPSHOT | ZFS_TYPE_VOLUME`); `refreservation` (`:702`,
`ZFS_TYPE_FILESYSTEM | ZFS_TYPE_VOLUME`). A **filesystem** therefore
fails the `volsize` type gate (`zfs_prop_valid_for_type`, zfs_prop.c:914,
via libzfs_dataset.c:1194) — `does not apply to datasets of this type`.

### 0c. The `set volsize` gates (the CLI-visible order)

`zfs_valid_proplist` (libzfs_dataset.c:1509-1543), the
`type == ZFS_TYPE_VOLUME` branch, in **this** order:

1. **multiple** — `intval % blocksize != 0` → aux
   `'volsize' must be a multiple of volume block size (%s)` where the
   block size is rendered by `zfs_nicebytes` (**`16K`** for 16384),
   `EZFS_BADPROP`;
2. **zero** — `intval == 0` → aux `'volsize' cannot be zero`,
   `EZFS_BADPROP`.

(The kernel `zvol_check_volsize` order is zero-first / multiple-second —
zvol.c:286-294 — but both map to EINVAL and the CLI-visible order is
the libzfs one above; C's CLI rejects before the kernel is consulted.
OX follows the libzfs order.)

Earlier generic gates (all `cannot set property for '<ds>'`, exit 255):
the **type** gate (`:1194`, `EZFS_PROPTYPE`), the **numeric** decode
(`zfs_nicestrtonum` fail — `bad numeric value '<raw>'`,
libzfs_util.c:1685), the read-only / nonexistent-dataset paths.

### 0d. The synthetic `refreservation` tracking + rollback

`zfs_add_synthetic_resv` (libzfs_dataset.c:1603-1646), run for the
`VOLSIZE` element in `zfs_prop_set_list_flags` (:1780-1786):

- if the current `refreservation` **equals** the synthetic
  `zvol_volsize_to_reservation(old_volsize)` and the caller did **not**
  also set the resv prop → the set **also** sets
  `resv = zvol_volsize_to_reservation(new_volsize)` (returns 1 →
  `added_resv`) — the resv **tracks** the volsize;
- a user-set `refreservation` (≠ the old synthetic) → returns 0, the resv
  is **left alone**.

**The ENOSPC rollback** (`added_resv && errno == ENOSPC`,
libzfs_dataset.c:1871-1887): the reservation didn't fit (C
`dsl_dataset_set_refreservation_check`, dsl_dataset.c:4581-4589) → the
whole set failed → C restores the **old `volsize`** (a second
`ZFS_IOC_SET_PROP`), then reports the error **through the
`refreservation` prop** — `zfs_setprop_error` → the reservation aux.

### 0e. The error matrix (wording + exit code)

| situation | C code path | C text (quoted name) | rc |
|-----------|-------------|----------------------|----|
| `create -V` ENOSPC | `zfs_standard_error` → `EZFS_NOSPC` (libzfs_util.c:461-464, **no aux**; the wording at :168) | `cannot create '<n>': out of space` | **1** (`zfs_do_create` `ret = 1`, zfs_main.c:1099) |
| `set volsize` ENOSPC | `zfs_setprop_error` → `EZFS_PROPSPACE`, the RESERVATION/REFRESERVATION aux (libzfs_util.c:551-556) | `cannot set property for '<n>': size is greater than available space` | **255** (`zfs_do_set` `ret = -1`, zfs_main.c:4598) |
| `set volsize` on a filesystem | `EZFS_PROPTYPE` (libzfs_dataset.c:1194) | `cannot set property for '<n>': 'volsize' does not apply to datasets of this type` | 255 |
| `set volsize` non-multiple | `EZFS_BADPROP` + aux (libzfs_dataset.c:1518-1528) | `cannot set property for '<n>': 'volsize' must be a multiple of volume block size (16K)` | 255 |
| `set volsize` zero | `EZFS_BADPROP` + aux (:1530-1538) | `cannot set property for '<n>': 'volsize' cannot be zero` | 255 |
| `set volsize` bad numeric | `zfs_nicestrtonum` (libzfs_util.c:1685) | `cannot set property for '<n>': bad numeric value '<raw>'` | 255 |
| any verb on a missing dataset | `ENOENT` → `EZFS_NOENT` + aux | `cannot open '<n>': dataset does not exist` | 1 |

**Key invariants:**

1. The **create** ENOSPC wording is the **generic** `out of space`
   (`EZFS_NOSPC`, no aux) — **not** the reservation aux.
2. The **set volsize** ENOSPC wording is the **reservation** aux
   (`size is greater than available space`) — C reports the error
   *against the `refreservation` prop* (`zfs_setprop_error` dispatch,
   libzfs_util.c:551-556), **not** as a generic ENOSPC. (The prior
   session handoff's "set volsize ENOSPC → `out of space`" was **wrong**
   — see §3.)
3. Both ENOSPC paths are **all-or-nothing**: a failed create leaves no
   volume behind; a failed `set volsize` restores the old `volsize`
   (and thus the old synthetic resv).
4. `volsize` is always a multiple of `volblocksize` (the round-up + the
   gate), and `volblocksize` is `PROP_ONETIME` (C refuses to change it
   post-create — OX's `set volblocksize` refusal is the O9 surface).
5. The `refreservation` **renders** in the nicenum family (`2.30M` /
   `2.50M`) while `volsize` / `volblocksize` render raw — OX's
   established `-p`-style default `get` surface (the O9 D1 rendering
   note).

## 1. OX's current state (code-verified)

| concern | OX site | behavior |
|---------|---------|----------|
| default `volblocksize` | `crates/oxidefs-zfs/src/zvol/mod.rs` `zvol_default_volblocksize` (:70) | the C `default_volblocksize` loop exactly: `16384` floor, doubled while `2 * tgt <= max_alloc`, saturating (no panic on `u64::MAX`); **never** clamped to the request |
| pool `max_alloc` | `crates/oxidefs-zfs/src/spa/access.rs` `Spa::max_alloc` (:91) | the max over the root's top vdevs of `1 << ashift`, floor 512 (`SPA_MINBLOCKSIZE`) — the C `spa_max_alloc` surface; **this session:** fixed the off-by-one into the flat vdev table (the `children` ids are 1-based; the prior `vdevs[id]` indexed out of bounds and **panicked** — see §3) |
| reservation math | `zvol/mod.rs` `zvol_volsize_to_reservation` (:101) | the C formula over the identity `volsize_from_vdevs` path: `nblocks`, the L0-L6 + indirect dnode count (`DNODES_PER_LEVEL` 1024), `numdb *= MIN(3, ncopies+1)`, `volsize *= ncopies`, `numdb <<= 17` |
| create (SPA pool) | `commands/ofs/src/create.rs` :173-201 | `max_alloc = pool.spa.max_alloc()` → `volume_size_and_blocksize` (the C default + `div_ceil` round-up, :65-68) → `create_volume` → `set_refreservation(zvol_volsize_to_reservation(size, vbs, 1))`; on the resv failure → `destroy_dataset` + `sync` (the all-or-nothing rollback) |
| create (engine pool) | `create.rs` :251-271 | the same, with `max_alloc = 512` (the C file-vdev sector size) and the `destroy_dataset` rollback |
| `Spa::set_refreservation` | `spa/access.rs` :177 | name → `dsobj` → `dsl::prop_set_refreservation` (`dsl/prop.rs:1866`; `value > space_available()` → `NoSpaceLeft`) |
| engine facade | `crates/oxidefs-server/src/engine/anypool.rs` `create_volume` / `set_refreservation` (:268) / `set_volsize` (:286) | the same DSL calls on the engine pool |
| DSL create | `dsl/pool/create_ds.rs` `create_volume` (:392) | the whole `volsize` reserved up front (`volsize > space_available()` → `NoSpaceLeft`, :427-431); volume data object → dataset record → name entry, the rollback on failure |
| DSL set volsize | `create_ds.rs` `set_volsize` (:795) | the volume-only / non-zero / multiple gate; a grow's **delta** must fit (`delta > space_available()` → `NoSpaceLeft`, :821-823 — C's `size is greater than available space`); a shrink frees the delta; the ancestor dirs' `usedchild` roll-up |
| `set volsize` CLI | `commands/ofs/src/get_set/set.rs` :121-218 | the gates in C's order (fs-type → bad-numeric → multiple → zero, all `cannot set property for '<ds>'` rc 255); the **synthetic-resv tracking**: capture `old_volsize` / `old_refresv` before the set — if `old_refresv == synthetic(old_volsize)` → `set_refreservation(synthetic(new_volsize))` (C `zfs_add_synthetic_resv`); on the resv ENOSPC → **restore the old `volsize`** + the reservation aux rc 255 (C `added_resv && errno == ENOSPC` cleanup) |
| error wording | `crates/oxidefs-server/src/engine/zpl.rs` `error_message` `NoSpaceLeft` arm (:412) | `cannot {op} '{name}': out of space` (the C `EZFS_NOSPC`, libzfs_util.c:168) — **this session:** added (previously `NoSpaceLeft` fell into the `other` arm → `no space left on device`) |
| **L4 pins (sizing, unit)** | `zvol/mod.rs` (4) | `default_volblocksize_follows_c_spa_max_alloc`, `reservation_pins_c_300k_triple`, `reservation_math_matches_c_formula`, `reservation_never_undercounts_a_whole_volume` |
| **L4 pins (DSL, unit)** | `dsl/pool/tests/volumes.rs` (7) | the `create_volume` gates + reservation, the `set_volsize` delta gate + shrink (pre-existing) |
| **L4 pins (CLI)** | `commands/ofs/tests/volumes.rs` (5, **new this session**) | `create_volume_sizing_and_refresv`, `set_volsize_gates`, `set_volsize_grow_shrink_roundtrip`, `create_volume_enospc`, `set_volsize_enospc` |
| **L4 pins (data, unit)** | `zvol/mod.rs` (5) | `create_then_read_write_roundtrip`, `sparse_read_is_zeros`, `bounds_are_enforced`, `open_rejects_a_filesystem`, `close_reopen_keeps_volume_data` |

## 2. DELTA clusters (D1–D7)

D1–D5 are **✅ PARITY on code** (the data surface pre-existing; the CLI
contract closed this session, each L4-pinned). D6 and D7 are
**⚠️ accepted-MVP / documented deltas**.

### D1 — create sizing: the pool-aware default `volblocksize` + round-up  ✅ PARITY

C `default_volblocksize` (zfs_main.c:993-1025) is **pool-aware** — the
`16 KiB` floor doubled on the pool's `spa_max_alloc`, **never** clamped
to the request — and `zfs_main.c:1239` rounds the request **up** to a
multiple of it. OX `zvol_default_volblocksize` (zvol/mod.rs:70) is the
exact loop (saturating, no-panic), over `Spa::max_alloc`
(spa/access.rs:91 — the C `spa_max_alloc` surface) for SPA pools and the
C file-vdev `512` for engine pools (create.rs:257-259); the round-up is
`div_ceil` (create.rs:67). A `300k` create on a 512B-sector pool is
C-exact: `volsize 311296`, `volblocksize 16384` — **pinned** by
`reservation_pins_c_300k_triple` (unit) + `create_volume_sizing_and_refresv`
(CLI, including the raw `311296` / `16384` get-values and `type=volume`).

### D2 — the create-time synthetic `refreservation`  ✅ PARITY

C sets the `refreservation` in the **same create** (zfs_main.c:1250-1278,
`!noreserve` only; `SPA_VERSION_REFRESERVATION` ≥ 9 → the
`refreservation` prop) to `zvol_volsize_to_reservation(volsize,
ncopies=1)` — the volume data plus the dnode tree's metadata blocks. OX
`create.rs` sets it after `create_volume` (SPA :192, engine :263),
**all-or-nothing**: a resv that doesn't fit fails the whole create —
`destroy_dataset` + `sync` leave no volume behind (the C create's
single-transaction atomicity, O11-class refuse-never-corrupt). **Pinned**
by `create_volume_sizing_and_refresv` (the `2.30M` resv on a 311296
volume) + `create_volume_enospc` (a 1g create on a 64 MiB pool: `out of
space` rc 1, **no** `spapool/big` left behind — the
`cannot open 'spapool/big': dataset does not exist` follow-up).

### D3 — `set volsize`: the gates + the synthetic-resv tracking + ENOSPC rollback  ✅ PARITY

C's gate order (multiple, then zero — §0c) is carried byte-exact
(including the `zfs_nicebytes` `16K` render) in `set.rs` :162-176; a
filesystem is the `does not apply to datasets of this type` refusal
(:129-135). The **synthetic-resv tracking** (C `zfs_add_synthetic_resv`,
libzfs_dataset.c:1603-1646) is closed at `set.rs` :200-214: a
`refreservation` that was still the create-time synthetic value
**tracks** the new `volsize` (a grow to `512k` → `2.50M`), a user-set
resv is left alone (C's early return). The **ENOSPC rollback** (C
`added_resv && errno == ENOSPC`, :1871-1887) is closed at `set.rs`
:204-213 + `:177-194`: the old `volsize` is restored, then the
**reservation aux** is reported rc 255. **Pinned** by
`set_volsize_gates` (the four rc-255 byte-exact refusals),
`set_volsize_grow_shrink_roundtrip` (the `524288`/`2.50M` grow and the
`311296`/`2.30M` shrink-back), `set_volsize_enospc` (the `size is
greater than available space` + the restored `311296`).

### D4 — the error wording + exit codes  ✅ PARITY

The create ENOSPC is the C generic `out of space` (`EZFS_NOSPC`,
libzfs_util.c:168, no aux) rc **1** — closed this session in
`zpl.rs:412` (the `NoSpaceLeft` arm; previously the generic `other`
render → `no space left on device`); the set-volsize ENOSPC is the C
reservation aux `size is greater than available space` (`EZFS_PROPSPACE`,
:551-556) rc **255** — carried in `set.rs` (`:183-189` the volsize-gate
path, `:209-213` the resv-rollback path). **Pinned** by
`create_volume_enospc` (create, rc 1) + `set_volsize_enospc` (set,
rc 255, the reservation aux — **not** the generic `out of space`).

### D5 — the volume data surface  ✅ PARITY (pre-existing)

The volume's data is the MOS object `vol_obj` (FINDINGS D1 — a
two-object model vs C's single `ds_object`, accepted MVP): the dnode
whose `dblksz == volblocksize` blocks are the volume blocks. Reads of an
unwritten block return `volblocksize` zeros (the C `zvol_read`
guarantee), a read/write past `volsize` is refused (C
`zvol_read`/`zvol_write` bounds), the **whole** `volsize` is reserved at
create (C `dsl_dataset_diduse_space` at `zvol_create`) and a `set
volsize` grow charges only the delta (C `zvol_update_volsize` + the
`dmu_free_long_range` truncation on a shrink — OX's shrink frees the
delta's space, `create_ds.rs:826-833`). **Pinned** by the 5 `zvol/mod.rs`
data pins + the 7 `dsl/pool/tests/volumes.rs` DSL pins.

### D6 — `volsize_from_vdevs` RAID-Z / dRAID scaling + `copies > 1`  ⚠️ accepted MVP

C `zvol_volsize_to_reservation` scales the data size by the vdev
geometry (`volsize_from_vdevs`, libzfs_dataset.c:5457-5570 — RAID-Z /
dRAID stripe math) and by `ncopies` (`numdb *= MIN(3, ncopies+1)`,
`volsize *= ncopies`). OX takes the **identity** data size (documented
on `zvol_volsize_to_reservation`, zvol/mod.rs:97-99) and computes
`ncopies = 1` (the C create-time / set-time props lists carry no
`copies`, so C's own CLI path is `ncopies == 1` — OX is C-exact **for
the CLI surface**; a `copies > 1` dataset's synthetic resv is the
accepted delta). The `ZVOL_DEFAULT_VOLBLOCKSIZE` 128 KiB constant is
kept as the OX-legacy **engine** default (engine tests pass it
explicitly) — **not** the C default (D1; the FINDINGS D4 row was
corrected this session).

### D7 — the C surface OX does not model  ⚠️ accepted MVP

Documented, not gaps to "fix": the **`-s` (noreserve)** flag (C
zfs_main.c:1250 — OX's `create -V` always sets the synthetic resv; C
`-s` skips it); the **block-device** surface (`losetup` / kmodule —
FINDINGS D5; OX's read/write API is the surface, the device wiring is
the K8 work); the **`ZVOL_ZAP` size ZAP** + the `udev` "change" event
(C `zvol_update_volsize`, zvol.c:304-332; OX's `volsize` prop is the
authoritative source — FINDINGS D3); the **single-object** on-disk model
(C `ZVOL_OBJ` is the dataset's own object; OX's two-object model —
FINDINGS D1, the L1 byte-parity bar); the **`zvolthreading`** Klaras
property (the registry :647 — out of OX's surface); the `volsize`
`PROP_ONETIME` `volblocksize` is enforced by the O9 `set` surface (the
`invalid property` / read-only refusal — pre-existing).

## 3. Corrections to prior pins (this session)

- **The CLI's default `volblocksize` was OX-legacy 128 KiB, not C's
  pool-aware default.** The prior CLI path (and the FINDINGS D4 row)
  carried `ZVOL_DEFAULT_VOLBLOCKSIZE` (128 KiB) as if it were C's
  default; C's default is **pool-dependent** — `default_volblocksize`
  (zfs_main.c:1023-1025) over `spa_max_alloc`, the `16 KiB` floor
  (zfs.h:1437), doubled while `2 * tgt <= max_alloc`, **never clamped**.
  Closed: `zvol::zvol_default_volblocksize` (the exact loop) +
  `Spa::max_alloc` (the C surface) + the `create.rs` both-branch wiring.
  The FINDINGS D4 row was corrected to say exactly this. **Pinned** by
  `default_volblocksize_follows_c_spa_max_alloc` (unit: `max_alloc 512 →
  16384`, `4096 → 8192`, `1<<62 → 1<<62`, `u64::MAX → u64::MAX` — no
  panic) + `create_volume_sizing_and_refresv` (CLI: `16384` on the
  512B-sector pool).
- **The create-time `refreservation` was missing on the CLI path.** C
  sets it in the create (zfs_main.c:1250-1278) to
  `zvol_volsize_to_reservation`; OX's CLI created the volume **without**
  it, and a `set volsize` did not track it. Closed: the
  `create.rs` both-branch `set_refreservation` (all-or-nothing
  rollback) + the `set.rs` `zfs_add_synthetic_resv` tracking + ENOSPC
  rollback. **Pinned** by `create_volume_sizing_and_refresv` (`2.30M`),
  `set_volsize_grow_shrink_roundtrip` (`2.50M` / back to `2.30M`),
  `create_volume_enospc` (no volume left), `set_volsize_enospc`
  (restored `311296`).
- **The `set volsize` ENOSPC wording is `size is greater than available
  space`, NOT `out of space`.** The prior session's handoff "corrections"
  claimed the set-volsize ENOSPC → `out of space`; **that was wrong.** C
  reports the set-volsize ENOSPC **against the `refreservation` prop**
  (C `zfs_setprop_error`, libzfs_util.c:551-556) → the reservation aux.
  The pre-existing `set.rs` wording was **already correct** and needed
  no change; only the **create** path needed the generic `out of space`.
  **Pinned** by `set_volsize_enospc` (byte-exact, rc 255).
- **The create ENOSPC wording is `out of space`, NOT "no space left on
  device".** OX's `error_message` had no `NoSpaceLeft` arm — it fell
  into the generic `other` render. Closed: the explicit `zpl.rs:412`
  arm (`cannot {op} '{name}': out of space`, the C `EZFS_NOSPC`
  libzfs_util.c:168). **Pinned** by `create_volume_enospc` (byte-exact,
  rc 1). No existing pin depended on the old wording (verified against
  the full `ofs` suite — all green).
- **`Spa::max_alloc` was an out-of-bounds panic.** The flat vdev table's
  `children` ids are **1-based** (the known-correct `status()` at
  spa/access.rs:19-21 does `children[0].get() as usize - 1`), but
  `max_alloc` indexed `vdevs[top.get() as usize]` — for a single-file-vdev
  pool (`vdevs[0]` root `children [2]`, `vdevs[1]` the file vdev) the
  child id `2` referred to `vdevs[1]` but the code indexed `vdevs[2]` →
  **index out of bounds** (the prior "all green" never exercised
  `create -V` through an SPA pool at the CLI level). Closed: the `- 1`
  (access.rs:97) + the comment. **Pinned** by the full `volumes.rs`
  suite (every test drives the SPA branch).
- The O16 C paths were re-verified against the oracle this session
  (`default_volblocksize` zfs_main.c:993/1023-1025 + the create branch
  :1219-1278; `zvol_volsize_to_reservation` libzfs_dataset.c:5587-5631 +
  `zfs_add_synthetic_resv` :1603-1646 + the volsize gate :1509-1543 + the
  ENOSPC rollback :1871-1887; `zvol_check_volsize` / `zvol_set_volsize`
  zvol.c:286/339 (no ENOSPC gate); `dsl_dataset_set_refreservation_check`
  ENOSPC dsl_dataset.c:4581-4589; the wordings libzfs_util.c:168/461-464/
  551-556 + libzfs_dataset.c:1194/1685; the `volsize` / `volblocksize` /
  `refreservation` registry types zfs_prop.c:641/696/702; the exit codes
  zfs_main.c:1099 (`create` → 1) / :4598 (`set` → -1 → 255)).

## 4. Close order — Phase 4 (zvol) — L4 ✅ PASS / L1–L3 ⏳ pending (live C)

### L4 — the logic bar — ✅ PASS

The O16 logic (the create sizing + reservation, the set-volsize gate +
synthetic-resv tracking + ENOSPC rollback, the error wordings + exit
codes, the pre-existing data surface) is fully L4-pinned and green
(oxidefs-zfs **1385** / 0, oxidefs-server **159** / 0, `ofs` all 16
suites green this session):

| surface | L4 pin | status |
|---------|--------|--------|
| default `volblocksize` (pool-aware, no clamp, no-panic) | `zvol/mod.rs` × 1 (`default_volblocksize_follows_c_spa_max_alloc`) | ✅ (new) |
| reservation math (the 300k triple + the formula + the undercount) | `zvol/mod.rs` × 3 | ✅ (new) |
| create sizing + `refreservation` + `type=volume` (SPA pool, CLI) | CLI × 1 (`create_volume_sizing_and_refresv`) | ✅ (new) |
| the `set volsize` gates (fs-type / multiple / zero / bad-numeric, byte-exact rc 255) | CLI × 1 (`set_volsize_gates`) | ✅ (new) |
| the synthetic-resv grow/shrink tracking (`2.50M` / back to `2.30M`) | CLI × 1 (`set_volsize_grow_shrink_roundtrip`) | ✅ (new) |
| the create ENOSPC all-or-nothing (`out of space` rc 1, no volume left) | CLI × 1 (`create_volume_enospc`) | ✅ (new) |
| the set-volsize ENOSPC (`size is greater than available space` rc 255, restored `volsize`) | CLI × 1 (`set_volsize_enospc`) | ✅ (new) |
| the `NoSpaceLeft` → `out of space` `error_message` arm | `engine/zpl.rs` (covered by the CLI pins) | ✅ (new) |
| the volume data surface (read/write/hole/bounds/round-trip) | `zvol/mod.rs` × 5 (pre-existing) | ✅ |
| the DSL create/set-volsize gates + reservation | `dsl/pool/tests/volumes.rs` × 7 (pre-existing) | ✅ |

### L1 / L2 / L3 — the live-C bars — ⏳ pending

These require a live OpenZFS kernel (the Wedge discipline in `99_PLAN`
forbids running them with reboot risk). Each is **logic-ready** (D1–D5
are ✅ parity on code, D6/D7 are documented deltas), so the live bars
only verify the **bytes** and the C↔OX interop against a real C pool:

- **L1** — the volume dataset on-disk **byte-parity** on a golden C
  pool: the dataset record (the `vol_obj` link / the `volsize` /
  `volblocksize` / `refreservation` props), the `ZVOL_OBJ` dnode
  (`dn_datablkszsec`, the bonus `{volsize, volblocksize}`), the
  `ZVOL_ZAP` size entry — diffed against a C-created volume of the same
  size.
- **L2** — real C `zfs create -V -s` / `zfs set volsize` on an OX pool
  (C reading + writing the OX volume's props and data — the deep reader
  exercise) + the four error matrices against C: rc + the C-exact
  wordings (the `out of space` / `size is greater than available space` /
  the gate auxs), dmesg clean.
- **L3** — a pool C created a volume on → OX import: the `volsize` /
  `volblocksize` / `refreservation` surface, a C-written volume block
  read back byte-identical by OX `Volume::read`, and an OX
  `set volsize` grow/shrink on the C-created volume.

## 5. Status roll-up

- **Create sizing + reservation (the pool-aware `volblocksize`, the
  round-up, the synthetic `refreservation`, the all-or-nothing ENOSPC)**:
  ✅ parity on code + L4 pins (closed this session).
- **`set volsize` (the gate order, the synthetic-resv tracking, the
  ENOSPC rollback)**: ✅ parity on code + L4 pins (closed this session).
- **Error wordings + exit codes** (`out of space` create rc 1 / the
  reservation aux set rc 255 / the gate auxs / the `type=volume`
  surface): ✅ parity on code + L4 pins (closed this session).
- **Volume data surface** (read/write/hole/bounds/whole-`volsize`
  reservation): ✅ parity on code + L4 pins (pre-existing).
- **Accepted-class notes** (documented, not gaps to "fix"): the
  identity `volsize_from_vdevs` (the RAID-Z / dRAID scaling — D6), the
  `ncopies == 1` (D6), the `-s` noreserve flag + the block-device
  surface + the `ZVOL_ZAP` / udev event + the single-object on-disk
  model + the `zvolthreading` Klaras prop (D7), the
  `ZVOL_DEFAULT_VOLBLOCKSIZE` 128 KiB constant kept as the OX-legacy
  **engine** default (not the C default — D1/D6, the FINDINGS D4 row
  corrected).
- **Decision table (L0)**: ✅ this file.
- **L1 / L2 / L3 (live-C byte bars)**: ⏳ pending — logic-ready, awaiting a
  live OpenZFS kernel (Wedge discipline).

**O16 is green at L4 (logic).** The three live-C bars are the remaining
Phase 4 work and are deliberately deferred to a supervised C session.

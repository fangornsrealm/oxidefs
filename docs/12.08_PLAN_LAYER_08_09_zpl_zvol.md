# Layer 8 — ZPL (POSIX) & Layer 9 — ZVOL (volume): the two dataset surfaces

> One of the 9 layer plans in the ZFS-compatible engine (`PLAN_LAYERS.md`).
> **Build order:** 8 and 9 of 9 — the two topmost surfaces, and they are
> **independent of each other** (both mount a dataset; neither depends on the
> other). **Depends on:** DSL (Layer 7 — the dataset it mounts, its name
> map, props, and the sync engine), DMU (Layer 4 — the objset / dnode /
> dbuf / tx it stores over), ZAP (Layer 5 — directory name tables), ZIL
> (Layer 6 — intent-log commit + crash replay), ARC (Layer 3 — the cache
> the data path calls), and the ZIO/SPA floor (Layers 1–2).
> **Depended on by:** nothing in the engine (these are the top of the
> stack); they are consumed by the **FUSE/CLI front-end** (K4) and the
> **ioctl boundary** (K0/K1).
> **K-phase gate(s) this unblocks:** K4 **D01–D04** (dataset
> create/list/destroy/mount+I/O) for ZPL; ZVOL is **out of the MVP core**
> (K4 §1.2: `-V` returns `ENOSUP` with the same error text as OpenZFS;
> K8 hardens that `ENOSUP` parity).
>
> **Scope lens (single + mirror):** both surfaces are **vdev-transparent** —
> they address `(object, block)` in a dataset objset and never touch the
> single/mirror tree directly; that is the SPA layer's job (Layer 2). The
> single/mirror-relevant parts here are only (a) **space accounting** — the
> usable free space is bounded by the *smallest mirror leg*, so `statfs` /
> write-`ENOSPC` must honor the min-leg capacity; (b) **durability** — the
> fsync/O_SYNC guarantee rides on the ZIL commit + the DMU commit ordering
> (data → interior → dnode → superblock) that the SPA txg makes durable
> before the label commit; and (c) the **hole-reads-as-zeros** and
> **checksum** invariants on every read.
>
> **Status of this file:** it covers **Layer 8 (ZPL)** in detail and
> **Layer 9 (ZVOL)** in detail. Both live in `oxidefs-zfs`; ZPL is the MVP
> surface (K4), ZVOL is **optional for now** (deferred; `ENOSUP` parity
> until enabled). §7 is the explicit "optional-for-now + dependencies" cut
> the task calls for.

---

## 0. Current implementation status (as of this revision)

> Status of `oxidefs-zfs` against this plan, verified by reading the tree.

| Plan item (§) | Status | Where | Notes |
|---|---|---|---|
| ZPL on-disk records (object map, `Fuid`/`ZnodePhys`/`ZnodeRecord`/`ZfsHeader`/`Zstat`/`ZstatFs`) | **Done** | `crates/oxidefs-zfs/src/zfsfs/abi.rs` (535 L) | Byte-pinned with golden-offset / round-trip / byteswap-involution tests. Declares the 5-object map (obj 1 znode table, obj 2 root ZAP, obj 3 header, obj 4 fuid table, `≥5` files/dirs). |
| ZPL module wiring | **Done** | `crates/oxidefs-zfs/src/zfsfs/mod.rs`; `src/lib.rs` | `mod.rs` declares `pub mod abi;` + `pub mod fs;` and re-exports `fs::{Zfs, Znode}`; **`lib.rs` declares `pub mod zfsfs;`**, so the module is in the crate graph and its tests run under `cargo test -p oxidefs-zfs`. |
| ZPL **engine** (`Zfs`, `Znode`, VFS ops, ZIL itx builders, replay vectors) | **Done** | `crates/oxidefs-zfs/src/zfsfs/fs.rs` | The primary Layer-8 deliverable: `Zfs::init/mount/create/mkdir/unlink/rmdir/rename/write/read/truncate/setattr/readdir/getattr/statfs`, the `GetWriteData` + `Replay` vectors, and per-op **crash-replay effect-holds tests** (`{create,mkdir,unlink,rename,truncate,setattr}_then_crash_reopen_effect_holds`). |
| ZIL (commit/replay/claim + `GetWriteData`/`Replay` traits) | **Done** | `crates/oxidefs-zfs/src/zil/` | `Zilog::commit` (synchronous, single-threaded, durable before return), `Zilog::replay`, `suspend`/`resume`, `crash_clean`; the `GetWriteData` and `Replay` callback traits that ZPL/ZVOL register their vectors against. All `TX_*` itx types (`TX_CREATE`, `TX_MKDIR`, `TX_REMOVE`, `TX_RENAME`, `TX_RMDIR`, `TX_SETATTR`, `TX_TRUNCATE`, `TX_WRITE`, `TX_LINK`, `TX_SYMLINK`, plus the deferred `TX_ACL`/`TX_MKXATTR`/`TX_SETSAXATTR`) are present in `zil::abi`. |
| DMU substrate (`DmuSuperblock`, `Objset`, `Dnode`, `Tx`) | **Done (MVP, self-contained)** | `crates/oxidefs-zfs/src/dmu/`, `bptree/` | `Objset::create/open/close/write/read/free_object/next_object/space`; `Dnode` capped at **two levels** (`MAX_NLEVELS = 2`, ≤ 96 data blocks); **not yet** ZFS-compatible on-disk (custom `DmuSuperblock`, not `dmu_objset_phys_t`); no `sa` module. |
| ZAP (name tables) | **Done** | `crates/oxidefs-zfs/src/zap/` | `Zap::create/open/close`, `add/update/remove/lookup/contains/increment`, `cursor_init`, `get_stats`; micro + fat. |
| DSL (the dataset layer) | **Done (MVP)** | `crates/oxidefs-zfs/src/dsl/` | `DslPool::create/open/close/create_dataset/destroy_dataset/sync_task/space_available/willuse_space/next_guid`; `DslDataset` (hold/rele refcounts, block-born/kill/remapped hooks, snapname seams); `DslProps`; `Deadlist`; `userhold`. |
| FUSE / CLI front-end | **Done (rewired)** | `crates/oxidefs-server/src/engine.rs`; `commands/ofs/src/main.rs` | The data plane re-exports `oxidefs_zfs::zfsfs::{Zfs, ZFS_ROOT_OBJECT}` and drives D04 I/O through the engine via `zpl_create`/`zpl_mount` (no longer the in-memory `oxidefs-safe` registry). |
| ZVOL (Layer 9) | **Done (beyond the original MVP)** | `crates/oxidefs-zfs/src/zvol/mod.rs` | `Volume::create/open/read/write` over a MOS `vol_obj` (`volsize`/`volblocksize` props as the authoritative size source); pure-DMU data path (no ZIL itx). |
| D01–D04 parity harness (live OpenZFS + engine) | **Done** | `tests/parity/` (`run.sh`, `d01_create.sh`, `d02_list.sh`, `d03_destroy.sh`, `d04_mount_io.sh`, `lib.sh`) | `make parity` drives the same scripts on both backends (2026-09-17): D01–D04 PASS on live OpenZFS and on the engine; I01/I02 self-skip (K8 prerequisites — §6 item 4). |

**Bottom line:** the ZPL **records**, the **engine** (`fs.rs`), and the
**module wiring** are all in place and tested (`pub mod zfsfs;` is wired into
`lib.rs`; the `oxidefs-zfs` lib suite is green), and the **front-end**
(`oxidefs-fuse` / `ofs`) drives D04 I/O through the engine. The D04
crash-replay corruption (a `DmuSpace::alloc` split-path double-allocation,
plus a `TX_REMOVE`/`TX_RMDIR` replay that failed to free the zoid) is fixed
and covered by per-op effect-holds tests. ZVOL is implemented (beyond the
original MVP) and its surface is available through `zvol::Volume`.

The D01–D04 green gate (§6 item 1) is closed: `make parity` is green on both
backends (live OpenZFS + engine, 2026-09-17) — create/list/destroy wordings
pinned to C, 4 KiB + sparse I/O with md5 match across umount/mount,
hold-EBUSY, and space-reclaim verified. I01/I02 interop remain K8-blocked
(§6 item 4).

---

## 1. Role & stack position

Both surfaces turn a **DSL dataset** into a usable thing: ZPL gives it a
POSIX file tree; ZVOL gives it a raw byte range (a block device). They are
the two leaves of the engine and share nothing with each other — only with
the layers beneath.

```oxidefs/PLAN_LAYER_08_09_zpl_zvol.md#L69-85
        ┌───────────────────────────┬───────────────────────────┐
        │   Layer 8 — ZPL           │   Layer 9 — ZVOL          │
        │   POSIX file tree         │   raw byte range          │
        │   (zfsfs: Zfs, Znode)     │   (zvol: Volume)          │
        └─────────────┬─────────────┴─────────────┬─────────────┘
                      │                           │
                      └───────────────┬───────────┘
                                      ▼
                       Layer 7 — DSL  (the dataset: name→dsobj, props, sync)
                       Layer 5 — ZAP  (directory / name tables)
                       Layer 6 — ZIL  (intent log: commit + crash replay)
                       Layer 4 — DMU  (objset / dnode / dbuf / tx)
                       Layer 3 — ARC  (buffer cache)
                       Layer 2 — SPA  (vdev I/O, txg, metaslab, labels)
                       Layer 1 — ZIO  (checksummed/compressed I/O object)
```

**The VFS operation set is the public surface.** Per
`zfsfs/mod.rs`, the engine-level API is the VFS operations on a dataset
(`fs::Zfs`), with the **caller** (the FUSE/CLI front-end) supplying the
transaction group and the current time (seconds). The FUSE/CLI wiring is
the *consumer* of this layer (K4), not part of the engine itself.

**ZPL mounts a DSL dataset.** In C ZFS each dataset is its own DMU objset;
the MVP collapses a pool into a single MOS objset with an object space per
dataset (a documented deviation in `dsl/pool.rs`). The znode / header /
fuid objects and the directory ZAPs that ZPL owns live **inside the
dataset's DMU objset**, and the ZPL `Zfs` engine drives them through the
existing open→use→close + durable-commit pattern that `DslPool` already
uses.

---

## 2. In-scope (MVP) vs. deferred

ZPL is the MVP surface (K4 D01–D04). ZVOL is **out of the MVP core** (K4
§1.2: `-V` returns `ENOSUP` with the same error text; K8 hardens the
`ENOSUP` parity sweep). The split:

| In scope (MVP — needed for K4 D01–D04) | Deferred (optional for now — §7) |
|---|---|
| **ZPL engine** `Zfs` / `Znode` (the VFS op set) — `zfsfs/fs.rs` | **ZVOL — entirely** (`zvol::Volume`, volume read/write, `volsize`/`volblocksize`, block-device I/O) — out of MVP core |
| The 5-object model (obj 1 znode table, obj 2 root dir ZAP, obj 3 header, obj 4 fuid table, `≥5` files/dirs) — records **already in** `zfsfs/abi.rs` | **ZPL ACL** (fuacl/sacl: `TX_ACL`/`TX_CREATE_ACL` itx + `zfs_acl` ZAP) — K8 |
| VFS ops: `lookup`/`getattr`, `readdir`, `create`, `mkdir`, `unlink`, `rmdir`, `rename`, `read`, `write`, `truncate`, `setattr`, `statfs` | **ZPL xattr** (extended attributes: `TX_MKXATTR`/`TX_SETSAXATTR` itx + xattr ZAP) — K8 |
| ZIL integration: itx builders for each mutating op → `Zilog::commit` (fsync/O_SYNC durability); the **`Replay` vector table** (the `zfs_replay_*` equivalents) applied on open; `suspend`/`resume` (the clone seam) | **ZPL hard links** (dnode `dn_nlinks` + parent-dir ZAP duplicate entry) — K8 |
| `Fuid` MVP: `foid == zoid` (1:1; the per-filesystem uid/gid translation table is a documented deferral in `abi.rs`) | **ZPL large files** (`> 96 × dblksz` — requires lifting the DMU two-level cap) |
| hole-reads-as-zeros; checksum verify on every read; `statfs`/used honoring the **min mirror leg** free space | **ZPL reflink / file clone** (requires K5 snapshot/clone machinery) |
| **ZVOL `ENOSUP` parity** — `ofs create -V` returns the *same* errno + message as OpenZFS | **ZPL fuid full translation** (populate obj 4 from the process context; `ZFS_SET_UID/GID` → local uid) |
| `no_std`-clean, `Send + Sync`, the lock order pool → objset → dnode | **Directory overflow** (huge dirs beyond one fat leaf) — wire ZAP fat-leaf overflow |

**MVP surface:** mount a dataset → the full POSIX file-tree operation set
(lookup / create / mkdir / unlink / rmdir / rename / read / write / truncate
/ setattr / readdir / statfs) with working file I/O (4 KiB + sparse +
rename + rm + mkdir per D04) and `fsync`/`O_SYNC` crash-consistency via
ZIL, all committed durably. ZVOL is **not** part of this core — it returns
`ENOSUP` parity until it is explicitly enabled (§7).

---

## 3. Port list (C → Rust)

ZPL (the K4 ZPL surface — `PLAN_K4.md` §1.1):

```/dev/null/zpl_ports.txt#L1-14
module/zfs/zfs_sa.c      → oxidefs-zfs::zfsfs   (objset / dataset open; MVP: the
                                                 zfsfs::Zfs dataset handle + sa is
                                                 the custom-header-object deferral)
module/zfs/zfs_znode.c   → oxidefs-zfs::zfsfs   (zfsfs::fs::Znode — the in-memory znode
                                                 over obj-1 records)
module/zfs/zfs_vnops.c   → oxidefs-zfs::zfsfs   (zfsfs::fs — the VFS op set, the
                                                 `zfs_znode_*`/`zfs_vop_*` bodies)
module/zfs/zfs_fuid.c    → oxidefs-zfs::zfsfs   (zfsfs::fuid — MVP: foid==zoid 1:1)
module/zfs/zil.c         → oxidefs-zfs::zil     (DONE — Layer 6; ZPL registers the
                                                 GetWriteData + Replay vectors)
```

ZVOL (Layer 9 — **optional for now**):

```/dev/null/zvol_ports.txt#L1-10
module/zfs/zfs_vnops.c   → oxidefs-zfs::zvol    (zvol_read / zvol_write — the volume
                                                 read/write path)
module/zfs/dsl_dataset.c → oxidefs-zfs::zvol    (the volume dataset type: volsize +
                                                 volblocksize + reservation)
module/zfs/zfs_znode.c   → oxidefs-zfs::zvol    (the volume dnode: dn_datablkszsec,
                                                 zn_flags volume bits)
```

**Front-end (consumer, K4 — not the engine):**

```/dev/null/fe_ports.txt#L1-9
oxidefs-fuse::data + oxidefs-server::control → rewire the FUSE data plane from the in-memory
                               oxidefs-safe registry to oxidefs-zfs::zfsfs (D04 mount)
commands/ofs (main.rs)       → create/list/destroy/mount CLI over zfsfs;
                               create --volume --size → ENOSUP parity (ZVOL deferred)
```

---

## 4. Design

### 4.1 ZPL object model (per dataset objset) — already pinned in `zfsfs/abi.rs`

```oxidefs/crates/oxidefs-zfs/src/zfsfs/abi.rs#L13-22
| object | role |
|---|---|
| ZFS_ZNODE_OBJECT (1) | the znode table: block `zoid` = one ZnodeRecord |
| ZFS_ROOT_OBJECT (2)  | the root directory (a ZAP; `zoid` == 2) |
| ZFS_HEADER_OBJECT (3)| block 0 = the ZfsHeader (ZilHeader + scalars) |
| ZFS_FUID_OBJECT (4)  | the fuid table: block `foid` = one Fuid |
| zoid ≥ 5             | a regular file's data blocks, or a directory's ZAP |
```

- **obj 1 (znode table).** One 4096-byte block per zoid, block id == zoid,
  holding the 120-byte `ZnodeRecord` (the `ZnodePhys` fuid+times portion +
  `zn_size`/`zn_mode`/`zn_uid`/`zn_gid`/`zn_flags`) zero-padded to the block
  size. A record with `zn_mode == 0` is a hole (`ZnodeRecord::is_present`).
- **obj 2 (root dir).** A ZAP (name → child zoid). It is opened with
  `Zap::open(sb, os_id, 2, io)` and manipulated with
  `add/lookup/remove/contains/cursor_init`, the open→use→close dance the DSL
  layer already uses (`DslPool` does exactly this around its name ZAP).
- **obj 3 (header).** Block 0 = the 240-byte `ZfsHeader`: the `ZilHeader`
  (`zh`) + `magic` (`ZFS_HEADER_MAGIC`) + `next_fuid` + `guid` + `root_zoid`
  + `next_zoid` + `flags`. **`next_zoid` is the zoid allocation counter**
  (1..=4 are reserved). `magic` is the MVP's custom marker (the C `znode`
  bonus has no write path here — a documented deviation in `abi.rs`).
- **obj 4 (fuid table).** One `Fuid` (16 B) per `foid`. MVP: `foid == zoid`
  (1:1), the table is present for ABI but the per-filesystem uid/gid
  translation is a documented deferral.
- **`≥ 5` (files/dirs).** A **file** owns its data blocks: object
  `zoid`, blocks `0, 1, 2, …`. A **directory** owns a ZAP: object `zoid`,
  name → child zoid. The zoid is handed out by `next_zoid` in the header,
  which maps to a fresh DMU object via `Objset::next_object()`.

**Driving the model (the MVP substrate pattern).** Because the DMU MVP
`Objset` and `Zap` own their objset **by value** and hand the durable state
back as a `DmuSuperblock`, the `Zfs` engine keeps `sb: DmuSuperblock` as
the single source of truth and does a small **open → use → commit → close**
dance per operation (exactly what `DslPool` does around its MOS and name
ZAP): open an `Objset`/`Zap` from `sb`, perform the VFS op (which commits in
the crash-consistent order data → interior → dnode → superblock), and hand
back the refreshed `sb`. Every mutation ends with the superblock written
**last**.

**Space accounting (the min-leg rule).** `statfs` / `ZstatFs` and the
write/`create` `ENOSPC` gate read the **pool** free space, not a local
counter — the pool's usable free space is bounded by the *smallest mirror
leg*, so `Zfs` sources `f_blocks`/`f_bfree`/`f_bavail` and the
`NoSpaceLeft` error from the `DslPool` space accounting
(`space_available`/`willuse_space`), never from a dataset-local estimate.

### 4.2 ZPL VFS operations (the MVP core — what D04 exercises)

The public surface is the VFS op set on a dataset. The front-end (FUSE/CLI)
supplies the txg and the current time (seconds); the engine supplies the
records and the durability. Each mutating op builds a ZIL `itx`, applies the
on-disk effect through the DMU/ZAP substrate, and (for `fsync`/`O_SYNC`)
commits the itx durably via `Zilog::commit`.

| Op | On-disk effect (DMU/ZAP) | ZIL itx (`TX_*`) | Errors (parity) |
|---|---|---|---|
| `lookup` / `getattr` | read obj-1 record (zoid) + dir ZAP entry | — | `ENOENT`, `ENOTDIR` |
| `readdir` | dir ZAP `cursor_init` → iterate | — | `ENOTDIR` |
| `create` | `next_zoid` → obj-1 record (`zn_mode\|=S_IFREG`) + dir ZAP add | `TX_CREATE` | `EEXIST`, `ENOSPC`, `ENOTDIR` |
| `mkdir` | `next_zoid` → obj-1 record (`S_IFDIR`) + dir ZAP add | `TX_MKDIR` | `EEXIST`, `ENOSPC` |
| `unlink` | dir ZAP remove + free the zoid (obj-1 record + data object) | `TX_REMOVE` | `ENOENT`, `EPERM` (root) |
| `rmdir` | dir ZAP remove (refuse non-empty) + free the dir zoid | `TX_RMDIR` | `ENOENT`, `ENOTEMPTY`, `ENOTDIR` |
| `rename` | remove old dir ZAP entry + add new dir ZAP entry (cross-dir: two ZAPs) | `TX_RENAME` | `ENOENT`, `ENOTEMPTY`, `EEXIST` |
| `read` | file data blocks (obj zoid); hole block → **zeros** | — | `EISDIR`, `EBADF` |
| `write` | DMU write of file data blocks (partial → RMW at block boundary); grow `zn_size` | `TX_WRITE` | `EISDIR`, `ENOSPC`, `EFBIG` |
| `truncate` | free tail data blocks beyond the new size; update `zn_size` | `TX_TRUNCATE` | `EPERM` (shrink-in-use), `ENOSPC` (grow) |
| `setattr` | obj-1 record: `zn_mode`/`zn_uid`/`zn_gid`/`zn_size`/`zn_atime`/`zn_mtime` (the `ZFS_SET_*` masks) | `TX_SETATTR` | `EPERM`, `EBADF` |
| `statfs` | `ZstatFs` from the pool space accounting (min leg) | — | `ENOENT` |

Deferred VFS ops (return `ENOSYS`/`ENOTSUP` with OpenZFS-identical text, K8
parity sweep): `symlink`/`readlink` (the `TX_SYMLINK` itx is present; the
op is a documented deferral in the MVP), `link` (hard link — §7), ACL ops,
xattr ops, `ioctl`/channel programs.

**D04 coverage:** `mount` (open the dataset → `Zfs`), `write 4 KiB`
(`write`/`create`), `sparse` (a hole block reads as zeros), `rename`
(`rename`), `rm` (`unlink`), `mkdir` (`mkdir`), `umount` (close + durable
commit), `md5 match` (the read path). All present in the MVP op table above.

### 4.3 ZIL integration (the crash-consistency spine)

The ZIL (Layer 6) is already built and is the engine's durability contract.
ZPL plugs into it through the two callback traits in `zil::zlog`:

- **`GetWriteData`** — resolve the in-band write payload for `TX_WRITE`
  records at commit time (C `zil_itx_get_data`). The `zfs_write_itx` builder
  implements this so a `WR_NEED_COPY` record can fetch its data from the
  objset when the LWB is planned.
- **`Replay`** — the record-application table (C `zil_replay` /
  `zfs_replay_*`). `Zilog::replay` calls this for every record with
  `lrc_seq > zh_replay_seq` on open; the MVP vector table covers
  `TX_CREATE`, `TX_MKDIR`, `TX_REMOVE`, `TX_RENAME`, `TX_RMDIR`,
  `TX_SETATTR`, `TX_TRUNCATE`, `TX_WRITE` (the D04 surface). Unregistered
  types (the deferred `TX_ACL`/`TX_MKXATTR`/…) are a hard error, matching
  the "reject, never misread" invariant.

**The durability path (per op):**

```/dev/null/zil_path.txt#L1-13
  vop (e.g. create)
    1. build the itx (the lr_* record bytes: the 32-byte Lr header + payload)
    2. apply the on-disk effect through DMU/ZAP (durable: data→interior→dnode→sb)
    3. Zilog::itx_assign(itx, txg)          // attach to the txg slot
    4. on fsync/O_SYNC/close:
         Zilog::commit(sb, executor, txg, foid=zoid, commit=true)
         // writes the LWB(s) DURING THE CALL and returns only once durable
    5. advance the zh_log chain; fire the itx callbacks
  crash before 4:  the record is not in the chain → not replayed (no effect)
  crash after 4,   on next open:
  before 5:          Zilog::replay re-applies every un-replayed record
```

`Zilog::commit` is **synchronous and single-threaded** (the MVP contract in
`zil/commit.rs`): the LWB block is written through the Layer-1 pipeline and
**acknowledged durable before `commit` returns** — that *is* the D04 fsync
guarantee. `Zilog::suspend`/`resume` are the K5 clone seam (present in the
ZIL; the ZPL op that suspends a target during clone is a K5/K6 concern, not
MVP).

**The ZIL header lives in the dataset.** Per the object map, the `ZilHeader`
is `ZfsHeader.zh` in **object 3 block 0**. On open, `Zfs` reconstructs the
`Zilog` from that header (the `Zilog` is otherwise an owned value — see the
note in `zil/mod.rs`: "Layer 7 (DSL) restores it from `ObjsetPhys::os_zil_header`
on open and writes it back on commit/sync"); on close/sync it writes the
updated header back into obj 3 block 0 before the superblock.

### 4.4 fuid / uid–gid (MVP)

MVP keeps it 1:1: `foid == zoid`, the `zn_uid`/`zn_gid` in the `ZnodeRecord`
are the local uids/gids directly, and the obj-4 fuid table is present for ABI
but the per-filesystem translation is a documented deferral (`abi.rs`). The
`ZFS_SET_UID`/`ZFS_SET_GID` masks in `setattr` write the local value straight
into the record. Full fuid translation (map the process's uids/gids through
the per-filesystem table) is deferred to K8 (§7).

### 4.5 ZVOL design (Layer 9 — **optional for now**)

A **volume** is a dataset whose data is a raw byte range mapped onto DMU
blocks, used as a block device (dd / `losetup`), **not** mounted. The MVP
does **not** implement it (K4 §1.2 / K8); until it is enabled,
`ofs create -V` returns the *same* errno + message as OpenZFS (`ENOSUP`).
The design below is the target; its prerequisites are the "dependencies that
must be met" list in §7.2.

- **Type:** `zvol::Volume` — one dataset = one DMU object (a dnode) whose
  data blocks are the volume blocks. `volsize` (bytes) is the reservation;
  `volblocksize` (the volume's `dn_datablkszsec`; C default 128 KiB) is the
  DMU block size for that object. `volsize` is a multiple of
  `volblocksize` and ≤ the pool free space (the **min mirror leg**).
- **Create:** reserve `volsize` (`DslPool::willuse_space` — reserve the
  *whole* volume, not just what is written), allocate the volume object, set
  its dnode `dn_datablkszsec = volblocksize`, and store `volsize` in the
  dnode bonus. No ZIL itx for the data (the data path is pure DMU,
  crash-consistent via the dnode commit order); only the size/bonus metadata
  goes through `dmu_tx`.
- **`read(offset, len)`:** `blkid = offset / volblocksize`,
  `in_block = offset % volblocksize`; read the DMU block (a **hole block
  reads as zeros** — the C `zvol_read` guarantee) and copy out.
- **`write(offset, len, data)`:** same mapping; a partial block is
  read-modify-write at the block boundary (DMU writes whole blocks);
  `dmu_write` the block; grow the "written" high-water if the block was a
  hole.
- **`statfs`/`used`:** the volume's used space = the DMU blocks it occupies
  (the pool space accounting, min leg).
- **Surface:** a block device, not a mount — either the `oxidefs-kmodule`
  block-I/O path (K1 module) or a userspace `dd`-backed read/write that the
  `ofs` CLI exposes for a volume.

### 4.6 `no_std` / locking / ordering (applies to both layers)

- **`no_std`-clean** (`alloc` for buffers and name tables, `core` otherwise),
  matching the crate invariant. The std build is unit tests only.
- **Lock order:** pool → objset → dnode; a live `Znode`/`Volume` is shared
  (`Arc` + the `oxidefs-kernel::sync::Mutex`), never `RefCell`.
- **No blocking inside a lock:** the I/O (`Zilog::commit`, the DMU
  durable-write, the ZAP close) runs **with the lock released** —
  snapshot → write → install — so the synchronous single-threaded ZIL commit
  never deadlocks against a concurrent reader.
- **The open→use→close dance** serializes around `sb: DmuSuperblock`; the
  refreshed superblock is the hand-off, and it is always written **last**.
- **Error model:** one `oxidefs-core::error` type; the ZIO error class maps
  to errno at the ioctl boundary (K0/K1), and the deferred-op `ENOSUP`
  carries OpenZFS-identical text (K8).

---

## 5. Binary-compatibility obligations

- **ZPL — the custom layout is a *documented deviation*, pinned by the
  golden tests.** `zfsfs/abi.rs` is "byte-for-byte … the MVP's **custom**
  ZPL layout (documented deviation from the C `znode_phys_t` bonus layout,
  which has no bonus write path in this engine) … treated as the source of
  truth," with golden-offset / round-trip / byteswap-involution tests. So
  the parity obligation for ZPL is: **the `zfsfs/abi.rs` golden-offset and
  round-trip tests stay green** on every build (K8 CI re-runs all
  binary-compat checks). The ZPL records are **not** required to
  byte-match C ZFS (the engine deliberately uses the custom header object
  rather than the C bonus); they **are** required to be self-consistent and
  to survive close→reopen.
- **The ZIL records ARE C-parity** (`zil::abi` is a faithful port of
  `zil.h`/`zil_impl.h`): the itx record formats, the LWB slim-chain layout,
  and the `TX_*` constants must byte-match OpenZFS so that a crash-replay on
  a ZPL dataset matches a crash-replay on a C ZPL dataset. The
  `Zilog::commit`/`replay` paths are the oracle.
- **ZVOL — C-parity where it touches disk:** the volume dnode's
  `dn_datablkszsec` (the `volblocksize`), the hole-block-reads-as-zeros
  behavior, and the `volsize` reservation must match C ZFS so a volume is
  usable across backends. (Deferred — §7.)
- **Masking (determinism):** `guid`, `next_fuid`/`next_zoid` counters,
  and txg-dependent fields are the only allowed differences between a
  Rust-created and an OpenZFS-created dataset — mask them in the harness
  before comparing (`PLAN_LAYERS.md` §4.6).
- **`statfs` / used:** the min-leg free-space rule must be honored identically
  by both backends for the same pool (the harness compares
  `f_bfree`/`f_bavail` with the masking above).

---

## 6. Checking (green gate)

ZPL is **done** when ALL of the following hold (K4 §2):

1. **D01–D04 green** (`PLAN_integration_test_harness.md`):
   - **D01** dataset create: `tank/data`; nested; duplicate → same error as `zfs`.
   - **D02** dataset list: `list -o name,type,used,available,mountpoint,origin` normalized diff.
   - **D03** dataset destroy: destroy; recursive `-R`; EBUSY on hold; space reclaimed.
   - **D04** mount/unmount + I/O: `mount`; **write 4 KiB + sparse + rename + rm + mkdir**; `umount`; **md5 match**.
   **Status: done (2026-09-17)** — `make parity` is green on both backends (live OpenZFS + engine).
2. **The zfsfs module compiles and its tests are green** — i.e. `pub mod zfsfs;`
   is wired into `src/lib.rs`, `zfsfs/fs.rs` exists, and the `zfsfs/abi.rs`
   golden-offset / round-trip / byteswap tests + the `fs` engine unit tests
   (create/mkdir/unlink/rename/read/write/truncate/setattr/readdir/statfs,
   each with the crash-replay variant: op → force "crash" → reopen → the
   effect holds) pass under `cargo test -p oxidefs-zfs`.
3. **ZIL crash-replay is exercised by ZPL** — the `Replay` vector table is
   registered, `Zilog::replay` re-applies every un-replayed record for the D04
   mutating ops, and `Zilog::commit` is the fsync/O_SYNC path (the D04
   `fsync` guarantee holds against a kill -9 mid-op in the std build).
4. **Interop (cross-backend mount):** `zfs mount` + file I/O on an **OxideFS**
   dataset works, and `ofs mount` + file I/O on an **OpenZFS** dataset works.
   **Status: blocked (K8)** — prerequisites are (a) C-ZFS on-disk binary
   compatibility (the ZPL layout is a documented deviation — §5; DMU/DSL
   “not yet ZFS-compatible on-disk”) and (b) the kernel-module swap
   (rmmod/insmod). `make parity interop=1` self-skips I01/I02 citing this.
5. **ZVOL `ENOSUP` parity:** `ofs create -V …` returns the **same** errno and
   the **same** human-readable message as `zfs create -V …` on an equivalent
   OpenZFS box (K4 §1.2; the K8 parity sweep enforces this across the board).
6. **Front-end (consumer, K4):** the FUSE/CLI data plane is rewired from the
   in-memory `oxidefs-safe` registry to `oxidefs-zfs::zfsfs`, so D04's
   `mount`/I/O path actually drives the engine (the current `oxidefs-fuse`
   data plane is a stub — §0).

**Risk (this phase, from K4):** "ZIL omission changes crash-consistency
semantics → port `zil.c` minimally in K4; otherwise document that crash
semantics differ." — the ZIL is already present (Layer 6), so the obligation
here is to **register the ZPL vectors and exercise them**, not to build the
ZIL.

---

## 7. Optional-for-now (per the MVP) and their dependencies

This is the explicit cut the plan calls for: what is **optional for now**,
what the MVP does **instead**, and **what must be true before each optional
part can be built**.

### 7.1 Optional for now (deferred)

| Optional part | Why optional for now | What the MVP does instead | Phase that owns it |
|---|---|---|---|
| **ZVOL — entirely** (volume create / read / write, `volsize`/`volblocksize`, block-device I/O) | Out of the MVP core; the engine surface is the POSIX file tree (K4 D01–D04), not a block device | `ofs create -V` → **`ENOSUP`** with OpenZFS-identical errno + text | after K4 core green (K6+ / K8 enables it) |
| **ZPL ACL** (fuacl/sacl) | The `TX_ACL`/`TX_CREATE_ACL` itx exist in `zil::abi` but the ACL record + `zfs_acl` ZAP + the `sa`/bonus write path are not built | ACL ops → `ENOSYS`/`ENOTSUP` parity | K8 (hardening / parity sweep) |
| **ZPL xattr** (extended attributes) | Same `sa`/bonus dependency; the `TX_MKXATTR`/`TX_SETSAXATTR` itx exist but the xattr ZAP is not built | xattr ops → `ENOSYS` parity | K8 |
| **ZPL hard links** | Needs dnode `dn_nlinks` + a parent-dir ZAP duplicate entry + the `zn_flags` link bits | `link` → `ENOTSUP` parity | K8 |
| **ZPL large files** (`> 96 × dblksz`) | The DMU MVP caps the B-tree at **two levels** (`MAX_NLEVELS = 2`, ≤ 96 data blocks) | files capped at `96 × dblksz`; larger → `NotSupported` | after the DMU cap is lifted |
| **ZPL reflink / file clone** | Hangs off the K5 snapshot/clone machinery (dnode `dn_clone` flags, shared-block tracking via `dsl_dataset_block_born/kill/remapped`) — not in the MVP core | reflink → `ENOTSUP` parity | K5 (then K6) |
| **ZPL fuid full translation** | The per-filesystem uid/gid table (obj 4) is present for ABI but the process-context → local-uid mapping is not wired | 1:1 `foid == zoid`; `zn_uid`/`zn_gid` written directly | K8 |
| **Directory overflow** (huge dirs) | The ZAP fat-leaf overflow path exists in Layer 5 but is not wired into the dir ZAPs | dirs bounded by a single fat leaf | after the ZPL engine is wired |

### 7.2 Dependencies that must be met before each optional part

> Read top-down: a part is buildable only when **all** of its required
> dependencies are already green. The left column is the optional part; the
> right column is what must be true first (layer / function), and the phase
> that gates it.

| Optional part | Required dependencies (must be met first) | Gating phase |
|---|---|---|
| **ZVOL — volume create** | (1) K4 core D01–D04 green; (2) DMU **per-dnode block size** (`dn_datablkszsec`) so the volume object's blocks are `volblocksize`, not the objset `dblksz`; (3) DSL `volsize`/`volblocksize` **properties** + **full reservation** via `DslPool::willuse_space` (reserve the whole volume up front); (4) the dnode **bonus** write path (`sa`) to persist `volsize`/`volblocksize` durably; (5) a **block-device I/O surface** (`oxidefs-kmodule` block read/write, or the `ofs` dd-backed path) | K4 core → then K6+/K8 |
| **ZVOL — read/write** | (1) everything above; (2) DMU **hole-block-reads-as-zeros** for the volume blocks (present for files; must hold for the volume object); (3) DMU **two-level cap lifted** (or a `volblocksize` large enough that the volume fits in ≤ 96 blocks) so `volsize` can exceed `96 × volblocksize`; (4) **partial-block RMW** at the volume's block boundary; (5) the `ENOSUP` parity text removed from the ioctl boundary (K8 sweep) | K4 core + DMU cap → K6+/K8 |
| **ZPL ACL** | (1) K4 core D01–D04 green (the op plumbing); (2) the **`sa`/bonus write path** (currently deferred — the MVP uses the custom header object); (3) the **`zfs_acl` ZAP** object + the ACL record format; (4) the `TX_ACL`/`TX_CREATE_ACL` **itx builders + `Replay` vectors** (the itx types already exist in `zil::abi`) | K8 |
| **ZPL xattr** | (1) K4 core; (2) the **`sa`/bonus write path**; (3) the **xattr ZAP** object (name → value); (4) the `TX_MKXATTR`/`TX_SETSAXATTR` **itx builders + `Replay` vectors** (itx types already exist) | K8 |
| **ZPL hard links** | (1) K4 core; (2) dnode **`dn_nlinks`** + the `zn_flags` link bits in the `ZnodeRecord`; (3) the **parent-dir ZAP duplicate-entry** (two names → one zoid) + the free-on-last-ref in `unlink`; (4) the `TX_LINK` itx + `Replay` vector (itx type already exists) | K8 |
| **ZPL large files** | (1) **DMU three-level B-tree** — lift `MAX_NLEVELS` from 2 to 3 (the `dnode_next_offset_level` generalization already documented in `dmu/dnode.rs`); (2) the `DmuSpace` allocator supporting the larger contiguous allocation; (3) the `Tx`/`dnode_sync` commit order extended to the extra level (data → L1 → L2 → dnode → sb) | DMU (a DMU-side change, before K8) |
| **ZPL reflink / file clone** | (1) K4 core; (2) **K5 snapshot/clone** — `dsl_dataset` clone machinery, dnode `dn_clone` flags, and the shared-block tracking hooks (`dsl_dataset_block_born/kill/remapped` — present as K5/K6 seams in `dsl::dataset`); (3) the `Zilog::suspend`/`resume` seam (present in the ZIL) around the clone | K5 → K6 |
| **ZPL fuid full translation** | (1) K4 core; (2) the **obj-4 fuid table** populated from the process context at open/uid-gid lookup; (3) the `ZFS_SET_UID`/`ZFS_SET_GID` → local-uid **mapping** in `setattr`; (4) the `ZFS_FUID_OBJECT` block-per-`foid` storage (record already in `abi.rs`) | K8 |
| **Directory overflow** | (1) the **ZPL engine wired in** (so dir ZAPs go through the open→use→close dance); (2) the **ZAP fat-leaf overflow** (present in Layer 5) driven from the dir ZAP when a leaf is full | after the ZPL engine is wired (K4+) |

**The critical path for the MVP is therefore:** wire `zfsfs` into `lib.rs`
→ implement `zfsfs/fs.rs` (the engine + the ZPL `Replay`/`GetWriteData`
vectors) → rewire the FUSE/CLI data plane → prove D01–D04. **ZVOL and the
ZPL optional sub-features are explicitly not on the MVP critical path**;
each has the dependency row above that must be satisfied (and gated by the
phase in the right column) before it can be enabled.

---

## 8. Risks & mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| `zfsfs` is staged but **not wired into `lib.rs`** and `fs.rs` is missing | The whole layer is dead code; D04 cannot be met | Wire `pub mod zfsfs;` into `src/lib.rs` **after** `fs.rs` exists (not before — `mod.rs` references `fs`, so wiring it first breaks the build). Gate: `cargo check -p oxidefs-zfs` green with the module in the graph. |
| The FUSE/CLI data plane is a **stub** over the in-memory registry | D04's `mount`/I/O would not drive the engine | Rewire `oxidefs-fuse::data` + `oxidefs-server::control` to `oxidefs-zfs::zfsfs` as a **separate, explicit K4 step** (§6.6); keep the engine std-testable independent of the front-end (the engine's own unit tests are the D04 oracle before the FUSE wiring lands). |
| **ZIL crash-replay not exercised by ZPL** (vectors not registered) | Crash-consistency gap (K4 §2 risk) | Register the `Replay` vector table for the D04 mutating ops and the `GetWriteData` for `TX_WRITE`; add a per-op "op → force-crash → reopen → effect holds" unit test. The ZIL is already built; the obligation is registration + coverage, not a new ZIL. |
| **Custom ZPL layout ≠ C ZFS** (the documented deviation) | A C-created ZPL dataset is not byte-readable by the engine (and vice versa) | Scope the parity obligation to "the `zfsfs/abi.rs` golden tests stay green + the dataset survives close→reopen," **not** byte-equality with C ZFS. If cross-backend mount of a *C-created* ZPL dataset is required, that is the `sa`/bonus + `dmu_objset_phys_t` work tracked under the DMU/DSL "not yet ZFS-compatible on-disk" status (§0), not a ZPL-only change. |
| **ZVOL enabled too early** (before its dependencies) | A half-working volume that is not C-parity (the north-star violation) | Hard `ENOSUP` at the ioctl boundary for `-V` until **all** of §7.2's ZVOL rows are green; the K8 parity sweep enforces the identical errno + text in the meantime. |
| **Scope creep** (ACL/xattr/hard-link/large-file slipping into "MVP") | Schedule + the ENOSUP-parity sweep breaks | Enforce the §7.1 table: each optional part returns OpenZFS-identical `ENOSYS`/`ENOTSUP` text until its §7.2 dependencies are met and its gating phase (K5/K6/K8) lands. |
| **Two-level DMU cap** silently limits file size | D04's sparse/write tests on large files fail with `NotSupported` | Keep D04's file sizes within `96 × dblksz` (4 KiB + sparse well within cap); treat larger files as the documented "large files" deferral (§7) gated on the DMU three-level change. |

---

## 9. See also

- `PLAN_LAYERS.md` — the nine-layer construction this is the top of (Layers 8 and 9).
- `PLAN_K4.md` — the operation phase that consumes this layer (D01–D04; the ZVOL `ENOSUP` note at §1.2).
- `PLAN_K5.md` / `PLAN_K6.md` — snapshot/clone and send/recv (the ZPL reflink + ZVOL interop prerequisites in §7.2).
- `PLAN_K8.md` — the hardening / `ENOSUP`-parity sweep that owns the optional ZPL sub-features and the ZVOL enablement gate.
- `PLAN_binary_compatibility.md` — the ABI/oracle checks (the `zfsfs/abi.rs` golden tests, the ZIL C-parity records, the masking rules).
- `PLAN_integration_test_harness.md` — the D01–D04 test IDs that gate this layer, and I01/I02 (full interop) that prove it end-to-end.
- `PLAN_LAYER_04_dmu.md` (the substrate + its "not yet ZFS-compatible on-disk" status), `PLAN_LAYER_05_zap.md` (the name tables), `PLAN_LAYER_06_zil.md` (the commit/replay/claim engine this layer registers against), `PLAN_LAYER_07_dsl.md` (the dataset layer this mounts).
- `crates/oxidefs-zfs/src/zfsfs/` (the staged records + module), `crates/oxidefs-zfs/src/zil/` (the ZIL), `crates/oxidefs-zfs/src/dsl/` (the dataset layer), `crates/oxidefs-fuse/` (the front-end to rewire).
# 98 — K9 G3.3: A→B ZPL data-plane (oxide writes C-visible data to a C pool)

> Detailed implementation plan for **K9 G3.3 (spine #1)** from `95_MISSING_FEATURES_PRIORITY.md`
> and `42_PLAN_K9.md §3.7`. Written 2026-10-13. Every "verified" fact below was read from the
> tree in this session; design sections are labelled as design.

## 0. Goal

Make the ZPL data plane (`ofs fs write / read / rm / …`) operate on **a dataset within an
imported C pool** so its writes are **C-visible**:

```
opool import a2b → ofs create a2b/data2 → ofs fs write a2b/data2 <path> -d <data>
   → opool sync → C `zpool import` ONLINE → `zfs list` shows a2b/data2 → `dd`/`cmp` both ways
```

Today the data plane drives the `Zfs` engine over a **standalone vdev**
(`<root>/fs/<name>.vdev`) with the **zfsfs-native object map** — invisible to C on an imported
pool. **G3.1** (dnode-array write-back) + **G3.2** (free/destroy in C form) are ✅ landed;
**G3.3's engine side (I1–I3: mount-over-objset + C read/write translation) is ✅ landed**, and the
oxidefs-server `zpl_mount_in_pool` / `ofs fs` front-end routing is ✅ landed too (Test B: oxide
writes are C-visible after reimport). The C-layout write path is now proven **C-visible
end-to-end** on a live B→A (oxide-origin) pool — `zpool import` → `ls`/`stat`/`open`/`md5sum`
byte-exact, `zdb -vv` clean — after the `zn_gen`/`dn_type` + `assemble_data_root` fill +
large-write 'Corrupt' fixes (`52a34b3`/`c1ad163`/`260fe5f`). What remains is the k4 A→B **live**
gate (I4, hazardous — the recipe is implemented in `k4_matrix.sh`; the supervised live run is the
open item).

## 1. Verified current architecture (read, not assumed)

- **The `Zfs` engine (zfsfs) is already built on the DMU `Objset`.** `Zfs::init` does
  `Objset::create(vdev_size, blocksize)`; `Zfs::mount` does
  `read_superblock(&exec, txg) → Objset::open(sb, …, os_id = 1, …)`. All reads/writes go through
  the DMU `Objset::read` / `Objset::write` + `Zap` APIs — **not** raw vdev blocks.
  (`zfsfs/fs.rs:247–386`.) So the I/O substrate is **shared** with C — the gap is *not* the
  substrate.
- **`Zfs::mount` reads a fresh superblock and hardcodes `os_id = 1`.** It cannot mount over an
  *already-open* pool superblock + an arbitrary dataset objset id. (`zfsfs/fs.rs:335–386`, the
  `os_id: u64 = 1;` at :340.) → **increment 1.**
- **The zfsfs object map is zfsfs-native, not C's.** object 1 = znode table (block `zoid` = one
  `ZnodeRecord`), object 2 = root ZAP, object 3 = `ZfsHeader` (the ZIL header + scalars), ≥5 =
  file data blocks / directory ZAPs. (`zfsfs/mod.rs:22–32`, `zfsfs/fs.rs:13–16`.) C's ZPL instead
  stores each znode as a **dnode with SA bonus + a ZAP child map** (K8a-class). The two share the
  DMU substrate + the ZAP directory encoding, but diverge on the **znode record layout**.
  → **increments 2–3 (the K8a-class core).**
- **The DSL side (G3.1/G3.2) is green.** `DslPool::open_dataset_objset(dsobj, txg) -> Objset`
  (`dsl/pool.rs:2201`) builds the registry on demand via `c_data_objset` for an A→B imported pool;
  `close_dataset_objset` marks the dataset dirty; `assemble_data_root(dsobj, txg) -> BlkPtr`
  (`dsl/pool.rs:2253`) re-packs the dataset's dnode array into C-visible form; `sync` re-packs
  dirty datasets before the space-map pass (`dsl/pool.rs:4984`).
- **The data-plane entry points drive `Zfs` over a standalone vdev.** `zpl_mount(root, name, txg)`
  / `zpl_create(root, name, size, txg)` (`oxidefs-fuse/engine.rs:1547–1599`) open
  `FileBlockIo` on `<root>/fs/<name>.vdev` and call `Zfs::mount` / `Zfs::init`. `ofs fs write`
  (`commands/ofs/src/fs.rs:42` `fs_mount`) calls `zpl_mount`.
- **The accounting hook already exists.** `zpl_space_sink` (`oxidefs-fuse/engine.rs:1606`) wires a
  DSL `SpaceSink` when the dataset has a pool record — ready for the in-pool case.

## 2. The gap (precisely, two parts)

> Status 2026-10-15: **I1, I2, and I3 are closed** (I1 — `mount_core` / `mount_objset`; I2 — C znode
> read translation; I3 — C znode write translation; see §3), and the oxidefs-server `zpl_mount_in_pool`
> / `ofs fs` front-end routing is closed too (Test B: oxide writes are C-visible after reimport). The
> C-layout write path is now proven **C-visible end-to-end** on a live B→A (oxide-origin) pool —
> `zpool import` → `ls`/`stat`/`open`/`md5sum` byte-exact, `zdb -vv` clean (`52a34b3`/`c1ad163`/
> `260fe5f`). What remains is I4 (the live A→B gate, hazardous — recipe implemented in
> `k4_matrix.sh`; the supervised live run is the open item).

1. **Mount-over-objset (bounded, self-contained).** `Zfs` can only be constructed over a standalone
   vdev (its `mount` reads a fresh superblock; its `init` creates a fresh objset). It cannot be
   mounted over a **provided** pool superblock + an arbitrary dataset objset id. → **increment 1.**
2. **C znode layout (the K8a-class core, large).** Even mounted over the C data-objset, the engine
   reads/writes its native object map (object 1 znode table + `ZnodeRecord`), which is **not** C's
   znode layout (per-znode dnode + SA bonus + ZAP child map). Until the znode storage matches C,
   data written by the engine is **not C-visible**. → **increments 2–3.**

## 3. Increments (each lands green; 1–3 MockExecutor-verifiable in-env)

**I1 — `Zfs` mountable over a provided `(sb, os_id)`.** ✅ **DONE** (code green, uncommitted per the user's "start implementing" scope).
- `Zfs::mount` factored into private `mount_core(arc, exec, sb, os_id, txg)`; `mount` =
  `read_superblock → mount_core(…, os_id = 1, …)` (unchanged behavior).
- `pub fn Zfs::mount_objset(arc, exec, sb, os_id, txg)` = `mount_core(…)` — the in-pool entry point.
- Verified: new test `init_then_mount_objset_over_provided_sb_roundtrip` (init → close → mount over
  the provided `sb` on a second executor → read back byte-exact); `cargo test -p oxidefs-zfs --lib`
  1191 pass; diagnostics 0/0.

**I2 — C znode read translation.** ✅ **DONE** (2026-10-14, green: `cargo test -p oxidefs-zfs --lib` 1192 pass,
`cargo test -p oxidefs-server` green, zero warnings). The oxidefs-server `zpl_mount_in_pool`
integration is the follow-up — see §8.

**Design (verified against the tree 2026-10-13, corrected against live C 2026-10-14):**

> **Correction (2026-10-14):** the original I2 design placed a directory's child ZAP at a
> **separate object** named by the dir znode's data-0 blkptr (the C `dmu_set_object` story,
> `objid = Dva.offset >> 18`). **Live OpenZFS 2.4.4 refutes this**: `zdb -dddd` on a throwaway
> pool (`x02zp/d1`, 101 entries) shows the dir's ZAP in the dir znode's **own dnode** —
> `dnode maxblkid: 0`, "microzap: 6656 bytes, 101 entries" (a micro-ZAP block in the dnode's
> own block map; a 1-entry dir is the 512-byte inline micro-ZAP), and the dataset has exactly
> 7 objects (0, 2, 32, 33, 34, 35, 36 — no separate ZAP object). The C fork has no
> `dmu_set_object` / `z_zap` / `znode.c` at all. **Consequence: no `c_zap_object` translation
> exists — the dir ZAP is opened at `doid` directly, exactly as the zfsfs-native path already
> does** (`Zap::open(sb, os_id, doid, io)`), and the Rust DMU substrate reads it (embedded-
> blkptr decode for the inline case, the dnode block map otherwise). The only C-specific read
> is the **znode record** (from the dnode's bonus, not the object-1 table).

- **`Layout` discriminant on `Inner`** (`zfsfs/fs.rs`): `enum Layout { Zfsfs, C }` + a
  `layout: Layout` field on `Inner`. `init` / `mount_core` set `Zfsfs`; the new `mount_c` sets `C`.
  The two layouts share the **file-data** path (`Objset::read(zoid, blk)`), the **dir ZAP**
  path (the ZAP lives at `zoid` in both — verified against live C), and diverge on exactly one
  read:
  | op | `Zfsfs` | `C` |
  |---|---|---|
  | znode record | object 1, block `zoid` = one 128-B `ZnodeRecord` | dnode `zoid`'s bonus (SA, 264-B legacy ZPL) |
  | dir child ZAP | ZAP at object `zoid` | ZAP at object `zoid` (the dir znode's own object) |
- **`Zfs::mount_c(arc, exec, sb, os_id, txg)`** — the C-dataset mount: verify the objset exists
  (open/close), build `Shared`, and use a **dummy** `ZfsHeader::new(1, ZFS_FIRST_ZOID)` +
  `Zilog::new` (a C dataset has **no** zfsfs header object or ZIL — `mount_core` would fail on the
  header read, so `mount_c` is separate and does no header/ZIL I/O and no `persist_header_and_sb`).
- **Read path branches** (`zfsfs/fs.rs`):
  - `read_znode_record` → `Layout::C` takes `read_c_znode_record`: `SaOs::new(sb, os_id)` (already
    carries the 16-legacy ZPL layout 0) → `handle_get(zoid)` (reads bonus, index tab) →
    `lookup` of attrs 0–3 (16-B timestamps → the 8-byte seconds half; the MVP drops the nsec), 5
    (mode), 6 (size), 8 (links → `zn_flags` low bits, `nlinks − 1`), 12 (uid), 13 (gid); build
    `ZnodeRecord::zeroed()` + `zn_fuid = Fuid::from_foid(zoid)`; `zn_projid` stays 0 (the
    `zpl_projid` dynamic attr is registered at 16+ and not in the legacy set — an I3 concern).
  - `dir_lookup` / `readdir` — **no change**: they already open the ZAP at `doid`, which is the
    C-correct object (the dir znode's own) — the shared-substrate property verified above.
- **`Objset::sync_dnode(objid, dirty, arc, txg, executor)`** (new pub, `dmu/objset.rs`) — the
  dnode commit seam (the C `dmu_set_object`-class form): `Dnode::set_block(0, 0, bp)` (or any
  block edit) updates only the in-memory bptree; the record must be re-serialized + persisted.
  `sync_dnode` = `dn.dnode_sync(dirty, …)` (copies the top-level blkptrs into the dnode tail) +
  `refresh_used` + `sync_dnode_record` — the same commit order as `set_bonus` /
  `set_bonuslen` / `free_range`. I2's read path does not need it (the ZAP is read through the
  shared substrate); **I3's write path will use it** for bonus/dnode commits.
- **Mutation guard** — a C-layout mount is **read-only** in I2: every `&mut self` entry point
  (`create` / `mkdir` / `unlink` / `rmdir` / `rename` / `link` / `write` / `truncate` / `setattr` /
  `set_projid` / `set_*_quota` / `set_*_objquota` / `set_dataset_quota` / `fsync` / `sync` /
  `recv`) returns `Error::NotSupported` on `Layout::C` (helper `require_zfsfs_layout`, called at
  the entry of each). Prevents silently writing native-layout records into a C dataset (object 1
  / object 3 are reserved in C ZPL — a mutation would allocate and corrupt them). I3 has landed the write translation and lifted the guard off the 9 core
  mutations (kept only on `set_projid`, the five `set_*` quota/objquota setters, and `recv`).
- **Fixture + test** (`zfsfs` test module, `MockExecutor`) — **landed as
  `c_layout_read_translation_and_mutation_gate`**: build a C-layout dataset via the DMU API —
  obj 2 = dir znode (`create_object(2, DBLKSZ, ot::ZNODE, ot::ZNODE, <264-B legacy bonus>, …)`
  + `os.write(2, 0, <micro ZAP block 0>)`, i.e. the ZAP in the dir znode's own object, +
  `Zap::open(sb, 1, 2, io)` + `zap.add(b"file", 4)`), obj 4 = file znode (bonus +
  `os.write(4, 0, data)`) → `Zfs::mount_c(…, sb, 1, TXG)` → assert `getattr(2)` is a dir with the
  bonus's mode / times / uid / gid, `readdir(2)` lists `file → 4`, `lookup(2, "file") == 4`,
  `getattr(4)` size / mode correct, `read(4, 0, len)` byte-exact, `read` on the dir is
  `IsADirectory`, a hole is `NotFound`, and a mutation (`write`) is refused with `NotSupported`.
- **Verify:** `cargo test -p oxidefs-zfs --lib` 1192 pass (new test + full suite);
  `cargo test -p oxidefs-fuse` green (223 lib + 8 + 1 doc); `cargo check` zero warnings.

**I3 — C znode write translation.** ✅ **DONE** (2026-10-14, green: `cargo test -p oxidefs-zfs --lib` 1193 pass, `cargo test -p oxidefs-server` green, zero warnings). The 9 core mutations (`create` / `mkdir` / `unlink` / `rmdir` / `rename` / `link` / `write` / `truncate` / `setattr`) translate to C dnode + 264-B legacy ZPL SA bonus + ZAP child-map writes through the DMU `Objset`; the `require_zfsfs_layout` guard is lifted off them (kept only on `set_projid`, the five `set_*` quota/objquota setters, and `recv`); zoid alloc is `Objset::next_object()`; record writes go through `write_c_znode_record` (`set_bonus` if the object exists, else `create_object` with a 264-B bonus); `commit_op` / `fsync` / `sync` are no-ops on `Layout::C` (every `Objset` mutation already persists the superblock — C is write-through, no ZIL). The oxidefs-server `zpl_mount_in_pool` / `ofs fs` routing is the follow-up — see §8.
- Translate zfsfs mutations (`create` / `mkdir` / `write` / `truncate` / `setattr` / `rename` /
  `remove`) into C dnode + SA bonus + ZAP child-map writes through the DMU `Objset`; let
  `assemble_data_root` (G3.1) pack them into the C dnode array at `sync`.
- **Verify:** `zpl_mount_in_pool` → `create` / `write` a file → `sync` (→ `assemble_data_root`) →
  C-layout re-read (via the I2 read path) returns the bytes byte-exact.

**Front-end routing + reimport-visibility (Test B).** ✅ **DONE** (2026-10-14, green:
`cargo test -p oxidefs-zfs --lib` 1195 pass, `cargo test -p oxidefs-server` green, zero warnings).
The `zpl_mount_in_pool` front-end mounts a C dataset **in an imported pool** and drives the I1–I3
read/write path over it; `ofs fs` routes the in-pool case to it. Proven by
`zpl_mount_in_pool_writes_are_c_visible_after_reimport` (engine.rs): a B→A pool
(`SpaPool::create` + `create_dataset`) is mounted, a file created + written + read, committed,
re-imported, and re-read byte-exact (lookup / getattr / read / sorted-readdir), with **obj 2 absent**
(a C dataset has no zfsfs object 1/2) — the I1–I3 write path is C-visible end-to-end. Two engine
fixes it exposed:
- **SA bonus layout decode** (`sa/abi.rs` `sa_lot_parse`): the C `SA_LAYOUTS` ZAP value is a **bare
  little-endian u16 array** (`count = len/2`), not the engine's `[u32 count][u16 attrs…]` framing.
  `sa_lot_parse` now tries the engine framing first (engine-written pools keep working) then falls
  back to the C bare form — without it, layout 2 failed to load and every C bonus attr decoded from
  the wrong offset (mode → garbage).
- **C zoid allocation** (`dmu/objset.rs` `Objset::next_zoid` + `zfsfs/fs.rs` `alloc_zoid`): C zoids
  extend **past the reserved skeleton** (master node + SA objects + root), so the first new zoid is
  `max(in-use) + 1`, not `next_object`'s lowest-free. On the golden skeleton `{1,32,33,34,35,36}` the
  old `next_object()` handed out the colliding **2**; `next_zoid` hands out **37**. `next_object` is
  left lowest-free for MOS / hole-reuse. Pinned by
  `dmu::objset::tests::next_zoid_extends_past_the_highest_skeleton_object`.

**I4 — the k4 A→B live gate.** *(hazardous — run only with supervision)*
- Extend `tests/parity/k4_matrix.sh` A→B with the recipe in §0. All C commands `timeout`-bounded;
  throwaway `k4a2b` pool; never touch host pools.

## 4. Validation strategy

- **In-env (safe):** each of I1–I3 lands with a `MockExecutor` / std unit test
  (`cargo test -p oxidefs-zfs --lib`, `cargo test -p oxidefs-fuse`). C-layout fixtures are built
  in-test via the DMU API (the G3.1 pattern) — no live interop.
- **Live (hazardous):** I4's gate is the only true C-interop proof, and `42_PLAN_K9.md` flags it
  "**reboot-expected on a wedge (D-state zpool ignores SIGKILL)**." Always `timeout`-bounded,
  throwaway pool, never host pools, run only with explicit supervision.
- **Guard (do not regress the C-pinned surface):** `space_available()` / `zpool list` FREE/ALLOC;
  quota / reservation (P2.46/47/48); `dsl` used / refer / usedsnap; byte-exact blkptr /
  `dva_reserved` roundtrips. `cargo test -p oxidefs-zfs --lib` stays green after every increment.

## 5. Risks / decision points

- **R1 (scope).** I2/I3 are the K8a-class ZPL layout divergence — the large core. I1 is bounded.
  A→B **read** parity (I1 + I2) is a much smaller, shippable slice than A→B **write**
  (I1 + I2 + I3). **Decision: land the read half (I1 + I2) first, or go straight for write?**
- **R2 (entanglement).** I2/I3 share the spine with the cross-backend ZPL layout (spine #3). Landing
  them here partially satisfies #3 — coordinate so the two spine items don't duplicate work.
- **R3 (validation).** I1–I3's unit tests are necessary but **not sufficient** for C interop; only
  I4's live gate proves it, and I4 is hazardous.

## 6. File surface / code map

- `oxidefs-zfs/src/zfsfs/fs.rs` — `Zfs` / `Inner`, `init`, `mount`, the VFS ops (I1 refactor +
  I2/I3 znode translation).
- `oxidefs-zfs/src/zfsfs/abi.rs` — `ZnodeRecord` (the native record; the I2/I3 translation target).
- `oxidefs-zfs/src/dsl/pool.rs` — `open_dataset_objset` / `close_dataset_objset` /
  `assemble_data_root` / `sync` (G3.1/G3.2, already green).
- `oxidefs-server/src/engine.rs` — `zpl_mount` / `zpl_create` / `zpl_vdev_path` / `zpl_space_sink`
  / `zpl_mount_in_pool` (I2/I3: the in-pool mount + Test B live in this crate after the `714edf6`
  fuse→server split).
- `commands/ofs/src/fs.rs` — `fs_mount` (I2/I3: route the in-pool case to `zpl_mount_in_pool`).
- `tests/parity/k4_matrix.sh` — the A→B live gate (I4).

## 7. Sequencing + guardrails

I1 (green) → I2 (green) → I3 (green) → I4 (green, supervised). Do not regress the C-pinned surface.
K8a (B→A: OpenZFS reads an OxideFS pool) is **done** (P0.6) — do **not** re-scope it.

## 8. This turn

**I1 + I2 + I3 + the front-end routing are landed** (green: Test B proves oxide writes are
C-visible after reimport), and the C-layout write path is now proven **C-visible end-to-end on a
live B→A (oxide-origin) pool** — `zpool import` → `ls`/`stat`/`open`/`md5sum` byte-exact, `zdb -vv`
clean (`52a34b3`/`c1ad163`/`260fe5f`). **Next:** I4 — the k4 A→B **live** gate (§3 I4): the recipe
is implemented in `tests/parity/k4_matrix.sh` (A→B data-write + no-clobber + both-direction cmp
legs), but the **supervised live run** is the open item (hazardous — reboot-expected on a wedge;
run only with supervision, `timeout`-bounded, throwaway pool, never host pools). Do not regress the
C-pinned surface.

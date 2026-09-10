# The ZFS-compatible engine — layer plans (bottom-up)

> This is the **layer-by-layer construction plan** for the OxideFS on-disk engine.
> It complements the **operation-organized** `PLAN_K0.md`…`PLAN_K8.md` (which are
> ordered by *user-visible* capability: create/status/destroy/import/…): those say
> *what the CLI must do*; these say *how the engine is built, layer by layer, from
> the I/O floor up to the POSIX surface and the volume layer*.
>
> **Scope lens (this whole set):** every layer is specified for the parts needed to
> support pools built from **single-disk vdevs** (`VDEV_TYPE_DISK`) and **mirror
> vdevs** (`VDEV_TYPE_MIRROR`) — plus the two vdev types that are *always* present in
> any pool, `VDEV_TYPE_ROOT` (top wrapper) and the per-leaf **label** wrapper.
> **Everything else is deferred** (see §3). The single/mirror lens is what makes this
> a tractable, shippable subset; each layer file states its own in-scope/deferred cut.
>
> **North star (unchanged from the K-plan family):** on-disk + wire **binary
> parity** with OpenZFS — a pool a given layer builds must be importable, readable,
> and verifiable against an OpenZFS pool (see `PLAN_binary_compatibility.md`).

---

## 1. The nine layers (bottom-up)

| # | Layer | Rust home (`oxidefs-zfs::`) | C source (`module/zfs/`) | One-line role |
|---|-------|------------------------------|---------------------------|---------------|
| 1 | **ZIO**   | `::io` (checksum `::chksum`, compress `::compress`) | `zio.c`, `zio_checksum.c`, `zfs_chksum.c`, `zio_compress.c`, `lz4.c` | The I/O object model: a tagged, checksummed, compressed I/O request with a pipeline, error model, and completion. Every layer's I/O funnels through this. |
| 2 | **SPA** *(the focus)* | `::vdev` (+`::metaslab`, `::txg`, `::spa`) | `vdev.c` (disk/label/root inline), `vdev_mirror.c`, `vdev_label` (in `vdev.c`/`vdev_impl.h`), `metaslab.c`, `txg.c`, `spa.c` | The physical I/O engine: a tree of vdevs (single + mirror), 4×1MiB v2 labels, per-leaf allocation (metaslab), and the txg commit engine. This is where a *pool* is created/imported/destroyed and where single/mirror behavior lives. |
| 3 | **ARC** | `::arc` | `arc.c` | The buffer cache: in-memory blocks, read/write-through policy, and the read path the data layers call. MVP: a simple, correct cache (per K2). |
| 4 | **DMU** | `::dmu` (+`::bptree`, `::sa`, `::dnode`, `::dbuf`) | `dbuf.c`, `dnode.c`, `dnode_sync.c`, `dmu.c`, `dmu_tx.c`, `dmu_zfetch.c`, `dmu_objset.c`, `bptree.c`, `sa.c`, `sa_impl.c` | Data objects: the dnode/dbuf block abstraction, the B-tree, transaction commit (`dmu_tx`), and the objset (an addressable block namespace). |
| 5 | **ZAP** | `::zap` | `zap.c`, `zap_impl.c`, `zap_leaf.c`, `zap_micro.c` | The attribute processor: an on-disk dictionary (key→value) built from DMU blocks. The substrate for pool config, dataset names, and `sa` records. |
| 6 | **ZIL** | `::zil` | `zil.c` | The intent log: a durable, ordered log of mutations committed per `dmu_tx`, replayed on crash. Small; needed for `fsync`/`O_SYNC` correctness (K4). |
| 7 | **DSL** | `::dsl` | `dsl_pool.c`, `dsl_dataset.c`, `dsl_dir.c`, `dsl_prop.c`, `dsl_synctask.c`, `dsl_destroy.c`, `dsl_deadlist.c`, `dsl_bookmark.c`, `dsl_userhold.c` | The dataset layer: a pool's dataset tree (objsets), the name→objset map, properties, and the sync/commit that ties DMU+SPA+ZAP+ZIL together. |
| 8 | **ZPL** | `::zfsfs` (VFS ops in `oxidefs-kmodule::vfs`) | `zfs_vnops.c`, `zfs_znode.c`, `zfs_sa.c`, `zfs_fuid.c` | The POSIX filesystem: VFS inode ops over a DSL dataset, with ZIL-backed sync. |
| 9 | **ZVOL** | `::zvol` (VFS ops in `oxidefs-kmodule::vfs`) | `zfs_vnops.c` (`zvol_read`/`zvol_write`), `dsl_dataset.c` (volume type) | The block-device dataset: read/write a raw byte range mapped onto DMU blocks over a DSL dataset. |

**New crate (K2+ prerequisite):** `oxidefs-zfs` is not yet in the workspace
(`Cargo.toml` `members`). Creating it is the first engineering task of this set —
see §6. Its modules (`::io`, `::vdev`, `::arc`, …) are the homes above.

---

## 2. Dependency DAG and build order

```mermaid
graph TD
    subgraph bottom["floor — fewest dependencies"]
        ZIO["1 · ZIO<br/>zio · checksum · compress"]
    end
    subgraph physical["physical I/O (the single/mirror focus)"]
        SPAIO["2 · SPA: vdev I/O engine<br/>single + mirror + labels"]
    end
    subgraph data["data + metadata"]
        ARC["3 · ARC<br/>buffer cache"]
        DMU["4 · DMU<br/>dnode·dbuf·bptree·tx"]
        ZAP["5 · ZAP<br/>dictionary"]
    end
    subgraph upper["pool + datasets + surfaces"]
        ZIL["6 · ZIL<br/>intent log"]
        SPAP["2 · SPA: pool layer<br/>metaslab·txg·spa"]
        DSL["7 · DSL<br/>pool·dataset·dir·prop·sync"]
        ZPL["8 · ZPL<br/>POSIX"]
        ZVOL["9 · ZVOL<br/>volume"]
    end

    ZIO --> SPAIO
    ZIO --> ARC
    SPAIO --> ARC
    ARC --> DMU
    ZIO --> DMU
    DMU --> ZAP
    ZIO --> ZIL
    SPAIO --> ZIL
    DMU --> SPAP
    ZAP --> SPAP
    ZIL --> SPAP
    SPAIO --> SPAP
    SPAP --> DSL
    DMU --> DSL
    ZAP --> DSL
    ZIL --> DSL
    DSL --> ZPL
    DMU --> ZPL
    ZIL --> ZPL
    DSL --> ZVOL
    DMU --> ZVOL
```

**Build order** (what to implement first; respects the DAG and breaks the one
real cycle — *SPA-pool → DMU → ARC → vdev-I/O* — by building the vdev I/O engine
before the pool layer that stores its metadata):

1. **ZIO** — I/O object, checksum, compress, pipeline, completion/error model.
   *(testable with no disk: pure logic + a mock block backend)*
2. **SPA — vdev I/O engine**: single-disk + mirror vdevs, v2 labels, vdev state
   machine, I/O routing (`vdev_io_start`/`vdev_io_done`). *(testable with mock
   ZIO + an in-memory `BlockIo`; the single/mirror I/O logic is the star of the
   show and is fully std-testable)*
3. **ARC** — buffer cache (simple MVP variant).
4. **DMU** — dbuf/dnode/dmu/dmu_tx/bptree/sa.
5. **ZAP** — dictionary (leaf + micro).
6. **ZIL** — intent log.
7. **SPA — pool layer**: metaslab, txg commit, `spa_create`/`spa_import`/
   `spa_destroy`, pool config via ZAP. *(wires the vdev engine + DMU + ZAP + ZIL
   into an importable/creatable pool)*
8. **DSL** — pool/dataset/dir/prop/sync/deadlist.
9. **ZPL** and **ZVOL** — the two POSIX/block surfaces (independent of each other).

> Note: steps 2 and 7 are one file (`PLAN_LAYER_02_spa.md`) because they are the
> same C subsystem (`vdev.c` + `metaslab.c` + `txg.c` + `spa.c`). The file is
> sequenced so the **vdev I/O engine is built and unit-tested first** (it depends
> only on ZIO), then the **pool layer** (which needs DMU/ZAP/ZIL) is layered on.

---

## 3. Deferred (out of scope for this set) — vdev topology & features

These are **not** part of the single/mirror stack and return `ENOSYS`/`ENOTSUP`
with OpenZFS-identical error text (per K8 parity sweep):

| Deferred | Why deferred |
|----------|--------------|
| `VDEV_TYPE_RAIDZ` (`raidz`/`raidz2`/`raidz3`) | Different I/O (erasure) + different label/metaslab layout; large, distinct subsystem. |
| `VDEV_TYPE_DRAID` (+ `dspare`) | Modern replacement for raidz; even larger. |
| `VDEV_TYPE_CONCAT` | Multi-device logical addressing; not needed for the MVP pool shapes. |
| `VDEV_TYPE_LOG` (SLOG) | Separate ZIL backing device + its own vdev path; ZIL in this set writes to the data pool. |
| `VDEV_TYPE_L2CACHE` (L2ARC) | Separate ARC write-behind subsystem (`l2arc`). |
| `VDEV_TYPE_SPARE` (hot-spare) | Spare pool + online-fault replacement; distinct machinery. |
| Vdev **topology mutation** (`attach`/`replace`/`detach`/`remove`/`add` → single→mirror) | `vdev_rebuild.c` + resilver — belongs to **K7**, not this stack build. |
| Encryption, dedup (`ddt_*`), special vdev | Out of scope for MVP (K2 §1.3). |

**Always present (never deferred):** `VDEV_TYPE_ROOT` and the **label** wrapper —
every pool has them, so they are *in* scope and part of the single/mirror plan.

---

## 4. Cross-cutting constraints (apply to every layer file)

These are decided once, here, and every layer file assumes them:

1. **`no_std` core.** The engine runs in-kernel (K1 module). `oxidefs-zfs` must
   compile `no_std`; all I/O goes through the `oxidefs-kernel` traits (`BlockIo`,
   `FdIo`, alloc). The std build is for **unit tests only** (K1 established the
   `MemFdIo` / in-memory `BlockIo` test backends).
2. **Locking / concurrency.** Mirror I/O is concurrent (fan-out to N children,
   first-error/first-success semantics). Use the existing `oxidefs-safe` spinlock
   + the `Send + Sync` rule from K1 (`std::sync::Mutex` in test backends, never
   `RefCell`). Deadlock-avoidance ordering is specified per layer.
3. **Error model.** One `oxidefs-core::error` type across the engine; errno mapping
   at the ioctl boundary is unchanged (K0/K1). I/O errors carry a
   `zio_error_t`-equivalent class (see ZIO §4) so the vdev layer can do
   retry/skip/repair correctly.
4. **Checksum default = fletcher4; compress default = lz4** (OpenZFS pool
   defaults), both selected per-dataset via the DSL property; ZIO carries the
   selected algorithm + blocksize.
5. **On-disk ABI parity.** Any structure a layer writes to disk must byte-match
   OpenZFS. The oracles are the binary-compat checks in
   `PLAN_binary_compatibility.md` (label structural compare for SPA; golden offsets
   for ABI mirrors; stream/state equivalence higher up).
6. **Determinism / masking.** `spa_guid`, `vdev_guid`, paths, and txg-dependent
   counters are the only fields allowed to differ between a Rust-created and an
   OpenZFS-created pool (mask in the test harness).
7. **K-module surface unchanged.** This set does not add ioctls; it fills in the
   `ENOSYS` handlers K1 registered (pool create/status/destroy → K2 gate; datasets
   → K4; scrub/attach → K7). The wire/ABI is fixed by K0.

---

## 5. What "done" means per layer (gate map)

Each layer's green gate is a subset of the K-plan gates + the harness IDs in
`PLAN_integration_test_harness.md`. The layer→gate map:

| Layer | Unblocks / proven by |
|-------|----------------------|
| ZIO   | Unit: checksum/compress round-trips; I/O pipeline completes. P01/P02 (via SPA). |
| SPA   | **P01** (single create), **P02** (mirror create), **P03** (status, config tree), **P04** (destroy, labels cleared). Binary-compat check **#3 (label structural compare)**. P07–P09 (scrub/attach) build on it (K7). |
| ARC   | Unit: read/write-through, eviction. Data integrity under the P01–P04 loads. |
| DMU   | Unit: dnode/dbuf alloc, bptree, txg commit. Objset read/write in P01/P02. |
| ZAP   | Unit: put/get/delete, overflow to leaves. Pool config + dataset names (K2/K4). |
| ZIL   | Unit: commit/replay. fsync correctness (K4, D04). |
| DSL   | **P01** (pool create = `dsl_pool_create`), **D01–D03** (dataset lifecycle, K4), snap/clone (K5). |
| ZPL   | **D01–D04** (create/list/destroy/mount+I/O, K4). |
| ZVOL  | `ofs create -V` volume; block I/O; (out of MVP core — parity error text until enabled; see K4 §1.2). |

---

## 6. First engineering task (all layers depend on it)

Create the `oxidefs-zfs` crate:

```
crates/oxidefs-zfs/Cargo.toml     # no_std, deps: oxidefs-core, oxidefs-nvpair,
                                  #   oxidefs-kernel (BlockIo/FdIo), oxidefs-safe
crates/oxidefs-zfs/src/lib.rs     # pub mod io; pub mod vdev; pub mod arc; ...
```

- Add to `Cargo.toml` `[workspace] members` + `[workspace.dependencies]`.
- `no_std` by default; `#[cfg(std)]` test-only modules use `oxidefs-kernel` std
  backends.
- This is the shared home for **all nine layers**; the layer files define its
  internal module layout and port lists. Do the ZIO layer first (fewest
  dependencies, most broadly reused).

---

## 7. See also

- `PLAN_K0.md`…`PLAN_K8.md` — the operation-organized phases these layers implement.
- `PLAN_binary_compatibility.md` — the ABI/oracle checks that define "matches OpenZFS."
- `PLAN_integration_test_harness.md` — the P/D/S/X/I test IDs that gate each layer.
- `PLAN_LAYER_01_zio.md` … `PLAN_LAYER_09_zvol.md` — the per-layer detailed plans.

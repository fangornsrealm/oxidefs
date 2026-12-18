# K8 — MOS persistence (the import unblocker) + hardening & docs

> One part of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §7-K8 + §9/§10/§11).
>
> **Prerequisite split (discovered 2026-09-18 — see §0):**
> - **K8a — MOS persistence** (the on-disk MOS) is a **PREREQUISITE**, not the tail.
>   It lands **before K3's cross-backend import parity (the
>   OpenZFS-imports-OxideFS direction) and before I01/I02 full interop**. It builds
>   on **K0 + K2** (the SPA engine, the `ub_rootbp` wire field, the `Objset`/`Zap`/
>   `DmuSuperblock` primitives) — it does **not** need K3–K7.
> - **K8b — hardening & docs** (errno parity, error states, README, CI, fuzzing) is
>   the **final polish** and needs **K0–K7 all green** (full MVP surface + interop).

**Phase goal / scope**
- **K8a** closes the one open binary-compat gap that blocks *every*
  "OpenZFS reads an OxideFS pool" interop test: persist a **genuine ZFS-format MOS**
  (meta dnode + `objset_phys_t` + the pool's ZAPs) and point the uberblock's
  `ub_rootbp` at it — so OpenZFS's `zpool import` of an OxideFS pool reaches
  **ONLINE** instead of panicking at MOS load.
- **K8b** turns a working MVP into a defensible, shippable one: error/message
  parity, robust CI for the parity harness, fuzzing of the wire codec, and a
  quickstart. It is the gate that proves the whole plan end-to-end.

---

## 0. Discovery — K8a is a prerequisite, not the last step

The original ordering assumed a strict line:
`K0 → K1 → K2 → K3 → … → K7 → K8`, with K8 as the "hardening" tail. That is wrong
for one item.

**Fact (discovered 2026-09-18, K2 gate-3):** an OxideFS-created (K2) pool writes
`ub_rootbp` = **HOLE** (all-zero `blkptr_t`). At `zpool import`, OpenZFS reads
`ub_rootbp` → the MOS meta dnode (obj 0) → `objset_phys_t` → the pool's ZAPs
(`module/zfs/dmu_objset.c:686` `dmu_objset_open_impl`, then
`dnode_special_open(..., DMU_META_DNODE_OBJECT)`). On a K2 pool that read hits a
HOLE → `zio_buf_alloc(0)` → `VERIFY` → `spl_panic`; the `zpool` thread hangs in
D-state and the `zfs` module is **wedged until a reboot**. Both `zpool import`
(list) and `zpool import <name>` (by-name) do this.

The reason is in the K2 engine: it keeps the pool's metadata as a **custom,
self-described superblock blob** (magic `0x323134554D44584F`; a hand-rolled space
allocator + objset registry in `dmu/space.rs` + `dsl/pool.rs`) written at a fixed
offset, and it **never writes `ub_rootbp`** and **never lays the MOS out in the
ZFS on-disk format** (the meta dnode / `objset_phys_t` / the pool-state /
pool-config / metaslab ZAPs / the dataset objects). From OpenZFS's point of view
there is simply no MOS to read.

**Consequence (the dependency inversion):** the moment the plan promises
"OpenZFS can import an OxideFS pool" — which **K3's import parity**, **K4–K7's
cross-backend interop (the side where OpenZFS is the reader)**, and **I01/I02 full
interop** all do — that promise is only real once **K8a lands**. K8a is therefore
a *prerequisite of K3's cross-backend parity*, not the final phase.

> **Direction naming** (used in K3–K8 and the harness):
> - **OpenZFS-imports-OxideFS** — OxideFS creates the pool, OpenZFS reads it.
>   **Blocked today; unblocked by K8a.** This is the user-facing discovery.
> - **OxideFS-imports-OpenZFS** — OpenZFS creates the pool, OxideFS reads it.
>   Needs K3's `spa_load` to *parse* a ZFS MOS (K8a step 4); see `PLAN_K3.md` §2.

---

## 1. Dependency graph (what must be true before each feature)

A feature may be implemented as soon as **every** row it depends on is green.
The new edge is **K8a → K3-import-parity(OpenZFS-imports-OxideFS) → …**, which
inverts the naive ordering.

| Feature (green when) | Depends on | Note |
|---|---|---|
| **K0** wire/ABI | — | `ZFS_IOC_*`, `zfs_cmd_t`, nvlist codec; the `ub_rootbp` field in `vdev/label.rs`. |
| **K1** kernel module | K0 | loadable `/dev/oxidefs`, dispatch table + secpolicy. |
| **K2** pool core (create/status/destroy) | K0, K1 | SPA engine; **writes labels + a custom (non-ZFS) MOS blob; `ub_rootbp` = HOLE.** |
| **K8a** MOS persistence ← **new** | **K0, K2** | Re-layout the MOS in the ZFS on-disk format + set `ub_rootbp`. Needs only the engine + wire structs; **not K3–K7.** |
| **K3** import/export parity | K2 **(+ K8a for the OpenZFS-imports-OxideFS direction)** | OxideFS-imports-OpenZFS needs K3's read path (K8a step 4). |
| **K4** datasets / **K5** snapshots / **K6** send-recv / **K7** scrub | K3 (each builds on the previous) | **Any interop test whose OpenZFS side *reads* an OxideFS-created pool is gated on K8a.** |
| **I01 / I02** full interop | K0–K7 **+ K8a** | The plan's ultimate proof; K8a is mandatory for the OxideFS-created-pool side. |
| **K8b** hardening & docs | K0–K7 | Final polish; independent of K8a, but **both** must be green for "done". |

**Ordering that respects the discovery:**

```
K0 → K1 → K2 →  K8a  → K3 → K4 → K5 → K6 → K7 → K8b → I01/I02
                 ▲
                 └─ can start the moment K2 is green; must be merged
                    BEFORE K3 cross-backend import parity & before I01/I02
```

K8a does not wait for K3–K7 (it re-lays K2's on-disk format), but it **must be
merged before K3's cross-backend import parity and before I01/I02 are claimed
green**, because those tests import an OxideFS-created pool in the OpenZFS
direction.

---

## 2. K8a — Persist a ZFS-format MOS (the import unblocker)

**Goal:** after `opool create`, an OxideFS pool is a **valid ZFS pool** (modulo
per-pool GUIDs/name) **and** importable by OpenZFS: `zpool import <pool>` →
`zpool status` **ONLINE**, with `zdb -dd` showing the ~46-object MOS. This is the
K2 gate-3 **"IMPORTED"** class (today it is **"DISCOVERED"** — see
`tests/parity/gate3.sh`).

**Already in place (do not re-build):**
- `dmu/phys.rs` — the exact on-disk wire structs: `DnodePhys` (512 B =
  `dnode_phys_t`), `ZilHeader` (192 B = `zil_header_t`), `ObjsetPhys`
  (4096 B = `objset_phys_t`), plus `blkptr_raw_to_bytes`/`from_bytes`. Sizes are
  unit-tested against the C header.
- `vdev/label.rs` — `Uberblock` incl. `ub_rootbp` (byte 40..168, a 128-byte
  `blkptr_t`) + `to_bytes`/`from_bytes`/`byteswap`; `update()` currently leaves
  `ub_rootbp` all-zero ("a HOLE until a MOS exists").
- `dmu/space.rs` — `DmuSuperblock` (the in-memory space allocator + objset
  registry) with `serialize`/`deserialize`; `DmuSpace` (the block allocator).
- `dmu/objset.rs`, `zap/*`, `dsl/pool.rs` — the `Objset`, `Zap`, and `DslPool`
  (name→dsobj map + dataset registry) primitives K2 already uses to *write*.

**What is missing (the work):** K2's persistent state is a **custom blob** at a
fixed offset, and `ub_rootbp` is never set. K8a redirects the **write** path to
the **ZFS MOS layout** and sets `ub_rootbp`, then makes the **read** path
consume it.

### Steps (in order)

**Step 1 — Assemble the MOS meta dnode (obj 0) + `objset_phys_t`; set `ub_rootbp`.**
- Build `ObjsetPhys` (`dmu/phys.rs`) for the MOS: `os_meta_dnode` = the obj-0
  `DnodePhys` (512 B) describing the MOS dnode; `os_zil_header`; `os_type`; the
  portable/local MACs; the trailing `blkptr_t` ZAP roots for the pool's ZAPs.
- Write that **4096-byte block** (its content is the `objset_phys_t`) into the
  MOS's allocated block in the data region, via the existing block-write path
  (the `Objset`/`zio` pipeline K2 already uses; if it does not yet emit the
  3-DVA replicated gang layout the meta dnode requires, add it — the DVAs +
  `blk_prop` are already representable in `vdev/label.rs`).
- **Set `ub_rootbp`** to the blkptr for that block (primary + secondary DVAs,
  `blk_prop` level/type, `logical_birth` = create txg) and rewrite the uberblock
  to **all 4 labels** (`vdev/label.rs::Uberblock::update`).
- C reference: `dsl_pool_create` / `dmu_objset_create` (the `os_phys` assembly);
  `vdev_uberblock_write` (`spa.c`) — where C stamps `ub_rootbp`.
- **Verify:** `tests/parity/mos_dump.py <K2 image>` flips **HOLE → NON-HOLE** with
  a valid `blkptr_t` (level, type, 3 DVAs, checksum); `label_compare.py
  --compare-rootbp` no longer reports `ub_rootbp` as the diff.

**Step 2 — Lay out the pool's state as the ZFS MOS objects (ZAP-backed).**
- Home the pool's authoritative state in the real MOS objects instead of the
  custom blob (object numbers per the C `dsl_pool` layout / `zdb -dd`; the
  existing K2 note already pins state=config/metaslab at objs 2/3/4):
  - **pool-state ZAP (obj 2)** — `dsobj`, pool guid, next-dsobj, etc. (C
    `dsl_pool_state_*`).
  - **pool-config ZAP (obj 3)** — vdev config, feature bits, ashift (C
    `dsl_pool_config_*`).
  - **metaslab array ZAP (obj 4)** — the free-space state (C `metaslab` array).
  - **name→dsobj ZAP (C `dp_names`)** — the map K2 already keeps (today its
    "name ZAP"), re-homed to the ZFS object number + ZAP format.
  - **dataset objects (obj 6+)** — each dataset's `dsl_dataset_phys_t` (block 0)
    + bonus, in real `DnodePhys` format + a props ZAP (C `dsl_dataset_create_sync`).
- Reconcile the in-memory `DmuSuperblock` with these ZAPs: the space allocator's
  free list must be reconstructable from the metaslab array ZAP (obj 4); the
  objset registry from the pool-state ZAP (obj 2) + dataset objects.
- **Verify:** `zdb -dd <K2 pool>` (in the C oracle) shows the MOS with obj 0 =
  meta dnode and the pool ZAPs populated; `zpool status` reports it as importable.

**Step 3 — Write the MOS on every txg commit, not just create.**
- Each `DslPool::sync` must persist the changed MOS: space-allocator deltas →
  metaslab array ZAP (obj 4); dataset/objset changes → dataset objects +
  pool-state ZAP (obj 2); then update `ub_rootbp`'s `logical_birth` / the meta
  dnode and the uberblock (txg + rootbp) to all 4 labels.
- The custom `DmuSuperblock::serialize`/`deserialize` blob is **superseded** by
  the ZAP-backed layout; keep it only as an in-memory fast path (or remove it).
- C reference: `dsl_pool_sync` / `dsl_pool_sync_more` (per-txg MOS write),
  `vdev_uberblock_write`.
- **Verify:** create pool → write a dataset → `zpool import` in OpenZFS →
  `zpool status` ONLINE with correct used/available; `zdb -dd` shows the dataset
  object + props.

**Step 4 — Make the read path consume the ZFS MOS (import / reopen).**
- `DslPool::open` / `read_superblock` must read `ub_rootbp` → meta dnode →
  `objset_phys_t` → the ZAPs, and reconstruct the in-memory state (space
  allocator from the metaslab array ZAP, objset registry from the pool-state ZAP,
  datasets from the dataset objects). This is the **OxideFS-imports-OpenZFS**
  direction and also makes OxideFS's own close/reopen match on-disk state.
- C reference: `dsl_pool_open`, `dmu_objset_open_impl` (reads `ub_rootbp` into
  `os_phys`, then ZAP reads).
- **Verify:** import an OpenZFS-created pool in OxideFS → `opool status` ONLINE;
  cross-check `zdb -dd` vs `zpool status`.

**Step 5 — Close the K2 gate-3 gap (the green bar).**
- `tests/parity/gate3.sh` (default): `label_compare.py --compare-rootbp` → PASS
  (the `ub_rootbp` diff is gone); `mos_dump.py` → K2 image **NON-HOLE**.
- `tests/parity/gate3.sh G3_IMPORT=1`: `zpool import <K2 pool>` →
  `zpool status` **ONLINE** (the "IMPORTED" class); no more `zio_buf_alloc(0)`
  panic / wedged module.
- `zdb -dd <K2 pool>`: obj 0 meta dnode, the pool ZAPs present, ~46 objects.
- `cargo test --workspace` green (new `dmu/phys` + `dsl/pool` + `vdev/label`
  MOS-assembly unit tests).

**Gate — K8a is done when ALL of the following hold:**
1. `mos_dump.py` reports the K2 image **NON-HOLE** (a real, non-zero `ub_rootbp`
   with a valid `blkptr_t` + a checksummed target block).
2. `label_compare.py --compare-rootbp` is **green** (the only prior structural
   diff — `ub_rootbp` — is gone).
3. `gate3.sh G3_IMPORT=1` reaches the **IMPORTED** class: `zpool import <K2 pool>`
   → `zpool status` ONLINE, **without** wedging the `zfs` module.
4. `zdb -dd` on an OpenZFS build shows the ZFS-format MOS (obj 0 meta dnode; the
   pool ZAPs; ~46 objects).
5. `cargo test --workspace` green with the new MOS-assembly tests.

---

## 3. K8b — Hardening & docs (the final polish; needs K0–K7)

1. **errno/message parity sweep** — every MVP ioctl boundary returns the same
   errno *and* the same human-readable error text as OpenZFS for the same
   unsupported/failed option. Enforce `ENOSYS`/`ENOTSUP` (same message) for
   everything out of scope (encryption, dedup, zvol, …) at the ioctl boundary;
   CLI emits the same error text OpenZFS emits for unsupported options.
2. **`zpool status` error states** — OFFLINE/FAULTED (and other degraded states)
   display must match OpenZFS field-for-field.
3. **README quickstart** — how to build, load the module, and run the MVP ops
   against both backends, including the FUSE fallback deviation if taken.
4. **CI for the parity harness** — run `tests/parity/` (root + loop devices) in CI:
   `make parity [BACKEND=zfs|oxide] [--interop]`; results in `tests/parity/results/`;
   exit non-zero on first red.
5. **Fuzzing** — fuzz the nvlist codec (`oxidefs-nvpair`) and assert
   `zfs_cmd_t` size invariance (guards against silent ABI drift).

**Final end-to-end interop (the plan's ultimate proof) — requires K8a:**
- **I01** full interop A→B: OpenZFS: create pool, mirror, datasets, snap, clone,
  file md5 → export → OxideFS: import, status, list, mount, I/O, scrub, destroy
  dataset, export → OpenZFS: import, md5 verify, destroy.
- **I02** full interop B→A: same as I01 reversed.
These run **last, root-only, serialized** (see `PLAN_integration_test_harness.md`
execution notes). Both import an OxideFS-created pool in the OpenZFS direction,
so **K8a is a hard prerequisite** — without it, I01/I02 panic the kernel at MOS
load and cannot be run.

---

## 4. Checking (green gate)

**Gate — K8 (and therefore the whole MVP) is done when ALL of the following hold:**
1. **K8a gate (§2) green** — `gate3.sh G3_IMPORT=1` = **IMPORTED**; the
   OpenZFS-imports-OxideFS direction works (no MOS-load panic).
2. **errno/message parity sweep** passes for every MVP operation (compare CLI stderr
   + exit code against OpenZFS).
3. **Error-state `status`** (OFFLINE/FAULTED) matches OpenZFS output (normalized diff).
4. **CI is green**: the full `tests/parity/` harness passes for both backends,
   including all `X` cross-backend tests and I01/I02 full interop.
5. **Fuzzing** finds no crash/UB in the nvlist codec, and `zfs_cmd_t` size invariance
   holds (golden-offset test from K0 stays green).
6. **README quickstart** is accurate (a fresh checkout can build, load, and run the
   MVP ops on both backends following the doc).
7. **Binary-compat suite green in CI** (all items in `PLAN_binary_compatibility.md`,
   re-run on every build).

**Success criteria this phase satisfies (the full definition of done):**
1. **CLI parity** — `opool`/`ofs` accept the same flags and print the same
   (field-wise) output as `zpool`/`zfs` for all MVP operations.
2. **Wire parity** — CLI + module interoperate with OpenZFS over the same protocol.
3. **On-disk parity** — pools/datasets created by one are usable by the other,
   checksum-verified — **including an OxideFS-created pool imported by OpenZFS,
   now unblocked by K8a** (was the K2 gate-3 "DISCOVERED" gap).
4. **Send/Recv parity** — streams interoperate incl. incremental + raw.
5. **Tests** — the harness in `PLAN_integration_test_harness.md` runs green for
   every MVP operation against both backends, including the cross-implementation
   interop tests.

---

## 5. Risks carried into K8 (mitigations to verify are in place)

| Risk | Impact | Mitigation (verify present) |
|------|--------|------------------------------|
| **K8a re-lays K2's on-disk format** (custom blob → ZFS MOS) | old OxideFS can't read new pools; the re-architecture is large | Land behind a superblock/MOS **format-version bump**; keep the custom-blob read path as a **legacy** path until K3–K7 + I01/I02 are green, then deprecate. Gate each step with `mos_dump.py` / `label_compare.py --compare-rootbp` so a partial layout never ships. |
| Two ZFS engines on one box | interop flakiness | `swap_backend()` serialized, pool-ownership check before swap, loop-device wipe on cleanup; interop tests run last, root-only. |
| Scope creep (encryption, dedup, zvol) | schedule | Hard `ENOSUP` at the ioctl boundary for everything not in scope; CLI emits the same error text OpenZFS emits for unsupported options. |
| Send stream nondeterminism | false test failures | Assert on *received state* + property sets, not byte equality. |
| ZIL crash-consistency gap | data-loss parity gap | `zil.c` ported minimally in K4, or crash-semantics difference documented in README. |

**See also:** `PLAN_integration_test_harness.md` (I01/I02 + execution),
`PLAN_binary_compatibility.md` (CI re-run of all binary-compat checks),
`PLAN_K2.md` (gate-3 **DISCOVERED/IMPORTED** — the gap K8a closes),
`tests/parity/gate3.sh` (the K8a green bar), `tests/parity/mos_dump.py`
(HOLE/NON-HOLE oracle), `PLAN_K0.md`…`PLAN_K7.md` (the phases K8 depends on /
hardens).

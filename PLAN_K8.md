# K8 — Hardening & docs

> One part of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §7-K8 + §9/§10/§11).
> **Prerequisite: K0–K7 all green** (full MVP surface works on both backends + interop).

**Phase goal / scope**
- Turn a working MVP into a defensible, shippable one: error/message parity,
  robust CI for the parity harness, fuzzing of the wire codec, and a quickstart.
- This is the final phase; it is the gate that proves the whole plan end-to-end.

---

## 1. Implementation (work items)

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
6. **Persist a ZFS-format MOS** (gate-3 K8 gap, tracked 2026-09-18) — the
   K2 SPA engine keeps its MOS in memory (`dmu/space.rs` space allocator +
   `dsl/pool.rs` object registry) and never writes `ub_rootbp`: a K2 pool
   carries a HOLE root block where a C pool carries the replicated 3-DVA
   `objset_phys_t`/DMU meta dnode (obj 0) → `dmu_superblock_t` →
   pool-config/state ZAPs (verified by `tests/parity/mos_dump.py` + `zdb -dd`).
   Until this lands, C's import of a K2 pool panics at MOS load
   (`zio_buf_alloc(0)` → `spl_panic`) and wedges the `zfs` module until a
   reboot — so gate-3's C ONLINE import stays the opt-in `G3_IMPORT=1`
   reboot-expected probe, and I01/I02 cannot go green.  Work: at pool create,
   allocate + persist the MOS objset in the data region (write `ub_rootbp` →
   `objset_phys_t` → `dmu_superblock_t` → pool-config ZAP (obj 3) →
   pool-state ZAP (obj 2) + metaslab array), then verify with
   `gate3.sh G3_IMPORT=1` (`zpool import` → ONLINE) and `zdb -dd`.

**Final end-to-end interop (the plan's ultimate proof):**
- **I01** full interop A→B: OpenZFS: create pool, mirror, datasets, snap, clone,
  file md5 → export → OxideFS: import, status, list, mount, I/O, scrub, destroy
  dataset, export → OpenZFS: import, md5 verify, destroy.
- **I02** full interop B→A: same as I01 reversed.
These run **last, root-only, serialized** (see `PLAN_integration_test_harness.md`
execution notes).

---

## 2. Checking (green gate)

**Gate — K8 (and therefore the whole MVP) is done when ALL of the following hold:**
1. **errno/message parity sweep** passes for every MVP operation (compare CLI stderr
   + exit code against OpenZFS).
2. **Error-state `status`** (OFFLINE/FAULTED) matches OpenZFS output (normalized diff).
3. **CI is green**: the full `tests/parity/` harness passes for both backends,
   including all `X` cross-backend tests and I01/I02 full interop.
4. **Fuzzing** finds no crash/UB in the nvlist codec, and `zfs_cmd_t` size invariance
   holds (golden-offset test from K0 stays green).
5. **README quickstart** is accurate (a fresh checkout can build, load, and run the
   MVP ops on both backends following the doc).
6. **Binary-compat suite green in CI** (all items in `PLAN_binary_compatibility.md`,
   re-run on every build).

**Success criteria this phase satisfies (the full definition of done):**
1. **CLI parity** — `opool`/`ofs` accept the same flags and print the same
   (field-wise) output as `zpool`/`zfs` for all MVP operations.
2. **Wire parity** — CLI + module interoperate with OpenZFS over the same protocol.
3. **On-disk parity** — pools/datasets created by one are usable by the other,
   checksum-verified.
4. **Send/Recv parity** — streams interoperate incl. incremental + raw.
5. **Tests** — the harness in `PLAN_integration_test_harness.md` runs green for
   every MVP operation against both backends, including the cross-implementation
   interop tests.

---

## 3. Risks carried into K8 (mitigations to verify are in place)

| Risk | Impact | Mitigation (verify present) |
|------|--------|------------------------------|
| Two ZFS engines on one box | interop flakiness | `swap_backend()` serialized, pool-ownership check before swap, loop-device wipe on cleanup; interop tests run last, root-only. |
| Scope creep (encryption, dedup, zvol) | schedule | Hard `ENOSUP` at the ioctl boundary for everything not in scope; CLI emits the same error text OpenZFS emits for unsupported options. |
| Send stream nondeterminism | false test failures | Assert on *received state* + property sets, not byte equality. |
| ZIL crash-consistency gap | data-loss parity gap | `zil.c` ported minimally in K4, or crash-semantics difference documented in README. |

**See also:** `PLAN_integration_test_harness.md` (I01/I02 + execution),
`PLAN_binary_compatibility.md` (CI re-run of all binary-compat checks),
`PLAN_K0.md`…`PLAN_K7.md` (the phases K8 hardens).

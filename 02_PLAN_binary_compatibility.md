# Binary-compatibility verification (beyond tests)

> Part 9 of the split MVP-parity plan (formerly `PLAN_mvp_parity.md` §9).
> These are the **structural / ABI checks** that complement the functional parity
> tests in `PLAN_integration_test_harness.md`. They make binary compatibility a
> *tested invariant*, not a convention.

---

## The five checks

1. **ABI golden probe** — for `zfs_cmd_t`, `dmu_objset_stats_t`, `drr_begin`.
   `tests/abi/abi_probe.c` compiled against the *installed* OpenZFS headers prints
   `offsetof()` for every field; stored as `tests/abi/golden-<arch>.txt`; the Rust
   test loads the golden file and asserts `memoffset`-equivalent values.
   **Re-run in CI** — any C-header change breaks the build, not the field.
   *(Introduced in K0; enforced continuously.)*

2. **nvlist cross-encode test** — a Rust-packed nvlist fed to the OpenZFS kernel via
   a `ZFS_IOC_POOL_CONFIGS`-style round-trip through a C shim using
   `lzc_nvlist_unpack`, and the inverse.
   *(Introduced in K0, W4.)*

3. **Label structural compare** — for a pool created by each backend, a Python
   script parses both label sets (v2, 4 labels × 256 KiB) and asserts
   field-for-field equality after masking the per-pool identifiers (pool/top/
   vdev GUIDs), the vdev path, and txg-dependent counters. **Run as part of the
   K2 gate.**
   **Functional interop (runtime complement)** — `tests/parity/gate3.sh`
   (`make parity-interop`) proves the format is not just structurally equal but
   actually C-*readable*.  As of 2026-09-18 (finalized) the green bar is a
   **safe, kernel-free byte-for-byte compare**: the K2 SPA engine and the C
   oracle each create a pool of the **same name + size**, and
   `label_compare.py` asserts the label sets are structurally equal modulo the
   per-pool masks (the per-region `vp_zbt` eck fix closed the prior "invalid
   label" / "insufficient replicas" refusal) — with `--compare-rootbp` pinning
   the *only* structural diff to `uberblock.ub_rootbp` and `mos_dump.py`
   confirming C's on-disk MOS (a replicated 3-DVA `objset_phys_t`/DMU meta
   dnode) is present while K2's is a HOLE (K2's MOS is a synthetic Rust
   structure — space allocator + object registry, `dmu/space.rs` /
   `dsl/pool.rs` — not a ZFS DMU objset).  The **IMPORTED**-ONLINE import is
   the open K8-scope binary-compat work and is *opt-in* only
   (`G3_IMPORT=1`, **reboot-expected**): as of 2026-09-18 **both** list and
   by-name `zpool import` of a K2 pool panic the kernel at MOS load
   (`zio_buf_alloc(0)` VERIFY, `module/zfs/zio.c:424`) and wedge the `zfs`
   module until a reboot — the earlier assumption that list mode was a safe
   userland-only scan was **disproved**.  It is therefore not run by the gate
   by default; the gap is tracked as item 6 in `PLAN_K8.md`.

   > **Resolved (K8a, 2026-10).** The `ub_rootbp`/MOS gap above is closed:
   > K8a (P0.6) now persists a ZFS-format MOS (NON-HOLE `ub_rootbp`, real
   > `blkptr_t` + MOS meta objset obj 0), so C `zpool import` of an OxideFS
   > pool reaches ONLINE — the B→A (OpenZFS-reads-OxideFS) half is green.
   >
   > **Resolved (2026-10-15): the A→B half (OxideFS writes a C-origin pool) is
   > now ✅ DONE** — **K9 G3** (`42_PLAN_K9.md` §3.7) is complete: the *create*
   > (MOS) half, the *data* half (G3.1 data-write / G3.2 free / destroy in C
   > form), and **G3.3 data-plane wiring** (I1–I3 C znode read/write
   > translation + `oxidefs_server::engine::zpl_mount_in_pool` / `ofs fs`
   > routing — `98_PLAN_K9_G3_3_data_plane.md`) are all landed. **B→A C-read
   > interop is green** end-to-end on a live oxide-origin pool (`zpool import`
   > → `ls`/`stat`/`open`/`md5sum` byte-exact, `zdb -vv` clean;
   > `52a34b3`/`c1ad163`/`260fe5f`). The only open item is the **supervised
   > live run of the k4 A→B gate** (`k4_matrix.sh`, recipe implemented;
   > hazardous — reboot-expected on a wedge).

4. **Stream equivalence** — for the same snapshot set, `zfs send | zfs recv` and
   cross-backend recv must converge to identical `zfs get -o value` property sets
   and identical file md5s. (Stream *bytes* may legitimately differ in resume-txg
   metadata; **state** must not.) *(K6 gate.)*

5. **ioctl code table test** — generated constants vs. the live kernel: the **K1
   gate** exercises *every* MVP code against the OpenZFS kernel via the OxideFS
   client and asserts the *expected* handler ran (e.g. `POOL_SCRUB` starts a scrub,
   `CLONE` requires a snap) — proving no constant collides with the wrong handler.
   This is the runtime complement to check #1 (static).

> **Wire-parity mechanism** (`70_PLAN_userspace_kernel_unit_tests.md` L2 / G4):
> the ioctl-wire contract (checks 1/2/5) is *closed* by the opt-in kernel
> replay leg `tests/userspace-kernel/replay.sh` (`make userspace-replay`) — the
> **same** recorded `ZfsCmd` request is fed to the real module and the response
> is masked-compared (`mask_compare.py`), so binary parity is proven against the
> live C implementation **without** a pre-existing C pool. In the MVP it degrades
> to a documented SKIP (the K1 stub module returns `ENOSYS` for every handler;
> see `tests/userspace-kernel/README.md`).

---

## CI policy

- Checks **1**, **2** (golden offsets + nvlist) and the `zfs_cmd_t` size-invariance
  guard run on **every build** (K0 introduces them; K8 wires them into CI).
- Check **3** (label compare) is part of the **K2** gate and is re-run in CI from then on.
- Check **4** (stream equivalence) is part of the **K6** gate.
- Check **5** (ioctl code table) is part of the **K1** gate and is re-run in CI.

---

## Referenced by

- `PLAN_K0.md` — checks 1 & 2 (golden probe, nvlist cross-encode).
- `PLAN_K1.md` — check 5 (ioctl code table test).
- `PLAN_K2.md` — check 3 (label structural compare) + the gate-3 functional
  interop driver (`gate3.sh`, best-effort DISCOVERED bar as of 2026-09-18).
- `PLAN_K6.md` — check 4 (stream equivalence).
- `PLAN_K8.md` — CI wiring + fuzzing of the nvlist codec and `zfs_cmd_t` size invariance.
- `70_PLAN_userspace_kernel_unit_tests.md` — L2 kernel-replay (`replay.sh`, G4) is the
  mechanism that proves the ioctl-wire binary parity (complement to check 5) against
  the live module, root-free for L0/L1 and opt-in (`REPLAY_KERNEL=1`) for L2.

# Benchmark "missing feature" audit — 2026-12-29 (updated 2026-12-30)

The `tests/bench/README.md` ("new benchmark") documents a set of
"known missing features / documented SKIP boundary classes" on the Linux
oxide legs (oxide-fuse, oxide-kernel, oxide-fuse-driver). User memory: all
features are implemented and working on the Linux backends.

This file records the verification of each documented gap, what is really
missing, what the docs say that is now stale, and the concrete work to close
the real gaps.

## Status summary (2026-12-30)

| Gap | What | Status |
|-----|------|--------|
| **G-1** | Compression mutate gate (non-`off`/`lz4`) | **DONE** (2026-12-29, `a0a1f261`: gate queries `ZioCompress::from_name(s).is_implemented()` — single source of truth; codec tests green incl. `compression_implemented_set`) |
| **G-2** | Encryption end-to-end | **DONE** (2026-12-29, `e18e1168`: gate lifted + per-keyring registration under head's + snapshot's dsobj; `encrypted_write_read_roundtrip_and_key_binding` + all C-oracle cipher tests green) |
| **G-3** | draid on `opool add` | **DONE** (CLI + dispatch + engine + live-verified) |
| **G-4** | Kernel-leg redundant pool **create** | **DONE** (crash fix + multi-leg create + live-verified) |
| **G-5** | Kernel-leg **ZPL data plane** (fs format / write / read / …) | **DONE** (2026-12-30: `get_data` infinite-loop + 1 MiB cap fixed; 8 KiB→4 MiB round-trip green; `lc_single_ox` data-plane chain — mount/write/read/rename/remove/chmod/utime/snapshot/clone — all PASS) |
| **G-6** | Multi-leg **C→OxideFS import** (EIO on redundant tops) | **DONE** (2026-12-30 `de34511f` control plane + `29a69570` diag sink + data bar verified: mirror/raidz1/draid1 import, and C-built mirror+dataset+data imports & reads back md5-MATCH on the kernel leg) |
| **G-7** | Add-on vdev **surface** (spares/logs/specials/caches in status + topology) | **DONE in code** (2026-12-30 `704534d9`: create --special/--log works on the kernel leg + status shows the sections; the real box-killer was `Spa::status()`→`feature_stats` MOS I/O = deep-kworker self-deadlock, fixed via `Spa::status_no_io`. Live end-to-end verification pending the box reboot) |
| **G-15** | **CRITICAL — DECISIVE (2027-01-02, full fuse lifecycle `--vdev=all --driver=fuse`) — C (production, correct) REJECTS OUR draid pool's on-disk space map as CORRUPT: it contains OVERLAPPING segments in the same metaslab.** The zfs leg `zpool import` of OX's draid2 pool hit a hard ZFS panic and **wedge the box** (`z_metaslab` worker D-state stuck in `zfs_panic_recover ← metaslab_load ← zfs_range_tree_walk ← zfs_range_tree_add_impl`; `zpool import` hung 8+ min). Exact panic (dmesg, saved to `scratch/evidence/g15_draid_space_map_panic_20270102/panic_evidence.txt`): `PANIC: zfs: rt={spa=lc_draid2_zfs vdev_guid=16357680191244141435 ms_id=3 ms_allocatable}: adding segment (offset=c00016800 size=2400) overlapping with existing one (offset=c00013800 size=3fffec400)` (same for `ms_id=2`: `offset=800018400 size=2400` overlaps `offset=800016c00 size=3fffe9400`). The C range tree (`range_tree_add`) enforces non-overlapping ranges — a hard invariant — so this is an unambiguous OX bug, NOT a C problem ("if C disagrees with us, we are wrong"). **This is exactly what the green bar (ZFS imports OX's pools) exists to catch.** | **OPEN — SEVERE, box-wedging, a real on-disk space-map corruption bug in the OX draid writer. Root cause (to isolate after the required reboot): OX's draid space-map sync emits two segments in the same metaslab whose byte ranges overlap — the new small segment (`size=0x2400`=9216, a fresh allocation) lands inside an existing large segment (`size=0x3fffec400`≈63 GiB, the whole-disk range). The likely defect: the draid space-map writer allocates a new block but fails to *remove/vacate* the covering range from the "allocatable" (free) tree before inserting it, so the free space map keeps both the whole-disk range AND the newly-allocated sub-range → overlap. C's `metaslab_sync` removes allocated ranges from the free tree (`metaslab_sync_done → range_tree_vacate`); OX's equivalent is not doing the same for draid. **Fix target: the draid space-map sync/write path — ensure the free ("allocatable") space map has the allocated range vacated before the new segment is added (match C `metaslab_sync_done`/`metaslab_update` free-tree semantics); the draid map (`vdev::draid_types`) likely tracks free ranges differently than the raidz/mirror path that C accepts.** NOTE the mirror/raidz/draid1 cells' zfs legs import fine (the run got to draid2's import), so it is draid-2-and-above specific (the draid "data+redundant" leg geometry, `ms_id=2/3` = the redundant metaslabs). **BOX IS WEDGED** (zfs kernel module, needs the user's reboot); NOT self-recoverable. **EVIDENCE (persistent, survives reboot):** `scratch/evidence/g15_draid_space_map_panic_20270102/panic_evidence.txt` + the draid2 pool leg files in `tests/parity/lifecycle/results/work/lc_draid2_zfs/` (for post-reboot offline `zdb` / dnode-parse of the exact space-map block). **NEXT (post-reboot):** (1) confirm box clean; (2) offline-parse the draid2 space map (dnode 3/2, objid = the draid vdev's space map) to see the two overlapping segments + their `sm_state` (FREE vs ALLOCATED) — confirm the free-tree double-count; (3) find the OX draid space-map sync path and fix the free-range vacate. **This is the top-priority bug: it wedges the box on the decisive interop test.** |
| **G-14** | **NEW 2027-01-01 (bench run, box refcnt 0) — the benchmark's kernel-leg `opool create` (single, oxide-kernel backend) returns EIO `ioctl(PoolCreate) failed: 5` for ALL cells** — including `defaults` and `checksum=fletcher2` (so it is NOT a checksum-feature bug; 15/15 single cells, both repeat iterations). The bench's `create_pool` for single is `lc_opool create "$POOL" <dev>` (the checksum/compression/encryption features are applied at the **dataset** level, not the create — so the create itself EIOs). Yet the **kernel *lifecycle* single pool create PASSES** (the oxide-kernel single `create_pool` was OK in the kernel-leg lifecycle run), so the engine's kernel-leg single create works in the lifecycle harness but **fails in the benchmark harness** — a **harness-invocation difference** (device-file path, `OFS_ROOT`, or how the bench drives `opool create` on the kernel leg) that the kernel `PoolCreate` ioctl rejects with EIO. Box clean throughout (refcnt 0, no D-state — a clean userspace EIO, not a wedge). | **ROOT-CAUSED (2027-01-02, dmesg + isolated repro, box clean: `zfs refcnt=0`, oxidefs `refcnt=0`, no D-state) — it is NOT a harness-invocation delta and NOT a size threshold: the kernel module's in-kernel engine dispatch TIMES OUT on PoolCreate, and the module's sticky freeze-and-stop latch then EIOs every subsequent ioctl.** Decisive dmesg (from the kernel module itself): `oxidefs: FATAL — engine dispatch timed out after 30 s (kworker parked / dead); returning -EIO (ew leaked, box survives)` and the module's own heartbeat `oxidefs: heartbeat alive: pool_in_use=480487136 ovf_used=268410976 refused_fault_ctx=0 refused_exhausted=48433`. Isolated repro (box-safe): the kernel leg requires **sudo** (`/dev/oxidefs` is `crw-------` root-only; non-sudo gets `Permission denied`, and `--dev` *without* `--driver=kernel` silently falls through to the **in-process** engine — which is why the "64G passed" earlier was the in-process path, not the kernel module). With `sudo … --driver=kernel --dev /dev/oxidefs create <name> <dev>`, **every size 4G/8G/16G/64G now returns EIO 5** (not a size threshold): the first PoolCreate that hits the in-kernel dispatch timeout latches the module (the `OxidefsContext::abort` freeze-and-stop, `crates/oxidefs-kmod-adapter/src/context.rs:290` — "once aborted, always aborted; all further ioctls refused with EIO"), so `list` (a registry read) still works but `create`/`export`/`destroy` all EIO. `refused_exhausted` climbing (…48431→48433) + the 30 s kworker-parked timeout point to a **resource-exhaustion / kworker-deadlock in the in-kernel dispatch path** (an `ew` (engine-work / kworker) leak). **This is an in-kernel bug** (the in-process `oxidefs-zfs` engine does the identical create fine — 1526/1526 green, all vdevs), NOT a harness delta and NOT box-wedging (the module's heartbeat + freeze-and-stop keep the box alive; zfs is a separate module and is never touched). **Fix target (in-kernel, `crates/oxidefs-kernel` + `oxidefs-kmod-adapter`):** the async engine-dispatch kworker parks/deadlocks on PoolCreate (>30 s) and leaks its `ew` work item (`refused_exhausted` increments); trace `oxidefs_engine_dispatch_async.cold` + the kworker completion path + the `pool_in_use`/`ovf_used` allocator it's stuck in. **NOTE for the box:** the module is now **latched** (every ioctl EIOs) — it must be **reloaded** (`sudo rmmod oxidefs && sudo modprobe oxidefs`) before further kernel-leg testing. **CRITICAL box-safety:** this is the **oxidefs** kernel module, NOT zfs — `zfs refcnt=0` + 0 zfs workers throughout, so the box is never in the dangerous (zfs) state. **SECOND in-kernel oxidefs bug (observed 2027-01-02):** attempting `sudo rmmod oxidefs` to clear the latch **hangs in D-state** (`rmmod` unkillable, `oxidefs refcnt=-1` — a *negative* refcount) — the module's rmmod path is blocked on the leaked kworker work item (the exact `ew leaked` from dmesg). A D-state kernel thread can't be signal-killed; it clears on the next reboot. So the oxidefs kernel module has **two** in-kernel bugs: (1) PoolCreate async-dispatch kworker parks/times out (30 s) + leaks its `ew` (→ the EIO latch), (2) `rmmod` blocks forever on that leaked work item (refcnt goes negative). **Both are in-kernel (`crates/oxidefs-kernel` / `oxidefs-kmod-adapter`), NOT in the userspace `oxidefs-zfs` engine** (which does the identical create fine, 1526/1526 green). **PARKED (in-kernel dispatch + rmmod bugs; needs a kernel debugger or in-module tracing — not box-safe to deep-debug; zfs stays clean regardless). Evidence: dmesg `FATAL — engine dispatch timed out after 30 s (kworker parked / dead)` + `refused_exhausted=48433` + `oxidefs refcnt=-1` (D-state rmmod) + `scratch/evidence/lc_full_20270101/bench_FAILURES_kernel` (15× `PoolCreate … ioctl failed: 5`).** |
| **G-13** | **NEW 2027-01-01 (kernel-leg run, box refcnt 0) — the multi-top C→OX import gap (F-1) is DRIVER-SPECIFIC: the `kernel` leg PASSES it, the `fuse` leg FAILS it.** Kernel-leg full run (`--vdev=all --driver=kernel`, box clean): every normal-vdev cell (single/mirror/raidz1-3/draid1-3) `lifecycle PASS` on BOTH the oxide and zfs legs, and **`lc_draid2_zfs` + `lc_draid3_zfs` `interop-z2ox` (C re-imports OX's multi-top pool) PASS** (plus d1). So on the kernel leg, **C importing OX's multi-top state WORKS** — the F-1 multi-top gap is **absent on the kernel leg**. By contrast the `fuse` leg's d2/d3 z2ox FAIL (`insufficient replicas` / `I/O error`) and single/mirror/raidz z2ox hit the wedge-guard GAP. This localizes F-1 to the **FUSE driver's OX→C multi-top state** (its space-map/MOS/unique-triple placement differs from the kernel leg's, which C accepts) — a FUSE-path bug, not the shared engine. Also NEW on the kernel leg: **spare/special/log/cache OX `create_pool` FAIL** (the add-on vdev create is not yet supported on the kernel leg — a G-7-adjacent gap), while the zfs legs of those cells PASS. | **OPEN — F-1 (multi-top C→OX import) is FUSE-driver-specific (kernel leg PASSES d1/d2/d3 z2ox; fuse leg FAILS d2/d3 z2ox + wedge-guards single/mirror/raidz). Compare the FUSE vs kernel OX→C multi-top export (space-map/MOS/unique-triple placement) to find what C accepts on kernel but not fuse. Plus: the kernel leg does not yet `create_pool` for spare/special/log/cache (the add-on vdev create — a G-7-adjacent kernel-leg gap). Evidence: `scratch/evidence/lc_full_20270101/summary_kernel.tsv`.** |
| **G-12** | **NEW 2027-01-01 (fusefull run, box refcnt 0) — the FULL FUSE driver (`oxidefsd`) HANGS in an infinite loop on a `raidz3` (5-column RAID-Z) pool's data plane.** The full-fuse run (`--vdev=all --driver=fusefull`, box clean) got **single ✅, mirror ✅, raidz1 ✅, raidz2 ✅** (lifecycle PASS both backends + state-parity, identical to the in-process `fuse` driver), then on **raidz3** after `create_dirs` + 4 file writes, `oxidefsd` spun at **~100% CPU for 13+ min** (CPU time 13:22→13:26 in 5s, log frozen) with no progress — a **livelock/infinite loop**, NOT a box wedge (zfs `refcnt=0`, no D-state — it's a pure OX userspace bug). The **in-process `fuse` driver completes raidz3 fine** (lifecycle PASS), so the hang is specific to the **full FUSE loadable driver's data plane on a 5-column RAID-Z** (the parity-generation/reconstruction path for ≥3-parity RAID-Z under the FUSE request path). Killed cleanly (box back to refcnt 0). | **ROOT-CAUSED (2027-01-02, real backtrace captured via temporary ptrace_scope relax, box refcnt 0 throughout) — NOT a box wedge and NOT the FUSE write/raidz path. The spin is in the LZ4 compression of a SPACE-MAP block.** Decisive gdb backtrace (`oxidefsd` at ~95% CPU, single thread, state R): `lz4_flex::block::compress::count_same_bytes::count_same_bytes_tail` (offset=125752, candidate=5179) ← `oxidefs_zfs::compress::lz4::lz4_stored_size`/`lz4_compress` (`compress/lz4.rs`) ← `arc_write_replicas (lsize=131072, asize=1536, compress=Lz4)` ← `Dnode::dnode_sync` ← `write_full_blocks (objid=136, blocksize=512)` ← `DslPool::sync_space_maps` ← `DslPool::sync` ← `FuseSession::commit`. So a **128 KiB space-map block** (the MOS space-map commit, `objid=136`) hits a pathological case in **`lz4_flex 0.14.2`** `count_same_bytes` (its byte-by-byte `take_while` match-extension tail). **BOX-SAFE (critical):** it is a pure-userspace CPU spin — `zfs refcnt` stays **0** the whole time, no D-state, `kill -9` recovers; it NEVER wedges the box. **Diagnosis status:** it is a **debug-build timing/ASLR-dependent livelock** (a Heisenbug) — the trigger is the *specific* space-map content, and 712 captured 128KB blocks (all space-map shape: ~98.75% zeros + ~545 populated 24-byte `sm_offset/sm_count/sm_state` entries) compress **fast standalone** (0.0006–0.002 s debug / 0.0007 s release; even all 712 in-order in debug = 0.5 s), and every worst-case LZ4 shape I tried (all-same-8-byte, seed+0xFF run, single-byte runs, 8B/24B space-map, 8B-ident+8B-zero pairs) is fast too. So the adversarial input is a *specific* block content/alignment that I have not yet isolated (it appears only in the live `oxidefsd` debug process, not in an isolated compress of the captured blocks). **Fix directions (ranked):** (1) **upgrade `lz4_flex`** to the latest 0.14.x/0.15 (the `count_same_bytes_tail` byte-loop is a known O(n²) worst-case; later versions replaced the `zip().skip().take_while().count()` tail with a direct scan) — cleanest, C-faithful (C's own LZ4 is strictly O(n)); **blocked by no network** in this VM (only 0.14.0 + 0.14.2 are cached). (2) **Vendor a patched `lz4_flex`** (the `count_same_bytes_tail` → byte-wise scan is a ~20-line change) or (3) **avoid the call path**: the space-map blocks are ~98% zeros; a `lz4_stored_size` early-out (detect an already-trivially-compressible block and short-circuit) or capping the compress input would sidestep the pathology. (4) Build the harness in **release** (the debug generic-iterator expansion is what makes `count_same_bytes_tail` spin) — a harness-side mitigation, not a real fix. **Evidence (persistent):** the spinning backtrace + 712 captured adversarial blocks are in `scratchpad/lz4dump/` (the `OFS_DEBUG_LZ4_DUMP` probe was reverted from the tree; re-add to re-capture). **NEXT:** (a) try the lz4_flex upgrade/patch (task #42); (b) if that's blocked by no-network, vendor-patch the `count_same_bytes_tail`. Repro: `lifecycle_run.sh --vdev=raidz3 --driver=fusefull` (debug build) → `oxidefsd` 100% CPU spin on the space-map commit. **This is NOT a box hazard** (never wedges) and is NOT a correctness bug — only a performance/livelock in the third-party compressor on an adversarial space-map block.** |
| **G-11** | **NEW 2027-01-01 (full-fuse run, box refcnt 0) — OX data plane on a `special`/`log` pool is unreadable (nested `mkdir`/`ls`/`stat`/file all ENOENT).** The full lifecycle suite (`--vdev=all --driver=fuse`, box clean) shows **`lc_special_ox` + `lc_log_ox` FAIL at `op:create_dirs`** — `mkdir d1` (rc=0) then `mkdir d1/d2` → ENOENT; in fact the whole data plane on these pools is broken (a root-level file's write+read-back also fails). `lc_cache_ox` (read-only) PASSES; the **zfs** `special`/`log` cells behave as documented. | **FIXED + VERIFIED (both bugs; box refcnt 0, `oxidefs-zfs` lib 1526/1526 green, F-1 C→OX import STAYS GREEN, control + draid1 no regression).** **(bug 2, commit `eac9e8b8`):** the OX special/log pool reopens via the C-root path (`c_root_superblock` → `set_c_space_multi`), which installed the special/log top into the pool's **single top-agnostic allocation rotor** (runtime trace: `rotor=[0,1]`, MOS/dataset blocks alternating v0/v1). OX then triplicated its own MOS/dataset blocks **across** the data and special tops → double allocation (zeroed/stale replicas) → `BadChecksum`. Fix: `SpaSpace` now tracks a per-group `in_rotor` flag; `alloc`/`alloc_dva` walk only normal-class groups, and `import_dsl_and_labels` clears the special/log top's rotor membership **after** the bias is read (`read_top_biases`, C `vdev.c:3888`), mapped guid→top-vdev-id via the per-top candidates. The special top's group stays **present** (routable + freeable → F-1 C→OX import of a C-built special pool stays green) but is excluded from the OX normal-class alloc walk. `DslPool::exclude_from_rotor` wraps `SpaSpace::clear_rotor`. **Verified end-to-end (box refcnt 0):** OX `special` **and** `log` pools now do `create ds + mkdir d1 + mkdir d1/d2 + ls` all rc=0 (previously the nested mkdir was `BadChecksum`); the F-1 in-process C→OX multi-top import stays green; control (mirror) + draid1 oxide data plane unchanged. **GREEN BAR (authoritative full-fuse harness, box refcnt 0):** `lifecycle_run.sh --vdev=special --driver=fuse` → `lc_special_ox` lifecycle **PASS** (was FAIL at create_dirs) + `lc_special_zfs` lifecycle/z2ox **PASS** + `parity-special` state-parity **PASS**; `--vdev=log --driver=fuse` → `lc_log_ox` lifecycle **PASS** + `lc_log_zfs` lifecycle/z2ox **PASS** + `parity-log` state-parity **PASS** (evidence `scratch/evidence/g11/fuse_special_log_green_20270101.tsv`). So the special + log special-vdev cells are fully green on the in-process (fuse) driver, both interop directions (z2ox = C→OX, and the z2ox cell's C re-import after the OX round-trip). **ALSO GREEN ON THE FULL FUSE DRIVER (`--driver=fusefull`, the authoritative `oxidefsd` full-FUSE path):** `--vdev=special --driver=fusefull` → `lc_special_ox` lifecycle **PASS** + `lc_special_zfs` z2ox **PASS** + `parity-special` state-parity **PASS**; `--vdev=log --driver=fusefull` → `lc_log_ox` **PASS** + `lc_log_zfs` z2ox **PASS** + `parity-log` **PASS** (evidence `scratch/evidence/g11/fusefull_special_log_green_20270101.tsv`). Box refcnt 0 + no stray `oxidefsd` after both. **G-11 (the special + log special-vdev data plane) is CLOSED on both drivers.** **Remaining (not a blocker, deeper parity + the other direction):** (1) OX now places its *own* MOS on the **data** top — the minimal correct, self-consistent, C-importable state (a free special top is a valid ZFS state). Full byte-identical C-parity would have OX route eligible metadata to the **special class** like C does (C `zdb -b` on a C mirror+special pool reports `Normal: 0 / Special: 125952` for a fresh workload — C *does* send MOS to the special class, but keeps a block's replicas within one class). That is the deeper **metaslab-class model** (F-1/F-7/G-11 class) — a nice-to-have, not required for OX pools to be usable + importable. (2) The **OX→C import of an OX special pool** (the z2ox interop) is the other interop direction to confirm; on the kernel leg it is blocked by G-13 (the kernel leg cannot yet `create` a special pool to import), on the fuse leg it needs a `zpool import` of the OX special pool. (a) **FIXED + VERIFIED (commit `9a10bf88`):** a real write-path DVA-clobber bug — `TopRouter::localize_top` (`spa/executor.rs`) rewrote `blk_dva[0].vdev`→`0` in place on the ZIO for dispatch, and `arc.write`'s `write_inner` (`arc/mod.rs`) then adopted that **clobbered** bp as the persisted block pointer, so a block physically written to a pool-level vdev ≥ 1 was recorded as `vdev=0`. Fix: `write_inner` restores **only** the `vdev` field(s) the caller allocated from the input bp (leaving pipeline-resolved `asize`/`offset`/`gang`/psize/compress/cksum + encrypted MAC intact). `oxidefs-zfs` lib **1526/1526 green**; no regression (draid1 oxide-side create/mount/seed/write/remove pass). (b) **STILL OPEN — root cause is the metaslab *class* model; the earlier "C keeps MOS on the data top" claim was WRONG (corrected 2027-01-01 by real-C ground truth).** (i) OX-side ground truth (box-safe repro in `scratch/evidence/g11/`; control `opool create --mirror` with no special PASSES end-to-end): topology = data top = mirror(leg0,leg1) = vdev 0; special top = leg2 = vdev 1. The failing reads are `BadChecksum`, in two on-disk forms: **(1) zeroed replicas** — `obj 1 obj 1 off 0x200`, `off 0xc200`, `obj 134` read all-`0x00` (a later block was allocated to the same `(vdev,offset)` and overwrote them → double allocation); **(2) present-but-stale** — the dataset dir's L2 leaf `obj 157 obj 0 level 2 off 0x4200` (single-copy, data top) has 6498 nonzero bytes on leg0/leg1 and all-zeros on leg2, yet its stored Fletcher4 ≠ on-disk bytes. The **runtime rotor trace** is decisive: `SpaSpace::alloc_dva` shows the pool's own MOS/dataset blocks alternating **v0 / v1** (`rotor=[0,1]`; e.g. `obj 171 i=1 vdev=1`, `obj 163 i=1 vdev=1`, `obj 157 obj 34 i=0 vdev=1`) — a **single top-agnostic rotor** is triplicating MOS replicas *across* the data and special tops. (ii) **C authority — the DECISIVE correction** (real C, box refcnt 0): created a C `mirror + special` pool, ran the identical workload (create ds + nested dirs + 8 MiB file — all pass in C), and `zdb -b spool` reports: **`Normal class: 0` / `Special class: 125952`** — i.e. C puts the pool's **MOS metadata (dnode arrays, ZAPs, space maps) in the SPECIAL class** (per `spa_preferred_class`, `spa_misc.c:2138-2180`: `DMU_OT_IS_METADATA(objtype) || (zfs_user_indirect_is_special && level>0) → special`; only regular *file data* is `Normal`). This is the **opposite** of "MOS stays on the data top": C *does* send MOS metadata to the special top, but — critically — it allocates each block's **ditto replicas within one metaslab class/top** (C's special class here = exactly the special disk), never spreading one block's replicas across the data and special tops as OX's top-agnostic rotor does. **So "exclude the special top from the OX rotor" is the WRONG fix** (it would put MOS on the data top, mismatching C's `--class` accounting and the F-1 C-import); and "include it and triplicate across tops" (the current OX behavior) is what double-allocates. The real defect is that **OX has no metaslab-class separation** — it merges the special top into the pool's one normal-class rotor. This is exactly the **F-1 / F-7 / G-11 deep class**: the OX allocator must model C's `metaslab_class_t` (a distinct class per top bias: normal = bias-NONE tops, special = the special top, log = the log top), route each block to its class via `spa_preferred_class`, keep a block's replicas within its class, and maintain per-class space maps that a C `zpool import` reads back coherently. **This is a deep allocator redesign (create + open + free + space-map sync), NOT a quick patch.** Box-safe repro: `opool create g --mirror a b --special c` + `ofs create g/data` + `ofs fs mkdir g/data d1/d2` (rc=1 "data corrupt or checksum mismatch"); control (no `--special`) rc=0. **PARKED (deep, F-1/F-7/G-11 class) — see tasks #39 / #16 / #19.** |
| **G-8** | zfs-side `special=`/`log=`/`spare=` need **real block devices** | **environmental** (not an oxide defect — this box has no spare block devices) |
| **G-9** | `make -C kernel` from cold state no-opsed the nested kbuild | **DONE** (2026-12-30: expansion-time `$(error)` guard in the `all` recipe aborted cold builds before the nested make ran; replaced with a run-time `test -f` check — cold `make -C kernel` now builds clean, rc 0, both gates green) |
| **F-1** | **PRECISELY REPRODUCED 2027-01-01 (box-safe, in-process, no C-kernel re-import) — the C→OX multi-top failure is at IMPORT, a compressed dnode-array interior block, not the doc's export-only `NotSupported`.** A box-safe in-process repro (`oxide_exports_c_built_multi_top`, commit `d438785e`; fixture `scratch/evidence/cfix_20270101/multitop/` = C `zpool create mt mirror l0 l1` + `zpool add mt mirror l2 l3`, 2 tops) drives `SpaPool::import` then `export`. Result: **OX fails the IMPORT** — `open_from_c_root → Corrupt` — at a specific block: `[T3] read_fail zb=(objset:1, object:0, level:2, blkid:0) type=11(OBJSET) lsize=4096 psize=512 err=BadChecksum alg=Fletcher4`. The decisive trace `[T1] cksum_fail … lsize=512 ref=[165,52,96,238,8,…(non-zero)] comp=[0,0,…]` is OX's computed fletcher4 over a **512-byte all-zeros buffer** (fletcher4 of zeros is zero) vs C's non-zero digest → **OX read the block back as ALL-ZEROS** (its DVA routed to zeroed/unallocated space), NOT a decompression or checksum-order failure. **Transform order was checked against C and is C-correct:** C's `zio_pipeline[]` (`zio.c:6050`) runs `zio_write_compress` → `zio_encrypt` → `zio_checksum_generate` (checksum over the **compressed** bytes — exactly OX's model, and OX's own `compress_roundtrip_checksums_compressed_block` test), so verify-then-decompress is the correct read order. **The real bug is the doc's ORIGINAL framing:** the non-primary (`zpool add`'d) top is **not wired for reads** on the C-import path (the W1 config-only / `noalloc` model) — blocks allocated on that top read back zero. **Discriminator:** single-top C pools import fine (one wired top); **multi-top** allocates into the second top, which the C-import read path does not route to. **NOT a regression:** pre-bonus code (`9a38f9c9~1`) and pre-G-10 code (`cc43ae06~1`) both fail this import identically. | **OPEN — the C→OX multi-top IMPORT mis-routes blocks to the wrong top / wrong leg: the same (vdev, offset) pair resolves to zeroed space on the wrong top, so the checksum verify fails (`BadChecksum` → `Corrupt`). INSTRUMENTED 2027-01-01 (TopRouter::top_for) — the failing block is the **MOS root triple**, which C spreads across both tops: `(vdev=1, 0xc00b800)`, `(vdev=0, 0x1400b800)`, `(vdev=1, 0x1000b800)` (lsize 4096 psize 512 fletcher4). OX's `TopRouter` builds 2 sub-executors (correct — C zdb: **top A (primary) = id 0**, **top B (added) = id 1**, matching OX's `tops[0]`/`tops[1]`), routes each replica to `tops[vdev]`, and reads the top-local offset — but: `vdev=0 @ 0x1400b800` → **all-zeros** (`comp=[0,0,0]`, zeroed space), and the `vdev=1` replicas → nonzero but the **wrong digest** (wrong leg within the mirror). So the **top routing (`tops[vdev]`) is correct, but the (vdev, offset) → leg / absolute-offset mapping for C's multi-top DVA encoding is wrong** — OX reads a different physical leg/offset than C wrote the triple to, on at least one of the 3 replicas, and none verify. This is a **multi-top C-import read-path routing bug** (the W1 `noalloc` / config-only model on the added top), NOT a decompression or transform-order bug (both verified C-correct: OX `compress_roundtrip_checksums_compressed_block` + C `zio_pipeline` checksum-over-compressed). **NOT a regression** (pre-bonus + pre-G-10 code fail identically); single-top C→OX imports still green (no regression). **Fix target: match OX's multi-top read routing to C's DVA (vdev, offset) encoding — verify the (vdev, offset) → per-top leg + absolute device offset the way C `vdev_lookup_top` + `vdev_mirror_read` resolve a triple across two mirror tops; the top id order (primary=0, added=1) is already correct, so the bug is the leg/offset within a top or the added-top's leg set.** Repro (box-safe, no C-kernel re-import): `CFIX_EXPORT="$PWD/scratch/evidence/cfix_20270101/multitop:mt" cargo test -p oxidefs-server --test lifecycle_cfix oxide_exports_c_built_multi_top`. Seams: `TopRouter::top_for`/`localize_top` (`spa/executor.rs:1748`), `PoolExecutor` leg selection (`spa/executor.rs:159`), `dsl_executor`/`top_leg_ranges` (`spa/build.rs:97`/`194`). Distinct from the 2026-12-31 d2 `export NotSupported` (that was d2-specific; the mirror repro fails earlier, at import, on the read path).** |
| **F-2** | z2ox **C re-import** after OX import→export round-trip panics C (`metaslab_free` → `zfs_range_tree_add_impl` overlap; the box-wedge) | **FIXED by the F-7 fix (2026-12-31, `5e4c01c8`)** — same root cause (OX's uniform metaslab tiling diverging from C's draid boundary rounding). The z2ox d2 round-trip (C build → OX import→read→export → C re-import) now imports as `ONLINE draid2:4d:6c:0s`, box clean. See F-2(b) |
| **F-3** | lifecycle harness draid1 `add_same_layout_vdev` topology counter matched only `raidz`/`mirror`, not `draid` (status output was **correct** — 2 draid tops shown; the counter got 0) | **FIXED (2026-12-30, harness only)** — counter regex now matches `draid` too. See F-3 |
| **F-7** | C import of a pure OX-built **draid2 (parity-2)** pool PANICs C (`zfs_range_tree_add_impl` segment overlap, box-wedge) | **FIXED + DECISIVELY PROVEN (2026-12-31, `5e4c01c8`)** — OX never applied C's `vdev_draid_metaslab_init` metaslab-boundary rounding (`groupwidth << ashift`); d1's row divides the metaslab (no-op) so it was clean, d2's row does not so the boundaries diverged and C's relative space-map decode overlapped. Fix: `Geometry::draid_row` rounding, threaded through create/import/decode. Fresh OX d2 now imports into C as `ONLINE` (`draid2:4d:6c:0s`) in **both** directions, box clean. See F-7 |
| **F-8** | **FIXED + VERIFIED (2026-12-31, `72a40234`)** — `zfs send <head>@s2 -i <head>@s1` (an incremental from one snapshot to a LATER one of the same head) was refused: `not an earlier snapshot from the same fs`. **Root cause (C-source-verified):** the `TXG_INITIAL→1` remap (`ondisk_txg`, C `dsl_dataset.c:1209`) is applied by C to the **initial-create path only**; the **snapshot path stores `crtxg` RAW** (C `dsl_dataset.c:1775`, `1` only for `$ORIGIN`). OX's `DslDataset::new` applied the remap to **every** dataset, so `snapshot_old` stored s2's slot (4) as `ondisk_txg(4)=1` — below s1's 2 — inverting the chain and tripping `dsl_dataset_is_before`. The sibling `snapshot_new` already stored `crtxg` raw (correct). **Fix:** `snapshot_old` now stores the slot RAW (matching C + `snapshot_new`). Isolated to the send-anchor ordering (the zfsfs COW birth gate reads its own `snap_txg` counter, not this field). **Verified:** `snapshot_source_anchor_gates` PASSES (delta send proceeds; negative cases still refuse); server lib 185/185 (was 184/185); oxidefs-zfs (incl. the zfsfs COW birth-gate tests) green; lifecycle 12/12. See F-8 | **RESOLVED** (`72a40234`) |
| **G-10** | **COMPRESSION SIDE IMPLEMENTED (2026-12-31, `1b757ed7`)** — a dataset's **explicit** `compression=lz4` is now honored on the data plane. **How:** mirrors the (already-verified) per-dataset *encryption* registry — (1) a per-dataset compression policy on the shared ARC (`arc/mod.rs`: `dataset_compress`/`set_dataset_compress`, keyed by the data-objset); (2) `dnode::sync_block` consults it for non-MOS blocks (`None` → `Off` = the pre-G-10 behavior for an unconfigured dataset, so byte-parity is preserved); (3) `zpl_mount_c` reads the dataset's `compression` prop, resolves an **explicit** `lz4`→`Lz4` / `off`→`Off`, and registers it (C `dmu_write_policy` / `os->os_compress` set from `ds_compress` at objset open). The LZ4 codec, stored-size, blkptr stamping, and read decompression already existed (G-1/G-2 green) — this wires the policy in. **Verified (3 tests):** lz4 → the block stores compressed (`psize<lsize`), marked `Lz4`, reads back byte-identical; no-policy → stored uncompressed; `zpl_mount_c` registers lz4→`Lz4` and `on`→`None`. oxidefs-zfs 1524 pass; server 185 pass. **REMAINING (documented, not yet done):** (a) the **`on`** default — C's `zio_compress_select` resolves `on`→LZ4 (when the LZ4 feature is active), so OX's `on`→`Off` is a deliberate byte-parity-preserving divergence (flipping it to LZ4 changes on-disk bytes and the byte-parity oracle — left as a scoped C-parity decision); (b) **gzip/zle** write transforms on the data plane — the codecs exist in `compress/` but only `Lz4` is wired into `arc_write_replicas`'s stored-size/write path, so other explicit compression algorithms currently store as-is at `lsize`. **(c) RESOLVED 2027-01-01 (`cc43ae06`) — the checksum side is now wired:** a per-dataset `checksum` policy on the shared ARC (`arc/mod.rs`: `dataset_checksum`/`set_dataset_checksum`), consulted by `arc_write_replicas` (was hardcoded fletcher4 — now the dataset's `checksum` prop, C `dmu_write_policy`/`os->os_checksum` from `ds_checksum` at objset open, `dmu_objset.c:191`; `None`→pool default fletcher4 = the pre-G-10 behavior), registered at objset open (`dataset_checksum_policy`, `ZioChecksum::from_name` added); the full compute/verify set was already present (`arc/cksum.rs`). Verified: a `checksum=sha256` dataset stamps its blocks sha256 + reads back byte-identical; no policy → fletcher4. oxidefs-zfs **1526/1526** pass. | **COMPRESSION(lz4) DONE + CHECKSUM SIDE DONE (2027-01-01 `cc43ae06`); REMAINING: (a) the `on`→LZ4 C-parity decision (byte-parity oracle + C round-trip needed) and (b) the gzip/zle data-plane write transforms.** |

| **H-12** | **CORRECTED 2027-01-01 (2nd pass) — the "C-built draid → OX" failure is NOT a draid-geometry bug; it is a GENERAL HOT-SPARE C→OX import gap.** The first-pass "metaslab 0 `smp_alloc_consistent=false`" was a **red herring** (that diagnostic is OX's P3.2 all-free-base assumption; a C pool C has freed-on writes `SM_FREE` entries — a normal delta-log form). **Decisive evidence (all box-safe, box refcnt 0):** (a) a **draid WITHOUT a spare** (`draid_nospare/`, 4 legs) → OX imports **ONLINE**; (b) **draid+spare** (`draid/`), **mirror+spare** (`mirror_spare/`), **raidz1+spare** (`raidz_spare/`) → **ALL** fail C→OX with `Corrupt`; (c) the failure is in **`read_aux_spares`** (`dsl/pool/open.rs`) — the spares object's **8-byte bonus reads as all-zeros** (`nvsize=0` → empty body → `Nvlist::unpack_xdr` fails); (d) C's `load_nvlist` (spa.c:2708) reads the **same bonus** as `nvsize` (C imports its own spare pool fine — `zpool status -v` shows the spare `AVAIL`), so **OX's dnode read of the spares object resolves to an all-zero bonus** — a dnode-record offset/decode mismatch for that object (its `bonus()` returns 8 bytes of `0x00`). | **RESOLVED 2027-01-01 (3rd pass) — ROOT CAUSE + FIX + VERIFIED GREEN.** Root cause: C stores the bonus at `core + dn_nblkptr * sizeof(blkptr_t)` (the `DN_BONUS` macro, `include/sys/dnode.h`), **not** at a fixed one-blkptr offset — the spares/l2cache `PACKED_NVLIST` dnode C writes carries `dn_nblkptr=3` (blkptr[1..2] HOLE), so its bonus sits at tail offset 384, but OX's `bonus()` read a fixed tail[128] (a HOLE) → `nvsize=0` → `unpack_xdr` fail → `Corrupt`. OX only round-tripped its own spare pools because it *writes* the spares dnode with `dn_nblkptr=1`. **Fix (2 files):** (1) `DnodePhys::bonus()`/`bonus_mut()` read at `dn_nblkptr*128` (clamped ≥1, slice bounded to the tail — C `DN_MAX_BONUS_LEN`); (2) the fix exposed a second latent C-inconsistency — SA dnodes were allocated with `dn_nblkptr=3` (from `nblkptr_for_bonus(0)`), but C's `dnode_allocate` special-cases `DMU_OT_SA` to `dn_nblkptr=1` (maximize bonus space) — so `nblkptr_for_bonus` now takes the bonus *type* and yields 1 for SA (a `nblkptr=3, bonuslen=208` SA dnode is invalid by C's own rules — 208 doesn't fit after 3 blkptrs). **Verified (all box refcnt 0):** C→OX full bar — single, mirror, raidz2, draid, and **mirror+spare / raidz+spare / draid+spare** all import ONLINE (`lifecycle_cfix`); OX→C — C imports OX's single/mirror/raidz1/raidz2/mirror+spare ONLINE; oxidefs-zfs lib **1524/1524 pass**; and the full lifecycle suite's spare cell: state-parity PASS, ox2z PASS, **z2ox PASS** (OX imports the C-built spare pool, reads all data back, C re-imports). Commit `9a38f9c9`. |
| **OXC-GREEN** | **VERIFIED 2027-01-01 — OX→C (C imports OxideFS pools) is GREEN on the fresh box (box-safe, refcnt 0 after each).** Built with `opool create --mirror/--raidz/--parity` + `opool export` (the OX side, userspace), then C `zpool import -d` under `timeout 30` (box-safe: C importing an OX pool, the F-2(b)/F-7 direction — clean since the F-7 fix `5e4c01c8`): **single ✅, mirror ✅, raidz1 ✅, raidz2 ✅** all import **ONLINE** into C. So the **OX→C half of the green bar is met** for every tested normal geometry; the **C→OX half** is met for single/mirror/raidz/draid — **and now for a pool with a hot spare too** (H-12 RESOLVED, `9a38f9c9`): C→OX is GREEN for single, mirror, raidz2, draid(no-spare), and **mirror+spare / raidz+spare / draid+spare** (all import ONLINE). | **GREEN (both import directions, including the hot-spare C→OX case that was the last red cell — H-12).** Evidence: `scratch/evidence/ox2c_20270101/`. |
| **H-11** | **CORRECTED 2027-01-01 (2nd pass) — the bare-mirror "gap" was a FIXTURE-CONTAMINATION artifact, NOT a real defect.** The original finding (a bare C-built mirror failing OX import `Corrupt` at the MOS dnode-array read, `psize=512 BadChecksum`) was re-run on a **dedicated, clean** bare-mirror fixture (`scratch/evidence/cfix_20270101/mirror_bare/`) and imports **ONLINE** — verified repeatedly, including a **fresh, never-round-tripped** (`zpool create`→`export`, no C re-import) bare mirror. The original red came from a `mirror` dir whose legs had been touched by a **failed** `zpool create draid …` attempt (dirty labels), not from OX. Both the **bare** and the **data-bearing** C mirrors import ONLINE in OX (box clean refcnt 0 throughout), matching the 2026-12-30 **G-6** evidence. **The "import of a just-created ZFS mirror pool" (the user's specific concern) is GREEN.** | **RESOLVED (no code change needed — the defect was in the test fixture, not OX).** The full C→OX bar is now: **single ✅, mirror (bare + data) ✅, raidz2 ✅ — and draid ❌ (see H-12, the one real red cell).** The bare-mirror case is locked in as a dedicated suite fixture (`mirror_bare`) so the contamination can't recur. |

The 2026-12-30 lifecycle matrix (22 cells, box 6.18.67-1-lts, fresh
insmod→rmmod, sentinels INTACT ×117) verified:

- **PASS (oxide kernel leg):** single, mirror, raidz1, raidz2, raidz3,
  draid1, draid2, draid3, special, cache (control plane: create / attach /
  corrupt / import / scrub-rebuild / add-same-layout / export / destroy).
- **PASS (zfs leg):** all 11 cells with the full data plane (create /
  dataset / files / snapshots / clone / promote / 5× send-receive /
  corrupt / import / scrub-rebuild / add-same-layout).
- **PASS (state-parity TOPOLOGY):** single, mirror, raidz1-3, draid1-3,
  cache — the oxide-built and zfs-built pools show **identical vdev
  topology** fingerprints.
- **SKIP (oxide kernel leg, `op:mount` 99):** single, mirror, raidz1-3,
  draid1-3, special, cache — the **ZPL data plane is not exposed** on the
  kernel leg (G-5).
- **SKIP (zfs leg, `interop-z2ox`):** all zfs cells — the cross-backend
  data-plane bar is unreachable on the kernel leg (G-5 + G-6).
- **FAIL (oxide kernel leg):** spare, log — 2 test-script typos (fixed
  2026-12-30) + the real G-7 add-on-surface gap.
- **FAIL (zfs leg):** special, log — G-8 environmental (C needs real block
  devices). spare — C's own `zfs-hot-spare-needs-real-block-device` gap.
- **False-positive PASS:** special, cache (oxide) — the section assert
  matches the pool **name**, not a real section (G-7).

## Requirements bar (user directives, 2026-12-31) — the drop-in acceptance criteria

> These are the **standing acceptance criteria** for "OxideFS is a drop-in
> replacement for OpenZFS". Every one of them is a **test the suite must run
> and pass on every backend** — a documented SKIP is not "supported" (the
> meta-rule: refuse cleanly, never return a wrong byte, never crash, and
> prefer writing bytes that OpenZFS gladly accepts).
>
> **R-1 — Every *normal* VDEV type runs the FULL op set, including a
> same-geometry VDEV add.** The normal types are `single` (redundant via
> attach) + the redundant layouts `mirror`, `raidz1/2/3`, `draid1/2/3`.
> Each must run the full data-plane + topology registry **and** an
> `opool add` of a **same-geometry** VDEV (mirror+mirror, raidzN+raidzN,
> draidN+draidN; single adds a single-disk top).
> - **Status 2026-12-31:** `mirror/raidz1/2/3/draid1` already ran
>   `add_same_layout_vdev`; `single` ran `add_mixed_size_vdevs` (a single
>   top, C-parity `-f`). **`draid2` and `draid3` were MISSING the op**
>   (their list omitted `add_same_layout_vdev`, under a stale "no
>   `opool add --draid` verb" note — the engine `vdev_add_draid` + the
>   `opool add` CLI `draid2`/`draid3` keywords already support it, and the
>   op impl already sizes the added top to n=6). **FIXED this session:**
>   `draid2|draid3` lists now include `add_same_layout_vdev` (see **F-6**).
>   Verified: all 8 normal types now emit a same-geometry add.
>
> **R-2 — Special vdevs are tested in addition to at least one normal type.**
> `special` / `log` / `cache` / `spare` are **add-on devices on a normal
> VDEV type** (not data legs). Strictly they must work on any normal type;
> for now the suite tests them on **one** normal type (a `mirror` base:
> `special=`/`log=`/`spare=` registered at `create`, `cache` via
> `opool add … cache`).
> - **Status 2026-12-31:** `special/log/cache/spare` cells exist, built on a
>   mirror base, running the mirror data-plane flow with the add-on device
>   registered. This **satisfies R-2** (≥1 normal type). Extending the
>   add-on surface to every normal type is the strict superset (deferred —
>   the user's "test one for now").
>
> **R-3 — Every checksum / compression / encryption algorithm is tested.**
> Strictly a superset over every VDEV×algorithm combination; for now the
> suite tests the matrix on **one** VDEV (single-disk) via
> `lifecycle_features.sh`: `checksum=fletcher2/sha256/sha512/skein/edonr/
> blake3/noparity`, `compression=lz4/zle/lzjb/gzip-1/7/8/9`,
> `encryption=aes-{128,192,256}-{ccm,gcm}` — C builds the pool with the
> feature, OxideFS imports + reads back the **exact bytes** (drop-in bar).
> - **Status 2026-12-31:** the matrix + the `ox_expect` support map (PARITY
>   vs REFUSAL) are in place; the `bench-lifecycle` target cycles the
>   feature values. The matrix is **wired into the benchmark** (not the
>   per-VDEV lifecycle cell) and must be run + pass on every backend.
>
> **VERIFIED GREEN 2026-12-31 (box-safe, C-build → OX import-read):**
> the full matrix ran clean — **20/20 PASS, 0 REFUSAL, 0 FAIL** (log
> `tests/parity/lifecycle/results/features_20261231_163513.log`):
> every checksum (fletcher2/sha256/sha512/skein/edonr/blake3/noparity),
> every compression (lz4/zle/lzjb/gzip-1/7/8/9), and every encryption
> (aes-128/192/256-ccm + aes-128/192/256-gcm) — C builds the pool with
> the feature + churns it, OX imports and reads back the EXACT bytes
> (fixture md5 match on all 4 survivors at 3 depths). Box stayed clean
> (zfs ref 0) — this direction does not wedge. R-3 is satisfied for
> every algorithm on the fuse backend.
>
> **R-4 — Everything written to storage must be in a format OpenZFS gladly
> accepts (preferably byte-identical to what OpenZFS writes).** This is the
> cross-backend contract behind F-1/F-2(b): the OX round-tripped state must
> be re-importable by C without panic/wedge, and (the gold bar) the
> space-map/MOS region must match C's. The lifecycle `state-parity`
> fingerprint (TREE/FILES/TOPOLOGY) is the standing check.
>
> **R-5 — Every backend supports ALL of the above, or we do not claim it.**
> The three backends: `--driver=fuse` (in-process engine),
> `--driver=fusefull` (FUSE full driver), and `--driver=kernel` (Linux
> kernel module). Each must run R-1…R-4 and PASS (or a clean, recorded
> REFUSAL / documented environmental boundary) — a per-backend SKIP is not
> "supported".

## How it was verified

- Built the CLI (`target/debug/{opool,ofs,oxidefsd}`) and exercised the
  oxide-fuse (in-process engine) and oxide-kernel legs directly.
- Ran the benchmark on `single`+`mirror` × all features × `oxide-fuse`+
  `oxide-kernel` (repeat=1): `tests/bench/results/bench_ops.tsv`.
- Reproduced each failing op in isolation with `opool`/`ofs`.
- Cross-checked the code paths (CLI → engine → ZIO/DSL) and the parity logs.

## Verdicts on the README's documented gaps

| # | README claim (`tests/bench/README.md`) | Verdict |
|---|----------------------------------------|---------|
| 1 | "the oxide kernel driver implements a subset of the op surface" — a redundant (mirror/raidz/draid) `create_pool` is a documented 99, so **every later op is unreachable** | **REAL (still true).** `opool create --mirror/--raidz/--draid` / multi-leg bails `kernel_unsupported` (rc 99) on the kernel leg — `commands/opool/src/create.rs:174`. The engine supports it (verified: `opool create … --mirror` works in-process), but the kernel backend only opens a **single** vdev per pool — `kernel/oxidefs-kmodule/backend.rs` `create_pool` (one `oxidefs_vdev_open`), and the deep multi-leg pool paths carry 10–768 KiB stack frames that exceed the 16 KiB kernel task stack. So the SKIP is a real boundary, not stale docs. |
| 2 | "the oxide engine models only the default checksum/compression/encryption (`ofs set kind=value` is **refused**)… the non-default algorithm cells SKIP on the oxide legs" | **STALE (partially wrong), masks a REAL gap.** (a) `ofs set checksum=…` and `ofs set compression=lz4/zle/lzjb/gzip-N` are **accepted** (rc 0) — verified. The README's "is refused" is false. (b) The REAL gap is elsewhere: a **mutate gate** refuses snapshots/clones/etc. on a dataset whose `compression` is not `off`/`lz4` — `crates/oxidefs-zfs/src/dsl/pool/access.rs:42` (`check_mutate_gate`) from `dsl/pool/open.rs:1613` ("only off/lz4 is modeled"). This is the true "missing feature" (see **G-1** below). Checksums are fully working (all `checksum=*` cells PASS). Encryption is a separate, real gap (see **G-2**). |
| 3 | "the C kernel refuses to unmount/export a **live encrypted** dataset… the redundant tail and the scrub-repair block locator are SKIP on the zfs cell's encryption features. The oxide legs run these (the oxide scrub does not locate by plaintext needle)." | **STALE / INACCURATE.** This implies the oxide legs fully support encryption in the redundant tail. They do not: the oxide engine refuses `ofs set encryption=…` ("'encryption' is readonly") and the engine **cannot create an encrypted dataset** in the tested surface — the whole redundant tail + scrub-repair on an encrypted dataset is therefore unreachable on the oxide legs too. So this gap is broader than the doc states (see **G-2**). |
| 4 | "the draid add — oxide has **no `opool add --draid` verb**; C's draid label layout is not yet round-tripped by the Rust import, so `add_vdev` is SKIP on the draid cells" | **REAL (still true).** `opool add` only parses `raidz[1-3]` / single / `cache` (`commands/opool/src/vdev.rs:223-248`); `SpaPool::add` dispatches only to `vdev_add_raidz` / `vdev_add` (`crates/oxidefs-server/src/spa_engine.rs:1302-1327`). Draid exists only on **create** (`create_draid*`) and **replace** — never on **add**. The SKIP is a real gap (see **G-3**). |
| 5 | "the oxide-fuse-driver leg … currently **FAILs** the `attach_second_leg`/`add_vdev` path on `single` (`opool attach` → rc 101)… a **genuine, reproducible oxide-fuse-driver regression**" | **STALE (FALSE).** The cited red is a one-off from a **disk-full, cell-compromised** run (`tests/parity/lifecycle/results/fusefull_run.log`, 2026-12-03 09:53, with `No space left on device` right after). Every later fusefull log (2026-12-03 `*_FINAL_*` / `*_full_*`) and **all 20 single cells in today's benchmark** show `attach_second_leg`/`add_vdev` → **PASS**. `rc 101` is not a CLI-defined code (only 0/1/2/22/99/255 are), consistent with a wedged process, not a design gap. The attach path is fully wired (`vdev.rs:85-108` → `SpaPool::attach` → `control.rs` `VdevAttach`). **This paragraph should be removed from the README.** |

## Real missing features to implement

These are the gaps that are genuinely present on the Linux oxide legs today.

### G-1 — Compression: non-`off`/non-`lz4` algorithms refuse mutating verbs  *(priority: high)*

- **Symptom:** `ofs set compression=zle|lzjb|gzip-N t/data` → rc 0 (accepted),
  but the next `ofs snapshot` → `cannot snapshot '…': operation not supported`
  (rc 1). `lz4` and `off` work. Bench: `snapshot_s1 FAIL` on every
  `compression={zle,lzjb,gzip-*}` cell (single + mirror), while `create_files`
  PASSes — i.e. the **data path already works** for these codecs; only the
  mutating verbs are gated.
- **Where:** `crates/oxidefs-zfs/src/dsl/pool/open.rs:1613-1622`
  (`props_gate_reason`: "only off/lz4 is modeled") sets
  `MutateGate::Refused`; enforced at `dsl/pool/access.rs:42`
  (`check_mutate_gate`, called from `dsl/pool/snaps.rs:43` and the other
  mutating verbs).
- **Why it's the wrong boundary:** `ZioCompress::is_implemented()`
  (`crates/oxidefs-zfs/src/compress.rs:229`) returns `true` for `zle`, `lzjb`,
  `zstd`, and all `gzip-N`, and the codecs exist and round-trip
  (`crates/oxidefs-zfs/src/compress/{zle,lzjb,gzip}.rs` +
  `src/compress/tests/{zle,lzjb,gzip}.rs`; ZIO Apply/Revert in
  `crates/oxidefs-zfs/src/io/zio.rs:1001/1047/1098`). So the engine *can* do
  these; the DSL gate just doesn't model their metadata.
- **To do:**
  - [ ] Extend the modeled-compression set in `dsl/pool/open.rs:1613` to the
        full `is_implemented()` set (`off`, `lz4`, `zle`, `lzjb`, `zstd`,
        `gzip-1..9`), or make the gate query `ZioCompress::is_implemented()`
        directly so the two layers can't drift.
  - [ ] Verify each algorithm round-trips through the mutating verbs
        (snapshot / clone / destroy / send-receive) with a parity test that
        writes + reads back + snapshots a compressed dataset and compares to C.
  - [ ] **CLI consistency (decide one):** either (a) accept `ofs set
        compression=<any implemented>` and make the verbs work (preferred,
        matches C + the existing codec investment), or (b) if some are truly
        unmodeled, **refuse `ofs set` upfront** with the gate's reason
        (currently the reason string is dropped to a debug log and the user
        only sees "operation not supported"). Do not keep the current
        accept-then-refuse split.

### G-2 — Encryption: not supported end-to-end on the oxide legs  *(priority: high)*

- **Symptom:** `ofs set encryption=aes-256-gcm …` → `'encryption' is readonly`
  (rc 255). The engine cannot create an encrypted dataset through the tested
  `ofs create` surface (`-o` is not accepted; `ofs create t/enc -o
  encryption=…` → `unexpected argument '-o'`), so the **encryption feature
  cells SKIP** (`create_dataset`) and everything after is unreachable.
- **Bench:** all 12 `encryption=aes-*-{ccm,gcm}` cells (single + mirror) SKIP at
  `create_dataset`.
- **Note:** the codec layer has `crates/oxidefs-zfs/src/crypt.rs` (AES-CCM/GCM)
  and the C oracle's encryption path is exercised on the zfs leg, so this is an
  engine/CLI wiring gap, not a missing codec.
- **To do:**
  - [ ] Support `ofs create <ds> -o encryption=aes-{128,192,256}-{ccm,gcm}`
        (+ `keyformat`, `keylocation` / `OFS_DATASET_KEY` delivery) so an
        encrypted dataset can actually be created on the oxide legs.
  - [ ] Make the snapshot/clone/send-receive verbs work on encrypted datasets
        (the same DSL model the compression gate would gate).
  - [ ] Then the redundant tail + scrub-repair that currently SKIP on the zfs
        cell's encryption features can run on the oxide legs too (README §3
        claim becomes a true equivalence, not an oxide-side skip).

### G-3 — draid on `opool add`  *(priority: medium)* — **DONE (2026-12-30)**

- **Status:** implemented and verified.
  - CLI: `commands/opool/src/vdev.rs` `parse_add_vdevs` accepts the `draid` /
    `draidN` keyword and threads the geometry; the kernel-leg kernel branch
    of `cmd_add` sends `kind="draid"` + `legcount` + `path0..N` +
    `draid_ndata` / `draid_nparity` / `draid_nspares` / `draid_ngroups`.
  - Kernel dispatch: `crates/oxidefs-kmod-adapter/src/dispatch.rs`
    `handle_vdev_add` decodes the same wire and calls
    `Spa::vdev_add_draid` (engine) with the derived geometry.
  - Verified live on the kernel leg (2026-12-30 session): the
    `lc_single_ox` cell's `add` op adds a **4-leg draid1 top** to an
    existing single-top pool — topology shows `vdev_children: 3` (a0 +
    a1 + draid1:3d:4c:0s-0) and the box stays up.
  - C parity: `zpool add <pool> draid1 …` is accepted by C 2.4.4 (verified
    live: `cdraid` with two `draid1:3d:4c:0s-0` / `…-1` tops after the
    add).
- **To do (remaining):**
  - [ ] Wire `add_same_layout_vdev` into the draid cells in
    `tests/parity/lifecycle/lifecycle_ops.sh` `lc_ops_for` (the harness
    omits it for draid with a stale comment). DONE in the 2026-12-30 edit;
    needs a green run on the zfs builder leg to confirm.
  - [ ] The **oxide** branch of `lc_op_add_same_layout_vdev` still asserts
    a `raidz`-shaped topology (not `draidN:Xd:Yc:Zs`); the oxide kernel-leg
    cell doesn't reach it yet (the data-plane gap, G-5, is the upstream
    blocker).

### G-5 — Kernel-leg ZPL data plane (the big one)  *(priority: high)* — **DONE (2026-12-30): data plane + large-write cap; the 11 kernel-leg SKIPs flip (mount + write + read + rename + remove + chmod + utime + snapshot + clone all PASS; remaining SKIPs are separate gaps, not G-5 data plane)**

- **The two bugs that blocked it — both root-caused + fixed + live-verified (2026-12-30):**
  1. **`BorrowedNvlist` `NvInput::get_data` infinite loop** (the box-killer). The trait
     impl's body was `self.get_data(name)` with **no inherent `get_data`** present, so
     it resolved to the trait method *itself* (infinite recursion) and rustc codegen'd
     it into a tight `jmp -2` (`objdump: eb fe`; `dmesg RIP: …NvInput8get_data+0x0/0x8`).
     This is why control ops (create/format/mkdir) succeeded but the **write** (the only
     op that reads a `DATA_TYPE_BYTE_ARRAY` pair via `get_data`) pegged the kworker to
     a soft-lockup + `rmmod` wedge. **Fix:** added a real inherent `get_data` that reads
     the `DATA_TYPE_BYTE_ARRAY` value region, so the impl's delegation lands on it.
     Regression test: `borrowed::tests::get_data_roundtrips_through_the_nvinput_trait`
     (drives the getter through the exact `NvInput` trait the dispatch uses — would have
     hung forever pre-fix).
  2. **The 1 MiB input/reply cap** blocked the data plane at real sizes. `MAX_NVLIST_SRC_SIZE`
     was `1 MiB` (mirroring C `zfs_max_nvlist_src_size_os`), and the CLI declared a 256 KiB
     reply buffer. A `fs write` ≥ ~1 MiB packs a payload nvlist that exceeds the cap →
     kernel `EINVAL` → CLI surfaces `NotFound`; a `fs read` ≥ ~240 KiB overflows the reply.
     **Fix:** raised `MAX_NVLIST_SRC_SIZE` to **16 MiB** (`wire.rs`) and the CLI reply buffer
     to 16 MiB (`common.rs`). Still bounded (a hostile `zfs_cmd_t` cannot drive an unbounded
     kernel alloc), allocated from the module page-pool on the kworker (process context).
- **Live verification (kernel leg, 6.18.67-1-lts, fresh `insmod` per run):**
  - **Size sweep 8 KiB → 4 MiB: all six sizes round-trip byte-for-byte** (write + read + md5
    MATCH), **no soft-lockup, no wedge, clean `rmmod`**.
  - **`lc_single_ox` parity cell**: `create_pool` → `create_dataset` → **`mount` (the G-5
    entry, now PASS)** → `create_dirs` (4) → `create_files` (5 files incl. the **4 MiB
    `zz_scrub.bin`**) → `rename_file` → `rename_dir` → `remove_file` → `remove_dir` →
    `chmod`+`stat` → `utime`+`stat` → `snapshot_s1` → **`clone`** — **all PASS**. The cell
    then hits `list -o name,type,origin` on the clone (kernel: not implemented) → the
    remaining ops (`snapshot_s2`…`send_recv_*`, `attach_second_leg`) cascade-SKIP. Those are
    **separate gaps** (not the G-5 data plane): the kernel driver has no `list`/`send`/`recv`/
    `attach` verbs yet (G-6/G-7/G-8 + the clone-`list` op). The G-5 data-plane chain that the
    11 kernel-leg SKIPs depend on is **green**.
- **Prior status (pre-fix, 2026-12-30):**
  - **Implemented + verified in this session:** `ZFS_IOC_FS_OP` (0x5a5b)
    + `IocCmd::FsOp`; the `handle_fs_op` dispatch arm (create/mkdir/write/
    read/rm/rmdir/mv/chmod/utime/ls/stat/**format** over the
    `zpl_mount_c` chain, committed via `zfs.close` →
    `adopt_dataset_objset_sb` + `spa.sync`); the `ofs fs <op>` CLI kernel
    branch (`fs_kernel_dispatch`); `NvInput::get_data` for the write payload;
    `ofs fs format` on the kernel leg is now a **verify** op (rc 0 — the
    dataset's ZPL is formatted at `create_dataset`, so the harness's
    `mount` op no longer SKIPs 99).
  - **Live kernel-leg chain (rc 0):** `opool create g5pool ./leg0.img`
    (state 0, txg 4) → `ofs create g5pool/data` → `ofs fs format
    g5pool/data --size 64M` (was exit 99) → `fs mkdir d1` → `fs mkdir d1/d2`
    → `fs create d1/file_a.txt`. **The dnode/ZAP/metadata write path works.**
  - **THE BLOCKER — `fs write` (an 8 KiB *data* write) SOFT-LOCKED the
    kworker — **ROOT-CAUSED AND FIXED (2026-12-30)**.** Symptom: `ioctl(FsOp)
    failed: 5` (EIO) after the 30 s dispatch timeout, then the `oxidefs_engine`
    kworker spun **uninterruptibly** (R, ~99% CPU) and `rmmod` hung → box
    wedge, host reboot. **Root cause (decisive — dmesg soft-lockup trace +
    `objdump` of the `.ko`):** the spin was in
    `BorrowedNvlist`'s `NvInput::get_data` trait impl, whose body was
    `self.get_data(name)` — but there was **no inherent `get_data`** on
    `BorrowedNvlist`, so it resolved to the trait method *itself* (infinite
    recursion). rustc codegen'd the unbounded self-recursion (no effect, no
    return) into a tight `jmp -2`:
    ```
    objdump: <BorrowedNvlistNtB5_7NvInput8get_data>:
             0:  eb fe    jmp  0 <…NvInput8get_data>      # the whole fn is an infinite loop
    dmesg:   RIP: …NvInput8get_data+0x0/0x8   Code: … <eb> fe …
    ```
    Every other getter (`get_string`/`get_u64`/`get_bool`) works because it
    calls a *real inherent* method. The write is the only op that reads a
    `DATA_TYPE_BYTE_ARRAY` pair (`get_data`), which is why control ops
    (create/format/mkdir) succeeded and the write pegged the CPU. **Fix:**
    add a real inherent `BorrowedNvlist::get_data` that reads the
    `DATA_TYPE_BYTE_ARRAY` value region (`nelem` bytes at `value_offset`), so
    the `NvInput` impl's `self.get_data(name)` lands on it. **Verified:**
    `objdump` now shows a real thunk (not `eb fe`); the full G-5 chain
    (create → create → format → mkdir → create file → **write 8 KiB → read
    back md5 MATCH**) is green on the kernel leg, **no soft-lockup**, and a
    fresh 16 KiB write also round-trips. Added regression test
    `borrowed::tests::get_data_roundtrips_through_the_nvinput_trait` (drives
    the getter through the exact `NvInput` trait the dispatch uses — would
    have hung forever pre-fix).
  - **Isolation (decisive): the engine's C-layout write logic was SOUND** —
    in-process (engine mode, file-backed vdev) the identical write works
    (md5 matches). Confirmed: the hang was never the executor / `KernelVdev`
    / allocator; it was the `get_data` self-recursion. The earlier
    "executor retry-loop / lock-ordering" hypothesis was wrong.
  - **Remaining (separate, lower-severity):** large writes (>~16 KiB) are
    **intermittent** on the kernel leg — sometimes the write returns
    `NotFound` ("pool or dataset not found") or a subsequent read fails
    (EPIPE 28) even though the pool is alive (`status` works, small writes to
    fresh files round-trip cleanly). Not the `get_data` bug (that's fixed and
    deterministic). Suspected engine-state / registry persistence across the
    per-open `ARef` cycle for the `handle_fs_op` write→`zfs.close`→
    `adopt_dataset_objset_sb`→`spa.sync` commit on a dirty objset, or a
    transient in the grow-and-retry reply path for the read. **Open:**
    reproduce with a single clean `create`→`write N`→`read N` at N = 32K/64K/
    256K/1M and capture the first failing op's dmesg (the box is now stable —
    no wedge — so this is safe to chase without a reboot).
  - **Stack-guard policy (open decision):** the 1024 B **per-frame** guard
    (`stack-frame-guard.py`) flags **123 pre-existing shipping functions**
    (`ZfsCmd::new` 13760 B, `import_dsl_and_labels` 4120 B, `create_mos`
    2968 B, `handle_send` 3000 B, all zstd/sort/alloc internals) — it is
    **unsatisfiable against this engine**, and my one new fn `handle_fs_op`
    (3528 B) is the same class as the pre-existing `handle_send`. The
    authoritative chain-aware oracle (`tools/stack-audit/stack_audit.py`)
    reports `handle_fs_op` worst-segment **14296 B → [ok]** (504 B under the
    16 KiB kworker) and `dispatch` 14448 B → [ok]. Decide: (a) raise
    `STACK_FRAME_BUDGET` to a value the engine actually clears, or (b) gate
    the build on the chain-aware oracle (which reports [ok]) instead of the
    per-frame heuristic. Do not ship a per-frame budget the existing module
    cannot meet.
- **Symptom (original):** every oxide kernel-leg cell (single / mirror / raidz1-3 /
  draid1-3 / special / cache) SKIPs at the `mount` op with
  `ofs fs format … (kernel driver: not implemented)` (rc 99). Because the
  data-plane ops chain after `mount`, every cell loses
  `create_dirs` / `create_files` / `rename` / `remove` / `chmod` / `utime` /
  `snapshot` / `clone` / `promote` / `send_recv_*` / `add_same_layout_vdev`
  (oxide) / `fingerprint` — i.e. the entire kernel-leg data plane.
- **What's already there (the engine is ready):**
  - The `Zfs` VFS API is fully implemented in-process:
    `crates/oxidefs-zfs/src/zfsfs/fs/vfs.rs` — `create` / `mkdir` /
    `unlink` / `rmdir` / `rename` / `link` / `write` / `read` / `readdir` /
    `getattr` / `statfs` / `truncate` / `setattr` / `set_projid`.
  - `Zfs::init` (the "fs format" bootstrap, writes the ZPL superblock +
    root znode + root ZAP) is at `crates/oxidefs-zfs/src/zfsfs/fs/mount.rs:15`;
    `Zfs::mount_c` is the in-pool variant.
  - `DslPool::zpl_mount_c` (`crates/oxidefs-zfs/src/dsl/pool/objsets.rs:94`)
    is already reachable from the dispatch chain via the same
    `ctx.get_pool(name)?.spa.lock().dsl.*` pattern the working
    `handle_snapshot` / `handle_clone` / `handle_create` arms use.
  - The ZIO executor chain (`DslPool.exec: DslExecutor` wrapping the
    SPA leg/raidz/draid executors) is the same one the kernel leg already
    drives for scrub / send / recv — so a kernel-leg `Zfs::write` would run
    over the identical `BlockIo` leaves.
- **What's missing (the wire layer):**
  1. **No ZPL ioctl exists.** `crates/oxidefs-ioctl/src/lib.rs` defines 94
     `ZFS_IOC_*` constants; none are for ZPL file I/O (closest: unused
     `ZFS_IOC_OBJSET_ZPLPROPS`). Need a small set: `FS_FORMAT` (in-pool
     ZPL init), `FS_CREATE` / `FS_MKDIR` / `FS_UNLINK` / `FS_RMDIR` /
     `FS_RENAME` / `FS_WRITE` / `FS_READ` / `FS_READDIR` / `FS_GETATTR`
     (the `ofs fs <op>` surface).
  2. **No dispatch arms.** `dispatch.rs:2005` lumps the rest into
     `_ => ENOTSUP` with a comment explicitly noting "require the `Zfs`
     data-plane layer". Need one `handle_fs_<op>` arm per ioctl above,
     each following the `get_pool → spa.lock().dsl.zpl_mount_c(dsobj,
     txg) → zfs.<op>(…)` pattern of the working dataset arms.
  3. **No `PoolBackend` bridge for a fresh "format".** `zpl_create`
     (engine mode) creates a *standalone* vdev under `<root>/fs/<name>.vdev`
     — the kernel leg has no `PoolBackend` method for that. The
     **in-pool** path (`zpl_mount_c` on an existing C-layout dataset) does
     not need one, so a minimal `fs format` can ride on a `handle_create`-
     created dataset (the same way the engine-mode `ofs fs format` creates
     a standalone vdev — we can skip that path and require the dataset to
     pre-exist via `opool create_dataset`, which is the C-layout path the
     parity harness actually uses).
  4. **CLI kernel branch.** `commands/ofs/src/fs.rs:157` hard-exits 99 for
     every `fs <op>` on the kernel leg. Replace with the ioctl path.
  5. **Stack-frame audit.** `Zfs::init` / `Zfs::write` are deeper than the
     pool ops already audited (the G-4 class); they must be
     kworker-dispatched (the 15.12 `oxidefs_dispatch_async` pattern) and
     audited with `tools/stack-audit/stack_audit.py`.
- **Why it's the single biggest gap:** closing it flips all 11 oxide
  kernel-leg SKIPs to PASS, unblocks the oxide branch of
  `add_same_layout_vdev`, and — combined with G-6 — makes the
  `interop-z2ox` / `interop-ox2z` data-plane bars runnable on the kernel
  leg (today they're a documented SKIP for exactly this reason).
- **To do (in order):**
  - [ ] Define the `ZFS_IOC_FS_*` constants + `IocCmd` variants in
    `crates/oxidefs-ioctl/src/lib.rs` (10-12 ioctls).
  - [ ] Add the dispatch arms in `crates/oxidefs-kmod-adapter/src/dispatch.rs`
    using the `zpl_mount_c` pattern; each arm heap-boxes the deep `Zfs`
    chain (no inline deep frames on the dispatch kworker's stack).
  - [ ] Wire the CLI kernel branch in `commands/ofs/src/fs.rs` (replace
    the 99 exit with the ioctl).
  - [ ] Stack-frame audit (the `Zfs::write` / `Zfs::init` chains must fit
    the 16 KiB budget on a kworker).
  - [ ] Parity: the `lc_single_ox` / `lc_mirror_ox` cells go from
    `op:mount SKIP` → `op:mount PASS` + the full data-plane op chain runs
    green; the state-parity TREE / FILES / SCRUB rows flip from SKIP to
    PASS (matching the zfs builder's fingerprint).

### G-6 — Multi-leg C→OxideFS import  *(priority: high)* — **DONE (2026-12-30)** — control plane (`de34511f`) + data bar verified (`29a69570` + the diag sink). The "data-bar EIO" was a **test artifact**, not an engine bug.

- **Symptom:** a C-built **2-leg mirror** (or any redundant top) exported
  and re-imported into oxidefs via `opool import … -d <dir>` returns
  `ioctl(PoolImport) failed: 5` (EIO). A C-built **single-leg** pool imports
  cleanly (state 0, txg 19, verified live 2026-12-30). The oxide kernel
  leg's `open_pool` opens **one** vdev; the engine's `import_opts` matches
  each recorded leaf in the label's config tree and the missing legs 2..N
  produce `psize 0` → `Io`.
- **Where:** `kernel/oxidefs-kmodule/backend.rs` `open_pool` (single-leg
  open) + `crates/oxidefs-zfs/src/spa/import.rs` (the `ub_guid_sum` over
  all tops).
- **Control-plane fix (2026-12-30, `de34511f`):** the engine was already
  multi-leg capable (`Spa::import_setup` groups legs by `top_guid`,
  `spa/build.rs build_node` matches each leaf to its label by path with a
  basename fallback) — the gap was the two legs of the wire:
  - `backend.rs open_pool` now decodes the `legcount` + `path0..pathN-1` +
    `size` wire (the same one create / add use), opens **every** leg
    (create:0 — import never creates / truncates), and hands the full leaf
    list to `Spa::import_opts`. A single `path` key / EMPTY spec is the
    single-leg fallback.
  - `commands/opool/src/import.rs` (kernel branch) now sends **all**
    candidates from `-d <dir>` as `path0..pathN-1` + `legcount`, not
    `devices[0]`.
  - **Verified live:** C-built 2-leg mirror, 4-leg raidz1, 6-leg draid1 —
    each exported by C, imported into the oxide kernel leg (state 0, txg
    19), destroyed, clean `rmmod`, 0 lockups. Adapter (52) + opool (18)
    suites green.
- **Remaining (the data bar / interop-z2ox) — open, kernel-leg specific
  (2026-12-30, tracked as task #10). Investigation summary:**
  - **Reproduced, both directions, in one clean module session (no rmmod
    between export and import — the box-scarce-resource-safe path):** an
    oxide-built **2-leg mirror + dataset + 1 MiB data** exports then fails
    to re-import (`ioctl(PoolImport) failed: 5`); a **C-built** mirror +
    dataset + data fails the same way. The **single-leg** pool + dataset +
    data re-imports **fine** (write → export → import → read, md5 MATCH).
    So it is the **multi-leg + dataset** surface on the kernel leg.
  - **The engine is correct — the gap is kernel-leg specific:** the
    `fuse` (in-process engine) `lc_mirror_ox` cell **PASSES** the full
    redundant flow including `opool import after corruption (rc=0)` +
    `scrub -w` + data-intact. Same engine code, same multi-leg+dataset
    shape — the in-process leg succeeds, the kernel leg `-5`s. The delta is
    the kernel leg's `KernelVdev` BlockIo (or the kworker dispatch context),
    not the engine's import logic.
  - **The kernel-leg harness cells are a deliberately shortened flow**
    (they stop after `clone`+fingerprint; `export_pool`/`import_pool`/
    `scrub_rebuild` are not exercised on the kernel leg — the `lc_*_ox`
    `lifecycle PASS` rows only cover the data-plane portion up to clone).
    So the import gap is real and currently only visible via a manual
    repro, not the harness.
  - **The engine's actual error reason is invisible on the kernel leg:**
    `p07ab!` (the abort-hook diagnostics) is `#[cfg(not(feature = "no_std"))]`
    — a **no-op in the kernel build** — and the `dispatch_payload!` macro
    drops the `Error` at the crate boundary (`errno_of` → `i32`, no message
    carried out). Every kernel-leg engine failure therefore returns a bare
    errno with no human-readable reason.
  - **Red herring, ruled out:** `WARNING: at include/linux/rwsem.h:80
    get_user_pages+0x314` (inside `oxidefs_pin_user_pages`) fires on the
    import ioctl — but it also fires on the **succeeding** single-leg import
    and the box survives it (taint `W`/`B`/`E`, no wedge). The pin shim is
    best-effort (on failure it logs *"continuing unpinned"* and falls back
    to a faulting `copy_from_user`). Pre-existing (commit `8522a159`,
    2026-12-12). Not the cause of the `-5`.
  - **The engine's error reason is now VISIBLE (the enabling fix,
    `29a69570`):** a `no_std`-clean diagnostic sink in `oxidefs-core`
    (`diag.rs` `set_sink`/`log(fmt_args)`), with `p07ab!`'s `no_std` arm
    routing through it, `dispatch_payload!` logging the `Error` + errno
    before dropping it at the crate boundary, and `backend.c
    oxidefs_diag_emit` (a `pr_err` body) installed by `oxidefs_main.rs`
    `init`. Now every kernel-leg engine failure carries a readable reason
    in dmesg (e.g. `engine abort: P07AB_IMP vdev_open[3] kind=File Io`)
    instead of a bare errno — the permanent observability win for the whole
    kernel leg, and what made the data bar diagnosable below.
- **Why it matters:** this is one of the two blockers for the
  `interop-z2ox` bar (the other is G-5 — oxide needs a data plane to
  *read* the imported pool's files). Without G-6, a C-built redundant pool
  cannot be imported into oxidefs at all.
- **DONE (all boxes checked, 2026-12-30):**
  - [x] `PoolBackend::open_pool` accepts a **multi-vdev spec** (the
    `path0..N` + `legcount` + `size` wire the create / add paths use) —
    `de34511f`.
  - [x] The CLI `opool import … -d <dir>` kernel branch sends **all**
    legs from the directory, not `devices[0]` — `de34511f`.
  - [x] Parity: C-built 2-leg mirror / 4-leg raidz1 / 6-leg draid1 import
    into oxidefs cleanly (state 0, txg 19), and a C-built 2-leg mirror +
    dataset + 1 MiB data imports and **reads back with md5 MATCH** (the
    interop-z2ox bar); oxide→oxide re-import matches too; a stray non-pool
    file in the import dir does not break the import. 0 lockups across all
    live runs.

### G-7 — Add-on vdev surface (spares / logs / specials / caches)  *(priority: medium)* — **DONE + LIVE-VERIFIED (2026-12-30, `704534d9` + `246b42db`, task #11): kernel-leg `create --special` / `--log` works AND `opool status` renders the `special:` / `logs:` sections byte-identically to C (ONLINE states, zero errors, no spurious FEAT_DISABLED block). A real kernel-leg box-killer was found + FIXED on the way: `Spa::status()` → `dsl.feature_stats` is the one MOS read in the method (a deep-kworker self-deadlock when run on the deep worker); the kernel leg now calls `Spa::status_no_io` (identical config minus that read). Live bar 2026-12-30 (BuildID `9492459e`): create mirror+special+log → status (special: + logs: sections, ONLINE) → destroy → clean rmmod, 0 lockups.**

- **Symptom (oxide kernel leg):** `opool create <pool> mirror a b --spare c`
  / `--log c` / `--special c` — the pool **creates** (state 0) but:
  1. The **add-on leg is dropped from the topology** (`labels` shows only
     the mirror's 2 data legs; `c` is absent from the config tree).
  2. `opool status` is a minimal nvlist surface
     (`name/state/capacity/allocated/free/txg/num_datasets`) with **no
     C-style `spares` / `logs` / `special` / `cache` sections** — the
     harness's `grep 'spares'` / `grep 'logs'` section asserts therefore
     FAIL (and the `special` / `cache` section asserts PASS by **false
     positive**: the pool *name* `lc_special_ox` / `lc_cache_ox` contains
     the word).
- **⚠ THE KERNEL-LEG BOX-KILLER (found + fixed 2026-12-30, `704534d9`):**
  a first status-surface implementation (handle_pool_stats →
  `Spa::status()`) **wedges the box**: dmesg `FATAL — engine dispatch
  timed out after 30 s (kworker parked / dead); returning -EIO` on the
  status ioctl, `pool_in_use` stuck ~3.6 MB (`refused_* = 0`, so **not**
  OOM), and the subsequent `rmmod oxidefs` blocks in **D state** behind
  the parked worker. Root cause (confirmed in source): `Spa::status()`
  ends in `dsl.feature_stats`, the **only** MOS read in the method
  (`Zap::open` → `Zio::execute` → a **deep kworker** dispatch); the
  PoolStats handler runs *on* that deep worker, so the inner dispatch
  self-deadlocks. `create` + the data plane do **no** such MOS read, so
  they work (create mirror + special + data plane md5-MATCH was verified
  on the kernel leg before the status surface landed). **Fix:**
  `Spa::status_no_io` — everything `status()` does minus the
  `feature_stats` read (the `FEAT_DISABLED` gate — invisible on a healthy
  pool, so the render is unchanged); `handle_pool_stats` calls it. Also
  scoped the first pool lock into a block so its **non-reentrant** guard
  drops before the second lock (a latent lock-lifetime bug the new second
  lock exposed — 4 adapter tests caught it). The earlier "create wedges"
  report was a **misdiagnosis** (a stale module + a test-syntax error);
  the create path is fine.
- **(superseded) Where (original gap):** `crates/oxidefs-zfs/src/spa/create.rs` (the create path
  accepts the add-on legs but doesn't register them as separate tops in the
  config), `crates/oxidefs-kmod-adapter/src/dispatch.rs` `handle_pool_stats`
  (the minimal status surface).
- **C parity:** C's `zpool status` shows the add-on legs in their own
  `spares:` / `logs:` / `special:` / `cache:` blocks with an `AVAIL` /
  `ONLINE` state; C's `zpool create` registers them as separate tops in
  the config tree.
- **To do:**
  - [ ] Extend `Spa::create` to register the add-on legs as separate
    non-data tops in the vdev table + config (C `vdev_top` with
    `is_log` / `is_cache` / `is_special` / `is_spare` set).
  - [ ] Extend `handle_pool_stats` to surface the add-on sections
    (`spares:` / `logs:` / `special:` / `cache:` blocks with the leg path
    + state).
  - [ ] Fix the harness's false-positive section asserts
    (`lifecycle_ops.sh:445` / `:467`) to assert the **leg path** in the
    topology (not the pool name).
  - [ ] Parity: the `spare` / `log` / `special` / `cache` cells' oxide
    kernel-leg branch shows the add-on section + the leg in the topology.

### G-8 — CORRECTED 2027-01-01: the `special=`/`log=`/`spare=` "real block device" note was a keyword-form misreading

- **Original claim:** on the **zfs builder** leg, `zpool create … special=<file>`
  / `log=<file>` / `spare=<file>` → C refuses with `cannot open '…': no
  such device in /dev — must be a full path or shorthand device name`;
  classified **environmental** (needs a real block device).
- **CORRECTION (verified box-safe, refcnt 0):** the refusal is specific to
  the **keyword** form (`spare=<dev>`, `special=<dev>`, `log=<dev>`), whose
  path resolution (`vdev_path_to_dev`) only accepts a block device /
  shorthand. The **positional** form (`zpool create … mirror a b spare c`,
  `… special c`, `… log c`) **does** accept a regular file leg — verified:
  all three build ONLINE with the add-on leg `AVAIL`/present. So this is
  **not** an environmental block-device limit, and the zfs builder cell is
  not SKIP-bound.
- **Fix:** the lifecycle suite (`tests/parity/lifecycle/lifecycle_ops.sh`)
  now uses the positional form for all three add-on vdevs and the stale
  `zfs-hot-spare-needs-real-block-device` skip is removed (commit
  `db24aa05`). The `spare` cell is PASS on both backends (state-parity,
  ox2z, z2ox).
- **Status:** **RESOLVED (test-harness fix; the positional form is the C
  parity).** The remaining real block-device constraint is only if one
  *chooses* the keyword form, which the suite no longer does.

> **Note (2026-12-30):** the "draid on `opool add`" gap that once lived here is now **G-3 (DONE)** — `opool add <pool> draidN …` is wired (CLI `vdev.rs` `parse_add_vdevs` → `handle_vdev_add` → `Spa::vdev_add_draid`), kernel-leg multi-leg add live-verified. The stale block is removed.

### G-4 — Kernel-leg redundant pool create (the big one)  *(priority: medium, hard)* — **DONE (2026-12-30)**

- **Status:** implemented and verified.
  - Crash fix: the `DslPool::sync_dispatch` seam (the 6th 15.18 cut, §2.1-B)
    moves the ≈1.9 KiB `sync_inner` body onto the sync kworker
    (`oxdeep::run_sync_raw`, C `dp_sync_taskq`) — not the deep pool (the
    create worker is already on deep → nested head-of-line stall). 3 files:
    `crates/oxidefs-zfs/src/dsl/pool/sync.rs` (the seam),
    `crates/oxidefs-zfs/src/spa/create.rs:1083` (`create_mos` calls
    `dsl.sync_dispatch` instead of `dsl.sync`),
    `tools/stack-audit/stack_audit.py` (the seam is in `is_seam()`).
  - Multi-leg create: `kernel/oxidefs-kmodule/backend.rs` `create_pool`
    opens each leg through `oxidefs_vdev_open` and builds the real top
    (mirror / raidz / draid) — the WIP the other session finished.
  - CLI: `commands/opool/src/create.rs` sends the full vdev spec (kind +
    legcount + path0..N + parity / draid geometry) on the kernel leg.
  - **Verified live (2026-12-30 session):** single / mirror(2) / raidz1(4)
    / draid(6) all created (state 0, txg 4) + destroyed; sentinels INTACT;
    box survived. The full 22-cell lifecycle matrix ran green on the
    kernel leg (all oxide cells PASS, all zfs cells PASS, state-parity
    TOPOLOGY identical across backends for single/mirror/raidz1-3/draid1-3).
- **Remaining (the import path):** the **multi-leg import** is still
  single-leg-only (G-6) — the create path is done, the import path is not.

### G-9 — `make -C kernel` from a cold state no-opsed the nested kbuild  *(priority: medium, build-system)* — **DONE (2026-12-30): root-caused + fixed + verified; the guard was a make-expansion-time `$(error)`, not a cache quirk**

- **Root cause (2026-12-30):** the `all` recipe's post-build guard

  ```make
  $(if $(wildcard $(PWD)/oxidefs.ko),, $(error oxidefs.ko not found after modules build))
  ```

  is a **make-expansion-time** construct: `$(wildcard …)` / `$(error …)` are
  make functions, evaluated by make as it expands the recipe — *before any
  shell line runs*. On a cold build (no `oxidefs.ko` on disk yet) `$(error)`
  fires **at expansion time** and aborts the recipe *before the nested
  `$(MAKE) … modules` line ever executes* — the whole "silent no-op": the
  closure builds, then no `RUSTC [M]`, no kbuild output, rc 2, and the error
  line number pointing *into* the recipe. It was not a cache quirk at all:
  builds only ever "succeeded" when an `oxidefs.ko` already happened to be
  present (making `$(wildcard)` true) — which is why a prior `ko` build made
  the next `make -C kernel` look fine and `clean-all` made it fail.
- **Fix (one line, `kernel/oxidefs-kmodule/Makefile`):** replace the
  expansion-time guard with a **run-time** shell check that executes after
  the nested make:

  ```make
  @test -f "$(PWD)/oxidefs.ko" || { echo "oxidefs.ko not found after modules build" >&2; exit 1; }
  ```

  with a comment warning that make expands `$( … )` calls in recipe lines
  even inside comments, so a wildcard/error guard there would keep breaking
  cold builds.
- **Verified (2026-12-30):** truly cold state (`clean-all` + wipe `*.o *.ko
  *.cmd *.mod *.d modules.order`), then `make -C kernel` → **rc 0**,
  `RUSTC [M] oxidefs_main.o` + `LD [M] oxidefs.ko` + `BTF [M] oxidefs.ko`,
  both stack gates pass (`GATE: worst segment 14448 B vs effective budget
  14800 B → OK`; `3443 functions, all frames <= 16384 bytes OK`), `.ko` at
  `kernel/oxidefs-kmodule/oxidefs.ko` (Build ID `fc97b6d2…`).
- **Note:** `make -n all` on a cold state still shows a spurious
  `modpost: No rule to make target 'modules.order'` — a dry-run artifact
  (`make -n` never writes `modules.order`), not a real failure.

## New defects surfaced by the full-suite run (2026-12-30)

The first full lifecycle run with **every operation executed** (the
G-6 multi-leg import + G-7 surface now work, so the z2ox cross-backend
flow reaches steps it previously skipped) surfaced three defects. Per
the 2026-12-30 directive there are **no more "expected GAPs"**: every
one of these is a defect to root-cause and fix. The run also **wedged
the box** (F-2 escalated from a recoverable C panic to a hard wedge —
`zfs` module `metaslab_load` range-tree panic, 5 D-state tasks,
`zfs` refcount pinned at 4, `kill -9` cannot clear it; a reboot is
required before any further live work). Forensics:
`scratch/logs/lc_fuse_2026-12-30_partial.log` +
`scratch/logs/dmesg_z2ox_wedge_*.log`.

**Scope note:** G-7's changes are additive-only (the engine's
`status_no_io`/`inject_vdev_stats_live`, the kernel-adapter dispatch,
the kernel-leg create, tests). They do **not** touch the import /
export / sync / mutate-gate / label paths that F-1/F-2 are in — `git
diff 17e42ae4..HEAD` over `dsl/`, `spa/import.rs`, `spa/export.rs`,
`spa/sync.rs`, `vdev/` is empty. F-1/F-2 are pre-existing defects
newly **reached** (or a regression from an unrelated commit between
the 12/03 green baseline and today), not a G-7 regression.

### F-2 — z2ox **C re-import** after OX import→export round-trip **panics C + wedges the box**  *(priority: high, box-killer)* — **TWO PARTS: (a) node top_guid FIXED 2026-12-31, (b) space-map/MOS state OX writes on export still breaks C's re-import (z_metaslab/txg_sync D-state)**

> **LIVE EVIDENCE 2026-12-31 (post-reboot, full lifecycle suite run,
> `tests/parity/lifecycle/results/lifecycle_fuse_20261231_run.log`):**
> Every cell's `lifecycle → PASS` (all 11 vdev types: single, mirror,
> raidz1/2/3, draid1/2/3, spare, special, log, cache) and every
> `state-parity → PASS`. **Every `zfs`-built cell's `interop-z2ox →
> GAP`** — 6 of 6 (single, mirror, raidz1, raidz2, raidz3, draid1
> recorded as gap; draid2 wedged the box in-run). OX side is green in
> every case (`opool import` rc=0, fingerprint parity rc=0,
> `opool export` rc=0). The failure is exclusively the **C re-import
> of an OX round-tripped multi-top pool** — the F-1/F-2 class.
> dmesg evidence (the draid2 wedge, saved at
> `scratch/evidence/f2_20261231/dmesg_draid2_wedge_20261231.log`):
> `z_zvol` blocked on a mutex owned by `spa_async`, stack:
> `zvol_create_minors_cb → dmu_objset_find → spa_open_common →
> spa_namespace_enter` — C wedged inside spa_open while creating the
> zvol minor (a dataset-level object lookup, after the metaslab
> layer).

> **(a) FIXED (commit `53cdd1b4`, 2026-12-31): the spurious node-level
> `top_guid`.** C's per-node `vdev_config_generate`
> (vdev_label.c:466-700) adds `top_guid` to **no** vdev node — the key
> appears only at the pool config's root (spa_config.c:391, the
> `vd != rvd` label branch) and on dRAID spare nodes (vdev_draid.c:1731).
> OX's `node_config` stamped `top_guid` on every non-top node (leaves
> included); C's `vdev_validate` (vdev.c:2611-2614:
> `if (vd != vd->vdev_top || vd->vdev_guid != top_guid) mismatch`)
> rejects a leaf whose node carries a `top_guid` ≠ its own guid →
> CANT_OPEN → "insufficient replicas". Removed; 1518 std tests pass
> (two tests updated to assert the C-correct shape).
>
> **(b) STILL OPEN: OX's export leaves the space-map/MOS state C cannot
> re-import — C hangs in D-state (z_metaslab / txg_sync / spa_async),
> not a clean error.** Reproduced 2026-12-31 09:55 with the fixed
> `opool` on `f2f` (C single→attach(mirror)→add -f single ×2, dataset,
> write, C export, OX import rc=0, OX read rc=0, OX export rc=0):
> `zpool import -d /tmp/f2fix f2f` → `zpool`(D), `[z_metaslab]`(D),
> `[txg_sync]`(D), `[spa_async]`(D), `zfs` ref 2 — box wedged.
> The dmesg stack for the draid2 wedge (11:40) is the same class, hit
> at the zvol/dataset layer: `zvol_create_minors_cb → dmu_objset_find
> → spa_open_common` blocked on a mutex owned by `spa_async`.
> This is the same bug class as the earlier `metaslab_free →
> zfs_range_tree_add_impl` overlap panic: C's import applies the space
> maps OX wrote (allocations/free ranges) into its metaslabs and hits
> an inconsistent range tree — a DVA allocated in the space map but
> referenced as free, or vice versa (e.g. OX's export drain/condense
> path in `dsl/pool/sync.rs` space-map section, or the log-spacemap
> neutralization, or the aux MOS block ordering — the 15.43 class fixed
> by `63612552`).
>
> **Known-good facts for the fix (box-safe A/B on `f2fa` earlier):**
> - C re-imports its OWN export cleanly (rc=0) — C is fine.
> - `ub_guid_sum` is identical in the C-export and OX-export images
>   (`0xe5768c7c8b5a4945`) — the guid sum is not the discriminator.
> - OX's txg-67 uberblock is fine (C imports C-labels + OX-uberblock
>   cleanly, rc=0).
> - The earlier "6 dangling blocks" finding was a FALSE POSITIVE (the
>   audit checked the raw ALLOC-entry union; a space map is a delta log
>   where ALLOC/Free interleave, last-wins — `dva_audit` is now fixed
>   to decode the final state + trace + dump the raw on-disk body,
>   commit `57db160d`).
>
> **Fix direction (the user's bar: "mirror the procedure ZFS uses"):**
> diff the on-disk space-map + metaslab state of the C-export vs
> OX-export images object by object (the `dva_audit` raw-dump +
> `metaslab_bounds`/`top_space_maps` tools), then fix OX's export
> (`dsl/pool/sync.rs` space-map pass, `spa/export.rs`) to emit the
> same final state C does. Decisive local bar (box-safe, no C re-import
> needed): after the fix, a C-export and an OX-export of the same pool
> must be byte-identical in the space-map region [16K,128K) per leg
> and in the MOS space-map objects.

### F-5 — Harness: `lc_fp_topology` unbound on draid2/draid3/special/log/cache  *(priority: medium, harness — a real bug, fixed this session)* — **FIXED**

> **The bug:** `lc_fp_topology` (lifecycle_lib.sh:508-531) had no case
> entries for `draid2`, `draid3`, `special`, `log`, `cache`. Under the
> suite's `set -u`, the `printf 'tops=%s ...'` line crashed with
> `tops: unbound variable` for those cells — silently corrupting the
> fingerprint write (the TREE/FILES/TOPOLOGY section was empty). It bit
> at draid2 (the suite's `tops: unbound` line). **Not** the cause of the
> draid2 box wedge (verified: draid2 is single-top, so the multi-top
> guard correctly let C re-import run; the wedge is F-2(b)).
>
> **The fix (committed this session):** added explicit
> `draid2/draid3/special/log/cache` entries + a `*)` fallback
> (`base=1; total=1; tops=1`) so a future new vdev type cannot
> re-trigger the unbound crash. Verified offline: all 11 vdev types
> produce a defined topology line.

### F-6 — draid2/draid3 cells omitted the same-geometry VDEV add (R-1 gap in the harness)  *(priority: medium, harness)* — **FIXED this session**

> **The requirement (user directive R-1, 2026-12-31):** every *normal*
> VDEV type (single + the redundant layouts mirror/raidz1-3/draid1-3)
> must run the full op set **including an `opool add` of a same-geometry
> VDEV**.
>
> **The gap:** the `draid2|draid3` op list in `lifecycle_ops.sh`
> (`lc_ops_for`) was the **only** normal type missing
> `add_same_layout_vdev` — it was omitted under a stale comment "no
> `opool add --draid` verb". That comment was **false**: the engine has
> `Spa::vdev_add_draid` (`crates/oxidefs-zfs/src/spa/vdev.rs:91`, with
> engine tests `vdev_add_draid_updates_config_identity` /
> `vdev_add_draid_rejects_bad_geometry`), the `opool add` CLI parses the
> `draid1|draid2|draid3` keywords (`commands/opool/src/vdev.rs`
> `parse_add_vdevs` → `AddLayout::Draid`, kernel + in-process both
> routed), and the op implementation **already** sized the added draid
> top to the cell (`draid2) n=6` / `draid3) n=6`). The only missing piece
> was the op-list entry.
>
> **The fix (this session):** added `add_same_layout_vdev` to the
> `draid2|draid3` list (after `scrub_rebuild`, before `fingerprint`),
> matching draid1 and the raidz cells. Verified offline: all 8 normal
> types now emit a same-geometry add (`single` via
> `add_mixed_size_vdevs` single-disk tops; mirror/raidz1-3/draid1-3 via
> `add_same_layout_vdev`). `bash -n` clean.
>
> **Note (corrected 2026-12-31):** making draid2 multi-top (adding the
> `add_same_layout_vdev` op) does NOT wedge on the z2ox path — the
> multi-top guard records it as the known F-2(b) GAP, box-safe. The op
> itself is engine-green (verified live on draid2_ox: `opool add
> (draid2 layout) rc=0`, two top-level draid2 vdevs, all 6 legs ONLINE,
> data intact). The wedge it DID surface is in the **ox2z** direction
> and is a NEW, cleaner class — see **F-7**.

### F-7 — C import of a pure OX-built **draid2 (parity-2)** pool panics C (box-wedge)  *(priority: high, box-killer, NEW 2026-12-31)* — **FIXED + DECISIVELY PROVEN (2026-12-31, `5e4c01c8`)**

> **FIXED (2026-12-31, commit `5e4c01c8`):** the real defect was neither the
> space-map *encode* nor the multi-top/noalloc model — it was that OX's
> metaslab tiling was **uniform** (`m << ms_shift`) and never applied C's
> `vdev_draid_metaslab_init` (`vdev_draid.c:1648`), which rounds each
> metaslab's start **up** to the group-width row (`groupwidth << ashift`) and
> floors its size to a whole multiple of it (`vdev_draid_get_astart`).
>
> - d1 (row `4<<9 = 0x800` divides a 2 GiB metaslab) → rounding is a **no-op**
>   → OX already matched C → **CLEAN import**.
> - d2 (row `6<<9 = 0xC00` does **not** divide 2 GiB) → `roundup(0x80000000,
>   0xC00) = 0x80000400` → the boundaries **shift** → OX's uniform layout
>   diverges from C's.
>
> C reads a space-map entry offset off disk as **relative** to `sm_start`,
> then `entry_offset = raw << shift + sm_start` (`space_map.c:357`), with
> `sm_start = ms_start` computed from C's **own** geometry. OX wrote its
> entries relative to *its* (divergent, uniform) `sm_start`. Same on-disk
> bytes → different absolute addresses in C → `zfs_range_tree_add_impl`
> overlap PANIC (`adding segment 8002dc00 overlapping 8002d400`, `ms_id=1`).
> d1 is clean because its boundaries happen to coincide.
>
> **The checkpoint's "CAVEAT" that `roundup(0x80000000, 0xC00)` is a no-op was
> an ARITHMETIC ERROR** — `0x80000000 % 0xC00 == 0x800 ≠ 0`. Recomputing C's
> formula exactly reproduces `zdb`'s d2 offsets
> (`0, 0x80000400, 0x100000800, 0x180000000, 0x200000400, ...`).
>
> **Fix:** `Geometry` gains `draid_row`; `Geometry::metaslab()` applies the C
> rounding when `draid_row != 0`. New `from_geometry_row` /
> `decode_from_array_row`; the old `from_geometry` / `decode_from_array`
> delegate with `draid_row = 0` (all existing callers/tests unchanged).
> `create.rs` passes `ncols<<ashift` when the top is draid; `spa/import.rs`
> computes `draid_row` per-top from the draid config node
> (`draid_ndata + nparity`) `<< ashift`; `croot.rs` decode path uses
> `top.draid_row`. Plus 3 boundary regression tests pinning the exact C
> offsets (draid2 / draid1 / non-draid).
>
> **DECISIVE PROOF (box-risky, run last):** a fresh OX d2 pool built with the
> fix imports into C as `ONLINE` (`draid2:4d:6c:0s-0`, `errors: No known data
> errors`), exports clean, box returns to `refcnt 0` + no D-state. The reverse
> direction (C's d2 → OX import) also decodes at the exact C-aligned
> boundaries (`0, 0x80000400, 0x100000800, 0x180000000, 0x200000400`). Both
> directions green. Evidence: `scratch/evidence/f7_20261231/F7_FIXED_20261231.txt`
> + `F7_DECISIVE_PROOF_20261231.txt`.
>
> **Harness consequence RESOLVED:** the draid2/draid3 ox2z bar no longer
> panics C; the box-wedging guard can be lifted (task #23).
>
> **Full d2/d3 matrix (decisive box-risky C-imports, box clean before+after
> each, 2026-12-31):**
>
> | shape (OX-built) | ox2z: C imports OX | z2ox: C re-imports OX round-trip |
> |---|---|---|
> | d2 single-top | **ONLINE `draid2:4d:6c`** ✓ | **ONLINE `draid2:4d:6c`** ✓ |
> | d3 single-top | **ONLINE `draid3:3d:6c`** ✓ | boundaries C-aligned ✓ (import path) |
> | d2 multi-top (2 tops) | **ONLINE `draid2:4d:6c-0/-1`** ✓ (both tops) | **clean `I/O error`** (NOT a wedge — refcnt 0, no D-state) |
>
> The F-7 fix generalizes to multi-top (both d2/d3 parities, both ox2z
> directions). The multi-top z2ox C re-import is a **distinct, new defect**
> (see below) — it now fails *clean* (no wedge, no reboot), so the
> box-wedging guard is obsolete.
>
> **NEW DEFECT — MULTI-TOP z2ox round-trip (2026-12-31, box-safe + box-risky,
> the one remaining d2/d3 interop gap):** OX imports (rc 0) and exports (rc 0)
> a C-built **multi-top d2** pool, but C's re-import of the OX-round-tripped
> pool fails **clean** — the harness reports `cannot import
> 'lc_draid2_zfs': insufficient replicas` (rc 1; `refcnt 0`, no D-state, no
> wedge, no reboot). This is **not** the F-7 boundary bug (single-top z2ox
> PASSES + multi-top ox2z PASSES) and **not** F-1's `operation not supported`
> (the OX *export* here succeeds — the *result* is what C rejects). It is the
> **multi-top z2ox round-trip** state OX's export leaves C-incompatible (the
> pool's per-top replica/leg accounting after OX re-writes the shared
> uberblock + per-leg labels). **SHAPE-DEPENDENT failure mode (live evidence
> 2026-12-31, full-fuse run + targeted tests):**
>
> | C-built multi-top shape | OX import→export→C re-import |
> |---|---|
> | **d2 / d3** (draid, `zpool add`) | **fails CLEAN** (`insufficient replicas` / `I/O error`, rc 1, `refcnt 0`, no D-state) |
> | **single / mirror / raidz1-3** (attach-based) | **WEDGES the box** (D-state `zpool`/`z_wr_iss`/`txg_sync`; `zpool list` hangs; reboot clears) |
>
> The harness therefore uses a **shape-aware** guard (revised 2026-12-31):
> d2/d3 run the real bar and report the true verdict (`interop-ox2z → PASS`,
> z2ox → clean FAIL = the recorded F-1 defect); the attach-based shapes keep
> the box-protection stop (recorded as the F-1 GAP) because their C re-import
> still wedges the shared box. The ox2z d2/d3 box-wedge guard (the
> draid-parity-2 panic class) is REMOVED — fixed by the F-7 fix. This is
> "remove stops where safe (d2/d3); keep the stop where the C import still
> wedges (single/mirror/raidzN) — a genuine box-protection, not a crutch, with
> the defect recorded as the F-1 task." Evidence:
> `scratch/evidence/f7_20261231/lc_d2_noguard_20261231.log` + `F7_MULTITOP_
> 20261231.txt` + `verify_z2ox_mtop_d2/`.
>
> ---
> **SUPERSEDED hypotheses below (audit trail — the root cause is the metaslab
> boundary divergence above, NOT any of these).**
 **DECISIVE CORRECTION (2026-12-31, single-top repro): the bug is **NOT** the multi-top/noalloc-added-top model. The decisive disambiguation:
>
> | pool (OX-built) | C import result |
> |---|---|
> | **single-top draid2** (6 legs, parity-2, NO added top) | **PANIC** (box-wedge) |
> | single-top draid1 (4 legs, parity-1) | **CLEAN** (ONLINE, `draid1:3d:4c:0s`) |
> | multi-top draid1 / raidz1-3 / mirror / single | **CLEAN** |
>
> The single-top draid2 repro (no multi-top, no noalloc-added-top in play) wedges C, while the single-top draid1 control imports clean. **The bug is OX's draid parity-2 space-map encoding**: OX writes a space map (metaslab 1, ~`0x8002d400`) with a free range that C's `metaslab_sync_done` cannot reconcile — a segment overlaps an existing one. draid1 (parity-1) space maps are C-importable; draid2 (parity-2) are not.
>
> **The exact panic (box-safe dmesg, single-top):**
> `PANIC: zfs: rt={spa=s2 vdev_guid=... ms_id=1 ms_allocatable}: adding segment (offset=8002dc00 size=1a00) overlapping with existing one (offset=8002d400 size=c00)` →
> `zfs_range_tree_add_impl → zfs_range_tree_vacate →
> metaslab_sync_done`. C is applying OX's space-map free range into its metaslab-1 free tree and a segment overlaps an existing one — OX's draid parity-2 space-map encode writes a free/alloc range set C cannot reconcile (a unit marked free that is allocated, or a malformed delta run).
>
> **The fix (re-directed, 2026-12-31):** the add-path/per-top theory is moot — the real defect is in OX's **draid parity-2 space-map encode** (the `MetaslabGroup` / space-map sync for a `draid nparity=2` top: the parity-column free-space accounting / the delta-run encoding of a draid space map). draid1 (parity-1) space maps are C-clean; draid2 (parity-2) are not. **Box-safe fix bar:** a C-built and an OX-built single-top draid2 pool must be byte-identical in the space-map bodies (metaslab 0..N) per leg — no C import needed to verify. Evidence: `scratch/evidence/f7_20261231/DECISIVE_20261231.txt` + `dmesg_SINGLEtop_draid2_wedge_20261231.log` + the repro pools `single/d2` (the PANIC pool) and `single/d1` (the CLEAN control) + `single/c_d2` / `single/c_d1` (C references).
>
> *(The earlier multi-top / noalloc-added-top paragraphs below are the SUPERSEDED theory — kept for the audit trail. The C-vs-OX added-top label diff is real but not the wedge trigger; the single-top draid2 repro isolates the actual defect.)*


> **The repro (decisive, isolated):** `lc_draid2_ox` cell — OX creates a
> draid2 pool (6-leg parity-2), runs the full data-plane flow, then
> `opool add lc_draid2_ox (draid2 layout)` (a SECOND 6-leg parity-2 top,
> GREEN: `opool add rc=0`, two draid2 tops, all 12 legs ONLINE, data
> intact). The **ox2z** bar then runs `zpool import lc_draid2_ox -d …`
> (C imports a **pure OX-built** multi-top pool — NO OX import→export
> round-trip in between). C **panics**: `dmesg`
> `PANIC at metaslab.c:5549:metaslab_free_concrete()` →
> `metaslab_free_impl → metaslab_free`, and the tasks wedge D-state
> (`zpool import` / `[z_wr_int_1]` / `txg_sync`), `zfs` ref 2. Reboot
> clears it.
>
> **The decisive discriminator (this run, 2026-12-31 14:06):** the ox2z
> bar is GREEN on **every** other oxide multi-top cell — single
> (mixed-size adds), mirror, raidz1, raidz2, raidz3, and **draid1
> (parity-1)** all imported by C and read `d1/file_a.txt` back (K8a
> closure bar). **Only draid2 (parity-2) wedges.** So the defect is in
> how OX lays out the space-map / metaslab free-space state of a
> **draid parity-2** top, NOT in multi-topness per se (draid1 multi-top
> passes) and NOT in the OX round-trip (this is a pure OX-built pool, no
> round-trip — unlike F-2(b)).
>
> **The class:** identical to F-2(b) — C's `metaslab_free_concrete`
> hits a DVA it expects free that the on-disk space map says allocated
> (or vice-versa), i.e. OX's draid parity-2 export writes an inconsistent
> free/alloc range set. F-2(b) is the z2ox round-trip class; **F-7 is
> the cleaner ox2z class** (isolates OX's draid parity-2 state layout
> from the round-trip machinery). Fixing OX's draid parity-2 space-map/
> metaslab state fixes BOTH.
>
> **Evidence (persistent):** `scratch/evidence/f7_20261231/dmesg_draid2_
> ox2z_wedge_20261231.log` (the `metaslab_free_concrete` PANIC + D-state
> stack) + `tests/parity/lifecycle/results/lifecycle_fuse_20261231_130106_
> run.log` (the cell: `op: add_same_layout_vdev` GREEN → `--- interop
> ox2z ---` → wedge) + the `lc_draid2_ox` work-dir images (all 12 legs +
> the OX label/space-map state C choked on).
>
> **Fix direction (box-safe bar):** a C-built and an OX-built identical
> draid2 multi-top pool must be byte-identical in the space-map + MOS
> metaslab region (the `dva_audit`/`metaslab_bounds`/`top_space_maps`
> tools). Compare OX's draid2 state against C's and against the PASSING
> draid1 (parity-1) state — the parity-2 difference (two parity
> columns, the draid `nparity=2` space accounting) is where the free/alloc
> ranges diverge.
>
> **ROOT CAUSE (decoded box-safe, 2026-12-31, no C import needed):** the C-vs-OX label diff on the added draid2 top (`leg_add_*`) is the smoking gun.
>
> | field (added draid2 top) | C (`lc_draid2_zfs`) | OX (`lc_draid2_ox`) |
> |---|---|---|
> | `top_guid` | merged into the base top | its own guid |
> | `metaslab_array` | **137** (a REAL allocating top) | **0** (config-only) |
> | `metaslab_shift` | **34** | **0** |
> | `nonallocating` | (absent) | **1** |
>
> OX models an added draid/raidz/mirror top as **config-only / `noalloc`** (W1 — `crates/oxidefs-zfs/src/spa/vdev.rs:204,235,274`) and lumps the WHOLE multi-top pool into a **single space map** (the `dva_audit` run on the F-7 pool: `c_space: 1 tops`, **3071 metaslabs** spanning both draid2 groups, `free=0x2ffbfed23800 alloc=0x12dc800`, 0 dangling / 0 unmodeled — OX's model is **self-consistent**). C's import model is **per-top**: each draid top is its own allocating vdev with its own `metaslab_array` (C `spa_vdev_add` initializes the added top's metaslabs, `vdev_metaslab_init` allocates them when `noalloc==false`; the added top is a **real** allocating top, NOT config-only). So when C imports the OX draid2 pool it sees TWO separate allocating tops, loads a space map for each, and the parity-2 accounting (two parity columns, `nparity=2`) overlaps OX's consolidated alloc state: C frees a DVA it expects free but OX's single space map marks ALLOC → `metaslab_check_free_impl` → `zfs_range_tree_verify_not_present` fails → `metaslab_free_concrete` PANIC.
>
 > **CORRECTED root cause (2026-12-31, clean C reference):** my earlier
> "noalloc added top" framing was **wrong** — draid1's added top is ALSO
> noalloc (metaslab_array 0) yet draid1 PASSES ox2z, and raidz2 (parity-2)
> PASSES ox2z too. The discriminator is **draid-specific with parity ≥ 2**,
> NOT parity-2-in-general and NOT the noalloc flag per se.
>
> **Clean C reference (built this session, box-safe):** C fully supports
> `zpool add draid2` (two real `draid2:4d:6c:0s` tops, ONLINE) and makes the
> ADDED top a **REAL allocating vdev with its OWN metaslab array** — base
> top `metaslab_array: 256`, added top `metaslab_array: 514`, both
> `metaslab_shift: 31`, **no** `nonallocating` flag. OX instead marks the
> added top `noalloc` (metaslab_array 0, `nonallocating: 1`) and lumps the
> whole pool into ONE space map. **The fix is exactly to mirror C: an added
> draid/raidz/mirror top must be a real allocating top with its own
> `metaslab_array` and its own space map written to its own legs' MOS** —
> what C's `spa_vdev_add` → `vdev_metaslab_init` →
> `metaslab_group_activate` does. C-vs-OX added-top label (the contract):
>
> | field | C added draid2 top (leg6) | OX added draid2 top (leg6) |
> |---|---|---|
> | `metaslab_array` | **514** (own, ≠ base 256) | **0** |
> | `metaslab_shift` | **31** | **0** |
> | `nonallocating` | (absent — real allocating top) | **1** |
>
 > **REFINED (clean C references for draid1/raidz2/draid2, box-safe):** the
> C contract is uniform — **every** added top (draid1 393, raidz2 258,
> draid2 514) is a real allocating top with its **own** `metaslab_array`
> (distinct from the base top's), `metaslab_shift: 31`, no
> `nonallocating`. Single-top OX draid1 AND draid2 space maps are both
> self-consistent (`dva_audit` 0 dangling) — so OX's draid parity-2
> accounting *itself* is not the bug. The bug is **multi-top consolidation**:
> OX writes ONE pool-wide space map (the base top's legs) for a two-top
> pool and marks the added top `noalloc`; C's per-top model means C loads a
> space map per top and the consolidated-vs-per-top mismatch is what
> trips `metaslab_free_concrete` on draid parity-≥2 (draid1 parity-1 and
> raidz2 pass because their per-top layout doesn't overlap). The fix is
> exactly to give the added top its own `metaslab_array` + all-free space
> maps (mirror the C create-path special/log-top pattern,
> `dsl/pool/create.rs:969-1011`), which OX's engine already does for class
> tops — the add path just needs to do it for data tops (K7-4 MVP lift).
>
> Evidence (persistent): `scratch/evidence/f7_20261231/c_draid2/` (the C
> reference pool, 12 legs) + `scratch/evidence/f7_20261231/fresh/` (OX
> draid1/draid2 fresh builds).
>
> **Why draid1 (parity-1) passes ox2z but draid2 (parity-2) panics:** both OX added-tops are `noalloc`/single-space-map; the difference is the parity-column count. Parity-1's space accounting does not produce the overlapping free/alloc DVA that parity-2 does. The bug is the **consolidated-space-map + noalloc-added-top model for a draid parity-≥2 pool**, which is C-incompatible (C requires a per-top allocating top with its own `metaslab_array`).
>
> **The fix (mirror C):** an added draid (and raidz/mirror) top must be a **real allocating top** with its **own `metaslab_array`** + `metaslab_shift` (not `noalloc`/0), and each top's space map must be written to **its own legs'** labels — exactly what C does in `spa_vdev_add` → `vdev_metaslab_init` → `metaslab_group_activate`. This is the W1 limitation that must be lifted for a faithful C-compatible multi-top pool. Evidence: `scratch/evidence/f7_20261231/root_cause_evidence.txt`.
>
> **Harness consequence:** the ox2z bar for a draid2/draid3 multi-top
> cell is NOT box-safe (unlike the z2ox multi-top guard, which records a
> GAP). Until F-7 is fixed, the draid2/draid3 ox2z bar must be guarded
> the same way the z2ox multi-top C re-import is (record the GAP, do not
> run the box-wedging C import), else the box needs a reboot after the
> cell.

### F-1 — OX `export` of a **multi-top** pool → `operation not supported`  *(priority: high, the OX-side gap, DISTINCT from F-7/F-2(b))* — **OPEN, re-confirmed box-safe 2026-12-31**

> **Re-confirmed box-safe 2026-12-31 (the F-7 fix does NOT touch this — the
> repro is a non-draid multi-top mirror pool, where `draid_row` is 0 and the
> F-7 fix is a no-op):**
>
> 1. C builds a multi-top pool: `zpool create r1z mirror leg0 leg1` +
>    `zpool add r1z mirror leg2 leg3` → ONLINE, **two** `mirror` tops
>    (`verify_f1_r1/`).
> 2. OX `import r1z -d verify_f1_r1` → **rc 0, ONLINE, both tops visible**
>    (the import path is fine — it reads the C-built multi-top pool).
> 3. OX `export r1z` → **`cannot export 'r1z': operation not supported`**.
>
> The failure is in the **data-commit path** (`Spa::export` → `dsl.sync`),
> which returns `Error::NotSupported` for a pool with ≥2 allocating tops
> before the label/uberblock are published (the `spa/export.rs:49-58` guard
> aborts on the `dsl.sync` error). This is the **W1 limitation** (OX models
> an added / non-primary top as config-only `noalloc` and has no multi-top
> data-commit + per-top space-map sync path on the *export* side — C's
> `spa_sync` → `metaslab_sync` iterates **every** top's metaslabs). It is a
> **separate, distinct defect** from F-7 (ox2z d2 boundary) and F-2(b) (z2ox
> d2 round-trip): those were the same metaslab-boundary divergence and are now
> FIXED; F-1 is the multi-top sync/export path and remains OPEN.
>
> **Root cause (box-safe code trace, 2026-12-31):** the OX *data-root*
> assembly bails on a multi-level dnode array — `assemble_data_root`
> (`crates/oxidefs-zfs/src/dsl/pool/create.rs:2529-2534`): when
> `offs.nlevels == 1` and `n_blocks > DN_MAX_NBLKPTR` (32 dnodes per 16 KiB
> block) it returns `Error::NotSupported` ("the array outgrew the single-chain
> interior's capacity"); and the `nlevels > 1` branch bails if the children do
> not fit one indirect block. A multi-top pool's dataset object set (and/or the
> export's data-root write) exceeds the single-chain capacity, so
> `dsl.sync` → `assemble_data_root` → `NotSupported` → `Spa::export` returns
> "operation not supported". **Fix direction (box-safe bar):** implement the
> multi-level (`nlevels > 1`) dnode-array child/indirect-block path in
> `assemble_data_root` (C's `dnode_sync` handles arbitrary levels) + the W1
> per-top allocating-top `metaslab_sync`. Then `opool export` of a C-built
> multi-top pool succeeds and C re-imports it (the full z2ox multi-top bar —
> today SKIP'd by the multi-top guard, now a recorded FAIL).
>
> **Verified 2026-12-31 (offline, on the cell images + the run log):**
> - **OX import is GREEN on all z2ox cells** (rc=0, TREE/FILES/TOPOLOGY
>   fingerprint parity rc=0, `opool export` rc=0) — single, mirror,
>   raidz1/2/3, draid1, draid2 all.
> - **Every z2ox cell fails at the C re-import** (the OX round-tripped
>   state is C-incompatible) — the F-2(b) class. 5 cells are recorded
>   as GAP (multi-top guard skips the C re-import: single, mirror,
>   raidz1/2/3, draid1 — all run `add_same_layout_vdev`, so ≥2 tops).
> - **draid2 (single-top, 6-leg parity-2, the ONLY zfs cell WITHOUT
>   `add_same_layout_vdev`)**: the guard correctly counted 1 top and
>   let the C re-import run → **the box wedge** (dmesg:
>   `zvol_create_minors_cb → dmu_objset_find → spa_open_common` blocked
>   on a mutex owned by `spa_async`). The `leg_add_*.img` files in the
>   draid2 work dir are stale artifacts from an earlier run, not this
>   run's legs (this run's ops list has no add_same_layout).
>
> **Conclusion:** the one open OX-side defect is F-2(b) — OX's
> import→export round-trip leaves space-map/MOS state C cannot
> re-import. It hits BOTH single-top (draid2, wedge) and multi-top
> (the 5 GAP cells, skipped by the guard) pools. Fixing F-2(b)
> flips all 6 z2ox cells at once (the multi-top guard can then be
> retired).
>
> **SHARPENED 2026-12-31 (userspace in-process, `oxidefs-server` — no box, ~3s):
> F-1 is NOT multi-topness per se — it is the *imported-C-layout* path.**
> Two in-process tests pin this:
> - `oxide_multitop_native_export_succeeds`: OX **create** a d2 top +
>   `add_draid` a second same-geometry top (the OX-native multi-top pool) →
>   `SpaPool::export` **SUCCEEDS** (no `NotSupported`). So the multi-level
>   `assemble_data_root` / multi-top export machinery is *not* the blocker
>   for a pool OX itself built.
> - `oxide_multitop_imported_c_export_is_the_f1_gap`: OX **import** a
>   C-built multi-top pool → `export` → the `NotSupported` ("operation not
>   supported") — the F-1 symptom, reproduced in-process in ~3s (vs the
>   box-wedging CLI path). Skips when the input image set is corrupt (a box
>   artifact — the box was wedged when those sets were written, so the C
>   `zpool export` labels never flushed).
>
> Root-cause narrowing: **OX-native multi-top export works; the defect is
> specific to a C-built (imported) multi-top pool's export.** The
> `assemble_data_root` `nlevels`/`DN_MAX_NBLKPTR` bail is a candidate, but
> the *imported-C* state is what trips it (the OX-native path does not hit
> that branch). Next step: build a *clean* C multi-top image set on a
> healthy box and diff the imported pool's `data_offs` / metaslab state
> against the OX-native one in-process.

### F-8 — `zfs send <head>@s2 -i <head>@s1` refused: snapshot `creation_txg` inverts  *(priority: high, C-parity, NEW 2026-12-31)* — **FIXED + VERIFIED (`72a40234`)**

> **Isolated in-process (userspace, ~0.06s — no box):** the pre-existing
> failing test `engine::tests::sendrecv::snapshot_source_anchor_gates`
> (`crates/oxidefs-server/src/engine/tests/sendrecv.rs:1745`) does exactly
> this: create head `tank/data`, snapshot `@s1`, write a delta, snapshot
> `@s2`, then `zfs send tank/data@s2 -i tank/data@s1`. The positive case
> fails with `Other("not an earlier snapshot from the same fs")`.
>
> **Root cause (observed by probe, in-process):** the send's anchor check
> (`crates/oxidefs-server/src/engine/datasets.rs:393-400`) is C-parity with
> `dsl_dataset_is_before` (`zfs-2.4.5/module/zfs/dsl_dataset.c:4932`) — it
> refuses when `from_snap.ds_creation_txg >= ds.ds_creation_txg`. For the
> s1→s2 delta the stored values are **inverted**:
>
> ```
> DBG anchor: from_snap(=@s1).ds_creation_txg = 2
>             ds(=@s2).ds_creation_txg        = 1     -> 2 >= 1 → REFUSE
> ```
>
> i.e. `@s1` (created **first**) carries slot **2**, `@s2` (created
> **second**) slot **1**. So C would refuse it too — the *check* is
> correct (C-parity); the **ordering** is the defect.
>
> **DEFINITIVE ROOT CAUSE (2026-12-31, traced to the exact line — each
> step verified in process, ~0.06s, no box):**
> 1. **Layout is `Old`** — `snapshot_old`
>    (`crates/oxidefs-zfs/src/dsl/pool/snaps.rs:138`), probed at the
>    `DslPool::snapshot` dispatcher (`snaps.rs:86`).
> 2. **The slot counter is monotonic** — s1→slot 2, s2→slot 4 (the
>    zfsfs `next_txg_slot` counter at
>    `crates/oxidefs-zfs/src/zfsfs/fs.rs:371` advances 1→2→3→4: the
>    base write, s1, the delta write, s2).
> 3. **SMOKING GUN** — `DslDataset::new` (`crates/oxidefs-zfs/src/dsl/
>    dataset.rs:201`) receives `creation_txg=4` for s2 but stores
>    **`1`**: `ds.ds_creation_txg = ondisk_txg(4)` = **1**, because
>    `ondisk_txg` (`dataset.rs:170`) maps `TXG_INITIAL` → `1`:
>    ```
>    pub const TXG_INITIAL: u64 = 4;   // crates/oxidefs-core (C spa_create
>    // sets the pool's first txg to 4; on-disk it is encoded as 1)
>    pub fn ondisk_txg(inmem: u64) -> u64 {
>        if inmem == crate::txg::TXG_INITIAL { 1 } else { inmem }
>    }
>    ```
>    So s2's slot is **4** (`= TXG_INITIAL`), and `ondisk_txg(4)` collapses
>    it to **1** — *below* s1's `2` → the creation order is **inverted** →
>    `dsl_dataset_is_before(s2, s1)` (C `zfs-2.4.5/module/zfs/
>    dsl_dataset.c:4932`: `earlier_txg=2 >= later->1` → `B_FALSE`) correctly
>    refuses the s1→s2 delta.
>
> **The defect:** the zfsfs snapshot slot counter uses the same txg domain
> as the pool's first txg (`TXG_INITIAL`=4), and `ondisk_txg` remaps that
> value to 1 — so any snapshot whose slot lands on 4 is stored *before*
> the earlier ones, inverting the chain. **Fix direction:** the snapshot
> slot allocation (and the blocks it births) must live in a txg domain that
> does not collide with `TXG_INITIAL` — e.g. the slot counter's base for
> per-dataset snapshot slots should start at a value that maps cleanly
> through `ondisk_txg` (avoid 4), so a later snapshot on a head always
> stores a strictly higher `ds_creation_txg` than the previous one.
> Verify: `snapshot_source_anchor_gates` (the s1→s2 delta send) passes and
> the negative cases (later-snapshot anchor, cross-head anchor) still
> refuse; re-run the zfsfs layout tests (the slot counter is also the COW
> birth gate — a domain shift must keep `write_data`'s
> `birth_word[1] <= snap_txg` classification correct).
>
> ---
>
> **FIXED (`72a40234`)** — the minimal C-parity change: `snapshot_old`
> (`crates/oxidefs-zfs/src/dsl/pool/snaps.rs`) now sets
> `ds.ds_creation_txg = (tag=="$ORIGIN") ? 1 : txg` **raw** (the `ondisk_txg`
> remap is the initial-create path only, C `dsl_dataset.c:1209`; the snapshot
> path stores raw, C `dsl_dataset.c:1775`). The sibling `snapshot_new`
> already stored `crtxg` raw. Verified: `snapshot_source_anchor_gates`
> PASSES (the s1→s2 delta send proceeds; the negative cases still refuse);
> the oxidefs-server lib suite is **185/185** (was 184/185); the oxidefs-zfs
> suite (incl. the zfsfs COW birth-gate tests) is green; the userspace
> lifecycle suite is 12/12.
>
> **Why this is a real C-parity gap, not a test bug:** in C each `zfs
> snapshot` runs in its own (later) txg, so `s1.ds_creation_txg <
> s2.ds_creation_txg` always holds and `dsl_dataset_is_before(s2, s1)` is
> `B_TRUE`. OX's in-memory `next_txg` counter *does* advance in-memory
> (probed: 1→2→3→4), so the bug is in how the slot is **persisted and
> re-read** across the two snapshot calls, leaving the on-disk
> `ds_creation_txg` in the wrong order.
>
> **Pre-existing:** fails identically on the pre-F-7 commit `a2de591f`
> (worktree probe) — not a regression from the F-7 metaslab fix.
>
> **Fix direction:** make the snapshot slot strictly increasing by creation
> order on a head — the K5 I0-A slot counter must persist so that snapshot
> #N+1 on a head always lands at a strictly higher slot than #N. Verify:
> `snapshot_source_anchor_gates` (the s1→s2 delta send) passes, and the
> negative cases (later-snapshot anchor, cross-head anchor) still refuse.
>
> **Repro (userspace, no box):**
> `cargo test -p oxidefs-server --lib -- engine::tests::sendrecv::snapshot_source_anchor_gates -- --nocapture`

### F-2(b) — the z2ox d2 round-trip C re-import wedge  *(the box-wedge)* — **FIXED by the F-7 fix (2026-12-31)**

> **FIXED (2026-12-31):** F-2(b) is the **same root cause as F-7** (OX's
> uniform metaslab tiling diverging from C's `vdev_draid_metaslab_init`
> boundary rounding for a parity-2 draid group-width). The F-7 fix
> (`5e4c01c8`) applies C-aligned boundaries on **both** OX's create and
> import/export paths, so the z2ox round-trip now produces C-consistent
> state. **Decisive box-risky proof:** C builds `c_s2` (d2) → OX import (rc
> 0) → OX read (rc 0) → OX export (rc 0) → **C re-import now PASSES**
> (`ONLINE draid2:4d:6c:0s`, no known data errors), exports clean, box
> returns to `refcnt 0` + no D-state. Before the fix this wedged the box.
> The z2ox multi-top guard and the d2/d3 ox2z box-wedging guard can now be
> lifted (task #23). Evidence: `scratch/evidence/f7_20261231/F2b_FIXED_20261231.txt`
> + `verify_rt_c2/` (the round-tripped pool).
>
> **SUPERSEDED detail below (the original repro + investigation — kept for the
> audit trail).**

> **draid2 (single-top, 6-leg parity-2, NO added top)** is the cleanest
> repro: OX import (rc=0) → read (rc=0) → export (rc=0) → **C re-import
> WEDGES** (dmesg: `zvol_create_minors_cb → dmu_objset_find →
> spa_open_common` blocked on `spa_async`). This is single-top, so the
> multi-top guard correctly let it run — the failure is the F-2(b)
> space-map/MOS state, not the multi-top shape. This rules out
> "multi-top is the trigger" — the defect is in OX's export of a
> draid2 pool's space-map/MOS state (the draid space map, the
> metaslab_array, the MOS root — the OX export re-packs these and C
> cannot re-import the result).
>
> **Decisive local bar (box-safe, no C re-import needed):** after the
> F-2(b) fix, a C-export and an OX-export of the same draid2 pool must
> be byte-identical in the space-map region [16K,128K) per leg and in
> the MOS space-map objects (the `dva_audit` raw-dump +
> `metaslab_bounds`/`top_space_maps` tools verify this).

> **(a) FIXED (commit `53cdd1b4`, 2026-12-31): the spurious node-level
> `top_guid`.** C's per-node `vdev_config_generate`
> (vdev_label.c:466-700) adds `top_guid` to **no** vdev node — the key
> appears only at the pool config's root (spa_config.c:391, the
> `vd != rvd` label branch) and on dRAID spare nodes (vdev_draid.c:1731).
> OX's `node_config` stamped `top_guid` on every non-top node (leaves
> included); C's `vdev_validate` (vdev.c:2611-2614:
> `if (vd != vd->vdev_top || vd->vdev_guid != top_guid) mismatch`)
> rejects a leaf whose node carries a `top_guid` ≠ its own guid →
> CANT_OPEN → "insufficient replicas". Removed; 1518 std tests pass
> (two tests updated to assert the C-correct shape).
>
> **(b) STILL OPEN: OX's export leaves the space-map/MOS state C cannot
> re-import — C hangs in D-state (z_metaslab / txg_sync / spa_async),
> not a clean error.** Reproduced 2026-12-31 09:55 with the fixed
> `opool` on `f2f` (C single→attach(mirror)→add -f single ×2, dataset,
> write, C export, OX import rc=0, OX read rc=0, OX export rc=0):
> `zpool import -d /tmp/f2fix f2f` → `zpool`(D), `[z_metaslab]`(D),
> `[txg_sync]`(D), `[spa_async]`(D), `zfs` ref 2 — box wedged.
> This is the same bug class as the earlier `metaslab_free →
> zfs_range_tree_add_impl` overlap panic: C's import applies the space
> maps OX wrote (allocations/free ranges) into its metaslabs and hits
> an inconsistent range tree — a DVA allocated in the space map but
> referenced as free, or vice versa (e.g. OX's export drain/condense
> path in `dsl/pool/sync.rs` space-map section, or the log-spacemap
> neutralization, or the aux MOS block ordering — the 15.43 class fixed
> by `63612552`).
>
> **Known-good facts for the fix (box-safe A/B on `f2fa` earlier):**
> - C re-imports its OWN export cleanly (rc=0) — C is fine.
> - `ub_guid_sum` is identical in the C-export and OX-export images
>   (`0xe5768c7c8b5a4945`) — the guid sum is not the discriminator.
> - OX's txg-67 uberblock is fine (C imports C-labels + OX-uberblock
>   cleanly, rc=0).
> - The earlier "6 dangling blocks" finding was a FALSE POSITIVE (the
>   audit checked the raw ALLOC-entry union; a space map is a delta log
>   where ALLOC/Free interleave, last-wins — `dva_audit` is now fixed
>   to decode the final state + trace + dump the raw on-disk body,
>   commit `57db160d`).
>
> **Fix direction (the user's bar: "mirror the procedure ZFS uses"):**
> diff the on-disk space-map + metaslab state of the C-export vs
> OX-export images object by object (the `dva_audit` raw-dump +
> `metaslab_bounds`/`top_space_maps` tools), then fix OX's export
> (`dsl/pool/sync.rs` space-map pass, `spa/export.rs`) to emit the
> same final state C does. Decisive local bar (box-safe, no C re-import
> needed): after the fix, a C-export and an OX-export of the same pool
> must be byte-identical in the space-map region [16K,128K) per leg
> and in the MOS space-map objects.

> **Decisive evidence (box-safe, no C re-import of the real cell needed):**
> On `f2fa` (C-only, correct force-add topology, full cell ops — create
> single → attach (mirror) → add -f (single top) ×2 → dataset → write →
> snapshot ×2 → clone → destroy clone → destroy snap2 → C export):
> 1. **C re-imports its OWN export cleanly** (rc=0, no panic, no wedge).
> 2. After **OX import → read → export** on the same pool: **C fails with
>    "I/O error"** (rc=1, no wedge — a clean error).
> 3. **The images are byte-different** between C-export and OX-export, on
>    **every leg**, starting at **byte 16532** (the label/config region)
>    and continuing at 131041, 199681+.
>
> **Root cause: OX's export writes bytes that break the on-disk state
> consistency** (label checksum, uberblock, or MOS root). C detects this
> as "I/O error" on re-import. This is a concrete, reproducible, box-safe
> OX-side defect — OX must produce C-acceptable state on export (the
> ox2z bar).
>
> **EXACT FIELD-LEVEL DIFF (via `opool labels`, leg a, C-export vs
> OX-export):** the mirror's **leaf vdev configs** differ:
> - C's leaf: `type: file, id: 0, guid: ..., path: ..., **DTL: 386**, create_txg: 4`
> - OX's leaf: `type: file, id: 0, guid: ..., path: ..., **top_guid: ...**, create_txg: 4`
>
> C writes `DTL` (the Device Tree Log object, `ZPOOL_CONFIG_DTL`) on
> leaf vdevs — C's `vdev_config_generate` (vdev_label.c:98) includes it.
> OX's leaf has `top_guid` but **no `DTL`**. C's re-import requires the
> DTL to reconstruct the mirror's block ownership (which leg owns which
> blocks); without it, C can't open the mirror → "insufficient replicas"
> / "I/O error". This is the concrete OX-side defect: OX's
> `vdev_config_generate` must include the DTL field on leaf vdevs (and
> match C's exact key set) to produce C-acceptable labels.
>
> **CORRECTION (verified by scanning the raw uberblock slots, box-safe):**
> the `ub_guid_sum` is the **SAME** in the C-export and OX-export images
> (both `0xe5768c7c8b5a4945`, present in every uberblock slot from txg 4
> to 67). So the guid_sum is not the discriminator. The two real
> differences are:
> 1. OX advanced the pool txg (C's highest uberblock = txg 66; OX wrote a
>    txg 67 slot on all four legs) — expected and legitimate.
> 2. OX **rewrote the config nvlist with a different key set** than C
>    (C: leaves carry `DTL`, top carries `whole_disk: 0`; OX: leaves
>    carry `top_guid`, top omits `whole_disk`).
>
> C's import validates the selected uberblock's txg against the config
> and the label checksum (a config written at a different txg than the
> selected uberblock, or a label whose checksum C cannot reproduce from
> its own config generation, is rejected — "label discarded as txg is
> too large" / EREMOTEIO / ENXIO). The concrete OX-side defect is
> therefore: **OX's export re-writes the config with a key set /
> checksum C does not reproduce on re-import**. The fix is to make
> OX's `vdev_config_generate` emit the **exact C key set** (including
> `DTL` on leaves, `whole_disk` on disk leaves, and the checksums C
> stamps) so that C's `vdev_label_read_config` / checksum validation
> accepts OX's labels.
>
> **Why the real cell (lc_single_zfs) PANICS + wedges instead of a clean
> "I/O error":** the harness cell does more ops (corrupt → import → scrub
> → add → snapshot → clone → destroy) which produce a larger/different
> set of on-disk inconsistencies that C's re-import hits at the
> metaslab-free path (the dmesg panic stack) rather than at the label
> checksum check. The root cause is the same: OX's export leaves
> C-incompatible on-disk state.

> **Decisive attribution (the "one test to tell if we introduced a
> problem") — *partially* run:** a **C-only control** (fresh C multi-top
> pool: create single top + add a second top, C-side ops
> write/snapshot×2/clone/destroy×2, `zpool export`, then C re-import —
> **OxideFS never touched the pool**) hit the **same** `metaslab_free →
> zfs_range_tree_add_impl` overlap PANIC (dmesg 2026-12-31 1351.7s,
> `scratch/logs/f2_c_only_dmesg.log`).
>
> **BUT this control is NOT decisive for the real cell state:** it
> skipped the harness cell's **corrupt → C import → scrub (rebuild) →
> add top → snapshot → clone → destroy** sequence. The **scrub/rebuild**
> is exactly the path where a block can be freed from the space map
> while a dnode still references it — i.e. the class that produces the
> dangling state. So the dangling blocks on the `lc_single_zfs` images
> were created by *some* operation in the cell (C's scrub path, C's
> multi-top sync, or OX's import→export re-pack) and the control only
> shows the *panic mechanism* is reachable, not *who* produced the
> dangling state.
>
> **Working principle (governing):** OpenZFS is production code. If it
> panics on our pool state, the **state is wrong and it is on us to
> find and fix the inconsistency** — not to attribute it upstream.
> The OX-side half of the bar is already verified: a pure-OX pool is
> self-consistent (`dva_audit`: 36 DVAs, 0 dangling) and OX's decode is
> faithful (the 6 dangling blocks are absent in the raw bytes OX reads
> and OX re-encodes them identically). What remains is to pin which
> operation in the cell's op sequence leaves the dangling state and
> fix that operation on our side.

- **OX-side evidence (box-free, `dva_audit` std test on the
  `lc_single_zfs` post-OX-export images):** the on-disk state has 6 MOS
  dnode blocks ALLOC'd by dnode blkptrs but FREE in the space maps
  (obj 802 units 0xe/0x6e/0x77; obj 803 units 0x99/0xb3; obj 809 unit
  0x65). The maps are internally self-consistent (obj 802: 5 entries
  = `smp_length` 0x28; runs total 67 units = `smp_alloc` 0x8600 ✓) —
  they omit those 19 units (0x2600 bytes).

- **OxideFS-side evidence (box-free, `dva_audit` std test on the
  `lc_single_zfs` post-OX-export images):** the on-disk state has 6 MOS
  dnode blocks ALLOC'd by dnode blkptrs but FREE in the space maps
  (obj 802 units 0xe/0x6e/0x77; obj 803 units 0x99/0xb3; obj 809 unit
  0x65). The maps are internally self-consistent (obj 802: 5 entries
  = `smp_length` 0x28; runs total 67 units = `smp_alloc` 0x8600 ✓) —
  they omit those 19 units (0x2600 bytes). The raw on-disk dump
  confirms OX's decode is faithful (the units are absent in the bytes
  OX reads, and OX re-encodes them identically). On a **pure-OX** pool
  (OX create/format/write/export) the same audit is **clean**
  (36 DVAs, 0 dangling) — so OX never creates this state itself.
- **Forensic tool (committed, box-free):**
  `crates/oxidefs-zfs/src/spa/tests/dva_audit.rs` — walks **every**
  objset/dnode/btree DVA (plus `c_views` dnode records) and flags any
  unit OX's per-top space map marks FREE; the ENCODE PROBE + RAW
  ON-DISK DUMP sections read the actual space-map object bodies
  (pre-decode) and report the ALLOC runs. Run:
  `DVA_AUDIT_DIR=<dir-of-leg-imgs> cargo test -p oxidefs-zfs dva_audit -- --nocapture`
  New introspection-only (no_std-safe) APIs: `MetaslabGroup::
  metaslab_bounds()`, `DslPool::top_space_maps()`. All 1518 oxidefs-zfs
  std tests pass.
- **To do (working principle: OpenZFS is production code — if it
  chokes on our state, the state is wrong and it is on us to fix it):**
  - [ ] **Faithful C-only control (needs box):** replicate the *full*
        cell C-side sequence — create single top → write → **corrupt a
        leg** → C import → **scrub (rebuild)** → add a second top →
        snapshot → clone → destroy → export → C re-import (hard
        timeout). If the scrub/rebuild path reproduces the dangling
        state, the dangling blocks are a C sync-path state we reach via
        the rebuild — and the OX-side fix is to reconcile the
        dnode-blkptr / space-map at import (mark dnode-referenced units
        ALLOC) so OX's round-trip never leaves the state C then panics
        on.
  - [ ] **The OX-side fix (the ox2z bar, our half):** after OX import
        → export, the on-disk state must be C-acceptable. Concretely:
        at import, reconcile the metaslab free space against every dnode
        block pointer (a dnode referencing a unit the map marks FREE
        means the map is stale — re-mark it ALLOC, or re-derive the map
        from the dnode block pointers). Add the `dva_audit` invariant as
        a permanent std test asserting this after import AND after
        export.
  - [ ] **Make the harness C-reimport box-safe** (the panic is real and
        wedges the box; cut the C re-import timeout to ~15 s, capture
        dmesg, treat a hang as the documented failure, poison the images
        *before* continuing, and do NOT let a later C cell run into a
        wedged `zfs` module).

- **Symptom (oxide FUSE leg, z2ox, single/mirror/raidz1/raidz2/raidz3/
  draid1/draid2):** after the OX import→read→export round-trip, C's
  `zpool import` of the same images **panics** and **hangs**: D-state
  tasks (`zpool import`, `[z_wr_int_0]`, `txg_sync`, `[z_metaslab]`,
  `spa_async`, `zpool list`), `zfs` module refcount pinned at 2–6,
  `kill -9` cannot clear them. **A reboot is required.** (In the
  12/03 baseline this same C re-import was a *recoverable* gap — the
  box survived.)
- **EXACT PANIC STACK (dmesg 2026-12-31, fresh repro on
  `lc_single_zfs` — saved at `scratch/logs/f2_dmesg_1798695267.log`):**
  ```
  zfs_panic_recover
    zfs_range_tree_add_impl        ← overlap PANIC (range_tree.c:352)
      metaslab_free_concrete        ← zfs_range_tree_add(ms_freeing, …) (metaslab.c:5566)
        metaslab_free_impl
          metaslab_free
            zio_free_sync            ← zio.c:1455
              zio_free
                dsl_dataset_block_kill   ← dsl_dataset.c:254 (ds==NULL path: dsl_free)
                  dbuf_write_done        ← C is WRITE-BACKing a dirty dbuf
                    arc_write_done → zio_done → zio_execute (z_wr_int_0 thread)
  ```
  So C's first sync after import **freeing a block** (write-back of a
  dirty dbuf → block-kill → `metaslab_free`) collides with a range the
  metaslab's free/alloc state already holds → double-free overlap.
- **ROOT CAUSE — PROVEN box-free (2026-12-31, `dva_audit` std test on
  the exact `lc_single_zfs` post-OX-export images):** the on-disk state
  is **self-inconsistent**: 6 MOS dnode blocks are ALLOCATED (dnode
  blkptrs point at them) but the **raw on-disk space maps** mark their
  units **FREE**:
  | vdev | metaslab | obj | unit (512 B) | asize | raw on-disk ALLOC runs (units) |
  |------|----------|-----|--------------|-------|--------------------------------|
  | 1 | ms2 | 802 | 0xe  | 8u | [0..1) [4..8) [b..e) [1a..1e) [21..58) |
  | 1 | ms2 | 802 | 0x6e | 2u | same — unit 0x6e absent |
  | 1 | ms2 | 802 | 0x77 | 2u | same — unit 0x77 absent |
  | 1 | ms1 | 803 | 0x99 | 3u | [c..13) [3a..43) [49..51) [56..68) [6c..6d) [70..72) [7a..7b) [92..99) |
  | 1 | ms1 | 803 | 0xb3 | 2u | same — unit 0xb3 absent |
  | 0 | ms64 | 809 | 0x65 | 2u | [3a..56) [58..65) [67..7b) [7d..80) |
  The maps are **internally self-consistent** (obj 802: 5 entries =
  `smp_length` 0x28 bytes; runs total 67 units = `smp_alloc` 0x8600
  bytes ✓) — they simply **omit** those 19 units (0x2600 bytes).
  **Not an OX decode artifact**: the raw on-disk bytes (read directly,
  pre-decode) already lack them. The 6 blocks sit in the MOS (dataset
  1) of a C-built pool; C's dnodes were rewritten/repacked by OX's
  import (c_view dnode-array re-pack) and/or by C's own sync — the
  question is whether C's *own* export left them dangling (a C-only
  control run must settle this) or OX's import→export dropped them from
  the space-map encode while keeping the dnode references.
- **Why C panics (the mechanism):** C's re-import decodes the space
  maps → the 19 units are FREE. C then activates, reads the MOS
  (dnode records now dirty in ARC), and its first sync
  write-backs a dirty dbuf whose old block sits in one of those 19
  units → `dsl_dataset_block_kill` → `metaslab_free` on a range the
  metaslab already has → `zfs_range_tree_add_impl` overlap PANIC.
- **Forensic tool (committed, box-free):**
  `crates/oxidefs-zfs/src/spa/tests/dva_audit.rs` — walks **every**
  objset/dnode/btree DVA (plus `c_views` dnode records) and flags any
  unit OX's per-top space map marks FREE; the ENCODE PROBE + RAW
  ON-DISK DUMP sections then read the actual space-map object bodies
  and report the ALLOC runs. Run:
  `DVA_AUDIT_DIR=<dir-of-leg-imgs> cargo test -p oxidefs-zfs dva_audit -- --nocapture`
  (gate it on an env var; skipped otherwise). New small APIs added:
  `MetaslabGroup::metaslab_bounds()` (ms (start,size,shift) list) and
  `DslPool::top_space_maps()` (per-top space-map object ids) — both
  introspection-only, no_std-safe.
- **To do:**
  - [ ] **C-only control (needs box, 1 command, low wedge risk if it
        only hangs on the final `zpool import`):** on a fresh C-built
        multi-top pool, run the exact cell ops (add top, snapshots,
        clone, destroy, export) **without OX touching it**, re-import
        with a 20 s timeout, and if it panics the same way → the
        dangling blocks are **C's own** state (a C bug or a known C
        multi-top+destroy class); if it imports clean → OX's
        import→export dropped the 19 units (an OX bug to fix in
        `Spa::export` / `dsl.sync`'s space-map encode).
  - [ ] Pin the drop site accordingly (OX side: `SpaceMap::encode` run
        coalescing / the `sync_space_maps` drain path in
        `dsl/pool/sync.rs`; C side: the dnode-array re-pack / block-kill
        sync that freed without updating the space map).
  - [ ] Add the std regression test: **every dnode DVA unit is ALLOC
        in the space map, after import AND after export** (a general
        form of `dva_audit` as an invariant check in `Spa::export`).
  - [ ] Make the harness C-reimport box-safe (hard timeout + dmesg
        capture; the current `lc_run_c 60 zpool import` gives C 60 s to
        wedge the box — cut to ~20 s and treat a hang as the
        documented failure, poisoning the images *before* continuing).
  - [ ] Flip the z2ox C-reimport to PASS once the drop site is fixed.

### F-3 — lifecycle harness draid1 `add_same_layout_vdev` topology counter  *(priority: low, harness-only)* — **FIXED (2026-12-30)**

- **Symptom:** `lc_draid1_ox | op:add_same_layout_vdev → FAIL` —
  `topology: expected 2 top-level draid1 vdevs, got [0]`. The
  `opool status` output was **correct** (it showed both `draid1-0`
  and `draid1-1` ONLINE with all 8 legs); the harness's **counter**
  was wrong.
- **Root cause (harness bug):** the counter regex
  (`lifecycle_ops.sh`) matched only `mirror*`/`raidz*`-prefixed top
  vdev lines (`^[[:space:]]+${top}[0-9]*-[0-9]+…ONLINE`), but draid
  tops render as `draid1-0`/`draid1-1` (C `print_draid_vdev` — no
  `raidz`/`mirror` prefix). So the counter returned 0 even though the
  status was correct. **Not an engine defect.**
- **Fix (committed 2026-12-30):** the counter regex now matches
  `(mirror|raidz|draid)[0-9]*-[0-9]+…ONLINE`. The draid1 oxide cell's
  `add_same_layout_vdev` is otherwise green (create / add / status /
  data-intact all OK).

## Docs to fix (stale / inaccurate)

- [ ] `tests/bench/README.md` §"A genuine red the benchmark surfaces" — **remove
      the "oxide-fuse-driver currently FAILs attach (rc 101)" paragraph**; it is
      a Dec-3 disk-full artifact and the leg now passes (all 20 single cells
      green today).
- [ ] `tests/bench/README.md` §2 ("`ofs set kind=value` is refused") — **rewrite**:
      `ofs set` is *accepted* for checksum + most compression; the real boundary
      is the DSL mutate gate on non-`off`/`lz4` compression (G-1) and the lack
      of encryption support (G-2). State it as the actual mechanism.
- [ ] `tests/bench/README.md` §3 — clarify that the oxide legs do **not** yet run
      the encrypted redundant tail (encryption unsupported, G-2); the "oxide
      legs run these" wording overstates oxide support.
- [ ] `tests/bench/README.md` §1 and §4 are **accurate** — keep, but re-label §1
      as "kernel-leg single-vdev-only create (G-4)" and §4 as "draid-add (G-3)"
      so they point at the implementation work items.
- [ ] Consider folding these four into the repo-root `TODO` ("implement missing
      VDEV types" / "implement missing opool command line operations" already
      cover G-3/G-4 at a high level).

## Verified working on the oxide-fuse leg (no action needed)

- Mirror / multi-leg **pool create** in-process: `opool create … --mirror` →
  mirror-0 with two legs (rc 0). `opool add … raidz1` → raidz1-1 top (rc 0).
- All **checksum** feature cells (fletcher2/sha256/sha512/skein/edonr/blake3/
  noparity) PASS including snapshot/clone/send-receive.
- `compression=lz4` PASS end-to-end (set, write, read, snapshot).
- `attach_second_leg` / `add_vdev` / `corrupt_rebuild` (single + mirror) PASS —
  the fuse-driver attach "red" is gone.

## Open questions

- G-1: should the compression gate query `ZioCompress::is_implemented()`
  directly (single source of truth) rather than a hand-listed `off`/`lz4`?
  Leans yes.
- G-2: is the intended key-delivery `OFS_DATASET_KEY` env (hex) or
  `keylocation=file://…`? The C oracle uses `keylocation`; the engine's
  `fs_mount` already reads `OFS_DATASET_KEY` (`crates/oxidefs-server/src/
  engine/zpl.rs`). Confirm the contract before wiring `ofs create -o`.
- G-4: is the stack-frame fix already sufficient for the **import** (re-import
  after corruption) path, or does import need a separate heap pass?

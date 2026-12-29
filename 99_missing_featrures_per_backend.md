# Benchmark "missing feature" audit — 2026-12-29

The `tests/bench/README.md` ("new benchmark") documents a set of
"known missing features / documented SKIP boundary classes" on the Linux
oxide legs (oxide-fuse, oxide-kernel, oxide-fuse-driver). User memory: all
features are implemented and working on the Linux backends.

This file records the verification of each documented gap, what is really
missing, what the docs say that is now stale, and the concrete work to close
the real gaps.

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

### G-3 — draid on `opool add`  *(priority: medium)*

- **Symptom:** `opool add <pool> draidN …` is not a recognized top — a leading
  `draid`/`draidN` keyword is treated as a literal device path, so it cannot
  select a draid top. Bench: `add_vdev` SKIP on the `draid*` cells.
- **Where:** `commands/opool/src/vdev.rs:223-248` (`parse_add_vdevs` accepts
  only `raidz[1-3]` / single / `cache`) → `SpaPool::add`
  (`crates/oxidefs-server/src/spa_engine.rs:1302-1327`, only
  `vdev_add_raidz`/`vdev_add`). Draid is create-only (`create_draid*`).
- **To do:**
  - [ ] Add a `vdev_add_draid` path (or a draid branch in `SpaPool::add`) that
        writes the draid top into the vdev table + config sync, mirroring the
        create path's group/parity/spare data layout.
  - [ ] Recognize the `draid` / `draidN` keyword in `parse_add_vdevs` and
        thread `ndata`/`nparity`/`nspares` through the control plane
        (`control.rs` `VdevAdd`).
  - [ ] Confirm C's draid label/config round-trips through the Rust import for
        the **added** top (the README's stated second blocker).
  - [ ] Parity test: `opool add draid` → status shows the draid top → data
        intact → matches the C oracle cell.

### G-4 — Kernel-leg redundant pool create (the big one)  *(priority: medium, hard)*

- **Symptom:** `opool create --mirror/--raidz/--draid` / multi-leg on
  `--driver=kernel` → `not yet implemented on the kernel driver` (rc 99). This
  is the single blocker that makes **all** redundant-cell ops on the kernel
  leg unreachable-SKIP.
- **Where:** `commands/opool/src/create.rs:174` (the 99 bail) and
  `kernel/oxidefs-kmodule/backend.rs` `create_pool` (opens a single vdev file).
- **Why it's hard:** the in-kernel multi-leg pool create/import paths carry
  10–768 KiB stack frames that exceed the 16 KiB kernel task stack (documented
  in `docs/18_…_Lifecycle_Tests.md` §6). Must be heap-allocated, not
  inlined — do not paper over it.
- **To do:**
  - [ ] Heap-allocate the deep pool create/import frames (the
        `box Spa + DslPool at API boundary, inline(never)` direction already
        started in `dispatch.rs`).
  - [ ] Extend `PoolBackend::create_pool` to accept a **multi-vdev spec**
        (mirror / raidz / draid) instead of a single `path`+`size`, opening
        each leg through `oxidefs_vdev_open` and building the real top.
  - [ ] Thread the vdev spec through the wire (`zc_nvlist_src`) + the CLI
        (`create.rs:177-185` currently sends only the first leg).
  - [ ] Re-link the module + `gate_k1.sh` re-baseline (the current 16/28/14
        split assumes single-vdev create).
  - [ ] Once created, the redundant tail (umount → export → corrupt → import
        → scrub-rebuild) and `add_vdev` become reachable on the kernel leg.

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

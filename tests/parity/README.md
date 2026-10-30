# tests/parity — OxideFS ↔ C-ZFS (Klaras fork) parity program

The in-repo home of the parity program defined in
`99_PLAN_parity_ops_matrix.md`: make the Rust crates (`crates/oxidefs-zfs`,
`commands/opool`, `commands/ofs`) byte-match the real C ZFS 2.4.4
Klara/Delphix fork. The C side is authoritative; OX must match it.

## Layout

| path | what it is |
|------|-----------|
| `99_PLAN_parity_ops_matrix.md` (repo root) | the master plan: op matrix, priorities, verification layers, per-op STATUS. **Start here.** |
| `ops/` | the **L0 decision tables** — one per op (`o1_…md` … `o6_…md`), each pinning C's code path `file:line`, mapping OX's surface, clustering the DELTAs (D1–Dn), and defining the Phase 2 green bar. Plus the incident records. See `ops/README.md`. |
| `hangmap.md` | **append-only crash-safe cell log** (one row per L2/L3 cell run: ts, cell, op, image, rc, dmesg, note). A `dmesg=HIT` or `rc=124` poisons the image set — delete it, never re-import, start the next cell with a fresh image. |
| `matrix.sh` | **L2 crash-safe op-matrix driver** (O1 cells): `timeout 30` on every C op, per-cell dmesg guard, fresh disposable images, C control pool export/restore bookkeeping, appends to `hangmap.md` + `results.tsv`. Usage: `./matrix.sh --cell NAME \| --all`. |
| `o2_cross_import.sh` | the O2 L3 bar driver (OX imports the C control pool, `tryimport`/`import -F`/`status`/`get all` parity assertions). |
| `d8_verify.sh` | the O4 D8 name-parity harness (C control pool created as `ctest2` on the matched 64M-mirror geometry). |
| `parity_capture.py` | **L1 golden capture**: read-only, deterministic JSON snapshot of a pool image (4 labels + uberblock ring, MOS object map incl. every dnode record + typed bonus + data-block decode, feature ZAPs, pool config). Pure function of the image bytes. |
| `diff_pool.py` | **L1 structural diff** of two `parity_capture.py` captures, bucketed DELTA / VOLATILE / ALLOCATION / MATCH so a real parity gap is distinguishable from expected drift. |
| `forensics/` | offline pool-image decoders (the `decode_mos.py` workhorse, `decode_ub.py`, `scan_geom.py`, `diff_pairs.py`) — see `forensics/README.md`. |
| `forensics/kcore/` | **C-kernel crash (oops) forensics kit** for the P07x `dbuf_write` incident and any future C oops: live `/proc/kcore` decoder, offline decoder over the captured `crash_*.bin` dumps, plus the incident artifacts (dmesg, disassembly, oops text). See the file docstrings. |
| `lifecycle/` | **the full-lifecycle parity suite** (`make parity-lifecycle`): for every vdev type (single/mirror/raidz1/2/3), TWO cells run the full op registry — one OxideFS-built, one live-OpenZFS-built — then assert state parity (tree / file size+md5 / snapshots / topology) and the **zfs→OxideFS interop read-back** (green bar); the **OxideFS→OpenZFS interop** is a documented C-kernel-wedge hazard, OFF by default. The op registry (`lifecycle_ops.sh`, single source of truth) is mechanically cross-checked against the Rust mirror `commands/ofs/tests/lifecycle_parity.rs` (the "add it in three places" rule). Design, fingerprint format, run instructions, live interop evidence + safety rules in `lifecycle/README.md`. |
| (this directory) | the **D/P/S/X integration harness** — a separate cell matrix driven by `run.sh` (`make parity`): `d01_…d11_*.sh` (data ops), `s01_…s08_*.sh` (snapshots/clones), `x01_…x05_*.sh` (send/recv), `p07_scrub.sh`/`p08_…p09_*` (pool ops), `k4_*`, `alg_matrix.sh`, `lib.sh`; logs land in `results/`. The O1–O12 ops (current program) use the tools above + `ops/` tables. |

## The protocol (short form)

Full rules in the matrix §3. The load-bearing ones:

1. **L0 first.** Every op starts with its decision table in `ops/`. A DELTA
   row may only flip to ✅ when an L4 unit test (or a green-bar cell) pins it.
2. **L2 is crash-safe.** Every C-side op runs under `timeout 30`; a hung or
   oopsing cell *poisons* its image set (delete, never re-import); after
   every cell, dmesg is grepped (`oops|BUG|NULL pointer|panic|dbuf_write|
   dnode_sync`) and the row is appended to `hangmap.md`.
3. **Determinism.** Same pool name, geometry, ashift, props on both sides;
   fresh `OFS_ROOT` per OX pool; capture only at a quiesced state.
4. **Name-collision rule.** The C control pool and an OX cell may both be
   `ctest2`; export the C control after saving outputs, import the cell,
   restore C afterwards. Never touch the L0 `ctest` pool.

## Working data (git-ignored)

Live scratch state lives under `scratch/parity/` (git-ignored, disposable):
cell images (`cells/`), the C control pool (`c/`), op goldens (e.g. `o6/`),
captures (`caps/`), `results.tsv`, and per-op OFS_ROOT state dirs. The repo
never commits pool images; regenerate a cell with the drivers above when a
bar must be re-run.

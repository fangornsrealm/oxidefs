# ops/ — L0 decision tables + incident records

One decision table per parity op (`o1` … `o6`, one file each), plus the
incident records. The master plan and per-op STATUS live in
`99_PLAN_parity_ops_matrix.md` (repo root); each table is the op's detailed
working document.

## Anatomy of a table (`oN_*.md`)

1. **§0 — C's authoritative path.** The C (Klaras fork) code chain for the
   op, pinned `file:line` against the C sources in `/home/alexander/zfs`
   (the fork's `include/sys/*.h` are authoritative — its enum values and
   ZAP shapes differ from upstream OpenZFS).
2. **§1 — OX's current state.** The Rust sites that implement the same
   surface, code-verified, with `file:line`.
3. **§2 — DELTA clusters (D1–Dn).** Every difference between C and OX,
   clustered and classified: ✅ PARITY (code + empirical), 🔍 Phase 2
   (green-bar surface), or ⚠️ accepted-class open gap (the 99.06
   ALLOCATION/VOLATILE do-not-chase rules apply).
4. **§3 — Corrections** to prior pins made during the op.
5. **§4 — Close order.** The Phase 2 green-bar cells (what must pass, with
   exact commands and expected outputs), then the bookkeeping (hangmap
   row, matrix STATUS update, commit).
6. **§5 — Status roll-up.** The D-cluster table, updated per phase.

## Rules

- Historical tables (O1–O5) point at bar evidence images/goldens that were
  cleaned out of `scratch/` (disposable by design); the authoritative
  results are in the matrix STATUS, `../hangmap.md`, and the `parity:` commits.
  Re-run a bar with the drivers in `../*.sh` to regenerate the evidence.

- A DELTA row may only flip to ✅ when an L4 unit test or a green-bar cell
  pins it (matrix §3).
- The green bar is **empirical**: real C and OX, real images, `cmp`/field
  comparison, dmesg guard, hangmap row. "The code looks right" is not green.
- When a bar passes, §4 is rewritten as **DONE** with the results table,
  any root cause + fix + regression test found during the bar, and §5's
  roll-up moves to the Phase 2 state. (See `o6_read.md` for the pattern.)
- Prioritize the fork's headers over upstream OpenZFS memory. Notable
  divergences used across the tables: `compression 15 = LZ4`, checksum
  `7 = FLETCHER4` (re-numbered `zio_checksum_t`), microZAP `ZBT_* =
  (1<<63)|n`, the 35-bit `ZAP_MAGIC`, embedded-blkptr LSIZE in 25 bits
  (bytes, +1 bias).

## Incident records

`INCIDENT_c_txg_sync_crash.md` / `_2.md` — the P07x C-kernel
`dbuf_write` NULL-deref (O1 `zfs create` on an imported OX pool), root-caused
with the kit in `../forensics/kcore/`. They are load-bearing references for
the 99.03/99.06/99.07 notes; do not delete.

# INCIDENT 2 — C ZFS module crash (txg_sync NULL deref in dbuf_write) — recurrence

**Date:** 2026-10-19, 17:16:13 UTC (dmesg t=48922.23s after 05:40:51 boot)
**Discovered:** 2026-10-19 ~17:21 UTC, during the O1 D5 L2 gate
(`matrix.sh --cell o1_ds`: `zfs create ctest2/dtest` on the D5 OX pool).

## Relation to INCIDENT 1 (2026-10-18)

**Identical crash signature** — same RIP, same faulting address, same call
path:

```
[48922.236672] BUG: kernel NULL pointer dereference, address: 0000000000000018
[48922.236692] Oops: Oops: 0000 [#1] SMP NOPTI
[48922.236701] CPU: 4 UID: 0 PID: 48982 Comm: txg_sync ...
[48922.236715] RIP: 0010:dbuf_write+0xe5/0x6a0 [zfs]
[48922.236853] CR2: 0000000000000018
[48922.236859] Call Trace:
[48922.236868]  dbuf_sync_indirect+0xa6/0x160 [zfs]
[48922.236949]  dbuf_sync_list+0x5d/0x140 [zfs]
[48922.237020]  dnode_sync+0x76b/0xe80 [zfs]
[48922.237111]  dmu_objset_sync+0x241/0x570 [zfs]
[48922.237192]  dsl_pool_sync+0xce/0x530 [zfs]
[48922.237281]  spa_sync+0x42c/0xd80 [zfs]
[48922.237498]  txg_sync_thread+0x214/0x3c0 [zfs]
[48922.237928] note: txg_sync[48982] exited with irqs disabled
```

INCIDENT 1 crashed the **same way** while `zfs create ctest2/dtest` synced
the (then current) OX pool. This is therefore a **pre-existing crash class**
on "C syncing a pool it imported from OX state", not a D5 regression: the
first occurrence predates the D5 changes. (D5's changes are dataset bonus
fields + the two clone ZAPs + the zapified root ds; the crash path is the
MOS sync write path — `dbuf_sync_indirect`/`dbuf_write` — which is the
territory of the **remaining** O1 DELTAs, D6/D7: `meta_dnode nlevels
A=1 B=2`, `SPACE_MAP A=1 B=6`, `metaslab_array` — i.e. the very structures
a sync of the imported MOS must rewrite. Correlation, not yet proven cause.)

## What ran (O1 D5 L2 gate, 2026-10-19 17:14–17:16 UTC)

| cell | result |
|------|--------|
| `o1_ox` (17:14:37Z) | **PASS** — D5 release binary, fresh `cells/o1_ox/{a,b}.img` |
| L1 capture + diff | **4 D5 type DELTAs closed** (12→7 DELTA; residual = D6/D7: `meta_dnode.*`, `SPACE_MAP 1/6`, `metaslab_array`). `diffs/ox_create_d5_vs_ctest2.txt` |
| `o1_imp` (17:15:17–18Z) | **PASS** — C `zpool import -f -d <cell> ctest2` + `zpool status` clean (`READ=WRITE=CKSUM=0`, `errors: No known data errors`), export round-trip OK, dmesg clean. **First passing `o1_imp` in the matrix.** |
| `o1_ds` (17:16:13Z) | **C KERNEL OOPS** — import OK, then `zfs create ctest2/dtest` → `txg_sync` died (trace above). Cell killed by the outer 300 s window before `cell_log`; no `O1-ds` row in `results.tsv`. |

## Consequences (state at discovery, ~17:21)

1. **`txg_sync` is dead** — no pool sync ever completes again.
2. **D-state zombie**: the `zfs create` process (o1_ds) is stuck in
   `D (disk sleep)`, unkillable.
3. **Stale import state**: pool `ctest2` (the OX pool on
   `cells/o1_ox/{a,b}.img`) is still imported, ONLINE, read-only ops work
   (`zpool status` verified). The C control pool
   (`scratch/parity/c/{c0,c1}.img`) is exported (`ctl_exported` marker set)
   and cannot be re-imported while the name `ctest2` is held and while
   `txg_sync` is dead.
4. Module is wedged: **do NOT run further C sync-taking ops**; each adds
   another unkillable D-state process.

## Recovery

As INCIDENT 1: **reboot the VM** (`rmmod zfs` will likely refuse — the
D-state process holds module references). After reboot: export/unimport the
stale `ctest2`, re-import the C control pool from `scratch/parity/c/` (needs
`-d scratch/parity/c` or loop re-attach), and — if `o1_ds` is retried —
expect the **same crash** until the root cause (D6/D7-class MOS sync-path
state, or a C-fork bug) is isolated. Recommend: capture
`/var/crash` if present, and bisect with a C-created pool (`refc` images)
through the same `zfs create` to confirm the crash is OX-state-triggered.

## OX-side parity status (unaffected by the C crash)

- D5 code + L4 pins green: `cargo test -p oxidefs-zfs --lib` 1246/1246.
- L1: 4 D5 type-count DELTAs closed (see diff above).
- L2 import gate: **verified** (o1_imp PASS, first time).
- L2 dataset-create gate: **blocked** by this incident (pre-existing class).

## Post-incident (2026-10-20, post-reboot) — RESOLVED attribution

The recommended `refc` isolation control was run (fresh `ctrl_refc/{a,b}.img`,
64 MiB mirror, `timeout 30` + dmesg guard):

- `zpool create ctlref mirror ...` → rc=0
- `zfs create ctlref/dtest` → **rc=0**
- `zpool status ctlref` → ONLINE, `No known data errors`
- dmesg guard (oops/BUG/NULL/dbuf_write/dnode_sync) → CLEAN

C's `zfs create` works flawlessly on a **C-created** pool of identical
geometry. Since C is production code (a C oops ⇒ unexpected input, not a C
defect), **the `o1_ds` crash is OX-state-triggered, not a C-fork bug.** Prime
suspect (hypothesis): the D6/D7 structures C rewrites during that sync — OX's
1-metaslab / 1-space-map / level-1 meta-dnode shape. See
`99.06_D6_D7_allocation_dependent.md`. Control pool `ctlref` destroyed;
scratch images kept for re-examination.

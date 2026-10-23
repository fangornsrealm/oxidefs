# INCIDENT — C ZFS module crash (txg_sync NULL deref in dbuf_write)

**Date:** 2026-10-18, 07:00:03 CEST (dmesg t=6713.6s after 05:08:10 boot)
**Discovered:** 2026-10-18 ~09:13 CEST, while verifying the ZFS 2.4.4
feature-parity fix (DELTA 31→22).

## What crashed

The Klaras C ZFS module's `txg_sync` kernel thread died in a NULL pointer
dereference while syncing the **old** (pre-fix) OX pool `ctest2`
(`cells/o1_ox` image, imported ~07:00 by the prior session's `o1_ds` cell):

```
[ 6713.641225] BUG: kernel NULL pointer dereference, address: 0000000000000018
[ 6713.641231] #PF: supervisor read access in kernel mode
...
 dmu_objset_sync+0x241/0x570 [zfs]
 dsl_pool_sync+0xce/0x530 [zfs]
 spa_sync+0x42c/0xd80 [zfs]
 txg_sync_thread+0x214/0x3c0 [zfs]
[ 6713.642058] CR2: 0000000000000018
[ 6713.642062] RIP: 0010:dbuf_write+0xe5/0x6a0 [zfs]
[ 6713.642170] note: txg_sync[17588] exited with irqs disabled
```

Module list context: `zfs(POE) spl(OE)`.

## Consequences (state at discovery, ~09:13)

1. **`txg_sync` is dead** — no pool sync ever completes. Every C op that
   waits for a sync blocks in `txg_wait_synced` forever (D state,
   unkillable, survives `timeout 30`'s SIGTERM):
   - PID 17663: `zfs create ctest2/dtest` (07:00, prior session's `o1_ds`)
     — stuck in `dmu_objset_create → dsl_sync_task → txg_wait_synced`.
   - PID 35373: `zpool export ctest2` (09:11, this session's `o1_imp`)
     — stuck in `zfs_umount → zfsvfs_teardown → zil_close → txg_wait_synced`.
2. **C module is wedged**: any further import/export/create/destroy/upgrade
   will hang or crash the module further. Read-only ops (`zpool status`,
   `zpool list`) still work.
3. **Stale import state**: pool `ctest2` (= the OX pool) was imported at
   07:00 against the **old** OX image (before the 07:10:57Z fresh_images
   regeneration). Its `zpool status` FEAT_DISABLED warning ("Some supported
   and requested features are not enabled on the pool") is **stale state
   from the pre-fix pool** — it is NOT a verdict on the new pool.
4. Harness `o1_imp` result: **inconclusive** (cell killed by timeout;
   never reached the import step).

## Current pool inventory

| Pool  | Images                    | Origin | State |
|-------|---------------------------|--------|-------|
| `refc`  | `scratch/parity/cells/refc/{a,b}.img` | C-created (the reference for `c_fresh_refc.json`) | imported, ONLINE, clean, read-only ops OK |
| `ctest2`| `scratch/parity/cells/o1_ox/{a,b}.img`| OX-created (post-fix, 07:10:57Z) | imported (stale handle from 07:00 pre-fix image) |
| (exported) `ctest2` control | `scratch/parity/c/{c0,c1}.img` (loop0/loop1 attached) | C-created harness control | exported; **cannot be re-imported while name `ctest2` is held by the OX pool and while txg_sync is dead** |

## OX-side parity status (unaffected by the C crash)

- All `oxidefs-zfs` lib tests green (1231/1231), after the
  `Dnode::validate_attributes` fix (C `DMU_OT_IS_VALID` — accept
  `DMU_OTN_*` newtypes; previously rejected `ot >= 54`, which wrongly
  excluded `DMU_OTN_ZAP_METADATA`=196 / `DMU_OTN_UINT64_METADATA`=195).
- `o1_ox` cell PASS (07:10:57Z, post-fix release binary).
- `o1_cap` cell PASS → `caps/ox_create_10207.json`.
- Diff vs `c_fresh_refc.json`: **DELTA 31 → 22** as predicted; all four
  feature ZAPs `identical` (for_read 25, for_write 22, descriptions 47,
  enabled_txg 42); OBJ_DIR type-count line closed. The remaining 22 DELTA
  lines are the deferred ALLOCATION-class set (C-only vdev zaps 128–132,
  log SM zap 134, history, metaslab array, MOS dnode-array layout,
  pool-name rows). Report: `scratch/parity/diffs/ox_create_10207_vs_refc.txt`.

## Recovery options (need user decision — both are disruptive)

1. **Reboot the VM** (cleanest): clears the two D-state zombies; the C
   module re-loads; then re-import the `ctest2` control pool (exported)
   and/or re-run `o1_imp` fresh against the new OX images to get a live
   C import verdict.
2. **`rmmod zfs && modprobe zfs`** (if possible): the D-state processes
   hold module references, so `rmmod` will likely refuse (EBUSY) —
   reboot is the reliable path.

**Do NOT** run further C sync-taking ops on the wedged module; each one
adds another unkillable D-state process.

## OX-side cleanup already done

- `oxroot` registry cleared (`opool unregister ctest2`) so the next
  `o1_ox` cell can recreate cleanly.
- Debug image dirs `scratch/parity/dbg*` removed.

# ox2z draid1 import crash — binary-level root cause (2026-12-16)

## Symptom
`zpool import -d /dev/disk/default dp` (oxidefs-created draid1 pool, name `dp`)
reliably crashes the ZFS kernel module:

```
BUG: kernel NULL pointer dereference, address: 00000000000006b0
RIP: 0010:dsl_dataset_feature_is_active+0xc/0x40 [zfs]
RDI: 0  (first arg = ds = NULL)   RSI: 0x22 (= SPA_FEATURE_ZILSAXATTR)
RBP: 0  (ds register, NULL)
  zil_sync+0x618/0x660 [zfs]
  sync_meta_dnode_task+0x103/0x1b0 [zfs]
  taskq_thread+0x39f/0x7d0 [spl]
```

The module is left wedged (refcnt 5, D-state `zpool import` procs that even
survive a reboot and hold /dev/zfs — must be cleared with a real reboot).

## Confirmed mechanism (disassembled from the ACTUAL 2.4.5 binary,
/tmp/zfsko/zfs245.ko, zil_sync @ 0x2328a0):

1. `2328e3: mov 0x40(%r13),%r15` → r15 = zilog->zl_spa
   `call` → rbx = spa_sync_pass(spa)
   `2328f3..ff: mov 0x38(%r13),%rax; call dmu_tx_get_txg` → ... (txg)
   `232902: cmp $0x1,%eax`  → if spa_sync_pass != 1 → return (skip)
   So the crash is in **sync pass 1** (the final sync of a txg).

2. `232974-7a: and $0x3,%eax; lea 0(%r13,%rax,8),%rbp` → rbp = &zl_replayed_seq[txg&3]
   `23297f: cmpq $0,0x458(%rbp)` → wait for zl_lwb_inflight[txg&3] (flush wait)

3. **The destroy branch** (the crash site):
   `2329e1: mov 0x88(%rbp),%rax`   → rax = *replayed_seq (zl_replayed_seq[txg&3])
   `2329e8: test %rax,%rax; jne 232bf1`   → skip destroy if replayed_seq != 0
   `2329f1: cmp %rbx,0x80(%r13)`          → **zilog->zl_destroy_txg == txg ?**
   `2329f8: je 232c05`                      → YES → destroy block
   (So 0x80(%zilog) = zl_destroy_txg; 0x88+ (zilog)+(txg&3)*8 = zl_replayed_seq[].)

4. **Destroy block** (232c05..):
   - copies zh (zil_header) blk to stack,
   - `232ca1: mov 0x48(%r13),%rdi; call dmu_objset_ds` → **r15 = dmu_objset_ds(zilog->zl_os)**
     (zilog->zl_os @ 0x48)
   - `232cc0: mov %rax,%rbp`  → rbp = ds  (**ds = NULL here** — RBP=0 in oops)
   - memset zh + zl_replayed_seq to 0,
   - ... then reaches the ZILSAXATTR branch:
   `232eab: mov $0x22,%esi`   → SPA_FEATURE_ZILSAXATTR (0x22)
   `232eb0: mov %rbp,%rdi`   → ds (NULL)
   `232eb3: call dsl_dataset_feature_is_active`  ← **CRASH** (+0x618; reads
             ds->ds_feature... at +0x6b0 → NULL deref)

## Key inference
`dmu_objset_ds(os)` returns `os->os_dsl_dataset`. That pointer is **NULL
exactly for the MOS (object 0 / meta-objset)** and non-NULL for every real
dataset (zfs/zvol). So the objset whose ZIL is being destroyed here is the
**MOS**.

`zil_sync()` only enters the destroy block when `zilog->zl_destroy_txg == txg`
AND `zl_replayed_seq[txg&3] == 0`. `zl_destroy_txg` is set by `zil_destroy()`.
So: **during import, the MOS's ZIL is being destroyed**, which happens iff the
MOS's on-disk `os_zil_header` is non-empty (zh_log != hole or zh_flags != 0).

For a normal C-created pool the MOS `os_zil_header` is all-zero → `zil_destroy`
returns early / never sets `zl_destroy_txg` → no crash.

=> **Hypothesis (to verify next session): the oxidefs pool has a non-zero
MOS `os_zil_header` on disk (zh_log / zh_flags / zh_replay_seq) that a clean
C draid1 pool does not have.** That single difference is what makes C enter
the MOS ZIL-destroy path and NULL-deref the MOS's dataset pointer.

## Source-tree note (important)
- The TRUE 2.4.5 source is `/home/alexander/zfs/oxidefs/zfs-2.4.5` (NOT `zfs-2.4.4`,
  NOT `/home/alexander/zfs_git_HEAD` — both are older).
- `zil_impl.h`: 2.4.5 adds `zl_lwb_error_txg` (one field) between
  `zl_commit_lr_seq` and `zl_destroy_txg`. With `kmutex_t` = 48 B, this gives
  `zl_os` @ 0x48 and `zl_destroy_txg` @ 0x80 — exactly matching the 2.4.5
  binary disassembly. So the 2.4.4 tree is valid for the ZIL logic, but the
  struct field order is the 2.4.5 one.
- `zil.c` 2.4.5 adds LWB-error handling (`zil_lwb_error_pending`,
  `zil_replay_split_*` kstats) — not in the create path.
- `vdev_draid.c` 2.4.5 adds `vdev_draid_alloc_factor` (a new vdev op) —
  relevant to the creation comparison (Rust must implement it or C will call
  a NULL function pointer).
- `vdev_raidz.c` 2.4.5 adds `zfs_scrub_partial_writes` + reflow rangelock
  fix — not in the create path.

## To do next (after real reboot clears the wedged module)
1. Create a clean C draid1 pool (draid1:3d:0s) + draid1:3d:1s, draid2:4d:0s,
   draid3:4d:0s with `zpool create`; also a plain `raidz` for comparison.
2. `zdb -ddd <pool>` (MOS dump, -ddd = full dnode dump) on the C pool and
   capture the MOS `os_zil_header` + obj-0 dnode.
3. Decode the oxidefs pool's MOS `os_zil_header` the same way (see
   tests/parity/lifecycle/lc_zilhdr.py — note the draid psize→asize
   translation shifts the physical location; C MOS root block DVA off=0x2a000,
   phys=off+LABEL_START landed all-zero, so the decoder must apply
   vdev_draid_psize_to_asize to find the real physical position).
4. Compare byte-for-byte: which field of os_zil_header differs.
5. Function-by-function draid creation comparison (task #19):
   - C: spa.c spa_create / vdev_create → vdev_draid ops → vdev_raidz init →
     metaslab init → dsl_pool_create → dmu_objset_create(MOS) → zil wiring.
   - Rust: crates/oxidefs-zfs/src/spa/{create.rs,build.rs} + vdev/{draid.rs,label.rs}.
   - Find where Rust writes a non-zero MOS os_zil_header that C leaves zero
     (or otherwise causes C to call zil_destroy on the MOS).

## Artifacts
- ox pool images: /tmp/tmp.DzD1njQvTK/ox_0..3.img (2 GiB each, draid1:3d:0s, 4 legs)
  (copied to /dev/disk/default/ox_0..3.img)
- C pool images:  /tmp/tmp.5qP0mT0hFq/c_0..3.img (64 MiB each, draid1:3d:0s, 4 legs)
- 2.4.5 binary disasm: /tmp/zfsko/zfs245.ko (zstd-decompressed), zfs.dis
- oops from journal: ./oops.log
- New decoder: tests/parity/lifecycle/lc_zilhdr.py (decode_mos.py LZ4 works;
  lc_mos.py LZ4 does not — use forensics/decode_mos.py::lz4_decompress)

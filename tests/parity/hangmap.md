# hangmap — L2 crash-safe cell log (append-only)

Driven by `matrix.sh`. One row per cell run. `dmesg` = `clean` or `HIT`
(grep pattern: `oops|BUG|NULL pointer|panic|dbuf_write|dnode_sync` —
see `matrix.sh` `dmesg_guard` for the authoritative list; a HIT or rc=124
means the image set is POISONED: delete it, never re-import, start the
next cell with a fresh image).

| ts | cell | op | image | rc | dmesg | note |
|----|------|----|-------|----|-------|------|
| 04:48:33Z | C-ctl | zpool.status+zfs.list | c/loop | rc=0 | HIT |  |
| 04:48:33Z | O1-ox | opool.create | --size | 64M | --mirror | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox |
| 04:56:48Z | O1-ox | opool.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=0 | clean |  |
| 04:56:51Z | O1-imp | zpool.import | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=1 | clean |  |
| 07:04:30Z | O1-ox | opool.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=1 | HIT |  |
| 07:04:54Z | O1-ox | opool.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=1 | HIT |  |
| 07:10:57Z | O1-ox | opool.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=0 | HIT |  |
| 07:11:09Z | O1-cap | parity_capture | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=0 | clean |  |
| 15:11:00Z | O1-ox | opool.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=1 | clean |  |
| 15:11:10Z | O1-ox | opool.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=0 | clean |  |
| 15:11:14Z | O1-imp | zpool.import | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=1 | clean |  |
| 15:30:09Z | O1-ox | opool.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=0 | HIT |  |
| 15:52:45Z | O1-ox | opool.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=0 | HIT |  |
| 03:16:36Z | O1-ox | opool.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=0 | HIT |  |
| 17:14:28Z | O1-ox | opool.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=1 | clean |  |
| 17:14:37Z | O1-ox | opool.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=0 | clean |  |
| 17:15:18Z | O1-imp | zpool.import | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=0 | clean |  |
| 03:18:15Z | O1-ox | opool.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=1 | clean |  |
| 03:18:45Z | O1-ox | opool.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=0 | clean |  |
| 08:48:59Z | O1-ox | opool.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=1 | clean |  |
| 08:49:13Z | O1-ox | opool.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=0 | clean |  |
| 08:49:41Z | O1-ds | zfs.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=0 | clean |  |
| 08:50:02Z | O1-cap | parity_capture | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=0 | clean |  |
| 05:02:04Z | O1-ox | opool.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=0 | clean |  |
| 05:02:08Z | O1-ds | zfs.create | /home/alexander/zfs/oxidefs/scratch/parity/cells/o1_ox | rc=0 | clean |  |
| 07:33:26Z | O5-l5a | zpool.export(C)+import(OX oxget) | o5/oxget | rc=0 | clean | O5 Phase2 L5: C imports OX pool (ctest2+ctest2/dtest) |
| 07:33:26Z | O5-l5b | zpool.status+zfs.list+get all (root+dtest)+mount | o5/oxget | rc=0 | clean | all read; both auto-mounted (master-node read OK); property set identical except ALLOCATION/VOLATILE |
| 07:33:26Z | O5-restore | export(OX)+import(C) | c/loop | rc=0 | clean | C control golden restored |
| 09:31:00Z | O6-p2a | ofs.fs.read ctest2 {holefile,lz4file,mixedfile} | o6/c (C golden) | rc=0 | clean | O6 Phase2 green bar: 3/3 byte-identical incl. bonus-only hole (1MiB) + dnode-tail-embedded LZ4 (8K) + non-embedded LZ4 (16K) |
| 09:31:00Z | O6-p2b | ofs.fs.read mixedfile --offset/--len (0/512 + 512/1000) + ofs.fs.stat x3 | o6/c (C golden) | rc=0 | clean | D8 past-EOF 1000 zeros (size asserted); SA stat x3 matches C (16384/1048576/8192, mode 0644, uid/gid 0) |
| 09:31:00Z | O6-fix | c_data_objset sparse-leaf registration fix + regression test | dsl/pool.rs | rc=0 | clean | root cause: A->B import filtered hole leaves then registered by enumeration index (obj 128->64, 256->96); fix keeps holes dense; regression test c_data_objset_registry_is_dense_over_sparse_leaves (fails on old code) |
| 12:09:37Z | O7-p2a | opool.create ctest2 --size 64M --mirror (ox) + ofs fs create x3 + ofs fs write (lz4 16K / hole 128K+4K tail / small 512B) + ofs fs read x3 | o7 | rc=0 | clean | O7 Phase2 OX side: pool + 3 files created/written; OX reads byte-identical (lz4/small vs src; hole vs 128K-zeros+tail ref); stat 16384/135168/512 mode 0644 uid/gid 0 |
| 12:09:37Z | O7-p2b | zpool.import(OX o7) + zpool.status + zfs.list/mount + ls + stat x3 + cat x3 cmp + dd past-EOF + re-read x3 + ls | o7 | rc=0 | clean | O7 Phase2 green bar PASS: C reads OX legacy 264B znodes (layout-0) + OX microZAP dirents + plain 4K data blocks + hole zero-fill, all byte-identical; C atime COW (files in-place legacy, root upgraded to SA 168B); OX re-reads C-COW'd dnodes OK |
| 12:09:37Z | O7-restore | zpool.export(OX o7) + zpool.import(C ctl) | c | rc=0 | clean | C control golden restored ONLINE |

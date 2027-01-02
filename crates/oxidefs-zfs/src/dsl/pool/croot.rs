// SPDX-License-Identifier: MIT OR Apache-2.0
//! C-pool replay: reconstructing the MOS object registry from a C-written pool.

use super::*;

/// The superblock read window (the serialized body is self-terminating; the
/// tail is ignored on deserialize).
pub(super) const SUPERBLOCK_READ_SIZE: u64 = 256 * 1024;

// ─────────────────────────────────────────────────────────────────────
// DslExecutor — the type-erased I/O backend
// ─────────────────────────────────────────────────────────────────────

/// Read + parse the pool superblock (C `dsl_pool_open`'s preread — the MVP's
/// superblock is a self-terminating blob at offset 0).
///
/// Heap-boxed (M3 kernel-stack budget): the 208-B `DmuSuperblock` sret slot
/// otherwise sits in every caller's frame (the open path); the `Box` moves
/// it into this (I/O) frame.
pub(super) fn read_superblock(exec: &DslExecutor, txg: Txg) -> OxideResult<Box<DmuSuperblock>> {
    let zio = zio_read_phys(
        txg,
        ZioPriority::SyncRead,
        SUPERBLOCK_OFFSET,
        SUPERBLOCK_READ_SIZE,
    );
    let err: ZioError = zio.execute(exec);
    if !err.is_ok() {
        return Err(zio_err(err));
    }
    DmuSuperblock::deserialize(&zio.data_slice()).map(Box::new)
}

/// The C-visible block offsets of one dataset's **data objset**, recorded at
/// import ([`c_data_objset`]) so [`DslPool::assemble_data_root`] re-writes
/// them **in place** where C reserved full blocks (the K4 in-place intent):
/// a re-pack at sync keeps the `ds_bp` the MOS record (and any stale C
/// label) carries valid, and the allocator cursor does not advance.
#[derive(Debug, Clone)]
pub(super) struct DataObjsetOffs {
    /// The meta-dnode's `dn_nlevels` (1 = the dnode tail carries the level-0
    /// blkptrs; ≥ 2 = a single interior chain — C's `dn_nblkptr == 1`
    /// datasets).
    pub(super) nlevels: u8,
    /// The meta-dnode's `dn_indblkshift` (interior size = `1 << shift`).
    pub(super) indblkshift: u64,
    /// The `objset_phys_t` root offset (reusable — the `ds_bp` C wired).
    pub(super) root: Option<u64>,
    /// The level-0 dnode-array block offsets, in blkid order (a `None` slot
    /// is a C block whose reservation is smaller than oxide re-writes —
    /// e.g. LZ4-compressed — and must be allocated fresh; C's block is left
    /// orphaned but accounted, the g9 guard from `restore_mos_offsets`).
    pub(super) level0: Vec<Option<u64>>,
    /// The interior block offsets: `interior[i]` = level `i + 1` (C's
    /// interior levels run 1..=`dn_nlevels - 1`; empty for `dn_nlevels ==
    /// 1`). Same `None` guard as [`Self::level0`].
    pub(super) interior: Vec<Option<u64>>,
    /// Every structural block the walk saw — the root, the interior chain,
    /// the level-0 arrays — as `(offset, persisted asize)`, **independent
    /// of the `None` guards above**: a compressed reservation is `None` in
    /// `level0` / `interior` (the re-pack cannot rewrite it in place, so it
    /// supersedes it with a fresh full-size block and leaves the old
    /// reservation charged in the space map), but the reservation is still
    /// accounted and must be returned on the dataset's last destroy. The
    /// free path ([`DslPool::free_data_objset_blocks`], behind its last-
    /// reference gate) returns each entry at its own `asize` — the exact
    /// charge, never the logical size — deduped by offset (a block the
    /// re-pack rewrote in place was already freed there). Entries the
    /// re-pack returned as excess (an array shrink) are dropped from this
    /// list so the destroy cannot double-free them.
    pub(super) charged: Vec<(u64, u64)>,
}

/// Open a C-origin dataset's **data objset** (the A→B half of
/// `dmu_objset_open`, K9 G3.1): read the `objset_phys_t` (`os_type == 2`),
/// walk the meta-dnode's dnode-array chain (C's `dn_nblkptr == 1` datasets —
/// the 6-level tree a fresh C ZPL dataset carries), and reconstruct the
/// object registry as a **view** over the C dnode array — the per-dataset
/// mirror of [`c_root_superblock`] for the MOS.
///
/// The views are keyed `(dsobj, objid)` — object 1 in a dataset and object 1
/// in the MOS are different records, so the shared view map must be
/// per-objset. The returned [`DataObjsetOffs`] records which C blocks
/// [`DslPool::assemble_data_root`] may rewrite in place (the full-size
/// reservations); a smaller (compressed) reservation is `None` (allocate
/// fresh, leave C's block orphaned-but-accounted — the g9 guard).
///
/// # Errors
///
/// - [`Error::Corrupt`] — a hole root, a truncated `objset_phys_t`, a hole
///   where the chain must point, or an empty object set;
/// - [`Error::NotSupported`] — a non-ZFS objset type, or a meta-dnode shape
///   the walk does not cover (`dn_nblkptr > 1` multi-chain arrays);
/// - the mapped ZIO error on a read / verify failure.
pub(super) fn c_data_objset(
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    dsobj: u64,
    root: BlkPtr,
) -> OxideResult<(
    crate::dmu::space::ObjsetRecord,
    BTreeMap<(u64, u64), (BlkPtr, u64)>,
    DataObjsetOffs,
)> {
    if root.is_hole() {
        return Err(Error::Corrupt);
    }
    // 1) The `objset_phys_t` (the ARC decompresses LZ4 + verifies
    //    Fletcher4), keyed at [`DATA_ROOT_LV`] — one level above the
    //    dnode-tree levels — so it never aliases a dnode-array block (block 0
    //    is `(dsobj, 0, 0, 0)`) under one ARC key.
    let root_bytes = arc
        .read(
            Zbookmark::from_parts(dsobj, 0, DATA_ROOT_LV, 0),
            &root,
            txg,
            exec,
        )
        .map_err(zio_err)?;
    if root_bytes.len() != OBJSET_PHYS_SIZE_V3 {
        return Err(Error::Corrupt);
    }
    let os_type = ObjsetPhys::os_type_at(&root_bytes);
    // C `dmu_objset_open_impl` accepts a ZFS dataset objset here (the MOS,
    // type 1, is the pool's meta objset — not a dataset; zvols, type 3,
    // arrive with the data-plane work).
    if os_type != 2 {
        return Err(Error::NotSupported);
    }
    let meta = ObjsetPhys::meta_dnode_at(&root_bytes);
    if meta.dn_nlevels == 0 || meta.dn_nblkptr == 0 {
        return Err(Error::Corrupt);
    }

    const LEAF_BLK: u64 = 1 << 14; // 16 KiB (C `dn_datablkszsec == 32`)
    const SLOTS_PER_BLOCK: u64 = LEAF_BLK / DNODE_MIN_SIZE as u64; // 32
    let ind_size = 1u64 << meta.dn_indblkshift;
    let mut level0: Vec<BlkPtr> = Vec::new();
    let mut offs = DataObjsetOffs {
        nlevels: meta.dn_nlevels,
        indblkshift: meta.dn_indblkshift as u64,
        root: if root.blk_dva[0].asize >= OBJSET_PHYS_SIZE_V3 as u64 {
            Some(root.blk_dva[0].offset)
        } else {
            None
        },
        level0: Vec::new(),
        interior: if meta.dn_nlevels == 1 {
            Vec::new()
        } else {
            alloc::vec![None; (meta.dn_nlevels - 1) as usize]
        },
        charged: Vec::new(),
    };
    // The root is live (the hole check above): its reservation is charged
    // whether or not the reuse guard admits it.
    offs.charged
        .push((root.blk_dva[0].offset, root.blk_dva[0].asize));

    // 2) The dnode-array level-0 blocks. C's fresh datasets carry the
    //    single-chain shape (meta-dnode → L(N-1) → … → L1 → [leaves], slot 0
    //    live at each level); a `dn_nlevels == 1` dnode carries the leaves in
    //    its tail (≤ `DN_MAX_NBLKPTR`). C's `dn_nblkptr` is the **slot** count,
    //    not the live count (a fresh ZPL dataset carries `dn_nblkptr == 3`
    //    with only slot 0 live), so the single-chain guard is the number of
    //    live (non-hole) top-level pointers. The bookmark keying `(dsobj, 0,
    //    lvl, 0)` / `(dsobj, 0, 0, i)` is the meta-chain's key space —
    //    disjoint from the dnode-block keys (objid ≥ 1) and the B→A fixture
    //    writer's `(dsobj, 1..11, 0, 0)` slot keying.
    let n_top = (0..meta.dn_nblkptr as usize)
        .filter(|&i| !meta.blkptr(i).is_hole())
        .count();
    match (meta.dn_nlevels, n_top) {
        (1, _) => {
            // Keep the **dense** leaf indexing: object id = leaf-index * 32 +
            // slot, and a freed leaf is a hole at its original index (C frees
            // a leaf without shifting the rest). Dropping holes here would
            // collapse later leaves onto earlier indices (the O6 128→64 / 256→96
            // misregistration).
            for i in 0..meta.dn_nblkptr as usize {
                level0.push(meta.blkptr(i));
            }
        }
        (_, 1) => {
            let bp_raw_len = mem::size_of::<BlkPtrRaw>();
            let mut lvl = meta.dn_nlevels - 1;
            let mut bp = meta.blkptr(0);
            if bp.is_hole() {
                return Err(Error::Corrupt);
            }
            loop {
                // Record the reusable offset (the full-size-reservation
                // guard above), then descend: slot 0 of a chain interior is
                // its single child.
                if bp.blk_dva[0].asize >= ind_size {
                    offs.interior[(lvl - 1) as usize] = Some(bp.blk_dva[0].offset);
                }
                // The reservation is charged whether or not the reuse guard
                // admits the offset — record it for the destroy's return.
                offs.charged
                    .push((bp.blk_dva[0].offset, bp.blk_dva[0].asize));
                let bytes = arc
                    .read(
                        Zbookmark::from_parts(dsobj, 0, lvl as u64, 0),
                        &bp,
                        txg,
                        exec,
                    )
                    .map_err(zio_err)?;
                if lvl == 1 {
                    // The level-1 block: its blkptrs are the level-0 array
                    // blocks. Keep them **dense** (a freed leaf is a hole at its
                    // original index, C frees a leaf without shifting the rest), so
                    // the registry's `objid = leaf-index * 32 + slot` stays aligned —
                    // dropping holes here would collapse later leaves onto earlier
                    // indices (the O6 128→64 / 256→96 misregistration).
                    for chunk in bytes.chunks_exact(bp_raw_len) {
                        level0.push(BlkPtr::from_raw(blkptr_raw_from_bytes(chunk)));
                    }
                    break;
                }
                bp = BlkPtr::from_raw(blkptr_raw_from_bytes(&bytes[..bp_raw_len]));
                if bp.is_hole() {
                    return Err(Error::Corrupt);
                }
                lvl -= 1;
            }
        }
        _ => return Err(Error::NotSupported),
    }
    if level0.is_empty() {
        return Err(Error::Corrupt);
    }

    // 3) The object registry (a view over the C dnode array) + the C views
    //    (keyed `(dsobj, objid)` — object 1 here is a different record from
    //    the MOS's object 1).
    let mut objects = BTreeMap::new();
    let mut c_views = BTreeMap::new();
    for (bi, bp) in level0.iter().enumerate() {
        if bp.is_hole() {
            offs.level0.push(None);
            continue;
        }
        if (bi as u64) > meta.dn_maxblkid {
            // `dn_maxblkid` is the meta dnode's highest allocated level-0
            // block id — past it, no array block is live.
            break;
        }
        // The reservation is charged whether or not the reuse guard admits
        // the offset — record it for the destroy's return.
        offs.charged
            .push((bp.blk_dva[0].offset, bp.blk_dva[0].asize));
        let block = arc
            .read(Zbookmark::from_parts(dsobj, 0, 0, bi as u64), bp, txg, exec)
            .map_err(zio_err)?;
        // Reuse only if C reserved the full 16 KiB oxide re-writes (a
        // compressed, smaller-`asize` block must not be — the g9 guard).
        if bp.blk_dva[0].asize >= LEAF_BLK {
            offs.level0.push(Some(bp.blk_dva[0].offset));
        } else {
            offs.level0.push(None);
        }
        let base = bp.blk_dva[0].offset;
        let n_slots = core::cmp::min(
            SLOTS_PER_BLOCK,
            (block.len() as u64) / DNODE_MIN_SIZE as u64,
        );
        // A live dnode with `dn_extra_slots == e` occupies `e + 1` slots
        // (C `dn_num_slots = dn_extra_slots + 1`) — skip its interior slots,
        // they are bonus bytes, not dnodes.
        let mut s = 0u64;
        while s < n_slots {
            let off = (s as usize) * DNODE_MIN_SIZE;
            let rec = &block[off..off + DNODE_MIN_SIZE];
            let phys = DnodePhys::from_bytes(rec);
            if phys.dn_type == 0 {
                s += 1; // a free slot (no record)
                continue;
            }
            let objid = (bi as u64) * SLOTS_PER_BLOCK + s;
            objects.insert(objid, base + s * DNODE_MIN_SIZE as u64);
            c_views.insert((dsobj, objid), (*bp, s));
            s += 1 + phys.dn_extra_slots as u64;
        }
    }
    if objects.is_empty() {
        return Err(Error::Corrupt);
    }

    // The record (C's default dataset block size is 4 KiB): `used` seeds
    // from the meta-dnode's `dn_used` (C `dmu_objset_open_impl` reads
    // `os_used` from there).
    let mut rec = crate::dmu::space::ObjsetRecord::new(MOS_BLOCKSIZE);
    rec.used = meta.dn_used;
    rec.objects = objects;
    Ok((rec, c_views, offs))
}

/// Rebuild a [`DmuSuperblock`] from a C-created pool's MOS root (the A→B
/// import fallback, K9 Work Item C): read the `objset_phys_t` (the `ub_rootbp`
/// block, decompressed + checksum-verified by the ARC), confirm it is a meta
/// objset (`os_type == DMU_OST_META == 1`), walk the meta-dnode's dnode-array
/// block(s), and reconstruct the object registry.
///
/// The registry is a **view** over the C on-disk layout, not a copy: each
/// object's 512-byte dnode record stays where C wrote it (in the dnode array,
/// 32 records per 16 KiB block), and [`Objset`] reads exactly those bytes — its
/// blkptrs already name the pool's data blocks at their C offsets, so no write
/// is needed to import. A zero slot is a free object id (no record).
///
/// The space allocator is seeded from the pool's space maps (K9 Work Item D /
/// item 3, A→B import): the geometry is the C one (`ashift = vdev_ashift`,
/// `ms_shift = metaslab_shift_for(vdev_size)`, `data_start = 0`,
/// `asize = vdev_size` — C allocates from asize 0 up). A `metaslab_array`
/// object names each metaslab's space-map object (entry `0` = all-free / no
/// map yet, the C lazy-open contract); with it the group is decoded from the
/// on-disk maps (so a re-import never re-hands-out already-allocated bytes —
/// the B→A clobber regression), and without it the group is all-free and lazy.
///
/// If `top_zap` is present (the label's `com.delphix:vdev_zap_top` object),
/// the C pool's **log spacemaps** are imported too (C `spa_ld_log_sm_*`):
/// the top ZAP's `ms_unflushed_phys_txgs` array gives each metaslab's
/// unflushed txg, the pool dir's `com.delphix:log_spacemap_zap` ZAP names the
/// per-txg log objects (keys are `zap_add_int_key`'s `%llx` hex strings),
/// and the non-empty logs are replayed onto the group (C `spa_ld_log_sm_cb`
/// skip rule + last-write-wins). The non-empty log object ids are returned so
/// the first [`DslPool::sync`] neutralizes them (bodies emptied; the ZAP
/// entries and the unflushed array stay — C's import invariants).
///
/// # Errors
///
/// - [`Error::PoolNotFound`] — the root is a hole (no C MOS on disk);
/// - [`Error::Corrupt`] — a truncated / wrong-type `objset_phys_t`, a bad
///   dnode array, an empty object set, a space map that does not decode, or a
///   log-spacemap invariant violation (an unflushed txg with no log at it);
/// - the mapped ZIO error on a read / verify failure.
/// Fetch each non-zero metaslab's space-map object from the MOS (C's
/// `space_map_open` loads — the `SpaceMapPhys` bonus header + the entry
/// body): `map object → (SpaceMapPhys, body)`. Zero entries are skipped
/// (C's lazy all-free metaslabs carry no object); a zero-length body is
/// the all-free map (C `space_map_load`'s no-entries state).
///
/// The P3.2 (99.08) invariant test's decode seam: the same fetch C's
/// `space_map_open` performs, so [`verify_c_replay`] verifies exactly what
/// a `zpool import` would replay.
pub(crate) fn fetch_space_maps(
    sb: DmuSuperblock,
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    objs: &[u64],
) -> OxideResult<BTreeMap<u64, (SpaceMapPhys, Vec<u8>)>> {
    let mut mos = Objset::open(sb, arc, MOS_OBJSET_ID, txg, exec).map_err(|e| {
        crate::p07ab!("P07AB_CRS fetch_space_maps Objset::open failed: {e:?}");
        e
    })?;
    let mut fetched = BTreeMap::new();
    for &object in objs {
        if object == 0 {
            continue;
        }
        let bonus = mos.bonus(object, arc, txg, exec).map_err(|e| {
            crate::p07ab!("P07AB_CRS bonus read obj={object} failed: {e:?}");
            e
        })?;
        let phys = SpaceMapPhys::from_bytes(&bonus).map_err(|e| {
            crate::p07ab!(
                "P07AB_CRS SpaceMapPhys::from_bytes obj={object} bonus_len={} failed: {e:?}",
                bonus.len()
            );
            e
        })?;
        // The body is written in whole `dblksz` blocks and may span **several**
        // (`Objset::read` returns one block per call — a fragmented map's
        // entry data exceeds one block): read until `smp_length` bytes, like
        // the log-spacemap import below. Reading block 0 alone silently
        // truncates the entries of a multi-block map.
        let len = phys.smp_length as usize;
        let mut body = Vec::with_capacity(len);
        let mut blkid = 0u64;
        while body.len() < len {
            let chunk = mos.read(object, blkid, txg, arc, exec).map_err(|e| {
                crate::p07ab!("P07AB_CRS map body read obj={object} blk={blkid} failed: {e:?}");
                e
            })?;
            body.extend_from_slice(&chunk);
            blkid += 1;
        }
        body.truncate(len);
        fetched.insert(object, (phys, body));
    }
    Ok(fetched)
}

/// Kept as its own stack frame (see [`open_old_layout`]): inlined into
/// [`open_impl`] its inlined space-map decode + sort temporaries pushed
/// that frame past the 16 KiB kernel task stack (M3 blocker).
#[inline(never)]
pub(super) fn c_root_superblock(
    arc: &ArcCache,
    exec: &DslExecutor,
    txg: Txg,
    root: BlkPtr,
    tops: &[TopSpaceImport],
    top_zap: Option<u64>,
) -> OxideResult<(Box<DmuSuperblock>, Vec<TopSpaceMaps>, Vec<u64>)> {
    if tops.is_empty() {
        return Err(Error::InvalidArgument);
    }
    if root.is_hole() {
        return Err(Error::PoolNotFound);
    }
    // 1) The `objset_phys_t` (the ARC decompresses LZ4 + verifies Fletcher4).
    //    The bookmark matches the B→A writer's keying (`assemble_mos_root`
    //    writes the root as obj-0 level 2) so an ARC shared between the two
    //    paths never aliases the root with a dnode-array block (obj-0 level
    //    0) under the same key.
    let root_bytes = match arc.read(
        Zbookmark::from_parts(MOS_OBJSET_ID, 0, 2, 0),
        &root,
        txg,
        exec,
    ) {
        Ok(b) => b,
        Err(e) => return Err(zio_err(e)),
    };
    if root_bytes.len() != OBJSET_PHYS_SIZE_V3 {
        crate::p07ab!(
            "P07AB_CRS root len={} != OBJSET_PHYS_SIZE_V3={}",
            root_bytes.len(),
            OBJSET_PHYS_SIZE_V3
        );
        return Err(Error::Corrupt);
    }
    let os_type = ObjsetPhys::os_type_at(&root_bytes);
    // C `dmu_objset_open_impl` requires the MOS to be a meta objset.
    if os_type != 1 {
        crate::p07ab!("P07AB_CRS os_type={}", os_type);
        return Err(Error::Corrupt);
    }
    // `Box` (M3 blocker): a 512-byte `DnodePhys` value-local kept alive
    // across the dnode-array walk would sit on the kernel's 16 KiB task
    // stack; the box moves it to the heap (kmalloc) instead. All field /
    // method uses below deref through the box unchanged.
    let meta = Box::new(ObjsetPhys::meta_dnode_at(&root_bytes));
    if meta.dn_nblkptr == 0 {
        crate::p07ab!("P07AB_CRS meta dn_nblkptr=0 nlevels={}", meta.dn_nlevels);
        return Err(Error::Corrupt);
    }
    // 2) The dnode-array level-0 blocks (the meta-dnode's `dn_nlevels`).
    //    `dn_nblkptr > 1` means several interior blocks (C `dn_blkptr[3]`):
    //    their level-0 blkptrs concatenate **in blkptr order** — walking
    //    only `blkptr(0)` drops the rest of the array (and its objects).
    const DNODE_ARRAY_BLK: u64 = 1 << 14; // 16 KiB (C `dn_datablkszsec == 32`)
    const SLOTS_PER_BLOCK: u64 = DNODE_ARRAY_BLK / DNODE_MIN_SIZE as u64; // 32
    let mut level0: Vec<BlkPtr> = Vec::new();
    match meta.dn_nlevels {
        1 => {
            for i in 0..meta.dn_nblkptr as usize {
                level0.push(meta.blkptr(i));
            }
        }
        2 => {
            for i in 0..meta.dn_nblkptr as usize {
                let ind_bp = meta.blkptr(i);
                if ind_bp.is_hole() {
                    continue;
                }
                let ind_bytes = arc
                    .read(
                        Zbookmark::from_parts(MOS_OBJSET_ID, 0, 1, i as u64),
                        &ind_bp,
                        txg,
                        exec,
                    )
                    .map_err(zio_err)?;
                let bs = mem::size_of::<BlkPtrRaw>();
                for chunk in ind_bytes.chunks_exact(bs) {
                    level0.push(BlkPtr::from_raw(blkptr_raw_from_bytes(chunk)));
                }
            }
        }
        _ => {
            crate::p07ab!(
                "P07AB_CRS meta nlevels={} nblkptr={} NOT IN {{1,2}}",
                meta.dn_nlevels,
                meta.dn_nblkptr
            );
            return Err(Error::Corrupt);
        }
    }
    if level0.iter().all(|bp| bp.is_hole()) {
        crate::p07ab!("P07AB_CRS level0 all holes");
        return Err(Error::Corrupt);
    }

    // 3) The object registry: `objid → device offset of its dnode record`
    //    (a view into the C dnode array) + the C-view itself (`objid →`
    //    array-block blkptr + slot) so [`Objset`] reads the record through
    //    the ARC (decompress + verify) instead of a raw 512-byte read.
    let mut objects = BTreeMap::new();
    let mut c_views = BTreeMap::new();
    for (bi, bp) in level0.iter().enumerate() {
        if bp.is_hole() {
            continue;
        }
        if (bi as u64) > meta.dn_maxblkid {
            // `dn_maxblkid` is the meta dnode's highest allocated **block** id
            // (a level-0 blkid), not an objid bound — past it, no array block
            // is live. (It bounds the *blocks*, so objids may run far past
            // it: 32 dnodes per block.)
            break;
        }
        let block = arc
            .read(
                Zbookmark::from_parts(MOS_OBJSET_ID, 0, 0, bi as u64),
                bp,
                txg,
                exec,
            )
            .map_err(zio_err)?;
        let base = bp.blk_dva[0].offset;
        let n_slots = core::cmp::min(
            SLOTS_PER_BLOCK,
            (block.len() as u64) / DNODE_MIN_SIZE as u64,
        );
        // A live dnode with `dn_extra_slots == e` occupies `e + 1` slots
        // (C `dn_num_slots = dn_extra_slots + 1`) — skip its interior slots,
        // they are bonus bytes, not dnodes.
        let mut s = 0u64;
        while s < n_slots {
            let off = (s as usize) * DNODE_MIN_SIZE;
            let rec = &block[off..off + DNODE_MIN_SIZE];
            // Header fields only — no per-slot 512-byte `DnodePhys`
            // value-local (M3 blocker: the kernel's 16 KiB task stack).
            if DnodePhys::dn_type_at(rec) == 0 {
                s += 1; // a free slot (no record)
                continue;
            }
            let objid = (bi as u64) * SLOTS_PER_BLOCK + s;
            objects.insert(objid, base + s * DNODE_MIN_SIZE as u64);
            c_views.insert((MOS_OBJSET_ID, objid), (*bp, s));
            s += 1 + DnodePhys::dn_extra_slots_at(rec) as u64;
        }
    }
    if objects.is_empty() {
        crate::p07ab!(
            "P07AB_CRS objects empty (level0 n={} maxblkid={})",
            level0.len(),
            meta.dn_maxblkid
        );
        return Err(Error::Corrupt);
    }
    // The next free id (C `dmu_object_alloc`'s lowest-free scan): the lowest
    // hole left by a freed object, or one past the highest used id when the
    // low range is contiguous (G4 — a `max + 1` seed is C-parity only in the
    // contiguous case, and would skip a reuseable hole otherwise).
    // Insert-per-element (not `.collect()`): the std `FromIterator` fast
    // path stable-sorts a drained `Vec` (a 4 KiB `driftsort_main` stack frame
    // past 20 elements) — the kernel's 16 KiB task stack cannot absorb that
    // on the open path (M3 blocker).
    let mut used_ids: alloc::collections::BTreeSet<u64> = alloc::collections::BTreeSet::new();
    for id in objects.keys() {
        used_ids.insert(*id);
    }
    let next_objset_id = crate::dmu::space::next_free_id(&used_ids);

    let mut rec = crate::dmu::space::ObjsetRecord::new(MOS_BLOCKSIZE);
    rec.objects = objects;
    // The superblock's `vdev_size` is the legacy (inert on C-model pools)
    // accounting bound — the data top's (`id` 0, `tops[0]` for the label-
    // ordered import lists) surface.
    let mut sb = DmuSuperblock::new(tops[0].vdev_size);
    sb.c_views = c_views;
    sb.objsets.insert(MOS_OBJSET_ID, rec);
    sb.next_objset_id = next_objset_id;
    // The pool's ditto shape (C `os_copies = spa_max_replication(spa)`): a
    // C-model pool writes every MOS block with as many DVAs as its replica
    // count, so the root's non-empty DVA count is the durable `mos_copies`
    // (3 = ditto, 1 = single). `DmuSuperblock::new` defaults it to 1, and
    // leaving it there would re-write MOS blocks the *wrong* way on the A
    // side — `write_compression` (the MOS compresses iff `mos_copies > 1`)
    // would fall back to `Off` and `alloc_block_replicas` to a single
    // replica. Re-writing a compressed triplicated block (e.g. the space-map
    // body) would then take `sync_block`'s growth branch: allocate one full
    // logical-size replica while freeing the small compressed reservations
    // (a +128 KiB − 3×4 KiB reservation-accounting leak — the
    // `a_to_b_write_path_frees_and_destroys_a_dataset` failure). Restoring
    // the ditto shape makes the re-write in-place (compressed, over the old
    // replicas) and charge-balanced. `set_mos_copies` clamps to `1..=3`.
    sb.set_mos_copies(root.blk_dva.iter().filter(|d| !d.is_empty()).count() as u8);

    // Seed the C space allocator from the pool's space maps (K9 Work Item D /
    // item 3, A→B import): decode **each top's** metaslab group from its own
    // `metaslab_array` object (C `vd->vdev_ms_array` is per-top — a `zpool
    // add` top owns its own array, `zdb`-verified: top A object 133, top B
    // 899) and its space maps' objects (bonus header + entry body), so a
    // re-import never re-hands-out already-allocated bytes — the B→A clobber
    // regression. A top with no `metaslab_array` is all-free and lazy (C
    // `vdev_metaslab_create`). A single-top pool is the one-entry case
    // (byte-identical to the pre-K7-4 single-group seed).
    //
    // `ashift` is a genuine install-time tunable (`vdev_file_logical_ashift`),
    // so it is re-derived per top from the space maps' `smp_alloc` (bytes vs.
    // units) — see [`resolve_ashift`]. `ms_shift` is **not** a user tunable: C
    // computes it from the vdev's allocatable size (`vdev_metaslab_init` →
    // [`metaslab_shift_for`]), so it is a deterministic function of the top's
    // `vdev_size` (the label hint, if present, is the very same value C
    // stored). The `metaslab_array` body must **not** be used to infer it —
    // C writes that body in full blocks (padded to a multiple of 64 entries),
    // so its length is the block-padded width, not the metaslab count.
    #[cfg(not(feature = "no_std"))]
    crate::p07ab!(
        "P07AB_CRS space-map section: tops={} objects={}",
        tops.len(),
        sb.objsets.len()
    );
    // The primary top (the data top, `id` 0) — the log-spacemap replay below
    // anchors on it (a no-op for a clean C export). A non-allocating top
    // installs no group (below), so the primary is picked by vdev id
    // (falling back to the first installed group) rather than position.
    let primary_id = tops
        .iter()
        .find(|t| t.vdev_id == 0)
        .map(|t| t.vdev_id)
        .unwrap_or(tops[0].vdev_id);
    let mut groups: Vec<(u64, Arc<MetaslabGroup>)> = Vec::new();
    let mut top_space_maps: Vec<TopSpaceMaps> = Vec::new();
    for top in tops.iter() {
        // A non-allocating top (a config-only add, the label's
        // `nonallocating = 1`) has no metaslab in C (`vdev_metaslab_init`
        // early-returns, `vdev.c:1632`): install **no** allocatable group
        // (the rotor must never reach it — allocating on it is the
        // double-allocation class C's `zpool destroy` panics on) and no
        // space-map surface (C creates neither).
        if top.noalloc {
            continue;
        }
        let vdev_size = top.vdev_size;
        let metaslab_array = top.metaslab_array;
        let ms_shift = top
            .ms_shift_hint
            .unwrap_or_else(|| metaslab_shift_for(vdev_size))
            .clamp(MS_SHIFT_MIN, MS_SHIFT_MAX);
        let (group, space_map_objs) = match metaslab_array {
            Some(array_obj) => {
                let mut mos =
                    Objset::open(sb.clone(), arc, MOS_OBJSET_ID, txg, exec).map_err(|e| {
                        crate::p07ab!("P07AB_CRS Objset::open failed: {e:?}");
                        e
                    })?;
                // The real metaslab count (C `vdev_mscount = vdev_asize >>
                // vdev_ms_shift`) — the body is exactly `count * 8` bytes,
                // written in full `MIN_BLKSIZE` blocks. Past 64 metaslabs it
                // spans **several** blocks, and `Objset::read` returns one
                // block per call: a block-0-only read silently truncated the
                // array at entry 64 and re-imported metaslabs 64+ as
                // all-free, so the next sync re-handed out their allocated
                // bytes (the 64 GiB leg double-allocation — every other
                // call site that reads a whole body loops blocks this way).
                let count = (vdev_size >> ms_shift).max(1) as usize;
                let len = count * 8;
                let mut body = Vec::with_capacity(len);
                let mut blkid = 0u64;
                while body.len() < len {
                    let chunk = mos.read(array_obj, blkid, txg, arc, exec).map_err(|e| {
                        crate::p07ab!(
                            "P07AB_CRS array body read obj={array_obj} blk={blkid} failed: {e:?}"
                        );
                        e
                    })?;
                    body.extend_from_slice(&chunk);
                    blkid += 1;
                }
                body.truncate(len);
                let mut entries = array_from_bytes(&body).map_err(|e| {
                    crate::p07ab!(
                        "P07AB_CRS array_from_bytes body_len={} failed: {e:?}",
                        body.len()
                    );
                    e
                })?;
                // The block-padded body may carry extra zero entries beyond
                // `count` — keep exactly `count` (pad if the body was
                // somehow shorter than the geometry demands).
                if entries.len() < count {
                    entries.resize(count, 0);
                } else {
                    entries.truncate(count);
                }
                // Fetch each non-zero map once; the ashift probe and the
                // decode both consume it.
                let fetched =
                    fetch_space_maps(sb.clone(), arc, exec, txg, &entries).map_err(|e| {
                        crate::p07ab!("P07AB_CRS fetch_space_maps failed: {e:?}");
                        e
                    })?;
                let present: Vec<&(SpaceMapPhys, Vec<u8>)> = fetched.values().collect();
                let ashift = resolve_ashift(top.ashift_hint, &present);
                #[cfg(not(feature = "no_std"))]
                crate::p07ab!(
                    "P07AB_CRS decode top={} array={array_obj} count={} entries_len={} fetched={} ashift={ashift} ms_shift={ms_shift} vdev_size={vdev_size}",
                    top.vdev_id,
                    count, entries.len(), fetched.len()
                );
                #[cfg(not(feature = "no_std"))]
                dbg_dump_c_replay(&entries, &fetched, ashift, ms_shift);
                // The dRAID group-width row (C `vdev_draid_metaslab_init`):
                // each metaslab's start is rounded up to this row and its size
                // floored to a multiple of it. The space-map entries are
                // relative to the metaslab's `sm_start`, so the boundaries must
                // match C's exactly or C decodes them to the wrong absolute
                // offsets (F-7 — the draid2 import panic). 0 for a non-dRAID
                // top (`top.draid_row`), which is a no-op.
                let group = MetaslabGroup::decode_from_array_row(
                    Some(top.vdev_id), // vd: matches the id this group is registered under
                    ashift,
                    ms_shift,
                    0,
                    vdev_size,
                    &entries,
                    top.draid_row,
                    |map_obj| fetched.get(&map_obj).cloned().ok_or(Error::Corrupt),
                )
                .map_err(|e| {
                    crate::p07ab!("P07AB_CRS decode_from_array failed: {e:?}");
                    e
                })?;
                let space_map_objs: Vec<Option<u64>> =
                    entries.iter().map(|&e| (e != 0).then_some(e)).collect();
                (group, space_map_objs)
            }
            None => {
                let ashift = top
                    .ashift_hint
                    .filter(|h| (*h).ge(&ASHIFT_MIN) && (*h).le(&ASHIFT_MAX))
                    .unwrap_or(ASHIFT_MIN);
                let group = MetaslabGroup::from_geometry_row(
                    Some(top.vdev_id),
                    ashift,
                    ms_shift,
                    0,
                    vdev_size,
                    top.draid_row, // dRAID row-width alignment (F-7); 0 = no-op
                )?;
                let count = group.metaslab_count() as usize;
                (group, alloc::vec![None; count])
            }
        };
        let count = space_map_objs.len();
        groups.push((top.vdev_id, Arc::new(group)));
        top_space_maps.push(TopSpaceMaps {
            vdev_id: top.vdev_id,
            space_map_objs,
            metaslab_array_obj: metaslab_array,
            space_map_state: alloc::vec![None; count],
            metaslab_array_body: None,
        });
    }
    let primary = groups
        .iter()
        .find(|&&(id, _)| id == primary_id)
        .map(|(_, g)| Arc::clone(g))
        .or_else(|| groups.first().map(|(_, g)| Arc::clone(g)))
        .ok_or(Error::Corrupt)?;

    // ── A→B log-spacemap import (C `spa_ld_log_sm_metadata` + `spa_ld_log_sm_
    // cb`) ── C's unflushed metaslab deltas live on disk in two places:
    // the top ZAP's `ms_unflushed_phys_txgs` array (per-metaslab txg) and the
    // pool dir's `com.delphix:log_spacemap_zap` ZAP (per-txg log space-map
    // objects). Replay the non-empty logs onto the base maps (ascending txg,
    // last write wins, skipping a log for a metaslab whose unflushed txg is
    // strictly greater — C's rule), and hand back the non-empty log object
    // ids so the first `DslPool::sync` empties their bodies (neutralization;
    // the ZAP entries and the unflushed array must stay for C's invariants).
    // A pool C has not crashed into (B→A pools, a clean C export) has an
    // empty log ZAP and an all-zero unflushed array: every step below is a
    // no-op for them.
    let io = ZapIo::new(txg, arc, exec);
    // 1) The per-metaslab unflushed txg array: the top ZAP's
    //    `ms_unflushed_phys_txgs` entry names a plain object (8 LE bytes per
    //    metaslab; a missing entry = all-zero, the C no-crash state).
    let unflushed_obj = match top_zap {
        Some(top_zap_obj) => {
            let mut top_zap =
                Zap::open(sb.clone(), MOS_OBJSET_ID, top_zap_obj, &io).map_err(|e| {
                    crate::p07ab!("P07AB_CRS top ZAP open obj={top_zap_obj} failed: {e:?}");
                    e
                })?;
            match top_zap.lookup(b"com.delphix:ms_unflushed_phys_txgs", &io) {
                Ok(objid) if objid != 0 => Some(objid),
                Ok(_) => None,
                Err(e) if matches!(e, Error::NotFound) => None,
                Err(e) => return Err(e),
            }
        }
        None => None,
    };
    // 2) The log ZAP (pool dir = MOS object 1 → `log_spacemap_zap`):
    //    `(txg, log object)` pairs, ascending txg. C's `zap_add_int_key`
    //    stores the txg as a `%llx` (lowercase hex) ASCII string key.
    //
    //    A pool dir that does not open as a ZAP (the synthetic minimal-MOS
    //    import fixtures; a real C pool's dir is validated by the dir-tree
    //    open long before this) means no log state to import — C only
    //    consults the key behind the `LOG_SPACEMAP` feature, and its
    //    `spa_ld_log_sm_metadata` treats a *missing key* (ENOENT) as
    //    "no logs".
    let log_zap_obj = match Zap::open(sb.clone(), MOS_OBJSET_ID, 1, &io) {
        Ok(mut dir) => match dir.lookup(b"com.delphix:log_spacemap_zap", &io) {
            Ok(objid) if objid != 0 => Some(objid),
            Ok(_) => None,
            Err(e) if matches!(e, Error::NotFound) => None,
            Err(e) => return Err(e),
        },
        // `e` is consumed only by `p07ab!` in the std build (the macro is
        // inert under `no_std`, which would otherwise leave it unused).
        #[allow(unused_variables)]
        Err(e) => {
            crate::p07ab!("P07AB_CRS pool dir not a ZAP ({e:?}) — no log ZAP");
            None
        }
    };
    let mut logs: Vec<(u64, u64)> = Vec::new();
    if let Some(zap_obj) = log_zap_obj {
        let mut zap = Zap::open(sb.clone(), MOS_OBJSET_ID, zap_obj, &io).map_err(|e| {
            crate::p07ab!("P07AB_CRS log ZAP open obj={zap_obj} failed: {e:?}");
            e
        })?;
        let mut cursor = zap.cursor_init(&io)?;
        while let Some(attr) = cursor.next() {
            let key: Vec<u8> = attr.name.iter().take_while(|&&b| b != 0).copied().collect();
            let key = core::str::from_utf8(&key).map_err(|_| Error::Corrupt)?;
            let log_txg = u64::from_str_radix(key, 16).map_err(|_| {
                crate::p07ab!("P07AB_CRS log ZAP key `{key}` is not a hex txg");
                Error::Corrupt
            })?;
            logs.push((log_txg, attr.value));
        }
    }
    logs.sort_unstable_by_key(|(t, _)| *t);
    // 3) The bodies: the unflushed array (8 LE bytes per metaslab, short /
    //    missing = zero) and each log's entry words (`smp_length` bytes,
    //    multi-block bodies read one block at a time). Hole blocks read as
    //    zeros, so a short array / body zero-fills (C `dmu_read` contract).
    //    The unflushed array is per-metaslab of the **primary** top (the
    //    data top's ZAP — `top_zap` names it).
    let count = primary.metaslab_count() as usize;
    let mut unflushed = vec![0u64; count];
    let mut log_entries: Vec<(u64, Vec<SpaceMapEntry>)> = Vec::new();
    let mut log_sm_objs = Vec::new();
    if unflushed_obj.is_some() || !logs.is_empty() {
        let mut mos = Objset::open(sb.clone(), arc, MOS_OBJSET_ID, txg, exec).map_err(|e| {
            crate::p07ab!("P07AB_CRS Objset::open (log import) failed: {e:?}");
            e
        })?;
        if let Some(unflushed_obj) = unflushed_obj {
            let needed = count * 8;
            let mut body = Vec::new();
            let mut blkid = 0u64;
            while body.len() < needed {
                let chunk = mos
                    .read(unflushed_obj, blkid, txg, arc, exec)
                    .map_err(|e| {
                        crate::p07ab!(
                            "P07AB_CRS unflushed body read obj={unflushed_obj} blk={blkid} failed: {e:?}"
                        );
                        e
                    })?;
                body.extend_from_slice(&chunk);
                blkid += 1;
            }
            for (m, word) in unflushed.iter_mut().enumerate() {
                *word = u64::from_le_bytes(
                    body[m * 8..m * 8 + 8]
                        .try_into()
                        .expect("8-byte slice from a len-checked body"),
                );
            }
        }
        // The C import invariant (`spa_ld_log_sm_metadata`): every metaslab
        // whose unflushed txg is non-zero must have a log at exactly that
        // txg — C fails the import (ENOENT) without it.
        for m in 0..count {
            let t = unflushed[m];
            if t != 0 && !logs.iter().any(|(lt, _)| *lt == t) {
                crate::p07ab!(
                    "P07AB_CRS invariant: metaslab {m} unflushed_txg={t} but no log at txg {t}"
                );
                return Err(Error::Corrupt);
            }
        }
        for (log_txg, log_obj) in &logs {
            let bonus = mos.bonus(*log_obj, arc, txg, exec).map_err(|e| {
                crate::p07ab!("P07AB_CRS log bonus read obj={log_obj} failed: {e:?}");
                e
            })?;
            let phys = SpaceMapPhys::from_bytes(&bonus).map_err(|e| {
                crate::p07ab!(
                    "P07AB_CRS log SpaceMapPhys obj={log_obj} bonus_len={} failed: {e:?}",
                    bonus.len()
                );
                e
            })?;
            let len = phys.smp_length as usize;
            if len == 0 {
                continue; // an empty log — C's no-op replay
            }
            let mut body = Vec::with_capacity(len);
            let mut blkid = 0u64;
            while body.len() < len {
                let chunk = mos.read(*log_obj, blkid, txg, arc, exec).map_err(|e| {
                    crate::p07ab!(
                        "P07AB_CRS log body read obj={log_obj} blk={blkid} failed: {e:?}"
                    );
                    e
                })?;
                body.extend_from_slice(&chunk);
                blkid += 1;
            }
            body.truncate(len);
            let entries: Vec<SpaceMapEntry> = decode_entries(&body)
                .into_iter()
                .filter_map(|de| match de {
                    DecodedEntry::Data(e) if e.run != 0 => Some(e),
                    _ => None, // debug pad words, zero runs
                })
                .collect();
            if entries.is_empty() {
                continue;
            }
            log_entries.push((*log_txg, entries));
            log_sm_objs.push(*log_obj);
        }
    }
    // 4) Replay onto the base maps (ascending txg, last write wins) and
    //    re-derive the group counters — onto the **primary** top's group
    //    (the data top's unflushed array is the one addressed; a clean C
    //    export has no logs at all — the no-op case).
    primary
        .replay_log_spacemaps(&unflushed, &log_entries)
        .map_err(|e| {
            crate::p07ab!("P07AB_CRS replay_log_spacemaps failed: {e:?}");
            e
        })?;
    // No front-unit reservation: the replica arrays store offsets +1 (a slot
    // of 0 is the "no replica" sentinel), so a live replica at asize 0 is
    // distinguishable from the sentinel and unit 0 is an ordinary allocable
    // unit — C's space map may legitimately leave it free (the O9 D2 pool)
    // and OX may legitimately allocate it.
    sb.set_c_space_multi(groups.into_iter().map(|(id,g)|(id,g,true)).collect());
    Ok((Box::new(sb), top_space_maps, log_sm_objs))
}

/// P3.2 (99.08): one decoded space map's C-replay verification (the
/// promoted `dbg_dump_c_replay` core — the P3.2 space-map invariant check):
/// the `SpaceMapPhys` header counters against the decoded body, and C's
/// `space_map_load_length(SM_FREE)` replay over `[0, map_units)` (start
/// all-free, ALLOC → remove from the free segments, FREE → add/merge — an
/// ALLOC outside the free segments is C's `"removing nonexistent segment"`
/// panic, `space_map.c`).
///
/// The P3.2 invariants a C `zpool import` must see after any OX free+sync
/// on an A→B pool (99.08 §2 P3.2):
///
/// - `replay_ok` — the `SM_FREE` replay passes (every ALLOC entry is fully
///   inside the free space when applied — a violation is the kernel-wedge
///   class this plan hunts);
/// - `smp_alloc_consistent` — `smp_alloc == sum(alloc runs) << ashift`
///   (C's `SM_ALLOC` length counter agrees with the body);
/// - `alloc_sorted_disjoint` — the ALLOC runs (in on-disk order) are sorted
///   + non-overlapping (no double-charge: two overlapping ALLOC runs would
///   make C's `smp_nalloc` diverge from the range tree on load).
///
/// The caller (the P3.2 test) additionally asserts `free_runs` is **empty**:
/// the on-disk form is C's delta log over an all-FREE base (free space is
/// implicit — the complement of the ALLOC runs), so a FREE entry in the body
/// would overflow `sm_size` and trip the `VERIFY` in C's
/// `space_map_load_callback` (the kernel-wedge class this plan hunts).
#[derive(Debug)]
#[cfg(not(feature = "no_std"))]
pub(super) struct VerifiedMap {
    /// The map's width in units (`1 << (ms_shift - ashift)`).
    pub map_units: u64,
    /// The decoded data entries (C's `space_map_load`'s entry list).
    pub entries: Vec<SpaceMapEntry>,
    /// The decoded ALLOC runs (`(offset, run)`, units) — the set C's
    /// `SM_ALLOC` length counts.
    pub alloc_runs: Vec<(u64, u64)>,
    /// The decoded FREE runs **merged** (sorted + non-overlapping), units.
    pub free_runs: Vec<(u64, u64)>,
    /// C's `space_map_load_length(SM_FREE)` replay never hit a missing
    /// segment (every ALLOC was fully inside the free space when applied).
    pub replay_ok: bool,
    /// `smp_alloc == sum(alloc_runs.run) << ashift` (C's `SM_ALLOC`
    /// length counter consistent with the body).
    pub smp_alloc_consistent: bool,
    /// The ALLOC runs (in on-disk order) are sorted + non-overlapping
    /// (no double-charge).
    pub alloc_sorted_disjoint: bool,
}

/// P3.2 (99.08): verify one decoded space map (bonus header + entry body)
/// against C's `space_map_load` / `space_map_load_length` invariants —
/// see [`VerifiedMap`].
#[cfg(not(feature = "no_std"))]
pub(super) fn verify_c_replay_map(
    phys: &SpaceMapPhys,
    body: &[u8],
    ashift: u64,
    ms_shift: u64,
) -> VerifiedMap {
    let map_units: u64 = 1u64 << (ms_shift.saturating_sub(ashift));
    let len = core::cmp::min(phys.smp_length as usize, body.len());
    let dec = decode_entries(&body[..len]);
    let mut entries = Vec::new();
    let mut alloc_runs = Vec::new();
    let mut free_runs = Vec::new();
    // C's `space_map_load_length(SM_FREE)` replay: start all-free, apply
    // the entries in on-disk order (ALLOC removes, FREE adds/merges).
    let mut free: Vec<(u64, u64)> = vec![(0, map_units)];
    let mut replay_ok = true;
    for de in dec.iter() {
        let DecodedEntry::Data(e) = de else {
            continue;
        };
        if e.run == 0 {
            continue;
        }
        let s = e.offset;
        let en = e.offset.saturating_add(e.run);
        entries.push(*e);
        if e.typ == MapType::Alloc {
            alloc_runs.push((s, e.run));
            if !replay_ok {
                continue;
            }
            let mut hit = false;
            for (fi, &(fs, fe)) in free.iter().enumerate() {
                if fs <= s && en <= fe {
                    hit = true;
                    let mut nf = Vec::with_capacity(free.len());
                    for (j, &(seg_s, seg_e)) in free.iter().enumerate() {
                        if j == fi {
                            if seg_s < s {
                                nf.push((seg_s, s));
                            }
                            if en < seg_e {
                                nf.push((en, seg_e));
                            }
                        } else {
                            nf.push((seg_s, seg_e));
                        }
                    }
                    free = nf;
                    break;
                }
            }
            if !hit {
                replay_ok = false;
            }
        } else {
            free_runs.push((s, e.run));
        }
    }
    // The merged free set (C's add/merge) — sorted + non-overlapping by
    // construction (the P3.2 "new FREE entries sorted + non-overlapping"
    // invariant's canonical form).
    let mut merged = free_runs;
    merged.sort_unstable();
    let mut co: Vec<(u64, u64)> = Vec::new();
    for (a, b) in merged {
        if let Some(last) = co.last_mut() {
            if last.1 >= a {
                last.1 = last.1.max(b);
                continue;
            }
        }
        co.push((a, b));
    }
    // C's `SM_ALLOC` length: `smp_alloc` (bytes) vs. the ALLOC run sum.
    let alloc_units: u64 = alloc_runs.iter().map(|&(_, r)| r).sum();
    let smp_alloc_consistent = phys.smp_alloc
        == alloc_units
            .checked_shl(ashift.min(63) as u32)
            .unwrap_or(u64::MAX);
    // The delta log's own consistency: the ALLOC runs (in on-disk order)
    // are sorted + non-overlapping (adjacent runs are fine; an overlap or an
    // out-of-order run is the double-charge class).
    let mut alloc_sorted_disjoint = true;
    for pair in alloc_runs.windows(2) {
        if pair[1].0 < pair[0].0.saturating_add(pair[0].1) {
            alloc_sorted_disjoint = false;
            break;
        }
    }
    VerifiedMap {
        map_units,
        entries,
        alloc_runs,
        free_runs: co,
        replay_ok,
        smp_alloc_consistent,
        alloc_sorted_disjoint,
    }
}

/// P3.2 (99.08): verify every non-zero space map in `entries` (the
/// `metaslab_array` body) against `fetched` (`map object → (phys, body)`,
/// C's `space_map_open` loads) — the P3.2 invariant set per metaslab.
#[cfg(not(feature = "no_std"))]
pub(super) fn verify_c_replay(
    entries: &[u64],
    fetched: &BTreeMap<u64, (SpaceMapPhys, Vec<u8>)>,
    ashift: u64,
    ms_shift: u64,
) -> Vec<VerifiedMap> {
    entries
        .iter()
        .filter(|&&o| o != 0)
        .filter_map(|&o| {
            fetched
                .get(&o)
                .map(|(phys, body)| verify_c_replay_map(phys, body, ashift, ms_shift))
        })
        .collect()
}

/// P07AB debug: dump each space map's raw entry words (the exact delta log C
/// replays) and C's `space_map_load_length(SM_FREE)` replay verdict (the
/// P3.2 [`verify_c_replay_map`] core, printed — the "overlapping ALLOC that
/// wedges the kernel" finder).
#[cfg(not(feature = "no_std"))]
pub(super) fn dbg_dump_c_replay(
    entries: &[u64],
    fetched: &BTreeMap<u64, (SpaceMapPhys, Vec<u8>)>,
    ashift: u64,
    ms_shift: u64,
) {
    let maps = verify_c_replay(entries, fetched, ashift, ms_shift);
    for (m, map) in maps.iter().enumerate() {
        crate::p07ab!("P07AB_RP ms={m} map_units={}", map.map_units);
        for (i, e) in map.entries.iter().enumerate() {
            let s = e.offset;
            let en = e.offset.saturating_add(e.run);
            let typ = if e.typ == MapType::Alloc {
                "ALLOC"
            } else {
                "FREE"
            };
            crate::p07ab!(
                "P07AB_RP   [{i}] {typ} unit=[{s},{en}) bytes=[0x{:x},0x{:x}) vdev={}",
                s << ashift,
                en << ashift,
                e.vdev
            );
        }
        if !map.replay_ok {
            crate::p07ab!(
                "P07AB_RP   *** C PANIC: SM_FREE replay hit an ALLOC outside the free segments (would be 'removing nonexistent segment')***"
            );
        }
        let alloc: Vec<String> = map
            .alloc_runs
            .iter()
            .map(|&(s, r)| format!("[{s},{})", s.saturating_add(r)))
            .collect();
        let free: Vec<String> = map
            .free_runs
            .iter()
            .map(|&(s, r)| format!("[{s},{})", s.saturating_add(r)))
            .collect();
        crate::p07ab!(
            "P07AB_RP   alloc_runs({})={} free_runs(merged, {})={}",
            map.alloc_runs.len(),
            alloc.join(","),
            map.free_runs.len(),
            free.join(",")
        );
        crate::p07ab!(
            "P07AB_RP   verdict: replay_ok={} smp_alloc_consistent={} alloc_sorted_disjoint={} free_entries_in_body={}",
            map.replay_ok,
            map.smp_alloc_consistent,
            map.alloc_sorted_disjoint,
            !map.free_runs.is_empty()
        );
    }
}

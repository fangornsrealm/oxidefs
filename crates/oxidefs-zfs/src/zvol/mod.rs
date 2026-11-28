//! # Layer 9 — ZVOL: the volume (block-device) dataset surface
//!
//! A **volume** is a dataset whose data is a raw byte range mapped onto DMU
//! blocks — a block device (dd / `losetup`), **not** a mounted filesystem
//! (PLAN_LAYER_08_09_zpl_zvol.md §4.5; FINDINGS_LAYER_09_zvol.md).
//!
//! A volume is a DSL dataset (type `volume`) plus one MOS data object
//! (`vol_obj`) whose dnode carries `dn_datablkszsec == volblocksize` and a
//! 16-byte bonus `{volsize, volblocksize}`; the data blocks of `vol_obj` are
//! the volume blocks. The props (`volsize` / `volblocksize`) are the
//! authoritative size source (FINDINGS D3). The data path is pure DMU — no
//! ZIL itx (PLAN §4.5).
//!
//! ## Public surface
//!
//! - **[`Volume`]** — an opened volume: [`Volume::create`] /
//!   [`Volume::open`] / [`Volume::read`] / [`Volume::write`] plus the
//!   `volsize` / `volblocksize` / `dsobj` / `volobj` / `used` accessors.
//! - **[`zvol_default_volblocksize`]** / **[`zvol_volsize_to_reservation`]**
//!   — the C `zfs create -V` sizing (the pool-default `volblocksize`
//!   and the create-time `refreservation`).
//! - **[`ZVOL_DEFAULT_VOLBLOCKSIZE`]** — OX's legacy engine default
//!   `volblocksize` (128 KiB; **not** the C default — see the constant).
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the buffers, `core` otherwise.

use alloc::string::String;
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult, Txg};

use crate::dmu::objset::Objset;
use crate::dsl::{DslPool, MOS_OBJSET_ID};

/// OX's legacy engine `volblocksize` default (128 KiB), kept for the
/// engine tests that pass it explicitly.
///
/// **Not the C default.** C `zfs create -V`'s default `volblocksize` is
/// pool-dependent — [`zvol_default_volblocksize`] over the pool's
/// `spa_max_alloc` (C `default_volblocksize`, cmd/zfs/zfs_main.c:987-1057:
/// the `ZVOL_DEFAULT_BLOCKSIZE` = 16 KiB floor, include/sys/fs/zfs.h:1437,
/// doubled while `2 * tgt <= max_alloc`, **never** clamped to the request
/// size). On every OX-constructible pool (file / disk / mirror / RAID-Z
/// tops, ashift ≤ 15) that floor is **16 KiB**.
pub const ZVOL_DEFAULT_VOLBLOCKSIZE: u64 = 128 * 1024;

/// The C `zfs create -V`'s default `volblocksize` for a pool (C
/// `default_volblocksize`, cmd/zfs/zfs_main.c:1024-1025):
///
/// ```c
/// uint64_t tgt_volblocksize = ZVOL_DEFAULT_BLOCKSIZE; /* 16384 */
/// while (tgt_volblocksize * 2 <= asize) /* asize = ZPOOL_CONFIG_MAX_ALLOC */
///		tgt_volblocksize *= 2;
/// ```
///
/// where `asize` is the pool's `spa_max_alloc` — the max over its top
/// vdevs of `vdev_get_min_alloc` (C `vdev_spa_set_alloc`, module/zfs/
/// vdev.c:1593/2422): `1 << ashift` for every top kind OX builds (file /
/// disk / mirror / RAID-Z all carry `vdev_op_min_alloc == NULL` in the
/// 2.4.4 ops tables — vdev_raidz.c:5489; only dRAID overrides, and OX
/// refuses dRAID). The request `size` is deliberately **not** an input:
/// C never clamps the block size to the size, and a sub-default request
/// (e.g. `4k` on a 4K pool) creates a 16 KiB volume.
///
/// `max_alloc` is the `1 << ashift` of the pool's largest top (pass the
/// max over tops, per C's `spa_max_alloc`).
#[must_use]
pub fn zvol_default_volblocksize(max_alloc: u64) -> u64 {
    let mut tgt: u64 = 16384; // ZVOL_DEFAULT_BLOCKSIZE (include/sys/fs/zfs.h:1437)
    loop {
        let doubled = tgt.saturating_mul(2);
        // Stop on the C `tgt * 2 <= max_alloc` test, or when doubling no
        // longer grows (saturation) — a pathological `max_alloc` must not
        // panic or spin.
        if doubled == tgt || doubled > max_alloc {
            break;
        }
        tgt = doubled;
    }
    tgt
}

/// The C `zvol_volsize_to_reservation` (lib/libzfs/libzfs_dataset.c:
/// 5590-5631) over the identity `volsize_from_vdevs` path (C
/// libzfs_dataset.c:5572 — the non-RAID-Z / non-dRAID tops):
/// `ncopies` copies of the volume data plus the dnode tree's metadata
/// blocks (7 L0-L6 dnodes, `DNODES_PER_LEVEL` = `1 << (17-7)` = 1024 per
/// indirect level — dnode.h:118, `SPA_DVAS_PER_BP` = 3 — spa.h:361, each
/// dnode sized at `1 << DN_MAX_INDBLKSHIFT` = 128 KiB — dnode.h:71).
///
/// `ncopies` is the dataset's `copies` (C defaults to 1; the C
/// create-time and `set volsize`-time recomputes both pass a props list
/// without `copies`, so they compute with `ncopies == 1`).
///
/// The C `volsize_from_vdevs` RAID-Z / dRAID scaling
/// (libzfs_dataset.c:5457-5570) is a documented delta: OX's RAID-Z pools
/// take the identity size.
#[must_use]
pub fn zvol_volsize_to_reservation(volsize: u64, volblocksize: u64, ncopies: u64) -> u64 {
    // C: `nblocks = volsize / volblocksize`.
    let mut nblocks = volsize / volblocksize;
    // C: `volsize = volsize_from_vdevs(zph, nblocks, volblocksize)` — the
    // identity `nblocks * blksize` for non-RAID-Z / dRAID tops.
    let mut volsize = nblocks * volblocksize;
    // C: start with the metadnode L0-L6, then the indirect levels.
    const DNODES_PER_LEVEL: u64 = 1 << 10; // 1 << (DN_MAX_INDBLKSHIFT - 7), dnode.h:118
    let mut numdb: u64 = 7;
    while nblocks > 1 {
        nblocks += DNODES_PER_LEVEL - 1;
        nblocks /= DNODES_PER_LEVEL;
        numdb += nblocks;
    }
    // C: `numdb *= MIN(SPA_DVAS_PER_BP, ncopies + 1)` (spa.h:361).
    numdb *= 3.min(ncopies + 1);
    // C: `volsize *= ncopies`.
    volsize *= ncopies;
    // C: `numdb *= 1ULL << DN_MAX_INDBLKSHIFT` (dnode.h:71).
    numdb = numdb << 17;
    volsize + numdb
}

/// One opened volume (C `zvol` + a `dsl_dataset` of type `volume`).
///
/// The volume's data is the MOS object [`Self::volobj`]: the dnode whose
/// `dblksz == volblocksize` blocks are the volume blocks. The props
/// (`volsize` / `volblocksize`) are the authoritative size source. Reads of
/// an unwritten (hole) block return `volblocksize` zeros (the C `zvol_read`
/// guarantee); a read or write past [`Self::volsize`] is rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    /// The volume's full name (C `ds_name`).
    name: String,
    /// The dataset object (C `ds_object`).
    dsobj: u64,
    /// The volume data object (the dnode that carries the volume blocks).
    volobj: u64,
    /// The volume's size in bytes (the reservation; a multiple of
    /// `volblocksize`).
    volsize: u64,
    /// The volume's DMU block size (C `dn_datablkszsec`).
    volblocksize: u64,
}

impl Volume {
    /// Create the volume and re-open it by name (the round-trip check that
    /// the dataset, the `vol_obj` link, and the props are durable).
    ///
    /// # Errors
    ///
    /// Propagates [`DslPool::create_volume`] and [`Self::open`].
    pub fn create(
        pool: &mut DslPool,
        name: &str,
        volsize: u64,
        volblocksize: u64,
        txg: Txg,
    ) -> OxideResult<Self> {
        let dsobj = pool.create_volume(name, volsize, volblocksize, txg)?;
        let vol = Self::open(pool, name)?;
        if vol.dsobj != dsobj {
            return Err(Error::Corrupt);
        }
        Ok(vol)
    }

    /// Open the volume `name` (C `zvol_open`): resolve it, refuse a
    /// filesystem dataset, and read back its size props.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::InvalidArgument`] — a malformed name, or the dataset is a
    ///   filesystem (`vol_obj == 0`);
    /// - [`Error::Corrupt`] — the `volsize` / `volblocksize` props lost their
    ///   values.
    pub fn open(pool: &DslPool, name: &str) -> OxideResult<Self> {
        let full_name = pool.resolve_name(name)?;
        let ds = pool
            .dataset_by_name(&full_name)
            .ok_or(Error::DatasetNotFound)?;
        if ds.vol_obj == 0 {
            return Err(Error::InvalidArgument);
        }
        let volsize = ds.props.get_integer("volsize")?;
        let volblocksize = ds.props.get_integer("volblocksize")?;
        if volsize == 0 || volblocksize == 0 {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            name: ds.name.clone(),
            dsobj: ds.dsobj,
            volobj: ds.vol_obj,
            volsize,
            volblocksize,
        })
    }

    // -- accessors ---------------------------------------------------------

    /// The volume's full name (C `ds_name`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The dataset object (C `ds_object`).
    #[must_use]
    pub const fn dsobj(&self) -> u64 {
        self.dsobj
    }

    /// The volume data object (the dnode that carries the volume blocks).
    #[must_use]
    pub const fn volobj(&self) -> u64 {
        self.volobj
    }

    /// The volume's size in bytes (the reservation).
    #[must_use]
    pub const fn volsize(&self) -> u64 {
        self.volsize
    }

    /// The volume's DMU block size (C `dn_datablkszsec`).
    #[must_use]
    pub const fn volblocksize(&self) -> u64 {
        self.volblocksize
    }

    /// The volume's used space (the dataset's `dd_used_bytes` — `volsize`
    /// from birth plus the blocks written on top).
    #[must_use]
    pub fn used(&self, pool: &DslPool) -> u64 {
        pool.dataset(self.dsobj).map(|d| d.prop_used()).unwrap_or(0)
    }

    // -- data (C `zvol_read` / `zvol_write`) -------------------------------

    /// Read `len` bytes at byte `offset` (C `zvol_read`): an unwritten block
    /// reads as `volblocksize` zeros (the C guarantee), and a read past the
    /// end is rejected.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `offset + len` exceeds
    ///   [`Self::volsize`];
    /// - [`Error::Corrupt`] — a block of the wrong size;
    /// - the mapped ZIO error on a read failure.
    pub fn read(&self, pool: &DslPool, offset: u64, len: u64, txg: Txg) -> OxideResult<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = offset.checked_add(len).ok_or(Error::InvalidArgument)?;
        if end > self.volsize {
            return Err(Error::InvalidArgument);
        }
        let blksz = self.volblocksize as usize;
        let first = offset / self.volblocksize;
        let last = (end - 1) / self.volblocksize;

        // The open→read→close dance over the pool's MOS (read-only, so no
        // superblock hand-off is needed).
        let mut mos = Objset::open(
            pool.sb().clone(),
            pool.arc(),
            MOS_OBJSET_ID,
            txg,
            pool.exec(),
        )?;
        let mut out = Vec::with_capacity(len as usize);
        for blkid in first..=last {
            let block = mos.read(self.volobj, blkid, txg, pool.arc(), pool.exec())?;
            if block.len() != blksz {
                return Err(Error::Corrupt);
            }
            let block_start = blkid * self.volblocksize;
            let start = (offset.max(block_start) - block_start) as usize;
            let stop = (end.min(block_start + self.volblocksize) - block_start) as usize;
            out.extend_from_slice(&block[start..stop]);
        }
        Ok(out)
    }

    /// Write `data` at byte `offset` (C `zvol_write`): a partial block is
    /// read-modify-write at the `volblocksize` boundary (DMU writes whole
    /// blocks), and a write past the end is rejected. The pool's superblock
    /// is refreshed with the advanced allocator cursor.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `offset + data.len()` exceeds
    ///   [`Self::volsize`];
    /// - [`Error::Corrupt`] — a block of the wrong size on the RMW read;
    /// - the mapped ZIO error on a read/write failure.
    pub fn write(
        &self,
        pool: &mut DslPool,
        offset: u64,
        data: Vec<u8>,
        txg: Txg,
    ) -> OxideResult<()> {
        if data.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(Error::InvalidArgument)?;
        if end > self.volsize {
            return Err(Error::InvalidArgument);
        }
        let blksz = self.volblocksize as usize;
        let first = offset / self.volblocksize;
        let last = (end - 1) / self.volblocksize;

        // The open→write→close dance over the pool's MOS; the refreshed
        // superblock (advanced cursor) is handed back so the pool's space
        // accounting stays in step with the durable state.
        let mut mos = Objset::open(
            pool.sb().clone(),
            pool.arc(),
            MOS_OBJSET_ID,
            txg,
            pool.exec(),
        )?;
        for blkid in first..=last {
            let block_start = blkid * self.volblocksize;
            // Where the new data lands: in this block (`data_start..data_stop`)
            // and in `data` (`src_start..src_stop`).
            let data_start = offset.max(block_start) - block_start;
            let data_stop = end.min(block_start + self.volblocksize) - block_start;
            let src_start = offset.max(block_start) - offset;
            let src_stop = end.min(block_start + self.volblocksize) - offset;
            let new_slice = &data[src_start as usize..src_stop as usize];

            let block = if data_start == 0 && data_stop as usize == blksz {
                // The write covers the whole block: no read needed.
                new_slice.to_vec()
            } else {
                // Read-modify-write: splice into the existing block (a hole
                // reads as `volblocksize` zeros).
                let mut block = mos.read(self.volobj, blkid, txg, pool.arc(), pool.exec())?;
                if block.len() != blksz {
                    return Err(Error::Corrupt);
                }
                block[data_start as usize..data_stop as usize].copy_from_slice(new_slice);
                block
            };
            mos.write(self.volobj, blkid, block, txg, pool.arc(), pool.exec())?;
        }
        pool.adopt_superblock(*mos.close());
        Ok(())
    }
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::arc::ArcCache;

    // -- C `zfs create -V` sizing (the pure-function pins) -----------------

    #[test]
    fn default_volblocksize_follows_c_spa_max_alloc() {
        // C `default_volblocksize`'s target loop (zfs_main.c:1024-1025):
        // `tgt = 16384; while (tgt * 2 <= asize) tgt *= 2`.
        assert_eq!(zvol_default_volblocksize(512), 16384, "512B-sector top");
        assert_eq!(zvol_default_volblocksize(4096), 16384, "4K-sector top");
        assert_eq!(zvol_default_volblocksize(8192), 16384);
        assert_eq!(
            zvol_default_volblocksize(16384),
            16384,
            "tgt*2 > asize stops"
        );
        assert_eq!(zvol_default_volblocksize(32768), 32768);
        assert_eq!(zvol_default_volblocksize(65536), 65536, "64K-sector top");
        // Overflow-safe: a pathological `max_alloc` cannot panic or spin.
        assert_eq!(zvol_default_volblocksize(1 << 62), 1 << 62);
        assert_eq!(zvol_default_volblocksize(u64::MAX), u64::MAX);
    }

    #[test]
    fn reservation_pins_c_300k_triple() {
        // The C-exact triple for `zfs create -V -s 300k` on a file-vdev
        // (512B/4K-sector) pool: `max_alloc` 512/4096 → `volblocksize`
        // 16384; `300k` = 307200 rounds **up** to `19 * 16384`; `ncopies == 1`.
        let volblocksize = zvol_default_volblocksize(4096);
        assert_eq!(volblocksize, 16384);
        let volsize = 307_200u64.div_ceil(volblocksize) * volblocksize;
        assert_eq!(volsize, 311_296);
        assert_eq!(
            zvol_volsize_to_reservation(volsize, volblocksize, 1),
            2_408_448,
            "311296 + 19 blocks: 7+1 dnodes x2 DVAs x128KiB = 2408448"
        );
    }

    #[test]
    fn reservation_math_matches_c_formula() {
        // Spot-check the formula against C's exact steps (libzfs_dataset.c:
        // 5614-5630) for a volume with two indirect levels.
        // volsize = 1025 * 16384 = 16_793_600 → nblocks = 1025 → level 1
        // (1025+1023)/1024 = 2 → level 2 (2+1023)/1024 = 1 → stop: numdb =
        // 7+2+1 = 10; x MIN(3, 2) = 20; x 128 KiB = 2_621_440; + data
        // 16_793_600 → 19_415_040.
        let volsize = 1025 * 16384;
        assert_eq!(zvol_volsize_to_reservation(volsize, 16384, 1), 19_415_040);
        // ncopies = 3 (C `copies=3`): data x3, DVAs MIN(3, 4) = 3 → numdb
        // 10 x 3 x 128 KiB = 3_932_160; 3 x 16_791_808 + 3_932_160.
        assert_eq!(
            zvol_volsize_to_reservation(volsize, 16384, 3),
            3 * volsize + 10 * 3 * (1 << 17)
        );
    }

    #[test]
    fn reservation_never_undercounts_a_whole_volume() {
        // A sub-block volume (1 block) still carries the full dnode tree.
        assert_eq!(
            zvol_volsize_to_reservation(16384, 16384, 1),
            16384 + 7 * 2 * (1 << 17)
        );
    }
    use crate::dsl::DslExecutor;
    use crate::io::zio::MockExecutor;
    use oxidefs_kernel::sync::{Arc, Mutex};

    const VDEV: u64 = 8 << 20; // 8 MiB
    const TXG: Txg = Txg::from_u64(1);

    fn arc() -> ArcCache {
        ArcCache::new(1 << 20)
    }

    /// The tests' entropy source (Component 4): a deterministic
    /// `SplitMixEntropy` fixture — the root dataset's `ds_guid` draw the
    /// create path makes is reproducible (C draws it from
    /// `random_get_pseudo_bytes`; the oracle masks the value).
    fn entropy() -> oxidefs_kernel::sync::Arc<dyn oxidefs_kernel::EntropySource> {
        oxidefs_kernel::entropy_arc(oxidefs_kernel::SplitMixEntropy::default())
    }

    /// A fresh pool over a shared in-memory vdev (so close/reopen re-reads
    /// the same durable state).
    fn shared_pool() -> (DslPool, Arc<Mutex<Vec<u8>>>) {
        let mem = Arc::new(Mutex::new(vec![0u8; VDEV as usize]));
        let pool = DslPool::create(
            "tank",
            VDEV,
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem.clone())),
            entropy(),
            TXG,
        )
        .expect("create pool");
        (pool, mem)
    }

    #[test]
    fn create_then_read_write_roundtrip() {
        let (mut pool, _mem) = shared_pool();
        let vol = Volume::create(&mut pool, "vol", 1 << 20, 64 * 1024, TXG).expect("create");
        assert_eq!(vol.volsize(), 1 << 20);
        assert_eq!(vol.volblocksize(), 64 * 1024);
        assert_eq!(vol.volobj(), vol.dsobj() + 1, "the C two-object layout");

        // A pattern that crosses two 64 KiB seams (RMW at each boundary).
        let offset: u64 = 60 * 1024;
        let len: u64 = 100 * 1024;
        let data: Vec<u8> = (0..len as usize).map(|i| (i % 251) as u8).collect();
        vol.write(&mut pool, offset, data.clone(), TXG)
            .expect("write");
        let back = vol.read(&pool, offset, len, TXG).expect("read");
        assert_eq!(back, data, "the round-trip is byte-equal across seams");
    }

    #[test]
    fn sparse_read_is_zeros() {
        let (mut pool, _mem) = shared_pool();
        let vol = Volume::create(&mut pool, "vol", 1 << 20, 64 * 1024, TXG).expect("create");
        // Write only the first block; the tail was never written.
        vol.write(&mut pool, 0, vec![0xAB; 64 * 1024], TXG)
            .expect("write");
        // A never-written tail block reads as zeros.
        let tail = vol.read(&pool, 128 * 1024, 64 * 1024, TXG).expect("read");
        assert_eq!(tail, vec![0u8; 64 * 1024], "a hole reads as zeros");
        // And the written block is still there.
        let head = vol.read(&pool, 0, 64 * 1024, TXG).expect("read");
        assert_eq!(head, vec![0xABu8; 64 * 1024]);
    }

    #[test]
    fn bounds_are_enforced() {
        let (mut pool, _mem) = shared_pool();
        let vol = Volume::create(&mut pool, "vol", 1 << 20, 64 * 1024, TXG).expect("create");
        // A read past the end.
        assert!(
            vol.read(&pool, (1 << 20) - 1, 2, TXG).is_err(),
            "a read past the end is rejected"
        );
        // A write past the end.
        assert!(
            vol.write(&mut pool, (1 << 20) - 1, vec![0u8; 2], TXG)
                .is_err(),
            "a write past the end is rejected"
        );
        // A zero-length write is a no-op (still valid).
        assert!(vol.write(&mut pool, 0, Vec::new(), TXG).is_ok());
    }

    #[test]
    fn open_rejects_a_filesystem() {
        let (mut pool, _mem) = shared_pool();
        // A plain filesystem dataset (not a volume).
        pool.create_dataset("fs", TXG).expect("create dataset");
        let err = Volume::open(&pool, "fs").expect_err("a filesystem is not a volume");
        assert!(matches!(err, Error::InvalidArgument), "{err:?}");
        // A missing dataset.
        assert!(
            matches!(Volume::open(&pool, "nope"), Err(Error::DatasetNotFound)),
            "a missing dataset is not found"
        );
    }

    #[test]
    fn close_reopen_keeps_volume_data() {
        let (mut pool, mem) = shared_pool();
        let vol = Volume::create(&mut pool, "vol", 1 << 20, 64 * 1024, TXG).expect("create");
        let offset: u64 = 100 * 1024;
        let len: u64 = 80 * 1024;
        let data: Vec<u8> = (0..len as usize).map(|i| (i ^ 0x5A) as u8).collect();
        vol.write(&mut pool, offset, data.clone(), TXG)
            .expect("write");
        let dsobj = vol.dsobj();
        let volobj = vol.volobj();

        // Close the pool (hand back the durable superblock) and re-open it.
        let _sb = pool.close();
        let pool2 = DslPool::open(
            "tank",
            arc(),
            DslExecutor::new(MockExecutor::with_memory(mem)),
            TXG,
            entropy(),
        )
        .expect("reopen");
        // The volume still resolves with the same link and size.
        let vol2 = Volume::open(&pool2, "vol").expect("the volume survives a reopen");
        assert_eq!(vol2.dsobj(), dsobj);
        assert_eq!(vol2.volobj(), volobj);
        assert_eq!(vol2.volsize(), 1 << 20);
        assert_eq!(vol2.volblocksize(), 64 * 1024);
        // The written data is intact.
        let back = vol2.read(&pool2, offset, len, TXG).expect("read");
        assert_eq!(back, data, "the data survives a close/reopen");
    }
}

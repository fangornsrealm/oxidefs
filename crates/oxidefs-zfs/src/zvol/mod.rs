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
//! - **[`ZVOL_DEFAULT_VOLBLOCKSIZE`]** — the C default `volblocksize`
//!   (128 KiB).
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the buffers, `core` otherwise.

use alloc::string::String;
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult, Txg};

use crate::dmu::objset::Objset;
use crate::dsl::{DslPool, MOS_OBJSET_ID};

/// The C default volume block size (`ZVOL_DEFAULT_VOLBLOCKSIZE`, 128 KiB).
pub const ZVOL_DEFAULT_VOLBLOCKSIZE: u64 = 128 * 1024;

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
        pool.adopt_superblock(mos.close());
        Ok(())
    }
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::arc::ArcCache;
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
            TXG, entropy())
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

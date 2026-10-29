// SPDX-License-Identifier: MIT OR Apache-2.0
//! Per-dataset objset open / close and mounting.

use super::*;

impl DslPool {
    /// Open `dsobj`'s **data objset** (C `dmu_objset_open` over the pool's
    /// `dp_map` entry, K9 G3.1): a B→A pool already has the record (created
    /// with the pool), so the open is direct; an A→B imported pool does not
    /// — the dataset's data objset lives only in the C root (`ds.ds_bp`), so
    /// its registry is built on demand ([`c_data_objset`]), the C-view slots
    /// are registered (per-dataset keying, [`DmuSuperblock::c_views`]), and
    /// the reusable offsets recorded before the open.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
    /// - [`Error::Corrupt`] — a hole `ds_bp`, or a bad data-objset root;
    /// - [`Error::NotSupported`] — a non-ZFS objset, or a meta-dnode shape
    ///   the walk does not cover;
    /// - the mapped ZIO / load error on a read failure.
    pub fn open_dataset_objset(&mut self, dsobj: u64, txg: Txg) -> OxideResult<Objset> {
        if self.sb.objsets.get(&dsobj).is_none() {
            let ds = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
            let bp = BlkPtr::from_raw(ds.ds.ds_bp);
            if bp.is_hole() {
                return Err(Error::Corrupt);
            }
            let (rec, c_views, offs) = c_data_objset(&self.arc, &self.exec, txg, dsobj, bp)?;
            self.sb.objsets.insert(dsobj, rec);
            self.sb.c_views.extend(c_views);
            self.data_offs.insert(dsobj, offs);
        }
        Objset::open(self.sb.clone(), &self.arc, dsobj, txg, &self.exec)
    }

    /// The read-only twin of [`Self::open_dataset_objset`] for a `&self`
    /// caller (K7 scrub traversal): the same record construction (a B→A
    /// dataset's data-objset record is built lazily — the pool superblock
    /// never carries it), but the record is installed on a **cloned**
    /// superblock, so the pool state is untouched (a scrub must not mark
    /// datasets dirty or re-pack).
    ///
    /// # Errors
    ///
    /// As [`Self::open_dataset_objset`].
    pub(crate) fn open_objset_for_scan(&self, id: u64, txg: Txg) -> OxideResult<Objset> {
        let mut sb = self.sb.clone();
        if sb.objsets.get(&id).is_none() {
            let ds = self.datasets.get(&id).ok_or(Error::DatasetNotFound)?;
            let bp = BlkPtr::from_raw(ds.ds.ds_bp);
            if bp.is_hole() {
                return Err(Error::Corrupt);
            }
            let (rec, c_views, _offs) = c_data_objset(&self.arc, &self.exec, txg, id, bp)?;
            sb.objsets.insert(id, rec);
            sb.c_views.extend(c_views);
        }
        Objset::open(sb, &self.arc, id, txg, &self.exec)
    }

    /// Close `dsobj`'s data objset and adopt its superblock (C
    /// `dmu_objset_close`'s hand-off, the [`Self::rewrite_mos_config`]
    /// pattern), marking the dataset's data objset dirty so the next
    /// [`Self::sync`] re-packs it into the C-visible dnode array
    /// ([`Self::assemble_data_root`]) — a dirty dataset is never durable
    /// until the pack has run (the records may sit in fresh raw homes a
    /// packed array does not yet reference).
    pub fn close_dataset_objset(&mut self, dsobj: u64, os: Objset) {
        self.sb = os.close();
        self.data_dirty.insert(dsobj);
    }

    /// Mount a C-layout ZPL dataset for the VFS data plane (K9 G3.3
    /// follow-up): register the data-objset's `c_views` in the pool
    /// superblock (an A→B import does not carry them), then hand a
    /// [`Zfs`] engine over the pool's sb + executor, so the front-end's
    /// C read/write translation (I2/I3) drives this in-pool dataset. The
    /// returned [`Zfs`] opens its own `Objset` over the same sb (the
    /// executor is shared, so its I/O reaches the pool's devices); when the
    /// front-end is done, [`Self::adopt_dataset_objset_sb`] the sb
    /// [`Zfs::close`] hands back and [`Self::sync`] (via the `Spa` sync) to
    /// re-pack the writes into the C-visible dnode array.
    ///
    /// # Errors
    ///
    /// As [`Self::open_dataset_objset`].
    pub fn zpl_mount_c(&mut self, dsobj: u64, txg: Txg) -> OxideResult<Zfs> {
        // Register the data-objset's `c_views` in `self.sb` (the returned
        // `Objset` is discarded — `Zfs::mount_c` opens its own over the
        // same sb, and the registry is what the write path keys off).
        self.open_dataset_objset(dsobj, txg)?;
        Zfs::mount_c(
            self.arc.clone(),
            self.exec.clone(),
            self.sb.clone(),
            dsobj,
            txg,
        )
    }

    /// Adopt the superblock a [`Zfs`] engine closed over this dataset's data
    /// objset (the [`Self::close_dataset_objset`] hand-off for an already-
    /// closed sb), marking the dataset dirty so the next [`Self::sync`] re-
    /// packs its records into the C-visible dnode array.
    pub fn adopt_dataset_objset_sb(&mut self, dsobj: u64, sb: DmuSuperblock) {
        self.sb = sb;
        self.data_dirty.insert(dsobj);
    }
}

// SPDX-License-Identifier: MIT OR Apache-2.0
//! Per-dataset objset open / close and mounting.

use alloc::collections::BTreeMap;
use oxidefs_kernel::fdio::FdIo;

use super::*;

use crate::dmu::sendrecv::{recv_into, RecvBegin, StreamReader};
use crate::resume::ResumeToken;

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
        Objset::open((*self.sb).clone(), &self.arc, dsobj, txg, &self.exec)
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
        let mut sb = (*self.sb).clone();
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
        // G-10: register the dataset's **explicit** `compression` policy on
        // the shared ARC so the write path (`dnode::sync_block`) compresses
        // its data blocks with it (C `dmu_write_policy` / `os->os_compress`,
        // set from the dataset's `ds_compress` at objset open). Only an
        // explicit algorithm (`lz4`, `gzip*`, `off`) is registered; the
        // Klara `on`/`inherit` default is left unregistered (→ the write
        // path's `Off` fallback = the pre-G-10 behavior), so an unconfigured
        // dataset is byte-for-byte unchanged.
        if let Some(algo) = self.dataset_compression_policy(dsobj) {
            self.arc.set_dataset_compress(dsobj, algo);
        }
        // G-10 (checksum side): register the dataset's **explicit**
        // `checksum` policy on the shared ARC so the write path
        // (`arc_write_replicas`) stamps its data blocks with it (C
        // `dmu_write_policy` / `os->os_checksum`, set from `ds_checksum` at
        // objset open, `dmu_objset.c:191`). Only an explicit algorithm
        // (`fletcher4`, `sha256`, `sha512`, `edonr`, `skein`, `blake3`,
        // `fletcher2`, `off`) is registered; `on` / `inherit` are left
        // unregistered (→ the write path's pool-default fletcher4 fallback =
        // the pre-G-10 behavior), so an unconfigured dataset is
        // byte-for-byte unchanged.
        if let Some(algo) = self.dataset_checksum_policy(dsobj) {
            self.arc.set_dataset_checksum(dsobj, algo);
        }
        Zfs::mount_c(
            self.arc.clone(),
            self.exec.clone(),
            (*self.sb).clone(),
            dsobj,
            txg,
        )
    }

    /// The dataset's **explicit** compression policy (G-10): resolve its
    /// `compression` property to a concrete [`ZioCompress`] the write path
    /// must use. Returns `None` for the `on` / `inherit` (the Klara default)
    /// or an unrecognized value — those keep the pre-G-10 behavior (a
    /// non-MOS block stays uncompressed). An explicit `off` is `Some(Off)`
    /// (equivalent to the fallback, but explicit).
    #[must_use]
    fn dataset_compression_policy(&self, dsobj: u64) -> Option<crate::compress::ZioCompress> {
        let ds = self.datasets.get(&dsobj)?;
        let value = match ds.props.get("compression") {
            Ok(crate::dsl::prop::DslPropValue::Str(s)) => s,
            _ => return None,
        };
        use crate::compress::ZioCompress as Z;
        // Only **lz4** has a real write transform in this build (`arc_write
        // _replicas` compresses `ZioCompress::Lz4` and stores as-is for every
        // other value), so an explicit `lz4` is the one that changes the
        // on-disk bytes; `off` is explicit (equivalent to the fallback).
        // `on` / `inherit` (the Klara default) and the not-yet-transformed
        // algorithms (gzip / zle) are left unregistered → the write path's
        // `Off` fallback (byte-for-byte the pre-G-10 behavior).
        Some(match value.as_str() {
            "lz4" => Z::Lz4,
            "off" => Z::Off,
            _ => return None,
        })
    }

    /// The dataset's **explicit** checksum policy (G-10, checksum side):
    /// resolve its `checksum` property to a concrete [`ZioChecksum`] the
    /// write path must stamp its data blocks with. Returns `None` for `on` /
    /// `inherit` (the pool default — kept unregistered so the write path's
    /// pool-default fletcher4 fallback applies, byte-for-byte the pre-G-10
    /// behavior) or an unrecognized value. The data-plane user-selectable
    /// algorithms (`fletcher2`, `fletcher4`, `sha256`, `sha512`, `skein`,
    /// `edonr`, `blake3`, `off`) resolve to their [`ZioChecksum`] (C
    /// `zio_checksum_select`; the read/verify pipeline in `arc/cksum.rs`
    /// implements all of them).
    #[must_use]
    fn dataset_checksum_policy(&self, dsobj: u64) -> Option<crate::chksum::ZioChecksum> {
        let ds = self.datasets.get(&dsobj)?;
        let value = match ds.props.get("checksum") {
            Ok(crate::dsl::prop::DslPropValue::Str(s)) => s,
            _ => return None,
        };
        let algo = crate::chksum::ZioChecksum::from_name(&value)?;
        // `on` / `inherit` are resolution markers, not concrete algorithms:
        // leave them unregistered so the write path applies the pool default
        // (fletcher4), byte-for-byte the pre-G-10 behavior for an
        // unconfigured dataset.
        if matches!(algo, crate::chksum::ZioChecksum::On | crate::chksum::ZioChecksum::Inherit) {
            return None;
        }
        Some(algo)
    }

    /// Adopt the superblock a [`Zfs`] engine closed over this dataset's data
    /// objset (the [`Self::close_dataset_objset`] hand-off for an already-
    /// Free every live object of `dsobj`'s data objset and return its
    /// blocks (data blocks + the raw record homes) to the pool's space
    /// allocator — the space-side close of the C `zfs destroy` /
    /// `dmu_objset_close` hand-off that [`Self::adopt_dataset_objset_sb`]
    /// performs for the durable state.
    ///
    /// A dataset written through the in-pool data plane (the FUSE `oxidefsd`
    /// mount: `ZplMount::commit` → [`Self::adopt_dataset_objset_sb`]) left its
    /// znodes / data blocks allocated inside `c_space`, but the adopted
    /// superblock is a standalone `DmuSuperblock` with `c_space = None` — the
    /// pool's allocator still charges them as used. This walk re-opens the
    /// objset over the adopted sb (same open the data plane used), frees each
    /// object (zeroing its dnode record in place, C `dnode_sync_free`), and
    /// clears the registry so the next [`Self::sync`] re-packs the now-empty
    /// dnode array into the MOS — the dataset reads back as an empty one
    /// after import, with its space accounted free.
    ///
    /// The object set comes from the **pre-adopt** record (`objsets.get(dsobj)`
    /// at this point still holds the open-time registry, which the adopt
    /// replaced wholesale): an in-pool dataset the data plane touched carries
    /// every znode it allocated (including object 0, the root znode); a
    /// C-created dataset that OX never mounted carries none (C owns those
    /// dnodes in its own dnode arrays) and the walk is a no-op — so it is
    /// safe to run unconditionally at dataset destroy.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — the dsobj is not a registered dataset;
    /// - the ZIO error on a record / data-block read or zero-write failure.
    pub fn free_dataset_objset_objects(&mut self, dsobj: u64, txg: Txg) -> OxideResult<()> {
        // The open-time registry: the record the `ZplMount` data plane opened
        // (captured on the dataset at open time, `open_dataset_objset`).
        // None = the data plane never opened this dataset's objset (a
        // C-created dataset OX did not mount) — a no-op, NOT an error
        // (the record reclaim has already removed the dataset from
        // `self.datasets`, so this must not `fail` on its absence).
        let objects: BTreeMap<u64, u64> = self
            .datasets
            .get(&dsobj)
            .and_then(|d| d.objset_registry.clone())
            .unwrap_or_default();
        if objects.is_empty() {
            return Ok(());
        }
        // Re-register the record on the pool's current superblock (the
        // record reclaim removed it; `Objset::open` requires it) with the
        // open-time registry. The adopted superblock (installed by the
        // caller just before this call) carries the objset's `c_space`, so
        // the frees below land in the right allocator.
        let rec = {
            let mut r = self
                .sb
                .objsets
                .get(&dsobj)
                .cloned()
                .unwrap_or_else(|| crate::dmu::space::ObjsetRecord::new(4096));
            r.objects = objects.clone();
            r
        };
        self.sb.objsets.insert(dsobj, rec);
        let mut os = Objset::open((*self.sb).clone(), &self.arc, dsobj, txg, &self.exec)?;
        for objid in objects.keys() {
            // The data blocks (born after `Txg::INITIAL`, so the birth gate
            // in `free_object_gated` releases them all — a destroyed dataset
            // has no earlier snapshot pinning them) go back to the
            // allocator. The record itself is NOT freed here: a C-view
            // record is a slot inside the shared dnode-array block (the
            // re-pack owns the array's lifecycle — freeing "512 bytes" there
            // would alias C's still-allocated array block), and a raw record's
            // home is the dataset's own structural region, which the record
            // reclaim (`free_dataset_new` step 2) returned wholesale. Zero
            // the slot in place (C `dnode_sync_free`'s `memset`) so a
            // re-hand-out slot skips C's `dnode_sync` first-alloc reset.
            os.free_object_gated(*objid, txg, Txg::INITIAL, &self.arc, &self.exec)?;
            if let Err(Error::NotFound) = os.sync_c_view_in_place(*objid, &[0u8; DNODE_BYTES as usize], &self.arc, txg, &self.exec)
            {
                // Not a C-view record (a B→A raw record) — the slot lives in
                // the dataset's own structural region, already returned by
                // the reclaim's wholesale free; nothing to zero.
            }
        }
        // Hand the closed superblock (its `space` advanced by the frees, the
        // record's object registry emptied by the frees) back to the pool —
        // the adopt replaced the sb wholesale, so the post-free state must
        // replace it wholesale again.
        self.adopt_superblock(*os.close());
        Ok(())
    }

    /// closed sb), marking the dataset dirty so the next [`Self::sync`] re-
    /// packs its records into the C-visible dnode array.
    pub fn adopt_dataset_objset_sb(&mut self, dsobj: u64, sb: DmuSuperblock) {
        self.sb = Box::new(sb);
        self.data_dirty.insert(dsobj);
    }

    /// Replay a receive stream's body (after the caller's [`recv_begin`])
    /// into `dsobj`'s **data objset** — C `dmu_recv`'s open →
    /// `dmu_recv_stream` → close, driven with the pool's own ARC and
    /// executor: the C-shape receive path needs this pool-level seam
    /// because a [`Zfs`] engine's receive is gated to A-layout datasets
    /// (and the pool's `arc` / `exec` are private to this type). The open
    /// / close dance is the [`Self::open_dataset_objset`] /
    /// [`Self::close_dataset_objset`] pair — the close adopts the dirty
    /// superblock, so the pool's next [`Self::sync`] re-packs the received
    /// records into the C-visible dnode array.
    ///
    /// # Arguments
    ///
    /// * `dsobj` — the target dataset (its data objset is the replay
    ///   target; C `drc_objset`'s `ds->ds_objset_id`).
    /// * `txg` — the transaction group the receive commits in.
    /// * `stream` — the codec, positioned just past the `DRR_BEGIN`
    ///   [`recv_begin`] consumed.
    /// * `begin` — the validated BEGIN (its flags and resume state seed the
    ///   receive).
    ///
    /// # Returns
    ///
    /// A `(result, resume_state)` pair — `result` is `Ok(())` when the
    /// body replayed to a clean `DRR_END` (or the mapped error), and
    /// `resume_state` the resumable-receive state reached, returned even
    /// on a truncated stream (as in [`recv_into`]).
    ///
    /// # Errors
    ///
    /// As [`Self::open_dataset_objset`] for the open, and as [`recv_into`]
    /// for the replay.
    pub fn recv_into_dataset<Io: FdIo>(
        &mut self,
        dsobj: u64,
        txg: Txg,
        stream: &mut StreamReader<Io>,
        begin: RecvBegin,
    ) -> (OxideResult<()>, Option<ResumeToken>) {
        let mut os = match self.open_dataset_objset(dsobj, txg) {
            Ok(os) => os,
            Err(e) => return (Err(e), None),
        };
        let (res, state) = recv_into(&mut os, &self.arc, txg, &self.exec, stream, begin);
        self.close_dataset_objset(dsobj, os);
        (res, state)
    }
}

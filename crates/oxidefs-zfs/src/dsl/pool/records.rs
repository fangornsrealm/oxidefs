// SPDX-License-Identifier: MIT OR Apache-2.0
//! Name ZAP operations and MOS record I/O.

use super::*;

impl DslPool {
    /// Read `len` raw bytes at `offset` (a raw physical read — the region is
    /// not a checksummed data block).
    pub(super) fn read_raw(&self, offset: u64, len: u64, txg: Txg) -> OxideResult<Vec<u8>> {
        let zio = zio_read_phys(txg, ZioPriority::SyncRead, offset, len);
        let err: ZioError = zio.execute(&self.exec);
        if !err.is_ok() {
            return Err(zio_err(err));
        }
        Ok(zio.data_slice())
    }

    /// Read one 512-byte dnode record verbatim from the vdev (a raw physical
    /// read — the dnode record is not a checksummed data block).
    pub(super) fn read_dnode_record(
        &self,
        offset: u64,
        txg: Txg,
    ) -> OxideResult<[u8; DNODE_MIN_SIZE]> {
        let bytes = self.read_raw(offset, DNODE_MIN_SIZE as u64, txg)?;
        if bytes.len() < DNODE_MIN_SIZE {
            return Err(Error::InvalidArgument);
        }
        let mut out = [0u8; DNODE_MIN_SIZE];
        out.copy_from_slice(&bytes[..DNODE_MIN_SIZE]);
        Ok(out)
    }

    /// Write one 512-byte dnode record verbatim to the vdev (a raw physical
    /// write — the dnode record is not a checksummed data block; the inverse
    /// of [`Self::read_dnode_record`]).
    ///
    /// # Errors
    ///
    /// The mapped ZIO error on a write failure.
    pub(super) fn write_dnode_record(
        &self,
        offset: u64,
        record: &[u8; DNODE_MIN_SIZE],
        txg: Txg,
    ) -> OxideResult<()> {
        let zio = zio_write_phys(txg, ZioPriority::SyncWrite, offset, DNODE_MIN_SIZE as u64);
        zio.set_data(record);
        let err: ZioError = zio.execute(&self.exec);
        if !err.is_ok() {
            return Err(zio_err(err));
        }
        Ok(())
    }

    /// Allocate-free write of a MOS root-layer block through the ARC (a
    /// Fletcher4-verified block of `size` bytes at each ditto replica, block
    /// `type_` and `level`), **LZ4-compressed** (C `os_compress = ON` → LZ4,
    /// `dmu_objset.c:648`) and stored at the C-exact stored size
    /// (`arc_write_replicas` → `lz4_stored_size`: round the compressed size up
    /// to the vdev alloc unit, zero the tail, fall back to uncompressed when
    /// it does not reach the 12.5% savings). Returns the final [`BlkPtr`]
    /// (DVAs in replica order, `asize` = the stored size; C `nv_dva` = the
    /// non-zero replica count).
    /// `dvas` must carry at least one live slot (slots carry the `offset + 1`
    /// encoding — a live replica at offset 0 is stored as `1`, and only
    /// `(0, 0)` means "no replica").
    pub(super) fn write_mos_block(
        &mut self,
        size: u64,
        dvas: [(u64, u64); 3],
        type_: u8,
        level: u8,
        zb: Zbookmark,
        data: &[u8],
        txg: Txg,
    ) -> OxideResult<BlkPtr> {
        self.write_arc_block(size, dvas, type_, level, zb, data, ZioCompress::Lz4, txg)
    }

    /// Allocate-free write of a MOS / dataset block through the ARC, stored
    /// **uncompressed** (C `ZIO_COMPRESS_OFF`): a dataset data block (C leaves
    /// a dataset at the pool default, `off`) or a small block that C stores
    /// uncompressed (a 512-byte record — its compressed size rounds up to the
    /// min alloc == the logical size, so `OFF`). The same write as
    /// [`Self::write_mos_block`] with the compression request `Off`.
    pub(super) fn write_plain_block(
        &mut self,
        size: u64,
        dvas: [(u64, u64); 3],
        type_: u8,
        level: u8,
        zb: Zbookmark,
        data: &[u8],
        txg: Txg,
    ) -> OxideResult<BlkPtr> {
        self.write_arc_block(size, dvas, type_, level, zb, data, ZioCompress::Off, txg)
    }

    /// The shared ARC block write (C `dbuf_write`) parameterized by the
    /// requested compression (C `dmu_write_policy` / `os_compress`): `Lz4`
    /// stores the C-exact `lz4_stored_size` (round the compressed size up to
    /// the vdev alloc unit, zero the tail, fall back to uncompressed when it
    /// does not reach the 12.5% savings — exactly as C does); `Off` stores
    /// uncompressed. Returns the final [`BlkPtr`] (DVAs in replica order,
    /// `asize` = the reservation for the — possibly compressed — stored size,
    /// identity for a single/leaf vdev; C `nv_dva` = the non-zero replica
    /// count). `dvas` must carry at least one live slot (the `offset + 1`
    /// encoding — a live replica at offset 0 is stored as `1`, and only
    /// `(0, 0)` means "no replica").
    pub(super) fn write_arc_block(
        &mut self,
        size: u64,
        dvas: [(u64, u64); 3],
        type_: u8,
        level: u8,
        zb: Zbookmark,
        data: &[u8],
        compress: ZioCompress,
        txg: Txg,
    ) -> OxideResult<BlkPtr> {
        // C `DVA_SET_ASIZE` (metaslab.c:5459) = the reservation:
        // `vdev_psize_to_asize(vd, stored)`, where `stored` is the
        // LZ4-compressed size (or `size` under the 12.5% fallback).
        // For a draid top this applies the draid 4/3 scale
        // (e.g. psize 512 → asize 2048 for ndata=3, groupwidth=4);
        // for a single/mirror top it is the identity.
        // The old code used `reserved_bytes(stored)` which only rounds to
        // the alloc unit and does not apply the draid scale — writing a
        // 1:1 asize into the blkptr DVA. C reads that asize to determine
        // how many bytes to pull from each leg on import, so a 1:1 asize
        // makes C read a different physical location than OX wrote →
        // garbage MOS root → `dmu_objset_ds(MOS) = NULL` → NULL-deref
        // in `zil_sync` → kernel oops.
        let stored = match compress {
            ZioCompress::Lz4 => lz4_stored_size(data).unwrap_or(size as usize) as u64,
            _ => size,
        };
        let asize = self.sb.psize_to_asize(stored);
        let bp = arc_write_replicas(
            zb,
            size,
            &dvas,
            type_,
            level,
            compress,
            false, // MOS / pool records are never encrypted (no dataset key)
            data,
            txg,
            &self.arc,
            &self.exec,
            asize,
        )?;
        Ok(*bp)
    }

    /// The next dataset `ds_guid` (C `random_get_pseudo_bytes(&guid, 8)`,
    /// dsl_dataset.c:1204): a non-zero 64-bit draw — the pool no longer hands
    /// out a monotonic counter (C draws each independently, and the parity
    /// oracle masks the value, so the draws are compared by shape, not order).
    pub fn next_guid(&self) -> u64 {
        draw_guid(&self.entropy)
    }

    /// Seed the wall-clock seconds the next dataset created on this pool
    /// stamps as its `ds_creation_time` (C `dsl_dataset_create`'s
    /// `gethrestime_sec()`, dsl_dataset.c:1208). The composition root calls
    /// this with `time.wallclock_ns() / 1_000_000_000` (the kernel-free
    /// no_std rule — the pool never touches `std::time` itself); see the
    /// [`Self::creation_clock`] field.
    pub fn set_now(&mut self, now: u64) {
        self.creation_clock = now;
    }

    // -- MOS helpers (the open→use→close dance) ----------------------------

    /// The next free MOS object id (C `dmu_objset_next_object(dp_mos)`, over
    /// the MOS object registry — in-memory only, no I/O).
    pub(super) fn mos_next_object(&self) -> u64 {
        self.sb
            .objsets
            .get(&MOS_OBJSET_ID)
            .map_or(1, |rec| rec.objects.keys().max().map_or(1, |m| m + 1))
    }

    /// Run `f` against the name ZAP (MOS object 1), refreshing the
    /// superblock with the ZAP's durable state when done (C: operations on
    /// `dp_names` run with the MOS held; the MVP's [`Zap`] owns its objset
    /// by value, so it is opened and closed around each use).
    pub(super) fn with_name_zap<R>(
        &mut self,
        txg: Txg,
        f: impl FnOnce(&mut Zap, &ZapIo<DslExecutor>) -> OxideResult<R>,
    ) -> OxideResult<R> {
        let io = ZapIo::new(txg, &self.arc, &self.exec);
        let mut zap = Zap::open((*self.sb).clone(), MOS_OBJSET_ID, NAME_ZAP_OBJ, &io)?;
        let r = f(&mut zap, &io)?;
        self.sb = zap.close();
        Ok(r)
    }

    /// Run `f` against the ZAP at MOS object `zap_obj` (the NEW-layout child
    /// maps), refreshing the superblock with the ZAP's durable state when
    /// done (same open→use→close dance as [`Self::with_name_zap`]).
    pub(super) fn with_zap<R>(
        &mut self,
        txg: Txg,
        zap_obj: u64,
        f: impl FnOnce(&mut Zap, &ZapIo<DslExecutor>) -> OxideResult<R>,
    ) -> OxideResult<R> {
        let io = ZapIo::new(txg, &self.arc, &self.exec);
        let mut zap = Zap::open((*self.sb).clone(), MOS_OBJSET_ID, zap_obj, &io)?;
        let r = f(&mut zap, &io)?;
        self.sb = zap.close();
        Ok(r)
    }

    /// C `dsl_prop_set_sync_impl` (dsl_prop.c:726) — the props-ZAP half of a
    /// property write: apply `source` to the dataset's props ZAP. C keeps
    /// the property values **only** in this ZAP (the dataset dnode bonus
    /// carries only the ZAP id — `dd_props_zapobj` for a head,
    /// `ds_props_obj` for a snapshot), so without this write a fresh open
    /// re-reads every property at its default (the O9 D2 persistence gap).
    ///
    /// The ZAP object is the head's `dd_props_zapobj` (C
    /// `dsl_dir_phys(dd)->dd_props_zapobj`), a snapshot's `ds_props_obj`
    /// (C `dsl_dataset_phys(ds)->ds_props_obj`; the MVP detects a snapshot
    /// by name — C's `ds_is_snapshot`). C's `zapobj == 0` early return: no
    /// props ZAP → nothing to write (C would `zap_create` one for a
    /// snapshot — the MVP skips the create; C's
    /// `zfs_valid_proplist` gates non-user props off snapshots anyway).
    ///
    /// Per-source effects (C `dsl_prop_set_sync_impl`'s switch, the
    /// non-`$iuv` branches — C's two `$iuv` specials,
    /// `snapdir=disabled` and `redundant_metadata=some|none`, ride the
    /// generic branch in the MVP, whose `Str` value model has no index
    /// table, a documented divergence):
    ///
    /// - **LOCAL** — `zap_remove(<name>$inherit)` (C tolerates ENOENT),
    ///   `zap_update(<name>, value)` (a registry integer as the 8-byte
    ///   little-endian value; a string value as C's NUL-terminated
    ///   `intsz=1` sequence, `dsl_props_set_sync_impl`'s
    ///   `intsz=1, numints=strlen+1`), then C `dsl_prop_set_iuv`'s generic
    ///   branch (`zap_remove(<name>$iuv)`, ENOENT tolerated);
    /// - **INHERITED** — `zap_remove(<name>)` + `zap_remove(<name>$iuv)`
    ///   (ENOENT tolerated), and — once the dataset has received properties
    ///   (C `dsl_prop_get_int_ds(ds, ZPROP_HAS_RECVD)`) — the
    ///   explicit-inherit marker `<name>$inherit` (C writes a throwaway 0);
    /// - **NONE** — `zap_remove(<name>)` + `zap_remove(<name>$inherit)`
    ///   (ENOENT tolerated).
    ///
    /// The write dirties the MOS (ZAP blocks / dnode array) — the
    /// C-visible MOS is re-packed at the next sync (K4, `mos_dirty`).
    ///
    /// An OLD-layout pool is a no-op (its properties live inline in the
    /// dataset's block 0, which the caller's [`Self::write_dataset`]
    /// persists).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
    /// - [`Error::Internal`] — `Local` without a value;
    /// - the mapped ZAP error.
    pub fn write_prop_zap(
        &mut self,
        dsobj: u64,
        name: &str,
        source: PropZapSource,
        value: Option<DslPropValue>,
        txg: Txg,
    ) -> OxideResult<()> {
        if self.layout != DslLayout::New {
            return Ok(());
        }
        let (zapobj, hasrecvd) = {
            let ds = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
            let zapobj = if ds.name.contains('@') {
                // A snapshot (the C `ds_is_snapshot` proxy; C stores its
                // props in `ds_props_obj`, not the dir's ZAP).
                ds.ds.ds_props_obj
            } else {
                ds.dd.dd_props_zapobj
            };
            (zapobj, ds.props.hasrecvd())
        };
        // C: "If we are removing objects from a non-existent ZAP just
        // return" (the snapshot `zap_create` is the MVP gap above).
        if zapobj == 0 {
            return Ok(());
        }
        match source {
            PropZapSource::Local => {
                let value = value.ok_or(Error::Internal)?;
                self.with_zap(txg, zapobj, |zap, io| {
                    let inherit = format!("{name}{INHERIT_SUFFIX}");
                    zap_remove_tolerant(zap, io, inherit.as_bytes())?;
                    match value {
                        DslPropValue::Int(v) => zap.update(name.as_bytes(), v, io),
                        DslPropValue::Str(s) => {
                            // C `dsl_props_set_sync_impl`'s string branch:
                            // `intsz=1, numints=strlen+1` (NUL-terminated).
                            let mut bytes = s.into_bytes();
                            bytes.push(0);
                            zap.update_raw(name.as_bytes(), &bytes, 1, bytes.len() as u64, io)
                        }
                    }?;
                    let iuv = format!("{name}{IUV_SUFFIX}");
                    zap_remove_tolerant(zap, io, iuv.as_bytes())
                })?
            }
            PropZapSource::Inherited => {
                self.with_zap(txg, zapobj, |zap, io| {
                    zap_remove_tolerant(zap, io, name.as_bytes())?;
                    let iuv = format!("{name}{IUV_SUFFIX}");
                    zap_remove_tolerant(zap, io, iuv.as_bytes())?;
                    if hasrecvd {
                        // C: the explicit-inherit marker (a throwaway 0).
                        let inherit = format!("{name}{INHERIT_SUFFIX}");
                        return zap.update(inherit.as_bytes(), 0, io);
                    }
                    Ok(())
                })?
            }
            PropZapSource::None => self.with_zap(txg, zapobj, |zap, io| {
                zap_remove_tolerant(zap, io, name.as_bytes())?;
                let inherit = format!("{name}{INHERIT_SUFFIX}");
                zap_remove_tolerant(zap, io, inherit.as_bytes())
            })?,
        };
        // The ZAP write dirtied the MOS (dnode array / blocks): refresh the
        // C-visible MOS at the next sync (K4).
        self.mos_dirty = true;
        Ok(())
    }

    /// C `dsl_dataset_user_hold_sync` (dsl_userhold.c) — the userref-link
    /// half of a hold (the NEW-layout counterpart of the OLD layout's
    /// inline holds in block 0): add `tag → userref dnode id` to the
    /// dataset's `ds_userrefs_obj` ZAP (`DMU_OT_USERREFS`), the userref
    /// dnode carrying the 128-byte `dsl_userref_phys_t` bonus with
    /// `dr_time`. The dataset dnode bonus gets the ZAP id — persisted by
    /// the caller's [`Self::write_dataset`] (the same bonus-refresh dance
    /// as the props ZAP id, C `dsl_dataset_user_hold_sync`'s `zap_create`
    /// + `ds_phys` update).
    ///
    /// An OLD-layout pool is a no-op (its holds live inline in the
    /// dataset's block 0, which the caller's [`Self::write_dataset`]
    /// persists).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
    /// - the mapped ZIO error on a write failure.
    pub fn user_hold_zap(&mut self, dsobj: u64, tag: &str, time: u64, txg: Txg) -> OxideResult<()> {
        if self.layout != DslLayout::New {
            return Ok(());
        }
        let (zapobj, userref) = if self
            .datasets
            .get(&dsobj)
            .ok_or(Error::DatasetNotFound)?
            .ds
            .ds_userrefs_obj
            == 0
        {
            // First hold on this dataset: create the `ds_userrefs_obj` ZAP
            // (type 41, micro-ZAP block 0) and the userref entry object
            // (type 41, `dr_time` bonus) — C `dsl_dataset_user_hold_sync`'s
            // `zap_create(dp_mos, ...)` + the userref dnode alloc.
            let mut mos = Objset::open(
                (*self.sb).clone(),
                &self.arc,
                MOS_OBJSET_ID,
                txg,
                &self.exec,
            )?;
            let zapobj = mos.next_object();
            mos.create_object(
                zapobj,
                MOS_BLOCKSIZE,
                ot::USERREFS,
                ot::NONE,
                &[],
                txg,
                &self.exec,
            )?;
            mos.write(
                zapobj,
                0,
                zap_block0(MOS_BLOCKSIZE, draw_zap_salt(&self.entropy)),
                txg,
                &self.arc,
                &self.exec,
            )?;
            let userref = mos.next_object();
            mos.create_object(
                userref,
                MOS_BLOCKSIZE,
                ot::USERREFS,
                ot::USERREFS,
                &dsl_userref_bonus(time),
                txg,
                &self.exec,
            )?;
            self.sb = mos.close();
            (zapobj, userref)
        } else {
            let zapobj = self
                .datasets
                .get(&dsobj)
                .ok_or(Error::DatasetNotFound)?
                .ds
                .ds_userrefs_obj;
            let userref = {
                let mut mos = Objset::open(
                    (*self.sb).clone(),
                    &self.arc,
                    MOS_OBJSET_ID,
                    txg,
                    &self.exec,
                )?;
                let userref = mos.next_object();
                mos.create_object(
                    userref,
                    MOS_BLOCKSIZE,
                    ot::USERREFS,
                    ot::USERREFS,
                    &dsl_userref_bonus(time),
                    txg,
                    &self.exec,
                )?;
                self.sb = mos.close();
                userref
            };
            (zapobj, userref)
        };
        // Stamp the ZAP id on the dataset record (in memory; the caller's
        // `write_dataset` persists the bonus — order matters: this runs
        // before it).
        self.datasets
            .get_mut(&dsobj)
            .expect("checked")
            .ds
            .ds_userrefs_obj = zapobj;
        // `tag → userref id` in the userref ZAP (C `zap_add(ds->ds_userrefs,
        // tag, ...)` — the ZAP value is the userref dnode id, not the time;
        // C reads the time from the entry dnode's bonus).
        self.with_zap(txg, zapobj, |zap, io| {
            zap.update(tag.as_bytes(), userref, io)
        })?;
        Ok(())
    }

    /// C `dsl_dataset_user_release_sync` (dsl_userhold.c) — the
    /// userref-link half of a release: remove `tag` from the dataset's
    /// `ds_userrefs_obj` ZAP and free the userref entry dnode (C
    /// `dmu_object_free`; the ZAP itself is kept, like C — C only
    /// `zap_remove`s the entry). ENOENT on the entry is tolerated (the
    /// in-memory check already ran).
    ///
    /// An OLD-layout pool is a no-op (its holds live inline in the
    /// dataset's block 0, which the caller's [`Self::write_dataset`]
    /// persists).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
    /// - the mapped ZIO error on a read / write failure.
    pub fn user_release_zap(&mut self, dsobj: u64, tag: &str, txg: Txg) -> OxideResult<()> {
        if self.layout != DslLayout::New {
            return Ok(());
        }
        let zapobj = self
            .datasets
            .get(&dsobj)
            .ok_or(Error::DatasetNotFound)?
            .ds
            .ds_userrefs_obj;
        if zapobj == 0 {
            return Ok(());
        }
        let userref = self.with_zap(txg, zapobj, |zap, io| {
            match zap.lookup(tag.as_bytes(), io) {
                Ok(v) => Ok(v),
                Err(Error::NotFound) => Ok(0),
                Err(e) => Err(e),
            }
        })?;
        if userref == 0 {
            return Ok(());
        }
        self.with_zap(txg, zapobj, |zap, io| {
            zap_remove_tolerant(zap, io, tag.as_bytes())
        })?;
        // Free the userref entry dnode (C `dmu_object_free`). The dnode
        // array changes: refresh the C-visible MOS at the next sync (K4).
        let mut mos = Objset::open(
            (*self.sb).clone(),
            &self.arc,
            MOS_OBJSET_ID,
            txg,
            &self.exec,
        )?;
        mos.free_object(userref, txg, &self.arc, &self.exec)?;
        self.sb = mos.close();
        self.mos_dirty = true;
        Ok(())
    }

    /// The dsobj for `name`, if registered (C `dsl_dataset_name_search`
    /// over `dp_names`). Part of the name-map trio (`name_add` / `name_lookup`
    /// / `name_remove`); exercised by the unit tests (the pool's runtime paths
    /// walk the map via the cursor or the in-memory registry).
    #[allow(dead_code)]
    pub(super) fn name_lookup(&mut self, name: &str, txg: Txg) -> OxideResult<Option<u64>> {
        self.with_name_zap(txg, |zap, io| match zap.lookup(name.as_bytes(), io) {
            Ok(dsobj) => Ok(Some(dsobj)),
            Err(Error::NotFound) => Ok(None),
            Err(e) => Err(e),
        })
    }

    /// Register `name` → `dsobj` (C `zap_add` on `dp_names`).
    pub(crate) fn name_add(&mut self, name: &str, dsobj: u64, txg: Txg) -> OxideResult<()> {
        self.with_name_zap(txg, |zap, io| zap.add(name.as_bytes(), dsobj, io))
    }

    /// Remove `name` from the map (C `zap_remove` on `dp_names`).
    pub(crate) fn name_remove(&mut self, name: &str, txg: Txg) -> OxideResult<()> {
        self.with_name_zap(txg, |zap, io| zap.remove(name.as_bytes(), io))
    }

    /// Persist the dataset's record (C: the dataset's dnode sync through the
    /// MOS). Layout-aware:
    ///
    /// - **OLD layout** — the record is the object's block 0 (the combined
    ///   header + props + holds + snaps + deadlist); write it.
    /// - **NEW layout** — the record is the dnode **bonus** (C
    ///   `dsl_dataset_phys_t` on the dataset object, `dsl_dir_phys_t` on its
    ///   dir object); rewrite both bonuses (the in-memory `props` /
    ///   `userholds` / `snapnames` / `deadlist` live in their own ZAP objects,
    ///   written separately — only the two phys records are refreshed here).
    ///   The dataset's resume state (or its absence) is refreshed in the pool
    ///   dir's `resume_token_<dsobj>` key (C-invisible — C never reads such a
    ///   key; the token names its own target, as C's resume tokens do), the
    ///   NEW-layout counterpart of the OLD layout's block-0 extras (which
    ///   `header_bytes` carries, so that branch is untouched).
    ///
    /// A bonus rewrite mutates the MOS dnode array, so the C-visible MOS must
    /// be re-packed at the next sync (K4, C `spa_sync`'s `ub_rootbp` refresh).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
    /// - the mapped ZIO error on a write failure.
    pub fn write_dataset(&mut self, dsobj: u64, txg: Txg) -> OxideResult<()> {
        // The 2026-12-20 double-fault class (8 KiB kernel stack, no guard
        // page): this body's callee chain
        // (`Objset::open → Dnode::dnode_sync → ArcCache::commit →
        // ArcCache read/write` — 3.6 KiB of real, single-execution-path
        // depth) plus the caller's stack (the ioctl `dispatch →
        // destroy_dataset → free_dataset` frames, ~6 KiB) exceeds the 8 KiB
        // stack. `write_dataset` is the **shared leaf** every over-budget
        // chain (ioctl destroy, create, open, sync) passes through, so this
        // one dispatch fixes them all: the body runs on a **deep-worker**'s
        // fresh 8 KiB stack (the `spa_zio_taskq` equivalent — the MOS I/O
        // leaf), and the caller's stack only pays the dispatch + wait frame.
        //
        // Dispatch to the **deep** pool (16 workers), not the sync pool (1
        // worker): `write_dataset` is itself called *from* the sync worker
        // (via `Spa::sync` → `DslPool::sync`) and *from* deep workers
        // (create/open), so it must find a free worker on a different pool.
        // The deep pool's 16 workers guarantee one (the realistic
        // concurrent depth is ~4). Verified: the body never re-dispatches
        // (no `run_deep_raw` / `run_sync_raw` call), so no self-deadlock.
        use oxidefs_kernel::deep as oxdeep;

        let args = Box::new(WriteDatasetArgs {
            pool: self as *mut DslPool,
            dsobj,
            txg,
        });
        let args_raw = Box::into_raw(args) as *mut core::ffi::c_void;

        let result_ptr = oxdeep::run_deep_raw(write_dataset_deep_fn, args_raw);
        let result_ptr = result_ptr as usize;
        if result_ptr & 1 != 0 {
            // Err: reconstruct the `Box<Error>` (clear the tag bit).
            let e_ptr = (result_ptr & !1) as *mut Error;
            let e = unsafe { *Box::from_raw(e_ptr) };
            Err(e)
        } else if result_ptr == 0 {
            Ok(())
        } else {
            // Defensive: a trampoline bug (untagged non-null pointer).
            Err(Error::Io)
        }
    }

    /// The deep `write_dataset` body (C `dsl_dataset_sync` → the MOS bonus /
    /// record write). Runs on a deep worker's fresh 8 KiB kernel stack in
    /// the kernel build (via `write_dataset`'s dispatch); inline in the
    /// host build (the tests' no-op contract, R7). Byte-for-byte the sync
    /// logic that used to live inline in `write_dataset` — the refactor is
    /// dispatch-only.
    ///
    /// `pub(super)` so the trampoline (a sibling free fn in this module) can
    /// call it.
    pub(super) fn write_dataset_inner(
        self: &mut DslPool,
        dsobj: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        if self.layout == DslLayout::New {
            let (ds_bytes, dd_bytes, dir_obj, resume) = {
                let ds = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
                (
                    ds.ds.to_bytes(),
                    ds.dd.to_bytes(),
                    ds.ds.ds_dir_obj,
                    ds.resume_state
                        .as_ref()
                        .map(crate::resume::ResumeToken::encode),
                )
            };
            let mut mos = Objset::open(
                (*self.sb).clone(),
                &self.arc,
                MOS_OBJSET_ID,
                txg,
                &self.exec,
            )?;
            mos.set_bonus(dsobj, &ds_bytes, &self.arc, txg, &self.exec)?;
            mos.set_bonus(dir_obj, &dd_bytes, &self.arc, txg, &self.exec)?;
            // The dnode array carries the bonus: refresh the C-visible MOS at
            // the next sync (K4), per the `rewrite_mos_config` precedent.
            self.mos_dirty = true;
            self.sb = mos.close();
            // The dataset's resume state (or its absence) in the pool dir
            // (see the doc above: C-invisible, the NEW-layout half of the
            // record's receive state).
            let key = format!("resume_token_{dsobj}").into_bytes();
            self.with_name_zap(txg, |zap, io| match resume.as_ref() {
                Some(enc) => {
                    zap.update_raw(key.as_slice(), enc.as_bytes(), 1, enc.len() as u64, io)
                }
                None => zap_remove_tolerant(zap, io, key.as_slice()),
            })?;
            return Ok(());
        }
        let block = {
            let ds = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
            ds.header_bytes()
        };
        let mut mos = Objset::open(
            (*self.sb).clone(),
            &self.arc,
            MOS_OBJSET_ID,
            txg,
            &self.exec,
        )?;
        mos.write(dsobj, 0, block, txg, &self.arc, &self.exec)?;
        self.sb = mos.close();
        Ok(())
    }

    // -- dataset create / destroy (C `dsl_dataset_create` / `_destroy`) ----
}

/// C `zap_remove` with the ENOENT tolerance of
/// `dsl_prop_set_sync_impl` (C's `ASSERT(err == 0 || err == ENOENT)`
/// on every removal in the switch).
pub(super) fn zap_remove_tolerant(
    zap: &mut Zap,
    io: &ZapIo<DslExecutor>,
    name: &[u8],
) -> OxideResult<()> {
    match zap.remove(name, io) {
        Ok(()) => Ok(()),
        Err(Error::NotFound) => Ok(()),
        Err(e) => Err(e),
    }
}

// ─────────────────────────────────────────────────────────────────────
// The `write_dataset` deep-worker trampoline (the 2026-12-20 stack-frame
// fix, the `spa_zio_taskq` equivalent — the MOS I/O leaf).
//
// The host build runs this inline (the tests' no-op contract, R7) — the
// trampoline body is identical in both builds; only the dispatch differs
// (`run_deep_raw` is a no-op in the host build).
// ─────────────────────────────────────────────────────────────────────

/// The heap-resident `WriteDatasetArgs` the deep-worker trampoline
/// reconstructs its `&mut DslPool` / `dsobj` / `txg` from (R6: a named,
/// heap-resident context, no closure).
///
/// `pool: *mut DslPool` — the caller holds `&mut self` for the whole
/// dispatch (unique access; the `UserPinGuard` at the ioctl entry pins
/// the module for the whole ioctl, so `rmmod` cannot free it
/// mid-dispatch). `DslPool: Send` is asserted by the compiler at the
/// `run_deep_raw` call site. `dsobj` / `txg` are copies.
struct WriteDatasetArgs {
    pool: *mut DslPool,
    dsobj: u64,
    txg: Txg,
}

/// The trampoline (R6: a *named* fn, no captures). Reconstructs the
/// `WriteDatasetArgs`, calls `DslPool::write_dataset_inner`,
/// heap-allocates the `Error` on failure (bit 0 set), drops the
/// `WriteDatasetArgs` box, and returns the result pointer (the same
/// Ok/Err encoding as `open_deep_fn`).
///
/// # Safety
///
/// - `arg` must be a valid `*mut WriteDatasetArgs` (the caller's
///   `Box<WriteDatasetArgs>`).
/// - `WriteDatasetArgs.pool` must point to a valid `DslPool` the caller
///   holds `&mut` access to (unique — no other thread can use the pool
///   mid-write).
extern "C" fn write_dataset_deep_fn(arg: *mut core::ffi::c_void) -> isize {
    // SAFETY: see `write_dataset_deep_fn`'s caller (`DslPool::write_dataset`
    // dispatch site): `arg` is a valid `Box<WriteDatasetArgs>` with unique
    // `&mut DslPool` access held for the whole dispatch.
    unsafe {
        let args: Box<WriteDatasetArgs> =
            Box::from_raw(arg as *mut WriteDatasetArgs);
        let pool = &mut *args.pool;
        let result = pool.write_dataset_inner(args.dsobj, args.txg);
        drop(args);
        match result {
            Ok(()) => 0,
            Err(e) => {
                let e_box = Box::new(e);
                (Box::into_raw(e_box) as isize) | 1
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Layout constants
// ─────────────────────────────────────────────────────────────────────

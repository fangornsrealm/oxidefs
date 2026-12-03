// SPDX-License-Identifier: MIT OR Apache-2.0
//! Dataset verbs (create / destroy / snapshot / clone / hold / rename / send / receive / volume).

use super::*;

/// A dataset record being destroyed, with the data-plane facts needed to
/// release its objects (K5 I2).
struct DestroyCandidate {
    /// The dataset's full name.
    full: String,
    /// The clone's origin snapshot's creation txg (the birth gate for
    /// releasing its own objects), or [`Txg::INITIAL`] for a non-clone.
    origin_txg: Txg,
}

impl Pool {
    /// Create a filesystem dataset (C `zfs create <pool>/<name>`).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::AlreadyExists`] — the dataset exists (C `cannot create
    ///   '{name}': dataset already exists`);
    /// - [`Error::DatasetNotFound`] — the parent does not (C `cannot
    ///   create '{name}': could not find parent dataset`).
    pub fn create_dataset(&mut self, name: &str, txg: Txg) -> OxideResult<()> {
        self.pool.create_dataset(name, txg)
    }

    /// Create an **encrypted** filesystem dataset (C `zfs create
    /// -o encryption=<cipher>`): the dataset record plus the wrapped key
    /// bundle (the hidden `keydata` property) generated under the caller's
    /// raw root key (always 32 bytes — `WRAPPING_KEY_LEN`; the AES core is
    /// always AES-256, the cipher selects only the CCM/GCM mode).
    ///
    /// # Errors
    ///
    /// As [`Self::create_dataset`], plus [`Error::InvalidArgument`] for a
    /// non-cipher `crypt` or a mis-sized root key.
    pub fn create_dataset_crypt(
        &mut self,
        name: &str,
        crypt: ZioCrypt,
        root_key: &[u8],
        txg: Txg,
    ) -> OxideResult<()> {
        self.pool.create_dataset_crypt(name, crypt, root_key, txg)
    }

    /// Destroy a dataset (C `zfs destroy <pool>/<name>`).
    ///
    /// The destroyed dataset's data plane is cleaned up too (K5 I2, the
    /// shared-objset model): its descriptor's objects are released
    /// birth-gated on the holder (the blocks a surviving snapshot / clone
    /// still references are deliberately leaked, never corrupted), its
    /// descriptor is removed, and an owned vdev file is removed once the
    /// holder is unreferenced (a shared holder that still carries other
    /// live datasets' objects is kept).
    ///
    /// # Errors
    ///
    /// - [`Error::NotPermitted`] — the pool root (C `cannot destroy
    ///   '{name}': cannot destroy the pool root`);
    /// - [`Error::TemporarilyUnavailable`] — a user hold, or children
    ///   without `recursive` (C `cannot destroy '{name}': dataset is
    ///   busy`);
    /// - [`Error::DatasetNotFound`] — no such dataset.
    ///
    /// `defer` (C `zfs destroy -d`, snapshot-only) is not refused by the
    /// hold / clone gates: C `dsl_destroy.c:323-333` *parks* a held or
    /// cloned snapshot (record survives, `DS_FLAG_DEFER_DESTROY`) — see
    /// [`DslPool::destroy_one_snap`]'s deferred path; a parked snapshot's
    /// data plane survives with its record (its objects are still
    /// referenced, its cleanup is skipped by the record-gone check).
    pub fn destroy_dataset(
        &mut self,
        name: &str,
        txg: Txg,
        recursive: bool,
        defer: bool,
    ) -> OxideResult<()> {
        // The data-plane cleanup candidates (record names) are captured
        // before the registry records go (NLL).
        let candidates = self.destroy_candidates(name, recursive)?;
        self.pool.destroy_dataset(name, txg, recursive, defer)?;
        for c in candidates {
            // Only clean datasets whose records actually went (a deferred /
            // parked snapshot survives — so do its objects and descriptor).
            if self.pool.dataset_by_name(&c.full).is_some() {
                continue;
            }
            self.cleanup_destroyed(&c, txg);
        }
        Ok(())
    }

    /// The data-plane cleanup candidates of a destroy (K5 I2): the requested
    /// head, and for `recursive` — every descendant filesystem and each
    /// node's snapshots (the children first, then the head's own snapshots,
    /// and the requested head **last** — a holder file's deletion must come
    /// after the object releases that live on the same file).
    fn destroy_candidates(
        &self,
        name: &str,
        recursive: bool,
    ) -> OxideResult<Vec<DestroyCandidate>> {
        let full = self.pool.resolve_name(name)?;
        if !recursive {
            return Ok(vec![self.candidate(&full)]);
        }
        let nodes = self.pool.descendants_of(&full)?;
        let mut out: Vec<DestroyCandidate> = Vec::new();
        for n in &nodes {
            if n == &full {
                continue;
            }
            out.push(self.candidate(n));
            out.extend(self.snap_candidates(n));
        }
        out.extend(self.snap_candidates(&full));
        out.push(self.candidate(&full));
        Ok(out)
    }

    /// The candidate for one record (the clone bookkeeping from the record
    /// itself: its origin snapshot's creation txg is the gate for releasing
    /// its own objects on a real-vdev holder).
    fn candidate(&self, full: &str) -> DestroyCandidate {
        let origin_txg = match self.pool.dataset_by_name(full) {
            Some(d) if d.dd.dd_origin_obj != 0 => self
                .pool
                .dataset(d.dd.dd_origin_obj)
                .map(|s| Txg::from_u64(s.ds.ds_creation_txg))
                .unwrap_or(Txg::INITIAL),
            _ => Txg::INITIAL,
        };
        DestroyCandidate {
            full: full.to_string(),
            origin_txg,
        }
    }

    /// The candidate(s) for `head`'s snapshots (name order — `snapnames` is
    /// a `BTreeMap`).
    fn snap_candidates(&self, head: &str) -> Vec<DestroyCandidate> {
        let Some(ds) = self.pool.dataset_by_name(head) else {
            return Vec::new();
        };
        ds.snapnames
            .keys()
            .map(|tag| DestroyCandidate {
                full: format!("{head}@{tag}"),
                origin_txg: Txg::INITIAL,
            })
            .collect()
    }

    /// Clean up a destroyed dataset's data plane (K5 I2) — **best-effort**
    /// (a successful record-level destroy must not be reported failed):
    /// a descriptor's objects are released birth-gated on the holder (the
    /// shared blocks deliberately leaked), the descriptor is removed, and
    /// an owned vdev file is removed once the holder is unreferenced.
    fn cleanup_destroyed(&self, c: &DestroyCandidate, txg: Txg) {
        let root = self.vdev.parent().unwrap_or_else(|| Path::new("."));
        let path = zpl_vdev_path(root, &c.full);
        if !path.is_file() {
            return; // a registry-only dataset: no data plane
        }
        match read_sidecar(&path) {
            Ok(Some(sc)) => {
                // A descriptor-owned dataset (a snapshot, or a clone /
                // post-promote head): release its objects on the holder,
                // remove the descriptor, and the holder file once unreferenced.
                let holder = sc.origin_head;
                let gate = Txg::from_u64(sc.gate);
                self.free_sidecar_objects(&holder, &sc.map, gate, txg);
                remove_file_quiet(&path);
                if !self.holder_referenced(root, &holder) {
                    remove_file_quiet(&zpl_vdev_path(root, &holder));
                }
            }
            Ok(None) => {
                // The dataset owns its vdev (a plain head, or the old head
                // after a promote): release its **own** objects — the
                // holder's data objects minus the ones the holder's live
                // descriptors own (the other datasets' SCD / CM objects) —
                // then remove the file once the holder is unreferenced
                // (a shared holder is kept: its other datasets still read
                // from it).
                let holder = c.full.clone();
                let sidecars = origin_sidecars(root, &holder).unwrap_or_default();
                let taken: Vec<u64> = sidecars
                    .iter()
                    .flat_map(|s| s.map.iter().map(|&(_, o)| o))
                    .collect();
                let gate = sidecars
                    .iter()
                    .map(|s| Txg::from_u64(s.gate))
                    .max()
                    .unwrap_or(Txg::INITIAL)
                    .max(c.origin_txg);
                if let Ok(mut zfs) = zpl_mount(root, &holder, txg) {
                    if let Ok(all) = zfs.data_object_ids(txg) {
                        for obj in all {
                            if taken.contains(&obj) {
                                continue; // a holder sibling owns it
                            }
                            let _ = zfs.free_object_gated(obj, txg, gate);
                        }
                    }
                    let (_sb, _reg) = zfs.close();
                }
                if !self.holder_referenced(root, &holder) {
                    remove_file_quiet(&path);
                }
            }
            Err(e) => {
                // A corrupted descriptor: the data plane is already broken;
                // the record went, so best-effort (the file is left).
                eprintln!(
                    "ofs: warning: corrupted descriptor at {}: {e:?}",
                    path.display()
                );
            }
        }
    }

    /// Release a descriptor's data objects on its holder (K5 I2) —
    /// best-effort (a missing holder file, a mount failure, and per-object
    /// `NotFound` are all tolerated): a successful record-level destroy
    /// must not be reported failed.
    fn free_sidecar_objects(&self, holder: &str, map: &[(u64, u64)], gate: Txg, txg: Txg) {
        let root = self.vdev.parent().unwrap_or_else(|| Path::new("."));
        if !zpl_vdev_path(root, holder).is_file() {
            return;
        }
        let Ok(mut zfs) = zpl_mount(root, holder, txg) else {
            return;
        };
        for &(_, obj) in map {
            let _ = zfs.free_object_gated(obj, txg, gate);
        }
        let (_sb, _reg) = zfs.close();
    }

    /// Is the holder (its vdev file) still referenced by a live dataset
    /// (K5 I2): a live record under the holder's name (a head / old head
    /// owning identity objects), or a live descriptor on the holder (a
    /// snapshot / clone whose objects live there).
    fn holder_referenced(&self, root: &Path, holder: &str) -> bool {
        if self.pool.dataset_by_name(holder).is_some() {
            return true;
        }
        match origin_sidecars(root, holder) {
            Ok(scs) => !scs.is_empty(),
            Err(_) => false,
        }
    }

    /// Resolve a caller name (`pool/...` or a relative `a/b`) to its
    /// dataset object id.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::DatasetNotFound`] — no such dataset.
    pub fn dataset_dsobj(&self, name: &str) -> OxideResult<u64> {
        let full = self.pool.resolve_name(name)?;
        self.pool
            .dataset_by_name(&full)
            .map(|d| d.dsobj)
            .ok_or(Error::DatasetNotFound)
    }

    /// The dataset by caller name (full or relative), if present.
    #[must_use]
    pub fn dataset(&self, name: &str) -> Option<&DslDataset> {
        self.pool
            .resolve_name(name)
            .ok()
            .and_then(|full| self.pool.dataset_by_name(&full))
    }

    /// The dataset's creation txg (C `zfs get createtxg`; a dataset-level
    /// field in C `zfs get -j`'s per-dataset object).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::DatasetNotFound`] — no such dataset.
    pub fn create_txg(&self, name: &str) -> OxideResult<u64> {
        let dsobj = self.dataset_dsobj(name)?;
        let ds = self.pool.dataset(dsobj).expect("resolved above");
        Ok(ds.ds.ds_creation_txg)
    }

    // -- send / receive (K6-10, C `zfs send` / `zfs receive`) -------------

    /// `zfs send` driver (C `libzfs_sendrecv`'s send path): mount the dataset
    /// (ZIL-clean — the send precondition), then walk its objects in ascending
    /// id order and emit the `BEGIN … END` replay stream to `fd` over `io`.
    ///
    /// With `from` set (`-i from`), the stream is a birth-gated delta against
    /// that snapshot (C `zfs send -i`): `from` must name an earlier snapshot
    /// of this head (C `snapshot_is_before`); the ancestor guid and the
    /// sender-internal birth gate (`dsc_fromtxg`) come from the snapshot's
    /// `ds_guid` / `ds_creation_txg`.
    ///
    /// With `raw` set (`--raw`), the stream advertises the feature set a
    /// `zfs send --raw` would on an unencrypted dataset (C `setup_featureflags`:
    /// `COMPRESSED` plus, on a fresh all-features pool/dataset, `SA_SPILL`,
    /// `EMBED_DATA`, `LZ4`, `ZSTD`, `LARGE_BLOCKS`, `LARGE_DNODE`).  oxidefs has
    /// no dataset encryption, so the encrypted-only `DMU_BACKUP_FEATURE_RAW`
    /// bit (C `rawok && os->os_encrypted`) is never set; the receiver still
    /// accepts the stream (every bit is within the supported mask) and the
    /// emitter's `EMBED_DATA` / `LZ4` / `ZSTD` / `LARGE_BLOCKS` bits select the
    /// raw record forms (`DRR_WRITE_EMBEDDED`, large-block `DRR_OBJECT` sizes).
    ///
    /// A **resume** send (`zfs send -t <token>`) is driven by
    /// [`Self::send_resume`] — a fresh / incremental send **never** carries
    /// `DMU_BACKUP_FEATURE_RESUMING` (C `zfs_send` sets it only for `zfs send -t`,
    /// `dmu_send.c`: the flag is set iff `resumeobj != 0 || resumeoff != 0`).
    /// The `resumable` parameter is therefore a documented no-op here (kept so
    /// the CLI / test call sites are unchanged); it no longer sets RESUMING.
    ///
    /// The recovered `io` is returned so the caller (a test's [`MemFdIo`], or
    /// the CLI's real descriptor) can read the captured stream back.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset, or a missing
    ///   `from`-snapshot;
    /// - [`Error::Other`] — the `from` anchor is not an earlier snapshot of
    ///   the same filesystem (C `not an earlier snapshot from the same fs`);
    /// - [`Error::NotSupported`] — a volume, or unformatted (no data
    ///   plane to send);
    /// - the mapped send error (a backend failure, an unreadable object).
    ///
    /// X02-A: a **snapshot** is a legitimate send source (C `zfs send
    /// <head>@<tag>`): its descriptor opens the holder with the COW birth
    /// gate + data map (K5 I2, `zpl_mount`), and the `DRR_BEGIN` carries the
    /// snapshot's own guid / name / creation time (the receiver stamps the
    /// target snapshot from it — the anchor a subsequent delta receive
    /// checks).
    pub fn send<Io: FdIo>(
        &mut self,
        name: &str,
        from: Option<&str>,
        txg: Txg,
        io: Io,
        fd: u64,
        raw: bool,
        _resumable: bool,
    ) -> OxideResult<Io> {
        let full = self.pool.resolve_name(name)?;
        let ds = self
            .pool
            .dataset_by_name(&full)
            .ok_or(Error::DatasetNotFound)?;
        match ds.prop_type() {
            // X02-A: a snapshot sends (see above); a volume does not.
            "filesystem" | "snapshot" => {}
            _ => return Err(Error::NotSupported),
        }
        let root = self.vdev.parent().unwrap_or_else(|| Path::new("."));
        if !zpl_vdev_path(root, &full).is_file() {
            // A create-only (unformatted) dataset has no data plane to send
            // (a registry-only snapshot — no descriptor — the same).
            return Err(Error::NotSupported);
        }

        // Incremental (`-i from`): resolve the anchor to the ancestor guid +
        // the sender-internal birth gate (C `zfs_send_one_cb_impl` →
        // `snapshot_is_before`; `dsc_fromtxg = ancestor_zb.zbm_creation_txg`).
        // `from` must name an earlier snapshot of this head (the source
        // name up to the first `@`); a different head is cross-fs, a
        // missing snapshot is `DatasetNotFound` (existence is checked
        // before the same-head test, mirroring C's `zfs_open` then
        // `snapshot_is_before`); when the source is itself a snapshot, the
        // anchor must be strictly earlier in that head's chain.
        let source_head = full.split_once('@').map_or(full.as_str(), |(head, _)| head);
        let (fromguid, from_txg) = match from {
            None => (0, 0),
            Some(from_name) => {
                let from_full = self.pool.resolve_name(from_name)?;
                let (from_head, _tag) = from_full.rsplit_once('@').ok_or_else(|| {
                    Error::Other("not an earlier snapshot from the same fs".to_string())
                })?;
                let from_snap = self
                    .pool
                    .dataset_by_name(&from_full)
                    .ok_or(Error::DatasetNotFound)?;
                if from_head != source_head
                    || (ds.prop_type() == "snapshot"
                        && from_snap.ds.ds_creation_txg >= ds.ds.ds_creation_txg)
                {
                    return Err(Error::Other(
                        "not an earlier snapshot from the same fs".to_string(),
                    ));
                }
                (from_snap.ds.ds_guid, from_snap.ds.ds_creation_txg)
            }
        };

        // Mount (ZIL-clean) the dataset, then drive the send over `io`.
        let zfs = zpl_mount(root, &full, txg)?;
        let begin = SendBegin {
            drr_type: DMU_OST_ZFS,
            featureflags: {
                let mut flags = 0;
                if raw {
                    // C `setup_featureflags` for a `rawok` send on an unencrypted
                    // dataset: `rawok` implies `compressok`, and a fresh
                    // (all-features-enabled) pool/dataset carries the rest. The
                    // encrypted-only `DMU_BACKUP_FEATURE_RAW` is omitted (oxidefs
                    // has no encryption).
                    flags |= DMU_BACKUP_FEATURE_COMPRESSED
                        | DMU_BACKUP_FEATURE_SA_SPILL
                        | DMU_BACKUP_FEATURE_EMBED_DATA
                        | DMU_BACKUP_FEATURE_LZ4
                        | DMU_BACKUP_FEATURE_ZSTD
                        | DMU_BACKUP_FEATURE_LARGE_BLOCKS
                        | DMU_BACKUP_FEATURE_LARGE_DNODE;
                }
                flags
            },
            toguid: ds.ds.ds_guid,
            fromguid,
            from_txg,
            creation_time: ds.ds.ds_creation_time,
            toname: full,
            // X02-A: C `create_begin_record` appends `@--head--` iff this
            // is not a snapshot — a snapshot base carries its own name.
            is_snapshot: ds.prop_type() == "snapshot",
            flags: 0,
            // A fresh / incremental send resumes from the start (C: the
            // RESUMING flag is set only by `zfs send -t`, driven by
            // [`Self::send_resume`]).
            resume_object: 0,
            resume_offset: 0,
        };
        let mut w = StreamWriter::new(io, fd);
        let res = zfs.send(txg, &mut w, &begin);
        let io = w.into_inner();
        res.map(|_| io)
    }

    /// `zfs send -t <token>` driver (C `zfs_send_resume_impl_cb_impl` +
    /// `zfs_send_resume`): resume a send from the resume state in `token`.
    ///
    /// The token identifies the **source** dataset (the dataset being sent —
    /// its identity is what a `receive -s` recorded on the target): the source
    /// is resolved from the token's `toname` (with the `@--head--` C appends
    /// to a head send stripped) and verified against the token's `toguid` (C
    /// `guid_to_name(toname, toguid)` + `zfs_open`). The send then resumes
    /// from the token's `object` / `offset` (C `dsc_resume`) — the stream
    /// carries `DMU_BACKUP_FEATURE_RESUMING` and the `BEGIN` nvlist's
    /// `resume_object` / `resume_offset`, so a `receive` into the partial
    /// target re-declares (rather than rejects) the resume object.
    ///
    /// # Errors
    ///
    /// - [`Error::Other`] — the token lacks `object` / `offset` / `bytes` /
    ///   `toguid` / `toname` (C `resume token is corrupt`), the source no
    ///   longer exists (C `'<name>' used in the initial send no longer
    ///   exists`), or its guid no longer matches (C `'<name>' is no longer
    ///   the same snapshot used in the initial send`);
    /// - [`Error::NotSupported`] — not a filesystem, or unformatted (no data
    ///   plane to send);
    /// - the mapped send error (a backend failure, an unreadable object).
    pub fn send_resume<Io: FdIo>(
        &mut self,
        token: &ResumeToken,
        txg: Txg,
        io: Io,
        fd: u64,
        raw: bool,
    ) -> OxideResult<Io> {
        // C `zfs_send_resume_impl_cb_impl`: the provided token must carry
        // `toname` / `object` / `offset` / `bytes` / `toguid`.
        let resume_object = token
            .object
            .ok_or_else(|| Error::Other("resume token is corrupt".to_string()))?;
        let resume_offset = token
            .offset
            .ok_or_else(|| Error::Other("resume token is corrupt".to_string()))?;
        let _bytes = token
            .bytes
            .ok_or_else(|| Error::Other("resume token is corrupt".to_string()))?;
        let to_guid = token
            .to_guid
            .ok_or_else(|| Error::Other("resume token is corrupt".to_string()))?;
        let to_name = token
            .to_name
            .clone()
            .ok_or_else(|| Error::Other("resume token is corrupt".to_string()))?;

        // The source is the token's `toname` (a head send carries
        // `<head>@--head--`; strip it) — C `guid_to_name(toname, toguid)`.
        let source = to_name.trim_end_matches("@--head--").to_string();
        let full = match self.pool.resolve_name(&source) {
            Ok(f) => f,
            Err(_) => {
                return Err(Error::Other(format!(
                    "'{source}' used in the initial send no longer exists"
                )));
            }
        };
        let Some(ds) = self.pool.dataset_by_name(&full) else {
            return Err(Error::Other(format!(
                "'{source}' used in the initial send no longer exists"
            )));
        };
        if ds.ds.ds_guid != to_guid {
            return Err(Error::Other(format!(
                "'{source}' is no longer the same snapshot used in the initial send"
            )));
        }
        if ds.prop_type() != "filesystem" {
            return Err(Error::NotSupported);
        }
        let root = self.vdev.parent().unwrap_or_else(|| Path::new("."));
        if !zpl_vdev_path(root, &full).is_file() {
            // A create-only (unformatted) dataset has no data plane to send.
            return Err(Error::NotSupported);
        }

        // C `zfs_send_resume`: mount (ZIL-clean) + drive the resume send.
        let zfs = zpl_mount(root, &full, txg)?;
        let begin = SendBegin {
            drr_type: DMU_OST_ZFS,
            featureflags: {
                let mut flags = DMU_BACKUP_FEATURE_RESUMING;
                if raw {
                    // C `setup_featureflags` for a `rawok` send on an
                    // unencrypted dataset (the encrypted-only `RAW` bit is
                    // never set — oxidefs has no encryption).
                    flags |= DMU_BACKUP_FEATURE_COMPRESSED
                        | DMU_BACKUP_FEATURE_SA_SPILL
                        | DMU_BACKUP_FEATURE_EMBED_DATA
                        | DMU_BACKUP_FEATURE_LZ4
                        | DMU_BACKUP_FEATURE_ZSTD
                        | DMU_BACKUP_FEATURE_LARGE_BLOCKS
                        | DMU_BACKUP_FEATURE_LARGE_DNODE;
                }
                flags
            },
            toguid: ds.ds.ds_guid,
            fromguid: 0,
            from_txg: 0,
            creation_time: ds.ds.ds_creation_time,
            toname: full,
            is_snapshot: false,
            flags: 0,
            resume_object,
            resume_offset,
        };
        let mut w = StreamWriter::new(io, fd);
        let res = zfs.send(txg, &mut w, &begin);
        let io = w.into_inner();
        res.map(|_| io)
    }

    /// `zfs receive` driver (C `libzfs_sendrecv`'s receive path): replay the
    /// stream on `fd` over `io` into the dataset at `name` and (when the stream
    /// is resumable and the receive intended it) store the resume state on the
    /// dataset.
    ///
    /// A **full** stream (`drr_fromguid == 0`) goes into a **fresh** objset
    /// (not an existing [`Zfs`]) — the stream carries the dataset's own objects
    /// 1,2,3, which an already-bootstrapped dataset would reject as
    /// `AlreadyExists`. The target is created (or, with `force`, destroyed and
    /// recreated), and a failed receive is rolled back (no half-created
    /// dataset).
    ///
    /// An **incremental** stream (`drr_fromguid != 0`) is a delta onto an
    /// **existing** head (C `zfs_receive`'s incremental gate): the target must
    /// exist, and its most-recent snapshot (the chain is newest-first, so the
    /// head's `ds_next_snap_obj`) must carry `drr_fromguid`'s guid. The body is
    /// then replayed onto the head's own objset — objects whose attributes
    /// are unchanged are no-ops, changed attributes are re-claimed, and
    /// dropped spills are re-dropped — and the target is never created or
    /// destroyed.
    ///
    /// A **resume** stream (`DMU_BACKUP_FEATURE_RESUMING`, a `zfs send -t`
    /// stream) is replayed onto the **existing** partial target (C
    /// `dmu_recv_resume_begin_sync`): the target must exist, be `INCONSISTENT`
    /// (a partial `receive -s`), and carry a saved resume state whose `to_guid`
    /// matches the stream's `drr_toguid` (C `dmu_recv_resume_begin_check`); the
    /// BEGIN's `resume_object` / `resume_offset` must match the saved state
    /// (`resume_check`). The body is replayed onto the head's own objset
    /// (re-declaring the resume object reconciles it — C `receive_object`
    /// never rejects an existing object; every stream kind takes the
    /// reconcile path); on success the target is
    /// made consistent and its resume state cleared (C `dmu_recv_end_sync`).
    ///
    /// # Returns
    ///
    /// [`ReceiveOutcome::Completed`] when the stream replayed to a clean
    /// `DRR_END` (a completed receive **clears** the resume state — C
    /// `dmu_recv_end_sync`; the `receive_resume_token` property reads `-`), or
    /// [`ReceiveOutcome::Truncated { token }`] when a resumable receive
    /// truncated mid-stream (C `dmu_recv_cleanup_ds`'s
    /// `drc_resumable && drc_should_save` keep branch — the partial dataset is
    /// kept `INCONSISTENT` with `token` as its advanced resume state, and
    /// `zfs send -t <token>` resumes it). A non-resumable truncated receive
    /// destroys the partial and returns the mapped error.
    ///
    /// # Errors
    ///
    /// - [`Error::Other`] — the target is a snapshot name (`pool/head@tag`):
    ///   C creates the fs **and** the snapshot, which this engine does not
    ///   model (refuse-never-corrupt) — the full C-style refusal line;
    /// - [`Error::AlreadyExists`] — a full stream's target exists and `force`
    ///   is false (C `cannot receive: destination '...' exists\nmust specify
    ///   -F to overwrite it`);
    /// - [`Error::DatasetNotFound`] — the target's parent does not;
    /// - [`Error::InvalidArgument`] — a resume stream's target is not a
    ///   partial (`INCONSISTENT`) dataset with a matching saved state (C
    ///   `dmu_recv_resume_begin_check` / `resume_check`'s `EINVAL`);
    /// - [`Error::Other`] — an incremental target is absent (C `cannot receive
    ///   incremental stream: destination ... does not exist`) or its
    ///   most-recent snapshot does not match the delta's anchor (C `... does
    ///   not match incremental source`); a `force` overwrite of a destination
    ///   that still has snapshots (C `destination ... has snapshots (eg. ...)`:
    ///   `must destroy them to overwrite it`) or is a clone (C `destination ...`
    ///   is a clone: `must destroy it to overwrite it`);
    /// - the mapped receive error (an unknown feature flag, a malformed record,
    ///   a truncated / checksum-mismatched stream, a backend failure).
    pub fn receive<Io: FdIo>(
        &mut self,
        name: &str,
        size: u64,
        txg: Txg,
        io: Io,
        fd: u64,
        force: bool,
        resumable: bool,
    ) -> OxideResult<ReceiveOutcome> {
        let full = self.pool.resolve_name(name)?;
        let rel = full
            .strip_prefix(&format!("{}/", self.name))
            .unwrap_or(&full)
            .to_string();

        // A snapshot-named target (`pool/head@tag`): C creates the
        // filesystem **and** the snapshot from the stream; this engine
        // models a receive as a head (without the fs+snapshot compound
        // creation), so it refuses honestly rather than create a dataset
        // record with a `@` in its name (which would corrupt the
        // snapshot / name space). Refuse-never-corrupt (meta-rule 3).
        if full.contains('@') {
            return Err(Error::Other(format!(
                "cannot receive to '{full}': receiving to a snapshot target is not supported yet"
            )));
        }

        // Consume the BEGIN before anything else: the stream is read-once
        // (it can't be peeked and un-read), and its type selects the path —
        // RESUMING → replay onto the partial target; `drr_fromguid == 0` → a
        // full stream into a fresh objset; non-zero → a delta onto an existing
        // head. C reads the BEGIN first too (the target's pre-state is only
        // checked once the stream type is known).
        let mut r = StreamReader::new(io, fd);
        let mut begin = recv_begin(&mut r, resumable)?;

        // An owned root (a `Path` borrowed from `self.vdev` would outlive the
        // mutable pool borrows below, so copy it out).
        let root: PathBuf = self
            .vdev
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));

        if begin.resuming {
            // ── RESUMING: a `zfs send -t` stream onto the partial target ──
            // C `dmu_recv_resume_begin_check`: the target must exist, be
            // `INCONSISTENT` (a partial `receive -s`), and carry a saved state
            // whose `to_guid` matches the stream's `drr_toguid`; the BEGIN's
            // `resume_object` / `resume_offset` must match the saved state
            // (`resume_check`).
            let dsobj = self
                .pool
                .dataset_by_name(&full)
                .map(|d| d.dsobj)
                .ok_or_else(|| {
                    Error::Other(format!(
                        "cannot receive new filesystem stream: destination '{full}' does not exist"
                    ))
                })?;
            let saved = {
                let ds = self.pool.dataset(dsobj).expect("resolved above");
                if !ds.ds.is_inconsistent() {
                    return Err(Error::InvalidArgument);
                }
                let saved = ds.resume_state.clone().ok_or(Error::InvalidArgument)?;
                if saved.to_guid != Some(begin.toguid) {
                    return Err(Error::InvalidArgument);
                }
                saved
            };
            saved.resume_check(begin.resume_object, begin.resume_offset)?;

            // C `dmu_recv_resume_begin_sync` + `dmu_recv_stream`: seed the
            // saved state (not re-built from the BEGIN) and count the bytes
            // already received — **only when the receive is resumable (`-s`)**.
            // C `save_resume_state` is a no-op for a plain resume receive
            // (`if (!rwa->resumable) return;`): the resume stream re-declares
            // `resume_object` first (its `DRR_OBJECT` record records the resume
            // point at offset 0), which would otherwise clobber the saved
            // non-zero offset (violating the monotonicity invariant when the
            // truncation cut mid-object). A plain resume receive replays the
            // delta without re-tracking state; a `-s` one keeps tracking it.
            if resumable {
                begin.resume_state = Some(saved.clone());
                begin.bytes_read += saved.bytes.unwrap_or(0);
            }

            // Replay the delta onto the head's own objset — directly at the
            // DMU level, as C does (C `dmu_recv_resume_begin_sync` +
            // `dmu_recv_stream` never mount the ZPL layer): a partial target's
            // ZIL header object (3) has only been *created* so far (its
            // `DRR_WRITE` arrives later in the stream), so a `Zfs::mount`
            // header check would reject the very target we are resuming.
            let path = zpl_vdev_path(&root, &full);
            if !path.is_file() {
                return Err(Error::NotFound);
            }
            let bio = FileBlockIo::open(&path, BLOCK_SIZE).map_err(map_io)?;
            let exec = BlockIoExecutor::new(Box::new(bio));
            let arc = ArcCache::new(ARC_TARGET);
            let sb = read_superblock(&exec, txg)?;
            // The standalone vdev's single objset (id 1 — the first
            // allocated; the engine never shares a dataset vdev with a pool).
            let mut os = Objset::open(sb, &arc, 1, txg, &exec)?;
            let (res, advanced) = recv_into(&mut os, &arc, txg, &exec, &mut r, begin);
            let _sb = os.close();
            match res {
                Ok(()) => {
                    // C `dmu_recv_end_sync`: make the target consistent and
                    // clear its resume state (a completed receive has no token
                    // — `receive_resume_token` reads `-`).
                    if let Some(ds) = self.pool.dataset_mut(dsobj) {
                        ds.ds.set_inconsistent(false);
                        ds.resume_state = None;
                    }
                    self.pool.write_dataset(dsobj, txg)?;
                    Ok(ReceiveOutcome::Completed)
                }
                Err(e) => {
                    // C `dmu_recv_cleanup_ds`: keep the partial iff
                    // `drc_resumable && drc_should_save` (a resume receive
                    // always has `should_save`); otherwise destroy it.
                    if resumable {
                        if let Some(advanced) = advanced {
                            if let Some(ds) = self.pool.dataset_mut(dsobj) {
                                ds.ds.set_inconsistent(true);
                                ds.set_resume_state(advanced.clone());
                            }
                            self.pool.write_dataset(dsobj, txg)?;
                            return Ok(ReceiveOutcome::Truncated { token: advanced });
                        }
                    }
                    let _ = self.destroy_dataset(&full, txg, true, false);
                    let _ = fs::remove_file(&zpl_vdev_path(&root, &full));
                    Err(e)
                }
            }
        } else if begin.fromguid == 0 {
            // ── full stream: fresh dataset + fresh vdev + fresh objset ──

            // The target's pre-state (C `zfs_receive`'s target check): exists +
            // !force → refuse; exists + force → destroy + recreate.
            if self.pool.dataset_by_name(&full).is_some() {
                if !force {
                    return Err(Error::AlreadyExists);
                }
                // C `zfs_receive_one` (libzfs_sendrecv.c): a `-F` overwrite
                // **refuses** a destination that still has snapshots (the
                // user must destroy them first) or that is a clone — it never
                // destroys them implicitly. `eg.` is C's first
                // `ZFS_IOC_SNAPSHOT_LIST_NEXT` (OX: the first snapname).
                let (first_snap, is_clone) = {
                    let d = self.pool.dataset_by_name(&full).expect("checked above");
                    let first = d.snapnames.keys().next().map(|t| format!("{full}@{t}"));
                    (first, self.pool.is_clone_dataset(d.dsobj))
                };
                if let Some(snap) = first_snap {
                    return Err(Error::Other(format!(
                        "cannot receive: destination '{full}' has snapshots (eg. {snap})\nmust destroy them to overwrite it"
                    )));
                }
                if is_clone {
                    return Err(Error::Other(format!(
                        "cannot receive: destination '{full}' is a clone\nmust destroy it to overwrite it"
                    )));
                }
                self.destroy_dataset(&full, txg, true, false)?;
            }

            // The registry record (C `zfs receive` creates the dataset first,
            // then replays the stream into its objset). This enforces "the
            // parent must exist" (a missing parent is a `DatasetNotFound`).
            self.pool.create_dataset(&rel, txg)?;
            let dsobj = self
                .pool
                .dataset_by_name(&full)
                .map(|d| d.dsobj)
                .expect("created above");
            // C `dmu_recv_begin_sync`: a fresh receive's target is set
            // `INCONSISTENT` (cleared on `dmu_recv_end_sync`).
            if let Some(ds) = self.pool.dataset_mut(dsobj) {
                ds.ds.set_inconsistent(true);
            }

            // The data plane: a fresh vdev file + objset, replayed from the
            // stream (durable — the Objset write path commits data → dnode →
            // superblock on every record).
            let vpath = zpl_vdev_path(&root, &full);
            if let Some(parent) = vpath.parent() {
                fs::create_dir_all(parent).map_err(map_io)?;
            }
            fs::File::create(&vpath)
                .map_err(map_io)?
                .set_len(size)
                .map_err(map_io)?;
            let bio = FileBlockIo::open(&vpath, BLOCK_SIZE).map_err(map_io)?;
            let exec = BlockIoExecutor::new(Box::new(bio));
            let arc = ArcCache::new(ARC_TARGET);
            let mut os = Objset::create(size, BLOCK_SIZE as u64)?;
            let (res, advanced) = recv_into(&mut os, &arc, txg, &exec, &mut r, begin);
            let _sb = os.close();
            match res {
                Ok(()) => {
                    // C `dmu_recv_end_sync`: make the target consistent and
                    // clear any resume state (a completed receive has no token
                    // — `receive_resume_token` reads `-`).
                    if let Some(ds) = self.pool.dataset_mut(dsobj) {
                        ds.ds.set_inconsistent(false);
                        ds.resume_state = None;
                    }
                    self.pool.write_dataset(dsobj, txg)?;
                    Ok(ReceiveOutcome::Completed)
                }
                Err(e) => {
                    // C `dmu_recv_cleanup_ds`: keep the partial iff
                    // `drc_resumable && drc_should_save` (a `-s` receive has
                    // `should_save` once a record is read); otherwise roll back
                    // (the registry record + the vdev file), so a failed
                    // non-resumable receive leaves no half-created dataset.
                    if resumable {
                        if let Some(advanced) = advanced {
                            if let Some(ds) = self.pool.dataset_mut(dsobj) {
                                ds.ds.set_inconsistent(true);
                                ds.set_resume_state(advanced.clone());
                            }
                            self.pool.write_dataset(dsobj, txg)?;
                            return Ok(ReceiveOutcome::Truncated { token: advanced });
                        }
                    }
                    let _ = self.destroy_dataset(&full, txg, true, false);
                    let _ = fs::remove_file(&vpath);
                    Err(e)
                }
            }
        } else {
            // ── incremental stream: a delta onto an existing head ──

            // C `zfs_receive`: an incremental stream can't create its
            // destination — the target must exist.
            let Some(head) = self.pool.dataset_by_name(&full) else {
                return Err(Error::Other(format!(
                    "cannot receive incremental stream: destination '{full}' does not exist"
                )));
            };
            // Its most-recent snapshot (the chain is newest-first: the head's
            // `ds_next_snap_obj`) must be the delta's anchor — the stream
            // carries `drr_fromguid`, and only a head whose newest snapshot
            // matches it can apply the delta.
            let anchored = (head.ds.ds_next_snap_obj != 0)
                && self
                    .pool
                    .dataset(head.ds.ds_next_snap_obj)
                    .is_some_and(|snap| snap.ds.ds_guid == begin.fromguid);
            if !anchored {
                return Err(Error::Other(format!(
                    "cannot receive incremental stream: most recent snapshot of {full} does not match incremental source"
                )));
            }

            // Apply the delta onto the head (its own vdev + objset — nothing is
            // created or destroyed, so there is nothing to roll back).
            let mut zfs = zpl_mount(&root, &full, txg)?;
            let (res, _advanced) = zfs.recv(txg, &mut r, begin);
            res.map(|_| ReceiveOutcome::Completed)
        }
    }

    // -- snapshots / clones / promote (C `zfs snapshot|clone|promote`) ----

    /// Create a snapshot (C `zfs snapshot <head>@<tag>`).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name or tag;
    /// - [`Error::DatasetNotFound`] — no such head;
    /// - [`Error::NotSupported`] — the head is itself a snapshot;
    /// - [`Error::AlreadyExists`] — the snapshot already exists.
    pub fn snapshot(&mut self, head: &str, tag: &str, txg: Txg) -> OxideResult<()> {
        // K5 I0-A: the snapshot's `ds_creation_txg` is the head's own txg
        // slot (the COW birth gate's source of truth) — consumed from the
        // head's zfsfs counter, which advances past it (a block written
        // after the snapshot is born at a strictly later slot and classifies
        // unique). A head without a zfsfs vdev keeps the caller's txg.
        let slot = self.snapshot_slot(head, txg)?;
        let head_full = self.pool.resolve_name(head)?;
        let snap_full = format!("{head_full}@{tag}");
        self.pool.snapshot(head, tag, slot).map(|_| ())?;
        // K5 I2: materialize the snapshot's SCD data objects on the holder
        // and record the descriptor; a data-plane failure rolls the registry
        // record back (all-or-nothing, as the clone half does).
        if let Err(e) = self.materialize_snapshot_data(&snap_full, slot, txg) {
            let _ = self.destroy_dataset(&snap_full, txg, false, false);
            return Err(e);
        }
        Ok(())
    }

    /// The snapshot's txg slot (K5 I0-A, `14.17` §2 G0): the head dataset's
    /// own advancing counter's next slot (assign current, then +1), persisted
    /// with the counter in the head's zfsfs header so it survives a reopen.
    /// A head without a zfsfs vdev (a registry-only dataset, never
    /// `ofs fs format`'d) has no counter — the caller's txg stands in, and
    /// the record lands exactly as before the slot counter existed.
    fn snapshot_slot(&self, head: &str, fallback: Txg) -> OxideResult<Txg> {
        let full = self.pool.resolve_name(head)?;
        let root = self.vdev.parent().unwrap_or_else(|| Path::new("."));
        if !zpl_vdev_path(root, &full).is_file() {
            return Ok(fallback);
        }
        let mut zfs = zpl_mount(root, &full, fallback)?;
        let slot = zfs.snapshot_txg()?;
        let (_sb, _reg) = zfs.close();
        Ok(slot)
    }

    /// K5 I2 — materialize a snapshot's SCD data objects on the holder and
    /// write the descriptor (the shared-objset model). `snap_full` is
    /// `head@tag`; a head with no vdev file (registry-only, S06/S07) is a
    /// record-only snapshot (nothing to freeze).
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — a head descriptor that does not parse;
    /// - [`Error::NoSpaceLeft`] — the holder is full for a fresh dnode;
    /// - [`Error::Io`] — a file-system error writing the descriptor.
    fn materialize_snapshot_data(
        &mut self,
        snap_full: &str,
        gate: Txg,
        txg: Txg,
    ) -> OxideResult<()> {
        let Some(head_full) = snap_full.rsplit_once('@').map(|(h, _)| h.to_string()) else {
            return Ok(()); // malformed (no `@`): record-only
        };
        let Some((holder, own)) = self.snapshot_own_objects(&head_full)? else {
            return Ok(()); // a registry-only head: no data plane
        };
        let pairs: Vec<(u64, u64)> = own.iter().copied().map(|o| (o, o)).collect();
        let mut zfs = zpl_mount(self.root(), &holder, txg)?;
        let snap_map = zfs.materialize_clone(&pairs, gate)?;
        let (_sb, _reg) = zfs.close();
        let sidecar = Sidecar {
            kind: SidecarKind::Snapshot,
            dataset: snap_full.to_string(),
            origin_head: holder.clone(),
            gate: gate.to_u64(),
            map: snap_map.clone(),
        };
        if let Err(e) = write_sidecar(&zpl_vdev_path(self.root(), snap_full), &sidecar) {
            self.free_sidecar_objects(&holder, &snap_map, gate, txg);
            return Err(e);
        }
        Ok(())
    }

    /// K5 I2 — the holder + the head's **own** data objects to freeze (a
    /// snapshot's SCD origin set). A real-vdev head is its own holder; its
    /// own objects are the holder's data objects minus the ones the holder's
    /// live snapshot / clone descriptors own. A post-promote head (a
    /// descriptor at its own path) is a clone: its holder is the sidecar's
    /// `origin_head` and its own objects are the sidecar's map values.
    /// `None` for a head without a vdev file (registry-only).
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] — a head descriptor that does not parse.
    fn snapshot_own_objects(&self, head_full: &str) -> OxideResult<Option<(String, Vec<u64>)>> {
        let root = self.root();
        let path = zpl_vdev_path(root, head_full);
        if !path.is_file() {
            return Ok(None);
        }
        match read_sidecar(&path)? {
            Some(sc) => Ok(Some((
                sc.origin_head,
                sc.map.iter().map(|&(_, o)| o).collect(),
            ))),
            None => {
                // A real-vdev head: its own objects = the holder's data
                // objects minus the holder's live descriptors' objects.
                let zfs = zpl_mount(root, head_full, Txg::MINIMUM)?;
                let all = zfs.data_object_ids(Txg::MINIMUM)?;
                let (_sb, _reg) = zfs.close();
                let taken: Vec<u64> = origin_sidecars(root, head_full)?
                    .iter()
                    .flat_map(|s| s.map.iter().map(|&(_, o)| o))
                    .collect();
                let own: Vec<u64> = all.into_iter().filter(|o| !taken.contains(o)).collect();
                Ok(Some((head_full.to_string(), own)))
            }
        }
    }

    /// The dataset's pool root (`<vdev-dir>`) — the parent the per-dataset
    /// vdev / descriptor files live under (`<root>/fs/...`).
    fn root(&self) -> &Path {
        self.vdev.parent().unwrap_or_else(|| Path::new("."))
    }

    /// K5 §8 D15 — `zfs snapshot -r <head>@<tag>`: create `head@tag` and
    /// `child@tag` for every descendant filesystem (C `zfs_snapshot`
    /// recursive: `zfs_snapshot_cb` head + `zfs_iter_filesystems_v2`
    /// descendants → one `zfs_snapshot_nvl` batch).
    ///
    /// **All-or-nothing, all errors reported**: the check phase collects
    /// every node that already carries the snapshot; if any exist, C prints
    /// `cannot create snapshot '<name>': dataset already exists` for **each**
    /// of them (tree order) and creates **nothing** — surfaced here as
    /// [`RecursiveSnapshot::AlreadyExists`] (a first-error-wins
    /// [`Error::AlreadyExists`] would drop the rest).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — the head is missing (C: `cannot open
    ///   '<head>': dataset does not exist`, before any creation);
    /// - [`Error::QuotaExceeded`] / [`Error::NoSpaceLeft`] — the space gate;
    /// - the mapped ZIO error on a write failure.
    pub fn snapshot_recursive(
        &mut self,
        head: &str,
        tag: &str,
        txg: Txg,
    ) -> OxideResult<RecursiveSnapshot> {
        let nodes = self.pool.descendants_of(head)?;
        let existing: Vec<String> = nodes
            .iter()
            .filter(|n| self.pool.dataset_by_name(&format!("{n}@{tag}")).is_some())
            .map(|n| format!("{n}@{tag}"))
            .collect();
        if !existing.is_empty() {
            return Ok(RecursiveSnapshot::AlreadyExists(existing));
        }
        let mut created: Vec<String> = Vec::new();
        for n in &nodes {
            // K5 I0-A: each node consumes its own head's slot (its own
            // vdev's counter) — the same rule as [`Self::snapshot`].
            let slot = self.snapshot_slot(n, txg)?;
            let snap_full = format!("{n}@{tag}");
            self.pool.snapshot(n, tag, slot)?;
            // K5 I2: materialize this node's SCD objects + descriptor; a
            // failure rolls back this node and every earlier one
            // (all-or-nothing across the tree).
            if let Err(e) = self.materialize_snapshot_data(&snap_full, slot, txg) {
                let _ = self.destroy_dataset(&snap_full, txg, false, false);
                for done in created.iter().rev() {
                    let _ = self.destroy_dataset(done, txg, false, false);
                }
                return Err(e);
            }
            created.push(snap_full);
        }
        Ok(RecursiveSnapshot::Created)
    }

    /// Clone a snapshot into a new writable dataset (C `zfs clone
    /// <head>@<tag> <target>`).
    ///
    /// K5 I2 (the shared-objset model): the clone's data objects are
    /// `sync_clone`d point-in-time copies of the snapshot's SCD objects,
    /// living on the **holder** (the origin head's real vdev file) — the
    /// clone gets a descriptor at `<root>/fs/<target>.vdev` (its
    /// `(zoid, data-object)` map, the holder, the COW birth gate), not its
    /// own copy of the head's bytes. A clone write COWs a shared block into
    /// its own allocation, so it can not touch the origin's or the
    /// snapshot's bytes. A registry-only snapshot (no descriptor) yields a
    /// registry-only clone (graceful). The descriptor is rolled back if the
    /// registry clone fails.
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — the origin is not a `head@tag` snapshot;
    /// - [`Error::AlreadyExists`] — the target exists;
    /// - [`Error::DatasetNotFound`] — the origin head, the origin snapshot,
    ///   or the target's parent does not exist.
    pub fn clone(&mut self, origin_snap: &str, target: &str, txg: Txg) -> OxideResult<()> {
        // The check phase, mirroring `dsl_dataset_clone`'s order exactly,
        // so a refused clone leaves no descriptor behind.
        let origin_full = self.pool.resolve_name(origin_snap)?;
        let (origin_head, tag) = origin_full.rsplit_once('@').ok_or(Error::NotSupported)?;
        let target_full = self.pool.resolve_name(target)?;
        if self.pool.dataset_by_name(&target_full).is_some() {
            return Err(Error::AlreadyExists);
        }
        let head = self
            .pool
            .dataset_by_name(origin_head)
            .ok_or(Error::DatasetNotFound)?;
        if head.snap_lookup(tag).is_none() {
            return Err(Error::DatasetNotFound);
        }
        if let Some(parent) = target_full.rsplit_once('/').map(|(p, _)| p) {
            if self.pool.dataset_by_name(parent).is_none() {
                return Err(Error::DatasetNotFound);
            }
        }

        // The data plane: materialize the clone's CM objects on the holder
        // (only when the snapshot carries a descriptor; a registry-only
        // snapshot yields a registry-only clone).
        let root = self.root();
        let snap_path = zpl_vdev_path(root, &origin_full);
        let dst = zpl_vdev_path(root, &target_full);
        let sc = if snap_path.is_file() {
            read_sidecar(&snap_path)?
        } else {
            None
        };
        let mut cloned: Option<(String, Vec<(u64, u64)>, Txg)> = None;
        if let Some(sc) = sc {
            let gate = Txg::from_u64(sc.gate);
            let holder = sc.origin_head.clone();
            let origin_map = sc.map.clone();
            let mut zfs = zpl_mount(root, &holder, txg)?;
            let clone_map = zfs.materialize_clone(&origin_map, gate)?;
            let (_sb, _reg) = zfs.close();
            let sidecar = Sidecar {
                kind: SidecarKind::Clone,
                dataset: target_full.clone(),
                origin_head: holder.clone(),
                gate: gate.to_u64(),
                map: clone_map.clone(),
            };
            if let Err(e) = write_sidecar(&dst, &sidecar) {
                self.free_sidecar_objects(&holder, &clone_map, gate, txg);
                return Err(e);
            }
            cloned = Some((holder, clone_map, gate));
        }
        match self.pool.clone_dataset(&origin_full, &target_full, txg) {
            Ok(()) => Ok(()),
            Err(e) => {
                // Roll the data-plane half back (the registry half failed).
                if let Some((holder, clone_map, gate)) = cloned {
                    remove_file_quiet(&dst);
                    self.free_sidecar_objects(&holder, &clone_map, gate, txg);
                }
                Err(e)
            }
        }
    }

    /// Promote a clone (C `zfs promote <clone>`): the clone becomes the
    /// head, the origin head becomes a clone of the (renamed) snapshot.
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — the target is a snapshot, or not a
    ///   clone (C `cannot promote '{name}': ...`);
    /// - [`Error::DatasetNotFound`] — no such dataset (or its origin
    ///   snapshot is gone).
    pub fn promote(&mut self, name: &str, txg: Txg) -> OxideResult<()> {
        // K5 I2: capture the snapshot record that `promote_dataset` renames
        // (`{origin_head}@{tag}` → `{clone_full}@{tag}`) so its descriptor
        // can be moved to the new name (the destroy cleanup finds a
        // snapshot's descriptor by the record's current name).
        // K5 I3: also capture the clone's own descriptor (the CM objects, the
        // holder, the gate) so the promote can claim the clone's shared
        // blocks from the (now-cloned) origin — the data-plane half.
        let (rename, claim) = {
            let root = self.root();
            let full = self.pool.resolve_name(name)?;
            let is_head = !full.contains('@');
            let rename = if is_head {
                let d = self
                    .pool
                    .dataset_by_name(&full)
                    .ok_or(Error::DatasetNotFound)?;
                if d.dd.dd_origin_obj != 0 {
                    d.origin_name
                        .rsplit_once('@')
                        .map(|(_, t)| (d.origin_name.clone(), format!("{full}@{t}")))
                } else {
                    None
                }
            } else {
                None
            };
            // The clone's descriptor (the CM objects + holder + gate),
            // captured before `promote_dataset` (which renames the snapshot
            // record). A non-clone head, a create-only head (no vdev file),
            // or a registry-only clone (no descriptor) yields no claim — a
            // missing / unreadable descriptor is a best-effort skip, not a
            // promote failure (the record is the source of truth).
            let claim = if is_head {
                let path = zpl_vdev_path(root, &full);
                read_sidecar(&path).ok().flatten().and_then(|sc| {
                    (sc.kind == SidecarKind::Clone).then_some((sc.origin_head, sc.gate, sc.map))
                })
            } else {
                None
            };
            (rename, claim)
        };
        self.pool.promote_dataset(name, txg)?;
        if let Some((old_snap, new_snap)) = rename {
            let root = self.root();
            let old_path = zpl_vdev_path(root, &old_snap);
            if old_path.is_file() {
                if let Ok(Some(mut sc)) = read_sidecar(&old_path) {
                    sc.dataset = new_snap.clone();
                    let new_path = zpl_vdev_path(root, &new_snap);
                    if let Err(e) = write_sidecar(&new_path, &sc) {
                        remove_file_quiet(&new_path);
                        return Err(e);
                    }
                    remove_file_quiet(&old_path);
                }
            }
        }
        // K5 I3: claim the clone's shared blocks (the CM objects) on the
        // holder — the data-plane half. The shared blocks' births advance to
        // `txg` (the promote txg), marking them owned by the promoted head;
        // the former origin (now a clone of the promoted head) reads them
        // unchanged. No data movement. Best-effort, consistent with I2: the
        // record is the source of truth (already promoted), so a claim
        // failure is a warning, not an un-promote.
        if let Some((holder, gate, map)) = claim {
            self.claim_sidecar_objects(&holder, &map, Txg::from_u64(gate), txg);
        }
        Ok(())
    }

    /// Claim a descriptor's data objects' shared blocks on its holder (K5 I3,
    /// the `promote` data plane) — best-effort (a missing holder file, a mount
    /// failure, and a per-object error are all tolerated): the record is
    /// already promoted (the source of truth), so a claim failure must not be
    /// reported as a promote failure.
    fn claim_sidecar_objects(&self, holder: &str, map: &[(u64, u64)], gate: Txg, txg: Txg) {
        let root = self.vdev.parent().unwrap_or_else(|| Path::new("."));
        if !zpl_vdev_path(root, holder).is_file() {
            return;
        }
        let Ok(mut zfs) = zpl_mount(root, holder, txg) else {
            eprintln!("ofs: warning: promote claim: could not mount holder {holder}");
            return;
        };
        for &(_, obj) in map {
            let _ = zfs.claim_object(obj, txg, gate);
        }
        let (_sb, _reg) = zfs.close();
    }

    // -- user holds (C `zfs hold` / `zfs release`) ------------------------

    /// Take a user hold on a dataset (C `zfs hold <tag> <pool>/<name>`).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotFound`] — the snapshot case (MVP: datasets only).
    pub fn hold(&mut self, name: &str, tag: &str, txg: Txg) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        user_hold(&mut self.pool, dsobj, tag, now_secs(), txg)
    }

    /// Release a user hold (C `zfs release <tag> <pool>/<name>`).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotFound`] — the tag is not held.
    pub fn release(&mut self, name: &str, tag: &str, txg: Txg) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        user_release(&mut self.pool, dsobj, tag, txg)
    }

    /// The user holds on a dataset (C `zfs holds <pool>/<name>`).
    ///
    /// # Errors
    ///
    /// [`Error::DatasetNotFound`] — no such dataset.
    pub fn holds(&self, name: &str) -> OxideResult<Vec<DslUserHold>> {
        let dsobj = self.dataset_dsobj(name)?;
        user_get_holds(&self.pool, dsobj)
    }

    // -- rename (C `zfs rename`) -------------------------------------------

    /// `zfs rename <source> <target>` — rename a head dataset (and its
    /// snapshots + descendants) to a new name within the same pool (C
    /// `zfs rename` → `dsl_dir_rename`; engine mode). Silent on success.
    ///
    /// A source equal to the target (after resolution) is a no-op (C
    /// `zfs_rename`'s "if we have the same exact name, just return success").
    ///
    /// Snapshot sources are not handled here (the CLI routes them through
    /// [`Self::rename_snapshot`]).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — the source does not exist, or the
    ///   target's parent does not;
    /// - [`Error::AlreadyExists`] — the target (or a renamed descendant's new
    ///   name) already exists;
    /// - [`Error::InvalidArgument`] — a malformed name, a cross-pool target,
    ///   or a descendant target;
    /// - [`Error::NotSupported`] — a NEW-layout pool (the child-map ZAP wiring
    ///   is not yet ported).
    pub fn rename(&mut self, source: &str, target: &str, txg: Txg) -> OxideResult<()> {
        let old = self.pool.resolve_name(source)?;
        let new = self.pool.resolve_name(target)?;
        if old == new {
            return Ok(());
        }
        dsl_rename(&mut self.pool, &old, &new, txg)
    }

    /// `zfs rename head@old head@new` (and the `-r` recursive form) — rename
    /// the tag of one snapshot, or of every snapshot in the head's tree that
    /// carries the old tag (C `zfs rename` → `dsl_dataset_rename_snapshot`;
    /// engine mode). Silent on success.
    ///
    /// `head` is the pool-qualified head name (e.g. `tank/data`); `old` and
    /// `new` are the snapshot tags. The CLI has already opened the source
    /// snapshot and validated the target's same-head + name form, so the
    /// gates here are the kernel's (the rename set's `new`-tag EEXIST and the
    /// `ZFS_MAX_DATASET_NAME_LEN` bound).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — the head (or, non-recursive, the
    ///   snapshot) does not exist;
    /// - [`Error::AlreadyExists`] — a dataset in the rename set already
    ///   carries `new` (C `EEXIST`; the CLI renders the recursive vs.
    ///   non-recursive wording);
    /// - [`Error::InvalidArgument`] — the new name does not fit
    ///   `ZFS_MAX_DATASET_NAME_LEN` (C `ENAMETOOLONG`);
    /// - [`Error::NotSupported`] — a NEW-layout pool (the child-map ZAP wiring
    ///   is not yet ported).
    pub fn rename_snapshot(
        &mut self,
        head: &str,
        old: &str,
        new: &str,
        recursive: bool,
        txg: Txg,
    ) -> OxideResult<()> {
        dsl_rename_snapshot(&mut self.pool, head, old, new, recursive, txg)
    }

    // -- delegated permissions (C `zfs allow` / `zfs unallow`) ------------

    /// `zfs allow <dataset>` — the dataset's delegation entries in whokey
    /// order (C `zfs allow <ds>` → `zfs_get_fsacl`; engine mode).
    ///
    /// # Errors
    ///
    /// [`Error::DatasetNotFound`] — no such dataset.
    pub fn delegs(&self, name: &str) -> OxideResult<Vec<DelegEntry>> {
        let dsobj = self.dataset_dsobj(name)?;
        dsl_deleg_get(&self.pool, dsobj)
    }

    /// `zfs allow <who> <perms> <dataset>` — grant the entries on the
    /// dataset, **merged** with any existing entries (C `zfs_do_allow` →
    /// `dsl_deleg_set`; engine mode). Silent on success.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::InvalidArgument`] — a perm failing `valid_deleg_perm` (C
    ///   `zfs_deleg_verify_nvlist`'s EINVAL).
    pub fn set_deleg(&mut self, name: &str, entries: &[DelegEntry], txg: Txg) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        dsl_deleg_set(&mut self.pool, dsobj, entries, txg)
    }

    /// `zfs unallow <who> [perms] <dataset>` — remove the entries from the
    /// dataset (an empty perm set removes the whole who entry; removing what
    /// is not there is a silent no-op — C `zfs_do_unallow` →
    /// `dsl_deleg_unset`). With `recursive`, the same removal is applied to
    /// the head and every descendant **head** (C `zfs unallow -r`'s
    /// `zfs_iter_filesystems_v2` sweep — snapshots are not filesystems and
    /// are skipped). Silent on success.
    ///
    /// # Errors
    ///
    /// [`Error::DatasetNotFound`] — no such dataset.
    pub fn unset_deleg(
        &mut self,
        name: &str,
        entries: &[DelegEntry],
        recursive: bool,
        txg: Txg,
    ) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        dsl_deleg_unset(&mut self.pool, dsobj, entries, txg)?;
        if recursive {
            let full = self.pool.resolve_name(name)?;
            for child in self.pool.descendants_of(&full)? {
                if let Some(child_dsobj) = self.pool.dataset_by_name(&child) {
                    let child_dsobj = child_dsobj.dsobj;
                    dsl_deleg_unset(&mut self.pool, child_dsobj, entries, txg)?;
                }
            }
        }
        Ok(())
    }

    // -- properties (C `zfs set` / `zfs get`) -----------------------------

    /// K5 §8 D14 — `zfs holds [-r] <head>@<snap>`: the holds on the named
    /// head snapshot and, when `recursive`, on every descendant
    /// `child@<snap>` that exists — head first, then the descendants in name
    /// order (C `zfs_do_holds` → `zfs_for_each` + `holds_callback`).
    ///
    /// The head-existence discriminator mirrors C `zfs_for_each`: the
    /// non-recursive path opens `head@snap` (missing → [`Error::DatasetNotFound`]);
    /// the recursive path opens the *head* (missing → [`Error::DatasetNotFound`])
    /// and otherwise collects from the descendants — an empty collection is a
    /// **success** (C rc 0, `no datasets available`), not an error.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `snap_name` is not a `head@snap` form;
    /// - [`Error::DatasetNotFound`] — the head (recursive) or the
    ///   `head@snap` snapshot (non-recursive) does not exist.
    #[must_use]
    pub fn holds_on(
        &self,
        snap_name: &str,
        recursive: bool,
    ) -> OxideResult<Vec<(String, Vec<DslUserHold>)>> {
        let (head, snap) = snap_name.split_once('@').ok_or(Error::InvalidArgument)?;
        let full_head = self.pool.resolve_name(head)?;
        if !recursive {
            let full = format!("{full_head}@{snap}");
            let ds = self
                .pool
                .dataset_by_name(&full)
                .ok_or(Error::DatasetNotFound)?;
            let holds = user_get_holds(&self.pool, ds.dsobj)?;
            return Ok(vec![(full, holds)]);
        }
        // Recursive: `descendants_of` is the head-existence check (C
        // `zfs_for_each` opens the truncated head); a missing head is
        // `DatasetNotFound`, a present head with no `@snap` node is `Ok([])`.
        let fs_list = self.pool.descendants_of(&full_head)?;
        let mut rows = Vec::new();
        for fs in fs_list {
            let full = format!("{fs}@{snap}");
            if let Some(ds) = self.pool.dataset_by_name(&full) {
                let holds = user_get_holds(&self.pool, ds.dsobj)?;
                rows.push((full, holds));
            }
        }
        Ok(rows)
    }

    /// K5 §8 D12 — `zfs hold -r <tag> <head>@<snap>`: hold `tag` on the head
    /// snapshot `<head>@<snap>` and on every descendant snapshot
    /// `<child>@<snap>` that exists (C `zfs_hold`: each node is added "if
    /// it exists" — a missing head snapshot is **not** an error when a
    /// descendant carries the snapshot; only a zero-entry collection fails,
    /// C `zfs_hold`'s ENOENT). The kernel check phase is all-or-nothing:
    /// the first already-held snapshot aborts, nothing is applied (C
    /// `dsl_dataset_user_hold`).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `snap_name` is not a `head@snap`
    ///   snapshot, or a tag failing [`validate_hold_tag`](oxidefs_zfs::dsl);
    /// - [`Error::DatasetNotFound`] — the head dataset is missing, or no
    ///   node in the tree carries the snapshot (C `zfs_hold`'s empty
    ///   collection → ENOENT);
    /// - [`Error::AlreadyExists`] — the tag is already held on a snapshot
    ///   (C EEXIST, `cannot hold snapshot '<name>': tag already exists on
    ///   this dataset` — `<name>` is *that* snapshot, see
    ///   [`Self::first_held_recursive`]).
    pub fn hold_recursive(&mut self, snap_name: &str, tag: &str, txg: Txg) -> OxideResult<()> {
        let dsobjs = self.recursive_snap_dsobjs(snap_name)?;
        if dsobjs.is_empty() {
            return Err(Error::DatasetNotFound);
        }
        user_hold_many(&mut self.pool, &dsobjs, tag, now_secs(), txg)
    }

    /// K5 §8 D13 — `zfs release -r <tag> <head>@<snap>`: release `tag` from
    /// the head snapshot and every descendant snapshot that exists (C
    /// `zfs_release` / `zfs_release_one`): per-node classification (missing
    /// snapshot / not held / held) with the iteration continuing; a
    /// non-empty release set releases all (silent); an empty one reports
    /// the **last** node's error (head first) — not-held → `NotFound` (C
    /// ESRCH, `no such tag on this dataset`), missing snapshot →
    /// `DatasetNotFound` (C ENOENT, `dataset does not exist`).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `snap_name` is not a `head@snap`
    ///   snapshot;
    /// - [`Error::DatasetNotFound`] — the head dataset is missing, or
    ///   nothing was released and the last node's snapshot is missing;
    /// - [`Error::NotFound`] — nothing was released and the last node is
    ///   not held (C ESRCH).
    pub fn release_recursive(&mut self, snap_name: &str, tag: &str, txg: Txg) -> OxideResult<()> {
        let (head, snap) = snap_name.rsplit_once('@').ok_or(Error::InvalidArgument)?;
        user_release_many(&mut self.pool, head, snap, tag, txg)
    }

    /// K5 §8 D12 — the recursive collection (C `zfs_hold_one` /
    /// `zfs_release_one` over `zfs_iter_filesystems_v2`): the dsobjs of
    /// every node in the head's tree carrying the snapshot — head first,
    /// then the descendants in name order. A node without the snapshot is
    /// **skipped** (C adds each "if it exists"), the head included: a
    /// missing head snapshot yields an empty collection, which is the C
    /// `zfs_hold` ENOENT case the caller reports.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `snap_name` has no `head@snap` form;
    /// - [`Error::DatasetNotFound`] — the head dataset is missing.
    pub(super) fn recursive_snap_dsobjs(&self, snap_name: &str) -> OxideResult<Vec<u64>> {
        let (head, snap) = snap_name.rsplit_once('@').ok_or(Error::InvalidArgument)?;
        let full_head = self.pool.resolve_name(head)?;
        let heads = self.pool.descendants_of(&full_head)?;
        let mut dsobjs = Vec::new();
        for fs in &heads {
            let snap_full = format!("{fs}@{snap}");
            if let Some(ds) = self.pool.dataset_by_name(&snap_full) {
                dsobjs.push(ds.dsobj);
            }
        }
        Ok(dsobjs)
    }

    /// K5 §8 D12 — the first snapshot (head first) of the recursive
    /// collection already holding `tag`, if any. C `zfs_hold_nvl` reports
    /// the per-snapshot EEXIST with *that* snapshot's name — probed:
    /// `cannot hold snapshot '<child>@<snap>': tag already exists on this
    /// dataset` when only the child is held.
    #[must_use]
    pub fn first_held_recursive(&self, snap_name: &str, tag: &str) -> Option<String> {
        let (head, snap) = snap_name.rsplit_once('@')?;
        let full_head = self.pool.resolve_name(head).ok()?;
        let fs_list = self.pool.descendants_of(&full_head).ok()?;
        fs_list
            .into_iter()
            .map(|fs| format!("{fs}@{snap}"))
            .find(|name| {
                self.pool
                    .dataset_by_name(name)
                    .is_some_and(|ds| ds.userholds.contains_key(tag))
            })
    }

    // -- volumes (C `zfs create -V -s`) -----------------------------------

    /// Create a volume (zvol) dataset (C `zfs create -V -s <size>`): the
    /// full `volsize` is reserved up front, the data object allocated at
    /// `volblocksize`, and the volume re-opened by name (the round-trip
    /// durability check).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name; a `volsize` that
    ///   is zero or not a multiple of `volblocksize`; a `volblocksize`
    ///   that is not a power of two in range;
    /// - [`Error::AlreadyExists`] — the dataset exists;
    /// - [`Error::NoSpaceLeft`] — the pool cannot hold the reservation;
    /// - [`Error::DatasetNotFound`] — the parent does not.
    pub fn create_volume(
        &mut self,
        name: &str,
        volsize: u64,
        volblocksize: u64,
        txg: Txg,
    ) -> OxideResult<Volume> {
        Volume::create(&mut self.pool, name, volsize, volblocksize, txg)
    }

    /// Read `len` bytes at `offset` from a volume (C `zvol_read`): a hole
    /// reads zeros; reading past the end is rejected.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — past the end;
    /// - [`Error::Corrupt`] — a block of the wrong size.
    pub fn volume_read(
        &self,
        vol: &Volume,
        offset: u64,
        len: u64,
        txg: Txg,
    ) -> OxideResult<Vec<u8>> {
        vol.read(&self.pool, offset, len, txg)
    }

    /// Write `data` at `offset` into a volume (C `zvol_write`): a
    /// partial block is read-modify-wrote at the `volblocksize` boundary.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — the write exceeds the volume;
    /// - [`Error::Corrupt`] — a block of the wrong size.
    pub fn volume_write(
        &mut self,
        vol: &Volume,
        offset: u64,
        data: Vec<u8>,
        txg: Txg,
    ) -> OxideResult<()> {
        vol.write(&mut self.pool, offset, data, txg)
    }

    /// The default zvol block size (`ZVOL_DEFAULT_VOLBLOCKSIZE`).
    #[must_use]
    pub fn default_volblocksize() -> u64 {
        ZVOL_DEFAULT_VOLBLOCKSIZE
    }
}

/// K5 §8 D15 — the outcome of a recursive snapshot (C `zfs snapshot -r`):
/// success, or the snapshots that already existed (all-or-nothing — nothing
/// was created when these exist).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecursiveSnapshot {
    /// Every node's snapshot was created (C: silent success, rc 0).
    Created,
    /// One or more nodes already carried the snapshot — **nothing was
    /// created**; the names are in tree order (head first, then
    /// descendants), as C reports them.
    AlreadyExists(Vec<String>),
}

/// The outcome of a `zfs receive` (C `dmu_recv_end_sync` / `dmu_recv_cleanup_ds`):
/// a completed receive, or a resumable receive that truncated (the partial
/// dataset is kept `INCONSISTENT` with its advanced resume state — C
/// `dmu_recv_cleanup_ds`'s `drc_resumable && drc_should_save` keep branch). The
/// CLI renders `Completed` as silent rc 0 and `Truncated` as the pinned
/// "partially received snapshot is saved" text with the resume token.
#[derive(Debug, Clone)]
pub enum ReceiveOutcome {
    /// The stream replayed to a clean `DRR_END`; the target is consistent and
    /// any resume state is cleared (C `dmu_recv_end_sync`), so the
    /// `receive_resume_token` property reads `-`.
    Completed,
    /// A resumable receive truncated mid-stream (C `dmu_recv_cleanup_ds`'s
    /// keep branch, `drc_resumable && drc_should_save && !BP_IS_HOLE`): the
    /// partial dataset is kept `INCONSISTENT` with `token` as its advanced
    /// resume state (persisted). `zfs send -t <token>` resumes it.
    Truncated { token: ResumeToken },
}

// ─────────────────────────────────────────────────────────────────────
// `AnyPool` — the unified pool handle for the dataset verbs
// ─────────────────────────────────────────────────────────────────────

/// K5 §8 D14 — render `zfs holds` rows exactly like C `print_holds`
/// (zfs_main.c): non-scripted output pads the `NAME`/`TAG` columns to the
/// longest name / tag (+2 spaces between columns) and shows a locale
/// `strftime("%a %b %e %H:%M %Y")` timestamp; scripted (`-H`) is
/// tab-separated with no padding; parsable (`-p`) shows the epoch seconds.
/// An empty row set yields the zero-width header (`NAME  TAG  TIMESTAMP`).
#[must_use]
pub fn holds_stdout(rows: &[(String, Vec<DslUserHold>)], scripted: bool, parsable: bool) -> String {
    let mut nwidth: usize = 0;
    let mut tagwidth: usize = 0;
    for (name, holds) in rows {
        nwidth = nwidth.max(name.len());
        for h in holds {
            tagwidth = tagwidth.max(h.tag.len());
        }
    }
    let mut out = String::new();
    if !scripted {
        out.push_str(&format!(
            "{:<w$}  {:<tw$}  TIMESTAMP\n",
            "NAME",
            "TAG",
            w = nwidth,
            tw = tagwidth
        ));
    }
    for (name, holds) in rows {
        for h in holds {
            let ts = if parsable {
                h.time.to_string()
            } else {
                hold_timestamp(h.time)
            };
            if scripted {
                out.push_str(&format!("{}\t{}\t{}\n", name, h.tag, ts));
            } else {
                out.push_str(&format!(
                    "{:<w$}  {:<tw$}  {}\n",
                    name,
                    h.tag,
                    ts,
                    w = nwidth,
                    tw = tagwidth
                ));
            }
        }
    }
    out
}

/// C `print_holds`'s non-parsable timestamp: `strftime("%a %b %e %H:%M %Y",
/// localtime_r(&t))` — locale-aware, so it is run through libc to match C
/// byte-for-byte. `setlocale(LC_ALL, "")` first adopts the environment locale
/// (as real `zfs` does in `main`) so `%a`/`%b` are not pinned to the
/// process-default "C" (English) locale.
pub(super) fn hold_timestamp(epoch: u64) -> String {
    unsafe {
        libc::setlocale(libc::LC_ALL, CString::new("").unwrap().as_ptr());
        let t = libc::time_t::try_from(epoch).unwrap_or(0);
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return String::new();
        }
        let fmt = CString::new("%a %b %e %H:%M %Y").unwrap();
        let mut buf = [0u8; 64];
        let n = libc::strftime(
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            fmt.as_ptr(),
            &tm,
        );
        String::from_utf8_lossy(&buf[..n as usize]).into_owned()
    }
}

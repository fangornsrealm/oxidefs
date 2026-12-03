// SPDX-License-Identifier: MIT OR Apache-2.0
//! Dataset lifecycle — `Zfs::init` / `mount` (zfsfs + C layouts) / close.

use super::*;

impl Zfs {
    /// Create a fresh dataset on a vdev of `vdev_size` (C `zfs_dataset_create`
    /// + the objset/znode/ZAP bootstrap): the dataset's DMU objset, the
    /// header object, the root-directory znode, and the root-directory ZAP.
    ///
    /// # Errors
    ///
    /// - [`Error::NoSpaceLeft`] — the vdev is too small for the bootstrap;
    /// - the mapped ZIO error on a write failure.
    pub fn init(
        vdev_size: u64,
        arc: ArcCache,
        exec: impl ZioExecutor + Send + Sync + 'static,
        txg: Txg,
        now: u64,
    ) -> OxideResult<Zfs> {
        let os_id: u64 = 1;
        let blocksize = ZFS_DATASET_BLOCKSIZE;
        let mut os = Objset::create(vdev_size, blocksize)?;
        debug_assert_eq!(os.id(), os_id);

        // Object 3 block 0 — the dataset header (the ZIL header is zeroed;
        // the `next_zoid` counter starts past the reserved 1..=4).
        let header = ZfsHeader::new(1, ZFS_FIRST_ZOID);
        os.write(
            ZFS_HEADER_OBJECT,
            0,
            pad(header.to_bytes(), blocksize as usize),
            txg,
            &arc,
            &exec,
        )?;

        // Object 1 block 2 — the root-directory znode record.
        let root_rec = dir_record(ZFS_ROOT_OBJECT, now, 0, 0, 0o755);
        os.write(
            ZFS_ZNODE_OBJECT,
            ZFS_ROOT_OBJECT,
            pad(root_rec.to_bytes(), blocksize as usize),
            txg,
            &arc,
            &exec,
        )?;

        // Object 2 block 0 — the root-directory ZAP (a fresh micro header).
        let micro = micro_zap_block0(blocksize)?;
        os.write(ZFS_ROOT_OBJECT, 0, micro, txg, &arc, &exec)?;

        let sb = *os.close();

        let shared = Arc::new(Shared {
            arc,
            exec: Arc::new(ErasedExecutor::new(exec)),
            os_id,
            blocksize,
            vdev_size,
        });
        let weak = Arc::downgrade(&shared);
        let mut zil = Zilog::new(os_id, blocksize);
        zil.set_replay(Box::new(ZfsReplay { core: weak.clone() }));
        zil.get_data = Some(Box::new(ZfsGetData { core: weak }));

        Ok(Zfs {
            inner: Inner {
                sb,
                os_id,
                root: ZFS_ROOT_OBJECT,
                header,
                zil,
                shared,
                blocksize,
                space_sink: None,
                layout: Layout::Zfsfs,
                snap_txg: None,
                data_map: alloc::vec::Vec::new(),
                is_clone: false,
            },
        })
    }

    /// Open (mount) an existing dataset on the device (C `zfs_mount`): load
    /// the superblock + header, restore the ZIL from the header, and
    /// **crash-replay** any un-replayed intent-log records (idempotently)
    /// before crash-cleaning the stale log space.
    ///
    /// This is the **standalone-vdev** special case: the superblock is read
    /// from the device and the dataset is the pool's first objset (`os_id =
    /// 1`). Mounting over an *already-loaded* pool superblock and an
    /// arbitrary dataset objset id is [`Zfs::mount_objset`].
    ///
    /// # Errors
    ///
    /// - [`Error::Corrupt`] — a bad header (magic) or superblock;
    /// - [`Error::Io`] / [`Error::NotSupported`] — a replayed record failed
    ///   (the open aborts, matching the C `zil_replay` behavior);
    /// - the mapped ZIO error on a read / write failure.
    pub fn mount(
        arc: ArcCache,
        exec: impl ZioExecutor + Send + Sync + 'static,
        txg: Txg,
    ) -> OxideResult<Zfs> {
        let sb = read_superblock(&exec, txg)?;
        Self::mount_core(arc, exec, sb, 1, txg)
    }

    /// Open (mount) a dataset over an **already-loaded** pool superblock `sb`
    /// and an **arbitrary** objset id `os_id` (C `dmu_objset_open`): the
    /// **in-pool** path, where the pool's superblock is provided and the
    /// dataset is one of many objsets (its `dsobj`) rather than the
    /// standalone-vdev special case (`Zfs::mount`, objset 1 over a freshly-
    /// read superblock).
    ///
    /// The superblock is not re-read from the device: it is taken by value
    /// from the caller (the DSL layer's already-loaded pool superblock).
    ///
    /// # Errors
    ///
    /// As [`Zfs::mount`], plus:
    ///
    /// - [`Error::NotFound`] — no objset with `os_id` in `sb`.
    pub fn mount_objset(
        arc: ArcCache,
        exec: impl ZioExecutor + Send + Sync + 'static,
        sb: DmuSuperblock,
        os_id: u64,
        txg: Txg,
    ) -> OxideResult<Zfs> {
        Self::mount_core(arc, exec, sb, os_id, txg)
    }

    /// Open (mount) a **C-layout ZPL** dataset over an **already-loaded** pool
    /// superblock `sb` and objset id `os_id` (K9 G3.3 I2): the A→B in-pool
    /// read path, where the dataset's znodes are C dnodes (bonus = the 264-
    /// byte legacy ZPL SA bonus, a directory's child ZAP in the dir znode's
    /// own object) rather than the zfsfs-native object map.
    ///
    /// A C dataset has **no** zfsfs header object (object 3) and **no** ZIL —
    /// so unlike [`Self::mount_core`] this performs no header / ZIL I/O and
    /// no replay: the `ZfsHeader` / `Zilog` fields are dummies, unused by the
    /// C read path (`getattr` / `znode` / `readdir` / `lookup` / `read`) or
    /// the C write path (I3: `create` / `mkdir` / `unlink` / `rmdir` /
    /// `rename` / `link` / `write` / `truncate` / `setattr` — the DMU ops are
    /// write-through, so there is no ZIL to log to or header to write back).
    /// The zfsfs-table-backed operations (quota / projid setters, `recv`)
    /// still refuse with [`Error::NotSupported`].
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no objset with `os_id` in `sb`.
    pub fn mount_c(
        arc: ArcCache,
        exec: impl ZioExecutor + Send + Sync + 'static,
        sb: DmuSuperblock,
        os_id: u64,
        txg: Txg,
    ) -> OxideResult<Zfs> {
        // Verify the objset exists (the open also loads the dnode registry);
        // no header / ZIL I/O (a C dataset carries neither).
        let sb = {
            let os = Objset::open(sb, &arc, os_id, txg, &exec)?;
            os.close()
        };
        // The C root zoid (the master node's micro-ZAP `ROOT` entry) — a
        // live C dataset's root is **not** the zfsfs-conventional object 2
        // (OpenZFS allocates it after the reserved 1–36; 34 in the golden
        // layout). Any error (a simplified fixture's master node without a
        // ZAP, or a master node without the entry) falls back to the zfsfs
        // convention, keeping both layouts' read paths working.
        let root = c_root_zoid(&arc, &exec, &sb, os_id, txg);
        let blocksize = ZFS_DATASET_BLOCKSIZE;
        let shared = Arc::new(Shared {
            arc,
            exec: Arc::new(ErasedExecutor::new(exec)),
            os_id,
            blocksize,
            vdev_size: sb.vdev_size,
        });
        Ok(Zfs {
            inner: Inner {
                sb: *sb,
                os_id,
                root,
                // Dummies: a C dataset has no header object / ZIL; the C
                // read path never touches these (the mutation gate refuses
                // before any ZIL / header write could happen).
                header: ZfsHeader::new(1, ZFS_FIRST_ZOID),
                zil: Zilog::new(os_id, blocksize),
                shared,
                blocksize,
                space_sink: None,
                layout: Layout::C,
                snap_txg: None,
                data_map: alloc::vec::Vec::new(),
                is_clone: false,
            },
        })
    }

    /// The shared open path for both [`Zfs::mount`] and [`Zfs::mount_objset`]:
    /// load the header + ZIL from an already-loaded superblock `sb` for objset
    /// `os_id`, crash-replay any un-replayed intent-log records (idempotently)
    /// before crash-cleaning the stale log space, and persist the
    /// (crash-cleaned) header + superblock so the durable state reflects the
    /// replay.
    ///
    /// `exec` is borrowed for the header read, then moved into the (erased) I/O
    /// context; all borrows complete before the move.
    pub(super) fn mount_core(
        arc: ArcCache,
        exec: impl ZioExecutor + Send + Sync + 'static,
        sb: DmuSuperblock,
        os_id: u64,
        txg: Txg,
    ) -> OxideResult<Zfs> {
        let blocksize = ZFS_DATASET_BLOCKSIZE;
        let mut sb = sb;

        // The header (object 3, block 0).
        let mut os = Objset::open(sb.clone(), &arc, os_id, txg, &exec)?;
        let block = os.read(ZFS_HEADER_OBJECT, 0, txg, &arc, &exec)?;
        sb = *os.close();
        if block.len() < ZfsHeader::SIZE {
            return Err(Error::Corrupt);
        }
        let mut header = ZfsHeader::from_bytes(&block);
        if header.magic != ZFS_HEADER_MAGIC {
            return Err(Error::Corrupt);
        }

        let shared = Arc::new(Shared {
            arc,
            exec: Arc::new(ErasedExecutor::new(exec)),
            os_id,
            blocksize,
            vdev_size: sb.vdev_size,
        });
        let weak = Arc::downgrade(&shared);
        let mut zil = Zilog::with_header(os_id, blocksize, header.zh);
        zil.set_replay(Box::new(ZfsReplay { core: weak.clone() }));
        zil.get_data = Some(Box::new(ZfsGetData { core: weak }));

        // The open path: replay the un-replayed records, then crash-clean.
        zil.reset(&mut sb, shared.exec.as_ref())?;
        header.zh = zil.header;

        let inner = Inner {
            sb,
            os_id,
            root: ZFS_ROOT_OBJECT,
            header,
            zil,
            shared,
            blocksize,
            space_sink: None,
            layout: Layout::Zfsfs,
            snap_txg: None,
            data_map: alloc::vec::Vec::new(),
            is_clone: false,
        };
        let mut zfs = Zfs { inner };
        // Persist the (crash-cleaned) header + superblock so the durable
        // state reflects the replay.
        zfs.persist_header_and_sb(txg)?;
        Ok(zfs)
    }

    /// Wire the dataset's pool-space sink (K5 D3.3/D3.4): subsequent
    /// writes (block births) and unlink / rmdir (block kills) are reported
    /// to `sink` (the DSL layer's `used` / `refer` / breakdown
    /// accounting). Non-breaking: a dataset created without a sink
    /// behaves exactly as before.
    #[must_use]
    pub fn with_space_sink(mut self, sink: Arc<dyn SpaceSink>) -> Self {
        self.inner.space_sink = Some(sink);
        self
    }

    /// Wire the dataset's newest-snapshot creation txg (K5 I1): the COW birth
    /// gate the data plane keys on. A non-hole block with `birth <= snap_txg`
    /// is snapshot-shared, so `write_data` COWs it to a fresh allocation
    /// (keeping the snapshot's old bytes) and `free_zoid` keeps it on disk
    /// (releasing only the head-unique blocks). A head with no snapshot is
    /// sink-less for this gate — the caller omits the call and [`Self::snap_txg`]
    /// reports [`Txg::INITIAL`].
    #[must_use]
    pub fn with_snap_txg(mut self, txg: Txg) -> Self {
        self.inner.snap_txg = Some(txg);
        self
    }

    /// The dataset's newest-snapshot creation txg (K5 I1), or [`Txg::INITIAL`]
    /// when the head has no snapshot: the COW birth gate's `snap_txg` (a
    /// block with `birth <=` this slot is shared, `birth >` it unique).
    #[must_use]
    pub fn snap_txg(&self) -> Txg {
        self.inner.snap_txg.unwrap_or(Txg::INITIAL)
    }

    /// Wire the clone's data-object map (K5 I2): the `(zoid, data-object id)`
    /// pairs for this namespace's data objects, `sync_clone`d from the
    /// origin snapshot's at clone time. A head omits this call (identity:
    /// a zoid's data object is object `zoid` itself). Marking the namespace
    /// a clone also arms the `free_zoid` shared-record guard (the znode
    /// table + root ZAP are shared with the head, so only the clone's own
    /// data object is freed on a file free).
    #[must_use]
    pub fn with_clone_data_map(mut self, data_map: alloc::vec::Vec<(u64, u64)>) -> Self {
        self.inner.data_map = data_map;
        self.inner.is_clone = true;
        self
    }

    /// Whether this namespace is a clone (K5 I2): its data objects are the
    /// clone's own (`sync_clone`d from the snapshot's), shared with the head
    /// at the block level, COW'd on write.
    #[must_use]
    pub fn is_clone(&self) -> bool {
        self.inner.is_clone
    }

    /// Close the dataset, handing back the pool superblock (every write is
    /// already durable, so this is a hand-off, not a flush).
    ///
    /// Also returns the dataset's objset object registry (the durable
    /// record's `objects` map: `objid → dnode offset`) — the in-pool
    /// data-plane space free (`DslPool::free_dataset_objset_objects`,
    /// the `ZplMount` commit's space-side close) reads it to free the
    /// dataset's objects and return their blocks to the pool's space
    /// allocator. `None` = the record is absent from the superblock
    /// (should not happen on the close path; the caller treats it as a
    /// no-op).
    pub fn close(self) -> (DmuSuperblock, Option<alloc::collections::BTreeMap<u64, u64>>) {
        let registry = self
            .inner
            .sb
            .objset(self.inner.os_id)
            .map(|r| r.objects.clone());
        (self.inner.sb, registry)
    }

    /// The dataset's root-directory zoid (K9 G3.3 follow-up):
    /// [`ZFS_ROOT_OBJECT`] (2) in the zfsfs layout; the master node's
    /// micro-ZAP `ROOT` entry in a C layout (a live C dataset's root is 34
    /// in the golden layout, **not** the zfsfs convention). The front-end's
    /// path resolution and root-relative ops key off this.
    #[must_use]
    pub fn root(&self) -> u64 {
        self.inner.root
    }

    /// Register this dataset's encryption key on the shared ARC (keyed by the
    /// dataset's objset id — [`Self::os_id`] through the shared context):
    /// the cipher, the **master key** (the HKDF base for the per-block data
    /// key, C `zio_do_crypt_data`), and the dataset's stable write salt
    /// (C reuses `zk_salt`; read blocks use their blkptr's salt). Must be
    /// called after [`Zfs::mount`] (or [`Zfs::init`]) and **before** any
    /// encrypted block of the dataset is read or written (the write path's
    /// encryption flag is the presence of this registration, and the read
    /// path's key lookup uses it).
    pub fn set_dataset_key(
        &self,
        crypt: crate::crypt::ZioCrypt,
        key: Vec<u8>,
        salt: [u8; crate::crypt::ZIO_DATA_SALT_LEN],
    ) {
        let shared = &self.inner.shared;
        shared.arc.set_dataset_key(shared.os_id, crypt, key, salt);
    }

    /// The dataset's DMU objset id (the key under which its encryption key
    /// is registered in the shared ARC, and the `zb_objset` of every block
    /// the dataset reads / writes).
    #[must_use]
    pub fn os_id(&self) -> u64 {
        self.inner.os_id
    }

    // -- read path (C `zfs_znode` / `zfs_vop_*`) --------------------------
}

/// The C ZPL root zoid (K9 G3.3 follow-up): the master node's (object
/// [`ZFS_ZNODE_OBJECT`]) micro-ZAP `ROOT` entry — a live C dataset's root is
/// **not** the zfsfs-conventional [`ZFS_ROOT_OBJECT`] (2) (OpenZFS allocates
/// it after the reserved 1–36; 34 in the golden layout). Any error (a
/// simplified fixture's master node without a ZAP, or a master node without
/// the entry) falls back to the zfsfs convention, keeping both layouts' read
/// paths working.
pub(super) fn c_root_zoid<E: ZioExecutor + Send + Sync>(
    arc: &ArcCache,
    exec: &E,
    sb: &DmuSuperblock,
    os_id: u64,
    txg: Txg,
) -> u64 {
    let io = ZapIo::new(txg, arc, exec);
    Zap::open(sb.clone(), os_id, ZFS_ZNODE_OBJECT, &io)
        .and_then(|mut zap| zap.lookup(b"ROOT", &io))
        .unwrap_or(ZFS_ROOT_OBJECT)
}

// ─────────────────────────────────────────────────────────────────────
// Substrate helpers (drive the by-value Objset / Zap through the context)
// ─────────────────────────────────────────────────────────────────────

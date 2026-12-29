// SPDX-License-Identifier: MIT OR Apache-2.0
//! ZPL (Layer 8) — one dataset per vdev, the mount surface, CLI error wording.

use super::*;

/// The vdev file backing a ZPL dataset named `name` under `root`
/// (`<root>/fs/<name>.vdev`).
#[must_use]
pub fn zpl_vdev_path(root: &Path, name: &str) -> PathBuf {
    root.join("fs").join(format!("{name}.vdev"))
}

/// Create a fresh ZPL dataset on a new vdev file (C `zfs create` + first
/// mount): pre-size the file, write the bootstrap (header, root znode,
/// root ZAP) with the fixed creation time.
///
/// # Errors
///
/// - [`Error::AlreadyExists`] — the vdev file already holds a dataset;
/// - [`Error::NoSpaceLeft`] — the vdev is too small for the bootstrap;
/// - [`Error::Io`] — a file-system error creating / pre-sizing the file.
pub fn zpl_create(root: &Path, name: &str, size: u64, txg: Txg) -> OxideResult<Zfs> {
    let path = zpl_vdev_path(root, name);
    if path.is_file() {
        return Err(Error::AlreadyExists);
    }
    fs::create_dir_all(path.parent().expect("a joined path has a parent")).map_err(map_io)?;
    fs::File::create(&path)
        .map_err(map_io)?
        .set_len(size)
        .map_err(map_io)?;
    let io = FileBlockIo::open(&path, BLOCK_SIZE).map_err(map_io)?;
    Zfs::init(
        size,
        ArcCache::new(ARC_TARGET),
        BlockIoExecutor::new(Box::new(io)),
        txg,
        FIXED_NOW,
    )
}

/// Mount (open) an existing ZPL dataset by name under `root` (C
/// `zfs_mount`): load the superblock + header, crash-replay the ZIL, and
/// crash-clean the stale log space.
///
/// K5 D3.3/D3.4: when the dataset is a record of a registered DSL pool
/// (e.g. `tank/data` under pool `tank`), the dataset is wired to a
/// [`SpaceSink`] so its writes (block births) and unlinks (block kills)
/// keep the pool's `used` / `refer` accounting live — the dataset's own
/// dir (a clone's unique space charges the clone's own dir, as in C's
/// `dsl_dataset_apply_deltas`). A standalone dataset (no pool record)
/// mounts sink-less, exactly as before.
///
/// # Errors
///
/// - [`Error::NotFound`] — no such dataset vdev file;
/// - [`Error::Corrupt`] — a bad header or superblock;
/// - [`Error::Io`] — a read failure on the vdev.
pub fn zpl_mount(root: &Path, name: &str, txg: Txg) -> OxideResult<Zfs> {
    let path = zpl_vdev_path(root, name);
    if !path.is_file() {
        return Err(Error::NotFound);
    }
    // K5 I2: a descriptor (a snapshot / clone) opens the **holder** with its
    // `(zoid, data-object)` map + COW birth gate wired; a real vdev opens in
    // place (the head's identity objects).
    let sc = read_sidecar(&path)?;
    let (mount_target, gate, data_map) = match sc {
        Some(sc) => (sc.origin_head, Some(Txg::from_u64(sc.gate)), Some(sc.map)),
        None => (name.to_string(), None, None),
    };
    let io = FileBlockIo::open(&zpl_vdev_path(root, &mount_target), BLOCK_SIZE).map_err(map_io)?;
    let mut zfs = Zfs::mount(
        ArcCache::new(ARC_TARGET),
        BlockIoExecutor::new(Box::new(io)),
        txg,
    )?;
    if let Some(gate) = gate {
        zfs = zfs.with_snap_txg(gate);
    }
    if let Some(map) = data_map {
        zfs = zfs.with_clone_data_map(map);
    }
    if let Some(sink) = zpl_space_sink(root, name, txg) {
        zfs = zfs.with_space_sink(sink);
    }
    if let Some(slot) = zpl_snap_txg(root, name, txg) {
        // Upgrade-only: a descriptor's gate (above) is authoritative; this
        // only arms a real-vdev head's gate from its snapshots.
        if slot > zfs.snap_txg() {
            zfs = zfs.with_snap_txg(slot);
        }
    }
    Ok(zfs)
}

/// A mounted ZPL dataset (K9 G3.3 follow-up), in one of two places:
/// standalone (its own vdev file) or in-pool (a C-layout dataset inside an
/// imported SPA pool). Both expose the same [`Zfs`] data plane (via
/// [`Deref`] / [`DerefMut`]); [`Self::commit`] is what makes an in-pool
/// mount's writes C-visible (a standalone mount is already durable).
pub enum ZplMount {
    /// A standalone dataset vdev under `<root>/fs/` (the existing surface).
    Standalone(Zfs),
    /// A C-layout dataset inside an imported SPA pool (`<pool>/<ds>`): the
    /// pool (kept open so it can be synced), the dataset's dsobj, and the
    /// [`Zfs`] engine over the dataset's data objset.
    InPool {
        /// The [`Zfs`] engine (the data plane).
        zfs: Zfs,
        /// The imported SPA pool (the C data-objset's home).
        pool: SpaPool,
        /// The dataset's dsobj (the C data-objset id).
        dsobj: u64,
    },
}

impl Deref for ZplMount {
    type Target = Zfs;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Standalone(zfs) => zfs,
            Self::InPool { zfs, .. } => zfs,
        }
    }
}

impl DerefMut for ZplMount {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Standalone(zfs) => zfs,
            Self::InPool { zfs, .. } => zfs,
        }
    }
}

impl ZplMount {
    /// Split the mount into its [`Zfs`] data plane (always present) and — for
    /// an [`Self::InPool`] mount — the pool + dsobj needed to commit the
    /// dataset's writes back into the pool. `None` for a standalone mount
    /// (its vdev is write-through, so there is nothing to commit).
    ///
    /// This is the seam a long-lived daemon (the FUSE `oxidefsd`) uses: it
    /// hands the [`Zfs`] to the session, runs the loop, and on a clean
    /// unmount re-assembles the commit (`zfs.close()` → adopt the superblock
    /// → [`SpaPool::sync`]) from the kept pool + dsobj; on an aborted loop it
    /// drops everything (no commit).
    #[must_use]
    pub fn into_parts(self) -> (Zfs, Option<(SpaPool, u64)>) {
        match self {
            Self::Standalone(zfs) => (zfs, None),
            Self::InPool { zfs, pool, dsobj } => (zfs, Some((pool, dsobj))),
        }
    }

    /// Commit the mount's mutations back to their backing store (K9 G3.3
    /// follow-up): an in-pool mount adopts the closed superblock into the
    /// pool (marking the dataset dirty) and syncs the SPA (re-packing the
    /// dataset into the C-visible dnode array and refreshing the uberblock,
    /// so the writes are C-visible and re-importable). A standalone mount is
    /// already durable (its vdev is write-through), so this is a drop.
    ///
    /// # Errors
    ///
    /// As [`SpaPool::sync`] (the label / uberblock write).
    pub fn commit(self) -> OxideResult<()> {
        match self {
            Self::Standalone(zfs) => {
                let (_sb, _reg) = zfs.close();
                Ok(())
            }
            Self::InPool {
                zfs,
                mut pool,
                dsobj,
            } => {
                let (sb, registry) = zfs.close();
                let dsl = pool.spa.dsl_mut();
                dsl.adopt_dataset_objset_sb(dsobj, sb);
                // Remember the dataset's objset registry (its objects' dnode
                // offsets) on the dataset record — the space-side close of
                // the data plane (the `ZplMount` commit's counterpart,
                // `DslPool::free_dataset_objset_objects`, run when the
                // dataset is later destroyed) reads it to free the dataset's
                // objects and return their blocks to the pool's space
                // allocator. A `None` registry (a C-created dataset the data
                // plane never opened) leaves the field `None` (a no-op free).
                if let Some(reg) = registry {
                    if !reg.is_empty() {
                        if let Some(ds) = dsl.dataset_mut(dsobj) {
                            ds.objset_registry = Some(reg);
                        }
                    }
                }
                pool.sync()
            }
        }
    }
}

/// Mount a C-layout ZPL dataset **inside an imported SPA pool** (K9 G3.3
/// follow-up, the A→B in-pool data plane): `name` is the dataset's full
/// name (`<pool>/<ds>`); the pool is opened from its registered leaf
/// devices (the A→B import builds the dataset registry), the dataset's data
/// objset is opened, and a [`Zfs`] engine is handed out over it — the
/// front-end's C read / write translation (I2 / I3) then drives it. The
/// returned [`ZplMount`] must be [`ZplMount::commit`]ed (or dropped, for a
/// read-only op) so the writes are C-visible.
///
/// An **encrypted** dataset (its `keydata` property set — C `zfs create
/// -o encryption=...`) cannot be mounted without its root key: use
/// [`Self::zpl_mount_in_pool_keyed`] with the raw root key.
///
/// # Errors
///
/// - [`Error::PoolNotFound`] — the pool is not registered / importable;
/// - [`Error::DatasetNotFound`] — no such dataset in the pool;
/// - [`Error::InvalidArgument`] — the dataset is encrypted and no root key
///   was supplied;
/// - [`Error::Corrupt`] / the mapped ZIO error — a bad data-objset root or
///   a read failure.
pub fn zpl_mount_in_pool(root: &Path, name: &str, txg: Txg) -> OxideResult<ZplMount> {
    zpl_mount_in_pool_keyed(root, name, txg, None)
}

/// Mount a C-layout ZPL dataset inside an imported SPA pool with explicit
/// root-key delivery (the dataset-encryption surface, C `zfs create
/// -o encryption=<cipher>`): when the dataset persists a key bundle (its
/// `keydata` property), `root_key` (the **raw** root key — always 32 bytes,
/// `WRAPPING_KEY_LEN`; the AES core is always AES-256) is required — the
/// bundle is unwrapped under it and the **master key** (the HKDF base for
/// the per-block data key) + the bundle's salt registered with the dataset's
/// ARC key registry, so the data blocks decrypt on the read path and encrypt
/// on the write path.
/// A dataset without a `keydata` property ignores `root_key`.
///
/// The key registry is in-memory (per process): every CLI invocation that
/// touches an encrypted dataset must supply the root key again (the MVP's
/// delivery is the `OFS_DATASET_KEY` environment variable, a documented
/// divergence from C's interactive `keylocation=prompt`).
///
/// # Errors
///
/// - [`Error::PoolNotFound`] — the pool is not registered / importable;
/// - [`Error::DatasetNotFound`] — no such dataset in the pool;
/// - [`Error::InvalidArgument`] — the dataset is encrypted but no root key
///   was supplied, or the root key is mis-sized for its cipher;
/// - [`Error::Corrupt`] — the root key does not verify the wrapped key
///   data (a bad key), the `keydata` is malformed, or a bad data-objset
///   root;
/// - the mapped ZIO error — a read failure.
pub fn zpl_mount_in_pool_keyed(
    root: &Path,
    name: &str,
    txg: Txg,
    root_key: Option<&[u8]>,
) -> OxideResult<ZplMount> {
    // The pool name is the dataset name's first segment (`tank/data/child`
    // → `tank`) — `split_once` on the FIRST slash; a slashless name is
    // treated as its own (registered) pool.
    let pool_name = name.split_once('/').map(|(head, _)| head).unwrap_or(name);
    let mut pool = SpaPool::open(root, pool_name)?;
    let dsobj = pool
        .spa
        .dsl()
        .dataset_by_name(name)
        .map(|d| d.dsobj)
        .ok_or(Error::DatasetNotFound)?;

    // Dataset encryption, two on-disk key stores:
    //
    // 1. OX's own `keydata` property (a hex-encoded wrapped bundle — OX
    //    created the dataset with `OFS_DATASET_KEY`);
    // 2. the C **CKO** ZAP (C `dsl_crypt.c` / `zio_crypt.c`): a C-built pool
    //    stores the dataset's wrapped keydata in a standalone MOS ZAP named
    //    by the dsl_dir's `com.datto:crypto_key_obj` entry — read and
    //    unwrapped under the caller's raw root key.
    //
    // Either way the **master key** (the HKDF base for the per-block data
    // key) + the dataset's stable salt are registered on the shared ARC key
    // registry — the write path's encryption flag is the registration's
    // presence, and the read path's key lookup uses it. A dataset without
    // either key store is not encrypted and ignores `root_key`.
    //
    // The registration MUST precede the mount: `zpl_mount_c`'s own reads
    // (the master node's ZAP, the root znode) are encrypted blocks that
    // decrypt against this registration — so a C-encrypted dataset that has
    // not yet had its key registered cannot even be opened.
    // Register the dataset's key (when it is encrypted) — the mount's own
    // reads decrypt against this registration, so it must precede the mount.
    zpl_register_in_pool_key(&mut pool, name, dsobj, txg, root_key)?;

    // Now mount the data-objset (its reads decrypt against the registered
    // key, when the dataset is encrypted).
    let zfs = pool.spa.dsl_mut().zpl_mount_c(dsobj, txg)?;
    Ok(ZplMount::InPool { zfs, pool, dsobj })
}

/// Register a C-layout dataset's key with the shared ARC key registry
/// **before** mounting it (the shared half of
/// [`zpl_mount_in_pool_keyed`]'s key handling, so the in-pool send / receive
/// drivers can key an encrypted dataset the same way): when the dataset
/// persists a key bundle (its `keydata` property — OX's own create path) or
/// a C **CKO** ZAP entry (a C-built pool), the **master key** (the HKDF base
/// for the per-block data key) + the dataset's stable salt are registered,
/// so the mount's reads decrypt against it and the write path encrypts
/// against it. A dataset without either key store is not encrypted and
/// `root_key` is ignored.
///
/// The registration MUST precede the mount: the mount's own reads (the
/// master node's ZAP, the root znode) are encrypted blocks that decrypt
/// against this registration — so a C-encrypted dataset that has not yet
/// had its key registered cannot even be opened.
///
/// # Errors
///
/// - [`Error::InvalidArgument`] — the dataset is encrypted but no root key
///   was supplied, or the root key is mis-sized for its cipher;
/// - [`Error::Corrupt`] — the root key does not verify the wrapped key
///   data (a bad key) or the `keydata` is malformed;
/// - the mapped ZIO error — a read failure.
pub fn zpl_register_in_pool_key(
    pool: &mut SpaPool,
    name: &str,
    dsobj: u64,
    txg: Txg,
    root_key: Option<&[u8]>,
) -> OxideResult<()> {
    let dsl = pool.spa.dsl();
    // G-2: the key is per-**encryption root** (C `dsl_crypt.c`'s keyring),
    // not per dataset record. The head owns the key bundle (its `keydata`
    // property); every snapshot / clone of the head shares it, yet each
    // has its own `dsobj` (its own data-objset, the `zb_objset` the ARC
    // transform keys off — `arc.dataset_key(dsobj)`). Registering under
    // the mounted `dsobj` alone (the pre-G-2 behavior) left a snapshot /
    // clone mount with no key, so its encrypted block read failed with an
    // I/O error ("encrypted block for unregistered dataset"). Register
    // under the mounted dsobj *and* the head's — the two dsobjs a read of
    // this dataset family can resolve an encrypted block against (the
    // head's objset holds the shared blocks, the member's own holds its
    // materialized / COW'd blocks). The bundle is sourced from the **head**
    // (the encryption root — the only record that carries `keydata`),
    // never the pool.
    //
    // The head is discriminated by its `keydata`, NOT by `dd_origin_obj`:
    // in a C-style pool a plain head carries a spurious `dd_origin_obj`
    // (the pool's `$ORIGIN@$ORIGIN` bootstrap record), so `dd_origin != 0`
    // is not a clone-ness test — using it mis-resolved the head's own key
    // source to that origin (which has no `keydata`), so the key was never
    // registered and the "encrypted" dataset was written and read as
    // plaintext. `keydata` is the reliable marker: the head has it, and a
    // snapshot / clone never does.
    let head_name = encryption_head_name(dsl, dsobj, name).unwrap_or_else(|| name.to_string());
    let head_dsobj = dsl.dataset_by_name(&head_name).map(|d| d.dsobj).unwrap_or(dsobj);
    let mut scope = std::collections::BTreeSet::new();
    scope.insert(dsobj);
    scope.insert(head_dsobj);
    let source = head_name.clone();
    let (crypt, master, salt) = if let Some(keydata) = dataset_keydata(dsl, &source) {
        // OX's own `keydata` property (a hex-encoded wrapped bundle —
        // the dataset was created with `OFS_DATASET_KEY`).
        let root_key = root_key.ok_or(Error::InvalidArgument)?;
        let dk = oxidefs_zfs::crypt::DatasetKey::decode_hex(&keydata)?;
        let (crypt, master) = dk.unlock(root_key)?;
        (crypt, master, dk.salt)
    } else if let Some((crypt, master, salt)) = dsl.c_dataset_key(&source, root_key, txg)? {
        // The C **CKO** read path (C `dsl_crypt.c` / `zio_crypt.c`): a
        // C-built pool stores the dataset's wrapped keydata in a
        // standalone MOS ZAP named by the dsl_dir's
        // `com.datto:crypto_key_obj` entry — the raw root key (always 32
        // bytes — the AES core is always AES-256) unwraps the CKO's
        // wrapped master keydata. `None` (no error) means the dataset
        // is not C-encrypted and `root_key` is ignored.
        (crypt, master, salt)
    } else {
        // The source dataset is not encrypted (no `keydata` + no CKO):
        // nothing to register.
        return Ok(());
    };
    for obj in &scope {
        dsl.register_dataset_key(*obj, crypt, master.clone(), salt);
    }
    Ok(())
}

/// The **encryption head** name for a dataset in the key ring: the head
/// that owns the `keydata` property. A snapshot's head is the snapshot
/// name's `pool/head` prefix; a clone's head is the head of its origin
/// snapshot (the clone's `dd_origin_obj` points to the snapshot's dsobj,
/// whose name is `pool/head@tag`); a plain head is its own name.
fn encryption_head_name(dsl: &oxidefs_zfs::DslPool, dsobj: u64, name: &str) -> Option<String> {
    if let Some((head, _tag)) = name.rsplit_once('@') {
        return Some(head.to_string());
    }
    // Not a snapshot: either a plain head or a clone. `is_clone_dataset`
    // (NOT a raw `dd_origin_obj != 0`) is the clone test — in a C-style
    // pool a plain head carries a spurious `dd_origin_obj` (the pool's
    // `$ORIGIN@$ORIGIN` bootstrap record, `dp_origin_snap`), and
    // `is_clone_dataset` excludes exactly that, so a fresh head is
    // correctly *not* a clone. A genuine clone's origin is a snapshot
    // (`pool/head@tag`); its head is the `pool/head` part of that name.
    if dsl.is_clone_dataset(dsobj) {
        if let Some(ds) = dsl.dataset(dsobj) {
            let origin = ds.dd.dd_origin_obj;
            if let Some(snap) = dsl.dataset(origin) {
                if let Some((head, _tag)) = snap.name.rsplit_once('@') {
                    return Some(head.to_string());
                }
            }
        }
    }
    // A plain head: its own name (it carries its own `keydata`).
    Some(name.to_string())
}

/// The dataset's persisted key bundle (its `keydata` property value), when
/// it is encrypted (`keydata` set to anything other than the `none`
/// default).
fn dataset_keydata(dsl: &oxidefs_zfs::DslPool, name: &str) -> Option<String> {
    let ds = dsl.dataset_by_name(name)?;
    match ds.props.get("keydata") {
        Ok(DslPropValue::Str(v)) if v != "none" => Some(v),
        _ => None,
    }
}

/// The [`SpaceSink`] for the ZPL dataset `name` under `root` (K5
/// D3.3/D3.4): its DSL pool (the dataset record's owner) + the dataset's
/// dsobj. `None` when the dataset has no pool record (standalone datasets,
/// or a pool that is not registered) — the ZPL data plane then accounts
/// nothing beyond its own vdev.
pub(super) fn zpl_space_sink(
    root: &Path,
    name: &str,
    txg: Txg,
) -> Option<KernelArc<dyn SpaceSink>> {
    // The pool name is the dataset name's first segment (`tank/data/child`
    // → `tank`) — `split_once` on the FIRST slash; a slashless dataset
    // name is its own (unregistered) pool.
    let pool_name = name.split_once('/').map(|(head, _)| head).unwrap_or(name);
    let pool = Pool::open(root, pool_name, txg).ok()?;
    let dsobj = pool.dataset_dsobj(name).ok()?;
    // The kernel `Arc` has no stable `CoerceUnsized`, so the concrete sink
    // is coerced to the `dyn SpaceSink` object via the layout-safe
    // `space_sink_from_concrete` hand-off (see `oxidefs_kernel::blockio`'s
    // `Arc<dyn BlockIo>::from_concrete` for the same pattern).
    Some(space_sink_from_concrete(KernelArc::new(DslSpaceSink {
        pool: Arc::new(Mutex::new(pool.pool)),
        dsobj,
        txg,
    })))
}

/// The dataset's newest snapshot's creation txg (K5 I1) — the COW birth
/// gate's `snap_txg`. Resolved from the head's DSL record: its `snapnames`
/// map names each snapshot's dsobj, and the newest snapshot's
/// `ds_creation_txg` is the gate (`birth <= snap_txg` → shared, `> it` →
/// unique). `None` when the dataset has no pool record (standalone) or no
/// snapshot — then the gate is `Txg::INITIAL` and the COW / gated-free paths
/// behave exactly as before (in-place rewrites, unconditional frees).
pub(super) fn zpl_snap_txg(root: &Path, name: &str, txg: Txg) -> Option<Txg> {
    // The pool name is the dataset name's first segment (`tank/data/child`
    // → `tank`) — `split_once` on the FIRST slash; a slashless dataset name
    // is its own (unregistered) pool.
    let pool_name = name.split_once('/').map(|(head, _)| head).unwrap_or(name);
    let pool = Pool::open(root, pool_name, txg).ok()?;
    let head_dsobj = pool.dataset_dsobj(name).ok()?;
    let head = pool.pool.dataset(head_dsobj)?;
    // The newest snapshot's creation txg (the max over the head's snapshots).
    let mut newest: Option<Txg> = None;
    for &snap_dsobj in head.snapnames.values() {
        let Some(snap) = pool.pool.dataset(snap_dsobj) else {
            continue;
        };
        let slot = snap.ds.ds_creation_txg;
        if slot == 0 {
            continue; // an un-created (registry-only) snapshot: no birth gate
        }
        newest = Some(match newest {
            Some(cur) => cur.max(Txg::from_u64(slot)),
            None => Txg::from_u64(slot),
        });
    }
    // K5 I2: a snapshot record's own `ds_creation_txg` is its gate (its
    // `snapnames` is empty, so the loop above yields nothing).
    if head.name.contains('@') && head.ds.ds_creation_txg != 0 {
        newest = Some(match newest {
            Some(cur) => cur.max(Txg::from_u64(head.ds.ds_creation_txg)),
            None => Txg::from_u64(head.ds.ds_creation_txg),
        });
    }
    // K5 I2: a clone's origin snapshot's creation txg is its gate. Required
    // for the post-promote old head, whose own `snapnames` is empty — without
    // this leg it would mount with no gate and the COW / gated-free paths
    // would not fire (shared-block corruption).
    if head.dd.dd_origin_obj != 0 {
        if let Some(origin) = pool.pool.dataset(head.dd.dd_origin_obj) {
            if origin.ds.ds_creation_txg != 0 {
                newest = Some(match newest {
                    Some(cur) => cur.max(Txg::from_u64(origin.ds.ds_creation_txg)),
                    None => Txg::from_u64(origin.ds.ds_creation_txg),
                });
            }
        }
    }
    newest
}

/// The DSL-layer [`SpaceSink`] (K5 D3.3/D3.4): reports the ZPL dataset's
/// block births / kills to its pool record — `diduse_block` / `unduse_block`
/// under the dataset's dsobj (the dataset's own dir, as in C) — and
/// persists the record the accounting moved, so the next `zfs get` /
/// `zpool status` sees the live numbers (each CLI process is short-lived;
/// the in-memory pool alone would die with it).
pub(super) struct DslSpaceSink {
    /// The dataset's pool (locked per report; the front-end may drive it
    /// concurrently, so one thread at a time).
    pool: Arc<Mutex<DslPool>>,
    /// The dataset's dsobj (the sink's accounting target).
    dsobj: u64,
    /// The txg the records are persisted with (the engine's fixed txg).
    txg: Txg,
}

impl SpaceSink for DslSpaceSink {
    fn diduse_space(&self, bytes: u64) {
        if let Ok(mut pool) = self.pool.lock() {
            pool.diduse_block(self.dsobj, bytes, bytes);
            self.persist_records(&mut pool);
        }
    }
    fn unduse_space(&self, bytes: u64) {
        if let Ok(mut pool) = self.pool.lock() {
            pool.unduse_block(self.dsobj, bytes, bytes, false);
            self.persist_records(&mut pool);
        }
    }
}

impl DslSpaceSink {
    /// Persist the record(s) the last accounting moved (best-effort — the
    /// ZPL write is already durable; a failed pool-record write degrades to
    /// a stale `used`/`refer` reading, which the next accounting corrects).
    fn persist_records(&self, pool: &mut DslPool) {
        if let Err(e) = pool.write_dataset(self.dsobj, self.txg) {
            eprintln!("ofs: warning: space accounting record not persisted: {e:?}");
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// `zfs holds` rendering (C `print_holds`, zfs_main.c)
// ─────────────────────────────────────────────────────────────────────

/// Resolve a `/`-separated path relative to the dataset root to a zoid
/// (C `zfs_zget`'s name walk).
///
/// # Errors
///
/// - [`Error::NotADirectory`] — an intermediate component is not a
///   directory;
/// - [`Error::NotFound`] — a component does not exist.
pub fn resolve_path(zfs: &Zfs, path: &str, txg: Txg) -> OxideResult<u64> {
    // The dataset's own root zoid (K9 G3.3 follow-up): the zfsfs convention
    // (object 2) on a zfsfs mount, the master node's micro-ZAP `ROOT` entry
    // (object 34 in the golden layout) on a C mount.
    let mut zoid = zfs.root();
    for component in path.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            // MVP: refuse parent traversal (C `zfs_zget` would resolve it
            // via the parent pointer; the CLI surface does not expose it).
            return Err(Error::NotSupported);
        }
        zoid = zfs.lookup(zoid, component.as_bytes(), txg)?;
    }
    Ok(zoid)
}

// ─────────────────────────────────────────────────────────────────────
// Error wording parity helpers
// ─────────────────────────────────────────────────────────────────────

/// Map an engine error to its OpenZFS-worded message for the CLI (C
/// `zfs_destroy` / `zfs_create` stderr lines).
pub fn error_message(op: &str, name: &str, err: &Error) -> String {
    match err {
        Error::AlreadyExists => format!("cannot {op} '{name}': dataset already exists"),
        Error::DatasetNotFound | Error::NotFound => {
            format!("cannot {op} '{name}': dataset does not exist")
        }
        // Verb-aware (C `zfs` CLI, probed from live OpenZFS 2.4.4): the
        // pool-missing failure reads differently per verb.
        Error::PoolNotFound => match op {
            // C `zfs create`'s `check_parents`: `no such pool '<pool>'`
            // (the pool is the name's first component).
            "create" => {
                let pool = name.split('/').next().unwrap_or(name);
                format!("cannot create '{name}': no such pool '{pool}'")
            }
            // C `zfs_open`'s ENOENT aux ("dataset does not exist"): `zfs
            // destroy`, `zfs get`, and `zfs set` report a missing pool the
            // same way as a missing dataset.
            "destroy" | "get" | "set property for" => {
                format!("cannot open '{name}': dataset does not exist")
            }
            // Verbs with distinct OpenZFS rules (`snapshot` reports the
            // head + usage at rc 2; `hold`/`holds` read `'<ds>' is not a
            // snapshot`; `clone` reports the origin) special-case their
            // wording before reaching this fallback — keep it generic.
            _ => format!("cannot {op} '{name}': no such pool"),
        },
        Error::NotPermitted => format!("cannot {op} '{name}': operation not permitted"),
        Error::NotEmpty => format!("cannot {op} '{name}': must force to destroy children"),
        // C generic ENOSPC (`zfs_standard_error` → EZFS_NOSPC, libzfs_util.c:
        // 167): `create`'s `cannot create '<n>': out of space` — distinct from
        // the reservation aux (`size is greater than available space`), which
        // the reservation / `set volsize`-synthetic-resv paths set before
        // reaching this helper.
        Error::NoSpaceLeft => format!("cannot {op} '{name}': out of space"),
        Error::TemporarilyUnavailable => busy_message(op, name),
        other => format!("cannot {op} '{name}': {other}"),
    }
}

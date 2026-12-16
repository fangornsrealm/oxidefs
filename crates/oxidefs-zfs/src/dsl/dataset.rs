//! # Layer 7 — DSL dataset (C `dsl_dataset_t`, `module/zfs/dsl_dataset.c`)
//!
//! The in-memory dataset object (port of `dsl_dataset_t` per
//! `PLAN_LAYER_07_dsl.md` §4.3): the identity (`dsobj` + name), the
//! `DslDatasetPhys` / `DslDirPhys` records (the same MOS object carries both —
//! C `ds_object`/`dd_object`), the per-dataset ZIL ([`Zilog`], the K5/K6 seam
//! from §2), the stored property map ([`DslProps`]), the userhold and
//! snapname maps, the deadlist, the per-dataset feature set (K6-9 — the C
//! `dsl_dataset_feature_is_active` / `activate_feature` /
//! `deactivate_feature` / `get_uint64_array_feature` family the receive path
//! calls), the refcount model
//! (`dsl_dataset_hold`/`rele`/`own`/`disown`/`try_add_ref`/`long_hold`), and
//! the shared-block hooks `dsl_dataset_block_born`/`kill`/`remapped`
//! (the dataset-level `referenced`/`uncompressed`/born-kill-remapped
//! counters — the dir-level used moves are the pool's, which owns the
//! clone/origin relationship; the slots K5 accounting and K6 send hang
//! off).
//!
//! ## Durability
//!
//! A dataset is one MOS object: **block 0** is the 768-byte combined header
//! ([`DslDatasetHeader`]: `dsl_dataset_phys_t` + `dsl_dir_phys_t` +
//! `zil_header_t`) followed by the length-prefixed extras — the property
//! records, the named user holds, the snapshot names, and the deadlist
//! (§4: "block 0 = 768-byte header + serialized props/userhold/snapnames/
//! deadlist, padded to the 4096-byte MOS block"). [`DslDataset::header_bytes`]
//! / [`DslDataset::from_block`] are the serializer; the pool
//! ([`super::pool::DslPool`]) owns the durable write (the MVP stores the DSL
//! phys in block 0, not the dnode bonus — a documented deviation).
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the maps and the name, `core` otherwise.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult, Txg};
use oxidefs_kernel::sync::Mutex;

use crate::dmu::geometry::{dnode_size_for_dnodesize, dnodesize_name};
use crate::dmu::phys::DNODE_MIN_SIZE;
use crate::dmu::space::DmuSuperblock;
use crate::io::zio::ZioExecutor;
use crate::resume::ResumeToken;
use crate::zil::Zilog;

use super::abi::{
    DslDatasetHeader, DslDatasetPhys, DslDirPhys, ZfsBookmarkPhys, DD_USED_CHILD, DD_USED_REFRSRV,
    DD_USED_SNAP, DSL_DATASET_HEADER_SIZE, ZFS_BOOKMARK_PHYS_SIZE,
};
use super::deadlist::Deadlist;
use super::feature::{feature_desc, SpaFeature, SpaFeatureType, SPA_FEATURE_LARGE_DNODE};
use super::prop::{DslPropValue, DslProps, KNOWN_PROPS};

/// The MOS block size the dataset object's block 0 is written with (C
/// `SPA_OLD_MAXBLOCKSIZE` for pool metadata objects).
pub const DSL_DATASET_BLOCKSIZE: u64 = 4096;

/// The space a dataset consumes in MOS when created (its 512-byte dnode
/// record + its 4096-byte block 0).
pub const DSL_DATASET_SPACE: u64 = 512 + DSL_DATASET_BLOCKSIZE;

/// One in-memory dataset (C `dsl_dataset_t`).
///
/// The pool owns its `datasets` map (the object's existence); the
/// [`Self::hold`] / [`Self::rele`] refcounts track *consumers* (C
/// `dsl_dataset_hold_obj` / `rele`), the way `dsl_dir_hold` names a
/// `dsl_dataset_t *` in C. [`Self::can_evict`] is the gate the destroy path
/// and `dsl_pool_close` pass through (C `dsl_dataset_evict`).
pub struct DslDataset {
    /// The dataset object id (C `ds_object`), a MOS object id.
    pub dsobj: u64,
    /// The full dataset name (C `ds_name`).
    pub name: String,
    /// The dataset record (C `ds_phys`, `dsl_dataset_phys_t`).
    ///
    /// Heap-boxed (C `dsl_dataset_t` is a heap object): the record is a 320
    /// B value, and `DslDataset` is constructed / moved / inserted by value
    /// across the pool paths — keeping it inline gave the open / create
    /// frames their ~1.8 K-per-dataset stack cost (the 16 KiB kernel stack
    /// budget, M3 blocker).
    pub ds: Box<DslDatasetPhys>,
    /// The dir record (C `dd_phys`, `dsl_dir_phys_t` — the same MOS object).
    /// Heap-boxed for the same kernel-stack reason as [`Self::ds`].
    pub dd: Box<DslDirPhys>,
    /// The dataset's ZIL (C `ds_zil`, `zilog_t`; the K5/K6 seam). Locked:
    /// a [`Zilog`] is `Send` but intentionally **not** `Sync` (raw
    /// pointers + `FnOnce` callbacks, see `zil::zlog`), and PLAN §0.2
    /// requires the pool (and its datasets) to be `Send + Sync` — the lock
    /// is the §0.2 way to make that hold (one thread at a time, safe to
    /// share). The `Zilog` itself (816 B, the biggest field) is heap-boxed
    /// for the same kernel-stack reason as [`Self::ds`].
    pub zil: Mutex<Box<Zilog>>,
    /// The in-memory object registry of this dataset's data objset —
    /// `objid → dnode offset` — captured at the data-plane open
    /// (`open_dataset_objset`, the `ZplMount` FUSE seam). Survives the
    /// record reclaim's `sb.objsets` removal so the space-side close of the
    /// in-pool data plane (`free_dataset_objset_objects`, run after the
    /// reclaim) can still free the dataset's objects and return their blocks
    /// to the pool's space allocator. `None` = the data plane never opened
    /// this dataset's objset (a C-created dataset OX did not mount).
    pub objset_registry: Option<BTreeMap<u64, u64>>,
    /// The stored properties (C: the props ZAP; MVP: the header extras).
    pub props: DslProps,
    /// Named user holds: `tag → hold time (seconds)` (C `dsl_userhold`;
    /// MVP: the header extras).
    pub userholds: BTreeMap<String, u64>,
    /// Snapshot names: `name → snapshot dsobj` (C `ds_snapnames` ZAP;
    /// MVP: the header extras).
    pub snapnames: BTreeMap<String, u64>,
    /// Named bookmarks: `name → bookmark record` (C `ds_bookmarks` ZAP of
    /// `zfs_bookmark_phys_t`; K6-8). MVP: the header extras (the C ZAP is a
    /// separate MOS object; the MVP keeps it inline in block 0, the same way
    /// as `snapnames`).
    pub bookmarks: BTreeMap<String, ZfsBookmarkPhys>,
    /// The deadlist (C `ds_deadlist`; MVP: the header extras).
    pub deadlist: Deadlist,
    /// The active per-dataset features (C `ds->ds_feature[f]`, loaded from
    /// the dataset's feature ZAP at hold time): `feature id → value` (a
    /// boolean feature is stored as `[1]`, the C `t` argument; a
    /// uint64-array feature carries its array). MVP: the header extras
    /// (C stores them in the dataset's MOS feature entries).
    pub features: BTreeMap<SpaFeature, Vec<u64>>,
    /// The origin snapshot's name (K5 clones; C `dsl_dataset_origin_snapname`
    /// resolution): non-empty for a clone (`dd_origin_obj != 0`), resolved
    /// from the pool's name map at clone time and on reopen. Not a wire
    /// field — the durable record is `dd_origin_obj`, the name is derived.
    pub origin_name: String,
    /// The volume's data object (Layer 9, PLAN §4.5): `0` for a filesystem
    /// dataset, otherwise the MOS object whose dnode carries the volume
    /// (the `dblksz == volblocksize` blocks are the volume blocks). MVP:
    /// the header extras.
    pub vol_obj: u64,
    /// The dataset's resumable-receive state (C `dsl_dataset_t`'s
    /// `DS_FIELD_RESUME_*` ZAP entries — the `object` / `offset` / `bytes`
    /// the `object` / `offset` / `bytes`
    /// the last resumable `zfs receive` reached, the target identity, and the
    /// capability flags). `None` until a resumable receive writes an initial
    /// state (C `dmu_recv_begin_sync`). MVP: in-memory (like the other
    /// "header extras", not yet durable in block 0).
    pub resume_state: Option<ResumeToken>,
    /// Delegated permissions (K4 D08; C `ds_allow` / the `dd_delegations`
    /// ZAP of `dsl_deleg.c`): `whokey → perm names`. The whokey is C's
    /// first-level ZAP key — `u{l|d}$<uid>` / `g{l|d}$<gid>` / `e{l|d}$`
    /// / `c-$` (create-time) / `s-$@<name>` (a named set) — and each value
    /// is the C *jump object*'s perm set. MVP: the header extras (C's two
    /// ZAP levels are flattened into the one `whokey → perms` map).
    pub delegs: BTreeMap<String, BTreeSet<String>>,

    // -- refcounts (C `ds_hold` / `ds_long_holds` / `ds_own`) ------------
    holds: usize,
    long_holds: usize,
    owner: bool,

    // -- shared-block hooks (C `dsl_dataset_block_born/kill/remapped`) ----
    blocks_born: u64,
    blocks_killed: u64,
    blocks_remapped: u64,
}

/// C `dsl_dataset.c:1209`: a dataset born in the initial txg (`TXG_INITIAL`,
/// 4) is stored with `ds_creation_txg = 1` on disk. The in-memory txg
/// numbering reserves `1..=TXG_INITIAL` (the ZIL "never destroyed" sentinel is
/// `TXG_INITIAL - 1 = 3`), so the on-disk field must carry the mapped value —
/// storing the raw in-memory number would be a byte mismatch with C.
#[must_use]
pub fn ondisk_txg(inmem_txg: u64) -> u64 {
    if inmem_txg == crate::txg::TXG_INITIAL {
        1
    } else {
        inmem_txg
    }
}

impl DslDataset {
    // -- construction (C `dsl_dataset_create_sync_dd` initial state) ------

    /// A fresh dataset (C `dsl_dataset_create_sync_dd` + `zero_zil`): zeroed
    /// phys with the identity / creation fields filled, a zeroed ZIL header
    /// (C `dsl_dataset_zero_zil`), no props / holds / snapshots yet.
    ///
    /// Heap-boxed return (M3 kernel-stack budget): the 480-B `DslDataset`
    /// returned by value put the sret slot + local copy (~1 K) in every
    /// caller's frame (the open / create dataset-walk paths); the `Box`
    /// moves that cost into this (I/O-free) frame — callers insert it
    /// directly into the pool's `Box`-keyed maps.
    #[must_use]
    pub fn new(
        dsobj: u64,
        name: String,
        creation_time: u64,
        creation_txg: Txg,
        guid: u64,
    ) -> Box<Self> {
        let mut ds = DslDatasetPhys::zeroed();
        ds.ds_guid = guid;
        ds.ds_creation_time = creation_time;
        ds.ds_creation_txg = ondisk_txg(creation_txg.to_u64());
        let mut dd = DslDirPhys::zeroed();
        dd.dd_head_dataset_obj = dsobj;
        Box::new(Self {
            dsobj,
            name,
            ds: Box::new(ds),
            dd: Box::new(dd),
            zil: Mutex::new(Box::new(Zilog::new(dsobj, DSL_DATASET_BLOCKSIZE))),
            props: DslProps::new(),
            userholds: BTreeMap::new(),
            snapnames: BTreeMap::new(),
            bookmarks: BTreeMap::new(),
            deadlist: Deadlist::new(),
            objset_registry: None,
            features: BTreeMap::new(),
            origin_name: String::new(),
            vol_obj: 0,
            resume_state: None,
            delegs: BTreeMap::new(),
            holds: 0,
            long_holds: 0,
            owner: false,
            blocks_born: 0,
            blocks_killed: 0,
            blocks_remapped: 0,
        })
    }

    /// The dataset name bytes (C `ds_name`, NUL-less in the MVP).
    #[must_use]
    pub fn name_bytes(&self) -> &[u8] {
        self.name.as_bytes()
    }

    /// The name length (C `dsl_dataset_namelen`).
    #[must_use]
    pub const fn namelen(&self) -> u64 {
        self.name.len() as u64
    }

    // -- refcounts (C dsl_dataset_hold / rele / own / disown) --------------

    /// Take a consumer hold (C `dsl_dataset_hold_obj`).
    pub fn hold(&mut self) {
        self.holds += 1;
    }

    /// Release a consumer hold (C `dsl_dataset_rele_obj`).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] on a double release (a programming error —
    /// returned, not panicked, so it is testable).
    pub fn rele(&mut self) -> OxideResult<()> {
        if self.holds == 0 {
            return Err(Error::InvalidArgument);
        }
        self.holds -= 1;
        Ok(())
    }

    /// The open consumer holds.
    #[must_use]
    pub const fn holds(&self) -> usize {
        self.holds
    }

    /// `dsl_dataset_try_add_ref` — add a hold and report whether it was the
    /// first (C: the tag is recorded; the MVP counts only).
    pub fn try_add_ref(&mut self) -> bool {
        let first = self.holds == 0;
        self.holds += 1;
        first
    }

    /// `dsl_dataset_long_hold` — a hold that survives `dmu_tx` boundaries.
    pub fn long_hold(&mut self) {
        self.long_holds += 1;
    }

    /// Release a long hold.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] on a double release.
    pub fn long_hold_rele(&mut self) -> OxideResult<()> {
        if self.long_holds == 0 {
            return Err(Error::InvalidArgument);
        }
        self.long_holds -= 1;
        Ok(())
    }

    /// The long holds.
    #[must_use]
    pub const fn long_holds(&self) -> usize {
        self.long_holds
    }

    /// Become the exclusive writer (C `dsl_dataset_own`).
    pub fn own(&mut self) {
        self.owner = true;
    }

    /// Give up exclusive writer (C `dsl_dataset_disown`).
    pub fn disown(&mut self) {
        self.owner = false;
    }

    /// Whether this dataset is the exclusive writer (C `ds_own`).
    #[must_use]
    pub const fn is_owner(&self) -> bool {
        self.owner
    }

    /// The evict gate (C `dsl_dataset_evict` precondition): no consumer
    /// holds, no long holds, no owner.
    #[must_use]
    pub const fn can_evict(&self) -> bool {
        self.holds == 0 && self.long_holds == 0 && !self.owner
    }

    // -- shared-block hooks (C dsl_dataset_block_born / kill / remapped) ---
    //
    // The K5/K6 seams (§2): DMU calls these for shared-block tracking. The
    // MVP records the counters (and moves the used / referenced accounting),
    // the slots `try_claim` (K5) and send (K6) hang off.

    /// `dsl_dataset_block_born` — `used` (on-disk) / `uncompressed`
    /// (logical) bytes of block space are born referenced by this
    /// dataset (C `dsl_dataset.c:139`). The dataset-level counters
    /// (`referenced` / `uncompressed` / `blocks_born`) move here; the
    /// **dir-level** used accounting (the dataset's own `DD_USED_HEAD` —
    /// a clone's born block charges the clone's own dir, as in C's
    /// `dsl_dataset_apply_deltas`) is the pool's (`DslPool::diduse_block`).
    pub fn block_born(&mut self, used: u64, uncompressed: u64) {
        self.blocks_born = self.blocks_born.saturating_add(used);
        self.ds.ds_referenced_bytes = self.ds.ds_referenced_bytes.saturating_add(used);
        self.ds.ds_uncompressed_bytes = self.ds.ds_uncompressed_bytes.saturating_add(uncompressed);
    }

    /// `dsl_dataset_block_kill` — `used` / `uncompressed` bytes of block
    /// space referenced by this dataset leave (C `dsl_dataset.c:254`).
    /// `shared` records whether a snapshot still references the block —
    /// the pool's `unduse_block` uses it to pick the dir-level move
    /// (unique release vs `DD_USED_HEAD` → `DD_USED_SNAP`).
    pub fn block_kill(&mut self, used: u64, uncompressed: u64, _shared: bool) {
        self.blocks_killed = self.blocks_killed.saturating_add(used);
        self.ds.ds_referenced_bytes = self.ds.ds_referenced_bytes.saturating_sub(used);
        self.ds.ds_uncompressed_bytes = self.ds.ds_uncompressed_bytes.saturating_sub(uncompressed);
    }

    /// `dsl_dataset_block_remapped` — `used` / `uncompressed` bytes of
    /// block space that were unique to this dataset are now shared (C
    /// `dsl_dataset.c:220`): the referenced / uncompressed counters
    /// drop, and the pool's `remap_block` moves the dir's accounting
    /// `DD_USED_HEAD` → `DD_USED_SNAP` (`dd_used_bytes` unchanged).
    pub fn block_remapped(&mut self, used: u64, uncompressed: u64) {
        self.blocks_remapped = self.blocks_remapped.saturating_add(used);
        self.ds.ds_referenced_bytes = self.ds.ds_referenced_bytes.saturating_sub(used);
        self.ds.ds_uncompressed_bytes = self.ds.ds_uncompressed_bytes.saturating_sub(uncompressed);
    }

    /// The blocks born (K5/K6 seam — the C `ds_blocks_born` counter the
    /// send path and `prop_refer` bookkeeping hang off).
    #[must_use]
    pub const fn blocks_born(&self) -> u64 {
        self.blocks_born
    }

    /// The blocks killed (K5/K6 seam).
    #[must_use]
    pub const fn blocks_killed(&self) -> u64 {
        self.blocks_killed
    }

    /// The blocks remapped (K5/K6 seam).
    #[must_use]
    pub const fn blocks_remapped(&self) -> u64 {
        self.blocks_remapped
    }

    // -- snapshot name ops (K5 seams) --------------------------------------

    /// `dsl_dataset_snap_lookup` — the snapshot dsobj for `name`, if any.
    #[must_use]
    pub fn snap_lookup(&self, name: &str) -> Option<u64> {
        self.snapnames.get(name).copied()
    }

    /// `dsl_dataset_snap_remove` — drop the snapshot name, returning its dsobj.
    pub fn snap_remove(&mut self, name: &str) -> Option<u64> {
        self.snapnames.remove(name)
    }

    // -- bookmark ops (K6-8; C `dsl_bookmark.c`) ---------------------------

    /// `dsl_bookmark_set_phys` (`dsl_bookmark.c:345`) — the plain-bookmark
    /// subset: the record names the snapshot it points at (guid, birth txg,
    /// creation time); the redaction / written-size / `ivset` fields stay
    /// zero (C sets them only in the `BOOKMARK_WRITTEN` / redaction branches
    /// this MVP defers).
    #[must_use]
    pub fn set_bookmark_phys(snap: &DslDataset) -> ZfsBookmarkPhys {
        let mut b = ZfsBookmarkPhys::zeroed();
        b.zbm_guid = snap.ds.ds_guid;
        b.zbm_creation_txg = snap.ds.ds_creation_txg;
        b.zbm_creation_time = snap.ds.ds_creation_time;
        b
    }

    /// `dsl_bookmark_create_sync_impl_snap` (`dsl_bookmark.c:441`) — record a
    /// plain bookmark `name` pointing at snapshot `snap`. A later call with
    /// the same name overwrites it (C rewrites the ZAP entry).
    pub fn create_bookmark(&mut self, name: String, snap: &DslDataset) {
        self.bookmarks.insert(name, Self::set_bookmark_phys(snap));
    }

    /// `dsl_bookmark_lookup_impl` — the bookmark `name`, if present.
    #[must_use]
    pub fn bookmark(&self, name: &str) -> Option<&ZfsBookmarkPhys> {
        self.bookmarks.get(name)
    }

    /// Whether a bookmark `name` exists (C `dsl_bookmark_lookup_impl` hit).
    #[must_use]
    pub fn has_bookmark(&self, name: &str) -> bool {
        self.bookmarks.contains_key(name)
    }

    /// `dsl_bookmark_destroy_sync_impl` — drop the bookmark, returning its
    /// record (and the C `zfs_destroy_bookmark`-style space reclaim is a no-op
    /// here: a plain bookmark stores no block pointers).
    pub fn remove_bookmark(&mut self, name: &str) -> Option<ZfsBookmarkPhys> {
        self.bookmarks.remove(name)
    }

    /// `dsl_get_bookmarks_impl` — all bookmarks, name-ordered (a `BTreeMap`,
    /// so already sorted by name).
    #[must_use]
    pub fn bookmarks(&self) -> &BTreeMap<String, ZfsBookmarkPhys> {
        &self.bookmarks
    }

    // -- per-dataset features (K6-9; C dsl_dataset.c / spa_feature.c) ------

    /// `dsl_dataset_feature_is_active` — whether `feature` is active on this
    /// dataset (its value is stored; C `zfeature_active`).
    #[must_use]
    pub fn feature_is_active(&self, feature: SpaFeature) -> bool {
        self.features.contains_key(&feature)
    }

    /// `dsl_dataset_activate_feature` — activate `feature` on this dataset
    /// with `value` (a boolean feature is stored as `[1]`, the C `t`
    /// argument; a uint64-array feature carries its array).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — `feature` is not in the MVP table;
    /// - [`Error::InvalidArgument`] — not a per-dataset feature (C
    ///   `VERIFY(ZFEATURE_FLAG_PER_DATASET)`).
    pub fn activate_feature(&mut self, feature: SpaFeature, value: Vec<u64>) -> OxideResult<()> {
        let desc = feature_desc(feature).ok_or(Error::NotFound)?;
        if !desc.per_dataset {
            return Err(Error::InvalidArgument);
        }
        self.features.insert(feature, value);
        Ok(())
    }

    /// `dsl_dataset_deactivate_feature` — deactivate `feature` on this
    /// dataset. The `dmu_recv.c` `recv_begin_sync` redacted-clone case: a
    /// clone of a redacted origin inherits the feature, and the receive path
    /// clears it here.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — `feature` is not in the MVP table;
    /// - [`Error::InvalidArgument`] — not a per-dataset feature.
    pub fn deactivate_feature(&mut self, feature: SpaFeature) -> OxideResult<()> {
        let desc = feature_desc(feature).ok_or(Error::NotFound)?;
        if !desc.per_dataset {
            return Err(Error::InvalidArgument);
        }
        self.features.remove(&feature);
        Ok(())
    }

    /// Set the dataset's `dnodesize` and, with it, the `large_dnode` feature —
    /// the **signal that tells the reader which dnode geometry to expect**
    /// (C: the `dnodesize` dataset property + the `org.zfsonlinux:large_dnode`
    /// feature bit, C `dsl_dataset_create_sync_dd` activating the feature
    /// from `dnodesize != legacy`). `legacy` is the 512-byte dnode and leaves
    /// the feature off; any larger size (`auto` / `1k` … `16k`) turns it on.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — `value` is not a valid `dnodesize`
    ///   (C `zprop_check_dnodesize`).
    pub fn apply_dnodesize(&mut self, value: u64) -> OxideResult<()> {
        let size = dnode_size_for_dnodesize(value).ok_or(Error::InvalidArgument)?;
        let name = dnodesize_name(value).ok_or(Error::InvalidArgument)?;
        self.props
            .set("dnodesize", DslPropValue::Str(String::from(name)))?;
        if size > DNODE_MIN_SIZE {
            self.activate_feature(SPA_FEATURE_LARGE_DNODE, alloc::vec![1])?;
        } else {
            self.deactivate_feature(SPA_FEATURE_LARGE_DNODE)?;
        }
        Ok(())
    }

    /// `dsl_dataset_get_uint64_array_feature` — the feature's uint64-array
    /// value (C: `(length, array)`), or `None` while the feature is inactive.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — `feature` is not in the MVP table;
    /// - [`Error::InvalidArgument`] — not a uint64-array feature (C
    ///   `VERIFY(ZFEATURE_TYPE_UINT64_ARRAY)`).
    pub fn get_uint64_array_feature(
        &self,
        feature: SpaFeature,
    ) -> OxideResult<Option<(u64, Vec<u64>)>> {
        let desc = feature_desc(feature).ok_or(Error::NotFound)?;
        if desc.tpe != SpaFeatureType::Uint64Array {
            return Err(Error::InvalidArgument);
        }
        Ok(self
            .features
            .get(&feature)
            .filter(|v| !v.is_empty())
            .map(|v| (v.len() as u64, v.clone())))
    }

    // -- derived property values (C `dsl_prop_get` derived resolvers) ------

    /// Whether this dataset is a **volume**.
    ///
    /// C-faithful for OX-created volumes (a non-zero [`Self::vol_obj`], the
    /// volume data object). For a C-imported volume the authoritative type is
    /// the data objset's `os_type` field (`DMU_OST_ZVOL`) — C `get_objset_type`
    /// (`zcp_get.c:56`) — but the import path does not parse the imported data
    /// objset's block 0. The faithful on-disk proxy is the `refreservation`
    /// charge (`dd_used_breakdown[DD_USED_REFRSRV] != 0`): C reserves the whole
    /// volume (`refreservation = volsize`) at `zfs create -V`, so the
    /// `usedbyrefreservation` class is non-zero for any real volume.
    #[must_use]
    pub fn is_volume(&self) -> bool {
        self.vol_obj != 0 || self.dd.dd_used_breakdown[DD_USED_REFRSRV] != 0
    }

    /// `type` — the dataset type (C `dsl_dataset_type`): a snapshot (a name
    /// carrying the `@tag`) reports `"snapshot"`, a volume (C `get_objset_type`
    /// — the data objset's `os_type`) reports `"volume"`, everything else
    /// `"filesystem"`.
    #[must_use]
    pub fn prop_type(&self) -> &'static str {
        if self.name.contains('@') {
            "snapshot"
        } else if self.is_volume() {
            "volume"
        } else {
            "filesystem"
        }
    }

    /// `creation` — the creation time (seconds, C `ds_creation_time`).
    #[must_use]
    pub const fn prop_creation(&self) -> u64 {
        self.ds.ds_creation_time
    }

    /// `origin` — the origin dataset's name (K5 clones): the name of the
    /// snapshot this dataset was cloned from (`dd_origin_obj`), empty for a
    /// non-clone (C `dsl_dataset_origin_snapname`'s "not a clone" case).
    #[must_use]
    pub fn prop_origin(&self) -> &str {
        if self.dd.dd_origin_obj != 0 {
            &self.origin_name
        } else {
            ""
        }
    }

    /// `usedsnap` — the snapshots' share of the head's used space (C
    /// `dd_used_breakdown[DD_USED_SNAP]`, the `usedsnap` property).
    #[must_use]
    pub const fn prop_usedsnap(&self) -> u64 {
        self.dd.dd_used_breakdown[DD_USED_SNAP]
    }

    /// `usedrefreserv` — the referenced space reserved for this head's
    /// clones (C `dd_used_breakdown[DD_USED_REFRSRV]`, the
    /// `usedrefreserv` property). In C this is charged by
    /// `set refreservation` / snapshot / clone-swap and consumed as a
    /// clone writes; the MVP does not model those, so it stays `0` (a
    /// clone's writes charge the clone's own dir, per C's
    /// `dsl_dataset_apply_deltas`).
    #[must_use]
    pub const fn prop_usedrefreserv(&self) -> u64 {
        self.dd.dd_used_breakdown[DD_USED_REFRSRV]
    }

    /// `usedchild` — the children's share of the head's used space (C
    /// `dd_used_breakdown[DD_USED_CHILD]`, the `usedchild` property).
    #[must_use]
    pub const fn prop_usedchild(&self) -> u64 {
        self.dd.dd_used_breakdown[DD_USED_CHILD]
    }

    /// `used` — C `dsl_get_used` (dsl_dataset.c:2561): a snapshot reports
    /// `ds_unique_bytes` (NOT `dd_used`), everything else the head dir's
    /// used space (`dd_used_bytes`).
    #[must_use]
    pub fn prop_used(&self) -> u64 {
        if self.name.contains('@') {
            self.ds.ds_unique_bytes
        } else {
            self.dd.dd_used_bytes
        }
    }

    /// `refer` — the dataset's referenced bytes (C `ds_referenced_bytes`).
    #[must_use]
    pub const fn prop_refer(&self) -> u64 {
        self.ds.ds_referenced_bytes
    }

    /// `receive_resume_token` — the resumable-receive token (C
    /// `get_receive_resume_token`): the saved resume state
    /// ([`Self::get_receive_resume_token`]) encoded as the
    /// `<version>-<cksum>-<packed_len>-<hex>` token, or `"-"` when the
    /// dataset carries no resume state (C returns `NULL`; `zfs get` renders
    /// a missing token as `-`).
    ///
    /// C also falls back to a `name/%recv` child dataset's state (a failed
    /// incremental resumable receive); that child lookup needs the pool and
    /// is not available from the dataset here.
    #[must_use]
    pub fn prop_receive_resume_token(&self) -> String {
        self.get_receive_resume_token()
            .unwrap_or_else(|| String::from("-"))
    }

    // -- serialization (a dataset object's block 0) -------------------------

    /// Serialize to the object's block 0 (C `dsl_dataset_hold_obj`'s dnode
    /// bonus, carried in the first block by the MVP): the 768-byte combined
    /// the 768-byte combined
    /// header (phys + dir + ZIL) + the length-prefixed extras (props,
    /// userholds, snapnames, deadlist, the volume link, the active features,
    /// the named bookmarks, the delegated permissions, and the resumable
    /// receive state), zero-padded to [`DSL_DATASET_BLOCKSIZE`].
    #[must_use]
    pub fn header_bytes(&self) -> Vec<u8> {
        let header = DslDatasetHeader {
            ds: *self.ds,
            dd: *self.dd,
            zil: self.zil.lock().header,
        };
        let mut v: Vec<u8> = Vec::with_capacity(DSL_DATASET_BLOCKSIZE as usize);
        v.extend_from_slice(&header.to_bytes());

        // props (self-describing blob).
        let props = self.props.serialize();
        v.extend_from_slice(&(props.len() as u64).to_le_bytes());
        v.extend_from_slice(&props);

        // userholds: tag → time.
        v.extend_from_slice(&(self.userholds.len() as u64).to_le_bytes());
        for (tag, time) in &self.userholds {
            v.extend_from_slice(&(tag.len() as u32).to_le_bytes());
            v.extend_from_slice(tag.as_bytes());
            v.extend_from_slice(&time.to_le_bytes());
        }

        // snapnames: name → snapshot dsobj.
        v.extend_from_slice(&(self.snapnames.len() as u64).to_le_bytes());
        for (name, snap_obj) in &self.snapnames {
            v.extend_from_slice(&(name.len() as u32).to_le_bytes());
            v.extend_from_slice(name.as_bytes());
            v.extend_from_slice(&snap_obj.to_le_bytes());
        }

        // deadlist (self-describing blob).
        let dl = self.deadlist.serialize();
        v.extend_from_slice(&(dl.len() as u64).to_le_bytes());
        v.extend_from_slice(&dl);

        // The volume link (Layer 9): the trailing section of the pre-K6-9
        // image.
        v.extend_from_slice(&self.vol_obj.to_le_bytes());

        // Active features (K6-9): id + value array.
        v.extend_from_slice(&(self.features.len() as u64).to_le_bytes());
        for (id, values) in &self.features {
            v.extend_from_slice(&(*id).to_le_bytes());
            v.extend_from_slice(&(values.len() as u32).to_le_bytes());
            for value in values {
                v.extend_from_slice(&value.to_le_bytes());
            }
        }

        // Named bookmarks (K6-8): name → the 96-byte `zfs_bookmark_phys_t`
        // record (a native-POD copy, the same convention as the 768-byte
        // header). Last, so pre-existing (zero-padded) block-0 images read
        // as an empty bookmark set.
        v.extend_from_slice(&(self.bookmarks.len() as u64).to_le_bytes());
        for (name, record) in &self.bookmarks {
            v.extend_from_slice(&(name.len() as u32).to_le_bytes());
            v.extend_from_slice(name.as_bytes());
            v.extend_from_slice(&record.to_bytes());
        }

        // Delegated permissions (K4 D08): whokey → perm names. Last, so
        // pre-D08 (zero-padded) block-0 images read as an empty set.
        v.extend_from_slice(&(self.delegs.len() as u64).to_le_bytes());
        for (whokey, perms) in &self.delegs {
            v.extend_from_slice(&(whokey.len() as u32).to_le_bytes());
            v.extend_from_slice(whokey.as_bytes());
            v.extend_from_slice(&(perms.len() as u32).to_le_bytes());
            for perm in perms {
                v.extend_from_slice(&(perm.len() as u32).to_le_bytes());
                v.extend_from_slice(perm.as_bytes());
            }
        }

        // Resumable-receive state (K6-7/K6-8): the `receive_resume_token`
        // the resumable receive left behind (C `DS_FIELD_RESUME_*` on
        // `ds->ds`). A presence flag (`0` / `1`) followed, when present, by
        // the length-prefixed encoded token string — C stores the state as
        // ZAP entries and reads it back into `get_receive_resume_token`;
        // here the token is the exact `fnvlist`-packed form C would carry.
        // Last, so pre-resume (zero-padded) block-0 images read as `None`.
        match &self.resume_state {
            Some(token) => {
                v.extend_from_slice(&1u64.to_le_bytes());
                let encoded = token.encode();
                v.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
                v.extend_from_slice(encoded.as_bytes());
            }
            None => {
                v.extend_from_slice(&0u64.to_le_bytes());
            }
        }

        v.resize(DSL_DATASET_BLOCKSIZE as usize, 0);
        v
    }

    /// Reconstruct a dataset from its block 0 (the inverse of
    /// [`Self::header_bytes`]).
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] on a short block or a truncated / malformed extras
    /// section.
    pub fn from_block(dsobj: u64, name: String, block: &[u8]) -> OxideResult<Box<Self>> {
        if block.len() < DSL_DATASET_HEADER_SIZE {
            return Err(Error::Corrupt);
        }
        let header = DslDatasetHeader::from_bytes(&block[..DSL_DATASET_HEADER_SIZE]);
        let mut ds = Self {
            dsobj,
            name,
            ds: Box::new(header.ds),
            dd: Box::new(header.dd),
            zil: Mutex::new(Box::new(Zilog::with_header(
                dsobj,
                DSL_DATASET_BLOCKSIZE,
                header.zil,
            ))),
            props: DslProps::new(),
            userholds: BTreeMap::new(),
            snapnames: BTreeMap::new(),
            bookmarks: BTreeMap::new(),
            deadlist: Deadlist::new(),
            objset_registry: None,
            features: BTreeMap::new(),
            origin_name: String::new(),
            vol_obj: 0,
            resume_state: None,
            delegs: BTreeMap::new(),
            holds: 0,
            long_holds: 0,
            owner: false,
            blocks_born: 0,
            blocks_killed: 0,
            blocks_remapped: 0,
        };
        ds.deserialize_extras(&block[DSL_DATASET_HEADER_SIZE..])?;
        Ok(Box::new(ds))
    }

    // -- resumable receive state (K6-7b) -----------------------------------

    /// The dataset's resumable-receive state (C `dsl_dataset_t`'s
    /// `DS_FIELD_RESUME_*` ZAP entries), if a resumable receive has written
    /// one (C `dmu_recv_begin_sync`), else `None`.
    #[must_use]
    pub fn resume_state(&self) -> Option<&ResumeToken> {
        self.resume_state.as_ref()
    }

    /// Record / advance the resumable-receive state (C `save_resume_state`):
    /// the `object` / `offset` the receive reached plus the cumulative
    /// `bytes` read, the target identity, and the capability flags.
    pub fn set_resume_state(&mut self, state: ResumeToken) {
        self.resume_state = Some(state);
    }

    /// Whether the dataset carries resumable-receive state (C
    /// `dsl_dataset_has_resume_receive_state`).
    #[must_use]
    pub fn has_resume_receive_state(&self) -> bool {
        self.resume_state.is_some()
    }

    /// The dataset's `receive_resume_token` (C `get_receive_resume_token_impl`):
    /// the saved resume state encoded by [`ResumeToken::encode`], or `None`
    /// when no state is stored.
    #[must_use]
    pub fn get_receive_resume_token(&self) -> Option<String> {
        self.resume_state.as_ref().map(ResumeToken::encode)
    }

    // -- ZIL lifecycle (C `zil_sync` / `zil_reset` via the pool) ------------

    /// The dataset's txg-sync ZIL step (C `zil_sync` + `zil_clean`, driven
    /// from the pool's sync path): mark the itxs of `txg` synced and advance
    /// `zh_replay_seq` past every fully synced LWB, then free those blocks
    /// back to `sb`. A block with an un-synced record is never freed.
    ///
    /// # Errors
    ///
    /// As [`DmuSuperblock::free_block`]: a synced log block naming a top
    /// this pool does not model fails the call; an already-free region is a
    /// no-op success (C parity).
    pub fn zil_sync(&mut self, txg: u64, sb: &mut DmuSuperblock) -> OxideResult<()> {
        let mut zil = self.zil.lock();
        zil.sync(txg);
        zil.clean(sb, txg)
    }

    /// The dataset's open/mount ZIL step (C `zil_reset` / `zil_replay` at
    /// `zfs_mount` / `zvol_open`): replay the pending intent-log records
    /// through the dataset's installed
    /// [`Replay`](crate::zil::Replay) vector (the consumer seam — C
    /// `zl_replayfunc`), then crash-clean: free the replayed log blocks back
    /// to `sb` and reset the header to a clean state (hole `zh_log`,
    /// `ZIL_REPLAY_NEEDED` cleared).
    ///
    /// A fresh dataset (hole log, no `ZIL_REPLAY_NEEDED`) is a no-op.
    ///
    /// # Errors
    ///
    /// Propagates the replay vector's errors (a failed replay aborts the
    /// open).
    pub fn zil_reset(
        &mut self,
        sb: &mut DmuSuperblock,
        executor: &impl ZioExecutor,
    ) -> OxideResult<()> {
        self.zil.lock().reset(sb, executor)
    }

    /// Parse the extras section (props / userholds / snapnames / deadlist /
    /// the volume link / the active features / the named bookmarks).
    fn deserialize_extras(&mut self, bytes: &[u8]) -> OxideResult<()> {
        let mut r = Reader::new(bytes)?;

        // props.
        let props_len = r.u64()? as usize;
        let props = r.take(props_len)?;
        self.props = DslProps::deserialize(props)?;

        // userholds.
        for _ in 0..r.u64()? {
            let tag = r.string()?;
            let time = r.u64()?;
            self.userholds.insert(tag, time);
        }

        // snapnames.
        for _ in 0..r.u64()? {
            let name = r.string()?;
            let snap_obj = r.u64()?;
            self.snapnames.insert(name, snap_obj);
        }

        // deadlist.
        let dl_len = r.u64()? as usize;
        let dl = r.take(dl_len)?;
        self.deadlist = Deadlist::deserialize(dl)?;

        // The volume link (a zero-padded pre-vol_obj image reads as 0).
        self.vol_obj = r.u64()?;

        // Active features (K6-9): a zero-padded pre-K6-9 image reads as an
        // empty set.
        for _ in 0..r.u64()? {
            let id = r.u32()?;
            let count = r.u32()? as usize;
            let mut values = Vec::with_capacity(count);
            for _ in 0..count {
                values.push(r.u64()?);
            }
            self.features.insert(id, values);
        }

        // Named bookmarks (K6-8): a zero-padded pre-K6-8 image reads as an
        // empty set.
        for _ in 0..r.u64()? {
            let name = r.string()?;
            let record = ZfsBookmarkPhys::from_bytes(r.take(ZFS_BOOKMARK_PHYS_SIZE)?);
            self.bookmarks.insert(name, record);
        }

        // Delegated permissions (K4 D08): a zero-padded pre-D08 image reads
        // as an empty set.
        for _ in 0..r.u64()? {
            let whokey = r.string()?;
            let mut perms = BTreeSet::new();
            for _ in 0..r.u32()? {
                perms.insert(r.string()?);
            }
            self.delegs.insert(whokey, perms);
        }

        // Resumable-receive state (K6-7/K6-8): a zero-padded pre-resume image
        // reads as `None` (the presence flag is the trailing 0 in the block).
        // A present (non-zero) flag that is not exactly `1` is corrupt — this
        // trailer has only the two well-formed encodings.
        match r.u64()? {
            0 => self.resume_state = None,
            1 => {
                let encoded = r.string()?;
                let state = ResumeToken::decode(&encoded).map_err(|_| Error::Corrupt)?;
                self.resume_state = Some(state);
            }
            _ => return Err(Error::Corrupt),
        }
        Ok(())
    }

    /// The set of known properties this dataset can resolve (the registry —
    /// every entry is valid on every dataset).
    #[must_use]
    pub fn known_props() -> &'static [super::prop::DslPropDesc] {
        KNOWN_PROPS
    }
}

/// A bounds-checked little-endian reader over a byte slice.
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> OxideResult<Self> {
        Ok(Self { buf, pos: 0 })
    }

    fn take(&mut self, n: usize) -> OxideResult<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return Err(Error::Corrupt);
        }
        let out = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    fn u32(&mut self) -> OxideResult<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> OxideResult<u64> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn string(&mut self) -> OxideResult<String> {
        let len = self.u32()? as usize;
        let b = self.take(len)?;
        String::from_utf8(b.to_vec()).map_err(|_| Error::Corrupt)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::super::feature::{
        SPA_FEATURE_BOOKMARKS, SPA_FEATURE_LARGE_BLOCKS, SPA_FEATURE_LONGNAME,
        SPA_FEATURE_REDACTED_DATASETS,
    };
    use super::*;

    const TXG: Txg = Txg::MINIMUM;

    fn ds(name: &str) -> DslDataset {
        *DslDataset::new(7, name.to_string(), 1_700_000_000, TXG, 42)
    }

    #[test]
    fn new_is_zeroed_with_identity() {
        let d = ds("tank/data");
        assert_eq!(d.dsobj, 7);
        assert_eq!(d.ds.ds_guid, 42);
        assert_eq!(d.ds.ds_creation_time, 1_700_000_000);
        assert_eq!(d.ds.ds_creation_txg, TXG.to_u64());
        assert_eq!(d.dd.dd_head_dataset_obj, 7);
        assert_eq!(d.zil.lock().header.zh_claim_txg, 0);
        assert_eq!(d.props.len(), 0);
        assert!(d.userholds.is_empty());
        assert!(d.snapnames.is_empty());
        assert!(d.deadlist.is_empty());
        assert!(d.can_evict());
    }

    #[test]
    fn fresh_dataset_has_no_resume_state() {
        let d = ds("tank/data");
        assert!(!d.has_resume_receive_state());
        assert!(d.resume_state().is_none());
        assert!(d.get_receive_resume_token().is_none());
    }

    #[test]
    fn resume_state_roundtrips_to_token() {
        use crate::resume::ResumeToken;
        let mut d = ds("tank/data");
        let tok = ResumeToken {
            object: Some(900),
            offset: Some(4096),
            bytes: Some(16384),
            to_guid: Some(87654321),
            to_name: Some("tank/dst".to_string()),
            largeblock_ok: true,
            ..ResumeToken::default()
        };
        d.set_resume_state(tok.clone());
        assert!(d.has_resume_receive_state());
        assert_eq!(d.resume_state().map(|t| t.object), Some(Some(900)));
        let encoded = d.get_receive_resume_token().expect("a token");
        // The stored state encodes to a token that decodes back to it (K6-7a codec).
        assert_eq!(ResumeToken::decode(&encoded).expect("decode"), tok);
    }

    #[test]
    fn resume_state_persists_through_block0() {
        use crate::resume::ResumeToken;
        // A stored resume state survives the `header_bytes` / `from_block`
        // roundtrip — the durable record the resumable-receive flow depends on
        // across separate `ofs` invocations (C `DS_FIELD_RESUME_*`).
        let mut d = ds("tank/dst");
        let tok = ResumeToken {
            object: Some(1234),
            offset: Some(2048),
            bytes: Some(65536),
            to_guid: Some(987654),
            to_name: Some("tank/dst".to_string()),
            largeblock_ok: true,
            embed_ok: true,
            ..ResumeToken::default()
        };
        d.set_resume_state(tok.clone());

        let block = d.header_bytes();
        assert_eq!(block.len() as u64, DSL_DATASET_BLOCKSIZE);
        let back = DslDataset::from_block(7, "tank/dst".to_string(), &block).expect("from_block");
        assert!(back.has_resume_receive_state());
        assert_eq!(back.resume_state().cloned().expect("a state"), tok);
        // The accessor surfaces the same encoded token.
        assert_eq!(
            back.get_receive_resume_token().expect("a token"),
            d.get_receive_resume_token().expect("a token")
        );
    }

    #[test]
    fn no_resume_state_persists_as_none() {
        // A dataset with no resume state roundtrips to `None` — the presence
        // flag is `0` (the zero-padded trailer), not a corrupt image.
        let d = ds("tank/data");
        let block = d.header_bytes();
        let back = DslDataset::from_block(7, "tank/data".to_string(), &block).expect("from_block");
        assert!(!back.has_resume_receive_state());
        assert!(back.resume_state().is_none());
    }

    #[test]
    fn pre_resume_block0_reads_as_none_resume_state() {
        // A pre-resume (trailer-less) block-0 image has everything up to the
        // delegated-permissions count, then zero-padding — the resume-trailer
        // region is part of the zero padding, so the presence flag reads as
        // `0` and `from_block` yields `resume_state = None` (not `Corrupt`).
        let bare = ds("tank");
        let content_end = DSL_DATASET_HEADER_SIZE as usize
            + 8 // props length
            + bare.props.serialize().len()
            + 8 // userholds count
            + 8 // snapnames count
            + 8 // deadlist length
            + bare.deadlist.serialize().len()
            + 8 // vol_obj
            + 8 // features count
            + 8 // bookmarks count
            + 8; // delegs count
        let mut block = vec![0u8; DSL_DATASET_BLOCKSIZE as usize];
        block[..content_end].copy_from_slice(&bare.header_bytes()[..content_end]);

        let back = DslDataset::from_block(7, "tank".to_string(), &block).expect("from_block");
        assert!(!back.has_resume_receive_state());
        assert!(back.resume_state().is_none());
    }

    #[test]
    fn prop_receive_resume_token_resolves_state_or_dash() {
        use crate::resume::ResumeToken;
        // No state → the C "no token" display: `-`.
        assert_eq!(ds("tank/data").prop_receive_resume_token(), "-");

        // A stored state → the encoded token (equal to the accessor source).
        let mut d = ds("tank/dst");
        d.set_resume_state(ResumeToken {
            object: Some(42),
            offset: Some(8),
            bytes: Some(1234),
            to_guid: Some(7),
            to_name: Some("tank/dst".to_string()),
            ..ResumeToken::default()
        });
        let expected = d.get_receive_resume_token().expect("a token");
        assert_eq!(d.prop_receive_resume_token(), expected);
    }

    #[test]
    fn namelen_matches_c_semantics() {
        let d = ds("tank/data");
        assert_eq!(d.namelen(), 9);
        assert_eq!(d.name_bytes(), b"tank/data");
    }

    #[test]
    fn refcounts_hold_rele_own() {
        let mut d = ds("tank");
        assert!(d.try_add_ref());
        d.hold();
        assert_eq!(d.holds(), 2);
        d.own();
        assert!(d.is_owner());
        d.disown();
        assert!(d.rele().is_ok());
        assert!(d.rele().is_ok());
        assert!(d.can_evict(), "no holds left → evictable");
        assert_eq!(d.rele(), Err(Error::InvalidArgument), "double rele errors");
    }

    #[test]
    fn long_hold_blocks_evict() {
        let mut d = ds("tank");
        d.long_hold();
        assert!(!d.can_evict());
        assert!(d.long_hold_rele().is_ok());
        assert!(d.can_evict());
        assert_eq!(d.long_hold_rele(), Err(Error::InvalidArgument));
    }

    #[test]
    fn block_hooks_record_and_account() {
        let mut d = ds("tank");
        d.block_born(4096, 8192);
        d.block_born(128, 256);
        d.block_kill(4096, 8192, false);
        d.block_remapped(128, 256);
        assert_eq!(d.blocks_born(), 4224);
        assert_eq!(d.blocks_killed(), 4096);
        assert_eq!(d.blocks_remapped(), 128);
        // Dataset level only: the referenced / uncompressed counters move
        // with birth (up) and kill / remapped (down); the dir's used and
        // its breakdown are the pool's (clone relationships are invisible
        // to the dataset record).
        assert_eq!(d.ds.ds_referenced_bytes, 0);
        assert_eq!(d.ds.ds_uncompressed_bytes, 0);
        assert_eq!(d.dd.dd_used_bytes, 0);
        // Saturating: a kill beyond the referenced never underflows.
        d.block_kill(1 << 40, 1 << 40, true);
        assert_eq!(d.ds.ds_referenced_bytes, 0);
    }

    #[test]
    fn snap_lookup_and_remove() {
        let mut d = ds("tank");
        d.snapnames.insert("s1".to_string(), 11);
        d.snapnames.insert("s2".to_string(), 12);
        assert_eq!(d.snap_lookup("s1"), Some(11));
        assert_eq!(d.snap_lookup("nope"), None);
        assert_eq!(d.snap_remove("s1"), Some(11));
        assert!(d.snap_lookup("s1").is_none());
        assert_eq!(d.snap_remove("s1"), None);
    }

    #[test]
    fn set_bookmark_phys_populates_snapshot_identity() {
        // A snapshot dataset carries its identity; the bookmark record names it
        // (guid / birth txg / creation time) and nothing else is set.
        let snap = ds("tank/a@s1");
        let b = DslDataset::set_bookmark_phys(&snap);
        assert_eq!(b.zbm_guid, snap.ds.ds_guid);
        assert_eq!(b.zbm_creation_txg, snap.ds.ds_creation_txg);
        assert_eq!(b.zbm_creation_time, snap.ds.ds_creation_time);
        // A plain bookmark: no redaction object, no flags, no written-size
        // metadata, no ivset.
        assert_eq!(b.zbm_redaction_obj, 0);
        assert_eq!(b.zbm_flags, 0);
        assert_eq!(b.zbm_referenced_bytes_refd, 0);
        assert_eq!(b.zbm_compressed_bytes_refd, 0);
        assert_eq!(b.zbm_uncompressed_bytes_refd, 0);
        assert_eq!(b.zbm_referenced_freed_before_next_snap, 0);
        assert_eq!(b.zbm_compressed_freed_before_next_snap, 0);
        assert_eq!(b.zbm_uncompressed_freed_before_next_snap, 0);
        assert_eq!(b.zbm_ivset_guid, 0);
    }

    #[test]
    fn bookmark_create_lookup_has_remove() {
        let snap = ds("tank/a@s1");
        let mut d = ds("tank/a");
        assert!(!d.has_bookmark("bm1"));
        assert_eq!(d.bookmark("bm1"), None);

        d.create_bookmark("bm1".to_string(), &snap);
        assert!(d.has_bookmark("bm1"));
        let b = d.bookmark("bm1").expect("present");
        assert_eq!(b.zbm_guid, snap.ds.ds_guid);

        // A second bookmark; an overwrite replaces the record (C rewrites the
        // ZAP entry).
        d.create_bookmark("bm1".to_string(), &snap);
        d.create_bookmark("bm2".to_string(), &snap);
        assert_eq!(d.bookmarks().len(), 2);

        let removed = d.remove_bookmark("bm1").expect("removed");
        assert_eq!(removed.zbm_guid, snap.ds.ds_guid);
        assert!(!d.has_bookmark("bm1"));
        assert_eq!(d.bookmarks().len(), 1);
        assert!(d.remove_bookmark("bm1").is_none(), "double-remove is None");
        assert!(d.remove_bookmark("nope").is_none());
    }

    #[test]
    fn bookmarks_listed_sorted_by_name() {
        let snap = ds("tank/a@s1");
        let mut d = ds("tank/a");
        d.create_bookmark("z".to_string(), &snap);
        d.create_bookmark("a".to_string(), &snap);
        d.create_bookmark("m".to_string(), &snap);
        let names: Vec<&str> = d.bookmarks().keys().map(String::as_str).collect();
        assert_eq!(names, ["a", "m", "z"], "a BTreeMap is name-ordered");
    }

    #[test]
    fn header_roundtrip_preserves_bookmarks() {
        let snap = ds("tank/a@s1");
        let mut d = ds("tank/data");
        d.create_bookmark("bk1".to_string(), &snap);
        d.create_bookmark("bk2".to_string(), &snap);
        let block = d.header_bytes();

        let d2 = DslDataset::from_block(7, "tank/data".to_string(), &block).unwrap();
        assert_eq!(d2.bookmarks, d.bookmarks);
        assert_eq!(d2.bookmarks.len(), 2);
        // The full round-trip is still byte-identical with bookmarks present.
        assert_eq!(
            d2.header_bytes(),
            block,
            "the round-trip must be byte-identical"
        );
    }

    #[test]
    fn fresh_dataset_has_empty_bookmarks() {
        let d = ds("tank/data");
        assert!(d.bookmarks.is_empty());
        let block = d.header_bytes();
        let d2 = DslDataset::from_block(7, "tank/data".to_string(), &block).unwrap();
        assert!(d2.bookmarks.is_empty());
    }

    #[test]
    fn delegs_roundtrip() {
        let mut d = ds("tank/data");
        d.delegs.insert(
            "el$".to_string(),
            alloc::collections::BTreeSet::from(["snapshot".to_string()]),
        );
        d.delegs.insert(
            "ul$1000".to_string(),
            alloc::collections::BTreeSet::from(["mount".to_string(), "snapshot".to_string()]),
        );
        let block = d.header_bytes();
        let d2 = DslDataset::from_block(7, "tank/data".to_string(), &block).unwrap();
        assert_eq!(d2.delegs, d.delegs);
        // A pre-D08 image (zero-padded tail) reads as an empty set.
        let mut old = vec![0u8; DSL_DATASET_BLOCKSIZE as usize];
        let ds = ds("tank");
        let props_len = 8 + ds.props.serialize().len();
        let end = DSL_DATASET_HEADER_SIZE as usize
            + props_len
            + 8
            + 8
            + 8
            + ds.deadlist.serialize().len()
            + 8;
        old[..end].copy_from_slice(&ds.header_bytes()[..end]);
        let d3 = DslDataset::from_block(8, "tank".to_string(), &old).unwrap();
        assert!(
            d3.delegs.is_empty(),
            "a pre-D08 image carries no delegations"
        );
    }

    #[test]
    fn old_block0_image_reads_no_bookmarks() {
        // Simulate a pre-K6-8 block 0: the same content minus both the
        // features and the bookmark sections (the old writer never emitted
        // them), zero-padded to the block size. The new reader reads the zero
        // counts as empty sets (features AND bookmarks).
        let bare = ds("tank");
        let content_end = DSL_DATASET_HEADER_SIZE as usize
            + 8 // props length
            + bare.props.serialize().len()
            + 8 // userholds count
            + 8 // snapnames count
            + 8 + bare.deadlist.serialize().len() // deadlist
            + 8; // vol_obj
        let mut block = vec![0u8; DSL_DATASET_BLOCKSIZE as usize];
        block[..content_end].copy_from_slice(&bare.header_bytes()[..content_end]);

        let d = DslDataset::from_block(7, "tank".to_string(), &block).unwrap();
        assert!(
            d.features.is_empty(),
            "a pre-K6-9 image carries no features"
        );
        assert!(
            d.bookmarks.is_empty(),
            "a pre-K6-8 image carries no bookmarks"
        );
        assert_eq!(d.vol_obj, 0);
    }

    #[test]
    fn derived_props_resolve() {
        let mut d = ds("tank");
        assert_eq!(d.prop_type(), "filesystem");
        assert_eq!(d.prop_creation(), 1_700_000_000);
        assert_eq!(d.prop_origin(), "", "a non-clone has no origin");
        d.dd.dd_used_bytes = 123;
        assert_eq!(d.prop_used(), 123);
        d.ds.ds_referenced_bytes = 456;
        assert_eq!(d.prop_refer(), 456);
        // The K5 breakdown props (D3): each resolves its own index.
        d.dd.dd_used_breakdown[DD_USED_SNAP] = 1000;
        d.dd.dd_used_breakdown[DD_USED_REFRSRV] = 2000;
        d.dd.dd_used_breakdown[DD_USED_CHILD] = 3000;
        assert_eq!(d.prop_usedsnap(), 1000);
        assert_eq!(d.prop_usedrefreserv(), 2000);
        assert_eq!(d.prop_usedchild(), 3000);
        // `origin` resolves only while `dd_origin_obj` is set (a clone).
        d.dd.dd_origin_obj = 11;
        d.origin_name = "tank/a@s1".to_string();
        assert_eq!(d.prop_origin(), "tank/a@s1");
        d.dd.dd_origin_obj = 0;
        assert_eq!(d.prop_origin(), "", "the origin clears when un-cloned");
    }

    #[test]
    fn header_roundtrip_is_byte_identical() {
        let mut d = ds("tank/data");
        d.props
            .set(
                "quota",
                super::super::prop::DslPropValue::Int(10 * 1024 * 1024),
            )
            .unwrap();
        d.userholds.insert("hold1".to_string(), 99);
        d.snapnames.insert("s1".to_string(), 21);
        d.deadlist.insert(0x1000, 4096);
        // The used-space field the roundtrip must preserve (`block_born` no
        // longer touches it — that is the pool's accounting, not the dataset
        // hook's), so set it directly to exercise its serialization.
        d.dd.dd_used_bytes = 4096;
        let block = d.header_bytes();
        assert_eq!(block.len(), DSL_DATASET_BLOCKSIZE as usize);

        let d2 = DslDataset::from_block(7, "tank/data".to_string(), &block).unwrap();
        assert_eq!(
            d2.header_bytes(),
            block,
            "the round-trip must be byte-identical"
        );
        assert_eq!(d2.userholds, d.userholds);
        assert_eq!(d2.snapnames, d.snapnames);
        assert_eq!(d2.deadlist.space(), 4096);
        assert_eq!(
            d2.props.get("quota").unwrap(),
            super::super::prop::DslPropValue::Int(10 * 1024 * 1024)
        );
        assert_eq!(d2.dd.dd_used_bytes, 4096);
    }

    #[test]
    fn volume_dataset_roundtrip_preserves_vol_obj() {
        let mut d = ds("tank/vol");
        d.vol_obj = 9;
        d.props
            .set("volsize", super::super::prop::DslPropValue::Int(1 << 20))
            .unwrap();
        d.props
            .set(
                "volblocksize",
                super::super::prop::DslPropValue::Int(64 * 1024),
            )
            .unwrap();
        d.props
            .set(
                "mountpoint",
                super::super::prop::DslPropValue::Str("none".into()),
            )
            .unwrap();
        let block = d.header_bytes();

        let d2 = DslDataset::from_block(7, "tank/vol".to_string(), &block).unwrap();
        assert_eq!(d2.vol_obj, 9, "the volume link must survive");
        assert_eq!(d2.prop_type(), "volume");
        assert_eq!(
            d2.header_bytes(),
            block,
            "the round-trip must be byte-identical"
        );

        // A filesystem dataset (no volume) still reports the old type.
        let plain = ds("tank/data");
        let block = plain.header_bytes();
        let p2 = DslDataset::from_block(8, "tank/data".to_string(), &block).unwrap();
        assert_eq!(p2.vol_obj, 0);
        assert_eq!(p2.prop_type(), "filesystem");
    }

    #[test]
    fn from_block_rejects_short_blocks() {
        let short = vec![0u8; DSL_DATASET_HEADER_SIZE - 1];
        let err = DslDataset::from_block(1, "x".to_string(), &short)
            .err()
            .expect("a short block is corrupt");
        assert_eq!(err, Error::Corrupt);
    }

    #[test]
    fn extras_truncation_is_corrupt() {
        let d = ds("tank");
        let mut block = d.header_bytes();
        // Corrupt the props section length (right after the 768-byte header).
        let len_pos = DSL_DATASET_HEADER_SIZE;
        block[len_pos..len_pos + 8].copy_from_slice(&0xDEAD_DEAD_DEAD_DEADu64.to_le_bytes());
        let err = DslDataset::from_block(7, "tank".to_string(), &block)
            .err()
            .expect("a corrupt extras length is corrupt");
        assert_eq!(err, Error::Corrupt);
    }

    // -- per-dataset features (K6-9) --------------------------------------

    #[test]
    fn feature_activate_is_active_deactivate() {
        let mut d = ds("tank");
        assert!(!d.feature_is_active(SPA_FEATURE_LARGE_BLOCKS));

        d.activate_feature(SPA_FEATURE_LARGE_BLOCKS, vec![1])
            .unwrap();
        assert!(d.feature_is_active(SPA_FEATURE_LARGE_BLOCKS));

        // Re-activation updates the stored value (C: the feature is already
        // active, this is the value change path).
        d.activate_feature(SPA_FEATURE_LARGE_BLOCKS, vec![2])
            .unwrap();
        assert_eq!(d.features[&SPA_FEATURE_LARGE_BLOCKS], vec![2]);

        d.deactivate_feature(SPA_FEATURE_LARGE_BLOCKS).unwrap();
        assert!(!d.feature_is_active(SPA_FEATURE_LARGE_BLOCKS));

        // Deactivating twice is a clean no-op (the entry is already gone).
        assert!(d.deactivate_feature(SPA_FEATURE_LARGE_BLOCKS).is_ok());
    }

    #[test]
    fn feature_activation_rejects_unknown_and_pool_level() {
        let mut d = ds("tank");
        let err = d
            .activate_feature(999, vec![1])
            .err()
            .expect("unknown feature is NotFound");
        assert_eq!(err, Error::NotFound);

        let err = d
            .activate_feature(SPA_FEATURE_BOOKMARKS, vec![1])
            .err()
            .expect("pool-level feature is rejected");
        assert_eq!(err, Error::InvalidArgument);

        let err = d
            .deactivate_feature(SPA_FEATURE_BOOKMARKS)
            .err()
            .expect("pool-level feature is rejected");
        assert_eq!(err, Error::InvalidArgument);
    }

    #[test]
    fn redacted_dataset_array_feature() {
        let mut d = ds("tank");
        d.activate_feature(SPA_FEATURE_REDACTED_DATASETS, vec![7, 9])
            .unwrap();
        assert_eq!(
            d.get_uint64_array_feature(SPA_FEATURE_REDACTED_DATASETS)
                .unwrap()
                .unwrap(),
            (2, vec![7, 9])
        );

        d.deactivate_feature(SPA_FEATURE_REDACTED_DATASETS).unwrap();
        assert!(
            d.get_uint64_array_feature(SPA_FEATURE_REDACTED_DATASETS)
                .unwrap()
                .is_none(),
            "an inactive feature has no array value"
        );
    }

    #[test]
    fn array_feature_rejects_boolean_feature() {
        let d = ds("tank");
        let err = d
            .get_uint64_array_feature(SPA_FEATURE_LONGNAME)
            .err()
            .expect("a boolean feature is not an array");
        assert_eq!(err, Error::InvalidArgument);
    }

    #[test]
    fn block0_roundtrip_preserves_features_and_received_props() {
        let mut d = ds("tank/data");
        d.props
            .set_received(
                "checksum",
                super::super::prop::DslPropValue::Str("sha256".into()),
            )
            .unwrap();
        d.props.set_hasrecvd();
        d.props
            .set("recordsize", super::super::prop::DslPropValue::Int(131072))
            .unwrap();
        d.activate_feature(SPA_FEATURE_LARGE_BLOCKS, vec![1])
            .unwrap();
        d.activate_feature(SPA_FEATURE_REDACTED_DATASETS, vec![42])
            .unwrap();
        let block = d.header_bytes();

        let d2 = DslDataset::from_block(7, "tank/data".to_string(), &block).unwrap();
        assert!(d2.feature_is_active(SPA_FEATURE_LARGE_BLOCKS));
        assert_eq!(
            d2.get_uint64_array_feature(SPA_FEATURE_REDACTED_DATASETS)
                .unwrap()
                .unwrap(),
            (1, vec![42])
        );
        assert_eq!(
            d2.props.received("checksum"),
            Some(&super::super::prop::DslPropValue::Str("sha256".into()))
        );
        assert!(d2.props.hasrecvd());
        assert_eq!(
            d2.header_bytes(),
            block,
            "the round-trip must be byte-identical"
        );
    }

    #[test]
    fn apply_dnodesize_toggles_large_dnode_feature() {
        use crate::dmu::geometry::{DNSIZE_4K, DNSIZE_LEGACY};
        use crate::dsl::prop::DslPropValue;
        let mut d = ds("tank/data");
        // Fresh datasets are legacy 512-byte dnodes, feature off.
        assert!(!d.feature_is_active(SPA_FEATURE_LARGE_DNODE));
        assert_eq!(
            d.props.get("dnodesize").unwrap(),
            DslPropValue::Str("legacy".into())
        );

        // `4k`: prop set, `large_dnode` feature on.
        d.apply_dnodesize(DNSIZE_4K).unwrap();
        assert!(d.feature_is_active(SPA_FEATURE_LARGE_DNODE));
        assert_eq!(
            d.props.get("dnodesize").unwrap(),
            DslPropValue::Str("4k".into())
        );

        // Back to `legacy`: prop reset, feature off again.
        d.apply_dnodesize(DNSIZE_LEGACY).unwrap();
        assert!(!d.feature_is_active(SPA_FEATURE_LARGE_DNODE));
        assert_eq!(
            d.props.get("dnodesize").unwrap(),
            DslPropValue::Str("legacy".into())
        );
    }

    #[test]
    fn apply_dnodesize_rejects_invalid_values() {
        let mut d = ds("tank/data");
        assert!(matches!(
            d.apply_dnodesize(123),
            Err(Error::InvalidArgument)
        ));
        // Nothing was applied.
        assert!(!d.feature_is_active(SPA_FEATURE_LARGE_DNODE));
        assert_eq!(
            d.props.get("dnodesize").unwrap(),
            DslPropValue::Str("legacy".into())
        );
    }
}

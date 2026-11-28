// SPDX-License-Identifier: MIT OR Apache-2.0
//! Dataset / volume creation (C `dsl_dataset_create`).

use super::*;

use crate::crypt::{DatasetKey, ZioCrypt, WRAPPING_KEY_LEN};
use alloc::boxed::Box;

impl DslPool {
    /// Create a dataset under the pool root (C `zfs_dataset_create` →
    /// `dsl_dataset_create`): `name` is relative to the pool (e.g. `a/b` on
    /// pool `tank` creates `tank/a/b`), the parent must exist (C
    /// `dsl_dataset_create_sync_check` → `ENOENT`), and the dataset's
    /// mountpoint inherits the parent's (`legacy` propagates).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::AlreadyExists`] — the dataset exists;
    /// - [`Error::DatasetNotFound`] — the parent does not;
    /// - the mapped ZIO / space error on a write failure.
    pub fn create_dataset(&mut self, name: &str, txg: Txg) -> OxideResult<()> {
        self.check_mutate_gate()?;
        if name.is_empty() || name.starts_with('/') || name.ends_with('/') || name.contains("//") {
            return Err(Error::InvalidArgument);
        }
        let full_name = format!("{}/{}", self.name, name);
        if self.datasets.values().any(|d| d.name == full_name) {
            return Err(Error::AlreadyExists);
        }
        // K2a Step 2: the C-importable layout wires the dataset into the
        // parent dir's child map (not the name ZAP) — a dir + dataset +
        // childmap + props + snapmap + deadlist object set, C-parity.
        if self.layout == DslLayout::New {
            return self.create_dataset_new(&full_name, txg);
        }
        let (parent_name, segment) = full_name
            .rsplit_once('/')
            .expect("a joined name always has a slash");
        let segment = segment.to_string(); // own it: `full_name` is moved into `new`
        let parent = self
            .datasets
            .values()
            .find(|d| d.name == parent_name)
            .ok_or(Error::DatasetNotFound)?;
        let parent_dsobj = parent.dsobj;
        let parent_mp = match parent.props.get("mountpoint")? {
            DslPropValue::Str(mp) => mp,
            DslPropValue::Int(_) => String::new(), // malformed; treat as legacy
        };

        let dsobj = self.mos_next_object();
        let mut ds = DslDataset::new(dsobj, full_name, 0, txg, self.next_guid());
        ds.dd.dd_parent_obj = parent_dsobj;
        let mp = if parent_mp == "legacy" {
            "legacy".to_string()
        } else if parent_mp.ends_with('/') {
            format!("{parent_mp}{segment}")
        } else {
            format!("{parent_mp}/{segment}")
        };
        ds.props.set("mountpoint", DslPropValue::Str(mp))?;

        // Durability: the dataset object (MOS), then the name-map entry.
        {
            let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            mos.write(dsobj, 0, ds.header_bytes(), txg, &self.arc, &self.exec)?;
            self.sb = mos.close();
        }
        self.name_add(&ds.name, dsobj, txg)?;
        self.datasets.insert(dsobj, ds);
        // C charges the dataset-creation overhead (the MOS-object footprint)
        // to the pool root; the MVP lands it on the direct parent's
        // `usedchild` (one `DSL_DATASET_SPACE`), so `available` reflects the
        // creation and a destroy releases it exactly (D03).
        self.charge_creation(parent_dsobj, 0, txg)?;
        Ok(())
    }

    /// Create an **encrypted** dataset under the pool root (C
    /// `zfs create -o encryption=<cipher>` → `dsl_dataset_create` + the
    /// `zio_crypt` key setup): create the dataset as usual, then generate
    /// a fresh key bundle under the caller's **raw root key** (exactly
    /// `WRAPPING_KEY_LEN` (32) bytes — the root key is always the 32-byte
    /// AES-256 wrapping key, independent of the dataset cipher) and persist
    /// it in the hidden `keydata` property, with the C-convention
    /// `encryption` / `keyformat` / `keylocation` properties alongside.
    ///
    /// The key bundle (C `zio_crypt_keydata_t`) is what makes the dataset
    /// re-openable: at every mount the `keydata` is unwrapped under the
    /// root key and the derived data key registered with the ARC key
    /// registry — without a registered key the dataset's data blocks are
    /// unreadable and unwritable. This call only makes the key *durable*;
    /// it does not touch the ARC (the caller's process is not going to
    /// mount the dataset in this call).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a non-cipher `crypt` (e.g. `off` /
    ///   `inherit`) or a root key that is not exactly the 32-byte
    ///   `WRAPPING_KEY_LEN` (the AES core is always AES-256, so the root
    ///   key is cipher-independent);
    /// - as [`Self::create_dataset`].
    pub fn create_dataset_crypt(
        &mut self,
        name: &str,
        crypt: ZioCrypt,
        root_key: &[u8],
        txg: Txg,
    ) -> OxideResult<()> {
        if crypt.key_len() == 0 || root_key.len() != WRAPPING_KEY_LEN {
            return Err(Error::InvalidArgument);
        }
        self.create_dataset(name, txg)?;
        let full_name = format!("{}/{}", self.name, name);
        let dsobj = self
            .dataset_by_name(&full_name)
            .map(|d| d.dsobj)
            .ok_or(Error::Internal)?;
        let bundle = DatasetKey::generate(crypt, root_key, self.entropy.as_ref())?;
        for (prop, value) in [
            ("encryption", crypt.name().to_string()),
            ("keyformat", "raw".to_string()),
            ("keylocation", "prompt".to_string()),
            ("keydata", bundle.encode_hex()),
        ] {
            let value = DslPropValue::Str(value);
            self.dataset_mut(dsobj)
                .expect("created above")
                .props
                .set(prop, value.clone())?;
            self.write_prop_zap(dsobj, prop, PropZapSource::Local, Some(value), txg)?;
        }
        self.write_dataset(dsobj, txg)
    }

    /// Create a dataset on the NEW C-importable layout (K2a Step 2, C
    /// `dsl_dataset_create_sync_dd`): a dir (type 12, 256 B bonus) holding the
    /// dataset's head + child map + props, the dataset (type 16, 320 B bonus)
    /// cloned from the origin snap (`ds_prev_snap_obj = {pool}`'s
    /// `prev_snap`), an empty child-map ZAP (type 13), props ZAP (type 15),
    /// snap-name ZAP (type 14), and a deadlist (type 50). The segment is then
    /// wired into the parent dir's child map (the commit point). `dd_parent_obj`
    /// is the parent's **dir** object (C convention, not the dsobj).
    pub(super) fn create_dataset_new(&mut self, full_name: &str, txg: Txg) -> OxideResult<()> {
        let (parent_name, segment) = full_name
            .rsplit_once('/')
            .expect("a joined name always has a slash");
        let segment = segment.to_string();
        // The parent's dir + child map, captured before the `&mut self` I/O
        // below (NLL: don't hold the `datasets` borrow across the open→close).
        let (parent_dir, parent_childmap) = {
            let parent = self
                .datasets
                .values()
                .find(|d| d.name == parent_name)
                .ok_or(Error::DatasetNotFound)?;
            (parent.ds.ds_dir_obj, parent.dd.dd_child_dir_zapobj)
        };
        if parent_dir == 0 || parent_childmap == 0 {
            return Err(Error::DatasetNotFound);
        }
        // Every non-origin dataset is a clone of the origin snap (the C
        // `dsl_dataset.c:774` invariant). C stamps
        // `ds_prev_snap_txg = dsl_dataset_phys(origin)->ds_creation_txg`
        // (dsl_dataset.c:1217) — the snapshot's *creation* txg (1 for the
        // origin snap), not the child's create txg.
        let origin_snap = self
            .dataset(self.root_dsobj)
            .map(|d| d.ds.ds_prev_snap_obj)
            .unwrap_or(0);
        let origin_creation_txg = self
            .dataset(origin_snap)
            .map(|d| d.ds.ds_creation_txg)
            .unwrap_or(0);
        let guid = self.next_guid();
        // C `dsl_dataset.c:1202-1204`: `ds_fsid_guid = unique_create()` (a
        // 56-bit id) and `ds_guid = random_get_pseudo_bytes(...)` are two
        // **independent** values (O4 D3) — ours are two independent random
        // draws, the fsid masked to 56 bits and never equal to the guid.
        let fsid = draw_fsid(&self.entropy, guid);

        // Claim seven object ids and lay down the seven objects (child before
        // parent, crash-consistent: the ZAPs + deadlist + seed bpobj +
        // dataset before the child-map wiring below references the dir).
        let (dir, dsobj, childmap, props, snapmap, deadlist, dl_bpobj) = {
            let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            let dir = mos.next_object();
            let dsobj = mos.next_object();
            let childmap = mos.next_object();
            let props = mos.next_object();
            let snapmap = mos.next_object();
            let deadlist = mos.next_object();
            // The deadlist's seed bpobj (C `dsl_deadlist_add_key`'s value —
            // `bpobj_alloc_empty` → `bpobj_alloc` fallback: the pool does not
            // claim the `empty_bpobj` feature, so the seed key names a fresh
            // empty bpobj).
            let dl_bpobj = mos.next_object();

            // The dir (type 12, 256-byte bonus): head + parent + child map +
            // props.
            mos.create_object(
                dir,
                MOS_BLOCKSIZE,
                ot::DSL_DIR,
                ot::DSL_DIR,
                &dsl_dir_bonus(
                    self.creation_clock, // `dd_creation_time` — C dsl_dir.c:974
                    dsobj,
                    parent_dir,
                    childmap,
                    props,
                    DD_FLAG_USED_BREAKDOWN,
                    origin_snap, // `dd_origin_obj` — a clone of the origin snap (D5)
                    0,
                ),
                txg,
                &self.exec,
            )?;
            // The empty ZAPs: child map (type 13), props (type 15), snap-name
            // map (type 14) — each with a real ZAP type + a micro block 0.
            for (zobj, ztype) in [
                (childmap, ot::DSL_DIR_CHILD_MAP),
                (props, ot::DSL_PROPS),
                (snapmap, ot::DSL_DS_SNAP_MAP),
            ] {
                mos.create_object(zobj, MOS_BLOCKSIZE, ztype, ot::NONE, &[], txg, &self.exec)?;
                mos.write(
                    zobj,
                    0,
                    zap_block0(MOS_BLOCKSIZE, draw_zap_salt(&self.entropy)),
                    txg,
                    &self.arc,
                    &self.exec,
                )?;
            }
            // The deadlist (type 50, 320-byte bonus + a micro-ZAP header block
            // 0): C `dsl_deadlist_alloc` is `zap_create`, so the dnode carries
            // the `dsl_deadlist_phys_t` bonus AND a block-0 micro header; C's
            // `dsl_deadlist_load_tree` iterates the deadlist as a ZAP.
            mos.create_object(
                deadlist,
                MOS_BLOCKSIZE,
                ot::DEADLIST,
                ot::DEADLIST_HDR,
                &[0u8; DEADLIST_BONUS_LEN],
                txg,
                &self.exec,
            )?;
            mos.write(
                deadlist,
                0,
                zap_block0(MOS_BLOCKSIZE, draw_zap_salt(&self.entropy)),
                txg,
                &self.arc,
                &self.exec,
            )?;
            // The seed bpobj (type 5, the 48-byte `bpobj_phys_t` bonus, no
            // data block — an empty bpobj's record lives in the bonus).
            mos.create_object(
                dl_bpobj,
                MOS_BLOCKSIZE,
                ot::BPOBJ,
                ot::BPOBJ_HDR,
                &[0u8; FREE_BPOBJ_BONUS_LEN],
                txg,
                &self.exec,
            )?;
            // The dataset (type 16, 320-byte bonus): a clone of the origin
            // snap, `DS_FLAG_UNIQUE_ACCURATE` (not `DS_FLAG_INCONSISTENT`).
            mos.create_object(
                dsobj,
                MOS_BLOCKSIZE,
                ot::DSL_DATASET,
                ot::DSL_DATASET,
                &dsl_dataset_bonus(
                    dir,
                    origin_snap,
                    origin_creation_txg,
                    0,
                    0,
                    snapmap,
                    0,
                    txg.to_u64(),
                    self.creation_clock, // ds_creation_time (O4 D2)
                    deadlist,
                    fsid,
                    guid,
                    DS_FLAG_UNIQUE_ACCURATE,
                    BlkPtrRaw::ZERO, // ds_bp — a fresh head allocates its own (HOLE until sync)
                ),
                txg,
                &self.exec,
            )?;
            self.sb = mos.close();
            (dir, dsobj, childmap, props, snapmap, deadlist, dl_bpobj)
        };

        // Wire the segment into the parent dir's child map (the commit point;
        // C `zap_update` on the parent's `dd_child_dir_zapobj`).
        self.with_zap(txg, parent_childmap, |zap, io| {
            zap.update(segment.as_bytes(), dir, io)
        })?;
        // Seed the deadlist ZAP with the C `dsl_deadlist_add_key` entry —
        // `mintxg 0 -> empty bpobj`, strictly below any blkptr birth (>= 1),
        // the entry *before* the birth C's `dsl_deadlist_insert` needs (a
        // lone key AT a blkptr's birth still panics — see
        // `create_with_config`).
        self.with_zap(txg, deadlist, |zap, io| {
            zap.update(&deadlist_key(0), dl_bpobj, io)
        })?;

        // D5 (O10): the clone bookkeeping (C `dsl_dataset_create_sync_dd`,
        // dsl_dataset.c:1256-1285): the clone's dsobj into BOTH the
        // origin snap's `ds_next_clones_obj` ZAP and the origin dir's
        // `dd_clones` ZAP (`zap_add_int` — hex key, dsobj value), plus the
        // origin snap's `ds_num_children++` (C `dsl_dataset.c:1266`). A C
        // `zfs destroy` of this dataset removes both entries and
        // decrements the count (dsl_destroy.c:1050-1101). C lazily
        // `zap_create`s each absent ZAP (an origin with zero clones has
        // both ids 0) — the `dd_clones` removal on the C side is
        // `VERIFY0`'d, so a missing ZAP is a kernel PANIC (the O10 L2
        // `l2o` panic class).
        if origin_snap != 0
            && self.datasets.contains_key(&origin_snap)
            && self.clone_bookkeeping_is_d5(origin_snap)
        {
            let (next_clones_zap, clones_zap) =
                self.ensure_clone_bookkeeping_zaps(origin_snap, txg)?;
            self.with_zap(txg, next_clones_zap, |zap, io| {
                zap.update(&zap_map_key(dsobj), dsobj, io)
            })?;
            self.with_zap(txg, clones_zap, |zap, io| {
                zap.update(&zap_map_key(dsobj), dsobj, io)
            })?;
            self.datasets
                .get_mut(&origin_snap)
                .expect("checked above")
                .ds
                .ds_num_children += 1;
            self.write_dataset(origin_snap, txg)?;
        }

        // The in-memory map (C `dp_map`), mirroring the on-disk records.
        let mut ds = DslDataset::new(dsobj, full_name.to_string(), self.creation_clock, txg, guid);
        ds.ds = Box::new(DslDatasetPhys {
            ds_dir_obj: dir,
            ds_prev_snap_obj: origin_snap,
            ds_prev_snap_txg: origin_creation_txg,
            ds_snapnames_zapobj: snapmap,
            ds_creation_time: self.creation_clock, // O4 D2
            ds_creation_txg: txg.to_u64(),
            ds_deadlist_obj: deadlist,
            ds_fsid_guid: fsid, // O4 D3
            ds_guid: guid,
            ds_flags: DS_FLAG_UNIQUE_ACCURATE,
            ..DslDatasetPhys::zeroed()
        });
        ds.dd = Box::new(DslDirPhys {
            dd_head_dataset_obj: dsobj,
            dd_parent_obj: parent_dir,
            dd_child_dir_zapobj: childmap,
            dd_props_zapobj: props,
            dd_flags: DD_FLAG_USED_BREAKDOWN,
            dd_origin_obj: origin_snap, // D5 (O10): a clone of the origin snap
            ..DslDirPhys::zeroed()
        });
        self.datasets.insert(dsobj, ds);
        // The dataset graph changed: the C-visible MOS must be re-packed
        // (dnode array + the child's `ds_bp` wiring) at the next sync (K4).
        self.mos_dirty = true;
        Ok(())
    }

    /// Create a volume dataset (C `zvol_create` → `dsl_dataset_create` with
    /// `DS_CREATE_ZVOL` + `dsl_dataset_diduse_space(ds, vsize)`, PLAN
    /// §4.5): the **whole** `volsize` is reserved up front (not just what
    /// gets written), the volume's data object is allocated with
    /// `dblksz == volblocksize` (C `dn_datablkszsec`), `dn_type ==
    /// DMU_OT_ZVOL`, and the 16-byte bonus `{volsize, volblocksize}`
    /// (FINDINGS D2), and the dataset's [`DslDataset::vol_obj`] link and
    /// the `volsize` / `volblocksize` props are persisted in its block 0.
    /// Returns the dataset's dsobj.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name; `volsize` is zero
    ///   or not a multiple of `volblocksize`; `volblocksize` is not a power
    ///   of two in `[MIN_BLKSIZE, SPA_MAXBLOCKSIZE]`;
    /// - [`Error::AlreadyExists`] — the dataset exists;
    /// - [`Error::DatasetNotFound`] — the parent does not;
    /// - [`Error::NoSpaceLeft`] — the pool cannot hold the full reservation;
    /// - the mapped ZIO error on a write failure.
    pub fn create_volume(
        &mut self,
        name: &str,
        volsize: u64,
        volblocksize: u64,
        txg: Txg,
    ) -> OxideResult<u64> {
        self.check_mutate_gate()?;
        if name.is_empty() || name.starts_with('/') || name.ends_with('/') || name.contains("//") {
            return Err(Error::InvalidArgument);
        }
        // C `zvol_create`'s validation (zvol.c): a non-zero size that is a
        // multiple of the block size; a power-of-two block size in range.
        if volsize == 0
            || volsize % volblocksize != 0
            || !volblocksize.is_power_of_two()
            || volblocksize < MIN_BLKSIZE
            || volblocksize > SPA_MAXBLOCKSIZE
        {
            return Err(Error::InvalidArgument);
        }
        let full_name = format!("{}/{}", self.name, name);
        if self.datasets.values().any(|d| d.name == full_name) {
            return Err(Error::AlreadyExists);
        }
        let (parent_name, _segment) = full_name
            .rsplit_once('/')
            .expect("a joined name always has a slash");
        let parent = self
            .datasets
            .values()
            .find(|d| d.name == parent_name)
            .ok_or(Error::DatasetNotFound)?;
        let parent_dsobj = parent.dsobj;

        // PLAN §4.5: reserve the whole volume up front (C
        // `dsl_dataset_willuse_space(ds, vsize)`; the fresh dataset's
        // quota is zero, so the pool check is the binding one).
        if volsize > self.space_available() {
            return Err(Error::NoSpaceLeft);
        }

        // K2a Step 2: the C-importable layout wires the volume into the
        // parent dir's child map — the C `zvol_create` object set (a dir +
        // dataset + the volume data object + the ZAPs + deadlist), not the
        // OLD name-ZAP + block-0 record (see `create_volume_new`).
        if self.layout == DslLayout::New {
            return self.create_volume_new(&full_name, volsize, volblocksize, txg);
        }

        let dsobj = self.mos_next_object();
        let volobj = dsobj + 1; // object ids are unique and never reused

        let mut ds = DslDataset::new(dsobj, full_name.clone(), 0, txg, self.next_guid());
        ds.dd.dd_parent_obj = parent_dsobj;
        ds.props
            .set("mountpoint", DslPropValue::Str("none".to_string()))?;
        ds.props.set("volsize", DslPropValue::Int(volsize))?;
        ds.props
            .set("volblocksize", DslPropValue::Int(volblocksize))?;
        ds.vol_obj = volobj;

        // Register before the durable work so the C
        // `dsl_dataset_diduse_space(ds, vsize)` reservation (used ==
        // volsize from birth) rides on the lookup, and the block-0 write
        // below serializes the post-reservation accounting.
        self.datasets.insert(dsobj, ds);
        self.diduse_space(dsobj, volsize);

        // Durable: (1) the volume data object (dnode record + superblock),
        // (2) the dataset's block 0, (3) the name-map entry last (C
        // `dsl_dataset_create_sync`'s order — the name is the
        // commit point).
        let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
        mos.create_object(
            volobj,
            volblocksize,
            ot::ZVOL,
            ot::UINT64_OTHER,
            &zvol_bonus(volsize, volblocksize),
            txg,
            &self.exec,
        )?;
        let block = self
            .datasets
            .get(&dsobj)
            .expect("just inserted")
            .header_bytes();
        mos.write(dsobj, 0, block, txg, &self.arc, &self.exec)?;
        self.sb = mos.close();

        if let Err(e) = self.name_add(&full_name, dsobj, txg) {
            // Roll back the in-memory half (the durable half is an orphan
            // MOS object, the same class as a crashed `create_dataset` —
            // the sweep is the `DS_FLAG_INCONSISTENT` case).
            self.datasets.remove(&dsobj);
            self.undirty_space(volsize);
            return Err(e);
        }
        // C counts the volume's whole `volsize` in the parent's `usedchild`
        // (upstream reserves it up front); the MVP lands both the `volsize`
        // and the creation overhead on the direct parent.
        self.charge_creation(parent_dsobj, volsize, txg)?;
        Ok(dsobj)
    }

    /// Create a volume dataset in the C-importable (NEW) dir-tree layout —
    /// the C `zvol_create` object set (zvol.c's `zvol_create_cb` +
    /// `dsl_dataset_create`): the usual dataset object set (a dir +
    /// dataset + child map + props ZAP + snap-name ZAP + deadlist + seed
    /// bpobj) **plus the volume data object** — the dnode with
    /// `dblksz == volblocksize`, `DMU_OT_ZVOL`, and the 16-byte bonus
    /// `{volsize, volblocksize}`.
    ///
    /// The volume data object is allocated **immediately after** the
    /// dataset object (`vol_obj = dsobj + 1`, the C two-object layout the
    /// OLD path and the `zvol` unit pins assert). A re-open restores the
    /// link from the `volsize` / `volblocksize` props records (the re-open
    /// marker — see `super::import::walk_new_dir`), so the volume is
    /// durable across close/open on this layout.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — the parent does not;
    /// - the mapped ZIO error on a write failure.
    pub(super) fn create_volume_new(
        &mut self,
        full_name: &str,
        volsize: u64,
        volblocksize: u64,
        txg: Txg,
    ) -> OxideResult<u64> {
        let (parent_name, segment) = full_name
            .rsplit_once('/')
            .expect("a joined name always has a slash");
        let segment = segment.to_string();
        // The parent's dir + child map + dsobj, captured before the `&mut
        // self` I/O below (NLL: don't hold the `datasets` borrow across the
        // open→close).
        let (parent_dsobj, parent_dir, parent_childmap) = {
            let parent = self
                .datasets
                .values()
                .find(|d| d.name == parent_name)
                .ok_or(Error::DatasetNotFound)?;
            (
                parent.dsobj,
                parent.ds.ds_dir_obj,
                parent.dd.dd_child_dir_zapobj,
            )
        };
        if parent_dir == 0 || parent_childmap == 0 {
            return Err(Error::DatasetNotFound);
        }
        // Every non-origin dataset is a clone of the origin snap (the C
        // `dsl_dataset.c:774` invariant) — the same `$ORIGIN` bookkeeping as
        // `create_dataset_new`.
        let origin_snap = self
            .dataset(self.root_dsobj)
            .map(|d| d.ds.ds_prev_snap_obj)
            .unwrap_or(0);
        let origin_creation_txg = self
            .dataset(origin_snap)
            .map(|d| d.ds.ds_creation_txg)
            .unwrap_or(0);
        let guid = self.next_guid();
        let fsid = draw_fsid(&self.entropy, guid);

        // Claim eight object ids and lay them down: dir, dataset, **volume
        // data object** (= `dsobj + 1`), child map, props, snap-name map,
        // deadlist, seed bpobj (child before parent, crash-consistent).
        let (dir, dsobj, volobj, childmap, props, snapmap, deadlist, dl_bpobj) = {
            let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
            let dir = mos.next_object();
            let dsobj = mos.next_object();
            let volobj = mos.next_object();
            let childmap = mos.next_object();
            let props = mos.next_object();
            let snapmap = mos.next_object();
            let deadlist = mos.next_object();
            // The deadlist's seed bpobj (C `dsl_deadlist_add_key`'s value —
            // a fresh empty bpobj, the pool does not claim the
            // `empty_bpobj` feature).
            let dl_bpobj = mos.next_object();

            // The dir (type 12, 256-byte bonus) — the same record shape as
            // `create_dataset_new`.
            mos.create_object(
                dir,
                MOS_BLOCKSIZE,
                ot::DSL_DIR,
                ot::DSL_DIR,
                &dsl_dir_bonus(
                    self.creation_clock, // `dd_creation_time` — C dsl_dir.c:974
                    dsobj,
                    parent_dir,
                    childmap,
                    props,
                    DD_FLAG_USED_BREAKDOWN,
                    origin_snap, // `dd_origin_obj` — a clone of the origin snap (D5)
                    0,
                ),
                txg,
                &self.exec,
            )?;
            // The volume data object (C `zvol_create`: `dblksz ==
            // volblocksize`, `DMU_OT_ZVOL`, the 16-byte bonus `{volsize,
            // volblocksize}` — FINDINGS D2).
            mos.create_object(
                volobj,
                volblocksize,
                ot::ZVOL,
                ot::UINT64_OTHER,
                &zvol_bonus(volsize, volblocksize),
                txg,
                &self.exec,
            )?;
            // The empty ZAPs: child map (type 13), props (type 15), snap-name
            // map (type 14) — each with a real ZAP type + a micro block 0.
            for (zobj, ztype) in [
                (childmap, ot::DSL_DIR_CHILD_MAP),
                (props, ot::DSL_PROPS),
                (snapmap, ot::DSL_DS_SNAP_MAP),
            ] {
                mos.create_object(zobj, MOS_BLOCKSIZE, ztype, ot::NONE, &[], txg, &self.exec)?;
                mos.write(
                    zobj,
                    0,
                    zap_block0(MOS_BLOCKSIZE, draw_zap_salt(&self.entropy)),
                    txg,
                    &self.arc,
                    &self.exec,
                )?;
            }
            // The deadlist (type 50) + the seed bpobj (type 5) — the C
            // `dsl_deadlist_alloc` shapes (see `create_dataset_new`).
            mos.create_object(
                deadlist,
                MOS_BLOCKSIZE,
                ot::DEADLIST,
                ot::DEADLIST_HDR,
                &[0u8; DEADLIST_BONUS_LEN],
                txg,
                &self.exec,
            )?;
            mos.write(
                deadlist,
                0,
                zap_block0(MOS_BLOCKSIZE, draw_zap_salt(&self.entropy)),
                txg,
                &self.arc,
                &self.exec,
            )?;
            mos.create_object(
                dl_bpobj,
                MOS_BLOCKSIZE,
                ot::BPOBJ,
                ot::BPOBJ_HDR,
                &[0u8; FREE_BPOBJ_BONUS_LEN],
                txg,
                &self.exec,
            )?;
            // The dataset (type 16, 320-byte bonus): a clone of the origin
            // snap, `DS_FLAG_UNIQUE_ACCURATE`.
            mos.create_object(
                dsobj,
                MOS_BLOCKSIZE,
                ot::DSL_DATASET,
                ot::DSL_DATASET,
                &dsl_dataset_bonus(
                    dir,
                    origin_snap,
                    origin_creation_txg,
                    0,
                    0,
                    snapmap,
                    0,
                    txg.to_u64(),
                    self.creation_clock, // ds_creation_time (O4 D2)
                    deadlist,
                    fsid,
                    guid,
                    DS_FLAG_UNIQUE_ACCURATE,
                    BlkPtrRaw::ZERO, // ds_bp — a fresh head allocates its own (HOLE until sync)
                ),
                txg,
                &self.exec,
            )?;
            self.sb = mos.close();
            (
                dir, dsobj, volobj, childmap, props, snapmap, deadlist, dl_bpobj,
            )
        };

        // Wire the segment into the parent dir's child map (the commit
        // point; C `zap_update` on the parent's `dd_child_dir_zapobj`).
        self.with_zap(txg, parent_childmap, |zap, io| {
            zap.update(segment.as_bytes(), dir, io)
        })?;
        // Seed the deadlist ZAP with the C `dsl_deadlist_add_key` entry —
        // `mintxg 0 -> empty bpobj`, the entry before the birth C's
        // `dsl_deadlist_insert` needs.
        self.with_zap(txg, deadlist, |zap, io| {
            zap.update(&deadlist_key(0), dl_bpobj, io)
        })?;

        // D5 (O10): the clone bookkeeping (the same `$ORIGIN` ZAPs as
        // `create_dataset_new`).
        if origin_snap != 0
            && self.datasets.contains_key(&origin_snap)
            && self.clone_bookkeeping_is_d5(origin_snap)
        {
            let (next_clones_zap, clones_zap) =
                self.ensure_clone_bookkeeping_zaps(origin_snap, txg)?;
            self.with_zap(txg, next_clones_zap, |zap, io| {
                zap.update(&zap_map_key(dsobj), dsobj, io)
            })?;
            self.with_zap(txg, clones_zap, |zap, io| {
                zap.update(&zap_map_key(dsobj), dsobj, io)
            })?;
            self.datasets
                .get_mut(&origin_snap)
                .expect("checked above")
                .ds
                .ds_num_children += 1;
            self.write_dataset(origin_snap, txg)?;
        }

        // The in-memory map (C `dp_map`), mirroring the on-disk records.
        // The `vol_obj` link is the C two-object layout: the volume data
        // object immediately after the dataset object.
        let mut ds = DslDataset::new(dsobj, full_name.to_string(), self.creation_clock, txg, guid);
        ds.ds = Box::new(DslDatasetPhys {
            ds_dir_obj: dir,
            ds_prev_snap_obj: origin_snap,
            ds_prev_snap_txg: origin_creation_txg,
            ds_snapnames_zapobj: snapmap,
            ds_creation_time: self.creation_clock, // O4 D2
            ds_creation_txg: txg.to_u64(),
            ds_deadlist_obj: deadlist,
            ds_fsid_guid: fsid, // O4 D3
            ds_guid: guid,
            ds_flags: DS_FLAG_UNIQUE_ACCURATE,
            ..DslDatasetPhys::zeroed()
        });
        ds.dd = Box::new(DslDirPhys {
            dd_head_dataset_obj: dsobj,
            dd_parent_obj: parent_dir,
            dd_child_dir_zapobj: childmap,
            dd_props_zapobj: props,
            dd_flags: DD_FLAG_USED_BREAKDOWN,
            dd_origin_obj: origin_snap, // D5 (O10): a clone of the origin snap
            ..DslDirPhys::zeroed()
        });
        // The volume's props (C `zvol_create` sets `volsize` /
        // `volblocksize` / `mountpoint=none`): the props records are also
        // the re-open's volume marker — `walk_new_dir` restores `vol_obj`
        // from their presence.
        ds.props
            .set("mountpoint", DslPropValue::Str("none".to_string()))?;
        ds.props.set("volsize", DslPropValue::Int(volsize))?;
        ds.props
            .set("volblocksize", DslPropValue::Int(volblocksize))?;
        ds.vol_obj = volobj;
        self.datasets.insert(dsobj, ds);
        self.mos_dirty = true;

        // C counts the volume's whole `volsize` on the dataset's own dir
        // (used == volsize from birth) and in the parent's `usedchild` (the
        // up-front reservation) — the same two charges as the OLD path.
        self.diduse_space(dsobj, volsize);
        self.charge_creation(parent_dsobj, volsize, txg)?;
        // The props ZAP half (NEW layout; `write_prop_zap` is an OLD-layout
        // no-op, where the props live in the dataset's block 0) and the
        // dir record (the `diduse_space` rollup) — the record is the
        // C-visible bonus, the props ZAP the C property store.
        for (name, value) in [
            ("mountpoint", DslPropValue::Str("none".to_string())),
            ("volsize", DslPropValue::Int(volsize)),
            ("volblocksize", DslPropValue::Int(volblocksize)),
        ] {
            self.write_prop_zap(dsobj, name, PropZapSource::Local, Some(value), txg)?;
        }
        self.write_dataset(dsobj, txg)?;
        Ok(dsobj)
    }

    /// Set a volume's `volsize` (C `zfs set volsize=<size>` →
    /// `zvol_set_volsize`, the C `zvol_check_volsize` gates mirrored here
    /// as defense-in-depth): a volume dataset only (a filesystem is
    /// [`Error::InvalidArgument`]), non-zero, a multiple of the volume's
    /// `volblocksize`. The delta is accounted exactly as the create / destroy
    /// paths charge it: the dataset's own dir (`DD_USED_HEAD`, the C
    /// `dsl_dataset_diduse_space` / `unduse_space` slots) plus the parent
    /// chain's `usedchild` (`DD_USED_CHILD`, the inverse of the
    /// `volsize` half of [`Self::charge_creation`]).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
    /// - [`Error::InvalidArgument`] — the dataset is not a volume, the
    ///   value is zero, or not a multiple of `volblocksize`;
    /// - [`Error::NoSpaceLeft`] — a grow past the pool's available space
    ///   (C `size is greater than available space`).
    pub fn set_volsize(&mut self, dsobj: u64, new_volsize: u64, txg: Txg) -> OxideResult<()> {
        self.check_mutate_gate()?;
        let (is_volume, old, volblocksize, parent_dsobj) = {
            let ds = self.datasets.get(&dsobj).ok_or(Error::DatasetNotFound)?;
            let old = ds.props.get_integer("volsize")?;
            let volblocksize = ds.props.get_integer("volblocksize")?;
            let parent_dsobj = self.parent_dataset_of(ds).map(|p| p.dsobj);
            (ds.vol_obj != 0, old, volblocksize, parent_dsobj)
        };
        // C `zvol_check_volsize` (zero + multiple) + the type gate — the CLI
        // carries the C wording (`does not apply to datasets of this type`
        // for a filesystem, `must be a multiple of volume block size`
        // / `cannot be zero` for the value gates).
        if !is_volume || old == 0 || volblocksize == 0 || new_volsize == 0 {
            return Err(Error::InvalidArgument);
        }
        if new_volsize % volblocksize != 0 {
            return Err(Error::InvalidArgument);
        }
        if new_volsize == old {
            return Ok(());
        }
        let delta = i128::from(new_volsize) - i128::from(old);
        // A grow only needs the delta to fit: the old reservation is still
        // charged, so the pool check is on the difference (C
        // `size is greater than available space`).
        if delta > 0 && delta > i128::from(self.space_available()) {
            return Err(Error::NoSpaceLeft);
        }
        if delta > 0 {
            self.diduse_space(dsobj, delta as u64);
        } else {
            // The inverse of the create-time `diduse_space` (the C
            // `dmu_free_long_range` truncation's space half — the data
            // blocks past the new size stay on disk but are unreachable
            // through `Volume::read` / `write`'s bounds).
            let shrink = (-delta) as u64;
            self.unduse_block(dsobj, shrink, shrink, false);
        }
        if let Some(parent) = parent_dsobj {
            self.dir_diduse_space(
                parent,
                DD_USED_CHILD,
                delta.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64,
            );
        }
        self.dataset_mut(dsobj)
            .expect("checked above")
            .props
            .set("volsize", DslPropValue::Int(new_volsize))?;
        // The C `dsl_prop_set_sync` halves (NEW layout: the props ZAP value
        // record; both layouts: the dataset record), then the rolled-up
        // ancestor dirs — the `prop_set_reservation` persistence order.
        self.write_prop_zap(
            dsobj,
            "volsize",
            PropZapSource::Local,
            Some(DslPropValue::Int(new_volsize)),
            txg,
        )?;
        self.write_dataset(dsobj, txg)?;
        for obj in self.dataset_chain(dsobj).iter().skip(1) {
            self.write_dataset(*obj, txg)?;
        }
        Ok(())
    }

    /// Resolve a caller name to its full form (C `zfs_dataset_*`'s name
    /// handling): the pool name and anything under it is taken as-is;
    /// anything else is relative to the pool root.
    pub fn resolve_name(&self, name: &str) -> OxideResult<String> {
        if name.is_empty() || name.starts_with('/') || name.ends_with('/') || name.contains("//") {
            return Err(Error::InvalidArgument);
        }
        if name == self.name
            || name.starts_with(&format!("{}/", self.name))
            || name.starts_with(&format!("{}@", self.name))
        {
            return Ok(name.to_string());
        }
        Ok(format!("{}/{}", self.name, name))
    }

    /// Charge a dataset-creation overhead to `parent_dsobj` (the direct
    /// parent) and roll it up the chain, then persist the affected dirs.
    /// C lands the MOS-object creation overhead on the pool root (via the
    /// `$MOS` placeholder dir); the MVP simplifies that to one
    /// [`DSL_DATASET_SPACE`] on the direct parent's `usedchild` (plus
    /// `extra` — a volume's `volsize`), so `available` reflects the creation
    /// and [`Self::release_destruction`] releases it exactly (D03).
    pub(super) fn charge_creation(
        &mut self,
        parent_dsobj: u64,
        extra: u64,
        txg: Txg,
    ) -> OxideResult<()> {
        let delta = (i128::from(DSL_DATASET_SPACE) + i128::from(extra))
            .clamp(0, i128::from(i64::MAX)) as i64;
        self.dir_diduse_space(parent_dsobj, DD_USED_CHILD, delta);
        for obj in self.dataset_chain(parent_dsobj) {
            self.write_dataset(obj, txg)?;
        }
        Ok(())
    }
}

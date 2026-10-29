// SPDX-License-Identifier: MIT OR Apache-2.0
//! Read-only dataset accessors.

use super::*;

impl DslPool {
    /// The pool (root dataset) name (C `dp_name`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The root dataset's dsobj.
    #[must_use]
    pub const fn root_dsobj(&self) -> u64 {
        self.root_dsobj
    }

    /// Whether the pool carries the NEW C-importable dir-tree layout (the
    /// OLD layout's mountpoint storage is OX-internal — `zfs list`'s
    /// mountpoint cell renders it with the legacy name-based rules — and it
    /// is not readable by C).
    pub fn layout_is_new(&self) -> bool {
        self.layout == DslLayout::New
    }

    /// P3.1 (99.08): the refuse-never-corrupt gate's entry check — the first
    /// statement of every mutating verb (`create_dataset`, `create_volume`,
    /// `destroy_dataset`, `destroy_snaps`, `snapshot`, `clone_dataset`,
    /// `promote_dataset`). A pool opened outside OX's modeled set (an
    /// unmodeled feature active, `dedup` / `encryption` on, another
    /// `compression`) refuses with [`Error::NotSupported`] (C's "not
    /// supported" class) rather than risk a silent corruption (99.08 §0,
    /// meta-rule 3) — the `reason` is the diagnostic the CLI surface maps
    /// to its `EOPNOTSUPP` message.
    pub(crate) fn check_mutate_gate(&self) -> OxideResult<()> {
        if let MutateGate::Refused(reason) = &self.mutate_gate {
            crate::p07ab!("P07AB_GATE mutating verb refused: {reason}");
            // no_std: `p07ab!` expands to a no-op and drops its arguments —
            // keep the binding counted as used in that configuration.
            let _ = reason;
            return Err(Error::NotSupported);
        }
        Ok(())
    }

    /// All datasets: `dsobj → dataset` (C `dp_map`).
    #[must_use]
    pub fn datasets(&self) -> &BTreeMap<u64, DslDataset> {
        &self.datasets
    }

    /// The dataset `dsobj`, if any (C `dsl_dataset_hold_obj`'s lookup half).
    #[must_use]
    pub fn dataset(&self, dsobj: u64) -> Option<&DslDataset> {
        self.datasets.get(&dsobj)
    }

    /// Mutable access to `dsobj` (the sync-phase mutators ride on this).
    #[must_use]
    pub fn dataset_mut(&mut self, dsobj: u64) -> Option<&mut DslDataset> {
        self.datasets.get_mut(&dsobj)
    }

    /// K5 §8 — the head `name` plus every nested descendant **filesystem** in
    /// name order (C `zfs_iter_filesystems_v2`): the shared prerequisite for
    /// the recursive verbs (`hold -r` / `release -r` / `snapshot -r` /
    /// `holds -r`). Snapshots (`…@tag`) are excluded — only writable
    /// filesystems / clones are iterated.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed `name`, or a `name` that is
    ///   itself a snapshot;
    /// - [`Error::DatasetNotFound`] — the head does not exist (C `lzc_exists`
    ///   on the head).
    pub fn descendants_of(&self, name: &str) -> OxideResult<Vec<String>> {
        let head = self.resolve_name(name)?;
        if head.contains('@') {
            return Err(Error::InvalidArgument);
        }
        if !self.datasets.values().any(|d| d.name == head) {
            return Err(Error::DatasetNotFound);
        }
        let mut children: Vec<String> = self
            .datasets
            .values()
            .filter(|d| d.name.len() > head.len())
            .filter(|d| d.name.as_bytes().starts_with(head.as_bytes()))
            .filter(|d| d.name.as_bytes()[head.len()] == b'/')
            .filter(|d| !d.name.contains('@'))
            .map(|d| d.name.clone())
            .collect();
        children.sort();
        children.insert(0, head);
        Ok(children)
    }

    /// The dataset by full name (C `dsl_dataset_name_search`): the plain
    /// name scan first (a snapshot is a `datasets` entry named
    /// `pool/head@tag`, so the scan already finds it), then the `head@tag`
    /// fallback through the head's snap-name map (C
    /// `dsl_dataset_name_search`'s `dsl_dataset_snap_lookup` path) for a
    /// name whose snapshot entry is missing from the map.
    #[must_use]
    pub fn dataset_by_name(&self, name: &str) -> Option<&DslDataset> {
        if let Some(ds) = self.datasets.values().find(|d| d.name == name) {
            return Some(ds);
        }
        // `head@tag` fallback: `name` is `.../head@tag`, and the head is in
        // the map (with its snapshot record) under its own dsobj.
        let (head_name, tag) = name.rsplit_once('@')?;
        let head = self.datasets.values().find(|d| d.name == head_name)?;
        let snap_obj = head.snap_lookup(tag)?;
        self.datasets.get(&snap_obj)
    }

    // -- crate-internal accessors (the zvol layer's open→use→close) ------

    /// The pool superblock (crate-internal: the Layer 9 volume read/write
    /// path runs the same open→use→close dance over the pool's MOS).
    #[must_use]
    pub(crate) const fn sb(&self) -> &DmuSuperblock {
        &self.sb
    }

    /// The ARC (crate-internal, see [`Self::sb`]).
    #[must_use]
    pub(crate) const fn arc(&self) -> &ArcCache {
        &self.arc
    }

    /// The I/O backend (crate-internal, see [`Self::sb`]).
    #[must_use]
    pub(crate) const fn exec(&self) -> &DslExecutor {
        &self.exec
    }

    // -- the pool's feature statistics (C `spa_feature_stats_from_disk`) ---

    /// The pool's `feature_stats` (C `spa_feature_stats_from_disk`, `spa.c`):
    /// the **union** of the MOS pool dir's `features_for_read` and
    /// `features_for_write` ZAPs — `feature GUID -> refcount (u64)`.
    ///
    /// The `zpool status` `FEAT_DISABLED` gate (libzfs `zpool_status_reason`)
    /// consumes this key; a healthy pool carries all module-supported
    /// features, so the block is suppressed. C's own invariant (`zfeature.c`)
    /// — every enabled feature appears in exactly one of the two ZAPs — means
    /// the union has no key collisions.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — the pool dir or a feature ZAP is missing;
    /// - [`Error::Corrupt`] — a feature ZAP is not a valid table.
    pub fn feature_stats(&self, txg: Txg) -> OxideResult<Nvlist> {
        let io = ZapIo::new(txg, self.arc(), self.exec());
        // The pool dir (MOS object 1; C `DMU_POOL_DIRECTORY_OBJECT`) holds
        // the two feature ZAP's object ids (C `spa_feat_for_read_obj` /
        // `_write_obj`).
        let mut dir = Zap::open(self.sb().clone(), MOS_OBJSET_ID, 1, &io)?;
        let for_read = dir.lookup(b"features_for_read", &io)?;
        let for_write = dir.lookup(b"features_for_write", &io)?;
        dir.close();

        let mut features = Nvlist::new();
        for zap_obj in [for_read, for_write] {
            let mut zap = Zap::open(self.sb().clone(), MOS_OBJSET_ID, zap_obj, &io)?;
            let mut cursor = zap.cursor_init(&io)?;
            while let Some(attr) = cursor.next() {
                let guid = String::from_utf8_lossy(&attr.name).into_owned();
                features.set_u64(&guid, attr.value);
            }
            zap.close();
        }
        Ok(features)
    }

    // -- the C-compatible MOS root (K8a, PLAN_K8 §2 Step 1) ---------------

    /// The dataset owning `dir_obj`'s `dsl_dir` (C `dsl_dir_hold_obj`): the
    /// first dataset in dsobj order whose `ds_dir_obj` matches (for a shared
    /// head/snapshot dir, that is the head — the snapshots are created later).
    #[must_use]
    pub fn dataset_by_dir(&self, dir_obj: u64) -> Option<&DslDataset> {
        if dir_obj == 0 {
            return None;
        }
        self.datasets.values().find(|d| d.ds.ds_dir_obj == dir_obj)
    }

    /// `ds`'s parent dataset, resolved against **both** `dd_parent_obj`
    /// encodings: the legacy layout stores the parent's *dataset* object
    /// (a key of `self.datasets`), the C-importable layout the parent's
    /// *dir* object (object numbers are allocated contiguously and never
    /// reused, so a dir object is never a datasets-map key — the two lookups
    /// can't collide).
    #[must_use]
    pub fn parent_dataset_of(&self, ds: &DslDataset) -> Option<&DslDataset> {
        let p = ds.dd.dd_parent_obj;
        if p == 0 {
            return None;
        }
        self.datasets.get(&p).or_else(|| self.dataset_by_dir(p))
    }

    /// `dsobj` and its ancestors, self first (each via
    /// [`Self::parent_dataset_of`]).
    #[must_use]
    pub fn dataset_chain(&self, dsobj: u64) -> Vec<u64> {
        let mut chain = Vec::new();
        let mut cur = Some(dsobj);
        while let Some(obj) = cur {
            chain.push(obj);
            cur = self
                .datasets
                .get(&obj)
                .and_then(|d| self.parent_dataset_of(d).map(|p| p.dsobj));
        }
        chain
    }
}

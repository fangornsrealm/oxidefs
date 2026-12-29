// SPDX-License-Identifier: MIT OR Apache-2.0
//! `AnyPool` — the unified pool handle for the dataset verbs.

use super::*;

impl AnyPool {
    /// Open the registered pool `name` (C `zfs_open`'s pool lookup): the
    /// SPA registry is consulted first (a name registered in both stays on
    /// the C-compatible path — C's import wins the name space), else the
    /// engine pool.
    ///
    /// # Errors
    ///
    /// - [`Error::PoolNotFound`] — the name is in neither registry (the
    ///   CLI's `cannot open '<ds>': dataset does not exist`);
    /// - as in [`Pool::open`] / [`SpaPool::open`].
    pub fn open(root: &Path, name: &str) -> OxideResult<AnyPool> {
        if crate::spa_engine::spa_pool_registered(root, name) {
            return SpaPool::open(root, name).map(AnyPool::Spa);
        }
        Pool::open(root, name, Txg::MINIMUM).map(AnyPool::Engine)
    }

    /// The pool name (C `zfs_get_pool`).
    #[must_use]
    pub fn name(&self) -> String {
        match self {
            Self::Engine(pool) => pool.name.clone(),
            Self::Spa(pool) => pool.name.clone(),
        }
    }

    /// The shared dataset layer (both backends expose the same [`DslPool`]).
    #[must_use]
    pub fn dsl(&self) -> &DslPool {
        match self {
            Self::Engine(pool) => &pool.pool,
            Self::Spa(pool) => &pool.spa.dsl,
        }
    }

    /// The pool's `altroot` (C `zpool create -R`; `None` when unset) — both
    /// backends persist it in their registry (see [`Pool::altroot`] /
    /// [`SpaPool::altroot`]).
    #[must_use]
    pub fn altroot(&self) -> Option<&str> {
        match self {
            Self::Engine(pool) => pool.altroot.as_deref(),
            Self::Spa(pool) => pool.altroot.as_deref(),
        }
    }

    /// The shared dataset layer, mutable.
    #[must_use]
    pub fn dsl_mut(&mut self) -> &mut DslPool {
        match self {
            Self::Engine(pool) => &mut pool.pool,
            Self::Spa(pool) => &mut pool.spa.dsl,
        }
    }

    /// The dataset by caller name (full or relative), if present (C
    /// `zfs_open`'s dataset lookup).
    #[must_use]
    pub fn dataset(&self, name: &str) -> Option<&DslDataset> {
        let dsl = self.dsl();
        let full = dsl.resolve_name(name).ok()?;
        dsl.dataset_by_name(&full)
    }

    /// The dataset's object id (C `zfs_open` → `zfs_get_dsobj`).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name;
    /// - [`Error::DatasetNotFound`] — no such dataset.
    pub fn dataset_dsobj(&self, name: &str) -> OxideResult<u64> {
        let dsl = self.dsl();
        let full = dsl.resolve_name(name)?;
        dsl.dataset_by_name(&full)
            .map(|ds| ds.dsobj)
            .ok_or(Error::DatasetNotFound)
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
        let ds = self.dsl().dataset(dsobj).expect("resolved above");
        Ok(ds.ds.ds_creation_txg)
    }

    /// The head's fs/vol descendants (C `zfs_iter_filesystems_v2`; the
    /// head itself first, snapshots never listed).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — the head does not exist.
    pub fn descendants_of(&self, name: &str) -> OxideResult<Vec<String>> {
        self.dsl().descendants_of(name)
    }

    /// Create a snapshot (C `zfs snapshot <head>@<tag>`): the record
    /// is created, then the pool is committed (the SPA backend commits
    /// explicitly — C `spa_sync`'s `dsl_pool_sync` + label rewrite, the same
    /// step `ofs create` takes; without it the mutation only exists in the
    /// open pool's MOS and the next import reads stale state).
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] — a malformed name or tag;
    /// - [`Error::DatasetNotFound`] — the head does not exist;
    /// - [`Error::NotSupported`] — the head is itself a snapshot;
    /// - [`Error::AlreadyExists`] — the snapshot already exists;
    /// - the mapped ZIO error on the commit failure.
    pub fn snapshot(&mut self, head: &str, tag: &str) -> OxideResult<()> {
        self.snapshot_create(head, tag)?;
        self.commit()
    }

    /// C `zfs snapshot -r <head>@<tag>`: create `head@tag` and `child@tag`
    /// for every descendant filesystem (C `zfs_snapshot` recursive: the head
    /// plus `zfs_iter_filesystems_v2` descendants → one `zfs_snapshot_nvl`
    /// batch), on whichever backend owns the pool.
    ///
    /// **All-or-nothing, all errors reported**: the check phase collects
    /// every node that already carries the snapshot; if any exist, C prints
    /// `cannot create snapshot '<name>': dataset already exists` for **each**
    /// of them (tree order) and creates **nothing** — surfaced here as
    /// [`RecursiveSnapshot::AlreadyExists`].
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — the head is missing (C: `cannot open
    ///   '<head>': dataset does not exist`, before any creation);
    /// - as in [`Self::snapshot`].
    pub fn snapshot_recursive(&mut self, head: &str, tag: &str) -> OxideResult<RecursiveSnapshot> {
        let nodes = self.descendants_of(head)?;
        let existing: Vec<String> = nodes
            .iter()
            .filter(|n| self.dsl().dataset_by_name(&format!("{n}@{tag}")).is_some())
            .map(|n| format!("{n}@{tag}"))
            .collect();
        if !existing.is_empty() {
            return Ok(RecursiveSnapshot::AlreadyExists(existing));
        }
        for n in &nodes {
            self.snapshot_create(n, tag)?;
        }
        self.commit()?;
        Ok(RecursiveSnapshot::Created)
    }

    /// Create one snapshot record (the per-node phase of [`Self::snapshot`]
    /// and [`Self::snapshot_recursive`] — the commit rides on
    /// [`Self::commit`] once per mutation, not per node).
    pub(super) fn snapshot_create(&mut self, head: &str, tag: &str) -> OxideResult<()> {
        match self {
            Self::Engine(pool) => pool.snapshot(head, tag, Txg::MINIMUM),
            Self::Spa(pool) => pool
                .spa
                .snapshot(head, tag, &crate::spa_engine::RealTime)
                .map(|_| ()),
        }
    }

    /// Clone a snapshot into a new writable dataset (C `zfs clone
    /// <head>@<tag> <target>`), then commit (see [`Self::commit`]). The
    /// clone shares all blocks with the origin (COW) — the SPA backend needs
    /// no separate vdev copy (the engine backend's one-vdev-per-ZPL model
    /// rides on [`Pool::clone`]).
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — the origin is not a `head@tag` snapshot;
    /// - [`Error::AlreadyExists`] — the target exists;
    /// - [`Error::DatasetNotFound`] — the origin snapshot, or the target's
    ///   parent, does not exist;
    /// - as in [`Self::snapshot`].
    pub fn clone(&mut self, origin_snap: &str, target: &str) -> OxideResult<()> {
        match self {
            Self::Engine(pool) => pool.clone(origin_snap, target, Txg::MINIMUM),
            Self::Spa(pool) => {
                pool.spa
                    .clone(origin_snap, target, &crate::spa_engine::RealTime)?;
                self.commit()
            }
        }
    }

    /// The `zfs list` rows for the pool (snapshots included when
    /// `include_snaps` — C `zfs list --snaps`).
    #[must_use]
    pub fn dataset_rows(&self, include_snaps: bool) -> Vec<DatasetRow> {
        match self {
            Self::Engine(pool) => dataset_rows(pool)
                .into_iter()
                .filter(|r| include_snaps || !r.name.contains('@'))
                .collect(),
            Self::Spa(pool) => crate::spa_engine::dataset_rows(pool, include_snaps),
        }
    }

    /// `zfs get <prop>... <name>` — resolve one or more of a dataset's
    /// properties (the shared [`get_properties_impl`]; `all`, the
    /// chain-visible user properties, the derived rows, and the C
    /// `mountpoint` display all resolve identically on both backends).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotFound`] — one of `props` is not a known property.
    pub fn get_properties(&self, name: &str, props: &[String]) -> OxideResult<Vec<PropertyRow>> {
        get_properties_impl(self.dsl(), name, props, self.altroot())
    }

    /// `zfs set <prop>=<value> <name>` — set a stored property on the
    /// dataset (C `zfs set` → `dsl_prop_set`), then commit (see
    /// [`Self::commit`]).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotFound`] — `prop` is not a known property;
    /// - [`Error::InvalidArgument`] — `prop` is derived (read-only) or
    ///   `value` is the wrong type for the property.
    pub fn set_property(
        &mut self,
        name: &str,
        prop: &str,
        value: DslPropValue,
        txg: Txg,
    ) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        let res = prop_set(self.dsl_mut(), dsobj, prop, value, txg);
        res.and_then(|_| self.commit())
    }

    /// `zfs set reservation=<size> <name>` — set the dataset's
    /// `reservation` (C `zfs set` → `dsl_dataset_set_reservation`), then
    /// commit (see [`Self::commit`]).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NoSpaceLeft`] — the value exceeds the pool's available
    ///   space (C `size is greater than available space`).
    pub fn set_reservation(&mut self, name: &str, value: u64, txg: Txg) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        let res = prop_set_reservation(self.dsl_mut(), dsobj, value, txg);
        res.and_then(|_| self.commit())
    }

    /// `zfs set refreservation=<size> <name>` — set the dataset's
    /// `refreservation` (C `zfs set` → `dsl_dataset_set_refreservation`),
    /// then commit (see [`Self::commit`]).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NoSpaceLeft`] — the value exceeds the pool's available
    ///   space (C `size is greater than available space`).
    pub fn set_refreservation(&mut self, name: &str, value: u64, txg: Txg) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        let res = prop_set_refreservation(self.dsl_mut(), dsobj, value, txg);
        res.and_then(|_| self.commit())
    }

    /// `zfs set volsize=<size> <name>` — resize a volume's `volsize`
    /// (C `zfs set` → `zvol_set_volsize`; the C `zvol_check_volsize` gates
    /// are enforced by the CLI with C's exact wording, the engine mirrors
    /// them as defense-in-depth), then commit (see [`Self::commit`]).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::InvalidArgument`] — the dataset is not a volume, the value
    ///   is zero, or not a multiple of `volblocksize`;
    /// - [`Error::NoSpaceLeft`] — the value exceeds the pool's available
    ///   space (C `size is greater than available space`).
    pub fn set_volsize(&mut self, name: &str, value: u64, txg: Txg) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        let res = self.dsl_mut().set_volsize(dsobj, value, txg);
        res.and_then(|_| self.commit())
    }

    /// `zfs inherit [-S] <prop> <name>` — clear the local value so `prop`
    /// resolves to the inherited (parent / default) value; with `received`
    /// (C `-S`) it instead reverts to the received value (C `zfs inherit`
    /// → `dsl_prop_set`'s `ZPROP_SRC_INHERITED` / `ZPROP_SRC_NONE` modes),
    /// then commit (see [`Self::commit`]).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotFound`] — `prop` is not a known property;
    /// - [`Error::InvalidArgument`] — `prop` is derived (read-only).
    pub fn inherit_property(
        &mut self,
        name: &str,
        prop: &str,
        received: bool,
        txg: Txg,
    ) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        let res = if received {
            prop_inherit_received(self.dsl_mut(), dsobj, prop, txg)
        } else {
            prop_inherit(self.dsl_mut(), dsobj, prop, txg)
        };
        res.and_then(|_| self.commit())
    }

    /// `zfs send <dataset> [-i <from>] [--raw] [-s]` — stream the
    /// dataset's send stream to `io` (fd `fd`) on whichever backend owns
    /// the pool (C `zfs_send` is backend-agnostic — both backends drive
    /// the same `dmu_send` over their data plane).
    ///
    /// # Errors
    ///
    /// As in [`Pool::send`] / [`SpaPool::send`].
    pub fn send<Io: FdIo>(
        &mut self,
        name: &str,
        from: Option<&str>,
        txg: Txg,
        io: Io,
        fd: u64,
        raw: bool,
        resumable: bool,
        root_key: Option<&[u8]>,
    ) -> OxideResult<Io> {
        match self {
            Self::Engine(pool) => pool.send(name, from, txg, io, fd, raw, resumable),
            // G-2: the SPA backend keys an encrypted source from the
            // caller's raw root key (the CLI's `OFS_DATASET_KEY`) — the
            // send's own reads decrypt against that registration.
            Self::Spa(pool) => {
                pool.send(name, from, txg, io, fd, raw, resumable, root_key)
            }
        }
    }

    /// `zfs send -t <token>` (C `zfs_send_resume`): resume the token's
    /// **source** (see [`Pool::send_resume`]).
    ///
    /// # Errors
    ///
    /// As in [`Pool::send_resume`] / [`SpaPool::send_resume`].
    pub fn send_resume<Io: FdIo>(
        &mut self,
        token: &ResumeToken,
        txg: Txg,
        io: Io,
        fd: u64,
        raw: bool,
        root_key: Option<&[u8]>,
    ) -> OxideResult<Io> {
        match self {
            Self::Engine(pool) => pool.send_resume(token, txg, io, fd, raw),
            // G-2: key the encrypted resume source from the caller's root
            // key (the CLI's `OFS_DATASET_KEY`).
            Self::Spa(pool) => {
                pool.send_resume(token, txg, io, fd, raw, root_key)
            }
        }
    }

    /// `zfs receive [-F] [-s]` — replay the stream into `name` (C
    /// `zfs_receive`; the target's pre-state gates — incremental anchor,
    /// resume match, `-F` overwrite — are backend-shared via the dataset
    /// layer).
    ///
    /// # Errors
    ///
    /// As in [`Pool::receive`] / [`SpaPool::receive`].
    pub fn receive<Io: FdIo>(
        &mut self,
        name: &str,
        txg: Txg,
        io: Io,
        fd: u64,
        force: bool,
        resumable: bool,
    ) -> OxideResult<ReceiveOutcome> {
        match self {
            // The engine bounds the target to its vdev (C `zfs receive`
            // capacity); the SPA backend sizes in-pool targets itself.
            Self::Engine(pool) => {
                pool.receive(name, pool.info().size, txg, io, fd, force, resumable)
            }
            Self::Spa(pool) => pool.receive(name, 0, txg, io, fd, force, resumable),
        }
    }

    /// `zfs promote <clone>` (C `zfs_promote`): the clone becomes the head,
    /// the origin head becomes a clone of the (renamed) snapshot. The engine
    /// backend also claims the clone's shared data blocks (K5 I3); the SPA
    /// backend is record-level (no per-dataset vdev — see
    /// [`Spa::promote`]).
    ///
    /// # Errors
    ///
    /// As in [`Pool::promote`] / [`Spa::promote`].
    pub fn promote(
        &mut self,
        name: &str,
        time: &dyn oxidefs_kernel::time::TimeSource,
    ) -> OxideResult<()> {
        match self {
            Self::Engine(pool) => pool.promote(name, Txg::MINIMUM),
            Self::Spa(pool) => {
                pool.spa.promote(name, time)?;
                pool.sync()
            }
        }
    }

    /// `zfs hold <tag> <snap>` (C `zfs_hold`) — both backends share the
    /// dataset layer; the SPA side commits (the K4 re-pack + labels) like
    /// its other mutations.
    ///
    /// # Errors
    ///
    /// As in [`Pool::hold`] / [`Spa::user_hold`].
    pub fn hold(
        &mut self,
        name: &str,
        tag: &str,
        time: &dyn oxidefs_kernel::time::TimeSource,
    ) -> OxideResult<()> {
        match self {
            Self::Engine(pool) => pool.hold(name, tag, Txg::MINIMUM),
            Self::Spa(pool) => {
                pool.spa.user_hold(name, tag, time)?;
                pool.sync()
            }
        }
    }

    /// `zfs release <tag> <snap>` (C `zfs_release`).
    ///
    /// # Errors
    ///
    /// As in [`Pool::release`] / [`Spa::user_release`].
    pub fn release(
        &mut self,
        name: &str,
        tag: &str,
        time: &dyn oxidefs_kernel::time::TimeSource,
    ) -> OxideResult<()> {
        match self {
            Self::Engine(pool) => pool.release(name, tag, Txg::MINIMUM),
            Self::Spa(pool) => {
                pool.spa.user_release(name, tag, time)?;
                pool.sync()
            }
        }
    }

    /// `zfs hold -r <tag> <head>@<snap>` (C `zfs_hold` over the head's
    /// tree) — all-or-nothing, see [`Spa::user_hold_recursive`].
    ///
    /// # Errors
    ///
    /// As in [`Pool::hold_recursive`] / [`Spa::user_hold_recursive`].
    pub fn hold_recursive(
        &mut self,
        snap_name: &str,
        tag: &str,
        time: &dyn oxidefs_kernel::time::TimeSource,
    ) -> OxideResult<()> {
        match self {
            Self::Engine(pool) => pool.hold_recursive(snap_name, tag, Txg::MINIMUM),
            Self::Spa(pool) => {
                pool.spa.user_hold_recursive(snap_name, tag, time)?;
                pool.sync()
            }
        }
    }

    /// `zfs release -r <tag> <head>@<snap>` (C `zfs_release` over the
    /// head's tree).
    ///
    /// # Errors
    ///
    /// As in [`Pool::release_recursive`] / [`Spa::user_release_recursive`].
    pub fn release_recursive(
        &mut self,
        snap_name: &str,
        tag: &str,
        time: &dyn oxidefs_kernel::time::TimeSource,
    ) -> OxideResult<()> {
        match self {
            Self::Engine(pool) => pool.release_recursive(snap_name, tag, Txg::MINIMUM),
            Self::Spa(pool) => {
                pool.spa.user_release_recursive(snap_name, tag, time)?;
                pool.sync()
            }
        }
    }

    /// `zfs holds <snap>` / `zfs holds -r <snap>` (C `zfs_for_each` over the
    /// truncated head): the held rows, head first (C `print_holds` order).
    ///
    /// # Errors
    ///
    /// As in [`Pool::holds_on`].
    pub fn holds_on(
        &self,
        snap_name: &str,
        recursive: bool,
    ) -> OxideResult<Vec<(String, Vec<DslUserHold>)>> {
        let (head, snap) = snap_name.split_once('@').ok_or(Error::InvalidArgument)?;
        let dsl = self.dsl();
        let full_head = dsl.resolve_name(head)?;
        if !recursive {
            let full = format!("{full_head}@{snap}");
            let ds = dsl.dataset_by_name(&full).ok_or(Error::DatasetNotFound)?;
            let holds = user_get_holds(dsl, ds.dsobj)?;
            return Ok(vec![(full, holds)]);
        }
        // Recursive: `descendants_of` is the head-existence check (C
        // `zfs_for_each` opens the truncated head); a present head with no
        // `@snap` node is `Ok([])` (C rc 0, `no datasets available`).
        let fs_list = dsl.descendants_of(&full_head)?;
        let mut rows = Vec::new();
        for fs in fs_list {
            let full = format!("{fs}@{snap}");
            if let Some(ds) = dsl.dataset_by_name(&full) {
                let holds = user_get_holds(dsl, ds.dsobj)?;
                rows.push((full, holds));
            }
        }
        Ok(rows)
    }

    /// The first snapshot (head first) of the recursive collection already
    /// holding `tag`, if any (C `zfs_hold_nvl`'s EEXIST names *that*
    /// snapshot — see [`Pool::first_held_recursive`]).
    #[must_use]
    pub fn first_held_recursive(&self, snap_name: &str, tag: &str) -> Option<String> {
        let (head, snap) = snap_name.rsplit_once('@')?;
        let dsl = self.dsl();
        let full_head = dsl.resolve_name(head).ok()?;
        let fs_list = dsl.descendants_of(&full_head).ok()?;
        fs_list
            .into_iter()
            .map(|fs| format!("{fs}@{snap}"))
            .find(|name| {
                dsl.dataset_by_name(name)
                    .is_some_and(|ds| ds.userholds.contains_key(tag))
            })
    }

    /// Commit a mutation on the SPA backend (K4): the txg sync re-packs the
    /// C-visible MOS and rewrites the labels — the same commit `ofs create`
    /// / `ofs destroy` run after a SPA mutation (without it a C import reads
    /// stale MOS state). A no-op on the engine backend (its writes are
    /// durable inline).
    ///
    /// # Errors
    ///
    /// As in [`SpaPool::sync`].
    pub(super) fn commit(&mut self) -> OxideResult<()> {
        match self {
            Self::Engine(_) => Ok(()),
            Self::Spa(pool) => pool.sync(),
        }
    }
}

/// The unified pool handle for the dataset verbs (`zfs get` / `zfs set` /
/// `zfs inherit`): either a separate-vdev engine pool ([`Pool`]) or a
/// C-compatible SPA pool ([`SpaPool`]) — both backends expose the same
/// dataset layer ([`DslPool`]), so the property surface is identical
/// (C `zfs_open` opens whichever registered pool owns the dataset; the
/// CLI cannot tell the two apart).
pub enum AnyPool {
    /// A separate-vdev engine pool (`pools.json`).
    Engine(Pool),
    /// A C-compatible SPA pool (`spa_pools.json`).
    Spa(SpaPool),
}

// ─────────────────────────────────────────────────────────────────────
// `zfs list` rows
// ─────────────────────────────────────────────────────────────────────

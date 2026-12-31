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
    pub fn datasets(&self) -> &BTreeMap<u64, Box<DslDataset>> {
        &self.datasets
    }

    /// The per-top space surfaces (crate-internal: forensics / parity
    /// probes read the `space_map_objs` / `metaslab_array_obj` ids to
    /// fetch the **raw on-disk** space-map bodies independently of the
    /// decoded in-memory groups). Returns owned plain data so the
    /// crate-internal [`TopSpaceMaps`] type stays unnameable outside
    /// the pool module: `[(vdev_id, [space-map object per metaslab])]`
    /// in vdev-id order.
    #[must_use]
    pub(crate) fn top_space_maps(&self) -> Vec<(u64, Vec<u64>)> {
        self.top_space_maps
            .iter()
            .map(|t| {
                (
                    t.vdev_id,
                    t.space_map_objs.iter().map(|o| o.unwrap_or(0)).collect(),
                )
            })
            .collect()
    }

    /// The dataset `dsobj`, if any (C `dsl_dataset_hold_obj`'s lookup half).
    #[must_use]
    pub fn dataset(&self, dsobj: u64) -> Option<&DslDataset> {
        self.datasets.get(&dsobj).map(|d| &**d)
    }

    /// Mutable access to `dsobj` (the sync-phase mutators ride on this).
    #[must_use]
    pub fn dataset_mut(&mut self, dsobj: u64) -> Option<&mut DslDataset> {
        self.datasets.get_mut(&dsobj).map(|d| &mut **d)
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
        children.sort_unstable();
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
            return Some(&**ds);
        }
        // `head@tag` fallback: `name` is `.../head@tag`, and the head is in
        // the map (with its snapshot record) under its own dsobj.
        let (head_name, tag) = name.rsplit_once('@')?;
        let head = self.datasets.values().find(|d| d.name == head_name)?;
        let snap_obj = head.snap_lookup(tag)?;
        self.datasets.get(&snap_obj).map(|d| &**d)
    }

    /// Whether `dsobj` is a **clone** (C `dsl_dir_is_clone`, dsl_dir.c:994):
    /// its `dd_origin_obj` names an origin that is NOT the pool's `$ORIGIN`
    /// origin snap.
    ///
    /// The D5 bookkeeping link is **not** a clone origin: every OX-created
    /// head carries `dd_origin_obj =` the pool's `$ORIGIN` snap (C
    /// `dsl_dataset.c:774`), yet such a head owns its own fresh data objset
    /// and C `zfs_receive_one` may overwrite it (`zfs receive -F` refuses
    /// only a genuine clone). This is the exact predicate the `origin`
    /// property display applies (a `$ORIGIN`-originated head renders
    /// `origin = -`, [`Self::open_impl`]) — a fresh head must never be
    /// reported as a clone.
    #[must_use]
    pub fn is_clone_dataset(&self, dsobj: u64) -> bool {
        let Some(d) = self.datasets.get(&dsobj) else {
            return false;
        };
        // The pool's `$ORIGIN` origin snap (C `dp_origin_snap`) is named by
        // the root dataset's `dd_origin_obj` (C `dsl_dir_phys_t`).
        let origin_snap = self
            .datasets
            .get(&self.root_dsobj)
            .map(|root| root.dd.dd_origin_obj)
            .unwrap_or(0);
        let origin = d.dd.dd_origin_obj;
        origin != 0 && origin != origin_snap
    }

    // -- crate-internal accessors (the zvol layer's open→use→close) ------

    /// The pool superblock (crate-internal: the Layer 9 volume read/write
    /// path runs the same open→use→close dance over the pool's MOS).
    #[must_use]
    pub(crate) const fn sb(&self) -> &DmuSuperblock {
        &*self.sb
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

    // -- the C CKO dataset key (C `dsl_crypt.c` / `zio_crypt.c`) -----------

    /// The dataset's **C CKO** master key (the C crypto-key-object read path,
    /// C `dsl_crypt.c:dsl_crypto_key_open` + `zio_crypt.c:zio_crypt_key_unwrap`).
    ///
    /// A C-built encrypted dataset stores its key material in a standalone
    /// **CKO ZAP in the MOS** (C `dsl_crypto_key_create_sync` →
    /// `zap_create(mos, DMU_OTN_ZAP_METADATA, ...)`). The CKO's object id is
    /// named by the owning `dsl_dir`'s `com.datto:crypto_key_obj` ZAP entry
    /// (C `DD_FIELD_CRYPTO_KEY_OBJ`, `dsl_dir.c` — a zapified-dnode micro
    /// ZAP), and the CKO's fields are (C `dsl_crypt.h`):
    ///
    /// | field                     | value                                    |
    /// |---------------------------|------------------------------------------|
    /// | `DSL_CRYPTO_SUITE`        | the `enum zio_encrypt` value (cipher)    |
    /// | `DSL_CRYPTO_GUID`         | the key-wrap GUID (part of the AAD)      |
    /// | `DSL_CRYPTO_VERSION`      | the key-format version (0 / 1)           |
    /// | `DSL_CRYPTO_IV`           | the 12-byte key-wrap IV                  |
    /// | `DSL_CRYPTO_MAC`          | the 16-byte key-wrap authentication tag  |
    /// | `DSL_CRYPTO_MASTER_KEY_1` | wrapped master keydata (`key_len` bytes) |
    /// | `DSL_CRYPTO_HMAC_KEY_1`   | wrapped HMAC keydata (64 bytes)          |
    /// | `keyformat`               | `ZFS_KEYFORMAT_*` (1 = `raw` is in-scope)|
    /// | `pbkdf2iters`             | PBKDF2 iterations (0 for `raw`)          |
    ///
    /// The master key is recovered exactly as C `zio_crypt_key_unwrap` does:
    /// `wrapped = master(key_len) ‖ hmac(64) ‖ mac(16)` is AES-decrypted
    /// under the caller's **raw root key** (always 32 bytes — the AES core is
    /// always AES-256; the cipher selects only the CCM/GCM mode and the
    /// master-keydata length), with the AAD derived from
    /// `(guid, crypt, version)`. C then draws a **fresh random salt** at load
    /// (`random_get_bytes`) and uses it as the write salt; OX draws the same
    /// here. The dataset's own `encryption` property is **synthesized** by C
    /// (`dsl_dataset_crypt_stats`), never stored — so the CKO's presence (not
    /// a prop) is the encryption marker.
    ///
    /// The import gate: only `keyformat=raw`, `pbkdf2iters==0`, and a cipher
    /// OX implements (all six AES-128/192/256 CCM/GCM) are accepted — a
    /// passphrase CKO or a non-cipher option refuses
    /// (meta-rule 3: refuse, never corrupt).
    ///
    /// Returns `Ok(None)` when the dataset is **not** C-encrypted (no CKO in
    /// its `dsl_dir`) — the caller then ignores `root_key`. Otherwise returns
    /// `Ok(Some((crypt, master_key, write_salt)))` for the caller to register
    /// with the dataset's ARC key registry (`Zfs::set_dataset_key`).
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no dataset with `name`;
    /// - [`Error::InvalidArgument`] — the dataset is C-encrypted but no root
    ///   key was supplied, or the root key is mis-sized;
    /// - [`Error::NotSupported`] — a `keyformat` other than `raw`, a nonzero
    ///   `pbkdf2iters`, or a cipher outside the parity set;
    /// - [`Error::Corrupt`] — a CKO field is absent / mis-sized, or the root
    ///   key fails to verify the wrapped keydata (a bad key); the mapped ZIO
    ///   error on a read failure.
    pub fn c_dataset_key(
        &self,
        name: &str,
        root_key: Option<&[u8]>,
        txg: Txg,
    ) -> OxideResult<
        Option<(
            crate::crypt::ZioCrypt,
            Vec<u8>,
            [u8; crate::crypt::ZIO_DATA_SALT_LEN],
        )>,
    > {
        let ds = self.dataset_by_name(name).ok_or(Error::DatasetNotFound)?;
        let ddobj = ds.ds.ds_dir_obj;
        if ddobj == 0 {
            return Ok(None);
        }

        let io = ZapIo::new(txg, self.arc(), self.exec());

        // C `dsl_dir_is_zapified` (dsl_dir.c:2333): the `com.datto:crypto_key_obj`
        // entry is read from the dsl_dir **only when it is zapified** — i.e. the
        // dsl_dir dnode's data type is `DMU_OTN_ZAP_METADATA` (the guard at
        // `dsl_dir.c:206-219` around `zap_lookup(mos, ddobj, DD_FIELD_CRYPTO_KEY_OBJ,
        // …)`). A plain dsl_dir (type `DMU_OT_DSL_DIR`) is a regular dnode with a
        // `DslDirPhys` bonus, **not** a ZAP: `Zap::open` on it reads the dnode
        // record as a ZAP header and reports `Corrupt`, and C skips the lookup
        // entirely. So a non-zapified dsl_dir is not C-encrypted — return `None`
        // (the dataset is unencrypted and `root_key` is ignored by the caller).
        {
            let mos = Objset::open(
                self.sb().clone(),
                self.arc(),
                MOS_OBJSET_ID,
                txg,
                self.exec(),
            )?;
            if mos.object_type(ddobj) != Some(ot::ZAP_METADATA) {
                return Ok(None);
            }
        }

        // The CKO object id: the dsl_dir's `com.datto:crypto_key_obj` ZAP
        // entry (C `DD_FIELD_CRYPTO_KEY_OBJ`, dsl_dir.c — a zapified-dnode
        // micro ZAP in the MOS). A dsl_dir without the entry is not
        // C-encrypted.
        let mut dd = Zap::open(self.sb().clone(), MOS_OBJSET_ID, ddobj, &io)?;
        let cko_obj = match dd.lookup(b"com.datto:crypto_key_obj", &io) {
            Ok(o) if o != 0 => o,
            Ok(_) => {
                dd.close();
                return Ok(None);
            }
            Err(Error::NotFound) => {
                dd.close();
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        dd.close();

        // The CKO is a standalone fat ZAP in the MOS (C
        // `dsl_crypto_key_create_sync` → `zap_create(mos, DMU_OTN_ZAP_METADATA,
        // ...)`); read its key material (C `dsl_crypto_key_open`).
        let mut cko = Zap::open(self.sb().clone(), MOS_OBJSET_ID, cko_obj, &io)?;
        let suite = cko.lookup(b"DSL_CRYPTO_SUITE", &io)?;
        let guid = cko.lookup(b"DSL_CRYPTO_GUID", &io)?;
        let version = cko.lookup(b"DSL_CRYPTO_VERSION", &io).unwrap_or(0);
        let keyformat = cko.lookup(b"keyformat", &io)?;
        let pbkdf2iters = cko.lookup(b"pbkdf2iters", &io).unwrap_or(0);
        let master_data = cko.lookup_bytes(b"DSL_CRYPTO_MASTER_KEY_1", &io)?;
        let hmac_data = cko.lookup_bytes(b"DSL_CRYPTO_HMAC_KEY_1", &io)?;
        let iv = cko.lookup_bytes(b"DSL_CRYPTO_IV", &io)?;
        let mac = cko.lookup_bytes(b"DSL_CRYPTO_MAC", &io)?;
        cko.close();

        // The cipher, from the CKO's suite value (C `zio_crypt_table` index).
        let crypt = crate::crypt::ZioCrypt::from_u8(suite as u8).ok_or(Error::Corrupt)?;

        // The import gate: `keyformat=raw` + a cipher OX implements. All six
        // AES-128/192/256 CCM/GCM ciphers are implemented (in-crate CCM core +
        // the `aes-gcm` crate); the transform is cipher-generic and keyed off
        // `key_len()`, so the gate only needs to exclude the non-cipher
        // options (`inherit` / `on` / `off`).
        const RAW: u64 = 1; // `ZFS_KEYFORMAT_RAW`.
        if keyformat != RAW || pbkdf2iters != 0 {
            // A `passphrase` CKO (the PBKDF2 branch of C
            // `zio_crypt_key_unwrap`): outside OX's modeled import set.
            return Err(Error::NotSupported);
        }
        if crypt.key_len() == 0 || !crypt.is_implemented() {
            return Err(Error::NotSupported);
        }

        // The keydata sizes. C `dsl_crypt.c` writes the master-key entry as a
        // fixed `MASTER_KEY_MAX_LEN` (32) byte field — only the first
        // `key_len` bytes are the wrapped master key, the remainder is padding
        // (C `zio_crypt_key_wrap` fills `ci_keylen` bytes of the 32-byte
        // buffer, and `dsl_crypto_key_sync_impl` stores all 32). So the entry
        // must be at least `key_len` and at most `MASTER_KEY_MAX_LEN`; we use
        // only the leading `key_len` bytes below. (hmac = 64, iv = 12, mac = 16.)
        let klen = crypt.key_len();
        if master_data.len() < klen
            || master_data.len() > crate::crypt::MASTER_KEY_MAX_LEN
            || hmac_data.len() != crate::crypt::SHA512_HMAC_KEYLEN
            || iv.len() != crate::crypt::WRAPPING_IV_LEN
            || mac.len() != crate::crypt::WRAPPING_MAC_LEN
        {
            return Err(Error::Corrupt);
        }

        // `wrapped` = `ciphertext(master ‖ hmac) ‖ mac` (C
        // `zio_crypt_key_unwrap`'s cipher_iovecs), unwrapped under the raw
        // root key. `unwrap_key` verifies the tag and returns the master key.
        let wrapped_master = &master_data[..klen];
        let mut wrapped = Vec::with_capacity(
            klen + crate::crypt::SHA512_HMAC_KEYLEN + crate::crypt::WRAPPING_MAC_LEN,
        );
        wrapped.extend_from_slice(wrapped_master);
        wrapped.extend_from_slice(&hmac_data);
        wrapped.extend_from_slice(&mac);

        let root_key = root_key.ok_or(Error::InvalidArgument)?;
        let unwrap_res = crate::crypt::unwrap_key(root_key, &iv, crypt, version, guid, &wrapped);
        let (master, _hmac) = unwrap_res?;

        // The CKO does not persist the dataset's data-key salt — C
        // `zio_crypt_key_unwrap` draws a fresh one at load
        // (`random_get_bytes(zk_salt, ZIO_DATA_SALT_LEN)`) and uses it as the
        // write salt; draw ours the same way.
        let salt_bytes = draw_bytes(&self.entropy, crate::crypt::ZIO_DATA_SALT_LEN)?;
        let salt: [u8; crate::crypt::ZIO_DATA_SALT_LEN] = salt_bytes
            .as_slice()
            .try_into()
            .map_err(|_| Error::Corrupt)?;

        Ok(Some((crypt, master, salt)))
    }

    /// Register a resolved dataset encryption key on the pool's shared ARC,
    /// keyed by the data-objset id `dsobj` (C `zio_crypt`'s keyring, the
    /// `arc.dataset_key` the read / write transforms look up).
    ///
    /// This is the [`Self::c_dataset_key`] (and the OX-native `keydata`)
    /// companion: it must run **before** the data-objset is mounted, because
    /// the mount's own reads (the master node's ZAP, the root znode) are
    /// encrypted blocks that decrypt against this registration.
    pub fn register_dataset_key(
        &self,
        dsobj: u64,
        crypt: crate::crypt::ZioCrypt,
        master: Vec<u8>,
        salt: [u8; crate::crypt::ZIO_DATA_SALT_LEN],
    ) {
        self.arc().set_dataset_key(dsobj, crypt, master, salt);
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
        self.datasets
            .values()
            .find(|d| d.ds.ds_dir_obj == dir_obj)
            .map(|d| &**d)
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
        self.datasets
            .get(&p)
            .map(|d| &**d)
            .or_else(|| self.dataset_by_dir(p))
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

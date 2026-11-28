// SPDX-License-Identifier: MIT OR Apache-2.0
//! Pool feature enablement (C `feature_enable_sync`, zfeature.c:339-403).
//!
//! The on-disk effect of `zpool set feature@<name>=enabled` (C
//! `spa_feature_enable`) and the per-feature half of `zpool upgrade` (C
//! `upgrade_enable_all`, zpool_main.c). C's `feature_enable_sync` order is
//! mirrored exactly:
//!
//! 1. no-op if the feature is already enabled in its target ZAP
//!    (`zap_contains(zapobj, guid) == 0`);
//! 2. enable each `fi_depends[i]` (recursively, in listed order);
//! 3. `zap_update(feature_descriptions, guid, 1, strlen(desc)+1, desc)`;
//! 4. `feature_sync`: stamp the refcount (`1` iff `ACTIVATE_ON_ENABLE`, else
//!    `0`) into the `features_for_read` / `_write` ZAP;
//! 5. when `enabled_txg` is itself enabled: create the
//!    `feature_enabled_txg` ZAP if absent, increment the `enabled_txg`
//!    refcount, and `zap_add(feature_enabled_txg, guid, enabling_txg)`.
//!
//! The in-core `spa_activate_mos_feature` / `spa_deactivate_mos_feature`
//! (C `feature_sync`'s tail) are skipped — they are in-memory only (no disk
//! effect) and OX's MOS features are always active.

use super::*;
use crate::dsl::feature::PoolFeature;

// The `enabled_txg` feature's GUID (C `SPA_FEATURE_ENABLED_TXG`), spelled
// out here rather than derived from the table (it is the one feature the
// enablement branch special-cases).
const ENABLED_TXG_GUID: &str = "com.delphix:enabled_txg";

impl DslPool {
    /// Resolve a feature GUID to its table entry (C `zfeature_lookup_guid`).
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — the GUID is not a registered pool feature
    ///   (C's "feature … unsupported by kernel" at userland).
    fn feature_lookup(guid: &str) -> OxideResult<PoolFeature> {
        POOL_FEATURES
            .iter()
            .copied()
            .find(|f| f.guid == guid)
            .ok_or(Error::NotSupported)
    }

    /// The ZAP object id under a pool-dir key (MOS object 1) — [`Error::NotFound`]
    /// when the key is absent (C reads the `spa_feat_*_obj` fields at load;
    /// an absent entry is a malformed pool).
    fn pool_dir_obj(&mut self, txg: Txg, key: &[u8]) -> OxideResult<u64> {
        self.with_zap(txg, NAME_ZAP_OBJ, |zap, io| zap.lookup(key, io))
    }

    /// The ZAP a feature's refcount / "is-enabled" state lives in (C:
    /// `READONLY_COMPAT` → the `features_for_write` ZAP, else the
    /// `features_for_read` ZAP). The cached `features_for_write`
    /// ([`Self::features_write_obj`]) avoids a pool-dir read on that half;
    /// the `features_for_read` ZAP and a missing cache fall back to the
    /// pool dir (C reads `spa_feat_*_obj` at `spa_load`).
    fn feature_target_zap(&mut self, txg: Txg, for_write: bool) -> OxideResult<u64> {
        if for_write {
            if let Some(obj) = self.features_write_obj {
                return Ok(obj);
            }
            return self.pool_dir_obj(txg, b"features_for_write");
        }
        self.pool_dir_obj(txg, b"features_for_read")
    }

    /// Whether `guid` is already enabled — its refcount entry present in its
    /// target ZAP (C `spa_feature_is_enabled`: `feature_get_refcount`
    /// succeeds, i.e. the ZAP lookup finds the key).
    fn feature_is_enabled(&mut self, txg: Txg, guid: &str) -> OxideResult<bool> {
        let feature = Self::feature_lookup(guid)?;
        let target = self.feature_target_zap(txg, feature.for_write)?;
        self.with_zap(txg, target, |zap, io| zap.contains(guid.as_bytes(), io))
    }

    /// Create a fresh (empty) ZAP in the MOS and wire it under the pool-dir
    /// `key` (C `zap_create_link(..., DMU_POOL_DIRECTORY_OBJECT, key)`): the
    /// `feature_enabled_txg` ZAP the enablement path creates lazily when
    /// `spa_feat_enabled_txg_obj == 0`.
    fn create_feature_zap(&mut self, txg: Txg, key: &[u8]) -> OxideResult<u64> {
        let new_obj = self.mos_next_object();
        let mut mos = Objset::open((*self.sb).clone(), &self.arc, MOS_OBJSET_ID, txg, &self.exec)?;
        mos.create_object(
            new_obj,
            MIN_BLKSIZE,
            ot::ZAP_METADATA,
            ot::NONE,
            &[],
            txg,
            &self.exec,
        )?;
        mos.write(
            new_obj,
            0,
            zap_block0(MIN_BLKSIZE, draw_zap_salt(&self.entropy)),
            txg,
            &self.arc,
            &self.exec,
        )?;
        self.sb = mos.close();
        // Wire it into the pool dir (C `zap_update` on the pool directory).
        self.with_zap(txg, NAME_ZAP_OBJ, |zap, io| zap.update(key, new_obj, io))?;
        Ok(new_obj)
    }

    /// The `feature_enabled_txg` bookkeeping (C `feature_enable_sync`'s
    /// `spa_feature_is_enabled(ENABLED_TXG)` branch): create the
    /// `feature_enabled_txg` ZAP if absent, increment the `enabled_txg`
    /// refcount (C `spa_feature_incr(ENABLED_TXG)`), and record `guid`'s
    /// enabling txg (C `zap_add(enabled_txg_obj, guid, 8, 1, &enabling_txg)`).
    fn enabled_txg_record(&mut self, txg: Txg, guid: &str) -> OxideResult<()> {
        let et_obj = match self.pool_dir_obj(txg, b"feature_enabled_txg") {
            Ok(obj) => {
                if obj != 0 {
                    obj
                } else {
                    // C `spa_feat_enabled_txg_obj == 0`: create + wire the ZAP.
                    self.create_feature_zap(txg, b"feature_enabled_txg")?
                }
            }
            Err(Error::NotFound) => self.create_feature_zap(txg, b"feature_enabled_txg")?,
            Err(e) => return Err(e),
        };
        // Increment the `enabled_txg` refcount (C `spa_feature_incr`).
        let write = self.feature_target_zap(txg, true)?; // enabled_txg is for_write
        self.with_zap(txg, write, |zap, io| {
            let cur = zap
                .lookup(ENABLED_TXG_GUID.as_bytes(), io)
                .map_err(|_| Error::NotFound)?;
            zap.update(ENABLED_TXG_GUID.as_bytes(), cur + 1, io)
        })?;
        // Record the enabling txg (C `zap_add` — a distinct key per feature,
        // safe because step (c) already excluded a re-enabled feature).
        self.with_zap(txg, et_obj, |zap, io| {
            zap.add(guid.as_bytes(), txg.to_u64(), io)
        })
    }

    /// Enable one pool feature (C `feature_enable_sync`, zfeature.c:339):
    /// a no-op if the feature is already enabled in its target ZAP;
    /// otherwise enable its dependencies (recursively, in listed order),
    /// write its description, stamp its refcount, and — when `enabled_txg`
    /// is itself enabled — run the `feature_enabled_txg` bookkeeping.
    ///
    /// Does **not** sync; the `Spa` layer commits (see [`Spa::enable_feature`]).
    /// Returns `true` when the feature was newly enabled, `false` when it was
    /// already present (C's no-op branch).
    ///
    /// # Errors
    ///
    /// - [`Error::NotSupported`] — `guid` is not a registered pool feature;
    /// - [`Error::NotFound`] — a feature ZAP, the pool dir, or the
    ///   `enabled_txg` refcount entry is missing;
    /// - the mapped ZIO error on a ZAP / object write.
    pub fn feature_enable(&mut self, guid: &str, txg: Txg) -> OxideResult<bool> {
        let feature = Self::feature_lookup(guid)?;

        // (b) the target ZAP (C: READONLY_COMPAT → for_write else for_read).
        let target = self.feature_target_zap(txg, feature.for_write)?;

        // (c) no-op if already enabled (C: `zap_contains(zapobj, guid) == 0`).
        if self.with_zap(txg, target, |zap, io| zap.contains(guid.as_bytes(), io))? {
            return Ok(false);
        }

        // (d) enable the dependencies first (C: the `fi_depends` loop, listed
        //     order — each recurses the full enablement path).
        for dep in feature.depends {
            self.feature_enable(dep, txg)?;
        }

        // (e) the description (C: `zap_update(desc_obj, guid, 1, strlen+1, desc)`).
        let desc_obj = self.pool_dir_obj(txg, b"feature_descriptions")?;
        let mut value = feature.desc.as_bytes().to_vec();
        value.push(0); // C stores the NUL (numints = strlen + 1)
        self.with_zap(txg, desc_obj, |zap, io| {
            zap.update_raw(guid.as_bytes(), &value, 1, value.len() as u64, io)
        })?;

        // (f) the refcount (C: `feature_sync(..., initial_refcount, tx)`).
        let initial_refcount = if feature.activate_on_enable { 1 } else { 0 };
        self.with_zap(txg, target, |zap, io| {
            zap.update(guid.as_bytes(), initial_refcount, io)
        })?;

        // (g) the enabled_txg bookkeeping (C: the
        //     `spa_feature_is_enabled(ENABLED_TXG)` branch).
        if self.feature_is_enabled(txg, ENABLED_TXG_GUID)? {
            self.enabled_txg_record(txg, guid)?;
        }

        Ok(true)
    }
}

//! ARC tunable side-effects (set-time handlers).
//!
//! This module implements [`TunableSet`] for the 8 ARC knobs
//! (`zfs_arc_max`, `zfs_arc_min`, `zfs_arc_dnode_limit`,
//! `zfs_arc_shrink_shift`, `zfs_arc_no_grow_shift`, `zfs_arc_sys_free`,
//! `zfs_arc_meta_balance`, and the derived `zfs_arc_meta_limit`).
//!
//! The single [`ArcTunableSet`] handles **all** 8 knobs: when any one of
//! them changes, the full set of derived limits is re-computed (matching
//! the C `arc_tuning_update(B_TRUE)` call made by every `param_set_arc_*`
//! setter in `module/os/linux/zfs/arc_os.c`).
//!
//! # Design
//!
//! - **One `TunableSet` impl for all 8 knobs.** The C setters
//!   (`param_set_arc_u64`, `param_set_arc_int`, `param_set_arc_no_grow_shift`)
//!   all call `arc_tuning_update(B_TRUE)` which re-derives **all** derived
//!   limits. We do the same: `ArcTunableSet::set` calls
//!   [`ArcCache::update_from_tunables`] which reads all 8 knobs from the
//!   [`TunableProvider`] (the source of truth) and re-derives.
//!
//! - **Validation before mutation.** If a value is out of range (e.g.
//!   `no_grow_shift >= shrink_shift`), `update_from_tunables` returns
//!   `Err(Error::InvalidArgument)` **before** modifying any state.
//!
//! - **Re-entrant-safe.** The ARC lock is held for the duration of the
//!   update (matching C `arc_mutex` in `param_set_arc_u64`).
//!
//! - **`no_std`-clean.** Uses shared references to the cache and provider;
//!   no `std` dependency, no `Arc<dyn>` (which the kernel `Arc` cannot
//!   represent without nightly `coerce_unsized`).
//!
//! # Lifetime
//!
//! `ArcTunableSet<'a>` borrows the `ArcCache` and `TunableProvider` for
//! `'a`. In the kernel module the cache and provider are module-lifetime
//! (`'static`), so this is naturally satisfied. In tests the cache and
//! provider outlive the setter.

use oxidefs_core::tunables::{TunableProvider, TunableSet, TunableValue};
use oxidefs_core::OxideResult;

use super::ArcCache;

/// The set-time side-effect handler for the 8 ARC tunable knobs.
///
/// Holds shared references to the [`ArcCache`] and the [`TunableProvider`]
/// (source of truth for the current tunable values). When any ARC knob is
/// written, this handler re-derives all derived limits via
/// [`ArcCache::update_from_tunables`].
///
/// # Example
///
/// ```ignore
/// use oxidefs_core::tunables::TunableValue;
///
/// let cache = ArcCache::new(1 << 20);
/// let provider = MyProvider::new();
/// let set = ArcTunableSet::new(&cache, &provider);
/// // After the provider writes the new backing value:
/// set.set(TunableValue::U64(1 << 30), TunableValue::U64(0))?;
/// // ArcCache::target() is now 1 << 30.
/// ```
pub struct ArcTunableSet<'a> {
    cache: &'a ArcCache,
    provider: &'a dyn TunableProvider,
}

impl<'a> ArcTunableSet<'a> {
    /// Create a new `ArcTunableSet`.
    ///
    /// # Arguments
    ///
    /// * `cache` – the ARC cache to re-derive limits on.
    /// * `provider` – the tunable provider (source of truth for current
    ///   tunable values; the provider must already have the new value
    ///   stored when `set()` is called).
    #[must_use]
    pub fn new(cache: &'a ArcCache, provider: &'a dyn TunableProvider) -> Self {
        Self { cache, provider }
    }

    /// The ARC cache this setter operates on.
    #[must_use]
    pub fn cache(&self) -> &'a ArcCache {
        self.cache
    }

    /// The tunable provider this setter reads from.
    #[must_use]
    pub fn provider(&self) -> &'a dyn TunableProvider {
        self.provider
    }
}

impl TunableSet for ArcTunableSet<'_> {
    fn set(&self, _new: TunableValue, _old: TunableValue) -> OxideResult<()> {
        // Re-derive all ARC limits from the current provider values.
        // This mirrors the C `arc_tuning_update(B_TRUE)` call that every
        // `param_set_arc_*` setter makes after storing the new value.
        //
        // The provider is the source of truth: by the time this is called,
        // the backing C variable has already been updated (or the in-memory
        // cell in the std provider). We read ALL 8 knobs and re-derive the
        // full set of derived limits, exactly as C does.
        self.cache.update_from_tunables(self.provider)
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use oxidefs_core::tunables::TunableId;

    /// A minimal in-memory `TunableProvider` for unit tests.
    ///
    /// Unset IDs fall back to their `MVP_SPECS` default (the correct
    /// `TunableValue` variant for each knob), so type-mismatch errors
    /// do not fire during tests.
    struct MemProvider {
        values: std::collections::HashMap<TunableId, TunableValue>,
    }

    impl MemProvider {
        fn new() -> Self {
            Self {
                values: std::collections::HashMap::new(),
            }
        }

        /// Set a value (simulates the provider writing the backing variable).
        fn set_value(&mut self, id: TunableId, v: TunableValue) {
            self.values.insert(id, v);
        }
    }

    impl Default for MemProvider {
        fn default() -> Self {
            Self::new()
        }
    }

    impl TunableProvider for MemProvider {
        fn get(&self, id: TunableId) -> TunableValue {
            if let Some(v) = self.values.get(&id) {
                *v
            } else {
                // Fall back to the spec default (correct variant).
                match oxidefs_core::tunables::mvp_spec(id) {
                    Some(s) => s.default,
                    None => TunableValue::U64(0),
                }
            }
        }

        fn set(&self, _id: TunableId, _v: TunableValue) -> OxideResult<()> {
            Ok(())
        }

        fn spec(&self, id: TunableId) -> &'static oxidefs_core::tunables::TunableSpec {
            oxidefs_core::tunables::mvp_spec_panic(id)
        }

        fn all(&self) -> &'static [oxidefs_core::tunables::TunableSpec] {
            oxidefs_core::tunables::MVP_SPECS
        }
    }

    // ── valid transition ──────────────────────────────────────────────

    #[test]
    fn valid_set_updates_target() {
        let cache = ArcCache::new(1024);
        let mut provider = MemProvider::new();
        provider.set_value(TunableId::ArcMax, TunableValue::U64(4096));
        let set = ArcTunableSet::new(&cache, &provider);

        set.set(TunableValue::U64(4096), TunableValue::U64(0))
            .unwrap();
        assert_eq!(cache.target(), 4096);
    }

    #[test]
    fn valid_set_updates_meta_limit() {
        let cache = ArcCache::new(10_000);
        let mut provider = MemProvider::new();
        provider.set_value(TunableId::ArcMax, TunableValue::U64(10_000));
        // meta_balance defaults to 500 → meta_limit = 10_000 * 500 / 1000 = 5000
        let set = ArcTunableSet::new(&cache, &provider);

        set.set(TunableValue::U64(10_000), TunableValue::U64(0))
            .unwrap();
        assert_eq!(cache.meta_limit(), 5000);
    }

    #[test]
    fn valid_set_updates_dnode_limit() {
        let cache = ArcCache::new(100_000);
        let mut provider = MemProvider::new();
        provider.set_value(TunableId::ArcMax, TunableValue::U64(100_000));
        provider.set_value(TunableId::ArcDnodeLimit, TunableValue::U64(5000));
        let set = ArcTunableSet::new(&cache, &provider);

        set.set(TunableValue::U64(5000), TunableValue::U64(0))
            .unwrap();
        assert_eq!(cache.dnode_limit(), 5000);
    }

    #[test]
    fn valid_set_updates_min() {
        let cache = ArcCache::new(100_000);
        let mut provider = MemProvider::new();
        provider.set_value(TunableId::ArcMax, TunableValue::U64(100_000));
        provider.set_value(TunableId::ArcMin, TunableValue::U64(20_000));
        let set = ArcTunableSet::new(&cache, &provider);

        set.set(TunableValue::U64(20_000), TunableValue::U64(0))
            .unwrap();
        assert_eq!(cache.min(), 20_000);
    }

    #[test]
    fn valid_set_min_clamped_to_target() {
        let cache = ArcCache::new(10_000);
        let mut provider = MemProvider::new();
        provider.set_value(TunableId::ArcMax, TunableValue::U64(10_000));
        // arc_min = 20_000 exceeds target → clamped to 10_000
        provider.set_value(TunableId::ArcMin, TunableValue::U64(20_000));
        let set = ArcTunableSet::new(&cache, &provider);

        set.set(TunableValue::U64(20_000), TunableValue::U64(0))
            .unwrap();
        assert_eq!(cache.min(), 10_000);
    }

    #[test]
    fn valid_set_with_shrink_shift() {
        let cache = ArcCache::new(100_000);
        let mut provider = MemProvider::new();
        provider.set_value(TunableId::ArcMax, TunableValue::U64(100_000));
        provider.set_value(TunableId::ArcShrinkShift, TunableValue::U32(6));
        provider.set_value(TunableId::ArcNoGrowShift, TunableValue::U32(3));
        let set = ArcTunableSet::new(&cache, &provider);

        // no_grow_shift (3) < shrink_shift (6) → valid
        set.set(TunableValue::U32(3), TunableValue::U32(0)).unwrap();
        assert_eq!(cache.target(), 100_000);
    }

    // ── invalid transition ────────────────────────────────────────────

    #[test]
    fn invalid_no_grow_eq_shrink_is_rejected() {
        let cache = ArcCache::new(100_000);
        let target_before = cache.target();

        let mut provider = MemProvider::new();
        provider.set_value(TunableId::ArcMax, TunableValue::U64(100_000));
        provider.set_value(TunableId::ArcShrinkShift, TunableValue::U32(5));
        // no_grow_shift == shrink_shift (5) → invalid
        provider.set_value(TunableId::ArcNoGrowShift, TunableValue::U32(5));
        let set = ArcTunableSet::new(&cache, &provider);

        let result = set.set(TunableValue::U32(5), TunableValue::U32(0));
        assert!(result.is_err());
        // State unchanged (validation failed before mutation).
        assert_eq!(cache.target(), target_before);
    }

    #[test]
    fn invalid_no_grow_gt_shrink_is_rejected() {
        let cache = ArcCache::new(100_000);
        let target_before = cache.target();

        let mut provider = MemProvider::new();
        provider.set_value(TunableId::ArcMax, TunableValue::U64(100_000));
        provider.set_value(TunableId::ArcShrinkShift, TunableValue::U32(3));
        // no_grow_shift (7) > shrink_shift (3) → invalid
        provider.set_value(TunableId::ArcNoGrowShift, TunableValue::U32(7));
        let set = ArcTunableSet::new(&cache, &provider);

        let result = set.set(TunableValue::U32(7), TunableValue::U32(0));
        assert!(result.is_err());
        assert_eq!(cache.target(), target_before);
    }

    // ── idempotent re-set ─────────────────────────────────────────────

    #[test]
    fn idempotent_re_set_produces_same_state() {
        let cache = ArcCache::new(50_000);
        let mut provider = MemProvider::new();
        provider.set_value(TunableId::ArcMax, TunableValue::U64(80_000));
        provider.set_value(TunableId::ArcMetaBalance, TunableValue::U32(400));
        let set = ArcTunableSet::new(&cache, &provider);

        // First set.
        set.set(TunableValue::U64(80_000), TunableValue::U64(50_000))
            .unwrap();
        let target_1 = cache.target();
        let meta_1 = cache.meta_limit();

        // Second set (same values from the provider).
        set.set(TunableValue::U64(80_000), TunableValue::U64(80_000))
            .unwrap();
        assert_eq!(cache.target(), target_1);
        assert_eq!(cache.meta_limit(), meta_1);
    }

    // ── Send + Sync ───────────────────────────────────────────────────

    #[test]
    fn arc_tunable_set_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ArcTunableSet<'static>>();
    }

    #[test]
    fn arc_tunable_set_is_object_safe() {
        fn assert_object_safe(_: &dyn TunableSet) {}
        let _ = assert_object_safe;
    }
}

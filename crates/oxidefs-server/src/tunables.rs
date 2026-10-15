//! # oxidefs-server tunables — std in-memory `TunableProvider`
//!
//! PHASE 1.4 / PHASE 6 deliverable (50_PLAN_KMOD_TUNABLES.md): a
//! `std`-backed, in-memory [`TunableProvider`] for the FUSE daemon and the
//! userspace test harness.
//!
//! # Design
//!
//! - **Backing store.** A `HashMap<TunableId, BackingValue>` stores the live
//!   value for every tunable in the provider's spec table. `TunableId` is
//!   `#[non_exhaustive]` in the core crate, so the provider cannot rely on
//!   discriminant-indexed arrays; the hash-map form is stable across new
//!   variants and works for both the MVP table and a future generated table.
//!
//! - **Default seeding.** On construction every slot is initialised to the
//!   spec's [`TunableSpec::default`], so a fresh provider reports the exact
//!   C-parity defaults from the spec table.
//!
//! - **`set()` semantics.**
//!   1. `Perm::Ro` → `Err(Error::ReadOnly)` (the value is *not* written).
//!   2. Type validation: the supplied [`TunableValue`] must match the spec's
//!      declared [`TunableType`], otherwise `Err(Error::InvalidArgument)`.
//!   3. Backing store is updated (the new value is now visible to `get`).
//!   4. If a [`TunableSet`] is registered for the id, it is invoked with
//!      `(new, old)`. A `TunableSet::set` error is propagated to the caller
//!      but does *not* roll the backing value back — this mirrors the kernel
//!      path where `module_param_call` stores the value *before* invoking the
//!      side-effect hook (`rust_kmod_tunable_side_effect`).
//!
//! - **`TunableSet` registry.** A `HashMap<TunableId, &'static dyn TunableSet>`
//!   lets the provider call the registered side-effect handler. Setters must
//!   be `'static` (object-safe, `Send + Sync` — both enforced by the
//!   [`TunableSet`] trait bounds).
//!
//! - **`Send + Sync`.** All fields are `Send + Sync`; no manual unsafe is
//!   needed. This userspace provider uses a `Mutex` for simplicity and safe
//!   concurrent access. The in-kernel Linux backend can instead read/write
//!   the C backing variables directly and only invoke the same `TunableSet`
//!   logic on writes.
//!
//! # Thread-safety contract
//!
//! Both `get()` and `set()` are internally locked, so concurrent calls from
//! multiple FUSE worker threads are safe. For hot-path no_std kernels, prefer
//! the direct extern-variable pattern rather than this std provider.

use std::collections::HashMap;
use std::sync::Mutex;

use oxidefs_core::tunables::{
    TunableId, TunableProvider, TunableSet, TunableSpec, TunableType, TunableValue,
};
use oxidefs_core::{Error, OxideResult};

// ─────────────────────────────────────────────────────────────────────
// Backing store
// ─────────────────────────────────────────────────────────────────────

/// Type-erased backing value for one tunable slot.
///
/// `U64` covers `U8`, `U32`, `U64`, and `Bool` slots; `I64` covers `I32` and
/// `I64`; `Str` owns its `String` so a `TunableValue::Str` pointer produced
/// by `as_value` points into the slot's owned allocation for the duration of
/// the borrow.
#[derive(Debug, Clone)]
enum BackingValue {
    U64(u64),
    I64(i64),
    Str(String),
}

impl BackingValue {
    /// Convert a [`TunableValue`] into a backing slot of the given type.
    fn from_value(v: TunableValue, ty: TunableType) -> Result<Self, Error> {
        match (ty, v) {
            (TunableType::U8, TunableValue::U8(x)) => Ok(Self::U64(x as u64)),
            (TunableType::U32, TunableValue::U32(x)) => Ok(Self::U64(x as u64)),
            (TunableType::U64, TunableValue::U64(x)) => Ok(Self::U64(x)),
            (TunableType::I32, TunableValue::I32(x)) => Ok(Self::I64(x as i64)),
            (TunableType::I64, TunableValue::I64(x)) => Ok(Self::I64(x)),
            (TunableType::Bool, TunableValue::U8(x)) => Ok(Self::U64(x as u64)),
            (TunableType::Str, TunableValue::Str(ptr, len)) => {
                // SAFETY: The producer of a `TunableValue::Str` guarantees that
                // `ptr` is valid for at least `len` bytes.
                let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
                Ok(Self::Str(String::from_utf8_lossy(bytes).into_owned()))
            }
            _ => Err(Error::InvalidArgument),
        }
    }

    /// Convert to a [`TunableValue`] using the slot's declared type.
    fn as_value(&self, ty: TunableType) -> TunableValue {
        match (self, ty) {
            (Self::U64(v), TunableType::U8) => TunableValue::U8(*v as u8),
            (Self::U64(v), TunableType::U32) => TunableValue::U32(*v as u32),
            (Self::U64(v), TunableType::U64) => TunableValue::U64(*v),
            (Self::I64(v), TunableType::I32) => TunableValue::I32(*v as i32),
            (Self::I64(v), TunableType::I64) => TunableValue::I64(*v),
            (Self::U64(v), TunableType::Bool) => TunableValue::U8(if *v != 0 { 1 } else { 0 }),
            (Self::Str(s), TunableType::Str) => {
                let bytes = s.as_bytes();
                let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
                TunableValue::Str(bytes.as_ptr(), len)
            }
            _ => TunableValue::U64(0),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Provider
// ─────────────────────────────────────────────────────────────────────

/// In-memory [`TunableProvider`] backed by a static [`TunableSpec`] table.
///
/// Construct with [`Self::new`] for the MVP spec table, or with
/// [`Self::with_specs`] for a custom static table. Use
/// [`Self::register_setter`] to attach [`TunableSet`] side-effect handlers
/// (e.g. the ARC `ArcTunableSet`).
///
/// # Example
///
/// Use `InMemoryTunableProvider::new`, then call `get` and `set` through the
/// [`TunableProvider`] trait. Defaults come from the spec table.
//#[derive(Debug)]
pub struct InMemoryTunableProvider {
    specs: &'static [TunableSpec],
    values: Mutex<HashMap<TunableId, BackingValue>>,
    setters: Mutex<HashMap<TunableId, &'static dyn TunableSet>>,
}

impl InMemoryTunableProvider {
    /// Create a provider seeded with the MVP spec defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::with_specs(oxidefs_core::tunables::MVP_SPECS)
    }

    /// Create a provider from an arbitrary static spec table.
    #[must_use]
    pub fn with_specs(specs: &'static [TunableSpec]) -> Self {
        let mut values = HashMap::with_capacity(specs.len());
        for spec in specs {
            if let Ok(bv) = BackingValue::from_value(spec.default, spec.ty) {
                values.insert(spec.id, bv);
            }
        }
        Self {
            specs,
            values: Mutex::new(values),
            setters: Mutex::new(HashMap::new()),
        }
    }

    /// Create a provider and pre-register a set of side-effect handlers.
    #[must_use]
    pub fn with_setters(
        setters: impl IntoIterator<Item = (TunableId, &'static dyn TunableSet)>,
    ) -> Self {
        let mut p = Self::new();
        for (id, set) in setters {
            p.register_setter(id, set);
        }
        p
    }

    /// Look up a spec by id.
    #[must_use]
    pub fn spec_for(&self, id: TunableId) -> Option<&'static TunableSpec> {
        self.specs.iter().find(|s| s.id == id)
    }

    fn spec_panic(&self, id: TunableId) -> &'static TunableSpec {
        self.spec_for(id)
            .unwrap_or_else(|| panic!("tunable {id:?} not found in provider spec table"))
    }

    /// Register a [`TunableSet`] for `id`. Replaces any previously
    /// registered handler for that id.
    pub fn register_setter(&mut self, id: TunableId, set: &'static dyn TunableSet) {
        if self.spec_for(id).is_none() {
            return;
        }
        if let Ok(mut setters) = self.setters.lock() {
            setters.insert(id, set);
        }
    }

    /// Number of registered side-effect handlers.
    #[must_use]
    pub fn setter_count(&self) -> usize {
        match self.setters.lock() {
            Ok(setters) => setters.len(),
            Err(_) => 0,
        }
    }

    fn setter_for(&self, id: TunableId) -> Option<&'static dyn TunableSet> {
        match self.setters.lock() {
            Ok(setters) => setters.get(&id).copied(),
            Err(_) => None,
        }
    }

    fn get_value(&self, id: TunableId, spec: &'static TunableSpec) -> TunableValue {
        match self.values.lock() {
            Ok(values) => values
                .get(&id)
                .map(|bv| bv.as_value(spec.ty))
                .unwrap_or(spec.default),
            Err(_) => spec.default,
        }
    }

    fn insert_value(
        &self,
        id: TunableId,
        v: TunableValue,
        spec: &'static TunableSpec,
    ) -> OxideResult<TunableValue> {
        let new_backing = BackingValue::from_value(v, spec.ty)?;
        match self.values.lock() {
            Ok(mut values) => {
                let old = values
                    .get(&id)
                    .map(|bv| bv.as_value(spec.ty))
                    .unwrap_or(spec.default);
                values.insert(id, new_backing);
                Ok(old)
            }
            Err(_) => Ok(spec.default),
        }
    }

    /// Parse a textual tunable value using the spec's declared type.
    ///
    /// This is useful for `--tunable name=value` CLI flags and environment
    /// seeding.
    pub fn parse_value(spec: &TunableSpec, input: &str) -> OxideResult<TunableValue> {
        match spec.ty {
            TunableType::U8 => {
                let v = input.parse::<u8>().map_err(|_| Error::InvalidArgument)?;
                Ok(TunableValue::U8(v))
            }
            TunableType::U32 => {
                let v = input.parse::<u32>().map_err(|_| Error::InvalidArgument)?;
                Ok(TunableValue::U32(v))
            }
            TunableType::U64 => {
                let v = input.parse::<u64>().map_err(|_| Error::InvalidArgument)?;
                Ok(TunableValue::U64(v))
            }
            TunableType::I32 => {
                let v = input.parse::<i32>().map_err(|_| Error::InvalidArgument)?;
                Ok(TunableValue::I32(v))
            }
            TunableType::I64 => {
                let v = input.parse::<i64>().map_err(|_| Error::InvalidArgument)?;
                Ok(TunableValue::I64(v))
            }
            TunableType::Bool => {
                let v = input.parse::<bool>().map_err(|_| Error::InvalidArgument)?;
                Ok(TunableValue::U8(if v { 1 } else { 0 }))
            }
            TunableType::Str => {
                let len = u32::try_from(input.len()).map_err(|_| Error::InvalidArgument)?;
                Ok(TunableValue::Str(input.as_ptr(), len))
            }
        }
    }

    /// Seed writable tunables from `OXO_T_<name>` environment variables.
    ///
    /// Returns the number of tunables successfully seeded. Invalid values are
    /// ignored. This intentionally updates the backing store directly without
    /// invoking `TunableSet` handlers; subsystem constructors should read the
    /// seeded values through the provider.
    pub fn seed_from_env(&mut self) -> usize {
        let mut seeded = 0usize;
        for spec in self.specs {
            if !spec.is_writable() {
                continue;
            }
            let var = format!("OXO_T_{}", spec.name);
            let Ok(input) = std::env::var(&var) else {
                continue;
            };
            let Ok(value) = Self::parse_value(spec, &input) else {
                continue;
            };
            if let Ok(old) = self.insert_value(spec.id, value, spec) {
                let _ = old;
                seeded += 1;
            }
        }
        seeded
    }
}

impl Default for InMemoryTunableProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl TunableProvider for InMemoryTunableProvider {
    fn get(&self, id: TunableId) -> TunableValue {
        let spec = self.spec_panic(id);
        self.get_value(id, spec)
    }

    fn set(&self, id: TunableId, v: TunableValue) -> OxideResult<()> {
        let spec = self.spec_panic(id);

        if !spec.is_writable() {
            return Err(Error::ReadOnly);
        }

        let old = self.insert_value(id, v, spec)?;

        if let Some(setter) = self.setter_for(id) {
            setter.set(v, old)?;
        }

        Ok(())
    }

    fn spec(&self, id: TunableId) -> &'static TunableSpec {
        self.spec_panic(id)
    }

    fn all(&self) -> &'static [TunableSpec] {
        self.specs
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use oxidefs_core::tunables::Perm;

    struct RecordingSet {
        last_new: Mutex<Option<TunableValue>>,
        last_old: Mutex<Option<TunableValue>>,
    }

    impl RecordingSet {
        const fn new() -> Self {
            Self {
                last_new: Mutex::new(None),
                last_old: Mutex::new(None),
            }
        }

        fn last_new(&self) -> Option<TunableValue> {
            self.last_new.lock().map(|g| *g).unwrap_or_default()
        }

        fn last_old(&self) -> Option<TunableValue> {
            self.last_old.lock().map(|g| *g).unwrap_or_default()
        }
    }

    impl TunableSet for RecordingSet {
        fn set(&self, new: TunableValue, old: TunableValue) -> OxideResult<()> {
            if let Ok(mut guard) = self.last_new.lock() {
                *guard = Some(new);
            }
            if let Ok(mut guard) = self.last_old.lock() {
                *guard = Some(old);
            }
            Ok(())
        }
    }

    struct FailingSet;

    impl TunableSet for FailingSet {
        fn set(&self, _new: TunableValue, _old: TunableValue) -> OxideResult<()> {
            Err(Error::NotSupported)
        }
    }

    static RO_SPECS: &[TunableSpec] = &[TunableSpec {
        id: TunableId::ArcMax,
        name: "custom_ro",
        cvar: "oxidefs_custom_ro",
        ty: TunableType::U64,
        default: TunableValue::U64(42),
        perm: Perm::Ro,
        desc: "read-only test tunable",
        scope: None,
        is_call: false,
    }];

    #[test]
    fn provider_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<InMemoryTunableProvider>();
    }

    #[test]
    fn provider_is_object_safe() {
        fn assert_object_safe(_: &dyn TunableProvider) {}
        let _ = assert_object_safe;
    }

    #[test]
    fn fresh_provider_reports_spec_defaults() {
        let p = InMemoryTunableProvider::new();
        for spec in oxidefs_core::tunables::MVP_SPECS {
            assert_eq!(
                p.get(spec.id),
                spec.default,
                "default for {} must match the spec",
                spec.name
            );
        }
    }

    #[test]
    fn all_returns_mvp_specs() {
        let p = InMemoryTunableProvider::new();
        let all = p.all();
        let mvp = oxidefs_core::tunables::MVP_SPECS;
        assert_eq!(all.len(), mvp.len());
        assert!(std::ptr::eq(all.as_ptr(), mvp.as_ptr()));
    }

    #[test]
    fn spec_lookup_matches_mvp() {
        let p = InMemoryTunableProvider::new();
        assert_eq!(p.spec(TunableId::ArcMax).name, "zfs_arc_max");
        assert_eq!(p.spec(TunableId::LogLevel).name, "log_level");
    }

    #[test]
    fn with_specs_uses_custom_table() {
        let p = InMemoryTunableProvider::with_specs(RO_SPECS);
        let all = p.all();
        assert_eq!(all.len(), RO_SPECS.len());
        assert!(std::ptr::eq(all.as_ptr(), RO_SPECS.as_ptr()));
        assert_eq!(p.get(TunableId::ArcMax), TunableValue::U64(42));
        assert!(p.spec_for(TunableId::ArcMin).is_none());
    }

    #[test]
    fn round_trip_rw_tunable() {
        let p = InMemoryTunableProvider::new();
        let new = TunableValue::U64(1 << 30);
        p.set(TunableId::ArcMax, new).unwrap();
        assert_eq!(p.get(TunableId::ArcMax), new);

        let new2 = TunableValue::U64(1 << 31);
        p.set(TunableId::ArcMax, new2).unwrap();
        assert_eq!(p.get(TunableId::ArcMax), new2);
    }

    #[test]
    fn int_and_bool_tunables_round_trip() {
        let p = InMemoryTunableProvider::new();
        p.set(TunableId::LogLevel, TunableValue::U32(7)).unwrap();
        assert_eq!(p.get(TunableId::LogLevel), TunableValue::U32(7));

        p.set(TunableId::EnforceSecpolicy, TunableValue::U8(0))
            .unwrap();
        assert_eq!(p.get(TunableId::EnforceSecpolicy), TunableValue::U8(0));
    }

    #[test]
    fn type_mismatch_is_rejected() {
        let p = InMemoryTunableProvider::new();
        assert!(matches!(
            p.set(TunableId::ArcMax, TunableValue::U32(1)),
            Err(Error::InvalidArgument)
        ));
        assert_eq!(p.get(TunableId::ArcMax), TunableValue::U64(0));
    }

    #[test]
    fn read_only_tunable_rejects_write() {
        let p = InMemoryTunableProvider::with_specs(RO_SPECS);
        assert!(matches!(
            p.set(TunableId::ArcMax, TunableValue::U64(1)),
            Err(Error::ReadOnly)
        ));
        assert_eq!(p.get(TunableId::ArcMax), TunableValue::U64(42));
    }

    #[test]
    fn setter_is_invoked_with_new_then_old() {
        let rec = Box::leak(Box::new(RecordingSet::new()));
        let set: &'static dyn TunableSet = rec;
        let p = InMemoryTunableProvider::with_setters([(TunableId::ArcMax, set)]);
        assert_eq!(p.setter_count(), 1);

        p.set(TunableId::ArcMax, TunableValue::U64(4096)).unwrap();
        assert_eq!(rec.last_new(), Some(TunableValue::U64(4096)));
        assert_eq!(rec.last_old(), Some(TunableValue::U64(0)));

        p.set(TunableId::ArcMax, TunableValue::U64(8192)).unwrap();
        assert_eq!(rec.last_new(), Some(TunableValue::U64(8192)));
        assert_eq!(rec.last_old(), Some(TunableValue::U64(4096)));
    }

    #[test]
    fn setter_error_propagates_but_value_is_stored() {
        let failing: &'static dyn TunableSet = Box::leak(Box::new(FailingSet));
        let p = InMemoryTunableProvider::with_setters([(TunableId::ArcMin, failing)]);

        let new = TunableValue::U64(1234);
        let res = p.set(TunableId::ArcMin, new);
        assert!(res.is_err());
        assert_eq!(p.get(TunableId::ArcMin), new);
    }

    #[test]
    fn unregistered_tunable_has_no_side_effect() {
        let p = InMemoryTunableProvider::new();
        assert_eq!(p.setter_count(), 0);
        p.set(TunableId::ArcShrinkShift, TunableValue::U32(6))
            .unwrap();
        assert_eq!(p.get(TunableId::ArcShrinkShift), TunableValue::U32(6));
    }

    #[test]
    fn re_register_replaces_handler() {
        struct OkSet;
        impl TunableSet for OkSet {
            fn set(&self, _new: TunableValue, _old: TunableValue) -> OxideResult<()> {
                Ok(())
            }
        }

        let a: &'static dyn TunableSet = Box::leak(Box::new(OkSet));
        let b: &'static dyn TunableSet = Box::leak(Box::new(FailingSet));

        let mut p = InMemoryTunableProvider::new();
        p.register_setter(TunableId::ArcMax, a);
        assert_eq!(p.setter_count(), 1);
        assert!(p.set(TunableId::ArcMax, TunableValue::U64(1)).is_ok());

        p.register_setter(TunableId::ArcMax, b);
        assert_eq!(p.setter_count(), 1, "re-register must not grow the count");
        assert!(p.set(TunableId::ArcMax, TunableValue::U64(2)).is_err());
    }

    #[test]
    fn provider_works_as_dyn_trait_object() {
        let p = InMemoryTunableProvider::new();
        let dyn_p: &dyn TunableProvider = &p;
        assert_eq!(dyn_p.get(TunableId::ArcMetaBalance), TunableValue::U32(500));
        assert_eq!(dyn_p.all().len(), oxidefs_core::tunables::MVP_SPECS.len());
    }

    #[test]
    fn parse_value_scalar_and_bool() {
        let u64_spec = InMemoryTunableProvider::new().spec(TunableId::ArcMax);
        assert_eq!(
            InMemoryTunableProvider::parse_value(u64_spec, "1234").unwrap(),
            TunableValue::U64(1234)
        );

        let bool_spec = InMemoryTunableProvider::new().spec(TunableId::EnforceSecpolicy);
        assert_eq!(
            InMemoryTunableProvider::parse_value(bool_spec, "true").unwrap(),
            TunableValue::U8(1)
        );
        assert_eq!(
            InMemoryTunableProvider::parse_value(bool_spec, "false").unwrap(),
            TunableValue::U8(0)
        );

        assert!(InMemoryTunableProvider::parse_value(u64_spec, "not-a-number").is_err());
    }
}

//! Transaction group engine.
//!
//! Each txg has three phases: open, sync, and quiesce.
//! The txg system coordinates the commit of all changes made during
//! the open phase to disk during the sync phase.

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use oxidefs_kernel::sync::{Arc, Mutex};

/// Transaction group number type
pub type TxgNumber = u64;

/// Transaction group state
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TxgState {
    Open,
    Sync,
    Closed,
}

/// Transaction group
pub struct TransactionGroup {
    /// Transaction group number
    pub number: TxgNumber,

    /// Current state
    state: TxgState,

    /// Sync started time
    sync_start: u64,

    /// List of sync callbacks
    sync_callbacks: Vec<fn()>,
}

impl TransactionGroup {
    pub fn new(number: TxgNumber) -> Self {
        TransactionGroup {
            number,
            state: TxgState::Open,
            sync_start: 0,
            sync_callbacks: Vec::new(),
        }
    }

    /// Add a sync callback
    pub fn add_sync_callback(&mut self, cb: fn()) {
        self.sync_callbacks.push(cb);
    }

    /// Transition to sync state
    pub fn open_sync(&mut self) {
        self.state = TxgState::Sync;
        self.sync_start = 0; // TODO: use time source
    }

    /// Transition to closed state
    pub fn close_sync(&mut self) {
        self.state = TxgState::Closed;
    }

    /// Run all sync callbacks
    pub fn run_sync_callbacks(&self) {
        for cb in &self.sync_callbacks {
            cb();
        }
    }

    /// Get elapsed time since sync started (nanoseconds)
    pub fn sync_elapsed(&self) -> u64 {
        if self.sync_start == 0 {
            return 0;
        }
        // TODO: use time source
        0
    }
}

/// `TXG_INITIAL` (`include/sys/txg.h`) — the first txg a *new* pool takes.
///
/// C `spa_create` (spa.c) sets `txg = TXG_INITIAL` (4) as `spa_first_txg`, so
/// a pool C creates is first synced at txg 4 and publishes `ub_txg >= 4`.
///
/// This matters beyond cosmetics: C `zil_alloc` initialises *every* zilog's
/// `zl_destroy_txg` to `TXG_INITIAL - 1` (3) as a "never destroyed" sentinel
/// (zil.c:4399), and `zil_sync`'s ZIL-destroy branch fires on the bare
/// equality `zl_destroy_txg == txg` — no `zil_destroy()` call required. A pool
/// whose import first syncs at txg 3 (a pool whose `last_synced_txg` is 2,
/// i.e. `ub_txg == 1`) would therefore enter the MOS ZIL-destroy path and
/// NULL-deref in `dsl_dataset_feature_is_active(NULL, …)`. Starting a new
/// pool at txg 4 keeps every import's first txg at 5 or higher.
pub const TXG_INITIAL: u64 = 4;

/// Transaction group manager for a pool.
///
/// Wired into the SPA path: [`Spa::sync`](crate::spa::Spa::sync) drives the
/// open → sync rotation (`begin_sync` / `complete_sync`) and runs the
/// callbacks registered for the syncing txg ([`TxgManager::run_sync_callbacks`]).
pub struct TxgManager {
    /// Pool name (for logging)
    pool_name: String,

    /// Current txg number (atomic so `TxgManager` is `Sync`; reads are
    /// lock-free, writes happen under the outer `Mutex<TxgManager>` in `Spa`).
    current_txg: AtomicU64,

    /// Open txg
    open_txg: Option<Arc<Mutex<TransactionGroup>>>,

    /// Syncing txg
    sync_txg: Option<Arc<Mutex<TransactionGroup>>>,

    /// Waiting txg
    wait_txg: Option<Arc<Mutex<TransactionGroup>>>,
}

impl TxgManager {
    /// Create a new txg manager. The first `open()` returns 1.
    pub fn new(pool_name: &str) -> Self {
        Self::new_seeded(pool_name, 0)
    }

    /// Create a txg manager whose first `open()` returns `seed + 1`.
    ///
    /// The create path seeds this at [`TXG_INITIAL`] − 1 so the first synced
    /// txg is `TXG_INITIAL` (4), byte-for-byte matching C `spa_create` (see
    /// the [`TXG_INITIAL`] note — the sentinel-collision hazard of a lower
    /// first txg).
    pub fn new_seeded(pool_name: &str, seed: u64) -> Self {
        TxgManager {
            pool_name: pool_name.to_string(),
            current_txg: AtomicU64::new(seed),
            open_txg: None,
            sync_txg: None,
            wait_txg: None,
        }
    }

    /// Create a txg manager seeded from an existing txg number (an imported
    /// pool's loaded uberblock `ub_txg`). The first `open()` then returns
    /// `initial_txg + 1`, matching C `spa_ld_select_uberblock_done`'s
    /// `spa_first_txg = spa_last_synced_txg + 1`. Stamping a lower txg on the
    /// first sync after import would make the best-uberblock selection (max
    /// `ub_txg`) ignore this sync's `ub_rootbp` on every later import.
    pub fn new_with_txg(pool_name: &str, initial_txg: u64) -> Self {
        TxgManager {
            pool_name: pool_name.to_string(),
            current_txg: AtomicU64::new(initial_txg),
            open_txg: None,
            sync_txg: None,
            wait_txg: None,
        }
    }

    /// Get the current open txg
    pub fn open_txg(&self) -> Option<Arc<Mutex<TransactionGroup>>> {
        self.open_txg.clone()
    }

    /// The pool name this manager was created for (for logging / diagnostics).
    #[must_use]
    pub fn pool_name(&self) -> &str {
        &self.pool_name
    }

    /// Get the current txg number (lock-free atomic read).
    pub fn current_txg(&self) -> TxgNumber {
        self.current_txg.load(AtomicOrdering::SeqCst)
    }

    /// Ensure an open (unsynced) txg is active, opening — i.e. advancing to —
    /// a fresh one when the current txg has been retired by a completed sync.
    /// Returns the active txg number.
    ///
    /// C parity: a txg is single-use. `txg_sync_done` retires it and the next
    /// transaction takes `last_synced + 1` (`txg_hold_open`). Without this, every
    /// `sync` under one import stamps the same txg and clobbers the same
    /// uberblock ring slot, so the "a fallback uberblock at a new slot per
    /// write" guarantee (C `vdev_uberblock_slot = txg % count`) is lost: a
    /// second sync overwrites the first instead of adding a fallback.
    pub fn ensure_open_txg(&mut self) -> TxgNumber {
        if self.open_txg.is_none() {
            self.open();
        }
        self.current_txg()
    }

    /// Open a new transaction group
    pub fn open(&mut self) -> Arc<Mutex<TransactionGroup>> {
        // Rotate: wait -> sync -> open
        if let Some(wait) = self.wait_txg.take() {
            // Wait txg is now closed, can be dropped
            drop(wait);
        }

        if let Some(sync) = self.sync_txg.take() {
            self.wait_txg = Some(sync);
        }

        self.current_txg.fetch_add(1, AtomicOrdering::SeqCst);
        let new_txg = Arc::new(Mutex::new(TransactionGroup::new(self.current_txg())));
        self.open_txg = Some(new_txg.clone());
        new_txg
    }

    /// Begin sync for the current open txg
    pub fn begin_sync(&mut self) -> Option<Arc<Mutex<TransactionGroup>>> {
        let txg = self.open_txg.take()?;
        txg.lock().open_sync();
        self.sync_txg = Some(txg.clone());
        Some(txg)
    }

    /// Complete sync for the current syncing txg
    pub fn complete_sync(&mut self) {
        if let Some(sync) = self.sync_txg.as_ref() {
            sync.lock().close_sync();
        }
    }

    /// Add a sync callback to the open txg (it runs during that txg's sync,
    /// see [`TxgManager::run_sync_callbacks`]).
    pub fn add_sync_callback(&self, cb: fn()) {
        if let Some(open) = &self.open_txg {
            open.lock().add_sync_callback(cb);
        }
    }

    /// Run the sync callbacks of the txg currently being synced. Called by
    /// the SPA sync path between the data commit and the label/uberblock
    /// write (C `spa_sync` runs the registered txg callbacks during sync).
    pub fn run_sync_callbacks(&self) {
        if let Some(sync) = &self.sync_txg {
            sync.lock().run_sync_callbacks();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Compile-time assertion: `TxgManager` must be `Send + Sync` so it can
    // be shared across threads via `Arc<Mutex<TxgManager>>` (the `Spa` layer)
    // without a data race on `current_txg` (which is now `AtomicU64`).
    fn assert_send_sync<T: Send + Sync>() {}
    const _: fn() = assert_send_sync::<TxgManager>;
    const _: fn() = assert_send_sync::<TransactionGroup>;

    #[test]
    fn txg_state_transitions() {
        let mut txg = TransactionGroup::new(1);
        assert_eq!(txg.state, TxgState::Open);
        txg.open_sync();
        assert_eq!(txg.state, TxgState::Sync);
        txg.close_sync();
        assert_eq!(txg.state, TxgState::Closed);
    }

    #[test]
    fn txg_manager_open() {
        let mut tm = TxgManager::new("testpool");
        let txg1 = tm.open();
        assert_eq!(txg1.lock().number, 1);
        let txg2 = tm.open();
        assert_eq!(txg2.lock().number, 2);
    }

    #[test]
    fn txg_manager_seeded_open() {
        // A pool imported at ub_txg 20 must continue at txg 21, not 1 —
        // matching C `spa_ld_select_uberblock_done`'s `spa_first_txg =
        // spa_last_synced_txg + 1`.
        let mut tm = TxgManager::new_with_txg("importpool", 20);
        assert_eq!(tm.current_txg(), 20);
        let txg1 = tm.open();
        assert_eq!(txg1.lock().number, 21);
        let txg2 = tm.open();
        assert_eq!(txg2.lock().number, 22);
    }

    #[test]
    fn ensure_open_txg_is_idempotent_and_advances_after_retire() {
        // A fresh txg: `ensure_open_txg` opens it, and is idempotent while it
        // is still open (no double-advance).
        let mut tm = TxgManager::new_with_txg("syncpool", 20);
        assert_eq!(tm.current_txg(), 20);
        assert_eq!(tm.ensure_open_txg(), 21, "opens the import's fresh txg");
        assert_eq!(tm.ensure_open_txg(), 21, "idempotent while the txg is open");

        // A completed sync retires the txg (C `txg_sync_done`); the next
        // ensure must open a fresh txg, never re-stamp the retired one (which
        // would clobber the same uberblock ring slot).
        tm.begin_sync().unwrap();
        tm.complete_sync();
        assert_eq!(
            tm.ensure_open_txg(),
            22,
            "a retired txg is never re-stamped"
        );
    }

    static CB_RAN: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

    fn mark_synced() {
        CB_RAN.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
    }

    #[test]
    fn sync_callbacks_run_in_sync_phase() {
        let mut tm = TxgManager::new("cbpool");
        tm.open();
        // Registered while open; must not run until the txg is syncing.
        tm.add_sync_callback(mark_synced);
        assert_eq!(CB_RAN.load(core::sync::atomic::Ordering::SeqCst), 0);
        let syncing = tm.begin_sync().unwrap();
        assert_eq!(syncing.lock().number, 1);
        tm.run_sync_callbacks();
        assert_eq!(CB_RAN.load(core::sync::atomic::Ordering::SeqCst), 1);
        tm.complete_sync();
    }

    #[test]
    fn pool_name_is_exposed() {
        let tm = TxgManager::new("diagnostic-pool");
        assert_eq!(tm.pool_name(), "diagnostic-pool");
    }
}

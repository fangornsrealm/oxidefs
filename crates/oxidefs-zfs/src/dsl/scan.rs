//! # Layer 7 — DSL scan engine core (C `dsl_scan.c`)
//!
//! A scrub / resilver scan walks every block of the pool and either
//! re-examines it (scrub) or copies it over from a healthy leg (resilver).
//! This module is the **K7-2 core**: the scan's on-disk record, its state
//! machine, and its statistics surface.
//!
//! ## What is in scope (K7-2)
//!
//! - [`DslScanPhys`] — the byte-for-byte mirror of C's `dsl_scan_phys_t`
//!   (`include/sys/dsl_scan.h`, `SCAN_PHYS_NUMINTS` = 24 u64 = 192 bytes).
//!   All members are u64, as the C header requires for byteswap purposes.
//! - [`DslScanState`] — C's `dsl_scan_state_t` (`DSS_NONE` …
//!   `DSS_ERRORSCRUBBING`), values ABI-stable.
//! - [`DslScan`] — the in-memory scan machine: the state transitions
//!   (`new` / [`DslScan::finish`] / [`DslScan::cancel`]), the per-txg window
//!   advance ([`DslScan::setup_sync`], C `dsl_scan_setup_sync` /
//!   `dsl_scan_sync`), the visit accounting ([`DslScan::visit`], C
//!   `dsl_scan_visitbp`: a hole counts toward `scn_skipped`, everything else
//!   toward `scn_examined`), the repair seams ([`DslScan::record_processed`]
//!   / [`DslScan::record_error`] — folded by K7-3), and the C-ABI status
//!   sink ([`DslScan::status`] → [`ZpoolScrubStat`]).
//!
//! The machine is **pure and `no_std`**: clocks (start/end times) are
//! supplied by the caller, and no I/O is issued here.
//!
//! ## Deferred
//!
//! - Per-leg scan I/O — read-from-good-leg + rewrite (K7-3), which plugs
//!   into the `record_processed` / `record_error` seams.
//! - Persistence of an in-flight scan across a crash (K7-D6): `scn_queue_obj`
//!   stays 0 and the machine lives in memory; `to_phys` / `from_phys` are
//!   the seam for the MOS ZAP object.
//! - DDT scrub (the `scn_ddt_bookmark` / `scn_ddt_class_max` fields are
//!   carried through losslessly, untouched by the MVP paths).

use oxidefs_core::cabi::ZpoolScrubStat;
use oxidefs_core::{Error, OxideResult, Zbookmark};

// ─────────────────────────────────────────────────────────────────────
// pool_scan_func_t (C `include/sys/fs/zfs.h`)
// ─────────────────────────────────────────────────────────────────────

/// `POOL_SCAN_NONE` — no scan (sentinel for "not a valid func").
pub const POOL_SCAN_NONE: u64 = 0;
/// `POOL_SCAN_SCRUB` — a scrub.
pub const POOL_SCAN_SCRUB: u64 = 1;
/// `POOL_SCAN_RESILVER` — a resilver.
pub const POOL_SCAN_RESILVER: u64 = 2;
/// `POOL_SCAN_ERRORSCRUB` — an error scrub.
pub const POOL_SCAN_ERRORSCRUB: u64 = 3;
/// `POOL_SCAN_FUNCS` — count of scan funcs (exclusive upper bound).
pub const POOL_SCAN_FUNCS: u64 = 4;

// ─────────────────────────────────────────────────────────────────────
// dsl_scan_flags_t (C `include/sys/dsl_scan.h`)
// ─────────────────────────────────────────────────────────────────────

/// `DSF_VISIT_DS_AGAIN` — the dataset must be revisited (persisted flag).
pub const DSF_VISIT_DS_AGAIN: u64 = 1;
/// `DSF_SCRUB_PAUSED` — the scan is paused (in-memory only).
pub const DSF_SCRUB_PAUSED: u64 = 2;
/// `DSL_SCAN_FLAGS_MASK` — the flags that are written to `scn_phys` (C
/// keeps `DSF_SCRUB_PAUSED` out of the on-disk record).
pub const DSL_SCAN_FLAGS_MASK: u64 = DSF_VISIT_DS_AGAIN;

// ─────────────────────────────────────────────────────────────────────
// dsl_scan_state_t (C `include/sys/fs/zfs.h:1228`)
// ─────────────────────────────────────────────────────────────────────

/// Scan state, matching OpenZFS `dsl_scan_state_t`
/// (`include/sys/fs/zfs.h`). Values are ABI-stable: they must match the
/// numeric values of the C enum exactly.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u64)]
pub enum DslScanState {
    /// `DSS_NONE` — no scan (or a scan that was set up but never started).
    #[default]
    None = 0,
    /// `DSS_SCANNING` — a scan is in progress.
    Scanning = 1,
    /// `DSS_FINISHED` — the scan completed (C `dsl_scan_finish`).
    Finished = 2,
    /// `DSS_CANCELED` — the scan was canceled (C `dsl_scan_cancel`).
    Canceled = 3,
    /// `DSS_ERRORSCRUBBING` — an error scrub is in progress.
    ErrorScrubbing = 4,
}

impl DslScanState {
    /// The C `dsl_scan_state_t` value.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self as u64
    }

    /// Map a C `dsl_scan_state_t` value to the enum, if valid.
    #[must_use]
    pub const fn from_u64(val: u64) -> Option<Self> {
        match val {
            0 => Some(DslScanState::None),
            1 => Some(DslScanState::Scanning),
            2 => Some(DslScanState::Finished),
            3 => Some(DslScanState::Canceled),
            4 => Some(DslScanState::ErrorScrubbing),
            _ => None,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// On-disk records (byte-for-byte, C `include/sys/dsl_scan.h`)
// ─────────────────────────────────────────────────────────────────────

/// DDT scrub progress bookmark (C `ddt_bookmark_t`,
/// `include/sys/ddt.h`): 4 u64 = 32 bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct DdtBookmark {
    /// `ddb_class` — the DDT class the cursor points at.
    pub ddb_class: u64,
    /// `ddb_type` — the DDT type within the class.
    pub ddb_type: u64,
    /// `ddb_checksum` — the DDT checksum within the type.
    pub ddb_checksum: u64,
    /// `ddb_cursor` — the cursor within the class/type/checksum.
    pub ddb_cursor: u64,
}

impl DdtBookmark {
    /// An all-zero bookmark (no DDT scrub in progress).
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            ddb_class: 0,
            ddb_type: 0,
            ddb_checksum: 0,
            ddb_cursor: 0,
        }
    }
}

/// On-disk block address (C `zbookmark_phys_t`, `include/sys/zio.h`):
/// `zb_objset` / `zb_object` / `zb_level` / `zb_blkid` — 4 × 8 = 32 bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct ZbookmarkPhys {
    /// `zb_objset` — the object set (dataset).
    pub zb_objset: u64,
    /// `zb_object` — the object within the set.
    pub zb_object: u64,
    /// `zb_level` — the indirection level (0 = leaf).
    pub zb_level: u64,
    /// `zb_blkid` — the block id within the object.
    pub zb_blkid: u64,
}

impl ZbookmarkPhys {
    /// An all-zero bookmark (an uninitialized cursor).
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            zb_objset: 0,
            zb_object: 0,
            zb_level: 0,
            zb_blkid: 0,
        }
    }
}

/// The number of u64s in a [`DslScanPhys`] (C `SCAN_PHYS_NUMINTS`).
pub const SCAN_PHYS_NUMINTS: usize = 24;

/// Scan state on disk, mirroring C `dsl_scan_phys_t`
/// (`include/sys/dsl_scan.h`) byte-for-byte: 24 u64 = 192 bytes. All
/// members are u64, as the C header requires for byteswap purposes.
///
/// This is the durable record the scan is (re)started from across a crash
/// (K7-D6, not yet written — the MVP keeps the scan in memory); the layout
/// is the seam for that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct DslScanPhys {
    /// `scn_func` — the `pool_scan_func_t` (see `POOL_SCAN_*`).
    pub scn_func: u64,
    /// `scn_state` — the `dsl_scan_state_t` (see [`DslScanState`]).
    pub scn_state: u64,
    /// `scn_queue_obj` — the scan queue ZAP object (0 in the MVP: no
    /// persistence yet).
    pub scn_queue_obj: u64,
    /// `scn_min_txg` — the first TXG the scan covers.
    pub scn_min_txg: u64,
    /// `scn_max_txg` — the last TXG the scan covers.
    pub scn_max_txg: u64,
    /// `scn_cur_min_txg` — the first TXG not yet scanned.
    pub scn_cur_min_txg: u64,
    /// `scn_cur_max_txg` — the last TXG scanned (or being scanned).
    pub scn_cur_max_txg: u64,
    /// `scn_start_time` — scan start (unix time, caller-supplied).
    pub scn_start_time: u64,
    /// `scn_end_time` — scan end (unix time, caller-supplied).
    pub scn_end_time: u64,
    /// `scn_to_examine` — total bytes to be scanned.
    pub scn_to_examine: u64,
    /// `scn_examined` — bytes scanned so far.
    pub scn_examined: u64,
    /// `scn_skipped` — bytes skipped by the scanner (holes).
    pub scn_skipped: u64,
    /// `scn_processed` — bytes rewritten by the scanner (repair).
    pub scn_processed: u64,
    /// `scn_errors` — scan I/O error count.
    pub scn_errors: u64,
    /// `scn_ddt_class_max` — the max DDT class the DDT scrub covers.
    pub scn_ddt_class_max: u64,
    /// `scn_ddt_bookmark` — the DDT scrub cursor (C `ddt_bookmark_t`).
    pub scn_ddt_bookmark: DdtBookmark,
    /// `scn_bookmark` — the scan cursor (C `zbookmark_phys_t`).
    pub scn_bookmark: ZbookmarkPhys,
    /// `scn_flags` — the `dsl_scan_flags_t` (C `DSF_*`); only
    /// `DSL_SCAN_FLAGS_MASK` is persisted.
    pub scn_flags: u64,
}

impl DslScanPhys {
    /// An all-zero scan record.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            scn_func: 0,
            scn_state: 0,
            scn_queue_obj: 0,
            scn_min_txg: 0,
            scn_max_txg: 0,
            scn_cur_min_txg: 0,
            scn_cur_max_txg: 0,
            scn_start_time: 0,
            scn_end_time: 0,
            scn_to_examine: 0,
            scn_examined: 0,
            scn_skipped: 0,
            scn_processed: 0,
            scn_errors: 0,
            scn_ddt_class_max: 0,
            scn_ddt_bookmark: DdtBookmark::zeroed(),
            scn_bookmark: ZbookmarkPhys::zeroed(),
            scn_flags: 0,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// The in-memory scan machine (C `dsl_scan_t`, MVP subset)
// ─────────────────────────────────────────────────────────────────────

/// A pool's scan in progress (or finished / canceled) — C `dsl_scan_t`.
///
/// The K7-2 core is the state + stats machine: who is scanning which TXG
/// window, how many bytes have been examined / skipped / rewritten / errored,
/// and the C-ABI status surface. It is pure and `no_std` — the caller
/// supplies the clock and the I/O (K7-3 folds its results through
/// [`DslScan::record_processed`] / [`DslScan::record_error`]).
#[derive(Clone, Debug)]
pub struct DslScan {
    /// The `pool_scan_func_t` (`POOL_SCAN_SCRUB` / `_RESILVER` / `_ERRORSCRUB`).
    func: u64,
    /// The current state (C `scn_phys.scn_state`).
    state: DslScanState,
    /// The first TXG the scan covers (C `scn_min_txg`).
    min_txg: u64,
    /// The last TXG the scan covers (C `scn_max_txg`).
    max_txg: u64,
    /// The first TXG not yet scanned (C `scn_cur_min_txg`).
    cur_min_txg: u64,
    /// The last TXG scanned (C `scn_cur_max_txg`).
    cur_max_txg: u64,
    /// Scan start time, unix time (caller-supplied; C `scn_start_time`).
    start_time: u64,
    /// Scan end time, unix time (caller-supplied; C `scn_end_time`).
    end_time: u64,
    /// The scan cursor — the last block visited (C `scn_bookmark`).
    bm: Zbookmark,
    /// Total bytes to be scanned (C `scn_to_examine`).
    to_examine: u64,
    /// Bytes scanned so far (C `scn_examined`).
    examined: u64,
    /// Bytes skipped (holes; C `scn_skipped`).
    skipped: u64,
    /// Bytes rewritten by the scanner (C `scn_processed`; K7-3 seam).
    processed: u64,
    /// Scan I/O error count (C `scn_errors`; K7-3 seam).
    errors: u64,
    /// The max DDT class the DDT scrub covers (C `scn_ddt_class_max`).
    ddt_class_max: u64,
    /// The DDT scrub cursor (C `scn_ddt_bookmark`).
    ddt_bookmark: DdtBookmark,
    /// The `dsl_scan_flags_t` (C `scn_flags`).
    flags: u64,
    /// Pause time of the scrub pass, unix time (C
    /// `spa->spa_scan_pass_scrub_pause`); `0` when not paused. In-memory only
    /// — not a member of `scn_phys`; the CLI detects a pause via
    /// `pss_pass_scrub_pause != 0` (C `libzfs_pool.c`).
    pass_scrub_pause: u64,
    /// Accumulated paused time of the scrub pass (C
    /// `spa->spa_scan_pass_scrub_spent_paused`). In-memory only.
    pass_scrub_spent_paused: u64,
}

impl DslScan {
    /// Begin a scan of `func` (`POOL_SCAN_SCRUB` / `_RESILVER` /
    /// `_ERRORSCRUB`; the caller must not pass `POOL_SCAN_NONE`) starting at
    /// `txg_start`, covering the TXG window `[txg_start, txg_start]` — the
    /// window widens as [`DslScan::setup_sync`] advances it (C
    /// `dsl_scan_setup_sync` sets `scn_min_txg = txgstart` and the first
    /// sync sets `scn_max_txg = tx->tx_txg`).
    ///
    /// The scan starts in the [`DslScanState::Scanning`] state with an all
    /// zero cursor and counters; the start time is set via
    /// [`DslScan::set_start_time`] (the machine is clock-free).
    #[must_use]
    pub fn new(func: u64, txg_start: u64) -> Self {
        Self {
            func,
            state: DslScanState::Scanning,
            min_txg: txg_start,
            max_txg: txg_start,
            cur_min_txg: txg_start,
            cur_max_txg: txg_start,
            start_time: 0,
            end_time: 0,
            bm: Zbookmark::ZERO,
            to_examine: 0,
            examined: 0,
            skipped: 0,
            processed: 0,
            errors: 0,
            ddt_class_max: 0,
            ddt_bookmark: DdtBookmark::zeroed(),
            flags: 0,
            pass_scrub_pause: 0,
            pass_scrub_spent_paused: 0,
        }
    }

    /// The scan function (`pool_scan_func_t`).
    #[must_use]
    pub const fn func(&self) -> u64 {
        self.func
    }

    /// The current state (C `scn_state`).
    #[must_use]
    pub const fn state(&self) -> DslScanState {
        self.state
    }

    /// Whether the scan is in a terminal state ([`DslScanState::Finished`]
    /// or [`DslScanState::Canceled`]).
    #[must_use]
    pub const fn is_done(&self) -> bool {
        matches!(self.state, DslScanState::Finished | DslScanState::Canceled)
    }

    // -- TXG window ------------------------------------------------------

    /// The first TXG the scan covers (C `scn_min_txg`).
    #[must_use]
    pub const fn min_txg(&self) -> u64 {
        self.min_txg
    }

    /// The last TXG the scan covers (C `scn_max_txg`).
    #[must_use]
    pub const fn max_txg(&self) -> u64 {
        self.max_txg
    }

    /// The first TXG not yet scanned (C `scn_cur_min_txg`).
    #[must_use]
    pub const fn cur_min_txg(&self) -> u64 {
        self.cur_min_txg
    }

    /// The last TXG scanned (C `scn_cur_max_txg`).
    #[must_use]
    pub const fn cur_max_txg(&self) -> u64 {
        self.cur_max_txg
    }

    /// The late-sync hook of a transaction at `txg` (C
    /// `dsl_scan_setup_sync`): widen the covered TXG window and mark it as
    /// being scanned. A no-op once the scan has reached a terminal state.
    pub fn setup_sync(&mut self, txg: u64) {
        if self.is_done() {
            return;
        }
        if txg > self.max_txg {
            self.max_txg = txg;
        }
        if txg > self.cur_max_txg {
            self.cur_max_txg = txg;
        }
    }

    /// Advance the "first TXG not yet scanned" pointer (C
    /// `dsl_scan_sync` advances `scn_cur_min_txg` as each TXG slice is
    /// folded). No-op once done.
    pub fn advance_cur_min_txg(&mut self, txg: u64) {
        if self.is_done() {
            return;
        }
        if txg > self.cur_min_txg {
            self.cur_min_txg = txg;
        }
    }

    // -- Time ------------------------------------------------------------

    /// The scan start time (unix time, 0 = never set).
    #[must_use]
    pub const fn start_time(&self) -> u64 {
        self.start_time
    }

    /// The scan end time (unix time, 0 = not ended).
    #[must_use]
    pub const fn end_time(&self) -> u64 {
        self.end_time
    }

    /// Record the scan start time (the caller supplies the clock).
    pub fn set_start_time(&mut self, unix_time: u64) {
        self.start_time = unix_time;
    }

    /// Record the scan end time (the caller supplies the clock).
    pub fn set_end_time(&mut self, unix_time: u64) {
        self.end_time = unix_time;
    }

    // -- Cursor ----------------------------------------------------------

    /// The scan cursor: the last block visited (C `scn_bookmark`).
    #[must_use]
    pub const fn bookmark(&self) -> Zbookmark {
        self.bm
    }

    // -- Byte accounting (C `dsl_scan_visitbp`) --------------------------

    /// The total bytes to be scanned (C `scn_to_examine`).
    #[must_use]
    pub const fn to_examine(&self) -> u64 {
        self.to_examine
    }

    /// Set the total bytes to be scanned (C `scn_to_examine`).
    pub fn set_to_examine(&mut self, bytes: u64) {
        self.to_examine = bytes;
    }

    /// Bytes scanned so far (C `scn_examined`).
    #[must_use]
    pub const fn examined(&self) -> u64 {
        self.examined
    }

    /// Bytes skipped by the scanner (C `scn_skipped`).
    #[must_use]
    pub const fn skipped(&self) -> u64 {
        self.skipped
    }

    /// Record a visited block at `bm` of `size` bytes (C
    /// `dsl_scan_visitbp`): a hole counts toward `scn_skipped`, everything
    /// else toward `scn_examined`. The cursor advances to `bm`.
    pub fn visit(&mut self, bm: Zbookmark, size: u64, hole: bool) {
        self.bm = bm;
        if hole {
            self.skipped = self.skipped.saturating_add(size);
        } else {
            self.examined = self.examined.saturating_add(size);
        }
    }

    // -- Repair seams (K7-3) ---------------------------------------------

    /// Bytes rewritten by the scanner (C `scn_processed`).
    #[must_use]
    pub const fn processed(&self) -> u64 {
        self.processed
    }

    /// Record `bytes` of repaired (rewritten-from-good-leg) data — the fold
    /// point for K7-3's repair I/O.
    pub fn record_processed(&mut self, bytes: u64) {
        self.processed = self.processed.saturating_add(bytes);
    }

    /// The scan I/O error count (C `scn_errors`).
    #[must_use]
    pub const fn errors(&self) -> u64 {
        self.errors
    }

    /// Record a scan I/O error — the fold point for K7-3's unrepairable
    /// blocks.
    pub fn record_error(&mut self) {
        self.errors = self.errors.saturating_add(1);
    }

    // -- DDT scrub (carried through losslessly, unused by the MVP) -------

    /// The max DDT class the DDT scrub covers (C `scn_ddt_class_max`).
    #[must_use]
    pub const fn ddt_class_max(&self) -> u64 {
        self.ddt_class_max
    }

    /// Set the max DDT class the DDT scrub covers (C
    /// `scn_ddt_class_max` = `zfs_scrub_ddt_class_max` on setup).
    pub fn set_ddt_class_max(&mut self, class: u64) {
        self.ddt_class_max = class;
    }

    /// The DDT scrub cursor (C `scn_ddt_bookmark`).
    #[must_use]
    pub const fn ddt_bookmark(&self) -> DdtBookmark {
        self.ddt_bookmark
    }

    /// Set the DDT scrub cursor (C `scn_ddt_bookmark`).
    pub fn set_ddt_bookmark(&mut self, bm: DdtBookmark) {
        self.ddt_bookmark = bm;
    }

    // -- Flags (C `dsl_scan_flags_t`) -------------------------------------

    /// The current `dsl_scan_flags_t` (C `scn_flags`).
    #[must_use]
    pub const fn flags(&self) -> u64 {
        self.flags
    }

    /// Set a flag (C `dsl_scan_set_flags` / `dsl_scan_set_flag`).
    pub fn set_flag(&mut self, flag: u64) {
        self.flags |= flag;
    }

    /// Clear a flag (C `dsl_scan_clear_flag`).
    pub fn clear_flag(&mut self, flag: u64) {
        self.flags &= !flag;
    }

    /// Whether a flag is set.
    #[must_use]
    pub const fn flag_is_set(&self, flag: u64) -> bool {
        self.flags & flag != 0
    }

    // -- Scrub pause / resume (C `dsl_scrub_set_pause_resume`) ------------

    /// Whether a normal scrub (not a resilver or error scrub) is actively
    /// running — C `dsl_scan_scrubbing` (`scn_state == DSS_SCANNING &&
    /// scn_func == POOL_SCAN_SCRUB`).
    #[must_use]
    pub fn scrubbing(&self) -> bool {
        self.state == DslScanState::Scanning && self.func == POOL_SCAN_SCRUB
    }

    /// Whether the active scrub is paused — C `dsl_scan_is_paused_scrub`
    /// (scrubbing && `DSF_SCRUB_PAUSED`). The flag is in-memory only: it is
    /// never written to `scn_phys` (`DSL_SCAN_FLAGS_MASK` excludes it).
    #[must_use]
    pub fn is_paused_scrub(&self) -> bool {
        self.scrubbing() && self.flag_is_set(DSF_SCRUB_PAUSED)
    }

    /// Pause the active scrub (C `dsl_scrub_pause_resume_check` + `_sync`,
    /// `POOL_SCRUB_PAUSE`): raise `DSF_SCRUB_PAUSED` and stamp the pause time
    /// (C `spa->spa_scan_pass_scrub_pause`). `unix_time` is the caller's
    /// clock — the machine is clock-free (`no_std`).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — no scrub is in progress (C `ENOENT`);
    /// - [`Error::TemporarilyUnavailable`] — the scrub is already paused
    ///   (C `EBUSY`).
    pub fn pause(&mut self, unix_time: u64) -> OxideResult<()> {
        if !self.scrubbing() {
            return Err(Error::NotFound);
        }
        if self.flag_is_set(DSF_SCRUB_PAUSED) {
            return Err(Error::TemporarilyUnavailable);
        }
        self.set_flag(DSF_SCRUB_PAUSED);
        self.pass_scrub_pause = unix_time;
        Ok(())
    }

    /// Resume a paused scrub (C `dsl_scrub_pause_resume_sync`,
    /// `POOL_SCRUB_NORMAL`): fold the paused interval into the spent time
    /// (C `spa->spa_scan_pass_scrub_spent_paused`), clear the pause time and
    /// `DSF_SCRUB_PAUSED`. A silent no-op when nothing is paused — C's resume
    /// path never errors in that case. `unix_time` is the caller's clock.
    pub fn resume(&mut self, unix_time: u64) {
        if self.pass_scrub_pause != 0 {
            self.pass_scrub_spent_paused = self
                .pass_scrub_spent_paused
                .saturating_add(unix_time.saturating_sub(self.pass_scrub_pause));
            self.pass_scrub_pause = 0;
        }
        self.clear_flag(DSF_SCRUB_PAUSED);
    }

    /// The pause time of the scrub pass (C `pss_pass_scrub_pause`); `0` when
    /// not paused.
    #[must_use]
    pub const fn pass_scrub_pause(&self) -> u64 {
        self.pass_scrub_pause
    }

    /// The accumulated paused time of the scrub pass (C
    /// `pss_pass_scrub_spent_paused`).
    #[must_use]
    pub const fn pass_scrub_spent_paused(&self) -> u64 {
        self.pass_scrub_spent_paused
    }

    // -- State transitions -------------------------------------------------

    /// Complete the scan: [`DslScanState::Scanning`] /
    /// [`DslScanState::ErrorScrubbing`] → [`DslScanState::Finished`] (C
    /// `dsl_scan_finish` → `DSS_FINISHED`). A no-op once the scan is in a
    /// terminal state; the caller sets the end time via
    /// [`DslScan::set_end_time`].
    pub fn finish(&mut self) {
        if !self.is_done() {
            self.state = DslScanState::Finished;
        }
    }

    /// Cancel the scan: [`DslScanState::Scanning`] /
    /// [`DslScanState::ErrorScrubbing`] → [`DslScanState::Canceled`] (C
    /// `dsl_scan_cancel` → `DSS_CANCELED`). A no-op once the scan is in a
    /// terminal state.
    pub fn cancel(&mut self) {
        if !self.is_done() {
            self.state = DslScanState::Canceled;
        }
    }

    // -- Progress ----------------------------------------------------------

    /// The percent of the scan complete: `min(100, (examined + skipped) *
    /// 100 / to_examine)` — 0 when there is nothing to examine (C
    /// `dsl_scan_percent_complete`).
    #[must_use]
    pub fn pct(&self) -> u64 {
        if self.to_examine == 0 {
            return 0;
        }
        core::cmp::min(100, (self.examined + self.skipped) * 100 / self.to_examine)
    }

    // -- C-ABI status surface (K7-8 sink) ---------------------------------

    /// The C-ABI scrub / resilver statistics (C `zpool_scrub_stat_t`):
    ///
    /// | field | value |
    /// |---|---|
    /// | `zs_state` | `0` idle (terminal / none); `4` resilver (scanning, func = `POOL_SCAN_RESILVER`); `3` scrub (scanning, func = `POOL_SCAN_SCRUB` / `_ERRORSCRUB`, or error-scrubbing); `1` in-progress (any other scanning func) |
    /// | `zs_txgs` | `max_txg - min_txg + 1` |
    /// | `zs_bytes_to_scan` / `_scanned` / `_skipped` / `_processed` | `to_examine` / `examined` / `skipped` / `processed` |
    /// | `zs_bytes_examined` | `examined + skipped` |
    /// | `zs_errors` | the error count (K7-3 folds a repaired or unrecoverable block in here; C tracks a single `scn_errors`) |
    /// | `zs_checksum_errors` / `_correctable_errors` | 0 (C's scan state carries no per-category counter) |
    /// | `zs_start_time` / `_end_time` | the recorded times |
    /// | `zs_pct` | [`DslScan::pct`] |
    #[must_use]
    pub fn status(&self) -> ZpoolScrubStat {
        let mut s = ZpoolScrubStat::zeroed();
        s.zs_state = match self.state {
            DslScanState::None => 0,
            DslScanState::Scanning => match self.func {
                POOL_SCAN_RESILVER => 4,
                POOL_SCAN_SCRUB | POOL_SCAN_ERRORSCRUB => 3,
                _ => 1,
            },
            DslScanState::Finished | DslScanState::Canceled => 0,
            DslScanState::ErrorScrubbing => 3,
        };
        s.zs_txgs = self.max_txg.saturating_sub(self.min_txg) + 1;
        s.zs_bytes_to_scan = self.to_examine;
        s.zs_bytes_scanned = self.examined;
        s.zs_bytes_skipped = self.skipped;
        s.zs_bytes_processed = self.processed;
        s.zs_bytes_examined = self.examined.saturating_add(self.skipped);
        s.zs_errors = self.errors;
        s.zs_start_time = self.start_time;
        s.zs_end_time = self.end_time;
        s.zs_pct = self.pct() as u32;
        s
    }

    /// The `zpool status` scan-stat array (C `pool_scan_stat_t`, populated by
    /// `spa_scan_get_stats`, exposed as the `ZPOOL_CONFIG_SCAN_STATS` uint64
    /// array), in C field order — the first 15 fields (`pss_func` …
    /// `pss_issued`), which is the full range the renderer reads:
    ///
    /// `pss_func`, `pss_state`, `pss_start_time`, `pss_end_time`,
    /// `pss_to_examine`, `pss_examined`, `pss_skipped`, `pss_processed`,
    /// `pss_errors`, `pss_pass_exam`, `pss_pass_start`,
    /// `pss_pass_scrub_pause`, `pss_pass_scrub_spent_paused`,
    /// `pss_pass_issued`, `pss_issued`.
    ///
    /// The MVP tracks only the on-disk fields (C `scn_phys`): there is a
    /// single pass and no separate issued/repair counter, so the pass fields
    /// are filled from the same counters — `pss_issued`/`pss_pass_exam`/
    /// `pss_pass_issued` reflect `examined` (every examined byte had its read
    /// I/O issued), and `pss_pass_start` is the scan start time. This is the
    /// surface the `zpool status` renderer diffs against C.
    #[must_use]
    pub fn pool_scan_stat(&self) -> [u64; 15] {
        [
            self.func,                    // pss_func
            self.state.as_u64(),          // pss_state
            self.start_time,              // pss_start_time
            self.end_time,                // pss_end_time
            self.to_examine,              // pss_to_examine
            self.examined,                // pss_examined
            self.skipped,                 // pss_skipped
            self.processed,               // pss_processed
            self.errors,                  // pss_errors
            self.examined,                // pss_pass_exam
            self.start_time,              // pss_pass_start
            self.pass_scrub_pause,        // pss_pass_scrub_pause
            self.pass_scrub_spent_paused, // pss_pass_scrub_spent_paused
            self.examined,                // pss_pass_issued
            self.examined,                // pss_issued
        ]
    }

    // -- Persistence seam (K7-D6) -----------------------------------------

    /// Serialize into the on-disk record (C `scn_phys`). `scn_queue_obj` is
    /// 0 (the MVP does not persist an in-flight scan) and `scn_flags` is
    /// masked to `DSL_SCAN_FLAGS_MASK`, as in C.
    #[must_use]
    pub fn to_phys(&self) -> DslScanPhys {
        let (objset, object, level, blkid) = self.bm.to_parts();
        DslScanPhys {
            scn_func: self.func,
            scn_state: self.state.as_u64(),
            scn_queue_obj: 0,
            scn_min_txg: self.min_txg,
            scn_max_txg: self.max_txg,
            scn_cur_min_txg: self.cur_min_txg,
            scn_cur_max_txg: self.cur_max_txg,
            scn_start_time: self.start_time,
            scn_end_time: self.end_time,
            scn_to_examine: self.to_examine,
            scn_examined: self.examined,
            scn_skipped: self.skipped,
            scn_processed: self.processed,
            scn_errors: self.errors,
            scn_ddt_class_max: self.ddt_class_max,
            scn_ddt_bookmark: self.ddt_bookmark,
            scn_bookmark: ZbookmarkPhys {
                zb_objset: objset,
                zb_object: object,
                zb_level: level,
                zb_blkid: blkid,
            },
            scn_flags: self.flags & DSL_SCAN_FLAGS_MASK,
        }
    }

    /// Rebuild the in-memory machine from an on-disk record (C
    /// `dsl_scan_init` / `dsl_scan_resume`). An unknown `scn_state` degrades
    /// to [`DslScanState::None`]; `scn_flags` is masked to
    /// `DSL_SCAN_FLAGS_MASK`.
    #[must_use]
    pub fn from_phys(phys: &DslScanPhys) -> Self {
        let (objset, object, level, blkid) = (
            phys.scn_bookmark.zb_objset,
            phys.scn_bookmark.zb_object,
            phys.scn_bookmark.zb_level,
            phys.scn_bookmark.zb_blkid,
        );
        Self {
            func: phys.scn_func,
            state: DslScanState::from_u64(phys.scn_state).unwrap_or(DslScanState::None),
            min_txg: phys.scn_min_txg,
            max_txg: phys.scn_max_txg,
            cur_min_txg: phys.scn_cur_min_txg,
            cur_max_txg: phys.scn_cur_max_txg,
            start_time: phys.scn_start_time,
            end_time: phys.scn_end_time,
            bm: Zbookmark::from_parts(objset, object, level, blkid),
            to_examine: phys.scn_to_examine,
            examined: phys.scn_examined,
            skipped: phys.scn_skipped,
            processed: phys.scn_processed,
            errors: phys.scn_errors,
            ddt_class_max: phys.scn_ddt_class_max,
            ddt_bookmark: phys.scn_ddt_bookmark,
            flags: phys.scn_flags & DSL_SCAN_FLAGS_MASK,
            // Pause / spent-paused are `spa`-level in C (not `scn_phys`); a
            // rebuild from disk loses both, exactly as C loses the
            // (unpersisted) `DSF_SCRUB_PAUSED` flag.
            pass_scrub_pause: 0,
            pass_scrub_spent_paused: 0,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::vdev::Dtl;

    #[test]
    fn phys_layout_matches_c() {
        // dsl_scan_phys_t: SCAN_PHYS_NUMINTS = 24 u64 = 192 bytes.
        assert_eq!(core::mem::size_of::<DslScanPhys>(), 192);
        assert_eq!(core::mem::align_of::<DslScanPhys>(), 8);
        assert_eq!(
            core::mem::size_of::<DslScanPhys>() / core::mem::size_of::<u64>(),
            SCAN_PHYS_NUMINTS
        );
        // ddt_bookmark_t: 4 u64 = 32 bytes.
        assert_eq!(core::mem::size_of::<DdtBookmark>(), 32);
        assert_eq!(core::mem::align_of::<DdtBookmark>(), 8);
        // zbookmark_phys_t: 4 x 8 = 32 bytes.
        assert_eq!(core::mem::size_of::<ZbookmarkPhys>(), 32);
        assert_eq!(core::mem::align_of::<ZbookmarkPhys>(), 8);
    }

    #[test]
    fn pool_scan_stat_array_matches_c_layout() {
        // The `zpool status` surface (C `pool_scan_stat_t`, the first 15
        // `pss_*` fields) must be in C field order — the renderer reads it by
        // those indices (K7-8).
        let mut s = DslScan::new(POOL_SCAN_SCRUB, 100);
        s.set_start_time(1_000);
        s.set_to_examine(4_096);
        s.visit(Zbookmark::ZERO, 1_024, false); // examined
        s.visit(Zbookmark::ZERO, 512, true); // skipped
        s.record_processed(256); // processed
        s.record_error(); // errors = 1
        s.finish(); // → DSS_FINISHED
        s.set_end_time(1_300);

        let arr = s.pool_scan_stat();
        assert_eq!(arr.len(), 15);
        assert_eq!(arr[0], POOL_SCAN_SCRUB, "pss_func");
        assert_eq!(arr[1], DslScanState::Finished.as_u64(), "pss_state");
        assert_eq!(arr[2], 1_000, "pss_start_time");
        assert_eq!(arr[3], 1_300, "pss_end_time");
        assert_eq!(arr[4], 4_096, "pss_to_examine");
        assert_eq!(arr[5], 1_024, "pss_examined");
        assert_eq!(arr[6], 512, "pss_skipped");
        assert_eq!(arr[7], 256, "pss_processed");
        assert_eq!(arr[8], 1, "pss_errors");
        assert_eq!(arr[9], 1_024, "pss_pass_exam (= examined)");
        assert_eq!(arr[10], 1_000, "pss_pass_start (= start)");
        assert_eq!(arr[11], 0, "pss_pass_scrub_pause");
        assert_eq!(arr[12], 0, "pss_pass_scrub_spent_paused");
        assert_eq!(arr[13], 1_024, "pss_pass_issued (= examined)");
        assert_eq!(arr[14], 1_024, "pss_issued (= examined)");
    }

    #[test]
    fn state_roundtrip_matches_c() {
        let states = [
            (DslScanState::None, 0u64),
            (DslScanState::Scanning, 1),
            (DslScanState::Finished, 2),
            (DslScanState::Canceled, 3),
            (DslScanState::ErrorScrubbing, 4),
        ];
        for (s, v) in states {
            assert_eq!(s.as_u64(), v, "as_u64({s:?})");
            assert_eq!(DslScanState::from_u64(v), Some(s), "from_u64({v})");
        }
        assert_eq!(DslScanState::from_u64(5), None);
        assert_eq!(DslScanState::from_u64(u64::MAX), None);
    }

    #[test]
    fn visit_counts_examined_and_skipped() {
        let mut s = DslScan::new(POOL_SCAN_SCRUB, 100);
        s.set_to_examine(3 * 4096);
        s.visit(Zbookmark::from_parts(1, 2, 0, 0), 4096, false); // examined
        s.visit(Zbookmark::from_parts(1, 2, 0, 1), 4096, true); // skipped (hole)
        s.visit(Zbookmark::from_parts(1, 2, 0, 2), 4096, false); // examined
        assert_eq!(s.examined(), 8192);
        assert_eq!(s.skipped(), 4096);
        assert_eq!(s.bookmark(), Zbookmark::from_parts(1, 2, 0, 2));
    }

    #[test]
    fn to_examine_equals_examined_plus_skipped_when_done() {
        let mut s = DslScan::new(POOL_SCAN_RESILVER, 42);
        let block = 4096u64;
        let n = 5u64;
        s.set_to_examine(n * block);
        for i in 0..n {
            let hole = i == 2;
            s.visit(Zbookmark::from_parts(1, 3, 0, i), block, hole);
        }
        // Invariant: a complete scan has examined + skipped == to_examine.
        assert_eq!(s.examined() + s.skipped(), s.to_examine());
        assert_eq!(s.examined(), (n - 1) * block);
        assert_eq!(s.skipped(), block);
    }

    #[test]
    fn pct_partial_and_full() {
        let mut s = DslScan::new(POOL_SCAN_SCRUB, 1);
        assert_eq!(s.pct(), 0, "nothing to examine => 0");
        s.set_to_examine(1000);
        s.visit(Zbookmark::ZERO, 250, false);
        s.visit(Zbookmark::ZERO, 250, true);
        assert_eq!(s.pct(), 50);
        s.visit(Zbookmark::ZERO, 500, false);
        assert_eq!(s.pct(), 100);
        // Overshoot clamps at 100.
        s.visit(Zbookmark::ZERO, 10_000, false);
        assert_eq!(s.pct(), 100);
    }

    #[test]
    fn clean_pool_scan_has_zero_errors_and_processed() {
        let mut s = DslScan::new(POOL_SCAN_RESILVER, 7);
        s.set_to_examine(4096);
        s.visit(Zbookmark::from_parts(1, 1, 0, 0), 4096, false);
        s.finish();
        assert_eq!(s.state(), DslScanState::Finished);
        assert_eq!(s.errors(), 0);
        assert_eq!(s.processed(), 0);
        assert!(s.is_done());
    }

    #[test]
    fn status_maps_resilver_and_scrub_states() {
        // Resilver, scanning => zs_state 4.
        let mut r = DslScan::new(POOL_SCAN_RESILVER, 42);
        r.set_to_examine(100);
        r.set_start_time(1_000);
        let st = r.status();
        assert_eq!(st.zs_state, 4);
        assert_eq!(st.zs_txgs, 1);
        assert_eq!(st.zs_bytes_to_scan, 100);
        assert_eq!(st.zs_start_time, 1_000);
        assert_eq!(st.zs_end_time, 0);

        // Scrub, scanning => zs_state 3; error scrub => 3.
        let sc = DslScan::new(POOL_SCAN_SCRUB, 42);
        assert_eq!(sc.status().zs_state, 3);
        let ec = DslScan::new(POOL_SCAN_ERRORSCRUB, 42);
        assert_eq!(ec.status().zs_state, 3);

        // Terminal states => idle (0).
        r.finish();
        assert_eq!(r.status().zs_state, 0);
        let mut c = DslScan::new(POOL_SCAN_SCRUB, 42);
        c.cancel();
        assert_eq!(c.status().zs_state, 0);
    }

    #[test]
    fn record_processed_and_error_fold() {
        let mut s = DslScan::new(POOL_SCAN_RESILVER, 42);
        s.record_processed(3 * 4096);
        s.record_processed(4096);
        assert_eq!(s.processed(), 4 * 4096);
        s.record_error();
        s.record_error();
        assert_eq!(s.errors(), 2);
        let st = s.status();
        assert_eq!(st.zs_errors, 2);
        assert_eq!(st.zs_bytes_processed, 4 * 4096);
        assert_eq!(st.zs_bytes_to_scan, 0);
    }

    #[test]
    fn dtl_size_feeds_to_examine() {
        // The K7-1 DTL is the "which ranges need resilvering" set; its
        // covered byte count is the scan's to_examine budget.
        let mut dtl = Dtl::new();
        let size = 8 * 1024 * 1024u64;
        dtl.full_range(size);
        assert_eq!(dtl.size_bytes(), size);

        let mut s = DslScan::new(POOL_SCAN_RESILVER, 42);
        s.set_to_examine(dtl.size_bytes());
        assert_eq!(s.to_examine(), size);
        assert_eq!(s.status().zs_bytes_to_scan, size);
    }

    #[test]
    fn setup_sync_widens_txg_window() {
        let mut s = DslScan::new(POOL_SCAN_SCRUB, 100);
        s.setup_sync(103);
        assert_eq!(s.min_txg(), 100);
        assert_eq!(s.max_txg(), 103);
        assert_eq!(s.cur_max_txg(), 103);
        // Backward (or equal) advances do not shrink the window.
        s.setup_sync(101);
        assert_eq!(s.max_txg(), 103);
        assert_eq!(s.status().zs_txgs, 4);

        // Terminal scans stop accepting advances.
        s.finish();
        s.setup_sync(200);
        assert_eq!(s.max_txg(), 103);
    }

    #[test]
    fn flags_and_pause() {
        let mut s = DslScan::new(POOL_SCAN_SCRUB, 1);
        s.set_flag(DSF_VISIT_DS_AGAIN);
        assert!(s.flag_is_set(DSF_VISIT_DS_AGAIN));
        s.clear_flag(DSF_VISIT_DS_AGAIN);
        assert!(!s.flag_is_set(DSF_VISIT_DS_AGAIN));
        s.set_flag(DSF_SCRUB_PAUSED);
        assert!(s.flag_is_set(DSF_SCRUB_PAUSED));
        // Only the persisted bit is written to scn_phys (C DSL_SCAN_FLAGS_MASK).
        let phys = s.to_phys();
        assert_eq!(phys.scn_flags, 0, "DSF_SCRUB_PAUSED must not be persisted");
        s.set_flag(DSF_VISIT_DS_AGAIN);
        assert_eq!(s.to_phys().scn_flags, DSF_VISIT_DS_AGAIN);
    }

    #[test]
    fn scrub_pause_and_resume_c_parity() {
        // C `dsl_scrub_set_pause_resume` on a running scrub: pause stamps the
        // pause time, re-pause is refused (C EBUSY), resume folds the interval
        // into the spent time — all without a new state (pause is not terminal).
        let mut s = DslScan::new(POOL_SCAN_SCRUB, 1);
        s.set_start_time(100);
        s.set_to_examine(4096);
        assert!(s.scrubbing());
        assert!(!s.is_paused_scrub());

        // Pause at t = 200.
        s.pause(200).unwrap();
        assert!(s.flag_is_set(DSF_SCRUB_PAUSED));
        assert!(s.is_paused_scrub());
        assert_eq!(s.pass_scrub_pause(), 200);
        assert_eq!(s.pass_scrub_spent_paused(), 0);
        // The `zpool status` / `zpool scrub` CLI detects the pause via
        // pss_pass_scrub_pause != 0 (C libzfs_pool.c).
        assert_eq!(s.pool_scan_stat()[11], 200);
        // Pause is not a terminal state — the scrub is still scanning.
        assert_eq!(s.state(), DslScanState::Scanning);
        assert!(!s.is_done());

        // Re-pausing is refused (C EBUSY → TemporarilyUnavailable).
        assert_eq!(s.pause(300), Err(Error::TemporarilyUnavailable));

        // Resume at t = 500: fold the 300s pause into the spent time.
        s.resume(500);
        assert!(!s.flag_is_set(DSF_SCRUB_PAUSED));
        assert!(!s.is_paused_scrub());
        assert_eq!(s.pass_scrub_pause(), 0);
        assert_eq!(s.pass_scrub_spent_paused(), 300);
        assert_eq!(s.pool_scan_stat()[11], 0);
        assert_eq!(s.pool_scan_stat()[12], 300);

        // Resuming an un-paused scrub is a silent no-op (C) — no double-count.
        s.resume(600);
        assert_eq!(s.pass_scrub_spent_paused(), 300, "no double-count");
    }

    #[test]
    fn pause_refused_when_not_scrubbing() {
        // C `dsl_scrub_pause_resume_check`: ENOENT when not scrubbing — a
        // resilver is not a scrub, and a finished / canceled scrub is over.
        let mut r = DslScan::new(POOL_SCAN_RESILVER, 1);
        assert!(!r.scrubbing());
        assert_eq!(r.pause(100), Err(Error::NotFound));

        let mut s = DslScan::new(POOL_SCAN_SCRUB, 1);
        s.finish();
        assert!(!s.scrubbing());
        assert_eq!(s.pause(100), Err(Error::NotFound));

        let mut c = DslScan::new(POOL_SCAN_SCRUB, 1);
        c.cancel();
        assert_eq!(c.pause(100), Err(Error::NotFound));
    }

    #[test]
    fn pause_state_is_not_persisted() {
        // C keeps DSF_SCRUB_PAUSED out of scn_phys (DSL_SCAN_FLAGS_MASK) and
        // the pause/spent times are spa-level — a from_phys rebuild loses all
        // three, while the persisted bit survives the round trip.
        let mut s = DslScan::new(POOL_SCAN_SCRUB, 1);
        s.set_flag(DSF_VISIT_DS_AGAIN);
        s.pause(42).unwrap();

        let phys = s.to_phys();
        assert_eq!(phys.scn_flags & DSF_SCRUB_PAUSED, 0, "pause not persisted");
        let rebuilt = DslScan::from_phys(&phys);
        assert!(!rebuilt.flag_is_set(DSF_SCRUB_PAUSED));
        assert_eq!(rebuilt.pass_scrub_pause(), 0);
        assert_eq!(rebuilt.pass_scrub_spent_paused(), 0);
        assert!(
            rebuilt.flag_is_set(DSF_VISIT_DS_AGAIN),
            "persisted bit survives"
        );
    }

    #[test]
    fn to_phys_from_phys_roundtrip() {
        let mut s = DslScan::new(POOL_SCAN_RESILVER, 42);
        s.set_to_examine(8192);
        s.visit(Zbookmark::from_parts(7, 9, 2, 3), 4096, false);
        s.visit(Zbookmark::from_parts(7, 9, 2, 4), 4096, true);
        s.record_processed(4096);
        s.record_error();
        s.set_start_time(1_111);
        s.set_end_time(2_222);
        s.set_ddt_class_max(3);
        s.set_ddt_bookmark(DdtBookmark {
            ddb_class: 1,
            ddb_type: 2,
            ddb_checksum: 3,
            ddb_cursor: 4,
        });
        s.set_flag(DSF_VISIT_DS_AGAIN);
        s.finish();

        let phys = s.to_phys();
        assert_eq!(phys.scn_state, DslScanState::Finished.as_u64());
        let r = DslScan::from_phys(&phys);
        assert_eq!(r.func(), s.func());
        assert_eq!(r.state(), s.state());
        assert_eq!(r.min_txg(), s.min_txg());
        assert_eq!(r.max_txg(), s.max_txg());
        assert_eq!(r.to_examine(), s.to_examine());
        assert_eq!(r.examined(), s.examined());
        assert_eq!(r.skipped(), s.skipped());
        assert_eq!(r.processed(), s.processed());
        assert_eq!(r.errors(), s.errors());
        assert_eq!(r.start_time(), s.start_time());
        assert_eq!(r.end_time(), s.end_time());
        assert_eq!(r.bookmark(), s.bookmark());
        assert_eq!(r.ddt_class_max(), s.ddt_class_max());
        assert_eq!(r.ddt_bookmark(), s.ddt_bookmark());
        assert_eq!(r.flag_is_set(DSF_VISIT_DS_AGAIN), true);
        let (a, b) = (r.status(), s.status());
        assert_eq!(a.zs_state, b.zs_state);
        assert_eq!(a.zs_txgs, b.zs_txgs);
        assert_eq!(a.zs_bytes_to_scan, b.zs_bytes_to_scan);
        assert_eq!(a.zs_bytes_scanned, b.zs_bytes_scanned);
        assert_eq!(a.zs_bytes_skipped, b.zs_bytes_skipped);
        assert_eq!(a.zs_bytes_examined, b.zs_bytes_examined);
        assert_eq!(a.zs_errors, b.zs_errors);
        assert_eq!(a.zs_start_time, b.zs_start_time);
        assert_eq!(a.zs_end_time, b.zs_end_time);
        assert_eq!(a.zs_pct, b.zs_pct);
    }

    #[test]
    fn from_phys_degrades_unknown_state() {
        let mut phys = DslScanPhys::zeroed();
        phys.scn_state = 99; // not a valid dsl_scan_state_t
        let s = DslScan::from_phys(&phys);
        assert_eq!(s.state(), DslScanState::None);
        assert!(!s.is_done());
    }

    #[test]
    fn terminal_states_are_absorbing() {
        let mut s = DslScan::new(POOL_SCAN_SCRUB, 1);
        s.finish();
        s.cancel(); // no-op once done
        assert_eq!(s.state(), DslScanState::Finished);
        s.visit(Zbookmark::ZERO, 4096, false); // accounting still works
        assert_eq!(s.examined(), 4096);
    }
}

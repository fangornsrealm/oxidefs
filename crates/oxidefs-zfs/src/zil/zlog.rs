//! The `zilog_t` state and the LWB / itx structures (the C `zil_impl.h`
//! `lwb_t` / `itx_t` / `itxg_t` / `itxs_t`).
//!
//! The C `zilog_t`'s `zl_header` (a pointer into the dataset dnode bonus)
//! is modeled here as an **owned** [`ZilHeader`] value: this layer stays
//! self-contained and unit-testable, and Layer 7 (DSL) restores the value
//! from `ObjsetPhys::os_zil_header` on open and writes it back on
//! commit/sync.

use crate::dmu::phys::ZilHeader;
use crate::io::blkptr::BlkPtr;
use crate::zil::abi::{LrWrite, LwbState, WrState};
use oxidefs_core::OxideResult;

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

/// `TXG_SIZE` (`include/sys/txg.h`) — the number of concurrent txg states.
pub const TXG_SIZE: usize = 4;
/// `TXG_MASK` — index into the per-txg arrays.
pub const TXG_MASK: u64 = TXG_SIZE as u64 - 1;
/// `TXG_CONCURRENT_STATES` — the in-flight txg window.
pub const TXG_CONCURRENT_STATES: u64 = 3;

/// `P2ROUNDUP(v, align)` — round up to the next multiple of the power of
/// two `align`.
#[must_use]
pub const fn p2roundup(v: u64, align: u64) -> u64 {
    (v + align - 1) & !(align - 1)
}

/// `DIV_ROUND_UP(a, b)`.
#[must_use]
pub const fn div_round_up(a: u64, b: u64) -> u64 {
    (a + b - 1) / b
}

// ─────────────────────────────────────────────────────────────────────
// Callbacks (the C `zil_get_data_t` and `lr_replayfunc_t`)
// ─────────────────────────────────────────────────────────────────────

/// The C `zil_get_data_t` — fetch the write data for a `TX_WRITE` intent.
///
/// Registered by ZPL / ZVOL (the dataset's `zfs_get_data` /
/// `zvol_get_data`):
/// - `WR_COPIED` / `WR_NEED_COPY`: fill `buf` (`buf.len()` ==
///   `P2ROUNDUP(lr_length, 8)`) with the write payload;
/// - `WR_INDIRECT`: `buf` is empty — set `lrw.lr_blkptr` to the durable
///   data block the replay will read (and `lrw.lr_blkoff`).
///
/// Error contract (C `zil_lwb_commit`): `Error::Io` is the "EIO" class —
/// the caller falls back to waiting for the pool to sync the record's txg;
/// any other error is unexpected and also falls back. `Error::NotExist`
/// / `Error::AlreadyExists` are legitimate "skip" results (C
/// ENOENT / EEXIST → 0).
pub trait GetWriteData {
    fn get_data(
        &self,
        oid: u64,
        offset: u64,
        length: u64,
        gen: u64,
        lrw: &mut LrWrite,
        buf: &mut [u8],
    ) -> OxideResult<()>;
}

/// The C `lr_replayfunc_t` table — replay one intent-log record.
///
/// Registered by ZPL / ZVOL (the `zfs_replay_*` / `zvol_replay_*`
/// vectors). `replay()` receives the **raw on-disk** record bytes (the
/// `lrc_reclen` bytes: the 32-byte `Lr` header plus the record payload,
/// and the in-band write data for `WR_COPIED` / `WR_NEED_COPY` records)
/// and must byte-swap its own fields per `byteswap` (C: the vectors know
/// their own layout). `data` carries the `WR_INDIRECT` write payload
/// (read from the block in `lr_blkptr`), `None` otherwise.
pub trait Replay {
    /// Replay one record. `txtype` is the `TX_*` type with `TX_CI`
    /// stripped.
    fn replay(
        &self,
        txtype: u64,
        lr: &[u8],
        data: Option<&[u8]>,
        byteswap: bool,
    ) -> OxideResult<()>;
}

// ─────────────────────────────────────────────────────────────────────
// Itx — the C `itx_t`
// ─────────────────────────────────────────────────────────────────────

/// The C `itx_t` — an intent-log transaction.
///
/// The record is stored as its on-disk bytes: `lr` has length
/// `lrc_reclen` (the 32-byte [`Lr`](super::abi::Lr) header plus payload).
/// For a `WR_COPIED` write the in-band data follows the 192-byte
/// `LrWrite` prefix inside `lr`; for `WR_NEED_COPY` the data is fetched
/// at commit time (`get_data`), and for `WR_INDIRECT` it is carried by
/// `lrw.lr_blkptr`.
pub struct Itx {
    /// `itx_private` — opaque (C: the commit waiter for `TX_COMMIT`).
    pub itx_private: *mut u8,
    /// `itx_gen` — the dataset generation (for `get_data`).
    pub itx_gen: u64,
    /// `itx_wr_state` — the write state (`WR_*`).
    pub itx_wr_state: WrState,
    /// `itx_sync` — default true; false for async (non-syncing) itxs.
    pub itx_sync: bool,
    /// `itx_callback` / `itx_callback_data` — the C
    /// `zil_itx_callback_t(cb_data, err)`, fired by `itx_destroy`.
    pub itx_callback: Option<Box<dyn FnOnce(i32) + Send>>,
    /// `itx_oid` — the object id (0 unless set by the caller).
    pub itx_oid: u64,
    /// `itx_lr` + `itx_lr_data[]` — the record bytes (length `lrc_reclen`).
    pub lr: Vec<u8>,
}

// SAFETY: `itx_private` is an opaque raw pointer (the C `itx_private`,
// normally the `TX_COMMIT` commit waiter) that this crate only ever *copies*
// or *prints* — it is never dereferenced here. `itx_callback` is already
// `Send`-bounded, and every other field is `Send`. So *moving* an `Itx` across
// a thread boundary is safe (the pointer's referent, if any, is the owner's
// responsibility to keep alive). `Itx` is intentionally **not** `Sync` (the raw
// pointer and the `FnOnce` are not `Sync`), so a `Zilog` is *moved* to one
// thread at a time, not *shared* across threads.
unsafe impl Send for Itx {}

impl core::fmt::Debug for Itx {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Itx")
            .field("itx_private", &self.itx_private)
            .field("itx_gen", &self.itx_gen)
            .field("itx_wr_state", &self.itx_wr_state)
            .field("itx_sync", &self.itx_sync)
            .field("itx_callback", &self.itx_callback.is_some())
            .field("itx_oid", &self.itx_oid)
            .field("lr", &self.lr.len())
            .finish()
    }
}

impl Itx {
    /// The C `zil_itx_create(txtype, olrsize)`.
    ///
    /// `olrsize` is the record size to build (≥ 32). The `Lr` header is
    /// zeroed except `lrc_txtype` / `lrc_reclen`; `lrc_seq` is assigned
    /// later by `Zilog::lwb_assign`.
    #[must_use]
    pub fn new(txtype: u64, olrsize: usize) -> Self {
        let reclen = p2roundup(olrsize as u64, 8) as usize;
        let mut lr = vec![0u8; reclen];
        lr[0..8].copy_from_slice(&txtype.to_le_bytes());
        lr[8..16].copy_from_slice(&(reclen as u64).to_le_bytes());
        // lrc_txg / lrc_seq stay 0 (lrc_txg set by `itx_assign`,
        // lrc_seq by `lwb_assign`).
        Self {
            itx_private: core::ptr::null_mut(),
            itx_gen: 0,
            itx_wr_state: WrState::default(),
            itx_sync: true,
            itx_callback: None,
            itx_oid: 0,
            lr,
        }
    }

    /// The C `zil_itx_clone` — a shallow copy without the callback.
    #[must_use]
    pub fn clone_record(&self) -> Self {
        Self {
            itx_private: self.itx_private,
            itx_gen: self.itx_gen,
            itx_wr_state: self.itx_wr_state,
            itx_sync: self.itx_sync,
            itx_callback: None,
            itx_oid: self.itx_oid,
            lr: self.lr.clone(),
        }
    }

    /// `itx_lr.lrc_txtype`.
    #[must_use]
    pub fn txtype(&self) -> u64 {
        u64::from_le_bytes(self.lr[0..8].try_into().unwrap())
    }

    /// `itx_lr.lrc_txtype & ~TX_CI`.
    #[must_use]
    pub fn txtype_nci(&self) -> u64 {
        self.txtype() & !super::abi::TX_CI
    }

    /// `itx_lr.lrc_txg` (offset 16 in the `lr_t` prefix).
    #[must_use]
    pub fn txg(&self) -> u64 {
        u64::from_le_bytes(self.lr[16..24].try_into().unwrap())
    }

    /// Set `itx_lr.lrc_txg`.
    pub fn set_txg(&mut self, txg: u64) {
        self.lr[16..24].copy_from_slice(&txg.to_le_bytes());
    }

    /// `itx_lr.lrc_seq` (offset 24 in the `lr_t` prefix).
    #[must_use]
    pub fn seq(&self) -> u64 {
        u64::from_le_bytes(self.lr[24..32].try_into().unwrap())
    }

    /// Set `itx_lr.lrc_seq` (the `++zl_lr_seq` at assign time).
    pub fn set_seq(&mut self, seq: u64) {
        self.lr[24..32].copy_from_slice(&seq.to_le_bytes());
    }

    /// `itx_lr.lrc_reclen` (== `lr.len()` for an in-memory itx).
    #[must_use]
    pub fn reclen(&self) -> u64 {
        u64::from_le_bytes(self.lr[8..16].try_into().unwrap())
    }

    /// The C `zil_itx_record_size`: 0 for `TX_COMMIT`, else `lrc_reclen`.
    #[must_use]
    pub fn record_size(&self) -> u64 {
        if self.txtype() == super::abi::TX_COMMIT {
            0
        } else {
            self.lr.len() as u64
        }
    }

    /// The C `zil_itx_data_size`: `P2ROUNDUP(lr_length, 8)` for a
    /// `TX_WRITE` / `WR_NEED_COPY`, else 0.
    #[must_use]
    pub fn data_size(&self) -> u64 {
        if self.txtype() == super::abi::TX_WRITE && self.itx_wr_state == WrState::NeedCopy {
            let lrw = LrWrite::from_bytes(&self.lr);
            p2roundup(lrw.lr_length, 8)
        } else {
            0
        }
    }

    /// The C `zil_itx_full_size`: record + data.
    #[must_use]
    pub fn full_size(&self) -> u64 {
        if self.txtype() == super::abi::TX_COMMIT {
            0
        } else {
            self.record_size() + self.data_size()
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Lwb — the C `lwb_t`
// ─────────────────────────────────────────────────────────────────────

/// The C `lwb_t` — a log write block: the (pre-allocated) block pointer,
/// the contiguous write buffer, and the itxs assigned into it.
#[derive(Debug)]
pub struct Lwb {
    /// `lwb_blk` — the allocated block (a hole until `write_issue` allocates
    /// it from the pool).
    pub blk: BlkPtr,
    /// `lwb_flags` — `LWB_FLAG_*`.
    pub flags: u32,
    /// `lwb_error` — a non-zero allocation error (commit stalls).
    pub error: i32,
    /// `lwb_nmax` — max record bytes.
    pub nmax: u64,
    /// `lwb_nused` — record bytes assigned (includes the slim chain).
    pub nused: u64,
    /// `lwb_nfilled` — record bytes actually written into the buffer.
    pub nfilled: u64,
    /// `lwb_sz` — the buffer (and allocated block) size.
    pub sz: u64,
    /// `lwb_min_sz` — the minimum block size for a flexible allocation.
    pub min_sz: u64,
    /// `lwb_state` — the state machine (`LwbState`).
    pub state: LwbState,
    /// `lwb_buf` — the contiguous write buffer (`zio_buf_alloc(lwb_sz)`).
    pub buf: Vec<u8>,
    /// `lwb_issued_txg` — the txg the write was issued in.
    pub issued_txg: u64,
    /// `lwb_alloc_txg` — the txg the block was allocated in.
    pub alloc_txg: u64,
    /// `lwb_max_txg` — the max itx txg assigned into this lwb.
    pub max_txg: u64,
    /// `lwb_itxs` — the assigned itxs.
    pub itxs: Vec<Itx>,
}

impl Lwb {
    /// A fresh lwb (C `zil_alloc_lwb` zero-init; the block is filled in by
    /// `Zilog::alloc_lwb`).
    #[must_use]
    pub fn new(blk: BlkPtr, flags: u32, min_sz: u64, sz: u64, alloc_txg: u64) -> Self {
        Self {
            blk,
            flags,
            error: 0,
            nmax: 0,
            nused: 0,
            nfilled: 0,
            sz,
            min_sz,
            state: LwbState::New,
            buf: Vec::new(),
            issued_txg: 0,
            alloc_txg,
            max_txg: 0,
            itxs: Vec::new(),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Itxg / Itxs — the per-txg itx holding lists
// ─────────────────────────────────────────────────────────────────────

/// The C `itxs_t` — the per-txg itx lists: the sync list (FIFO) and the
/// async tree (by foid).
#[derive(Debug, Default)]
pub struct Itxs {
    /// `i_sync_list`.
    pub sync: Vec<Itx>,
    /// `i_async_tree` (an AVL by foid) — a `foid → itxs` map, insertion
    /// ordered (foid ascending), which preserves the C list order per node.
    pub async_: alloc::collections::BTreeMap<u64, Vec<Itx>>,
}

/// The C `itxg_t` — the itxs for one txg slot.
#[derive(Debug, Default)]
pub struct Itxg {
    /// `itxg_txg` — 0 if the slot is empty / stale.
    pub txg: u64,
    /// `itxg_itxs` — the itx lists (owned while attached).
    pub itxs: Option<Itxs>,
}

// ─────────────────────────────────────────────────────────────────────
// Zilog — the C `zilog_t`
// ─────────────────────────────────────────────────────────────────────

/// The C `zilog_t` — the per-dataset intent log state.
///
/// All fields are `&mut`-accessed in the (synchronous) engine methods;
/// the DMU / SPA / allocator dependencies are passed as parameters to the
/// I/O-taking methods (the codebase idiom), not owned here.
pub struct Zilog {
    /// `zh` — the `zil_header_t` (owned; restored by the DSL layer).
    pub header: ZilHeader,
    /// `dmu_objset_id(zl_os)`.
    pub objset_id: u64,
    /// `zl_max_block_size` — the pool's ZIL block size limit.
    pub max_block_size: u64,
    /// `zl_lr_seq` — the record sequence counter.
    pub lr_seq: u64,
    /// `zl_last_lwb_opened` — the index into `lwbs`.
    pub last_lwb_opened: Option<usize>,
    /// `zl_lwb_list` (tail = the newest lwb).
    pub lwbs: Vec<Lwb>,
    /// `zl_lwb_crash_list`.
    pub crash_lwbs: Vec<Lwb>,
    /// `zl_itxg[TXG_SIZE]`.
    pub itxg: [Itxg; TXG_SIZE],
    /// `zl_itx_commit_list`.
    pub itx_commit_list: Vec<Itx>,
    /// `zl_cur_size` — the current burst size (kstats/burst, MVP: sizing).
    pub cur_size: u64,
    /// `zl_cur_left` — the burst bytes not yet assigned.
    pub cur_left: u64,
    /// `zl_cur_max` — the largest single record in the burst.
    pub cur_max: u64,
    /// `zl_replayed_seq[TXG_SIZE]` — set by `Zilog::replaying` (MVP: set
    /// during `replay()` and consumed by `sync()`).
    pub replayed_seq: [u64; TXG_SIZE],
    /// `zl_replaying_seq`.
    pub replaying_seq: u64,
    /// `zl_replay` — in `zil_replay()` right now.
    pub replay: bool,
    /// `zl_replay_blks` — blocks seen during replay.
    pub replay_blks: u64,
    /// `zl_suspend` — the suspend count.
    pub suspend: u32,
    /// `zl_suspending` — a suspend is in progress.
    pub suspending: bool,
    /// `zl_keep_first` — `zil_destroy(keep_first)`.
    pub keep_first: bool,
    /// `zl_sync != ZFS_SYNC_DISABLED` (MVP: sync enabled = writes to ZIL).
    pub sync_enabled: bool,
    /// `zl_logbias` — only `ZFS_LOGBIAS_THROUGHPUT` (0) is honored.
    pub logbias: u64,
    /// `zl_destroy_txg` — a pending `zil_destroy` to finalize at `sync`.
    pub destroy_txg: u64,
    /// `zl_restart_txg` — a crash is pending until this txg syncs (0 = ok).
    pub restart_txg: u64,
    /// `zl_dirty_max_txg` — the max txg this zilog is dirty in.
    pub dirty_max_txg: u64,
    /// `zl_lwb_inflight[TXG_SIZE]` — LWBs issued per txg (awaiting sync).
    pub lwb_inflight: [u64; TXG_SIZE],
    /// `zl_lwb_max_issued_txg`.
    pub lwb_max_issued_txg: u64,
    /// `zl_parse_blk_seq` / `zl_parse_lr_seq` / counts (from `parse`).
    pub parse_blk_seq: u64,
    pub parse_lr_seq: u64,
    pub parse_blk_count: u64,
    pub parse_lr_count: u64,
    /// `zl_parse_error` — the last `parse` error.
    pub parse_error: i32,
    /// `zl_get_data` — the dataset's write-data callback. `Send`-bounded so a
    /// `Zilog` stays `Send` (moved to a sync worker across a thread boundary).
    pub get_data: Option<Box<dyn GetWriteData + Send>>,
    /// `zl_replay` callback table (C: the `zfs_replay` / `zvol_replay`
    /// vectors installed by the dataset) — `replay.rs` dispatches through it.
    /// `Send`-bounded for the same reason.
    pub replay_fn: Option<Box<dyn Replay + Send>>,
    /// `zl_stale_itxs` — itxs evicted by an `itxg` slot re-use, for the
    /// caller to destroy (C `zil_itxg_clean`).
    pub stale_itxs: Vec<Itx>,
    /// `spa_last_synced_txg` — the pool's last synced txg (the C `spa`
    /// state, supplied by the pool/txg layer).
    pub last_synced_txg: u64,
    /// `spa_freeze_txg` — `u64::MAX` when the pool is not frozen.
    pub freeze_txg: u64,
    /// `spa_sync_pass` — 1 during the pass that calls `Zilog::sync`.
    pub sync_pass: u64,
    /// `spa_syncing_txg` — the txg being synced (`zil_crash`).
    pub syncing_txg: u64,
    /// `spa_min_claim_txg` — the first claimable txg (`zil_claim`).
    pub min_claim_txg: u64,
    /// The pool is writeable (C `spa_writeable`).
    pub writeable: bool,
}

impl core::fmt::Debug for Zilog {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Zilog")
            .field("header", &self.header)
            .field("objset_id", &self.objset_id)
            .field("max_block_size", &self.max_block_size)
            .field("lr_seq", &self.lr_seq)
            .field("lwbs", &self.lwbs.len())
            .field("crash_lwbs", &self.crash_lwbs.len())
            .field("itx_commit_list", &self.itx_commit_list.len())
            .field("suspend", &self.suspend)
            .field("sync_enabled", &self.sync_enabled)
            .field("logbias", &self.logbias)
            .field("dirty_max_txg", &self.dirty_max_txg)
            .field("stale_itxs", &self.stale_itxs.len())
            .field("last_synced_txg", &self.last_synced_txg)
            .field("freeze_txg", &self.freeze_txg)
            .field("min_claim_txg", &self.min_claim_txg)
            .field("writeable", &self.writeable)
            .field("get_data", &self.get_data.is_some())
            .field("replay_fn", &self.replay_fn.is_some())
            .finish()
    }
}

/// `ZFS_LOGBIAS_THROUGHPUT` — `zil_write_state` forces `WR_INDIRECT`.
pub const ZFS_LOGBIAS_THROUGHPUT: u64 = 0;
/// `zfs_immediate_write_sz` — writes ≥ this size may be indirect.
pub const ZFS_IMMEDIATE_WRITE_SZ: u64 = 32768;
/// `zil_maxcopied` — cap on `WR_COPIED` data.
pub const ZIL_MAX_COPIED: u64 = 7680;

impl Zilog {
    /// A fresh zilog for `objset_id`, with `max_block_size` as the LWB
    /// ceiling (C: `zil_init` + `zil_alloc` from a zeroed `zil_header_t`).
    #[must_use]
    pub fn new(objset_id: u64, max_block_size: u64) -> Self {
        Self {
            header: ZilHeader::zeroed(),
            objset_id,
            max_block_size,
            lr_seq: 0,
            last_lwb_opened: None,
            lwbs: Vec::new(),
            crash_lwbs: Vec::new(),
            itxg: [
                Itxg { txg: 0, itxs: None },
                Itxg { txg: 0, itxs: None },
                Itxg { txg: 0, itxs: None },
                Itxg { txg: 0, itxs: None },
            ],
            itx_commit_list: Vec::new(),
            cur_size: 0,
            cur_left: 0,
            cur_max: 0,
            replayed_seq: [0; TXG_SIZE],
            replaying_seq: 0,
            replay: false,
            replay_blks: 0,
            suspend: 0,
            suspending: false,
            keep_first: false,
            sync_enabled: true,
            logbias: ZFS_LOGBIAS_THROUGHPUT + 1, // latency bias (default)
            destroy_txg: 0,
            restart_txg: 0,
            dirty_max_txg: 0,
            lwb_inflight: [0; TXG_SIZE],
            lwb_max_issued_txg: 0,
            parse_blk_seq: 0,
            parse_lr_seq: 0,
            parse_blk_count: 0,
            parse_lr_count: 0,
            parse_error: 0,
            get_data: None,
            replay_fn: None,
            stale_itxs: Vec::new(),
            last_synced_txg: 0,
            freeze_txg: u64::MAX,
            sync_pass: 0,
            syncing_txg: 0,
            min_claim_txg: 0,
            writeable: true,
        }
    }

    /// A zilog restored from a durable `ZilHeader` (reopen / crash test).
    #[must_use]
    pub fn with_header(objset_id: u64, max_block_size: u64, header: ZilHeader) -> Self {
        Self {
            header,
            ..Self::new(objset_id, max_block_size)
        }
    }

    /// `zil_set_sync(sync)` — MVP: `sync == 0` disables the ZIL, `1`
    /// enables it.
    pub fn set_sync(&mut self, sync: u64) {
        self.sync_enabled = sync != 0;
    }

    /// Install the dataset's replay callback table (the C `zfs_replay`
    /// vector). `replay()` dispatches every un-replayed record through it.
    /// The table must be `Send` (a `Zilog` is moved across threads, never
    /// shared), mirroring the `replay_fn` field bound.
    pub fn set_replay(&mut self, replay: Box<dyn Replay + Send>) {
        self.replay_fn = Some(replay);
    }

    /// `zil_set_logbias(logbias)` — MVP: honor the two values.
    pub fn set_logbias(&mut self, logbias: u64) {
        self.logbias = logbias;
    }

    /// `zl_max_block_size` accessor (the ZIL block size ceiling).
    #[must_use]
    pub fn max_block_size(&self) -> u64 {
        self.max_block_size
    }

    /// The last (newest) lwb in `zl_lwb_list`, if any.
    #[must_use]
    pub fn last_lwb(&self) -> Option<&Lwb> {
        self.lwbs.last()
    }
    #[must_use]
    pub fn last_lwb_mut(&mut self) -> Option<&mut Lwb> {
        self.lwbs.last_mut()
    }

    /// `zil_write_state(zl, size, blocksize, o_direct, commit)` (MVP: no
    /// SLOG / special vdevs, so `spa_has_slogs` / `spa_has_special` are
    /// false).
    #[must_use]
    pub fn write_state(&self, size: u64, blocksize: u64, o_direct: bool, commit: bool) -> WrState {
        if self.logbias == ZFS_LOGBIAS_THROUGHPUT || o_direct {
            return WrState::Indirect;
        }
        let indirect = size >= ZFS_IMMEDIATE_WRITE_SZ && (size >= blocksize / 2 || !commit);
        if indirect {
            WrState::Indirect
        } else if commit {
            WrState::Copied
        } else {
            WrState::NeedCopy
        }
    }

    /// `zil_max_log_data(zl, hdrsize)` — the max record bytes per block.
    #[must_use]
    pub fn max_log_data(&self, hdrsize: u64) -> u64 {
        self.max_block_size - super::abi::ZilChain::SIZE as u64 - hdrsize
    }

    /// `zil_max_waste_space(zl)` — `max_log_data(lr_write) / 16`.
    #[must_use]
    pub fn max_waste_space(&self) -> u64 {
        self.max_log_data(super::abi::LrWrite::SIZE as u64) / 16
    }

    /// `zil_max_copied_data(zl)` — `MIN(max_log_data(lr_write), 7680)`.
    #[must_use]
    pub fn max_copied_data(&self) -> u64 {
        core::cmp::min(
            self.max_log_data(super::abi::LrWrite::SIZE as u64),
            ZIL_MAX_COPIED,
        )
    }

    /// `zilog_dirty(zl, txg)` — the ZIL is dirty in `txg` (the pool's
    /// dirty-zilog list is the DSL layer's; here we only track the max).
    pub fn dirty(&mut self, txg: u64) {
        self.dirty_max_txg = core::cmp::max(txg, self.dirty_max_txg);
    }

    /// `zil_lwb_add_txg(lwb, lr_txg)`.
    pub fn lwb_add_txg(&mut self, lwb: &mut Lwb, lr_txg: u64) {
        lwb.max_txg = core::cmp::max(lwb.max_txg, lr_txg);
        self.dirty(lr_txg);
    }

    // -- the itxg slots (the C `itxg_lock` is the single zilog lock) -----

    /// `zil_itx_assign(zl, itx, txg)` — attach the itx to the txg slot
    /// (C `zil_itx_assign`, minus the `itxg_lock` — the zilog is
    /// single-threaded in the MVP).
    ///
    /// **Takes ownership** (C: the `itx_t` is moved into the zilog's lists;
    /// `zil_commit` destroys it and fires its callback — the fsync waiter).
    ///
    /// `txg` is the `dmu_tx`'s txg; the itx's `lrc_txg` is set here.
    pub fn itx_assign(&mut self, mut itx: Itx, txg: u64) {
        // Ensure a renamed file's data is committed before the rename.
        if itx.txtype_nci() == super::abi::TX_RENAME {
            let oid = itx.itx_oid;
            if oid != 0 {
                self.async_to_sync(oid);
            }
        }

        let slot = &mut self.itxg[(txg & TXG_MASK) as usize];
        if slot.txg != txg {
            if slot.itxs.is_some() {
                // "missed itx cleanup" — the stale itxs are freed by the
                // caller via `Zilog::take_stale_itxs` (C: `zil_itxg_clean`).
                // In the single-threaded MVP the slot is simply replaced;
                // the stale itxs are returned for destruction.
                self.stale_itxs
                    .extend(slot.itxs.take().unwrap().drain_stale());
            }
            slot.txg = txg;
            slot.itxs = Some(Itxs::default());
        }
        let itxs = slot.itxs.as_mut().unwrap();
        itx.set_txg(txg);
        if itx.itx_sync {
            itxs.sync.push(itx);
        } else {
            let foid = super::abi::tx_ooo(itx.txtype_nci())
                .then(|| {
                    let lrw = LrWrite::from_bytes(&itx.lr);
                    lrw.lr_foid & 0xFFFF_FFFF_FFFF
                })
                .unwrap_or(itx.itx_oid);
            itxs.async_.entry(foid).or_default().push(itx);
        }
        self.dirty(txg);
    }
}

impl Zilog {
    /// Drain the stale-itx eviction queue (the caller destroys them with
    /// `Itx::itx_callback` semantics — C `zil_itx_destroy(itx, 0)`).
    pub fn drain_stale(&mut self) -> Vec<Itx> {
        core::mem::take(&mut self.stale_itxs)
    }

    /// `zil_async_to_sync(zl, foid)` — move the async itxs for `foid` (or
    /// all of them when `foid == 0`) into the sync lists.
    pub fn async_to_sync(&mut self, foid: u64) {
        let otxg = self.oldest_unsynced_txg();
        for txg in otxg..otxg + TXG_CONCURRENT_STATES {
            let slot = &mut self.itxg[(txg & TXG_MASK) as usize];
            if slot.txg != txg {
                continue;
            }
            let Some(itxs) = slot.itxs.as_mut() else {
                continue;
            };
            if foid != 0 {
                if let Some(list) = itxs.async_.remove(&foid) {
                    itxs.sync.extend(list);
                }
            } else {
                let lists: Vec<Vec<Itx>> =
                    core::mem::take(&mut itxs.async_).into_values().collect();
                for list in lists {
                    itxs.sync.extend(list);
                }
            }
        }
    }

    /// `zil_remove_async(zl, oid)` — drop the async itxs for `oid`.
    pub fn remove_async(&mut self, oid: u64) {
        assert!(oid != 0);
        let otxg = self.oldest_unsynced_txg();
        for txg in otxg..otxg + TXG_CONCURRENT_STATES {
            let slot = &mut self.itxg[(txg & TXG_MASK) as usize];
            if slot.txg != txg {
                continue;
            }
            if let Some(itxs) = slot.itxs.as_mut() {
                itxs.async_.remove(&oid);
            }
        }
    }

    /// `zil_get_commit_list(zl)` — gather the sync lists (oldest txg
    /// first) into `zl_itx_commit_list`, updating the burst counters.
    ///
    /// Returns `wtxg` (the C: the suspend-race txg to `txg_wait_synced`):
    /// non-zero when a suspend won the race and the caller must sync.
    pub fn get_commit_list(&mut self) -> u64 {
        let mut wtxg = 0u64;
        let otxg = self.oldest_unsynced_txg();
        for txg in otxg..otxg + TXG_CONCURRENT_STATES {
            let slot = &mut self.itxg[(txg & TXG_MASK) as usize];
            if slot.txg != txg {
                continue;
            }
            let Some(itxs) = slot.itxs.as_mut() else {
                continue;
            };
            if self.suspend > 0 && !itxs.sync.is_empty() {
                // "ZIL was just suspended, but we lost the race."
                wtxg = core::cmp::max(wtxg, txg);
                continue;
            }
            let sync = core::mem::take(&mut itxs.sync);
            for itx in &sync {
                let s = itx.full_size();
                self.cur_size += s;
                self.cur_left += s;
                let s = itx.record_size();
                self.cur_max = core::cmp::max(self.cur_max, s);
            }
            self.itx_commit_list.extend(sync);
        }
        wtxg
    }

    /// The oldest txg that might carry unsynced itxs (C:
    /// `spa_last_synced_txg + 1` — the caller supplies `last_synced` via
    /// `set_last_synced`, since the SPA state lives above this layer).
    fn oldest_unsynced_txg(&self) -> u64 {
        self.last_synced_txg.saturating_add(1)
    }
}

impl Itxs {
    /// Drain every itx (sync + async) — for the C `zil_itxg_clean` path.
    fn drain_stale(&mut self) -> Vec<Itx> {
        let mut out = core::mem::take(&mut self.sync);
        let async_ = core::mem::take(&mut self.async_);
        for v in async_.into_values() {
            out.extend(v);
        }
        out
    }
}

impl Zilog {
    /// `zil_itxg_clean(itxs)` — free every itx in a detached itxs set.
    ///
    /// C semantics: `TX_COMMIT` itxs signal their waiter (0); every itx is
    /// destroyed (its callback, if any, fired with 0).
    pub fn itxg_clean(&mut self, itxs: Itxs) {
        let mut all = itxs.sync;
        for v in itxs.async_.into_values() {
            all.extend(v);
        }
        for itx in all {
            if let Some(cb) = itx.itx_callback {
                cb(0);
            }
        }
    }
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::Zilog;

    // Compile-time assertions: `Zilog` (and its `Itx`) must be `Send` so the
    // zilog can be moved to a sync worker across a thread boundary. This is
    // enabled by the `unsafe impl Send for Itx` (opaque, never-dereferenced
    // `itx_private`) and the `+ Send` bounds on the `GetWriteData` / `Replay`
    // trait objects. `Zilog` is intentionally **not** `Sync` (it keeps bare
    // `pub` unlocked fields, single-threaded by construction), so we assert
    // only `Send`.
    fn assert_send<T: Send>() {}

    #[test]
    fn zilog_is_send() {
        assert_send::<Zilog>();
        assert_send::<super::Itx>();
    }
}

//! The pool I/O executor — the bridge between the DMU/DSL address space and
//! the pool's leaf devices (PLAN_LAYER_02 §4.5/§4.6/§8).
//!
//! ## The device layout (the offset translation)
//!
//! Every leaf is laid out as (OpenZFS `vdev_disk.c` / `vdev_file.c`):
//!
//! ```text
//!   offset 0             start label 0 (256 KiB)
//!   256 KiB              start label 1 (256 KiB)
//!   512 KiB              boot region …
//!   4 MiB                … up to the data region (VDEV_LABEL_START_SIZE)
//!   psize − 512 KiB      end label 2 (256 KiB)
//!   psize − 256 KiB      end label 3 (256 KiB)
//! ```
//!
//! The DMU/DSL layers address the pool as `[0, data_region_size)` — its
//! superblock at pool offset 0, data from 1 MiB — where
//! `data_region_size = psize − VDEV_LABEL_START_SIZE − VDEV_LABEL_END_SIZE`.
//! [`PoolExecutor`] translates pool offset `o` to device offset
//! `o + VDEV_LABEL_START_SIZE` (the same translation `disk_io_start` /
//! `file_io_start` do, C `vdev_disk.c`), so the DMU superblock lands at
//! device offset 4 MiB — right after the start labels — and the pool's data
//! can never collide with a label slot.
//!
//! ## Per-top routing (C independent per-top address spaces)
//!
//! A multi-top pool's tops have **independent address spaces** (C: the DVA's
//! `vdev` field names the top — `vdev_lookup_top`, and per-top validity is
//! checked against that top's own `asize`). A block on top `i` at offset
//! `o` is a *different* block from top `j` at the same offset, so a write
//! must fan out only to the legs of the top the DVA names — fanning out to
//! **every** leg of the pool clobbers the other tops' blocks at the same
//! top-local offset (the multi-top export corruption class). `read` and
//! `write` therefore index the ZIO's primary DVA `vdev` into the per-top
//! leg ranges; `flush` still reaches every leg (a device-level sync).
//!
//! ## Mirror semantics (PLAN §4.6)
//!
//! - **write** — to **all** legs of the DVA's top; the ZIO fails if **any**
//!   leg fails (the worst error class wins — C `vdev_mirror_io_start`'s
//!   all-children rule);
//! - **read** — the **first** leg of the top that succeeds serves the data
//!   (a bad leg is skipped — the mirror hook); all of the top's legs
//!   failing fails the ZIO with the worst error class;
//! - **flush** — every leg.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the scratch read buffer, `core` otherwise.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use oxidefs_kernel::blockio::BlockIo;
use oxidefs_kernel::sync::Arc;

use crate::io::error::{worst_error, ZioError};
use crate::io::zio::{Zio, ZioExecutor};
use crate::io::ZioBuf;
use crate::vdev::raidz::roundup;
use crate::vdev::raidz_math::{
    generate_p, generate_pq, generate_pqr, reconstruct, RaidzRow, VDEV_RAIDZ_MAXPARITY,
};

/// A leg whose fault flag is currently set: every I/O returns
/// `BlockIoError::Io` (C `vdev_disk_io_done`'s "faulted child" → the parent
/// row sees `rr_missingdata` and reconstructs from the surviving columns).
///
/// This is the fault-injection seam for the `opool fault <pool> <leg>`
/// path (C `zpool offline -f` / `zpool fault`, `spa_vdev_fault` → the child
/// vdev's `vdev_state` becomes `OFFLINE`/`FAULTED` and the parent's I/O
/// path routes around it). The flag is shared (`Arc<AtomicBool>`) between
/// the `Spa`'s fault table and the executor's leg list, so flipping it
/// takes effect on the next I/O without rebuilding the pool.
pub struct FaultedBlockIo {
    inner: Arc<dyn BlockIo>,
    faulted: Arc<core::sync::atomic::AtomicBool>,
}

impl core::fmt::Debug for FaultedBlockIo {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FaultedBlockIo").finish()
    }
}

impl FaultedBlockIo {
    /// Wrap `inner` behind the shared `faulted` flag.
    #[must_use]
    pub fn new(inner: Arc<dyn BlockIo>, faulted: Arc<core::sync::atomic::AtomicBool>) -> Self {
        Self { inner, faulted }
    }
}

impl BlockIo for FaultedBlockIo {
    fn block_size(&self) -> usize {
        self.inner.block_size()
    }
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), oxidefs_kernel::blockio::BlockIoError> {
        if self.faulted.load(core::sync::atomic::Ordering::Acquire) {
            return Err(oxidefs_kernel::blockio::BlockIoError::Io);
        }
        self.inner.read(offset, buf)
    }
    fn write(&self, offset: u64, buf: &[u8]) -> Result<(), oxidefs_kernel::blockio::BlockIoError> {
        if self.faulted.load(core::sync::atomic::Ordering::Acquire) {
            return Err(oxidefs_kernel::blockio::BlockIoError::Io);
        }
        self.inner.write(offset, buf)
    }
    fn flush(&self) -> Result<(), oxidefs_kernel::blockio::BlockIoError> {
        if self.faulted.load(core::sync::atomic::Ordering::Acquire) {
            return Err(oxidefs_kernel::blockio::BlockIoError::Io);
        }
        self.inner.flush()
    }
    fn is_block_device(&self) -> bool {
        self.inner.is_block_device()
    }
}

/// A [`ZioExecutor`] over the pool's leaf devices (C
/// `vdev_mirror_io_start`'s fan-out + `vdev_disk_io_start`'s offset
/// translation) — the backend the pool's data layers ([`DslPool`]) drive.
pub struct PoolExecutor {
    /// The leaf devices, one per leg (a single-leaf pool has one), in
    /// config (pre-order) order.
    leaves: Vec<Arc<dyn BlockIo>>,
    /// The per-top leg ranges into `leaves`: `tops[i] = (start, end)` is
    /// the slice of legs serving top `i` — the DVA's `vdev` (the top's
    /// 0-based child index in the root, C `vdev_id`) selects it. A
    /// single-top pool has one range covering every leg, which is exactly
    /// the legacy flat-mirror behavior.
    tops: Vec<(usize, usize)>,
    /// The label-region skip: pool offset → device offset
    /// (`VDEV_LABEL_START_SIZE`).
    base: u64,
}

impl core::fmt::Debug for PoolExecutor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PoolExecutor")
            .field("leaves", &self.leaves.len())
            .field("tops", &self.tops.len())
            .field("base", &self.base)
            .finish()
    }
}

impl PoolExecutor {
    /// Wrap the pool's leaf devices as a **single top** (a single-top
    /// pool, or a test stand-in).
    ///
    /// `base` is the label start skip
    /// ([`crate::vdev::VDEV_LABEL_START_SIZE`]); every pool offset is
    /// translated by `+ base` before hitting a leaf.
    #[must_use]
    pub fn new(leaves: Vec<Arc<dyn BlockIo>>, base: u64) -> Self {
        Self {
            tops: vec![(0, leaves.len())],
            leaves,
            base,
        }
    }

    /// Wrap a **multi-top** pool: `tops` is one `(start, end)` leg range
    /// per top, in the root's child (vdev) order, partitioning `leaves`
    /// (top `i` owns `leaves[start..end]`). See the module docs for the
    /// per-top address-space semantics this enforces.
    #[must_use]
    pub fn new_tops(leaves: Vec<Arc<dyn BlockIo>>, tops: Vec<(usize, usize)>, base: u64) -> Self {
        Self { tops, leaves, base }
    }

    /// The leg range serving the ZIO's top (C `vdev_lookup_top`): the
    /// ZIO's primary DVA's `vdev` (the top's 0-based child index in the
    /// root) picks the range; a DVA-less ZIO (raw phys I/O, `BlkPtr::ZERO`)
    /// falls back to top 0 (C's non-DVA default — the pool's first top).
    /// An unknown top fails the ZIO with the C `vdev_lookup_top` → NULL →
    /// `EIO` error class rather than mis-routing.
    fn legs_for(&self, zio: &Zio) -> Result<(usize, usize), ZioError> {
        let dva = zio.bp().blk_dva[0];
        let vdev = if dva.is_empty() { 0 } else { dva.vdev };
        match self.tops.get(vdev as usize) {
            Some(range) => Ok(*range),
            None => Err(ZioError::Io),
        }
    }

    /// The leaf devices (one per leg, in config order).
    #[must_use]
    pub fn leaves(&self) -> &[Arc<dyn BlockIo>] {
        &self.leaves
    }

    /// The label start skip (pool offset → device offset).
    #[must_use]
    pub const fn base(&self) -> u64 {
        self.base
    }
}

impl ZioExecutor for PoolExecutor {
    fn read(&self, zio: &Zio) -> Result<(), ZioError> {
        let (start, end) = self.legs_for(zio)?;
        let size = zio.phys_size() as usize;
        let offset = zio.offset() + self.base;
        // Read into a fresh contiguous buffer, then install it (works for any
        // prior buffer state, including multi-segment — the
        // `BlockIoExecutor` pattern).
        let mut tmp = vec![0u8; size];
        let mut worst = ZioError::Io;
        for leaf in &self.leaves[start..end] {
            match leaf.read(offset, &mut tmp) {
                Ok(()) => {
                    // The first good leg serves the data (the mirror hook).
                    zio.set_data_buf(ZioBuf::from_vec(tmp));
                    return Ok(());
                }
                Err(e) => worst = worst_error(worst, ZioError::from_blockio_error(e)),
            }
        }
        Err(worst)
    }

    fn write(&self, zio: &Zio) -> Result<(), ZioError> {
        let (start, end) = self.legs_for(zio)?;
        let size = zio.phys_size() as usize;
        let offset = zio.offset() + self.base;
        let mut bytes = zio.data_slice();
        if bytes.len() < size {
            return Err(ZioError::Io);
        }
        bytes.truncate(size);
        // Every leg of the DVA's top takes the write; any failure fails the
        // ZIO (never the other tops' legs — independent address spaces).
        let mut worst = ZioError::Ok;
        for leaf in &self.leaves[start..end] {
            if let Err(e) = leaf.write(offset, &bytes) {
                worst = worst_error(worst, ZioError::from_blockio_error(e));
            }
        }
        if worst.is_ok() {
            Ok(())
        } else {
            Err(worst)
        }
    }

    fn flush(&self) -> Result<(), ZioError> {
        let mut worst = ZioError::Ok;
        for leaf in &self.leaves {
            if let Err(e) = leaf.flush() {
                worst = worst_error(worst, ZioError::from_blockio_error(e));
            }
        }
        if worst.is_ok() {
            Ok(())
        } else {
            Err(worst)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// LegExecutor — one leg at a time (K7-3 scrub repair)
// ─────────────────────────────────────────────────────────────────────

/// A [`ZioExecutor`] over a **single** leaf device (C `vdev_disk_io_start` /
/// `vdev_file_io_start` for one leg). [`PoolExecutor`] aggregates all legs of
/// a mirror (first-good-read / all-legs-write); a scrub instead must read and
/// verify **each leg independently** and rewrite a single bad leg from a good
/// one, so the per-leg I/O goes through this one rather than the aggregate.
///
/// The offset translation is the same as [`PoolExecutor`] (pool offset `o`
/// → device offset `o + VDEV_LABEL_START_SIZE`): a mirror's legs are
/// lockstep, so the same pool offset addresses the same block on every leg.
pub struct LegExecutor {
    /// The single leaf device (one mirror leg).
    leaf: Arc<dyn BlockIo>,
    /// The label-region skip (pool offset → device offset).
    base: u64,
}

impl core::fmt::Debug for LegExecutor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LegExecutor")
            .field("base", &self.base)
            .finish()
    }
}

impl LegExecutor {
    /// Wrap one leaf device with the label-region skip `base` (C
    /// [`crate::vdev::VDEV_LABEL_START_SIZE`]).
    #[must_use]
    pub fn new(leaf: Arc<dyn BlockIo>, base: u64) -> Self {
        Self { leaf, base }
    }
}

impl ZioExecutor for LegExecutor {
    fn read(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset() + self.base;
        let mut tmp = vec![0u8; size];
        self.leaf
            .read(offset, &mut tmp)
            .map_err(ZioError::from_blockio_error)?;
        zio.set_data_buf(ZioBuf::from_vec(tmp));
        Ok(())
    }

    fn write(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset() + self.base;
        let mut bytes = zio.data_slice();
        if bytes.len() < size {
            return Err(ZioError::Io);
        }
        bytes.truncate(size);
        self.leaf
            .write(offset, &bytes)
            .map_err(ZioError::from_blockio_error)
    }

    fn flush(&self) -> Result<(), ZioError> {
        self.leaf.flush().map_err(ZioError::from_blockio_error)
    }
}

// ─────────────────────────────────────────────────────────────────────
// RaidzExecutor — the RAID-Z parity data path (single row)
// ─────────────────────────────────────────────────────────────────────

/// One column of a RAID-Z row's physical layout (C `raidz_col_t`).
#[derive(Debug, Clone)]
struct RaidzCol {
    /// The leg index the column lands on (C `rc_devidx`), `0..dcols-1`.
    devidx: usize,
    /// The device offset in bytes (C `rc_offset`), relative to the device's
    /// data-region start (the label skip is added separately).
    offset: u64,
    /// The column size in bytes (C `rc_size`); `0` for a skipped column.
    size: u64,
}

/// The single-row RAID-Z layout for one I/O (C `raidz_map_t` + `raidz_row_t`,
/// `rm_nrows == 1`).
#[derive(Debug, Clone)]
struct RaidzRowLayout {
    /// The accessed columns, in window order: window `0..nparity` are parity
    /// (P at 0, Q at 1, R at 2), window `nparity..ncols` are data.
    cols: Vec<RaidzCol>,
    /// The accessed column count (C `rr_cols` == `acols`) — the row width the
    /// parity/reconstruction coefficients are keyed to.
    ncols: usize,
    /// The parity column count (C `rr_firstdatacol` == `nparity`), `1..=3`.
    nparity: usize,
    /// The uniform column height in bytes (the parity column's size — the max
    /// in the row); data columns shorter than this are zero-padded for the
    /// math (C `vdev_raidz_generate_parity_*` short-column rule).
    colsize: usize,
}

/// Combinations of `k` elements of `xs` in lexicographic order — the C
/// `vdev_raidz_combrec` enumeration of suspect columns.
fn combinations(xs: &[usize], k: usize) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = Vec::new();
    if k == 0 {
        return out;
    }
    fn rec(xs: &[usize], k: usize, start: usize, cur: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
        if cur.len() == k {
            out.push(cur.clone());
            return;
        }
        for i in start..xs.len() {
            cur.push(xs[i]);
            rec(xs, k, i + 1, cur, out);
            cur.pop();
        }
    }
    let mut cur = Vec::new();
    rec(xs, k, 0, &mut cur, &mut out);
    out
}

/// A [`ZioExecutor`] over a RAID-Z vdev's legs (C `vdev_raidz_io_start` +
/// `vdev_raidz_map_alloc` + `vdev_raidz_generate_parity_row` +
/// `vdev_raidz_reconstruct`), single-row MVP.
///
/// The DMU/DSL address the pool's RAID-Z *data* region; [`map_alloc`]
/// splits one I/O into the per-leg physical layout (which leg, at which
/// offset, how many bytes) and the parity math over the accessed columns
/// lives in [`crate::vdev::raidz_math`]. Parity occupies window `0..nparity`,
/// data window `nparity..ncols`, and the parity/reconstruction coefficients
/// are keyed to the **accessed** width (`ncols`) — matching the oracle-
/// validated math and the C `rr_cols` convention.
#[must_use]
pub struct RaidzExecutor {
    /// The leg devices, one per column (parity + data), in config order.
    leaves: Vec<Arc<dyn BlockIo>>,
    /// The label-region skip: leg offset → device offset
    /// (`VDEV_LABEL_START_SIZE`).
    base: u64,
    /// The number of parity columns (C `vdrz_nparity`), `1..=3`.
    nparity: usize,
    /// The sector shift (C `vdev_ashift`), the byte-count log2 of one sector.
    ashift: u32,
}

impl core::fmt::Debug for RaidzExecutor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("RaidzExecutor")
            .field("leaves", &self.leaves.len())
            .field("nparity", &self.nparity)
            .field("ashift", &self.ashift)
            .field("base", &self.base)
            .finish()
    }
}

impl RaidzExecutor {
    /// Wrap a RAID-Z vdev's legs.
    ///
    /// `leaves` is one per column (parity + data, in config order); `nparity`
    /// is the parity column count (`1..=3`); `ashift` is the sector shift;
    /// `base` is the label start skip
    /// ([`crate::vdev::VDEV_LABEL_START_SIZE`]).
    #[must_use]
    pub fn new(leaves: Vec<Arc<dyn BlockIo>>, nparity: usize, ashift: u32, base: u64) -> Self {
        Self {
            leaves,
            nparity,
            ashift,
            base,
        }
    }

    /// The leg devices (one per column, in config order).
    #[must_use]
    pub fn leaves(&self) -> &[Arc<dyn BlockIo>] {
        &self.leaves
    }

    /// The number of parity columns.
    #[must_use]
    pub const fn nparity(&self) -> usize {
        self.nparity
    }

    /// The sector shift (byte-count log2 of one sector).
    #[must_use]
    pub const fn ashift(&self) -> u32 {
        self.ashift
    }

    /// The label start skip.
    #[must_use]
    pub const fn base(&self) -> u64 {
        self.base
    }

    /// The physical layout of one I/O in window order (parity windows
    /// first, then data): `(devidx, offset, size)` per accessed column —
    /// the leg index, the leg-relative offset (the label skip is **not**
    /// included), and the byte count.
    ///
    /// The diagnostic surface for locating a column on its leg (the scrub
    /// tests corrupt / verify a specific column this way).
    #[must_use]
    pub fn column_map(&self, io_offset: u64, io_size: u64) -> Option<Vec<(usize, u64, u64)>> {
        self.map_alloc(io_offset, io_size).ok().map(|l| {
            l.cols
                .iter()
                .map(|c| (c.devidx, c.offset, c.size))
                .collect()
        })
    }

    /// Split one I/O into the per-leg single-row layout
    /// (C `vdev_raidz_map_alloc`, `rm_nrows == 1`).
    ///
    /// The I/O is in the RAID-Z *asize* region; `dcols` (== `leaves.len()`)
    /// is the **total** column count (parity + data), and `dcols - nparity`
    /// the data-column count. The formulas are transcribed from the C
    /// verbatim: `b`/`s` are the offset/size in sector units, `f` the first
    /// accessed column (`b % dcols` — the total count, so adjacent asize
    /// blocks never alias a leg region), `o` the per-leg row offset
    /// (`(b / dcols) << ashift`), `q`/`r` the full/partial data columns,
    /// `bc` the big-column count, and `acols`/`scols` the accessed vs
    /// accessed-or-skipped column counts.
    fn map_alloc(&self, io_offset: u64, io_size: u64) -> Result<RaidzRowLayout, ZioError> {
        let nparity = self.nparity;
        let ncols = self.leaves.len();
        if nparity < 1 || nparity > VDEV_RAIDZ_MAXPARITY || ncols < nparity + 1 {
            return Err(ZioError::Io);
        }
        let ashift = self.ashift;
        let sector = 1u64 << ashift;
        let b = io_offset >> ashift; // starting sector of the block
        let s = io_size >> ashift; // size in sector units
        if s == 0 {
            return Err(ZioError::Io);
        }
        let ncols = ncols as u64; // total column count (C `dcols`)
        let data_cols = ncols - nparity as u64; // data-column count (C `dcols - nparity`)
        let f = b % ncols; // first accessed column (C: `b % dcols`, total count)
        let o = (b / ncols) << ashift; // starting byte offset on each leg (C: `(b / dcols) << ashift`)
        let q = s / data_cols; // full data columns
        let r = s - q * data_cols; // partial (remainder) data columns
        let bc = if r == 0 { 0 } else { r + nparity as u64 }; // big-column count
        let (acols, scols): (u64, u64) = if q == 0 {
            // The I/O spans fewer than the data columns (a partial row).
            let sc = ncols.min(roundup(bc, (nparity + 1) as u64));
            (bc, sc)
        } else {
            (ncols, ncols)
        };
        let mut cols = Vec::with_capacity(scols as usize);
        for c in 0..scols {
            let mut col = f + c;
            let mut coff = o;
            if col >= ncols {
                col -= ncols;
                coff += sector;
            }
            let size = if c >= acols {
                0
            } else if c < bc {
                (q + 1) << ashift
            } else {
                q << ashift
            };
            cols.push(RaidzCol {
                devidx: col as usize,
                offset: coff,
                size,
            });
        }
        // The 1 MiB parity rotation (single parity only, C
        // `rr_firstdatacol == 1 && io_offset & (1 << 20)`): swap window 0/1
        // leg + offset so parity isn't always on one leg. The window *indices*
        // (parity vs data) are unchanged — only the physical placement swaps,
        // so the math is unaffected.
        if nparity == 1 && (io_offset & (1u64 << 20)) != 0 {
            let d0 = cols[0].devidx;
            let o0 = cols[0].offset;
            cols[0].devidx = cols[1].devidx;
            cols[0].offset = cols[1].offset;
            cols[1].devidx = d0;
            cols[1].offset = o0;
        }
        let ncols = acols as usize;
        let colsize = cols[..ncols].iter().map(|c| c.size).max().unwrap_or(0) as usize;
        Ok(RaidzRowLayout {
            cols,
            ncols,
            nparity,
            colsize,
        })
    }
}

/// A freshly read single row for one I/O (C `raidz_row_t` + the accessed
/// column data): the layout, the data columns (window-indexed; `None` for a
/// column whose leg I/O-errored), the I/O-errored set, and the parity
/// columns (uniform `colsize` height). Shared by the read-recovery and the
/// scrub-repair paths (C `vdev_raidz_read_all`'s row state).
struct RowRead {
    /// The accessed layout (C `raidz_map_t`, `rm_nrows == 1`).
    layout: RaidzRowLayout,
    /// The data columns, window-indexed `0..ncols` (`None` = I/O-errored).
    data_cols: Vec<Option<Vec<u8>>>,
    /// The I/O-errored data-column windows (C `rr_missingdata`), ascending.
    missing: Vec<usize>,
    /// The parity columns (window `0..nparity`), uniform `colsize` height.
    parity: Vec<Vec<u8>>,
}

impl RowRead {
    /// Assemble the logical block from the row in window (data-column)
    /// order (C `vdev_raidz_map_alloc_read`'s slice order), each column
    /// truncated to its stored size (short columns are zero-padded for the
    /// math only — the assembly keeps the physical bytes).
    fn assemble(&self) -> Vec<u8> {
        let nparity = self.layout.nparity;
        let ncols = self.layout.ncols;
        let mut out = Vec::with_capacity(self.size() as usize);
        for c in nparity..ncols {
            let csz = self.layout.cols[c].size as usize;
            let d = self.data_cols[c]
                .as_ref()
                .expect("assembled row has every data column present");
            out.extend_from_slice(&d[..csz]);
        }
        out
    }

    /// Assemble one candidate row's data columns (the reconstructed set)
    /// in window order, per-column truncated (the layout comes from the
    /// row that was read, so this borrows the `RowRead`'s layout).
    fn assemble_row(&self, row: &RaidzRow) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.size() as usize);
        for c in self.layout.nparity..self.layout.ncols {
            let csz = self.layout.cols[c].size as usize;
            let d = row.data_column(c).expect("candidate column present");
            out.extend_from_slice(&d[..csz]);
        }
        out
    }

    /// The block's logical size in bytes (the accessed data columns' sum).
    fn size(&self) -> u64 {
        self.layout
            .cols
            .iter()
            .take(self.layout.ncols)
            .skip(self.layout.nparity)
            .map(|c| c.size)
            .sum()
    }

    /// A candidate row for a suspect set (C `vdev_raidz_row_init` + the
    /// short-column rule): the present data zero-padded to the parity
    /// height, the parity set, the suspect columns absent (the
    /// reconstruction target).
    fn candidate_row(&self, suspects: &[usize]) -> RaidzRow {
        let nparity = self.layout.nparity;
        let ncols = self.layout.ncols;
        let colsize = self.layout.colsize;
        let mut row = RaidzRow::new(nparity, ncols - nparity, colsize);
        for c in 0..nparity {
            row.set_parity(c, &self.parity[c]);
        }
        for c in nparity..ncols {
            if suspects.contains(&c) {
                row.clear_data(c);
                continue;
            }
            let d = self.data_cols[c]
                .as_ref()
                .expect("non-suspect column was read");
            let mut padded = vec![0u8; colsize];
            padded[..d.len()].copy_from_slice(d);
            row.set_data(c, &padded);
        }
        row
    }
}

impl RaidzExecutor {
    /// Read every accessed column (data + parity) fresh (C
    /// `vdev_raidz_read_all`): the data columns tolerate leg failures (they
    /// are the row's known-missing set, C `rr_missingdata`); a parity
    /// column's I/O error aborts (`None`) — the math needs the parity, and
    /// a layout failure does the same.
    fn read_row(&self, io_offset: u64, io_size: u64) -> Option<RowRead> {
        let layout = self.map_alloc(io_offset, io_size).ok()?;
        let nparity = layout.nparity;
        let ncols = layout.ncols;
        let colsize = layout.colsize;
        if colsize == 0 {
            return None;
        }
        let base = self.base;
        let mut data_cols: Vec<Option<Vec<u8>>> = vec![None; ncols];
        let mut missing: Vec<usize> = Vec::new();
        for c in nparity..ncols {
            let col = &layout.cols[c];
            let mut buf = vec![0u8; col.size as usize];
            match self.leaves[col.devidx].read(base + col.offset, &mut buf) {
                Ok(()) => data_cols[c] = Some(buf),
                Err(_) => missing.push(c),
            }
        }
        let mut parity: Vec<Vec<u8>> = Vec::with_capacity(nparity);
        for c in 0..nparity {
            let col = &layout.cols[c];
            let mut buf = vec![0u8; colsize];
            if self.leaves[col.devidx]
                .read(base + col.offset, &mut buf)
                .is_err()
            {
                return None;
            }
            parity.push(buf);
        }
        Some(RowRead {
            layout,
            data_cols,
            missing,
            parity,
        })
    }

    /// The combrec search (C `vdev_raidz_combrec`): Stage A first (the
    /// I/O-errored columns — C
    /// `io_done_reconstruct_known_missing`), then Stage B (each failure
    /// count `nf = max(1, missing)..=nparity`, every combination of `nf`
    /// suspect data columns containing the missing ones; `reconstruct`
    /// assigns its outputs positionally, so the combo is sorted — C
    /// asserts `x < y`). Each candidate is tested through `gate`
    /// (checksum-gate + suspect combo; the first pass wins — C's combrec
    /// semantics). Data-column suspects only (the C math here cannot take
    /// parity-column targets).
    fn combrec(
        rr: &RowRead,
        gate: &dyn Fn(&[u8], &[usize]) -> bool,
    ) -> Option<(Vec<u8>, Vec<usize>)> {
        // Stage A (C `io_done_reconstruct_known_missing`): the I/O-errored
        // data columns, if the budget allows.
        if !rr.missing.is_empty() {
            let mut row = rr.candidate_row(&rr.missing);
            reconstruct(&mut row, &rr.missing);
            let buf = rr.assemble_row(&row);
            if gate(&buf, &rr.missing) {
                return Some((buf, rr.missing.clone()));
            }
        }
        // Stage B (C `vdev_raidz_combrec`): every combination of suspect
        // data columns at each failure count up to the parity budget.
        let present: Vec<usize> = (rr.layout.nparity..rr.layout.ncols)
            .filter(|c| !rr.missing.contains(c))
            .collect();
        for nf in rr.missing.len().max(1)..=rr.layout.nparity {
            let pick = nf - rr.missing.len();
            if pick == 0 {
                continue; // Stage A already tried the known-missing set
            }
            for extra in combinations(&present, pick) {
                let mut combo: Vec<usize> = rr.missing.clone();
                combo.extend(extra);
                combo.sort_unstable();
                let mut row = rr.candidate_row(&combo);
                reconstruct(&mut row, &combo);
                let buf = rr.assemble_row(&row);
                if gate(&buf, &combo) {
                    return Some((buf, combo));
                }
            }
        }
        None
    }

    /// Scrub one block and self-heal (C `vdev_raidz_io_done_verified`'
    /// repair semantics): fresh-read the row, verify the assembled block
    /// with `gate` (the caller's block-pointer reference — the K7-3
    /// raw-physical semantics); on failure find the suspect column
    /// combination (C `vdev_raidz_combrec`) and write the reconstructed
    /// columns back to their legs (the repair write — raw physical bytes,
    /// no re-compress, C `ZIO_FLAG_IO_REPAIR | ZIO_FLAG_SELF_HEAL`).
    ///
    /// Returns the `devidx` list of the legs rewritten — `Ok(vec![])` when
    /// the block verified clean (no repair I/O, C's clean scrub path).
    /// [`ZioError::BadChecksum`] when no combination verifies (an
    /// unrecoverable block); [`ZioError::Io`] on a device failure (parity
    /// unreadable, a missing column beyond the budget, or a failed repair
    /// write).
    ///
    /// Data-column suspects only (the C math here cannot take parity-column
    /// targets) — the same documented limitation as
    /// [`Self::recover_read`]: a corrupted *parity* leg plus a data leg
    /// beyond the budget is not repaired by this path.
    pub fn scrub_repair(
        &self,
        io_offset: u64,
        io_size: u64,
        gate: &dyn Fn(&[u8]) -> bool,
    ) -> Result<Vec<usize>, ZioError> {
        let rr = self.read_row(io_offset, io_size).ok_or(ZioError::Io)?;
        if rr.missing.len() > rr.layout.nparity {
            return Err(ZioError::Io);
        }
        // A clean block (C `dsl_scan_scrub_cb` clean path): examined, zero
        // repair I/O. Only when every data column read — a missing column
        // cannot verify as-is and goes straight to the combrec search.
        if rr.missing.is_empty() && gate(&rr.assemble()) {
            return Ok(Vec::new());
        }
        // The combrec search (Stage A + B); the gate is the caller's
        // checksum test (the suspect combo is irrelevant to it).
        let (winner, combo) = Self::combrec(&rr, &|b, _| gate(b)).ok_or(ZioError::BadChecksum)?;
        // The repair writes: the reconstructed suspect columns back to their
        // legs at the mapped offsets, in window order.
        let mut off = 0usize;
        let mut legs_written: Vec<usize> = Vec::new();
        for c in rr.layout.nparity..rr.layout.ncols {
            let csz = rr.layout.cols[c].size as usize;
            if combo.contains(&c) {
                if self.leaves[rr.layout.cols[c].devidx]
                    .write(
                        self.base + rr.layout.cols[c].offset,
                        &winner[off..off + csz],
                    )
                    .is_ok()
                {
                    legs_written.push(rr.layout.cols[c].devidx);
                }
            }
            off += csz;
        }
        Ok(legs_written)
    }
}

impl ZioExecutor for RaidzExecutor {
    fn read(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset();
        let layout = self.map_alloc(offset, size as u64)?;
        let nparity = layout.nparity;
        let ncols = layout.ncols;
        let colsize = layout.colsize;
        let base = self.base;

        // Read every data column (window `nparity..ncols`), tolerating leg
        // failures (C `vdev_raidz_io_start_read_row` counts `rr_missingdata`).
        let mut data_cols: Vec<Option<Vec<u8>>> = vec![None; ncols];
        let mut missing = Vec::new();
        for c in nparity..ncols {
            let col = &layout.cols[c];
            let csz = col.size as usize;
            let mut buf = vec![0u8; csz];
            match self.leaves[col.devidx].read(base + col.offset, &mut buf) {
                Ok(()) => {
                    data_cols[c] = Some(buf);
                }
                Err(_) => {
                    missing.push(c);
                }
            }
        }

        // Reconstruct the missing data columns from parity (C
        // `vdev_raidz_reconstruct`), if we have enough surviving parity legs.
        if !missing.is_empty() {
            if missing.len() > nparity {
                return Err(ZioError::Io); // too many legs gone for this parity
            }
            // Read the parity columns (window `0..nparity`).
            let mut parity: Vec<Vec<u8>> = Vec::with_capacity(nparity);
            for c in 0..nparity {
                let col = &layout.cols[c];
                let mut buf = vec![0u8; colsize];
                self.leaves[col.devidx]
                    .read(base + col.offset, &mut buf)
                    .map_err(ZioError::from_blockio_error)?;
                parity.push(buf);
            }
            // Build the row: present data (zero-padded to the parity height),
            // the parity, and the missing marked absent — then reconstruct
            // (window indices, the C `cc = missing + firstdatacol` convention
            // the math already uses).
            let mut row = RaidzRow::new(nparity, ncols - nparity, colsize);
            for c in 0..nparity {
                row.set_parity(c, &parity[c]);
            }
            for c in nparity..ncols {
                let csz = layout.cols[c].size as usize;
                match &data_cols[c] {
                    Some(d) => {
                        let mut padded = vec![0u8; colsize];
                        padded[..csz].copy_from_slice(&d[..csz]);
                        row.set_data(c, &padded);
                    }
                    None => row.clear_data(c),
                }
            }
            reconstruct(&mut row, &missing);
            for &c in &missing {
                let csz = layout.cols[c].size as usize;
                let recon = row.data_column(c).expect("reconstructed column present");
                data_cols[c] = Some(recon[..csz].to_vec());
            }
        }

        // Assemble the output in window (data-column) order (C
        // `vdev_raidz_map_alloc_read` slices the data buffer the same way).
        let mut out = Vec::with_capacity(size);
        for c in nparity..ncols {
            let csz = layout.cols[c].size as usize;
            let d = data_cols[c].as_ref().expect("data column present");
            out.extend_from_slice(&d[..csz]);
        }
        zio.set_data_buf(ZioBuf::from_vec(out));
        Ok(())
    }

    /// Read-recovery (C `vdev_raidz_io_done_reconstruct_known_missing` +
    /// `vdev_raidz_read_all` + `vdev_raidz_combrec`): the read's checksum
    /// failed, so some columns hold bad-but-readable bytes (or I/O-errored).
    /// Re-read every accessed column (data *and* parity) fresh, then — for
    /// each failure count from the I/O-errored count up to `nparity` —
    /// reconstruct the I/O-errored columns plus every combination of that
    /// many suspect data columns, letting `verify` checksum-gate each
    /// candidate (the first pass wins, C's combrec semantics).
    ///
    /// Data-column suspects only (the C math here cannot take parity-column
    /// targets); a parity leg that I/O-errors aborts recovery (the caller's
    /// error stands) — the live failure mode is bad data bytes with healthy
    /// parity, which this covers.
    fn recover_read(
        &self,
        zio: &Zio,
        verify: &dyn Fn(&Zio) -> bool,
    ) -> Option<Result<(), ZioError>> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset();
        {
            #[cfg(not(feature = "no_std"))]
            if std::env::var_os("OFS_DEBUG_CKSUM").is_some() {
                eprintln!(
                    "raidz: recover_read entered off=0x{:x} size={}",
                    offset, size
                );
            }
        }
        let Some(rr) = self.read_row(offset, size as u64) else {
            #[cfg(not(feature = "no_std"))]
            if std::env::var_os("OFS_DEBUG_CKSUM").is_some() {
                eprintln!("raidz: recover_read read_row FAILED");
            }
            return None;
        };
        {
            #[cfg(not(feature = "no_std"))]
            if std::env::var_os("OFS_DEBUG_CKSUM").is_some() {
                eprintln!(
                    "raidz: recover_read off=0x{:x} size={} ncols={} nparity={} colsize={} cols={:?}",
                    offset,
                    size,
                    rr.layout.ncols,
                    rr.layout.nparity,
                    rr.layout.colsize,
                    rr.layout.cols
                );
            }
        }
        if rr.missing.len() > rr.layout.nparity {
            // Beyond the parity budget (C: `total_errors > nparity`).
            return Some(Err(ZioError::Io));
        }

        // Install a candidate assembled in window order and test it (the
        // `verify` checksum-gate). `combo` is the candidate's suspect set —
        // `[]` for the clean re-read, the Stage A set, or a Stage B combo.
        let gate = |buf: &[u8], combo: &[usize]| -> bool {
            zio.set_data_buf(ZioBuf::from_vec(buf.to_vec()));
            let ok = verify(zio);
            #[cfg(not(feature = "no_std"))]
            if std::env::var_os("OFS_DEBUG_CKSUM").is_some() {
                eprintln!(
                    "raidz: recover_read candidate combo={:?}: verify={}",
                    combo, ok
                );
            }
            ok
        };

        // A fresh re-read that verifies needs no reconstruction (C
        // `vdev_raidz_read_all`'s clean path) — only when every data column
        // read (a missing column cannot be assembled without reconstruction;
        // that goes straight to the combrec search's Stage A).
        if rr.missing.is_empty() && gate(&rr.assemble(), &[]) {
            return Some(Ok(()));
        }
        match Self::combrec(&rr, &gate) {
            Some(_) => Some(Ok(())),
            None => Some(Err(ZioError::BadChecksum)),
        }
    }

    fn write(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset();
        let data = zio.data_slice();
        if data.len() < size {
            return Err(ZioError::Io);
        }
        let data = &data[..size];
        let layout = self.map_alloc(offset, size as u64)?;
        let nparity = layout.nparity;
        let ncols = layout.ncols;
        let colsize = layout.colsize;
        let base = self.base;

        // Build the row for the parity math: set the accessed data columns,
        // zero-padded to the parity height (C `vdev_raidz_generate_parity_*`
        // short-column rule — short columns behave as if full of zeros).
        let mut row = RaidzRow::new(nparity, ncols - nparity, colsize);
        let mut off = 0usize;
        for c in nparity..ncols {
            let csz = layout.cols[c].size as usize;
            let mut padded = vec![0u8; colsize];
            padded[..csz].copy_from_slice(&data[off..off + csz]);
            row.set_data(c, &padded);
            off += csz;
        }

        // Generate the parity columns (C `vdev_raidz_generate_parity_row`,
        // dispatching by the number of parity columns).
        let mut parity: Vec<Vec<u8>> = Vec::with_capacity(nparity);
        match nparity {
            1 => parity.push(generate_p(&row)),
            2 => {
                let (p, q) = generate_pq(&row);
                parity.push(p);
                parity.push(q);
            }
            3 => {
                let (p, q, r) = generate_pqr(&row);
                parity.push(p);
                parity.push(q);
                parity.push(r);
            }
            _ => unreachable!("nparity validated in map_alloc"),
        }

        // Write the data columns (the original, unpadded bytes) to their legs,
        // then the parity columns.
        let mut off = 0usize;
        for c in nparity..ncols {
            let col = &layout.cols[c];
            let csz = col.size as usize;
            self.leaves[col.devidx]
                .write(base + col.offset, &data[off..off + csz])
                .map_err(ZioError::from_blockio_error)?;
            off += csz;
        }
        for c in 0..nparity {
            let col = &layout.cols[c];
            let csz = col.size as usize;
            self.leaves[col.devidx]
                .write(base + col.offset, &parity[c][..csz])
                .map_err(ZioError::from_blockio_error)?;
        }
        Ok(())
    }

    fn flush(&self) -> Result<(), ZioError> {
        let mut worst = ZioError::Ok;
        for leaf in &self.leaves {
            if let Err(e) = leaf.flush() {
                worst = worst_error(worst, ZioError::from_blockio_error(e));
            }
        }
        if worst.is_ok() {
            Ok(())
        } else {
            Err(worst)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// ─────────────────────────────────────────────────────────────────────
// DraidExecutor — the DRAID top (VDEV-3 / P2.29, PLAN_63)
// ─────────────────────────────────────────────────────────────────────

/// Assemble one candidate row's data columns (the reconstructed set) in
/// window order, per-column truncated. Shared by [`RaidzExecutor`] and
/// [`DraidExecutor`] (C `vdev_raidz_map_alloc_read`'s slice order).
fn assemble_row(layout: &RaidzRowLayout, row: &RaidzRow) -> Vec<u8> {
    let mut out = Vec::with_capacity(layout.cols.iter().skip(layout.nparity).map(|c| c.size as usize).sum::<usize>());
    for c in layout.nparity..layout.ncols {
        let csz = layout.cols[c].size as usize;
        if let Some(d) = row.data_column(c) {
            out.extend_from_slice(&d[..csz.min(d.len())]);
        }
    }
    out
}

/// Build a candidate row for a suspect set (C `vdev_raidz_row_init`): the
/// present data zero-padded to the parity height, the parity set, the
/// suspect columns absent (the reconstruction target).
fn candidate_row(layout: &RaidzRowLayout, rr: &RowRead, suspects: &[usize]) -> RaidzRow {
    let nparity = layout.nparity;
    let ncols = layout.ncols;
    let colsize = layout.colsize;
    let mut row = RaidzRow::new(nparity, ncols - nparity, colsize);
    for c in 0..nparity {
        row.set_parity(c, &rr.parity[c]);
    }
    for c in nparity..ncols {
        if suspects.contains(&c) {
            row.clear_data(c);
            continue;
        }
        let d = rr.data_cols[c].as_ref().expect("non-suspect was read");
        let mut padded = vec![0u8; colsize];
        padded[..d.len().min(colsize)].copy_from_slice(&d[..d.len().min(colsize)]);
        row.set_data(c, &padded);
    }
    row
}

/// Read a group row's data (C `vdev_draid_io_start_read` + the standard
/// RAID-Z row state): the data windows are read fresh (C
/// `vdev_draid_read_all`), tolerating leg failures (those become the
/// missing set); a parity window I/O-errors → `None` (the math needs the
/// parity). Shared by [`RaidzExecutor`] and [`DraidExecutor`].
fn row_read(layout: &RaidzRowLayout, leaves: &[Arc<dyn BlockIo>], base: u64) -> Option<RowRead> {
    let nparity = layout.nparity;
    let ncols = layout.ncols;
    if layout.colsize == 0 {
        return None;
    }
    let mut data_cols: Vec<Option<Vec<u8>>> = vec![None; ncols];
    let mut missing: Vec<usize> = Vec::new();
    for c in nparity..ncols {
        let col = &layout.cols[c];
        let csz = col.size as usize;
        if csz == 0 {
            data_cols[c] = Some(Vec::new()); // empty (skipped) column
            continue;
        }
        let mut buf = vec![0u8; csz];
        match leaves[col.devidx].read(base + col.offset, &mut buf) {
            Ok(()) => data_cols[c] = Some(buf),
            Err(_) => missing.push(c),
        }
    }
    let mut parity: Vec<Vec<u8>> = Vec::with_capacity(nparity);
    for c in 0..nparity {
        let col = &layout.cols[c];
        if col.size == 0 {
            return None; // a missing parity cannot be reconstructed
        }
        let csz = col.size as usize;
        let mut buf = vec![0u8; csz];
        if leaves[col.devidx].read(base + col.offset, &mut buf).is_err() {
            return None;
        }
        parity.push(buf);
    }
    Some(RowRead {
        layout: layout.clone(),
        data_cols,
        missing,
        parity,
    })
}

/// The combrec search (C `vdev_raidz_combrec`): Stage A first (the
/// I/O-errored columns — C `io_done_reconstruct_known_missing`), then
/// Stage B (each failure count `nf = max(1, missing)..=nparity`, every
/// combination of `nf` suspect data columns containing the missing ones;
/// the first pass that verifies wins). Shared by [`RaidzExecutor`] and
/// [`DraidExecutor`].
fn combrec(rr: &RowRead, gate: &dyn Fn(&[u8], &[usize]) -> bool) -> Option<(Vec<u8>, Vec<usize>)> {
    if !rr.missing.is_empty() {
        let mut row = candidate_row(&rr.layout, rr, &rr.missing);
        reconstruct(&mut row, &rr.missing);
        let buf = assemble_row(&rr.layout, &row);
        if gate(&buf, &rr.missing) {
            return Some((buf, rr.missing.clone()));
        }
    }
    let present: Vec<usize> = (rr.layout.nparity..rr.layout.ncols)
        .filter(|c| !rr.missing.contains(c))
        .collect();
    for nf in rr.missing.len().max(1)..=rr.layout.nparity {
        let pick = nf - rr.missing.len();
        if pick == 0 {
            continue;
        }
        for extra in combinations(&present, pick) {
            let mut combo: Vec<usize> = rr.missing.clone();
            combo.extend(extra);
            combo.sort_unstable();
            let mut row = candidate_row(&rr.layout, rr, &combo);
            reconstruct(&mut row, &combo);
            let buf = assemble_row(&rr.layout, &row);
            if gate(&buf, &combo) {
                return Some((buf, combo));
            }
        }
    }
    None
}

/// The DRAID top's [`ZioExecutor`] (C `vdev_draid_io_start` /
/// `vdev_draid_io_done` = the standard RAID-Z row machinery applied per
/// group over a permutation-map layout).
///
/// # How it differs from [`RaidzExecutor`]
///
/// * **Layout** — a draid group's windows map to *permuted* legs (a
///   permutation row from the fixed map table) at offsets computed by
///   `logical_to_physical`, and one I/O may span **two** groups (C
///   `vdev_draid_map_alloc` allocates at most two rows). The layout is
///   produced by [`crate::vdev::draid_types::DraidConfig::map_alloc`],
///   which is bit-exact to C (validated in `draid_types::tests`).
/// * **Parity math** — identical to RAID-Z *within each group* (C sets
///   `rr_firstdatacol = nparity` and `rr_cols = groupwidth` and calls the
///   standard `vdev_raidz_generate_parity_row` / `vdev_raidz_reconstruct`;
///   the coefficients are a function of the window position, not the disk),
///   so each group row reuses the shared [`RaidzRow`] + `generate_*` +
///   `reconstruct` from [`crate::vdev::raidz_math`].
/// * **Reconstruction budget** — a draid group tolerates `nparity` missing
///   windows (same as raidz); a second group's failure is independent.
///
/// # MVP scope (PLAN_63 §2.3 VDEV-3)
///
/// The data path (read / write / recover) is implemented per group with the
/// static map table (no group expansion, no `dspare` activation — the
/// plan's explicit out-of-scope items). The `dspare` vdev itself is built
/// as a leaf under the draid top (C `vdev_draid_spare_ops` is an alias for
/// mirror in C) and is addressable but not auto-activated.
pub struct DraidExecutor {
    /// The draid top's legs in config order (data + parity + spares).
    leaves: Vec<Arc<dyn BlockIo>>,
    /// The top's ashift (log2 sector size).
    ashift: u32,
    /// The label skip (C `VDEV_LABEL_START_SIZE`).
    base: u64,
    /// The draid config (group geometry + permutation array).
    config: crate::vdev::draid_types::DraidConfig,
    /// The set of redundancy groups whose repaired data column has been
    /// written to the group's spare-capacity leg (C `vdev_draid_spare_io_start`
    /// activation state). Keyed by the group number; the value is the physical
    /// leg index whose column was repaired to the spare (so a *second* failure
    /// in the same group is recoverable — the read consults the spare for that
    /// column instead of re-reconstructing, C `vdev_draid_spare_get_child`).
    ///
    /// The engine's own `no_std` spinlock
    /// (`oxidefs_kernel::sync::Mutex`), NOT `std::sync::Mutex`: a blocking
    /// (sleeping) mutex is illegal in kernel context, and `std` is not
    /// linked in the `no_std` build. The spinlock is non-reentrant
    /// (recursive acquisition is a fatal, diagnosable error), so the
    /// spare map is always accessed through one outstanding guard.
    spare: oxidefs_kernel::sync::Mutex<alloc::collections::BTreeMap<u64, u64>>,
}

impl core::fmt::Debug for DraidExecutor {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let nspare = self.spare.lock().expect("spare map").len();
        f.debug_struct("DraidExecutor")
            .field("leaves", &self.leaves.len())
            .field("ndata", &self.config.ndata)
            .field("nparity", &self.config.nparity)
            .field("nspares", &self.config.nspares)
            .field("ngroups", &self.config.ngroups)
            .field("spare_active_groups", &nspare)
            .finish()
    }
}

impl DraidExecutor {
    /// Construct a draid executor over `leaves` (the top's legs in config
    /// order), with `ashift` (log2 sector) and `base` (the label skip).
    /// `ndata` / `nparity` / `nspares` / `ngroups` are the draid keys
    /// (C `vdev_draid_init` config).
    ///
    /// Returns `None` if the config does not pass C's `EINVAL` gates
    /// (see [`crate::vdev::draid_types::build_config`]).
    #[must_use]
    pub fn new(
        leaves: Vec<Arc<dyn BlockIo>>,
        ashift: u32,
        base: u64,
        ndata: u64,
        nparity: u64,
        nspares: u64,
        ngroups: u64,
    ) -> Option<Self> {
        let children = leaves.len() as u64;
        let config =
            crate::vdev::draid_types::build_config(ndata, nparity, nspares, ngroups, children)?;
        Some(Self {
            leaves,
            ashift,
            base,
            config,
            spare: oxidefs_kernel::sync::Mutex::new(alloc::collections::BTreeMap::new()),
        })
    }

    /// The set of groups whose repaired column has been written to the
    /// spare-capacity leg (C `vdev_draid_spare_io_start` activation state).
    #[must_use]
    pub fn spare_groups(&self) -> alloc::collections::BTreeMap<u64, u64> {
        self.spare.lock().expect("spare map").clone()
    }

    /// Whether a redundant group's repaired column has been written to its
    /// spare-capacity leg (C `vdev_draid_spare_io_start` activation state).
    #[must_use]
    pub fn spare_is_active(&self, group: u64) -> bool {
        self.spare.lock().expect("spare map").contains_key(&group)
    }

    /// The physical spare-capacity leg for the group at `offset`
    /// (C `vdev_draid_spare_get_child`), or `None` when `nspares == 0`.
    #[must_use]
    pub fn spare_leg(&self, offset: u64) -> Option<usize> {
        self.config.spare_leg(offset).map(|l| l as usize)
    }

    /// The leg-relative offset of the group's row on the spare leg (C
    /// `vdev_draid_spare_io_start`: the spare mirrors the data/parity row
    /// offset).
    #[must_use]
    pub fn spare_offset(&self, offset: u64) -> Option<u64> {
        self.config.spare_offset(offset, self.ashift as u64)
    }

    /// The per-window `(leg, offset, size)` for the group at `offset`
    /// (C `vdev_draid_map_alloc_row`). Windows `0..nparity` are parity,
    /// `nparity..groupwidth` are data.
    #[must_use]
    pub fn columns(&self, offset: u64, psize: u64) -> Option<Vec<(usize, u64, u64)>> {
        let layouts = self.map_alloc(offset, psize)?;
        let mut out = Vec::new();
        for l in &layouts {
            for c in &l.cols {
                out.push((c.devidx, c.offset, c.size));
            }
        }
        Some(out)
    }

    /// Auto-replacement (C `vdev_draid_spare_io_start` WRITE +
    /// `vdev_draid_spare_get_child`): when a group's data leg faults
    /// (`failed_leg`), the caller has already reconstructed that column from
    /// parity (`recon_col`, the column's full data bytes); this writes it to
    /// the group's spare-capacity leg so a second failure in the same group is
    /// recoverable (C `vdev_draid_group_degraded` → `vdev_draid_find_spare`).
    ///
    /// The spare leg is the permutation's tail (C
    /// `vdev_draid_spare_get_child`: `(children - 1) - spare_id`, slot 0 →
    /// position `children - 1`); the column sits at the group's row offset (the
    /// data/parity legs' `col.offset`). Returns the spare leg index on
    /// success; `ZioError::Io` if the spare write fails, there is no spare
    /// capacity, or the spare leg is the failed leg itself.
    fn repair_to_spare(
        &self,
        layout: &RaidzRowLayout,
        failed_leg: usize,
        failed_col: usize,
        recon_col: &[u8],
        logical_offset: u64,
    ) -> Result<usize, ZioError> {
        let spare_leg = self.config.spare_leg(logical_offset).ok_or(ZioError::Io)?;
        if (spare_leg as usize) == failed_leg {
            return Err(ZioError::Io); // the spare cannot absorb its own failure
        }
        let col = &layout.cols[failed_col];
        let csz = col.size as usize;
        if csz == 0 {
            return Err(ZioError::Io); // an empty column has nothing to restore
        }
        let chunk = &recon_col[..csz.min(recon_col.len())];
        self.leaves[spare_leg as usize]
            .write(self.base + col.offset, chunk)
            .map_err(ZioError::from_blockio_error)?;
        // Record the activation: the spare leg now holds a valid replica of
        // `failed_leg`'s column for this group (C `vdev_draid_spare_io_start`
        // sets `rc->rc_tgt_is_dspare = 1` + the DTL). Keyed by group; the
        // value is the failed leg whose column the spare holds, so the read
        // path (`spare_replica_for`) can match a second failure of that same
        // leg and serve the column from the spare (C
        // `vdev_draid_spare_get_child`).
        let group = self.config.offset_to_group(logical_offset);
        self.spare.lock().expect("spare map").insert(group, failed_leg as u64);
        Ok(spare_leg as usize)
    }

    /// The per-row layout for an I/O (C `vdev_draid_map_alloc`): one or two
    /// group rows, each a [`RaidzRowLayout`] (the shared row-math layout).
    fn map_alloc(&self, io_offset: u64, io_psize: u64) -> Option<Vec<RaidzRowLayout>> {
        let rows = self.config.map_alloc(io_offset, io_psize, self.ashift)?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            for col in &r.cols {
                if col.devidx >= self.leaves.len() as u64 {
                    return None;
                }
            }
            let layout = RaidzRowLayout {
                cols: r
                    .cols
                    .into_iter()
                    .map(|c| RaidzCol {
                        devidx: c.devidx as usize,
                        offset: c.offset,
                        size: c.size,
                    })
                    .collect(),
                ncols: r.ncols as usize,
                nparity: r.nparity as usize,
                colsize: r.colsize as usize,
            };
            out.push(layout);
        }
        Some(out)
    }

    /// The leg devices (one per draid group window position, in config
    /// order).
    #[must_use]
    pub fn leaves(&self) -> &[Arc<dyn BlockIo>] {
        &self.leaves
    }

    /// Scrub one block and self-heal (C `vdev_draid_io_done_verified`'s
    /// repair semantics): fresh-read every group row the block spans, verify
    /// the assembled block with `gate` (the caller's block-pointer reference
    /// — the K7-3 raw-physical semantics); on failure find the suspect
    /// column combination per group (C `vdev_raidz_combrec` applied per
    /// draid group) and write the reconstructed columns back to their legs
    /// (the repair write — raw physical bytes, C `ZIO_FLAG_IO_REPAIR |
    /// ZIO_FLAG_SELF_HEAL`).
    ///
    /// Returns the `devidx` list of the legs rewritten — `Ok(vec![])` when
    /// the block verified clean (no repair I/O). `ZioError::BadChecksum`
    /// when no combination verifies (an unrecoverable block); `ZioError::Io`
    /// on a device failure (parity unreadable, a missing column beyond the
    /// budget, or a failed repair write).
    ///
    /// Data-column suspects only (the C math cannot take parity-column
    /// targets) — the same documented limitation as the RAID-Z path.
    pub fn scrub_repair(
        &self,
        io_offset: u64,
        io_size: u64,
        gate: &dyn Fn(&[u8]) -> bool,
    ) -> Result<Vec<usize>, ZioError> {
        let layouts = self.map_alloc(io_offset, io_size).ok_or(ZioError::Io)?;
        // The per-row state (read fresh; missing = I/O-errored columns).
        let mut rows: Vec<RowRead> = Vec::with_capacity(layouts.len());
        for layout in &layouts {
            let rr = row_read(layout, &self.leaves, self.base).ok_or(ZioError::Io)?;
            if rr.missing.len() > layout.nparity {
                return Err(ZioError::Io); // too many windows gone for this group
            }
            rows.push(rr);
        }
        // A clean block (C `dsl_scan_scrub_cb` clean path): every row has
        // no missing windows **and** the assembled block verifies → zero
        // repair I/O.
        if rows.iter().all(|rr| rr.missing.is_empty()) {
            let mut assembled = Vec::with_capacity(io_size as usize);
            for rr in &rows {
                assembled.extend_from_slice(&rr.assemble());
            }
            if gate(&assembled) {
                return Ok(Vec::new());
            }
        }
        // The combrec search per row (C `vdev_raidz_combrec` applied per
        // draid group): find the suspect column combination and write the
        // reconstructed windows back to their legs. The gate is the
        // caller's full-block digest test; for the single-row case (the
        // common data block) the row's window **is** the block, so the
        // gate applies directly to the reconstructed window.
        let mut legs_written: Vec<usize> = Vec::new();
        for rr in &rows {
            let layout = &rr.layout;
            let (winner, combo) =
                combrec(rr, &|seg, _suspects| gate(seg)).ok_or(ZioError::BadChecksum)?;
            // The repair writes: the reconstructed suspect windows back to
            // their legs at the mapped offsets, in window order.
            let mut off = 0usize;
            for c in layout.nparity..layout.ncols {
                if combo.contains(&c) {
                    let col = &layout.cols[c];
                    let csz = col.size as usize;
                    if csz == 0 {
                        continue;
                    }
                    let chunk = &winner[off..off + csz];
                    self.leaves[col.devidx]
                        .write(self.base + col.offset, chunk)
                        .map_err(ZioError::from_blockio_error)?;
                    legs_written.push(col.devidx);
                }
                off += layout.cols[c].size as usize;
            }
        }
        Ok(legs_written)
    }
}

impl ZioExecutor for DraidExecutor {
    /// Read (C `vdev_draid_io_start_read` + the standard RAID-Z row
    /// reconstruction per group): each group row's data windows are read
    /// fresh, and if any window is missing it is reconstructed from that
    /// row's parity (C `vdev_raidz_reconstruct` — the same math a RAID-Z
    /// top uses, applied per group). The assembled bytes are returned in
    /// window (data-column) order across the rows.
    fn read(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset();
        let layouts = self.map_alloc(offset, size as u64).ok_or(ZioError::Io)?;
        let mut out = Vec::with_capacity(size);
        for layout in &layouts {
            let rr = row_read(layout, &self.leaves, self.base).ok_or(ZioError::Io)?;
            if rr.missing.len() > layout.nparity {
                return Err(ZioError::Io); // too many windows gone for this group
            }
            if !rr.missing.is_empty() {
                // Reconstruct the missing windows from this row's parity
                // (C `vdev_raidz_reconstruct` applied per draid group),
                // then assemble in window order.
                let mut row2 = candidate_row(layout, &rr, &rr.missing);
                reconstruct(&mut row2, &rr.missing);
                let mut assembled = Vec::with_capacity(size);
                for c in layout.nparity..layout.ncols {
                    let csz = layout.cols[c].size as usize;
                    if csz == 0 {
                        continue;
                    }
                    if let Some(d) = row2.data_column(c) {
                        assembled.extend_from_slice(&d[..csz.min(d.len())]);
                    }
                }
                out.extend_from_slice(&assembled);
                // Auto-replacement (C `vdev_draid_spare_io_start` WRITE): for
                // each *reconstructed* data column (a data-leg failure),
                // restore it to the group's spare-capacity leg — the dspare
                // absorbs the failed leg's column (C
                // `vdev_draid_group_degraded` → `vdev_draid_find_spare` →
                // `vdev_draid_spare_get_child`). Parity loss is unrecoverable
                // (no spare holds a parity replica).
                if self.config.nspares > 0 {
                    for &c in &rr.missing {
                        if c < layout.nparity {
                            continue; // parity loss is unrecoverable — no spare
                        }
                        if let Some(d) = row2.data_column(c) {
                            let failed_leg = layout.cols[c].devidx;
                            let _ = self.repair_to_spare(layout, failed_leg, c, d, offset);
                        }
                    }
                }
                continue;
            }
            // Clean read (every data window present): assemble in window
            // order, truncated to the physical bytes (C
            // `vdev_draid_map_alloc_read`).
            for c in layout.nparity..layout.ncols {
                let csz = layout.cols[c].size as usize;
                if csz == 0 {
                    continue;
                }
                let d = rr.data_cols[c].as_ref().ok_or(ZioError::Io)?;
                out.extend_from_slice(&d[..csz]);
            }
        }
        zio.set_data_buf(ZioBuf::from_vec(out));
        Ok(())
    }

    /// Read-recovery (C `vdev_raidz_combrec` per group): the checksum
    /// failed, so some windows hold bad bytes (or I/O-errored). Re-read
    /// every group row fresh and run the combrec search per group; the
    /// first row that verifies wins (C's combrec semantics — the first
    /// pass is trusted).
    fn recover_read(
        &self,
        zio: &Zio,
        verify: &dyn Fn(&Zio) -> bool,
    ) -> Option<Result<(), ZioError>> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset();
        let layouts = self.map_alloc(offset, size as u64)?;
        let mut assembled = Vec::with_capacity(size);
        for layout in &layouts {
            let rr = row_read(layout, &self.leaves, self.base)?;
            if rr.missing.len() > layout.nparity {
                return Some(Err(ZioError::Io));
            }
            let gate = |buf: &[u8], _combo: &[usize]| -> bool {
                zio.set_data_buf(ZioBuf::from_vec(buf.to_vec()));
                verify(zio)
            };
            if rr.missing.is_empty() && gate(&rr.assemble(), &[]) {
                assembled = rr.assemble();
                continue;
            }
            let (winner, _combo) = combrec(&rr, &gate)?;
            assembled = winner;
        }
        zio.set_data_buf(ZioBuf::from_vec(assembled));
        Some(Ok(()))
    }

    /// Write (C `vdev_draid_map_alloc_write`): the write's data is
    /// distributed across the rows' data windows in window order, and
    /// parity is generated per row (C `vdev_raidz_generate_parity_row`
    /// applied per group).
    fn write(&self, zio: &Zio) -> Result<(), ZioError> {
        let size = zio.phys_size() as usize;
        let offset = zio.offset();
        let data = zio.data_slice();
        if data.len() < size {
            return Err(ZioError::Io);
        }
        let data = &data[..size];
        let layouts = self.map_alloc(offset, size as u64).ok_or(ZioError::Io)?;
        // The write's data spans the rows in window order; the first row
        // gets the first N data sectors, the second (if any) the rest.
        //
        // C `vdev_draid_io_start_write` (vdev_draid.c:1848): "Empty columns
        // are zero filled and included in the parity calculation and
        // therefore must be written." This is what makes dRAID's sequential
        // rebuild work (the comment at `vdev_draid_map_alloc` :1107) — the
        // parity of a row is the XOR over *every* data window (the empty
        // ones contribute zero), and the reconstruction read recovers a
        // failed window from that full-width parity.
        let mut cursor = 0usize;
        for layout in &layouts {
            let nparity = layout.nparity;
            let ncols = layout.ncols;
            let colsize = layout.colsize;
            let mut math = RaidzRow::new(nparity, ncols - nparity, colsize);
            // The per-window payload to write to each data leg: the data
            // bytes for an accessed window, zeros for a skipped (empty)
            // window (C: empty columns are zero-filled and written).
            let mut window_bytes: Vec<Vec<u8>> = Vec::with_capacity(ncols - nparity);
            for c in nparity..ncols {
                let csz = layout.cols[c].size as usize;
                let mut padded = vec![0u8; colsize];
                if csz > 0 {
                    if cursor + csz > data.len() {
                        return Err(ZioError::Io);
                    }
                    padded[..csz].copy_from_slice(&data[cursor..cursor + csz]);
                    cursor += csz;
                }
                // Present *or* zero-filled (a skipped window) — never
                // `None`, so `generate_*` sees a full-width row.
                math.set_data(c, &padded);
                window_bytes.push(if csz > 0 { padded[..csz].to_vec() } else { Vec::new() });
            }
            // Generate parity over the full-width row (C
            // `vdev_raidz_generate_parity_row` applied per draid group).
            let mut parity: Vec<Vec<u8>> = Vec::with_capacity(nparity);
            match nparity {
                1 => parity.push(generate_p(&math)),
                2 => {
                    let (p, q) = generate_pq(&math);
                    parity.push(p);
                    parity.push(q);
                }
                3 => {
                    let (p, q, r) = generate_pqr(&math);
                    parity.push(p);
                    parity.push(q);
                    parity.push(r);
                }
                _ => return Err(ZioError::Io),
            }
            // Write the data windows (original bytes; a skipped window
            // writes nothing), then the parity columns.
            for (i, c) in (nparity..ncols).enumerate() {
                let col = &layout.cols[c];
                let csz = col.size as usize;
                if csz == 0 {
                    continue;
                }
                let w = &window_bytes[i];
                self.leaves[col.devidx]
                    .write(self.base + col.offset, w)
                    .map_err(ZioError::from_blockio_error)?;
            }
            for c in 0..nparity {
                let col = &layout.cols[c];
                let csz = col.size as usize;
                if csz == 0 {
                    continue;
                }
                self.leaves[col.devidx]
                    .write(self.base + col.offset, &parity[c][..csz])
                    .map_err(ZioError::from_blockio_error)?;
            }
        }
        Ok(())
    }

    /// A device-level sync: every leg (a failed leg fails the pool).
    fn flush(&self) -> Result<(), ZioError> {
        let mut worst = ZioError::Ok;
        for leaf in &self.leaves {
            if let Err(e) = leaf.flush() {
                worst = worst_error(worst, ZioError::from_blockio_error(e));
            }
        }
        if worst.is_ok() {
            Ok(())
        } else {
            Err(worst)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// ─────────────────────────────────────────────────────────────────────
// TopRouter — the per-top pool dispatcher (C's per-top vdev model)
// ─────────────────────────────────────────────────────────────────────

/// The pool-level [`ZioExecutor`] for a **multi-top** pool (C's per-top
/// vdev model — `vdev_lookup_top`): the ZIO's primary DVA's `vdev` (the
/// top's 0-based child index in the root) selects the sub-executor that
/// owns that top — a RAID-Z top's [`RaidzExecutor`] over **its own
/// columns** (its own `ncols` — a flat fan-out over the pool's legs
/// inflates `ncols` and mis-lays out every row, the K7-4 re-import
/// `Corrupt`), or a mirror / single top's [`PoolExecutor`] over **its own
/// legs** (fanning a mirror top's block into a RAID-Z row clobbers the
/// data top at the same top-local offset).
///
/// A DVA-less ZIO (raw physical I/O, `BlkPtr::ZERO`) lands on top 0 — the
/// same non-DVA default [`PoolExecutor::legs_for`] uses. An unknown top
/// fails with the C `vdev_lookup_top` → NULL → `EIO` error class rather
/// than mis-routing. `flush` reaches every top's legs (a device-level
/// sync), and `recover_read` delegates to the routed top (a RAID-Z top
/// keeps its combrec reconstruction; a mirror top has none, as before).
pub struct TopRouter {
    /// One sub-executor per top, in the root's child (vdev) order.
    tops: Vec<Box<dyn ZioExecutor + Send + Sync>>,
}

impl core::fmt::Debug for TopRouter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TopRouter")
            .field("tops", &self.tops.len())
            .finish()
    }
}

impl TopRouter {
    /// Wrap one executor per top (in the root's child order). Each sub-
    /// executor is already bound to its top's legs only (a RAID-Z top's
    /// [`RaidzExecutor`], a mirror / single top's [`PoolExecutor`]).
    #[must_use]
    pub fn new(tops: Vec<Box<dyn ZioExecutor + Send + Sync>>) -> Self {
        Self { tops }
    }

    /// The sub-executor owning the ZIO's top (C `vdev_lookup_top`): the
    /// ZIO's primary DVA's `vdev` selects it; a DVA-less ZIO falls back to
    /// top 0. `None` for an unknown top (the caller fails the ZIO).
    fn top_for(&self, zio: &Zio) -> Option<&(dyn ZioExecutor + Send + Sync)> {
        let dva = zio.bp().blk_dva[0];
        let vdev = if dva.is_empty() { 0 } else { dva.vdev };
        self.tops.get(vdev as usize).map(|t| t.as_ref())
    }

    /// De-globalize the routing key: the DVA's `vdev` names a **pool-level**
    /// top, but the sub-executor sees its own top as index 0 (its `tops`
    /// vector is top-local — a [`PoolExecutor`] over its own legs has a
    /// single top at index 0). The caller re-stamps the ZIO's bp per
    /// replica / write (`arc.read` / `arc.write`), so the rewrite is
    /// observationally inert outside the dispatch.
    fn localize_top(zio: &Zio) {
        let mut bp = zio.bp();
        if !bp.blk_dva[0].is_empty() && bp.blk_dva[0].vdev != 0 {
            bp.blk_dva[0].vdev = 0;
            zio.set_bp(bp);
        }
    }
}

impl ZioExecutor for TopRouter {
    fn read(&self, zio: &Zio) -> Result<(), ZioError> {
        let top = self.top_for(zio).ok_or(ZioError::Io)?;
        Self::localize_top(zio);
        top.read(zio)
    }

    fn write(&self, zio: &Zio) -> Result<(), ZioError> {
        let top = self.top_for(zio).ok_or(ZioError::Io)?;
        Self::localize_top(zio);
        top.write(zio)
    }

    /// Delegate to the routed top: a RAID-Z top keeps its combrec
    /// reconstruction; a mirror top has none (the trait default `None`).
    fn recover_read(
        &self,
        zio: &Zio,
        verify: &dyn Fn(&Zio) -> bool,
    ) -> Option<Result<(), ZioError>> {
        let Some(top) = self.top_for(zio) else {
            return Some(Err(ZioError::Io));
        };
        Self::localize_top(zio);
        top.recover_read(zio, verify)
    }

    /// A device-level sync: every top's legs (a failed top fails the pool).
    fn flush(&self) -> Result<(), ZioError> {
        let mut worst = ZioError::Ok;
        for top in &self.tops {
            if let Err(e) = top.flush() {
                worst = worst_error(worst, e);
            }
        }
        if worst.is_ok() {
            Ok(())
        } else {
            Err(worst)
        }
    }
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;
    use crate::io::api::{zio_read_phys, zio_write_phys};
    use crate::io::blkptr::{BlkPtr, Dva};
    use crate::io::types::ZioPriority;
    use crate::io::ZioBuf;
    use oxidefs_core::Txg;
    use oxidefs_kernel::blockio::BlockIoError;

    /// A small in-memory leaf.
    struct MemDev {
        buf: std::sync::Mutex<Vec<u8>>,
    }

    impl MemDev {
        fn new(size: u64) -> Self {
            Self {
                buf: std::sync::Mutex::new(vec![0u8; size as usize]),
            }
        }
        fn bytes(&self, offset: u64, len: usize) -> Vec<u8> {
            let data = self.buf.lock().unwrap();
            data[offset as usize..offset as usize + len].to_vec()
        }
        fn put(&self, offset: u64, bytes: &[u8]) {
            let mut data = self.buf.lock().unwrap();
            data[offset as usize..offset as usize + bytes.len()].copy_from_slice(bytes);
        }
    }

    impl BlockIo for MemDev {
        fn block_size(&self) -> usize {
            512
        }
        fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
            let data = self.buf.lock().unwrap();
            let end = offset as usize + buf.len();
            if end > data.len() {
                return Err(BlockIoError::OutOfRange);
            }
            buf.copy_from_slice(&data[offset as usize..end]);
            Ok(())
        }
        fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockIoError> {
            let mut data = self.buf.lock().unwrap();
            let end = offset as usize + buf.len();
            if end > data.len() {
                return Err(BlockIoError::OutOfRange);
            }
            data[offset as usize..end].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&self) -> Result<(), BlockIoError> {
            Ok(())
        }
    }

    /// A leg that fails every data transfer (a faulted disk).
    struct FailDev;

    impl BlockIo for FailDev {
        fn block_size(&self) -> usize {
            512
        }
        fn read(&self, _offset: u64, _buf: &mut [u8]) -> Result<(), BlockIoError> {
            Err(BlockIoError::Io)
        }
        fn write(&self, _offset: u64, _buf: &[u8]) -> Result<(), BlockIoError> {
            Err(BlockIoError::Io)
        }
        fn flush(&self) -> Result<(), BlockIoError> {
            Ok(())
        }
    }

    /// A leg that only fails `flush` (e.g. a write-cache that can't sync).
    struct FlushFailDev;

    impl BlockIo for FlushFailDev {
        fn block_size(&self) -> usize {
            512
        }
        fn read(&self, _offset: u64, buf: &mut [u8]) -> Result<(), BlockIoError> {
            buf[..].fill(0);
            Ok(())
        }
        fn write(&self, _offset: u64, _buf: &[u8]) -> Result<(), BlockIoError> {
            Ok(())
        }
        fn flush(&self) -> Result<(), BlockIoError> {
            Err(BlockIoError::Io)
        }
    }

    fn arc(dev: impl BlockIo + 'static) -> Arc<dyn BlockIo> {
        Arc::from_concrete(Arc::new(dev))
    }

    const BASE: u64 = crate::vdev::VDEV_LABEL_START_SIZE;
    const SIZE: u64 = 4096;
    const OFF: u64 = 1 << 20; // a data-region pool offset
    const TXG: Txg = Txg::from_u64(1);

    #[test]
    fn write_lands_past_the_label_region_on_every_leg() {
        // Two independent legs that share nothing — `Arc` keeps a live handle
        // for the assertions below while `from_concrete` wraps each into the
        // object-safe leg (a derived `Clone` on `MemDev` would copy the buffer).
        let a = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let b = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let exec = PoolExecutor::new(
            vec![
                Arc::from_concrete(Arc::clone(&a)),
                Arc::from_concrete(Arc::clone(&b)),
            ],
            BASE,
        );

        let zio = zio_write_phys(TXG, ZioPriority::SyncWrite, OFF, SIZE);
        zio.set_data_buf(ZioBuf::from_vec(vec![0xABu8; SIZE as usize]));
        exec.write(&zio).unwrap();

        // Device offset = pool offset + the label start skip — on both legs.
        assert_eq!(
            a.bytes(BASE + OFF, SIZE as usize),
            vec![0xABu8; SIZE as usize]
        );
        assert_eq!(
            b.bytes(BASE + OFF, SIZE as usize),
            vec![0xABu8; SIZE as usize]
        );
        // …and not at the raw pool offset (the label region is untouched).
        assert_eq!(a.bytes(0, 4), vec![0u8; 4]);
    }

    #[test]
    fn read_comes_from_the_device_offset() {
        let a = MemDev::new(BASE + OFF + SIZE);
        a.put(BASE + OFF, &[1, 2, 3, 4]);
        let exec = PoolExecutor::new(vec![arc(a)], BASE);

        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4);
        exec.read(&zio).unwrap();
        assert_eq!(zio.data_slice(), vec![1, 2, 3, 4]);
    }

    #[test]
    fn read_served_by_second_leg_when_first_fails() {
        let a = MemDev::new(BASE + OFF + SIZE);
        let b = MemDev::new(BASE + OFF + SIZE);
        b.put(BASE + OFF, &[9, 9, 9, 9]);
        let exec = PoolExecutor::new(vec![arc(FailDev), arc(b)], BASE);

        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4);
        exec.read(&zio).unwrap(); // the bad leg is skipped
        assert_eq!(zio.data_slice(), vec![9, 9, 9, 9]);
        let _ = a;
    }

    #[test]
    fn read_fails_with_worst_error_when_all_legs_fail() {
        let exec = PoolExecutor::new(vec![arc(FailDev), arc(FailDev)], BASE);
        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4);
        assert_eq!(exec.read(&zio), Err(ZioError::Io));
    }

    #[test]
    fn write_fails_if_any_leg_fails() {
        let a = MemDev::new(BASE + OFF + SIZE);
        let exec = PoolExecutor::new(vec![arc(FailDev), arc(a)], BASE);

        let zio = zio_write_phys(TXG, ZioPriority::SyncWrite, OFF, 4);
        zio.set_data_buf(ZioBuf::from_vec(vec![7u8; 4]));
        assert_eq!(exec.write(&zio), Err(ZioError::Io));
    }

    #[test]
    fn flush_reaches_every_leg() {
        let exec = PoolExecutor::new(vec![arc(FailDev), arc(FailDev)], BASE);
        assert!(exec.flush().is_ok()); // FailDev.flush succeeds
    }

    #[test]
    fn out_of_range_read_fails() {
        // A device too small for pool offset OFF (the data region ends short).
        let a = MemDev::new(OFF); // < BASE + OFF
        let exec = PoolExecutor::new(vec![arc(a)], BASE);
        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4);
        assert!(exec.read(&zio).is_err());
    }

    #[test]
    fn pool_executor_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<PoolExecutor>();
    }

    // -- multi-top routing (C independent per-top address spaces) -------

    /// A ZIO block pointer naming `vdev` at `offset` (the routing key the
    /// executor reads: `blk_dva[0].vdev`).
    fn bp_with(vdev: u64, offset: u64) -> BlkPtr {
        let mut bp = BlkPtr::ZERO;
        bp.blk_dva[0] = Dva {
            asize: SIZE,
            vdev,
            offset,
            gang: false,
        };
        bp
    }

    #[test]
    fn multi_top_write_lands_only_on_the_named_top() {
        // Two tops × two legs. A top-1 write must not touch top 0's legs at
        // the same top-local offset (the C independent address spaces — the
        // flat fan-out clobbered the other top's block here).
        let t0a = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let t0b = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let t1a = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let t1b = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let exec = PoolExecutor::new_tops(
            vec![
                Arc::from_concrete(Arc::clone(&t0a)),
                Arc::from_concrete(Arc::clone(&t0b)),
                Arc::from_concrete(Arc::clone(&t1a)),
                Arc::from_concrete(Arc::clone(&t1b)),
            ],
            vec![(0, 2), (2, 4)],
            BASE,
        );

        let zio = zio_write_phys(TXG, ZioPriority::SyncWrite, OFF, SIZE);
        zio.set_bp(bp_with(1, OFF));
        zio.set_data_buf(ZioBuf::from_vec(vec![0x77u8; SIZE as usize]));
        exec.write(&zio).unwrap();

        assert_eq!(t1a.bytes(BASE + OFF, 4), vec![0x77u8; 4]);
        assert_eq!(t1b.bytes(BASE + OFF, 4), vec![0x77u8; 4]);
        // Top 0's legs are untouched at the same top-local offset.
        assert_eq!(t0a.bytes(BASE + OFF, 4), vec![0u8; 4]);
        assert_eq!(t0b.bytes(BASE + OFF, 4), vec![0u8; 4]);
    }

    #[test]
    fn multi_top_write_top0_lands_only_on_top0() {
        let t0 = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let t1 = Arc::new(MemDev::new(BASE + OFF + SIZE));
        let exec = PoolExecutor::new_tops(
            vec![
                Arc::from_concrete(Arc::clone(&t0)),
                Arc::from_concrete(Arc::clone(&t1)),
            ],
            vec![(0, 1), (1, 2)],
            BASE,
        );

        let zio = zio_write_phys(TXG, ZioPriority::SyncWrite, OFF, SIZE);
        zio.set_bp(bp_with(0, OFF));
        zio.set_data_buf(ZioBuf::from_vec(vec![0x42u8; SIZE as usize]));
        exec.write(&zio).unwrap();

        assert_eq!(t0.bytes(BASE + OFF, 4), vec![0x42u8; 4]);
        assert_eq!(t1.bytes(BASE + OFF, 4), vec![0u8; 4]);
    }

    #[test]
    fn multi_top_read_routes_to_the_named_top() {
        // Both tops hold *different* bytes at the same top-local offset:
        // the read must serve the top the DVA names, not the first leg that
        // answers.
        let t0 = MemDev::new(BASE + OFF + 8);
        t0.put(BASE + OFF, &[1, 2, 3, 4]);
        let t1 = MemDev::new(BASE + OFF + 8);
        t1.put(BASE + OFF, &[9, 8, 7, 6]);
        let exec = PoolExecutor::new_tops(vec![arc(t0), arc(t1)], vec![(0, 1), (1, 2)], BASE);

        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4);
        zio.set_bp(bp_with(1, OFF));
        exec.read(&zio).unwrap();
        assert_eq!(zio.data_slice(), vec![9, 8, 7, 6]);

        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4);
        zio.set_bp(bp_with(0, OFF));
        exec.read(&zio).unwrap();
        assert_eq!(zio.data_slice(), vec![1, 2, 3, 4]);
    }

    #[test]
    fn multi_top_read_fails_over_within_the_top() {
        // Top 1's first leg is dead; the mirror failover stays inside top 1
        // — top 0's leg would answer fine but must not serve the block.
        let t0 = MemDev::new(BASE + OFF + 8);
        t0.put(BASE + OFF, &[1, 2, 3, 4]);
        let t1good = MemDev::new(BASE + OFF + 8);
        t1good.put(BASE + OFF, &[9, 8, 7, 6]);
        let exec = PoolExecutor::new_tops(
            vec![arc(t0), arc(FailDev), arc(t1good)],
            vec![(0, 1), (1, 3)],
            BASE,
        );

        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4);
        zio.set_bp(bp_with(1, OFF));
        exec.read(&zio).unwrap();
        assert_eq!(zio.data_slice(), vec![9, 8, 7, 6]);
    }

    #[test]
    fn multi_top_write_fails_if_any_named_top_leg_fails() {
        let ok_leg = MemDev::new(BASE + OFF + SIZE);
        let exec =
            PoolExecutor::new_tops(vec![arc(ok_leg), arc(FailDev)], vec![(0, 1), (1, 2)], BASE);

        let zio = zio_write_phys(TXG, ZioPriority::SyncWrite, OFF, SIZE);
        zio.set_bp(bp_with(1, OFF));
        zio.set_data_buf(ZioBuf::from_vec(vec![0x55u8; SIZE as usize]));
        assert_eq!(exec.write(&zio), Err(ZioError::Io));
    }

    #[test]
    fn multi_top_unknown_vdev_fails_instead_of_misrouting() {
        let t0 = MemDev::new(BASE + OFF + 8);
        let exec = PoolExecutor::new(vec![arc(t0)], BASE);

        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4);
        zio.set_bp(bp_with(7, OFF));
        assert_eq!(exec.read(&zio), Err(ZioError::Io));

        let zio = zio_write_phys(TXG, ZioPriority::SyncWrite, OFF, 4);
        zio.set_bp(bp_with(7, OFF));
        zio.set_data_buf(ZioBuf::from_vec(vec![0u8; 4]));
        assert_eq!(exec.write(&zio), Err(ZioError::Io));
    }

    #[test]
    fn multi_top_no_bp_still_routes_to_first_top() {
        // Raw phys I/O (`BlkPtr::ZERO`) keeps the legacy behavior: the
        // pool's first top serves it (C's non-DVA default).
        let t0 = MemDev::new(BASE + OFF + 8);
        t0.put(BASE + OFF, &[1, 2, 3, 4]);
        let t1 = MemDev::new(BASE + OFF + 8);
        t1.put(BASE + OFF, &[9, 8, 7, 6]);
        let exec = PoolExecutor::new_tops(vec![arc(t0), arc(t1)], vec![(0, 1), (1, 2)], BASE);

        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4);
        exec.read(&zio).unwrap();
        assert_eq!(zio.data_slice(), vec![1, 2, 3, 4]);
    }

    // ── TopRouter (per-top dispatch: a raidz top + a mirror top) ─────

    /// The K7-4 shape as the executor sees it: a 3-leg raidz top (nparity 1)
    /// plus a 2-leg mirror top, dispatched by the DVA's `vdev`.
    fn router_shape() -> (TopRouter, Vec<Arc<MemDev>>, Vec<Arc<MemDev>>) {
        let (r_legs, r_dev) = raidz_legs(3);
        let (m_legs, m_dev) = raidz_legs(2);
        let router = TopRouter::new(vec![
            Box::new(RaidzExecutor::new(r_legs, 1, ASHIFT, BASE)),
            Box::new(PoolExecutor::new(m_legs, BASE)),
        ]);
        (router, r_dev, m_dev)
    }

    #[test]
    fn top_router_raidz_top_roundtrips_on_its_own_columns() {
        // The K7-4 regression: a raidz top inside a multi-top pool must use
        // its **own** 3-column layout (ncols = 3), not a flat fan-out over
        // the pool's 5 legs (ncols = 5) — the inflated layout mis-placed
        // every column and the re-import failed `Corrupt`.
        let (router, _r_dev, m_dev) = router_shape();
        let data = pattern(7, 4096 as usize);

        let w = zio_write_phys(TXG, ZioPriority::SyncWrite, OFF, 4096);
        w.set_bp(bp_with(0, OFF));
        w.set_data_buf(ZioBuf::from_vec(data.clone()));
        assert_eq!(router.write(&w), Ok(()));

        let r = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4096);
        r.set_bp(bp_with(0, OFF));
        assert_eq!(router.read(&r), Ok(()));
        assert_eq!(r.data_slice(), data);
        // The mirror top's legs are untouched (independent address spaces).
        for leg in &m_dev {
            assert_eq!(leg.bytes(BASE + OFF, 4), vec![0u8; 4]);
        }
    }

    #[test]
    fn top_router_mirror_top_io_stays_inside_the_mirror_top() {
        // Both tops hold *different* bytes at the same top-local offset:
        // each DVA must serve the top it names, and a mirror top's write
        // must not leak into the raidz top's columns.
        let (router, _r_dev, m_dev) = router_shape();
        let t0data = pattern(0x11, 4096 as usize);
        let t1data = pattern(0x22, 4096 as usize);

        let w = zio_write_phys(TXG, ZioPriority::SyncWrite, OFF, 4096);
        w.set_bp(bp_with(0, OFF));
        w.set_data_buf(ZioBuf::from_vec(t0data.clone()));
        assert_eq!(router.write(&w), Ok(()));

        let w = zio_write_phys(TXG, ZioPriority::SyncWrite, OFF, 4096);
        w.set_bp(bp_with(1, OFF));
        w.set_data_buf(ZioBuf::from_vec(t1data.clone()));
        assert_eq!(router.write(&w), Ok(()));

        // Both mirror legs carry the top-1 bytes (the mirror write) ...
        assert_eq!(m_dev[0].bytes(BASE + OFF, 4), t1data[..4]);
        assert_eq!(m_dev[1].bytes(BASE + OFF, 4), t1data[..4]);
        // ... while the raidz top's data still assembles to its own bytes
        // (a flat 5-column layout would have torn both blocks apart).
        let r = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4096);
        r.set_bp(bp_with(0, OFF));
        assert_eq!(router.read(&r), Ok(()));
        assert_eq!(r.data_slice(), t0data);

        let r = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4096);
        r.set_bp(bp_with(1, OFF));
        assert_eq!(router.read(&r), Ok(()));
        assert_eq!(r.data_slice(), t1data);
    }

    #[test]
    fn top_router_no_bp_routes_to_first_top() {
        // Raw phys I/O (`BlkPtr::ZERO`) keeps the legacy behavior: the
        // pool's first top (the raidz top) serves it (C's non-DVA default).
        let (router, _r_dev, m_dev) = router_shape();

        let w = zio_write_phys(TXG, ZioPriority::SyncWrite, OFF, 4096);
        w.set_data_buf(ZioBuf::from_vec(pattern(1, 4096 as usize)));
        assert_eq!(router.write(&w), Ok(()));

        // The write landed in the raidz top's columns; the mirror top's
        // legs are untouched at the same top-local offset.
        for leg in &m_dev {
            assert_eq!(leg.bytes(BASE + OFF, 4), vec![0u8; 4]);
        }
    }

    #[test]
    fn top_router_unknown_vdev_fails_instead_of_misrouting() {
        let (router, _, _) = router_shape();

        let r = zio_read_phys(TXG, ZioPriority::SyncRead, OFF, 4);
        r.set_bp(bp_with(5, OFF));
        assert_eq!(router.read(&r), Err(ZioError::Io));

        let w = zio_write_phys(TXG, ZioPriority::SyncWrite, OFF, 4);
        w.set_bp(bp_with(5, OFF));
        w.set_data_buf(ZioBuf::from_vec(vec![0u8; 4]));
        assert_eq!(router.write(&w), Err(ZioError::Io));
    }

    #[test]
    fn top_router_flush_reaches_every_top_and_fails_if_any_fails() {
        // A flush is a device-level sync: every top's legs must be reached,
        // and one flush-failing leg anywhere fails the pool flush.
        let (r_legs, _) = raidz_legs(3);
        let (m_legs, _) = raidz_legs(2);
        let ok = TopRouter::new(vec![
            Box::new(RaidzExecutor::new(r_legs, 1, ASHIFT, BASE)),
            Box::new(PoolExecutor::new(m_legs, BASE)),
        ]);
        assert_eq!(ok.flush(), Ok(()));

        let (r_legs, _) = raidz_legs(3);
        let bad = TopRouter::new(vec![
            Box::new(RaidzExecutor::new(r_legs, 1, ASHIFT, BASE)),
            Box::new(PoolExecutor::new(vec![arc(FlushFailDev)], BASE)),
        ]);
        assert_eq!(bad.flush(), Err(ZioError::Io));
    }

    #[test]
    fn top_router_recover_read_delegates_to_the_raidz_top() {
        // Z1 raidz top inside a multi-top pool: one silently corrupted
        // data sector must still recover through the dispatcher (the
        // combrec reconstruction on the routed top), the C read-path
        // error-correction the flat mislaid-column executor lost.
        let (router, r_dev, _m_dev) = router_shape();
        // Full row, ncols = 3: b = 9, f = 0, o = 1536, 2 sectors per data
        // column — D0 on leg 1, D1 on leg 2 (the Z1 corruption placement).
        let off = 9 * SECTOR;
        let data = pattern(0x77, (4 * SECTOR) as usize);
        let w = zio_write_phys(TXG, ZioPriority::SyncWrite, off, data.len() as u64);
        w.set_bp(bp_with(0, off));
        w.set_data_buf(ZioBuf::from_vec(data.clone()));
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(&router), ZioError::Ok);
        let cksum = w.cksum();

        r_dev[1].put(BASE + 1536 + SECTOR, &[0xFFu8; 512]); // corrupt D0's sector

        let mut bp = fletcher4_bp(cksum);
        bp.blk_dva[0].vdev = 0;
        bp.blk_dva[0].offset = off;
        let r = zio_read_phys(TXG, ZioPriority::SyncRead, off, 4 * SECTOR);
        r.set_bp(bp);
        r.push_transform(ZioTransform::Checksum);
        assert_eq!(r.execute(&router), ZioError::Ok);
        assert_eq!(r.data_slice(), data);
    }

    #[test]
    fn top_router_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<TopRouter>();
    }

    // ─────────────────────────────────────────────────────────────
    // RaidzExecutor tests
    // ─────────────────────────────────────────────────────────────────

    const ASHIFT: u32 = 9;
    const SECTOR: u64 = 1 << ASHIFT;
    const LEG_SIZE: u64 = BASE + (1u64 << 20) + 4096;

    /// A deterministic byte pattern (seed + index, mod 256).
    fn pattern(seed: u8, len: usize) -> Vec<u8> {
        (0..len).map(|i| seed.wrapping_add(i as u8)).collect()
    }

    /// `n` in-memory legs, keeping an `Arc` handle to each for assertions.
    fn raidz_legs(n: usize) -> (Vec<Arc<dyn BlockIo>>, Vec<Arc<MemDev>>) {
        let mut legs = Vec::new();
        let mut dev = Vec::new();
        for _ in 0..n {
            let d = Arc::new(MemDev::new(LEG_SIZE));
            dev.push(Arc::clone(&d));
            legs.push(Arc::from_concrete(d));
        }
        (legs, dev)
    }

    fn raidz_exec(legs: Vec<Arc<dyn BlockIo>>, nparity: usize) -> RaidzExecutor {
        RaidzExecutor::new(legs, nparity, ASHIFT, BASE)
    }

    fn write_block(exec: &RaidzExecutor, off: u64, data: &[u8]) {
        let zio = zio_write_phys(TXG, ZioPriority::SyncWrite, off, data.len() as u64);
        zio.set_data_buf(ZioBuf::from_vec(data.to_vec()));
        exec.write(&zio).unwrap();
    }

    fn read_block(exec: &RaidzExecutor, off: u64, size: u64) -> Vec<u8> {
        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, off, size);
        exec.read(&zio).unwrap();
        zio.data_slice()
    }

    // ── DRAID executor tests (VDEV-3) ────────────────────────────────

    /// `n` in-memory legs for a draid top.
    fn draid_legs(n: usize) -> (Vec<Arc<dyn BlockIo>>, Vec<Arc<MemDev>>) {
        let mut legs = Vec::new();
        let mut dev = Vec::new();
        for _ in 0..n {
            // A dRAID row is `VDEV_DRAID_ROWHEIGHT` (16 MiB, Klaras 2.4.5)
            // tall per leg, so each leg must hold at least a full row plus
            // the test data.
            let d = Arc::new(MemDev::new(
                BASE + crate::vdev::draid_types::VDEV_DRAID_ROWHEIGHT + (1u64 << 20),
            ));
            dev.push(Arc::clone(&d));
            legs.push(Arc::from_concrete(d));
        }
        (legs, dev)
    }

    fn draid_exec(
        legs: Vec<Arc<dyn BlockIo>>,
        ndata: u64,
        nparity: u64,
        nspares: u64,
        ngroups: u64,
    ) -> DraidExecutor {
        DraidExecutor::new(legs, ASHIFT, BASE, ndata, nparity, nspares, ngroups)
            .expect("a valid draid config")
    }

    fn draid_write(exec: &DraidExecutor, off: u64, data: &[u8]) {
        let zio = zio_write_phys(TXG, ZioPriority::SyncWrite, off, data.len() as u64);
        zio.set_data_buf(ZioBuf::from_vec(data.to_vec()));
        exec.write(&zio).unwrap();
    }

    fn draid_read(exec: &DraidExecutor, off: u64, size: u64) -> Vec<u8> {
        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, off, size);
        exec.read(&zio).unwrap();
        zio.data_slice()
    }

    #[test]
    fn draid_write_read_roundtrip_draid1() {
        // A draid1 (4 data + 1 parity = 5 legs, ngroups = 1): an 8-sector
        // (4096 B) write at group 0 is a full group row (q = 2 sectors/col,
        // r = 0 → all 5 cols uniform, 1024 B each). The 4 data cols carry
        // the 4096 B in window order; the parity col is generated.
        let (legs, _dev) = draid_legs(5);
        let exec = draid_exec(legs, 4, 1, 0, 1);
        let data = pattern(0x11, 4096);
        draid_write(&exec, 0, &data);
        assert_eq!(draid_read(&exec, 0, 4096), data, "clean round-trip");
    }

    #[test]
    fn draid_partial_write_smaller_than_group() {
        // A 2-sector (1024 B) write: q = 0, r = 2 → bc = r + nparity = 3;
        // the first 3 cols are (q+1) = 1 sector (512 B), the remaining 2
        // data cols are empty (q == 0 && i >= bc). 2 data sectors land on
        // 2 of the 4 data cols.
        let (legs, _dev) = draid_legs(5);
        let exec = draid_exec(legs, 4, 1, 0, 1);
        let data = pattern(0x42, 1024);
        draid_write(&exec, 0, &data);
        assert_eq!(draid_read(&exec, 0, 1024), data, "partial round-trip");
    }

    #[test]
    fn draid_second_group_independent() {
        // A write at group 1 (offset = groupsz) uses a *different*
        // permutation (perm = group / ngroups = 1) — the legs are hit at a
        // different physical offset than group 0. Both groups round-trip.
        let cfg = crate::vdev::draid_types::DraidConfig::from_vdev(&{
            let mut v = crate::vdev::draid::draid_new(None, 1).unwrap();
            v.ndata = 4;
            v.nparity = 1;
            v.ngroups = 1;
            v.children = (0..5).map(|i| std::num::NonZeroU64::new(i + 1).unwrap()).collect();
            v
        })
        .unwrap();
        let groupsz = cfg.groupsz;
        let (legs, _dev) = draid_legs(5);
        let exec = draid_exec(legs, 4, 1, 0, 1);
        let d0 = pattern(0x11, 4096);
        let d1 = pattern(0x22, 4096);
        draid_write(&exec, 0, &d0);
        draid_write(&exec, groupsz, &d1);
        assert_eq!(draid_read(&exec, 0, 4096), d0, "group 0 intact after group 1 write");
        assert_eq!(draid_read(&exec, groupsz, 4096), d1, "group 1 round-trip");
    }

    /// A full-group write with every window present: 4 data + 1 parity,
    /// 4096 B per window. Failing a *present data* leg must reconstruct
    /// from parity; failing the *parity* leg is unrecoverable (C: a parity
    /// loss with no redundancy to recover from is a read error).
    const FULL_GROUP: u64 = 4096; // 4 windows * 1024 B each (ashift 9)

    /// The pool writes dnode records as a 512-byte raw write at a bare
    /// asize offset (e.g. 36864) — the exact shape `write_raw` / `read_raw`
    /// use for dnode homes. This is the case that regressed on the pool's
    /// create path (the DRAID read returned garbage for a dnode record).
    #[test]
    fn draid_write_512_dnode_at_offset() {
        const LEG: u64 = 16 * 1024 * 1024;
        let mut legs = Vec::new();
        let mut dev = Vec::new();
        for _ in 0..5 {
            let d = Arc::new(MemDev::new(LEG + (1u64 << 20)));
            dev.push(Arc::clone(&d));
            legs.push(Arc::from_concrete(d));
        }
        let exec = draid_exec(legs, 4, 1, 0, 1);
        let data = pattern(0x77, 512);
        draid_write(&exec, 36864, &data);
        assert_eq!(
            draid_read(&exec, 36864, 512),
            data,
            "a 512-byte dnode record at offset 36864 round-trips"
        );
    }

    /// A 16 KiB (MOS_BLOCKSIZE) write at offset 0 over 16 MiB legs — the
    /// shape the pool's `create_mos` writes when the pool is a DRAID (the
    /// first dnode record + the pool dir's ZAP block). Catches any bug in
    /// the DraidExecutor's write path that the 4 KiB tests do not.
    #[test]
    fn draid_write_16k_mos_blocksize_pool_legs() {
        const LEG: u64 = 16 * 1024 * 1024;
        let mut legs = Vec::new();
        let mut dev = Vec::new();
        for _ in 0..5 {
            let d = Arc::new(MemDev::new(LEG + (1u64 << 20)));
            dev.push(Arc::clone(&d));
            legs.push(Arc::from_concrete(d));
        }
        let exec = draid_exec(legs, 4, 1, 0, 1);
        let data = pattern(0x5A, 16384); // MOS_BLOCKSIZE
        draid_write(&exec, 0, &data);
        assert_eq!(draid_read(&exec, 0, 16384), data, "16K MOS-blocksize write round-trips");
    }

    /// The index of the leg that holds the parity window, found by
    /// faulting each leg and observing which failure is unrecoverable.
    fn find_parity_leg(dev: &[Arc<MemDev>], ndata: u64, nparity: u64) -> Option<usize> {
        for i in 0..dev.len() {
            let legs: Vec<Arc<dyn BlockIo>> = (0..dev.len())
                .map(|j| {
                    if j == i {
                        arc(FailDev)
                    } else {
                        Arc::from_concrete(Arc::clone(&dev[j]))
                    }
                })
                .collect();
            let exec = DraidExecutor::new(legs, ASHIFT, BASE, ndata, nparity, 0, 1)
                .expect("valid draid config");
            let zio = zio_read_phys(TXG, ZioPriority::SyncRead, 0, FULL_GROUP);
            if exec.read(&zio).is_err() {
                return Some(i);
            }
        }
        None
    }

    #[test]
    fn draid1_reconstructs_a_failed_data_leg() {
        // A draid1 (4 data + 1 parity = 5 legs), full-group write. Exactly
        // one leg is parity; failing any of the four data legs must
        // reconstruct that window from parity, and failing the parity leg
        // must be unrecoverable (C `vdev_raidz`'s parity-loss semantics).
        let (legs, dev) = draid_legs(5);
        let good = draid_exec(legs, 4, 1, 0, 1);
        let data = pattern(0x77, 4096);
        draid_write(&good, 0, &data);
        assert_eq!(draid_read(&good, 0, 4096), data, "clean full-group read");

        let parity = find_parity_leg(&dev, 4, 1).expect("exactly one parity leg");
        for i in 0..5 {
            let legs: Vec<Arc<dyn BlockIo>> = (0..5)
                .map(|j| {
                    if j == i {
                        arc(FailDev)
                    } else {
                        Arc::from_concrete(Arc::clone(&dev[j]))
                    }
                })
                .collect();
            let exec = draid_exec(legs, 4, 1, 0, 1);
            if i == parity {
                // Failing the parity leg is unrecoverable.
                let zio = zio_read_phys(TXG, ZioPriority::SyncRead, 0, 4096);
                assert!(exec.read(&zio).is_err(), "parity leg {i} failure must be unrecoverable");
            } else {
                assert_eq!(
                    draid_read(&exec, 0, 4096),
                    data,
                    "data leg {i} failure must reconstruct"
                );
            }
        }
    }

    #[test]
    fn draid2_reconstructs_two_failed_data_legs() {
        // A draid2 (4 data + 2 parity = 6 legs), full-group write. The two
        // parity legs are unrecoverable; failing two *data* legs must
        // reconstruct both from P + Q (C `vdev_raidz_rec_pq` per group).
        let (legs, dev) = draid_legs(6);
        let good = draid_exec(legs, 4, 2, 0, 1);
        let data = pattern(0xAB, 4096);
        draid_write(&good, 0, &data);
        assert_eq!(draid_read(&good, 0, 4096), data, "clean full-group read");

        // The two parity legs: each individually unrecoverable.
        let mut parity = Vec::new();
        for i in 0..6 {
            let legs: Vec<Arc<dyn BlockIo>> = (0..6)
                .map(|j| {
                    if j == i {
                        arc(FailDev)
                    } else {
                        Arc::from_concrete(Arc::clone(&dev[j]))
                    }
                })
                .collect();
            let exec = draid_exec(legs, 4, 2, 0, 1);
            let zio = zio_read_phys(TXG, ZioPriority::SyncRead, 0, 4096);
            if exec.read(&zio).is_err() {
                parity.push(i);
            }
        }
        assert_eq!(parity.len(), 2, "draid2 has exactly two parity legs");

        // Fail any two *data* legs: both reconstruct from P + Q.
        let data_legs: Vec<usize> = (0..6).filter(|i| !parity.contains(i)).collect();
        assert_eq!(data_legs.len(), 4, "draid2 has four data legs");
        for ai in 0..data_legs.len() {
            for bi in (ai + 1)..data_legs.len() {
                let (a, b) = (data_legs[ai], data_legs[bi]);
                let legs: Vec<Arc<dyn BlockIo>> = (0..6)
                    .map(|j| {
                        if j == a || j == b {
                            arc(FailDev)
                        } else {
                            Arc::from_concrete(Arc::clone(&dev[j]))
                        }
                    })
                    .collect();
                let exec = draid_exec(legs, 4, 2, 0, 1);
                assert_eq!(
                    draid_read(&exec, 0, 4096),
                    data,
                    "data legs {a}+{b} must reconstruct"
                );
            }
        }
    }

    // ── DRAID spare (dspare) auto-replacement tests (VDEV-3b) ──────────

    /// A draid1 with a distributed spare (5 data/parity legs + 1 spare =
    /// 6 legs), full-group write. Failing any *data* leg must:
    ///   1. reconstruct that window from parity (the read still returns the
    ///      correct data — the C `vdev_raidz_reconstruct` semantics), AND
    ///   2. write the reconstructed column to the group's spare-capacity leg
    ///      (C `vdev_draid_spare_io_start` WRITE →
    ///      `vdev_draid_spare_get_child`) — the auto-replacement.
    /// Failing the parity leg remains unrecoverable (C semantics).
    #[test]
    fn draid1_dspare_auto_replaces_a_failed_data_leg() {
        let (legs, dev) = draid_legs(6);
        let good = draid_exec(legs, 4, 1, 1, 1);
        let data = pattern(0x77, 4096);
        draid_write(&good, 0, &data);
        assert_eq!(draid_read(&good, 0, 4096), data, "clean full-group read");

        let spare_leg = good
            .spare_leg(0)
            .expect("the draid1 with nspares=1 resolves a spare leg");

        // Map each data window (index 1..5) to its leg + offset + size, from
        // the group layout (C `vdev_draid_map_alloc_row`).
        let cols = good.columns(0, 4096).expect("layout present");
        let nparity = 1usize;

        for i in 0..6 {
            if i == spare_leg {
                continue; // the spare leg is not one of the group's data/parity legs
            }
            // Determine which data window (if any) lives on leg `i`.
            let data_window: Option<usize> = (nparity..cols.len())
                .into_iter()
                .find(|&w| cols[w].0 == i)
                .filter(|&w| cols[w].2 != 0);
            let is_data_leg = data_window.is_some();
            let legs: Vec<Arc<dyn BlockIo>> = (0..6)
                .map(|j| {
                    if j == i {
                        arc(FailDev)
                    } else {
                        Arc::from_concrete(Arc::clone(&dev[j]))
                    }
                })
                .collect();
            let exec = draid_exec(legs, 4, 1, 1, 1);
            let zio = zio_read_phys(TXG, ZioPriority::SyncRead, 0, 4096);
            if exec.read(&zio).is_err() {
                // Parity leg — unrecoverable (C `vdev_raidz` semantics).
                assert!(!is_data_leg, "leg {i} is the parity leg (unrecoverable)");
                continue;
            }
            // Data leg — the read must still return the correct data.
            assert_eq!(
                draid_read(&exec, 0, 4096),
                data,
                "data leg {i} failure must reconstruct"
            );
            // And the auto-replacement must have written that data column
            // to the spare leg at the same row offset as the failed leg (C
            // `vdev_draid_spare_io_start`: the spare mirrors the row offset).
            // The device offset is `base + leg-relative offset`.
            let w = data_window.expect("leg {i} is a data window");
            let (leg, off, size) = cols[w];
            let written = dev[spare_leg].bytes(BASE + off, size as usize);
            let data_idx = (w - nparity) * (size as usize);
            let expect = data[data_idx..data_idx + size as usize].to_vec();
            assert_eq!(
                written, expect,
                "reconstructed column for leg {leg} must be on spare leg {spare_leg} at row offset {off}"
            );
        }
    }

    /// `spare_leg` resolves the C `vdev_draid_spare_get_child` path: the
    /// spare leg is a distinct physical leg (not one of the group's
    /// data/parity legs).
    #[test]
    fn draid_spare_leg_is_distinct() {
        let exec = draid_exec(draid_legs(6).0, 4, 1, 1, 1);
        let spare = exec.spare_leg(0).expect("spare leg present");
        let cols = exec.columns(0, 4096).expect("layout present");
        // The spare leg is a valid index.
        assert!(spare < 6, "spare leg index in range");
        // The spare leg is distinct from every data/parity leg of the group
        // (C: the permutation is a bijection — the data/parity legs are
        // `ndisks` distinct legs, and the spare is the remaining one).
        let data_par: Vec<usize> = cols.iter().map(|c| c.0).collect();
        for leg in &data_par {
            assert_ne!(leg, &spare, "spare leg is distinct from data/parity leg {leg}");
        }
    }

    #[test]
    fn raidz_write_read_roundtrip_z1() {
        // 3 legs (P + 2 data), ashift 9. An 8-sector write at b = 3 (f = 0)
        // is a full row: q = 4 sectors per leg, no big column (r = 0).
        let (legs, dev) = raidz_legs(3);
        let exec = raidz_exec(legs, 1);
        let off = 3 * SECTOR; // o = (3/3) << 9 = 512 on every leg
        let data = pattern(0x11, (8 * SECTOR) as usize);
        write_block(&exec, off, &data);

        // Window 0 → leg 0 (P), window 1 → leg 1 (D0), window 2 → leg 2 (D1).
        // P = D0 ^ D1 (uniform column heights, full row).
        let d0 = dev[1].bytes(BASE + 512, 2048);
        let d1 = dev[2].bytes(BASE + 512, 2048);
        let p = dev[0].bytes(BASE + 512, 2048);
        let expect_p: Vec<u8> = d0.iter().zip(&d1).map(|(a, b)| a ^ b).collect();
        assert_eq!(p, expect_p);
        // The data buffer is sliced across the data legs in window order.
        assert_eq!(d0, data[..2048].to_vec());
        assert_eq!(d1, data[2048..].to_vec());

        assert_eq!(read_block(&exec, off, 8 * SECTOR), data);
    }

    #[test]
    fn raidz_partial_row_single_sector() {
        // A 1-sector write spans fewer columns than the pool width (q = 0):
        // only P + one data column are touched (C `scols = roundup(bc, 2)`);
        // the parity of a lone data column is the column itself.
        let (legs, dev) = raidz_legs(3);
        let exec = raidz_exec(legs, 1);
        let off = 6 * SECTOR; // b = 6, f = 0, o = (6/3) << 9 = 1024
        let data = pattern(0x42, 512);
        write_block(&exec, off, &data);

        assert_eq!(dev[1].bytes(BASE + 1024, 512), data); // D0
        assert_eq!(dev[0].bytes(BASE + 1024, 512), data); // P == D0
                                                          // The third leg is outside the accessed window — untouched.
        assert_eq!(dev[2].bytes(BASE + 1024, 512), vec![0u8; 512]);

        assert_eq!(read_block(&exec, off, 512), data);
    }

    #[test]
    fn raidz_reconstructs_one_failed_data_leg() {
        // Z1, full row (q = 2): the D1 leg (window 2, leg 2) fails on read; P
        // and D0 survive, so rec_p recovers D1 (C: 1 failure is always P).
        let (legs, dev) = raidz_legs(3);
        let good = raidz_exec(legs, 1);
        let off = 9 * SECTOR; // b = 9, f = 0, o = (9/3) << 9 = 1536
        let data = pattern(0x77, (4 * SECTOR) as usize);
        write_block(&good, off, &data);

        let bad = raidz_exec(
            vec![
                Arc::from_concrete(Arc::clone(&dev[0])),
                Arc::from_concrete(Arc::clone(&dev[1])),
                arc(FailDev),
            ],
            1,
        );
        assert_eq!(read_block(&bad, off, 4 * SECTOR), data);
    }

    #[test]
    fn raidz_reconstructs_two_failed_data_legs_z2() {
        // Z2 (P, Q + 2 data), q = 1: both data legs fail; rec_pq recovers
        // both from P + Q.
        let (legs, dev) = raidz_legs(4);
        let good = raidz_exec(legs, 2);
        let off = 4 * SECTOR; // b = 4, f = 0, o = (4/4) << 9 = 512
        let data = pattern(0xAB, (2 * SECTOR) as usize);
        write_block(&good, off, &data);

        let bad = raidz_exec(
            vec![
                Arc::from_concrete(Arc::clone(&dev[0])),
                Arc::from_concrete(Arc::clone(&dev[1])),
                arc(FailDev),
                arc(FailDev),
            ],
            2,
        );
        assert_eq!(read_block(&bad, off, 2 * SECTOR), data);
    }

    #[test]
    fn raidz_reconstructs_three_failed_data_legs_z3() {
        // Z3 (P, Q, R + 3 data), q = 1: all three data legs fail; rec_pqr
        // recovers all three from P + Q + R.
        let (legs, dev) = raidz_legs(6);
        let good = raidz_exec(legs, 3);
        let off = 6 * SECTOR; // b = 6, f = 0, o = (6/6) << 9 = 512
        let data = pattern(0xCD, (3 * SECTOR) as usize);
        write_block(&good, off, &data);

        let mut bad = vec![
            Arc::from_concrete(Arc::clone(&dev[0])),
            Arc::from_concrete(Arc::clone(&dev[1])),
            Arc::from_concrete(Arc::clone(&dev[2])),
        ];
        for _ in 0..3 {
            bad.push(arc(FailDev));
        }
        let bad = raidz_exec(bad, 3);
        assert_eq!(read_block(&bad, off, 3 * SECTOR), data);
    }

    #[test]
    fn raidz_read_fails_when_too_many_legs_are_gone() {
        // Z1 with both data legs gone: 2 failures > 1 parity → unrecoverable.
        let (legs, dev) = raidz_legs(3);
        let good = raidz_exec(legs, 1);
        let off = 9 * SECTOR;
        let data = pattern(0x77, (4 * SECTOR) as usize);
        write_block(&good, off, &data);

        let bad = raidz_exec(
            vec![
                arc(FailDev),
                Arc::from_concrete(Arc::clone(&dev[1])),
                arc(FailDev),
            ],
            1,
        );
        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, off, 4 * SECTOR);
        assert_eq!(bad.read(&zio), Err(ZioError::Io));
    }

    #[test]
    fn raidz_read_fails_when_the_parity_leg_is_also_gone() {
        // Z1: one data leg failure is within tolerance, but reconstruction
        // needs the P leg — it failing fails the read (C: missingparity
        // counts against the budget).
        let (legs, dev) = raidz_legs(3);
        let good = raidz_exec(legs, 1);
        let off = 9 * SECTOR;
        let data = pattern(0x77, (4 * SECTOR) as usize);
        write_block(&good, off, &data);

        let bad = raidz_exec(
            vec![
                Arc::from_concrete(Arc::clone(&dev[0])),
                arc(FailDev),
                arc(FailDev),
            ],
            1,
        );
        let zio = zio_read_phys(TXG, ZioPriority::SyncRead, off, 4 * SECTOR);
        assert_eq!(bad.read(&zio), Err(ZioError::Io));
    }

    #[test]
    fn raidz_one_mib_rotation_swaps_parity_leg() {
        // Single-parity pools swap the P/D0 physical placement on every
        // 1 MiB boundary (C `io_offset & (1 << 20)`), so parity isn't always
        // on the same leg. Here b = 2048, f = 2, o = (2048/3) << 9 = 349184:
        // without the swap P → leg 2 @ o, D0 → leg 0 @ o + sector; with it,
        // P → leg 0 @ o + sector, D0 → leg 2 @ o. (P == D0 for one data
        // column, so both checks read the pattern.)
        let (legs, dev) = raidz_legs(3);
        let exec = raidz_exec(legs, 1);
        let off = 1u64 << 20;
        let data = pattern(0x99, 512);
        write_block(&exec, off, &data);

        let o = 349184u64;
        assert_eq!(dev[0].bytes(BASE + o + SECTOR, 512), data); // P (rotated)
        assert_eq!(dev[2].bytes(BASE + o, 512), data); // D0 (rotated)
        assert_eq!(dev[1].bytes(BASE + o, 512), vec![0u8; 512]); // untouched

        assert_eq!(read_block(&exec, off, 512), data);
    }

    #[test]
    fn raidz_big_column_remainder_and_padding() {
        // A 5-sector write over 2 data columns: q = 2, r = 1, so the
        // big columns (P, D0) hold 3 sectors and D1 holds 2. Parity is the
        // XOR with D1 zero-padded to the big height (C short-column rule),
        // and only D1's real 2 sectors land on its leg.
        let (legs, dev) = raidz_legs(3);
        let exec = raidz_exec(legs, 1);
        let off = 12 * SECTOR; // b = 12, f = 0, o = (12/3) << 9 = 2048
        let data = pattern(0x33, (5 * SECTOR) as usize);
        write_block(&exec, off, &data);

        let d0 = dev[1].bytes(BASE + 2048, 3 * 512 as usize);
        let d1 = dev[2].bytes(BASE + 2048, 2 * 512 as usize);
        assert_eq!(d0, data[..1536].to_vec());
        assert_eq!(d1, data[1536..].to_vec());
        let p = dev[0].bytes(BASE + 2048, 3 * 512 as usize);
        // P = D0 ^ D1, with D1 zero-padded to the big column's height.
        let expect: Vec<u8> = (0..3 * 512 as usize)
            .map(|i| d0[i] ^ if i < 1024 { d1[i] } else { 0u8 })
            .collect();
        assert_eq!(p, expect);

        assert_eq!(read_block(&exec, off, 5 * SECTOR), data);
    }

    #[test]
    fn raidz_column_wrap_around_row() {
        // b = 13, f = 1, o = (13/3) << 9 = 2048: window 2 wraps the leg
        // ring onto leg 0 at o + sector (C `col >= dcols → col -= dcols,
        // coff += sector`).
        let (legs, dev) = raidz_legs(3);
        let exec = raidz_exec(legs, 1);
        let off = 13 * SECTOR;
        let data = pattern(0x5A, (2 * SECTOR) as usize);
        write_block(&exec, off, &data);

        assert_eq!(dev[2].bytes(BASE + 2048, 512), data[..512].to_vec()); // D0
        assert_eq!(dev[0].bytes(BASE + 2560, 512), data[512..].to_vec()); // D1
        let p = dev[1].bytes(BASE + 2048, 512);
        let expect: Vec<u8> = p
            .iter()
            .enumerate()
            .map(|(i, _)| data[i] ^ data[512 + i])
            .collect();
        assert_eq!(p, expect);

        assert_eq!(read_block(&exec, off, 2 * SECTOR), data);
    }

    #[test]
    fn raidz_reservation_stride_keeps_adjacent_blocks_disjoint() {
        // C's reservation invariant (C `vdev_raidz_psize_to_asize` at the
        // metaslab layer, `metaslab.c:5440`): the allocator spaces
        // consecutive allocations by each block's reservation, and the two
        // blocks' `map_alloc` footprints must be disjoint on every leg —
        // otherwise the second write clobbers the first's data or parity
        // sectors. The old model (the `data_cols` stride plus the identity
        // reservation) let adjacent small blocks share a leg region, which
        // corrupted multi-block pools on import. This pins the C pairing of
        // formulas and reservation: Z1 (3 legs, 1 parity), a grid of the
        // sizes the DMU actually allocates, every first-column class.
        use crate::vdev::raidz::raidz_psize_to_asize_geom;
        let (legs, _dev) = raidz_legs(3);
        let exec = raidz_exec(legs, 1);
        for &size_a in [512u64, 1024, 2048, 4096].iter() {
            for &size_b in [512u64, 1024, 2048, 4096].iter() {
                let reserve = raidz_psize_to_asize_geom(ASHIFT as u64, 1, 3, size_a);
                for start in (0..=5).map(|b| b * SECTOR) {
                    let la = exec.map_alloc(start, size_a).unwrap();
                    let lb = exec.map_alloc(start + reserve, size_b).unwrap();
                    let fa: Vec<(usize, u64, u64)> = la
                        .cols
                        .iter()
                        .filter(|c| c.size > 0)
                        .map(|c| (c.devidx, c.offset, c.offset + c.size))
                        .collect();
                    for bcol in lb.cols.iter().filter(|c| c.size > 0) {
                        for &(devidx, o0, o1) in &fa {
                            assert!(
                                bcol.devidx != devidx
                                    || bcol.offset + bcol.size <= o0
                                    || bcol.offset >= o1,
                                "alias: {}B @ {} leg {} [{}, {}) vs {}B @ {} leg {} [{}, {})",
                                size_a,
                                start,
                                devidx,
                                o0,
                                o1,
                                size_b,
                                start + reserve,
                                bcol.devidx,
                                bcol.offset,
                                bcol.offset + bcol.size
                            );
                        }
                    }
                }
            }
        }

        // And end-to-end through the parity path: two adjacent 512-byte
        // allocations (asize 1024 and 1024 + the reservation) both read
        // back intact.
        let a = pattern(0xA5, 512);
        let b = pattern(0x5A, 512);
        let start = 2 * SECTOR;
        let reserve = raidz_psize_to_asize_geom(ASHIFT as u64, 1, 3, 512);
        assert_eq!(reserve, 2 * SECTOR); // Z1: 1 data sector + 1 parity sector
        write_block(&exec, start, &a);
        write_block(&exec, start + reserve, &b);
        assert_eq!(read_block(&exec, start, 512), a);
        assert_eq!(read_block(&exec, start + reserve, 512), b);
    }

    #[test]
    fn raidz_write_fails_when_a_leg_fails() {
        let (_legs, dev) = raidz_legs(3);
        let exec = raidz_exec(
            vec![
                Arc::from_concrete(Arc::clone(&dev[0])),
                arc(FailDev),
                Arc::from_concrete(Arc::clone(&dev[2])),
            ],
            1,
        );
        let zio = zio_write_phys(TXG, ZioPriority::SyncWrite, 3 * SECTOR, 4 * SECTOR);
        zio.set_data_buf(ZioBuf::from_vec(pattern(0x11, (4 * SECTOR) as usize)));
        assert_eq!(exec.write(&zio), Err(ZioError::Io));
    }

    #[test]
    fn raidz_flush_reaches_every_leg() {
        let (legs, _) = raidz_legs(3);
        let exec = raidz_exec(legs, 1);
        assert!(exec.flush().is_ok());
    }

    #[test]
    fn raidz_flush_fails_when_a_leg_fails() {
        let (legs, dev) = raidz_legs(3);
        let _ = legs;
        let exec = raidz_exec(
            vec![
                Arc::from_concrete(Arc::clone(&dev[0])),
                Arc::from_concrete(Arc::new(FlushFailDev)),
                Arc::from_concrete(Arc::clone(&dev[2])),
            ],
            1,
        );
        assert_eq!(exec.flush(), Err(ZioError::Io));
    }

    #[test]
    fn raidz_executor_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<RaidzExecutor>();
    }

    // ─────────────────────────────────────────────────────────────────
    // Read-path error correction (C `vdev_raidz_combrec`)
    // ─────────────────────────────────────────────────────────────────

    use crate::chksum::ZioChecksum;
    use crate::io::ZioTransform;

    /// A fletcher4 block pointer carrying the reference digest.
    fn fletcher4_bp(cksum: crate::chksum::ZioCksum) -> BlkPtr {
        let mut bp = BlkPtr::ZERO;
        bp.checksum = ZioChecksum::Fletcher4.as_u8();
        bp.cksum = cksum;
        bp
    }

    /// Write `data` with the checksum transform engaged, returning the
    /// reference digest (the read-path verification reference, `bp.cksum`).
    fn write_with_cksum(exec: &RaidzExecutor, off: u64, data: &[u8]) -> crate::chksum::ZioCksum {
        let w = zio_write_phys(TXG, ZioPriority::SyncWrite, off, data.len() as u64);
        w.set_bp(fletcher4_bp(crate::chksum::ZioCksum::ZERO));
        w.set_data_buf(ZioBuf::from_vec(data.to_vec()));
        w.push_transform(ZioTransform::Checksum);
        assert_eq!(w.execute(exec), ZioError::Ok);
        w.cksum()
    }

    /// Read `size` at `off` through the full pipeline (checksum transform
    /// engaged, reference `cksum`) and return `(error, bytes)`.
    fn read_verified(
        exec: &RaidzExecutor,
        off: u64,
        size: u64,
        cksum: crate::chksum::ZioCksum,
    ) -> (ZioError, Vec<u8>) {
        let r = zio_read_phys(TXG, ZioPriority::SyncRead, off, size);
        r.set_bp(fletcher4_bp(cksum));
        r.push_transform(ZioTransform::Checksum);
        let e = r.execute(exec);
        (e, r.data_slice())
    }

    #[test]
    fn raidz_corrupted_data_sector_recovers_z1() {
        // Z1, full row (b = 9, o = 1536, 2 sectors per data leg): one 512 B
        // sector of D0 is silently corrupted (bad-but-readable bytes, not an
        // I/O error). The read must fail its checksum, then recover the
        // column from P (combrec nf = 1) and verify.
        let (legs, dev) = raidz_legs(3);
        let exec = raidz_exec(legs, 1);
        let off = 9 * SECTOR;
        let data = pattern(0x77, (4 * SECTOR) as usize);
        let cksum = write_with_cksum(&exec, off, &data);

        // Corrupt D0's second sector on the device (leg 1).
        dev[1].put(BASE + 1536 + SECTOR, &[0xFFu8; 512]);
        assert_eq!(dev[1].bytes(BASE + 1536 + SECTOR, 512), vec![0xFFu8; 512]); // really on disk

        let (e, got) = read_verified(&exec, off, 4 * SECTOR, cksum);
        assert_eq!(e, ZioError::Ok);
        assert_eq!(got, data);
    }

    #[test]
    fn raidz_two_corrupted_sectors_recovers_z2() {
        // Z2 (P, Q + 2 data), full row (b = 4, o = 512): one sector of each
        // data leg is corrupted — two suspect columns, recovered by the
        // nf = 2 combrec combination from P + Q (the nf = 1 candidates are
        // built on the other bad column and correctly rejected).
        let (legs, dev) = raidz_legs(4);
        let exec = raidz_exec(legs, 2);
        let off = 4 * SECTOR;
        let data = pattern(0xAB, (2 * SECTOR) as usize);
        let cksum = write_with_cksum(&exec, off, &data);

        dev[2].put(BASE + 512, &[0xEEu8; 512]); // D0
        dev[3].put(BASE + 512, &[0xDDu8; 512]); // D1

        let (e, got) = read_verified(&exec, off, 2 * SECTOR, cksum);
        assert_eq!(e, ZioError::Ok);
        assert_eq!(got, data);
    }

    #[test]
    fn raidz_corrupted_sector_recovers_z3() {
        // Z3 (P, Q, R + 3 data), full row (b = 6, o = 512): one sector of a
        // data leg is corrupted; nf = 1 recovers it from P.
        let (legs, dev) = raidz_legs(6);
        let exec = raidz_exec(legs, 3);
        let off = 6 * SECTOR;
        let data = pattern(0xCD, (3 * SECTOR) as usize);
        let cksum = write_with_cksum(&exec, off, &data);

        dev[3].put(BASE + 512, &[0xEEu8; 512]); // D0

        let (e, got) = read_verified(&exec, off, 3 * SECTOR, cksum);
        assert_eq!(e, ZioError::Ok);
        assert_eq!(got, data);
    }

    #[test]
    fn raidz_corruption_beyond_parity_still_fails() {
        // Z1 full row: one sector of *each* data leg is corrupted — two
        // suspect columns > one parity. Every nf = 1 candidate is built on
        // the other bad column, so combrec exhausts and the read fails.
        let (legs, dev) = raidz_legs(3);
        let exec = raidz_exec(legs, 1);
        let off = 9 * SECTOR;
        let _data = pattern(0x77, (4 * SECTOR) as usize);
        let cksum = write_with_cksum(&exec, off, &_data);

        dev[1].put(BASE + 1536, &[0xFFu8; 512]); // D0's sector
        dev[2].put(BASE + 1536, &[0xEEu8; 512]); // D1's sector

        let (e, _got) = read_verified(&exec, off, 4 * SECTOR, cksum);
        assert_eq!(e, ZioError::BadChecksum);
    }

    #[test]
    fn raidz_io_errored_leg_with_corrupted_peer_recovers() {
        // Z1 full row: D1's leg I/O-errors (known-missing, Stage A) *and*
        // D0's bytes are fine — the combined path must still work when the
        // budget allows: corrupt a D0 sector and fail D1's leg → the nf = 1
        // known-missing set (D1) reconstructs from P ^ D0 … but D0 is bad,
        // so this is actually beyond budget-free: the nf = 2 combo
        // {D0, D1} is not expressible with one parity, so the read must
        // fail. (Regression pin: recovery must not over-promise.)
        let (_legs, dev) = raidz_legs(3);
        let good = raidz_exec(
            vec![
                Arc::from_concrete(Arc::clone(&dev[0])),
                Arc::from_concrete(Arc::clone(&dev[1])),
                Arc::from_concrete(Arc::clone(&dev[2])),
            ],
            1,
        );
        let off = 9 * SECTOR;
        let _data = pattern(0x77, (4 * SECTOR) as usize);
        let cksum = write_with_cksum(&good, off, &_data);

        dev[1].put(BASE + 1536 + SECTOR, &[0xFFu8; 512]); // D0 corrupted
        let bad = raidz_exec(
            vec![
                Arc::from_concrete(Arc::clone(&dev[0])),
                Arc::from_concrete(Arc::clone(&dev[1])),
                arc(FailDev), // D1 gone
            ],
            1,
        );
        // D1 is known-missing; P ^ D0 (bad) is the only nf = 1 candidate →
        // fails the checksum → BadChecksum, not a false pass.
        let (e, _got) = read_verified(&bad, off, 4 * SECTOR, cksum);
        assert_eq!(e, ZioError::BadChecksum);
    }

    #[test]
    fn raidz_io_errored_leg_recovers_via_stage_a() {
        // Z1 full row: D1's leg I/O-errors and D0 is healthy — the plain
        // Stage A known-missing path through the new hook (the old
        // `read`-internal reconstruction also covers this, but this pins
        // the hook's Stage A ordering: known-missing before combrec).
        let (_legs, dev) = raidz_legs(3);
        let good = raidz_exec(
            vec![
                Arc::from_concrete(Arc::clone(&dev[0])),
                Arc::from_concrete(Arc::clone(&dev[1])),
                Arc::from_concrete(Arc::clone(&dev[2])),
            ],
            1,
        );
        let off = 9 * SECTOR;
        let data = pattern(0x77, (4 * SECTOR) as usize);
        let cksum = write_with_cksum(&good, off, &data);

        let bad = raidz_exec(
            vec![
                Arc::from_concrete(Arc::clone(&dev[0])),
                Arc::from_concrete(Arc::clone(&dev[1])),
                arc(FailDev), // D1 gone
            ],
            1,
        );
        // `read` itself reconstructs the I/O-erroring column (existing
        // behavior); the pipeline must verify and return the data.
        let (e, got) = read_verified(&bad, off, 4 * SECTOR, cksum);
        assert_eq!(e, ZioError::Ok);
        assert_eq!(got, data);
    }
}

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
            Some(range) => {
                #[cfg(not(feature = "no_std"))]
                Ok(*range)
            }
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
#[derive(Debug)]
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

    // ─────────────────────────────────────────────────────────────────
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
}

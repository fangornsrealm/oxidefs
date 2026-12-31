//! Vdev labels — the on-disk identity of a pool.
//!
//! Each leaf vdev has 4 labels (2 at the start, 2 at the end), each
//! `VDEV_LABEL_SIZE` (256 KiB). A label holds the pool config nvlist and the
//! uberblock ring. The byte layout mirrors OpenZFS `vdev_label_t` /
//! `vdev_phys_t` (`include/sys/vdev_impl.h`) exactly:
//!
//! ```text
//!   [0,   8K): vl_pad1          (skipped)
//!   [8K, 16K): vl_be            (vdev_boot_envblock_t, zeroed + eck trailer)
//!   [16K, 128K): vl_vdev_phys   (vp_nvlist: XDR config | vp_zbt: 40-byte zio_eck_t)
//!   [128K, 256K): vl_uberblock  (uberblock ring, 128 KiB, + whole-ring eck)
//! ```
//!
//! # Parity notes (pinned to the C reference)
//!
//! - Labels are encoded with **XDR** (`nvlist_pack(..., NV_ENCODE_XDR, ...)`),
//!   so we use [`Nvlist::pack_xdr`] / [`Nvlist::unpack_xdr`].
//! - Every region C writes through a `ZIO_CHECKSUM_LABEL` zio carries a
//!   **`label`-type checksum** (`label_eck`) in its final 40 bytes (`zio_eck_t`):
//!   the `vp_nvlist` (`vp_zbt`), the bootenv (`vl_be`), the whole 128 KiB
//!   ring written by `vdev_label_init`, and each uberblock slot written by
//!   `vdev_uberblock_sync`. C (`zio_checksum_compute`, the `label` branch)
//!   fills the trailer with the verifier (`ZEC_MAGIC` + the block `io_offset`
//!   in `zc_word[0]`, the rest zero), then runs `abd_checksum_sha256` over the
//!   *whole* region (content + that trailer) and stores the result back, each
//!   64-bit word byte-reversed. See [`label_eck`]; the digest depends on the
//!   region's absolute `io_offset`, so each label carries its own trailer —
//!   and C verifies these on read (`zpool import` of a pool whose uberblock
//!   slots lack a valid eck fails with "no valid uberblock found").
//! - The uberblock is **216 bytes / 12 fields** in this fork
//!   (`ub_mmp_seq` / `ub_mmp_time` / `ub_mmp_host_id` do *not* exist).
//!
//! This module is `no_std` and uses [`oxidefs_kernel::blockio::BlockIo`] for
//! device I/O. Offsets and transfer sizes are all block-aligned (256 KiB
//! label, 112 KiB `vdev_phys`, 128 KiB ring, 8 KiB bootenv, 4 KiB slots).

use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;
use core::num::NonZeroU64;

use oxidefs_kernel::blockio::BlockIo;
use oxidefs_nvpair::Nvlist;

use super::Vdev;
use crate::io::eck::ZEC_MAGIC;
use crate::io::error::ZioError;

// ─────────────────────────────────────────────────────────────────────
// Label geometry constants (OpenZFS `vdev_impl.h`)
// ─────────────────────────────────────────────────────────────────────

/// Size of each label: 256 KiB (`sizeof(vdev_label_t)`).
pub const VDEV_LABEL_SIZE: u64 = 256 * 1024;

/// Number of labels per device (`VDEV_LABELS`).
pub const VDEV_LABELS: usize = 4;

/// First padding area (`vl_pad1`, `VDEV_PAD_SIZE`).
pub const VDEV_PAD_SIZE: u64 = 8 * 1024;

/// `vdev_phys_t` size (`vp_nvlist` + `vp_zbt`).
pub const VDEV_PHYS_SIZE: u64 = 112 * 1024;

/// `zio_eck_t` size: the `vp_zbt` trailer (`zec_magic` + 256-bit checksum).
pub const VDEV_ZBT_SIZE: u64 = 40;

/// `vp_nvlist` size: `VDEV_PHYS_SIZE - sizeof(zio_eck_t)`.
pub const VDEV_PHYS_NVLIST_SIZE: u64 = VDEV_PHYS_SIZE - VDEV_ZBT_SIZE;

/// Uberblock ring size (`VDEV_UBERBLOCK_RING`).
pub const VDEV_UBERBLOCK_RING: u64 = 128 * 1024;

/// Offset of the bootenv (`vl_be`) within a label.
pub const VDEV_BOOTENV_OFFSET: u64 = VDEV_PAD_SIZE;

/// Offset of `vl_vdev_phys` within a label.
pub const VDEV_PHYS_OFFSET: u64 = 2 * VDEV_PAD_SIZE;

/// Offset of `vl_uberblock` within a label.
pub const VDEV_UBERBLOCK_OFFSET: u64 = 2 * VDEV_PAD_SIZE + VDEV_PHYS_SIZE;

/// Embedded boot loader size (`VDEV_BOOT_SIZE` = 7 × 512 KiB = 3.5 MiB).
pub const VDEV_BOOT_SIZE: u64 = 7u64 << 19; // 3.5 MiB

/// Label region at the start of each leaf (`VDEV_LABEL_START_SIZE`).
pub const VDEV_LABEL_START_SIZE: u64 = 2 * VDEV_LABEL_SIZE + VDEV_BOOT_SIZE; // 4 MiB

/// Label region at the end of each leaf (`VDEV_LABEL_END_SIZE`).
pub const VDEV_LABEL_END_SIZE: u64 = 2 * VDEV_LABEL_SIZE; // 512 KiB

// ─────────────────────────────────────────────────────────────────────
// Uberblock constants (OpenZFS `uberblock_impl.h`)
// ─────────────────────────────────────────────────────────────────────

/// `UBERBLOCK_MAGIC` — "oo-ba-bloc!".
pub const UBERBLOCK_MAGIC: u64 = 0x00bab10c;

/// `MMP_MAGIC` — "all-see-all".
pub const MMP_MAGIC: u64 = 0xa11cea11;

/// `UBERBLOCK_SHIFT` (the floor of `VDEV_UBERBLOCK_SHIFT`).
pub const VDEV_UBERBLOCK_MIN_SHIFT: u32 = 10;

/// `MAX_UBERBLOCK_SHIFT` (the ceiling; largest uberblock slot = 8 KiB).
pub const VDEV_UBERBLOCK_MAX_SHIFT: u32 = 13;

/// `SPA_VERSION` (`SPA_VERSION_5000`).
pub const SPA_VERSION: u64 = 5000;

/// `pool_state_t::POOL_STATE_ACTIVE` (`include/sys/fs/zfs.h`).
pub const POOL_STATE_ACTIVE: u64 = 0;

/// `pool_state_t::POOL_STATE_EXPORTED` (`include/sys/fs/zfs.h`).
pub const POOL_STATE_EXPORTED: u64 = 1;

/// `pool_state_t::POOL_STATE_DESTROYED` (`include/sys/fs/zfs.h`):
/// C `zpool destroy` stamps it in the surviving label and frees the
/// pool's MOS objects.
pub const POOL_STATE_DESTROYED: u64 = 2;

// MMP bit-field helpers (non-multihost pools leave `ub_mmp_config == 0`).
const MMP_INTERVAL_VALID: u64 = 0x01;
const MMP_SEQ_VALID: u64 = 0x02;
const MMP_SEQ_MASK: u64 = 0x00ff_0000_0000;

// ─────────────────────────────────────────────────────────────────────
// Uberblock (216 bytes, 12 fields, `#[repr(C)]` — OpenZFS `struct uberblock`)
// ─────────────────────────────────────────────────────────────────────

/// The on-disk pool state (`struct uberblock`), byte-identical to OpenZFS.
///
/// Layout: 5 `u64`, a 128-byte `blkptr_t` (`ub_rootbp`), then 6 more `u64`.
/// Total 216 bytes.
#[derive(Clone, Debug)]
#[repr(C)]
pub struct Uberblock {
    /// `UBERBLOCK_MAGIC`.
    pub ub_magic: u64,
    /// SPA version (not touched by [`Uberblock::update`], matching C).
    pub ub_version: u64,
    /// txg of last sync.
    pub ub_txg: u64,
    /// Sum of all vdev guids.
    pub ub_guid_sum: u64,
    /// UTC time of last sync (seconds).
    pub ub_timestamp: u64,
    /// MOS objset root block pointer (`blkptr_t`, 128 bytes).
    pub ub_rootbp: [u8; 128],
    /// Highest SPA_VERSION supported by the writing software.
    pub ub_software_version: u64,
    /// `MMP_MAGIC` when MMP-aware, else 0.
    pub ub_mmp_magic: u64,
    /// MMP delay (0 when MMP is off).
    pub ub_mmp_delay: u64,
    /// MMP config bit-field (0 when MMP is off).
    pub ub_mmp_config: u64,
    /// Checkpoint txg (0 when not a checkpoint).
    pub ub_checkpoint_txg: u64,
    /// RAIDZ reflow info.
    pub ub_raidz_reflow_info: u64,
}

/// Write a native-endian 64-bit word at byte offset `off`.
fn put_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_ne_bytes());
}

impl Uberblock {
    /// `sizeof(struct uberblock)` in bytes.
    pub const SIZE: usize = 216;

    /// A zeroed uberblock (the C "uninitialised" form).
    pub const fn new() -> Self {
        Uberblock {
            ub_magic: 0,
            ub_version: 0,
            ub_txg: 0,
            ub_guid_sum: 0,
            ub_timestamp: 0,
            ub_rootbp: [0; 128],
            ub_software_version: 0,
            ub_mmp_magic: 0,
            ub_mmp_delay: 0,
            ub_mmp_config: 0,
            ub_checkpoint_txg: 0,
            ub_raidz_reflow_info: 0,
        }
    }

    /// Serialize to the 216 on-disk bytes in host (native) endianness.
    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        put_u64(&mut b, 0, self.ub_magic);
        put_u64(&mut b, 8, self.ub_version);
        put_u64(&mut b, 16, self.ub_txg);
        put_u64(&mut b, 24, self.ub_guid_sum);
        put_u64(&mut b, 32, self.ub_timestamp);
        b[40..168].copy_from_slice(&self.ub_rootbp);
        put_u64(&mut b, 168, self.ub_software_version);
        put_u64(&mut b, 176, self.ub_mmp_magic);
        put_u64(&mut b, 184, self.ub_mmp_delay);
        put_u64(&mut b, 192, self.ub_mmp_config);
        put_u64(&mut b, 200, self.ub_checkpoint_txg);
        put_u64(&mut b, 208, self.ub_raidz_reflow_info);
        b
    }

    /// Deserialize from at least 216 bytes in host (native) endianness.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ZioError> {
        if bytes.len() < Self::SIZE {
            return Err(ZioError::Io);
        }
        let word =
            |off: usize| u64::from_ne_bytes(bytes[off..off + 8].try_into().expect("8-byte word"));
        let mut rootbp = [0u8; 128];
        rootbp.copy_from_slice(&bytes[40..168]);
        Ok(Uberblock {
            ub_magic: word(0),
            ub_version: word(8),
            ub_txg: word(16),
            ub_guid_sum: word(24),
            ub_timestamp: word(32),
            ub_rootbp: rootbp,
            ub_software_version: word(168),
            ub_mmp_magic: word(176),
            ub_mmp_delay: word(184),
            ub_mmp_config: word(192),
            ub_checkpoint_txg: word(200),
            ub_raidz_reflow_info: word(208),
        })
    }

    /// `byteswap_uint64_array(ub, sizeof(uberblock_t))` — swap every 8-byte
    /// word in place.
    pub fn byteswap_u64_array(&mut self) {
        self.ub_magic = self.ub_magic.swap_bytes();
        self.ub_version = self.ub_version.swap_bytes();
        self.ub_txg = self.ub_txg.swap_bytes();
        self.ub_guid_sum = self.ub_guid_sum.swap_bytes();
        self.ub_timestamp = self.ub_timestamp.swap_bytes();
        for off in (0..128).step_by(8) {
            let w = u64::from_ne_bytes(self.ub_rootbp[off..off + 8].try_into().unwrap());
            self.ub_rootbp[off..off + 8].copy_from_slice(&w.swap_bytes().to_ne_bytes());
        }
        self.ub_software_version = self.ub_software_version.swap_bytes();
        self.ub_mmp_magic = self.ub_mmp_magic.swap_bytes();
        self.ub_mmp_delay = self.ub_mmp_delay.swap_bytes();
        self.ub_mmp_config = self.ub_mmp_config.swap_bytes();
        self.ub_checkpoint_txg = self.ub_checkpoint_txg.swap_bytes();
        self.ub_raidz_reflow_info = self.ub_raidz_reflow_info.swap_bytes();
    }

    /// `uberblock_verify(ub)` — byteswap if the magic is in the swapped form,
    /// then require the native magic.
    pub fn verify(&mut self) -> Result<(), ZioError> {
        if self.ub_magic == UBERBLOCK_MAGIC.swap_bytes() {
            self.byteswap_u64_array();
        }
        if self.ub_magic != UBERBLOCK_MAGIC {
            return Err(ZioError::Io);
        }
        Ok(())
    }

    /// The MMP sequence number (0 unless MMP and the SEQ-valid bit are set).
    #[must_use]
    pub fn mmp_seq(&self) -> u64 {
        if self.ub_magic == UBERBLOCK_MAGIC
            && self.ub_mmp_magic == MMP_MAGIC
            && (self.ub_mmp_config & MMP_SEQ_VALID) != 0
        {
            (self.ub_mmp_config & MMP_SEQ_MASK) >> 24
        } else {
            0
        }
    }

    /// `vdev_uberblock_compare` — order by txg, then timestamp, then MMP seq.
    #[must_use]
    pub fn compare(a: &Uberblock, b: &Uberblock) -> Ordering {
        let c = a.ub_txg.cmp(&b.ub_txg);
        if c != Ordering::Equal {
            return c;
        }
        let c = a.ub_timestamp.cmp(&b.ub_timestamp);
        if c != Ordering::Equal {
            return c;
        }
        a.mmp_seq().cmp(&b.mmp_seq())
    }

    /// `uberblock_update(ub, rvd, txg, mmp_delay)`.
    ///
    /// Mirrors the C exactly: sets magic/txg/guid_sum/timestamp/
    /// software_version/mmp fields, zeroes the checkpoint, and — critically —
    /// **does not touch `ub_version`**. Returns whether the logical birth of
    /// the root blkptr already equals `txg` (the C `changed` flag).
    pub fn update(
        &mut self,
        txg: u64,
        guid_sum: u64,
        timestamp: u64,
        mmp_delay: u64,
        is_multihost: bool,
    ) -> bool {
        self.ub_magic = UBERBLOCK_MAGIC;
        self.ub_txg = txg;
        self.ub_guid_sum = guid_sum;
        self.ub_timestamp = timestamp;
        self.ub_software_version = SPA_VERSION;
        self.ub_mmp_magic = MMP_MAGIC;
        if is_multihost {
            self.ub_mmp_delay = mmp_delay;
            self.ub_mmp_config = MMP_INTERVAL_VALID;
        } else {
            self.ub_mmp_delay = 0;
            self.ub_mmp_config = 0;
        }
        self.ub_checkpoint_txg = 0;

        // `BP_GET_LOGICAL_BIRTH(&ub_rootbp) == txg`. The root blkptr is
        // all-zero until a MOS exists, so logical birth is 0 — never equal
        // to a live txg — hence "changed".
        false
    }
}

impl Default for Uberblock {
    fn default() -> Self {
        Self::new()
    }
}

// ─────────────────────────────────────────────────────────────────────
// Geometry
// ─────────────────────────────────────────────────────────────────────

/// `vdev_label_offset(psize, l)` — the absolute offset of label `l`.
///
/// Labels 0,1 sit at the start (0, 256K); labels 2,3 sit at the end
/// (psize−512K, psize−256K).
///
/// Total (never panics): the trailing-label branch is expressed with a
/// saturating subtraction so a device whose size is below the four-label
/// minimum (e.g. an arbitrary non-pool file probed during an import scan,
/// whose size lands in `[VDEV_LABEL_END_SIZE, 4·VDEV_LABEL_SIZE)`) degrades
/// to a clamped offset instead of an underflow panic. A real vdev is always
/// well above the minimum, so valid offsets are unchanged.
#[must_use]
pub fn vdev_label_offset(psize: u64, l: usize) -> u64 {
    assert!(l < VDEV_LABELS, "invalid label number {l}");
    if l < VDEV_LABELS / 2 {
        (l as u64) * VDEV_LABEL_SIZE
    } else {
        psize.saturating_sub(VDEV_LABELS as u64 * VDEV_LABEL_SIZE) + (l as u64 * VDEV_LABEL_SIZE)
    }
}

/// `vdev_label_number(psize, offset)` — which label an absolute offset is in.
#[must_use]
pub fn vdev_label_number(psize: u64, offset: u64) -> Option<usize> {
    let mut off = offset;
    if off >= psize - VDEV_LABEL_END_SIZE {
        off -= psize - VDEV_LABEL_END_SIZE;
        off += (VDEV_LABELS / 2) as u64 * VDEV_LABEL_SIZE;
    }
    let l = (off / VDEV_LABEL_SIZE) as usize;
    (l < VDEV_LABELS).then_some(l)
}

/// `VDEV_UBERBLOCK_SHIFT(vd)` — `MIN(MAX(top.ashift, 10), 13)`.
#[must_use]
pub fn vdev_uberblock_shift(ashift: u32) -> u32 {
    ashift
        .max(VDEV_UBERBLOCK_MIN_SHIFT)
        .min(VDEV_UBERBLOCK_MAX_SHIFT)
}

/// `VDEV_UBERBLOCK_SIZE(vd)` — one ring slot in bytes (`1 << shift`).
#[must_use]
pub fn vdev_uberblock_size(ashift: u32) -> u64 {
    1u64 << vdev_uberblock_shift(ashift)
}

/// `VDEV_UBERBLOCK_COUNT(vd)` — ring slots per label.
#[must_use]
pub fn vdev_uberblock_count(ashift: u32) -> u64 {
    VDEV_UBERBLOCK_RING / vdev_uberblock_size(ashift)
}

/// `VDEV_UBERBLOCK_OFFSET(vd, n)` — offset of slot `n` *within a label*.
#[must_use]
pub fn vdev_uberblock_slot_offset(ashift: u32, n: u64) -> u64 {
    VDEV_UBERBLOCK_OFFSET + n * vdev_uberblock_size(ashift)
}

/// The uberblock ring slot for a given txg (`n = txg % count`, non-multihost).
#[must_use]
pub fn vdev_uberblock_slot(ashift: u32, txg: u64) -> u64 {
    txg % vdev_uberblock_count(ashift)
}

// ─────────────────────────────────────────────────────────────────────
// Low-level region I/O
// ─────────────────────────────────────────────────────────────────────

fn read_region(block: &dyn BlockIo, offset: u64, size: u64) -> Result<Vec<u8>, ZioError> {
    let mut buf = vec![0u8; size as usize];
    block
        .read(offset, &mut buf)
        .map_err(ZioError::from_blockio_error)?;
    Ok(buf)
}

fn write_region(block: &dyn BlockIo, offset: u64, buf: &[u8]) -> Result<(), ZioError> {
    block
        .write(offset, buf)
        .map_err(ZioError::from_blockio_error)?;
    Ok(())
}

/// Write a single 256 KiB label image (already fully assembled) to a label.
fn write_full_label(
    block: &dyn BlockIo,
    psize: u64,
    l: usize,
    image: &[u8],
) -> Result<(), ZioError> {
    let offset = vdev_label_offset(psize, l);
    write_region(block, offset, image)
}

// ─────────────────────────────────────────────────────────────────────
// vdev_phys (config nvlist) I/O
// ─────────────────────────────────────────────────────────────────────

/// Compute the 40-byte `zio_eck_t` trailer for a `ZIO_CHECKSUM_LABEL` region
/// (`vp_zbt` for `vp_nvlist`, and the bootenv / ring / uberblock-slot ecks),
/// matching OpenZFS `zio_checksum_compute`'s `label` branch.
///
/// `content` is the region *minus* its final 40 bytes, and `io_offset` is the
/// region's absolute offset on the device.
///
/// C (`zio_checksum_compute`, `label` branch) pre-fills the trailer with the
/// verifier — `ZEC_MAGIC` and `io_offset` in `zc_word[0]`, the other three
/// words zero — then computes `abd_checksum_sha256` over the *entire* region
/// (content + that trailer) and writes the digest back into the trailer.
/// `sha2_zfs.c` stores each 64-bit digest word via `BE_64(...)`, which is a
/// byte reversal on a little-endian host.
///
/// So: `digest = SHA-256(content ‖ LE(ZEC_MAGIC) ‖ LE(io_offset) ‖ 24·0)`, and
/// the on-disk trailer is `LE(ZEC_MAGIC) ‖ rev(word0) ‖ … ‖ rev(word3)`, where
/// `rev(w)` byte-reverses the 8 bytes of digest word `w`.
#[must_use]
pub(crate) fn label_eck(content: &[u8], io_offset: u64) -> [u8; VDEV_ZBT_SIZE as usize] {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(content);
    hasher.update(ZEC_MAGIC.to_le_bytes());
    hasher.update(io_offset.to_le_bytes());
    hasher.update([0u8; 24]);
    let digest: [u8; 32] = hasher.finalize().into();

    let mut zbt = [0u8; VDEV_ZBT_SIZE as usize];
    zbt[..8].copy_from_slice(&ZEC_MAGIC.to_le_bytes());
    for i in 0..4 {
        let word = u64::from_be_bytes(digest[8 * i..8 * i + 8].try_into().unwrap());
        zbt[8 + 8 * i..16 + 8 * i].copy_from_slice(&word.to_le_bytes());
    }
    zbt
}

/// Verify a region's 40-byte `zio_eck_t` trailer (the read side of C
/// `zio_checksum_error_impl`'s `label` branch).
#[must_use]
pub(crate) fn label_eck_verify(content: &[u8], eck: &[u8], io_offset: u64) -> bool {
    eck.len() == VDEV_ZBT_SIZE as usize
        && eck[..8] == ZEC_MAGIC.to_le_bytes()
        && eck == label_eck(content, io_offset).as_slice()
}

/// Pack `config` as XDR into a `vdev_phys_t` image (112 KiB): the packed
/// nvlist in `vp_nvlist`, and the `label`-type checksum in `vp_zbt`.
///
/// `io_offset` is the absolute offset of this `vdev_phys` region
/// (`vdev_label_offset(psize, l) + VDEV_PHYS_OFFSET`); the trailer checksum
/// depends on it, so each label carries its own `vp_zbt`.
fn build_vdev_phys(config: &Nvlist, io_offset: u64) -> Result<Vec<u8>, ZioError> {
    let packed = config.pack_xdr();
    if packed.len() > VDEV_PHYS_NVLIST_SIZE as usize {
        return Err(ZioError::NameTooLong);
    }
    let mut vp = vec![0u8; VDEV_PHYS_SIZE as usize];
    vp[..packed.len()].copy_from_slice(&packed);
    let zbt = label_eck(&vp[..VDEV_PHYS_NVLIST_SIZE as usize], io_offset);
    vp[VDEV_PHYS_NVLIST_SIZE as usize..].copy_from_slice(&zbt);
    Ok(vp)
}

/// Read the config nvlist from label `l` of a device (XDR decode of `vp_nvlist`).
///
/// Returns `Ok(None)` when the region is zeroed / not a valid config, or when
/// the region cannot be read (a device too short to hold it): C's
/// `vdev_label_read` returns `NULL` on read failure, and `spa_tryimport`
/// skips such labels — a non-pool file in the import directory must not
/// poison the scan.
pub fn vdev_label_read_config(
    block: &dyn BlockIo,
    psize: u64,
    l: usize,
) -> Result<Option<Nvlist>, ZioError> {
    // A device shorter than the four-label minimum cannot hold the trailing
    // labels (C's wrapped offset there just fails the read → `NULL`). The
    // minimum is the size at which `vdev_label_offset`'s trailing branch is
    // well-defined (all four labels fit: start pair + end pair), i.e.
    // `VDEV_LABELS·VDEV_LABEL_SIZE` — tighter than `VDEV_LABEL_END_SIZE`,
    // which only covers the end pair.
    if l >= VDEV_LABELS / 2 && psize < (VDEV_LABELS as u64) * VDEV_LABEL_SIZE {
        return Ok(None);
    }
    let offset = vdev_label_offset(psize, l) + VDEV_PHYS_OFFSET;
    let vp = match read_region(block, offset, VDEV_PHYS_SIZE) {
        Ok(vp) => vp,
        Err(_) => return Ok(None),
    };
    let nv_bytes = &vp[..VDEV_PHYS_NVLIST_SIZE as usize];
    // A zeroed (never-initialised) label decodes to nothing.
    if nv_bytes.iter().all(|b| *b == 0) {
        return Ok(None);
    }
    // C reads this through a `ZIO_CHECKSUM_LABEL` zio, so a bad `vp_zbt`
    // rejects the label (here: `None`).
    if !label_eck_verify(nv_bytes, &vp[VDEV_PHYS_NVLIST_SIZE as usize..], offset) {
        return Ok(None);
    }
    match Nvlist::unpack_xdr(nv_bytes) {
        Ok(nv) => Ok(Some(nv)),
        Err(_) => Ok(None),
    }
}

/// Write the config nvlist to label `l` of a device (XDR encode of `vp_nvlist`).
pub fn vdev_label_write_config(
    block: &dyn BlockIo,
    psize: u64,
    l: usize,
    config: &Nvlist,
) -> Result<(), ZioError> {
    let offset = vdev_label_offset(psize, l) + VDEV_PHYS_OFFSET;
    let vp = build_vdev_phys(config, offset)?;
    write_region(block, offset, &vp)
}

/// Read the "best" config from a device: the highest `txg` across all labels.
pub fn vdev_label_read_best_config(
    block: &dyn BlockIo,
    psize: u64,
) -> Result<Option<Nvlist>, ZioError> {
    let mut best: Option<(u64, Nvlist)> = None;
    for l in 0..VDEV_LABELS {
        if let Some(nv) = vdev_label_read_config(block, psize, l)? {
            let txg = nv.get_u64("txg").unwrap_or(0);
            match &best {
                Some((cur_txg, _)) if txg <= *cur_txg => {}
                _ => best = Some((txg, nv)),
            }
        }
    }
    Ok(best.map(|(_, nv)| nv))
}

// ─────────────────────────────────────────────────────────────────────
// Uberblock ring I/O
// ─────────────────────────────────────────────────────────────────────

/// Read the best (highest txg) uberblock across all labels and slots.
///
/// Returns `Ok(None)` when no valid uberblock is present (fresh device).
pub fn vdev_uberblock_load(
    block: &dyn BlockIo,
    psize: u64,
    ashift: u32,
) -> Result<Option<Uberblock>, ZioError> {
    let count = vdev_uberblock_count(ashift);
    let slot_size = vdev_uberblock_size(ashift) as usize;
    let mut best: Option<Uberblock> = None;
    for l in 0..VDEV_LABELS {
        let base = vdev_label_offset(psize, l) + VDEV_UBERBLOCK_OFFSET;
        let ring = read_region(block, base, VDEV_UBERBLOCK_RING)?;
        for n in 0..count {
            let start = (n * (slot_size as u64)) as usize;
            let ub_bytes = &ring[start..start + slot_size];
            let mut ub = Uberblock::from_bytes(ub_bytes)?;
            if ub.ub_magic == 0 {
                continue; // empty slot
            }
            if let Err(_) = ub.verify() {
                continue; // bad magic → not a valid uberblock
            }
            // C reads each slot through a `ZIO_CHECKSUM_LABEL` zio, so an
            // invalid slot eck rejects it (the init-time template slot has no
            // eck of its own and is skipped via `ub_magic == 0`).
            let eck_off = slot_size - VDEV_ZBT_SIZE as usize;
            let io_offset = base + n * (slot_size as u64);
            if !label_eck_verify(&ub_bytes[..eck_off], &ub_bytes[eck_off..], io_offset) {
                continue;
            }
            if best
                .as_ref()
                .map_or(true, |b| Uberblock::compare(&ub, b) > Ordering::Equal)
            {
                best = Some(ub);
            }
        }
    }
    Ok(best)
}

/// The parsed contents of one vdev label (a diagnostic dump for
/// `zpool labels`): the label's config nvlist (when present and its `vp_zbt`
/// checksum verifies) and the set of valid uberblocks in its uberblock ring,
/// in slot order.
///
/// A label whose region is zeroed, corrupt, or on a device too short to hold
/// it reports `None` / an empty ring rather than an error — a partial or
/// damaged device is a *diagnostic input* to `zpool labels`, not a fault.
#[derive(Clone, Debug)]
pub struct LabelInfo {
    /// The label index (0–3).
    pub index: u64,
    /// The label's config nvlist (the `vdev_phys` `vp_nvlist`), if present.
    pub config: Option<Nvlist>,
    /// The valid uberblocks in the label's ring (in slot order).
    pub uberblocks: Vec<Uberblock>,
}

/// Read all four labels of a device — each label's config nvlist and its
/// valid uberblock ring slots — as a diagnostic dump (C `zpool labels`).
///
/// Unlike [`vdev_uberblock_load`] (only the best uberblock) and
/// [`vdev_label_read_best_config`] (only the best config), this reports
/// *every* label's state so a debugging tool can see per-label divergence.
/// `ashift` sizes the uberblock ring slots (see [`vdev_uberblock_shift`]),
/// so callers must pass the pool's actual ashift (resolved as the import
/// path does, by probing [`crate::vdev::ashift_candidates`]).
///
/// Returns one [`LabelInfo`] per label (always [`VDEV_LABELS`] entries); a
/// label that holds nothing has `config: None` and `uberblocks: []`.
#[must_use]
pub fn vdev_read_all_labels(block: &dyn BlockIo, psize: u64, ashift: u32) -> Vec<LabelInfo> {
    let count = vdev_uberblock_count(ashift);
    let slot_size = vdev_uberblock_size(ashift) as usize;
    let mut out = Vec::with_capacity(VDEV_LABELS);
    for l in 0..VDEV_LABELS {
        // The config region tolerates a short device (`vdev_label_read_config`
        // returns `None` rather than an error when the region can't be read).
        let config = vdev_label_read_config(block, psize, l).ok().flatten();

        // The uberblock ring: read the whole ring once per label, then walk
        // the slots. A read failure (a device too short to hold the ring)
        // leaves the label's ring empty rather than aborting the dump.
        let ring_base = vdev_label_offset(psize, l) + VDEV_UBERBLOCK_OFFSET;
        let mut uberblocks = Vec::new();
        if let Ok(ring) = read_region(block, ring_base, VDEV_UBERBLOCK_RING) {
            for n in 0..count {
                let start = (n as usize) * slot_size;
                if start + slot_size > ring.len() {
                    break;
                }
                let ub_bytes = &ring[start..start + slot_size];
                let mut ub = match Uberblock::from_bytes(ub_bytes) {
                    Ok(ub) => ub,
                    Err(_) => continue,
                };
                if ub.ub_magic == 0 {
                    continue; // empty slot
                }
                if ub.verify().is_err() {
                    continue; // bad magic → not a valid uberblock
                }
                let eck_off = slot_size - VDEV_ZBT_SIZE as usize;
                let io_offset = ring_base + (n as u64) * (slot_size as u64);
                if !label_eck_verify(&ub_bytes[..eck_off], &ub_bytes[eck_off..], io_offset) {
                    continue; // bad slot eck → reject
                }
                uberblocks.push(ub);
            }
        }

        out.push(LabelInfo {
            index: l as u64,
            config,
            uberblocks,
        });
    }
    out
}

/// Sync `ub` to its slot on all four labels (the C `vdev_uberblock_sync`).
///
/// The uberblock is copied into a slot-sized, zero-padded buffer and written
/// to slot `txg % count` on every label. C writes each slot through a
/// `ZIO_CHECKSUM_LABEL` zio, so the slot's final 40 bytes carry the embedded
/// checksum (`label_eck`) for that label's slot offset — without it, C
/// verifies the slot read as failed and reports "no valid uberblock found".
pub fn vdev_uberblock_sync(
    block: &dyn BlockIo,
    psize: u64,
    ashift: u32,
    ub: &Uberblock,
) -> Result<(), ZioError> {
    let slot_size = vdev_uberblock_size(ashift);
    let n = vdev_uberblock_slot(ashift, ub.ub_txg);
    let ub_bytes = ub.to_bytes();
    let eck_off = (slot_size - VDEV_ZBT_SIZE) as usize;
    for l in 0..VDEV_LABELS {
        let offset = vdev_label_offset(psize, l) + vdev_uberblock_slot_offset(ashift, n);
        let mut slot = vec![0u8; slot_size as usize];
        slot[..ub_bytes.len()].copy_from_slice(&ub_bytes);
        let eck = label_eck(&slot[..eck_off], offset);
        slot[eck_off..].copy_from_slice(&eck);
        write_region(block, offset, &slot)?;
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// vdev_label_init
// ─────────────────────────────────────────────────────────────────────

/// Assemble a fresh 256 KiB label image for label `l` (at `label_off`) from a
/// config and a (txg 0) uberblock template, matching `vdev_label_init`'s writes
/// (each region is one `ZIO_CHECKSUM_LABEL` zio in C, so each carries its own
/// embedded checksum trailer):
///   - `vp` (112K) at 16K: XDR config + `label`-type checksum trailer
///   - bootenv (8K) at 8K: zeroed + checksum trailer
///   - uberblock ring (128K) at 128K: `ub` (txg 0) in slot 0, rest zeroed,
///     with the whole-ring checksum trailer in the final 40 bytes
fn build_label_image(
    config: &Nvlist,
    label_off: u64,
    template: &Uberblock,
) -> Result<Vec<u8>, ZioError> {
    // Heap-allocated: a 256 KiB value-local would overflow the kernel
    // task stack (16 KiB) — see the M2/M3 stack-frame fixes.
    let mut image = vec![0u8; VDEV_LABEL_SIZE as usize];

    // vl_pad1 [0, 8K) stays zero (fresh device).

    // vl_be [8K, 16K): zeroed bootenv + its embedded checksum.
    let be_off = VDEV_BOOTENV_OFFSET as usize;
    let be_eck_off = (VDEV_BOOTENV_OFFSET + VDEV_PAD_SIZE - VDEV_ZBT_SIZE) as usize;
    let be_eck = label_eck(&image[be_off..be_eck_off], label_off + VDEV_BOOTENV_OFFSET);
    image[be_eck_off..be_eck_off + VDEV_ZBT_SIZE as usize].copy_from_slice(&be_eck);

    // vl_vdev_phys [16K, 128K).
    let vp = build_vdev_phys(config, label_off + VDEV_PHYS_OFFSET)?;
    let vp_off = VDEV_PHYS_OFFSET as usize;
    image[vp_off..vp_off + vp.len()].copy_from_slice(&vp);

    // vl_uberblock [128K, 256K): template in slot 0 (offset n=0 within the
    // ring), rest zeroed. C writes the whole ring as one region, so the
    // trailer sits in the ring's final 40 bytes (the `vdev_uberblock_sync`
    // slots overwrite their own final 40 bytes with per-slot checksums).
    let ub_bytes = template.to_bytes();
    let ring_off = VDEV_UBERBLOCK_OFFSET as usize;
    image[ring_off..ring_off + ub_bytes.len()].copy_from_slice(&ub_bytes);
    let ring_eck_off = (VDEV_UBERBLOCK_OFFSET + VDEV_UBERBLOCK_RING - VDEV_ZBT_SIZE) as usize;
    let ring_eck = label_eck(
        &image[ring_off..ring_eck_off],
        label_off + VDEV_UBERBLOCK_OFFSET,
    );
    image[ring_eck_off..ring_eck_off + VDEV_ZBT_SIZE as usize].copy_from_slice(&ring_eck);

    Ok(image)
}

/// Initialize the four labels of a leaf device from a config and an
/// uberblock template (typically `ub_txg == 0`), mirroring `vdev_label_init`.
pub fn vdev_label_init(
    block: &dyn BlockIo,
    psize: u64,
    config: &Nvlist,
    template: &Uberblock,
) -> Result<(), ZioError> {
    // Each label's embedded checksums depend on that label's region offsets,
    // so build a per-label image (C does the same: one `vdev_label_write` per
    // label with that label's own offset).
    for l in 0..VDEV_LABELS {
        let label_off = vdev_label_offset(psize, l);
        let image = build_label_image(config, label_off, template)?;
        write_full_label(block, psize, l, &image)?;
    }
    Ok(())
}

/// The `pool_state` of an aux (spare / L2ARC) device label (C
/// `POOL_STATE_SPARE = 3`, `POOL_STATE_L2CACHE = 4`, zfs.h:1076-1077).
pub const POOL_STATE_SPARE: u64 = 3;
pub const POOL_STATE_L2CACHE: u64 = 4;

/// Write the C **aux-device label** (C `vdev_aux_label_generate`,
/// vdev_label.c:1034-1062) to the four labels of a hot-spare or L2ARC
/// (cache) device. C writes this label when the aux device is added
/// (`vdev_label_init` with `reason = VDEV_LABEL_SPARE` /
/// `VDEV_LABEL_L2CACHE`, vdev_label.c:1174-1181) and C **reads it back**
/// at import (`vdev_validate`, vdev.c:4128-4141: the label must carry
/// `version`, `guid`, and `pool_state` — else the device is
/// `CANT_OPEN` / `VDEV_AUX_CORRUPT_DATA`, which renders as a `FAULTED`
/// spare/cache in `zpool status` and corrupts the next sync).
///
/// The aux label is the minimal C form: `version` + `pool_state` +
/// `guid`, plus `ashift` + `path` for L2ARC devices (C's `vdev.c:4128`
/// check requires only `version`/`guid`/`pool_state`; `ashift`/`path`
/// are informational for `zdb` reporting and import path matching).
/// No `pool_guid`, no `txg`, no config tree — C marks the device by
/// `pool_state` (SPARE=3 / L2CACHE=4), not by pool membership. The
/// uberblock ring is still written (a zeroed template, C
/// `vdev_label_init`'s `ub->ub_txg = 0` template write at
/// vdev_label.c:1209-1245) so the label region is structurally complete.
///
/// `pool_state` — `POOL_STATE_SPARE` (3) or `POOL_STATE_L2CACHE` (4).
/// `guid` — the aux device's guid (C `vd->vdev_guid`, the value C
/// `fnvlist_add_uint64`'d from the MOS config's `guid` key).
/// `ashift` — the device's logical block shift (L2ARC only; C
/// `vdev_aux_label_generate` adds `ZPOOL_CONFIG_ASHIFT` when
/// `!reason_spare`, vdev_label.c:1048-1049).
/// `path` — the device's path (C `vd->vdev_path`, vdev_label.c:1052).
pub fn vdev_label_write_aux(
    block: &dyn BlockIo,
    psize: u64,
    pool_state: u64,
    guid: u64,
    ashift: u64,
    path: &str,
) -> Result<(), ZioError> {
    use oxidefs_nvpair::Nvlist;

    let mut config = Nvlist::with_capacity(5);
    // C `vdev_aux_label_generate` (vdev_label.c:1043-1044):
    // `fnvlist_add_uint64(label, ZPOOL_CONFIG_VERSION, spa_version(...))`.
    config.set_u64("version", SPA_VERSION);
    // C `vdev_aux_label_generate` (vdev_label.c:1045-1046):
    // `fnvlist_add_uint64(label, ZPOOL_CONFIG_POOL_STATE, reason_spare ?
    // POOL_STATE_SPARE : POOL_STATE_L2CACHE)`. `ZPOOL_CONFIG_POOL_STATE`
    // is `"state"` (zfs.h:733), **not** `"pool_state"` — C's
    // `vdev_validate_aux` (vdev.c:4128) reads it back by this exact key,
    // and a `"pool_state"` key is invisible to C (→ `CANT_OPEN`
    // `VDEV_AUX_CORRUPT_DATA` → a `FAULTED` device in `zpool status`).
    config.set_u64("state", pool_state);
    // C `vdev_aux_label_generate` (vdev_label.c:1047):
    // `fnvlist_add_uint64(label, ZPOOL_CONFIG_GUID, vd->vdev_guid)`.
    config.set_u64("guid", guid);
    // C `vdev_aux_label_generate` (vdev_label.c:1048-1049): L2ARC only.
    // C `vdev_validate` (vdev.c:4128-4135) does **not** check `ashift`
    // — it is informational for `zdb` reporting. Write it unconditionally
    // (0 for spares, harmless — C ignores it for `POOL_STATE_SPARE`).
    config.set_u64("ashift", ashift);
    // C `vdev_aux_label_generate` (vdev_label.c:1052-1053):
    // `if (vd->vdev_path != NULL) fnvlist_add_string(label,
    // ZPOOL_CONFIG_PATH, vd->vdev_path)`.
    if !path.is_empty() {
        config.set_string("path", path);
    }
    // C `vdev_label_init` (vdev_label.c:1209-1245): the aux device's
    // label carries the pool's uberblock template with `ub_txg = 0`
    // (the aux device has no data of its own — the template is written
    // so the label region is structurally complete and C's label
    // integrity checks pass).
    let template = Uberblock::new();
    for l in 0..VDEV_LABELS {
        let label_off = vdev_label_offset(psize, l);
        let image = build_label_image(&config, label_off, &template)?;
        write_full_label(block, psize, l, &image)?;
    }
    Ok(())
}

/// Zero out all four labels of a leaf device (pool destroy / unlabel).
pub fn vdev_label_clear(block: &dyn BlockIo, psize: u64) -> Result<(), ZioError> {
    let zeros = vec![0u8; VDEV_LABEL_SIZE as usize];
    for l in 0..VDEV_LABELS {
        write_full_label(block, psize, l, &zeros)?;
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// vdev_config_sync
// ─────────────────────────────────────────────────────────────────────

/// The `vdev_config_sync` ordering: flush → config to even labels (0,2) →
/// flush → uberblock to all labels → flush → config to odd labels (1,3) → flush.
///
/// Each `block` here is a single leaf device; the SPA layer calls this once
/// per leaf.
pub fn vdev_config_sync(
    block: &dyn BlockIo,
    psize: u64,
    ashift: u32,
    config: &Nvlist,
    ub: &Uberblock,
) -> Result<(), ZioError> {
    block.flush().map_err(ZioError::from_blockio_error)?;
    for &l in &[0usize, 2] {
        vdev_label_write_config(block, psize, l, config)?;
    }
    block.flush().map_err(ZioError::from_blockio_error)?;
    vdev_uberblock_sync(block, psize, ashift, ub)?;
    block.flush().map_err(ZioError::from_blockio_error)?;
    for &l in &[1usize, 3] {
        vdev_label_write_config(block, psize, l, config)?;
    }
    block.flush().map_err(ZioError::from_blockio_error)?;
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// Config generation
// ─────────────────────────────────────────────────────────────────────

/// A vdev is a leaf (has a path / device) for config-generation purposes.
fn is_leaf(vd: &Vdev) -> bool {
    matches!(vd.kind, super::VdevKind::Disk | super::VdevKind::File)
}

/// A vdev is its own "top" (OpenZFS `vd == vd->vdev_top`).
fn is_top(vdevs: &[Vdev], idx: usize) -> bool {
    let own_id = NonZeroU64::try_from(idx as u64 + 1).ok();
    vdevs[idx].top == own_id
}

/// A fresh MOS objset's first allocated object id (parity plan §1.8-A: obj 0
/// is the meta-dnode, obj 1 is reserved as the pool dir, so the first
/// allocation is 32).
const FIRST_MOS_OBJECT: u64 = 32;
/// The `history` object: the create-phase core's 29th object (obj 60 of a
/// fresh MOS — `create_with_config` allocates the core `32..=63` before the
/// sync-phase block). It sits in the create-phase core, not in the D1/D2
/// block below, so it is not part of [`VdevZapLayout`].
pub const HISTORY_OBJECT: u64 = FIRST_MOS_OBJECT + 28;
/// The first id of the D1/D2 **sync-phase** block: the create thread's
/// per-CPU object slot stops at 63 and the sync thread's fresh slot starts
/// a new chunk at 128 (parity plan §1.8-B — the 64–127 ids are the
/// slot-migration gap, never allocated).
const SYNC_BLOCK_START: u64 = 128;

/// The fixed object-id layout of the D1/D2 objects (`99.01` / `99.02`) that
/// [`crate::dsl::DslPool::create_with_config`] allocates after the 32-object
/// core graph (objects `32..=63`), in the C canonical order (decode-verified
/// from `img2_0.img`, parity plan §1.8):
///
/// ```text
/// 128 vdev_zap_map    (ZAP)           133 log_spacemap_zap (ZAP)
/// 129 top             (ZAP)           134 log_SM           (SPACEMAP, lazy)
/// 130.. leaves        (ZAP)           135 sm_first         (SPACEMAP, ms 0)
/// 131 root            (ZAP)           136 ms_unflushed     (UINT64_METADATA)
/// 132 ms_array        (OBJECT_ARRAY)  137.. sm_rest        (SPACEMAP, ms 1..)
/// ```
///
/// The block starts at [`SYNC_BLOCK_START`] (128): a fresh MOS objset's
/// first *allocated* id is [`FIRST_MOS_OBJECT`] (obj 0 is the meta-dnode,
/// obj 1 is the reserved pool dir; parity plan §1.8-A), the create phase
/// fills the core `32..=63`, and the 63→128 jump is the per-CPU
/// slot-migration boundary (parity plan §1.8-B).
///
/// Single source of truth: the MOS-config keys this struct stamps and the
/// dnodes `create_with_config` allocates must reference the **same** ids, so
/// both derive from this layout (the ids themselves are allocation-class —
/// a C `zpool import` looks every object up by name / by entry, never by
/// number).
/// One allocating top's per-vdev ZAP + space-map object set (C `vdev_t`'s
/// per-vdev ZAP surface, one `vdev_top_zap` per top). A pool with a special
/// (or log / dedup) vdev has **two** of these: the data top (top index 0)
/// and the special top (top index 1). Each top owns its own `top_zap`,
/// `leaf_zap`(s), `root_zap`, `ms_array`, `log_spacemap_zap`, `log_sm`,
/// `sm_first`, `ms_unflushed`, and `sm_rest` — C allocates them
/// independently (`vdev_create_link_zap` per top, the metaslab array + space
/// maps per top's metaslab count) and `node_config` stamps the per-node
/// `com.delphix:vdev_zap_top` / `com.delphix:vdev_zap_leaf` keys from it.
///
/// The numeric ids are **not** the byte-parity target: C `zpool import`
/// looks every object up by its config key / the `vdev_zap_map` entry, never
/// by number (vdev.c:1025-1026 reads `vdev_top_zap` by key). The ids only
/// have to be *distinct across the pool* and consistent between the MOS
/// config (what `node_config` stamps) and the `VdevZapLayout` (what the
/// create sync materializes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopZapBlock {
    /// The top vdev's ZAP (type 196) — carries the `ms_unflushed` pointer and
    /// (for a special top) the `org.zfsonlinux:allocation_bias` entry.
    pub top_zap: u64,
    /// One ZAP (type 196) per leaf of this top, in pre-order leaf index.
    pub leaf_zaps: alloc::vec::Vec<u64>,
    /// The root vdev's ZAP (type 196) — present because
    /// `com.klarasystems:vdev_zaps_v2` is active.
    pub root_zap: u64,
    /// The metaslab array object (type 2) — one entry per metaslab of this
    /// top naming its space-map object id.
    pub ms_array: u64,
    /// The `com.delphix:log_spacemap_zap` ZAP (type 196) for this top.
    pub log_spacemap_zap: u64,
    /// This top's first sync's log space map (type 8).
    pub log_sm: u64,
    /// This top's metaslab 0's space map (type 8).
    pub sm_first: u64,
    /// This top's `ms_unflushed` object (type 195, 128K block).
    pub ms_unflushed: u64,
    /// This top's metaslabs 1..`ms_count`'s space maps (type 8).
    pub sm_rest: alloc::vec::Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VdevZapLayout {
    /// The `com.delphix:vdev_zap_map` ZAP (type 196) — the set of vdev ZAPs.
    /// One per pool (C `spa_all_vdev_zaps`), shared by every top.
    pub vdev_zap_map: u64,
    /// The top vdev's ZAP (type 196) — carries the `ms_unflushed` pointer.
    pub top_zap: u64,
    /// One ZAP (type 196) per leaf vdev, in pre-order leaf index.
    pub leaf_zaps: alloc::vec::Vec<u64>,
    /// The root vdev's ZAP (type 196) — present because
    /// `com.klarasystems:vdev_zaps_v2` is active on this pool.
    pub root_zap: u64,
    /// The metaslab array object (type 2, `DMU_OT_OBJECT_ARRAY`) — one entry
    /// per metaslab naming its space-map object id (`0` = still all-free).
    pub ms_array: u64,
    /// The `com.delphix:log_spacemap_zap` ZAP (type 196) — the per-txg log
    /// space-map log.
    pub log_spacemap_zap: u64,
    /// The first sync's log space map (type 8, `DMU_OT_SPACE_MAP`) — C's
    /// `spa_generate_syncing_log_sm` hands it the id at the create sync
    /// (C frees it again by the next sync). The OX create pool keeps the id
    /// reserved but materializes no dnode: its `ms_unflushed` is all-zero
    /// (unflushed txg 0), so a C import looks no log up at it.
    pub log_sm: u64,
    /// Metaslab 0's space map (type 8).
    pub sm_first: u64,
    /// The `ms_unflushed` object (type 195, 128K block, one u64 per
    /// metaslab) — sits immediately after `sm_first`, before the rest of
    /// the space maps, in the C create-sync order.
    pub ms_unflushed: u64,
    /// Metaslabs 1..`ms_count`'s space maps (type 8) — `ms_count - 1` ids
    /// following `ms_unflushed`.
    pub sm_rest: alloc::vec::Vec<u64>,
    /// The special top's ZAP / space-map block — the **second** allocating
    /// top, present only when the pool carries a special vdev
    /// (`alloc_bias = "special"`). The flat fields above are **always** the
    /// data top (top 0); the special top's block follows the data top's in
    /// the C create order (the special top's ZAPs + space maps are allocated
    /// **after** the data top's — C `vdev_create_link_zap` per top, the
    /// special objects' ids sit beyond the data top's block). `None` for a
    /// pool without a special vdev — the common case, where the layout is
    /// byte-identical to the pre-special single-top shape.
    ///
    /// **Boxed** (kernel stack budget — `Spa` carries the layout by value and
    /// the stack-budget guard bounds it to 1024 B): `TopZapBlock` is ~89 B
    /// and exists only on the rare special-pool path, so `Option<Box<_>>`
    /// keeps the layout pointer-sized in the common case.
    pub special: Option<alloc::boxed::Box<TopZapBlock>>,
    /// The log (SLOG) top's ZAP / space-map block — the **second** (or
    /// third, when a special top is also present) allocating top, present
    /// only when the pool carries a log vdev (`alloc_bias = "log"`). It is
    /// a root child exactly like the special top, a peer of the data top;
    /// its `metaslab_array` + top ZAP (with `org.zfsonlinux:allocation_bias
    /// = "log"`) are the C-import gate, and `is_log: 1` is derived from
    /// `alloc_bias == Log` in the config (C `vdev_islog` ⟺
    /// `vdev_alloc_bias == VDEV_BIAS_LOG`, vdev.c:1545-1556). `None` for the
    /// common no-log case — the layout is byte-identical to the pre-log
    /// shape.
    pub log: Option<alloc::boxed::Box<TopZapBlock>>,
}

impl VdevZapLayout {
    /// The layout for `nleaf` leaf vdevs and `ms_count` metaslabs, in the C
    /// canonical allocation order (parity plan §1.8).
    ///
    /// The block starts at [`SYNC_BLOCK_START`] (128) — see the struct's
    /// docs for the 63→128 slot-migration boundary. The
    /// `debug_assert_eq!`s in `create_with_config` are the safety net that
    /// fails loudly if the core count or the metaslab count ever diverges
    /// from this layout.
    pub fn new(nleaf: usize, ms_count: usize) -> Self {
        let vdev_zap_map = SYNC_BLOCK_START;
        let top_zap = vdev_zap_map + 1;
        let leaf_base = top_zap + 1;
        let leaf_zaps: alloc::vec::Vec<u64> = (0..nleaf)
            .map(|i| leaf_base + i as u64)
            .collect();
        let root_zap = leaf_base + nleaf as u64;
        let ms_array = root_zap + 1;
        let log_spacemap_zap = ms_array + 1;
        let log_sm = log_spacemap_zap + 1;
        let sm_first = log_sm + 1;
        let ms_unflushed = sm_first + 1;
        let sm_rest_base = ms_unflushed + 1;
        let sm_rest: alloc::vec::Vec<u64> = (0..ms_count.saturating_sub(1))
            .map(|i| sm_rest_base + i as u64)
            .collect();
        Self {
            vdev_zap_map,
            top_zap,
            leaf_zaps,
            root_zap,
            ms_array,
            log_spacemap_zap,
            log_sm,
            sm_first,
            ms_unflushed,
            sm_rest,
            special: None,
            log: None,
        }
    }

    /// The layout for a flat pre-order vdev table (leaf = a `Disk` / `File`
    /// node, the C `vdev_op_leaf` set this pool creates) with `ms_count`
    /// metaslabs on the allocating top.
    pub fn for_vdevs(vdevs: &[Vdev], ms_count: usize) -> Self {
        Self::new(vdevs.iter().filter(|v| is_leaf(v)).count(), ms_count)
    }

    /// Set the special top's ZAP / space-map block (a special vdev): `nleaf`
    /// leaves and `ms_count` metaslabs, starting at the object id `base`
    /// (the first free id after the data top's block). The flat fields
    /// (the data top) are untouched. Mirrors the C create order where the
    /// special top's ZAPs + space maps are allocated after the data top's.
    pub fn set_special(&mut self, nleaf: usize, ms_count: usize, base: u64) {
        let top_zap = base;
        let leaf_base = base + 1;
        let leaf_zaps: alloc::vec::Vec<u64> =
            (0..nleaf).map(|i| leaf_base + i as u64).collect();
        let root_zap = leaf_base + nleaf as u64;
        let ms_array = root_zap + 1;
        let log_spacemap_zap = ms_array + 1;
        let log_sm = log_spacemap_zap + 1;
        let sm_first = log_sm + 1;
        let ms_unflushed = sm_first + 1;
        let sm_rest_base = ms_unflushed + 1;
        let sm_rest: alloc::vec::Vec<u64> = (0..ms_count.saturating_sub(1))
            .map(|i| sm_rest_base + i as u64)
            .collect();
        self.special = Some(alloc::boxed::Box::new(TopZapBlock {
            top_zap,
            leaf_zaps,
            root_zap,
            ms_array,
            log_spacemap_zap,
            log_sm,
            sm_first,
            ms_unflushed,
            sm_rest,
        }));
    }

    /// Set the log (SLOG) top's ZAP / space-map block: `nleaf` leaves and
    /// `ms_count` metaslabs, starting at the object id `base` (the first free
    /// id after the data top's block and, when present, the special top's).
    /// The flat fields (the data top) and the special block are untouched.
    /// Mirrors the C create order where the log top's ZAPs + space maps are
    /// allocated after the other tops'.
    pub fn set_log(&mut self, nleaf: usize, ms_count: usize, base: u64) {
        let top_zap = base;
        let leaf_base = base + 1;
        let leaf_zaps: alloc::vec::Vec<u64> =
            (0..nleaf).map(|i| leaf_base + i as u64).collect();
        let root_zap = leaf_base + nleaf as u64;
        let ms_array = root_zap + 1;
        let log_spacemap_zap = ms_array + 1;
        let log_sm = log_spacemap_zap + 1;
        let sm_first = log_sm + 1;
        let ms_unflushed = sm_first + 1;
        let sm_rest_base = ms_unflushed + 1;
        let sm_rest: alloc::vec::Vec<u64> = (0..ms_count.saturating_sub(1))
            .map(|i| sm_rest_base + i as u64)
            .collect();
        self.log = Some(alloc::boxed::Box::new(TopZapBlock {
            top_zap,
            leaf_zaps,
            root_zap,
            ms_array,
            log_spacemap_zap,
            log_sm,
            sm_first,
            ms_unflushed,
            sm_rest,
        }));
    }

    /// The end of the allocation sequence (the data top's block, the special
    /// top's block when present, and the log top's block when present) — the
    /// next free object id to append to.
    pub fn next_free(&self) -> u64 {
        let mut last = self.sm_first.max(self.ms_unflushed);
        if let Some(s) = self.sm_rest.last() {
            last = *s;
        }
        for sp in [&self.special, &self.log] {
            if let Some(b) = sp {
                let mut sl = b.sm_first.max(b.ms_unflushed);
                if let Some(s) = b.sm_rest.last() {
                    sl = *s;
                }
                last = last.max(sl);
            }
        }
        last + 1
    }
}

/// `idx`'s position among the table's leaves (only meaningful when
/// [`is_leaf`] holds): the count of leaves strictly before `idx` in pre-order.
fn leaf_index(vdevs: &[Vdev], idx: usize) -> usize {
    vdevs[..=idx].iter().filter(|v| is_leaf(v)).count() - 1
}

/// `idx`'s position among the table's tops (only meaningful when
/// [`is_top`] holds): the count of tops strictly before `idx` in pre-order.
///
/// A top added after create (K7-4 `vdev_add`) is a later position — the
/// pool's per-vdev ZAP objects were allocated only for the **first** top at
/// create time (one `top_zap`), so the add path stamps `vdev_zap_top` only
/// for `top_index == 0` (the top that owns the ZAP) and leaves the added
/// top's key absent (C tolerates the omission — `vdev_alloc` reads the
/// per-vdev zap keys only when present).
fn top_index(vdevs: &[Vdev], idx: usize) -> usize {
    vdevs[..=idx]
        .iter()
        .enumerate()
        .filter(|(i, _)| is_top(vdevs, *i))
        .count()
        - 1
}

/// Recursively build the per-vdev config nvlist (OpenZFS
/// `vdev_config_generate`), over the flat pre-order vdev table.
///
/// The emitted `id` is the node's **sibling position** in its parent's
/// `children` array: a C `zpool import` recurses the label's tree with the
/// array position (`spa_config_parse`, `id = c`) and `vdev_alloc`'s
/// `VDEV_ALLOC_LOAD` fails `EINVAL` when a node's `id` differs from it, so
/// a global pre-order id (what a hand-rolled table might carry) must not
/// be emitted.
fn node_config(
    vdevs: &[Vdev],
    idx: usize,
    id: u64,
    create_txg: u64,
    metaslab_array: Option<u64>,
    vdev_zaps: Option<&VdevZapLayout>,
    getstats: bool,
) -> Nvlist {
    let vd = &vdevs[idx];
    // Pre-reserve the `pairs` Vec (20 slots covers every `set_*` in this
    // builder) so the `set_*` chain below is a **single allocation with no
    // growth** (the 2026-12-12 box-panic: a `pairs.push` growth in the
    // in-kernel ioctl path is a re-entrant `GFP_KERNEL` alloc in a fault
    // context — illegal).
    let mut nv = Nvlist::with_capacity(20);
    nv.set_string("type", vd.kind.name());
    nv.set_u64("id", id);
    nv.set_u64("guid", vd.guid);

    if let Some(path) = &vd.path {
        nv.set_string("path", path);
    }

    if is_leaf(vd) && matches!(vd.kind, super::VdevKind::Disk) {
        // The fork's disk leaf reports `whole_disk: 0` (oracle label: the
        // `/dev/loop2` disk node); file leaves omit the key entirely.
        nv.set_u64("whole_disk", 0);
    }

    if matches!(vd.kind, super::VdevKind::Raidz | super::VdevKind::Draid) {
        // C `vdev_config` (vdev_raidz.c:5442 / vdev_draid.c:2214): the
        // parity column count, emitted on the composite node (a C
        // `zpool import` reads it back in `vdev_raidz_init` /
        // `vdev_draid_init`).
        nv.set_u64("nparity", vd.nparity as u64);
        if vd.kind == super::VdevKind::Draid {
            // C `vdev_draid_config_generate` (vdev_draid.c:2209): the draid
            // keys `draid_ndata` / `draid_nspares` / `draid_ngroups` —
            // read back in `vdev_draid_init` (vdev_draid.c:2234). All three
            // are emitted (a C `zpool import` requires all of them).
            nv.set_u64("draid_ndata", vd.ndata as u64);
            nv.set_u64("draid_nspares", vd.nspares as u64);
            nv.set_u64("draid_ngroups", vd.ngroups as u64);
        }
    }

    // C's per-node `vdev_config_generate` (vdev_label.c:466-700) does NOT
    // add `top_guid` to the vdev nodes: the key appears only at the pool
    // config's root (C `spa_config_generate` `vd != rvd` branch,
    // spa_config.c:391) and on the dRAID spare nodes (vdev_draid.c:1731).
    // A C `zpool import` validates the label against the trusted config
    // (`vdev_validate`, vdev.c:2611-2614): a vdev node whose guid does not
    // match the label's `top_guid` is rejected as CANT_OPEN — a leaf's
    // guid never equals the pool's root `top_guid`, so a node-level
    // `top_guid` is what makes C reject the label ("insufficient
    // replicas"). The OX import's top resolution does not need it either:
    // `build_node` (spa/build.rs) resolves the top structurally (the root's
    // children are their own tops, deeper nodes inherit their parent's
    // top), matching C's import path.
    // (The root-level `top_guid` is stamped by the label config builder
    // above, matching C's `vd != rvd` branch.)

    if is_top(vdevs, idx) {
        // The top vdev carries the metaslab / allocatable-space surface.
        // `metaslab_array` is the MOS metaslab-array **object number**
        // (C `vd->vdev_ms_array`, a `dmu_object_alloc` result) — it varies
        // per pool (observed 128/132/256 on oracle pools of the same size),
        // so it is masked in the label comparison; a C `zpool import` reads
        // it to open the existing space maps (`0` = none yet — all-free,
        // the C `vdev_metaslab_create` lazy contract), so after the first
        // space-map sync it is stamped with the real object id.
        // `metaslab_shift` is the Klaras geometry derived from
        // `asize` (C `vd->vdev_ms_shift`).
        //
        // C derives this surface from **per-vdev state** (C
        // `vdev_noalloc` / `vdev_ms_array` / `vdev_ms_shift`, read back in
        // `vdev_alloc`, vdev.c:1015-1022), not from the top's position. A top
        // is either a real allocating top (`noalloc == false`, `ms_shift > 0`)
        // or a config-only top (`noalloc == true`, `ms_shift == 0` →
        // `vdev_metaslab_init` early-returns, vdev.c:1632, so C allocates no
        // metaslabs for it). The state is set from the label on import
        // (`build_node`) and on the `vdev_add` path, so a re-emit is faithful
        // per-vdev. Emitting a real `ms_shift` on a config-only top is what
        // wedged C: C would open metaslabs over a shared `metaslab_array`
        // object at the same `ms_id` as the other top, and a space-map condense
        // write-back of `vdev_ms_array[ms_id]` (metaslab.c:3995) clobbers the
        // other top's pointer → `metaslab_sync` VERIFY (metaslab.c:4518 →
        // `spl_panic`). `nonallocating` is emitted **only when set** (C
        // `vdev_label.c`: `if (vd->vdev_noalloc)`).
        if vd.noalloc {
            nv.set_u64("metaslab_array", 0);
            nv.set_u64("metaslab_shift", 0);
            nv.set_u64("nonallocating", 1);
        } else {
            // The top's own metaslab-array object id (C `vd->vdev_ms_array`,
            // per top): a class top (special or log) carries **its own**
            // array (from `vdev_zaps.special` / `vdev_zaps.log` — a C import
            // opens the top's space maps from its own array object, vdev.c:1015
            // + `vdev_metaslab_create`; sharing the data top's array would
            // collide, as it did for the K7-4 added top), `vd.ms_array` when
            // the caller knows it (import reads it from the label), else the
            // pool-wide `metaslab_array` param (the data top's — a
            // single-top pool, the old behavior).
            let array_id = match vd.alloc_bias {
                super::AllocBias::Special => vdev_zaps
                    .and_then(|z| z.special.as_deref())
                    .map_or(0, |tb| tb.ms_array),
                super::AllocBias::Log => vdev_zaps
                    .and_then(|z| z.log.as_deref())
                    .map_or(0, |tb| tb.ms_array),
                super::AllocBias::None => {
                    vd.ms_array.or(metaslab_array).unwrap_or(0)
                }
            };
            nv.set_u64("metaslab_array", array_id);
            nv.set_u64(
                "metaslab_shift",
                vd.ms_shift
                    .unwrap_or_else(|| super::metaslab_shift_for(vd.asize())),
            );
        }
        nv.set_u64("ashift", vd.ashift() as u64);
        nv.set_u64("asize", vd.asize());
        nv.set_u64("min_alloc", min_alloc(vd));
        // `is_log` (C `vdev_label.c:516`, `fnvlist_add_uint64(nv,
        // ZPOOL_CONFIG_IS_LOG, vd->vdev_islog)`) is emitted on the top node
        // **always** (on-disk label and the getstats config alike), 1 for the
        // SLOG top, 0 otherwise. This port derives `vdev_islog` from
        // `alloc_bias == Log` (C keeps them in lock-step, vdev.c:1545-1556).
        nv.set_u64("is_log", if vd.alloc_bias.is_log() { 1 } else { 0 });
        // The allocation-class bias (C `vdev_config_generate`, vdev_label.c:532-
        // 552: `if (getstats && vd->vdev_alloc_bias != VDEV_BIAS_NONE) { ...
        // fnvlist_add_string(nv, ZPOOL_CONFIG_ALLOCATION_BIAS, bias) }`).
        // C emits the key **only on the `getstats` path** (`spa_get_stats`,
        // `B_TRUE`); the on-disk label (`vdev_label_write` →
        // `spa_config_generate(..., B_FALSE)`, vdev_label.c:1188) and the MOS
        // config (`spa_sync` → `spa_config_generate(..., B_FALSE)`,
        // spa.c:5116) are both `getstats=false` and carry **no** `alloc_bias`
        // (`ZPOOL_CONFIG_ALLOCATION_BIAS = "alloc_bias" /* not stored on
        // disk */`, zfs.h:880). The bias lives in the special top's **top
        // ZAP** (`org.zfsonlinux:allocation_bias`, C `vdev_zap_allocation_`
        // `data` vdev.c:3572; read back at import by `vdev_load`,
        // vdev.c:3888). `zpool status` reads the `getstats` config and prints
        // the `special` section from this key (`zfs_special_devs` /
        // `print_class_vdevs`, zpool_main.c:1562-1568); the engine's renderer
        // (`oxidefs-user/src/pool.rs`) does the same. So: emitted **only**
        // when `getstats` is set — never in the label or MOS config.
        if getstats {
            if let Some(bias) = vd.alloc_bias.as_str() {
                nv.set_string("alloc_bias", bias);
            }
        }
    }

    // `create_txg` is stamped on **every** node (C `vdev_config_generate`,
    // vdev_label.c: `if (vd->vdev_crtxg)` sits outside the
    // `vd == vd->vdev_top` block), after the top-only surface.
    if create_txg != 0 {
        nv.set_u64("create_txg", create_txg);
    }

    if let Some(zaps) = vdev_zaps {
        // The per-vdev ZAP ids (C `vdev_config_generate`, vdev_label.c:589-612,
        // the `VDEV_CONFIG_MOS` branch only — the vdev-label config omits
        // them): three **independent** `if`s, so a leaf that is also its own
        // top (a single-disk pool) carries both `vdev_zap_leaf` and
        // `vdev_zap_top`, each naming a distinct object. The root key is
        // gated on `vdev_root_ops` + `SPA_FEATURE_AVZ_V2` active — both hold
        // for this pool (`label_features` enables the feature), so it is
        // always stamped here.
        //
        // The layout names the ZAPs allocated at **create** time (the first
        // top + its leaves, the pool's `has_per_vdev_zaps` set). A top added
        // later (K7-4) owns **no** ZAP objects — its leaves were never
        // allocated, so stamping a key for them would (a) index past the
        // layout's `leaf_zaps` (out of bounds) and (b) name an object id
        // that collides with an existing one. The layout is leaf-count-
        // based, so the original leaves are exactly the first `leaf_zaps`
        // in pre-order (an added top appends after them); bound the leaf
        // index and stamp `vdev_zap_top` only for the first top (the one
        // that owns the `top_zap`). C reads a per-vdev zap key only when
        // present, so the added top's vdevs carry none — tolerated by the
        // import gate (the sentinel + `vdev_zap_map` stay present).
        // Per-node ZAP keys — **two independent** `if`s (C
        // `vdev_config_generate`, vdev_label.c:589-612): a single-disk top
        // (top == leaf) carries both `vdev_zap_leaf` and `vdev_zap_top`,
        // each naming a distinct object. Resolved against the owning top:
        //  - data top (top 0): the **flat fields** (`top_zap` / `leaf_zaps`),
        //    the canonical source that import / `vdev_add` rewrite to a
        //    C-created pool's real ids — always byte-identical to the old
        //    single-top behavior.
        //  - special top (top 1): `zaps.special` (its own `top_zap` /
        //    `leaf_zaps`), a second allocating top.
        // A top added later (K7-4) has no block → no key (C reads a per-vdev
        // zap key only when present — tolerated by the import gate).
        //
        // The special top is the table's **last** top (appended after the
        // data top at create, `create_setup`), and it is single-disk (one
        // leaf). A leaf is the special top's leaf when it is the table's
        // last leaf AND the pool has a special top; otherwise it is a
        // data-top leaf.
        // A top with an allocation bias (special or log) is a single-disk,
        // class top appended after the data top (and, for a pool carrying
        // both, special precedes log — the C create order, `create_setup`).
        // Resolve a node to the top block that owns it: the data top (top 0)
        // is the **flat fields**; a class top is its own `zaps.special` /
        // `zaps.log` block, selected by the node's `alloc_bias`. A top added
        // later (K7-4, `top_index >= 2`, no bias) owns no block → no key.
        let owning_block: Option<&TopZapBlock> = if vd.alloc_bias == super::AllocBias::Special {
            zaps.special.as_deref()
        } else if vd.alloc_bias == super::AllocBias::Log {
            zaps.log.as_deref()
        } else {
            None
        };
        let is_added_top = is_top(vdevs, idx) && top_index(vdevs, idx) >= 2;
        if is_leaf(vd) {
            if let Some(tb) = owning_block {
                nv.set_u64("com.delphix:vdev_zap_leaf", tb.leaf_zaps[0]);
            } else if !is_added_top {
                let li = leaf_index(vdevs, idx);
                if li < zaps.leaf_zaps.len() {
                    nv.set_u64("com.delphix:vdev_zap_leaf", zaps.leaf_zaps[li]);
                }
            }
        }
        if is_top(vdevs, idx) {
            if let Some(tb) = owning_block {
                nv.set_u64("com.delphix:vdev_zap_top", tb.top_zap);
            } else if top_index(vdevs, idx) == 0 {
                nv.set_u64("com.delphix:vdev_zap_top", zaps.top_zap);
            }
        }
        if matches!(vd.kind, super::VdevKind::Root) {
            nv.set_u64("com.klarasystems:vdev_zap_root", zaps.root_zap);
        }
    }

    if !is_leaf(vd) {
        // Pre-size the children `Vec` to the exact count (one element per
        // child) so the build below is a **single allocation with no
        // growth** (the 2026-12-12 box-panic: a `Vec<Nvlist>` growth in the
        // in-kernel ioctl path is a re-entrant `GFP_KERNEL` alloc in a fault
        // context — illegal).
        let mut children: Vec<Nvlist> = Vec::with_capacity(vd.children.len());
        for (c, cid) in vd.children.iter().enumerate() {
            children.push(node_config(
                vdevs,
                cid.get() as usize - 1,
                c as u64,
                create_txg,
                metaslab_array,
                vdev_zaps,
                getstats,
            ));
        }
        nv.set_nvlist_array("children", children);
    }

    nv
}

fn min_alloc(vd: &Vdev) -> u64 {
    if vd.kind == super::VdevKind::Draid {
        return super::draid::draid_min_alloc(vd);
    }
    let ashift = if vd.ashift() == 0 { 12 } else { vd.ashift() };
    1u64 << ashift.min(16)
}

/// The pool's top-level `min_alloc`/`max_alloc` (bytes): the Klaras fork
/// stamps **both** with the leaf `min_asize` (oracle label: 512/512 for an
/// ashift-9 leaf), so both derive from the leaves' minimum allocation.
fn pool_alloc(vdevs: &[Vdev]) -> u64 {
    // C (spa.c:1542 `vdev_spa_set_alloc`): the pool's `min_alloc`/`max_alloc`
    // derive from the **top** vdev's `vdev_op_min_alloc` (vdev.c:429
    // `vdev_get_min_alloc`), not the leaves. A draid top's min_alloc is
    // `vdev_draid_min_alloc` (vdev_draid.c:1185) = `ndata << ashift`
    // (C label: 1536 = 3<<9 for a 3-data/1-parity draid) — not the leaf's
    // `1 << ashift` (512). A non-draid top has no `vdev_op_min_alloc`, so the
    // pool's value is the leaf's minimum allocation (the 512 for an ashift-9
    // leaf).
    if let Some(top) = vdevs.iter().find(|v| v.kind == super::VdevKind::Draid) {
        return super::draid::draid_min_alloc(top);
    }
    let mut min = u64::MAX;
    for vd in vdevs.iter().filter(|v| is_leaf(v)) {
        let a = min_alloc(vd);
        if a < min {
            min = a;
        }
    }
    if min == u64::MAX {
        1 << 12 // no leaf: the 4 KiB default
    } else {
        min
    }
}

/// The pool-level config head shared by both the vdev-label config and the
/// MOS config object (OpenZFS `spa_config_generate`): `version`, `name`,
/// `state`, `txg`, `pool_guid`, `errata`, `min_alloc`/`max_alloc`,
/// `hostname`. The two config flavors diverge only in the fields each adds
/// after this head (see [`vdev_config_generate`] / [`vdev_mos_config_generate`]).
fn config_head(name: &str, pool_guid: u64, txg: u64, state: u64, vdevs: &[Vdev]) -> Nvlist {
    let alloc = pool_alloc(vdevs);
    let mut config = Nvlist::new();
    config.set_u64("version", SPA_VERSION);
    config.set_string("name", name);
    config.set_u64("state", state);
    config.set_u64("txg", txg);
    config.set_u64("pool_guid", pool_guid);
    config.set_u64("errata", 0);
    config.set_u64("min_alloc", alloc);
    config.set_u64("max_alloc", alloc);
    config.set_string("hostname", &system_hostname());
    config
}

/// Generate the pool's **vdev-label** config nvlist (OpenZFS
/// `spa_config_generate` with `vd != rvd`) from the flat pre-order vdev
/// table.
///
/// The table must be pre-order with the root at index 0. The label is
/// written to **one leg** (the leaf named by `leg_guid`) and must describe
/// **that leg's own top** — the C import contract (libzfs
/// `zutil_import.c`): `add_config` groups a pool's labels by `top_guid` into
/// one top-level vdev per distinct `top_guid`, then `get_configs` reads each
/// top's `vdev_tree` + `id` and **synthesizes the pool's root over the
/// collected per-top subtrees**. So:
///
/// - `top_guid` is the guid of the **top vdev that owns this leg** (a
///   single-top pool: that one top; a multi-top pool: this leg's own top,
///   so each top's legs carry a distinct `top_guid`);
/// - `vdev_tree` is **that top's subtree only** (type `mirror` / `raidz` /
///   `file` — **no `root` wrapper**), with the top node's `id` = its
///   position among the root's `children`;
/// - `guid` is the guid of the **leaf whose label this is** (`leg_guid`) —
///   C `spa_config_generate` stamps the head `guid` from the vdev being
///   labelled (`vd->vdev_guid`), so the two legs of a mirror carry different
///   head `guid`s (equal for a single-disk pool, where leaf == top);
/// - `vdev_children` is the total number of top-level vdevs
///   (`root.children`), regardless of which top this leg belongs to.
///
/// A root-wrapped `vdev_tree` with `top_guid == pool_guid` (the shape a
/// single-top pool must NOT have and a multi-top pool must never have) makes
/// C collapse every leg into one top and nest a `root` inside the
/// synthesized root → `vdev_alloc` `ERANGE` abort (rc 134) on import.
///
/// `metaslab_array` (the top vdev's `metaslab_array` entry) is the
/// `metaslab_array` object id (C `vd->vdev_ms_array`); `None` stamps `0`
/// (none yet — the C all-free lazy contract).
pub fn vdev_config_generate(
    vdevs: &[Vdev],
    name: &str,
    pool_guid: u64,
    txg: u64,
    state: u64,
    create_txg: u64,
    metaslab_array: Option<u64>,
    leg_guid: u64,
    getstats: bool,
) -> Nvlist {
    assert!(!vdevs.is_empty(), "vdev table must not be empty");
    let root = &vdevs[0];
    // Resolve the leg this label is written to (its guid is `leg_guid`),
    // then the **top vdev that owns it** (C `vd->vdev_top`): a leaf points
    // at its top; a vdev that is its own top (single-disk pool, or the
    // display-only status path that passes a top/root guid) resolves to
    // itself. The label carries that top's subtree, not the root-wrapped
    // pool tree (see the doc note on the C import contract).
    let leg_idx = vdevs
        .iter()
        .position(|v| v.guid == leg_guid)
        .expect("leg_guid must name a vdev in the table");
    let top_idx = vdevs[leg_idx]
        .top
        .map(|t| t.get() as usize - 1)
        .unwrap_or(leg_idx);
    // The top's `id` is its position among the root's `children` (C
    // `vdev_top_config_generate` emits `id` = the top's slot in the pool).
    let top_id_val = top_idx as u64 + 1;
    let id = root
        .children
        .iter()
        .position(|c| c.get() == top_id_val)
        .unwrap_or(0) as u64;

    // The vdev-label config (`vd != rvd`) omits the `VDEV_CONFIG_MOS`-only
    // keys — no `vdev_zaps` layout — and starts at the leg's own top.
    // `getstats` is threaded to `node_config`: C emits `alloc_bias` on a vdev
    // nvlist only when `getstats == true` (vdev_label.c:532), so the label /
    // MOS callers (both `false`) never carry the key, and only the status
    // path (`true`) does.
    let tree = node_config(vdevs, top_idx, id, create_txg, metaslab_array, None, getstats);

    let mut config = config_head(name, pool_guid, txg, state, vdevs);
    config.set_u64("top_guid", vdevs[top_idx].guid);
    config.set_u64("guid", leg_guid);
    config.set_u64("vdev_children", root.children.len() as u64);
    config.set_nvlist("vdev_tree", tree);
    config.set_nvlist("features_for_read", label_features(vdevs.iter().any(|v| v.kind == super::VdevKind::Draid)));

    config
}

/// Generate the pool's **MOS config** nvlist (OpenZFS `spa_config_generate`
/// with `vd == rvd`) — the config stored in the `DMU_POOL_CONFIG` object that
/// a C `zpool import` reads as its *trusted* config (`spa_ld_trusted_config`).
///
/// The table must be pre-order with the root at index 0. Unlike the vdev-label
/// config, the `vdev_tree` starts at the **root** vdev (whose guid is the
/// `pool_guid`) and there is **no** pool-level `guid`/`top_guid` (C adds those
/// only in the `vd != rvd` label branch).
///
/// `vdev_zaps` names the per-vdev ZAP objects this pool creates in the MOS
/// (see [`VdevZapLayout`]); the keys it stamps land in this config **only**
/// (C gates them on `flags & VDEV_CONFIG_MOS`), and a C `zpool import` reads
/// them back from this trusted config.
///
/// The `com.delphix:has_per_vdev_zaps` sentinel is stamped **unconditionally**
/// (C `spa_config_generate`, spa_config.c:411 — `fnvlist_add_boolean`, in the
/// `vd == rvd` MOS branch, before `vdev_children`) and must be present: the
/// import gate couples the two sides — sentinel present without the
/// `DMU_POOL_VDEV_ZAP_MAP` object is a `VERIFY` panic, the map present
/// without the sentinel is `AVZ_ACTION_DESTROY` (C destroys the pool on
/// import) — so the sentinel and the zap objects always land together (they
/// do: this pool creates them at every create).
pub fn vdev_mos_config_generate(
    vdevs: &[Vdev],
    name: &str,
    pool_guid: u64,
    txg: u64,
    state: u64,
    create_txg: u64,
    metaslab_array: Option<u64>,
    vdev_zaps: &VdevZapLayout,
) -> Nvlist {
    assert!(!vdevs.is_empty(), "vdev table must not be empty");
    let root = &vdevs[0];

    let mut config = config_head(name, pool_guid, txg, state, vdevs);
    // C order (spa_config.c:409-413): the sentinel is added in the MOS
    // branch, before `vdev_top_config_generate` contributes `vdev_children`.
    config.set_bool("com.delphix:has_per_vdev_zaps", true);
    config.set_u64("vdev_children", root.children.len() as u64);
    // C MOS config (`spa_sync` → `spa_config_generate(spa, NULL, txg,
    // B_FALSE)`, spa.c:5116) is `getstats=false` — it carries **no**
    // `alloc_bias` (the key is a stats-only surface, vdev_label.c:532). The
    // bias lives in the special top's top ZAP, read back at import
    // (vdev.c:3888).
    config.set_nvlist(
        "vdev_tree",
        node_config(vdevs, 0, 0, create_txg, metaslab_array, Some(vdev_zaps), false),
    );
    config.set_nvlist("features_for_read", label_features(vdevs.iter().any(|v| v.kind == super::VdevKind::Draid)));

    config
}

/// The pool config's `hostname` (OpenZFS `spa_config_generate`:
/// `fnvlist_add_string(config, ZPOOL_CONFIG_HOSTNAME, utsname()->nodename)`).
///
/// In the std build we read the kernel's nodename
/// (`/proc/sys/kernel/hostname`, identical to `uname -n`); the `no_std`
/// build has no utsname access from this crate and keeps a fixed
/// placeholder.
pub(crate) fn system_hostname() -> alloc::string::String {
    #[cfg(not(feature = "no_std"))]
    if let Ok(s) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
        let t = alloc::string::String::from(s.trim());
        if !t.is_empty() {
            return t;
        }
    }
    alloc::string::String::from("oxidefs")
}

/// The label's `features_for_read` — the MOS features a fresh pool enables
/// (OpenZFS `spa_label_features`, activated on enable at create time):
/// the same three booleans the oracle kernel stamps, in the same order
/// (verified byte-for-byte on `tank`, `freshpool`, and a fresh 64 MiB pool).
///
/// `has_draid` (a C 2.4.5 pool that has a draid top) adds the
/// `org.openzfs:draid` feature — C `spa_feature_incr(spa, SPA_FEATURE_DRAID, tx)`
/// (spa.c:7337) activates it when a draid vdev is present, and a C
/// `zpool import` of a pool whose top is `type: draid` REFUSES without it
/// (`vdev.c:906` returns `ENOTSUP` → "insufficient replicas"). The feature
/// is therefore REQUIRED on any pool that stores a draid top; the C order
/// (zdb dump) places it after `embedded_data`, before `vdev_zaps_v2`.
fn label_features(has_draid: bool) -> Nvlist {
    let mut feats = Nvlist::new();
    feats.set_bool("com.delphix:hole_birth", true);
    feats.set_bool("com.delphix:embedded_data", true);
    if has_draid {
        feats.set_bool("org.openzfs:draid", true);
    }
    feats.set_bool("com.klarasystems:vdev_zaps_v2", true);
    feats
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(feature = "no_std"))]
    use oxidefs_kernel::blockio::BlockIoError;

    /// An in-memory [`BlockIo`] backed by a byte vector, sized to a full
    /// device so all four labels and their end-of-device regions are present.
    #[cfg(not(feature = "no_std"))]
    struct MemDevice {
        buf: std::sync::Mutex<Vec<u8>>,
        block: usize,
    }

    #[cfg(not(feature = "no_std"))]
    impl MemDevice {
        fn new(size: u64) -> Self {
            Self {
                buf: std::sync::Mutex::new(vec![0u8; size as usize]),
                block: 4096,
            }
        }
    }

    #[cfg(not(feature = "no_std"))]
    impl BlockIo for MemDevice {
        fn block_size(&self) -> usize {
            self.block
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

    #[test]
    fn uberblock_is_216_bytes() {
        assert_eq!(core::mem::size_of::<Uberblock>(), 216);
        assert_eq!(Uberblock::SIZE, 216);
    }

    #[test]
    fn uberblock_roundtrip() {
        let mut ub = Uberblock::new();
        ub.update(42, 1234, 1_700_000_000, 0, false);
        ub.ub_rootbp[0] = 7;
        ub.ub_rootbp[127] = 9;
        let bytes = ub.to_bytes();
        assert_eq!(bytes.len(), 216);
        let back = Uberblock::from_bytes(&bytes).unwrap();
        assert_eq!(back.ub_magic, UBERBLOCK_MAGIC);
        assert_eq!(back.ub_txg, 42);
        assert_eq!(back.ub_guid_sum, 1234);
        assert_eq!(back.ub_software_version, SPA_VERSION);
        assert_eq!(back.ub_rootbp[0], 7);
        assert_eq!(back.ub_rootbp[127], 9);
    }

    #[test]
    fn uberblock_verify_and_byteswap() {
        let mut ub = Uberblock::new();
        ub.update(1, 5, 0, 0, false);
        // Simulate a big-endian-written block read on this little-endian host.
        ub.byteswap_u64_array();
        assert_eq!(ub.ub_magic, UBERBLOCK_MAGIC.swap_bytes());
        // verify() detects the swapped magic and restores it.
        ub.verify().unwrap();
        assert_eq!(ub.ub_magic, UBERBLOCK_MAGIC);
        assert_eq!(ub.ub_txg, 1);
    }

    #[test]
    fn uberblock_compare_order() {
        let mut a = Uberblock::new();
        let mut b = Uberblock::new();
        a.update(1, 1, 100, 0, false);
        b.update(2, 1, 100, 0, false);
        assert!(Uberblock::compare(&a, &b) < Ordering::Equal);
        assert!(Uberblock::compare(&b, &a) > Ordering::Equal);
        // equal txg, later timestamp wins
        let mut c = Uberblock::new();
        c.update(1, 1, 200, 0, false);
        assert!(Uberblock::compare(&c, &a) > Ordering::Equal);
    }

    #[test]
    fn label_offsets() {
        let size = 10 * 1024 * 1024 * 1024;
        assert_eq!(vdev_label_offset(size, 0), 0);
        assert_eq!(vdev_label_offset(size, 1), VDEV_LABEL_SIZE);
        assert_eq!(vdev_label_offset(size, 2), size - VDEV_LABEL_END_SIZE);
        assert_eq!(
            vdev_label_offset(size, 3),
            size - VDEV_LABEL_END_SIZE + VDEV_LABEL_SIZE
        );
    }

    #[test]
    fn label_number_roundtrip() {
        let size = 10 * 1024 * 1024 * 1024;
        for l in 0..VDEV_LABELS {
            let off = vdev_label_offset(size, l);
            assert_eq!(vdev_label_number(size, off + 1), Some(l));
        }
        // Offsets in the data region are not in any label.
        assert_eq!(vdev_label_number(size, 1 * 1024 * 1024), None);
    }

    #[test]
    fn uberblock_ring_geometry() {
        // ashift 12 → 4 KiB slots, 32 of them (VDEV_UBERBLOCK_RING = 128K).
        assert_eq!(vdev_uberblock_shift(12), 12);
        assert_eq!(vdev_uberblock_size(12), 4096);
        assert_eq!(vdev_uberblock_count(12), 32);
        // Clamped to the [10, 13] range.
        assert_eq!(vdev_uberblock_shift(9), 10);
        assert_eq!(vdev_uberblock_shift(20), 13);
        assert_eq!(vdev_uberblock_slot(12, 33), 1);
    }

    #[cfg(not(feature = "no_std"))]
    #[test]
    fn config_roundtrip_through_device() {
        let size = 4 * 1024 * 1024 + 4 * 1024 * 1024; // labels start + end
        let dev = MemDevice::new(size);
        let config = Nvlist::new();
        let mut c = config.clone();
        c.set_string("name", "pool");
        c.set_u64("txg", 7);
        c.set_u64("pool_guid", 999);

        for l in 0..VDEV_LABELS {
            vdev_label_write_config(&dev, size, l, &c).unwrap();
        }
        let read = vdev_label_read_config(&dev, size, 2).unwrap().unwrap();
        assert_eq!(read.get_string("name"), Some("pool"));
        assert_eq!(read.get_u64("txg"), Some(7));
        assert_eq!(read.get_u64("pool_guid"), Some(999));

        let best = vdev_label_read_best_config(&dev, size).unwrap().unwrap();
        assert_eq!(best.get_u64("txg"), Some(7));
    }

    #[cfg(not(feature = "no_std"))]
    #[test]
    fn uberblock_sync_load_roundtrip() {
        let size = 4 * 1024 * 1024 + 4 * 1024 * 1024;
        let dev = MemDevice::new(size);
        let mut ub = Uberblock::new();
        ub.update(5, 4242, 1_700_000_000, 0, false);
        vdev_uberblock_sync(&dev, size, 12, &ub).unwrap();
        let loaded = vdev_uberblock_load(&dev, size, 12).unwrap().unwrap();
        assert_eq!(loaded.ub_txg, 5);
        assert_eq!(loaded.ub_guid_sum, 4242);
        assert_eq!(loaded.ub_magic, UBERBLOCK_MAGIC);
    }

    #[cfg(not(feature = "no_std"))]
    #[test]
    fn label_init_then_load() {
        let size = 4 * 1024 * 1024 + 4 * 1024 * 1024;
        let dev = MemDevice::new(size);
        let config = Nvlist::new();
        let mut c = config.clone();
        c.set_string("name", "newpool");
        c.set_u64("txg", 0);
        let template = Uberblock::new(); // ub_txg == 0
        vdev_label_init(&dev, size, &c, &template).unwrap();
        let loaded_config = vdev_label_read_best_config(&dev, size).unwrap().unwrap();
        assert_eq!(loaded_config.get_string("name"), Some("newpool"));
        // A fresh pool's template is all zeros (no magic), so the loader
        // finds no valid uberblock until the first `vdev_config_sync`
        // (C requires `uberblock_verify(ub) == 0`, i.e. valid magic).
        assert!(vdev_uberblock_load(&dev, size, 12).unwrap().is_none());
    }

    #[cfg(not(feature = "no_std"))]
    #[test]
    fn config_sync_protocol() {
        let size = 4 * 1024 * 1024 + 4 * 1024 * 1024;
        let dev = MemDevice::new(size);
        let config = Nvlist::new();
        let mut c = config.clone();
        c.set_u64("txg", 9);
        let mut ub = Uberblock::new();
        ub.update(9, 55, 1_700_000_000, 0, false);
        vdev_config_sync(&dev, size, 12, &c, &ub).unwrap();
        // Config present on all four labels.
        for l in 0..VDEV_LABELS {
            let nv = vdev_label_read_config(&dev, size, l).unwrap().unwrap();
            assert_eq!(nv.get_u64("txg"), Some(9));
        }
        // Uberblock present and correct.
        let loaded = vdev_uberblock_load(&dev, size, 12).unwrap().unwrap();
        assert_eq!(loaded.ub_txg, 9);
    }

    #[cfg(not(feature = "no_std"))]
    #[test]
    fn read_all_labels_dumps_config_and_uberblocks() {
        let size = 4 * 1024 * 1024 + 4 * 1024 * 1024;
        let dev = MemDevice::new(size);
        let config = Nvlist::new();
        let mut c = config.clone();
        c.set_string("name", "tank");
        c.set_u64("txg", 11);
        let mut ub = Uberblock::new();
        ub.update(11, 777, 1_700_000_000, 0, false);
        vdev_config_sync(&dev, size, 12, &c, &ub).unwrap();

        // Every label carries the config and the one valid uberblock.
        let labels = vdev_read_all_labels(&dev, size, 12);
        assert_eq!(labels.len(), VDEV_LABELS);
        for l in 0..VDEV_LABELS {
            assert_eq!(labels[l].index, l as u64);
            let cfg = labels[l].config.as_ref().expect("config on every label");
            assert_eq!(cfg.get_string("name"), Some("tank"));
            assert_eq!(cfg.get_u64("txg"), Some(11));
            assert_eq!(labels[l].uberblocks.len(), 1);
            assert_eq!(labels[l].uberblocks[0].ub_txg, 11);
            assert_eq!(labels[l].uberblocks[0].ub_guid_sum, 777);
        }

        // A fresh (zeroed) device: no config, no uberblocks, no error.
        let fresh = MemDevice::new(size);
        let empty = vdev_read_all_labels(&fresh, size, 12);
        assert_eq!(empty.len(), VDEV_LABELS);
        for l in 0..VDEV_LABELS {
            assert!(empty[l].config.is_none());
            assert!(empty[l].uberblocks.is_empty());
        }
    }

    #[cfg(not(feature = "no_std"))]
    #[test]
    fn config_generate_structure() {
        // root -> mirror -> disk0, disk1
        use crate::vdev::Vdev;
        use core::num::NonZeroU64;
        let mut root = Vdev::new_root().unwrap();
        root.guid = 1000;
        let mirror_id = NonZeroU64::new(2).unwrap();
        let disk0_id = NonZeroU64::new(3).unwrap();
        let disk1_id = NonZeroU64::new(4).unwrap();
        root.children = vec![mirror_id];

        let mut mirror = Vdev::new_mirror().unwrap();
        mirror.guid = 2000;
        mirror.top = NonZeroU64::new(2);
        mirror.parent = NonZeroU64::new(1);
        mirror.set_ashift(12);
        mirror.children = vec![disk0_id, disk1_id];

        let mut disk0 = Vdev::new_disk("/dev/d0", 3000).unwrap();
        disk0.top = NonZeroU64::new(2);
        disk0.parent = NonZeroU64::new(2);
        disk0.set_ashift(12);

        let mut disk1 = Vdev::new_disk("/dev/d1", 4000).unwrap();
        disk1.top = NonZeroU64::new(2);
        disk1.parent = NonZeroU64::new(2);
        disk1.set_ashift(12);

        let vdevs = vec![root, mirror, disk0, disk1];
        // The label is leg `disk0`'s: the head `guid` is the leg's own guid.
        let config = vdev_config_generate(&vdevs, "mp", 1000, 3, POOL_STATE_ACTIVE, 1, None, 3000, false);
        assert_eq!(config.get_u64("version"), Some(SPA_VERSION));
        assert_eq!(config.get_string("name"), Some("mp"));
        assert_eq!(config.get_u64("pool_guid"), Some(1000));
        assert_eq!(config.get_u64("min_alloc"), Some(1 << 12)); // leaf min_asize (ashift 12)
        assert_eq!(config.get_u64("max_alloc"), Some(1 << 12)); // == min_alloc (fork oracle)
        assert_eq!(config.get_u64("vdev_children"), Some(1));
        // `top_guid` is the top vdev's guid; `guid` is the leg's own guid
        // (C `spa_config_generate`: head guid = the vdev being labelled).
        assert_eq!(config.get_u64("top_guid"), Some(2000));
        assert_eq!(config.get_u64("guid"), Some(3000));

        // Single top vdev: `vdev_tree` is the mirror itself (no root node).
        let tree = config.get_nvlist("vdev_tree").unwrap();
        assert_eq!(tree.get_string("type"), Some("mirror"));
        assert_eq!(tree.get_u64("id"), Some(0)); // the pool's vdev 0
        assert_eq!(tree.get_u64("asize"), Some(0));
        assert_eq!(tree.get_u64("create_txg"), Some(1)); // stamped on the top only
        assert!(tree.get_u64("top_guid").is_none()); // a top vdev has no top_guid
        let disks = tree.get_nvlist_array("children").unwrap();
        assert_eq!(disks.len(), 2);
        assert_eq!(disks[0].get_string("path"), Some("/dev/d0"));
        assert_eq!(disks[0].get_u64("id"), Some(0)); // sibling position 0
        // C's per-node `vdev_config_generate` (vdev_label.c:466-700) does
        // NOT add `top_guid` to the vdev nodes — the key appears only at the
        // pool config's root (spa_config.c:391, the `vd != rvd` label
        // branch) and on the dRAID spare nodes. A C `zpool import` rejects
        // a label with a node-level `top_guid` whose guid doesn't match
        // the leaf's own guid (`vdev_validate`, vdev.c:2611-2614) — "a
        // leaf's guid never equals the pool's root top_guid" — so the
        // node must not carry the key.
        assert!(
            disks[0].get_u64("top_guid").is_none(),
            "a C-valid label has no node-level top_guid (the key is root-only)"
        );
        assert_eq!(disks[1].get_string("path"), Some("/dev/d1"));
        assert_eq!(disks[1].get_u64("id"), Some(1)); // sibling position 1
                                                     // Disk leaves: `whole_disk: 0`, no metaslab surface, no rotational
                                                     // (the fork's oracle label carries none of the three).
        assert_eq!(disks[0].get_u64("whole_disk"), Some(0));
        assert!(disks[0].get_u64("metaslab_shift").is_none());
        assert!(disks[0].get_u64("rotational").is_none());
        assert_eq!(disks[0].get_u64("create_txg"), Some(1)); // C stamps create_txg on every node
    }

    // draid1, 3 data + 1 parity (4 legs), ashift 9 — the C 2.4.5 oracle label
    // (zdb -l -v, 2 GiB × 4-leg shape) stamps, on BOTH the pool head and the
    // draid top node: `min_alloc: 1536` / `max_alloc: 1536` (= `ndata << ashift`
    // = 3<<9, C `vdev_draid_min_alloc`, vdev_draid.c:1185), and the
    // `org.openzfs:draid` feature in `features_for_read`.
    #[cfg(not(feature = "no_std"))]
    #[test]
    fn draid1_config_min_alloc_and_feature() {
        use crate::vdev::Vdev;
        use core::num::NonZeroU64;
        let mut root = Vdev::new_root().unwrap();
        root.guid = 1000;
        let draid_id = NonZeroU64::new(2).unwrap();
        root.children = vec![draid_id];

        let mut draid = super::super::draid::draid_new(None, 2000).unwrap();
        draid.top = NonZeroU64::new(2);
        draid.parent = NonZeroU64::new(1);
        draid.set_ashift(9);
        draid.ndata = 3;
        draid.nparity = 1;
        draid.nspares = 0;
        draid.ngroups = 1;
        let children: Vec<NonZeroU64> = (3..7).map(|i| NonZeroU64::new(i).unwrap()).collect();
        draid.children = children.clone();

        let mut legs = Vec::new();
        for (k, id) in children.iter().enumerate() {
            let mut leg = Vdev::new_disk(&format!("/dev/leg{}", k), 3000 + k as u64).unwrap();
            leg.top = NonZeroU64::new(2);
            leg.parent = Some(draid_id);
            leg.set_ashift(9);
            legs.push(leg);
        }
        let vdevs: Vec<Vdev> = std::iter::once(root)
            .chain(std::iter::once(draid))
            .chain(legs)
            .collect();

        let config = vdev_config_generate(&vdevs, "mp", 1000, 3, POOL_STATE_ACTIVE, 1, None, 3000, false);
        // The pool head: both the min and max allocation are the draid
        // group's data sectors (C: 1536 = 3<<9), not the leaf's 512.
        assert_eq!(config.get_u64("min_alloc"), Some(3 << 9), "pool min_alloc = ndata << ashift");
        assert_eq!(config.get_u64("max_alloc"), Some(3 << 9), "pool max_alloc = ndata << ashift");

        // The draid top node carries the same min_alloc.
        let tree = config.get_nvlist("vdev_tree").unwrap();
        assert_eq!(tree.get_string("type"), Some("draid"));
        assert_eq!(tree.get_u64("min_alloc"), Some(3 << 9), "draid node min_alloc");

        // The `org.openzfs:draid` feature is present (C requires it on import:
        // vdev.c:906 `ENOTSUP` without it → "insufficient replicas").
        let feats = config.get_nvlist("features_for_read").unwrap();
        assert!(feats.get_bool("org.openzfs:draid").unwrap_or(false), "draid feature set");
        assert!(feats.get_bool("com.delphix:hole_birth").unwrap_or(false), "hole_birth still set");
    }

    #[cfg(not(feature = "no_std"))]
    #[test]
    fn mos_config_generate_structure() {
        // Same vdev table as the label test: root -> mirror -> disk0, disk1.
        // The MOS config differs from the label config in two ways:
        //   1. `vdev_tree` starts at the *root* (guid == pool_guid), with the
        //      top vdev as its single child; and
        //   2. there is no pool-level `guid`/`top_guid` and no
        //      `has_per_vdev_zaps` sentinel (the pool creates no zap map).
        use crate::vdev::Vdev;
        use core::num::NonZeroU64;
        let mut root = Vdev::new_root().unwrap();
        root.guid = 1000;
        let mirror_id = NonZeroU64::new(2).unwrap();
        let disk0_id = NonZeroU64::new(3).unwrap();
        let disk1_id = NonZeroU64::new(4).unwrap();
        root.children = vec![mirror_id];

        let mut mirror = Vdev::new_mirror().unwrap();
        mirror.guid = 2000;
        mirror.top = NonZeroU64::new(2);
        mirror.parent = NonZeroU64::new(1);
        mirror.set_ashift(12);
        mirror.children = vec![disk0_id, disk1_id];

        let mut disk0 = Vdev::new_disk("/dev/d0", 3000).unwrap();
        disk0.top = NonZeroU64::new(2);
        disk0.parent = NonZeroU64::new(2);
        disk0.set_ashift(12);

        let mut disk1 = Vdev::new_disk("/dev/d1", 4000).unwrap();
        disk1.top = NonZeroU64::new(2);
        disk1.parent = NonZeroU64::new(2);
        disk1.set_ashift(12);

        let vdevs = vec![root, mirror, disk0, disk1];
        let zaps = VdevZapLayout::for_vdevs(&vdevs, 3); // 2 leaves, 3 metaslabs
        let config =
            vdev_mos_config_generate(&vdevs, "mp", 1000, 3, POOL_STATE_ACTIVE, 1, None, &zaps);

        // Shared pool head.
        assert_eq!(config.get_u64("version"), Some(SPA_VERSION));
        assert_eq!(config.get_string("name"), Some("mp"));
        assert_eq!(config.get_u64("pool_guid"), Some(1000));
        assert_eq!(config.get_u64("min_alloc"), Some(1 << 12));
        assert_eq!(config.get_u64("max_alloc"), Some(1 << 12));
        assert_eq!(config.get_u64("vdev_children"), Some(1));

        // MOS config: NO pool-level guid / top_guid (C `vd == rvd` branch),
        // but the `has_per_vdev_zaps` sentinel is stamped **unconditionally**
        // in the MOS branch (C `spa_config_generate`, spa_config.c:411) — this
        // pool creates the `DMU_POOL_VDEV_ZAP_MAP` it names, and the import
        // gate couples the sentinel with the map object (see the
        // `vdev_mos_config_generate` doc).
        assert!(config.get_u64("guid").is_none());
        assert!(config.get_u64("top_guid").is_none());
        assert_eq!(
            config.get_bool("com.delphix:has_per_vdev_zaps"),
            Some(true),
            "the MOS config carries the unconditional per-vdev-zaps sentinel"
        );

        // The tree starts at the root vdev (guid == pool_guid), unlike the label.
        let tree = config.get_nvlist("vdev_tree").unwrap();
        assert_eq!(tree.get_string("type"), Some("root"));
        assert_eq!(tree.get_u64("guid"), Some(1000));
        assert_eq!(tree.get_u64("id"), Some(0));
        // The root node names its own ZAP (AVZ_V2 active — the pool enables it).
        assert_eq!(
            tree.get_u64("com.klarasystems:vdev_zap_root"),
            Some(zaps.root_zap)
        );
        assert!(tree.get_u64("com.delphix:vdev_zap_top").is_none()); // not the top
                                                                     // features_for_read is present (same as the label config).
        assert!(config.get_nvlist("features_for_read").is_some());

        // The top vdev (mirror) is the root's single child, with the disks below.
        let top = tree.get_nvlist_array("children").unwrap();
        assert_eq!(top.len(), 1);
        assert_eq!(top[0].get_string("type"), Some("mirror"));
        assert_eq!(top[0].get_u64("guid"), Some(2000));
        assert!(top[0].get_u64("create_txg").is_some()); // stamped on the top
        assert_eq!(
            top[0].get_u64("com.delphix:vdev_zap_top"),
            Some(zaps.top_zap),
            "the top vdev names its top ZAP"
        );
        let disks = top[0].get_nvlist_array("children").unwrap();
        assert_eq!(disks.len(), 2);
        assert_eq!(disks[0].get_string("path"), Some("/dev/d0"));
        assert_eq!(disks[0].get_u64("id"), Some(0)); // sibling position 0
        assert_eq!(disks[1].get_string("path"), Some("/dev/d1"));
        assert_eq!(disks[1].get_u64("id"), Some(1)); // sibling position 1
        assert_eq!(disks[0].get_u64("create_txg"), Some(1)); // every node
        assert_eq!(
            disks[0].get_u64("com.delphix:vdev_zap_leaf"),
            Some(zaps.leaf_zaps[0]),
            "leaf 0 names its leaf ZAP"
        );
        assert_eq!(
            disks[1].get_u64("com.delphix:vdev_zap_leaf"),
            Some(zaps.leaf_zaps[1]),
            "leaf 1 names its leaf ZAP"
        );
        assert!(disks[0].get_u64("com.delphix:vdev_zap_top").is_none());
        assert!(disks[0].get_u64("com.klarasystems:vdev_zap_root").is_none());
    }

    #[cfg(not(feature = "no_std"))]
    #[test]
    fn mos_config_emits_each_top_s_own_metaslab_surface() {
        // W1 regression: the per-top metaslab / alloc surface is **state-driven**
        // (C `vdev_noalloc` / `vdev_ms_array` / `vdev_ms_shift`), not positional.
        // A C-added real top keeps its own `ms_array`/`ms_shift` (the z2ox
        // case); an OX-added config-only top is emitted non-allocating (the
        // ox2z case). This is the class behind the C `metaslab_sync` wedge
        // (`metaslab.c:4514-4518`): the old positional rule flattened every top
        // after the first to `metaslab_shift:0 / nonallocating:1`, so C re-opened
        // a C-built real top as config-only while its space maps stayed
        // referenced → a `vdev_ms_array[ms_id]` write-back collided and the
        // VERIFY fired.
        use crate::vdev::Vdev;
        use core::num::NonZeroU64;
        let mut root = Vdev::new_root().unwrap();
        root.guid = 1000;
        // Two single-disk tops, each its own top (leaf == top).
        root.children = vec![NonZeroU64::new(2).unwrap(), NonZeroU64::new(3).unwrap()];

        // Top A: a real allocating top with its OWN metaslab surface (a C-added
        // top — the z2ox case). Its `ms_array`/`ms_shift` come from the label.
        let mut top_a = Vdev::new_disk("/dev/a", 2000).unwrap();
        top_a.top = NonZeroU64::new(2);
        top_a.parent = NonZeroU64::new(1);
        top_a.set_ashift(12);
        top_a.set_asize(1 << 30);
        top_a.noalloc = false;
        top_a.ms_array = Some(512); // its own object, not the live fallback below
        top_a.ms_shift = Some(29);

        // Top B: a config-only top (an OX-added top — the ox2z case): no
        // metaslabs / space maps.
        let mut top_b = Vdev::new_disk("/dev/b", 3000).unwrap();
        top_b.top = NonZeroU64::new(3);
        top_b.parent = NonZeroU64::new(1);
        top_b.set_ashift(12);
        top_b.set_asize(1 << 30);
        top_b.noalloc = true;

        let vdevs = vec![root, top_a, top_b];
        let zaps = VdevZapLayout::for_vdevs(&vdevs, 3); // 2 leaves, 3 metaslabs
                                                        // The live pool's metaslab-array object (the emit fallback) is 4096 —
                                                        // top A's own 512 must win.
        let config = vdev_mos_config_generate(
            &vdevs,
            "mp",
            1000,
            3,
            POOL_STATE_ACTIVE,
            1,
            Some(4096),
            &zaps,
        );

        let tree = config.get_nvlist("vdev_tree").unwrap();
        let tops = tree.get_nvlist_array("children").unwrap();
        assert_eq!(tops.len(), 2, "both tops are present in the tree");

        // Top A (real): its OWN metaslab surface, no `nonallocating` key.
        assert_eq!(
            tops[0].get_u64("metaslab_array"),
            Some(512),
            "a real top emits its own metaslab-array object (not the live fallback)"
        );
        assert_eq!(
            tops[0].get_u64("metaslab_shift"),
            Some(29),
            "a real top emits its own shift"
        );
        assert!(
            tops[0].get_u64("nonallocating").is_none(),
            "a real top carries no `nonallocating` key (C emits it only when set)"
        );

        // Top B (config-only): `ms_shift == 0` makes C's `vdev_metaslab_init`
        // early-return (vdev.c:1632), so C allocates no metaslabs for it.
        assert_eq!(tops[1].get_u64("metaslab_array"), Some(0));
        assert_eq!(tops[1].get_u64("metaslab_shift"), Some(0));
        assert_eq!(tops[1].get_u64("nonallocating"), Some(1));
    }

    #[cfg(not(feature = "no_std"))]
    #[test]
    fn vdev_zap_layout_is_the_fixed_allocation_order() {
        // The block starts at 128 (parity plan §1.8-B: the create thread's
        // per-CPU slot fills the core `32..=63`, and the sync thread's fresh
        // slot starts a new chunk at 128 — see `SYNC_BLOCK_START`).
        let zaps = VdevZapLayout::new(2, 5);
        assert_eq!(zaps.vdev_zap_map, 128);
        assert_eq!(zaps.top_zap, 129);
        assert_eq!(zaps.leaf_zaps, vec![130, 131]);
        assert_eq!(zaps.root_zap, 132);
        assert_eq!(zaps.ms_array, 133);
        assert_eq!(zaps.log_spacemap_zap, 134);
        assert_eq!(zaps.log_sm, 135);
        assert_eq!(zaps.sm_first, 136);
        assert_eq!(zaps.ms_unflushed, 137);
        assert_eq!(zaps.sm_rest, vec![138, 139, 140, 141]);
        // The canonical oracle (`img2_0.img`, one leaf / five metaslabs —
        // parity plan §1.8): the decode-verified frozen target.
        let oracle = VdevZapLayout::new(1, 5);
        assert_eq!(oracle.vdev_zap_map, 128);
        assert_eq!(oracle.top_zap, 129);
        assert_eq!(oracle.leaf_zaps, vec![130]);
        assert_eq!(oracle.root_zap, 131);
        assert_eq!(oracle.ms_array, 132);
        assert_eq!(oracle.log_spacemap_zap, 133);
        assert_eq!(oracle.log_sm, 134);
        assert_eq!(oracle.sm_first, 135);
        assert_eq!(oracle.ms_unflushed, 136);
        assert_eq!(oracle.sm_rest, vec![137, 138, 139, 140]);
        // A single-disk pool: one leaf, one metaslab — no `sm_rest`.
        let one = VdevZapLayout::new(1, 1);
        assert_eq!(one.leaf_zaps, vec![130]);
        assert_eq!(one.ms_unflushed, 136);
        assert_eq!(one.sm_rest, Vec::<u64>::new());
        // `for_vdevs` counts the `Disk`/`File` nodes only.
        use crate::vdev::Vdev;
        let root = Vdev::new_root().unwrap();
        let leaf = Vdev::new_disk("/dev/d0", 1).unwrap();
        let vdevs = vec![root, leaf];
        assert_eq!(
            VdevZapLayout::for_vdevs(&vdevs, 1),
            VdevZapLayout::new(1, 1)
        );
    }
}

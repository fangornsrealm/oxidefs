//! # Layer 4 — `dmu::spacemap`: the space-map codec + allocator state (C `space_map`)
//!
//! The byte-for-byte mirror of the OpenZFS / Klaras space-map format
//! (`include/sys/space_map.h`) plus the in-memory state machine that allocates
//! and frees space within one map. This is K9's **Work Item A**: the
//! self-contained, byte-critical foundation the metaslab layer (Work Item B) and
//! the A→B import / B→A write paths (Work Items C/E) build on.
//!
//! ## On-disk layout (verified against `include/sys/space_map.h` and
//! `module/zfs/space_map.c`)
//!
//! A space-map object's **dnode bonus buffer** holds the `space_map_phys_t`
//! header (`dmu_bonus_hold` in `space_map_open_impl`); the object **body**
//! starts with the packed entry words (object offset 0). The header is stored
//! as `SPACE_MAP_SIZE_V0` (24 B, pools without the histogram feature) or the
//! full 320 B (`SPA_FEATURE_SPACEMAP_HISTOGRAM`), and both sizes are accepted
//! on read.
//!
//! All offsets/runs are in units of `2^sm_shift` (`sm_shift = vdev_ashift`):
//!
//! - **one-word** entry — `|0| offset(47b) | type(1b) | run(15b) |`
//!   (`SM_OFFSET_BITS = 47` @ bit 16, `SM_TYPE` @ bit 15, `SM_RUN_BITS = 15` @
//!   bit 0; the run is stored as `run - 1`, max run `SM_RUN_MAX = 2^15`);
//! - **two-word** entry — word0 `|11| pad(2b) | run(36b) | vdev(24b) |`,
//!   word1 `|type(1b) | offset(63b) |` (`SM2_RUN_BITS = 36` @ bit 24,
//!   `SM2_VDEV` @ bit 0, `SM2_TYPE` @ bit 63, `SM2_OFFSET_BITS = 63` @ bit 0,
//!   max run `SM2_RUN_MAX = 2^36`);
//! - **debug** entry — `|10| act(2b) | syncpass(10b) | txg(50b) |` (carries the
//!   txg/sync-pass, and is also used to pad a block so a two-word entry never
//!   straddles a block boundary; padding debug entries have `txg = 0`).
//!
//! `SM_ALLOC = 0`, `SM_FREE = 1`. A one-word entry is used when the offset fits
//! 47 bits, the run fits 15 bits, and no vdev id is recorded (single-vdev
//! maps); otherwise the two-word form.
//!
//! ## Decode/encode semantics (C-faithful)
//!
//! - A space map is a **delta log over an all-FREE base**: the unread portion
//!   of the map is implicitly FREE (C's `space_map_load` starts from the whole
//!   map FREE and applies entries). Decoding applies the words **in on-disk
//!   order** to the all-FREE base (order matters: an ALLOC after a FREE of the
//!   same region re-allocates it).
//! - **Every word within `smp_length` is an entry** — a zero word is a valid
//!   one-word entry `SM_ALLOC @ offset 0, run 1` (C: "an entry that is 0 is a
//!   valid one (ALLOC for range [0x0:0x200])", `space_map.c`). Decode is
//!   therefore *length-driven* (exactly `smp_length / 8` words), never
//!   zero-skipping.
//! - `smp_length` is the **byte count of the entry data** (grows by 8 per word
//!   written, including debug pads); `smp_alloc` is the authoritative
//!   allocated-space counter (units of `2^sm_shift`).
//! - Runs longer than a one-word entry can hold are **split into ≤ 2^15-unit
//!   one-word entries** (C's default, non-`SPACEMAP_V2` encoding); two-word
//!   entries are emitted only for offsets ≥ 2^47 or runs > 2^36.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc::vec::Vec` for the entry list, no I/O (reading/writing
//! the object to the vdev is the metaslab / DMU's job — this is the pure codec +
//! state machine).
//!
//! ## Endianness
//!
//! Integer words are written **little-endian** (matching the host and the
//! `to_le_bytes` convention in [`crate::dmu::space`]); bit-field positions are
//! within the 64-bit word and independent of byte order.

use alloc::vec;
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult};

// ─────────────────────────────────────────────────────────────────────
// Constants (include/sys/space_map.h, include/sys/spa.h)
// ─────────────────────────────────────────────────────────────────────

/// `SPACE_MAP_SIZE_V0` — the original header size for back-compat: the first
/// three words (`smp_object`, `smp_length`, `smp_alloc`).
pub const SPACE_MAP_SIZE_V0: usize = 3 * 8;
/// `SPACE_MAP_HISTOGRAM_SIZE` — the number of free-region size buckets.
pub const SPACE_MAP_HISTOGRAM_SIZE: usize = 32;
/// `SPACE_MAP_PHYS_SIZE` — the full on-disk header (`space_map_phys_t`) in bytes.
pub const SPACE_MAP_PHYS_SIZE: usize = SPACE_MAP_SIZE_V0 + 5 * 8 + 8 * SPACE_MAP_HISTOGRAM_SIZE;

/// `SPA_VDEVBITS` — the vdev-id field width (24 bits).
pub const SPA_VDEVBITS: u64 = 24;
/// `SM_NO_VDEVID` — the sentinel "no vdev id" value (`1 << SPA_VDEVBITS`).
pub const SM_NO_VDEVID: u32 = 1 << SPA_VDEVBITS;

// one-word entry bit layout
const SM1_OFFSET_SHIFT: u32 = 16;
const SM1_OFFSET_BITS: u32 = 47;
const SM1_TYPE_SHIFT: u32 = 15;
const SM1_RUN_SHIFT: u32 = 0;
const SM1_RUN_BITS: u32 = 15;
/// `SM_RUN_MAX` — the largest run a one-word entry can encode (`2^15` units;
/// stored as `run - 1` in 15 bits).
const SM_RUN_MAX: u64 = 1 << SM1_RUN_BITS;

// two-word entry bit layout
const SM2_RUN_SHIFT: u32 = 24; // SPA_VDEVBITS
const SM2_RUN_BITS: u32 = 36;
const SM2_VDEV_SHIFT: u32 = 0;
const SM2_VDEV_BITS: u32 = 24; // SPA_VDEVBITS
const SM2_TYPE_SHIFT: u32 = 63;
const SM2_OFFSET_BITS: u32 = 63;
/// `SM2_RUN_MAX` — the largest run a two-word entry can encode (`2^36` units).
const SM2_RUN_MAX: u64 = 1 << SM2_RUN_BITS;

/// The two-bit tag prefix of a word, at bits [63, 62].
#[must_use]
const fn sm_prefix(w: u64) -> u16 {
    ((w >> 62) & 0x3) as u16
}

// ─────────────────────────────────────────────────────────────────────
// Bit-field helpers (positions within the u64 word)
// ─────────────────────────────────────────────────────────────────────

/// Extract the `bits`-wide field beginning at bit `shift`.
#[must_use]
const fn bf_get(w: u64, shift: u32, bits: u32) -> u64 {
    let m: u64 = if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    (w >> shift) & m
}

/// Insert the `bits`-wide value `val` beginning at bit `shift`.
#[must_use]
const fn bf_set(mut w: u64, shift: u32, bits: u32, val: u64) -> u64 {
    let m: u64 = if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    w &= !(m << shift);
    w | ((val & m) << shift)
}

// ─────────────────────────────────────────────────────────────────────
// SpaceMapPhys — the C `space_map_phys_t` header (320 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `space_map_phys_t` — the space-map dnode **bonus** (320 bytes with
/// the `SPACEMAP_HISTOGRAM` feature, 24 bytes = `SPACE_MAP_SIZE_V0` without).
///
/// `#[repr(C)]`, byte-identical to C (the standard OpenZFS layout, shared with
/// the Klaras fork — see `PLAN_K9.md` §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct SpaceMapPhys {
    /// `smp_object` — object number; kept for backwards compatibility (unused).
    pub smp_object: u64,
    /// `smp_length` — the length of the **entry data** in bytes (grows by 8
    /// per word written, including debug pads; 0 for a fresh unwritten map).
    pub smp_length: u64,
    /// `smp_alloc` — space allocated from the map, in **bytes** (C
    /// `space_map_write` maintains it as `zfs_range_tree_space(rt)`, which is
    /// byte-based for a metaslab range tree).
    pub smp_alloc: u64,
    /// `smp_pad[5]` — reserved.
    pub smp_pad: [u64; 5],
    /// `smp_histogram[32]` — free-region size buckets (bucket `i` = number of
    /// free regions whose size is in `[2^(i+sm_shift), 2^(i+sm_shift+1))`).
    pub smp_histogram: [u64; SPACE_MAP_HISTOGRAM_SIZE],
}

impl SpaceMapPhys {
    /// A zeroed header (a fresh map: nothing allocated, no histogram).
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            smp_object: 0,
            smp_length: 0,
            smp_alloc: 0,
            smp_pad: [0; 5],
            smp_histogram: [0; SPACE_MAP_HISTOGRAM_SIZE],
        }
    }
}

impl SpaceMapPhys {
    /// Serialize the header to its on-disk `SPACE_MAP_PHYS_SIZE`-byte record.
    ///
    /// Each word is written little-endian (a no-op on a little-endian host,
    /// portable elsewhere).
    #[must_use]
    pub fn to_bytes(&self) -> [u8; SPACE_MAP_PHYS_SIZE] {
        let words: [u64; SPACE_MAP_PHYS_SIZE / 8] = core::array::from_fn(|i| match i {
            0 => self.smp_object,
            1 => self.smp_length,
            2 => self.smp_alloc,
            3..=7 => self.smp_pad[i - 3],
            8.. => self.smp_histogram[i - 8],
        });
        let mut out = [0u8; SPACE_MAP_PHYS_SIZE];
        for (i, w) in words.iter().enumerate() {
            out[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    /// Serialize the header to its `SPACE_MAP_SIZE_V0` (24-byte) back-compat
    /// record (pools without the `SPACEMAP_HISTOGRAM` feature).
    #[must_use]
    pub fn to_bytes_v0(&self) -> [u8; SPACE_MAP_SIZE_V0] {
        let mut out = [0u8; SPACE_MAP_SIZE_V0];
        for (i, w) in [self.smp_object, self.smp_length, self.smp_alloc]
            .iter()
            .enumerate()
        {
            out[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    /// Reconstruct the header from its on-disk record.
    ///
    /// Accepts the 24-byte `SPACE_MAP_SIZE_V0` form (pools without the
    /// histogram feature: `smp_pad` and `smp_histogram` are zeroed) and the
    /// full 320-byte form.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] if `bytes` is neither [`SPACE_MAP_SIZE_V0`] nor
    /// [`SPACE_MAP_PHYS_SIZE`] long.
    pub fn from_bytes(bytes: &[u8]) -> OxideResult<Self> {
        let word = |i: usize| -> u64 {
            let mut b = [0u8; 8];
            b.copy_from_slice(&bytes[i * 8..i * 8 + 8]);
            u64::from_le_bytes(b)
        };
        match bytes.len() {
            SPACE_MAP_SIZE_V0 => Ok(Self {
                smp_object: word(0),
                smp_length: word(1),
                smp_alloc: word(2),
                smp_pad: [0; 5],
                smp_histogram: [0; SPACE_MAP_HISTOGRAM_SIZE],
            }),
            SPACE_MAP_PHYS_SIZE => {
                let mut histogram = [0u64; SPACE_MAP_HISTOGRAM_SIZE];
                for (i, h) in histogram.iter_mut().enumerate() {
                    *h = word(8 + i);
                }
                Ok(Self {
                    smp_object: word(0),
                    smp_length: word(1),
                    smp_alloc: word(2),
                    smp_pad: [word(3), word(4), word(5), word(6), word(7)],
                    smp_histogram: histogram,
                })
            }
            _ => Err(Error::Corrupt),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// MapType / entries (the C `maptype_t` + `space_map_entry_t`)
// ─────────────────────────────────────────────────────────────────────

/// The C `maptype_t` — whether a space-map entry is allocated or free.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapType {
    /// `SM_ALLOC` (0).
    Alloc,
    /// `SM_FREE` (1).
    Free,
}

impl MapType {
    /// The on-disk bit value (`SM_ALLOC = 0`, `SM_FREE = 1`).
    #[must_use]
    pub const fn bits(self) -> u64 {
        match self {
            MapType::Alloc => 0,
            MapType::Free => 1,
        }
    }

    /// Build from the on-disk bit value (`0` → [`MapType::Alloc`], else
    /// [`MapType::Free`]).
    #[must_use]
    pub const fn from_bits(b: u64) -> Self {
        if b & 1 == 0 {
            MapType::Alloc
        } else {
            MapType::Free
        }
    }
}

/// A decoded data entry — one contiguous run within the map. Offsets and runs
/// are **local** (units of `2^sm_shift`) relative to the map's start, and not
/// byte offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpaceMapEntry {
    /// The entry type ([`MapType::Alloc`] / [`MapType::Free`]).
    pub typ: MapType,
    /// The vdev id (0 for single-vdev maps; [`SM_NO_VDEVID`] is the "none"
    /// sentinel — understood on decode, never emitted by this encoder).
    pub vdev: u32,
    /// Offset within the map, in units of `2^sm_shift`.
    pub offset: u64,
    /// Run length in units of `2^sm_shift`.
    pub run: u64,
}

impl SpaceMapEntry {
    /// Whether this entry fits the one-word form (no vdev, offset < 2^47,
    /// run ≤ `SM_RUN_MAX` = 2^15 units).
    #[must_use]
    pub fn fits_1word(&self) -> bool {
        self.vdev == 0 && self.offset < (1u64 << SM1_OFFSET_BITS) && self.run <= SM_RUN_MAX
    }

    /// Whether this entry fits a single two-word entry (run ≤ `SM2_RUN_MAX`
    /// = 2^36 units).
    #[must_use]
    pub fn fits_2word(&self) -> bool {
        self.vdev < SM_NO_VDEVID && self.run <= SM2_RUN_MAX
    }

    /// The number of 64-bit words this entry occupies on disk (1 or 2).
    #[must_use]
    pub fn words(&self) -> u8 {
        if self.fits_1word() {
            1
        } else {
            2
        }
    }
}

/// A decoded debug entry (memory-only / padding).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpaceMapDebugEntry {
    /// The debug action (2 bits).
    pub act: u16,
    /// The sync pass (10 bits).
    pub sync_pass: u16,
    /// The transaction group (lower 50 bits).
    pub txg: u64,
}

/// A decoded word, whether a data entry or a debug entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodedEntry {
    /// A data (alloc/free) entry.
    Data(SpaceMapEntry),
    /// A debug (padding) entry.
    Debug(SpaceMapDebugEntry),
}

// ─────────────────────────────────────────────────────────────────────
// Entry bit-packing (one-word / two-word / debug)
// ─────────────────────────────────────────────────────────────────────

/// Encode a one-word entry: `|0| offset(47) | type(1) | run-1 (15) |`.
///
/// `run` is stored as `run - 1`; the caller must ensure
/// [`SpaceMapEntry::fits_1word`] (i.e. `1 ≤ run < 2^15`, offset < 2^47) before
/// calling.
#[must_use]
fn encode_1word(offset: u64, typ: MapType, run: u64) -> u64 {
    let w = bf_set(0, SM1_TYPE_SHIFT, 1, typ.bits());
    let w = bf_set(w, SM1_RUN_SHIFT, SM1_RUN_BITS, run - 1);
    bf_set(w, SM1_OFFSET_SHIFT, SM1_OFFSET_BITS, offset)
}

/// Encode a two-word entry: word0 `|11| pad | run-1 (36) | vdev (24) |`,
/// word1 `|type(1) | offset (63) |`.
#[must_use]
fn encode_2word(vdev: u32, typ: MapType, offset: u64, run: u64) -> (u64, u64) {
    // word0: prefix 3 in bits [63, 62), run in bits [24..60), vdev in bits [0..24).
    let w0 = bf_set(
        bf_set(bf_set(0, 62, 2, 3), SM2_RUN_SHIFT, SM2_RUN_BITS, run - 1),
        SM2_VDEV_SHIFT,
        SM2_VDEV_BITS,
        vdev as u64,
    );
    // word1: type at bit 63, offset in the low 63 bits.
    let w1 = bf_set(
        bf_set(0, SM2_TYPE_SHIFT, 1, typ.bits()),
        0,
        SM2_OFFSET_BITS,
        offset,
    );
    (w0, w1)
}

/// Encode a debug entry: `|10| act(2) | syncpass(10) | txg(50) |`.
#[must_use]
fn encode_debug(act: u16, sync_pass: u16, txg: u64) -> u64 {
    let w = bf_set(bf_set(0, 62, 2, 2), 60, 2, act as u64);
    let w = bf_set(w, 50, 10, sync_pass as u64);
    bf_set(w, 0, 50, txg)
}

/// Decode a one-word entry from `w` (bit 63 is 0 by construction).
#[must_use]
const fn decode_1word(w: u64) -> SpaceMapEntry {
    SpaceMapEntry {
        typ: MapType::from_bits(bf_get(w, SM1_TYPE_SHIFT, 1)),
        vdev: 0,
        offset: bf_get(w, SM1_OFFSET_SHIFT, SM1_OFFSET_BITS),
        run: bf_get(w, SM1_RUN_SHIFT, SM1_RUN_BITS) + 1,
    }
}

/// Decode a two-word entry from `w0` / `w1`.
#[must_use]
const fn decode_2word(w0: u64, w1: u64) -> SpaceMapEntry {
    SpaceMapEntry {
        typ: MapType::from_bits(bf_get(w1, SM2_TYPE_SHIFT, 1)),
        vdev: bf_get(w0, SM2_VDEV_SHIFT, SM2_VDEV_BITS) as u32,
        offset: bf_get(w1, 0, SM2_OFFSET_BITS),
        run: bf_get(w0, SM2_RUN_SHIFT, SM2_RUN_BITS) + 1,
    }
}

/// Decode a debug entry from `w`.
#[must_use]
const fn decode_debug(w: u64) -> SpaceMapDebugEntry {
    SpaceMapDebugEntry {
        act: bf_get(w, 60, 2) as u16,
        sync_pass: bf_get(w, 50, 10) as u16,
        txg: bf_get(w, 0, 50),
    }
}

/// Encode one entry into a one- or two-word buffer (`[0]` always set; `[1]` set
/// only for a two-word entry).
#[must_use]
fn encode_entry(e: &SpaceMapEntry) -> [u64; 2] {
    if e.fits_1word() {
        [encode_1word(e.offset, e.typ, e.run), 0]
    } else {
        let (w0, w1) = encode_2word(e.vdev, e.typ, e.offset, e.run);
        [w0, w1]
    }
}

/// Decode the packed-entry buffer (the space-map object body) into the
/// sequence of decoded words it contains.
///
/// **Every word is an entry** — a zero word is a valid one-word entry
/// (`SM_ALLOC @ offset 0, run 1`), per C (`space_map.c`). Debug entries are
/// returned as [`DecodedEntry::Debug`] (the caller decides whether to track
/// the txg/sync-pass or skip them); a two-word entry consumes the following
/// word (and must not straddle a block boundary — the encoder guarantees
/// this).
#[must_use]
pub fn decode_entries(data: &[u8]) -> Vec<DecodedEntry> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 8 <= data.len() {
        let w0 = u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
        i += 8;
        match sm_prefix(w0) {
            0 => out.push(DecodedEntry::Data(decode_1word(w0))),
            3 => {
                if i + 8 > data.len() {
                    break;
                }
                let w1 = u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
                i += 8;
                out.push(DecodedEntry::Data(decode_2word(w0, w1)));
            }
            // `2` (debug) and any other prefix are treated as debug/padding.
            _ => out.push(DecodedEntry::Debug(decode_debug(w0))),
        }
    }
    out
}

// ─────────────────────────────────────────────────────────────────────
// SpaceMap — the state machine (alloc/free over a coalesced entry list)
// ─────────────────────────────────────────────────────────────────────

/// A space map: the `[start, start + size)` region of a vdev, expressed in
/// units of `2^shift`, with a sorted, coalesced list of ALLOC/FREE entries.
///
/// This is the pure state machine + codec; it does no I/O. A fresh map is one
/// single FREE entry covering the whole region (C's lazy space-map contract).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpaceMap {
    /// The map's start offset within the vdev (bytes, `= meta_size` for the
    /// pool's first metaslab).
    start: u64,
    /// The map's size, in units of `2^shift` (`= 2^(ms_shift - shift)`).
    size: u64,
    /// The unit shift (`sm_shift = vdev_ashift`).
    shift: u64,
    /// The entries, sorted by offset and coalesced (adjacent same-type runs
    /// merged), covering the used portion of `[0, size)`.
    entries: Vec<SpaceMapEntry>,
}

/// Coalesce `entries`: merge adjacent runs of the same type. Keeps order (by
/// offset); drops empty runs.
fn coalesce(entries: Vec<SpaceMapEntry>) -> Vec<SpaceMapEntry> {
    let mut out: Vec<SpaceMapEntry> = Vec::new();
    for e in entries {
        if e.run == 0 {
            continue;
        }
        if let Some(last) = out.last_mut() {
            if last.typ == e.typ && last.offset + last.run == e.offset {
                last.run += e.run;
                continue;
            }
        }
        out.push(e);
    }
    out
}

impl SpaceMap {
    /// A fresh space map over `[start, start + 2^shift · size)` with everything
    /// FREE.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `size` is zero.
    pub fn new(start: u64, size: u64, shift: u64) -> OxideResult<Self> {
        if size == 0 {
            return Err(Error::InvalidArgument);
        }
        Ok(Self {
            start,
            size,
            shift,
            entries: vec![SpaceMapEntry {
                typ: MapType::Free,
                vdev: 0,
                offset: 0,
                run: size,
            }],
        })
    }

    /// Build from a known (not-yet-coalesced) entry list, bounds-checking it.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `size` is zero; [`Error::Corrupt`] if any
    /// entry ends past `size`.
    pub fn from_entries(
        start: u64,
        size: u64,
        shift: u64,
        entries: Vec<SpaceMapEntry>,
    ) -> OxideResult<Self> {
        if size == 0 {
            return Err(Error::InvalidArgument);
        }
        for e in &entries {
            if e.run == 0 {
                continue;
            }
            let end = e.offset.checked_add(e.run).ok_or(Error::Corrupt)?;
            if end > size {
                return Err(Error::Corrupt);
            }
        }
        Ok(Self {
            start,
            size,
            shift,
            entries: coalesce(entries),
        })
    }

    // -- geometry ---------------------------------------------------------

    /// The map's start offset within the vdev (bytes).
    #[must_use]
    pub fn start(&self) -> u64 {
        self.start
    }

    /// The map's size, in units of `2^shift`.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.size
    }

    /// The unit shift (`sm_shift`).
    #[must_use]
    pub fn shift(&self) -> u64 {
        self.shift
    }

    /// The coalesced entries (by offset).
    #[must_use]
    pub fn entries(&self) -> &[SpaceMapEntry] {
        &self.entries
    }

    // -- accounting -------------------------------------------------------

    /// Allocated space (sum of ALLOC runs), in units of `2^shift`.
    #[must_use]
    pub fn alloc_space(&self) -> u64 {
        self.entries
            .iter()
            .filter(|e| e.typ == MapType::Alloc)
            .map(|e| e.run)
            .sum()
    }

    /// Free space (sum of FREE runs), in units of `2^shift`.
    #[must_use]
    pub fn free_space(&self) -> u64 {
        self.entries
            .iter()
            .filter(|e| e.typ == MapType::Free)
            .map(|e| e.run)
            .sum()
    }

    /// Whether the unit `offset` is allocated (falls within an ALLOC run).
    ///
    /// Introspection helper (the C parity check a re-import must agree with):
    /// `true` iff the single unit at `offset` is part of an ALLOC run.
    #[must_use]
    pub fn is_allocated(&self, offset: u64) -> bool {
        self.region_is(offset, 1, MapType::Alloc)
    }

    /// The free-region histogram (bucket `i` = number of FREE runs whose run is
    /// in `[2^i, 2^(i+1))`, in units of `2^shift`).
    #[must_use]
    pub fn histogram(&self) -> [u64; SPACE_MAP_HISTOGRAM_SIZE] {
        let mut h = [0u64; SPACE_MAP_HISTOGRAM_SIZE];
        for e in &self.entries {
            if e.typ != MapType::Free || e.run == 0 {
                continue;
            }
            // Bucket = index of the highest set bit of the run length
            // (run = 2^i → bucket i).
            let bucket = 63u32 - e.run.leading_zeros();
            if (bucket as usize) < SPACE_MAP_HISTOGRAM_SIZE {
                h[bucket as usize] += 1;
            }
        }
        h
    }

    // -- allocation -------------------------------------------------------

    /// The lowest offset (units) that begins a contiguous FREE region of at
    /// least `units` units, or `None` if no such region exists.
    #[must_use]
    pub fn find_free(&self, units: u64) -> Option<u64> {
        if units == 0 {
            return None;
        }
        let mut acc = 0u64;
        let mut acc_off = 0u64;
        for e in &self.entries {
            if e.typ == MapType::Free {
                if acc == 0 {
                    acc_off = e.offset;
                }
                acc += e.run;
                if acc >= units {
                    return Some(acc_off);
                }
            } else {
                acc = 0;
            }
        }
        None
    }

    /// Allocate `units` from the lowest contiguous FREE region, returning the
    /// local offset (units).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `units` is zero; [`Error::NoSpaceLeft`] if
    /// no contiguous free region is large enough.
    pub fn alloc(&mut self, units: u64) -> OxideResult<u64> {
        if units == 0 {
            return Err(Error::InvalidArgument);
        }
        let start = self.find_free(units).ok_or(Error::NoSpaceLeft)?;
        let end = start + units;
        // 15.16 — inline convert_range to reduce the call chain depth (the
        // kworker's 16 KiB stack is too shallow for the deep call chain).
        let entries = &self.entries;
        let mut out: Vec<SpaceMapEntry> = Vec::new();
        for e in entries {
            if e.run == 0 {
                continue;
            }
            let es = e.offset;
            let ee = e.offset + e.run;
            if ee <= start || es >= end {
                out.push(*e);
                continue;
            }
            if es < start {
                out.push(SpaceMapEntry {
                    typ: e.typ,
                    vdev: e.vdev,
                    offset: es,
                    run: start - es,
                });
            }
            if ee > end {
                out.push(SpaceMapEntry {
                    typ: e.typ,
                    vdev: e.vdev,
                    offset: end,
                    run: ee - end,
                });
            }
        }
        out.push(SpaceMapEntry {
            typ: MapType::Alloc,
            vdev: 0,
            offset: start,
            run: end - start,
        });
        out.sort_unstable_by_key(|e| e.offset);
        let mut coalesced: Vec<SpaceMapEntry> = Vec::new();
        for e in out {
            if e.run == 0 {
                continue;
            }
            if let Some(last) = coalesced.last_mut() {
                if last.typ == e.typ && last.offset + last.run == e.offset {
                    last.run += e.run;
                    continue;
                }
            }
            coalesced.push(e);
        }
        self.entries = coalesced;
        Ok(start)
    }

    /// Unconditionally mark `[offset, offset + units)` (units) as `typ`,
    /// whatever the region's current state is.
    ///
    /// This is the **replay primitive**: it has none of [`Self::alloc`],
    /// [`Self::free`], or [`Self::alloc_region`]'s pre-condition checks, so
    /// importing C log space maps (a delta over whatever state the base map
    /// held) cannot hit the "region must be (un)allocated" preconditions.
    /// Order-sensitive: applying the same region twice, in order, leaves the
    /// final state — last write wins, exactly as in C's `space_map_load`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `units` is zero; [`Error::Corrupt`] if
    /// the region extends past the map's end.
    pub fn apply(&mut self, offset: u64, units: u64, typ: MapType) -> OxideResult<()> {
        if units == 0 {
            return Err(Error::InvalidArgument);
        }
        let end = offset.checked_add(units).ok_or(Error::Corrupt)?;
        if end > self.size {
            return Err(Error::Corrupt);
        }
        // 15.16 — inline convert_range to reduce the call chain depth.
        let entries = &self.entries;
        let mut out: Vec<SpaceMapEntry> = Vec::new();
        for e in entries {
            if e.run == 0 {
                continue;
            }
            let es = e.offset;
            let ee = e.offset + e.run;
            if ee <= offset || es >= end {
                out.push(*e);
                continue;
            }
            if es < offset {
                out.push(SpaceMapEntry {
                    typ: e.typ,
                    vdev: e.vdev,
                    offset: es,
                    run: offset - es,
                });
            }
            if ee > end {
                out.push(SpaceMapEntry {
                    typ: e.typ,
                    vdev: e.vdev,
                    offset: end,
                    run: ee - end,
                });
            }
        }
        out.push(SpaceMapEntry {
            typ,
            vdev: 0,
            offset,
            run: end - offset,
        });
        out.sort_unstable_by_key(|e| e.offset);
        let mut coalesced: Vec<SpaceMapEntry> = Vec::new();
        for e in out {
            if e.run == 0 {
                continue;
            }
            if let Some(last) = coalesced.last_mut() {
                if last.typ == e.typ && last.offset + last.run == e.offset {
                    last.run += e.run;
                    continue;
                }
            }
            coalesced.push(e);
        }
        self.entries = coalesced;
        Ok(())
    }

    /// Free (mark FREE) `[offset, offset + units)` (units), whatever the
    /// region's current state (C `metaslab_map_unalloc`): the already-free
    /// no-op decision and the free pre-condition live in the metaslab layer
    /// ([`crate::metaslab::Metaslab::free`], C `metaslab_free_impl`) — as in
    /// C, where `metaslab_free_impl` checks `metaslab_map_unallocated`
    /// *before* it reaches the range tree.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `units` is zero; [`Error::Corrupt`] if
    /// the region extends past the map's end.
    pub fn free(&mut self, offset: u64, units: u64) -> OxideResult<()> {
        if units == 0 {
            return Err(Error::InvalidArgument);
        }
        let end = offset.checked_add(units).ok_or(Error::Corrupt)?;
        if end > self.size {
            return Err(Error::Corrupt);
        }
        self.entries = convert_range(&self.entries, offset, end, MapType::Free);
        Ok(())
    }

    /// Allocate a *specific* `[offset, offset + units)` region (units), which
    /// must currently be FREE — the inverse of [`Self::free`], and the primitive
    /// behind C `metaslab_claim` (take a known-free region out of the
    /// allocatable set, e.g. an intent-log reservation or a mirror-leg takeover).
    /// Unlike [`Self::alloc`] (which takes the lowest contiguous free region),
    /// this pins the region to an explicit offset.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `units` is zero; [`Error::NoSpaceLeft`] if
    /// the region is not (fully) free.
    pub fn alloc_region(&mut self, offset: u64, units: u64) -> OxideResult<()> {
        if units == 0 {
            return Err(Error::InvalidArgument);
        }
        if !self.region_is(offset, units, MapType::Free) {
            return Err(Error::NoSpaceLeft);
        }
        let end = offset + units;
        self.entries = convert_range(&self.entries, offset, end, MapType::Alloc);
        Ok(())
    }

    /// Whether `[offset, offset + units)` is entirely of `typ` in the current
    /// (coalesced) entries. Handles regions that begin or end inside a run.
    ///
    /// This is the metaslab layer's already-free test (C
    /// `metaslab_free_impl`'s `metaslab_map_unallocated` early return).
    #[must_use]
    pub fn region_is(&self, offset: u64, units: u64, typ: MapType) -> bool {
        let end = match offset.checked_add(units) {
            Some(end) => end,
            None => return false,
        };
        let mut covered = 0u64;
        for e in &self.entries {
            let e_end = match e.offset.checked_add(e.run) {
                Some(e_end) => e_end,
                None => return false,
            };
            if e_end <= offset || e.offset >= end {
                continue; // no overlap
            }
            let lo = e.offset.max(offset);
            let hi = e_end.min(end);
            if e.typ == typ {
                covered = covered.saturating_add(hi - lo);
            } else {
                return false; // a different-typed run intersects the region
            }
        }
        covered == units
    }

    // -- (de)serialization ------------------------------------------------

    /// Encode the entries into a packed byte buffer (one/two words each, in
    /// entry order; runs split into encodable chunks; no block padding).
    ///
    /// Emits only ALLOC entries: the on-disk form is C's **delta log over an
    /// all-FREE base**, so FREE runs are implicit (the complement of the ALLOC
    /// runs) and must not be written — see [`Self::encode`].
    ///
    /// Test helper — for the on-disk encoding (with block-boundary padding
    /// and the phys header) use [`Self::encode`].
    #[must_use]
    pub fn encode_entries(&self) -> Vec<u8> {
        let mut v = Vec::new();
        for e in self.entries.iter().filter(|e| e.typ == MapType::Alloc) {
            let w = encode_entry(e);
            v.extend_from_slice(&w[0].to_le_bytes());
            // A two-word entry's second word may legitimately be zero (ALLOC
            // type bit + zero offset), so the word count comes from the entry,
            // not from non-zero-ness.
            if e.words() == 2 {
                v.extend_from_slice(&w[1].to_le_bytes());
            }
        }
        v
    }

    /// Encode the map for the on-disk object body, returning the
    /// [`SpaceMapPhys`] header (the dnode bonus) together with the packed
    /// entry bytes.
    ///
    /// **C-faithful on-disk form:** the space map is a *delta log over an
    /// all-FREE base* — C's `space_map_load_length(SM_FREE)` pre-adds the whole
    /// `[sm_start, sm_start+sm_size)` range as free and then, per entry,
    /// **adds** FREE runs and **removes** ALLOC runs (a FREE entry overlapping
    /// the all-free base overflows `sm_size` and trips the `VERIFY` in
    /// `space_map_load_callback`). So only the ALLOC runs are written (the
    /// delta relative to the all-free base); the free space is implicit. This
    /// is exactly symmetric with [`Self::decode`], which applies the entries
    /// to an all-FREE base. A fully-free map encodes to an empty body
    /// (`smp_length == 0`), matching C's lazy space-map contract.
    ///
    /// Runs longer than a single one-word entry holds are split into ≤
    /// [`SM_RUN_MAX`]-unit one-word entries (C's default, non-`SPACEMAP_V2`
    /// form); a two-word entry is emitted only when the offset needs 47 bits
    /// or the run needs > 15 bits, and a debug pad word is inserted before a
    /// two-word entry that would otherwise straddle a `blocksize`-byte block
    /// boundary (C guarantees a two-word entry never straddles a block).
    ///
    /// The header is complete and authoritative: `smp_length` = the byte
    /// length of the entry data, `smp_alloc` = the allocated space in **bytes**
    /// (`alloc_space` units × `2^shift`, matching C's byte-based
    /// `zfs_range_tree_space`), `smp_histogram` = the recomputed free-region
    /// histogram. (The caller may set `phys.smp_object` to the space-map object
    /// id — C does so for backwards compatibility; this codec does not know it.)
    #[must_use]
    pub fn encode(&self, blocksize: u64) -> (SpaceMapPhys, Vec<u8>) {
        let words_per_block = (blocksize / 8) as usize;
        let mut out = Vec::new();
        let mut in_block = 0usize;
        for e in self.entries.iter().filter(|e| e.typ == MapType::Alloc) {
            let two_word = !e.fits_1word();
            let max_run = if two_word { SM2_RUN_MAX } else { SM_RUN_MAX };
            let mut off = e.offset;
            let mut run = e.run;
            while run > 0 {
                let chunk = run.min(max_run);
                if two_word {
                    if words_per_block > 0 && in_block + 2 > words_per_block {
                        while in_block < words_per_block {
                            out.extend_from_slice(&encode_debug(0, 0, 0).to_le_bytes());
                            in_block += 1;
                        }
                    }
                    let (w0, w1) = encode_2word(e.vdev, e.typ, off, chunk);
                    out.extend_from_slice(&w0.to_le_bytes());
                    out.extend_from_slice(&w1.to_le_bytes());
                    in_block += 2;
                } else {
                    out.extend_from_slice(&encode_1word(off, e.typ, chunk).to_le_bytes());
                    in_block += 1;
                }
                off += chunk;
                run -= chunk;
            }
        }
        let mut phys = SpaceMapPhys::zeroed();
        phys.smp_length = out.len() as u64;
        // C maintains smp_alloc in bytes (zfs_range_tree_space is byte-based
        // for a metaslab range tree); alloc_space() is in units of 2^shift.
        phys.smp_alloc = self.alloc_space() << self.shift;
        phys.smp_histogram = self.histogram();
        (phys, out)
    }

    /// Decode a space-map object given its phys header (the dnode bonus) and
    /// the object body bytes (which may be longer than `phys.smp_length` —
    /// e.g. read in block units; only the first `smp_length` bytes are entry
    /// data).
    ///
    /// A map with `smp_length == 0` (created but never written) is entirely
    /// FREE — matching C's lazy space-map contract.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `size` is zero; [`Error::Corrupt`] if
    /// `smp_length` is not a multiple of 8, `data` is shorter than
    /// `smp_length`, or any entry ends past `size`.
    pub fn decode_phys(
        phys: &SpaceMapPhys,
        data: &[u8],
        start: u64,
        size: u64,
        shift: u64,
    ) -> OxideResult<Self> {
        let len = phys.smp_length as usize;
        if len % 8 != 0 || data.len() < len {
            return Err(Error::Corrupt);
        }
        Self::decode(&data[..len], start, size, shift)
    }

    /// Decode the packed-entry data (from [`Self::encode`] or the on-disk
    /// object body) back into a [`SpaceMap`].
    ///
    /// C semantics: a space map is a **delta log over an all-FREE base** —
    /// the decoded entries are applied, in on-disk order, to an all-FREE map
    /// covering `[0, size)`: `SM_ALLOC` entries carve out allocated space and
    /// `SM_FREE` entries carve out free space (order matters — an ALLOC after
    /// a FREE of the same region re-allocates it). Debug words are skipped.
    ///
    /// A zero word is a valid one-word entry (`SM_ALLOC @ 0, run 1`), so
    /// decoding is length-driven over the whole buffer, never zero-skipping.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] if `size` is zero; [`Error::Corrupt`] if
    /// any decoded entry ends past `size`.
    pub fn decode(data: &[u8], start: u64, size: u64, shift: u64) -> OxideResult<Self> {
        if size == 0 {
            return Err(Error::InvalidArgument);
        }
        let mut entries = vec![SpaceMapEntry {
            typ: MapType::Free,
            vdev: 0,
            offset: 0,
            run: size,
        }];
        for de in decode_entries(data) {
            let DecodedEntry::Data(e) = de else {
                continue; // debug word
            };
            if e.run == 0 {
                continue;
            }
            let end = e.offset.checked_add(e.run).ok_or(Error::Corrupt)?;
            if end > size {
                return Err(Error::Corrupt);
            }
            entries = convert_range(&entries, e.offset, end, e.typ);
        }
        Ok(Self {
            start,
            size,
            shift,
            entries,
        })
    }
}

/// Rebuild the entry list by splitting the runs that border `[start, end)` and
/// marking that region as `typ`, then coalescing.
fn convert_range(
    entries: &[SpaceMapEntry],
    start: u64,
    end: u64,
    typ: MapType,
) -> Vec<SpaceMapEntry> {
    let mut out: Vec<SpaceMapEntry> = Vec::new();
    for e in entries {
        if e.run == 0 {
            continue;
        }
        let es = e.offset;
        let ee = e.offset + e.run;
        if ee <= start || es >= end {
            // Entirely outside [start, end): keep as-is.
            out.push(*e);
            continue;
        }
        // Push the left part (before `start`) if any.
        if es < start {
            out.push(SpaceMapEntry {
                typ: e.typ,
                vdev: e.vdev,
                offset: es,
                run: start - es,
            });
        }
        // Push the right part (after `end`) if any.
        if ee > end {
            out.push(SpaceMapEntry {
                typ: e.typ,
                vdev: e.vdev,
                offset: end,
                run: ee - end,
            });
        }
    }
    // Insert the target region, then sort by offset and coalesce.
    out.push(SpaceMapEntry {
        typ,
        vdev: 0,
        offset: start,
        run: end - start,
    });
    // Offsets are unique per entry, so ordering is total — unstable avoids
    // the 4K stack scratch of the stable path (kernel 16 KiB task stack).
    out.sort_unstable_by_key(|e| e.offset);
    // 15.15 — inline the coalesce to reduce the call chain depth (the
    // kworker's 16 KiB stack is too shallow for the deep call chain).
    let mut coalesced: Vec<SpaceMapEntry> = Vec::new();
    for e in out {
        if e.run == 0 {
            continue;
        }
        if let Some(last) = coalesced.last_mut() {
            if last.typ == e.typ && last.offset + last.run == e.offset {
                last.run += e.run;
                continue;
            }
        }
        coalesced.push(e);
    }
    coalesced
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASHIFT: u64 = 12;

    // ── one-word / two-word / debug round-trips ───────────────────────

    #[test]
    fn one_word_alloc_roundtrip() {
        let e = SpaceMapEntry {
            typ: MapType::Alloc,
            vdev: 0,
            offset: 42,
            run: 10,
        };
        let w = encode_1word(42, MapType::Alloc, 10);
        assert_eq!(sm_prefix(w), 0);
        assert_eq!(decode_1word(w), e);
    }

    #[test]
    fn one_word_max_offsets() {
        // offset = 2^47 - 1 (SM_OFFSET_MAX), run = 2^15 (SM_RUN_MAX).
        let off = (1u64 << 47) - 1;
        let run = 1u64 << 15;
        let w = encode_1word(off, MapType::Free, run);
        let d = decode_1word(w);
        assert_eq!(d.offset, off);
        assert_eq!(d.run, run);
        assert_eq!(d.typ, MapType::Free);
    }

    #[test]
    fn two_word_alloc_roundtrip() {
        let e = SpaceMapEntry {
            typ: MapType::Alloc,
            vdev: 3,
            offset: 1_234_567,
            run: 1_000_000,
        };
        let (w0, w1) = encode_2word(e.vdev, e.typ, e.offset, e.run);
        assert_eq!(sm_prefix(w0), 3);
        assert_eq!(decode_2word(w0, w1), e);
    }

    #[test]
    fn two_word_vdev_and_large_run() {
        let e = SpaceMapEntry {
            typ: MapType::Free,
            vdev: (1u32 << 24) - 1,   // max 24-bit vdev
            offset: (1u64 << 63) - 1, // 2^63 - 1
            run: (1u64 << 36),        // 2^36
        };
        let (w0, w1) = encode_2word(e.vdev, e.typ, e.offset, e.run);
        let d = decode_2word(w0, w1);
        assert_eq!(d, e);
    }

    #[test]
    fn debug_roundtrip() {
        let w = encode_debug(3, 511, (1u64 << 50) - 1);
        assert_eq!(sm_prefix(w), 2);
        let d = decode_debug(w);
        assert_eq!(d.act, 3);
        assert_eq!(d.sync_pass, 511);
        assert_eq!(d.txg, (1u64 << 50) - 1);
    }

    #[test]
    fn entry_word_choice() {
        // 1-word: fits.
        assert!(SpaceMapEntry {
            typ: MapType::Alloc,
            vdev: 0,
            offset: 5,
            run: 5
        }
        .fits_1word());
        // 1-word: run = SM_RUN_MAX = 2^15 still fits (stored as run - 1).
        assert!(SpaceMapEntry {
            typ: MapType::Alloc,
            vdev: 0,
            offset: 5,
            run: 1 << 15
        }
        .fits_1word());
        // 2-word: run too big for 15 bits.
        assert!(!SpaceMapEntry {
            typ: MapType::Alloc,
            vdev: 0,
            offset: 5,
            run: (1 << 15) + 1
        }
        .fits_1word());
        // 2-word: offset too big for 47 bits.
        assert!(!SpaceMapEntry {
            typ: MapType::Alloc,
            vdev: 0,
            offset: 1 << 47,
            run: 5
        }
        .fits_1word());
        // 2-word: vdev set.
        assert!(!SpaceMapEntry {
            typ: MapType::Alloc,
            vdev: 1,
            offset: 5,
            run: 5
        }
        .fits_1word());
        // fits_2word: run up to SM2_RUN_MAX = 2^36.
        assert!(SpaceMapEntry {
            typ: MapType::Alloc,
            vdev: 0,
            offset: 5,
            run: 1 << 36
        }
        .fits_2word());
        assert!(!SpaceMapEntry {
            typ: MapType::Alloc,
            vdev: 0,
            offset: 5,
            run: (1 << 36) + 1
        }
        .fits_2word());
    }

    // ── SpaceMapPhys header ───────────────────────────────────────────

    #[test]
    fn phys_roundtrip() {
        let mut p = SpaceMapPhys::zeroed();
        p.smp_object = 0xdeadbeef;
        p.smp_length = 1 << 40;
        p.smp_alloc = 42;
        p.smp_pad[2] = 0x55;
        p.smp_histogram[5] = 7;
        p.smp_histogram[31] = 9;
        let bytes = p.to_bytes();
        assert_eq!(bytes.len(), SPACE_MAP_PHYS_SIZE);
        assert_eq!(SpaceMapPhys::from_bytes(&bytes).unwrap(), p);
    }

    #[test]
    fn phys_size_matches_c() {
        // 3 + 5 + 32 = 40 u64 = 320 bytes; SPACE_MAP_SIZE_V0 = 24.
        assert_eq!(SPACE_MAP_SIZE_V0, 24);
        assert_eq!(SPACE_MAP_PHYS_SIZE, 320);
        assert_eq!(SPACE_MAP_HISTOGRAM_SIZE, 32);
    }

    #[test]
    fn phys_from_bytes_rejects_wrong_len() {
        assert!(matches!(
            SpaceMapPhys::from_bytes(&[0u8; 8]),
            Err(Error::Corrupt)
        ));
    }

    #[test]
    fn phys_v0_roundtrip() {
        // The 24-byte SPACE_MAP_SIZE_V0 form (no histogram feature):
        // smp_object / smp_length / smp_alloc only.
        let mut p = SpaceMapPhys::zeroed();
        p.smp_object = 100;
        p.smp_length = 56; // 7 entry words
        p.smp_alloc = 42;
        let bytes = p.to_bytes_v0();
        assert_eq!(bytes.len(), SPACE_MAP_SIZE_V0);
        let d = SpaceMapPhys::from_bytes(&bytes).unwrap();
        assert_eq!(d.smp_object, 100);
        assert_eq!(d.smp_length, 56);
        assert_eq!(d.smp_alloc, 42);
        assert_eq!(d.smp_pad, [0; 5]);
        assert_eq!(d.smp_histogram, [0; SPACE_MAP_HISTOGRAM_SIZE]);
    }

    #[test]
    fn phys_full_roundtrip_from_v0_buffer() {
        // A 24-byte bonus in a pool written by older software decodes with
        // the pad/histogram zeroed.
        let buf = [0u8; SPACE_MAP_SIZE_V0];
        let d = SpaceMapPhys::from_bytes(&buf).unwrap();
        assert_eq!(d, SpaceMapPhys::zeroed());
    }

    // ── SpaceMap state machine ────────────────────────────────────────

    #[test]
    fn fresh_map_is_all_free() {
        let sm = SpaceMap::new(4 << 20, 1024, ASHIFT).unwrap();
        assert_eq!(sm.alloc_space(), 0);
        assert_eq!(sm.free_space(), 1024);
        assert_eq!(sm.entries().len(), 1);
        assert_eq!(sm.entries()[0].typ, MapType::Free);
    }

    #[test]
    fn alloc_lowers_free_and_sets_alloc() {
        let mut sm = SpaceMap::new(0, 100, ASHIFT).unwrap();
        let off = sm.alloc(10).unwrap();
        assert_eq!(off, 0); // lowest free
        assert_eq!(sm.alloc_space(), 10);
        assert_eq!(sm.free_space(), 90);
    }

    #[test]
    fn alloc_lowest_free_not_first_fit() {
        let mut sm = SpaceMap::new(0, 100, ASHIFT).unwrap();
        let _ = sm.alloc(10).unwrap(); // [0,10) alloc
        let _ = sm.alloc(20).unwrap(); // [10,30) alloc
        assert_eq!(sm.alloc(5).unwrap(), 30); // lowest free
    }

    #[test]
    fn free_reclaims() {
        let mut sm = SpaceMap::new(0, 100, ASHIFT).unwrap();
        let off = sm.alloc(10).unwrap();
        sm.free(off, 10).unwrap();
        assert_eq!(sm.alloc_space(), 0);
        assert_eq!(sm.free_space(), 100);
    }

    #[test]
    fn alloc_then_free_then_realloc_coalesces() {
        let mut sm = SpaceMap::new(0, 100, ASHIFT).unwrap();
        let off = sm.alloc(50).unwrap();
        assert_eq!(off, 0);
        sm.free(off, 50).unwrap();
        // Reallocate the same region; entries should coalesce back to one FREE.
        let off2 = sm.alloc(100).unwrap();
        assert_eq!(off2, 0);
        sm.free(off2, 100).unwrap();
        assert_eq!(sm.entries().len(), 1);
        assert_eq!(sm.free_space(), 100);
    }

    #[test]
    fn alloc_no_space() {
        let mut sm = SpaceMap::new(0, 10, ASHIFT).unwrap();
        let _ = sm.alloc(10).unwrap();
        assert_eq!(sm.alloc(1), Err(Error::NoSpaceLeft));
    }

    #[test]
    fn alloc_zero_is_invalid() {
        let mut sm = SpaceMap::new(0, 10, ASHIFT).unwrap();
        assert_eq!(sm.alloc(0), Err(Error::InvalidArgument));
    }

    #[test]
    /// Freeing an already-free region is a no-op success (C parity — the
    /// metaslab layer's `metaslab_free_impl` early return): the map is
    /// unchanged.
    fn free_already_free_is_a_no_op() {
        let mut sm = SpaceMap::new(0, 10, ASHIFT).unwrap();
        assert_eq!(sm.free(0, 5), Ok(()));
        assert_eq!(sm.alloc_space(), 0);
        assert_eq!(sm.free_space(), 10);
    }

    #[test]
    fn alloc_region_pins_a_specific_free_range() {
        let mut sm = SpaceMap::new(0, 100, ASHIFT).unwrap();
        // Claim a specific free region (C `metaslab_claim`): [40, 40+10) ALLOC.
        sm.alloc_region(40, 10).unwrap();
        assert_eq!(sm.alloc_space(), 10);
        assert_eq!(sm.free_space(), 90);
        // Neighbouring free space is untouched and still allocatable at the
        // lowest offset.
        assert_eq!(sm.alloc(5).unwrap(), 0);
        assert_eq!(sm.free(0, 5).is_ok(), true);
        // Releasing the claimed region is the normal free (ALLOC -> FREE).
        assert_eq!(sm.free(40, 10).is_ok(), true);
        // Freeing an already-free region is a no-op success (C parity).
        assert_eq!(sm.free(10, 10), Ok(()));
        assert_eq!(sm.free_space(), 100);
    }

    #[test]
    fn alloc_region_not_free_is_error() {
        let mut sm = SpaceMap::new(0, 10, ASHIFT).unwrap();
        let _ = sm.alloc(5).unwrap(); // [0,5) ALLOC
                                      // [0,5) is now allocated, so it can't be claimed again.
        assert_eq!(sm.alloc_region(0, 5), Err(Error::NoSpaceLeft));
        // The still-free tail can be claimed.
        assert_eq!(sm.alloc_region(5, 5).is_ok(), true);
        assert_eq!(sm.alloc_space(), 10);
        assert_eq!(sm.alloc_region(0, 0), Err(Error::InvalidArgument));
    }

    #[test]
    fn alloc_region_split_and_coalesce() {
        let mut sm = SpaceMap::new(0, 100, ASHIFT).unwrap();
        // Claim the middle of one big free run → FREE | ALLOC | FREE.
        sm.alloc_region(30, 10).unwrap();
        assert_eq!(sm.entries().len(), 3);
        // Releasing it merges the two free halves back into one.
        sm.free(30, 10).unwrap();
        assert_eq!(sm.entries().len(), 1);
        assert_eq!(sm.free_space(), 100);
    }

    #[test]
    /// Discriminator for the `fusefull` "9 blocks then fail" repro: repeated
    /// `alloc_region` claims of the same size (growing offsets) must keep
    /// succeeding while free space remains.
    fn repeated_alloc_region_same_size_does_not_stall() {
        let mut sm = SpaceMap::new(0, 1024, 14).unwrap(); // 1024 × 16K units
        for i in 0..10u64 {
            sm.alloc_region(i * 8, 8).unwrap();
            assert_eq!(sm.free_space(), 1024 - (i + 1) * 8, "iter {i}");
            assert_eq!(sm.alloc_space(), (i + 1) * 8);
        }
        // A further claim of 8 must succeed (offset 80, still free).
        sm.alloc_region(80, 8).unwrap();
        assert_eq!(sm.alloc_space(), 88);
        assert_eq!(sm.alloc_region(88, 8), Ok(()));
        assert_eq!(sm.alloc_space(), 12 * 8);
    }

    #[test]
    /// Same pattern as the failing lifecycle test: 3 chunk writes of
    /// 8/8/4 blocks at offsets 0/8/16.
    fn lifecycle_three_chunk_claims() {
        let mut sm = SpaceMap::new(0, 1024, 14).unwrap();
        sm.alloc_region(0, 8).unwrap();
        sm.alloc_region(8, 8).unwrap();
        sm.alloc_region(16, 4).unwrap();
        assert_eq!(sm.alloc_space(), 20);
        assert_eq!(sm.free_space(), 1004);
        // Dump entries to visually confirm ordering/coalescing.
        let e: Vec<_> = sm
            .entries()
            .iter()
            .map(|e| (e.offset, e.run, e.typ))
            .collect();
        eprintln!("entries = {e:?}");
    }

    #[test]
    fn find_free_returns_none_when_insufficient() {
        let sm = SpaceMap::new(0, 10, ASHIFT).unwrap();
        assert_eq!(sm.find_free(11), None);
        assert_eq!(sm.find_free(10), Some(0));
    }

    #[test]
    fn histogram_buckets() {
        // one FREE run of 8 units → bucket 3 (2^3 = 8).
        let sm = SpaceMap::new(0, 8, ASHIFT).unwrap();
        let h = sm.histogram();
        assert_eq!(h[3], 1);
        assert_eq!(h.iter().sum::<u64>(), 1);
    }

    // ── encode/decode round-trips ─────────────────────────────────────

    #[test]
    fn encode_decode_roundtrip_fresh() {
        let sm = SpaceMap::new(4 << 20, 2048, ASHIFT).unwrap();
        let bytes = sm.encode_entries();
        let rt = SpaceMap::decode(&bytes, 4 << 20, 2048, ASHIFT).unwrap();
        assert_eq!(rt.entries(), sm.entries());
        assert_eq!(rt.alloc_space(), sm.alloc_space());
        assert_eq!(rt.free_space(), sm.free_space());
    }

    #[test]
    fn encode_decode_roundtrip_mixed() {
        let mut sm = SpaceMap::new(0, 1000, ASHIFT).unwrap();
        let a = sm.alloc(64).unwrap();
        let b = sm.alloc(64).unwrap();
        // a=[0,64), b=[64,128)
        sm.free(b, 64).unwrap();
        let bytes = sm.encode_entries();
        let rt = SpaceMap::decode(&bytes, 0, 1000, ASHIFT).unwrap();
        assert_eq!(rt.alloc_space(), 64);
        assert_eq!(
            rt.entries()[0],
            SpaceMapEntry {
                typ: MapType::Alloc,
                vdev: 0,
                offset: 0,
                run: 64
            }
        );
        assert_eq!(rt.entries()[1].typ, MapType::Free);
        let _ = a;
    }

    #[test]
    fn encode_decode_two_word_entry() {
        // Force a two-word entry via a vdev id (a run of 2^15 units fits the
        // one-word form in C's default encoding).
        let sm = SpaceMap::from_entries(
            0,
            1u64 << 16,
            ASHIFT,
            vec![
                SpaceMapEntry {
                    typ: MapType::Alloc,
                    vdev: 3,
                    offset: 0,
                    run: 1 << 15,
                },
                SpaceMapEntry {
                    typ: MapType::Free,
                    vdev: 0,
                    offset: 1 << 15,
                    run: (1 << 16) - (1 << 15),
                },
            ],
        )
        .unwrap();
        let bytes = sm.encode_entries();
        // ALLOC (vdev set) takes the two-word form: 2 words = 16 bytes. The
        // FREE run is implicit over the all-FREE base and is not emitted.
        assert_eq!(bytes.len(), 16);
        assert_eq!(
            sm_prefix(u64::from_le_bytes(bytes[0..8].try_into().unwrap())),
            3
        );
        let rt = SpaceMap::decode(&bytes, 0, 1u64 << 16, ASHIFT).unwrap();
        assert_eq!(rt.entries()[0].run, 1u64 << 15);
        assert_eq!(rt.entries()[0].typ, MapType::Alloc);
        assert_eq!(rt.alloc_space(), 1u64 << 15);
    }

    #[test]
    fn encode_decode_zero_word_is_alloc_entry() {
        // C: "an entry that is 0 is a valid one (ALLOC for range
        // [0x0:0x200])" — a zero word decodes as SM_ALLOC @ 0, run 1, and is
        // never skipped.
        let mut buf = Vec::new();
        buf.extend_from_slice(&encode_1word(7, MapType::Alloc, 3).to_le_bytes());
        buf.extend_from_slice(&encode_debug(1, 2, 9).to_le_bytes());
        buf.extend_from_slice(&[0u8; 8]); // zero word → ALLOC [0,1)
        let sm = SpaceMap::decode(&buf, 0, 1024, ASHIFT).unwrap();
        // State: ALLOC [0,1) ∪ [7,10), FREE elsewhere.
        assert_eq!(sm.entries().len(), 4);
        assert_eq!(
            sm.entries()[0],
            SpaceMapEntry {
                typ: MapType::Alloc,
                vdev: 0,
                offset: 0,
                run: 1
            }
        );
        assert_eq!(
            sm.entries()[2],
            SpaceMapEntry {
                typ: MapType::Alloc,
                vdev: 0,
                offset: 7,
                run: 3
            }
        );
        assert_eq!(sm.alloc_space(), 4);
        assert_eq!(sm.free_space(), 1020);
    }

    #[test]
    fn decode_delta_log_in_disk_order() {
        // C-style delta log (applied in on-disk order, not offset order):
        //   sync1: ALLOC [0,5)   sync2: FREE [0,5)   sync3: ALLOC [2,3)
        // Final state: only [2,3) is allocated.
        let mut buf = Vec::new();
        for (off, run, typ) in [
            (0u64, 5u64, MapType::Alloc),
            (0, 5, MapType::Free),
            (2, 3, MapType::Alloc),
        ] {
            buf.extend_from_slice(&encode_1word(off, typ, run).to_le_bytes());
        }
        let sm = SpaceMap::decode(&buf, 0, 10, ASHIFT).unwrap();
        assert_eq!(sm.alloc_space(), 3);
        assert_eq!(sm.free_space(), 7);
        assert_eq!(sm.entries().len(), 3);
        assert_eq!(sm.entries()[0].typ, MapType::Free);
        assert_eq!(sm.entries()[0].offset, 0);
        assert_eq!(sm.entries()[0].run, 2);
        assert_eq!(sm.entries()[1].typ, MapType::Alloc);
        assert_eq!(sm.entries()[1].offset, 2);
        assert_eq!(sm.entries()[1].run, 3);
        assert_eq!(sm.entries()[2].typ, MapType::Free);
        assert_eq!(sm.entries()[2].offset, 5);
        assert_eq!(sm.entries()[2].run, 5);
    }

    #[test]
    fn decode_phys_truncates_to_smp_length() {
        // The object body may be read in block units; only the first
        // smp_length bytes are entry data — trailing block zeros are *not*
        // decoded as (ALLOC, 0, 1) entries.
        let mut sm = SpaceMap::new(0, 64, ASHIFT).unwrap();
        sm.alloc(8).unwrap();
        let (phys, body) = sm.encode(1024);
        assert_eq!(phys.smp_length as usize, body.len());
        // Pad the body out to a full 1024-byte block (as a block read would).
        let mut block = vec![0u8; 1024];
        block[..body.len()].copy_from_slice(&body);
        let rt = SpaceMap::decode_phys(&phys, &block, 0, 64, ASHIFT).unwrap();
        assert_eq!(rt.entries(), sm.entries());
        assert_eq!(rt.alloc_space(), 8);
    }

    #[test]
    fn decode_phys_rejects_short_or_misaligned() {
        let mut sm = SpaceMap::new(0, 64, ASHIFT).unwrap();
        sm.alloc(8).unwrap(); // a map with an allocation → smp_length > 0
        let (phys, _) = sm.encode(1024);
        assert!(matches!(
            SpaceMap::decode_phys(&phys, b"abc", 0, 64, ASHIFT),
            Err(Error::Corrupt)
        ));
        let mut bad = phys;
        bad.smp_length = 10; // not a multiple of 8
        assert!(matches!(
            SpaceMap::decode_phys(&bad, &[0u8; 16], 0, 64, ASHIFT),
            Err(Error::Corrupt)
        ));
    }

    #[test]
    fn encode_splits_long_runs_into_one_word_chunks() {
        // C's default (non-SPACEMAP_V2) encoding splits runs longer than
        // SM_RUN_MAX = 2^15 units into consecutive one-word entries.
        let total = SM_RUN_MAX + 100;
        let mut sm = SpaceMap::new(0, total, ASHIFT).unwrap();
        sm.alloc(total).unwrap(); // one ALLOC run of `total` units
        let (phys, body) = sm.encode(1024);
        // Two one-word entries: 2^15 units + 100 units.
        assert_eq!(body.len(), 16);
        assert_eq!(phys.smp_length, 16);
        let rt = SpaceMap::decode_phys(&phys, &body, 0, total, ASHIFT).unwrap();
        assert_eq!(rt.entries(), sm.entries());
    }

    #[test]
    fn encode_phys_header_is_authoritative() {
        let mut sm = SpaceMap::new(0, 1000, ASHIFT).unwrap();
        sm.alloc(64).unwrap();
        let (phys, body) = sm.encode(4096);
        assert_eq!(phys.smp_length as usize, body.len());
        assert_eq!(phys.smp_alloc, 64 << ASHIFT); // bytes, not units (C parity)
                                                  // One FREE run of 936 units → bucket 9 (2^9 = 512 ≤ 936 < 1024 = 2^10).
        let h = phys.smp_histogram;
        assert_eq!(h.iter().sum::<u64>(), 1);
        assert_eq!(h[9], 1);
    }

    #[test]
    fn decode_rejects_out_of_bounds() {
        // An entry ending past `size` is corrupt.
        let e = SpaceMapEntry {
            typ: MapType::Alloc,
            vdev: 0,
            offset: 90,
            run: 100, // ends at 190 > size 100
        };
        let mut buf = Vec::new();
        buf.extend_from_slice(&encode_entry(&e)[0].to_le_bytes());
        assert!(matches!(
            SpaceMap::decode(&buf, 0, 100, ASHIFT),
            Err(Error::Corrupt)
        ));
    }

    // ── encode() block-padding (two-word no-straddle) ─────────────────

    #[test]
    fn encode_pads_two_word_at_block_boundary() {
        // A one-word ALLOC entry followed by a two-word ALLOC entry (a vdev id
        // forces the two-word form). At a 16-byte block (2 words), the two-word
        // entry would straddle the boundary, so a debug pad word must be
        // inserted before it.
        let blocksize = 16u64; // 2 words per block
        let sm = SpaceMap::from_entries(
            0,
            1u64 << 16,
            ASHIFT,
            vec![
                SpaceMapEntry {
                    typ: MapType::Alloc,
                    vdev: 0,
                    offset: 0,
                    run: 1, // one-word
                },
                SpaceMapEntry {
                    typ: MapType::Alloc,
                    vdev: 1,   // forces the two-word form
                    offset: 5, // non-adjacent to entry 1 → not coalesced
                    run: 1 << 15,
                },
            ],
        )
        .unwrap();
        assert_eq!(sm.entries().len(), 2); // not coalesced (non-adjacent)
        let (phys, padded) = sm.encode(blocksize);
        // in_block=1 when the two-word entry arrives → 1 pad word inserted → 4 words.
        assert_eq!(padded.len(), 32);
        assert_eq!(padded.len() % (blocksize as usize), 0);
        assert_eq!(phys.smp_length, 32);
        // Round-trips through decode (the debug pad is skipped).
        let rt = SpaceMap::decode_phys(&phys, &padded, 0, 1u64 << 16, ASHIFT).unwrap();
        assert_eq!(rt.alloc_space(), 1 + (1 << 15));
    }

    // ── apply (the log-replay primitive) ───────────────────────────────

    #[test]
    fn apply_is_order_sensitive_last_write_wins() {
        let mut sm = SpaceMap::new(0, 64, ASHIFT).unwrap(); // all FREE
        sm.apply(0, 16, MapType::Alloc).unwrap();
        assert!(sm.is_allocated(8));
        assert_eq!(sm.alloc_space(), 16);
        assert_eq!(sm.free_space(), 48);
        sm.apply(4, 8, MapType::Free).unwrap(); // carve a hole back
        assert!(!sm.is_allocated(8));
        assert!(sm.is_allocated(0));
        assert_eq!(sm.alloc_space(), 8);
        sm.apply(0, 16, MapType::Alloc).unwrap(); // re-allocate over both
        assert!(sm.is_allocated(8));
        assert!(sm.is_allocated(0));
        assert_eq!(sm.alloc_space(), 16);
        assert_eq!(sm.free_space(), 48);
    }

    #[test]
    fn apply_matches_alloc_free_semantics() {
        // Same final states as the pre-condition-checked paths.
        let mut a = SpaceMap::new(0, 64, ASHIFT).unwrap();
        let mut b = SpaceMap::new(0, 64, ASHIFT).unwrap();
        a.alloc(16).unwrap();
        b.apply(0, 16, MapType::Alloc).unwrap();
        assert_eq!(a.entries(), b.entries());
        a.free(0, 8).unwrap();
        b.apply(0, 8, MapType::Free).unwrap();
        assert_eq!(a.entries(), b.entries());
    }

    #[test]
    fn apply_rejects_zero_units() {
        let mut sm = SpaceMap::new(0, 64, ASHIFT).unwrap();
        assert!(matches!(
            sm.apply(0, 0, MapType::Alloc),
            Err(Error::InvalidArgument)
        ));
    }

    #[test]
    fn apply_rejects_out_of_bounds() {
        let mut sm = SpaceMap::new(0, 64, ASHIFT).unwrap();
        assert!(matches!(
            sm.apply(60, 8, MapType::Alloc),
            Err(Error::Corrupt)
        ));
        // Overflow of the end computation is corrupt, not a panic.
        assert!(matches!(
            sm.apply(u64::MAX - 2, 4, MapType::Alloc),
            Err(Error::Corrupt)
        ));
    }
}

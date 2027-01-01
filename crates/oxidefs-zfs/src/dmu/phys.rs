//! # Layer 4 — `dmu::phys`: the on-disk DMU structures (PLAN §4.2, §4.5)
//!
//! The byte-for-byte C-ABI mirrors of the OpenZFS on-disk structures the DMU
//! owns: [`DnodePhys`] (`dnode_phys_t`, 512 bytes), [`ZilHeader`]
//! (`zil_header_t`, 192 bytes), and [`ObjsetPhys`] (`dmu_objset_phys_t`,
//! 4096 bytes). Each is `#[repr(C)]` and byte-identical to the OpenZFS C type
//! (rule #4), pinned by the golden-offset tests below (binary-compat method #1)
//! against the C probe (`tests/abi/abi_probe.c`).
//!
//! The C `union` tail of a dnode (a block-pointer array **or** a bonus buffer
//! **or** a spill slot) is modeled as a raw byte array with typed accessors
//! ([`DnodePhys::blkptr`], [`DnodePhys::bonus`], [`DnodePhys::spill`]).
//!
//! ## no_std
//!
//! `no_std`-clean: plain data, `alloc`-free, no I/O (a pure on-disk record —
//! the read / write of these structures is the DMU's job, not the record's).

use core::mem;

use crate::io::blkptr::{BlkPtr, BlkPtrRaw, DvaRaw};

// ─────────────────────────────────────────────────────────────────────
// Constants (include/sys/dnode.h, include/sys/zil.h, include/sys/dmu_objset.h)
// ─────────────────────────────────────────────────────────────────────

/// `DNODE_CORE_SIZE` — the bytes of a dnode before the blkptr/bonus union (64).
pub const DNODE_CORE_SIZE: usize = 64;
/// `DNODE_SHIFT` — a dnode is `512 = 1 << 9` bytes on disk.
pub const DNODE_SHIFT: u32 = 9;
/// `DNODE_MIN_SIZE` — 512 bytes.
pub const DNODE_MIN_SIZE: usize = 1 << DNODE_SHIFT;
/// The dnode-array data-block size — 16 KiB in the Klaras C pools (the meta
/// dnode's `dn_datablkszsec == 32` sectors). The on-disk array packs
/// [`DNODES_PER_ARRAY_BLOCK`] dnode records per block.
pub const DNODE_ARRAY_BLOCK: u64 = 1 << 14;
/// dnode slots per dnode-array block (16 KiB / 512 B = 32).
pub const DNODES_PER_ARRAY_BLOCK: u64 = DNODE_ARRAY_BLOCK / DNODE_MIN_SIZE as u64;
/// `DN_OLD_MAX_BONUSLEN` — the bonus length (`512 - 64 - sizeof(blkptr_t)`).
pub const DN_OLD_MAX_BONUSLEN: usize =
    DNODE_MIN_SIZE - DNODE_CORE_SIZE - mem::size_of::<BlkPtrRaw>();
/// `DN_MAX_NBLKPTR` — the top-level blkptrs the dnode tail holds in the
/// block-pointer view (`1 + DN_OLD_MAX_BONUSLEN / sizeof(blkptr_t)` = 3).
pub const DN_MAX_NBLKPTR: usize = 1 + DN_OLD_MAX_BONUSLEN / mem::size_of::<BlkPtrRaw>();
/// The dnode tail (the blkptr/bonus/spill union) in bytes (`512 - 64` = 448).
pub const DN_TAIL_SIZE: usize = DNODE_MIN_SIZE - DNODE_CORE_SIZE;
/// `ZIO_OBJSET_MAC_LEN` — the objset MAC length (32 bytes each).
pub const ZIO_OBJSET_MAC_LEN: usize = 32;
/// `OBJSET_PHYS_SIZE_V2` — 2048 (the v2 objset header size).
pub const OBJSET_PHYS_SIZE_V2: usize = 2048;
/// `OBJSET_PHYS_SIZE_V3` — 4096 (the v3 objset header size, the current).
pub const OBJSET_PHYS_SIZE_V3: usize = 4096;

// ─────────────────────────────────────────────────────────────────────
// BlkPtrRaw <-> bytes (POD copy)
// ─────────────────────────────────────────────────────────────────────

/// Copy the bytes of a `#[repr(C)]` block pointer into a byte array.
///
/// `BlkPtrRaw` is plain-old-data (integer words + a raw digest), so a raw
/// byte copy is well-defined.
pub(crate) fn blkptr_raw_to_bytes(raw: &BlkPtrRaw) -> [u8; mem::size_of::<BlkPtrRaw>()] {
    let mut out = [0u8; mem::size_of::<BlkPtrRaw>()];
    // SAFETY: `raw` is a valid, live `BlkPtrRaw`; `out` is a fresh, correctly
    // sized array; the copy is within both objects' bounds.
    unsafe {
        core::ptr::copy_nonoverlapping(
            raw as *const BlkPtrRaw as *const u8,
            out.as_mut_ptr(),
            mem::size_of::<BlkPtrRaw>(),
        );
    }
    out
}

/// Reconstruct a `#[repr(C)]` block pointer from its raw byte representation.
pub(crate) fn blkptr_raw_from_bytes(bytes: &[u8]) -> BlkPtrRaw {
    assert!(bytes.len() == mem::size_of::<BlkPtrRaw>());
    // SAFETY: `bytes` holds a valid `BlkPtrRaw` byte representation; `BlkPtrRaw`
    // is `Copy` + POD, so the unaligned read is well-defined.
    unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const BlkPtrRaw) }
}

// ─────────────────────────────────────────────────────────────────────
// DnodePhys — the C `dnode_phys_t` (512 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `dnode_phys_t` — the on-disk dnode (`DNODE_MIN_SIZE` = 512 bytes).
///
/// The 64-byte core header plus the 448-byte blkptr/bonus/spill union tail
/// (modeled as [`DnodePhys::tail`]). `#[repr(C)]`, byte-identical to C.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct DnodePhys {
    /// `dn_type` — the object type (`DMU_OT_*`).
    pub dn_type: u8,
    /// `dn_indblkshift` — `log2` of the interior (indirect) block size
    /// (12 = 4 KiB, `DN_MIN_INDBLKSHIFT`).
    pub dn_indblkshift: u8,
    /// `dn_nlevels` — the number of indirection levels (0 = empty).
    pub dn_nlevels: u8,
    /// `dn_nblkptr` — the number of top-level blkptrs (≤ `DN_MAX_NBLKPTR`).
    pub dn_nblkptr: u8,
    /// `dn_bonustype` — the bonus (`sa`) layout id.
    pub dn_bonustype: u8,
    /// `dn_checksum` — the raw checksum value.
    pub dn_checksum: u8,
    /// `dn_compress` — the raw compression value.
    pub dn_compress: u8,
    /// `dn_flags` — the dnode flags.
    pub dn_flags: u8,
    /// `dn_datablkszsec` — the data block size in 512-byte sectors.
    pub dn_datablkszsec: u16,
    /// `dn_bonuslen` — the bonus length in bytes (0 = not a bonus layout).
    pub dn_bonuslen: u16,
    /// `dn_extra_slots` — the number of extra blkptr slots (0 for the MVP).
    pub dn_extra_slots: u8,
    /// `dn_pad2[3]` — reserved.
    pub dn_pad2: [u8; 3],
    /// `dn_maxblkid` — the highest allocated blkid (the object's extent).
    pub dn_maxblkid: u64,
    /// `dn_used` — the space used by this dnode (bytes).
    pub dn_used: u64,
    /// `dn_pad3[4]` — reserved.
    pub dn_pad3: [u64; 4],
    /// The blkptr/bonus/spill union tail (448 bytes; see the accessors).
    pub tail: [u8; DN_TAIL_SIZE],
}

impl DnodePhys {
    /// A zeroed dnode (a fresh / empty dnode).
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            dn_type: 0,
            dn_indblkshift: 12, // 4096-byte interior blocks (C DN_MIN_INDBLKSHIFT)
            dn_nlevels: 0,
            dn_nblkptr: 0,
            dn_bonustype: 0,
            dn_checksum: 0,
            dn_compress: 0,
            dn_flags: 0,
            dn_datablkszsec: 1, // 512 bytes = 1 sector
            dn_bonuslen: 0,
            dn_extra_slots: 0,
            dn_pad2: [0; 3],
            dn_maxblkid: 0,
            dn_used: 0,
            dn_pad3: [0; 4],
            tail: [0; DN_TAIL_SIZE],
        }
    }

    // -- top-level blkptrs (the union's block-pointer view) -------------

    /// Read the top-level blkptr at `i` (0-based, < `DN_MAX_NBLKPTR`).
    #[must_use]
    pub fn blkptr(&self, i: usize) -> BlkPtr {
        let off = i * mem::size_of::<BlkPtrRaw>();
        BlkPtr::from_raw(blkptr_raw_from_bytes(
            &self.tail[off..off + mem::size_of::<BlkPtrRaw>()],
        ))
    }

    /// Set the top-level blkptr at `i` (0-based, < `DN_MAX_NBLKPTR`).
    pub fn set_blkptr(&mut self, i: usize, bp: BlkPtr) {
        let off = i * mem::size_of::<BlkPtrRaw>();
        self.tail[off..off + mem::size_of::<BlkPtrRaw>()]
            .copy_from_slice(&blkptr_raw_to_bytes(&bp.to_raw()));
    }

    /// The raw (un-decoded) top-level blkptr at `i` (0-based, <
    /// `DN_MAX_NBLKPTR`) — the on-disk 128-byte form, so the embedded-payload
    /// fields (which the safe view decodes with the non-embedded size
    /// convention) can be read verbatim.
    #[must_use]
    pub fn blkptr_raw(&self, i: usize) -> BlkPtrRaw {
        let off = i * mem::size_of::<BlkPtrRaw>();
        blkptr_raw_from_bytes(&self.tail[off..off + mem::size_of::<BlkPtrRaw>()])
    }

    // -- bonus (the union's bonus view) ----------------------------------

    /// The bonus offset within the tail, in bytes.
    ///
    /// C `DN_BONUS` (`include/sys/dnode.h`):
    /// ```c
    /// #define DN_BONUS(dnp) \
    ///     ((void*)((dnp)->dn_bonus_flexible + ((dnp)->dn_nblkptr - 1) * \
    ///              sizeof (blkptr_t)))
    /// ```
    /// The bonus union member `dn_bonus_flexible` starts just after the
    /// *first* block pointer (offset `sizeof(blkptr_t)` within the tail), and
    /// is then advanced by `(dn_nblkptr - 1) * sizeof(blkptr_t)` — so the bonus
    /// sits **after all `dn_nblkptr` top-level block pointers**: offset
    /// `dn_nblkptr * sizeof(blkptr_t)` within the tail. For a dnode allocated
    /// to maximize bonus space (`dn_nblkptr == 1`, the case OX uses for every
    /// bonus-holding dnode and the C `DMU_OT_SA` special case) that is the
    /// legacy fixed `sizeof(blkptr_t)` offset. A C-written dnode whose
    /// `dn_nblkptr` was left high (e.g. the pool `spares` / `l2cache`
    /// `PACKED_NVLIST`, stored with `dn_nblkptr == 3`, bonus at tail `384`)
    /// puts the bonus later in the tail, past the (holed) extra block pointers.
    fn bonus_offset(&self) -> usize {
        // A dnode's `dn_nblkptr` is 1..=DN_MAX_NBLKPTR when live; an
        // uninitialized / free record reads `dn_nblkptr == 0`, for which the
        // bonus region is the whole tail (no block pointers) — clamp to a
        // single block pointer so the offset never underflows to 0 and the
        // caller still bounds the slice against `tail.len()`.
        let nblk = (self.dn_nblkptr as usize).max(1).min(DN_MAX_NBLKPTR);
        nblk * mem::size_of::<BlkPtrRaw>()
    }

    /// The bonus buffer.
    ///
    /// Its length is bounded by the tail remaining after the `dn_nblkptr`
    /// block pointers (a dnode with more block pointers has less bonus room —
    /// C `DN_MAX_BONUS_LEN`), so the `dn_nblkptr == 3` case yields a 64-byte
    /// window instead of the full 320, never an out-of-bounds read.
    #[must_use]
    pub fn bonus(&self) -> &[u8] {
        let off = self.bonus_offset();
        let len = self.tail.len().saturating_sub(off);
        &self.tail[off..off + len]
    }

    /// Mutable access to the bonus buffer.
    pub fn bonus_mut(&mut self) -> &mut [u8] {
        let off = self.bonus_offset();
        let len = self.tail.len().saturating_sub(off);
        &mut self.tail[off..off + len]
    }

    // -- spill (the union's spill view) ----------------------------------

    /// The spill slot (one blkptr at the tail's end).
    #[must_use]
    pub fn spill(&self) -> BlkPtr {
        let off = DN_TAIL_SIZE - mem::size_of::<BlkPtrRaw>();
        BlkPtr::from_raw(blkptr_raw_from_bytes(
            &self.tail[off..off + mem::size_of::<BlkPtrRaw>()],
        ))
    }

    /// Set the spill slot.
    pub fn set_spill(&mut self, bp: BlkPtr) {
        let off = DN_TAIL_SIZE - mem::size_of::<BlkPtrRaw>();
        self.tail[off..off + mem::size_of::<BlkPtrRaw>()]
            .copy_from_slice(&blkptr_raw_to_bytes(&bp.to_raw()));
    }

    /// Clear the dnode's block pointers, bonus, and spill (a hole / free).
    pub fn clear_blocks(&mut self) {
        for i in 0..DN_MAX_NBLKPTR {
            self.set_blkptr(i, BlkPtr::ZERO);
        }
        self.dn_nlevels = 0;
        self.dn_nblkptr = 0;
        self.dn_maxblkid = 0;
    }

    // -- dnode property helpers (C `dn_*` accessors) ---------------------

    /// The data block size in bytes (`dn_datablkszsec << 9`).
    #[must_use]
    pub const fn dblksz(&self) -> u64 {
        (self.dn_datablkszsec as u64) << 9
    }

    /// Set the data block size in bytes (rounds to a 512-byte sector count).
    pub fn set_dblksz(&mut self, bytes: u64) {
        let sec = (bytes + 511) / 512;
        self.dn_datablkszsec = sec.min(u16::MAX as u64) as u16;
    }

    /// Set the bonus length (`dnode_setbonuslen`).
    pub fn set_bonuslen(&mut self, len: u16) {
        self.dn_bonuslen = len;
    }

    /// Set the bonus (`sa`) layout type (`dnode_setbonus_type`).
    pub fn set_bonus_type(&mut self, typ: u8) {
        self.dn_bonustype = typ;
    }

    /// Remove the spill slot (C `dnode_rm_spill` + `dnode_sync`'s spill kill).
    ///
    /// C kills the spill **only when `DNODE_FLAG_SPILL_BLKPTR` is set**
    /// (`dnode_sync.c`: `kill_spill` is gated on the flag), and even then
    /// merely frees the block and clears the flag — it **never zeroes the
    /// slot bytes** (the stale blkptr stays; the flag is what invalidates it).
    /// A dnode without the flag carries bonus / padding in the slot, not a
    /// blkptr: the slot is the tail's last 64 bytes and the bonus occupies
    /// `128..128 + dn_bonuslen` (up to 384), so a `dn_bonuslen > 320` dnode's
    /// live bonus bytes sit in the slot. Zeroing it unconditionally would
    /// clobber them — C leaves them untouched (X02-B BUG B).
    pub fn rm_spill(&mut self) {
        self.dn_flags &= !super::dnode::dnode_flags::SPILL_BLKPTR;
    }

    // -- endianness (C `dnode_byteswap`) ---------------------------------

    /// Byte-swap the on-disk dnode (C `dnode_byteswap`): swap the multi-byte
    /// header fields and each top-level blkptr's words. Applying it twice
    /// yields the original (a no-op on a same-endian host).
    ///
    /// The blkptrs are swapped **in place on the raw bytes** — the DVA words
    /// carry bitfield gap bits (`asize`/`vdev` do not tile the word), so we must
    /// never round-trip them through the safe `BlkPtr` view (which would zero
    /// the gaps and break the involution). This mirrors C, which `BSWAP_64`s
    /// each word of the raw `blkptr_t`.
    pub fn byteswap(&mut self) {
        self.dn_datablkszsec = self.dn_datablkszsec.swap_bytes();
        self.dn_bonuslen = self.dn_bonuslen.swap_bytes();
        self.dn_maxblkid = self.dn_maxblkid.swap_bytes();
        self.dn_used = self.dn_used.swap_bytes();
        for w in self.dn_pad3.iter_mut() {
            *w = w.swap_bytes();
        }
        for i in 0..DN_MAX_NBLKPTR {
            let off = i * mem::size_of::<BlkPtrRaw>();
            let raw = blkptr_raw_from_bytes(&self.tail[off..off + mem::size_of::<BlkPtrRaw>()]);
            let swapped = byteswap_blkptr_raw(raw);
            self.tail[off..off + mem::size_of::<BlkPtrRaw>()]
                .copy_from_slice(&blkptr_raw_to_bytes(&swapped));
        }
    }

    // -- on-disk serialization (POD copy) --------------------------------

    /// Serialize the dnode to its on-disk 512-byte record.
    ///
    /// `DnodePhys` is `#[repr(C)]` and plain-old-data (integer fields + a raw
    /// byte tail), so a raw byte copy is well-defined (the same pattern as
    /// [`blkptr_raw_to_bytes`]).
    #[must_use]
    pub fn to_bytes(&self) -> [u8; DNODE_MIN_SIZE] {
        let mut out = [0u8; DNODE_MIN_SIZE];
        // SAFETY: `self` is a valid, live `DnodePhys`; `out` is a fresh,
        // correctly sized array; the copy is within both objects' bounds.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self as *const DnodePhys as *const u8,
                out.as_mut_ptr(),
                DNODE_MIN_SIZE,
            );
        }
        out
    }

    /// Reconstruct a dnode from its on-disk 512-byte record (the inverse of
    /// [`Self::to_bytes`]).
    pub fn from_bytes(bytes: &[u8]) -> Self {
        assert!(bytes.len() == DNODE_MIN_SIZE);
        // SAFETY: `bytes` holds a valid `DnodePhys` byte representation; it is
        // `Copy` + POD, so the unaligned read is well-defined.
        unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const DnodePhys) }
    }

    /// `dn_type` (byte 0 of an on-disk record), read without materializing
    /// the full 512-byte [`Self`] (M3 blocker: the C-replay slot walk must
    /// not keep a per-slot 512-byte value-local on the kernel stack).
    #[must_use]
    pub const fn dn_type_at(rec: &[u8]) -> u8 {
        rec[0]
    }

    /// `dn_extra_slots` (byte 12: after `dn_type`..`dn_flags` (8 × 1) and
    /// `dn_datablkszsec` / `dn_bonuslen` (2 × 2)), read without
    /// materializing the full 512-byte [`Self`] — see [`Self::dn_type_at`].
    #[must_use]
    pub const fn dn_extra_slots_at(rec: &[u8]) -> u8 {
        rec[12]
    }

    // -- dnode geometry (C `dn_extra_slots` / `dn_num_slots`) -------------

    /// The number of 512-byte slots this dnode spans (`dn_extra_slots + 1`,
    /// C `dn_num_slots = dn_extra_slots + 1`).
    #[must_use]
    pub const fn num_slots(&self) -> usize {
        self.dn_extra_slots as usize + 1
    }

    /// The on-disk size in bytes of this dnode (C
    /// `(dnp->dn_extra_slots + 1) << DNODE_SHIFT`, i.e. `num_slots * 512`).
    #[must_use]
    pub const fn dnode_size(&self) -> usize {
        self.num_slots() * DNODE_MIN_SIZE
    }

    /// Whether this is a legacy 512-byte dnode (`dn_extra_slots == 0`) — the
    /// only size the OxideFS read path currently honors. A larger dnode is
    /// the `large_dnode` / `dnodesize` feature (see [`crate::dmu::geometry`]).
    #[must_use]
    pub const fn is_legacy(&self) -> bool {
        self.dn_extra_slots == 0
    }
}

/// Byte-swap the words of a `#[repr(C)]` block pointer (its digest bytes are
/// order-agnostic and left as-is).
fn byteswap_blkptr_raw(raw: BlkPtrRaw) -> BlkPtrRaw {
    BlkPtrRaw {
        blk_dva: [
            DvaRaw {
                word0: raw.blk_dva[0].word0.swap_bytes(),
                word1: raw.blk_dva[0].word1.swap_bytes(),
            },
            DvaRaw {
                word0: raw.blk_dva[1].word0.swap_bytes(),
                word1: raw.blk_dva[1].word1.swap_bytes(),
            },
            DvaRaw {
                word0: raw.blk_dva[2].word0.swap_bytes(),
                word1: raw.blk_dva[2].word1.swap_bytes(),
            },
        ],
        blk_prop: raw.blk_prop.swap_bytes(),
        blk_prop2: raw.blk_prop2.swap_bytes(),
        blk_pad: raw.blk_pad.swap_bytes(),
        blk_birth_word: [
            raw.blk_birth_word[0].swap_bytes(),
            raw.blk_birth_word[1].swap_bytes(),
        ],
        blk_fill: raw.blk_fill.swap_bytes(),
        blk_cksum: raw.blk_cksum, // raw bytes — byte order is not a field of the digest
    }
}

// ─────────────────────────────────────────────────────────────────────
// ZilHeader — the C `zil_header_t` (192 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `zil_header_t` — the objset's ZIL (zilog) header (192 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ZilHeader {
    /// `zh_claim_txg` — the txg that claimed the log.
    pub zh_claim_txg: u64,
    /// `zh_replay_seq` — the replay sequence.
    pub zh_replay_seq: u64,
    /// `zh_log` — the blkptr to the log block.
    pub zh_log: BlkPtrRaw,
    /// `zh_claim_blk_seq` — the claim block sequence.
    pub zh_claim_blk_seq: u64,
    /// `zh_flags` — the ZIL flags.
    pub zh_flags: u64,
    /// `zh_claim_lr_seq` — the claim log-record sequence.
    pub zh_claim_lr_seq: u64,
    /// `zh_pad[3]` — reserved.
    pub zh_pad: [u64; 3],
}

impl ZilHeader {
    /// A zeroed ZIL header (an unclaimed log).
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            zh_claim_txg: 0,
            zh_replay_seq: 0,
            zh_log: BlkPtrRaw::ZERO,
            zh_claim_blk_seq: 0,
            zh_flags: 0,
            zh_claim_lr_seq: 0,
            zh_pad: [0; 3],
        }
    }

    /// The log block pointer.
    #[must_use]
    pub const fn log(&self) -> BlkPtr {
        BlkPtr::from_raw(self.zh_log)
    }

    /// Set the log block pointer.
    pub fn set_log(&mut self, bp: BlkPtr) {
        self.zh_log = bp.to_raw();
    }

    /// Byte-swap the multi-byte fields (C `zil_byteswap`); an involution.
    pub fn byteswap(&mut self) {
        self.zh_claim_txg = self.zh_claim_txg.swap_bytes();
        self.zh_replay_seq = self.zh_replay_seq.swap_bytes();
        self.zh_claim_blk_seq = self.zh_claim_blk_seq.swap_bytes();
        self.zh_flags = self.zh_flags.swap_bytes();
        self.zh_claim_lr_seq = self.zh_claim_lr_seq.swap_bytes();
        for w in self.zh_pad.iter_mut() {
            *w = w.swap_bytes();
        }
        self.zh_log = byteswap_blkptr_raw(self.zh_log);
    }
}

// ─────────────────────────────────────────────────────────────────────
// ObjsetPhys — the C `dmu_objset_phys_t` (4096 bytes)
// ─────────────────────────────────────────────────────────────────────

/// The C `dmu_objset_phys_t` — the on-disk objset header (4096 bytes,
/// `OBJSET_PHYS_SIZE_V3`). The meta dnode, the ZIL header, the type/flags,
/// the MACs, the three used-block dnodes, and the reserved padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ObjsetPhys {
    /// `os_meta_dnode` — the objset's meta dnode (the dataset).
    pub os_meta_dnode: DnodePhys,
    /// `os_zil_header` — the ZIL header.
    pub os_zil_header: ZilHeader,
    /// `os_type` — the objset type (`DMU_OT_*`).
    pub os_type: u64,
    /// `os_flags` — the objset flags.
    pub os_flags: u64,
    /// `os_portable_mac[ZIO_OBJSET_MAC_LEN]` — the portable MAC.
    pub os_portable_mac: [u8; ZIO_OBJSET_MAC_LEN],
    /// `os_local_mac[ZIO_OBJSET_MAC_LEN]` — the local MAC.
    pub os_local_mac: [u8; ZIO_OBJSET_MAC_LEN],
    /// `os_pad0[...]` — reserved (240 bytes, pads to `OBJSET_PHYS_SIZE_V2`).
    pub os_pad0: [u8; OBJSET_PHYS_SIZE_V2
        - DNODE_MIN_SIZE * 3
        - mem::size_of::<ZilHeader>()
        - mem::size_of::<u64>() * 2
        - 2 * ZIO_OBJSET_MAC_LEN],
    /// `os_userused_dnode` — the user used-block dnode.
    pub os_userused_dnode: DnodePhys,
    /// `os_groupused_dnode` — the group used-block dnode.
    pub os_groupused_dnode: DnodePhys,
    /// `os_projectused_dnode` — the project used-block dnode.
    pub os_projectused_dnode: DnodePhys,
    /// `os_pad1[...]` — reserved (1536 bytes, pads to `OBJSET_PHYS_SIZE_V3`).
    pub os_pad1: [u8; OBJSET_PHYS_SIZE_V3 - OBJSET_PHYS_SIZE_V2 - DNODE_MIN_SIZE],
}

impl ObjsetPhys {
    /// A zeroed objset header.
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            os_meta_dnode: DnodePhys::zeroed(),
            os_zil_header: ZilHeader::zeroed(),
            os_type: 0,
            os_flags: 0,
            os_portable_mac: [0; ZIO_OBJSET_MAC_LEN],
            os_local_mac: [0; ZIO_OBJSET_MAC_LEN],
            os_pad0: [0; OBJSET_PHYS_SIZE_V2
                - DNODE_MIN_SIZE * 3
                - mem::size_of::<ZilHeader>()
                - mem::size_of::<u64>() * 2
                - 2 * ZIO_OBJSET_MAC_LEN],
            os_userused_dnode: DnodePhys::zeroed(),
            os_groupused_dnode: DnodePhys::zeroed(),
            os_projectused_dnode: DnodePhys::zeroed(),
            os_pad1: [0; OBJSET_PHYS_SIZE_V3 - OBJSET_PHYS_SIZE_V2 - DNODE_MIN_SIZE],
        }
    }

    /// Byte-swap the on-disk objset header (C `dmu_objset_byteswap`); an
    /// involution.
    pub fn byteswap(&mut self) {
        self.os_meta_dnode.byteswap();
        self.os_zil_header.byteswap();
        self.os_type = self.os_type.swap_bytes();
        self.os_flags = self.os_flags.swap_bytes();
        self.os_userused_dnode.byteswap();
        self.os_groupused_dnode.byteswap();
        self.os_projectused_dnode.byteswap();
    }

    // -- on-disk serialization (POD copy) --------------------------------

    /// Serialize the objset header to its on-disk [`OBJSET_PHYS_SIZE_V3`]
    /// (4096-byte) record.
    ///
    /// `ObjsetPhys` is `#[repr(C)]` and plain-old-data (integer fields, raw
    /// `BlkPtrRaw`s, and byte arrays), so a raw byte copy is well-defined (the
    /// same pattern as [`DnodePhys::to_bytes`]).
    #[must_use]
    pub fn to_bytes(&self) -> [u8; OBJSET_PHYS_SIZE_V3] {
        let mut out = [0u8; OBJSET_PHYS_SIZE_V3];
        // SAFETY: `self` is a valid, live `ObjsetPhys`; `out` is a fresh,
        // correctly sized array; the copy is within both objects' bounds.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self as *const ObjsetPhys as *const u8,
                out.as_mut_ptr(),
                OBJSET_PHYS_SIZE_V3,
            );
        }
        out
    }

    /// Reconstruct an objset header from its on-disk 4096-byte record (the
    /// inverse of [`Self::to_bytes`]).
    pub fn from_bytes(bytes: &[u8]) -> Self {
        assert!(bytes.len() == OBJSET_PHYS_SIZE_V3);
        // SAFETY: `bytes` holds a valid `ObjsetPhys` byte representation; it is
        // `Copy` + POD, so the unaligned read is well-defined.
        unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const ObjsetPhys) }
    }

    // -- stack-safe record accessors (kernel 16 KiB task-stack budget) -------
    //
    // A value local (or a `[u8; 4096]` `to_bytes` temporary) costs a 4 KiB
    // slot on the kernel stack, which overflowed the pool create / open /
    // sync frames (M3). The hot paths keep the 4 KiB record in a heap buffer
    // (`Vec<u8>`) and touch only the narrow fields through these accessors.

    /// The on-disk offset of `os_type` (after `os_meta_dnode` and
    /// `os_zil_header`).
    pub const OS_TYPE_OFFSET: usize = DNODE_MIN_SIZE + mem::size_of::<ZilHeader>();

    /// Read `os_meta_dnode` (offset 0) from a 4 KiB on-disk record without
    /// materializing the whole struct (the 512-byte dnode is the only thing
    /// the readers need).
    #[must_use]
    pub fn meta_dnode_at(bytes: &[u8]) -> DnodePhys {
        assert!(bytes.len() >= DNODE_MIN_SIZE);
        DnodePhys::from_bytes(&bytes[..DNODE_MIN_SIZE])
    }

    /// Write `dn` into the `os_meta_dnode` slot (offset 0) of a 4 KiB record.
    pub fn set_meta_dnode_at(bytes: &mut [u8], dn: &DnodePhys) {
        assert!(bytes.len() >= DNODE_MIN_SIZE);
        let b = dn.to_bytes();
        bytes[..DNODE_MIN_SIZE].copy_from_slice(&b);
    }

    /// Read `os_type` from a 4 KiB on-disk record.
    #[must_use]
    pub fn os_type_at(bytes: &[u8]) -> u64 {
        let end = Self::OS_TYPE_OFFSET + mem::size_of::<u64>();
        assert!(bytes.len() >= end);
        u64::from_le_bytes(
            bytes[Self::OS_TYPE_OFFSET..end]
                .try_into()
                .expect("8-byte slice"),
        )
    }

    /// Write `v` into `os_type` in a 4 KiB record.
    pub fn set_os_type_at(bytes: &mut [u8], v: u64) {
        let end = Self::OS_TYPE_OFFSET + mem::size_of::<u64>();
        assert!(bytes.len() >= end);
        bytes[Self::OS_TYPE_OFFSET..end].copy_from_slice(&v.to_le_bytes());
    }
}

impl Default for ObjsetPhys {
    fn default() -> Self {
        Self::zeroed()
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests (PLAN §6 green gate: the ABI golden-offset tests)
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    // -- sizes ---------------------------------------------------------

    #[test]
    fn dnode_phys_is_512_bytes() {
        assert_eq!(mem::size_of::<DnodePhys>(), DNODE_MIN_SIZE);
        assert_eq!(mem::size_of::<DnodePhys>(), 512);
    }

    #[test]
    fn dnode_phys_geometry_methods() {
        // A legacy dnode (dn_extra_slots == 0) is one 512-byte slot.
        let legacy = DnodePhys::zeroed();
        assert_eq!(legacy.dn_extra_slots, 0);
        assert_eq!(legacy.num_slots(), 1);
        assert_eq!(legacy.dnode_size(), 512);
        assert!(legacy.is_legacy());

        // A 4 KiB dnode spans 8 slots (7 extra) and is not legacy.
        let mut big = DnodePhys::zeroed();
        big.dn_extra_slots = 7;
        assert_eq!(big.num_slots(), 8);
        assert_eq!(big.dnode_size(), 4096);
        assert!(!big.is_legacy());
    }

    #[test]
    fn zil_header_is_192_bytes() {
        assert_eq!(mem::size_of::<ZilHeader>(), 192);
    }

    #[test]
    fn objset_phys_is_4096_bytes() {
        assert_eq!(mem::size_of::<ObjsetPhys>(), OBJSET_PHYS_SIZE_V3);
        assert_eq!(mem::size_of::<ObjsetPhys>(), 4096);
    }

    // -- dnode golden offsets (against the C probe) --------------------

    #[test]
    fn dnode_phys_core_offsets() {
        assert_eq!(mem::offset_of!(DnodePhys, dn_type), 0);
        assert_eq!(mem::offset_of!(DnodePhys, dn_indblkshift), 1);
        assert_eq!(mem::offset_of!(DnodePhys, dn_nlevels), 2);
        assert_eq!(mem::offset_of!(DnodePhys, dn_nblkptr), 3);
        assert_eq!(mem::offset_of!(DnodePhys, dn_bonustype), 4);
        assert_eq!(mem::offset_of!(DnodePhys, dn_checksum), 5);
        assert_eq!(mem::offset_of!(DnodePhys, dn_compress), 6);
        assert_eq!(mem::offset_of!(DnodePhys, dn_flags), 7);
        assert_eq!(mem::offset_of!(DnodePhys, dn_datablkszsec), 8);
        assert_eq!(mem::offset_of!(DnodePhys, dn_bonuslen), 10);
        assert_eq!(mem::offset_of!(DnodePhys, dn_extra_slots), 12);
        assert_eq!(mem::offset_of!(DnodePhys, dn_pad2), 13);
        assert_eq!(mem::offset_of!(DnodePhys, dn_maxblkid), 16);
        assert_eq!(mem::offset_of!(DnodePhys, dn_used), 24);
        assert_eq!(mem::offset_of!(DnodePhys, dn_pad3), 32);
        assert_eq!(mem::offset_of!(DnodePhys, tail), 64);
    }

    #[test]
    fn dnode_phys_union_offsets() {
        // The union view: the first blkptr at the tail start, the bonus one
        // blkptr in, the spill one blkptr from the tail's end (the C probe
        // pins these as dn_blkptr=64, dn_bonus=192, dn_spill=384).
        let tail = mem::offset_of!(DnodePhys, tail);
        let bp = mem::size_of::<BlkPtrRaw>();
        assert_eq!(tail, 64);
        assert_eq!(tail + 0, 64, "dn_blkptr[0]");
        assert_eq!(tail + bp, 192, "dn_bonus");
        assert_eq!(tail + (DN_TAIL_SIZE - bp), 384, "dn_spill");
    }

    #[test]
    fn dnode_constants_match_c() {
        assert_eq!(DNODE_CORE_SIZE, 64);
        assert_eq!(DN_OLD_MAX_BONUSLEN, 320);
        assert_eq!(DN_MAX_NBLKPTR, 3);
        assert_eq!(DN_TAIL_SIZE, 448);
    }

    // -- blkptr / bonus / spill accessors ------------------------------

    fn marker_bp(tag: u64, level: u8) -> BlkPtr {
        let mut b = BlkPtr::ZERO;
        b.blk_dva[0].asize = 4096;
        b.blk_dva[0].offset = 0x1000 * (tag as u64 + 1);
        b.blk_dva[0].vdev = 1;
        b.lsize = 4096;
        b.psize = 4096;
        b.level = level;
        b.fill = tag;
        b
    }

    #[test]
    fn blkptr_accessors_roundtrip() {
        let mut d = DnodePhys::zeroed();
        for i in 0..DN_MAX_NBLKPTR {
            d.set_blkptr(i, marker_bp(i as u64 + 7, 0));
        }
        for i in 0..DN_MAX_NBLKPTR {
            let got = d.blkptr(i);
            assert_eq!(got.fill, (i as u64) + 7, "blkptr[{i}] fill");
            assert_eq!(got.blk_dva[0].asize, 4096, "blkptr[{i}] asize");
        }
    }

    #[test]
    fn bonus_accessor_is_320_bytes() {
        let mut d = DnodePhys::zeroed();
        assert_eq!(d.bonus().len(), DN_OLD_MAX_BONUSLEN);
        d.bonus_mut().copy_from_slice(&[0xAB; DN_OLD_MAX_BONUSLEN]);
        assert_eq!(d.bonus(), &[0xAB; DN_OLD_MAX_BONUSLEN][..]);
        // The bonus overlaps the tail (one blkptr in), not the first blkptr.
        assert_eq!(d.bonus()[0], 0xAB);
    }

    #[test]
    fn rm_spill_clears_the_flag_not_the_slot() {
        let mut d = DnodePhys::zeroed();
        d.set_spill(marker_bp(99, 0));
        // With the flag set, `rm_spill` clears the flag but leaves the slot
        // bytes (C `dnode_sync` kills the spill by freeing the block and
        // clearing `DNODE_FLAG_SPILL_BLKPTR` — it never zeroes the slot).
        d.dn_flags |= crate::dmu::dnode::dnode_flags::SPILL_BLKPTR;
        d.rm_spill();
        assert_eq!(d.dn_flags & crate::dmu::dnode::dnode_flags::SPILL_BLKPTR, 0);
        assert_eq!(d.spill().fill, 99, "the stale slot bytes survive");
        // Without the flag (the slot is bonus / padding, not a blkptr), the
        // record must be byte-identical — C kills nothing (X02-B BUG B).
        let mut d2 = DnodePhys::zeroed();
        d2.set_spill(marker_bp(7, 0));
        let before = d2.to_bytes();
        d2.rm_spill();
        assert_eq!(d2.to_bytes(), before, "no-flag rm_spill is a no-op");
    }

    // -- byteswap round-trip -------------------------------------------

    #[test]
    fn dnode_byteswap_roundtrip() {
        let mut d = DnodePhys::zeroed();
        d.dn_datablkszsec = 8;
        d.dn_bonuslen = 16;
        d.dn_maxblkid = 12345;
        d.dn_used = 67890;
        d.dn_pad3 = [1, 2, 3, 4];
        for i in 0..DN_MAX_NBLKPTR {
            d.set_blkptr(i, marker_bp(i as u64, 0));
        }
        d.bonus_mut()[0] = 0x5A;
        let original = d;
        d.byteswap();
        d.byteswap();
        assert_eq!(d, original, "byteswap is an involution");
    }

    // -- zil / objset golden offsets -----------------------------------

    #[test]
    fn zil_header_offsets() {
        assert_eq!(mem::offset_of!(ZilHeader, zh_claim_txg), 0);
        assert_eq!(mem::offset_of!(ZilHeader, zh_replay_seq), 8);
        assert_eq!(mem::offset_of!(ZilHeader, zh_log), 16);
        assert_eq!(mem::offset_of!(ZilHeader, zh_claim_blk_seq), 144);
        assert_eq!(mem::offset_of!(ZilHeader, zh_flags), 152);
        assert_eq!(mem::offset_of!(ZilHeader, zh_claim_lr_seq), 160);
        assert_eq!(mem::offset_of!(ZilHeader, zh_pad), 168);
    }

    #[test]
    fn objset_phys_offsets() {
        assert_eq!(mem::offset_of!(ObjsetPhys, os_meta_dnode), 0);
        assert_eq!(mem::offset_of!(ObjsetPhys, os_zil_header), 512);
        assert_eq!(mem::offset_of!(ObjsetPhys, os_type), 704);
        assert_eq!(mem::offset_of!(ObjsetPhys, os_flags), 712);
        assert_eq!(mem::offset_of!(ObjsetPhys, os_portable_mac), 720);
        assert_eq!(mem::offset_of!(ObjsetPhys, os_local_mac), 752);
        assert_eq!(mem::offset_of!(ObjsetPhys, os_pad0), 784);
        assert_eq!(mem::offset_of!(ObjsetPhys, os_userused_dnode), 1024);
        assert_eq!(mem::offset_of!(ObjsetPhys, os_groupused_dnode), 1536);
        assert_eq!(mem::offset_of!(ObjsetPhys, os_projectused_dnode), 2048);
        assert_eq!(mem::offset_of!(ObjsetPhys, os_pad1), 2560);
    }

    #[test]
    fn objset_byteswap_roundtrip() {
        let mut o = ObjsetPhys::zeroed();
        o.os_type = 7;
        o.os_flags = 0xdeadbeef;
        o.os_meta_dnode.dn_used = 123;
        o.os_meta_dnode.set_blkptr(0, marker_bp(5, 0));
        o.os_zil_header.zh_flags = 99;
        let original = o;
        o.byteswap();
        o.byteswap();
        assert_eq!(o, original, "objset byteswap is an involution");
    }
}

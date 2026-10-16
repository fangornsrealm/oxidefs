//! # Layer 4 — `dmu::geometry`: dnode-size geometry (C `dnode.h` / `zfs_prop.c`)
//!
//! The "large dnode" geometry: the on-disk size of a dnode is
//! `dn_extra_slots + 1` 512-byte slots (C `dn_num_slots = dn_extra_slots + 1`,
//! `dnode.h:198`), ranging from the legacy 512-byte record
//! ([`super::phys::DNODE_MIN_SIZE`]) up to a full dnode-array block
//! (`DNODE_MAX_SIZE` = 16 KiB). This module is the shared oracle for that math
//! — the `size` ↔ `dn_extra_slots` ↔ `dnodesize` property mapping — pinned
//! against the C fork:
//!
//! - `include/sys/dnode.h` (`DNODE_MIN_SIZE` / `DNODE_MAX_SIZE`, the
//!   `dn_extra_slots` convention, `dnp->dn_extra_slots + 1 << DNODE_SHIFT`);
//! - `include/sys/fs/zfs.h` (`ZFS_DNSIZE_LEGACY` … `ZFS_DNSIZE_16K`);
//! - `module/zcommon/zfs_prop.c` (`dnsize_table`, the `dnodesize` registry);
//! - `module/zfs/dmu_objset.c` (`dnodesize_changed_cb`, the value → size map).
//!
//! The `dnodesize` dataset property is a **write-time** string
//! (`legacy` / `auto` / `1k` … `16k`); the on-disk dnode records only
//! `dn_extra_slots`. `legacy` (the default) means the 512-byte record and is
//! byte-identical to the pre-large-dnode format (`dn_extra_slots == 0`), so
//! software without large-dnode support reads it unchanged.
//!
//! ## no_std
//!
//! `no_std`-clean: pure integer math and byte-slice parsing, no I/O.

use alloc::vec::Vec;

use super::phys::{DnodePhys, DNODE_MIN_SIZE};

/// `DNODE_BLOCK_SHIFT` — the dnode-array (slot) block is 16 KiB (C `14`).
pub const DNODE_BLOCK_SHIFT: usize = 14;
/// `DNODE_MAX_SIZE` — a dnode spans at most one full 16 KiB array block.
pub const DNODE_MAX_SIZE: usize = 1 << DNODE_BLOCK_SHIFT; // 16384
/// `DNODE_MIN_SLOTS` — a legacy dnode consumes one 512-byte slot.
pub const DNODE_MIN_SLOTS: usize = DNODE_MIN_SIZE / DNODE_MIN_SIZE; // 1
/// `DNODE_MAX_SLOTS` — the most slots a single dnode may span (16 KiB / 512).
pub const DNODE_MAX_SLOTS: usize = DNODE_MAX_SIZE / DNODE_MIN_SIZE; // 32

// C `include/sys/fs/zfs.h` `ZFS_DNSIZE_*` — the `dnodesize` property values.
/// `ZFS_DNSIZE_LEGACY` (0) — the 512-byte dnode (pre-large-dnode format).
pub const DNSIZE_LEGACY: u64 = 0;
/// `ZFS_DNSIZE_AUTO` (1) — the filesystem picks; currently 1024.
pub const DNSIZE_AUTO: u64 = 1;
/// `ZFS_DNSIZE_1K` (1024).
pub const DNSIZE_1K: u64 = 1024;
/// `ZFS_DNSIZE_2K` (2048).
pub const DNSIZE_2K: u64 = 2048;
/// `ZFS_DNSIZE_4K` (4096).
pub const DNSIZE_4K: u64 = 4096;
/// `ZFS_DNSIZE_8K` (8192).
pub const DNSIZE_8K: u64 = 8192;
/// `ZFS_DNSIZE_16K` (16384).
pub const DNSIZE_16K: u64 = 16384;

/// Whether `size` is a legal dnode size: a multiple of 512 between the legacy
/// 512 and a full 16 KiB block.
#[must_use]
pub fn is_valid_dnode_size(size: usize) -> bool {
    size >= DNODE_MIN_SIZE && size <= DNODE_MAX_SIZE && size % DNODE_MIN_SIZE == 0
}

/// The on-disk size in bytes of a dnode with `extra_slots` extra slots, or
/// `None` if the slot count is out of range (C `(dn_extra_slots + 1) << DNODE_SHIFT`).
#[must_use]
pub fn size_of_extra_slots(extra_slots: u8) -> Option<usize> {
    let slots = extra_slots as usize + 1;
    (slots <= DNODE_MAX_SLOTS).then(|| slots * DNODE_MIN_SIZE)
}

/// The `dn_extra_slots` value for a dnode `size`, or `None` if `size` is not a
/// valid dnode size (C `size >> DNODE_SHIFT - 1`).
#[must_use]
pub fn extra_slots_for_size(size: usize) -> Option<u8> {
    if !is_valid_dnode_size(size) {
        return None;
    }
    let slots = size / DNODE_MIN_SIZE; // 1..=DNODE_MAX_SLOTS
    Some((slots - 1) as u8)
}

/// The user-facing `dnodesize` name for a property `value` (C `dnsize_table`),
/// or `None` for an unknown value.
#[must_use]
pub fn dnodesize_name(value: u64) -> Option<&'static str> {
    match value {
        DNSIZE_LEGACY => Some("legacy"),
        DNSIZE_AUTO => Some("auto"),
        DNSIZE_1K => Some("1k"),
        DNSIZE_2K => Some("2k"),
        DNSIZE_4K => Some("4k"),
        DNSIZE_8K => Some("8k"),
        DNSIZE_16K => Some("16k"),
        _ => None,
    }
}

/// The `dnodesize` property `value` for a `name` (C `dnsize_table`), or `None`
/// for an unknown name. This is the validation oracle for the `dnodesize`
/// property (C `zprop_check_dnodesize`).
#[must_use]
pub fn dnodesize_value(name: &str) -> Option<u64> {
    match name {
        "legacy" => Some(DNSIZE_LEGACY),
        "auto" => Some(DNSIZE_AUTO),
        "1k" => Some(DNSIZE_1K),
        "2k" => Some(DNSIZE_2K),
        "4k" => Some(DNSIZE_4K),
        "8k" => Some(DNSIZE_8K),
        "16k" => Some(DNSIZE_16K),
        _ => None,
    }
}

/// The on-disk dnode `size` for a `dnodesize` property `value` (C
/// `dmu_objset.c dnodesize_changed_cb`): `legacy` → 512, `auto` → 1024, and
/// the explicit sizes map to themselves. `None` for an unknown value.
#[must_use]
pub fn dnode_size_for_dnodesize(value: u64) -> Option<usize> {
    let size = match value {
        DNSIZE_LEGACY => DNODE_MIN_SIZE,
        DNSIZE_AUTO => DNODE_MIN_SIZE * 2,
        v => v as usize,
    };
    is_valid_dnode_size(size).then_some(size)
}

/// The canonical `dnodesize` property `value` for an on-disk dnode `size`
/// (the inverse of [`dnode_size_for_dnodesize`]: `legacy` for the 512-byte
/// record, the explicit size otherwise). `None` for an invalid size.
#[must_use]
pub fn dnodesize_for_size(size: usize) -> Option<u64> {
    if !is_valid_dnode_size(size) {
        return None;
    }
    Some(if size == DNODE_MIN_SIZE {
        DNSIZE_LEGACY
    } else {
        size as u64
    })
}

/// A live dnode found by the slot walk of a dnode-array block
/// ([`iter_dnode_array`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArrayDnode {
    /// The object id: `firstobj + slot`. C `dnode_next_offset_level` walks
    /// by *slot* and the object id at slot `i` is `block_base + i` — a large
    /// dnode's interior slots are consumed object ids, not dnodes.
    pub objid: u64,
    /// The 0-based slot (512-byte unit) of the dnode's first slot in the
    /// block.
    pub slot: u64,
    /// `dn_extra_slots` — the dnode occupies `extra_slots + 1` slots.
    pub extra_slots: u8,
}

/// Walk a dnode-array block the way C `dnode_next_offset_level` does
/// (`dnode.c:2611`): a live dnode with `dn_extra_slots == e` occupies
/// `e + 1` 512-byte slots, so the next dnode starts `e + 1` slots later
/// (`i += dnp[i].dn_extra_slots + 1`); free slots (`dn_type == 0`) are
/// skipped.
///
/// `firstobj` is the object id of slot 0 of the block (C `block_base`,
/// normally `block_id * 32`). Returns the live dnodes in slot order.
#[must_use]
pub fn iter_dnode_array(block: &[u8], firstobj: u64) -> Vec<ArrayDnode> {
    let mut out = Vec::new();
    let mut slot = 0u64;
    loop {
        let off = (slot as usize) * DNODE_MIN_SIZE;
        if off + DNODE_MIN_SIZE > block.len() {
            break; // past the last full 512-byte slot
        }
        let phys = DnodePhys::from_bytes(&block[off..off + DNODE_MIN_SIZE]);
        if phys.dn_type != 0 {
            out.push(ArrayDnode {
                objid: firstobj + slot,
                slot,
                extra_slots: phys.dn_extra_slots,
            });
        }
        slot += 1 + phys.dn_extra_slots as u64;
    }
    out
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn size_from_extra_slots_matches_c() {
        assert_eq!(size_of_extra_slots(0), Some(512));
        assert_eq!(size_of_extra_slots(1), Some(1024));
        assert_eq!(size_of_extra_slots(3), Some(2048));
        assert_eq!(size_of_extra_slots(7), Some(4096));
        assert_eq!(size_of_extra_slots(15), Some(8192));
        assert_eq!(size_of_extra_slots(31), Some(16384));
        assert_eq!(size_of_extra_slots(32), None); // wider than a block
    }

    #[test]
    fn extra_slots_roundtrip() {
        for size in [512usize, 1024, 2048, 4096, 8192, 16384] {
            let e = extra_slots_for_size(size).unwrap();
            assert_eq!(size_of_extra_slots(e), Some(size));
        }
    }

    #[test]
    fn invalid_sizes_rejected() {
        assert!(!is_valid_dnode_size(0));
        assert!(!is_valid_dnode_size(511));
        assert!(!is_valid_dnode_size(768)); // not a multiple of 512
        assert!(!is_valid_dnode_size(16896)); // > 16 KiB
        assert!(is_valid_dnode_size(512));
        assert!(is_valid_dnode_size(16384));
    }

    #[test]
    fn dnodesize_name_value_roundtrip() {
        for (value, name) in [
            (DNSIZE_LEGACY, "legacy"),
            (DNSIZE_AUTO, "auto"),
            (DNSIZE_1K, "1k"),
            (DNSIZE_2K, "2k"),
            (DNSIZE_4K, "4k"),
            (DNSIZE_8K, "8k"),
            (DNSIZE_16K, "16k"),
        ] {
            assert_eq!(dnodesize_name(value), Some(name));
            assert_eq!(dnodesize_value(name), Some(value));
        }
        assert_eq!(dnodesize_name(42), None);
        assert_eq!(dnodesize_value("bogus"), None);
    }

    #[test]
    fn dnodesize_to_size() {
        assert_eq!(dnode_size_for_dnodesize(DNSIZE_LEGACY), Some(512));
        assert_eq!(dnode_size_for_dnodesize(DNSIZE_AUTO), Some(1024));
        assert_eq!(dnode_size_for_dnodesize(DNSIZE_1K), Some(1024));
        assert_eq!(dnode_size_for_dnodesize(DNSIZE_16K), Some(16384));
        assert_eq!(dnode_size_for_dnodesize(123), None);
    }

    #[test]
    fn size_to_dnodesize() {
        assert_eq!(dnodesize_for_size(512), Some(DNSIZE_LEGACY));
        assert_eq!(dnodesize_for_size(1024), Some(DNSIZE_1K));
        assert_eq!(dnodesize_for_size(16384), Some(DNSIZE_16K));
        assert_eq!(dnodesize_for_size(999), None);
    }

    fn rec(dn_type: u8, extra_slots: u8) -> [u8; DNODE_MIN_SIZE] {
        let mut p = DnodePhys::zeroed();
        p.dn_type = dn_type;
        p.dn_extra_slots = extra_slots;
        p.to_bytes()
    }

    #[test]
    fn iter_walks_mixed_stride_like_c() {
        // A 16 KiB array block: slot 0 legacy (type 1), slot 1 free, slot 2 a
        // 1 KiB dnode (type 2, extra 1, consumes slots 2–3), slot 4 legacy
        // (type 3), rest free.
        let mut block = [0u8; DNODE_MAX_SIZE];
        block[..DNODE_MIN_SIZE].copy_from_slice(&rec(1, 0));
        block[1024..1024 + DNODE_MIN_SIZE].copy_from_slice(&rec(2, 1));
        block[2048..2048 + DNODE_MIN_SIZE].copy_from_slice(&rec(3, 0));
        let dnodes = iter_dnode_array(&block, 1024);
        assert_eq!(
            dnodes,
            vec![
                ArrayDnode {
                    objid: 1024,
                    slot: 0,
                    extra_slots: 0
                },
                ArrayDnode {
                    objid: 1026,
                    slot: 2,
                    extra_slots: 1
                },
                ArrayDnode {
                    objid: 1028,
                    slot: 4,
                    extra_slots: 0
                },
            ]
        );
        // The 1 KiB dnode consumed slot 3 — no dnode at objid 1027.
        assert!(dnodes.iter().all(|d| d.objid != 1027));
    }

    #[test]
    fn iter_walks_all_legacy_like_plain32() {
        // All-legacy block: the walk degenerates to the plain 512-byte stride.
        let mut block = [0u8; DNODE_MAX_SIZE];
        for s in [0usize, 1, 31] {
            block[s * DNODE_MIN_SIZE..s * DNODE_MIN_SIZE + DNODE_MIN_SIZE]
                .copy_from_slice(&rec(5, 0));
        }
        let dnodes = iter_dnode_array(&block, 992); // 31*32
        assert_eq!(dnodes.len(), 3);
        assert_eq!(
            dnodes[0],
            ArrayDnode {
                objid: 992,
                slot: 0,
                extra_slots: 0
            }
        );
        assert_eq!(
            dnodes[2],
            ArrayDnode {
                objid: 1023,
                slot: 31,
                extra_slots: 0
            }
        );
    }

    #[test]
    fn iter_stops_at_block_end_for_wide_dnode() {
        // A 16 KiB dnode (32 slots) at slot 0 fills the whole block.
        let mut block = [0u8; DNODE_MAX_SIZE];
        block[..DNODE_MIN_SIZE].copy_from_slice(&rec(9, DNODE_MAX_SLOTS as u8 - 1)); // extra 31
        let dnodes = iter_dnode_array(&block, 0);
        assert_eq!(
            dnodes,
            vec![ArrayDnode {
                objid: 0,
                slot: 0,
                extra_slots: 31
            }]
        );
    }

    #[test]
    fn iter_is_safe_on_truncated_block() {
        // A partial block (one 1 KiB dnode, no room for a full second slot
        // after it) must stop at the end rather than read past it.
        let mut block = [0u8; DNODE_MIN_SIZE * 2];
        block[..DNODE_MIN_SIZE].copy_from_slice(&rec(2, 1));
        let dnodes = iter_dnode_array(&block, 0);
        assert_eq!(
            dnodes,
            vec![ArrayDnode {
                objid: 0,
                slot: 0,
                extra_slots: 1
            }]
        );
    }
}

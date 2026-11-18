//! # `sa` — the system-attribute engine (P0.8)
//!
//! The C `sa_os_t` / `sa_handle_t` over the DMU: the on-disk `sa_hdr_phys_t`
//! header + the TOC / ATTR / layout encodings (the ABI obligation, [`abi`]),
//! and the in-memory engine (`SaOs` = the attribute table + layouts + index
//! tabs; `SaHandle` = one object's bonus/spill buffers + their index tabs) in
//! [`core`], driving the existing `Objset` bonus/spill + the `Zap`
//! registry/layout/master ZAPs, all within one pool.
//!
//! ## C reference
//!
//! `../include/sys/sa.h` + `../include/sys/sa_impl.h` + `../module/zfs/sa.c`
//! (OpenZFS 2.4.4). The public surface maps to:
//!
//! | C function | Rust target |
//! |---|---|
//! | `sa_setup(os, sa_obj, reg, n, &user)` | [`SaOs::setup`] — idempotent |
//! | `sa_tear_down(os)` | [`SaOs::tear_down`] |
//! | `sa_enabled(os)` | [`SaOs::is_enabled`] |
//! | `sa_handle_get(os, objid, userp, type, &hdl)` | [`SaOs::handle_get`] |
//! | `sa_lookup(hdl, attr, buf, len)` | [`SaOs::lookup`] |
//! | `sa_size(hdl, attr, &size)` | [`SaOs::size`] |
//! | `sa_update(hdl, attr, buf, len, tx)` | [`SaOs::update`] |
//! | `sa_remove(hdl, attr, tx)` | [`SaOs::remove`] |
//! | `sa_byteswap(hdl, type)` (internal) | [`SaOs::sa_byteswap`] |
//! | `sa_hdrsize(hdr)` | [`sa_hdrsize`] (free fn) |
//!
//! ## Documented MVP deviations (§1.3 of the plan)
//!
//! 1. **No `dmu_tx_t`.** C stages the rewrite and commits it in the tx; the
//!    MVP writes durably inline (`set_bonus` / `write_spill` + the ZAP
//!    updates) — the same crash-consistent order, just not batched in a txg.
//! 2. **`sa_handle_get` loads the spill eagerly** when the dnode carries a
//!    spill block (C loads it lazily on first lookup of a spilled attr).
//! 3. **The ZAPs' dnode types** (`SA_MASTER_NODE` / `SA_ATTR_REGISTRATION` /
//!    `SA_ATTR_LAYOUTS`) are set by the spine-#3 I1 write path ([`core::SaOs::create_zpl`]
//!    + [`crate::zap::Zap::create_claim_typed`]); the generic
//!      [`core::SaOs::create`] (the arbitrary-attr baseline the `sa` unit suite
//!      pins) also carries the SA types, while non-SA `Zap::create` /
//!      `create_claim` keep `PLAIN_FILE_CONTENTS` (their MVP default).
//! 4. **`SA_ACL` byteswap is a pass-through** (the `zfs_acl_t` field bswap is
//!    deferred); the four array bswaps are exact.
//! 5. **Bulk / template / callback / uio / projid** forms are not modeled —
//!    the single-attr surface is the P0.8 gate; the bulk forms land with K4 D04.
//!
//! **Attr numbering:** the legacy ZPL set is fixed at indices 0–15, and
//! registry attributes are numbered at 16+. This is a deliberate, safe
//! deviation from C (which numbers registry attrs 0..N and conditionally adds
//! the legacy 16 only when the registry is empty — a latent out-of-bounds for
//! a non-empty registry under the ZFS ostype). The MVP is self-consistent
//! (no OOB), preserves the ZNODE legacy path exactly, and supports the SA
//! path. The legacy 16 are marked `registered = true` so they are never
//! re-persisted to the registry ZAP (they are a fixed, always-known set).
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the tables, no `RefCell`, `Send + Sync` (the
//! index tabs are owned / shared by value).

pub mod abi;
pub mod core;

pub use abi::{
    p2roundup, sa_bswap_data, sa_bswap_hdr, sa_byteswap_attr, sa_hdr_magic, sa_hdr_size_bytes,
    sa_hdrsize_for_var, sa_layout_info, sa_layout_num, sa_length, sa_lot_parse, sa_lot_serialize,
    sa_num_lengths, sa_set_hdr, sa_set_length, SaAttrReg, SaBswapType, SA_ATTR_MAX_LEN,
    SA_HDR_FIXED_SIZE, SA_LEGACY_ATTRS, SA_LEGACY_ZPL_BONUSLEN, SA_LEGACY_ZPL_LAYOUT, SA_MAGIC,
    SA_SPILL_SLOT, SA_ZPL_ATTRS, SA_ZPL_LAYOUT, SA_ZPL_PROJID,
};
pub use core::{SaHandle, SaIdxTab, SaLot, SaOs};

/// The header's byte size for a bonus buffer (C `sa_hdrsize`): 0 for a
/// non-SA (ZNODE) bonustype, else the `sa_layout_info` size field.
#[must_use]
pub fn sa_hdrsize(buf: &[u8]) -> u32 {
    if buf.len() < SA_HDR_FIXED_SIZE {
        return 0;
    }
    // Only a well-formed `sa` header carries the magic; a ZNODE bonus has no
    // header (the data is at offset 0). The C `sa_hdrsize` reads the field
    // directly, but the caller gates it on the bonustype — mirror that by
    // checking the magic.
    if sa_hdr_magic(buf) != SA_MAGIC {
        return 0;
    }
    sa_hdr_size_bytes(buf) as u32
}

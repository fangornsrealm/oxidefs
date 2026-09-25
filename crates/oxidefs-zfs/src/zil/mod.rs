//! Layer 6 — ZIL: the intent log (commit engine + crash replay).
//!
//! A faithful port of OpenZFS `module/zfs/zil.c` + `include/sys/zil.h` +
//! `include/sys/zil_impl.h`: the write path (`itx` → LWB → durable write,
//! the checksum chain-of-trust), the read path (`zil_parse` /
//! `zil_read_log_block` slim + legacy), the txg lifecycle hooks
//! (`zil_sync` / `zil_clean` / `zil_crash_clean`), and the claim / replay /
//! suspend engines.
//!
//! Layout:
//! - [`abi`] — the on-disk record formats (byte-pinned) and TX constants.
//! - [`zlog`] — the `zilog_t` state (`Zilog`), the LWB / itx structures,
//!   and the `GetWriteData` / `Replay` callback traits.
//! - [`commit`] — the write path (itx + LWB engines, commit, sync/clean).
//! - [`replay`] — the read path (parse, replay, destroy, suspend/resume).
//! - [`claim`] — the snapshot/claim + free engines.
//!
//! The C `zilog_t`'s `zl_header` (the `zil_header_t` pointer into the
//! dataset dnode bonus) is modeled here as an **owned** [`crate::dmu::phys::ZilHeader`]
//! value: this layer is self-contained and testable, and Layer 7 (DSL)
//! restores it from `ObjsetPhys::os_zil_header` on open and writes it back
//! on commit/sync.

pub mod abi;
pub mod claim;
pub mod commit;
pub mod replay;
pub mod zlog;

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod testutil;

pub use abi::{
    tx_ooo, Lr, LrAcl, LrAclCreate, LrAttr, LrAttrEnd, LrCloneRange, LrCreate, LrLink, LrOoo,
    LrRemove, LrRename, LrRenameWhiteout, LrSetattr, LrSetsaxattr, LrTruncate, LrWrite, LwbState,
    WrState, ZilChain, TX_ACL, TX_ACL_V0, TX_CI, TX_CLONE_RANGE, TX_COMMIT, TX_CREATE,
    TX_CREATE_ACL, TX_CREATE_ACL_ATTR, TX_CREATE_ATTR, TX_LINK, TX_MAX_TYPE, TX_MKDIR,
    TX_MKDIR_ACL, TX_MKDIR_ACL_ATTR, TX_MKDIR_ATTR, TX_MKXATTR, TX_REMOVE, TX_RENAME,
    TX_RENAME_EXCHANGE, TX_RENAME_WHITEOUT, TX_RMDIR, TX_SETATTR, TX_SETSAXATTR, TX_SYMLINK,
    TX_TRUNCATE, TX_WRITE, TX_WRITE2, ZIL_CLAIM_LR_SEQ_VALID, ZIL_MIN_BLKSZ, ZIL_REPLAY_NEEDED,
    ZIL_ZC_GUID_0, ZIL_ZC_GUID_1, ZIL_ZC_OBJSET, ZIL_ZC_SEQ,
};
pub use replay::{read_log_block, LogBlock};
pub use zlog::{GetWriteData, Itx, Lwb, Replay, Zilog};

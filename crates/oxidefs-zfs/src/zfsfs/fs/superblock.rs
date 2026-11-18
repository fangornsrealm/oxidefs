// SPDX-License-Identifier: MIT OR Apache-2.0
//! The dataset superblock read / write.

use super::*;

/// A read budget large enough for the MVP pool superblock body.
pub(super) const SB_READ_SIZE: u64 = 64 * 1024;

/// Read + deserialize the pool superblock at [`SUPERBLOCK_OFFSET`].
///
/// Public because a receive onto an **existing** dataset must open its
/// objset at the DMU level without mounting the ZPL layer (a partial
/// resumable target's header object may not be populated yet): the engine's
/// resume-receive path reads the superblock this way and drives
/// [`crate::Objset::open`] + [`crate::dmu::sendrecv::recv_into`] directly.
pub fn read_superblock(executor: &impl ZioExecutor, txg: Txg) -> OxideResult<DmuSuperblock> {
    let z = zio_read_phys(txg, ZioPriority::SyncRead, SUPERBLOCK_OFFSET, SB_READ_SIZE);
    z.set_data_buf(ZioBuf::with_len(SB_READ_SIZE as usize));
    let err = z.execute(executor);
    if !err.is_ok() {
        return Err(err.to_oxidefs_error());
    }
    DmuSuperblock::deserialize(&z.data_slice())
}

/// Serialize + write the pool superblock (durable).
pub(super) fn write_superblock(
    sb: &DmuSuperblock,
    txg: Txg,
    executor: &impl ZioExecutor,
) -> OxideResult<()> {
    let bytes = sb.serialize();
    let z = zio_write_phys(
        txg,
        ZioPriority::SyncWrite,
        SUPERBLOCK_OFFSET,
        bytes.len() as u64,
    );
    z.set_data(&bytes);
    let err = z.execute(executor);
    if !err.is_ok() {
        return Err(err.to_oxidefs_error());
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────
// ZIL itx builders (C `zfs_create_itx` / `zfs_write_itx` / …)
// ─────────────────────────────────────────────────────────────────────

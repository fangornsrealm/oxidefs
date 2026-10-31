//! Shared test fakes for the ZIL layer.
//!
//! Only compiled under `#[cfg(test)]` (see [`super`]): an in-memory pool
//! ([`MockExecutor`] device + [`DmuSuperblock`] allocator), the `Replay` /
//! `GetWriteData` callback fakes, and byte-exact record builders.

use std::sync::{Arc, Mutex};

use oxidefs_core::OxideResult;

use crate::dmu::space::DmuSuperblock;
use crate::io::blkptr::{BlkPtr, BlkPtrRaw};
use crate::io::zio::MockExecutor;
use crate::zil::abi::{
    Lr, LrSetattr, LrTruncate, LrWrite, WrState, TX_SETATTR, TX_TRUNCATE, TX_WRITE,
};
use crate::zil::zlog::{GetWriteData, Itx, Replay};

/// A vdev size (bytes) large enough for the mock pool plus many LWB blocks.
pub const VDEV_SIZE: u64 = 1 << 22; // 4 MiB
/// The zilog block-size ceiling (the LWB size; == `ZIL_MIN_BLKSZ`).
pub const BLOCK_SIZE: u64 = 4096;
/// A txg to commit / sync in the tests (≥ `Txg::MINIMUM`).
pub const TXG: u64 = 1;
/// A dataset object id.
pub const OBJSET_ID: u64 = 100;

/// An in-memory pool: the `MockExecutor` device plus the space allocator.
pub struct Pool {
    pub dev: MockExecutor,
    pub sb: DmuSuperblock,
}

impl Pool {
    /// A fresh 4 MiB in-memory pool.
    #[must_use]
    pub fn new() -> Self {
        Self {
            dev: MockExecutor::new(VDEV_SIZE as usize),
            sb: DmuSuperblock::new(VDEV_SIZE),
        }
    }

    /// The raw device bytes at `[offset, offset+len)`.
    #[must_use]
    pub fn read(&self, offset: u64, len: usize) -> Vec<u8> {
        let mem = self.dev.memory();
        let guard = mem.lock();
        guard[offset as usize..offset as usize + len].to_vec()
    }

    /// Allocate a block of `size` bytes, write `bytes` to it, and return the
    /// block pointer (for `WR_INDIRECT` data blocks the tests need on device).
    pub fn write_block(&mut self, size: u64, bytes: &[u8]) -> BlkPtr {
        let (vdev, offset) = self.sb.alloc_block(size).unwrap();
        let mut bp = BlkPtr::ZERO;
        bp.blk_dva[0] = crate::io::blkptr::Dva {
            asize: size,
            vdev,
            offset,
            gang: false,
        };
        bp.lsize = size;
        bp.psize = size;
        // Durable write through the executor (the mock backend).
        let z = crate::io::api::zio_write_phys(
            oxidefs_core::Txg::from_u64(TXG),
            crate::io::types::ZioPriority::SyncWrite,
            offset,
            size,
        );
        z.set_data(bytes);
        if !z.execute(&self.dev).is_ok() {
            panic!("write_block failed");
        }
        bp
    }
}

/// The (txtype, seq, reclen, data, byteswap) of each record a [`FakeReplay`]
/// applied, in the order it applied them (`reclen` is the raw record length,
/// which exceeds 192 for in-band write data).
pub type Applied = Vec<(u64, u64, usize, Option<Vec<u8>>, bool)>;

/// The C `lr_replayfunc_t` fake: records every record it re-applies.
pub struct FakeReplay {
    pub applied: Arc<Mutex<Applied>>,
}

impl FakeReplay {
    /// A fresh fake plus a caller-held handle to inspect what was applied.
    #[must_use]
    pub fn new() -> (Self, Arc<Mutex<Applied>>) {
        let applied = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                applied: applied.clone(),
            },
            applied,
        )
    }
}

impl Replay for FakeReplay {
    fn replay(
        &self,
        txtype: u64,
        lr: &[u8],
        data: Option<&[u8]>,
        byteswap: bool,
    ) -> OxideResult<()> {
        let seq = u64::from_le_bytes(lr[24..32].try_into().unwrap());
        self.applied.lock().unwrap().push((
            txtype,
            seq,
            lr.len(),
            data.map(<[u8]>::to_vec),
            byteswap,
        ));
        Ok(())
    }
}

/// The C `zil_get_data_t` fake:
/// - `WR_NEED_COPY` (`buf` non-empty): fills `buf` with `payload`;
/// - `WR_INDIRECT` (`buf` empty): sets `lrw.lr_blkptr` to `data_block`.
pub struct FakeGetData {
    pub payload: Vec<u8>,
    pub data_block: Option<BlkPtr>,
}

impl FakeGetData {
    /// A fake whose inline (NEED_COPY) payload is `payload`.
    #[must_use]
    pub fn new(payload: Vec<u8>) -> Self {
        Self {
            payload,
            data_block: None,
        }
    }

    /// A fake whose INDIRECT data block is `bp`.
    #[must_use]
    pub fn new_indirect(bp: BlkPtr) -> Self {
        Self {
            payload: Vec::new(),
            data_block: Some(bp),
        }
    }
}

impl GetWriteData for FakeGetData {
    fn get_data(
        &self,
        _oid: u64,
        _offset: u64,
        _length: u64,
        _gen: u64,
        lrw: &mut LrWrite,
        buf: &mut [u8],
    ) -> OxideResult<()> {
        if !buf.is_empty() {
            let n = core::cmp::min(buf.len(), self.payload.len());
            buf[..n].copy_from_slice(&self.payload[..n]);
        } else if let Some(bp) = self.data_block {
            lrw.lr_blkptr = bp.to_raw();
        }
        Ok(())
    }
}

/// Build an [`Itx`] wrapping `lr` bytes with the given write state and an
/// optional commit callback.
#[must_use]
pub fn make_itx(
    lr: Vec<u8>,
    wr_state: WrState,
    callback: Option<Box<dyn FnOnce(i32) + Send>>,
) -> Itx {
    Itx {
        itx_private: core::ptr::null_mut(),
        itx_gen: 0,
        itx_wr_state: wr_state,
        itx_sync: true,
        itx_callback: callback,
        itx_oid: 0,
        lr,
    }
}

/// A `TX_TRUNCATE` record (56 bytes).
#[must_use]
pub fn truncate_rec(foid: u64, offset: u64, length: u64) -> Vec<u8> {
    LrTruncate {
        common: Lr {
            lrc_txtype: TX_TRUNCATE,
            lrc_reclen: LrTruncate::SIZE as u64,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_foid: foid,
        lr_offset: offset,
        lr_length: length,
    }
    .to_bytes()
}

/// A `TX_SETATTR` record (112 bytes).
#[must_use]
pub fn setattr_rec(foid: u64, mask: u64, mode: u64) -> Vec<u8> {
    LrSetattr {
        common: Lr {
            lrc_txtype: TX_SETATTR,
            lrc_reclen: LrSetattr::SIZE as u64,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_foid: foid,
        lr_mask: mask,
        lr_mode: mode,
        lr_uid: 0,
        lr_gid: 0,
        lr_size: 0,
        lr_atime: [0; 2],
        lr_mtime: [0; 2],
    }
    .to_bytes()
}

/// A `TX_WRITE` record: the fixed 192-byte `LrWrite` prefix (no inline data).
#[must_use]
pub fn write_rec(foid: u64, offset: u64, length: u64) -> Vec<u8> {
    LrWrite {
        common: Lr {
            lrc_txtype: TX_WRITE,
            lrc_reclen: LrWrite::SIZE as u64,
            lrc_txg: 0,
            lrc_seq: 0,
        },
        lr_foid: foid,
        lr_offset: offset,
        lr_length: length,
        lr_blkoff: 0,
        lr_blkptr: BlkPtrRaw::ZERO,
    }
    .to_bytes()
}

/// A `TX_WRITE` record with `data` appended inline (`WR_COPIED` form), i.e.
/// the 192-byte prefix plus the payload. Per the C invariant the record's
/// `lrc_reclen` spans the in-band data (the replay walk advances by it).
#[must_use]
pub fn write_rec_copied(foid: u64, offset: u64, data: &[u8]) -> Vec<u8> {
    let mut rec = write_rec(foid, offset, data.len() as u64);
    rec[8..16].copy_from_slice(&((LrWrite::SIZE as u64 + data.len() as u64).to_le_bytes()));
    rec.extend_from_slice(data);
    rec
}

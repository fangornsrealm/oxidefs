// SPDX-License-Identifier: MIT OR Apache-2.0
//! File data-block I/O (C `znode_write` / `znode_free`).

// The helpers in this module are used only from *sibling* modules through
// the `use super::*` chain, which rustc's liveness analysis does not credit;
// allow the lint (every item here is in fact exercised by the VFS ops / replay).
#![allow(dead_code)]
use super::*;

/// Write `data` to file `zoid` at `offset` (whole blocks; a partial first /
/// last block is read-modify-written), updating the superblock.
pub(super) fn write_data(
    c: &mut Inner,
    zoid: u64,
    offset: u64,
    data: &[u8],
    txg: Txg,
) -> OxideResult<()> {
    let blocksize = c.blocksize;
    let len = data.len() as u64;
    if len == 0 {
        return Ok(());
    }
    // K5 I2: a clone reads / writes its own data object for the zoid
    // (`sync_clone`d from the snapshot's, shared at the block level), not the
    // head's (a head's `data_obj` is the identity `zoid`).
    let obj = c.data_obj(zoid);
    let start_blk = offset / blocksize;
    let end_blk = (offset + len - 1) / blocksize;
    let mut os = Objset::open(
        c.sb.clone(),
        &c.shared.arc,
        c.os_id,
        txg,
        c.shared.exec.as_ref(),
    )?;
    // K5 I1: the COW birth gate — a non-hole block born ≤ the newest
    // snapshot's txg is snapshot-shared and must be COW'd to a fresh block
    // before the in-place overwrite, or the snapshot would read the new bytes.
    // A head with no snapshot reports `Txg::INITIAL`, so the gate never fires
    // and rewrites stay in place (net-zero) as before.
    let snap_txg = c.snap_txg.unwrap_or(Txg::INITIAL);
    let mut pos = 0usize;
    let mut in_block = (offset % blocksize) as usize;
    let mut new_bytes: u64 = 0;
    let mut object_new = true;
    for blk in start_blk..=end_blk {
        let slice_len = core::cmp::min(len - pos as u64, blocksize - in_block as u64) as usize;
        let mut block = match os.read(obj, blk, txg, &c.shared.arc, c.shared.exec.as_ref()) {
            Ok(b) => {
                object_new = false;
                b
            }
            Err(Error::NotFound) => alloc::vec![0u8; blocksize as usize],
            Err(e) => return Err(e),
        };
        let bp = os.dnode(obj).and_then(|dn| dn.block(0, blk));
        // K5 D3.3: a slot that was a hole becomes a new pool allocation by
        // this write (`dsl_dataset_block_born`, charge `blocksize`); an
        // existing block is rewritten in place (C net-zero: no new space).
        // A never-written object has every slot as a hole.
        let was_hole = object_new || bp.map_or(true, |b| b.is_hole());
        if was_hole {
            new_bytes = new_bytes.saturating_add(blocksize);
        }
        // K5 I1: a snapshot-shared block (non-hole, born ≤ the newest
        // snapshot's txg) is COW'd to a fresh allocation before the in-place
        // overwrite (C `dsl_dataset_block_remapped`) — the snapshot keeps the
        // shared block, the head's slot points at the fresh one, which the
        // `os.write` below overwrites in place. The fresh block is a new pool
        // allocation: charge it as the COW'd remap (a plain born would
        // under-attribute, a double charge would over-attribute).
        let is_shared = !was_hole && bp.is_some_and(|b| b.birth_word[1] <= snap_txg.0);
        if is_shared {
            os.remap_block(obj, blk, txg, &c.shared.arc, c.shared.exec.as_ref())?;
            new_bytes = new_bytes.saturating_add(blocksize);
        }
        block[in_block..in_block + slice_len].copy_from_slice(&data[pos..pos + slice_len]);
        os.write(obj, blk, block, txg, &c.shared.arc, c.shared.exec.as_ref())?;
        pos += slice_len;
        in_block = 0;
    }
    c.sb = *os.close();
    if new_bytes > 0 {
        if let Some(sink) = c.space_sink.as_ref() {
            sink.diduse_space(new_bytes);
        }
    }
    Ok(())
}

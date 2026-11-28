// SPDX-License-Identifier: MIT OR Apache-2.0
//! Durability — `fsync` / `sync` / `commit_op` / header + superblock persist.

use super::*;

impl Zfs {
    /// Commit (durable) the dataset's pending intent-log records for `zoid`
    /// (C `zil_commit` / the `fsync`/`O_SYNC` path).
    ///
    /// # Errors
    ///
    /// [`Error::NoSpaceLeft`] if a record exceeds the per-block budget, or
    /// the pool is full.
    pub fn fsync(&mut self, zoid: u64, txg: Txg) -> OxideResult<()> {
        let c = &mut self.inner;
        // A C dataset has no ZIL to commit: its data + record are already
        // durable (write-through), so the fsync is a no-op.
        if c.layout == Layout::C {
            return Ok(());
        }
        c.zil
            .commit(&mut c.sb, c.shared.exec.as_ref(), txg.to_u64(), zoid, true)?;
        c.header.zh = c.zil.header;
        self.persist_header_and_sb(txg)
    }

    /// The txg-sync hook for this dataset's ZIL (C `zil_sync` + `zil_clean`,
    /// driven from the objset's txg-sync path): advance `zh_replay_seq` past
    /// every fully-synced LWB and free those blocks back to the pool, then
    /// persist the (possibly cleaned) header + superblock. After this, a crash
    /// no longer needs to replay the synced records (the open path
    /// [`Self::mount`] replays only what `sync` has not yet cleaned).
    ///
    /// # Errors
    ///
    /// The mapped ZIO error on a write failure.
    pub fn sync(&mut self, txg: Txg) -> OxideResult<()> {
        let c = &mut self.inner;
        // A C dataset has no ZIL to sync / clean: the data + record are
        // already durable, so this is a no-op.
        if c.layout == Layout::C {
            return Ok(());
        }
        c.zil.sync(txg.to_u64());
        c.zil.clean(&mut c.sb, txg.to_u64())?;
        c.header.zh = c.zil.header;
        self.persist_header_and_sb(txg)
    }

    // -- send (K6-10, C `dmu_send.c` full path) ----------------------------

    /// Log `itx` and commit it durably, then persist the header + superblock.
    /// A C dataset has no ZIL / header object: its mutations are applied
    /// durably by the DMU ops above (record + superblock), so the commit is a
    /// no-op (there is no object-3 header to log to or write back).
    #[allow(dead_code)]
    pub(super) fn commit_op(&mut self, txg: Txg, foid: u64, itx: Itx) -> OxideResult<()> {
        let c = &mut self.inner;
        if c.layout == Layout::C {
            return Ok(());
        }
        if itx.txtype() != 0 {
            c.zil.itx_assign(itx, txg.to_u64());
        }
        c.zil
            .commit(&mut c.sb, c.shared.exec.as_ref(), txg.to_u64(), foid, true)?;
        c.header.zh = c.zil.header;
        self.persist_header_and_sb(txg)
    }

    /// Write the header (object 3, block 0) and then the superblock (last).
    pub(super) fn persist_header_and_sb(&mut self, txg: Txg) -> OxideResult<()> {
        let c = &mut self.inner;
        let header_bytes = pad(c.header.to_bytes(), c.blocksize as usize);
        let mut os = Objset::open(
            c.sb.clone(),
            &c.shared.arc,
            c.os_id,
            txg,
            c.shared.exec.as_ref(),
        )?;
        os.write(
            ZFS_HEADER_OBJECT,
            0,
            header_bytes,
            txg,
            &c.shared.arc,
            c.shared.exec.as_ref(),
        )?;
        c.sb = *os.close();
        write_superblock(&c.sb, txg, c.shared.exec.as_ref())
    }
}

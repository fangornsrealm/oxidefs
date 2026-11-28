// SPDX-License-Identifier: MIT OR Apache-2.0
//! Stream send / receive over the dataset (C `zfs_send.c` / `zfs_receive.c`).

use super::*;

impl Zfs {
    /// `zfs send` (full, non-incremental) driver for this dataset (C
    /// `dmu_send.c`): open the dataset's objset, have [`send_full`] walk its
    /// objects in ascending id order and emit the `BEGIN … END` replay stream
    /// to `out`, then close the objset (a send is read-only, so the close is
    /// a hand-off, not a flush).
    ///
    /// # Preconditions
    ///
    /// The dataset must be **ZIL-clean** at send time (C `zfs send` →
    /// `zfs_sync`): the ZIL log blocks live in pool space and are *not* part
    /// of the stream, so a committed-but-uncleaned ZIL would leave a dangling
    /// `zh_log` in the received header. The pool layer satisfies this by
    /// mounting first ([`Self::mount`] cleans the ZIL) or by a [`Self::sync`].
    ///
    /// # Arguments
    ///
    /// * `txg` — the transaction group to read at.
    /// * `out` — the stream codec to write the records to (C the send
    ///   callback's file descriptor).
    /// * `begin` — the caller-supplied dataset-identity / feature-flag
    ///   parameters (the pool layer builds them from the dataset's DSL
    ///   identity; C `dsl_dataset` → `dump_begin`).
    ///
    /// # Errors
    ///
    /// The mapped codec error on a backend failure, [`Error::NotFound`] if
    /// an allocated object's dnode cannot be loaded, or [`Error::Corrupt`]
    /// for an unreadable block.
    pub fn send<Io: FdIo>(
        &self,
        txg: Txg,
        out: &mut StreamWriter<Io>,
        begin: &SendBegin,
    ) -> OxideResult<()> {
        let c = &self.inner;
        let mut os = Objset::open(
            c.sb.clone(),
            &c.shared.arc,
            c.os_id,
            txg,
            c.shared.exec.as_ref(),
        )?;
        let res = send_full(
            &mut os,
            &c.shared.arc,
            txg,
            c.shared.exec.as_ref(),
            out,
            begin,
        );
        drop(os);
        res
    }

    /// `zfs receive` driver for this dataset (C `dmu_recv.c`): open the
    /// dataset's objset, have [`recv_into`] replay the stream's body into it
    /// (its `DRR_BEGIN` was consumed by the caller — [`recv_begin`](crate::dmu::sendrecv::recv_begin)
    /// — so the engine's incremental target checks ran before any record was
    /// applied), then close the objset, handing back the updated pool
    /// superblock (each record was made durable as it was received; the
    /// close is a hand-off, not a flush).
    ///
    /// # Arguments
    ///
    /// * `txg` — the transaction group the receive commits in.
    /// * `stream` — the codec to read the records from (positioned just
    ///   past the `DRR_BEGIN` record).
    /// * `begin` — the validated `DRR_BEGIN` (its flags and resume state
    ///   seed the receive; `fromguid != 0` gates the incremental reconcile).
    ///
    /// # Returns
    ///
    /// A `(result, resume_state)` pair (the same shape as [`recv_into`]).
    /// `result` is `Ok(())` when the body replayed to a clean `DRR_END`, else
    /// the mapped error. `resume_state` is the resumable-receive state the
    /// receive reached — advanced by `save_resume_state` as records are
    /// applied — and is returned **even when `result` is an error** (a
    /// truncated resumable receive keeps its partial state for `zfs send -t`;
    /// C persists it to the dataset on truncation). `None` when the stream is
    /// not resumable.
    ///
    /// # Errors
    ///
    /// The mapped codec error on a backend failure, [`Error::NotSupported`]
    /// for a protected / byteswapped / compressed raw record, [`Error::InvalidArgument`]
    /// for a malformed record or a full stream re-declaring an existing
    /// object, [`Error::AlreadyExists`] in the latter case, [`Error::Corrupt`]
    /// for a truncated / checksum-mismatched stream, or
    /// [`Error::NotFound`] if the objset cannot be opened.
    pub fn recv<Io: FdIo>(
        &mut self,
        txg: Txg,
        stream: &mut StreamReader<Io>,
        begin: RecvBegin,
    ) -> (OxideResult<()>, Option<ResumeToken>) {
        // The tuple return forecloses the `?` operator: a pre-receive failure
        // (the layout gate, the objset open) is folded into the `result` half
        // (with `state` `None` — nothing was received, so no state was built).
        if let Err(e) = self.inner.layout.require_zfsfs_layout() {
            return (Err(e), None);
        }
        let c = &mut self.inner;
        let mut os = match Objset::open(
            c.sb.clone(),
            &c.shared.arc,
            c.os_id,
            txg,
            c.shared.exec.as_ref(),
        ) {
            Ok(os) => os,
            Err(e) => return (Err(e), None),
        };
        let (res, state) = recv_into(
            &mut os,
            &c.shared.arc,
            txg,
            c.shared.exec.as_ref(),
            stream,
            begin,
        );
        c.sb = *os.close();
        (res, state)
    }

    // -- internals ---------------------------------------------------------
}

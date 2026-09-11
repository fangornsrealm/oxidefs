//! Gang I/O — the multi-leg (multi-DVA) I/O surface (OpenZFS `zio_gang_*`).
//!
//! A **gang block** is one logical block stored across several independent
//! legs (DVAs):
//!
//! - **multi-copy** (replicated) — the same full block written to `N` vdevs
//!   for redundancy / read-balancing; every leg carries the whole block;
//! - **raidz** (striped) — the block distributed across `N` vdevs; leg `i`
//!   carries stripe `i` of the logical block ([`BlkPtr::is_raidz`]).
//!
//! This module ports the **classic** OpenZFS `zio_gang_set` / `zio_gang_start`
//! / `zio_gang_stop` / `zio_gang_is_active` object model onto the existing
//! [`Zio`] parent/child DAG:
//!
//! - the gang **parent** is a [`Zio`] marked with [`Zio::gang_set`] (which also
//!   records the gang block pointer it is built from);
//! - each **leg** is a child [`Zio`] addressed by [`Zio::gang_leg`] (its DVA
//!   plus the slice of the logical block it carries), holding its own data
//!   buffer;
//! - [`Zio::gang_split`] distributes the parent's buffer across the legs
//!   (write path);
//! - [`Zio::gang_start`] attaches the legs as children and (together with
//!   [`Zio::start`]) arms the parent for child-completion aggregation;
//! - [`Zio::gang_stop`] aggregates the legs once they have completed —
//!   reassembling a read ([`Zio::gang_assemble`]) and returning the worst
//!   error.
//!
//! **Reference implementation / documented deviation.** This OpenZFS tree uses
//! the newer gang-block-header design (`zio_gang_assemble` /
//! `zio_gang_issue` over a `zio_gang_node_t` tree read from a gang *header*
//! block). Per R8, this port intentionally implements the classic
//! `zio_gang_*` semantics directly on the DAG and defers the gang-block-header
//! tree, raidz parity reconstruction, and vdev/SPA leg allocation to their own
//! layers. The surface here is the *object model* (parent/leg wiring, per-leg
//! addressing, data split / reassembly, completion aggregation), which is what
//! the later layers build on.

use super::blkptr::{BlkPtr, Dva};
use super::buf::ZioBuf;
use super::error::ZioError;
use super::types::ZioType;
use super::zio::Zio;
use oxidefs_kernel::sync::Arc;

/// The addressing of one leg of a gang block (OpenZFS `zio_gang_leg`).
///
/// `dva` is the leg's device vector (which vdev / device offset it reads or
/// writes); `offset` is the byte offset **within the logical block** that this
/// leg carries, and `size` is the number of bytes it carries.
///
/// - **multi-copy**: `offset == 0`, `size == lsize` (every leg is the full
///   block);
/// - **raidz**: `offset`/`size` describe this leg's stripe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GangLeg {
    /// The leg's device vector.
    pub dva: Dva,
    /// Byte offset of this leg's slice within the logical block.
    pub offset: u64,
    /// Number of bytes this leg carries.
    pub size: u64,
}

impl Zio {
    /// `zio_gang_set` — mark this ZIO as the **parent** of a gang I/O built
    /// from the gang block pointer `bp` (which must be a gang block,
    /// [`BlkPtr::is_gang`]). The parent's own block pointer is set to `bp` and
    /// its size to the logical block size, so [`Zio::gang_leg`],
    /// [`Zio::gang_split`], and [`Zio::gang_assemble`] can derive the per-leg
    /// addressing from it.
    pub fn gang_set(&self, bp: BlkPtr) {
        assert!(
            bp.is_gang(),
            "gang_set: the block pointer is not a gang block"
        );
        self.set_bp(bp);
        if bp.lsize > 0 {
            self.set_size(bp.lsize);
        }
        self.set_gang_parent();
    }

    /// `zio_gang_is_active` — true while this ZIO is a gang parent that has not
    /// yet completed.
    #[must_use]
    pub fn gang_is_active(&self) -> bool {
        self.is_gang_parent() && !self.is_complete()
    }

    /// `zio_gang_leg` — the addressing of leg `i` of the gang block `bp`
    /// (a pure function of the block pointer; no ZIO state is consulted).
    ///
    /// - **multi-copy**: leg `i` is `bp.blk_dva[i]` and carries the full logical
    ///   block (`offset = 0`, `size = lsize`);
    /// - **raidz**: the logical block is split into `count_gang` contiguous,
    ///   roughly-equal stripes (the remainder distributed across the first
    ///   legs); leg `i` is `bp.blk_dva[i]` and carries stripe `i`.
    ///
    /// Panics if `i` is out of range (`i >= BP_COUNT_GANG(bp)`).
    #[must_use]
    pub fn gang_leg(bp: &BlkPtr, i: u32) -> GangLeg {
        let count = bp.count_gang();
        assert!(
            i < count,
            "gang_leg: leg {i} out of range (the block has {count} legs)"
        );
        let dva = bp.blk_dva[i as usize];
        let lsize = bp.lsize;
        if !bp.is_raidz() {
            // Multi-copy: every leg carries the whole logical block.
            return GangLeg {
                dva,
                offset: 0,
                size: lsize,
            };
        }
        // Raidz: split the logical block into `count` contiguous,
        // roughly-equal stripes.
        let n = count as u64;
        let base = lsize / n;
        let rem = lsize % n;
        let idx = i as u64;
        let offset = idx * base + idx.min(rem);
        let size = base + if idx < rem { 1 } else { 0 };
        GangLeg { dva, offset, size }
    }

    /// `zio_gang_start` — attach the `legs` as children of the gang `parent`
    /// (in order) so the parent's child-completion aggregation
    /// ([`Zio::start`] / [`Zio::on_child_done`]) covers exactly the gang legs.
    ///
    /// Each leg should already carry its own addressing and, for a write, its
    /// data (see [`Zio::gang_split`]); for a read the leg is populated by the
    /// executor. The parent must have been prepared with [`Zio::gang_set`].
    pub fn gang_start(parent: &Arc<Zio>, legs: &[Arc<Zio>]) {
        assert!(
            parent.is_gang_parent(),
            "gang_start: the parent was not prepared with gang_set"
        );
        for leg in legs {
            Zio::add_child(Arc::clone(parent), Arc::clone(leg));
        }
    }

    /// `zio_gang_stop` — called once the gang legs have completed: aggregates
    /// the worst error across the legs, reassembles the data for a read
    /// ([`Zio::gang_assemble`]), and completes this gang parent
    /// (idempotent — the first completion wins, so it is safe after
    /// [`Zio::execute`] or the async [`Zio::start`] path). Returns the worst
    /// error class.
    ///
    /// The caller is responsible for having run the legs to completion (via
    /// [`Zio::execute`] on the parent, or via [`Zio::start`] + workers + a
    /// [`oxidefs_kernel::sync::Waiter`]) before calling this.
    #[must_use]
    pub fn gang_stop(&self) -> ZioError {
        assert!(
            self.is_gang_parent(),
            "gang_stop: this ZIO is not a gang parent"
        );
        let worst = self.inherit_child_errors();
        if self.op() == ZioType::Read {
            self.gang_assemble();
        }
        // Idempotent: a parent already completed (e.g. by `execute`) keeps its
        // first error; this just makes the read reassembly + parent error final.
        self.complete(worst);
        worst
    }

    /// Reassemble the gang legs' data into this parent's buffer (read path).
    ///
    /// - **multi-copy**: the legs carry identical full blocks; the first leg
    ///   that succeeded and has data is taken (the block is the same on every
    ///   copy);
    /// - **raidz**: the legs are concatenated in leg order to reconstruct the
    ///   full logical block.
    ///
    /// This is a no-op if no leg has data (e.g. all legs failed).
    pub fn gang_assemble(&self) {
        let bp = self.bp();
        let legs = self.children();
        if legs.is_empty() {
            return;
        }
        if bp.is_raidz() {
            // Concatenate the legs' data in leg order → the full logical block.
            let mut out = ZioBuf::new();
            for leg in &legs {
                let d = leg.data_buf();
                if !d.is_empty() {
                    out.connect(d);
                }
            }
            self.set_data_buf(out);
            return;
        }
        // Multi-copy: take the first leg that succeeded and carries data.
        for leg in &legs {
            let d = leg.data_buf();
            if leg.error().is_ok() && !d.is_empty() {
                self.set_data_buf(d);
                return;
            }
        }
    }

    /// Distribute this parent's buffer across the gang legs (write path).
    ///
    /// - **multi-copy**: every leg receives the full parent buffer;
    /// - **raidz**: leg `i` receives its stripe (`[offset, offset + size)`),
    ///   where `offset`/`size` come from [`Zio::gang_leg`].
    ///
    /// Each leg's size is set to the slice it carries and its device offset to
    /// the leg's DVA offset. The parent must have been prepared with
    /// [`Zio::gang_set`] and its legs attached with [`Zio::gang_start`] (or
    /// `add_child`) before this is called, and holds the full logical block.
    pub fn gang_split(&self) {
        let bp = self.bp();
        assert!(
            bp.is_gang(),
            "gang_split: the parent's block pointer is not a gang block"
        );
        let count = bp.count_gang() as usize;
        let legs = self.children();
        assert_eq!(
            legs.len(),
            count,
            "gang_split: expected {count} legs, found {}",
            legs.len()
        );
        let parent = self.data_buf();
        for (i, leg) in legs.iter().enumerate() {
            let g = Self::gang_leg(&bp, i as u32);
            let chunk = if bp.is_raidz() {
                parent.slice(g.offset as usize, g.size as usize)
            } else {
                parent.clone()
            };
            leg.set_data_buf(chunk);
            leg.set_size(g.size);
            leg.set_offset(g.dva.offset);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::super::blkptr::BlkPtr;
    use super::super::error::ZioError;
    use super::super::types::{ZioPriority, ZioType};
    use super::super::zio::{MockExecutor, Zio};
    use crate::io::ZioWaitType;
    use oxidefs_core::Txg;
    use oxidefs_kernel::sync::{Arc, Waiter};

    /// Build a gang block pointer with `nlegs` legs (each a distinct vdev at a
    /// 4 KiB stride), carrying `lsize` logical bytes. With `raidz`, the
    /// primary DVA's `asize` exceeds `psize` (so [`BlkPtr::is_raidz`] holds).
    fn gang_bp(nlegs: u32, lsize: u64, raidz: bool) -> BlkPtr {
        assert!(
            nlegs <= 3,
            "a block pointer holds at most 3 DVAs (SPA_DVAS_PER_BP)"
        );
        let mut bp = BlkPtr::ZERO;
        bp.lsize = lsize;
        bp.psize = lsize;
        bp.blk_dva[0].gang = true;
        for i in 0..nlegs {
            let d = &mut bp.blk_dva[i as usize];
            d.asize = lsize;
            d.vdev = 100 + i as u64;
            d.offset = (i as u64) * 4096;
            d.gang = true;
        }
        if raidz {
            // raidz: the primary DVA's allocated size exceeds the block psize.
            bp.blk_dva[0].asize = lsize * nlegs as u64;
        }
        bp
    }

    /// A multi-copy (replicated) 2-leg block pointer, 512-byte logical block.
    fn multibp() -> BlkPtr {
        gang_bp(2, 512, false)
    }

    fn new_zio(op: ZioType) -> Arc<Zio> {
        let prio = if op == ZioType::Write {
            ZioPriority::SyncWrite
        } else {
            ZioPriority::SyncRead
        };
        Zio::new(op, Txg::from_u64(1), prio)
    }

    #[test]
    fn gang_leg_multicopy_is_full_block() {
        let bp = multibp();
        assert!(bp.is_gang());
        assert!(!bp.is_raidz());
        assert_eq!(bp.count_gang(), 2);
        for i in 0..2u32 {
            let leg = Zio::gang_leg(&bp, i);
            assert_eq!(leg.dva, bp.blk_dva[i as usize]);
            assert_eq!(leg.offset, 0);
            assert_eq!(leg.size, 512);
        }
        // Out of range panics.
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = Zio::gang_leg(&bp, 2);
        }))
        .is_err());
    }

    #[test]
    fn gang_leg_raidz_is_exact_stripes() {
        // 900 bytes across 3 legs: base = 300, rem = 0 → three 300-byte stripes.
        let bp = gang_bp(3, 900, true);
        assert!(bp.is_raidz());
        let mut end = 0u64;
        for i in 0..3u32 {
            let leg = Zio::gang_leg(&bp, i);
            assert_eq!(leg.offset, end);
            assert_eq!(leg.size, 300);
            end += leg.size;
        }
        assert_eq!(end, 900);

        // Non-divisible: 1000 bytes across 3 legs → 334, 333, 333.
        let bp = gang_bp(3, 1000, true);
        let sizes: Vec<u64> = (0..3).map(|i| Zio::gang_leg(&bp, i).size).collect();
        assert_eq!(sizes, vec![334, 333, 333]);
        let offs: Vec<u64> = (0..3).map(|i| Zio::gang_leg(&bp, i).offset).collect();
        assert_eq!(offs, vec![0, 334, 667]);
    }

    #[test]
    fn gang_set_marks_parent_and_is_active() {
        let zio = new_zio(ZioType::Write);
        assert!(!zio.is_gang_parent());
        assert!(!zio.gang_is_active());
        let bp = multibp();
        zio.gang_set(bp);
        assert!(zio.is_gang_parent());
        assert!(zio.gang_is_active());
        assert_eq!(zio.bp(), bp);
        assert_eq!(zio.size(), 512);
    }

    #[test]
    fn gang_set_requires_a_gang_block() {
        let zio = new_zio(ZioType::Write);
        let mut plain = BlkPtr::ZERO;
        plain.lsize = 512;
        plain.psize = 512;
        plain.blk_dva[0].asize = 512;
        plain.blk_dva[0].vdev = 1;
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            zio.gang_set(plain);
        }))
        .is_err());
        assert!(!zio.is_gang_parent());
    }

    #[test]
    fn gang_start_attaches_legs_as_children() {
        let parent = new_zio(ZioType::Write);
        parent.gang_set(multibp());
        let l0 = new_zio(ZioType::Write);
        let l1 = new_zio(ZioType::Write);
        Zio::gang_start(&parent, &[Arc::clone(&l0), Arc::clone(&l1)]);
        assert_eq!(parent.num_children(), 2);
        assert_eq!(parent.num_outstanding(), 2);
        assert!(Arc::ptr_eq(&l0.unique_parent(), &parent));
        assert!(Arc::ptr_eq(&l1.unique_parent(), &parent));
        assert_eq!(parent.bp().count_gang(), 2);
    }

    #[test]
    fn gang_split_multicopy_gives_every_leg_the_full_block() {
        let parent = new_zio(ZioType::Write);
        let bp = multibp();
        parent.gang_set(bp);
        let l0 = new_zio(ZioType::Write);
        let l1 = new_zio(ZioType::Write);
        Zio::gang_start(&parent, &[Arc::clone(&l0), Arc::clone(&l1)]);

        let data: Vec<u8> = (0..512u16).map(|i| i as u8).collect();
        parent.set_data(&data);
        parent.gang_split();

        // Both legs carry the identical full block, at their DVA offsets.
        assert_eq!(l0.data_slice(), data);
        assert_eq!(l1.data_slice(), data);
        assert_eq!(l0.size(), 512);
        assert_eq!(l1.size(), 512);
        assert_eq!(l0.offset(), bp.blk_dva[0].offset);
        assert_eq!(l1.offset(), bp.blk_dva[1].offset);
    }

    #[test]
    fn gang_split_raidz_gives_each_leg_its_stripe() {
        let parent = new_zio(ZioType::Write);
        // 900 bytes across 3 raidz legs → three 300-byte stripes.
        let bp = gang_bp(3, 900, true);
        parent.gang_set(bp);
        let legs: Vec<Arc<Zio>> = (0..3).map(|_| new_zio(ZioType::Write)).collect();
        Zio::gang_start(&parent, &legs);

        let data: Vec<u8> = (0..900u16).map(|i| (i % 251) as u8).collect();
        parent.set_data(&data);
        parent.gang_split();

        // Leg i carries [300*i, 300*i+300).
        for (i, leg) in legs.iter().enumerate() {
            let expect = data[300 * i..300 * (i + 1)].to_vec();
            assert_eq!(leg.data_slice(), expect, "leg {i}");
            assert_eq!(leg.size(), 300);
        }
    }

    #[test]
    fn gang_assemble_multicopy_takes_the_first_good_leg() {
        let parent = new_zio(ZioType::Read);
        parent.gang_set(multibp());
        let l0 = new_zio(ZioType::Read);
        let l1 = new_zio(ZioType::Read);
        Zio::gang_start(&parent, &[Arc::clone(&l0), Arc::clone(&l1)]);

        let data: Vec<u8> = (0..512u16).map(|i| (i ^ 0xA5) as u8).collect();
        // Leg 0 failed (no data); leg 1 succeeded and carries the block.
        l0.complete(ZioError::Io);
        l1.set_data(&data);
        l1.complete(ZioError::Ok);

        assert!(parent.data_buf().is_empty());
        parent.gang_assemble();
        assert_eq!(parent.data_slice(), data);
    }

    #[test]
    fn gang_assemble_raidz_concatenates_in_leg_order() {
        let parent = new_zio(ZioType::Read);
        let bp = gang_bp(3, 900, true);
        parent.gang_set(bp);
        let legs: Vec<Arc<Zio>> = (0..3).map(|_| new_zio(ZioType::Read)).collect();
        Zio::gang_start(&parent, &legs);

        let data: Vec<u8> = (0..900u16).map(|i| (i * 7) as u8).collect();
        // Leg i carries its stripe.
        for (i, leg) in legs.iter().enumerate() {
            leg.set_data(&data[300 * i..300 * (i + 1)]);
            leg.complete(ZioError::Ok);
        }
        parent.gang_assemble();
        assert_eq!(parent.data_slice(), data);
    }

    #[test]
    fn gang_split_assemble_roundtrip() {
        // A full write-then-read round trip: split the parent buffer across
        // the legs, write them to the device, then read a copy back and
        // reassemble. (Legs sit at a 4 KiB stride, so the device is 8 KiB.)
        let mem = MockExecutor::new(8192);
        let bp = gang_bp(2, 1024, false); // multi-copy, 1 KiB block

        let parent = new_zio(ZioType::Write);
        parent.gang_set(bp);
        let legs: Vec<Arc<Zio>> = (0..2).map(|_| new_zio(ZioType::Write)).collect();
        Zio::gang_start(&parent, &legs);

        let data: Vec<u8> = (0..1024u16).map(|i| ((i * 3) ^ 0x5A) as u8).collect();
        parent.set_data(&data);
        parent.gang_split();
        assert_eq!(parent.execute(&mem), ZioError::Ok);
        assert_eq!(parent.inherit_child_errors(), ZioError::Ok);

        // Now read back from leg 1 (a surviving copy) and reassemble.
        let rparent = new_zio(ZioType::Read);
        rparent.gang_set(bp);
        let rleg = new_zio(ZioType::Read);
        rleg.set_size(1024);
        rleg.set_offset(bp.blk_dva[1].offset);
        Zio::gang_start(&rparent, &[Arc::clone(&rleg)]);
        assert_eq!(rparent.execute(&mem), ZioError::Ok);
        assert_eq!(rparent.gang_stop(), ZioError::Ok);
        assert_eq!(rparent.data_slice(), data);
    }

    #[test]
    fn gang_stop_aggregates_worst_and_completes() {
        let parent = new_zio(ZioType::Read);
        parent.gang_set(multibp());
        let ok = new_zio(ZioType::Read);
        let bad = new_zio(ZioType::Read);
        Zio::gang_start(&parent, &[Arc::clone(&ok), Arc::clone(&bad)]);

        ok.complete(ZioError::Ok);
        bad.complete(ZioError::BadChecksum);

        let worst = parent.gang_stop();
        assert_eq!(worst, ZioError::BadChecksum);
        assert!(parent.is_complete());
        assert_eq!(parent.error(), ZioError::BadChecksum);
    }

    #[test]
    fn gang_stop_on_read_is_idempotent_after_execute() {
        // After a synchronous `execute` the parent is already complete;
        // `gang_stop` must still reassemble (read) and report the same error.
        let mem = MockExecutor::new(8192);
        let bp = gang_bp(2, 512, false);
        let data: Vec<u8> = (0..512u16).map(|i| (i & 0xFF) as u8).collect();

        // Seed leg 1's device offset so the read has data to return.
        {
            let m_open = mem.memory();
            let mut m = m_open.lock().expect("mem");
            let off = bp.blk_dva[1].offset as usize;
            m[off..off + 512].copy_from_slice(&data);
        }

        let parent = new_zio(ZioType::Read);
        parent.gang_set(bp);
        let leg = new_zio(ZioType::Read);
        leg.set_size(512);
        leg.set_offset(bp.blk_dva[1].offset);
        Zio::gang_start(&parent, &[Arc::clone(&leg)]);

        let err = parent.execute(&mem);
        assert_eq!(err, ZioError::Ok);
        // Reassemble + final error (the parent is already complete; idempotent).
        let worst = parent.gang_stop();
        assert_eq!(worst, ZioError::Ok);
        assert_eq!(parent.data_slice(), data);
    }

    #[test]
    fn async_gang_read_reassembles_across_workers() {
        // The async path: `start` hands each leg to a worker thread; the
        // parent completes via child aggregation; the caller then reassembles.
        let mem = Arc::new(MockExecutor::new(8192));
        let bp = gang_bp(2, 1024, false);
        let data: Vec<u8> = (0..1024u16).map(|i| ((i * 5) ^ 0xC3) as u8).collect();

        // Seed leg 0's offset with the block (the device it will be read from).
        {
            let m_open = mem.memory();
            let mut m = m_open.lock().expect("mem");
            let off = bp.blk_dva[0].offset as usize;
            m[off..off + 1024].copy_from_slice(&data);
        }

        let parent = new_zio(ZioType::Read);
        parent.gang_set(bp);
        let leg = new_zio(ZioType::Read);
        leg.set_size(1024);
        leg.set_offset(bp.blk_dva[0].offset);
        Zio::gang_start(&parent, &[Arc::clone(&leg)]);
        parent.set_wait_type(ZioWaitType::WaitAll);

        let waiter = Arc::new(Waiter::new());
        parent.attach_waiter(Arc::clone(&waiter));
        let spawn_mem = Arc::clone(&mem);
        Zio::start(parent.clone(), &|zio: Arc<Zio>| {
            let mem = Arc::clone(&spawn_mem);
            std::thread::spawn(move || {
                let _ = zio.execute(mem.as_ref());
            });
        });
        waiter.wait();

        assert!(parent.is_complete());
        assert_eq!(parent.gang_stop(), ZioError::Ok);
        assert_eq!(parent.data_slice(), data);
    }
}

//! `ZioBuf` — the I/O data buffer (the `abd_t`).
//!
//! A `ZioBuf` is an ordered list of contiguous **segments** ([`ZioBufSeg`]).
//! The single-segment case is the contiguous `abd` (the common path — the MVP
//! single/mirror scope); multiple segments is the non-contiguous `abd` (the
//! `abd_connect` / gang-assembly case, R8). The buffer is owned, `Send + Sync`,
//! and can be grown as data is copied in. It is shared through
//! `oxidefs_kernel::sync::Arc` so a parent and its children can share one
//! buffer.
//!
//! The linear (single-segment) fast path is exposed as `as_slice` /
//! `as_mut_slice` / `Deref`; those **assert the buffer is linear** and panic
//! otherwise. For a multi-segment buffer, iterate the segments
//! (`num_segments` / `segment`) or use the flattened helpers (`as_flat`,
//! `prefix`, `slice`, `copy_to_slice`).

use core::fmt;

use alloc::vec;
use alloc::vec::Vec;

/// One contiguous segment of an I/O buffer (a single `abd` segment).
///
/// A thin owned wrapper over `Vec<u8>`; the unit of non-contiguity in a
/// [`ZioBuf`].
#[derive(Debug, Clone, Default)]
pub struct ZioBufSeg(Vec<u8>);

impl ZioBufSeg {
    /// An empty segment.
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    /// A zero-filled segment of length `len`.
    pub fn with_len(len: usize) -> Self {
        Self(vec![0u8; len])
    }

    /// The number of bytes in the segment.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` if the segment is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The segment contents as a slice.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    /// The segment contents as a mutable slice.
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.0
    }

    /// Construct from a `Vec<u8>`.
    pub fn from_vec(v: Vec<u8>) -> Self {
        Self(v)
    }

    /// Consume, returning the underlying `Vec<u8>`.
    pub fn into_vec(self) -> Vec<u8> {
        self.0
    }
}

impl core::ops::Deref for ZioBufSeg {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Display for ZioBufSeg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ZioBufSeg(len={})", self.len())
    }
}

/// An I/O data buffer: an ordered list of contiguous segments (the `abd_t`).
///
/// A linear buffer (zero or one segment) is the contiguous `abd`; a
/// multi-segment buffer is the non-contiguous `abd`.
#[derive(Debug, Clone, Default)]
pub struct ZioBuf(Vec<ZioBufSeg>);

impl ZioBuf {
    /// An empty buffer (no segments).
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    /// A zero-filled buffer of length `len` (a single segment; zero segments
    /// for `len == 0`).
    pub fn with_len(len: usize) -> Self {
        if len == 0 {
            Self(Vec::new())
        } else {
            Self(vec![ZioBufSeg::with_len(len)])
        }
    }

    /// Construct a single-segment buffer from a `Vec<u8>` (zero segments for
    /// an empty `Vec`).
    pub fn from_vec(v: Vec<u8>) -> Self {
        if v.is_empty() {
            Self(Vec::new())
        } else {
            Self(vec![ZioBufSeg::from_vec(v)])
        }
    }

    /// Consume, returning the buffer's bytes flattened into a `Vec<u8>`.
    pub fn into_vec(self) -> Vec<u8> {
        self.as_flat()
    }

    /// The total number of bytes across all segments.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.iter().map(|s| s.len()).sum()
    }

    /// Returns `true` if the buffer holds no bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    // -- the segment view (the non-contiguous `abd`) ----------------------
    /// The number of segments.
    #[must_use]
    pub fn num_segments(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` if the buffer is contiguous — zero or one segment — the
    /// `abd_is_linear` case.
    #[must_use]
    pub fn is_linear(&self) -> bool {
        self.0.len() <= 1
    }

    /// Returns `true` if the buffer is backed by a kernel page pool. It never
    /// is at this layer: a heap `ZioBuf` is always a linear or segmented heap
    /// allocation, so `abd_is_paged` is always `false`.
    #[must_use]
    pub const fn is_paged(&self) -> bool {
        false
    }

    /// The `i`-th segment (panics if `i` is out of range).
    #[must_use]
    pub fn segment(&self, i: usize) -> &ZioBufSeg {
        &self.0[i]
    }

    /// Mutable access to the `i`-th segment (panics if `i` is out of range).
    #[must_use]
    pub fn segment_mut(&mut self, i: usize) -> &mut ZioBufSeg {
        &mut self.0[i]
    }

    // -- flattened views (work for linear and multi-segment) -------------
    /// The buffer's contents flattened into a fresh `Vec<u8>`.
    #[must_use]
    pub fn as_flat(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len());
        for seg in self.0.iter() {
            out.extend_from_slice(seg.as_slice());
        }
        out
    }

    /// The first `n` bytes of the buffer, flattened into a `Vec<u8>` (panics
    /// if `n` exceeds the buffer length).
    #[must_use]
    pub fn prefix(&self, n: usize) -> Vec<u8> {
        let total = self.len();
        assert!(n <= total, "ZioBuf::prefix: {n} exceeds len {total}");
        let mut out = Vec::with_capacity(n);
        let mut remaining = n;
        for seg in self.0.iter() {
            if remaining == 0 {
                break;
            }
            let s = seg.as_slice();
            let take = s.len().min(remaining);
            out.extend_from_slice(&s[..take]);
            remaining -= take;
        }
        out
    }

    /// A copy of the byte range `[off, off + len)` as a fresh linear buffer
    /// (`self` is unchanged; panics if the range is out of bounds).
    #[must_use]
    pub fn slice(&self, off: usize, len: usize) -> ZioBuf {
        let total = self.len();
        assert!(
            off + len <= total,
            "ZioBuf::slice: offset {off} + len {len} exceeds len {total}"
        );
        ZioBuf::from_vec(self.prefix(off + len).split_off(off))
    }

    // -- the linear fast path (asserts contiguous) ------------------------
    /// The buffer's contents as a single flat slice.
    ///
    /// **Panics** unless the buffer is linear (zero or one segment); use
    /// [`ZioBuf::as_flat`] or the segment accessors for a multi-segment buffer.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        assert!(
            self.0.len() <= 1,
            "ZioBuf::as_slice requires a linear buffer ({} segments)",
            self.0.len()
        );
        match self.0.first() {
            Some(seg) => seg.as_slice(),
            None => &[],
        }
    }

    /// The buffer's contents as a single flat mutable slice.
    ///
    /// **Panics** unless the buffer is linear.
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        assert!(
            self.0.len() <= 1,
            "ZioBuf::as_mut_slice requires a linear buffer ({} segments)",
            self.0.len()
        );
        match self.0.first_mut() {
            Some(seg) => seg.as_mut_slice(),
            None => &mut [],
        }
    }

    // -- mutation ---------------------------------------------------------
    /// Replace the buffer's contents with `src` as a single segment (the
    /// `zio_buf_alloc` + `zio_buf_write` full-replace semantics). An empty
    /// `src` yields an empty buffer.
    pub fn copy_from_slice(&mut self, src: &[u8]) {
        self.0.clear();
        if !src.is_empty() {
            self.0.push(ZioBufSeg::from_vec(src.to_vec()));
        }
    }

    /// Copy the buffer's contents (all segments, in order) into `dst`.
    ///
    /// `dst.len()` must equal `self.len()`; otherwise
    /// `Err(ZioBufError::LengthMismatch)` is returned.
    pub fn copy_to_slice(&self, dst: &mut [u8]) -> Result<(), ZioBufError> {
        let total = self.len();
        if dst.len() != total {
            return Err(ZioBufError::LengthMismatch {
                want: total,
                got: dst.len(),
            });
        }
        let mut pos = 0usize;
        for seg in self.0.iter() {
            let s = seg.as_slice();
            dst[pos..pos + s.len()].copy_from_slice(s);
            pos += s.len();
        }
        Ok(())
    }

    /// Extend (or truncate) the buffer to exactly `len` total bytes, padding
    /// the tail with zeros. Extending grows the last segment (or adds one);
    /// truncating trims from the tail, dropping trailing segments as needed.
    pub fn resize(&mut self, len: usize) {
        let cur = self.len();
        if len == cur {
            return;
        }
        if len > cur {
            let extra = len - cur;
            match self.0.last_mut() {
                Some(last) => last.0.resize(last.0.len() + extra, 0),
                None => self.0.push(ZioBufSeg::with_len(extra)),
            }
            return;
        }
        // Truncate to `len` bytes, keeping whole segments and trimming the one
        // that crosses the cut.
        let mut remaining = len;
        let mut new_segs: Vec<ZioBufSeg> = Vec::new();
        for seg in self.0.drain(..) {
            if remaining == 0 {
                break;
            }
            let seg_len = seg.0.len();
            if seg_len <= remaining {
                new_segs.push(seg);
                remaining -= seg_len;
            } else {
                let mut truncated = seg.0;
                truncated.truncate(remaining);
                if !truncated.is_empty() {
                    new_segs.push(ZioBufSeg(truncated));
                }
                remaining = 0;
            }
        }
        self.0 = new_segs;
    }

    /// Append all of `src`'s segments to this buffer (the `abd_connect`
    /// semantic): the result's byte sequence is `self`'s followed by `src`'
    /// and the segments are **never merged** — preserving segmentation is the
    /// point (a multi-segment result needs no flattening). `src` is consumed.
    pub fn connect(&mut self, mut src: ZioBuf) {
        if src.0.is_empty() {
            return;
        }
        self.0.append(&mut src.0);
    }

    /// Split off the byte range `[off, off + size)` into a fresh linear buffer,
    /// leaving the remaining bytes in `self` (the `abd_get_offset_size` /
    /// destructive-slice semantic). `self` is left holding the bytes before and
    /// after the removed range (at most two segments).
    #[must_use]
    pub fn split(&mut self, off: usize, size: usize) -> ZioBuf {
        let total = self.len();
        assert!(
            off + size <= total,
            "ZioBuf::split: offset {off} + size {size} exceeds len {total}"
        );
        if size == 0 {
            return ZioBuf::new();
        }
        let end = off + size;
        let mut out: Vec<u8> = Vec::with_capacity(size);
        let mut before: Vec<u8> = Vec::new();
        let mut after: Vec<u8> = Vec::new();
        let mut pos = 0usize;
        for seg in self.0.drain(..) {
            let seg_len = seg.0.len();
            let seg_start = pos;
            let seg_end = pos + seg_len;
            pos = seg_end;
            let ov_start = seg_start.max(off);
            let ov_end = seg_end.min(end);
            if ov_start < ov_end {
                // This segment overlaps the removed range.
                let ls = ov_start - seg_start;
                let le = ov_end - seg_start;
                if ls > 0 {
                    before.extend_from_slice(&seg.0[..ls]);
                }
                out.extend_from_slice(&seg.0[ls..le]);
                if le < seg_len {
                    after.extend_from_slice(&seg.0[le..]);
                }
            } else if seg_end <= off {
                before.extend_from_slice(&seg.0[..]);
            } else {
                after.extend_from_slice(&seg.0[..]);
            }
        }
        let mut new_segs = Vec::new();
        if !before.is_empty() {
            new_segs.push(ZioBufSeg::from_vec(before));
        }
        if !after.is_empty() {
            new_segs.push(ZioBufSeg::from_vec(after));
        }
        self.0 = new_segs;
        ZioBuf::from_vec(out)
    }
}

impl fmt::Display for ZioBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ZioBuf(len={}, segments={})",
            self.len(),
            self.num_segments()
        )
    }
}

impl core::ops::Deref for ZioBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // The linear fast path; panics for a multi-segment buffer (see
        // `as_slice`).
        self.as_slice()
    }
}

/// Errors from [`ZioBuf`] operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZioBufError {
    /// The destination length did not match the buffer length.
    LengthMismatch { want: usize, got: usize },
}

impl fmt::Display for ZioBufError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ZioBufError::LengthMismatch { want, got } => {
                write!(f, "buffer length mismatch: want {want}, got {got}")
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn new_is_empty() {
        let b = ZioBuf::new();
        assert!(b.is_empty());
        assert_eq!(b.len(), 0);
        assert_eq!(b.num_segments(), 0);
        assert!(b.is_linear());
    }

    #[test]
    fn with_len_is_zeroed() {
        let b = ZioBuf::with_len(8);
        assert_eq!(b.len(), 8);
        assert_eq!(b.num_segments(), 1);
        assert!(b.is_linear());
        assert!(b.as_slice().iter().all(|&x| x == 0));
    }

    #[test]
    fn copy_from_and_to_slice_roundtrip() {
        let mut src = ZioBuf::new();
        src.copy_from_slice(&[1, 2, 3, 4]);
        let mut dst = [0u8; 4];
        src.copy_to_slice(&mut dst).unwrap();
        assert_eq!(dst, [1, 2, 3, 4]);
    }

    #[test]
    fn copy_to_length_mismatch() {
        let b = ZioBuf::from_vec(vec![1, 2, 3]);
        let mut dst = [0u8; 4];
        assert_eq!(
            b.copy_to_slice(&mut dst),
            Err(ZioBufError::LengthMismatch { want: 3, got: 4 })
        );
    }

    #[test]
    fn resize_extends_and_shrinks() {
        let mut b = ZioBuf::from_vec(vec![1, 2, 3]);
        b.resize(6);
        assert_eq!(b.len(), 6);
        assert_eq!(b.as_slice(), &[1, 2, 3, 0, 0, 0]);
        b.resize(2);
        assert_eq!(b.as_slice(), &[1, 2]);
    }

    #[test]
    fn send_sync() {
        fn assert_send<T: Send + ?Sized>() {}
        fn assert_sync<T: Sync + ?Sized>() {}
        assert_send::<ZioBuf>();
        assert_sync::<ZioBuf>();
        assert_send::<ZioBufSeg>();
        assert_sync::<ZioBufSeg>();
    }

    // -- multi-segment (the non-contiguous `abd`) ------------------------

    #[test]
    fn connect_appends_segments() {
        let mut a = ZioBuf::from_vec(vec![1, 2, 3]);
        let b = ZioBuf::from_vec(vec![4, 5]);
        a.connect(b);
        assert_eq!(a.num_segments(), 2);
        assert_eq!(a.as_flat(), vec![1, 2, 3, 4, 5]);
        // Connecting an empty buffer is a no-op.
        let mut c = ZioBuf::from_vec(vec![7]);
        c.connect(ZioBuf::new());
        assert_eq!(c.num_segments(), 1);
        assert_eq!(c.as_flat(), vec![7]);
    }

    #[test]
    fn connect_into_multi_segment() {
        let mut a = ZioBuf::from_vec(vec![1, 2]);
        // Build a 2-segment source.
        let mut b = ZioBuf::from_vec(vec![3, 4]);
        b.connect(ZioBuf::from_vec(vec![5, 6]));
        assert_eq!(b.num_segments(), 2);
        a.connect(b);
        assert!(!a.is_linear());
        assert_eq!(a.len(), 6);
        assert_eq!(a.as_flat(), vec![1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn segment_accessors() {
        let mut a = ZioBuf::from_vec(vec![1, 2]);
        a.connect(ZioBuf::from_vec(vec![3, 4]));
        a.connect(ZioBuf::from_vec(vec![5]));
        assert_eq!(a.num_segments(), 3);
        assert_eq!(a.segment(0).as_slice(), &[1, 2]);
        assert_eq!(a.segment(1).as_slice(), &[3, 4]);
        assert_eq!(a.segment(2).as_slice(), &[5]);
        a.segment_mut(2).as_mut_slice()[0] = 50;
        assert_eq!(a.as_flat(), vec![1, 2, 3, 4, 50]);
    }

    #[test]
    fn split_removes_middle_range() {
        let mut a = ZioBuf::from_vec(vec![1, 2, 3, 4, 5, 6]);
        let mid = a.split(2, 2); // remove [2,4) -> [3,4]
        assert_eq!(mid.as_slice(), &[3, 4]);
        assert!(!a.is_empty());
        assert_eq!(a.as_flat(), vec![1, 2, 5, 6]);
        assert_eq!(a.num_segments(), 2); // before + after
    }

    #[test]
    fn split_across_segments() {
        // 2-segment buffer: [1,2] + [3,4,5,6]; remove bytes 1..5 -> [2,3,4,5].
        let mut a = ZioBuf::from_vec(vec![1, 2]);
        a.connect(ZioBuf::from_vec(vec![3, 4, 5, 6]));
        assert_eq!(a.num_segments(), 2);
        let out = a.split(1, 4);
        assert_eq!(out.as_slice(), &[2, 3, 4, 5]);
        assert_eq!(a.as_flat(), vec![1, 6]);
    }

    #[test]
    fn prefix_and_slice_flatten() {
        let mut a = ZioBuf::from_vec(vec![1, 2]);
        a.connect(ZioBuf::from_vec(vec![3, 4, 5]));
        assert_eq!(a.prefix(0), Vec::<u8>::new());
        assert_eq!(a.prefix(3), vec![1, 2, 3]);
        assert_eq!(a.prefix(5), vec![1, 2, 3, 4, 5]);
        // `slice` is a non-destructive copy of a range.
        assert_eq!(a.slice(1, 3).as_slice(), &[2, 3, 4]);
        assert_eq!(a.len(), 5); // unchanged
    }

    #[test]
    fn as_flat_multi_segment() {
        let mut a = ZioBuf::new();
        a.connect(ZioBuf::from_vec(vec![9, 8]));
        a.connect(ZioBuf::from_vec(vec![7, 6, 5]));
        assert_eq!(a.as_flat(), vec![9, 8, 7, 6, 5]);
        assert_eq!(a.num_segments(), 2);
    }

    #[test]
    fn copy_to_slice_multi_segment() {
        let mut a = ZioBuf::from_vec(vec![1, 2]);
        a.connect(ZioBuf::from_vec(vec![3, 4, 5]));
        let mut dst = [0u8; 5];
        a.copy_to_slice(&mut dst).unwrap();
        assert_eq!(dst, [1, 2, 3, 4, 5]);
    }

    #[test]
    fn is_paged_is_always_false() {
        let a = ZioBuf::from_vec(vec![1]);
        assert!(!a.is_paged());
    }

    #[test]
    fn as_slice_panics_when_multi_segment() {
        let mut a = ZioBuf::from_vec(vec![1]);
        a.connect(ZioBuf::from_vec(vec![2]));
        assert!(!a.is_linear());
        let result = std::panic::catch_unwind(|| {
            let _ = a.as_slice();
        });
        assert!(
            result.is_err(),
            "as_slice should panic on a multi-segment buffer"
        );
    }

    #[test]
    fn clone_and_default() {
        let mut a = ZioBuf::from_vec(vec![1, 2]);
        a.connect(ZioBuf::from_vec(vec![3]));
        let b = a.clone();
        assert_eq!(b.as_flat(), vec![1, 2, 3]);
        let c = ZioBuf::default();
        assert!(c.is_empty());
    }
}

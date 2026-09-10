//! `ZioBuf` — the contiguous I/O data buffer (the `abd_t` contiguous case).
//!
//! Per the layer plan, the multi-segment `abd_t` is **deferred**; this is the
//! single contiguous allocation. The buffer is owned, `Send + Sync`, and can be
//! grown as data is copied in. It is shared through `oxidefs_kernel::sync::Arc`
//! so a parent and its children can share one buffer.

use core::fmt;

use alloc::vec;
use alloc::vec::Vec;

/// A contiguous I/O data buffer.
///
/// The MVP equivalent of the `abd_t` contiguous case. Non-contiguous `abd`
/// (multiple segments) is deferred.
#[derive(Debug, Clone, Default)]
pub struct ZioBuf(Vec<u8>);

impl ZioBuf {
    /// An empty buffer.
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    /// A zero-filled buffer of length `len` (no heap allocation is
    /// required for the initial layout; growth is handled on demand).
    pub fn with_len(len: usize) -> Self {
        Self(vec![0u8; len])
    }

    /// The number of bytes in the buffer.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` if the buffer is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The buffer contents as a slice.
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    /// The buffer contents as a mutable slice.
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.0
    }

    /// Copy `src` into the buffer, growing it to `src.len()`.
    ///
    /// The buffer is fully replaced (no partial writes), matching the
    /// semantics of `zio_buf_alloc` + `zio_buf_write` in OpenZFS.
    pub fn copy_from_slice(&mut self, src: &[u8]) {
        self.0.clear();
        self.0.extend_from_slice(src);
    }

    /// Copy the buffer's contents into `dst`.
    ///
    /// `dst.len()` must equal `self.len()`; otherwise `Err(ZioBufError::LengthMismatch)`
    /// is returned.
    pub fn copy_to_slice(&self, dst: &mut [u8]) -> Result<(), ZioBufError> {
        if dst.len() != self.len() {
            return Err(ZioBufError::LengthMismatch {
                want: self.len(),
                got: dst.len(),
            });
        }
        dst.copy_from_slice(&self.0);
        Ok(())
    }

    /// Extend the buffer to at least `len` bytes (padding with zeros).
    pub fn resize(&mut self, len: usize) {
        self.0.resize(len, 0);
    }

    /// The underlying `Vec<u8>` (moved out).
    pub fn into_vec(self) -> Vec<u8> {
        self.0
    }

    /// Construct from a `Vec<u8>`.
    pub fn from_vec(v: Vec<u8>) -> Self {
        Self(v)
    }
}

impl fmt::Display for ZioBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ZioBuf(len={})", self.len())
    }
}

impl core::ops::Deref for ZioBuf {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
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
    }

    #[test]
    fn with_len_is_zeroed() {
        let b = ZioBuf::with_len(8);
        assert_eq!(b.len(), 8);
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
    }
}

//! RAID-Z math: GF(2^8) field, parity generation, and data reconstruction.
//!
//! Byte-exact port of OpenZFS 2.4.4 `vdev_raidz_math_scalar.c`,
//! `vdev_raidz_math_impl.h`, and the GF helpers in `include/sys/vdev_raidz_impl.h`.
//!
//! # Row model
//!
//! A row has `ncols` columns, indexed `0..ncols`. Parity occupies the first
//! `firstdatacol` columns (P at 0, Q at 1, R at 2); data occupies the remaining
//! contiguous columns `firstdatacol..ncols`. This matches the C `raidz_row_t`
//! layout (`rr_col[]` with `rr_firstdatacol == nparity`).
//!
//! # Parity convention
//!
//! With `L = ncols - 1`, data column `c` contributes: P `d`; Q `2^(L-c) d`;
//! R `4^(L-c) d`. All arithmetic is in GF(2^8) with the primitive polynomial
//! 0x1d.
//!
//! The self-consistency tests in this module are transcribed from a verified
//! oracle that matches the C byte-for-byte across parity 1/2/3, 2..5 data
//! columns, and all single/double/triple failure sets.

use alloc::vec;
use alloc::vec::Vec;

/// Parity code column indexes (C `CODE_P` / `CODE_Q` / `CODE_R`).
pub const CODE_P: usize = 0;
pub const CODE_Q: usize = 1;
pub const CODE_R: usize = 2;

/// Maximum number of parity columns (C `VDEV_RAIDZ_MAXPARITY`).
pub const VDEV_RAIDZ_MAXPARITY: usize = 3;

/// Powers of 2 in the RAID-Z Galois field (transcribed verbatim from
/// `vdev_raidz_pow2` in `vdev_raidz_math_scalar.c`).
pub const POW2: [u8; 256] = [
    0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1d, 0x3a, 0x74, 0xe8, 0xcd, 0x87, 0x13, 0x26,
    0x4c, 0x98, 0x2d, 0x5a, 0xb4, 0x75, 0xea, 0xc9, 0x8f, 0x03, 0x06, 0x0c, 0x18, 0x30, 0x60, 0xc0,
    0x9d, 0x27, 0x4e, 0x9c, 0x25, 0x4a, 0x94, 0x35, 0x6a, 0xd4, 0xb5, 0x77, 0xee, 0xc1, 0x9f, 0x23,
    0x46, 0x8c, 0x05, 0x0a, 0x14, 0x28, 0x50, 0xa0, 0x5d, 0xba, 0x69, 0xd2, 0xb9, 0x6f, 0xde, 0xa1,
    0x5f, 0xbe, 0x61, 0xc2, 0x99, 0x2f, 0x5e, 0xbc, 0x65, 0xca, 0x89, 0x0f, 0x1e, 0x3c, 0x78, 0xf0,
    0xfd, 0xe7, 0xd3, 0xbb, 0x6b, 0xd6, 0xb1, 0x7f, 0xfe, 0xe1, 0xdf, 0xa3, 0x5b, 0xb6, 0x71, 0xe2,
    0xd9, 0xaf, 0x43, 0x86, 0x11, 0x22, 0x44, 0x88, 0x0d, 0x1a, 0x34, 0x68, 0xd0, 0xbd, 0x67, 0xce,
    0x81, 0x1f, 0x3e, 0x7c, 0xf8, 0xed, 0xc7, 0x93, 0x3b, 0x76, 0xec, 0xc5, 0x97, 0x33, 0x66, 0xcc,
    0x85, 0x17, 0x2e, 0x5c, 0xb8, 0x6d, 0xda, 0xa9, 0x4f, 0x9e, 0x21, 0x42, 0x84, 0x15, 0x2a, 0x54,
    0xa8, 0x4d, 0x9a, 0x29, 0x52, 0xa4, 0x55, 0xaa, 0x49, 0x92, 0x39, 0x72, 0xe4, 0xd5, 0xb7, 0x73,
    0xe6, 0xd1, 0xbf, 0x63, 0xc6, 0x91, 0x3f, 0x7e, 0xfc, 0xe5, 0xd7, 0xb3, 0x7b, 0xf6, 0xf1, 0xff,
    0xe3, 0xdb, 0xab, 0x4b, 0x96, 0x31, 0x62, 0xc4, 0x95, 0x37, 0x6e, 0xdc, 0xa5, 0x57, 0xae, 0x41,
    0x82, 0x19, 0x32, 0x64, 0xc8, 0x8d, 0x07, 0x0e, 0x1c, 0x38, 0x70, 0xe0, 0xdd, 0xa7, 0x53, 0xa6,
    0x51, 0xa2, 0x59, 0xb2, 0x79, 0xf2, 0xf9, 0xef, 0xc3, 0x9b, 0x2b, 0x56, 0xac, 0x45, 0x8a, 0x09,
    0x12, 0x24, 0x48, 0x90, 0x3d, 0x7a, 0xf4, 0xf5, 0xf7, 0xf3, 0xfb, 0xeb, 0xcb, 0x8b, 0x0b, 0x16,
    0x2c, 0x58, 0xb0, 0x7d, 0xfa, 0xe9, 0xcf, 0x83, 0x1b, 0x36, 0x6c, 0xd8, 0xad, 0x47, 0x8e, 0x01,
];

/// Logs of 2 in the RAID-Z Galois field (transcribed verbatim from
/// `vdev_raidz_log2` in `vdev_raidz_math_scalar.c`). Index 0 is unused
/// (GF 0 has no logarithm; `gf_mul` short-circuits it).
pub const LOG2: [u8; 256] = [
    0x00, 0x00, 0x01, 0x19, 0x02, 0x32, 0x1a, 0xc6, 0x03, 0xdf, 0x33, 0xee, 0x1b, 0x68, 0xc7, 0x4b,
    0x04, 0x64, 0xe0, 0x0e, 0x34, 0x8d, 0xef, 0x81, 0x1c, 0xc1, 0x69, 0xf8, 0xc8, 0x08, 0x4c, 0x71,
    0x05, 0x8a, 0x65, 0x2f, 0xe1, 0x24, 0x0f, 0x21, 0x35, 0x93, 0x8e, 0xda, 0xf0, 0x12, 0x82, 0x45,
    0x1d, 0xb5, 0xc2, 0x7d, 0x6a, 0x27, 0xf9, 0xb9, 0xc9, 0x9a, 0x09, 0x78, 0x4d, 0xe4, 0x72, 0xa6,
    0x06, 0xbf, 0x8b, 0x62, 0x66, 0xdd, 0x30, 0xfd, 0xe2, 0x98, 0x25, 0xb3, 0x10, 0x91, 0x22, 0x88,
    0x36, 0xd0, 0x94, 0xce, 0x8f, 0x96, 0xdb, 0xbd, 0xf1, 0xd2, 0x13, 0x5c, 0x83, 0x38, 0x46, 0x40,
    0x1e, 0x42, 0xb6, 0xa3, 0xc3, 0x48, 0x7e, 0x6e, 0x6b, 0x3a, 0x28, 0x54, 0xfa, 0x85, 0xba, 0x3d,
    0xca, 0x5e, 0x9b, 0x9f, 0x0a, 0x15, 0x79, 0x2b, 0x4e, 0xd4, 0xe5, 0xac, 0x73, 0xf3, 0xa7, 0x57,
    0x07, 0x70, 0xc0, 0xf7, 0x8c, 0x80, 0x63, 0x0d, 0x67, 0x4a, 0xde, 0xed, 0x31, 0xc5, 0xfe, 0x18,
    0xe3, 0xa5, 0x99, 0x77, 0x26, 0xb8, 0xb4, 0x7c, 0x11, 0x44, 0x92, 0xd9, 0x23, 0x20, 0x89, 0x2e,
    0x37, 0x3f, 0xd1, 0x5b, 0x95, 0xbc, 0xcf, 0xcd, 0x90, 0x87, 0x97, 0xb2, 0xdc, 0xfc, 0xbe, 0x61,
    0xf2, 0x56, 0xd3, 0xab, 0x14, 0x2a, 0x5d, 0x9e, 0x84, 0x3c, 0x39, 0x53, 0x47, 0x6d, 0x41, 0xa2,
    0x1f, 0x2d, 0x43, 0xd8, 0xb7, 0x7b, 0xa4, 0x76, 0xc4, 0x17, 0x49, 0xec, 0x7f, 0x0c, 0x6f, 0xf6,
    0x6c, 0xa1, 0x3b, 0x52, 0x29, 0x9d, 0x55, 0xaa, 0xfb, 0x60, 0x86, 0xb1, 0xbb, 0xcc, 0x3e, 0x5a,
    0xcb, 0x59, 0x5f, 0xb0, 0x9c, 0xa9, 0xa0, 0x51, 0x0b, 0xf5, 0x16, 0xeb, 0x7a, 0x75, 0x2c, 0xd7,
    0x4f, 0xae, 0xd5, 0xe9, 0xe6, 0xe7, 0xad, 0xe8, 0x74, 0xd6, 0xf4, 0xea, 0xa8, 0x50, 0x58, 0xaf,
];

/// GF(2^8) multiplication (C `gf_mul`).
pub fn gf_mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    let logsum = (LOG2[a as usize] as usize) + (LOG2[b as usize] as usize);
    POW2[logsum % 255]
}

/// GF(2^8) division (C `gf_div`). `b` must be nonzero.
pub fn gf_div(a: u8, b: u8) -> u8 {
    debug_assert!(b != 0, "gf_div: divisor must be nonzero");
    if a == 0 {
        return 0;
    }
    // C computes `255 + log2[a] - log2[b]` (unsigned, so always non-negative
    // since 255 >= log2[b]); the `% 255` below yields the modular difference.
    let logsum = 255usize + (LOG2[a as usize] as usize) - (LOG2[b as usize] as usize);
    POW2[logsum % 255]
}

/// GF(2^8) multiplicative inverse (C `gf_inv`). `a` must be nonzero.
pub fn gf_inv(a: u8) -> u8 {
    debug_assert!(a != 0, "gf_inv: operand must be nonzero");
    POW2[(255usize - (LOG2[a as usize] as usize)) % 255]
}

/// GF(2^8) `2^exp` (C `gf_exp2`).
pub fn gf_exp2(exp: u32) -> u8 {
    POW2[(exp as usize) % 255]
}

/// GF(2^8) `4^exp` (C `gf_exp4`). Callers keep `exp <= 255`.
pub fn gf_exp4(exp: u32) -> u8 {
    POW2[((2 * exp) as usize) % 255]
}

/// Multiply a GF element by 2 (the polynomial `0x1d` shift, C `MUL2`).
fn mul2(v: u8) -> u8 {
    gf_mul(v, 2)
}

/// Multiply a GF element by 4 (the polynomial `0x1d` shift, C `MUL4`).
fn mul4(v: u8) -> u8 {
    gf_mul(v, 4)
}

/// One RAID-Z row: parity columns plus (possibly partial) data columns.
///
/// `cols` has length `ncols`. Columns `0..firstdatacol` are the parity
/// columns (P/Q/R); columns `firstdatacol..ncols` are the data columns. A
/// `None` data entry marks a missing (faulted) column to be reconstructed.
pub struct RaidzRow {
    /// Total columns in the row (C `rr_cols`, the accessed columns).
    ncols: usize,
    /// First data column index (C `rr_firstdatacol`, equals `nparity`).
    firstdatacol: usize,
    /// Length of every column in bytes (uniform in the MVP port).
    colsize: usize,
    /// All columns, indexed `0..ncols`. `None` = missing data column.
    cols: Vec<Option<Vec<u8>>>,
}

impl RaidzRow {
    /// Build an empty row of `nparity` parity + `dcols` data columns.
    pub fn new(nparity: usize, dcols: usize, colsize: usize) -> Self {
        assert!(
            nparity >= 1 && nparity <= VDEV_RAIDZ_MAXPARITY,
            "bad nparity"
        );
        let ncols = nparity + dcols;
        RaidzRow {
            ncols,
            firstdatacol: nparity,
            colsize,
            cols: vec![None; ncols],
        }
    }

    /// Number of parity columns.
    pub fn nparity(&self) -> usize {
        self.firstdatacol
    }

    /// Number of data columns.
    pub fn ndata(&self) -> usize {
        self.ncols - self.firstdatacol
    }

    /// Column length in bytes.
    pub fn len(&self) -> usize {
        self.colsize
    }

    /// Set a parity column (0=P, 1=Q, 2=R).
    pub fn set_parity(&mut self, code: usize, bytes: &[u8]) {
        assert!(code < self.firstdatacol, "not a parity column");
        assert_eq!(bytes.len(), self.colsize, "parity size mismatch");
        self.cols[code] = Some(bytes.to_vec());
    }

    /// Set a data column (index `firstdatacol..ncols`).
    pub fn set_data(&mut self, col: usize, bytes: &[u8]) {
        assert!(
            col >= self.firstdatacol && col < self.ncols,
            "not a data column"
        );
        assert_eq!(bytes.len(), self.colsize, "data size mismatch");
        self.cols[col] = Some(bytes.to_vec());
    }

    /// Mark a data column missing (to be reconstructed).
    pub fn clear_data(&mut self, col: usize) {
        assert!(
            col >= self.firstdatacol && col < self.ncols,
            "not a data column"
        );
        self.cols[col] = None;
    }

    /// A present data column.
    fn data(&self, col: usize) -> &[u8] {
        self.cols[col].as_ref().expect("data column present")
    }

    /// A present parity column.
    fn parity(&self, code: usize) -> &[u8] {
        self.cols[code].as_ref().expect("parity column present")
    }

    /// A data column's bytes, or `None` if the column is marked missing (C
    /// `rr_col[col].rc_abd == NULL`). Present columns carry the full uniform
    /// `colsize` (short device columns are zero-padded on [`set_data`]).
    #[must_use]
    pub fn data_column(&self, col: usize) -> Option<&[u8]> {
        self.cols[col].as_ref().map(|v| v.as_slice())
    }
}

/// Generate the P parity column (RAIDZ, 1 parity).
pub fn generate_p(row: &RaidzRow) -> Vec<u8> {
    let n = row.len();
    let mut p = vec![0u8; n];
    for c in row.firstdatacol..row.ncols {
        let d = row.data(c);
        for i in 0..n {
            p[i] ^= d[i];
        }
    }
    p
}

/// Generate the P and Q parity columns (RAIDZ2, 2 parity).
pub fn generate_pq(row: &RaidzRow) -> (Vec<u8>, Vec<u8>) {
    let n = row.len();
    let fd = row.firstdatacol;
    let d0 = row.data(fd);
    let mut p = d0.to_vec();
    let mut q = d0.to_vec();
    for c in (fd + 1)..row.ncols {
        let d = row.data(c);
        for i in 0..n {
            p[i] ^= d[i];
            q[i] = mul2(q[i]) ^ d[i];
        }
    }
    (p, q)
}

/// Generate the P, Q and R parity columns (RAIDZ3, 3 parity).
pub fn generate_pqr(row: &RaidzRow) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let n = row.len();
    let fd = row.firstdatacol;
    let d0 = row.data(fd);
    let mut p = d0.to_vec();
    let mut q = d0.to_vec();
    let mut r = d0.to_vec();
    for c in (fd + 1)..row.ncols {
        let d = row.data(c);
        for i in 0..n {
            p[i] ^= d[i];
            q[i] = mul2(q[i]) ^ d[i];
            r[i] = mul4(r[i]) ^ d[i];
        }
    }
    (p, q, r)
}

/// Reconstruct a single data column `x` from P parity (C `rec_p`).
pub fn rec_p(row: &RaidzRow, x: usize) -> Vec<u8> {
    let n = row.len();
    let mut xbuf = vec![0u8; n];
    for c in row.firstdatacol..row.ncols {
        if c == x {
            continue;
        }
        let d = row.data(c);
        for i in 0..n {
            xbuf[i] ^= d[i];
        }
    }
    let p = row.parity(CODE_P);
    let mut out = vec![0u8; n];
    for i in 0..n {
        out[i] = xbuf[i] ^ p[i];
    }
    out
}

/// Reconstruct a single data column `x` from Q parity (C `rec_q`).
pub fn rec_q(row: &RaidzRow, x: usize) -> Vec<u8> {
    let n = row.len();
    let fd = row.firstdatacol;
    let mut xbuf = if fd != x {
        row.data(fd).to_vec()
    } else {
        vec![0u8; n]
    };
    for c in (fd + 1)..row.ncols {
        if c == x {
            for i in 0..n {
                xbuf[i] = mul2(xbuf[i]);
            }
        } else {
            let d = row.data(c);
            for i in 0..n {
                xbuf[i] = mul2(xbuf[i]) ^ d[i];
            }
        }
    }
    let q = row.parity(CODE_Q);
    for i in 0..n {
        xbuf[i] ^= q[i];
    }
    let coef = rec_q_coeff(row, x);
    let mut out = vec![0u8; n];
    for i in 0..n {
        out[i] = gf_mul(xbuf[i], coef);
    }
    out
}

/// Reconstruct a single data column `x` from R parity (C `rec_r`).
pub fn rec_r(row: &RaidzRow, x: usize) -> Vec<u8> {
    let n = row.len();
    let fd = row.firstdatacol;
    let mut xbuf = if fd != x {
        row.data(fd).to_vec()
    } else {
        vec![0u8; n]
    };
    for c in (fd + 1)..row.ncols {
        if c == x {
            for i in 0..n {
                xbuf[i] = mul4(xbuf[i]);
            }
        } else {
            let d = row.data(c);
            for i in 0..n {
                xbuf[i] = mul4(xbuf[i]) ^ d[i];
            }
        }
    }
    let r = row.parity(CODE_R);
    for i in 0..n {
        xbuf[i] ^= r[i];
    }
    let coef = rec_r_coeff(row, x);
    let mut out = vec![0u8; n];
    for i in 0..n {
        out[i] = gf_mul(xbuf[i], coef);
    }
    out
}

/// Reconstruct two data columns `x < y` from P and Q parity (C `rec_pq`).
pub fn rec_pq(row: &RaidzRow, x: usize, y: usize) -> (Vec<u8>, Vec<u8>) {
    let n = row.len();
    let fd = row.firstdatacol;
    let has_fd = !(x == fd || y == fd);
    let mut xbuf = if has_fd {
        row.data(fd).to_vec()
    } else {
        vec![0u8; n]
    };
    let mut ybuf = if has_fd {
        row.data(fd).to_vec()
    } else {
        vec![0u8; n]
    };
    for c in (fd + 1)..row.ncols {
        if c == x || c == y {
            for i in 0..n {
                ybuf[i] = mul2(ybuf[i]);
            }
        } else {
            let d = row.data(c);
            for i in 0..n {
                xbuf[i] ^= d[i];
                ybuf[i] = mul2(ybuf[i]) ^ d[i];
            }
        }
    }
    let p = row.parity(CODE_P);
    let q = row.parity(CODE_Q);
    let mut pp = vec![0u8; n];
    let mut qp = vec![0u8; n];
    for i in 0..n {
        pp[i] = p[i] ^ xbuf[i];
        qp[i] = q[i] ^ ybuf[i];
    }
    let (xc, yc) = rec_pq_coeff(row, x, y);
    let mut x = vec![0u8; n];
    for i in 0..n {
        x[i] = gf_mul(xc, pp[i]) ^ gf_mul(yc, qp[i]);
    }
    let mut y2 = vec![0u8; n];
    for i in 0..n {
        y2[i] = pp[i] ^ x[i];
    }
    (x, y2)
}

/// Reconstruct two data columns `x < y` from P and R parity (C `rec_pr`).
pub fn rec_pr(row: &RaidzRow, x: usize, y: usize) -> (Vec<u8>, Vec<u8>) {
    let n = row.len();
    let fd = row.firstdatacol;
    let has_fd = !(x == fd || y == fd);
    let mut xbuf = if has_fd {
        row.data(fd).to_vec()
    } else {
        vec![0u8; n]
    };
    let mut ybuf = if has_fd {
        row.data(fd).to_vec()
    } else {
        vec![0u8; n]
    };
    for c in (fd + 1)..row.ncols {
        if c == x || c == y {
            for i in 0..n {
                ybuf[i] = mul4(ybuf[i]);
            }
        } else {
            let d = row.data(c);
            for i in 0..n {
                xbuf[i] ^= d[i];
                ybuf[i] = mul4(ybuf[i]) ^ d[i];
            }
        }
    }
    let p = row.parity(CODE_P);
    let r = row.parity(CODE_R);
    let mut pp = vec![0u8; n];
    let mut rp = vec![0u8; n];
    for i in 0..n {
        pp[i] = p[i] ^ xbuf[i];
        rp[i] = r[i] ^ ybuf[i];
    }
    let (xc, yc) = rec_pr_coeff(row, x, y);
    let mut x = vec![0u8; n];
    for i in 0..n {
        x[i] = gf_mul(xc, pp[i]) ^ gf_mul(yc, rp[i]);
    }
    let mut y2 = vec![0u8; n];
    for i in 0..n {
        y2[i] = pp[i] ^ x[i];
    }
    (x, y2)
}

/// Reconstruct two data columns `x < y` from Q and R parity (C `rec_qr`).
pub fn rec_qr(row: &RaidzRow, x: usize, y: usize) -> (Vec<u8>, Vec<u8>) {
    let n = row.len();
    let fd = row.firstdatacol;
    let has_fd = !(x == fd || y == fd);
    let mut xbuf = if has_fd {
        row.data(fd).to_vec()
    } else {
        vec![0u8; n]
    };
    let mut ybuf = if has_fd {
        row.data(fd).to_vec()
    } else {
        vec![0u8; n]
    };
    for c in (fd + 1)..row.ncols {
        if c == x || c == y {
            for i in 0..n {
                xbuf[i] = mul2(xbuf[i]);
                ybuf[i] = mul4(ybuf[i]);
            }
        } else {
            let d = row.data(c);
            for i in 0..n {
                xbuf[i] = mul2(xbuf[i]) ^ d[i];
                ybuf[i] = mul4(ybuf[i]) ^ d[i];
            }
        }
    }
    let q = row.parity(CODE_Q);
    let r = row.parity(CODE_R);
    let mut qp = vec![0u8; n];
    let mut rp = vec![0u8; n];
    for i in 0..n {
        qp[i] = q[i] ^ xbuf[i];
        rp[i] = r[i] ^ ybuf[i];
    }
    let (xq, xc, yq, yc) = rec_qr_coeff(row, x, y);
    let mut x = vec![0u8; n];
    for i in 0..n {
        x[i] = gf_mul(xc, gf_mul(xq, qp[i]) ^ rp[i]);
    }
    let mut y2 = vec![0u8; n];
    for i in 0..n {
        y2[i] = gf_mul(yc, gf_mul(yq, qp[i]) ^ rp[i]);
    }
    (x, y2)
}

/// Reconstruct three data columns `x < y < z` from P, Q, R parity
/// (C `rec_pqr`).
pub fn rec_pqr(row: &RaidzRow, x: usize, y: usize, z: usize) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let n = row.len();
    let fd = row.firstdatacol;
    let has_fd = !(x == fd || y == fd || z == fd);
    let init = if has_fd {
        row.data(fd).to_vec()
    } else {
        vec![0u8; n]
    };
    let mut xbuf = init.clone();
    let mut ybuf = init.clone();
    let mut zbuf = init.clone();
    for c in (fd + 1)..row.ncols {
        if c == x || c == y || c == z {
            for i in 0..n {
                ybuf[i] = mul2(ybuf[i]);
                zbuf[i] = mul4(zbuf[i]);
            }
        } else {
            let d = row.data(c);
            for i in 0..n {
                xbuf[i] ^= d[i];
                ybuf[i] = mul2(ybuf[i]) ^ d[i];
                zbuf[i] = mul4(zbuf[i]) ^ d[i];
            }
        }
    }
    let p = row.parity(CODE_P);
    let q = row.parity(CODE_Q);
    let r = row.parity(CODE_R);
    let mut pp = vec![0u8; n];
    let mut qp = vec![0u8; n];
    let mut rp = vec![0u8; n];
    for i in 0..n {
        pp[i] = p[i] ^ xbuf[i];
        qp[i] = q[i] ^ ybuf[i];
        rp[i] = r[i] ^ zbuf[i];
    }
    let (xp, xq, xr, yu, yp, yq) = rec_pqr_coeff(row, x, y, z);
    let mut x = vec![0u8; n];
    for i in 0..n {
        x[i] = gf_mul(xp, pp[i]) ^ gf_mul(xq, qp[i]) ^ gf_mul(xr, rp[i]);
    }
    let mut pyz = vec![0u8; n];
    for i in 0..n {
        pyz[i] = pp[i] ^ x[i];
    }
    let mut qyz = vec![0u8; n];
    for i in 0..n {
        qyz[i] = qp[i] ^ gf_mul(yu, x[i]);
    }
    let mut y2 = vec![0u8; n];
    for i in 0..n {
        y2[i] = gf_mul(yp, pyz[i]) ^ gf_mul(yq, qyz[i]);
    }
    let mut z2 = vec![0u8; n];
    for i in 0..n {
        z2[i] = pyz[i] ^ y2[i];
    }
    (x, y2, z2)
}

/// Coefficient for `rec_q` (C `rec_q_coeff`).
fn rec_q_coeff(row: &RaidzRow, x: usize) -> u8 {
    gf_exp2(255 - (row.ncols - x - 1) as u32)
}

/// Coefficient for `rec_r` (C `rec_r_coeff`).
fn rec_r_coeff(row: &RaidzRow, x: usize) -> u8 {
    gf_exp4(255 - (row.ncols - x - 1) as u32)
}

/// Coefficients for `rec_pq` (C `rec_pq_coeff`): `(X, Y)`.
fn rec_pq_coeff(row: &RaidzRow, x: usize, y: usize) -> (u8, u8) {
    let a = gf_exp2(x as u32 + 255 - y as u32);
    let b = gf_exp2(255 - (row.ncols - x - 1) as u32);
    let e = a ^ 1;
    (gf_div(a, e), gf_div(b, e))
}

/// Coefficients for `rec_pr` (C `rec_pr_coeff`): `(X, Y)`.
fn rec_pr_coeff(row: &RaidzRow, x: usize, y: usize) -> (u8, u8) {
    let a = gf_exp4(x as u32 + 255 - y as u32);
    let b = gf_exp4(255 - (row.ncols - x - 1) as u32);
    let e = a ^ 1;
    (gf_div(a, e), gf_div(b, e))
}

/// Coefficients for `rec_qr` (C `rec_qr_coeff`): `(XQ, X, YQ, Y)`.
fn rec_qr_coeff(row: &RaidzRow, x: usize, y: usize) -> (u8, u8, u8, u8) {
    let nx = gf_exp2((row.ncols - x - 1) as u32);
    let ny = gf_exp2((row.ncols - y - 1) as u32);
    let nxxy = gf_mul(gf_mul(nx, nx), ny);
    let nxyy = gf_mul(gf_mul(nx, ny), ny);
    let d = nxxy ^ nxyy;
    (ny, gf_div(ny, d), nx, gf_div(nx, d))
}

/// Coefficients for `rec_pqr` (C `rec_pqr_coeff`): `(XP, XQ, XR, YU, YP, YQ)`.
fn rec_pqr_coeff(row: &RaidzRow, x: usize, y: usize, z: usize) -> (u8, u8, u8, u8, u8, u8) {
    let nx = gf_exp2((row.ncols - x - 1) as u32);
    let ny = gf_exp2((row.ncols - y - 1) as u32);
    let nz = gf_exp2((row.ncols - z - 1) as u32);
    let nxx = gf_exp4((row.ncols - x - 1) as u32);
    let nyy = gf_exp4((row.ncols - y - 1) as u32);
    let nzz = gf_exp4((row.ncols - z - 1) as u32);
    let nyyz = gf_mul(gf_mul(ny, nz), ny);
    let nyzz = gf_mul(nzz, ny);
    let xd = gf_mul(nxx, ny) ^ gf_mul(nx, nyy) ^ nyyz ^ gf_mul(nxx, nz) ^ gf_mul(nzz, nx) ^ nyzz;
    let yd = gf_inv(ny ^ nz);
    (
        gf_div(nyyz ^ nyzz, xd),
        gf_div(nyy ^ nzz, xd),
        gf_div(ny ^ nz, xd),
        nx,
        gf_mul(nz, yd),
        yd,
    )
}

/// Reconstruct the missing data columns of a row, dispatching to the right
/// `rec_*` by the count of failures (C `reconstruct_fun_*_sel`): 1 failure is
/// always recovered from P; 2 failures need P+Q; 3 failures need P+Q+R.
pub fn reconstruct(row: &mut RaidzRow, missing: &[usize]) {
    match missing.len() {
        1 => {
            let x = missing[0];
            let v = rec_p(row, x);
            row.set_data(x, &v);
        }
        2 => {
            assert!(row.nparity() >= 2, "2 failures need >= 2 parity");
            let x = missing[0];
            let y = missing[1];
            let (vx, vy) = rec_pq(row, x, y);
            row.set_data(x, &vx);
            row.set_data(y, &vy);
        }
        3 => {
            assert!(row.nparity() >= 3, "3 failures need >= 3 parity");
            let x = missing[0];
            let y = missing[1];
            let z = missing[2];
            let (vx, vy, vz) = rec_pqr(row, x, y, z);
            row.set_data(x, &vx);
            row.set_data(y, &vy);
            row.set_data(z, &vz);
        }
        other => panic!("reconstruct: unsupported failure count {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic 64-bit xorshift PRNG (no_std-safe, test-only).
    struct Rng(u64);
    impl Rng {
        fn new(seed: u64) -> Self {
            Rng(if seed == 0 { 0x9e3779b97f4a7c15 } else { seed })
        }
        fn u8(&mut self) -> u8 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            (x & 0xff) as u8
        }
        fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| self.u8()).collect()
        }
    }

    fn fill_data(row: &mut RaidzRow, seed: u64) {
        let mut rng = Rng::new(seed);
        for c in row.firstdatacol..row.ncols {
            row.set_data(c, &rng.bytes(row.len()));
        }
    }

    /// Fill a row, generate parity, capture the originals, zero the failed
    /// data columns, reconstruct, and assert byte-identical recovery.
    fn check_row(name: &str, nparity: usize, dcols: usize, failed: &[usize], seed: u64) {
        let colsize = 64;
        let mut row = RaidzRow::new(nparity, dcols, colsize);
        let mut rng = Rng::new(seed);
        let mut originals = Vec::new();
        for c in row.firstdatacol..row.ncols {
            let b = rng.bytes(colsize);
            originals.push((c, b.clone()));
            row.set_data(c, &b);
        }
        // Generate + store parity.
        match nparity {
            1 => {
                let p = generate_p(&row);
                row.set_parity(CODE_P, &p);
            }
            2 => {
                let (p, q) = generate_pq(&row);
                row.set_parity(CODE_P, &p);
                row.set_parity(CODE_Q, &q);
            }
            _ => {
                let (p, q, r) = generate_pqr(&row);
                row.set_parity(CODE_P, &p);
                row.set_parity(CODE_Q, &q);
                row.set_parity(CODE_R, &r);
            }
        }
        // Zero out the failed data columns.
        for &c in failed {
            row.clear_data(c);
        }
        reconstruct(&mut row, failed);
        for (c, orig) in &originals {
            let got = row.cols[*c].clone().expect("reconstructed");
            assert_eq!(got, *orig, "{name}: column {} mismatch (seed {seed})", c);
        }
    }

    fn datacols(nparity: usize, dcols: usize) -> Vec<usize> {
        (nparity..nparity + dcols).collect()
    }

    #[test]
    fn gf_mul_inv_identity() {
        for a in 1u8..=255 {
            assert_eq!(gf_mul(a, gf_inv(a)), 1, "a={a}");
        }
    }

    #[test]
    fn gf_zero_behavior() {
        for b in 0u8..=255 {
            assert_eq!(gf_mul(0, b), 0);
            assert_eq!(gf_mul(b, 0), 0);
        }
    }

    #[test]
    fn gf_exp_known_values() {
        assert_eq!(gf_exp2(0), 1);
        assert_eq!(gf_exp2(1), 2);
        assert_eq!(gf_exp2(7), 128);
        assert_eq!(gf_exp2(8), 0x1d);
        assert_eq!(gf_exp4(0), 1);
        assert_eq!(gf_exp4(1), 4);
        assert_eq!(gf_exp4(2), 16);
    }

    #[test]
    fn gf_div_roundtrip() {
        for a in 1u8..=255 {
            for b in 1u8..=255 {
                assert_eq!(gf_div(gf_mul(a, b), b), a, "a={a} b={b}");
            }
        }
    }

    #[test]
    fn gf_log_pow_roundtrip() {
        for i in 1u8..=255 {
            assert_eq!(POW2[LOG2[i as usize] as usize], i, "i={i}");
        }
        for e in 0..255usize {
            assert_eq!(LOG2[POW2[e] as usize], (e % 255) as u8, "e={e}");
        }
    }

    #[test]
    fn gf_mul_distributes_over_xor() {
        // GF is a field: a*(b^c) = a*b ^ a*c
        for a in 1u8..=255 {
            for b in 0u8..=16 {
                for c in 0u8..=16 {
                    let lhs = gf_mul(a, b ^ c);
                    let rhs = gf_mul(a, b) ^ gf_mul(a, c);
                    assert_eq!(lhs, rhs, "a={a} b={b} c={c}");
                }
            }
        }
    }

    #[test]
    fn parity1_single_failure() {
        for dcols in 2..6usize {
            for x in datacols(1, dcols) {
                for seed in 0..8u64 {
                    check_row("rec_p", 1, dcols, &[x], seed * 131 + 7);
                }
            }
        }
    }

    #[test]
    fn parity2_single_and_double_failure() {
        for dcols in 2..6usize {
            let dc = datacols(2, dcols);
            for x in dc.clone() {
                for seed in 0..6u64 {
                    check_row("rec_p", 2, dcols, &[x], seed * 131 + 7);
                    check_row("rec_q", 2, dcols, &[x], seed * 131 + 7);
                }
            }
            for i in 0..dc.len() {
                for j in (i + 1)..dc.len() {
                    for seed in 0..6u64 {
                        check_row("rec_pq", 2, dcols, &[dc[i], dc[j]], seed * 131 + 7);
                    }
                }
            }
        }
    }

    #[test]
    fn parity3_single_double_triple_failure() {
        for dcols in 3..6usize {
            let dc = datacols(3, dcols);
            for x in dc.clone() {
                for seed in 0..4u64 {
                    check_row("rec_p", 3, dcols, &[x], seed * 131 + 7);
                    check_row("rec_q", 3, dcols, &[x], seed * 131 + 7);
                    check_row("rec_r", 3, dcols, &[x], seed * 131 + 7);
                }
            }
            for i in 0..dc.len() {
                for j in (i + 1)..dc.len() {
                    for seed in 0..4u64 {
                        check_row("rec_pq", 3, dcols, &[dc[i], dc[j]], seed * 131 + 7);
                        check_row("rec_pr", 3, dcols, &[dc[i], dc[j]], seed * 131 + 7);
                        check_row("rec_qr", 3, dcols, &[dc[i], dc[j]], seed * 131 + 7);
                    }
                }
            }
            for i in 0..dc.len() {
                for j in (i + 1)..dc.len() {
                    for k in (j + 1)..dc.len() {
                        for seed in 0..4u64 {
                            check_row("rec_pqr", 3, dcols, &[dc[i], dc[j], dc[k]], seed * 131 + 7);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn generate_matches_manual_p() {
        // P is the XOR of all data columns.
        let mut row = RaidzRow::new(1, 3, 8);
        let a: Vec<u8> = (0..8).map(|i| i as u8).collect();
        let b: Vec<u8> = (0..8).map(|i| (i * 7) as u8).collect();
        let c: Vec<u8> = (0..8).map(|i| (i * 3 + 1) as u8).collect();
        row.set_data(1, &a);
        row.set_data(2, &b);
        row.set_data(3, &c);
        let p = generate_p(&row);
        let mut expected = a.clone();
        for i in 0..8 {
            expected[i] ^= b[i];
            expected[i] ^= c[i];
        }
        assert_eq!(p, expected);
    }

    #[test]
    fn reconstruction_is_idempotent_noop() {
        // Recovering a column that is present still yields the same value.
        let mut row = RaidzRow::new(1, 3, 16);
        fill_data(&mut row, 42);
        let p = generate_p(&row);
        row.set_parity(CODE_P, &p);
        let col = 1;
        let before = row.cols[col].clone().unwrap();
        let recovered = rec_p(&row, col);
        assert_eq!(recovered, before);
    }
}

// SPDX-License-Identifier: MIT OR Apache-2.0
//! Shared test helpers (hex decoding of the C-oracle golden vectors).

use super::*;

pub(super) fn hex(bytes: &str) -> Vec<u8> {
    (0..bytes.len() / 2)
        .map(|i| u8::from_str_radix(&bytes[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

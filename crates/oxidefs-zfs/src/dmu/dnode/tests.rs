// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests for `dmu::dnode`, split by area.
// These imports are consumed by the test sub-modules through their `use super::*`
// chain, which rustc's liveness analysis does not credit; allow the lint here.
#![allow(unused_imports)]

use super::*;

use crate::dmu::space::{IND_BLOCKSIZE, MAX_DATA_BLOCKS};
use crate::io::error::ZioError;
use crate::io::zio::{MockExecutor, Zio};
use oxidefs_core::Txg;

mod allocate;
mod blockmap;
mod clone;
mod commit;
mod common;
mod phys;
mod query;
mod refcounts;
mod share;

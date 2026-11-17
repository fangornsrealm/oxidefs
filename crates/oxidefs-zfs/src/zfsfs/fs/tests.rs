// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests for `zfsfs::fs`, split by area.
// These imports are consumed by the test sub-modules through their `use super::*`
// chain, which rustc's liveness analysis does not credit; allow the lint here.
#![allow(unused_imports)]

use super::*;

use crate::dmu::dnode::ot;

use crate::sa::SA_LEGACY_ZPL_BONUSLEN;

use oxidefs_kernel::sync::{Arc as KArc, Mutex};

use oxidefs_kernel::blockio::{BlockIo, BlockIoError};

use crate::spa::PoolExecutor;

use oxidefs_core::cabi::{DMU_BACKUP_FEATURE_RESUMING, DMU_OST_ZFS};

use oxidefs_kernel::fdio::MemFdIo;

use crate::dmu::sendrecv::recv_full;

use crate::dmu::sendrecv::stream::StreamReader;

use crate::resume::ResumeToken;

mod c_layout;
mod common;
mod cow;
mod crash;
mod fsync;
mod quota;
mod sendrecv;
mod space_sink;
mod vfs;

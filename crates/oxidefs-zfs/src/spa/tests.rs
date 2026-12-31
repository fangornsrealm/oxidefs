// SPDX-License-Identifier: MIT OR Apache-2.0
//! Tests for `spa`, split by area.

use super::*;

use crate::dmu::objset::Objset;

use oxidefs_kernel::blockio::{BlockIo, BlockIoError, FileBlockIo};

use oxidefs_kernel::sync::Arc;

mod access;
mod common;
mod create;
mod export;
mod special_log;
mod import;
mod live_export;
mod scan;
mod stack_budget;
mod sync;
mod vdev;
mod wedge_probe;
mod cbar_probe;
mod dva_audit;
mod dva_check;

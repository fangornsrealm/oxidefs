//! The ZFS engine bridge (Layers 8/9 — ZPL + ZVOL).
//!
//! The `ofs` / `opool` CLIs drive the real ZFS engine through this module:
//! file-backed pools and datasets via [`DslPool`], volumes via
//! [`oxidefs_zfs::Volume`], and ZPL datasets via [`oxidefs_zfs::Zfs`].
//!
//! ## Storage model (MVP)
//!
//! - One **pool** is one vdev file under the engine root (`$OFS_ROOT`,
//!   default `./.oxidefs`): `<root>/<pool>.vdev`. A small JSON registry
//!   (`<root>/pools.json`) maps pool name → vdev file so `open` and
//!   `destroy` can find it again.
//! - One **ZPL dataset** is one dedicated vdev file
//!   (`<root>/fs/<name>.vdev`): the sanctioned "one vdev = one ZPL
//!   dataset" model (PLAN_LAYER_08_09 §8). A ZPL dataset must **never**
//!   share a vdev file with a pool — both claim objset 1.
//!
//! ## Determinism
//!
//! All engine operations take an explicit [`Txg`] (the CLIs use
//! [`Txg::MINIMUM`]) and a fixed current time ([`FIXED_NOW`]) so that
//! on-disk state — and therefore crash-replay behavior — is
//! reproducible across runs. The create-time identifiers (the pool /
//! top / leg GUIDs, the dataset `ds_guid` / `ds_fsid_guid`, the ZAP
//! `mz_salt`s and the pool-dir `checksum_salt`) are the sanctioned
//! exception: like C (`random_get_pseudo_bytes` → `/dev/urandom`), they
//! are drawn from OS entropy at create time, so their specific bytes are
//! volatile across runs — their **shape** (non-zero / odd / distinct /
//! 32-byte) is what the parity oracle pins (Component 4).

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::spa_engine::SpaPool;

use oxidefs_core::cabi::{
    DMU_BACKUP_FEATURE_COMPRESSED, DMU_BACKUP_FEATURE_EMBED_DATA, DMU_BACKUP_FEATURE_LARGE_BLOCKS,
    DMU_BACKUP_FEATURE_LARGE_DNODE, DMU_BACKUP_FEATURE_LZ4, DMU_BACKUP_FEATURE_RESUMING,
    DMU_BACKUP_FEATURE_SA_SPILL, DMU_BACKUP_FEATURE_ZSTD, DMU_OST_ZFS,
};
use oxidefs_core::{Error, OxideResult, Txg};
use oxidefs_kernel::fdio::FdIo;
// Re-export the raw-fd stream backend so the CLIs can drive `send` /
// `receive` over a real descriptor without a direct `oxidefs-kernel`
// dependency.
pub use oxidefs_kernel::fdio::RawFdIo;
use oxidefs_kernel::sync::Arc as KernelArc;
use oxidefs_kernel::FileBlockIo;
use oxidefs_zfs::dmu::sendrecv::{recv_begin, recv_into, SendBegin, StreamReader, StreamWriter};
use oxidefs_zfs::dsl::{
    busy_message, dsl_deleg_get, dsl_deleg_set, dsl_deleg_unset, dsl_rename, dsl_rename_snapshot,
    prop_inherit, prop_inherit_received, prop_resolve_chain, prop_set, prop_set_refreservation,
    prop_set_reservation, user_get_holds, user_hold, user_hold_many, user_prop_resolve,
    user_release, user_release_many, DslDataset, DslExecutor, DslPool, DslUserHold,
};
// Re-export the dataset-property surface so the CLIs can drive `set` / `get`
// through the engine without a direct `oxidefs-zfs` dependency.
pub use oxidefs_zfs::dsl::{
    prop_desc, prop_is_derived, prop_known, prop_valid_for_type, user_prop_too_long,
    user_prop_valid, valid_deleg_perm, whokey, DelegEntry, DslPropKind, DslPropSource,
    DslPropValue, DELEG_PERMS, KNOWN_PROPS, PROP_TYPE_FS, PROP_TYPE_SNAP, PROP_TYPE_VOL,
};
use oxidefs_zfs::io::BlockIoExecutor;
// Re-export the ZPL surface so the CLIs can drive D04 I/O through the engine
// without a direct `oxidefs-zfs` dependency (the `ZFS_SET_*` setattr mask
// bits included — `ofs fs chmod` / `ofs fs utime`).
pub use oxidefs_zfs::resume::ResumeToken;
pub use oxidefs_zfs::zfsfs::{
    read_superblock, space_sink_from_concrete, SpaceSink, Zfs, ZFS_ROOT_OBJECT, ZFS_SET_ATIME,
    ZFS_SET_GID, ZFS_SET_MODE, ZFS_SET_MTIME, ZFS_SET_SIZE, ZFS_SET_UID,
};
// Re-export the dataset-encryption surface so the CLIs can drive
// `ofs create -o encryption=...` and root-key unlock without a direct
// `oxidefs-zfs` dependency.
pub use oxidefs_zfs::crypt::{from_hex, ZioCrypt, WRAPPING_KEY_LEN, ZIO_CRYPT_ON_VALUE};
use oxidefs_zfs::{ArcCache, Objset, Volume, ZVOL_DEFAULT_VOLBLOCKSIZE};
// Re-export the C `zfs create -V` sizing helpers (the pool-aware default
// `volblocksize` and the synthetic `refreservation` math) so the CLI can
// drive them without a direct `oxidefs-zfs` dependency.
pub use oxidefs_zfs::zvol::{zvol_default_volblocksize, zvol_volsize_to_reservation};

use serde::{Deserialize, Serialize};

mod anypool;
mod clones;
mod datasets;
mod list;
mod props;
mod registry;
mod zpl;

// Re-export the public API at its historical path (`oxidefs_server::engine::*`)
// — the `commands/` CLIs and the sibling modules (`context`, `control`,
// `spa_engine`) consume it through that path.
pub use anypool::AnyPool;
pub use datasets::{holds_stdout, ReceiveOutcome, RecursiveSnapshot};
pub use list::{c_list_order, dataset_rows, hidden_dataset_name, DatasetRow};
pub use props::{display_mountpoint, PropertyRow};
pub use registry::{
    default_root, now_secs, pool_registered, registered_pools, Pool, PoolInfo, ARC_TARGET,
    BLOCK_SIZE, FIXED_NOW,
};
pub use zpl::{
    error_message, resolve_path, zpl_create, zpl_mount, zpl_mount_in_pool, zpl_mount_in_pool_keyed,
    zpl_register_in_pool_key, zpl_vdev_path, ZplMount,
};
// The private helpers the sibling submodules and the tests share (a glob in
// this module makes them reachable through each submodule's `use super::*;`).
use clones::*;
use props::*;
use registry::*;

#[cfg(test)]
mod tests;

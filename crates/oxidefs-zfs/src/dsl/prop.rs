//! # Layer 7 — DSL properties (C `dsl_prop.c`)
//!
//! The dataset property table (port of `module/zfs/dsl_prop.c`): the
//! registry of known properties (their type and default) and the per-dataset
//! `dsl_prop_record_t` map (value + source). `PLAN_LAYER_07_dsl.md` §3.
//!
//! ## Property kinds
//!
//! - **derived** — computed from the dataset, never stored (`type`,
//!   `creation`, `origin`, `used`, `referenced`, `available`); resolved by
//!   the dataset ([`crate::dsl::dataset`]), not here;
//! - **stored integer** (`recordsize`, `quota`, `copies`);
//! - **stored string** (`mountpoint`, `compression`, `checksum`).
//!
//! The per-dataset map holds only the properties that deviate from the
//! default (`dsl_prop_record_t`): a value and a [`DslPropSource`]
//! (`default` / `local` / `inherited` / `temp` / `received`). The durable form
//! (one of the length-prefixed sections of a dataset's block 0) is
//! [`DslProps::serialize`] / [`DslProps::deserialize`].
//!
//! ## Received properties (K6-9)
//!
//! The `zfs receive` property family (C `dsl_prop_get_received` /
//! `dsl_prop_set_hasrecvd` / `dsl_prop_unset_hasrecvd`, the
//! `ZPROP_SRC_RECEIVED` / `ZPROP_SRC_NONE | ZPROP_SRC_RECEIVED` set sources
//! of `dsl_prop_set_impl`) is the C on-disk model: a received value is a
//! separate `<name>$recvd` record next to the local `<name>` record, the
//! explicit-inherit marker `<name>$inherit` blocks the received fallback,
//! and the `$hasrecvd` sentinel marks that the dataset has received
//! properties (C `SPA_VERSION_RECVD_PROPS`). Effective-value resolution
//! follows C `dsl_prop_get_ds_impl`: local → (no inherit marker) received →
//! default.
//!
//! ## Effective-value chain (P1.3)
//!
//! Resolution is C `dsl_prop_get_dd` (dsl_prop.c:87) plus `dsl_prop_get_ds`
//! (dsl_prop.c:192): the target's own records first (a local record, else —
//! when not blocked by the explicit-inherit marker `<name>$inherit` — the
//! received record `<name>$recvd`), then, **only for an inheritable
//! property on a non-snapshot target**, the parent chain: each ancestor's
//! local or received record resolves it as [`DslPropSource::Inherited`]
//! with the ancestor's name as the source (C `ZPROP_SRC_INHERITED`). A
//! non-inheritable property never walks past the target, and the whole chain
//! falls back to the registry default. [`prop_resolve_chain`] implements this.
//!
//! MVP deviations: the C `$iuv` (informational / temporary) entries have no
//! MVP equivalent, and snapshots resolve self-only (C type-gates the property
//! for snapshots and reports `-`/`-` there — the MVP keeps the target's own
//! records and the default).
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the map and the strings, `core` otherwise.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult, Txg};

use super::abi::{DD_USED_CHILD_RSRV, DD_USED_REFRSRV};
use super::pool::DslPool;

// ─────────────────────────────────────────────────────────────────────
// Property value / source / record
// ─────────────────────────────────────────────────────────────────────

/// A property value (integer or string; C `dsl_prop_get` `data_type`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DslPropValue {
    /// An integer value (C `ZPROP_TYPE_INTEGER`).
    Int(u64),
    /// A string value (C `ZPROP_TYPE_STRING`).
    Str(String),
}

/// A property's value source (C `zprop_source_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DslPropSource {
    /// The compile-time default (C `ZPROP_SRC_DEFAULT`).
    Default,
    /// Set locally on this dataset (C `ZPROP_SRC_LOCAL`).
    Local,
    /// Inherited from the parent dir (C `ZPROP_SRC_INHERITED`).
    Inherited,
    /// A temporary override (C `ZPROP_SRC_TEMPORARY`).
    Temp,
    /// Set as a *received* property by `zfs receive` (C `ZPROP_SRC_RECEIVED`;
    /// the stored record is the `<name>$recvd` entry).
    Received,
}

/// A per-dataset property record (C `dsl_prop_record_t`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DslPropRecord {
    /// The value.
    pub value: DslPropValue,
    /// The source.
    pub source: DslPropSource,
}

// ─────────────────────────────────────────────────────────────────────
// Registry
// ─────────────────────────────────────────────────────────────────────

/// A property's kind (its type in the registry).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DslPropKind {
    /// Derived (computed, not stored).
    Derived,
    /// Stored integer.
    Int,
    /// Stored string.
    Str,
}

/// A const-constructible default for a known property (the MVP registry
/// values are a fixed `&'static str` or an integer — see [`DslPropDesc::default`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DslPropDefault {
    /// An integer default.
    Int(u64),
    /// A string default.
    Str(&'static str),
}

impl DslPropDefault {
    /// Materialize the default as a runtime [`DslPropValue`].
    #[must_use]
    pub fn to_value(self) -> DslPropValue {
        match self {
            Self::Int(v) => DslPropValue::Int(v),
            Self::Str(s) => DslPropValue::Str(s.to_string()),
        }
    }
}

/// C `ZFS_TYPE_FILESYSTEM` (1) — the bit in a property's type mask for a
/// filesystem dataset (C `zprop_desc_t.pd_types`).
pub const PROP_TYPE_FS: u8 = 1;
/// C `ZFS_TYPE_SNAPSHOT` (2).
pub const PROP_TYPE_SNAP: u8 = 2;
/// C `ZFS_TYPE_VOLUME` (4).
pub const PROP_TYPE_VOL: u8 = 4;
/// C `ZFS_TYPE_DATASET` — all three types.
pub const PROP_TYPE_DATASET: u8 = PROP_TYPE_FS | PROP_TYPE_SNAP | PROP_TYPE_VOL;

/// A known property descriptor (the C `dsl_prop_t` registry entry).
#[derive(Debug, Clone, Copy)]
pub struct DslPropDesc {
    /// The property name (C `dp_name`).
    pub name: &'static str,
    /// The kind (type).
    pub kind: DslPropKind,
    /// The default value (C `dp_default`).
    pub default: DslPropDefault,
    /// Read-only (C `zfs_prop_readonly`: `PROP_READONLY` / `PROP_ONETIME` /
    /// `PROP_ONETIME_DEFAULT`).
    pub readonly: bool,
    /// Inheritable (C `zfs_prop_inheritable`: `PROP_INHERIT` / `PROP_ONETIME`).
    pub inheritable: bool,
    /// The dataset types this applies to (C `pd_types` bitset: FS/SNAP/VOL).
    pub types: u8,
    /// Hidden (C `pd_hidden`, the `zprop_register_hidden` family): a valid
    /// property for a single `zfs get <name>`, but excluded from the
    /// `zfs get all` listing (C-probed on the 2.4.4 build: `origin`,
    /// `name`, `numclones`, `useraccounting`, `unique`, `inconsistent`,
    /// `ivsetguid`, `prevsnap`, `pbkdf2salt`, `keyguid`, `redacted` and —
    /// this build's additions over upstream — `receive_resume_token`,
    /// `encryptionroot`, `keystatus`, `redact_snaps`, `snapshots_changed`
    /// are all queryable individually yet absent from `zfs get all`).
    pub hidden: bool,
}

/// Build a registry entry (the `KNOWN_PROPS` table is const data).
const fn prop(
    name: &'static str,
    kind: DslPropKind,
    default: DslPropDefault,
    readonly: bool,
    inheritable: bool,
    types: u8,
    hidden: bool,
) -> DslPropDesc {
    DslPropDesc {
        name,
        kind,
        default,
        readonly,
        inheritable,
        types,
        hidden,
    }
}

/// Whether `name`'s type mask admits the dataset `type_bit` (C
/// `zprop_valid_for_type(prop, type, B_FALSE)`; `type_bit` is one of
/// [`PROP_TYPE_FS`] / [`PROP_TYPE_SNAP`] / [`PROP_TYPE_VOL`]).
#[must_use]
pub fn prop_valid_for_type(name: &str, type_bit: u8) -> bool {
    matches!(prop_desc(name), Some(d) if (d.types & type_bit) != 0)
}

/// The registry of known properties (C `dsl_prop_init` + the `props[]` table
/// in `module/zfs/dsl_prop.c` / `module/zcommon/zfs_prop.c`).
///
/// **Order is the C `ZFS_PROP_*` enum order** (`include/sys/fs/zfs.h`) —
/// C's `zfs get all` lists the registry in exactly that order (verified
/// against the 2.4.4 oracle), so the `zfs get all` row order follows the
/// table's position. The `readonly` / `inheritable` flags are C
/// `zfs_prop_readonly` / `zfs_prop_inheritable` (from the registration
/// attribute: `INHERIT`→(F,T), `DEFAULT`→(F,F), `READONLY`→(T,F),
/// `ONETIME`→(T,T), `ONETIME_DEFAULT`→(T,F)). Defaults are the Klara
/// build's (`checksum` / `compression` default `on`);
/// `filesystem_limit` / `snapshot_limit` / `filesystem_count` /
/// `snapshot_count` default `UINT64_MAX` (C renders that as `none`).
pub const KNOWN_PROPS: &[DslPropDesc] = &[
    prop(
        "type",
        DslPropKind::Derived,
        DslPropDefault::Str("filesystem"),
        true,
        false,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "creation",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        true,
        false,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "used",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        true,
        false,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "available",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        true,
        false,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "referenced",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        true,
        false,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "compressratio",
        DslPropKind::Derived,
        DslPropDefault::Int(100),
        true,
        false,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "mounted",
        DslPropKind::Derived,
        DslPropDefault::Str("no"),
        true,
        false,
        PROP_TYPE_FS,
        false,
    ),
    // C-probed hidden: queryable via a single `zfs get origin`, absent from
    // `zfs get all`.
    prop(
        "origin",
        DslPropKind::Derived,
        DslPropDefault::Str(""),
        true,
        false,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        true,
    ),
    prop(
        "quota",
        DslPropKind::Int,
        DslPropDefault::Int(0),
        false,
        false,
        PROP_TYPE_FS,
        false,
    ),
    prop(
        "reservation",
        DslPropKind::Int,
        DslPropDefault::Int(0),
        false,
        false,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "volsize",
        DslPropKind::Int,
        DslPropDefault::Int(0),
        false,
        false,
        PROP_TYPE_SNAP | PROP_TYPE_VOL,
        false,
    ),
    // C `ONETIME VOL` (readonly + inheritable): settable at volume create,
    // inherited to children, not settable afterwards.
    prop(
        "volblocksize",
        DslPropKind::Int,
        DslPropDefault::Int(0),
        true,
        true,
        PROP_TYPE_VOL,
        false,
    ),
    prop(
        "recordsize",
        DslPropKind::Int,
        DslPropDefault::Int(128 * 1024),
        false,
        true,
        PROP_TYPE_FS,
        false,
    ),
    // C `zfs_prop.c:583` registers the mountpoint default as `"/"` (the
    // altroot-relative root that `dsl_get_mountpoint` expands to
    // `<altroot>/<pool>…`); an explicit `legacy` / `none` is a stored
    // record, not the default. Rendering a `"/"` default as `legacy`
    // (the old value) made `zfs list` print `legacy` for a freshly
    // created / imported pool root where C prints `/<pool>`.
    prop(
        "mountpoint",
        DslPropKind::Str,
        DslPropDefault::Str("/"),
        false,
        true,
        PROP_TYPE_FS,
        false,
    ),
    prop(
        "sharenfs",
        DslPropKind::Str,
        DslPropDefault::Str("off"),
        false,
        true,
        PROP_TYPE_FS,
        false,
    ),
    // The Klara 2.4.4 build ships `ZIO_CHECKSUM_DEFAULT` / `ZIO_COMPRESS_
    // DEFAULT` as `on` (verified against the oracle golden), not the
    // upstream `fletcher4` / `off`.
    prop(
        "checksum",
        DslPropKind::Str,
        DslPropDefault::Str("on"),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "compression",
        DslPropKind::Str,
        DslPropDefault::Str("on"),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "atime",
        DslPropKind::Str,
        DslPropDefault::Str("on"),
        false,
        true,
        PROP_TYPE_FS,
        false,
    ),
    prop(
        "devices",
        DslPropKind::Str,
        DslPropDefault::Str("on"),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_SNAP,
        false,
    ),
    prop(
        "exec",
        DslPropKind::Str,
        DslPropDefault::Str("on"),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_SNAP,
        false,
    ),
    prop(
        "setuid",
        DslPropKind::Str,
        DslPropDefault::Str("on"),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_SNAP,
        false,
    ),
    prop(
        "readonly",
        DslPropKind::Str,
        DslPropDefault::Str("off"),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "zoned",
        DslPropKind::Str,
        DslPropDefault::Str("off"),
        false,
        true,
        PROP_TYPE_FS,
        false,
    ),
    prop(
        "snapdir",
        DslPropKind::Str,
        DslPropDefault::Str("hidden"),
        false,
        true,
        PROP_TYPE_FS,
        false,
    ),
    prop(
        "aclmode",
        DslPropKind::Str,
        DslPropDefault::Str("discard"),
        false,
        true,
        PROP_TYPE_FS,
        false,
    ),
    prop(
        "aclinherit",
        DslPropKind::Str,
        DslPropDefault::Str("restricted"),
        false,
        true,
        PROP_TYPE_FS,
        false,
    ),
    prop(
        "createtxg",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        true,
        false,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "canmount",
        DslPropKind::Str,
        DslPropDefault::Str("on"),
        false,
        false,
        PROP_TYPE_FS,
        false,
    ),
    prop(
        "xattr",
        DslPropKind::Str,
        DslPropDefault::Str("sa"),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_SNAP,
        false,
    ),
    prop(
        "copies",
        DslPropKind::Int,
        DslPropDefault::Int(1),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    // C reads `version` from the ZPL master node (a ZPL property): resolved
    // as the dataset's version, source `-`.
    prop(
        "version",
        DslPropKind::Derived,
        DslPropDefault::Int(5),
        false,
        false,
        PROP_TYPE_FS | PROP_TYPE_SNAP,
        false,
    ),
    // The remaining ZPL properties (`utf8only` / `normalization` /
    // `casesensitivity`) live on the ZPL master node in C — all ONETIME
    // (readonly + inheritable) — and resolve from the ZPL master node with
    // source `-`.
    prop(
        "utf8only",
        DslPropKind::Derived,
        DslPropDefault::Str("off"),
        true,
        true,
        PROP_TYPE_FS | PROP_TYPE_SNAP,
        false,
    ),
    prop(
        "normalization",
        DslPropKind::Derived,
        DslPropDefault::Str("none"),
        true,
        true,
        PROP_TYPE_FS | PROP_TYPE_SNAP,
        false,
    ),
    prop(
        "casesensitivity",
        DslPropKind::Derived,
        DslPropDefault::Str("sensitive"),
        true,
        true,
        PROP_TYPE_FS | PROP_TYPE_SNAP,
        false,
    ),
    prop(
        "vscan",
        DslPropKind::Str,
        DslPropDefault::Str("off"),
        false,
        true,
        PROP_TYPE_FS,
        false,
    ),
    prop(
        "nbmand",
        DslPropKind::Str,
        DslPropDefault::Str("off"),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_SNAP,
        false,
    ),
    prop(
        "sharesmb",
        DslPropKind::Str,
        DslPropDefault::Str("off"),
        false,
        true,
        PROP_TYPE_FS,
        false,
    ),
    prop(
        "refquota",
        DslPropKind::Int,
        DslPropDefault::Int(0),
        false,
        false,
        PROP_TYPE_FS,
        false,
    ),
    prop(
        "refreservation",
        DslPropKind::Int,
        DslPropDefault::Int(0),
        false,
        false,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "guid",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        true,
        false,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "primarycache",
        DslPropKind::Str,
        DslPropDefault::Str("all"),
        false,
        true,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "secondarycache",
        DslPropKind::Str,
        DslPropDefault::Str("all"),
        false,
        true,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "usedbysnapshots",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        true,
        false,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "usedbydataset",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        true,
        false,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "usedbychildren",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        true,
        false,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "usedbyrefreservation",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        true,
        false,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "logbias",
        DslPropKind::Str,
        DslPropDefault::Str("latency"),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "objsetid",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        true,
        false,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "dedup",
        DslPropKind::Str,
        DslPropDefault::Str("off"),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "mlslabel",
        DslPropKind::Str,
        DslPropDefault::Str("none"),
        false,
        true,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "sync",
        DslPropKind::Str,
        DslPropDefault::Str("standard"),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    // The dnode-size property (C `zfs_prop.c` `ZFS_PROP_DNODESIZE`): a
    // write-time string (`legacy` / `auto` / `1k` … `16k`, default `legacy`),
    // inheritable, filesystem-only. The on-disk effect is `dn_extra_slots`
    // (`dmu::geometry`); `legacy` is the 512-byte record and byte-identical to
    // the pre-large-dnode format.
    prop(
        "dnodesize",
        DslPropKind::Str,
        DslPropDefault::Str("legacy"),
        false,
        true,
        PROP_TYPE_FS,
        false,
    ),
    prop(
        "refcompressratio",
        DslPropKind::Derived,
        DslPropDefault::Int(100),
        true,
        false,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "written",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        true,
        false,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "logicalused",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        true,
        false,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "logicalreferenced",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        true,
        false,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "volmode",
        DslPropKind::Str,
        DslPropDefault::Str("default"),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    // The limit / count properties default to `UINT64_MAX` (C renders it as
    // `none`); `filesystem_count` / `snapshot_count` are C `READONLY`
    // stored numerics (source `default`), not derived.
    prop(
        "filesystem_limit",
        DslPropKind::Int,
        DslPropDefault::Int(u64::MAX),
        false,
        false,
        PROP_TYPE_FS,
        false,
    ),
    prop(
        "snapshot_limit",
        DslPropKind::Int,
        DslPropDefault::Int(u64::MAX),
        false,
        false,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "filesystem_count",
        DslPropKind::Int,
        DslPropDefault::Int(u64::MAX),
        true,
        false,
        PROP_TYPE_FS,
        false,
    ),
    prop(
        "snapshot_count",
        DslPropKind::Int,
        DslPropDefault::Int(u64::MAX),
        true,
        false,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "snapdev",
        DslPropKind::Str,
        DslPropDefault::Str("hidden"),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "acltype",
        DslPropKind::Str,
        DslPropDefault::Str("off"),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_SNAP,
        false,
    ),
    // The SELinux context properties (C `DEFAULT` DATASET): all four
    // default `none`.
    prop(
        "context",
        DslPropKind::Str,
        DslPropDefault::Str("none"),
        false,
        false,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "fscontext",
        DslPropKind::Str,
        DslPropDefault::Str("none"),
        false,
        false,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "defcontext",
        DslPropKind::Str,
        DslPropDefault::Str("none"),
        false,
        false,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "rootcontext",
        DslPropKind::Str,
        DslPropDefault::Str("none"),
        false,
        false,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "relatime",
        DslPropKind::Str,
        DslPropDefault::Str("on"),
        false,
        true,
        PROP_TYPE_FS,
        false,
    ),
    prop(
        "redundant_metadata",
        DslPropKind::Str,
        DslPropDefault::Str("all"),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "overlay",
        DslPropKind::Str,
        DslPropDefault::Str("on"),
        false,
        true,
        PROP_TYPE_FS,
        false,
    ),
    // C-probed hidden: queryable individually, absent from `zfs get all`.
    prop(
        "receive_resume_token",
        DslPropKind::Derived,
        DslPropDefault::Str("-"),
        true,
        false,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        true,
    ),
    // C `ONETIME DATASET`: readonly + inheritable, resolved against the
    // encryption root (the MVP reports the default `off`, source `default`).
    prop(
        "encryption",
        DslPropKind::Str,
        DslPropDefault::Str("off"),
        true,
        true,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "keylocation",
        DslPropKind::Str,
        DslPropDefault::Str("none"),
        false,
        false,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    // C `ONETIME_DEFAULT`: readonly, not inheritable.
    prop(
        "keyformat",
        DslPropKind::Str,
        DslPropDefault::Str("none"),
        true,
        false,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "pbkdf2iters",
        DslPropKind::Int,
        DslPropDefault::Int(0),
        true,
        false,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    // C `ZPROP_HIDDEN`: the dataset's wrapped key data (the master + HMAC
    // key bundle under the root key, `keyformat` = raw). Settable only at
    // dataset creation — the value is `DatasetKey::encode_hex`.
    prop(
        "keydata",
        DslPropKind::Str,
        DslPropDefault::Str("none"),
        false,
        false,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        true,
    ),
    prop(
        "special_small_blocks",
        DslPropKind::Int,
        DslPropDefault::Int(0),
        false,
        true,
        PROP_TYPE_FS | PROP_TYPE_VOL,
        false,
    ),
    prop(
        "prefetch",
        DslPropKind::Str,
        DslPropDefault::Str("all"),
        false,
        true,
        PROP_TYPE_DATASET,
        false,
    ),
    prop(
        "direct",
        DslPropKind::Str,
        DslPropDefault::Str("standard"),
        false,
        true,
        PROP_TYPE_FS,
        false,
    ),
    prop(
        "longname",
        DslPropKind::Str,
        DslPropDefault::Str("off"),
        false,
        true,
        PROP_TYPE_FS,
        false,
    ),
    // The default-quota family (C `DEFAULT` FS|SNAP): read from the ZPL
    // master node in C — resolved as the dataset's defaults, source `-`.
    prop(
        "defaultuserquota",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        false,
        false,
        PROP_TYPE_FS | PROP_TYPE_SNAP,
        false,
    ),
    prop(
        "defaultgroupquota",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        false,
        false,
        PROP_TYPE_FS | PROP_TYPE_SNAP,
        false,
    ),
    prop(
        "defaultprojectquota",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        false,
        false,
        PROP_TYPE_FS | PROP_TYPE_SNAP,
        false,
    ),
    prop(
        "defaultuserobjquota",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        false,
        false,
        PROP_TYPE_FS | PROP_TYPE_SNAP,
        false,
    ),
    prop(
        "defaultgroupobjquota",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        false,
        false,
        PROP_TYPE_FS | PROP_TYPE_SNAP,
        false,
    ),
    prop(
        "defaultprojectobjquota",
        DslPropKind::Derived,
        DslPropDefault::Int(0),
        false,
        false,
        PROP_TYPE_FS | PROP_TYPE_SNAP,
        false,
    ),
];

/// Look up a known property descriptor (C `dsl_prop_get`'s registry lookup),
/// or `None` for an unknown name.
#[must_use]
pub fn prop_desc(name: &str) -> Option<&'static DslPropDesc> {
    KNOWN_PROPS.iter().find(|d| d.name == name)
}

/// Whether `name` is a known property (C `dsl_prop_known`).
#[must_use]
pub fn prop_known(name: &str) -> bool {
    prop_desc(name).is_some()
}

/// Whether `name` is a derived (computed) property.
#[must_use]
pub fn prop_is_derived(name: &str) -> bool {
    matches!(prop_desc(name), Some(d) if d.kind == DslPropKind::Derived)
}

/// The maximum user-property name length (C `ZAP_MAXNAMELEN`,
/// `include/sys/fs/zfs.h:84`).
pub const USERPROP_MAXLEN: usize = 256;

/// C `zprop_valid_char` (zprop_common.c:420): a user-property name character
/// — lowercase alphanumerics plus `-`, `_`, `.`, `:`.
fn zprop_valid_char(c: u8) -> bool {
    (b'a'..=b'z').contains(&c)
        || (b'0'..=b'9').contains(&c)
        || matches!(c, b'-' | b'_' | b'.' | b':')
}

/// C `zfs_prop_user` (zfs_prop.c:833): a valid user-defined property name —
/// every character is [`zprop_valid_char`] **and** at least one `:` is
/// present (an empty name is invalid).  This is the discriminator C's
/// `zfs_valid_proplist` / `zfs_prop_inherit` use to route a name down the
/// user-property branch instead of the registry gate.
#[must_use]
pub fn user_prop_valid(name: &str) -> bool {
    let mut found_sep = false;
    for c in name.bytes() {
        if !zprop_valid_char(c) {
            return false;
        }
        if c == b':' {
            found_sep = true;
        }
    }
    found_sep
}

/// Whether `name` exceeds the user-property name limit (C
/// `zfs_valid_proplist`'s `strlen(name) >= ZAP_MAXNAMELEN`).
#[must_use]
pub fn user_prop_too_long(name: &str) -> bool {
    name.len() >= USERPROP_MAXLEN
}

/// C `ZPROP_RECVD_SUFFIX` — the suffix of a received-value record
/// (`<name>$recvd`).
pub const RECVD_SUFFIX: &str = "$recvd";
/// C `ZPROP_INHERIT_SUFFIX` — the suffix of the explicit-inherit marker
/// record (`<name>$inherit`); its presence blocks the received fallback.
pub const INHERIT_SUFFIX: &str = "$inherit";
/// C `ZPROP_IUV_SUFFIX` — the suffix of the "Ignore Unknown Values"
/// fallback record (`<name>$iuv`): C's `dsl_prop_set_iuv` parks a newer
/// value there (writing the property's *default* under the base name) so
/// older ZFS versions fall back to the default they understand.
pub const IUV_SUFFIX: &str = "$iuv";
/// C `ZPROP_HAS_RECVD` — the sentinel record marking that the dataset has
/// received properties (C `SPA_VERSION_RECVD_PROPS` and later).
pub const HAS_RECVD: &str = "$hasrecvd";

// ─────────────────────────────────────────────────────────────────────
// DslProps — the per-dataset property map
// ─────────────────────────────────────────────────────────────────────

/// The per-dataset property map (C `dd->dd_props`): the properties that
/// deviate from the default, each with a value and a source.
#[derive(Debug, Clone, Default)]
pub struct DslProps {
    /// `name → record` (ordered).
    map: BTreeMap<String, DslPropRecord>,
}

impl DslProps {
    /// An empty property map (all defaults).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The number of stored (non-default) records.
    #[must_use]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether there are no stored records.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// The record for `name`, if stored (C `dsl_prop_record_find`).
    #[must_use]
    pub fn record(&self, name: &str) -> Option<&DslPropRecord> {
        self.map.get(name)
    }

    /// The user property names stored on this dataset (the `zfs_prop_user`
    /// entries of the map), in name order — the sentinel records
    /// (`$inherit` / `$recvd` / `$hasrecvd`) are excluded.
    #[must_use]
    pub fn user_prop_names(&self) -> impl Iterator<Item = &str> {
        self.map
            .keys()
            .filter(|n| user_prop_valid(n))
            .map(String::as_str)
    }

    /// `dsl_prop_get` — resolve `name` to its value: the stored record, else
    /// the registry default (derived properties are resolved by the dataset,
    /// not here).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if `name` is not a known property.
    pub fn get(&self, name: &str) -> OxideResult<DslPropValue> {
        if let Some(rec) = self.map.get(name) {
            return Ok(rec.value.clone());
        }
        // C `dsl_prop_get_ds_impl`: with no local value and no explicit
        // inherit marker, the received value (`<name>$recvd`) is the
        // effective value.
        if !self.map.contains_key(&format!("{name}{INHERIT_SUFFIX}")) {
            if let Some(rec) = self.map.get(&format!("{name}{RECVD_SUFFIX}")) {
                return Ok(rec.value.clone());
            }
        }
        match prop_desc(name) {
            Some(desc) => Ok(desc.default.to_value()),
            None => Err(Error::NotFound),
        }
    }

    /// `dsl_prop_get_integer` — resolve `name` to an integer, or an error if
    /// it is not an integer property.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — unknown property;
    /// - [`Error::InvalidArgument`] — not an integer property.
    pub fn get_integer(&self, name: &str) -> OxideResult<u64> {
        match self.get(name)? {
            DslPropValue::Int(v) => Ok(v),
            DslPropValue::Str(_) => Err(Error::InvalidArgument),
        }
    }

    /// `dsl_prop_set_iuv` — set `name` to `value` locally.
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — unknown property;
    /// - [`Error::InvalidArgument`] — derived property, or a value of the
    ///   wrong type for the property.
    pub fn set(&mut self, name: &str, value: DslPropValue) -> OxideResult<()> {
        match prop_desc(name) {
            Some(desc) => {
                if desc.kind == DslPropKind::Derived {
                    return Err(Error::InvalidArgument);
                }
                if !value_matches_kind(&value, desc.kind) {
                    return Err(Error::InvalidArgument);
                }
            }
            None if user_prop_valid(name) => {
                // C `zfs_valid_proplist`'s user-property branch: a string
                // value, stored `local` (the name-length gate lives in the
                // CLI layer, C's `strlen >= ZAP_MAXNAMELEN` check).
                if !matches!(value, DslPropValue::Str(_)) {
                    return Err(Error::InvalidArgument);
                }
            }
            None => return Err(Error::NotFound),
        }
        self.map.insert(
            name.to_string(),
            DslPropRecord {
                value,
                source: DslPropSource::Local,
            },
        );
        // C `dsl_prop_set_impl` `ZPROP_SRC_LOCAL`: a local setting clears the
        // explicit-inherit marker.
        self.map.remove(&format!("{name}{INHERIT_SUFFIX}"));
        Ok(())
    }

    /// `dsl_prop_inherit` — clear any local/temp value so `name` resolves to
    /// the inherited (parent / default) value.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if `name` is not a known (stored) property.
    pub fn inherit(&mut self, name: &str) -> OxideResult<()> {
        match prop_desc(name) {
            None if user_prop_valid(name) => {
                // C `zfs inherit <userprop>` → `zfs_prop_inherit`'s user-prop
                // branch → `ZFS_IOC_INHERIT_PROP`: drop the local user-property
                // value (no `$inherit` marker; user props have no received
                // value in the MVP).
                self.map.remove(name);
            }
            Some(desc) => {
                if desc.kind == DslPropKind::Derived {
                    return Err(Error::InvalidArgument);
                }
                // Drop the local record; the value now resolves to the default
                // (the MVP has no parent to inherit from at the DSL layer).
                self.map.remove(name);
                // C `dsl_prop_set_impl` `ZPROP_SRC_INHERITED`: once the dataset
                // has received properties, the explicit-inherit marker
                // (`<name>$inherit`) blocks the received-value fallback.
                if self.hasrecvd() {
                    self.map.insert(
                        format!("{name}{INHERIT_SUFFIX}"),
                        DslPropRecord {
                            value: DslPropValue::Int(0),
                            source: DslPropSource::Inherited,
                        },
                    );
                } else {
                    self.map.remove(&format!("{name}{INHERIT_SUFFIX}"));
                }
            }
            None => return Err(Error::NotFound),
        }
        Ok(())
    }

    /// `zfs inherit -S` — C `dsl_prop_set_impl` `ZPROP_SRC_NONE`
    /// (dsl_prop.c): drop the local value AND the explicit-inherit marker so
    /// `name` resolves to the **received** value (kept — that is the point
    /// of the revert), or to the default when nothing was received.
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if `name` is not a known (stored) property.
    pub fn inherit_received(&mut self, name: &str) -> OxideResult<()> {
        match prop_desc(name) {
            None if user_prop_valid(name) => {
                // C `zfs inherit -S <userprop>`: drop the local user-property
                // value (no `$inherit` marker, no received value in the MVP).
                self.map.remove(name);
            }
            Some(desc) => {
                if desc.kind == DslPropKind::Derived {
                    return Err(Error::InvalidArgument);
                }
                self.map.remove(name);
                self.map.remove(&format!("{name}{INHERIT_SUFFIX}"));
            }
            None => return Err(Error::NotFound),
        }
        Ok(())
    }

    /// Insert one raw record with an explicit source (the C-import seam:
    /// loading a C props-ZAP entry — a local `<name>` record, a received
    /// `<name>$recvd` record, the explicit-inherit marker `<name>$inherit`,
    /// the `$hasrecvd` sentinel, or a user property — into the map as-is;
    /// no registry gate, no marker clearing).
    pub fn insert_record(&mut self, name: &str, value: DslPropValue, source: DslPropSource) {
        self.map
            .insert(name.to_string(), DslPropRecord { value, source });
    }

    /// `dsl_prop_predict` — the value a child dataset would see for `name`
    /// (the current value, marked `inherited`).
    ///
    /// # Errors
    ///
    /// [`Error::NotFound`] if `name` is not a known property.
    pub fn predict(&self, name: &str) -> OxideResult<(DslPropValue, DslPropSource)> {
        let value = self.get(name)?;
        Ok((value, DslPropSource::Inherited))
    }

    /// `dsl_prop_get_all` — every known property with its resolved value and
    /// source (derived properties are filled in by the dataset).
    #[must_use]
    pub fn get_all(&self) -> Vec<(String, DslPropValue, DslPropSource)> {
        let mut out = Vec::with_capacity(KNOWN_PROPS.len());
        for desc in KNOWN_PROPS {
            let (value, source) = match self.map.get(desc.name) {
                Some(rec) => (rec.value.clone(), rec.source),
                None if self
                    .map
                    .contains_key(&format!("{}{INHERIT_SUFFIX}", desc.name)) =>
                {
                    (desc.default.to_value(), DslPropSource::Default)
                }
                None => match self.map.get(&format!("{}{RECVD_SUFFIX}", desc.name)) {
                    Some(rec) => (rec.value.clone(), rec.source),
                    None => (desc.default.to_value(), DslPropSource::Default),
                },
            };
            out.push((desc.name.to_string(), value, source));
        }
        out
    }

    // -- the received-property family (K6-9; C dsl_prop_get_received / --
    // -- dsl_prop_set_hasrecvd / dsl_prop_unset_hasrecvd) ------------------

    /// The stored received value for `name` (the `<name>$recvd` record), if
    /// any.
    #[must_use]
    pub fn received(&self, name: &str) -> Option<&DslPropValue> {
        self.map
            .get(&format!("{name}{RECVD_SUFFIX}"))
            .map(|r| &r.value)
    }

    /// `dsl_prop_set_int(..., ZPROP_SRC_RECEIVED, ...)` — set the received
    /// value for `name` (the `<name>$recvd` record), leaving any local
    /// setting in place (a local record keeps winning over the received one).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — unknown property;
    /// - [`Error::InvalidArgument`] — derived property, or a value of the
    ///   wrong type for the property.
    pub fn set_received(&mut self, name: &str, value: DslPropValue) -> OxideResult<()> {
        let desc = prop_desc(name).ok_or(Error::NotFound)?;
        if desc.kind == DslPropKind::Derived {
            return Err(Error::InvalidArgument);
        }
        if !value_matches_kind(&value, desc.kind) {
            return Err(Error::InvalidArgument);
        }
        self.map.insert(
            format!("{name}{RECVD_SUFFIX}"),
            DslPropRecord {
                value,
                source: DslPropSource::Received,
            },
        );
        Ok(())
    }

    /// `dsl_prop_set_int(..., ZPROP_SRC_NONE | ZPROP_SRC_RECEIVED, ...)` —
    /// clear the received value for `name` (a local setting, if any, remains
    /// the effective value).
    ///
    /// # Errors
    ///
    /// - [`Error::NotFound`] — unknown property;
    /// - [`Error::InvalidArgument`] — derived property.
    pub fn clear_received(&mut self, name: &str) -> OxideResult<()> {
        let desc = prop_desc(name).ok_or(Error::NotFound)?;
        if desc.kind == DslPropKind::Derived {
            return Err(Error::InvalidArgument);
        }
        self.map.remove(&format!("{name}{RECVD_SUFFIX}"));
        Ok(())
    }

    /// `dsl_prop_get_hasrecvd` — whether the dataset has received properties
    /// (C `SPA_VERSION_RECVD_PROPS` and later): the `$hasrecvd` sentinel is
    /// present.
    #[must_use]
    pub fn hasrecvd(&self) -> bool {
        self.map.contains_key(HAS_RECVD)
    }

    /// `dsl_prop_set_hasrecvd` — idempotently set the `$hasrecvd` sentinel
    /// (C: call after a successful `zfs receive` with properties).
    pub fn set_hasrecvd(&mut self) {
        if !self.hasrecvd() {
            self.map.insert(
                HAS_RECVD.to_string(),
                DslPropRecord {
                    value: DslPropValue::Int(0),
                    source: DslPropSource::Local,
                },
            );
        }
    }

    /// `dsl_prop_unset_hasrecvd` — drop the `$hasrecvd` sentinel (C: the
    /// first-receive rollback path).
    pub fn unset_hasrecvd(&mut self) {
        self.map.remove(HAS_RECVD);
    }

    /// `dsl_prop_get_received` — the dataset's received properties.
    ///
    /// With the `$hasrecvd` sentinel set, the entries with a received value
    /// are returned (each marked [`DslPropSource::Received`]), skipping the
    /// properties that are locally overridden or explicitly inherited (C
    /// `DSL_PROP_GET_RECEIVED`). With it unset, the stored local properties
    /// are returned (C `DSL_PROP_GET_LOCAL`) — no defaults are filled in.
    #[must_use]
    pub fn get_received(&self) -> Vec<(String, DslPropValue, DslPropSource)> {
        let mut out = Vec::new();
        for desc in KNOWN_PROPS {
            if self.hasrecvd() {
                if let Some(rec) = self.map.get(&format!("{}{RECVD_SUFFIX}", desc.name)) {
                    let local = self.map.contains_key(desc.name);
                    let inherited = self
                        .map
                        .contains_key(&format!("{}{INHERIT_SUFFIX}", desc.name));
                    if !local && !inherited {
                        out.push((desc.name.to_string(), rec.value.clone(), rec.source));
                    }
                }
            } else if let Some(rec) = self.map.get(desc.name) {
                out.push((desc.name.to_string(), rec.value.clone(), rec.source));
            }
        }
        out
    }

    // -- persistence (a dataset block-0 section) ---------------------------

    /// Serialize to a length-prefixed little-endian blob.
    #[must_use]
    pub fn serialize(&self) -> Vec<u8> {
        let mut v: Vec<u8> = Vec::with_capacity(4 + self.map.len() * 40);
        v.extend_from_slice(&(self.map.len() as u32).to_le_bytes());
        for (name, rec) in &self.map {
            let nb = name.as_bytes();
            v.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            v.extend_from_slice(nb);
            match &rec.value {
                DslPropValue::Int(val) => {
                    v.push(0);
                    v.extend_from_slice(&val.to_le_bytes());
                }
                DslPropValue::Str(s) => {
                    v.push(1);
                    let sb = s.as_bytes();
                    v.extend_from_slice(&(sb.len() as u16).to_le_bytes());
                    v.extend_from_slice(sb);
                }
            }
            v.push(match rec.source {
                DslPropSource::Default => 0,
                DslPropSource::Local => 1,
                DslPropSource::Inherited => 2,
                DslPropSource::Temp => 3,
                DslPropSource::Received => 4,
            });
        }
        v
    }

    /// Reconstruct from a [`Self::serialize`] blob.
    ///
    /// # Errors
    ///
    /// [`Error::Corrupt`] on a truncated blob.
    pub fn deserialize(bytes: &[u8]) -> OxideResult<Self> {
        let mut r = Reader::new(bytes)?;
        let count = r.u32()? as usize;
        let mut map = BTreeMap::new();
        for _ in 0..count {
            let name = r.string()?;
            let (value, source) = {
                let tag = r.u8()?;
                let value = match tag {
                    0 => DslPropValue::Int(r.u64()?),
                    1 => DslPropValue::Str(r.string()?),
                    _ => return Err(Error::Corrupt),
                };
                let source = match r.u8()? {
                    0 => DslPropSource::Default,
                    1 => DslPropSource::Local,
                    2 => DslPropSource::Inherited,
                    3 => DslPropSource::Temp,
                    4 => DslPropSource::Received,
                    _ => return Err(Error::Corrupt),
                };
                (value, source)
            };
            map.insert(name, DslPropRecord { value, source });
        }
        Ok(Self { map })
    }
}

/// Whether `value` matches `kind` (type check for `set`).
fn value_matches_kind(value: &DslPropValue, kind: DslPropKind) -> bool {
    match (value, kind) {
        (DslPropValue::Int(_), DslPropKind::Int) => true,
        (DslPropValue::Str(_), DslPropKind::Str) => true,
        _ => false,
    }
}

// ─────────────────────────────────────────────────────────────────────
// Pool-level set / get (C `zfs set` / `zfs get` over `dsl_prop_set` /
// `dsl_prop_get`)
// ─────────────────────────────────────────────────────────────────────

/// Validate a `set` (C `dsl_prop_set`'s gates, the `zfs set` write path): the
/// property must be known (C `dsl_prop_get`'s registry lookup), non-derived
/// (C `ZPROP_IS_RDONLY`), non-readonly (C `zfs_prop_readonly` — `ONETIME`
/// / `ONETIME_DEFAULT` / `READONLY` registrations reject a `zfs set`), and
/// carry a value of the registry's type.
///
/// # Errors
///
/// - [`Error::NotFound`] — `name` is not a known property;
/// - [`Error::InvalidArgument`] — `name` is derived or readonly, or `value`
///   is the wrong type for the property.
fn validate_set(name: &str, value: &DslPropValue) -> OxideResult<()> {
    match prop_desc(name) {
        Some(desc) => {
            if desc.kind == DslPropKind::Derived || desc.readonly {
                return Err(Error::InvalidArgument);
            }
            if !value_matches_kind(value, desc.kind) {
                return Err(Error::InvalidArgument);
            }
        }
        None if user_prop_valid(name) => {
            // C `zfs_valid_proplist`'s user-property branch: a string value.
            if !matches!(value, DslPropValue::Str(_)) {
                return Err(Error::InvalidArgument);
            }
        }
        None => return Err(Error::NotFound),
    }
    Ok(())
}

/// Validate an `inherit` (C `zfs inherit`'s gate, the `dsl_prop_set`
/// write path): the property must be known (C `dsl_prop_get`'s registry
/// lookup) and non-derived (C `ZPROP_IS_RDONLY`) — no value is involved.
///
/// # Errors
///
/// - [`Error::NotFound`] — `name` is not a known property;
/// - [`Error::InvalidArgument`] — `name` is derived (read-only).
fn validate_inherit(name: &str) -> OxideResult<()> {
    match prop_desc(name) {
        Some(desc) => {
            if desc.kind == DslPropKind::Derived {
                return Err(Error::InvalidArgument);
            }
        }
        // C `zfs inherit <userprop>` (`zfs_prop_inherit`'s user-prop branch):
        // no value is involved and there is no type gate, so a valid
        // user-property name passes (a local record, if any, is dropped).
        None if user_prop_valid(name) => {}
        None => return Err(Error::NotFound),
    }
    Ok(())
}

/// The props-ZAP write source (C `dsl_prop_set_sync_impl`'s
/// `zprop_source_t` argument, dsl_prop.c:726, in the three forms that reach
/// the ZAP): `zfs set` (C `ZPROP_SRC_LOCAL`), `zfs inherit`
/// (C `ZPROP_SRC_INHERITED`), and `zfs inherit -S` (C `ZPROP_SRC_NONE`,
/// the revert-to-received form).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PropZapSource {
    /// C `ZPROP_SRC_LOCAL` — `zfs set <prop>=<value>` (the value is the
    /// record written under `<prop>`).
    Local,
    /// C `ZPROP_SRC_INHERITED` — `zfs inherit <prop>` (no value; the local
    /// record is dropped, the explicit-inherit marker installed when the
    /// dataset has received properties).
    Inherited,
    /// C `ZPROP_SRC_NONE` — `zfs inherit -S <prop>` (no value; the local
    /// record and the explicit-inherit marker are both dropped, so the
    /// received value, if any, is effective again).
    None,
}

/// `zfs set <prop>=<value> <ds>` — set a stored property locally on the
/// dataset `dsobj` (C `dsl_prop_set`, dsl_prop.c — the `zfs set` write path).
///
/// Runs as a sync task (C `dsl_sync_task`): the check phase validates the
/// property exists, is non-derived, and carries a value of the registry's
/// type (the [`DslProps::set`] gates); the sync phase applies it, writes the
/// record to the props ZAP (C `dsl_prop_set_sync_impl`'s `ZPROP_SRC_LOCAL`
/// half — the ZAP is the persistence seam; the dnode bonus carries only the
/// ZAP id), and persists the dataset record.
///
/// # Errors
///
/// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
/// - [`Error::NotFound`] — `name` is not a known property;
/// - [`Error::InvalidArgument`] — `name` is derived (read-only), or `value`
///   is the wrong type for the property.
pub fn prop_set(
    pool: &mut DslPool,
    dsobj: u64,
    name: &str,
    value: DslPropValue,
    txg: Txg,
) -> OxideResult<()> {
    pool.sync_task(
        txg,
        move |pool, (name, value): (String, DslPropValue)| {
            // The dataset must exist (C `dsl_prop_set` runs on a resolved
            // `dsl_dataset_t *`); then the registry / type gate.
            pool.dataset(dsobj).ok_or(Error::DatasetNotFound)?;
            validate_set(&name, &value)
        },
        move |pool, (name, value): (String, DslPropValue), txg| {
            pool.dataset_mut(dsobj)
                .expect("dataset exists (checked)")
                .props
                .set(&name, value.clone())
                .expect("validated in the check phase");
            // C `dsl_prop_set_sync_impl`'s ZAP half — without it the in-memory
            // change is lost on reopen (the O9 D2 persistence gap).
            pool.write_prop_zap(dsobj, &name, PropZapSource::Local, Some(value), txg)?;
            pool.write_dataset(dsobj, txg)
        },
        (name.to_string(), value),
        true,
    )
}

/// `zfs inherit <prop> <ds>` — clear the local value so `name` resolves to
/// the inherited (parent / default) value (C `dsl_prop_set_impl`
/// `ZPROP_SRC_INHERITED`, dsl_prop.c:721): drop the `<name>` record; when the
/// dataset has received properties, install the explicit-inherit marker
/// (`<name>$inherit`) that blocks the received fallback (C sets the marker
/// only when `hasrecvd`).
///
/// Runs as a sync task like [`prop_set`]: the check phase validates the
/// dataset exists and the property is a known non-derived one; the sync phase
/// applies the [`DslProps::inherit`] effect, writes C
/// `dsl_prop_set_sync_impl`'s `ZPROP_SRC_INHERITED` ZAP half, and persists
/// the dataset record.
///
/// # Errors
///
/// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
/// - [`Error::NotFound`] — `name` is not a known property;
/// - [`Error::InvalidArgument`] — `name` is derived (read-only).
pub fn prop_inherit(pool: &mut DslPool, dsobj: u64, name: &str, txg: Txg) -> OxideResult<()> {
    let name = name.to_string();
    pool.sync_task(
        txg,
        move |pool, name: String| {
            pool.dataset(dsobj).ok_or(Error::DatasetNotFound)?;
            validate_inherit(&name)
        },
        move |pool, name: String, txg| {
            pool.dataset_mut(dsobj)
                .expect("dataset exists (checked)")
                .props
                .inherit(&name)
                .expect("validated in the check phase");
            // C `dsl_prop_set_sync_impl`'s `ZPROP_SRC_INHERITED` ZAP half.
            pool.write_prop_zap(dsobj, &name, PropZapSource::Inherited, None, txg)?;
            pool.write_dataset(dsobj, txg)
        },
        name,
        true,
    )
}

/// `zfs inherit -S <prop> <ds>` — C `dsl_prop_set_impl` `ZPROP_SRC_NONE`
/// (dsl_prop.c:721): drop the local value **and** the explicit-inherit marker
/// so `name` reverts to the **received** value (kept — that is the point of
/// the revert), or to the default when nothing was received.
///
/// Runs as a sync task like [`prop_set`]: the check phase validates the
/// dataset exists and the property is a known non-derived one; the sync phase
/// applies the [`DslProps::inherit_received`] effect, writes C
/// `dsl_prop_set_sync_impl`'s `ZPROP_SRC_NONE` ZAP half, and persists the
/// dataset record.
///
/// # Errors
///
/// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
/// - [`Error::NotFound`] — `name` is not a known property;
/// - [`Error::InvalidArgument`] — `name` is derived (read-only).
pub fn prop_inherit_received(
    pool: &mut DslPool,
    dsobj: u64,
    name: &str,
    txg: Txg,
) -> OxideResult<()> {
    let name = name.to_string();
    pool.sync_task(
        txg,
        move |pool, name: String| {
            pool.dataset(dsobj).ok_or(Error::DatasetNotFound)?;
            validate_inherit(&name)
        },
        move |pool, name: String, txg| {
            pool.dataset_mut(dsobj)
                .expect("dataset exists (checked)")
                .props
                .inherit_received(&name)
                .expect("validated in the check phase");
            // C `dsl_prop_set_sync_impl`'s `ZPROP_SRC_NONE` ZAP half.
            pool.write_prop_zap(dsobj, &name, PropZapSource::None, None, txg)?;
            pool.write_dataset(dsobj, txg)
        },
        name,
        true,
    )
}

/// `zfs set reservation=<size> <ds>` — set the dataset's `reservation`
/// (C `dsl_dataset_set_reservation`, dsl_dataset.c): the guaranteed minimum
/// the pool keeps free for the dataset. The check phase is C's gate — the
/// new value must fit the pool's available space (the dataset's *old*
/// reservation is already charged, so a raise only needs the delta),
/// otherwise the C ENOSPC (CLI wording `size is greater than available
/// space`). `0` (the C `none`) releases the hold.
///
/// The sync phase is C `dsl_dir_set_reservation_sync_impl` (dsl_dir.c:1853):
/// the value is mirrored into the dir record (`dd_reserved`, which the
/// `available` display's headroom walk reads), and the delta
/// `MAX(used, new) - MAX(used, old)` is rolled up into the parent dir's
/// used space (class `DD_USED_CHILD_RSRV`, propagating up the chain — a
/// child reservation shows up in the parent's `zfs list USED`).
///
/// Runs as a sync task like [`prop_set`]; the value lands in the same
/// persisted property map (source `local`).
///
/// # Errors
///
/// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
/// - [`Error::NoSpaceLeft`] — `value` exceeds the pool's available space.
pub fn prop_set_reservation(
    pool: &mut DslPool,
    dsobj: u64,
    value: u64,
    txg: Txg,
) -> OxideResult<()> {
    pool.sync_task(
        txg,
        move |pool, value: u64| {
            pool.dataset(dsobj).ok_or(Error::DatasetNotFound)?;
            // The registry / type gate (`reservation` is a stored Int).
            validate_set("reservation", &DslPropValue::Int(value))?;
            // C `dsl_dataset_set_reservation`: `value >
            // dsl_pool_space_available(pool)` is ENOSPC (the old hold is
            // already subtracted, so a raise only needs the delta).
            if value > pool.space_available() {
                return Err(Error::NoSpaceLeft);
            }
            Ok(())
        },
        move |pool, value: u64, txg| {
            // The old hold (for the C rollup delta below).
            let old = pool
                .dataset(dsobj)
                .and_then(|d| d.props.get("reservation").ok())
                .and_then(|v| match v {
                    DslPropValue::Int(i) => Some(i),
                    _ => None,
                })
                .unwrap_or(0);
            pool.dataset_mut(dsobj)
                .expect("dataset exists (checked)")
                .props
                .set("reservation", DslPropValue::Int(value))
                .expect("validated in the check phase");
            // C `dsl_prop_set_sync_impl`'s ZAP half (the value record).
            pool.write_prop_zap(
                dsobj,
                "reservation",
                PropZapSource::Local,
                Some(DslPropValue::Int(value)),
                txg,
            )?;
            // C `dsl_dir_set_reservation_sync_impl`: mirror the hold into
            // `dd_reserved` and roll the delta up into the parent (C
            // `dsl_dir_diduse_space_impl`, class `DD_USED_CHILD_RSRV`).
            let parent_dsobj = pool
                .dataset(dsobj)
                .and_then(|d| pool.parent_dataset_of(d).map(|p| p.dsobj));
            if let Some(ds) = pool.dataset_mut(dsobj) {
                let used = i128::from(ds.dd.dd_used_bytes);
                ds.dd.dd_reserved = value;
                if let Some(parent) = parent_dsobj {
                    let delta = used.max(i128::from(value)) - used.max(i128::from(old));
                    pool.dir_diduse_space(parent, DD_USED_CHILD_RSRV, delta as i64);
                }
            }
            // Persist the set record and the rolled-up ancestor dir(s).
            pool.write_dataset(dsobj, txg)?;
            for obj in pool.dataset_chain(dsobj).iter().skip(1) {
                pool.write_dataset(*obj, txg)?;
            }
            Ok(())
        },
        value,
        true,
    )
}

/// `zfs set refreservation=<size> <ds>` — set the dataset's `refreservation`
/// (C `dsl_dataset_set_refreservation`, dsl_dataset.c): the guaranteed
/// minimum the pool keeps free for the dataset's *own* (referenced) space,
/// the sibling of [`prop_set_reservation`] (that one is C
/// `dsl_dir_set_reservation`, the directory reservation). The check phase is
/// the same C gate — the new value must fit the pool's available space —
/// otherwise the C ENOSPC (CLI wording `size is greater than available
/// space`). `0` (the C `none`) releases the hold; unlike `quota` / `refquota`,
/// a literal `0` is accepted (C's value-decode `none`-only gate does not
/// cover `refreservation`).
///
/// The sync phase is C `dsl_dataset_set_refreservation_sync_impl`
/// (dsl_dataset.c:4598): the delta `MAX(0, new - unique) - MAX(0, old -
/// unique)` is rolled into the dataset's *own* dir used space (class
/// `DD_USED_REFRSRV`, propagating up the chain) — so the hold shows up in
/// the dataset's `zfs list USED` (`usedrefreserv`) and the `available`
/// display gives its excess over the used space back as headroom (C
/// `dsl_get_available`), netting to an *unchanged* available when no
/// `refquota` caps it.
///
/// Runs as a sync task like [`prop_set`]; the value lands in the same
/// persisted property map (source `local`).
///
/// # Errors
///
/// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
/// - [`Error::NoSpaceLeft`] — `value` exceeds the pool's available space.
pub fn prop_set_refreservation(
    pool: &mut DslPool,
    dsobj: u64,
    value: u64,
    txg: Txg,
) -> OxideResult<()> {
    pool.sync_task(
        txg,
        move |pool, value: u64| {
            pool.dataset(dsobj).ok_or(Error::DatasetNotFound)?;
            // The registry / type gate (`refreservation` is a stored Int).
            validate_set("refreservation", &DslPropValue::Int(value))?;
            // C `dsl_dataset_set_refreservation`: `value >
            // dsl_pool_space_available(pool)` is ENOSPC (the old hold is
            // already subtracted, so a raise only needs the delta).
            if value > pool.space_available() {
                return Err(Error::NoSpaceLeft);
            }
            Ok(())
        },
        move |pool, value: u64, txg| {
            // The old hold (for the C rollup delta below).
            let old = pool
                .dataset(dsobj)
                .and_then(|d| d.props.get("refreservation").ok())
                .and_then(|v| match v {
                    DslPropValue::Int(i) => Some(i),
                    _ => None,
                })
                .unwrap_or(0);
            pool.dataset_mut(dsobj)
                .expect("dataset exists (checked)")
                .props
                .set("refreservation", DslPropValue::Int(value))
                .expect("validated in the check phase");
            // C `dsl_prop_set_sync_impl`'s ZAP half (the value record).
            pool.write_prop_zap(
                dsobj,
                "refreservation",
                PropZapSource::Local,
                Some(DslPropValue::Int(value)),
                txg,
            )?;
            // C `dsl_dataset_set_refreservation_sync_impl`: roll the delta
            // into the dataset's own dir used (`DD_USED_REFRSRV`),
            // propagating up the chain (C `dsl_dir_diduse_space_impl`).
            let unique = pool
                .dataset(dsobj)
                .map(|d| i128::from(d.ds.ds_referenced_bytes))
                .unwrap_or(0); // MVP proxy for C `ds_unique_bytes`
            let delta = (i128::from(value) - unique).max(0) - (i128::from(old) - unique).max(0);
            pool.dir_diduse_space(dsobj, DD_USED_REFRSRV, delta as i64);
            // Persist the set record and the rolled-up ancestor dir(s).
            pool.write_dataset(dsobj, txg)?;
            for obj in pool.dataset_chain(dsobj).iter().skip(1) {
                pool.write_dataset(*obj, txg)?;
            }
            Ok(())
        },
        value,
        true,
    )
}

/// `zfs get <prop> <ds>` — read a stored (or received) property of `dsobj`
/// (C `dsl_prop_get`, dsl_prop.c).
///
/// # Errors
///
/// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
/// - [`Error::NotFound`] — `name` is not a known property.
pub fn prop_get(pool: &DslPool, dsobj: u64, name: &str) -> OxideResult<DslPropValue> {
    let ds = pool.dataset(dsobj).ok_or(Error::DatasetNotFound)?;
    ds.props.get(name)
}

/// `zfs get all <ds>` — every known property of `dsobj`, with its resolved
/// value and source (C `dsl_prop_get_all`).
///
/// # Errors
///
/// [`Error::DatasetNotFound`] — no dataset with `dsobj`.
pub fn prop_get_all(
    pool: &DslPool,
    dsobj: u64,
) -> OxideResult<Vec<(String, DslPropValue, DslPropSource)>> {
    let ds = pool.dataset(dsobj).ok_or(Error::DatasetNotFound)?;
    Ok(ds.props.get_all())
}

/// Resolve `name` at a single level of the chain (C `dsl_prop_get_dd`'s body
/// for one `dd`): a local record wins; else — when not blocked by the
/// explicit-inherit marker `<name>$inherit` — the received record
/// `<name>$recvd`; else `None` (C `dodefault` / the next ancestor).
#[must_use]
fn level_value(props: &DslProps, name: &str) -> Option<DslPropValue> {
    if let Some(rec) = props.record(name) {
        return Some(rec.value.clone());
    }
    if props.record(&format!("{name}{INHERIT_SUFFIX}")).is_none() {
        if let Some(rec) = props.record(&format!("{name}{RECVD_SUFFIX}")) {
            return Some(rec.value.clone());
        }
    }
    None
}

/// Resolve `name` for `dsobj` through the inheritance chain (C
/// `dsl_prop_get_ds` + `dsl_prop_get_dd`, dsl_prop.c):
///
/// - the **target**'s own records — a local record is [`DslPropSource::Local`],
///   else (no `<name>$inherit` marker) the received record is
///   [`DslPropSource::Received`];
/// - an **ancestor**'s local or received record — [`DslPropSource::Inherited`]
///   with the ancestor's name as the origin (C `ZPROP_SRC_INHERITED`);
/// - otherwise the registry default ([`DslPropSource::Default`]).
///
/// The parent chain is walked only for an **inheritable** property (C
/// `zfs_prop_inheritable`) on a **non-snapshot** target — a non-inheritable
/// property breaks at the first non-target level (C's `ENOENT` → default), and
/// a snapshot resolves self-only (C type-gates the property there and reports
/// `-`/`-`; the MVP keeps the target's own records and the default).
///
/// # Errors
///
/// - [`Error::NotFound`] — `name` is not a known property;
/// - [`Error::InvalidArgument`] — `name` is derived (C resolves derived
///   properties from the dataset, not the chain);
/// - [`Error::DatasetNotFound`] — no dataset with `dsobj`.
pub fn prop_resolve_chain(
    pool: &DslPool,
    dsobj: u64,
    name: &str,
) -> OxideResult<(DslPropValue, DslPropSource, Option<String>)> {
    let desc = prop_desc(name).ok_or(Error::NotFound)?;
    if desc.kind == DslPropKind::Derived {
        return Err(Error::InvalidArgument);
    }
    let target = pool.dataset(dsobj).ok_or(Error::DatasetNotFound)?;
    let default = desc.default.to_value();

    // The target level (C `dsl_prop_get_ds` / the first `dsl_prop_get_dd`
    // iteration): local → (no inherit marker) received.
    if let Some(value) = level_value(&target.props, name) {
        let source = if target.props.record(name).is_some() {
            DslPropSource::Local
        } else {
            DslPropSource::Received
        };
        return Ok((value, source, None));
    }

    // Beyond the target: inheritable + non-snapshot only (see above).
    if !desc.inheritable || target.name.contains('@') {
        return Ok((default, DslPropSource::Default, None));
    }
    for obj in pool.dataset_chain(dsobj) {
        if obj == dsobj {
            continue; // the target was already resolved above
        }
        let Some(ancestor) = pool.dataset(obj) else {
            continue;
        };
        if let Some(value) = level_value(&ancestor.props, name) {
            return Ok((value, DslPropSource::Inherited, Some(ancestor.name.clone())));
        }
    }
    Ok((default, DslPropSource::Default, None))
}

/// Resolve `name` for `dsobj` through the **user-property** chain (C
/// `dsl_prop_get` for a `zfs_prop_user` name): the target's own record is
/// [`DslPropSource::Local`], an ancestor's record — walking up **to the
/// pool root** (C walks the `spa` level too: a pool-set user property reads
/// `inherited from <pool>`) — is [`DslPropSource::Inherited`] with the
/// ancestor's name as the origin, and a name absent from the whole chain is
/// `None` (a user property has **no** default; C renders the `-`/`-` row).
/// Snapshots join the walk through their head (C-probed: `child@snap` shows
/// the head's value `inherited from <head>`).
///
/// # Errors
///
/// - [`Error::NotFound`] — `name` is not a valid user property;
/// - [`Error::DatasetNotFound`] — no dataset with `dsobj`.
#[must_use]
pub fn user_prop_resolve(
    pool: &DslPool,
    dsobj: u64,
    name: &str,
) -> OxideResult<Option<(DslPropValue, DslPropSource, Option<String>)>> {
    if !user_prop_valid(name) {
        return Err(Error::NotFound);
    }
    let target = pool.dataset(dsobj).ok_or(Error::DatasetNotFound)?;
    if let Some(value) = level_value(&target.props, name) {
        let source = if target.props.record(name).is_some() {
            DslPropSource::Local
        } else {
            DslPropSource::Received
        };
        return Ok(Some((value, source, None)));
    }
    for obj in pool.dataset_chain(dsobj) {
        if obj == dsobj {
            continue; // the target was already resolved above
        }
        let Some(ancestor) = pool.dataset(obj) else {
            continue;
        };
        if let Some(value) = level_value(&ancestor.props, name) {
            return Ok(Some((
                value,
                DslPropSource::Inherited,
                Some(ancestor.name.clone()),
            )));
        }
    }
    Ok(None)
}

/// A bounds-checked little-endian reader over a byte slice.
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> OxideResult<Self> {
        if buf.len() < 4 {
            return Err(Error::Corrupt);
        }
        Ok(Self { buf, pos: 0 })
    }

    fn take(&mut self, n: usize) -> OxideResult<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return Err(Error::Corrupt);
        }
        let out = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    fn u8(&mut self) -> OxideResult<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> OxideResult<u16> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> OxideResult<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn u64(&mut self) -> OxideResult<u64> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn string(&mut self) -> OxideResult<String> {
        let len = self.u16()? as usize;
        let b = self.take(len)?;
        String::from_utf8(b.to_vec()).map_err(|_| Error::Corrupt)
    }
}

#[cfg(test)]
#[cfg(not(feature = "no_std"))]
mod tests {
    use super::*;

    #[test]
    fn registry_covers_the_standard_set() {
        assert!(prop_known("mountpoint"));
        assert!(prop_known("quota"));
        assert!(prop_known("type"));
        assert!(prop_is_derived("type"));
        assert!(prop_is_derived("used"));
        assert!(!prop_is_derived("mountpoint"));
        assert!(!prop_known("no_such_prop"));
        // The K5 clone / snapshot breakdown props (D3): all derived, all
        // zero-default (they resolve from `dd_used_breakdown`, not storage).
        for name in ["usedbysnapshots", "usedbyrefreservation", "usedbychildren"] {
            assert!(prop_known(name), "{name} is a known prop");
            assert!(prop_is_derived(name), "{name} is derived");
            assert_eq!(
                prop_desc(name).expect(name).default.to_value(),
                DslPropValue::Int(0),
                "{name} defaults to 0"
            );
        }
        // The D7 registry (C 2.4.4 Klara): the full 85-entry C `ZFS_PROP_*`
        // set (in C enum order, with the C flag semantics and the Klara
        // defaults), plus `keydata` — the hidden key-persistence property
        // (upstream OpenZFS `ZFS_PROP_KEYDATA`; this Klara fork manages the
        // wrapped key data via the keyring / `KEYSTATUS` rather than exposing
        // it as a property, so OX adds it explicitly to persist the dataset
        // key). Hence 86.
        assert_eq!(
            KNOWN_PROPS.len(),
            86,
            "the D7 registry is the full C set + keydata"
        );
        assert!(
            prop_known("keydata"),
            "keydata is the hidden key-persistence prop"
        );
        assert!(
            prop_desc("keydata").expect("keydata").hidden,
            "keydata is hidden"
        );
        assert_eq!(KNOWN_PROPS[0].name, "type");
        assert_eq!(
            KNOWN_PROPS.last().expect("registry is non-empty").name,
            "defaultprojectobjquota"
        );
        assert!(prop_known("referenced"), "the C name `referenced`");
        assert!(!prop_known("reserved"), "the MVP-only `reserved` is gone");
        // Klara defaults (oracle golden): `on` / `on`.
        assert_eq!(
            prop_desc("checksum").expect("checksum").default,
            DslPropDefault::Str("on")
        );
        assert_eq!(
            prop_desc("compression").expect("compression").default,
            DslPropDefault::Str("on")
        );
        // C flag semantics (verified against the 2.4.4 registration):
        // INHERIT→(ro F, inh T), ONETIME→(T, T), ONETIME_DEFAULT→(T, F),
        // READONLY→(T, F), DEFAULT→(F, F).
        let d = |n: &str| prop_desc(n).expect(n);
        assert!(!d("checksum").readonly, "checksum is settable");
        assert!(d("checksum").inheritable, "checksum is inheritable");
        assert!(d("normalization").readonly, "normalization is readonly");
        assert!(
            d("normalization").inheritable,
            "normalization is inheritable"
        );
        assert!(d("pbkdf2iters").readonly, "pbkdf2iters is readonly");
        assert!(
            !d("pbkdf2iters").inheritable,
            "pbkdf2iters is not inheritable"
        );
        assert!(
            d("filesystem_count").readonly,
            "filesystem_count is readonly"
        );
        assert!(
            !d("filesystem_count").inheritable,
            "filesystem_count is not inheritable"
        );
        assert!(
            !d("filesystem_limit").readonly,
            "filesystem_limit is settable"
        );
        assert!(
            !d("filesystem_limit").inheritable,
            "filesystem_limit is not inheritable"
        );
        // C `zfs get all` on a filesystem excludes hidden and type-invalid
        // entries (`origin`, `receive_resume_token`, `volsize`, ...).
        assert!(d("origin").hidden);
        assert!(d("receive_resume_token").hidden);
        assert!(
            (d("volsize").types & PROP_TYPE_FS) == 0,
            "volsize is not an FS prop"
        );
        // The limit / count family defaults to `UINT64_MAX` (C `none`).
        for name in [
            "filesystem_limit",
            "snapshot_limit",
            "filesystem_count",
            "snapshot_count",
        ] {
            assert_eq!(
                d(name).default.to_value(),
                DslPropValue::Int(u64::MAX),
                "{name} defaults to UINT64_MAX"
            );
        }
        // The resumable-receive token (K6-7b): a derived string property,
        // and C displays `-` when no resume state is stored (C registers
        // the default as NULL, rendered as `-` by `zfs get`).
        assert!(prop_known("receive_resume_token"));
        assert!(prop_is_derived("receive_resume_token"));
        assert_eq!(
            prop_desc("receive_resume_token")
                .expect("receive_resume_token")
                .default
                .to_value(),
            DslPropValue::Str("-".into()),
            "receive_resume_token defaults to -"
        );
    }

    #[test]
    fn get_returns_stored_then_default() {
        let mut p = DslProps::new();
        // Default: C `zfs_prop.c:583` registers the mountpoint default as
        // `"/"` (the altroot-relative root `dsl_get_mountpoint` expands to
        // `<altroot>/<pool>…`), distinct from an explicit `legacy` / `none`.
        assert_eq!(p.get("mountpoint").unwrap(), DslPropValue::Str("/".into()));
        assert_eq!(p.get_integer("recordsize").unwrap(), 128 * 1024);
        // Set.
        p.set("mountpoint", DslPropValue::Str("/data".into()))
            .unwrap();
        p.set("quota", DslPropValue::Int(1024)).unwrap();
        assert_eq!(
            p.get("mountpoint").unwrap(),
            DslPropValue::Str("/data".into())
        );
        assert_eq!(p.get_integer("quota").unwrap(), 1024);
        // Unknown.
        assert_eq!(p.get("nope"), Err(Error::NotFound));
    }

    #[test]
    fn set_rejects_derived_and_wrong_type() {
        let mut p = DslProps::new();
        assert_eq!(
            p.set("used", DslPropValue::Int(5)),
            Err(Error::InvalidArgument)
        );
        assert_eq!(
            p.set("mountpoint", DslPropValue::Int(5)),
            Err(Error::InvalidArgument)
        );
        assert_eq!(p.set("nope", DslPropValue::Int(1)), Err(Error::NotFound));
    }

    #[test]
    fn inherit_clears_local() {
        let mut p = DslProps::new();
        p.set("compression", DslPropValue::Str("lz4".into()))
            .unwrap();
        assert_eq!(
            p.get("compression").unwrap(),
            DslPropValue::Str("lz4".into())
        );
        p.inherit("compression").unwrap();
        // The Klara default is `on` (not the upstream `off`).
        assert_eq!(
            p.get("compression").unwrap(),
            DslPropValue::Str("on".into())
        );
    }

    #[test]
    fn user_prop_name_validation() {
        // C `zfs_prop_user`: every char `zprop_valid_char` AND a `:` present.
        assert!(user_prop_valid("com.sun:test"));
        assert!(user_prop_valid("a:b:c"));
        assert!(user_prop_valid("x-_.:y"));
        // No colon → not a user property (C: `invalid property`).
        assert!(!user_prop_valid("com.sun.test"));
        assert!(!user_prop_valid(""));
        // Uppercase / out-of-set chars (C `zprop_valid_char`) → invalid even
        // with a colon.
        assert!(!user_prop_valid("com.sun:Test"));
        assert!(!user_prop_valid("com/sun:test"));
        // Length gate (C `ZAP_MAXNAMELEN`): 255 ok, 256 too long.
        let name_255 = format!("a{}:x", "b".repeat(252));
        let name_256 = format!("a{}:x", "b".repeat(253));
        assert_eq!(name_255.len(), 255);
        assert_eq!(name_256.len(), 256);
        assert!(user_prop_valid(&name_255));
        assert!(!user_prop_too_long(&name_255));
        assert!(user_prop_valid(&name_256));
        assert!(user_prop_too_long(&name_256));
    }

    #[test]
    fn set_get_and_inherit_user_prop() {
        let mut p = DslProps::new();
        // A valid user property is stored `local` (C `zfs set com.sun:test=`).
        p.set("com.sun:test", DslPropValue::Str("hello".into()))
            .unwrap();
        assert_eq!(
            p.get("com.sun:test").unwrap(),
            DslPropValue::Str("hello".into())
        );
        assert_eq!(
            p.record("com.sun:test").expect("stored").source,
            DslPropSource::Local
        );
        // C `zfs set` requires a string value for a user property.
        assert_eq!(
            p.set("com.sun:other", DslPropValue::Int(1)),
            Err(Error::InvalidArgument)
        );
        // An unset user property has no record (the CLI/engine render `-`).
        assert!(p.record("com.sun:unset").is_none());
        // C `zfs inherit <userprop>`: drop the local value (no record after).
        p.inherit("com.sun:test").unwrap();
        assert!(p.record("com.sun:test").is_none());
        // `inherit -S` likewise drops a user property's local value.
        p.set("com.sun:test", DslPropValue::Str("again".into()))
            .unwrap();
        p.inherit_received("com.sun:test").unwrap();
        assert!(p.record("com.sun:test").is_none());
        // A no-colon / bad-char name is still `invalid property`.
        assert_eq!(
            p.set("com.sun.test", DslPropValue::Str("x".into())),
            Err(Error::NotFound)
        );
    }

    #[test]
    fn user_prop_persists_through_serialization() {
        let mut p = DslProps::new();
        p.set("com.sun:test", DslPropValue::Str("hello".into()))
            .unwrap();
        let bytes = p.serialize();
        let back = DslProps::deserialize(&bytes).unwrap();
        assert_eq!(back.map, p.map);
        assert_eq!(
            back.record("com.sun:test")
                .expect("user prop persisted")
                .value,
            DslPropValue::Str("hello".into())
        );
    }

    #[test]
    fn predict_reports_inherited_source() {
        let mut p = DslProps::new();
        p.set("checksum", DslPropValue::Str("sha256".into()))
            .unwrap();
        let (value, source) = p.predict("checksum").unwrap();
        assert_eq!(value, DslPropValue::Str("sha256".into()));
        assert_eq!(source, DslPropSource::Inherited);
    }

    #[test]
    fn get_all_returns_every_known_prop() {
        let p = DslProps::new();
        let all = p.get_all();
        assert_eq!(all.len(), KNOWN_PROPS.len());
        let names: Vec<&str> = all.iter().map(|(n, _, _)| n.as_str()).collect();
        assert!(names.contains(&"mountpoint"));
        assert!(names.contains(&"type"));
    }

    #[test]
    fn dnodesize_prop_registry() {
        let d = prop_desc("dnodesize").expect("dnodesize is a known prop");
        assert_eq!(d.kind, DslPropKind::Str);
        assert_eq!(d.default, DslPropDefault::Str("legacy"));
        assert!(!d.readonly, "dnodesize is settable");
        assert!(d.inheritable, "dnodesize is inheritable");
        // Filesystem-only (C `ZFS_PROP_DNODESIZE` `ZFS_TYPE_FILESYSTEM`).
        assert!(prop_valid_for_type("dnodesize", PROP_TYPE_FS));
        assert!(!prop_valid_for_type("dnodesize", PROP_TYPE_VOL));
        assert!(!prop_is_derived("dnodesize"));
    }

    #[test]
    fn dnodesize_set_get_and_inherit() {
        let mut p = DslProps::new();
        // Default is `legacy` (the 512-byte dnode); no stored record yet.
        assert_eq!(
            p.get("dnodesize").unwrap(),
            DslPropValue::Str("legacy".into())
        );
        assert!(p.record("dnodesize").is_none());
        // A local set overrides the default.
        p.set("dnodesize", DslPropValue::Str("4k".into())).unwrap();
        assert_eq!(p.get("dnodesize").unwrap(), DslPropValue::Str("4k".into()));
        assert_eq!(
            p.record("dnodesize").map(|r| r.source),
            Some(DslPropSource::Local)
        );
        // Inheriting clears the local value back to the default.
        p.inherit("dnodesize").unwrap();
        assert_eq!(
            p.get("dnodesize").unwrap(),
            DslPropValue::Str("legacy".into())
        );
        assert!(p.record("dnodesize").is_none());
    }

    #[test]
    fn serialize_deserialize_roundtrip() {
        let mut p = DslProps::new();
        p.set("mountpoint", DslPropValue::Str("/a/b".into()))
            .unwrap();
        p.set("quota", DslPropValue::Int(4096)).unwrap();
        p.set("compression", DslPropValue::Str("zle".into()))
            .unwrap();
        let bytes = p.serialize();
        let back = DslProps::deserialize(&bytes).unwrap();
        assert_eq!(back.map, p.map);
    }

    #[test]
    fn deserialize_rejects_truncated() {
        let mut p = DslProps::new();
        p.set("quota", DslPropValue::Int(4096)).unwrap();
        let bytes = p.serialize();
        let err = DslProps::deserialize(&bytes[..bytes.len() - 2])
            .expect_err("a truncated blob is corrupt");
        assert_eq!(err, Error::Corrupt);
    }

    // -- the received-property family (K6-9) --------------------------------

    #[test]
    fn received_value_is_effective_when_no_local() {
        let mut p = DslProps::new();
        p.set_received("compression", DslPropValue::Str("lz4".into()))
            .unwrap();
        assert_eq!(
            p.get("compression").unwrap(),
            DslPropValue::Str("lz4".into())
        );
        let rec = p
            .get_all()
            .into_iter()
            .find(|(n, _, _)| n == "compression")
            .unwrap();
        assert_eq!(rec.2, DslPropSource::Received);
    }

    #[test]
    fn local_overrides_received() {
        let mut p = DslProps::new();
        p.set_received("compression", DslPropValue::Str("lz4".into()))
            .unwrap();
        p.set("compression", DslPropValue::Str("off".into()))
            .unwrap();
        assert_eq!(
            p.get("compression").unwrap(),
            DslPropValue::Str("off".into())
        );
        assert_eq!(
            p.received("compression").unwrap(),
            &DslPropValue::Str("lz4".into())
        );
    }

    #[test]
    fn inherit_blocks_received_fallback() {
        let mut p = DslProps::new();
        p.set_hasrecvd();
        p.set_received("checksum", DslPropValue::Str("sha256".into()))
            .unwrap();
        p.inherit("checksum").unwrap();
        // The explicit-inherit marker blocks the received fallback: the
        // value resolves to the default (the Klara `on`).
        assert_eq!(p.get("checksum").unwrap(), DslPropValue::Str("on".into()));
    }

    #[test]
    fn hasrecvd_lifecycle() {
        let mut p = DslProps::new();
        assert!(!p.hasrecvd());
        p.set_hasrecvd();
        assert!(p.hasrecvd());
        p.set_hasrecvd(); // idempotent (C `dsl_prop_set_hasrecvd`)
        assert_eq!(p.len(), 1);
        p.unset_hasrecvd();
        assert!(!p.hasrecvd());
        assert_eq!(p.len(), 0);
    }

    #[test]
    fn clear_received_keeps_local() {
        let mut p = DslProps::new();
        p.set_hasrecvd();
        p.set_received("quota", DslPropValue::Int(1024)).unwrap();
        p.set("quota", DslPropValue::Int(2048)).unwrap();
        p.clear_received("quota").unwrap();
        assert_eq!(p.get("quota").unwrap(), DslPropValue::Int(2048));
        assert!(p.received("quota").is_none());
    }

    #[test]
    fn set_received_rejects_derived_and_wrong_type() {
        let mut p = DslProps::new();
        assert_eq!(
            p.set_received("used", DslPropValue::Int(5)),
            Err(Error::InvalidArgument)
        );
        assert_eq!(
            p.set_received("mountpoint", DslPropValue::Int(5)),
            Err(Error::InvalidArgument)
        );
        assert_eq!(
            p.set_received("nope", DslPropValue::Int(1)),
            Err(Error::NotFound)
        );
    }

    #[test]
    fn get_received_modes() {
        let mut p = DslProps::new();
        p.set("recordsize", DslPropValue::Int(131072)).unwrap();
        p.set_received("compression", DslPropValue::Str("lz4".into()))
            .unwrap();
        p.set_received("quota", DslPropValue::Int(1024)).unwrap();
        p.set("quota", DslPropValue::Int(2048)).unwrap(); // locally overridden
        p.set_received("checksum", DslPropValue::Str("sha256".into()))
            .unwrap();
        p.set_hasrecvd();
        p.inherit("compression").unwrap(); // explicitly inherited

        // Received mode: only the non-overridden, non-inherited received
        // entries (C `DSL_PROP_GET_RECEIVED`).
        let names: Vec<String> = p.get_received().into_iter().map(|(n, _, _)| n).collect();
        assert_eq!(names, vec!["checksum".to_string()]);

        // Local mode (sentinel unset): the stored local entries (C
        // `DSL_PROP_GET_LOCAL`), in the registry order (the D7 C-enum order
        // puts `quota` ahead of `recordsize`).
        p.unset_hasrecvd();
        let names: Vec<String> = p.get_received().into_iter().map(|(n, _, _)| n).collect();
        assert_eq!(names, vec!["quota".to_string(), "recordsize".to_string()]);
    }

    #[test]
    fn received_and_hasrecvd_survive_serialization() {
        let mut p = DslProps::new();
        p.set_hasrecvd();
        p.set_received("compression", DslPropValue::Str("lz4".into()))
            .unwrap();
        p.set_received("quota", DslPropValue::Int(1024)).unwrap();
        let bytes = p.serialize();
        let back = DslProps::deserialize(&bytes).unwrap();
        assert!(back.hasrecvd());
        assert_eq!(back.map, p.map);
        assert_eq!(
            back.get("compression").unwrap(),
            DslPropValue::Str("lz4".into())
        );
        assert_eq!(
            back.record("compression$recvd").unwrap().source,
            DslPropSource::Received
        );
    }

    // -- P1.3: the inherit / received chain ---------------------------------

    #[test]
    fn inherit_received_reverts_to_recvd() {
        let mut p = DslProps::new();
        p.set_hasrecvd();
        p.set_received("compression", DslPropValue::Str("lz4".into()))
            .unwrap();
        // A local setting wins over the received value.
        p.set("compression", DslPropValue::Str("off".into()))
            .unwrap();
        assert_eq!(
            p.get("compression").unwrap(),
            DslPropValue::Str("off".into())
        );
        // `zfs inherit` clears the local setting **and** blocks the received
        // fallback (the explicit-inherit marker is installed, `hasrecvd`):
        // the value resolves to the default (the Klara `on`).
        p.inherit("compression").unwrap();
        assert_eq!(
            p.get("compression").unwrap(),
            DslPropValue::Str("on".into()),
            "plain inherit blocks the received value (marker present)"
        );
        // `zfs inherit -S` clears the local value and the marker, so the
        // received value reverts to effective.
        p.inherit_received("compression").unwrap();
        assert_eq!(
            p.get("compression").unwrap(),
            DslPropValue::Str("lz4".into()),
            "-S reverts to the received value"
        );
    }

    #[test]
    fn level_value_resolves_local_then_recvd() {
        let mut p = DslProps::new();
        // No records → nothing (C falls through to default / ancestors).
        assert!(level_value(&p, "compression").is_none());
        // A local record wins.
        p.set("compression", DslPropValue::Str("lz4".into()))
            .unwrap();
        assert_eq!(
            level_value(&p, "compression"),
            Some(DslPropValue::Str("lz4".into()))
        );
        // With no local record, the received value is the level's value.
        let mut q = DslProps::new();
        q.set_received("checksum", DslPropValue::Str("sha256".into()))
            .unwrap();
        assert_eq!(
            level_value(&q, "checksum"),
            Some(DslPropValue::Str("sha256".into()))
        );
        // The explicit-inherit marker blocks the received fallback at the
        // level (C `zap_contains(inheritstr)` before the recvd lookup).
        let mut r = DslProps::new();
        r.set_received("checksum", DslPropValue::Str("sha256".into()))
            .unwrap();
        r.set_hasrecvd();
        r.inherit("checksum").unwrap(); // installs the marker
        assert!(
            level_value(&r, "checksum").is_none(),
            "the inherit marker blocks the received value at the level"
        );
    }

    #[test]
    fn user_prop_names_lists_only_user_props() {
        let mut p = DslProps::new();
        p.set("compression", DslPropValue::Str("lz4".into()))
            .unwrap();
        p.set("com.sun:z", DslPropValue::Str("1".into())).unwrap();
        p.set("com.aaa:x", DslPropValue::Str("2".into())).unwrap();
        p.set_received("checksum", DslPropValue::Str("sha256".into()))
            .unwrap();
        p.set_hasrecvd();
        let names: Vec<_> = p.user_prop_names().collect();
        assert_eq!(
            names,
            vec!["com.aaa:x", "com.sun:z"],
            "registry props and the $sentinel records are excluded"
        );
    }
}

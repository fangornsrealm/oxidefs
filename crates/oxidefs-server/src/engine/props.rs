// SPDX-License-Identifier: MIT OR Apache-2.0
//! `zfs get` / `zfs set` / `zfs inherit` — property resolution + mountpoint display.

use super::*;

impl Pool {
    /// `zfs set <prop>=<value> <name>` — set a stored property on the dataset
    /// (C `zfs set` → `dsl_prop_set`; engine mode). Silent on success; derived
    /// (read-only) and unknown properties are rejected by the DSL's
    /// [`DslProps::set`] gates.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotFound`] — `prop` is not a known property;
    /// - [`Error::InvalidArgument`] — `prop` is derived (read-only) or `value`
    ///   is the wrong type for the property.
    pub fn set_property(
        &mut self,
        name: &str,
        prop: &str,
        value: DslPropValue,
        txg: Txg,
    ) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        prop_set(&mut self.pool, dsobj, prop, value, txg)
    }

    /// `zfs set reservation=<size> <name>` — set the dataset's
    /// `reservation` (C `zfs set` → `dsl_dataset_set_reservation`; engine
    /// mode). The guaranteed minimum the pool keeps free for the dataset:
    /// a value past the pool's available space is the C ENOSPC, and `0`
    /// (the C `none`) releases the hold.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NoSpaceLeft`] — the value exceeds the pool's available
    ///   space (C `size is greater than available space`).
    pub fn set_reservation(&mut self, name: &str, value: u64, txg: Txg) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        prop_set_reservation(&mut self.pool, dsobj, value, txg)
    }

    /// `zfs set refreservation=<size> <name>` — set the dataset's
    /// `refreservation` (C `zfs set` → `dsl_dataset_set_refreservation`;
    /// engine mode). The guaranteed minimum the pool keeps free for the
    /// dataset's own (referenced) space — the sibling of `reservation`. A
    /// value past the pool's available space is the C ENOSPC, and `0` (the C
    /// `none`) releases the hold.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NoSpaceLeft`] — the value exceeds the pool's available
    ///   space (C `size is greater than available space`).
    pub fn set_refreservation(&mut self, name: &str, value: u64, txg: Txg) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        prop_set_refreservation(&mut self.pool, dsobj, value, txg)
    }

    /// `zfs inherit [-S] <prop> <name>` — clear the local value so `prop`
    /// resolves to the inherited (parent / default) value; with `received`
    /// (C `-S`) it instead reverts to the received value (C `zfs inherit` →
    /// `dsl_prop_set`'s `ZPROP_SRC_INHERITED` / `ZPROP_SRC_NONE` modes).
    /// Engine mode.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotFound`] — `prop` is not a known property;
    /// - [`Error::InvalidArgument`] — `prop` is derived (read-only).
    pub fn inherit_property(
        &mut self,
        name: &str,
        prop: &str,
        received: bool,
        txg: Txg,
    ) -> OxideResult<()> {
        let dsobj = self.dataset_dsobj(name)?;
        if received {
            prop_inherit_received(&mut self.pool, dsobj, prop, txg)
        } else {
            prop_inherit(&mut self.pool, dsobj, prop, txg)
        }
    }

    /// `zfs get <prop>... <name>` — resolve one or more of a dataset's
    /// properties (C `zfs get`; engine mode). `all` expands to every known
    /// property (C `zfs get all`), plus — C-probed — the user properties
    /// visible in the chain (target first, then ancestors to the pool root,
    /// first occurrence wins), appended after the registry rows. Derived
    /// (computed) properties come from the dataset's space accounting and
    /// identity (C `dsl_dataset_type` / `dsl_prop_get`'s derived resolution);
    /// stored properties come from the per-dataset property map.
    ///
    /// # Errors
    ///
    /// - [`Error::DatasetNotFound`] — no such dataset;
    /// - [`Error::NotFound`] — one of `props` is not a known property.
    pub fn get_properties(&self, name: &str, props: &[String]) -> OxideResult<Vec<PropertyRow>> {
        get_properties_impl(&self.pool, name, props, self.altroot.as_deref())
    }
}

/// The `zfs list` mountpoint cell (C `dsl_get_mountpoint`,
/// `module/zfs/dsl_dataset.c:2729`): a value not starting with `/`
/// (`none` / `legacy`) passes through; everything else expands to
/// `altroot + value (+ "/" + relpath)`, where the `relpath` comes from the
/// value's source (C `dsl_prop_get_ds`'s setpoint — see
/// [`mountpoint_relpath`]) and a `"/"` value collapses to the `altroot`
/// / relpath alone. An unset `altroot` reduces to the default OpenZFS
/// layout (`/pool[/rel]`).
///
/// The OLD (name-ZAP) layout stores its mountpoints OX-internally — a local
/// `"/"` on the pool root (C `spa_root_create` stores **no** record there)
/// and the root-relative remainder on children (`"/data"`, not
/// `"/pool/data"`) — so that layout renders the legacy name-based layout
/// instead (the pre-`altroot` behavior, byte-verified against live C),
/// prefixed by the `altroot`.
pub fn display_mountpoint(dsl: &DslPool, ds: &DslDataset, altroot: Option<&str>) -> String {
    let (value, source, origin) = match prop_resolve_chain(dsl, ds.dsobj, "mountpoint") {
        Ok(t) => t,
        Err(_) => return String::new(),
    };
    let DslPropValue::Str(value) = value else {
        return String::new();
    };
    // C `dsl_get_mountpoint`: a non-`/` value (`none` / `legacy`) skips the
    // expansion entirely.
    if !value.starts_with('/') {
        return value;
    }
    let root = altroot_root(altroot);
    if !dsl.layout_is_new() {
        // OLD layout: the name-based layout (the legacy storage is not
        // C-readable, so C's setpoint formula does not apply).
        let legacy = if ds.name == dsl.name() {
            format!("/{0}", dsl.name())
        } else if let Some(rel) = ds.name.strip_prefix(dsl.name()) {
            format!("/{0}/{1}", dsl.name(), rel.trim_start_matches('/'))
        } else {
            value
        };
        return format!("{root}{legacy}");
    }
    let rel = mountpoint_relpath(&ds.name, &source_to_string(source), origin.as_deref());
    mountpoint_expand(&value, &rel, &root)
}

// ─────────────────────────────────────────────────────────────────────
// `zfs get` — property resolution and rendering (engine mode)
// ─────────────────────────────────────────────────────────────────────

/// A dataset property resolved for display (a `zfs get` row): the property
/// name, its effective value, its source, and — for an inherited value — the
/// origin dataset (the ancestor it came from).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyRow {
    /// The property name (C `ZPROP_NAME`).
    pub prop: String,
    /// The effective value, rendered (C `ZPROP_VALUE`; literal form for the
    /// MVP — C `zfs get -p`).
    pub value: String,
    /// The value source (C `ZPROP_SOURCE`: `-` / `default` / `local` /
    /// `inherited` / `received` / `temporary`). The `inherited` source
    /// renders `inherited from <origin>` in the table's SOURCE column (C
    /// `libzfs_util.c:1571`).
    pub source: String,
    /// The origin dataset for an [`DslPropSource::Inherited`] value (the
    /// ancestor name, C `zprop_add_property`'s `source`), else `None`.
    pub origin: Option<String>,
}

/// `zfs get <prop>... <name>` — resolve the property rows on a shared
/// [`DslPool`] (the body both [`Pool::get_properties`] and
/// [`AnyPool::get_properties`] delegate to): `all` expands to every known
/// property (C `zfs get all`), plus — C-probed — the user properties visible
/// in the chain (target first, then ancestors to the pool root, first
/// occurrence wins), appended after the registry rows. Derived (computed)
/// properties come from the dataset's space accounting and identity (C
/// `dsl_dataset_type` / `dsl_prop_get`'s derived resolution); stored
/// properties come from the per-dataset property map.
///
/// The `mountpoint` row is rendered by C `dsl_get_mountpoint`'s display
/// rules ([`mountpoint_cell`]), not the raw stored value.
///
/// `altroot` is the pool's `altroot` (C `spa_altroot`; `None` when unset).
///
/// # Errors
///
/// - [`Error::DatasetNotFound`] — no such dataset;
/// - [`Error::NotFound`] — one of `props` is not a known property.
pub(super) fn get_properties_impl(
    dsl: &DslPool,
    name: &str,
    props: &[String],
    altroot: Option<&str>,
) -> OxideResult<Vec<PropertyRow>> {
    let full = dsl.resolve_name(name)?;
    let dsobj = dsl
        .dataset_by_name(&full)
        .ok_or(Error::DatasetNotFound)?
        .dsobj;
    let ds = dsl.dataset(dsobj).expect("resolved above");
    let names: Vec<String> = if props.iter().any(|p| p == "all") {
        // C `zfs get all`: the registry entries that are neither hidden nor
        // type-invalid for this dataset, in the registry (C `ZFS_PROP_*`
        // enum) order.
        let type_bit = match ds.prop_type() {
            "filesystem" => PROP_TYPE_FS,
            "snapshot" => PROP_TYPE_SNAP,
            _ => PROP_TYPE_VOL,
        };
        let mut names: Vec<String> = KNOWN_PROPS
            .iter()
            .filter(|d| !d.hidden && (d.types & type_bit) != 0)
            .map(|d| d.name.to_string())
            .collect();
        // C `zfs get all` appends the chain-visible user properties —
        // target first, then ancestors to the pool root, first
        // occurrence wins (C-probed). C lists them in per-level ZAP
        // insertion order; the engine lists by name (a multiple-user-prop
        // ordering divergence).
        for obj in dsl.dataset_chain(dsobj) {
            let Some(level) = dsl.dataset(obj) else {
                continue;
            };
            for n in level.props.user_prop_names() {
                if !names.iter().any(|x| x == n) {
                    names.push(n.to_string());
                }
            }
        }
        names
    } else {
        props.to_vec()
    };
    names
        .iter()
        .map(|prop| {
            let (value, source, origin) = prop_chain(dsl, ds, prop)?;
            let (value, source, origin) = if prop == "mountpoint" {
                mountpoint_cell(ds, value, source, origin, altroot)
            } else {
                (value, source, origin)
            };
            Ok(PropertyRow {
                prop: prop.clone(),
                value: render_value(prop, &value),
                source,
                origin,
            })
        })
        .collect()
}

/// The `zfs get mountpoint` cell (C `dsl_get_mountpoint`'s display,
/// probed on the 2.4.4 build): a snapshot's row is `-` / `-` (C `zfs get
/// mountpoint <h>@<s>`); `none` / `legacy` and a local / received /
/// temporary value render verbatim (C `zfs set mountpoint=/foo` shows
/// `/foo`); a `default` value expands against the dataset's full name and
/// an `inherited` value against the name after its origin — a `"/"` value
/// collapsing to the relpath alone (`/` on `spapool` → `/spapool`; `/` on
/// `spapool/data` → `/spapool/data`; a `/bar` on the origin `spapool` →
/// `/bar/data`); every expansion prefixed by the pool's `altroot`
/// (`/` on `spapool` with `altroot /oxalt` → `/oxalt/spapool`).
pub(super) fn mountpoint_cell(
    ds: &DslDataset,
    value: DslPropValue,
    source: String,
    origin: Option<String>,
    altroot: Option<&str>,
) -> (DslPropValue, String, Option<String>) {
    if ds.name.contains('@') {
        // C `zfs get`: a snapshot's mountpoint is the `-` / `-` row.
        return (DslPropValue::Str("-".to_string()), "-".to_string(), None);
    }
    let DslPropValue::Str(value) = value else {
        return (value, source, origin); // malformed; keep as-is
    };
    (
        DslPropValue::Str(get_mountpoint(
            &ds.name,
            &value,
            &source,
            origin.as_deref(),
            altroot,
        )),
        source,
        origin,
    )
}

/// The `zfs get mountpoint` display value (C `dsl_get_mountpoint`'s
/// `rendered = value + "/" + relpath`, the `"/"` value collapsing, every
/// expansion under the `altroot`): `default` carries the dataset's full
/// name as the relpath, `inherited` carries the name after the origin, and
/// `local` / `received` / `temporary` carry none (the value verbatim).
/// `none` / `legacy` are excluded by the caller's verbatim pass (they
/// survive this one unchanged).
pub(super) fn get_mountpoint(
    ds_name: &str,
    value: &str,
    source: &str,
    origin: Option<&str>,
    altroot: Option<&str>,
) -> String {
    // C `dsl_get_mountpoint`: a non-`/` value (`none` / `legacy`) skips the
    // expansion entirely.
    if !value.starts_with('/') {
        return value.to_string();
    }
    let rel = mountpoint_relpath(ds_name, source, origin);
    mountpoint_expand(value, &rel, &altroot_root(altroot))
}

/// The `relpath` of C `dsl_get_mountpoint` (the `dsl_prop_get_ds` setpoint
/// model — C asserts the setpoint is a name-prefix of the dataset): a
/// `default` value carries the dataset's full name, an `inherited` value
/// the name after its origin (the origin == self case is empty), and a
/// `local` / `received` / `temporary` value none.
pub(super) fn mountpoint_relpath(ds_name: &str, source: &str, origin: Option<&str>) -> String {
    match source {
        "default" => ds_name.to_string(),
        "inherited" => match origin {
            Some(o) if !o.is_empty() => {
                if ds_name == o {
                    String::new()
                } else {
                    ds_name
                        .strip_prefix(o)
                        .map(|rest| rest.trim_start_matches('/').to_string())
                        .unwrap_or_else(|| ds_name.to_string())
                }
            }
            _ => ds_name.to_string(),
        },
        // `local` / `received` / `temporary`: the stored value verbatim.
        _ => String::new(),
    }
}

/// C `spa_altroot` (C `module/zfs/spa_misc.c`): `""` when the pool has no
/// `altroot`, the special value `"/"` collapsing to `""` (no double slash).
pub(super) fn altroot_root(altroot: Option<&str>) -> String {
    match altroot {
        Some("/") => String::new(),
        Some(a) => a.to_string(),
        None => String::new(),
    }
}

/// C `dsl_get_mountpoint`'s expansion: `root + mnt (+ "/" + relpath)`,
/// with a `"/"` value collapsing to the `altroot` / relpath alone (C
/// `mnt = value + 1` when the root or relpath is non-empty).
pub(super) fn mountpoint_expand(value: &str, rel: &str, root: &str) -> String {
    let mnt = if value == "/" && (!root.is_empty() || !rel.is_empty()) {
        ""
    } else {
        value
    };
    if rel.is_empty() {
        format!("{root}{mnt}")
    } else if rel.starts_with('@') {
        format!("{root}{mnt}{rel}")
    } else {
        format!("{root}{mnt}/{rel}")
    }
}

/// Resolve one of a dataset's properties for `zfs get` (C `zfs get`): derived
/// properties from the dataset's accounting / identity (source `-`, no origin,
/// C `ZPROP_SRC_NONE`), stored properties through the inheritance chain
/// ([`prop_resolve_chain`]). Returns the effective [`DslPropValue`], the
/// source token, and the origin dataset (for an inherited value).
pub(super) fn prop_chain(
    dsl: &DslPool,
    ds: &DslDataset,
    prop: &str,
) -> OxideResult<(DslPropValue, String, Option<String>)> {
    if prop_is_derived(prop) {
        return Ok((resolve_derived(dsl, ds, prop), "-".to_string(), None));
    }
    // C `zfs get <userprop>` (`zfs_prop_user`): a user property resolves
    // through the chain — the target's own record is `local`, an ancestor's
    // (walking to the pool root; a snapshot walks its head) is `inherited`
    // with the origin, and one absent from the whole chain has no default:
    // C's `-`/`-` row.
    if user_prop_valid(prop) {
        return match user_prop_resolve(dsl, ds.dsobj, prop)? {
            Some((value, source, origin)) => Ok((value, source_to_string(source), origin)),
            None => Ok((DslPropValue::Str("-".to_string()), "-".to_string(), None)),
        };
    }
    let (value, source, origin) = prop_resolve_chain(dsl, ds.dsobj, prop)?;
    Ok((value, source_to_string(source), origin))
}

/// A derived property's effective value (C `dsl_dataset_type` / `dsl_prop_get`
///'s derived resolution).
pub(super) fn resolve_derived(dsl: &DslPool, ds: &DslDataset, prop: &str) -> DslPropValue {
    match prop {
        "type" => DslPropValue::Str(ds.prop_type().to_string()),
        "creation" => DslPropValue::Int(ds.prop_creation()),
        // C `zfs get createtxg` — the creation txg (a ds-level field in C's
        // JSON output too).
        "createtxg" => DslPropValue::Int(ds.ds.ds_creation_txg),
        // C `dsl_dir_get_origin`: the clone's origin snapshot name, or `-`
        // for a non-clone (C renders an absent origin as `-`).
        "origin" => {
            let o = ds.prop_origin();
            DslPropValue::Str(if o.is_empty() {
                "-".to_string()
            } else {
                o.to_string()
            })
        }
        "used" => DslPropValue::Int(ds.prop_used()),
        "referenced" => DslPropValue::Int(ds.prop_refer()),
        // C `dsl_dir_get_usedsnap` (the `DD_USED_SNAP` class).
        "usedbysnapshots" => DslPropValue::Int(ds.prop_usedsnap()),
        // C `dsl_dir_get_usedds` (the `DD_USED_DS` class) — the head's own
        // referenced space in the MVP (no refreservation charge modeled).
        "usedbydataset" => DslPropValue::Int(ds.prop_refer()),
        // C `dsl_dir_get_usedrefreserv` (the `DD_USED_REFRSRV` class).
        "usedbyrefreservation" => DslPropValue::Int(ds.prop_usedrefreserv()),
        // C `dsl_dir_get_usedchild` (the `DD_USED_CHILD` class).
        "usedbychildren" => DslPropValue::Int(ds.prop_usedchild()),
        // `available` is the dataset's own C `dsl_get_available` (the dir
        // walk + `refreservation` headroom − the `refquota` cap), not a
        // pool-wide figure.
        "available" => DslPropValue::Int(dsl.dataset_available(ds.dsobj)),
        // C `dsl_get_compressratio` (the dir, head) / `dsl_get_refratio`
        // (the dataset, both): `compressed == 0 → 100`, else
        // `uncompressed * 100 / compressed` — stored ×100, rendered `N.NN`.
        "compressratio" => DslPropValue::Int(compress_ratio(
            ds.dd.dd_compressed_bytes,
            ds.dd.dd_uncompressed_bytes,
        )),
        "refcompressratio" => DslPropValue::Int(compress_ratio(
            ds.ds.ds_compressed_bytes,
            ds.ds.ds_uncompressed_bytes,
        )),
        // C `zfs get mounted` (a libzfs pseudo-property): `yes` for a
        // mountable filesystem, `-` for a snapshot (C's row there is `-`).
        "mounted" => {
            if ds.name.contains('@') {
                DslPropValue::Str("-".to_string())
            } else {
                DslPropValue::Str("yes".to_string())
            }
        }
        // C `zfs get guid` — the dataset's `ds_guid` (D2/D3: set at create).
        "guid" => DslPropValue::Int(ds.ds.ds_guid),
        // C `zfs get objsetid` — the object set id (C `ds_object`).
        "objsetid" => DslPropValue::Int(ds.dsobj),
        // C `zfs get version` — the ZPL master node's version (the MVP's
        // `ZPL_MASTER_VERSION`, 5).
        "version" => DslPropValue::Int(5),
        // C `dsl_get_written` — the unique bytes since the previous snap;
        // with no snapshots the written space is the whole referenced
        // (oracle golden: `written == referenced` on a fresh fs).
        "written" => DslPropValue::Int(ds.prop_refer()),
        // C `dsl_dir_get_logicalused` (the dir's `dd_uncompressed_bytes`) /
        // `dsl_get_logicalreferenced` (the dataset's `ds_uncompressed_bytes`).
        "logicalused" => DslPropValue::Int(ds.dd.dd_uncompressed_bytes),
        "logicalreferenced" => DslPropValue::Int(ds.ds.ds_uncompressed_bytes),
        // The ZPL master-node properties (C resolves them from the ZPL
        // master dnode; the MVP reports the fixed defaults, source `-`).
        "utf8only" => DslPropValue::Str("off".to_string()),
        "normalization" => DslPropValue::Str("none".to_string()),
        "casesensitivity" => DslPropValue::Str("sensitive".to_string()),
        // The default-quota family (C `ZPL` master node): all zero in the
        // MVP, source `-`.
        "defaultuserquota"
        | "defaultgroupquota"
        | "defaultprojectquota"
        | "defaultuserobjquota"
        | "defaultgroupobjquota"
        | "defaultprojectobjquota" => DslPropValue::Int(0),
        // The resumable-receive token (C `get_receive_resume_token`): the
        // encoded `receive_resume_token` a partial `receive -s` left behind, or
        // `-` when none is stored (a completed receive clears it, C
        // `dmu_recv_end_sync`).
        "receive_resume_token" => DslPropValue::Str(ds.prop_receive_resume_token()),
        _ => DslPropValue::Str("-".to_string()),
    }
}

/// C `dsl_get_compressratio` / `dsl_get_refratio`'s ratio, ×100: the
/// compressed size is 0 → 100 (the `1.00` baseline), else
/// `uncompressed * 100 / compressed`.
pub(super) fn compress_ratio(compressed: u64, uncompressed: u64) -> u64 {
    if compressed == 0 {
        100
    } else {
        uncompressed * 100 / compressed
    }
}

/// The display value for a resolved property (C `zfs get` — the OX surface
/// is C's literal `-p` form, the oracle golden): the rest of the Ints render
/// raw.  Exceptions, all pinned to the C default (non-`-p`) render, probed
/// on the 2.4.4 oracle:
///
/// - the `quota` / `refquota` / `reservation` / `refreservation` family:
///   `0` (C `none`) renders `none`, else the nicenum-BYTES (`1M`, `512B` —
///   C `zfs_nicenum(ZFS_NICENUM_BYTES)`);
/// - the `filesystem_limit` / `snapshot_limit` / `filesystem_count` /
///   `snapshot_count` family: C renders `UINT64_MAX` as `none` (even with
///   `-p`);
/// - the ratio family: C renders the ×100 value as `N.NN`
///   (`%llu.%02llu`) — no nicenum, no `x` suffix.
pub(super) fn render_value(prop: &str, value: &DslPropValue) -> String {
    if matches!(
        prop,
        "quota" | "refquota" | "reservation" | "refreservation"
    ) {
        if let DslPropValue::Int(v) = value {
            return if *v == 0 {
                "none".to_string()
            } else {
                oxidefs_core::format::zfs_nicenum_bytes(*v)
            };
        }
    }
    if matches!(
        prop,
        "filesystem_limit" | "snapshot_limit" | "filesystem_count" | "snapshot_count"
    ) {
        if let DslPropValue::Int(v) = value {
            if *v == u64::MAX {
                return "none".to_string();
            }
        }
    }
    if matches!(prop, "compressratio" | "refcompressratio") {
        if let DslPropValue::Int(v) = value {
            // C's `%llu.%02llu` (val/100, val%100).
            return format!("{}.{:02}", v / 100, v % 100);
        }
    }
    match value {
        DslPropValue::Int(v) => v.to_string(),
        DslPropValue::Str(s) => s.clone(),
    }
}

/// A property's source as its C `zprop_source_t` name (C `zfs get`'s SOURCE
/// column).
pub(super) fn source_to_string(src: DslPropSource) -> String {
    match src {
        DslPropSource::Default => "default".to_string(),
        DslPropSource::Local => "local".to_string(),
        DslPropSource::Inherited => "inherited".to_string(),
        DslPropSource::Temp => "temporary".to_string(),
        DslPropSource::Received => "received".to_string(),
    }
}

// ─────────────────────────────────────────────────────────────────────
// ZPL (Layer 8) — one dataset per vdev
// ─────────────────────────────────────────────────────────────────────

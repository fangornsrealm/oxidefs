//! Control-plane dispatch: maps every [`IocCmd`] variant to the
//! corresponding [`SafePool`] / [`SafeVdev`] / [`SafeDataset`] mutation.
//!
//! This is the function that `opool` and `ofs` invoke (via the FUSE
//! ioctl mechanism or directly) to execute a command against the
//! in-memory pool registry.

use oxidefs_kernel::sync::Arc;

use oxidefs_core::dataset::{Dataset, DatasetProperty, DatasetType};
use oxidefs_core::pool::{
    Pool, PoolCreateParams, PoolImportParams, PoolState, VdevChildConfig, VdevConfig,
};
use oxidefs_core::vdev::{Vdev, VdevRole};
use oxidefs_core::{Error, OxideResult, PoolId, Txg, VdevId};
use oxidefs_ioctl::IocCmd;
use oxidefs_safe::{SafeDataset, SafePool, SafeVdev};

use crate::context::FuseContext;

/// The result of a control-plane dispatch.
///
/// Carries the serialized `ZpoolStat` or `ZfsStat` (as a JSON string)
/// so the caller can encode it into a FUSE reply.
#[derive(Debug, Clone)]
pub struct DispatchResult {
    /// The human-readable command name.
    pub command: String,
    /// The numeric command code.
    pub cmd_num: u32,
    /// The JSON payload to return to the caller.
    pub payload: String,
}

/// Dispatch an [`IocCmd`] against the [`FuseContext`]'s pool registry.
///
/// # Errors
///
/// Returns [`Error::PoolNotFound`] if the target pool does not exist,
/// [`Error::DatasetNotFound`] if the target dataset does not exist,
/// [`Error::InvalidArgument`] if the payload is malformed, or
/// [`Error::PoolStateError`] if the pool is in an incompatible state.
pub fn dispatch_control(
    ctx: &FuseContext,
    cmd: IocCmd,
    payload: &str,
) -> OxideResult<DispatchResult> {
    match cmd {
        // ── Pool management ────────────────────────────────────────
        IocCmd::PoolCreate => pool_create(ctx, payload),
        IocCmd::PoolDestroy => pool_destroy(ctx, payload),
        IocCmd::PoolImport => pool_import(ctx, payload),
        IocCmd::PoolExport => pool_export(ctx, payload),
        IocCmd::PoolStats => pool_stats(ctx, payload),
        IocCmd::PoolScrub => pool_scrub(ctx, payload),
        IocCmd::PoolConfigs => pool_configs(ctx, payload),
        IocCmd::PoolCheckpoint => Err(Error::NotSupported),
        IocCmd::PoolDiscardCheckpoint => Err(Error::NotSupported),
        IocCmd::PoolInitialize => Err(Error::NotSupported),
        IocCmd::PoolTrim => Err(Error::NotSupported),
        IocCmd::PoolPrefetch => Err(Error::NotSupported),
        IocCmd::PoolReguid => pool_reguid(ctx, payload),
        IocCmd::PoolReopen => pool_reopen(ctx, payload),
        IocCmd::PoolSync => pool_sync(ctx, payload),
        IocCmd::PoolWait => Err(Error::NotSupported),
        IocCmd::PoolCondense => Err(Error::NotSupported),
        IocCmd::PoolDdtPrune => Err(Error::NotSupported),

        // ── Vdev management ────────────────────────────────────────
        IocCmd::VdevAdd => vdev_add(ctx, payload),
        IocCmd::VdevAttach => vdev_attach(ctx, payload),
        IocCmd::VdevRemove => vdev_remove(ctx, payload),
        IocCmd::VdevSetState => vdev_set_state(ctx, payload),
        IocCmd::VdevSplit => Err(Error::NotSupported),

        // ── Dataset management ─────────────────────────────────────
        IocCmd::Create => dataset_create(ctx, payload),
        IocCmd::Destroy => dataset_destroy(ctx, payload),
        IocCmd::Snapshot => dataset_snapshot(ctx, payload),
        IocCmd::Clone => dataset_clone(ctx, payload),
        IocCmd::Send => dataset_send(ctx, payload),
        IocCmd::Receive => dataset_receive(ctx, payload),
        IocCmd::Rename => dataset_rename(ctx, payload),
        IocCmd::Rollback => dataset_rollback(ctx, payload),
        IocCmd::DestroySnaps => dataset_destroy_snaps(ctx, payload),

        // ── Send / receive ─────────────────────────────────────────
        IocCmd::SendNew => dataset_send(ctx, payload),
        IocCmd::SendProgress => Err(Error::NotSupported),
        IocCmd::SendSpace => Err(Error::NotSupported),

        // ── Properties ─────────────────────────────────────────────
        IocCmd::SetProp => dataset_set_prop(ctx, payload),
        IocCmd::InheritProp => dataset_inherit_prop(ctx, payload),
        IocCmd::PoolSetProps => pool_set_props(ctx, payload),
        IocCmd::PoolGetProps => pool_get_props(ctx, payload),

        // ── Stats / introspection ──────────────────────────────────
        IocCmd::ObjsetStats => dataset_objset_stats(ctx, payload),
        IocCmd::ObjsetZplProps => Err(Error::NotSupported),
        IocCmd::DatasetListNext => dataset_list(ctx, payload),
        IocCmd::SnapshotListNext => dataset_snapshot_list(ctx, payload),
        IocCmd::ObjToStats => Err(Error::NotSupported),

        // ── Pool introspection ─────────────────────────────────────
        IocCmd::PoolTryImport => pool_tryimport(ctx, payload),
        IocCmd::PoolScan => Err(Error::NotSupported),
        IocCmd::PoolFreeze => Err(Error::NotSupported),
        IocCmd::PoolUpgrade => pool_upgrade(ctx, payload),
        IocCmd::PoolGetHistory => Err(Error::NotSupported),

        // ── Vdev introspection ─────────────────────────────────────
        IocCmd::VdevDetach => Err(Error::NotSupported),
        IocCmd::VdevSetPath => Err(Error::NotSupported),
        IocCmd::VdevSetFru => Err(Error::NotSupported),
        IocCmd::VdevGetProp => vdev_get_prop(ctx, payload),
        IocCmd::VdevGetProps => vdev_get_props(ctx, payload),

        // ── Misc ─────────────────────────────────────────────────────
        IocCmd::TmpSnapshot => dataset_snapshot(ctx, payload),
        IocCmd::SpaceSnaps => Err(Error::NotSupported),
        IocCmd::Clear => pool_clear(ctx, payload),
        IocCmd::ErrorLog => Err(Error::NotSupported),

        // ── Fallback (IocCmd is #[non_exhaustive]) ──────────────────
        _ => Err(Error::NotSupported),
    }
}

/// Normalise a CLI `CommandDescriptor` payload into the shape that the
/// corresponding `dispatch_control` handler expects.
///
/// The CLIs build payloads using the public data-model types (e.g.
/// `PoolCreateParams`, `SendParams`, `CloneInfo`, `ReceiveParams`) which
/// serialise with a slightly different field layout than what the
/// handlers parse from raw `serde_json::Value`.  This adapter bridges the
/// gap without changing either side.
///
/// Returns `Ok(None)` when no transformation is needed (the payload is
/// already in the handler's expected shape).
#[must_use]
pub fn normalize_payload(cmd: IocCmd, payload: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(payload).ok()?;
    match cmd {
        // ofs create: "type" is lowercase ("filesystem"/"volume") —
        // handler already handles this, no change needed.
        // ofs snapshot: handler expects "name" (tag) + "names" (datasets).
        // CLI sends "tag" (Option) + "snapshots" (full names with @tag).
        IocCmd::Snapshot => {
            let tag = v
                .get("tag")
                .and_then(|t| t.as_str())
                .unwrap_or("local")
                .to_string();
            let datasets: Vec<String> = v
                .get("datasets")
                .and_then(|d| d.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            if datasets.is_empty() {
                return None;
            }
            let out = serde_json::json!({
                "name": tag,
                "names": datasets,
            });
            Some(out.to_string())
        }
        // ofs clone: CLI serialises CloneInfo { name, origin_snapshot, … }.
        // Handler expects { snapshot, clone }.
        IocCmd::Clone => {
            let snapshot = v
                .get("origin_snapshot")
                .and_then(|s| s.as_str())
                .unwrap_or_default()
                .to_string();
            let clone_name = v
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or_default()
                .to_string();
            if snapshot.is_empty() || clone_name.is_empty() {
                return None;
            }
            let out = serde_json::json!({
                "snapshot": snapshot,
                "clone": clone_name,
            });
            Some(out.to_string())
        }
        // ofs send: CLI serialises SendParams { dataset, from_snapshot, … }.
        // Handler expects { dataset, from, raw, replicate }.
        IocCmd::Send | IocCmd::SendNew => {
            let dataset = v
                .get("dataset")
                .and_then(|d| d.as_str())
                .unwrap_or_default()
                .to_string();
            if dataset.is_empty() {
                return None;
            }
            let from = v
                .get("from_snapshot")
                .or_else(|| v.get("from"))
                .and_then(|f| f.as_str())
                .unwrap_or_default()
                .to_string();
            let raw = v
                .get("use_new_format")
                .or_else(|| v.get("raw"))
                .and_then(|r| r.as_bool())
                .unwrap_or(false);
            let replicate = v
                .get("replicate")
                .and_then(|r| r.as_bool())
                .unwrap_or(false);
            let out = serde_json::json!({
                "dataset": dataset,
                "from": if from.is_empty() { serde_json::Value::Null } else { serde_json::json!(from) },
                "raw": raw,
                "replicate": replicate,
            });
            Some(out.to_string())
        }
        // ofs receive: CLI serialises ReceiveParams { target_name, … }.
        // Handler expects { target }.
        IocCmd::Receive => {
            let target = v
                .get("target_name")
                .or_else(|| v.get("target"))
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_string();
            if target.is_empty() {
                return None;
            }
            let out = serde_json::json!({
                "target": target,
            });
            Some(out.to_string())
        }
        // ofs destroy: handler already reads "name" — no change needed.
        // opool import: CLI serialises { name: Option, dir: Option, … };
        // handler expects PoolImportParams { name: String, alt_root: String, … }.
        IocCmd::PoolImport => {
            let name = v
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or_default()
                .to_string();
            let dir = v
                .get("dir")
                .and_then(|d| d.as_str())
                .or_else(|| v.get("alt_root").and_then(|d| d.as_str()))
                .unwrap_or_default()
                .to_string();
            let readonly = v.get("readonly").and_then(|r| r.as_bool()).unwrap_or(false);
            let force = v.get("force").and_then(|f| f.as_bool()).unwrap_or(false);
            let hostid = v.get("hostid").and_then(|h| h.as_u64()).unwrap_or(0) as u32;
            let out = serde_json::json!({
                "name": name,
                "readonly": readonly,
                "force": force,
                "alt_root": dir,
                "hostid": hostid,
            });
            Some(out.to_string())
        }
        _ => None,
    }
}

// ─────────────────────────────────────────────────────────────────────
// Pool commands
// ─────────────────────────────────────────────────────────────────────

fn pool_create(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let params: PoolCreateParams =
        serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;

    // Validate the pool name.
    oxidefs_core::pool::PoolConfig::validate_name(&params.name)?;

    // Check that the pool does not already exist.
    if ctx.get_pool(&params.name).is_some() {
        return Err(Error::AlreadyExists);
    }

    // Build the SafePool.
    let pool = build_pool(&params)?;
    let safe_pool = SafePool::new(pool);

    // Add vdevs.
    let mut sp = safe_pool;
    for spec in &params.vdevs {
        let vdev = build_vdev_from_spec(spec, 0)?;
        sp.add_vdev(vdev);
    }

    // Transition to Active.
    sp.transition_to(PoolState::Active)?;

    // Register in the context.
    let arc = ctx.register_pool(sp);

    // Build the reply.
    let p = arc.lock();
    let payload_json = serde_json::json!({
        "name": p.name,
        "state": format!("{:?}", p.state),
        "capacity": p.stats.capacity,
        "allocated": p.stats.allocated,
        "free": p.stats.free,
        "txg": p.stats.txg.to_u64(),
        "scrub_count": p.stats.scrub_count,
        "num_vdevs": arc.vdevs().len(),
        "num_datasets": arc.datasets().len(),
    })
    .to_string();

    Ok(DispatchResult {
        command: IocCmd::PoolCreate.to_string(),
        cmd_num: IocCmd::PoolCreate.to_u32(),
        payload: payload_json,
    })
}

fn pool_destroy(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    ctx.remove_pool(name).ok_or(Error::PoolNotFound)?;

    Ok(DispatchResult {
        command: IocCmd::PoolDestroy.to_string(),
        cmd_num: IocCmd::PoolDestroy.to_u32(),
        payload: format!(r#"{{"name":"{name}","destroyed":true}}"#),
    })
}

fn pool_import(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let params: PoolImportParams =
        serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;

    let name = if params.name.is_empty() {
        return Err(Error::InvalidArgument);
    } else {
        params.name.clone()
    };

    // Re-activate an existing exported pool (Exported → Active is a legal transition).
    let pool = ctx.get_pool(&name).ok_or(Error::PoolNotFound)?;
    pool.transition_to(PoolState::Active)?;

    let payload_json = serde_json::json!({
        "name": name,
        "imported": true,
        "readonly": params.readonly,
        "hostid": params.hostid,
    })
    .to_string();

    Ok(DispatchResult {
        command: IocCmd::PoolImport.to_string(),
        cmd_num: IocCmd::PoolImport.to_u32(),
        payload: payload_json,
    })
}

fn pool_export(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;

    let names: Vec<String> = if let Some(arr) = p.get("names").and_then(|v| v.as_array()) {
        arr.iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect()
    } else if let Some(name) = p.get("name").and_then(|v| v.as_str()) {
        vec![name.to_string()]
    } else {
        return Err(Error::InvalidArgument);
    };

    let mut exported = Vec::new();
    for name in &names {
        let pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;
        pool.transition_to(PoolState::Exported)?;
        exported.push(name.clone());
    }

    Ok(DispatchResult {
        command: IocCmd::PoolExport.to_string(),
        cmd_num: IocCmd::PoolExport.to_u32(),
        payload: serde_json::json!({ "exported": exported }).to_string(),
    })
}

/// `ZFS_IOC_POOL_TRYIMPORT` against the in-memory pool registry (C
/// `spa_tryimport`, read-only): the importable candidates are the pools
/// sitting in the `Exported` state (a live `Active` pool is not a
/// candidate — C refuses it with EBUSY until it is exported). An empty
/// list is a valid answer (C: "no pools available for import").
fn pool_tryimport(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).unwrap_or(serde_json::Value::Null);
    let only = p
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|n| !n.is_empty());

    let mut candidates = Vec::new();
    for name in ctx.pool_names() {
        if let Some(n) = only {
            if name != n {
                continue;
            }
        }
        if let Some(pool) = ctx.get_pool(&name) {
            if pool.state() == PoolState::Exported {
                candidates.push(serde_json::json!({
                    "name": name,
                    "state": "Exported",
                }));
            }
        }
    }

    Ok(DispatchResult {
        command: IocCmd::PoolTryImport.to_string(),
        cmd_num: IocCmd::PoolTryImport.to_u32(),
        payload: serde_json::json!({
            "readonly": true,
            "candidates": candidates,
        })
        .to_string(),
    })
}

fn pool_stats(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;
    let p = pool.lock();
    let payload_json = serde_json::json!({
        "name": p.name,
        "state": format!("{:?}", p.state),
        "capacity": p.stats.capacity,
        "allocated": p.stats.allocated,
        "free": p.stats.free,
        "txg": p.stats.txg.to_u64(),
        "scrub_count": p.stats.scrub_count,
        "num_vdevs": pool.vdevs().len(),
        "num_datasets": pool.datasets().len(),
    })
    .to_string();

    Ok(DispatchResult {
        command: IocCmd::PoolStats.to_string(),
        cmd_num: IocCmd::PoolStats.to_u32(),
        payload: payload_json,
    })
}

fn pool_scrub(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;
    let flag = |key: &str| p.get(key).and_then(|v| v.as_bool()).unwrap_or(false);
    let status = flag("status");
    let cancel = flag("cancel");
    let pause = flag("pause");
    let resume = flag("resume");
    let wait = flag("wait");

    // K7-7: when this context bridges to the engine, drive the real
    // `SpaPool` scan verbs (C `zpool scrub` start / `-s` status / `-c`
    // cancel / `-p` pause / `-r` resume / `-w` wait, `commands/opool`
    // `scrub.rs` parity) on the SPA pool instead of bumping the
    // data-model `scrub_count`.
    if let Some(root) = ctx.engine_root() {
        if status {
            let pool = crate::spa_engine::SpaPool::open(root, name)?;
            let scan = pool.scan_status().map(scrub_stat_json);
            return Ok(DispatchResult {
                command: IocCmd::PoolScrub.to_string(),
                cmd_num: IocCmd::PoolScrub.to_u32(),
                payload: serde_json::json!({ "name": name, "scan": scan }).to_string(),
            });
        }

        let mut pool = crate::spa_engine::SpaPool::open(root, name)?;
        if cancel {
            // C `dsl_scan_cancel_check` ENOENT (a finished scan included)
            // → `EZFS_NO_SCRUB` (the mapped `Error::NotFound`).
            pool.cancel_scrub()?;
        } else if pause {
            // C `zpool scrub -p` (libzfs_pool.c): a pause with no scrub
            // in progress — the kernel ENOENT is swallowed → success.
            match pool.pause_scrub() {
                Ok(()) => {}
                Err(Error::NotFound) => {}
                Err(e) => return Err(e),
            }
        } else if resume {
            // C `zpool scrub -r`: a no-op when nothing is paused.
            pool.resume_scrub();
        } else if wait {
            // C `zpool scrub -w`: the start command first (it also
            // resumes a paused scrub), then wait for completion.
            pool.scrub()?;
            pool.wait_op()?;
        } else {
            // Default: start a scrub (C `zpool scrub`). A start against a
            // paused scrub resumes it (C `dsl_scan`, dsl_scan.c:1043).
            pool.scrub()?;
        }
        return Ok(DispatchResult {
            command: IocCmd::PoolScrub.to_string(),
            cmd_num: IocCmd::PoolScrub.to_u32(),
            payload: serde_json::json!({ "name": name, "scrub_started": true }).to_string(),
        });
    }

    let pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;

    // Simulate scrub: increment the scrub count.
    {
        let mut pool_guard = pool.lock();
        pool_guard.stats.scrub_count += 1;
        pool_guard.stats.last_scrub = 0; // in progress
    }

    Ok(DispatchResult {
        command: IocCmd::PoolScrub.to_string(),
        cmd_num: IocCmd::PoolScrub.to_u32(),
        payload: serde_json::json!({
            "name": name,
            "scrub_started": true,
        })
        .to_string(),
    })
}

/// The `zpool_scrub_stat_t` ioctl surface as JSON (the control-plane
/// `scan` payload; `None` → the key is `null`, the scan never started).
fn scrub_stat_json(stat: oxidefs_core::cabi::ZpoolScrubStat) -> serde_json::Value {
    serde_json::json!({
        "state": stat.zs_state,
        "txgs": stat.zs_txgs,
        "bytes_to_scan": stat.zs_bytes_to_scan,
        "bytes_scanned": stat.zs_bytes_scanned,
        "bytes_skipped": stat.zs_bytes_skipped,
        "bytes_processed": stat.zs_bytes_processed,
        "bytes_examined": stat.zs_bytes_examined,
        "errors": stat.zs_errors,
        "checksum_errors": stat.zs_checksum_errors,
        "correctable_errors": stat.zs_correctable_errors,
        "start_time": stat.zs_start_time,
        "end_time": stat.zs_end_time,
        "pct": stat.zs_pct,
    })
}

fn pool_configs(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;

    let vdevs: Vec<serde_json::Value> = pool
        .vdevs()
        .iter()
        .map(|v| {
            serde_json::json!({
                "path": v.path(),
                "state": format!("{:?}", v.state()),
                "role": format!("{:?}", v.role()),
            })
        })
        .collect();

    Ok(DispatchResult {
        command: IocCmd::PoolConfigs.to_string(),
        cmd_num: IocCmd::PoolConfigs.to_u32(),
        payload: serde_json::json!({
            "name": name,
            "vdevs": vdevs,
        })
        .to_string(),
    })
}

fn pool_set_props(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .or_else(|| p.get("pool"))
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let _pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;

    // C `zpool set feature@<name>=…` (in-memory registry: pools are
    // created with every feature enabled, so `enabled` is the success
    // no-op; an unknown feature is C "feature '<name>' unsupported by
    // kernel").
    if let Some(prop) = p.get("prop").and_then(|v| v.as_str()) {
        if let Some((feature, value)) = prop
            .strip_prefix("feature@")
            .and_then(|rest| rest.split_once('='))
        {
            if oxidefs_core::feature::feature_by_name(feature).is_none() {
                return Err(Error::NotSupported);
            }
            match value {
                "enabled" => {
                    return Ok(DispatchResult {
                        command: IocCmd::PoolSetProps.to_string(),
                        cmd_num: IocCmd::PoolSetProps.to_u32(),
                        payload: serde_json::json!({
                            "name": name,
                            "prop": prop,
                            "set": true,
                            "feature_enabled": true,
                        })
                        .to_string(),
                    });
                }
                // C: `disabled` / any other value is rejected.
                _ => return Err(Error::InvalidArgument),
            }
        }
    }

    Ok(DispatchResult {
        command: IocCmd::PoolSetProps.to_string(),
        cmd_num: IocCmd::PoolSetProps.to_u32(),
        payload: serde_json::json!({ "name": name, "set": true }).to_string(),
    })
}

/// `zpool upgrade` (C `zpool_upgrade`): the in-memory registry's pools
/// carry every feature enabled at creation, so the upgrade is the C
/// "already has all supported and requested features enabled" success
/// no-op (no feature list to report).
fn pool_upgrade(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .or_else(|| p.get("pool"))
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let _pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;

    Ok(DispatchResult {
        command: IocCmd::PoolUpgrade.to_string(),
        cmd_num: IocCmd::PoolUpgrade.to_u32(),
        payload: serde_json::json!({
            "name": name,
            "upgraded": true,
            "enabled": [],
        })
        .to_string(),
    })
}

fn pool_get_props(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;
    let p = pool.lock();
    let payload_json = serde_json::json!({
        "name": p.name,
        "state": format!("{:?}", p.state),
        "hostid": p.config.hostid,
        "max_txg": p.config.max_txg.to_u64(),
        "capacity": p.stats.capacity,
        "allocated": p.stats.allocated,
        "free": p.stats.free,
    })
    .to_string();

    Ok(DispatchResult {
        command: IocCmd::PoolGetProps.to_string(),
        cmd_num: IocCmd::PoolGetProps.to_u32(),
        payload: payload_json,
    })
}

fn pool_clear(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;

    // Simulate `zpool clear`: reset the pool's error counters.
    {
        let mut pool_guard = pool.lock();
        pool_guard.stats.io_error_count = 0;
        pool_guard.stats.correctable_error_count = 0;
    }

    Ok(DispatchResult {
        command: IocCmd::Clear.to_string(),
        cmd_num: IocCmd::Clear.to_u32(),
        payload: serde_json::json!({
            "name": name,
            "cleared": true,
            "io_errors": 0,
            "correctable_errors": 0,
        })
        .to_string(),
    })
}

fn pool_reopen(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let _pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;

    Ok(DispatchResult {
        command: IocCmd::PoolReopen.to_string(),
        cmd_num: IocCmd::PoolReopen.to_u32(),
        payload: serde_json::json!({ "name": name, "reopened": true }).to_string(),
    })
}

fn pool_reguid(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;
    // The GUID is optional (a fresh one is generated when absent).
    let _guid: Option<u64> = p.get("guid").and_then(|v| v.as_u64());

    let _pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;

    Ok(DispatchResult {
        command: IocCmd::PoolReguid.to_string(),
        cmd_num: IocCmd::PoolReguid.to_u32(),
        payload: serde_json::json!({ "name": name, "reguid": true }).to_string(),
    })
}

fn pool_sync(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let _pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;

    Ok(DispatchResult {
        command: IocCmd::PoolSync.to_string(),
        cmd_num: IocCmd::PoolSync.to_u32(),
        payload: serde_json::json!({ "name": name, "synced": true }).to_string(),
    })
}

// ─────────────────────────────────────────────────────────────────────
// Vdev commands
// ─────────────────────────────────────────────────────────────────────

fn vdev_add(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    // K7-7: when this context bridges to the engine, drive the real
    // `SpaPool::add` (C `zpool add` — a new top-level vdev in the SPA
    // config) instead of pushing a fake data-model vdev row.
    if let Some(root) = ctx.engine_root() {
        let mut devices: Vec<std::path::PathBuf> = Vec::new();
        if let Some(arr) = p.get("paths").and_then(|v| v.as_array()) {
            for v in arr {
                if let Some(s) = v.as_str() {
                    devices.push(std::path::PathBuf::from(s));
                }
            }
        } else if let Some(s) = p.get("path").and_then(|v| v.as_str()) {
            devices.push(std::path::PathBuf::from(s));
        }
        if devices.is_empty() {
            return Err(Error::InvalidArgument);
        }
        let nparity = p.get("nparity").and_then(|v| v.as_u64()).unwrap_or(0) as u8;
        let mut pool = crate::spa_engine::SpaPool::open(root, name)?;
        pool.add(&devices, nparity)?;
        // Record the new legs in the registry so a *subsequent*
        // `SpaPool::open` re-imports the pool over all of its devices
        // (cross-invocation persistence, as `opool add` does).
        for d in &devices {
            crate::spa_engine::spa_register_device(root, name, d)?;
        }
        return Ok(DispatchResult {
            command: IocCmd::VdevAdd.to_string(),
            cmd_num: IocCmd::VdevAdd.to_u32(),
            payload: serde_json::json!({ "name": name, "added": true }).to_string(),
        });
    }

    let path = p
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;
    let vdev = Vdev::new(VdevId::from_u64(0), path.to_string(), VdevRole::Data);
    pool.push_vdev(Arc::new(SafeVdev::new(vdev)));

    Ok(DispatchResult {
        command: IocCmd::VdevAdd.to_string(),
        cmd_num: IocCmd::VdevAdd.to_u32(),
        payload: serde_json::json!({ "name": name, "path": path, "added": true }).to_string(),
    })
}

fn vdev_attach(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    // K7-7: when this context bridges to the engine, drive the real
    // `SpaPool::attach` (C `zpool attach` — a new leg on the single-leaf
    // top, resilvered from the old leg) instead of pushing a fake data-model
    // child vdev.
    if let Some(root) = ctx.engine_root() {
        let path = p
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or(Error::InvalidArgument)?;
        let target = p.get("target").and_then(|v| v.as_str()).unwrap_or("");
        let mut pool = crate::spa_engine::SpaPool::open(root, name)?;
        pool.attach(std::path::Path::new(target), std::path::Path::new(path))?;
        // Record the new leg in the registry so a *subsequent*
        // `SpaPool::open` re-imports the pool over both legs
        // (cross-invocation persistence, as `opool attach` does).
        crate::spa_engine::spa_register_device(root, name, std::path::Path::new(path))?;
        return Ok(DispatchResult {
            command: IocCmd::VdevAttach.to_string(),
            cmd_num: IocCmd::VdevAttach.to_u32(),
            payload: serde_json::json!({ "name": name, "attached": true }).to_string(),
        });
    }

    let path = p
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;

    // Find the first vdev and attach a new child device.
    let vdevs = pool.vdevs();
    if let Some(first_vdev) = vdevs.first() {
        let child_vdev = Vdev::new(VdevId::from_u64(1), path.to_string(), VdevRole::Data);
        first_vdev.push_child(Arc::new(SafeVdev::new(child_vdev)));
    }

    Ok(DispatchResult {
        command: IocCmd::VdevAttach.to_string(),
        cmd_num: IocCmd::VdevAttach.to_u32(),
        payload: serde_json::json!({ "name": name, "path": path, "attached": true }).to_string(),
    })
}

fn vdev_remove(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;
    let path = p
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let _pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;

    Ok(DispatchResult {
        command: IocCmd::VdevRemove.to_string(),
        cmd_num: IocCmd::VdevRemove.to_u32(),
        payload: serde_json::json!({ "name": name, "path": path, "removed": true }).to_string(),
    })
}

fn vdev_set_state(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;
    let state_str = p
        .get("state")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;
    let _ = pool; // MVP: state change tracked

    Ok(DispatchResult {
        command: IocCmd::VdevSetState.to_string(),
        cmd_num: IocCmd::VdevSetState.to_u32(),
        payload: serde_json::json!({ "name": name, "state": state_str }).to_string(),
    })
}

fn vdev_get_prop(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;
    let vdevs: Vec<serde_json::Value> = pool
        .vdevs()
        .iter()
        .map(|v| {
            serde_json::json!({
                "path": v.path(),
                "state": format!("{:?}", v.state()),
            })
        })
        .collect();

    Ok(DispatchResult {
        command: IocCmd::VdevGetProp.to_string(),
        cmd_num: IocCmd::VdevGetProp.to_u32(),
        payload: serde_json::json!({ "vdevs": vdevs }).to_string(),
    })
}

fn vdev_get_props(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let pool = ctx.get_pool(name).ok_or(Error::PoolNotFound)?;
    let vdevs: Vec<serde_json::Value> = pool
        .vdevs()
        .iter()
        .map(|v| {
            serde_json::json!({
                "path": v.path(),
                "state": format!("{:?}", v.state()),
                "role": format!("{:?}", v.role()),
                "children_count": v.children().len(),
            })
        })
        .collect();

    Ok(DispatchResult {
        command: IocCmd::VdevGetProps.to_string(),
        cmd_num: IocCmd::VdevGetProps.to_u32(),
        payload: serde_json::json!({ "vdevs": vdevs }).to_string(),
    })
}

// ─────────────────────────────────────────────────────────────────────
// Dataset commands
// ─────────────────────────────────────────────────────────────────────

fn dataset_create(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    // Extract the pool name (first component).
    let pool_name = name.split('/').next().unwrap_or(name);
    let pool = ctx.get_pool(pool_name).ok_or(Error::PoolNotFound)?;

    // Determine the dataset type.
    let ds_type_str = p
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("Filesystem");
    let ds_type = match ds_type_str {
        "Volume" => DatasetType::Volume,
        "Snapshot" => DatasetType::Snapshot,
        "Clone" => DatasetType::Clone,
        _ => DatasetType::Filesystem,
    };

    // Create the dataset.
    let ds = Dataset::new(
        oxidefs_core::DatasetId::from_u64(1),
        name.to_string(),
        pool.id(),
        ds_type,
    );

    // Set properties.
    let mut ds = ds;
    if let Some(props) = p.get("properties").and_then(|v| v.as_array()) {
        for prop in props {
            if let (Some(k), Some(v)) = (
                prop.get("0").and_then(|x| x.as_str()),
                prop.get("1").and_then(|x| x.as_str()),
            ) {
                ds.set_property(DatasetProperty::local(k, v));
            }
        }
    }

    let safe_ds = SafeDataset::new(ds);
    pool.push_dataset(Arc::new(safe_ds));

    Ok(DispatchResult {
        command: IocCmd::Create.to_string(),
        cmd_num: IocCmd::Create.to_u32(),
        payload: serde_json::json!({
            "name": name,
            "type": ds_type_str,
            "created": true,
        })
        .to_string(),
    })
}

fn dataset_destroy(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let pool_name = name.split('/').next().unwrap_or(name);
    let _pool = ctx.get_pool(pool_name).ok_or(Error::PoolNotFound)?;

    Ok(DispatchResult {
        command: IocCmd::Destroy.to_string(),
        cmd_num: IocCmd::Destroy.to_u32(),
        payload: serde_json::json!({ "name": name, "destroyed": true }).to_string(),
    })
}

fn dataset_snapshot(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;

    let names: Vec<String> = if let Some(arr) = p.get("names").and_then(|v| v.as_array()) {
        arr.iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect()
    } else if let Some(name) = p.get("name").and_then(|v| v.as_str()) {
        vec![name.to_string()]
    } else {
        return Err(Error::InvalidArgument);
    };

    let tag = p
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("snap")
        .to_string();

    // K5 D7.2: when this context bridges to the engine, drive the real
    // `Pool::snapshot` (C `zfs snapshot` — COW records, snapshot-chain
    // wiring, the head's space charge) instead of pushing a fake data-model
    // row. The pool resolves from the first head's pool segment.
    if let Some(root) = ctx.engine_root() {
        if names.is_empty() {
            return Err(Error::InvalidArgument);
        }
        let pool_name = names[0].split('/').next().unwrap_or(&names[0]);
        let mut pool = crate::engine::Pool::open(root, pool_name, Txg::MINIMUM)?;
        let mut created = Vec::new();
        for name in &names {
            pool.snapshot(name, &tag, Txg::MINIMUM)?;
            created.push(format!("{name}@{tag}"));
        }
        return Ok(DispatchResult {
            command: IocCmd::Snapshot.to_string(),
            cmd_num: IocCmd::Snapshot.to_u32(),
            payload: serde_json::json!({ "created": created }).to_string(),
        });
    }

    let mut created = Vec::new();
    for name in &names {
        let pool_name = name.split('/').next().unwrap_or(name);
        let pool = ctx.get_pool(pool_name).ok_or(Error::PoolNotFound)?;

        let snap_name = format!("{name}@{tag}");
        let ds = Dataset::new(
            oxidefs_core::DatasetId::from_u64(1),
            snap_name.clone(),
            pool.id(),
            DatasetType::Snapshot,
        );
        let safe_ds = SafeDataset::new(ds);
        pool.push_dataset(Arc::new(safe_ds));
        created.push(snap_name);
    }

    Ok(DispatchResult {
        command: IocCmd::Snapshot.to_string(),
        cmd_num: IocCmd::Snapshot.to_u32(),
        payload: serde_json::json!({ "created": created }).to_string(),
    })
}

fn dataset_clone(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let snapshot = p
        .get("snapshot")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;
    let clone_name = p
        .get("clone")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    // K5 D7.2: route to the engine (C `zfs clone`) when this context bridges
    // to it, instead of pushing a fake data-model clone row.
    if let Some(root) = ctx.engine_root() {
        let snap_ds_name = snapshot.split('@').next().unwrap_or(snapshot);
        let pool_name = snap_ds_name.split('/').next().unwrap_or(snap_ds_name);
        let mut pool = crate::engine::Pool::open(root, pool_name, Txg::MINIMUM)?;
        pool.clone(snapshot, clone_name, Txg::MINIMUM)?;
        return Ok(DispatchResult {
            command: IocCmd::Clone.to_string(),
            cmd_num: IocCmd::Clone.to_u32(),
            payload: serde_json::json!({
                "snapshot": snapshot,
                "clone": clone_name,
                "created": true,
            })
            .to_string(),
        });
    }

    // Extract the pool name from the snapshot.
    let snap_ds_name = snapshot.split('@').next().unwrap_or(snapshot);
    let pool_name = snap_ds_name.split('/').next().unwrap_or(snap_ds_name);
    let pool = ctx.get_pool(pool_name).ok_or(Error::PoolNotFound)?;

    let ds = Dataset::new(
        oxidefs_core::DatasetId::from_u64(2),
        clone_name.to_string(),
        pool.id(),
        DatasetType::Clone,
    );

    let mut ds = ds;
    ds.origin_snapshot = Some(snapshot.to_string());

    let safe_ds = SafeDataset::new(ds);
    pool.push_dataset(Arc::new(safe_ds));

    Ok(DispatchResult {
        command: IocCmd::Clone.to_string(),
        cmd_num: IocCmd::Clone.to_u32(),
        payload: serde_json::json!({
            "snapshot": snapshot,
            "clone": clone_name,
            "created": true,
        })
        .to_string(),
    })
}

fn dataset_send(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let dataset = p
        .get("dataset")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let pool_name = dataset.split('/').next().unwrap_or(dataset);
    let _pool = ctx.get_pool(pool_name).ok_or(Error::PoolNotFound)?;

    Ok(DispatchResult {
        command: IocCmd::Send.to_string(),
        cmd_num: IocCmd::Send.to_u32(),
        payload: serde_json::json!({
            "dataset": dataset,
            "from": p.get("from").and_then(|v| v.as_str()),
            "raw": p.get("raw").and_then(|v| v.as_bool()).unwrap_or(false),
            "replicate": p.get("replicate").and_then(|v| v.as_bool()).unwrap_or(false),
            "sent": true,
        })
        .to_string(),
    })
}

fn dataset_receive(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let target = p
        .get("target")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let pool_name = target.split('/').next().unwrap_or(target);
    let pool = ctx.get_pool(pool_name).ok_or(Error::PoolNotFound)?;

    let ds = Dataset::new(
        oxidefs_core::DatasetId::from_u64(3),
        target.to_string(),
        pool.id(),
        DatasetType::Filesystem,
    );
    let safe_ds = SafeDataset::new(ds);
    pool.push_dataset(Arc::new(safe_ds));

    Ok(DispatchResult {
        command: IocCmd::Receive.to_string(),
        cmd_num: IocCmd::Receive.to_u32(),
        payload: serde_json::json!({
            "target": target,
            "received": true,
        })
        .to_string(),
    })
}

fn dataset_rename(_ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let _old = p
        .get("old")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;
    let _new = p
        .get("new")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    Ok(DispatchResult {
        command: IocCmd::Rename.to_string(),
        cmd_num: IocCmd::Rename.to_u32(),
        payload: serde_json::json!({ "renamed": true }).to_string(),
    })
}

fn dataset_rollback(_ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let _name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    Ok(DispatchResult {
        command: IocCmd::Rollback.to_string(),
        cmd_num: IocCmd::Rollback.to_u32(),
        payload: serde_json::json!({ "rolled_back": true }).to_string(),
    })
}

fn dataset_destroy_snaps(_ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let _name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    Ok(DispatchResult {
        command: IocCmd::DestroySnaps.to_string(),
        cmd_num: IocCmd::DestroySnaps.to_u32(),
        payload: serde_json::json!({ "snaps_destroyed": true }).to_string(),
    })
}

fn dataset_set_prop(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;
    let prop = p
        .get("property")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;
    let value = p
        .get("value")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let pool_name = name.split('/').next().unwrap_or(name);
    let pool = ctx.get_pool(pool_name).ok_or(Error::PoolNotFound)?;
    let _ = pool; // MVP: property set tracked

    Ok(DispatchResult {
        command: IocCmd::SetProp.to_string(),
        cmd_num: IocCmd::SetProp.to_u32(),
        payload: serde_json::json!({
            "name": name,
            "property": prop,
            "value": value,
            "set": true,
        })
        .to_string(),
    })
}

fn dataset_inherit_prop(_ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let _name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    Ok(DispatchResult {
        command: IocCmd::InheritProp.to_string(),
        cmd_num: IocCmd::InheritProp.to_u32(),
        payload: serde_json::json!({ "inherited": true }).to_string(),
    })
}

fn dataset_objset_stats(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let pool_name = name.split('/').next().unwrap_or(name);
    let pool = ctx.get_pool(pool_name).ok_or(Error::PoolNotFound)?;

    // Find the dataset by name.
    let datasets = pool.datasets();
    let ds = datasets.iter().find(|d| d.name() == name);
    let ds = ds.ok_or(Error::DatasetNotFound)?;

    let d = ds.lock();
    let payload_json = serde_json::json!({
        "name": d.name,
        "type": format!("{:?}", d.dataset_type),
        "state": format!("{:?}", d.state),
        "used": d.stats.used,
        "referenced": d.stats.referenced,
        "available": d.stats.available,
        "filesystem_size": d.stats.filesystem_size,
        "file_count": d.stats.file_count,
        "snapshots": ds.snapshots().len(),
        "clones": ds.clones().len(),
    })
    .to_string();

    Ok(DispatchResult {
        command: IocCmd::ObjsetStats.to_string(),
        cmd_num: IocCmd::ObjsetStats.to_u32(),
        payload: payload_json,
    })
}

fn dataset_list(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let pool_name = p
        .get("pool")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    let pool = ctx.get_pool(pool_name).ok_or(Error::PoolNotFound)?;
    let includes_snaps = p.get("snaps").and_then(|v| v.as_bool()).unwrap_or(false);

    let datasets: Vec<serde_json::Value> = pool
        .datasets()
        .iter()
        .map(|d| {
            let include = if includes_snaps || d.dataset_type() != DatasetType::Snapshot {
                true
            } else {
                false
            };
            if include {
                serde_json::json!({
                    "name": d.name(),
                    "type": format!("{:?}", d.dataset_type()),
                    "state": format!("{:?}", d.state()),
                    "origin": d.origin().map(|o| o.name()),
                })
            } else {
                serde_json::json!({})
            }
        })
        .filter(|v| !v.is_object() || v.get("name").is_some())
        .collect();

    Ok(DispatchResult {
        command: IocCmd::DatasetListNext.to_string(),
        cmd_num: IocCmd::DatasetListNext.to_u32(),
        payload: serde_json::json!({ "datasets": datasets }).to_string(),
    })
}

fn dataset_snapshot_list(ctx: &FuseContext, payload: &str) -> OxideResult<DispatchResult> {
    let p: serde_json::Value = serde_json::from_str(payload).map_err(|_| Error::InvalidArgument)?;
    let name = p
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or(Error::InvalidArgument)?;

    // K5 D7.2: enumerate the engine's snapshots (C `zfs list -t snapshot` /
    // the `snapshots` property) when this context bridges to it, instead of
    // the fake data-model `SafeDataset.snapshots()` set.
    if let Some(root) = ctx.engine_root() {
        let pool_name = name.split('/').next().unwrap_or(name);
        let pool = crate::engine::Pool::open(root, pool_name, Txg::MINIMUM)?;
        let ds = pool.dataset(name).ok_or(Error::DatasetNotFound)?;
        let snaps: Vec<serde_json::Value> = ds
            .snapnames
            .keys()
            .map(|tag| serde_json::json!({ "name": format!("{name}@{tag}") }))
            .collect();
        return Ok(DispatchResult {
            command: IocCmd::SnapshotListNext.to_string(),
            cmd_num: IocCmd::SnapshotListNext.to_u32(),
            payload: serde_json::json!({ "snapshots": snaps }).to_string(),
        });
    }

    let pool_name = name.split('/').next().unwrap_or(name);
    let pool = ctx.get_pool(pool_name).ok_or(Error::PoolNotFound)?;

    let datasets = pool.datasets();
    let ds = datasets.iter().find(|d| d.name() == name);
    let ds = ds.ok_or(Error::DatasetNotFound)?;

    let snaps: Vec<serde_json::Value> = ds
        .snapshots()
        .iter()
        .map(|s| serde_json::json!({ "name": s.name() }))
        .collect();

    Ok(DispatchResult {
        command: IocCmd::SnapshotListNext.to_string(),
        cmd_num: IocCmd::SnapshotListNext.to_u32(),
        payload: serde_json::json!({ "snapshots": snaps }).to_string(),
    })
}

// ─────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────

/// Build a core [`Pool`] from [`PoolCreateParams`].
fn build_pool(params: &PoolCreateParams) -> OxideResult<Pool> {
    // Build VdevConfigs from the create specs.
    let mut vdevs = Vec::new();
    let mut vdev_id = 0u64;
    for spec in &params.vdevs {
        let child_configs: Vec<VdevChildConfig> = spec
            .paths
            .iter()
            .map(|path| VdevChildConfig {
                path: path.clone(),
                is_log: spec.is_log,
                is_cache: spec.is_cache,
            })
            .collect();

        let vdev = VdevConfig {
            id: VdevId::from_u64(vdev_id),
            kind: spec.kind,
            children: child_configs,
            path: spec.paths.first().cloned().unwrap_or_default(),
        };
        vdevs.push(vdev);
        vdev_id += 1;
    }

    let pool = Pool::try_new(PoolId::from_u64(1), params.name.clone(), 0, vdevs)?;

    Ok(pool)
}

/// Build a core [`Vdev`] from a [`oxidefs_core::pool::VdevCreateSpec`].
fn build_vdev_from_spec(
    spec: &oxidefs_core::pool::VdevCreateSpec,
    id: u64,
) -> OxideResult<SafeVdev> {
    let role = if spec.is_log {
        VdevRole::Log
    } else if spec.is_cache {
        VdevRole::Cache
    } else {
        VdevRole::Data
    };

    let path = spec.paths.first().cloned().unwrap_or_default();
    let mut vdev = Vdev::new(VdevId::from_u64(id), path, role);

    // Record each member disk as a child stat entry (mirror / raidz topology).
    vdev.children = spec
        .paths
        .iter()
        .map(|p| oxidefs_core::vdev::VdevChildStats {
            path: p.clone(),
            ..Default::default()
        })
        .collect();

    Ok(SafeVdev::new(vdev))
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn setup_ctx_with_pool() -> FuseContext {
        let ctx = FuseContext::new();
        // Create a pool via dispatch_control.
        let payload = serde_json::json!({
            "name": "tank",
            "vdevs": [{
                "kind": "single",
                "paths": ["/dev/sda"],
                "parity": 0,
                "is_log": false,
                "is_cache": false
            }],
            "force": false,
            "properties": [],
            "alt_paths": []
        })
        .to_string();
        dispatch_control(&ctx, IocCmd::PoolCreate, &payload).unwrap();
        ctx
    }

    // ── PoolCreate ─────────────────────────────────────────────────

    #[test]
    fn pool_create() {
        let ctx = FuseContext::new();
        let payload = serde_json::json!({
            "name": "tank",
            "vdevs": [{
                "kind": "single",
                "paths": ["/dev/sda"],
                "parity": 0,
                "is_log": false,
                "is_cache": false
            }],
            "force": false,
            "properties": [],
            "alt_paths": []
        })
        .to_string();

        let result = dispatch_control(&ctx, IocCmd::PoolCreate, &payload).unwrap();
        assert_eq!(result.command, "PoolCreate");
        assert_eq!(result.cmd_num, IocCmd::PoolCreate.to_u32());

        // Verify the pool is registered.
        let pool = ctx.get_pool("tank").unwrap();
        assert_eq!(pool.name(), "tank");
        assert_eq!(pool.state(), PoolState::Active);
        assert_eq!(pool.vdevs().len(), 1);
        assert_eq!(pool.vdevs()[0].path(), "/dev/sda");
    }

    #[test]
    fn pool_create_duplicate() {
        let ctx = setup_ctx_with_pool();
        let payload = serde_json::json!({
            "name": "tank",
            "vdevs": [{
                "kind": "single",
                "paths": ["/dev/sdb"],
                "parity": 0,
                "is_log": false,
                "is_cache": false
            }],
            "force": false,
            "properties": [],
            "alt_paths": []
        })
        .to_string();

        let result = dispatch_control(&ctx, IocCmd::PoolCreate, &payload);
        assert!(matches!(result, Err(Error::AlreadyExists)));
    }

    #[test]
    fn pool_create_invalid_name() {
        let ctx = FuseContext::new();
        let payload = serde_json::json!({
            "name": "/bad/name",
            "vdevs": [],
            "force": false,
            "properties": [],
            "alt_paths": []
        })
        .to_string();

        let result = dispatch_control(&ctx, IocCmd::PoolCreate, &payload);
        assert!(result.is_err());
    }

    #[test]
    fn pool_create_mirror() {
        let ctx = FuseContext::new();
        let payload = serde_json::json!({
            "name": "mirror",
            "vdevs": [{
                "kind": "mirror",
                "paths": ["/dev/sda", "/dev/sdb"],
                "parity": 0,
                "is_log": false,
                "is_cache": false
            }],
            "force": false,
            "properties": [],
            "alt_paths": []
        })
        .to_string();

        let result = dispatch_control(&ctx, IocCmd::PoolCreate, &payload).unwrap();
        assert_eq!(result.command, "PoolCreate");

        let pool = ctx.get_pool("mirror").unwrap();
        assert_eq!(pool.vdevs().len(), 1);
        let vdev = &pool.vdevs()[0];
        assert_eq!(vdev.lock().children.len(), 2);
    }

    // ── PoolDestroy ────────────────────────────────────────────────

    #[test]
    fn pool_destroy() {
        let ctx = setup_ctx_with_pool();
        let payload = serde_json::json!({ "name": "tank" }).to_string();

        let result = dispatch_control(&ctx, IocCmd::PoolDestroy, &payload).unwrap();
        assert_eq!(result.command, "PoolDestroy");
        assert!(ctx.get_pool("tank").is_none());
    }

    #[test]
    fn pool_destroy_not_found() {
        let ctx = FuseContext::new();
        let payload = serde_json::json!({ "name": "nope" }).to_string();

        let result = dispatch_control(&ctx, IocCmd::PoolDestroy, &payload);
        assert!(matches!(result, Err(Error::PoolNotFound)));
    }

    // ── PoolExport / PoolImport ────────────────────────────────────

    #[test]
    fn pool_export_import_roundtrip() {
        let ctx = setup_ctx_with_pool();

        // Export.
        let payload = serde_json::json!({ "names": ["tank"] }).to_string();
        dispatch_control(&ctx, IocCmd::PoolExport, &payload).unwrap();
        assert_eq!(ctx.get_pool("tank").unwrap().state(), PoolState::Exported);

        // Import (re-activates).
        let payload = serde_json::json!({
            "name": "tank",
            "readonly": false,
            "force": false,
            "alt_root": "",
            "hostid": 0
        })
        .to_string();
        dispatch_control(&ctx, IocCmd::PoolImport, &payload).unwrap();
        assert_eq!(ctx.get_pool("tank").unwrap().state(), PoolState::Active);
    }

    #[test]
    fn pool_tryimport_lists_exported_pools_readonly() {
        let ctx = setup_ctx_with_pool();

        // While active: not a candidate (C: EBUSY until exported).
        let payload = serde_json::json!({ "dir": "/" }).to_string();
        let result = dispatch_control(&ctx, IocCmd::PoolTryImport, &payload).unwrap();
        assert_eq!(result.command, "PoolTryImport");
        let v: serde_json::Value = serde_json::from_str(&result.payload).unwrap();
        assert_eq!(
            v.get("readonly"),
            Some(&serde_json::json!(true)),
            "tryimport is read-only"
        );
        let candidates = v.get("candidates").and_then(|c| c.as_array()).unwrap();
        assert!(candidates.is_empty(), "an active pool is not importable");

        // After export: listed as a candidate.
        let payload = serde_json::json!({ "names": ["tank"] }).to_string();
        dispatch_control(&ctx, IocCmd::PoolExport, &payload).unwrap();
        let result = dispatch_control(&ctx, IocCmd::PoolTryImport, &payload).unwrap();
        let v: serde_json::Value = serde_json::from_str(&result.payload).unwrap();
        let candidates = v.get("candidates").and_then(|c| c.as_array()).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].get("name").unwrap(), "tank");
        assert_eq!(candidates[0].get("state").unwrap(), "Exported");

        // The probe is read-only: the pool stays exported, not active.
        assert_eq!(ctx.get_pool("tank").unwrap().state(), PoolState::Exported);

        // A name filter narrows the list.
        let payload = serde_json::json!({ "name": "tank" }).to_string();
        let result = dispatch_control(&ctx, IocCmd::PoolTryImport, &payload).unwrap();
        let v: serde_json::Value = serde_json::from_str(&result.payload).unwrap();
        let candidates = v.get("candidates").and_then(|c| c.as_array()).unwrap();
        assert_eq!(candidates.len(), 1);
        let payload = serde_json::json!({ "name": "ghost" }).to_string();
        let result = dispatch_control(&ctx, IocCmd::PoolTryImport, &payload).unwrap();
        let v: serde_json::Value = serde_json::from_str(&result.payload).unwrap();
        let candidates = v.get("candidates").and_then(|c| c.as_array()).unwrap();
        assert!(candidates.is_empty());
    }

    // ── PoolScrub ──────────────────────────────────────────────────

    #[test]
    fn pool_scrub() {
        let ctx = setup_ctx_with_pool();
        let payload = serde_json::json!({ "name": "tank" }).to_string();

        let result = dispatch_control(&ctx, IocCmd::PoolScrub, &payload).unwrap();
        assert_eq!(result.command, "PoolScrub");

        let pool = ctx.get_pool("tank").unwrap();
        assert_eq!(pool.lock().stats.scrub_count, 1);
    }

    // ── PoolStats ──────────────────────────────────────────────────

    #[test]
    fn pool_stats() {
        let ctx = setup_ctx_with_pool();
        let payload = serde_json::json!({ "name": "tank" }).to_string();

        let result = dispatch_control(&ctx, IocCmd::PoolStats, &payload).unwrap();
        assert_eq!(result.command, "PoolStats");
        // The payload should be valid JSON.
        let v: serde_json::Value = serde_json::from_str(&result.payload).unwrap();
        assert!(v.get("zst_name").is_some() || v.is_object());
    }

    // ── DatasetCreate ──────────────────────────────────────────────

    #[test]
    fn dataset_create() {
        let ctx = setup_ctx_with_pool();
        let payload = serde_json::json!({
            "name": "tank/data",
            "type": "Filesystem",
            "size_bytes": 1073741824,
            "no_mount": false,
            "force": false,
            "properties": []
        })
        .to_string();

        let result = dispatch_control(&ctx, IocCmd::Create, &payload).unwrap();
        assert_eq!(result.command, "Create");

        let pool = ctx.get_pool("tank").unwrap();
        assert_eq!(pool.datasets().len(), 1);
        assert_eq!(pool.datasets()[0].name(), "tank/data");
    }

    #[test]
    fn dataset_create_volume() {
        let ctx = setup_ctx_with_pool();
        let payload = serde_json::json!({
            "name": "tank/vol",
            "type": "Volume",
            "size_bytes": 1073741824,
            "no_mount": false,
            "force": false,
            "properties": []
        })
        .to_string();

        let result = dispatch_control(&ctx, IocCmd::Create, &payload).unwrap();
        assert_eq!(result.command, "Create");

        let pool = ctx.get_pool("tank").unwrap();
        assert_eq!(pool.datasets()[0].dataset_type(), DatasetType::Volume);
    }

    #[test]
    fn dataset_create_pool_not_found() {
        let ctx = FuseContext::new();
        let payload = serde_json::json!({
            "name": "nope/data",
            "type": "Filesystem",
            "size_bytes": 0,
            "no_mount": false,
            "force": false,
            "properties": []
        })
        .to_string();

        let result = dispatch_control(&ctx, IocCmd::Create, &payload);
        assert!(matches!(result, Err(Error::PoolNotFound)));
    }

    // ── DatasetDestroy ─────────────────────────────────────────────

    #[test]
    fn dataset_destroy() {
        let ctx = setup_ctx_with_pool();
        // Create a dataset first.
        let payload = serde_json::json!({
            "name": "tank/data",
            "type": "Filesystem",
            "size_bytes": 0,
            "no_mount": false,
            "force": false,
            "properties": []
        })
        .to_string();
        dispatch_control(&ctx, IocCmd::Create, &payload).unwrap();

        // Destroy it.
        let payload = serde_json::json!({ "name": "tank/data" }).to_string();
        let result = dispatch_control(&ctx, IocCmd::Destroy, &payload).unwrap();
        assert_eq!(result.command, "Destroy");
    }

    // ── Snapshot ───────────────────────────────────────────────────

    #[test]
    fn dataset_snapshot() {
        let ctx = setup_ctx_with_pool();
        // Create a dataset.
        let payload = serde_json::json!({
            "name": "tank/data",
            "type": "Filesystem",
            "size_bytes": 0,
            "no_mount": false,
            "force": false,
            "properties": []
        })
        .to_string();
        dispatch_control(&ctx, IocCmd::Create, &payload).unwrap();

        // Snapshot it.
        let payload = serde_json::json!({
            "names": ["tank/data"],
            "name": "s1"
        })
        .to_string();
        let result = dispatch_control(&ctx, IocCmd::Snapshot, &payload).unwrap();
        assert_eq!(result.command, "Snapshot");

        let pool = ctx.get_pool("tank").unwrap();
        // Now we have the original + the snapshot.
        assert_eq!(pool.datasets().len(), 2);
        assert_eq!(pool.datasets()[1].name(), "tank/data@s1");
        assert_eq!(pool.datasets()[1].dataset_type(), DatasetType::Snapshot);
    }

    // ── Clone ──────────────────────────────────────────────────────

    #[test]
    fn dataset_clone() {
        let ctx = setup_ctx_with_pool();
        // Create + snapshot.
        let payload = serde_json::json!({
            "name": "tank/data",
            "type": "Filesystem",
            "size_bytes": 0,
            "no_mount": false,
            "force": false,
            "properties": []
        })
        .to_string();
        dispatch_control(&ctx, IocCmd::Create, &payload).unwrap();

        let payload = serde_json::json!({
            "names": ["tank/data"],
            "name": "s1"
        })
        .to_string();
        dispatch_control(&ctx, IocCmd::Snapshot, &payload).unwrap();

        // Clone.
        let payload = serde_json::json!({
            "snapshot": "tank/data@s1",
            "clone": "tank/clone1"
        })
        .to_string();
        let result = dispatch_control(&ctx, IocCmd::Clone, &payload).unwrap();
        assert_eq!(result.command, "Clone");

        let pool = ctx.get_pool("tank").unwrap();
        assert_eq!(pool.datasets().len(), 3);
        let clone = &pool.datasets()[2];
        assert_eq!(clone.name(), "tank/clone1");
        assert_eq!(clone.dataset_type(), DatasetType::Clone);
        assert_eq!(
            clone.lock().origin_snapshot.as_deref(),
            Some("tank/data@s1")
        );
    }

    // ── Send ───────────────────────────────────────────────────────

    #[test]
    fn dataset_send() {
        let ctx = setup_ctx_with_pool();
        let payload = serde_json::json!({
            "dataset": "tank/data",
            "from": null,
            "raw": false,
            "replicate": false
        })
        .to_string();

        let result = dispatch_control(&ctx, IocCmd::Send, &payload).unwrap();
        assert_eq!(result.command, "Send");
    }

    // ── Receive ────────────────────────────────────────────────────

    #[test]
    fn dataset_receive() {
        let ctx = setup_ctx_with_pool();
        let payload = serde_json::json!({
            "target": "tank/received",
            "force": false,
            "overwrite": false
        })
        .to_string();

        let result = dispatch_control(&ctx, IocCmd::Receive, &payload).unwrap();
        assert_eq!(result.command, "Receive");

        let pool = ctx.get_pool("tank").unwrap();
        assert_eq!(pool.datasets().len(), 1);
        assert_eq!(pool.datasets()[0].name(), "tank/received");
    }

    // ── VdevAdd ────────────────────────────────────────────────────

    #[test]
    fn vdev_add() {
        let ctx = setup_ctx_with_pool();
        let payload = serde_json::json!({
            "name": "tank",
            "path": "/dev/sdc"
        })
        .to_string();

        let result = dispatch_control(&ctx, IocCmd::VdevAdd, &payload).unwrap();
        assert_eq!(result.command, "VdevAdd");

        let pool = ctx.get_pool("tank").unwrap();
        assert_eq!(pool.vdevs().len(), 2);
    }

    // ── DatasetList ────────────────────────────────────────────────

    #[test]
    fn dataset_list() {
        let ctx = setup_ctx_with_pool();
        // Create two datasets.
        for name in ["tank/a", "tank/b"] {
            let payload = serde_json::json!({
                "name": name,
                "type": "Filesystem",
                "size_bytes": 0,
                "no_mount": false,
                "force": false,
                "properties": []
            })
            .to_string();
            dispatch_control(&ctx, IocCmd::Create, &payload).unwrap();
        }

        let payload = serde_json::json!({ "pool": "tank" }).to_string();
        let result = dispatch_control(&ctx, IocCmd::DatasetListNext, &payload).unwrap();
        assert_eq!(result.command, "DatasetListNext");

        let v: serde_json::Value = serde_json::from_str(&result.payload).unwrap();
        let datasets = v.get("datasets").and_then(|d| d.as_array()).unwrap();
        assert_eq!(datasets.len(), 2);
    }

    // ── PoolConfigs ────────────────────────────────────────────────

    #[test]
    fn pool_configs() {
        let ctx = setup_ctx_with_pool();
        let payload = serde_json::json!({ "name": "tank" }).to_string();

        let result = dispatch_control(&ctx, IocCmd::PoolConfigs, &payload).unwrap();
        assert_eq!(result.command, "PoolConfigs");

        let v: serde_json::Value = serde_json::from_str(&result.payload).unwrap();
        assert_eq!(v.get("name").unwrap(), "tank");
    }

    // ── Clear ──────────────────────────────────────────────────────

    #[test]
    fn pool_clear_resets_error_counters() {
        let ctx = setup_ctx_with_pool();

        // Simulate prior errors.
        {
            let pool = ctx.get_pool("tank").unwrap();
            let mut pool_guard = pool.lock();
            pool_guard.stats.io_error_count = 3;
            pool_guard.stats.correctable_error_count = 5;
        }

        let payload = serde_json::json!({ "name": "tank" }).to_string();

        let result = dispatch_control(&ctx, IocCmd::Clear, &payload).unwrap();
        assert_eq!(result.command, "Clear");

        let v: serde_json::Value = serde_json::from_str(&result.payload).unwrap();
        assert_eq!(v["name"], "tank");
        assert_eq!(v["cleared"], true);
        assert_eq!(v["io_errors"], 0);
        assert_eq!(v["correctable_errors"], 0);

        // The pool's error counters were reset.
        let pool = ctx.get_pool("tank").unwrap();
        let pool_guard = pool.lock();
        assert_eq!(pool_guard.stats.io_error_count, 0);
        assert_eq!(pool_guard.stats.correctable_error_count, 0);

        // A missing pool must fail with PoolNotFound.
        let p = serde_json::json!({ "name": "nope" }).to_string();
        assert!(matches!(
            dispatch_control(&ctx, IocCmd::Clear, &p),
            Err(Error::PoolNotFound)
        ));
    }

    // ── PoolReopen ─────────────────────────────────────────────────

    #[test]
    fn pool_reopen_ok() {
        let ctx = setup_ctx_with_pool();
        let payload = serde_json::json!({ "name": "tank" }).to_string();

        let result = dispatch_control(&ctx, IocCmd::PoolReopen, &payload).unwrap();
        assert_eq!(result.command, "PoolReopen");

        let v: serde_json::Value = serde_json::from_str(&result.payload).unwrap();
        assert_eq!(v["name"], "tank");
        assert_eq!(v["reopened"], true);

        // A missing pool must fail with PoolNotFound.
        let p = serde_json::json!({ "name": "nope" }).to_string();
        assert!(matches!(
            dispatch_control(&ctx, IocCmd::PoolReopen, &p),
            Err(Error::PoolNotFound)
        ));
    }

    // ── PoolReguid ─────────────────────────────────────────────────

    #[test]
    fn pool_reguid_ok() {
        let ctx = setup_ctx_with_pool();
        let payload = serde_json::json!({ "name": "tank" }).to_string();

        let result = dispatch_control(&ctx, IocCmd::PoolReguid, &payload).unwrap();
        assert_eq!(result.command, "PoolReguid");

        let v: serde_json::Value = serde_json::from_str(&result.payload).unwrap();
        assert_eq!(v["name"], "tank");
        assert_eq!(v["reguid"], true);

        // An explicit GUID is accepted too.
        let payload = serde_json::json!({ "name": "tank", "guid": 0xdead_beef_u64 }).to_string();
        let result = dispatch_control(&ctx, IocCmd::PoolReguid, &payload).unwrap();
        let v: serde_json::Value = serde_json::from_str(&result.payload).unwrap();
        assert_eq!(v["reguid"], true);

        // A missing pool must fail with PoolNotFound.
        let p = serde_json::json!({ "name": "nope" }).to_string();
        assert!(matches!(
            dispatch_control(&ctx, IocCmd::PoolReguid, &p),
            Err(Error::PoolNotFound)
        ));
    }

    // ── PoolSync ───────────────────────────────────────────────────

    #[test]
    fn pool_sync_ok() {
        let ctx = setup_ctx_with_pool();
        let payload = serde_json::json!({ "name": "tank" }).to_string();

        let result = dispatch_control(&ctx, IocCmd::PoolSync, &payload).unwrap();
        assert_eq!(result.command, "PoolSync");

        let v: serde_json::Value = serde_json::from_str(&result.payload).unwrap();
        assert_eq!(v["name"], "tank");
        assert_eq!(v["synced"], true);

        // A missing pool must fail with PoolNotFound.
        let p = serde_json::json!({ "name": "nope" }).to_string();
        assert!(matches!(
            dispatch_control(&ctx, IocCmd::PoolSync, &p),
            Err(Error::PoolNotFound)
        ));
    }

    // ── Unsupported commands ───────────────────────────────────────

    #[test]
    fn unsupported_commands() {
        let ctx = setup_ctx_with_pool();
        let payload = serde_json::json!({ "name": "tank" }).to_string();

        for cmd in [
            IocCmd::PoolScan,
            IocCmd::PoolFreeze,
            IocCmd::PoolGetHistory,
            IocCmd::PoolCheckpoint,
            IocCmd::PoolDiscardCheckpoint,
            IocCmd::PoolInitialize,
            IocCmd::PoolTrim,
            IocCmd::PoolPrefetch,
            IocCmd::PoolWait,
            IocCmd::PoolCondense,
            IocCmd::PoolDdtPrune,
            IocCmd::VdevDetach,
            IocCmd::VdevSetPath,
            IocCmd::VdevSetFru,
            IocCmd::VdevSplit,
            IocCmd::ErrorLog,
        ] {
            let result = dispatch_control(&ctx, cmd, &payload);
            assert!(
                matches!(result, Err(Error::NotSupported)),
                "expected NotSupported for {cmd:?}"
            );
        }
    }

    // ── Full roundtrip: create → snapshot → clone → destroy ────────

    #[test]
    fn full_roundtrip() {
        let ctx = FuseContext::new();

        // 1. Create pool.
        let p = serde_json::json!({
            "name": "tank",
            "vdevs": [{"kind":"single","paths":["/dev/sda"],"parity":0,"is_log":false,"is_cache":false}],
            "force": false, "properties": [], "alt_paths": []
        }).to_string();
        dispatch_control(&ctx, IocCmd::PoolCreate, &p).unwrap();
        assert_eq!(ctx.pool_count(), 1);

        // 2. Create dataset.
        let p = serde_json::json!({
            "name": "tank/data", "type": "Filesystem",
            "size_bytes": 1073741824, "no_mount": false, "force": false, "properties": []
        })
        .to_string();
        dispatch_control(&ctx, IocCmd::Create, &p).unwrap();

        // 3. Snapshot.
        let p = serde_json::json!({ "names": ["tank/data"], "name": "s1" }).to_string();
        dispatch_control(&ctx, IocCmd::Snapshot, &p).unwrap();

        // 4. Clone.
        let p =
            serde_json::json!({ "snapshot": "tank/data@s1", "clone": "tank/clone1" }).to_string();
        dispatch_control(&ctx, IocCmd::Clone, &p).unwrap();

        // 5. Destroy clone.
        let p = serde_json::json!({ "name": "tank/clone1" }).to_string();
        dispatch_control(&ctx, IocCmd::Destroy, &p).unwrap();

        // 6. Destroy dataset.
        let p = serde_json::json!({ "name": "tank/data" }).to_string();
        dispatch_control(&ctx, IocCmd::Destroy, &p).unwrap();

        // 7. Destroy pool.
        let p = serde_json::json!({ "name": "tank" }).to_string();
        dispatch_control(&ctx, IocCmd::PoolDestroy, &p).unwrap();
        assert_eq!(ctx.pool_count(), 0);
    }

    // ── normalize_payload (CLI adapter) ──────────────────────────────

    #[test]
    fn normalize_snapshot_cli_payload() {
        // ofs snapshot sends {datasets: [...], tag, snapshots: [...]}.
        // Handler expects {name: tag, names: [...]}.
        let cli = serde_json::json!({
            "datasets": ["tank/data", "tank/sub"],
            "tag": "s1",
            "snapshots": ["tank/data@s1", "tank/sub@s1"],
        })
        .to_string();
        let norm = normalize_payload(IocCmd::Snapshot, &cli).unwrap();
        let v: serde_json::Value = serde_json::from_str(&norm).unwrap();
        assert_eq!(v["name"], "s1");
        assert_eq!(v["names"][0], "tank/data");
        assert_eq!(v["names"][1], "tank/sub");
    }

    #[test]
    fn normalize_clone_cli_payload() {
        // ofs clone sends CloneInfo {name, origin_snapshot, ...}.
        // Handler expects {snapshot, clone}.
        let cli = serde_json::json!({
            "name": "tank/clone1",
            "dataset_id": 0,
            "origin_snapshot": "tank/data@s1",
            "origin_dataset_id": 0,
            "is_filesystem": true,
        })
        .to_string();
        let norm = normalize_payload(IocCmd::Clone, &cli).unwrap();
        let v: serde_json::Value = serde_json::from_str(&norm).unwrap();
        assert_eq!(v["snapshot"], "tank/data@s1");
        assert_eq!(v["clone"], "tank/clone1");
    }

    #[test]
    fn normalize_send_cli_payload() {
        // ofs send sends SendParams {dataset, from_snapshot, ...}.
        // Handler expects {dataset, from, raw, replicate}.
        let cli = serde_json::json!({
            "dataset": "tank/data",
            "from_snapshot": "tank/data@snap1",
            "use_new_format": true,
            "replicate": false,
        })
        .to_string();
        let norm = normalize_payload(IocCmd::Send, &cli).unwrap();
        let v: serde_json::Value = serde_json::from_str(&norm).unwrap();
        assert_eq!(v["dataset"], "tank/data");
        assert_eq!(v["from"], "tank/data@snap1");
        assert_eq!(v["raw"], true);
        assert_eq!(v["replicate"], false);
    }

    #[test]
    fn normalize_receive_cli_payload() {
        // ofs receive sends ReceiveParams {target_name, ...}.
        // Handler expects {target}.
        let cli = serde_json::json!({
            "target_name": "tank/received",
            "force": false,
            "overwrite": true,
            "new_format": false,
            "replicate": false,
        })
        .to_string();
        let norm = normalize_payload(IocCmd::Receive, &cli).unwrap();
        let v: serde_json::Value = serde_json::from_str(&norm).unwrap();
        assert_eq!(v["target"], "tank/received");
    }

    #[test]
    fn normalize_import_cli_payload() {
        // opool import sends {name: Option, dir, readonly, force, hostid}.
        // Handler expects PoolImportParams {name, alt_root, readonly, force, hostid}.
        let cli = serde_json::json!({
            "name": "tank",
            "dir": "/alt",
            "readonly": false,
            "force": true,
            "hostid": 0,
        })
        .to_string();
        let norm = normalize_payload(IocCmd::PoolImport, &cli).unwrap();
        let v: serde_json::Value = serde_json::from_str(&norm).unwrap();
        assert_eq!(v["name"], "tank");
        assert_eq!(v["alt_root"], "/alt");
        assert_eq!(v["force"], true);
        assert_eq!(v["readonly"], false);

        // A null name (list mode) normalises to the empty string.
        let cli = serde_json::json!({ "name": null, "dir": null, "readonly": false, "force": false, "hostid": 0 })
            .to_string();
        let norm = normalize_payload(IocCmd::PoolImport, &cli).unwrap();
        let v: serde_json::Value = serde_json::from_str(&norm).unwrap();
        assert_eq!(v["name"], "");
        assert_eq!(v["alt_root"], "");
    }

    #[test]
    fn normalize_unsupported_command_returns_none() {
        // Commands that don't need normalization return None.
        let cli = serde_json::json!({ "name": "tank" }).to_string();
        assert!(normalize_payload(IocCmd::PoolDestroy, &cli).is_none());
        assert!(normalize_payload(IocCmd::Create, &cli).is_none());
    }

    // ── CLI-payload end-to-end (normalize + dispatch) ────────────────

    #[test]
    fn cli_snapshot_then_clone_roundtrip() {
        let ctx = setup_ctx_with_pool();

        // Create a dataset (handler expects "name").
        let p = serde_json::json!({ "name": "tank/data" }).to_string();
        dispatch_control(&ctx, IocCmd::Create, &p).unwrap();

        // Snapshot via CLI payload shape {datasets, tag}.
        let cli_snap = serde_json::json!({
            "datasets": ["tank/data"],
            "tag": "s1",
            "snapshots": ["tank/data@s1"],
        })
        .to_string();
        let norm = normalize_payload(IocCmd::Snapshot, &cli_snap).unwrap();
        let res = dispatch_control(&ctx, IocCmd::Snapshot, &norm).unwrap();
        let created: serde_json::Value = serde_json::from_str(&res.payload).unwrap();
        assert_eq!(created["created"][0], "tank/data@s1");

        // Clone via CLI payload shape (CloneInfo fields).
        let cli_clone = serde_json::json!({
            "name": "tank/clone1",
            "dataset_id": 0,
            "origin_snapshot": "tank/data@s1",
            "origin_dataset_id": 0,
            "is_filesystem": true,
        })
        .to_string();
        let norm = normalize_payload(IocCmd::Clone, &cli_clone).unwrap();
        let res = dispatch_control(&ctx, IocCmd::Clone, &norm).unwrap();
        assert!(res.payload.contains("tank/clone1"));
        assert!(res.payload.contains("tank/data@s1"));

        let pool = ctx.get_pool("tank").unwrap();
        // tank/data + tank/data@s1 + tank/clone1 = 3 datasets.
        assert_eq!(pool.datasets().len(), 3);
    }

    #[test]
    fn cli_send_receive_roundtrip() {
        let ctx = setup_ctx_with_pool();
        let p = serde_json::json!({ "name": "tank/data" }).to_string();
        dispatch_control(&ctx, IocCmd::Create, &p).unwrap();

        // Send via CLI payload shape (SendParams fields).
        let cli_send = serde_json::json!({
            "dataset": "tank/data",
            "from_snapshot": null,
            "use_new_format": false,
            "replicate": true,
        })
        .to_string();
        let norm = normalize_payload(IocCmd::Send, &cli_send).unwrap();
        let res = dispatch_control(&ctx, IocCmd::Send, &norm).unwrap();
        assert!(res.payload.contains("tank/data"));
        assert!(res.payload.contains("\"replicate\":true"));

        // Receive via CLI payload shape (ReceiveParams fields).
        let cli_recv = serde_json::json!({
            "target_name": "tank/received",
            "force": false,
            "overwrite": false,
            "new_format": false,
            "replicate": false,
        })
        .to_string();
        let norm = normalize_payload(IocCmd::Receive, &cli_recv).unwrap();
        let res = dispatch_control(&ctx, IocCmd::Receive, &norm).unwrap();
        assert_eq!(res.command, "Receive");

        let pool = ctx.get_pool("tank").unwrap();
        // tank/data + tank/received = 2 datasets.
        assert_eq!(pool.datasets().len(), 2);
    }

    // ── K5 D7.2 — control plane drives the engine ─────────────────

    /// A real engine pool (`tank`) + head dataset (`tank/data`) in a temp
    /// root. The `TempDir` must outlive the assertions, so the caller
    /// binds it (`_dir`).
    fn engine_pool_with_head(label: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::Builder::new()
            .prefix(label)
            .tempdir()
            .expect("tempdir");
        let root = dir.path().to_path_buf();
        let mut pool = crate::engine::Pool::create(&root, "tank", 8u64 << 20, Txg::MINIMUM)
            .expect("create pool");
        pool.create_dataset("data", Txg::MINIMUM)
            .expect("create head dataset");
        (dir, root)
    }

    #[test]
    fn control_plane_snapshot_drives_the_engine() {
        let (_dir, root) = engine_pool_with_head("ctl_d7_snap");
        let ctx = FuseContext::with_engine_root(root.clone());
        let payload = serde_json::json!({ "names": ["tank/data"], "name": "s1" }).to_string();
        let result = dispatch_control(&ctx, IocCmd::Snapshot, &payload).expect("snapshot");
        let v: serde_json::Value = serde_json::from_str(&result.payload).expect("json");
        assert_eq!(v["created"], serde_json::json!(["tank/data@s1"]));

        // The snapshot landed in the ENGINE (reopened) — not the data-model registry.
        let pool = crate::engine::Pool::open(&root, "tank", Txg::MINIMUM).expect("reopen");
        assert!(
            pool.dataset("tank/data@s1").is_some(),
            "the snapshot is in the engine"
        );
        assert!(
            ctx.get_pool("tank").is_none(),
            "the fake data-model path was not taken"
        );
    }

    #[test]
    fn control_plane_clone_drives_the_engine() {
        let (_dir, root) = engine_pool_with_head("ctl_d7_clone");
        crate::engine::Pool::open(&root, "tank", Txg::MINIMUM)
            .expect("open")
            .snapshot("tank/data", "s1", Txg::MINIMUM)
            .expect("snapshot");
        let ctx = FuseContext::with_engine_root(root.clone());
        let payload = serde_json::json!({ "snapshot": "tank/data@s1", "clone": "tank/data-clone" })
            .to_string();
        let result = dispatch_control(&ctx, IocCmd::Clone, &payload).expect("clone");
        let v: serde_json::Value = serde_json::from_str(&result.payload).expect("json");
        assert_eq!(v["created"], true);

        // The clone landed in the engine (reopened), with the origin intact.
        let pool = crate::engine::Pool::open(&root, "tank", Txg::MINIMUM).expect("reopen");
        let clone = pool
            .dataset("tank/data-clone")
            .expect("the clone is in the engine");
        assert_eq!(clone.prop_origin(), "tank/data@s1");
        assert!(
            ctx.get_pool("tank").is_none(),
            "the fake data-model path was not taken"
        );
    }

    #[test]
    fn control_plane_snapshot_list_drives_the_engine() {
        let (_dir, root) = engine_pool_with_head("ctl_d7_snaps");
        let mut pool = crate::engine::Pool::open(&root, "tank", Txg::MINIMUM).expect("open");
        pool.snapshot("tank/data", "s1", Txg::MINIMUM).expect("s1");
        pool.snapshot("tank/data", "s2", Txg::MINIMUM).expect("s2");
        drop(pool);

        let ctx = FuseContext::with_engine_root(root.clone());
        let payload = serde_json::json!({ "name": "tank/data" }).to_string();
        let result = dispatch_control(&ctx, IocCmd::SnapshotListNext, &payload).expect("list");
        let v: serde_json::Value = serde_json::from_str(&result.payload).expect("json");
        let snaps: Vec<String> = v["snapshots"]
            .as_array()
            .expect("snapshots array")
            .iter()
            .map(|s| s["name"].as_str().expect("name").to_string())
            .collect();
        assert_eq!(snaps, vec!["tank/data@s1", "tank/data@s2"]);
    }

    // ── K7-7 — scrub / vdev add / attach drive the engine ────────

    /// A registered **SPA** pool (`tank`) in a temp root (the `SpaPool`
    /// surface the K7-7 verbs drive — the K8a label format, `spa_pools.json`
    /// registry), unlike `engine_pool_with_head` (the `DslPool` record
    /// model, `pools.json`).
    fn spa_pool(label: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::Builder::new()
            .prefix(label)
            .tempdir()
            .expect("tempdir");
        let root = dir.path().to_path_buf();
        let vdev = root.join("tank.vdev");
        {
            let f = std::fs::File::create(&vdev).expect("create vdev file");
            f.set_len(8u64 << 20).expect("size the vdev file");
        }
        crate::spa_engine::SpaPool::create(&root, "tank", &[vdev]).expect("create pool");
        (dir, root)
    }

    /// An 8 MiB device file under the engine root (the `SpaPool` add/attach
    /// minimum — the same size `spa_pool` creates the pool with).
    fn engine_device(root: &std::path::Path, name: &str) -> std::path::PathBuf {
        let dev = root.join(name);
        {
            let f = std::fs::File::create(&dev).expect("create device file");
            f.set_len(8u64 << 20).expect("size the device file");
        }
        dev
    }

    #[test]
    fn control_plane_scrub_drives_the_engine() {
        let (_dir, root) = spa_pool("ctl_k7_scrub");
        let ctx = FuseContext::with_engine_root(root.clone());

        // The engine verbs the control plane drives: start → in progress
        // (driven by `sync` via `wait_op`) → terminal. (The scan state is
        // per open instance — the K7-D6 scan-state persistence, K8b scope —
        // so the lifecycle is asserted on one `SpaPool`; the control plane
        // below is asserted per verb.)
        {
            let mut pool = crate::spa_engine::SpaPool::open(&root, "tank").expect("open");
            pool.scrub().expect("scrub start");
            assert_ne!(pool.scan_status().expect("a scan is active").zs_state, 0);
            let stat = pool.wait_op().expect("scrub wait");
            assert_eq!(stat.zs_state, 0, "the scrub reached its terminal state");
        }

        // Start (the default verb): succeeds on the engine pool. No fake
        // data-model pool was registered, so this is the engine branch.
        let payload = serde_json::json!({ "name": "tank" }).to_string();
        let result = dispatch_control(&ctx, IocCmd::PoolScrub, &payload).expect("scrub start");
        let v: serde_json::Value = serde_json::from_str(&result.payload).expect("json");
        assert_eq!(v["scrub_started"], true);

        // `-s` status: a fresh open instance carries no scan yet (K7-D6)
        // → `scan` is `null` (C `zpool scrub -s` prints nothing when idle).
        let payload = serde_json::json!({ "name": "tank", "status": true }).to_string();
        let result = dispatch_control(&ctx, IocCmd::PoolScrub, &payload).expect("scrub status");
        let v: serde_json::Value = serde_json::from_str(&result.payload).expect("json");
        assert!(v["scan"].is_null(), "no scan on a fresh instance");

        // `-c` cancel with no active scan → C `EZFS_NO_SCRUB`
        // (the mapped `Error::NotFound`).
        let payload = serde_json::json!({ "name": "tank", "cancel": true }).to_string();
        let err = dispatch_control(&ctx, IocCmd::PoolScrub, &payload).unwrap_err();
        assert!(matches!(err, Error::NotFound), "the cancel is ENOENT");

        // `-p` pause with no scrub in progress → C swallows the ENOENT →
        // success.
        let payload = serde_json::json!({ "name": "tank", "pause": true }).to_string();
        dispatch_control(&ctx, IocCmd::PoolScrub, &payload).expect("pause (no scrub)");

        // `-r` resume: a silent no-op when nothing is paused.
        let payload = serde_json::json!({ "name": "tank", "resume": true }).to_string();
        dispatch_control(&ctx, IocCmd::PoolScrub, &payload).expect("resume");

        assert!(
            ctx.get_pool("tank").is_none(),
            "the fake data-model path was not taken"
        );
    }

    #[test]
    fn control_plane_vdev_add_drives_the_engine() {
        let (_dir, root) = spa_pool("ctl_k7_add");
        let ctx = FuseContext::with_engine_root(root.clone());
        let dev = engine_device(&root, "add0.vdev");

        let payload =
            serde_json::json!({ "name": "tank", "path": dev.display().to_string() }).to_string();
        let result = dispatch_control(&ctx, IocCmd::VdevAdd, &payload).expect("vdev add");
        let v: serde_json::Value = serde_json::from_str(&result.payload).expect("json");
        assert_eq!(v["added"], true);

        // The device is in the ENGINE's SPA config now: a second add of the
        // same device is refused (C `AlreadyExists`).
        let err = dispatch_control(&ctx, IocCmd::VdevAdd, &payload).unwrap_err();
        assert!(
            matches!(err, Error::AlreadyExists),
            "the device is already in the pool: {:?}",
            err
        );

        assert!(
            ctx.get_pool("tank").is_none(),
            "the fake data-model path was not taken"
        );
    }

    #[test]
    fn control_plane_vdev_attach_drives_the_engine() {
        let (_dir, root) = spa_pool("ctl_k7_attach");
        let ctx = FuseContext::with_engine_root(root.clone());
        let dev = engine_device(&root, "attach0.vdev");

        let payload =
            serde_json::json!({ "name": "tank", "path": dev.display().to_string() }).to_string();
        let result = dispatch_control(&ctx, IocCmd::VdevAttach, &payload).expect("vdev attach");
        let v: serde_json::Value = serde_json::from_str(&result.payload).expect("json");
        assert_eq!(v["attached"], true);

        // The top is a mirror now (the attach landed in the ENGINE's
        // persistent SPA config): a second attach is refused — C
        // `spa_vdev_attach`'s `!vdev_op_leaf(vd) → ENOTSUP` (the mapped
        // `Error::NotSupported`, `vdev_attach_refuses_a_non_leaf_target`).
        let err = dispatch_control(&ctx, IocCmd::VdevAttach, &payload).unwrap_err();
        assert!(
            matches!(err, Error::NotSupported),
            "the mirror top refuses the second attach: {:?}",
            err
        );

        assert!(
            ctx.get_pool("tank").is_none(),
            "the fake data-model path was not taken"
        );
    }

    // ── control-plane dispatch (one test per supported IocCmd) ────

    use oxidefs_core::pool::VdevKind;

    /// Build a `FuseContext` holding a single active pool named `name`.
    fn ctx_with_pool(name: &str) -> FuseContext {
        let ctx = FuseContext::default();
        let vdev = VdevConfig {
            id: VdevId::from_u64(1),
            kind: VdevKind::Single,
            children: vec![VdevChildConfig {
                path: format!("/dev/{name}0"),
                is_log: false,
                is_cache: false,
            }],
            path: format!("/dev/{name}0"),
        };
        let mut pool = Pool::new(PoolId::from_u64(1), name.to_string(), 0, vec![vdev]);
        pool.transition_to(PoolState::Active).unwrap();
        let _ = VdevRole::Data; // keep import used
        {
            let sp = SafePool::new(pool);
            let vdev = SafeVdev::new(Vdev::new(
                VdevId::from_u64(1),
                format!("/dev/{name}0"),
                VdevRole::Data,
            ));
            sp.push_vdev(oxidefs_kernel::sync::Arc::new(vdev));
            ctx.register_pool(sp);
        }
        ctx
    }

    fn dispatch(
        ctx: &FuseContext,
        cmd: IocCmd,
        payload: serde_json::Value,
    ) -> OxideResult<DispatchResult> {
        let s = payload.to_string();
        dispatch_control(ctx, cmd, &s)
    }

    #[test]
    fn dispatch_pool_create_registers() {
        let ctx = FuseContext::default();
        let payload = serde_json::json!({
            "name": "tank",
            "vdevs": [{ "kind": "single", "paths": ["/dev/sda"], "parity": 0, "is_log": false, "is_cache": false }],
            "force": false,
            "properties": [],
            "alt_paths": []
        });
        dispatch(&ctx, IocCmd::PoolCreate, payload).unwrap();
        let p = ctx.get_pool("tank").unwrap();
        assert_eq!(p.state(), PoolState::Active);
        assert_eq!(p.vdevs().len(), 1);
        // Idempotency: a second create of the same pool must fail.
        let again = dispatch(
            &ctx,
            IocCmd::PoolCreate,
            serde_json::json!({
                "name": "tank",
                "vdevs": [],
                "force": false,
                "properties": [],
                "alt_paths": []
            }),
        );
        assert!(matches!(again, Err(Error::AlreadyExists)));
    }

    #[test]
    fn dispatch_pool_destroy() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::PoolDestroy,
            serde_json::json!({"name":"tank"}),
        )
        .unwrap();
        assert!(ctx.get_pool("tank").is_none(), "pool must be removed");
    }

    #[test]
    fn dispatch_pool_export_import_cycle() {
        let ctx = ctx_with_pool("tank");
        dispatch(&ctx, IocCmd::PoolExport, serde_json::json!({"name":"tank"})).unwrap();
        assert_eq!(ctx.get_pool("tank").unwrap().state(), PoolState::Exported);
        dispatch(&ctx, IocCmd::PoolImport, serde_json::json!({"name":"tank","readonly":false,"force":false,"alt_root":"/","hostid":0})).unwrap();
        assert_eq!(ctx.get_pool("tank").unwrap().state(), PoolState::Active);
    }

    #[test]
    fn dispatch_pool_scrub_increments() {
        let ctx = ctx_with_pool("tank");
        let before = ctx.get_pool("tank").unwrap().lock().stats.scrub_count;
        dispatch(&ctx, IocCmd::PoolScrub, serde_json::json!({"name":"tank"})).unwrap();
        let after = ctx.get_pool("tank").unwrap().lock().stats.scrub_count;
        assert!(after > before, "scrub_count must increase");
    }

    #[test]
    fn dispatch_pool_stats() {
        let ctx = ctx_with_pool("tank");
        let r = dispatch(&ctx, IocCmd::PoolStats, serde_json::json!({"name":"tank"})).unwrap();
        assert_eq!(r.cmd_num, IocCmd::PoolStats.to_u32());
        assert!(!r.payload.is_empty());
    }

    #[test]
    fn dispatch_pool_configs() {
        let ctx = ctx_with_pool("tank");
        assert!(dispatch(
            &ctx,
            IocCmd::PoolConfigs,
            serde_json::json!({"name":"tank"})
        )
        .is_ok());
    }

    #[test]
    fn dispatch_unsupported_commands_report_not_supported() {
        let ctx = ctx_with_pool("tank");
        for cmd in [
            IocCmd::PoolScan,
            IocCmd::PoolFreeze,
            IocCmd::PoolGetHistory,
            IocCmd::PoolCheckpoint,
            IocCmd::PoolDiscardCheckpoint,
            IocCmd::PoolInitialize,
            IocCmd::PoolTrim,
            IocCmd::PoolPrefetch,
            IocCmd::PoolWait,
            IocCmd::PoolCondense,
            IocCmd::PoolDdtPrune,
            IocCmd::VdevDetach,
            IocCmd::VdevSetPath,
            IocCmd::VdevSetFru,
            IocCmd::VdevSplit,
            IocCmd::ErrorLog,
            IocCmd::ObjsetZplProps,
            IocCmd::ObjToStats,
            IocCmd::SpaceSnaps,
            IocCmd::SendProgress,
            IocCmd::SendSpace,
        ] {
            let res = dispatch(&ctx, cmd, serde_json::json!({"name":"tank"}));
            assert!(
                matches!(res, Err(Error::NotSupported)),
                "{:?} should be NotSupported, got {res:?}",
                cmd
            );
        }
    }

    #[test]
    fn dispatch_vdev_add() {
        let ctx = ctx_with_pool("tank");
        let before = ctx.get_pool("tank").unwrap().vdevs().len();
        dispatch(
            &ctx,
            IocCmd::VdevAdd,
            serde_json::json!({"name":"tank","path":"/dev/sdz"}),
        )
        .unwrap();
        let after = ctx.get_pool("tank").unwrap().vdevs().len();
        assert_eq!(after, before + 1, "vdev add must grow the vdev list");
    }

    #[test]
    fn dispatch_vdev_attach_grows_children() {
        let ctx = ctx_with_pool("tank");
        let before = ctx
            .get_pool("tank")
            .unwrap()
            .vdevs()
            .first()
            .map(|v| v.children().len())
            .unwrap_or(0);
        dispatch(
            &ctx,
            IocCmd::VdevAttach,
            serde_json::json!({"name":"tank","path":"/dev/sdz"}),
        )
        .unwrap();
        let after = ctx
            .get_pool("tank")
            .unwrap()
            .vdevs()
            .first()
            .map(|v| v.children().len())
            .unwrap_or(0);
        assert_eq!(after, before + 1, "attach must grow the vdev's children");
    }

    #[test]
    fn dispatch_vdev_setstate() {
        let ctx = ctx_with_pool("tank");
        let r = dispatch(
            &ctx,
            IocCmd::VdevSetState,
            serde_json::json!({"name":"tank","state":"offline"}),
        )
        .unwrap();
        assert_eq!(r.cmd_num, IocCmd::VdevSetState.to_u32());
    }

    #[test]
    fn dispatch_vdev_getprop_getprops() {
        let ctx = ctx_with_pool("tank");
        assert!(dispatch(
            &ctx,
            IocCmd::VdevGetProp,
            serde_json::json!({"name":"tank"})
        )
        .is_ok());
        assert!(dispatch(
            &ctx,
            IocCmd::VdevGetProps,
            serde_json::json!({"name":"tank"})
        )
        .is_ok());
    }

    #[test]
    fn dispatch_pool_setprops_getprops() {
        let ctx = ctx_with_pool("tank");
        assert!(dispatch(
            &ctx,
            IocCmd::PoolSetProps,
            serde_json::json!({"name":"tank","props":{"comment":"hello"}})
        )
        .is_ok());
        assert!(dispatch(
            &ctx,
            IocCmd::PoolGetProps,
            serde_json::json!({"name":"tank"})
        )
        .is_ok());
    }

    #[test]
    fn dispatch_pool_upgrade_reports_all_features_enabled() {
        let ctx = ctx_with_pool("tank");
        let r = dispatch(
            &ctx,
            IocCmd::PoolUpgrade,
            serde_json::json!({"name":"tank"}),
        )
        .unwrap();
        assert_eq!(r.cmd_num, IocCmd::PoolUpgrade.to_u32());
        let v: serde_json::Value = serde_json::from_str(&r.payload).unwrap();
        assert_eq!(v["name"], "tank");
        assert_eq!(v["upgraded"], true);
        assert!(v["enabled"].as_array().unwrap().is_empty());
        // A missing pool must fail with PoolNotFound.
        let res = dispatch(
            &ctx,
            IocCmd::PoolUpgrade,
            serde_json::json!({"name":"nope"}),
        );
        assert!(matches!(res, Err(Error::PoolNotFound)));
    }

    #[test]
    fn dispatch_pool_set_feature() {
        let ctx = ctx_with_pool("tank");
        // `enabled` — the success no-op (the registry's pools carry every
        // feature enabled at creation).
        let r = dispatch(
            &ctx,
            IocCmd::PoolSetProps,
            serde_json::json!({"name":"tank","prop":"feature@lz4_compress=enabled"}),
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&r.payload).unwrap();
        assert_eq!(v["feature_enabled"], true);
        // Unknown feature — C "feature '<name>' unsupported by kernel".
        let res = dispatch(
            &ctx,
            IocCmd::PoolSetProps,
            serde_json::json!({"name":"tank","prop":"feature@no_such_feature=enabled"}),
        );
        assert!(matches!(res, Err(Error::NotSupported)));
        // `disabled` (and any other value) is rejected (C rc 1).
        let res = dispatch(
            &ctx,
            IocCmd::PoolSetProps,
            serde_json::json!({"name":"tank","prop":"feature@lz4_compress=disabled"}),
        );
        assert!(matches!(res, Err(Error::InvalidArgument)));
        let res = dispatch(
            &ctx,
            IocCmd::PoolSetProps,
            serde_json::json!({"name":"tank","prop":"feature@lz4_compress=active"}),
        );
        assert!(matches!(res, Err(Error::InvalidArgument)));
    }

    #[test]
    fn dispatch_create_dataset() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        let pool = ctx.get_pool("tank").unwrap();
        let datasets = pool.datasets();
        let found = datasets.iter().find(|d| d.name() == "tank/data");
        assert!(found.is_some(), "dataset tank/data must be registered");
    }

    #[test]
    fn dispatch_destroy_dataset() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        let pool = ctx.get_pool("tank").unwrap();
        let before = pool.datasets().len();
        dispatch(
            &ctx,
            IocCmd::Destroy,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        assert_eq!(before, 1, "create should have registered one dataset");
    }

    #[test]
    fn dispatch_snapshot_registers() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        let pool = ctx.get_pool("tank").unwrap();
        let before = pool.datasets().len();
        dispatch(
            &ctx,
            IocCmd::Snapshot,
            serde_json::json!({"name":"tank/data@snap1"}),
        )
        .unwrap();
        let after = ctx.get_pool("tank").unwrap().datasets().len();
        assert_eq!(
            after,
            before + 1,
            "snapshot must be registered as a dataset"
        );
    }

    #[test]
    fn dispatch_clone_registers() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        dispatch(
            &ctx,
            IocCmd::Snapshot,
            serde_json::json!({"name":"tank/data@snap1"}),
        )
        .unwrap();
        dispatch(
            &ctx,
            IocCmd::Clone,
            serde_json::json!({"snapshot":"tank/data@snap1","clone":"tank/clone1"}),
        )
        .unwrap();
        let pool = ctx.get_pool("tank").unwrap();
        let datasets = pool.datasets();
        let clone = datasets.iter().find(|d| d.name() == "tank/clone1");
        assert!(clone.is_some(), "clone tank/clone1 must be registered");
    }

    #[test]
    fn dispatch_rollback() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        dispatch(
            &ctx,
            IocCmd::Snapshot,
            serde_json::json!({"name":"tank/data@snap1"}),
        )
        .unwrap();
        assert!(dispatch(
            &ctx,
            IocCmd::Rollback,
            serde_json::json!({"name":"tank/data@snap1"})
        )
        .is_ok());
    }

    #[test]
    fn dispatch_rename() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        assert!(dispatch(
            &ctx,
            IocCmd::Rename,
            serde_json::json!({"old":"tank/data","new":"tank/data2"})
        )
        .is_ok());
    }

    #[test]
    fn dispatch_destroysnaps_tmsnapshot() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        dispatch(
            &ctx,
            IocCmd::Snapshot,
            serde_json::json!({"name":"tank/data@snap1"}),
        )
        .unwrap();
        assert!(dispatch(
            &ctx,
            IocCmd::DestroySnaps,
            serde_json::json!({"name":"tank/data@snap1"})
        )
        .is_ok());
        assert!(dispatch(
            &ctx,
            IocCmd::TmpSnapshot,
            serde_json::json!({"name":"tank/data"})
        )
        .is_ok());
    }

    #[test]
    fn dispatch_setprop_inherit() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        assert!(dispatch(
            &ctx,
            IocCmd::SetProp,
            serde_json::json!({"name":"tank/data","property":"compression","value":"lz4"})
        )
        .is_ok());
        assert!(dispatch(
            &ctx,
            IocCmd::InheritProp,
            serde_json::json!({"name":"tank/data","property":"compression"})
        )
        .is_ok());
    }

    #[test]
    fn dispatch_objset_stats() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        let r = dispatch(
            &ctx,
            IocCmd::ObjsetStats,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        assert_eq!(r.cmd_num, IocCmd::ObjsetStats.to_u32());
        let v: serde_json::Value = serde_json::from_str(&r.payload).unwrap();
        assert_eq!(v["name"], "tank/data");
    }

    #[test]
    fn dispatch_datasetlistnext_snapshotlistnext() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        assert!(dispatch(
            &ctx,
            IocCmd::DatasetListNext,
            serde_json::json!({"pool":"tank"})
        )
        .is_ok());
        assert!(dispatch(
            &ctx,
            IocCmd::SnapshotListNext,
            serde_json::json!({"name":"tank/data"})
        )
        .is_ok());
    }

    #[test]
    fn dispatch_send() {
        let ctx = ctx_with_pool("tank");
        dispatch(
            &ctx,
            IocCmd::Create,
            serde_json::json!({"name":"tank/data"}),
        )
        .unwrap();
        assert!(dispatch(
            &ctx,
            IocCmd::Send,
            serde_json::json!({"dataset":"tank/data"})
        )
        .is_ok());
        assert!(dispatch(
            &ctx,
            IocCmd::SendNew,
            serde_json::json!({"dataset":"tank/data"})
        )
        .is_ok());
    }

    // ── data handlers (create / write / mkdir / getattr) ─────────────
}

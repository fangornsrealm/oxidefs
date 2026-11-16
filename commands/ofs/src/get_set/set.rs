//! `ofs set` — set a dataset property (engine mode, C `zfs set`).
//!
//! Silent on success; a missing dataset is `cannot open …` (exit 1), and
//! read-only / unknown / bad-value rejections use the C `zfs set` wording
//! (exit 255).  The gates run in C's order: open the pool first, then parse
//! the value against the property's type, then the DSL set.
//!
//! The quota family (`userquota@` / `groupquota@` / `...objquota@` /
//! `...used@`) is routed to [`super::quota::run_set`] before the registry /
//! DSL path — the limits live on the dataset's ZPL, not the DSL (C
//! `zfs_valid_proplist`'s quota branch).

use anyhow::Result;
use oxidefs_core::{Error, Txg};
use oxidefs_server::engine::{
    prop_desc, prop_is_derived, user_prop_too_long, user_prop_valid, zvol_volsize_to_reservation,
    DslPropKind, DslPropValue,
};

use super::{cannot_open, open_pool, parse_size, quota, require_engine_mode, SetArgs};
use crate::common::validate_dataset_name;

/// `ofs set <prop>=<value> <ds>` (engine mode).
pub fn run(args: &SetArgs) -> Result<()> {
    require_engine_mode("set");
    validate_dataset_name(&args.dataset)?;
    // The quota family lives on the dataset's ZPL, not the DSL — route it
    // before the registry / DSL path (C `zfs set` opens the dataset first
    // too, so a missing dataset is the `cannot open` path ahead of the
    // property gates).
    if quota::classify_quota_prop(&args.prop).is_some() {
        return quota::run_set(&args.dataset, &args.prop, &args.raw);
    }
    // Open the pool first (C `zfs set` resolves the dataset via `zfs_for_each`
    // before `zfs_prop_set` runs the readonly / unknown / value gates) — a
    // missing pool/dataset is a `cannot open` path (exit 1), so it precedes
    // the value and property gates.
    let mut pool = open_pool(&args.dataset, "set property for");
    // C `zfs set <userprop>=<val>` (C `zfs_valid_proplist`'s user-property
    // branch, libzfs_dataset.c:1057): a valid colon-delimited name is stored
    // as a string with no type gate — silent on success. A name ≥
    // `ZAP_MAXNAMELEN` is C's `property name '<prop>' is too long` (exit 255);
    // a no-colon / bad-char name falls through to the registry gate below
    // (`invalid property`).
    if user_prop_valid(&args.prop) {
        if user_prop_too_long(&args.prop) {
            eprintln!(
                "cannot set property for '{}': property name '{}' is too long",
                args.dataset, args.prop
            );
            std::process::exit(255);
        }
        if let Err(e) = pool.set_property(
            &args.dataset,
            &args.prop,
            DslPropValue::Str(args.raw.clone()),
            Txg::MINIMUM,
        ) {
            let (code, msg) = set_error(&args.dataset, &args.prop, &args.raw, &e);
            eprintln!("{msg}");
            std::process::exit(code);
        }
        // C `zfs set`: silent on success.
        return Ok(());
    }
    // C `zfs set reservation=` / `zfs set refreservation=` (C
    // `dsl_dir_set_reservation` / `dsl_dataset_set_refreservation`): the
    // guaranteed minimum the pool keeps free for the dataset. `"none"` and
    // a literal `0` both clear the hold; a value past the pool's available
    // space is the C ENOSPC (`size is greater than available space`, exit
    // 255). (Unlike `quota` / `refquota`, the `none`-only value gate does
    // not apply here, so `0` is accepted.)
    if args.prop == "reservation" || args.prop == "refreservation" {
        let value: u64 = if args.raw.trim() == "none" {
            0
        } else {
            match parse_size(&args.prop, &args.raw) {
                Ok(v) => v,
                Err(_) => {
                    let (code, msg) = set_error(
                        &args.dataset,
                        &args.prop,
                        &args.raw,
                        &Error::InvalidArgument,
                    );
                    eprintln!("{msg}");
                    std::process::exit(code);
                }
            }
        };
        let result = if args.prop == "reservation" {
            pool.set_reservation(&args.dataset, value, Txg::MINIMUM)
        } else {
            pool.set_refreservation(&args.dataset, value, Txg::MINIMUM)
        };
        if let Err(e) = result {
            let (code, msg) = match &e {
                Error::NoSpaceLeft => (
                    255,
                    format!(
                        "cannot set property for '{}': size is greater than available space",
                        args.dataset
                    ),
                ),
                other => set_error(&args.dataset, &args.prop, &args.raw, other),
            };
            eprintln!("{msg}");
            std::process::exit(code);
        }
        // C `zfs set`: silent on success.
        return Ok(());
    }
    // C `zfs set volsize=<size> <vol>` (C `zfs_valid_proplist`,
    // libzfs_dataset.c:1194/1509-1543): the gates run in C's order — the
    // `zfs_prop_valid_for_type` type gate (a filesystem: `does not apply to
    // datasets of this type`), then the value decode (`bad numeric value`),
    // then the volume branch (`must be a multiple of volume block size
    // (<size>)`, `cannot be zero`) — all `cannot set property for '<ds>'`
    // wording, exit 255. (A missing dataset is the `cannot open` path,
    // exit 1, resolved by the pool open above.)
    if args.prop == "volsize" {
        let Some(ds) = pool.dataset(&args.dataset) else {
            let (code, msg) = cannot_open(&args.dataset);
            eprintln!("{msg}");
            std::process::exit(code);
        };
        // The type gate (C `zfs_prop_valid_for_type`, EZFS_PROPTYPE — the
        // `volsize` registry entry is `PROP_TYPE_VOL` only).
        if ds.vol_obj == 0 {
            eprintln!(
                "cannot set property for '{}': 'volsize' does not apply to datasets of this type",
                args.dataset
            );
            std::process::exit(255);
        }
        let value = match parse_size(&args.prop, &args.raw) {
            Ok(v) => v,
            Err(_) => {
                let (code, msg) = set_error(
                    &args.dataset,
                    &args.prop,
                    &args.raw,
                    &Error::InvalidArgument,
                );
                eprintln!("{msg}");
                std::process::exit(code);
            }
        };
        let volblocksize = ds.props.get_integer("volblocksize").unwrap_or(0);
        // C `zfs_add_synthetic_resv` (libzfs_dataset.c:1603-1646): capture the
        // pre-change `volsize` / `refreservation` before the mutable set — if
        // the `refreservation` currently equals the synthetic
        // `zvol_volsize_to_reservation(old_volsize)`, C re-sets it to the
        // synthetic of the new `volsize` in the same transaction (and restores
        // the old `volsize` if that reservation can't fit, libzfs_dataset.c:
        // 1871-1887).
        let old_volsize = ds.props.get_integer("volsize").unwrap_or(0);
        let old_refresv = ds.props.get_integer("refreservation").unwrap_or(0);
        // The volume branch (C, EZFS_BADPROP): multiple first, then zero —
        // C renders the block size with `zfs_nicebytes` (the `B` suffix
        // only differs below 1024, never a block size).
        if volblocksize != 0 && value % volblocksize != 0 {
            eprintln!(
                "cannot set property for '{}': 'volsize' must be a multiple of volume block size ({})",
                args.dataset,
                oxidefs_core::format::zfs_nicenum_bytes(volblocksize)
            );
            std::process::exit(255);
        }
        if value == 0 {
            eprintln!(
                "cannot set property for '{}': 'volsize' cannot be zero",
                args.dataset
            );
            std::process::exit(255);
        }
        if let Err(e) = pool.set_volsize(&args.dataset, value, Txg::MINIMUM) {
            let (code, msg) = match &e {
                // C `zfs set volsize` ENOSPC is reported against the
                // `refreservation` prop (C `zfs_setprop_error`, libzfs_util.c:
                // 551-556), so it carries the reservation aux — not the
                // generic `out of space`.
                Error::NoSpaceLeft => (
                    255,
                    format!(
                        "cannot set property for '{}': size is greater than available space",
                        args.dataset
                    ),
                ),
                other => set_error(&args.dataset, &args.prop, &args.raw, other),
            };
            eprintln!("{msg}");
            std::process::exit(code);
        }
        // C `zfs_add_synthetic_resv`: a `refreservation` that was still the
        // create-time synthetic value tracks the new `volsize` (C
        // `zvol_volsize_to_reservation` over the identity path, `ncopies == 1`).
        // A user-set `refreservation` (≠ the old synthetic) is left alone (C
        // `zfs_add_synthetic_resv`'s early return).
        if volblocksize != 0
            && old_refresv == zvol_volsize_to_reservation(old_volsize, volblocksize, 1)
        {
            let new_refresv = zvol_volsize_to_reservation(value, volblocksize, 1);
            if let Err(_e) = pool.set_refreservation(&args.dataset, new_refresv, Txg::MINIMUM) {
                // C cleanup (libzfs_dataset.c:1871-1887): the reservation
                // didn't fit — restore the old `volsize`, then report the C
                // `refreservation` ENOSPC aux.
                let _ = pool.set_volsize(&args.dataset, old_volsize, Txg::MINIMUM);
                eprintln!(
                    "cannot set property for '{}': size is greater than available space",
                    args.dataset
                );
                std::process::exit(255);
            }
        }
        // C `zfs set`: silent on success.
        return Ok(());
    }
    // Build the typed value from the registry kind (C `zfs set` parses the
    // value against the property's type before the DSL gate). A bad numeric
    // value is the C `bad numeric value '<raw>'` wording (exit 255).
    let value = match prop_desc(&args.prop) {
        Some(desc) if desc.kind == DslPropKind::Int => {
            // C `zfs set quota=` / `zfs set refquota=`: `"none"` clears the
            // budget (0).
            if (args.prop == "quota" || args.prop == "refquota") && args.raw.trim() == "none" {
                DslPropValue::Int(0)
            } else {
                match parse_size(&args.prop, &args.raw) {
                    Ok(v) => DslPropValue::Int(v),
                    Err(_) => {
                        let (code, msg) = set_error(
                            &args.dataset,
                            &args.prop,
                            &args.raw,
                            &Error::InvalidArgument,
                        );
                        eprintln!("{msg}");
                        std::process::exit(code);
                    }
                }
            }
        }
        Some(desc) if desc.kind == DslPropKind::Str => DslPropValue::Str(args.raw.clone()),
        // Derived and unknown carry a placeholder value; the DSL rejects
        // them (read-only / `invalid property`) with the C wording below.
        _ => DslPropValue::Str(args.raw.clone()),
    };
    // C `zfs set quota=` / `zfs set refquota=` (C `libzfs_util.c`'s
    // property-value decode): a parsed value of 0 is rejected for the
    // quota family — only the string `none` clears the budget (`use 'none'
    // to disable quota/refquota`, exit 255; `reservation=0` / `refreservation=0`
    // are NOT in C's gate and are accepted).
    if args.prop == "quota" || args.prop == "refquota" {
        if let DslPropValue::Int(0) = &value {
            if args.raw.trim() != "none" {
                eprintln!(
                    "cannot set property for '{}': use 'none' to disable quota/refquota",
                    args.dataset
                );
                std::process::exit(255);
            }
        }
    }
    // C `zfs set quota=` / `zfs set refquota=` (C `dsl_dataset_set_refquota_check`):
    // a non-zero quota below the dataset's used space is the C ENOSPC (`size
    // is less than current used or reserved space`, exit 255) — `newval == 0`
    // (clearing via `none`) bypasses the gate unconditionally. A dataset with
    // no ZPL vdev (a raw volume) carries no used space, so the gate is a
    // no-op.
    if args.prop == "quota" || args.prop == "refquota" {
        if let DslPropValue::Int(value) = &value {
            if let Ok(zfs) = oxidefs_server::engine::zpl_mount(
                &oxidefs_server::engine::default_root(),
                &args.dataset,
                Txg::MINIMUM,
            ) {
                if let Ok(used) = zfs.dataset_used(Txg::MINIMUM) {
                    if *value != 0 && *value < used {
                        eprintln!(
                            "cannot set property for '{}': size is less than current used or reserved space",
                            args.dataset
                        );
                        std::process::exit(255);
                    }
                }
            }
        }
    }
    // For the plain `quota` property, remember the numeric budget now (before
    // the typed value is moved into the DSL set) so the ZPL mirror below can
    // use it — the DSL record is the property-of-record surface (C `zfs get
    // quota`), while the *enforcement* lives on the ZPL (the dataset's
    // space quota, ENOSPC at write). `refquota` is deliberately NOT mirrored
    // here: C routes it to a distinct enforcement field (`ds_quota`, the
    // dataset's referenced quota) that the MVP's single ZPL budget (its
    // `quota` / `dd_quota` surface) has no counterpart for, so `refquota`
    // carries the DSL record + the set-time gates only (documented divergence).
    let quota_limit = if args.prop == "quota" {
        match &value {
            DslPropValue::Int(v) => Some(*v),
            _ => None,
        }
    } else {
        None
    };
    if let Err(e) = pool.set_property(&args.dataset, &args.prop, value, Txg::MINIMUM) {
        let (code, msg) = set_error(&args.dataset, &args.prop, &args.raw, &e);
        eprintln!("{msg}");
        std::process::exit(code);
    }
    // Mirror the plain `quota` budget onto the dataset's ZPL (C `zfs set
    // quota=`): a dataset with no ZPL vdev (a raw volume) carries the DSL
    // record only, exactly as C, so a failed mount is a no-op, not an error.
    if let Some(limit) = quota_limit {
        if let Ok(mut zfs) = oxidefs_server::engine::zpl_mount(
            &oxidefs_server::engine::default_root(),
            &args.dataset,
            Txg::MINIMUM,
        ) {
            let _ = zfs.set_dataset_quota(limit, Txg::MINIMUM);
        }
    }
    // C `zfs set`: silent on success.
    Ok(())
}

/// C `zfs set` error (C `zfs_prop_set`'s `cannot set property for '<name>'`
/// + the aux): readonly (C `zfs_prop_readonly` — derived, or an `ONETIME` /
/// `ONETIME_DEFAULT` / `READONLY` registration) → `'<prop>' is readonly`,
/// unknown → `invalid property '<prop>'`, a bad value → `bad numeric value
/// '<raw>'` (all exit 255); a missing dataset is a separate `cannot open`
/// path (exit 1). Returns the exit code and the message to print.
fn set_error(dataset: &str, prop: &str, raw: &str, err: &Error) -> (i32, String) {
    match err {
        Error::DatasetNotFound => cannot_open(dataset),
        Error::NotFound => (
            255,
            format!("cannot set property for '{dataset}': invalid property '{prop}'"),
        ),
        Error::InvalidArgument
            if prop_is_derived(prop) || prop_desc(prop).is_some_and(|d| d.readonly) =>
        {
            (
                255,
                format!("cannot set property for '{dataset}': '{prop}' is readonly"),
            )
        }
        Error::InvalidArgument => (
            255,
            format!("cannot set property for '{dataset}': bad numeric value '{raw}'"),
        ),
        other => (
            1,
            oxidefs_server::engine::error_message("set property for", dataset, &other),
        ),
    }
}

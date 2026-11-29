//! `opool set` (C `zpool set`): set a pool (or vdev) property.

use anyhow::Result;
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_POOL_SET_PROPS};

use crate::common::{
    dispatch_via_fuse, dispatch_via_kernel, driver_is_kernel, emit_cmd, engine_err_text,
    engine_mode, kernel_unsupported, pool_exists, set_no_pool, usage_error, CommandDescriptor,
};

/// Usage body (C `zpool set` `usage(B_FALSE)`), byte-exact.
const SET_USAGE_LINES: &[&str] = &[
    "\tset <property=value> <pool>",
    "\tset <vdev_property=value> <pool> <vdev>",
    "",
    "the following properties are supported:",
    "",
    "\tPROPERTY             EDIT   VALUES",
    "",
    "\tallocated              NO   <size>",
    "\tbcloneratio            NO   <1.00x or higher if cloned>",
    "\tbclonesaved            NO   <size>",
    "\tbcloneused             NO   <size>",
    "\tcapacity               NO   <percent>",
    "\tcheckpoint             NO   <size>",
    "\tdedup_table_size       NO   <size>",
    "\tdedupratio             NO   <1.00x or higher if deduped>",
    "\texpandsize             NO   <size>",
    "\tfragmentation          NO   <percent>",
    "\tfree                   NO   <size>",
    "\tfreeing                NO   <size>",
    "\tguid                   NO   <guid>",
    "\thealth                 NO   <state>",
    "\tlast_scrubbed_txg      NO   <txg>",
    "\tleaked                 NO   <size>",
    "\tload_guid              NO   <load_guid>",
    "\tsize                   NO   <size>",
    "\taltroot               YES   <path>",
    "\tashift                YES   <ashift, 9-16, or 0=default>",
    "\tautoexpand            YES   on | off",
    "\tautoreplace           YES   on | off",
    "\tautotrim              YES   on | off",
    "\tbootfs                YES   <filesystem>",
    "\tcachefile             YES   <file> | none",
    "\tcomment               YES   <comment-string>",
    "\tcompatibility         YES   <file[,file...]> | off | legacy",
    "\tdedup_table_quota     YES   <size>",
    "\tdelegation            YES   on | off",
    "\tfailmode              YES   wait | continue | panic",
    "\tlistsnapshots         YES   on | off",
    "\tmultihost             YES   on | off",
    "\treadonly              YES   on | off",
    "\tversion               YES   <version>",
    "\tfeature@...           YES   disabled | enabled | active",
    "",
    "The feature@ properties must be appended with a feature name.",
    "See zpool-features(7).",
];

/// `opool set` (C `zpool set`): set a pool (or vdev) property.
pub(crate) fn cmd_set(
    prop_value: &str,
    pool: &str,
    vdev: Option<&str>,
    json: bool,
    mount: Option<&str>,
) -> Result<()> {
    // C `zpool set`: `property=value` is mandatory (the `=` is required).
    if !prop_value.contains('=') {
        usage_error("missing value in property=value argument", SET_USAGE_LINES);
    }
    PoolConfig::validate_name(pool)
        .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    // M3 kernel driver (18_PLAN §4.1): the kernel enforces pool existence
    // and the `feature@` contract (unknown feature / a value other than
    // `enabled` → in-band errno → the dispatch's exit 1); C's `altroot`
    // post-create rejection is kept CLI-side, and vdev properties have no
    // kernel command. The C-zfs `pool_exists` probe below is skipped.
    if driver_is_kernel() {
        if let Some((prop, _)) = prop_value.split_once('=') {
            if prop == "altroot" {
                eprintln!(
                    "cannot set property for '{pool}': property 'altroot' can only be set during pool creation or import"
                );
                std::process::exit(1);
            }
        }
        if vdev.is_some() {
            kernel_unsupported("set (vdev property)");
        }
        let mut src = oxidefs_user::Nvlist::new();
        src.set_string("prop", prop_value);
        return dispatch_via_kernel(IocCmd::PoolSetProps, pool, Some(&src), json);
    }
    let desc = CommandDescriptor {
        command: IocCmd::PoolSetProps.to_string(),
        cmd_num: ZFS_IOC_POOL_SET_PROPS,
        payload: serde_json::json!({ "pool": pool, "prop": prop_value, "vdev": vdev }),
    };
    // Mount mode: the FUSE backend applies the change and enforces the pool check.
    if mount.is_some() {
        return dispatch_via_fuse(IocCmd::PoolSetProps, &desc, json);
    }
    // The pool must exist (C `zpool set`: "is not a pool", rc 22).
    if !pool_exists(pool) {
        set_no_pool(pool);
    }
    // C `zpool set altroot=…` (`libzfs_pool.c` `zpool_set`): `altroot`
    // can only be set during pool creation or import — rejected with the
    // live-C message (rc 1), after the pool-existence check.
    if let Some((prop, _)) = prop_value.split_once('=') {
        if prop == "altroot" {
            eprintln!(
                "cannot set property for '{pool}': property 'altroot' can only be set during pool creation or import"
            );
            std::process::exit(1);
        }
    }
    // Engine path (C `zpool set feature@<name>=…`): enable a pool feature
    // on the SPA pool.
    if engine_mode() {
        if let Some((prop, value)) = prop_value.split_once('=') {
            if let Some(name) = prop.strip_prefix("feature@") {
                return set_feature_engine(name, value, pool);
            }
        }
    }
    emit_cmd(IocCmd::PoolSetProps, desc, mount, json)
}

/// Engine-mode `opool set feature@<name>=…` (C `zpool_set`'s `feature@`
/// handling, `zpool_main.c`): the unknown-feature and `disabled` / bad-value
/// rejections (the live-C messages, rc 1); `enabled` enables the feature on
/// the SPA pool (C `zpool set feature@<name>=enabled`) — silent on success.
///
/// The pool-existence check already ran in [`cmd_set`] (C `zf_open` order).
fn set_feature_engine(name: &str, value: &str, pool: &str) -> Result<()> {
    // C `zpool_set`: `zfeature_check` first — "feature '<name>' unsupported
    // by kernel" (rc 1), regardless of the value.
    if oxidefs_core::feature::feature_by_name(name).is_none() {
        eprintln!("feature '{name}' unsupported by kernel");
        std::process::exit(1);
    }
    match value {
        "disabled" => {
            eprintln!(
                "cannot set property for '{pool}': property 'feature@{name}' can only be set to 'disabled' at creation time"
            );
            std::process::exit(1);
        }
        "enabled" => {
            let root = oxidefs_server::engine::default_root();
            if !oxidefs_server::spa_engine::spa_pool_registered(&root, pool) {
                set_no_pool(pool);
            }
            let mut spa = oxidefs_server::spa_engine::SpaPool::open(&root, pool)
                .map_err(|e| anyhow::anyhow!(engine_err_text(pool, "set", &e)))?;
            spa.set_feature(name)
                .map_err(|e| anyhow::anyhow!(engine_err_text(pool, "set feature", &e)))?;
            Ok(())
        }
        _ => {
            eprintln!(
                "cannot set property for '{pool}': property 'feature@{name}' can only be set to 'enabled' or 'disabled'"
            );
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::offline::OFFLINE_USAGE_LINES;
    use crate::online::ONLINE_USAGE_LINES;

    /// The C-`zpool` usage bodies are non-empty; `online`/`offline` are a
    /// single tab-prefixed line, and `set` carries the full property table
    /// plus the `feature@` footer.
    #[test]
    fn usage_bodies_are_well_formed() {
        assert!(!SET_USAGE_LINES.is_empty());
        assert!(!ONLINE_USAGE_LINES.is_empty());
        assert!(!OFFLINE_USAGE_LINES.is_empty());
        // `online` / `offline` are a single-line usage.
        assert_eq!(ONLINE_USAGE_LINES.len(), 1);
        assert!(ONLINE_USAGE_LINES[0].starts_with("\tonline"));
        assert_eq!(OFFLINE_USAGE_LINES.len(), 1);
        assert!(OFFLINE_USAGE_LINES[0].starts_with("\toffline"));
        // `set` lists the property table and the `feature@` footer.
        assert!(SET_USAGE_LINES
            .iter()
            .any(|l| l.contains("PROPERTY             EDIT   VALUES")));
        assert!(SET_USAGE_LINES.iter().any(|l| l.contains("feature@...")));
        assert!(SET_USAGE_LINES
            .iter()
            .any(|l| l.contains("See zpool-features(7).")));
    }
}

//! # Layer 7 — DSL delegated permissions (K4 D08)
//!
//! The `zfs allow` / `zfs unallow` surface (C `zfs_do_allow` /
//! `zfs_do_unallow`, `cmd/zfs/zfs_main.c` → the `ZFS_IOC_SET_FSACL` ioctl →
//! `dsl_deleg_set` / `dsl_deleg_unset`, `module/zfs/dsl_deleg.c`):
//!
//! - [`dsl_deleg_get`] — C `zfs_get_fsacl` (read the dataset's delegation
//!   entries);
//! - [`dsl_deleg_set`] — C `dsl_deleg_set` (merge the perm names onto the
//!   existing entries — C's `zap_update` per perm is additive);
//! - [`dsl_deleg_unset`] — C `dsl_deleg_unset` (remove the named perms; an
//!   empty perm set removes the whole who entry — C's
//!   `nvpair_value_nvlist` failure branch);
//! - [`valid_deleg_perm`] — C `zfs_deleg_verify_nvlist`'s per-perm gate
//!   (the `zfs_deleg_perm_tab` name set + an `@setname`).
//!
//! The entries are C's two-level `dd_delegations` ZAP flattened into the
//! dataset's [`DslDataset::delegs`] map: the first-level key (C "whokey")
//! identifies the *who* and locality — `u{l|d}$<uid>`, `g{l|d}$<gid>`,
//! `e{l|d}$`, `c-$` (create-time), `s-$@<name>` (a named set) — and the
//! value is the second-level *jump object*'s perm names.
//!
//! ## no_std
//!
//! `no_std`-clean: `alloc` for the strings, `core` otherwise.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use oxidefs_core::{Error, OxideResult, Txg};

use super::pool::DslPool;

/// The perm names C `zfs_deleg_verify_nvlist` accepts (C
/// `zcommon/zfs_deleg.c` `zfs_deleg_perm_tab` — the *kernel* table, which is
/// the enforcement side of the CLI's).
pub const DELEG_PERMS: &[&str] = &[
    "allow",
    "bookmark",
    "clone",
    "create",
    "destroy",
    "diff",
    "hold",
    "mount",
    "promote",
    "receive",
    "receive:append",
    "rename",
    "rollback",
    "snapshot",
    "share",
    "send",
    "send:raw",
    "send:encrypted",
    "userprop",
    "userquota",
    "groupquota",
    "userused",
    "groupused",
    "userobjquota",
    "groupobjquota",
    "userobjused",
    "groupobjused",
    "load-key",
    "change-key",
    "projectused",
    "projectquota",
    "projectobjused",
    "projectobjquota",
];

/// C `zfs_valid_permission_name`: a perm is valid when it is a
/// `zfs_deleg_perm_tab` name or an `@setname` (C `permset_namecheck`).
#[must_use]
pub fn valid_deleg_perm(perm: &str) -> bool {
    perm.starts_with('@') || DELEG_PERMS.contains(&perm)
}

/// One delegation entry: a C whokey and its perm names (C's jump object,
/// sorted by the CLI for the listing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegEntry {
    /// The whokey (see [`DslDataset::delegs`](super::DslDataset)).
    pub key: String,
    /// The perm names.
    pub perms: Vec<String>,
}

/// Build a C whokey: `u{l|d}$<id>`, `g{l|d}$<id>`, `e{l|d}$`, `c-$`,
/// `s-$@<name>` (C `store_allow_perm`'s `snprintf("%c%c$%s", ...)`).
#[must_use]
pub fn whokey(type_ch: char, locality_ch: char, id: &str) -> String {
    if id.is_empty() {
        format!("{type_ch}{locality_ch}$")
    } else {
        format!("{type_ch}{locality_ch}${id}")
    }
}

/// `zfs_get_fsacl` — the dataset's delegation entries in whokey order
/// (C `dsl_deleg_get` walks the ZAP in name order).
///
/// # Errors
///
/// [`Error::DatasetNotFound`] — no dataset with `dsobj`.
#[must_use]
pub fn dsl_deleg_get(pool: &DslPool, dsobj: u64) -> OxideResult<Vec<DelegEntry>> {
    let ds = pool.dataset(dsobj).ok_or(Error::DatasetNotFound)?;
    Ok(ds
        .delegs
        .iter()
        .map(|(key, perms)| DelegEntry {
            key: key.clone(),
            perms: perms.iter().cloned().collect(),
        })
        .collect())
}

/// `dsl_deleg_set` — merge `entries` onto the dataset's delegations (C
/// `dsl_deleg_set_sync`: every named perm is `zap_update`d onto the
/// existing jump object — setting is **additive**, it never replaces the
/// entry's other perms).
///
/// # Errors
///
/// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
/// - [`Error::InvalidArgument`] — a perm failing [`valid_deleg_perm`] (C
///   `zfs_deleg_verify_nvlist`'s EINVAL).
pub fn dsl_deleg_set(
    pool: &mut DslPool,
    dsobj: u64,
    entries: &[DelegEntry],
    txg: Txg,
) -> OxideResult<()> {
    for entry in entries {
        for perm in &entry.perms {
            if !valid_deleg_perm(perm) {
                return Err(Error::InvalidArgument);
            }
        }
    }
    if pool.dataset(dsobj).is_none() {
        return Err(Error::DatasetNotFound);
    }
    for entry in entries {
        let perms = pool
            .dataset_mut(dsobj)
            .expect("checked above")
            .delegs
            .entry(entry.key.clone())
            .or_default();
        for perm in &entry.perms {
            perms.insert(perm.clone());
        }
    }
    pool.write_dataset(dsobj, txg)
}

/// `dsl_deleg_unset` — remove `entries` from the dataset's delegations
/// (C `dsl_deleg_unset_sync`): an entry with perm names removes just those
/// perms; an entry with **no** perm names removes the whole who entry. An
/// emptied entry is dropped (C destroys the jump object at `zap_count == 0`),
/// and removing what is not there is a silent no-op (C's `zap_lookup`
/// miss / `zap_remove` no-op — `zfs unallow` is idempotent).
///
/// # Errors
///
/// - [`Error::DatasetNotFound`] — no dataset with `dsobj`;
/// - [`Error::InvalidArgument`] — a perm failing [`valid_deleg_perm`] (C
///   `zfs_deleg_verify_nvlist`'s EINVAL — the check runs on both actions).
pub fn dsl_deleg_unset(
    pool: &mut DslPool,
    dsobj: u64,
    entries: &[DelegEntry],
    txg: Txg,
) -> OxideResult<()> {
    if pool.dataset(dsobj).is_none() {
        return Err(Error::DatasetNotFound);
    }
    // C `zfs_deleg_verify_nvlist` runs in the `ZFS_IOC_SET_FSACL` handler
    // for **both** actions (set and unset) — a bad perm is EINVAL either
    // way.
    for entry in entries {
        for perm in &entry.perms {
            if !valid_deleg_perm(perm) {
                return Err(Error::InvalidArgument);
            }
        }
    }
    for entry in entries {
        let ds = pool.dataset_mut(dsobj).expect("checked above");
        if entry.perms.is_empty() {
            // C: `nvpair_value_nvlist` fails (a boolean pair) — the whole
            // who entry goes (missing whokey: a silent no-op).
            ds.delegs.remove(&entry.key);
            continue;
        }
        if let Some(perms) = ds.delegs.get_mut(&entry.key) {
            for perm in &entry.perms {
                perms.remove(perm);
            }
            // C: `zap_count == 0` → the empty jump object is destroyed.
            if perms.is_empty() {
                ds.delegs.remove(&entry.key);
            }
        }
    }
    pool.write_dataset(dsobj, txg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn perm_gate() {
        assert!(valid_deleg_perm("snapshot"));
        assert!(valid_deleg_perm("send:raw"));
        assert!(valid_deleg_perm("@myset"));
        assert!(!valid_deleg_perm("rx"));
        assert!(!valid_deleg_perm(""));
        assert!(!valid_deleg_perm("quota"));
    }

    #[test]
    fn whokey_shapes() {
        assert_eq!(whokey('u', 'l', "1000"), "ul$1000");
        assert_eq!(whokey('g', 'd', "100"), "gd$100");
        assert_eq!(whokey('e', 'l', ""), "el$");
        assert_eq!(whokey('e', 'd', ""), "ed$");
    }
}

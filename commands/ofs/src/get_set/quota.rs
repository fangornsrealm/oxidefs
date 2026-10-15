//! The `userquota@`/`groupquota@`/`...objquota@`/`...used@` property family
//! (the C `zfs set` / `zfs get` quota routing — C `zfs_valid_proplist`'s
//! quota branch + `zfs_prop_get_userquota`).
//!
//! C splits the 12 quota prefixes into 6 settable limits
//! (`userquota@`, `groupquota@`, `userobjquota@`, `groupobjquota@`,
//! `projectquota@`, `projectobjquota@`) and 6 read-only counters
//! (`userused@`, `groupused@`, `userobjused@`, `groupobjused@`,
//! `projectused@`, `projectobjused@`).  The owner token after the `@` is a
//! user/group/project id — a name or a number in C; the MVP decodes the
//! numeric form (C `userquota_propname_decode`'s `strtoul` branch).
//!
//! Documented deviations from C (the MVP engine is a subset):
//!
//! - the **project family** has no engine support: `set` rejects the
//!   counters with the readonly gate (C checks readonly before the
//!   project-quota kernel call) and the settable pair with the C ENOTSUP
//!   wording (`operation not supported on this dataset`, rc 255); `get`
//!   renders the C fetch-failure row (value `-`, source `-`) — exactly
//!   what C prints on a pool without project quotas enabled;
//! - the `set` value is parsed by the integer nicenum parser (C
//!   `zfs_nicestrtonum` also accepts float nicenums like `1.5G`);
//! - `get` renders the nicenum / `nicebytes` form (C's non-`-p` default);
//!   `-p` is accepted as a no-op (the `get_set` deviation), so `-p` does
//!   not switch the quota values to decimal;
//! - snapshot datasets have no ZPL vdev in the MVP, so a quota row on a
//!   snapshot renders the fetch-failure row (`-`/`-`).

use oxidefs_core::format::{zfs_nicenum, zfs_nicenum_bytes};
use oxidefs_core::Txg;
use oxidefs_server::engine::{PropertyRow, Zfs};

use super::{mount_dataset, parse_size};

/// The fixed txg for ZPL I/O (matches the `ofs userspace` surface).
const TXG: Txg = Txg::MINIMUM;

/// The quota property family (C `zfs_userquota_prop_t` — 12 members: the
/// 6 `{user|group|project}{quota|objquota}` settable limits and the 6
/// `{user|group|project}{used|objused}` counters).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaKind {
    /// `userquota@<uid>` — settable byte limit.
    UserQuota,
    /// `groupquota@<gid>` — settable byte limit.
    GroupQuota,
    /// `projectquota@<projid>` — settable byte limit (no engine support).
    ProjectQuota,
    /// `userused@<uid>` — read-only bytes used.
    UserUsed,
    /// `groupused@<gid>` — read-only bytes used.
    GroupUsed,
    /// `projectused@<projid>` — read-only bytes used (no engine support).
    ProjectUsed,
    /// `userobjquota@<uid>` — settable object count.
    UserObjQuota,
    /// `groupobjquota@<gid>` — settable object count.
    GroupObjQuota,
    /// `projectobjquota@<projid>` — settable object count (no engine
    /// support).
    ProjectObjQuota,
    /// `userobjused@<uid>` — read-only objects used.
    UserObjUsed,
    /// `groupobjused@<gid>` — read-only objects used.
    GroupObjUsed,
    /// `projectobjused@<projid>` — read-only objects used (no engine
    /// support).
    ProjectObjUsed,
}

/// A classified quota property: its family + the owner id the `@`-token
/// decodes to (`None` when the token is not a numeric id — C
/// `userquota_propname_decode`'s failure: the fetch-failure row on
/// `get`, the invalid-name error on `set`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaProp {
    /// The family.
    pub kind: QuotaKind,
    /// The owner id (uid/gid), if the `@`-token decodes.
    pub owner: Option<u64>,
}

/// Classify `name` against the 12 quota prefixes (longest first — the
/// prefixes are mutually disjoint, so the order is a belt-and-braces),
/// and decode the owner.  Non-quota names → `None`.
pub fn classify_quota_prop(name: &str) -> Option<QuotaProp> {
    const PREFIXES: [(&str, QuotaKind); 12] = [
        ("userobjquota@", QuotaKind::UserObjQuota),
        ("groupobjquota@", QuotaKind::GroupObjQuota),
        ("projectobjquota@", QuotaKind::ProjectObjQuota),
        ("userobjused@", QuotaKind::UserObjUsed),
        ("groupobjused@", QuotaKind::GroupObjUsed),
        ("projectobjused@", QuotaKind::ProjectObjUsed),
        ("userquota@", QuotaKind::UserQuota),
        ("groupquota@", QuotaKind::GroupQuota),
        ("projectquota@", QuotaKind::ProjectQuota),
        ("userused@", QuotaKind::UserUsed),
        ("groupused@", QuotaKind::GroupUsed),
        ("projectused@", QuotaKind::ProjectUsed),
    ];
    let (prefix, kind) = PREFIXES.iter().find(|(p, _)| name.starts_with(p))?.clone();
    Some(QuotaProp {
        kind,
        owner: decode_owner(&name[prefix.len()..]),
    })
}

/// C `userquota_propname_decode`'s numeric branch: a base-10 id with no
/// trailing junk (C `strtoul(..., 10)` + `*end != '\0'` → EINVAL).  The
/// MVP does not take C's name-lookup branch (`getpwnam` / `getgrnam`) or
/// its SID form.
fn decode_owner(token: &str) -> Option<u64> {
    let t = token.trim();
    if t.is_empty() || !t.bytes().all(|b: u8| b.is_ascii_digit()) {
        return None;
    }
    t.parse::<u64>().ok()
}

/// The settable family (C `zfs_valid_proplist`'s 6-quota-prefix gate).
fn settable(kind: QuotaKind) -> bool {
    matches!(
        kind,
        QuotaKind::UserQuota
            | QuotaKind::GroupQuota
            | QuotaKind::ProjectQuota
            | QuotaKind::UserObjQuota
            | QuotaKind::GroupObjQuota
            | QuotaKind::ProjectObjQuota
    )
}

/// The read-only counter family (the 6 `*used@` prefixes — C's readonly
/// gate fires before the project-quota kernel gate, so
/// `projectused@` / `projectobjused@` are readonly here too).
fn readonly(kind: QuotaKind) -> bool {
    !settable(kind)
}

/// The byte family (C `zfs_prop_get_userquota` renders these through
/// `zfs_nicebytes`); the object family renders through `zfs_nicenum`.
fn bytes(kind: QuotaKind) -> bool {
    matches!(
        kind,
        QuotaKind::UserQuota
            | QuotaKind::GroupQuota
            | QuotaKind::ProjectQuota
            | QuotaKind::UserUsed
            | QuotaKind::GroupUsed
            | QuotaKind::ProjectUsed
    )
}

/// C `zfs_prop_get_userquota`'s value rendering: `0` on a settable
/// family → `none` (the entry is cleared); the byte family →
/// `zfs_nicebytes` (a `0` counter renders `0B`, never `none`); the
/// object family → `zfs_nicenum`.
pub fn render_value(kind: QuotaKind, value: u64) -> String {
    if value == 0 && settable(kind) {
        return "none".to_string();
    }
    if bytes(kind) {
        zfs_nicenum_bytes(value)
    } else {
        zfs_nicenum(value)
    }
}

/// C `zfs_valid_proplist`'s value gate: `"none"` clears the entry (0);
/// else the nicenum parse.  `Err` carries the C aux wording for the
/// `set` failure.
pub fn parse_value(prop: &str, raw: &str) -> Result<u64, String> {
    if raw.trim() == "none" {
        return Ok(0);
    }
    parse_size(prop, raw).map_err(|_| format!("bad numeric value '{raw}'"))
}

/// C `zfs set <quota-prop>=<value>`: the dataset is opened (the
/// `cannot open` path, exit 1) before C's `zfs_valid_proplist` gates run,
/// then the zfsfs setter persists the limit.  Silent on success.
///
/// The gates are C's order — the owner token (`'<prop>' has an invalid
/// user/group name`), the readonly counter (`'<prop>' is readonly`), the
/// project limit (the C ENOTSUP wording — the MVP has no project
/// quotas), and the value (`bad numeric value '<raw>'`) — all rc 255.
pub fn run_set(dataset: &str, prop: &str, raw: &str) -> anyhow::Result<()> {
    let q = classify_quota_prop(prop).expect("classified by the caller");
    let mut zfs = mount_dataset(dataset);
    let owner = match q.owner {
        Some(o) => o,
        None => gate_fail(
            dataset,
            prop,
            &format!("'{prop}' has an invalid user/group name"),
        ),
    };
    if readonly(q.kind) {
        gate_fail(dataset, prop, &format!("'{prop}' is readonly"));
    }
    if matches!(q.kind, QuotaKind::ProjectQuota | QuotaKind::ProjectObjQuota) {
        gate_fail(dataset, prop, "operation not supported on this dataset");
    }
    let limit = match parse_value(prop, raw) {
        Ok(v) => v,
        Err(aux) => gate_fail(dataset, prop, &aux),
    };
    let res = match q.kind {
        QuotaKind::UserQuota => zfs.set_user_quota(owner, limit, TXG),
        QuotaKind::GroupQuota => zfs.set_group_quota(owner, limit, TXG),
        QuotaKind::UserObjQuota => zfs.set_user_objquota(owner, limit, TXG),
        QuotaKind::GroupObjQuota => zfs.set_group_objquota(owner, limit, TXG),
        _ => unreachable!("gated above"),
    };
    match res {
        Ok(()) => Ok(()),
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_server::engine::error_message("set property for", dataset, &e)
            );
            std::process::exit(1);
        }
    }
}

/// C `zfs set`'s property-gate rejection (C `zfs_prop_set_list_flags`'s
/// `cannot set property for '<name>'` + aux, rc 255).
fn gate_fail(dataset: &str, _prop: &str, aux: &str) -> ! {
    eprintln!("cannot set property for '{dataset}': {aux}");
    std::process::exit(255);
}

/// C `zfs get <quota-prop>`'s row for `name`: the value rendered per
/// `zfs_prop_get_userquota` with the source `local` (C always reports a
/// local source for the quota family), or C's fetch-failure row (value
/// `-`, source `-`) when the owner is undecodable, the family is
/// project (no engine support — C's disabled-pool render), or the
/// dataset can't be opened (no ZPL vdev — e.g. a snapshot) or the read
/// fails.
pub fn quota_row(name: &str, prop: &str) -> PropertyRow {
    let q = classify_quota_prop(prop).expect("classified by the caller");
    let failed = || PropertyRow {
        prop: prop.to_string(),
        value: "-".to_string(),
        source: "-".to_string(),
        origin: None,
    };
    let Some(owner) = q.owner else {
        return failed();
    };
    if matches!(
        q.kind,
        QuotaKind::ProjectQuota
            | QuotaKind::ProjectObjQuota
            | QuotaKind::ProjectUsed
            | QuotaKind::ProjectObjUsed
    ) {
        return failed();
    }
    let Some(zfs) = try_mount(name) else {
        return failed();
    };
    let value = match q.kind {
        QuotaKind::UserQuota => zfs.get_user_quota(owner, TXG),
        QuotaKind::GroupQuota => zfs.get_group_quota(owner, TXG),
        QuotaKind::UserObjQuota => zfs.get_user_objquota(owner, TXG),
        QuotaKind::GroupObjQuota => zfs.get_group_objquota(owner, TXG),
        QuotaKind::UserUsed => zfs.user_used(owner, TXG),
        QuotaKind::GroupUsed => zfs.group_used(owner, TXG),
        QuotaKind::UserObjUsed => zfs.user_objused(owner, TXG),
        QuotaKind::GroupObjUsed => zfs.group_objused(owner, TXG),
        _ => unreachable!("project family gated above"),
    };
    match value {
        Ok(v) => PropertyRow {
            prop: prop.to_string(),
            value: render_value(q.kind, v),
            source: "local".to_string(),
            origin: None,
        },
        Err(_) => failed(),
    }
}

/// The `zfs get` open — must not exit the process: a failure is C's
/// `-`/`-` render, not an error line.
fn try_mount(dataset: &str) -> Option<Zfs> {
    let root = oxidefs_server::engine::default_root();
    oxidefs_server::engine::zpl_mount(&root, dataset, TXG).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prop(name: &str) -> QuotaProp {
        classify_quota_prop(name)
            .unwrap_or_else(|| panic!("'{name}' should classify as a quota property"))
    }

    #[test]
    fn classify_all_twelve_prefixes() {
        assert_eq!(
            prop("userquota@1000"),
            QuotaProp {
                kind: QuotaKind::UserQuota,
                owner: Some(1000)
            }
        );
        assert_eq!(
            prop("groupquota@0"),
            QuotaProp {
                kind: QuotaKind::GroupQuota,
                owner: Some(0)
            }
        );
        assert_eq!(
            prop("projectquota@7"),
            QuotaProp {
                kind: QuotaKind::ProjectQuota,
                owner: Some(7)
            }
        );
        assert_eq!(
            prop("userused@1"),
            QuotaProp {
                kind: QuotaKind::UserUsed,
                owner: Some(1)
            }
        );
        assert_eq!(
            prop("groupused@2"),
            QuotaProp {
                kind: QuotaKind::GroupUsed,
                owner: Some(2)
            }
        );
        assert_eq!(
            prop("projectused@3"),
            QuotaProp {
                kind: QuotaKind::ProjectUsed,
                owner: Some(3)
            }
        );
        assert_eq!(
            prop("userobjquota@4294967295"),
            QuotaProp {
                kind: QuotaKind::UserObjQuota,
                owner: Some(4294967295)
            }
        );
        assert_eq!(
            prop("groupobjquota@9"),
            QuotaProp {
                kind: QuotaKind::GroupObjQuota,
                owner: Some(9)
            }
        );
        assert_eq!(
            prop("projectobjquota@10"),
            QuotaProp {
                kind: QuotaKind::ProjectObjQuota,
                owner: Some(10)
            }
        );
        assert_eq!(
            prop("userobjused@11"),
            QuotaProp {
                kind: QuotaKind::UserObjUsed,
                owner: Some(11)
            }
        );
        assert_eq!(
            prop("groupobjused@12"),
            QuotaProp {
                kind: QuotaKind::GroupObjUsed,
                owner: Some(12)
            }
        );
        assert_eq!(
            prop("projectobjused@13"),
            QuotaProp {
                kind: QuotaKind::ProjectObjUsed,
                owner: Some(13)
            }
        );
    }

    #[test]
    fn classify_bad_owners() {
        // Undecodable owner tokens: empty, non-numeric, trailing junk,
        // sign, overflow (C `strtoul` + `*end != '\0'` → EINVAL).
        for name in [
            "userquota@",
            "userquota@abc",
            "userquota@12x",
            "userquota@-1",
            "userquota@18446744073709551616",
            "groupused@  ",
            "userquota@1@2",
        ] {
            assert_eq!(prop(name).owner, None, "{name}");
        }
        // Non-quota names do not classify at all.
        for name in [
            "quota",
            "userquota",
            "userquotax@5",
            "userused",
            "com.sun.foo",
            "all",
            "bogus@5",
        ] {
            assert!(classify_quota_prop(name).is_none(), "{name}");
        }
    }

    #[test]
    fn settable_readonly_bytes_split() {
        for k in [
            QuotaKind::UserQuota,
            QuotaKind::GroupQuota,
            QuotaKind::ProjectQuota,
            QuotaKind::UserObjQuota,
            QuotaKind::GroupObjQuota,
            QuotaKind::ProjectObjQuota,
        ] {
            assert!(settable(k), "{k:?}");
            assert!(!readonly(k), "{k:?}");
        }
        for k in [
            QuotaKind::UserUsed,
            QuotaKind::GroupUsed,
            QuotaKind::ProjectUsed,
            QuotaKind::UserObjUsed,
            QuotaKind::GroupObjUsed,
            QuotaKind::ProjectObjUsed,
        ] {
            assert!(!settable(k), "{k:?}");
            assert!(readonly(k), "{k:?}");
        }
        // The byte family renders `nicebytes`; the object family
        // `nicenum` (C `zfs_prop_get_userquota`).
        assert!(bytes(QuotaKind::UserQuota));
        assert!(bytes(QuotaKind::GroupUsed));
        assert!(bytes(QuotaKind::ProjectQuota));
        assert!(!bytes(QuotaKind::UserObjQuota));
        assert!(!bytes(QuotaKind::UserObjUsed));
        assert!(!bytes(QuotaKind::GroupObjUsed));
    }

    #[test]
    fn render_value_none_and_nicenum() {
        // Settable family: `0` → `none` (the entry is cleared).
        assert_eq!(render_value(QuotaKind::UserQuota, 0), "none");
        assert_eq!(render_value(QuotaKind::GroupQuota, 0), "none");
        assert_eq!(render_value(QuotaKind::UserObjQuota, 0), "none");
        assert_eq!(render_value(QuotaKind::GroupObjQuota, 0), "none");
        // Settable family, non-zero: nicenum / nicebytes.
        assert_eq!(render_value(QuotaKind::UserQuota, 1 << 30), "1G");
        assert_eq!(render_value(QuotaKind::UserQuota, 512), "512B");
        assert_eq!(render_value(QuotaKind::UserObjQuota, 100), "100");
        assert_eq!(render_value(QuotaKind::GroupObjQuota, 1 << 10), "1K");
        // Counter family: `0` renders (`0B` / `0`), never `none`.
        assert_eq!(render_value(QuotaKind::UserUsed, 0), "0B");
        assert_eq!(render_value(QuotaKind::UserUsed, 4 << 20), "4M");
        assert_eq!(render_value(QuotaKind::UserObjUsed, 0), "0");
        assert_eq!(render_value(QuotaKind::GroupObjUsed, 7), "7");
    }

    #[test]
    fn parse_value_none_and_nicenum() {
        assert_eq!(parse_value("userquota@5", "none"), Ok(0));
        assert_eq!(parse_value("userquota@5", " none "), Ok(0));
        assert_eq!(parse_value("userquota@5", "0"), Ok(0));
        assert_eq!(parse_value("userquota@5", "1G"), Ok(1 << 30));
        assert_eq!(parse_value("userobjquota@5", "100"), Ok(100));
        assert_eq!(
            parse_value("userquota@5", "abc"),
            Err("bad numeric value 'abc'".to_string())
        );
        assert_eq!(
            parse_value("userquota@5", ""),
            Err("bad numeric value ''".to_string())
        );
    }
}

//! `opool get` (C `zpool get`, OpenZFS 2.4.4): the byte-parity property model.
//!
//! Mirrors the C implementation exactly:
//!
//! - `zpool_do_get` (`cmd/zpool/zpool_main.c`): `-o` column parsing (errors
//!   exit 2 *before* the pool check), the pool-existence check (rc 1, no
//!   pool-name format validation), then `zprop_get_list` validation
//!   (`bad property list: invalid property '<x>'` + usage, rc 2).
//! - `zpool_get_prop` / `zpool_prop_get_feature` (`lib/libzfs/libzfs_pool.c`):
//!   per-class value formatting with the `-p` (literal) overrides and the
//!   C special cases (`checkpoint`/`expandsize` 0 → `-` even literal,
//!   `fragmentation` `UINT64_MAX` → `-`, `version` >= `SPA_VERSION_FEATURES`
//!   → `-`, `dedup_table_quota` 0 → `none`/`auto` for `UINT64_MAX`, ratio
//!   `x` suffix dropped under `-p`).
//! - `zprop_print_headers` / `zprop_print_one_property`
//!   (`lib/libzfs/libzfs_util.c`): NAME width = max(4, pool-name length),
//!   PROPERTY = max(8, longest property name), VALUE = max(5, longest value
//!   — fixed-numeric props only expanded under `-p`); non-last columns are
//!   left-padded to their width plus two spaces, the last is raw; `-H`
//!   suppresses the header and uses tab separators; a row is printed only
//!   when its value is resolvable (unknown `feature@` names, out-of-table
//!   index values, absent `unsupported@` rows are silently skipped); with no
//!   rows at all, even the header is omitted.
//! - Feature rows: the 47 `feature@<name>` entries in `SPA_FEATURE_*` order
//!   (`disabled`/`enabled`/`active` from the `feature_stats` refcount), then
//!   one `unsupported@<guid>` row per unknown GUID present in
//!   `feature_stats` (`inactive`/`readonly`). Sources are always `local`.

use oxidefs_core::format::zfs_nicenum;
use oxidefs_user::pool::vdev_state_to_name;
use oxidefs_user::Nvlist;

/// Display column (C `zfs_get_column_t`, pool-`get` subset).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Col {
    Name,
    Property,
    Value,
    Source,
}

/// Default column order (C: `name,property,value,source`).
pub(crate) fn default_columns() -> Vec<Col> {
    vec![Col::Name, Col::Property, Col::Value, Col::Source]
}

/// `-o` argument parse errors (C prints the message + the `get` usage, rc 2).
#[derive(Debug, PartialEq)]
pub(crate) enum OColError {
    /// `invalid column name '<tok>'`
    Invalid(String),
    /// `too many fields given to -o option`
    TooMany,
    /// `"all" conflicts with specific fields given to -o option`
    AllConflict,
}

impl OColError {
    pub(crate) fn message(&self) -> String {
        match self {
            OColError::Invalid(tok) => format!("invalid column name '{tok}'"),
            OColError::TooMany => "too many fields given to -o option".to_string(),
            OColError::AllConflict => {
                "\"all\" conflicts with specific fields given to -o option".to_string()
            }
        }
    }
}

/// Parse the `-o` column spec exactly like C `zpool_do_get`: split on `,`,
/// each token must be `name`, `property`, `value`, `source`, or `all`; at
/// most four columns; `all` only as the first token (it expands to the four
/// defaults); the fifth token — or any token after `all` — is an error.
pub(crate) fn parse_columns(spec: &str) -> Result<Vec<Col>, OColError> {
    let mut cols: Vec<Col> = Vec::new();
    for tok in spec.split(',') {
        if cols.len() == 4 {
            return Err(OColError::TooMany);
        }
        match tok {
            "name" => cols.push(Col::Name),
            "property" => cols.push(Col::Property),
            "value" => cols.push(Col::Value),
            "source" => cols.push(Col::Source),
            "all" => {
                if !cols.is_empty() {
                    return Err(OColError::AllConflict);
                }
                cols = default_columns();
            }
            _ => return Err(OColError::Invalid(tok.to_string())),
        }
    }
    Ok(cols)
}

/// The exact C `zpool get` usage body (`usage(B_FALSE)`, 1725 bytes: from
/// the leading tab of the `get [-Hp] ...` line through the final
/// `See zpool-features(7).` newline).
const GET_USAGE_BODY: &str = r#"	get [-Hp] [-j [--json-int, --json-pool-key-guid]] ...
	    [-o "all" | field[,...]] <"all" | property[,...]> <pool> ...

the following properties are supported:

	PROPERTY             EDIT   VALUES

	allocated              NO   <size>
	bcloneratio            NO   <1.00x or higher if cloned>
	bclonesaved            NO   <size>
	bcloneused             NO   <size>
	capacity               NO   <percent>
	checkpoint             NO   <size>
	dedup_table_size       NO   <size>
	dedupratio             NO   <1.00x or higher if deduped>
	expandsize             NO   <size>
	fragmentation          NO   <percent>
	free                   NO   <size>
	freeing                NO   <size>
	guid                   NO   <guid>
	health                 NO   <state>
	last_scrubbed_txg      NO   <txg>
	leaked                 NO   <size>
	load_guid              NO   <load_guid>
	size                   NO   <size>
	altroot               YES   <path>
	ashift                YES   <ashift, 9-16, or 0=default>
	autoexpand            YES   on | off
	autoreplace           YES   on | off
	autotrim              YES   on | off
	bootfs                YES   <filesystem>
	cachefile             YES   <file> | none
	comment               YES   <comment-string>
	compatibility         YES   <file[,file...]> | off | legacy
	dedup_table_quota     YES   <size>
	delegation            YES   on | off
	failmode              YES   wait | continue | panic
	listsnapshots         YES   on | off
	multihost             YES   on | off
	readonly              YES   on | off
	version               YES   <version>
	feature@...           YES   disabled | enabled | active

The feature@ properties must be appended with a feature name.
See zpool-features(7).
"#;

/// Print a `get` usage error — the error line, then `usage:` and the body —
/// to stderr and exit 2 (C `usage(B_FALSE)` contract).
pub(crate) fn usage_error(line: &str) -> ! {
    eprintln!("{line}");
    eprint!("usage:\n");
    eprint!("{GET_USAGE_BODY}");
    std::process::exit(2);
}

// ─────────────────────────────────────────────────────────────────────
// Property tables (C `zpool_prop_init`, `cmd/zpool/zpool_prop.c`)
// ─────────────────────────────────────────────────────────────────────

/// Value display class (C `zpool_get_prop` switch, in order of appearance).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Disp {
    /// Wire string, or the table default (`compatibility` → `off`, others `-`).
    Str,
    /// `zfs_nicenum` / raw under `-p` (size, allocated, free, freeing,
    /// leaked, ashift, maxblocksize, maxdnodesize, bcloneused, bclonesaved,
    /// dedup_table_size, dedupcached).
    Size,
    /// `-` when 0 (even under `-p`), else nicenum / raw (checkpoint, expandsize).
    NiceBytes,
    /// `{n}%` / raw (capacity).
    Percent,
    /// `-` when `u64::MAX`, else `{n}%` / raw (fragmentation).
    Frag,
    /// `{v/100}.{v%100:02}x`, `x` dropped under `-p` (dedupratio, bcloneratio).
    Ratio,
    /// 0 → `none` (`0` under `-p`), `u64::MAX` → `auto`, else nicenum/raw
    /// (dedup_table_quota).
    Quota,
    /// `-` when >= 5000 (`SPA_VERSION_FEATURES`), else decimal (version).
    Version,
    /// Root-vdev state name (health).
    Health,
    /// Raw decimal (guid, load_guid, last_scrubbed_txg, dedupditto).
    Raw,
    /// Index boolean: `off`(0)/`on`(1); any other value skips the row.
    Bool,
    /// Index: `wait`(0)/`continue`(1)/`panic`(2); any other skips the row.
    Failmode,
}

/// One native pool property: name, display class, C table defaults, and the
/// width/flexibility attributes from `zprop_width` / `pd_always_flex`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PropDef {
    name: &'static str,
    /// C `pd_colname` — the short column header (e.g. `DDTQUOTA` for
    /// `dedup_table_quota`). Drives the initial VALUE column width in
    /// `zprop_width`, independent of the full property name.
    colname: &'static str,
    disp: Disp,
    /// Numeric table default (C `pd_default`; 0 unless noted).
    default: u64,
    /// String table default (C `pd_default` string; only `compatibility`
    /// has one — `off` — the rest render as `-`).
    default_str: Option<&'static str>,
    /// `pd_always_flex`: value width always counts (all strings, `guid`,
    /// `load_guid`, `name`).
    flex: bool,
    /// Visible in `get all` (`zprop_iter` skips hidden properties).
    visible: bool,
}

/// The 40 native pool properties in `ZPOOL_PROP_*` order — the `get all`
/// order is the visible subset of this array.
const PROPS: [PropDef; 40] = [
    PropDef {
        name: "size",
        colname: "SIZE",
        disp: Disp::Size,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "capacity",
        colname: "CAP",
        disp: Disp::Percent,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "altroot",
        colname: "ALTROOT",
        disp: Disp::Str,
        default: 0,
        default_str: None,
        flex: true,
        visible: true,
    },
    PropDef {
        name: "health",
        colname: "HEALTH",
        disp: Disp::Health,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "guid",
        colname: "GUID",
        disp: Disp::Raw,
        default: 0,
        default_str: None,
        flex: true,
        visible: true,
    },
    PropDef {
        name: "version",
        colname: "VERSION",
        disp: Disp::Version,
        default: 5000,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "bootfs",
        colname: "BOOTFS",
        disp: Disp::Str,
        default: 0,
        default_str: None,
        flex: true,
        visible: true,
    },
    PropDef {
        name: "delegation",
        colname: "DELEGATION",
        disp: Disp::Bool,
        default: 1,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "autoreplace",
        colname: "REPLACE",
        disp: Disp::Bool,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "cachefile",
        colname: "CACHEFILE",
        disp: Disp::Str,
        default: 0,
        default_str: None,
        flex: true,
        visible: true,
    },
    PropDef {
        name: "failmode",
        colname: "FAILMODE",
        disp: Disp::Failmode,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "listsnapshots",
        colname: "LISTSNAPS",
        disp: Disp::Bool,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "autoexpand",
        colname: "EXPAND",
        disp: Disp::Bool,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "dedupratio",
        colname: "DEDUP",
        disp: Disp::Ratio,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "free",
        colname: "FREE",
        disp: Disp::Size,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "allocated",
        colname: "ALLOC",
        disp: Disp::Size,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "readonly",
        colname: "RDONLY",
        disp: Disp::Bool,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "ashift",
        colname: "ASHIFT",
        disp: Disp::Size,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "comment",
        colname: "COMMENT",
        disp: Disp::Str,
        default: 0,
        default_str: None,
        flex: true,
        visible: true,
    },
    PropDef {
        name: "expandsize",
        colname: "EXPANDSZ",
        disp: Disp::NiceBytes,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "freeing",
        colname: "FREEING",
        disp: Disp::Size,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "fragmentation",
        colname: "FRAG",
        disp: Disp::Frag,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "leaked",
        colname: "LEAKED",
        disp: Disp::Size,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "multihost",
        colname: "MULTIHOST",
        disp: Disp::Bool,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "checkpoint",
        colname: "CKPOINT",
        disp: Disp::NiceBytes,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "load_guid",
        colname: "LOAD_GUID",
        disp: Disp::Raw,
        default: 0,
        default_str: None,
        flex: true,
        visible: true,
    },
    PropDef {
        name: "autotrim",
        colname: "AUTOTRIM",
        disp: Disp::Bool,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "compatibility",
        colname: "COMPATIBILITY",
        disp: Disp::Str,
        default: 0,
        default_str: Some("off"),
        flex: true,
        visible: true,
    },
    PropDef {
        name: "bcloneused",
        colname: "BCLONE_USED",
        disp: Disp::Size,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "bclonesaved",
        colname: "BCLONE_SAVED",
        disp: Disp::Size,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "bcloneratio",
        colname: "BCLONE_RATIO",
        disp: Disp::Ratio,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "dedup_table_size",
        colname: "DDTSIZE",
        disp: Disp::Size,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "dedup_table_quota",
        colname: "DDTQUOTA",
        disp: Disp::Quota,
        default: u64::MAX,
        default_str: None,
        flex: false,
        visible: true,
    },
    PropDef {
        name: "last_scrubbed_txg",
        colname: "LAST_SCRUBBED_TXG",
        disp: Disp::Raw,
        default: 0,
        default_str: None,
        flex: false,
        visible: true,
    },
    // Hidden (explicit-by-name only, never in `all`).
    PropDef {
        name: "name",
        colname: "NAME",
        disp: Disp::Str,
        default: 0,
        default_str: None,
        flex: true,
        visible: false,
    },
    PropDef {
        name: "maxblocksize",
        colname: "MAXBLOCKSIZE",
        disp: Disp::Size,
        default: 0,
        default_str: None,
        flex: false,
        visible: false,
    },
    PropDef {
        name: "tname",
        colname: "TNAME",
        disp: Disp::Str,
        default: 0,
        default_str: None,
        flex: true,
        visible: false,
    },
    PropDef {
        name: "maxdnodesize",
        colname: "MAXDNODESIZE",
        disp: Disp::Size,
        default: 0,
        default_str: None,
        flex: false,
        visible: false,
    },
    PropDef {
        name: "dedupditto",
        colname: "DEDUPDITTO",
        disp: Disp::Raw,
        default: 0,
        default_str: None,
        flex: false,
        visible: false,
    },
    PropDef {
        name: "dedupcached",
        colname: "DEDUPCACHED",
        disp: Disp::Size,
        default: 0,
        default_str: None,
        flex: false,
        visible: false,
    },
];

/// The 47 pool features in `SPA_FEATURE_*` order (C `spa_feature_table`,
/// `module/zcommon/zfeature_common.c`) with their GUIDs.
const FEATURES: [(&'static str, &'static str); 47] = [
    ("async_destroy", "com.delphix:async_destroy"),
    ("empty_bpobj", "com.delphix:empty_bpobj"),
    ("lz4_compress", "org.illumos:lz4_compress"),
    ("multi_vdev_crash_dump", "com.joyent:multi_vdev_crash_dump"),
    ("spacemap_histogram", "com.delphix:spacemap_histogram"),
    ("enabled_txg", "com.delphix:enabled_txg"),
    ("hole_birth", "com.delphix:hole_birth"),
    ("extensible_dataset", "com.delphix:extensible_dataset"),
    ("embedded_data", "com.delphix:embedded_data"),
    ("bookmarks", "com.delphix:bookmarks"),
    ("filesystem_limits", "com.joyent:filesystem_limits"),
    ("large_blocks", "org.open-zfs:large_blocks"),
    ("large_dnode", "org.zfsonlinux:large_dnode"),
    ("sha512", "org.illumos:sha512"),
    ("skein", "org.illumos:skein"),
    ("edonr", "org.illumos:edonr"),
    ("userobj_accounting", "org.zfsonlinux:userobj_accounting"),
    ("encryption", "com.datto:encryption"),
    ("project_quota", "org.zfsonlinux:project_quota"),
    ("device_removal", "com.delphix:device_removal"),
    ("obsolete_counts", "com.delphix:obsolete_counts"),
    ("zpool_checkpoint", "com.delphix:zpool_checkpoint"),
    ("spacemap_v2", "com.delphix:spacemap_v2"),
    ("allocation_classes", "org.zfsonlinux:allocation_classes"),
    ("resilver_defer", "com.datto:resilver_defer"),
    ("bookmark_v2", "com.datto:bookmark_v2"),
    ("redaction_bookmarks", "com.delphix:redaction_bookmarks"),
    ("redacted_datasets", "com.delphix:redacted_datasets"),
    ("bookmark_written", "com.delphix:bookmark_written"),
    ("log_spacemap", "com.delphix:log_spacemap"),
    ("livelist", "com.delphix:livelist"),
    ("device_rebuild", "org.openzfs:device_rebuild"),
    ("zstd_compress", "org.freebsd:zstd_compress"),
    ("draid", "org.openzfs:draid"),
    ("zilsaxattr", "org.openzfs:zilsaxattr"),
    ("head_errlog", "com.delphix:head_errlog"),
    ("blake3", "org.openzfs:blake3"),
    ("block_cloning", "com.fudosecurity:block_cloning"),
    ("vdev_zaps_v2", "com.klarasystems:vdev_zaps_v2"),
    ("redaction_list_spill", "com.delphix:redaction_list_spill"),
    ("raidz_expansion", "org.openzfs:raidz_expansion"),
    ("fast_dedup", "com.klarasystems:fast_dedup"),
    ("longname", "org.zfsonlinux:longname"),
    ("large_microzap", "com.klarasystems:large_microzap"),
    (
        "dynamic_gang_header",
        "com.klarasystems:dynamic_gang_header",
    ),
    ("block_cloning_endian", "com.truenas:block_cloning_endian"),
    ("physical_rewrite", "com.truenas:physical_rewrite"),
];

/// A requested property (C `zprop_list_t` subset).
#[derive(Debug)]
pub(crate) enum PropSpec {
    /// Native pool property (index into [`PROPS`]).
    Native(usize),
    /// `feature@<name>` — the name must be in [`FEATURES`] or the row is
    /// silently skipped.
    Feature(String),
    /// `unsupported@<guid>` — the row is emitted only when the GUID is in
    /// the pool's `feature_stats`.
    Unsupported(String),
    /// User property (contains `:`).
    User(String),
}

/// `zfs_prop_user`: a user property contains `:` and only the allowed
/// characters (`a-z A-Z 0-9 - _ . :`), under `ZAP_MAXNAMELEN`.
pub(crate) fn is_user_prop(name: &str) -> bool {
    if name.len() >= 256 || !name.contains(':') {
        return false;
    }
    name.bytes()
        .all(|b| matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b':'))
}

/// Resolve the property argument (C `zprop_get_list` + `addlist`): `all`
/// expands to the 34 visible properties in table order; otherwise each
/// comma-separated token must be a native property, a `feature@`/
/// `unsupported@` entry, or a user property — anything else is a
/// `bad property list: invalid property '<tok>'` error (rc 2).
pub(crate) fn prop_specs(properties: &str) -> Result<Vec<PropSpec>, String> {
    if properties == "all" {
        return Ok(PROPS
            .iter()
            .enumerate()
            .filter(|(_, p)| p.visible)
            .map(|(i, _)| PropSpec::Native(i))
            .collect());
    }
    if properties.is_empty() {
        return Err("bad property list: no properties specified".to_string());
    }
    let mut specs = Vec::new();
    for tok in properties.split(',') {
        if let Some((i, _)) = PROPS.iter().enumerate().find(|(_, p)| p.name == tok) {
            specs.push(PropSpec::Native(i));
        } else if tok.starts_with("feature@") {
            specs.push(PropSpec::Feature(tok.to_string()));
        } else if tok.starts_with("unsupported@") {
            specs.push(PropSpec::Unsupported(
                tok["unsupported@".len()..].to_string(),
            ));
        } else if is_user_prop(tok) {
            specs.push(PropSpec::User(tok.to_string()));
        } else {
            return Err(format!("bad property list: invalid property '{tok}'"));
        }
    }
    Ok(specs)
}

// ─────────────────────────────────────────────────────────────────────
// Row resolution (C `zpool_get_prop` / `zpool_prop_get_feature`)
// ─────────────────────────────────────────────────────────────────────

/// A resolved `get` row: rendered cells plus its C `pl_width` (used for the
/// VALUE column width).
pub(crate) struct Row {
    /// PROPERTY column text.
    pub(crate) prop: String,
    /// Rendered VALUE cell.
    pub(crate) value: String,
    /// Rendered SOURCE cell.
    pub(crate) source: String,
    /// C `pl_width`: the width contribution of this row's value.
    pub(crate) width: usize,
}

/// Wire `source` bit flags (C `zprop_source_t`): 1=NONE, 2=DEFAULT,
/// 4=TEMPORARY, 8=LOCAL, 0x10=INHERITED, 0x20=RECEIVED.
fn src_str(src: u64) -> &'static str {
    match src {
        1 => "-",
        2 => "default",
        4 => "temporary",
        8 => "local",
        // `inherited from %s` with a NULL source (pool props are never
        // inherited; glibc prints `(null)`).
        0x10 => "inherited from (null)",
        0x20 => "received",
        _ => "-",
    }
}

/// C `zprop_width`: column-name length, raised to 5 for numbers (8 for
/// `health`) and to the longest index name for index properties.
fn base_width(p: &PropDef) -> usize {
    // C `zprop_width`: start from the *column name* (the short `pd_colname`),
    // not the full property name. Raise it to hold any fixed value.
    let n = p.colname.len();
    match p.disp {
        Disp::Str => n,
        Disp::Health => 8,
        Disp::Bool => n.max(3),     // longest bool index `off`
        Disp::Failmode => n.max(8), // longest failmode index `continue`
        // All numeric classes: max(colname, 5).
        _ => n.max(5),
    }
}

/// C `zpool_get_prop` value formatting for numeric classes. Returns `None`
/// when the C row is skipped (index value out of table).
fn render_num(p: &PropDef, v: u64, literal: bool) -> Option<String> {
    match p.disp {
        Disp::Size => Some(if literal {
            v.to_string()
        } else {
            zfs_nicenum(v)
        }),
        Disp::NiceBytes => {
            if v == 0 {
                Some("-".to_string())
            } else if literal {
                Some(v.to_string())
            } else {
                Some(zfs_nicenum(v))
            }
        }
        Disp::Percent => Some(if literal {
            v.to_string()
        } else {
            format!("{v}%")
        }),
        Disp::Frag => {
            if v == u64::MAX {
                Some("-".to_string())
            } else if literal {
                Some(v.to_string())
            } else {
                Some(format!("{v}%"))
            }
        }
        Disp::Ratio => {
            let base = format!("{}.{:02}", v / 100, v % 100);
            Some(if literal { base } else { format!("{base}x") })
        }
        Disp::Quota => {
            if v == 0 {
                Some(if literal {
                    "0".to_string()
                } else {
                    "none".to_string()
                })
            } else if v == u64::MAX {
                Some("auto".to_string())
            } else if literal {
                Some(v.to_string())
            } else {
                Some(zfs_nicenum(v))
            }
        }
        Disp::Version => {
            if v >= 5000 {
                Some("-".to_string())
            } else {
                Some(v.to_string())
            }
        }
        Disp::Health => Some(vdev_state_to_name(v, 0).to_string()),
        Disp::Raw => Some(v.to_string()),
        Disp::Bool => match v {
            0 => Some("off".to_string()),
            1 => Some("on".to_string()),
            _ => None,
        },
        Disp::Failmode => match v {
            0 => Some("wait".to_string()),
            1 => Some("continue".to_string()),
            2 => Some("panic".to_string()),
            _ => None,
        },
        Disp::Str => unreachable!("Str is handled by the caller"),
    }
}

/// Resolve one native property row (C `zpool_get_prop`). The `name`
/// property renders the pool name itself with source `-` (C uses
/// `zpool_get_name`, not the wire nvlist).
fn native_row(pool: &str, p: &PropDef, props: &Nvlist, literal: bool) -> Option<Row> {
    if p.name == "name" {
        return Some(Row {
            prop: p.name.to_string(),
            value: pool.to_string(),
            source: "-".to_string(),
            width: base_width(p).max(pool.len()),
        });
    }
    let sub = props.get_nvlist(p.name);
    let (value, source) = if p.disp == Disp::Str {
        let value = sub
            .and_then(|n| n.get_string("value"))
            .map(str::to_string)
            .or_else(|| p.default_str.map(str::to_string))
            .unwrap_or_else(|| "-".to_string());
        let src = sub.and_then(|n| n.get_u64("source")).unwrap_or(2);
        (value, src)
    } else {
        let v = sub.and_then(|n| n.get_u64("value")).unwrap_or(p.default);
        let src = sub.and_then(|n| n.get_u64("source")).unwrap_or(2);
        let value = render_num(p, v, literal)?;
        (value, src)
    };
    let width = if p.flex || literal {
        base_width(p).max(value.len())
    } else {
        base_width(p)
    };
    Some(Row {
        prop: p.name.to_string(),
        value,
        source: src_str(source).to_string(),
        width,
    })
}

/// C `zpool_prop_get_feature`: `feature@<name>` (name must resolve to a
/// GUID in [`FEATURES`]; refcount absent → `disabled`, 0 → `enabled`,
/// >0 → `active`) and `unsupported@<guid>` (only when present; 0 →
/// `inactive`, >0 → `readonly`). Source is always `local`; the width is
/// the full property name (never value-expanded).
fn feature_row(spec: &PropSpec, features: Option<&Nvlist>) -> Option<Row> {
    match spec {
        PropSpec::Feature(name) => {
            let (fname, guid) = FEATURES
                .iter()
                .find(|(n, _)| *n == name.trim_start_matches("feature@"))?;
            let value = match features.and_then(|f| f.get_u64(guid)) {
                None => "disabled",
                Some(0) => "enabled",
                Some(_) => "active",
            };
            let prop = format!("feature@{fname}");
            Some(Row {
                prop,
                value: value.to_string(),
                source: "local".to_string(),
                width: fname.len() + "feature@".len(),
            })
        }
        PropSpec::Unsupported(guid) => {
            let v = features.and_then(|f| f.get_u64(guid))?;
            let prop = format!("unsupported@{guid}");
            Some(Row {
                prop,
                value: if v == 0 { "inactive" } else { "readonly" }.to_string(),
                source: "local".to_string(),
                width: guid.len() + "unsupported@".len(),
            })
        }
        _ => None,
    }
}

/// C `zpool_get_userprop`: wire value or `-`; source `default` when present,
/// `NONE` (`-`) when absent. Width is the property name.
fn user_row(name: &str, props: &Nvlist) -> Row {
    let sub = props.get_nvlist(name);
    let (value, src) = match sub {
        Some(n) => (
            n.get_string("value").unwrap_or("-").to_string(),
            n.get_u64("source").unwrap_or(1),
        ),
        None => ("-".to_string(), 1),
    };
    Row {
        prop: name.to_string(),
        value,
        source: src_str(src).to_string(),
        width: name.len(),
    }
}

/// Build the display rows (C `get_callback` pool path + `zpool_
/// expand_proplist` feature/userprop expansion). For `all`, the 47
/// `feature@` rows (always) and the `unsupported@` rows (GUIDs present in
/// `feature_stats` but not in the table) are appended after the native and
/// user-property rows.
pub(crate) fn build_rows(
    pool: &str,
    props: &Nvlist,
    features: Option<&Nvlist>,
    specs: Vec<PropSpec>,
    all: bool,
    literal: bool,
) -> Vec<Row> {
    let mut rows = Vec::new();
    for spec in specs {
        match &spec {
            PropSpec::Native(i) => {
                if let Some(row) = native_row(pool, &PROPS[*i], props, literal) {
                    rows.push(row);
                }
            }
            PropSpec::Feature(_) | PropSpec::Unsupported(_) => {
                if let Some(row) = feature_row(&spec, features) {
                    rows.push(row);
                }
            }
            PropSpec::User(name) => rows.push(user_row(name, props)),
        }
    }
    if all {
        // User properties from the wire nvlist (C `pl_all` expansion, wire
        // order), then the 47 feature rows in `SPA_FEATURE_*` order.
        for (name, _) in props.iter() {
            if is_user_prop(name) {
                rows.push(user_row(name, props));
            }
        }
        for (name, _) in FEATURES {
            let spec = PropSpec::Feature(name.to_string());
            if let Some(row) = feature_row(&spec, features) {
                rows.push(row);
            }
        }
        // One `unsupported@<guid>` row per unknown GUID in `feature_stats`.
        if let Some(features) = features {
            for (guid, _) in features.iter() {
                if !FEATURES.iter().any(|(_, g)| *g == guid) {
                    let spec = PropSpec::Unsupported(guid.to_string());
                    if let Some(row) = feature_row(&spec, Some(features)) {
                        rows.push(row);
                    }
                }
            }
        }
    }
    rows
}

// ─────────────────────────────────────────────────────────────────────
// Column widths and rendering (C `zprop_print_headers` /
// `zprop_print_one_property`)
// ─────────────────────────────────────────────────────────────────────

/// Computed column widths (C `cb_colwidths` for the three variable columns).
pub(crate) struct Widths {
    /// NAME: max(4, pool-name length).
    pub(crate) name: usize,
    /// PROPERTY: max(8, longest property name).
    pub(crate) property: usize,
    /// VALUE: max(5, longest resolved value width).
    pub(crate) value: usize,
}

pub(crate) fn compute_widths(pool: &str, rows: &[Row]) -> Widths {
    Widths {
        name: 4.max(pool.len()),
        property: 8.max(rows.iter().map(|r| r.prop.len()).max().unwrap_or(0)),
        value: 5.max(rows.iter().map(|r| r.width).max().unwrap_or(0)),
    }
}

/// The C header word for a column.
fn header_name(c: Col) -> &'static str {
    match c {
        Col::Name => "NAME",
        Col::Property => "PROPERTY",
        Col::Value => "VALUE",
        Col::Source => "SOURCE",
    }
}

/// Render the `get` output: the header (unless `-H`) plus one line per row.
/// Non-last columns are left-padded to their width plus two spaces (a single
/// tab in `-H` mode); the last column is raw. With no rows, nothing is
/// printed at all (C only emits the header on the first collected
/// property).
pub(crate) fn render(
    pool: &str,
    cols: &[Col],
    rows: &[Row],
    w: &Widths,
    headerless: bool,
) -> String {
    if rows.is_empty() {
        return String::new();
    }
    let width_for = |c: Col| match c {
        Col::Name => w.name,
        Col::Property => w.property,
        Col::Value => w.value,
        Col::Source => 6, // the source column is always last (printed raw)
    };
    let mut out = String::new();
    if !headerless {
        for (i, c) in cols.iter().enumerate() {
            let last = i + 1 == cols.len();
            let s = header_name(*c);
            if last {
                out.push_str(s);
            } else {
                out.push_str(&format!("{:<w$}  ", s, w = width_for(*c)));
            }
        }
        out.push('\n');
    }
    for r in rows {
        for (i, c) in cols.iter().enumerate() {
            let last = i + 1 == cols.len();
            let s = match c {
                Col::Name => pool,
                Col::Property => r.prop.as_str(),
                Col::Value => r.value.as_str(),
                Col::Source => r.source.as_str(),
            };
            if last {
                out.push_str(s);
            } else if headerless {
                out.push_str(s);
                out.push('\t');
            } else {
                out.push_str(&format!("{:<w$}  ", s, w = width_for(*c)));
            }
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_columns_defaults_and_errors() {
        assert_eq!(parse_columns("name"), Ok(vec![Col::Name]));
        assert_eq!(
            parse_columns("name,property,value,source"),
            Ok(vec![Col::Name, Col::Property, Col::Value, Col::Source])
        );
        assert_eq!(
            parse_columns("all"),
            Ok(vec![Col::Name, Col::Property, Col::Value, Col::Source])
        );
        // Fifth token → too many (also any token after `all`).
        assert!(matches!(
            parse_columns("name,property,value,source,x"),
            Err(OColError::TooMany)
        ));
        assert!(matches!(parse_columns("all,x"), Err(OColError::TooMany)));
        // `all` only as the first token.
        assert!(matches!(
            parse_columns("name,all"),
            Err(OColError::AllConflict)
        ));
        // Unknown / empty tokens.
        assert!(matches!(parse_columns("bogus"), Err(OColError::Invalid(_))));
        assert!(matches!(parse_columns("name,"), Err(OColError::Invalid(_))));
        assert!(matches!(parse_columns(""), Err(OColError::Invalid(_))));
        // Column order follows the argument.
        assert_eq!(
            parse_columns("value,source"),
            Ok(vec![Col::Value, Col::Source])
        );
    }

    #[test]
    fn prop_specs_validation() {
        // `all` → the 34 visible properties in table order.
        let all = prop_specs("all").unwrap();
        assert_eq!(all.len(), 34);
        assert!(matches!(all[0], PropSpec::Native(0))); // size
                                                        // Native + feature + user tokens.
        let mix = prop_specs("size,feature@lz4_compress,com.example:foo").unwrap();
        assert_eq!(mix.len(), 3);
        assert!(matches!(mix[1], PropSpec::Feature(_)));
        assert!(matches!(mix[2], PropSpec::User(_)));
        // Hidden properties are valid by name.
        assert!(prop_specs("dedupcached").is_ok());
        // Unknown → the C error line.
        let err = prop_specs("bogus").unwrap_err();
        assert_eq!(err, "bad property list: invalid property 'bogus'");
        let err = prop_specs("size,bogus").unwrap_err();
        assert_eq!(err, "bad property list: invalid property 'bogus'");
    }

    #[test]
    fn value_formatting_matches_c() {
        // Format through the row builder with a synthetic wire nvlist.
        let mut props = Nvlist::new();
        let mut size = Nvlist::new();
        size.set_u64("value", 251658240);
        size.set_u64("source", 1);
        props.set_nvlist("size", size);
        let mut frag = Nvlist::new();
        frag.set_u64("value", 16);
        frag.set_u64("source", 1);
        props.set_nvlist("fragmentation", frag);
        let mut ckpt = Nvlist::new();
        ckpt.set_u64("value", 0);
        ckpt.set_u64("source", 1);
        props.set_nvlist("checkpoint", ckpt);
        let mut ratio = Nvlist::new();
        ratio.set_u64("value", 123);
        ratio.set_u64("source", 1);
        props.set_nvlist("dedupratio", ratio);
        let mut quota = Nvlist::new();
        quota.set_u64("value", u64::MAX);
        quota.set_u64("source", 2);
        props.set_nvlist("dedup_table_quota", quota);
        let mut ver = Nvlist::new();
        ver.set_u64("value", 5000);
        ver.set_u64("source", 2);
        props.set_nvlist("version", ver);
        let mut health = Nvlist::new();
        health.set_u64("value", 7);
        health.set_u64("source", 1);
        props.set_nvlist("health", health);

        let specs =
            prop_specs("size,fragmentation,checkpoint,dedupratio,dedup_table_quota,version,health")
                .unwrap();
        let rows = build_rows("pb", &props, None, specs, false, false);
        let get = |name: &str| rows.iter().find(|r| r.prop == name).unwrap();
        assert_eq!(get("size").value, "240M");
        assert_eq!(get("size").source, "-");
        assert_eq!(get("fragmentation").value, "16%");
        assert_eq!(get("checkpoint").value, "-");
        assert_eq!(get("dedupratio").value, "1.23x");
        assert_eq!(get("dedup_table_quota").value, "auto");
        assert_eq!(get("version").value, "-");
        assert_eq!(get("version").source, "default");
        assert_eq!(get("health").value, "ONLINE");

        // `-p`: literal values, ratio without the `x`.
        let specs = prop_specs("size,dedupratio,checkpoint").unwrap();
        let rows = build_rows("pb", &props, None, specs, false, true);
        let get = |name: &str| rows.iter().find(|r| r.prop == name).unwrap();
        assert_eq!(get("size").value, "251658240");
        assert_eq!(get("dedupratio").value, "1.23");
        assert_eq!(get("checkpoint").value, "-"); // 0 → `-` even literal

        // Absent properties take the C table defaults (source `default`).
        let empty = Nvlist::new();
        let specs = prop_specs("delegation,comment,ashift").unwrap();
        let rows = build_rows("pb", &empty, None, specs, false, false);
        let get = |name: &str| rows.iter().find(|r| r.prop == name).unwrap();
        assert_eq!(get("delegation").value, "on");
        assert_eq!(get("comment").value, "-");
        assert_eq!(get("ashift").value, "0");
        for r in &rows {
            assert_eq!(r.source, "default");
        }
    }

    #[test]
    fn feature_rows_and_skips() {
        // Refcount absent → disabled; 0 → enabled; >0 → active.
        let mut feats = Nvlist::new();
        feats.set_u64("org.illumos:lz4_compress", 3);
        feats.set_u64("com.delphix:empty_bpobj", 0);
        // `lz4_compress` active, `empty_bpobj` enabled, the rest disabled.
        let specs =
            prop_specs("feature@lz4_compress,feature@empty_bpobj,feature@async_destroy").unwrap();
        let rows = build_rows("pb", &Nvlist::new(), Some(&feats), specs, false, false);
        let get = |name: &str| rows.iter().find(|r| r.prop == name).unwrap();
        assert_eq!(get("feature@lz4_compress").value, "active");
        assert_eq!(get("feature@empty_bpobj").value, "enabled");
        assert_eq!(get("feature@async_destroy").value, "disabled");
        for r in &rows {
            assert_eq!(r.source, "local");
        }

        // Unknown feature name → row silently skipped.
        let specs = prop_specs("feature@nonexistent").unwrap();
        assert!(build_rows("pb", &Nvlist::new(), Some(&feats), specs, false, false).is_empty());

        // `unsupported@`: present → inactive/readonly, absent → skipped.
        feats.set_u64("com.example:unknown", 0);
        let specs =
            prop_specs("unsupported@com.example:unknown,unsupported@com.example:missing").unwrap();
        let rows = build_rows("pb", &Nvlist::new(), Some(&feats), specs, false, false);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].prop, "unsupported@com.example:unknown");
        assert_eq!(rows[0].value, "inactive");
    }

    #[test]
    fn widths_and_render_layout() {
        let mut props = Nvlist::new();
        let mut comment = Nvlist::new();
        comment.set_string("value", "world");
        comment.set_u64("source", 8);
        props.set_nvlist("comment", comment);
        let mut size = Nvlist::new();
        size.set_u64("value", 251658240);
        size.set_u64("source", 1);
        props.set_nvlist("size", size);

        let specs = prop_specs("comment,size").unwrap();
        let rows = build_rows("pb", &props, None, specs, false, false);
        let w = compute_widths("pb", &rows);
        assert_eq!((w.name, w.property, w.value), (4, 8, 7));
        let cols = default_columns();
        assert_eq!(
            render("pb", &cols, &rows, &w, false),
            "NAME  PROPERTY  VALUE    SOURCE\n\
             pb    comment   world    local\n\
             pb    size      240M     -\n"
        );
        // `-H`: no header, tab separators, last column raw.
        assert_eq!(
            render("pb", &cols, &rows, &w, true),
            "pb\tcomment\tworld\tlocal\npb\tsize\t240M\t-\n"
        );
        // `-o value`: last column raw, no padding.
        let vonly = vec![Col::Value];
        assert_eq!(
            render("pb", &vonly, &rows, &w, false),
            "VALUE\nworld\n240M\n"
        );

        // Empty rows → nothing at all (C prints no header).
        assert_eq!(render("pb", &cols, &[], &w, false), "");

        // `name` row: value = pool name, source `-`.
        let specs = prop_specs("name").unwrap();
        let rows = build_rows("pb", &props, None, specs, false, false);
        let w = compute_widths("pb", &rows);
        assert_eq!(
            render("pb", &default_columns(), &rows, &w, false),
            "NAME  PROPERTY  VALUE  SOURCE\npb    name      pb     -\n"
        );
    }

    #[test]
    fn usage_body_is_byte_exact() {
        // The body is 1725 bytes: from the leading tab through the final
        // newline; 46 lines.
        assert_eq!(GET_USAGE_BODY.len(), 1725);
        assert!(GET_USAGE_BODY.starts_with("\tget [-Hp] "));
        assert!(GET_USAGE_BODY.ends_with("See zpool-features(7).\n"));
        assert_eq!(GET_USAGE_BODY.lines().count(), 45);
    }
}

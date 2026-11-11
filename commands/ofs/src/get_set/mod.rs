//! `ofs get` / `ofs set` — the `zfs` dataset-property surface (engine mode).
//!
//! C `zfs get` / `zfs set` parity is the byte-parity contract: the option
//! surface, the table / JSON rendering, the error wording, and the exit
//! codes are pinned to OpenZFS 2.4.4 (probed live and cross-checked against
//! `cmd/zfs/zfs_main.c`).  The two commands share the option vocabulary and
//! the plumbing:
//!
//! - [`get`] — the full `zfs get` surface (`-r -H -p -j --json-int -d -o
//!   -t -s`, multiple datasets);
//! - [`set`] — the `zfs set` gates (open → parse the value against the
//!   property's kind → DSL set);
//! - [`quota`] — the `userquota@` / `groupquota@` / `...objquota@` /
//!   `...used@` family (C `zfs_valid_proplist` / `zfs_prop_get_userquota`
//!   semantics) — routed by both `get` and `set`, served from the
//!   dataset's ZPL rather than the DSL registry;
//! - [`GetOptions`] / [`GetField`] / [`GetCell`] — the option and column
//!   models both the CLI and the unit tests react to;
//! - [`parse_size`] — the nicenum size parser (`set`'s integer values);
//! - [`open_pool`] / [`mount_dataset`] / [`cannot_open`] — the `zfs_open`
//!   error paths (the DSL pool, and the dataset's ZPL for the quota
//!   family).
//!
//! Documented deviations from C (the MVP engine is a subset):
//!
//! - `-o` has four fields (`name,property,value,source`); C's `received`
//!   column (K6) is out of scope — `received` is not a valid `-o` token and
//!   `-o all` selects these four (C selects five);
//! - integer properties render in the literal form (C's `zfs get -p`
//!   form; C's default is a nicenum, e.g. `128K`, so `-p` is accepted as a
//!   no-op) — except the `quota` / `refquota` / `reservation` /
//!   `refreservation` family, which renders C's default form (probed:
//!   `0` → `none`, `1048576` → `1M`, `512` → `512B`);
//! - JSON's `inherited` source carries `data: "-"` (the inherited-from
//!   dataset is not tracked in the MVP);
//! - the quota-family specifics are documented in [`quota`]'s header
//!   (the project family, the float nicenum values, snapshot rows).

pub mod get;
pub mod quota;
pub mod set;

use std::collections::HashSet;

use anyhow::{bail, Result};
use oxidefs_core::Txg;
use oxidefs_server::engine::AnyPool;

use crate::common::engine_mode;

/// `ofs get`'s parsed options — each flag of C `zfs get`'s option surface
/// is one field, so the rest of the code reacts to a field, never to a raw
/// CLI string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetOptions {
    /// `-r` — include descendant datasets recursively.
    pub recursive: bool,
    /// `-H` — elide the header row (default: shown).
    pub header: bool,
    /// `-p` — literal (parsable) values.  A no-op in the MVP: the engine
    /// already renders literals (C's `zfs get -p` form).
    pub literal: bool,
    /// `-j` — JSON output.
    pub json: bool,
    /// `--json-int` — JSON numbers for integer values (requires `-j`).
    pub json_int: bool,
    /// `-d MAX` — maximum depth below each named dataset (implies `-r`,
    /// C `zfs get`'s `parse_depth`).
    pub depth: Option<u32>,
    /// `-o FIELDS` — output columns (default: `name,property,value,source`).
    pub output: Option<String>,
    /// `-t TYPES` — dataset-type filter (comma list).
    pub types: Option<String>,
    /// `-s SOURCES` — property-source filter (comma list).
    pub sources: Option<String>,
}

impl Default for GetOptions {
    fn default() -> Self {
        Self {
            recursive: false,
            header: true,
            literal: false,
            json: false,
            json_int: false,
            depth: None,
            output: None,
            types: None,
            sources: None,
        }
    }
}

/// One selectable `zfs get` output column (the `-o FIELDS` vocabulary).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GetField {
    /// The dataset name.
    Name,
    /// The property name.
    Property,
    /// The value.
    Value,
    /// The value's source.
    Source,
}

/// A column's header text (C `zfs get`'s column names).
pub fn field_title(field: GetField) -> &'static str {
    match field {
        GetField::Name => "NAME",
        GetField::Property => "PROPERTY",
        GetField::Value => "VALUE",
        GetField::Source => "SOURCE",
    }
}

/// One display row in the combined `zfs get` output (a dataset × a
/// property).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetCell {
    /// The dataset name.
    pub name: String,
    /// The property name.
    pub property: String,
    /// The value (engine-rendered).
    pub value: String,
    /// The source (`-` / `default` / `local` / `inherited` / `received` /
    /// `temporary`).
    pub source: String,
}

/// `ofs set`'s arguments (C `zfs set <prop>=<value> <ds>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetArgs {
    /// The property name.
    pub prop: String,
    /// The raw value (unparsed).
    pub raw: String,
    /// The dataset.
    pub dataset: String,
}

/// The default column set (C `zfs get`'s default: `NAME PROPERTY VALUE
/// SOURCE`).
const DEFAULT_COLUMNS: [GetField; 4] = [
    GetField::Name,
    GetField::Property,
    GetField::Value,
    GetField::Source,
];

/// Parse `-o FIELDS` into an ordered, de-duplicated column list (C `zfs
/// get -o`; default: `name,property,value,source`).
///
/// `all` selects the default set.  Unknown fields are the C
/// `invalid column name '<f>'` error (the caller exits 2).  Documented
/// deviation: C's `all` also includes `received` (K6); the MVP's four-field
/// model does not, and `received` is rejected like any unknown field.
pub fn resolve_columns(spec: Option<&str>) -> Result<Vec<GetField>> {
    let spec = match spec {
        None => return Ok(DEFAULT_COLUMNS.to_vec()),
        Some(s) => s.trim(),
    };
    if spec == "all" {
        return Ok(DEFAULT_COLUMNS.to_vec());
    }
    let mut out: Vec<GetField> = Vec::new();
    for tok in spec.split(',') {
        let t = tok.trim();
        if t.is_empty() {
            continue; // C `strtok` skips empty tokens (trailing comma OK)
        }
        let field = match t {
            "name" => GetField::Name,
            "property" => GetField::Property,
            "value" => GetField::Value,
            "source" => GetField::Source,
            other => bail!("invalid column name '{other}'"),
        };
        if !out.contains(&field) {
            out.push(field);
        }
    }
    if out.is_empty() {
        bail!("invalid column name ''");
    }
    Ok(out)
}

/// Parse `-t TYPES` into the set of allowed dataset types (C `zfs get -t`;
/// the full vocabulary including the `fs` / `vol` / `snap` aliases,
/// `bookmark`, and `all`).  Unknown types are the C `invalid type '<t>'`
/// error (the caller exits 2).  An empty set matches nothing (C's zero
/// `type_mask`).
pub fn parse_types(spec: &str) -> Result<HashSet<String>> {
    let mut out = HashSet::new();
    for tok in spec.split(',') {
        let t = tok.trim();
        if t.is_empty() {
            continue; // C `strtok` skips empty tokens
        }
        let canonical = match t {
            "filesystem" | "fs" => "filesystem",
            "volume" | "vol" => "volume",
            "snapshot" | "snap" => "snapshot",
            "bookmark" => "bookmark",
            "all" => "all",
            other => bail!("invalid type '{other}'"),
        };
        out.insert(canonical.to_string());
    }
    Ok(out)
}

/// Whether a dataset type passes the `-t` filter (`None` / an `all` token /
/// a matching canonical type).  The engine never emits `bookmark` rows, so
/// a `bookmark`-only filter selects nothing.
pub fn type_allowed(types: &Option<HashSet<String>>, dataset_type: &str) -> bool {
    match types {
        None => true,
        Some(set) => set.contains("all") || set.contains(dataset_type),
    }
}

/// Whether the `-t` filter selects **exactly** snapshots (or exactly
/// bookmarks) — C's special case: `-t snap` without `-r` / `-d` forces a
/// one-level recursion that lists the named datasets' snapshots.
pub fn types_snap_or_bookmark_only(types: &HashSet<String>) -> bool {
    types.len() == 1 && (types.contains("snapshot") || types.contains("bookmark"))
}

/// Parse `-s SOURCES` into the set of allowed sources (C `zfs get -s`):
/// `local`, `default`, `inherited`, `received`, `temporary`, plus `none`
/// (selects the source-`-` rows, e.g. derived properties).  `-` itself is
/// **not** a valid token (C: `invalid source '-'`); unknown tokens are the
/// C `invalid source '<s>'` error (the caller exits 2).  An empty set
/// matches nothing (C's zero `src_mask`).
pub fn parse_sources(spec: &str) -> Result<HashSet<String>> {
    let mut out = HashSet::new();
    for tok in spec.split(',') {
        let t = tok.trim();
        if t.is_empty() {
            continue; // C `strtok` skips empty tokens
        }
        let source = match t {
            "local" => "local",
            "default" => "default",
            "inherited" => "inherited",
            "received" => "received",
            "temporary" => "temporary",
            "none" => "-",
            other => bail!("invalid source '{other}'"),
        };
        out.insert(source.to_string());
    }
    Ok(out)
}

/// Parse a stored integer property value (C `zfs_nicestrtonum`): a plain
/// number or a nicenum size (`8K`, `10G`, ...).  Zero is legal (a property
/// may be cleared to zero — unlike a volume size).  Garbage is the C
/// `invalid value for '<prop>'` error (the `set` caller exits 255 with the
/// `bad numeric value` wording).
pub fn parse_size(prop: &str, raw: &str) -> Result<u64> {
    let trimmed = raw.trim();
    let last = *trimmed
        .as_bytes()
        .last()
        .ok_or_else(|| anyhow::anyhow!("invalid value for '{prop}'"))?;
    let (digits, mult) = match last {
        c if c.is_ascii_digit() => (trimmed, 1u64),
        b'b' | b'B' => (&trimmed[..trimmed.len() - 1], 1u64),
        b'k' | b'K' => (&trimmed[..trimmed.len() - 1], 1u64 << 10),
        b'm' | b'M' => (&trimmed[..trimmed.len() - 1], 1u64 << 20),
        b'g' | b'G' => (&trimmed[..trimmed.len() - 1], 1u64 << 30),
        b't' | b'T' => (&trimmed[..trimmed.len() - 1], 1u64 << 40),
        b'p' | b'P' => (&trimmed[..trimmed.len() - 1], 1u64 << 50),
        _ => bail!("invalid value for '{prop}'"),
    };
    digits
        .trim()
        .parse::<u64>()
        .map_err(|_| anyhow::anyhow!("invalid value for '{prop}'"))
        .and_then(|value| {
            value
                .checked_mul(mult)
                .ok_or_else(|| anyhow::anyhow!("invalid value for '{prop}'"))
        })
}

/// The engine-mode gate shared by `get` / `set` (both require the engine
/// backend; `OFS_ROOT` names the engine root): unset → a one-line stderr
/// message, exit 1.
pub fn require_engine_mode(cmd: &str) {
    if !engine_mode() {
        eprintln!("ofs: {cmd} is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
}

/// Open the pool that owns `dataset` (C `zfs get` / `zfs set`'s
/// `zfs_open` path): a missing pool is the C `cannot open '<ds>': dataset
/// does not exist` wording (exit 1, `verb` = `get` / `set property for`);
/// other open failures get the engine's verb-aware wording. The pool may be
/// a separate-vdev engine pool or a C-compatible SPA pool (C opens
/// whichever registered pool owns the dataset — the CLI cannot tell them
/// apart).
pub fn open_pool(dataset: &str, verb: &str) -> AnyPool {
    let root = oxidefs_server::engine::default_root();
    // A pool-root snapshot (`pool@tag`) has no `/`, so the `@`-tag is
    // stripped too (the pool is the snapshot's head).
    let pool_name = dataset
        .split('/')
        .next()
        .unwrap_or(dataset)
        .split('@')
        .next()
        .unwrap_or(dataset);
    match oxidefs_server::engine::AnyPool::open(&root, pool_name) {
        Ok(pool) => pool,
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_server::engine::error_message(verb, dataset, &e)
            );
            std::process::exit(1);
        }
    }
}

/// The C `cannot open` failure (the missing-pool / missing-dataset wording
/// shared by `zfs get` and `zfs set`): the exit code + the exact C stderr
/// line.
pub fn cannot_open(dataset: &str) -> (i32, String) {
    (
        1,
        format!("cannot open '{dataset}': dataset does not exist"),
    )
}

/// Open the dataset's ZPL under the engine root (C `zfs_open` for the
/// ZPL-side commands — `userspace` / `groupspace` / the `get` / `set`
/// quota family): a missing dataset is the C `cannot open '…': dataset
/// does not exist` wording (exit 1).
pub fn mount_dataset(dataset: &str) -> oxidefs_server::engine::Zfs {
    let root = oxidefs_server::engine::default_root();
    match oxidefs_server::engine::zpl_mount(&root, dataset, Txg::MINIMUM) {
        Ok(zfs) => zfs,
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_server::engine::error_message("open", dataset, &e)
            );
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_default_and_all() {
        let expected = vec![
            GetField::Name,
            GetField::Property,
            GetField::Value,
            GetField::Source,
        ];
        assert_eq!(resolve_columns(None).unwrap(), expected);
        assert_eq!(resolve_columns(Some("all")).unwrap(), expected);
    }

    #[test]
    fn columns_order_preserved_deduped() {
        assert_eq!(
            resolve_columns(Some("value,source")).unwrap(),
            vec![GetField::Value, GetField::Source]
        );
        assert_eq!(
            resolve_columns(Some("value,value,name")).unwrap(),
            vec![GetField::Value, GetField::Name]
        );
        // Trailing comma: C `strtok` skips empty tokens.
        assert_eq!(
            resolve_columns(Some("name,")).unwrap(),
            vec![GetField::Name]
        );
        assert_eq!(
            resolve_columns(Some(" source , value ")).unwrap(),
            vec![GetField::Source, GetField::Value]
        );
    }

    #[test]
    fn columns_unknown_field() {
        let err = resolve_columns(Some("received")).unwrap_err();
        assert_eq!(err.to_string(), "invalid column name 'received'");
        let err = resolve_columns(Some("name,bogus")).unwrap_err();
        assert_eq!(err.to_string(), "invalid column name 'bogus'");
        let err = resolve_columns(Some("")).unwrap_err();
        assert_eq!(err.to_string(), "invalid column name ''");
    }

    #[test]
    fn types_vocabulary() {
        let t = parse_types("fs,vol,snap").unwrap();
        assert!(t.contains("filesystem"));
        assert!(t.contains("volume"));
        assert!(t.contains("snapshot"));
        let t = parse_types("bookmark,all").unwrap();
        assert!(t.contains("bookmark"));
        assert!(t.contains("all"));
        let err = parse_types("bogus").unwrap_err();
        assert_eq!(err.to_string(), "invalid type 'bogus'");
        // An empty set (C's zero `type_mask`) matches nothing.
        let none = parse_types("").unwrap();
        assert!(!type_allowed(&Some(none), "filesystem"));
        assert!(type_allowed(&None, "filesystem"));
        assert!(type_allowed(&Some(parse_types("all").unwrap()), "volume"));
        assert!(!type_allowed(
            &Some(parse_types("snap").unwrap()),
            "filesystem"
        ));
        assert!(type_allowed(
            &Some(parse_types("fs").unwrap()),
            "filesystem"
        ));
        // The engine emits no bookmarks: a bookmark-only filter selects
        // nothing.
        assert!(!type_allowed(
            &Some(parse_types("bookmark").unwrap()),
            "filesystem"
        ));
    }

    #[test]
    fn snap_or_bookmark_only_special_case() {
        assert!(types_snap_or_bookmark_only(&parse_types("snap").unwrap()));
        assert!(types_snap_or_bookmark_only(
            &parse_types("snapshot").unwrap()
        ));
        assert!(types_snap_or_bookmark_only(
            &parse_types("bookmark").unwrap()
        ));
        assert!(!types_snap_or_bookmark_only(
            &parse_types("fs,snap").unwrap()
        ));
        assert!(!types_snap_or_bookmark_only(
            &parse_types("snap,bookmark").unwrap()
        ));
        assert!(!types_snap_or_bookmark_only(&parse_types("all").unwrap()));
    }

    #[test]
    fn sources_vocabulary() {
        let s = parse_sources("local,none").unwrap();
        assert!(s.contains("local"));
        assert!(s.contains("-")); // `none` selects the source-`-` rows
        assert_eq!(s.len(), 2);
        let all = parse_sources("default,inherited,received,temporary").unwrap();
        assert_eq!(all.len(), 4);
        // `-` itself is rejected (C: `invalid source '-'`).
        let err = parse_sources("-").unwrap_err();
        assert_eq!(err.to_string(), "invalid source '-'");
        let err = parse_sources("bogus").unwrap_err();
        assert_eq!(err.to_string(), "invalid source 'bogus'");
    }

    #[test]
    fn size_parsing() {
        assert_eq!(parse_size("quota", "512").unwrap(), 512);
        assert_eq!(parse_size("quota", "0").unwrap(), 0);
        assert_eq!(parse_size("quota", "1024b").unwrap(), 1024);
        assert_eq!(parse_size("recordsize", "4K").unwrap(), 4 * 1024);
        assert_eq!(parse_size("quota", "4G").unwrap(), 4u64 << 30);
        assert_eq!(parse_size("quota", " 128 ").unwrap(), 128);
        assert!(parse_size("quota", "abc").is_err());
        assert!(parse_size("quota", "").is_err());
        assert!(parse_size("quota", "1x").is_err());
    }
}

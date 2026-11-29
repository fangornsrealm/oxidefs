//! `ofs get` — the full `zfs get` option surface (engine mode).
//!
//! C `zfs get` parity (OpenZFS 2.4.4, probed):
//!
//! - `get <prop[,...]|all> <dataset>...` — the first positional is the
//!   property list (a comma list, or `all`), the rest are datasets;
//! - `-r` recursion in C order (node → its snapshots → children), `-d MAX`
//!   caps the depth and implies `-r` (C `parse_depth`);
//! - `-H` elides the header (rows then render tab-separated, C `-H`);
//! - `-p` is accepted as a no-op (the engine renders the literal form —
//!   C's `zfs get -p` — except the `quota` / `refquota` / `reservation` /
//!   `refreservation` family, which renders C's default nicenum/`none`);
//! - `-j` / `--json-int` — C-shaped JSON (`output_version` + a `datasets`
//!   object keyed by name, C key order, compact);
//! - `-o FIELDS` — the output columns (`name,property,value,source,all`);
//! - `-t TYPES` / `-s SOURCES` — the dataset-type / property-source
//!   filters;
//! - multiple datasets: a missing one is `cannot open '…'` (stderr, rc 1)
//!   *after* the found rows (JSON: errors only, no document).
//!
//! The quota family (`userquota@` / `groupquota@` / `...objquota@` /
//! `...used@`) passes the property-list gate (C `zprop_get_list` accepts
//! the quota prefixes as user properties) and resolves per-dataset from
//! the ZPL (C `zfs_prop_get_userquota`, source `local`) instead of the
//! DSL registry — see [`super::quota::quota_row`].
//!
//! Validation order is C's (all exit 2, before any dataset is opened):
//! `-o` → `-s` → `-t` → the `--json-int` gate → the property list → the
//! dataset resolution.

use anyhow::Result;
use oxidefs_server::engine::{prop_known, user_prop_valid, PropertyRow};

use super::{
    cannot_open, field_title, open_pool, parse_sources, parse_types, quota, require_engine_mode,
    resolve_columns, type_allowed, types_snap_or_bookmark_only, GetCell, GetField, GetOptions,
};
use crate::common::{driver_is_kernel, kernel_unsupported, validate_dataset_name};

/// Print a pure-function error and exit 2 (C `zfs get`'s usage-error path);
/// the pure functions keep returning `Result` so the unit tests can assert
/// the wording.
fn usage_exit<T>(result: anyhow::Result<T>) -> T {
    match result {
        Ok(value) => value,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    }
}

/// `ofs get <prop[,...]|all> <dataset>...` (engine mode) with the full C
/// `zfs get` option surface.
pub fn run(prop_list: &str, datasets: &[String], opts: &GetOptions) -> Result<()> {
    // M3 kernel driver (18_PLAN §4.1): there is no kernel GetProp `IocCmd`
    // for datasets — the scope gap is reported (SKIP) rather than a
    // spurious FAIL.
    if driver_is_kernel() {
        kernel_unsupported("get");
    }

    require_engine_mode("get");

    // ── C validation order (exit 2, before any dataset is opened) ───────
    let columns = usage_exit(resolve_columns(opts.output.as_deref()));
    let sources = match &opts.sources {
        Some(spec) => Some(usage_exit(parse_sources(spec))),
        None => None,
    };
    let types = match &opts.types {
        Some(spec) => Some(usage_exit(parse_types(spec))),
        None => None,
    };
    if opts.json_int && !opts.json {
        eprintln!("'--json-int' only works with '-j' option");
        std::process::exit(2);
    }
    let props = parse_prop_list(prop_list);

    // ── Recursion / depth (C: `-d` implies `-r`; the `-t snap` special
    //    case forces a one-level recursion without `-r` / `-d`) ──────────
    let mut recursive = opts.recursive || opts.depth.is_some();
    let mut limit: Option<usize> = opts.depth.map(|d| d as usize);
    if let Some(set) = &types {
        if !recursive && types_snap_or_bookmark_only(set) {
            recursive = true;
            limit = Some(1);
        }
    }

    // ── Dataset resolution (C argv order for the `cannot open` errors;
    //    recursion expands each named head to its subtree) ──────────────
    let mut missing: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut entries: Vec<Entry> = Vec::new();

    for ds in datasets {
        validate_dataset_name(ds)?;
        // C `zfs_open`: a missing pool is the `cannot open` path (exit 1);
        // a missing dataset (or pool) is collected; the found rows still
        // print first (the error exits rc 1 at the end).
        let pool = open_pool(ds, "get");
        if pool.dataset(ds).is_none() {
            missing.push(ds.clone());
            continue;
        }
        let rows = pool.dataset_rows(true);
        let head_type = rows
            .iter()
            .find(|r| r.name == *ds)
            .map(|r| r.r#type.clone())
            .unwrap_or_else(|| "filesystem".to_string());

        // The head (depth 0) always lists when its type allows.
        let mut selected: Vec<String> = Vec::new();
        if type_allowed(&types, &head_type) {
            selected.push(ds.clone());
        }
        if recursive {
            // The head's own snapshots (C order: node → its snapshots).
            let snap_prefix = format!("{ds}@");
            for r in &rows {
                if r.name.starts_with(&snap_prefix)
                    && limit.map_or(true, |l| 0usize < l)
                    && type_allowed(&types, &r.r#type)
                {
                    selected.push(r.name.clone());
                }
            }
            // Descendants below the head (depth = components below it; a
            // child's snapshot carries its head's depth).
            let prefix = format!("{ds}/");
            for r in &rows {
                let Some(rest) = r.name.strip_prefix(&prefix) else {
                    continue;
                };
                let is_snap = rest.contains('@');
                let head_part = rest.split('@').next().unwrap_or(rest);
                if !type_allowed(&types, &r.r#type) {
                    continue;
                }
                let depth = head_part.split('/').count();
                if is_snap {
                    // A depth-`d` head's snapshots list when `d < limit`.
                    if limit.map_or(true, |l| depth < l) {
                        selected.push(r.name.clone());
                    }
                } else if limit.map_or(true, |l| depth <= l) {
                    selected.push(r.name.clone());
                }
            }
        }

        for name in selected {
            if !seen.insert(name.clone()) {
                continue; // dedupe across overlapping heads (C)
            }
            let prop_rows: Vec<PropertyRow> = {
                // C `zfs get`: the properties render in list order.  The
                // quota family resolves from the dataset's ZPL (C
                // `zfs_prop_get_userquota`; source `local`, or C's `-`/`-`
                // fetch-failure row); the rest resolve through the DSL.
                if props.iter().any(|p| p == "all") {
                    // `all` is the single-token form `parse_prop_list`
                    // reduces the list to; the engine expands it to the
                    // whole registry (one token, many rows — not one row
                    // per token, so no interleave).  C's `all` set carries
                    // no quota props, and the quota tokens that would
                    // accompany it were dropped by the list gate.
                    match pool.get_properties(&name, &props) {
                        Ok(rows) => rows,
                        Err(_) => {
                            // The existence check above already ran; a
                            // failure here is a resolution error — report
                            // it as C does (one `cannot open` line) and
                            // keep the remaining rows.
                            missing.push(name.clone());
                            continue;
                        }
                    }
                } else {
                    let known: Vec<String> = props
                        .iter()
                        .filter(|p| quota::classify_quota_prop(p).is_none())
                        .cloned()
                        .collect();
                    let known_rows = if known.is_empty() {
                        Vec::new()
                    } else {
                        match pool.get_properties(&name, &known) {
                            Ok(rows) => rows,
                            Err(_) => {
                                // The existence check above already ran; a
                                // failure here is a resolution error —
                                // report it as C does (one `cannot open`
                                // line) and keep the remaining rows.
                                missing.push(name.clone());
                                continue;
                            }
                        }
                    };
                    let mut rows: Vec<PropertyRow> = Vec::new();
                    let mut known_it = known_rows.into_iter();
                    for p in &props {
                        if quota::classify_quota_prop(p).is_some() {
                            rows.push(quota::quota_row(&name, p));
                        } else if let Some(row) = known_it.next() {
                            rows.push(row);
                        }
                    }
                    rows
                }
            };
            // The `-s` filter is a row filter (C: applied to the resolved
            // rows); a dataset whose rows all drop out contributes nothing.
            let prop_rows: Vec<PropertyRow> = match &sources {
                Some(set) => prop_rows
                    .into_iter()
                    .filter(|r| set.contains(r.source.as_str()))
                    .collect(),
                None => prop_rows,
            };
            if prop_rows.is_empty() {
                continue;
            }
            let r#type = rows
                .iter()
                .find(|r| r.name == name)
                .map(|r| r.r#type.clone())
                .unwrap_or_else(|| "filesystem".to_string());
            let txg = pool.create_txg(&name).unwrap_or(0);
            let snap = name
                .split_once('@')
                .map(|(d, s)| (d.to_string(), s.to_string()));
            entries.push(Entry {
                name,
                r#type,
                pool: pool.name(),
                txg,
                snap,
                rows: prop_rows,
            });
        }
    }

    // C `zfs_compare`: a *global* order across all datasets — the base
    // name (before `@`), a non-snapshot before its snapshots, the
    // snapshots by creation txg, then the full name.
    entries.sort_by(|a, b| {
        let key = |e: &Entry| {
            let is_snap = e.snap.is_some();
            (
                e.name.split('@').next().unwrap_or(&e.name).to_string(),
                is_snap,
                if is_snap { e.txg } else { 0 },
                e.name.clone(),
            )
        };
        key(a).cmp(&key(b))
    });

    if !missing.is_empty() {
        // C `zfs get`: the found rows go to stdout first (table mode), the
        // `cannot open` errors to stderr, rc 1.  JSON mode prints no
        // document at all when any dataset is missing.
        if !opts.json && !entries.is_empty() {
            print!(
                "{}",
                render_table(&entry_cells(&entries), &columns, opts.header)
            );
        }
        for ds in &missing {
            let (_, msg) = cannot_open(ds);
            eprintln!("{msg}");
        }
        std::process::exit(1);
    }

    if opts.json {
        println!("{}", render_json(&entries, opts.json_int));
    } else {
        print!(
            "{}",
            render_table(&entry_cells(&entries), &columns, opts.header)
        );
    }
    Ok(())
}

/// One resolved dataset for output: its identity (JSON / ordering) plus
/// the property rows that survived the `-s` filter (C property order).
struct Entry {
    /// The full dataset name.
    name: String,
    /// `filesystem` / `volume` / `snapshot`.
    r#type: String,
    /// The owning pool name (JSON's `pool` field).
    pool: String,
    /// The creation txg (JSON's `createtxg`; snapshot ordering).
    txg: u64,
    /// The `(dataset, snapshot_name)` pair when this is a snapshot.
    snap: Option<(String, String)>,
    /// The resolved property rows.
    rows: Vec<PropertyRow>,
}

/// Split and validate the property list (C `zprop_get_list`, before the
/// dataset resolution): `all` selects the whole registry (the engine
/// expands it); an unknown property is the C `bad property list` error
/// (exit 2).  C accepts the quota-family prefixes (`userquota@` & co.) as
/// user properties here — the owner decodes (or fails to) at the fetch.
fn parse_prop_list(prop_list: &str) -> Vec<String> {
    let mut props: Vec<String> = Vec::new();
    for tok in prop_list.split(',') {
        let t = tok.trim();
        if t.is_empty() {
            continue;
        }
        if t == "all" {
            // `all` (mixed with others or alone) selects the registry.
            return vec!["all".to_string()];
        }
        if !prop_known(t) && !user_prop_valid(t) && quota::classify_quota_prop(t).is_none() {
            eprintln!("bad property list: invalid property '{t}'");
            std::process::exit(2);
        }
        if !props.iter().any(|p| p == t) {
            props.push(t.to_string());
        }
    }
    if props.is_empty() {
        eprintln!("bad property list");
        std::process::exit(2);
    }
    props
}

/// Flatten the entries to display rows (dataset × property, in output
/// order).
fn entry_cells(entries: &[Entry]) -> Vec<GetCell> {
    entries
        .iter()
        .flat_map(|e| {
            e.rows.iter().map(|r| GetCell {
                name: e.name.clone(),
                property: r.prop.clone(),
                value: r.value.clone(),
                source: source_display(r),
            })
        })
        .collect()
}

/// C's SOURCE column for a property row: the plain source token, except an
/// inherited value renders `inherited from <origin>` (C
/// `libzfs_util.c:1571`). The `-s` filter still matches the plain token on
/// [`PropertyRow::source`] (see the filter in [`run`]), not this display form.
fn source_display(r: &PropertyRow) -> String {
    if r.source == "inherited" {
        if let Some(origin) = &r.origin {
            return format!("inherited from {origin}");
        }
    }
    r.source.clone()
}

/// Render the `zfs get` table (C): the selected columns in order, each
/// non-last column left-justified to its width (max across the printed
/// rows — including the header row when shown), the last column unpadded;
/// the separator is two spaces with the header and a tab without it (C
/// `-H` parsable mode).  The header prints only when `header` is set and
/// at least one row exists.
fn render_table(cells: &[GetCell], columns: &[GetField], header: bool) -> String {
    if cells.is_empty() {
        return String::new();
    }
    let mut widths = vec![0usize; columns.len()];
    if header {
        for (i, c) in columns.iter().enumerate() {
            widths[i] = widths[i].max(field_title(*c).len());
        }
    }
    for cell in cells {
        for (i, c) in columns.iter().enumerate() {
            widths[i] = widths[i].max(cell_value(cell, *c).len());
        }
    }
    let sep = if header { "  " } else { "\t" };
    let line = |texts: &[&str]| {
        let mut s = String::new();
        for (i, t) in texts.iter().enumerate() {
            if i > 0 {
                s.push_str(sep);
            }
            if i + 1 == texts.len() {
                s.push_str(t);
            } else {
                s.push_str(&format!("{:<w$}", t, w = widths[i]));
            }
        }
        s.push('\n');
        s
    };
    let mut out = String::new();
    if header {
        out.push_str(&line(
            &columns.iter().map(|c| field_title(*c)).collect::<Vec<_>>(),
        ));
    }
    for cell in cells {
        out.push_str(&line(
            &columns
                .iter()
                .map(|c| cell_value(cell, *c))
                .collect::<Vec<_>>(),
        ));
    }
    out
}

/// A cell's text for a column.
fn cell_value(cell: &GetCell, field: GetField) -> &str {
    match field {
        GetField::Name => &cell.name,
        GetField::Property => &cell.property,
        GetField::Value => &cell.value,
        GetField::Source => &cell.source,
    }
}

/// The C `zfs get -j` document (hand-built: `serde_json`'s `Map` sorts
/// keys and `preserve_order` is not enabled, so the C key order is built
/// by hand; strings are quoted + escaped via `serde_json::to_string`).
fn render_json(entries: &[Entry], json_int: bool) -> String {
    let mut out = String::from(
        "{\"output_version\":{\"command\":\"zfs get\",\"vers_major\":0,\"vers_minor\":1},\"datasets\":{",
    );
    for (i, e) in entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&json_str(&e.name));
        out.push(':');
        out.push_str(&dataset_json(e, json_int));
    }
    out.push_str("}}");
    out
}

/// One `datasets` entry (C key order: `name`, `type`, `pool`,
/// `createtxg`, the snapshot's `dataset` / `snapshot_name`, then
/// `properties`).
fn dataset_json(e: &Entry, json_int: bool) -> String {
    let mut s = String::new();
    s.push('{');
    s.push_str("\"name\":");
    s.push_str(&json_str(&e.name));
    s.push_str(",\"type\":");
    s.push_str(&json_str(&e.r#type.to_ascii_uppercase()));
    s.push_str(",\"pool\":");
    s.push_str(&json_str(&e.pool));
    s.push_str(",\"createtxg\":");
    if json_int {
        s.push_str(&e.txg.to_string());
    } else {
        s.push_str(&json_str(&e.txg.to_string()));
    }
    if let Some((ds, snap)) = &e.snap {
        s.push_str(",\"dataset\":");
        s.push_str(&json_str(ds));
        s.push_str(",\"snapshot_name\":");
        s.push_str(&json_str(snap));
    }
    s.push_str(",\"properties\":{");
    for (i, r) in e.rows.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&json_str(&r.prop));
        s.push_str(":{\"value\":");
        s.push_str(&json_prop_value(&r.value, json_int));
        s.push_str(",\"source\":");
        s.push_str(&source_json(&r.source, &r.origin, &r.value));
        s.push('}');
    }
    s.push_str("}}");
    s
}

/// C: with `--json-int` an all-digit value is a JSON number; otherwise a
/// quoted, escaped string.
fn json_prop_value(value: &str, json_int: bool) -> String {
    if json_int && !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        value.to_string()
    } else {
        json_str(value)
    }
}

/// C's `zprop_source_t` → the JSON source object (the type name + the
/// source data): `INHERITED` carries the origin dataset, `RECEIVED` carries
/// the received value string, and the rest carry `-` (C
/// `zprop_nvlist_one_property`, `libzfs_util.c` L1425).
fn source_json(source: &str, origin: &Option<String>, value: &str) -> String {
    match source {
        "inherited" => format!(
            "{{\"type\":\"INHERITED\",\"data\":{}}}",
            json_str(origin.as_deref().unwrap_or("-"))
        ),
        "received" => format!("{{\"type\":\"RECEIVED\",\"data\":{}}}", json_str(value)),
        "default" => "{\"type\":\"DEFAULT\",\"data\":\"-\"}".to_string(),
        "local" => "{\"type\":\"LOCAL\",\"data\":\"-\"}".to_string(),
        "temporary" => "{\"type\":\"TEMPORARY\",\"data\":\"-\"}".to_string(),
        _ => "{\"type\":\"NONE\",\"data\":\"-\"}".to_string(),
    }
}

/// Quote + JSON-escape a string (`serde_json::to_string` yields the quoted
/// form; it cannot fail on a valid UTF-8 `&str`).
fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{s}\""))
}

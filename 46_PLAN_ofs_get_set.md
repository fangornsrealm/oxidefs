# `ofs get` — full-implementation plan (+ `get_set/` refactor)

> Implements the **K4 D06** property get/set gate (`50_PLAN_K4.md`) to the full
> `get_usage.txt` option set, and refactors the `get`/`set` CLI modules into a
> shared `get_set/` directory.
>
> **Authoritative target:** `commands/ofs/src/get_usage.txt` —
> ```
> get [-rHp] [-j [--json-int]] [-d max] [-o "all" | field[,...]]
>     [-t type[,...]] [-s source[,...]]
>     <"all" | property[,...]> [filesystem|volume|snapshot|bookmark] ...
> ```
> **Parity culture:** probe live OpenZFS 2.4.4 first (see `01_PARITY.md`); every
> new flag gets a self-skipping parity test *before* the implementation.
> **No kernel changes:** this is CLI + thin engine additions only.

---

## 0. Current state vs. target

`commands/ofs/src/get.rs` today (engine mode only) handles a *single dataset*, a
*single or `all` property*, `-H` (header), and `-o value` (value-only column). It
renders a fixed `NAME PROPERTY VALUE SOURCE` table.

| Option | C `zfs get` meaning | Current `ofs get` | Target |
|--------|--------------------|-------------------|--------|
| `<property>...` | which properties (rows); `all` = registry | ✅ one or `all` (space-separated) | `property[,...]` (comma-split) + multiple |
| `filesystem...` | one or more datasets | ❌ single `dataset: String` | `Vec<String>` (one or more) |
| `-H` | omit header | ✅ | ✅ keep |
| `-o field[,...]` | select output *columns* | ⚠️ only `-o value` | `name`/`property`/`value`/`source`/`all`, ordered |
| `-r` | include descendants | ❌ | ✅ recursive |
| `-d max` | cap depth (needs `-r`) | ❌ | ✅ `Option<u32>` |
| `-t type[,...]` | filter datasets by type | ❌ | ✅ `filesystem`/`volume`/`snapshot` |
| `-s source[,...]` | filter rows by property source | ❌ | ✅ `default`/`local`/`inherited`/`received`/`-` |
| `-j` | JSON output | ❌ | ✅ JSON object array |
| `--json-int` | keep ints as ints (needs `-j`) | ❌ | ✅ |
| `-p` | pool-name column | ❌ | ✅ (see §6 for exact C semantics) |

Engine-side facts already available (verified in `crates/oxidefs-server/src/engine.rs`
and `crates/oxidefs-zfs/src/dsl/`):

- `Pool::open(root, name, txg) -> OxideResult<Pool>`
- `Pool::get_properties(name, props: &[String]) -> OxideResult<Vec<PropertyRow>>`
- `struct PropertyRow { prop, value, source }`  (per dataset; no name field)
- `dataset_rows(&Pool) -> Vec<DatasetRow>` where `DatasetRow { name, r#type, ... }`
- `registered_pools(root) -> Vec<String>`
- `prop_known`, `prop_desc`, `prop_is_derived`, `KNOWN_PROPS`
- `DslPropKind { Derived, Int, Str }`, `DslPropValue { Int(u64), Str(String) }`
- `DslPropSource { Default, Local, Inherited, Temp, Received }`
- `DslPool::datasets() -> &BTreeMap<u64, DslDataset>`; `DslDataset { name, prop_type() }`
- `error_message(op, name, err)` (C wording)
- `oxidefs_core::{Error, Txg}`, `oxidefs_core::format::zfs_nicenum_bytes`
- `oxidefs_user::dataset::{parse_list_columns, render_dataset_list, default_list_columns, ListColumn}` (the `list` column renderer — the model to copy)

`set.rs` private `parse_int_prop` and `common.rs` `parse_volume_size` are
near-duplicates (both nicenum: `8K`/`10G`/`512`). The refactor unifies them.

**Only in-crate call-sites** of the two modules are in `commands/ofs/src/main.rs`:
`mod get;` (L62), `mod set;` (L71), and the two `dispatch` arms
(`set::run`, `get::run`). Tests drive the *binary* (`CARGO_BIN_EXE_ofs`), not the
module paths, so the refactor is test-transparent.

---

## 1. Data structures: recognize + react to every option

This is the heart of the request. Two layers:

1. **Recognition** — clap attributes (the CLI boundary) populate a canonical
   `GetOptions` struct: *one field per flag*, so a flag's appearance is a
   field's presence/value and there is exactly one place to inspect it.
2. **Reaction** — pure functions that *react* to which fields are set and their
   combinations, emitting C-parity wording + exit code for conflicts, and
   resolving `-o`/`-t`/`-s` into concrete column/filter lists.

### 1.1 Canonical option struct (shared home: `get_set/mod.rs`)

```rust
//! `ofs get` parsed options. Every flag in `get_usage.txt` is one field, so the
//! rest of the code reacts to a field, never to a raw CLI string.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GetOptions {
    /// `-r` — include descendant datasets recursively.
    pub recursive: bool,
    /// `-H` — elide the header row (default is *show*; clap uses `SetFalse`).
    pub header: bool,
    /// `-p` — show the pool name (see §6 for exact C semantics).
    pub pool_col: bool,
    /// `-j` — emit JSON.
    pub json: bool,
    /// `--json-int` — keep integers as JSON numbers (requires `-j`).
    pub json_int: bool,
    /// `-d max` — maximum depth below each named dataset (requires `-r`).
    pub depth: Option<u32>,
    /// `-o "all" | field[,...]` — output *columns*, in given order.
    pub output: Option<String>,
    /// `-t type[,...]` — dataset-type filter (`filesystem|volume|snapshot`).
    pub types: Option<String>,
    /// `-s source[,...]` — property-source filter (`default|local|inherited|received|-`).
    pub sources: Option<String>,
}
```

`props: Vec<String>` and `datasets: Vec<String>` stay as **positional** args
(separate from the flag struct) — they are the "what", not "how to present".
The `run()` entry becomes `get::run(props, datasets, opts: &GetOptions)`.

### 1.2 Recognition at the CLI boundary (clap surface)

Rewrite the `Command::Get` variant in `main.rs` (currently L332-347) to the full
spec. Key clap choices (each mirrors a `GetOptions` field):

```rust
/// Get dataset properties (engine mode, `OFS_ROOT`).
Get {
    /// Property to get, or `all`; comma- and space-separated, repeatable.
    #[arg(value_name = "PROPERTY", required = true)]
    props: Vec<String>,

    /// One or more datasets (or pool names), e.g. `tank/data`.
    #[arg(value_name = "DATASET", required = true)]
    datasets: Vec<String>,

    /// Include descendant datasets recursively.
    #[arg(short = 'r')]
    recursive: bool,

    /// Elide the header row (default is show).
    #[arg(short = 'H', action = ArgAction::SetFalse)]
    header: bool,

    /// Display the pool name.
    #[arg(short = 'p')]
    pool_col: bool,

    /// Emit JSON output.
    #[arg(short = 'j', long = "json")]
    json: bool,

    /// Keep integers as integers in JSON (requires `--json`).
    #[arg(long = "json-int")]
    json_int: bool,

    /// Maximum depth (requires `-r`).
    #[arg(short = 'd', value_name = "MAX")]
    depth: Option<u32>,

    /// Output columns: `all` or `name,property,value,source` (ordered).
    #[arg(short = 'o', long = "output", value_name = "FIELDS")]
    output: Option<String>,

    /// Dataset-type filter: `filesystem,volume,snapshot` (comma list).
    #[arg(short = 't', long = "type", value_name = "TYPES")]
    types: Option<String>,

    /// Property-source filter: `default,local,inherited,received` or `-` (comma list).
    #[arg(short = 's', long = "source", value_name = "SOURCES")]
    sources: Option<String>,
},
```

> **Do not** name a field `prop`/`props` with `#[arg(short)]` — keep the short
> flags distinct from the long `--output/--type/--source`. The existing global
> `--json` flag (`Cli.json`) is **reused** by `dispatch` (as every other command
> does) *or* by `Get.json`; pick one and be consistent — recommended: let `Get`
> own `--json` for `get` (JSON output is a `get`-specific shape), and keep the
> global `-j` available for the wire-parity commands. See §6.

### 1.3 Column model (reacts to `-o`)

```rust
/// One selectable `zfs get` output column (the `-o field` vocabulary).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GetField {
    Name,     // dataset name (or pool name under `-p`)
    Property, // the property name
    Value,    // the value
    Source,   // the source
}

/// Parse `-o "all" | field[,...]` into an ordered, de-duplicated column list.
/// Returns C `bad property list` wording (exit 2) on an unknown field.
pub fn resolve_columns(spec: Option<&str>) -> Result<Vec<GetField>> {
    const ALL: [GetField; 4] = [GetField::Name, GetField::Property, GetField::Value, GetField::Source];
    let spec = match spec {
        None => return Ok(ALL.to_vec()),      // default: all four columns
        Some(s) => s.trim(),
    };
    if spec == "all" {
        return Ok(ALL.to_vec());
    }
    let mut out: Vec<GetField> = Vec::new();
    for tok in spec.split(',') {
        let t = tok.trim();
        if t.is_empty() { continue; }
        let f = match t {
            "name" => GetField::Name,
            "property" => GetField::Property,
            "value" => GetField::Value,
            "source" => GetField::Source,
            _ => {
                eprintln!("bad property list: invalid property '{t}'");
                std::process::exit(2);
            }
        };
        if !out.contains(&f) { out.push(f); }
    }
    if out.is_empty() {
        eprintln!("bad property list: no columns selected");
        std::process::exit(2);
    }
    Ok(out)
}
```

### 1.4 Row model (decouples the CLI table from the engine `PropertyRow`)

The engine `PropertyRow` is per-dataset (no `name`). For multiple datasets /
`-r`, compose rows in the CLI:

```rust
/// One display row in the combined `zfs get` output (a dataset × a property).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetCell {
    pub name: String,     // dataset name, or pool name under `-p`
    pub property: String,
    pub value: String,
    pub source: String,
}
```

### 1.5 React to appearance: combination validation

A **pure** function (no I/O, no `Pool`) that fires when flag combinations appear
that C `zfs get` rejects, in C's precedence order. This is the "react to their
appearance" core — it is the single place option interplay is decided, so it is
unit-testable without an engine.

```rust
use anyhow::{bail, Result};

/// React to the *combination* of present flags. Order mirrors C `zfs get`'s
/// argument validation (before any dataset is opened) so the exit codes match.
pub fn validate_options(o: &GetOptions) -> Result<()> {
    // `-d max` is only meaningful with `-r` (C: `-d is only valid with -r`).
    if o.depth.is_some() && !o.recursive {
        bail!("invalid combination: -d is only valid with -r");   // C wording TBD (§6)
    }
    // `--json-int` requires `--json` (C: --json-int is only valid with --json).
    if o.json_int && !o.json {
        bail!("invalid combination: --json-int is only valid with --json"); // TBD
    }
    Ok(())
}
```

> The exact C error strings for the two conflicts above are **not yet probed** —
> capture them with a live-`zfs` parity test (§2, P0/P7) and pin them here.

### 1.6 Shared data & routines that move into `get_set/mod.rs`

| Item | From | Why shared |
|------|------|-----------|
| `GetOptions`, `GetField`, `GetCell` | new | `get`-specific but live with `set` in one dir |
| `parse_size(raw) -> Result<u64>` | `set.rs::parse_int_prop` + `common.rs::parse_volume_size` | one nicenum parser for both |
| `require_engine_mode()` | duplicated in `get.rs`/`set.rs` | one "engine mode (set `OFS_ROOT`)" gate |
| `open_pool(root, ds) -> Result<Pool>` | inlined in both | one open path + one `DatasetNotFound`→`cannot open` mapping |
| `cannot_open(ds) -> (i32,String)` | `get.rs::get_error` + `set.rs::set_error` | shared `cannot open '…'` arm |
| `SetArgs { prop, raw, dataset }` | `set.rs` free params | explicit args for `set` |

`common.rs` keeps `CommandDescriptor`, `engine_mode()`, `validate_dataset_name`,
`dispatch_via_fuse` (used by other commands too) and **re-exports**
`validate_dataset_name` for `get_set`; `parse_volume_size` moves to `get_set`
(or is kept and re-used — see §3).

---

## 2. Implement the answers piece by piece

**Order matters:** refactor first (P0) so the feature work lands in
`get_set/`, then build each flag on top, each gated by a parity test. Each piece
below lists: *C reference*, *test first*, *engine need*, *CLI change*, *files*.

Test harness (reuse `commands/ofs/tests/properties.rs` shape): spawn the binary
with `OFS_ROOT=<tempdir>`, create a pool + `tank/data` (+ `tank/data/deep`,
`tank/data@snap`) via `Pool::create`/`create_dataset`, and diff
stdout/stderr/rc against the live `zfs get …` (self-skip when `zfs` or the
fixture is unavailable).

### P0 — Refactor into `get_set/` (see §3) + freeze the base
- Move `get.rs`/`set.rs` → `get_set/{mod,get,set}.rs`; wire `main.rs`.
- Re-run existing `tests/properties.rs` (set/get round-trip, error wording) —
  must stay green; they are the byte-parity contract for the base.
- Add the *option-validation* unit tests (pure): `-d` w/o `-r`, `--json-int`
  w/o `-j`, `-o` unknown field. No engine needed.

### P1 — `-o field[,...]` (columns)
- **C:** `zfs get -o name,property,value,source …` selects/preserves column
  order; `-o value` = value only (already the MVP behavior — keep byte-stable).
- **Test first:** diff `-o value`, `-o source,value`, `-o all` vs live `zfs get`.
- **CLI:** replace `render_get_table`'s fixed 4-column body with a
  `render_get_table(cells, cols: &[GetField], header: bool)` that emits only the
  selected columns, sized to the widest cell per column (last column unpadded —
  match `list`'s `render_dataset_list` convention).
- **Files:** `get_set/mod.rs` (GetField, resolve_columns, GetCell),
  `get_set/get.rs` (renderer).

### P2 — Multiple datasets
- **C:** `zfs get prop ds1 ds2 …` emits one block per dataset (in given order);
  a missing one is `cannot open '…'` on stderr, rc 1, *after* the good rows.
- **Test first:** `get compression tank/data tank/nodst` → good row + stderr, rc 1.
- **CLI:** loop `datasets`, call `Pool::get_properties` per dataset (open the
  pool once, then per-dataset), build `Vec<GetCell>` with per-row `name`, then
  one `render_get_table`. Track `missing` to exit 1 after printing found rows.
- **Files:** `get_set/get.rs`.

### P3 — `-r` recursive (+ `-d max`)
- **C:** `zfs get -r prop tank` includes `tank/data`, `tank/data/deep`, … and
  (by default) their snapshots; `-d N` caps the number of components below the
  named dataset; `-d` without `-r` is a usage error (already in §1.5).
- **Test first:** diff `-r`, `-r -d 1`, `-r -d 2` vs live `zfs get`.
- **Engine need:** a descendant walker. Either add
  `Pool::descendants(head, max_depth) -> Vec<String>` (walk
  `datasets()` filtering `name == head || name.starts_with(&format!("{head}/"))`
  and depth ≤ max), *or* filter `dataset_rows(&pool)` client-side (name prefix +
  component count). Prefer the engine helper (keeps the CLI thin).
- **CLI:** when `recursive`, for each named dataset expand to
  `[ds] ++ descendants(ds, depth)`; dedupe; order = C (name order). Apply `-t`
  (§P5) to the expansion.
- **Files:** `engine.rs` (optional helper), `get_set/get.rs`.

### P4 — (folded into P2/P3) ordering + dedupe
- Named datasets in the order given; recursive expansion in name order; dedupe
  across overlapping names (e.g. `-r tank data` where `data` is under `tank`).

### P5 — `-t type[,...]` filter
- **C:** `zfs get -r -t snapshot prop tank` limits rows to the given dataset
  types; an unknown type is a usage error.
- **Test first:** diff `-t snapshot`, `-t filesystem,volume` vs live.
- **CLI:** parse the comma list to a `HashSet` of allowed types
  (`filesystem`/`volume`/`snapshot`); drop datasets whose `prop_type()`
  (== `DatasetRow.r#type`) is not allowed. Apply *after* expansion, *before*
  property resolution (cheap).
- **Files:** `get_set/get.rs` (or a `parse_types()` in `get_set/mod.rs`).

### P6 — `-s source[,...]` filter
- **C:** `-s` restricts to rows whose property *source* is in the set (e.g.
  `-s default`, `-s local,inherited`); a derived property (`source = -`) is
  selected by `-s -`. Unknown source → usage error.
- **Test first:** diff `-s default`, `-s local`, `-s -` vs live `zfs get`.
- **CLI:** parse the comma list to a `HashSet<String>` of allowed sources
  (map the `DslPropSource` names: `default`/`local`/`inherited`/`temporary`/
  `received`, plus `-`); after building `GetCell`s, drop cells whose `source`
  is not in the set. (This is a *row* filter — apply last, after cells exist.)
- **Files:** `get_set/get.rs` (or `parse_sources()` in `get_set/mod.rs`).

### P7 — `-j` + `--json-int`
- **C:** `zfs get -j` emits a JSON array of per-dataset objects; `--json-int`
  keeps integer properties as JSON numbers (vs strings); without it numbers are
  stringified. (`--json-int` without `-j` → usage error, §1.5.)
- **Test first:** diff `-j` and `-j --json-int` vs live `zfs get`. Pin the exact
  key order and int-vs-string representation from the probe.
- **CLI:** when `opts.json`, emit `serde_json::json!([...])` where each element
  is `{ "name":…, "<prop>": <value> }` (value a number iff `--json-int` *and*
  the property is `DslPropKind::Int`; else the string). Pretty-print to match
  the existing `-j` commands (see `list.rs` json branch / `common.rs`
  `dispatch_via_fuse`).
- **Files:** `get_set/get.rs` (json renderer), `main.rs` (pass `--json`).

### P8 — `-p` (pool-name column)
- **C:** `zfs get -p` shows the pool name. Exact column semantics (replace the
  `name` cell vs. add a `pool` column) **must be probed** — see §6.
- **CLI (assumed):** under `-p`, the `Name` cell renders the dataset's pool
  (first path component) instead of the full name.
- **Files:** `get_set/get.rs` (name-cell logic), `get_set/mod.rs` (`GetOptions.pool_col`).

### P9 — Exit-code / error-wording matrix (consolidate)
Pin, per option, the C wording + rc (probe first, then assert in tests):

| Situation | stderr (leading line) | rc |
|-----------|-----------------------|----|
| unknown property | `bad property list: invalid property '<p>'` | 2 |
| unknown `-o` field | `bad property list: invalid property '<f>'` (TBD) | 2 |
| `-d` w/o `-r` | *probe* | *probe* |
| `--json-int` w/o `-j` | *probe* | *probe* |
| unknown `-t` type | *probe* | *probe* |
| unknown `-s` source | *probe* | *probe* |
| missing dataset | `cannot open '<ds>': dataset does not exist` | 1 |
| pool missing | *probe* (`error_message("get", …, PoolNotFound)`) | 1 |

Validate the property list **up front** (before opening the pool) so
`get bogus <missing>` is rc 2, not rc 1 — preserve the existing behavior.

---

## 3. Refactor: `get.rs` / `set.rs` → `get_set/` directory

Target layout:

```
commands/ofs/src/
├── main.rs                 # mod get_set;  get_set::get::run(...) / get_set::set::run(...)
└── get_set/
    ├── mod.rs              # shared: GetOptions, GetField, GetCell, SetArgs,
    │                       #   parse_size, require_engine_mode, open_pool,
    │                       #   cannot_open, parse_types, parse_sources
    ├── get.rs              # get::run(props, datasets, opts)  (from src/get.rs, extended)
    └── set.rs              # set::run(&SetArgs)               (from src/set.rs, moved)
```

`main.rs` `get_set/mod.rs` content (shared routines):

```rust
//! `ofs get` / `ofs set` — dataset property get/set (engine mode).
//!
//! Shared data + routines for the two property verbs live here; the per-verb
//! logic lives in [`get`] / [`set`].

pub mod get;
pub mod set;

use anyhow::{bail, Result};
use oxidefs_core::{Error, Txg};

use crate::common::validate_dataset_name;

// ── recognition ─────────────────────────────────────────────────────
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GetOptions { /* …as in §1.1… */ }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GetField { Name, Property, Value, Source }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GetCell { pub name: String, pub property: String, pub value: String, pub source: String }

/// Explicit args for `ofs set` (replaces free params).
#[derive(Debug, Clone)]
pub struct SetArgs { pub prop: String, pub raw: String, pub dataset: String }

// ── reaction ────────────────────────────────────────────────────────
pub fn validate_options(o: &GetOptions) -> Result<()> { /* §1.5 */ }
pub fn resolve_columns(spec: Option<&str>) -> Result<Vec<GetField>> { /* §1.3 */ }
pub fn parse_types(spec: &str) -> Result<Vec<String>>   { /* §P5 */ }
pub fn parse_sources(spec: &str) -> Result<Vec<String>> { /* §P6 */ }

// ── shared plumbing (was duplicated in get.rs / set.rs) ─────────────
pub fn require_engine_mode() {
    if !crate::common::engine_mode() {
        eprintln!("ofs: available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
}

/// Parse a nicenum size / integer (`8K`, `10G`, `512`); `bail!` on garbage.
pub fn parse_size(prop: &str, raw: &str) -> Result<u64> { /* unified from set.rs + common.rs */ }

pub fn open_pool(dataset: &str) -> Result<oxidefs_server::engine::Pool> {
    let root = oxidefs_server::engine::default_root();
    let pool_name = dataset.split('/').next().unwrap_or(dataset);
    oxidefs_server::engine::Pool::open(&root, pool_name, Txg::MINIMUM)
        .map_err(|e| {
            if matches!(e, Error::DatasetNotFound) {
                anyhow::anyhow!() // caller maps to `cannot open`
            } else { e.into() }
        })
}

pub fn cannot_open(dataset: &str) -> (i32, String) {
    (1, format!("cannot open '{dataset}': dataset does not exist"))
}
```

Migration steps (small, mechanical — do as one commit so the tree is always green):

1. `mkdir commands/ofs/src/get_set`; move `src/get.rs` → `get_set/get.rs`,
   `src/set.rs` → `get_set/set.rs`.
2. Create `get_set/mod.rs` with the shared items above and `pub mod get; pub mod set;`.
3. In `get.rs`: change `use crate::common::{engine_mode, validate_dataset_name}` →
   `use super::{require_engine_mode, open_pool, cannot_open}`; change `run`'s
   signature to `(props: &[String], datasets: &[String], opts: &GetOptions)`;
   move `render_get_table` body to be `GetCell`/`GetField`-driven; replace
   `engine_mode()` gate with `require_engine_mode()`.
4. In `set.rs`: replace private `parse_int_prop` with `super::parse_size`; build
   `SetArgs` from `main.rs`; use `super::open_pool` / `super::cannot_open`;
   keep the C gate *order* (open pool → parse value vs. kind → DSL set).
5. In `main.rs`: replace `mod get;` and `mod set;` with `mod get_set;`; update the
   two dispatch arms:
   ```rust
   Command::Set { prop_value, dataset } => {
       let (prop, raw) = prop_value.split_once('=').expect("validated in run");
       get_set::set::run(get_set::SetArgs { prop: prop.into(), raw: raw.into(), dataset: dataset.clone() })
   }
   Command::Get { props, datasets, recursive, header, pool_col, json, json_int, depth, output, types, sources } => {
       let opts = get_set::GetOptions { recursive, header, pool_col, json, json_int, depth, output: output.clone(), types: types.clone(), sources: sources.clone() };
       get_set::get::run(props, datasets, &opts)
   }
   ```
   (Move the `split_once('=')` "missing `KEY=VALUE`" check into `set::run` so the
   clap layer stays dumb — or keep it in `main.rs`; decide in P0.)
6. Delete the old `src/get.rs`, `src/set.rs`.
7. Run `cargo test -p ofs` — the binary-based tests (`tests/properties.rs`) must
   be unchanged and green.

**Risk / safety notes**
- Tests spawn the binary (`env!("CARGO_BIN_EXE_ofs")`), not the module paths →
  the refactor cannot break the existing test suite.
- The workspace (`Cargo.toml`) does not enumerate source files → no build-config
  edits needed.
- Only `main.rs` references the modules (verified) → no other call-sites update.
- Keep `common.rs::parse_volume_size` if other commands use it; otherwise move
  it into `get_set/mod.rs::parse_size` and re-export for `create.rs`/`fs.rs`.
  (Grep `parse_volume_size` call-sites before deleting — done in P0.)

---

## 4. Engine additions (thin; optional)

Only one candidate, and it is optional:

- `Pool::descendants(&self, head: &str, max_depth: Option<u32>) -> Vec<String>`
  — walk `self.pool.datasets()`, keep `name == head` or
  `name.starts_with(&format!("{head}/"))` with component-count ≤ max_depth,
  hidden datasets (`$`/`%`) skipped, name-ordered. Used by P3.

  *Alternative:* filter `dataset_rows(&pool)` client-side (name prefix + depth
  + `-t`). No engine change then. Prefer the engine helper only if P3/P5 logic
  otherwise leaks into the CLI.

No changes to `get_properties`, `PropertyRow`, `set_property`, the property
registry, or the DSL — the existing API already supports the per-dataset row
resolution the CLI composes.

---

## 5. Verification

- **Parity tests** (self-skipping, live `zfs get`): new
  `commands/ofs/tests/get_full.rs` — one test per flag (`-o`, `-r`, `-r -d N`,
  `-t`, `-s`, `-j`, `-j --json-int`, `-p`, multi-dataset, error matrix). Follow
  `01_PARITY.md`'s diff method: compare stdout/stderr/rc byte-for-byte.
- **Unit tests** (pure, in `get_set/mod.rs` `#[cfg(test)]`):
  `validate_options` (each conflict), `resolve_columns` (all/each field/unknown/
  order/dedupe), `parse_types`, `parse_sources`, `parse_size` (K/M/G + garbage).
- **Existing:** `tests/properties.rs` (set/get round-trip + error wording) green.
- **Command:** `cargo test -p ofs` and a manual
  `OFS_ROOT=… ./target/debug/ofs get -r -t filesystem -o name,property,value,source tank`
  byte-diffed against `zfs get …` on a live pool (per `01_PARITY.md`).

---

## 6. Open questions — probe live OpenZFS **before** implementing

These need a live-`zfs` probe (the project's established gate); do not guess:

1. **`-p` exact semantics** — pool-name column replacing `name`, or a distinct
   `pool` column? Pin from `zfs get -p` output.
2. **`-s` semantics** — row *filter* (this plan's assumption) vs. `zfs get`'s
   classic "sort by" meaning. The presence of `-t type` + `-o field` +
   `--json-int` suggests the *modern list-style* `-s` (source filter); confirm.
3. **Conflict wording + rc** for `-d` w/o `-r`, `--json-int` w/o `-j`, unknown
   `-t`/`-s`/`-o` token (fill the §P9 matrix from the probe).
4. **`-j` shape** — key order, whether `name` is a key, int vs. string per
   property, and whether the default (no `-j`) table is unchanged.
5. **Argument order** — this plan (and `get_usage.txt` + current code) use
   `get <property...> <dataset...>` (C order). Note: `50_PLAN_K4.md` D06 prose
   writes `get tank/data quota` (dataset first) — read that as shorthand; the
   authoritative order is `get_usage.txt`/C. Confirm with the probe.
6. **`bookmark` type** — `get_usage.txt` lists `bookmark` as an addressable
   dataset type; the engine currently models `filesystem|volume|snapshot`.
   Decide whether `-t bookmark` is accepted-now / rejected-later (scope cut) and
   document as a deviation if cut.
7. **`--json` ownership** — the global `Cli.json` vs. a `Get`-local `--json`.
   Pick one (recommended: `Get`-local for `get`; keep global for wire-parity
   commands) and reflect it in the clap surface (§1.2).

---

## 7. Sequenced checklist

**Status (2026-10-10): ALL DONE.** `cargo test -p ofs` green (unit +
`tests/properties.rs` + `tests/get_full.rs`, 14 end-to-end suites, the
C-pinned outputs probed in the previous session). `50_PLAN_K4.md` D06
updated to DONE with the `props`-surface correction and the documented
deviations (`-o all` four columns, `received` rejected, `-s none`,
literal integer values, JSON `inherited` `data: "-"`, `bookmark` accepted
/ selects nothing). Two thin-engine fixes landed with it: the DSL
`resolve_name` accepts a pool-root snapshot (`pool@tag`), and `get`'s
pool-open path strips the `@tag` when deriving the pool name (both were
hiding `pool@snap` from direct `get` access).

- [x] **P0** Refactor to `get_set/` (§3); freeze base; add `validate_options`
      unit tests; `cargo test -p ofs` green. *(1 step, low risk)*
- [x] **P0b** Probe live `zfs get` for §6 items 1–5; pin wording in the §P9
      matrix. *(unblocks P7/P8 and the error tests)*
- [x] **P1** `-o field[,...]` columns (§2.P1) + parity test.
- [x] **P2** Multiple datasets (§2.P2) + parity test (good+missing row).
- [x] **P3** `-r` + `-d max` (§2.P3) [+ `Pool::descendants` if chosen].
- [x] **P5** `-t type[,...]` filter + parity test.
- [x] **P6** `-s source[,...]` filter + parity test.
- [x] **P7** `-j` + `--json-int` + parity test (pin shape).
- [x] **P8** `-p` (per the probe) + parity test.
- [x] **P9** Consolidate/complete the §P9 exit-code matrix in `get_set/mod.rs`;
      final `cargo test -p ofs` + manual byte-diff vs `01_PARITY.md`.
- [x] Update `50_PLAN_K4.md` D06 status → DONE (or INVAL for the §6.6 scope cut)
      with a back-reference to this plan.

**Effort estimate:** P0 ~0.5 d; P1–P8 ~0.5–1 d each (parity-test-first);
P9 wrap-up ~0.5 d. Total ~2–4 working days including probing.

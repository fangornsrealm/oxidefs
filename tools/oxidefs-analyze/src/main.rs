//! `oxidefs-analyze` – static analysis of the OpenZFS C codebase.
//!
//! This tool walks the baselined OpenZFS C tree (by default `..`, the parent
//! of the OxideFS workspace) and emits three JSON documents that drive the
//! Phase-2 `oxidefs-safe` coverage work:
//!
//! - `data/struct-children.json` – for every C struct, the set of pointer
//!   members (child structures) and their types. This lets the safe-Rust
//!   layer know which fields must become `Option<Arc<Mutex<T>>>`.
//!
//! - `data/exported-symbols.json` – every `EXPORT_SYMBOL[_GPL](sym)` entry,
//!   the kernel-visible API surface the module must re-implement, plus the
//!   full runtime-tunable surface (see below) under `"tunables"`.
//!
//! - `data/module-params.json` – every runtime tunable: the raw
//!   `module_param[_call](name, …)` declarations *and* the
//!   `ZFS_MODULE_PARAM[_CALL](_VIRTUAL_PARAM_CALL)(…)` declarations that
//!   make up most of the `zfs_*` tunables. Where the C source declares an
//!   initializer, the tunable's default value is resolved into `"default"`.
//!
//! The extractor is deliberately lexical (comment stripping, line scanning,
//! and brace matching) rather than a full C parser. It is accurate enough
//! for the MVP (identifying *which* structs have children and *which*
//! symbols are exported) and is trivial to extend as the safe-Rust layer
//! matures.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{bail, Context, Result};
use clap::Parser;
use serde::Serialize;

// ─────────────────────────────────────────────────────────────────────
// CLI
// ─────────────────────────────────────────────────────────────────────

/// Analyze the OpenZFS C codebase and emit JSON coverage reports.
#[derive(Parser, Debug)]
#[command(name = "oxidefs-analyze", version, about)]
struct Cli {
    /// Root of the OpenZFS C tree to analyze.
    ///
    /// Defaults to `..` (the parent of the OxideFS workspace), which is
    /// where the baselined C tree lives when the tool is run from inside
    /// the workspace.
    #[arg(long, value_name = "PATH", default_value = "..")]
    tree: PathBuf,

    /// Directory to write the JSON reports into.
    ///
    /// Defaults to `data/` relative to the current working directory.
    #[arg(long, value_name = "DIR", default_value = "data")]
    out: PathBuf,

    /// Also scan `*.c` files for struct definitions. Some ZFS structs are
    /// only defined in `.c` files (e.g. `struct spa` in `spa_impl.h` is in
    /// a header, but other internal structs may live in sources). Off by
    /// default to keep the struct-children report focused on the public
    /// headers.
    #[arg(long)]
    include_sources: bool,
}

// ─────────────────────────────────────────────────────────────────────
// Report types
// ─────────────────────────────────────────────────────────────────────

/// A single pointer member of a C struct.
#[derive(Debug, Clone, Serialize)]
struct StructChild {
    /// The C type of the pointer (e.g. `nvlist_t`, `struct dsl_pool`).
    ctype: String,
    /// The member name (e.g. `spa_config`).
    member: String,
    /// `true` when the type is believed to be a struct/union/enum tag
    /// (as opposed to a scalar pointer like `char *` or `uint64_t *`).
    is_struct: bool,
    /// The 1-based line number of the member declaration.
    line: usize,
}

/// The child-structure (pointer-member) map for one C struct.
#[derive(Debug, Clone, Serialize)]
struct StructChildren {
    /// The struct tag name (e.g. `spa`).
    name: String,
    /// The typedef alias if one is present (e.g. `spa_t`), else null.
    #[serde(skip_serializing_if = "Option::is_none")]
    typedef: Option<String>,
    /// The file where the struct is defined.
    file: String,
    /// The 1-based line number of the `struct name {` declaration.
    line: usize,
    /// Pointer members of the struct (the "children").
    children: Vec<StructChild>,
}

/// The full struct-children report.
#[derive(Debug, Serialize)]
struct StructChildrenReport {
    /// The tree root that was analyzed.
    root: String,
    /// Number of structs analyzed.
    structs: usize,
    /// Total number of pointer members found across all structs.
    total_children: usize,
    /// Per-struct details, sorted by name.
    entries: Vec<StructChildren>,
}

/// A single `EXPORT_SYMBOL` entry.
#[derive(Debug, Clone, Serialize)]
struct ExportedSymbol {
    /// The symbol name.
    symbol: String,
    /// `true` if the symbol was exported with `EXPORT_SYMBOL_GPL`.
    gpl: bool,
    /// The source file.
    file: String,
    /// The 1-based line number.
    line: usize,
}

/// The full exported-symbols report.
#[derive(Debug, Serialize)]
struct ExportedSymbolsReport {
    /// The tree root that was analyzed.
    root: String,
    /// Number of symbols.
    count: usize,
    /// All exported symbols, sorted by name.
    symbols: Vec<ExportedSymbol>,
    /// Number of runtime tunables.
    tunable_count: usize,
    /// All runtime tunables (module parameters), sorted by name — the
    /// `module_param[_call]` and `ZFS_MODULE_PARAM[_CALL]` surface, with
    /// best-effort resolved default values. Same data as `module-params.json`.
    tunables: Vec<ModuleParam>,
}

/// A single runtime tunable (module parameter).
///
/// Covers both the raw `module_param[_call](…)` declarations (used for
/// `spl_*`, `icp_*`, and some `zfs_*` parameters) and the
/// `ZFS_MODULE_PARAM[_CALL](_VIRTUAL_PARAM_CALL)(…)` declarations that make
/// up most of the `zfs_*` tunables.
#[derive(Debug, Clone, Serialize)]
struct ModuleParam {
    /// The parameter name as exposed by the kernel module
    /// (`prefix + name` for `ZFS_MODULE_PARAM`).
    name: String,
    /// The C type declared for the parameter (e.g. `int`, `uint`, `UINT`,
    /// `U64`), or `custom` when a custom setter is used.
    param_type: String,
    /// `true` if declared with custom set/get functions.
    is_call: bool,
    /// The source file.
    file: String,
    /// The 1-based line number of the declaration.
    line: usize,
    /// The kernel module that would register this parameter
    /// (`zfs`, `spl`, `freebsd`, …), derived from the file location.
    module: String,
    /// The sysctl scope prefix (e.g. `zfs_metaslab`), for
    /// `ZFS_MODULE_PARAM` declarations.
    #[serde(skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    /// Permission: `ZMOD_RW`/`ZMOD_RD` or the octal mode (`0644`, …).
    #[serde(skip_serializing_if = "Option::is_none")]
    perm: Option<String>,
    /// Human-readable description, when one is available.
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    /// Custom setter function (`ZFS_MODULE_PARAM_CALL` / `module_param_call`).
    #[serde(skip_serializing_if = "Option::is_none")]
    setfunc: Option<String>,
    /// Custom getter function.
    #[serde(skip_serializing_if = "Option::is_none")]
    getfunc: Option<String>,
    /// The C variable backing the tunable (null for virtual parameters).
    #[serde(skip_serializing_if = "Option::is_none")]
    var: Option<String>,
    /// The default (initial) value, best-effort resolved from the C source.
    /// An empty string means "declared without an initializer" (C zero-init).
    #[serde(skip_serializing_if = "Option::is_none")]
    r#default: Option<String>,
}

/// The full module-params report.
#[derive(Debug, Serialize)]
struct ModuleParamsReport {
    /// The tree root that was analyzed.
    root: String,
    /// Number of parameters.
    count: usize,
    /// All parameters, sorted by name.
    params: Vec<ModuleParam>,
}

// ─────────────────────────────────────────────────────────────────────
// ZIO enum / ABI tables (T5: drift-proof enum-value pins)
// ─────────────────────────────────────────────────────────────────────

/// One member of a C `enum`.
#[derive(Debug, Clone, Serialize)]
struct EnumMember {
    /// The C enumerator name (e.g. `ZIO_CHECKSUM_FLETCHER_4`).
    name: String,
    /// Its integer value (explicit, or resolved by incrementing from the
    /// previous member).
    value: u64,
}

/// A parsed C `enum` block.
#[derive(Debug, Clone, Serialize)]
struct EnumTable {
    /// The enum tag (e.g. `zio_checksum`).
    name: String,
    /// The file where the enum is defined.
    file: String,
    /// The members, in declaration order (with resolved values).
    members: Vec<EnumMember>,
}

/// One row of the C `zio_checksum_table[]` (`module/zfs/zio_checksum.c`).
#[derive(Debug, Clone, Serialize)]
struct ChecksumTableEntry {
    /// The index into the table (= the `enum zio_checksum` value).
    value: u64,
    /// The `ci_name` string (last field of the initializer).
    name: String,
    /// The native-order checksum function, or null (`None`).
    #[serde(skip_serializing_if = "Option::is_none")]
    native: Option<String>,
    /// The byteswap-order checksum function, or null (`None`).
    #[serde(skip_serializing_if = "Option::is_none")]
    byteswap: Option<String>,
    /// The `ZCHECKSUM_FLAG_*` tokens set in `ci_flags` (empty for a `0` field).
    flags: Vec<String>,
}

/// One row of the C `zio_compress_table[]` (`module/zfs/zio_compress.c`).
#[derive(Debug, Clone, Serialize)]
struct CompressTableEntry {
    /// The index into the table (= the `enum zio_compress` value).
    value: u64,
    /// The `ci_name` string.
    name: String,
    /// The `ci_level` field — a decimal literal, or a `#define` token such as
    /// `ZIO_ZSTD_LEVEL_DEFAULT` (captured verbatim, not resolved).
    level: String,
    /// The `ci_compress` function, or null (`None`).
    #[serde(skip_serializing_if = "Option::is_none")]
    compress: Option<String>,
    /// The `ci_decompress` function, or null (`None`).
    #[serde(skip_serializing_if = "Option::is_none")]
    decompress: Option<String>,
}

/// The ZIO enum / ABI-table report: the three `zio_*` enums plus the two
/// dispatch tables, for the drift-proof ABI golden test.
#[derive(Debug, Serialize)]
struct ZioEnumTablesReport {
    /// The tree root that was analyzed.
    root: String,
    /// The `zio_checksum` / `zio_compress` / `zio_encrypt` enums.
    enums: Vec<EnumTable>,
    /// The `zio_checksum_table[]` rows (one per `enum zio_checksum` value).
    checksum_table: Vec<ChecksumTableEntry>,
    /// The `zio_compress_table[]` rows (one per `enum zio_compress` value).
    compress_table: Vec<CompressTableEntry>,
}

// ─────────────────────────────────────────────────────────────────────
// Scalar-type set
// ─────────────────────────────────────────────────────────────────────

/// Hard-coded set of scalar (non-struct) type names. A pointer member
/// whose declared type is in this set is *not* a child structure.
const BASE_SCALARS: &[&str] = &[
    // C / kernel basics
    "void",
    "char",
    "signed",
    "unsigned",
    "int",
    "short",
    "long",
    "float",
    "double",
    "bool",
    "_Bool",
    // C99 fixed-width
    "int8_t",
    "int16_t",
    "int32_t",
    "int64_t",
    "uint8_t",
    "uint16_t",
    "uint32_t",
    "uint64_t",
    "intptr_t",
    "uintptr_t",
    "int_least8_t",
    "int_least16_t",
    "int_least32_t",
    "int_least64_t",
    "uint_least8_t",
    "uint_least16_t",
    "uint_least32_t",
    "uint_least64_t",
    "int_fast8_t",
    "int_fast16_t",
    "int_fast32_t",
    "int_fast64_t",
    "uint_fast8_t",
    "uint_fast16_t",
    "uint_fast32_t",
    "uint_fast64_t",
    // POSIX / libtypes
    "size_t",
    "ssize_t",
    "ptrdiff_t",
    "off_t",
    "ino_t",
    "mode_t",
    "uid_t",
    "gid_t",
    "pid_t",
    "id_t",
    "dev_t",
    "blkcnt_t",
    "sector_t",
    "loff_t",
    "caddr_t",
    "rlim_t",
    "rlim64_t",
    "time_t",
    "clock_t",
    "useconds_t",
    "suseconds_t",
    "timer_t",
    "pthread_t",
    "pthread_key_t",
    "pthread_mutex_t",
    "pthread_cond_t",
    "pthread_rwlock_t",
    // SPL / ZFS scalar typedefs
    "boolean_t",
    "boolean64_t",
    "avl_node_t",
    "hash_t",
    "objset_t",
    "dnv_t",
    "uint_t",
    "int_t",
    "kmutex_t",
    "kcondvar_t",
    "rwlock_t",
    "kthread_t",
    "list_t",
    "kstat_t",
    "zbookmark_phys_t",
    "zbookmark_err_phys_t",
    "zbookmark_t",
    // Common kernel pointer-ish types we do NOT treat as children.
    "u8",
    "u16",
    "u32",
    "u64",
    "unsigned long",
    "unsigned int",
    "unsigned short",
    "signed long",
    "signed int",
    "signed short",
    "long long",
    "unsigned long long",
];

fn scalar_set() -> HashSet<String> {
    BASE_SCALARS.iter().map(|s| s.to_string()).collect()
}

// ─────────────────────────────────────────────────────────────────────
// File walking
// ─────────────────────────────────────────────────────────────────────

/// Recursively collect `*.h` (and optionally `*.c`) files under `root`,
/// skipping the Rust workspace, VCS directories, and `target/`.
fn collect_files(root: &Path, include_sources: bool) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir)
            .with_context(|| format!("cannot read directory '{}'", dir.display()))?;
        for entry in entries {
            let entry =
                entry.with_context(|| format!("cannot read entry in '{}'", dir.display()))?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                let skip = name.starts_with('.')
                    || name == "target"
                    || name == "oxidefs"
                    || name == "TEST"
                    || name == "tests";
                // Skip nested checkouts of other ZFS trees — either a full
                // git checkout (carries its own `.git`) or a bare source
                // copy (recognized by the OpenZFS repo layout of a
                // top-level `cmd/` + `module/` pair) — so their duplicate
                // sources are not scanned.
                let nested_repo = path.join(".git").exists()
                    || (path.join("module").is_dir() && path.join("cmd").is_dir());
                if !skip && !nested_repo {
                    stack.push(path);
                }
            } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                let keep = if ext == "h" {
                    true
                } else if ext == "c" {
                    include_sources
                } else {
                    false
                };
                if keep {
                    out.push(path);
                }
            }
        }
    }
    out.sort();
    Ok(out)
}

fn rel_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

// ─────────────────────────────────────────────────────────────────────
// Comment stripping
// ─────────────────────────────────────────────────────────────────────

/// Remove `/* … */` block comments (which may span lines) from a whole
/// file, preserving newlines so that line numbers of the remaining text
/// match the original.
fn strip_block_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut in_block = false;
    while i < bytes.len() {
        if in_block {
            if bytes[i] == b'\n' {
                out.push('\n');
            }
            if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                in_block = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'*' {
                in_block = true;
                i += 2;
                continue;
            }
            if bytes[i + 1] == b'/' {
                // Line comment: skip to (not including) the newline.
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// Strip trailing `// …` line comments from a single line.
fn strip_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_string = false;
    let mut in_char = false;
    let mut i = 0;
    while i + 1 < bytes.len() {
        match bytes[i] {
            b'"' if !in_char => in_string = !in_string,
            b'\'' if !in_string => in_char = !in_char,
            b'/' if !in_string && !in_char && bytes[i + 1] == b'/' => {
                return &line[..i];
            }
            _ => {}
        }
        i += 1;
    }
    line
}

// ─────────────────────────────────────────────────────────────────────
// Struct-child extraction
// ─────────────────────────────────────────────────────────────────────

/// Extract struct definitions (with their pointer members) from a single
/// C source file.
fn extract_structs(src: &str, file: &str) -> Vec<StructChildren> {
    let cleaned = strip_block_comments(src);
    let lines: Vec<&str> = cleaned.split('\n').collect();

    let scalars = scalar_set();

    // First pass: collect `typedef struct <name> <alias>;` so we can
    // attach the alias to the matching struct body.
    let mut typedefs: Vec<(String, String)> = Vec::new();
    for line in &lines {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("typedef struct ") {
            let rest = rest.trim();
            // Expected form: `struct_name alias;`
            let mut parts = rest.split_whitespace();
            if let (Some(struct_name), Some(alias)) = (parts.next(), parts.next()) {
                if struct_name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && alias
                        .trim_end_matches(';')
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    typedefs.push((
                        struct_name.to_string(),
                        alias.trim_end_matches(';').to_string(),
                    ));
                }
            }
        }
    }
    let lookup_alias = |name: &str| -> Option<String> {
        typedefs
            .iter()
            .find(|(s, _)| s == name)
            .map(|(_, a)| a.clone())
    };

    // Second pass: find `struct <name> {` declarations and extract their
    // pointer members.
    let mut structs = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if let Some(rest) = line.trim().strip_prefix("struct ") {
            let rest = rest.trim_start();
            if let Some(open) = rest.find('{') {
                let name = rest[..open].trim();
                if name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !name.is_empty() {
                    // Scan forward to the matching `};`.
                    let mut depth = 0usize;
                    let mut j = i;
                    let mut body_end = i;
                    let mut found_close = false;
                    while j < lines.len() {
                        let l = lines[j];
                        let opens = l.bytes().filter(|b| *b == b'{').count() as usize;
                        let closes = l.bytes().filter(|b| *b == b'}').count() as usize;
                        depth += opens;
                        depth = depth.saturating_sub(closes);
                        body_end = j;
                        if depth == 0 && (opens > 0 || closes > 0) {
                            found_close = true;
                            break;
                        }
                        j += 1;
                    }
                    if found_close {
                        let mut children = Vec::new();
                        for k in i..=body_end.min(lines.len() - 1) {
                            let member_line = lines[k];
                            let cleaned_member = strip_line_comment(member_line).trim();
                            if cleaned_member.is_empty()
                                || cleaned_member.starts_with('#')
                                || cleaned_member.starts_with('}')
                            {
                                continue;
                            }
                            if let Some(child) = parse_pointer_member(cleaned_member, &scalars) {
                                children.push(StructChild {
                                    ctype: child.0,
                                    member: child.1,
                                    is_struct: child.2,
                                    line: k + 1,
                                });
                            }
                        }
                        structs.push(StructChildren {
                            name: name.to_string(),
                            typedef: lookup_alias(name),
                            file: file.to_string(),
                            line: i + 1,
                            children,
                        });
                        i = body_end + 1;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    structs
}

/// Try to parse a single struct-member line as a pointer declaration.
///
/// Returns `(ctype, member, is_struct)` on success. `is_struct` is `true`
/// when the declared type is not in the scalar set (i.e. it is believed
/// to be a struct/union/enum tag).
fn parse_pointer_member(line: &str, scalars: &HashSet<String>) -> Option<(String, String, bool)> {
    if !line.contains('*') || !line.ends_with(';') {
        return None;
    }
    let body = line[..line.len() - 1].trim();
    if body.is_empty() {
        return None;
    }
    let mut star_idx = None;
    for (idx, ch) in body.char_indices() {
        if ch == '*' {
            star_idx = Some(idx);
            break;
        }
    }
    let star_idx = star_idx?;
    let after_star = body[star_idx + 1..].trim_start();
    let member: String = after_star
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if member.is_empty() {
        return None;
    }
    let before_star = body[..star_idx].trim_end();
    let ctype = before_star.split_whitespace().collect::<Vec<_>>().join(" ");
    if ctype.is_empty() {
        return None;
    }
    // Determine whether this looks like a struct pointer.
    let is_struct = !scalars.contains(&ctype);
    Some((ctype, member, is_struct))
}

// ─────────────────────────────────────────────────────────────────────
// Exported-symbol extraction
// ─────────────────────────────────────────────────────────────────────

/// Extract `EXPORT_SYMBOL[_GPL](sym)` entries from a file.
fn extract_exports(src: &str, file: &str) -> Vec<ExportedSymbol> {
    let cleaned = strip_block_comments(src);
    let lines: Vec<&str> = cleaned.split('\n').collect();
    let mut out = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let line = strip_line_comment(line).trim();
        let (gpl, after) = if let Some(a) = line.strip_prefix("EXPORT_SYMBOL_GPL(") {
            (true, a)
        } else if let Some(a) = line.strip_prefix("EXPORT_SYMBOL(") {
            (false, a)
        } else {
            continue;
        };
        let after = after.trim();
        let symbol: String = after
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if symbol.is_empty() {
            continue;
        }
        out.push(ExportedSymbol {
            symbol,
            gpl,
            file: file.to_string(),
            line: idx + 1,
        });
    }
    out
}

// ─────────────────────────────────────────────────────────────────────
// Module-param extraction
// ─────────────────────────────────────────────────────────────────────

/// Extract `module_param(_call)(name, …)` entries from a file.
///
/// Uses a multi-line-capable scan (matching-paren + top-level argument
/// split) so declarations that wrap across lines parse correctly, e.g.
///
/// ```c
/// module_param_call(icp_gcm_avx_chunk_size, icp_gcm_avx_set_chunk_size,
///     param_get_uint, &gcm_avx_chunk_size, 0644);
/// ```
///
/// Supported forms:
///   `module_param(name, type, perm)`
///   `module_param_call(name, set, get, perm)`            (NULL addr)
///   `module_param_call(name, set, get, &var | NULL, perm)`
fn extract_module_params(src: &str, file: &str) -> Vec<ModuleParam> {
    let cleaned = strip_block_comments(src);
    let mut out = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = cleaned[from..].find("module_param") {
        let start = from + rel;
        // Guard against a longer identifier (`foo_module_param`).
        if start > 0 && is_ident_char(cleaned.as_bytes()[start - 1]) {
            from = start + "module_param".len();
            continue;
        }
        let after = start + "module_param".len();
        let is_call = cleaned[after..].starts_with("_call(");
        let paren = if is_call {
            after + "_call".len()
        } else {
            after
        };
        if paren >= cleaned.len() || cleaned.as_bytes()[paren] != b'(' {
            // Not a `module_param(` / `module_param_call(` declaration.
            from = start + "module_param".len();
            continue;
        }
        let args = match closing_paren(&cleaned, paren) {
            Some(close) => split_top_level_args(&cleaned[paren + 1..close]),
            None => {
                from = start + "module_param".len();
                continue;
            }
        };
        let line = cleaned[..start].matches('\n').count() + 1;
        if let Some(mut p) = parse_module_param(&args, is_call, file, line) {
            p.description = find_module_parm_desc(&cleaned, &p.name);
            out.push(p);
        }
        from = paren + 1;
    }
    out
}

/// Parse one raw `module_param[_call]` argument list into a `ModuleParam`
/// (the description is filled in by the caller from `MODULE_PARM_DESC`).
fn parse_module_param(
    args: &[String],
    is_call: bool,
    file: &str,
    line: usize,
) -> Option<ModuleParam> {
    let name: String = args
        .first()?
        .trim()
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        return None;
    }

    if !is_call {
        // `module_param(name, type, perm)` — the backing variable is `name`.
        if args.len() != 3 {
            return None;
        }
        return Some(ModuleParam {
            name: name.clone(),
            param_type: args[1].trim().to_string(),
            is_call: false,
            file: file.to_string(),
            line,
            module: module_for_path(file).to_string(),
            scope: None,
            perm: Some(clean_mode(args[2].trim())),
            description: None,
            setfunc: None,
            getfunc: None,
            var: Some(name),
            r#default: None,
        });
    }

    // `module_param_call(name, set, get, [addr,] perm)` — custom setter, no
    // C type.
    let (addr, perm) = match args.len() {
        4 => (None, args[3].trim().to_string()),
        5 => (Some(args[3].trim()), args[4].trim().to_string()),
        _ => return None,
    };
    // `&var` → that variable; `NULL` (or the 4-arg form) → fall back to the
    // parameter name so a same-named backing variable's default still
    // resolves (e.g. `icp_aes_impl`).
    let var = match addr {
        Some(a) if a.starts_with('&') => {
            let v: String = a[1..]
                .trim()
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if v.is_empty() {
                Some(name.clone())
            } else {
                Some(v)
            }
        }
        _ => Some(name.clone()),
    };
    Some(ModuleParam {
        name,
        param_type: "custom".to_string(),
        is_call: true,
        file: file.to_string(),
        line,
        module: module_for_path(file).to_string(),
        scope: None,
        perm: Some(clean_mode(&perm)),
        description: None,
        setfunc: Some(args[1].trim().to_string()),
        getfunc: Some(args[2].trim().to_string()),
        var,
        r#default: None,
    })
}

/// Trim a permission token down to its digits (e.g. `0644` from `0644)`).
fn clean_mode(tok: &str) -> String {
    tok.chars().take_while(|c| c.is_ascii_digit()).collect()
}

// ─────────────────────────────────────────────────────────────────────
// ZFS_MODULE_PARAM extraction
// ─────────────────────────────────────────────────────────────────────

/// The kernel module a source file belongs to, derived from its path.
///
/// `module/os/linux/spl/*` compiles into the `spl` module; the rest of
/// `module/` (Linux and the generic parts) into `zfs`; platform-specific
/// trees get their own tag.
fn module_for_path(file: &str) -> &'static str {
    if file.starts_with("module/os/linux/spl/") {
        "spl"
    } else if file.starts_with("module/os/linux/") {
        "zfs"
    } else if file.starts_with("module/os/freebsd/") {
        "freebsd"
    } else if file.starts_with("module/os/illumos/") || file.starts_with("module/os/solaris/") {
        "illumos"
    } else if file.starts_with("module/") {
        "zfs"
    } else {
        "other"
    }
}

/// True if the byte can appear in a C identifier.
fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Strip one layer of surrounding double quotes from a C string literal
/// and unescape `\"` / `\\` sequences.
fn unquote(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        let inner = &t[1..t.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(n) = chars.next() {
                    out.push(n);
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        t.to_string()
    }
}

/// Join a run of adjacent C string literals — `"a " "b"` becomes `a b` —
/// the form ZFS uses for long descriptions. Returns `None` when the text
/// is not composed solely of string literals.
fn join_string_literals(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let bytes = t.as_bytes();
    let mut out = String::new();
    let mut i = 0usize;
    let mut any = false;
    while i < bytes.len() {
        // Skip inter-literal whitespace, including a C line-continuation
        // (a backslash immediately before a newline) that ZFS uses to wrap
        // long descriptions across lines.
        while i < bytes.len() {
            let b = bytes[i];
            if b == b' ' || b == b'\t' || b == b'\n' || b == b'\r' {
                i += 1;
            } else if b == b'\\'
                && i + 1 < bytes.len()
                && (bytes[i + 1] == b'\n' || bytes[i + 1] == b'\r')
            {
                i += 2;
            } else {
                break;
            }
        }
        if i >= bytes.len() || bytes[i] != b'"' {
            return if any { Some(out) } else { None };
        }
        let mut j = i + 1;
        let mut closed = false;
        while j < bytes.len() {
            if bytes[j] == b'\\' {
                j += 2;
                continue;
            }
            if bytes[j] == b'"' {
                closed = true;
                break;
            }
            j += 1;
        }
        if !closed {
            return None;
        }
        out.push_str(&unquote(&t[i..j + 1]));
        any = true;
        i = j + 1;
    }
    Some(out)
}

/// Split a macro argument list on top-level (depth-0) commas, honoring C
/// string literals and nested brackets.
fn split_top_level_args(s: &str) -> Vec<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut depth: i32 = 0;
    let mut in_str = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            match b {
                b'\\' => i += 1, // skip the escaped character
                b'"' => in_str = false,
                _ => {}
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b',' if depth == 0 => {
                out.push(s[start..i].trim().to_string());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    out
}

/// Given the index of an opening `(`, return the index of the matching
/// `)`, honoring string literals and nested brackets.
fn closing_paren(src: &str, open_idx: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let mut depth: i32 = 0;
    let mut in_str = false;
    let mut i = open_idx;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

// ─────────────────────────────────────────────────────────────────────
// ZIO enum / ABI-table extraction (T5)
// ─────────────────────────────────────────────────────────────────────

/// Find the index of the opening `{` of `enum <name> {`, ensuring the
/// `enum` keyword is a whole word (not part of a longer identifier).
fn find_enum_open(src: &str, enum_name: &str) -> Option<usize> {
    let needle = format!("enum {} {{", enum_name);
    let mut start = 0usize;
    while let Some(rel) = src[start..].find(&needle) {
        let idx = start + rel;
        if idx == 0 || !is_ident_char(src.as_bytes()[idx - 1]) {
            // `idx + needle.len() - 1` is the index of the `{`.
            return Some(idx + needle.len() - 1);
        }
        start = idx + 1;
    }
    None
}

/// Parse the body of a C `enum` (between the outer braces) into members,
/// resolving implicit values by incrementing from the previous member.
fn parse_enum_members(body: &str) -> Vec<EnumMember> {
    let body = strip_block_comments(body);
    let mut members = Vec::new();
    let mut next_value: u64 = 0;
    for piece in split_top_level_args(&body) {
        let piece = piece.trim();
        if piece.is_empty() {
            continue;
        }
        let (name, explicit) = match piece.split_once('=') {
            Some((n, v)) => (n.trim(), Some(v.trim())),
            None => (piece, None),
        };
        let bytes = name.as_bytes();
        if bytes.is_empty() || !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
            // Not an enumerator (a stray token) — skip.
            continue;
        }
        let value = match explicit {
            Some(v) => v.parse::<u64>().unwrap_or(next_value),
            None => next_value,
        };
        next_value = value + 1;
        members.push(EnumMember {
            name: name.to_string(),
            value,
        });
    }
    members
}

/// Extract `enum <name>` from `src` as a list of members with resolved
/// values, or `None` when the enum is not present.
fn extract_enum(src: &str, enum_name: &str) -> Option<Vec<EnumMember>> {
    let open = find_enum_open(src, enum_name)?;
    let close = closing_paren(src, open)?;
    let members = parse_enum_members(&src[open + 1..close]);
    (!members.is_empty()).then_some(members)
}

/// Every `ZCHECKSUM_FLAG_*` token in `s`, in order.
fn flag_tokens(s: &str) -> Vec<String> {
    const NEEDLE: &str = "ZCHECKSUM_FLAG_";
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    while let Some(rel) = s[start..].find(NEEDLE) {
        let idx = start + rel;
        let mut j = idx + NEEDLE.len();
        while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
            j += 1;
        }
        out.push(s[idx..j].to_string());
        start = j;
    }
    out
}

/// The top-level comma-separated fields of a table-entry initializer, with
/// the outer braces stripped.
fn entry_fields(entry: &str) -> Vec<String> {
    let t = entry.trim();
    let inner = if t.starts_with('{') && t.ends_with('}') {
        &t[1..t.len() - 1]
    } else {
        t
    };
    split_top_level_args(inner)
}

/// Find the index of the opening `{` of the `table_name[… ] = { … }` array
/// initializer, ensuring `table_name` is a whole word.
fn find_table_open(src: &str, table_name: &str) -> Option<usize> {
    let needle = format!("{}[", table_name);
    let mut start = 0usize;
    let table_start = loop {
        match src[start..].find(&needle) {
            Some(rel) => {
                let idx = start + rel;
                if idx == 0 || !is_ident_char(src.as_bytes()[idx - 1]) {
                    break idx;
                }
                start = idx + 1;
            }
            None => return None,
        }
    };
    let after = table_start + needle.len();
    let eq_rel = src[after..].find('=')?;
    let bytes = src.as_bytes();
    // Start *just after* the `=`, then skip whitespace to the opening `{`.
    let mut i = after + eq_rel + 1;
    while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'{' {
        Some(i)
    } else {
        None
    }
}

/// Extract the `zio_checksum_table[]` rows from `src`, or `None` when the
/// table is not present.
fn extract_checksum_table(src: &str) -> Option<Vec<ChecksumTableEntry>> {
    let open = find_table_open(src, "zio_checksum_table")?;
    let close = closing_paren(src, open)?;
    let mut entries = Vec::new();
    for entry in split_top_level_args(&src[open + 1..close]) {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let fields = entry_fields(entry);
        if fields.len() < 2 {
            continue;
        }
        // `ci_name` is the last field (a string literal); `ci_flags` is the
        // field immediately before it.
        let name = unquote(&fields[fields.len() - 1]);
        let flags = flag_tokens(&fields[fields.len() - 2]);
        // `ci_native` / `ci_byteswap` are the first field: a `{a, b}` group.
        // Strip the group braces first so the inner comma splits.
        let first = fields[0].trim();
        let group = if first.starts_with('{') && first.ends_with('}') {
            first[1..first.len() - 1].to_string()
        } else {
            first.to_string()
        };
        let gb = split_top_level_args(&group);
        let native = gb
            .first()
            .map(|s| s.trim())
            .filter(|s| *s != "NULL")
            .map(|s| s.to_string());
        let byteswap = gb
            .get(1)
            .map(|s| s.trim())
            .filter(|s| *s != "NULL")
            .map(|s| s.to_string());
        entries.push(ChecksumTableEntry {
            value: entries.len() as u64,
            name,
            native,
            byteswap,
            flags,
        });
    }
    (!entries.is_empty()).then_some(entries)
}

/// Extract the `zio_compress_table[]` rows from `src`, or `None` when the
/// table is not present.
fn extract_compress_table(src: &str) -> Option<Vec<CompressTableEntry>> {
    let open = find_table_open(src, "zio_compress_table")?;
    let close = closing_paren(src, open)?;
    let mut entries = Vec::new();
    for entry in split_top_level_args(&src[open + 1..close]) {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let fields = entry_fields(entry);
        if fields.len() < 4 {
            continue;
        }
        // `ci_name`, `ci_level`, `ci_compress`, `ci_decompress` are the first
        // four fields (the `ci_tmpl` field, if any, is ignored here).
        let name = unquote(&fields[0]);
        let level = fields[1].trim().to_string();
        let compress = if fields[2].trim() == "NULL" {
            None
        } else {
            Some(fields[2].trim().to_string())
        };
        let decompress = if fields[3].trim() == "NULL" {
            None
        } else {
            Some(fields[3].trim().to_string())
        };
        entries.push(CompressTableEntry {
            value: entries.len() as u64,
            name,
            level,
            compress,
            decompress,
        });
    }
    (!entries.is_empty()).then_some(entries)
}

/// Decide whether a `ZFS_MODULE_PARAM*(` occurrence is a real declaration
/// site (as opposed to the `#define` of the macro itself or part of a
/// longer identifier).
fn is_decl_site(before: &str) -> bool {
    // An identifier character immediately adjacent to the macro name
    // (no whitespace between) means a longer identifier, e.g.
    // `MY_ZFS_MODULE_PARAM(`.
    if let Some(b) = before.as_bytes().last() {
        if is_ident_char(*b) {
            return false;
        }
    }
    // A preceding `#define` word means this is the macro's definition.
    let last_word = before
        .trim_end()
        .rsplit(char::is_whitespace)
        .next()
        .unwrap_or("");
    last_word != "define" && last_word != "#define"
}

/// Parse one `ZFS_MODULE_PARAM*` call's argument list.
///
/// `ZFS_MODULE_PARAM(scope, prefix, name, type, perm, desc)` has 6 args;
/// `ZFS_MODULE_PARAM_CALL` / `ZFS_MODULE_VIRTUAL_PARAM_CALL` replace
/// `type` with `setfunc, getfunc` (7 args). The Linux parameter name —
/// and, for non-virtual parameters, the backing C variable — is
/// `prefix ## name` (see `mod_compat.h`).
fn parse_zfs_module_param(
    args: &[String],
    is_call: bool,
    is_virtual: bool,
    file: &str,
    line: usize,
) -> Option<ModuleParam> {
    let (perm_arg, desc_arg) = if is_call {
        if args.len() != 7 {
            return None;
        }
        (&args[5], &args[6])
    } else {
        if args.len() != 6 {
            return None;
        }
        (&args[4], &args[5])
    };
    let name = format!("{}{}", args[1].trim(), args[2].trim());
    let (param_type, setfunc, getfunc) = if is_call {
        (
            "custom".to_string(),
            Some(args[3].trim().to_string()),
            Some(args[4].trim().to_string()),
        )
    } else {
        (args[3].trim().to_string(), None, None)
    };
    let var = if is_virtual { None } else { Some(name.clone()) };
    Some(ModuleParam {
        name,
        param_type,
        is_call,
        file: file.to_string(),
        line,
        module: module_for_path(file).to_string(),
        scope: Some(args[0].trim().to_string()),
        perm: Some(perm_arg.trim().to_string()),
        description: join_string_literals(desc_arg).or_else(|| {
            let t = desc_arg.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }),
        setfunc,
        getfunc,
        var,
        r#default: None,
    })
}

/// Extract every `ZFS_MODULE_PARAM[_CALL]` / `ZFS_MODULE_VIRTUAL_PARAM_CALL`
/// declaration from a single source file.
fn extract_zfs_module_params(src: &str, file: &str) -> Vec<ModuleParam> {
    let cleaned = strip_block_comments(src);
    const MACROS: &[(&str, bool, bool)] = &[
        ("ZFS_MODULE_PARAM(", false, false),
        ("ZFS_MODULE_PARAM_CALL(", true, false),
        ("ZFS_MODULE_VIRTUAL_PARAM_CALL(", true, true),
    ];
    let mut out = Vec::new();
    for (macro_name, is_call, is_virtual) in MACROS {
        let mut from = 0usize;
        while let Some(rel) = cleaned[from..].find(macro_name) {
            let open_idx = from + rel;
            if is_decl_site(&cleaned[..open_idx]) {
                let paren = open_idx + macro_name.len() - 1;
                if let Some(close) = closing_paren(&cleaned, paren) {
                    let inner = &cleaned[open_idx + macro_name.len()..close];
                    let line = cleaned[..open_idx].matches('\n').count() + 1;
                    let args = split_top_level_args(inner);
                    if let Some(p) =
                        parse_zfs_module_param(&args, *is_call, *is_virtual, file, line)
                    {
                        out.push(p);
                    }
                    from = close + 1;
                    continue;
                }
            }
            from = open_idx + 1;
        }
    }
    out
}

/// Find a `MODULE_PARM_DESC(name, "...")` description for a raw
/// `module_param` declaration.
fn find_module_parm_desc(cleaned: &str, name: &str) -> Option<String> {
    // The comma immediately after the name disambiguates from longer
    // parameter names; do not require a specific following space so that
    // descriptions wrapped onto the next line are still found.
    let needle = format!("MODULE_PARM_DESC({},", name);
    let mut from = 0usize;
    while let Some(rel) = cleaned[from..].find(&needle) {
        let start = from + rel + needle.len();
        let rest = cleaned[start..].trim_start();
        if let Some(q) = rest.find('"') {
            let s = &rest[q..];
            let bytes = s.as_bytes();
            let mut k = 1usize;
            while k < bytes.len() {
                if bytes[k] == b'\\' {
                    k += 2;
                    continue;
                }
                if bytes[k] == b'"' {
                    return Some(unquote(&s[..k + 1]));
                }
                k += 1;
            }
        }
        from = start;
    }
    None
}

// ─────────────────────────────────────────────────────────────────────
// Default (initial) value resolution
// ─────────────────────────────────────────────────────────────────────

/// Scalar type words that may legally precede a tunable's definition.
const TYPE_WORDS: &[&str] = &[
    "void",
    "char",
    "signed",
    "unsigned",
    "short",
    "long",
    "int",
    "float",
    "double",
    "bool",
    "boolean",
    "uchar",
    "uint",
    "int_t",
    "uint_t",
    "int8_t",
    "uint8_t",
    "int16_t",
    "uint16_t",
    "int32_t",
    "uint32_t",
    "int64_t",
    "uint64_t",
    "size_t",
    "ssize_t",
    "off_t",
    "intptr_t",
    "uintptr_t",
    "caddr_t",
];

/// True when the identifier at `pos` is the name in a definition whose
/// type is one of `TYPE_WORDS` (optionally preceded by storage-class
/// specifiers) — as opposed to a use, a call, an `extern` declaration,
/// or an array.
fn is_definition_site(cleaned: &str, pos: usize) -> bool {
    let bytes = cleaned.as_bytes();
    let mut words: Vec<&str> = Vec::new();
    let mut i = pos;
    while i > 0 && words.len() < 3 {
        while i > 0
            && (bytes[i - 1] == b' '
                || bytes[i - 1] == b'\t'
                || bytes[i - 1] == b'\n'
                || bytes[i - 1] == b'\r')
        {
            i -= 1;
        }
        if i == 0 {
            break;
        }
        let mut j = i;
        while j > 0 && is_ident_char(bytes[j - 1]) {
            j -= 1;
        }
        if j == i {
            break; // preceded by a non-identifier (e.g. `(` or `&`)
        }
        words.push(&cleaned[j..i]);
        i = j;
    }
    if words.iter().any(|w| *w == "extern") {
        return false; // extern declaration, not a definition
    }
    words.iter().any(|w| TYPE_WORDS.contains(w))
}

/// Collapse runs of whitespace to single spaces. C initializers are
/// whitespace-insensitive, so this keeps multi-line initializers tidy in
/// the JSON without changing their value.
fn normalize_ws(s: &str) -> String {
    s.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
}

/// Given the start of a definition-site variable name, capture its
/// initializer: `= <expr>` (returned verbatim) or a bare `;` (C
/// zero-initialization, returned as an empty string).
fn definition_initializer(cleaned: &str, pos: usize, var_len: usize) -> Option<String> {
    let bytes = cleaned.as_bytes();
    let mut i = pos + var_len;
    while i < bytes.len()
        && (bytes[i] == b' ' || bytes[i] == b'\t' || bytes[i] == b'\n' || bytes[i] == b'\r')
    {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    match bytes[i] {
        b';' => Some(String::new()),
        b'=' if i + 1 < bytes.len() && bytes[i + 1] != b'=' => {
            let end = scan_to_statement_end(bytes, i + 1)?;
            Some(normalize_ws(cleaned[i + 1..end].trim()))
        }
        _ => None,
    }
}

/// Scan to the first `;` at bracket depth 0 (string-literal aware).
fn scan_to_statement_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut depth: i32 = 0;
    let mut in_str = false;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b';' if depth == 0 => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// Find the definition of `var` in one (comment-stripped) file and return
/// its initializer (empty string for C zero-initialization), or `None`.
fn find_default_in(cleaned: &str, var: &str) -> Option<String> {
    let bytes = cleaned.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = cleaned[from..].find(var) {
        let pos = from + rel;
        let end = pos + var.len();
        let before_ok = pos == 0 || !is_ident_char(bytes[pos - 1]);
        let after_ok = end >= bytes.len() || !is_ident_char(bytes[end]);
        if before_ok && after_ok && is_definition_site(cleaned, pos) {
            if let Some(init) = definition_initializer(cleaned, pos, var.len()) {
                return Some(init);
            }
        }
        from = pos + 1;
    }
    None
}

/// Resolve the default values of a set of tunable variables across all
/// sources. For each variable, the file where the parameter is *declared*
/// (the preferred file) is searched first, then the remaining sources in
/// file order (preserving the cross-file behavior for parameters whose
/// backing variable is defined elsewhere, e.g. a platform-split
/// declaration).
fn resolve_defaults(
    vars: &HashSet<String>,
    preferred: &HashMap<String, String>,
    cleaned: &[(String, String)],
) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    let mut sorted: Vec<&String> = vars.iter().collect();
    sorted.sort();
    for var in sorted {
        let mut init = None;
        if let Some(pref) = preferred.get(var) {
            for (f, src) in cleaned {
                if f == pref {
                    init = find_default_in(src, var);
                    break;
                }
            }
        }
        if init.is_none() {
            for (_, src) in cleaned {
                if let Some(d) = find_default_in(src, var) {
                    init = Some(d);
                    break;
                }
            }
        }
        if let Some(d) = init {
            out.insert(var.clone(), d);
        }
    }
    out
}

/// Number of populated optional fields — used to keep the richer of two
/// entries that share a kernel parameter name.
fn param_info_score(p: &ModuleParam) -> usize {
    let mut n = 0usize;
    if p.scope.is_some() {
        n += 1;
    }
    if p.perm.is_some() {
        n += 1;
    }
    if p.description.is_some() {
        n += 1;
    }
    if p.setfunc.is_some() {
        n += 1;
    }
    if p.getfunc.is_some() {
        n += 1;
    }
    if p.var.is_some() {
        n += 1;
    }
    n
}

// ─────────────────────────────────────────────────────────────────────
// Orchestration
// ─────────────────────────────────────────────────────────────────────

/// Run the full analysis and write the three JSON reports.
fn analyze(cli: &Cli) -> Result<()> {
    if !cli.tree.is_dir() {
        bail!("C tree root '{}' is not a directory", cli.tree.display());
    }

    let files = collect_files(&cli.tree, cli.include_sources)?;
    let headers: Vec<&PathBuf> = files
        .iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("h"))
        .collect();
    // `EXPORT_SYMBOL` / `module_param` live in `.c` sources. Scan those
    // unconditionally — `--include-sources` only gates *struct* extraction
    // from sources, not the API/tunable surface.
    let all_files = collect_files(&cli.tree, true)?;
    let sources: Vec<&PathBuf> = all_files
        .iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("c"))
        .collect();

    // ── struct children ────────────────────────────────────────────────
    let mut struct_entries = Vec::new();
    for path in &headers {
        let rel = rel_path(&cli.tree, path);
        let src =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        struct_entries.extend(extract_structs(&src, &rel));
    }
    struct_entries.sort_by(|a, b| a.name.cmp(&b.name));
    let total_children = struct_entries.iter().map(|s| s.children.len()).sum();
    let struct_report = StructChildrenReport {
        root: cli.tree.display().to_string(),
        structs: struct_entries.len(),
        total_children,
        entries: struct_entries,
    };

    // Read every source once; exports, tunables, and default-value
    // resolution all operate on the same text.
    let mut srcs: Vec<(String, String)> = Vec::new();
    for path in &sources {
        let rel = rel_path(&cli.tree, path);
        if let Ok(src) = fs::read_to_string(path) {
            srcs.push((rel, src));
        }
    }

    // ── tunables (module parameters) ───────────────────────────────────
    let mut params = Vec::new();
    for (rel, src) in &srcs {
        params.extend(extract_module_params(src, rel));
        params.extend(extract_zfs_module_params(src, rel));
    }
    // Dedupe by kernel parameter name, keeping the richer entry (the one
    // with more of the optional fields populated).
    let mut best: HashMap<String, ModuleParam> = HashMap::new();
    for p in params {
        match best.get(&p.name) {
            Some(existing) if param_info_score(existing) >= param_info_score(&p) => {}
            _ => {
                best.insert(p.name.clone(), p);
            }
        }
    }
    let mut tunables: Vec<ModuleParam> = best.into_values().collect();
    tunables.sort_by(|a, b| a.name.cmp(&b.name));

    // Resolve default (initial) values from the C definitions. Each
    // parameter's own declaration file is searched first (so a
    // platform-split declaration like `zfs_flags` picks up its own
    // platform's initializer rather than the first one in file order),
    // then the remaining sources in file order.
    let vars: HashSet<String> = tunables.iter().filter_map(|p| p.var.clone()).collect();
    let mut preferred: HashMap<String, String> = HashMap::new();
    for p in &tunables {
        if let Some(v) = p.var.clone() {
            preferred.entry(v).or_insert_with(|| p.file.clone());
        }
    }
    let cleaned: Vec<(String, String)> = srcs
        .iter()
        .map(|(rel, s)| (rel.clone(), strip_block_comments(s)))
        .collect();
    let defaults = resolve_defaults(&vars, &preferred, &cleaned);
    for p in tunables.iter_mut() {
        if p.r#default.is_none() {
            let key = p.var.clone().unwrap_or_else(|| p.name.clone());
            if let Some(d) = defaults.get(&key) {
                p.r#default = Some(d.clone());
            }
        }
    }

    // ── exported symbols ───────────────────────────────────────────────
    let mut exports = Vec::new();
    for (rel, src) in &srcs {
        exports.extend(extract_exports(src, rel));
    }
    exports.sort_by(|a, b| a.symbol.cmp(&b.symbol));
    let export_report = ExportedSymbolsReport {
        root: cli.tree.display().to_string(),
        count: exports.len(),
        symbols: exports,
        tunable_count: tunables.len(),
        tunables: tunables.clone(),
    };

    let param_report = ModuleParamsReport {
        root: cli.tree.display().to_string(),
        count: tunables.len(),
        params: tunables.clone(),
    };

    // ── ZIO enums / ABI tables (T5) ─────────────────────────────────
    // The three `zio_*` enums live in headers; the two dispatch tables
    // live in `.c` sources. Search each surface and assemble the drift-proof
    // ABI report (`data/zio-enum-tables.json`).
    const WANTED_ENUMS: [&str; 3] = ["zio_checksum", "zio_compress", "zio_encrypt"];
    let mut enum_tables: Vec<EnumTable> = Vec::new();
    for path in &headers {
        let rel = rel_path(&cli.tree, path);
        if let Ok(src) = fs::read_to_string(path) {
            for name in &WANTED_ENUMS {
                if enum_tables.iter().any(|e| e.name == *name) {
                    continue;
                }
                if let Some(members) = extract_enum(&src, name) {
                    enum_tables.push(EnumTable {
                        name: name.to_string(),
                        file: rel.clone(),
                        members,
                    });
                }
            }
        }
    }
    // Stable order: checksum, compress, encrypt.
    enum_tables.sort_by(|a, b| {
        let ia = WANTED_ENUMS
            .iter()
            .position(|n| n == &a.name)
            .unwrap_or(usize::MAX);
        let ib = WANTED_ENUMS
            .iter()
            .position(|n| n == &b.name)
            .unwrap_or(usize::MAX);
        ia.cmp(&ib)
    });

    let mut checksum_table = Vec::new();
    let mut compress_table = Vec::new();
    for (_rel, src) in &srcs {
        if checksum_table.is_empty() {
            if let Some(t) = extract_checksum_table(src) {
                checksum_table = t;
            }
        }
        if compress_table.is_empty() {
            if let Some(t) = extract_compress_table(src) {
                compress_table = t;
            }
        }
    }

    let enum_report = ZioEnumTablesReport {
        root: cli.tree.display().to_string(),
        enums: enum_tables.clone(),
        checksum_table: checksum_table.clone(),
        compress_table: compress_table.clone(),
    };

    // ── write outputs ──────────────────────────────────────────────────
    fs::create_dir_all(&cli.out)
        .with_context(|| format!("creating output dir {}", cli.out.display()))?;
    let struct_path = cli.out.join("struct-children.json");
    let export_path = cli.out.join("exported-symbols.json");
    let param_path = cli.out.join("module-params.json");
    let enum_path = cli.out.join("zio-enum-tables.json");

    let struct_json = serde_json::to_string_pretty(&struct_report)?;
    let export_json = serde_json::to_string_pretty(&export_report)?;
    let param_json = serde_json::to_string_pretty(&param_report)?;
    let enum_json = serde_json::to_string_pretty(&enum_report)?;

    fs::write(&struct_path, struct_json)
        .with_context(|| format!("writing {}", struct_path.display()))?;
    fs::write(&export_path, export_json)
        .with_context(|| format!("writing {}", export_path.display()))?;
    fs::write(&param_path, param_json)
        .with_context(|| format!("writing {}", param_path.display()))?;
    fs::write(&enum_path, enum_json).with_context(|| format!("writing {}", enum_path.display()))?;

    println!(
        "wrote {} ({} structs, {} children)",
        struct_path.display(),
        struct_report.structs,
        struct_report.total_children
    );
    println!(
        "wrote {} ({} symbols, {} tunables)",
        export_path.display(),
        export_report.count,
        export_report.tunable_count
    );
    println!(
        "wrote {} ({} tunables)",
        param_path.display(),
        param_report.count
    );
    println!(
        "wrote {} ({} enums, {} checksum rows, {} compress rows)",
        enum_path.display(),
        enum_report.enums.len(),
        enum_report.checksum_table.len(),
        enum_report.compress_table.len()
    );
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match analyze(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("oxidefs-analyze: {e:#}");
            ExitCode::FAILURE
        }
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_pointer_member_basic() {
        let scalars = scalar_set();
        let (ctype, member, is_struct) =
            parse_pointer_member("nvlist_t *spa_config;", &scalars).unwrap();
        assert_eq!(ctype, "nvlist_t");
        assert_eq!(member, "spa_config");
        assert!(is_struct);
    }

    #[test]
    fn parse_pointer_member_struct_prefix() {
        let scalars = scalar_set();
        let (ctype, member, is_struct) =
            parse_pointer_member("struct dsl_pool *dp;", &scalars).unwrap();
        assert_eq!(ctype, "struct dsl_pool");
        assert_eq!(member, "dp");
        assert!(is_struct);
    }

    #[test]
    fn parse_pointer_member_non_pointer() {
        let scalars = scalar_set();
        assert!(parse_pointer_member("uint64_t spa_config_txg;", &scalars).is_none());
    }

    #[test]
    fn parse_pointer_member_scalar_pointer() {
        let scalars = scalar_set();
        let (ctype, member, is_struct) = parse_pointer_member("char *name;", &scalars).unwrap();
        assert_eq!(ctype, "char");
        assert_eq!(member, "name");
        assert!(!is_struct);
    }

    #[test]
    fn extract_exports_basic() {
        let src = "EXPORT_SYMBOL(spa_open);\nEXPORT_SYMBOL_GPL(spa_close);\n";
        let out = extract_exports(src, "test.c");
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].symbol, "spa_open");
        assert!(!out[0].gpl);
        assert_eq!(out[1].symbol, "spa_close");
        assert!(out[1].gpl);
    }

    #[test]
    fn extract_module_params_basic() {
        let src = "module_param(zfs_debug, int, 0644);\nmodule_param_call(zfs_feature, zfs_set, zfs_get, 0644);\n";
        let out = extract_module_params(src, "test.c");
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].name, "zfs_debug");
        assert_eq!(out[0].param_type, "int");
        assert!(!out[0].is_call);
        assert_eq!(out[0].perm.as_deref(), Some("0644"));
        assert_eq!(out[0].var.as_deref(), Some("zfs_debug"));
        assert_eq!(out[1].name, "zfs_feature");
        assert!(out[1].is_call);
        assert_eq!(out[1].param_type, "custom");
        assert_eq!(out[1].perm.as_deref(), Some("0644"));
        assert_eq!(out[1].setfunc.as_deref(), Some("zfs_set"));
        assert_eq!(out[1].getfunc.as_deref(), Some("zfs_get"));
        // A `NULL`-address `module_param_call` keeps the parameter name as the
        // backing-variable guess so a same-named default can still resolve.
        assert_eq!(out[1].var.as_deref(), Some("zfs_feature"));
    }

    #[test]
    fn extract_module_params_multiline_call_with_var() {
        // A declaration that wraps across lines, with a `&var` address — the
        // parser must capture set/get functions, perm, and the backing var.
        let src = "module_param_call(icp_gcm_avx_chunk_size, icp_gcm_avx_set_chunk_size,\n\
                   param_get_uint, &gcm_avx_chunk_size, 0644);\n\
                   MODULE_PARM_DESC(icp_gcm_avx_chunk_size,\n\t\"How many bytes\");\n";
        let out = extract_module_params(src, "module/icp/algs/modes/gcm.c");
        assert_eq!(out.len(), 1);
        let p = &out[0];
        assert_eq!(p.name, "icp_gcm_avx_chunk_size");
        assert!(p.is_call);
        assert_eq!(p.param_type, "custom");
        assert_eq!(p.setfunc.as_deref(), Some("icp_gcm_avx_set_chunk_size"));
        assert_eq!(p.getfunc.as_deref(), Some("param_get_uint"));
        assert_eq!(p.perm.as_deref(), Some("0644"));
        assert_eq!(p.var.as_deref(), Some("gcm_avx_chunk_size"));
        assert_eq!(p.description.as_deref(), Some("How many bytes"));
    }

    #[test]
    fn join_string_literals_allows_line_continuation() {
        // ZFS wraps long descriptions with a backslash at end-of-line before
        // the literal; the leading continuation must be skipped.
        assert_eq!(
            join_string_literals("\\\n\"Select SHA256 implementation.\"").as_deref(),
            Some("Select SHA256 implementation.")
        );
        // A plain concatenated run still works.
        assert_eq!(join_string_literals("\"a \" \"b\"").as_deref(), Some("a b"));
        // A bare identifier is not a string literal.
        assert_eq!(join_string_literals("FOO_BAR"), None);
    }

    #[test]
    fn extract_structs_basic() {
        let src = "typedef struct spa spa_t;\n\nstruct spa {\n\tchar *spa_name;\n\tuint64_t spa_txg;\n\tnvlist_t *spa_config;\n\tstruct vdev *vdev_children;\n};\n";
        let out = extract_structs(src, "spa.h");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "spa");
        assert_eq!(out[0].typedef.as_deref(), Some("spa_t"));
        let children: Vec<_> = out[0].children.iter().map(|c| c.member.clone()).collect();
        assert!(children.contains(&"spa_name".to_string()));
        assert!(children.contains(&"spa_config".to_string()));
        assert!(children.contains(&"vdev_children".to_string()));
        // Non-pointer members are not children.
        assert!(!children.contains(&"spa_txg".to_string()));
    }

    #[test]
    fn strip_block_comments_preserves_newlines() {
        let src = "struct a {\n/* c1\nc2 */\n\tint x;\n};\n";
        let out = strip_block_comments(src);
        assert!(!out.contains("c1"));
        assert!(!out.contains("c2"));
        assert!(out.contains("int x;"));
        assert_eq!(out.lines().count(), src.lines().count());
    }

    #[test]
    fn strip_line_comment_basic() {
        assert_eq!(strip_line_comment("int x; // tail"), "int x; ");
        assert_eq!(strip_line_comment("int x;"), "int x;");
    }

    #[test]
    fn extract_zfs_module_params_basic() {
        let src = r#"
uint_t zfs_vdev_default_ms_count = 1;
ZFS_MODULE_PARAM(zfs_vdev, zfs_vdev_, default_ms_count, UINT, ZMOD_RW,
	"Target number of metaslabs per top-level vdev");

uint_t zfs_arc_min = 8 * 1024 * 1024;
ZFS_MODULE_PARAM_CALL(zfs_arc, zfs_arc_, min, param_set_arc_min,
	param_get_uint, ZMOD_RW,
	"Minimum size of the arc cache in bytes. "
	"A value of 0 disables the arc cache.");
"#;
        let out = extract_zfs_module_params(src, "module/zfs/vdev.c");
        assert_eq!(out.len(), 2);

        let p = &out[0];
        assert_eq!(p.name, "zfs_vdev_default_ms_count");
        assert_eq!(p.param_type, "UINT");
        assert!(!p.is_call);
        assert_eq!(p.scope.as_deref(), Some("zfs_vdev"));
        assert_eq!(p.perm.as_deref(), Some("ZMOD_RW"));
        assert_eq!(
            p.description.as_deref(),
            Some("Target number of metaslabs per top-level vdev")
        );
        assert_eq!(p.var.as_deref(), Some("zfs_vdev_default_ms_count"));
        assert!(p.r#default.is_none());
        assert_eq!(p.module, "zfs");

        let p = &out[1];
        assert_eq!(p.name, "zfs_arc_min");
        assert_eq!(p.param_type, "custom");
        assert!(p.is_call);
        assert_eq!(p.setfunc.as_deref(), Some("param_set_arc_min"));
        assert_eq!(p.getfunc.as_deref(), Some("param_get_uint"));
        assert_eq!(
            p.description.as_deref(),
            Some(
                "Minimum size of the arc cache in bytes. \
                 A value of 0 disables the arc cache."
            )
        );
        assert_eq!(p.var.as_deref(), Some("zfs_arc_min"));
    }

    #[test]
    fn extract_zfs_module_params_virtual() {
        let src = "ZFS_MODULE_VIRTUAL_PARAM_CALL(zfs_zio, zio_, taskq_read,\n\
                   \tpriority_setfunc, priority_getfunc, ZMOD_RW,\n\
                   \t\"virtual parameter\");\n";
        let out = extract_zfs_module_params(src, "module/zfs/spa.c");
        assert_eq!(out.len(), 1);
        let p = &out[0];
        assert_eq!(p.name, "zio_taskq_read");
        assert!(p.var.is_none());
        assert_eq!(p.setfunc.as_deref(), Some("priority_setfunc"));
        assert_eq!(p.getfunc.as_deref(), Some("priority_getfunc"));
        assert_eq!(p.perm.as_deref(), Some("ZMOD_RW"));
    }

    #[test]
    fn extract_zfs_module_params_skips_define() {
        let src = concat!(
            "#define ZFS_MODULE_PARAM(a, b, c, d, e, f) module_param(c, d, e)\n",
            "int zfs_foo = 1;\n",
            "ZFS_MODULE_PARAM(zfs_foo, zfs_, foo, INT, ZMOD_RW, \"desc\");\n",
        );
        let out = extract_zfs_module_params(src, "module/zfs/foo.c");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "zfs_foo");
        assert_eq!(out[0].description.as_deref(), Some("desc"));
    }
    #[test]
    fn extract_zfs_module_params_after_ifdef() {
        // A declaration right after `#ifdef _KERNEL` must not be rejected
        // by the `is_decl_site` adjacency check.
        let src = concat!(
            "#ifdef _KERNEL\n",
            "ZFS_MODULE_VIRTUAL_PARAM_CALL(zfs_zio, zio_, taskq_read,\n",
            "\tpa, pb, ZMOD_RW, \"desc\");\n",
            "#endif\n",
        );
        let out = extract_zfs_module_params(src, "module/zfs/spa.c");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "zio_taskq_read");
    }

    #[test]
    fn split_top_level_args_with_punctuated_desc() {
        let args = split_top_level_args(
            "zfs_metaslab, zfs_metaslab_, rebalance_delay, INT, ZMOD_RW, \
             \"delay between each metaslab rebalance, in (ms)\"",
        );
        assert_eq!(args.len(), 6);
        assert_eq!(args[0], "zfs_metaslab");
        assert_eq!(
            join_string_literals(&args[5]).as_deref(),
            Some("delay between each metaslab rebalance, in (ms)")
        );
    }

    #[test]
    fn resolve_defaults_finds_initializers() {
        let cleaned = vec![
            (
                "f_a.c".to_string(),
                "int unused;\nstatic int zfs_a = 3;\n".to_string(),
            ),
            ("f_b.c".to_string(), "uint_t zfs_b;\n".to_string()),
            ("f_c.c".to_string(), "int zfs_c = 1 + 2;\n".to_string()),
        ];
        let vars: HashSet<String> = ["zfs_a", "zfs_b", "zfs_c", "zfs_missing"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let preferred = HashMap::new();
        let d = resolve_defaults(&vars, &preferred, &cleaned);
        assert_eq!(d.get("zfs_a").map(String::as_str), Some("3"));
        assert_eq!(d.get("zfs_b").map(String::as_str), Some(""));
        assert_eq!(d.get("zfs_c").map(String::as_str), Some("1 + 2"));
        assert!(!d.contains_key("zfs_missing"));
    }

    #[test]
    fn resolve_defaults_prefers_the_declarations_file() {
        // A shadow definition in another file must not win over the variable's
        // initializer in the file where the parameter is declared.
        let cleaned = vec![
            (
                "shadow.c".to_string(),
                "int zfs_flags = VTOZ(vp)->z_pflags;\n".to_string(),
            ),
            (
                "spa.c".to_string(),
                "int zfs_flags = ~(A | B | C);\n".to_string(),
            ),
        ];
        let vars: HashSet<String> = ["zfs_flags".to_string()].into_iter().collect();
        let mut preferred = HashMap::new();
        preferred.insert("zfs_flags".to_string(), "spa.c".to_string());
        let d = resolve_defaults(&vars, &preferred, &cleaned);
        assert_eq!(d.get("zfs_flags").map(String::as_str), Some("~(A | B | C)"));

        // Without a preferred file, the first definition in file order wins.
        let d2 = resolve_defaults(&vars, &HashMap::new(), &cleaned);
        assert_eq!(
            d2.get("zfs_flags").map(String::as_str),
            Some("VTOZ(vp)->z_pflags")
        );
    }

    #[test]
    fn find_default_in_rejects_non_definitions() {
        let uses = "if (zfs_var) { return; }\n\
                   foo(zfs_var);\n\
                   bar(&zfs_var);\n\
                   extern uint_t zfs_var;\n";
        assert_eq!(find_default_in(uses, "zfs_var"), None);

        let def = "uint_t zfs_var = 7;\nif (zfs_var) {}\n";
        assert_eq!(find_default_in(def, "zfs_var"), Some("7".to_string()));

        // A bare declaration is C zero-initialization.
        let def2 = "int zfs_var;\n";
        assert_eq!(find_default_in(def2, "zfs_var"), Some(String::new()));
    }

    // ── T5: ZIO enum / ABI-table extraction ─────────────────────────

    #[test]
    fn extract_enum_resolves_explicit_and_implicit_values() {
        let src = "enum zio_checksum {\n\
                   \tZIO_CHECKSUM_INHERIT = 0,\n\
                   \tZIO_CHECKSUM_ON,\n\
                   \tZIO_CHECKSUM_FLETCHER_4,\n\
                   \tZIO_CHECKSUM_FUNCTIONS\n\
                   };\n";
        let members = extract_enum(src, "zio_checksum").unwrap();
        let names: Vec<_> = members.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "ZIO_CHECKSUM_INHERIT",
                "ZIO_CHECKSUM_ON",
                "ZIO_CHECKSUM_FLETCHER_4",
                "ZIO_CHECKSUM_FUNCTIONS"
            ]
        );
        let values: Vec<_> = members.iter().map(|m| m.value).collect();
        assert_eq!(values, vec![0, 1, 2, 3]);
    }

    #[test]
    fn extract_enum_missing_returns_none() {
        let src = "enum zio_compress { ZIO_COMPRESS_INHERIT = 0 };\n";
        assert!(extract_enum(src, "zio_checksum").is_none());
    }

    #[test]
    fn extract_checksum_table_rows() {
        let src = "zio_checksum_info_t zio_checksum_table[ZIO_CHECKSUM_FUNCTIONS] = {\n\
                   \t{{NULL, NULL}, NULL, NULL, 0, \"inherit\"},\n\
                   \t{{abd_checksum_sha256,\tabd_checksum_sha256},\n\
                   \t    NULL, NULL, ZCHECKSUM_FLAG_METADATA | ZCHECKSUM_FLAG_EMBEDDED,\n\
                   \t    \"label\"},\n\
                   \t{{abd_fletcher_4_native,\tabd_fletcher_4_byteswap},\n\
                   \t    NULL, NULL, ZCHECKSUM_FLAG_METADATA, \"fletcher4\"},\n\
                   };\n";
        let table = extract_checksum_table(src).unwrap();
        assert_eq!(table.len(), 3);

        assert_eq!(table[0].value, 0);
        assert_eq!(table[0].name, "inherit");
        assert!(table[0].native.is_none());
        assert!(table[0].byteswap.is_none());
        assert!(table[0].flags.is_empty());

        assert_eq!(table[1].value, 1);
        assert_eq!(table[1].name, "label");
        assert_eq!(table[1].native.as_deref(), Some("abd_checksum_sha256"));
        assert_eq!(table[1].byteswap.as_deref(), Some("abd_checksum_sha256"));
        assert_eq!(
            table[1].flags,
            vec!["ZCHECKSUM_FLAG_METADATA", "ZCHECKSUM_FLAG_EMBEDDED"]
        );

        assert_eq!(table[2].name, "fletcher4");
        assert_eq!(table[2].native.as_deref(), Some("abd_fletcher_4_native"));
        assert_eq!(
            table[2].byteswap.as_deref(),
            Some("abd_fletcher_4_byteswap")
        );
        assert_eq!(table[2].flags, vec!["ZCHECKSUM_FLAG_METADATA"]);
    }

    #[test]
    fn extract_compress_table_rows() {
        let src = "zio_compress_info_t zio_compress_table[ZIO_COMPRESS_FUNCTIONS] = {\n\
                   \t{\"inherit\",\t0,\tNULL,\tNULL, NULL},\n\
                   \t{\"empty\",\t0,\tNULL,\tNULL, NULL},\n\
                   \t{\"lzjb\",\t0,\n\
                   \t    zfs_lzjb_compress,\tzfs_lzjb_decompress, NULL},\n\
                   \t{\"zstd\",\tZIO_ZSTD_LEVEL_DEFAULT,\n\
                   \t    zfs_zstd_compress,\tzfs_zstd_decompress, zfs_zstd_decompress_level},\n\
                   };\n";
        let table = extract_compress_table(src).unwrap();
        assert_eq!(table.len(), 4);

        assert_eq!(table[0].value, 0);
        assert_eq!(table[0].name, "inherit");
        assert_eq!(table[0].level, "0");
        assert!(table[0].compress.is_none());
        assert!(table[0].decompress.is_none());

        // `empty` is the T5#2 pin: NULL compress + decompress.
        assert_eq!(table[1].value, 1);
        assert_eq!(table[1].name, "empty");
        assert!(table[1].compress.is_none(), "empty must have NULL compress");
        assert!(
            table[1].decompress.is_none(),
            "empty must have NULL decompress"
        );

        assert_eq!(table[2].name, "lzjb");
        assert_eq!(table[2].compress.as_deref(), Some("zfs_lzjb_compress"));
        assert_eq!(table[2].decompress.as_deref(), Some("zfs_lzjb_decompress"));

        assert_eq!(table[3].name, "zstd");
        assert_eq!(table[3].level, "ZIO_ZSTD_LEVEL_DEFAULT");
        assert_eq!(table[3].compress.as_deref(), Some("zfs_zstd_compress"));
        assert_eq!(table[3].decompress.as_deref(), Some("zfs_zstd_decompress"));
    }

    #[test]
    fn extract_tables_missing_return_none() {
        let src = "int main(void) { return 0; }\n";
        assert!(extract_checksum_table(src).is_none());
        assert!(extract_compress_table(src).is_none());
    }
}

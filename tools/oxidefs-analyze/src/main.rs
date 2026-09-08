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
//!   the kernel-visible API surface the module must re-implement.
//!
//! - `data/module-params.json` – every `module_param[_call](name, …)` entry,
//!   the runtime tunables exposed by the module.
//!
//! The extractor is deliberately lexical (comment stripping, line scanning,
//! and brace matching) rather than a full C parser. It is accurate enough
//! for the MVP (identifying *which* structs have children and *which*
//! symbols are exported) and is trivial to extend as the safe-Rust layer
//! matures.

use std::collections::HashSet;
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
}

/// A single `module_param` entry.
#[derive(Debug, Clone, Serialize)]
struct ModuleParam {
    /// The parameter name.
    name: String,
    /// The C type declared for the parameter (e.g. `int`, `uint`).
    param_type: String,
    /// `true` if declared with `module_param_call` (custom set/get).
    is_call: bool,
    /// The source file.
    file: String,
    /// The 1-based line number.
    line: usize,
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
                if !skip {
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

/// Extract `module_param(_call)(name, type, perm)` entries from a file.
fn extract_module_params(src: &str, file: &str) -> Vec<ModuleParam> {
    let cleaned = strip_block_comments(src);
    let lines: Vec<&str> = cleaned.split('\n').collect();
    let mut out = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let line = strip_line_comment(line).trim();
        let (is_call, after) = if let Some(a) = line.strip_prefix("module_param_call(") {
            (true, a)
        } else if let Some(a) = line.strip_prefix("module_param(") {
            (false, a)
        } else {
            continue;
        };
        let after = after.trim();
        let first_comma = match after.find(',') {
            Some(c) => c,
            None => continue,
        };
        let name: String = after[..first_comma]
            .trim()
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            continue;
        }
        let rest = after[first_comma + 1..].trim();
        let second_comma = match rest.find(',') {
            Some(c) => c,
            None => continue,
        };
        let param_type = rest[..second_comma].trim().to_string();
        out.push(ModuleParam {
            name,
            param_type,
            is_call,
            file: file.to_string(),
            line: idx + 1,
        });
    }
    out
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

    // ── exported symbols ───────────────────────────────────────────────
    let mut exports = Vec::new();
    for path in &sources {
        let rel = rel_path(&cli.tree, path);
        let src = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        exports.extend(extract_exports(&src, &rel));
    }
    exports.sort_by(|a, b| a.symbol.cmp(&b.symbol));
    let export_report = ExportedSymbolsReport {
        root: cli.tree.display().to_string(),
        count: exports.len(),
        symbols: exports,
    };

    // ── module params ──────────────────────────────────────────────────
    let mut params = Vec::new();
    for path in &sources {
        let rel = rel_path(&cli.tree, path);
        let src = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        params.extend(extract_module_params(&src, &rel));
    }
    params.sort_by(|a, b| a.name.cmp(&b.name));
    let param_report = ModuleParamsReport {
        root: cli.tree.display().to_string(),
        count: params.len(),
        params,
    };

    // ── write outputs ──────────────────────────────────────────────────
    fs::create_dir_all(&cli.out)
        .with_context(|| format!("creating output dir {}", cli.out.display()))?;
    let struct_path = cli.out.join("struct-children.json");
    let export_path = cli.out.join("exported-symbols.json");
    let param_path = cli.out.join("module-params.json");

    let struct_json = serde_json::to_string_pretty(&struct_report)?;
    let export_json = serde_json::to_string_pretty(&export_report)?;
    let param_json = serde_json::to_string_pretty(&param_report)?;

    fs::write(&struct_path, struct_json)
        .with_context(|| format!("writing {}", struct_path.display()))?;
    fs::write(&export_path, export_json)
        .with_context(|| format!("writing {}", export_path.display()))?;
    fs::write(&param_path, param_json)
        .with_context(|| format!("writing {}", param_path.display()))?;

    println!(
        "wrote {} ({} structs, {} children)",
        struct_path.display(),
        struct_report.structs,
        struct_report.total_children
    );
    println!(
        "wrote {} ({} symbols)",
        export_path.display(),
        export_report.count
    );
    println!(
        "wrote {} ({} params)",
        param_path.display(),
        param_report.count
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
        assert_eq!(out[1].name, "zfs_feature");
        assert!(out[1].is_call);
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
}

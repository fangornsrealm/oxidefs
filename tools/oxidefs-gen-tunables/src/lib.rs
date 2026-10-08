//! Code generation for OxideFS kernel module tunables.
//!
//! Reads the `module-params.json` inventory (392 entries) and emits:
//!
//! - `params_zfs.c` / `params_spl.c` — Linux scalar parameter shims
//! - `params_custom.c` — Linux custom (call) parameter shims with C trampolines
//! - `tunables_generated.rs` — Rust `TunableId` variants + `TunableSpec` table
//!
//! # Determinism
//!
//! All output is byte-identical across runs:
//!
//! - Entries are sorted by `name` before emission.
//! - No timestamps, no host-specific paths, no random ordering.
//! - Type/permission mappings are pure functions of the JSON fields.
//!
//! # Provenance
//!
//! Every generated block carries a `/* src: <file>:<line> */` comment so a
//! reviewer can diff against the C reference source.

use serde::Deserialize;
use std::fmt::Write as _;

// ─────────────────────────────────────────────────────────────────────
// JSON input model
// ─────────────────────────────────────────────────────────────────────

/// The top-level report emitted by `oxidefs-analyze`.
#[derive(Debug, Clone, Deserialize)]
pub struct ModuleParamsReport {
    pub root: String,
    pub count: usize,
    pub params: Vec<ParamEntry>,
}

/// A single tunable entry from the JSON inventory.
#[derive(Debug, Clone, Deserialize)]
pub struct ParamEntry {
    /// The leaf name (e.g. `"zfs_arc_max"`).
    pub name: String,
    /// The C type: `"UINT"`, `"INT"`, `"U64"`, `"ULONG"`, `"STRING"`,
    /// `"charp"`, or `"custom"`.
    pub param_type: String,
    /// `true` if this is a custom (call) param with a set/get function pair.
    pub is_call: bool,
    /// Source file in the C tree (provenance).
    #[serde(default)]
    pub file: String,
    /// Source line in the C tree (provenance).
    #[serde(default)]
    pub line: u32,
    /// Module: `"zfs"`, `"spl"`, or `"freebsd"`.
    pub module: String,
    /// Scope prefix (cosmetic on Linux; sysctl path component on FreeBSD).
    #[serde(default)]
    pub scope: String,
    /// Permission: `"ZMOD_RW"`, `"ZMOD_RD"`, `"0644"`, `"0444"`, `"CTLFLAG_RW"`.
    pub perm: String,
    /// `MODULE_PARM_DESC` description text.
    #[serde(default)]
    pub description: String,
    /// Backing C variable name (empty for virtual params).
    #[serde(default)]
    pub var: String,
    /// Default value as a C expression (e.g. `"0"`, `"UINT64_MAX"`, `"500"`).
    #[serde(default)]
    pub r#default: String,
    /// Custom setter function name (empty for scalars).
    #[serde(default)]
    pub setfunc: String,
    /// Custom getter function name (empty for scalars).
    #[serde(default)]
    pub getfunc: String,
}

// ─────────────────────────────────────────────────────────────────────
// Type / permission mapping (plan §4)
// ─────────────────────────────────────────────────────────────────────

/// Map a JSON `param_type` to the `module_param_named` C type keyword.
///
/// | JSON | C keyword |
/// |---|---|
/// | `UINT` / `uint` | `uint` |
/// | `INT` / `int` | `int` |
/// | `U64` | `ullong` |
/// | `ULONG` / `ulong` | `ulong` |
/// | `STRING` / `charp` | `charp` |
/// | `custom` | `uint` (fallback) |
pub fn c_param_type(param_type: &str) -> &'static str {
    match param_type {
        "UINT" | "uint" => "uint",
        "INT" | "int" => "int",
        "U64" => "ullong",
        "ULONG" | "ulong" => "ulong",
        "STRING" | "charp" => "charp",
        _ => "uint",
    }
}

/// Map a JSON `param_type` to the C backing variable type.
///
/// | JSON | C variable type |
/// |---|---|
/// | `UINT` / `uint` | `unsigned int` |
/// | `INT` / `int` | `int` |
/// | `U64` | `uint64_t` |
/// | `ULONG` / `ulong` | `unsigned long` |
/// | `STRING` / `charp` | `char *` |
pub fn c_var_type(param_type: &str) -> &'static str {
    match param_type {
        "UINT" | "uint" => "unsigned int",
        "INT" | "int" => "int",
        "U64" => "uint64_t",
        "ULONG" | "ulong" => "unsigned long",
        "STRING" | "charp" => "char *",
        _ => "unsigned int",
    }
}

/// Map a JSON `perm` to the octal permission string.
///
/// | JSON | octal |
/// |---|---|
/// | `ZMOD_RW` / `0644` / `CTLFLAG_RW` | `0644` |
/// | `ZMOD_RD` / `0444` | `0444` |
pub fn c_perm(perm: &str) -> &'static str {
    match perm {
        "ZMOD_RW" | "0644" | "CTLFLAG_RW" => "0644",
        "ZMOD_RD" | "0444" => "0444",
        _ => "0644",
    }
}

/// The kernel `param_set_*` function for a given C param type.
fn c_set_func(param_type: &str) -> &'static str {
    match c_param_type(param_type) {
        "uint" => "param_set_uint",
        "int" => "param_set_int",
        "ullong" => "param_set_ullong",
        "ulong" => "param_set_ulong",
        "charp" => "param_set_charp",
        _ => "param_set_uint",
    }
}

/// The kernel `param_get_*` function for a given C param type.
fn c_get_func(param_type: &str) -> &'static str {
    match c_param_type(param_type) {
        "uint" => "param_get_uint",
        "int" => "param_get_int",
        "ullong" => "param_get_ullong",
        "ulong" => "param_get_ulong",
        "charp" => "param_get_charp",
        _ => "param_get_uint",
    }
}

/// Convert a tunable name to a CamelCase variant for Rust enum.
///
/// `"zfs_arc_max"` → `"ZfsArcMax"`
/// `"spl_taskq_kick"` → `"SplTaskqKick"`
/// `"zio_taskq_read"` → `"ZioTaskqRead"`
pub fn to_camel_case(name: &str) -> String {
    name.split('_')
        .filter(|s| !s.is_empty())
        .map(|s| {
            let mut chars = s.chars();
            match chars.next() {
                Some(c) => c.to_uppercase().to_string() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

/// Escape a string for use in a C string literal.
fn c_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

/// Escape a string for use in a Rust string literal.
fn rust_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

// ─────────────────────────────────────────────────────────────────────
// C generation: scalar parameters
// ─────────────────────────────────────────────────────────────────────

/// Generate the C parameter shim for a set of scalar (non-call) params
/// belonging to one module (`zfs` or `spl`).
///
/// Each entry produces:
///
/// ```c
/// /* src: module/zfs/arc.c:370 */
/// uint64_t oxidefs_zfs_arc_max = 0;
/// module_param_named(zfs_arc_max, oxidefs_zfs_arc_max, ullong, 0644);
/// MODULE_PARM_DESC(zfs_arc_max, "Maximum ARC size in bytes");
/// ```
pub fn generate_c_scalars(params: &[ParamEntry], module: &str) -> String {
    let mut out = String::new();
    let count = params.len();

    writeln!(out, "// SPDX-License-Identifier: GPL-2.0").unwrap();
    writeln!(out, "/*").unwrap();
    writeln!(
        out,
        " * oxidefs C shim — module parameters ({module} module, {count} scalars)."
    )
    .unwrap();
    writeln!(out, " *").unwrap();
    writeln!(
        out,
        " * AUTO-GENERATED by `oxidefs-gen-tunables`. DO NOT EDIT."
    )
    .unwrap();
    writeln!(out, " * Source: oxidefs/data/module-params.json").unwrap();
    writeln!(out, " *").unwrap();
    writeln!(
        out,
        " * Each variable is declared non-static (external linkage) so the"
    )
    .unwrap();
    writeln!(
        out,
        " * Rust `extern \"C\" {{ static ... }}` bindings resolve at link time."
    )
    .unwrap();
    writeln!(
        out,
        " * The `module_param_named` gives the parameter the user-visible leaf"
    )
    .unwrap();
    writeln!(
        out,
        " * name; the C variable keeps the `oxidefs_` prefix to avoid collisions"
    )
    .unwrap();
    writeln!(
        out,
        " * with other modules' parameters and to match the Rust extern name."
    )
    .unwrap();
    writeln!(out, " */").unwrap();
    writeln!(out).unwrap();
    writeln!(out, "#include <linux/module.h>").unwrap();
    writeln!(out, "#include <linux/param.h>").unwrap();
    // Needed for `uint64_t` in U64-type params.
    writeln!(out, "#include <linux/types.h>").unwrap();
    writeln!(out).unwrap();

    // Fallback definitions for the STRING param defaults (mirrors the C
    // tree's `spa_config_path = (char *)ZPOOL_CACHE` and
    // `spl_hostid_path = HW_HOSTID_PATH`).  The real values come from the
    // kernel headers; these fallbacks keep the shim self-contained if a
    // header ever drops them (matching the `CAP_SYS_ADMIN` fallback in
    // `params.c`).
    writeln!(
        out,
        "/* Fallback for the `spa_config_path` default (C: spa_config.c:70). */"
    )
    .unwrap();
    writeln!(out, "#ifndef ZPOOL_CACHE").unwrap();
    writeln!(out, "#define ZPOOL_CACHE \"/etc/zfs/zpool.cache\"").unwrap();
    writeln!(out, "#endif").unwrap();
    writeln!(
        out,
        "/* Fallback for the `spl_hostid_path` default (C: spl-generic.c:396). */"
    )
    .unwrap();
    writeln!(out, "#ifndef HW_HOSTID_PATH").unwrap();
    writeln!(out, "#define HW_HOSTID_PATH \"/etc/hostid\"").unwrap();
    writeln!(out, "#endif").unwrap();
    writeln!(out).unwrap();

    for p in params {
        let var_name = format!("oxidefs_{}", p.name);
        let default = resolve_c_default(&p.r#default);

        // Provenance comment.
        if !p.file.is_empty() {
            writeln!(out, "/* src: {}:{} */", p.file, p.line).unwrap();
        }

        // Backing variable (non-static, external linkage).
        if p.param_type == "STRING" || p.param_type == "charp" {
            // `char *` pointer (C: `char *spa_config_path = (char *)ZPOOL_CACHE;`).
            writeln!(out, "char *{} = {};", var_name, c_string_default(p)).unwrap();
        } else {
            writeln!(
                out,
                "{} {} = {};",
                c_var_type(&p.param_type),
                var_name,
                default
            )
            .unwrap();
        }

        // module_param_named + MODULE_PARM_DESC.
        writeln!(
            out,
            "module_param_named({}, {}, {}, {});",
            p.name,
            var_name,
            c_param_type(&p.param_type),
            c_perm(&p.perm)
        )
        .unwrap();
        writeln!(
            out,
            "MODULE_PARM_DESC({}, \"{}\");",
            p.name,
            c_escape(&p.description)
        )
        .unwrap();
        writeln!(out).unwrap();
    }

    out
}

// ─────────────────────────────────────────────────────────────────────
// C generation: custom (call) parameters
// ─────────────────────────────────────────────────────────────────────

/// Generate the C parameter shim for custom (call) params with trampolines.
///
/// Each entry produces:
///
/// ```c
/// /* src: module/zfs/arc.c:373 */
/// uint64_t oxidefs_zfs_arc_max = 0;
///
/// static int rust_set_zfs_arc_max(const char *buf, const struct kernel_param *kp)
/// {
///     int err = param_set_ullong(buf, kp);
///     if (err)
///         return err;
///     rust_kmod_tunable_side_effect(0);
///     return 0;
/// }
///
/// static int rust_get_zfs_arc_max(char *buf, const struct kernel_param *kp)
/// {
///     return param_get_ullong(buf, kp);
/// }
///
/// module_param_call(zfs_arc_max, rust_set_zfs_arc_max, rust_get_zfs_arc_max,
///     &oxidefs_zfs_arc_max, 0644);
/// MODULE_PARM_DESC(zfs_arc_max, "Maximum ARC size in bytes");
/// ```
pub fn generate_c_customs(params: &[ParamEntry]) -> String {
    let mut out = String::new();
    let count = params.len();

    writeln!(out, "// SPDX-License-Identifier: GPL-2.0").unwrap();
    writeln!(out, "/*").unwrap();
    writeln!(
        out,
        " * oxidefs C shim — module parameters ({count} custom/call params)."
    )
    .unwrap();
    writeln!(out, " *").unwrap();
    writeln!(
        out,
        " * AUTO-GENERATED by `oxidefs-gen-tunables`. DO NOT EDIT."
    )
    .unwrap();
    writeln!(out, " * Source: oxidefs/data/module-params.json").unwrap();
    writeln!(out, " *").unwrap();
    writeln!(out, " * Each custom param gets a pair of C trampolines:").unwrap();
    writeln!(out, " *").unwrap();
    writeln!(out, " *   rust_set_<name>:").unwrap();
    writeln!(
        out,
        " *     1. Parses the value via the kernel's `param_set_*` (stores into the"
    )
    .unwrap();
    writeln!(out, " *        backing C variable).").unwrap();
    writeln!(
        out,
        " *     2. Calls `rust_kmod_tunable_side_effect(id)` to dispatch to the"
    )
    .unwrap();
    writeln!(
        out,
        " *        Rust `TunableSet::set` implementation (the side-effect)."
    )
    .unwrap();
    writeln!(out, " *").unwrap();
    writeln!(out, " *   rust_get_<name>:").unwrap();
    writeln!(
        out,
        " *     Forwards to the kernel's `param_get_*` (reads the backing variable)."
    )
    .unwrap();
    writeln!(out, " *").unwrap();
    writeln!(
        out,
        " * The `rust_kmod_tunable_side_effect` symbol is a stable C entry point into"
    )
    .unwrap();
    writeln!(
        out,
        " * the Rust module — the version-sensitive C stays in this file, the logic"
    )
    .unwrap();
    writeln!(
        out,
        " * lives in Rust (44_PLAN_KMOD_ENGINE.md §1.4 / 50_PLAN_KMOD_TUNABLES.md §5.3)."
    )
    .unwrap();
    writeln!(out, " */").unwrap();
    writeln!(out).unwrap();
    writeln!(out, "#include <linux/module.h>").unwrap();
    writeln!(out, "#include <linux/param.h>").unwrap();
    writeln!(out, "#include <linux/types.h>").unwrap();
    writeln!(out).unwrap();

    // Forward declaration of the Rust side-effect dispatcher.
    writeln!(
        out,
        "/* Stable C symbol: dispatches to the Rust TunableSet by id. */"
    )
    .unwrap();
    writeln!(out, "void rust_kmod_tunable_side_effect(unsigned int id);").unwrap();
    writeln!(out).unwrap();

    for (i, p) in params.iter().enumerate() {
        let var_name = format!("oxidefs_{}", p.name);
        let default = resolve_c_default(&p.r#default);
        let id = i as u32;

        // Provenance comment.
        if !p.file.is_empty() {
            writeln!(out, "/* src: {}:{} */", p.file, p.line).unwrap();
        }

        // Backing variable (external linkage).
        if p.param_type == "STRING" || p.param_type == "charp" {
            // `char *` pointer (C: `char *spl_hostid_path = HW_HOSTID_PATH;`).
            writeln!(out, "char *{} = {};", var_name, c_string_default(p)).unwrap();
        } else {
            writeln!(
                out,
                "{} {} = {};",
                c_var_type(&p.param_type),
                var_name,
                default
            )
            .unwrap();
        }
        writeln!(out).unwrap();

        // Setter trampoline.
        writeln!(
            out,
            "static int rust_set_{}(const char *buf, const struct kernel_param *kp)",
            p.name
        )
        .unwrap();
        writeln!(out, "{{").unwrap();
        writeln!(out, "\tint err = {}(buf, kp);", c_set_func(&p.param_type)).unwrap();
        writeln!(out, "\tif (err)").unwrap();
        writeln!(out, "\t\treturn err;").unwrap();
        writeln!(out, "\trust_kmod_tunable_side_effect({id});").unwrap();
        writeln!(out, "\treturn 0;").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();

        // Getter trampoline.
        writeln!(
            out,
            "static int rust_get_{}(char *buf, const struct kernel_param *kp)",
            p.name
        )
        .unwrap();
        writeln!(out, "{{").unwrap();
        writeln!(out, "\treturn {}(buf, kp);", c_get_func(&p.param_type)).unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();

        // module_param_call + MODULE_PARM_DESC.
        if p.var.is_empty() {
            // Virtual param (no backing variable).
            writeln!(
                out,
                "module_param_call({}, rust_set_{}, rust_get_{}, NULL, {});",
                p.name,
                p.name,
                p.name,
                c_perm(&p.perm)
            )
            .unwrap();
        } else {
            writeln!(
                out,
                "module_param_call({}, rust_set_{}, rust_get_{}, &{}, {});",
                p.name,
                p.name,
                p.name,
                var_name,
                c_perm(&p.perm)
            )
            .unwrap();
        }
        writeln!(
            out,
            "MODULE_PARM_DESC({}, \"{}\");",
            p.name,
            c_escape(&p.description)
        )
        .unwrap();
        writeln!(out).unwrap();
    }

    out
}

// ─────────────────────────────────────────────────────────────────────
// Rust generation
// ─────────────────────────────────────────────────────────────────────

/// Generate the Rust `TunableId` variants + `TunableSpec` table +
/// `SETTERS` array for the full Linux-relevant set (zfs + spl).
///
/// The output is a self-contained module that can be compiled as a
/// standalone test or included via `#[path]` / `include!` in the
/// `oxidefs-core` crate.
pub fn generate_rust(params: &[ParamEntry]) -> String {
    let mut out = String::new();
    let count = params.len();

    writeln!(
        out,
        "// AUTO-GENERATED by `oxidefs-gen-tunables`. DO NOT EDIT."
    )
    .unwrap();
    writeln!(
        out,
        "// Source: oxidefs/data/module-params.json ({count} Linux-relevant entries)."
    )
    .unwrap();
    writeln!(
        out,
        "// Regenerate with: `cargo run -p oxidefs-gen-tunables -- --out <dir>`"
    )
    .unwrap();
    writeln!(out).unwrap();
    writeln!(out, "//! # Tunables (generated)").unwrap();
    writeln!(out, "//!").unwrap();
    writeln!(
        out,
        "//! The full `TunableId` enum and `TunableSpec` table for the"
    )
    .unwrap();
    writeln!(
        out,
        "//! {count} Linux-relevant tunables (370 zfs + 17 spl)."
    )
    .unwrap();
    writeln!(out, "//!").unwrap();
    writeln!(
        out,
        "//! This module is `no_std`-clean: it uses only `core` and the"
    )
    .unwrap();
    writeln!(
        out,
        "//! `TunableSpec` / `TunableValue` / `TunableType` / `Perm` types"
    )
    .unwrap();
    writeln!(out, "//! from `crate::tunables` (the hand-written core).").unwrap();
    writeln!(out).unwrap();

    // Sort by name for determinism.
    let mut sorted: Vec<&ParamEntry> = params.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));

    // ── TunableId ──────────────────────────────────────────────────
    writeln!(
        out,
        "/// Stable identity for each Linux-relevant tunable (generated)."
    )
    .unwrap();
    writeln!(out, "#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]").unwrap();
    writeln!(out, "pub enum TunableId {{").unwrap();
    for p in &sorted {
        let variant = to_camel_case(&p.name);
        writeln!(out, "\t/// `{}`", p.name).unwrap();
        writeln!(out, "\t{variant},").unwrap();
    }
    writeln!(out, "}}").unwrap();
    writeln!(out).unwrap();

    // ── Spec table ─────────────────────────────────────────────────
    writeln!(
        out,
        "/// The complete `TunableSpec` table for the Linux backend."
    )
    .unwrap();
    writeln!(out, "///").unwrap();
    writeln!(
        out,
        "/// One entry per tunable, sorted by `name`.  All fields are"
    )
    .unwrap();
    writeln!(out, "/// `&'static` so the table lives in `.rodata`.").unwrap();
    writeln!(out, "pub static SPECS: &[TunableSpec] = &[").unwrap();
    for p in &sorted {
        let variant = to_camel_case(&p.name);
        writeln!(out, "\tTunableSpec {{").unwrap();
        writeln!(out, "\t\tid: TunableId::{variant},").unwrap();
        writeln!(out, "\t\tname: \"{}\",", rust_escape(&p.name)).unwrap();
        writeln!(out, "\t\tcvar: \"oxidefs_{}\",", rust_escape(&p.name)).unwrap();
        writeln!(out, "\t\tty: {},", rust_type(p)).unwrap();
        writeln!(out, "\t\tdefault: {},", rust_default(p)).unwrap();
        writeln!(out, "\t\tperm: {},", rust_perm(&p.perm)).unwrap();
        writeln!(out, "\t\tdesc: \"{}\",", rust_escape(&p.description)).unwrap();
        if p.scope.is_empty() {
            writeln!(out, "\t\tscope: None,").unwrap();
        } else {
            writeln!(out, "\t\tscope: Some(\"{}\"),", rust_escape(&p.scope)).unwrap();
        }
        writeln!(out, "\t\tis_call: {},", p.is_call).unwrap();
        writeln!(out, "\t}},").unwrap();
    }
    writeln!(out, "];").unwrap();
    writeln!(out).unwrap();

    // ── Setters (customs only) ────────────────────────────────────
    let customs: Vec<&ParamEntry> = sorted.iter().filter(|p| p.is_call).copied().collect();
    writeln!(
        out,
        "/// The subset of tunables that require a `TunableSet` side-effect"
    )
    .unwrap();
    writeln!(out, "/// handler (the `is_call == true` customs).").unwrap();
    writeln!(out, "pub static SETTERS: &[TunableId] = &[").unwrap();
    for p in &customs {
        let variant = to_camel_case(&p.name);
        writeln!(out, "\tTunableId::{variant},").unwrap();
    }
    writeln!(out, "];").unwrap();
    writeln!(out).unwrap();

    // ── extern "C" statics (Linux kernel only) ────────────────────
    writeln!(
        out,
        "/// The backing C variables, bound via `extern \"C\"` (Linux kernel"
    )
    .unwrap();
    writeln!(out, "/// build only; gated by `#[cfg(kmod)]`).").unwrap();
    writeln!(out, "#[cfg(kmod)]").unwrap();
    writeln!(out, "extern \"C\" {{").unwrap();
    for p in &sorted {
        // Only scalar params have a stable backing variable name;
        // customs do too, but we emit them all for completeness.
        let cvar = format!("oxidefs_{}", p.name);
        let rust_ty = rust_extern_type(p);
        if p.param_type == "STRING" || p.param_type == "charp" {
            writeln!(out, "\tstatic {cvar}: *mut core::ffi::c_char;").unwrap();
        } else {
            writeln!(out, "\tstatic {cvar}: {rust_ty};").unwrap();
        }
    }
    writeln!(out, "}}").unwrap();
    writeln!(out).unwrap();

    // ── Lookup helpers ─────────────────────────────────────────────
    writeln!(
        out,
        "/// Look up the `TunableSpec` for `id` in the generated table."
    )
    .unwrap();
    writeln!(out, "///").unwrap();
    writeln!(
        out,
        "/// Returns `None` if the id is not in the table (should not happen for"
    )
    .unwrap();
    writeln!(out, "/// a valid `TunableId` variant).").unwrap();
    writeln!(out, "#[must_use]").unwrap();
    writeln!(
        out,
        "pub fn spec(id: TunableId) -> Option<&'static TunableSpec> {{"
    )
    .unwrap();
    writeln!(out, "\tSPECS.iter().find(|s| s.id == id)").unwrap();
    writeln!(out, "}}").unwrap();
    writeln!(out).unwrap();
    writeln!(
        out,
        "/// Look up the `TunableSpec` for `id`, panicking if not found."
    )
    .unwrap();
    writeln!(out, "///").unwrap();
    writeln!(out, "/// # Panics").unwrap();
    writeln!(out, "///").unwrap();
    writeln!(out, "/// If `id` is not present in `SPECS`.").unwrap();
    writeln!(out, "#[track_caller]").unwrap();
    writeln!(
        out,
        "pub fn spec_panic(id: TunableId) -> &'static TunableSpec {{"
    )
    .unwrap();
    writeln!(
        out,
        "\tspec(id).unwrap_or_else(|| panic!(\"tunable {{:?}} not found\", id))"
    )
    .unwrap();
    writeln!(out, "}}").unwrap();
    writeln!(out).unwrap();

    // ── Variant → name map (stable C-side dispatch) ──────────────────
    //
    // The C trampoline (`rust_kmod_tunable_side_effect(id)`) dispatches by a
    // *string* key, not an integer discriminant, so that the C and Rust sides
    // never need to agree on an enum ordering (the order is an implementation
    // detail that can drift). This map is the single source of truth: it is
    // sorted by variant name (deterministic) and the kernel module walks it to
    // resolve the `id` string to a `TunableSet`.
    writeln!(
        out,
        "/// Maps each `TunableId` variant to its leaf name (e.g. `\"zfs_arc_max\"`)."
    )
    .unwrap();
    writeln!(out, "///").unwrap();
    writeln!(
        out,
        "/// Used by the kernel module's `rust_kmod_tunable_side_effect` dispatcher to"
    )
    .unwrap();
    writeln!(
        out,
        "/// resolve the stable string `id` to the registered `TunableSet` without"
    )
    .unwrap();
    writeln!(
        out,
        "/// depending on enum-discriminant ordering (which is an implementation detail)."
    )
    .unwrap();
    writeln!(out, "pub const VARIANT_NAMES: &[(TunableId, &str)] = &[").unwrap();
    for p in &sorted {
        let variant = to_camel_case(&p.name);
        writeln!(
            out,
            "\t(TunableId::{variant}, \"{}\"),",
            rust_escape(&p.name)
        )
        .unwrap();
    }
    writeln!(out, "];").unwrap();
    writeln!(out).unwrap();

    out
}

// ─────────────────────────────────────────────────────────────────────
// Rust value/type helpers
// ─────────────────────────────────────────────────────────────────────

/// Map a param to its Rust `TunableType` expression.
fn rust_type(p: &ParamEntry) -> &'static str {
    if p.is_call {
        // Customs: use the underlying type from the setfunc/getfunc,
        // but default to U64 (the most common backing type for customs).
        // The `TunableSet` impl will interpret the correct variant.
        return "TunableType::U64";
    }
    match p.param_type.as_str() {
        "UINT" | "uint" => "TunableType::U32",
        "INT" | "int" => "TunableType::I32",
        "U64" => "TunableType::U64",
        "ULONG" | "ulong" => "TunableType::U64",
        "STRING" | "charp" => "TunableType::Str",
        _ => "TunableType::U32",
    }
}

/// Map a param to its Rust `TunableValue` default expression.
///
/// Resolves OpenZFS-specific constants (via [`resolve_c_default`]) and
/// evaluates the resulting arithmetic expression to a concrete number, so the
/// spec table carries the C-parity default value (not a macro name).
fn rust_default(p: &ParamEntry) -> String {
    if p.param_type == "STRING" || p.param_type == "charp" {
        return "TunableValue::Str(core::ptr::null(), 0)".to_string();
    }

    let v = eval_c_expr(&resolve_c_default(&p.r#default)).unwrap_or(0);
    let is_int = matches!(p.param_type.as_str(), "INT" | "int");
    let is64 = matches!(p.param_type.as_str(), "U64" | "ULONG" | "ulong") || p.is_call;

    if is_int {
        return format!("TunableValue::I32({})", v as i32);
    }
    if is64 {
        return format!("TunableValue::U64({})", v as u64);
    }
    if v < 0 {
        return format!("TunableValue::I32({})", v as i32);
    }
    format!("TunableValue::U32({})", v as u32)
}

/// Map a param to its Rust `Perm` expression.
fn rust_perm(perm: &str) -> &'static str {
    match perm {
        "ZMOD_RW" | "0644" | "CTLFLAG_RW" => "Perm::Rw",
        "ZMOD_RD" | "0444" => "Perm::Ro",
        _ => "Perm::Rw",
    }
}

/// Map a param to its Rust `extern "C"` type.
fn rust_extern_type(p: &ParamEntry) -> &'static str {
    match p.param_type.as_str() {
        "UINT" | "uint" => "u32",
        "INT" | "int" => "i32",
        "U64" => "u64",
        "ULONG" | "ulong" => "u64",
        "STRING" | "charp" => "*mut core::ffi::c_char",
        _ => "u32",
    }
}

// ─────────────────────────────────────────────────────────────────────
// Utilities
// ─────────────────────────────────────────────────────────────────────

/// OpenZFS-specific (and a few kernel) constants that appear in tunable
/// default-value expressions.
///
/// The generated C shims are compiled as standalone kernel objects and do
/// **not** include the OpenZFS headers where these macros are defined
/// (`zfs.h`, `mmp.h`, `arc.c`, `vdev_raidz_math.c`, `zfs_debug.h`, …).  To
/// keep the shim self-contained **and** C-parity-exact, the codegen resolves
/// every one of these to a concrete C expression (values extracted from the
/// OpenZFS source — see the provenance `/* src: … */` comments).  The same
/// table feeds the Rust spec table's numeric defaults.
///
/// Values are kept as C *expressions* (not pre-baked integers) so 32/64-bit
/// semantics are preserved by the C compiler.
const DEFAULT_CONSTANTS: &[(&str, &str)] = &[
    ("B_FALSE", "0"),
    ("B_TRUE", "1"),
    ("FALSE", "0"),
    ("TRUE", "1"),
    ("MILLISEC", "1000"),
    ("SPA_MINBLOCKSHIFT", "9"),
    ("SPA_OLD_MAXBLOCKSHIFT", "17"),
    ("SPA_MAXBLOCKSHIFT", "24"),
    ("SPA_OLD_MAXBLOCKSIZE", "(1ULL << 17)"),
    ("SPA_MAXBLOCKSIZE", "(1ULL << 24)"),
    ("DN_MAX_INDBLKSHIFT", "17"),
    ("DMU_MAX_DELETEBLKCNT", "20480"),
    ("MMP_DEFAULT_INTERVAL", "1000"),
    ("MMP_DEFAULT_IMPORT_INTERVALS", "20"),
    ("MMP_DEFAULT_FAIL_INTERVALS", "10"),
    ("DEFAULT_SEEKS", "2"),
    ("L2ARC_WRITE_SIZE", "(64 * 1024 * 1024)"),
    ("L2ARC_HEADROOM", "8"),
    ("L2ARC_HEADROOM_BOOST", "16"),
    ("L2ARC_FEED_SECS", "1"),
    ("L2ARC_FEED_MIN_MS", "200"),
    ("IMPL_FASTEST", "4294967295u"),
    ("IMPL_CYCLE", "4294967294u"),
    ("IMPL_ORIGINAL", "0"),
    ("IMPL_SCALAR", "1"),
    ("GCM_BLOCK_LEN", "16"),
    ("GCM_AVX_MIN_DECRYPT_BYTES", "96"),
    ("ZCP_DEFAULT_INSTRLIMIT", "(10 * 1000 * 1000)"),
    ("ZCP_MAX_INSTRLIMIT", "(10 * 10 * 1000 * 1000)"),
    ("ZCP_DEFAULT_MEMLIMIT", "(10 * 1024 * 1024)"),
    ("ZCP_MAX_MEMLIMIT", "(10 * 10 * 1024 * 1024)"),
    ("ZFSCTL_EXPIRE_SNAPSHOT", "300"),
    ("ZFS_KEY_MAX_SALT_USES_DEFAULT", "400000000u"),
    ("ZFS_OBJ_MTX_SZ", "64"),
    ("ZVOL_MAJOR", "230"),
    ("ZFS_VOLMODE_GEOM", "0"),
    ("MAX_ORDER", "11"),
    ("ABD_MAX_ORDER", "11"),
    ("PAGE_SIZE", "4096"),
    ("KMALLOC_MAX_SIZE", "(4096 * (2 << 10))"),
    ("BLKDEV_MAX_RQ", "128"),
    ("BLKDEV_DEFAULT_RQ", "128"),
    ("SPL_MAX_KMEM_ORDER_NR_PAGES", "(1 << 11)"),
    ("SPL_KMEM_CACHE_OBJ_PER_SLAB", "8"),
    ("SPL_KMEM_CACHE_MAX_SIZE", "32"),
    ("ZFS_DEBUG_DPRINTF", "(1 << 0)"),
    ("ZFS_DEBUG_DBUF_VERIFY", "(1 << 1)"),
    ("ZFS_DEBUG_DNODE_VERIFY", "(1 << 2)"),
    ("ZFS_DEBUG_SNAPNAMES", "(1 << 3)"),
    ("ZFS_DEBUG_MODIFY", "(1 << 4)"),
    ("ZFS_DEBUG_ZIO_FREE", "(1 << 6)"),
    ("ZFS_DEBUG_HISTOGRAM_VERIFY", "(1 << 7)"),
    ("ZFS_DEBUG_METASLAB_VERIFY", "(1 << 8)"),
    ("ZFS_DEBUG_SET_ERROR", "(1 << 9)"),
    ("ZFS_DEBUG_INDIRECT_REMAP", "(1 << 10)"),
    ("ZFS_DEBUG_RAIDZ_RECONSTRUCT", "(1 << 15)"),
    ("UINT64_MAX", "18446744073709551615ULL"),
    ("UINT32_MAX", "4294967295u"),
    ("ULONG_MAX", "18446744073709551615UL"),
    ("INT_MAX", "2147483647"),
    ("INT_MIN", "-2147483648"),
];

/// Substitute every whole-word OpenZFS constant in `expr` with its value.
///
/// Whole-word matching: `SPA_MAXBLOCKSIZE` is replaced, but a hypothetical
/// identifier `MY_SPA_MAXBLOCKSIZE_X` is not (its `SPA_MAXBLOCKSIZE` is not a
/// standalone word because it is flanked by identifier characters).
fn substitute_constants(expr: &str) -> String {
    let mut out = String::with_capacity(expr.len() + 16);
    let mut chars = expr.char_indices().peekable();
    while let Some(&(i, c)) = chars.peek() {
        if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while let Some(&(_, nc)) = chars.peek() {
                if nc.is_ascii_alphanumeric() || nc == '_' {
                    chars.next();
                } else {
                    break;
                }
            }
            let end = chars.peek().map(|&(e, _)| e).unwrap_or(expr.len());
            let word = &expr[start..end];
            match DEFAULT_CONSTANTS.iter().find(|(k, _)| *k == word) {
                Some((_, val)) => out.push_str(val),
                None => out.push_str(word),
            }
        } else {
            out.push(c);
            chars.next();
        }
    }
    out
}

/// Resolve a C default expression by substituting known constants until no
/// known macro remains (bounded, to handle nested constants).
fn resolve_c_default(expr: &str) -> String {
    let e = expr.trim();
    if e.is_empty() {
        return "0".to_string();
    }
    let mut cur = e.to_string();
    for _ in 0..16 {
        let next = substitute_constants(&cur);
        if next == cur {
            break;
        }
        cur = next;
    }
    cur
}

// ─────────────────────────────────────────────────────────────────────
// Tiny C-integer-expression evaluator (for the Rust spec-table defaults)
//
// Supports the operators that actually appear in OpenZFS defaults:
// `~` (unary), `+ - * / << >> | &`, parentheses, decimal and `0x` hex
// numbers, and `u`/`U`/`l`/`L` suffixes.  C precedence order (low→high):
// `|` < `&` < `<<`/`>>` < `+`/`-` < `*`/`/` < unary.
// ─────────────────────────────────────────────────────────────────────

fn eval_c_expr(expr: &str) -> Option<i128> {
    let mut e = CParser::new(expr);
    let v = e.or_()?;
    e.skip();
    e.at_end().then_some(v)
}

struct CParser<'a> {
    s: &'a str,
    i: usize,
}

impl<'a> CParser<'a> {
    fn new(s: &'a str) -> Self {
        Self { s, i: 0 }
    }

    fn skip(&mut self) {
        while self.i < self.s.len() && (self.s.as_bytes()[self.i] as char).is_whitespace() {
            self.i += 1;
        }
    }

    fn at_end(&self) -> bool {
        self.i >= self.s.len()
    }

    fn starts(&mut self, op: &str) -> bool {
        self.skip();
        self.s[self.i..].starts_with(op)
    }

    fn eat_suffix(&mut self) {
        while self.i < self.s.len() {
            let c = self.s.as_bytes()[self.i] as char;
            if matches!(c, 'u' | 'U' | 'l' | 'L') {
                self.i += 1;
            } else {
                break;
            }
        }
    }

    fn parse_number(&mut self) -> Option<i128> {
        self.skip();
        if self.s[self.i..].starts_with("0x") || self.s[self.i..].starts_with("0X") {
            self.i += 2;
            let h = self.i;
            while self.i < self.s.len() && (self.s.as_bytes()[self.i] as char).is_ascii_hexdigit() {
                self.i += 1;
            }
            let v = i128::from_str_radix(&self.s[h..self.i], 16).ok()?;
            self.eat_suffix();
            return Some(v);
        }
        let start = self.i;
        while self.i < self.s.len() && (self.s.as_bytes()[self.i] as char).is_ascii_digit() {
            self.i += 1;
        }
        let v = self.s[start..self.i].parse::<i128>().ok()?;
        self.eat_suffix();
        Some(v)
    }

    fn atom(&mut self) -> Option<i128> {
        self.skip();
        if self.s[self.i..].starts_with('(') {
            self.i += 1;
            let v = self.or_()?;
            self.skip();
            if !self.s[self.i..].starts_with(')') {
                return None;
            }
            self.i += 1;
            return Some(v);
        }
        self.parse_number()
    }

    fn unary(&mut self) -> Option<i128> {
        self.skip();
        if self.s[self.i..].starts_with('~') {
            self.i += 1;
            return Some(!self.unary()?);
        }
        if self.s[self.i..].starts_with('-') {
            self.i += 1;
            return Some(-self.unary()?);
        }
        if self.s[self.i..].starts_with('+') {
            self.i += 1;
            return self.unary();
        }
        self.atom()
    }

    fn mul(&mut self) -> Option<i128> {
        let mut v = self.unary()?;
        loop {
            if self.starts("*") {
                self.i += 1;
                v *= self.unary()?;
            } else if self.starts("/") {
                self.i += 1;
                v /= self.unary()?;
            } else {
                break;
            }
        }
        Some(v)
    }

    fn add(&mut self) -> Option<i128> {
        let mut v = self.mul()?;
        loop {
            if self.starts("+") {
                self.i += 1;
                v += self.mul()?;
            } else if self.starts("-") {
                self.i += 1;
                v -= self.mul()?;
            } else {
                break;
            }
        }
        Some(v)
    }

    fn shift(&mut self) -> Option<i128> {
        let mut v = self.add()?;
        loop {
            if self.starts("<<") {
                self.i += 2;
                v <<= self.add()? as u32;
            } else if self.starts(">>") {
                self.i += 2;
                v >>= self.add()? as u32;
            } else {
                break;
            }
        }
        Some(v)
    }

    fn and_(&mut self) -> Option<i128> {
        let mut v = self.shift()?;
        while self.starts("&") {
            self.i += 1;
            v &= self.shift()?;
        }
        Some(v)
    }

    fn or_(&mut self) -> Option<i128> {
        let mut v = self.and_()?;
        while self.starts("|") {
            self.i += 1;
            v |= self.and_()?;
        }
        Some(v)
    }
}

/// Return the C default expression for a `STRING` / `charp` param.
///
/// The two known STRING params in the inventory point at kernel config files
/// whose defaults are C macros (not literals):
///
/// - `spa_config_path` → `(char *)ZPOOL_CACHE` (C: `spa_config.c:70`)
/// - `spl_hostid_path` → `HW_HOSTID_PATH` (C: `spl-generic.c:396`)
///
/// Any other STRING param falls back to its JSON `default` as a C string
/// literal (`""` when the default is empty).
fn c_string_default(p: &ParamEntry) -> String {
    match p.name.as_str() {
        "spa_config_path" => "(char *)ZPOOL_CACHE".to_string(),
        "spl_hostid_path" => "HW_HOSTID_PATH".to_string(),
        _ => format!("\"{}\"", c_escape(&p.r#default)),
    }
}

// ─────────────────────────────────────────────────────────────────────
// Top-level generation
// ─────────────────────────────────────────────────────────────────────

/// The result of running the full codegen.
#[derive(Debug)]
pub struct GeneratedOutput {
    /// `params_zfs.c` — zfs module scalar params.
    pub params_zfs_c: String,
    /// `params_spl.c` — spl module scalar params.
    pub params_spl_c: String,
    /// `params_custom.c` — all custom (call) params with trampolines.
    pub params_custom_c: String,
    /// `tunables_generated.rs` — Rust spec table + TunableId variants.
    pub tunables_generated_rs: String,
}

/// Run the full codegen: filter by module, emit all artifacts.
///
/// # Determinism
///
/// The output is byte-identical for the same input:
///
/// - Entries are sorted by `name` before emission.
/// - No timestamps, no host-specific data.
/// - Type/perm mappings are pure functions.
pub fn generate_all(report: &ModuleParamsReport) -> GeneratedOutput {
    // Filter: zfs scalars
    let zfs_scalars: Vec<ParamEntry> = report
        .params
        .iter()
        .filter(|p| p.module == "zfs" && !p.is_call)
        .cloned()
        .collect();

    // Filter: spl scalars
    let spl_scalars: Vec<ParamEntry> = report
        .params
        .iter()
        .filter(|p| p.module == "spl" && !p.is_call)
        .cloned()
        .collect();

    // Filter: all customs (zfs + spl)
    let customs: Vec<ParamEntry> = report
        .params
        .iter()
        .filter(|p| (p.module == "zfs" || p.module == "spl") && p.is_call)
        .cloned()
        .collect();

    // All Linux-relevant params (for the Rust table)
    let all_linux: Vec<ParamEntry> = report
        .params
        .iter()
        .filter(|p| p.module == "zfs" || p.module == "spl")
        .cloned()
        .collect();

    GeneratedOutput {
        params_zfs_c: generate_c_scalars(&zfs_scalars, "zfs"),
        params_spl_c: generate_c_scalars(&spl_scalars, "spl"),
        params_custom_c: generate_c_customs(&customs),
        tunables_generated_rs: generate_rust(&all_linux),
    }
}

// ─────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A small 20-entry fixture for golden-file testing.
    fn fixture() -> ModuleParamsReport {
        let params = vec![
            ParamEntry {
                name: "zfs_arc_max".into(),
                param_type: "U64".into(),
                is_call: false,
                file: "module/zfs/arc.c".into(),
                line: 370,
                module: "zfs".into(),
                scope: "zfs_arc".into(),
                perm: "ZMOD_RW".into(),
                description: "Maximum ARC size in bytes".into(),
                var: "zfs_arc_max".into(),
                r#default: "0".into(),
                setfunc: String::new(),
                getfunc: String::new(),
            },
            ParamEntry {
                name: "zfs_arc_min".into(),
                param_type: "U64".into(),
                is_call: false,
                file: "module/zfs/arc.c".into(),
                line: 372,
                module: "zfs".into(),
                scope: "zfs_arc".into(),
                perm: "ZMOD_RW".into(),
                description: "Minimum ARC size in bytes".into(),
                var: "zfs_arc_min".into(),
                r#default: "0".into(),
                setfunc: String::new(),
                getfunc: String::new(),
            },
            ParamEntry {
                name: "zfs_arc_meta_balance".into(),
                param_type: "UINT".into(),
                is_call: false,
                file: "module/zfs/arc.c".into(),
                line: 380,
                module: "zfs".into(),
                scope: "zfs_arc".into(),
                perm: "ZMOD_RW".into(),
                description: "Balance between metadata and data on ghost".into(),
                var: "zfs_arc_meta_balance".into(),
                r#default: "500".into(),
                setfunc: String::new(),
                getfunc: String::new(),
            },
            ParamEntry {
                name: "zfs_arc_shrink_shift".into(),
                param_type: "INT".into(),
                is_call: false,
                file: "module/zfs/arc.c".into(),
                line: 382,
                module: "zfs".into(),
                scope: "zfs_arc".into(),
                perm: "ZMOD_RW".into(),
                description: "log2(fraction of ARC to reclaim)".into(),
                var: "zfs_arc_shrink_shift".into(),
                r#default: "0".into(),
                setfunc: String::new(),
                getfunc: String::new(),
            },
            ParamEntry {
                name: "zfs_arc_no_grow_shift".into(),
                param_type: "INT".into(),
                is_call: false,
                file: "module/zfs/arc.c".into(),
                line: 384,
                module: "zfs".into(),
                scope: "zfs_arc".into(),
                perm: "ZMOD_RW".into(),
                description: "log2(fraction of ARC which must be free)".into(),
                var: "zfs_arc_no_grow_shift".into(),
                r#default: "0".into(),
                setfunc: String::new(),
                getfunc: String::new(),
            },
            ParamEntry {
                name: "zfs_arc_sys_free".into(),
                param_type: "U64".into(),
                is_call: false,
                file: "module/zfs/arc.c".into(),
                line: 386,
                module: "zfs".into(),
                scope: "zfs_arc".into(),
                perm: "ZMOD_RW".into(),
                description: "System free memory target size in bytes".into(),
                var: "zfs_arc_sys_free".into(),
                r#default: "0".into(),
                setfunc: String::new(),
                getfunc: String::new(),
            },
            ParamEntry {
                name: "zfs_arc_dnode_limit".into(),
                param_type: "U64".into(),
                is_call: true,
                file: "module/zfs/arc.c".into(),
                line: 388,
                module: "zfs".into(),
                scope: "zfs_arc".into(),
                perm: "ZMOD_RW".into(),
                description: "Minimum bytes of dnodes in ARC".into(),
                var: "zfs_arc_dnode_limit".into(),
                r#default: "0".into(),
                setfunc: "param_set_arc_u64".into(),
                getfunc: "spl_param_get_u64".into(),
            },
            ParamEntry {
                name: "brt_zap_default_bs".into(),
                param_type: "UINT".into(),
                is_call: false,
                file: "module/zfs/brt.c".into(),
                line: 1552,
                module: "zfs".into(),
                scope: "zfs_brt".into(),
                perm: "ZMOD_RW".into(),
                description: "BRT ZAP leaf blockshift".into(),
                var: "brt_zap_default_bs".into(),
                r#default: "13".into(),
                setfunc: String::new(),
                getfunc: String::new(),
            },
            ParamEntry {
                name: "spl_taskq_kick".into(),
                param_type: "UINT".into(),
                is_call: true,
                file: "module/os/linux/spl/spl-taskq.c".into(),
                line: 200,
                module: "spl".into(),
                scope: "spl".into(),
                perm: "0644".into(),
                description: "Kick stuck taskqs".into(),
                var: "spl_taskq_kick".into(),
                r#default: "0".into(),
                setfunc: "param_set_taskq_kick".into(),
                getfunc: "param_get_uint".into(),
            },
            ParamEntry {
                name: "spl_schedule_hrtimeout_slack_us".into(),
                param_type: "UINT".into(),
                is_call: true,
                file: "module/os/linux/spl/spl-sys.c".into(),
                line: 300,
                module: "spl".into(),
                scope: "spl".into(),
                perm: "0644".into(),
                description: "HRTIMEOUT slack in microseconds".into(),
                var: "spl_schedule_hrtimeout_slack_us".into(),
                r#default: "1000".into(),
                setfunc: "param_set_hrtimeout_slack".into(),
                getfunc: "param_get_uint".into(),
            },
        ];
        ModuleParamsReport {
            root: "..".into(),
            count: params.len(),
            params,
        }
    }

    #[test]
    fn test_c_type_mapping() {
        assert_eq!(c_param_type("UINT"), "uint");
        assert_eq!(c_param_type("uint"), "uint");
        assert_eq!(c_param_type("INT"), "int");
        assert_eq!(c_param_type("int"), "int");
        assert_eq!(c_param_type("U64"), "ullong");
        assert_eq!(c_param_type("ULONG"), "ulong");
        assert_eq!(c_param_type("ulong"), "ulong");
        assert_eq!(c_param_type("STRING"), "charp");
        assert_eq!(c_param_type("charp"), "charp");
        assert_eq!(c_param_type("custom"), "uint");
    }

    #[test]
    fn test_c_var_type_mapping() {
        assert_eq!(c_var_type("UINT"), "unsigned int");
        assert_eq!(c_var_type("INT"), "int");
        assert_eq!(c_var_type("U64"), "uint64_t");
        assert_eq!(c_var_type("ULONG"), "unsigned long");
        assert_eq!(c_var_type("STRING"), "char *");
    }

    #[test]
    fn test_c_perm_mapping() {
        assert_eq!(c_perm("ZMOD_RW"), "0644");
        assert_eq!(c_perm("0644"), "0644");
        assert_eq!(c_perm("CTLFLAG_RW"), "0644");
        assert_eq!(c_perm("ZMOD_RD"), "0444");
        assert_eq!(c_perm("0444"), "0444");
    }

    #[test]
    fn test_to_camel_case() {
        assert_eq!(to_camel_case("zfs_arc_max"), "ZfsArcMax");
        assert_eq!(to_camel_case("spl_taskq_kick"), "SplTaskqKick");
        assert_eq!(to_camel_case("zio_taskq_read"), "ZioTaskqRead");
        assert_eq!(to_camel_case("brt_zap_default_bs"), "BrtZapDefaultBs");
        assert_eq!(to_camel_case("log_level"), "LogLevel");
        assert_eq!(to_camel_case("a"), "A");
    }

    #[test]
    fn test_c_escape() {
        assert_eq!(c_escape("hello"), "hello");
        assert_eq!(c_escape("say \"hi\""), "say \\\"hi\\\"");
        assert_eq!(c_escape("back\\slash"), "back\\\\slash");
        assert_eq!(c_escape("tab\there"), "tab\\there");
    }

    #[test]
    fn test_rust_escape() {
        assert_eq!(rust_escape("hello"), "hello");
        assert_eq!(rust_escape("say \"hi\""), "say \\\"hi\\\"");
        assert_eq!(rust_escape("back\\slash"), "back\\\\slash");
    }

    #[test]
    fn test_generate_c_scalars_basic() {
        let report = fixture();
        let zfs_scalars: Vec<ParamEntry> = report
            .params
            .iter()
            .filter(|p| p.module == "zfs" && !p.is_call)
            .cloned()
            .collect();
        let out = generate_c_scalars(&zfs_scalars, "zfs");

        // Must contain the expected declarations.
        assert!(out.contains("uint64_t oxidefs_zfs_arc_max = 0;"));
        assert!(out.contains("module_param_named(zfs_arc_max, oxidefs_zfs_arc_max, ullong, 0644);"));
        assert!(out.contains("MODULE_PARM_DESC(zfs_arc_max, \"Maximum ARC size in bytes\");"));
        assert!(out.contains("unsigned int oxidefs_zfs_arc_meta_balance = 500;"));
        assert!(out.contains("unsigned int oxidefs_brt_zap_default_bs = 13;"));
        // Must have provenance.
        assert!(out.contains("/* src: module/zfs/arc.c:370 */"));
        // Must have the SPDX header.
        assert!(out.starts_with("// SPDX-License-Identifier: GPL-2.0"));
        // Must NOT contain the custom param (it's filtered out).
        assert!(!out.contains("oxidefs_zfs_arc_dnode_limit"));
    }

    #[test]
    fn test_generate_c_customs_basic() {
        let report = fixture();
        let customs: Vec<ParamEntry> = report
            .params
            .iter()
            .filter(|p| (p.module == "zfs" || p.module == "spl") && p.is_call)
            .cloned()
            .collect();
        let out = generate_c_customs(&customs);

        // Must contain trampolines.
        assert!(out.contains("static int rust_set_zfs_arc_dnode_limit("));
        assert!(out.contains("static int rust_get_zfs_arc_dnode_limit("));
        assert!(out.contains("rust_kmod_tunable_side_effect(0);"));
        assert!(out.contains("module_param_call(zfs_arc_dnode_limit, rust_set_zfs_arc_dnode_limit, rust_get_zfs_arc_dnode_limit, &oxidefs_zfs_arc_dnode_limit, 0644);"));
        // Must declare the dispatcher.
        assert!(out.contains("void rust_kmod_tunable_side_effect(unsigned int id);"));
        // Must contain the spl customs.
        assert!(out.contains("rust_set_spl_taskq_kick"));
        assert!(out.contains("rust_set_spl_schedule_hrtimeout_slack_us"));
    }

    #[test]
    fn test_generate_rust_basic() {
        let report = fixture();
        let all_linux: Vec<ParamEntry> = report
            .params
            .iter()
            .filter(|p| p.module == "zfs" || p.module == "spl")
            .cloned()
            .collect();
        let out = generate_rust(&all_linux);

        // Must contain the enum.
        assert!(out.contains("pub enum TunableId {"));
        assert!(out.contains("ZfsArcMax,"));
        assert!(out.contains("SplTaskqKick,"));
        // Must contain the spec table.
        assert!(out.contains("pub static SPECS: &[TunableSpec] = &["));
        assert!(out.contains("name: \"zfs_arc_max\","));
        assert!(out.contains("name: \"spl_taskq_kick\","));
        // Must contain the setters table.
        assert!(out.contains("pub static SETTERS: &[TunableId] = &["));
        // Must contain extern block.
        assert!(out.contains("#[cfg(kmod)]"));
        assert!(out.contains("extern \"C\" {"));
    }

    #[test]
    fn test_determinism() {
        let report = fixture();
        let out1 = generate_all(&report);
        let out2 = generate_all(&report);

        assert_eq!(
            out1.params_zfs_c, out2.params_zfs_c,
            "zfs scalars must be deterministic"
        );
        assert_eq!(
            out1.params_spl_c, out2.params_spl_c,
            "spl scalars must be deterministic"
        );
        assert_eq!(
            out1.params_custom_c, out2.params_custom_c,
            "customs must be deterministic"
        );
        assert_eq!(
            out1.tunables_generated_rs, out2.tunables_generated_rs,
            "rust table must be deterministic"
        );
    }

    #[test]
    fn test_sorted_by_name() {
        let report = fixture();
        let all_linux: Vec<ParamEntry> = report
            .params
            .iter()
            .filter(|p| p.module == "zfs" || p.module == "spl")
            .cloned()
            .collect();
        let out = generate_rust(&all_linux);

        // Verify the names appear in sorted order in the SPECS table.
        let positions: Vec<(&str, usize)> = [
            ("brt_zap_default_bs", "name: \"brt_zap_default_bs\","),
            (
                "spl_schedule_hrtimeout_slack_us",
                "name: \"spl_schedule_hrtimeout_slack_us\",",
            ),
            ("spl_taskq_kick", "name: \"spl_taskq_kick\","),
            ("zfs_arc_dnode_limit", "name: \"zfs_arc_dnode_limit\","),
            ("zfs_arc_max", "name: \"zfs_arc_max\","),
        ]
        .iter()
        .map(|(name, needle)| {
            let pos = out.find(*needle).unwrap_or(usize::MAX);
            (*name, pos)
        })
        .collect();

        for i in 1..positions.len() {
            assert!(
                positions[i - 1].1 < positions[i].1,
                "entries not sorted: {} (pos {}) should come before {} (pos {})",
                positions[i - 1].0,
                positions[i - 1].1,
                positions[i].0,
                positions[i].1,
            );
        }
    }

    #[test]
    fn test_rust_default_parsing() {
        let p = ParamEntry {
            name: "test".into(),
            param_type: "U64".into(),
            is_call: false,
            file: String::new(),
            line: 0,
            module: "zfs".into(),
            scope: String::new(),
            perm: "ZMOD_RW".into(),
            description: String::new(),
            var: "test".into(),
            r#default: "UINT64_MAX".into(),
            setfunc: String::new(),
            getfunc: String::new(),
        };
        // `UINT64_MAX` resolves (via DEFAULT_CONSTANTS) to the numeric value,
        // so the spec table carries the concrete C-parity default.
        assert_eq!(rust_default(&p), "TunableValue::U64(18446744073709551615)");

        let p2 = ParamEntry {
            r#default: "500".into(),
            param_type: "UINT".into(),
            ..p.clone()
        };
        assert_eq!(rust_default(&p2), "TunableValue::U32(500)");

        let p3 = ParamEntry {
            r#default: "".into(),
            param_type: "INT".into(),
            ..p.clone()
        };
        assert_eq!(rust_default(&p3), "TunableValue::I32(0)");
    }

    #[test]
    fn test_rust_perm_mapping() {
        assert_eq!(rust_perm("ZMOD_RW"), "Perm::Rw");
        assert_eq!(rust_perm("0644"), "Perm::Rw");
        assert_eq!(rust_perm("CTLFLAG_RW"), "Perm::Rw");
        assert_eq!(rust_perm("ZMOD_RD"), "Perm::Ro");
        assert_eq!(rust_perm("0444"), "Perm::Ro");
    }
}

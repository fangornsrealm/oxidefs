//! `ofs rename` — rename a dataset (engine mode, C `zfs rename`).
//!
//! Both C rename forms are supported, with the gates run in C's order
//! (`zfs_do_rename` → `zfs_open` → `zfs_rename` → the kernel):
//!
//! - **Head rename** (`data` → `data2`) — C `dsl_dir_rename`: the head and
//!   its snapshots + descendants follow; the gates are `check_parents`,
//!   same-pool, `is_descendant`, EEXIST;
//! - **Snapshot rename** (`data@s1` → `data@s2`, the abbreviated `data@s1 s2`
//!   and `data@s1 @s2` forms, and the recursive `-r` form) — C
//!   `dsl_dataset_rename_snapshot`: the tag is re-tagged on the head and,
//!   with `-r`, on every descendant carrying it.
//!
//! The live-OpenZFS (2.4.4) wording is pinned:
//!
//! Common (both forms):
//!
//! - `-r` with a non-snapshot source → `source dataset for recursive rename
//!   must be a snapshot` + usage, rc 2 (C `zfs_do_rename`, before `zfs_open`);
//! - missing source (pool or dataset/snapshot) → `cannot open '<s>': dataset
//!   does not exist`, rc 1 (C `zfs_open`);
//! - no-op (identical source and target) → silent rc 0 (C `zfs_rename`'s
//!   `strcmp`; fires **after** the source open, so a missing source with an
//!   identical name is a `cannot open`, not a no-op).
//!
//! Snapshot source:
//!
//! - abbreviated target (no `@` or `@`-leading) is reconstructed to
//!   `head@<tag>`; a full target must be on the same head, else `cannot
//!   rename to '<t>': snapshots must be part of same dataset`, rc 1;
//! - name validation (on the reconstructed target, reported with the
//!   *original* target) → `bookmark delimiter '#' is not expected here` /
//!   `name is too long` / `multiple '@' and/or '#' delimiters in name` /
//!   `empty component or misplaced '@' or '#' delimiter in name` / `invalid
//!   character '<c>' in name` / `trailing slash in name` / `leading slash in
//!   name`, all rc 1;
//! - non-recursive, new tag exists → `cannot rename '<s>': dataset already
//!   exists`, rc 1;
//! - recursive, any dataset in the rename set has the new tag → `cannot
//!   rename '<s>': a child dataset already has a snapshot with the new name`,
//!   rc 1 (the source name is used even for a head collision);
//! - success is silent (rc 0).
//!
//! Head source (C `zfs_rename`'s non-snapshot branch, after the common
//! gates):
//!
//! - target with `@` → `cannot rename to '<t>': snapshot delimiter '@' is not
//!   expected here`;
//! - target without `/` → `cannot create '<t>': missing dataset name`;
//! - target pool / parent missing (C `check_parents`, before the same-pool
//!   gate) → `cannot create '<t>': no such pool '<pool>'` / `cannot create
//!   '<t>': parent does not exist`;
//! - cross-pool → `cannot rename to '<t>': datasets must be within same pool`;
//! - descendant target → `cannot rename to '<t>': New dataset name cannot be
//!   a descendant of current dataset name`;
//! - target exists → `cannot rename '<s>': dataset already exists`;
//! - success is silent (rc 0).

use anyhow::Result;
use oxidefs_core::{Error, Txg};

use crate::common::{engine_mode, validate_dataset_name};

/// The C `zfs rename` usage block (C `usage(B_FALSE)`, emitted on the `-r`
/// gate and rc-2 argument errors). Printed to stderr after the error line.
const RENAME_USAGE: &str = "\
usage:
\trename [-f] <filesystem|volume|snapshot> <filesystem|volume|snapshot>
\trename -p [-f] <filesystem|volume> <filesystem|volume>
\trename -u [-f] <filesystem> <filesystem>
\trename -r <snapshot> <snapshot>
\tFor the property list, run: zfs set|get
\tFor the delegated permission list, run: zfs allow|unallow
\tFor further help on a command or topic, run: zfs help [<topic>]
";

/// `ofs rename <source> <target> [-r]` (engine mode).
pub fn run(source: &str, target: &str, recursive: bool) -> Result<()> {
    if !engine_mode() {
        eprintln!("ofs: rename is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }

    // C `zfs_do_rename`: `-r` on a non-snapshot source is a usage error (rc 2),
    // checked **before** the source is opened.
    if recursive && !source.contains('@') {
        eprintln!("source dataset for recursive rename must be a snapshot");
        eprint!("{RENAME_USAGE}");
        std::process::exit(2);
    }

    // C `zfs_do_rename`: `zfs_open(source)` (the pool, then the dataset or
    // snapshot). Fires before the no-op check — a missing source with an
    // identical name is a `cannot open`, not a silent rc 0.
    let root = oxidefs_server::engine::default_root();
    let src_pool = source.split('/').next().unwrap_or(source).to_string();
    let pool = match oxidefs_server::engine::Pool::open(&root, &src_pool, Txg::MINIMUM) {
        Ok(pool) => pool,
        Err(Error::PoolNotFound) => {
            // C `zfs_open` (ENOENT aux "dataset does not exist") reports a
            // missing pool the same way as a missing dataset (probed).
            eprintln!("cannot open '{source}': dataset does not exist");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_server::engine::error_message("rename", source, &e)
            );
            std::process::exit(1);
        }
    };
    if pool.dataset_dsobj(source).is_err() {
        eprintln!("cannot open '{source}': dataset does not exist");
        std::process::exit(1);
    }

    // C `zfs_rename`: "if we have the same exact name, just return success".
    if source == target {
        return Ok(());
    }

    validate_dataset_name(source)?;
    validate_dataset_name(target)?;

    if source.contains('@') {
        rename_snapshot(source, target, recursive, pool)
    } else {
        rename_head(source, target, pool)
    }
}

/// The head-rename path (C `zfs_rename`'s non-snapshot branch, after the
/// common gates). `pool` is the source pool, already opened and holding the
/// source dataset.
fn rename_head(source: &str, target: &str, mut pool: oxidefs_server::engine::Pool) -> Result<()> {
    // C `zfs_validate_name` on a non-snapshot target: an `@` is rejected
    // before `check_parents` (C `snapshot delimiter '@' is not expected here`).
    if target.contains('@') {
        eprintln!("cannot rename to '{target}': snapshot delimiter '@' is not expected here");
        std::process::exit(1);
    }
    // C `check_parents`'s first gate: the target must be pool-qualified
    // (C `missing dataset name`).
    let (dst_pool, parent) = match target.rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => (
            target.split('/').next().unwrap_or(target).to_string(),
            parent.to_string(),
        ),
        _ => {
            eprintln!("cannot create '{target}': missing dataset name");
            std::process::exit(1);
        }
    };
    let src_pool = source.split('/').next().unwrap_or(source).to_string();
    // C `check_parents` on the target (before the same-pool gate): the target
    // pool and, when deeper than the pool root, the target's parent dataset
    // must exist.
    let parent_exists = if dst_pool == src_pool {
        parent == dst_pool || pool.dataset_dsobj(&parent).is_ok()
    } else {
        let root = oxidefs_server::engine::default_root();
        match oxidefs_server::engine::Pool::open(&root, &dst_pool, Txg::MINIMUM) {
            Ok(dst) => parent == dst_pool || dst.dataset_dsobj(&parent).is_ok(),
            Err(_) => false,
        }
    };
    if !parent_exists {
        let root = oxidefs_server::engine::default_root();
        if dst_pool != src_pool
            && oxidefs_server::engine::Pool::open(&root, &dst_pool, Txg::MINIMUM).is_err()
        {
            eprintln!("cannot create '{target}': no such pool '{dst_pool}'");
        } else {
            eprintln!("cannot create '{target}': parent does not exist");
        }
        std::process::exit(1);
    }
    // C `zfs_rename`'s CROSSTARGET gate (the pool prefixes differ).
    if dst_pool != src_pool {
        eprintln!("cannot rename to '{target}': datasets must be within same pool");
        std::process::exit(1);
    }
    // C `is_descendant` (`old` + `/` prefix, so the sibling `data2` does not
    // match).
    if target.len() > source.len()
        && target.starts_with(source)
        && target.as_bytes()[source.len()] == b'/'
    {
        eprintln!("cannot rename to '{target}': New dataset name cannot be a descendant of current dataset name");
        std::process::exit(1);
    }
    // C `dsl_dir_rename_check`'s EEXIST (`mynewname == NULL`).
    if pool.dataset_dsobj(target).is_ok() {
        eprintln!("cannot rename '{source}': dataset already exists");
        std::process::exit(1);
    }
    // The verb (silent on success, C `zfs rename`).
    if let Err(e) = pool.rename(source, target, Txg::MINIMUM) {
        let (code, msg) = rename_error(source, target, false, &e);
        eprintln!("{msg}");
        std::process::exit(code);
    }
    Ok(())
}

/// The snapshot-rename path (C `zfs_rename`'s snapshot branch, after the
/// common gates). `pool` is the source pool, already opened and holding the
/// source snapshot.
fn rename_snapshot(
    source: &str,
    target: &str,
    recursive: bool,
    mut pool: oxidefs_server::engine::Pool,
) -> Result<()> {
    // The source is `head@oldtag`; the head is everything before the `@`.
    let at = source.find('@').expect("source contains '@'");
    let head = &source[..at];
    let old_tag = &source[at + 1..];

    // C `zfs_rename`'s snapshot branch: the abbreviated target (no `@`, or
    // `@`-leading) is reconstructed to `head@<tag>`; a full target (an `@`
    // not at the head) must be on the same head.
    let new_tag: String;
    let full_target: String;
    if target.find('@').is_none() || target.starts_with('@') {
        new_tag = if target.starts_with('@') {
            target[1..].to_string()
        } else {
            target.to_string()
        };
        full_target = format!("{head}@{new_tag}");
    } else {
        let tgt_at = target.find('@').unwrap();
        if &target[..tgt_at] != head {
            eprintln!("cannot rename to '{target}': snapshots must be part of same dataset");
            std::process::exit(1);
        }
        new_tag = target[tgt_at + 1..].to_string();
        full_target = target.to_string();
    }

    // C `zfs_validate_name(hdl, <full target>, SNAPSHOT, B_TRUE)`: the `#`
    // gate fires before `entity_namecheck`, and the error is reported with
    // the *original* target.
    if let Some(why) = validate_snapshot_target(&full_target) {
        eprintln!("cannot rename to '{target}': {why}");
        std::process::exit(1);
    }

    // The verb (silent on success, C `zfs rename`).
    if let Err(e) = pool.rename_snapshot(head, old_tag, &new_tag, recursive, Txg::MINIMUM) {
        let (code, msg) = rename_error(source, target, recursive, &e);
        eprintln!("{msg}");
        std::process::exit(code);
    }
    Ok(())
}

/// C `zfs_validate_name` for a snapshot target (the `#` gate +
/// `entity_namecheck`), returning the `why` string the error message carries
/// (`None` on success). The `@`-presence gate is unreachable here — the target
/// is reconstructed to carry an `@` before validation — and the `%` /
/// reserved / pool-letter gates do not apply to a reconstructed snapshot name.
fn validate_snapshot_target(name: &str) -> Option<String> {
    if name.contains('#') {
        return Some("bookmark delimiter '#' is not expected here".to_string());
    }
    if name.contains('%') {
        return Some("invalid character '%' in name".to_string());
    }
    if name.len() >= 256 {
        return Some("name is too long".to_string());
    }
    if name.starts_with('/') {
        return Some("leading slash in name".to_string());
    }
    if name.is_empty() {
        return Some("empty component or misplaced '@' or '#' delimiter in name".to_string());
    }
    // C `entity_namecheck`'s component walk (invalid char, multiple
    // delimiters, empty component, self/parent ref, trailing slash).
    let bytes = name.as_bytes();
    let mut found_delim = false;
    let mut start = 0usize;
    loop {
        let mut end = start;
        while end < bytes.len() && bytes[end] != b'/' && bytes[end] != b'@' && bytes[end] != b'#' {
            end += 1;
        }
        if end == bytes.len() && start > 0 && bytes[end - 1] == b'/' {
            return Some("trailing slash in name".to_string());
        }
        for &c in &bytes[start..end] {
            if !is_valid_name_char(c) && c != b'%' {
                return Some(format!("invalid character '{}' in name", c as char));
            }
        }
        let component_length = end - start;
        if (end == bytes.len() || bytes[end] == b'/')
            && component_length == 1
            && bytes[start] == b'.'
        {
            return Some("self reference, '.' is found in name".to_string());
        }
        if (end == bytes.len() || bytes[end] == b'/')
            && component_length == 2
            && bytes[start] == b'.'
            && bytes.get(start + 1) == Some(&b'.')
        {
            return Some("parent reference, '..' is found in name".to_string());
        }
        if end < bytes.len() && (bytes[end] == b'@' || bytes[end] == b'#') {
            if found_delim {
                return Some("multiple '@' and/or '#' delimiters in name".to_string());
            }
            found_delim = true;
        }
        if start == end {
            return Some("empty component or misplaced '@' or '#' delimiter in name".to_string());
        }
        if end == bytes.len() {
            return None;
        }
        if bytes[end] == b'/' && found_delim {
            return Some("trailing slash in name".to_string());
        }
        start = end + 1;
    }
}

/// C `valid_char` (zfs_namecheck.c): alphanumerics plus `-_.: ` (and `%`,
/// which `entity_namecheck` allows internally but is separately rejected by
/// the `modifying` gate handled above).
fn is_valid_name_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.' | b':' | b' ')
}

/// C `zfs rename` error wording for the DSL-level failures that pass the CLI
/// pre-gates (all rc 1 — C `zfs_do_rename`'s boolean return). `recursive`
/// selects the recursive EEXIST wording (C's `flags.recursive && errno ==
/// EEXIST` branch, which uses the source name even for a head collision).
fn rename_error(source: &str, target: &str, recursive: bool, err: &Error) -> (i32, String) {
    match err {
        Error::DatasetNotFound => (1, format!("cannot open '{source}': dataset does not exist")),
        Error::AlreadyExists => {
            if recursive {
                (
                    1,
                    format!(
                        "cannot rename '{source}': a child dataset already has a snapshot with the new name"
                    ),
                )
            } else {
                (
                    1,
                    format!("cannot rename '{source}': dataset already exists"),
                )
            }
        }
        Error::InvalidArgument => (1, format!("cannot rename to '{target}': name is too long")),
        other => (
            1,
            oxidefs_server::engine::error_message("rename", source, &other),
        ),
    }
}

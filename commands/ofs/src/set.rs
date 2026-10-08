//! `ofs set` — set a dataset property (engine mode, C `zfs set`).
//!
//! Silent on success; a missing dataset is `cannot open …` (exit 1), and
//! read-only / unknown / bad-value rejections use the C `zfs set` wording
//! (exit 255).  The gates run in C's order: open the pool first, then parse
//! the value against the property's type, then the DSL set.

use anyhow::{bail, Result};
use oxidefs_core::{Error, Txg};

use crate::common::{engine_mode, validate_dataset_name};

/// Parse an integer property value (C `zfs_nicestrtonum`): a plain number or
/// a nicenum size (`8K`, `10G`, ...). `bail!` on garbage (C `EZFS_BADPROP`).
fn parse_int_prop(prop: &str, raw: &str) -> Result<u64> {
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
    let value = digits
        .trim()
        .parse::<u64>()
        .map_err(|_| anyhow::anyhow!("invalid value for '{prop}'"))?;
    Ok(value * mult)
}

/// `ofs set <prop>=<value> <ds>` (engine mode).
pub fn run(prop_value: &str, dataset: &str) -> Result<()> {
    if !engine_mode() {
        eprintln!("ofs: set is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    let (prop, raw) = prop_value
        .split_once('=')
        .ok_or_else(|| anyhow::anyhow!("missing property=value argument (expected KEY=VALUE)"))?;
    validate_dataset_name(dataset)?;
    let root = oxidefs_fuse::engine::default_root();
    let pool_name = dataset.split('/').next().unwrap_or(dataset);
    // Open the pool first (C `zfs set` resolves the dataset via `zfs_for_each`
    // before `zfs_prop_set` runs the readonly / unknown / value gates) — a
    // missing pool/dataset is a `cannot open` path (exit 1), so it precedes
    // the value and property gates.
    let mut pool = match oxidefs_fuse::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
        Ok(pool) => pool,
        Err(e) => {
            let (code, msg) = set_error(dataset, prop, raw, &e);
            eprintln!("{msg}");
            std::process::exit(code);
        }
    };
    // Build the typed value from the registry kind (C `zfs set` parses the
    // value against the property's type before the DSL gate). A bad numeric
    // value is the C `bad numeric value '<raw>'` wording (exit 255).
    let value = match oxidefs_fuse::engine::prop_desc(prop) {
        Some(desc) if desc.kind == oxidefs_fuse::engine::DslPropKind::Int => {
            match parse_int_prop(prop, raw) {
                Ok(v) => oxidefs_fuse::engine::DslPropValue::Int(v),
                Err(_) => {
                    let (code, msg) = set_error(dataset, prop, raw, &Error::InvalidArgument);
                    eprintln!("{msg}");
                    std::process::exit(code);
                }
            }
        }
        Some(desc) if desc.kind == oxidefs_fuse::engine::DslPropKind::Str => {
            oxidefs_fuse::engine::DslPropValue::Str(raw.to_string())
        }
        // Derived and unknown carry a placeholder value; the DSL rejects them
        // (read-only / `invalid property`) with the C wording below.
        _ => oxidefs_fuse::engine::DslPropValue::Str(raw.to_string()),
    };
    if let Err(e) = pool.set_property(dataset, prop, value, Txg::MINIMUM) {
        let (code, msg) = set_error(dataset, prop, raw, &e);
        eprintln!("{msg}");
        std::process::exit(code);
    }
    // C `zfs set`: silent on success.
    Ok(())
}

/// C `zfs set` error (C `zfs_prop_set`'s `cannot set property for '<name>'`
/// + the aux): read-only → `'<prop>' is readonly`, unknown →
/// `invalid property '<prop>'`, a bad value → `bad numeric value '<raw>'`
/// (all exit 255); a missing dataset is a separate `cannot open` path (exit 1).
/// Returns the exit code and the message to print.
fn set_error(dataset: &str, prop: &str, raw: &str, err: &Error) -> (i32, String) {
    match err {
        Error::DatasetNotFound => (
            1,
            format!("cannot open '{dataset}': dataset does not exist"),
        ),
        Error::NotFound => (
            255,
            format!("cannot set property for '{dataset}': invalid property '{prop}'"),
        ),
        Error::InvalidArgument if oxidefs_fuse::engine::prop_is_derived(prop) => (
            255,
            format!("cannot set property for '{dataset}': '{prop}' is readonly"),
        ),
        Error::InvalidArgument => (
            255,
            format!("cannot set property for '{dataset}': bad numeric value '{raw}'"),
        ),
        other => (
            1,
            oxidefs_fuse::engine::error_message("set property for", dataset, &other),
        ),
    }
}

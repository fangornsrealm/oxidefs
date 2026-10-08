//! `ofs get` — get dataset properties (engine mode, C `zfs get`).
//!
//! With `-o value`, print the value(s) (C `zfs get -o value`); otherwise a
//! `NAME PROPERTY VALUE SOURCE` table (C `zfs get` default, header elided
//! with `-H`). An unknown property is a `bad property list` (exit 2); a
//! missing dataset is `cannot open` (exit 1).

use anyhow::Result;
use oxidefs_core::{Error, Txg};

use crate::common::{engine_mode, validate_dataset_name};

/// `ofs get <prop>... <ds> [-H] [-o value]`.
pub fn run(props: &[String], dataset: &str, header: bool, output: Option<&str>) -> Result<()> {
    if !engine_mode() {
        eprintln!("ofs: get is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    validate_dataset_name(dataset)?;
    // Validate the property list up-front (C `zfs get`'s `zprop_get_list`
    // runs before the dataset is opened, so `get bogus <missing-ds>` is a
    // `bad property list` — exit 2 — not a missing-dataset error). `all`
    // expands to the registry and is accepted.
    if let Some(bad) = props
        .iter()
        .find(|p| p.as_str() != "all" && !oxidefs_fuse::engine::prop_known(p.as_str()))
    {
        eprintln!("bad property list: invalid property '{bad}'");
        std::process::exit(2);
    }
    let value_only = output.is_some_and(|o| o == "value");
    let root = oxidefs_fuse::engine::default_root();
    let pool_name = dataset.split('/').next().unwrap_or(dataset);
    let pool = match oxidefs_fuse::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
        Ok(pool) => pool,
        Err(e) => {
            let (code, msg) = get_error(dataset, &e);
            eprintln!("{msg}");
            std::process::exit(code);
        }
    };
    let rows = match pool.get_properties(dataset, props) {
        Ok(rows) => rows,
        Err(e) => {
            let (code, msg) = get_error(dataset, &e);
            eprintln!("{msg}");
            std::process::exit(code);
        }
    };
    if value_only {
        for row in &rows {
            println!("{}", row.value);
        }
        return Ok(());
    }
    print!("{}", render_get_table(dataset, &rows, header));
    Ok(())
}

/// C `zfs get` error wording: a missing dataset → `cannot open '<ds>':
/// dataset does not exist` (exit 1). An unknown property is rejected up-front
/// in `cmd_get` (C's `bad property list`, exit 2) before the dataset is
/// opened, so it does not reach this path.
fn get_error(dataset: &str, err: &Error) -> (i32, String) {
    match err {
        Error::DatasetNotFound => (
            1,
            format!("cannot open '{dataset}': dataset does not exist"),
        ),
        other => (
            1,
            oxidefs_fuse::engine::error_message("get", dataset, &other),
        ),
    }
}

/// Render the `zfs get` table (C default: `NAME PROPERTY VALUE SOURCE`,
/// two-space separated, columns sized to the widest cell).
fn render_get_table(
    dataset: &str,
    rows: &[oxidefs_fuse::engine::PropertyRow],
    header: bool,
) -> String {
    let name_w = "NAME".len().max(dataset.len());
    let prop_w = "PROPERTY"
        .len()
        .max(rows.iter().map(|r| r.prop.len()).max().unwrap_or(0));
    let value_w = "VALUE"
        .len()
        .max(rows.iter().map(|r| r.value.len()).max().unwrap_or(0));
    let source_w = "SOURCE"
        .len()
        .max(rows.iter().map(|r| r.source.len()).max().unwrap_or(0));
    let line = |a: &str, b: &str, c: &str, d: &str| {
        format!(
            "{:<nw$}  {:<pw$}  {:<vw$}  {:<sw$}\n",
            a,
            b,
            c,
            d,
            nw = name_w,
            pw = prop_w,
            vw = value_w,
            sw = source_w
        )
    };
    let mut out = String::new();
    if header {
        out.push_str(&line("NAME", "PROPERTY", "VALUE", "SOURCE"));
    }
    for row in rows {
        out.push_str(&line(dataset, &row.prop, &row.value, &row.source));
    }
    out
}

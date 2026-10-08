//! `oxidefs-gen-tunables` — code generation binary.
//!
//! Reads the `module-params.json` inventory and emits the C parameter
//! shims (`params_zfs.c`, `params_spl.c`, `params_custom.c`) and the Rust
//! spec table (`tunables_generated.rs`).
//!
//! # Usage
//!
//! ```text
//! # Generate all artifacts into the default locations:
//! cargo run -p oxidefs-gen-tunables
//!
//! # Override output directories:
//! cargo run -p oxidefs-gen-tunables -- --out-c /tmp/kmod --out-rs /tmp/src
//!
//! # Dry-run (print to stdout, no file writes):
//! cargo run -p oxidefs-gen-tunables -- --dry-run
//!
//! # Check mode (CI: verify committed files match regeneration):
//! cargo run -p oxidefs-gen-tunables -- --check
//! ```

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use oxidefs_gen_tunables::{generate_all, ModuleParamsReport};

/// Code generation tool for OxideFS kernel module tunables.
#[derive(Debug, Parser)]
#[command(
    name = "oxidefs-gen-tunables",
    about = "Generates C parameter shims and Rust spec tables from module-params.json"
)]
struct Cli {
    /// Path to the module-params.json inventory.
    #[arg(
        long,
        default_value = "../../data/module-params.json",
        help_heading = "Input"
    )]
    input: PathBuf,

    /// Output directory for the C parameter shims (params_zfs.c, params_spl.c, params_custom.c).
    #[arg(
        long,
        default_value = "../../kernel/oxidefs-kmodule",
        help_heading = "Output"
    )]
    out_c: PathBuf,

    /// Output directory for the Rust spec table (tunables_generated.rs).
    #[arg(
        long,
        default_value = "../../crates/oxidefs-core/src",
        help_heading = "Output"
    )]
    out_rs: PathBuf,

    /// Print generated files to stdout instead of writing them.
    #[arg(long, help_heading = "Output")]
    dry_run: bool,

    /// Check mode: compare generated output against existing files and
    /// report differences (exit 0 if identical, 1 if drift).
    #[arg(long, help_heading = "Output")]
    check: bool,

    /// Verbose logging.
    #[arg(short, long, global = true)]
    verbose: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.verbose {
        let _ = env_logger::Builder::from_env(env_logger::Env::new().default_filter_or("info"))
            .try_init();
    }

    // ── Read the JSON inventory ─────────────────────────────────────────
    let json = fs::read_to_string(&cli.input)
        .with_context(|| format!("failed to read {}", cli.input.display()))?;
    let report: ModuleParamsReport = serde_json::from_str(&json)
        .with_context(|| format!("failed to parse {}", cli.input.display()))?;

    log::info!(
        "Read {} tunables from {}",
        report.count,
        cli.input.display()
    );

    // ── Generate all artifacts ──────────────────────────────────────────
    let gen = generate_all(&report);

    let files: Vec<(String, String)> = vec![
        (
            format!("{}/params_zfs.c", cli.out_c.display()),
            gen.params_zfs_c.clone(),
        ),
        (
            format!("{}/params_spl.c", cli.out_c.display()),
            gen.params_spl_c.clone(),
        ),
        (
            format!("{}/params_custom.c", cli.out_c.display()),
            gen.params_custom_c.clone(),
        ),
        (
            format!("{}/tunables_generated.rs", cli.out_rs.display()),
            gen.tunables_generated_rs.clone(),
        ),
    ];

    // ── Emit ────────────────────────────────────────────────────────────
    if cli.dry_run {
        for (path, content) in &files {
            println!("// ─── {path} ───");
            println!("{content}");
            println!();
        }
    } else if cli.check {
        let mut drift = false;
        for (path, expected) in &files {
            let p = Path::new(path);
            if !p.exists() {
                log::warn!("[CHECK] {path}: file does not exist (would be created)");
                drift = true;
                continue;
            }
            let existing =
                fs::read_to_string(p).with_context(|| format!("failed to read {path}"))?;
            if existing == *expected {
                log::info!("[CHECK] {path}: OK");
            } else {
                log::error!("[CHECK] {path}: DRIFT (file differs from generated output)");
                drift = true;
            }
        }
        if drift {
            anyhow::bail!("codegen check failed: generated output differs from committed files");
        }
    } else {
        for (path, content) in &files {
            let p = Path::new(path);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create {}", parent.display()))?;
            }
            fs::write(p, content).with_context(|| format!("failed to write {path}"))?;
            log::info!("Wrote {path} ({} bytes)", content.len());
        }
    }

    log::info!("Done.");
    Ok(())
}

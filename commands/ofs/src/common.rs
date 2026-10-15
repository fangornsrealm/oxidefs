//! Shared plumbing for the `ofs` command modules — the code used by more than
//! one operation:
//!
//! - [`CommandDescriptor`] — the wire descriptor the non-engine (wire-parity)
//!   paths emit;
//! - [`engine_mode`] — the `OFS_ROOT` probe deciding engine vs. live-`zfs`;
//! - [`validate_dataset_name`] — dataset-name well-formedness;
//! - [`parse_volume_size`] — `4G` / `10M` / `512` size parsing;
//! - [`dispatch_via_fuse`] — the `--mount` FUSE-backend dispatch.

use anyhow::{bail, Result};
use oxidefs_core::pool::PoolConfig;
use oxidefs_ioctl::IocCmd;
use serde::{Deserialize, Serialize};

/// A single control-plane command: the [`IocCmd`] name, its numeric
/// `ZFS_IOC_*` code, and an arbitrary JSON payload the backend consumes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandDescriptor {
    /// The control-plane command (e.g. `Create`, `Snapshot`).
    pub command: String,
    /// Raw numeric command code (e.g. `0x5a17`).
    #[serde(rename = "cmd_num")]
    pub cmd_num: u32,
    /// Arbitrary JSON payload the backend consumes.
    pub payload: serde_json::Value,
}

/// Engine mode is active when the caller points `OFS_ROOT` at the engine
/// root (the Layer-8/9 bridge).  When unset the CLI stays in the wire-parity
/// (live `zfs`) backend — the path the byte-parity contract tests exercise.
pub fn engine_mode() -> bool {
    std::env::var_os("OFS_ROOT").is_some()
}

/// Validate a full dataset name (`pool/...`, optionally `@tag` for
/// snapshots).  The pool component must be a valid pool name and the name
/// must be well-formed (non-empty, no leading `-`, no NUL, ≤ 255 chars).
pub fn validate_dataset_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("dataset name must not be empty");
    }
    if name.starts_with('-') {
        bail!("dataset name must not start with '-'");
    }
    if name.bytes().any(|b| b == 0) {
        bail!("dataset name must not contain NUL bytes");
    }
    if name.len() > 255 {
        bail!("dataset name must be ≤ 255 characters");
    }
    // The pool component is everything before the first `/`.
    let pool = name.split('/').next().unwrap_or(name);
    if pool != name {
        PoolConfig::validate_name(pool)
            .map_err(|e| anyhow::anyhow!("invalid pool name '{pool}': {e}"))?;
    }
    Ok(())
}

/// Parse a volume size string (`4G`, `10M`, `512`) into bytes.
pub fn parse_volume_size(raw: &str) -> Result<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("volume size must not be empty");
    }
    let last = *trimmed.as_bytes().last().unwrap();
    let (digits, mult) = match last {
        c if c.is_ascii_digit() => (trimmed, 1u64),
        b'b' | b'B' => (&trimmed[..trimmed.len() - 1], 1u64),
        b'k' | b'K' => (&trimmed[..trimmed.len() - 1], 1u64 << 10),
        b'm' | b'M' => (&trimmed[..trimmed.len() - 1], 1u64 << 20),
        b'g' | b'G' => (&trimmed[..trimmed.len() - 1], 1u64 << 30),
        b't' | b'T' => (&trimmed[..trimmed.len() - 1], 1u64 << 40),
        b'p' | b'P' => (&trimmed[..trimmed.len() - 1], 1u64 << 50),
        _ => bail!("invalid volume size '{raw}': unknown suffix"),
    };
    let value: u64 = digits
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid volume size '{raw}'"))?;
    if value == 0 {
        bail!("volume size must be greater than zero");
    }
    Ok(value * mult)
}

/// Dispatch a command through the FUSE backend when `--mount` is active.
///
/// Creates a fresh [`oxidefs_server::context::FuseContext`], normalises the CLI
/// payload via [`oxidefs_server::control::normalize_payload`], dispatches the
/// command through [`oxidefs_server::control::dispatch_control`], and prints
/// the result (JSON or human-readable).
pub fn dispatch_via_fuse(cmd: IocCmd, desc: &CommandDescriptor, json: bool) -> Result<()> {
    let ctx = oxidefs_server::context::FuseContext::new();
    let payload_str = desc.payload.to_string();
    let normalized =
        oxidefs_server::control::normalize_payload(cmd, &payload_str).unwrap_or(payload_str);
    let result = oxidefs_server::control::dispatch_control(&ctx, cmd, &normalized)
        .map_err(|e| anyhow::anyhow!("FUSE dispatch failed: {e}"))?;
    if json {
        let payload_val: serde_json::Value = serde_json::from_str(&result.payload)
            .unwrap_or(serde_json::Value::String(result.payload.clone()));
        let out = serde_json::json!({
            "command": result.command,
            "cmd_num": format!("0x{:06x}", result.cmd_num),
            "result": payload_val,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!("{}", result.payload);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxidefs_ioctl::ZFS_IOC_CREATE;

    #[test]
    fn dataset_name_rules() {
        assert!(validate_dataset_name("tank").is_ok());
        assert!(validate_dataset_name("tank/data").is_ok());
        assert!(validate_dataset_name("tank/data@snap1").is_ok());
        // Empty and leading-dash names are rejected.
        assert!(validate_dataset_name("").is_err());
        assert!(validate_dataset_name("-tank/data").is_err());
    }

    #[test]
    fn volume_size_parsing() {
        assert_eq!(parse_volume_size("512").unwrap(), 512);
        assert_eq!(parse_volume_size("1024b").unwrap(), 1024);
        assert_eq!(parse_volume_size("4G").unwrap(), 4u64 << 30);
        assert_eq!(parse_volume_size("10M").unwrap(), 10u64 << 20);
        assert!(parse_volume_size("").is_err());
        assert!(parse_volume_size("abc").is_err());
        assert!(parse_volume_size("0").is_err());
    }

    #[test]
    fn create_descriptor_serializes() {
        let desc = CommandDescriptor {
            command: IocCmd::Create.to_string(),
            cmd_num: ZFS_IOC_CREATE,
            payload: serde_json::json!({ "name": "tank/data" }),
        };
        let json = serde_json::to_string(&desc).unwrap();
        assert!(json.contains("Create"));
        assert!(json.contains("tank/data"));
        let back: CommandDescriptor = serde_json::from_str(&json).unwrap();
        assert_eq!(back.command, "Create");
        assert_eq!(back.cmd_num, ZFS_IOC_CREATE);
    }
}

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
use oxidefs_user::{
    ioctl_call_on_with_src, is_unsupported_errno, resolve_driver, Driver, Nvlist, NvpairValue,
    OXIDEFS_DEV,
};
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

// ─────────────────────────────────────────────────────────────────────
// M3 driver option (18_PLAN §4.1): `--driver fuse|kernel|auto`.
//
// `fuse`   = the in-process control-plane path (engine mode / `--mount`)
//            — "what works today", unchanged.
// `kernel` = the in-kernel OxideFS module: the command is routed through
//            `/dev/oxidefs` (the existing ioctl surface).
// `auto`   = FUSE available? (`/dev/fuse`) → fuse; else the module loaded?
//            (`/sys/module/oxidefs` + `/dev/oxidefs`) → kernel; else error.
//
// `init` is called once from `main` after arg parsing and caches the resolved
// driver + device so every control verb can consult them without threading a
// parameter through each `run()`.
// ─────────────────────────────────────────────────────────────────────
use std::sync::OnceLock;

static DRIVER: OnceLock<Driver> = OnceLock::new();
static KERNEL_DEV: OnceLock<String> = OnceLock::new();

/// Resolve + cache the control-plane driver. `cli_driver` is the `--driver`
/// flag; `cli_dev` is the `--dev` device override (else `/dev/oxidefs`).
pub fn init(cli_driver: Option<&str>, cli_dev: Option<&str>) -> Result<()> {
    let engine_mode = std::env::var_os("OFS_ROOT").is_some();
    let spec = cli_driver
        .map(|s| s.to_lowercase())
        .or_else(|| std::env::var("OFS_DRIVER").ok().map(|s| s.to_lowercase()));
    let spec = match spec.as_deref() {
        Some("fuse") | Some("fuse_full") | Some("kernel") | Some("freebsd") => spec,
        _ if engine_mode => Some("fuse".to_string()),
        other => other.map(str::to_string),
    };
    let driver = resolve_driver(spec.as_deref()).map_err(|e| anyhow::anyhow!("{e}"))?;
    let _ = DRIVER.set(driver);
    let dev = cli_dev
        .map(str::to_string)
        .unwrap_or_else(|| OXIDEFS_DEV.to_string());
    let _ = KERNEL_DEV.set(dev);
    Ok(())
}

/// The resolved driver, if `init` has run and the spec resolved.
pub fn driver() -> Option<Driver> {
    DRIVER.get().copied()
}

/// True when the control plane is routed through the in-kernel module.
/// True when the control plane is routed through an in-kernel oxidefs
/// module (the Linux `Driver::Kernel` or the FreeBSD `Driver::FreeBSD`
/// cdev — both speak the same `/dev/oxidefs` ioctl protocol).
pub fn driver_is_kernel() -> bool {
    matches!(driver(), Some(Driver::Kernel) | Some(Driver::FreeBSD))
}

/// The kernel device path (`--dev` override, else `/dev/oxidefs`).
pub fn kernel_dev() -> &'static str {
    KERNEL_DEV.get().map(String::as_str).unwrap_or(OXIDEFS_DEV)
}

/// M3 kernel dispatch: route one control-plane command through
/// `/dev/oxidefs` (the existing ioctl surface) and render the reply.
///
/// `src` is the command payload (the `path` / `size` / `force` / `origin`
/// nvlist the kernel handler reads); `None` for name-only commands.
///
/// Exit-code contract (the harness classifies on it):
/// - **0** — the engine ran (a live dataset op, or a rendered read reply);
/// - **99** — the kernel reports "not yet implemented" (`ENOTSUP` /
///   `ENOSYS` / `ENOTTY`) → the harness records **SKIP** (the scope gap is
///   reported, not hidden);
/// - **1** — a real failure (missing dataset, `EBUSY`, `EIO`, …) → the
///   harness records **FAIL**.
pub fn dispatch_via_kernel(
    cmd: IocCmd,
    name: &str,
    src: Option<&Nvlist>,
    json: bool,
) -> Result<()> {
    let dst = dispatch_via_kernel_reply(cmd, name, src);
    if json {
        let out = serde_json::json!({
            "command": cmd.to_string(),
            "cmd_num": format!("0x{:06x}", cmd.to_u32()),
            "device": kernel_dev(),
            "result": nvlist_to_json(dst.as_ref()),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else if let Some(dst) = dst {
        render_nvlist(&dst, 0);
    }
    Ok(())
}

/// Perform the kernel ioctl for `cmd`, applying the exit-code contract
/// (**99** = `ENOTSUP`/`ENOSYS`/`ENOTTY` → harness **SKIP**; **1** = a real
/// failure → harness **FAIL**), and return the decoded reply nvlist — for
/// the verbs that render their reply in a C-parity shape rather than the
/// generic `key: value` form.
pub fn dispatch_via_kernel_reply(cmd: IocCmd, name: &str, src: Option<&Nvlist>) -> Option<Nvlist> {
    let dev = kernel_dev();
    // Pack the payload (native wire format the kernel's `src_nvlist()`
    // decodes). The `Vec` outlives the ioctl call, so its pointer stays valid.
    let src_bytes = src.map(Nvlist::pack);
    // Reply buffer: 16 MiB, matching the kernel's `MAX_NVLIST_SRC_SIZE`
    // cap (raised from 1 MiB for the G-5 data plane — a `fs read` of a
    // 4 MiB file packs a 4 MiB reply nvlist, which overflows the old
    // 256 KiB buffer and the kernel's old 1 MiB cap). The buffer is
    // allocated once per ioctl (heap, process context — legal) and freed
    // when `ioctl_call_on_with_src` returns.
    match ioctl_call_on_with_src(dev, name, cmd, src_bytes.as_deref(), 16 * 1024 * 1024) {
        Ok((dst, cookie, _zc)) => {
            if cookie != 0 {
                // In-band engine errno (the adapter sets `zc_cookie` on
                // failure even when the syscall itself returned cleanly).
                if is_unsupported_errno(Some(cookie as i32)) {
                    eprintln!(
                        "ofs: {cmd}: not yet implemented on the kernel driver (errno {cookie})"
                    );
                    std::process::exit(99);
                }
                eprintln!("ofs: {cmd} via {dev} failed (errno {cookie})");
                std::process::exit(1);
            }
            dst
        }
        Err(e) => {
            if is_unsupported_errno(e.errno()) {
                eprintln!(
                    "ofs: {cmd}: not yet implemented on the kernel driver (errno {})",
                    e.errno().unwrap_or(-1)
                );
                std::process::exit(99);
            }
            eprintln!("ofs: {cmd} via {dev} failed: {e}");
            std::process::exit(1);
        }
    }
}

/// The kernel driver cannot serve this CLI form (a `hold` / `release` /
/// `promote` — no `IocCmd` at all —, a resume `send -t`, a recursive
/// `snapshot -r`, a deferred `destroy -d`, …): report the same exit code
/// (99) as a kernel-side `ENOTSUP` so the harness classifies the op
/// **SKIP** rather than FAIL.
pub fn kernel_unsupported(verb: &str) -> ! {
    eprintln!("ofs: {verb}: not yet implemented on the kernel driver");
    std::process::exit(99);
}

/// Render a reply nvlist as indented `key: value` lines (the human path for
/// the kernel driver's read verbs).
fn render_nvlist(nvl: &Nvlist, depth: usize) {
    for (k, v) in nvl.iter() {
        let pad = "  ".repeat(depth);
        match v {
            NvpairValue::String(s) => println!("{pad}{k}: {s}"),
            NvpairValue::Bool(b) => println!("{pad}{k}: {b}"),
            NvpairValue::U64(u) => println!("{pad}{k}: {u}"),
            NvpairValue::I64(i) => println!("{pad}{k}: {i}"),
            NvpairValue::StringArray(a) => println!("{pad}{k}: [{}]", a.join(", ")),
            NvpairValue::U64Array(a) => println!(
                "{pad}{k}: [{}]",
                a.iter().map(u64::to_string).collect::<Vec<_>>().join(", ")
            ),
            NvpairValue::Nvlist(n) => {
                println!("{pad}{k}:");
                render_nvlist(n, depth + 1);
            }
            NvpairValue::NvlistArray(a) => {
                println!("{pad}{k}: [{} items]", a.len());
                for n in a {
                    render_nvlist(n, depth + 1);
                }
            }
            other => println!("{pad}{k}: <{:?}>", other),
        }
    }
}

/// Convert a reply nvlist to JSON (the `-j` path for the kernel driver's
/// read verbs).
fn nvlist_to_json(nvl: Option<&Nvlist>) -> serde_json::Value {
    let Some(nvl) = nvl else {
        return serde_json::Value::Null;
    };
    let mut map = serde_json::Map::new();
    for (k, v) in nvl.iter() {
        map.insert(k.to_string(), nvpair_to_json(v));
    }
    serde_json::Value::Object(map)
}

fn nvpair_to_json(v: &NvpairValue) -> serde_json::Value {
    use serde_json::json;
    match v {
        NvpairValue::String(s) => json!(s),
        NvpairValue::Bool(b) => json!(b),
        NvpairValue::U64(u) => json!(u),
        NvpairValue::I64(i) => json!(i),
        NvpairValue::StringArray(a) => json!(a),
        NvpairValue::U64Array(a) => json!(a),
        NvpairValue::Nvlist(n) => nvlist_to_json(Some(n)),
        NvpairValue::NvlistArray(a) => json!(a
            .iter()
            .map(|n| nvlist_to_json(Some(n)))
            .collect::<Vec<_>>()),
        other => json!(format!("<{:?}>", other)),
    }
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

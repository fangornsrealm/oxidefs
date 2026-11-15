//! `ofs create` — create a filesystem (or a zvol with `--volume --size`).
//!
//! Wire-parity mode emits a [`CommandDescriptor`] (or routes through the FUSE
//! backend with `--mount`); engine mode (`OFS_ROOT` set) creates the dataset
//! in the real pool via the Layer-8/9 engine.  C `zfs create` is silent on
//! success.

use anyhow::{anyhow, bail, Result};
use oxidefs_core::dataset::DatasetType;
use oxidefs_core::format::zfs_nicenum;
use oxidefs_core::Txg;
use oxidefs_ioctl::{IocCmd, ZFS_IOC_CREATE};

use crate::common::{
    dispatch_via_fuse, engine_mode, parse_volume_size, validate_dataset_name, CommandDescriptor,
};
use oxidefs_server::engine::{from_hex, ZioCrypt, WRAPPING_KEY_LEN, ZIO_CRYPT_ON_VALUE};

/// Resolve the `encryption=<cipher>` create property to its cipher + the
/// raw root key. C `zfs create -o encryption=on` resolves to the pool
/// default cipher (`ZIO_CRYPT_ON_VALUE` = `aes-256-gcm`); the other
/// accepted values are the six AES ciphers. The raw root key arrives via
/// the `OFS_DATASET_KEY` environment variable (hex-encoded, exactly the
/// 32-byte `WRAPPING_KEY_LEN` wrapping key regardless of the dataset
/// cipher — the AES core is always AES-256) — the MVP's key delivery, a
/// documented divergence from C's interactive `keylocation=prompt`.
fn encryption_root_key(name: &str, cipher_name: &str) -> Result<(ZioCrypt, Vec<u8>)> {
    let cipher = match ZioCrypt::from_name(cipher_name) {
        Some(ZioCrypt::On) => ZIO_CRYPT_ON_VALUE,
        Some(c) if c.key_len() > 0 => c,
        _ => {
            bail!("cannot create '{name}': invalid value '{cipher_name}' for property 'encryption'")
        }
    };
    let hex = std::env::var("OFS_DATASET_KEY")
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            anyhow!(
                "cannot create '{name}': no key supplied for encryption {cipher} (set OFS_DATASET_KEY to the hex root key)"
            )
        })?;
    let key = from_hex(&hex)
        .map_err(|e| anyhow!("cannot create '{name}': OFS_DATASET_KEY is not valid hex: {e}"))?;
    if key.len() != WRAPPING_KEY_LEN {
        bail!(
            "cannot create '{name}': OFS_DATASET_KEY must be {} hex chars (a {}-byte root key — the AES-256 wrapping key, independent of the dataset cipher) for encryption {cipher}",
            WRAPPING_KEY_LEN * 2,
            WRAPPING_KEY_LEN
        );
    }
    Ok((cipher, key))
}

/// Arguments for the `ofs create` command handler.
#[derive(Debug)]
pub struct CreateArgs<'a> {
    pub name: &'a str,
    pub volume: bool,
    pub size: Option<&'a str>,
    pub no_mount: bool,
    pub force: bool,
    pub properties: &'a [String],
    pub json: bool,
    pub mount: Option<&'a str>,
}

/// Parse `KEY=VALUE` property pairs.
fn parse_properties(pairs: &[String]) -> Result<Vec<(String, String)>> {
    let mut out = Vec::with_capacity(pairs.len());
    for kv in pairs {
        let (k, v) = kv
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("invalid --prop '{kv}' (expected KEY=VALUE)"))?;
        out.push((k.to_string(), v.to_string()));
    }
    Ok(out)
}

/// `ofs create <name> [--volume --size <sz>] [--no-mount] [--force]
/// [--prop KEY=VALUE ...]`.
pub fn run(args: CreateArgs<'_>) -> Result<()> {
    let CreateArgs {
        name,
        volume,
        size,
        no_mount,
        force,
        properties,
        json,
        mount,
    } = args;
    if name.is_empty() {
        bail!("dataset name must not be empty");
    }
    validate_dataset_name(name)?;

    let typ = if volume {
        if size.is_none() {
            bail!("--size is required when creating a volume with --volume");
        }
        DatasetType::Volume
    } else {
        DatasetType::Filesystem
    };

    let size_bytes = size.map(parse_volume_size).transpose()?;
    let props = parse_properties(properties)?;
    // C `zfs create -o encryption=<cipher>`: the encrypted path (a fresh
    // wrapped key bundle under the `OFS_DATASET_KEY` root key).
    let encryption = props
        .iter()
        .find(|(k, _)| k == "encryption")
        .map(|(_, v)| v.clone());

    let payload = serde_json::json!({
        "name": name,
        "type": typ,
        "size_bytes": size_bytes,
        "no_mount": no_mount,
        "force": force,
        "properties": props,
    });

    let desc = CommandDescriptor {
        command: IocCmd::Create.to_string(),
        cmd_num: ZFS_IOC_CREATE,
        payload,
    };

    if let Some(_mp) = mount {
        return dispatch_via_fuse(IocCmd::Create, &desc, json);
    }

    // Engine path (C `zfs create` — silent on success): active when
    // `OFS_ROOT` names the engine root.  The dataset is created inside the
    // named pool (C `zfs create tank/data` / `zfs create -V -s <size>`).
    if engine_mode() {
        let root = oxidefs_server::engine::default_root();
        let pool_name = name.split('/').next().unwrap_or(name);
        // C-compatible SPA pools (spa_pools.json) route through the
        // Spa/DslPool path (the K8a importable layout) rather than the
        // separate-vdev engine — `opool create <name> <vdev>` registers
        // here, so `ofs create <pool>/<name>` must see it.
        if oxidefs_server::spa_engine::spa_pool_registered(&root, pool_name) {
            let rel = name.strip_prefix(&format!("{pool_name}/")).unwrap_or(name);
            let mut pool = match oxidefs_server::spa_engine::SpaPool::open(&root, pool_name) {
                Ok(pool) => pool,
                Err(e) => {
                    eprintln!(
                        "{}",
                        oxidefs_server::engine::error_message("create", name, &e)
                    );
                    std::process::exit(1);
                }
            };
            let res = if let Some(cipher_name) = &encryption {
                let (cipher, key) = encryption_root_key(name, cipher_name)?;
                pool.spa.create_dataset_crypt(
                    rel,
                    cipher,
                    &key,
                    &oxidefs_server::spa_engine::RealTime,
                )
            } else {
                pool.spa
                    .create_dataset(rel, &oxidefs_server::spa_engine::RealTime)
            };
            if let Err(e) = res {
                eprintln!(
                    "{}",
                    oxidefs_server::engine::error_message("create", name, &e)
                );
                std::process::exit(1);
            }
            // Commit the mutation (K4): the txg sync wires the child's
            // `ds_bp`, re-packs the C-visible MOS, and rewrites the labels —
            // without it the dataset only exists in the custom layout and
            // a C `zpool import` reads stale (or clobbered) MOS state.
            if let Err(e) = pool.sync() {
                eprintln!(
                    "{}",
                    oxidefs_server::engine::error_message("create", name, &e)
                );
                std::process::exit(1);
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&desc)?);
            }
            return Ok(());
        }
        let mut pool = match oxidefs_server::engine::Pool::open(&root, pool_name, Txg::MINIMUM) {
            Ok(pool) => pool,
            Err(e) => {
                eprintln!(
                    "{}",
                    oxidefs_server::engine::error_message("create", name, &e)
                );
                std::process::exit(1);
            }
        };
        // `create_dataset` / `create_volume` take the name relative to the
        // pool (they prepend the pool name themselves); the caller's name
        // is kept for the error wording.
        let rel = name.strip_prefix(&format!("{pool_name}/")).unwrap_or(name);
        let res = if volume {
            let size = size_bytes.expect("--volume requires --size (validated above)");
            // C ZFS: `volblocksize` is a power of two ≤ `volsize` (default 4 KiB).
            let mut volblocksize = oxidefs_server::engine::Pool::default_volblocksize();
            while volblocksize > size {
                volblocksize >>= 1;
            }
            pool.create_volume(rel, size, volblocksize, Txg::MINIMUM)
                .map(|_| ())
        } else {
            pool.create_dataset(rel, Txg::MINIMUM)
        };
        match res {
            Ok(()) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&desc)?);
                }
                // C `zfs create`: silent on success.
                return Ok(());
            }
            Err(e) => {
                eprintln!(
                    "{}",
                    oxidefs_server::engine::error_message("create", name, &e)
                );
                std::process::exit(1);
            }
        }
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&desc)?);
    } else {
        let kind = if volume { "volume" } else { "filesystem" };
        println!("{name} will be created as a {kind}");
        if let Some(sz) = size_bytes {
            println!("  size:     {}", zfs_nicenum(sz));
        }
        println!("  no_mount: {}", if no_mount { "yes" } else { "no" });
        println!("  force:    {}", if force { "yes" } else { "no" });
        for (k, v) in &props {
            println!("  property: {k}={v}");
        }
        println!("  command:  {} (0x{:06x})", IocCmd::Create, ZFS_IOC_CREATE);
    }
    Ok(())
}

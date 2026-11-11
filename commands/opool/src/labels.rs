//! `opool labels` (C `zpool labels`): dump a pool's vdev label contents for
//! debugging.
//!
//! A read-only, registry-free diagnostic — the labels are read straight off
//! the device file(s), so the command works without a live pool. For each
//! device it reports every label's config nvlist (the `vdev_phys`
//! `vp_nvlist`) and the valid uberblocks in its uberblock ring, which is
//! exactly what C `zpool labels` surfaces when triaging a damaged or
//! mismatched pool.

use std::path::Path;

use anyhow::Result;
use oxidefs_server::spa_engine::{device_labels, LabelInfo, Uberblock};
use oxidefs_server::{Nvlist, NvpairValue};

use crate::common::usage_error;

/// `opool labels <pool> <device> [device…]` (C `zpool labels pool device…`).
///
/// Each device is opened read-only and its four labels are dumped; the pool
/// name is used only for the C-parity header. A device that cannot be opened
/// is reported on stderr and the command exits non-zero (a diagnostic tool
/// failing to read a label is an error, unlike `tryimport`'s lenient scan).
pub(crate) fn cmd_labels(name: &str, devices: &[String], json: bool) -> Result<()> {
    if devices.is_empty() {
        let _ = name;
        usage_error(
            "opool labels: at least one device path is required",
            &["usage: opool labels <pool> <device> [device…]"],
        );
    }
    if json {
        let mut out = serde_json::Map::new();
        out.insert(
            "pool".to_string(),
            serde_json::Value::String(name.to_string()),
        );
        for device in devices {
            let labels = device_labels(Path::new(device))
                .map_err(|e| anyhow::anyhow!("cannot read labels of '{device}': {e}"))?;
            out.insert(
                device.clone(),
                serde_json::Value::Array(labels.iter().map(render_label_json).collect()),
            );
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::Value::Object(out))?
        );
        return Ok(());
    }

    println!("  Labels for {name}:");
    for device in devices {
        let labels = device_labels(Path::new(device))
            .map_err(|e| anyhow::anyhow!("cannot read labels of '{device}': {e}"))?;
        render_device_labels(device, &labels);
    }
    Ok(())
}

/// Render one device's labels in the C `zpool labels` diagnostic layout.
fn render_device_labels(device: &str, labels: &[LabelInfo]) {
    println!("    device: {device}");
    for label in labels {
        println!("      label {}:", label.index);
        if let Some(config) = &label.config {
            render_nvlist("        ", config);
        } else {
            println!("        config:  <none>");
        }
        if label.uberblocks.is_empty() {
            println!("        uberblock: <none>");
        } else {
            for (i, ub) in label.uberblocks.iter().enumerate() {
                println!("        uberblock[{i}]:");
                println!("          magic:      0x{:08x}", ub.ub_magic);
                println!("          version:    {}", ub.ub_version);
                println!("          txg:        {}", ub.ub_txg);
                println!("          guid_sum:   0x{:016x}", ub.ub_guid_sum);
                println!("          timestamp:  {}", ub.ub_timestamp);
            }
        }
    }
}

/// Render a config nvlist's fields under `indent` (nested nvlists are expanded
/// recursively — the `vdev_tree` is the tree C's import matcher walks).
fn render_nvlist(indent: &str, nv: &Nvlist) {
    println!("{indent}config:");
    for (key, value) in nv.iter() {
        match value {
            NvpairValue::String(s) => println!("{indent}  {key}:  {s}"),
            NvpairValue::U64(v) => println!("{indent}  {key}:  {v}"),
            NvpairValue::I64(v) => println!("{indent}  {key}:  {v}"),
            NvpairValue::Bool(b) => println!("{indent}  {key}:  {b}"),
            NvpairValue::BoolValue(b) => println!("{indent}  {key}:  {b}"),
            NvpairValue::Nvlist(nested) => {
                println!("{indent}  {key}:");
                render_nvlist(&format!("{indent}  "), nested);
            }
            NvpairValue::NvlistArray(nested) => {
                for n in nested {
                    println!("{indent}  {key}:");
                    render_nvlist(&format!("{indent}    "), n);
                }
            }
            _ => println!("{indent}  {key}:  <data>"),
        }
    }
}

/// JSON form of one parsed label (config nvlist + valid uberblocks).
fn render_label_json(label: &LabelInfo) -> serde_json::Value {
    serde_json::json!({
        "index": label.index,
        "config": label.config.as_ref().map(config_json),
        "uberblocks": label.uberblocks.iter().map(uberblock_json).collect::<Vec<_>>(),
    })
}

fn config_json(nv: &Nvlist) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for (key, value) in nv.iter() {
        map.insert(key.to_string(), value_json(value));
    }
    serde_json::Value::Object(map)
}

fn value_json(value: &NvpairValue) -> serde_json::Value {
    match value {
        NvpairValue::String(s) => serde_json::Value::String(s.clone()),
        NvpairValue::U64(v) => serde_json::json!(*v),
        NvpairValue::I64(v) => serde_json::json!(*v),
        NvpairValue::Bool(b) => serde_json::json!(*b),
        NvpairValue::BoolValue(b) => serde_json::json!(*b),
        NvpairValue::Nvlist(nested) => config_json(nested),
        NvpairValue::NvlistArray(nested) => {
            serde_json::json!(nested.iter().map(config_json).collect::<Vec<_>>())
        }
        _ => serde_json::json!(null),
    }
}

fn uberblock_json(ub: &Uberblock) -> serde_json::Value {
    serde_json::json!({
        "magic": format!("0x{:08x}", ub.ub_magic),
        "version": ub.ub_version,
        "txg": ub.ub_txg,
        "guid_sum": format!("0x{:016x}", ub.ub_guid_sum),
        "timestamp": ub.ub_timestamp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uberblock_json_shape() {
        let mut ub = Uberblock::new();
        ub.update(5, 4242, 1_700_000_000, 0, false);
        let v = uberblock_json(&ub);
        assert_eq!(v["txg"], 5);
        assert_eq!(v["guid_sum"], "0x0000000000001092");
        assert!(v["magic"].as_str().unwrap().starts_with("0x"));
    }

    /// The render path reports a valid label's config + uberblock and an
    /// empty label's absence, without panicking (a pure formatting smoke
    /// test — the on-disk read is covered in `oxidefs-zfs`).
    #[test]
    fn render_device_labels_smoke() {
        let mut config = Nvlist::new();
        config.set_string("name", "tank");
        config.set_u64("txg", 11);
        let mut ub = Uberblock::new();
        ub.update(11, 777, 1_700_000_000, 0, false);
        let labels = vec![
            LabelInfo {
                index: 0,
                config: Some(config),
                uberblocks: vec![ub],
            },
            LabelInfo {
                index: 1,
                config: None,
                uberblocks: vec![],
            },
        ];
        // Must not panic; a real device path is only exercised by the
        // binary-level test in `tests/`.
        render_device_labels("/dev/tank0", &labels);
    }
}

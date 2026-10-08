//! `opool version` (C `zpool version`): CLI-only, no ioctl.

use anyhow::Result;

/// `opool version` (C `zpool version`): CLI-only, no ioctl.
pub(crate) fn cmd_version(json: bool, mount: Option<&str>) -> Result<()> {
    let _ = mount; // no wire path (CLI-only)
    let version = env!("CARGO_PKG_VERSION");
    if json {
        println!(
            "{}",
            serde_json::json!({ "opool": version, "zfs_module": "2.4.4" })
        );
    } else {
        println!("opool-{version} (OxideFS)");
        println!("  zfs module: 2.4.4");
    }
    Ok(())
}

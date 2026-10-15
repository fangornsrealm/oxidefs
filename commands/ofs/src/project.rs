//! `ofs project -s/-g` (D10) — set/get a file's project id (C `zfs project`
//! / the `security.zfs.projectid` xattr) over a ZPL dataset vdev under the
//! engine root.  Routes the engine `Zfs` to the zfsfs `set_projid`/
//! `get_projid` (P1.7 projid slice 1).

use anyhow::{bail, Result};
use oxidefs_core::{Error, Txg};

use crate::common::engine_mode;
use crate::fs::fs_error_detail;

/// The fixed txg for ZPL I/O (matches the `ofs fs` surface).
const TXG: Txg = Txg::MINIMUM;

/// Split a `<dataset>/<file>` path into (dataset, file) at the LAST slash:
/// the dataset is everything before the final component (it may itself be
/// multi-level, e.g. `tank/data`), and the file is the final component.
pub fn split_dataset_file(path: &str) -> Result<(&str, &str)> {
    let p = path.trim_start_matches('/').trim_end_matches('/');
    p.rsplit_once('/')
        .map(|(dataset, file)| (dataset, file))
        .ok_or_else(|| {
            anyhow::anyhow!("expected '<dataset>/<file>' (e.g. tank/data/file), got '{path}'")
        })
}

/// `ofs project -s/-g` (engine mode).  The D10 project-id surface over a ZPL
/// dataset vdev: `-s <path> <id>` sets it (silent on success), `-g <path>`
/// prints the current value (`0` when unset, C `ZFS_DEFAULT_PROJID`).
pub fn run(set: bool, get: bool, path: &str, id: Option<u64>) -> Result<()> {
    if !engine_mode() {
        eprintln!("ofs: project I/O is available in engine mode (set OFS_ROOT to the engine root)");
        std::process::exit(1);
    }
    if set == get {
        bail!("project: exactly one of -s/--set or -g/--get is required");
    }
    if set {
        if id.is_none() {
            bail!("project -s: a project id (a non-negative integer) is required");
        }
    } else if id.is_some() {
        bail!("project -g: does not take a project id");
    }
    let (dataset, file) = split_dataset_file(path)?;
    let mut zfs = project_mount(dataset);
    let zoid = oxidefs_server::engine::resolve_path(&zfs, file, TXG)
        .unwrap_or_else(|e| project_die(path, &e));
    if get {
        let value = zfs
            .get_projid(zoid, TXG)
            .unwrap_or_else(|e| project_die(path, &e));
        println!("{value}");
    } else {
        let value = id.expect("validated above");
        zfs.set_projid(zoid, value, TXG)
            .unwrap_or_else(|e| project_die(path, &e));
        // C `zfs project -s`: silent on success.
    }
    Ok(())
}

/// Open a ZPL dataset by name under the engine root (C `zfs_mount`), failing
/// with the OpenZFS wording (rc 1) when it is missing.
fn project_mount(dataset: &str) -> oxidefs_server::engine::Zfs {
    let root = oxidefs_server::engine::default_root();
    match oxidefs_server::engine::zpl_mount(&root, dataset, TXG) {
        Ok(zfs) => zfs,
        Err(e) => {
            eprintln!(
                "{}",
                oxidefs_server::engine::error_message("open", dataset, &e)
            );
            std::process::exit(1);
        }
    }
}

/// Emit the `cannot project '<path>': <detail>` line (rc 1).
fn project_die(path: &str, e: &Error) -> ! {
    eprintln!("cannot project '{path}': {}", fs_error_detail(e));
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_dataset_file_splits_at_last_slash() {
        let cases = [
            ("tank/data/file", ("tank/data", "file")),
            ("/tank/data/file", ("tank/data", "file")),
            ("tank/data/file/", ("tank/data", "file")),
            ("tank/file", ("tank", "file")),
        ];
        for (input, (want_ds, want_file)) in cases {
            let (ds, file) = split_dataset_file(input).expect("splits");
            assert_eq!((ds, file), (want_ds, want_file));
        }
        // A bare dataset (no file component) is rejected.
        assert!(split_dataset_file("tank").is_err());
    }
}

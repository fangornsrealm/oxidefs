//! Read-only dump of each leg's label: the top node's per-top metaslab
//! surface (`metaslab_array` / `metaslab_shift` / `nonallocating`), using
//! OX's own label reader (`vdev_label_read_best_config`).
//!
//! One-off z2ox W1 pre-check: for a C-built multi-top pool, **every** top must
//! carry its own *real* metaslab surface (non-zero `metaslab_shift`, and no
//! `nonallocating`), because C's `zpool add` made each top a real allocating
//! top. If OX's re-emission has flattened an added top to the config-only
//! shape (`metaslab_shift:0` + `nonallocating:1`), the C re-import would
//! wedge in `metaslab_sync` — abort before risking it.

use oxidefs_kernel::FileBlockIo;
use oxidefs_zfs::vdev::label::vdev_label_read_best_config;
use std::path::Path;

/// The vdev label block size (matches `oxidefs_server::spa_engine::BLOCK_SIZE`).
const BLOCK_SIZE: usize = 512;

fn device_size(path: &Path) -> std::io::Result<u64> {
    Ok(std::fs::metadata(path)?.len() as u64)
}

fn dump(path: &Path) {
    let io = match FileBlockIo::open_ro(path, BLOCK_SIZE) {
        Ok(io) => io,
        Err(e) => {
            eprintln!("{}: open failed: {e}", path.display());
            return;
        }
    };
    let psize = match device_size(path) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{}: size failed: {e}", path.display());
            return;
        }
    };
    let config = match vdev_label_read_best_config(&io, psize) {
        Ok(Some(c)) => c,
        Ok(None) => {
            eprintln!("{}: no valid label config", path.display());
            return;
        }
        Err(e) => {
            eprintln!("{}: read failed: {e}", path.display());
            return;
        }
    };

    let top_guid = config.get_u64("top_guid");
    let vdev_children = config.get_u64("vdev_children");
    match config.get_nvlist("vdev_tree") {
        Some(top) => {
            println!(
                "{} :: top_guid={top_guid:?} vdev_children={vdev_children:?} | top(type={:?}) metaslab_array={:?} metaslab_shift={:?} nonallocating={:?}",
                path.display(),
                top.get_string("type"),
                top.get_u64("metaslab_array"),
                top.get_u64("metaslab_shift"),
                top.get_u64("nonallocating"),
            );
        }
        None => {
            eprintln!(
                "{}: config has no vdev_tree (top_guid={top_guid:?})",
                path.display()
            );
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        eprintln!("usage: dump_label_surface <leg>...");
        std::process::exit(2);
    }
    for a in &args {
        dump(Path::new(a));
    }
}

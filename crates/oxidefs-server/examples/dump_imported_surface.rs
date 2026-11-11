//! Import a pool over the given legs and dump the imported `Vdev` table's
//! per-top W1 metaslab surface (`noalloc` / `ms_array` / `ms_shift`).
//!
//! This proves OX's **import** preserved each top's *real* state from the C
//! labels, so the W1 writer (`node_config`, which branches on `vd.noalloc`)
//! would re-emit each top faithfully. For a C-built multi-top pool every top
//! must import as `noalloc=false` with its own `ms_array`/`ms_shift`; if OX
//! had flattened an added top to a config-only one, its `noalloc` would read
//! `true` here. (This decouples the W1 *writer* proof from the separate
//! `dsl.sync` export panic, E1, which happens on a different code path.)

use oxidefs_kernel::sync::Arc;
use oxidefs_kernel::{BlockIo, FileBlockIo};
use oxidefs_zfs::Spa;
use std::path::Path;

/// The vdev label block size (matches `oxidefs_server::spa_engine::BLOCK_SIZE`).
const BLOCK_SIZE: usize = 512;

fn device_size(path: &Path) -> std::io::Result<u64> {
    Ok(std::fs::metadata(path)?.len() as u64)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!("usage: dump_imported_surface <leg0> <leg1> ...");
        std::process::exit(2);
    }

    let mut leaves: Vec<(String, Arc<dyn BlockIo>, u64)> = Vec::new();
    for a in &args {
        let path = Path::new(a);
        let io = match FileBlockIo::open_ro(path, BLOCK_SIZE) {
            Ok(io) => io,
            Err(e) => {
                eprintln!("{a}: open failed: {e}");
                std::process::exit(1);
            }
        };
        let psize = match device_size(path) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("{a}: size failed: {e}");
                std::process::exit(1);
            }
        };
        let dev = Arc::from_concrete(Arc::new(io));
        leaves.push((a.clone(), dev, psize));
    }

    let spa = match Spa::import(
        leaves,
        oxidefs_kernel::entropy_arc(oxidefs_kernel::StdEntropy),
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("import failed: {e:?}");
            std::process::exit(1);
        }
    };

    println!(
        "imported {} vdevs (root first, then tops in pre-order):",
        spa.vdevs.len()
    );
    for (i, vd) in spa.vdevs.iter().enumerate() {
        println!(
            "  [{i}] kind={:7} guid={:<20} children={:2} | noalloc={noalloc} ms_array={ms_array:?} ms_shift={ms_shift:?}",
            vd.kind.name(),
            vd.guid,
            vd.children.len(),
            noalloc = vd.noalloc,
            ms_array = vd.ms_array,
            ms_shift = vd.ms_shift,
        );
    }
}

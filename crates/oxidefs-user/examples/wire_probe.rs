//! Wire-shape probe for `zfs get` / property parity work.
//!
//! Dumps the raw wire-side shape of a dataset's property data as seen
//! through this project's own decode path — the `OBJSET_STATS` `props`
//! nvlist (flat `value` + `source` pairs) and the `OBJSET_ZPLPROPS`
//! nvlist — plus the decoded `objset_stats` scalar fields. Built to be
//! run against a **live** OpenZFS pool (the `oxidefs-user` crate talks
//! to the kernel module through `/dev/zfs`), so it shows exactly what
//! the C oracle emits for a dataset's properties without any engine
//! involvement.
//!
//! When to use it: any future property-surface parity work where the
//! exact wire shape or value/source encoding matters — the remaining
//! K4 D06 pieces (`ofs inherit`, `com.sun.*` user properties), `-S`
//! set-to-received (K6), D08 delegation entries, D10 quota
//! properties, or K8/K9 wire work. Capture the output with a known
//! fixture state and diff it against the engine's `Pool::get_properties`
//! rows, the same way `commands/ofs/tests/get_full.rs` pins C's CLI
//! output.
//!
//! Run (requires a live pool + dataset, e.g. `tank/data`):
//!
//! ```sh
//! cargo run -p oxidefs-user --example wire_probe <dataset>
//! ```

use oxidefs_nvpair::{Nvlist, NvpairValue};

fn dump(indent: &str, name: &str, nl: &Nvlist) {
    for (k, v) in nl.iter() {
        match v {
            NvpairValue::Nvlist(inner) => {
                println!("{indent}{name}.{k} = nvlist");
                dump(indent, &format!("{name}.{k}"), inner);
                println!("{indent}{name}.{k} = END");
            }
            other => {
                println!("{indent}{name}.{k} = {other:?}");
            }
        }
    }
}

fn main() {
    let name = std::env::args().nth(1).unwrap_or_else(|| "pb".to_string());
    let di = oxidefs_user::dataset_info(&name).expect("dataset_info");
    println!("name = {}", di.name);
    let s = &di.objset_stats;
    println!(
        "objset_stats: num_clones={} creation_txg={} guid={} type={} is_snap={} inconsistent={} redacted={} origin={:?} flags={}",
        s.dds_num_clones,
        s.dds_creation_txg,
        s.dds_guid,
        s.dds_type,
        s.dds_is_snapshot,
        s.dds_inconsistent,
        s.dds_redacted,
        s.dds_origin,
        s.dds_flags
    );
    if let Some(props) = &di.props {
        println!("== OBJSET_STATS props ({}) ==", props.iter().count());
        dump("", "props", props);
    } else {
        println!("props = None");
    }
    let (zpl, cookie, _zc) =
        oxidefs_user::ioctl_call(&name, oxidefs_user::IocCmd::ObjsetZplProps, 262144)
            .expect("ObjsetZplProps");
    println!("== ZPLPROPS cookie={cookie} ==");
    if let Some(nl) = zpl {
        dump("", "zpl", &nl);
    }
}

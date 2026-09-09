//! Live wire-path probe: dumps the raw nvlists returned by the kernel.
//!
//! Usage: `cargo run -p oxidefs-user --example probe [pool]`

use oxidefs_nvpair::NvpairValue;
use oxidefs_user::ioctl::{dataset_info, dataset_list, pool_get_props, pool_names, pool_stats};

fn dump_nvl(nvl: &oxidefs_user::Nvlist, indent: usize) {
    let pad = "  ".repeat(indent);
    for (name, value) in nvl.iter() {
        match value {
            NvpairValue::Bool(b) => println!("{pad}{name} = bool({b})"),
            NvpairValue::BoolValue(b) => println!("{pad}{name} = bool_value({b})"),
            NvpairValue::Byte(v) => println!("{pad}{name} = byte({v})"),
            NvpairValue::I8(v) => println!("{pad}{name} = i8({v})"),
            NvpairValue::U8(v) => println!("{pad}{name} = u8({v})"),
            NvpairValue::I16(v) => println!("{pad}{name} = i16({v})"),
            NvpairValue::U16(v) => println!("{pad}{name} = u16({v})"),
            NvpairValue::I32(v) => println!("{pad}{name} = i32({v})"),
            NvpairValue::U32(v) => println!("{pad}{name} = u32({v})"),
            NvpairValue::I64(v) => println!("{pad}{name} = i64({v})"),
            NvpairValue::U64(v) => println!("{pad}{name} = u64({v})"),
            NvpairValue::Htime(v) => println!("{pad}{name} = htime({v})"),
            NvpairValue::F64(v) => println!("{pad}{name} = f64({v})"),
            NvpairValue::String(s) => println!("{pad}{name} = \"{s}\""),
            NvpairValue::Data(d) => {
                println!("{pad}{name} = data({} bytes)", d.len())
            }
            NvpairValue::BoolArray(a) => println!("{pad}{name} = bool_array({a:?})"),
            NvpairValue::I8Array(a) => println!("{pad}{name} = i8_array({a:?})"),
            NvpairValue::U8Array(a) => println!("{pad}{name} = u8_array({a:?})"),
            NvpairValue::I16Array(a) => println!("{pad}{name} = i16_array({a:?})"),
            NvpairValue::U16Array(a) => println!("{pad}{name} = u16_array({a:?})"),
            NvpairValue::I32Array(a) => println!("{pad}{name} = i32_array({a:?})"),
            NvpairValue::U32Array(a) => println!("{pad}{name} = u32_array({a:?})"),
            NvpairValue::I64Array(a) => println!("{pad}{name} = i64_array({a:?})"),
            NvpairValue::U64Array(a) => println!("{pad}{name} = u64_array({a:?})"),
            NvpairValue::StringArray(a) => println!("{pad}{name} = string_array({a:?})"),
            NvpairValue::Nvlist(inner) => {
                println!("{pad}{name} = nvlist {{");
                dump_nvl(inner, indent + 1);
                println!("{pad}}}");
            }
            NvpairValue::NvlistArray(arr) => {
                println!("{pad}{name} = nvlist_array[{}]:", arr.len());
                for (i, inner) in arr.iter().enumerate() {
                    println!("{pad}  [{i}] {{");
                    dump_nvl(inner, indent + 2);
                    println!("{pad}  }}");
                }
            }
        }
    }
}

fn main() {
    let pool = std::env::args().nth(1).unwrap_or_else(|| "tank".into());

    println!("=== POOL_STATS ({pool}) ===");
    match pool_stats(&pool) {
        Ok((nvl, cookie)) => {
            println!("cookie (real errno): {cookie}");
            dump_nvl(&nvl, 0);
        }
        Err(e) => eprintln!("pool_stats FAILED: {e}"),
    }

    println!("\n=== POOL_GET_PROPS ({pool}) ===");
    match pool_get_props(&pool) {
        Ok(nvl) => dump_nvl(&nvl, 0),
        Err(e) => eprintln!("pool_get_props FAILED: {e}"),
    }

    println!("\n=== POOL_NAMES (all) ===");
    match pool_names() {
        Ok(names) => {
            for n in &names {
                println!("pool: {n}");
            }
        }
        Err(e) => eprintln!("pool_names FAILED: {e}"),
    }

    println!("\n=== DATASET_INFO ({pool}) ===");
    match dataset_info(&pool) {
        Ok(ds) => {
            println!(
                "ds: {} (type={}, used={}, avail={}, ref={}, mount={:?})",
                ds.name,
                ds.type_str(),
                ds.used(),
                ds.available(),
                ds.referenced(),
                ds.mountpoint(None)
            );
            if let Some(ref props) = ds.props {
                println!("  -- props nvlist --");
                dump_nvl(props, 1);
            }
        }
        Err(e) => eprintln!("dataset_info FAILED: {e}"),
    }

    println!("\n=== DATASET_LIST (all) ===");
    match dataset_list(None) {
        Ok(ds_list) => {
            for ds in &ds_list {
                println!(
                    "ds: {} (type={}, used={}, avail={}, ref={}, mount={:?})",
                    ds.name,
                    ds.type_str(),
                    ds.used(),
                    ds.available(),
                    ds.referenced(),
                    ds.mountpoint(None)
                );
            }
        }
        Err(e) => eprintln!("dataset_list FAILED: {e}"),
    }
}

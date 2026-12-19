//! Build script for `oxidefsd` (the FUSE daemon binary).
//!
//! On **FreeBSD**, `oxidefsd` links the system **libfuse3** shared object
//! (`/usr/local/lib/libfuse3.so.4`) — the `full::fuse3` front-end in
//! `oxidefs-fuse` declares its `fuse_main` FFI against it. A binary crate's
//! *own* build-script output is always applied to its link, so emitting the
//! `-l` / `-L` / rpath here is the reliable way to get them onto the final
//! `oxidefsd` link line (a *dependency's* build-script link directives do not
//! always propagate to the final binary's link).
//!
//! On other platforms the `full::fuse3` module is `#[cfg]`'d out, so this is
//! a no-op (the Linux `/dev/fuse` path needs no external library).

fn main() {
    // Re-run if the lib location changes (rare; lets the user override).
    println!("cargo:rerun-if-env-changed=LIB_FUSE3_LIBDIR");

    // `cfg!` in a build script is evaluated against the **host** compiler's
    // target; on a native build (host == target, the normal case here) that
    // is exactly the binary's platform. For cross builds the daemon is
    // compiled natively on each host, so host-targeting is correct.
    if cfg!(target_os = "freebsd") {
        let libdir = std::env::var("LIB_FUSE3_LIBDIR")
            .unwrap_or_else(|_| "/usr/local/lib".to_string());
        // Link `libfuse3` (dylib) and tell the linker where to find it.
        println!("cargo:rustc-link-lib=dylib=fuse3");
        println!("cargo:rustc-link-search=native={libdir}");
        // Runtime search path so `oxidefsd` finds `libfuse3.so` at exec.
        println!("cargo:rustc-link-arg=-Wl,-rpath,{libdir}");
    }
}

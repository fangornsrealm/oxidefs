//! Build script for `oxidefs-fuse`.
//!
//! On **FreeBSD**, the `full::fuse3` front-end links the system **libfuse3**
//! shared object (`/usr/local/lib/libfuse3.so`). Cargo's `#[link(name =
//! "fuse3")]` (in `src/full/fuse3.rs`) names the library, but the linker
//! still needs a search path — this emits `-L/usr/local/lib` (and the
//! include dir, harmless for the Rust FFI) so `oxidefsd`'s link resolves
//! `libfuse3.so`. On other platforms the module is `#[cfg]`'d out and
//! `libfuse3` is not linked, so this is a no-op.
//!
//! The search path is emitted unconditionally on FreeBSD (it is only
//! *used* by the `#[link]` when the module is compiled); the `dylib`
//! rpath so the resulting `oxidefsd` binary finds `libfuse3.so` at
//! runtime is emitted by the *binary* crate's (`oxidefsd`) build script.

fn main() {
    // Re-run if the environment's lib search path changes (rare).
    println!("cargo:rerun-if-env-changed=LIB_FUSE3_LIBDIR");

    if cfg!(target_os = "freebsd") {
        // The package location of libfuse3 on FreeBSD (the `fusefs-libs3`
        // port installs to `/usr/local/lib/libfuse3.so.4`). Allow override.
        let libdir = std::env::var("LIB_FUSE3_LIBDIR").unwrap_or_else(|_| "/usr/local/lib".to_string());
        let includedir = std::env::var("LIB_FUSE3_INCLUDEDIR")
            .unwrap_or_else(|_| "/usr/local/include".to_string());
        // Link `libfuse3` (dylib) into every downstream binary that links
        // `oxidefs-fuse` (i.e. `oxidefsd`). `cargo:rustc-link-lib` is the
        // directive that *propagates* to the final binary's link line (a
        // `#[link(name="fuse3")]` attribute in the crate's source is a
        // fallback that does not always propagate from a dependency).
        println!("cargo:rustc-link-lib=dylib=fuse3");
        // `cargo:rustc-link-search` adds the path to the linker search path
        // so `libfuse3.so` is found at link time.
        println!("cargo:rustc-link-search=native={libdir}");
        // The C include path (not needed by the Rust FFI, but harmless and
        // useful if a downstream crate `#include`s the headers).
        println!("cargo:rustc-link-arg=-I{includedir}");
        // Tell the runtime linker where to find `libfuse3.so`.
        println!("cargo:rustc-link-arg=-Wl,-rpath,{libdir}");
    }

    // Keep cargo's link-determinism happy (no-op on non-FreeBSD).
    let _ = std::env::var("CARGO_PKG_NAME").ok();
}

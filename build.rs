//! Lets the binaries of this package find the installed hlog runtime at run
//! time. Device crates that depend on this one do the same in their own build
//! script, or run with `LD_LIBRARY_PATH` / `DYLD_LIBRARY_PATH`.

use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_OS");
    // Binaries live two or three directories below the workspace root
    // (`target/<profile>/<bin>`, `target/<profile>/deps|examples/<bin>`), or
    // one more with `--target <triple>`. Extra search paths are harmless.
    for depth in ["../../", "../../../", "../../../../"] {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}{depth}vendor/hlog/lib", origin());
    }
    // Doctests are linked in a temporary directory: only an absolute path
    // reaches the runtime from there.
    let manifest = env::var("CARGO_MANIFEST_DIR").expect("Cargo sets CARGO_MANIFEST_DIR");
    println!("cargo:rustc-link-arg=-Wl,-rpath,{manifest}/vendor/hlog/lib");
}

/// Start of a path relative to the linked binary.
fn origin() -> &'static str {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        "@executable_path/"
    } else {
        "$ORIGIN/"
    }
}

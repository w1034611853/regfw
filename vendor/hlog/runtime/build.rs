fn main() {
    println!("cargo:rerun-if-changed=build.rs");

    // Model crates link one stable name on every platform. The major version
    // stays 1 while the C ABI stays at 3.
    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("linux") => println!("cargo:rustc-link-arg-cdylib=-Wl,-soname,libhlog.so.1"),
        // macOS has no SONAME. The install name is what clients record, so it
        // must name the installed library rather than the cargo output path.
        Ok("macos") => println!(
            "cargo:rustc-link-arg-cdylib=-Wl,-install_name,@rpath/libhlog.1.dylib"
        ),
        _ => {}
    }
}

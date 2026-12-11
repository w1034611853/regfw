use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let manifest_dir = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").expect("Cargo did not provide CARGO_MANIFEST_DIR"),
    );
    let hlog_root = manifest_dir
        .parent()
        .expect("hlog rust-client must be located directly below the hlog repository root");
    let lib_dir = hlog_root.join("lib");

    // Same library names that scripts/install.sh installs for this platform.
    let macos = env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos");
    let (link_name, soname_name) = if macos {
        ("libhlog.dylib", "libhlog.1.dylib")
    } else {
        ("libhlog.so", "libhlog.so.1")
    };
    let link_library = lib_dir.join(link_name);
    let soname_library = lib_dir.join(soname_name);

    if !link_library.is_file() {
        panic!(
            "hlog runtime was not found at {}. Run {}/scripts/install.sh once before building device models",
            link_library.display(),
            hlog_root.display(),
        );
    }

    let verify_script = hlog_root.join("scripts/verify_runtime.sh");
    if verify_script.is_file() {
        let status = Command::new("bash")
            .arg(&verify_script)
            .arg(&soname_library)
            .status()
            .unwrap_or_else(|error| {
                panic!(
                    "failed to run hlog runtime verification {}: {error}",
                    verify_script.display()
                )
            });
        if !status.success() {
            panic!(
                "installed hlog runtime at {} is stale or incompatible; run {}/scripts/install.sh",
                soname_library.display(),
                hlog_root.display()
            );
        }
    }

    println!("cargo:rerun-if-changed={}", link_library.display());
    println!("cargo:rerun-if-changed={}", soname_library.display());
    println!("cargo:rerun-if-changed={}", verify_script.display());
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_OS");
    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=dylib=hlog");
    if macos {
        // The dylib records @rpath/libhlog.1.dylib, so every linked binary
        // needs the install directory as a runtime search path. DYLD_LIBRARY_PATH
        // still takes precedence when a different runtime must be selected.
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib_dir.display());
    }
}

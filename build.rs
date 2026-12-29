//! Builds the library that is loaded into tests to record the files they
//! use, see `preload/lib.rs`. It is embedded in the binary, as `cargo
//! install` only installs binaries.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=preload/lib.rs");
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    let library = PathBuf::from(var("OUT_DIR")).join("libsmartest_preload.so");
    let supported = var("CARGO_CFG_TARGET_OS") == "linux"
        && var("CARGO_CFG_TARGET_ENV") == "gnu"
        && ["x86_64", "aarch64"].contains(&var("CARGO_CFG_TARGET_ARCH").as_str());
    if !supported {
        // Nothing to load: smartest runs without recording.
        std::fs::write(&library, b"").expect("writing the empty preload library");
        return;
    }
    let mut rustc = Command::new(var("RUSTC"));
    rustc
        .args(["--edition=2024", "--crate-type=cdylib", "--crate-name=smartest_preload"])
        .args(["-C", "panic=abort", "-C", "opt-level=2", "-C", "strip=symbols"])
        .args(["--target", &var("TARGET")])
        .arg("-o")
        .arg(&library)
        .arg("preload/lib.rs");
    if let Some(linker) = std::env::var_os("RUSTC_LINKER") {
        rustc.arg("-C").arg(format!("linker={}", PathBuf::from(linker).display()));
    }
    let status = rustc.status().expect("running rustc for the preload library");
    assert!(status.success(), "building the preload library failed");
}

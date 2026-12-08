//! The environment cargo gives a running test must be there under smartest too.

#[test]
fn cargo_environment_matches_compile_time() {
    for (name, expected) in [
        ("CARGO_PKG_NAME", env!("CARGO_PKG_NAME")),
        ("CARGO_PKG_VERSION", env!("CARGO_PKG_VERSION")),
        ("CARGO_PKG_VERSION_MAJOR", env!("CARGO_PKG_VERSION_MAJOR")),
        ("CARGO_PKG_VERSION_MINOR", env!("CARGO_PKG_VERSION_MINOR")),
        ("CARGO_PKG_VERSION_PATCH", env!("CARGO_PKG_VERSION_PATCH")),
        ("CARGO_PKG_VERSION_PRE", env!("CARGO_PKG_VERSION_PRE")),
        ("CARGO_PKG_AUTHORS", env!("CARGO_PKG_AUTHORS")),
        ("CARGO_PKG_DESCRIPTION", env!("CARGO_PKG_DESCRIPTION")),
        ("CARGO_PKG_LICENSE", env!("CARGO_PKG_LICENSE")),
        ("CARGO_MANIFEST_DIR", env!("CARGO_MANIFEST_DIR")),
        ("CARGO_MANIFEST_PATH", env!("CARGO_MANIFEST_PATH")),
    ] {
        assert_eq!(std::env::var(name).as_deref(), Ok(expected), "{name}");
    }
}

#[test]
fn library_path_has_the_profile_directory() {
    let name = if cfg!(target_os = "macos") { "DYLD_FALLBACK_LIBRARY_PATH" } else { "LD_LIBRARY_PATH" };
    let path = std::env::var(name).unwrap_or_default();
    let exe = std::env::current_exe().unwrap();
    let found = std::env::split_paths(&path)
        .any(|dir| exe.starts_with(&dir) && (dir.ends_with("debug") || dir.ends_with("release")));
    assert!(found, "{path}");
}

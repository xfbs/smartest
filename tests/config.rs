//! Mistakes in the config file are reported by the real binary.

use std::path::Path;
use std::process::Command;

#[test]
fn a_broken_config_file_ends_the_run_before_the_build() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("config-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let manifest = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
    std::fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    std::fs::write(dir.join("src/lib.rs"), "#[test]\nfn passes() {}\n").unwrap();
    std::fs::write(dir.join("smartest.toml"), "[env]\nhsh = [\"A\"]\n").unwrap();

    for args in [&["smartest"][..], &["smartest", "explain", "demo"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-smartest"))
            .args(args)
            .current_dir(&dir)
            .env("SMARTEST_DB", dir.join("history.db"))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{text}");
        assert!(text.contains("smartest.toml: unknown key hsh in [env]"), "{text}");
        // Nothing else: no plan, no build.
        assert_eq!(text.lines().filter(|line| !line.trim().is_empty()).count(), 1, "{text}");
        assert!(!dir.join("target").exists());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

//! Build the test binaries with cargo and list the tests inside them.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::{Command, Stdio};

pub struct TestBinary {
    /// `package` for unit tests, `package::target` for everything else.
    pub id: String,
    pub path: PathBuf,
    /// Directory of the package's Cargo.toml; cargo runs tests from there.
    pub manifest_dir: PathBuf,
}

pub struct TestCase {
    pub binary: usize,
    pub name: String,
}

pub struct CargoOpts<'a> {
    pub manifest_path: Option<&'a PathBuf>,
    pub packages: &'a [String],
    pub release: bool,
}

impl CargoOpts<'_> {
    fn apply(&self, cmd: &mut Command, selection: bool) {
        if let Some(path) = self.manifest_path {
            cmd.arg("--manifest-path").arg(path);
        }
        if selection {
            for package in self.packages {
                cmd.arg("-p").arg(package);
            }
            if self.packages.is_empty() {
                cmd.arg("--workspace");
            }
            if self.release {
                cmd.arg("--release");
            }
        }
    }
}

fn cargo() -> Command {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

/// Map package id to package name.
fn package_names(opts: &CargoOpts) -> Result<HashMap<String, String>> {
    let mut cmd = cargo();
    cmd.args(["metadata", "--format-version", "1", "--no-deps"]);
    opts.apply(&mut cmd, false);
    let output = cmd.stderr(Stdio::inherit()).output().context("running cargo metadata")?;
    if !output.status.success() {
        bail!("cargo metadata failed");
    }
    let metadata: Value = serde_json::from_slice(&output.stdout)?;
    let mut names = HashMap::new();
    for package in metadata["packages"].as_array().into_iter().flatten() {
        if let (Some(id), Some(name)) = (package["id"].as_str(), package["name"].as_str()) {
            names.insert(id.to_string(), name.to_string());
        }
    }
    Ok(names)
}

/// Compile all test binaries. Cargo's own progress output goes to the terminal.
pub fn build(opts: &CargoOpts) -> Result<Vec<TestBinary>> {
    let names = package_names(opts)?;
    let mut cmd = cargo();
    cmd.args(["test", "--no-run", "--message-format=json-render-diagnostics"]);
    opts.apply(&mut cmd, true);
    let output = cmd.stderr(Stdio::inherit()).output().context("running cargo test --no-run")?;
    if !output.status.success() {
        bail!("build failed");
    }

    let mut binaries = Vec::new();
    for line in output.stdout.split(|&b| b == b'\n') {
        let Ok(message) = serde_json::from_slice::<Value>(line) else { continue };
        if message["reason"] != "compiler-artifact" || message["profile"]["test"] != true {
            continue;
        }
        let Some(path) = message["executable"].as_str() else { continue };
        let package_id = message["package_id"].as_str().unwrap_or_default();
        let package = names.get(package_id).cloned().unwrap_or_else(|| package_id.to_string());
        let target = message["target"]["name"].as_str().unwrap_or_default();
        let kinds = message["target"]["kind"].as_array().cloned().unwrap_or_default();
        let is_lib = kinds.iter().any(|k| matches!(k.as_str(), Some("lib" | "rlib" | "proc-macro")));
        let manifest_dir = PathBuf::from(message["manifest_path"].as_str().unwrap_or_default())
            .parent()
            .map(PathBuf::from)
            .unwrap_or_default();
        binaries.push(TestBinary {
            id: if is_lib { package } else { format!("{package}::{target}") },
            path: path.into(),
            manifest_dir,
        });
    }
    binaries.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(binaries)
}

/// A command that runs `binary` the way cargo would: from the package directory.
pub fn command(binary: &TestBinary) -> Command {
    let mut cmd = Command::new(&binary.path);
    cmd.current_dir(&binary.manifest_dir)
        .env("CARGO_MANIFEST_DIR", &binary.manifest_dir)
        .stdin(Stdio::null());
    cmd
}

fn list_one(binary: &TestBinary, ignored: bool) -> Result<Vec<String>> {
    let mut cmd = command(binary);
    cmd.args(["--list", "--format", "terse"]);
    if ignored {
        cmd.arg("--ignored");
    }
    let output = cmd.output().with_context(|| format!("listing tests in {}", binary.id))?;
    if !output.status.success() {
        bail!("{} does not support --list (custom test harness?)", binary.id);
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.strip_suffix(": test"))
        .map(String::from)
        .collect())
}

/// List the tests that would run by default (not `#[ignore]`d) in every binary.
pub fn list(binaries: &[TestBinary]) -> Vec<TestCase> {
    let mut tests = Vec::new();
    for (index, binary) in binaries.iter().enumerate() {
        let listed = list_one(binary, false).and_then(|all| {
            let ignored: HashSet<String> = list_one(binary, true)?.into_iter().collect();
            Ok(all.into_iter().filter(|name| !ignored.contains(name)).collect::<Vec<_>>())
        });
        match listed {
            Ok(names) => tests.extend(names.into_iter().map(|name| TestCase { binary: index, name })),
            Err(error) => eprintln!("warning: skipping {error:#}"),
        }
    }
    tests
}

//! Build the test binaries with cargo and list the tests inside them.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

pub struct TestBinary {
    /// `package` for unit tests, `package::target` for everything else.
    pub id: String,
    pub path: PathBuf,
    /// Directory of the package's Cargo.toml; cargo runs tests from there.
    pub manifest_dir: PathBuf,
    /// Extra environment for the tests: `CARGO_BIN_EXE_<name>` for integration tests.
    pub env: Vec<(String, PathBuf)>,
}

pub struct TestCase {
    pub binary: usize,
    pub name: String,
    /// Marked `#[ignore]`: only runs when asked for.
    pub ignored: bool,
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

    let messages: Vec<Value> = output
        .stdout
        .split(|&b| b == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|message| message["reason"] == "compiler-artifact" && message["executable"].is_string())
        .collect();

    // Cargo gives integration tests the path of each binary of their package
    // at compile time only (`env!`). Some crates, such as assert_cmd, look
    // for it when the test runs, so it is set then as well, like nextest does.
    let mut bin_env: HashMap<&str, Vec<(String, PathBuf)>> = HashMap::new();
    for message in &messages {
        let kinds = message["target"]["kind"].as_array().cloned().unwrap_or_default();
        if message["profile"]["test"] == true || !kinds.iter().any(|k| k == "bin") {
            continue;
        }
        let name = message["target"]["name"].as_str().unwrap_or_default();
        let path = PathBuf::from(message["executable"].as_str().unwrap_or_default());
        let env = bin_env.entry(message["package_id"].as_str().unwrap_or_default()).or_default();
        env.push((format!("CARGO_BIN_EXE_{name}"), path.clone()));
        if name.contains('-') {
            env.push((format!("CARGO_BIN_EXE_{}", name.replace('-', "_")), path));
        }
    }

    let mut binaries = Vec::new();
    for message in &messages {
        if message["profile"]["test"] != true {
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
        let is_integration = kinds.iter().any(|k| matches!(k.as_str(), Some("test" | "bench")));
        let env = if is_integration { bin_env.get(package_id).cloned().unwrap_or_default() } else { Vec::new() };
        binaries.push(TestBinary {
            id: if is_lib { package } else { format!("{package}::{target}") },
            path: path.into(),
            manifest_dir,
            env,
        });
    }
    binaries.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(binaries)
}

/// A UUID that is the same for every test of this invocation.
///
/// Tests can use it to do setup once per run instead of once per process.
/// It is also exported as `NEXTEST_RUN_ID`, which is the name test suites
/// already look for.
pub fn run_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| uuid::Uuid::now_v7().to_string())
}

/// A command that runs `binary` the way cargo would: from the package directory.
pub fn command(binary: &TestBinary) -> Command {
    let mut cmd = Command::new(&binary.path);
    cmd.current_dir(&binary.manifest_dir)
        .env("CARGO_MANIFEST_DIR", &binary.manifest_dir)
        .env("SMARTEST_RUN_ID", run_id())
        .env("NEXTEST_RUN_ID", run_id())
        .envs(binary.env.iter().map(|(name, path)| (name, path)))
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

/// List the tests in every binary, `#[ignore]`d ones included.
pub fn list(binaries: &[TestBinary]) -> Vec<TestCase> {
    let mut tests = Vec::new();
    for (index, binary) in binaries.iter().enumerate() {
        let listed = list_one(binary, false).and_then(|all| {
            let ignored: HashSet<String> = list_one(binary, true)?.into_iter().collect();
            Ok(all.into_iter().map(|name| (ignored.contains(&name), name)).collect::<Vec<_>>())
        });
        match listed {
            Ok(names) => {
                tests.extend(names.into_iter().map(|(ignored, name)| TestCase { binary: index, name, ignored }))
            }
            Err(error) => eprintln!("warning: skipping {error:#}"),
        }
    }
    tests
}

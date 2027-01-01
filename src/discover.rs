//! Build the test binaries with cargo and list the tests inside them.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

pub struct TestBinary {
    /// `package` for unit tests, `package::target` for everything else.
    pub id: String,
    /// Name of the package the binary belongs to.
    pub package: String,
    /// What the binary tests: `lib`, `bin` or `test`. With `target`, the
    /// name of the cargo target, it identifies the target in its package.
    pub kind: String,
    pub target: String,
    pub path: PathBuf,
    /// Directory of the package's Cargo.toml; cargo runs tests from there.
    pub manifest_dir: PathBuf,
    /// The environment cargo would give the tests: `CARGO_PKG_*`, the library
    /// search path, and `CARGO_BIN_EXE_<name>` for integration tests.
    pub env: Vec<(String, OsString)>,
}

pub struct TestCase {
    pub binary: usize,
    pub name: String,
    /// Marked `#[ignore]`: only runs when asked for.
    pub ignored: bool,
    /// Not one test but the binary as a whole, run without arguments: it
    /// has a harness of its own that does not list its tests.
    pub whole: bool,
}

pub struct CargoOpts<'a> {
    pub manifest_path: Option<&'a PathBuf>,
    pub packages: &'a [String],
    pub release: bool,
    pub flags: &'a crate::features::Flags,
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
            self.flags.apply(cmd);
        }
    }
}

fn cargo() -> Command {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

struct Package {
    name: String,
    /// `CARGO_PKG_*` and `CARGO_MANIFEST_*`, as cargo sets them for `cargo test`.
    env: Vec<(String, OsString)>,
}

struct Workspace {
    /// By package id.
    packages: HashMap<String, Package>,
    target_dir: PathBuf,
    /// The directory of the workspace.
    root: PathBuf,
}

fn package_env(package: &Value) -> Vec<(String, OsString)> {
    let text = |field: &str| package[field].as_str().unwrap_or_default().to_string();
    let version = text("version");
    // major.minor.patch[-pre][+build]
    let core = version.split(['-', '+']).next().unwrap_or_default();
    let mut parts = core.split('.');
    let mut part = || parts.next().unwrap_or_default().to_string();
    let (major, minor, patch) = (part(), part(), part());
    let pre = version
        .split('+')
        .next()
        .unwrap_or_default()
        .split_once('-')
        .map(|(_, pre)| pre)
        .unwrap_or_default();
    let authors: Vec<&str> =
        package["authors"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let manifest = PathBuf::from(text("manifest_path"));
    let mut env: Vec<(String, OsString)> = [
        ("CARGO_PKG_NAME", text("name")),
        ("CARGO_PKG_VERSION", version.clone()),
        ("CARGO_PKG_VERSION_MAJOR", major),
        ("CARGO_PKG_VERSION_MINOR", minor),
        ("CARGO_PKG_VERSION_PATCH", patch),
        ("CARGO_PKG_VERSION_PRE", pre.to_string()),
        ("CARGO_PKG_AUTHORS", authors.join(":")),
        ("CARGO_PKG_DESCRIPTION", text("description")),
        ("CARGO_PKG_HOMEPAGE", text("homepage")),
        ("CARGO_PKG_REPOSITORY", text("repository")),
        ("CARGO_PKG_LICENSE", text("license")),
        ("CARGO_PKG_LICENSE_FILE", text("license_file")),
        ("CARGO_PKG_RUST_VERSION", text("rust_version")),
        ("CARGO_PKG_README", text("readme")),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_string(), value.into()))
    .collect();
    env.push(("CARGO_MANIFEST_DIR".into(), manifest.parent().unwrap_or(Path::new("")).into()));
    env.push(("CARGO_MANIFEST_PATH".into(), manifest.into()));
    env
}

fn workspace(opts: &CargoOpts) -> Result<Workspace> {
    let mut cmd = cargo();
    cmd.args(["metadata", "--format-version", "1", "--no-deps"]);
    opts.apply(&mut cmd, false);
    let output = cmd.stderr(Stdio::inherit()).output().context("running cargo metadata")?;
    if !output.status.success() {
        bail!("cargo metadata failed");
    }
    let metadata: Value = serde_json::from_slice(&output.stdout)?;
    let mut packages = HashMap::new();
    for package in metadata["packages"].as_array().into_iter().flatten() {
        if let (Some(id), Some(name)) = (package["id"].as_str(), package["name"].as_str()) {
            packages.insert(
                id.to_string(),
                Package { name: name.to_string(), env: package_env(package) },
            );
        }
    }
    Ok(Workspace {
        packages,
        target_dir: metadata["target_directory"].as_str().unwrap_or_default().into(),
        root: metadata["workspace_root"].as_str().unwrap_or_default().into(),
    })
}

/// Name of the variable the dynamic linker reads its search path from.
const LIBRARY_PATH: &str =
    if cfg!(target_os = "macos") { "DYLD_FALLBACK_LIBRARY_PATH" } else { "LD_LIBRARY_PATH" };

/// Where the standard library's shared objects are. Tests that link to a
/// dylib or proc-macro crate need it on the library search path.
fn sysroot_libdir(dir: &Path) -> Option<PathBuf> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output =
        Command::new(rustc).args(["--print", "target-libdir"]).current_dir(dir).output().ok()?;
    let path = String::from_utf8(output.stdout).ok()?;
    (output.status.success() && !path.trim().is_empty()).then(|| path.trim().into())
}

/// Something cargo compiled or found up to date: a library, a binary, a
/// test binary or a build script.
pub struct Artifact {
    pub package: String,
    /// `lib`, `bin`, `test`, `example` or `build`.
    pub kind: String,
    pub target: String,
    /// Built with the test harness.
    pub test: bool,
    pub files: Vec<PathBuf>,
}

/// A build script that ran, now or in an earlier build.
pub struct ScriptRun {
    pub package: String,
    pub out_dir: PathBuf,
}

pub struct Build {
    pub binaries: Vec<TestBinary>,
    /// The directory of the workspace.
    pub root: PathBuf,
    /// Everything that went into the binaries, to find their inputs.
    pub artifacts: Vec<Artifact>,
    pub scripts: Vec<ScriptRun>,
    /// The features each package was built with: the id of the package
    /// and a sorted list, once for each way it was built.
    pub features: BTreeSet<(String, String)>,
}

/// The kind of a cargo target, from the list cargo gives for it.
pub fn target_kind(kinds: &[Value]) -> &'static str {
    let is =
        |wanted: &[&str]| kinds.iter().any(|kind| wanted.contains(&kind.as_str().unwrap_or("")));
    if is(&["custom-build"]) {
        "build"
    } else if is(&["bin"]) {
        "bin"
    } else if is(&["test"]) {
        "test"
    } else if is(&["bench"]) {
        "bench"
    } else if is(&["example"]) {
        "example"
    } else {
        "lib"
    }
}

/// The name a test binary goes by: `package` for unit tests of the
/// library, `package::target` for everything else.
pub fn binary_id(package: &str, kind: &str, target: &str) -> String {
    if kind == "lib" { package.to_string() } else { format!("{package}::{target}") }
}

/// Compile all test binaries. Cargo's own progress output goes to the terminal.
pub fn build(opts: &CargoOpts) -> Result<Build> {
    let workspace = workspace(opts)?;
    let mut cmd = cargo();
    cmd.args(["test", "--no-run", "--message-format=json-render-diagnostics"]);
    opts.apply(&mut cmd, true);
    let output = cmd.stderr(Stdio::inherit()).output().context("running cargo test --no-run")?;
    if !output.status.success() {
        bail!("build failed");
    }

    let mut messages: Vec<Value> = output
        .stdout
        .split(|&b| b == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .collect();

    // Cargo puts these on the library search path when it runs a test:
    // directories that build scripts link from (inside the target directory
    // only), then the directories of the build, then the standard library's.
    let mut library_dirs: Vec<PathBuf> = Vec::new();
    for message in messages.iter().filter(|message| message["reason"] == "build-script-executed") {
        for path in
            message["linked_paths"].as_array().into_iter().flatten().filter_map(Value::as_str)
        {
            // The form is `[kind=]path`.
            let path = PathBuf::from(path.split_once('=').map_or(path, |(_, path)| path));
            if path.starts_with(&workspace.target_dir) && !library_dirs.contains(&path) {
                library_dirs.push(path);
            }
        }
    }
    let sysroot =
        sysroot_libdir(opts.manifest_path.and_then(|path| path.parent()).unwrap_or(Path::new(".")));
    let package_name = |message: &Value| {
        let id = message["package_id"].as_str().unwrap_or_default();
        workspace.packages.get(id).map_or_else(|| id.to_string(), |package| package.name.clone())
    };
    let mut artifacts = Vec::new();
    let mut scripts = Vec::new();
    let mut features = BTreeSet::new();
    for message in &messages {
        if message["reason"] == "compiler-artifact" {
            let mut list: Vec<&str> = message["features"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            list.sort();
            let id = message["package_id"].as_str().unwrap_or_default();
            features.insert((id.to_string(), list.join(",")));
            let files = message["filenames"].as_array().into_iter().flatten();
            artifacts.push(Artifact {
                package: package_name(message),
                kind: target_kind(message["target"]["kind"].as_array().map_or(&[], Vec::as_slice))
                    .to_string(),
                target: message["target"]["name"].as_str().unwrap_or_default().to_string(),
                test: message["profile"]["test"] == true,
                files: files.filter_map(Value::as_str).map(PathBuf::from).collect(),
            });
        } else if message["reason"] == "build-script-executed" {
            scripts.push(ScriptRun {
                package: package_name(message),
                out_dir: message["out_dir"].as_str().unwrap_or_default().into(),
            });
        }
    }
    messages.retain(|message| {
        message["reason"] == "compiler-artifact" && message["executable"].is_string()
    });

    // Cargo gives integration tests the path of each binary of their package
    // at compile time only (`env!`). Some crates, such as assert_cmd, look
    // for it when the test runs, so it is set then as well, like nextest does.
    let mut bin_env: HashMap<&str, Vec<(String, OsString)>> = HashMap::new();
    for message in &messages {
        let kinds = message["target"]["kind"].as_array().cloned().unwrap_or_default();
        if message["profile"]["test"] == true || !kinds.iter().any(|k| k == "bin") {
            continue;
        }
        let name = message["target"]["name"].as_str().unwrap_or_default();
        let path = OsString::from(message["executable"].as_str().unwrap_or_default());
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
        let known = workspace.packages.get(package_id);
        let package = known.map_or_else(|| package_id.to_string(), |package| package.name.clone());
        let target = message["target"]["name"].as_str().unwrap_or_default();
        let kinds = message["target"]["kind"].as_array().cloned().unwrap_or_default();
        let kind = target_kind(&kinds);
        let manifest_dir = PathBuf::from(message["manifest_path"].as_str().unwrap_or_default())
            .parent()
            .map(PathBuf::from)
            .unwrap_or_default();
        let is_integration = kinds.iter().any(|k| matches!(k.as_str(), Some("test" | "bench")));
        let mut env = known.map(|package| package.env.clone()).unwrap_or_default();
        if is_integration {
            env.extend(bin_env.get(package_id).cloned().unwrap_or_default());
        }
        let path = PathBuf::from(path);
        let mut dirs = library_dirs.clone();
        // The test binary is in `<target>/<profile>/deps`, or with cargo's
        // newer layout somewhere below `<target>/<profile>/build`.
        if let Some(deps) = path.ancestors().find(|dir| dir.ends_with("deps")) {
            dirs.push(deps.into());
            dirs.extend(deps.parent().map(PathBuf::from));
        } else if let Some(build) = path.ancestors().find(|dir| dir.ends_with("build")) {
            dirs.extend(build.parent().map(PathBuf::from));
        }
        dirs.extend(sysroot.clone());
        dirs.extend(std::env::var_os(LIBRARY_PATH).iter().flat_map(std::env::split_paths));
        if let Ok(joined) = std::env::join_paths(dirs) {
            env.push((LIBRARY_PATH.into(), joined));
        }
        binaries.push(TestBinary {
            id: binary_id(&package, kind, target),
            package,
            kind: kind.to_string(),
            target: target.to_string(),
            path,
            manifest_dir,
            env,
        });
    }
    binaries.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(Build { binaries, root: workspace.root, artifacts, scripts, features })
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

/// Environment variables with their values.
pub type Vars = [(OsString, OsString)];

/// A command that runs `binary` the way cargo would: from the package
/// directory. Of the environment of this process, it only gets `env`.
pub fn command(binary: &TestBinary, env: &Vars) -> Command {
    let mut cmd = Command::new(&binary.path);
    cmd.current_dir(&binary.manifest_dir)
        .env_clear()
        .envs(env.iter().map(|(name, value)| (name, value)))
        .env("SMARTEST_RUN_ID", run_id())
        .env("NEXTEST_RUN_ID", run_id())
        .envs(binary.env.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null());
    cmd
}

fn list_one(binary: &TestBinary, env: &Vars, ignored: bool) -> Result<Vec<String>> {
    let mut cmd = command(binary, env);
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

/// Whether the manifest `text` turns the test harness off for a target:
/// `harness = false` in `[lib]`, or in the `[[bin]]` or `[[test]]` entry
/// with the name of the target.
pub fn custom_harness(text: &str, kind: &str, target: &str) -> bool {
    let Ok(manifest) = text.parse::<toml::Table>() else { return false };
    let off =
        |entry: &toml::Value| entry.get("harness").and_then(toml::Value::as_bool) == Some(false);
    match kind {
        "lib" => manifest.get("lib").is_some_and(off),
        "bin" | "test" => {
            manifest.get(kind).and_then(toml::Value::as_array).into_iter().flatten().any(|entry| {
                entry.get("name").and_then(toml::Value::as_str) == Some(target) && off(entry)
            })
        }
        _ => false,
    }
}

/// List the tests in every binary, `#[ignore]`d ones included. A binary
/// with a harness of its own that lists nothing is one test as a whole.
/// Also returns the names of the binaries whose tests could not be
/// listed: nothing is known about those.
pub fn list(binaries: &[TestBinary], env: &Vars) -> (Vec<TestCase>, BTreeSet<String>) {
    let mut tests = Vec::new();
    let mut unlisted = BTreeSet::new();
    for (index, binary) in binaries.iter().enumerate() {
        let listed = list_one(binary, env, false);
        if !matches!(&listed, Ok(names) if !names.is_empty()) {
            let manifest = std::fs::read_to_string(binary.manifest_dir.join("Cargo.toml"));
            if manifest.is_ok_and(|text| custom_harness(&text, &binary.kind, &binary.target)) {
                tests.push(TestCase {
                    binary: index,
                    name: binary.target.clone(),
                    ignored: false,
                    whole: true,
                });
                continue;
            }
        }
        let listed = listed.and_then(|all| {
            let ignored: HashSet<String> = list_one(binary, env, true)?.into_iter().collect();
            Ok(all.into_iter().map(|name| (ignored.contains(&name), name)).collect::<Vec<_>>())
        });
        match listed {
            Ok(names) => tests.extend(names.into_iter().map(|(ignored, name)| TestCase {
                binary: index,
                name,
                ignored,
                whole: false,
            })),
            Err(error) => {
                eprintln!("warning: skipping {error:#}");
                unlisted.insert(binary.id.clone());
            }
        }
    }
    (tests, unlisted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_harness_is_read_from_the_manifest() {
        let manifest = r#"
            [package]
            name = "app"

            [lib]
            harness = false

            [[test]]
            name = "custom"
            harness = false

            [[test]]
            name = "plain"

            [[bin]]
            name = "tool"
            harness = true
        "#;
        assert!(custom_harness(manifest, "lib", "app"));
        assert!(custom_harness(manifest, "test", "custom"));
        assert!(!custom_harness(manifest, "test", "plain"));
        // Found by cargo without an entry.
        assert!(!custom_harness(manifest, "test", "other"));
        assert!(!custom_harness(manifest, "bin", "tool"));
        assert!(!custom_harness("[package]\nname = \"app\"\n", "lib", "app"));
        assert!(!custom_harness("not a manifest", "lib", "app"));
    }
}

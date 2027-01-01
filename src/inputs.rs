//! What a test binary was built from, as cargo and rustc report it.
//!
//! rustc writes a dep-info file next to everything it compiles, with each
//! source file it read. A build script leaves the files it asked to be
//! rerun for. Together they say which files a change has to touch to
//! matter to a test binary.
//!
//! An input is the path of a file in the repository, the path of a
//! directory ending in `/` for everything below it, or `env:NAME=value`
//! for an environment variable that was read at compile time (`env:NAME`
//! if it was not set).
//!
//! The tree hash covers the content of a file that git tracks or would
//! track. An input that is in the repository but not in the tree is
//! stored as `hashed:<digest>:<path>`, with a digest of what is there.

use crate::discover::{Artifact, Build, TestBinary};
use crate::impact::Workspace;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

/// The inputs of a test binary in named groups: `own` for the sources of
/// the binary itself, then one for each thing it was built with, such as
/// `lib:core`.
pub type Inputs = BTreeMap<String, BTreeSet<String>>;

/// The group with the one input that stands for the resolved dependencies
/// of the target's package, see `impact::resolutions`.
pub const LOCK: &str = "lock";

/// `path` without `.` and `..` parts, as far as that can be told from the
/// path alone.
pub fn normalize(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if normal.file_name().is_some() => {
                normal.pop();
            }
            other => normal.push(other),
        }
    }
    normal
}

/// Where paths come from and what they are made relative to.
pub struct Roots {
    /// The directory of the cargo workspace. rustc runs here, so the
    /// paths it reports start here.
    pub workspace: PathBuf,
    /// The root of the working tree.
    pub repo: PathBuf,
}

impl Roots {
    /// `path` as a path in the repository, if it is in it. A path that is
    /// not absolute starts at `base`.
    fn in_repo(&self, base: &Path, path: &str) -> Option<String> {
        let path = normalize(&base.join(path));
        Some(path.strip_prefix(&self.repo).ok()?.to_str()?.to_string())
    }
}

/// A name or value as rustc writes it in an `env-dep` line.
fn unescape(text: &str) -> String {
    let mut plain = String::new();
    let mut chars = text.chars();
    while let Some(char) = chars.next() {
        match (char, chars.clone().next()) {
            ('\\', Some('n')) => plain.push('\n'),
            ('\\', Some('r')) => plain.push('\r'),
            ('\\', Some('\\')) => plain.push('\\'),
            _ => {
                plain.push(char);
                continue;
            }
        }
        chars.next();
    }
    plain
}

/// Variables that cargo sets for every compilation. They follow from the
/// manifest and the build, not from the environment of the run.
fn set_by_cargo(name: &str) -> bool {
    name.starts_with("CARGO") || matches!(name, "OUT_DIR" | "TARGET" | "HOST" | "PROFILE")
}

/// The inputs in a dep-info file: the files that were read, and the
/// environment variables that `env!` and `option_env!` looked at.
pub fn dep_info(text: &str, roots: &Roots) -> BTreeSet<String> {
    let mut inputs = BTreeSet::new();
    for line in text.lines() {
        if let Some(variable) = line.strip_prefix("# env-dep:") {
            let (name, value) = match variable.split_once('=') {
                Some((name, value)) => (unescape(name), Some(unescape(value))),
                None => (unescape(variable), None),
            };
            if !set_by_cargo(&name) {
                inputs.insert(match value {
                    Some(value) => format!("env:{name}={value}"),
                    None => format!("env:{name}"),
                });
            }
        } else if let Some(path) = line.strip_suffix(':') {
            // Each file that was read has a rule of its own without
            // anything after the colon. Spaces are escaped.
            if !line.starts_with('#') && !path.is_empty() {
                inputs.extend(roots.in_repo(&roots.workspace, &path.replace("\\ ", " ")));
            }
        }
    }
    inputs
}

/// The inputs a build script declared in what it printed: the files and
/// variables it wants to be rerun for. If it named no file, cargo reruns
/// it for any change in the package, so the whole package is an input.
pub fn script_output(text: &str, package_dir: &Path, roots: &Roots) -> BTreeSet<String> {
    let mut inputs = BTreeSet::new();
    let mut any_file = false;
    for line in text.lines() {
        let Some(directive) = line.strip_prefix("cargo::").or_else(|| line.strip_prefix("cargo:"))
        else {
            continue;
        };
        if let Some(path) = directive.strip_prefix("rerun-if-changed=") {
            any_file = true;
            let absolute = normalize(&package_dir.join(path));
            if let Some(mut path) = roots.in_repo(package_dir, path) {
                // A directory stands for everything in it.
                if absolute.is_dir() {
                    path.push('/');
                }
                inputs.insert(path);
            }
        } else if let Some(name) = directive.strip_prefix("rerun-if-env-changed=") {
            inputs.insert(match std::env::var(name) {
                Ok(value) => format!("env:{name}={value}"),
                Err(_) => format!("env:{name}"),
            });
        }
    }
    if !any_file {
        inputs.extend(directory(package_dir, roots));
    }
    inputs
}

/// The input that stands for everything in `dir`.
fn directory(dir: &Path, roots: &Roots) -> Option<String> {
    let dir = roots.in_repo(dir, "")?;
    Some(if dir.is_empty() { "/".to_string() } else { format!("{dir}/") })
}

/// Whether this is a dep-info file as rustc writes it. Those have a rule
/// without sources for each file. The summary that cargo puts next to a
/// binary it copied has one rule only, and no variables.
fn from_rustc(file: &Path) -> bool {
    std::fs::read_to_string(file)
        .is_ok_and(|text| text.lines().any(|line| !line.starts_with('#') && line.ends_with(':')))
}

/// Whether two paths are the same file on disk, as with a hard link.
fn same_file(one: &Path, other: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(one), std::fs::metadata(other)) {
        (Ok(one), Ok(other)) => one.dev() == other.dev() && one.ino() == other.ino(),
        _ => false,
    }
}

/// Where rustc put the dep-info file of an artifact. For a binary that
/// cargo copies to a fixed place, it stays behind in the build directory,
/// next to those of older builds and of `cargo check` and `cargo clippy`.
/// Those must not be taken: they name other files and variables.
fn dep_info_files(artifact: &Artifact) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for file in &artifact.files {
        let (Some(dir), Some(name)) =
            (file.parent(), file.file_name().and_then(|name| name.to_str()))
        else {
            continue;
        };
        // `name-hash` has `name-hash.d`, `libname-hash.rlib` has `name-hash.d`.
        let stem = name.split('.').next().unwrap_or(name);
        let stem = stem.strip_prefix("lib").filter(|_| name.contains('.')).unwrap_or(stem);
        for candidate in [dir.join(format!("{name}.d")), dir.join(format!("{stem}.d"))] {
            if from_rustc(&candidate) && !found.contains(&candidate) {
                found.push(candidate);
            }
        }
    }
    if !found.is_empty() {
        return found;
    }
    // `<profile>/name` or `<profile>/examples/name`: look where the build
    // left it, in either layout of the target directory.
    for file in &artifact.files {
        let Some(name) = file.file_name().and_then(|name| name.to_str()) else { continue };
        let Some(mut profile) = file.parent() else { continue };
        if profile.ends_with("examples") {
            profile = profile.parent().unwrap_or(profile);
        }
        let crate_name = name.replace('-', "_");
        let mut dirs: Vec<PathBuf> = vec![profile.join("deps"), profile.join("examples")];
        let units = std::fs::read_dir(profile.join("build").join(&artifact.package));
        dirs.extend(units.into_iter().flatten().flatten().map(|unit| unit.path().join("out")));
        let mut linked = Vec::new();
        for dir in dirs {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let entry_name = entry.file_name();
                let Some(entry_name) = entry_name.to_str() else { continue };
                let Some(stem) = entry_name.strip_suffix(".d") else { continue };
                let matches = [name, crate_name.as_str()].iter().any(|wanted| {
                    stem == *wanted
                        || stem
                            .strip_prefix(wanted)
                            .is_some_and(|rest| rest.starts_with('-') && !rest[1..].contains('-'))
                });
                if !matches {
                    continue;
                }
                // What the unit built. A unit of `cargo check` has none.
                let built = entry.path().with_extension("");
                if same_file(&built, file) {
                    return vec![entry.path()];
                }
                if built.is_file() {
                    linked.push(entry.path());
                }
            }
        }
        // No hard link, so cargo copied the file. Take all units that
        // built something, as there is no telling which one it was.
        found.extend(linked);
    }
    found
}

/// What a build script printed when it ran, in either layout of the
/// target directory.
fn script_stdout(out_dir: &Path) -> Option<String> {
    let unit = out_dir.parent()?;
    [unit.join("run/stdout"), unit.join("output")]
        .iter()
        .find_map(|path| std::fs::read_to_string(path).ok())
}

/// The inputs of everything that was built, by what it is.
pub struct Units {
    /// By (package, kind, target, built as a test). `None` if the inputs
    /// could not be found.
    units: BTreeMap<(String, String, String, bool), Option<BTreeSet<String>>>,
    /// What the build script of a package asked to be rerun for.
    scripts: BTreeMap<String, BTreeSet<String>>,
}

impl Units {
    pub fn new(build: &Build, workspace: &Workspace, roots: &Roots) -> Self {
        let mut units = BTreeMap::new();
        for artifact in &build.artifacts {
            let files = dep_info_files(artifact);
            let mut inputs = BTreeSet::new();
            for file in &files {
                if let Ok(text) = std::fs::read_to_string(file) {
                    inputs.extend(dep_info(&text, roots));
                }
            }
            let key = (
                artifact.package.clone(),
                artifact.kind.clone(),
                artifact.target.clone(),
                artifact.test,
            );
            units.insert(key, (!files.is_empty()).then_some(inputs));
        }
        let mut scripts = BTreeMap::new();
        for run in &build.scripts {
            let Some(package) = workspace.packages.get(&run.package) else { continue };
            let dir = roots.repo.join(&package.dir);
            let inputs = match script_stdout(&run.out_dir) {
                Some(text) => script_output(&text, &dir, roots),
                None => directory(&dir, roots).into_iter().collect(),
            };
            scripts.insert(run.package.clone(), inputs);
        }
        Units { units, scripts }
    }

    /// The inputs of one unit, or the whole directory of its package if
    /// they are not known.
    fn unit(
        &self,
        workspace: &Workspace,
        package: &str,
        kind: &str,
        target: &str,
        test: bool,
    ) -> BTreeSet<String> {
        let key = (package.to_string(), kind.to_string(), target.to_string(), test);
        match self.units.get(&key) {
            Some(Some(inputs)) => inputs.clone(),
            _ => self.whole(workspace, package),
        }
    }

    /// The input that stands for every file of `package`.
    fn whole(&self, workspace: &Workspace, package: &str) -> BTreeSet<String> {
        let dir = workspace.packages.get(package).map(|package| package.dir.as_str());
        dir.map(|dir| if dir.is_empty() { "/".to_string() } else { format!("{dir}/") })
            .into_iter()
            .collect()
    }

    /// What every target of `package` is built with: its manifest, its
    /// build script and what that asks to be rerun for.
    fn package(&self, workspace: &Workspace, name: &str) -> BTreeSet<String> {
        let mut inputs = BTreeSet::new();
        if let Some(package) = workspace.packages.get(name) {
            // Also a build script that is not there yet: cargo finds one
            // of this name by itself.
            for file in ["Cargo.toml", "build.rs"] {
                inputs.extend(Path::new(&package.dir).join(file).to_str().map(String::from));
            }
        }
        let script =
            self.units.keys().find(|(package, kind, ..)| package == name && kind == "build");
        if let Some((_, kind, target, test)) = script {
            inputs.extend(self.unit(workspace, name, kind, target, *test));
            inputs.extend(self.scripts.get(name).cloned().unwrap_or_default());
        }
        inputs
    }

    /// Everything the test binary was built from.
    pub fn inputs(&self, workspace: &Workspace, binary: &TestBinary) -> Inputs {
        let mut inputs = Inputs::new();
        let own = self.unit(workspace, &binary.package, &binary.kind, &binary.target, true);
        inputs.insert("own".to_string(), own);
        // An integration test runs the binaries of its package.
        if binary.kind == "test" {
            for (package, kind, target, test) in self.units.keys() {
                if package == &binary.package && kind == "bin" && !test {
                    let bin = self.unit(workspace, package, kind, target, false);
                    inputs.insert(format!("bin:{package}/{target}"), bin);
                }
            }
        }
        // What its dependencies from outside the repository resolve to.
        let package = workspace.packages.get(&binary.package);
        if let Some(resolution) = package.and_then(|package| package.resolution.as_ref()) {
            inputs.insert(LOCK.to_string(), BTreeSet::from([resolution.clone()]));
        }
        for package in workspace.closure(&binary.package) {
            inputs.insert(format!("package:{package}"), self.package(workspace, &package));
            // Its own library is part of the binary when that is the
            // library's tests, and linked to it otherwise.
            let library = workspace.packages.get(&package).is_some_and(|package| package.library);
            if library && !(package == binary.package && binary.kind == "lib") {
                let lib = self.unit(workspace, &package, "lib", &lib_name(self, &package), false);
                inputs.insert(format!("lib:{package}"), lib);
            }
        }
        inputs
    }
}

/// The name of the library target of `package`, which need not be the
/// name of the package.
fn lib_name(units: &Units, package: &str) -> String {
    let found =
        units.units.keys().find(|(name, kind, _, test)| name == package && kind == "lib" && !test);
    found.map_or_else(|| package.replace('-', "_"), |(_, _, target, _)| target.clone())
}

/// Whether the changed file `path` is one of `inputs`.
pub fn is_input(inputs: &BTreeSet<String>, path: &str) -> bool {
    inputs.contains(path)
        || inputs
            .iter()
            .any(|input| input.ends_with('/') && (input == "/" || path.starts_with(input.as_str())))
}

/// What marks an input that is stored with a digest.
const HASHED: &str = "hashed:";

/// What is at `path` below `root` right now, in a few characters. For a
/// path that ends in `/`, the names in the directory. Otherwise the
/// content of the file, following symbolic links. `none` if nothing is
/// there, `dir` if a directory is where a file was asked for.
pub fn digest(root: &Path, path: &str) -> String {
    let full = root.join(path.trim_end_matches('/'));
    let hash = |data: &[u8]| {
        let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
        hasher.update(data);
        hasher.try_finalize().map_or_else(|_| "unhashed".to_string(), |hash| hash.to_string())
    };
    if path.ends_with('/') {
        let Ok(entries) = std::fs::read_dir(&full) else { return "none".to_string() };
        let mut names: Vec<Vec<u8>> =
            entries.flatten().map(|entry| entry.file_name().into_encoded_bytes()).collect();
        names.sort();
        return hash(&names.join(&0));
    }
    match std::fs::metadata(&full) {
        Err(_) => "none".to_string(),
        Ok(metadata) if metadata.is_dir() => "dir".to_string(),
        Ok(_) => std::fs::read(&full).map_or_else(|_| "unreadable".to_string(), |data| hash(&data)),
    }
}

/// `path` as an input that is stored with what is there now.
pub fn hashed(root: &Path, path: &str) -> String {
    format!("{HASHED}{}:{path}", digest(root, path))
}

/// The digest and path of an input that is stored with a digest.
fn as_hashed(input: &str) -> Option<(&str, &str)> {
    input.strip_prefix(HASHED)?.split_once(':')
}

/// Whether `input` is the path of something in the tree: not a variable,
/// and not stored with a digest.
pub fn in_tree(input: &str) -> bool {
    !input.starts_with("env:") && !input.starts_with(HASHED)
}

/// The paths among `inputs` that are stored with a digest and have
/// another one now. `digests` keeps what was looked up, by path.
pub fn changed_hashed(
    inputs: &BTreeSet<String>,
    root: &Path,
    digests: &mut BTreeMap<String, String>,
) -> Vec<String> {
    let mut changed = Vec::new();
    for (stored, path) in inputs.iter().filter_map(|input| as_hashed(input)) {
        let now = digests.entry(path.to_string()).or_insert_with(|| digest(root, path));
        if now != stored {
            changed.push(path.to_string());
        }
    }
    changed.sort();
    changed
}

/// The variables among `inputs` that do not have the value any more that
/// they had at compile time, by name.
pub fn changed_env(inputs: &BTreeSet<String>) -> Vec<String> {
    let mut changed = Vec::new();
    for input in inputs {
        let Some(variable) = input.strip_prefix("env:") else { continue };
        let (name, value) = match variable.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (variable, None),
        };
        if std::env::var(name).ok() != value {
            changed.push(name.to_string());
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots() -> Roots {
        Roots { workspace: "/repo/backend".into(), repo: "/repo".into() }
    }

    fn set(inputs: &[&str]) -> BTreeSet<String> {
        inputs.iter().map(|input| input.to_string()).collect()
    }

    #[test]
    fn normalize_removes_dots() {
        assert_eq!(normalize(Path::new("/a/b/../c/./d")), Path::new("/a/c/d"));
        assert_eq!(normalize(Path::new("a/../../b")), Path::new("../b"));
        assert_eq!(normalize(Path::new("/a/b/")), Path::new("/a/b"));
    }

    #[test]
    fn dep_info_lists_the_files_that_were_read() {
        let text = "\
/repo/backend/target/debug/deps/app-0123.d: app/src/lib.rs app/src/../da\\ ta/x.txt

/repo/backend/target/debug/deps/app-0123: app/src/lib.rs app/src/../da\\ ta/x.txt

app/src/lib.rs:
app/src/../da\\ ta/x.txt:
/repo/shared/schema.sql:
/home/me/.cargo/registry/src/x/serde-1.0.0/src/lib.rs:
../outside.rs:
../../elsewhere.rs:
";
        let expected = [
            "backend/app/da ta/x.txt",
            "backend/app/src/lib.rs",
            "outside.rs",
            "shared/schema.sql",
        ];
        assert_eq!(dep_info(text, &roots()), set(&expected));
    }

    #[test]
    fn dep_info_lists_variables_but_not_those_of_cargo() {
        let text = "\
app/src/lib.rs:

# env-dep:CARGO_PKG_NAME=app
# env-dep:CARGO_MANIFEST_DIR=/repo/backend/app
# env-dep:OUT_DIR=/repo/backend/target/debug/build/app-0123/out
# env-dep:API_URL=https://example.com/a=b
# env-dep:MULTI=one\\ntwo\\\\three
# env-dep:NOT_SET
";
        let expected = [
            "backend/app/src/lib.rs",
            "env:API_URL=https://example.com/a=b",
            "env:MULTI=one\ntwo\\three",
            "env:NOT_SET",
        ];
        assert_eq!(dep_info(text, &roots()), set(&expected));
    }

    /// A build directory in the old layout, with one unit per entry:
    /// the hash, the variable its dep-info names, and whether it built
    /// an executable.
    fn build_dir(name: &str, units: &[(&str, &str, bool)]) -> (PathBuf, Artifact) {
        let dir = std::env::temp_dir().join(format!("smartest-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("deps")).unwrap();
        for (hash, variable, executable) in units {
            let unit = dir.join("deps").join(format!("tool-{hash}"));
            let text = format!(
                "{0}: src/main.rs\n\nsrc/main.rs:\n\n# env-dep:{variable}\n",
                unit.display()
            );
            std::fs::write(unit.with_extension("d"), text).unwrap();
            if *executable {
                std::fs::write(&unit, hash).unwrap();
            }
        }
        // What cargo writes next to the binary is no dep-info of rustc.
        std::fs::write(
            dir.join("tool.d"),
            format!("{}: src/main.rs\n", dir.join("tool").display()),
        )
        .unwrap();
        let artifact = Artifact {
            package: "tool".to_string(),
            kind: "bin".to_string(),
            target: "tool".to_string(),
            test: false,
            files: vec![dir.join("tool")],
        };
        (dir, artifact)
    }

    fn names(files: &[PathBuf]) -> Vec<String> {
        let mut names: Vec<String> = files
            .iter()
            .map(|file| file.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_binary_takes_the_dep_info_of_the_unit_it_is_linked_to() {
        let units = [("1111", "OLD", true), ("2222", "NOW", true), ("3333", "CLIPPY_ARGS", false)];
        let (dir, artifact) = build_dir("linked", &units);
        std::fs::hard_link(dir.join("deps/tool-2222"), dir.join("tool")).unwrap();
        assert_eq!(names(&dep_info_files(&artifact)), ["tool-2222.d"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_copied_binary_leaves_out_units_that_built_nothing() {
        let units = [("1111", "OLD", true), ("2222", "NOW", true), ("3333", "CLIPPY_ARGS", false)];
        let (dir, artifact) = build_dir("copied", &units);
        std::fs::copy(dir.join("deps/tool-2222"), dir.join("tool")).unwrap();
        assert_eq!(names(&dep_info_files(&artifact)), ["tool-1111.d", "tool-2222.d"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn script_output_lists_what_to_rerun_for() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let roots = Roots { workspace: dir.into(), repo: dir.into() };
        let text = "\
cargo:rustc-link-lib=z
cargo:rerun-if-changed=build.rs
cargo::rerun-if-changed=src
cargo:rerun-if-changed=fixtures/demo/../demo/Cargo.toml
cargo:rerun-if-changed=/etc/hostname
cargo:rerun-if-env-changed=SMARTEST_TEST_NOT_SET
some other line
";
        let expected =
            ["build.rs", "env:SMARTEST_TEST_NOT_SET", "fixtures/demo/Cargo.toml", "src/"];
        assert_eq!(script_output(text, dir, &roots), set(&expected));
    }

    #[test]
    fn a_script_that_names_no_file_depends_on_the_whole_package() {
        let roots = roots();
        let text = "cargo:rustc-cfg=fast\ncargo:rerun-if-env-changed=SMARTEST_TEST_NOT_SET\n";
        let inputs = script_output(text, Path::new("/repo/backend/app"), &roots);
        assert_eq!(inputs, set(&["backend/app/", "env:SMARTEST_TEST_NOT_SET"]));
        // At the root of the repository that is everything.
        let inputs = script_output("", Path::new("/repo"), &roots);
        assert_eq!(inputs, set(&["/"]));
    }

    #[test]
    fn is_input_knows_files_and_directories() {
        let inputs = set(&["app/src/lib.rs", "app/data/", "env:X=1"]);
        assert!(is_input(&inputs, "app/src/lib.rs"));
        assert!(is_input(&inputs, "app/data/a/b.json"));
        assert!(!is_input(&inputs, "app/data"));
        assert!(!is_input(&inputs, "app/database/x"));
        assert!(!is_input(&inputs, "app/src/other.rs"));
        assert!(is_input(&set(&["/"]), "anything/at/all"));
        assert!(!is_input(&set(&[]), "anything"));
    }

    #[test]
    fn hashed_inputs_change_with_what_is_there() {
        let dir = std::env::temp_dir().join(format!("smartest-hashed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(dir.join("data/a.txt"), "one").unwrap();
        let inputs: BTreeSet<String> = ["data/a.txt", "data/", "data", "missing.txt"]
            .iter()
            .map(|path| hashed(&dir, path))
            .chain(["src/lib.rs".to_string(), "env:NAME=value".to_string()])
            .collect();
        assert!(inputs.contains("hashed:none:missing.txt") && inputs.contains("hashed:dir:data"));
        let changed = |inputs| changed_hashed(inputs, &dir, &mut BTreeMap::new());
        assert_eq!(changed(&inputs), Vec::<String>::new());
        // Other content, a file that appears, and another name in a directory.
        std::fs::write(dir.join("data/a.txt"), "two").unwrap();
        assert_eq!(changed(&inputs), ["data/a.txt"]);
        std::fs::write(dir.join("missing.txt"), "").unwrap();
        std::fs::write(dir.join("data/b.txt"), "").unwrap();
        assert_eq!(changed(&inputs), ["data/", "data/a.txt", "missing.txt"]);
        // A file that is gone.
        std::fs::remove_dir_all(dir.join("data")).unwrap();
        assert_eq!(changed(&inputs), ["data", "data/", "data/a.txt", "missing.txt"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn changed_env_compares_with_the_environment() {
        let path = std::env::var("PATH").unwrap();
        let same = set(&[&format!("env:PATH={path}"), "env:SMARTEST_TEST_NOT_SET", "a/file.rs"]);
        assert!(changed_env(&same).is_empty());
        let other = set(&["env:PATH=/nowhere", "env:SMARTEST_TEST_NOT_SET=now it is"]);
        assert_eq!(changed_env(&other), ["PATH", "SMARTEST_TEST_NOT_SET"]);
        assert_eq!(changed_env(&set(&["env:PATH"])), ["PATH"]);
    }
}

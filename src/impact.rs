//! From changed files to the packages that have to be tested again.

use crate::features::Flags;
use anyhow::{Context as _, Result, bail};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Stdio};

/// Files that change the build of every package, when they are in the
/// directory of the workspace or in one above it.
const GLOBAL: [&str; 5] =
    ["Cargo.lock", "rust-toolchain", "rust-toolchain.toml", ".cargo/config", ".cargo/config.toml"];

/// For each package in the repository, by its id, a hash over what cargo
/// resolved its dependencies to: the name, version, source and features
/// of every package from outside the repository that it is built with,
/// and the name and features of those in the repository, itself
/// included. This is the part of `Cargo.lock` that matters to the
/// package, and the features that the workspace turns on.
fn resolutions(metadata: &Value) -> BTreeMap<String, String> {
    fn list(value: &Value) -> &[Value] {
        value.as_array().map_or(&[][..], Vec::as_slice)
    }
    let local: BTreeSet<&str> = list(&metadata["packages"])
        .iter()
        .filter(|package| package["source"].is_null())
        .filter_map(|package| package["id"].as_str())
        .collect();
    let names: BTreeMap<&str, &str> = list(&metadata["packages"])
        .iter()
        .filter_map(|package| Some((package["id"].as_str()?, package["name"].as_str()?)))
        .collect();
    let nodes: BTreeMap<&str, &Value> = list(&metadata["resolve"]["nodes"])
        .iter()
        .filter_map(|node| Some((node["id"].as_str()?, node)))
        .collect();
    let mut resolutions = BTreeMap::new();
    for start in local.iter().filter(|id| nodes.contains_key(*id)) {
        // As in `closure`: its own dependencies of every kind, and of
        // those all but the dev-dependencies.
        let mut reached = BTreeSet::from([*start]);
        let mut pending = vec![*start];
        while let Some(id) = pending.pop() {
            for dependency in list(&nodes[id]["deps"]) {
                let kinds = list(&dependency["dep_kinds"]);
                let linked = kinds.is_empty() || kinds.iter().any(|kind| kind["kind"] != "dev");
                let Some(to) = dependency["pkg"].as_str() else { continue };
                if (id == *start || linked) && nodes.contains_key(to) && reached.insert(to) {
                    pending.push(to);
                }
            }
        }
        let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
        for id in &reached {
            // The id of a package in the repository has its path, which
            // is another one in each checkout.
            let name = if local.contains(id) { names.get(id).copied() } else { Some(*id) };
            hasher.update(name.unwrap_or_default().as_bytes());
            for feature in list(&nodes[id]["features"]) {
                hasher.update(b" ");
                hasher.update(feature.as_str().unwrap_or_default().as_bytes());
            }
            hasher.update(b"\n");
        }
        if let Ok(hash) = hasher.try_finalize() {
            resolutions.insert(start.to_string(), hash.to_string());
        }
    }
    resolutions
}

/// A package whose sources are in the repository.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Package {
    /// Its directory, as a path in the repository. Empty for the root.
    pub dir: String,
    /// Whether it is a member of the workspace. Otherwise it is only here
    /// because a member depends on it by path.
    pub member: bool,
    /// The packages in the repository that it depends on, of any kind:
    /// normal, dev and build.
    pub dependencies: BTreeSet<String>,
    /// Those of them that a package using this one gets as well: all but
    /// the dev-dependencies.
    pub links: BTreeSet<String>,
    /// Its targets that have tests.
    pub targets: Vec<Target>,
    /// Whether it has a library.
    pub library: bool,
    /// A hash over the packages from outside the repository that it is
    /// built with, see `resolutions`. `None` if cargo did not say.
    pub resolution: Option<String>,
}

/// A cargo target that is built into a test binary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// The name of the test binary, see `discover::binary_id`.
    pub id: String,
    /// `lib`, `bin` or `test`.
    pub kind: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Workspace {
    /// The directory of the workspace, as a path in the repository.
    pub root: String,
    /// By name.
    pub packages: BTreeMap<String, Package>,
}

/// What a set of changed files touches.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Modified {
    /// The changed files belong to these packages.
    Packages(BTreeSet<String>),
    /// This file may matter to every package.
    Everything(String),
}

/// Whether `path` is `dir` or below it. Both are paths in the repository.
fn within(path: &[u8], dir: &str) -> bool {
    let dir = dir.as_bytes();
    dir.is_empty() || path == dir || (path.starts_with(dir) && path.get(dir.len()) == Some(&b'/'))
}

impl Workspace {
    /// Whether `path` is a file that changes the build of every package.
    pub fn is_global(&self, path: &[u8]) -> bool {
        let manifest = [self.root.as_bytes(), b"Cargo.toml"].join(&b'/');
        if path == manifest.strip_prefix(b"/").unwrap_or(&manifest) {
            return true;
        }
        // The config file of smartest, which says what tests get.
        let config = crate::config::FILES.iter().any(|file| {
            let file = [self.root.as_bytes(), file.as_bytes()].join(&b'/');
            path == file.strip_prefix(b"/").unwrap_or(&file)
        });
        if config {
            return true;
        }
        GLOBAL.iter().any(|name| {
            // Cargo looks for these in the workspace and in every directory above it.
            let dir = match path.strip_suffix(name.as_bytes()) {
                Some([]) => &[][..],
                Some([dir @ .., b'/']) => dir,
                _ => return false,
            };
            within(self.root.as_bytes(), &String::from_utf8_lossy(dir))
        })
    }

    /// Whether `path` is the lock file of the workspace.
    pub fn is_lock(&self, path: &[u8]) -> bool {
        let lock = [self.root.as_bytes(), b"Cargo.lock"].join(&b'/');
        path == lock.strip_prefix(b"/").unwrap_or(&lock)
    }

    /// The package that `path` belongs to: the one with the closest directory above it.
    pub fn owner(&self, path: &[u8]) -> Option<&str> {
        self.packages
            .iter()
            .filter(|(_, package)| within(path, &package.dir))
            .max_by_key(|(_, package)| package.dir.len())
            .map(|(name, _)| name.as_str())
    }

    /// The packages that the changed files belong to. A file that belongs to
    /// none of them may be read by any of them, so it stands for everything.
    #[cfg(test)]
    pub fn modified<'a>(&self, changed: impl IntoIterator<Item = &'a [u8]>) -> Modified {
        let mut packages = BTreeSet::new();
        for path in changed {
            if self.is_global(path) {
                return Modified::Everything(String::from_utf8_lossy(path).into_owned());
            }
            match self.owner(path) {
                Some(package) => packages.insert(package.to_string()),
                None => return Modified::Everything(String::from_utf8_lossy(path).into_owned()),
            };
        }
        Modified::Packages(packages)
    }

    /// The packages whose code is built into the tests of `package`: itself,
    /// what it depends on in any way, and what those need in turn.
    pub fn closure(&self, package: &str) -> BTreeSet<String> {
        let mut closure = BTreeSet::from([package.to_string()]);
        let Some(start) = self.packages.get(package) else { return closure };
        let mut pending: Vec<&String> = start.dependencies.iter().collect();
        while let Some(name) = pending.pop() {
            if closure.insert(name.clone()) {
                pending.extend(self.packages.get(name).into_iter().flat_map(|p| &p.links));
            }
        }
        closure
    }

    /// The names of the members of the workspace.
    pub fn members(&self) -> BTreeSet<String> {
        let members = self.packages.iter().filter(|(_, package)| package.member);
        members.map(|(name, _)| name.clone()).collect()
    }

    /// Read the workspace from the output of `cargo metadata`, for a
    /// repository that is checked out at `repo_root`. Packages by path that
    /// are outside of the repository are left out: nothing is known about
    /// changes to them.
    pub fn from_metadata(metadata: &Value, repo_root: &Path) -> Result<Self> {
        let repo_root = repo_root.canonicalize().unwrap_or_else(|_| repo_root.to_path_buf());
        // The path of a directory in the repository.
        let relative = |dir: &Path| -> Option<String> {
            let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
            Some(dir.strip_prefix(&repo_root).ok()?.to_str()?.to_string())
        };
        let root = metadata["workspace_root"].as_str().context("no workspace_root")?;
        let Some(root) = relative(Path::new(root)) else {
            bail!("the workspace at {root} is not in the repository at {}", repo_root.display());
        };
        let members: BTreeSet<&str> = metadata["workspace_members"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let resolutions = resolutions(metadata);
        let mut packages = BTreeMap::new();
        for package in metadata["packages"].as_array().into_iter().flatten() {
            // Packages from a registry or from git have a source.
            if !package["source"].is_null() {
                continue;
            }
            let name = package["name"].as_str().context("package without a name")?;
            let manifest =
                package["manifest_path"].as_str().context("package without a manifest")?;
            let Some(dir) = Path::new(manifest).parent().and_then(relative) else {
                continue;
            };
            let local = |dev: bool| -> BTreeSet<String> {
                package["dependencies"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|dependency| dependency["path"].is_string())
                    .filter(|dependency| dev || dependency["kind"] != "dev")
                    .filter_map(|dependency| dependency["name"].as_str())
                    .map(String::from)
                    .collect()
            };
            let mut targets = Vec::new();
            let mut library = false;
            for target in package["targets"].as_array().into_iter().flatten() {
                let kinds = target["kind"].as_array().map_or(&[][..], Vec::as_slice);
                let kind = crate::discover::target_kind(kinds);
                library |= kind == "lib";
                let target_name = target["name"].as_str().unwrap_or_default();
                if target["test"] == true && matches!(kind, "lib" | "bin" | "test") {
                    targets.push(Target {
                        id: crate::discover::binary_id(name, kind, target_name),
                        kind: kind.to_string(),
                        name: target_name.to_string(),
                    });
                }
            }
            let member = package["id"].as_str().is_some_and(|id| members.contains(id));
            let package = Package {
                dir,
                member,
                dependencies: local(true),
                links: local(false),
                targets,
                library,
                resolution: package["id"].as_str().and_then(|id| resolutions.get(id)).cloned(),
            };
            packages.insert(name.to_string(), package);
        }
        // A dependency that was left out cannot be followed.
        let known: BTreeSet<String> = packages.keys().cloned().collect();
        for package in packages.values_mut() {
            package.dependencies.retain(|name| known.contains(name));
            package.links.retain(|name| known.contains(name));
        }
        Ok(Workspace { root, packages })
    }
}

/// The directory of the workspace that `metadata` is about.
pub fn workspace_dir(metadata: &Value) -> Result<&Path> {
    Ok(Path::new(metadata["workspace_root"].as_str().context("no workspace_root")?))
}

/// The output of `cargo metadata` for the workspace of `manifest`, or of
/// the current directory, with all packages it depends on.
pub fn metadata(manifest: Option<&Path>, flags: &Flags) -> Result<Value> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command.args(["metadata", "--format-version", "1"]);
    if let Some(manifest) = manifest {
        command.arg("--manifest-path").arg(manifest);
    }
    flags.apply(&mut command);
    let output = command.stderr(Stdio::inherit()).output().context("running cargo metadata")?;
    if !output.status.success() {
        bail!("cargo metadata failed");
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// A workspace at `root` from (name, directory, dependencies).
    fn workspace(root: &str, packages: &[(&str, &str, &[&str])]) -> Workspace {
        let packages = packages.iter().map(|(name, dir, dependencies)| {
            let package = Package {
                dir: dir.to_string(),
                member: true,
                dependencies: set(dependencies),
                links: set(dependencies),
                ..Default::default()
            };
            (name.to_string(), package)
        });
        Workspace { root: root.to_string(), packages: packages.collect() }
    }

    /// `core` at the bottom, `util` on its own, `app` on top of both, and
    /// `cli` on top of `app`.
    fn layered() -> Workspace {
        workspace(
            "",
            &[
                ("core", "crates/core", &[]),
                ("util", "crates/util", &[]),
                ("app", "crates/app", &["core", "util"]),
                ("cli", "crates/cli", &["app"]),
            ],
        )
    }

    fn modified(workspace: &Workspace, paths: &[&str]) -> Modified {
        workspace.modified(paths.iter().map(|path| path.as_bytes()))
    }

    fn packages(names: &[&str]) -> Modified {
        Modified::Packages(set(names))
    }

    fn everything(path: &str) -> Modified {
        Modified::Everything(path.to_string())
    }

    #[test]
    fn no_changes_modify_nothing() {
        assert_eq!(modified(&layered(), &[]), packages(&[]));
    }

    #[test]
    fn a_file_belongs_to_the_package_it_is_in() {
        let workspace = layered();
        assert_eq!(modified(&workspace, &["crates/core/src/lib.rs"]), packages(&["core"]));
        assert_eq!(modified(&workspace, &["crates/core/Cargo.toml"]), packages(&["core"]));
        let paths =
            ["crates/app/tests/data/a.json", "crates/util/build.rs", "crates/app/README.md"];
        assert_eq!(modified(&workspace, &paths), packages(&["app", "util"]));
    }

    #[test]
    fn a_name_that_only_starts_like_a_package_directory_is_not_in_it() {
        let workspace = layered();
        assert_eq!(
            modified(&workspace, &["crates/core-extra/x.rs"]),
            everything("crates/core-extra/x.rs")
        );
        assert_eq!(modified(&workspace, &["crates/core"]), packages(&["core"]));
    }

    #[test]
    fn the_closest_package_owns_a_file() {
        let workspace = workspace(
            "",
            &[("root", "", &[]), ("inner", "inner", &[]), ("deep", "inner/sub/deep", &[])],
        );
        assert_eq!(modified(&workspace, &["src/lib.rs"]), packages(&["root"]));
        assert_eq!(modified(&workspace, &["README.md"]), packages(&["root"]));
        assert_eq!(modified(&workspace, &["inner/src/lib.rs"]), packages(&["inner"]));
        assert_eq!(modified(&workspace, &["inner/sub/x.rs"]), packages(&["inner"]));
        assert_eq!(modified(&workspace, &["inner/sub/deep/x.rs"]), packages(&["deep"]));
    }

    #[test]
    fn a_file_outside_of_all_packages_stands_for_everything() {
        let workspace = layered();
        assert_eq!(modified(&workspace, &["README.md"]), everything("README.md"));
        assert_eq!(
            modified(&workspace, &["crates/shared/data.json"]),
            everything("crates/shared/data.json")
        );
        let paths = ["crates/core/src/lib.rs", ".github/workflows/ci.yml"];
        assert_eq!(modified(&workspace, &paths), everything(".github/workflows/ci.yml"));
    }

    #[test]
    fn files_that_configure_the_build_stand_for_everything() {
        // Also with a package at the root, which would own them otherwise.
        let workspace = workspace("", &[("root", "", &[]), ("inner", "inner", &[])]);
        for path in [
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain",
            "rust-toolchain.toml",
            ".cargo/config.toml",
            ".cargo/config",
            "smartest.toml",
            ".config/smartest.toml",
        ] {
            assert_eq!(modified(&workspace, &[path]), everything(path));
        }
        assert_eq!(modified(&workspace, &["inner/smartest.toml"]), packages(&["inner"]));
        // The same names further down are files of a package.
        assert_eq!(modified(&workspace, &["inner/Cargo.toml"]), packages(&["inner"]));
        assert_eq!(modified(&workspace, &["inner/Cargo.lock"]), packages(&["inner"]));
        assert_eq!(modified(&workspace, &["inner/.cargo/config.toml"]), packages(&["inner"]));
        assert_eq!(modified(&workspace, &["not-Cargo.lock"]), packages(&["root"]));
    }

    #[test]
    fn a_workspace_below_the_root_of_the_repository() {
        let workspace = workspace(
            "backend",
            &[("api", "backend/api", &[]), ("db", "backend/db", &[]), ("root", "backend", &[])],
        );
        assert_eq!(modified(&workspace, &["backend/api/src/lib.rs"]), packages(&["api"]));
        assert_eq!(modified(&workspace, &["backend/src/lib.rs"]), packages(&["root"]));
        assert_eq!(modified(&workspace, &["backend/Cargo.toml"]), everything("backend/Cargo.toml"));
        assert_eq!(modified(&workspace, &["backend/Cargo.lock"]), everything("backend/Cargo.lock"));
        // Cargo reads these from the directories above the workspace too.
        assert_eq!(modified(&workspace, &[".cargo/config.toml"]), everything(".cargo/config.toml"));
        assert_eq!(
            modified(&workspace, &["rust-toolchain.toml"]),
            everything("rust-toolchain.toml")
        );
        // A manifest above it is not the one of this workspace, but it is outside of all packages.
        assert_eq!(modified(&workspace, &["Cargo.toml"]), everything("Cargo.toml"));
        assert_eq!(modified(&workspace, &["frontend/index.js"]), everything("frontend/index.js"));
        // A sibling directory with a name that starts the same.
        assert_eq!(
            modified(&workspace, &["backend2/.cargo/config.toml"]),
            everything("backend2/.cargo/config.toml")
        );
    }

    #[test]
    fn closure_follows_dev_dependencies_one_step_only() {
        // `top` tests with `helper`, which tests with `fixtures` itself.
        let mut workspace = workspace(
            "",
            &[
                ("top", "top", &["base", "helper"]),
                ("base", "base", &["deep"]),
                ("deep", "deep", &[]),
                ("helper", "helper", &["fixtures"]),
                ("fixtures", "fixtures", &[]),
            ],
        );
        workspace.packages.get_mut("helper").unwrap().links.clear();
        assert_eq!(workspace.closure("top"), set(&["top", "base", "deep", "helper"]));
        assert_eq!(workspace.closure("helper"), set(&["helper", "fixtures"]));
        assert_eq!(workspace.closure("deep"), set(&["deep"]));
        assert_eq!(workspace.closure("unknown"), set(&["unknown"]));
    }

    /// `app` uses `core` and `serde`, `core` uses `itoa` and, for its
    /// tests only, `rand`.
    fn resolved(serde: &str, serde_features: &[&str], rand: &str) -> BTreeMap<String, String> {
        let dep = |pkg: &str, kind: Value| json!({ "pkg": pkg, "dep_kinds": [{ "kind": kind }] });
        let (serde, rand) = (format!("registry#serde@{serde}"), format!("registry#rand@{rand}"));
        resolutions(&json!({
            "packages": [
                { "id": "path#app", "source": null },
                { "id": "path#core", "source": null },
                { "id": serde, "source": "registry" },
                { "id": "registry#itoa@1.0.0", "source": "registry" },
                { "id": rand, "source": "registry" },
            ],
            "resolve": { "nodes": [
                { "id": "path#app", "features": [], "deps": [
                    dep("path#core", Value::Null), dep(&serde, Value::Null),
                ] },
                { "id": "path#core", "features": [], "deps": [
                    dep("registry#itoa@1.0.0", json!("build")), dep(&rand, json!("dev")),
                ] },
                { "id": serde, "features": serde_features, "deps": [] },
                { "id": "registry#itoa@1.0.0", "features": [], "deps": [] },
                { "id": rand, "features": [], "deps": [] },
            ] },
        }))
    }

    #[test]
    fn resolutions_cover_the_features_of_packages_in_the_repository() {
        // `app` uses `core`. The ids have the path of the checkout.
        let resolved = |checkout: &str, features: &[&str]| {
            let (app, core) =
                (format!("path+file://{checkout}/app"), format!("path+file://{checkout}/core"));
            let hashes = resolutions(&json!({
                "packages": [
                    { "id": app, "name": "app", "source": null },
                    { "id": core, "name": "core", "source": null },
                ],
                "resolve": { "nodes": [
                    { "id": app, "features": [], "deps": [{ "pkg": core, "dep_kinds": [{ "kind": null }] }] },
                    { "id": core, "features": features, "deps": [] },
                ] },
            }));
            (hashes[&app].clone(), hashes[&core].clone())
        };
        let base = resolved("/one", &[]);
        assert_eq!(base, resolved("/two", &[]));
        let extra = resolved("/one", &["extra"]);
        assert!(extra.0 != base.0 && extra.1 != base.1);
    }

    #[test]
    fn resolutions_cover_what_a_package_is_built_with() {
        let base = resolved("1.0.0", &["std"], "0.8.0");
        assert_eq!(base.keys().collect::<Vec<_>>(), ["path#app", "path#core"]);
        assert_eq!(base, resolved("1.0.0", &["std"], "0.8.0"));
        // Another version or feature of `serde` only concerns `app`.
        for other in
            [resolved("1.0.1", &["std"], "0.8.0"), resolved("1.0.0", &["std", "derive"], "0.8.0")]
        {
            assert_ne!(other["path#app"], base["path#app"]);
            assert_eq!(other["path#core"], base["path#core"]);
        }
        // A dev-dependency of `core` is not part of what `app` is built with.
        let other = resolved("1.0.0", &["std"], "0.9.0");
        assert_eq!(other["path#app"], base["path#app"]);
        assert_ne!(other["path#core"], base["path#core"]);
        // Without a resolution, nothing is known.
        assert!(
            resolutions(&json!({ "packages": [{ "id": "path#app", "source": null }] })).is_empty()
        );
    }

    fn sample_metadata() -> Value {
        json!({
            "workspace_root": "/repo/backend",
            "workspace_members": ["path+file:///repo/backend/api#0.1.0", "path+file:///repo/backend/db#0.1.0"],
            "packages": [
                {
                    "name": "api",
                    "id": "path+file:///repo/backend/api#0.1.0",
                    "source": null,
                    "manifest_path": "/repo/backend/api/Cargo.toml",
                    "targets": [
                        { "kind": ["lib"], "name": "api", "test": true },
                        { "kind": ["bin"], "name": "server", "test": true },
                        { "kind": ["bin"], "name": "untested", "test": false },
                        { "kind": ["test"], "name": "http", "test": true },
                        { "kind": ["example"], "name": "demo", "test": false },
                        { "kind": ["bench"], "name": "speed", "test": false },
                        { "kind": ["custom-build"], "name": "build-script-build", "test": false }
                    ],
                    "dependencies": [
                        { "name": "db", "kind": null, "path": "/repo/backend/db" },
                        { "name": "serde", "kind": null },
                        { "name": "fixtures", "kind": "dev", "path": "/repo/shared/fixtures" },
                        { "name": "elsewhere", "kind": "build", "path": "/other/elsewhere" }
                    ]
                },
                {
                    "name": "db",
                    "id": "path+file:///repo/backend/db#0.1.0",
                    "source": null,
                    "manifest_path": "/repo/backend/db/Cargo.toml",
                    "dependencies": []
                },
                {
                    "name": "fixtures",
                    "id": "path+file:///repo/shared/fixtures#0.1.0",
                    "source": null,
                    "manifest_path": "/repo/shared/fixtures/Cargo.toml",
                    "dependencies": []
                },
                {
                    "name": "elsewhere",
                    "id": "path+file:///other/elsewhere#0.1.0",
                    "source": null,
                    "manifest_path": "/other/elsewhere/Cargo.toml",
                    "dependencies": []
                },
                {
                    "name": "serde",
                    "id": "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0",
                    "source": "registry+https://github.com/rust-lang/crates.io-index",
                    "manifest_path": "/home/me/.cargo/registry/src/x/serde-1.0.0/Cargo.toml",
                    "dependencies": []
                }
            ]
        })
    }

    #[test]
    fn workspace_from_metadata() {
        let workspace = Workspace::from_metadata(&sample_metadata(), Path::new("/repo")).unwrap();
        assert_eq!(workspace.root, "backend");
        assert_eq!(workspace.members(), set(&["api", "db"]));
        // A package by path is there without being a member. One outside
        // of the repository and one from a registry are not.
        assert_eq!(
            workspace.packages.keys().cloned().collect::<BTreeSet<_>>(),
            set(&["api", "db", "fixtures"])
        );
        assert_eq!(workspace.packages["api"].dir, "backend/api");
        assert_eq!(workspace.packages["fixtures"].dir, "shared/fixtures");
        assert!(!workspace.packages["fixtures"].member);
        // Dependencies of every kind, as far as they are in the repository.
        assert_eq!(workspace.packages["api"].dependencies, set(&["db", "fixtures"]));
        // A package that uses `api` does not get its dev-dependencies.
        assert_eq!(workspace.packages["api"].links, set(&["db"]));
        // The targets with tests, by the name of their test binary.
        let ids: Vec<&str> =
            workspace.packages["api"].targets.iter().map(|target| target.id.as_str()).collect();
        assert_eq!(ids, ["api", "api::server", "api::http"]);
        assert!(workspace.packages["api"].library);
        assert!(!workspace.packages["db"].library);
        // A change to the package by path reaches the member that uses it.
        assert_eq!(modified(&workspace, &["shared/fixtures/data.json"]), packages(&["fixtures"]));
        assert!(workspace.closure("api").contains("fixtures"));
    }

    #[test]
    fn a_workspace_outside_of_the_repository_is_an_error() {
        assert!(
            Workspace::from_metadata(&sample_metadata(), Path::new("/somewhere/else")).is_err()
        );
    }

    #[test]
    fn workspace_of_this_repository() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let metadata = metadata(Some(&root.join("Cargo.toml")), &Flags::default()).unwrap();
        let workspace = Workspace::from_metadata(&metadata, root).unwrap();
        assert_eq!(workspace.root, "");
        assert_eq!(workspace.members(), set(&["cargo-smartest"]));
        assert_eq!(workspace.packages["cargo-smartest"].dir, "");
        assert_eq!(modified(&workspace, &["src/main.rs"]), packages(&["cargo-smartest"]));
        assert_eq!(modified(&workspace, &["Cargo.lock"]), everything("Cargo.lock"));
    }
}

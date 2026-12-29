//! From changed files to the packages that have to be tested again.

use anyhow::{Context as _, Result, bail};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Stdio};

/// Files that change the build of every package, when they are in the
/// directory of the workspace or in one above it.
const GLOBAL: [&str; 5] =
    ["Cargo.lock", "rust-toolchain", "rust-toolchain.toml", ".cargo/config", ".cargo/config.toml"];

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
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Workspace {
    /// The directory of the workspace, as a path in the repository.
    pub root: String,
    /// By name.
    pub packages: BTreeMap<String, Package>,
}

/// What a set of changed files touches.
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
    fn is_global(&self, path: &[u8]) -> bool {
        let manifest = [self.root.as_bytes(), b"Cargo.toml"].join(&b'/');
        if path == manifest.strip_prefix(b"/").unwrap_or(&manifest) {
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

    /// The modified packages and every package that depends on one of them,
    /// directly or through others.
    pub fn affected(&self, modified: &BTreeSet<String>) -> BTreeSet<String> {
        let mut affected: BTreeSet<String> =
            modified.iter().filter(|name| self.packages.contains_key(*name)).cloned().collect();
        loop {
            let more: Vec<String> = self
                .packages
                .iter()
                .filter(|(name, package)| {
                    !affected.contains(*name) && !package.dependencies.is_disjoint(&affected)
                })
                .map(|(name, _)| name.clone())
                .collect();
            if more.is_empty() {
                return affected;
            }
            affected.extend(more);
        }
    }

    /// The shortest way from `from` to one of `targets` along dependencies,
    /// both ends included. Just `from` if it is one of them.
    pub fn route(&self, from: &str, targets: &BTreeSet<String>) -> Option<Vec<String>> {
        let mut routes = vec![vec![from.to_string()]];
        let mut seen = BTreeSet::from([from.to_string()]);
        while !routes.is_empty() {
            let mut next = Vec::new();
            for route in routes {
                let last = route.last().expect("a route has a start");
                if targets.contains(last) {
                    return Some(route);
                }
                for dependency in self.packages.get(last).into_iter().flat_map(|p| &p.dependencies)
                {
                    if seen.insert(dependency.clone()) {
                        next.push(route.iter().cloned().chain([dependency.clone()]).collect());
                    }
                }
            }
            routes = next;
        }
        None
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
            let dependencies = package["dependencies"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|dependency| dependency["path"].is_string())
                .filter_map(|dependency| dependency["name"].as_str())
                .map(String::from)
                .collect();
            let member = package["id"].as_str().is_some_and(|id| members.contains(id));
            packages.insert(name.to_string(), Package { dir, member, dependencies });
        }
        // A dependency that was left out cannot be followed.
        let known: BTreeSet<String> = packages.keys().cloned().collect();
        for package in packages.values_mut() {
            package.dependencies.retain(|name| known.contains(name));
        }
        Ok(Workspace { root, packages })
    }
}

/// The output of `cargo metadata` for the workspace of `manifest`, or of
/// the current directory, with all packages it depends on.
pub fn metadata(manifest: Option<&Path>) -> Result<Value> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command.args(["metadata", "--format-version", "1"]);
    if let Some(manifest) = manifest {
        command.arg("--manifest-path").arg(manifest);
    }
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
            let package =
                Package { dir: dir.to_string(), member: true, dependencies: set(dependencies) };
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
        ] {
            assert_eq!(modified(&workspace, &[path]), everything(path));
        }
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
    fn affected_are_the_modified_and_all_that_depend_on_them() {
        let workspace = layered();
        assert_eq!(workspace.affected(&set(&[])), set(&[]));
        assert_eq!(workspace.affected(&set(&["cli"])), set(&["cli"]));
        assert_eq!(workspace.affected(&set(&["app"])), set(&["app", "cli"]));
        assert_eq!(workspace.affected(&set(&["util"])), set(&["util", "app", "cli"]));
        assert_eq!(workspace.affected(&set(&["core"])), set(&["core", "app", "cli"]));
        assert_eq!(
            workspace.affected(&set(&["core", "util"])),
            set(&["core", "util", "app", "cli"])
        );
    }

    #[test]
    fn route_is_the_shortest_way_along_dependencies() {
        let workspace = layered();
        let route = |from: &str, targets: &[&str]| workspace.route(from, &set(targets));
        assert_eq!(route("core", &["core"]), Some(vec!["core".to_string()]));
        assert_eq!(route("cli", &["core"]), Some(vec!["cli".into(), "app".into(), "core".into()]));
        assert_eq!(route("cli", &["core", "app"]), Some(vec!["cli".into(), "app".into()]));
        assert_eq!(route("core", &["cli"]), None);
        assert_eq!(route("util", &[]), None);
        // A cycle does not keep it going forever.
        let cyclic = workspace_of(&[("a", &["b"]), ("b", &["a"]), ("c", &[])]);
        assert_eq!(cyclic.route("a", &set(&["c"])), None);
    }

    fn workspace_of(packages: &[(&str, &[&str])]) -> Workspace {
        let packages: Vec<(&str, &str, &[&str])> =
            packages.iter().map(|(name, dependencies)| (*name, *name, *dependencies)).collect();
        workspace("", &packages)
    }

    #[test]
    fn affected_copes_with_cycles_and_unknown_names() {
        // A dev-dependency can point back at a package that depends on this one.
        let workspace = workspace("", &[("a", "a", &["b"]), ("b", "b", &["a"]), ("c", "c", &[])]);
        assert_eq!(workspace.affected(&set(&["a"])), set(&["a", "b"]));
        assert_eq!(workspace.affected(&set(&["gone"])), set(&[]));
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
        // A change to the package by path reaches the member that uses it.
        assert_eq!(modified(&workspace, &["shared/fixtures/data.json"]), packages(&["fixtures"]));
        assert_eq!(workspace.affected(&set(&["fixtures"])), set(&["fixtures", "api"]));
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
        let metadata = metadata(Some(&root.join("Cargo.toml"))).unwrap();
        let workspace = Workspace::from_metadata(&metadata, root).unwrap();
        assert_eq!(workspace.root, "");
        assert_eq!(workspace.members(), set(&["cargo-smartest"]));
        assert_eq!(workspace.packages["cargo-smartest"].dir, "");
        assert_eq!(modified(&workspace, &["src/main.rs"]), packages(&["cargo-smartest"]));
        assert_eq!(modified(&workspace, &["Cargo.lock"]), everything("Cargo.lock"));
    }
}

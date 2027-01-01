//! Which features each package is built with. Cargo decides that for the
//! packages it is asked to build: a package can get fewer features in a
//! build of some members than in a build of the whole workspace. A run
//! that skips targets has to test the binaries that a run of everything
//! would test, so a narrowed build is only used if it gives every package
//! the features of the whole workspace.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Stdio};

/// The features to build with, as the options of cargo with these names.
/// They apply to the whole workspace, whatever is tested.
#[derive(clap::Args, Clone, Debug, Default)]
pub struct Flags {
    /// Features to turn on, as `name` or `package/name`, separated by
    /// commas or spaces
    #[arg(short = 'F', long, value_name = "FEATURES")]
    pub features: Vec<String>,
    /// Turn on all features of all packages
    #[arg(long)]
    pub all_features: bool,
    /// Do not turn on the `default` feature
    #[arg(long)]
    pub no_default_features: bool,
}

impl Flags {
    /// The features that were named, each once and in order.
    fn names(&self) -> BTreeSet<&str> {
        let parts = self.features.iter().flat_map(|list| list.split([',', ' ']));
        parts.filter(|name| !name.is_empty()).collect()
    }

    /// Hand the options on to cargo.
    pub fn apply(&self, cmd: &mut Command) {
        let names: Vec<&str> = self.names().into_iter().collect();
        if !names.is_empty() {
            cmd.arg("--features").arg(names.join(","));
        }
        if self.all_features {
            cmd.arg("--all-features");
        }
        if self.no_default_features {
            cmd.arg("--no-default-features");
        }
    }

    /// What tells these options from others, however they were written.
    /// Empty without options.
    pub fn key(&self) -> String {
        let mut parts = Vec::new();
        if self.all_features {
            parts.push("all-features".to_string());
        }
        if self.no_default_features {
            parts.push("no-default-features".to_string());
        }
        let names: Vec<&str> = self.names().into_iter().collect();
        if !names.is_empty() && !self.all_features {
            parts.push(format!("features {}", names.join(",")));
        }
        parts.join(" ")
    }
}

/// Packages as `name vVERSION`, each with a list of features it is built
/// with. A package can be built more than once, with different features.
pub type Features = BTreeSet<(String, String)>;

/// What `cargo tree` printed with the format `{p}|{f}`.
pub fn parse(text: &str) -> Features {
    let mut features = Features::new();
    for line in text.lines() {
        let Some((package, list)) = line.split_once('|') else { continue };
        // `name v1.0.0 (/path)` or `name v1.0.0 (proc-macro)`.
        let package = package.split(" (").next().unwrap_or(package).trim();
        // A package that was printed before is marked with `(*)`.
        let list = list.split(' ').next().unwrap_or_default();
        let mut list: Vec<&str> = list.split(',').filter(|name| !name.is_empty()).collect();
        list.sort();
        features.insert((package.to_string(), list.join(",")));
    }
    features
}

/// The features in a build of `packages` for testing, or of the whole
/// workspace if there are none.
pub fn resolve(
    manifest: Option<&Path>,
    flags: &Flags,
    packages: &BTreeSet<String>,
) -> Result<Features> {
    let mut cmd = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    cmd.args(["tree", "--prefix", "none", "--format", "{p}|{f}", "--edges", "normal,build,dev"]);
    if let Some(manifest) = manifest {
        cmd.arg("--manifest-path").arg(manifest);
    }
    if packages.is_empty() {
        cmd.arg("--workspace");
    }
    for package in packages {
        cmd.arg("-p").arg(package);
    }
    flags.apply(&mut cmd);
    let output = cmd.stderr(Stdio::null()).output().context("running cargo tree")?;
    if !output.status.success() {
        bail!("cargo tree failed");
    }
    Ok(parse(&String::from_utf8_lossy(&output.stdout)))
}

/// For each member of the workspace, the packages that a build of it can
/// contain, as `name vVERSION`.
pub fn reach(metadata: &Value) -> BTreeMap<String, BTreeSet<String>> {
    fn list(value: &Value) -> &[Value] {
        value.as_array().map_or(&[][..], Vec::as_slice)
    }
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let names: BTreeMap<&str, (String, String)> = list(&metadata["packages"])
        .iter()
        .filter_map(|package| {
            let key = format!("{} v{}", text(&package["name"]), text(&package["version"]));
            Some((package["id"].as_str()?, (text(&package["name"]), key)))
        })
        .collect();
    let nodes: BTreeMap<&str, &Value> = list(&metadata["resolve"]["nodes"])
        .iter()
        .filter_map(|node| Some((node["id"].as_str()?, node)))
        .collect();
    let mut reach = BTreeMap::new();
    for member in list(&metadata["workspace_members"]).iter().filter_map(Value::as_str) {
        let mut reached = BTreeSet::from([member]);
        let mut pending = vec![member];
        while let Some(id) = pending.pop() {
            let deps = nodes.get(id).map_or(&[][..], |node| list(&node["deps"]));
            for to in deps.iter().filter_map(|dep| dep["pkg"].as_str()) {
                if reached.insert(to) {
                    pending.push(to);
                }
            }
        }
        if let Some((name, _)) = names.get(member) {
            let keys = reached.iter().filter_map(|id| names.get(id)).map(|(_, key)| key.clone());
            reach.insert(name.clone(), keys.collect());
        }
    }
    reach
}

/// The packages to build so that `packages` are built with the features
/// in `want`, those of the whole workspace: `packages`, and as few others
/// as it takes. Empty for the whole workspace. `resolve` gives the
/// features in a build of some packages.
pub fn widen(
    want: &Features,
    packages: &BTreeSet<String>,
    reach: &BTreeMap<String, BTreeSet<String>>,
    mut resolve: impl FnMut(&BTreeSet<String>) -> Result<Features>,
) -> Result<BTreeSet<String>> {
    let mut packages = packages.clone();
    while !packages.is_empty() {
        let have = resolve(&packages)?;
        let off: BTreeSet<&String> = have.difference(want).map(|(package, _)| package).collect();
        if off.is_empty() {
            break;
        }
        // A member that builds such a package can ask for its features.
        let before = packages.len();
        for (member, reached) in reach {
            // Not the package itself: it is built as others ask.
            let other = |package: &str| {
                package.strip_prefix(member.as_str()).is_none_or(|rest| !rest.starts_with(" v"))
            };
            if off.iter().any(|package| other(package) && reached.contains(*package)) {
                packages.insert(member.clone());
            }
        }
        if packages.len() == before || packages.len() == reach.len() {
            packages.clear();
        }
    }
    Ok(packages)
}

/// The packages among `built`, by id and with their features as cargo
/// reported them for each artifact, that were not built as in `want`.
pub fn off(metadata: &Value, want: &Features, built: &BTreeSet<(String, String)>) -> Vec<String> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let names: BTreeMap<String, String> = metadata["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|package| {
            let key = format!("{} v{}", text(&package["name"]), text(&package["version"]));
            (text(&package["id"]), key)
        })
        .collect();
    let mut off = BTreeSet::new();
    for (id, features) in built {
        let Some(package) = names.get(id) else { continue };
        if !want.contains(&(package.clone(), features.clone())) {
            off.insert(package.clone());
        }
    }
    off.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn features(list: &[(&str, &str)]) -> Features {
        list.iter().map(|(package, features)| (package.to_string(), features.to_string())).collect()
    }

    #[test]
    fn flags_are_told_apart_by_what_they_mean() {
        let flags = |features: &[&str], all: bool, no_default: bool| Flags {
            features: features.iter().map(|name| name.to_string()).collect(),
            all_features: all,
            no_default_features: no_default,
        };
        assert_eq!(Flags::default().key(), "");
        assert_eq!(flags(&["b,a", "core/x a"], false, false).key(), "features a,b,core/x");
        assert_eq!(flags(&["a"], false, true).key(), "no-default-features features a");
        // With all features on, naming some adds nothing.
        assert_eq!(flags(&["a"], true, false).key(), "all-features");
        let mut cmd = Command::new("cargo");
        flags(&["b,a", "c"], false, true).apply(&mut cmd);
        let args: Vec<_> = cmd.get_args().map(|arg| arg.to_str().unwrap()).collect();
        assert_eq!(args, ["--features", "a,b,c", "--no-default-features"]);
    }

    #[test]
    fn parse_reads_packages_and_features() {
        let text = "app v0.1.0 (/repo/app)|\ncore v0.1.0 (/repo/core)|extra,default\n\n\
                    serde v1.0.0|std,derive (*)\nmacros v0.2.0 (proc-macro)|\n[dev-dependencies]\n";
        let expected = [
            ("app v0.1.0", ""),
            ("core v0.1.0", "default,extra"),
            ("serde v1.0.0", "derive,std"),
            ("macros v0.2.0", ""),
        ];
        assert_eq!(parse(text), features(&expected));
    }

    /// `app` turns on `core/extra`, `util` uses `core` without it, and
    /// `tool` stands alone.
    fn resolve(packages: &BTreeSet<String>) -> Result<Features> {
        let mut have = Features::new();
        for package in packages.iter().filter(|package| *package != "core") {
            have.insert((format!("{package} v0.1.0"), String::new()));
        }
        if packages.contains("app") {
            have.insert(("core v0.1.0".to_string(), "extra".to_string()));
        } else if packages.contains("core") || packages.contains("util") {
            have.insert(("core v0.1.0".to_string(), String::new()));
        }
        Ok(have)
    }

    fn widened(packages: &[&str]) -> Vec<String> {
        let members = ["app", "core", "tool", "util"];
        let want = resolve(&set(&members)).unwrap();
        let reach: BTreeMap<String, BTreeSet<String>> = members
            .iter()
            .map(|member| {
                let mut reached = set(&[&format!("{member} v0.1.0")]);
                if ["app", "util"].contains(member) {
                    reached.insert("core v0.1.0".to_string());
                }
                (member.to_string(), reached)
            })
            .collect();
        widen(&want, &set(packages), &reach, resolve).unwrap().into_iter().collect()
    }

    #[test]
    fn widen_adds_the_members_that_turn_features_on() {
        // Nothing to add where the features are those of the workspace.
        assert_eq!(widened(&["tool"]), ["tool"]);
        assert_eq!(widened(&["app"]), ["app"]);
        // Alone, `core` and `util` would get `core` without `extra`.
        assert_eq!(widened(&["core"]), ["app", "core", "util"]);
        assert_eq!(widened(&["tool", "util"]), ["app", "tool", "util"]);
        // All members is the whole workspace, and so is nothing.
        assert_eq!(widened(&["core", "tool"]), [""; 0]);
        assert_eq!(widened(&[]), [""; 0]);
    }

    #[test]
    fn reach_follows_dependencies_from_each_member() {
        let package = |id: &str, name: &str| json!({ "id": id, "name": name, "version": "1.0.0" });
        let node = |id: &str, deps: &[&str]| {
            let deps: Vec<Value> = deps.iter().map(|dep| json!({ "pkg": dep })).collect();
            json!({ "id": id, "deps": deps })
        };
        let metadata = json!({
            "workspace_members": ["p#app", "p#core"],
            "packages": [package("p#app", "app"), package("p#core", "core"), package("r#serde", "serde")],
            "resolve": { "nodes": [
                node("p#app", &["p#core"]), node("p#core", &["r#serde"]), node("r#serde", &[]),
            ] },
        });
        let reach = reach(&metadata);
        assert_eq!(reach["app"], set(&["app v1.0.0", "core v1.0.0", "serde v1.0.0"]));
        assert_eq!(reach["core"], set(&["core v1.0.0", "serde v1.0.0"]));
    }

    #[test]
    fn off_names_what_was_built_with_other_features() {
        let metadata = json!({ "packages": [
            { "id": "p#core", "name": "core", "version": "0.1.0" },
            { "id": "r#serde", "name": "serde", "version": "1.0.0" },
        ] });
        let want = features(&[("core v0.1.0", "extra"), ("serde v1.0.0", "derive,std")]);
        let built = |core: &str| {
            BTreeSet::from([
                ("p#core".to_string(), core.to_string()),
                ("r#serde".to_string(), "derive,std".to_string()),
                ("unknown".to_string(), String::new()),
            ])
        };
        assert_eq!(off(&metadata, &want, &built("extra")), [""; 0]);
        assert_eq!(off(&metadata, &want, &built("")), ["core v0.1.0"]);
    }
}

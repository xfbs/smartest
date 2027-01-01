//! What a test result depends on besides the files in the repository: the
//! compiler, the target and some of the environment.

use crate::db::Context;
use anyhow::{Context as _, Result, bail};
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;

/// Variables that change what is built or how. Tests get them, and a
/// result only counts for runs where they have the same values. A name
/// may contain `*`, which stands for any number of characters.
pub const DEFAULT_HASH: [&str; 18] = [
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "RUSTUP_TOOLCHAIN",
    "RUSTC_BOOTSTRAP",
    "CARGO_BUILD_*",
    "CARGO_PROFILE_*",
    "CARGO_TARGET_*",
    // What build scripts compile C and C++ code with.
    "CC",
    "CXX",
    "AR",
    "CFLAGS",
    "CXXFLAGS",
    "LDFLAGS",
    "CC_*",
    "CXX_*",
    "AR_*",
    "CFLAGS_*",
    "CXXFLAGS_*",
];

/// Variables that match one of the patterns above, but only say where the
/// build happens and how fast.
const NOT_HASHED: [&str; 3] = ["CARGO_BUILD_JOBS", "CARGO_BUILD_TARGET_DIR", "CARGO_TARGET_DIR"];

/// The version of the rules that decide what is tested. A result that was
/// remembered under other rules does not count: it may be one that these
/// rules would not have remembered.
pub const RULES: u32 = 4;

/// Variables that tests get, and that are taken not to change a result:
/// where things are, who runs them, and how output looks.
pub const DEFAULT_PASS: [&str; 38] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "TMP",
    "TEMP",
    "TERM",
    "COLORTERM",
    "NO_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "FORCE_COLOR",
    "LANG",
    "LANGUAGE",
    "LC_*",
    "TZ",
    "XDG_*",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "LD_LIBRARY_PATH",
    "LD_PRELOAD",
    "CARGO",
    "CARGO_HOME",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_TARGET_DIR",
    "CARGO_BUILD_JOBS",
    "RUSTUP_HOME",
    "RUSTC",
    "RUSTC_WRAPPER",
    "RUSTDOC",
    "RUST_BACKTRACE",
    "RUST_LIB_BACKTRACE",
    "RUST_MIN_STACK",
    "RUST_TEST_*",
    "SMARTEST_*",
    "NEXTEST_*",
];

/// Which variables of the environment tests get. All others are removed,
/// so that a variable nobody thought of cannot change a result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Env {
    /// Handed to tests, and not part of the context of a result.
    pub pass: Vec<String>,
    /// Handed to tests, and part of the context of a result.
    pub hash: Vec<String>,
}

impl Default for Env {
    fn default() -> Self {
        Env {
            pass: DEFAULT_PASS.iter().map(|name| name.to_string()).collect(),
            hash: DEFAULT_HASH.iter().map(|name| name.to_string()).collect(),
        }
    }
}

impl Env {
    /// A hash over the variables in `env` that are part of the context.
    pub fn hash(&self, env: impl IntoIterator<Item = (OsString, OsString)>) -> Result<String> {
        env_hash(self.hash.iter().map(String::as_str), env)
    }

    /// The variables in `env` that tests get, and the names of the others.
    pub fn filter(
        &self,
        env: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> (Vec<(OsString, OsString)>, Vec<String>) {
        let (mut kept, mut removed) = (Vec::new(), Vec::new());
        for (name, value) in env {
            let listed = name.to_str().is_some_and(|name| {
                self.pass.iter().chain(&self.hash).any(|pattern| matches(pattern, name))
            });
            if listed {
                kept.push((name, value));
            } else {
                removed.push(name.to_string_lossy().into_owned());
            }
        }
        removed.sort();
        (kept, removed)
    }
}

/// Whether `name` matches `pattern`, in which `*` stands for any number of characters.
fn matches(pattern: &str, name: &str) -> bool {
    let Some((prefix, rest)) = pattern.split_once('*') else {
        return pattern == name;
    };
    let Some(name) = name.strip_prefix(prefix) else {
        return false;
    };
    (0..=name.len()).filter(|at| name.is_char_boundary(*at)).any(|at| matches(rest, &name[at..]))
}

/// A hash over the variables in `env` whose name matches one of `patterns`,
/// with their values. A variable that is not set differs from an empty one.
pub fn env_hash<'a>(
    patterns: impl IntoIterator<Item = &'a str> + Clone,
    env: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<String> {
    let mut selected: Vec<(OsString, OsString)> = env
        .into_iter()
        .filter(|(name, _)| {
            name.to_str().is_some_and(|name| {
                patterns.clone().into_iter().any(|pattern| matches(pattern, name))
            })
        })
        .collect();
    selected.retain(|(name, _)| !NOT_HASHED.iter().any(|other| name == other));
    selected.sort();
    selected.dedup_by(|a, b| a.0 == b.0);
    let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
    hasher.update(format!("rules {RULES}\0").as_bytes());
    for (name, value) in selected {
        // A name has no `=` in it and a value no zero byte, so no two
        // environments give the same bytes.
        hasher.update(name.as_bytes());
        hasher.update(b"=");
        hasher.update(value.as_bytes());
        hasher.update(b"\0");
    }
    Ok(hasher.try_finalize()?.to_string())
}

/// The toolchain and the host triple from the output of `rustc -vV`.
fn parse_version(output: &str) -> Result<(String, String)> {
    let field = |name: &str| {
        output
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
            .with_context(|| format!("no {name} in the output of rustc -vV"))
    };
    Ok((format!("{} ({})", field("release")?, field("commit-hash")?), field("host")?.to_string()))
}

/// The compiler that cargo uses in `dir`, as (toolchain, host triple).
pub fn toolchain(dir: &Path) -> Result<(String, String)> {
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    // Run it where cargo would, so that a toolchain file applies.
    let output =
        Command::new(&rustc).arg("-vV").current_dir(dir).output().context("running rustc")?;
    if !output.status.success() {
        bail!("rustc -vV failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    parse_version(&String::from_utf8_lossy(&output.stdout))
}

/// What timing is kept by: the git directory of the repository that `dir`
/// is in, which its worktrees share, or else `dir` itself.
pub fn project(dir: &Path) -> String {
    let gitroot = crate::tree::open(dir).and_then(|repo| crate::tree::gitroot(&repo));
    let project = gitroot.or_else(|_| dir.canonicalize()).unwrap_or_else(|_| dir.to_path_buf());
    project.to_string_lossy().into_owned()
}

/// The path of `manifest` in the repository it is checked out in.
pub fn cargoroot(repo: &gix::Repository, manifest: &Path) -> Result<String> {
    let root = crate::tree::root(repo)?.canonicalize()?;
    let manifest = manifest.canonicalize()?;
    let path = manifest
        .strip_prefix(&root)
        .with_context(|| format!("{} is not in {}", manifest.display(), root.display()))?;
    Ok(path.to_string_lossy().into_owned())
}

/// The context of a run in the cargo workspace with the root manifest
/// `manifest`, with the environment of this process.
/// The hash of the environment for a build with options for features,
/// given as `features::Flags::key`. Without options it stays as it is.
fn with_features(env: String, features: &str) -> Result<String> {
    if features.is_empty() {
        return Ok(env);
    }
    let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
    hasher.update(format!("{env}\0{features}").as_bytes());
    Ok(hasher.try_finalize()?.to_string())
}

pub fn current(manifest: &Path, profile: &str, env: &Env, features: &str) -> Result<Context> {
    let dir = manifest.parent().context("the manifest is in no directory")?;
    let repo = crate::tree::open(dir)?;
    let (toolchain, target) = toolchain(dir)?;
    Ok(Context {
        gitroot: crate::tree::gitroot(&repo)?.to_string_lossy().into_owned(),
        cargoroot: cargoroot(&repo, manifest)?,
        profile: profile.to_string(),
        toolchain,
        target,
        env: with_features(env.hash(std::env::vars_os())?, features)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(vars: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        vars.iter().map(|(name, value)| (name.into(), value.into())).collect()
    }

    fn hash(vars: &[(&str, &str)]) -> String {
        Env::default().hash(env(vars)).unwrap()
    }

    #[test]
    fn filter_keeps_the_listed_variables() {
        let filter = Env { pass: vec!["PATH".into(), "LC_*".into()], hash: vec!["APP_*".into()] };
        let vars = env(&[
            ("PATH", "/bin"),
            ("LC_ALL", "C"),
            ("APP_MODE", "test"),
            ("SECRET", "x"),
            ("PATHS", "y"),
        ]);
        let (kept, removed) = filter.filter(vars);
        assert_eq!(kept, env(&[("PATH", "/bin"), ("LC_ALL", "C"), ("APP_MODE", "test")]));
        assert_eq!(removed, ["PATHS", "SECRET"]);
    }

    #[test]
    fn only_the_hashed_variables_are_part_of_the_context() {
        let filter = Env { pass: vec!["PATH".into()], hash: vec!["APP_*".into()] };
        let hash = |vars: &[(&str, &str)]| filter.hash(env(vars)).unwrap();
        assert_eq!(hash(&[("PATH", "/bin")]), hash(&[("PATH", "/usr/bin"), ("OTHER", "x")]));
        assert_ne!(hash(&[("APP_MODE", "a")]), hash(&[("APP_MODE", "b")]));
    }

    #[test]
    fn what_the_build_is_made_with_is_part_of_the_context() {
        let base = hash(&[]);
        for name in ["CFLAGS", "CC", "CXXFLAGS_x86_64_unknown_linux_gnu", "CARGO_BUILD_RUSTFLAGS"] {
            assert_ne!(hash(&[(name, "x")]), base, "{name}");
        }
        // Where it is built and with how many jobs is not.
        for name in ["CARGO_BUILD_JOBS", "CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "CCACHE_DIR"]
        {
            assert_eq!(hash(&[(name, "x")]), base, "{name}");
        }
        // But tests get those.
        let (kept, removed) = Env::default().filter(env(&[("CARGO_BUILD_JOBS", "4")]));
        assert_eq!((kept.len(), removed.len()), (1, 0));
    }

    #[test]
    fn patterns() {
        assert!(matches("RUSTFLAGS", "RUSTFLAGS"));
        assert!(!matches("RUSTFLAGS", "RUSTFLAGS2"));
        assert!(!matches("RUSTFLAGS", "MY_RUSTFLAGS"));
        assert!(matches("CARGO_PROFILE_*", "CARGO_PROFILE_DEV_OPT_LEVEL"));
        assert!(matches("CARGO_PROFILE_*", "CARGO_PROFILE_"));
        assert!(!matches("CARGO_PROFILE_*", "CARGO_PROFILE"));
        assert!(matches("*_URL", "DATABASE_URL"));
        assert!(!matches("*_URL", "DATABASE_URLS"));
        assert!(matches("APP_*_KEY", "APP_API_KEY"));
        assert!(matches("APP_*_*_KEY", "APP_A_B_KEY"));
        assert!(!matches("APP_*_KEY", "APP_KEY"));
        assert!(matches("*", "ANYTHING"));
        assert!(matches("NÄME_*", "NÄME_ß"));
    }

    #[test]
    fn variables_that_are_not_listed_change_nothing() {
        let plain = hash(&[]);
        assert_eq!(hash(&[("HOME", "/home/me"), ("PATH", "/usr/bin")]), plain);
        assert_eq!(hash(&[("MY_RUSTFLAGS", "-g")]), plain);
    }

    #[test]
    fn listed_variables_change_the_hash() {
        let plain = hash(&[]);
        let flags = hash(&[("RUSTFLAGS", "-C target-cpu=native")]);
        assert_ne!(flags, plain);
        assert_ne!(hash(&[("RUSTFLAGS", "-g")]), flags);
        assert_ne!(hash(&[("CARGO_PROFILE_DEV_OPT_LEVEL", "1")]), plain);
    }

    #[test]
    fn empty_differs_from_unset() {
        assert_ne!(hash(&[("RUSTFLAGS", "")]), hash(&[]));
    }

    #[test]
    fn order_does_not_matter() {
        let one = hash(&[("RUSTFLAGS", "-g"), ("CARGO_BUILD_TARGET", "wasm32-wasip1")]);
        let other = hash(&[("CARGO_BUILD_TARGET", "wasm32-wasip1"), ("RUSTFLAGS", "-g")]);
        assert_eq!(one, other);
    }

    #[test]
    fn own_patterns() {
        let vars = env(&[("DATABASE_URL", "postgres://localhost"), ("RUSTFLAGS", "-g")]);
        let with = env_hash(["DATABASE_URL"], vars.clone()).unwrap();
        let without = env_hash(["DATABASE_URL"], env(&[("RUSTFLAGS", "-g")])).unwrap();
        assert_ne!(with, without);
        // Only what is listed counts: the defaults are not added.
        assert_eq!(without, env_hash(["DATABASE_URL"], env(&[])).unwrap());
    }

    #[test]
    fn version_output() {
        let output = "rustc 1.90.0 (1159e78c4 2025-09-14)\nbinary: rustc\n\
            commit-hash: 1159e78c4747b02ef996e55082b704c09b970588\ncommit-date: 2025-09-14\n\
            host: x86_64-unknown-linux-gnu\nrelease: 1.90.0\nLLVM version: 20.1.8\n";
        let (toolchain, host) = parse_version(output).unwrap();
        assert_eq!(toolchain, "1.90.0 (1159e78c4747b02ef996e55082b704c09b970588)");
        assert_eq!(host, "x86_64-unknown-linux-gnu");
        assert!(parse_version("rustc 1.90.0\n").is_err());
    }

    #[test]
    fn context_of_this_repository() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let context = current(&manifest, "debug", &Env::default(), "").unwrap();
        // Options for features give another context.
        let loud = current(&manifest, "debug", &Env::default(), "features loud").unwrap();
        assert_ne!(loud.env, context.env);
        assert_eq!((&loud.gitroot, &loud.profile), (&context.gitroot, &context.profile));
        assert!(context.gitroot.ends_with(".git"), "{}", context.gitroot);
        assert_eq!(context.cargoroot, "Cargo.toml");
        assert_eq!(context.profile, "debug");
        assert!(context.toolchain.contains('('), "{}", context.toolchain);
        assert!(context.target.matches('-').count() >= 2, "{}", context.target);
        assert_eq!(context.env.len(), 40);
    }

    #[test]
    fn project_is_the_git_directory_or_the_directory_itself() {
        let here = Path::new(env!("CARGO_MANIFEST_DIR"));
        let git = here.join(".git").canonicalize().unwrap();
        assert_eq!(project(here), git.to_string_lossy());
        assert_eq!(project(&here.join("src")), git.to_string_lossy());
        assert_eq!(project(Path::new("/")), "/");
    }

    #[test]
    fn a_workspace_below_the_root_of_the_repository() {
        let repo = crate::tree::open(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/demo/Cargo.toml");
        assert_eq!(cargoroot(&repo, &manifest).unwrap(), "fixtures/demo/Cargo.toml");
        assert!(cargoroot(&repo, Path::new("/etc/hostname")).is_err());
    }
}

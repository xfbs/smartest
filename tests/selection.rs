//! The selection must never skip a test that would fail. This injects one
//! bug after another into a demo workspace and checks, with the real
//! binary, that a run that tests only what changed finds the same
//! failures as a run that tests everything.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Demo {
    dir: PathBuf,
    /// The database after everything passed on the first commit.
    baseline: PathBuf,
}

/// The outcome of one run: the tests that failed, and whether targets
/// were skipped.
struct Run {
    failed: BTreeSet<String>,
    skipped: bool,
    /// How many targets were tested, if the run said so.
    tested: Option<usize>,
    /// What the run said first: what it tests and why.
    summary: String,
}

impl Demo {
    fn write(&self, path: &str, content: &str) {
        let path = self.dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    /// Replace `from`, which has to be there, with `to` in a file.
    fn replace(&self, path: &str, from: &str, to: &str) {
        let content = std::fs::read_to_string(self.dir.join(path)).unwrap();
        assert!(content.contains(from), "{path} has no {from:?}");
        self.write(path, &content.replace(from, to));
    }

    fn git(&self, args: &[&str]) {
        let status = Command::new("git")
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(["-c", "commit.gpgsign=false", "-c", "protocol.file.allow=always"])
            .args(args)
            .current_dir(&self.dir)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// Run smartest in the workspace, with a database of its own.
    fn smartest(&self, db: &Path, args: &[&str], env: &[(&str, &str)]) -> Run {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-smartest"))
            .args(["smartest", "--retries", "0"])
            .args(args)
            .current_dir(&self.dir)
            .env("SMARTEST_DB", db)
            .env_remove("DEMO_MODE")
            .envs(env.iter().copied())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stderr).into_owned();
        let code = output.status.code();
        assert!(matches!(code, Some(0 | 100)), "smartest {args:?} ended with {code:?}:\n{text}");
        let failed: BTreeSet<String> = text
            .lines()
            .filter_map(|line| line.strip_prefix("FAIL"))
            .map(|line| line.split_whitespace().skip(1).collect::<Vec<_>>().join(" "))
            .collect();
        assert_eq!(failed.is_empty(), code == Some(0), "{text}");
        // "Testing 2 of 6 targets", or "Nothing to test".
        let tested = text.lines().find_map(|line| {
            if line.starts_with("Nothing to test") {
                return Some(0);
            }
            line.strip_prefix("Testing ")?.split(' ').next()?.parse().ok()
        });
        let summary =
            text.lines().find(|line| line.contains("est")).unwrap_or_default().to_string();
        Run { failed, skipped: text.contains(" unchanged "), tested, summary }
    }

    /// A workspace with one input of every kind, where all tests pass.
    fn new() -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("selection-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let demo = Demo { baseline: dir.join("baseline.db"), dir: dir.join("demo") };
        for (path, content) in FILES.iter().chain(IGNORED) {
            demo.write(path, content);
        }
        demo.git(&["init", "--quiet"]);
        // A repository of its own, used as a submodule.
        let chips = Demo { dir: dir.join("chips"), baseline: PathBuf::new() };
        chips.write("rp.svd", "<device/>\n");
        chips.write("unused.svd", "<device/>\n");
        chips.git(&["init", "--quiet"]);
        chips.git(&["add", "--all"]);
        chips.git(&["commit", "--quiet", "--message", "chips"]);
        demo.git(&["submodule", "--quiet", "add", "../chips", "chips"]);
        // Writes the lock file, which is part of the state.
        let locked = Command::new(env!("CARGO"))
            .args(["generate-lockfile", "--offline"])
            .current_dir(&demo.dir)
            .status()
            .unwrap();
        assert!(locked.success());
        demo.git(&["add", "--all"]);
        demo.git(&["commit", "--quiet", "--message", "demo"]);
        demo.git(&["tag", "demo"]);
        let first = demo.smartest(&demo.baseline, &[], &[]);
        assert!(first.failed.is_empty(), "the demo has to pass: {:?}", first.failed);
        let second = demo.smartest(&demo.baseline, &[], &[]);
        assert!(second.skipped, "everything has to be remembered");
        demo
    }

    /// Inject a bug, and return the failures of a run that tests what
    /// changed, the failures of a run that tests everything, and whether
    /// the first one skipped something.
    fn mutate(&self, name: &str, bug: &dyn Fn(&Demo), env: &[(&str, &str)]) -> (Run, Run) {
        self.reset();
        bug(self);
        self.compare(name, &[], env)
    }

    /// Put the workspace back to the first commit, with the files that
    /// git does not track and the submodule as they were.
    fn reset(&self) {
        // Also what was staged or committed since.
        self.git(&["reset", "--quiet", "--hard", "demo"]);
        // Also what git ignores, but not what was built.
        self.git(&["clean", "--quiet", "-fdx", "--exclude", "target"]);
        for (path, content) in IGNORED {
            self.write(path, content);
        }
        self.git(&["submodule", "--quiet", "update", "--init", "--force"]);
        self.git(&["-C", "chips", "clean", "--quiet", "-fdx"]);
    }

    /// The failures of a run that tests what changed and of a run that
    /// tests everything, both with `args` and both starting from what
    /// the first commit left behind.
    fn compare(&self, name: &str, args: &[&str], env: &[(&str, &str)]) -> (Run, Run) {
        let db = self.baseline.with_file_name(format!("{name}.db"));
        std::fs::copy(&self.baseline, &db).unwrap();
        let selected = self.smartest(&db, args, env);
        std::fs::copy(&self.baseline, &db).unwrap();
        let all = self.smartest(&db, &[args, &["--force-all"]].concat(), env);
        (selected, all)
    }
}

/// Files that git ignores and tests use.
const IGNORED: &[(&str, &str)] = &[
    ("app/tests/data/settings.local", "fast\n"),
    ("app/tests/cache/one", "1\n"),
    ("notes.local", "\n"),
];

const FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[workspace]\nresolver = \"2\"\nmembers = [\"core\", \"app\", \"util\"]\n\n[profile.dev]\noverflow-checks = true\n",
    ),
    (".gitignore", "target/\n*.local\ncache/\n"),
    ("README.md", "A demo.\n"),
    // core: a library with a build script and an included file.
    (
        "core/Cargo.toml",
        "[package]\nname = \"core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\ndefault = []\nloud = []\nstrict = []\n\n[lints.rust]\nunexpected_cfgs = \"allow\"\n",
    ),
    (
        "core/build.rs",
        r#"fn main() {
    println!("cargo:rerun-if-changed=schema.txt");
    println!("cargo:rerun-if-env-changed=DEMO_MODE");
    let schema = std::fs::read_to_string("schema.txt").unwrap();
    let mode = std::env::var("DEMO_MODE").unwrap_or("default".into());
    let out = std::env::var("OUT_DIR").unwrap();
    let code = format!("pub const SCHEMA: &str = {:?};\npub const MODE: &str = {:?};\npub const SCALE: i32 = 1;\n", schema.trim(), mode);
    std::fs::write(format!("{out}/generated.rs"), code).unwrap();
}
"#,
    ),
    ("core/schema.txt", "v1\n"),
    ("core/data/greeting.txt", "hello\n"),
    ("core/NOTES.md", "Notes.\n"),
    (
        "core/src/lib.rs",
        r#"include!(concat!(env!("OUT_DIR"), "/generated.rs"));

pub const LIMIT: i32 = 10;

pub fn add(a: i32, b: i32) -> i32 {
    (a + b) * SCALE
}

pub fn greeting() -> &'static str {
    let text = include_str!("../data/greeting.txt").trim();
    if cfg!(feature = "loud") || cfg!(demo_flag) { "HELLO" } else { text }
}

pub fn next(value: i32) -> i32 {
    value + std::hint::black_box(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds() {
        assert_eq!(add(2, 3), 5);
    }

    #[test]
    fn limit() {
        assert_eq!(LIMIT, 10);
    }

    #[test]
    fn greets() {
        assert_eq!(greeting(), "hello");
    }

    #[test]
    fn generated() {
        assert_eq!((SCHEMA, MODE), ("v1", "default"));
    }

    // Only `app` turns this on.
    #[cfg(feature = "strict")]
    #[test]
    fn strict_limit() {
        assert!(LIMIT <= 10);
    }

    #[test]
    #[should_panic]
    fn overflow_is_checked() {
        next(i32::MAX);
    }
}
"#,
    ),
    // util: a library that only the tests of app use.
    ("util/Cargo.toml", "[package]\nname = \"util\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    (
        "util/src/lib.rs",
        "pub fn double(value: i32) -> i32 {\n    value * 2\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn doubles() {\n        assert_eq!(super::double(4), 8);\n    }\n}\n",
    ),
    // app: a library, a binary and integration tests.
    (
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncore = { path = \"../core\", features = [\"strict\"] }\n\n[dev-dependencies]\nutil = { path = \"../util\" }\n",
    ),
    (
        "app/src/lib.rs",
        "pub fn sum(values: &[i32]) -> i32 {\n    values.iter().fold(0, |total, value| core::add(total, *value))\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn sums() {\n        assert_eq!(super::sum(&[1, 2, 3]), 6);\n    }\n}\n",
    ),
    ("app/src/main.rs", "fn main() {\n    println!(\"sum {}\", app::sum(&[1, 2]));\n}\n"),
    ("app/tests/common/mod.rs", "pub fn expected() -> i32 {\n    8\n}\n"),
    (
        "app/tests/api.rs",
        "mod common;\n\n#[test]\nfn doubles() {\n    assert_eq!(util::double(4), common::expected());\n}\n",
    ),
    (
        "app/tests/cli.rs",
        "#[test]\nfn prints_the_sum() {\n    let output = std::process::Command::new(env!(\"CARGO_BIN_EXE_app\")).output().unwrap();\n    assert_eq!(String::from_utf8_lossy(&output.stdout), \"sum 3\\n\");\n}\n",
    ),
    ("app/tests/data/input.txt", "42\n"),
    ("app/tests/cases/one.txt", "1\n"),
    (
        "app/tests/files.rs",
        r#"#[test]
fn reads_its_input() {
    assert_eq!(std::fs::read_to_string("tests/data/input.txt").unwrap().trim(), "42");
}

#[test]
fn counts_the_cases() {
    assert_eq!(std::fs::read_dir("tests/cases").unwrap().count(), 1);
}

#[test]
fn has_no_override() {
    assert!(!std::path::Path::new("tests/data/override.txt").exists());
}

#[test]
fn reads_a_file_of_another_package() {
    assert_eq!(std::fs::read_to_string("../core/data/greeting.txt").unwrap(), "hello\n");
}

#[test]
fn reads_a_file_of_no_package() {
    assert!(std::fs::read_to_string("../README.md").unwrap().contains("demo"));
}

#[test]
fn reads_a_file_that_git_ignores() {
    assert_eq!(std::fs::read_to_string("tests/data/settings.local").unwrap().trim(), "fast");
}

#[test]
fn has_no_ignored_override() {
    assert!(!std::path::Path::new("tests/data/override.local").exists());
}

#[test]
fn counts_what_is_in_an_ignored_directory() {
    assert_eq!(std::fs::read_dir("tests/cache").unwrap().count(), 1);
}

#[test]
fn reads_a_file_of_a_submodule() {
    assert_eq!(std::fs::read_to_string("../chips/rp.svd").unwrap(), "<device/>\n");
}
"#,
    ),
];

type Bug = (&'static str, &'static dyn Fn(&Demo), &'static [(&'static str, &'static str)]);

/// One bug for every way a file or a variable gets into a test.
const BUGS: &[Bug] = &[
    // Sources: an operator, a constant.
    ("operator", &|demo| demo.replace("core/src/lib.rs", "(a + b)", "(a - b)"), &[]),
    (
        "constant",
        &|demo| demo.replace("core/src/lib.rs", "LIMIT: i32 = 10", "LIMIT: i32 = 11"),
        &[],
    ),
    ("dev-dependency", &|demo| demo.replace("util/src/lib.rs", "value * 2", "value * 3"), &[]),
    ("binary", &|demo| demo.replace("app/src/main.rs", "sum {}", "total {}"), &[]),
    ("module of a test", &|demo| demo.replace("app/tests/common/mod.rs", "8", "9"), &[]),
    // What the compiler and the build script read.
    ("included file", &|demo| demo.write("core/data/greeting.txt", "goodbye\n"), &[]),
    ("build script input", &|demo| demo.write("core/schema.txt", "v2\n"), &[]),
    (
        "build script",
        &|demo| demo.replace("core/build.rs", "SCALE: i32 = 1", "SCALE: i32 = 2"),
        &[],
    ),
    ("build variable", &|_| {}, &[("DEMO_MODE", "other")]),
    // Manifests and configuration.
    (
        "feature",
        &|demo| demo.replace("core/Cargo.toml", "default = []", "default = [\"loud\"]"),
        &[],
    ),
    (
        "profile",
        &|demo| demo.replace("Cargo.toml", "overflow-checks = true", "overflow-checks = false"),
        &[],
    ),
    // Not `build.rustflags`: a `target.*.rustflags` in the configuration of
    // the user would win over it.
    (
        "cargo config",
        &|demo| demo.write(".cargo/config.toml", "[env]\nDEMO_MODE = \"other\"\n"),
        &[],
    ),
    ("compiler flags", &|_| {}, &[("RUSTFLAGS", "--cfg demo_flag")]),
    // What tests use at run time.
    ("file a test reads", &|demo| demo.write("app/tests/data/input.txt", "43\n"), &[]),
    (
        "file a test reads, removed",
        &|demo| std::fs::remove_file(demo.dir.join("app/tests/data/input.txt")).unwrap(),
        &[],
    ),
    ("new file in a listed directory", &|demo| demo.write("app/tests/cases/two.txt", "2\n"), &[]),
    ("file a test checks for", &|demo| demo.write("app/tests/data/override.txt", "\n"), &[]),
    ("file of no package", &|demo| demo.write("README.md", "Nothing.\n"), &[]),
    // Files that are not in the tree: git ignores them.
    ("ignored file", &|demo| demo.write("app/tests/data/settings.local", "slow\n"), &[]),
    (
        "ignored file, removed",
        &|demo| std::fs::remove_file(demo.dir.join("app/tests/data/settings.local")).unwrap(),
        &[],
    ),
    (
        "ignored file a test checks for",
        &|demo| demo.write("app/tests/data/override.local", "\n"),
        &[],
    ),
    ("new file in an ignored directory", &|demo| demo.write("app/tests/cache/two", "2\n"), &[]),
    (
        "ignored directory, removed",
        &|demo| std::fs::remove_dir_all(demo.dir.join("app/tests/cache")).unwrap(),
        &[],
    ),
    // Files in a submodule: edited, at another commit, not checked out.
    ("file in a submodule", &|demo| demo.write("chips/rp.svd", "<device>2</device>\n"), &[]),
    (
        "submodule at another commit",
        &|demo| {
            demo.write("chips/rp.svd", "<device>3</device>\n");
            demo.git(&["-C", "chips", "commit", "--quiet", "--all", "--message", "three"]);
        },
        &[],
    ),
    (
        "submodule at another commit, staged",
        &|demo| {
            demo.write("chips/rp.svd", "<device>4</device>\n");
            demo.git(&["-C", "chips", "commit", "--quiet", "--all", "--message", "four"]);
            demo.git(&["add", "chips"]);
        },
        &[],
    ),
    (
        "submodule that is not checked out",
        &|demo| demo.git(&["submodule", "--quiet", "deinit", "--force", "chips"]),
        &[],
    ),
    // A feature of one package that another one turns on.
    (
        "feature turned on by another package",
        &|demo| demo.replace("app/Cargo.toml", "[\"strict\"]", "[\"strict\", \"loud\"]"),
        &[],
    ),
];

type Change = (&'static str, &'static dyn Fn(&Demo));

/// Changes that break no test and rerun nothing.
const HARMLESS: &[Change] = &[
    ("notes", &|demo| demo.write("core/NOTES.md", "More.\n")),
    ("new file", &|demo| demo.write("docs/guide.md", "Guide.\n")),
    ("ignored file that nothing uses", &|demo| demo.write("notes.local", "More.\n")),
    ("new ignored file", &|demo| demo.write("app/other.local", "\n")),
    ("file in a submodule that nothing uses", &|demo| demo.write("chips/unused.svd", "<other/>\n")),
    ("submodule at another commit, without a change to what is used", &|demo| {
        demo.write("chips/unused.svd", "<other/>\n");
        demo.git(&["-C", "chips", "commit", "--quiet", "--all", "--message", "unused"]);
        demo.git(&["commit", "--quiet", "--all", "--message", "bump"]);
    }),
    ("commit without a change", &|demo| {
        demo.git(&["commit", "--quiet", "--allow-empty", "--message", "empty"]);
    }),
];

#[test]
fn no_bug_escapes_the_selection() {
    let demo = Demo::new();
    let mut skipping = 0;
    for (name, bug, env) in BUGS {
        let (selected, all) = demo.mutate(name, bug, env);
        assert!(!all.failed.is_empty(), "{name}: the bug breaks no test");
        assert_eq!(selected.failed, all.failed, "{name}: a failing test was skipped");
        skipping += selected.skipped as usize;
    }
    // The check means little if every bug reruns everything.
    assert!(skipping >= BUGS.len() / 2, "only {skipping} of {} bugs skipped a target", BUGS.len());

    // A change that breaks nothing runs nothing.
    for (name, change) in HARMLESS {
        let (selected, all) = demo.mutate(name, change, &[]);
        assert!(
            selected.failed.is_empty() && all.failed.is_empty(),
            "{name}: failed {:?} and {:?}",
            selected.failed,
            all.failed
        );
        assert_eq!(selected.tested, Some(0), "{name}: {}", selected.summary);
    }

    // A feature that only another package turns on is there with `-p`.
    demo.reset();
    demo.replace("core/src/lib.rs", "LIMIT: i32 = 10", "LIMIT: i32 = 11");
    let (selected, all) = demo.compare("package", &["-p", "core"], &[]);
    let expected: BTreeSet<String> = ["core tests::limit", "core tests::strict_limit"]
        .iter()
        .map(|name| name.to_string())
        .collect();
    assert_eq!(selected.failed, expected);
    assert_eq!(all.failed, expected);

    // Options for features give another build. A run that skips has to
    // find what a full run finds with them, also for one package.
    demo.reset();
    let loud: BTreeSet<String> = ["core tests::greets".to_string()].into();
    for flags in
        [&["--features", "core/loud"][..], &["--all-features"], &["-F", "core/loud", "-p", "core"]]
    {
        let (selected, all) = demo.compare("features", flags, &[]);
        assert_eq!(all.failed, loud, "{flags:?}");
        assert_eq!(selected.failed, loud, "{flags:?}");
    }
    let (selected, all) = demo.compare("features", &["--no-default-features"], &[]);
    assert!(selected.failed.is_empty() && all.failed.is_empty());
    // Their results stand apart from those without options.
    let db = demo.baseline.with_file_name("apart.db");
    std::fs::copy(&demo.baseline, &db).unwrap();
    assert_eq!(demo.smartest(&db, &["--features", "core/loud"], &[]).failed, loud);
    assert_eq!(demo.smartest(&db, &[], &[]).tested, Some(0));
    let again = demo.smartest(&db, &["--features", "core/loud"], &[]);
    assert_eq!(again.failed, loud);
    assert!(again.skipped, "{}", again.summary);

    // Another checkout of the same commit shares the results, but not
    // the files beside the tree: nothing of them is there.
    demo.reset();
    demo.git(&["worktree", "add", "--quiet", "../other", "demo"]);
    let other = Demo { dir: demo.dir.with_file_name("other"), baseline: demo.baseline.clone() };
    let (selected, all) = other.compare("other", &[], &[]);
    let expected: BTreeSet<String> = [
        "app::files counts_what_is_in_an_ignored_directory",
        "app::files reads_a_file_of_a_submodule",
        "app::files reads_a_file_that_git_ignores",
    ]
    .iter()
    .map(|name| name.to_string())
    .collect();
    assert_eq!(selected.failed, expected);
    assert_eq!(all.failed, expected);
    assert!(selected.skipped);
    let _ = std::fs::remove_dir_all(demo.dir.parent().unwrap());
}

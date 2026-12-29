//! Testing only what changed: which packages of a run can be skipped,
//! because their tests passed on a state that they have not changed since.
//! See `docs/changed.md`.

use crate::baseline::{self, Baseline};
use crate::db::{Context, Db};
use crate::impact::{Modified, Workspace};
use crate::{context, impact, tree};
use anyhow::{Context as _, Result, bail};
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// Why a package has to be tested.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    /// It did not pass on any state in the history.
    Untested,
    /// It changed, or a package it depends on did.
    Affected,
    /// This file changed, and it may matter to every package.
    Everything(String),
    /// The run was told to test everything.
    Forced,
}

/// What is behind the decision on a package, for `explain`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Detail {
    /// The state it last passed on, if there is one in the history.
    pub baseline: Option<Baseline>,
    /// The files that changed since and make it run, each with the package
    /// the file belongs to.
    pub files: Vec<(String, String)>,
    /// From the package along its dependencies to one that changed.
    pub route: Vec<String>,
}

/// What a run has to test and what it can skip.
pub struct Plan {
    /// The root manifest of the workspace.
    manifest: PathBuf,
    pub context: Context,
    /// The hash of the working tree when the plan was made.
    pub tree: gix::ObjectId,
    /// The packages to test, each with the reason.
    pub run: BTreeMap<String, Reason>,
    /// The packages that did not change since they passed on the baseline.
    pub skipped: BTreeMap<String, Baseline>,
    /// For every package of the plan.
    pub details: BTreeMap<String, Detail>,
}

/// The hash of the working tree of `repo`.
fn tree_hash(repo: &gix::Repository) -> Result<(gix::ObjectId, gix::ObjectId, tree::Dirty)> {
    let head = tree::head_tree(repo)?;
    let dirty = tree::dirty(repo)?;
    let tree::Dirty::Dir(changes) = &dirty else { unreachable!("the root is a directory") };
    let worktree = tree::rebuild(repo, Some(head), changes)?
        .unwrap_or_else(|| gix::ObjectId::empty_tree(repo.object_hash()));
    Ok((worktree, head, dirty))
}

impl Plan {
    /// Decide what to test in the workspace of `manifest`, or of the current
    /// directory. `selection` narrows it down to some packages, as `-p` does.
    pub fn new(
        manifest: Option<&Path>,
        profile: &str,
        selection: &[String],
        db: &Db,
    ) -> Result<Self> {
        let metadata = impact::metadata(manifest)?;
        let root = metadata["workspace_root"].as_str().context("no workspace_root")?;
        let manifest = Path::new(root).join("Cargo.toml");
        let repo = tree::open(Path::new(root))?;
        let context = context::current(&manifest, profile, &context::DEFAULT_ENV)?;
        let workspace = Workspace::from_metadata(&metadata, tree::root(&repo)?)?;

        let members = workspace.members();
        let scope: BTreeSet<String> = if selection.is_empty() {
            members
        } else {
            if let Some(unknown) = selection.iter().find(|name| !members.contains(*name)) {
                bail!("{unknown} is not the name of a package in the workspace");
            }
            selection.iter().cloned().collect()
        };

        let (worktree, head, dirty) = tree_hash(&repo)?;
        // A workspace in a directory that git ignores never changes as
        // far as git can tell, so nothing can be said about it.
        if !tree::contains(&repo, head, &dirty, context.cargoroot.as_bytes())? {
            bail!("git ignores {}", manifest.display());
        }
        let tested = db.tested(&context)?;
        let names: Vec<&str> = scope.iter().map(String::as_str).collect();
        let baselines = baseline::find(&repo, worktree, &tested, &names, baseline::LIMIT)?;

        // What changed since a baseline is the same for every package with that baseline.
        type Changes = (Vec<String>, Modified, BTreeSet<String>);
        let mut changes: HashMap<gix::ObjectId, Changes> = HashMap::new();
        let (mut run, mut skipped) = (BTreeMap::new(), BTreeMap::new());
        let mut details = BTreeMap::new();
        for package in scope {
            let Some(baseline) = baselines.get(&package) else {
                details.insert(package.clone(), Detail::default());
                run.insert(package, Reason::Untested);
                continue;
            };
            let mut detail = Detail { baseline: Some(*baseline), ..Default::default() };
            // It passed on exactly this state. That tree may not be stored
            // anywhere, and there is nothing to compare.
            if baseline.tree == worktree {
                details.insert(package.clone(), detail);
                skipped.insert(package, *baseline);
                continue;
            }
            let (files, modified, affected) = match changes.entry(baseline.tree) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let changed = tree::changed(&repo, baseline.tree, head, &dirty)?;
                    let modified = workspace.modified(changed.iter().map(|path| path.as_slice()));
                    let affected = match &modified {
                        Modified::Packages(packages) => workspace.affected(packages),
                        Modified::Everything(_) => BTreeSet::new(),
                    };
                    let files = changed.iter().map(|path| path.to_string()).collect();
                    entry.insert((files, modified, affected))
                }
            };
            match modified {
                Modified::Everything(path) => {
                    detail.files.push((path.clone(), String::new()));
                    run.insert(package.clone(), Reason::Everything(path.clone()));
                }
                Modified::Packages(_) if !affected.contains(&package) => {
                    skipped.insert(package.clone(), *baseline);
                }
                Modified::Packages(packages) => {
                    // The changed files of the packages that it depends on,
                    // and of itself.
                    let reaches = |name: &String| {
                        workspace.route(&package, &BTreeSet::from([name.clone()])).is_some()
                    };
                    let reached: BTreeSet<&str> =
                        packages.iter().filter(|name| reaches(name)).map(String::as_str).collect();
                    for file in files.iter() {
                        let owner = workspace.owner(file.as_bytes()).unwrap_or_default();
                        if reached.contains(owner) {
                            detail.files.push((file.clone(), owner.to_string()));
                        }
                    }
                    detail.route = workspace.route(&package, packages).unwrap_or_default();
                    run.insert(package.clone(), Reason::Affected);
                }
            }
            details.insert(package, detail);
        }
        Ok(Plan { manifest, context, tree: worktree, run, skipped, details })
    }

    /// Don't skip anything: for a run that tests all packages anyway.
    pub fn run_all(&mut self) {
        for (package, _) in std::mem::take(&mut self.skipped) {
            self.run.insert(package, Reason::Forced);
        }
    }

    /// Why `package` is tested or skipped, in a few lines.
    pub fn explain(&self, package: &str) -> Result<String> {
        let Some(detail) = self.details.get(package) else {
            bail!("{package} is not the name of a package in the workspace");
        };
        let mut lines = Vec::new();
        let baseline = match detail.baseline {
            None => "none: it did not pass on any state in the history".to_string(),
            Some(Baseline { commit: None, .. }) => "the working tree as it is".to_string(),
            Some(Baseline { commit: Some(commit), distance, .. }) => {
                let back = match distance {
                    0 => "HEAD".to_string(),
                    1 => "1 commit back".to_string(),
                    count => format!("{count} commits back"),
                };
                format!("{} ({back})", commit.to_hex_with_len(7))
            }
        };
        let verdict = if self.run.contains_key(package) { "tested" } else { "skipped" };
        lines.push(format!("{package}: {verdict}"));
        lines.push(format!("  baseline: {baseline}"));
        match self.run.get(package) {
            None => lines.push("  nothing that it depends on changed since".to_string()),
            Some(Reason::Untested | Reason::Forced) => {}
            Some(Reason::Everything(path)) => {
                lines.push(format!("  changed since: {path}, which may matter to every package"));
            }
            Some(Reason::Affected) => {
                lines.push("  changed since:".to_string());
                for (file, owner) in &detail.files {
                    lines.push(format!("    {file} ({owner})"));
                }
                if detail.route.len() > 1 {
                    lines.push(format!("  depends on: {}", detail.route.join(" -> ")));
                }
            }
        }
        Ok(lines.join("\n"))
    }

    /// Remember that `passed` passed their tests, and that the skipped
    /// packages still count as passed, on the state the plan was made for.
    /// Returns `false` and remembers nothing if the working tree is not in
    /// that state any more: there is no telling what the tests ran on.
    pub fn record(&self, db: &Db, passed: &BTreeSet<String>) -> Result<bool> {
        let dir = self.manifest.parent().context("the manifest is in no directory")?;
        let (worktree, ..) = tree_hash(&tree::open(dir)?)?;
        if worktree != self.tree {
            return Ok(false);
        }
        let passed = passed.iter().filter(|package| self.run.contains_key(*package));
        let tree = self.tree.to_string();
        for package in passed.chain(self.skipped.keys()) {
            db.record_tested(&self.context, &tree, package)?;
        }
        Ok(true)
    }

    /// One line on what is tested and why.
    pub fn summary(&self) -> String {
        let total = self.run.len() + self.skipped.len();
        let names = |packages: Vec<&String>| {
            packages.iter().map(|name| name.as_str()).collect::<Vec<_>>().join(", ")
        };
        // Where the skipped packages passed: most of the time on one commit.
        let since = {
            let mut commits: Vec<_> =
                self.skipped.values().map(|baseline| baseline.commit).collect();
            commits.sort();
            commits.dedup();
            match commits.as_slice() {
                [Some(commit)] => format!("since {}", commit.to_hex_with_len(7)),
                [None] => "since the last run".to_string(),
                _ => "since their last tested states".to_string(),
            }
        };
        let everything = self.run.values().find_map(|reason| match reason {
            Reason::Everything(path) => Some(path),
            _ => None,
        });
        let count = |count: usize| format!("{count} package{}", if count == 1 { "" } else { "s" });
        if self.run.is_empty() {
            format!("Nothing to test: {} unchanged {since}", count(total))
        } else if self.skipped.is_empty() {
            let why = match everything {
                Some(path) => format!("{path} changed"),
                None if self.run.values().all(|reason| *reason == Reason::Untested) => {
                    "none passed on a state in the history".to_string()
                }
                None => "all changed or were not tested".to_string(),
            };
            format!(
                "Testing {}: {why}",
                if total == 1 {
                    "the package".to_string()
                } else {
                    format!("all {total} packages")
                }
            )
        } else {
            let untested: Vec<&String> = self
                .run
                .iter()
                .filter(|(_, reason)| **reason == Reason::Untested)
                .map(|(name, _)| name)
                .collect();
            let mut line = format!(
                "Testing {} of {}: {} ({} unchanged {since})",
                self.run.len(),
                count(total),
                names(self.run.keys().collect()),
                self.skipped.len(),
            );
            if !untested.is_empty() && untested.len() < self.run.len() {
                line.push_str(&format!("; not tested before: {}", names(untested)));
            }
            line
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::Repo;

    /// A repository with a workspace of three packages: `app` depends on
    /// `core`, and `util` stands alone.
    fn workspace() -> Repo {
        let repo = Repo::new();
        repo.write(
            "Cargo.toml",
            "[workspace]\nresolver = \"2\"\nmembers = [\"core\", \"app\", \"util\"]\n",
        );
        for (name, dependencies) in
            [("core", ""), ("app", "core = { path = \"../core\" }\n"), ("util", "")]
        {
            let manifest = format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n{dependencies}"
            );
            repo.write(&format!("{name}/Cargo.toml"), &manifest);
            repo.write(&format!("{name}/src/lib.rs"), "pub fn f() {}\n");
        }
        repo.write(".gitignore", "target/\nCargo.lock\n");
        repo.commit();
        repo
    }

    fn plan(repo: &Repo, db: &Db) -> Plan {
        plan_for(repo, db, &[])
    }

    fn plan_for(repo: &Repo, db: &Db, selection: &[&str]) -> Plan {
        let selection: Vec<String> = selection.iter().map(|name| name.to_string()).collect();
        Plan::new(Some(&repo.0.join("Cargo.toml")), "dev", &selection, db).unwrap()
    }

    fn run(plan: &Plan) -> Vec<&str> {
        plan.run.keys().map(String::as_str).collect()
    }

    fn skipped(plan: &Plan) -> Vec<&str> {
        plan.skipped.keys().map(String::as_str).collect()
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    /// Test everything and remember it.
    fn pass_all(repo: &Repo, db: &Db) {
        let plan = plan(repo, db);
        let all = set(&["app", "core", "util"]);
        assert!(plan.record(db, &all).unwrap());
    }

    #[test]
    fn everything_runs_the_first_time() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        let plan = plan(&repo, &db);
        assert_eq!(run(&plan), ["app", "core", "util"]);
        assert!(plan.run.values().all(|reason| *reason == Reason::Untested));
        assert!(plan.skipped.is_empty());
        assert_eq!(plan.summary(), "Testing all 3 packages: none passed on a state in the history");
    }

    #[test]
    fn nothing_runs_when_nothing_changed() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        let plan = plan(&repo, &db);
        assert!(plan.run.is_empty());
        assert_eq!(skipped(&plan), ["app", "core", "util"]);
        assert_eq!(plan.summary(), "Nothing to test: 3 packages unchanged since the last run");
    }

    #[test]
    fn a_change_runs_the_package_and_those_that_depend_on_it() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        let head = repo.git(&["rev-parse", "--short=7", "HEAD"]);

        repo.write("util/src/lib.rs", "pub fn changed() {}\n");
        let first = plan(&repo, &db);
        assert_eq!(run(&first), ["util"]);
        assert_eq!(skipped(&first), ["app", "core"]);
        assert_eq!(
            first.summary(),
            format!("Testing 1 of 3 packages: util (2 unchanged since {head})")
        );

        repo.write("core/src/lib.rs", "pub fn changed() {}\n");
        let second = plan(&repo, &db);
        assert_eq!(run(&second), ["app", "core", "util"]);

        // Undoing the change to `util` leaves only `core` and what uses it.
        repo.write("util/src/lib.rs", "pub fn f() {}\n");
        let third = plan(&repo, &db);
        assert_eq!(run(&third), ["app", "core"]);
        assert_eq!(skipped(&third), ["util"]);
    }

    #[test]
    fn commits_since_the_baseline_count_like_changes_in_the_working_tree() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        repo.write("app/src/lib.rs", "pub fn committed() {}\n");
        repo.commit();
        repo.write("util/tests/new.rs", "#[test]\nfn new() {}\n");
        let plan = plan(&repo, &db);
        assert_eq!(run(&plan), ["app", "util"]);
        assert_eq!(skipped(&plan), ["core"]);
        assert_eq!(plan.skipped["core"].distance, 1);
    }

    #[test]
    fn what_passed_is_not_tested_again() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        repo.write("core/src/lib.rs", "pub fn changed() {}\n");
        let first = plan(&repo, &db);
        assert_eq!(run(&first), ["app", "core"]);
        // `core` passes, `app` fails.
        assert!(first.record(&db, &set(&["core"])).unwrap());
        let second = plan(&repo, &db);
        assert_eq!(run(&second), ["app"]);
        assert_eq!(second.run["app"], Reason::Affected);
        // `util` was skipped, and moved on to the new state with the others.
        assert_eq!(skipped(&second), ["core", "util"]);
        assert!(second.skipped.values().all(|baseline| baseline.commit.is_none()));
    }

    #[test]
    fn a_tested_state_that_is_committed_stays_tested() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        repo.write("core/src/lib.rs", "pub fn changed() {}\n");
        pass_all(&repo, &db);
        repo.commit();
        repo.write("util/src/lib.rs", "pub fn later() {}\n");
        let plan = plan(&repo, &db);
        assert_eq!(run(&plan), ["util"]);
    }

    #[test]
    fn the_manifest_of_the_workspace_runs_everything() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        repo.write(
            "Cargo.toml",
            "[workspace]\nresolver = \"3\"\nmembers = [\"core\", \"app\", \"util\"]\n",
        );
        let plan = plan(&repo, &db);
        assert_eq!(run(&plan), ["app", "core", "util"]);
        assert_eq!(plan.run["app"], Reason::Everything("Cargo.toml".to_string()));
        assert_eq!(plan.summary(), "Testing all 3 packages: Cargo.toml changed");
    }

    #[test]
    fn a_selection_narrows_the_plan() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        repo.write("core/src/lib.rs", "pub fn changed() {}\n");
        let chosen = plan_for(&repo, &db, &["app", "util"]);
        assert_eq!(run(&chosen), ["app"]);
        assert_eq!(skipped(&chosen), ["util"]);
        let selection = ["nope".to_string()];
        assert!(Plan::new(Some(&repo.0.join("Cargo.toml")), "dev", &selection, &db).is_err());
    }

    #[test]
    fn a_package_that_was_only_selected_once_has_its_own_baseline() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        let only = plan_for(&repo, &db, &["util"]);
        assert!(only.record(&db, &set(&["util"])).unwrap());
        let all = plan(&repo, &db);
        assert_eq!(run(&all), ["app", "core"]);
        assert_eq!(skipped(&all), ["util"]);
        let line = "Testing 2 of 3 packages: app, core (1 unchanged since the last run)";
        assert_eq!(all.summary(), line);
    }

    #[test]
    fn another_profile_starts_from_nothing() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        let release = Plan::new(Some(&repo.0.join("Cargo.toml")), "release", &[], &db).unwrap();
        assert_eq!(run(&release), ["app", "core", "util"]);
    }

    #[test]
    fn nothing_is_remembered_when_the_working_tree_moved_on() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        let plan = plan(&repo, &db);
        // An edit while the tests ran.
        repo.write("core/src/lib.rs", "pub fn edited_meanwhile() {}\n");
        assert!(!plan.record(&db, &set(&["app", "core", "util"])).unwrap());
        assert!(db.tested(&plan.context).unwrap().is_empty());
    }

    #[test]
    fn only_packages_of_the_plan_are_remembered() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        let plan = plan_for(&repo, &db, &["util"]);
        assert!(plan.record(&db, &set(&["util", "core", "stranger"])).unwrap());
        let tested = db.tested(&plan.context).unwrap();
        assert_eq!(tested[&plan.tree.to_string()], ["util".to_string()].into_iter().collect());
    }

    #[test]
    fn a_workspace_that_git_ignores_has_no_plan() {
        let repo = workspace();
        repo.write(".gitignore", "*\n");
        repo.git(&["rm", "--quiet", "-r", "--cached", "."]);
        repo.commit();
        let db = Db::in_memory().unwrap();
        let error = Plan::new(Some(&repo.0.join("Cargo.toml")), "dev", &[], &db).err().unwrap();
        assert!(error.to_string().contains("git ignores"), "{error}");
    }

    #[test]
    fn explain_says_why() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        assert_eq!(
            plan(&repo, &db).explain("app").unwrap(),
            "app: tested\n  baseline: none: it did not pass on any state in the history"
        );
        pass_all(&repo, &db);
        let head = repo.git(&["rev-parse", "--short=7", "HEAD"]);
        assert_eq!(
            plan(&repo, &db).explain("app").unwrap(),
            "app: skipped\n  baseline: the working tree as it is\n  nothing that it depends on changed since"
        );

        repo.write("core/src/lib.rs", "pub fn changed() {}\n");
        repo.write("core/src/more.rs", "// more\n");
        repo.write("util/src/lib.rs", "pub fn changed() {}\n");
        let changed = plan(&repo, &db);
        assert_eq!(
            changed.explain("app").unwrap(),
            format!(
                "app: tested\n  baseline: {head} (HEAD)\n  changed since:\n    core/src/lib.rs (core)\n    core/src/more.rs (core)\n  depends on: app -> core"
            )
        );
        assert_eq!(
            changed.explain("core").unwrap(),
            format!(
                "core: tested\n  baseline: {head} (HEAD)\n  changed since:\n    core/src/lib.rs (core)\n    core/src/more.rs (core)"
            )
        );
        assert!(changed.explain("nope").is_err());

        repo.commit();
        repo.write("README.md", "hello\n");
        assert_eq!(
            plan(&repo, &db).explain("util").unwrap(),
            format!(
                "util: tested\n  baseline: {head} (1 commit back)\n  changed since: README.md, which may matter to every package"
            )
        );
    }

    #[test]
    fn one_package_reads_right() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        let only = plan_for(&repo, &db, &["util"]);
        assert_eq!(only.summary(), "Testing the package: none passed on a state in the history");
        assert!(only.record(&db, &set(&["util"])).unwrap());
        let again = plan_for(&repo, &db, &["util"]);
        assert_eq!(again.summary(), "Nothing to test: 1 package unchanged since the last run");
    }

    #[test]
    fn run_all_skips_nothing() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        let mut plan = plan(&repo, &db);
        plan.run_all();
        assert_eq!(run(&plan), ["app", "core", "util"]);
        assert!(plan.skipped.is_empty());
    }
}

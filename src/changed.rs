//! Testing only what changed: which test targets of a run can be skipped,
//! because they passed on a state that their inputs have not changed since.
//! See `spec/selection.md`.

use crate::baseline::{self, Baseline};
use crate::config::Config;
use crate::db::{Context, Db};
use crate::discover::Build;
use crate::features::Flags;
use crate::impact::Workspace;
use crate::inputs::{self, Inputs, LOCK, Roots, Units};
use crate::{context, impact, trace, tree};
use anyhow::{Context as _, Result, bail};
use serde_json::Value;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// The group of the inputs that the tests of a target used at run time.
pub const READ: &str = "read";

/// Why a target has to be tested.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    /// It did not pass on any state in the history.
    Untested,
    /// One of its inputs changed.
    Affected,
    /// This file changed, and it may matter to every target.
    Everything(String),
    /// The nearest state in the history that it was tested on is one
    /// that it failed on.
    Failed,
    /// The run was told to test everything.
    Forced,
}

/// What is behind the decision on a target, for `explain`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Detail {
    /// The state it last passed on, if there is one in the history.
    pub baseline: Option<Baseline>,
    /// What changed since and makes it run, each with the group of inputs
    /// it is in: a file, or `env NAME` for an environment variable.
    pub changes: Vec<(String, String)>,
}

/// What a run has to test and what it can skip. Targets go by the name of
/// their test binary.
pub struct Plan {
    /// The root manifest of the workspace.
    manifest: PathBuf,
    pub context: Context,
    /// The hash of the working tree when the plan was made.
    pub tree: gix::ObjectId,
    /// The targets to test, each with the reason.
    pub run: BTreeMap<String, Reason>,
    /// The targets whose inputs did not change since they passed on the baseline.
    pub skipped: BTreeMap<String, Baseline>,
    /// For every target of the plan.
    pub details: BTreeMap<String, Detail>,
    /// The targets whose inputs are those of their baseline, with it.
    /// They are skipped, unless the run tests everything.
    unchanged: BTreeMap<String, Baseline>,
    /// The package of every target of the plan.
    pub packages: BTreeMap<String, String>,
    /// The inputs of the skipped targets as they are stored, to pass on.
    carried: BTreeMap<String, String>,
    workspace: Workspace,
    roots: Roots,
    /// The build directory as a path in the repository, if it is in it.
    build: Option<String>,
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

fn hash(text: &str) -> Result<String> {
    let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
    hasher.update(text.as_bytes());
    Ok(hasher.try_finalize()?.to_string())
}

/// Keep `inputs` in the database. Returns what goes into the row of the
/// target: the hash of each group, as JSON.
fn store(db: &Db, inputs: &Inputs) -> Result<String> {
    let mut hashes = BTreeMap::new();
    for (group, files) in inputs {
        let text = files.iter().map(String::as_str).collect::<Vec<_>>().join("\n");
        let hash = hash(&text)?;
        db.store_files(&hash, &text)?;
        hashes.insert(group, hash);
    }
    Ok(serde_json::to_string(&hashes)?)
}

/// The inputs that a row of a target refers to. `None` if they are not
/// all there.
fn load(
    db: &Db,
    stored: &str,
    cache: &mut HashMap<String, BTreeSet<String>>,
) -> Result<Option<Inputs>> {
    let Ok(hashes) = serde_json::from_str::<BTreeMap<String, String>>(stored) else {
        return Ok(None);
    };
    let mut inputs = Inputs::new();
    for (group, hash) in hashes {
        let files = match cache.entry(hash) {
            Entry::Occupied(entry) => entry.get().clone(),
            Entry::Vacant(entry) => {
                let Some(text) = db.files(entry.key())? else { return Ok(None) };
                let files = text.lines().filter(|line| !line.is_empty()).map(String::from);
                entry.insert(files.collect()).clone()
            }
        };
        inputs.insert(group, files);
    }
    Ok(Some(inputs))
}

impl Plan {
    /// Decide what to test in the workspace of `manifest`, or of the current
    /// directory. `selection` narrows it down to some packages, as `-p` does.
    #[cfg(test)]
    pub fn new(
        manifest: Option<&Path>,
        profile: &str,
        selection: &[String],
        db: &Db,
    ) -> Result<Self> {
        let flags = Flags::default();
        let metadata = impact::metadata(manifest, &flags)?;
        let config = crate::config::load(impact::workspace_dir(&metadata)?)?;
        Self::with(&metadata, &config, profile, &flags, selection, db)
    }

    /// As `new`, with what `cargo metadata` said about the workspace and
    /// the config of the workspace.
    pub fn with(
        metadata: &Value,
        config: &Config,
        profile: &str,
        flags: &Flags,
        selection: &[String],
        db: &Db,
    ) -> Result<Self> {
        let root = impact::workspace_dir(metadata)?;
        let manifest = root.join("Cargo.toml");
        let repo = tree::open(root)?;
        let context = context::current(&manifest, profile, &config.env, &flags.key())?;
        let repo_root = tree::root(&repo)?.canonicalize()?;
        let workspace = Workspace::from_metadata(metadata, &repo_root)?;
        let roots = Roots { workspace: root.canonicalize()?, repo: repo_root };
        // Before the first build the directory is not there, so its path
        // is put together from that of the workspace, which is.
        let build = metadata["target_directory"]
            .as_str()
            .map(|dir| match Path::new(dir).strip_prefix(root) {
                Ok(below) => roots.workspace.join(below),
                Err(_) => Path::new(dir).canonicalize().unwrap_or_else(|_| dir.into()),
            })
            .and_then(|dir| Some(dir.strip_prefix(&roots.repo).ok()?.to_str()?.to_string()))
            .filter(|dir| !dir.is_empty());

        let members = workspace.members();
        if let Some(unknown) = selection.iter().find(|name| !members.contains(*name)) {
            bail!("{unknown} is not the name of a package in the workspace");
        }
        // Every target with tests, by the name of its test binary.
        let mut all: BTreeMap<String, String> = BTreeMap::new();
        for member in &members {
            for target in &workspace.packages[member].targets {
                all.insert(target.id.clone(), member.clone());
            }
        }
        let selected = |package: &String| selection.is_empty() || selection.contains(package);
        let packages: BTreeMap<String, String> = all
            .iter()
            .filter(|(_, package)| selected(package))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        let (worktree, head, dirty) = tree_hash(&repo)?;
        // A workspace in a directory that git ignores never changes as
        // far as git can tell, so nothing can be said about it.
        if !tree::contains(&repo, head, &dirty, context.cargoroot.as_bytes())? {
            bail!("git ignores {}", manifest.display());
        }
        let tested = db.tested(&context)?;
        let failed = db.failed(&context)?;
        // The states with a result, a pass or a failure. For each target
        // the nearest of them decides.
        let mut results: HashMap<String, HashSet<String>> = tested
            .iter()
            .map(|(tree, targets)| (tree.clone(), targets.keys().cloned().collect()))
            .collect();
        for (tree, targets) in &failed {
            results.entry(tree.clone()).or_default().extend(targets.iter().cloned());
        }
        // Also for the targets that are not selected: what they were built
        // from tells which files are theirs alone.
        let names: Vec<&str> = all.keys().map(String::as_str).collect();
        let baselines = baseline::find(&repo, worktree, &results, &names, baseline::LIMIT)?;
        let failed_on = |target: &String, baseline: &Baseline| {
            failed.get(&baseline.tree.to_string()).is_some_and(|targets| targets.contains(target))
        };
        let mut cache = HashMap::new();
        let mut inputs: BTreeMap<&String, (Inputs, &String)> = BTreeMap::new();
        for (target, baseline) in &baselines {
            // A tree has a pass or a failure for a target, not both.
            let Some(stored) = tested.get(&baseline.tree.to_string()).and_then(|t| t.get(target))
            else {
                continue;
            };
            if let Some(loaded) = load(db, stored, &mut cache)? {
                inputs.insert(target, (loaded, stored));
            }
        }
        // Files that are known to be a source of something. A changed file
        // that is not among them is new, or is not source code.
        let known: BTreeSet<&String> = inputs
            .values()
            .flat_map(|(groups, _)| groups)
            .filter(|(name, _)| *name != READ)
            .flat_map(|(_, files)| files)
            .collect();

        // What changed since a baseline is the same for every target with that baseline.
        let mut changes: HashMap<gix::ObjectId, Vec<String>> = HashMap::new();
        let (mut run, mut skipped) = (BTreeMap::new(), BTreeMap::new());
        let (mut details, mut carried) = (BTreeMap::new(), BTreeMap::new());
        let mut unchanged = BTreeMap::new();
        let mut digests = BTreeMap::new();
        for (target, package) in &packages {
            if let Some(baseline) = baselines.get(target).filter(|b| failed_on(target, b)) {
                // It has not passed since: what changed does not matter.
                details.insert(
                    target.clone(),
                    Detail { baseline: Some(*baseline), ..Default::default() },
                );
                run.insert(target.clone(), Reason::Failed);
                continue;
            }
            let (Some(baseline), Some((groups, stored))) =
                (baselines.get(target), inputs.get(target))
            else {
                details.insert(target.clone(), Detail::default());
                run.insert(target.clone(), Reason::Untested);
                continue;
            };
            let mut detail = Detail { baseline: Some(*baseline), ..Default::default() };
            let mut everything = None;
            // If it passed on exactly this state, there are no files to
            // compare, and that tree may not be stored anywhere.
            if baseline.tree != worktree {
                let changed = match changes.entry(baseline.tree) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        let changed = tree::changed(&repo, baseline.tree, head, &dirty)?;
                        entry.insert(changed.iter().map(|path| path.to_string()).collect())
                    }
                };
                let closure = workspace.closure(package);
                for file in changed.iter() {
                    // What the lock file means to this target is known,
                    // and compared below.
                    if workspace.is_lock(file.as_bytes()) && groups.contains_key(LOCK) {
                        continue;
                    }
                    if workspace.is_global(file.as_bytes()) {
                        everything = Some(file.clone());
                        break;
                    }
                    let group = groups.iter().find(|(_, files)| inputs::is_input(files, file));
                    if let Some((group, _)) = group {
                        detail.changes.push((file.clone(), group.clone()));
                    } else if !groups.contains_key(READ) && !known.contains(file) {
                        // The tests of this target were not watched, so
                        // there is no telling which files they use. A
                        // file that is not a source of anything goes by
                        // the directory it is in.
                        match workspace.owner(file.as_bytes()) {
                            None => {
                                everything = Some(file.clone());
                                break;
                            }
                            Some(owner) if closure.contains(owner) => {
                                detail.changes.push((file.clone(), format!("in {owner}")));
                            }
                            Some(_) => {}
                        }
                    }
                }
            }
            // Also without a change to the lock file: git may ignore it.
            let resolution = workspace.packages.get(package).and_then(|p| p.resolution.as_ref());
            if let Some(stored) = groups.get(LOCK)
                && stored.iter().next() != resolution
            {
                detail.changes.push(("Cargo.lock".to_string(), "dependencies".to_string()));
            }
            for (group, files) in groups {
                for name in inputs::changed_env(files) {
                    detail.changes.push((format!("env {name}"), group.clone()));
                }
                // What is beside the tree is not in any tree that could
                // be compared, so it is looked at as it is now.
                for path in inputs::changed_hashed(files, &roots.repo, &mut digests) {
                    detail.changes.push((path, group.clone()));
                }
            }
            if let Some(file) = everything {
                detail.changes = vec![(file.clone(), String::new())];
                run.insert(target.clone(), Reason::Everything(file));
            } else if detail.changes.is_empty() {
                unchanged.insert(target.clone(), *baseline);
                skipped.insert(target.clone(), *baseline);
                carried.insert(target.clone(), (*stored).clone());
            } else {
                run.insert(target.clone(), Reason::Affected);
            }
            details.insert(target.clone(), detail);
        }
        Ok(Plan {
            manifest,
            context,
            tree: worktree,
            run,
            skipped,
            details,
            unchanged,
            packages,
            carried,
            workspace,
            roots,
            build,
        })
    }

    /// Don't skip anything: for a run that tests all targets anyway.
    pub fn run_all(&mut self) {
        for (target, _) in std::mem::take(&mut self.skipped) {
            self.run.insert(target, Reason::Forced);
        }
        self.carried.clear();
    }

    /// The packages that have a target to test.
    pub fn packages_to_build(&self) -> BTreeSet<String> {
        self.run.keys().filter_map(|target| self.packages.get(target)).cloned().collect()
    }

    /// What each test binary of `build` was built from, by its name.
    pub fn inputs(&self, build: &Build) -> BTreeMap<String, Inputs> {
        let units = Units::new(build, &self.workspace, &self.roots);
        let binaries = build.binaries.iter();
        binaries.map(|binary| (binary.id.clone(), units.inputs(&self.workspace, binary))).collect()
    }

    /// The root of the working tree. What tests use below it is recorded.
    pub fn root(&self) -> &Path {
        &self.roots.repo
    }

    /// Add what the tests of the targets in `passed` used at run time.
    /// `traces` has the files with the records of each test of a target.
    pub fn add_reads(
        &self,
        passed: &mut BTreeMap<String, Inputs>,
        traces: &BTreeMap<String, Vec<PathBuf>>,
    ) -> Result<()> {
        for (target, inputs) in passed {
            let Some(files) = traces.get(target) else { continue };
            let texts: Vec<String> =
                files.iter().map_while(|file| std::fs::read_to_string(file).ok()).collect();
            // A test without records was not watched, for example because
            // it is linked statically. Then nothing is known about the
            // target.
            if texts.len() < files.len() {
                continue;
            }
            let paths = texts.iter().flat_map(|text| trace::parse(text, &self.roots)).collect();
            inputs.insert(READ.to_string(), paths);
        }
        Ok(())
    }

    /// Remember that the targets in `failed` failed on the state the plan
    /// was made for. A target that failed with the inputs it passed with
    /// on its baseline contradicts that pass, and the failure counts: the
    /// baseline is taken to have failed as well. Otherwise the next state
    /// would find the baseline again, see no change, and skip the target.
    pub fn failed<'a>(&self, db: &Db, failed: impl IntoIterator<Item = &'a str>) -> Result<()> {
        let tree = self.tree.to_string();
        for target in failed {
            db.record_failed(&self.context, &tree, target)?;
            if let Some(baseline) = self.unchanged.get(target) {
                db.record_failed(&self.context, &baseline.tree.to_string(), target)?;
            }
        }
        Ok(())
    }

    /// Remember that the targets in `passed` passed their tests, with what
    /// they were built from, and that the skipped targets still count as
    /// passed, on the state the plan was made for. Returns `false` and
    /// remembers nothing if the working tree is not in that state any
    /// more: there is no telling what the tests ran on.
    pub fn record(&self, db: &Db, passed: &BTreeMap<String, Inputs>) -> Result<bool> {
        let dir = self.manifest.parent().context("the manifest is in no directory")?;
        let repo = tree::open(dir)?;
        let (worktree, ..) = tree_hash(&repo)?;
        if worktree != self.tree {
            return Ok(false);
        }
        let tree = self.tree.to_string();
        for (target, inputs) in passed {
            if !self.skipped.contains_key(target) {
                // Now, at the end of the run, what is beside the tree is
                // looked at and stored with what is there.
                let inputs = trace::settle(&repo, self.build.as_deref(), inputs.clone())?;
                db.record_tested(&self.context, &tree, target, &store(db, &inputs)?)?;
            }
        }
        for (target, stored) in &self.carried {
            db.record_tested(&self.context, &tree, target, stored)?;
        }
        Ok(true)
    }

    /// Why a target is tested or skipped, in a few lines. With the name of
    /// a package, the same for each of its targets.
    pub fn explain(&self, name: &str) -> Result<String> {
        if !self.details.contains_key(name) {
            let targets: Vec<&String> = self
                .packages
                .iter()
                .filter(|(_, package)| *package == name)
                .map(|(k, _)| k)
                .collect();
            if targets.is_empty() {
                bail!("{name} is not the name of a package or of a test target in the workspace");
            }
            let parts: Result<Vec<String>> =
                targets.iter().map(|target| self.explain(target)).collect();
            return Ok(parts?.join("\n"));
        }
        let detail = &self.details[name];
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
        let verdict = if self.run.contains_key(name) { "tested" } else { "skipped" };
        lines.push(format!("{name}: {verdict}"));
        if self.run.get(name) == Some(&Reason::Failed) {
            lines.push(format!("  failed on: {baseline}"));
            lines.push("  it has not passed since, so it is tested whatever changed".to_string());
            return Ok(lines.join("\n"));
        }
        lines.push(format!("  baseline: {baseline}"));
        match self.run.get(name) {
            None => lines.push("  none of its inputs changed since".to_string()),
            Some(Reason::Untested | Reason::Forced | Reason::Failed) => {}
            Some(Reason::Everything(path)) => {
                lines.push(format!("  changed since: {path}, which may matter to every target"));
            }
            Some(Reason::Affected) => {
                lines.push("  changed since:".to_string());
                for (what, group) in &detail.changes {
                    lines.push(format!("    {what} ({group})"));
                }
            }
        }
        Ok(lines.join("\n"))
    }

    /// One line on what is tested and why.
    pub fn summary(&self) -> String {
        let total = self.run.len() + self.skipped.len();
        // Where the skipped targets passed: most of the time on one commit.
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
        let count = |count: usize| format!("{count} target{}", if count == 1 { "" } else { "s" });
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
            let all =
                if total == 1 { "the target".to_string() } else { format!("all {total} targets") };
            format!("Testing {all}: {why}")
        } else {
            // A long list says less than its length.
            const SHOWN: usize = 6;
            let mut names: Vec<&str> = self.run.keys().take(SHOWN).map(String::as_str).collect();
            let more = self.run.len().saturating_sub(SHOWN);
            let more = if more > 0 { format!(" and {more} more") } else { String::new() };
            names.truncate(SHOWN);
            let failed = self.run.values().filter(|reason| **reason == Reason::Failed).count();
            let failed =
                if failed > 0 { format!(", {failed} failed before") } else { String::new() };
            format!(
                "Testing {} of {}: {}{more} ({} unchanged {since}{failed})",
                self.run.len(),
                count(total),
                names.join(", "),
                self.skipped.len(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::tests::Repo;

    /// A repository with a workspace of three packages: `app` depends on
    /// `core` and has an integration test, and `util` stands alone.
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
        repo.write("app/tests/api.rs", "mod common;\n#[test]\nfn works() {}\n");
        repo.write("app/tests/common/mod.rs", "pub fn helper() {}\n");
        repo.write("app/tests/data/sample.json", "{}\n");
        repo.write(".gitignore", "target/\nCargo.lock\n");
        repo.commit();
        repo
    }

    const ALL: [&str; 4] = ["app", "app::api", "core", "util"];

    fn group(files: &[&str]) -> BTreeSet<String> {
        files.iter().map(|file| file.to_string()).collect()
    }

    /// What the targets of the workspace are built from, as the build
    /// would report it.
    fn inputs_of(target: &str) -> Inputs {
        let core = [("package:core", group(&["core/Cargo.toml"]))];
        let core_lib = [("lib:core", group(&["core/src/lib.rs"]))];
        let app = [("package:app", group(&["app/Cargo.toml"]))];
        let groups: Vec<(&str, BTreeSet<String>)> = match target {
            "core" => [("own", group(&["core/src/lib.rs"]))].into_iter().chain(core).collect(),
            "util" => vec![
                ("own", group(&["util/src/lib.rs"])),
                ("package:util", group(&["util/Cargo.toml"])),
            ],
            "app" => [("own", group(&["app/src/lib.rs"]))]
                .into_iter()
                .chain(app)
                .chain(core)
                .chain(core_lib)
                .collect(),
            "app::api" => [
                ("own", group(&["app/tests/api.rs", "app/tests/common/mod.rs"])),
                ("lib:app", group(&["app/src/lib.rs"])),
            ]
            .into_iter()
            .chain(app)
            .chain(core)
            .chain(core_lib)
            .collect(),
            other => panic!("no target {other}"),
        };
        groups.into_iter().map(|(name, files)| (name.to_string(), files)).collect()
    }

    fn passing(targets: &[&str]) -> BTreeMap<String, Inputs> {
        targets.iter().map(|target| (target.to_string(), inputs_of(target))).collect()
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

    /// Test everything and remember it.
    fn pass_all(repo: &Repo, db: &Db) {
        assert!(plan(repo, db).record(db, &passing(&ALL)).unwrap());
    }

    /// What runs after `edit`, starting from a state where everything passed.
    fn run_after(edit: impl FnOnce(&Repo)) -> Vec<String> {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        edit(&repo);
        plan(&repo, &db).run.keys().cloned().collect()
    }

    #[test]
    fn everything_runs_the_first_time() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        let plan = plan(&repo, &db);
        assert_eq!(run(&plan), ALL);
        assert!(plan.run.values().all(|reason| *reason == Reason::Untested));
        assert!(plan.skipped.is_empty());
        assert_eq!(plan.summary(), "Testing all 4 targets: none passed on a state in the history");
        assert_eq!(plan.packages_to_build(), group(&["app", "core", "util"]));
    }

    #[test]
    fn nothing_runs_when_nothing_changed() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        let plan = plan(&repo, &db);
        assert!(plan.run.is_empty());
        assert_eq!(skipped(&plan), ALL);
        assert_eq!(plan.summary(), "Nothing to test: 4 targets unchanged since the last run");
        assert!(plan.packages_to_build().is_empty());
    }

    #[test]
    fn a_library_runs_its_package_and_those_that_depend_on_it() {
        let changed = run_after(|repo| repo.write("core/src/lib.rs", "pub fn changed() {}\n"));
        assert_eq!(changed, ["app", "app::api", "core"]);
        let changed = run_after(|repo| repo.write("app/src/lib.rs", "pub fn changed() {}\n"));
        assert_eq!(changed, ["app", "app::api"]);
        let changed = run_after(|repo| repo.write("util/src/lib.rs", "pub fn changed() {}\n"));
        assert_eq!(changed, ["util"]);
    }

    #[test]
    fn an_integration_test_runs_alone() {
        let changed = run_after(|repo| repo.write("app/tests/api.rs", "mod common;\n"));
        assert_eq!(changed, ["app::api"]);
        // Also for a file that it includes with `mod`.
        let changed = run_after(|repo| repo.write("app/tests/common/mod.rs", "// changed\n"));
        assert_eq!(changed, ["app::api"]);
    }

    #[test]
    fn a_manifest_runs_its_package_and_those_that_depend_on_it() {
        let manifest = "[package]\nname = \"core\"\nversion = \"0.2.0\"\nedition = \"2021\"\n";
        let changed = run_after(|repo| repo.write("core/Cargo.toml", manifest));
        assert_eq!(changed, ["app", "app::api", "core"]);
    }

    #[test]
    fn a_file_that_is_no_source_goes_by_its_directory() {
        // Data next to the tests of `app`: nothing says who reads it.
        let changed = run_after(|repo| repo.write("app/tests/data/sample.json", "[]\n"));
        assert_eq!(changed, ["app", "app::api"]);
        // In `core`, that is `core` and what is built with it.
        let changed = run_after(|repo| repo.write("core/README.md", "# core\n"));
        assert_eq!(changed, ["app", "app::api", "core"]);
        // A new source file is not known either, until something uses it.
        let changed = run_after(|repo| repo.write("util/src/new.rs", "// new\n"));
        assert_eq!(changed, ["util"]);
    }

    #[test]
    fn a_file_in_no_package_and_the_workspace_manifest_run_everything() {
        let changed = run_after(|repo| repo.write("README.md", "hello\n"));
        assert_eq!(changed, ALL);
        let manifest = "[workspace]\nresolver = \"3\"\nmembers = [\"core\", \"app\", \"util\"]\n";
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        repo.write("Cargo.toml", manifest);
        let plan = plan(&repo, &db);
        assert_eq!(run(&plan), ALL);
        assert_eq!(plan.run["app"], Reason::Everything("Cargo.toml".to_string()));
        assert_eq!(plan.summary(), "Testing all 4 targets: Cargo.toml changed");
    }

    #[test]
    fn a_change_and_its_undoing() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        let head = repo.git(&["rev-parse", "--short=7", "HEAD"]);

        repo.write("util/src/lib.rs", "pub fn changed() {}\n");
        let first = plan(&repo, &db);
        assert_eq!(run(&first), ["util"]);
        assert_eq!(skipped(&first), ["app", "app::api", "core"]);
        assert_eq!(
            first.summary(),
            format!("Testing 1 of 4 targets: util (3 unchanged since {head})")
        );
        assert_eq!(first.packages_to_build(), group(&["util"]));

        repo.write("core/src/lib.rs", "pub fn changed() {}\n");
        assert_eq!(run(&plan(&repo, &db)), ALL);

        // Undoing the change to `util` leaves only `core` and what uses it.
        repo.write("util/src/lib.rs", "pub fn f() {}\n");
        let third = plan(&repo, &db);
        assert_eq!(run(&third), ["app", "app::api", "core"]);
        assert_eq!(skipped(&third), ["util"]);
    }

    #[test]
    fn commits_since_the_baseline_count_like_changes_in_the_working_tree() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        repo.write("app/tests/api.rs", "mod common;\n// committed\n");
        repo.commit();
        repo.write("util/src/lib.rs", "pub fn dirty() {}\n");
        let plan = plan(&repo, &db);
        assert_eq!(run(&plan), ["app::api", "util"]);
        assert_eq!(skipped(&plan), ["app", "core"]);
        assert_eq!(plan.skipped["core"].distance, 1);
    }

    #[test]
    fn what_passed_is_not_tested_again() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        repo.write("core/src/lib.rs", "pub fn changed() {}\n");
        let first = plan(&repo, &db);
        assert_eq!(run(&first), ["app", "app::api", "core"]);
        // `core` and `app` pass, the integration test fails.
        assert!(first.record(&db, &passing(&["core", "app"])).unwrap());
        let second = plan(&repo, &db);
        assert_eq!(run(&second), ["app::api"]);
        assert_eq!(second.run["app::api"], Reason::Affected);
        // `util` was skipped, and moved on to the new state with the others.
        assert_eq!(skipped(&second), ["app", "core", "util"]);
        assert!(second.skipped.values().all(|baseline| baseline.commit.is_none()));
    }

    #[test]
    fn skipped_targets_keep_their_inputs() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        // Two runs that skip `util`, each on a new state.
        for content in ["pub fn one() {}\n", "pub fn two() {}\n"] {
            repo.write("core/src/lib.rs", content);
            let plan = plan(&repo, &db);
            assert_eq!(skipped(&plan), ["util"]);
            assert!(plan.record(&db, &passing(&["core", "app", "app::api"])).unwrap());
        }
        repo.commit();
        // What `util` is built from is still known.
        repo.write("util/src/lib.rs", "pub fn changed() {}\n");
        let after = plan(&repo, &db);
        assert_eq!(run(&after), ["util"]);
        assert_eq!(after.run["util"], Reason::Affected);
    }

    #[test]
    fn a_tested_state_that_is_committed_stays_tested() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        repo.write("core/src/lib.rs", "pub fn changed() {}\n");
        pass_all(&repo, &db);
        repo.commit();
        repo.write("util/src/lib.rs", "pub fn later() {}\n");
        assert_eq!(run(&plan(&repo, &db)), ["util"]);
    }

    #[test]
    fn inputs_are_those_of_the_baseline() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        // `util` gets a second source file and passes with it, then that
        // state is committed.
        repo.write("util/src/lib.rs", "mod extra;\npub fn f() {}\n");
        repo.write("util/src/extra.rs", "// extra\n");
        let mut with_extra = inputs_of("util");
        with_extra.insert("own".into(), group(&["util/src/lib.rs", "util/src/extra.rs"]));
        let passed = BTreeMap::from([("util".to_string(), with_extra)]);
        assert!(plan(&repo, &db).record(&db, &passed).unwrap());
        repo.commit();
        // A change to the new file is a change to `util` now.
        repo.write("util/src/extra.rs", "// changed\n");
        let plan = plan(&repo, &db);
        assert_eq!(run(&plan), ["util"]);
        assert_eq!(
            plan.details["util"].changes,
            [("util/src/extra.rs".to_string(), "own".to_string())]
        );
    }

    #[test]
    fn inputs_come_from_what_the_build_read() {
        let repo = workspace();
        repo.write(
            "core/build.rs",
            "fn main() {\n    println!(\"cargo:rerun-if-changed=schema.txt\");\n    println!(\"cargo:rerun-if-env-changed=SMARTEST_TEST_MODE\");\n}\n",
        );
        repo.write("core/schema.txt", "v1\n");
        repo.write("core/data.txt", "data\n");
        repo.write(
            "core/src/lib.rs",
            "pub fn f() -> &'static str {\n    include_str!(\"../data.txt\")\n}\n",
        );
        let db = Db::in_memory().unwrap();
        let plan = plan(&repo, &db);
        let manifest = repo.0.join("Cargo.toml");
        let opts = crate::discover::CargoOpts {
            manifest_path: Some(&manifest),
            packages: &[],
            release: false,
            flags: &Flags::default(),
        };
        let inputs = plan.inputs(&crate::discover::build(&opts).unwrap());
        assert_eq!(inputs.keys().map(String::as_str).collect::<Vec<_>>(), ALL);

        let core = &inputs["core"];
        assert_eq!(
            core.keys().map(String::as_str).collect::<Vec<_>>(),
            ["lock", "own", "package:core"]
        );
        assert_eq!(core["own"], group(&["core/data.txt", "core/src/lib.rs"]));
        assert_eq!(
            core["package:core"],
            group(&[
                "core/Cargo.toml",
                "core/build.rs",
                "core/schema.txt",
                "env:SMARTEST_TEST_MODE"
            ])
        );

        let api = &inputs["app::api"];
        assert_eq!(
            api.keys().map(String::as_str).collect::<Vec<_>>(),
            ["lib:app", "lib:core", "lock", "own", "package:app", "package:core"]
        );
        assert_eq!(api["own"], group(&["app/tests/api.rs", "app/tests/common/mod.rs"]));
        assert_eq!(api["lib:app"], group(&["app/src/lib.rs"]));
        assert_eq!(api["lib:core"], core["own"]);
        assert_eq!(api["package:core"], core["package:core"]);
        assert_eq!(inputs["util"]["own"], group(&["util/src/lib.rs"]));
        // A build script that may appear is an input too.
        assert_eq!(inputs["util"]["package:util"], group(&["util/Cargo.toml", "util/build.rs"]));
    }

    /// Everything passed, and the tests of `watched` were watched: only
    /// those of `app::api` used a file.
    fn pass_watched(repo: &Repo, db: &Db, watched: &[&str]) {
        let mut passed = passing(&ALL);
        for target in watched {
            let read = if *target == "app::api" {
                group(&["app/tests/data/sample.json"])
            } else {
                group(&[])
            };
            passed.get_mut(*target).unwrap().insert(READ.to_string(), read);
        }
        assert!(plan(repo, db).record(db, &passed).unwrap());
    }

    #[test]
    fn a_file_that_tests_use_reruns_the_targets_that_used_it() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_watched(&repo, &db, &ALL);
        repo.write("app/tests/data/sample.json", "{ }\n");
        let plan = plan(&repo, &db);
        assert_eq!(run(&plan), ["app::api"]);
        assert_eq!(
            plan.details["app::api"].changes,
            [("app/tests/data/sample.json".to_string(), READ.to_string())]
        );
    }

    #[test]
    fn a_file_beside_the_tree_reruns_the_targets_that_used_it() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        // A file that git ignores, and a submodule that is not checked out.
        repo.write(".gitignore", "*.cfg\n");
        repo.write("app/local.cfg", "one\n");
        repo.commit();
        let commit = repo.git(&["rev-parse", "HEAD"]);
        repo.git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},chips", commit.trim()),
        ]);
        repo.git(&["commit", "-q", "-m", "chips"]);
        let mut passed = passing(&ALL);
        for (target, inputs) in &mut passed {
            let read: &[&str] = if target == "app::api" {
                &["app/local.cfg", "chips/rp.svd", "chips/"]
            } else {
                &[]
            };
            inputs.insert(READ.to_string(), group(read));
        }
        assert!(plan(&repo, &db).record(&db, &passed).unwrap());
        let none: [&str; 0] = [];
        assert_eq!(run(&plan(&repo, &db)), none);
        // The tree is the same through all of this.
        repo.write("app/local.cfg", "two\n");
        let changed = plan(&repo, &db);
        assert_eq!(run(&changed), ["app::api"]);
        assert_eq!(
            changed.details["app::api"].changes,
            [("app/local.cfg".to_string(), READ.to_string())]
        );
        repo.write("app/local.cfg", "one\n");
        assert_eq!(run(&plan(&repo, &db)), none);
        // The file in the submodule appears, as when it is checked out.
        repo.write("chips/rp.svd", "<device/>\n");
        let changed = plan(&repo, &db);
        assert_eq!(run(&changed), ["app::api"]);
        let paths: Vec<&str> =
            changed.details["app::api"].changes.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(paths, ["chips/", "chips/rp.svd"]);
        // It passes with the file, and is skipped until the file is gone.
        assert!(plan(&repo, &db).record(&db, &passed).unwrap());
        assert_eq!(run(&plan(&repo, &db)), none);
        std::fs::remove_file(repo.0.join("chips/rp.svd")).unwrap();
        assert_eq!(run(&plan(&repo, &db)), ["app::api"]);
    }

    /// What runs after `edit`, starting from a state where everything
    /// passed with its tests watched.
    fn run_watched_after(edit: impl FnOnce(&Repo)) -> Vec<String> {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_watched(&repo, &db, &ALL);
        edit(&repo);
        plan(&repo, &db).run.keys().cloned().collect()
    }

    #[test]
    fn a_file_that_nothing_uses_reruns_nothing() {
        let none: [&str; 0] = [];
        // In a package, in no package, new or not.
        assert_eq!(run_watched_after(|repo| repo.write("core/NOTES.md", "notes\n")), none);
        assert_eq!(run_watched_after(|repo| repo.write("README.md", "readme\n")), none);
        assert_eq!(run_watched_after(|repo| repo.write(".github/ci.yml", "on: push\n")), none);
        assert_eq!(run_watched_after(|repo| repo.write("core/src/unused.rs", "\n")), none);
    }

    #[test]
    fn files_that_configure_the_build_still_rerun_everything() {
        assert_eq!(run_watched_after(|repo| repo.write(".cargo/config.toml", "\n")), ALL);
    }

    #[test]
    fn inputs_still_count_when_tests_are_watched() {
        let changed =
            run_watched_after(|repo| repo.write("core/src/lib.rs", "pub fn changed() {}\n"));
        assert_eq!(changed, ["app", "app::api", "core"]);
        let changed = run_watched_after(|repo| repo.write("app/tests/common/mod.rs", "\n"));
        assert_eq!(changed, ["app::api"]);
    }

    #[test]
    fn a_build_script_that_appears_reruns_its_package_and_dependents() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        let mut passed = passing(&ALL);
        for inputs in passed.values_mut() {
            inputs.insert(READ.to_string(), group(&[]));
            if let Some(package) = inputs.get_mut("package:core") {
                package.insert("core/build.rs".to_string());
            }
        }
        assert!(plan(&repo, &db).record(&db, &passed).unwrap());
        repo.write("core/build.rs", "fn main() {}\n");
        assert_eq!(run(&plan(&repo, &db)), ["app", "app::api", "core"]);
    }

    /// A workspace whose lock file is not ignored, where everything
    /// passed. With `resolved`, it is known what the lock file means to
    /// each target.
    fn locked(resolved: bool) -> (Repo, Db) {
        let repo = workspace();
        repo.write(".gitignore", "target/\n");
        repo.commit();
        let db = Db::in_memory().unwrap();
        // Making a plan writes the lock file.
        let first = plan(&repo, &db);
        let mut passed = passing(&ALL);
        for (target, inputs) in &mut passed {
            inputs.insert(READ.to_string(), group(&[]));
            let resolution = first.workspace.packages[&first.packages[target]].resolution.clone();
            if resolved {
                inputs.insert(LOCK.to_string(), BTreeSet::from([resolution.unwrap()]));
            }
        }
        assert!(plan(&repo, &db).record(&db, &passed).unwrap());
        repo.commit();
        (repo, db)
    }

    /// Change the lock file in a way that cargo leaves alone, and that
    /// does not change what anything resolves to.
    fn rewrite_lock(repo: &Repo) {
        let lock = std::fs::read_to_string(repo.0.join("Cargo.lock")).unwrap();
        assert!(lock.contains("version = 4"), "{lock}");
        repo.write("Cargo.lock", &lock.replace("version = 4", "version = 3"));
    }

    #[test]
    fn a_lock_file_that_resolves_to_the_same_reruns_nothing() {
        let (repo, db) = locked(true);
        rewrite_lock(&repo);
        let plan = plan(&repo, &db);
        assert_eq!(run(&plan), [""; 0]);
        assert!(
            std::fs::read_to_string(repo.0.join("Cargo.lock")).unwrap().contains("version = 3")
        );
    }

    #[test]
    fn a_lock_file_reruns_everything_if_it_is_not_known_what_it_means() {
        let (repo, db) = locked(false);
        rewrite_lock(&repo);
        let plan = plan(&repo, &db);
        assert_eq!(run(&plan), ALL);
        assert_eq!(plan.run["util"], Reason::Everything("Cargo.lock".to_string()));
    }

    #[test]
    fn other_dependencies_rerun_the_targets_of_the_package() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        let first = plan(&repo, &db);
        let mut passed = passing(&ALL);
        for (target, inputs) in &mut passed {
            inputs.insert(READ.to_string(), group(&[]));
            let resolution = first.workspace.packages[&first.packages[target]].resolution.clone();
            // `app` was tested with other versions of its dependencies.
            let stored = if first.packages[target] == "app" {
                "other".to_string()
            } else {
                resolution.unwrap()
            };
            inputs.insert(LOCK.to_string(), BTreeSet::from([stored]));
        }
        assert!(first.record(&db, &passed).unwrap());
        repo.write("README.md", "\n");
        let plan = plan(&repo, &db);
        assert_eq!(run(&plan), ["app", "app::api"]);
        assert_eq!(
            plan.details["app"].changes,
            [("Cargo.lock".to_string(), "dependencies".to_string())]
        );
    }

    #[test]
    fn the_config_file_reruns_everything() {
        let changed =
            run_watched_after(|repo| repo.write("smartest.toml", "[env]\npass = [\"A\"]\n"));
        assert_eq!(changed, ALL);
    }

    #[test]
    fn variables_that_the_config_file_names_are_part_of_the_context() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        let before = plan(&repo, &db).context;
        // Set in every environment that tests run in.
        repo.write(".config/smartest.toml", "[env]\nhash = [\"PATH\"]\n");
        let after = plan(&repo, &db).context;
        assert_ne!(before.env, after.env);
        assert_eq!(Context { env: before.env.clone(), ..after }, before);
    }

    #[test]
    fn a_broken_config_file_is_an_error() {
        let repo = workspace();
        repo.write("smartest.toml", "[env]\nhashed = []\n");
        let error =
            Plan::new(Some(&repo.0.join("Cargo.toml")), "dev", &[], &Db::in_memory().unwrap());
        assert!(format!("{:#}", error.err().unwrap()).contains("unknown key hashed"));
    }

    /// Fail `targets` on the current state, as a run that tests
    /// everything would.
    fn fail(repo: &Repo, db: &Db, targets: &[&str]) {
        let mut plan = plan(repo, db);
        plan.run_all();
        plan.failed(db, targets.iter().copied()).unwrap();
    }

    #[test]
    fn a_failure_on_files_that_passed_before_counts() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        // It passed on an older commit and on this one.
        pass_all(&repo, &db);
        repo.write("README.md", "\n");
        repo.commit();
        pass_all(&repo, &db);
        assert_eq!(run(&plan(&repo, &db)), [""; 0]);
        // Then it fails on the same files.
        fail(&repo, &db, &["core"]);
        let after = plan(&repo, &db);
        assert_eq!(run(&after), ["core"]);
        assert_eq!(after.run["core"], Reason::Failed);
        assert!(after.summary().ends_with("1 failed before)"), "{}", after.summary());
        let explained = after.explain("core").unwrap();
        assert!(explained.contains("failed on: the working tree as it is"), "{explained}");
        // Also on the next state, where the commit it failed on is the
        // nearest with a result: the pass further back does not count.
        repo.write("util/src/lib.rs", "pub fn changed() {}\n");
        let both = plan(&repo, &db);
        assert_eq!(run(&both), ["core", "util"]);
        assert_eq!((&both.run["core"], &both.run["util"]), (&Reason::Failed, &Reason::Affected));
        assert!(both.explain("core").unwrap().contains("(HEAD)"));
        // Until it passes.
        assert!(both.record(&db, &passing(&["core"])).unwrap());
        assert_eq!(run(&plan(&repo, &db)), ["util"]);
    }

    #[test]
    fn a_failure_with_unchanged_inputs_also_counts_for_the_baseline() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        // A state that is never committed: a change that is none to
        // `core`, on which it fails all the same.
        repo.write("util/src/lib.rs", "pub fn changed() {}\n");
        fail(&repo, &db, &["core"]);
        // Another such change. The state it failed on is not in the
        // history, but the commit it had passed on is, as failed.
        repo.write("util/src/lib.rs", "pub fn again() {}\n");
        let plan = plan(&repo, &db);
        assert_eq!(run(&plan), ["core", "util"]);
        assert_eq!(plan.run["core"], Reason::Failed);
    }

    #[test]
    fn undoing_a_change_that_broke_a_target_skips_it_again() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        repo.write("core/src/lib.rs", "pub fn broken() {}\n");
        assert_eq!(run(&plan(&repo, &db)), ["app", "app::api", "core"]);
        fail(&repo, &db, &["core"]);
        // Still broken after another change: its inputs differ from
        // those it passed with.
        repo.write("util/src/lib.rs", "pub fn changed() {}\n");
        assert_eq!(plan(&repo, &db).run["core"], Reason::Affected);
        repo.write("util/src/lib.rs", "pub fn f() {}\n");
        // The failure is one of the broken state, not of this one.
        repo.write("core/src/lib.rs", "pub fn f() {}\n");
        assert_eq!(run(&plan(&repo, &db)), [""; 0]);
    }

    #[test]
    fn a_failure_does_not_reach_a_branch_without_it() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        repo.git(&["checkout", "--quiet", "-b", "broken"]);
        repo.write("core/src/lib.rs", "pub fn broken() {}\n");
        repo.commit();
        fail(&repo, &db, &["core"]);
        assert_eq!(plan(&repo, &db).run["core"], Reason::Failed);
        // Back where it passed, and on a branch that goes on from there.
        repo.git(&["checkout", "--quiet", "-"]);
        assert_eq!(run(&plan(&repo, &db)), [""; 0]);
        repo.git(&["checkout", "--quiet", "-b", "other"]);
        repo.write("util/src/lib.rs", "pub fn changed() {}\n");
        repo.commit();
        assert_eq!(run(&plan(&repo, &db)), ["util"]);
    }

    #[test]
    fn a_failure_counts_for_its_context_only() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        fail(&repo, &db, &["core"]);
        assert_eq!(run(&plan(&repo, &db)), ["core"]);
        let release = Plan::new(Some(&repo.0.join("Cargo.toml")), "release", &[], &db).unwrap();
        assert!(release.run.values().all(|reason| *reason == Reason::Untested));
    }

    #[test]
    fn a_target_that_was_not_watched_may_use_any_file_of_its_package() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_watched(&repo, &db, &["app::api", "core", "util"]);
        repo.write("app/tests/data/sample.json", "{ }\n");
        assert_eq!(run(&plan(&repo, &db)), ["app", "app::api"]);
    }

    #[test]
    fn records_of_tests_become_inputs() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        let plan = plan(&repo, &db);
        let root = plan.root().to_str().unwrap().to_string();
        let record = |name: &str, lines: &[&str]| {
            let lines: String =
                lines.iter().map(|line| line.replace("ROOT", &root) + "\n").collect();
            let path = repo.0.join("target").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, lines).unwrap();
            path
        };
        let traces = BTreeMap::from([
            (
                "app::api".to_string(),
                vec![
                    record(
                        "1.trace",
                        &["f ROOT/app/tests/data/sample.json", "f ROOT/target/debug/app"],
                    ),
                    record("2.trace", &["d ROOT/app/tests/data", "f ROOT/app/../core/missing.txt"]),
                ],
            ),
            // The second test left no records.
            ("app".to_string(), vec![record("3.trace", &[]), repo.0.join("target/none.trace")]),
            ("core".to_string(), vec![]),
        ]);
        let mut passed = passing(&ALL);
        plan.add_reads(&mut passed, &traces).unwrap();
        let git = tree::open(&repo.0).unwrap();
        let settled = trace::settle(&git, Some("target"), passed["app::api"].clone()).unwrap();
        assert_eq!(settled[READ], group(&["app/tests/data/", "core/missing.txt"]));
        assert_eq!(passed["core"][READ], group(&[]));
        assert!(!passed["app"].contains_key(READ));
        assert!(!passed["util"].contains_key(READ));
    }

    #[test]
    fn a_directory_as_input_covers_what_is_in_it() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        // The build script of `util` reads a directory in `app`.
        let mut passed = passing(&ALL);
        let util = passed.get_mut("util").unwrap();
        util.get_mut("package:util").unwrap().insert("app/tests/data/".to_string());
        assert!(plan(&repo, &db).record(&db, &passed).unwrap());
        repo.write("app/tests/data/new.json", "{}\n");
        let plan = plan(&repo, &db);
        // A new file also counts for the package it is in.
        assert_eq!(run(&plan), ["app", "app::api", "util"]);
        assert_eq!(
            plan.details["util"].changes,
            [("app/tests/data/new.json".to_string(), "package:util".to_string())]
        );
    }

    #[test]
    fn a_variable_read_at_compile_time_is_an_input() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        let mut passed = passing(&ALL);
        let path = std::env::var("PATH").unwrap();
        let own = passed.get_mut("core").unwrap().get_mut("own").unwrap();
        own.insert(format!("env:PATH={path}"));
        assert!(plan(&repo, &db).record(&db, &passed).unwrap());
        assert!(plan(&repo, &db).run.is_empty());

        // The same, with a value that it does not have now.
        db.clear_tests(None).unwrap();
        let own = passed.get_mut("core").unwrap().get_mut("own").unwrap();
        own.clear();
        own.insert("env:PATH=/somewhere/else".to_string());
        assert!(plan(&repo, &db).record(&db, &passed).unwrap());
        let plan = plan(&repo, &db);
        assert_eq!(run(&plan), ["core"]);
        assert_eq!(plan.details["core"].changes, [("env PATH".to_string(), "own".to_string())]);
    }

    #[test]
    fn a_selection_narrows_the_plan() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        repo.write("core/src/lib.rs", "pub fn changed() {}\n");
        let chosen = plan_for(&repo, &db, &["app", "util"]);
        assert_eq!(run(&chosen), ["app", "app::api"]);
        assert_eq!(skipped(&chosen), ["util"]);
        let selection = ["nope".to_string()];
        assert!(Plan::new(Some(&repo.0.join("Cargo.toml")), "dev", &selection, &db).is_err());
    }

    #[test]
    fn a_target_that_was_only_selected_once_has_its_own_baseline() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        let only = plan_for(&repo, &db, &["util"]);
        assert!(only.record(&db, &passing(&["util"])).unwrap());
        let all = plan(&repo, &db);
        assert_eq!(run(&all), ["app", "app::api", "core"]);
        assert_eq!(skipped(&all), ["util"]);
        let line = "Testing 3 of 4 targets: app, app::api, core (1 unchanged since the last run)";
        assert_eq!(all.summary(), line);
    }

    #[test]
    fn another_profile_starts_from_nothing() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        let release = Plan::new(Some(&repo.0.join("Cargo.toml")), "release", &[], &db).unwrap();
        assert_eq!(run(&release), ALL);
    }

    #[test]
    fn nothing_is_remembered_when_the_working_tree_moved_on() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        let plan = plan(&repo, &db);
        // An edit while the tests ran.
        repo.write("core/src/lib.rs", "pub fn edited_meanwhile() {}\n");
        assert!(!plan.record(&db, &passing(&ALL)).unwrap());
        assert!(db.tested(&plan.context).unwrap().is_empty());
    }

    #[test]
    fn a_target_without_its_file_lists_counts_as_untested() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        let plan_before = plan(&repo, &db);
        let tree = plan_before.tree.to_string();
        db.record_tested(&plan_before.context, &tree, "core", r#"{"own":"missing"}"#).unwrap();
        db.record_tested(&plan_before.context, &tree, "util", "not json").unwrap();
        let after = plan(&repo, &db);
        assert_eq!(after.run["core"], Reason::Untested);
        assert_eq!(after.run["util"], Reason::Untested);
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
            plan(&repo, &db).explain("core").unwrap(),
            "core: tested\n  baseline: none: it did not pass on any state in the history"
        );
        pass_all(&repo, &db);
        let head = repo.git(&["rev-parse", "--short=7", "HEAD"]);
        assert_eq!(
            plan(&repo, &db).explain("core").unwrap(),
            "core: skipped\n  baseline: the working tree as it is\n  none of its inputs changed since"
        );

        repo.write("core/src/lib.rs", "pub fn changed() {}\n");
        repo.write("app/tests/data/sample.json", "[]\n");
        let changed = plan(&repo, &db);
        assert_eq!(
            changed.explain("app::api").unwrap(),
            format!(
                "app::api: tested\n  baseline: {head} (HEAD)\n  changed since:\n    app/tests/data/sample.json (in app)\n    core/src/lib.rs (lib:core)"
            )
        );
        assert_eq!(
            changed.explain("core").unwrap(),
            format!(
                "core: tested\n  baseline: {head} (HEAD)\n  changed since:\n    core/src/lib.rs (own)"
            )
        );
        // The name of a package stands for all of its targets.
        let app = changed.explain("app").unwrap();
        assert!(app.starts_with("app: tested\n"), "{app}");
        let both = changed.explain("util").unwrap();
        assert!(both.starts_with("util: skipped\n"), "{both}");
        assert!(changed.explain("nope").is_err());

        repo.commit();
        repo.write("README.md", "hello\n");
        assert_eq!(
            plan(&repo, &db).explain("util").unwrap(),
            format!(
                "util: tested\n  baseline: {head} (1 commit back)\n  changed since: README.md, which may matter to every target"
            )
        );
    }

    #[test]
    fn one_target_reads_right() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        let only = plan_for(&repo, &db, &["util"]);
        assert_eq!(only.summary(), "Testing the target: none passed on a state in the history");
        assert!(only.record(&db, &passing(&["util"])).unwrap());
        let again = plan_for(&repo, &db, &["util"]);
        assert_eq!(again.summary(), "Nothing to test: 1 target unchanged since the last run");
    }

    #[test]
    fn run_all_skips_nothing() {
        let repo = workspace();
        let db = Db::in_memory().unwrap();
        pass_all(&repo, &db);
        let mut plan = plan(&repo, &db);
        plan.run_all();
        assert_eq!(run(&plan), ALL);
        assert!(plan.skipped.is_empty());
    }
}

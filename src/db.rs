//! History of test executions, and the per-test estimates derived from it.

use anyhow::{Context as _, Result};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

/// How many of the most recent passing runs an estimate is based on.
const WINDOW: usize = 5;
/// Safety margin on memory: overshooting memory is worse than overshooting CPU.
const MEMORY_MARGIN: f64 = 1.2;
/// How long a result is kept after it was last written.
const KEEP_RESULTS: Duration = Duration::from_secs(90 * 24 * 60 * 60);
/// How often old results are looked for.
const CLEAN_UP_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// Lowest CPU weight a test can have. Caps concurrency at 10 tests per core.
pub const MIN_CPU: f64 = 0.1;

pub struct Record<'a> {
    /// The project the test belongs to, see `context::project`.
    pub project: &'a str,
    pub binary: &'a str,
    pub test: &'a str,
    pub profile: &'a str,
    pub passed: bool,
    pub wall_us: u64,
    pub cpu_us: u64,
    pub max_rss_kb: u64,
    /// Tests running at the moment this one started, itself included.
    pub concurrent: usize,
    /// 1 for the first run of the test in this invocation, 2 for its first retry.
    pub attempt: usize,
}

#[derive(Clone, Copy)]
pub struct Estimate {
    /// Wall-clock seconds.
    pub wall: f64,
    /// The longest of the runs the estimate is based on, for the timeout.
    pub max_wall: f64,
    /// Cores kept busy on average: CPU time / wall time.
    pub cpu: f64,
    pub mem_kb: u64,
}

/// What a test result holds for, besides the files: a tree that passed
/// counts only where all of this is the same.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Context {
    /// The git directory that all worktrees of the repository share.
    pub gitroot: String,
    /// The manifest of the cargo workspace, as its path in the repository.
    /// It is the same in every worktree, and tells apart the workspaces of
    /// a repository that has more than one.
    pub cargoroot: String,
    pub profile: String,
    /// Version and commit of the compiler.
    pub toolchain: String,
    /// The target triple the tests are built for.
    pub target: String,
    /// Hash of the environment variables that tests may depend on.
    pub env: String,
}

pub struct Db(Connection);

pub fn default_path() -> PathBuf {
    if let Some(path) = std::env::var_os("SMARTEST_DB") {
        return path.into();
    }
    let state = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/state")
    });
    state.join("smartest/history.db")
}

impl Db {
    pub fn open() -> Result<Self> {
        let path = default_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn =
            Connection::open(&path).with_context(|| format!("opening {}", path.display()))?;
        Self::set_up(conn)
    }

    /// A database that is gone when it is dropped.
    #[cfg(test)]
    pub fn in_memory() -> Result<Self> {
        Self::set_up(Connection::open_in_memory()?)
    }

    fn set_up(conn: Connection) -> Result<Self> {
        // Rows from when whole packages were remembered say nothing about
        // the inputs of a target. All they cost is one full run.
        let outdated = conn.prepare("SELECT 1 FROM tested LIMIT 0").is_ok()
            && conn.prepare("SELECT inputs FROM tested LIMIT 0").is_err();
        if outdated {
            conn.execute_batch("DROP TABLE tested")?;
        }
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // One row is written per test; don't sync the disk for each of them.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS runs (
                id INTEGER PRIMARY KEY,
                started_at INTEGER NOT NULL DEFAULT (unixepoch()),
                binary TEXT NOT NULL,
                test TEXT NOT NULL,
                profile TEXT NOT NULL,
                passed INTEGER NOT NULL,
                wall_us INTEGER NOT NULL,
                cpu_us INTEGER NOT NULL,
                max_rss_kb INTEGER NOT NULL,
                concurrent INTEGER NOT NULL,
                attempt INTEGER NOT NULL DEFAULT 1
            );
            -- A row says: all tests of the target passed on this tree, and
            -- these were the files it was built from. The time is for
            -- cleaning up only, nothing is selected by it.
            CREATE TABLE IF NOT EXISTS tested (
                gitroot TEXT NOT NULL,
                cargoroot TEXT NOT NULL,
                profile TEXT NOT NULL,
                toolchain TEXT NOT NULL,
                target TEXT NOT NULL,
                env TEXT NOT NULL,
                tree TEXT NOT NULL,
                test_target TEXT NOT NULL,
                inputs TEXT NOT NULL,
                tested_at INTEGER NOT NULL DEFAULT (unixepoch()),
                PRIMARY KEY (gitroot, cargoroot, profile, toolchain, target, env, tree, test_target)
            ) WITHOUT ROWID;
            -- A row says: a test of the target failed on this tree. A tree
            -- has a row here or in `tested` for a target, never in both:
            -- the latest result counts. The time is for reports only.
            CREATE TABLE IF NOT EXISTS failed (
                gitroot TEXT NOT NULL,
                cargoroot TEXT NOT NULL,
                profile TEXT NOT NULL,
                toolchain TEXT NOT NULL,
                target TEXT NOT NULL,
                env TEXT NOT NULL,
                tree TEXT NOT NULL,
                test_target TEXT NOT NULL,
                failed_at INTEGER NOT NULL DEFAULT (unixepoch()),
                PRIMARY KEY (gitroot, cargoroot, profile, toolchain, target, env, tree, test_target)
            ) WITHOUT ROWID;
            -- When the old rows were last cleaned up.
            CREATE TABLE IF NOT EXISTS upkeep (
                task TEXT PRIMARY KEY,
                done_at INTEGER NOT NULL
            ) WITHOUT ROWID;
            -- Lists of files, by their hash. Many rows share a list.
            CREATE TABLE IF NOT EXISTS inputs (
                hash TEXT PRIMARY KEY,
                files TEXT NOT NULL
            ) WITHOUT ROWID;",
        )?;
        // Databases from before retries don't have this column.
        if conn.prepare("SELECT attempt FROM runs LIMIT 0").is_err() {
            conn.execute_batch("ALTER TABLE runs ADD COLUMN attempt INTEGER NOT NULL DEFAULT 1")?;
        }
        // Runs from before they were kept by project have an empty one, and
        // are not used for any.
        if conn.prepare("SELECT project FROM runs LIMIT 0").is_err() {
            conn.execute_batch("ALTER TABLE runs ADD COLUMN project TEXT NOT NULL DEFAULT ''")?;
        }
        conn.execute_batch(
            "DROP INDEX IF EXISTS runs_by_test;
             CREATE INDEX IF NOT EXISTS runs_by_project
                ON runs (project, profile, binary, test, id);",
        )?;
        Ok(Db(conn))
    }

    pub fn record(&self, r: &Record) -> Result<()> {
        self.0.execute(
            "INSERT INTO runs (binary, test, profile, passed, wall_us, cpu_us, max_rss_kb, concurrent, attempt, project)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                r.binary,
                r.test,
                r.profile,
                r.passed,
                r.wall_us as i64,
                r.cpu_us as i64,
                r.max_rss_kb as i64,
                r.concurrent as i64,
                r.attempt as i64,
                r.project
            ],
        )?;
        Ok(())
    }

    /// Forget how long the tests of `project` take and what they use, or
    /// those of all projects. Returns the number of runs forgotten.
    pub fn clear_timing(&self, project: Option<&str>) -> Result<usize> {
        Ok(match project {
            Some(project) => self.0.execute("DELETE FROM runs WHERE project = ?1", [project])?,
            None => self.0.execute("DELETE FROM runs", [])?,
        })
    }

    /// Forget which packages passed on which tree in the repository with
    /// this git directory, or in all of them. Returns the number of rows forgotten.
    pub fn clear_tests(&self, gitroot: Option<&str>) -> Result<usize> {
        Ok(match gitroot {
            Some(gitroot) => {
                self.0.execute("DELETE FROM failed WHERE gitroot = ?1", [gitroot])?;
                self.0.execute("DELETE FROM tested WHERE gitroot = ?1", [gitroot])?
            }
            None => {
                self.0.execute("DELETE FROM failed", [])?;
                self.0.execute("DELETE FROM tested", [])?
            }
        })
    }

    /// Remove the results that are older than `keep` at the time `now`,
    /// in seconds since 1970, and the lists of files that no result
    /// refers to any more. Returns the number of results removed.
    pub fn clean_up(&self, now: i64, keep: Duration) -> Result<usize> {
        let before = now - keep.as_secs() as i64;
        let mut removed = self.0.execute("DELETE FROM tested WHERE tested_at < ?1", [before])?;
        removed += self.0.execute("DELETE FROM failed WHERE failed_at < ?1", [before])?;
        self.0.execute(
            "DELETE FROM inputs WHERE hash NOT IN
                (SELECT value FROM tested, json_each(tested.inputs))",
            [],
        )?;
        Ok(removed)
    }

    /// Clean up as above, unless that was done within the last day.
    /// Results that are in use are written again by every run, so only
    /// those of states that nobody came back to get old.
    pub fn clean_up_if_due(&self) -> Result<usize> {
        let now: i64 = self.0.query_row("SELECT unixepoch()", [], |row| row.get(0))?;
        let last: Option<i64> = self
            .0
            .query_row("SELECT done_at FROM upkeep WHERE task = 'clean up'", [], |row| row.get(0))
            .optional()?;
        if last.is_some_and(|last| now - last < CLEAN_UP_EVERY.as_secs() as i64) {
            return Ok(0);
        }
        self.0.execute(
            "INSERT INTO upkeep (task, done_at) VALUES ('clean up', ?1)
             ON CONFLICT DO UPDATE SET done_at = excluded.done_at",
            [now],
        )?;
        self.clean_up(now, KEEP_RESULTS)
    }

    /// Record that a test of the target `test_target` failed on `tree`.
    /// A pass on that tree does not count any more.
    pub fn record_failed(&self, context: &Context, tree: &str, test_target: &str) -> Result<()> {
        let key = params![
            context.gitroot,
            context.cargoroot,
            context.profile,
            context.toolchain,
            context.target,
            context.env,
            tree,
            test_target
        ];
        self.0.execute(
            "DELETE FROM tested
             WHERE gitroot = ?1 AND cargoroot = ?2 AND profile = ?3 AND toolchain = ?4
               AND target = ?5 AND env = ?6 AND tree = ?7 AND test_target = ?8",
            key,
        )?;
        self.0.execute(
            "INSERT INTO failed
                (gitroot, cargoroot, profile, toolchain, target, env, tree, test_target)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT DO UPDATE SET failed_at = unixepoch()",
            key,
        )?;
        Ok(())
    }

    /// The trees that targets failed on, by tree.
    pub fn failed(&self, context: &Context) -> Result<HashMap<String, HashSet<String>>> {
        let mut statement = self.0.prepare(
            "SELECT tree, test_target FROM failed
             WHERE gitroot = ?1 AND cargoroot = ?2 AND profile = ?3 AND toolchain = ?4
               AND target = ?5 AND env = ?6",
        )?;
        let rows = statement.query_map(
            params![
                context.gitroot,
                context.cargoroot,
                context.profile,
                context.toolchain,
                context.target,
                context.env
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;
        let mut trees: HashMap<String, HashSet<String>> = HashMap::new();
        for row in rows {
            let (tree, test_target) = row?;
            trees.entry(tree).or_default().insert(test_target);
        }
        Ok(trees)
    }

    /// Record that all tests of the target `test_target` passed on `tree`,
    /// with `inputs` saying what it was built from. Doing so again only
    /// renews the time. A failure on that tree does not count any more.
    pub fn record_tested(
        &self,
        context: &Context,
        tree: &str,
        test_target: &str,
        inputs: &str,
    ) -> Result<()> {
        self.0.execute(
            "DELETE FROM failed
             WHERE gitroot = ?1 AND cargoroot = ?2 AND profile = ?3 AND toolchain = ?4
               AND target = ?5 AND env = ?6 AND tree = ?7 AND test_target = ?8",
            params![
                context.gitroot,
                context.cargoroot,
                context.profile,
                context.toolchain,
                context.target,
                context.env,
                tree,
                test_target
            ],
        )?;
        self.0.execute(
            "INSERT INTO tested
                (gitroot, cargoroot, profile, toolchain, target, env, tree, test_target, inputs)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT DO UPDATE SET tested_at = unixepoch(), inputs = excluded.inputs",
            params![
                context.gitroot,
                context.cargoroot,
                context.profile,
                context.toolchain,
                context.target,
                context.env,
                tree,
                test_target,
                inputs
            ],
        )?;
        Ok(())
    }

    /// Every tree with tests that passed in this context: the targets that
    /// passed on it, each with its inputs.
    pub fn tested(&self, context: &Context) -> Result<HashMap<String, HashMap<String, String>>> {
        let mut statement = self.0.prepare(
            "SELECT tree, test_target, inputs FROM tested
             WHERE gitroot = ?1 AND cargoroot = ?2 AND profile = ?3 AND toolchain = ?4
               AND target = ?5 AND env = ?6",
        )?;
        let rows = statement.query_map(
            params![
                context.gitroot,
                context.cargoroot,
                context.profile,
                context.toolchain,
                context.target,
                context.env
            ],
            |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
            },
        )?;
        let mut trees: HashMap<String, HashMap<String, String>> = HashMap::new();
        for row in rows {
            let (tree, test_target, inputs) = row?;
            trees.entry(tree).or_default().insert(test_target, inputs);
        }
        Ok(trees)
    }

    /// Keep a list of files under its hash.
    pub fn store_files(&self, hash: &str, files: &str) -> Result<()> {
        self.0.execute(
            "INSERT INTO inputs (hash, files) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
            params![hash, files],
        )?;
        Ok(())
    }

    /// The list of files with this hash.
    pub fn files(&self, hash: &str) -> Result<Option<String>> {
        let mut statement = self.0.prepare("SELECT files FROM inputs WHERE hash = ?1")?;
        let mut rows = statement.query_map([hash], |row| row.get::<_, String>(0))?;
        Ok(rows.next().transpose()?)
    }

    /// Estimates for every test with at least one passing run, keyed by (binary, test).
    pub fn estimates(
        &self,
        project: &str,
        profile: &str,
    ) -> Result<HashMap<(String, String), Estimate>> {
        let mut statement = self.0.prepare(
            "SELECT binary, test, wall_us, cpu_us, max_rss_kb FROM (
                SELECT *, row_number() OVER (PARTITION BY binary, test ORDER BY id DESC) AS recency
                FROM runs WHERE project = ?1 AND profile = ?2 AND passed = 1
             ) WHERE recency <= ?3",
        )?;
        let mut samples: HashMap<(String, String), Vec<(f64, f64, u64)>> = HashMap::new();
        let rows = statement.query_map(params![project, profile, WINDOW as i64], |row| {
            Ok((
                (row.get::<_, String>(0)?, row.get::<_, String>(1)?),
                (
                    row.get::<_, f64>(2)? / 1e6,
                    row.get::<_, f64>(3)? / 1e6,
                    row.get::<_, i64>(4)? as u64,
                ),
            ))
        })?;
        for row in rows {
            let (key, sample) = row?;
            samples.entry(key).or_default().push(sample);
        }
        Ok(samples
            .into_iter()
            .map(|(key, runs)| {
                let wall = median(runs.iter().map(|r| r.0).collect());
                // Waiting for a busy CPU or a shared lock lowers the ratio, so the
                // highest one seen is the closest to what the test needs when
                // nothing is in its way. A median would drift down run after run.
                let cpu = runs.iter().map(|r| r.1 / r.0.max(1e-6)).fold(0.0, f64::max);
                let peak = runs.iter().map(|r| r.2).max().unwrap_or(0);
                let estimate = Estimate {
                    wall,
                    max_wall: runs.iter().map(|r| r.0).fold(0.0, f64::max),
                    cpu: cpu.max(MIN_CPU),
                    mem_kb: (peak as f64 * MEMORY_MARGIN) as u64,
                };
                (key, estimate)
            })
            .collect())
    }
}

pub fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

#[cfg(test)]
mod tests {
    use super::*;

    const TREE_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TREE_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn context() -> Context {
        Context {
            gitroot: "/home/me/project/.git".into(),
            cargoroot: "Cargo.toml".into(),
            profile: "debug".into(),
            toolchain: "1.90.0 (abcdef)".into(),
            target: "x86_64-unknown-linux-gnu".into(),
            env: "e3b0".into(),
        }
    }

    /// The targets that passed on a tree, without their inputs.
    fn names(targets: &HashMap<String, String>) -> Vec<&str> {
        let mut names: Vec<&str> = targets.keys().map(String::as_str).collect();
        names.sort();
        names
    }

    #[test]
    fn nothing_is_tested_at_first() {
        let db = Db::in_memory().unwrap();
        assert!(db.tested(&context()).unwrap().is_empty());
    }

    #[test]
    fn tested_packages_come_back_by_tree() {
        let db = Db::in_memory().unwrap();
        db.record_tested(&context(), TREE_A, "core", "{}").unwrap();
        db.record_tested(&context(), TREE_A, "app", "{}").unwrap();
        db.record_tested(&context(), TREE_B, "core", "{}").unwrap();
        let tested = db.tested(&context()).unwrap();
        assert_eq!(tested.len(), 2);
        assert_eq!(names(&tested[TREE_A]), ["app", "core"]);
        assert_eq!(names(&tested[TREE_B]), ["core"]);
    }

    #[test]
    fn every_part_of_the_context_has_to_match() {
        let db = Db::in_memory().unwrap();
        db.record_tested(&context(), TREE_A, "core", "{}").unwrap();
        let others = [
            Context { gitroot: "/home/me/other/.git".into(), ..context() },
            Context { cargoroot: "tools/Cargo.toml".into(), ..context() },
            Context { profile: "release".into(), ..context() },
            Context { toolchain: "1.91.0 (012345)".into(), ..context() },
            Context { target: "aarch64-unknown-linux-gnu".into(), ..context() },
            Context { env: "ffff".into(), ..context() },
        ];
        for other in &others {
            assert!(db.tested(other).unwrap().is_empty(), "{other:?}");
        }
        // Results in another context don't get in the way of this one either.
        for other in &others {
            db.record_tested(other, TREE_B, "app", "{}").unwrap();
        }
        let tested = db.tested(&context()).unwrap();
        assert_eq!(tested.len(), 1);
        assert_eq!(names(&tested[TREE_A]), ["core"]);
    }

    #[test]
    fn recording_twice_keeps_one_row_and_renews_the_time() {
        let db = Db::in_memory().unwrap();
        db.record_tested(&context(), TREE_A, "core", "{}").unwrap();
        db.0.execute("UPDATE tested SET tested_at = 1", []).unwrap();
        db.record_tested(&context(), TREE_A, "core", "{}").unwrap();
        let (count, time): (i64, i64) =
            db.0.query_row("SELECT count(*), max(tested_at) FROM tested", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(count, 1);
        assert!(time > 1);
    }

    fn run<'a>(project: &'a str, test: &'a str) -> Record<'a> {
        Record {
            project,
            binary: "core",
            test,
            profile: "dev",
            passed: true,
            wall_us: 1000,
            cpu_us: 500,
            max_rss_kb: 2048,
            concurrent: 1,
            attempt: 1,
        }
    }

    #[test]
    fn timing_is_kept_by_project() {
        let db = Db::in_memory().unwrap();
        db.record(&run("/a/.git", "works")).unwrap();
        db.record(&run("/a/.git", "also")).unwrap();
        db.record(&run("/b/.git", "works")).unwrap();
        assert_eq!(db.estimates("/a/.git", "dev").unwrap().len(), 2);
        assert_eq!(db.estimates("/b/.git", "dev").unwrap().len(), 1);
        assert!(db.estimates("/c/.git", "dev").unwrap().is_empty());
        assert!(db.estimates("/a/.git", "release").unwrap().is_empty());
    }

    #[test]
    fn clearing_acts_on_one_project_or_on_all() {
        let db = Db::in_memory().unwrap();
        let other = Context { gitroot: "/home/me/other/.git".into(), ..context() };
        for _ in 0..2 {
            db.record(&run(&context().gitroot, "works")).unwrap();
            db.record(&run(&other.gitroot, "works")).unwrap();
            db.record_tested(&context(), TREE_A, "core", "{}").unwrap();
            db.record_tested(&context(), TREE_B, "core", "{}").unwrap();
            db.record_tested(&other, TREE_A, "core", "{}").unwrap();
        }

        // Tests and timing are cleared apart from each other.
        assert_eq!(db.clear_tests(Some(&context().gitroot)).unwrap(), 2);
        assert!(db.tested(&context()).unwrap().is_empty());
        assert_eq!(db.tested(&other).unwrap().len(), 1);
        assert_eq!(db.estimates(&context().gitroot, "dev").unwrap().len(), 1);

        assert_eq!(db.clear_timing(Some(&context().gitroot)).unwrap(), 2);
        assert!(db.estimates(&context().gitroot, "dev").unwrap().is_empty());
        assert_eq!(db.estimates(&other.gitroot, "dev").unwrap().len(), 1);
        assert_eq!(db.tested(&other).unwrap().len(), 1);

        assert_eq!(db.clear_tests(None).unwrap(), 1);
        assert_eq!(db.clear_timing(None).unwrap(), 2);
        assert!(db.tested(&other).unwrap().is_empty());
        assert!(db.estimates(&other.gitroot, "dev").unwrap().is_empty());
    }

    #[test]
    fn runs_from_before_projects_are_kept_but_not_used() {
        let db = Db::in_memory().unwrap();
        db.0.execute(
            "INSERT INTO runs (binary, test, profile, passed, wall_us, cpu_us, max_rss_kb, concurrent)
             VALUES ('core', 'works', 'dev', 1, 1000, 500, 2048, 1)",
            [],
        )
        .unwrap();
        assert!(db.estimates("/a/.git", "dev").unwrap().is_empty());
        assert_eq!(db.clear_timing(Some("/a/.git")).unwrap(), 0);
        assert_eq!(db.clear_timing(None).unwrap(), 1);
    }

    #[test]
    fn recording_again_replaces_the_inputs() {
        let db = Db::in_memory().unwrap();
        db.record_tested(&context(), TREE_A, "core", r#"{"own":"1"}"#).unwrap();
        db.record_tested(&context(), TREE_A, "core", r#"{"own":"2"}"#).unwrap();
        assert_eq!(db.tested(&context()).unwrap()[TREE_A]["core"], r#"{"own":"2"}"#);
    }

    #[test]
    fn old_results_and_their_lists_are_cleaned_up() {
        let db = Db::in_memory().unwrap();
        let context = context();
        for (hash, files) in [("h-old", "old.rs"), ("h-new", "new.rs"), ("h-both", "both.rs")] {
            db.store_files(hash, files).unwrap();
        }
        db.record_tested(&context, TREE_A, "old", r#"{"own":"h-old","lib:x":"h-both"}"#).unwrap();
        db.record_tested(&context, TREE_B, "new", r#"{"own":"h-new","lib:x":"h-both"}"#).unwrap();
        db.record_failed(&context, TREE_A, "broken-long-ago").unwrap();
        db.record_failed(&context, TREE_B, "broken-now").unwrap();
        let day = 24 * 60 * 60;
        let now: i64 = db.0.query_row("SELECT unixepoch()", [], |row| row.get(0)).unwrap();
        for table in ["tested", "failed"] {
            let column = if table == "tested" { "tested_at" } else { "failed_at" };
            let sql = format!("UPDATE {table} SET {column} = ?1 WHERE tree = ?2");
            db.0.execute(&sql, params![now - 100 * day, TREE_A]).unwrap();
        }
        // Not due yet at first: the table says when it was last done.
        assert_eq!(db.clean_up_if_due().unwrap(), 2);
        assert_eq!(db.clean_up_if_due().unwrap(), 0);

        let tested = db.tested(&context).unwrap();
        assert_eq!(tested.keys().collect::<Vec<_>>(), [TREE_B]);
        assert_eq!(db.failed(&context).unwrap().keys().collect::<Vec<_>>(), [TREE_B]);
        assert_eq!(db.files("h-old").unwrap(), None);
        assert!(db.files("h-new").unwrap().is_some());
        assert!(db.files("h-both").unwrap().is_some());
        // Nothing is too old for a longer memory.
        assert_eq!(db.clean_up(now, Duration::from_secs(200 * day as u64)).unwrap(), 0);
        assert_eq!(db.clean_up(now + 100 * day, KEEP_RESULTS).unwrap(), 2);
        assert_eq!(db.files("h-both").unwrap(), None);
    }

    #[test]
    fn file_lists_are_kept_by_hash() {
        let db = Db::in_memory().unwrap();
        assert_eq!(db.files("abc").unwrap(), None);
        db.store_files("abc", "src/lib.rs\nsrc/a.rs").unwrap();
        db.store_files("abc", "ignored, the hash says it is the same").unwrap();
        assert_eq!(db.files("abc").unwrap().as_deref(), Some("src/lib.rs\nsrc/a.rs"));
    }

    #[test]
    fn a_table_from_before_targets_is_replaced() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE tested (gitroot TEXT, tree TEXT, package TEXT);
             INSERT INTO tested VALUES ('/a/.git', 'aaaa', 'core');",
        )
        .unwrap();
        let db = Db::set_up(conn).unwrap();
        assert!(db.tested(&context()).unwrap().is_empty());
        db.record_tested(&context(), TREE_A, "core", "{}").unwrap();
    }

    #[test]
    fn the_time_does_not_identify_a_row() {
        let db = Db::in_memory().unwrap();
        let key: String =
            db.0.query_row(
                "SELECT group_concat(name) FROM pragma_table_info('tested') WHERE pk > 0",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!key.contains("tested_at"), "{key}");
        assert_eq!(key.split(',').count(), 8);
        assert!(!key.contains("inputs"), "{key}");
    }
}

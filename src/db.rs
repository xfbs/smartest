//! History of test executions, and the per-test estimates derived from it.

use anyhow::{Context as _, Result};
use rusqlite::{Connection, params};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// How many of the most recent passing runs an estimate is based on.
const WINDOW: usize = 5;
/// Safety margin on memory: overshooting memory is worse than overshooting CPU.
const MEMORY_MARGIN: f64 = 1.2;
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
            -- A row says: all tests of the package passed on this tree. The
            -- time is for cleaning up only, nothing is selected by it.
            CREATE TABLE IF NOT EXISTS tested (
                gitroot TEXT NOT NULL,
                cargoroot TEXT NOT NULL,
                profile TEXT NOT NULL,
                toolchain TEXT NOT NULL,
                target TEXT NOT NULL,
                env TEXT NOT NULL,
                tree TEXT NOT NULL,
                package TEXT NOT NULL,
                tested_at INTEGER NOT NULL DEFAULT (unixepoch()),
                PRIMARY KEY (gitroot, cargoroot, profile, toolchain, target, env, tree, package)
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
            Some(gitroot) => self.0.execute("DELETE FROM tested WHERE gitroot = ?1", [gitroot])?,
            None => self.0.execute("DELETE FROM tested", [])?,
        })
    }

    /// Record that all tests of `package` passed on `tree`. Doing so again
    /// only renews the time.
    pub fn record_tested(&self, context: &Context, tree: &str, package: &str) -> Result<()> {
        self.0.execute(
            "INSERT INTO tested (gitroot, cargoroot, profile, toolchain, target, env, tree, package)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT DO UPDATE SET tested_at = unixepoch()",
            params![
                context.gitroot,
                context.cargoroot,
                context.profile,
                context.toolchain,
                context.target,
                context.env,
                tree,
                package
            ],
        )?;
        Ok(())
    }

    /// Every tree with tests that passed in this context, and the packages
    /// that passed on it.
    pub fn tested(&self, context: &Context) -> Result<HashMap<String, HashSet<String>>> {
        let mut statement = self.0.prepare(
            "SELECT tree, package FROM tested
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
            let (tree, package) = row?;
            trees.entry(tree).or_default().insert(package);
        }
        Ok(trees)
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

    fn packages(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn nothing_is_tested_at_first() {
        let db = Db::in_memory().unwrap();
        assert!(db.tested(&context()).unwrap().is_empty());
    }

    #[test]
    fn tested_packages_come_back_by_tree() {
        let db = Db::in_memory().unwrap();
        db.record_tested(&context(), TREE_A, "core").unwrap();
        db.record_tested(&context(), TREE_A, "app").unwrap();
        db.record_tested(&context(), TREE_B, "core").unwrap();
        let tested = db.tested(&context()).unwrap();
        assert_eq!(tested.len(), 2);
        assert_eq!(tested[TREE_A], packages(&["core", "app"]));
        assert_eq!(tested[TREE_B], packages(&["core"]));
    }

    #[test]
    fn every_part_of_the_context_has_to_match() {
        let db = Db::in_memory().unwrap();
        db.record_tested(&context(), TREE_A, "core").unwrap();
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
            db.record_tested(other, TREE_B, "app").unwrap();
        }
        let tested = db.tested(&context()).unwrap();
        assert_eq!(tested.len(), 1);
        assert_eq!(tested[TREE_A], packages(&["core"]));
    }

    #[test]
    fn recording_twice_keeps_one_row_and_renews_the_time() {
        let db = Db::in_memory().unwrap();
        db.record_tested(&context(), TREE_A, "core").unwrap();
        db.0.execute("UPDATE tested SET tested_at = 1", []).unwrap();
        db.record_tested(&context(), TREE_A, "core").unwrap();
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
            db.record_tested(&context(), TREE_A, "core").unwrap();
            db.record_tested(&context(), TREE_B, "core").unwrap();
            db.record_tested(&other, TREE_A, "core").unwrap();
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
    }
}

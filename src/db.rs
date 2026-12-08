//! History of test executions, and the per-test estimates derived from it.

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use std::collections::HashMap;
use std::path::PathBuf;

/// How many of the most recent passing runs an estimate is based on.
const WINDOW: usize = 5;
/// Safety margin on memory: overshooting memory is worse than overshooting CPU.
const MEMORY_MARGIN: f64 = 1.2;
/// Lowest CPU weight a test can have. Caps concurrency at 10 tests per core.
pub const MIN_CPU: f64 = 0.1;

pub struct Record<'a> {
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
            CREATE INDEX IF NOT EXISTS runs_by_test ON runs (profile, binary, test, id);",
        )?;
        // Databases from before retries don't have this column.
        if conn.prepare("SELECT attempt FROM runs LIMIT 0").is_err() {
            conn.execute_batch("ALTER TABLE runs ADD COLUMN attempt INTEGER NOT NULL DEFAULT 1")?;
        }
        Ok(Db(conn))
    }

    pub fn record(&self, r: &Record) -> Result<()> {
        self.0.execute(
            "INSERT INTO runs (binary, test, profile, passed, wall_us, cpu_us, max_rss_kb, concurrent, attempt)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                r.binary,
                r.test,
                r.profile,
                r.passed,
                r.wall_us as i64,
                r.cpu_us as i64,
                r.max_rss_kb as i64,
                r.concurrent as i64,
                r.attempt as i64
            ],
        )?;
        Ok(())
    }

    /// Estimates for every test with at least one passing run, keyed by (binary, test).
    pub fn estimates(&self, profile: &str) -> Result<HashMap<(String, String), Estimate>> {
        let mut statement = self.0.prepare(
            "SELECT binary, test, wall_us, cpu_us, max_rss_kb FROM (
                SELECT *, row_number() OVER (PARTITION BY binary, test ORDER BY id DESC) AS recency
                FROM runs WHERE profile = ?1 AND passed = 1
             ) WHERE recency <= ?2",
        )?;
        let mut samples: HashMap<(String, String), Vec<(f64, f64, u64)>> = HashMap::new();
        let rows = statement.query_map(params![profile, WINDOW as i64], |row| {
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

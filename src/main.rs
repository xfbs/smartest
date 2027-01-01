mod baseline;
mod changed;
mod config;
mod context;
mod db;
mod discover;
mod features;
mod impact;
mod inputs;
mod sched;
mod trace;
mod tree;
mod ui;

use anyhow::{Context, Result, bail};
use changed::Plan;
use clap::Parser;
use db::{Db, Estimate, Record};
use discover::{CargoOpts, TestBinary, TestCase, Vars};
use inputs::Inputs;
use sched::{Budget, Used};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use trace::Tracer;
use ui::{Progress, Status, TestLine, Ui};

/// Memory assumed for a test without history when no other test has history either.
const DEFAULT_MEM_KB: u64 = 100 * 1024;
/// Share of the currently available memory that tests may use by default.
const MEMORY_SHARE: f64 = 0.8;
/// A test may take this many times its longest recent run before it is stopped.
const TIMEOUT_FACTOR: f64 = 10.0;
/// No test with history is stopped earlier than this.
const MIN_TIMEOUT: Duration = Duration::from_secs(60);
/// Timeout for a test without history.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);
/// Time a test gets to exit after SIGTERM, before SIGKILL.
const GRACE: Duration = Duration::from_secs(5);
/// How often to look for Ctrl-C while waiting for tests.
/// With more tests than this still failing after their second attempt, they
/// are taken as broken, not flaky, and don't run again one at a time.
const ALONE_LIMIT: usize = 10;
const POLL: Duration = Duration::from_millis(100);
/// Exit codes: tests failed, and stopped by a signal (128 + SIGINT, as shells do).
const EXIT_FAILED: u8 = 100;
const EXIT_INTERRUPTED: u8 = 130;

/// How far the run has been told to stop: 1 is to start no more tests and
/// wait for the running ones, 2 is to stop them, 3 and more is to kill them.
static INTERRUPTS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn count_interrupt(signal: libc::c_int) {
    // Ctrl-C goes one step at a time. SIGTERM and SIGHUP come from senders
    // that don't ask twice and may kill us soon, so they skip the waiting.
    INTERRUPTS.fetch_add(if signal == libc::SIGINT { 1 } else { 2 }, Ordering::Relaxed);
}

/// From here on, an interrupt ends the run in steps, and always with a
/// summary. Tests are in their own process groups, so the terminal does not
/// deliver Ctrl-C to them.
fn catch_interrupts() {
    let handler = count_interrupt as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        unsafe { libc::signal(signal, handler) };
    }
}

/// Build and run tests, scheduled by their measured CPU and memory use
#[derive(Parser)]
#[command(
    name = "cargo-smartest",
    bin_name = "cargo smartest",
    version,
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    run: RunArgs,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Build and run tests (the default when no subcommand is given)
    Run(RunArgs),
    /// Say why a test target is tested or skipped
    Explain(ExplainArgs),
    /// Manage what smartest remembers between runs
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
}

#[derive(clap::Subcommand)]
enum CacheAction {
    /// Forget how long the tests of this project take and how much CPU and
    /// memory they use
    ClearTiming(ClearArgs),
    /// Forget which targets of this project passed on which state, so that
    /// all are tested again
    ClearTests(ClearArgs),
}

#[derive(clap::Args)]
struct ClearArgs {
    /// Forget it for all projects, not only the one in the current directory
    #[arg(long)]
    all: bool,
}

#[derive(clap::Args)]
struct ExplainArgs {
    /// Name of a test target such as `app::api`, or of a package for all
    /// of its targets
    #[arg(value_name = "NAME")]
    package: String,
    #[arg(long)]
    manifest_path: Option<PathBuf>,
    #[arg(long)]
    release: bool,
    #[command(flatten)]
    flags: features::Flags,
}

#[derive(clap::Args)]
struct RunArgs {
    /// Only run tests whose "binary test" name contains one of these
    filters: Vec<String>,
    #[arg(long)]
    manifest_path: Option<PathBuf>,
    /// Package to test (default: the whole workspace)
    #[arg(short, long = "package")]
    packages: Vec<String>,
    #[arg(long)]
    release: bool,
    #[command(flatten)]
    flags: features::Flags,
    /// Test everything. By default, the targets that did not change since
    /// their tests last passed are skipped, see spec/selection.md. A test
    /// filter, --ignored and --include-ignored turn the skipping off as well.
    #[arg(long)]
    force_all: bool,
    /// Do not record which files the tests use. A target that is tested
    /// this way is rerun for any change to its package or to one that it
    /// depends on.
    #[arg(long)]
    no_trace: bool,
    /// Run only the tests marked `#[ignore]`
    #[arg(long)]
    ignored: bool,
    /// Run the tests marked `#[ignore]` as well
    #[arg(long, conflicts_with = "ignored")]
    include_ignored: bool,
    /// CPU budget in cores (default: all cores)
    #[arg(short, long)]
    jobs: Option<f64>,
    /// Memory budget in MiB (default: 80% of the memory available right now)
    #[arg(long)]
    mem_mb: Option<u64>,
    /// Run one test at a time, for clean measurements
    #[arg(long)]
    serial: bool,
    /// Ignore history: one core per test, no memory limit, listing order.
    /// This is what a conventional runner does; use it as a baseline.
    #[arg(long, conflicts_with = "serial")]
    naive: bool,
    /// Show the CPU and memory use of each test
    #[arg(short, long)]
    verbose: bool,
    /// Stop a test after this many seconds (default: 10 times its longest
    /// recent run and at least 60 s; 300 s for a test without history)
    #[arg(long, value_name = "SECONDS")]
    timeout: Option<f64>,
    /// A failed test runs again right away, with a full core to itself. If it
    /// fails again, it runs alone after all others, up to this many times.
    /// 0 turns both off. A test that passes in the end is reported as flaky
    /// and does not fail the run.
    #[arg(long, default_value_t = 1, value_name = "COUNT")]
    retries: usize,
}

struct Outcome {
    passed: bool,
    wall: Duration,
    cpu: Duration,
    max_rss_kb: u64,
    log: PathBuf,
}

/// Shared between the thread that waits for a test and the one that may stop it.
#[derive(Default)]
struct Reap {
    /// The process is gone and its pid may belong to something else by now.
    reaped: bool,
    /// The test was told to stop, so what is left of its process group is killed.
    signalled: bool,
}

#[derive(PartialEq)]
enum Stage {
    Running,
    /// SIGTERM was sent.
    Terminating,
    /// SIGKILL was sent.
    Killed,
}

/// A test process that has not finished yet.
struct Running {
    test: usize,
    since: Instant,
    /// Tests running when this one started, itself included.
    concurrent: usize,
    pid: libc::pid_t,
    reap: Arc<Mutex<Reap>>,
    stage: Stage,
    /// When to take the next step against it: SIGTERM, then SIGKILL.
    deadline: Instant,
    timed_out: bool,
    /// Stopped because the run was interrupted, so its result means nothing.
    interrupted: bool,
}

impl Running {
    /// Send `signal` to the test and everything it started.
    fn signal(&self, signal: libc::c_int) {
        let mut reap = self.reap.lock().unwrap();
        if !reap.reaped {
            reap.signalled = true;
            // The test is the leader of its own process group.
            unsafe { libc::kill(-self.pid, signal) };
        }
    }

    /// Stop the test: SIGTERM first, SIGKILL if it is still there after `GRACE`.
    fn stop(&mut self) {
        match self.stage {
            Stage::Running => {
                self.signal(libc::SIGTERM);
                self.stage = Stage::Terminating;
                self.deadline = Instant::now() + GRACE;
            }
            Stage::Terminating => {
                self.signal(libc::SIGKILL);
                self.stage = Stage::Killed;
            }
            Stage::Killed => {}
        }
    }
}

fn main() -> ExitCode {
    // Invoked as `cargo smartest ...`, cargo passes "smartest" as the first argument.
    let mut args: Vec<_> = std::env::args_os().collect();
    if args.get(1).is_some_and(|arg| arg == "smartest") {
        args.remove(1);
    }
    let cli = Cli::parse_from(args);
    let result = match cli.command {
        Some(Command::Run(args)) => run(&args),
        Some(Command::Explain(args)) => explain(&args),
        Some(Command::Cache { action }) => cache(&action),
        None => run(&cli.run),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::from(2)
        }
    }
}

fn explain(args: &ExplainArgs) -> Result<u8> {
    let profile = if args.release { "release" } else { "dev" };
    let metadata = impact::metadata(args.manifest_path.as_deref(), &args.flags)?;
    let config = config::load(impact::workspace_dir(&metadata)?)?;
    let plan = Plan::with(&metadata, &config, profile, &args.flags, &[], &Db::open()?)?;
    println!("{}", plan.explain(&args.package)?);
    Ok(0)
}

fn cache(action: &CacheAction) -> Result<u8> {
    let db = Db::open()?;
    // A project is a git repository with all its worktrees, or a
    // directory where there is no repository.
    let here = std::env::current_dir()?;
    let project = context::project(&here);
    let (count, what, all) = match action {
        CacheAction::ClearTiming(args) => {
            (db.clear_timing((!args.all).then_some(&project))?, "test runs", args.all)
        }
        CacheAction::ClearTests(args) => {
            (db.clear_tests((!args.all).then_some(&project))?, "tested states", args.all)
        }
    };
    let whose = if all { "all projects".to_string() } else { project };
    println!("Forgot {count} {what} of {whose}");
    Ok(0)
}

fn mem_available_kb() -> Result<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo")?;
    meminfo
        .lines()
        .find_map(|line| {
            line.strip_prefix("MemAvailable:")?.trim().strip_suffix("kB")?.trim().parse().ok()
        })
        .context("no MemAvailable in /proc/meminfo")
}

/// Start one test in a process group of its own. Output goes to `log`.
fn start(
    binary: &TestBinary,
    test: &TestCase,
    log: &Path,
    env: &Vars,
    tracer: Option<&Tracer>,
) -> Result<libc::pid_t> {
    let out = File::create(log)?;
    let mut cmd = discover::command(binary, env);
    if let Some(tracer) = tracer {
        // Retries add to the same file: what any attempt used counts.
        tracer.apply(&mut cmd, &log.with_extension("trace"));
    }
    cmd.stdout(out.try_clone()?).stderr(out);
    // A harness of its own takes no arguments that are known.
    if !test.whole {
        cmd.args(["--exact", &test.name, "--nocapture"]);
        if test.ignored {
            cmd.arg("--ignored");
        }
    }
    // Its own group, so that stopping the test also stops what it started.
    cmd.process_group(0);
    let child = cmd.spawn().with_context(|| format!("starting {}", binary.path.display()))?;
    Ok(child.id() as libc::pid_t)
}

/// Call `wait` until it is not interrupted by a signal.
fn uninterrupted(what: &str, mut wait: impl FnMut() -> libc::c_int) -> Result<()> {
    loop {
        if wait() >= 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error).context(what.to_string());
        }
    }
}

/// Wait for a test started at `since` to finish, and measure it.
fn wait(pid: libc::pid_t, reap: &Mutex<Reap>, since: Instant, log: PathBuf) -> Result<Outcome> {
    // First wait without reaping. Until it is reaped the pid can't be reused,
    // so no signal meant for the test can reach another process.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    uninterrupted("waitid", || unsafe {
        libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOWAIT)
    })?;
    let wall = since.elapsed();

    let mut reap = reap.lock().unwrap();
    if reap.signalled {
        // Children of a stopped test must not outlive it.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    // wait4 instead of Child::wait, because it also returns the resource usage.
    let mut status = 0;
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    uninterrupted("wait4", || unsafe { libc::wait4(pid, &mut status, 0, &mut usage) })?;
    reap.reaped = true;

    let micros = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
    Ok(Outcome {
        passed: libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        wall,
        cpu: Duration::from_micros(micros(usage.ru_utime) + micros(usage.ru_stime)),
        max_rss_kb: usage.ru_maxrss as u64,
        log,
    })
}

fn seconds(duration: f64) -> String {
    if duration >= 60.0 {
        format!("{}m{:02}s", duration as u64 / 60, duration as u64 % 60)
    } else {
        format!("{duration:.1}s")
    }
}

fn run(args: &RunArgs) -> Result<u8> {
    let profile = if args.release { "release" } else { "dev" };
    let db = Db::open()?;
    // Every run takes part in the bookkeeping, also when it skips nothing.
    // Results only count for a target when all of its tests ran.
    let complete = args.filters.is_empty() && !args.ignored;
    // A target that passed says nothing about its ignored tests, and
    // whoever names a test wants to see it run.
    let skipping = !args.force_all && complete && !args.include_ignored;
    let manifest = args.manifest_path.as_deref();
    // What is wrong with the workspace or its config file is said now, not
    // after a build.
    let metadata = impact::metadata(manifest, &args.flags)?;
    let config = config::load(impact::workspace_dir(&metadata)?)?;
    let mut plan = match Plan::with(&metadata, &config, profile, &args.flags, &args.packages, &db) {
        Ok(plan) => Some(plan),
        Err(error) => {
            if skipping {
                eprintln!("Testing everything, as there is no telling what changed: {error:#}");
            }
            None
        }
    };
    let mut packages = args.packages.clone();
    if let Some(plan) = &mut plan {
        if !skipping {
            plan.run_all();
        } else {
            eprintln!("{}", plan.summary());
            if plan.run.is_empty() {
                plan.record(&db, &BTreeMap::new())?;
                return Ok(0);
            }
            if !plan.skipped.is_empty() {
                // cargo builds by package: the other targets of these
                // packages are built too, but not run.
                packages = plan.packages_to_build().into_iter().collect();
            }
        }
    }
    // Cargo picks the features of a package for the packages it builds.
    // A build of some packages only tests what a build of all would test
    // if it gives every package the same features. Where it does not,
    // more packages are built until it does.
    let mut wanted = None;
    if !packages.is_empty() {
        let all = features::resolve(manifest, &args.flags, &BTreeSet::new());
        let widened = all.as_ref().map_err(|error| anyhow::anyhow!("{error:#}")).and_then(|all| {
            let selected: BTreeSet<String> = packages.iter().cloned().collect();
            let resolve =
                |packages: &BTreeSet<String>| features::resolve(manifest, &args.flags, packages);
            features::widen(all, &selected, &features::reach(&metadata), resolve)
        });
        match widened {
            Ok(widened) => {
                if args.verbose && widened.len() != packages.len() {
                    let also: Vec<&str> = widened
                        .iter()
                        .filter(|package| !packages.contains(package))
                        .map(String::as_str)
                        .collect();
                    let also = if widened.is_empty() {
                        "the whole workspace".into()
                    } else {
                        also.join(", ")
                    };
                    eprintln!("Also building {also}, for the features of the whole workspace");
                }
                packages = widened.into_iter().collect();
                wanted = all.ok();
            }
            // No telling: build everything.
            Err(_) => packages.clear(),
        }
    }
    let opts = CargoOpts {
        manifest_path: args.manifest_path.as_ref(),
        packages: &packages,
        release: args.release,
        flags: &args.flags,
    };
    let build = discover::build(&opts)?;
    // What cargo says it built has the last word.
    let off =
        wanted.map_or(Vec::new(), |wanted| features::off(&metadata, &wanted, &build.features));
    if !off.is_empty() {
        eprintln!(
            "Not remembering what passes: {} built with other features than in the whole workspace",
            off.join(", ")
        );
        plan = None;
    }
    let binaries = &build.binaries;
    let project = context::project(&build.root);
    // Tests only get the variables that are known not to matter, or to
    // matter in a way that is kept track of.
    let (env, removed) = config.env.filter(std::env::vars_os());
    if args.verbose && !removed.is_empty() {
        eprintln!("Not handed to tests: {}", removed.join(", "));
    }
    let (mut tests, unlisted) = discover::list(binaries, &env);
    // More may have been built than was asked for.
    if !args.packages.is_empty() {
        tests.retain(|test| args.packages.contains(&binaries[test.binary].package));
    }
    if let Some(plan) = plan.as_ref().filter(|_| skipping) {
        tests.retain(|test| plan.run.contains_key(&binaries[test.binary].id));
    }
    // What the targets that pass were built from, for the next run.
    let built = |plan: &Plan, failed: &BTreeSet<&str>| -> BTreeMap<String, Inputs> {
        let mut inputs = plan.inputs(&build);
        // A binary whose tests could not be listed did not run any.
        inputs.retain(|id, _| {
            plan.run.contains_key(id) && !failed.contains(id.as_str()) && !unlisted.contains(id)
        });
        inputs
    };
    let label = |test: &TestCase| format!("{} {}", binaries[test.binary].id, test.name);
    if !args.filters.is_empty() {
        tests
            .retain(|test| args.filters.iter().any(|filter| label(test).contains(filter.as_str())));
    }
    let matching = tests.len();
    tests.retain(|test| args.include_ignored || test.ignored == args.ignored);
    let skipped = matching - tests.len();
    let skipped_note = match skipped {
        0 => String::new(),
        count if args.ignored => format!(", {count} not ignored"),
        count => format!(", {count} ignored"),
    };
    if tests.is_empty() {
        // Changed targets without tests have nothing that could fail.
        if let Some(plan) = plan.as_ref().filter(|_| skipping) {
            plan.record(&db, &built(plan, &BTreeSet::new()))?;
            eprintln!("No tests in the targets that changed{skipped_note}");
            return Ok(0);
        }
        bail!("no tests to run{skipped_note}");
    }

    let history = if args.naive { Default::default() } else { db.estimates(&project, profile)? };
    let known: Vec<Option<Estimate>> = tests
        .iter()
        .map(|test| history.get(&(binaries[test.binary].id.clone(), test.name.clone())).copied())
        .collect();
    let unknown = known.iter().filter(|estimate| estimate.is_none()).count();

    let cores = std::thread::available_parallelism()?.get() as f64;
    let mut budget = Budget {
        cpu: args.jobs.unwrap_or(cores),
        mem_kb: match args.mem_mb {
            Some(mb) => mb * 1024,
            None if args.naive => u64::MAX,
            None => (mem_available_kb()? as f64 * MEMORY_SHARE) as u64,
        },
        max_concurrent: if args.serial { 1 } else { usize::MAX },
    };

    // A test without history gets a full core and the typical duration and
    // memory of the tests that do have history.
    let typical = |field: fn(&Estimate) -> f64| -> Option<f64> {
        let values: Vec<f64> = known.iter().flatten().map(field).collect();
        (!values.is_empty()).then(|| db::median(values))
    };
    let fallback = Estimate {
        wall: typical(|e| e.wall).unwrap_or(0.0),
        max_wall: 0.0,
        cpu: 1.0,
        mem_kb: match typical(|e| e.mem_kb as f64) {
            Some(kb) => kb as u64,
            None if args.naive => 0,
            None => DEFAULT_MEM_KB,
        },
    };
    let mut needs: Vec<Estimate> = known
        .iter()
        .map(|estimate| {
            let mut need = estimate.unwrap_or(fallback);
            // A test that wants more cores than the budget has still fits when it runs alone.
            need.cpu = need.cpu.min(budget.cpu);
            need
        })
        .collect();
    for (test, need) in tests.iter().zip(&needs) {
        if need.mem_kb > budget.mem_kb {
            eprintln!(
                "warning: {} needs about {} MiB, more than the memory budget; it will run alone",
                label(test),
                need.mem_kb / 1024
            );
        }
    }

    let timeouts: Vec<Duration> = known
        .iter()
        .map(|estimate| match (args.timeout, estimate) {
            (Some(seconds), _) => Duration::from_secs_f64(seconds),
            (None, Some(estimate)) => {
                Duration::from_secs_f64(estimate.max_wall * TIMEOUT_FACTOR).max(MIN_TIMEOUT)
            }
            (None, None) => DEFAULT_TIMEOUT,
        })
        .collect();

    // Tests without history first, then longest first.
    let mut queue: Vec<usize> = (0..tests.len()).collect();
    if !args.naive {
        queue.sort_by(|&a, &b| {
            (known[a].is_some(), -needs[a].wall)
                .partial_cmp(&(known[b].is_some(), -needs[b].wall))
                .unwrap()
        });
    }

    let have_eta = unknown < tests.len();
    let predicted = have_eta.then(|| sched::simulate(&queue, &needs, &[], &budget));
    eprint!("{} tests in {} binaries", tests.len(), binaries.len());
    if args.naive {
        eprintln!(", naive scheduling on {} cores", budget.cpu);
    } else {
        eprint!(", budget {} cores and {} MiB", budget.cpu, budget.mem_kb / 1024);
        match predicted {
            Some(eta) if unknown > 0 => {
                eprintln!(", estimated {} ({unknown} tests without history)", seconds(eta))
            }
            Some(eta) => eprintln!(", estimated {}", seconds(eta)),
            None => eprintln!(", no history yet so no estimate"),
        }
    }

    let log_dir = std::env::temp_dir().join(format!("smartest-{}", std::process::id()));
    std::fs::create_dir_all(&log_dir)?;
    // The library that records which files the tests use lives next to
    // the database.
    let tracer = match plan.as_ref().filter(|_| !args.no_trace) {
        Some(plan) => {
            let dir = db::default_path().parent().map(Path::to_path_buf).unwrap_or_default();
            Tracer::new(&dir, plan.root()).unwrap_or_else(|error| {
                if args.verbose {
                    eprintln!("Not recording the files that tests use: {error:#}");
                }
                None
            })
        }
        None => None,
    };
    let (sender, receiver) = mpsc::channel();
    let started = Instant::now();
    let mut used = Used::default();
    let mut running: Vec<Running> = Vec::new();
    // A failure is the test, what happened, and its output. `failures` are
    // final, `retry` will run again alone once everything else is done, and
    // `awaiting` are the last failures of tests that are queued or running again.
    let mut failures: Vec<(usize, String, String)> = Vec::new();
    let (mut retry, mut awaiting) = (Vec::new(), Vec::new());
    // Flaky tests, with the attempt that passed.
    let mut flaky: Vec<(usize, usize)> = Vec::new();
    // How often each test was started.
    let mut attempts = vec![0; tests.len()];
    // The last stage: failed tests run again, one at a time.
    let mut alone = false;
    let (mut done, mut peak_concurrency, mut total_cpu) = (0, 0, Duration::ZERO);
    let mut eta = predicted;
    let mut eta_at = Instant::now();
    // How far the run has stopped already (see `INTERRUPTS`), and the tests given up because of it.
    let (mut interrupts, mut not_run) = (0, 0);
    // Progress is measured in expected test time, so that a long test counts
    // for more than a short one. Without any history, every test counts the same.
    let mut weights: Vec<f64> = needs.iter().map(|need| need.wall).collect();
    if weights.iter().sum::<f64>() <= 0.0 {
        weights.fill(1.0);
    }
    let total_weight: f64 = weights.iter().sum();
    let mut done_weight = 0.0;
    let mut ui = Ui::new(args.verbose);

    catch_interrupts();
    std::thread::scope(|scope| -> Result<()> {
        loop {
            let level = INTERRUPTS.load(Ordering::Relaxed).min(3);
            if level > interrupts {
                if interrupts == 0 {
                    // Nothing new starts. Tests that were waiting for another attempt stay failed.
                    not_run = queue.iter().filter(|&&test| attempts[test] == 0).count();
                    let (queued, started) = awaiting
                        .drain(..)
                        .partition(|failure: &(usize, String, String)| queue.contains(&failure.0));
                    awaiting = started;
                    failures.extend(queued.into_iter().chain(retry.drain(..)));
                    queue.clear();
                }
                if !running.is_empty() {
                    let (now, next) = match level {
                        1 => ("Waiting for", "; interrupt again to stop them"),
                        2 => ("Stopping", "; interrupt again to kill them"),
                        _ => ("Killing", ""),
                    };
                    ui.line(&format!(
                        "\nInterrupted. {now} {} running tests{next}.",
                        running.len()
                    ));
                }
                for run in running.iter_mut().filter(|run| level >= 2 && run.stage != Stage::Killed)
                {
                    run.interrupted |= run.stage == Stage::Running;
                    if level >= 3 {
                        run.stage = Stage::Terminating;
                    }
                    if run.interrupted || level >= 3 {
                        run.stop();
                    }
                }
                interrupts = level;
            }

            while let Some(position) = sched::pick(&queue, &needs, &used, &budget) {
                let index = queue.remove(position);
                used.add(&needs[index]);
                peak_concurrency = peak_concurrency.max(used.count);
                let log = log_dir.join(format!("{index}.log"));
                let since = Instant::now();
                attempts[index] += 1;
                let test_binary = &binaries[tests[index].binary];
                let pid = start(test_binary, &tests[index], &log, &env, tracer.as_ref())?;
                let reap = Arc::new(Mutex::new(Reap::default()));
                running.push(Running {
                    test: index,
                    since,
                    concurrent: used.count,
                    pid,
                    reap: reap.clone(),
                    stage: Stage::Running,
                    deadline: since + timeouts[index],
                    timed_out: false,
                    interrupted: false,
                });
                let sender = sender.clone();
                scope.spawn(move || sender.send((index, wait(pid, &reap, since, log))));
            }
            if running.is_empty() {
                if retry.is_empty() {
                    return Ok(());
                }
                if !alone && retry.len() > ALONE_LIMIT {
                    ui.line(&format!(
                        "\n{} tests failed twice; not running that many again one at a time",
                        retry.len()
                    ));
                    failures.append(&mut retry);
                    return Ok(());
                }
                // What failed twice runs again, one test at a time, so that
                // nothing else on the machine is in its way.
                alone = true;
                budget.max_concurrent = 1;
                queue = retry.iter().map(|failure: &(usize, String, String)| failure.0).collect();
                awaiting = std::mem::take(&mut retry);
                ui.line(&format!("\nRunning {} failed tests again, one at a time", queue.len()));
                continue;
            }

            // A running test counts for the part of its expected time that has passed.
            let in_progress: f64 = running
                .iter()
                .filter(|run| attempts[run.test] == 1)
                .map(|run| run.since.elapsed().as_secs_f64().min(needs[run.test].wall))
                .sum();
            ui.status(&Progress {
                fraction: (done_weight + in_progress) / total_weight,
                done,
                total: tests.len(),
                running: running.len(),
                failed: failures.len(),
                retrying: retry.len() + awaiting.len(),
                eta: eta.map(|eta| (eta - eta_at.elapsed().as_secs_f64()).max(0.0)),
            });

            // Wait for a test to finish, for the next one to run out of time, or for Ctrl-C.
            let next_deadline = running
                .iter()
                .filter(|run| run.stage != Stage::Killed)
                .map(|run| run.deadline)
                .min();
            let patience = next_deadline
                .map_or(POLL, |deadline| deadline.saturating_duration_since(Instant::now()));
            let (index, outcome) = match receiver.recv_timeout(patience.min(POLL)) {
                Ok(message) => message,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let now = Instant::now();
                    for run in running
                        .iter_mut()
                        .filter(|run| run.stage != Stage::Killed && run.deadline <= now)
                    {
                        run.timed_out |= run.stage == Stage::Running;
                        run.stop();
                    }
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let mut outcome = outcome?;
            let position = running.iter().position(|run| run.test == index).unwrap();
            let Running { concurrent, timed_out, interrupted, .. } = running.swap_remove(position);
            outcome.passed &= !timed_out;
            used.remove(&needs[index]);
            let line = |status| TestLine {
                status,
                binary: &binaries[tests[index].binary].id,
                name: &tests[index].name,
                wall: outcome.wall,
                cpu: outcome.cpu,
                max_rss_kb: outcome.max_rss_kb,
            };
            if interrupted {
                ui.test(&line(Status::Abort));
                // The test was stopped, so its result and measurements mean nothing.
                match awaiting.iter().position(|failure| failure.0 == index) {
                    Some(position) => failures.push(awaiting.swap_remove(position)),
                    None => not_run += 1,
                }
                continue;
            }
            awaiting.retain(|failure| failure.0 != index);
            if attempts[index] == 1 {
                done += 1;
                done_weight += weights[index];
            }
            total_cpu += outcome.cpu;
            db.record(&Record {
                project: &project,
                binary: &binaries[tests[index].binary].id,
                test: &tests[index].name,
                profile,
                passed: outcome.passed,
                wall_us: outcome.wall.as_micros() as u64,
                cpu_us: outcome.cpu.as_micros() as u64,
                max_rss_kb: outcome.max_rss_kb,
                concurrent,
                attempt: attempts[index],
            })?;

            // Simulating is quadratic in the worst case, so don't do it for every test.
            if have_eta && (eta_at.elapsed() > Duration::from_millis(500) || queue.is_empty()) {
                let in_flight: Vec<(f64, Estimate)> = running
                    .iter()
                    .map(|run| {
                        (
                            (needs[run.test].wall - run.since.elapsed().as_secs_f64()).max(0.0),
                            needs[run.test],
                        )
                    })
                    .collect();
                eta = Some(sched::simulate(&queue, &needs, &in_flight, &budget));
                eta_at = Instant::now();
            }
            // A failure only counts once the test has no attempts left.
            let again = !outcome.passed
                && interrupts == 0
                && args.retries > 0
                && attempts[index] < 2 + args.retries;
            ui.test(&line(if outcome.passed && attempts[index] > 1 {
                Status::Flaky
            } else if outcome.passed {
                Status::Pass
            } else if again {
                Status::Retry
            } else if timed_out {
                Status::Timeout
            } else {
                Status::Fail
            }));
            if !outcome.passed {
                let what = if timed_out {
                    format!("TIMEOUT after {}", seconds(timeouts[index].as_secs_f64()))
                } else {
                    "FAIL".into()
                };
                let failure = (index, what, read_log(&outcome.log));
                if !again {
                    failures.push(failure);
                } else if attempts[index] == 1 {
                    // Again right away, but with at least a full core to itself:
                    // more room than it had when it failed.
                    needs[index].cpu = needs[index].cpu.max(1.0).min(budget.cpu);
                    queue.insert(0, index);
                    awaiting.push(failure);
                } else {
                    retry.push(failure);
                }
            } else if attempts[index] > 1 {
                flaky.push((index, attempts[index]));
            }
        }
    })?;
    ui.clear();

    for (index, what, output) in &failures {
        let header = format!("--- {what}: {} ---", label(&tests[*index]));
        eprintln!("\n{}\n{}", ui.paint(ui::RED, &header), output.trim_end());
    }
    if !flaky.is_empty() {
        eprintln!();
    }
    for (index, attempt) in &flaky {
        let how = if *attempt > 2 { ", alone" } else { "" };
        eprintln!(
            "{} {} (passed on attempt {attempt}{how})",
            ui.paint(ui::YELLOW, "FLAKY:"),
            label(&tests[*index])
        );
    }
    let elapsed = started.elapsed().as_secs_f64();
    let interrupted = interrupts > 0;
    let passed = format!("{} passed", done - failures.len());
    let failed = format!("{} failed", failures.len());
    eprintln!(
        "\n{}{}{}, {}{}{skipped_note} in {}{}; {} of CPU time, up to {} tests at once",
        if interrupted { "Interrupted: " } else { "" },
        if failures.is_empty() && !interrupted { ui.paint(ui::GREEN, &passed) } else { passed },
        if flaky.is_empty() { String::new() } else { format!(" ({} flaky)", flaky.len()) },
        if failures.is_empty() { failed } else { ui.paint(ui::RED, &failed) },
        if interrupted { format!(", {not_run} not run") } else { String::new() },
        seconds(elapsed),
        predicted
            .filter(|_| !interrupted)
            .map(|eta| format!(" (estimated {})", seconds(eta)))
            .unwrap_or_default(),
        seconds(total_cpu.as_secs_f64()),
        peak_concurrency,
    );
    if let Some(plan) = &plan {
        let failed: BTreeSet<&str> =
            failures.iter().map(|failure| binaries[tests[failure.0].binary].id.as_str()).collect();
        // A target that failed is tested until it passes again, also if
        // it passed on these very files before, and whatever kind of run
        // this is.
        if let Err(error) = plan.failed(&db, failed.iter().copied())
            && args.verbose
        {
            eprintln!("Not remembering what failed: {error:#}");
        }
        let mut passed =
            if complete && !interrupted { built(plan, &failed) } else { BTreeMap::new() };
        if tracer.is_some() {
            let mut traces: BTreeMap<String, Vec<PathBuf>> =
                passed.keys().map(|id| (id.clone(), Vec::new())).collect();
            for (index, test) in tests.iter().enumerate() {
                if let Some(files) = traces.get_mut(&binaries[test.binary].id) {
                    files.push(log_dir.join(format!("{index}.trace")));
                }
            }
            if let Err(error) = plan.add_reads(&mut passed, &traces)
                && args.verbose
            {
                eprintln!("Not remembering the files that tests used: {error:#}");
            }
        }
        let anything = !passed.is_empty() || !plan.skipped.is_empty();
        match plan.record(&db, &passed) {
            Ok(false) if anything => eprintln!(
                "{}",
                ui.paint(ui::DIM, "Files changed during the run: not remembering what passed")
            ),
            Err(error) if args.verbose => eprintln!("Not remembering what passed: {error:#}"),
            _ => {}
        }
    }
    let _ = std::fs::remove_dir_all(&log_dir);
    // Results of states that nobody came back to in months.
    if let Err(error) = db.clean_up_if_due()
        && args.verbose
    {
        eprintln!("Not cleaning up old results: {error:#}");
    }
    Ok(if interrupted {
        EXIT_INTERRUPTED
    } else if failures.is_empty() {
        0
    } else {
        EXIT_FAILED
    })
}

fn read_log(path: &Path) -> String {
    std::fs::read(path)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

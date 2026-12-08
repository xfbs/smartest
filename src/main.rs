mod db;
mod discover;
mod sched;

use anyhow::{Context, Result, bail};
use clap::Parser;
use db::{Db, Estimate, Record};
use discover::{CargoOpts, TestBinary, TestCase};
use sched::{Budget, Used};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Memory assumed for a test without history when no other test has history either.
const DEFAULT_MEM_KB: u64 = 100 * 1024;
/// Share of the currently available memory that tests may use by default.
const MEMORY_SHARE: f64 = 0.8;

/// Build and run tests, scheduled by their measured CPU and memory use
#[derive(Parser)]
#[command(name = "cargo-smartest", bin_name = "cargo smartest", version, args_conflicts_with_subcommands = true)]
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
}

struct Outcome {
    passed: bool,
    wall: Duration,
    cpu: Duration,
    max_rss_kb: u64,
    log: PathBuf,
}

fn main() -> ExitCode {
    // Invoked as `cargo smartest ...`, cargo passes "smartest" as the first argument.
    let mut args: Vec<_> = std::env::args_os().collect();
    if args.get(1).is_some_and(|arg| arg == "smartest") {
        args.remove(1);
    }
    let cli = Cli::parse_from(args);
    let args = match cli.command {
        Some(Command::Run(args)) => args,
        None => cli.run,
    };
    match run(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(100),
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::from(2)
        }
    }
}

fn mem_available_kb() -> Result<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo")?;
    meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:")?.trim().strip_suffix("kB")?.trim().parse().ok())
        .context("no MemAvailable in /proc/meminfo")
}

/// Run one test to completion and measure it. Output goes to `log`.
fn execute(binary: &TestBinary, test: &TestCase, log: PathBuf) -> Result<Outcome> {
    let out = File::create(&log)?;
    let mut cmd = discover::command(binary);
    cmd.args(["--exact", &test.name, "--nocapture"]).stdout(out.try_clone()?).stderr(out);
    if test.ignored {
        cmd.arg("--ignored");
    }
    let started = Instant::now();
    let child = cmd.spawn().with_context(|| format!("starting {}", binary.path.display()))?;

    // wait4 instead of Child::wait, because it also returns the resource usage.
    let mut status = 0;
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    loop {
        let result = unsafe { libc::wait4(child.id() as libc::pid_t, &mut status, 0, &mut usage) };
        if result >= 0 {
            break;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error).context("wait4");
        }
    }
    let micros = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
    Ok(Outcome {
        passed: libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
        wall: started.elapsed(),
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

fn run(args: &RunArgs) -> Result<bool> {
    let opts = CargoOpts {
        manifest_path: args.manifest_path.as_ref(),
        packages: &args.packages,
        release: args.release,
    };
    let profile = if args.release { "release" } else { "dev" };
    let binaries = discover::build(&opts)?;
    let mut tests = discover::list(&binaries);
    let label = |test: &TestCase| format!("{} {}", binaries[test.binary].id, test.name);
    if !args.filters.is_empty() {
        tests.retain(|test| args.filters.iter().any(|filter| label(test).contains(filter.as_str())));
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
        bail!("no tests to run{skipped_note}");
    }

    let db = Db::open()?;
    let history = if args.naive { Default::default() } else { db.estimates(profile)? };
    let known: Vec<Option<Estimate>> = tests
        .iter()
        .map(|test| history.get(&(binaries[test.binary].id.clone(), test.name.clone())).copied())
        .collect();
    let unknown = known.iter().filter(|estimate| estimate.is_none()).count();

    let cores = std::thread::available_parallelism()?.get() as f64;
    let budget = Budget {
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
        cpu: 1.0,
        mem_kb: match typical(|e| e.mem_kb as f64) {
            Some(kb) => kb as u64,
            None if args.naive => 0,
            None => DEFAULT_MEM_KB,
        },
    };
    let needs: Vec<Estimate> = known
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

    // Tests without history first, then longest first.
    let mut queue: Vec<usize> = (0..tests.len()).collect();
    if !args.naive {
        queue.sort_by(|&a, &b| {
            (known[a].is_some(), -needs[a].wall).partial_cmp(&(known[b].is_some(), -needs[b].wall)).unwrap()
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
            Some(eta) if unknown > 0 => eprintln!(", estimated {} ({unknown} tests without history)", seconds(eta)),
            Some(eta) => eprintln!(", estimated {}", seconds(eta)),
            None => eprintln!(", no history yet so no estimate"),
        }
    }

    let log_dir = std::env::temp_dir().join(format!("smartest-{}", std::process::id()));
    std::fs::create_dir_all(&log_dir)?;
    let (sender, receiver) = mpsc::channel();
    let started = Instant::now();
    let mut used = Used::default();
    let mut running: Vec<(usize, Instant, usize)> = Vec::new();
    let mut failures: Vec<(usize, String)> = Vec::new();
    let (mut done, mut peak_concurrency, mut total_cpu) = (0, 0, Duration::ZERO);
    let mut eta = predicted;
    let mut eta_at = Instant::now();

    std::thread::scope(|scope| -> Result<()> {
        loop {
            while let Some(position) = sched::pick(&queue, &needs, &used, &budget) {
                let index = queue.remove(position);
                used.add(&needs[index]);
                running.push((index, Instant::now(), used.count));
                peak_concurrency = peak_concurrency.max(used.count);
                let (sender, binary, test) = (sender.clone(), &binaries[tests[index].binary], &tests[index]);
                let log = log_dir.join(format!("{index}.log"));
                scope.spawn(move || sender.send((index, execute(binary, test, log))));
            }
            if running.is_empty() {
                return Ok(());
            }

            let (index, outcome) = receiver.recv()?;
            let outcome = outcome?;
            let position = running.iter().position(|run| run.0 == index).unwrap();
            let (_, _, concurrent) = running.swap_remove(position);
            used.remove(&needs[index]);
            done += 1;
            total_cpu += outcome.cpu;
            db.record(&Record {
                binary: &binaries[tests[index].binary].id,
                test: &tests[index].name,
                profile,
                passed: outcome.passed,
                wall_us: outcome.wall.as_micros() as u64,
                cpu_us: outcome.cpu.as_micros() as u64,
                max_rss_kb: outcome.max_rss_kb,
                concurrent,
            })?;

            // Simulating is quadratic in the worst case, so don't do it for every test.
            if have_eta && (eta_at.elapsed() > Duration::from_millis(500) || queue.is_empty()) {
                let in_flight: Vec<(f64, Estimate)> = running
                    .iter()
                    .map(|&(test, since, _)| ((needs[test].wall - since.elapsed().as_secs_f64()).max(0.0), needs[test]))
                    .collect();
                eta = Some(sched::simulate(&queue, &needs, &in_flight, &budget));
                eta_at = Instant::now();
            }
            let remaining = eta.map(|eta| (eta - eta_at.elapsed().as_secs_f64()).max(0.0));
            eprintln!(
                "{} [{:>7.3}s] {:>4.1} cpu {:>6} MiB  {:>width$}/{}{}  {}",
                if outcome.passed { "PASS" } else { "FAIL" },
                outcome.wall.as_secs_f64(),
                outcome.cpu.as_secs_f64() / outcome.wall.as_secs_f64().max(1e-6),
                outcome.max_rss_kb / 1024,
                done,
                tests.len(),
                remaining.map(|left| format!("  eta {:>6}", seconds(left))).unwrap_or_default(),
                label(&tests[index]),
                width = tests.len().to_string().len(),
            );
            if !outcome.passed {
                failures.push((index, read_log(&outcome.log)));
            }
        }
    })?;
    let _ = std::fs::remove_dir_all(&log_dir);

    for (index, output) in &failures {
        eprintln!("\n--- FAIL: {} ---\n{}", label(&tests[*index]), output.trim_end());
    }
    let elapsed = started.elapsed().as_secs_f64();
    eprintln!(
        "\n{} passed, {} failed{skipped_note} in {}{}; {} of CPU time, up to {} tests at once",
        tests.len() - failures.len(),
        failures.len(),
        seconds(elapsed),
        predicted.map(|eta| format!(" (estimated {})", seconds(eta))).unwrap_or_default(),
        seconds(total_cpu.as_secs_f64()),
        peak_concurrency,
    );
    Ok(failures.is_empty())
}

fn read_log(path: &Path) -> String {
    std::fs::read(path).map(|bytes| String::from_utf8_lossy(&bytes).into_owned()).unwrap_or_default()
}

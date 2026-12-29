# cargo-smartest

A pun on "smart test" in the style of nextest: a test runner that measures what each test costs (CPU, memory, time) and uses that to schedule better, predict how long a run takes, and skip what doesn't need to run.

## Where it can win

nextest runs one test per core unless told otherwise. That is wrong in three cases, and those are the cases smartest targets:

- **Tests that mostly wait** (network, database, timers). A test using 40% of a core lets 10 run on 4 cores instead of 4.
- **Tests that use several threads.** nextest oversubscribes unless someone hand-writes `threads-required`.
- **Tests that use a lot of memory.** nextest runs into the OOM killer unless someone hand-writes test groups.

For a suite of CPU-bound, single-threaded unit tests there is little to gain from scheduling. There the value is the ETA, the history and the change detection.

## Foundation

- A standalone runner. It asks cargo to build the test binaries, lists the tests in each, and runs every test in its own process, as nextest does. It does not run on top of nextest.
- Decided against: wrapping nextest and feeding it generated `threads-required` weights. It would have been less code, but it leaves ordering, the progress display and timeouts to nextest, and measuring or gating tests would have needed a target-runner shim.
- Owning the process spawn means measuring, admission, wrapping and the progress display all live in one place.
- Linux first. `wait4` works on macOS too; cgroups and PSI don't.
- Cost of going standalone: nextest features have to be rebuilt as they are needed (filtersets, retries, JUnit output, timeouts, archives, signal handling). Reuse the `nextest-filtering` crate for the filter language if it fits.

## Per-test profiling

- **CPU weight** = CPU time ÷ wall time, measured with `wait4` and `rusage`. 0.2 for a test that keeps 20% of a thread busy, 3.0 for one that keeps three threads busy.
- **Peak RAM**: `ru_maxrss` as a start; per-test cgroup v2 `memory.peak` later, to count subprocesses too.
- **Off-CPU time** (wall − CPU) to spot tests that are I/O- or wait-bound.
- **Duration**, for ordering and the ETA.
- Optional raw I/O counters (cgroup `io.stat`, `/proc/<pid>/io`). They predict contention poorly.
- Unknown tests default to one full core and a modest memory guess (for example the median of their binary).
- Use different statistics per resource: a high percentile plus margin for memory, because overshooting means OOM; a median for CPU and duration, because overshooting only means slower.
- Ignore failed runs when estimating. They often exit early and look cheap.

## History database

- Record every test run in SQLite, in `$XDG_STATE_HOME/smartest/history.db` (`~/.local/state/smartest/`). Not in `target/`, so that `cargo clean` keeps it and git worktrees share it.
- A profiling run is then just a run recorded with an "ran in isolation" flag, so there is no separate profile file. This replaces the earlier `.smartest/profile.json` idea.
- One row per test execution: package, binary, test name, build profile (debug and release differ a lot), wrapper (none, valgrind), outcome, wall time, user and system CPU time, peak RSS, how loaded the machine was, git commit, timestamp.
- WAL mode, so that parallel runs can write.
- Things the history gives us beyond scheduling:
  - `cargo smartest stats`: slowest tests, biggest memory users, total CPU time per crate.
  - Flaky test detection (same commit, different outcomes).
  - Regression warnings: "this test now takes 3× as long" or "uses twice the memory".
  - Timeouts derived from history (kill at some multiple of the usual duration) instead of one global value.
  - Run recently failed tests first, for faster feedback.
  - Duration-balanced sharding for CI, which is better than nextest's count- or hash-based partitions. Needs the timings exported to a file CI can cache or commit.

## Scheduling

- Pack tests onto cores by CPU weight.
- RAM is a hard admission limit: the sum of running peaks stays under about 80% of the memory that is free when the run starts. CPU is a soft limit that can be oversubscribed.
- A test that needs more memory than the budget runs alone, with a warning.
- Longest-first ordering, to cut the tail where one slow test runs while the other cores sit idle. Let short tests backfill gaps.
- A "heavy I/O" class with a cap on how many run at once, as an alternative to byte budgets.
- PSI feedback (`/proc/pressure/{cpu,memory,io}`): raise concurrency while pressure is low, back off when it spikes. This also reacts to load we don't control, such as a `cargo build` or a browser.
- "Polite" mode: leave N cores and X GB free for interactive use. Cheap, since budgets are explicit.

## ETA

- With a duration per test and a known scheduling policy, simulate the run before starting it and print the predicted wall time.
- Say how many tests have no history, since they make the estimate soft.
- The ETA covers the test phase only, not the build.
- The remaining time is re-simulated as tests finish and shown on each result line.

## Coordinating parallel runs

- A broker process listens on a Unix socket in `$XDG_RUNTIME_DIR/smartest.sock`. (`$XDG_RUNTIME_DIR` is meant for sockets; `~/.local/state` is meant for data that survives reboots.)
- It holds the machine-wide CPU and memory budget. Protocol: `acquire {cpu, mem}` → grant, `release`.
- A dropped connection releases what it held, so a crashed run can't leak reservations. This is the main reason to prefer a socket over a lock file or a shared table.
- The first `cargo smartest run` starts the broker; it exits after being idle for a while (the sccache model). That avoids handing leadership over when the first run finishes before the second.
- The runner asks the broker before starting each test, instead of checking only its own budget.
- Round-robin between runs, so that one big run doesn't starve a small one.
- Later idea: `cargo smartest exec --cpu 4 --mem 8G -- <command>` to put any command under the same budget.

## Wrappers: valgrind and friends

- Generalise to `--wrap valgrind` (with `--error-exitcode` so that findings fail the test).
- Tests behave very differently under valgrind (10–50× slower, more memory, effectively one thread), so history is keyed by wrapper and wrapped runs never pollute the normal estimates.
- Cheap, since the runner already builds the command line for every test.

## Sandboxing (idea, not planned yet)

- Run each group of tests in one shared sandbox: smartest sets it up once and starts the group's tests inside it, so there is no per-test cost.
- Filesystem read-only except a temp directory, the package directory and the target directory (user and mount namespace, or Landlock).
- No network except loopback (network namespace), so local test servers still work.
- A group can start a shared fixture, such as a database, once inside its sandbox. This is the same step as "run setup once".
- Tests that can only read what they were given make change detection sound: nothing readable changed means the test can be skipped.
- Per-test isolation (own ports, own `/tmp`, leaked children killed) is an option per package or test, by adding a network and PID namespace inside the group's sandbox.
- Opt-in, Linux only, and it must degrade where unprivileged user namespaces are disabled. Start with a report-only mode that lists tests touching the network or writing outside the allowed paths.
- cgroups are separate: a hard memory limit per test, and CPU and memory measured for the whole process tree.

## Change detection

Three levels, from coarse to precise:

1. **By package**, from git. Changed files → owning crates → their transitive reverse dependencies → only those crates are built and tested.
   - `--changed-since main`: compare with the merge base, for feature branches and MRs.
   - `--dirty`, `--staged`: unstaged, staged and untracked files, for local work.
   - Build on guppy's determinator (or ideas from cargo-delta).
   - Changes to `Cargo.lock`, `rust-toolchain`, `.cargo/config.toml`, `build.rs` and fixtures affect everything.
   - Watch for cargo feature unification.
   - Still run the full suite on merges to main.
2. **By test binary**, from the history. Record the hash of each test binary with its results; if the binary is unchanged since its tests last passed, skip them. Precise about code (it sees `include_str!` and build scripts), but it needs a full build, and it is blind to files and services a test reads at run time. Opt-in.
3. **By test**, from per-test coverage. Expensive; not planned.

## Doctests

- They can't be run one per process, so call `cargo test --doc` as a separate step.
- Don't profile them, since edition 2024 merges them into one binary.
- Do apply change detection to them (`-p <affected crates>`).

## Prototype (done)

`cargo smartest [FILTER]...` in this repository (`run` is the default subcommand):

- Builds with `cargo test --no-run`, lists with `--list`, runs each test as `<binary> --exact <name>`.
- Measures wall time, CPU time and peak RSS with `wait4`, and records every execution in SQLite.
- Estimates per test from the last 5 passing runs: median duration, median CPU weight (at least 0.1, so at most 10 tests per core), highest peak RSS plus 20%.
- Starts a test when its CPU weight and memory fit the budget (`--jobs` cores, `--mem-mb`, by default all cores and 80% of available memory). Longest first, with backfilling. A test larger than the budget runs alone.
- Predicts the run time by simulating the same policy, and updates the remaining time as tests finish.
- `--naive` gives every test one core and no memory limit, as a baseline. `--serial` runs one test at a time.
- `fixtures/demo` is a workspace of synthetic tests: 48 that wait for 1 s, 16 that burn one core, 4 that burn four cores, 6 that hold 1 GiB.

Results on the fixture, 16-core machine:

| | 16 cores | 4 cores (`-j4`) |
|---|---|---|
| `cargo nextest run` | 5.1 s | not measured |
| `--naive` | 5.1 s | 19.6 s |
| smartest | 3.0 s (estimated 3.0 s) | 10.0 s (estimated 10.1 s) |

With `--mem-mb 2500`, the 1 GiB tests ran two at a time.

The fixture is built to favour smartest, so this shows the mechanism works, not how much real projects gain.

## First real project: git-lfs (1825 tests, 8 cores / 16 threads)

| | Wall time | CPU time | Most tests at once |
|---|---|---|---|
| First run, no history (same as `--naive`) | 1m44s | 15m36s | 16 |
| Second run, scheduled | 1m30s (estimated 59.6s) | 16m31s | 45 |

All tests passed without extra environment variables. The gain is small and the estimate was 50% too low, for a reason that has little to do with scheduling:

- About 875 of the tests call `cargo build -p lfstest --bins` to build helper programs "once per test process". With one process per test, that is once per test.
- Cargo holds a lock on the target directory while it runs, so these calls happen one at a time. A build with nothing to do takes 0.1 s; eight at once take 0.67 s.
- 875 × about 0.1 s is roughly the whole run. Both runs finished about 10 to 14 of these tests per second, no matter how many were in flight.
- With more tests in flight, each waits longer for the lock: summed wall time rose 40% (1657 s to 2314 s) while CPU time rose 6%.
- That helper build uses different feature flags from `cargo test --workspace`, so the two rebuild `ring`, `rustls` and others on every run. This is the 5 to 8 s that the first tests wait.

What this teaches:

- **A shared lock is invisible to per-test measurement.** The model treats time off the CPU as waiting that doesn't depend on other tests. Here it depends on them entirely.
- **It can be detected.** The history records how many tests were running. A test whose wall time grows with concurrency while its CPU time stays flat is waiting on something shared. Report such tests, and stop treating their waiting as free capacity.
- **One process per test turns once-per-process setup into once-per-test setup.** nextest has the same effect on this suite. A setup step that runs once before the tests (as nextest's setup scripts do) is the fix on the runner's side.
- **16 "cores" here are 8 cores with two threads each.** A CPU budget in threads overstates capacity for CPU-bound tests.
- Even without the lock, this suite is mostly CPU-bound: 936 s of CPU time on 16 threads can't finish in under about 58 s.

### Second round (2068 tests, lock still in place)

| | Wall time | CPU time | Most tests at once |
|---|---|---|---|
| First run, 463 tests without history | 1m57s (estimated 2m13s) | 22m23s | 45 |
| Second run | 2m01s (estimated 1m21s) | 23m16s | 52 |

The `ring`/`rustls` rebuild is gone (the helper build no longer inherits `CARGO_MANIFEST_DIR` and similar variables from the test process). The helper build itself still runs in every CLI test.

- There are now 1266 CLI tests. At 0.1 s of lock each, that is 127 s; the runs took 117 s and 121 s. The lock alone sets the run time.
- CLI tests finish at about 10 per second at every concurrency: 16 in flight at 1.7 s each, 28 in flight at 2.6 s each. CPU time per test stays at about 1.0 s.
- **The CPU weight feeds on itself.** A test that waits longer has a lower CPU/wall ratio (0.56 at 16 in flight, 0.40 at 28), so the next run admits more tests, which wait longer still. Concurrency went 16, then 17 to 24, then 25 to 32 across the runs, with no gain. The estimate assumes the extra concurrency is extra throughput, so it gets worse each run.
- Fixed: the weight is now the highest CPU/wall ratio of the last five passing runs, not the median.

### Third round (helper built once per run)

smartest now sets `NEXTEST_RUN_ID` (and `SMARTEST_RUN_ID`) to a UUID per invocation. git-lfs uses it to build its helper once per run.

- smartest: 1m32s (estimated 1m48s), 24m20s of CPU time, up to 50 tests at once.
- nextest: 1m37s.
- The suite is now CPU-bound: 1460 s of CPU time on 16 threads is 91 s. Scheduling can't win here; the difference is within noise.

## Second real project: tmux-rs (3393 tests)

`cargo test` and `cargo nextest` take about 4 minutes; smartest takes about 1 minute.

- This is the case smartest is built for. The 1663 integration tests average 3.2 s of wall time and 0.24 s of CPU time, so they mostly wait. One run is about 5300 s of test wall time but only about 300 s of CPU time.
- At 16 tests at once, 5300 s takes about 330 s. smartest gives these tests the minimum weight of 0.1 and ran up to 130 at once.
- The CPU time alone would allow about 20 s. What is left is the limit of 10 tests per core and the longest tests (some take 20 s).
- Three tests failed once each in three runs. They are timing-sensitive. The failures were at 16, 49 and 125 tests in flight, so with this little data they don't follow concurrency.
- Timing-sensitive tests are a fault of the tests, but smartest will meet them more often than other runners, because it loads the machine more. It needs an answer:
  - Retry a failed test alone at the end of the run. If it passes, report it as flaky, not failed.
  - Remember this in the history, and give such a test more room in later runs (a higher weight, or a start only when the load is low).

## Third real project: openvet (1133 tests)

smartest 6.3 s (estimated 5.4 s), nextest 7.6 s; 61 s of CPU time.

- The run can't be shorter than its longest test, `openvet-bench::budgets populate_then_cold_then_warm_lookups_within_budgets`, which takes 6.3 s. smartest starts it first, so the run ends when it does.
- Found a gap: `assert_cmd` reads `CARGO_BIN_EXE_<name>` when the test runs. smartest now sets it for integration tests and benches, like nextest.

## Fourth real project: btrfsutils (1200 tests)

smartest 2.8 s (estimated 2.9 s), nextest 4.0 s; 38 s of CPU time, up to 28 tests at once.

- CPU time on 16 threads allows 2.4 s, so smartest is close to the limit. The gain comes from running more than 16 tests at once where they don't use a full core.
- nextest reports 269 skipped (ignored) tests. smartest leaves them out without saying so; it should report the count.

## Fifth real project: cells (1213 tests)

smartest 1.5 s (estimated 1.5 s), nextest 1.9 s; 22.4 s of CPU time, up to 18 tests at once.

- CPU-bound: CPU time on 16 threads allows 1.4 s, and smartest is at that limit.
- At about 1 ms per test, the runner's own cost per test is a large part of the difference.

## Next steps

1. **Try it on more real workspaces.** Done for git-lfs (no gain, CPU-bound) and tmux-rs (4 times faster, tests that wait).
2. **Detect shared bottlenecks** from the history (wall time that grows with concurrency), and add a way to run setup once before the tests.
3. **Make it a usable runner**: `cargo smartest stats`. Done:
   - Output: one coloured line per test (status, duration, name; `--verbose` adds CPU and memory). On a terminal, a status line below: spinner, a bar scaled by expected test time, count, ETA, running tests, tests being retried, failed tests. A failed attempt that will be retried is printed as `RETRY`; `FAIL` is only for a test with no attempts left. Tests stopped by an interrupt are printed as `ABORT`. No colour or status line when the output is not a terminal, or with `NO_COLOR`.
   - Timeouts: 10 times the longest of the last five passing runs, at least 60 s; 300 s without history; `--timeout` overrides. SIGTERM to the test's process group, SIGKILL after 5 s.
   - Ctrl-C: the first starts no more tests and waits for the running ones, the second stops them (SIGTERM), the third kills them. SIGTERM and SIGHUP skip the waiting. The summary is always printed. Exit code 130.
   - Retries: a failed test runs again right away with a weight of at least one core. If it fails again, it runs alone after all others (`--retries`, default 1; 0 turns both off). A test that passes in the end is flaky and does not fail the run. With more than 10 tests failing twice, they are taken as broken and the alone stage is skipped. The history records the attempt number: passing on attempt 2 is random flakiness, passing only on attempt 3 is sensitivity to load.
   - The environment cargo sets for tests: `CARGO_PKG_*`, `CARGO_MANIFEST_*`, `CARGO_BIN_EXE_<name>`, the library search path.
   - Ignored tests: counted in the summary, `--ignored`, `--include-ignored`.
4. **Change detection**: packages that did not change since their tests last passed are skipped by default, see `docs/changed.md`. `--force-all` tests everything, `explain` says why, `cache` forgets. Tracked in Linear, ENG-1664 to ENG-1673. Done: tested trees in the database, tree hash of the working tree, baseline from the git history, changed files to packages and their dependents. Open:
   - `Cargo.lock` changes scoped to the packages whose dependencies changed.
   - Config file with the environment variables to hash.
   - Compile inputs from cargo's dep-info files.
   - Files opened by tests, recorded with an `LD_PRELOAD` shim. With this and dep-info, files outside all packages no longer have to mean "everything".
   - Baselines on states that were tested but never committed.
   - git filters for dirty files, `--target`, cleaning up old rows, a warning for path dependencies outside the repository.
5. **Broker**: socket and machine-wide budget, for coordination between runs and a memory limit that follows what is free now rather than what was free at launch.
6. **Better measurements and feedback**: cgroups for child processes, PSI to back off under pressure, `--wrap valgrind`.

Known gaps in the prototype:

- No reservation for big tests: small tests can keep backfilling ahead of a big one that is waiting for room.
- Measurements taken on a loaded machine are used as they are.
- The memory budget is read once at start.

## Risks and caveats

- Averages hide CPU spikes.
- Higher parallelism exposes tests that aren't isolated (shared ports, temp dirs), and users will blame smartest for the flakes at first.
- Measuring under load stretches wall time, so CPU weights come out too low. Profile in isolation, and treat measurements from busy runs with care (this is why the history records machine load).
- `ru_maxrss` misses child processes and is only a peak; a test that is granted memory doesn't use it yet, so "free memory right now" overstates what is available. Reservations in the broker fix that.
- Estimates are per machine. A history from a laptop says little about a CI runner.
- CI machines are often ephemeral, so the history has to be cached or exported there.

## Validation

- Benchmark plain nextest and `--naive` against smartest on a workspace that's mostly unit tests and on one that's heavy on integration tests.
- Run under a memory cap (`systemd-run -p MemoryMax=…`) to check that the memory limit prevents OOM kills where plain nextest gets them.
- Compare predicted with actual run time.

## Open questions

- Is a global, per-user history database right, or should it live per project?
- How should a test be identified across worktrees and renamed checkouts: package + binary + test name, without the workspace path?
- Which cargo-delta features matter beyond changed-crate detection?
- How much nextest compatibility is wanted: its filter language, its config file, its output format?

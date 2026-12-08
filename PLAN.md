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

## Next steps

1. **Try it on real workspaces**, one mostly unit tests and one heavy on integration tests. This decides whether the rest is worth building.
2. **Make it a usable runner**: timeouts, Ctrl-C handling, a progress bar, retries, the environment cargo sets for tests (`CARGO_*`, library paths), `cargo smartest stats`.
3. **Change detection**: `--changed-since`, `--dirty`, `--staged`. Independent of scheduling, so it can come first if it turns out to be the more useful feature.
4. **Broker**: socket and machine-wide budget, for coordination between runs and a memory limit that follows what is free now rather than what was free at launch.
5. **Better measurements and feedback**: cgroups for child processes, PSI to back off under pressure, `--wrap valgrind`.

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

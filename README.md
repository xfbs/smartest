# smartest

Run cargo tests, smartly. Smartest tries to make your tests go *brrr*.

> This is a prototype. It runs on Linux only for now.

## Features

- Smart scheduler that measures how much CPU time and RAM your tests need, and
  schedules them efficiently to maximize throughput.
- Skip tests that don't need to be rerun. Smartest figures out what code
  changed relative to a previous test run, and only reruns those tests that
  actually need to be rerun.
- Tells you how long a run will take, before it starts and while it runs.
- Keeps track of test runs: how long each test took, and how much CPU time and
  memory it used.
- Retries failed tests, and reports those that pass on a second attempt as
  flaky.
- Simple interface.

## Install

    cargo install cargo-smartest

Smartest needs Linux. Recording which files your tests use needs glibc on
x86_64 or aarch64. Elsewhere it still runs, but reruns tests more often.

## Usage

Run the tests of a workspace:

    cargo smartest

The first run tests everything and takes measurements. Later runs use them
for scheduling, and skip what did not change:

    $ cargo smartest
    Nothing to test: 3 targets unchanged since the last run

Edit a file, and only the test targets that are built from it or read it are
tested again.

| Command | What it does |
|---|---|
| `cargo smartest` | Test what changed since it last passed |
| `cargo smartest parser` | Run the tests with `parser` in their name |
| `cargo smartest -p core` | Test one package |
| `cargo smartest --force-all` | Test everything |
| `cargo smartest --all-features` | Test with other features, as for `cargo test` |
| `cargo smartest explain core` | Say why a target is tested or skipped |
| `cargo smartest cache clear-tests` | Forget what passed |
| `cargo smartest cache clear-timing` | Forget the measurements |

`cargo smartest --help` lists all options, such as `--jobs`, `--mem-mb`,
`--timeout` and `--retries`.

A run exits with 0 if all tests passed, and with 100 if a test failed.

## How does it work?

Smartest asks cargo to build the test binaries, lists the tests in each, and
runs every test in a process of its own. The [spec](spec/README.md) has the
details.

### Scheduling

Smartest measures the run time, CPU time and peak memory of every test, and
keeps them in a database in `~/.local/state/smartest`. For the next run it
knows what each test costs:

- A test that mostly waits takes a fraction of a core, so many run at once.
- A test that uses several threads takes several cores.
- Tests run together only as long as their memory fits.
- Long tests start first.

It predicts the run time by simulating the schedule.

### Skipping

When all tests of a target pass, smartest stores the state of the repository
as a git tree hash, together with the inputs of the target:

- The source files it was built from, as rustc reports them. This covers
  `include_str!`, build scripts and the libraries of the workspace that it
  depends on.
- The files its tests opened, listed or looked for while they ran. These are
  recorded by a small library that is loaded into each test. A file that is
  not part of the git tree, as git ignores it or it is in a submodule, is
  stored with a hash of its content.
- The environment variables it was compiled with.
- The versions and features of the external crates it uses.

On the next run, smartest looks for the nearest state in the git history that
the target passed on, and compares. A target is tested if one of its inputs
changed, if it failed last time, or if it has not passed before. A change to
a README or a CI file reruns nothing.

### Environment

Tests get a fixed set of environment variables and not all of yours, so that
a result does not depend on a variable smartest does not know of. To pass
more, add a `smartest.toml` to the workspace:

    [env]
    pass = ["SSH_AUTH_SOCK"]
    hash = ["DATABASE_URL"]

Variables in `pass` reach the tests. Those in `hash` reach them as well, and a
change to their value reruns everything.

### Limits

- Doctests are not run.
- What a test gets from the network or from a service is not seen.
- Files outside the repository are not seen.
- Programs that are linked statically, such as Go programs, are not recorded
  when a test starts them.

If in doubt, `--force-all` tests everything.

## Related

### [cargo-delta](https://github.com/tekian/cargo-delta)

cargo-delta works out which packages of a workspace a set of git changes
affects. You give it a base branch, and it prints the packages to build and
test, for use in CI pipelines.

Smartest borrows the model: map changed files to what is built from them, add
everything that depends on that, and treat files such as the workspace
manifest as a change to everything.

What differs:

- cargo-delta compares with a branch you name. Smartest remembers which state
  each test target last passed on and finds that state in the git history
  itself. It works on a dirty working tree, and targets can have different
  baselines.
- cargo-delta selects packages for other commands. Smartest also runs the
  tests.
- cargo-delta works by package and finds the files a package depends on by
  parsing its source. Smartest works by test target (unit tests, each
  integration test) and takes the files from what rustc reports after a build.
- Both scope a `Cargo.lock` change to the packages it concerns. cargo-delta
  compares two resolutions. Smartest stores a hash of the resolution with
  each result.

### [cargo-nextest](https://github.com/nextest-rs/nextest)

nextest is a test runner for Rust that runs every test in a process of its
own. It is mature and has many features smartest lacks: configuration
profiles, test groups, archives, partitioning for CI and JUnit output.

Smartest borrows the execution model: one process per test, tests listed
from the test binaries, retries for flaky tests, and the environment tests
can expect, including `NEXTEST_RUN_ID`. A test suite that works under
nextest should work under smartest.

What differs:

- nextest gives every test one slot and runs as many tests as there are
  cores, unless you configure it otherwise. Smartest measures the CPU time
  and memory of each test and schedules by that. Tests that mostly wait run
  many at once, and tests that need a lot of memory don't run together.
- nextest runs the tests you select. Smartest skips those that did not
  change since they passed.

### [cargo-dissect](https://github.com/literal-software/dissect) 

Similar to smartest, cargo-dissect tries to run only tests that a change
affects. However, while smartest tracks changes on a crate or compilation
unit granularity (running every test of a crate which changed), dissect
tracks things on an individual test granularity. This means dissect has a
more complex implementation, relying on instrumented builds to see which
functions a test actually touches.

## License

MIT or Apache-2.0, at your option.

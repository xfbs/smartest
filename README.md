# smartest

Run cargo tests, smartly. Smartest tries to make your tests go *brrr*.

## Features

- Smart scheduler that measures how much CPU time and RAM your tests need, and
  schedules them efficiently to maximize throughput.
- Skip tests that don't need to be rerun. Smartest figures out what code
  changed relative to a previous test run, and only reruns those tests that
  actually need to be rerun.
- Keeps track of test runs. Allows you to query them to figure out which tests
  are flakey, how memory usage and CPU time evolves over time.
- Simple interface.

## How does it work?

todo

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

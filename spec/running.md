# Running tests

## Commands

    cargo smartest [run] [FILTER]...   build and run tests
    cargo smartest explain <NAME>      say why a target is tested or skipped
    cargo smartest cache clear-timing  forget measurements of this project
    cargo smartest cache clear-tests   forget results of this project

`cache` acts on the project of the current directory, or with `--all` on every
project.

## Build and listing

1. smartest decides which targets to test, see [selection.md](selection.md).
2. It runs `cargo test --no-run` for the packages of those targets, or for the
   whole workspace if all are tested. cargo builds by package, so targets that
   are not tested may be built too. More packages are built where it takes
   that to get the features of the whole workspace, see below.
3. It lists the tests of each test binary with `--list --format terse`, and
   again with `--ignored` to learn which are ignored.
4. A target with `harness = false` in its manifest whose binary lists no
   tests this way is one test as a whole, named after the target. Asking such
   a binary for its list may already run it.
5. Any other binary that cannot be listed is skipped with a warning. Its tests
   do not run, and it is never remembered as passed.

Doctests are not run.

## Features

Every package is built with the features it has in a build of the whole
workspace, also when only some packages are tested. The tests of a target
are then the same in every run.

Cargo picks the features of a package for the set of packages it is asked to
build. If `app` turns on `core/extra`, a build of the workspace has `core`
with `extra`, and a build of `core` alone has it without. So before a build
of some packages:

1. smartest asks `cargo tree` for the features of every package in a build of
   the whole workspace, and in a build of the packages to test.
2. If a package has other features in the smaller build, the members of the
   workspace that build this package are added to the build. Their tests do
   not run.
3. This is repeated until the features agree. If nothing helps, the whole
   workspace is built.

After the build, the features that cargo reports for what it built are
compared with those of the whole workspace once more. If they differ, the run
goes on, but it skips nothing and remembers nothing.

`-p` is no exception: it picks the tests to run, not the features to build
with. That differs from `cargo test -p`.

`--features` (`-F`), `--all-features` and `--no-default-features` are handed
to cargo as they are, and mean what they mean for `cargo test --workspace`.
They too apply to the whole workspace, whatever is tested. A feature that no
package has ends the run with cargo's message.

A run with such options is another context, see
[selection.md](selection.md): its results stand apart from those of a run
without, or with others. `explain` takes the same options.

## Which tests run

- A filter keeps the tests whose name contains it. With several filters, one
  has to match. The name is `<target> <path>`.
- `-p` narrows the run to the tests of some packages of the workspace.
- Tests marked `#[ignore]` do not run. `--ignored` runs only those,
  `--include-ignored` runs them as well.
- `--release` builds and tests the release profile.

## One process per test

Each test runs in a process of its own: the test binary with `--exact <path>
--nocapture`, and `--ignored` for an ignored test. A binary that is one test
as a whole runs without arguments.

- The working directory is the directory of the package.
- The process is the leader of a new process group.
- Standard input is empty. Standard output and error go to a file, which is
  printed if the test fails.
- The environment is described in [environment.md](environment.md).
- A test passes if the process exits with 0 before its timeout.

For each attempt smartest measures wall time, CPU time (user and system) and
peak memory of the process and the children it waited for.

## Timeouts

- With `--timeout`, that many seconds for every test.
- Otherwise 10 times the longest of the test's last five passing runs, and at
  least 60 s.
- 300 s for a test without history.

When the time is up, the process group gets SIGTERM, and SIGKILL 5 s later. The
test counts as failed.

## Retries

With `--retries N`, default 1:

1. A test that fails runs again right away, with a weight of at least one core.
2. If it fails again, it runs after all other tests, alone, up to N times.
3. A test that passes on a later attempt is reported as flaky and does not fail
   the run.
4. With more than 10 tests failing twice, they are taken as broken: step 2 is
   skipped.

`--retries 0` turns both steps off. Retries stop when the run is interrupted.

## Interrupts

- First Ctrl-C: no more tests start. The running ones finish.
- Second: the running tests get SIGTERM.
- Third: they get SIGKILL.
- SIGTERM and SIGHUP to smartest count as the second step right away.

A test that was stopped this way has no result and is not measured. The summary
is always printed.

## Output

One line per finished attempt, with the wall time and the name: `PASS`, `FAIL`,
`RETRY`, `FLAKY`, `TIME` for a timeout, or `ABORT`. `--verbose` adds CPU use
and peak memory. On a terminal there is a status line with progress, the number
of running, failed and retrying tests, and the estimated time left. After the
run come the output of each failed test, the flaky tests and a summary.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | All tests passed, or there was nothing to test |
| 100 | A test failed |
| 130 | The run was interrupted |
| 2 | smartest could not run: build failure, bad arguments, broken config |

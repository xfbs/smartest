# Testing only what changed

`cargo smartest` skips the test targets that did not change since their
tests last passed.

    cargo smartest --force-all         test all targets
    cargo smartest --no-trace          do not record the files that tests use
    cargo smartest explain <name>      say why a target is tested or skipped
    cargo smartest cache clear-tests   forget what passed in this project

A project is a git repository with all its worktrees. `--all` clears it
for every project.

## The idea

The state of a checkout is its git tree hash. When all tests of a target
pass, smartest remembers the hash, the files the target was built from and
the files its tests used. On the next run it looks for the nearest
remembered state in the git history, lists the files that differ from it,
and tests only the targets that one of those files is an input of.

A target is what cargo builds a test binary for: the library of a package
with its unit tests (`app`), a binary (`app::tool`) or an integration test
(`app::api`). `explain` takes the name of a target, or of a package for all
of its targets.

## What is remembered

One row per target that passed:

    (gitroot, cargoroot, profile, toolchain, target, env, tree, test target)

- `gitroot`: the git directory. Worktrees share it, so they share results.
- `cargoroot`: the path of the workspace's `Cargo.toml` in the repository.
- `profile`: `dev` or `release`.
- `toolchain`: version and commit of rustc.
- `target`: the target triple.
- `env`: a hash of the environment variables that may change the result,
  see below, and of the version of the rules on this page. So a change to
  the rules makes all older results void.
- `tree`: the tree hash of the working tree.

A row only counts for a run where everything but `tree` is the same. The
time of the run is stored too, but nothing depends on it. With each row
goes the list of the target's inputs, see below.

When a test fails, all rows of its target are removed, whatever kind of
run it is. The target is then tested until it passes again. Removing the
row of the current state alone would not do: an older state with the same
inputs would become the baseline, and the target would be skipped.

A test binary whose tests cannot be listed, such as one with
`harness = false`, is never remembered as passed.

Every run writes rows, also one that skips nothing. A run writes none for
the targets it tested if it had a test filter, used `--ignored`, or was
interrupted, and none at all if files changed while it ran.

## The environment of tests

A variable that changes what a test does, and that nobody keeps track of,
would make a remembered result wrong. So tests only get the variables on
two lists. All others are removed. Names can contain `*`.

- `hash`: handed to tests and part of `env`. A result only counts for
  runs where these have the same values. `RUSTFLAGS`,
  `CARGO_ENCODED_RUSTFLAGS`, `RUSTUP_TOOLCHAIN`, `RUSTC_BOOTSTRAP`,
  `CARGO_BUILD_*`, `CARGO_PROFILE_*`, `CARGO_TARGET_*`, and what build
  scripts compile C code with: `CC`, `CXX`, `AR`, `CFLAGS`, `CXXFLAGS`,
  `LDFLAGS`, `CC_*`, `CXX_*`, `AR_*`, `CFLAGS_*` and `CXXFLAGS_*`. Not
  `CARGO_BUILD_JOBS`, `CARGO_TARGET_DIR` and `CARGO_BUILD_TARGET_DIR`,
  which are passed on only.
- `pass`: handed to tests and taken not to change a result. `PATH`,
  `HOME`, `USER`, `LOGNAME`, `SHELL`, `TMPDIR`, `TMP`, `TEMP`, `TERM`,
  `COLORTERM`, `NO_COLOR`, `CLICOLOR`, `CLICOLOR_FORCE`, `FORCE_COLOR`,
  `LANG`, `LANGUAGE`, `LC_*`, `TZ`, `XDG_*`, `DISPLAY`, `WAYLAND_DISPLAY`,
  `LD_LIBRARY_PATH`, `LD_PRELOAD`, `CARGO`, `CARGO_HOME`,
  `CARGO_TARGET_DIR`, `RUSTUP_HOME`, `RUSTC`, `RUSTC_WRAPPER`, `RUSTDOC`,
  `RUST_BACKTRACE`, `RUST_LIB_BACKTRACE`, `RUST_MIN_STACK`, `RUST_TEST_*`,
  `SMARTEST_*` and `NEXTEST_*`.

What smartest sets itself is always there: `CARGO_PKG_*`,
`CARGO_MANIFEST_*`, `CARGO_BIN_EXE_*`, the run id and the library path.
The build is not filtered: cargo sees the whole environment. `--verbose`
lists the variables that tests did not get.

A config file adds to both lists. It is `smartest.toml` in the directory
of the workspace, or `.config/smartest.toml`.

    [env]
    pass = ["SSH_AUTH_SOCK"]
    hash = ["DATABASE_URL", "MYAPP_*"]

A key that smartest does not know is an error. A change to the file
reruns everything.

## The tree hash

For a clean checkout it is the tree of `HEAD`. Otherwise it is the tree
that `git add --all` and a commit would record: staged, unstaged and
untracked files count, ignored files do not. It is computed in memory from
the tree of `HEAD` and the files that git's status reports. Only the
directories with a change in them are hashed again. Nothing is written to
the repository.

So a state that was tested before it was committed is still tested after
the commit, and after an amend or a rebase that leaves the content alone.

## Finding the baseline

For each target:

1. If it passed on the working tree as it is, it is skipped.
2. Otherwise smartest goes back from `HEAD`, newest commit first, up to
   10,000 commits. The first commit whose tree the target passed on is its
   baseline.
3. Without a baseline, the target is tested.

Targets can have different baselines, for example after a run with `-p`.

## Inputs

After a build, smartest reads the dep-info files that rustc writes next to
what it compiled. They list every file that went into a crate: its sources,
and what `include_str!` and the like pulled in. The inputs of a target are
kept in groups:

- `own`: the files of the test binary itself.
- `lib:<package>`: the library of each package it depends on by path, and
  of its own package for a binary or an integration test.
- `bin:<package>/<name>`: for an integration test, the binaries of its
  package, as it can run them.
- `package:<package>`: for its package and each one it depends on, the
  `Cargo.toml`, the build script's sources and what the build script names
  with `rerun-if-changed`. A build script that names nothing depends on
  the whole directory of its package. `build.rs` is an input also when it
  is not there, as cargo picks it up when it appears.

- `read`: the files its tests used at run time, see below.
- `lock`: a hash over the packages from outside the repository that its
  package is built with, as cargo resolved them: name, version, source
  and features. Dev-dependencies count for the package itself only.

Environment variables are inputs as well, with their value: those read
with `env!` or `option_env!`, and those of `rerun-if-env-changed`.

Dev-dependencies count for the package itself, but not for the packages
that depend on it.

## Files that tests use

Each test runs with a small library loaded into it through `LD_PRELOAD`.
It is built from `preload/lib.rs`, embedded in smartest and written next to
the database on first use. It wraps the functions of libc that take a
path and records, for paths in the repository:

- Files that are opened for reading: `open`, `openat`, `fopen`.
- Paths that are checked: `stat`, `lstat`, `fstatat`, `statx`, `access`.
- Directories that are listed: `opendir`. Such a directory stands for
  everything below it, so a new file in it counts.
- Programs that are run by path: `execve`, `execvp`, `posix_spawn`.

A path is recorded whether it exists or not: a test that looks for an
optional file is rerun when the file appears. Programs that a test starts
are recorded too. Files that are only written are not.

When all tests of a target pass, the paths that git does not ignore
become its `read` inputs. A target has none if one of its tests left no
record: with `--no-trace`, on a platform other than Linux with glibc on
x86_64 or aarch64, or if the test binary is linked statically.

## From changed files to targets

The changed files are those that differ between the baseline tree and the
working tree. The inputs are those of the baseline. A target is tested if:

- A changed file is one of its inputs, or is below a directory that is.
- A variable among its inputs has another value now.
- Its `lock` input differs from what cargo resolves now. So a change to
  `Cargo.lock` reruns the targets of the packages whose dependencies it
  changes, and what depends on them. Other changes to it rerun nothing.
- A changed file stands for everything: the workspace's `Cargo.toml` and
  `smartest.toml`, and `rust-toolchain`, `rust-toolchain.toml` and
  `.cargo/config.toml`, also in directories above the workspace.

A changed file that is no input of a target does not rerun it. This is
what cargo does for the build: it only compiles again when one of these
inputs changed, so the test binary is the same. And what the tests use
beyond the binary is in the `read` inputs. So a change to a `README.md`,
to a CI file or to another package's fixtures reruns nothing.

A target without `read` inputs is treated with more care, as its tests
may use any file. For such a target:

- A changed file that nothing is built from reruns it, if the file is in
  the directory of its package or of one it depends on.
- A changed file that nothing is built from and that is in no package
  reruns it.

So a change to `tests/api.rs`, or to a file it includes with `mod`, reruns
`app::api` alone. A change to the library of `app` reruns all targets of
`app` and of the packages that depend on it.

A target that is skipped is remembered as passed on the new state, with
the same inputs, so the baseline moves forward.

cargo builds by package: when one target of a package is tested, all its
targets are built, but only the changed ones are run.

## When nothing is skipped

- With `--force-all`.
- With a test filter: whoever names a test wants to see it run.
- With `--ignored` or `--include-ignored`: a target that passed says
  nothing about its ignored tests.
- If the workspace is not in a git repository, if git ignores it, or if
  `-p` is given something other than the name of a workspace member.
  smartest says so.

`-p` narrows the run down to some packages. Their targets are skipped
like any other if they did not change.

## Limits

- Programs that are linked statically or make system calls themselves,
  such as Go programs, are not seen by the library. If a test starts one,
  the files it reads are missed.
- Files that a test reaches in other ways are missed: through `openat2`,
  `io_uring`, `readlink` or `realpath` alone, or by a path that leads into
  the repository through a symbolic link.
- A target without `read` inputs is not rerun when a file changes that its
  tests read from a package it does not depend on.
- A procedural macro that reads a file without telling the compiler is
  not seen, as it is not by cargo.
- A test that is `#[ignore]`d is not run, so what it would use is unknown.
- Which crates a target really uses is not known: a change to a
  dependency of its package reruns it either way.
- Files that git ignores are invisible, also when tests read them.
- Packages that are used by path from outside the repository are invisible.
- A state that was tested but never committed is only a baseline while the
  working tree is exactly in that state. After another edit, the baseline
  is the nearest tested commit again.
- Dirty files are hashed as they are on disk. With `core.autocrlf` or a
  clean filter such as git-lfs, the hash differs from the one git computes.
  The cost is a full run after the commit, never a skipped test.
- Submodules count as the commit that `HEAD` records for them.
- The target is always taken to be the host.

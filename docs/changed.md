# Testing only what changed

`cargo smartest` skips the test targets that did not change since their
tests last passed.

    cargo smartest --force-all         test all targets
    cargo smartest explain <name>      say why a target is tested or skipped
    cargo smartest cache clear-tests   forget what passed in this project

A project is a git repository with all its worktrees. `--all` clears it
for every project.

## The idea

The state of a checkout is its git tree hash. When all tests of a target
pass, smartest remembers the hash and the files the target was built from.
On the next run it looks for the nearest remembered state in the git
history, lists the files that differ from it, and tests only the targets
that were built from one of those files.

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
- `env`: a hash of the environment variables that may change the result.
  For now `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, `RUSTUP_TOOLCHAIN`,
  `CARGO_BUILD_TARGET` and `CARGO_PROFILE_*`.
- `tree`: the tree hash of the working tree.

A row only counts for a run where everything but `tree` is the same. The
time of the run is stored too, but nothing depends on it. With each row
goes the list of the target's inputs, see below.

Every run writes rows, also one that skips nothing. A run writes none for
the targets it tested if it had a test filter, used `--ignored`, or was
interrupted, and none at all if files changed while it ran.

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
  the whole directory of its package.

Environment variables are inputs as well, with their value: those read
with `env!` or `option_env!`, and those of `rerun-if-env-changed`.

Dev-dependencies count for the package itself, but not for the packages
that depend on it.

## From changed files to targets

The changed files are those that differ between the baseline tree and the
working tree. The inputs are those of the baseline. A target is tested if:

- A changed file is one of its inputs, or is below a directory that is.
- A variable among its inputs has another value now.
- A changed file is not an input of any target, and is in the directory of
  its package or of one it depends on. This covers new files, and files
  that tests read at run time.
- A changed file stands for everything: the workspace's `Cargo.toml`,
  `Cargo.lock`, `rust-toolchain`, `rust-toolchain.toml` and
  `.cargo/config.toml`, also in directories above the workspace, and every
  file that is in no package and not a known input.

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

- A test that reads a file of a package it does not depend on at run time
  is not rerun when that file changes. Nor is it when the file is a source
  of another target, such as a test that reads `src/lib.rs` of another
  package.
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

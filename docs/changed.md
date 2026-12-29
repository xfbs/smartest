# Testing only what changed

`cargo smartest` skips the packages that did not change since their tests
last passed.

    cargo smartest --force-all         test all packages
    cargo smartest explain <package>   say why a package is tested or skipped
    cargo smartest cache clear-tests   forget what passed in this project

A project is a git repository with all its worktrees. `--all` clears it
for every project.

## The idea

The state of a checkout is its git tree hash. When all tests of a package
pass, smartest remembers the hash. On the next run it looks for the nearest
remembered state in the git history, lists the files that differ from it,
and tests only the packages those files belong to, plus the packages that
depend on them.

## What is remembered

One row per package that passed:

    (gitroot, cargoroot, profile, toolchain, target, env, tree, package)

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
time of the run is stored too, but nothing depends on it.

Every run writes rows, also one that skips nothing. A run writes none for
the packages it tested if it had a test filter, used `--ignored`, or was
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

For each package:

1. If it passed on the working tree as it is, it is skipped.
2. Otherwise smartest goes back from `HEAD`, newest commit first, up to
   10,000 commits. The first commit whose tree the package passed on is its
   baseline.
3. Without a baseline, the package is tested.

Packages can have different baselines, for example after a run with `-p`.

## From changed files to packages

The changed files are those that differ between the baseline tree and the
working tree.

- A file belongs to the package with the closest directory above it.
- A package is tested if it, or a package it depends on by path, has a
  changed file. Dev and build dependencies count.
- Some files stand for everything: the workspace's `Cargo.toml`,
  `Cargo.lock`, `rust-toolchain`, `rust-toolchain.toml` and
  `.cargo/config.toml`, also in directories above the workspace, and every
  file that is in no package.

A package that is skipped is remembered as passed on the new state, so the
baseline moves forward.

## When nothing is skipped

- With `--force-all`.
- With a test filter: whoever names a test wants to see it run.
- With `--ignored` or `--include-ignored`: a package that passed says
  nothing about its ignored tests.
- If the workspace is not in a git repository, if git ignores it, or if
  `-p` is given something other than the name of a workspace member.
  smartest says so.

`-p` narrows the run down to some packages. Those are skipped like any
other if they did not change.

## Limits

- A test that reads a file of another package at run time is not rerun
  when that file changes.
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

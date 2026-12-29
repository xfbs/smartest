# Testing only what changed

`cargo smartest` skips the targets whose tests passed on a state that their
inputs have not changed since.

    cargo smartest --force-all         test all targets
    cargo smartest --no-trace          do not record the files that tests use
    cargo smartest explain <name>      say why a target is tested or skipped
    cargo smartest cache clear-tests   forget the results of this project

`explain` takes the name of a target, or of a package for all its targets.

## Results

A result says that a target passed or failed on a tree. Its key is

    (gitroot, cargoroot, profile, toolchain, target, env, tree, test target)

- `gitroot`: the git directory. Worktrees share it, so they share results.
- `cargoroot`: the path of the workspace's `Cargo.toml` in the repository.
- `profile`: `dev` or `release`.
- `toolchain`: version and commit of rustc.
- `target`: the target triple. Always the host, for now.
- `env`: a hash over the `hash` variables with their values, see
  [environment.md](environment.md), and over the version of the rules in this
  file. A change to the rules makes all older results void.
- `tree`: the tree hash of the working tree.

All but `tree` and the test target are the context. A result only counts for a
run in the same context. The time of a result is stored, but nothing depends on
it.

A pass is stored with the inputs of the target, see below. For a target and a
tree there is one result: a new one replaces the old.

## The tree hash

For a clean checkout it is the tree of `HEAD`. Otherwise it is the tree that
`git add --all` and a commit would record: staged, unstaged and untracked files
count, ignored files do not. It is computed in memory from the tree of `HEAD`
and the files that git's status reports. Only the directories with a change in
them are hashed again. Nothing is written to the repository.

So a state that was tested before it was committed is still tested after the
commit, and after an amend or a rebase that leaves the content alone.

- Dirty files are hashed as they are on disk, without git's filters.
- Submodules count as the commit that `HEAD` records for them.
- Nested repositories are left out.

## The nearest result

For each target, smartest looks for the nearest tree that has a result for it:

1. The working tree as it is.
2. Then the commits from `HEAD` backwards, newest first, up to 10,000.

What it finds decides:

- **No result**: the target is tested.
- **A failure**: the target is tested, whatever changed. It has not passed
  since.
- **A pass**: that tree is the baseline. The target is tested if one of its
  inputs changed since, see below. Otherwise it is skipped.

Targets can have different baselines, for example after a run with `-p`.

A state that was never committed is only found while the working tree is
exactly in that state.

## Inputs

The inputs of a target are kept in groups. Those of the baseline count, not
those of the current build.

- `own`: the files the test binary is compiled from.
- `lib:<package>`: the files of the library of each package it depends on by
  path, and of its own package for a binary or an integration test.
- `bin:<package>/<name>`: for an integration test, the files of the binaries of
  its package, as it can run them.
- `package:<package>`: for its package and each one it depends on, the
  `Cargo.toml`, the sources of the build script and what the build script names
  with `rerun-if-changed`. A build script that names nothing depends on the
  whole directory of its package. `build.rs` is an input also when it is not
  there, as cargo picks it up when it appears.
- `read`: the files its tests used at run time, see [tracing.md](tracing.md).
- `lock`: a hash over the packages from outside the repository that its package
  is built with, as cargo resolved them: name, version, source and features.

The files come from the dep-info that rustc writes for each crate it compiles:
sources, and what `include_str!` and its kin pull in.

Cargo puts a binary in a fixed place as a hard link, and the dep-info stays in
the build directory, next to that of older builds and of `cargo check` and
`cargo clippy`. The one that counts is that of the file the binary is a link
to. If there is no such file, cargo made a copy: then all that built an
executable count. If none is found, the whole package directory is the input.

Environment variables are inputs too, with their value: those read with `env!`
or `option_env!`, and those of `rerun-if-env-changed`. Variables that cargo
sets itself are left out.

An input that ends in `/` is a directory and stands for everything below.

A package counts as a dependency of a target if the target's package depends on
it by path: directly with any kind of dependency, or through others without
their dev-dependencies.

## What reruns a target

The changed files are those that differ between the baseline tree and the
working tree. A target with a baseline is tested if:

1. A changed file is one of its inputs.
2. A variable among its inputs has another value now.
3. Its `lock` input differs from what cargo resolves now. So a change to
   `Cargo.lock` reruns the targets of the packages whose dependencies it
   changes, and nothing else. A target without a `lock` input, as cargo gave no
   resolution, is rerun by any change to `Cargo.lock`.
4. A changed file stands for everything: the workspace's `Cargo.toml`,
   `smartest.toml` or `.config/smartest.toml`, and `rust-toolchain`,
   `rust-toolchain.toml`, `.cargo/config` or `.cargo/config.toml` in the
   directory of the workspace or one above it.

A changed file that is no input of a target does not rerun it. cargo compiles
again only when one of these inputs changed, so the test binary is the same,
and what the tests use beyond the binary is in `read`.

A target without `read` inputs is treated with more care, as its tests may use
any file. For such a target, also:

5. A changed file that nothing is built from reruns it, if the file is in the
   directory of its package or of one it depends on. A file belongs to the
   package with the closest directory above it.
6. A changed file that nothing is built from and that is in no package reruns
   it.

## What a run remembers

**Passes.** A target passed if all its tests ran and none failed. That takes a
complete run: no test filter, no `--ignored`, not interrupted.  The pass is
stored for the tree the run started on, with the inputs of this build and the
files its tests used. Nothing is stored if the tree changed while the run was
going.

**Skipped targets.** A skipped target is stored as passed on the current tree,
with the inputs of its baseline. So the baseline moves forward.  This too is
left out if the tree changed during the run.

**Failures.** A target failed if one of its tests failed after its retries.
This is stored in any kind of run, for the tree the run started on. If the
target had a baseline and none of its inputs had changed, the failure
contradicts that pass. Then the baseline tree is stored as failed as well.
Otherwise the next state would find the baseline again, see no change, and skip
a target that fails.

**Nothing.** A target whose test binary could not be listed is never
remembered, see [running.md](running.md).

Consequences:

- A target that failed is tested until it passes, on the trees that have the
  failure as their nearest result.
- A failure on one branch does not rerun the target on a branch that does not
  contain the failed commit, or that has a pass nearer.
- Undoing a change that broke a target skips it again: the tree it passed on is
  the nearest result.

## Cleaning up

Once a day, at the end of a run, smartest removes the results that were
written more than 90 days ago, and the lists of inputs that no result
refers to any more. A result that is in use does not get that old: every
run writes the results of the current tree again. So this only costs a
full run on a state that nobody came back to in 90 days.

## When nothing is skipped

- With `--force-all`.
- With a test filter: whoever names a test wants to see it run.
- With `--ignored` or `--include-ignored`: a target that passed says nothing
  about its ignored tests.
- If the workspace is not in a git repository, if git ignores it, or if `-p`
  names something that is not a member of the workspace. smartest says so.

Such runs remember failures, and passes if they are complete.

`-p` narrows the run down to some packages. Their targets are skipped like any
other.

## Limits

- Files that git ignores are invisible, also when tests read them.
- Packages that are used by path from outside the repository are invisible.
- Which crates a target really uses is not known: a change to a dependency of
  its package reruns it either way.
- A procedural macro that reads a file without telling the compiler is not
  seen, as it is not by cargo.
- A failure on a state that was never committed, with changed inputs, is
  forgotten when the working tree moves on. The target is then tested anyway,
  as its inputs still differ from the baseline.
- With `core.autocrlf` or a clean filter such as git-lfs, the hash of a dirty
  file differs from the one git computes. The cost is a full run after the
  commit, never a skipped test.
- What tests get from outside the repository is not tracked: the network, the
  clock, services, files elsewhere on the machine.

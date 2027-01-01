# Testing only what changed

`cargo smartest` skips the targets whose tests passed on a state that their
inputs have not changed since.

    cargo smartest --force-all         test all targets
    cargo smartest --no-trace          do not record the files that tests use
    cargo smartest explain <name>      say why a target is tested or skipped
    cargo smartest cache clear-tests   forget the results of this project

`explain` takes the name of a target, or of a package for all its targets.

## Goal

    If `cargo test` passes, `cargo smartest` passes.
    If `cargo test` fails, `cargo smartest` fails.

smartest does the least work that settles which of the two it is. It is held
to this in two steps:

1. A run that tests everything gives the verdict of `cargo test`. What differs
   is in [running.md](running.md): one process per test, a filtered
   environment, no doctests.
2. A run that skips gives the verdict of a run that tests everything, on the
   same state.

This file is about the second step. To skip a target is to claim that its
tests would pass if they ran now. Where smartest cannot back that claim, it
tests. Testing too much costs time. Skipping wrongly breaks the goal. So
every rule here errs towards testing.

## Assumptions

The claim rests on these. Where one does not hold, a skip can be wrong.

- **Tests are repeatable.** The same inputs give the same result. A flaky test
  breaks this. Retries catch some.
- **The inputs are known.** What a test does follows from its binary, from the
  files it uses while it runs, and from its environment variables. The binary
  follows from its sources, the toolchain, the profile, the packages it is
  built with, their features and the variables read when compiling.
- **The binary is that of a full run.** A target is built with the same
  features whether one package is tested or all, see
  [running.md](running.md).
- **File use can be seen.** Tests and the programs they start reach files
  through libc, see [tracing.md](tracing.md). A target where that is not so is
  treated with more care, see rules 6 and 7 below.
- **Nothing else matters.** Not covered: the network, the clock, randomness,
  services, programs installed on the machine, and files outside the
  repository.
- **Files hold still during a run.** For files in the tree this is checked,
  and nothing is remembered if it fails. For files beside the tree it is not.

## Results

A result says that a target passed or failed on a tree. Its key is

    (gitroot, cargoroot, profile, toolchain, target, env, tree, test target)

- `gitroot`: the git directory. Worktrees share it, so they share results.
- `cargoroot`: the path of the workspace's `Cargo.toml` in the repository.
- `profile`: `dev` or `release`.
- `toolchain`: version and commit of rustc.
- `target`: the target triple. Always the host, for now.
- `env`: a hash over the `hash` variables with their values, see
  [environment.md](environment.md), over the version of the rules in this
  file, and over the options for features, see [running.md](running.md). A
  change to the rules makes all older results void. The order and spelling
  of the features do not matter.
- `tree`: the tree hash of the working tree.

All but `tree` and the test target are the context. A result only counts for a
run in the same context. The time of a result is stored, but nothing depends on
it.

A pass is stored with the inputs of the target, and with a hash for each input
that is beside the tree, see below. For a target and a tree there is one
result: a new one replaces the old.

## The tree hash

For a clean checkout it is the tree of `HEAD`. Otherwise it is the tree that
`git add --all` and a commit would record: staged, unstaged and untracked files
count, ignored files do not. It is computed in memory from the tree of `HEAD`
and the files that git's status reports. Only the directories with a change in
them are hashed again. Nothing is written to the repository.

So a state that was tested before it was committed is still tested after the
commit, and after an amend or a rebase that leaves the content alone.

- Dirty files are hashed as they are on disk, without git's filters.
- A submodule counts as the commit that `HEAD` records for it, whatever is
  checked out. The files in it are beside the tree.
- Nested repositories are left out. Their files are beside the tree.

## Where a file is

- **In the tree**: git tracks it, or would if it were added. The tree hash
  covers its content. Two trees are compared without reading a file.
- **Beside the tree**: in the directory of the repository, but not in the
  tree. That is a file that git ignores, a file in a submodule, or a file in a
  nested repository. The tree says nothing about its content, so an input
  there is stored with a hash:
  - a file: the hash of its content, following symbolic links,
  - a directory: the hash of the names in it,
  - nothing there: a mark that says so.
- **In the build directory** (`target`): never an input. What is there is
  built from inputs.
- **Outside the repository**: never an input, for now.

## The decision

For each target of the run, in this order. The first step that applies
decides.

1. **Nothing is skipped in this run** (see below): test.
2. Find the nearest tree that has a result for the target in this context:
   the working tree as it is, then the commits from `HEAD` backwards, newest
   first, up to 10,000.
3. **No result**: test.
4. **The result is a failure**: test, whatever changed. The target has not
   passed since.
5. **The result is a pass**: its tree is the baseline, and its inputs are the
   ones that count, not those of the current build. Apply the rules of "What
   reruns a target". If one applies: test.
6. Otherwise: skip.

The baseline can be the working tree itself. Then no file in the tree changed,
but the rules on variables, on the lock and on files beside the tree still
apply.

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
- `lock`: a hash over the packages that its package is built with, as cargo
  resolved them for the whole workspace. For a package from outside the
  repository: name, version, source and features. For one in the repository,
  the target's own included: name and features.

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

An input in the tree that ends in `/` is a directory and stands for everything
below. Beside the tree, a directory stands for the names in it, and the files
that are used below it are inputs of their own.

A package counts as a dependency of a target if the target's package depends on
it by path: directly with any kind of dependency, or through others without
their dev-dependencies.

## What reruns a target

The changed files are those that differ between the baseline tree and the
working tree. A target with a baseline is tested if:

1. A changed file is one of its inputs.
2. An input beside the tree has another hash now than the one stored with the
   baseline. That covers a file that is gone and one that has appeared.
3. A variable among its inputs has another value now.
4. Its `lock` input differs from what cargo resolves now. So a change to
   `Cargo.lock` reruns the targets of the packages whose dependencies it
   changes, and nothing else. A feature that is turned on or off anywhere in
   the workspace reruns the targets that are built with the package it
   belongs to. A target without a `lock` input, as cargo gave no
   resolution, is rerun by any change to `Cargo.lock`.
5. A changed file stands for everything: the workspace's `Cargo.toml`,
   `smartest.toml` or `.config/smartest.toml`, and `rust-toolchain`,
   `rust-toolchain.toml`, `.cargo/config` or `.cargo/config.toml` in the
   directory of the workspace or one above it.

A change to the commit of a submodule is a changed file at the path of the
submodule. It is no input of a target with `read` inputs: the files that the
target uses in the submodule are, by rule 2.

A changed file that is no input of a target does not rerun it. cargo compiles
again only when one of these inputs changed, so the test binary is the same,
and what the tests use beyond the binary is in `read`.

A target without `read` inputs is treated with more care, as its tests may use
any file. For such a target, also:

6. A changed file that nothing is built from reruns it, if the file is in the
   directory of its package or of one it depends on. A file belongs to the
   package with the closest directory above it.
7. A changed file that nothing is built from and that is in no package reruns
   it. The path of a submodule is such a file when its commit changes.

## What a run remembers

**Passes.** A target passed if all its tests ran and none failed. That takes a
complete run: no test filter, no `--ignored`, not interrupted.  The pass is
stored for the tree the run started on, with the inputs of this build and the
files its tests used. The inputs beside the tree are hashed when the run ends. Nothing is stored if the tree changed while the run was
going.

**Skipped targets.** A skipped target is stored as passed on the current tree,
with the inputs and hashes of its baseline. So the baseline moves forward.  This too is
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
other, and a result from a run with `-p` counts in a run without.

## Limits

- Files outside the repository are invisible, also packages that are used by
  path from there.
- A test that reads a file beside the tree that it wrote itself, with content
  that differs from run to run, is tested every time.
- An input beside the tree that changes after a test used it and before the
  run ends is stored with its new hash.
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

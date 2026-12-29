# Specification

How `cargo smartest` behaves. Each file covers one part. They say what
the program does, not how the code is laid out, and they are kept in step
with the code: a change to behaviour changes the spec in the same commit.

- [running.md](running.md): building, listing and running tests, retries,
  timeouts, interrupts, exit codes.
- [scheduling.md](scheduling.md): the history of measurements, estimates,
  the budget and the order tests run in.
- [selection.md](selection.md): which test targets a run can skip.
- [tracing.md](tracing.md): recording the files that tests use.
- [environment.md](environment.md): the environment of tests and the
  config file.

Terms:

- **Target**: what cargo builds a test binary for. The library of a
  package with its unit tests (`app`), a binary (`app::tool`) or an
  integration test (`app::api`). The name is the package for a library,
  and `package::target` otherwise.
- **Test**: one test function in a target, named `<target> <path>`, as
  in `app::api cases::empty`.
- **Project**: a git repository with all its worktrees, identified by its
  git directory. Without a repository, the directory of the workspace.
- **Tree**: the state of all files that git tracks or would track, as a
  git tree hash.

Ideas and plans are in `PLAN.md` and in Linear, not here.

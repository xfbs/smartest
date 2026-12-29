# Scheduling

smartest runs tests in parallel within a budget of CPU and memory, using
what earlier runs measured.

## History

Every finished attempt of a test is stored: project, target, test,
profile, outcome, wall time, CPU time, peak memory, the number of tests
running at the time and the attempt number. Attempts that were stopped by
an interrupt are not stored.

The database is `$SMARTEST_DB`, or `$XDG_STATE_HOME/smartest/history.db`,
or `~/.local/state/smartest/history.db`. It also holds what
[selection.md](selection.md) remembers.

## Estimates

For each test, from its last five passing runs in the same project and
profile:

- **Duration**: the median wall time.
- **CPU**: the highest ratio of CPU time to wall time, in cores, and at
  least 0.1. The highest, as waiting for a busy machine lowers the ratio.
- **Memory**: the highest peak, times 1.2.

A test without history gets one core, and the median duration and memory
of the tests that have history. If none has, 100 MiB.

## Budget

- **CPU**: `--jobs`, default all cores.
- **Memory**: `--mem-mb`, default 80% of the memory that is available
  when the run starts.
- `--serial` runs one test at a time.
- `--naive` ignores the history: one core per test, no memory limit,
  tests in the order they are listed.

A test that needs more cores than the budget has is counted as needing
all of them.

## Order and admission

The queue has the tests without history first, then the longest first.

Whenever a test finishes, smartest starts tests from the queue until none
fits:

1. If nothing is running, the first test in the queue starts. So a test
   that is bigger than the whole budget runs alone.
2. Otherwise the first test in the queue whose CPU and memory both fit in
   what is left of the budget starts. Smaller tests further back fill
   gaps that bigger ones cannot.
3. Nothing starts while less than 0.1 cores are left.

## Estimated time

The time a run will take is predicted by playing the same admission rules
through with the estimated durations. It is shown before the run and
updated during it. There is none while no test has history.

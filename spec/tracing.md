# Files that tests use

A test depends on the files it reads at run time, but no manifest or source
file says which. smartest records them. They become the `read` inputs of the
test's target, see [selection.md](selection.md).

## The library

Each test runs with a small library loaded into it through `LD_PRELOAD`, ahead
of anything already named there. It is built from `preload/lib.rs`, embedded in
smartest and written next to the database on first use.

It wraps functions of libc that take a path, records the path and calls the
real function:

| What | Functions | Recorded as |
|---|---|---|
| Open for reading | `open`, `openat`, `fopen` and their 64-bit forms | file |
| Check | `stat`, `lstat`, `fstatat`, `statx`, `access`, `faccessat` | file |
| List | `opendir` | directory |
| Run | `execve`, `execv`, `execvp`, `execvpe`, `posix_spawn`, `posix_spawnp` | file |

- A path is recorded whether it exists or not.
- A file that is opened only for writing is not recorded.
- A program that is looked up in `PATH` is not recorded.
- A relative path is taken from the current directory of the process, or from
  the directory that `openat` and its kin are given.
- Only paths below the root of the working tree are recorded.
- Processes that a test starts inherit the library and write to the same
  record.

## From records to inputs

When all tests of a target pass in a complete run:

1. The records of its tests are merged, including those of attempts that failed
   before a retry passed.
2. Paths are made relative to the root of the repository. `.` and `..` are
   resolved by name. Symbolic links are not followed.
3. Paths in `.git` and in the build directory are dropped.
4. In the tree, a listed directory stands for everything below it, and paths
   that it covers are dropped. Beside the tree, a listed directory stands for
   the names in it, and the paths below it are kept. See
   [selection.md](selection.md) for the two.

The result is stored as the `read` inputs of the target.

## Targets without records

A target gets no `read` inputs if any of its tests left no record:

- With `--no-trace`.
- On a platform other than Linux with glibc on x86_64 or aarch64.
- If the test binary is linked statically.

[selection.md](selection.md) says how such a target is treated.

## Limits

- Programs that are linked statically or make system calls themselves, such as
  Go programs, are not seen. If a test starts one, the files it reads are
  missed.
- Files reached through `openat2`, `io_uring`, or `readlink` and `realpath`
  alone are missed.
- A path that leads into the repository through a symbolic link from outside is
  missed.
- A test that is `#[ignore]`d is not run, so what it would use is unknown.

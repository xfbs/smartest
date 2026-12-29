# The environment of tests

A variable that changes what a test does, and that nobody keeps track of, would
make a remembered result wrong. So tests only get the variables on two lists.
All others are removed.

## The two lists

A name can contain `*`, which stands for any number of characters.

**`hash`**: handed to tests, and part of the context of a result, see
[selection.md](selection.md). A result only counts for runs where these have
the same values.

- `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, `RUSTUP_TOOLCHAIN`, `RUSTC_BOOTSTRAP`
- `CARGO_BUILD_*`, `CARGO_PROFILE_*`, `CARGO_TARGET_*`
- `CC`, `CXX`, `AR`, `CFLAGS`, `CXXFLAGS`, `LDFLAGS`, `CC_*`, `CXX_*`, `AR_*`,
  `CFLAGS_*`, `CXXFLAGS_*`

Except `CARGO_BUILD_JOBS`, `CARGO_TARGET_DIR` and `CARGO_BUILD_TARGET_DIR`,
which are handed to tests but not hashed.

**`pass`**: handed to tests, and taken not to change a result.

- `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `TMPDIR`, `TMP`, `TEMP`
- `TERM`, `COLORTERM`, `NO_COLOR`, `CLICOLOR`, `CLICOLOR_FORCE`, `FORCE_COLOR`
- `LANG`, `LANGUAGE`, `LC_*`, `TZ`
- `XDG_*`, `DISPLAY`, `WAYLAND_DISPLAY`
- `LD_LIBRARY_PATH`, `LD_PRELOAD`
- `CARGO`, `CARGO_HOME`, `RUSTUP_HOME`, `RUSTC`, `RUSTC_WRAPPER`, `RUSTDOC`
- `RUST_BACKTRACE`, `RUST_LIB_BACKTRACE`, `RUST_MIN_STACK`, `RUST_TEST_*`
- `SMARTEST_*`, `NEXTEST_*`

## What smartest sets

Always there, whatever the lists say:

- `CARGO_PKG_*`, `CARGO_MANIFEST_DIR`, `CARGO_MANIFEST_PATH`, as cargo sets
  them for the package.
- `CARGO_BIN_EXE_<name>` for each binary of the package, in integration tests.
- The library search path, as cargo sets it.
- `SMARTEST_RUN_ID` and `NEXTEST_RUN_ID`: the same value for all tests of a
  run.
- `LD_PRELOAD`, `SMARTEST_TRACE` and `SMARTEST_TRACE_ROOT`, see
  [tracing.md](tracing.md).

## What is not filtered

The build. cargo and build scripts see the whole environment. Variables that
the compiler reads with `env!`, and those that build scripts name with
`rerun-if-env-changed`, are inputs of the targets they are compiled into, see
[selection.md](selection.md).

`--verbose` lists the variables that tests did not get.

## The config file

`smartest.toml` in the directory of the workspace, or `.config/smartest.toml`.
It adds to both lists.

    [env]
    pass = ["SSH_AUTH_SOCK"]
    hash = ["DATABASE_URL", "MYAPP_*"]

- Having both files is an error.
- A key that smartest does not know is an error.
- An error in the file ends the run before anything is built.
- A change to the file reruns everything.

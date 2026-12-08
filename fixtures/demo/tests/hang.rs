//! Tests that never finish, to try timeouts and Ctrl-C. Run with `--ignored hang`.

use std::process::Command;
use std::time::Duration;

#[test]
#[ignore]
fn hangs() {
    std::thread::sleep(Duration::from_secs(600));
}

/// The child must be stopped together with the test.
#[test]
#[ignore]
fn hangs_with_a_child() {
    Command::new("sleep").arg("601").status().unwrap();
}

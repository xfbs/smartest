//! Tests that keep four cores busy.
use std::time::Duration;

#[test]
fn burns_four_cores_00() {
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| demo::burn(Duration::from_secs(1)));
        }
    });
}

#[test]
fn burns_four_cores_01() {
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| demo::burn(Duration::from_secs(1)));
        }
    });
}

#[test]
fn burns_four_cores_02() {
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| demo::burn(Duration::from_secs(1)));
        }
    });
}

#[test]
fn burns_four_cores_03() {
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| demo::burn(Duration::from_secs(1)));
        }
    });
}

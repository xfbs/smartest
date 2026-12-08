//! Synthetic tests with known resource use, for developing and benchmarking cargo-smartest.

use std::time::{Duration, Instant};

/// Keep one core busy.
pub fn burn(duration: Duration) {
    let start = Instant::now();
    let mut x = 1u64;
    while start.elapsed() < duration {
        for _ in 0..10_000 {
            x = std::hint::black_box(x.wrapping_mul(6364136223846793005).wrapping_add(1));
        }
    }
}

/// Allocate and touch `mib` MiB, then hold it.
pub fn hold_memory(mib: usize, duration: Duration) {
    let mut block = vec![0u8; mib << 20];
    for page in block.chunks_mut(4096) {
        page[0] = 1;
    }
    std::thread::sleep(duration);
    std::hint::black_box(&block);
}

#[cfg(test)]
mod tests {
    #[test]
    fn quick_unit_test() {
        assert_eq!(2 + 2, 4);
    }

    /// Set DEMO_FAIL to see how a failure is reported.
    #[test]
    fn fails_on_request() {
        println!("some output from the test");
        assert!(std::env::var_os("DEMO_FAIL").is_none(), "DEMO_FAIL is set");
    }

    #[test]
    #[ignore]
    fn ignored_test_must_not_run() {
        panic!("ignored tests are not run");
    }
}

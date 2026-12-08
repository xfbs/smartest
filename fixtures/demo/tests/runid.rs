#[test]
fn run_id_is_set() {
    let id = std::env::var("NEXTEST_RUN_ID").unwrap_or_default();
    if std::env::var_os("SMARTEST_RUN_ID").is_some() {
        assert_eq!(id.len(), 36, "{id}");
        assert_eq!(std::env::var("SMARTEST_RUN_ID").unwrap(), id);
    }
}

#[test]
#[ignore]
fn ignored_runs_only_on_request() {}

/// Fails `failures` times in one smartest invocation, then passes.
fn fail_first(name: &str, failures: usize) {
    let Ok(id) = std::env::var("SMARTEST_RUN_ID") else { return };
    let marker = std::env::temp_dir().join(format!("smartest-{name}-{id}"));
    let seen = std::fs::read_to_string(&marker).unwrap_or_default().len();
    if seen < failures {
        std::fs::write(&marker, "x".repeat(seen + 1)).unwrap();
        panic!("attempt {}", seen + 1);
    }
    let _ = std::fs::remove_file(marker);
}

// Run these with `--ignored flaky`.

#[test]
#[ignore]
fn flaky_passes_on_the_second_attempt() {
    fail_first("second", 1);
}

#[test]
#[ignore]
fn flaky_passes_on_the_third_attempt() {
    fail_first("third", 2);
}

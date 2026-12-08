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

/// Fails the first time it runs in a smartest invocation, and passes after
/// that. Run with `--ignored flaky`.
#[test]
#[ignore]
fn flaky_passes_on_the_second_attempt() {
    let Ok(id) = std::env::var("SMARTEST_RUN_ID") else { return };
    let marker = std::env::temp_dir().join(format!("smartest-flaky-{id}"));
    if marker.exists() {
        std::fs::remove_file(marker).unwrap();
    } else {
        std::fs::write(marker, "").unwrap();
        panic!("first attempt");
    }
}

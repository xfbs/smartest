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

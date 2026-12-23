//! Ignored integration test that runs a real selfbench against a local server.
//!
//! Run with:
//!
//! ```text
//! cargo test -p rusty_bench --test selfbench -- --ignored
//! ```

use std::time::Duration;

use rusty_bench::selfbench::{SelfbenchConfig, run_selfbench};

#[test]
#[ignore = "starts a real server; run with --ignored"]
fn runs_a_real_selfbench() {
    let dir = std::env::temp_dir().join(format!(
        "rusty_bench_selfbench_integration_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let config = SelfbenchConfig {
        clients: vec![1],
        access_methods: vec!["heap".to_owned()],
        duration: None,
        transactions: Some(5),
        scale: 1,
        ready_timeout: Duration::from_secs(60),
        query_timeout: Duration::from_secs(120),
        json_output: dir.join("report.json"),
        markdown_output: dir.join("report.md"),
        ..SelfbenchConfig::default()
    };

    let report = run_selfbench(&config).expect("selfbench should run");
    assert!(!report.cases.is_empty());
    assert!(config.json_output.is_file());
    assert!(config.markdown_output.is_file());

    std::fs::remove_dir_all(&dir).unwrap();
}

//! Buffer-pool micro-benchmark binary.
//!
//! Run with an optional iteration count:
//! `cargo run -p rusty_storage --bin buffer_bench -- 50000`.

use rusty_storage::bench::{BenchConfig, run_benchmarks};

fn main() {
    let iterations = std::env::args()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(20_000);
    let report = run_benchmarks(BenchConfig { iterations });
    print!("{}", report.render());
}

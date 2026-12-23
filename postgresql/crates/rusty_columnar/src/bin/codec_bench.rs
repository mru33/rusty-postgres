//! Microbenchmark for scalar versus vectorized columnar kernels.

use std::hint::black_box;
use std::time::Instant;

use rusty_columnar::aggregate::{Aggregate, NullMask, aggregate};
use rusty_columnar::bitpack::{pack, try_unpack, try_unpack_vectorized, unpack_implementation};
use rusty_columnar::dictionary::{decode, decode_vectorized, encode_entries};
use rusty_columnar::selection::{dictionary_mask, eq_mask, range_mask};

fn measure<T>(operation: impl FnOnce() -> T) -> (T, f64) {
    let start = Instant::now();
    let value = operation();
    (value, start.elapsed().as_secs_f64())
}

fn row(operation: &str, values: usize, seconds: f64) -> String {
    let throughput = values as f64 / seconds.max(f64::MIN_POSITIVE) / 1_000_000.0;
    format!("{operation:32}\t{values:10}\t{seconds:9.4}\t{throughput:10.1}")
}

fn benchmark_table(size: usize) -> String {
    let values: Vec<u64> = (0..size)
        .map(|index| (index as u64).wrapping_mul(2_654_435_761) % 1000)
        .collect();
    let packed = pack(&values, 16);
    let dictionary: Vec<u64> = (0..1000).collect();
    let codes: Vec<u64> = values.iter().map(|value| value % 1000).collect();
    let encoded = encode_entries(&dictionary, &codes).expect("dictionary");

    let mut nulls = NullMask::new(size);
    for index in (0..size).step_by(7) {
        nulls.set(index, true);
    }

    let mut out = String::new();
    out.push_str(&format!("implementation: {:?}\n", unpack_implementation()));
    out.push_str("operation                       \t    values\t seconds\tM values/s\n");

    let (_, seconds) = measure(|| black_box(try_unpack(&packed, 16, size).expect("scalar")));
    out.push_str(&row("unpack/16 scalar", size, seconds));
    out.push('\n');
    let (_, seconds) =
        measure(|| black_box(try_unpack_vectorized(&packed, 16, size).expect("vectorized")));
    out.push_str(&row("unpack/16 vectorized", size, seconds));
    out.push('\n');

    let (_, seconds) = measure(|| black_box(decode(&encoded).expect("scalar")));
    out.push_str(&row("dictionary decode scalar", size, seconds));
    out.push('\n');
    let (_, seconds) = measure(|| black_box(decode_vectorized(&encoded).expect("vectorized")));
    out.push_str(&row("dictionary decode vectorized", size, seconds));
    out.push('\n');

    let (_, seconds) = measure(|| black_box(eq_mask(&values, 500).count()));
    out.push_str(&row("filter equality", size, seconds));
    out.push('\n');
    let (_, seconds) = measure(|| black_box(range_mask(&values, 100, 200).count()));
    out.push_str(&row("filter range", size, seconds));
    out.push('\n');
    let (_, seconds) =
        measure(|| black_box(dictionary_mask(&dictionary, &codes, |value| value >= 500).count()));
    out.push_str(&row("filter dictionary", size, seconds));
    out.push('\n');

    let (_, seconds) = measure(|| black_box(aggregate(&values, Some(&nulls), Aggregate::Sum)));
    out.push_str(&row("aggregate sum", size, seconds));
    out.push('\n');
    let (_, seconds) = measure(|| black_box(aggregate(&values, Some(&nulls), Aggregate::Min)));
    out.push_str(&row("aggregate min", size, seconds));
    out.push('\n');
    let (_, seconds) = measure(|| black_box(aggregate(&values, Some(&nulls), Aggregate::Max)));
    out.push_str(&row("aggregate max", size, seconds));
    out.push('\n');
    let (_, seconds) = measure(|| black_box(aggregate(&values, Some(&nulls), Aggregate::Count)));
    out.push_str(&row("aggregate count", size, seconds));
    out
}

fn main() {
    print!("{}", benchmark_table(1_000_000));
}

#[cfg(test)]
mod tests {
    use super::benchmark_table;

    #[test]
    fn benchmark_smoke() {
        let table = benchmark_table(10_000);
        assert!(table.contains("unpack/16"));
        assert!(table.contains("dictionary decode"));
        assert!(table.contains("filter equality"));
        assert!(table.contains("aggregate count"));
    }
}

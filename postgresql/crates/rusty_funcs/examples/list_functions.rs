//! Prints every built-in function/operator name registered by `Registry::bootstrap()`.
//! Used by `scripts/parity.sh` to measure function-name surface against PostgreSQL.

fn main() {
    let registry = rusty_funcs::Registry::bootstrap();
    let mut names: Vec<&'static str> = registry.iter().map(|def| def.name).collect();
    names.sort_unstable();
    names.dedup();
    for name in names {
        println!("{name}");
    }
}

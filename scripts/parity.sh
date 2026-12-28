#!/usr/bin/env bash
set -euo pipefail

# Functional parity snapshot: rusty-postgres vs PostgreSQL 18.
# It compares visible surface (registered functions/operators, handled SQL
# statement types) and test-backed coverage. It is not a proof of full
# behavioral equivalence.

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

export PATH="$HOME/.cargo/bin:$PATH"
if [ -z "${CARGO_TARGET_DIR:-}" ] && [ -d "$HOME/rusty_postgres/verify-target" ]; then
  export CARGO_TARGET_DIR="$HOME/rusty_postgres/verify-target"
fi
export CARGO_INCREMENTAL=0

cargo run -q -p rusty_funcs --example list_functions 2>/dev/null | sort -u > "$root/tmp/parity_fn_names.txt" || true

python3 - "$root/tmp/parity_fn_names.txt" <<'PY'
import re, glob, sys

names = [line.strip() for line in open(sys.argv[1]) if line.strip()]
our_fn = len(names)
our_named = sum(1 for n in names if re.match(r'^[a-z_][a-z0-9_]*$', n))
our_ops = our_fn - our_named

ast=open('postgresql/crates/rusty_sql/src/ast.rs').read()
m=re.search(r'pub enum Statement \{(.*?)\n\}', ast, re.S)
variants=re.findall(r'^\s+([A-Z][A-Za-z0-9]*)\(', m.group(1), re.M)
eng=open('postgresql/crates/rusty_server/src/engine.rs').read()
disp=open('postgresql/crates/rusty_server/src/dispatch.rs').read()
sess=open('postgresql/crates/rusty_server/src/session.rs').read()
wired=[v for v in variants if f'Statement::{v}' in eng or f'Statement::{v}' in disp or f'Statement::{v}' in sess]

server_tests=0
for p in glob.glob('postgresql/crates/rusty_server/tests/*.rs'):
    server_tests += open(p).read().count('#[test]')
utility_tests=open('postgresql/crates/rusty_server/tests/utility_e2e.rs').read().count('#[test]')

# PostgreSQL 18 reference values from official source:
# https://raw.githubusercontent.com/postgres/postgres/REL_18_0/src/include/catalog/pg_proc.dat
# (measured 2026-12-28: 3397 pg_proc entries, 2782 distinct proname values)
pg18_proc_entries = 3397
pg18_distinct = 2782

def pct(matched, total):
    return f"{matched * 100.0 / total:.1f}%" if total else "n/a"

rows = [
    ("Built-in functions/operators (distinct names)", str(our_fn), f"{pg18_distinct} distinct ({pg18_proc_entries} pg_proc entries)", pct(our_fn, pg18_distinct)),
    ("  - named functions", str(our_named), "included in the total above", "n/a"),
    ("  - operators", str(our_ops), "included in the total above", "n/a"),
    ("SQL statement types handled by server", f"{len(wired)} / {len(variants)}", f"{len(variants)} modeled in our AST", pct(len(wired), len(variants))),
    ("Server end-to-end tests (#[test])", str(server_tests), "behavior checks (no PG test count)", "n/a"),
    ("Utility/DDL command e2e tests", str(utility_tests), "command-surface checks (no PG test count)", "n/a"),
]

print("rusty-postgres vs PostgreSQL 18 (functional parity snapshot)")
print("=" * 64)
print()
print("Percent = rusty-postgres surface / PostgreSQL 18 reference surface.")
print(f"In plain terms: {our_fn} of {pg18_distinct} PostgreSQL 18 function/operator names exist ({pct(our_fn, pg18_distinct)}), and {len(wired)} of {len(variants)} SQL statement types are handled ({pct(len(wired), len(variants))}).")
print()
headers = ("Area", "rusty-postgres", "PostgreSQL 18", "Parity")
widths = [max(len(h), max(len(r[i]) for r in rows)) for i,h in enumerate(headers)]
def fmt(row): return " | ".join(row[i].ljust(widths[i]) for i in range(4))
print(fmt(headers))
print("-+-".join('-'*w for w in widths))
for r in rows:
    print(fmt(r))
print()
print("Reference: PostgreSQL 18 pg_proc.dat (REL_18_0), counted by proname.")
print("Notes:")
print("- 'Handled/wired' means the server has a dispatch/engine/session path; it may be partial.")
print("- Function count is registered name surface, not full overload/signature parity.")
print("- Passing tests indicate covered cases match expected PostgreSQL behavior, not all cases.")
PY

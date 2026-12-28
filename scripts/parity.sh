#!/usr/bin/env bash
set -euo pipefail

# Functional parity snapshot: rusty-postgres vs PostgreSQL 18.
# Compares the registered built-in function/operator names with the official
# PostgreSQL 18 catalog sources checked into scripts/reference/:
#   scripts/reference/pg18_pg_proc_names.txt    (pg_proc.dat, distinct proname)
#   scripts/reference/pg18_operator_names.txt   (pg_operator.dat, distinct oprname)
# It also reports server statement wiring and test-backed coverage.
# This is a surface snapshot, not a proof of behavioral equivalence.

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

export PATH="$HOME/.cargo/bin:$PATH"
if [ -z "${CARGO_TARGET_DIR:-}" ] && [ -d "$HOME/rusty_postgres/verify-target" ]; then
  export CARGO_TARGET_DIR="$HOME/rusty_postgres/verify-target"
fi
export CARGO_INCREMENTAL=0

mkdir -p "$root/tmp"
# Touch sources so cargo does not reuse artifacts built from another worktree
# sharing the same target directory.
touch postgresql/crates/*/src/*.rs postgresql/crates/*/src/*/*.rs 2>/dev/null || true
cargo run -q -p rusty_funcs --example list_functions 2>/dev/null | sort -u > "$root/tmp/parity_fn_names.txt" || true

python3 - "$root/tmp/parity_fn_names.txt" <<'PY'
import re, glob, sys

registered = [line.strip() for line in open(sys.argv[1]) if line.strip()]
pg_proc = [line.strip() for line in open('scripts/reference/pg18_pg_proc_names.txt') if line.strip()]
pg_ops = [line.strip() for line in open('scripts/reference/pg18_operator_names.txt') if line.strip()]

pg_proc_set = set(pg_proc)
pg_ops_set = set(pg_ops)
reg_set = set(registered)

matched_proc = reg_set & pg_proc_set
extras = sorted(reg_set - pg_proc_set)
our_ops = sorted(n for n in registered if n in pg_ops_set)
matched_ops = sorted(set(our_ops) & pg_ops_set)
missing_ops = sorted(pg_ops_set - set(our_ops))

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

def pct(matched, total):
    return f"{matched * 100.0 / total:.1f}%" if total else "n/a"

rows = [
    ("Built-in functions (pg_proc names matched)", str(len(matched_proc)), f"{len(pg_proc)} distinct proname values in PG18 pg_proc", pct(len(matched_proc), len(pg_proc))),
    ("Registered names not in PG18 pg_proc", str(len(extras)), "n/a (includes operators and aliases)", "n/a"),
    ("  - operator names matched", str(len(matched_ops)), f"{len(pg_ops)} distinct PG18 pg_operator names", pct(len(matched_ops), len(pg_ops))),
    ("SQL statement types handled by server", f"{len(wired)} / {len(variants)}", f"{len(variants)} modeled in our AST", pct(len(wired), len(variants))),
    ("Server end-to-end tests (#[test])", str(server_tests), "behavior checks (no PG test count)", "n/a"),
    ("Utility/DDL command e2e tests", str(utility_tests), "command-surface checks (no PG test count)", "n/a"),
]

print("rusty-postgres vs PostgreSQL 18 (functional parity snapshot)")
print("=" * 64)
print()
print("Percent = matched / PostgreSQL 18 reference.")
print(f"In plain terms: rusty-postgres implements {len(matched_proc)} of {len(pg_proc)} PostgreSQL 18 built-in function names ({pct(len(matched_proc), len(pg_proc))}), plus {len(extras)} extra registered names (of which {len(our_ops)} are PostgreSQL operators), and handles {len(wired)} of {len(variants)} SQL statement types ({pct(len(wired), len(variants))}).")
print()
headers = ("Area", "rusty-postgres", "PostgreSQL 18", "Parity")
widths = [max(len(h), max(len(r[i]) for r in rows)) for i,h in enumerate(headers)]
def fmt(row): return " | ".join(row[i].ljust(widths[i]) for i in range(4))
print(fmt(headers))
print("-+-".join('-'*w for w in widths))
for r in rows:
    print(fmt(r))
print()
print("Reference files: scripts/reference/pg18_pg_proc_names.txt and scripts/reference/pg18_operator_names.txt")
print("Regenerate reference files from:")
print("  https://raw.githubusercontent.com/postgres/postgres/REL_18_0/src/include/catalog/pg_proc.dat")
print("  https://raw.githubusercontent.com/postgres/postgres/REL_18_0/src/include/catalog/pg_operator.dat")
print("Notes:")
print("- 'Matched' means the same name exists in rusty-postgres' registry; it does not prove identical overloads or semantics.")
print("- 'Handled/wired' means the server has a dispatch/engine/session path; it may be partial.")
print("- Passing tests indicate covered cases match expected PostgreSQL behavior, not all cases.")
PY

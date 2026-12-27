#!/usr/bin/env bash
set -euo pipefail

# Parity snapshot: rusty-postgres vs PostgreSQL 18.
# "Functional parity" here means user-visible surface/behavior covered by
# tests/wiring, not proof of full PostgreSQL equivalence.

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

python3 - <<'PY'
import re, glob

ast=open('postgresql/crates/rusty_sql/src/ast.rs').read()
m=re.search(r'pub enum Statement \{(.*?)\n\}', ast, re.S)
variants=re.findall(r'^\s+([A-Z][A-Za-z0-9]*)\(', m.group(1), re.M)
eng=open('postgresql/crates/rusty_server/src/engine.rs').read()
disp=open('postgresql/crates/rusty_server/src/dispatch.rs').read()
sess=open('postgresql/crates/rusty_server/src/session.rs').read()
wired=[v for v in variants if f'Statement::{v}' in eng or f'Statement::{v}' in disp or f'Statement::{v}' in sess]

func_names=set()
for p in glob.glob('postgresql/crates/rusty_funcs/src/*.rs'):
    s=open(p).read()
    for m in re.finditer(r'scalar\(\s*(?:&mut\s+)?registry\s*,\s*"([^"]+)"', s):
        func_names.add(m.group(1))
    for m in re.finditer(r'registry\.(?:register|register_scalar|register_aggregate|add)\s*\(\s*"([^"]+)"', s):
        func_names.add(m.group(1))
    for m in re.finditer(r'name:\s*"([^"]+)"', s):
        n=m.group(1)
        if re.match(r'^[a-z_][a-z0-9_]*$|^[<>=!+\-*/%#@&|?~^]+$', n):
            func_names.add(n)
for noise in {'public','internal','sql','c','pg_catalog','rust'}:
    func_names.discard(noise)

server_tests=0
for p in glob.glob('postgresql/crates/rusty_server/tests/*.rs'):
    server_tests += open(p).read().count('#[test]')
utility_tests=open('postgresql/crates/rusty_server/tests/utility_e2e.rs').read().count('#[test]')

# PostgreSQL 18 reference values from official source:
# https://raw.githubusercontent.com/postgres/postgres/REL_18_0/src/include/catalog/pg_proc.dat
# pg_proc entries (overloads): 3397; distinct proname: 2782 (measured 2026-12-28).
pg18_proc_entries = 3397
pg18_distinct = 2782
pg18_stmt_note = "full PostgreSQL SQL command set (reference target)"

print("rusty-postgres vs PostgreSQL 18 (functional parity snapshot)")
print("============================================================")
print()
print("What this measures: implemented/wired surface and test-backed behavior.")
print("What this does NOT measure: full semantic equivalence to PostgreSQL.")
print()
rows = [
    ("Built-in functions/operators (distinct names)", f"{len(func_names)}", f"{pg18_distinct} distinct (PG18 pg_proc: {pg18_proc_entries} entries incl. overloads)"),
    ("SQL statement types handled by server", f"{len(wired)} / {len(variants)}", f"{len(variants)} statement types currently modeled in our AST"),
    ("Server end-to-end tests (#[test])", str(server_tests), "PostgreSQL-shaped behavior checks (tags/SQLSTATE/results) where covered"),
    ("Utility/DDL command e2e tests", str(utility_tests), "Command-surface smoke/behavior checks"),
]
# simple table
headers = ("Area", "rusty-postgres", "PostgreSQL 18 reference")
widths = [max(len(h), max(len(r[i]) for r in rows)) for i,h in enumerate(headers)]
def fmt(row): return " | ".join(row[i].ljust(widths[i]) for i in range(3))
print(fmt(headers))
print("-|-".join('-'*w for w in widths))
for r in rows:
    print(fmt(r))
print()
print("Reference: PostgreSQL 18 pg_proc.dat (REL_18_0), counted by proname.")
print("Notes:")
print("- 'Handled/wired' means the server has a dispatch/engine/session path; it may be partial.")
print("- Function count is registry/name-surface, not full overload/signature parity.")
print("- Passing tests indicate covered cases match expected PostgreSQL behavior, not all cases.")
PY

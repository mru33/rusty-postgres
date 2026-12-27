#!/usr/bin/env bash
set -euo pipefail

# Static parity snapshot for rusty-postgres.
# Compares server statement/feature surface to the PostgreSQL 18 reference scope.
# When a reference PostgreSQL is available (REFERENCE_PG_URL or local pg on 5432),
# extend this script with differential corpus runs.

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

ast_count=$(python3 - <<'PY'
import re
ast=open('postgresql/crates/rusty_sql/src/ast.rs').read()
m=re.search(r'pub enum Statement \{(.*?)\n\}', ast, re.S)
variants=re.findall(r'^\s+([A-Z][A-Za-z0-9]*)\(', m.group(1), re.M)
print(len(variants))
PY
)

wired_count=$(python3 - <<'PY'
import re
ast=open('postgresql/crates/rusty_sql/src/ast.rs').read()
m=re.search(r'pub enum Statement \{(.*?)\n\}', ast, re.S)
variants=re.findall(r'^\s+([A-Z][A-Za-z0-9]*)\(', m.group(1), re.M)
eng=open('postgresql/crates/rusty_server/src/engine.rs').read()
disp=open('postgresql/crates/rusty_server/src/dispatch.rs').read()
sess=open('postgresql/crates/rusty_server/src/session.rs').read()
wired=[v for v in variants if f'Statement::{v}' in eng or f'Statement::{v}' in disp or f'Statement::{v}' in sess]
print(len(wired))
PY
)

server_tests=$(python3 - <<'PY'
import glob
n=0
for p in glob.glob('postgresql/crates/rusty_server/tests/*.rs'):
    n+=open(p).read().count('#[test]')
print(n)
PY
)

utility_tests=$(python3 - <<'PY'
p='postgresql/crates/rusty_server/tests/utility_e2e.rs'
print(open(p).read().count('#[test]'))
PY
)

echo "rusty-postgres parity snapshot"
echo "reference target: PostgreSQL 18.x"
echo
echo "AST statement variants: $ast_count"
echo "statement variants wired in server (dispatch/engine/session): $wired_count / $ast_count"
echo "rusty_server e2e tests: $server_tests"
echo "utility_e2e tests: $utility_tests"
echo
echo "Known gaps (not exhaustive):"
echo "- full PostgreSQL behavioral/SQLSTATE parity is not measured by this script"
echo "- catalog/system-function coverage is partial"
echo "- wire protocol compatibility is exercised by e2e tests, not a full PG protocol corpus"
echo "- no differential run against a live PostgreSQL reference in this script unless added"

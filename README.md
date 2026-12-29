# Rusty PostgreSQL

A PostgreSQL-compatible database server written from scratch in Rust.

Rusty PostgreSQL aims to speak PostgreSQL's wire protocol and SQL dialect well enough that `psql`, libpq
drivers, ORMs and `pg_dump` work unchanged, while rethinking the engine underneath: columnar storage is
the default table layout (with a heap opt-out), execution is vectorized, and a pgAdmin-style web UI ships
with the server. It is built with zero third-party runtime crates (`std` only), so the whole product stays
auditable end to end.

> Reference target: PostgreSQL 18.x · License: MIT OR Apache-2.0

## Repository layout

| Path | Contents |
| --- | --- |
| `postgresql/` | The server: Rust crates for storage, WAL, MVCC, the SQL frontend, planner, executor, wire protocol and more, plus `docs/` with ADRs and compatibility notes. |
| `pgadmin/` | The bundled admin UI: a Rust HTTP/JSON backend (`crates/pgadmin_server`) and an Angular signals frontend (`ui/`). |
| `no_rust/` | Stock PostgreSQL 18 reference environment for differential testing and benchmarking. **No Rust source may live here** — CI enforces it. |
| `tmp/` | Gitignored scratch space. `tmp/TODO.md` holds the living project plan. |

## Quickstart

Requires a Rust toolchain; the pin in `rust-toolchain.toml` is picked up automatically by rustup.

```sh
# Build the whole workspace
cargo build --workspace

# Run the test suite
cargo test --workspace

# Lint and format check
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

To bring up the stock PostgreSQL 18 reference database used for differential tests:

```sh
cd no_rust
docker compose up -d
```

Reference scripts under `no_rust/scripts/` cover initialisation, starting/stopping the server, `psql`
access, dataset loading and golden-output capture.

The admin UI runs separately:

```sh
cd pgadmin/ui
npm install
npm start          # Angular dev server, proxies /api to the Rust backend on 127.0.0.1:5051
cargo run -p pgadmin_server   # Rust API backend
```

## Design principles

- **Security first.** Memory-safe Rust, a tiny audited `unsafe` surface (confined to `rusty_sys`), and no
  third-party runtime dependencies to trust.
- **Differential testing against stock PostgreSQL.** Every feature is compared against the reference
  server's results, SQLSTATE errors and `COPY` output. Compatibility is measured, never assumed.
- **No dependencies.** Zero third-party runtime crates: `std` only, with OS access isolated behind
  `rusty_sys`.
- **Columnar by default, heap on request.** New tables use the columnar access method; `USING heap` (or a
  GUC) opts out. The heap engine remains the correctness oracle and the OLTP path.
- **Correctness before speed.** A walking skeleton first, then vectorized execution. Performance claims
  only ship with reproducible benchmarks.

## Status

Early but functional core. The workspace contains the storage engine, WAL and MVCC, the SQL
frontend, planner, vectorized executor, columnar table access method, the wire-protocol server and
client, `psql`, `initdb`, and the admin UI backend. Stock `psql` connects to our server and runs
`SELECT 1`, `version()`, `SHOW` and `SET` through both the simple and extended query protocols.

`no_rust/` holds a stock PostgreSQL 18.7 server and the unmodified pgAdmin 4, used as the differential
oracle and benchmark baseline. APIs, file formats and SQL coverage are still moving; nothing here is
production-ready.

The admin UI is split between `pgadmin/crates/pgadmin_server` (Rust API) and `pgadmin/ui` (Angular
with signals). The roadmap and open work live in `tmp/TODO.md`; architecture decisions are recorded in
`postgresql/docs/adr/`.

## Parity status

`scripts/parity.sh` reports a **functional parity snapshot** vs PostgreSQL 18. It compares the names registered in rusty-postgres' built-in registry with the official PostgreSQL 18 catalog sources checked into `scripts/reference/`, and reports server statement wiring and test-backed coverage.

Current measured result (2026-12-29):

**In plain terms:** rusty-postgres implements **1990 of 2782** PostgreSQL 18 built-in function names (**71.5%**), plus **131** extra registered names (68 of which are PostgreSQL operators — **68 of 74** PG18 operator names, **91.9%**), and handles **94 of 95** SQL statement types modeled by its parser (**98.9%**).

| Area | rusty-postgres | PostgreSQL 18 reference | Parity |
| --- | ---: | ---: | ---: |
| Built-in functions (`pg_proc` names matched) | 1990 | 2782 distinct `proname` values (3397 entries including overloads) | 71.5% |
| Registered names not in PG18 `pg_proc` | 131 | n/a (operators and aliases) | n/a |
| — operator names matched | 68 | 74 distinct `pg_operator` names | 91.9% |
| SQL statement types handled by server | 94 / 95 | 95 statement types currently modeled in our AST | 98.9% |
| Server end-to-end tests (`#[test]`) | 679 | PostgreSQL-shaped behavior checks (command tags, SQLSTATEs, results) where covered | n/a |
| Utility/DDL command e2e tests | 72 | Command-surface smoke/behavior checks | n/a |

PostgreSQL reference numbers come from the official PostgreSQL 18 catalog sources (`pg_proc.dat` and `pg_operator.dat`, `REL_18_0`); the extracted name lists are checked in under `scripts/reference/`.

Recent parity additions: `GIN` and `BRIN` index access methods (`CREATE INDEX ... USING gin|brin`, persistence, maintenance, planner/executor use), introspection helpers (`pg_config`, `pg_control_*`, `pg_stat_file`, `pg_ls_*dir`, `pg_split_walfile_name`, `pg_walfile_name_offset`, `pg_options_to_table`, `pg_visible_in_snapshot`, `pg_show_all_settings`, `pg_prepared_statement`, `pg_timezone_*`, `aclexplode`, `pg_get_acl`) and views (`pg_config`, `pg_prepared_statements`, `pg_timezone_names`, `pg_timezone_abbrevs`, `pg_cursors`, `pg_hba_file_rules`, `pg_ident_file_mappings`), `SYSTEM_USER`, ACL helpers (`acldefault`, `aclcontains`, `aclinsert`, `aclremove`, `aclitemeq`, `aclitemin`, `aclitemout`), snapshot functions (`txid_current_snapshot`, `pg_current_snapshot`, `txid_snapshot_xmin/xmax/xip`, `pg_snapshot_xmin/xmax/xip`, `txid_status`, `txid_visible_in_snapshot`), `EXPLAIN (FORMAT YAML|XML)`, catalog-backed `has_*_privilege` functions, additional `pg_stat_*`/`pg_statio_*` views, `START TRANSACTION`, `SET TRANSACTION READ ONLY/WRITE` and `SET TRANSACTION ISOLATION LEVEL` applied to the active transaction, `SET ROLE` validation of unknown roles, `SECURITY DEFINER` trigger functions, `ENABLE REPLICA/ALWAYS TRIGGER` with `session_replication_role`, `pg_event_trigger` view, `pg_proc` columns (`prosecdef`, `proleakproof`, `proretset`, `procost`, `prorows`, `proconfig`, `proparallel`), `pg_attribute` columns (`attlen`, `atthasdef`, `attidentity`, `attgenerated`), populated `pg_opclass` and `pg_cast`, `STRICT` / `RETURNS NULL ON NULL INPUT` for user SQL and PL/pgSQL functions (including SRFs), `SECURITY DEFINER`/`SECURITY INVOKER` for SQL and PL/pgSQL functions and procedures, virtual generated columns (`GENERATED ALWAYS AS (expr) VIRTUAL`, computed on read, `428C9` on explicit writes), columnar-table WAL replay and recovery (`pg_wal/<oid>`, snapshot records), `set_config(name, value, is_local)` applied to the session GUC map, `ALTER DEFAULT PRIVILEGES` (per-role, per-schema defaults applied to new tables/sequences/functions/views), generic named function arguments (`name => value`, `name := value`) for user-defined and common built-in functions, connection-time enforcement of `ALLOW_CONNECTIONS`, database/role `CONNECTION LIMIT`, `NOLOGIN`, and `VALID UNTIL`; `LIKE`/`ILIKE`/`SIMILAR TO`/regex `ANY`/`ALL (ARRAY[...])`, `INSERT ... OVERRIDING SYSTEM VALUE`/`OVERRIDING USER VALUE`, `READ ONLY` transaction enforcement, shared cross-session row-level locking (`FOR UPDATE/SHARE`, `NOWAIT`, `SKIP LOCKED`, `lock_timeout`, wait/retry), event triggers (`ddl_command_start`, `ddl_command_end`, `sql_drop`, `WHEN TAG`, enable/disable/rename, persistence, `TG_EVENT`/`TG_TAG`), `JSON_TABLE` in `FROM`, SQL/JSON constructors (`JSON_OBJECT` colon syntax with NULL/ABSENT ON NULL and UNIQUE KEYS, `JSON_ARRAY(subquery)`, `JSON_OBJECTAGG`, `JSON_ARRAYAGG`), `generate_series` overloads (`int8`, `numeric`, `timestamp`, `timestamptz`), multi-argument `unnest` with NULL padding, `(a,b) OVERLAPS (c,d)` syntax, `substring(... SIMILAR ... ESCAPE ...)` fixes, named `make_interval(... => ...)` arguments, live `pg_cancel_backend`/`pg_terminate_backend`, remaining `ALTER TABLE` actions (`VALIDATE`/`RENAME CONSTRAINT`, `SET/RESET (fillfactor)`, `SET ACCESS METHOD`, `SET LOGGED/UNLOGGED`, `CLUSTER ON`/`SET WITHOUT CLUSTER`, `REPLICA IDENTITY`, `INHERIT`/`NO INHERIT`, `SET STATISTICS`/`STORAGE`/`COMPRESSION`, `ADD/DROP IDENTITY`, `SET/DROP EXPRESSION`), transactional rollback of `ALTER TABLE`, `DROP TABLE`, `CREATE/DROP INDEX` and rewritten storage on `ROLLBACK` and `ROLLBACK TO SAVEPOINT` (file undo journal under `global/rollback/<xid>`), `GRANT/REVOKE ON ALL TABLES/SEQUENCES IN SCHEMA`, `GRANT/REVOKE EXECUTE ON FUNCTION` / `ALL FUNCTIONS IN SCHEMA` with EXECUTE enforcement on user functions/procedures, `GRANT CONNECT/CREATE/TEMP ON DATABASE` with startup `CONNECT` enforcement, `statement_timeout` enforcement and executor cancellation propagation (including interruptible `pg_sleep*`), savepoint rollback of row changes and created relations, default `plpgsql` in `pg_extension`, `CREATE/DROP/ALTER EXTENSION` catalog management and `pg_available_extensions`, qualified relation names in stored view definitions (fixes `pg_dump`/restore with `search_path = ''`), chained updatable views, `INSERT ... ON CONFLICT`/`MERGE` through views, `WITH CHECK OPTION` (`44000`) on views, schema USAGE and column-level privileges (`GRANT/REVOKE ON SCHEMA`, per-column ACLs), bounded engine plan cache for repeated read statements, rollback of relations created in aborted transactions, information_schema views (`table_constraints`, `key_column_usage`, `referential_constraints`, `constraint_column_usage`, `check_constraints`, `routines`, `triggers`, `sequences`, `domains`), server-side file functions (`pg_read_file`, `pg_read_binary_file`, `pg_ls_dir` with data-directory resolution), asynchronous LISTEN/NOTIFY delivery (`NotificationHub`, transaction commit/rollback buffering, `pg_notify`, `pg_listening_channels`), full COPY CSV options (`NULL`, `QUOTE`, `ESCAPE`, `FORCE_QUOTE`, `FORCE_NOT_NULL`, `FORCE_NULL`, `ENCODING`) and `COPY (<DML> RETURNING ...) TO ...`, `ALTER DATABASE/ROLE SET/RESET` defaults applied to new sessions, PL/pgSQL set-returning functions in `FROM` (`RETURNS SETOF`, `RETURNS TABLE`, `RETURN NEXT`, `RETURN QUERY`), whole-row references (`SELECT t`, `t::text`, `(t).a`, `row_to_json(t)`, `to_json(t)`, `to_jsonb(t)`), heap-table WAL enablement and replay on open (crash recovery from `pg_wal/<oid>`), binary COPY protocol format negotiation, built-in trigger functions (`tsvector_update_trigger`, `tsvector_update_trigger_column`, `suppress_redundant_updates_trigger`), autovacuum daemon integration (GUCs, background launcher, `Request::AutoVacuum`, auto-analyze/vacuum driven by server stats), `IS [NOT] JSON [VALUE|ARRAY|OBJECT|SCALAR] [WITH UNIQUE KEYS]` predicates, two-phase commit (`PREPARE TRANSACTION`, `COMMIT PREPARED`, `ROLLBACK PREPARED`, `pg_prepared_xacts`), `pg_statistic` and `pg_stats` views exposing ANALYZE statistics, data-modifying CTEs (`WITH ins AS (INSERT ... RETURNING ...) SELECT ...`), `SELECT ... INTO [TEMP] table`, `COPY (<query>) TO ...`, `DEFAULT` arguments for user-defined functions, `COPY FROM` enforcing foreign keys, row/statement triggers and RLS `WITH CHECK`, session `search_path` applied to relation resolution and creation (`$user`, `pg_temp` precedence), temporary tables `ON COMMIT DROP`/`ON COMMIT DELETE ROWS`, catalog-backed `::regclass` and `to_regclass` for user relations, `RETURNING OLD.*/NEW.*` and `OLD.col`/`NEW.col` for INSERT/UPDATE/DELETE (PostgreSQL 18), `EXPLAIN (FORMAT JSON)` and `EXPLAIN (ANALYZE, FORMAT JSON)`, PostgreSQL `regexp_replace`/`regexp_count`/`regexp_instr`/`regexp_substr` overloads, full aggregate recognition and execution (`bool_and`, `bool_or`, `every`, `bit_and`, `bit_or`, `bit_xor`, `stddev*`, `var*`, `corr`, `covar_*`, strict/unique JSON aggregates, `any_value`, `xmlagg`, `range_agg`, `multirange_agg`, `range_intersect_agg`, JSON object aggregates), `FILTER (WHERE ...)` on window aggregates, table privilege enforcement (`SELECT`/`INSERT`/`UPDATE`/`DELETE`/`TRUNCATE`, `GRANT`/`REVOKE`, role inheritance, `42501`), `pg_class.relpages`/`reltuples` populated by `ANALYZE`/`VACUUM ANALYZE`, `ALTER DOMAIN` (`SET/DROP DEFAULT`, `SET/DROP NOT NULL`, `ADD/DROP CONSTRAINT ... CHECK`, `RENAME CONSTRAINT`, `VALIDATE CONSTRAINT`, `OWNER TO`, `SET SCHEMA`) with dynamic domain enforcement on DML/COPY, `XMLEXISTS(... PASSING [BY VALUE|BY REF] ...)`, DML through auto-updatable views (`INSERT`/`UPDATE`/`DELETE`/`RETURNING`, view `WHERE` folding, column mapping) and `INSTEAD OF INSERT/UPDATE/DELETE` triggers on views, `ALTER TABLE ... ENABLE/DISABLE TRIGGER`, statement-level triggers (`FOR EACH STATEMENT`), `CREATE TRIGGER ... WHEN (...)` evaluation with OLD/NEW, `pg_policies` view, populated `pg_operator` view, row-level security (`ALTER TABLE ... ENABLE/DISABLE/FORCE/NO FORCE ROW LEVEL SECURITY`, permissive/restrictive policies, USING/WITH CHECK for SELECT/INSERT/UPDATE/DELETE, role matching, superuser/owner bypass), composite types (`CREATE TYPE ... AS (...)`, `ROW(...)` storage, `(col).field` access, casts, persistence), `RETURNS TABLE (...)` and `RETURNS SETOF` SQL functions callable from `FROM`, `CALL` procedure arguments, integer bitwise operators (`&`, `|`, `#`, `~`, `<<`, `>>`), `^` exponentiation for integer operands, `bit -> int` casts, date-only `timestamp`/`timestamptz` input, `ANY`/`ALL` arrays and `ROW(...)` comparisons in constant SELECTs, `age(timestamptz)` overloads, bpchar/name regex backend functions, enum comparison functions (`enum_cmp`/`enum_eq`/…), bare type cast functions (`int4(numeric)`, `text(bpchar)`, `date(timestamp)`, `time(timestamp)`, …), `nameconcatoid`, `oidvectortypes`, built-in and user functions exposed in `pg_proc`, `ANALYZE` statistics collected and used by the planner (MCV/ndistinct/range/null/join selectivity), `CREATE TABLE ... (LIKE ... [INCLUDING ...])`, `serial`/`bigserial`/`smallserial` pseudo-types, constraint enforcement for `ALTER TABLE ADD COLUMN ... UNIQUE/PRIMARY KEY/CHECK/REFERENCES`, PL/pgSQL scalar functions, row-level INSERT/UPDATE/DELETE triggers (`RETURNS trigger`, NEW/OLD, BEFORE/AFTER), SRF in SELECT target lists (single/multiple with zip semantics, nested subqueries), XML scalar functions (`xml`, `xmltext`, `xmlcomment`, `xmlconcat2`, `xmlvalidate`, `xmlexists`), remaining type I/O (`reg*` binary I/O, `array_*`, `enum_*`, `domain_*`, `range_*`, `multirange_*`), `regr_*` regression aggregates and `*_to_xml*` table functions, large object functions (`lo_from_bytea`, `lo_get`, `lo_put`, `lo_create`/`lo_creat`, `lo_unlink`, `lo_open`/`lo_close`, `lo_lseek`/`lo_lseek64`, `lo_tell`/`lo_tell64`, `lo_truncate`/`lo_truncate64`, `loread`, `lowrite`, `lo_import`/`lo_export`), `pg_lsn_mi`/`pg_lsn_pli`/`pg_lsn_mii`, explicit `::pg_lsn`/`::regclass`/`::reg*`/range/multirange casts, pg_catalog system views (`pg_tables`, `pg_views`, `pg_matviews`, `pg_indexes`, `pg_roles`, `pg_settings`, `pg_sequences`, plus empty `pg_operator`/`pg_opclass`/`pg_cast`), user-defined SQL functions and `CALL` procedures, `GENERATED ALWAYS AS (expr) STORED` generated columns, `GENERATED ALWAYS/BY DEFAULT AS IDENTITY` columns, `COLLATE` column constraint validation, outer filters over window functions in subqueries/CTEs/views (predicate pushdown stops at `WindowAgg`), aggregate `ORDER BY` and `DISTINCT` for `array_agg`/`string_agg`/`json_agg`/`jsonb_agg`, XML scalar functions (`xml`, `xmltext`, `xmlcomment`, `xmlconcat2`, `xmlvalidate`, `xmlexists`), remaining type I/O (`reg*` binary I/O, `array_in/out/recv/send`, `enum_*`, `domain_*`, `range_*`, `multirange_*`), no-FROM SELECTs with subqueries over tables (`(SELECT count(*) FROM t)`, `EXISTS`, `IN`, `ARRAY(SELECT ...)`), `LATERAL` set-returning functions in `FROM` (`FROM t, LATERAL generate_series(1, t.id)` via `FunctionScan`), session functions and GUCs in engine queries (`current_user`, `current_setting`, `pg_backend_pid`), `IN`/`NOT IN` subquery execution, `MERGE`, `GROUP BY ROLLUP`/`CUBE`/`GROUPING SETS` and `GROUPING()`, foreign key constraints (`REFERENCES`, `FOREIGN KEY`, `CASCADE`/`SET NULL`, `ALTER TABLE ADD/DROP CONSTRAINT`), `bpchar`/`varchar` casts, recursive CTE termination fix, per-row `nextval()`, bpchar/name/bytea `LIKE` functions and `bpchar_pattern_*` comparisons, `textlen`, money division/multiplication, `date_add`/`date_subtract`/interval arithmetic helpers, extra type hash functions (`time_hash`, `timestamp_hash`, `interval_hash`, `uuid_hash`, `pg_lsn_hash`, `jsonb_hash_extended`), oidvector comparisons, `xideqint4`/`xidneqint4`, admin/session functions (`pg_terminate_backend`, `pg_cancel_backend`, `pg_blocking_pids`, `pg_trigger_depth`, stats-reset helpers), 105 `pg_stat_get_*` functions backed by the server statistics snapshot (database, relation, session and function counters), `JSON_EXISTS`/`JSON_VALUE`/`JSON_QUERY` expressions, advisory lock functions (`pg_advisory_lock*`, `pg_try_advisory_lock*`, `pg_advisory_unlock*`), WAL replay pause control (`pg_wal_replay_pause/resume`, `pg_get_wal_replay_pause_state`), remaining reg* type I/O (`regprocedurein/out`, `regoperatorin/out`, `regconfigin/out`, `regdictionaryin/out`, `regcollationin/out`), `pg_export_snapshot()`, `txid_current_if_assigned()`, `inet_client_port()`, `pg_jit_available()`, `pg_numa_available()`, `pg_relation_is_publishable()`, `pg_get_function_sqlbody()`, `pg_get_partition_constraintdef()`, `brin_summarize_range()`, PostgreSQL hash functions with a faithful `hash_bytes` port (`hashint4`, `hashtext`, `hashbytea`, `hash_numeric`, `hash_array`, `hash_range`, `*extended` variants), range and multirange function names (`range_eq`, `range_contains`, `range_overlaps`, `range_union`, `multirange_*`, `elem_contained_by_range`, `range_intersect_agg`), PostgreSQL arithmetic/bitwise/numeric/float operator function names (`int24pl`, `float48pl`, `int4and`, `int8shl`, `int4abs`, `numeric_sqrt`, `int4larger`, `int4_mul_cash`, …), comparison/ordering/concatenation function names across bool/bit/varbit/text/bpchar/name/char/bytea/date/time/timetz/timestamp/timestamptz/interval/oid/tid/xid/xid8/pg_lsn/macaddr/cash/tsvector/tsquery including mixed date/timestamp pairs, geometry backend names (`point_*`, `box_*`, `circle_*`, `line_*`, `lseg_*`, `path_*`, `poly_*`), PostgreSQL type text I/O functions (`boolin`/`boolout`, `int4in`/`int4out`, `numeric_in`/`numeric_out`, `timestamp_in`/`timestamp_out`, typmodin/out, 53 type pairs), type binary `*recv`/`*send` functions (53 pairs), PostgreSQL operator names (`~~`, `~~*`, `!~~`, `!~~*`, `%`, `^@`, `@@@`, `~<~`, …), `overlaps()`, `similar_escape()`, money helpers (`cashlarger`, `cashsmaller`, `flt4_mul_cash`, `flt8_mul_cash`), `mxid_age`, JSONPath `_tz` aliases, `xpath_exists`, and supported encoding conversions (`utf8_to_koi8r`, `koi8r_to_utf8`, `utf8_to_win`, `win_to_utf8`, `latin2_to_win1250`, …), geometric distance/closest-point/intersection helpers (`dist_*`, `close_*`, `inter_*`, `on_*`, `bound_box`, `slope`), `bit_xor` and strict/unique JSON aggregates (`json_agg_strict`, `json_object_agg_unique_strict`), `ts_filter`/`ts_stat`, `to_regclass`-family and system information functions (`pg_has_role`, `pg_relation_is_updatable`, `pg_notify`, `pg_sleep*`, `current_query`, `getpgusername`, `casefold`, `unicode_version`), `to_number(text, text)`, degree trig (`sind`..`atan2d`, `cot`), `erf`/`erfc`/`gamma`/`lgamma`, `min_scale`/`trim_scale`, `to_bin`/`to_oct`, `crc32`/`crc32c`, `uuidv4`/`uuidv7`/`uuid_extract_timestamp`/`uuid_extract_version`, JSON/JSONB accessors/predicates/mutation/SRF aliases (`json_object_field*`, `jsonb_contains`, `jsonb_delete`, `json_each`, `array_to_json`, `json_object_agg`), window function registry names (`lag`, `lead`, `first_value`, `last_value`, `nth_value`, `ntile`, `percent_rank`, `cume_dist`), extra `has_*_privilege` functions, text search helpers (`querytree`, `ts_rewrite`, `json_to_tsvector`), range/geometry/array helpers (`lower_inf`, `upper_inf`, `npoints`, `array_larger`, `array_smaller`), set-returning functions in `FROM` (`generate_series`, `unnest`, `string_to_table`, `regexp_split_to_table`, `ROWS FROM`, `WITH ORDINALITY`), window function execution, `CASE`/`COALESCE`/`NULLIF`/`GREATEST`/`LEAST`/`IN`/`BETWEEN`/`LIKE`/typed literals/subqueries in constant SELECTs, `nextval`/`currval`/`setval`/`lastval` sequence functions, `CHECK` constraints in `CREATE TABLE` and `ALTER TABLE`, standard math functions, clock/session/hashing functions (SHA-2, UUID, `parse_ident`, `unistr`), privilege checks (`has_*_privilege`), relation/database size helpers, WAL/LSN and relation metadata functions, `CURRENT_DATE`/`CURRENT_TIME`/`CURRENT_TIMESTAMP`/`LOCALTIME`/`LOCALTIMESTAMP` expressions, text search dictionary/configuration/parser/template commands, extension commands, foreign data wrapper/server/user mapping commands, foreign table/import foreign schema commands, operator class/family commands, event trigger, operator, aggregate, transform, conversion, access method.

### What this means

- **This is functional surface parity, not full PostgreSQL equivalence.** A handled statement or passing test means the covered case matches expected PostgreSQL behavior.
- **Function parity is measured by registered name surface.** It does not yet measure full overload/signature, collation, type-coercion, or edge-case compatibility.
- **Extra registered names** (such as syntax operators and compatibility aliases) are shown separately instead of being counted as PostgreSQL matches.
- **Direct comparison is test-backed.** Where we claim behavior, it is backed by e2e tests; gaps remain in catalog completeness, planner/executor semantics, SQLSTATE/detail parity, protocol edge cases, and real-client/pg_dump coverage.

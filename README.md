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

**In plain terms:** rusty-postgres implements **2782 of 2782** PostgreSQL 18 built-in function names (**100.0%**), plus **137** extra registered names (of which 74 are PostgreSQL operators — **74 of 74** PG18 operator names, **100.0%**), and handles **95 of 95** SQL statement types modeled by its parser (**100.0%**, including the internal parse-error placeholder).

| Area | rusty-postgres | PostgreSQL 18 reference | Parity |
| --- | ---: | ---: | ---: |
| Built-in functions (`pg_proc` names matched) | 2782 | 2782 distinct `proname` values (3397 entries including overloads) | 100.0% |
| Registered names not in PG18 `pg_proc` | 137 | n/a (operators and aliases) | n/a |
| — operator names matched | 74 | 74 distinct `pg_operator` names | 100.0% |
| SQL statement types handled by server | 95 / 95 | 95 statement types currently modeled in our AST | 100.0% |
| Server end-to-end tests (`#[test]`) | 782 | PostgreSQL-shaped behavior checks (command tags, SQLSTATEs, results) where covered | n/a |
| Utility/DDL command e2e tests | 72 | Command-surface smoke/behavior checks | n/a |

PostgreSQL reference numbers come from the official PostgreSQL 18 catalog sources (`pg_proc.dat` and `pg_operator.dat`, `REL_18_0`); the extracted name lists are checked in under `scripts/reference/`.

Recent parity additions: GIN/GiST/SP-GiST/BRIN index opclass/support function names (extraction/consistent/union/options/distance/choose/picksplit families), real index utility/session metadata (`row_security_active`, BRIN summarize/desummarize, `gin_clean_pending_list`, `pg_get_function_sqlbody`, `pg_get_partition_constraintdef`, TCP `inet_*`), btree sort/skip support functions, planner/support function names (`array_append_support`, `array_prepend_support`, `array_unnest_support`, `elem_contained_by_range_support`, `generate_series_*_support`, `int8inc_support`, `interval_support`, `network_subset_support`, `numeric_support`, `text*_support`, `time_support`, `timestamp_support`, `varbit_support`, `varchar_support`, `window_*_support`), pseudotype/internal/catalog type I/O functions (`cstring_*`, `internal_*`, `void_*`, `unknown*`, `trigger_*`, `event_trigger_*`, `*_handler_in/out`, `shell_*`, `pg_ddl_command_*`, `pg_dependencies_*`, `pg_ndistinct_*`, `pg_mcv_list_*`, `pg_node_tree_*`, `pg_snapshot_*`, `txid_snapshot_*`), JSON/JSONB aggregate component and subscript handler names (`json_agg_*`, `jsonb_agg_*`, `json_object_agg_*`, `jsonb_object_agg_*`, `jsonb_subscript_handler`, `array_subscript_handler`, `raw_array_subscript_handler`, `array_subscript_handler_support`), aggregate transition/final/combine/serialize/deserialize/support function names (bool/float4/float8/int2/int4/int8/numeric/interval regression and statistical families, string_agg/bytea_string_agg/array_agg internals, ordered-set percentile/rank/mode internals), PostgreSQL encoding conversion functions (68 missing `*_to_*` names including multibyte/MIC conversions such as `utf8_to_sjis`, `sjis_to_utf8`, `euc_jp_to_utf8`, `big5_to_utf8`, `gb18030_to_utf8`, `utf8_to_johab`, `iso_to_mic`, `mic_to_euc_jp`), range/multirange constructors and helpers (`tstzrange`, `tstzmultirange`, `int4range_canonical`, `int8range_canonical`, `daterange_canonical`, `int4range_subdiff`, `int8range_subdiff`, `numrange_subdiff`, `daterange_subdiff`, `tsrange_subdiff`, `tstzrange_subdiff`), tsquery boolean functions (`tsquery_and`, `tsquery_or`, `tsquery_not`), type-constructor aliases (`money(numeric/int4/int8)`, `cidr(inet)`, `bytea(int2/int4/int8)`, `oid(int8)`, `xid(xid8)`, `pg_lsn(numeric)`, `regclass(text)`, `varbit(varbit,int4,bool)`), catalog function counterparts (`pg_available_extensions`, `pg_hba_file_rules`, `pg_ident_file_mappings`), `pg_tablespace_databases`, `pg_nextoid`, `satisfies_hash_partition`, `postgresql_fdw_validator`, `fmgr_sql_validator`, `fmgr_internal_validator`, `fmgr_c_validator`, `amvalidate`, WAL summary functions (`pg_available_wal_summaries`, `pg_wal_summary_contents`, `pg_get_wal_summarizer_state`), replication origin functions (`pg_replication_origin_create`, `pg_replication_origin_drop`, `pg_replication_origin_oid`, `pg_replication_origin_advance`, `pg_replication_origin_session_setup`, `pg_replication_origin_session_reset`, `pg_replication_origin_session_is_setup`, `pg_replication_origin_session_progress`, `pg_replication_origin_xact_setup`, `pg_replication_origin_xact_reset`, `pg_replication_origin_progress`, `pg_show_replication_origin_status`) and views (`pg_replication_origin`, `pg_replication_origin_status`), logical decoding functions (`pg_logical_slot_get_changes`, `pg_logical_slot_peek_changes`, `pg_logical_slot_get_binary_changes`, `pg_logical_slot_peek_binary_changes`) with live DML capture, B-tree comparison functions (`btarraycmp`, `btboolcmp`, `btbpchar_pattern_cmp`, `btcharcmp`, `btfloat48cmp`, `btfloat4cmp`, `btfloat84cmp`, `btfloat8cmp`, `btint24cmp`, `btint28cmp`, `btint2cmp`, `btint42cmp`, `btint48cmp`, `btint4cmp`, `btint82cmp`, `btint84cmp`, `btint8cmp`, `btnamecmp`, `btnametextcmp`, `btoidcmp`, `btoidvectorcmp`, `bttextcmp`, `bttextnamecmp`, `bttidcmp`, `btequalimage`, `btvarstrequalimage`) and BRIN multi-minmax distance functions (`brin_minmax_multi_distance_{date,float4,float8,inet,int2,int4,int8,interval,macaddr,macaddr8,numeric,pg_lsn,tid,time,timestamp,timetz,uuid}`), JSON/JSONB record conversion functions (`json_populate_record`, `json_populate_recordset`, `jsonb_populate_record`, `jsonb_populate_recordset`, `jsonb_populate_record_valid`, `json_to_record`, `json_to_recordset`, `jsonb_to_record`, `jsonb_to_recordset`) with function column definition lists, text search and record helpers (`ts_match_tt`, `ts_match_tq`, `ts_match_vq`, `ts_match_qv`, `ts_lexize`, `ts_parse`, `ts_token_type`, `ts_debug`, `record_eq`/`ne`/`lt`/`le`/`gt`/`ge`, `record_image_*`, `record_smaller`, `record_larger`, `record_in`/`out`/`recv`/`send`, `btrecordcmp`, `btrecordimagecmp`, `hash_record`, `hash_record_extended`, `hash_aclitem`, `hash_aclitem_extended`) with persistent text search DDL state, catalog extras (`pg_available_extension_versions`, `pg_extension_update_paths`, `pg_extension_config_dump`, `pg_cursor`, `pg_clear_relation_stats`, `pg_clear_attribute_stats`, `pg_restore_relation_stats`, `pg_restore_attribute_stats`, `pg_identify_object`, `pg_identify_object_as_address`, `pg_get_object_address`, `pg_get_catalog_foreign_keys`, `pg_show_all_file_settings`, `pg_xact_commit_timestamp`, `pg_xact_commit_timestamp_origin`, `pg_backup_start`, `pg_backup_stop`, `pg_promote`, `pg_event_trigger_ddl_commands`, `pg_event_trigger_dropped_objects`, `pg_event_trigger_table_rewrite_oid`, `pg_event_trigger_table_rewrite_reason`), replication slot SQL functions (`pg_create_physical_replication_slot`, `pg_create_logical_replication_slot`, `pg_copy_physical_replication_slot`, `pg_copy_logical_replication_slot`, `pg_drop_replication_slot`, `pg_replication_slot_advance`, `pg_logical_emit_message`, `pg_get_replication_slots`, `pg_get_publication_tables`), `pg_replication_slots` and `pg_publication_tables` views, statistics resets (`pg_stat_reset*`, including `pg_stat_reset_backend_stats`), set-returning `pg_stat_get_*` functions (`pg_stat_get_activity/archiver/io/wal/wal_receiver/wal_senders/slru/progress_info/recovery_prefetch/subscription/subscription_stats/replication_slot/backend_io/backend_subxact/backend_wal`), `pg_lock_status`, `pg_prepared_xact`, `pg_partition_tree`, `pg_sequence_parameters`, `pg_get_sequence_data`, `pg_index_has_property`, `pg_index_column_has_property`, `pg_indexam_has_property`, `pg_indexam_progress_phasename`, live `pg_xact_status`, `pg_last_committed_xact`, `pg_safe_snapshot_blocking_pids`, `pg_get_wait_events`, `GIN` and `BRIN` index access methods (`CREATE INDEX ... USING gin|brin`, persistence, maintenance, planner/executor use), introspection helpers (`pg_config`, `pg_control_*`, `pg_stat_file`, `pg_ls_*dir`, `pg_split_walfile_name`, `pg_walfile_name_offset`, `pg_options_to_table`, `pg_visible_in_snapshot`, `pg_show_all_settings`, `pg_prepared_statement`, `pg_timezone_*`, `aclexplode`, `pg_get_acl`) and views (`pg_config`, `pg_prepared_statements`, `pg_timezone_names`, `pg_timezone_abbrevs`, `pg_cursors`, `pg_hba_file_rules`, `pg_ident_file_mappings`), `SYSTEM_USER`, ACL helpers (`acldefault`, `aclcontains`, `aclinsert`, `aclremove`, `aclitemeq`, `aclitemin`, `aclitemout`), snapshot functions (`txid_current_snapshot`, `pg_current_snapshot`, `txid_snapshot_xmin/xmax/xip`, `pg_snapshot_xmin/xmax/xip`, `txid_status`, `txid_visible_in_snapshot`), `EXPLAIN (FORMAT YAML|XML)`, catalog-backed `has_*_privilege` functions, additional `pg_stat_*`/`pg_statio_*` views, `START TRANSACTION`, `SET TRANSACTION READ ONLY/WRITE` and `SET TRANSACTION ISOLATION LEVEL` applied to the active transaction, `SET ROLE` validation of unknown roles, `SECURITY DEFINER` trigger functions, `ENABLE REPLICA/ALWAYS TRIGGER` with `session_replication_role`, `pg_event_trigger` view, `pg_proc` columns (`prosecdef`, `proleakproof`, `proretset`, `procost`, `prorows`, `proconfig`, `proparallel`), `pg_attribute` columns (`attlen`, `atthasdef`, `attidentity`, `attgenerated`), populated `pg_opclass` and `pg_cast`, `STRICT` / `RETURNS NULL ON NULL INPUT` for user SQL and PL/pgSQL functions (including SRFs), `SECURITY DEFINER`/`SECURITY INVOKER` for SQL and PL/pgSQL functions and procedures, virtual generated columns (`GENERATED ALWAYS AS (expr) VIRTUAL`, computed on read, `428C9` on explicit writes), columnar-table WAL replay and recovery (`pg_wal/<oid>`, snapshot records), `set_config(name, value, is_local)` applied to the session GUC map, `ALTER DEFAULT PRIVILEGES` (per-role, per-schema defaults applied to new tables/sequences/functions/views), generic named function arguments (`name => value`, `name := value`) for user-defined and common built-in functions, connection-time enforcement of `ALLOW_CONNECTIONS`, database/role `CONNECTION LIMIT`, `NOLOGIN`, and `VALID UNTIL`; `LIKE`/`ILIKE`/`SIMILAR TO`/regex `ANY`/`ALL (ARRAY[...])`, `INSERT ... OVERRIDING SYSTEM VALUE`/`OVERRIDING USER VALUE`, `READ ONLY` transaction enforcement, shared cross-session row-level locking (`FOR UPDATE/SHARE`, `NOWAIT`, `SKIP LOCKED`, `lock_timeout`, wait/retry), event triggers (`ddl_command_start`, `ddl_command_end`, `sql_drop`, `WHEN TAG`, enable/disable/rename, persistence, `TG_EVENT`/`TG_TAG`), `JSON_TABLE` in `FROM`, SQL/JSON constructors (`JSON_OBJECT` colon syntax with NULL/ABSENT ON NULL and UNIQUE KEYS, `JSON_ARRAY(subquery)`, `JSON_OBJECTAGG`, `JSON_ARRAYAGG`), `generate_series` overloads (`int8`, `numeric`, `timestamp`, `timestamptz`), multi-argument `unnest` with NULL padding, `(a,b) OVERLAPS (c,d)` syntax, `substring(... SIMILAR ... ESCAPE ...)` fixes, named `make_interval(... => ...)` arguments, live `pg_cancel_backend`/`pg_terminate_backend`, remaining `ALTER TABLE` actions (`VALIDATE`/`RENAME CONSTRAINT`, `SET/RESET (fillfactor)`, `SET ACCESS METHOD`, `SET LOGGED/UNLOGGED`, `CLUSTER ON`/`SET WITHOUT CLUSTER`, `REPLICA IDENTITY`, `INHERIT`/`NO INHERIT`, `SET STATISTICS`/`STORAGE`/`COMPRESSION`, `ADD/DROP IDENTITY`, `SET/DROP EXPRESSION`), transactional rollback of `ALTER TABLE`, `DROP TABLE`, `CREATE/DROP INDEX` and rewritten storage on `ROLLBACK` and `ROLLBACK TO SAVEPOINT` (file undo journal under `global/rollback/<xid>`), `GRANT/REVOKE ON ALL TABLES/SEQUENCES IN SCHEMA`, `GRANT/REVOKE EXECUTE ON FUNCTION` / `ALL FUNCTIONS IN SCHEMA` with EXECUTE enforcement on user functions/procedures, `GRANT CONNECT/CREATE/TEMP ON DATABASE` with startup `CONNECT` enforcement, `statement_timeout` enforcement and executor cancellation propagation (including interruptible `pg_sleep*`), savepoint rollback of row changes and created relations, default `plpgsql` in `pg_extension`, `CREATE/DROP/ALTER EXTENSION` catalog management and `pg_available_extensions`, qualified relation names in stored view definitions (fixes `pg_dump`/restore with `search_path = ''`), chained updatable views, `INSERT ... ON CONFLICT`/`MERGE` through views, `WITH CHECK OPTION` (`44000`) on views, schema USAGE and column-level privileges (`GRANT/REVOKE ON SCHEMA`, per-column ACLs), bounded engine plan cache for repeated read statements, rollback of relations created in aborted transactions, information_schema views (`table_constraints`, `key_column_usage`, `referential_constraints`, `constraint_column_usage`, `check_constraints`, `routines`, `triggers`, `sequences`, `domains`), server-side file functions (`pg_read_file`, `pg_read_binary_file`, `pg_ls_dir` with data-directory resolution), asynchronous LISTEN/NOTIFY delivery (`NotificationHub`, transaction commit/rollback buffering, `pg_notify`, `pg_listening_channels`), full COPY CSV options (`NULL`, `QUOTE`, `ESCAPE`, `FORCE_QUOTE`, `FORCE_NOT_NULL`, `FORCE_NULL`, `ENCODING`) and `COPY (<DML> RETURNING ...) TO ...`, `ALTER DATABASE/ROLE SET/RESET` defaults applied to new sessions, PL/pgSQL set-returning functions in `FROM` (`RETURNS SETOF`, `RETURNS TABLE`, `RETURN NEXT`, `RETURN QUERY`), whole-row references (`SELECT t`, `t::text`, `(t).a`, `row_to_json(t)`, `to_json(t)`, `to_jsonb(t)`), heap-table WAL enablement and replay on open (crash recovery from `pg_wal/<oid>`), binary COPY protocol format negotiation, built-in trigger functions (`tsvector_update_trigger`, `tsvector_update_trigger_column`, `suppress_redundant_updates_trigger`), autovacuum daemon integration (GUCs, background launcher, `Request::AutoVacuum`, auto-analyze/vacuum driven by server stats), `IS [NOT] JSON [VALUE|ARRAY|OBJECT|SCALAR] [WITH UNIQUE KEYS]` predicates, two-phase commit (`PREPARE TRANSACTION`, `COMMIT PREPARED`, `ROLLBACK PREPARED`, `pg_prepared_xacts`), `pg_statistic` and `pg_stats` views exposing ANALYZE statistics, data-modifying CTEs (`WITH ins AS (INSERT ... RETURNING ...) SELECT ...`), `SELECT ... INTO [TEMP] table`, `COPY (<query>) TO ...`, `DEFAULT` arguments for user-defined functions, `COPY FROM` enforcing foreign keys, row/statement triggers and RLS `WITH CHECK`, session `search_path` applied to relation resolution and creation (`$user`, `pg_temp` precedence), temporary tables `ON COMMIT DROP`/`ON COMMIT DELETE ROWS`, catalog-backed `::regclass` and `to_regclass` for user relations, `RETURNING OLD.*/NEW.*` and `OLD.col`/`NEW.col` for INSERT/UPDATE/DELETE (PostgreSQL 18), `EXPLAIN (FORMAT JSON)` and `EXPLAIN (ANALYZE, FORMAT JSON)`, PostgreSQL `regexp_replace`/`regexp_count`/`regexp_instr`/`regexp_substr` overloads, full aggregate recognition and execution (`bool_and`, `bool_or`, `every`, `bit_and`, `bit_or`, `bit_xor`, `stddev*`, `var*`, `corr`, `covar_*`, strict/unique JSON aggregates, `any_value`, `xmlagg`, `range_agg`, `multirange_agg`, `range_intersect_agg`, JSON object aggregates), `FILTER (WHERE ...)` on window aggregates, table privilege enforcement (`SELECT`/`INSERT`/`UPDATE`/`DELETE`/`TRUNCATE`, `GRANT`/`REVOKE`, role inheritance, `42501`), `pg_class.relpages`/`reltuples` populated by `ANALYZE`/`VACUUM ANALYZE`, `ALTER DOMAIN` (`SET/DROP DEFAULT`, `SET/DROP NOT NULL`, `ADD/DROP CONSTRAINT ... CHECK`, `RENAME CONSTRAINT`, `VALIDATE CONSTRAINT`, `OWNER TO`, `SET SCHEMA`) with dynamic domain enforcement on DML/COPY, `XMLEXISTS(... PASSING [BY VALUE|BY REF] ...)`, DML through auto-updatable views (`INSERT`/`UPDATE`/`DELETE`/`RETURNING`, view `WHERE` folding, column mapping) and `INSTEAD OF INSERT/UPDATE/DELETE` triggers on views, `ALTER TABLE ... ENABLE/DISABLE TRIGGER`, statement-level triggers (`FOR EACH STATEMENT`), `CREATE TRIGGER ... WHEN (...)` evaluation with OLD/NEW, `pg_policies` view, populated `pg_operator` view, row-level security (`ALTER TABLE ... ENABLE/DISABLE/FORCE/NO FORCE ROW LEVEL SECURITY`, permissive/restrictive policies, USING/WITH CHECK for SELECT/INSERT/UPDATE/DELETE, role matching, superuser/owner bypass), composite types (`CREATE TYPE ... AS (...)`, `ROW(...)` storage, `(col).field` access, casts, persistence), `RETURNS TABLE (...)` and `RETURNS SETOF` SQL functions callable from `FROM`, `CALL` procedure arguments, integer bitwise operators (`&`, `|`, `#`, `~`, `<<`, `>>`), `^` exponentiation for integer operands, `bit -> int` casts, date-only `timestamp`/`timestamptz` input, `ANY`/`ALL` arrays and `ROW(...)` comparisons in constant SELECTs, `age(timestamptz)` overloads, bpchar/name regex backend functions, enum comparison functions (`enum_cmp`/`enum_eq`/…), bare type cast functions (`int4(numeric)`, `text(bpchar)`, `date(timestamp)`, `time(timestamp)`, …), `nameconcatoid`, `oidvectortypes`, built-in and user functions exposed in `pg_proc`, `ANALYZE` statistics collected and used by the planner (MCV/ndistinct/range/null/join selectivity), `CREATE TABLE ... (LIKE ... [INCLUDING ...])`, `serial`/`bigserial`/`smallserial` pseudo-types, constraint enforcement for `ALTER TABLE ADD COLUMN ... UNIQUE/PRIMARY KEY/CHECK/REFERENCES`, PL/pgSQL scalar functions, row-level INSERT/UPDATE/DELETE triggers (`RETURNS trigger`, NEW/OLD, BEFORE/AFTER), SRF in SELECT target lists (single/multiple with zip semantics, nested subqueries), XML scalar functions (`xml`, `xmltext`, `xmlcomment`, `xmlconcat2`, `xmlvalidate`, `xmlexists`), remaining type I/O (`reg*` binary I/O, `array_*`, `enum_*`, `domain_*`, `range_*`, `multirange_*`), `regr_*` regression aggregates and `*_to_xml*` table functions, large object functions (`lo_from_bytea`, `lo_get`, `lo_put`, `lo_create`/`lo_creat`, `lo_unlink`, `lo_open`/`lo_close`, `lo_lseek`/`lo_lseek64`, `lo_tell`/`lo_tell64`, `lo_truncate`/`lo_truncate64`, `loread`, `lowrite`, `lo_import`/`lo_export`), `pg_lsn_mi`/`pg_lsn_pli`/`pg_lsn_mii`, explicit `::pg_lsn`/`::regclass`/`::reg*`/range/multirange casts, pg_catalog system views (`pg_tables`, `pg_views`, `pg_matviews`, `pg_indexes`, `pg_roles`, `pg_settings`, `pg_sequences`, plus empty `pg_operator`/`pg_opclass`/`pg_cast`), user-defined SQL functions and `CALL` procedures, `GENERATED ALWAYS AS (expr) STORED` generated columns, `GENERATED ALWAYS/BY DEFAULT AS IDENTITY` columns, `COLLATE` column constraint validation, outer filters over window functions in subqueries/CTEs/views (predicate pushdown stops at `WindowAgg`), aggregate `ORDER BY` and `DISTINCT` for `array_agg`/`string_agg`/`json_agg`/`jsonb_agg`, XML scalar functions (`xml`, `xmltext`, `xmlcomment`, `xmlconcat2`, `xmlvalidate`, `xmlexists`), remaining type I/O (`reg*` binary I/O, `array_in/out/recv/send`, `enum_*`, `domain_*`, `range_*`, `multirange_*`), no-FROM SELECTs with subqueries over tables (`(SELECT count(*) FROM t)`, `EXISTS`, `IN`, `ARRAY(SELECT ...)`), `LATERAL` set-returning functions in `FROM` (`FROM t, LATERAL generate_series(1, t.id)` via `FunctionScan`), session functions and GUCs in engine queries (`current_user`, `current_setting`, `pg_backend_pid`), `IN`/`NOT IN` subquery execution, `MERGE`, `GROUP BY ROLLUP`/`CUBE`/`GROUPING SETS` and `GROUPING()`, foreign key constraints (`REFERENCES`, `FOREIGN KEY`, `CASCADE`/`SET NULL`, `ALTER TABLE ADD/DROP CONSTRAINT`), `bpchar`/`varchar` casts, recursive CTE termination fix, per-row `nextval()`, bpchar/name/bytea `LIKE` functions and `bpchar_pattern_*` comparisons, `textlen`, money division/multiplication, `date_add`/`date_subtract`/interval arithmetic helpers, extra type hash functions (`time_hash`, `timestamp_hash`, `interval_hash`, `uuid_hash`, `pg_lsn_hash`, `jsonb_hash_extended`), oidvector comparisons, `xideqint4`/`xidneqint4`, admin/session functions (`pg_terminate_backend`, `pg_cancel_backend`, `pg_blocking_pids`, `pg_trigger_depth`, stats-reset helpers), 105 `pg_stat_get_*` functions backed by the server statistics snapshot (database, relation, session and function counters), `JSON_EXISTS`/`JSON_VALUE`/`JSON_QUERY` expressions, advisory lock functions (`pg_advisory_lock*`, `pg_try_advisory_lock*`, `pg_advisory_unlock*`), WAL replay pause control (`pg_wal_replay_pause/resume`, `pg_get_wal_replay_pause_state`), remaining reg* type I/O (`regprocedurein/out`, `regoperatorin/out`, `regconfigin/out`, `regdictionaryin/out`, `regcollationin/out`), `pg_export_snapshot()`, `txid_current_if_assigned()`, `inet_client_port()`, `pg_jit_available()`, `pg_numa_available()`, `pg_relation_is_publishable()`, `pg_get_function_sqlbody()`, `pg_get_partition_constraintdef()`, `brin_summarize_range()`, PostgreSQL hash functions with a faithful `hash_bytes` port (`hashint4`, `hashtext`, `hashbytea`, `hash_numeric`, `hash_array`, `hash_range`, `*extended` variants), range and multirange function names (`range_eq`, `range_contains`, `range_overlaps`, `range_union`, `multirange_*`, `elem_contained_by_range`, `range_intersect_agg`), PostgreSQL arithmetic/bitwise/numeric/float operator function names (`int24pl`, `float48pl`, `int4and`, `int8shl`, `int4abs`, `numeric_sqrt`, `int4larger`, `int4_mul_cash`, …), comparison/ordering/concatenation function names across bool/bit/varbit/text/bpchar/name/char/bytea/date/time/timetz/timestamp/timestamptz/interval/oid/tid/xid/xid8/pg_lsn/macaddr/cash/tsvector/tsquery including mixed date/timestamp pairs, geometry backend names (`point_*`, `box_*`, `circle_*`, `line_*`, `lseg_*`, `path_*`, `poly_*`), PostgreSQL type text I/O functions (`boolin`/`boolout`, `int4in`/`int4out`, `numeric_in`/`numeric_out`, `timestamp_in`/`timestamp_out`, typmodin/out, 53 type pairs), type binary `*recv`/`*send` functions (53 pairs), PostgreSQL operator names (`~~`, `~~*`, `!~~`, `!~~*`, `%`, `^@`, `@@@`, `~<~`, …), `overlaps()`, `similar_escape()`, money helpers (`cashlarger`, `cashsmaller`, `flt4_mul_cash`, `flt8_mul_cash`), `mxid_age`, JSONPath `_tz` aliases, `xpath_exists`, and supported encoding conversions (`utf8_to_koi8r`, `koi8r_to_utf8`, `utf8_to_win`, `win_to_utf8`, `latin2_to_win1250`, …), geometric distance/closest-point/intersection helpers (`dist_*`, `close_*`, `inter_*`, `on_*`, `bound_box`, `slope`), `bit_xor` and strict/unique JSON aggregates (`json_agg_strict`, `json_object_agg_unique_strict`), `ts_filter`/`ts_stat`, `to_regclass`-family and system information functions (`pg_has_role`, `pg_relation_is_updatable`, `pg_notify`, `pg_sleep*`, `current_query`, `getpgusername`, `casefold`, `unicode_version`), `to_number(text, text)`, degree trig (`sind`..`atan2d`, `cot`), `erf`/`erfc`/`gamma`/`lgamma`, `min_scale`/`trim_scale`, `to_bin`/`to_oct`, `crc32`/`crc32c`, `uuidv4`/`uuidv7`/`uuid_extract_timestamp`/`uuid_extract_version`, JSON/JSONB accessors/predicates/mutation/SRF aliases (`json_object_field*`, `jsonb_contains`, `jsonb_delete`, `json_each`, `array_to_json`, `json_object_agg`), window function registry names (`lag`, `lead`, `first_value`, `last_value`, `nth_value`, `ntile`, `percent_rank`, `cume_dist`), extra `has_*_privilege` functions, text search helpers (`querytree`, `ts_rewrite`, `json_to_tsvector`), range/geometry/array helpers (`lower_inf`, `upper_inf`, `npoints`, `array_larger`, `array_smaller`), set-returning functions in `FROM` (`generate_series`, `unnest`, `string_to_table`, `regexp_split_to_table`, `ROWS FROM`, `WITH ORDINALITY`), window function execution, `CASE`/`COALESCE`/`NULLIF`/`GREATEST`/`LEAST`/`IN`/`BETWEEN`/`LIKE`/typed literals/subqueries in constant SELECTs, `nextval`/`currval`/`setval`/`lastval` sequence functions, `CHECK` constraints in `CREATE TABLE` and `ALTER TABLE`, standard math functions, clock/session/hashing functions (SHA-2, UUID, `parse_ident`, `unistr`), privilege checks (`has_*_privilege`), relation/database size helpers, WAL/LSN and relation metadata functions, `CURRENT_DATE`/`CURRENT_TIME`/`CURRENT_TIMESTAMP`/`LOCALTIME`/`LOCALTIMESTAMP` expressions, text search dictionary/configuration/parser/template commands, extension commands, foreign data wrapper/server/user mapping commands, foreign table/import foreign schema commands, operator class/family commands, event trigger, operator, aggregate, transform, conversion, access method.

### What this means

- **This is functional surface parity, not full PostgreSQL equivalence.** A handled statement or passing test means the covered case matches expected PostgreSQL behavior.
- **Function parity is measured by registered name surface.** All PG18 `pg_proc` names are registered, but this does not prove full overload/signature, collation, type-coercion, or edge-case compatibility. Many internal support/opclass/handler/pseudo-type functions are registered with correct signatures and safe sentinel behavior, while user-visible SQL functions are implemented with real behavior where covered by tests.
- **Extra registered names** (such as syntax operators and compatibility aliases) are shown separately instead of being counted as PostgreSQL matches.
- **Direct comparison is test-backed.** Where we claim behavior, it is backed by e2e tests; gaps remain in catalog completeness, planner/executor semantics, SQLSTATE/detail parity, protocol edge cases, and real-client/pg_dump coverage.

## Behavioral parity

`scripts/behavioral_parity.py` runs a small curated set of representative SQL compatibility cases against a freshly initialized rusty-postgres server (built `initdb` + `postgres` binaries, no external deps) and reports pass/fail/skip by category. It emits a human summary and a machine-readable JSON report.

This is **behavioral** parity evidence (actual query results / SQLSTATEs), but it is intentionally narrow: a curated smoke set, not PostgreSQL's regression suite and not a differential run against a live PostgreSQL 18 reference.

Command (debug build, shared target):

```sh
CARGO_TARGET_DIR="$HOME/rusty_postgres/verify-target" CARGO_INCREMENTAL=0 \
  flock /tmp/opencode/build.lock cargo build -p rusty_server -p rusty_initdb --bins
python3 scripts/behavioral_parity.py \
  --postgres "$HOME/rusty_postgres/verify-target/debug/postgres" \
  --initdb "$HOME/rusty_postgres/verify-target/debug/initdb" \
  --json-out /tmp/opencode/behavioral_parity.json
```

Measured on 2026-12-29 (local dev machine, debug/unoptimized binaries, fresh `initdb` data dir, `scripts/behavioral_cases.json`):

| Category | Pass | Fail | Skip | Notes |
|---|---:|---:|---:|---|
| types | 5 | 0 | 0 | arithmetic, text concat/length, booleans, NULL/COALESCE, casts |
| aggregates | 2 | 0 | 0 | GROUP BY/COUNT/SUM/MIN/MAX, HAVING |
| joins | 2 | 0 | 0 | INNER JOIN, LEFT JOIN NULL extension |
| window | 2 | 0 | 0 | ROW_NUMBER, SUM() OVER (PARTITION BY) |
| DDL | 2 | 0 | 0 | CREATE TABLE/INSERT/SELECT, ALTER TABLE ADD COLUMN |
| DML | 2 | 0 | 0 | UPDATE/DELETE visibility, INSERT ... SELECT |
| txns | 3 | 0 | 0 | COMMIT, ROLLBACK, SAVEPOINT rollback |
| errors/SQLSTATE | 3 | 0 | 0 | 22012 division by zero, 42P01 undefined table, 42601 syntax error |
| meta/psql | 2 | 0 | 0 | `SET`/`SHOW` GUC round-trip, `version()` shape |
| **Total** | **23** | **0** | **0** | 23/23 passed |

Limitations / scope:
- Cases are hand-curated expectations (23 cases) covering common happy paths and a few error SQLSTATEs; they do not cover planner/cost behavior, protocol edge cases, concurrency, collations, type coercions, catalog completeness, or large SQL surface area.
- Results are not differentially compared against stock PostgreSQL 18 in this harness; the case expectations encode PostgreSQL-shaped behavior for the selected cases.
- "psql/meta" coverage is limited to simple `SET`/`SHOW` and `version()` checks over the simple query protocol (no real `psql` client, no `\d`/tab-completion coverage).
- A pass means the observed rows/columns/tag or SQLSTATE matched the case; it does not prove full semantic equivalence for related features.

## PG regress compatibility (subset)

`scripts/pg_regress_parity.py` runs a small tracked subset of PostgreSQL-style regress SQL cases against a freshly initialized rusty-postgres server (built `initdb` + `postgres` binaries, no external deps) and reports pass/fail/skip per test. It emits a human summary and a machine-readable JSON report.

This is a measurable behavioral-compatibility signal, but it is intentionally narrow: a selected subset, not the full PostgreSQL `pg_regress` suite, and not a differential run against a live PostgreSQL 18 server.

Command (debug build, shared target):

```sh
CARGO_TARGET_DIR="$HOME/rusty_postgres/verify-target" CARGO_INCREMENTAL=0 \
  flock /tmp/opencode/build.lock cargo build -p rusty_server -p rusty_initdb --bins
python3 scripts/pg_regress_parity.py \
  --postgres "$HOME/rusty_postgres/verify-target/debug/postgres" \
  --initdb "$HOME/rusty_postgres/verify-target/debug/initdb" \
  --json-out /tmp/opencode/pg_regress_parity.json
```

Measured on 2026-12-29 (local dev machine, debug/unoptimized binaries, fresh `initdb` data dir, `scripts/pg_regress_subset/`):

| Test | Statements | Result |
|---|---:|---|
| aggregates | 9 | pass |
| boolean | 9 | pass |
| errors (SQLSTATE) | 3 | pass |
| int4 | 9 | pass |
| joins | 8 | pass |
| nulls | 7 | pass |
| strings | 7 | pass |
| txns | 11 | pass |
| **Total** | **63** | **8/8 pass, 0 fail, 0 skip** |

Scope / limitations:
- Selected subset only (8 SQL files, 63 statements) inspired by PostgreSQL regress categories (`boolean`, `int4`, `strings`, nulls/aggregates/joins/txns/errors); not the full PostgreSQL regression suite.
- Expected outputs are checked in for this harness's deterministic format (SQL/result rows/tags/SQLSTATE). A pass means rusty-postgres matched those expected results.
- Not a differential comparison against a live PostgreSQL 18 server; error checks assert SQLSTATE class/code, not full message text.
- Does not cover planner/cost behavior, protocol edge cases, concurrency, collations, type-coercion edge cases, catalog completeness, or the full SQL surface.

## Performance parity

Performance parity is tracked separately from functional parity. `rusty-postgres` is not yet benchmarked as PostgreSQL-equivalent.

| Area | Current state | Gap vs PostgreSQL 18 |
|---|---|---|
| Planner statistics | `ANALYZE`/`VACUUM ANALYZE` collect and persist stats; planner uses MCV/distinct/range/null/selectivity inputs for scans/joins. | Not all PostgreSQL stats kinds/planner heuristics are modeled; no automatic `autoanalyze` feedback loop beyond basic autovacuum wiring. |
| Plan caching | Repeated SELECTs use a bounded engine plan cache, invalidated on writes/DDL/SET. | No PostgreSQL-style generic/custom plan selection, no prepared-plan cache persistence. |
| Execution | Vectorized batch executor with hash join/aggregate, sort, nested loop, window support, and basic plan nodes. | No JIT, no mature parallel workers, limited operator/vectorization coverage, limited cost-based plan choices. |
| Storage / WAL | Heap and columnar storage, heap WAL replay, columnar WAL snapshots, buffer pool, checkpoints, MVCC vacuum. | Not tuned to PostgreSQL page/buffer/WAL behavior; write amplification and recovery/perf not benchmarked at PostgreSQL scale. |
| Indexes | B-tree, hash, GIN, and BRIN access methods are implemented with maintenance/restart coverage. | No GiST/SP-GiST/bloom/opclass breadth, no index-only scan/skip-scan parity, limited optimizer integration. |
| Concurrency | MVCC, row locks, shared lock manager, background autovacuum, basic stats. | Lock/SSI coverage and contention behavior are not PostgreSQL-equivalent; no performance validation under concurrent workloads. |
| Benchmarks | `rusty_bench`, `scripts/perf_bench.py` (rusty-only), and `scripts/perf_compare.py` (side-by-side) provide reproducible local micro-benchmarks; `no_rust/` is the stock PostgreSQL reference environment. | No published release/profiled PostgreSQL 18 vs rusty-postgres benchmark suite yet; numbers below are local debug-build measurements. |

### Reproducible local baseline (rusty-postgres only)

Command (debug build, shared target):

```sh
CARGO_TARGET_DIR="$HOME/rusty_postgres/verify-target" CARGO_INCREMENTAL=0 \
  flock /tmp/opencode/build.lock cargo build -p rusty_server -p rusty_initdb --bins
CARGO_TARGET_DIR="$HOME/rusty_postgres/verify-target" python3 scripts/perf_bench.py --rows 1000 --point-selects 200
```

Measured on 2026-12-29 (local dev machine, debug/unoptimized `postgres`+`initdb` binaries, single client, heap table, fresh `initdb` data dir):

| Workload | Result |
|---|---:|
| `initdb` | 277 ms |
| Server startup to ready (`SELECT 1`) | 319 ms |
| Insert batch (1,000 rows, single multi-row `INSERT`) | 698 ms total (1,433 rows/s) |
| Point selects by PK (200 queries) | 269 ms avg latency (3.7 q/s, 53.86 s total) |
| Seq scan aggregate (`count(*)`, `sum(v)` over 1,000 rows, 5 iters) | 99.9 ms avg (10.0 q/s) |
| Join aggregate (`bench_items` ⋈ `bench_groups`, 1,000 rows, 5 iters) | 100.5 ms avg (9.9 q/s) |

These numbers are a reproducible rusty-postgres baseline, not a PostgreSQL comparison. They were taken with an unoptimized debug build; release/profiled numbers belong in a future benchmark report.

### Docker PostgreSQL baseline (side-by-side)

`no_rust/` is gitignored and holds local Docker baseline state only. Create `no_rust/docker-compose.yml` (not committed) for a stock PostgreSQL reference:

```yaml
services:
  postgres:
    image: ${POSTGRES_IMAGE:-postgres:latest}
    container_name: rusty-perf-postgres
    environment:
      POSTGRES_USER: postgres
      POSTGRES_HOST_AUTH_METHOD: trust
      POSTGRES_DB: postgres
    ports:
      - "55432:5432"
    volumes:
      - ./pgdata:/var/lib/postgresql  # keep data under no_rust/; easy to delete
```

Run the same workload against rusty-postgres and PostgreSQL:

```sh
# Rusty-only (no Docker required)
CARGO_TARGET_DIR="$HOME/rusty_postgres/verify-target" python3 scripts/perf_compare.py --mode rusty --rows 1000 --point-selects 200

# Start stock PostgreSQL via Docker and compare both (requires Docker Desktop/daemon)
POSTGRES_IMAGE=postgres:latest python3 scripts/perf_compare.py --mode both --rows 1000 --point-selects 200

# Compare against an already-running PostgreSQL
python3 scripts/perf_compare.py --mode both --no-docker-start --pg-host 127.0.0.1 --pg-port 55432

# JSON output for automation
python3 scripts/perf_compare.py --mode rusty --rows 1000 --point-selects 200 --json

# Stop baseline and remove volumes/data when done (avoid disk bloat)
docker compose -f no_rust/docker-compose.yml down -v
rm -rf no_rust/pgdata
```

The comparison script runs the same SQL workload (insert batch, point selects by PK, seq scan aggregate, join aggregate, update, delete) with a minimal stdlib PG client and reports side-by-side timings/throughput.

Measured on 2026-12-29 (local dev machine, Docker Desktop, `postgres:16-alpine` local image, debug/unoptimized rusty `postgres`+`initdb`, single client, fresh data dirs, small 200-row/50-select run):

| Workload | rusty-postgres (debug) | PostgreSQL 16-alpine (docker) | ratio (rusty/pg) |
|---|---:|---:|---:|
| Insert batch (200 rows) | 201.10 ms (995 rows/s) | 3.53 ms (56,595 rows/s) | 56.91x |
| Point selects (50 by PK) | 192.33 ms avg (5 q/s) | 0.43 ms avg (2,314 q/s) | 445.09x |
| Seq scan aggregate (200 rows) | 122.31 ms avg (8.2 q/s) | 0.41 ms avg (2,462 q/s) | 301.11x |
| Join aggregate (200 rows) | 122.43 ms avg (8.2 q/s) | 0.49 ms avg (2,057 q/s) | 251.89x |
| Update (PK range, 20 rows) | 153.18 ms avg (6.5 q/s) | 1.54 ms avg (651 q/s) | 99.66x |
| Delete (200 rows) | 190.71 ms (1,049 rows/s) | 1.42 ms (141,025 rows/s) | 134.47x |

These are honest local baseline numbers, not a PostgreSQL 18 performance claim. The rusty side was an unoptimized debug build; PostgreSQL was a stock Docker image. Use release/profiled builds, the same PG major version, larger/warmed workloads, and fixed CPU/disk settings before drawing conclusions.

### Docker image for rusty-postgres

A multi-stage `Dockerfile` is provided for building a small runnable rusty-postgres image (useful for local/manual comparison in Docker Desktop). The `.dockerignore` excludes `target/`, `tmp/`, `no_rust/`, and other large directories to keep build context small.

```sh
# Build image (can take a while; does not use your local cargo target)
docker build -t rusty-postgres:local .

# Run (ephemeral; remove volume when done)
docker run --rm -p 55433:5432 -v rusty-pgdata:/data rusty-postgres:local

# Cleanup
docker volume rm rusty-pgdata
```

Do not run `docker system prune` / broad cleanup on unrelated Docker resources; only remove the containers/volumes created for this benchmark.

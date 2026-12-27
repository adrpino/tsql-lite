# tsql-lite Compatibility Matrix

High-level status scoreboard as of **`v0.3.75`**.

## Legend

- `✅` Supported (SQL Server-compatible behavior)
- `🟡` Partial subset (works for common workloads; known gaps noted)
- `❌` Unsupported or out of scope

## Deep References & Verification

- Function-by-function inventory (auto-verified): [`docs/tsql-function-parity.md`](tsql-function-parity.md)
- SQL Server error codes (`DbError::number()`): [`docs/error-parity.md`](error-parity.md)
- Live SQL Server differential suite: `./scripts/test-compat.sh`
- `.NET` (`Microsoft.Data.SqlClient`, Dapper, EF Core 8): `./scripts/test-drivers.sh`
- Java `mssql-jdbc` 12.x (`tls`, `strict`, `plain`, `DatabaseMetaData`): `./scripts/test-jdbc.sh` · CI: `.github/workflows/jdbc-compat.yml`
- Windows ODBC Driver 17 / 18 (`TLS`, `MARS`, `GetSchema`): `./scripts/test-windows-odbc.sh` · CI: `.github/workflows/windows-odbc.yml`
- Node (`tedious`), Go (`go-mssqldb`), Python (`pyodbc` + SQLAlchemy on Linux ODBC 18): `./scripts/test-polyglot.sh` · CI: `.github/workflows/polyglot-compat.yml`
- Migration torture suites (Alembic + SQLAlchemy 2.x, Flyway 10 CLI, EF Core 8, `--init-sql`/env vars): `./scripts/test-torture.sh` · CI: `.github/workflows/torture-migrations.yml`

---

## Drivers & Wire Protocol

| Area | Status | Notes |
| --- | :---: | --- |
| `.NET` `Microsoft.Data.SqlClient` / Dapper / EF Core 8 | `✅` | Automated via `./scripts/test-drivers.sh` (19/19 checks) |
| Windows ODBC Driver 17 / 18 | `✅` | CI: `windows-odbc.yml` (TLS, no-TLS, MARS, `GetSchema`) |
| Java `mssql-jdbc` 12.x | `✅` | CI: `jdbc-compat.yml` (54/54 across `tls`, `strict`, `plain`, `DatabaseMetaData`) |
| `sqlcmd` / `tiberius` (Rust) | `✅` | Exercised by CI and server integration tests |
| Node `tedious` 18.x | `✅` | CI: `polyglot-compat.yml` (14/14: TLS 7.x, plain, `OUTPUT` RPC, 40 KB LOB, catalog procs) |
| Go `go-mssqldb` 1.8.x | `✅` | CI: `polyglot-compat.yml` (21/21: TLS 7.x, TDS 8.0 strict, plain, `ATTENTION` cancel) |
| Python `pyodbc` + SQLAlchemy (Linux ODBC 18) | `✅` | CI: `polyglot-compat.yml` (21/21: TLS 7.x, TDS 8.0 strict, plain, ODBC catalog, `inspect()`) |
| TDS 7.2 / 7.3 / 7.4 login & batches | `✅` | `LOGINACK` echoes negotiated client version; rejects packets `< 8` bytes |
| TDS 8.0 (`Encrypt=Strict`) | `✅` | Raw TLS-first (`0x16`), TLS 1.3/1.2 + ALPN `tds/8.0` |
| TDS 7.x TLS (`0x12`-wrapped) | `✅` | TLS 1.2 (avoids Java 17 `bad_record_mac`); TLS 1.0/1.1 unsupported |
| Legacy `SQLSRV32.dll` (TDS 7.1) | `❌` | Out of scope; SNAC 10.0 requires `--no-tls` |
| MARS (`SMP 0x53`) | `🟡` | Atomic TLS framing works; concurrent execution & MARS `ATTENTION` pending |
| Transaction Manager (`0x0E`) & `SqlBulkCopy` | `✅` | Full bulk load and pooled connection reset (`STATUS_RESET`) |
| `ATTENTION` cancellation (non-MARS) | `✅` | Interrupts active query and emits `DONE_ATTN` |
| Named stored-proc RPC & prepared statements | `✅` | `sp_executesql`, `sp_prepare`/`sp_prepexec`/`sp_execute`/`sp_unprepare`, `OUTPUT`, TVPs, PLP `MAX`/XML |
| Cursor RPCs | `✅` | `sp_cursoropen`/`prepare`/`execute`/`prepexec`/`fetch`/`option`/`close`/`unprepare` |
| Catalog procs & RPCs | `✅` | `sp_tables` (5-col), `sp_columns_100` (29-col, tables & views), `sp_pkeys`, `sp_fkeys`, `sp_statistics_100`, `sp_stored_procedures`, `sp_sproc_columns_100` (28-col), `sp_datatype_info_100` (37-row), `sp_table_privileges`, `sp_column_privileges` — works in T-SQL batches (`INSERT INTO @t EXEC`), `sp_executesql`, and direct TDS RPCs |
| SQL authentication | `🟡` | Single CLI `--user`/`--password` pair; multi-login auth not yet wired |
| Windows / Integrated Auth (SSPI) | `❌` | Out of scope |

---

## T-SQL Language Surface

| Area | Status | Notes |
| --- | :---: | --- |
| DDL (`TABLE`, `DATABASE`, `SCHEMA`, `INDEX`, `VIEW`, `FUNCTION`, `TRIGGER`, `SEQUENCE`, `TYPE`) | `🟡` | Includes `CREATE OR ALTER`, `AS CLONE OF`/`SNAPSHOT OF`, `ALTER SCHEMA ... TRANSFER`, filtered/unique indexes, temporal tables (`PERIOD FOR SYSTEM_TIME`), scalar/table UDTs, `WITH CHECK OPTION`; no physical clustered B-tree layout |
| DML (`SELECT`/`INSERT`/`UPDATE`/`DELETE`) | `✅` | Includes `OUTPUT`/`OUTPUT INTO`, updatable CTEs & views (`WITH CHECK OPTION`, error `550`), `TOP PERCENT`/`WITH TIES`, `SELECT INTO`, `APPLY` in `UPDATE`/`DELETE` |
| `MERGE` | `✅` | Matched, not matched by target/source, `OUTPUT $action`, error `8672` |
| Queries (`JOIN`, `GROUP BY`, `ROLLUP`/`CUBE`/`GROUPING SETS`, CTEs, `PIVOT`/`UNPIVOT`) | `✅` | Recursive CTEs (`MAXRECURSION`, error `530`), `APPLY`, `GENERATE_SERIES`, `FOR SYSTEM_TIME` |
| Window functions | `✅` | Standard ranking/offset/frame functions, `IGNORE`/`RESPECT NULLS`, SQL Server 2022 named `WINDOW` clause |
| JSON & XML | `🟡` | `FOR JSON`, `OPENJSON`, `JSON_*`, `FOR XML`, `OPENXML`, `.value()`/`.exist()`/`.query()`/`.nodes()`/`.modify()`; no full XQuery/XSD |
| Procedural T-SQL | `✅` | `DECLARE`, `SET`, `IF`, `WHILE`, `GOTO`, `TRY/CATCH`, `THROW`, `RAISERROR`, `WAITFOR`, `XACT_ABORT` |
| Procedures, UDFs, TVFs & Triggers | `✅` | Scalar/inline/multi-statement TVFs, `AFTER`/`INSTEAD OF` DML triggers, DDL triggers (`EVENTDATA()`), `WITH SCHEMABINDING` (`3729`/`5074`), `WITH RESULT SETS`, `OUTPUT`, `READONLY` TVPs |
| `#temp` / `##global_temp` & `@table` variables | `✅` | Session-scoped with cleanup and rollback immunity for `@table` variables |
| Dynamic SQL (`sp_executesql`, `EXEC`) | `🟡` | Common paths covered; some edge RPC/dynamic cases remain |
| `COLLATE` | `🟡` | Per-column metadata + `_CI_`/`_CS_`/`_BIN` and `_AI`/`_AS`; full locale sort orders not modeled |
| `BULK INSERT` | `🟡` | TDS `SqlBulkCopy` + server-side file loading (`UTF-8`/BOM, `widechar`, CSV quotes, `FIRSTROW`/`LASTROW`, `KEEPNULLS`, `KEEPIDENTITY` seed advance, `CHECK_CONSTRAINTS`, `FIRE_TRIGGERS`, atomic PK/UQ, `@@ROWCOUNT`, `4860`); no `native`/`FORMATFILE`/`ERRORFILE`/`DATA_SOURCE` |
| RegEx & Fuzzy matching (SQL Server 2025) | `🟡` | Pure-Rust NFA engine (`v0.3.30`); `REGEXP_*`, `EDIT_DISTANCE*`, `JARO_WINKLER*` |

---

## Transactions, Locking & Recovery

| Area | Status | Notes |
| --- | :---: | --- |
| Isolation levels (all 6) | `✅` | `READ UNCOMMITTED`, `READ COMMITTED`, `RCSI`, `REPEATABLE READ`, `SERIALIZABLE`, `SNAPSHOT` (MVCC + 3-way merge, errors `3952`/`3960`) |
| Row-locking hints & deadlocks | `✅` | `UPDLOCK`, `ROWLOCK`, `READPAST`, `HOLDLOCK`, `NOLOCK`, `READCOMMITTEDLOCK`, `NOWAIT`, `XLOCK`, `TABLOCK`/`TABLOCKX`, deadlock detection (`1205`), lock timeout (`1222`) |
| Non-dooming errors (`XACT_ABORT OFF`) | `🟡` | Statement-level errors `515`, `547`, `1222`, `2601`, `2627`, `2628` keep active tx committable |
| Savepoints, nested tx & `XACT_STATE()` | `✅` | Core flows verified |
| Test DB lifecycle & cloning | `✅` | `SINGLE_USER WITH ROLLBACK IMMEDIATE`, `DROP DATABASE` error `3702`, `sp_MSforeachtable`, `fork_isolated()` / `clone_database` |
| Persistence, WAL & checkpoints | `✅` | `redb` + WAL crash recovery, pure `--memory` mode, WASM checkpoint export/import |
| Backup & restore | `✅` | Native SQL Server 2022 `.bak` (MTF + MDF + LDF, types/constraints/B-tree indexes/multi-PFS), `.sql`, and `.bacpac` read/write |

---

## Catalog, Metadata & Security

| Area | Status | Notes |
| --- | :---: | --- |
| `sys.columns` / `sys.all_columns` / `INFORMATION_SCHEMA.COLUMNS` | `✅` | Base tables, table types, and typed view columns (wildcards, join/`APPLY` nullability, nested views, CTEs, `UNION`, expressions, temporal precision/scale, `ROWVERSION`) |
| `sys.*` catalog & SSMS Object Explorer | `🟡` | Covers tables, views, indexes, constraints, FKs, routines, triggers, extended properties, principals, permissions, filegroups, `sys.sql_modules`, `sys.sql_expression_dependencies` |
| `INFORMATION_SCHEMA` domain views | `🟡` | `DOMAINS` / `COLUMN_DOMAIN_USAGE` return table types; `DOMAIN_CONSTRAINTS` empty |
| Principals, roles, `GRANT`/`DENY`/`REVOKE`, `EXECUTE AS` | `🟡` | Enforced under `EXECUTE AS`; single-user login at TDS handshake today |
| Row-Level Security (`CREATE SECURITY POLICY`) | `✅` | `FILTER` & `BLOCK` predicates (error `33504`), `sys.security_policies`/`predicates` |
| Dynamic Data Masking (`MASKED WITH` + `UNMASK`) | `✅` | `default()`, `email()`, `partial()`, `random()`, `datetime()`, `sys.masked_columns` |
| Partition DDL metadata | `🟡` | `sys.partition_*`, `sys.filegroups`, `sys.data_spaces` persisted; no physical partition routing |
| Full-text search | `🟡` | `CONTAINS`/`FREETEXT` predicates supported; `CONTAINSTABLE`/`FREETEXTTABLE` unsupported |
| Permission-filtered metadata visibility | `❌` | Not implemented |

---

## Partial-Feature Breakdown (Per Axis)

Only features with partial or lexical-only support are listed here:

| Feature | Lexical | Parser | Execution | Metadata | TDS | Gap |
| --- | :---: | :---: | :---: | :---: | :---: | --- |
| `CLUSTERED` | `✅` | `✅` | `🟡` | `✅` | `🟡` | Not physically B-tree clustered |
| `COLLATE` | `✅` | `✅` | `🟡` | `✅` | `🟡` | No full locale sort orders |
| `BULK INSERT` | `✅` | `✅` | `🟡` | `—` | `✅` | File loading implemented (no `native`/`FORMATFILE`/`ERRORFILE`/`DATA_SOURCE`); `SqlBulkCopy` is native TDS |
| `CONTAINSTABLE` / `FREETEXTTABLE` | `✅` | `✅` | `❌` | `—` | `❌` | Predicate forms only |
| `PARTITION FUNCTION`/`SCHEME`/`FILEGROUP` | `✅` | `✅` | `🟡` | `✅` | `🟡` | Metadata only; no physical partition routing |
| `COMPUTE` / `BROWSE` / `READTEXT` / `WRITETEXT` / `UPDATETEXT` | `✅` | `❌` | `❌` | `—` | `❌` | Deprecated/legacy syntax |
| `OPENROWSET` / `OPENQUERY` / `OPENDATASOURCE` | `✅` | `❌` | `❌` | `—` | `❌` | External data sources unsupported |

---

## Known Gaps & Out of Scope

**Worth building next:**
- Concurrent MARS execution and `ATTENTION` cancellation inside `SMP_DATA`.
- `STATUS_RESET` / `sp_reset_connection` emitting `ENVCHANGE_DATABASE`.
- Multi-login server authentication tied directly to `sys.database_principals`.
- Cost-based query optimizer, covering indexes, and `SET SHOWPLAN_*`.

**Intentionally out of scope:**
- SQL Agent, Service Broker, Replication, Always On / HADR, Linked Servers, SQLCLR, CDC, columnstore, TDS 7.1 (`SQLSRV32.dll`), TLS 1.0/1.1 (`SNAC 10.0`), and Windows/Kerberos SSPI auth.

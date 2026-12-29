# tsql-lite

An embedded **SQL Server-compatible T-SQL engine** and **TDS 7.4 wire server** written in pure Rust — designed for millisecond local development, CI integration testing, and embedded/WASM workflows without Docker or a full SQL Server installation.

- **Live SQL Server 2019 differential parity** (`5,749` CI checks across built-ins, `CAST`/`CONVERT`, grammar/DDL, DML/query/decimal precision, and adversarial suites)
- **Configurable SQL Server version emulation** (`--sql-version 2019|2022|2025` / `Engine::with_version(...)`; default `2022`, see [Version Matrix](docs/version-matrix.md))
- **19 / 19** live `.NET` `Microsoft.Data.SqlClient` + Dapper + EF Core 8 differential checks passing (`./scripts/test-drivers.sh`)
- **Automated Windows ODBC Driver 17 / 18 CI** (`.github/workflows/windows-odbc.yml` — TLS, no-TLS, MARS, typed params/tx, non-ASCII `USE`, `GetSchema`)
- **Automated Java `mssql-jdbc` 12.x CI** (`.github/workflows/jdbc-compat.yml` — 54/54 across TLS 7.x, TDS 8.0 `encrypt=strict`, `--no-tls`, and `DatabaseMetaData`)
- **Automated Node / Go / Python CI** (`.github/workflows/polyglot-compat.yml` — 56/56 across `tedious`, `go-mssqldb`, and `pyodbc` + SQLAlchemy on Linux ODBC 18)
- **Migration Torture CI** (`.github/workflows/torture-migrations.yml` — Alembic + SQLAlchemy 2.x, Flyway 10 CLI, EF Core 8, 8-thread/task concurrency, `--init-sql` & `MSSQL_SA_PASSWORD` env vars)
- **Zero-copy CoW database cloning & isolated snapshots** (`fork_isolated()`, `CREATE DATABASE ... AS CLONE OF` / `AS SNAPSHOT OF`)
- **Persistent (`redb` + WAL) or pure in-memory (`--memory`) execution**

---

## Highlights

- **T-SQL Language Surface:** `CREATE/ALTER/DROP` tables, views, stored procedures, scalar/inline/multi-statement TVFs, `AFTER` & `INSTEAD OF` DML triggers, database-level DDL triggers (`EVENTDATA()`), `MERGE` (with error `8672`), `PIVOT`/`UNPIVOT`, recursive CTEs (`MAXRECURSION`), `GROUPING SETS`/`ROLLUP`/`CUBE`, window functions (including SQL Server 2022 named `WINDOW` clauses), `FOR JSON`, `FOR XML` + `.value()`/`.exist()`/`.query()`/`.nodes()`/`.modify()`, `OPENJSON`, `OPENXML`, `GENERATE_SERIES`, `fn_listextendedproperty`, temporal tables (`FOR SYSTEM_TIME`), and native scalar/table UDTs.
- **Strict SQL Server Parity:** Exact error-code parity (see [Error Parity](docs/error-parity.md)), verbatim `sys.sql_modules` / `OBJECT_DEFINITION()` / `sp_helptext`, `WITH SCHEMABINDING` creation + drop/alter guards, 128-char/116-char identifier limits, and strict XML well-formedness & implicit-conversion enforcement.
- **Metadata / Catalog Parity:** `sys.columns`, `sys.all_columns`, `sys.view_columns`, and `INFORMATION_SCHEMA.COLUMNS` expose typed view columns (wildcards, joins/`APPLY` nullability, nested views, CTEs, `UNION`, expressions) matching SQL Server 2019 metadata; virtual tables preserve `sys`/`INFORMATION_SCHEMA` schema qualifiers for 3-part ORM queries (SQLAlchemy), `sys.identity_columns` exposes `is_identity`, and `fn_listextendedproperty` matches SQL Server 2019.
- **Concurrency, Isolation & Lifecycle:** Row-locking table hints (`UPDLOCK`, `ROWLOCK`, `READPAST`, `HOLDLOCK`, `NOLOCK`, `NOWAIT`, `READCOMMITTEDLOCK`, `XLOCK`, `TABLOCK`/`TABLOCKX`), `READ_COMMITTED_SNAPSHOT` (RCSI) & `SNAPSHOT` MVCC isolation with 3-way row merge & error `3960` conflict abort, deadlock detection (`1205`), `ALTER DATABASE ... SET SINGLE_USER WITH ROLLBACK IMMEDIATE` session eviction, and `sp_MSforeachtable`.
- **Enterprise Governance:** Multi-database isolation, Row-Level Security (`CREATE SECURITY POLICY` `FILTER` & `BLOCK` predicates), Dynamic Data Masking (`MASKED WITH` + `UNMASK`), and `GRANT`/`DENY`/`REVOKE` + `EXECUTE AS`.
- **Backup & Restore Interoperability:** Native SQL Server 2022 `.bak` (MTF + MDF + LDF) read & write via `BACKUP DATABASE` / `RESTORE DATABASE` (`RESTORE HEADERONLY`, `FILELISTONLY`, `VERIFYONLY`, `WITH REPLACE`, `MOVE`, `FORMAT`/`INIT`), plus T-SQL `.sql` script and DacFx `.bacpac` export/import.
- **TDS 7.x / 8.0 Wire Server (`tsql-lite-server`):** TDS 7.2/7.3/7.4 `LOGINACK` negotiation, TDS 8.0 (`Encrypt=Strict`, TLS 1.3 + ALPN `tds/8.0`), TDS 7.x TLS 1.2, atomic MARS (`SMP 0x53`), Transaction Manager (`0x0E`), RPC (`sp_executesql`, `sp_prepare`/`sp_prepexec`/`sp_execute`, cursors, named stored procedures with `OUTPUT` & TVPs), catalog procs & RPCs (`sp_tables`, 29-column `sp_columns_100` for tables & views, `sp_pkeys`, `sp_fkeys`, `sp_statistics_100`, `sp_stored_procedures`, 28-column `sp_sproc_columns_100`, 37-row `sp_datatype_info_100`, `sp_table_privileges`, `sp_column_privileges`), `SqlBulkCopy`, `ATTENTION` cancellation, and SSMS Object Explorer probes.

---

## Quick Start

### Embedded Rust (`tsql-lite-core`)

```rust
use tsql_lite_core::Engine;

let engine = Engine::new();
engine.exec("CREATE TABLE dbo.Users (Id INT IDENTITY(1,1) PRIMARY KEY, Name NVARCHAR(100) NOT NULL);")?;
engine.exec("INSERT INTO dbo.Users (Name) VALUES (N'Ada'), (N'Linus');")?;

let result = engine.query("SELECT Id, Name FROM dbo.Users ORDER BY Id;")?;
assert_eq!(result.rows.len(), 2);

// Instant copy-on-write fork for parallel isolated tests:
let test_db = engine.fork_isolated();
```

### Standalone TDS Server (`tsql-lite-server`)

```bash
# Persistent storage on disk (default)
cargo run --release -p tsql-lite-server --bin tsql-lite-server -- --tls-gen

# Ephemeral in-memory mode (for local dev & CI)
cargo run --release -p tsql-lite-server --bin tsql-lite-server -- --memory --tls-gen
```

Connect with `Microsoft.Data.SqlClient`, Dapper, EF Core 8, ODBC Driver 17/18, Java `mssql-jdbc`, Node `tedious`, Go `go-mssqldb`, Python `pyodbc`/SQLAlchemy, `tiberius`, `sqlcmd`, or SSMS on `localhost:1433`.

### WebAssembly (`tsql-lite-wasm`)

```bash
wasm-pack build crates/tsql_lite_wasm --target web --out-dir crates/tsql_lite_wasm/pkg
```

### Differential Verification Against Live SQL Server 2022

```bash
./scripts/test-compat.sh    # 163/163 T-SQL & concurrency checks vs live SQL Server 2022
./scripts/test-drivers.sh   # 19/19 .NET SqlClient + Dapper + EF Core 8 checks
```

---

## Workspace Crates

| Crate | Path | Purpose |
|---|---|---|
| `tsql-lite-core` | `crates/tsql_lite_core` | T-SQL lexer, parser, binder, executor, MVCC/locking, `redb` persistence, catalog |
| `tsql-lite-server` | `crates/tsql_lite_server` | TDS 7.4 wire server (`tsql-lite-server`) |
| `tsql-lite-wasm` | `crates/tsql_lite_wasm` | WebAssembly bindings |

---

## Documentation

- [Compatibility Matrix](docs/compatibility-matrix.md)
- [SQL Server Version Matrix (auto-generated)](docs/version-matrix.md)
- [SQL Server Error Parity](docs/error-parity.md)
- [Benchmarks](docs/benchmarks.md)
- [Docker Guide](docs/docker.md)

---

## Origin & Attribution

`tsql-lite` was originally forked from [celsowm/iridium-sql](https://github.com/celsowm/iridium-sql) (MIT License) at `v0.1.13` and independently evolved with multi-database isolation, row-locking hints, RCSI/SNAPSHOT MVCC, enterprise security (RLS, DDM, DDL triggers), verbatim `sys.sql_modules`, strict SQL Server error/XML/identifier/SCHEMABINDING parity, and live SQL Server 2022 + `.NET` differential verification.

Full commit history and original copyright notices are preserved in this repository and in [`LICENSE`](LICENSE).

## Disclaimer

`tsql-lite` is an independent clean-room Rust implementation and does not contain any proprietary Microsoft SQL Server code. Microsoft and SQL Server are trademarks of Microsoft Corporation and are referenced solely for compatibility and interoperability description.

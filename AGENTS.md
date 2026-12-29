# Agent Guidelines for tsql-lite

## Testing

### Running Tests

**Core Engine Tests (Recommended for development):**
```bash
cargo test -p tsql_lite_core
cargo test -p tsql_lite_wasm
```

**Server Integration Tests (Requires Podman):**
```bash
podman machine start
podman start tsql_lite_test_sqlserver
cargo test -p tsql_lite_server
```

### Podman Container Setup

The project uses a SQL Server container for integration tests:

**Start Podman Machine:**
```bash
podman machine start
```

**Start SQL Server Container:**
```bash
podman start tsql_lite_test_sqlserver
```

**Container Details:**
- Image: `mcr.microsoft.com/azure-sql-edge:latest`
- Container Name: `tsql_lite_test_sqlserver`
- Port: 11433 (host) -> 1433 (container)
- SQL Server credentials are supplied through `MSSQL_SA_PASSWORD`; keep the value in an ignored local `.env` file or the shell environment, never in tracked files.

**Docker Compose:**
```bash
podman-compose up -d sqlserver
# or
podman-compose start sqlserver
```

### Known Test Issues

**tsql_lite_server Integration Tests:**
- Currently marked as `#[ignore]` due to TDS handshake incompatibility with tiberius 0.12
- Tests fail with "early eof" during PRELOGIN/LOGIN handshake
- Root cause: Client requests encryption (ENCRYPT_ON) but server has TLS disabled
- To fix: Either enable TLS in test server with self-signed cert, or downgrade tiberius to 0.11

**Workaround:** Run integration tests with `--ignored` flag if you've fixed the TLS issue:
```bash
cargo test -p tsql_lite_server -- --ignored
```

**Pre-existing flaky tests** (timing/perf-dependent; not caused by code changes):
- `test_lock_timeout_wait_success` (timing — `concurrency_phase2`)
- `test_lock_timeout_infinite_wait` (timing — `concurrency_phase2`)
- `test_phase8_perf_select_speed` (perf — `phase8_performance`)
- `test_phase8_perf_insert_throughput` (perf — `phase8_performance`)

When running the full core suite for regression, skip them:
```bash
cargo test -p tsql_lite_core --tests -- `
  --skip test_lock_timeout_wait_success `
  --skip test_lock_timeout_infinite_wait `
  --skip test_phase8_perf_select_speed `
  --skip test_phase8_perf_insert_throughput
```

## Code Style

- Follow existing Rust conventions in the codebase
- Use `#[allow(dead_code)]` for intentionally unused fields
- Use `#[allow(unused_assignments)]` for incomplete feature code
- Prefix unused variables with underscore (`_var`)
- Keep debug logging with `eprintln!` during development, remove before commit

## Architecture

- `tsql_lite_core`: T-SQL engine (parser, executor, storage)
- `tsql_lite_server`: TDS 7.4 protocol server
- `tsql_lite_wasm`: WebAssembly bindings

## Common Tasks

**Fix compilation errors:**
1. Check for missing exports in `tsql_lite_core/src/lib.rs`
2. Verify all imports are used or marked with `#[allow(unused_imports)]`

**Fix test failures:**
1. Run with `--nocapture` to see debug output
2. Check if test requires Podman container
3. Look for parser bugs in statement parsing logic

**Add new features:**
1. Add AST types in `tsql_lite_core/src/ast/`
2. Add parser in `tsql_lite_core/src/parser/statements/`
3. Add executor in `tsql_lite_core/src/executor/`
4. Update exports in `tsql_lite_core/src/lib.rs`
5. Regenerate `docs/version-matrix.md` (`UPDATE_DOCS=1 cargo test -p tsql-lite-core --test version_matrix_doc`) and run `./scripts/test-compat.sh` for live SQL Server differential parity.


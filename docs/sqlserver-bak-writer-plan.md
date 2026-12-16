# Plan: Native SQL Server-Restorable `.bak` Writer for `tsql-lite`

## Objective

Enable `tsql-lite` to write genuine Microsoft SQL Server MTF 1.0 `.bak` files from `BACKUP DATABASE [db] TO DISK = N'out.bak'` (and `Engine::export_database_to_bak`) that **real Microsoft SQL Server 2022** accepts directly with zero external tools (`sqlcmd` / `sqlpackage`):

```sql
RESTORE VERIFYONLY FROM DISK = N'/var/opt/mssql/backup/out.bak';
RESTORE HEADERONLY FROM DISK = N'/var/opt/mssql/backup/out.bak';
RESTORE FILELISTONLY FROM DISK = N'/var/opt/mssql/backup/out.bak';
RESTORE DATABASE [Restored] FROM DISK = N'/var/opt/mssql/backup/out.bak'
    WITH MOVE N'db' TO N'/var/opt/mssql/data/Restored.mdf',
         MOVE N'db_log' TO N'/var/opt/mssql/data/Restored_log.ldf',
         REPLACE;
DBCC CHECKDB ([Restored]) WITH NO_INFOMSGS;
```

Constraints:
- Pure Rust, zero external runtime dependencies.
- MIT-clean: no embedded Microsoft-generated `.bak` / `.mdf` binary blobs in the repository.
- Full round-trip parity: `tsql-lite -> .bak -> SQL Server 2022 -> .bak -> tsql-lite` passes row-for-row comparison and `DBCC CHECKDB`.

---

## Pre-Step: Close Out PR #31

1. Commit and push the existing review fixes on `feat/sqlserver-bacpac-export` (8 modified files; `tsql-lite-core`, `tsql-lite-wasm`, `clippy -D warnings`, and `wasm32-unknown-unknown` checks are all green).
2. Merge PR #31 so the `.bak` reader (Phase 1) and `.sql` / `.bacpac` exporter (Phase 2) establish a clean baseline on `main`.
3. Create branch `feat/sqlserver-bak-writer` from `main` for this plan.

---

## Architecture Overview

New clean-room writer modules under `crates/tsql_lite_core/src/executor/script/procedural/` (mirroring the existing `mtf.rs`, `mtf_compress.rs`, and `mdf.rs` readers):

| Module | Responsibility |
|---|---|
| `mtf_writer.rs` | MTF 1.0 container serializer (`TAPE`, `SSET`, `MQCI` [`SCIN`/`SFGI`/`SFIN`], `VOLB`, `SPAD`, `MQDA`, `ESET`, `EOTM`) with 16-bit XOR header/stream checksums and FLB alignment. |
| `mdf_checksum.rs` | SQL Server 8KB page header serializer and 32-bit `m_tornBits` page checksum (`CHECKSUM` algorithm: 16 x 512-byte sector rotated XOR). |
| `mdf_alloc.rs` | 8KB page/extent allocator managing FileHeader (page 0), PFS (page 1), GAM (page 2), SGAM (page 3), DCM (page 6), BCM (page 7), Boot (page 9), and per-allocation-unit IAM pages (type 10). |
| `mdf_encoder.rs` | Inverse of `mdf.rs`: encodes `PRIMARY_RECORD` (fixed columns, packed `BIT` bytes, NULL bitmap, variable-length offset array, `ROW_OVERFLOW` & `BLOB_INLINE_ROOT` pointers), `TEXT_MIX`/`TEXT_TREE` LOB pages, and B-tree leaf/internal pages. |
| `mdf_catalog.rs` | Generates consistent SQL Server 2022 (`DatabaseVersion = 957`) system base tables (`sysbinobjs`, `sysschobjs`, `syscolpars`, `sysrscols`, `sysrowsets`, `sysallocunits`, `sysidxstats`, `sysiscols`, `sysobjvalues`, `syssingleobjrefs`, etc.) and minimal valid LDF log stream (`MQDA` log blocks + checkpoint/LSN continuity). |
| `bak_writer.rs` | Top-level orchestrator converting a `DatabaseCatalogSnapshot` + `HashMap<u32, Vec<StoredRow>>` into a complete `.bak` byte stream, wired into `backup.rs` and `persistence/mod.rs`. |

---

## Staged Milestones

Every milestone ends with an automated verification test against the live SQL Server 2022 container (`scripts/test-compat.sh`).

### Milestone 0 — Live SQL Server `.bak` Anatomy Inspector (Spike)

**Goal:** Capture exact byte-level invariants from real SQL Server 2022 backups before writing any serializer code.

1. Generate 4 minimal reference backups on the local SQL Server 2022 container (`RECOVERY SIMPLE`, `WITH FORMAT, INIT, NO_COMPRESSION`):
   - **Ref A:** Empty freshly created database (`CREATE DATABASE EmptyRef`).
   - **Ref B:** Database with one minimal heap table and one row (`CREATE TABLE dbo.T (Id INT NOT NULL); INSERT INTO dbo.T VALUES (1);`).
   - **Ref C:** Database with clustered PK, `IDENTITY`, nullable columns, `NVARCHAR`, `DECIMAL`, `BIT`s, `DATETIME2`, and a `>10KB NVARCHAR(MAX)` LOB column.
   - **Ref D:** Database with custom schema, view, and stored procedure.
2. Add a temporary/test-only anatomy dumper (reusing `mtf.rs` and `mdf.rs`) to record:
   - Exact MTF DBLK + stream sequence, `MQCI` (`SCIN`/`SFGI`/`SFIN`) offsets and flags, `MSCI`/metadata streams, and `MQDA` ordering (MDF pages vs LDF blocks).
   - Boot page (page 9) and FileHeader (page 0) fields checked by `RESTORE DATABASE` (`dbi_version = 957`, `dbi_checkptLSN`, `dbi_dbbackupLSN`, `BindingID`, `RecoveryForkID`, `MinLSN`).
   - Byte-level diff between Ref A and Ref B: exact set of system base tables and index pages modified by `CREATE TABLE` + `INSERT`.
   - Exact structure of the minimal LDF log stream included in a `SIMPLE`-recovery full backup (active VLF header, `LOP_BEGIN_CKPT`/`LOP_END_CKPT`, backup LSN range).

**Exit gate:** Documented exact schema/offset map for MTF, Boot/FileHeader, LDF checkpoint log, and every system base table required for `DBCC CHECKDB` to pass.

---

### Milestone 1 — Clean-Room MTF 1.0 + Page Checksum Writer

**Goal:** Prove `mtf_writer.rs` and `mdf_checksum.rs` produce containers indistinguishable from SQL Server's own backup writer.

1. Implement `mdf_checksum.rs`:
   - Implement SQL Server's 32-bit page checksum (XOR across 16 sectors of 512 bytes with per-sector bit rotation; zeroing `m_tornBits` at offset `0x3C..0x40` during calculation).
   - Unit test: verify computed checksum equals stored `m_tornBits` on 100% of pages in Ref A–D.
2. Implement `mtf_writer.rs`:
   - Serialize `TAPE`, `SSET`, `MQCI` (`SCIN`/`SFGI`/`SFIN`), `VOLB`, `SPAD`, `MQDA` streams, `ESET`, `EOTM`.
   - Compute 16-bit XOR checksums for all DBLKs and stream headers and honor FLB alignment.
   - Unit test: round-trip parse our generated MTF through `mtf::parse_mtf_backup`.
3. Live SQL Server verification:
   - Extract raw MDF pages + LDF stream from Ref A, re-wrap them from scratch with `mtf_writer.rs` (new database name, new GUIDs, recomputed page checksums), and run `RESTORE VERIFYONLY`, `RESTORE HEADERONLY`, `RESTORE FILELISTONLY`, `RESTORE DATABASE`, and `DBCC CHECKDB`.

**Exit gate:** Re-wrapped Ref A restores cleanly on live SQL Server 2022 with 0 `DBCC CHECKDB` errors.

---

### Milestone 2 — User Table & Row Injection (MDF Encoder + Allocator + System Catalog Mutation)

**Goal:** Inject arbitrary `tsql-lite` tables and rows into a valid MDF page set and pass full SQL Server restore + `DBCC CHECKDB`.

1. **`mdf_alloc.rs` (Page & Extent Allocator):**
   - Allocate pages from free extents in the primary data file (`file_id = 1`).
   - Maintain `GAM` (page 2), `SGAM` (page 3), `PFS` (page 1: allocated, IAM, mixed-extent, free-space bits), `DCM`/`BCM` (pages 6/7), and per-allocation-unit `IAM` pages (type 10, `IN_ROW_DATA`, `LOB_DATA`, `ROW_OVERFLOW_DATA`).
2. **`mdf_encoder.rs` (Record, Page, and LOB Encoder):**
   - Heap data pages (`page_type = 1`, `level = 0`, `index_id = 0`) and clustered B-tree leaf/internal pages (`index_id = 1`, `page_type = 1`/`2`).
   - All scalar fixed types (`TINYINT`, `SMALLINT`, `INT`, `BIGINT`, packed `BIT` bytes, `REAL`, `FLOAT`, `DECIMAL`/`NUMERIC`, `MONEY`, `SMALLMONEY`, `DATE`, `TIME`, `SMALLDATETIME`, `DATETIME`, `DATETIME2`, `DATETIMEOFFSET`, `UNIQUEIDENTIFIER`, `CHAR`, `NCHAR`, `BINARY`).
   - Variable-length columns (`VARCHAR`, `NVARCHAR`, `VARBINARY`): inline when row fits in 8060 bytes; automatic `ROW_OVERFLOW` (`0x02`) and `BLOB_INLINE_ROOT` (`0x04`) + `TEXT_MIX` (`page_type = 3`) / `TEXT_TREE` (`page_type = 4`) splitting for `MAX` LOBs.
   - Maintain slot array (reverse order from page end), `m_slotCnt`, `m_freeData`, `m_freeCnt`, `m_prevPage`/`m_nextPage` doubly-linked leaf chains, and `m_tornBits` checksum.
   - Unit test: encode -> decode round-trip through `mdf.rs` for all 37 column types + LOBs + multi-page tables.
3. **Catalog Insertion (against Ref A's base system tables first):**
   - Insert rows in clustered key order (handling B-tree page splits when needed) into:
     - `sys.sysbinobjs` (custom schemas)
     - `sys.sysschobjs` (tables `U`, PK constraints `PK`, views `V`, procedures `P`, functions `FN`/`IF`/`TF`)
     - `sys.syscolpars` (column metadata, `xtype`, length, precision, scale, nullability, identity flag)
     - `sys.sysrscols` (storage rowset column layout & `leaf_offset`s)
     - `sys.sysrowsets` (table heap/clustered rowset IDs, `idmajor`, `idminor`, `rcrows`)
     - `sys.sysallocunits` (`IN_ROW_DATA` / `LOB_DATA` / `ROW_OVERFLOW_DATA`, `pgfirst`, `pgroot`, `pgfirstiam`, `totalpages`, `usedpages`, `datapages`)
     - `sys.sysidxstats` & `sys.sysiscols` (heap/PK index descriptors and key columns)
     - `sys.sysobjvalues` (`valclass = 1` view/procedure/function T-SQL definitions)
     - Any non-clustered indexes on system base tables discovered in Milestone 0 (e.g., `sysschobjs` name lookup index `nc1`/`nc2` so `OBJECT_ID` and `DBCC CHECKDB` stay consistent).

**Exit gate:** Injecting the 37-column torture table + custom schema + rows + LOBs + view + procedure produces a `.bak` that restores on live SQL Server 2022, returns identical query results, and passes `DBCC CHECKDB WITH NO_INFOMSGS`.

---

### Milestone 3 — Clean-Room Empty Database & LDF Generator (Zero Templates)

**Goal:** Remove any reliance on a SQL Server-captured empty database so `tsql-lite` generates the entire `.bak` from scratch in pure Rust (MIT-clean).

1. **System Base Table Bootstrap (`mdf_catalog.rs`):**
   - Generate the fixed bootstrap system tables (`sysrowsets`, `sysallocunits`, `sysrscols`, `sysschobjs`, `syscolpars`, `sysidxstats`, `sysiscols`, `sysobjvalues`, `sysbinobjs`, `sysowners`, `sysdbfiles`, `sysbrickfiles`, `syspru`, `sysprufiles`, and any others identified in Milestone 0) programmatically from clean Rust definitions of SQL Server 2022 (`957`) metadata.
   - Generate FileHeader (page 0), PFS (page 1), GAM (page 2), SGAM (page 3), DCM (page 6), BCM (page 7), Boot (page 9) with matching GUIDs (`BindingID`, `FamilyGUID`, `RecoveryForkID`), `DatabaseVersion = 957`, and `dbi_checkptLSN`.
2. **Minimal Valid LDF Log Stream:**
   - Generate a minimal 1-VLF log stream containing the VLF header, sector-aligned log block header (parity bits + checksum), and the exact `LOP_BEGIN_CKPT` / `LOP_END_CKPT` records required for `RESTORE DATABASE` crash-recovery redo/undo to reach a clean ONLINE state.
   - Ensure `FirstLSN`, `LastLSN`, `CheckpointLSN`, and `DatabaseBackupLSN` match across `SCIN`, Boot page, FileHeader, and LDF log blocks.

**Exit gate:** 100% clean-room generated `.bak` (zero binary fixtures) for both an empty DB and a populated DB restores on SQL Server 2022 and passes `DBCC CHECKDB WITH NO_INFOMSGS`.

---

### Milestone 4 — Engine Integration, Compression & Native Compatibility

**Goal:** Wire the SQL Server `.bak` writer cleanly into `tsql-lite` without breaking existing `tsql-lite` workflows.

1. **Format Selection & Backward Compatibility:**
   - Decide default behavior of `BACKUP DATABASE [db] TO DISK = N'out.bak'`:
     - **Option A (Recommended):** Emit SQL Server MTF `.bak` by default for `.bak` paths (since `tsql-lite` already reads MTF `.bak` natively via `mdf.rs`!), keeping `TSQLLITE_BAK` reader support for legacy files.
     - **Option B:** Gate via format option or extension until MTF writer supports all `tsql-lite` catalog objects (triggers, sequences, FKs, secondary indexes, CHECK/DEFAULT constraints).
   - Add `Engine::export_database_to_bak(&self, db_name: &str) -> Result<Vec<u8>, DbError>`.
2. **Optional `WITH COMPRESSION` (`MSSQLBAK` writer):**
   - Add XPRESS Huffman encoder (or uncompressed `0x20` passthrough chunks inside `MSSQLBAK` container) if `WITH COMPRESSION` is requested.
3. **Differential `.bak` Support (Optional Follow-up):**
   - Emit `SCIN` with `0x0800` diff flag, `DatabaseBackupLSN` pointing to last FULL backup's `CheckpointLSN`, and changed pages + updated `DCM`.

**Exit gate:**
- Full round-trip test in `sqlserver_differential.rs`:
  `tsql-lite` (`BACKUP DATABASE ... TO DISK = 'x.bak'`) -> live SQL Server 2022 (`RESTORE DATABASE` + `DBCC CHECKDB` + `SELECT`) -> live SQL Server 2022 (`BACKUP DATABASE ... WITH COMPRESSION`) -> `tsql-lite` (`RESTORE DATABASE` + `SELECT`).
- All existing `backup_restore.rs` tests continue to pass.

---

## Key Technical Risks & Mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| Undocumented non-clustered indexes on `sys.*` base tables | `DBCC CHECKDB` fails with index/table mismatch (Msg 8951/8955) | Diff Ref A vs Ref B in Milestone 0 to enumerate *every* index page modified by `CREATE TABLE`, and populate all secondary indexes on system tables (or keep tables minimal and verify via `DBCC CHECKDB` after every change). |
| LDF log block parity bits / recovery LSN validation | `RESTORE DATABASE` fails with Msg 3013 / Msg 3203 / Msg 9004 | Keep recovery model `SIMPLE` with zero open transactions so only a minimal checkpoint log block is required; validate byte-for-byte against Ref A's LDF block in Milestone 0 & 3. |
| SQL Server version lock-in (`DatabaseVersion = 957`) | `.bak` generated for SQL Server 2022 won't restore on SQL Server 2019 (`904`), though it *will* upgrade forward on SQL Server 2025 | Target SQL Server 2022 (`957`) first (matches CI/local container); isolate version-specific constants in `mdf_catalog.rs`. |
| Complex user objects (FKs, CHECK/DEFAULT, triggers, secondary indexes, binary XML) | Harder to synthesize in `sys.*` base tables on first pass | Sequence milestones: ship tables + PK + identity + all scalar/LOB types + schemas + views/procs first; add FKs/constraints/indexes iteratively, validating each with `DBCC CHECKDB`. |
| `tsql-lite` internal backup features (triggers, sequences, synonyms, differential native snapshots) | Switching `.bak` default too early could regress `tsql-lite -> tsql-lite` features | Keep `TSQLLITE_BAK` reader forever; only switch default `.bak` writer once all `backup_restore.rs` scenarios pass through the MTF `.bak` path (or expose an explicit option during Milestone 2–3). |

---

## Verification Checklist (Per Milestone)

- [ ] **M0:** Reference `.bak` anatomy dumped; page checksums & `CREATE TABLE` catalog diff documented.
- [ ] **M1:** Re-wrapped MTF `.bak` passes `RESTORE VERIFYONLY`, `HEADERONLY`, `FILELISTONLY`, `RESTORE DATABASE`, and `DBCC CHECKDB` on SQL Server 2022.
- [ ] **M2:** Injected 37-column table + LOBs + custom schema + view/proc restores on SQL Server 2022 and passes `DBCC CHECKDB`.
- [ ] **M3:** 100% clean-room generated `.bak` (zero binary templates) restores on SQL Server 2022 and passes `DBCC CHECKDB`.
- [ ] **M4:** End-to-end `tsql-lite -> .bak -> SQL Server 2022 -> .bak -> tsql-lite` differential test passes alongside full `cargo test` + `clippy` + `wasm32` check.

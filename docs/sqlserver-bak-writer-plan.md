# Plan: Native SQL Server-Restorable `.bak` Writer for `tsql-lite`

## Objective

Enable `tsql-lite` to write genuine Microsoft SQL Server 2022 MTF 1.0 `.bak` files from `BACKUP DATABASE [db] TO DISK = N'out.bak'` and `Engine::export_database_to_bak(&self, db_name: &str)` that **real Microsoft SQL Server 2022** accepts directly with zero external tools (`sqlcmd` / `sqlpackage`) and zero binary templates:

```sql
RESTORE VERIFYONLY FROM DISK = N'/var/opt/mssql/backup/out.bak';
RESTORE HEADERONLY FROM DISK = N'/var/opt/mssql/backup/out.bak';
RESTORE FILELISTONLY FROM DISK = N'/var/opt/mssql/backup/out.bak';
RESTORE DATABASE [Restored] FROM DISK = N'/var/opt/mssql/backup/out.bak'
    WITH MOVE N'db' TO N'/var/opt/mssql/data/Restored.mdf',
         MOVE N'db_log' TO N'/var/opt/mssql/data/Restored_log.ldf',
         REPLACE;
DBCC CHECKDB ([Restored]) WITH ALL_ERRORMSGS, NO_INFOMSGS;
DBCC CHECKCATALOG ([Restored]);
```

Constraints:
- 100% pure Rust, zero external runtime tools.
- Zero embedded Microsoft `.bak`/`.mdf` binary blobs — every 8KB MDF page, B-tree, IAM, LDF log block, and MTF stream is synthesized from declarative Rust structs.
- Full bidirectional parity: `tsql-lite -> .bak -> SQL Server 2022 -> .bak (WITH COMPRESSION) -> tsql-lite`.

---

## Current Branch & Progress Status

- **PR #31:** Merged to `main` (`c9a919d`).
- **Active Branch:** `feat/sqlserver-bak-writer` (based on `origin/main` `c9a919d`, with commit `77fdf2e` for M1–M2b).
- **Milestones 0, 1, 2, 2b, 3a, 3b, 3c:** **COMPLETE and verified live on Microsoft SQL Server 2022 (`DBCC CHECKDB` = 0 errors, `DBCC CHECKCATALOG` = 0 errors)!**
- **Remaining:** **Milestone 4** (finish wiring `bak_writer.rs` into `backup.rs`, `engine.rs`, `persistence/mod.rs`, add live round-trip test in `sqlserver_differential.rs`, run full workspace test + clippy + wasm32 checks, clean up temporary test container, commit/push, and open PR).

---

## Implemented Modules (`crates/tsql_lite_core/src/executor/script/procedural/`)

All writer modules are gated `#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]` in `mod.rs`:

| Module | Status | Responsibility |
|---|---|---|
| `mdf_checksum.rs` | Done (committed `77fdf2e`) | 96-byte MDF page header serializer + SQL Server 32-bit `m_tornBits` page checksum (16 x 512B sector rotated-XOR, `rot = 15 - s`). Verified 100% against SQL Server 2022. |
| `mtf_writer.rs` | Done (updated in working tree) | Pure-Rust MTF 1.0 `.bak` serializer (`TAPE` + `RAID`, `SFMB`, `SSET` with `backup_name`/`backup_description`, `VOLB`, `MSCI`/`MSLS` + `MQCI` [`SCIN`/`SFGI`/`SFIN`] supporting FULL & DIFF flags, `MSDA`/`MQDA`, `MSTL`/`MQTL`, `ESET` + `OTCP` + `TSMP`). |
| `mdf_alloc.rs` | Done (updated in working tree: `next_extent_hint = 2`) | `MdfFileImage` extent/page allocator maintaining `PFS` (1), `GAM` (2), `SGAM` (3), and `IAM` (type 10) pages. |
| `mdf_encoder.rs` | Done (committed `77fdf2e`) | Inverse of `mdf.rs`: `PRIMARY_RECORD` encoder for all scalar types (`TINYINT`..`BIGINT`, packed `BIT`s, `FLOAT`, `DECIMAL`/`NUMERIC`, `MONEY`/`SMALLMONEY`, `DATE`, `TIME(7)`, `SMALLDATETIME`, `DATETIME`, `DATETIME2(7)`, `DATETIMEOFFSET(7)` UTC+offset, `UNIQUEIDENTIFIER`, `CHAR`/`NCHAR`/`BINARY`/`VARCHAR`/`NVARCHAR`/`VARBINARY`) + `MdfLobWriter` (`TEXT_MIX` type 3 fragments + `BLOB_INLINE_ROOT` `0x04` level-0 & level-1 complex pointers). |
| `mdf_catalog.rs` | Done (updated in working tree) | Injects custom schemas (`sys.sysclsobjs` `idx=1,2` + `sys.syssingleobjrefs` `idx=1,2`), user heap tables + `LOB_DATA` (`type = 2`) alloc units (`sysschobjs` `idx=1..4`, `syscolpars` `idx=1,2`, `sysidxstats` `idx=1,2`, `sysrowsets` `idx=0`, `sysallocunits` `idx=0,2`, `sysrscols` `idx=0`), and views/procedures (`sysschobjs` + `sysobjvalues` `valclass = 1` + `syscolpars`) with sorted B-tree leaf insertion and page compaction. |
| `mdf_log.rs` | Done (uncommitted in working tree) | Pure-Rust 3-block (12 KiB inside 64 KiB `MQTL`) clean-checkpoint LDF transaction log (`LOP_BEGIN_CKPT` `0x96`, `LOP_XACT_CKPT` `0x98`, `LOP_END_CKPT` `0x99`) with sector parity bytes and 8-sector rotated-XOR 32-bit checksum (`rot = 7 - s`). |
| `mdf_btree.rs` | Done (uncommitted in working tree) | Pure-Rust B-tree leaf + level-1 internal root + IAM builder returning `BTreeAllocResult`. |
| `mdf_bootstrap_data.rs` | Done (uncommitted in working tree) | Declarative Rust catalog definitions (`SysObjDef`, `SysColParDef`, `SysIdxStatDef`, `SysIsColDef`, `SysRsColDef`, `SysRowsetDef`, `SysAllocUnitDef`, `SysOwnerDef`, `SysScalarTypeDef`, `SysClsObjDef`, `SysSingleObjRefDef`, `SysObjValueDef` — zero raw page dumps, zero negative-ID `model` stubs, zero XML/stats/privs blobs). |
| `mdf_bootstrap.rs` | Done (uncommitted in working tree) | `build_empty_sqlserver_2022_mdf(&BootstrapMdfSpec)` — synthesizes Pages `0` (`FileHeader`), `1` (`PFS`), `2` (`GAM`), `3` (`SGAM`), `6` (`DCM` with `0x07` at offset 194), `7` (`BCM`), `9` (`Boot` with `dbi_firstSysIndexes` and PVS rowset IDs at `0x66C`/`0x674`), dynamic `sysfiles1`/`sysdbfiles`/`sysphfg`/`sysprufiles`, and all system B-trees via 3-pass allocation (`other tables -> sysrowsets -> pre-allocated sysallocunits -> Boot`). |
| `bak_writer.rs` | Done (needs `BakExportOptions` in M4) | `export_database_to_sqlserver_bak` orchestrating `mdf_log` + `mdf_bootstrap` + `mdf_catalog` + `mtf_writer`. Verified live on SQL Server 2022 (`m3c_zero_seed.bak`: `RESTORE VERIFYONLY` valid, 482 pages restored `ONLINE` in 14ms, custom schema `app.Products` + Unicode/emoji + >10KB off-row `TEXT_MIX` LOB queried, live `INSERT` + `CREATE TABLE` succeeded, `DBCC CHECKDB` = 0 errors, `DBCC CHECKCATALOG` = 0 errors). |
| `mtf.rs` | Updated in working tree | Added `SCIN` `database_name` extraction (`0x68..0x6C`) and truncated trailing `SFMB` detection (`pos + offset_to_first_event > bytes.len()`). |

---

## Remaining Work — Milestone 4 (Exact Step-by-Step Plan)

### Step 4.1 — Add `BakExportOptions` to `bak_writer.rs`
1. Add `pub struct BakExportOptions`:
   - `backup_name: Option<String>`
   - `backup_description: Option<String>`
   - `is_differential: bool`
   - `vlf_seq: u32` (default `42`)
   - `base_blk: u32` (default `288`, incremented per backup LSN so successive FULL backups have distinct `CheckpointLSN`s)
   - `database_backup_lsn: SqlLsn` (`SqlLsn::ZERO` for FULL; base FULL's `CheckpointLSN` for DIFFERENTIAL)
   - `user_name: String` (default `"sa"`)
   - `logical_data_name: Option<String>`, `physical_data_name: Option<String>`, `logical_log_name: Option<String>`, `physical_log_name: Option<String>`
2. Implement `export_database_to_sqlserver_bak_with_options(snapshot, table_rows, timestamp, opts)` and keep `export_database_to_sqlserver_bak` calling it with defaults.
3. Pass `opts.backup_name`, `opts.backup_description`, `opts.is_differential`, `opts.database_backup_lsn` into `MtfBackupSpec`.
4. Ensure `clean_room_sqlserver_bak_roundtrips_through_tsql_lite_mtf_and_mdf_readers` compiles with the new `MtfBackupSpec` fields (`backup_name`, `backup_description`, `is_differential`).

### Step 4.2 — Expose Public Rust API (`engine.rs` + `persistence/mod.rs`)
1. In `crates/tsql_lite_core/src/executor/database/persistence/mod.rs`:
   - Add `#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))] pub fn export_database_to_bak(&self, db_name: &str) -> Result<Vec<u8>, DbError>` (extracts snapshot + scans table rows + calls `bak_writer::export_database_to_sqlserver_bak`).
2. In `crates/tsql_lite_core/src/executor/database/engine.rs`:
   - Add `#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))] pub fn export_database_to_bak(&self, db_name: &str) -> Result<Vec<u8>, DbError>` forwarding to `self.db.export_database_to_bak(db_name)`.

### Step 4.3 — Wire `BACKUP DATABASE [db] TO DISK = N'*.bak'` in `backup.rs`
1. In `backup.rs::execute_backup_database`:
   - Keep `.sql` -> `tsql_export` and `.bacpac` -> `bacpac` paths unchanged.
   - For `.bak` paths:
     - Call `self.catalog.record_database_backup(&db_name, stmt.differential, stmt.copy_only)?` to enforce `Msg 3035` (DIFF without prior FULL) and obtain monotonically increasing `(first_lsn, last_lsn, checkpoint_lsn, database_backup_lsn)` sequence counters.
     - Map catalog LSN sequence `n` deterministically to valid SQL Server `SqlLsn { vlf: 42, blk: 288 + (n as u32) * 32, slot: 1 }` (and `SqlLsn::ZERO` when `n == 0`) so:
       - Every FULL backup gets a distinct valid SQL Server `CheckpointLSN`.
       - `WITH COPY_ONLY` does not advance the differential base LSN.
       - `WITH DIFFERENTIAL` sets `is_differential = true` and `database_backup_lsn` matching the base FULL's `CheckpointLSN` (`Msg 3136` triggers on mismatch!).
     - Call `bak_writer::export_database_to_sqlserver_bak_with_options(...)` and write bytes to `disk_path`.
   - In `backup.rs::headeronly_result` for `ParsedBackup::Mtf`:
     - Populate `r[38] = Value::Bit(true)` (`HasBackupChecksums`, since every MDF page carries a 32-bit `m_tornBits` checksum and every MTF block/stream carries a 16-bit XOR checksum).
   - Keep reading legacy `TSQLLITE_BAK` files in `read_and_validate_backup` for backward compatibility.
2. Verify all 13 existing tests in `crates/tsql_lite_core/tests/backup_restore.rs` pass (check `RESTORE HEADERONLY`, `FILELISTONLY`, `VERIFYONLY WITH CHECKSUM`, `MOVE`, `NORECOVERY -> DIFFERENTIAL -> RECOVERY`, `COPY_ONLY`, `Msg 3035/3013/3117/3136/3154`, and `truncated.bak` -> `*** INCOMPLETE ***`).
   - Note: In `backup.rs::execute_restore_database` for MTF `btype == 5` (DIFF), verify `lsn_i128_to_u64` compares `opts.restoring_checkpoint_lsn` with `header.database_backup_lsn` cleanly (already works because `42_000_000_028_800_001` fits in `u64`!).
   - Note: For `test_full_backup_inspect_and_restore_new_database`, verify `RESTORE FILELISTONLY` returns `Type = Char("D")`/`Char("L")` and `LogicalName = "AppSrc"`/`"AppSrc_log"`, and that `sales.Orders` + `sales.BigOrders` view restore cleanly!

### Step 4.4 — End-to-End Live SQL Server 2022 Differential Test (`sqlserver_differential.rs`)
Add `live_sqlserver_cleanroom_bak_roundtrip` (`#[ignore]`, runs via `./scripts/test-compat.sh`):
1. In `tsql-lite`: `CREATE DATABASE [CleanBakSrc]`, custom schema `app`, multi-table schema with all scalar types + 10 `BIT`s + `DECIMAL(38,10)` + `DATETIMEOFFSET` + `>10KB` `VARCHAR(MAX)`/`NVARCHAR(MAX)`/`VARBINARY(MAX)` LOBs + view + procedure.
2. Run `BACKUP DATABASE [CleanBakSrc] TO DISK = N'<shared>/clean_from_tsqllite.bak' WITH FORMAT, INIT;` directly in `tsql-lite`.
3. On **live SQL Server 2022**:
   - `RESTORE VERIFYONLY` -> valid
   - `RESTORE HEADERONLY` -> `DatabaseName = 'CleanBakSrc'`, `DatabaseVersion = 957`
   - `RESTORE FILELISTONLY` -> `CleanBakSrc` (D), `CleanBakSrc_log` (L)
   - `RESTORE DATABASE [CleanBakOnSS]` -> `ONLINE`
   - `DBCC CHECKDB ([CleanBakOnSS]) WITH ALL_ERRORMSGS, NO_INFOMSGS` -> 0 errors
   - `DBCC CHECKCATALOG ([CleanBakOnSS])` -> 0 errors
   - `SELECT` all 32+ columns & LOB lengths + `EXEC` proc -> exact match
   - `INSERT` a live row on SQL Server 2022
   - `BACKUP DATABASE [CleanBakOnSS] TO DISK = N'<shared>/clean_back_from_ss.bak' WITH FORMAT, INIT, COMPRESSION;`
4. Back in **`tsql-lite`**:
   - `RESTORE DATABASE [CleanBakRoundtrip] FROM DISK = N'<shared>/clean_back_from_ss.bak' WITH RECOVERY;`
   - `SELECT` every row (including the row inserted on SQL Server 2022!) and assert exact equality!

### Step 4.5 — Full Verification, Cleanup & PR
1. Run:
   - `cargo test -p tsql-lite-core --lib`
   - `cargo test -p tsql-lite-core --test backup_restore`
   - Full core suite (skipping the 4 documented timing/perf flakes in `AGENTS.md`)
   - `cargo test -p tsql-lite-wasm`
   - `cargo clippy -p tsql-lite-core -p tsql-lite-wasm --tests -- -D warnings`
   - `cargo check -p tsql-lite-wasm --target wasm32-unknown-unknown`
   - Live SQL Server 2022 run of `live_sqlserver_cleanroom_bak_roundtrip`
2. Remove temporary dev container `tsql_lite_bak_writer_dev` and `/var/folders/.../T/opencode/bak_spike`.
3. Commit and push `feat/sqlserver-bak-writer`, then open the PR targeting `main`.

---

## Verified Key SQL Server 2022 Invariants (Do Not Break)
- **MDF 8KB Page Checksum (`mdf_checksum.rs`):** 16 x 512B sectors XORed and rotated left by `15 - sector`, skipping `m_tornBits` at `0x3C..0x40`.
- **LDF 4KB Log Block Checksum (`mdf_log.rs`):** 8 x 512B sectors XORed and rotated left by `7 - sector`, skipping `0x18..0x1C`; `free_off = 0x48 + rec.len() + 2` with 2B slot `[0x48, 0x00]` immediately before `free_off`; parity `0x40` on sectors `1..7`, `0x48` on sector `7`, `0x06` at byte `4095`.
- **Extent 0 & 1 Layout:** Never leave the first page of an allocated extent zero-filled (`next_extent_hint` starts at `2`; Page 8 in extent 1 is allocated as an IAM page).
- **Page 6 (`DCM`):** Must have non-zero `m_lsn <= checkpoint_lsn` and `DCM[194] = 0x07` (extents 0..2).
- **Page 9 (`Boot`):** `dbi_firstSysIndexes` at rec offset `0x204` points to `sys.sysallocunits` (`obj=7`) `pg_first`; PVS rowset IDs at `0x66C` (`0x0100_0000_004C_0000`) and `0x674` (`0x0100_0000_004D_0000`).
- **System B-tree Root Levels:** `idx=1` clustered system roots (`obj=34, 41, 54, 55`) use `m_level = 0`, `page_type = 2`; `idx=0` (`obj=3, 5, 7`) and `idx=2` (`obj=41, 55`) roots use `m_level = 1`, `page_type = 2`.
- **`sys.sysobjvalues` (`obj=60`):** Must retain the 6 `valclass 7/10` rows (232 bytes) so post-restore `CREATE TABLE` works; its unused `LOB_DATA` alloc unit (`type = 2`) must have `(0, 0, 0, 0, 0, 0)`.
- **Non-clustered Sort Keys:**
  - `obj=64 idx=2` (`sysclsobjs`): `(name_lower, class, id)`
  - `obj=74 idx=1` (`syssingleobjrefs`): `(depid, class, depsubid)`
  - `obj=34 idx=2/3/4` (`sysschobjs`): `(nsclass, nsid, name_lower)`, `(name_lower, nsid, nsclass, id)`, `(pid, pclass, id)`

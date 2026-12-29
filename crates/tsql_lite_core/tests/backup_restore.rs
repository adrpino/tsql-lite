use std::fs;
use std::path::PathBuf;
use tsql_lite_core::{parse_batch, types::Value, DbError, Engine, QueryResult};

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tsql_lite_backup_test_{}_{}_{}",
        label,
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn exec(engine: &mut Engine, sql: &str) -> Option<QueryResult> {
    let stmts = parse_batch(sql).unwrap_or_else(|e| panic!("parse failed for `{sql}`: {e:?}"));
    engine
        .execute_batch(stmts)
        .unwrap_or_else(|e| panic!("execute failed for `{sql}`: {e:?}"))
}

fn query(engine: &mut Engine, sql: &str) -> QueryResult {
    exec(engine, sql).unwrap_or_else(|| panic!("expected result set for `{sql}`"))
}

fn exec_err(engine: &mut Engine, sql: &str) -> DbError {
    let stmts = parse_batch(sql).unwrap_or_else(|e| panic!("parse failed for `{sql}`: {e:?}"));
    engine
        .execute_batch(stmts)
        .expect_err(&format!("expected error for `{sql}`"))
}

fn assert_sql_err_number(err: &DbError, expected: i32) {
    match err {
        DbError::Custom { number, .. } => {
            assert_eq!(*number, expected, "unexpected SQL error number: {err:?}")
        }
        other => panic!("expected DbError::Custom({expected}), got {other:?}"),
    }
}

fn col_index(res: &QueryResult, name: &str) -> usize {
    res.columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case(name))
        .unwrap_or_else(|| panic!("column `{name}` not found in {:?}", res.columns))
}

fn sql_str(path: &std::path::Path) -> String {
    path.to_string_lossy().replace('\'', "''")
}

#[test]
fn test_full_backup_inspect_and_restore_new_database() {
    let dir = temp_dir("full_roundtrip");
    let bak = dir.join("app_full.bak");
    let bak_sql = sql_str(&bak);

    let mut engine = Engine::new();
    exec(
        &mut engine,
        "CREATE DATABASE AppSrc;
         USE AppSrc;
         CREATE SCHEMA sales;
         CREATE TABLE sales.Orders (Id INT PRIMARY KEY, Customer NVARCHAR(50), Amount INT);
         CREATE INDEX IX_Orders_Customer ON sales.Orders (Customer);
         INSERT INTO sales.Orders VALUES (1, 'Alice', 100), (2, 'Bob', 250);
         CREATE VIEW sales.BigOrders AS SELECT Id, Customer FROM sales.Orders WHERE Amount >= 200;",
    );

    exec(
        &mut engine,
        &format!(
            "USE master;
             BACKUP DATABASE [AppSrc] TO DISK = N'{bak_sql}'
             WITH COMPRESSION, CHECKSUM, INIT, FORMAT, STATS = 10,
                  NAME = N'AppSrc-Full', DESCRIPTION = N'Initial full backup';"
        ),
    );
    assert!(bak.exists(), "backup file should exist on disk");

    // RESTORE HEADERONLY
    let hdr = query(
        &mut engine,
        &format!("RESTORE HEADERONLY FROM DISK = N'{bak_sql}';"),
    );
    assert_eq!(hdr.rows.len(), 1);
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "BackupName")],
        Value::NVarChar("AppSrc-Full".to_string())
    );
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "BackupType")],
        Value::TinyInt(1)
    );
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "DatabaseName")],
        Value::NVarChar("AppSrc".to_string())
    );
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "HasBackupChecksums")],
        Value::Bit(true)
    );
    assert!(
        !hdr.rows[0][col_index(&hdr, "CompressedBackupSize")].is_null(),
        "CompressedBackupSize should be populated"
    );

    // RESTORE FILELISTONLY
    let fl = query(
        &mut engine,
        &format!("RESTORE FILELISTONLY FROM DISK = N'{bak_sql}';"),
    );
    assert_eq!(fl.rows.len(), 2);
    assert_eq!(
        fl.rows[0][col_index(&fl, "LogicalName")],
        Value::NVarChar("AppSrc".to_string())
    );
    assert_eq!(
        fl.rows[0][col_index(&fl, "Type")],
        Value::Char("D".to_string())
    );
    assert_eq!(
        fl.rows[1][col_index(&fl, "LogicalName")],
        Value::NVarChar("AppSrc_log".to_string())
    );
    assert_eq!(
        fl.rows[1][col_index(&fl, "Type")],
        Value::Char("L".to_string())
    );

    // RESTORE VERIFYONLY WITH CHECKSUM
    exec(
        &mut engine,
        &format!("RESTORE VERIFYONLY FROM DISK = N'{bak_sql}' WITH CHECKSUM;"),
    );

    // RESTORE DATABASE into a brand new database with MOVE
    let data_path = dir.join("AppDst.mdf");
    let log_path = dir.join("AppDst_log.ldf");
    exec(
        &mut engine,
        &format!(
            "RESTORE DATABASE [AppDst] FROM DISK = N'{bak_sql}'
             WITH MOVE N'AppSrc' TO N'{}',
                  MOVE N'AppSrc_log' TO N'{}',
                  RECOVERY, STATS = 5;",
            sql_str(&data_path),
            sql_str(&log_path)
        ),
    );

    // Verify restored data, view, and sys.master_files
    let rows = query(
        &mut engine,
        "USE AppDst; SELECT Id, Customer, Amount FROM sales.Orders ORDER BY Id;",
    );
    assert_eq!(rows.rows.len(), 2);
    assert_eq!(rows.rows[0][1], Value::NVarChar("Alice".to_string()));
    assert_eq!(rows.rows[1][2], Value::Int(250));

    let view_rows = query(&mut engine, "SELECT Customer FROM sales.BigOrders;");
    assert_eq!(view_rows.rows.len(), 1);
    assert_eq!(view_rows.rows[0][0], Value::NVarChar("Bob".to_string()));

    let mf = query(
        &mut engine,
        "SELECT name, physical_name, type_desc
         FROM sys.master_files
         WHERE database_id = DB_ID('AppDst')
         ORDER BY file_id;",
    );
    assert_eq!(mf.rows.len(), 2);
    assert_eq!(mf.rows[0][1], Value::NVarChar(data_path.to_string_lossy().to_string()));
    assert_eq!(mf.rows[1][1], Value::NVarChar(log_path.to_string_lossy().to_string()));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_full_norecovery_and_differential_restore_chain() {
    let dir = temp_dir("full_diff_chain");
    let full_bak = dir.join("chain_full.bak");
    let diff_bak = dir.join("chain_diff.bak");
    let full_sql = sql_str(&full_bak);
    let diff_sql = sql_str(&diff_bak);

    let mut engine = Engine::new();
    exec(
        &mut engine,
        "CREATE DATABASE ChainSrc;
         USE ChainSrc;
         CREATE TABLE Items (Id INT PRIMARY KEY, Name NVARCHAR(50));
         INSERT INTO Items VALUES (1, 'One'), (2, 'Two');",
    );

    // Take FULL backup
    exec(
        &mut engine,
        &format!("USE master; BACKUP DATABASE ChainSrc TO DISK = N'{full_sql}' WITH INIT;"),
    );

    // Take COPY_ONLY FULL backup — must NOT break the differential base LSN
    let copy_only_bak = dir.join("chain_copy_only.bak");
    exec(
        &mut engine,
        &format!(
            "BACKUP DATABASE ChainSrc TO DISK = N'{}' WITH COPY_ONLY, INIT;",
            sql_str(&copy_only_bak)
        ),
    );

    // Mutate source database
    exec(
        &mut engine,
        "USE ChainSrc;
         INSERT INTO Items VALUES (3, 'Three');
         UPDATE Items SET Name = 'Two-Updated' WHERE Id = 2;",
    );

    // Take DIFFERENTIAL backup
    exec(
        &mut engine,
        &format!(
            "USE master;
             BACKUP DATABASE ChainSrc TO DISK = N'{diff_sql}' WITH DIFFERENTIAL, CHECKSUM, INIT;"
        ),
    );

    // Verify HEADERONLY shows BackupType = 5 and DatabaseBackupLSN matches FULL's CheckpointLSN
    let full_hdr = query(
        &mut engine,
        &format!("RESTORE HEADERONLY FROM DISK = N'{full_sql}';"),
    );
    let diff_hdr = query(
        &mut engine,
        &format!("RESTORE HEADERONLY FROM DISK = N'{diff_sql}';"),
    );
    assert_eq!(
        diff_hdr.rows[0][col_index(&diff_hdr, "BackupType")],
        Value::TinyInt(5)
    );
    assert_eq!(
        diff_hdr.rows[0][col_index(&diff_hdr, "DatabaseBackupLSN")],
        full_hdr.rows[0][col_index(&full_hdr, "CheckpointLSN")]
    );

    // Restore FULL WITH NORECOVERY
    exec(
        &mut engine,
        &format!("RESTORE DATABASE ChainDst FROM DISK = N'{full_sql}' WITH NORECOVERY;"),
    );

    // Verify ChainDst is in RESTORING state (state = 1)
    let state = query(
        &mut engine,
        "SELECT state, state_desc FROM sys.databases WHERE name = 'ChainDst';",
    );
    assert_eq!(state.rows.len(), 1);
    assert_eq!(state.rows[0][0], Value::TinyInt(1));
    assert_eq!(state.rows[0][1], Value::VarChar("RESTORING".to_string()));

    // USE ChainDst must fail with Msg 927 while RESTORING
    let use_err = exec_err(&mut engine, "USE ChainDst;");
    assert_sql_err_number(&use_err, 927);

    // Restore DIFF WITH RECOVERY
    exec(
        &mut engine,
        &format!("RESTORE DATABASE ChainDst FROM DISK = N'{diff_sql}' WITH RECOVERY;"),
    );

    // Verify ChainDst is now ONLINE (state = 0)
    let state2 = query(
        &mut engine,
        "SELECT state, state_desc FROM sys.databases WHERE name = 'ChainDst';",
    );
    assert_eq!(state2.rows[0][0], Value::TinyInt(0));
    assert_eq!(state2.rows[0][1], Value::VarChar("ONLINE".to_string()));

    // Verify all rows including post-FULL mutations are present
    let rows = query(
        &mut engine,
        "USE ChainDst; SELECT Id, Name FROM Items ORDER BY Id;",
    );
    assert_eq!(rows.rows.len(), 3);
    assert_eq!(rows.rows[0][1], Value::NVarChar("One".to_string()));
    assert_eq!(rows.rows[1][1], Value::NVarChar("Two-Updated".to_string()));
    assert_eq!(rows.rows[2][1], Value::NVarChar("Three".to_string()));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_restore_with_recovery_only_and_replace() {
    let dir = temp_dir("recovery_and_replace");
    let bak = dir.join("rec.bak");
    let bak_sql = sql_str(&bak);

    let mut engine = Engine::new();
    exec(
        &mut engine,
        "CREATE DATABASE RecSrc;
         USE RecSrc;
         CREATE TABLE T (X INT);
         INSERT INTO T VALUES (42);
         USE master;",
    );
    exec(
        &mut engine,
        &format!("BACKUP DATABASE RecSrc TO DISK = N'{bak_sql}';"),
    );

    // Restore with NORECOVERY then bring online with RESTORE DATABASE ... WITH RECOVERY
    exec(
        &mut engine,
        &format!("RESTORE DATABASE RecDst FROM DISK = N'{bak_sql}' WITH NORECOVERY;"),
    );
    exec(&mut engine, "RESTORE DATABASE RecDst WITH RECOVERY;");
    let r = query(&mut engine, "USE RecDst; SELECT X FROM T;");
    assert_eq!(r.rows[0][0], Value::Int(42));

    // Restoring over existing ONLINE database without REPLACE must fail (Msg 3154)
    exec(&mut engine, "USE master;");
    let err = exec_err(
        &mut engine,
        &format!("RESTORE DATABASE RecDst FROM DISK = N'{bak_sql}';"),
    );
    assert_sql_err_number(&err, 3154);

    // With REPLACE succeeds
    exec(
        &mut engine,
        &format!("RESTORE DATABASE RecDst FROM DISK = N'{bak_sql}' WITH REPLACE;"),
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_backup_restore_lsn_and_corruption_errors() {
    let dir = temp_dir("errors");
    let missing = dir.join("does_not_exist.bak");
    let missing_sql = sql_str(&missing);

    let mut engine = Engine::new();
    exec(&mut engine, "CREATE DATABASE ErrDb;");

    // 1. Differential backup without prior FULL -> Msg 3035
    let diff_no_full = dir.join("diff_no_full.bak");
    let err = exec_err(
        &mut engine,
        &format!(
            "BACKUP DATABASE ErrDb TO DISK = N'{}' WITH DIFFERENTIAL;",
            sql_str(&diff_no_full)
        ),
    );
    assert_sql_err_number(&err, 3035);

    // 2. Missing file -> Msg 3013
    for sql in [
        format!("RESTORE HEADERONLY FROM DISK = N'{missing_sql}';"),
        format!("RESTORE FILELISTONLY FROM DISK = N'{missing_sql}';"),
        format!("RESTORE VERIFYONLY FROM DISK = N'{missing_sql}';"),
        format!("RESTORE DATABASE ErrDst FROM DISK = N'{missing_sql}';"),
    ] {
        let e = exec_err(&mut engine, &sql);
        assert_sql_err_number(&e, 3013);
    }

    // Create two FULL backups and a DIFF off the second FULL
    let full1 = dir.join("full1.bak");
    let full2 = dir.join("full2.bak");
    let diff2 = dir.join("diff2.bak");
    exec(
        &mut engine,
        &format!("BACKUP DATABASE ErrDb TO DISK = N'{}';", sql_str(&full1)),
    );
    exec(
        &mut engine,
        &format!("BACKUP DATABASE ErrDb TO DISK = N'{}';", sql_str(&full2)),
    );
    exec(
        &mut engine,
        &format!(
            "BACKUP DATABASE ErrDb TO DISK = N'{}' WITH DIFFERENTIAL;",
            sql_str(&diff2)
        ),
    );

    // 3. DIFF restore onto ONLINE database -> Msg 3117
    exec(&mut engine, "CREATE DATABASE OnlineDst;");
    let err = exec_err(
        &mut engine,
        &format!(
            "RESTORE DATABASE OnlineDst FROM DISK = N'{}' WITH RECOVERY;",
            sql_str(&diff2)
        ),
    );
    assert_sql_err_number(&err, 3117);

    // 4. DIFF restore whose base LSN does not match restored FULL -> Msg 3136
    exec(
        &mut engine,
        &format!(
            "RESTORE DATABASE MismatchDst FROM DISK = N'{}' WITH NORECOVERY;",
            sql_str(&full1)
        ),
    );
    let err = exec_err(
        &mut engine,
        &format!(
            "RESTORE DATABASE MismatchDst FROM DISK = N'{}' WITH RECOVERY;",
            sql_str(&diff2)
        ),
    );
    assert_sql_err_number(&err, 3136);

    // 5. Truncated backup file -> HEADERONLY returns '*** INCOMPLETE ***', others Msg 3013
    let raw = fs::read(&full1).expect("read full1");
    let truncated = dir.join("truncated.bak");
    fs::write(&truncated, &raw[..raw.len() - 10]).expect("write truncated");
    let trunc_sql = sql_str(&truncated);

    let hdr = query(
        &mut engine,
        &format!("RESTORE HEADERONLY FROM DISK = N'{trunc_sql}';"),
    );
    assert_eq!(hdr.rows.len(), 1);
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "BackupName")],
        Value::NVarChar("*** INCOMPLETE ***".to_string())
    );
    assert_sql_err_number(
        &exec_err(
            &mut engine,
            &format!("RESTORE VERIFYONLY FROM DISK = N'{trunc_sql}' WITH CHECKSUM;"),
        ),
        3013,
    );
    assert_sql_err_number(
        &exec_err(
            &mut engine,
            &format!("RESTORE FILELISTONLY FROM DISK = N'{trunc_sql}';"),
        ),
        3013,
    );

    // 6. Bit-flipped backup file -> HEADERONLY returns '*** INCOMPLETE ***', VERIFYONLY Msg 3013
    let mut corrupt_bytes = raw.clone();
    let mid = corrupt_bytes.len() / 2;
    corrupt_bytes[mid] ^= 0xFF;
    let corrupt = dir.join("corrupt.bak");
    fs::write(&corrupt, &corrupt_bytes).expect("write corrupt");
    let corrupt_sql = sql_str(&corrupt);

    let hdr2 = query(
        &mut engine,
        &format!("RESTORE HEADERONLY FROM DISK = N'{corrupt_sql}';"),
    );
    assert_eq!(
        hdr2.rows[0][col_index(&hdr2, "BackupName")],
        Value::NVarChar("*** INCOMPLETE ***".to_string())
    );
    assert_sql_err_number(
        &exec_err(
            &mut engine,
            &format!("RESTORE VERIFYONLY FROM DISK = N'{corrupt_sql}' WITH CHECKSUM;"),
        ),
        3013,
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_variable_paths_sp_executesql_and_supporting_dmvs_and_procs() {
    let dir = temp_dir("dmvs_and_vars");
    let bak = dir.join("var_test.bak");
    let bak_sql = sql_str(&bak);

    let mut engine = Engine::new();
    exec(
        &mut engine,
        "CREATE DATABASE VarDb;
         ALTER DATABASE VarDb SET RECOVERY SIMPLE WITH NO_WAIT;
         USE VarDb;
         DBCC SHRINKFILE ('VarDb_log', 1);
         USE master;",
    );

    // Parameterized variable path & DB name
    exec(
        &mut engine,
        &format!(
            "DECLARE @db SYSNAME = N'VarDb';
             DECLARE @p NVARCHAR(400) = N'{bak_sql}';
             BACKUP DATABASE @db TO DISK = @p WITH INIT;
             RESTORE VERIFYONLY FROM DISK = @p;"
        ),
    );
    assert!(bak.exists());

    // SERVERPROPERTY default paths
    let props = query(
        &mut engine,
        "SELECT SERVERPROPERTY('InstanceDefaultDataPath'),
                SERVERPROPERTY('InstanceDefaultLogPath'),
                SERVERPROPERTY('InstanceDefaultBackupPath');",
    );
    assert_eq!(props.rows.len(), 1);
    assert!(!props.rows[0][0].is_null());
    assert!(!props.rows[0][1].is_null());
    assert!(!props.rows[0][2].is_null());

    // sys.master_files + CROSS APPLY sys.dm_os_volume_stats
    let vol = query(
        &mut engine,
        "SELECT mf.name, vs.volume_mount_point, vs.total_bytes, vs.available_bytes
         FROM sys.master_files AS mf
         CROSS APPLY sys.dm_os_volume_stats(mf.database_id, mf.file_id) AS vs
         WHERE mf.database_id = DB_ID('VarDb');",
    );
    assert_eq!(vol.rows.len(), 2);
    assert!(!vol.rows[0][1].is_null());

    // sys.xp_delete_files removes matching glob and preserves non-matching files
    let keep = dir.join("keep.txt");
    fs::write(&keep, b"keep").expect("write keep");
    let glob_pattern = sql_str(&dir.join("*.bak"));
    exec(
        &mut engine,
        &format!("EXEC master.sys.xp_delete_files N'{glob_pattern}';"),
    );
    assert!(!bak.exists(), "xp_delete_files should remove *.bak");
    assert!(keep.exists(), "xp_delete_files should keep non-matching files");

    let _ = fs::remove_dir_all(&dir);
}

// ── MTF 1.0 (Microsoft SQL Server .bak) clean-room parser tests ──

fn encode_mtf_datetime(y: u16, mo: u8, d: u8, h: u8, mi: u8, s: u8) -> [u8; 5] {
    let v: u64 = (((y as u64) & 0x3FFF) << 26)
        | (((mo as u64) & 0x0F) << 22)
        | (((d as u64) & 0x1F) << 17)
        | (((h as u64) & 0x1F) << 12)
        | (((mi as u64) & 0x3F) << 6)
        | ((s as u64) & 0x3F);
    [
        ((v >> 32) & 0xFF) as u8,
        ((v >> 24) & 0xFF) as u8,
        ((v >> 16) & 0xFF) as u8,
        ((v >> 8) & 0xFF) as u8,
        (v & 0xFF) as u8,
    ]
}

fn mtf_xor(bytes: &[u8]) -> u16 {
    let mut sum = 0u16;
    for c in bytes.as_chunks::<2>().0 {
        sum ^= u16::from_le_bytes(*c);
    }
    sum
}

fn encode_utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}

fn build_mtf_dblk(
    tag: &[u8; 4],
    fixed_len: usize,
    flb: usize,
    strings: &[(usize, &str)],
    fill_fixed: impl FnOnce(&mut [u8]),
    streams: &[(&[u8; 4], &[u8])],
) -> Vec<u8> {
    let mut blk = vec![0u8; fixed_len.max(52)];
    blk[0..4].copy_from_slice(tag);
    blk[48] = 2; // UTF-16LE strings
    fill_fixed(&mut blk);

    // Append strings and write MTF_TAPE_ADDRESS (size: u16, offset: u16)
    for &(addr_off, text) in strings {
        let off = blk.len() as u16;
        let enc = encode_utf16le(text);
        let sz = enc.len() as u16;
        blk[addr_off..addr_off + 2].copy_from_slice(&sz.to_le_bytes());
        blk[addr_off + 2..addr_off + 4].copy_from_slice(&off.to_le_bytes());
        blk.extend_from_slice(&enc);
    }
    // 4-byte align before first stream
    while !blk.len().is_multiple_of(4) {
        blk.push(0);
    }
    let first_event = blk.len() as u16;
    blk[8..10].copy_from_slice(&first_event.to_le_bytes());
    let cksum = mtf_xor(&blk[0..50]);
    blk[50..52].copy_from_slice(&cksum.to_le_bytes());

    // Append streams
    for &(sid, payload) in streams {
        let mut shdr = [0u8; 22];
        shdr[0..4].copy_from_slice(sid);
        shdr[8..16].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        let sck = mtf_xor(&shdr[0..20]);
        shdr[20..22].copy_from_slice(&sck.to_le_bytes());
        blk.extend_from_slice(&shdr);
        blk.extend_from_slice(payload);
        while !blk.len().is_multiple_of(4) {
            blk.push(0);
        }
    }

    // Emit SPAD stream to align to next FLB boundary
    let cur = blk.len();
    let target = (cur + 22).div_ceil(flb) * flb;
    let pad_len = target - (cur + 22);
    let mut spad = [0u8; 22];
    spad[0..4].copy_from_slice(b"SPAD");
    spad[8..16].copy_from_slice(&(pad_len as u64).to_le_bytes());
    let sck = mtf_xor(&spad[0..20]);
    spad[20..22].copy_from_slice(&sck.to_le_bytes());
    blk.extend_from_slice(&spad);
    blk.resize(target, 0);
    blk
}

fn build_sample_sqlserver_mtf_bak() -> Vec<u8> {
    let flb = 1024usize;
    let mut out = Vec::new();

    // 1. TAPE header
    out.extend_from_slice(&build_mtf_dblk(
        b"TAPE",
        0x5E,
        flb,
        &[(0x44, "SQLServerMedia"), (0x50, "Microsoft SQL Server")],
        |b| {
            b[0x54..0x56].copy_from_slice(&(flb as u16).to_le_bytes());
            b[0x5D] = 1; // MTF major version
        },
        &[],
    ));

    // 2. Backup Set #1 (SSET + VOLB + MQDA stream + ESET)
    let mqda_data = vec![0xABu8; 16384]; // 2 x 8KB pages
    out.extend_from_slice(&build_mtf_dblk(
        b"SSET",
        0x62,
        flb,
        &[
            (0x40, "ProdDb-Full Database Backup"),
            (0x44, "Nightly full"),
            (0x4C, "CONTOSO\\sqlsvc"),
        ],
        |b| {
            b[0x3E..0x40].copy_from_slice(&1u16.to_le_bytes()); // Position = 1
            b[0x58..0x5D].copy_from_slice(&encode_mtf_datetime(2026, 6, 15, 2, 30, 0));
            b[0x5D] = 16; // SQL Server 2022 major
            b[0x5E] = 0;
        },
        &[(b"MQDA", &mqda_data)],
    ));
    out.extend_from_slice(&build_mtf_dblk(
        b"VOLB",
        0x48,
        flb,
        &[(0x3C, "ProdDb"), (0x40, "SQLPROD01")],
        |_| {},
        &[],
    ));
    out.extend_from_slice(&build_mtf_dblk(
        b"ESET",
        0x54,
        flb,
        &[],
        |b| {
            b[0x4C..0x51].copy_from_slice(&encode_mtf_datetime(2026, 6, 15, 2, 35, 0));
        },
        &[],
    ));

    // 3. Backup Set #2 on same media
    out.extend_from_slice(&build_mtf_dblk(
        b"SSET",
        0x62,
        flb,
        &[
            (0x40, "ProdDb-Second Backup"),
            (0x44, "Second set"),
            (0x4C, "sa"),
        ],
        |b| {
            b[0x3E..0x40].copy_from_slice(&2u16.to_le_bytes()); // Position = 2
            b[0x58..0x5D].copy_from_slice(&encode_mtf_datetime(2026, 6, 15, 14, 0, 0));
            b[0x5D] = 16;
        },
        &[(b"MQDA", &[0u8; 8192])],
    ));
    out.extend_from_slice(&build_mtf_dblk(
        b"ESET",
        0x54,
        flb,
        &[],
        |b| {
            b[0x4C..0x51].copy_from_slice(&encode_mtf_datetime(2026, 6, 15, 14, 2, 0));
        },
        &[],
    ));

    out
}

#[test]
fn test_mtf_sql_server_bak_headeronly_filelistonly_and_verifyonly() {
    let dir = temp_dir("mtf_sqlserver");
    let bak = dir.join("sqlserver_real_mtf.bak");
    let mtf_bytes = build_sample_sqlserver_mtf_bak();
    fs::write(&bak, &mtf_bytes).expect("write mtf bak");
    let bak_sql = sql_str(&bak);

    let mut engine = Engine::new();

    // RESTORE HEADERONLY returns both backup sets on the MTF media
    let hdr = query(
        &mut engine,
        &format!("RESTORE HEADERONLY FROM DISK = N'{bak_sql}';"),
    );
    assert_eq!(hdr.rows.len(), 2);
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "BackupName")],
        Value::NVarChar("ProdDb-Full Database Backup".to_string())
    );
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "DatabaseName")],
        Value::NVarChar("ProdDb".to_string())
    );
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "ServerName")],
        Value::NVarChar("SQLPROD01".to_string())
    );
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "UserName")],
        Value::NVarChar("CONTOSO\\sqlsvc".to_string())
    );
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "Position")],
        Value::SmallInt(1)
    );
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "BackupSize")],
        Value::BigInt(16384)
    );
    assert_eq!(
        hdr.rows[1][col_index(&hdr, "Position")],
        Value::SmallInt(2)
    );

    // RESTORE FILELISTONLY returns data + log file entries
    let fl = query(
        &mut engine,
        &format!("RESTORE FILELISTONLY FROM DISK = N'{bak_sql}';"),
    );
    assert_eq!(fl.rows.len(), 2);
    assert_eq!(
        fl.rows[0][col_index(&fl, "LogicalName")],
        Value::NVarChar("ProdDb".to_string())
    );

    // RESTORE VERIFYONLY validates MTF block & stream checksums
    exec(
        &mut engine,
        &format!("RESTORE VERIFYONLY FROM DISK = N'{bak_sql}';"),
    );

    // RESTORE DATABASE reports clear Msg 3013 explaining MDF page restore is not yet implemented
    let restore_err = exec_err(
        &mut engine,
        &format!("RESTORE DATABASE ProdDbCopy FROM DISK = N'{bak_sql}';"),
    );
    assert_sql_err_number(&restore_err, 3013);

    // Corrupt a byte in the TAPE header -> checksum mismatch -> HEADERONLY '*** INCOMPLETE ***', VERIFYONLY Msg 3013
    let mut bad = mtf_bytes.clone();
    bad[10] ^= 0xFF;
    let bad_bak = dir.join("sqlserver_corrupt_mtf.bak");
    fs::write(&bad_bak, &bad).expect("write corrupt mtf");
    let bad_sql = sql_str(&bad_bak);

    let bad_hdr = query(
        &mut engine,
        &format!("RESTORE HEADERONLY FROM DISK = N'{bad_sql}';"),
    );
    assert_eq!(
        bad_hdr.rows[0][col_index(&bad_hdr, "BackupName")],
        Value::NVarChar("*** INCOMPLETE ***".to_string())
    );
    assert_sql_err_number(
        &exec_err(
            &mut engine,
            &format!("RESTORE VERIFYONLY FROM DISK = N'{bad_sql}';"),
        ),
        3013,
    );

    let _ = fs::remove_dir_all(&dir);
}

// ── End-to-end MTF + 8KB MDF page RESTORE DATABASE test ──

fn build_mdf_primary_record(
    fixed_data: &[u8],
    num_cols: u16,
    null_cols: &[usize],
    var_cols: &[&[u8]],
) -> Vec<u8> {
    let mut status_a: u8 = 0x10; // has_null_bitmap
    if !var_cols.is_empty() {
        status_a |= 0x20; // has_var_cols
    }
    let fixed_end = (4 + fixed_data.len()) as u16;
    let mut rec = Vec::new();
    rec.push(status_a);
    rec.push(0x00); // status_b
    rec.extend_from_slice(&fixed_end.to_le_bytes());
    rec.extend_from_slice(fixed_data);

    // Null bitmap
    rec.extend_from_slice(&num_cols.to_le_bytes());
    let mut bm = vec![0u8; (num_cols as usize).div_ceil(8)];
    for &c in null_cols {
        bm[c / 8] |= 1 << (c % 8);
    }
    rec.extend_from_slice(&bm);

    // Variable columns
    if !var_cols.is_empty() {
        rec.extend_from_slice(&(var_cols.len() as u16).to_le_bytes());
        let var_data_start = rec.len() + var_cols.len() * 2;
        let mut cursor = var_data_start;
        for v in var_cols {
            cursor += v.len();
            rec.extend_from_slice(&(cursor as u16).to_le_bytes());
        }
        for v in var_cols {
            rec.extend_from_slice(v);
        }
    }
    rec
}

fn build_mdf_data_page(obj_id: u32, index_id: u16, page_id: u32, records: &[Vec<u8>]) -> Vec<u8> {
    let mut page = vec![0u8; 8192];
    page[0] = 1; // m_headerVersion
    page[1] = 1; // m_type = DATA_PAGE
    page[3] = 0; // m_level = 0 (leaf)
    page[6..8].copy_from_slice(&index_id.to_le_bytes());
    page[22..24].copy_from_slice(&(records.len() as u16).to_le_bytes());
    page[24..28].copy_from_slice(&obj_id.to_le_bytes());
    page[32..36].copy_from_slice(&page_id.to_le_bytes());
    page[36..38].copy_from_slice(&1u16.to_le_bytes()); // m_fileId = 1

    let mut cur = 96usize;
    for (i, rec) in records.iter().enumerate() {
        page[cur..cur + rec.len()].copy_from_slice(rec);
        let slot_pos = 8192 - 2 * (i + 1);
        page[slot_pos..slot_pos + 2].copy_from_slice(&(cur as u16).to_le_bytes());
        cur += rec.len();
    }
    page
}

#[test]
fn test_mtf_mdf_page_restore_database_end_to_end() {
    let dir = temp_dir("mtf_mdf_e2e");
    let bak = dir.join("real_mdf_pages.bak");

    let user_table_id: i32 = 1001;
    let rowset_id: i64 = 72057594043105280;
    let page_obj_id: u32 = 777;
    let page_index_id: u16 = 1;
    let alloc_unit_id: u64 = ((page_index_id as u64) << 48) | ((page_obj_id as u64) << 16);

    // 1. sys.sysschobjs (m_objId = 34): table dbo.Users (id = 1001, nsid = 1, type = "U ")
    let mut sch_fixed = vec![0u8; 44];
    sch_fixed[0..4].copy_from_slice(&user_table_id.to_le_bytes());
    sch_fixed[4..8].copy_from_slice(&1i32.to_le_bytes()); // dbo
    sch_fixed[13..15].copy_from_slice(b"U ");
    let sch_rec = build_mdf_primary_record(&sch_fixed, 12, &[], &[&encode_utf16le("Users")]);
    let page_sysschobjs = build_mdf_data_page(34, 1, 10, &[sch_rec]);

    // 2. sys.syscolpars (m_objId = 41): Id INT, Age SMALLINT, Active BIT, Score BIGINT, Name NVARCHAR(50), Email VARCHAR(100)
    let make_col = |colid: i32, xtype: u8, length: i16, nullable: bool, name: &str| {
        let mut f = vec![0u8; 41];
        f[0..4].copy_from_slice(&user_table_id.to_le_bytes());
        f[4..6].copy_from_slice(&0i16.to_le_bytes()); // number = 0
        f[6..10].copy_from_slice(&colid.to_le_bytes());
        f[10] = xtype;
        f[15..17].copy_from_slice(&length.to_le_bytes());
        f[23..27].copy_from_slice(&(if nullable { 1i32 } else { 0i32 }).to_le_bytes());
        build_mdf_primary_record(&f, 15, &[], &[&encode_utf16le(name)])
    };
    let col_recs = vec![
        make_col(1, 56, 4, false, "Id"),
        make_col(2, 52, 2, true, "Age"),
        make_col(3, 104, 1, false, "Active"),
        make_col(4, 127, 8, true, "Score"),
        make_col(5, 231, 100, false, "Name"),
        make_col(6, 167, 100, true, "Email"),
    ];
    let page_syscolpars = build_mdf_data_page(41, 1, 11, &col_recs);

    // 3. sys.sysrowsets (m_objId = 5) & sys.sysallocunits (m_objId = 7)
    let mut rs_fixed = vec![0u8; 20];
    rs_fixed[0..8].copy_from_slice(&rowset_id.to_le_bytes());
    rs_fixed[9..13].copy_from_slice(&user_table_id.to_le_bytes());
    rs_fixed[13..17].copy_from_slice(&1i32.to_le_bytes()); // clustered index
    let page_sysrowsets =
        build_mdf_data_page(5, 1, 12, &[build_mdf_primary_record(&rs_fixed, 5, &[], &[])]);

    let mut au_fixed = vec![0u8; 20];
    au_fixed[0..8].copy_from_slice(&alloc_unit_id.to_le_bytes());
    au_fixed[8] = 1; // IN_ROW_DATA
    au_fixed[9..17].copy_from_slice(&rowset_id.to_le_bytes());
    let page_sysallocunits =
        build_mdf_data_page(7, 1, 13, &[build_mdf_primary_record(&au_fixed, 4, &[], &[])]);

    // 4. User data page for dbo.Users with 2 rows (including NULLs + packed BIT)
    let mut row1_fixed = Vec::new();
    row1_fixed.extend_from_slice(&1i32.to_le_bytes()); // Id = 1
    row1_fixed.extend_from_slice(&30i16.to_le_bytes()); // Age = 30
    row1_fixed.push(0x01); // Active = 1 (bit 0)
    row1_fixed.extend_from_slice(&100000i64.to_le_bytes()); // Score = 100000
    let row1 = build_mdf_primary_record(
        &row1_fixed,
        6,
        &[],
        &[&encode_utf16le("Alice"), b"alice@example.com"],
    );

    let mut row2_fixed = Vec::new();
    row2_fixed.extend_from_slice(&2i32.to_le_bytes()); // Id = 2
    row2_fixed.extend_from_slice(&0i16.to_le_bytes()); // Age = NULL
    row2_fixed.push(0x00); // Active = 0
    row2_fixed.extend_from_slice(&500i64.to_le_bytes()); // Score = 500
    let row2 = build_mdf_primary_record(
        &row2_fixed,
        6,
        &[1, 5], // Age & Email are NULL
        &[&encode_utf16le("Bob"), b""],
    );

    let page_users = build_mdf_data_page(page_obj_id, page_index_id, 100, &[row1, row2]);

    // Concatenate all 8KB pages into the MTF MQDA stream
    let mut mqda = Vec::new();
    mqda.extend_from_slice(&page_sysschobjs);
    mqda.extend_from_slice(&page_syscolpars);
    mqda.extend_from_slice(&page_sysrowsets);
    mqda.extend_from_slice(&page_sysallocunits);
    mqda.extend_from_slice(&page_users);

    let flb = 1024usize;
    let mut mtf_bak = Vec::new();
    mtf_bak.extend_from_slice(&build_mtf_dblk(
        b"TAPE",
        0x5E,
        flb,
        &[(0x44, "MdfE2EMedia"), (0x50, "Microsoft SQL Server")],
        |b| {
            b[0x54..0x56].copy_from_slice(&(flb as u16).to_le_bytes());
            b[0x5D] = 1;
        },
        &[],
    ));
    mtf_bak.extend_from_slice(&build_mtf_dblk(
        b"SSET",
        0x62,
        flb,
        &[(0x40, "MdfDemo-Full"), (0x4C, "sa")],
        |b| {
            b[0x3E..0x40].copy_from_slice(&1u16.to_le_bytes());
            b[0x58..0x5D].copy_from_slice(&encode_mtf_datetime(2026, 6, 15, 12, 0, 0));
            b[0x5D] = 16;
        },
        &[(b"MQDA", &mqda)],
    ));
    mtf_bak.extend_from_slice(&build_mtf_dblk(
        b"VOLB",
        0x48,
        flb,
        &[(0x3C, "MdfDemo"), (0x40, "SQL2022")],
        |_| {},
        &[],
    ));
    mtf_bak.extend_from_slice(&build_mtf_dblk(b"ESET", 0x54, flb, &[], |_| {}, &[]));

    fs::write(&bak, &mtf_bak).expect("write mtf+mdf bak");
    let bak_sql = sql_str(&bak);

    // Restore directly into tsql-lite and query dbo.Users!
    let mut engine = Engine::new();
    exec(
        &mut engine,
        &format!("RESTORE DATABASE MdfRestored FROM DISK = N'{bak_sql}' WITH RECOVERY;"),
    );

    let res = query(
        &mut engine,
        "USE MdfRestored; SELECT Id, Age, Active, Score, Name, Email FROM dbo.Users ORDER BY Id;",
    );
    assert_eq!(res.rows.len(), 2);
    assert_eq!(res.rows[0][0], Value::Int(1));
    assert_eq!(res.rows[0][1], Value::SmallInt(30));
    assert_eq!(res.rows[0][2], Value::Bit(true));
    assert_eq!(res.rows[0][3], Value::BigInt(100000));
    assert_eq!(res.rows[0][4], Value::NVarChar("Alice".to_string()));
    assert_eq!(res.rows[0][5], Value::VarChar("alice@example.com".to_string()));

    assert_eq!(res.rows[1][0], Value::Int(2));
    assert_eq!(res.rows[1][1], Value::Null);
    assert_eq!(res.rows[1][2], Value::Bit(false));
    assert_eq!(res.rows[1][3], Value::BigInt(500));
    assert_eq!(res.rows[1][4], Value::NVarChar("Bob".to_string()));
    assert_eq!(res.rows[1][5], Value::Null);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_export_tsql_script_and_bacpac_roundtrip() {
    let dir = temp_dir("export_phase2");
    let sql_path = dir.join("export.sql");
    let bacpac_path = dir.join("export.bacpac");
    let sql_path_s = sql_str(&sql_path);
    let bacpac_path_s = sql_str(&bacpac_path);

    let mut engine = Engine::new();
    exec(
        &mut engine,
        "CREATE DATABASE ExportSrc;
         USE ExportSrc;
         CREATE SCHEMA sales;
         CREATE TABLE sales.Customers (
             Id INT IDENTITY(1,1) PRIMARY KEY,
             Name NVARCHAR(100) NOT NULL,
             Balance DECIMAL(18,2) NOT NULL,
             Notes NVARCHAR(MAX) NULL,
             RawData VARBINARY(MAX) NULL
         );
         INSERT INTO sales.Customers (Name, Balance, Notes, RawData)
         VALUES (N'O''Brien', 1234.56, REPLICATE(N'Z', 9000), 0xDEADBEEF);
         INSERT INTO sales.Customers (Name, Balance, Notes, RawData)
         VALUES (N'Bob', -50.25, NULL, NULL);",
    );
    exec(&mut engine, "USE ExportSrc;");
    exec(
        &mut engine,
        "CREATE VIEW sales.vCustomers AS SELECT Id, Name, Balance FROM sales.Customers;",
    );
    exec(
        &mut engine,
        "CREATE PROCEDURE sales.uspGetCustomer @Id INT AS
         BEGIN
             SELECT Id, Name FROM sales.Customers WHERE Id = @Id;
         END;",
    );

    // 1. Export to .sql via BACKUP DATABASE and verify script replays cleanly into a fresh DB
    exec(
        &mut engine,
        &format!("BACKUP DATABASE ExportSrc TO DISK = N'{sql_path_s}';"),
    );
    let script = fs::read_to_string(&sql_path).expect("read exported .sql");
    assert!(script.contains("CREATE SCHEMA [sales];"));
    assert!(script.contains("CREATE TABLE [sales].[Customers]"));
    assert!(script.contains("SET IDENTITY_INSERT [sales].[Customers] ON;"));
    assert!(script.contains("N'O''Brien'"));
    assert!(script.contains("0xDEADBEEF"));

    // Also verify Engine::export_database_to_tsql_script matches
    let api_script = engine
        .export_database_to_tsql_script("ExportSrc")
        .expect("api tsql export");
    assert_eq!(script, api_script);

    // Replay GO-delimited batches into a fresh database
    exec(&mut engine, "CREATE DATABASE ReplayedSql;");
    for batch in script.split("\nGO\n") {
        let trimmed = batch.trim();
        if trimmed.is_empty() || trimmed.starts_with("--") && !trimmed.contains('\n') {
            continue;
        }
        exec(&mut engine, &format!("USE ReplayedSql;\n{trimmed}"));
    }
    let replayed = query(
        &mut engine,
        "USE ReplayedSql; SELECT Id, Name, LEN(Notes), DATALENGTH(RawData) FROM sales.Customers ORDER BY Id;",
    );
    assert_eq!(replayed.rows.len(), 2);
    assert_eq!(replayed.rows[0][0], Value::Int(1));
    assert_eq!(replayed.rows[0][1], Value::NVarChar("O'Brien".into()));
    assert_eq!(replayed.rows[0][2], Value::Int(9000));
    assert_eq!(replayed.rows[0][3], Value::Int(4));

    // 2. Export to .bacpac via BACKUP DATABASE, inspect, verify, and restore
    exec(
        &mut engine,
        &format!("BACKUP DATABASE ExportSrc TO DISK = N'{bacpac_path_s}';"),
    );
    let hdr = query(
        &mut engine,
        &format!("RESTORE HEADERONLY FROM DISK = N'{bacpac_path_s}';"),
    );
    assert_eq!(hdr.rows.len(), 1);
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "DatabaseName")],
        Value::NVarChar("ExportSrc".into())
    );
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "BackupTypeDescription")],
        Value::NVarChar("BACPAC".into())
    );
    exec(
        &mut engine,
        &format!("RESTORE VERIFYONLY FROM DISK = N'{bacpac_path_s}';"),
    );
    exec(
        &mut engine,
        &format!("RESTORE DATABASE RestoredBacpac FROM DISK = N'{bacpac_path_s}' WITH RECOVERY;"),
    );

    let bres = query(
        &mut engine,
        "USE RestoredBacpac; SELECT Id, Name, LEN(Notes), DATALENGTH(RawData) FROM sales.Customers ORDER BY Id;",
    );
    assert_eq!(bres.rows.len(), 2);
    assert_eq!(bres.rows[0][1], Value::NVarChar("O'Brien".into()));
    assert_eq!(bres.rows[0][2], Value::Int(9000));
    assert_eq!(bres.rows[0][3], Value::Int(4));
    assert_eq!(bres.rows[1][2], Value::Null);

    let vres = query(
        &mut engine,
        "USE RestoredBacpac; SELECT Id, Name FROM sales.vCustomers ORDER BY Id;",
    );
    assert_eq!(vres.rows.len(), 2);

    let pres = query(
        &mut engine,
        "USE RestoredBacpac; EXEC sales.uspGetCustomer @Id = 1;",
    );
    assert_eq!(pres.rows.len(), 1);
    assert_eq!(pres.rows[0][1], Value::NVarChar("O'Brien".into()));

    // 3. Also verify Engine::export_database_to_bacpac / import_database_from_bacpac in-memory API
    let mem_bacpac = engine
        .export_database_to_bacpac("ExportSrc")
        .expect("in-memory bacpac export");
    engine
        .import_database_from_bacpac("MemBacpacDb", &mem_bacpac)
        .expect("in-memory bacpac import");
    let mres = query(
        &mut engine,
        "USE MemBacpacDb; SELECT COUNT(*) FROM sales.Customers;",
    );
    assert_eq!(mres.rows[0][0], Value::BigInt(2));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_pr31_bug1_mtf_diff_headeronly_differential_base_lsn_column() {
    let dir = temp_dir("pr31_bug1");
    let bak = dir.join("diff_mqci.bak");

    // Build minimal valid MTF 1.0 backup with MQCI SCIN marking DIFF (0x0800) + DatabaseBackupLSN
    let mut scin = vec![0u8; 100];
    scin[0..4].copy_from_slice(b"SCIN");
    scin[4..8].copy_from_slice(&100u32.to_le_bytes());
    scin[8..12].copy_from_slice(&0x0000_0a00u32.to_le_bytes()); // DIFF bit 0x0800
    scin[62..66].copy_from_slice(&42u32.to_le_bytes());
    scin[66..70].copy_from_slice(&712u32.to_le_bytes());
    scin[70..72].copy_from_slice(&1u16.to_le_bytes());

    let flb = 1024usize;
    let mut mtf = Vec::new();
    mtf.extend_from_slice(&build_mtf_dblk(
        b"TAPE",
        0x5E,
        flb,
        &[(0x44, "Media"), (0x50, "Microsoft SQL Server")],
        |b| {
            b[0x54..0x56].copy_from_slice(&(flb as u16).to_le_bytes());
            b[0x5D] = 1;
        },
        &[],
    ));
    mtf.extend_from_slice(&build_mtf_dblk(
        b"SSET",
        0x62,
        flb,
        &[(0x40, "DiffSet"), (0x4C, "sa")],
        |b| {
            b[0x3E..0x40].copy_from_slice(&1u16.to_le_bytes());
            b[0x58..0x5D].copy_from_slice(&encode_mtf_datetime(2026, 6, 15, 2, 30, 0));
            b[0x5D] = 16;
        },
        &[(b"MQCI", &scin), (b"MQDA", &[0u8; 8192])],
    ));
    mtf.extend_from_slice(&build_mtf_dblk(
        b"VOLB",
        0x48,
        flb,
        &[(0x3C, "ProdDb"), (0x40, "SQL01")],
        |_| {},
        &[],
    ));
    mtf.extend_from_slice(&build_mtf_dblk(b"ESET", 0x54, flb, &[], |_| {}, &[]));

    fs::write(&bak, &mtf).expect("write diff mtf");
    let bak_sql = sql_str(&bak);

    let mut engine = Engine::new();
    let hdr = query(
        &mut engine,
        &format!("RESTORE HEADERONLY FROM DISK = N'{bak_sql}';"),
    );
    let _ = fs::remove_dir_all(&dir);

    assert_eq!(hdr.rows.len(), 1);
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "DifferentialBaseLSN")],
        Value::Decimal(42_000_000_071_200_001, 0),
        "DifferentialBaseLSN should hold the base LSN (got RecoveryModel={:?})",
        hdr.rows[0][col_index(&hdr, "RecoveryModel")]
    );
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "RecoveryModel")],
        Value::Null,
        "RecoveryModel should not be overwritten with a Decimal LSN"
    );
}

#[test]
fn test_pr31_bug2_bacpac_identifier_xml_entity_not_double_unescaped() {
    let mut engine = Engine::new();
    exec(
        &mut engine,
        "CREATE DATABASE XmlEntitySrc;
         USE XmlEntitySrc;
         CREATE TABLE [dbo].[T&amp;1] ([a&lt;b] INT NOT NULL);
         INSERT INTO [dbo].[T&amp;1] ([a&lt;b]) VALUES (7);",
    );

    let bytes = engine
        .export_database_to_bacpac("XmlEntitySrc")
        .expect("export bacpac");
    engine
        .import_database_from_bacpac("XmlEntityDst", &bytes)
        .expect("import bacpac");

    let res = query(
        &mut engine,
        "USE XmlEntityDst; SELECT [a&lt;b] FROM [dbo].[T&amp;1];",
    );
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0][0], Value::Int(7));
}

#[test]
fn test_pr31_bug3_norecovery_then_recovery_preserves_views_and_procs() {
    let dir = temp_dir("pr31_bug3");
    let bacpac_path = dir.join("mods.bacpac");
    let bacpac_sql = sql_str(&bacpac_path);

    let mut engine = Engine::new();
    exec(
        &mut engine,
        "CREATE DATABASE ModSrc;
         USE ModSrc;
         CREATE TABLE dbo.Items (Id INT PRIMARY KEY);
         INSERT INTO dbo.Items VALUES (10);",
    );
    exec(&mut engine, "USE ModSrc;");
    exec(
        &mut engine,
        "CREATE VIEW dbo.vItems AS SELECT Id FROM dbo.Items;",
    );
    exec(
        &mut engine,
        "CREATE PROCEDURE dbo.uspItems AS BEGIN SELECT Id FROM dbo.Items; END;",
    );

    exec(
        &mut engine,
        &format!("BACKUP DATABASE ModSrc TO DISK = N'{bacpac_sql}';"),
    );
    exec(
        &mut engine,
        &format!("RESTORE DATABASE ModDst FROM DISK = N'{bacpac_sql}' WITH NORECOVERY;"),
    );
    exec(&mut engine, "RESTORE DATABASE ModDst WITH RECOVERY;");
    let _ = fs::remove_dir_all(&dir);

    let vres = query(&mut engine, "USE ModDst; SELECT Id FROM dbo.vItems;");
    assert_eq!(vres.rows[0][0], Value::Int(10));

    let pres = query(&mut engine, "USE ModDst; EXEC dbo.uspItems;");
    assert_eq!(pres.rows[0][0], Value::Int(10));
}

#[test]
fn test_pr31_bug4_bacpac_i64_max_identity_does_not_overflow_panic() {
    let mut engine = Engine::new();
    exec(
        &mut engine,
        "CREATE DATABASE MaxIdentSrc;
         USE MaxIdentSrc;
         CREATE TABLE dbo.BigIds (Id BIGINT IDENTITY(1,1) PRIMARY KEY);
         SET IDENTITY_INSERT dbo.BigIds ON;
         INSERT INTO dbo.BigIds (Id) VALUES (9223372036854775807);
         SET IDENTITY_INSERT dbo.BigIds OFF;",
    );

    let bytes = engine
        .export_database_to_bacpac("MaxIdentSrc")
        .expect("export bacpac");
    engine
        .import_database_from_bacpac("MaxIdentDst", &bytes)
        .expect("import bacpac should not panic on i64::MAX identity");

    let res = query(&mut engine, "USE MaxIdentDst; SELECT Id FROM dbo.BigIds;");
    assert_eq!(res.rows[0][0], Value::BigInt(i64::MAX));
}

#[test]
fn test_pr31_bug5_tsql_export_large_float_and_long_multiline_nvarchar_max() {
    let mut engine = Engine::new();
    exec(
        &mut engine,
        "CREATE DATABASE ExportEdgeSrc;
         USE ExportEdgeSrc;
         CREATE TABLE dbo.Edge (
             F FLOAT NOT NULL,
             Body NVARCHAR(MAX) NOT NULL
         );
         INSERT INTO dbo.Edge (F, Body)
         VALUES (1e40, REPLICATE(N'A', 3000) + NCHAR(10) + REPLICATE(N'B', 3000));",
    );

    let script = engine
        .export_database_to_tsql_script("ExportEdgeSrc")
        .expect("export tsql script");

    // 5a: 1e40 must not be emitted as a 41-digit non-scientific literal (SQL Server Msg 8115 >38 digits)
    assert!(
        !script.contains("10000000000000000000000000000000000000000"),
        "FLOAT 1e40 was exported as a 41-digit decimal literal instead of scientific notation:\n{script}"
    );

    // 5b: >4000-char NVARCHAR(MAX) split across NCHAR(10) must cast to NVARCHAR(MAX)
    //     or SQL Server silently truncates the concatenation to 4000 characters
    assert!(
        script.contains("AS NVARCHAR(MAX))"),
        "Multiline >4000-char NVARCHAR(MAX) concatenation lacks CAST(... AS NVARCHAR(MAX)):\n{script}"
    );

    // 5c: Verify the exported script replays cleanly into a fresh DB
    exec(&mut engine, "CREATE DATABASE ExportEdgeDst;");
    for batch in script.split("\nGO\n") {
        let trimmed = batch.trim();
        if trimmed.is_empty() || (trimmed.starts_with("--") && !trimmed.contains('\n')) {
            continue;
        }
        exec(&mut engine, &format!("USE ExportEdgeDst;\n{trimmed}"));
    }
    let res = query(
        &mut engine,
        "USE ExportEdgeDst; SELECT F, LEN(Body) FROM dbo.Edge;",
    );
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0][0], Value::Float(1e40_f64.to_bits()));
    assert_eq!(res.rows[0][1], Value::Int(6001));
}

#[test]
fn test_engine_export_database_to_bak_native_mtf_format() {
    let dir = temp_dir("native_mtf_bak");
    let bak = dir.join("native_export.bak");
    let bak_sql = sql_str(&bak);

    let mut engine = Engine::new();
    exec(
        &mut engine,
        "CREATE DATABASE NativeBakSrc;
         USE NativeBakSrc;
         CREATE SCHEMA app;
         CREATE TABLE app.Items (
             Id INT NOT NULL,
             Title NVARCHAR(100) NOT NULL,
             LongText NVARCHAR(MAX) NULL,
             Amount DECIMAL(18, 4) NOT NULL,
             Active BIT NOT NULL
         );
         INSERT INTO app.Items (Id, Title, LongText, Amount, Active)
         VALUES (1, N'Widget café', REPLICATE(N'X', 10500), 12345.6789, 1),
                (2, N'NullLob', NULL, -42.5000, 0);",
    );
    exec(
        &mut engine,
        "CREATE PROCEDURE app.GetItemCount AS BEGIN SELECT COUNT(*) AS Cnt FROM app.Items; END;",
    );

    let bytes = engine
        .export_database_to_bak("NativeBakSrc")
        .expect("export_database_to_bak");
    assert!(bytes.len() >= 1024 * 1024, "expected full MTF+MDF+LDF image");
    assert_eq!(&bytes[0..4], b"TAPE", "must emit genuine MTF 1.0 TAPE magic");
    fs::write(&bak, &bytes).expect("write exported bak");

    // Inspect via RESTORE HEADERONLY + VERIFYONLY + FILELISTONLY
    let hdr = query(
        &mut engine,
        &format!("USE master; RESTORE HEADERONLY FROM DISK = N'{bak_sql}';"),
    );
    assert_eq!(hdr.rows.len(), 1);
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "DatabaseName")],
        Value::NVarChar("NativeBakSrc".to_string())
    );
    assert_eq!(
        hdr.rows[0][col_index(&hdr, "DatabaseVersion")],
        Value::Int(957)
    );
    exec(
        &mut engine,
        &format!("RESTORE VERIFYONLY FROM DISK = N'{bak_sql}' WITH CHECKSUM;"),
    );

    // Restore into a fresh database and verify rows, LOB length, and stored procedure
    exec(
        &mut engine,
        &format!("RESTORE DATABASE [NativeBakDst] FROM DISK = N'{bak_sql}' WITH RECOVERY;"),
    );
    let rows = query(
        &mut engine,
        "USE NativeBakDst; SELECT Id, Title, LEN(LongText), Active FROM app.Items ORDER BY Id;",
    );
    assert_eq!(rows.rows.len(), 2);
    assert_eq!(rows.rows[0][1], Value::NVarChar("Widget café".to_string()));
    assert_eq!(rows.rows[0][2], Value::Int(10500));
    assert_eq!(rows.rows[0][3], Value::Bit(true));
    assert_eq!(rows.rows[1][2], Value::Null);
    assert_eq!(rows.rows[1][3], Value::Bit(false));

    let proc_res = query(&mut engine, "USE NativeBakDst; EXEC app.GetItemCount;");
    assert_eq!(proc_res.rows.len(), 1);
    assert_eq!(proc_res.rows[0][0], Value::BigInt(2));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_bak_and_bacpac_rowversion_sql_variant_xml_cp1252_and_vector_roundtrip() {
    let dir = temp_dir("p1_p2_types_roundtrip");
    let bak = dir.join("p1_p2.bak");
    let bacpac = dir.join("p1_p2.bacpac");
    let bak_sql = sql_str(&bak);
    let bacpac_sql = sql_str(&bacpac);

    let mut engine = Engine::with_version(tsql_lite_core::SqlServerVersion::Sql2025);
    exec(
        &mut engine,
        "CREATE DATABASE P12Src;
         USE P12Src;
         CREATE TABLE dbo.RichTypes (
             Id INT NOT NULL,
             Rv ROWVERSION NOT NULL,
             AfterRv INT NOT NULL,
             CpTxt VARCHAR(60) NULL,
             VarCol SQL_VARIANT NULL,
             Doc XML NULL,
             Dto DATETIMEOFFSET NULL,
             Emb VECTOR(3) NULL
         );
         INSERT INTO dbo.RichTypes (Id, AfterRv, CpTxt, VarCol, Doc, Dto, Emb)
         VALUES
             (1, 777, 'café €100 — naïve', CAST(42 AS INT),
              '<root id=\"1\"><item>a &amp; b</item><empty/></root>',
              '2026-04-16 14:35:22.1234567 +02:00',
              CAST('[1.5,-2.25,0]' AS VECTOR(3))),
             (2, 888, 'plain', CAST(N'héllo 🚀' AS NVARCHAR(20)),
              '<ns:doc xmlns:ns=\"http://ex.test\" ns:k=\"v\"><!-- c --><?pi v?><t>café 日本語 🚀</t></ns:doc>',
              '1999-12-31 23:59:59.999 -05:00',
              CAST('[0.25,0.5,0.75]' AS VECTOR(3))),
             (3, 999, NULL, CAST(-12345.6789 AS DECIMAL(18, 4)),
              CAST('<big>' + REPLICATE(N'Z', 10500) + '</big>' AS XML),
              NULL,
              NULL),
             (4, 1000, NULL, NULL, NULL, NULL, NULL);",
    );

    exec(
        &mut engine,
        &format!(
            "USE master;
             BACKUP DATABASE P12Src TO DISK = N'{bak_sql}' WITH FORMAT, INIT;
             BACKUP DATABASE P12Src TO DISK = N'{bacpac_sql}';"
        ),
    );

    exec(
        &mut engine,
        &format!(
            "RESTORE DATABASE P12FromBak FROM DISK = N'{bak_sql}' WITH RECOVERY;
             RESTORE DATABASE P12FromBacpac FROM DISK = N'{bacpac_sql}' WITH RECOVERY;"
        ),
    );

    for db in ["P12FromBak", "P12FromBacpac"] {
        let res = query(
            &mut engine,
            &format!(
                "USE {db};
                 SELECT Id, DATALENGTH(Rv), AfterRv, CpTxt,
                        CAST(VarCol AS NVARCHAR(100)),
                        LEN(CAST(Doc AS NVARCHAR(MAX))),
                        LEFT(CAST(Doc AS NVARCHAR(MAX)), 200),
                        CAST(Dto AS VARCHAR(40)),
                        CAST(Emb AS NVARCHAR(50))
                 FROM dbo.RichTypes
                 ORDER BY Id;"
            ),
        );
        assert_eq!(res.rows.len(), 4, "{db}: row count");
        assert_eq!(res.rows[0][1], Value::Int(8), "{db}: ROWVERSION 8 bytes");
        assert_eq!(res.rows[0][2], Value::Int(777), "{db}: INT after ROWVERSION aligned");
        assert_eq!(
            res.rows[0][3],
            Value::VarChar("café €100 — naïve".to_string()),
            "{db}: CP1252 VARCHAR"
        );
        assert_eq!(res.rows[0][4], Value::NVarChar("42".to_string()), "{db}: SQL_VARIANT INT");
        assert_eq!(
            res.rows[0][6].to_string_value(),
            "<root id=\"1\"><item>a &amp; b</item><empty/></root>",
            "{db}: XML row 1"
        );
        assert_eq!(
            res.rows[0][7],
            Value::VarChar("2026-04-16 14:35:22.1234567 +02:00".to_string()),
            "{db}: DATETIMEOFFSET +02:00"
        );
        assert_eq!(
            res.rows[0][8],
            Value::NVarChar("[1.5,-2.25,0]".to_string()),
            "{db}: VECTOR(3)"
        );

        assert_eq!(res.rows[1][2], Value::Int(888), "{db}: row 2 AfterRv");
        assert_eq!(
            res.rows[1][4],
            Value::NVarChar("héllo 🚀".to_string()),
            "{db}: SQL_VARIANT NVARCHAR"
        );
        assert_eq!(
            res.rows[1][6].to_string_value(),
            "<ns:doc xmlns:ns=\"http://ex.test\" ns:k=\"v\"><!-- c --><?pi v?><t>café 日本語 🚀</t></ns:doc>",
            "{db}: XML namespaces/comment/PI/Unicode"
        );
        assert_eq!(
            res.rows[1][7],
            Value::VarChar("1999-12-31 23:59:59.999 -05:00".to_string()),
            "{db}: DATETIMEOFFSET -05:00"
        );

        assert_eq!(
            res.rows[2][4],
            Value::NVarChar("-12345.6789".to_string()),
            "{db}: SQL_VARIANT DECIMAL"
        );
        assert_eq!(
            res.rows[2][5],
            Value::Int(10511),
            "{db}: >10KB XML LOB (<big> + 10500 Z + </big>)"
        );

        assert_eq!(res.rows[3][3], Value::Null, "{db}: row 4 NULL CpTxt");
        assert_eq!(res.rows[3][4], Value::Null, "{db}: row 4 NULL SQL_VARIANT");
        assert_eq!(res.rows[3][6], Value::Null, "{db}: row 4 NULL XML");
        assert_eq!(res.rows[3][7], Value::Null, "{db}: row 4 NULL DATETIMEOFFSET");
        assert_eq!(res.rows[3][8], Value::Null, "{db}: row 4 NULL VECTOR");
    }

    // Verify ROWVERSION metadata survived .bak restore: inserting without Rv auto-populates it
    exec(
        &mut engine,
        "USE P12FromBak;
         INSERT INTO dbo.RichTypes (Id, AfterRv, CpTxt) VALUES (5, 555, 'post-restore');",
    );
    let post = query(
        &mut engine,
        "USE P12FromBak; SELECT Id, DATALENGTH(Rv), AfterRv FROM dbo.RichTypes WHERE Id = 5;",
    );
    assert_eq!(post.rows.len(), 1);
    assert_eq!(post.rows[0][1], Value::Int(8));
    assert_eq!(post.rows[0][2], Value::Int(555));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_restore_with_file_n_selects_backup_set_from_multi_set_mtf() {
    let dir = temp_dir("multiset_file_n");
    let bak1 = dir.join("set1.bak");
    let bak2 = dir.join("set2.bak");
    let combined = dir.join("multi_set.bak");
    let bak1_sql = sql_str(&bak1);
    let bak2_sql = sql_str(&bak2);
    let combined_sql = sql_str(&combined);

    let mut engine = Engine::new();
    exec(
        &mut engine,
        "CREATE DATABASE MultiSrc;
         USE MultiSrc;
         CREATE TABLE dbo.Events (Id INT NOT NULL, Tag NVARCHAR(40) NOT NULL);
         INSERT INTO dbo.Events VALUES (1, N'v1-only');",
    );
    exec(
        &mut engine,
        &format!(
            "USE master;
             BACKUP DATABASE MultiSrc TO DISK = N'{bak1_sql}'
             WITH FORMAT, INIT, NAME = N'SetOne';"
        ),
    );

    exec(
        &mut engine,
        "USE MultiSrc;
         INSERT INTO dbo.Events VALUES (2, N'v2-added');",
    );
    exec(
        &mut engine,
        &format!(
            "USE master;
             BACKUP DATABASE MultiSrc TO DISK = N'{bak2_sql}'
             WITH FORMAT, INIT, NAME = N'SetTwo';"
        ),
    );

    // Combine Set 1 (strip trailing SFMB if any? Keep full Set 1 and append Set 2 starting from its SSET with position=2)
    let mut b1 = fs::read(&bak1).expect("read set1");
    let mut b2 = fs::read(&bak2).expect("read set2");

    // Locate SSET in b2, patch its data_set_number (offset 0x3E) from 1 -> 2 and recompute 16-bit MTF header XOR checksum (offset 0x32)
    let sset2_pos = b2
        .windows(4)
        .position(|w| w == b"SSET")
        .expect("SSET in set2");
    b2[sset2_pos + 0x3E..sset2_pos + 0x40].copy_from_slice(&2u16.to_le_bytes());
    let mut xsum: u16 = 0;
    for chunk in b2[sset2_pos..sset2_pos + 0x32].as_chunks::<2>().0 {
        xsum ^= u16::from_le_bytes(*chunk);
    }
    b2[sset2_pos + 0x32..sset2_pos + 0x34].copy_from_slice(&xsum.to_le_bytes());

    // Append from SSET2 onward directly after b1 (which ends with ESET + SFMB filemark)
    b1.extend_from_slice(&b2[sset2_pos..]);
    fs::write(&combined, &b1).expect("write multi_set.bak");

    // 1. RESTORE HEADERONLY returns both backup sets
    let hdr_all = query(
        &mut engine,
        &format!("USE master; RESTORE HEADERONLY FROM DISK = N'{combined_sql}';"),
    );
    assert_eq!(hdr_all.rows.len(), 2);
    let name_idx = col_index(&hdr_all, "BackupName");
    let pos_idx = col_index(&hdr_all, "Position");
    assert_eq!(hdr_all.rows[0][name_idx], Value::NVarChar("SetOne".to_string()));
    assert_eq!(hdr_all.rows[0][pos_idx], Value::SmallInt(1));
    assert_eq!(hdr_all.rows[1][name_idx], Value::NVarChar("SetTwo".to_string()));
    assert_eq!(hdr_all.rows[1][pos_idx], Value::SmallInt(2));

    // 2. RESTORE HEADERONLY WITH FILE = 2 filters to Set 2
    let hdr_2 = query(
        &mut engine,
        &format!("RESTORE HEADERONLY FROM DISK = N'{combined_sql}' WITH FILE = 2;"),
    );
    assert_eq!(hdr_2.rows.len(), 1);
    assert_eq!(hdr_2.rows[0][name_idx], Value::NVarChar("SetTwo".to_string()));
    assert_eq!(hdr_2.rows[0][pos_idx], Value::SmallInt(2));

    // 3. RESTORE FILELISTONLY & VERIFYONLY WITH FILE = 2 succeed; FILE = 3 errors
    let fl_2 = query(
        &mut engine,
        &format!("RESTORE FILELISTONLY FROM DISK = N'{combined_sql}' WITH FILE = 2;"),
    );
    assert_eq!(fl_2.rows.len(), 2);
    exec(
        &mut engine,
        &format!("RESTORE VERIFYONLY FROM DISK = N'{combined_sql}' WITH FILE = 2;"),
    );
    let err_v = engine
        .exec(&format!(
            "RESTORE VERIFYONLY FROM DISK = N'{combined_sql}' WITH FILE = 3;"
        ))
        .unwrap_err();
    assert!(
        err_v.to_string().contains("position 3"),
        "expected out-of-range FILE error, got: {err_v}"
    );

    // 4. RESTORE DATABASE WITH FILE = 1 restores v1 (1 row), WITH FILE = 2 restores v2 (2 rows)
    exec(
        &mut engine,
        &format!(
            "RESTORE DATABASE MultiDst1 FROM DISK = N'{combined_sql}' WITH FILE = 1, RECOVERY;
             RESTORE DATABASE MultiDst2 FROM DISK = N'{combined_sql}' WITH FILE = 2, RECOVERY;"
        ),
    );
    let r1 = query(&mut engine, "USE MultiDst1; SELECT Id, Tag FROM dbo.Events ORDER BY Id;");
    assert_eq!(r1.rows.len(), 1);
    assert_eq!(r1.rows[0][1], Value::NVarChar("v1-only".to_string()));

    let r2 = query(&mut engine, "USE MultiDst2; SELECT Id, Tag FROM dbo.Events ORDER BY Id;");
    assert_eq!(r2.rows.len(), 2);
    assert_eq!(r2.rows[1][1], Value::NVarChar("v2-added".to_string()));

    // 5. Out-of-range FILE = 99 errors cleanly
    let err_r = engine
        .exec(&format!(
            "RESTORE DATABASE MultiBad FROM DISK = N'{combined_sql}' WITH FILE = 99, RECOVERY;"
        ))
        .unwrap_err();
    assert!(
        err_r.to_string().contains("position 99"),
        "expected out-of-range FILE error, got: {err_r}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_bak_schema_fidelity_identity_defaults_checks_fks_pks_uniques_and_indexes_roundtrip() {
    let dir = temp_dir("p3_schema_fidelity");
    let bak = dir.join("p3_schema.bak");
    let bak_sql = sql_str(&bak);

    let mut engine = Engine::new();
    exec(
        &mut engine,
        "CREATE DATABASE P3Src;
         USE P3Src;
         CREATE TABLE dbo.Parent (
             Id INT IDENTITY(10, 5) NOT NULL CONSTRAINT PK_Parent PRIMARY KEY CLUSTERED,
             Code NVARCHAR(20) NOT NULL CONSTRAINT UQ_Parent_Code UNIQUE NONCLUSTERED,
             Status TINYINT NOT NULL CONSTRAINT DF_Parent_Status DEFAULT (1) CONSTRAINT CK_Parent_Status CHECK (Status IN (0, 1, 2)),
             Score INT NULL
         );
         CREATE NONCLUSTERED INDEX IX_Parent_Score ON dbo.Parent (Score);
         INSERT INTO dbo.Parent (Code, Status, Score)
         VALUES (N'beta', 1, 200), (N'alpha', 2, 100), (N'gamma', 0, NULL);

         CREATE TABLE dbo.Child (
             ChildId INT NOT NULL CONSTRAINT PK_Child PRIMARY KEY NONCLUSTERED,
             ParentId INT NOT NULL CONSTRAINT FK_Child_Parent FOREIGN KEY REFERENCES dbo.Parent (Id) ON DELETE CASCADE ON UPDATE NO ACTION,
             Label VARCHAR(40) NULL,
             CONSTRAINT CK_Child_Label CHECK (LEN(Label) > 0)
         );
         CREATE NONCLUSTERED INDEX IX_Child_ParentId ON dbo.Child (ParentId);
         INSERT INTO dbo.Child (ChildId, ParentId, Label)
         VALUES (20, 15, 'second'), (10, 10, 'first');",
    );

    exec(
        &mut engine,
        &format!(
            "USE master;
             BACKUP DATABASE P3Src TO DISK = N'{bak_sql}' WITH FORMAT, INIT;
             RESTORE VERIFYONLY FROM DISK = N'{bak_sql}' WITH CHECKSUM;
             RESTORE DATABASE P3Dst FROM DISK = N'{bak_sql}' WITH RECOVERY;"
        ),
    );

    // 1. IDENTITY(10, 5) + DEFAULT(1) continue cleanly after restore
    exec(
        &mut engine,
        "USE P3Dst; INSERT INTO dbo.Parent (Code, Score) VALUES (N'delta', 300);",
    );
    let inserted = query(
        &mut engine,
        "USE P3Dst; SELECT Id, Code, Status, Score FROM dbo.Parent WHERE Code = N'delta';",
    );
    assert_eq!(inserted.rows.len(), 1);
    assert_eq!(inserted.rows[0][0], Value::Int(25), "IDENTITY(10, 5) must advance to 25");
    assert_eq!(inserted.rows[0][2], Value::TinyInt(1), "DEFAULT (1) must populate Status=1");

    // 2. UNIQUE constraint rejects duplicate Code
    assert!(
        engine
            .exec("USE P3Dst; INSERT INTO dbo.Parent (Code, Status) VALUES (N'alpha', 1);")
            .is_err(),
        "UNIQUE constraint on Parent.Code should reject duplicates after restore"
    );

    // 3. CHECK constraints reject invalid Status & empty Label
    assert!(
        engine
            .exec("USE P3Dst; INSERT INTO dbo.Parent (Code, Status) VALUES (N'bad', 9);")
            .is_err(),
        "CHECK constraint on Parent.Status should reject 9 after restore"
    );
    assert!(
        engine
            .exec("USE P3Dst; INSERT INTO dbo.Child (ChildId, ParentId, Label) VALUES (30, 10, '');")
            .is_err(),
        "CHECK constraint on Child.Label should reject empty string after restore"
    );

    // 4. PRIMARY KEY NONCLUSTERED on Child rejects duplicate ChildId
    assert!(
        engine
            .exec("USE P3Dst; INSERT INTO dbo.Child (ChildId, ParentId, Label) VALUES (10, 10, 'dup');")
            .is_err(),
        "PK on Child.ChildId should reject duplicates after restore"
    );

    // 5. FOREIGN KEY rejects orphan ParentId and ON DELETE CASCADE deletes matching Child row
    assert!(
        engine
            .exec("USE P3Dst; INSERT INTO dbo.Child (ChildId, ParentId, Label) VALUES (31, 9999, 'orphan');")
            .is_err(),
        "FOREIGN KEY on Child.ParentId should reject missing parent after restore"
    );
    exec(&mut engine, "USE P3Dst; DELETE FROM dbo.Parent WHERE Id = 15;");
    let remaining_children = query(
        &mut engine,
        "USE P3Dst; SELECT ChildId, ParentId FROM dbo.Child ORDER BY ChildId;",
    );
    assert_eq!(remaining_children.rows.len(), 1, "ON DELETE CASCADE must remove Child row with ParentId=15");
    assert_eq!(remaining_children.rows[0][0], Value::Int(10));

    // 6. Secondary indexes survive in sys.indexes
    let idxs = query(
        &mut engine,
        "USE P3Dst;
         SELECT name FROM sys.indexes
         WHERE name IN (N'IX_Parent_Score', N'IX_Child_ParentId')
         ORDER BY name;",
    );
    assert_eq!(idxs.rows.len(), 2);
    assert_eq!(idxs.rows[0][0].to_string_value(), "IX_Child_ParentId");
    assert_eq!(idxs.rows[1][0].to_string_value(), "IX_Parent_Score");

    let _ = fs::remove_dir_all(&dir);
}

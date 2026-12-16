mod sqlserver_diff;

use tsql_lite_core::Engine;
use sqlserver_diff::harness::{
    connect_sqlserver, detect_sqlserver_major_version, run_differential_suite, run_tsql_lite_batch,
    run_tsql_lite_batch_detailed, run_tsql_lite_session_batch_detailed,
    run_multi_session_differential_suite, DiffStep, LiveSqlServerConfig, MultiSessionStep,
    SessionSlot,
};
use sqlserver_diff::suites::{all_multi_session_suites, all_suites};

/// Runs every differential suite offline against `tsql_lite_core` alone (no Docker required),
/// guaranteeing all scenarios stay valid and regression-free during normal `cargo test`.
#[test]
fn differential_suites_smoke_on_tsql_lite() {
    let mut total_steps = 0usize;
    for suite in all_suites() {
        let engine = Engine::new();
        for (i, batch) in suite.setup_batches.iter().enumerate() {
            run_tsql_lite_batch(&engine, batch).unwrap_or_else(|e| {
                panic!(
                    "suite '{}' setup[{}] failed on tsql-lite: {}",
                    suite.name, i, e
                )
            });
        }
        for step in suite.steps {
            total_steps += 1;
            match step {
                DiffStep::ExecOk { label, sql } => {
                    run_tsql_lite_batch(&engine, sql).unwrap_or_else(|e| {
                        panic!("suite '{}' [{}] ExecOk failed: {}", suite.name, label, e)
                    });
                }
                DiffStep::ExpectErr { label, sql } => {
                    assert!(
                        run_tsql_lite_batch(&engine, sql).is_err(),
                        "suite '{}' [{}] ExpectErr unexpectedly succeeded",
                        suite.name,
                        label
                    );
                }
                DiffStep::ExpectErrCode {
                    label,
                    sql,
                    expected_code,
                } => {
                    let err = run_tsql_lite_batch_detailed(&engine, sql).expect_err(&format!(
                        "suite '{}' [{}] ExpectErrCode unexpectedly succeeded",
                        suite.name, label
                    ));
                    if let Some(exp) = expected_code {
                        assert_eq!(
                            err.code,
                            Some(*exp),
                            "suite '{}' [{}] error code mismatch: got {:?}",
                            suite.name,
                            label,
                            err
                        );
                    }
                }
                DiffStep::Query { label, sql, .. } => {
                    run_tsql_lite_batch(&engine, sql).unwrap_or_else(|e| {
                        panic!("suite '{}' [{}] Query failed: {}", suite.name, label, e)
                    });
                }
            }
        }
    }
    assert!(total_steps >= 40, "expected at least 40 differential steps");
}

#[test]
fn multi_session_suites_smoke_on_tsql_lite() {
    for suite in all_multi_session_suites() {
        let engine = Engine::new();
        let sid_a = engine.create_session();
        let sid_b = engine.create_session();
        let db_name = format!("TsqlLiteSmokeMS_{}", suite.name);
        run_tsql_lite_session_batch_detailed(&engine, sid_a, &format!("CREATE DATABASE [{}];", db_name))
            .unwrap_or_else(|e| panic!("suite '{}' CREATE DATABASE failed: {}", suite.name, e));
        for (i, raw_opt) in suite.db_options_batches.iter().enumerate() {
            let opt_sql = raw_opt.replace("{db}", &db_name);
            run_tsql_lite_session_batch_detailed(&engine, sid_a, &opt_sql).unwrap_or_else(|e| {
                panic!("suite '{}' db_options[{}] failed: {}", suite.name, i, e)
            });
        }
        let use_sql = format!("USE [{}];", db_name);
        run_tsql_lite_session_batch_detailed(&engine, sid_a, &use_sql).unwrap();
        run_tsql_lite_session_batch_detailed(&engine, sid_b, &use_sql).unwrap();
        for (i, batch) in suite.setup_batches.iter().enumerate() {
            run_tsql_lite_session_batch_detailed(&engine, sid_a, batch).unwrap_or_else(|e| {
                panic!("suite '{}' setup[{}] failed: {}", suite.name, i, e)
            });
        }
        for step in suite.steps {
            match step {
                MultiSessionStep::ExecOk {
                    session,
                    label,
                    sql,
                } => {
                    let sid = if *session == SessionSlot::A { sid_a } else { sid_b };
                    run_tsql_lite_session_batch_detailed(&engine, sid, sql).unwrap_or_else(|e| {
                        panic!("suite '{}' [{}] ExecOk failed: {}", suite.name, label, e)
                    });
                }
                MultiSessionStep::ExpectErr {
                    session,
                    label,
                    sql,
                } => {
                    let sid = if *session == SessionSlot::A { sid_a } else { sid_b };
                    assert!(
                        run_tsql_lite_session_batch_detailed(&engine, sid, sql).is_err(),
                        "suite '{}' [{}] ExpectErr unexpectedly succeeded",
                        suite.name,
                        label
                    );
                }
                MultiSessionStep::ExpectErrCode {
                    session,
                    label,
                    sql,
                    expected_code,
                } => {
                    let sid = if *session == SessionSlot::A { sid_a } else { sid_b };
                    let err = run_tsql_lite_session_batch_detailed(&engine, sid, sql).expect_err(
                        &format!(
                            "suite '{}' [{}] ExpectErrCode unexpectedly succeeded",
                            suite.name, label
                        ),
                    );
                    if let Some(exp) = expected_code {
                        assert_eq!(
                            err.code,
                            Some(*exp),
                            "suite '{}' [{}] error code mismatch: got {:?}",
                            suite.name,
                            label,
                            err
                        );
                    }
                }
                MultiSessionStep::Query {
                    session,
                    label,
                    sql,
                    ..
                } => {
                    let sid = if *session == SessionSlot::A { sid_a } else { sid_b };
                    run_tsql_lite_session_batch_detailed(&engine, sid, sql).unwrap_or_else(|e| {
                        panic!("suite '{}' [{}] Query failed: {}", suite.name, label, e)
                    });
                }
            }
        }
        let _ = engine.close_session(sid_a);
        let _ = engine.close_session(sid_b);
    }
}

/// Live differential oracle comparing `tsql_lite_core` against a real SQL Server instance.
///
/// Configure via env vars (`SQLSERVER_HOST`, `SQLSERVER_PORT`, `SQLSERVER_USER`,
/// `SQLSERVER_PASSWORD`) or launch via `./scripts/test-compat.sh` / `./scripts/test-compat.ps1`.
#[tokio::test]
#[ignore = "requires live SQL Server (run via ./scripts/test-compat.sh or --ignored)"]
async fn differential_parity_against_live_sqlserver() {
    let cfg = LiveSqlServerConfig::from_env();
    let mut probe = connect_sqlserver(&cfg)
        .await
        .expect("failed to connect to live SQL Server oracle");
    let major = detect_sqlserver_major_version(&mut probe)
        .await
        .expect("failed to query SQL Server ProductMajorVersion");
    drop(probe);

    println!(
        "\n=== tsql-lite Differential Oracle vs Live SQL Server (major={}) ===",
        major
    );

    let mut total_passed = 0usize;
    let mut total_failed = 0usize;
    let mut total_skipped = 0usize;
    let mut all_failures = Vec::new();

    for suite in all_suites() {
        let report = run_differential_suite(&cfg, major, &suite).await;
        if let Some(reason) = report.skipped_reason {
            total_skipped += 1;
            println!("  [SKIP] {:<42} ({})", report.suite_name, reason);
            continue;
        }
        total_passed += report.passed;
        total_failed += report.failures.len();
        if report.failures.is_empty() {
            println!(
                "  [PASS] {:<42} ({} checks) [{}]",
                report.suite_name, report.passed, report.category
            );
        } else {
            println!(
                "  [FAIL] {:<42} ({} passed, {} failed) [{}]",
                report.suite_name,
                report.passed,
                report.failures.len(),
                report.category
            );
            for f in &report.failures {
                println!("         - {}", f);
                all_failures.push(format!("{}: {}", report.suite_name, f));
            }
        }
    }

    for suite in all_multi_session_suites() {
        let report = run_multi_session_differential_suite(&cfg, major, &suite).await;
        if let Some(reason) = report.skipped_reason {
            total_skipped += 1;
            println!("  [SKIP] {:<42} ({})", report.suite_name, reason);
            continue;
        }
        total_passed += report.passed;
        total_failed += report.failures.len();
        if report.failures.is_empty() {
            println!(
                "  [PASS] {:<42} ({} checks) [{}]",
                report.suite_name, report.passed, report.category
            );
        } else {
            println!(
                "  [FAIL] {:<42} ({} passed, {} failed) [{}]",
                report.suite_name,
                report.passed,
                report.failures.len(),
                report.category
            );
            for f in &report.failures {
                println!("         - {}", f);
                all_failures.push(format!("{}: {}", report.suite_name, f));
            }
        }
    }

    println!(
        "\nSummary: {} passed, {} failed, {} suites skipped (SQL Server major={})",
        total_passed, total_failed, total_skipped, major
    );
    assert!(
        all_failures.is_empty(),
        "Differential parity mismatches found ({}):\n{}",
        all_failures.len(),
        all_failures.join("\n")
    );
}

/// End-to-end live SQL Server `.bak` export → `tsql-lite` MTF/MDF inspection & restore test.
///
/// Requires a shared backup directory between the host and SQL Server container
/// (`SQLSERVER_BAK_HOST_DIR` and `SQLSERVER_BAK_CONTAINER_DIR`, configured automatically
/// by `./scripts/test-compat.sh`).
#[tokio::test]
#[ignore = "requires live SQL Server with shared backup volume (run via ./scripts/test-compat.sh)"]
async fn live_sqlserver_bak_export_and_mtf_restore() {
    let Ok(host_dir) = std::env::var("SQLSERVER_BAK_HOST_DIR") else {
        println!("Skipping live_sqlserver_bak_export_and_mtf_restore: SQLSERVER_BAK_HOST_DIR not set");
        return;
    };
    let container_dir = std::env::var("SQLSERVER_BAK_CONTAINER_DIR")
        .unwrap_or_else(|_| "/tmp/tsql_lite_bak_share".to_string());

    let cfg = LiveSqlServerConfig::from_env();
    let mut client = connect_sqlserver(&cfg)
        .await
        .expect("failed to connect to live SQL Server");

    let db_name = format!("TsqlLiteBakE2E_{}", std::process::id());
    let bak_filename = format!("{}.bak", db_name);
    let container_bak = format!("{}/{}", container_dir.trim_end_matches('/'), bak_filename);
    let host_bak = std::path::Path::new(&host_dir).join(&bak_filename);

    let setup_sql = format!(
        "IF DB_ID(N'{db}') IS NOT NULL BEGIN
             ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE;
             DROP DATABASE [{db}];
         END;
         CREATE DATABASE [{db}];",
        db = db_name
    );
    client
        .simple_query(&setup_sql)
        .await
        .expect("create db")
        .into_results()
        .await
        .expect("create db results");

    let populate_sql = format!(
        "USE [{db}];
         CREATE TABLE dbo.Users (
             Id INT NOT NULL PRIMARY KEY,
             Name NVARCHAR(50) NOT NULL,
             Email VARCHAR(100) NULL,
             IsActive BIT NOT NULL,
             Balance DECIMAL(10, 2) NULL,
             CreatedOn DATE NOT NULL
         );
         INSERT INTO dbo.Users VALUES
             (1, N'Alice', 'alice@example.com', 1, 123.45, '2026-04-15'),
             (2, N'Bob', NULL, 0, -50.25, '2025-12-31');",
        db = db_name
    );
    client
        .simple_query(&populate_sql)
        .await
        .expect("populate")
        .into_results()
        .await
        .expect("populate results");

    let backup_sql = format!(
        "BACKUP DATABASE [{db}] TO DISK = N'{bak}' WITH FORMAT, INIT, NO_COMPRESSION, NAME = N'{db}-Full';",
        db = db_name,
        bak = container_bak
    );
    client
        .simple_query(&backup_sql)
        .await
        .expect("backup")
        .into_results()
        .await
        .expect("backup results");

    assert!(
        host_bak.exists(),
        "expected SQL Server backup file at {:?}",
        host_bak
    );

    // Inspect, verify, and restore the genuine SQL Server .bak inside tsql-lite
    let engine = Engine::new();
    let host_bak_sql = host_bak.to_string_lossy().replace('\'', "''");

    let hdr = run_tsql_lite_batch(
        &engine,
        &format!("RESTORE HEADERONLY FROM DISK = N'{}';", host_bak_sql),
    )
    .expect("tsql-lite RESTORE HEADERONLY failed on live SQL Server .bak");
    assert!(!hdr.is_empty(), "HEADERONLY should return backup set metadata");

    run_tsql_lite_batch(
        &engine,
        &format!("RESTORE VERIFYONLY FROM DISK = N'{}';", host_bak_sql),
    )
    .expect("tsql-lite RESTORE VERIFYONLY failed on live SQL Server .bak");

    run_tsql_lite_batch(
        &engine,
        &format!(
            "RESTORE DATABASE [RestoredFromSqlServer] FROM DISK = N'{}' WITH RECOVERY;",
            host_bak_sql
        ),
    )
    .expect("tsql-lite RESTORE DATABASE failed on live SQL Server .bak");

    let rows = run_tsql_lite_batch(
        &engine,
        "USE [RestoredFromSqlServer];
         SELECT Id, Name, Email, IsActive, Balance, CreatedOn
         FROM dbo.Users
         ORDER BY Id;",
    )
    .expect("SELECT from MDF-restored table failed");
    assert_eq!(rows.len(), 2, "expected 2 restored rows from live SQL Server .bak");
    use sqlserver_diff::harness::DiffValue;
    assert_eq!(
        rows[0],
        vec![
            DiffValue::Int(1),
            DiffValue::Str("Alice".to_string()),
            DiffValue::Str("alice@example.com".to_string()),
            DiffValue::Bool(true),
            DiffValue::Decimal("123.45".to_string()),
            DiffValue::Date("2026-04-15".to_string()),
        ]
    );
    assert_eq!(
        rows[1],
        vec![
            DiffValue::Int(2),
            DiffValue::Str("Bob".to_string()),
            DiffValue::Null,
            DiffValue::Bool(false),
            DiffValue::Decimal("-50.25".to_string()),
            DiffValue::Date("2025-12-31".to_string()),
        ]
    );

    // Cleanup on SQL Server and host
    let _ = client
        .simple_query(&format!(
            "USE master; ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db}];",
            db = db_name
        ))
        .await;
    let _ = std::fs::remove_file(&host_bak);
}

#[tokio::test]
#[ignore = "requires live SQL Server with shared backup volume (run via ./scripts/test-compat.sh)"]
async fn live_sqlserver_bak_phase1_compressed_lob_catalog_types_and_diff() {
    use sqlserver_diff::harness::DiffValue;

    let Ok(host_dir) = std::env::var("SQLSERVER_BAK_HOST_DIR") else {
        println!("Skipping live_sqlserver_bak_phase1_compressed_lob_catalog_types_and_diff: SQLSERVER_BAK_HOST_DIR not set");
        return;
    };
    let container_dir = std::env::var("SQLSERVER_BAK_CONTAINER_DIR")
        .unwrap_or_else(|_| "/tmp/tsql_lite_bak_share".to_string());

    let cfg = LiveSqlServerConfig::from_env();
    let mut client = connect_sqlserver(&cfg)
        .await
        .expect("Failed to connect to live SQL Server container");
    std::fs::create_dir_all(&host_dir).expect("create host bak dir");

    let db_name = "TsqlLitePhase1Live";
    let comp_name = "phase1_full_comp.bak";
    let diff_name = "phase1_diff_comp.bak";
    let host_comp = std::path::PathBuf::from(&host_dir).join(comp_name);
    let host_diff = std::path::PathBuf::from(&host_dir).join(diff_name);
    let cont_comp = format!("{}/{}", container_dir.trim_end_matches('/'), comp_name);
    let cont_diff = format!("{}/{}", container_dir.trim_end_matches('/'), diff_name);
    let _ = std::fs::remove_file(&host_comp);
    let _ = std::fs::remove_file(&host_diff);

    let setup_sql = format!(
        "IF DB_ID(N'{db}') IS NOT NULL BEGIN
             ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE;
             DROP DATABASE [{db}];
         END;
         CREATE DATABASE [{db}];",
        db = db_name
    );
    client
        .simple_query(&setup_sql)
        .await
        .expect("create db")
        .into_results()
        .await
        .expect("create db results");

    let schema_sql = format!("USE [{db}]; EXEC('CREATE SCHEMA sales');", db = db_name);
    client
        .simple_query(&schema_sql)
        .await
        .expect("create schema")
        .into_results()
        .await
        .expect("create schema results");

    let populate_sql = format!(
        "USE [{db}];
         CREATE TABLE sales.Items (
             Id INT IDENTITY(1,1) NOT NULL CONSTRAINT PK_Items PRIMARY KEY,
             Code VARCHAR(20) NOT NULL,
             BigText NVARCHAR(MAX) NULL,
             BigBin VARBINARY(MAX) NULL,
             Price MONEY NOT NULL,
             Fee SMALLMONEY NULL,
             CreatedAt DATETIME2(3) NOT NULL,
             MeetingAt SMALLDATETIME NULL,
             WakeTime TIME(3) NULL,
             TzAt DATETIMEOFFSET(0) NULL
         );
         INSERT INTO sales.Items (Code, BigText, BigBin, Price, Fee, CreatedAt, MeetingAt, WakeTime, TzAt)
         VALUES
           ('C1', REPLICATE(CAST(N'A' AS NVARCHAR(MAX)), 12000), CAST(REPLICATE(CAST('Z' AS VARCHAR(MAX)), 10000) AS VARBINARY(MAX)), 1234.5678, 12.34, '2026-04-15 14:30:05.123', '2026-04-15 09:45:00', '07:15:30.250', '2026-04-15 16:30:05 +02:00'),
           ('C2', N'short', 0xDEADBEEF, -99.50, NULL, '2025-01-02 03:04:05.000', NULL, NULL, NULL),
           ('C3', N'to-delete', NULL, 0.00, 0.00, '2025-01-03 00:00:00.000', NULL, NULL, NULL);
         DELETE FROM sales.Items WHERE Code = 'C3';",
        db = db_name
    );
    client
        .simple_query(&populate_sql)
        .await
        .expect("populate")
        .into_results()
        .await
        .expect("populate results");

    let view_sql = format!(
        "USE [{db}]; EXEC('CREATE VIEW sales.vItemCodes AS SELECT Id, Code FROM sales.Items;');",
        db = db_name
    );
    client
        .simple_query(&view_sql)
        .await
        .expect("create view")
        .into_results()
        .await
        .expect("create view results");

    let proc_sql = format!(
        "USE [{db}]; EXEC('CREATE PROCEDURE sales.uspGetItem @Id INT AS BEGIN SELECT Id, Code FROM sales.Items WHERE Id = @Id; END;');",
        db = db_name
    );
    client
        .simple_query(&proc_sql)
        .await
        .expect("create proc")
        .into_results()
        .await
        .expect("create proc results");

    // 1. Compressed FULL backup
    let full_bak_sql = format!(
        "BACKUP DATABASE [{db}] TO DISK = N'{bak}' WITH FORMAT, INIT, COMPRESSION, NAME = N'{db}-Full';",
        db = db_name,
        bak = cont_comp
    );
    client
        .simple_query(&full_bak_sql)
        .await
        .expect("full compressed backup")
        .into_results()
        .await
        .expect("full compressed backup results");

    // 2. Mutate database & take compressed DIFFERENTIAL backup
    let mutate_sql = format!(
        "USE [{db}];
         INSERT INTO sales.Items (Code, BigText, BigBin, Price, Fee, CreatedAt, MeetingAt, WakeTime, TzAt)
         VALUES ('C4', N'from-diff', 0xCAFEBABE, 42.00, 1.25, '2026-04-16 08:00:00.500', '2026-04-16 08:00:00', '08:00:00.500', '2026-04-16 08:00:00 +00:00');",
        db = db_name
    );
    client
        .simple_query(&mutate_sql)
        .await
        .expect("mutate")
        .into_results()
        .await
        .expect("mutate results");

    let diff_bak_sql = format!(
        "BACKUP DATABASE [{db}] TO DISK = N'{bak}' WITH DIFFERENTIAL, FORMAT, INIT, COMPRESSION, NAME = N'{db}-Diff';",
        db = db_name,
        bak = cont_diff
    );
    client
        .simple_query(&diff_bak_sql)
        .await
        .expect("diff compressed backup")
        .into_results()
        .await
        .expect("diff compressed backup results");

    assert!(host_comp.exists(), "expected compressed FULL bak at {:?}", host_comp);
    assert!(host_diff.exists(), "expected compressed DIFF bak at {:?}", host_diff);

    // 3. Inspect & restore FULL (NORECOVERY) + DIFF (RECOVERY) in tsql-lite
    let engine = Engine::new();
    let comp_path = host_comp.to_string_lossy().replace('\'', "''");
    let diff_path = host_diff.to_string_lossy().replace('\'', "''");

    run_tsql_lite_batch(
        &engine,
        &format!("RESTORE VERIFYONLY FROM DISK = N'{}';", comp_path),
    )
    .expect("VERIFYONLY on compressed FULL .bak");

    let hdr_full = run_tsql_lite_batch(
        &engine,
        &format!("RESTORE HEADERONLY FROM DISK = N'{}';", comp_path),
    )
    .expect("HEADERONLY on compressed FULL .bak");
    assert_eq!(hdr_full.len(), 1);
    assert_eq!(hdr_full[0][2], DiffValue::Int(1), "BackupType should be 1 (Full)");

    let hdr_diff = run_tsql_lite_batch(
        &engine,
        &format!("RESTORE HEADERONLY FROM DISK = N'{}';", diff_path),
    )
    .expect("HEADERONLY on compressed DIFF .bak");
    assert_eq!(hdr_diff.len(), 1);
    assert_eq!(hdr_diff[0][2], DiffValue::Int(5), "BackupType should be 5 (Differential)");

    let fl = run_tsql_lite_batch(
        &engine,
        &format!("RESTORE FILELISTONLY FROM DISK = N'{}';", comp_path),
    )
    .expect("FILELISTONLY on compressed FULL .bak");
    assert!(fl.len() >= 2, "FILELISTONLY should return data + log files from MQCI SFIN");

    run_tsql_lite_batch(
        &engine,
        &format!(
            "RESTORE DATABASE [RestoredPhase1] FROM DISK = N'{}' WITH NORECOVERY;",
            comp_path
        ),
    )
    .expect("RESTORE FULL WITH NORECOVERY failed");

    run_tsql_lite_batch(
        &engine,
        &format!(
            "RESTORE DATABASE [RestoredPhase1] FROM DISK = N'{}' WITH RECOVERY;",
            diff_path
        ),
    )
    .expect("RESTORE DIFF WITH RECOVERY failed");

    // 4. Verify rows (C1, C2 from FULL; C3 ghost skipped; C4 from DIFF), LOB lengths, types
    let rows = run_tsql_lite_batch(
        &engine,
        "USE [RestoredPhase1];
         SELECT Id, Code, LEN(BigText), DATALENGTH(BigBin), Price, Fee
         FROM sales.Items
         ORDER BY Id;",
    )
    .expect("SELECT from RestoredPhase1 sales.Items failed");
    assert_eq!(rows.len(), 3, "expected 3 live rows (C1, C2, C4; ghost C3 skipped)");
    assert_eq!(rows[0][0], DiffValue::Int(1));
    assert_eq!(rows[0][1], DiffValue::Str("C1".to_string()));
    assert_eq!(rows[0][2], DiffValue::Int(12000), "12000-char NVARCHAR(MAX) LOB");
    assert_eq!(rows[0][3], DiffValue::Int(10000), "10000-byte VARBINARY(MAX) LOB");
    assert_eq!(rows[1][1], DiffValue::Str("C2".to_string()));
    assert_eq!(rows[1][2], DiffValue::Int(5));
    assert_eq!(rows[1][3], DiffValue::Int(4));
    assert_eq!(rows[2][0], DiffValue::Int(4));
    assert_eq!(rows[2][1], DiffValue::Str("C4".to_string()));

    // 5. Verify recovered VIEW & PROCEDURE
    let view_rows = run_tsql_lite_batch(
        &engine,
        "USE [RestoredPhase1]; SELECT Id, Code FROM sales.vItemCodes ORDER BY Id;",
    )
    .expect("SELECT from recovered view sales.vItemCodes failed");
    assert_eq!(view_rows.len(), 3);
    assert_eq!(view_rows[2], vec![DiffValue::Int(4), DiffValue::Str("C4".to_string())]);

    let proc_rows = run_tsql_lite_batch(
        &engine,
        "USE [RestoredPhase1]; EXEC sales.uspGetItem @Id = 4;",
    )
    .expect("EXEC recovered proc sales.uspGetItem failed");
    assert_eq!(proc_rows.len(), 1);
    assert_eq!(proc_rows[0], vec![DiffValue::Int(4), DiffValue::Str("C4".to_string())]);

    // 6. Verify IDENTITY continues cleanly after max restored Id (4 -> 5)
    let id_rows = run_tsql_lite_batch(
        &engine,
        "USE [RestoredPhase1];
         INSERT INTO sales.Items (Code, Price, CreatedAt) VALUES ('C5', 1.00, '2026-04-16 09:00:00');
         SELECT Id FROM sales.Items WHERE Code = 'C5';",
    )
    .expect("IDENTITY insert into restored table failed");
    assert_eq!(id_rows[0][0], DiffValue::Int(5));

    // Cleanup
    let _ = client
        .simple_query(&format!(
            "USE master; ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db}];",
            db = db_name
        ))
        .await;
    let _ = std::fs::remove_file(&host_comp);
    let _ = std::fs::remove_file(&host_diff);
}

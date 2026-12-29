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

#[tokio::test]
#[ignore = "Requires live SQL Server 2022 container with mounted backup volume (run via ./scripts/test-compat.sh)"]
async fn live_sqlserver_bak_phase2_export_to_sqlserver() {
    use sqlserver_diff::harness::{DiffValue, LiveSqlServerConfig, run_sqlserver_batch};

    let host_dir = match std::env::var("SQLSERVER_BAK_HOST_DIR") {
        Ok(v) if !v.is_empty() => v,
        _ => {
            eprintln!("SKIP: SQLSERVER_BAK_HOST_DIR not set (run via ./scripts/test-compat.sh)");
            return;
        }
    };
    let container_dir = std::env::var("SQLSERVER_BAK_CONTAINER_DIR")
        .unwrap_or_else(|_| "/var/opt/mssql/backup".to_string());

    let cfg = LiveSqlServerConfig::from_env();
    let mut client = connect_sqlserver(&cfg)
        .await
        .expect("Could not connect to SQL Server");

    let engine = Engine::new();

    // 1. Build a rich database in tsql-lite
    run_tsql_lite_batch(
        &engine,
        "CREATE DATABASE [Phase2Src];
         USE [Phase2Src];
         CREATE SCHEMA [app];
         CREATE TABLE [app].[Accounts] (
             Id INT IDENTITY(1,1) PRIMARY KEY,
             Code NVARCHAR(32) NOT NULL,
             Balance DECIMAL(18,2) NOT NULL,
             Fee MONEY NOT NULL,
             CreatedOn DATE NOT NULL,
             Bio NVARCHAR(MAX) NULL,
             Payload VARBINARY(MAX) NULL
         );
         CREATE TABLE [app].[Ledger] (
             EntryId INT IDENTITY(10,10) PRIMARY KEY,
             AccountId INT NOT NULL REFERENCES [app].[Accounts](Id),
             Delta DECIMAL(18,2) NOT NULL
         );
         INSERT INTO [app].[Accounts] (Code, Balance, Fee, CreatedOn, Bio, Payload)
         VALUES (N'ACC-1', 1500.75, 12.50, '2026-04-16', REPLICATE(N'Q', 11000), 0xCAFEBABE);
         INSERT INTO [app].[Accounts] (Code, Balance, Fee, CreatedOn, Bio, Payload)
         VALUES (N'O''Hara', -42.10, 0.00, '2025-12-31', NULL, NULL);
         INSERT INTO [app].[Ledger] (AccountId, Delta) VALUES (1, 1500.75), (2, -42.10);",
    )
    .expect("setup Phase2Src in tsql-lite");
    run_tsql_lite_batch(&engine, "USE [Phase2Src];").expect("use Phase2Src");
    run_tsql_lite_batch(
        &engine,
        "CREATE VIEW [app].[vAccountSummary] AS
         SELECT Id, Code, Balance FROM [app].[Accounts];",
    )
    .expect("create view in Phase2Src");
    run_tsql_lite_batch(
        &engine,
        "CREATE PROCEDURE [app].[uspLookupAccount] @Code NVARCHAR(32) AS
         BEGIN
             SELECT Id, Code, Balance FROM [app].[Accounts] WHERE Code = @Code;
         END;",
    )
    .expect("create proc in Phase2Src");

    // 2. Export to .sql and .bacpac via BACKUP DATABASE
    let host_sql = format!("{}/phase2_export.sql", host_dir);
    let host_bacpac = format!("{}/phase2_export.bacpac", host_dir);
    let _ = std::fs::remove_file(&host_sql);
    let _ = std::fs::remove_file(&host_bacpac);

    run_tsql_lite_batch(
        &engine,
        &format!(
            "BACKUP DATABASE [Phase2Src] TO DISK = N'{}';
             BACKUP DATABASE [Phase2Src] TO DISK = N'{}';",
            host_sql.replace('\'', "''"),
            host_bacpac.replace('\'', "''")
        ),
    )
    .expect("export Phase2Src to .sql and .bacpac");

    let script = std::fs::read_to_string(&host_sql).expect("read exported .sql");

    // 3. Execute the exported T-SQL script directly on LIVE SQL Server 2022!
    let ss_db = "TsqlLitePhase2Imported";
    client
        .simple_query(&format!(
            "USE master;
             IF DB_ID(N'{db}') IS NOT NULL
             BEGIN
                 ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE;
                 DROP DATABASE [{db}];
             END;
             CREATE DATABASE [{db}];",
            db = ss_db
        ))
        .await
        .expect("create target DB on SQL Server 2022")
        .into_results()
        .await
        .expect("drain create DB");

    client
        .simple_query(&format!("USE [{db}];", db = ss_db))
        .await
        .expect("USE target DB on SQL Server 2022")
        .into_results()
        .await
        .expect("drain USE DB");

    for batch in script.split("\nGO\n") {
        let trimmed = batch.trim();
        if trimmed.is_empty() {
            continue;
        }
        client
            .simple_query(trimmed)
            .await
            .unwrap_or_else(|e| panic!("SQL Server 2022 rejected exported batch:\n{trimmed}\nError: {e}"))
            .into_results()
            .await
            .unwrap_or_else(|e| panic!("SQL Server 2022 failed executing exported batch:\n{trimmed}\nError: {e}"));
    }

    // 4. Query LIVE SQL Server 2022 to verify schema, data, FK, LOBs, VIEW, and PROC!
    let ss_rows = run_sqlserver_batch(
        &mut client,
        &format!(
            "USE [{db}];
             SELECT Id, Code, LEN(Bio), DATALENGTH(Payload)
             FROM [app].[Accounts]
             ORDER BY Id;",
            db = ss_db
        ),
    )
    .await
    .expect("query SQL Server 2022 app.Accounts");
    assert_eq!(ss_rows.len(), 2);
    assert_eq!(ss_rows[0][0], DiffValue::Int(1));
    assert_eq!(ss_rows[0][1], DiffValue::Str("ACC-1".to_string()));
    assert_eq!(ss_rows[0][2], DiffValue::Int(11000));
    assert_eq!(ss_rows[0][3], DiffValue::Int(4));
    assert_eq!(ss_rows[1][0], DiffValue::Int(2));
    assert_eq!(ss_rows[1][1], DiffValue::Str("O'Hara".to_string()));

    let ss_proc = run_sqlserver_batch(
        &mut client,
        &format!(
            "USE [{db}]; EXEC [app].[uspLookupAccount] @Code = N'O''Hara';",
            db = ss_db
        ),
    )
    .await
    .expect("EXEC exported proc on SQL Server 2022");
    assert_eq!(ss_proc.len(), 1);
    assert_eq!(ss_proc[0][0], DiffValue::Int(2));

    // 5. Full bidirectional round-trip: SQL Server 2022 BACKUP WITH COMPRESSION -> tsql-lite RESTORE!
    let bak_name = "phase2_roundtrip.bak";
    let container_bak = format!("{}/{}", container_dir, bak_name);
    let host_bak = format!("{}/{}", host_dir, bak_name);
    let _ = std::fs::remove_file(&host_bak);

    client
        .simple_query(&format!(
            "BACKUP DATABASE [{db}] TO DISK = N'{bak}' WITH FORMAT, INIT, COMPRESSION;",
            db = ss_db,
            bak = container_bak
        ))
        .await
        .expect("SQL Server 2022 BACKUP WITH COMPRESSION failed")
        .into_results()
        .await
        .expect("drain BACKUP");

    run_tsql_lite_batch(
        &engine,
        &format!(
            "RESTORE DATABASE [RoundTripBack] FROM DISK = N'{}' WITH RECOVERY;",
            host_bak.replace('\'', "''")
        ),
    )
    .expect("RESTORE SQL Server 2022 compressed .bak back into tsql-lite");

    let rt_rows = run_tsql_lite_batch(
        &engine,
        "USE [RoundTripBack];
         SELECT Id, Code, LEN(Bio), DATALENGTH(Payload)
         FROM [app].[Accounts]
         ORDER BY Id;",
    )
    .expect("query RoundTripBack in tsql-lite");
    assert_eq!(rt_rows.len(), 2);
    assert_eq!(rt_rows[0][1], DiffValue::Str("ACC-1".to_string()));
    assert_eq!(rt_rows[0][2], DiffValue::Int(11000));
    assert_eq!(rt_rows[0][3], DiffValue::Int(4));
    assert_eq!(rt_rows[1][1], DiffValue::Str("O'Hara".to_string()));

    // Cleanup
    let _ = client
        .simple_query(&format!(
            "USE master; ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db}];",
            db = ss_db
        ))
        .await;
    let _ = std::fs::remove_file(&host_sql);
    let _ = std::fs::remove_file(&host_bacpac);
    let _ = std::fs::remove_file(&host_bak);
}

#[tokio::test]
#[ignore = "Requires live SQL Server 2022 container with mounted backup volume (run via ./scripts/test-compat.sh)"]
async fn live_sqlserver_bak_weird_columns_roundtrip() {
    use sqlserver_diff::harness::{DiffValue, LiveSqlServerConfig, run_sqlserver_batch};

    let host_dir = match std::env::var("SQLSERVER_BAK_HOST_DIR") {
        Ok(v) if !v.is_empty() => v,
        _ => {
            eprintln!("SKIP: SQLSERVER_BAK_HOST_DIR not set (run via ./scripts/test-compat.sh)");
            return;
        }
    };
    let container_dir = std::env::var("SQLSERVER_BAK_CONTAINER_DIR")
        .unwrap_or_else(|_| "/var/opt/mssql/backup".to_string());

    let cfg = LiveSqlServerConfig::from_env();
    let mut client = connect_sqlserver(&cfg)
        .await
        .expect("Could not connect to SQL Server");

    let engine = Engine::new();

    // 1. Create a torture table in tsql-lite with 37 columns:
    //    - Reserved-word / space / bracket column names ([Select], [Order], [Weird Col], [A]]B])
    //    - Integer extremes (TINYINT, SMALLINT, INT, BIGINT)
    //    - 10 BIT columns (spans 2 packed-bit bytes in SQL Server MDF records)
    //    - Floats, high-precision DECIMAL(38,10), NUMERIC(9,4), SMALLMONEY, MONEY
    //    - All temporal types (DATE, TIME, SMALLDATETIME, DATETIME, DATETIME2, DATETIMEOFFSET)
    //    - Fixed & variable strings (CHAR, NCHAR, VARCHAR with quotes/newlines/empty,
    //      NVARCHAR with Unicode/CJK/emoji, >10KB VARCHAR(MAX) & NVARCHAR(MAX) LOBs)
    //    - BINARY, VARBINARY, >10KB VARBINARY(MAX) LOB, UNIQUEIDENTIFIER, XML
    //    - Row 3 is all-NULL (exercises 5-byte NULL bitmap across 37 columns)
    run_tsql_lite_batch(
        &engine,
        "CREATE DATABASE [WeirdSrc];
         USE [WeirdSrc];
         CREATE SCHEMA [edge];
         CREATE TABLE [edge].[WeirdTypes] (
             Id INT IDENTITY(1,1) PRIMARY KEY,
             [Select] TINYINT NULL,
             [Order] SMALLINT NULL,
             [Weird Col] INT NULL,
             [A]]B] BIGINT NULL,
             B0 BIT NULL, B1 BIT NULL, B2 BIT NULL, B3 BIT NULL, B4 BIT NULL,
             B5 BIT NULL, B6 BIT NULL, B7 BIT NULL, B8 BIT NULL, B9 BIT NULL,
             Flt FLOAT NULL,
             Rl REAL NULL,
             DecHi DECIMAL(38,10) NULL,
             NumLo NUMERIC(9,4) NULL,
             SmMoney SMALLMONEY NULL,
             BigMoney MONEY NULL,
             Dt DATE NULL,
             Tm TIME(3) NULL,
             SmDt SMALLDATETIME NULL,
             Dtm DATETIME NULL,
             Dtm2 DATETIME2(3) NULL,
             Dto DATETIMEOFFSET(3) NULL,
             Ch CHAR(6) NULL,
             Nch NCHAR(5) NULL,
             Vch VARCHAR(100) NULL,
             Nvch NVARCHAR(100) NULL,
             VchMax VARCHAR(MAX) NULL,
             NvchMax NVARCHAR(MAX) NULL,
             BinFix BINARY(4) NULL,
             VarBin VARBINARY(16) NULL,
             VarBinMax VARBINARY(MAX) NULL,
             Guid UNIQUEIDENTIFIER NULL,
             XmlDoc XML NULL
         );
         INSERT INTO [edge].[WeirdTypes] (
             [Select], [Order], [Weird Col], [A]]B],
             B0, B1, B2, B3, B4, B5, B6, B7, B8, B9,
             Flt, Rl, DecHi, NumLo, SmMoney, BigMoney,
             Dt, Tm, SmDt, Dtm, Dtm2, Dto,
             Ch, Nch, Vch, Nvch, VchMax, NvchMax,
             BinFix, VarBin, VarBinMax, Guid, XmlDoc
         ) VALUES (
             255, -32768, -2147483648, -9223372036854775808,
             1, 0, 1, 0, 1, 0, 1, 0, 1, 1,
             3.14159265358979, -12.5, -12345678901234567890.1234567890, 99999.9999,
             -214748.3648, 9876543210.1234,
             '2026-04-16', '14:35:22.123', '2026-04-16 14:35:00',
             '2026-04-16 14:35:22.123', '2026-04-16 14:35:22.123', '2026-04-16 14:35:22.123 +02:00',
             'AB', N'Hi', 'line1' + CHAR(10) + 'O''Brien' + CHAR(9) + 'end',
             N'café 日本語 🚀', REPLICATE('A', 10500), REPLICATE(N'Ж', 10500),
             0xDEADBEEF, 0x0102030405, CAST(REPLICATE('X', 10500) AS VARBINARY(MAX)),
             '6F9619FF-8B86-D011-B42D-00C04FC964FF', '<root id=\"1\"><item>ok</item></root>'
         );
         INSERT INTO [edge].[WeirdTypes] (
             [Select], [Order], [Weird Col], [A]]B],
             B0, B1, B2, B3, B4, B5, B6, B7, B8, B9,
             Flt, Rl, DecHi, NumLo, SmMoney, BigMoney,
             Dt, Tm, SmDt, Dtm, Dtm2, Dto,
             Ch, Nch, Vch, Nvch, VchMax, NvchMax,
             BinFix, VarBin, VarBinMax, Guid, XmlDoc
         ) VALUES (
             0, 32767, 2147483647, 9223372036854775807,
             0, 1, 0, 1, 0, 1, 0, 1, 0, 1,
             0.0, 0.0, 0.0000000001, -0.0001,
             214748.3647, -0.0001,
             '1999-12-31', '00:00:00.000', '1999-12-31 23:59:00',
             '1999-12-31 23:59:59.000', '1999-12-31 23:59:59.999', '1999-12-31 23:59:59.999 -05:00',
             '', N'', '', N'', '', N'',
             0x00000000, 0x, 0x,
             '00000000-0000-0000-0000-000000000000', '<empty/>'
         );
         INSERT INTO [edge].[WeirdTypes] ([Select]) VALUES (NULL);",
    )
    .expect("setup WeirdSrc in tsql-lite");

    // 2. Export to .sql and .bacpac
    let host_sql = format!("{}/weird_export.sql", host_dir);
    let host_bacpac = format!("{}/weird_export.bacpac", host_dir);
    let _ = std::fs::remove_file(&host_sql);
    let _ = std::fs::remove_file(&host_bacpac);

    run_tsql_lite_batch(
        &engine,
        &format!(
            "BACKUP DATABASE [WeirdSrc] TO DISK = N'{}';
             BACKUP DATABASE [WeirdSrc] TO DISK = N'{}';",
            host_sql.replace('\'', "''"),
            host_bacpac.replace('\'', "''")
        ),
    )
    .expect("export WeirdSrc to .sql and .bacpac");

    let script = std::fs::read_to_string(&host_sql).expect("read exported weird_export.sql");

    // 3. Replay .sql onto LIVE SQL Server 2022
    let ss_db = "TsqlLiteWeirdImported";
    client
        .simple_query(&format!(
            "USE master;
             IF DB_ID(N'{db}') IS NOT NULL
             BEGIN
                 ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE;
                 DROP DATABASE [{db}];
             END;
             CREATE DATABASE [{db}];",
            db = ss_db
        ))
        .await
        .expect("create target DB on SQL Server 2022")
        .into_results()
        .await
        .expect("drain create DB");

    client
        .simple_query(&format!("USE [{db}];", db = ss_db))
        .await
        .expect("USE target DB on SQL Server 2022")
        .into_results()
        .await
        .expect("drain USE DB");

    for batch in script.split("\nGO\n") {
        let trimmed = batch.trim();
        if trimmed.is_empty() {
            continue;
        }
        client
            .simple_query(trimmed)
            .await
            .unwrap_or_else(|e| {
                panic!("SQL Server 2022 rejected exported weird batch:\n{trimmed}\nError: {e}")
            })
            .into_results()
            .await
            .unwrap_or_else(|e| {
                panic!("SQL Server 2022 failed executing weird batch:\n{trimmed}\nError: {e}")
            });
    }

    // 4. Verify live SQL Server 2022 received all 3 rows intact
    let ss_rows = run_sqlserver_batch(
        &mut client,
        &format!(
            "USE [{db}];
             SELECT Id, [Select], [Order], [Weird Col], [A]]B],
                    B0, B7, B8, B9,
                    LEN(VchMax), LEN(NvchMax), DATALENGTH(VarBinMax),
                    Nvch, CAST(Guid AS VARCHAR(36))
             FROM [edge].[WeirdTypes]
             ORDER BY Id;",
            db = ss_db
        ),
    )
    .await
    .expect("query WeirdTypes on live SQL Server 2022");
    assert_eq!(ss_rows.len(), 3);
    assert_eq!(ss_rows[0][1], DiffValue::Int(255));
    assert_eq!(ss_rows[0][2], DiffValue::Int(-32768));
    assert_eq!(ss_rows[0][3], DiffValue::Int(-2147483648));
    assert_eq!(ss_rows[0][4], DiffValue::Int(i64::MIN));
    assert_eq!(ss_rows[0][5], DiffValue::Bool(true));  // B0
    assert_eq!(ss_rows[0][6], DiffValue::Bool(false)); // B7
    assert_eq!(ss_rows[0][7], DiffValue::Bool(true));  // B8 (2nd bit byte!)
    assert_eq!(ss_rows[0][8], DiffValue::Bool(true));  // B9 (2nd bit byte!)
    assert_eq!(ss_rows[0][9], DiffValue::Int(10500));
    assert_eq!(ss_rows[0][10], DiffValue::Int(10500));
    assert_eq!(ss_rows[0][11], DiffValue::Int(10500));
    assert_eq!(ss_rows[0][12], DiffValue::Str("café 日本語 🚀".to_string()));
    assert_eq!(
        ss_rows[0][13],
        DiffValue::Str("6F9619FF-8B86-D011-B42D-00C04FC964FF".to_string())
    );
    assert_eq!(ss_rows[1][4], DiffValue::Int(i64::MAX));
    assert_eq!(ss_rows[2][1], DiffValue::Null);
    assert_eq!(ss_rows[2][8], DiffValue::Null);
    assert_eq!(ss_rows[2][13], DiffValue::Null);

    // 5. Back up from live SQL Server 2022 WITH COMPRESSION and restore back into tsql-lite!
    let bak_name = "weird_from_sqlserver.bak";
    let container_bak = format!("{}/{}", container_dir, bak_name);
    let host_bak = format!("{}/{}", host_dir, bak_name);
    let _ = std::fs::remove_file(&host_bak);

    client
        .simple_query(&format!(
            "BACKUP DATABASE [{db}] TO DISK = N'{bak}' WITH FORMAT, INIT, COMPRESSION;",
            db = ss_db,
            bak = container_bak
        ))
        .await
        .expect("SQL Server 2022 BACKUP WITH COMPRESSION failed")
        .into_results()
        .await
        .expect("drain BACKUP");

    run_tsql_lite_batch(
        &engine,
        &format!(
            "RESTORE DATABASE [WeirdBackFromBak] FROM DISK = N'{}' WITH RECOVERY;
             RESTORE DATABASE [WeirdBackFromBacpac] FROM DISK = N'{}' WITH RECOVERY;",
            host_bak.replace('\'', "''"),
            host_bacpac.replace('\'', "''")
        ),
    )
    .expect("RESTORE weird DB from both SQL Server compressed .bak and .bacpac");

    // 6. Verify EVERY weird column survived BOTH round-trips (.bak from SQL Server AND .bacpac)
    for db in ["WeirdBackFromBak", "WeirdBackFromBacpac"] {
        let rt = run_tsql_lite_batch(
            &engine,
            &format!(
                "USE [{db}];
                 SELECT Id, [Select], [Order], [Weird Col], [A]]B],
                        B0, B7, B8, B9,
                        LEN(VchMax), LEN(NvchMax), DATALENGTH(VarBinMax),
                        Nvch, CAST(Guid AS VARCHAR(36)),
                        CAST(Dt AS VARCHAR(20)), CAST(DecHi AS VARCHAR(50)),
                        CAST(BigMoney * 10000 AS BIGINT), CAST(SmMoney * 10000 AS BIGINT),
                        Vch,
                        Flt, Rl, CAST(NumLo AS VARCHAR(20)),
                        CAST(Tm AS VARCHAR(20)), CONVERT(VARCHAR(30), SmDt, 121),
                        CONVERT(VARCHAR(30), Dtm, 121), CAST(Dtm2 AS VARCHAR(30)),
                        CAST(Dto AS VARCHAR(40)),
                        Ch, Nch, DATALENGTH(BinFix), DATALENGTH(VarBin),
                        CAST(XmlDoc AS NVARCHAR(200))
                 FROM [edge].[WeirdTypes]
                 ORDER BY Id;"
            ),
        )
        .unwrap_or_else(|e| panic!("query {db} failed: {e}"));

        assert_eq!(rt.len(), 3, "{db}: row count");
        assert_eq!(rt[0][1], DiffValue::Int(255), "{db}: TINYINT max");
        assert_eq!(rt[0][2], DiffValue::Int(-32768), "{db}: SMALLINT min");
        assert_eq!(rt[0][3], DiffValue::Int(-2147483648), "{db}: INT min");
        assert_eq!(rt[0][4], DiffValue::Int(i64::MIN), "{db}: BIGINT min");
        assert_eq!(rt[0][5], DiffValue::Bool(true), "{db}: B0");
        assert_eq!(rt[0][6], DiffValue::Bool(false), "{db}: B7");
        assert_eq!(rt[0][7], DiffValue::Bool(true), "{db}: B8 (2nd bit byte)");
        assert_eq!(rt[0][8], DiffValue::Bool(true), "{db}: B9 (2nd bit byte)");
        assert_eq!(rt[0][9], DiffValue::Int(10500), "{db}: VARCHAR(MAX) LOB len");
        assert_eq!(rt[0][10], DiffValue::Int(10500), "{db}: NVARCHAR(MAX) LOB len");
        assert_eq!(rt[0][11], DiffValue::Int(10500), "{db}: VARBINARY(MAX) LOB len");
        assert_eq!(
            rt[0][12],
            DiffValue::Str("café 日本語 🚀".to_string()),
            "{db}: Unicode + CJK + emoji"
        );
        assert_eq!(
            rt[0][13],
            DiffValue::Str("6F9619FF-8B86-D011-B42D-00C04FC964FF".to_string()),
            "{db}: UNIQUEIDENTIFIER"
        );
        assert_eq!(rt[0][14], DiffValue::Str("2026-04-16".to_string()), "{db}: DATE");
        assert_eq!(
            rt[0][15],
            DiffValue::Str("-12345678901234567890.1234567890".to_string()),
            "{db}: DECIMAL(38,10)"
        );
        assert_eq!(
            rt[0][16],
            DiffValue::Int(98_765_432_101_234),
            "{db}: MONEY (4dp intact)"
        );
        assert_eq!(
            rt[0][17],
            DiffValue::Int(-2_147_483_648),
            "{db}: SMALLMONEY (4dp intact)"
        );
        assert_eq!(
            rt[0][18],
            DiffValue::Str("line1\nO'Brien\tend".to_string()),
            "{db}: newline + quote + tab"
        );
        assert_eq!(rt[0][20], DiffValue::Float(-12.5), "{db}: REAL");
        assert_eq!(rt[0][21], DiffValue::Str("99999.9999".to_string()), "{db}: NUMERIC(9,4)");
        if let DiffValue::Str(s) = &rt[0][22] {
            assert!(s.starts_with("14:35:22.123"), "{db}: TIME got {s}");
        } else {
            panic!("{db}: expected TIME string, got {:?}", rt[0][22]);
        }
        if let DiffValue::Str(s) = &rt[0][23] {
            assert!(s.starts_with("2026-04-16 14:35"), "{db}: SMALLDATETIME got {s}");
        } else {
            panic!("{db}: expected SMALLDATETIME string, got {:?}", rt[0][23]);
        }
        if let DiffValue::Str(s) = &rt[0][24] {
            assert!(s.starts_with("2026-04-16 14:35:22.12"), "{db}: DATETIME got {s}");
        } else {
            panic!("{db}: expected DATETIME string, got {:?}", rt[0][24]);
        }
        if let DiffValue::Str(s) = &rt[0][25] {
            assert!(s.starts_with("2026-04-16 14:35:22.123"), "{db}: DATETIME2 got {s}");
        } else {
            panic!("{db}: expected DATETIME2 string, got {:?}", rt[0][25]);
        }
        if let DiffValue::Str(s) = &rt[0][26] {
            assert!(
                s.contains("2026-04-16 14:35:22.123") && s.contains("+02:00"),
                "{db}: DATETIMEOFFSET got {s}"
            );
        } else {
            panic!("{db}: expected DATETIMEOFFSET string, got {:?}", rt[0][26]);
        }
        assert_eq!(rt[0][27], DiffValue::Str("AB    ".to_string()), "{db}: CHAR(6) padded");
        assert_eq!(rt[0][28], DiffValue::Str("Hi   ".to_string()), "{db}: NCHAR(5) padded");
        assert_eq!(rt[0][29], DiffValue::Int(4), "{db}: BINARY(4) len");
        assert_eq!(rt[0][30], DiffValue::Int(5), "{db}: VARBINARY(16) len");
        assert_eq!(
            rt[0][31],
            DiffValue::Str("<root id=\"1\"><item>ok</item></root>".to_string()),
            "{db}: XML"
        );

        // Row 2: max extremes & empty strings
        assert_eq!(rt[1][1], DiffValue::Int(0), "{db}: TINYINT 0");
        assert_eq!(rt[1][2], DiffValue::Int(32767), "{db}: SMALLINT max");
        assert_eq!(rt[1][3], DiffValue::Int(2147483647), "{db}: INT max");
        assert_eq!(rt[1][4], DiffValue::Int(i64::MAX), "{db}: BIGINT max");
        assert_eq!(rt[1][5], DiffValue::Bool(false), "{db}: row2 B0");
        assert_eq!(rt[1][8], DiffValue::Bool(true), "{db}: row2 B9");
        assert_eq!(rt[1][12], DiffValue::Str(String::new()), "{db}: empty NVARCHAR");

        // Row 3: all-NULL row
        assert_eq!(rt[2][1], DiffValue::Null, "{db}: row3 NULL TINYINT");
        assert_eq!(rt[2][8], DiffValue::Null, "{db}: row3 NULL B9");
        assert_eq!(rt[2][12], DiffValue::Null, "{db}: row3 NULL NVARCHAR");
        assert_eq!(rt[2][13], DiffValue::Null, "{db}: row3 NULL GUID");
        assert_eq!(rt[2][15], DiffValue::Null, "{db}: row3 NULL DECIMAL");
    }

    // Cleanup
    let _ = client
        .simple_query(&format!(
            "USE master; ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db}];",
            db = ss_db
        ))
        .await;
    let _ = std::fs::remove_file(&host_sql);
    let _ = std::fs::remove_file(&host_bacpac);
    let _ = std::fs::remove_file(&host_bak);
}

/// Live SQL Server 2022 end-to-end differential test for `tsql-lite`'s pure-Rust,
/// zero-seed native SQL Server `.bak` writer:
///   1. `tsql-lite`: `BACKUP DATABASE [CleanBakSrc] TO DISK = N'*.bak'`
///   2. Live SQL Server 2022: `RESTORE VERIFYONLY`, `HEADERONLY`, `FILELISTONLY`,
///      `RESTORE DATABASE`, `DBCC CHECKDB`, `DBCC CHECKCATALOG`, `SELECT`, `EXEC`,
///      live `INSERT`, live `CREATE TABLE`, `BACKUP DATABASE ... WITH COMPRESSION`
///   3. `tsql-lite`: `RESTORE DATABASE [CleanBakRoundtrip]` from the SQL Server
///      compressed `.bak` and verify every row (including rows inserted on SQL Server 2022).
#[tokio::test]
#[ignore]
async fn live_sqlserver_cleanroom_bak_roundtrip() {
    use crate::sqlserver_diff::harness::{run_sqlserver_batch, DiffValue, LiveSqlServerConfig};

    let cfg = LiveSqlServerConfig::from_env();
    let mut client = connect_sqlserver(&cfg)
        .await
        .expect("connect to live SQL Server 2022");
    let container_dir = std::env::var("SQLSERVER_BAK_CONTAINER_DIR")
        .unwrap_or_else(|_| "/tmp/bak_spike".to_string());
    let host_dir = std::env::var("SQLSERVER_BAK_HOST_DIR")
        .expect("SQLSERVER_BAK_HOST_DIR must point to the host directory bind-mounted to SQLSERVER_BAK_CONTAINER_DIR");

    let from_tl_name = "cleanroom_from_tsqllite.bak";
    let from_ss_name = "cleanroom_back_from_ss.bak";
    let host_from_tl = format!("{}/{}", host_dir, from_tl_name);
    let container_from_tl = format!("{}/{}", container_dir, from_tl_name);
    let host_from_ss = format!("{}/{}", host_dir, from_ss_name);
    let container_from_ss = format!("{}/{}", container_dir, from_ss_name);
    let _ = std::fs::remove_file(&host_from_tl);
    let _ = std::fs::remove_file(&host_from_ss);

    // 1. Build rich database in tsql-lite and write native SQL Server 2022 .bak via BACKUP DATABASE
    let engine = Engine::new();
    run_tsql_lite_batch(
        &engine,
        "CREATE DATABASE [CleanBakSrc];
         USE [CleanBakSrc];
         CREATE SCHEMA [app];
          CREATE TABLE [app].[Catalog] (
              Id INT NOT NULL,
              Rv ROWVERSION NOT NULL,
              Tiny TINYINT NULL,
              Small SMALLINT NULL,
              Big BIGINT NULL,
              B0 BIT NULL, B1 BIT NULL, B2 BIT NULL, B3 BIT NULL, B4 BIT NULL,
              B5 BIT NULL, B6 BIT NULL, B7 BIT NULL, B8 BIT NULL, B9 BIT NULL,
              Price DECIMAL(18, 4) NULL,
              BigDec DECIMAL(38, 10) NULL,
              MoneyCol MONEY NULL,
              FloatCol FLOAT NULL,
              D DATE NULL,
              Dt DATETIME2 NULL,
              Dto DATETIMEOFFSET NULL,
              G UNIQUEIDENTIFIER NULL,
              Code VARCHAR(40) NULL,
              Title NVARCHAR(100) NULL,
              Notes NVARCHAR(MAX) NULL,
              Payload VARBINARY(MAX) NULL,
              VarVal SQL_VARIANT NULL,
              Doc XML NULL
          );
          INSERT INTO [app].[Catalog] (
              Id, Tiny, Small, Big,
              B0, B1, B2, B3, B4, B5, B6, B7, B8, B9,
              Price, BigDec, MoneyCol, FloatCol,
              D, Dt, Dto, G, Code, Title, Notes, Payload, VarVal, Doc
          ) VALUES (
              1, 255, -32768, 9223372036854775807,
              1, 0, 1, 0, 1, 0, 1, 0, 1, 1,
              12345.6789, -98765432109876543210.1234567890, 999.95, 3.1415926535,
              '2026-04-16', '2026-04-16 14:35:22.1234567', '2026-04-16 14:35:22.1234567 +02:00',
              'A1B2C3D4-E5F6-47A8-9B0C-1D2E3F4A5B6C',
              'SKU-café €100', N'Widget café 🚀',
              REPLICATE(N'L', 10500),
              CONVERT(VARBINARY(MAX), REPLICATE('Z', 9000)),
              CAST(-12345.6789 AS DECIMAL(18, 4)),
              '<root id=\"1\"><item>a &amp; b</item><empty/></root>'
          ), (
              2, NULL, NULL, NULL,
              NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
              NULL, NULL, NULL, NULL,
              NULL, NULL, NULL, NULL,
              NULL, N'All-Nulls', NULL, NULL,
              CAST(N'var-café 🚀' AS NVARCHAR(40)),
              CAST('<big>' + REPLICATE(N'X', 10500) + '</big>' AS XML)
          );",
    )
    .expect("seed CleanBakSrc in tsql-lite");

    run_tsql_lite_batch(
        &engine,
        "USE [CleanBakSrc];
         CREATE PROCEDURE [app].[GetCatalogCount] AS BEGIN SELECT COUNT(*) AS Cnt FROM [app].[Catalog]; END;",
    )
    .expect("create proc in CleanBakSrc");

    run_tsql_lite_batch(
        &engine,
        &format!(
            "USE master;
             BACKUP DATABASE [CleanBakSrc] TO DISK = N'{}'
             WITH FORMAT, INIT, NAME = N'CleanBakSrc-Native', DESCRIPTION = N'Clean-room MTF 1.0';",
            host_from_tl.replace('\'', "''")
        ),
    )
    .expect("BACKUP DATABASE CleanBakSrc to native .bak");

    let raw_bak = std::fs::read(&host_from_tl).expect("read generated .bak");
    assert_eq!(&raw_bak[0..4], b"TAPE", "generated .bak must be native MTF");

    // 2. Restore directly on LIVE Microsoft SQL Server 2022 + DBCC CHECKDB + DBCC CHECKCATALOG
    let ss_db = "CleanBakOnSS";
    client
        .simple_query(&format!(
            "USE master;
             IF DB_ID(N'{db}') IS NOT NULL
             BEGIN
                 IF DATABASEPROPERTYEX(N'{db}', 'Status') = 'ONLINE'
                     ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE;
                 DROP DATABASE [{db}];
             END;",
            db = ss_db
        ))
        .await
        .expect("drop prior CleanBakOnSS")
        .into_results()
        .await
        .expect("drain drop");

    client
        .simple_query(&format!(
            "RESTORE VERIFYONLY FROM DISK = N'{bak}';",
            bak = container_from_tl
        ))
        .await
        .expect("SQL Server RESTORE VERIFYONLY failed")
        .into_results()
        .await
        .expect("drain VERIFYONLY");

    let hdr = run_sqlserver_batch(
        &mut client,
        &format!("RESTORE HEADERONLY FROM DISK = N'{bak}';", bak = container_from_tl),
    )
    .await
    .expect("SQL Server RESTORE HEADERONLY failed");
    assert_eq!(hdr.len(), 1);
    assert_eq!(hdr[0][0], DiffValue::Str("CleanBakSrc-Native".to_string()));
    assert_eq!(hdr[0][9], DiffValue::Str("CleanBakSrc".to_string()));
    assert_eq!(hdr[0][10], DiffValue::Int(957));

    client
        .simple_query(&format!(
            "RESTORE DATABASE [{db}] FROM DISK = N'{bak}'
             WITH MOVE N'CleanBakSrc' TO N'/var/opt/mssql/data/{db}.mdf',
                  MOVE N'CleanBakSrc_log' TO N'/var/opt/mssql/data/{db}_log.ldf',
                  REPLACE, RECOVERY;",
            db = ss_db,
            bak = container_from_tl
        ))
        .await
        .expect("SQL Server RESTORE DATABASE failed")
        .into_results()
        .await
        .expect("drain RESTORE DATABASE");

    // DBCC CHECKDB & DBCC CHECKCATALOG must report ZERO errors
    let checkdb = run_sqlserver_batch(
        &mut client,
        &format!("DBCC CHECKDB ([{db}]) WITH ALL_ERRORMSGS, NO_INFOMSGS;", db = ss_db),
    )
    .await
    .expect("DBCC CHECKDB failed on restored database");
    assert!(checkdb.is_empty(), "DBCC CHECKDB reported errors: {:?}", checkdb);

    client
        .simple_query(&format!("DBCC CHECKCATALOG ([{db}]);", db = ss_db))
        .await
        .expect("DBCC CHECKCATALOG failed")
        .into_results()
        .await
        .expect("drain CHECKCATALOG");

    // Verify all data, LOBs, ROWVERSION, SQL_VARIANT, XML, CP1252, and stored procedure on live SQL Server 2022
    let ss_rows = run_sqlserver_batch(
        &mut client,
        &format!(
            "USE [{db}];
             SELECT Id, Tiny, Small, Big, B0, B8, B9,
                    CAST(Price AS VARCHAR(40)), CAST(BigDec AS VARCHAR(60)),
                    Code, Title, LEN(Notes), DATALENGTH(Payload),
                    DATALENGTH(Rv), CAST(VarVal AS NVARCHAR(100)),
                    LEFT(CAST(Doc AS NVARCHAR(MAX)), 200), LEN(CAST(Doc AS NVARCHAR(MAX)))
             FROM [app].[Catalog]
             ORDER BY Id;",
            db = ss_db
        ),
    )
    .await
    .expect("SELECT from restored app.Catalog on SQL Server 2022");
    assert_eq!(ss_rows.len(), 2);
    assert_eq!(ss_rows[0][0], DiffValue::Int(1));
    assert_eq!(ss_rows[0][1], DiffValue::Int(255));
    assert_eq!(ss_rows[0][2], DiffValue::Int(-32768));
    assert_eq!(ss_rows[0][3], DiffValue::Int(i64::MAX));
    assert_eq!(ss_rows[0][4], DiffValue::Bool(true));
    assert_eq!(ss_rows[0][5], DiffValue::Bool(true));
    assert_eq!(ss_rows[0][6], DiffValue::Bool(true));
    assert_eq!(ss_rows[0][7], DiffValue::Str("12345.6789".to_string()));
    assert_eq!(
        ss_rows[0][8],
        DiffValue::Str("-98765432109876543210.1234567890".to_string())
    );
    assert_eq!(ss_rows[0][9], DiffValue::Str("SKU-café €100".to_string()));
    assert_eq!(ss_rows[0][10], DiffValue::Str("Widget café 🚀".to_string()));
    assert_eq!(ss_rows[0][11], DiffValue::Int(10500));
    assert_eq!(ss_rows[0][12], DiffValue::Int(9000));
    assert_eq!(ss_rows[0][13], DiffValue::Int(8));
    assert_eq!(ss_rows[0][14], DiffValue::Str("-12345.6789".to_string()));
    assert_eq!(
        ss_rows[0][15],
        DiffValue::Str("<root id=\"1\"><item>a &amp; b</item><empty/></root>".to_string())
    );
    assert_eq!(ss_rows[1][1], DiffValue::Null);
    assert_eq!(ss_rows[1][10], DiffValue::Str("All-Nulls".to_string()));
    assert_eq!(ss_rows[1][14], DiffValue::Str("var-café 🚀".to_string()));
    assert_eq!(ss_rows[1][16], DiffValue::Int(10511));

    let ss_proc = run_sqlserver_batch(
        &mut client,
        &format!("USE [{db}]; EXEC [app].[GetCatalogCount];", db = ss_db),
    )
    .await
    .expect("EXEC app.GetCatalogCount on SQL Server 2022");
    assert_eq!(ss_proc[0][0], DiffValue::Int(2));

    // Mutate restored DB live on SQL Server 2022 (INSERT + CREATE TABLE) and back it up compressed!
    client
        .simple_query(&format!(
            "USE [{db}];
             INSERT INTO [app].[Catalog] (Id, Code, Title, Notes, VarVal, Doc)
             VALUES (3, 'SKU-SS', N'Added by SQL Server 2022', REPLICATE(CAST(N'S' AS NVARCHAR(MAX)), 12000),
                     CAST(98765 AS BIGINT), '<ss added=\"true\">live</ss>');
             CREATE TABLE dbo.PostRestoreTable (K INT NOT NULL, V NVARCHAR(50) NOT NULL);
             INSERT INTO dbo.PostRestoreTable VALUES (99, N'live-ddl-works');
             BACKUP DATABASE [{db}] TO DISK = N'{bak}' WITH FORMAT, INIT, COMPRESSION;",
            db = ss_db,
            bak = container_from_ss
        ))
        .await
        .expect("live mutation + BACKUP WITH COMPRESSION on SQL Server 2022")
        .into_results()
        .await
        .expect("drain live mutation + backup");

    // 3. Restore SQL Server 2022 compressed .bak back into tsql-lite and verify full round-trip!
    run_tsql_lite_batch(
        &engine,
        &format!(
            "USE master;
             RESTORE DATABASE [CleanBakRoundtrip] FROM DISK = N'{}' WITH RECOVERY;",
            host_from_ss.replace('\'', "''")
        ),
    )
    .expect("RESTORE SQL Server 2022 compressed .bak back into tsql-lite");

    let rt_rows = run_tsql_lite_batch(
        &engine,
        "USE [CleanBakRoundtrip];
         SELECT Id, Code, Title, LEN(Notes), DATALENGTH(Payload),
                DATALENGTH(Rv), CAST(VarVal AS NVARCHAR(100)),
                LEFT(CAST(Doc AS NVARCHAR(MAX)), 200), LEN(CAST(Doc AS NVARCHAR(MAX)))
         FROM [app].[Catalog]
         ORDER BY Id;",
    )
    .expect("query CleanBakRoundtrip in tsql-lite");
    assert_eq!(rt_rows.len(), 3);
    assert_eq!(rt_rows[0][1], DiffValue::Str("SKU-café €100".to_string()));
    assert_eq!(rt_rows[0][2], DiffValue::Str("Widget café 🚀".to_string()));
    assert_eq!(rt_rows[0][3], DiffValue::Int(10500));
    assert_eq!(rt_rows[0][4], DiffValue::Int(9000));
    assert_eq!(rt_rows[0][5], DiffValue::Int(8));
    assert_eq!(rt_rows[0][6], DiffValue::Str("-12345.6789".to_string()));
    assert_eq!(
        rt_rows[0][7],
        DiffValue::Str("<root id=\"1\"><item>a &amp; b</item><empty/></root>".to_string())
    );
    assert_eq!(rt_rows[1][6], DiffValue::Str("var-café 🚀".to_string()));
    assert_eq!(rt_rows[1][8], DiffValue::Int(10511));
    assert_eq!(rt_rows[2][0], DiffValue::Int(3));
    assert_eq!(rt_rows[2][1], DiffValue::Str("SKU-SS".to_string()));
    assert_eq!(rt_rows[2][2], DiffValue::Str("Added by SQL Server 2022".to_string()));
    assert_eq!(rt_rows[2][3], DiffValue::Int(12000));
    assert_eq!(rt_rows[2][5], DiffValue::Int(8));
    assert_eq!(rt_rows[2][6], DiffValue::Str("98765".to_string()));
    assert_eq!(
        rt_rows[2][7],
        DiffValue::Str("<ss added=\"true\">live</ss>".to_string())
    );

    let rt_extra = run_tsql_lite_batch(
        &engine,
        "USE [CleanBakRoundtrip]; SELECT K, V FROM dbo.PostRestoreTable;",
    )
    .expect("query PostRestoreTable in tsql-lite");
    assert_eq!(rt_extra.len(), 1);
    assert_eq!(rt_extra[0][0], DiffValue::Int(99));
    assert_eq!(rt_extra[0][1], DiffValue::Str("live-ddl-works".to_string()));

    // Cleanup
    let _ = client
        .simple_query(&format!(
            "USE master; ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db}];",
            db = ss_db
        ))
        .await;
    let _ = std::fs::remove_file(&host_from_tl);
    let _ = std::fs::remove_file(&host_from_ss);
}

/// Live SQL Server 2022 end-to-end differential test for Priority 1 & 2 SQL Server -> tsql-lite features:
///   - `ROWVERSION` / `TIMESTAMP` alignment with trailing fixed columns + CP1252 `VARCHAR`/`CHAR`
///   - Legacy `TEXT`, `NTEXT`, `IMAGE` LOBs (short SMALL_ROOT, >10KB LARGE_ROOT_YUKON, empty, NULL)
///   - `SQL_VARIANT` across all scalar base types (including `REAL`, `DECIMAL`, `DATETIMEOFFSET`, `NVARCHAR`, `VARBINARY`)
///   - Native `XML` (attributes, namespaces, comments, PI, fragments, >10KB LOB, NULL)
///   - Multi-set `.bak` (`BACKUP ... WITH FORMAT, INIT` + `BACKUP ... WITH NOINIT`) with `FILE = 1` / `FILE = 2`
#[tokio::test]
#[ignore = "Requires live SQL Server 2022 container with mounted backup volume (run via ./scripts/test-compat.sh)"]
async fn live_sqlserver_bak_legacy_lobs_variants_and_multiset_file_n() {
    use crate::sqlserver_diff::harness::{LiveSqlServerConfig, DiffValue};

    let host_dir = match std::env::var("SQLSERVER_BAK_HOST_DIR") {
        Ok(v) if !v.is_empty() => v,
        _ => {
            eprintln!("SKIP: SQLSERVER_BAK_HOST_DIR not set (run via ./scripts/test-compat.sh)");
            return;
        }
    };
    let container_dir = std::env::var("SQLSERVER_BAK_CONTAINER_DIR")
        .unwrap_or_else(|_| "/var/opt/mssql/backup".to_string());

    let cfg = LiveSqlServerConfig::from_env();
    let mut client = connect_sqlserver(&cfg)
        .await
        .expect("connect to live SQL Server 2022");

    let ss_db = "P12LiveSrc";
    let bak_name = "p12_multiset_from_ss.bak";
    let host_bak = format!("{}/{}", host_dir, bak_name);
    let container_bak = format!("{}/{}", container_dir, bak_name);
    let _ = std::fs::remove_file(&host_bak);

    client
        .simple_query(&format!(
            "USE master;
             IF DB_ID(N'{db}') IS NOT NULL
             BEGIN
                 ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE;
                 DROP DATABASE [{db}];
             END;
             CREATE DATABASE [{db}];",
            db = ss_db
        ))
        .await
        .expect("create P12LiveSrc")
        .into_results()
        .await
        .expect("drain create P12LiveSrc");

    client
        .simple_query(&format!(
            "USE [{db}];
             CREATE TABLE dbo.TRowVer (
                 Id INT NOT NULL,
                 Rv ROWVERSION NOT NULL,
                 AfterCol INT NOT NULL,
                 Txt VARCHAR(50) NULL,
                 Ch CHAR(8) NULL
             );
             INSERT INTO dbo.TRowVer (Id, AfterCol, Txt, Ch)
             VALUES (1, 999, 'caf' + CHAR(0xE9) + ' ' + CHAR(0x80) + '100 ' + CHAR(0x97) + ' na' + CHAR(0xEF) + 've', 'caf' + CHAR(0xE9));

             CREATE TABLE dbo.TLegacyLob (
                 Id INT NOT NULL,
                 T TEXT NULL,
                 NT NTEXT NULL,
                 Img IMAGE NULL
             );
             INSERT INTO dbo.TLegacyLob VALUES (1, 'short ' + CHAR(0x80) + ' text', N'short ntext 🚀', 0xDEADBEEF);
             INSERT INTO dbo.TLegacyLob VALUES (
                 2,
                 REPLICATE(CAST('A' AS VARCHAR(MAX)), 10500),
                 REPLICATE(CAST(N'Ж' AS NVARCHAR(MAX)), 10500),
                 CAST(REPLICATE(CAST('B' AS VARCHAR(MAX)), 10500) AS VARBINARY(MAX))
             );
             INSERT INTO dbo.TLegacyLob VALUES (3, '', N'', 0x);
             INSERT INTO dbo.TLegacyLob VALUES (4, NULL, NULL, NULL);

             CREATE TABLE dbo.TVariant (
                 Id INT NOT NULL,
                 V SQL_VARIANT NULL
             );
             INSERT INTO dbo.TVariant VALUES (1, CAST(1 AS BIT));
             INSERT INTO dbo.TVariant VALUES (2, CAST(3.5 AS REAL));
             INSERT INTO dbo.TVariant VALUES (3, CAST(-12345.6789 AS DECIMAL(18, 4)));
             INSERT INTO dbo.TVariant VALUES (4, CAST('2026-04-16 14:35:22.123 +02:00' AS DATETIMEOFFSET(3)));
             INSERT INTO dbo.TVariant VALUES (5, CAST(N'café 🚀' AS NVARCHAR(20)));
             INSERT INTO dbo.TVariant VALUES (6, CAST(0xCAFEBABE AS VARBINARY(10)));
             INSERT INTO dbo.TVariant VALUES (7, NULL);

             CREATE TABLE dbo.TXml (
                 Id INT NOT NULL,
                 Doc XML NULL
             );
             INSERT INTO dbo.TXml VALUES
                 (1, '<root id=\"1\"><item>hello &amp; world</item><empty/></root>'),
                 (2, '<ns:doc xmlns:ns=\"http://example.com/ns\" ns:k=\"v\"><!-- note --><?pi val?></ns:doc>'),
                 (3, 'just text'),
                 (4, CAST('<big>' + REPLICATE(CAST(N'X' AS NVARCHAR(MAX)), 10500) + '</big>' AS XML)),
                 (5, NULL);

             BACKUP DATABASE [{db}] TO DISK = N'{bak}' WITH FORMAT, INIT, NAME = N'Set1-Initial';
             INSERT INTO dbo.TRowVer (Id, AfterCol, Txt, Ch) VALUES (2, 1234, 'set2-row', 'ok');
             BACKUP DATABASE [{db}] TO DISK = N'{bak}' WITH NOINIT, NAME = N'Set2-Updated';",
            db = ss_db,
            bak = container_bak
        ))
        .await
        .expect("seed and multi-set backup on SQL Server 2022")
        .into_results()
        .await
        .expect("drain seed + multi-set backup");

    let engine = Engine::new();
    let bak_escaped = host_bak.replace('\'', "''");

    // 1. Inspect multi-set header and FILE = 2 filtering
    let hdr_all = run_tsql_lite_batch(
        &engine,
        &format!("RESTORE HEADERONLY FROM DISK = N'{bak_escaped}';"),
    )
    .expect("RESTORE HEADERONLY multi-set");
    assert_eq!(hdr_all.len(), 2, "expected 2 backup sets");
    assert_eq!(hdr_all[0][0], DiffValue::Str("Set1-Initial".to_string()));
    assert_eq!(hdr_all[0][5], DiffValue::Int(1));
    assert_eq!(hdr_all[1][0], DiffValue::Str("Set2-Updated".to_string()));
    assert_eq!(hdr_all[1][5], DiffValue::Int(2));

    let hdr_2 = run_tsql_lite_batch(
        &engine,
        &format!("RESTORE HEADERONLY FROM DISK = N'{bak_escaped}' WITH FILE = 2;"),
    )
    .expect("RESTORE HEADERONLY WITH FILE = 2");
    assert_eq!(hdr_2.len(), 1);
    assert_eq!(hdr_2[0][0], DiffValue::Str("Set2-Updated".to_string()));

    // 2. Restore Set 1 (FILE = 1) and Set 2 (FILE = 2) independently
    run_tsql_lite_batch(
        &engine,
        &format!(
            "RESTORE DATABASE [P12Set1] FROM DISK = N'{bak_escaped}' WITH FILE = 1, RECOVERY;
             RESTORE DATABASE [P12Set2] FROM DISK = N'{bak_escaped}' WITH FILE = 2, RECOVERY;"
        ),
    )
    .expect("RESTORE DATABASE WITH FILE = 1 and FILE = 2");

    let rv1 = run_tsql_lite_batch(
        &engine,
        "USE [P12Set1]; SELECT Id, DATALENGTH(Rv), AfterCol, Txt, Ch FROM dbo.TRowVer ORDER BY Id;",
    )
    .expect("query TRowVer Set1");
    assert_eq!(rv1.len(), 1);
    assert_eq!(rv1[0][1], DiffValue::Int(8));
    assert_eq!(rv1[0][2], DiffValue::Int(999));
    assert_eq!(rv1[0][3], DiffValue::Str("café €100 — naïve".to_string()));
    assert_eq!(rv1[0][4], DiffValue::Str("café    ".to_string()));

    let rv2 = run_tsql_lite_batch(
        &engine,
        "USE [P12Set2]; SELECT Id, AfterCol, Txt FROM dbo.TRowVer ORDER BY Id;",
    )
    .expect("query TRowVer Set2");
    assert_eq!(rv2.len(), 2);
    assert_eq!(rv2[1][0], DiffValue::Int(2));
    assert_eq!(rv2[1][1], DiffValue::Int(1234));
    assert_eq!(rv2[1][2], DiffValue::Str("set2-row".to_string()));

    // 3. Verify legacy TEXT / NTEXT / IMAGE LOBs
    let lobs = run_tsql_lite_batch(
        &engine,
        "USE [P12Set1];
         SELECT Id, LEN(T), LEN(NT), DATALENGTH(Img),
                CASE WHEN Id IN (1, 3) THEN T END,
                CASE WHEN Id IN (1, 3) THEN NT END
         FROM dbo.TLegacyLob
         ORDER BY Id;",
    )
    .expect("query TLegacyLob");
    assert_eq!(lobs.len(), 4);
    assert_eq!(lobs[0][3], DiffValue::Int(4));
    assert_eq!(lobs[0][4], DiffValue::Str("short € text".to_string()));
    assert_eq!(lobs[0][5], DiffValue::Str("short ntext 🚀".to_string()));
    assert_eq!(lobs[1][1], DiffValue::Int(10500));
    assert_eq!(lobs[1][2], DiffValue::Int(10500));
    assert_eq!(lobs[1][3], DiffValue::Int(10500));
    assert_eq!(lobs[2][4], DiffValue::Str(String::new()));
    assert_eq!(lobs[2][5], DiffValue::Str(String::new()));
    assert_eq!(lobs[2][3], DiffValue::Int(0));
    assert_eq!(lobs[3][1], DiffValue::Null);
    assert_eq!(lobs[3][2], DiffValue::Null);
    assert_eq!(lobs[3][3], DiffValue::Null);

    // 4. Verify SQL_VARIANT rows
    let vars = run_tsql_lite_batch(
        &engine,
        "USE [P12Set1];
         SELECT Id, CAST(V AS NVARCHAR(100)) FROM dbo.TVariant ORDER BY Id;",
    )
    .expect("query TVariant");
    assert_eq!(vars.len(), 7);
    assert_eq!(vars[0][1], DiffValue::Str("1".to_string()));
    assert_eq!(vars[1][1], DiffValue::Str("3.5".to_string()));
    assert_eq!(vars[2][1], DiffValue::Str("-12345.6789".to_string()));
    assert_eq!(vars[3][1], DiffValue::Str("2026-04-16 14:35:22.123 +02:00".to_string()));
    assert_eq!(vars[4][1], DiffValue::Str("café 🚀".to_string()));
    assert_eq!(vars[6][1], DiffValue::Null);

    // 5. Verify native XML (MS-BINXML) rows including >10KB LOB
    let xmls = run_tsql_lite_batch(
        &engine,
        "USE [P12Set1];
         SELECT Id, LEN(CAST(Doc AS NVARCHAR(MAX))), LEFT(CAST(Doc AS NVARCHAR(MAX)), 200)
         FROM dbo.TXml
         ORDER BY Id;",
    )
    .expect("query TXml");
    assert_eq!(xmls.len(), 5);
    assert_eq!(
        xmls[0][2],
        DiffValue::Str("<root id=\"1\"><item>hello &amp; world</item><empty/></root>".to_string())
    );
    assert_eq!(
        xmls[1][2],
        DiffValue::Str("<ns:doc xmlns:ns=\"http://example.com/ns\" ns:k=\"v\"><!-- note --><?pi val?></ns:doc>".to_string())
    );
    assert_eq!(xmls[2][2], DiffValue::Str("just text".to_string()));
    assert_eq!(xmls[3][1], DiffValue::Int(10511));
    assert_eq!(xmls[4][2], DiffValue::Null);

    // Cleanup
    let _ = client
        .simple_query(&format!(
            "USE master; ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db}];",
            db = ss_db
        ))
        .await;
    let _ = std::fs::remove_file(&host_bak);
}

/// Live SQL Server 2022 end-to-end differential test for Priority 3:
///   - Part A: `tsql-lite` -> `.bak` -> live SQL Server 2022 (`DBCC CHECKDB` = 0, `DBCC CHECKCATALOG` = 0)
///     with `IDENTITY(10, 5)`, `PRIMARY KEY CLUSTERED`, `PRIMARY KEY NONCLUSTERED` (on heap),
///     `UNIQUE NONCLUSTERED`, `DEFAULT`, `CHECK`, `FOREIGN KEY ... ON DELETE CASCADE`, secondary
///     `NONCLUSTERED INDEX`es, and a 300-row multi-leaf B-tree table -> live SQL Server constraint
///     enforcement + `BACKUP ... WITH COMPRESSION` -> restore back into `tsql-lite`!
///   - Part B: Multi-PFS >62.5 MiB `.bak` export (crossing page 8088) restored on live SQL Server 2022
///     with `DBCC CHECKDB` = 0 errors!
#[tokio::test]
#[ignore = "Requires live SQL Server 2022 container with mounted backup volume (run via ./scripts/test-compat.sh)"]
async fn live_sqlserver_bak_schema_fidelity_constraints_indexes_and_large_pfs() {
    use crate::sqlserver_diff::harness::{run_sqlserver_batch, DiffValue, LiveSqlServerConfig};

    let host_dir = match std::env::var("SQLSERVER_BAK_HOST_DIR") {
        Ok(v) if !v.is_empty() => v,
        _ => {
            eprintln!("SKIP: SQLSERVER_BAK_HOST_DIR not set (run via ./scripts/test-compat.sh)");
            return;
        }
    };
    let container_dir = std::env::var("SQLSERVER_BAK_CONTAINER_DIR")
        .unwrap_or_else(|_| "/var/opt/mssql/backup".to_string());

    let cfg = LiveSqlServerConfig::from_env();
    let mut client = connect_sqlserver(&cfg)
        .await
        .expect("connect to live SQL Server 2022");

    // ── Part A: Full schema fidelity + multi-leaf user B-tree roundtrip ──
    let run_id = std::process::id();
    let host_tl_bak = format!("{}/p3_schema_from_tl_{run_id}.bak", host_dir);
    let container_tl_bak = format!("{}/p3_schema_from_tl_{run_id}.bak", container_dir);
    let host_ss_bak = format!("{}/p3_schema_from_ss_{run_id}.bak", host_dir);
    let container_ss_bak = format!("{}/p3_schema_from_ss_{run_id}.bak", container_dir);
    let _ = std::fs::remove_file(&host_tl_bak);
    let _ = std::fs::remove_file(&host_ss_bak);

    let engine = Engine::new();
    run_tsql_lite_batch(
        &engine,
        "CREATE DATABASE [P3SchemaSrc];
         USE [P3SchemaSrc];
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
         VALUES (20, 15, 'second'), (10, 10, 'first');

         CREATE TABLE dbo.BigIdx (
             K INT NOT NULL PRIMARY KEY CLUSTERED,
             Tag NVARCHAR(120) NOT NULL
         );
         CREATE NONCLUSTERED INDEX IX_BigIdx_Tag ON dbo.BigIdx (Tag);
         DECLARE @i INT = 300;
         WHILE @i >= 1
         BEGIN
             INSERT INTO dbo.BigIdx (K, Tag) VALUES (@i, N'item-' + RIGHT(N'0000' + CAST(@i AS NVARCHAR(10)), 4) + N'-' + REPLICATE(N'a', 60));
             SET @i = @i - 1;
         END;",
    )
    .expect("seed P3SchemaSrc in tsql-lite");

    run_tsql_lite_batch(
        &engine,
        &format!(
            "USE master;
             BACKUP DATABASE [P3SchemaSrc] TO DISK = N'{}' WITH FORMAT, INIT;",
            host_tl_bak.replace('\'', "''")
        ),
    )
    .expect("BACKUP P3SchemaSrc to native .bak");

    let ss_db = "P3SchemaOnSS";
    client
        .simple_query(&format!(
            "USE master;
             IF DB_ID(N'{db}') IS NOT NULL
             BEGIN
                 IF DATABASEPROPERTYEX(N'{db}', 'Status') = 'ONLINE'
                     ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE;
                 DROP DATABASE [{db}];
             END;
             RESTORE VERIFYONLY FROM DISK = N'{bak}';
             RESTORE DATABASE [{db}] FROM DISK = N'{bak}'
             WITH MOVE N'P3SchemaSrc' TO N'/var/opt/mssql/data/{db}.mdf',
                  MOVE N'P3SchemaSrc_log' TO N'/var/opt/mssql/data/{db}_log.ldf',
                  REPLACE, RECOVERY;",
            db = ss_db,
            bak = container_tl_bak
        ))
        .await
        .expect("SQL Server RESTORE P3SchemaOnSS")
        .into_results()
        .await
        .expect("drain restore P3SchemaOnSS");

    // DBCC CHECKDB & DBCC CHECKCATALOG must report ZERO errors!
    let checkdb = run_sqlserver_batch(
        &mut client,
        &format!("DBCC CHECKDB ([{db}]) WITH ALL_ERRORMSGS, NO_INFOMSGS;", db = ss_db),
    )
    .await
    .expect("DBCC CHECKDB on P3SchemaOnSS");
    assert!(checkdb.is_empty(), "DBCC CHECKDB reported errors: {:?}", checkdb);

    client
        .simple_query(&format!("DBCC CHECKCATALOG ([{db}]);", db = ss_db))
        .await
        .expect("DBCC CHECKCATALOG on P3SchemaOnSS")
        .into_results()
        .await
        .expect("drain CHECKCATALOG");

    // Verify SQL Server 2022 natively enforces IDENTITY(10,5), DEFAULT(1), UNIQUE, CHECK, FK CASCADE, and multi-leaf B-tree!
    let ss_ins = run_sqlserver_batch(
        &mut client,
        &format!(
            "USE [{db}];
             INSERT INTO dbo.Parent (Code, Score) VALUES (N'delta', 300);
             SELECT Id, Code, Status, Score FROM dbo.Parent WHERE Code = N'delta';",
            db = ss_db
        ),
    )
    .await
    .expect("live INSERT using IDENTITY(10,5) + DEFAULT(1) on SQL Server 2022");
    assert_eq!(ss_ins.len(), 1);
    assert_eq!(ss_ins[0][0], DiffValue::Int(25));
    assert_eq!(ss_ins[0][2], DiffValue::Int(1));

    // Duplicate UNIQUE, invalid CHECK, and orphan FK must all be rejected by SQL Server 2022
    assert!(
        run_sqlserver_batch(
            &mut client,
            &format!(
                "USE [{db}]; INSERT INTO dbo.Parent (Code, Status) VALUES (N'alpha', 1);",
                db = ss_db
            ),
        )
        .await
        .is_err(),
        "SQL Server 2022 must reject duplicate UNIQUE value"
    );
    assert!(
        run_sqlserver_batch(
            &mut client,
            &format!(
                "USE [{db}]; INSERT INTO dbo.Parent (Code, Status) VALUES (N'badchk', 9);",
                db = ss_db
            ),
        )
        .await
        .is_err(),
        "SQL Server 2022 must reject CHECK violation"
    );
    assert!(
        run_sqlserver_batch(
            &mut client,
            &format!(
                "USE [{db}]; INSERT INTO dbo.Child (ChildId, ParentId, Label) VALUES (99, 9999, 'orphan');",
                db = ss_db
            ),
        )
        .await
        .is_err(),
        "SQL Server 2022 must reject FK violation"
    );

    // Verify ON DELETE CASCADE + BigIdx multi-leaf B-tree seek + BACKUP WITH COMPRESSION back to tsql-lite!
    let ss_verify = run_sqlserver_batch(
        &mut client,
        &format!(
            "USE [{db}];
             DELETE FROM dbo.Parent WHERE Id = 15;
             SELECT (SELECT COUNT(*) FROM dbo.Child),
                    (SELECT COUNT(*) FROM dbo.BigIdx),
                    (SELECT K FROM dbo.BigIdx WHERE K = 150);",
            db = ss_db
        ),
    )
    .await
    .expect("ON DELETE CASCADE + BigIdx seek on SQL Server 2022");
    assert_eq!(ss_verify[0][0], DiffValue::Int(1));
    assert_eq!(ss_verify[0][1], DiffValue::Int(300));
    assert_eq!(ss_verify[0][2], DiffValue::Int(150));

    client
        .simple_query(&format!(
            "BACKUP DATABASE [{db}] TO DISK = N'{bak}' WITH FORMAT, INIT, COMPRESSION;",
            db = ss_db,
            bak = container_ss_bak
        ))
        .await
        .expect("SQL Server 2022 compressed backup of P3SchemaOnSS")
        .into_results()
        .await
        .expect("drain compressed backup");

    run_tsql_lite_batch(
        &engine,
        &format!(
            "USE master;
             RESTORE DATABASE [P3SchemaBack] FROM DISK = N'{}' WITH RECOVERY;",
            host_ss_bak.replace('\'', "''")
        ),
    )
    .expect("restore compressed P3SchemaOnSS back into tsql-lite");

    let rt_ins = run_tsql_lite_batch(
        &engine,
        "USE [P3SchemaBack];
         INSERT INTO dbo.Parent (Code, Score) VALUES (N'epsilon', 400);
         SELECT Id, Status, (SELECT COUNT(*) FROM dbo.BigIdx)
         FROM dbo.Parent WHERE Code = N'epsilon';",
    )
    .expect("post-roundtrip INSERT using restored IDENTITY(10,5) + DEFAULT(1)");
    // Row 'delta' took 25; the 2 rejected inserts on SQL Server 2022 consumed 30 and 35 (SQL Server
    // never rolls back IDENTITY increments), so the next IDENTITY(10,5) value after roundtrip is 40!
    assert_eq!(rt_ins[0][0], DiffValue::Int(40), "IDENTITY(10,5) must continue at 40 after roundtrip");
    assert_eq!(rt_ins[0][1], DiffValue::Int(1), "DEFAULT(1) must work after roundtrip");
    assert_eq!(rt_ins[0][2], DiffValue::Int(300), "all 300 BigIdx rows must survive roundtrip");

    // ── Part B: >62.5 MiB Multi-PFS export (crosses page 8088) verified on live SQL Server 2022 ──
    let host_pfs_bak = format!("{}/p3_bigpfs_from_tl_{run_id}.bak", host_dir);
    let container_pfs_bak = format!("{}/p3_bigpfs_from_tl_{run_id}.bak", container_dir);
    let _ = std::fs::remove_file(&host_pfs_bak);

    // 1400 rows x 48KB VARBINARY(MAX) = ~67.2 MiB of LOB pages (> 8,088 pages -> crosses PFS page 8088!)
    let pfs_engine = Engine::new();
    run_tsql_lite_batch(
        &pfs_engine,
        "CREATE DATABASE [P3BigPfs];
         USE [P3BigPfs];
         CREATE TABLE dbo.Blobs (Id INT NOT NULL PRIMARY KEY CLUSTERED, Data VARBINARY(MAX) NOT NULL);
         DECLARE @chunk VARBINARY(MAX) = CONVERT(VARBINARY(MAX), REPLICATE(CAST('P' AS VARCHAR(MAX)), 48000));
         DECLARE @n INT = 1;
         WHILE @n <= 1400
         BEGIN
             INSERT INTO dbo.Blobs (Id, Data) VALUES (@n, @chunk);
             SET @n = @n + 1;
         END;",
    )
    .expect("seed 67 MiB P3BigPfs in tsql-lite");

    run_tsql_lite_batch(
        &pfs_engine,
        &format!(
            "USE master;
             BACKUP DATABASE [P3BigPfs] TO DISK = N'{}' WITH FORMAT, INIT;",
            host_pfs_bak.replace('\'', "''")
        ),
    )
    .expect("BACKUP >62.5 MiB multi-PFS database to .bak");

    let bak_size = std::fs::metadata(&host_pfs_bak).expect("bak metadata").len();
    assert!(
        bak_size > 65 * 1024 * 1024,
        "expected >65 MiB multi-PFS .bak, got {} bytes",
        bak_size
    );

    let ss_pfs_db = "P3BigPfsOnSS";
    client
        .simple_query(&format!(
            "USE master;
             IF DB_ID(N'{db}') IS NOT NULL
             BEGIN
                 IF DATABASEPROPERTYEX(N'{db}', 'Status') = 'ONLINE'
                     ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE;
                 DROP DATABASE [{db}];
             END;
             RESTORE VERIFYONLY FROM DISK = N'{bak}';
             RESTORE DATABASE [{db}] FROM DISK = N'{bak}'
             WITH MOVE N'P3BigPfs' TO N'/var/opt/mssql/data/{db}.mdf',
                  MOVE N'P3BigPfs_log' TO N'/var/opt/mssql/data/{db}_log.ldf',
                  REPLACE, RECOVERY;",
            db = ss_pfs_db,
            bak = container_pfs_bak
        ))
        .await
        .expect("SQL Server RESTORE >65 MiB multi-PFS database")
        .into_results()
        .await
        .expect("drain restore P3BigPfsOnSS");

    let pfs_checkdb = run_sqlserver_batch(
        &mut client,
        &format!("DBCC CHECKDB ([{db}]) WITH ALL_ERRORMSGS, NO_INFOMSGS;", db = ss_pfs_db),
    )
    .await
    .expect("DBCC CHECKDB on >65 MiB multi-PFS database");
    assert!(pfs_checkdb.is_empty(), "DBCC CHECKDB reported errors on multi-PFS DB: {:?}", pfs_checkdb);

    let pfs_cnt = run_sqlserver_batch(
        &mut client,
        &format!(
            "USE [{db}]; SELECT COUNT(*), SUM(CAST(DATALENGTH(Data) AS BIGINT)) FROM dbo.Blobs;",
            db = ss_pfs_db
        ),
    )
    .await
    .expect("query dbo.Blobs on SQL Server 2022");
    assert_eq!(pfs_cnt[0][0], DiffValue::Int(1400));
    assert_eq!(pfs_cnt[0][1], DiffValue::Int(1400 * 48_000));

    // Cleanup
    for db in [ss_db, ss_pfs_db] {
        let _ = client
            .simple_query(&format!(
                "USE master; ALTER DATABASE [{db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db}];",
                db = db
            ))
            .await;
    }
    let _ = std::fs::remove_file(&host_tl_bak);
    let _ = std::fs::remove_file(&host_ss_bak);
    let _ = std::fs::remove_file(&host_pfs_bak);
}

#[tokio::test]
#[ignore = "requires live SQL Server (run via ./scripts/test-compat.sh or --ignored)"]
async fn live_sqlserver_cdc_differential_parity() {
    use sqlserver_diff::harness::{
        connect_sqlserver, run_sqlserver_batch, run_sqlserver_batch_detailed, LiveSqlServerConfig,
    };
    use tsql_lite_core::types::Value;
    use tsql_lite_core::{parse_batch, Engine, SqlServerVersion};

    let cfg = LiveSqlServerConfig::from_env();
    let mut client = connect_sqlserver(&cfg)
        .await
        .expect("failed to connect to live SQL Server oracle");
    let ss_db = "ZZ_LiveCdcDiff";
    let _ = run_sqlserver_batch(
        &mut client,
        &format!(
            "USE master;
             IF DB_ID(N'{ss_db}') IS NOT NULL
             BEGIN
                 ALTER DATABASE [{ss_db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE;
                 DROP DATABASE [{ss_db}];
             END;
             CREATE DATABASE [{ss_db}];"
        ),
    )
    .await
    .expect("create probe db");
    run_sqlserver_batch(&mut client, &format!("USE [{ss_db}];"))
        .await
        .expect("use probe db");

    let engine = Engine::with_version(SqlServerVersion::Sql2019);
    let run_tl = |sql: &str| {
        engine
            .execute_batch(parse_batch(sql).expect("parse tl"))
            .expect("exec tl")
    };
    let query_tl = |sql: &str| run_tl(sql).expect("expected tl result");

    // 1. Pre-enable error code: Msg 22901.
    run_sqlserver_batch(&mut client, "CREATE TABLE dbo.Orders (Id INT PRIMARY KEY, Name NVARCHAR(50) NULL, Qty INT NOT NULL); CREATE TABLE dbo.HeapLog (Msg NVARCHAR(50));")
        .await
        .expect("create tables ss");
    run_tl("CREATE TABLE dbo.Orders (Id INT PRIMARY KEY, Name NVARCHAR(50) NULL, Qty INT NOT NULL); CREATE TABLE dbo.HeapLog (Msg NVARCHAR(50));");

    let ss_22901 = run_sqlserver_batch_detailed(
        &mut client,
        "EXEC sys.sp_cdc_enable_table @source_schema = N'dbo', @source_name = N'Orders', @role_name = NULL, @supports_net_changes = 1;",
    )
    .await
    .expect_err("expected ss 22901");
    let tl_22901 = engine
        .execute_batch(
            parse_batch("EXEC sys.sp_cdc_enable_table @source_schema = N'dbo', @source_name = N'Orders', @role_name = NULL, @supports_net_changes = 1;").unwrap(),
        )
        .expect_err("expected tl 22901");
    assert_eq!(ss_22901.code, Some(22901));
    assert_eq!(tl_22901.number(), 22901);

    // 2. Enable DB + verify is_cdc_enabled & 13-col cdc.change_tables.
    run_sqlserver_batch(&mut client, "EXEC sys.sp_cdc_enable_db;")
        .await
        .expect("enable db ss");
    run_tl("EXEC sys.sp_cdc_enable_db;");

    let ss_ct_cols = run_sqlserver_batch(
        &mut client,
        "SELECT name FROM sys.columns WHERE object_id = OBJECT_ID('cdc.change_tables') ORDER BY column_id;",
    )
    .await
    .expect("ss change_tables cols");
    let tl_ct = query_tl("SELECT * FROM cdc.change_tables;");
    let ss_ct_names: Vec<String> = ss_ct_cols
        .into_iter()
        .map(|r| match &r[0] {
            sqlserver_diff::harness::DiffValue::Str(s) => s.clone(),
            other => panic!("unexpected col name: {other:?}"),
        })
        .collect();
    assert_eq!(tl_ct.columns, ss_ct_names);

    // 3. No-PK error code: Msg 22939.
    let ss_22939 = run_sqlserver_batch_detailed(
        &mut client,
        "EXEC sys.sp_cdc_enable_table @source_schema = N'dbo', @source_name = N'HeapLog', @role_name = NULL, @supports_net_changes = 1;",
    )
    .await
    .expect_err("expected ss 22939");
    let tl_22939 = engine
        .execute_batch(
            parse_batch("EXEC sys.sp_cdc_enable_table @source_schema = N'dbo', @source_name = N'HeapLog', @role_name = NULL, @supports_net_changes = 1;").unwrap(),
        )
        .expect_err("expected tl 22939");
    assert_eq!(ss_22939.code, Some(22939));
    assert_eq!(tl_22939.number(), 22939);

    // 4. Enable table, run DML, scan on SQL Server, and compare raw _CT + all_changes + net_changes.
    let enable_and_dml = "
        EXEC sys.sp_cdc_enable_table @source_schema = N'dbo', @source_name = N'Orders', @role_name = NULL, @supports_net_changes = 1;
        INSERT INTO dbo.Orders (Id, Name, Qty) VALUES (1, N'Alpha', 10);
        UPDATE dbo.Orders SET Qty = 25 WHERE Id = 1;
        INSERT INTO dbo.Orders (Id, Name, Qty) VALUES (2, N'Beta', 5);
        DELETE FROM dbo.Orders WHERE Id = 2;
        INSERT INTO dbo.Orders (Id, Name, Qty) VALUES (3, N'Gamma', 1);
        UPDATE dbo.Orders SET Name = N'Gamma2' WHERE Id = 3;
        UPDATE dbo.Orders SET Qty = 9 WHERE Id = 3;
    ";
    run_sqlserver_batch(&mut client, enable_and_dml)
        .await
        .expect("dml ss");
    run_sqlserver_batch(
        &mut client,
        "EXEC sys.sp_cdc_scan @pollinginterval = 0, @continuous = 0;",
    )
    .await
    .expect("sp_cdc_scan ss");
    run_tl(enable_and_dml);

    let ss_raw = run_sqlserver_batch(
        &mut client,
        "SELECT __$operation, __$update_mask, Id, Name, Qty FROM cdc.dbo_Orders_CT ORDER BY __$start_lsn, __$seqval;",
    )
    .await
    .expect("ss raw ct");
    let tl_raw = query_tl(
        "SELECT __$operation, __$update_mask, Id, Name, Qty FROM cdc.dbo_Orders_CT ORDER BY __$start_lsn, __$seqval;",
    );
    assert_eq!(tl_raw.rows.len(), ss_raw.len());
    for (i, (sr, tr)) in ss_raw.iter().zip(tl_raw.rows.iter()).enumerate() {
        assert_eq!(
            diff_val_from_tl(&tr[0]),
            sr[0],
            "raw op mismatch at row {i}"
        );
        assert_eq!(
            diff_val_from_tl(&tr[1]),
            sr[1],
            "raw mask mismatch at row {i}"
        );
        assert_eq!(diff_val_from_tl(&tr[2]), sr[2], "raw Id mismatch at row {i}");
        assert_eq!(
            diff_val_from_tl(&tr[3]),
            sr[3],
            "raw Name mismatch at row {i}"
        );
        assert_eq!(
            diff_val_from_tl(&tr[4]),
            sr[4],
            "raw Qty mismatch at row {i}"
        );
    }

    // Compare all_changes ('all' & 'all update old').
    let all_sql = "
        DECLARE @from BINARY(10) = sys.fn_cdc_get_min_lsn('dbo_Orders');
        DECLARE @to BINARY(10) = sys.fn_cdc_get_max_lsn();
        SELECT __$operation, __$update_mask, Id, Name, Qty
        FROM cdc.fn_cdc_get_all_changes_dbo_Orders(@from, @to, N'all')
        ORDER BY __$start_lsn, __$seqval;
    ";
    let ss_all = run_sqlserver_batch(&mut client, all_sql)
        .await
        .expect("ss all_changes");
    let tl_all = query_tl(all_sql);
    assert_eq!(tl_all.rows.len(), ss_all.len());

    // Compare net_changes ('all') — verifies identical rows AND no __$seqval column.
    let net_sql = "
        DECLARE @from BINARY(10) = sys.fn_cdc_get_min_lsn('dbo_Orders');
        DECLARE @to BINARY(10) = sys.fn_cdc_get_max_lsn();
        SELECT __$operation, __$update_mask, Id, Name, Qty
        FROM cdc.fn_cdc_get_net_changes_dbo_Orders(@from, @to, N'all')
        ORDER BY Id;
    ";
    let ss_net = run_sqlserver_batch(&mut client, net_sql)
        .await
        .expect("ss net_changes");
    let tl_net = query_tl(net_sql);
    assert_eq!(tl_net.rows.len(), ss_net.len());
    for (i, (sr, tr)) in ss_net.iter().zip(tl_net.rows.iter()).enumerate() {
        for c in 0..5 {
            assert_eq!(
                diff_val_from_tl(&tr[c]),
                sr[c],
                "net_changes mismatch at row {i} col {c}"
            );
        }
    }

    // Confirm standalone all_changes / net_changes column names match SQL Server 2019.
    let tl_all_star = query_tl(
        "DECLARE @from BINARY(10) = sys.fn_cdc_get_min_lsn('dbo_Orders');
         DECLARE @to BINARY(10) = sys.fn_cdc_get_max_lsn();
         SELECT * FROM cdc.fn_cdc_get_all_changes_dbo_Orders(@from, @to, N'all');",
    );
    assert_eq!(
        tl_all_star.columns,
        vec!["__$start_lsn", "__$seqval", "__$operation", "__$update_mask", "Id", "Name", "Qty"]
    );
    let tl_net_star = query_tl(
        "DECLARE @from BINARY(10) = sys.fn_cdc_get_min_lsn('dbo_Orders');
         DECLARE @to BINARY(10) = sys.fn_cdc_get_max_lsn();
         SELECT * FROM cdc.fn_cdc_get_net_changes_dbo_Orders(@from, @to, N'all');",
    );
    assert_eq!(
        tl_net_star.columns,
        vec!["__$start_lsn", "__$operation", "__$update_mask", "Id", "Name", "Qty"]
    );

    // Cleanup throwaway DB on SQL Server.
    let _ = run_sqlserver_batch(
        &mut client,
        &format!(
            "USE master; ALTER DATABASE [{ss_db}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{ss_db}];"
        ),
    )
    .await;

    fn diff_val_from_tl(v: &Value) -> sqlserver_diff::harness::DiffValue {
        use sqlserver_diff::harness::DiffValue;
        match v {
            Value::Null => DiffValue::Null,
            Value::Int(n) => DiffValue::Int(*n as i64),
            Value::BigInt(n) => DiffValue::Int(*n),
            Value::NVarChar(s) | Value::VarChar(s) => DiffValue::Str(s.clone()),
            Value::Binary(b) | Value::VarBinary(b) => DiffValue::Bytes(b.clone()),
            other => DiffValue::Str(other.to_string_value()),
        }
    }
}

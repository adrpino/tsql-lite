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

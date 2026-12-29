use tsql_lite_core::types::Value;
use tsql_lite_core::{parse_batch, Engine, QueryResult, SqlServerVersion};

fn run(engine: &Engine, sql: &str) -> Option<QueryResult> {
    let stmts = parse_batch(sql).expect("parse batch");
    engine.execute_batch(stmts).expect("exec batch")
}

fn query(engine: &Engine, sql: &str) -> QueryResult {
    run(engine, sql).expect("expected query result")
}

#[test]
fn cdc_lifecycle_capture_lsn_and_tvfs() {
    let engine = Engine::with_version(SqlServerVersion::Sql2019);

    // Initially CDC is disabled.
    let db0 = query(
        &engine,
        "SELECT is_cdc_enabled FROM sys.databases WHERE name = 'master';",
    );
    assert_eq!(db0.rows[0][0], Value::Bit(false));

    // Before enabling CDC: sp_cdc_disable_db is a non-throwing message; sp_cdc_enable_table throws 22901.
    run(&engine, "EXEC sys.sp_cdc_disable_db;");
    run(
        &engine,
        "CREATE TABLE dbo.Orders (Id INT PRIMARY KEY, Name NVARCHAR(50) NULL, Qty INT NOT NULL);",
    );
    let err_22901 = engine
        .execute_batch(
            parse_batch(
                "EXEC sys.sp_cdc_enable_table @source_schema = N'dbo', @source_name = N'Orders', @role_name = NULL, @supports_net_changes = 1;",
            )
            .unwrap(),
        )
        .unwrap_err();
    assert_eq!(err_22901.number(), 22901);

    // Enable CDC on DB (idempotent on repeat).
    run(&engine, "EXEC sys.sp_cdc_enable_db;");
    run(&engine, "EXEC sys.sp_cdc_enable_db;");
    let db1 = query(
        &engine,
        "SELECT is_cdc_enabled FROM sys.databases WHERE name = 'master';",
    );
    assert_eq!(db1.rows[0][0], Value::Bit(true));

    // Exact 13-column cdc.change_tables shape matching SQL Server 2019.
    let meta_tbl = query(&engine, "SELECT * FROM cdc.change_tables;");
    assert_eq!(
        meta_tbl.columns,
        vec![
            "object_id",
            "version",
            "source_object_id",
            "capture_instance",
            "start_lsn",
            "end_lsn",
            "supports_net_changes",
            "has_drop_pending",
            "role_name",
            "index_name",
            "filegroup_name",
            "create_date",
            "partition_switch",
        ]
    );

    let t0 = query(
        &engine,
        "SELECT is_tracked_by_cdc FROM sys.tables WHERE name = 'Orders';",
    );
    assert_eq!(t0.rows[0][0], Value::Bit(false));

    run(
        &engine,
        "EXEC sys.sp_cdc_enable_table @source_schema = N'dbo', @source_name = N'Orders', @role_name = NULL, @supports_net_changes = 1;",
    );
    let t1 = query(
        &engine,
        "SELECT is_tracked_by_cdc FROM sys.tables WHERE name = 'Orders';",
    );
    assert_eq!(t1.rows[0][0], Value::Bit(true));

    // Before any DML, max_lsn is NULL and missing min_lsn is 10 zero bytes.
    let lsn0 = query(
        &engine,
        "SELECT sys.fn_cdc_get_max_lsn(), sys.fn_cdc_get_min_lsn('no_such_instance'), sys.fn_cdc_increment_lsn(0x00000000000000000001), sys.fn_cdc_decrement_lsn(0x00000000000000000005);",
    );
    assert_eq!(lsn0.rows[0][0], Value::Null);
    assert_eq!(lsn0.rows[0][1], Value::Binary(vec![0u8; 10]));
    assert_eq!(
        lsn0.rows[0][2],
        Value::Binary(vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 2])
    );
    assert_eq!(
        lsn0.rows[0][3],
        Value::Binary(vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 4])
    );

    // sp_cdc_help_change_data_capture returns 15 columns.
    let help = query(&engine, "EXEC sys.sp_cdc_help_change_data_capture;");
    assert_eq!(help.columns.len(), 15);
    assert_eq!(help.rows.len(), 1);
    assert_eq!(help.rows[0][2], Value::NVarChar("dbo_Orders".into()));

    // Perform INSERT, UPDATE (only Qty changed), DELETE.
    run(
        &engine,
        "INSERT INTO dbo.Orders (Id, Name, Qty) VALUES (1, N'Alpha', 10);",
    );
    run(&engine, "UPDATE dbo.Orders SET Qty = 25 WHERE Id = 1;");
    run(
        &engine,
        "INSERT INTO dbo.Orders (Id, Name, Qty) VALUES (2, N'Beta', 5);",
    );
    run(&engine, "DELETE FROM dbo.Orders WHERE Id = 2;");
    run(
        &engine,
        "INSERT INTO dbo.Orders (Id, Name, Qty) VALUES (3, N'Gamma', 1);",
    );
    run(&engine, "UPDATE dbo.Orders SET Name = N'Gamma2' WHERE Id = 3;");
    run(&engine, "UPDATE dbo.Orders SET Qty = 9 WHERE Id = 3;");

    // Direct query against cdc.dbo_Orders_CT sees op 2, 3, 4, 2, 1, 2, 3, 4, 3, 4 = 10 rows.
    let ct = query(
        &engine,
        "SELECT __$operation, Id, Name, Qty, __$update_mask, __$start_lsn, __$seqval FROM cdc.dbo_Orders_CT ORDER BY __$start_lsn, __$seqval;",
    );
    assert_eq!(ct.rows.len(), 10);
    // INSERT (op=2) and DELETE (op=1) carry all-ones update mask (0x07 for 3 cols), and seqval > start_lsn.
    assert_eq!(ct.rows[0][0], Value::Int(2));
    assert_eq!(ct.rows[0][4], Value::VarBinary(vec![0x07]));
    assert_ne!(ct.rows[0][5], ct.rows[0][6]);
    // Update on Id=1 only changed Qty (3rd captured col -> bit 2 = 0x04).
    assert_eq!(ct.rows[1][0], Value::Int(3));
    assert_eq!(ct.rows[1][3], Value::Int(10));
    assert_eq!(ct.rows[2][0], Value::Int(4));
    assert_eq!(ct.rows[2][3], Value::Int(25));
    assert_eq!(ct.rows[2][4], Value::VarBinary(vec![0x04]));
    assert_eq!(ct.rows[4][0], Value::Int(1));
    assert_eq!(ct.rows[4][4], Value::VarBinary(vec![0x07]));

    // fn_cdc_get_all_changes with 'all' excludes op=3 (update before-image): 7 rows.
    let all_no_old = query(
        &engine,
        "DECLARE @from BINARY(10) = sys.fn_cdc_get_min_lsn('dbo_Orders');
         DECLARE @to BINARY(10) = sys.fn_cdc_get_max_lsn();
         SELECT __$operation, Id, Qty FROM cdc.fn_cdc_get_all_changes_dbo_Orders(@from, @to, N'all');",
    );
    assert_eq!(all_no_old.rows.len(), 7);
    assert!(all_no_old.rows.iter().all(|r| r[0] != Value::Int(3)));

    // fn_cdc_get_all_changes with 'all update old' includes op=3: 10 rows.
    let all_with_old = query(
        &engine,
        "DECLARE @from BINARY(10) = sys.fn_cdc_get_min_lsn('dbo_Orders');
         DECLARE @to BINARY(10) = sys.fn_cdc_get_max_lsn();
         SELECT __$operation FROM cdc.fn_cdc_get_all_changes_dbo_Orders(@from, @to, N'all update old');",
    );
    assert_eq!(all_with_old.rows.len(), 10);

    // fn_cdc_get_net_changes column shape matches SQL Server 2019 (NO __$seqval column!).
    let net = query(
        &engine,
        "DECLARE @from BINARY(10) = sys.fn_cdc_get_min_lsn('dbo_Orders');
         DECLARE @to BINARY(10) = sys.fn_cdc_get_max_lsn();
         SELECT * FROM cdc.fn_cdc_get_net_changes_dbo_Orders(@from, @to, N'all') ORDER BY Id;",
    );
    assert_eq!(
        net.columns,
        vec!["__$start_lsn", "__$operation", "__$update_mask", "Id", "Name", "Qty"]
    );
    //   Id=1: I(10) + U(25) => I(25), mask=NULL on 'all'
    //   Id=2: I(5) + D => omitted!
    //   Id=3: I(Gamma,1) + U(Gamma2,1) + U(Gamma2,9) => I(Gamma2,9), mask=NULL on 'all'
    assert_eq!(net.rows.len(), 2);
    assert_eq!(net.rows[0][1], Value::Int(2));
    assert_eq!(net.rows[0][2], Value::Null);
    assert_eq!(net.rows[0][3], Value::Int(1));
    assert_eq!(net.rows[0][5], Value::Int(25));
    assert_eq!(net.rows[1][1], Value::Int(2));
    assert_eq!(net.rows[1][2], Value::Null);
    assert_eq!(net.rows[1][3], Value::Int(3));
    assert_eq!(net.rows[1][4], Value::NVarChar("Gamma2".into()));
    assert_eq!(net.rows[1][5], Value::Int(9));

    // Verify 'all', 'all with mask', and 'all with merge' on a standalone update.
    let pre_upd = query(&engine, "SELECT sys.fn_cdc_increment_lsn(sys.fn_cdc_get_max_lsn());");
    let Value::Binary(mid_bytes) = &pre_upd.rows[0][0] else {
        panic!("expected binary LSN");
    };
    let mid_hex = format!(
        "0x{}",
        mid_bytes.iter().map(|b| format!("{b:02X}")).collect::<String>()
    );
    run(&engine, "UPDATE dbo.Orders SET Qty = 50 WHERE Id = 1;");
    let nm = query(
        &engine,
        &format!(
            "DECLARE @mid BINARY(10) = {mid_hex};
             DECLARE @to BINARY(10) = sys.fn_cdc_get_max_lsn();
             SELECT __$operation, __$update_mask, Id, Qty FROM cdc.fn_cdc_get_net_changes_dbo_Orders(@mid, @to, N'all with mask');"
        ),
    );
    assert_eq!(nm.rows[0][0], Value::Int(4));
    assert_eq!(nm.rows[0][1], Value::VarBinary(vec![0x04]));

    let nmg = query(
        &engine,
        &format!(
            "DECLARE @mid BINARY(10) = {mid_hex};
             DECLARE @to BINARY(10) = sys.fn_cdc_get_max_lsn();
             SELECT __$operation, __$update_mask, Id, Qty FROM cdc.fn_cdc_get_net_changes_dbo_Orders(@mid, @to, N'all with merge');"
        ),
    );
    assert_eq!(nmg.rows[0][0], Value::Int(5));
    assert_eq!(nmg.rows[0][1], Value::Null);

    // Rollback must not leave phantom CDC rows.
    run(
        &engine,
        "BEGIN TRANSACTION;
         INSERT INTO dbo.Orders (Id, Name, Qty) VALUES (99, N'RolledBack', 77);
         ROLLBACK TRANSACTION;",
    );
    let after_rb = query(
        &engine,
        "SELECT COUNT(*) FROM cdc.dbo_Orders_CT WHERE Id = 99;",
    );
    assert_eq!(after_rb.rows[0][0], Value::BigInt(0));

    // Disable table & DB cleans up metadata and tables.
    run(
        &engine,
        "EXEC sys.sp_cdc_disable_table @source_schema = N'dbo', @source_name = N'Orders', @capture_instance = N'dbo_Orders';",
    );
    let t2 = query(
        &engine,
        "SELECT is_tracked_by_cdc FROM sys.tables WHERE name = 'Orders';",
    );
    assert_eq!(t2.rows[0][0], Value::Bit(false));

    run(&engine, "EXEC sys.sp_cdc_disable_db;");
    let db2 = query(
        &engine,
        "SELECT is_cdc_enabled FROM sys.databases WHERE name = 'master';",
    );
    assert_eq!(db2.rows[0][0], Value::Bit(false));
}

#[test]
fn cdc_net_changes_rejects_table_without_pk() {
    let engine = Engine::new();
    run(&engine, "EXEC sys.sp_cdc_enable_db;");
    run(&engine, "CREATE TABLE dbo.HeapLog (Msg NVARCHAR(50));");
    let err = engine
        .execute_batch(
            parse_batch(
                "EXEC sys.sp_cdc_enable_table @source_schema = N'dbo', @source_name = N'HeapLog', @role_name = NULL, @supports_net_changes = 1;",
            )
            .unwrap(),
        )
        .unwrap_err();
    assert_eq!(err.number(), 22939);
}

use tsql_lite_core::{parse_batch, types::Value, Engine};

fn exec_batch(engine: &mut Engine, sql: &str) {
    let stmts = parse_batch(sql).expect("parse batch failed");
    engine.execute_batch(stmts).expect("execute batch failed");
}

fn query_batch(engine: &mut Engine, sql: &str) -> tsql_lite_core::QueryResult {
    let stmts = parse_batch(sql).expect("parse batch failed");
    let mut result = None;
    for stmt in stmts {
        result = engine.execute(stmt).expect("execute failed");
    }
    result.expect("expected result")
}

fn assert_side_effect_rejected(sql: &str) {
    let engine = Engine::new();
    let stmts = parse_batch(sql).expect("parse batch failed");
    let err = engine
        .execute_batch(stmts)
        .expect_err("expected SQL Server Msg 443 rejection for side-effecting UDF");
    assert_eq!(err.number(), 443, "expected Msg 443, got: {err}");
}

fn int_val(v: i64) -> Value {
    if v >= i32::MIN as i64 && v <= i32::MAX as i64 {
        Value::Int(v as i32)
    } else {
        Value::BigInt(v)
    }
}

fn count_val(v: i64) -> Value {
    Value::BigInt(v)
}

#[test]
fn test_read_only_udf_select_returns_correct_result() {
    let mut e = Engine::new();
    exec_batch(
        &mut e,
        "
        CREATE FUNCTION dbo.read_only_fn() RETURNS INT AS
        BEGIN
            DECLARE @x INT = 42;
            RETURN @x;
        END
    ",
    );
    let r = query_batch(&mut e, "SELECT dbo.read_only_fn() AS val");
    assert_eq!(r.rows[0][0], int_val(42));
}

#[test]
fn test_udf_with_if_containing_select_is_read_only() {
    let mut e = Engine::new();
    exec_batch(
        &mut e,
        "
        CREATE FUNCTION dbo.if_select_fn(@flag INT) RETURNS INT AS
        BEGIN
            DECLARE @r INT = 200;
            IF @flag = 1
                SET @r = 100;
            RETURN @r;
        END
    ",
    );
    let r = query_batch(&mut e, "SELECT dbo.if_select_fn(1) AS val");
    assert_eq!(r.rows[0][0], int_val(100));
    let r = query_batch(&mut e, "SELECT dbo.if_select_fn(0) AS val");
    assert_eq!(r.rows[0][0], int_val(200));
}

#[test]
fn test_udf_with_while_containing_select_is_read_only() {
    let mut e = Engine::new();
    exec_batch(
        &mut e,
        "
        CREATE FUNCTION dbo.while_loop_fn(@n INT) RETURNS INT AS
        BEGIN
            DECLARE @sum INT = 0;
            DECLARE @i INT = 1;
            WHILE @i <= @n
            BEGIN
                SET @sum = @sum + @i;
                SET @i = @i + 1;
            END
            RETURN @sum;
        END
    ",
    );
    let r = query_batch(&mut e, "SELECT dbo.while_loop_fn(5) AS val");
    assert_eq!(r.rows[0][0], int_val(15));
}

#[test]
fn test_udf_with_try_catch_rejected_msg_443() {
    assert_side_effect_rejected(
        "
        CREATE FUNCTION dbo.try_catch_fn() RETURNS INT AS
        BEGIN
            DECLARE @r INT = 99;
            BEGIN TRY
                SET @r = 42;
            END TRY
            BEGIN CATCH
                SET @r = -1;
            END CATCH
            RETURN @r;
        END
    ",
    );
}

#[test]
fn test_udf_with_permanent_table_dml_rejected_msg_443() {
    assert_side_effect_rejected(
        "
        CREATE TABLE dbo.data_table (id INT, val INT);
        CREATE FUNCTION dbo.write_udf() RETURNS INT AS
        BEGIN
            INSERT INTO dbo.data_table VALUES (99, 999);
            RETURN 1;
        END
    ",
    );
    assert_side_effect_rejected(
        "
        CREATE TABLE dbo.counter (id INT, val INT);
        CREATE FUNCTION dbo.update_udf() RETURNS INT AS
        BEGIN
            UPDATE dbo.counter SET val = 999 WHERE id = 1;
            RETURN 1;
        END
    ",
    );
    assert_side_effect_rejected(
        "
        CREATE TABLE dbo.items (id INT);
        CREATE FUNCTION dbo.delete_udf() RETURNS INT AS
        BEGIN
            DELETE FROM dbo.items WHERE id = 2;
            RETURN 1;
        END
    ",
    );
    assert_side_effect_rejected(
        "
        CREATE TABLE dbo.log_table (msg VARCHAR(100));
        CREATE FUNCTION dbo.if_write_udf(@flag INT) RETURNS INT AS
        BEGIN
            IF @flag = 1
                INSERT INTO dbo.log_table VALUES ('written');
            RETURN @flag;
        END
    ",
    );
    assert_side_effect_rejected(
        "
        CREATE TABLE dbo.while_log (msg VARCHAR(100));
        CREATE FUNCTION dbo.while_write_udf() RETURNS INT AS
        BEGIN
            DECLARE @i INT = 0;
            WHILE @i < 3
            BEGIN
                INSERT INTO dbo.while_log VALUES ('loop');
                SET @i = @i + 1;
            END
            RETURN @i;
        END
    ",
    );
    assert_side_effect_rejected(
        "
        CREATE TABLE dbo.begin_log (msg VARCHAR(100));
        CREATE FUNCTION dbo.begin_write_udf() RETURNS INT AS
        BEGIN
            BEGIN
                INSERT INTO dbo.begin_log VALUES ('begin written');
            END
            RETURN 1;
        END
    ",
    );
}

#[test]
fn test_udf_with_declare_table_var_clones_catalog() {
    let mut e = Engine::new();
    exec_batch(
        &mut e,
        "
        CREATE FUNCTION dbo.table_var_udf() RETURNS INT AS
        BEGIN
            DECLARE @tv TABLE (x INT);
            INSERT INTO @tv VALUES (1);
            UPDATE @tv SET x = 2 WHERE x = 1;
            DELETE FROM @tv WHERE x = 999;
            RETURN (SELECT COUNT(*) FROM @tv);
        END
    ",
    );
    let r = query_batch(&mut e, "SELECT dbo.table_var_udf() AS val");
    assert_eq!(r.rows[0][0], count_val(1));

    let r = query_batch(
        &mut e,
        "SELECT COUNT(*) AS cnt FROM sys.tables WHERE name LIKE '__tablevar_%'",
    );
    assert_eq!(r.rows[0][0], count_val(0));
}

#[test]
fn test_udf_with_nested_control_flow_table_var_clones_catalog() {
    let mut e = Engine::new();
    exec_batch(
        &mut e,
        "
        CREATE FUNCTION dbo.nested_tv_udf() RETURNS INT AS
        BEGIN
            DECLARE @tv TABLE (x INT);
            DECLARE @i INT = 0;
            WHILE @i < 3
            BEGIN
                IF @i > 0
                    INSERT INTO @tv VALUES (@i);
                SET @i = @i + 1;
            END
            RETURN (SELECT COUNT(*) FROM @tv);
        END
    ",
    );
    let r = query_batch(&mut e, "SELECT dbo.nested_tv_udf() AS val");
    assert_eq!(r.rows[0][0], count_val(2));

    let r = query_batch(
        &mut e,
        "SELECT COUNT(*) AS cnt FROM sys.tables WHERE name LIKE '__tablevar_%'",
    );
    assert_eq!(r.rows[0][0], count_val(0));
}

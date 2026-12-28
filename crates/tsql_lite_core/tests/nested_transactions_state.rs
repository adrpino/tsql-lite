use tsql_lite_core::{types::Value, Engine};

#[test]
fn test_state_restoration_on_savepoint_rollback() {
    let engine = Engine::new();

    // 1. Setup: Table with identity
    engine
        .exec("CREATE TABLE t (id INT IDENTITY(1,1) PRIMARY KEY, val INT)")
        .unwrap();
    engine.exec("DECLARE @x INT = 10").unwrap();

    // 2. Begin transaction
    engine.exec("BEGIN TRANSACTION").unwrap();

    // 3. Modify state
    engine.exec("SET @x = 20").unwrap();
    engine.exec("INSERT INTO t (val) VALUES (100)").unwrap();

    let r = engine.query("SELECT @x, SCOPE_IDENTITY()").unwrap();
    assert_eq!(r.rows[0][0], Value::Int(20));
    assert_eq!(r.rows[0][1], Value::Decimal(1, 0));

    // 4. Save transaction
    engine.exec("SAVE TRANSACTION sp1").unwrap();

    // 5. Modify state again
    engine.exec("SET @x = 30").unwrap();
    engine.exec("INSERT INTO t (val) VALUES (200)").unwrap();

    let r = engine.query("SELECT @x, SCOPE_IDENTITY()").unwrap();
    assert_eq!(r.rows[0][0], Value::Int(30));
    assert_eq!(r.rows[0][1], Value::Decimal(2, 0));

    // 6. Rollback to savepoint
    engine.exec("ROLLBACK TRANSACTION sp1").unwrap();

    // 7. Verify table/identity restored to step 4 while local scalar @x is not rolled back (SQL Server)
    let r = engine.query("SELECT @x, SCOPE_IDENTITY()").unwrap();
    assert_eq!(r.rows[0][0], Value::Int(30));
    assert_eq!(r.rows[0][1], Value::Decimal(1, 0));

    // 8. Verify table content
    let r = engine.query("SELECT val FROM t ORDER BY val").unwrap();
    assert_eq!(r.rows, vec![vec![Value::Int(100)]]);

    engine.exec("COMMIT").unwrap();
}

#[test]
fn test_state_restoration_on_full_rollback() {
    let engine = Engine::new();

    engine.exec("DECLARE @x INT = 10").unwrap();

    engine.exec("BEGIN TRANSACTION").unwrap();
    engine.exec("SET @x = 20").unwrap();
    engine.exec("ROLLBACK TRANSACTION").unwrap();

    // In SQL Server, local scalar @variables are not rolled back by ROLLBACK.
    let r = engine.query("SELECT @x").unwrap();
    assert_eq!(r.rows[0][0], Value::Int(20));
}

#[test]
fn test_table_var_restoration_on_savepoint_rollback() {
    let engine = Engine::new();

    engine.exec("BEGIN TRANSACTION").unwrap();
    engine.exec("DECLARE @tv TABLE (id INT)").unwrap();
    engine.exec("INSERT INTO @tv VALUES (1)").unwrap();

    engine.exec("SAVE TRANSACTION sp1").unwrap();

    // In SQL Server, table variables (@tv) are immune to transaction and savepoint rollbacks.
    engine.exec("INSERT INTO @tv VALUES (2)").unwrap();
    let r = engine.query("SELECT COUNT(*) FROM @tv").unwrap();
    assert_eq!(r.rows[0][0], Value::BigInt(2));

    engine.exec("ROLLBACK TRANSACTION sp1").unwrap();

    let r = engine.query("SELECT COUNT(*) FROM @tv").unwrap();
    assert_eq!(r.rows[0][0], Value::BigInt(2));

    engine.exec("COMMIT").unwrap();
}

#[test]
fn test_nested_begin_transaction_state_restoration() {
    let engine = Engine::new();

    engine.exec("DECLARE @x INT = 10").unwrap();

    engine.exec("BEGIN TRANSACTION").unwrap(); // depth 1
    engine.exec("SET @x = 20").unwrap();

    engine.exec("BEGIN TRANSACTION").unwrap(); // depth 2
    engine.exec("SET @x = 30").unwrap();

    // In SQL Server, ROLLBACK always rolls back to depth 0.
    engine.exec("ROLLBACK TRANSACTION").unwrap();

    assert_eq!(
        engine.query("SELECT @@TRANCOUNT").unwrap().rows[0][0],
        Value::Int(0)
    );
    // In SQL Server, local scalar @variables are not rolled back by ROLLBACK.
    assert_eq!(
        engine.query("SELECT @x").unwrap().rows[0][0],
        Value::Int(30)
    );
}

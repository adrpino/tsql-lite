use tsql_lite_core::types::Value;
use tsql_lite_core::{parse_sql, Engine};







fn engine_exec(engine: &mut Engine, sql: &str) -> Option<tsql_lite_core::QueryResult> {
    let stmt = parse_sql(sql).unwrap_or_else(|_| panic!("Parser falhou: {}", sql));
    engine.execute(stmt).unwrap_or_else(|_| panic!("Engine falhou: {}", sql))
}

// ─── COUNT(*) ───────────────────────────────────────────────────────────

#[test]
fn test_count_star_compare() {
    let mut engine = Engine::new();

    engine_exec(&mut engine, "CREATE TABLE t_agg (id INT, val INT)");

    engine_exec(&mut engine, "INSERT INTO t_agg VALUES (1, 10), (2, 20), (3, 30)");

    let sql = "SELECT COUNT(*) FROM t_agg";
    let _engine_result = engine_exec(&mut engine, sql).unwrap();
}

// ─── SUM ────────────────────────────────────────────────────────────────

#[test]
fn test_sum_aggregate_compare() {
    let mut engine = Engine::new();

    engine_exec(&mut engine, "CREATE TABLE t_sum (val INT)");

    engine_exec(&mut engine, "INSERT INTO t_sum VALUES (100), (200), (300)");

    let sql = "SELECT SUM(val) FROM t_sum";
    let _engine_result = engine_exec(&mut engine, sql).unwrap();
}

// ─── AVG ────────────────────────────────────────────────────────────────

#[test]
fn test_avg_aggregate_compare() {
    let mut engine = Engine::new();

    engine_exec(&mut engine, "CREATE TABLE t_avg (val INT)");

    engine_exec(&mut engine, "INSERT INTO t_avg VALUES (10), (20), (30)");

    let sql = "SELECT AVG(val) FROM t_avg";
    let _engine_result = engine_exec(&mut engine, sql).unwrap();
}

// ─── MIN/MAX ────────────────────────────────────────────────────────────

#[test]
fn test_min_max_aggregate_compare() {
    let mut engine = Engine::new();

    engine_exec(&mut engine, "CREATE TABLE t_minmax (val INT)");

    engine_exec(&mut engine, "INSERT INTO t_minmax VALUES (5), (15), (25)");

    let sql = "SELECT MIN(val), MAX(val) FROM t_minmax";
    let _engine_result = engine_exec(&mut engine, sql).unwrap();
    assert!(!_engine_result.rows.is_empty());

}

#[test]
fn test_having_case_null_and_wrapped_aggregates() {
    let db = tsql_lite_core::Database::new();
    let sid = db.create_session();
    db.execute_session_batch_sql(
        sid,
        "CREATE TABLE h_t (g INT, x INT NULL);
         INSERT INTO h_t VALUES (1, 10), (1, 20), (2, NULL), (3, 3);",
    )
    .unwrap();

    // Simple CASE NULL WHEN NULL must NOT match under ANSI_NULLS ON
    let r_case_on = db
        .execute_session_batch_sql(
            sid,
            "SELECT g FROM h_t GROUP BY g HAVING CASE NULL WHEN NULL THEN 1 ELSE 0 END = 1;",
        )
        .unwrap()
        .unwrap();
    assert!(r_case_on.rows.is_empty());

    // Simple CASE MAX(x) WHEN NULL must NOT match group 2 under ANSI_NULLS ON
    let r_case_agg_null = db
        .execute_session_batch_sql(
            sid,
            "SELECT g FROM h_t GROUP BY g HAVING CASE MAX(x) WHEN NULL THEN 1 ELSE 0 END = 1;",
        )
        .unwrap()
        .unwrap();
    assert!(r_case_agg_null.rows.is_empty());

    // Wrapped aggregates in HAVING
    let r_coalesce = db
        .execute_session_batch_sql(
            sid,
            "SELECT g FROM h_t GROUP BY g HAVING COALESCE(SUM(x), 0) > 5 ORDER BY g;",
        )
        .unwrap()
        .unwrap();
    assert_eq!(r_coalesce.rows, vec![vec![Value::Int(1)]]);

    let r_isnull = db
        .execute_session_batch_sql(
            sid,
            "SELECT g FROM h_t GROUP BY g HAVING ISNULL(SUM(x), 0) = 0 ORDER BY g;",
        )
        .unwrap()
        .unwrap();
    assert_eq!(r_isnull.rows, vec![vec![Value::Int(2)]]);

    let r_abs = db
        .execute_session_batch_sql(
            sid,
            "SELECT g FROM h_t GROUP BY g HAVING ABS(SUM(x) - 30) = 0 ORDER BY g;",
        )
        .unwrap()
        .unwrap();
    assert_eq!(r_abs.rows, vec![vec![Value::Int(1)]]);

    let r_cast = db
        .execute_session_batch_sql(
            sid,
            "SELECT g FROM h_t GROUP BY g HAVING CAST(SUM(x) AS VARCHAR(20)) = '30' ORDER BY g;",
        )
        .unwrap()
        .unwrap();
    assert_eq!(r_cast.rows, vec![vec![Value::Int(1)]]);

    let r_in = db
        .execute_session_batch_sql(
            sid,
            "SELECT g FROM h_t GROUP BY g HAVING SUM(x) IN (3, 30) ORDER BY g;",
        )
        .unwrap()
        .unwrap();
    assert_eq!(r_in.rows, vec![vec![Value::Int(1)], vec![Value::Int(3)]]);

    let r_is_null = db
        .execute_session_batch_sql(
            sid,
            "SELECT g FROM h_t GROUP BY g HAVING SUM(x) IS NULL ORDER BY g;",
        )
        .unwrap()
        .unwrap();
    assert_eq!(r_is_null.rows, vec![vec![Value::Int(2)]]);

    // ANSI_NULLS OFF must match NULL WHEN NULL
    let r_case_off = db
        .execute_session_batch_sql(
            sid,
            "SET ANSI_NULLS OFF;
             SELECT g FROM h_t GROUP BY g HAVING CASE NULL WHEN NULL THEN 1 ELSE 0 END = 1 ORDER BY g;",
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        r_case_off.rows,
        vec![vec![Value::Int(1)], vec![Value::Int(2)], vec![Value::Int(3)]]
    );
}



use tsql_lite_core::types::Value;
use tsql_lite_core::{parse_sql, Engine};







fn engine_exec(engine: &mut Engine, sql: &str) -> Option<tsql_lite_core::QueryResult> {
    let stmt = parse_sql(sql).unwrap_or_else(|_| panic!("Parser falhou: {}", sql));
    engine.execute(stmt).unwrap_or_else(|_| panic!("Engine falhou: {}", sql))
}

// ─── LEFT OUTER JOIN ─────────────────────────────────────────────────────

#[test]
fn test_left_outer_join_compare() {
    let mut engine = Engine::new();
    engine_exec(&mut engine, "CREATE TABLE t_customers (id INT PRIMARY KEY, name VARCHAR(50))");
    engine_exec(&mut engine, "CREATE TABLE t_orders (id INT PRIMARY KEY, customer_id INT, amount INT)");

    engine_exec(&mut engine, "INSERT INTO t_customers VALUES (1, 'Alice'), (2, 'Bob')");
    engine_exec(&mut engine, "INSERT INTO t_orders VALUES (100, 1, 500)");

    let join_sql = "SELECT c.name, o.amount FROM t_customers c LEFT JOIN t_orders o ON c.id = o.customer_id ORDER BY c.id";
    let _engine_result = engine_exec(&mut engine, join_sql).unwrap();
    assert!(!_engine_result.rows.is_empty());

}

#[test]
fn test_hash_join_int_equals_string_split_value() {
    let mut engine = Engine::new();
    engine_exec(&mut engine, "CREATE TABLE t_items (id INT, label VARCHAR(20))");
    engine_exec(&mut engine, "INSERT INTO t_items VALUES (10, 'Alpha'), (20, 'Beta'), (30, 'Gamma')");

    let res = engine_exec(
        &mut engine,
        "SELECT i.id, i.label FROM t_items i JOIN STRING_SPLIT('10,30', ',') s ON i.id = s.value ORDER BY i.id",
    )
    .unwrap();
    assert_eq!(res.rows.len(), 2);
    assert_eq!(res.rows[0][0], Value::Int(10));
    assert_eq!(res.rows[1][0], Value::Int(30));
}

#[test]
fn test_hash_join_cross_width_numeric_and_case_insensitive_strings() {
    let mut engine = Engine::new();
    engine_exec(&mut engine, "CREATE TABLE t_left (id INT, code VARCHAR(20))");
    engine_exec(&mut engine, "CREATE TABLE t_right (id BIGINT, code NVARCHAR(20), tag VARCHAR(20))");
    engine_exec(&mut engine, "INSERT INTO t_left VALUES (1, 'ABC  '), (2, 'xyz')");
    engine_exec(&mut engine, "INSERT INTO t_right VALUES (1, N'abc', 'first'), (2, N'XYZ ', 'second')");

    let res = engine_exec(
        &mut engine,
        "SELECT l.id, r.tag FROM t_left l JOIN t_right r ON l.id = r.id AND l.code = r.code ORDER BY l.id",
    )
    .unwrap();
    assert_eq!(res.rows.len(), 2);
    assert_eq!(res.rows[0][1], Value::VarChar("first".into()));
    assert_eq!(res.rows[1][1], Value::VarChar("second".into()));
}

#[test]
fn test_group_by_case_insensitive_and_trimmed_strings() {
    let mut engine = Engine::new();
    engine_exec(&mut engine, "CREATE TABLE t_codes (code VARCHAR(20), qty INT)");
    engine_exec(&mut engine, "INSERT INTO t_codes VALUES ('Alpha', 2), ('alpha  ', 3), ('ALPHA', 5)");

    let res = engine_exec(
        &mut engine,
        "SELECT COUNT(*), SUM(qty) FROM t_codes GROUP BY code",
    )
    .unwrap();
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0][0], Value::BigInt(3));
    assert_eq!(res.rows[0][1], Value::Int(10));
}

#[test]
fn test_compare_numeric_with_string_order() {
    let mut engine = Engine::new();
    let res = engine_exec(
        &mut engine,
        "SELECT CASE WHEN 10 > '2' THEN 1 ELSE 0 END, CASE WHEN '2' < 10 THEN 1 ELSE 0 END",
    )
    .unwrap();
    assert_eq!(res.rows[0][0], Value::Int(1));
    assert_eq!(res.rows[0][1], Value::Int(1));
}

#[test]
fn test_non_equi_right_and_full_outer_join_preserve_unmatched_rows() {
    let mut engine = Engine::new();
    engine_exec(&mut engine, "CREATE TABLE ne_a (x INT NULL)");
    engine_exec(&mut engine, "CREATE TABLE ne_b (y INT NULL)");
    engine_exec(&mut engine, "CREATE TABLE ne_empty_x (x INT NULL)");
    engine_exec(&mut engine, "CREATE TABLE ne_empty_y (y INT NULL)");
    engine_exec(&mut engine, "INSERT INTO ne_a VALUES (10)");
    engine_exec(&mut engine, "INSERT INTO ne_b VALUES (5), (20)");

    // Basic non-equi RIGHT JOIN
    let right = engine_exec(
        &mut engine,
        "SELECT a.x, b.y FROM ne_a a RIGHT JOIN ne_b b ON a.x < b.y ORDER BY b.y",
    )
    .unwrap();
    assert_eq!(
        right.rows,
        vec![
            vec![Value::Null, Value::Int(5)],
            vec![Value::Int(10), Value::Int(20)],
        ]
    );

    // Basic non-equi FULL OUTER JOIN
    let full = engine_exec(
        &mut engine,
        "SELECT a.x, b.y FROM ne_a a FULL OUTER JOIN ne_b b ON a.x < b.y ORDER BY b.y",
    )
    .unwrap();
    assert_eq!(
        full.rows,
        vec![
            vec![Value::Null, Value::Int(5)],
            vec![Value::Int(10), Value::Int(20)],
        ]
    );

    // Both sides with unmatched rows and NULL keys (NULL < x is UNKNOWN)
    engine_exec(&mut engine, "INSERT INTO ne_a VALUES (30), (NULL)");
    engine_exec(&mut engine, "INSERT INTO ne_b VALUES (NULL)");

    let right_nulls = engine_exec(
        &mut engine,
        "SELECT a.x, b.y FROM ne_a a RIGHT JOIN ne_b b ON a.x < b.y ORDER BY b.y, a.x",
    )
    .unwrap();
    assert_eq!(
        right_nulls.rows,
        vec![
            vec![Value::Null, Value::Null],
            vec![Value::Null, Value::Int(5)],
            vec![Value::Int(10), Value::Int(20)],
        ]
    );

    let full_nulls = engine_exec(
        &mut engine,
        "SELECT a.x, b.y FROM ne_a a FULL OUTER JOIN ne_b b ON a.x < b.y ORDER BY b.y, a.x",
    )
    .unwrap();
    assert_eq!(
        full_nulls.rows,
        vec![
            vec![Value::Null, Value::Null],
            vec![Value::Null, Value::Null],
            vec![Value::Int(30), Value::Null],
            vec![Value::Null, Value::Int(5)],
            vec![Value::Int(10), Value::Int(20)],
        ]
    );

    // Empty left side: RIGHT and FULL must still emit all right rows
    let right_empty_l = engine_exec(
        &mut engine,
        "SELECT a.x, b.y FROM ne_empty_x a RIGHT JOIN ne_b b ON a.x < b.y ORDER BY b.y",
    )
    .unwrap();
    assert_eq!(
        right_empty_l.rows,
        vec![
            vec![Value::Null, Value::Null],
            vec![Value::Null, Value::Int(5)],
            vec![Value::Null, Value::Int(20)],
        ]
    );
    let full_empty_l = engine_exec(
        &mut engine,
        "SELECT a.x, b.y FROM ne_empty_x a FULL OUTER JOIN ne_b b ON a.x < b.y ORDER BY b.y",
    )
    .unwrap();
    assert_eq!(full_empty_l.rows, right_empty_l.rows);

    // Empty right side: RIGHT emits 0 rows, FULL emits all left rows with NULL right
    let right_empty_r = engine_exec(
        &mut engine,
        "SELECT a.x, b.y FROM ne_a a RIGHT JOIN ne_empty_y b ON a.x < b.y ORDER BY a.x",
    )
    .unwrap();
    assert!(right_empty_r.rows.is_empty());

    let full_empty_r = engine_exec(
        &mut engine,
        "SELECT a.x, b.y FROM ne_a a FULL OUTER JOIN ne_empty_y b ON a.x < b.y ORDER BY a.x",
    )
    .unwrap();
    assert_eq!(
        full_empty_r.rows,
        vec![
            vec![Value::Null, Value::Null],
            vec![Value::Int(10), Value::Null],
            vec![Value::Int(30), Value::Null],
        ]
    );

    // Always-false non-equi predicate
    let always_false_r = engine_exec(
        &mut engine,
        "SELECT a.x, b.y FROM ne_a a RIGHT JOIN ne_b b ON 1 = 0 ORDER BY b.y",
    )
    .unwrap();
    assert_eq!(always_false_r.rows.len(), 3);
    assert!(always_false_r.rows.iter().all(|r| r[0] == Value::Null));

    // Re-execution inside a subquery / correlated loop exercises iterator reset()
    engine_exec(&mut engine, "CREATE TABLE ne_outer (k INT)");
    engine_exec(&mut engine, "INSERT INTO ne_outer VALUES (1), (2)");
    let subq = engine_exec(
        &mut engine,
        "SELECT o.k, (SELECT COUNT(*) FROM ne_a a RIGHT JOIN ne_b b ON a.x < b.y AND o.k > 0) AS cnt FROM ne_outer o ORDER BY o.k",
    )
    .unwrap();
    assert_eq!(
        subq.rows,
        vec![
            vec![Value::Int(1), Value::BigInt(3)],
            vec![Value::Int(2), Value::BigInt(3)],
        ]
    );
}




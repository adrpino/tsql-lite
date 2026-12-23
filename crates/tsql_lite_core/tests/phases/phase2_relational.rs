use tsql_lite_core::{parse_sql, types::Value, Engine};

fn exec(engine: &mut Engine, sql: &str) {
    let stmt = parse_sql(sql).expect("parse failed");
    engine.execute(stmt).expect("execute failed");
}

fn query(engine: &mut Engine, sql: &str) -> tsql_lite_core::QueryResult {
    let stmt = parse_sql(sql).expect("parse failed");
    engine
        .execute(stmt)
        .expect("execute failed")
        .expect("expected result")
}

fn setup_join_tables(engine: &mut Engine) {
    exec(
        engine,
        "CREATE TABLE employees (id INT, name VARCHAR(50), dept_id INT)",
    );
    exec(engine, "INSERT INTO employees VALUES (1, 'Alice', 10)");
    exec(engine, "INSERT INTO employees VALUES (2, 'Bob', 20)");
    exec(engine, "INSERT INTO employees VALUES (3, 'Charlie', 30)");
    exec(engine, "INSERT INTO employees VALUES (4, 'Dave', NULL)");

    exec(
        engine,
        "CREATE TABLE departments (id INT, dept_name VARCHAR(50))",
    );
    exec(engine, "INSERT INTO departments VALUES (10, 'Engineering')");
    exec(engine, "INSERT INTO departments VALUES (20, 'Marketing')");
    exec(engine, "INSERT INTO departments VALUES (40, 'Finance')");
}

// ─── RIGHT JOIN ────────────────────────────────────────────────────────

#[test]
fn test_right_join_basic() {
    let mut e = Engine::new();
    setup_join_tables(&mut e);
    let r = query(&mut e, "SELECT e.name, d.dept_name FROM departments d RIGHT JOIN employees e ON e.dept_id = d.id ORDER BY e.name");
    // All employees should appear. Alice→Engineering, Bob→Marketing, Charlie→NULL (dept 30 not found), Dave→NULL
    assert_eq!(r.rows.len(), 4);
}

#[test]
fn test_right_join_unmatched_right() {
    let mut e = Engine::new();
    setup_join_tables(&mut e);
    let r = query(&mut e, "SELECT e.name, d.dept_name FROM employees e RIGHT JOIN departments d ON e.dept_id = d.id ORDER BY d.dept_name");
    assert_eq!(r.rows.len(), 3);
    assert_eq!(r.rows[0][1], Value::VarChar("Engineering".to_string()));
    assert_eq!(r.rows[1][1], Value::VarChar("Finance".to_string()));
    assert_eq!(r.rows[2][1], Value::VarChar("Marketing".to_string()));
}

// ─── FULL OUTER JOIN ───────────────────────────────────────────────────

#[test]
fn test_full_outer_join() {
    let mut e = Engine::new();
    setup_join_tables(&mut e);
    let r = query(&mut e, "SELECT e.name, d.dept_name FROM employees e FULL OUTER JOIN departments d ON e.dept_id = d.id ORDER BY COALESCE(e.name, 'ZZZ'), COALESCE(d.dept_name, 'ZZZ')");
    // Alice→Engineering, Bob→Marketing, Charlie→NULL, Dave→NULL, NULL→Finance
    assert_eq!(r.rows.len(), 5);
}

#[test]
fn test_right_join_multi_table_left() {
    let mut e = Engine::new();
    exec(&mut e, "CREATE TABLE t1 (id INT, v1 INT)");
    exec(&mut e, "CREATE TABLE t2 (id INT, v2 INT)");
    exec(&mut e, "CREATE TABLE t3 (id INT, v3 INT)");
    
    exec(&mut e, "INSERT INTO t1 VALUES (1, 10)");
    exec(&mut e, "INSERT INTO t2 VALUES (1, 20)");
    exec(&mut e, "INSERT INTO t3 VALUES (2, 30)"); // t3 has id 2, which is not in t1 or t2
    
    // Join t1 and t2 first, then RIGHT JOIN t3
    // For id 2 from t3, both t1 and t2 should be NULL
    let sql = "SELECT t1.v1, t2.v2, t3.v3 FROM t1 INNER JOIN t2 ON t1.id = t2.id RIGHT JOIN t3 ON t1.id = t3.id";
    let r = query(&mut e, sql);
    
    assert_eq!(r.rows.len(), 1);
    assert_eq!(r.rows[0][0], Value::Null); // t1.v1
    assert_eq!(r.rows[0][1], Value::Null); // t2.v2
    assert_eq!(r.rows[0][2], Value::Int(30)); // t3.v3
}

// ─── DISTINCT ──────────────────────────────────────────────────────────

#[test]
fn test_distinct_in_subquery() {
    let mut e = Engine::new();
    exec(
        &mut e,
        "CREATE TABLE orders (customer VARCHAR(10), amount INT)",
    );
    exec(&mut e, "INSERT INTO orders VALUES ('Alice', 100)");
    exec(&mut e, "INSERT INTO orders VALUES ('Bob', 200)");
    exec(&mut e, "INSERT INTO orders VALUES ('Alice', 150)");

    let r = query(
        &mut e,
        "SELECT DISTINCT customer FROM orders ORDER BY customer",
    );
    assert_eq!(r.rows.len(), 2);
    assert_eq!(r.rows[0][0], Value::VarChar("Alice".to_string()));
    assert_eq!(r.rows[1][0], Value::VarChar("Bob".to_string()));
}

// ─── SET OPERATIONS ────────────────────────────────────────────────────

#[test]
fn test_union_all() {
    let mut e = Engine::new();
    exec(&mut e, "CREATE TABLE a (v INT)");
    exec(&mut e, "INSERT INTO a VALUES (1)");
    exec(&mut e, "INSERT INTO a VALUES (2)");
    exec(&mut e, "CREATE TABLE b (v INT)");
    exec(&mut e, "INSERT INTO b VALUES (2)");
    exec(&mut e, "INSERT INTO b VALUES (3)");

    let r = query(&mut e, "SELECT v FROM a UNION ALL SELECT v FROM b");
    assert_eq!(r.rows.len(), 4);
}

#[test]
fn test_union() {
    let mut e = Engine::new();
    exec(&mut e, "CREATE TABLE a (v INT)");
    exec(&mut e, "INSERT INTO a VALUES (1)");
    exec(&mut e, "INSERT INTO a VALUES (2)");
    exec(&mut e, "CREATE TABLE b (v INT)");
    exec(&mut e, "INSERT INTO b VALUES (2)");
    exec(&mut e, "INSERT INTO b VALUES (3)");

    let r = query(&mut e, "SELECT v FROM a UNION SELECT v FROM b");
    assert_eq!(r.rows.len(), 3);
}

#[test]
fn test_intersect() {
    let mut e = Engine::new();
    exec(&mut e, "CREATE TABLE a (v INT)");
    exec(&mut e, "INSERT INTO a VALUES (1)");
    exec(&mut e, "INSERT INTO a VALUES (2)");
    exec(&mut e, "INSERT INTO a VALUES (3)");
    exec(&mut e, "CREATE TABLE b (v INT)");
    exec(&mut e, "INSERT INTO b VALUES (2)");
    exec(&mut e, "INSERT INTO b VALUES (3)");
    exec(&mut e, "INSERT INTO b VALUES (4)");

    let r = query(&mut e, "SELECT v FROM a INTERSECT SELECT v FROM b");
    assert_eq!(r.rows.len(), 2);
}

#[test]
fn test_except() {
    let mut e = Engine::new();
    exec(&mut e, "CREATE TABLE a (v INT)");
    exec(&mut e, "INSERT INTO a VALUES (1)");
    exec(&mut e, "INSERT INTO a VALUES (2)");
    exec(&mut e, "INSERT INTO a VALUES (3)");
    exec(&mut e, "CREATE TABLE b (v INT)");
    exec(&mut e, "INSERT INTO b VALUES (2)");

    let r = query(&mut e, "SELECT v FROM a EXCEPT SELECT v FROM b");
    assert_eq!(r.rows.len(), 2);
}

// ─── CTEs ──────────────────────────────────────────────────────────────

#[test]
fn test_cte_basic() {
    let mut e = Engine::new();
    exec(
        &mut e,
        "CREATE TABLE employees (name VARCHAR(50), salary INT)",
    );
    exec(&mut e, "INSERT INTO employees VALUES ('Alice', 100)");
    exec(&mut e, "INSERT INTO employees VALUES ('Bob', 200)");
    exec(&mut e, "INSERT INTO employees VALUES ('Charlie', 150)");

    let r = query(&mut e, "WITH high_earners AS (SELECT name, salary FROM employees WHERE salary >= 150) SELECT name FROM high_earners ORDER BY name");
    assert_eq!(r.rows.len(), 2);
    assert_eq!(r.rows[0][0], Value::VarChar("Bob".to_string()));
    assert_eq!(r.rows[1][0], Value::VarChar("Charlie".to_string()));
}

#[test]
fn test_cte_with_join() {
    let mut e = Engine::new();
    exec(
        &mut e,
        "CREATE TABLE orders (id INT, customer_id INT, amount INT)",
    );
    exec(&mut e, "INSERT INTO orders VALUES (1, 1, 100)");
    exec(&mut e, "INSERT INTO orders VALUES (2, 1, 200)");
    exec(&mut e, "INSERT INTO orders VALUES (3, 2, 50)");
    exec(&mut e, "CREATE TABLE customers (id INT, name VARCHAR(50))");
    exec(&mut e, "INSERT INTO customers VALUES (1, 'Alice')");
    exec(&mut e, "INSERT INTO customers VALUES (2, 'Bob')");

    let r = query(&mut e, "WITH order_totals AS (SELECT customer_id, SUM(amount) AS total FROM orders GROUP BY customer_id) SELECT c.name, ot.total FROM customers c INNER JOIN order_totals ot ON c.id = ot.customer_id ORDER BY c.name");
    assert_eq!(r.rows.len(), 2);
    assert_eq!(r.rows[0][0], Value::VarChar("Alice".to_string()));
}

#[test]
fn test_multiple_ctes() {
    let mut e = Engine::new();
    exec(&mut e, "CREATE TABLE t (v INT)");
    exec(&mut e, "INSERT INTO t VALUES (1)");
    exec(&mut e, "INSERT INTO t VALUES (2)");
    exec(&mut e, "INSERT INTO t VALUES (3)");

    let r = query(&mut e, "WITH doubled AS (SELECT v, v * 2 AS v2 FROM t), tripled AS (SELECT v, v * 3 AS v3 FROM t) SELECT d.v, d.v2, t.v3 FROM doubled d INNER JOIN tripled t ON d.v = t.v ORDER BY d.v");
    assert_eq!(r.rows.len(), 3);
    assert_eq!(r.rows[0][1], Value::Int(2));
    assert_eq!(r.rows[0][2], Value::Int(3));
}

#[test]
fn test_distinct_multiple_columns() {
    let mut e = Engine::new();
    exec(&mut e, "CREATE TABLE t (a INT, b INT)");
    exec(&mut e, "INSERT INTO t VALUES (1, 1)");
    exec(&mut e, "INSERT INTO t VALUES (1, 2)");
    exec(&mut e, "INSERT INTO t VALUES (1, 1)");
    exec(&mut e, "INSERT INTO t VALUES (2, 1)");

    let r = query(&mut e, "SELECT DISTINCT a, b FROM t ORDER BY a, b");
    assert_eq!(r.rows.len(), 3);
}

#[test]
fn test_distinct_with_nulls() {
    let mut e = Engine::new();
    exec(&mut e, "CREATE TABLE t (v INT)");
    exec(&mut e, "INSERT INTO t VALUES (1)");
    exec(&mut e, "INSERT INTO t VALUES (NULL)");
    exec(&mut e, "INSERT INTO t VALUES (1)");
    exec(&mut e, "INSERT INTO t VALUES (NULL)");

    let r = query(&mut e, "SELECT DISTINCT v FROM t ORDER BY v");
    // NULL and 1
    assert_eq!(r.rows.len(), 2);
}

// ─── SET OPERATIONS ────────────────────────────────────────────────────
// These require parser support which is not yet implemented.
// For now, test the features that ARE implemented.

#[test]
fn test_inner_join_still_works() {
    let mut e = Engine::new();
    setup_join_tables(&mut e);
    let r = query(&mut e, "SELECT e.name, d.dept_name FROM employees e INNER JOIN departments d ON e.dept_id = d.id ORDER BY e.name");
    assert_eq!(r.rows.len(), 2);
    assert_eq!(r.rows[0][0], Value::VarChar("Alice".to_string()));
    assert_eq!(r.rows[1][0], Value::VarChar("Bob".to_string()));
}

#[test]
fn test_left_join_still_works() {
    let mut e = Engine::new();
    setup_join_tables(&mut e);
    let r = query(&mut e, "SELECT e.name, d.dept_name FROM employees e LEFT JOIN departments d ON e.dept_id = d.id ORDER BY e.name");
    assert_eq!(r.rows.len(), 4);
}

#[test]
fn test_projected_order_by_decimal_float_money_expressions() {
    let mut e = Engine::new();
    exec(&mut e, "CREATE TABLE p_dec (price DECIMAL(10, 2))");
    exec(
        &mut e,
        "INSERT INTO p_dec VALUES (2.50), (10.50), (-3.25), (-12.75)",
    );

    // GROUP BY without SELECT aggregate + ORDER BY -price
    let r_dec = query(
        &mut e,
        "SELECT price FROM p_dec GROUP BY price ORDER BY -price",
    );
    let vals: Vec<String> = r_dec.rows.iter().map(|r| r[0].to_string_value()).collect();
    assert_eq!(vals, vec!["10.50", "2.50", "-3.25", "-12.75"]);

    // GROUP BY WITH SELECT aggregate + ORDER BY -price (hits apply_result_ordering directly)
    let r_dec_agg = query(
        &mut e,
        "SELECT price, COUNT(*) AS c FROM p_dec GROUP BY price ORDER BY -price",
    );
    let vals_agg: Vec<String> = r_dec_agg
        .rows
        .iter()
        .map(|r| r[0].to_string_value())
        .collect();
    assert_eq!(vals_agg, vec!["10.50", "2.50", "-3.25", "-12.75"]);

    // ORDER BY ABS(price), price
    let r_abs = query(
        &mut e,
        "SELECT price, COUNT(*) AS c FROM p_dec GROUP BY price ORDER BY ABS(price), price",
    );
    let vals_abs: Vec<String> = r_abs.rows.iter().map(|r| r[0].to_string_value()).collect();
    assert_eq!(vals_abs, vec!["2.50", "-3.25", "10.50", "-12.75"]);

    // ORDER BY price + 100.0
    let r_add = query(
        &mut e,
        "SELECT price, COUNT(*) AS c FROM p_dec GROUP BY price ORDER BY price + 100.0",
    );
    let vals_add: Vec<String> = r_add.rows.iter().map(|r| r[0].to_string_value()).collect();
    assert_eq!(vals_add, vec!["-12.75", "-3.25", "2.50", "10.50"]);

    // FLOAT including whole numbers (must stay Float, not coerce to string or integer)
    exec(&mut e, "CREATE TABLE p_flt (price FLOAT)");
    exec(
        &mut e,
        "INSERT INTO p_flt VALUES (2.0), (10.0), (2.5), (-12.5)",
    );
    let r_flt = query(
        &mut e,
        "SELECT price, COUNT(*) AS c FROM p_flt GROUP BY price ORDER BY -price",
    );
    let vals_flt: Vec<String> = r_flt.rows.iter().map(|r| r[0].to_string_value()).collect();
    assert_eq!(vals_flt, vec!["10", "2.5", "2", "-12.5"]);

    // MONEY
    exec(&mut e, "CREATE TABLE p_mny (price MONEY)");
    exec(
        &mut e,
        "INSERT INTO p_mny VALUES (2.50), (10.50), (-3.25), (-12.75)",
    );
    let r_mny = query(
        &mut e,
        "SELECT price, COUNT(*) AS c FROM p_mny GROUP BY price ORDER BY -price",
    );
    let vals_mny: Vec<String> = r_mny.rows.iter().map(|r| r[0].to_string_value()).collect();
    assert_eq!(vals_mny, vec!["$10.5000", "$2.5000", "-$3.2500", "-$12.7500"]);

    // UNION + ORDER BY -price (exercises query/executor/mod.rs post_query ordering)
    let r_union = query(
        &mut e,
        "SELECT price FROM p_dec WHERE price > 0 UNION SELECT price FROM p_dec WHERE price < 0 ORDER BY -price",
    );
    let vals_u: Vec<String> = r_union
        .rows
        .iter()
        .map(|r| r[0].to_string_value())
        .collect();
    assert_eq!(vals_u, vec!["10.50", "2.50", "-3.25", "-12.75"]);
}

#[test]
fn test_scalar_subquery_raises_error_512_on_multiple_rows() {
    let mut e = Engine::new();
    exec(&mut e, "CREATE TABLE sq_multi (x INT)");
    exec(&mut e, "INSERT INTO sq_multi VALUES (1), (2)");

    // Expression position must fail with SQL Server Error 512
    let stmt = parse_sql("SELECT (SELECT x FROM sq_multi)").unwrap();
    let err = e.execute(stmt).unwrap_err();
    match err {
        tsql_lite_core::error::DbError::Custom { number, .. } => assert_eq!(number, 512),
        other => panic!("expected Error 512, got {other:?}"),
    }

    // Comparison position must also fail with Error 512
    let stmt_cmp = parse_sql("SELECT CASE WHEN 1 = (SELECT x FROM sq_multi) THEN 1 ELSE 0 END").unwrap();
    let err_cmp = e.execute(stmt_cmp).unwrap_err();
    match err_cmp {
        tsql_lite_core::error::DbError::Custom { number, .. } => assert_eq!(number, 512),
        other => panic!("expected Error 512, got {other:?}"),
    }

    // Caught inside TRY...CATCH with ERROR_NUMBER() = 512
    let db = tsql_lite_core::Database::new();
    let sid = db.create_session();
    let caught = db
        .execute_session_batch_sql(
            sid,
            "CREATE TABLE sq_t (x INT);
             INSERT INTO sq_t VALUES (1), (2);
             BEGIN TRY
                 SELECT (SELECT x FROM sq_t) AS v;
             END TRY
             BEGIN CATCH
                 SELECT ERROR_NUMBER() AS errnum;
             END CATCH;",
        )
        .unwrap()
        .unwrap();
    assert_eq!(caught.rows[0][0], Value::Int(512));

    // 0 rows -> NULL; 1 row -> exact value
    let r0 = query(&mut e, "SELECT (SELECT x FROM sq_multi WHERE x = 99)");
    assert_eq!(r0.rows[0][0], Value::Null);
    let r1 = query(&mut e, "SELECT (SELECT x FROM sq_multi WHERE x = 2)");
    assert_eq!(r1.rows[0][0], Value::Int(2));
}

#[test]
fn test_grouped_query_unprojected_order_by_keys_and_aggregates() {
    let mut e = Engine::new();
    exec(
        &mut e,
        "CREATE TABLE grp_ord (label VARCHAR(20), seq INT, grp_flag BIT)",
    );
    exec(
        &mut e,
        "INSERT INTO grp_ord VALUES ('b', 3, 1), ('a', 2, 0), ('b', 1, 1), ('c', 5, 0)",
    );

    // Unprojected aggregate in ORDER BY
    let r_agg = query(
        &mut e,
        "SELECT label FROM grp_ord GROUP BY label ORDER BY MIN(seq)",
    );
    let vals_agg: Vec<String> = r_agg.rows.iter().map(|r| r[0].to_string_value()).collect();
    assert_eq!(vals_agg, vec!["b", "a", "c"]);

    // Unprojected GROUP BY key + unprojected aggregate in ORDER BY
    let r_both = query(
        &mut e,
        "SELECT label FROM grp_ord GROUP BY label, grp_flag ORDER BY grp_flag, MAX(seq)",
    );
    let vals_both: Vec<String> = r_both.rows.iter().map(|r| r[0].to_string_value()).collect();
    assert_eq!(vals_both, vec!["a", "c", "b"]);

    // Unprojected GROUP BY key + projected alias in ORDER BY
    let r_alias = query(
        &mut e,
        "SELECT label AS lbl FROM grp_ord GROUP BY label, grp_flag ORDER BY grp_flag, lbl",
    );
    let vals_alias: Vec<String> = r_alias
        .rows
        .iter()
        .map(|r| r[0].to_string_value())
        .collect();
    assert_eq!(vals_alias, vec!["a", "c", "b"]);

    // Qualified column in GROUP BY + unprojected qualified column in ORDER BY
    let r_qual = query(
        &mut e,
        "SELECT g.label FROM grp_ord g GROUP BY g.label, g.grp_flag ORDER BY g.grp_flag, g.label",
    );
    let vals_qual: Vec<String> = r_qual.rows.iter().map(|r| r[0].to_string_value()).collect();
    assert_eq!(vals_qual, vec!["a", "c", "b"]);

    // STUFF + FOR XML PATH('') with CONCAT, GROUP BY, and unprojected ORDER BY key + MAX(seq)
    let r_xml = query(
        &mut e,
        "SELECT STUFF((
             SELECT CONCAT(';', label)
             FROM grp_ord
             GROUP BY label, grp_flag
             ORDER BY grp_flag, MAX(seq)
             FOR XML PATH(''), TYPE
         ).value('.', 'NVARCHAR(MAX)'), 1, 1, '') AS joined",
    );
    assert_eq!(r_xml.columns.len(), 1);
    assert_eq!(r_xml.rows[0][0].to_string_value(), "a;c;b");
}

// ─── SET OPERATIONS ────────────────────────────────────────────────────


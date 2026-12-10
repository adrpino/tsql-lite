use tsql_lite_core::{parse_sql, types::Value, Engine};

fn exec(engine: &mut Engine, sql: &str) {
    let stmt = parse_sql(sql).unwrap_or_else(|e| panic!("parse failed: {sql}: {e:?}"));
    engine
        .execute(stmt)
        .unwrap_or_else(|e| panic!("execute failed: {sql}: {e:?}"));
}

fn query(engine: &mut Engine, sql: &str) -> tsql_lite_core::QueryResult {
    let stmt = parse_sql(sql).unwrap_or_else(|e| panic!("parse failed: {sql}: {e:?}"));
    engine
        .execute(stmt)
        .unwrap_or_else(|e| panic!("execute failed: {sql}: {e:?}"))
        .expect("expected result")
}

fn query_err(engine: &mut Engine, sql: &str) -> String {
    let stmt = parse_sql(sql).unwrap_or_else(|e| panic!("parse failed: {sql}: {e:?}"));
    match engine.execute(stmt) {
        Ok(res) => panic!("expected error for `{sql}`, got Ok({res:?})"),
        Err(e) => format!("{e}"),
    }
}

#[test]
fn test_window_aggregates_whole_prefix_suffix_and_ties() {
    let mut e = Engine::new();
    exec(&mut e, "CREATE TABLE t (p INT, k INT, v INT)");
    exec(
        &mut e,
        "INSERT INTO t VALUES
            (1, 10, 10),
            (1, 10, 20),
            (1, 20, NULL),
            (1, 30, 30),
            (2, 10, 5),
            (2, 20, 15)",
    );

    let r = query(
        &mut e,
        "SELECT
            p, k, v,
            SUM(v) OVER (PARTITION BY p) AS sum_all,
            COUNT(*) OVER (PARTITION BY p) AS cnt_star,
            COUNT(v) OVER (PARTITION BY p) AS cnt_v,
            SUM(v) OVER (PARTITION BY p ORDER BY k ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS prefix_rows,
            SUM(v) OVER (PARTITION BY p ORDER BY k RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS prefix_range,
            SUM(v) OVER (PARTITION BY p ORDER BY k ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) AS suffix_rows,
            SUM(v) OVER (PARTITION BY p ORDER BY k RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) AS suffix_range,
            MIN(v) OVER (PARTITION BY p ORDER BY k ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) AS suffix_min,
            MAX(v) OVER (PARTITION BY p ORDER BY k ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS prefix_max
         FROM t
         ORDER BY p, k, v",
    );

    assert_eq!(r.rows.len(), 6);
    // Partition 1: rows ordered (10,10), (10,20), (20,NULL), (30,30)
    // Row 0: (1, 10, 10)
    assert_eq!(r.rows[0][3], Value::BigInt(60)); // sum_all
    assert_eq!(r.rows[0][4], Value::BigInt(4)); // cnt_star
    assert_eq!(r.rows[0][5], Value::BigInt(3)); // cnt_v
    assert_eq!(r.rows[0][6], Value::BigInt(10)); // prefix_rows
    assert_eq!(r.rows[0][7], Value::BigInt(30)); // prefix_range (includes peer 20!)
    assert_eq!(r.rows[0][8], Value::BigInt(60)); // suffix_rows
    assert_eq!(r.rows[0][9], Value::BigInt(60)); // suffix_range
    assert_eq!(r.rows[0][10], Value::Int(10)); // suffix_min
    assert_eq!(r.rows[0][11], Value::Int(10)); // prefix_max

    // Row 1: (1, 10, 20) — peer of row 0
    assert_eq!(r.rows[1][6], Value::BigInt(30)); // prefix_rows
    assert_eq!(r.rows[1][7], Value::BigInt(30)); // prefix_range
    assert_eq!(r.rows[1][8], Value::BigInt(50)); // suffix_rows (20 + NULL + 30)
    assert_eq!(r.rows[1][9], Value::BigInt(60)); // suffix_range (includes peer 10!)
    assert_eq!(r.rows[1][10], Value::Int(20)); // suffix_min
    assert_eq!(r.rows[1][11], Value::Int(20)); // prefix_max

    // Row 2: (1, 20, NULL)
    assert_eq!(r.rows[2][6], Value::BigInt(30));
    assert_eq!(r.rows[2][7], Value::BigInt(30));
    assert_eq!(r.rows[2][8], Value::BigInt(30));
    assert_eq!(r.rows[2][9], Value::BigInt(30));
    assert_eq!(r.rows[2][10], Value::Int(30));

    // Partition 2: (2, 10, 5), (2, 20, 15)
    assert_eq!(r.rows[4][3], Value::BigInt(20));
    assert_eq!(r.rows[4][8], Value::BigInt(20));
    assert_eq!(r.rows[5][8], Value::BigInt(15));
}

#[test]
fn test_window_aggregates_sliding_frames_and_empty_frames() {
    let mut e = Engine::new();
    exec(&mut e, "CREATE TABLE s (id INT, v INT)");
    exec(
        &mut e,
        "INSERT INTO s VALUES (1, 10), (2, NULL), (3, 30), (4, 40), (5, 5)",
    );

    let r = query(
        &mut e,
        "SELECT
            id,
            SUM(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS sum_1_1,
            AVG(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS avg_1_1,
            MIN(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS min_1_1,
            MAX(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS max_1_1,
            COUNT(v) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS cnt_1_1,
            COUNT(*) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS cnt_star_1_1,
            SUM(v) OVER (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND 3 FOLLOWING) AS strictly_fwd,
            SUM(v) OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 1 PRECEDING) AS inverted_empty,
            COUNT(*) OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 1 PRECEDING) AS inverted_cnt
         FROM s
         ORDER BY id",
    );

    assert_eq!(r.rows.len(), 5);
    // id=1: frame [10, NULL]
    assert_eq!(r.rows[0][1], Value::BigInt(10));
    assert_eq!(r.rows[0][2], Value::Int(10));
    assert_eq!(r.rows[0][3], Value::Int(10));
    assert_eq!(r.rows[0][4], Value::Int(10));
    assert_eq!(r.rows[0][5], Value::BigInt(1));
    assert_eq!(r.rows[0][6], Value::BigInt(2));
    assert_eq!(r.rows[0][7], Value::BigInt(70)); // id=3,4 -> 30+40
    assert_eq!(r.rows[0][8], Value::Null);
    assert_eq!(r.rows[0][9], Value::BigInt(0));

    // id=2: frame [10, NULL, 30]
    assert_eq!(r.rows[1][1], Value::BigInt(40));
    assert_eq!(r.rows[1][2], Value::Int(20));
    assert_eq!(r.rows[1][3], Value::Int(10));
    assert_eq!(r.rows[1][4], Value::Int(30));
    assert_eq!(r.rows[1][5], Value::BigInt(2));
    assert_eq!(r.rows[1][6], Value::BigInt(3));
    assert_eq!(r.rows[1][7], Value::BigInt(45)); // id=4,5 -> 40+5

    // id=4: frame [30, 40, 5] -> sum=75, avg=25, min=5, max=40
    assert_eq!(r.rows[3][1], Value::BigInt(75));
    assert_eq!(r.rows[3][2], Value::Int(25));
    assert_eq!(r.rows[3][3], Value::Int(5));
    assert_eq!(r.rows[3][4], Value::Int(40));
    assert_eq!(r.rows[3][7], Value::Null); // 2..3 following out of bounds
}

#[test]
fn test_lag_lead_first_last_ignore_nulls() {
    let mut e = Engine::new();
    exec(&mut e, "CREATE TABLE n (id INT, v INT)");
    exec(
        &mut e,
        "INSERT INTO n VALUES (1, 100), (2, NULL), (3, NULL), (4, 200), (5, NULL), (6, 300)",
    );

    let r = query(
        &mut e,
        "SELECT
            id,
            LAG(v, 1, -1) IGNORE NULLS OVER (ORDER BY id) AS lag1_ign,
            LAG(v, 2, -1) IGNORE NULLS OVER (ORDER BY id) AS lag2_ign,
            LEAD(v, 1, -1) IGNORE NULLS OVER (ORDER BY id) AS lead1_ign,
            LEAD(v, 2, -1) IGNORE NULLS OVER (ORDER BY id) AS lead2_ign,
            FIRST_VALUE(v) IGNORE NULLS OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) AS fv_ign,
            LAST_VALUE(v) IGNORE NULLS OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS lv_ign
         FROM n
         ORDER BY id",
    );

    assert_eq!(r.rows.len(), 6);
    let expected: &[(i32, i32, i32, i32, i32, i32)] = &[
        // (lag1, lag2, lead1, lead2, fv_ign, lv_ign)
        (-1, -1, 200, 300, 100, 100),  // id=1 (100)
        (100, -1, 200, 300, 200, 100), // id=2 (NULL)
        (100, -1, 200, 300, 200, 100), // id=3 (NULL)
        (100, -1, 300, -1, 200, 200),  // id=4 (200)
        (200, 100, 300, -1, 300, 200), // id=5 (NULL)
        (200, 100, -1, -1, 300, 300),  // id=6 (300)
    ];
    for (idx, exp) in expected.iter().enumerate() {
        assert_eq!(r.rows[idx][1], Value::Int(exp.0), "row {idx} lag1");
        assert_eq!(r.rows[idx][2], Value::Int(exp.1), "row {idx} lag2");
        assert_eq!(r.rows[idx][3], Value::Int(exp.2), "row {idx} lead1");
        assert_eq!(r.rows[idx][4], Value::Int(exp.3), "row {idx} lead2");
        assert_eq!(r.rows[idx][5], Value::Int(exp.4), "row {idx} fv_ign");
        assert_eq!(r.rows[idx][6], Value::Int(exp.5), "row {idx} lv_ign");
    }
}

#[test]
fn test_ntile_cume_dist_and_percent_rank_edge_cases() {
    let mut e = Engine::new();
    exec(&mut e, "CREATE TABLE d (id INT, k INT)");
    exec(
        &mut e,
        "INSERT INTO d VALUES (1, 10), (2, 10), (3, 20), (4, 30), (5, 30)",
    );

    let r = query(
        &mut e,
        "SELECT
            id,
            NTILE(3) OVER (ORDER BY id) AS nt3,
            NTILE(10) OVER (ORDER BY id) AS nt10,
            CUME_DIST() OVER (ORDER BY k) AS cd,
            PERCENT_RANK() OVER (ORDER BY k) AS pr
         FROM d
         ORDER BY id",
    );

    // 5 rows into 3 buckets => sizes [2, 2, 1] => buckets [1, 1, 2, 2, 3]
    let nt3: Vec<Value> = r.rows.iter().map(|row| row[1].clone()).collect();
    assert_eq!(
        nt3,
        vec![
            Value::BigInt(1),
            Value::BigInt(1),
            Value::BigInt(2),
            Value::BigInt(2),
            Value::BigInt(3),
        ]
    );

    // 5 rows into 10 buckets => [1, 2, 3, 4, 5]
    let nt10: Vec<Value> = r.rows.iter().map(|row| row[2].clone()).collect();
    assert_eq!(
        nt10,
        vec![
            Value::BigInt(1),
            Value::BigInt(2),
            Value::BigInt(3),
            Value::BigInt(4),
            Value::BigInt(5),
        ]
    );

    // CUME_DIST for k=[10,10,20,30,30] => [0.4, 0.4, 0.6, 1.0, 1.0]
    let cd: Vec<f64> = r
        .rows
        .iter()
        .map(|row| match row[3] {
            Value::Float(b) => f64::from_bits(b),
            ref other => panic!("expected Float, got {other:?}"),
        })
        .collect();
    assert!((cd[0] - 0.4).abs() < 1e-12);
    assert!((cd[1] - 0.4).abs() < 1e-12);
    assert!((cd[2] - 0.6).abs() < 1e-12);
    assert!((cd[3] - 1.0).abs() < 1e-12);
    assert!((cd[4] - 1.0).abs() < 1e-12);

    // PERCENT_RANK for k=[10,10,20,30,30] => [0.0, 0.0, 0.5, 0.75, 0.75]
    let pr: Vec<f64> = r
        .rows
        .iter()
        .map(|row| match row[4] {
            Value::Float(b) => f64::from_bits(b),
            ref other => panic!("expected Float, got {other:?}"),
        })
        .collect();
    assert!((pr[0] - 0.0).abs() < 1e-12);
    assert!((pr[1] - 0.0).abs() < 1e-12);
    assert!((pr[2] - 0.5).abs() < 1e-12);
    assert!((pr[3] - 0.75).abs() < 1e-12);
    assert!((pr[4] - 0.75).abs() < 1e-12);
}

#[test]
fn test_string_oom_caps_and_substring_streaming() {
    let mut e = Engine::new();

    // SPACE cap prevents OOM abort
    let err = query_err(&mut e, "SELECT SPACE(2147483647)");
    assert!(
        err.contains("maximum allowed string size"),
        "unexpected error: {err}"
    );
    assert_eq!(
        query(&mut e, "SELECT SPACE(0), SPACE(-5), SPACE(3)").rows[0],
        vec![
            Value::VarChar(String::new()),
            Value::Null,
            Value::VarChar("   ".into()),
        ]
    );

    // REPLICATE cap prevents OOM abort, while empty string still succeeds
    let err = query_err(&mut e, "SELECT REPLICATE('x', 2147483647)");
    assert!(
        err.contains("maximum allowed string size"),
        "unexpected error: {err}"
    );
    assert_eq!(
        query(
            &mut e,
            "SELECT REPLICATE('', 2147483647), REPLICATE('ab', 3)"
        )
        .rows[0],
        vec![
            Value::VarChar(String::new()),
            Value::VarChar("ababab".into()),
        ]
    );

    // REPLACE amplification cap prevents OOM abort
    let err = query_err(
        &mut e,
        "SELECT REPLACE(REPLICATE('a', 100000), 'a', REPLICATE('b', 1000))",
    );
    assert!(
        err.contains("maximum allowed string size"),
        "unexpected error: {err}"
    );

    // SUBSTRING streaming correctness (ASCII, Unicode, start <= 0, out of bounds, NVARCHAR)
    let r = query(
        &mut e,
        "SELECT
            SUBSTRING('abcdef', 2, 3),
            SUBSTRING('abcdef', 0, 3),
            SUBSTRING('abcdef', -2, 5),
            SUBSTRING('abcdef', 100, 5),
            SUBSTRING(N'αβγδε', 2, 3)",
    );
    assert_eq!(r.rows[0][0], Value::VarChar("bcd".into()));
    assert_eq!(r.rows[0][1], Value::VarChar("ab".into()));
    assert_eq!(r.rows[0][2], Value::VarChar("ab".into()));
    assert_eq!(r.rows[0][3], Value::VarChar(String::new()));
    assert_eq!(r.rows[0][4], Value::NVarChar("βγδ".into()));
}

#[test]
fn test_window_linear_scale_2000_rows() {
    let mut e = Engine::new();
    exec(
        &mut e,
        "CREATE TABLE big (id INT, k INT, v INT, sparse INT)",
    );
    let n = 2000usize;
    let mut i = 1usize;
    while i <= n {
        let end = (i + 499).min(n);
        let mut sql = String::from("INSERT INTO big VALUES ");
        for r in i..=end {
            if r > i {
                sql.push(',');
            }
            let sp = if r == 1 { "42" } else { "NULL" };
            sql.push_str(&format!("({r}, 1, 1, {sp})"));
        }
        exec(&mut e, &sql);
        i = end + 1;
    }

    let r = query(
        &mut e,
        "SELECT
            SUM(v) OVER (),
            SUM(v) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW),
            SUM(v) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING),
            SUM(v) OVER (ORDER BY id ROWS BETWEEN 100 PRECEDING AND 100 FOLLOWING),
            CUME_DIST() OVER (ORDER BY k),
            LAG(sparse) IGNORE NULLS OVER (ORDER BY id)
         FROM big
         ORDER BY id",
    );
    assert_eq!(r.rows.len(), n);
    assert_eq!(r.rows[0][0], Value::BigInt(n as i64));
    assert_eq!(r.rows[0][1], Value::BigInt(1));
    assert_eq!(r.rows[n - 1][1], Value::BigInt(n as i64));
    assert_eq!(r.rows[0][2], Value::BigInt(n as i64));
    assert_eq!(r.rows[n - 1][2], Value::BigInt(1));
    assert_eq!(r.rows[500][3], Value::BigInt(201));
    assert_eq!(r.rows[n - 1][5], Value::Int(42));
}

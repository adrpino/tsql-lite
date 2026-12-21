use std::time::Instant;

use tsql_lite_core::types::Value;
use tsql_lite_core::{parse_batch, Engine, QueryResult};

fn exec(engine: &Engine, sql: &str) -> QueryResult {
    let stmts = parse_batch(sql).unwrap_or_else(|e| panic!("parse failed:\n{sql}\n{e}"));
    engine
        .execute_batch(stmts)
        .unwrap_or_else(|e| panic!("exec failed:\n{sql}\n{e}"))
        .unwrap_or_default()
}

fn seed_num_source(engine: &Engine, n: usize) {
    exec(engine, "CREATE TABLE dbo.NumSource (Id INT NOT NULL);");
    let mut i = 1usize;
    while i <= n {
        let end = (i + 499).min(n);
        let vals: Vec<String> = (i..=end).map(|k| format!("({k})")).collect();
        exec(
            engine,
            &format!("INSERT INTO dbo.NumSource (Id) VALUES {};", vals.join(",")),
        );
        i = end + 1;
    }
}

#[test]
fn top_with_partitionless_row_number_const_order_cross_join() {
    let engine = Engine::new();
    seed_num_source(&engine, 2_000);

    exec(
        &engine,
        "CREATE TABLE dbo.TargetDates (EventDate DATETIME2(0) NOT NULL);",
    );

    exec(
        &engine,
        "INSERT INTO dbo.TargetDates (EventDate)
         SELECT TOP (1500)
             DATEADD(
                 MINUTE,
                 CAST(ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS INT),
                 '2026-01-01T00:00:00'
             )
         FROM dbo.NumSource A
         CROSS JOIN dbo.NumSource B;",
    );

    let count = exec(&engine, "SELECT COUNT(*) FROM dbo.TargetDates;");
    assert_eq!(count.rows[0][0].to_integer_i64(), Some(1500));

    let bounds = exec(
        &engine,
        "SELECT
             CONVERT(VARCHAR(19), MIN(EventDate), 120),
             CONVERT(VARCHAR(19), MAX(EventDate), 120)
         FROM dbo.TargetDates;",
    );
    assert_eq!(
        bounds.rows[0][0],
        Value::VarChar("2026-01-01 00:01:00".into())
    );
    // 1500 minutes = 25 hours = 1 day 1 hour
    assert_eq!(
        bounds.rows[0][1],
        Value::VarChar("2026-01-02 01:00:00".into())
    );
}

#[test]
fn top_row_number_const_order_cross_join_does_not_materialize_full_product() {
    // 2,000 x 2,000 = 4,000,000 candidate pairs; without early TOP pushdown this
    // takes multiple seconds in release and far longer in debug builds.
    let engine = Engine::new();
    seed_num_source(&engine, 2_000);

    let start = Instant::now();
    let res = exec(
        &engine,
        "SELECT TOP (1500)
             ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS rn
         FROM dbo.NumSource A
         CROSS JOIN dbo.NumSource B;",
    );
    let elapsed = start.elapsed();

    assert_eq!(res.rows.len(), 1500);
    assert_eq!(res.rows[0][0].to_integer_i64(), Some(1));
    assert_eq!(res.rows[1499][0].to_integer_i64(), Some(1500));
    assert!(
        elapsed.as_secs_f64() < 2.0,
        "TOP (1500) over 4M CROSS JOIN with ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) regressed: took {elapsed:?}"
    );

    // Same pattern against sys.all_columns (100 tables x 10 cols = 1,000+ cols => 1M+ pairs).
    let cat_engine = Engine::new();
    let mut ddl = String::new();
    for t in 0..100 {
        ddl.push_str(&format!(
            "CREATE TABLE dbo.P_{t} (c0 INT, c1 INT, c2 INT, c3 INT, c4 INT, c5 INT, c6 INT, c7 INT, c8 INT, c9 INT);\n"
        ));
    }
    exec(&cat_engine, &ddl);

    let cat_start = Instant::now();
    let cat_res = exec(
        &cat_engine,
        "SELECT TOP (1500)
             DATEADD(
                 MINUTE,
                 CAST(ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS INT),
                 '2026-01-01T00:00:00'
             )
         FROM sys.all_columns A
         CROSS JOIN sys.all_columns B;",
    );
    let cat_elapsed = cat_start.elapsed();

    assert_eq!(cat_res.rows.len(), 1500);
    assert!(
        cat_elapsed.as_secs_f64() < 2.0,
        "TOP (1500) over sys.all_columns CROSS JOIN regressed: took {cat_elapsed:?}"
    );
}

#[test]
fn top_with_constant_order_variants_and_where_and_rowcount() {
    let engine = Engine::new();
    seed_num_source(&engine, 100);

    // ORDER BY literal integer and scalar subquery constant
    let r1 = exec(
        &engine,
        "SELECT TOP (5) ROW_NUMBER() OVER (ORDER BY 1) AS rn FROM dbo.NumSource;",
    );
    assert_eq!(
        r1.rows.iter().map(|r| r[0].to_integer_i64()).collect::<Vec<_>>(),
        vec![Some(1), Some(2), Some(3), Some(4), Some(5)]
    );

    let r2 = exec(
        &engine,
        "SELECT TOP (4) ROW_NUMBER() OVER (ORDER BY (SELECT 1)) AS rn FROM dbo.NumSource;",
    );
    assert_eq!(
        r2.rows.iter().map(|r| r[0].to_integer_i64()).collect::<Vec<_>>(),
        vec![Some(1), Some(2), Some(3), Some(4)]
    );

    // WHERE filter must run before TOP cap
    let r_where = exec(
        &engine,
        "SELECT TOP (5)
             ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS rn,
             Id
         FROM dbo.NumSource
         WHERE Id % 2 = 0;",
    );
    assert_eq!(r_where.rows.len(), 5);
    assert_eq!(
        r_where
            .rows
            .iter()
            .map(|r| r[0].to_integer_i64())
            .collect::<Vec<_>>(),
        vec![Some(1), Some(2), Some(3), Some(4), Some(5)]
    );
    for row in &r_where.rows {
        assert_eq!(row[1].to_integer_i64().unwrap() % 2, 0);
    }

    // TOP (0)
    let r_zero = exec(
        &engine,
        "SELECT TOP (0) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS rn FROM dbo.NumSource;",
    );
    assert!(r_zero.rows.is_empty());

    // SET ROWCOUNT
    exec(&engine, "SET ROWCOUNT 3;");
    let r_rc = exec(
        &engine,
        "SELECT ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS rn FROM dbo.NumSource;",
    );
    exec(&engine, "SET ROWCOUNT 0;");
    assert_eq!(
        r_rc.rows.iter().map(|r| r[0].to_integer_i64()).collect::<Vec<_>>(),
        vec![Some(1), Some(2), Some(3)]
    );
}

#[test]
fn non_truncatable_windows_still_materialize_full_input() {
    let engine = Engine::new();
    exec(&engine, "CREATE TABLE dbo.W (Id INT NOT NULL, Grp INT NOT NULL, Val INT NOT NULL);");
    exec(
        &engine,
        "INSERT INTO dbo.W VALUES
            (1, 1, 10), (2, 1, 20), (3, 1, 30),
            (4, 2, 40), (5, 2, 50), (6, 2, 60),
            (7, 3, 70), (8, 3, 80), (9, 3, 90), (10, 3, 100);",
    );

    // Aggregate window COUNT(*) OVER () must see all 10 rows
    let cnt = exec(
        &engine,
        "SELECT TOP (3) Id, COUNT(*) OVER () AS total_cnt FROM dbo.W;",
    );
    assert_eq!(cnt.rows.len(), 3);
    for row in &cnt.rows {
        assert_eq!(row[1].to_integer_i64(), Some(10));
    }

    // SUM(...) OVER (PARTITION BY ...) must see the full partition
    let part_sum = exec(
        &engine,
        "SELECT TOP (2) Id, SUM(Val) OVER (PARTITION BY Grp) AS grp_sum FROM dbo.W;",
    );
    assert_eq!(part_sum.rows.len(), 2);
    for row in &part_sum.rows {
        assert_eq!(row[1].to_integer_i64(), Some(60));
    }

    // Non-constant ORDER BY in ROW_NUMBER() must compute ranks over full input
    // (tsql-lite keeps source row order without outer ORDER BY, so Id=1 gets rn=10,
    // Id=2 gets rn=9, Id=3 gets rn=8 — proving all 10 rows were materialized).
    let ordered_rn = exec(
        &engine,
        "SELECT TOP (3) Id, ROW_NUMBER() OVER (ORDER BY Id DESC) AS rn FROM dbo.W;",
    );
    assert_eq!(ordered_rn.rows.len(), 3);
    assert_eq!(
        ordered_rn
            .rows
            .iter()
            .map(|r| r[1].to_integer_i64())
            .collect::<Vec<_>>(),
        vec![Some(10), Some(9), Some(8)]
    );

    // Outer ORDER BY DESC with constant window ORDER BY must not truncate before sort
    let outer_ord = exec(
        &engine,
        "SELECT TOP (3) Id, ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS rn
         FROM dbo.W
         ORDER BY Id DESC;",
    );
    assert_eq!(
        outer_ord
            .rows
            .iter()
            .map(|r| r[0].to_integer_i64())
            .collect::<Vec<_>>(),
        vec![Some(10), Some(9), Some(8)]
    );

    // Non-constant ORDER BY inside scalar subquery: (SELECT MAX(Id) FROM dbo.W)
    // and volatile function NEWID() must not fail or break semantics.
    let sub_ord = exec(
        &engine,
        "SELECT TOP (3) Id, ROW_NUMBER() OVER (ORDER BY (SELECT MAX(Id) FROM dbo.W)) AS rn
         FROM dbo.W;",
    );
    assert_eq!(sub_ord.rows.len(), 3);
    assert_eq!(sub_ord.rows[0][1].to_integer_i64(), Some(1));

    // TOP (50) PERCENT with safe ROW_NUMBER() must NOT truncate before knowing total rows
    let pct = exec(
        &engine,
        "SELECT TOP (50) PERCENT ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS rn FROM dbo.W;",
    );
    assert_eq!(pct.rows.len(), 5);

    // DISTINCT TOP (3) must NOT truncate before deduplication
    let dist = exec(
        &engine,
        "SELECT DISTINCT TOP (3) Grp, ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS rn FROM dbo.W;",
    );
    assert_eq!(dist.rows.len(), 3);

    // OFFSET / FETCH must NOT truncate at TOP cap
    let off = exec(
        &engine,
        "SELECT Id, ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS rn
         FROM dbo.W
         ORDER BY Id
         OFFSET 2 ROWS FETCH NEXT 3 ROWS ONLY;",
    );
    assert_eq!(
        off.rows
            .iter()
            .map(|r| r[0].to_integer_i64())
            .collect::<Vec<_>>(),
        vec![Some(3), Some(4), Some(5)]
    );

    // TOP (N) combined with safe ROW_NUMBER() AND unsafe COUNT(*) OVER () must NOT truncate
    let mixed = exec(
        &engine,
        "SELECT TOP (3)
             ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS rn,
             COUNT(*) OVER () AS total_cnt
         FROM dbo.W;",
    );
    assert_eq!(mixed.rows.len(), 3);
    assert_eq!(mixed.rows[0][1].to_integer_i64(), Some(10));

    // Partitioned ROW_NUMBER() with constant ORDER BY must still compute full partitions
    // (row from grp 1 followed by grp 2, etc.)
    let part_rn = exec(
        &engine,
        "SELECT TOP (3)
             Id,
             SUM(Val) OVER (PARTITION BY Grp) AS grp_sum,
             ROW_NUMBER() OVER (PARTITION BY Grp ORDER BY (SELECT NULL)) AS rn
         FROM dbo.W;",
    );
    assert_eq!(part_rn.rows.len(), 3);
    assert_eq!(part_rn.rows[0][1].to_integer_i64(), Some(60));
    assert_eq!(part_rn.rows[2][2], Value::Int(3));
}

#[test]
#[ignore = "manual perf benchmark for issue #47"]
fn bench_issue_47_measurements() {
    // 1. NumSource(1000) x NumSource(1000) = 1M candidate pairs, TOP (1500)
    let engine_1m = Engine::new();
    seed_num_source(&engine_1m, 1_000);
    let t0 = Instant::now();
    let r = exec(
        &engine_1m,
        "SELECT TOP (1500)
             DATEADD(
                 MINUTE,
                 CAST(ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS INT),
                 '2026-01-01T00:00:00'
             )
         FROM dbo.NumSource A
         CROSS JOIN dbo.NumSource B;",
    );
    let d_1m = t0.elapsed();
    assert_eq!(r.rows.len(), 1500);

    // 2. sys.all_columns A CROSS JOIN sys.all_columns B with 200 tables (2000 cols => 4M pairs)
    let engine_cat = Engine::new();
    let mut ddl = String::new();
    for t in 0..200 {
        ddl.push_str(&format!(
            "CREATE TABLE dbo.T_{t} (c0 INT, c1 INT, c2 INT, c3 INT, c4 INT, c5 INT, c6 INT, c7 INT, c8 INT, c9 INT);\n"
        ));
    }
    exec(&engine_cat, &ddl);
    let col_cnt = exec(&engine_cat, "SELECT COUNT(*) FROM sys.all_columns;");
    let cols = col_cnt.rows[0][0].to_integer_i64().unwrap();
    let t1 = Instant::now();
    let r_cat = exec(
        &engine_cat,
        "SELECT TOP (1500)
             DATEADD(
                 MINUTE,
                 CAST(ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS INT),
                 '2026-01-01T00:00:00'
             )
         FROM sys.all_columns A
         CROSS JOIN sys.all_columns B;",
    );
    let d_cat = t1.elapsed();
    assert_eq!(r_cat.rows.len(), 1500);

    // 3. Pure WindowExecutor: 20,000 rows, ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) (no TOP)
    let engine_win = Engine::new();
    seed_num_source(&engine_win, 20_000);
    let t2 = Instant::now();
    let r_win = exec(
        &engine_win,
        "SELECT ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS rn FROM dbo.NumSource;",
    );
    let d_win = t2.elapsed();
    assert_eq!(r_win.rows.len(), 20_000);

    // 4. Pure CROSS JOIN scan (no window, no TOP): 300 x 300 = 90,000 rows
    let engine_cj = Engine::new();
    seed_num_source(&engine_cj, 300);
    let t3 = Instant::now();
    let r_cj = exec(
        &engine_cj,
        "SELECT A.Id, B.Id FROM dbo.NumSource A CROSS JOIN dbo.NumSource B;",
    );
    let d_cj = t3.elapsed();
    assert_eq!(r_cj.rows.len(), 90_000);

    eprintln!(
        "[ISSUE_47_BENCH] num_1kx1k_top1500={:.2}ms | sys_all_cols({cols}^2)_top1500={:.2}ms | window_const_20k={:.2}ms | cross_join_300x300={:.2}ms",
        d_1m.as_secs_f64() * 1000.0,
        d_cat.as_secs_f64() * 1000.0,
        d_win.as_secs_f64() * 1000.0,
        d_cj.as_secs_f64() * 1000.0,
    );
}

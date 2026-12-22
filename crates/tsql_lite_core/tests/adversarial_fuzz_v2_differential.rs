//! Adversarial differential fuzzer v2 comparing `tsql-lite` against live SQL Server 2019
//! across 6 blind-spot families:
//!   1. MIXED_NUM_PREC  — random pairs across TINYINT/SMALLINT/INT/BIGINT/BIT/MONEY/SMALLMONEY/DECIMAL/FLOAT/VARCHAR
//!      with +, -, *, /, %, =, <>, <, > and SQL_VARIANT_PROPERTY BaseType checks.
//!   2. OVERFLOW_BOUND  — integer/decimal/money boundary arithmetic, rounding, unary -MIN, extreme-scale compares.
//!   3. AGG_TYPES       — SUM/AVG/MIN/MAX/DISTINCT across numeric types, BaseType/Precision/Scale, empty & all-NULL.
//!   4. SET_OPS_NULLS   — UNION/INTERSECT/EXCEPT mixed types & NULLs, NOT IN/ALL/ANY/SOME/EXISTS/LEFT JOIN ON vs WHERE.
//!   5. WINDOW_ADV      — RANGE vs ROWS peer ties, FIRST_VALUE/LAST_VALUE frames, LAG/LEAD edges, NTILE/CUME_DIST/PERCENT_RANK.
//!   6. DATETIME_STR    — DATEDIFF boundaries, DATEADD leap-year, EOMONTH, DATETIME .999, DATEFIRST, trailing spaces,
//!      LEN vs DATALENGTH, CHAR(5) padding, CONCAT vs +, STRING_AGG.
//!
//! Run locally:
//! ```bash
//! SQLSERVER_HOST=127.0.0.1 SQLSERVER_PORT=1433 SQLSERVER_USER=sa SQLSERVER_PASSWORD='Password123!' \
//!   SQLSERVER_FUZZ_REPORT_ONLY=1 \
//!   cargo test -p tsql-lite-core --test adversarial_fuzz_v2_differential -- --ignored --nocapture
//! ```

#[allow(dead_code)]
#[path = "sqlserver_diff/harness.rs"]
mod harness;

use std::collections::BTreeMap;

use harness::{
    connect_sqlserver, run_sqlserver_batch_detailed, run_tsql_lite_batch_detailed, BatchError,
    DiffValue, LiveSqlServerConfig,
};
use tsql_lite_core::Engine;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn usize(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.usize(items.len())]
    }
}

struct AdvCase {
    category: &'static str,
    label: &'static str,
    setup: String,
    sql: String,
    ordered: bool,
    check_err_code: bool,
}

fn exact_rows_equal(ss: &[Vec<DiffValue>], tl: &[Vec<DiffValue>], ordered: bool) -> bool {
    if ss.len() != tl.len() {
        return false;
    }
    let vals_eq = |a: &DiffValue, b: &DiffValue| -> bool {
        match (a, b) {
            (DiffValue::Float(x), DiffValue::Float(y)) => {
                (x.is_nan() && y.is_nan()) || (x - y).abs() < 1e-6
            }
            (DiffValue::Decimal(x), DiffValue::Decimal(y)) => x == y,
            (DiffValue::Float(x), DiffValue::Decimal(y))
            | (DiffValue::Decimal(y), DiffValue::Float(x)) => {
                // tiberius 0.12 decodes MONEY/SMALLMONEY as f64 while tsql-lite emits Decimal(raw, 4)
                y.parse::<f64>().is_ok_and(|f| (x - f).abs() < 1e-6)
            }
            (DiffValue::Int(x), DiffValue::Decimal(y)) => y == &x.to_string(),
            (DiffValue::Decimal(x), DiffValue::Int(y)) => x == &y.to_string(),
            (DiffValue::Str(x), DiffValue::Str(y)) => {
                x.trim().eq_ignore_ascii_case(y.trim())
            }
            _ => a == b,
        }
    };
    let row_eq = |ra: &[DiffValue], rb: &[DiffValue]| -> bool {
        ra.len() == rb.len() && ra.iter().zip(rb.iter()).all(|(a, b)| vals_eq(a, b))
    };
    if ordered {
        ss.iter().zip(tl.iter()).all(|(a, b)| row_eq(a, b))
    } else {
        let mut used = vec![false; tl.len()];
        for sr in ss {
            let Some(pos) = (0..tl.len()).find(|&j| !used[j] && row_eq(sr, &tl[j])) else {
                return false;
            };
            used[pos] = true;
        }
        true
    }
}

fn gen_mixed_num_prec_cases(rng: &mut Rng) -> Vec<AdvCase> {
    let operands: &[(&str, &str)] = &[
        ("ti", "CAST(3 AS TINYINT)"),
        ("si", "CAST(7 AS SMALLINT)"),
        ("i", "CAST(5 AS INT)"),
        ("bi", "CAST(11 AS BIGINT)"),
        ("bit1", "CAST(1 AS BIT)"),
        ("m", "CAST(10.00 AS MONEY)"),
        ("sm", "CAST(2.50 AS SMALLMONEY)"),
        ("d10_2", "CAST(3.00 AS DECIMAL(10,2))"),
        ("d10_6", "CAST(1.000001 AS DECIMAL(10,6))"),
        ("d12_4", "CAST(1.2345 AS DECIMAL(12,4))"),
        ("flt", "CAST(2.5 AS FLOAT)"),
        ("str_num", "'10'"),
        ("str_dec", "'1.5'"),
        ("str_bad", "'abc'"),
        ("null_v", "NULL"),
    ];
    let ops: &[(&str, &str)] = &[
        ("add", "+"),
        ("sub", "-"),
        ("mul", "*"),
        ("div", "/"),
        ("mod", "%"),
        ("eq", "="),
        ("lt", "<"),
    ];

    let mut cases = Vec::new();
    // Deterministic high-signal cross pairs first
    let explicit: &[(&str, &str)] = &[
        ("money_div_dec", "SELECT CAST(10.00 AS MONEY) / CAST(3.0 AS DECIMAL(10,2)), CAST(SQL_VARIANT_PROPERTY(CAST(10.00 AS MONEY) / CAST(3.0 AS DECIMAL(10,2)), 'BaseType') AS VARCHAR(20));"),
        ("dec_div_money", "SELECT CAST(10.00 AS DECIMAL(10,2)) / CAST(3.00 AS MONEY), CAST(SQL_VARIANT_PROPERTY(CAST(10.00 AS DECIMAL(10,2)) / CAST(3.00 AS MONEY), 'BaseType') AS VARCHAR(20));"),
        ("dec_eq_money_scale6", "SELECT CASE WHEN CAST(1.000001 AS DECIMAL(10,6)) = CAST(1.0000 AS MONEY) THEN 1 ELSE 0 END;"),
        ("money_add_dec", "SELECT CAST(1.0000 AS MONEY) + CAST(0.000001 AS DECIMAL(10,6)), CAST(SQL_VARIANT_PROPERTY(CAST(1.0000 AS MONEY) + CAST(0.000001 AS DECIMAL(10,6)), 'BaseType') AS VARCHAR(20));"),
        ("str_add_int", "SELECT '10' + 5;"),
        ("int_add_str", "SELECT 5 + '10';"),
        ("str_mul_int", "SELECT '2.5' * 4;"),
        ("str_bad_add_int", "SELECT 'abc' + 5;"),
        ("dec_mod_dec", "SELECT CAST(10.5 AS DECIMAL(10,2)) % CAST(3.2 AS DECIMAL(10,2));"),
        ("dec_mod_int", "SELECT CAST(10.5 AS DECIMAL(10,2)) % 3;"),
        ("int_mod_dec", "SELECT 10 % CAST(3.2 AS DECIMAL(10,2));"),
        ("money_mod_money", "SELECT CAST(10.50 AS MONEY) % CAST(3.20 AS MONEY);"),
        ("money_mul_money_round", "SELECT CAST(1.2345 AS MONEY) * CAST(1.2345 AS MONEY);"),
        ("money_div_int_round", "SELECT CAST(10.00 AS MONEY) / 3, CAST(2.00 AS MONEY) / 3;"),
        ("money_div_money_round", "SELECT CAST(10.00 AS MONEY) / CAST(3.00 AS MONEY);"),
        ("int_add_bit_type", "SELECT CAST(1 AS INT) + CAST(1 AS BIT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS INT) + CAST(1 AS BIT), 'BaseType') AS VARCHAR(20));"),
        ("tinyint_add_tinyint_type", "SELECT CAST(1 AS TINYINT) + CAST(2 AS TINYINT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS TINYINT) + CAST(2 AS TINYINT), 'BaseType') AS VARCHAR(20));"),
        ("smallint_add_smallint_type", "SELECT CAST(1 AS SMALLINT) + CAST(2 AS SMALLINT), CAST(SQL_VARIANT_PROPERTY(CAST(1 AS SMALLINT) + CAST(2 AS SMALLINT), 'BaseType') AS VARCHAR(20));"),
        ("dec_div_sci", "SELECT CAST(10 AS DECIMAL(10,2)) / 1e2, CAST(SQL_VARIANT_PROPERTY(CAST(10 AS DECIMAL(10,2)) / 1e2, 'BaseType') AS VARCHAR(20));"),
    ];
    for (label, sql) in explicit {
        cases.push(AdvCase {
            category: "MIXED_NUM_PREC",
            label,
            setup: String::new(),
            sql: (*sql).to_string(),
            ordered: true,
            check_err_code: true,
        });
    }

    // Randomized pairs across all numeric/string types and ops
    for _ in 0..80 {
        let (ln, le) = *rng.pick(operands);
        let (rn, re) = *rng.pick(operands);
        let (on, op) = *rng.pick(ops);
        let sql = if matches!(on, "eq" | "lt") {
            format!("SELECT CASE WHEN ({le}) {op} ({re}) THEN 1 ELSE 0 END;")
        } else {
            let expr = format!("({le}) {op} ({re})");
            format!("SELECT {expr}, CAST(SQL_VARIANT_PROPERTY({expr}, 'BaseType') AS VARCHAR(20));")
        };
        let label = Box::leak(format!("{ln}_{on}_{rn}").into_boxed_str());
        cases.push(AdvCase {
            category: "MIXED_NUM_PREC",
            label,
            setup: String::new(),
            sql,
            ordered: true,
            check_err_code: false,
        });
    }
    cases
}

fn gen_overflow_bound_cases() -> Vec<AdvCase> {
    let items: &[(&str, &str)] = &[
        ("tinyint_max_add_1", "SELECT CAST(255 AS TINYINT) + CAST(1 AS TINYINT);"),
        ("tinyint_0_sub_1", "SELECT CAST(0 AS TINYINT) - CAST(1 AS TINYINT);"),
        ("smallint_max_add_1", "SELECT CAST(32767 AS SMALLINT) + CAST(1 AS SMALLINT);"),
        ("smallint_min_sub_1", "SELECT CAST(-32768 AS SMALLINT) - CAST(1 AS SMALLINT);"),
        ("int_max_add_1", "SELECT CAST(2147483647 AS INT) + 1;"),
        ("int_min_sub_1", "SELECT CAST(-2147483648 AS INT) - 1;"),
        ("int_max_mul_2", "SELECT CAST(2000000000 AS INT) * 2;"),
        ("int_min_negate", "SELECT -CAST(-2147483648 AS INT);"),
        ("bigint_max_add_1", "SELECT CAST(9223372036854775807 AS BIGINT) + 1;"),
        ("bigint_min_sub_1", "SELECT CAST(-9223372036854775808 AS BIGINT) - 1;"),
        ("dec_30_0_eq_20_20", "SELECT CASE WHEN CAST(123456789012345678901234567890 AS DECIMAL(30,0)) = CAST(0.12345678901234567890 AS DECIMAL(20,20)) THEN 1 ELSE 0 END;"),
        ("dec_25_0_gt_15_15", "SELECT CASE WHEN CAST(1234567890123456789012345 AS DECIMAL(25,0)) > CAST(0.123456789012345 AS DECIMAL(15,15)) THEN 1 ELSE 0 END;"),
        ("dec_38_0_eq_38_0_diff1", "SELECT CASE WHEN CAST(99999999999999999999999999999999999999 AS DECIMAL(38,0)) = CAST(99999999999999999999999999999999999998 AS DECIMAL(38,0)) THEN 1 ELSE 0 END;"),
        ("dec_20_0_eq_bigint_diff1", "SELECT CASE WHEN CAST(12345678901234567890 AS DECIMAL(20,0)) = CAST(12345678901234567891 AS DECIMAL(20,0)) THEN 1 ELSE 0 END;"),
        ("dec_div_zero_arith_off", "SET ARITHABORT OFF; SET ANSI_WARNINGS OFF; DECLARE @r DECIMAL(10,2) = CAST(10 AS DECIMAL(10,2)) / CAST(0 AS DECIMAL(10,2)); SET ARITHABORT ON; SET ANSI_WARNINGS ON; SELECT @r;"),
        ("int_div_zero", "SELECT CAST(1 AS INT) / CAST(0 AS INT);"),
        ("int_min_div_neg1", "SELECT CAST(-2147483648 AS INT) / -1;"),
        ("money_add_overflow", "SELECT CAST(922337203685477.5807 AS MONEY) + CAST(0.0001 AS MONEY);"),
        ("smallmoney_overflow", "SELECT CAST(214748.3647 AS SMALLMONEY) + CAST(0.0001 AS SMALLMONEY);"),
        ("float_eq_dec_prec", "SELECT CASE WHEN CAST(1.0 AS FLOAT) = CAST(1.00000000000000000001 AS DECIMAL(22,20)) THEN 1 ELSE 0 END;"),
    ];
    items
        .iter()
        .map(|(label, sql)| AdvCase {
            category: "OVERFLOW_BOUND",
            label,
            setup: String::new(),
            sql: (*sql).to_string(),
            ordered: true,
            check_err_code: true,
        })
        .collect()
}

fn gen_agg_types_cases() -> Vec<AdvCase> {
    let items: &[(&str, &str, &str, bool)] = &[
        ("sum_int_basetype", "CREATE TABLE dbo.A (V INT);", "INSERT INTO dbo.A VALUES (1), (2), (3); SELECT SUM(V), CAST(SQL_VARIANT_PROPERTY(SUM(V), 'BaseType') AS VARCHAR(20)) FROM dbo.A;", true),
        ("sum_tinyint_basetype", "CREATE TABLE dbo.A (V TINYINT);", "INSERT INTO dbo.A VALUES (10), (20); SELECT SUM(V), CAST(SQL_VARIANT_PROPERTY(SUM(V), 'BaseType') AS VARCHAR(20)) FROM dbo.A;", true),
        ("sum_smallint_basetype", "CREATE TABLE dbo.A (V SMALLINT);", "INSERT INTO dbo.A VALUES (10), (20); SELECT SUM(V), CAST(SQL_VARIANT_PROPERTY(SUM(V), 'BaseType') AS VARCHAR(20)) FROM dbo.A;", true),
        ("sum_bigint_basetype", "CREATE TABLE dbo.A (V BIGINT);", "INSERT INTO dbo.A VALUES (10), (20); SELECT SUM(V), CAST(SQL_VARIANT_PROPERTY(SUM(V), 'BaseType') AS VARCHAR(20)) FROM dbo.A;", true),
        ("sum_int_overflow", "CREATE TABLE dbo.A (V INT);", "INSERT INTO dbo.A VALUES (2000000000), (2000000000); SELECT SUM(V) FROM dbo.A;", true),
        ("avg_tinyint_basetype", "CREATE TABLE dbo.A (V TINYINT);", "INSERT INTO dbo.A VALUES (1), (2); SELECT AVG(V), CAST(SQL_VARIANT_PROPERTY(AVG(V), 'BaseType') AS VARCHAR(20)) FROM dbo.A;", true),
        ("avg_smallint_basetype", "CREATE TABLE dbo.A (V SMALLINT);", "INSERT INTO dbo.A VALUES (1), (2); SELECT AVG(V), CAST(SQL_VARIANT_PROPERTY(AVG(V), 'BaseType') AS VARCHAR(20)) FROM dbo.A;", true),
        ("avg_int_basetype", "CREATE TABLE dbo.A (V INT);", "INSERT INTO dbo.A VALUES (1), (2); SELECT AVG(V), CAST(SQL_VARIANT_PROPERTY(AVG(V), 'BaseType') AS VARCHAR(20)) FROM dbo.A;", true),
        ("avg_bigint_basetype", "CREATE TABLE dbo.A (V BIGINT);", "INSERT INTO dbo.A VALUES (1), (2); SELECT AVG(V), CAST(SQL_VARIANT_PROPERTY(AVG(V), 'BaseType') AS VARCHAR(20)) FROM dbo.A;", true),
        ("avg_dec_12_8", "CREATE TABLE dbo.A (V DECIMAL(12,8));", "INSERT INTO dbo.A VALUES (1.12345678), (2.12345678); SELECT AVG(V), CAST(SQL_VARIANT_PROPERTY(AVG(V), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(AVG(V), 'Scale') AS INT) FROM dbo.A;", true),
        ("avg_dec_35_2", "CREATE TABLE dbo.A (V DECIMAL(35,2));", "INSERT INTO dbo.A VALUES (1.00), (2.00); SELECT AVG(V), CAST(SQL_VARIANT_PROPERTY(AVG(V), 'Precision') AS INT), CAST(SQL_VARIANT_PROPERTY(AVG(V), 'Scale') AS INT) FROM dbo.A;", true),
        ("avg_dec_35_2_repeating", "CREATE TABLE dbo.A (V DECIMAL(35,2));", "INSERT INTO dbo.A VALUES (1.00), (1.00), (2.00); SELECT AVG(V) FROM dbo.A;", true),
        ("sum_dec_overflow", "CREATE TABLE dbo.A (V DECIMAL(38,0));", "INSERT INTO dbo.A VALUES (99999999999999999999999999999999999999), (1); SELECT SUM(V) FROM dbo.A;", true),
        ("sum_dec_mixed_union", "", "SELECT SUM(V) FROM (SELECT CAST(1.5 AS DECIMAL(10,1)) AS V UNION ALL SELECT CAST(2.255 AS DECIMAL(10,3))) t;", true),
        ("sum_dec_mixed_huge", "", "SELECT SUM(V) FROM (SELECT CAST(123456789012345678901234567890 AS DECIMAL(30,0)) AS V UNION ALL SELECT CAST(0.12345678901234567890 AS DECIMAL(20,20))) t;", true),
        ("sum_money_basetype", "CREATE TABLE dbo.A (V MONEY);", "INSERT INTO dbo.A VALUES (1.25), (2.75); SELECT SUM(V), AVG(V), CAST(SQL_VARIANT_PROPERTY(SUM(V), 'BaseType') AS VARCHAR(20)) FROM dbo.A;", true),
        ("agg_empty_table", "CREATE TABLE dbo.A (V INT);", "SELECT COUNT(*), COUNT(V), SUM(V), AVG(V), MIN(V), MAX(V) FROM dbo.A;", true),
        ("agg_all_null", "CREATE TABLE dbo.A (V INT NULL);", "INSERT INTO dbo.A VALUES (NULL), (NULL); SELECT COUNT(*), COUNT(V), SUM(V), AVG(V), MIN(V), MAX(V) FROM dbo.A;", true),
        ("agg_distinct_nulls", "CREATE TABLE dbo.A (V INT NULL);", "INSERT INTO dbo.A VALUES (1), (1), (2), (NULL); SELECT COUNT(DISTINCT V), SUM(DISTINCT V), AVG(DISTINCT V) FROM dbo.A;", true),
        ("sum_bit_err", "CREATE TABLE dbo.A (V BIT);", "INSERT INTO dbo.A VALUES (1), (0); SELECT SUM(V) FROM dbo.A;", true),
    ];
    items
        .iter()
        .map(|(label, setup, sql, ordered)| AdvCase {
            category: "AGG_TYPES",
            label,
            setup: (*setup).to_string(),
            sql: (*sql).to_string(),
            ordered: *ordered,
            check_err_code: true,
        })
        .collect()
}

fn gen_set_ops_nulls_cases() -> Vec<AdvCase> {
    let items: &[(&str, &str, &str, bool)] = &[
        ("union_int_float", "", "SELECT 1 AS V UNION SELECT 1.0;", false),
        ("union_int_dec", "", "SELECT 1 AS V UNION SELECT CAST(1.00 AS DECIMAL(10,2));", false),
        ("union_dec_scales", "", "SELECT CAST(1.2 AS DECIMAL(10,1)) AS V UNION ALL SELECT CAST(1.2345 AS DECIMAL(12,4));", true),
        ("union_null_dedup", "", "SELECT NULL AS V UNION SELECT NULL;", false),
        ("union_trailing_space", "", "SELECT 'abc' AS V UNION SELECT 'abc   ';", false),
        ("union_case_insensitive", "", "SELECT 'AbC' AS V UNION SELECT 'abc';", false),
        ("intersect_mixed_num", "", "SELECT 1 AS V INTERSECT SELECT 1.0;", false),
        ("except_mixed_num", "", "SELECT 1 AS V UNION ALL SELECT 2 EXCEPT SELECT 1.0;", false),
        ("except_duplicates_null", "", "SELECT V FROM (VALUES (1),(1),(2),(NULL),(NULL)) t(V) EXCEPT SELECT V FROM (VALUES (1),(NULL)) s(V);", false),
        ("intersect_duplicates", "", "SELECT V FROM (VALUES (1),(1),(2),(NULL)) t(V) INTERSECT SELECT V FROM (VALUES (1),(1),(1),(NULL),(NULL)) s(V);", false),
        ("not_in_with_null", "CREATE TABLE dbo.L (Id INT NULL); CREATE TABLE dbo.R (Id INT NULL);", "INSERT INTO dbo.L VALUES (1),(2),(NULL); INSERT INTO dbo.R VALUES (1),(NULL); SELECT Id FROM dbo.L WHERE Id NOT IN (SELECT Id FROM dbo.R);", false),
        ("not_in_empty", "CREATE TABLE dbo.L (Id INT NULL); CREATE TABLE dbo.R (Id INT NULL);", "INSERT INTO dbo.L VALUES (1),(2),(NULL); SELECT Id FROM dbo.L WHERE Id NOT IN (SELECT Id FROM dbo.R) ORDER BY Id;", true),
        ("all_empty_subq", "CREATE TABLE dbo.L (Id INT NULL); CREATE TABLE dbo.R (Id INT NULL);", "INSERT INTO dbo.L VALUES (1),(NULL); SELECT Id FROM dbo.L WHERE Id > ALL (SELECT Id FROM dbo.R) ORDER BY Id;", true),
        ("any_empty_subq", "CREATE TABLE dbo.L (Id INT NULL); CREATE TABLE dbo.R (Id INT NULL);", "INSERT INTO dbo.L VALUES (1),(NULL); SELECT Id FROM dbo.L WHERE Id > ANY (SELECT Id FROM dbo.R);", false),
        ("all_with_null", "CREATE TABLE dbo.L (Id INT NULL); CREATE TABLE dbo.R (Id INT NULL);", "INSERT INTO dbo.L VALUES (10); INSERT INTO dbo.R VALUES (1),(NULL); SELECT Id FROM dbo.L WHERE Id > ALL (SELECT Id FROM dbo.R);", false),
        ("some_with_null", "CREATE TABLE dbo.L (Id INT NULL); CREATE TABLE dbo.R (Id INT NULL);", "INSERT INTO dbo.L VALUES (10); INSERT INTO dbo.R VALUES (1),(NULL); SELECT Id FROM dbo.L WHERE Id > SOME (SELECT Id FROM dbo.R);", false),
        ("exists_top_0", "CREATE TABLE dbo.L (Id INT);", "INSERT INTO dbo.L VALUES (1); SELECT CASE WHEN EXISTS (SELECT TOP 0 * FROM dbo.L) THEN 1 ELSE 0 END;", true),
        ("left_join_on_vs_where", "CREATE TABLE dbo.L (Id INT, K INT); CREATE TABLE dbo.R (K INT, Flag INT);", "INSERT INTO dbo.L VALUES (1,1),(2,2); INSERT INTO dbo.R VALUES (1,0),(2,1); SELECT l.Id, r.Flag FROM dbo.L l LEFT JOIN dbo.R r ON l.K = r.K AND r.Flag = 1 ORDER BY l.Id;", true),
        ("full_join_null_keys", "CREATE TABLE dbo.L (Id INT, K INT NULL); CREATE TABLE dbo.R (Id INT, K INT NULL);", "INSERT INTO dbo.L VALUES (1,1),(2,NULL); INSERT INTO dbo.R VALUES (10,1),(20,NULL); SELECT l.Id, r.Id FROM dbo.L l FULL OUTER JOIN dbo.R r ON l.K = r.K ORDER BY COALESCE(l.Id, 99), COALESCE(r.Id, 99);", true),
    ];
    items
        .iter()
        .map(|(label, setup, sql, ordered)| AdvCase {
            category: "SET_OPS_NULLS",
            label,
            setup: (*setup).to_string(),
            sql: (*sql).to_string(),
            ordered: *ordered,
            check_err_code: true,
        })
        .collect()
}

fn gen_window_adv_cases() -> Vec<AdvCase> {
    let setup = "CREATE TABLE dbo.W (Id INT PRIMARY KEY, Grp INT, Val INT NULL);
        INSERT INTO dbo.W VALUES (1, 1, 10), (2, 1, 10), (3, 1, 20), (4, 1, 30), (5, 2, NULL), (6, 2, 5), (7, 2, 5);";
    let items: &[(&str, &str)] = &[
        ("range_vs_rows_ties", "SELECT Id, SUM(Val) OVER (PARTITION BY Grp ORDER BY Val ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW), SUM(Val) OVER (PARTITION BY Grp ORDER BY Val RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) FROM dbo.W ORDER BY Id;"),
        ("first_last_default_frame", "SELECT Id, FIRST_VALUE(Val) OVER (PARTITION BY Grp ORDER BY Id), LAST_VALUE(Val) OVER (PARTITION BY Grp ORDER BY Id) FROM dbo.W ORDER BY Id;"),
        ("last_value_unbounded_following", "SELECT Id, LAST_VALUE(Val) OVER (PARTITION BY Grp ORDER BY Id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM dbo.W ORDER BY Id;"),
        ("lag_lead_default_null_zero", "SELECT Id, LAG(Val, 0, -1) OVER (PARTITION BY Grp ORDER BY Id), LEAD(Val, 1, -9) OVER (PARTITION BY Grp ORDER BY Id), LAG(Val, 2) OVER (PARTITION BY Grp ORDER BY Id) FROM dbo.W ORDER BY Id;"),
        ("lag_negative_offset", "SELECT Id, LAG(Val, -1, -1) OVER (PARTITION BY Grp ORDER BY Id) FROM dbo.W ORDER BY Id;"),
        ("ntile_gt_rows", "SELECT Id, NTILE(10) OVER (PARTITION BY Grp ORDER BY Id) FROM dbo.W ORDER BY Id;"),
        ("percent_rank_cume_dist_ties", "SELECT Id, ROUND(CAST(PERCENT_RANK() OVER (PARTITION BY Grp ORDER BY Val) AS FLOAT), 6), ROUND(CAST(CUME_DIST() OVER (PARTITION BY Grp ORDER BY Val) AS FLOAT), 6) FROM dbo.W ORDER BY Id;"),
        ("rank_dense_row_ties", "SELECT Id, ROW_NUMBER() OVER (PARTITION BY Grp ORDER BY Val, Id), RANK() OVER (PARTITION BY Grp ORDER BY Val), DENSE_RANK() OVER (PARTITION BY Grp ORDER BY Val) FROM dbo.W ORDER BY Id;"),
        ("sum_over_empty_order", "SELECT Id, SUM(Val) OVER (PARTITION BY Grp), COUNT(Val) OVER (PARTITION BY Grp), COUNT(*) OVER (PARTITION BY Grp) FROM dbo.W ORDER BY Id;"),
        ("rows_preceding_following", "SELECT Id, SUM(Val) OVER (PARTITION BY Grp ORDER BY Id ROWS BETWEEN 2 PRECEDING AND 1 PRECEDING), SUM(Val) OVER (PARTITION BY Grp ORDER BY Id ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING) FROM dbo.W ORDER BY Id;"),
        ("window_count_distinct_err", "SELECT COUNT(DISTINCT Val) OVER (PARTITION BY Grp) FROM dbo.W;"),
        ("window_in_where_err", "SELECT Id FROM dbo.W WHERE ROW_NUMBER() OVER (ORDER BY Id) = 1;"),
    ];
    items
        .iter()
        .map(|(label, sql)| AdvCase {
            category: "WINDOW_ADV",
            label,
            setup: setup.to_string(),
            sql: (*sql).to_string(),
            ordered: true,
            check_err_code: true,
        })
        .collect()
}

fn gen_datetime_str_cases() -> Vec<AdvCase> {
    let items: &[(&str, &str, &str)] = &[
        ("datediff_year_boundary", "", "SELECT DATEDIFF(YEAR, '2026-12-31 23:59:59', '2027-01-01 00:00:00'), DATEDIFF(QUARTER, '2026-12-31', '2027-01-01'), DATEDIFF(MONTH, '2026-12-31', '2027-01-01'), DATEDIFF(DAY, '2026-12-31 23:59:59', '2027-01-01 00:00:00');"),
        ("datediff_week_boundary", "", "SELECT DATEDIFF(WEEK, '2026-12-26', '2026-12-27'), DATEDIFF(HOUR, '2026-12-31 23:59:59', '2027-01-01 00:00:00'), DATEDIFF(MINUTE, '2026-12-31 23:59:59', '2027-01-01 00:00:00'), DATEDIFF(SECOND, '2026-12-31 23:59:59', '2027-01-01 00:00:00');"),
        ("datediff_negative", "", "SELECT DATEDIFF(DAY, '2027-01-05', '2027-01-01'), DATEDIFF(MONTH, '2027-03-01', '2027-01-31');"),
        ("dateadd_leap_clamp", "", "SELECT DATEADD(YEAR, 1, CAST('2024-02-29' AS DATE)), DATEADD(MONTH, 1, CAST('2026-01-31' AS DATE)), DATEADD(MONTH, -1, CAST('2026-03-31' AS DATE));"),
        ("eomonth_offsets", "", "SELECT EOMONTH('2024-02-01'), EOMONTH('2025-02-01'), EOMONTH('2026-01-15', 1), EOMONTH('2026-01-15', -1);"),
        ("datetime_999_round", "", "SELECT CAST('2026-12-31 23:59:59.999' AS DATETIME), CAST('2026-12-31 23:59:59.997' AS DATETIME);"),
        ("datepart_datefirst", "", "SET DATEFIRST 1; DECLARE @d1 INT = DATEPART(WEEKDAY, '2026-12-21'); SET DATEFIRST 7; DECLARE @d7 INT = DATEPART(WEEKDAY, '2026-12-21'); SELECT @d1, @d7;"),
        ("datetime_add_int", "", "SELECT CAST('2026-01-01' AS DATETIME) + 1, CAST('2026-01-10' AS DATETIME) - 3;"),
        ("datetime_minus_datetime", "", "SELECT CAST(CAST('2026-01-10' AS DATETIME) - CAST('2026-01-01' AS DATETIME) AS FLOAT);"),
        ("trailing_spaces_eq", "", "SELECT CASE WHEN 'abc' = 'abc   ' THEN 1 ELSE 0 END, CASE WHEN 'abc' <> 'abc  ' THEN 1 ELSE 0 END, CASE WHEN '' = '   ' THEN 1 ELSE 0 END;"),
        ("len_vs_datalength", "", "SELECT LEN('abc   '), DATALENGTH('abc   '), LEN(N'abc   '), DATALENGTH(N'abc   '), LEN('   '), DATALENGTH('');"),
        ("char_padding", "CREATE TABLE dbo.S (C CHAR(5), V VARCHAR(5)); INSERT INTO dbo.S VALUES ('ab', 'ab');", "SELECT LEN(C), DATALENGTH(C), LEN(V), DATALENGTH(V), CASE WHEN C = V THEN 1 ELSE 0 END FROM dbo.S;"),
        ("concat_vs_plus", "", "SELECT CONCAT('a', NULL, 'b', 1), CONCAT(NULL, NULL), 'a' + NULL + 'b';"),
        ("string_agg_null_order", "CREATE TABLE dbo.SA (Id INT, Txt VARCHAR(20) NULL); INSERT INTO dbo.SA VALUES (3,'c'),(1,'a'),(2,NULL),(4,'b');", "SELECT STRING_AGG(Txt, ',') WITHIN GROUP (ORDER BY Id) FROM dbo.SA;"),
        ("like_trailing_space", "", "SELECT CASE WHEN 'abc' LIKE 'abc ' THEN 1 ELSE 0 END, CASE WHEN 'abc ' LIKE 'abc' THEN 1 ELSE 0 END;"),
        ("substring_bounds", "", "SELECT SUBSTRING('abcdef', 0, 2), SUBSTRING('abcdef', -1, 4), SUBSTRING('abcdef', 10, 2), LEFT('abc', 0), RIGHT('abc', 0);"),
        ("replicate_stuff_reverse", "", "SELECT REPLICATE('ab', 0), REPLICATE('ab', -1), STUFF('abcdef', 2, 0, 'X'), STUFF('abcdef', 10, 2, 'X'), REVERSE(NULL);"),
        ("replace_empty", "", "SELECT REPLACE('abc', '', 'X'), REPLACE('abc', 'b', ''), REPLACE('AbC', 'abc', 'Z');"),
    ];
    items
        .iter()
        .map(|(label, setup, sql)| AdvCase {
            category: "DATETIME_STR",
            label,
            setup: (*setup).to_string(),
            sql: (*sql).to_string(),
            ordered: true,
            check_err_code: true,
        })
        .collect()
}

#[tokio::test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
async fn adversarial_fuzz_v2_differential() {
    let seed: u64 = std::env::var("SQLSERVER_FUZZ_SEED")
        .ok()
        .and_then(|s| u64::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok())
        .unwrap_or(0xAD7E_2026_0001);
    let report_only = std::env::var("SQLSERVER_FUZZ_REPORT_ONLY")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);

    let mut rng = Rng::new(seed);
    let mut cases = Vec::new();
    cases.extend(gen_mixed_num_prec_cases(&mut rng));
    cases.extend(gen_overflow_bound_cases());
    cases.extend(gen_agg_types_cases());
    cases.extend(gen_set_ops_nulls_cases());
    cases.extend(gen_window_adv_cases());
    cases.extend(gen_datetime_str_cases());

    let cfg = LiveSqlServerConfig::from_env();
    let mut client = connect_sqlserver(&cfg).await.expect("connect to SQL Server");
    let db_name = format!("TSQL_Lite_AdvV2_{}", std::process::id());
    run_sqlserver_batch_detailed(
        &mut client,
        &format!(
            "IF DB_ID('{db_name}') IS NOT NULL BEGIN ALTER DATABASE [{db_name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db_name}]; END; CREATE DATABASE [{db_name}];"
        ),
    )
    .await
    .expect("create scratch db");

    let mut cat_stats: BTreeMap<&'static str, (usize, usize)> = BTreeMap::new();
    let mut sig_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut first_repro: BTreeMap<String, String> = BTreeMap::new();
    let mut total_pass = 0usize;
    let mut total_fail = 0usize;

    for c in &cases {
        let engine = Engine::new();
        let cleanup = format!(
            "USE [{db_name}];\nIF OBJECT_ID('dbo.A','U') IS NOT NULL DROP TABLE dbo.A;\nIF OBJECT_ID('dbo.L','U') IS NOT NULL DROP TABLE dbo.L;\nIF OBJECT_ID('dbo.R','U') IS NOT NULL DROP TABLE dbo.R;\nIF OBJECT_ID('dbo.W','U') IS NOT NULL DROP TABLE dbo.W;\nIF OBJECT_ID('dbo.S','U') IS NOT NULL DROP TABLE dbo.S;\nIF OBJECT_ID('dbo.SA','U') IS NOT NULL DROP TABLE dbo.SA;\n{}",
            c.setup
        );
        run_sqlserver_batch_detailed(&mut client, &cleanup)
            .await
            .expect("ss setup");
        if !c.setup.is_empty() {
            let _ = run_tsql_lite_batch_detailed(&engine, &c.setup);
        }
        let ss = run_sqlserver_batch_detailed(&mut client, &format!("USE [{db_name}];\n{}", c.sql)).await;
        let tl_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_tsql_lite_batch_detailed(&engine, &c.sql)
        }));
        let tl = match tl_res {
            Ok(r) => r,
            Err(payload) => {
                let msg = payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "panic".to_string());
                let entry = cat_stats.entry(c.category).or_insert((0, 0));
                entry.1 += 1;
                total_fail += 1;
                let sig = format!("{}:{}:PANIC", c.category, c.label);
                *sig_counts.entry(sig.clone()).or_insert(0) += 1;
                first_repro.entry(sig).or_insert_with(|| {
                    format!("-- SQL\n{}\nPANIC={msg}", c.sql)
                });
                continue;
            }
        };

        let failure: Option<(&str, String)> = match (&ss, &tl) {
            (Ok(sr), Ok(tr)) => {
                if exact_rows_equal(sr, tr, c.ordered) {
                    None
                } else {
                    Some(("VALUE", format!("SS={sr:?}\nTL={tr:?}")))
                }
            }
            (Err(se), Err(te)) => {
                if !c.check_err_code || se.code == te.code {
                    None
                } else {
                    Some(("ERR_CODE", format!("SS={se:?}\nTL={te:?}")))
                }
            }
            (Ok(sr), Err(te)) => Some(("SS_OK_TL_ERR", format!("SS={sr:?}\nTL={te:?}"))),
            (Err(se), Ok(tr)) => Some(("SS_ERR_TL_OK", format!("SS={se:?}\nTL={tr:?}"))),
        };

        let entry = cat_stats.entry(c.category).or_insert((0, 0));
        if let Some((kind, detail)) = failure {
            entry.1 += 1;
            total_fail += 1;
            let sig = format!("{}:{}:{kind}", c.category, c.label);
            *sig_counts.entry(sig.clone()).or_insert(0) += 1;
            first_repro.entry(sig).or_insert_with(|| {
                let setup_disp = if c.setup.is_empty() {
                    String::new()
                } else {
                    format!("-- SETUP\n{}\n", c.setup)
                };
                format!("{setup_disp}-- SQL\n{}\n{detail}", c.sql)
            });
        } else {
            entry.0 += 1;
            total_pass += 1;
        }
    }

    let _ = run_sqlserver_batch_detailed(
        &mut client,
        &format!("USE master; ALTER DATABASE [{db_name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db_name}];"),
    )
    .await;

    println!(
        "\n=== ADVERSARIAL FUZZ V2 (seed=0x{seed:x}, cases={}, unique_sigs={}) ===",
        cases.len(),
        sig_counts.len()
    );
    println!("TOTAL: pass={total_pass}, fail={total_fail}");
    for (cat, (p, f)) in &cat_stats {
        println!("  {cat:<16} pass={p:>3}, fail={f:>3}");
    }
    if !sig_counts.is_empty() {
        println!("\n=== FAILURE SIGNATURES ({}) ===", sig_counts.len());
        for (sig, cnt) in &sig_counts {
            println!("  {sig:<54} x{cnt}");
        }
        println!("\n=== REPROS ===");
        for (sig, repro) in &first_repro {
            println!("\n--- {sig} ---\n{repro}");
        }
    }
    let _ = BatchError {
        code: None,
        message: String::new(),
    };
    if !report_only {
        assert_eq!(total_fail, 0, "{total_fail}/{} adversarial v2 cases failed", cases.len());
    }
}

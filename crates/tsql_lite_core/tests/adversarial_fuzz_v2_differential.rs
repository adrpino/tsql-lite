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
use tsql_lite_core::storage::btree_index::IndexKey;
use tsql_lite_core::storage::BTreeIndex;
use tsql_lite_core::types::Value;
use tsql_lite_core::{Database, Engine, PersistentDatabase, SessionManager};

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

// ── BTreeIndex / PersistentDatabase regression & live differential suite ──

struct IndexDiffCase {
    label: &'static str,
    sql: &'static str,
    ordered: bool,
    expect_err: bool,
}

const INDEX_SETUP_SQL: &str = "
CREATE TABLE dbo.bt_str (id INT NOT NULL, name VARCHAR(50) NULL);
CREATE INDEX ix_bt_str_name ON dbo.bt_str (name);
INSERT INTO dbo.bt_str VALUES (1, 'Alice'), (2, 'bob'), (3, 'Charlie '), (4, NULL), (5, 'alpha');

CREATE TABLE dbo.bt_nstr (id INT NOT NULL, name NVARCHAR(50) NULL);
CREATE INDEX ix_bt_nstr_name ON dbo.bt_nstr (name);
INSERT INTO dbo.bt_nstr VALUES (1, N'Delta'), (2, N'echo'), (3, N'Foxtrot  '), (4, NULL);

CREATE TABLE dbo.bt_flt (id INT NOT NULL, score FLOAT NULL);
CREATE INDEX ix_bt_flt_score ON dbo.bt_flt (score);
INSERT INTO dbo.bt_flt VALUES (1, -10.5), (2, -2.5), (3, 0.0), (4, 1.25), (5, 10.5), (6, NULL);

CREATE TABLE dbo.bt_dec (id INT NOT NULL, price DECIMAL(12, 4) NULL);
CREATE INDEX ix_bt_dec_price ON dbo.bt_dec (price);
INSERT INTO dbo.bt_dec VALUES (1, -3.25), (2, 1.0), (3, 2.50), (4, 10.5000), (5, 100.0), (6, NULL);

CREATE TABLE dbo.bt_int (id INT NOT NULL, k INT NULL);
CREATE INDEX ix_bt_int_k ON dbo.bt_int (k);
INSERT INTO dbo.bt_int VALUES (1, 1), (2, 2), (3, 2), (4, 3), (5, NULL);

CREATE TABLE dbo.bt_mny (id INT NOT NULL, amt MONEY NULL);
CREATE INDEX ix_bt_mny_amt ON dbo.bt_mny (amt);
INSERT INTO dbo.bt_mny VALUES (1, -5.00), (2, 2.50), (3, 12.75), (4, NULL);

CREATE TABLE dbo.bt_uniq_str (id INT NOT NULL, code VARCHAR(32) NOT NULL);
CREATE UNIQUE INDEX ux_bt_uniq_str ON dbo.bt_uniq_str (code);
INSERT INTO dbo.bt_uniq_str VALUES (1, 'Alice');

CREATE TABLE dbo.bt_uniq_dec (id INT NOT NULL, val DECIMAL(10, 2) NOT NULL);
CREATE UNIQUE INDEX ux_bt_uniq_dec ON dbo.bt_uniq_dec (val);
INSERT INTO dbo.bt_uniq_dec VALUES (1, 1.50);
";

const INDEX_DIFF_CASES: &[IndexDiffCase] = &[
    IndexDiffCase {
        label: "varchar_eq_lowercase",
        sql: "SELECT id FROM dbo.bt_str WHERE name = 'alice' ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "varchar_eq_trailing_spaces",
        sql: "SELECT id FROM dbo.bt_str WHERE name = 'Alice   ' ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "varchar_eq_stored_trailing_space",
        sql: "SELECT id FROM dbo.bt_str WHERE name = 'charlie' ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "varchar_lte_range_excludes_null",
        sql: "SELECT id FROM dbo.bt_str WHERE name <= 'bob' ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "varchar_gt_range",
        sql: "SELECT id FROM dbo.bt_str WHERE name > 'bob' ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "nvarchar_eq_case_and_spaces",
        sql: "SELECT id FROM dbo.bt_nstr WHERE name = N'foxtrot' ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "nvarchar_eq_uppercase_spaces",
        sql: "SELECT id FROM dbo.bt_nstr WHERE name = N'ECHO  ' ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "float_eq_zero",
        sql: "SELECT id FROM dbo.bt_flt WHERE score = -0.0 ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "float_lte_zero_excludes_null",
        sql: "SELECT id FROM dbo.bt_flt WHERE score <= 0.0 ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "float_lt_positive",
        sql: "SELECT id FROM dbo.bt_flt WHERE score < 1.25 ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "float_gt_negative",
        sql: "SELECT id FROM dbo.bt_flt WHERE score > -5.0 ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "float_gte_negative",
        sql: "SELECT id FROM dbo.bt_flt WHERE score >= -2.5 ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "decimal_eq_different_scale",
        sql: "SELECT id FROM dbo.bt_dec WHERE price = 1.00 ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "decimal_lte_boundary",
        sql: "SELECT id FROM dbo.bt_dec WHERE price <= 10.5 ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "decimal_gt_boundary",
        sql: "SELECT id FROM dbo.bt_dec WHERE price > 2.5 ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "int_lte_boundary_duplicates",
        sql: "SELECT id FROM dbo.bt_int WHERE k <= 2 ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "int_lt_boundary_excludes_null",
        sql: "SELECT id FROM dbo.bt_int WHERE k < 2 ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "money_eq_and_lte",
        sql: "SELECT id FROM dbo.bt_mny WHERE amt <= 2.50 ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    IndexDiffCase {
        label: "unique_varchar_rejects_case_dup",
        sql: "INSERT INTO dbo.bt_uniq_str VALUES (2, 'alice');",
        ordered: true,
        expect_err: true,
    },
    IndexDiffCase {
        label: "unique_varchar_rejects_trailing_space_dup",
        sql: "INSERT INTO dbo.bt_uniq_str VALUES (3, 'Alice   ');",
        ordered: true,
        expect_err: true,
    },
    IndexDiffCase {
        label: "unique_decimal_rejects_equal_numeric",
        sql: "INSERT INTO dbo.bt_uniq_dec VALUES (2, 1.5);",
        ordered: true,
        expect_err: true,
    },
];

fn run_persistent_batch(
    db: &PersistentDatabase,
    sid: tsql_lite_core::SessionId,
    sql: &str,
) -> Result<Vec<Vec<DiffValue>>, BatchError> {
    match db.execute_session_batch_sql(sid, sql) {
        Ok(Some(res)) => Ok(res
            .rows
            .into_iter()
            .map(|r| r.iter().map(DiffValue::from_tsql_lite).collect())
            .collect()),
        Ok(None) => Ok(Vec::new()),
        Err(e) => Err(BatchError {
            code: None,
            message: e.to_string(),
        }),
    }
}

#[test]
fn btree_index_persistent_db_collation_float_decimal_range_and_unique() {
    let mut int_idx = BTreeIndex::new(vec![0], false, false);
    for (row_i, v) in [1, 2, 3].into_iter().enumerate() {
        int_idx
            .insert_key(row_i, IndexKey::new(vec![Value::Int(v)]))
            .unwrap();
    }
    let got_lte: Vec<i32> = int_idx
        .seek_range(None, Some(&Value::Int(2)))
        .into_iter()
        .filter_map(|(k, _)| match k.as_values().first() {
            Some(Value::Int(v)) => Some(*v),
            _ => None,
        })
        .collect();
    assert_eq!(got_lte, vec![1, 2], "seek_range upper bound must be inclusive");

    let got_eq: Vec<i32> = int_idx
        .seek_range(Some(&Value::Int(2)), Some(&Value::Int(2)))
        .into_iter()
        .filter_map(|(k, _)| match k.as_values().first() {
            Some(Value::Int(v)) => Some(*v),
            _ => None,
        })
        .collect();
    assert_eq!(got_eq, vec![2], "seek_range(lo == hi) must include matching key");

    let mut comp = BTreeIndex::new(vec![0, 1], true, true);
    for a in 0..5i32 {
        for b in 0..3i32 {
            comp.insert_key(
                (a * 3 + b) as usize,
                IndexKey::new(vec![Value::Int(a), Value::Int(b)]),
            )
            .unwrap();
        }
    }
    let got_comp: Vec<(i32, i32)> = comp
        .seek_range(Some(&Value::Int(1)), Some(&Value::Int(2)))
        .into_iter()
        .map(|(k, _)| match k.as_values() {
            [Value::Int(a), Value::Int(b)] => (*a, *b),
            other => panic!("unexpected key {other:?}"),
        })
        .collect();
    assert_eq!(
        got_comp,
        vec![(1, 0), (1, 1), (1, 2), (2, 0), (2, 1), (2, 2)]
    );

    let mut flt = BTreeIndex::new(vec![0], true, false);
    for (i, v) in [10.5f64, -10.5, 0.0, -2.5, 1.25].into_iter().enumerate() {
        flt.insert_key(i, IndexKey::new(vec![Value::Float(v.to_bits())]))
            .unwrap();
    }
    assert!(flt.seek(&Value::Float((-0.0f64).to_bits())).is_some());
    let got_flt: Vec<f64> = flt
        .seek_range(
            Some(&Value::Float((-10.5f64).to_bits())),
            Some(&Value::Float(0.0f64.to_bits())),
        )
        .into_iter()
        .filter_map(|(k, _)| match k.as_values().first() {
            Some(Value::Float(bits)) => Some(f64::from_bits(*bits)),
            _ => None,
        })
        .collect();
    assert_eq!(got_flt, vec![-10.5, -2.5, 0.0]);

    let mut dec = BTreeIndex::new(vec![0], true, false);
    dec.insert_key(0, IndexKey::new(vec![Value::Decimal(250, 2)]))
        .unwrap();
    dec.insert_key(1, IndexKey::new(vec![Value::Decimal(105, 1)]))
        .unwrap();
    assert!(dec
        .insert_key(2, IndexKey::new(vec![Value::Decimal(25, 1)]))
        .is_err());
    assert_eq!(dec.seek(&Value::Decimal(25000, 4)).cloned(), Some(vec![0]));
    let got_dec: Vec<String> = dec
        .seek_range(None, Some(&Value::Decimal(250, 2)))
        .into_iter()
        .map(|(k, _)| k.as_values()[0].to_string_value())
        .collect();
    assert_eq!(got_dec, vec!["2.50"]);

    let dir = tempfile::tempdir().unwrap();
    let db = PersistentDatabase::new_persistent(dir.path()).unwrap();
    let sid = db.create_session();
    run_persistent_batch(&db, sid, INDEX_SETUP_SQL).unwrap();

    for case in INDEX_DIFF_CASES {
        let res = run_persistent_batch(&db, sid, case.sql);
        if case.expect_err {
            assert!(
                res.is_err(),
                "[{}] expected error, got {res:?}",
                case.label
            );
        } else {
            let rows = res.unwrap_or_else(|e| panic!("[{}] unexpected error: {e}", case.label));
            match case.label {
                "varchar_eq_lowercase"
                | "varchar_eq_trailing_spaces"
                | "nvarchar_eq_case_and_spaces" => assert_eq!(rows.len(), 1, "[{}]", case.label),
                "varchar_eq_stored_trailing_space" => {
                    assert_eq!(rows, vec![vec![DiffValue::Int(3)]], "[{}]", case.label)
                }
                "varchar_lte_range_excludes_null" => assert_eq!(
                    rows,
                    vec![
                        vec![DiffValue::Int(1)],
                        vec![DiffValue::Int(2)],
                        vec![DiffValue::Int(5)],
                    ],
                    "[{}]",
                    case.label
                ),
                "float_eq_zero" => {
                    assert_eq!(rows, vec![vec![DiffValue::Int(3)]], "[{}]", case.label)
                }
                "float_lte_zero_excludes_null" => assert_eq!(
                    rows,
                    vec![
                        vec![DiffValue::Int(1)],
                        vec![DiffValue::Int(2)],
                        vec![DiffValue::Int(3)],
                    ],
                    "[{}]",
                    case.label
                ),
                "decimal_eq_different_scale" => {
                    assert_eq!(rows, vec![vec![DiffValue::Int(2)]], "[{}]", case.label)
                }
                "decimal_lte_boundary" => assert_eq!(
                    rows,
                    vec![
                        vec![DiffValue::Int(1)],
                        vec![DiffValue::Int(2)],
                        vec![DiffValue::Int(3)],
                        vec![DiffValue::Int(4)],
                    ],
                    "[{}]",
                    case.label
                ),
                "int_lte_boundary_duplicates" => assert_eq!(
                    rows,
                    vec![
                        vec![DiffValue::Int(1)],
                        vec![DiffValue::Int(2)],
                        vec![DiffValue::Int(3)],
                    ],
                    "[{}]",
                    case.label
                ),
                "int_lt_boundary_excludes_null" => {
                    assert_eq!(rows, vec![vec![DiffValue::Int(1)]], "[{}]", case.label)
                }
                _ => assert!(!rows.is_empty(), "[{}]", case.label),
            }
        }
    }
}

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn btree_index_vs_live_sqlserver_2019() {
    let cfg = LiveSqlServerConfig::from_env();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async move {
        let mut client = connect_sqlserver(&cfg).await.expect("connect sqlserver");
        let db_name = format!("tsql_lite_btree_diff_{}", std::process::id());
        let drop_sql = format!(
            "IF DB_ID('{db_name}') IS NOT NULL BEGIN ALTER DATABASE [{db_name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db_name}]; END;"
        );
        let _ = run_sqlserver_batch_detailed(&mut client, &drop_sql).await;
        run_sqlserver_batch_detailed(&mut client, &format!("CREATE DATABASE [{db_name}];"))
            .await
            .expect("create db");
        run_sqlserver_batch_detailed(&mut client, &format!("USE [{db_name}];"))
            .await
            .expect("use db");
        run_sqlserver_batch_detailed(&mut client, INDEX_SETUP_SQL)
            .await
            .expect("setup sqlserver");

        let dir = tempfile::tempdir().unwrap();
        let db = PersistentDatabase::new_persistent(dir.path()).unwrap();
        let sid = db.create_session();
        run_persistent_batch(&db, sid, INDEX_SETUP_SQL).expect("setup persistent db");

        let mut passed = 0usize;
        let mut failed = Vec::new();
        for case in INDEX_DIFF_CASES {
            let ss = run_sqlserver_batch_detailed(&mut client, case.sql).await;
            let tl = run_persistent_batch(&db, sid, case.sql);
            match (ss, tl) {
                (Ok(mut ss_rows), Ok(mut tl_rows)) => {
                    if !case.ordered {
                        ss_rows.sort_by_key(|r| format!("{r:?}"));
                        tl_rows.sort_by_key(|r| format!("{r:?}"));
                    }
                    if ss_rows == tl_rows {
                        passed += 1;
                    } else {
                        failed.push(format!(
                            "[{}] row mismatch\n  sql: {}\n  sqlserver: {ss_rows:?}\n  tsql-lite: {tl_rows:?}",
                            case.label, case.sql
                        ));
                    }
                }
                (Err(_), Err(_)) => passed += 1,
                (ss_r, tl_r) => failed.push(format!(
                    "[{}] status mismatch\n  sql: {}\n  sqlserver: {ss_r:?}\n  tsql-lite: {tl_r:?}",
                    case.label, case.sql
                )),
            }
        }

        let _ = run_sqlserver_batch_detailed(&mut client, "USE master;").await;
        let _ = run_sqlserver_batch_detailed(&mut client, &drop_sql).await;

        println!(
            "\n=== BTREE INDEX DIFFERENTIAL MATRIX: {}/{} ===",
            passed,
            INDEX_DIFF_CASES.len()
        );
        if !failed.is_empty() {
            for f in &failed {
                println!("FAIL: {f}");
            }
            panic!("{} btree index differential case(s) failed", failed.len());
        }
    });
}

// ── Feature probe matrix (75 cases: MERGE, DML, CTE, TX, OLAP, JSON/XML, APPLY, CURSOR, SCALAR, WINDOW, TRIGGER, PROC, QUERY) ──

struct FeatureProbe {
    family: &'static str,
    name: &'static str,
    sql: &'static str,
    ordered: bool,
}

const FEATURE_PROBES: &[FeatureProbe] = &[
    FeatureProbe {
        family: "MERGE",
        name: "merge_basic_output_actions",
        sql: "CREATE TABLE mt (id INT PRIMARY KEY, v INT);
              CREATE TABLE ms (id INT, v INT);
              INSERT INTO mt VALUES (1, 10), (2, 20), (3, 30);
              INSERT INTO ms VALUES (2, 200), (4, 400);
              DECLARE @log TABLE (act VARCHAR(10), id INT, old_v INT, new_v INT);
              MERGE mt AS t USING ms AS s ON t.id = s.id
              WHEN MATCHED THEN UPDATE SET t.v = s.v
              WHEN NOT MATCHED BY TARGET THEN INSERT (id, v) VALUES (s.id, s.v)
              WHEN NOT MATCHED BY SOURCE THEN DELETE
              OUTPUT $action, COALESCE(inserted.id, deleted.id), deleted.v, inserted.v INTO @log;
              SELECT act, id, old_v, new_v FROM @log ORDER BY id;",
        ordered: true,
    },
    FeatureProbe {
        family: "MERGE",
        name: "merge_null_keys_do_not_match",
        sql: "CREATE TABLE mt (id INT NULL, v INT);
              CREATE TABLE ms (id INT NULL, v INT);
              INSERT INTO mt VALUES (NULL, 10), (1, 20);
              INSERT INTO ms VALUES (NULL, 99), (1, 200);
              MERGE mt AS t USING ms AS s ON t.id = s.id
              WHEN MATCHED THEN UPDATE SET t.v = s.v
              WHEN NOT MATCHED BY TARGET THEN INSERT (id, v) VALUES (s.id, s.v);
              SELECT id, v FROM mt ORDER BY COALESCE(id, -1), v;",
        ordered: true,
    },
    FeatureProbe {
        family: "MERGE",
        name: "merge_two_when_matched_clauses",
        sql: "CREATE TABLE mt (id INT, v INT);
              CREATE TABLE ms (id INT, v INT);
              INSERT INTO mt VALUES (1, 10), (2, 20);
              INSERT INTO ms VALUES (1, 0), (2, 50);
              MERGE mt AS t USING ms AS s ON t.id = s.id
              WHEN MATCHED AND s.v = 0 THEN DELETE
              WHEN MATCHED THEN UPDATE SET t.v = s.v;
              SELECT id, v FROM mt ORDER BY id;",
        ordered: true,
    },
    FeatureProbe {
        family: "MERGE",
        name: "merge_duplicate_source_row_error_8672",
        sql: "CREATE TABLE mt (id INT, v INT);
              CREATE TABLE ms (id INT, v INT);
              INSERT INTO mt VALUES (1, 10);
              INSERT INTO ms VALUES (1, 20), (1, 30);
              MERGE mt AS t USING ms AS s ON t.id = s.id
              WHEN MATCHED THEN UPDATE SET t.v = s.v;",
        ordered: true,
    },
    FeatureProbe {
        family: "DML",
        name: "update_swap_columns_simultaneous",
        sql: "CREATE TABLE sw (id INT, a INT, b INT);
              INSERT INTO sw VALUES (1, 10, 20);
              UPDATE sw SET a = b, b = a WHERE id = 1;
              SELECT a, b FROM sw;",
        ordered: true,
    },
    FeatureProbe {
        family: "DML",
        name: "update_self_ref_multiple_assignments",
        sql: "CREATE TABLE su (id INT, a INT, b INT);
              INSERT INTO su VALUES (1, 5, 100);
              UPDATE su SET a = a + 1, b = a * 10 WHERE id = 1;
              SELECT a, b FROM su;",
        ordered: true,
    },
    FeatureProbe {
        family: "DML",
        name: "update_top_with_variable",
        sql: "CREATE TABLE ut (id INT);
              INSERT INTO ut VALUES (1), (2), (3), (4);
              UPDATE TOP (2) ut SET id = id + 100;
              SELECT COUNT(*) FROM ut WHERE id > 100;",
        ordered: true,
    },
    FeatureProbe {
        family: "DML",
        name: "delete_top_n",
        sql: "CREATE TABLE dt (id INT);
              INSERT INTO dt VALUES (1), (2), (3), (4), (5);
              DELETE TOP (2) FROM dt;
              SELECT COUNT(*) FROM dt;",
        ordered: true,
    },
    FeatureProbe {
        family: "DML",
        name: "truncate_resets_identity",
        sql: "CREATE TABLE tr (id INT IDENTITY(10, 5), v VARCHAR(10));
              INSERT INTO tr (v) VALUES ('a'), ('b');
              TRUNCATE TABLE tr;
              INSERT INTO tr (v) VALUES ('c');
              SELECT id, v FROM tr;",
        ordered: true,
    },
    FeatureProbe {
        family: "DML",
        name: "update_from_join_multiple_matches",
        sql: "CREATE TABLE t1 (id INT, v INT);
              CREATE TABLE t2 (id INT, v INT);
              INSERT INTO t1 VALUES (1, 0), (2, 0);
              INSERT INTO t2 VALUES (1, 10), (2, 20);
              UPDATE a SET a.v = a.v + b.v FROM t1 a JOIN t2 b ON a.id = b.id;
              SELECT id, v FROM t1 ORDER BY id;",
        ordered: true,
    },
    FeatureProbe {
        family: "DML",
        name: "delete_using_alias_from_join",
        sql: "CREATE TABLE d1 (id INT, k INT);
              CREATE TABLE d2 (k INT);
              INSERT INTO d1 VALUES (1, 10), (2, 20), (3, 30);
              INSERT INTO d2 VALUES (20);
              DELETE a FROM d1 a JOIN d2 b ON a.k = b.k;
              SELECT id FROM d1 ORDER BY id;",
        ordered: true,
    },
    FeatureProbe {
        family: "DML",
        name: "output_deleted_and_inserted_update",
        sql: "CREATE TABLE ou (id INT, v INT);
              INSERT INTO ou VALUES (1, 10), (2, 20);
              UPDATE ou SET v = v * 2 OUTPUT deleted.id, deleted.v, inserted.v WHERE id >= 1;",
        ordered: false,
    },
    FeatureProbe {
        family: "DML",
        name: "insert_select_identity_explicit_off_error",
        sql: "CREATE TABLE idt (id INT IDENTITY(1,1), v INT);
              INSERT INTO idt (id, v) VALUES (1, 10);",
        ordered: true,
    },
    FeatureProbe {
        family: "CTE",
        name: "recursive_cte_sum_1_to_10",
        sql: "WITH nums AS (
                  SELECT 1 AS n
                  UNION ALL
                  SELECT n + 1 FROM nums WHERE n < 10
              )
              SELECT SUM(n) FROM nums;",
        ordered: true,
    },
    FeatureProbe {
        family: "CTE",
        name: "recursive_cte_maxrecursion_exceeded_530",
        sql: "WITH nums AS (
                  SELECT 1 AS n
                  UNION ALL
                  SELECT n + 1 FROM nums WHERE n < 200
              )
              SELECT COUNT(*) FROM nums OPTION (MAXRECURSION 5);",
        ordered: true,
    },
    FeatureProbe {
        family: "CTE",
        name: "cte_referenced_twice_self_join",
        sql: "WITH base AS (SELECT 1 AS k, 10 AS v UNION ALL SELECT 2, 20)
              SELECT a.k, a.v + b.v FROM base a JOIN base b ON a.k = b.k ORDER BY a.k;",
        ordered: true,
    },
    FeatureProbe {
        family: "CTE",
        name: "cte_with_update_target",
        sql: "CREATE TABLE ctu (id INT, v INT);
              INSERT INTO ctu VALUES (1, 10), (2, 20), (3, 30);
              WITH hi AS (SELECT id, v FROM ctu WHERE v >= 20)
              UPDATE hi SET v = v + 5;
              SELECT id, v FROM ctu ORDER BY id;",
        ordered: true,
    },
    FeatureProbe {
        family: "CTE",
        name: "cte_with_delete_target",
        sql: "CREATE TABLE ctd (id INT, v INT);
              INSERT INTO ctd VALUES (1, 10), (2, 20), (3, 30);
              WITH lo AS (SELECT id FROM ctd WHERE v < 25)
              DELETE FROM lo;
              SELECT id FROM ctd ORDER BY id;",
        ordered: true,
    },
    FeatureProbe {
        family: "TX",
        name: "savepoint_rollback_partial",
        sql: "CREATE TABLE tx1 (id INT);
              BEGIN TRANSACTION;
              INSERT INTO tx1 VALUES (1);
              SAVE TRANSACTION sp1;
              INSERT INTO tx1 VALUES (2);
              ROLLBACK TRANSACTION sp1;
              INSERT INTO tx1 VALUES (3);
              COMMIT TRANSACTION;
              SELECT id FROM tx1 ORDER BY id;",
        ordered: true,
    },
    FeatureProbe {
        family: "TX",
        name: "nested_tran_commit_then_rollback",
        sql: "CREATE TABLE tx2 (id INT);
              BEGIN TRANSACTION;
              INSERT INTO tx2 VALUES (1);
              BEGIN TRANSACTION;
              INSERT INTO tx2 VALUES (2);
              COMMIT TRANSACTION;
              ROLLBACK TRANSACTION;
              SELECT COUNT(*) FROM tx2;",
        ordered: true,
    },
    FeatureProbe {
        family: "TX",
        name: "trancount_after_nested_begin_commit_rollback",
        sql: "BEGIN TRANSACTION;
              BEGIN TRANSACTION;
              DECLARE @a INT = @@TRANCOUNT;
              COMMIT TRANSACTION;
              DECLARE @b INT = @@TRANCOUNT;
              ROLLBACK TRANSACTION;
              SELECT @a, @b, @@TRANCOUNT;",
        ordered: true,
    },
    FeatureProbe {
        family: "TX",
        name: "xact_state_inside_catch_with_xact_abort_on",
        sql: "SET XACT_ABORT ON;
              CREATE TABLE tx3 (id INT PRIMARY KEY);
              BEGIN TRY
                  BEGIN TRANSACTION;
                  INSERT INTO tx3 VALUES (1);
                  INSERT INTO tx3 VALUES (1);
                  COMMIT TRANSACTION;
              END TRY
              BEGIN CATCH
                  DECLARE @xs INT = XACT_STATE();
                  IF @xs <> 0 ROLLBACK TRANSACTION;
                  SELECT @xs, @@TRANCOUNT;
              END CATCH;",
        ordered: true,
    },
    FeatureProbe {
        family: "OLAP",
        name: "pivot_sum_basic",
        sql: "CREATE TABLE pv (dept VARCHAR(10), q INT, amt INT);
              INSERT INTO pv VALUES ('A', 1, 10), ('A', 1, 5), ('A', 2, 20), ('B', 2, 30);
              SELECT dept, COALESCE([1], 0) AS Q1, COALESCE([2], 0) AS Q2
              FROM (SELECT dept, q, amt FROM pv) src
              PIVOT (SUM(amt) FOR q IN ([1], [2])) p
              ORDER BY dept;",
        ordered: true,
    },
    FeatureProbe {
        family: "OLAP",
        name: "unpivot_basic",
        sql: "CREATE TABLE upv (id INT, c1 INT NULL, c2 INT NULL);
              INSERT INTO upv VALUES (1, 10, NULL), (2, 20, 30);
              SELECT id, col, val
              FROM upv
              UNPIVOT (val FOR col IN (c1, c2)) u
              ORDER BY id, col;",
        ordered: true,
    },
    FeatureProbe {
        family: "OLAP",
        name: "rollup_with_grouping_fn",
        sql: "CREATE TABLE rl (a VARCHAR(10), b VARCHAR(10), v INT);
              INSERT INTO rl VALUES ('x', 'm', 10), ('x', 'n', 20), ('y', 'm', 30);
              SELECT a, b, GROUPING(a) AS ga, GROUPING(b) AS gb, SUM(v) AS s
              FROM rl
              GROUP BY ROLLUP (a, b)
              ORDER BY GROUPING(a), a, GROUPING(b), b;",
        ordered: true,
    },
    FeatureProbe {
        family: "OLAP",
        name: "cube_counts",
        sql: "CREATE TABLE cb (a VARCHAR(10), b VARCHAR(10), v INT);
              INSERT INTO cb VALUES ('x', 'm', 10), ('x', 'n', 20), ('y', 'm', 30);
              SELECT COUNT(*) FROM (
                  SELECT a, b, SUM(v) AS s FROM cb GROUP BY CUBE (a, b)
              ) t;",
        ordered: true,
    },
    FeatureProbe {
        family: "JSONXML",
        name: "for_xml_path_escaping",
        sql: "SELECT (SELECT 'a<b>c&d\"e' AS x FOR XML PATH('r'), TYPE).value('/r[1]/x[1]', 'NVARCHAR(50)');",
        ordered: true,
    },
    FeatureProbe {
        family: "JSONXML",
        name: "for_xml_path_empty_concat",
        sql: "CREATE TABLE fx (id INT, s VARCHAR(10));
              INSERT INTO fx VALUES (1, 'a'), (2, 'b'), (3, NULL), (4, 'c');
              SELECT STUFF((SELECT ',' + s FROM fx ORDER BY id FOR XML PATH('')), 1, 1, '');",
        ordered: true,
    },
    FeatureProbe {
        family: "JSONXML",
        name: "for_json_path_null_handling",
        sql: "CREATE TABLE fj (id INT, name VARCHAR(20) NULL);
              INSERT INTO fj VALUES (1, 'a'), (2, NULL);
              SELECT id, name FROM fj ORDER BY id FOR JSON PATH;",
        ordered: true,
    },
    FeatureProbe {
        family: "JSONXML",
        name: "for_json_path_include_null_values",
        sql: "CREATE TABLE fj (id INT, name VARCHAR(20) NULL);
              INSERT INTO fj VALUES (1, 'a'), (2, NULL);
              SELECT id, name FROM fj ORDER BY id FOR JSON PATH, INCLUDE_NULL_VALUES;",
        ordered: true,
    },
    FeatureProbe {
        family: "JSONXML",
        name: "openjson_with_schema",
        sql: "SELECT id, name FROM OPENJSON(N'[{\"id\":1,\"name\":\"a\"},{\"id\":2,\"name\":null}]')
              WITH (id INT '$.id', name NVARCHAR(20) '$.name')
              ORDER BY id;",
        ordered: true,
    },
    FeatureProbe {
        family: "JSONXML",
        name: "json_value_missing_and_type",
        sql: "SELECT JSON_VALUE(N'{\"a\":{\"b\":42}}', '$.a.b'), JSON_VALUE(N'{\"a\":1}', '$.missing');",
        ordered: true,
    },
    FeatureProbe {
        family: "JSONXML",
        name: "json_modify_set_and_delete",
        sql: "SELECT JSON_VALUE(JSON_MODIFY(N'{\"a\":1}', '$.a', 2), '$.a'),
                     JSON_VALUE(JSON_MODIFY(N'{\"a\":1}', '$.a', NULL), '$.a');",
        ordered: true,
    },
    FeatureProbe {
        family: "APPLY",
        name: "cross_apply_top_1_order_by",
        sql: "CREATE TABLE pa (id INT);
              CREATE TABLE pb (pid INT, v INT);
              INSERT INTO pa VALUES (1), (2), (3);
              INSERT INTO pb VALUES (1, 10), (1, 30), (2, 5);
              SELECT a.id, x.v FROM pa a
              CROSS APPLY (SELECT TOP (1) b.v FROM pb b WHERE b.pid = a.id ORDER BY b.v DESC) x
              ORDER BY a.id;",
        ordered: true,
    },
    FeatureProbe {
        family: "APPLY",
        name: "outer_apply_top_1_order_by",
        sql: "CREATE TABLE pa (id INT);
              CREATE TABLE pb (pid INT, v INT);
              INSERT INTO pa VALUES (1), (2), (3);
              INSERT INTO pb VALUES (1, 10), (1, 30), (2, 5);
              SELECT a.id, x.v FROM pa a
              OUTER APPLY (SELECT TOP (1) b.v FROM pb b WHERE b.pid = a.id ORDER BY b.v DESC) x
              ORDER BY a.id;",
        ordered: true,
    },
    FeatureProbe {
        family: "APPLY",
        name: "nested_cross_apply",
        sql: "CREATE TABLE na (id INT);
              INSERT INTO na VALUES (2), (3);
              SELECT a.id, x.sq, y.cu FROM na a
              CROSS APPLY (SELECT a.id * a.id AS sq) x
              CROSS APPLY (SELECT x.sq * a.id AS cu) y
              ORDER BY a.id;",
        ordered: true,
    },
    FeatureProbe {
        family: "APPLY",
        name: "cross_apply_string_split",
        sql: "CREATE TABLE ss (id INT, tags VARCHAR(30));
              INSERT INTO ss VALUES (1, 'x,y'), (2, 'z');
              SELECT s.id, p.value FROM ss s CROSS APPLY STRING_SPLIT(s.tags, ',') p ORDER BY s.id, p.value;",
        ordered: true,
    },
    FeatureProbe {
        family: "CURSOR",
        name: "cursor_forward_sum",
        sql: "CREATE TABLE cur_t (id INT, v INT);
              INSERT INTO cur_t VALUES (1, 10), (2, 20), (3, 30);
              DECLARE @v INT, @sum INT = 0;
              DECLARE c CURSOR LOCAL FAST_FORWARD FOR SELECT v FROM cur_t ORDER BY id;
              OPEN c;
              FETCH NEXT FROM c INTO @v;
              WHILE @@FETCH_STATUS = 0
              BEGIN
                  SET @sum = @sum + @v;
                  FETCH NEXT FROM c INTO @v;
              END
              CLOSE c;
              DEALLOCATE c;
              SELECT @sum;",
        ordered: true,
    },
    FeatureProbe {
        family: "CURSOR",
        name: "cursor_scroll_first_last_prior",
        sql: "CREATE TABLE cs (id INT);
              INSERT INTO cs VALUES (10), (20), (30);
              DECLARE @a INT, @b INT, @c INT;
              DECLARE sc CURSOR LOCAL SCROLL FOR SELECT id FROM cs ORDER BY id;
              OPEN sc;
              FETCH LAST FROM sc INTO @a;
              FETCH PRIOR FROM sc INTO @b;
              FETCH FIRST FROM sc INTO @c;
              CLOSE sc;
              DEALLOCATE sc;
              SELECT @a, @b, @c;",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "iif_short_circuits_divide_by_zero",
        sql: "SELECT IIF(1 = 1, 10, 1 / 0), IIF(1 = 0, 1 / 0, 20);",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "case_short_circuits_divide_by_zero",
        sql: "SELECT CASE WHEN 1 = 1 THEN 10 ELSE 1 / 0 END;",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "choose_boundaries",
        sql: "SELECT CHOOSE(0, 'a', 'b'), CHOOSE(2, 'a', 'b'), CHOOSE(5, 'a', 'b'), CHOOSE(NULL, 'a', 'b');",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "string_agg_within_group_and_all_null",
        sql: "CREATE TABLE sa (g INT, s VARCHAR(10) NULL, ord INT);
              INSERT INTO sa VALUES (1, 'c', 3), (1, NULL, 2), (1, 'a', 1), (2, NULL, 1);
              SELECT g, STRING_AGG(s, ',') WITHIN GROUP (ORDER BY ord) AS res
              FROM sa GROUP BY g ORDER BY g;",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "string_split_empty_string",
        sql: "SELECT COUNT(*), MAX(value) FROM STRING_SPLIT('', ',');",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "coalesce_mixed_decimal_int",
        sql: "SELECT COALESCE(CAST(NULL AS INT), CAST(1.50 AS DECIMAL(5,2))), COALESCE(CAST(2 AS INT), CAST(1.50 AS DECIMAL(5,2)));",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "datalength_char_nchar_varchar_nvarchar",
        sql: "SELECT DATALENGTH(CAST('ab' AS CHAR(10))), DATALENGTH(CAST(N'ab' AS NCHAR(10))),
                     DATALENGTH(CAST('ab' AS VARCHAR(10))), DATALENGTH(CAST(N'ab' AS NVARCHAR(10)));",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "len_ignores_trailing_spaces_keeps_leading",
        sql: "SELECT LEN('  ab  '), DATALENGTH('  ab  ');",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "offset_fetch_zero_rows",
        sql: "CREATE TABLE pg (id INT);
              INSERT INTO pg VALUES (1), (2), (3);
              SELECT id FROM pg ORDER BY id OFFSET 1 ROWS FETCH NEXT 0 ROWS ONLY;",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "top_percent_rounds_up",
        sql: "CREATE TABLE tp (id INT);
              INSERT INTO tp VALUES (1), (2), (3), (4), (5);
              SELECT TOP (25) PERCENT id FROM tp ORDER BY id;",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "top_with_ties_and_nulls",
        sql: "CREATE TABLE wt (id INT NULL);
              INSERT INTO wt VALUES (NULL), (NULL), (1), (2);
              SELECT TOP (1) WITH TIES id FROM wt ORDER BY id;",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "intersect_and_except_with_nulls_and_dups",
        sql: "CREATE TABLE s1 (v INT NULL);
              CREATE TABLE s2 (v INT NULL);
              INSERT INTO s1 VALUES (1), (1), (2), (NULL), (NULL);
              INSERT INTO s2 VALUES (1), (NULL);
              SELECT 'I' AS op, v FROM (SELECT v FROM s1 INTERSECT SELECT v FROM s2) a
              UNION ALL
              SELECT 'E' AS op, v FROM (SELECT v FROM s1 EXCEPT SELECT v FROM s2) b
              ORDER BY op, v;",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "replace_case_insensitive",
        sql: "SELECT REPLACE('Hello World', 'world', 'SQL');",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "charindex_zero_start_and_case_insensitive",
        sql: "SELECT CHARINDEX('BC', 'abcd'), CHARINDEX('z', 'abcd'), CHARINDEX('a', 'banana', 3);",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "stuff_edge_positions",
        sql: "SELECT STUFF('abcdef', 2, 3, 'XY'), STUFF('abcdef', 1, 0, 'Z'), STUFF('abcdef', 10, 1, 'X'), STUFF('abcdef', 0, 1, 'X');",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "substring_zero_and_negative_start",
        sql: "SELECT SUBSTRING('abcd', 0, 2), SUBSTRING('abcd', -1, 4), SUBSTRING('abcd', 2, 10);",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "like_brackets_and_escape",
        sql: "SELECT CASE WHEN 'abc' LIKE '[a-c]%' THEN 1 ELSE 0 END,
                     CASE WHEN 'dbc' LIKE '[^a-c]%' THEN 1 ELSE 0 END,
                     CASE WHEN '50%off' LIKE '%!%%' ESCAPE '!' THEN 1 ELSE 0 END,
                     CASE WHEN '50aoff' LIKE '%!%%' ESCAPE '!' THEN 1 ELSE 0 END;",
        ordered: true,
    },
    FeatureProbe {
        family: "SCALAR",
        name: "try_cast_and_try_convert_invalid",
        sql: "SELECT TRY_CAST('abc' AS INT), TRY_CONVERT(DATE, '2026-02-30'), TRY_CAST(123 AS VARCHAR(10));",
        ordered: true,
    },
    FeatureProbe {
        family: "WINDOW",
        name: "lag_lead_offset_zero_and_null_default",
        sql: "CREATE TABLE wl (id INT, v INT);
              INSERT INTO wl VALUES (1, 10), (2, 20), (3, 30);
              SELECT id,
                     LAG(v, 0, -1) OVER (ORDER BY id),
                     LEAD(v, 0, -1) OVER (ORDER BY id),
                     LAG(v, 1, -9) OVER (ORDER BY id),
                     LEAD(v, 2, NULL) OVER (ORDER BY id)
              FROM wl ORDER BY id;",
        ordered: true,
    },
    FeatureProbe {
        family: "WINDOW",
        name: "cume_dist_and_percent_rank_with_ties",
        sql: "CREATE TABLE wc (v INT);
              INSERT INTO wc VALUES (10), (10), (20), (30);
              SELECT v, ROUND(CUME_DIST() OVER (ORDER BY v), 4), ROUND(PERCENT_RANK() OVER (ORDER BY v), 4)
              FROM wc ORDER BY v;",
        ordered: true,
    },
    FeatureProbe {
        family: "WINDOW",
        name: "ntile_more_buckets_than_rows",
        sql: "CREATE TABLE wn (id INT);
              INSERT INTO wn VALUES (1), (2);
              SELECT id, NTILE(5) OVER (ORDER BY id) FROM wn ORDER BY id;",
        ordered: true,
    },
    FeatureProbe {
        family: "WINDOW",
        name: "rank_vs_dense_rank_vs_row_number_ties",
        sql: "CREATE TABLE wr (v INT NULL);
              INSERT INTO wr VALUES (NULL), (10), (10), (20);
              SELECT v,
                     ROW_NUMBER() OVER (ORDER BY v),
                     RANK() OVER (ORDER BY v),
                     DENSE_RANK() OVER (ORDER BY v)
              FROM wr ORDER BY v;",
        ordered: true,
    },
    FeatureProbe {
        family: "TRIGGER",
        name: "after_insert_trigger_multi_row",
        sql: "CREATE TABLE tg_src (id INT, v INT);
              CREATE TABLE tg_log (id INT, v INT);
              GO
              CREATE TRIGGER tr_tg_src_ai ON tg_src AFTER INSERT AS
              BEGIN
                  INSERT INTO tg_log (id, v) SELECT id, v * 2 FROM inserted;
              END;
              GO
              INSERT INTO tg_src VALUES (1, 10), (2, 20);
              SELECT id, v FROM tg_log ORDER BY id;",
        ordered: true,
    },
    FeatureProbe {
        family: "TRIGGER",
        name: "instead_of_delete_soft_delete",
        sql: "CREATE TABLE td (id INT, active BIT);
              INSERT INTO td VALUES (1, 1), (2, 1);
              GO
              CREATE TRIGGER tr_td_iod ON td INSTEAD OF DELETE AS
              BEGIN
                  UPDATE t SET active = 0 FROM td t JOIN deleted d ON t.id = d.id;
              END;
              GO
              DELETE FROM td WHERE id = 1;
              SELECT id, active FROM td ORDER BY id;",
        ordered: true,
    },
    FeatureProbe {
        family: "PROC",
        name: "proc_output_param_and_return_code",
        sql: "CREATE PROCEDURE p_out @x INT, @y INT OUTPUT AS
              BEGIN
                  SET @y = @x * 3;
                  RETURN 7;
              END;
              GO
              DECLARE @res INT, @rc INT;
              EXEC @rc = p_out @x = 5, @y = @res OUTPUT;
              SELECT @rc, @res;",
        ordered: true,
    },
    FeatureProbe {
        family: "PROC",
        name: "sp_executesql_with_output_param",
        sql: "DECLARE @out INT;
              EXEC sp_executesql N'SET @r = @a + @b;', N'@a INT, @b INT, @r INT OUTPUT', @a = 4, @b = 9, @r = @out OUTPUT;
              SELECT @out;",
        ordered: true,
    },
    FeatureProbe {
        family: "PROC",
        name: "scalar_udf_in_where_and_select",
        sql: "CREATE FUNCTION fn_double (@n INT) RETURNS INT AS
              BEGIN
                  RETURN @n * 2;
              END;
              GO
              CREATE TABLE ft (id INT);
              INSERT INTO ft VALUES (1), (2), (3);
              SELECT id, dbo.fn_double(id) FROM ft WHERE dbo.fn_double(id) >= 4 ORDER BY id;",
        ordered: true,
    },
    FeatureProbe {
        family: "QUERY",
        name: "aggregate_empty_table_without_group_by",
        sql: "CREATE TABLE emp (g INT, x INT);
              SELECT COUNT(*), SUM(x) FROM emp;",
        ordered: true,
    },
    FeatureProbe {
        family: "QUERY",
        name: "aggregate_empty_table_with_group_by",
        sql: "CREATE TABLE emp (g INT, x INT);
              SELECT COUNT(*), SUM(x) FROM emp GROUP BY g;",
        ordered: true,
    },
    FeatureProbe {
        family: "QUERY",
        name: "having_without_group_by",
        sql: "CREATE TABLE hwg (x INT);
              INSERT INTO hwg VALUES (1), (2);
              SELECT COUNT(*) FROM hwg HAVING COUNT(*) > 5;",
        ordered: true,
    },
    FeatureProbe {
        family: "QUERY",
        name: "order_by_ordinal_position",
        sql: "CREATE TABLE ord_p (a INT, b INT);
              INSERT INTO ord_p VALUES (1, 30), (2, 10), (3, 20);
              SELECT a, b FROM ord_p ORDER BY 2 ASC;",
        ordered: true,
    },
    FeatureProbe {
        family: "QUERY",
        name: "distinct_case_insensitive_and_trailing_space",
        sql: "CREATE TABLE dst (s VARCHAR(20));
              INSERT INTO dst VALUES ('Alpha'), ('alpha  '), ('BETA');
              SELECT COUNT(*) FROM (SELECT DISTINCT s FROM dst) d;",
        ordered: true,
    },
    FeatureProbe {
        family: "QUERY",
        name: "order_by_alias_in_union",
        sql: "SELECT 2 AS n UNION ALL SELECT 1 AS n ORDER BY n;",
        ordered: true,
    },
    FeatureProbe {
        family: "QUERY",
        name: "derived_table_column_alias_list",
        sql: "SELECT a, b FROM (VALUES (1, 'x'), (2, 'y')) AS t(a, b) ORDER BY a;",
        ordered: true,
    },
    FeatureProbe {
        family: "QUERY",
        name: "count_distinct_ignores_nulls",
        sql: "CREATE TABLE cd (v INT NULL);
              INSERT INTO cd VALUES (1), (1), (2), (NULL), (NULL);
              SELECT COUNT(DISTINCT v), COUNT(v), COUNT(*) FROM cd;",
        ordered: true,
    },
    FeatureProbe {
        family: "QUERY",
        name: "sum_avg_decimal_negative_values",
        sql: "CREATE TABLE sd (v DECIMAL(10, 2));
              INSERT INTO sd VALUES (-1.25), (-2.50), (3.75);
              SELECT SUM(v), AVG(v) FROM sd;",
        ordered: true,
    },
];

fn split_go_batches(sql: &str) -> Vec<&str> {
    let mut batches = Vec::new();
    let mut start = 0usize;
    let mut offset = 0usize;
    for line in sql.split_inclusive('\n') {
        if line.trim().eq_ignore_ascii_case("GO") {
            let chunk = sql[start..offset].trim();
            if !chunk.is_empty() {
                batches.push(chunk);
            }
            start = offset + line.len();
        }
        offset += line.len();
    }
    let tail = sql[start..].trim();
    if !tail.is_empty() {
        batches.push(tail);
    }
    batches
}

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_feature_probes_differential() {
    let cfg = LiveSqlServerConfig::from_env();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async move {
        let mut client = connect_sqlserver(&cfg).await.expect("connect sqlserver");
        let mut pass = 0usize;
        let mut fails = Vec::new();

        for (i, p) in FEATURE_PROBES.iter().enumerate() {
            let db_name = format!("tsql_lite_fp_{}_{}", std::process::id(), i);
            let drop_sql = format!(
                "IF DB_ID('{db_name}') IS NOT NULL BEGIN ALTER DATABASE [{db_name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db_name}]; END;"
            );
            let _ = run_sqlserver_batch_detailed(&mut client, "USE master;").await;
            let _ = run_sqlserver_batch_detailed(&mut client, &drop_sql).await;
            run_sqlserver_batch_detailed(&mut client, &format!("CREATE DATABASE [{db_name}];"))
                .await
                .unwrap();
            run_sqlserver_batch_detailed(&mut client, &format!("USE [{db_name}];"))
                .await
                .unwrap();

            let batches = split_go_batches(p.sql);
            let mut ss_res: Result<Vec<Vec<DiffValue>>, BatchError> = Ok(Vec::new());
            for b in &batches {
                ss_res = run_sqlserver_batch_detailed(&mut client, b).await;
                if ss_res.is_err() {
                    break;
                }
            }

            let engine = Engine::new();
            let mut tl_res: Result<Vec<Vec<DiffValue>>, BatchError> = Ok(Vec::new());
            for b in &batches {
                tl_res = run_tsql_lite_batch_detailed(&engine, b);
                if tl_res.is_err() {
                    break;
                }
            }

            let _ = run_sqlserver_batch_detailed(&mut client, "USE master;").await;
            let _ = run_sqlserver_batch_detailed(&mut client, &drop_sql).await;

            match (ss_res, tl_res) {
                (Ok(mut s), Ok(mut t)) => {
                    if !p.ordered {
                        s.sort_by_key(|r| format!("{r:?}"));
                        t.sort_by_key(|r| format!("{r:?}"));
                    }
                    if s == t {
                        pass += 1;
                    } else {
                        fails.push(format!(
                            "[{}::{}] MISMATCH\n  sqlserver: {s:?}\n  tsql-lite: {t:?}",
                            p.family, p.name
                        ));
                    }
                }
                (Err(se), Err(te)) => {
                    if se.code == te.code {
                        pass += 1;
                    } else {
                        fails.push(format!(
                            "[{}::{}] ERR_CODE\n  sqlserver: {:?} ({})\n  tsql-lite: {:?} ({})",
                            p.family, p.name, se.code, se.message, te.code, te.message
                        ));
                    }
                }
                (sr, tr) => {
                    fails.push(format!(
                        "[{}::{}] STATUS\n  sqlserver: {sr:?}\n  tsql-lite: {tr:?}",
                        p.family, p.name
                    ));
                }
            }
        }

        println!(
            "\n=== FEATURE PROBES DIFFERENTIAL MATRIX: {}/{} ===",
            pass,
            FEATURE_PROBES.len()
        );
        if !fails.is_empty() {
            for f in &fails {
                println!("FAIL: {f}");
            }
            panic!("{} feature probe(s) failed", fails.len());
        }
    });
}

// ── #1 Deep randomized relational query fuzz + #2 Error/rollback atomicity matrix ──

const DEEP_REL_SCHEMA_SQL: &str = "
CREATE TABLE dbo.r_dept (
    id INT PRIMARY KEY,
    code VARCHAR(10) NOT NULL,
    budget DECIMAL(10, 2) NULL
);
CREATE TABLE dbo.r_emp (
    id INT PRIMARY KEY,
    dept_id INT NULL,
    mgr_id INT NULL,
    name VARCHAR(20) NULL,
    salary DECIMAL(10, 2) NULL,
    grade INT NULL
);
CREATE TABLE dbo.r_proj (
    id INT PRIMARY KEY,
    emp_id INT NULL,
    dept_id INT NULL,
    hours DECIMAL(8, 2) NULL,
    status VARCHAR(10) NULL
);
INSERT INTO dbo.r_dept VALUES
    (1, 'ENG', 500.00), (2, 'SLS', 300.50), (3, 'OPS', NULL), (4, 'HR ', 100.00);
INSERT INTO dbo.r_emp VALUES
    (1, 1, NULL, 'Alice', 120.50, 3),
    (2, 1, 1,    'bob',    80.00, 2),
    (3, 2, 1,    'Carol ', 95.25, 2),
    (4, 2, 3,    NULL,     NULL,  1),
    (5, 5, 1,    'Eve',    110.00, 3),
    (6, NULL, 2, 'frank',  60.75, 1),
    (7, 1, 2,    'Grace',  120.50, 3),
    (8, 4, NULL, 'Heidi',  75.00, 2);
INSERT INTO dbo.r_proj VALUES
    (1, 1, 1, 10.50, 'OPEN'),
    (2, 1, 1, 20.00, 'DONE'),
    (3, 2, 1, NULL,  'OPEN'),
    (4, 3, 2, 15.25, 'OPEN'),
    (5, 3, 2, 5.75,  'DONE'),
    (6, 5, 5, 40.00, 'OPEN'),
    (7, NULL, 1, 12.00, NULL),
    (8, 9, 4, 8.00,  'DONE'),
    (9, 7, 1, 10.50, 'OPEN'),
    (10, 2, 2, 25.00, 'DONE');
";

fn build_deep_relational_queries(seed: u64, count: usize) -> Vec<(String, String, bool)> {
    let mut rng = Rng::new(seed);
    let mut out = Vec::with_capacity(count);
    let join_types = ["INNER JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL OUTER JOIN"];
    let set_ops = ["UNION", "UNION ALL", "INTERSECT", "EXCEPT"];
    let aggs = ["COUNT(*)", "COUNT(e.salary)", "COALESCE(SUM(e.salary), 0)", "MAX(e.grade)", "MIN(p.hours)"];
    let win_funcs = [
        "ROW_NUMBER() OVER (ORDER BY e.id)",
        "RANK() OVER (ORDER BY COALESCE(e.grade, 0) DESC, e.id)",
        "DENSE_RANK() OVER (ORDER BY COALESCE(e.grade, 0) DESC)",
        "SUM(COALESCE(e.salary, 0)) OVER (ORDER BY e.id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)",
        "SUM(COALESCE(e.salary, 0)) OVER (ORDER BY e.id ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING)",
    ];

    for i in 0..count {
        let shape = i % 6;
        let (label, sql, ordered) = match shape {
            0 => {
                // 3-way mixed join + NULL/range predicate + ORDER BY
                let j1 = rng.pick(&join_types);
                let j2 = rng.pick(&join_types);
                let pred = rng.pick(&[
                    "e.grade >= 2 OR e.grade IS NULL",
                    "COALESCE(e.salary, 0) BETWEEN 60 AND 120",
                    "e.dept_id IN (1, 2, NULL)",
                    "e.id NOT IN (SELECT p2.emp_id FROM dbo.r_proj p2 WHERE p2.status = 'NONE')",
                    "d.code IS NULL OR d.code <> 'XYZ'",
                ]);
                let sql = format!(
                    "SELECT e.id AS eid, d.id AS did, p.id AS pid, COALESCE(p.hours, -1) AS h
                     FROM dbo.r_emp e
                     {j1} dbo.r_dept d ON e.dept_id = d.id
                     {j2} dbo.r_proj p ON e.id = p.emp_id
                     WHERE {pred}
                     ORDER BY COALESCE(e.id, -1), COALESCE(d.id, -1), COALESCE(p.id, -1);"
                );
                ("JOIN3_WHERE".to_string(), sql, true)
            }
            1 => {
                // Multi-join + GROUP BY + HAVING (wrapped agg) + unprojected ORDER BY
                let j1 = rng.pick(&["INNER JOIN", "LEFT JOIN", "FULL OUTER JOIN"]);
                let a1 = rng.pick(&aggs);
                let min_cnt = rng.pick(&["0", "1", "2"]);
                let ob = rng.pick(&[
                    "COALESCE(SUM(e.salary), 0) DESC, COALESCE(d.id, -1) ASC",
                    "MIN(COALESCE(e.id, 99)), COALESCE(d.id, -1)",
                    "COALESCE(d.code, 'ZZZ'), MAX(COALESCE(p.hours, 0)) DESC",
                ]);
                let sql = format!(
                    "SELECT d.id AS did, {a1} AS agg_v
                     FROM dbo.r_dept d
                     {j1} dbo.r_emp e ON d.id = e.dept_id
                     LEFT JOIN dbo.r_proj p ON e.id = p.emp_id
                     GROUP BY d.id, d.code
                     HAVING COUNT(*) >= {min_cnt} AND COALESCE(SUM(e.salary), 0) >= 0
                     ORDER BY {ob};"
                );
                ("GROUP_HAVING_ORD".to_string(), sql, true)
            }
            2 => {
                // Chained CTE + CROSS/OUTER APPLY TOP (1) + correlated subquery
                let apply_kw = rng.pick(&["CROSS APPLY", "OUTER APPLY"]);
                let dir = rng.pick(&["ASC", "DESC"]);
                let corr = rng.pick(&[
                    "CASE WHEN EXISTS (SELECT 1 FROM dbo.r_proj p3 WHERE p3.emp_id = b.eid AND p3.status = 'DONE') THEN 1 ELSE 0 END",
                    "(SELECT COALESCE(SUM(p3.hours), 0) FROM dbo.r_proj p3 WHERE p3.emp_id = b.eid)",
                    "(SELECT TOP (1) p3.id FROM dbo.r_proj p3 WHERE p3.emp_id = b.eid ORDER BY p3.id DESC)",
                ]);
                let sql = format!(
                    "WITH c1 AS (
                         SELECT e.id AS eid, e.dept_id, e.salary, e.grade
                         FROM dbo.r_emp e
                         WHERE e.id <= 8
                     ),
                     c2 AS (
                         SELECT c1.eid, d.code, c1.salary
                         FROM c1 LEFT JOIN dbo.r_dept d ON c1.dept_id = d.id
                     )
                     SELECT b.eid, b.code, x.pid, {corr} AS extra
                     FROM c2 b
                     {apply_kw} (
                         SELECT TOP (1) p.id AS pid
                         FROM dbo.r_proj p
                         WHERE p.emp_id = b.eid
                         ORDER BY COALESCE(p.hours, -1) {dir}, p.id ASC
                     ) x
                     ORDER BY b.eid;"
                );
                ("CTE_APPLY_CORR".to_string(), sql, true)
            }
            3 => {
                // Set-op chain with NULLs, duplicates, and mixed numeric/string columns.
                // Exercise both derived-table-wrapped and top-level/parenthesized forms so both
                // query/executor and script/dml SetOp precedence paths are fuzz-tested.
                let op1 = rng.pick(&set_ops);
                let op2 = rng.pick(&set_ops);
                let (sql, ordered) = match rng.usize(3) {
                    0 => (
                        format!(
                            "SELECT q.k, q.v FROM (
                                 SELECT dept_id AS k, grade AS v FROM dbo.r_emp
                                 {op1}
                                 SELECT id AS k, 2 AS v FROM dbo.r_dept
                                 {op2}
                                 SELECT dept_id AS k, 3 AS v FROM dbo.r_proj
                             ) q
                             ORDER BY COALESCE(q.k, -99), COALESCE(q.v, -99);"
                        ),
                        true,
                    ),
                    1 => (
                        format!(
                            "SELECT dept_id AS k, grade AS v FROM dbo.r_emp
                             {op1}
                             SELECT id AS k, 2 AS v FROM dbo.r_dept
                             {op2}
                             SELECT dept_id AS k, 3 AS v FROM dbo.r_proj
                             ORDER BY k, v;"
                        ),
                        true,
                    ),
                    _ => (
                        format!(
                            "(SELECT dept_id AS k, grade AS v FROM dbo.r_emp)
                             {op1}
                             (SELECT id AS k, 2 AS v FROM dbo.r_dept)
                             {op2}
                             (SELECT dept_id AS k, 3 AS v FROM dbo.r_proj);"
                        ),
                        false,
                    ),
                };
                ("SET_OP_CHAIN".to_string(), sql, ordered)
            }
            4 => {
                // Window functions over joined rows inside CTE + outer filter
                let wf = rng.pick(&win_funcs);
                let j1 = rng.pick(&["INNER JOIN", "LEFT JOIN"]);
                let pred = rng.pick(&["w.wv IS NOT NULL", "w.id >= 1", "w.rn <= 4"]);
                let sql = format!(
                    "WITH w AS (
                         SELECT e.id, e.grade, d.code, {wf} AS wv,
                                ROW_NUMBER() OVER (PARTITION BY COALESCE(e.grade, 0) ORDER BY e.id) AS rn
                         FROM dbo.r_emp e
                         {j1} dbo.r_dept d ON e.dept_id = d.id
                     )
                     SELECT w.id, w.code, w.wv, w.rn
                     FROM w
                     WHERE {pred}
                     ORDER BY w.id;"
                );
                ("WINDOW_CTE".to_string(), sql, true)
            }
            _ => {
                // Non-equi outer join + quantified subquery + COALESCE/CASE
                let j1 = rng.pick(&["LEFT JOIN", "RIGHT JOIN", "FULL OUTER JOIN"]);
                let quant = rng.pick(&["ANY", "SOME", "ALL"]);
                let cmp = rng.pick(&[">", ">=", "<", "<="]);
                let sql = format!(
                    "SELECT e.id AS eid, d.id AS did,
                            CASE WHEN e.salary {cmp} {quant} (SELECT d2.budget FROM dbo.r_dept d2 WHERE d2.budget IS NOT NULL AND d2.id = 4)
                                 THEN 1 ELSE 0 END AS qflag
                     FROM dbo.r_emp e
                     {j1} dbo.r_dept d ON COALESCE(e.grade, 0) < d.id AND d.id <= 3
                     ORDER BY COALESCE(e.id, -1), COALESCE(d.id, -1);"
                );
                ("NONEQUI_QUANT".to_string(), sql, true)
            }
        };
        out.push((label, sql, ordered));
    }
    out
}

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_deep_relational_fuzz_differential() {
    let cfg = LiveSqlServerConfig::from_env();
    let report_only = std::env::var("SQLSERVER_FUZZ_REPORT_ONLY").is_ok();
    let seed = 0xD3E9_2026_0001u64;
    let queries = build_deep_relational_queries(seed, 120);

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async move {
        let mut client = connect_sqlserver(&cfg).await.expect("connect sqlserver");
        let db_name = format!("tsql_lite_deeprel_{}", std::process::id());
        let drop_sql = format!(
            "IF DB_ID('{db_name}') IS NOT NULL BEGIN ALTER DATABASE [{db_name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db_name}]; END;"
        );
        let _ = run_sqlserver_batch_detailed(&mut client, "USE master;").await;
        let _ = run_sqlserver_batch_detailed(&mut client, &drop_sql).await;
        run_sqlserver_batch_detailed(&mut client, &format!("CREATE DATABASE [{db_name}];"))
            .await
            .unwrap();
        run_sqlserver_batch_detailed(&mut client, &format!("USE [{db_name}];"))
            .await
            .unwrap();
        run_sqlserver_batch_detailed(&mut client, DEEP_REL_SCHEMA_SQL)
            .await
            .unwrap();

        let engine = Engine::new();
        run_tsql_lite_batch_detailed(&engine, DEEP_REL_SCHEMA_SQL).unwrap();

        let mut pass = 0usize;
        let mut fails = Vec::new();
        let mut cat_stats: BTreeMap<String, (usize, usize)> = BTreeMap::new();

        for (idx, (label, sql, ordered)) in queries.iter().enumerate() {
            let ss = run_sqlserver_batch_detailed(&mut client, sql).await;
            let tl = run_tsql_lite_batch_detailed(&engine, sql);
            let entry = cat_stats.entry(label.clone()).or_insert((0, 0));
            match (ss, tl) {
                (Ok(mut s), Ok(mut t)) => {
                    if !ordered {
                        s.sort_by_key(|r| format!("{r:?}"));
                        t.sort_by_key(|r| format!("{r:?}"));
                    }
                    if s == t {
                        pass += 1;
                        entry.0 += 1;
                    } else {
                        entry.1 += 1;
                        fails.push(format!(
                            "[#{idx} {label}] MISMATCH\n  sql: {sql}\n  sqlserver: {s:?}\n  tsql-lite: {t:?}"
                        ));
                    }
                }
                (Err(se), Err(te)) if se.code == te.code => {
                    pass += 1;
                    entry.0 += 1;
                }
                (sr, tr) => {
                    entry.1 += 1;
                    fails.push(format!(
                        "[#{idx} {label}] DIVERGENCE\n  sql: {sql}\n  sqlserver: {sr:?}\n  tsql-lite: {tr:?}"
                    ));
                }
            }
        }

        let _ = run_sqlserver_batch_detailed(&mut client, "USE master;").await;
        let _ = run_sqlserver_batch_detailed(&mut client, &drop_sql).await;

        println!(
            "\n=== DEEP RELATIONAL FUZZ (seed=0x{seed:x}, total={}) ===",
            queries.len()
        );
        println!("TOTAL: pass={pass}, fail={}", fails.len());
        for (cat, (p, f)) in &cat_stats {
            println!("  {cat:<18} pass={p:>3}, fail={f:>3}");
        }
        if !fails.is_empty() {
            for f in fails.iter().take(20) {
                println!("\nFAIL: {f}");
            }
            if !report_only {
                panic!("{} deep relational fuzz case(s) failed", fails.len());
            }
        }
    });
}

struct AtomicityCase {
    name: &'static str,
    sql: &'static str,
}

const ATOMICITY_CASES: &[AtomicityCase] = &[
    AtomicityCase {
        name: "xact_abort_off_pk_violation_keeps_prior_insert",
        sql: "SET XACT_ABORT OFF;
              CREATE TABLE at_t (id INT PRIMARY KEY, v INT);
              BEGIN TRANSACTION;
              INSERT INTO at_t VALUES (1, 10);
              BEGIN TRY
                  INSERT INTO at_t VALUES (1, 20);
              END TRY
              BEGIN CATCH
              END CATCH;
              INSERT INTO at_t VALUES (2, 30);
              DECLARE @tc INT = @@TRANCOUNT, @xs INT = XACT_STATE();
              COMMIT TRANSACTION;
              SELECT @tc, @xs, COUNT(*), COALESCE(SUM(v), 0) FROM at_t;",
    },
    AtomicityCase {
        name: "xact_abort_on_pk_violation_dooms_tx",
        sql: "SET XACT_ABORT ON;
              CREATE TABLE at_t (id INT PRIMARY KEY, v INT);
              BEGIN TRY
                  BEGIN TRANSACTION;
                  INSERT INTO at_t VALUES (1, 10);
                  INSERT INTO at_t VALUES (1, 20);
                  COMMIT TRANSACTION;
              END TRY
              BEGIN CATCH
                  DECLARE @tc INT = @@TRANCOUNT, @xs INT = XACT_STATE();
                  IF @xs <> 0 ROLLBACK TRANSACTION;
                  SELECT @tc, @xs, @@TRANCOUNT, COUNT(*) FROM at_t;
              END CATCH;",
    },
    AtomicityCase {
        name: "xact_abort_off_fk_violation_preserves_tx",
        sql: "SET XACT_ABORT OFF;
              CREATE TABLE at_p (id INT PRIMARY KEY);
              CREATE TABLE at_c (id INT PRIMARY KEY, pid INT NOT NULL REFERENCES at_p(id));
              INSERT INTO at_p VALUES (1);
              BEGIN TRANSACTION;
              INSERT INTO at_c VALUES (10, 1);
              BEGIN TRY
                  INSERT INTO at_c VALUES (20, 999);
              END TRY
              BEGIN CATCH
              END CATCH;
              DECLARE @xs INT = XACT_STATE();
              COMMIT TRANSACTION;
              SELECT @xs, COUNT(*) FROM at_c;",
    },
    AtomicityCase {
        name: "xact_abort_on_check_violation_dooms_tx",
        sql: "SET XACT_ABORT ON;
              CREATE TABLE at_chk (id INT PRIMARY KEY, v INT CHECK (v > 0));
              BEGIN TRY
                  BEGIN TRANSACTION;
                  INSERT INTO at_chk VALUES (1, 5);
                  INSERT INTO at_chk VALUES (2, -1);
                  COMMIT TRANSACTION;
              END TRY
              BEGIN CATCH
                  DECLARE @xs INT = XACT_STATE();
                  IF @xs <> 0 ROLLBACK TRANSACTION;
                  SELECT @xs, COUNT(*) FROM at_chk;
              END CATCH;",
    },
    AtomicityCase {
        name: "xact_abort_off_div_zero_preserves_prior_rows",
        sql: "SET XACT_ABORT OFF;
              CREATE TABLE at_dz (id INT, v INT);
              BEGIN TRANSACTION;
              INSERT INTO at_dz VALUES (1, 10);
              BEGIN TRY
                  INSERT INTO at_dz VALUES (2, 1 / 0);
              END TRY
              BEGIN CATCH
              END CATCH;
              INSERT INTO at_dz VALUES (3, 30);
              DECLARE @xs INT = XACT_STATE();
              COMMIT TRANSACTION;
              SELECT @xs, COUNT(*), COALESCE(SUM(v), 0) FROM at_dz;",
    },
    AtomicityCase {
        name: "xact_abort_on_div_zero_dooms_tx",
        sql: "SET XACT_ABORT ON;
              CREATE TABLE at_dz2 (id INT, v INT);
              BEGIN TRY
                  BEGIN TRANSACTION;
                  INSERT INTO at_dz2 VALUES (1, 10);
                  INSERT INTO at_dz2 VALUES (2, 1 / 0);
                  COMMIT TRANSACTION;
              END TRY
              BEGIN CATCH
                  DECLARE @xs INT = XACT_STATE();
                  IF @xs <> 0 ROLLBACK TRANSACTION;
                  SELECT @xs, COUNT(*) FROM at_dz2;
              END CATCH;",
    },
    AtomicityCase {
        name: "xact_abort_off_not_null_violation_keeps_tx",
        sql: "SET XACT_ABORT OFF;
              CREATE TABLE at_nn (id INT PRIMARY KEY, v INT NOT NULL);
              BEGIN TRANSACTION;
              INSERT INTO at_nn VALUES (1, 10);
              BEGIN TRY
                  INSERT INTO at_nn VALUES (2, NULL);
              END TRY
              BEGIN CATCH
              END CATCH;
              DECLARE @xs INT = XACT_STATE();
              COMMIT TRANSACTION;
              SELECT @xs, COUNT(*) FROM at_nn;",
    },
    AtomicityCase {
        name: "xact_abort_off_identity_insert_err_544",
        sql: "SET XACT_ABORT OFF;
              CREATE TABLE at_id (id INT IDENTITY(1,1) PRIMARY KEY, v INT);
              BEGIN TRANSACTION;
              INSERT INTO at_id (v) VALUES (10);
              BEGIN TRY
                  INSERT INTO at_id (id, v) VALUES (5, 20);
              END TRY
              BEGIN CATCH
                  DECLARE @en INT = ERROR_NUMBER();
              END CATCH;
              COMMIT TRANSACTION;
              SELECT @en, COUNT(*) FROM at_id;",
    },
    AtomicityCase {
        name: "update_multi_row_atomic_on_check_error",
        sql: "CREATE TABLE at_upd (id INT PRIMARY KEY, v INT CHECK (v > 0));
              INSERT INTO at_upd VALUES (1, 10), (2, 5), (3, 20);
              BEGIN TRY
                  UPDATE at_upd SET v = v - 10;
              END TRY
              BEGIN CATCH
              END CATCH;
              SELECT id, v FROM at_upd ORDER BY id;",
    },
    AtomicityCase {
        name: "delete_multi_row_atomic_on_fk_error",
        sql: "CREATE TABLE at_dp (id INT PRIMARY KEY);
              CREATE TABLE at_dc (id INT PRIMARY KEY, pid INT REFERENCES at_dp(id));
              INSERT INTO at_dp VALUES (1), (2), (3);
              INSERT INTO at_dc VALUES (10, 2);
              BEGIN TRY
                  DELETE FROM at_dp WHERE id IN (1, 2, 3);
              END TRY
              BEGIN CATCH
              END CATCH;
              SELECT COUNT(*) FROM at_dp;",
    },
    AtomicityCase {
        name: "savepoint_rollback_inside_catch",
        sql: "CREATE TABLE at_sp (id INT PRIMARY KEY, v INT);
              BEGIN TRANSACTION;
              INSERT INTO at_sp VALUES (1, 10);
              SAVE TRANSACTION sp_a;
              BEGIN TRY
                  INSERT INTO at_sp VALUES (2, 20);
                  INSERT INTO at_sp VALUES (1, 99);
              END TRY
              BEGIN CATCH
                  ROLLBACK TRANSACTION sp_a;
              END CATCH;
              INSERT INTO at_sp VALUES (3, 30);
              COMMIT TRANSACTION;
              SELECT id, v FROM at_sp ORDER BY id;",
    },
    AtomicityCase {
        name: "nested_savepoints_rollback_inner_only",
        sql: "CREATE TABLE at_sp2 (id INT);
              BEGIN TRANSACTION;
              INSERT INTO at_sp2 VALUES (1);
              SAVE TRANSACTION sp1;
              INSERT INTO at_sp2 VALUES (2);
              SAVE TRANSACTION sp2;
              INSERT INTO at_sp2 VALUES (3);
              ROLLBACK TRANSACTION sp2;
              INSERT INTO at_sp2 VALUES (4);
              COMMIT TRANSACTION;
              SELECT id FROM at_sp2 ORDER BY id;",
    },
    AtomicityCase {
        name: "trigger_error_rolls_back_insert",
        sql: "CREATE TABLE at_tr_t (id INT);
              GO
              CREATE TRIGGER tr_at_fail ON at_tr_t AFTER INSERT AS
              BEGIN
                  IF EXISTS (SELECT 1 FROM inserted WHERE id < 0)
                      THROW 51000, 'negative id not allowed', 1;
              END;
              GO
              INSERT INTO at_tr_t VALUES (1);
              BEGIN TRY
                  INSERT INTO at_tr_t VALUES (2), (-1);
              END TRY
              BEGIN CATCH
              END CATCH;
              SELECT id FROM at_tr_t ORDER BY id;",
    },
    AtomicityCase {
        name: "insert_multi_row_atomic_on_pk_dup",
        sql: "CREATE TABLE at_ins (id INT PRIMARY KEY, v INT);
              INSERT INTO at_ins VALUES (2, 20);
              BEGIN TRY
                  INSERT INTO at_ins VALUES (1, 10), (2, 99), (3, 30);
              END TRY
              BEGIN CATCH
              END CATCH;
              SELECT id, v FROM at_ins ORDER BY id;",
    },
    AtomicityCase {
        name: "xact_abort_on_overflow_dooms_tx",
        sql: "SET XACT_ABORT ON;
              CREATE TABLE at_ovf (id INT);
              BEGIN TRY
                  BEGIN TRANSACTION;
                  INSERT INTO at_ovf VALUES (1);
                  DECLARE @x INT = 2147483647;
                  SET @x = @x + 1;
                  COMMIT TRANSACTION;
              END TRY
              BEGIN CATCH
                  DECLARE @xs INT = XACT_STATE();
                  IF @xs <> 0 ROLLBACK TRANSACTION;
                  SELECT @xs, COUNT(*) FROM at_ovf;
              END CATCH;",
    },
    AtomicityCase {
        name: "rowcount_preserved_and_reset",
        sql: "CREATE TABLE at_rc (id INT);
              INSERT INTO at_rc VALUES (1), (2), (3);
              DECLARE @r1 INT = @@ROWCOUNT;
              UPDATE at_rc SET id = id + 10 WHERE id <= 2;
              DECLARE @r2 INT = @@ROWCOUNT;
              DELETE FROM at_rc WHERE id = 999;
              DECLARE @r3 INT = @@ROWCOUNT;
              SELECT @r1, @r2, @r3;",
    },
    AtomicityCase {
        name: "insert_exec_error_inside_child_proc",
        sql: "CREATE TABLE at_ie (id INT);
              GO
              CREATE PROCEDURE p_ie_fail AS
              BEGIN
                  SELECT 1 AS id;
                  THROW 51001, 'child boom', 1;
              END;
              GO
              BEGIN TRY
                  INSERT INTO at_ie EXEC p_ie_fail;
              END TRY
              BEGIN CATCH
                  DECLARE @en INT = ERROR_NUMBER();
              END CATCH;
              SELECT @en, COUNT(*) FROM at_ie;",
    },
    AtomicityCase {
        name: "error_number_after_catch_inside_tx",
        sql: "CREATE TABLE at_en (id INT PRIMARY KEY);
              INSERT INTO at_en VALUES (1);
              BEGIN TRY
                  BEGIN TRANSACTION;
                  INSERT INTO at_en VALUES (1);
              END TRY
              BEGIN CATCH
                  DECLARE @en INT = ERROR_NUMBER(), @tc INT = @@TRANCOUNT;
                  IF @tc > 0 ROLLBACK TRANSACTION;
                  SELECT @en, @tc, @@TRANCOUNT;
              END CATCH;",
    },
    AtomicityCase {
        name: "xact_abort_off_truncation_keeps_prior_insert",
        sql: "SET XACT_ABORT OFF;
              CREATE TABLE at_str (id INT PRIMARY KEY, s VARCHAR(5));
              BEGIN TRANSACTION;
              INSERT INTO at_str VALUES (1, 'ok');
              BEGIN TRY
                  INSERT INTO at_str VALUES (2, 'toolong');
              END TRY
              BEGIN CATCH
              END CATCH;
              DECLARE @xs INT = XACT_STATE();
              COMMIT TRANSACTION;
              SELECT @xs, COUNT(*) FROM at_str;",
    },
    AtomicityCase {
        name: "savepoint_with_xact_abort_off_after_proc_error",
        sql: "SET XACT_ABORT OFF;
              CREATE TABLE at_pe (id INT PRIMARY KEY);
              GO
              CREATE PROCEDURE p_pe_dup AS
              BEGIN
                  INSERT INTO at_pe VALUES (1);
                  INSERT INTO at_pe VALUES (1);
              END;
              GO
              BEGIN TRANSACTION;
              SAVE TRANSACTION sp_p;
              BEGIN TRY
                  EXEC p_pe_dup;
              END TRY
              BEGIN CATCH
                  ROLLBACK TRANSACTION sp_p;
              END CATCH;
              INSERT INTO at_pe VALUES (2);
              COMMIT TRANSACTION;
              SELECT id FROM at_pe ORDER BY id;",
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_error_atomicity_differential() {
    let cfg = LiveSqlServerConfig::from_env();
    let report_only = std::env::var("SQLSERVER_FUZZ_REPORT_ONLY").is_ok();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async move {
        let mut client = connect_sqlserver(&cfg).await.expect("connect sqlserver");
        let mut pass = 0usize;
        let mut fails = Vec::new();

        for (i, c) in ATOMICITY_CASES.iter().enumerate() {
            let db_name = format!("tsql_lite_atom_{}_{}", std::process::id(), i);
            let drop_sql = format!(
                "IF DB_ID('{db_name}') IS NOT NULL BEGIN ALTER DATABASE [{db_name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db_name}]; END;"
            );
            let _ = run_sqlserver_batch_detailed(&mut client, "USE master;").await;
            let _ = run_sqlserver_batch_detailed(&mut client, &drop_sql).await;
            run_sqlserver_batch_detailed(&mut client, &format!("CREATE DATABASE [{db_name}];"))
                .await
                .unwrap();
            run_sqlserver_batch_detailed(&mut client, &format!("USE [{db_name}];"))
                .await
                .unwrap();

            let batches = split_go_batches(c.sql);
            let mut ss_res: Result<Vec<Vec<DiffValue>>, BatchError> = Ok(Vec::new());
            for b in &batches {
                ss_res = run_sqlserver_batch_detailed(&mut client, b).await;
                if ss_res.is_err() {
                    break;
                }
            }

            let engine = Engine::new();
            let mut tl_res: Result<Vec<Vec<DiffValue>>, BatchError> = Ok(Vec::new());
            for b in &batches {
                tl_res = run_tsql_lite_batch_detailed(&engine, b);
                if tl_res.is_err() {
                    break;
                }
            }

            let _ = run_sqlserver_batch_detailed(&mut client, "USE master;").await;
            let _ = run_sqlserver_batch_detailed(&mut client, &drop_sql).await;

            match (ss_res, tl_res) {
                (Ok(s), Ok(t)) if s == t => pass += 1,
                (Err(se), Err(te)) if se.code == te.code => pass += 1,
                (sr, tr) => fails.push(format!(
                    "[{}] DIVERGENCE\n  sqlserver: {sr:?}\n  tsql-lite: {tr:?}",
                    c.name
                )),
            }
        }

        println!(
            "\n=== ERROR/ROLLBACK ATOMICITY MATRIX: {}/{} ===",
            pass,
            ATOMICITY_CASES.len()
        );
        for f in &fails {
            println!("\nFAIL: {f}");
        }
        if !report_only && !fails.is_empty() {
            panic!("{} error atomicity case(s) failed", fails.len());
        }
    });
}

// ── Shared runner for single-session live SQL Server 2019 case matrices ──

struct MegaCase {
    name: &'static str,
    sql: &'static str,
    ordered: bool,
}

async fn run_mega_matrix(title: &str, cases: &[MegaCase], db_prefix: &str) {
    let cfg = LiveSqlServerConfig::from_env();
    let report_only = std::env::var("SQLSERVER_FUZZ_REPORT_ONLY").is_ok();
    let mut client = connect_sqlserver(&cfg).await.expect("connect sqlserver");
    let mut pass = 0usize;
    let mut fails = Vec::new();

    for (i, c) in cases.iter().enumerate() {
        let db_name = format!("{db_prefix}_{}_{}", std::process::id(), i);
        let drop_sql = format!(
            "IF DB_ID('{db_name}') IS NOT NULL BEGIN ALTER DATABASE [{db_name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db_name}]; END;"
        );
        let _ = run_sqlserver_batch_detailed(&mut client, "USE master;").await;
        let _ = run_sqlserver_batch_detailed(&mut client, &drop_sql).await;
        run_sqlserver_batch_detailed(&mut client, &format!("CREATE DATABASE [{db_name}];"))
            .await
            .unwrap();
        run_sqlserver_batch_detailed(&mut client, &format!("USE [{db_name}];"))
            .await
            .unwrap();

        let batches = split_go_batches(c.sql);
        let mut ss_res: Result<Vec<Vec<DiffValue>>, BatchError> = Ok(Vec::new());
        for b in &batches {
            ss_res = run_sqlserver_batch_detailed(&mut client, b).await;
            if ss_res.is_err() {
                break;
            }
        }

        let engine = Engine::new();
        let mut tl_res: Result<Vec<Vec<DiffValue>>, BatchError> = Ok(Vec::new());
        for b in &batches {
            tl_res = run_tsql_lite_batch_detailed(&engine, b);
            if tl_res.is_err() {
                break;
            }
        }

        let _ = run_sqlserver_batch_detailed(&mut client, "USE master;").await;
        let _ = run_sqlserver_batch_detailed(&mut client, &drop_sql).await;

        match (ss_res, tl_res) {
            (Ok(s), Ok(t)) => {
                if exact_rows_equal(&s, &t, c.ordered) {
                    pass += 1;
                } else {
                    fails.push(format!(
                        "[{}] MISMATCH\n  sqlserver: {s:?}\n  tsql-lite: {t:?}",
                        c.name
                    ));
                }
            }
            (Err(se), Err(te)) if se.code == te.code => pass += 1,
            (sr, tr) => fails.push(format!(
                "[{}] DIVERGENCE\n  sqlserver: {sr:?}\n  tsql-lite: {tr:?}",
                c.name
            )),
        }
    }

    println!("\n=== {title}: {pass}/{} ===", cases.len());
    for f in &fails {
        println!("\nFAIL: {f}");
    }
    if !report_only && !fails.is_empty() {
        panic!("{} case(s) failed in {title}", fails.len());
    }
}

// ── Family 1: ALTER TABLE schema evolution & cascading FKs ───────────────

const ALTER_FK_CASES: &[MegaCase] = &[
    MegaCase {
        name: "alter_add_not_null_default_populates_existing_rows",
        sql: "CREATE TABLE ev1 (id INT PRIMARY KEY, name VARCHAR(20));
              INSERT INTO ev1 VALUES (1, 'a'), (2, 'b');
              ALTER TABLE ev1 ADD status INT NOT NULL DEFAULT 7;
              SELECT id, name, status FROM ev1 ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "alter_add_nullable_column_fills_null",
        sql: "CREATE TABLE ev2 (id INT PRIMARY KEY);
              INSERT INTO ev2 VALUES (1), (2);
              ALTER TABLE ev2 ADD note VARCHAR(20) NULL;
              INSERT INTO ev2 (id, note) VALUES (3, 'hi');
              SELECT id, note FROM ev2 ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "alter_drop_column_preserves_other_data",
        sql: "CREATE TABLE ev3 (id INT PRIMARY KEY, mid VARCHAR(10), tail INT);
              INSERT INTO ev3 VALUES (1, 'x', 10), (2, 'y', 20);
              ALTER TABLE ev3 DROP COLUMN mid;
              SELECT id, tail FROM ev3 ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "alter_column_widen_varchar",
        sql: "CREATE TABLE ev4 (id INT PRIMARY KEY, code VARCHAR(3));
              INSERT INTO ev4 VALUES (1, 'abc');
              ALTER TABLE ev4 ALTER COLUMN code VARCHAR(20) NOT NULL;
              INSERT INTO ev4 VALUES (2, 'abcdefghij');
              SELECT id, code FROM ev4 ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "alter_column_nullability_rejects_null",
        sql: "CREATE TABLE ev5 (id INT PRIMARY KEY, v INT NULL);
              INSERT INTO ev5 VALUES (1, 10);
              ALTER TABLE ev5 ALTER COLUMN v INT NOT NULL;
              INSERT INTO ev5 VALUES (2, NULL);",
        ordered: true,
    },
    MegaCase {
        name: "alter_add_check_constraint_rejects_bad_row",
        sql: "CREATE TABLE ev6 (id INT PRIMARY KEY, v INT);
              INSERT INTO ev6 VALUES (1, 10);
              ALTER TABLE ev6 ADD CONSTRAINT CK_ev6_pos CHECK (v > 0);
              INSERT INTO ev6 VALUES (2, -5);",
        ordered: true,
    },
    MegaCase {
        name: "fk_on_delete_cascade",
        sql: "CREATE TABLE fk_p1 (id INT PRIMARY KEY);
              CREATE TABLE fk_c1 (id INT PRIMARY KEY, pid INT NOT NULL REFERENCES fk_p1(id) ON DELETE CASCADE);
              INSERT INTO fk_p1 VALUES (1), (2);
              INSERT INTO fk_c1 VALUES (10, 1), (11, 1), (20, 2);
              DELETE FROM fk_p1 WHERE id = 1;
              SELECT id, pid FROM fk_c1 ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "fk_on_delete_set_null",
        sql: "CREATE TABLE fk_p2 (id INT PRIMARY KEY);
              CREATE TABLE fk_c2 (id INT PRIMARY KEY, pid INT NULL REFERENCES fk_p2(id) ON DELETE SET NULL);
              INSERT INTO fk_p2 VALUES (1), (2);
              INSERT INTO fk_c2 VALUES (10, 1), (20, 2);
              DELETE FROM fk_p2 WHERE id = 1;
              SELECT id, pid FROM fk_c2 ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "fk_on_delete_set_default",
        sql: "CREATE TABLE fk_p3 (id INT PRIMARY KEY);
              CREATE TABLE fk_c3 (id INT PRIMARY KEY, pid INT NOT NULL DEFAULT 2 REFERENCES fk_p3(id) ON DELETE SET DEFAULT);
              INSERT INTO fk_p3 VALUES (1), (2);
              INSERT INTO fk_c3 VALUES (10, 1), (20, 2);
              DELETE FROM fk_p3 WHERE id = 1;
              SELECT id, pid FROM fk_c3 ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "fk_on_update_cascade",
        sql: "CREATE TABLE fk_p4 (id INT PRIMARY KEY);
              CREATE TABLE fk_c4 (id INT PRIMARY KEY, pid INT NOT NULL REFERENCES fk_p4(id) ON UPDATE CASCADE);
              INSERT INTO fk_p4 VALUES (1), (2);
              INSERT INTO fk_c4 VALUES (10, 1), (20, 2);
              UPDATE fk_p4 SET id = 99 WHERE id = 1;
              SELECT id, pid FROM fk_c4 ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "fk_self_referencing_blocks_delete_parent",
        sql: "CREATE TABLE fk_self (id INT PRIMARY KEY, mgr_id INT NULL REFERENCES fk_self(id));
              INSERT INTO fk_self VALUES (1, NULL), (2, 1);
              DELETE FROM fk_self WHERE id = 1;",
        ordered: true,
    },
    MegaCase {
        name: "fk_composite_key_enforcement",
        sql: "CREATE TABLE fk_cp (a INT NOT NULL, b INT NOT NULL, PRIMARY KEY (a, b));
              CREATE TABLE fk_cc (id INT PRIMARY KEY, a INT NOT NULL, b INT NOT NULL, FOREIGN KEY (a, b) REFERENCES fk_cp(a, b));
              INSERT INTO fk_cp VALUES (1, 10), (2, 20);
              INSERT INTO fk_cc VALUES (1, 1, 10);
              INSERT INTO fk_cc VALUES (2, 1, 20);",
        ordered: true,
    },
    MegaCase {
        name: "computed_column_updates_on_update",
        sql: "CREATE TABLE comp_t (id INT PRIMARY KEY, qty INT, price INT, total AS (qty * price));
              INSERT INTO comp_t (id, qty, price) VALUES (1, 3, 10), (2, 5, 4);
              UPDATE comp_t SET qty = 7 WHERE id = 1;
              SELECT id, total FROM comp_t ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "filtered_unique_index_allows_multiple_nulls",
        sql: "CREATE TABLE fux (id INT PRIMARY KEY, code VARCHAR(20) NULL);
              CREATE UNIQUE INDEX ux_fux_code ON fux (code) WHERE code IS NOT NULL;
              INSERT INTO fux VALUES (1, NULL), (2, NULL), (3, 'A');
              SELECT COUNT(*) FROM fux;",
        ordered: true,
    },
    MegaCase {
        name: "filtered_unique_index_rejects_non_null_dup",
        sql: "CREATE TABLE fux2 (id INT PRIMARY KEY, code VARCHAR(20) NULL);
              CREATE UNIQUE INDEX ux_fux2_code ON fux2 (code) WHERE code IS NOT NULL;
              INSERT INTO fux2 VALUES (1, 'A'), (2, 'A');",
        ordered: true,
    },
    MegaCase {
        name: "sp_rename_column_and_table",
        sql: "CREATE TABLE rn_old (id INT PRIMARY KEY, old_col INT);
              INSERT INTO rn_old VALUES (1, 42);
              EXEC sp_rename 'dbo.rn_old.old_col', 'new_col', 'COLUMN';
              EXEC sp_rename 'dbo.rn_old', 'rn_new';
              SELECT id, new_col FROM dbo.rn_new;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_alter_fk_cascade_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "ALTER TABLE / FK CASCADE MATRIX",
        ALTER_FK_CASES,
        "tsql_lite_alter",
    ));
}

// ── Family 2: Collation (CS_AS / CI_AS / CI_AI) & Unicode ────────────────

const COLLATION_UNICODE_CASES: &[MegaCase] = &[
    MegaCase {
        name: "collate_cs_as_equality",
        sql: "SELECT
                  CASE WHEN 'Alpha' COLLATE Latin1_General_CS_AS = 'alpha' COLLATE Latin1_General_CS_AS THEN 1 ELSE 0 END,
                  CASE WHEN 'Alpha' COLLATE Latin1_General_CS_AS = 'Alpha' COLLATE Latin1_General_CS_AS THEN 1 ELSE 0 END;",
        ordered: true,
    },
    MegaCase {
        name: "collate_ci_as_accents_distinct",
        sql: "SELECT
                  CASE WHEN N'café' COLLATE Latin1_General_CI_AS = N'CAFE' COLLATE Latin1_General_CI_AS THEN 1 ELSE 0 END,
                  CASE WHEN N'Café' COLLATE Latin1_General_CI_AS = N'café' COLLATE Latin1_General_CI_AS THEN 1 ELSE 0 END;",
        ordered: true,
    },
    MegaCase {
        name: "collate_ci_ai_accents_equal",
        sql: "SELECT
                  CASE WHEN N'café' COLLATE Latin1_General_CI_AI = N'CAFE' COLLATE Latin1_General_CI_AI THEN 1 ELSE 0 END,
                  CASE WHEN N'naïve' COLLATE Latin1_General_CI_AI = N'naive' COLLATE Latin1_General_CI_AI THEN 1 ELSE 0 END;",
        ordered: true,
    },
    MegaCase {
        name: "collate_cs_as_group_by_splits_case",
        sql: "CREATE TABLE col_g (s VARCHAR(20));
              INSERT INTO col_g VALUES ('A'), ('a'), ('A');
              SELECT COUNT(*) FROM (
                  SELECT s COLLATE Latin1_General_CS_AS AS k FROM col_g GROUP BY s COLLATE Latin1_General_CS_AS
              ) t;",
        ordered: true,
    },
    MegaCase {
        name: "collate_cs_as_order_by",
        sql: "CREATE TABLE col_o (s VARCHAR(20));
              INSERT INTO col_o VALUES ('b'), ('A'), ('a'), ('B');
              SELECT s FROM col_o ORDER BY s COLLATE Latin1_General_CS_AS;",
        ordered: true,
    },
    MegaCase {
        name: "collate_cs_as_like",
        sql: "SELECT
                  CASE WHEN 'Alpha' COLLATE Latin1_General_CS_AS LIKE 'a%' THEN 1 ELSE 0 END,
                  CASE WHEN 'Alpha' COLLATE Latin1_General_CS_AS LIKE 'A%' THEN 1 ELSE 0 END;",
        ordered: true,
    },
    MegaCase {
        name: "char_vs_varchar_trailing_spaces_join",
        sql: "CREATE TABLE ch_l (k CHAR(10));
              CREATE TABLE ch_r (k VARCHAR(10));
              INSERT INTO ch_l VALUES ('abc');
              INSERT INTO ch_r VALUES ('abc'), ('abc  ');
              SELECT COUNT(*) FROM ch_l l JOIN ch_r r ON l.k = r.k;",
        ordered: true,
    },
    MegaCase {
        name: "len_and_datalength_unicode_bmp",
        sql: "SELECT LEN(N'café'), DATALENGTH(N'café'), LEN(N'café  '), DATALENGTH(N'café  ');",
        ordered: true,
    },
    MegaCase {
        name: "upper_lower_accented_unicode",
        sql: "SELECT UPPER(N'café'), LOWER(N'CAFÉ');",
        ordered: true,
    },
    MegaCase {
        name: "charindex_replace_unicode",
        sql: "SELECT CHARINDEX(N'É', N'café'), REPLACE(N'café', N'É', N'e');",
        ordered: true,
    },
    MegaCase {
        name: "distinct_trailing_spaces_and_case_default_ci",
        sql: "CREATE TABLE col_d (c CHAR(6), v VARCHAR(6));
              INSERT INTO col_d VALUES ('ab', 'ab'), ('AB', 'ab  ');
              SELECT COUNT(*) FROM (SELECT DISTINCT c, v FROM col_d) t;",
        ordered: true,
    },
    MegaCase {
        name: "collate_column_definition_cs_as",
        sql: "CREATE TABLE col_def (k VARCHAR(20) COLLATE Latin1_General_CS_AS PRIMARY KEY);
              INSERT INTO col_def VALUES ('abc'), ('ABC');
              SELECT COUNT(*) FROM col_def;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_collation_unicode_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "COLLATION & UNICODE MATRIX",
        COLLATION_UNICODE_CASES,
        "tsql_lite_coll",
    ));
}

// ── Family 3: Procedural #temp shadowing, GOTO, EXEC, RAISERROR, @@ROWCOUNT, UPDATE/DELETE trigger rollback ──

const PROCEDURAL_SCOPING_CASES: &[MegaCase] = &[
    MegaCase {
        name: "temp_table_shadowed_inside_child_proc",
        sql: "CREATE PROCEDURE p_shadow AS
              BEGIN
                  CREATE TABLE #tmp (v INT);
                  INSERT INTO #tmp VALUES (99);
              END;
              GO
              CREATE TABLE #tmp (v INT);
              INSERT INTO #tmp VALUES (1);
              EXEC p_shadow;
              SELECT v FROM #tmp;",
        ordered: true,
    },
    MegaCase {
        name: "temp_table_outer_visible_in_child_proc",
        sql: "CREATE PROCEDURE p_see_outer AS
              BEGIN
                  INSERT INTO #ot VALUES (2);
              END;
              GO
              CREATE TABLE #ot (v INT);
              INSERT INTO #ot VALUES (1);
              EXEC p_see_outer;
              SELECT v FROM #ot ORDER BY v;",
        ordered: true,
    },
    MegaCase {
        name: "nested_exec_three_levels",
        sql: "CREATE PROCEDURE p_l3 @x INT, @o INT OUTPUT AS BEGIN SET @o = @x + 1; END;
              GO
              CREATE PROCEDURE p_l2 @x INT, @o INT OUTPUT AS
              BEGIN
                  DECLARE @t INT;
                  EXEC p_l3 @x, @t OUTPUT;
                  SET @o = @t * 2;
              END;
              GO
              CREATE PROCEDURE p_l1 @x INT, @o INT OUTPUT AS
              BEGIN
                  DECLARE @t INT;
                  EXEC p_l2 @x, @t OUTPUT;
                  SET @o = @t + 10;
              END;
              GO
              DECLARE @res INT;
              EXEC p_l1 4, @res OUTPUT;
              SELECT @res;",
        ordered: true,
    },
    MegaCase {
        name: "insert_exec_basic",
        sql: "CREATE PROCEDURE p_rows AS
              BEGIN
                  SELECT 1 AS a, 'x' AS b
                  UNION ALL
                  SELECT 2, 'y';
              END;
              GO
              CREATE TABLE ie_dst (a INT, b VARCHAR(5));
              INSERT INTO ie_dst EXEC p_rows;
              SELECT a, b FROM ie_dst ORDER BY a;",
        ordered: true,
    },
    MegaCase {
        name: "goto_forward_and_skip_block",
        sql: "DECLARE @x INT = 1;
              GOTO lbl_end;
              SET @x = 99;
              lbl_end:
              SET @x = @x + 4;
              SELECT @x;",
        ordered: true,
    },
    MegaCase {
        name: "goto_backward_loop",
        sql: "DECLARE @i INT = 0, @s INT = 0;
              lbl_top:
              SET @i = @i + 1;
              SET @s = @s + @i;
              IF @i < 5 GOTO lbl_top;
              SELECT @i, @s;",
        ordered: true,
    },
    MegaCase {
        name: "return_inside_try_catch_proc",
        sql: "CREATE PROCEDURE p_ret_tc @fail BIT AS
              BEGIN
                  BEGIN TRY
                      IF @fail = 1 THROW 51000, 'boom', 1;
                      RETURN 10;
                  END TRY
                  BEGIN CATCH
                      RETURN 20;
                  END CATCH
              END;
              GO
              DECLARE @a INT, @b INT;
              EXEC @a = p_ret_tc 0;
              EXEC @b = p_ret_tc 1;
              SELECT @a, @b;",
        ordered: true,
    },
    MegaCase {
        name: "raiserror_severity_10_does_not_enter_catch",
        sql: "DECLARE @caught INT = 0;
              BEGIN TRY
                  RAISERROR('just info', 10, 1);
              END TRY
              BEGIN CATCH
                  SET @caught = 1;
              END CATCH;
              SELECT @caught;",
        ordered: true,
    },
    MegaCase {
        name: "raiserror_severity_16_enters_catch",
        sql: "DECLARE @caught INT = 0, @err INT = 0;
              BEGIN TRY
                  RAISERROR('real error', 16, 1);
              END TRY
              BEGIN CATCH
                  SET @caught = 1;
                  SET @err = ERROR_NUMBER();
              END CATCH;
              SELECT @caught, @err;",
        ordered: true,
    },
    MegaCase {
        name: "throw_rethrow_preserves_error_number",
        sql: "DECLARE @en INT = 0;
              BEGIN TRY
                  BEGIN TRY
                      SELECT 1 / 0;
                  END TRY
                  BEGIN CATCH
                      THROW;
                  END CATCH
              END TRY
              BEGIN CATCH
                  SET @en = ERROR_NUMBER();
              END CATCH;
              SELECT @en;",
        ordered: true,
    },
    MegaCase {
        name: "rowcount_captured_before_if_resets_it",
        sql: "CREATE TABLE rc_t (id INT);
              INSERT INTO rc_t VALUES (1), (2), (3);
              DECLARE @after_ins INT = @@ROWCOUNT;
              UPDATE rc_t SET id = id + 10 WHERE id <= 2;
              DECLARE @after_upd INT = @@ROWCOUNT;
              SELECT 1 WHERE 1 = 0;
              DECLARE @after_empty_sel INT = @@ROWCOUNT;
              SELECT @after_ins, @after_upd, @after_empty_sel;",
        ordered: true,
    },
    MegaCase {
        name: "after_update_trigger_throw_rolls_back_update",
        sql: "CREATE TABLE tu_t (id INT PRIMARY KEY, v INT);
              INSERT INTO tu_t VALUES (1, 10), (2, 20);
              GO
              CREATE TRIGGER tr_tu_fail ON tu_t AFTER UPDATE AS
              BEGIN
                  IF EXISTS (SELECT 1 FROM inserted WHERE v < 0)
                      THROW 51002, 'negative v', 1;
              END;
              GO
              BEGIN TRY
                  UPDATE tu_t SET v = -5 WHERE id = 1;
              END TRY
              BEGIN CATCH
              END CATCH;
              SELECT id, v FROM tu_t ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "after_delete_trigger_throw_rolls_back_delete",
        sql: "CREATE TABLE td_t (id INT PRIMARY KEY, v INT);
              INSERT INTO td_t VALUES (1, 10), (2, 20);
              GO
              CREATE TRIGGER tr_td_fail ON td_t AFTER DELETE AS
              BEGIN
                  IF EXISTS (SELECT 1 FROM deleted WHERE id = 1)
                      THROW 51003, 'cannot delete 1', 1;
              END;
              GO
              BEGIN TRY
                  DELETE FROM td_t WHERE id IN (1, 2);
              END TRY
              BEGIN CATCH
              END CATCH;
              SELECT id, v FROM td_t ORDER BY id;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_procedural_scoping_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "PROCEDURAL SCOPING / GOTO / TRIGGER MATRIX",
        PROCEDURAL_SCOPING_CASES,
        "tsql_lite_proc",
    ));
}

// ── Family 4: CONVERT date/time style codes, DATEFORMAT, EOMONTH ─────────

fn build_convert_style_cases() -> Vec<MegaCase> {
    // Styles verified directly against SQL Server 2019:
    // 0-14, 20-25, 100-114, 120-127, 130-131
    let mut cases = Vec::new();
    let styles: &[i32] = &[
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14,
        20, 21, 22, 23, 24, 25,
        100, 101, 102, 103, 104, 105, 106, 107, 108, 109, 110, 111, 112, 113, 114,
        120, 121, 126, 127,
    ];
    for &st in styles {
        let sql: &'static str = Box::leak(
            format!(
                "SELECT CONVERT(VARCHAR(50), CAST('2026-03-09 14:05:06.787' AS DATETIME), {st});"
            )
            .into_boxed_str(),
        );
        let name: &'static str = Box::leak(format!("convert_datetime_style_{st}").into_boxed_str());
        cases.push(MegaCase {
            name,
            sql,
            ordered: true,
        });
    }
    cases.push(MegaCase {
        name: "dateformat_dmy_ydm_mdy",
        sql: "SET DATEFORMAT dmy; DECLARE @d1 DATE = '09/03/2026';
              SET DATEFORMAT ydm; DECLARE @d2 DATE = '2026/09/03';
              SET DATEFORMAT mdy; DECLARE @d3 DATE = '03/09/2026';
              SELECT CONVERT(VARCHAR(10), @d1, 23), CONVERT(VARCHAR(10), @d2, 23), CONVERT(VARCHAR(10), @d3, 23);",
        ordered: true,
    });
    cases.push(MegaCase {
        name: "eomonth_leap_and_offset",
        sql: "SELECT EOMONTH('2024-02-10'), EOMONTH('2026-02-10'), EOMONTH('2026-01-31', 1);",
        ordered: true,
    });
    cases.push(MegaCase {
        name: "try_convert_invalid_dates_and_styles",
        sql: "SELECT TRY_CONVERT(DATE, '2026-02-29'), TRY_CONVERT(DATE, '2024-02-29'), TRY_CONVERT(TIME, '25:00:00');",
        ordered: true,
    });
    cases
}

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_convert_styles_datetime_differential() {
    let cases = build_convert_style_cases();
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "CONVERT STYLES & DATE/TIME MATRIX",
        &cases,
        "tsql_lite_conv",
    ));
}

// ── Family 5: Multi-session concurrency & isolation (2 live sessions) ────

#[tokio::test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
async fn adversarial_multi_session_isolation_differential() {
    let cfg = LiveSqlServerConfig::from_env();
    let report_only = std::env::var("SQLSERVER_FUZZ_REPORT_ONLY").is_ok();
    let db_name = format!("tsql_lite_ms_{}", std::process::id());
    let drop_sql = format!(
        "IF DB_ID('{db_name}') IS NOT NULL BEGIN ALTER DATABASE [{db_name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db_name}]; END;"
    );

    let mut sa = connect_sqlserver(&cfg).await.expect("connect A");
    let mut sb = connect_sqlserver(&cfg).await.expect("connect B");
    let _ = run_sqlserver_batch_detailed(&mut sa, "USE master;").await;
    let _ = run_sqlserver_batch_detailed(&mut sa, &drop_sql).await;
    run_sqlserver_batch_detailed(&mut sa, &format!("CREATE DATABASE [{db_name}];"))
        .await
        .unwrap();
    run_sqlserver_batch_detailed(&mut sa, &format!("ALTER DATABASE [{db_name}] SET ALLOW_SNAPSHOT_ISOLATION ON;"))
        .await
        .unwrap();
    run_sqlserver_batch_detailed(&mut sa, &format!("USE [{db_name}];"))
        .await
        .unwrap();
    run_sqlserver_batch_detailed(&mut sb, &format!("USE [{db_name}];"))
        .await
        .unwrap();

    let db = Database::new();
    let sid_a = db.create_session();
    let sid_b = db.create_session();

    let exec_tl = |sid: tsql_lite_core::SessionId, sql: &str| -> Result<Vec<Vec<DiffValue>>, BatchError> {
        match db.execute_session_batch_sql(sid, sql) {
            Ok(Some(qr)) => Ok(qr
                .rows
                .iter()
                .map(|r| r.iter().map(DiffValue::from_tsql_lite).collect())
                .collect()),
            Ok(None) => Ok(Vec::new()),
            Err(e) => Err(BatchError {
                code: Some(e.number()),
                message: e.to_string(),
            }),
        }
    };

    exec_tl(sid_a, &format!("CREATE DATABASE [{db_name}];")).unwrap();
    exec_tl(sid_a, &format!("ALTER DATABASE [{db_name}] SET ALLOW_SNAPSHOT_ISOLATION ON;")).unwrap();
    exec_tl(sid_a, &format!("USE [{db_name}];")).unwrap();
    exec_tl(sid_b, &format!("USE [{db_name}];")).unwrap();

    let mut pass = 0usize;
    let mut fails = Vec::new();
    let mut check = |name: &str, ss: Result<Vec<Vec<DiffValue>>, BatchError>, tl: Result<Vec<Vec<DiffValue>>, BatchError>| {
        match (ss, tl) {
            (Ok(s), Ok(t)) if s == t => pass += 1,
            (Err(se), Err(te)) if se.code == te.code => pass += 1,
            (sr, tr) => fails.push(format!("[{name}] DIVERGENCE\n  sqlserver: {sr:?}\n  tsql-lite: {tr:?}")),
        }
    };

    // 1. Dirty read via READ UNCOMMITTED / NOLOCK
    let setup = "CREATE TABLE ms_t (id INT PRIMARY KEY, v INT); INSERT INTO ms_t VALUES (1, 10);";
    run_sqlserver_batch_detailed(&mut sa, setup).await.unwrap();
    exec_tl(sid_a, setup).unwrap();
    run_sqlserver_batch_detailed(&mut sa, "BEGIN TRANSACTION; UPDATE ms_t SET v = 99 WHERE id = 1;").await.unwrap();
    exec_tl(sid_a, "BEGIN TRANSACTION; UPDATE ms_t SET v = 99 WHERE id = 1;").unwrap();
    let ss_dirty = run_sqlserver_batch_detailed(&mut sb, "SELECT v FROM ms_t WITH (NOLOCK) WHERE id = 1;").await;
    let tl_dirty = exec_tl(sid_b, "SELECT v FROM ms_t WITH (NOLOCK) WHERE id = 1;");
    check("nolock_dirty_read", ss_dirty, tl_dirty);

    // 2. Rollback restores committed state for session B
    run_sqlserver_batch_detailed(&mut sa, "ROLLBACK TRANSACTION;").await.unwrap();
    exec_tl(sid_a, "ROLLBACK TRANSACTION;").unwrap();
    let ss_after_rb = run_sqlserver_batch_detailed(&mut sb, "SELECT v FROM ms_t WHERE id = 1;").await;
    let tl_after_rb = exec_tl(sid_b, "SELECT v FROM ms_t WHERE id = 1;");
    check("rollback_visible_to_other_session", ss_after_rb, tl_after_rb);

    // 3. Session-local #temp isolation
    run_sqlserver_batch_detailed(&mut sa, "CREATE TABLE #ms_priv (v INT); INSERT INTO #ms_priv VALUES (1);").await.unwrap();
    exec_tl(sid_a, "CREATE TABLE #ms_priv (v INT); INSERT INTO #ms_priv VALUES (1);").unwrap();
    let ss_priv = run_sqlserver_batch_detailed(&mut sb, "SELECT v FROM #ms_priv;").await;
    let tl_priv = exec_tl(sid_b, "SELECT v FROM #ms_priv;");
    check("temp_table_isolated_between_sessions", ss_priv, tl_priv);

    // 4. Separate @@TRANCOUNT across sessions
    run_sqlserver_batch_detailed(&mut sa, "BEGIN TRANSACTION;").await.unwrap();
    exec_tl(sid_a, "BEGIN TRANSACTION;").unwrap();
    let ss_tc = run_sqlserver_batch_detailed(&mut sb, "SELECT @@TRANCOUNT;").await;
    let tl_tc = exec_tl(sid_b, "SELECT @@TRANCOUNT;");
    check("trancount_isolated_between_sessions", ss_tc, tl_tc);
    run_sqlserver_batch_detailed(&mut sa, "ROLLBACK TRANSACTION;").await.unwrap();
    exec_tl(sid_a, "ROLLBACK TRANSACTION;").unwrap();

    // 5. Non-overlapping inserts from two sessions both commit
    let ss_ins_a = run_sqlserver_batch_detailed(&mut sa, "INSERT INTO ms_t VALUES (2, 20);").await;
    let tl_ins_a = exec_tl(sid_a, "INSERT INTO ms_t VALUES (2, 20);");
    assert!(ss_ins_a.is_ok() && tl_ins_a.is_ok());
    let ss_ins_b = run_sqlserver_batch_detailed(&mut sb, "INSERT INTO ms_t VALUES (3, 30);").await;
    let tl_ins_b = exec_tl(sid_b, "INSERT INTO ms_t VALUES (3, 30);");
    assert!(ss_ins_b.is_ok() && tl_ins_b.is_ok());
    let ss_both = run_sqlserver_batch_detailed(&mut sa, "SELECT id, v FROM ms_t ORDER BY id;").await;
    let tl_both = exec_tl(sid_a, "SELECT id, v FROM ms_t ORDER BY id;");
    check("disjoint_inserts_both_visible", ss_both, tl_both);

    // 6. Conflicting PK insert from session B fails with Msg 2627
    let ss_dup = run_sqlserver_batch_detailed(&mut sb, "INSERT INTO ms_t VALUES (2, 999);").await;
    let tl_dup = exec_tl(sid_b, "INSERT INTO ms_t VALUES (2, 999);");
    check("cross_session_pk_conflict_2627", ss_dup, tl_dup);

    // 7. SNAPSHOT isolation reads pre-commit snapshot while session A updates and commits
    run_sqlserver_batch_detailed(&mut sb, "SET TRANSACTION ISOLATION LEVEL SNAPSHOT; BEGIN TRANSACTION;").await.unwrap();
    exec_tl(sid_b, "SET TRANSACTION ISOLATION LEVEL SNAPSHOT; BEGIN TRANSACTION;").unwrap();
    let _ = run_sqlserver_batch_detailed(&mut sb, "SELECT v FROM ms_t WHERE id = 1;").await.unwrap();
    let _ = exec_tl(sid_b, "SELECT v FROM ms_t WHERE id = 1;").unwrap();
    run_sqlserver_batch_detailed(&mut sa, "UPDATE ms_t SET v = 777 WHERE id = 1;").await.unwrap();
    exec_tl(sid_a, "UPDATE ms_t SET v = 777 WHERE id = 1;").unwrap();
    let ss_snap = run_sqlserver_batch_detailed(&mut sb, "SELECT v FROM ms_t WHERE id = 1;").await;
    let tl_snap = exec_tl(sid_b, "SELECT v FROM ms_t WHERE id = 1;");
    check("snapshot_reads_consistent_value", ss_snap, tl_snap);
    run_sqlserver_batch_detailed(&mut sb, "COMMIT TRANSACTION;").await.unwrap();
    exec_tl(sid_b, "COMMIT TRANSACTION;").unwrap();
    let ss_after_snap = run_sqlserver_batch_detailed(&mut sb, "SELECT v FROM ms_t WHERE id = 1;").await;
    let tl_after_snap = exec_tl(sid_b, "SELECT v FROM ms_t WHERE id = 1;");
    check("after_snapshot_commit_sees_new_value", ss_after_snap, tl_after_snap);

    // 8. Independent @@IDENTITY / SCOPE_IDENTITY across sessions
    let id_setup = "CREATE TABLE ms_id (id INT IDENTITY(1,1) PRIMARY KEY, v INT);";
    run_sqlserver_batch_detailed(&mut sa, id_setup).await.unwrap();
    exec_tl(sid_a, id_setup).unwrap();
    run_sqlserver_batch_detailed(&mut sa, "INSERT INTO ms_id (v) VALUES (100);").await.unwrap();
    exec_tl(sid_a, "INSERT INTO ms_id (v) VALUES (100);").unwrap();
    run_sqlserver_batch_detailed(&mut sb, "INSERT INTO ms_id (v) VALUES (200);").await.unwrap();
    exec_tl(sid_b, "INSERT INTO ms_id (v) VALUES (200);").unwrap();
    let ss_id_a = run_sqlserver_batch_detailed(&mut sa, "SELECT SCOPE_IDENTITY();").await;
    let tl_id_a = exec_tl(sid_a, "SELECT SCOPE_IDENTITY();");
    check("scope_identity_isolated_session_a", ss_id_a, tl_id_a);
    let ss_id_b = run_sqlserver_batch_detailed(&mut sb, "SELECT SCOPE_IDENTITY();").await;
    let tl_id_b = exec_tl(sid_b, "SELECT SCOPE_IDENTITY();");
    check("scope_identity_isolated_session_b", ss_id_b, tl_id_b);

    let _ = run_sqlserver_batch_detailed(&mut sb, "USE master;").await;
    let _ = run_sqlserver_batch_detailed(&mut sa, "USE master;").await;
    let _ = run_sqlserver_batch_detailed(&mut sa, &drop_sql).await;

    let total = 10usize;
    println!("\n=== MULTI-SESSION ISOLATION MATRIX: {pass}/{total} ===");
    for f in &fails {
        println!("\nFAIL: {f}");
    }
    if !report_only && !fails.is_empty() {
        panic!("{} multi-session isolation case(s) failed", fails.len());
    }
}

// ── Family 6: XML / XQuery / FOR XML / OPENXML ───────────────────────────

const XML_XQUERY_CASES: &[MegaCase] = &[
    MegaCase {
        name: "for_xml_path_empty_concat",
        sql: "CREATE TABLE xt1 (id INT PRIMARY KEY, tag VARCHAR(10));
              INSERT INTO xt1 VALUES (1, 'a'), (2, 'b'), (3, 'c');
              SELECT STUFF((SELECT ',' + tag FROM xt1 ORDER BY id FOR XML PATH('')), 1, 1, '');",
        ordered: true,
    },
    MegaCase {
        name: "for_xml_path_root_and_elements",
        sql: "CREATE TABLE xt2 (id INT PRIMARY KEY, name VARCHAR(10));
              INSERT INTO xt2 VALUES (1, 'alpha'), (2, 'beta');
              SELECT id, name FROM xt2 ORDER BY id FOR XML PATH('row'), ROOT('rows');",
        ordered: true,
    },
    MegaCase {
        name: "for_xml_path_elements_xsinil",
        sql: "CREATE TABLE xt3 (id INT PRIMARY KEY, note VARCHAR(10) NULL);
              INSERT INTO xt3 VALUES (1, NULL), (2, 'ok');
              SELECT id, note FROM xt3 ORDER BY id FOR XML PATH('r'), ROOT('all'), ELEMENTS XSINIL;",
        ordered: true,
    },
    MegaCase {
        name: "for_xml_auto",
        sql: "CREATE TABLE xt4 (id INT PRIMARY KEY, name VARCHAR(10));
              INSERT INTO xt4 VALUES (1, 'x'), (2, 'y');
              SELECT id, name FROM xt4 ORDER BY id FOR XML AUTO;",
        ordered: true,
    },
    MegaCase {
        name: "for_xml_raw",
        sql: "CREATE TABLE xt5 (id INT PRIMARY KEY, v INT);
              INSERT INTO xt5 VALUES (1, 10), (2, 20);
              SELECT id, v FROM xt5 ORDER BY id FOR XML RAW('item'), ROOT('list');",
        ordered: true,
    },
    MegaCase {
        name: "for_xml_path_type_value_escape_roundtrip",
        sql: "CREATE TABLE xt6 (id INT PRIMARY KEY, txt NVARCHAR(40));
              INSERT INTO xt6 VALUES (1, N'a < b & c > \"d\"');
              SELECT (SELECT txt FROM xt6 WHERE id = 1 FOR XML PATH(''), TYPE).value('.', 'NVARCHAR(100)');",
        ordered: true,
    },
    MegaCase {
        name: "xml_value_types_and_missing",
        sql: "DECLARE @x XML = '<root id=\"42\"><name>alice</name><flag>true</flag></root>';
              SELECT @x.value('(/root/@id)[1]', 'INT'),
                     @x.value('(/root/name)[1]', 'NVARCHAR(20)'),
                     @x.value('(/root/flag)[1]', 'BIT'),
                     @x.value('(/root/missing)[1]', 'INT');",
        ordered: true,
    },
    MegaCase {
        name: "xml_exist_true_false_null",
        sql: "DECLARE @x XML = '<r><a>1</a></r>';
              DECLARE @n XML = NULL;
              SELECT @x.exist('/r/a'),
                     @x.exist('/r/b'),
                     @x.exist('/r/a[.=\"1\"]'),
                     @n.exist('/r/a');",
        ordered: true,
    },
    MegaCase {
        name: "xml_query_subtree",
        sql: "DECLARE @x XML = '<r><a>1</a><b>2</b></r>';
              SELECT CAST(@x.query('/r/b') AS NVARCHAR(100));",
        ordered: true,
    },
    MegaCase {
        name: "xml_nodes_cross_apply",
        sql: "DECLARE @x XML = '<items><item id=\"1\">x</item><item id=\"2\">y</item><item id=\"3\">z</item></items>';
              SELECT T.c.value('@id', 'INT') AS id, T.c.value('.', 'NVARCHAR(10)') AS val
              FROM @x.nodes('/items/item') AS T(c)
              ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "xml_modify_insert",
        sql: "DECLARE @x XML = '<r><a>1</a></r>';
              SET @x.modify('insert <b>2</b> into (/r)[1]');
              SELECT @x.value('(/r/a)[1]', 'INT'), @x.value('(/r/b)[1]', 'INT');",
        ordered: true,
    },
    MegaCase {
        name: "xml_modify_replace_value",
        sql: "DECLARE @x XML = '<r><a>10</a></r>';
              SET @x.modify('replace value of (/r/a/text())[1] with \"99\"');
              SELECT @x.value('(/r/a)[1]', 'INT');",
        ordered: true,
    },
    MegaCase {
        name: "xml_modify_delete",
        sql: "DECLARE @x XML = '<r><a>1</a><b>2</b></r>';
              SET @x.modify('delete (/r/a)[1]');
              SELECT @x.exist('/r/a'), @x.value('(/r/b)[1]', 'INT');",
        ordered: true,
    },
    MegaCase {
        name: "openxml_attributes_flag1",
        sql: "DECLARE @h INT, @doc NVARCHAR(500) = N'<rows><row id=\"1\" name=\"a\"/><row id=\"2\" name=\"b\"/></rows>';
              EXEC sp_xml_preparedocument @h OUTPUT, @doc;
              SELECT id, name FROM OPENXML(@h, '/rows/row', 1) WITH (id INT, name NVARCHAR(10)) ORDER BY id;
              EXEC sp_xml_removedocument @h;",
        ordered: true,
    },
    MegaCase {
        name: "openxml_elements_flag2",
        sql: "DECLARE @h INT, @doc NVARCHAR(500) = N'<rows><row><id>10</id><name>x</name></row><row><id>20</id><name>y</name></row></rows>';
              EXEC sp_xml_preparedocument @h OUTPUT, @doc;
              SELECT id, name FROM OPENXML(@h, '/rows/row', 2) WITH (id INT, name NVARCHAR(10)) ORDER BY id;
              EXEC sp_xml_removedocument @h;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_xml_xquery_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "XML / XQUERY / FOR XML / OPENXML MATRIX",
        XML_XQUERY_CASES,
        "tsql_lite_xml",
    ));
}

// ── Family 7: JSON / FOR JSON / OPENJSON edge cases ──────────────────────

const JSON_OPENJSON_CASES: &[MegaCase] = &[
    MegaCase {
        name: "for_json_path_nested_dotted_alias",
        sql: "CREATE TABLE jt1 (id INT PRIMARY KEY, city VARCHAR(20), zip VARCHAR(10));
              INSERT INTO jt1 VALUES (1, 'NY', '10001');
              SELECT id, city AS [addr.city], zip AS [addr.zip] FROM jt1 ORDER BY id FOR JSON PATH;",
        ordered: true,
    },
    MegaCase {
        name: "for_json_path_root",
        sql: "CREATE TABLE jt2 (id INT PRIMARY KEY, name VARCHAR(20));
              INSERT INTO jt2 VALUES (1, 'a'), (2, 'b');
              SELECT id, name FROM jt2 ORDER BY id FOR JSON PATH, ROOT('items');",
        ordered: true,
    },
    MegaCase {
        name: "for_json_path_without_array_wrapper",
        sql: "CREATE TABLE jt3 (id INT PRIMARY KEY, v INT);
              INSERT INTO jt3 VALUES (1, 42);
              SELECT id, v FROM jt3 FOR JSON PATH, WITHOUT_ARRAY_WRAPPER;",
        ordered: true,
    },
    MegaCase {
        name: "for_json_path_include_null_values",
        sql: "CREATE TABLE jt4 (id INT PRIMARY KEY, note VARCHAR(20) NULL);
              INSERT INTO jt4 VALUES (1, NULL);
              SELECT id, note FROM jt4 FOR JSON PATH, INCLUDE_NULL_VALUES;",
        ordered: true,
    },
    MegaCase {
        name: "for_json_path_excludes_null_by_default",
        sql: "CREATE TABLE jt5 (id INT PRIMARY KEY, note VARCHAR(20) NULL);
              INSERT INTO jt5 VALUES (1, NULL);
              SELECT id, note FROM jt5 FOR JSON PATH;",
        ordered: true,
    },
    MegaCase {
        name: "for_json_auto_basic",
        sql: "CREATE TABLE jt6 (id INT PRIMARY KEY, name VARCHAR(20));
              INSERT INTO jt6 VALUES (1, 'one'), (2, 'two');
              SELECT id, name FROM jt6 ORDER BY id FOR JSON AUTO;",
        ordered: true,
    },
    MegaCase {
        name: "openjson_default_schema_object",
        sql: "SELECT [key], [value], [type] FROM OPENJSON(N'{\"a\":1,\"b\":\"hi\",\"c\":true,\"d\":null,\"e\":[1,2],\"f\":{\"k\":9}}') ORDER BY [key];",
        ordered: true,
    },
    MegaCase {
        name: "openjson_default_schema_array",
        sql: "SELECT [key], [value], [type] FROM OPENJSON(N'[10,\"x\",null]') ORDER BY CAST([key] AS INT);",
        ordered: true,
    },
    MegaCase {
        name: "openjson_with_explicit_nested_and_as_json",
        sql: "DECLARE @j NVARCHAR(MAX) = N'[{\"id\":1,\"meta\":{\"role\":\"admin\"},\"tags\":[\"a\",\"b\"]},{\"id\":2,\"meta\":{},\"tags\":null}]';
              SELECT id, role_name, tags, missing
              FROM OPENJSON(@j) WITH (
                  id INT '$.id',
                  role_name NVARCHAR(20) '$.meta.role',
                  tags NVARCHAR(MAX) '$.tags' AS JSON,
                  missing INT '$.nope'
              )
              ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "openjson_null_and_empty_array",
        sql: "SELECT (SELECT COUNT(*) FROM OPENJSON(NULL)) AS c_null,
                     (SELECT COUNT(*) FROM OPENJSON(N'[]')) AS c_empty,
                     (SELECT COUNT(*) FROM OPENJSON(N'{}')) AS c_obj;",
        ordered: true,
    },
    MegaCase {
        name: "json_value_scalar_missing_and_object",
        sql: "DECLARE @j NVARCHAR(MAX) = N'{\"n\":7,\"s\":\"ok\",\"o\":{\"x\":1},\"a\":[10,20]}';
              SELECT JSON_VALUE(@j, '$.n'),
                     JSON_VALUE(@j, '$.s'),
                     JSON_VALUE(@j, '$.a[1]'),
                     JSON_VALUE(@j, '$.missing'),
                     JSON_VALUE(@j, '$.o');",
        ordered: true,
    },
    MegaCase {
        name: "json_value_strict_missing_errors",
        sql: "SELECT JSON_VALUE(N'{\"a\":1}', 'strict $.b');",
        ordered: true,
    },
    MegaCase {
        name: "json_query_object_array_scalar",
        sql: "DECLARE @j NVARCHAR(MAX) = N'{\"o\":{\"k\":1},\"a\":[1,2],\"s\":\"hi\"}';
              SELECT JSON_QUERY(@j, '$.o'),
                     JSON_QUERY(@j, '$.a'),
                     JSON_QUERY(@j, '$.s'),
                     JSON_QUERY(@j, '$.missing');",
        ordered: true,
    },
    MegaCase {
        name: "json_modify_update_insert_delete_append",
        sql: "DECLARE @j NVARCHAR(MAX) = N'{\"a\":1,\"b\":2,\"arr\":[10]}';
              SET @j = JSON_MODIFY(@j, '$.a', 99);
              SET @j = JSON_MODIFY(@j, '$.c', 'new');
              SET @j = JSON_MODIFY(@j, '$.b', NULL);
              SET @j = JSON_MODIFY(@j, 'append $.arr', 20);
              SELECT JSON_VALUE(@j, '$.a'), JSON_VALUE(@j, '$.b'), JSON_VALUE(@j, '$.c'), JSON_QUERY(@j, '$.arr');",
        ordered: true,
    },
    MegaCase {
        name: "isjson_valid_and_invalid",
        sql: "SELECT ISJSON(N'{\"a\":1}'), ISJSON(N'[1,2]'), ISJSON(N'not json'), ISJSON(N''), ISJSON(NULL);",
        ordered: true,
    },
    MegaCase {
        name: "cross_apply_openjson_nested_flatten",
        sql: "DECLARE @j NVARCHAR(MAX) = N'[{\"id\":1,\"nums\":[10,20]},{\"id\":2,\"nums\":[30]}]';
              SELECT o.id, CAST(n.[value] AS INT) AS num
              FROM OPENJSON(@j) WITH (id INT, nums NVARCHAR(MAX) AS JSON) o
              CROSS APPLY OPENJSON(o.nums) n
              ORDER BY o.id, num;",
        ordered: true,
    },
    MegaCase {
        name: "json_unicode_and_escapes",
        sql: "DECLARE @j NVARCHAR(MAX) = N'{\"msg\":\"a\\\"b\\\\c\\nd\",\"uni\":\"caf\\u00e9\"}';
              SELECT JSON_VALUE(@j, '$.msg'), JSON_VALUE(@j, '$.uni'), STRING_ESCAPE(N'a\"b\\c', 'json');",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_json_openjson_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "JSON / FOR JSON / OPENJSON MATRIX",
        JSON_OPENJSON_CASES,
        "tsql_lite_json",
    ));
}

// ── Family 8: Cursors (DECLARE/OPEN/FETCH/CLOSE/DEALLOCATE) ──────────────

const CURSOR_CASES: &[MegaCase] = &[
    MegaCase {
        name: "cursor_forward_only_loop_and_fetch_status",
        sql: "CREATE TABLE ct1 (id INT PRIMARY KEY, v INT);
              INSERT INTO ct1 VALUES (1, 10), (2, 20), (3, 30);
              DECLARE @id INT, @v INT, @sum INT = 0, @last_status INT;
              DECLARE cur CURSOR FOR SELECT id, v FROM ct1 ORDER BY id;
              OPEN cur;
              FETCH NEXT FROM cur INTO @id, @v;
              WHILE @@FETCH_STATUS = 0
              BEGIN
                  SET @sum = @sum + @v;
                  FETCH NEXT FROM cur INTO @id, @v;
              END;
              SET @last_status = @@FETCH_STATUS;
              CLOSE cur;
              DEALLOCATE cur;
              SELECT @sum, @last_status;",
        ordered: true,
    },
    MegaCase {
        name: "cursor_static_snapshot_unaffected_by_updates",
        sql: "CREATE TABLE ct2 (id INT PRIMARY KEY, v INT);
              INSERT INTO ct2 VALUES (1, 10), (2, 20);
              DECLARE @id INT, @v INT, @sum INT = 0;
              DECLARE cur CURSOR STATIC FOR SELECT id, v FROM ct2 ORDER BY id;
              OPEN cur;
              UPDATE ct2 SET v = 999 WHERE id = 2;
              INSERT INTO ct2 VALUES (3, 300);
              FETCH NEXT FROM cur INTO @id, @v;
              WHILE @@FETCH_STATUS = 0
              BEGIN
                  SET @sum = @sum + @v;
                  FETCH NEXT FROM cur INTO @id, @v;
              END;
              CLOSE cur;
              DEALLOCATE cur;
              SELECT @sum;",
        ordered: true,
    },
    MegaCase {
        name: "cursor_scroll_navigation",
        sql: "CREATE TABLE ct3 (id INT PRIMARY KEY);
              INSERT INTO ct3 VALUES (10), (20), (30), (40), (50);
              DECLARE @f INT, @l INT, @p INT, @a INT, @r INT, @n INT;
              DECLARE cur SCROLL CURSOR FOR SELECT id FROM ct3 ORDER BY id;
              OPEN cur;
              FETCH FIRST FROM cur INTO @f;
              FETCH LAST FROM cur INTO @l;
              FETCH PRIOR FROM cur INTO @p;
              FETCH ABSOLUTE 2 FROM cur INTO @a;
              FETCH RELATIVE 2 FROM cur INTO @r;
              FETCH NEXT FROM cur INTO @n;
              CLOSE cur;
              DEALLOCATE cur;
              SELECT @f, @l, @p, @a, @r, @n;",
        ordered: true,
    },
    MegaCase {
        name: "cursor_scroll_out_of_range",
        sql: "CREATE TABLE ct4 (id INT PRIMARY KEY);
              INSERT INTO ct4 VALUES (1), (2);
              DECLARE @v INT;
              DECLARE cur SCROLL CURSOR FOR SELECT id FROM ct4 ORDER BY id;
              OPEN cur;
              FETCH ABSOLUTE 99 FROM cur INTO @v;
              DECLARE @s1 INT = @@FETCH_STATUS;
              FETCH ABSOLUTE -99 FROM cur INTO @v;
              DECLARE @s2 INT = @@FETCH_STATUS;
              CLOSE cur;
              DEALLOCATE cur;
              SELECT @s1, @s2;",
        ordered: true,
    },
    MegaCase {
        name: "cursor_empty_result_set",
        sql: "CREATE TABLE ct5 (id INT PRIMARY KEY);
              DECLARE @v INT;
              DECLARE cur CURSOR FOR SELECT id FROM ct5;
              OPEN cur;
              FETCH NEXT FROM cur INTO @v;
              DECLARE @st INT = @@FETCH_STATUS;
              CLOSE cur;
              DEALLOCATE cur;
              SELECT @st;",
        ordered: true,
    },
    MegaCase {
        name: "cursor_with_join_where_order_by",
        sql: "CREATE TABLE ct6a (id INT PRIMARY KEY, grp VARCHAR(5));
              CREATE TABLE ct6b (aid INT, amt INT);
              INSERT INTO ct6a VALUES (1, 'x'), (2, 'y'), (3, 'x');
              INSERT INTO ct6b VALUES (1, 5), (2, 100), (3, 7);
              DECLARE @amt INT, @out VARCHAR(50) = '';
              DECLARE cur CURSOR FOR
                  SELECT b.amt FROM ct6a a JOIN ct6b b ON b.aid = a.id WHERE a.grp = 'x' ORDER BY a.id DESC;
              OPEN cur;
              FETCH NEXT FROM cur INTO @amt;
              WHILE @@FETCH_STATUS = 0
              BEGIN
                  SET @out = @out + CAST(@amt AS VARCHAR(10)) + ',';
                  FETCH NEXT FROM cur INTO @amt;
              END;
              CLOSE cur;
              DEALLOCATE cur;
              SELECT @out;",
        ordered: true,
    },
    MegaCase {
        name: "cursor_nested_outer_and_inner",
        sql: "CREATE TABLE ct7 (id INT PRIMARY KEY);
              INSERT INTO ct7 VALUES (1), (2), (3);
              DECLARE @a INT, @b INT, @pairs INT = 0, @sum INT = 0;
              DECLARE c_out CURSOR LOCAL FOR SELECT id FROM ct7 ORDER BY id;
              OPEN c_out;
              FETCH NEXT FROM c_out INTO @a;
              WHILE @@FETCH_STATUS = 0
              BEGIN
                  DECLARE c_in CURSOR LOCAL FOR SELECT id FROM ct7 WHERE id > @a ORDER BY id;
                  OPEN c_in;
                  FETCH NEXT FROM c_in INTO @b;
                  WHILE @@FETCH_STATUS = 0
                  BEGIN
                      SET @pairs = @pairs + 1;
                      SET @sum = @sum + @a * 10 + @b;
                      FETCH NEXT FROM c_in INTO @b;
                  END;
                  CLOSE c_in;
                  DEALLOCATE c_in;
                  FETCH NEXT FROM c_out INTO @a;
              END;
              CLOSE c_out;
              DEALLOCATE c_out;
              SELECT @pairs, @sum;",
        ordered: true,
    },
    MegaCase {
        name: "cursor_fetch_multiple_cols_with_nulls",
        sql: "CREATE TABLE ct8 (id INT PRIMARY KEY, a INT NULL, b VARCHAR(10) NULL);
              INSERT INTO ct8 VALUES (1, NULL, 'x'), (2, 5, NULL);
              DECLARE @id INT, @a INT, @b VARCHAR(10);
              DECLARE @res TABLE (id INT, a INT NULL, b VARCHAR(10) NULL);
              DECLARE cur CURSOR FOR SELECT id, a, b FROM ct8 ORDER BY id;
              OPEN cur;
              FETCH NEXT FROM cur INTO @id, @a, @b;
              WHILE @@FETCH_STATUS = 0
              BEGIN
                  INSERT INTO @res VALUES (@id, @a, @b);
                  FETCH NEXT FROM cur INTO @id, @a, @b;
              END;
              CLOSE cur;
              DEALLOCATE cur;
              SELECT id, a, b FROM @res ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "cursor_survives_commit_by_default",
        sql: "CREATE TABLE ct9 (id INT PRIMARY KEY);
              INSERT INTO ct9 VALUES (1), (2);
              DECLARE @id INT;
              BEGIN TRANSACTION;
              DECLARE cur CURSOR FOR SELECT id FROM ct9 ORDER BY id;
              OPEN cur;
              FETCH NEXT FROM cur INTO @id;
              DECLARE @first INT = @id;
              COMMIT TRANSACTION;
              FETCH NEXT FROM cur INTO @id;
              DECLARE @second INT = @id;
              CLOSE cur;
              DEALLOCATE cur;
              SELECT @first, @second;",
        ordered: true,
    },
    MegaCase {
        name: "cursor_redeclare_after_deallocate",
        sql: "CREATE TABLE ct10 (v INT);
              INSERT INTO ct10 VALUES (7), (8);
              DECLARE @v INT;
              DECLARE cur CURSOR FOR SELECT v FROM ct10 ORDER BY v ASC;
              OPEN cur;
              FETCH NEXT FROM cur INTO @v;
              DECLARE @first INT = @v;
              CLOSE cur;
              DEALLOCATE cur;
              DECLARE cur CURSOR FOR SELECT v FROM ct10 ORDER BY v DESC;
              OPEN cur;
              FETCH NEXT FROM cur INTO @v;
              DECLARE @second INT = @v;
              CLOSE cur;
              DEALLOCATE cur;
              SELECT @first, @second;",
        ordered: true,
    },
    MegaCase {
        name: "cursor_fetch_undeclared_error",
        sql: "DECLARE @x INT; FETCH NEXT FROM no_such_cursor INTO @x;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_cursors_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "CURSORS MATRIX",
        CURSOR_CASES,
        "tsql_lite_cur",
    ));
}

// ── Family 9: TVPs & OUTPUT parameters ───────────────────────────────────

const TVP_OUTPUT_CASES: &[MegaCase] = &[
    MegaCase {
        name: "tvp_basic_readonly_param",
        sql: "CREATE TYPE dbo.IntList AS TABLE (id INT PRIMARY KEY, lbl VARCHAR(20));
              GO
              CREATE PROCEDURE dbo.usp_read_tvp @items dbo.IntList READONLY AS
              BEGIN
                  SELECT id, lbl FROM @items ORDER BY id;
              END;
              GO
              DECLARE @t dbo.IntList;
              INSERT INTO @t VALUES (2, 'b'), (1, 'a');
              EXEC dbo.usp_read_tvp @items = @t;",
        ordered: true,
    },
    MegaCase {
        name: "tvp_empty_passed_to_proc",
        sql: "CREATE TYPE dbo.ItemTvp AS TABLE (id INT);
              GO
              CREATE PROCEDURE dbo.usp_count_tvp @items dbo.ItemTvp READONLY AS
              BEGIN
                  SELECT COUNT(*) AS cnt FROM @items;
              END;
              GO
              DECLARE @empty dbo.ItemTvp;
              EXEC dbo.usp_count_tvp @empty;",
        ordered: true,
    },
    MegaCase {
        name: "tvp_with_identity_default_notnull_pk",
        sql: "CREATE TYPE dbo.RichTvp AS TABLE (
                  seq INT IDENTITY(1,1) PRIMARY KEY,
                  code VARCHAR(10) NOT NULL,
                  qty INT NOT NULL DEFAULT 5
              );
              GO
              CREATE PROCEDURE dbo.usp_rich_tvp @t dbo.RichTvp READONLY AS
              BEGIN
                  SELECT seq, code, qty FROM @t ORDER BY seq;
              END;
              GO
              DECLARE @x dbo.RichTvp;
              INSERT INTO @x (code) VALUES ('A');
              INSERT INTO @x (code, qty) VALUES ('B', 9);
              EXEC dbo.usp_rich_tvp @x;",
        ordered: true,
    },
    MegaCase {
        name: "tvp_join_against_base_table",
        sql: "CREATE TABLE tvp_prod (id INT PRIMARY KEY, price INT);
              INSERT INTO tvp_prod VALUES (1, 100), (2, 250), (3, 50);
              CREATE TYPE dbo.CartTvp AS TABLE (prod_id INT, qty INT);
              GO
              CREATE PROCEDURE dbo.usp_cart_total @cart dbo.CartTvp READONLY AS
              BEGIN
                  SELECT SUM(p.price * c.qty) AS total
                  FROM @cart c JOIN tvp_prod p ON p.id = c.prod_id;
              END;
              GO
              DECLARE @c dbo.CartTvp;
              INSERT INTO @c VALUES (1, 2), (3, 4);
              EXEC dbo.usp_cart_total @c;",
        ordered: true,
    },
    MegaCase {
        name: "tvp_multiple_params_single_proc",
        sql: "CREATE TYPE dbo.Ids AS TABLE (id INT);
              GO
              CREATE PROCEDURE dbo.usp_two_tvps @a dbo.Ids READONLY, @b dbo.Ids READONLY AS
              BEGIN
                  SELECT id FROM @a UNION SELECT id FROM @b ORDER BY id;
              END;
              GO
              DECLARE @x dbo.Ids, @y dbo.Ids;
              INSERT INTO @x VALUES (1), (2);
              INSERT INTO @y VALUES (2), (3);
              EXEC dbo.usp_two_tvps @x, @y;",
        ordered: true,
    },
    MegaCase {
        name: "output_param_basic_in_and_mutated",
        sql: "CREATE PROCEDURE dbo.usp_bump @n INT OUTPUT, @s NVARCHAR(30) OUTPUT AS
              BEGIN
                  SET @n = @n * 3;
                  SET @s = UPPER(@s) + N'!';
              END;
              GO
              DECLARE @num INT = 7, @txt NVARCHAR(30) = N'hello';
              EXEC dbo.usp_bump @n = @num OUTPUT, @s = @txt OUTPUT;
              SELECT @num, @txt;",
        ordered: true,
    },
    MegaCase {
        name: "output_param_set_to_null",
        sql: "CREATE PROCEDURE dbo.usp_clear @v INT OUTPUT AS
              BEGIN
                  SET @v = NULL;
              END;
              GO
              DECLARE @x INT = 42;
              EXEC dbo.usp_clear @x OUTPUT;
              SELECT @x;",
        ordered: true,
    },
    MegaCase {
        name: "output_params_with_return_code_and_unmodified",
        sql: "CREATE PROCEDURE dbo.usp_combo @in_val INT, @out_a INT OUTPUT, @out_b INT = 99 OUTPUT AS
              BEGIN
                  SET @out_a = @in_val + 10;
                  RETURN 77;
              END;
              GO
              DECLARE @rc INT, @a INT = 0, @b INT = 5;
              EXEC @rc = dbo.usp_combo @in_val = 4, @out_a = @a OUTPUT, @out_b = @b OUTPUT;
              SELECT @rc, @a, @b;",
        ordered: true,
    },
    MegaCase {
        name: "sp_executesql_output_param",
        sql: "DECLARE @res INT, @msg NVARCHAR(20);
              EXEC sp_executesql
                  N'SET @r = @a * @b; SET @m = N''ok'';',
                  N'@a INT, @b INT, @r INT OUTPUT, @m NVARCHAR(20) OUTPUT',
                  @a = 6, @b = 7, @r = @res OUTPUT, @m = @msg OUTPUT;
              SELECT @res, @msg;",
        ordered: true,
    },
    MegaCase {
        name: "nested_proc_forwards_output_param",
        sql: "CREATE PROCEDURE dbo.usp_inner @v INT OUTPUT AS
              BEGIN
                  SET @v = @v + 100;
              END;
              GO
              CREATE PROCEDURE dbo.usp_outer @v INT OUTPUT AS
              BEGIN
                  SET @v = @v * 2;
                  EXEC dbo.usp_inner @v = @v OUTPUT;
              END;
              GO
              DECLARE @x INT = 5;
              EXEC dbo.usp_outer @v = @x OUTPUT;
              SELECT @x;",
        ordered: true,
    },
    MegaCase {
        name: "proc_named_default_params_out_of_order",
        sql: "CREATE PROCEDURE dbo.usp_defaults @a INT = 1, @b INT = 2, @c INT = 3 AS
              BEGIN
                  SELECT @a, @b, @c;
              END;
              GO
              EXEC dbo.usp_defaults @c = 30, @a = 10;",
        ordered: true,
    },
    MegaCase {
        name: "tvp_combined_with_output_param",
        sql: "CREATE TYPE dbo.Nums AS TABLE (n INT);
              GO
              CREATE PROCEDURE dbo.usp_sum_tvp @nums dbo.Nums READONLY, @total INT OUTPUT, @cnt INT OUTPUT AS
              BEGIN
                  SELECT @total = ISNULL(SUM(n), 0), @cnt = COUNT(*) FROM @nums;
              END;
              GO
              DECLARE @t dbo.Nums, @tot INT, @c INT;
              INSERT INTO @t VALUES (10), (20), (30);
              EXEC dbo.usp_sum_tvp @t, @tot OUTPUT, @c OUTPUT;
              SELECT @tot, @c;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_tvp_output_params_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "TVP & OUTPUT PARAMS MATRIX",
        TVP_OUTPUT_CASES,
        "tsql_lite_tvp",
    ));
}

// ── Family 10: Views, CTEs, RLS & DDM interactions ───────────────────────

const VIEWS_CTE_RLS_DDM_CASES: &[MegaCase] = &[
    MegaCase {
        name: "nested_views_three_levels",
        sql: "CREATE TABLE vt1 (id INT PRIMARY KEY, v INT);
              INSERT INTO vt1 VALUES (1, 10), (2, 20), (3, 30);
              GO
              CREATE VIEW v_l1 AS SELECT id, v * 2 AS v2 FROM vt1 WHERE v >= 10;
              GO
              CREATE VIEW v_l2 AS SELECT id, v2 + 1 AS v3 FROM v_l1 WHERE v2 >= 40;
              GO
              CREATE VIEW v_l3 AS SELECT id, v3 FROM v_l2;
              GO
              SELECT id, v3 FROM v_l3 ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "updatable_view_insert_update_delete",
        sql: "CREATE TABLE vt2 (id INT PRIMARY KEY, v INT, active BIT);
              INSERT INTO vt2 VALUES (1, 10, 1), (2, 20, 0);
              GO
              CREATE VIEW v_active AS SELECT id, v, active FROM vt2 WHERE active = 1;
              GO
              INSERT INTO v_active VALUES (3, 30, 1);
              UPDATE v_active SET v = 100 WHERE id = 1;
              DELETE FROM v_active WHERE id = 3;
              SELECT id, v, active FROM vt2 ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "view_with_check_option_rejects_insert_550",
        sql: "CREATE TABLE vt3 (id INT PRIMARY KEY, grp INT);
              GO
              CREATE VIEW v_chk AS SELECT id, grp FROM vt3 WHERE grp = 1 WITH CHECK OPTION;
              GO
              INSERT INTO v_chk VALUES (1, 2);",
        ordered: true,
    },
    MegaCase {
        name: "view_with_check_option_rejects_update_550",
        sql: "CREATE TABLE vt4 (id INT PRIMARY KEY, grp INT);
              INSERT INTO vt4 VALUES (1, 1);
              GO
              CREATE VIEW v_chk2 AS SELECT id, grp FROM vt4 WHERE grp = 1 WITH CHECK OPTION;
              GO
              UPDATE v_chk2 SET grp = 2 WHERE id = 1;",
        ordered: true,
    },
    MegaCase {
        name: "updatable_cte_update_and_delete",
        sql: "CREATE TABLE vt5 (id INT PRIMARY KEY, grp INT, v INT);
              INSERT INTO vt5 VALUES (1, 1, 10), (2, 1, 20), (3, 2, 30);
              WITH cte AS (SELECT id, v FROM vt5 WHERE grp = 1)
              UPDATE cte SET v = v + 5;
              WITH cte_d AS (SELECT id FROM vt5 WHERE v = 15)
              DELETE FROM cte_d;
              SELECT id, grp, v FROM vt5 ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "recursive_cte_hierarchy_sum",
        sql: "CREATE TABLE emp (id INT PRIMARY KEY, mgr INT NULL, sal INT);
              INSERT INTO emp VALUES (1, NULL, 100), (2, 1, 60), (3, 1, 50), (4, 2, 30);
              WITH tree AS (
                  SELECT id, sal, 0 AS lvl FROM emp WHERE mgr IS NULL
                  UNION ALL
                  SELECT e.id, e.sal, t.lvl + 1 FROM emp e JOIN tree t ON e.mgr = t.id
              )
              SELECT id, sal, lvl FROM tree ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "recursive_cte_maxrecursion_530",
        sql: "WITH nums AS (
                  SELECT 1 AS n
                  UNION ALL
                  SELECT n + 1 FROM nums WHERE n < 20
              )
              SELECT n FROM nums OPTION (MAXRECURSION 5);",
        ordered: true,
    },
    MegaCase {
        name: "recursive_cte_maxrecursion_0",
        sql: "WITH nums AS (
                  SELECT 1 AS n
                  UNION ALL
                  SELECT n + 1 FROM nums WHERE n < 150
              )
              SELECT COUNT(*), MAX(n) FROM nums OPTION (MAXRECURSION 0);",
        ordered: true,
    },
    MegaCase {
        name: "rls_filter_predicate_and_disable",
        sql: "CREATE TABLE rt1 (id INT PRIMARY KEY, tenant VARCHAR(10));
              INSERT INTO rt1 VALUES (1, 't1'), (2, 't2'), (3, 't1');
              GO
              CREATE FUNCTION dbo.fn_rls(@tenant VARCHAR(10)) RETURNS TABLE WITH SCHEMABINDING AS
              RETURN SELECT 1 AS ok WHERE @tenant = 't1';
              GO
              CREATE SECURITY POLICY dbo.pol_rt1
              ADD FILTER PREDICATE dbo.fn_rls(tenant) ON dbo.rt1
              WITH (STATE = ON);
              GO
              DECLARE @c_on INT = (SELECT COUNT(*) FROM rt1);
              ALTER SECURITY POLICY dbo.pol_rt1 WITH (STATE = OFF);
              DECLARE @c_off INT = (SELECT COUNT(*) FROM rt1);
              SELECT @c_on, @c_off;",
        ordered: true,
    },
    MegaCase {
        name: "rls_block_predicate_after_insert_33504",
        sql: "CREATE TABLE rt2 (id INT PRIMARY KEY, tenant VARCHAR(10));
              GO
              CREATE FUNCTION dbo.fn_rls2(@tenant VARCHAR(10)) RETURNS TABLE WITH SCHEMABINDING AS
              RETURN SELECT 1 AS ok WHERE @tenant = 't1';
              GO
              CREATE SECURITY POLICY dbo.pol_rt2
              ADD BLOCK PREDICATE dbo.fn_rls2(tenant) ON dbo.rt2 AFTER INSERT
              WITH (STATE = ON);
              GO
              INSERT INTO rt2 VALUES (1, 't2');",
        ordered: true,
    },
    MegaCase {
        name: "rls_filter_through_view_and_join",
        sql: "CREATE TABLE rt3 (id INT PRIMARY KEY, tenant VARCHAR(10), amt INT);
              CREATE TABLE rt3_meta (id INT PRIMARY KEY, note VARCHAR(10));
              INSERT INTO rt3 VALUES (1, 'a', 10), (2, 'b', 20), (3, 'a', 30);
              INSERT INTO rt3_meta VALUES (1, 'm1'), (2, 'm2'), (3, 'm3');
              GO
              CREATE VIEW v_rt3 AS SELECT r.id, r.amt, m.note FROM rt3 r JOIN rt3_meta m ON m.id = r.id;
              GO
              CREATE FUNCTION dbo.fn_rls3(@tenant VARCHAR(10)) RETURNS TABLE WITH SCHEMABINDING AS
              RETURN SELECT 1 AS ok WHERE @tenant = 'a';
              GO
              CREATE SECURITY POLICY dbo.pol_rt3
              ADD FILTER PREDICATE dbo.fn_rls3(tenant) ON dbo.rt3
              WITH (STATE = ON);
              GO
              SELECT id, amt, note FROM v_rt3 ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "ddm_masked_vs_unmask",
        sql: "CREATE TABLE ddm_t (
                  id INT PRIMARY KEY,
                  email VARCHAR(50) MASKED WITH (FUNCTION = 'email()'),
                  secret VARCHAR(20) MASKED WITH (FUNCTION = 'default()'),
                  phone VARCHAR(20) MASKED WITH (FUNCTION = 'partial(2, \"XXXX\", 2)')
              );
              INSERT INTO ddm_t VALUES (1, 'alice@example.com', 'topsecret', '5551234567');
              CREATE USER reader WITHOUT LOGIN;
              GRANT SELECT ON dbo.ddm_t TO reader;
              EXECUTE AS USER = 'reader';
              DECLARE @e1 VARCHAR(50), @s1 VARCHAR(20), @p1 VARCHAR(20);
              SELECT @e1 = email, @s1 = secret, @p1 = phone FROM dbo.ddm_t WHERE id = 1;
              REVERT;
              GRANT UNMASK TO reader;
              EXECUTE AS USER = 'reader';
              DECLARE @e2 VARCHAR(50), @s2 VARCHAR(20), @p2 VARCHAR(20);
              SELECT @e2 = email, @s2 = secret, @p2 = phone FROM dbo.ddm_t WHERE id = 1;
              REVERT;
              SELECT @e1, @s1, @p1, @e2, @s2, @p2;",
        ordered: true,
    },
    MegaCase {
        name: "view_group_by_having_outer_where",
        sql: "CREATE TABLE vt6 (grp VARCHAR(5), v INT);
              INSERT INTO vt6 VALUES ('a', 10), ('a', 20), ('b', 5), ('c', 100);
              GO
              CREATE VIEW v_agg AS SELECT grp, SUM(v) AS total FROM vt6 GROUP BY grp HAVING SUM(v) >= 20;
              GO
              SELECT grp, total FROM v_agg WHERE total < 100 ORDER BY grp;",
        ordered: true,
    },
    MegaCase {
        name: "schemabound_view_blocks_drop_table_3729",
        sql: "CREATE TABLE vt7 (id INT PRIMARY KEY);
              GO
              CREATE VIEW v_sb WITH SCHEMABINDING AS SELECT id FROM dbo.vt7;
              GO
              DROP TABLE dbo.vt7;",
        ordered: true,
    },
    MegaCase {
        name: "sp_refreshview_after_alter_table",
        sql: "CREATE TABLE vt8 (id INT PRIMARY KEY, a INT);
              INSERT INTO vt8 VALUES (1, 10);
              GO
              CREATE VIEW v_ref AS SELECT * FROM dbo.vt8;
              GO
              ALTER TABLE dbo.vt8 ADD b INT NOT NULL DEFAULT 77;
              EXEC sp_refreshview N'dbo.v_ref';
              GO
              SELECT id, a, b FROM dbo.v_ref;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_views_cte_rls_ddm_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "VIEWS / CTE / RLS / DDM MATRIX",
        VIEWS_CTE_RLS_DDM_CASES,
        "tsql_lite_vcrd",
    ));
}

// ── Family 11: Sequences, Synonyms, Extended Properties, Spatial/HID ─────

const SPATIAL_SEQ_SYN_EXTPROP_CASES: &[MegaCase] = &[
    MegaCase {
        name: "sequence_basic_start_increment",
        sql: "CREATE SEQUENCE dbo.seq1 AS INT START WITH 10 INCREMENT BY 5;
              SELECT NEXT VALUE FOR dbo.seq1, NEXT VALUE FOR dbo.seq1, NEXT VALUE FOR dbo.seq1;",
        ordered: true,
    },
    MegaCase {
        name: "sequence_cycle_wraps_around",
        sql: "CREATE SEQUENCE dbo.seq_c AS INT START WITH 1 INCREMENT BY 1 MINVALUE 1 MAXVALUE 3 CYCLE;
              SELECT NEXT VALUE FOR dbo.seq_c, NEXT VALUE FOR dbo.seq_c, NEXT VALUE FOR dbo.seq_c, NEXT VALUE FOR dbo.seq_c;",
        ordered: true,
    },
    MegaCase {
        name: "sequence_no_cycle_overflow_error",
        sql: "CREATE SEQUENCE dbo.seq_nc AS INT START WITH 1 INCREMENT BY 1 MINVALUE 1 MAXVALUE 2 NO CYCLE;
              DECLARE @a INT = NEXT VALUE FOR dbo.seq_nc;
              DECLARE @b INT = NEXT VALUE FOR dbo.seq_nc;
              SELECT NEXT VALUE FOR dbo.seq_nc;",
        ordered: true,
    },
    MegaCase {
        name: "sequence_alter_restart_with",
        sql: "CREATE SEQUENCE dbo.seq_r AS INT START WITH 1 INCREMENT BY 1;
              DECLARE @a INT = NEXT VALUE FOR dbo.seq_r;
              ALTER SEQUENCE dbo.seq_r RESTART WITH 50 INCREMENT BY 10;
              SELECT @a, NEXT VALUE FOR dbo.seq_r, NEXT VALUE FOR dbo.seq_r;",
        ordered: true,
    },
    MegaCase {
        name: "sequence_over_order_by",
        sql: "CREATE TABLE st1 (k INT PRIMARY KEY, name VARCHAR(10));
              INSERT INTO st1 VALUES (3, 'c'), (1, 'a'), (2, 'b');
              CREATE SEQUENCE dbo.seq_o AS INT START WITH 100 INCREMENT BY 1;
              SELECT NEXT VALUE FOR dbo.seq_o OVER (ORDER BY k) AS s, name FROM st1 ORDER BY k;",
        ordered: true,
    },
    MegaCase {
        name: "sequence_rollback_immunity",
        sql: "CREATE SEQUENCE dbo.seq_rb AS INT START WITH 1 INCREMENT BY 1;
              BEGIN TRANSACTION;
              DECLARE @a INT = NEXT VALUE FOR dbo.seq_rb;
              ROLLBACK TRANSACTION;
              SELECT @a, NEXT VALUE FOR dbo.seq_rb;",
        ordered: true,
    },
    MegaCase {
        name: "synonym_table_crud",
        sql: "CREATE TABLE syn_base (id INT PRIMARY KEY, v INT);
              CREATE SYNONYM dbo.syn_tbl FOR dbo.syn_base;
              INSERT INTO dbo.syn_tbl VALUES (1, 10), (2, 20);
              UPDATE dbo.syn_tbl SET v = 99 WHERE id = 2;
              DELETE FROM dbo.syn_tbl WHERE id = 1;
              SELECT id, v FROM dbo.syn_tbl ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "synonym_procedure_exec",
        sql: "CREATE PROCEDURE dbo.usp_syn_tgt @x INT AS SELECT @x * 5;
              GO
              CREATE SYNONYM dbo.syn_proc FOR dbo.usp_syn_tgt;
              EXEC dbo.syn_proc 6;",
        ordered: true,
    },
    MegaCase {
        name: "synonym_drop_and_missing_error",
        sql: "CREATE TABLE syn_b2 (id INT);
              CREATE SYNONYM dbo.syn_d FOR dbo.syn_b2;
              DROP SYNONYM dbo.syn_d;
              SELECT * FROM dbo.syn_d;",
        ordered: true,
    },
    MegaCase {
        name: "extended_property_add_list_update_drop",
        sql: "CREATE TABLE ep_t (id INT PRIMARY KEY, name VARCHAR(10));
              EXEC sp_addextendedproperty @name = N'MS_Description', @value = N'desc1', @level0type = N'SCHEMA', @level0name = N'dbo', @level1type = N'TABLE', @level1name = N'ep_t';
              EXEC sp_addextendedproperty @name = N'MS_Description', @value = N'col1', @level0type = N'SCHEMA', @level0name = N'dbo', @level1type = N'TABLE', @level1name = N'ep_t', @level2type = N'COLUMN', @level2name = N'name';
              DECLARE @v1 NVARCHAR(50) = (SELECT CAST(value AS NVARCHAR(50)) FROM fn_listextendedproperty(N'MS_Description', N'SCHEMA', N'dbo', N'TABLE', N'ep_t', NULL, NULL));
              EXEC sp_updateextendedproperty @name = N'MS_Description', @value = N'desc2', @level0type = N'SCHEMA', @level0name = N'dbo', @level1type = N'TABLE', @level1name = N'ep_t';
              DECLARE @v2 NVARCHAR(50) = (SELECT CAST(value AS NVARCHAR(50)) FROM fn_listextendedproperty(N'MS_Description', N'SCHEMA', N'dbo', N'TABLE', N'ep_t', NULL, NULL));
              EXEC sp_dropextendedproperty @name = N'MS_Description', @level0type = N'SCHEMA', @level0name = N'dbo', @level1type = N'TABLE', @level1name = N'ep_t';
              DECLARE @c_after INT = (SELECT COUNT(*) FROM fn_listextendedproperty(N'MS_Description', N'SCHEMA', N'dbo', N'TABLE', N'ep_t', NULL, NULL));
              SELECT @v1, @v2, @c_after;",
        ordered: true,
    },
    MegaCase {
        name: "geometry_point_area_distance_astext",
        sql: "DECLARE @p1 GEOMETRY = GEOMETRY::STGeomFromText('POINT(0 0)', 0);
              DECLARE @p2 GEOMETRY = GEOMETRY::STGeomFromText('POINT(3 4)', 0);
              DECLARE @poly GEOMETRY = GEOMETRY::STGeomFromText('POLYGON((0 0, 4 0, 4 3, 0 3, 0 0))', 0);
              SELECT @p1.STAsText(), @p1.STDistance(@p2), @poly.STArea();",
        ordered: true,
    },
    MegaCase {
        name: "hierarchyid_root_parse_level",
        sql: "DECLARE @r HIERARCHYID = HIERARCHYID::GetRoot();
              DECLARE @c HIERARCHYID = HIERARCHYID::Parse('/1/2/3/');
              SELECT @r.ToString(), @c.ToString(), @c.GetLevel();",
        ordered: true,
    },
    MegaCase {
        name: "catalog_sys_sequences_synonyms_extprops",
        sql: "CREATE TABLE cat_t (id INT PRIMARY KEY);
              CREATE SEQUENCE dbo.cat_seq AS INT START WITH 1 INCREMENT BY 1;
              CREATE SYNONYM dbo.cat_syn FOR dbo.cat_t;
              EXEC sp_addextendedproperty @name = N'Tag', @value = N'v1', @level0type = N'SCHEMA', @level0name = N'dbo', @level1type = N'TABLE', @level1name = N'cat_t';
              SELECT (SELECT COUNT(*) FROM sys.sequences WHERE name = 'cat_seq'),
                     (SELECT COUNT(*) FROM sys.synonyms WHERE name = 'cat_syn'),
                     (SELECT COUNT(*) FROM sys.extended_properties WHERE name = 'Tag');",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_spatial_seq_syn_extprop_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "SPATIAL / SEQUENCE / SYNONYM / EXTPROP MATRIX",
        SPATIAL_SEQ_SYN_EXTPROP_CASES,
        "tsql_lite_ssse",
    ));
}

// ── Family 12: Verified parity gaps (v0.3.68) ────────────────────────────

const VERIFIED_GAPS_CASES: &[MegaCase] = &[
    MegaCase {
        name: "scope_identity_is_numeric_38_0",
        sql: "CREATE TABLE id_meta (id INT IDENTITY(1,1) PRIMARY KEY, v INT);
              INSERT INTO id_meta (v) VALUES (10);
              SELECT SQL_VARIANT_PROPERTY(SCOPE_IDENTITY(), 'BaseType'),
                     SQL_VARIANT_PROPERTY(SCOPE_IDENTITY(), 'Precision'),
                     SQL_VARIANT_PROPERTY(SCOPE_IDENTITY(), 'Scale');",
        ordered: true,
    },
    MegaCase {
        name: "distinct_groupby_unprojected_orderby_msg_145",
        sql: "CREATE TABLE g_d (grp INT, v INT);
              INSERT INTO g_d VALUES (1,10),(2,20);
              SELECT DISTINCT grp FROM g_d GROUP BY grp ORDER BY SUM(v) DESC;",
        ordered: true,
    },
    MegaCase {
        name: "groupby_window_unprojected_orderby",
        sql: "CREATE TABLE g_w (grp INT, v INT);
              INSERT INTO g_w VALUES (1,10),(1,20),(2,5),(2,100),(3,15);
              SELECT grp, ROW_NUMBER() OVER (ORDER BY grp) AS rn FROM g_w GROUP BY grp ORDER BY SUM(v) DESC;",
        ordered: true,
    },
    MegaCase {
        name: "groupby_grouping_sets_unprojected_orderby",
        sql: "CREATE TABLE g_gs (grp INT, sub INT, v INT);
              INSERT INTO g_gs VALUES (1,1,10),(1,2,20),(2,1,5),(2,2,100),(3,1,15);
              SELECT grp, sub FROM g_gs GROUP BY GROUPING SETS ((grp), (grp, sub)) ORDER BY SUM(v) DESC, grp, sub;",
        ordered: true,
    },
    MegaCase {
        name: "scalar_subquery_2_cols_exec_catchable_116",
        sql: "BEGIN TRY
                  EXEC(N'SELECT (SELECT 1, 2)');
              END TRY
              BEGIN CATCH
                  SELECT ERROR_NUMBER();
              END CATCH;",
        ordered: true,
    },
    MegaCase {
        name: "scalar_subquery_2_cols_direct_uncatchable_116",
        sql: "BEGIN TRY
                  SELECT (SELECT 1, 2);
              END TRY
              BEGIN CATCH
                  SELECT ERROR_NUMBER();
              END CATCH;",
        ordered: true,
    },
    MegaCase {
        name: "raiserror_format_sev_state_msg",
        sql: "BEGIN TRY
                  RAISERROR(N'err %s=%d', 16, 7, N'x', 42);
              END TRY
              BEGIN CATCH
                  SELECT ERROR_NUMBER(), ERROR_SEVERITY(), ERROR_STATE(), ERROR_MESSAGE();
              END CATCH;",
        ordered: true,
    },
    MegaCase {
        name: "spatial_linestring_contains_within_intersects_buffer",
        sql: "DECLARE @ls GEOMETRY = GEOMETRY::STGeomFromText('LINESTRING(0 0, 3 4)', 0);
              DECLARE @p GEOMETRY = GEOMETRY::STGeomFromText('POINT(1 1)', 0);
              DECLARE @poly GEOMETRY = GEOMETRY::STGeomFromText('POLYGON((0 0, 4 0, 4 3, 0 3, 0 0))', 0);
              SELECT @ls.STLength(),
                     @poly.STContains(@p),
                     @p.STWithin(@poly),
                     @poly.STIntersects(@p),
                     ROUND(@p.STBuffer(1).STArea(), 2);",
        ordered: true,
    },
    MegaCase {
        name: "xml_namespace_predicate_and_modify_attr",
        sql: "DECLARE @x XML = '<root xmlns:n=\"urn:t\"><n:item id=\"1\">a</n:item><n:item id=\"2\">b</n:item></root>';
              DECLARE @xa XML = '<r id=\"1\">x</r>';
              SET @xa.modify('replace value of (/r/@id)[1] with \"99\"');
              SELECT @x.value('declare namespace n=\"urn:t\"; (/root/n:item[@id=\"2\"])[1]', 'NVARCHAR(10)'),
                     @xa.value('(/r/@id)[1]', 'INT');",
        ordered: true,
    },
    MegaCase {
        name: "xml_schema_namespace_missing_msg_6314",
        sql: "SELECT XML_SCHEMA_NAMESPACE(N'dbo', N'no_such_coll');",
        ordered: true,
    },
    MegaCase {
        name: "collation_latin_digraphs_ss_ae",
        sql: "SELECT CASE WHEN N'ss' COLLATE Latin1_General_CI_AS = N'ß' COLLATE Latin1_General_CI_AS THEN 1 ELSE 0 END,
                     CASE WHEN N'ae' COLLATE Latin1_General_CI_AS = N'æ' COLLATE Latin1_General_CI_AS THEN 1 ELSE 0 END,
                     CASE WHEN N'ss' COLLATE Latin1_General_BIN = N'ß' COLLATE Latin1_General_BIN THEN 1 ELSE 0 END;",
        ordered: true,
    },
    MegaCase {
        name: "sequence_over_order_by_wrapped_exprs",
        sql: "CREATE TABLE st_w (k INT PRIMARY KEY, name VARCHAR(10));
              INSERT INTO st_w VALUES (3,'c'),(1,'a'),(2,'b');
              CREATE SEQUENCE dbo.seq_w AS INT START WITH 100 INCREMENT BY 1;
              SELECT CAST(NEXT VALUE FOR dbo.seq_w OVER (ORDER BY k) AS INT) AS s_cast, name FROM st_w ORDER BY name DESC;",
        ordered: true,
    },
    MegaCase {
        name: "sequence_over_order_by_arithmetic_wrap",
        sql: "CREATE TABLE st_w2 (k INT PRIMARY KEY, name VARCHAR(10));
              INSERT INTO st_w2 VALUES (3,'c'),(1,'a'),(2,'b');
              CREATE SEQUENCE dbo.seq_w2 AS INT START WITH 100 INCREMENT BY 1;
              SELECT 1000 + NEXT VALUE FOR dbo.seq_w2 OVER (ORDER BY k) AS s_add, name FROM st_w2 ORDER BY name DESC;",
        ordered: true,
    },
    MegaCase {
        name: "identity_and_ident_current_numeric_38_0",
        sql: "CREATE TABLE id_all (id INT IDENTITY(1,1) PRIMARY KEY, v INT);
              INSERT INTO id_all (v) VALUES (1);
              SELECT SQL_VARIANT_PROPERTY(@@IDENTITY, 'BaseType'),
                     SQL_VARIANT_PROPERTY(@@IDENTITY, 'Precision'),
                     SQL_VARIANT_PROPERTY(@@IDENTITY, 'Scale'),
                     SQL_VARIANT_PROPERTY(IDENT_CURRENT('dbo.id_all'), 'BaseType'),
                     SQL_VARIANT_PROPERTY(IDENT_CURRENT('dbo.id_all'), 'Precision'),
                     SQL_VARIANT_PROPERTY(IDENT_CURRENT('dbo.id_all'), 'Scale');",
        ordered: true,
    },
    MegaCase {
        name: "ident_current_empty_table_returns_seed",
        sql: "CREATE TABLE id_emp (id INT IDENTITY(5,2) PRIMARY KEY, v INT);
              SELECT IDENT_CURRENT('dbo.id_emp'), IDENT_SEED('dbo.id_emp'), IDENT_INCR('dbo.id_emp');",
        ordered: true,
    },
    MegaCase {
        name: "sql_variant_property_datetime_and_numeric_basetypes",
        sql: "SELECT SQL_VARIANT_PROPERTY(CAST('2026-01-01' AS DATETIME), 'BaseType'),
                     SQL_VARIANT_PROPERTY(CAST('2026-01-01' AS DATETIME2), 'BaseType'),
                     SQL_VARIANT_PROPERTY(CAST(1 AS NUMERIC(10,2)), 'BaseType'),
                     SQL_VARIANT_PROPERTY(CAST(1 AS DECIMAL(10,2)), 'BaseType');",
        ordered: true,
    },
    MegaCase {
        name: "for_xml_datetime_iso8601_t_separator",
        sql: "SELECT CAST(1 AS BIT) AS b, CAST('2026-03-09 14:05:06' AS DATETIME) AS d FOR XML PATH('r');",
        ordered: true,
    },
    MegaCase {
        name: "for_json_datetime_iso8601_t_separator",
        sql: "SELECT CAST(1 AS BIT) AS b, CAST('2026-03-09 14:05:06' AS DATETIME) AS d FOR JSON PATH;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_verified_gaps_v0368_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "VERIFIED PARITY GAPS (v0.3.68) MATRIX",
        VERIFIED_GAPS_CASES,
        "tsql_lite_vg68",
    ));
}

// ── Family 13: PIVOT / UNPIVOT edge cases ────────────────────────────────

const PIVOT_UNPIVOT_CASES: &[MegaCase] = &[
    MegaCase {
        name: "pivot_sum_basic_with_nulls_and_missing",
        sql: "CREATE TABLE pv1 (dept VARCHAR(10), q VARCHAR(4), amt INT NULL);
              INSERT INTO pv1 VALUES ('A','Q1',10),('A','Q1',20),('A','Q2',NULL),('B','Q1',5);
              SELECT dept, Q1, Q2, Q3
              FROM (SELECT dept, q, amt FROM pv1) s
              PIVOT (SUM(amt) FOR q IN (Q1, Q2, Q3)) p
              ORDER BY dept;",
        ordered: true,
    },
    MegaCase {
        name: "pivot_count_ignores_nulls",
        sql: "CREATE TABLE pv2 (grp VARCHAR(10), k VARCHAR(4), v INT NULL);
              INSERT INTO pv2 VALUES ('X','A',1),('X','A',NULL),('X','B',NULL),('Y','A',5);
              SELECT grp, A, B
              FROM (SELECT grp, k, v FROM pv2) s
              PIVOT (COUNT(v) FOR k IN (A, B)) p
              ORDER BY grp;",
        ordered: true,
    },
    MegaCase {
        name: "pivot_max_strings",
        sql: "CREATE TABLE pv3 (id INT, tag VARCHAR(5), lbl VARCHAR(10) NULL);
              INSERT INTO pv3 VALUES (1,'a','foo'),(1,'a','zoo'),(1,'b','bar'),(2,'b',NULL);
              SELECT id, a, b
              FROM (SELECT id, tag, lbl FROM pv3) s
              PIVOT (MAX(lbl) FOR tag IN (a, b)) p
              ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "pivot_empty_source",
        sql: "CREATE TABLE pv4 (dept VARCHAR(10), q VARCHAR(4), amt INT);
              SELECT dept, Q1, Q2
              FROM (SELECT dept, q, amt FROM pv4) s
              PIVOT (SUM(amt) FOR q IN (Q1, Q2)) p;",
        ordered: true,
    },
    MegaCase {
        name: "unpivot_drops_null_values",
        sql: "CREATE TABLE up1 (id INT, q1 INT NULL, q2 INT NULL, q3 INT NULL);
              INSERT INTO up1 VALUES (1, 10, NULL, 30), (2, NULL, NULL, NULL), (3, 5, 6, 7);
              SELECT id, qtr, val
              FROM up1
              UNPIVOT (val FOR qtr IN (q1, q2, q3)) u
              ORDER BY id, qtr;",
        ordered: true,
    },
    MegaCase {
        name: "pivot_then_unpivot_roundtrip",
        sql: "CREATE TABLE pu1 (k VARCHAR(5), c VARCHAR(5), v INT);
              INSERT INTO pu1 VALUES ('r1','x',10),('r1','y',20),('r2','x',30);
              WITH p AS (
                  SELECT k, x, y FROM pu1 PIVOT (SUM(v) FOR c IN (x, y)) pt
              )
              SELECT k, c, v FROM p UNPIVOT (v FOR c IN (x, y)) ut ORDER BY k, c;",
        ordered: true,
    },
    MegaCase {
        name: "pivot_coalesce_outer_projection",
        sql: "CREATE TABLE pv5 (dept VARCHAR(10), q VARCHAR(4), amt INT);
              INSERT INTO pv5 VALUES ('A','Q1',10),('B','Q2',25);
              SELECT dept, ISNULL(Q1, 0) AS q1, ISNULL(Q2, 0) AS q2
              FROM pv5
              PIVOT (SUM(amt) FOR q IN (Q1, Q2)) p
              ORDER BY dept;",
        ordered: true,
    },
    MegaCase {
        name: "pivot_numeric_column_values_bracketed",
        sql: "CREATE TABLE pv6 (grp VARCHAR(5), yr INT, amt INT);
              INSERT INTO pv6 VALUES ('A',2024,10),('A',2025,20),('B',2024,30);
              SELECT grp, [2024], [2025]
              FROM pv6
              PIVOT (SUM(amt) FOR yr IN ([2024], [2025])) p
              ORDER BY grp;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_pivot_unpivot_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "PIVOT / UNPIVOT MATRIX",
        PIVOT_UNPIVOT_CASES,
        "tsql_lite_piv",
    ));
}

// ── Family 14: MERGE corner cases ────────────────────────────────────────

const MERGE_EDGE_CASES: &[MegaCase] = &[
    MegaCase {
        name: "merge_full_upsert_delete_with_output_action",
        sql: "CREATE TABLE mt1 (id INT PRIMARY KEY, v INT);
              CREATE TABLE ms1 (id INT PRIMARY KEY, v INT);
              INSERT INTO mt1 VALUES (1, 10), (2, 20), (3, 30);
              INSERT INTO ms1 VALUES (2, 200), (4, 400);
              DECLARE @log TABLE (act VARCHAR(10), id INT, old_v INT NULL, new_v INT NULL);
              MERGE mt1 AS t
              USING ms1 AS s ON t.id = s.id
              WHEN MATCHED THEN UPDATE SET t.v = s.v
              WHEN NOT MATCHED BY TARGET THEN INSERT (id, v) VALUES (s.id, s.v)
              WHEN NOT MATCHED BY SOURCE THEN DELETE
              OUTPUT $action, COALESCE(inserted.id, deleted.id), deleted.v, inserted.v INTO @log;
              SELECT act, id, old_v, new_v FROM @log ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "merge_matched_and_guard_branches",
        sql: "CREATE TABLE mt2 (id INT PRIMARY KEY, v INT, active BIT);
              INSERT INTO mt2 VALUES (1, 10, 1), (2, 20, 0), (3, 30, 1);
              MERGE mt2 AS t
              USING (VALUES (1, 100), (2, 200), (3, 0)) AS s(id, v)
              ON t.id = s.id
              WHEN MATCHED AND s.v = 0 THEN DELETE
              WHEN MATCHED AND t.active = 1 THEN UPDATE SET t.v = s.v;
              SELECT id, v, active FROM mt2 ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "merge_into_empty_target_and_rowcount",
        sql: "CREATE TABLE mt3 (id INT PRIMARY KEY, v INT);
              MERGE mt3 AS t
              USING (VALUES (1, 10), (2, 20)) AS s(id, v)
              ON t.id = s.id
              WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v);
              DECLARE @rc INT = @@ROWCOUNT;
              SELECT @rc, COUNT(*) FROM mt3;",
        ordered: true,
    },
    MegaCase {
        name: "merge_duplicate_target_match_error_8672",
        sql: "CREATE TABLE mt4 (id INT PRIMARY KEY, v INT);
              CREATE TABLE ms4 (id INT, v INT);
              INSERT INTO mt4 VALUES (1, 10);
              INSERT INTO ms4 VALUES (1, 20), (1, 30);
              MERGE mt4 AS t
              USING ms4 AS s ON t.id = s.id
              WHEN MATCHED THEN UPDATE SET t.v = s.v;",
        ordered: true,
    },
    MegaCase {
        name: "merge_not_matched_by_source_and_guard",
        sql: "CREATE TABLE mt5 (id INT PRIMARY KEY, v INT, flag VARCHAR(10));
              INSERT INTO mt5 VALUES (1, 10, 'keep'), (2, 20, 'drop'), (3, 30, 'keep');
              MERGE mt5 AS t
              USING (VALUES (1, 99)) AS s(id, v)
              ON t.id = s.id
              WHEN MATCHED THEN UPDATE SET t.v = s.v
              WHEN NOT MATCHED BY SOURCE AND t.flag = 'drop' THEN DELETE
              WHEN NOT MATCHED BY SOURCE AND t.flag = 'keep' THEN UPDATE SET t.v = -t.v;
              SELECT id, v, flag FROM mt5 ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "merge_missing_semicolon_error_10713",
        sql: "CREATE TABLE mt6 (id INT PRIMARY KEY, v INT);
              MERGE mt6 AS t USING (VALUES (1, 1)) AS s(id, v) ON t.id = s.id
              WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v)
              SELECT * FROM mt6;",
        ordered: true,
    },
    MegaCase {
        name: "merge_self_table_source_and_target",
        sql: "CREATE TABLE mt7 (id INT PRIMARY KEY, v INT);
              INSERT INTO mt7 VALUES (1, 10), (2, 20);
              MERGE mt7 AS t
              USING (SELECT id, v + 5 AS nv FROM mt7) AS s ON t.id = s.id
              WHEN MATCHED THEN UPDATE SET t.v = s.nv;
              SELECT id, v FROM mt7 ORDER BY id;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_merge_edge_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "MERGE EDGE CASES MATRIX",
        MERGE_EDGE_CASES,
        "tsql_lite_mrg",
    ));
}

// ── Family 15: AT TIME ZONE / DATETIMEOFFSET / DST ───────────────────────

const TIMEZONE_DST_CASES: &[MegaCase] = &[
    MegaCase {
        name: "at_time_zone_utc_to_eastern_winter_and_summer",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2026-01-15 12:00:00' AS DATETIME2) AT TIME ZONE 'UTC' AT TIME ZONE 'Eastern Standard Time', 127),
                     CONVERT(VARCHAR(40), CAST('2026-07-15 12:00:00' AS DATETIME2) AT TIME ZONE 'UTC' AT TIME ZONE 'Eastern Standard Time', 127);",
        ordered: true,
    },
    MegaCase {
        name: "at_time_zone_pacific_spring_forward_dst",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2026-03-08 09:59:00' AS DATETIME2) AT TIME ZONE 'UTC' AT TIME ZONE 'Pacific Standard Time', 127),
                     CONVERT(VARCHAR(40), CAST('2026-03-08 10:00:00' AS DATETIME2) AT TIME ZONE 'UTC' AT TIME ZONE 'Pacific Standard Time', 127);",
        ordered: true,
    },
    MegaCase {
        name: "at_time_zone_eastern_fall_back_dst",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2026-11-01 05:30:00' AS DATETIME2) AT TIME ZONE 'UTC' AT TIME ZONE 'Eastern Standard Time', 127),
                     CONVERT(VARCHAR(40), CAST('2026-11-01 06:30:00' AS DATETIME2) AT TIME ZONE 'UTC' AT TIME ZONE 'Eastern Standard Time', 127);",
        ordered: true,
    },
    MegaCase {
        name: "switchoffset_and_todatetimeoffset",
        sql: "DECLARE @d DATETIME2 = '2026-06-01 10:00:00';
              DECLARE @dto DATETIMEOFFSET = TODATETIMEOFFSET(@d, '+02:00');
              SELECT CONVERT(VARCHAR(40), @dto, 127),
                     CONVERT(VARCHAR(40), SWITCHOFFSET(@dto, '-05:00'), 127);",
        ordered: true,
    },
    MegaCase {
        name: "datetimeoffset_datediff_and_comparison",
        sql: "DECLARE @a DATETIMEOFFSET = '2026-06-01 12:00:00 +00:00';
              DECLARE @b DATETIMEOFFSET = '2026-06-01 08:00:00 -04:00';
              DECLARE @c DATETIMEOFFSET = '2026-06-01 10:00:00 -04:00';
              SELECT CASE WHEN @a = @b THEN 1 ELSE 0 END,
                     CASE WHEN @a < @c THEN 1 ELSE 0 END,
                     DATEDIFF(hour, @b, @c);",
        ordered: true,
    },
    MegaCase {
        name: "datetimeoffset_datepart_tzoffset",
        sql: "DECLARE @a DATETIMEOFFSET = '2026-06-01 12:00:00 -05:30';
              SELECT DATEPART(TZOFFSET, @a), DATEPART(hour, @a);",
        ordered: true,
    },
    MegaCase {
        name: "at_time_zone_invalid_name_error",
        sql: "SELECT CAST('2026-01-01' AS DATETIME2) AT TIME ZONE 'No Such Zone';",
        ordered: true,
    },
    MegaCase {
        name: "datetimeoffset_from_parts",
        sql: "SELECT CONVERT(VARCHAR(40), DATETIMEOFFSETFROMPARTS(2026, 3, 9, 14, 5, 6, 0, -4, 0, 0), 127);",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_timezone_dst_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "AT TIME ZONE / DST / DATETIMEOFFSET MATRIX",
        TIMEZONE_DST_CASES,
        "tsql_lite_tz",
    ));
}

// ── Family 16: Binary / Money / Real / SQL_VARIANT / Padding / 2628 ──────

const BINARY_MONEY_VARIANT_CASES: &[MegaCase] = &[
    MegaCase {
        name: "binary_fixed_padding_and_datalength",
        sql: "DECLARE @b BINARY(4) = 0xAB;
              DECLARE @vb VARBINARY(4) = 0xAB;
              SELECT CONVERT(VARCHAR(20), @b, 1), DATALENGTH(@b),
                     CONVERT(VARCHAR(20), @vb, 1), DATALENGTH(@vb);",
        ordered: true,
    },
    MegaCase {
        name: "convert_hex_styles_1_and_2",
        sql: "SELECT CONVERT(VARCHAR(20), 0x0A1BFF, 1),
                     CONVERT(VARCHAR(20), 0x0A1BFF, 2),
                     CONVERT(VARBINARY(10), '0x0A1BFF', 1),
                     CONVERT(VARBINARY(10), '0A1BFF', 2);",
        ordered: true,
    },
    MegaCase {
        name: "money_smallmoney_arithmetic_and_round",
        sql: "DECLARE @m1 MONEY = 10.5555, @m2 MONEY = 2.0000;
              DECLARE @sm SMALLMONEY = 100.25;
              SELECT @m1 + @m2, @m1 - @sm, CAST(@m1 AS DECIMAL(10,2)), ROUND(@m1, 2);",
        ordered: true,
    },
    MegaCase {
        name: "real_float_special_comparisons",
        sql: "DECLARE @r REAL = 1.5, @f FLOAT = 1.5;
              SELECT CASE WHEN @r = @f THEN 1 ELSE 0 END,
                     ROUND(CAST(1.2345 AS FLOAT), 2),
                     SQRT(CAST(9 AS REAL));",
        ordered: true,
    },
    MegaCase {
        name: "sql_variant_mixed_column_properties",
        sql: "CREATE TABLE svt (id INT PRIMARY KEY, v SQL_VARIANT);
              INSERT INTO svt VALUES (1, CAST(42 AS INT));
              INSERT INTO svt VALUES (2, CAST('hi' AS VARCHAR(10)));
              INSERT INTO svt VALUES (3, CAST(1.25 AS DECIMAL(8,2)));
              SELECT id,
                     SQL_VARIANT_PROPERTY(v, 'BaseType'),
                     SQL_VARIANT_PROPERTY(v, 'Scale')
              FROM svt ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "sql_variant_property_maxlength",
        sql: "SELECT SQL_VARIANT_PROPERTY(CAST(42 AS INT), 'MaxLength'),
                     SQL_VARIANT_PROPERTY(CAST(42 AS BIGINT), 'MaxLength'),
                     SQL_VARIANT_PROPERTY(CAST(1 AS BIT), 'MaxLength'),
                     SQL_VARIANT_PROPERTY(CAST('abc' AS VARCHAR(10)), 'MaxLength');",
        ordered: true,
    },
    MegaCase {
        name: "len_with_trailing_tab_vs_space",
        sql: "SELECT LEN('ab   '), LEN('ab' + CHAR(9)), DATALENGTH('ab' + CHAR(9)), LEN(N'ab   '), DATALENGTH(N'ab   ');",
        ordered: true,
    },
    MegaCase {
        name: "string_truncation_msg_2628",
        sql: "CREATE TABLE tr1 (s VARCHAR(3));
              INSERT INTO tr1 VALUES ('abcdef');",
        ordered: true,
    },
    MegaCase {
        name: "binary_truncation_msg_2628",
        sql: "CREATE TABLE tr2 (b VARBINARY(2));
              INSERT INTO tr2 VALUES (0x01020304);",
        ordered: true,
    },
    MegaCase {
        name: "char_vs_varchar_equality_and_trailing_space_like",
        sql: "DECLARE @c CHAR(5) = 'ab';
              DECLARE @v VARCHAR(10) = 'ab';
              SELECT CASE WHEN @c = @v THEN 1 ELSE 0 END,
                     CASE WHEN @c LIKE 'ab' THEN 1 ELSE 0 END,
                     CASE WHEN @c LIKE 'ab   ' THEN 1 ELSE 0 END;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_binary_money_variant_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "BINARY / MONEY / REAL / SQL_VARIANT / 2628 MATRIX",
        BINARY_MONEY_VARIANT_CASES,
        "tsql_lite_bmv",
    ));
}

// ── Family 17: DDL triggers, INSTEAD OF, ALTER SCHEMA, WITH RESULT SETS ──

const DDL_TRIGGER_INSTEAD_OF_CASES: &[MegaCase] = &[
    MegaCase {
        name: "ddl_trigger_captures_eventdata_create_table",
        sql: "CREATE TABLE ddl_log (ev VARCHAR(50), obj VARCHAR(50));
              GO
              CREATE TRIGGER tr_ddl_log ON DATABASE FOR CREATE_TABLE AS
              BEGIN
                  DECLARE @x XML = EVENTDATA();
                  INSERT INTO dbo.ddl_log (ev, obj)
                  VALUES (
                      @x.value('(/EVENT_INSTANCE/EventType)[1]', 'VARCHAR(50)'),
                      @x.value('(/EVENT_INSTANCE/ObjectName)[1]', 'VARCHAR(50)')
                  );
              END;
              GO
              CREATE TABLE sample_tbl (id INT);
              GO
              SELECT ev, obj FROM dbo.ddl_log;",
        ordered: true,
    },
    MegaCase {
        name: "ddl_trigger_rollback_blocks_create_table",
        sql: "CREATE TRIGGER tr_ddl_block ON DATABASE FOR CREATE_TABLE AS
              BEGIN
                  IF EVENTDATA().value('(/EVENT_INSTANCE/ObjectName)[1]', 'VARCHAR(50)') = 'forbidden_tbl'
                      ROLLBACK;
              END;
              GO
              BEGIN TRY
                  CREATE TABLE forbidden_tbl (id INT);
              END TRY
              BEGIN CATCH
              END CATCH;
              SELECT CASE WHEN OBJECT_ID('dbo.forbidden_tbl') IS NULL THEN 0 ELSE 1 END;",
        ordered: true,
    },
    MegaCase {
        name: "instead_of_insert_trigger_on_view",
        sql: "CREATE TABLE io_base (id INT PRIMARY KEY, lbl VARCHAR(20));
              GO
              CREATE VIEW v_io AS SELECT id, lbl FROM io_base;
              GO
              CREATE TRIGGER tr_io_ins ON v_io INSTEAD OF INSERT AS
              BEGIN
                  INSERT INTO io_base (id, lbl) SELECT id, UPPER(lbl) FROM inserted;
              END;
              GO
              INSERT INTO v_io VALUES (1, 'hello'), (2, 'world');
              SELECT id, lbl FROM io_base ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "instead_of_delete_trigger_soft_deletes",
        sql: "CREATE TABLE io_soft (id INT PRIMARY KEY, is_deleted BIT NOT NULL DEFAULT 0);
              INSERT INTO io_soft VALUES (1, 0), (2, 0);
              GO
              CREATE TRIGGER tr_io_del ON io_soft INSTEAD OF DELETE AS
              BEGIN
                  UPDATE io_soft SET is_deleted = 1 WHERE id IN (SELECT id FROM deleted);
              END;
              GO
              DELETE FROM io_soft WHERE id = 1;
              SELECT id, is_deleted FROM io_soft ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "alter_schema_transfer_table",
        sql: "CREATE SCHEMA s_alt;
              GO
              CREATE TABLE dbo.mv_tbl (id INT PRIMARY KEY, v INT);
              INSERT INTO dbo.mv_tbl VALUES (1, 42);
              ALTER SCHEMA s_alt TRANSFER dbo.mv_tbl;
              SELECT id, v FROM s_alt.mv_tbl;",
        ordered: true,
    },
    MegaCase {
        name: "exec_with_result_sets_rename_and_cast",
        sql: "CREATE PROCEDURE dbo.usp_rs AS SELECT 1 AS a, 'ok' AS b;
              GO
              EXEC dbo.usp_rs WITH RESULT SETS ((id BIGINT, status VARCHAR(10)));",
        ordered: true,
    },
    MegaCase {
        name: "sp_describe_first_result_set_basic",
        sql: "CREATE TABLE drs_t (id INT NOT NULL, name NVARCHAR(20) NULL);
              SELECT name, is_nullable, system_type_name
              FROM sys.dm_exec_describe_first_result_set(N'SELECT id, name FROM dbo.drs_t', NULL, 0)
              ORDER BY column_ordinal;",
        ordered: true,
    },
    MegaCase {
        name: "exec_at_with_result_sets_none_empty",
        sql: "CREATE PROCEDURE dbo.usp_none AS DECLARE @x INT = 1;
              GO
              EXEC dbo.usp_none WITH RESULT SETS NONE;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_ddl_trigger_instead_of_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "DDL TRIGGER / INSTEAD OF / SCHEMA TRANSFER / RESULT SETS MATRIX",
        DDL_TRIGGER_INSTEAD_OF_CASES,
        "tsql_lite_ddl",
    ));
}

// ── Family 18: Verified 7 items (v0.3.71) ────────────────────────────────

const VERIFIED_7_V0371_CASES: &[MegaCase] = &[
    MegaCase {
        name: "declare_varbinary_truncates_on_fixed_limit",
        sql: "DECLARE @vb VARBINARY(2) = 0x01020304;
              SELECT CONVERT(VARCHAR(20), @vb, 1), DATALENGTH(@vb);",
        ordered: true,
    },
    MegaCase {
        name: "raiserror_star_width_and_precision",
        sql: "BEGIN TRY
                  RAISERROR(N'[%*.*s]', 16, 1, 6, 3, N'abcdef');
              END TRY
              BEGIN CATCH
                  SELECT ERROR_NUMBER(), ERROR_MESSAGE();
              END CATCH;",
        ordered: true,
    },
    MegaCase {
        name: "spatial_multipolygon_isvalid_union",
        sql: "DECLARE @mp GEOMETRY = GEOMETRY::STGeomFromText('MULTIPOLYGON(((0 0, 1 0, 1 1, 0 1, 0 0)), ((2 0, 3 0, 3 1, 2 1, 2 0)))', 0);
              DECLARE @a GEOMETRY = GEOMETRY::STGeomFromText('POLYGON((0 0, 2 0, 2 2, 0 2, 0 0))', 0);
              DECLARE @b GEOMETRY = GEOMETRY::STGeomFromText('POLYGON((1 0, 3 0, 3 2, 1 2, 1 0))', 0);
              SELECT @mp.STArea(), @mp.STIsValid(), @a.STUnion(@b).STArea();",
        ordered: true,
    },
    MegaCase {
        name: "for_xml_explicit_single_row_attr",
        sql: "SELECT 1 AS Tag, NULL AS Parent, 'hi' AS [Row!1!val] FOR XML EXPLICIT;",
        ordered: true,
    },
    MegaCase {
        name: "for_xml_explicit_nested_parent_child",
        sql: "SELECT 1 AS Tag, NULL AS Parent, 'p' AS [P!1!name], NULL AS [C!2!id]
              UNION ALL
              SELECT 2 AS Tag, 1 AS Parent, NULL, 7
              FOR XML EXPLICIT;",
        ordered: true,
    },
    MegaCase {
        name: "collation_greek_cyrillic_german_phonebook",
        sql: "SELECT CASE WHEN N'α' COLLATE Greek_CI_AS = N'Α' COLLATE Greek_CI_AS THEN 1 ELSE 0 END,
                     CASE WHEN N'я' COLLATE Cyrillic_General_CI_AS = N'Я' COLLATE Cyrillic_General_CI_AS THEN 1 ELSE 0 END,
                     CASE WHEN N'ß' COLLATE German_PhoneBook_CI_AS = N'ss' COLLATE German_PhoneBook_CI_AS THEN 1 ELSE 0 END;",
        ordered: true,
    },
    MegaCase {
        name: "legacy_lob_image_text_ntext_full_40kb",
        sql: "CREATE TABLE lob_t (i IMAGE, t TEXT, nt NTEXT);
              INSERT INTO lob_t VALUES (
                  CAST(REPLICATE(CAST('A' AS VARCHAR(MAX)), 40000) AS VARBINARY(MAX)),
                  REPLICATE(CAST('B' AS VARCHAR(MAX)), 40000),
                  REPLICATE(CAST(N'C' AS NVARCHAR(MAX)), 40000)
              );
              SELECT DATALENGTH(i), DATALENGTH(t), DATALENGTH(nt) FROM lob_t;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_verified_7_v0371_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "VERIFIED 7 ITEMS (v0.3.71) MATRIX",
        VERIFIED_7_V0371_CASES,
        "tsql_lite_v71",
    ));
}

// ── Family 19: Alias hiding across all clauses (v0.3.72) ─────────────────

const ALIAS_HIDES_ALL_CLAUSES_CASES: &[MegaCase] = &[
    MegaCase {
        name: "alias_hides_select_col_msg_4104",
        sql: "CREATE TABLE dbo.AhT (Id INT PRIMARY KEY, G INT, V INT);
              INSERT INTO dbo.AhT VALUES (1, 1, 10), (2, 1, 20);
              SELECT AhT.Id FROM dbo.AhT e2;",
        ordered: true,
    },
    MegaCase {
        name: "alias_hides_group_by_msg_4104",
        sql: "CREATE TABLE dbo.AhT (Id INT PRIMARY KEY, G INT, V INT);
              INSERT INTO dbo.AhT VALUES (1, 1, 10), (2, 1, 20);
              SELECT e.G, COUNT(*) FROM dbo.AhT e GROUP BY AhT.G;",
        ordered: true,
    },
    MegaCase {
        name: "alias_hides_qualified_wildcard_msg_107",
        sql: "CREATE TABLE dbo.AhT (Id INT PRIMARY KEY, G INT, V INT);
              INSERT INTO dbo.AhT VALUES (1, 1, 10), (2, 1, 20);
              SELECT AhT.* FROM dbo.AhT e;",
        ordered: true,
    },
    MegaCase {
        name: "alias_hides_window_qualified_wildcard_msg_107",
        sql: "CREATE TABLE dbo.AhT (Id INT PRIMARY KEY, G INT, V INT);
              INSERT INTO dbo.AhT VALUES (1, 1, 10), (2, 1, 20);
              SELECT AhT.*, ROW_NUMBER() OVER (ORDER BY e.Id) FROM dbo.AhT e;",
        ordered: true,
    },
    MegaCase {
        name: "alias_hides_update_output_wildcard_msg_107",
        sql: "CREATE TABLE dbo.AhT (Id INT PRIMARY KEY, G INT, V INT);
              INSERT INTO dbo.AhT VALUES (1, 1, 10), (2, 1, 20);
              UPDATE e SET e.V = 99 OUTPUT AhT.* FROM dbo.AhT e WHERE e.Id = 1;",
        ordered: true,
    },
    MegaCase {
        name: "alias_hides_isnull_arg_msg_4104",
        sql: "CREATE TABLE dbo.AhT (Id INT PRIMARY KEY, G INT, V INT);
              INSERT INTO dbo.AhT VALUES (1, 1, 10), (2, 1, 20);
              SELECT ISNULL(AhT.V, 0) FROM dbo.AhT e;",
        ordered: true,
    },
    MegaCase {
        name: "alias_hides_where_col_msg_4104",
        sql: "CREATE TABLE dbo.AhT (Id INT PRIMARY KEY, G INT, V INT);
              INSERT INTO dbo.AhT VALUES (1, 1, 10), (2, 1, 20);
              SELECT e.Id FROM dbo.AhT e WHERE AhT.Id = 1;",
        ordered: true,
    },
    MegaCase {
        name: "alias_positive_wildcard_via_alias",
        sql: "CREATE TABLE dbo.AhT (Id INT PRIMARY KEY, G INT, V INT);
              INSERT INTO dbo.AhT VALUES (1, 1, 10), (2, 1, 20);
              SELECT e.* FROM dbo.AhT e ORDER BY e.Id;",
        ordered: true,
    },
    MegaCase {
        name: "unaliased_positive_wildcard_via_table_name",
        sql: "CREATE TABLE dbo.AhT (Id INT PRIMARY KEY, G INT, V INT);
              INSERT INTO dbo.AhT VALUES (1, 1, 10), (2, 1, 20);
              SELECT AhT.* FROM dbo.AhT ORDER BY AhT.Id;",
        ordered: true,
    },
    MegaCase {
        name: "alias_positive_correlated_exists",
        sql: "CREATE TABLE dbo.AhT (Id INT PRIMARY KEY, G INT, V INT);
              INSERT INTO dbo.AhT VALUES (1, 1, 10), (2, 1, 20), (3, 2, 30);
              SELECT e.Id FROM dbo.AhT e
              WHERE EXISTS (SELECT 1 FROM dbo.AhT t2 WHERE t2.G = e.G AND t2.Id <> e.Id)
              ORDER BY e.Id;",
        ordered: true,
    },
    MegaCase {
        name: "alias_hides_empty_table_window_wildcard_msg_107",
        sql: "CREATE TABLE dbo.AhT (Id INT PRIMARY KEY, G INT, V INT);
              SELECT AhT.*, ROW_NUMBER() OVER (ORDER BY e.Id) FROM dbo.AhT e;",
        ordered: true,
    },
    MegaCase {
        name: "alias_hides_empty_table_select_wildcard_msg_107",
        sql: "CREATE TABLE dbo.AhT (Id INT PRIMARY KEY, G INT, V INT);
              SELECT AhT.* FROM dbo.AhT e;",
        ordered: true,
    },
    MegaCase {
        name: "alias_hides_delete_output_wildcard_msg_107",
        sql: "CREATE TABLE dbo.AhT (Id INT PRIMARY KEY, G INT, V INT);
              INSERT INTO dbo.AhT VALUES (1, 1, 10), (2, 1, 20);
              DELETE e OUTPUT AhT.* FROM dbo.AhT e WHERE e.Id = 1;",
        ordered: true,
    },
    MegaCase {
        name: "alias_positive_update_output_via_alias",
        sql: "CREATE TABLE dbo.AhT (Id INT PRIMARY KEY, G INT, V INT);
              INSERT INTO dbo.AhT VALUES (1, 1, 10), (2, 1, 20);
              UPDATE e SET e.V = 99 OUTPUT inserted.Id, inserted.V FROM dbo.AhT e WHERE e.Id = 1;",
        ordered: true,
    },
    MegaCase {
        name: "alias_hides_having_col_msg_4104",
        sql: "CREATE TABLE dbo.AhT (Id INT PRIMARY KEY, G INT, V INT);
              INSERT INTO dbo.AhT VALUES (1, 1, 10), (2, 1, 20);
              SELECT e.G, COUNT(*) FROM dbo.AhT e GROUP BY e.G HAVING AhT.G > 0;",
        ordered: true,
    },
    MegaCase {
        name: "alias_hides_correlated_grouped_outer_isnull",
        sql: "CREATE TABLE dbo.AhT (Id INT PRIMARY KEY, G INT, V INT);
              INSERT INTO dbo.AhT VALUES (1, 1, 10), (2, 1, 20), (3, 2, 30);
              SELECT AhT.Id FROM dbo.AhT
              WHERE EXISTS (
                  SELECT t2.G FROM dbo.AhT t2
                  GROUP BY t2.G
                  HAVING t2.G = ISNULL(AhT.G, -1) AND COUNT(*) > 1
              )
              ORDER BY AhT.Id;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_alias_hides_table_name_all_clauses_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "ALIAS HIDES TABLE NAME (ALL CLAUSES, v0.3.72) MATRIX",
        ALIAS_HIDES_ALL_CLAUSES_CASES,
        "tsql_lite_ah72",
    ));
}

// ---------------------------------------------------------------------------
// SQLsmith-style grammar & scoping differential fuzzer
// ---------------------------------------------------------------------------

struct SmithCase {
    family: &'static str,
    sql: String,
    ordered: bool,
    is_dml: bool,
}

fn gen_sqlsmith_cases(rng: &mut Rng, count: usize) -> Vec<SmithCase> {
    let tables: &[(&str, &[&str])] = &[
        ("Emp", &["Id", "DeptId", "Grp", "Val"]),
        ("Dept", &["Id", "Code", "Budget"]),
        ("LogT", &["Id", "DeptId", "Grp", "Val"]), // 0 rows
        ("Dup", &["Id", "DeptId", "Grp", "Val"]),  // NULL-heavy + duplicates
    ];
    let aliases: &[&str] = &["a", "b", "e2", "x", "t1"];
    let cmp_ops: &[&str] = &["=", "<>", "<", ">", "<=", ">="];
    let agg_fns: &[&str] = &["COUNT(*)", "COUNT(a.Val)", "SUM(a.Val)", "MAX(a.Val)"];
    let mut out = Vec::with_capacity(count);

    let pick_qual = |rng: &mut Rng, tbl: &str, alias: Option<&str>| -> String {
        match (alias, rng.usize(4)) {
            (Some(_al), 0) => tbl.to_string(), // deliberately reference hidden original name!
            (Some(al), _) => al.to_string(),
            (None, 0) => "NoSuch".to_string(), // bogus prefix
            (None, _) => tbl.to_string(),
        }
    };

    for i in 0..count {
        let family_idx = i % 12;
        let case = match family_idx {
            // 1. Self-shadowing & correlated subqueries
            0 => {
                let (tbl, cols) = *rng.pick(tables);
                let outer_alias = match rng.usize(3) {
                    0 => None,
                    1 => Some(*rng.pick(aliases)),
                    _ => Some("o"),
                };
                let inner_alias = match rng.usize(3) {
                    0 => None,
                    _ => Some("e2"),
                };
                let outer_from = match outer_alias {
                    Some(al) => format!("dbo.{tbl} {al}"),
                    None => format!("dbo.{tbl}"),
                };
                let inner_from = match inner_alias {
                    Some(al) => format!("dbo.{tbl} {al}"),
                    None => format!("dbo.{tbl}"),
                };
                let o_ref = pick_qual(rng, tbl, outer_alias);
                let i_ref = pick_qual(rng, tbl, inner_alias);
                let col = *rng.pick(cols);
                let op = *rng.pick(cmp_ops);
                let pred = match rng.usize(6) {
                    0 => format!(
                        "EXISTS (SELECT 1 FROM {inner_from} WHERE {i_ref}.DeptId = {o_ref}.DeptId AND {i_ref}.{col} {op} {o_ref}.{col})"
                    ),
                    1 => format!(
                        "NOT EXISTS (SELECT 1 FROM {inner_from} WHERE {i_ref}.{col} {op} ISNULL({o_ref}.{col}, -1))"
                    ),
                    2 => format!(
                        "{o_ref}.Id IN (SELECT {i_ref}.Id FROM {inner_from} WHERE {i_ref}.DeptId = {o_ref}.DeptId)"
                    ),
                    3 => format!(
                        "{o_ref}.{col} {op} (SELECT MAX({i_ref}.{col}) FROM {inner_from} WHERE {i_ref}.DeptId = {o_ref}.DeptId)"
                    ),
                    4 => format!(
                        "EXISTS (SELECT {i_ref}.Grp FROM {inner_from} GROUP BY {i_ref}.Grp HAVING {i_ref}.Grp = ISNULL({o_ref}.Grp, -1) AND COUNT(*) >= 1)"
                    ),
                    _ => format!(
                        "{o_ref}.Id NOT IN (SELECT {i_ref}.DeptId FROM {inner_from})"
                    ),
                };
                let sel_prefix = outer_alias.unwrap_or(tbl);
                let sel_item = match rng.usize(4) {
                    0 => format!("{sel_prefix}.Id"),
                    1 => format!("{o_ref}.Id"),
                    2 => format!("{sel_prefix}.*"),
                    _ => format!("{o_ref}.*"),
                };
                SmithCase {
                    family: "SELF_SHADOW_SUBQ",
                    sql: format!("SELECT {sel_item} FROM {outer_from} WHERE {pred} ORDER BY {sel_prefix}.Id;"),
                    ordered: true,
                    is_dml: false,
                }
            }
            // 2. Multi-join aliasing (including self-joins, LEFT/RIGHT/FULL/CROSS)
            1 => {
                let (t1, c1) = *rng.pick(tables);
                let (t2, c2) = *rng.pick(tables);
                let a1 = if rng.usize(2) == 0 { Some("a") } else { None };
                let a2 = if rng.usize(2) == 0 { Some("b") } else { None };
                let jkind = *rng.pick(&["INNER JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL OUTER JOIN", "CROSS JOIN"]);
                let f1 = a1.map_or_else(|| format!("dbo.{t1}"), |a| format!("dbo.{t1} {a}"));
                let f2 = a2.map_or_else(|| format!("dbo.{t2}"), |a| format!("dbo.{t2} {a}"));
                let q1 = pick_qual(rng, t1, a1);
                let q2 = pick_qual(rng, t2, a2);
                let col1 = *rng.pick(c1);
                let col2 = *rng.pick(c2);
                let on_clause = if jkind == "CROSS JOIN" {
                    String::new()
                } else {
                    let on_q1 = if rng.usize(5) == 0 { t1 } else { a1.unwrap_or(t1) };
                    format!(" ON {on_q1}.Id = {q2}.Id")
                };
                let sel = match rng.usize(5) {
                    0 => format!("{q1}.*, {q2}.Id AS RId"),
                    1 => format!("{q1}.Id AS LId, {q2}.{col2}"),
                    2 => "COUNT(*) AS Cnt".to_string(),
                    3 => format!("{q1}.{col1}, {q2}.{col2}"),
                    _ => format!("{t1}.Id, {q2}.Id AS RId"),
                };
                SmithCase {
                    family: "MULTI_JOIN_ALIAS",
                    sql: format!("SELECT {sel} FROM {f1} {jkind} {f2}{on_clause};"),
                    ordered: false,
                    is_dml: false,
                }
            }
            // 3. Empty-table scoping (specifically targets LogT with 0 rows)
            2 => {
                let al = if rng.usize(3) == 0 { None } else { Some("e") };
                let from_s = al.map_or_else(|| "dbo.LogT".to_string(), |a| format!("dbo.LogT {a}"));
                let q = pick_qual(rng, "LogT", al);
                let real_q = al.unwrap_or("LogT");
                let sql = match rng.usize(7) {
                    0 => format!("SELECT {q}.* FROM {from_s};"),
                    1 => format!("SELECT {q}.*, ROW_NUMBER() OVER (ORDER BY {real_q}.Id) AS Rn FROM {from_s};"),
                    2 => format!("SELECT {real_q}.Grp, COUNT(*) AS C FROM {from_s} GROUP BY {real_q}.Grp HAVING {q}.Grp > 0;"),
                    3 => format!("SELECT {q}.Id FROM {from_s} ORDER BY {real_q}.Id;"),
                    4 => format!("SELECT {real_q}.Id FROM {from_s} ORDER BY {q}.Id;"),
                    5 => format!("SELECT {q}.Id, SUM({real_q}.Val) OVER (PARTITION BY {real_q}.Grp) AS S FROM {from_s};"),
                    _ => format!("SELECT {real_q}.Id FROM {from_s} CROSS APPLY (SELECT TOP (1) {q}.Val AS V) ca;"),
                };
                SmithCase {
                    family: "EMPTY_TBL_SCOPE",
                    sql,
                    ordered: false,
                    is_dml: false,
                }
            }
            // 4. CTE shadowing real table names, column-alias lists, chained CTEs
            3 => {
                let (tbl, _) = *rng.pick(tables);
                let sql = match rng.usize(6) {
                    0 => format!(
                        "WITH {tbl} AS (SELECT Id, DeptId, Val FROM dbo.Dept) SELECT {tbl}.Id FROM {tbl} ORDER BY {tbl}.Id;"
                    ),
                    1 => format!(
                        "WITH C(X, Y) AS (SELECT Id, Val FROM dbo.{tbl}) SELECT C.X, C.Y FROM C ORDER BY C.X;"
                    ),
                    2 => format!(
                        "WITH C(X, Y) AS (SELECT Id, Val FROM dbo.{tbl}) SELECT q.X FROM C q ORDER BY C.X;"
                    ),
                    3 => format!(
                        "WITH C(X, Y) AS (SELECT Id, Val FROM dbo.{tbl}) SELECT C.Id FROM C;"
                    ),
                    4 => format!(
                        "WITH C AS (SELECT Id, Grp, Val FROM dbo.{tbl}) SELECT x.Id FROM C x WHERE x.Val > (SELECT AVG(C2.Val) FROM C C2 WHERE C2.Grp = C.Grp);"
                    ),
                    _ => format!(
                        "WITH C1 AS (SELECT Id, DeptId FROM dbo.{tbl}), C2 AS (SELECT c.Id FROM C1 c) SELECT c2.Id FROM C2 c2 ORDER BY c2.Id;"
                    ),
                };
                SmithCase {
                    family: "CTE_SHADOW_SCOPE",
                    sql,
                    ordered: true,
                    is_dml: false,
                }
            }
            // 5. CROSS/OUTER APPLY correlation & shadowing
            4 => {
                let (t1, _) = *rng.pick(tables);
                let (t2, _) = *rng.pick(tables);
                let apply = if rng.usize(2) == 0 { "CROSS APPLY" } else { "OUTER APPLY" };
                let o_al = if rng.usize(3) == 0 { None } else { Some("o") };
                let i_al = if rng.usize(3) == 0 { None } else { Some("i") };
                let o_from = o_al.map_or_else(|| format!("dbo.{t1}"), |a| format!("dbo.{t1} {a}"));
                let i_from = i_al.map_or_else(|| format!("dbo.{t2}"), |a| format!("dbo.{t2} {a}"));
                let oq = pick_qual(rng, t1, o_al);
                let iq = pick_qual(rng, t2, i_al);
                let oreal = o_al.unwrap_or(t1);
                let sql = match rng.usize(5) {
                    0 => format!(
                        "SELECT {oreal}.Id, ca.V FROM {o_from} {apply} (SELECT TOP (1) {iq}.Id AS V FROM {i_from} WHERE {iq}.Id = {oq}.Id ORDER BY {iq}.Id) ca ORDER BY {oreal}.Id;"
                    ),
                    1 => format!(
                        "SELECT {oreal}.Id, ca.Cnt FROM {o_from} {apply} (SELECT COUNT(*) AS Cnt FROM {i_from} WHERE {iq}.DeptId = {oq}.DeptId) ca ORDER BY {oreal}.Id;"
                    ),
                    2 => format!(
                        "SELECT {oreal}.Id, ca.V FROM {o_from} {apply} (VALUES ({oq}.Id), ({oq}.DeptId)) ca(V) ORDER BY {oreal}.Id, ca.V;"
                    ),
                    3 => format!(
                        "SELECT {oreal}.Id, ca.Id AS RId FROM {o_from} {apply} (SELECT {iq}.* FROM {i_from} WHERE {iq}.Id = {oreal}.Id) ca ORDER BY {oreal}.Id;"
                    ),
                    _ => format!(
                        "SELECT {oreal}.Id, ca.V FROM {o_from} {apply} (SELECT {oq}.Val AS V) ca ORDER BY {oreal}.Id;"
                    ),
                };
                SmithCase {
                    family: "APPLY_CORREL",
                    sql,
                    ordered: false,
                    is_dml: false,
                }
            }
            // 6. GROUP BY / HAVING / WINDOW / ORDER BY alias rules
            5 => {
                let (tbl, _) = *rng.pick(tables);
                let al = if rng.usize(3) == 0 { None } else { Some("a") };
                let from_s = al.map_or_else(|| format!("dbo.{tbl}"), |a| format!("dbo.{tbl} {a}"));
                let q = pick_qual(rng, tbl, al);
                let rq = al.unwrap_or(tbl);
                let agg = *rng.pick(agg_fns);
                let sql = match rng.usize(7) {
                    0 => format!("SELECT {rq}.Grp, {agg} AS M FROM {from_s} GROUP BY {rq}.Grp ORDER BY M;"),
                    1 => format!("SELECT {rq}.Grp, {agg} AS M FROM {from_s} GROUP BY {rq}.Grp HAVING M > 0;"),
                    2 => format!("SELECT {rq}.Grp, {rq}.Val FROM {from_s} GROUP BY {rq}.Grp;"), // Msg 8120
                    3 => format!("SELECT {rq}.Grp AS G, {agg} AS M FROM {from_s} GROUP BY G;"), // alias in GROUP BY (Msg 207)
                    4 => format!("SELECT {rq}.Id, {rq}.Val AS V FROM {from_s} WHERE V > 10;"), // alias in WHERE (Msg 207)
                    5 => format!("SELECT {rq}.Id, SUM({q}.Val) OVER (PARTITION BY {rq}.Grp ORDER BY {rq}.Id) AS W FROM {from_s} ORDER BY {rq}.Id;"),
                    _ => format!("SELECT DISTINCT {rq}.Grp FROM {from_s} ORDER BY {rq}.Id;"), // Msg 145
                };
                SmithCase {
                    family: "GRP_HAV_WIN_ORD",
                    sql,
                    ordered: false,
                    is_dml: false,
                }
            }
            // 7. Derived tables & set ops scoping
            6 => {
                let (tbl, _) = *rng.pick(tables);
                let sql = match rng.usize(6) {
                    0 => format!("SELECT d.Id FROM (SELECT Id, Val FROM dbo.{tbl}) d ORDER BY d.Id;"),
                    1 => format!("SELECT {tbl}.Id FROM (SELECT Id, Val FROM dbo.{tbl}) d;"),
                    2 => format!("SELECT d.Id FROM (SELECT Id AS X, Val FROM dbo.{tbl}) d;"), // original col hidden
                    3 => format!("SELECT d.X FROM (SELECT Id AS X, Val FROM dbo.{tbl}) d ORDER BY d.X;"),
                    4 => format!("SELECT u.Id FROM (SELECT Id FROM dbo.{tbl} UNION SELECT Id FROM dbo.Dup) u ORDER BY u.Id;"),
                    _ => format!("SELECT x.K FROM (SELECT e.Id AS K FROM dbo.{tbl} e) x WHERE x.K IN (SELECT y.K FROM (SELECT d.Id AS K FROM dbo.Dept d) y) ORDER BY x.K;"),
                };
                SmithCase {
                    family: "DERIVED_SETOP",
                    sql,
                    ordered: false,
                    is_dml: false,
                }
            }
            // 8. DML aliasing + OUTPUT + CTE UPDATE/DELETE
            7 => {
                let (tbl, _) = *rng.pick(&tables[..3]);
                let al = if rng.usize(4) == 0 { None } else { Some("t") };
                let target_ref = al.unwrap_or(tbl);
                let from_s = al.map_or_else(|| format!("dbo.{tbl}"), |a| format!("dbo.{tbl} {a}"));
                let out_q = pick_qual(rng, tbl, al);
                let sql = match rng.usize(6) {
                    0 => format!(
                        "UPDATE {target_ref} SET Val = 99 OUTPUT inserted.Id, deleted.Val FROM {from_s} WHERE {target_ref}.Id = 1;"
                    ),
                    1 => format!(
                        "UPDATE {target_ref} SET Val = 99 OUTPUT {out_q}.* FROM {from_s} WHERE {target_ref}.Id = 1;"
                    ),
                    2 => format!(
                        "DELETE {target_ref} OUTPUT deleted.Id, {out_q}.Id FROM {from_s} WHERE {target_ref}.Id = 999;"
                    ),
                    3 => format!(
                        "UPDATE t SET t.Val = d.Budget OUTPUT inserted.Id, inserted.Val FROM dbo.{tbl} t INNER JOIN dbo.Dept d ON d.Id = t.DeptId WHERE {out_q}.Id > 0;"
                    ),
                    4 => format!(
                        "WITH C AS (SELECT Id, Val FROM dbo.{tbl}) UPDATE C SET Val = 77 OUTPUT inserted.Id, inserted.Val WHERE Id = 1;"
                    ),
                    _ => format!(
                        "DELETE t OUTPUT deleted.* FROM dbo.{tbl} t WHERE EXISTS (SELECT 1 FROM dbo.{tbl} t2 WHERE t2.Id = t.Id AND t2.Val = {out_q}.Val);"
                    ),
                };
                SmithCase {
                    family: "DML_ALIAS_OUT",
                    sql,
                    ordered: false,
                    is_dml: true,
                }
            }
            // 9. PIVOT / UNPIVOT (empty & populated sources)
            8 => {
                let tbl = *rng.pick(&["Emp", "LogT", "Dup"]);
                let sql = match rng.usize(4) {
                    0 => format!(
                        "SELECT DeptId, [10] AS G10, [20] AS G20 FROM (SELECT DeptId, Grp, Val FROM dbo.{tbl}) src PIVOT (SUM(Val) FOR Grp IN ([10], [20])) p ORDER BY DeptId;"
                    ),
                    1 => format!(
                        "SELECT Id, ColName, ColVal FROM (SELECT Id, DeptId, Val FROM dbo.{tbl}) src UNPIVOT (ColVal FOR ColName IN (DeptId, Val)) u ORDER BY Id, ColName;"
                    ),
                    2 => format!(
                        "WITH C AS (SELECT DeptId, Grp, Val FROM dbo.{tbl}) SELECT DeptId, [10] FROM C PIVOT (COUNT(Val) FOR Grp IN ([10])) p ORDER BY DeptId;"
                    ),
                    _ => format!(
                        "SELECT p.DeptId, p.MissingCol FROM (SELECT DeptId, Grp, Val FROM dbo.{tbl}) src PIVOT (SUM(Val) FOR Grp IN ([10])) p;"
                    ),
                };
                SmithCase {
                    family: "PIVOT_UNPIV_EMPTY",
                    sql,
                    ordered: true,
                    is_dml: false,
                }
            }
            // 10. Set-op chains & ORDER BY scoping
            9 => {
                let tbl = *rng.pick(&["Emp", "LogT", "Dup"]);
                let setop = *rng.pick(&["UNION", "UNION ALL", "INTERSECT", "EXCEPT"]);
                let sql = match rng.usize(4) {
                    0 => format!(
                        "SELECT e.Id AS K FROM dbo.{tbl} e {setop} SELECT d.Id FROM dbo.Dept d ORDER BY K;"
                    ),
                    1 => {
                        // SQL Server 2019 accepts `ORDER BY e.Id` on INTERSECT over PK tables
                        // (Emp/LogT) but rejects it with Msg 4104 on nullable heaps (Dup).
                        let op_q = if tbl == "Dup" && setop == "INTERSECT" {
                            "UNION"
                        } else {
                            setop
                        };
                        format!(
                            "SELECT e.Id AS K FROM dbo.{tbl} e {op_q} SELECT d.Id FROM dbo.Dept d ORDER BY e.Id;"
                        )
                    }
                    2 => format!(
                        "SELECT e.Id AS K FROM dbo.{tbl} e {setop} SELECT d.Id FROM dbo.Dept d ORDER BY {tbl}.Id;"
                    ),
                    _ => format!(
                        "SELECT Id AS K FROM dbo.{tbl} {setop} SELECT Id AS M FROM dbo.LogT ORDER BY K;"
                    ),
                };
                SmithCase {
                    family: "SETOP_CHAIN_ORD",
                    sql,
                    ordered: true,
                    is_dml: false,
                }
            }
            // 11. TOP WITH TIES & OFFSET/FETCH ordering
            10 => {
                let tbl = *rng.pick(&["Emp", "LogT", "Dup"]);
                let al = if rng.usize(2) == 0 { Some("t") } else { None };
                let from_s = al.map_or_else(|| format!("dbo.{tbl}"), |a| format!("dbo.{tbl} {a}"));
                let rq = al.unwrap_or(tbl);
                let oq = pick_qual(rng, tbl, al);
                let sql = match rng.usize(4) {
                    0 => format!(
                        "SELECT TOP (2) WITH TIES {rq}.Grp FROM {from_s} ORDER BY {oq}.Grp;"
                    ),
                    1 => format!(
                        "SELECT TOP (2) WITH TIES {rq}.Id, {rq}.Grp FROM {from_s} ORDER BY {rq}.Grp, {rq}.Id;"
                    ),
                    2 => format!(
                        "SELECT {rq}.Id FROM {from_s} ORDER BY {oq}.Id OFFSET 0 ROWS FETCH NEXT 2 ROWS ONLY;"
                    ),
                    _ => format!(
                        "SELECT {rq}.Id FROM {from_s} ORDER BY {rq}.Id OFFSET 1 ROWS FETCH NEXT 2 ROWS ONLY;"
                    ),
                };
                SmithCase {
                    family: "TOP_TIES_OFFSET",
                    sql,
                    ordered: false,
                    is_dml: false,
                }
            }
            // 12. MERGE aliasing & OUTPUT
            _ => {
                let tbl = *rng.pick(&["Emp", "LogT"]);
                let sql = match rng.usize(3) {
                    0 => format!(
                        "MERGE dbo.{tbl} AS t USING (VALUES (1, 1, 10, 55), (99, 2, 20, 66)) AS s(Id, DeptId, Grp, Val) ON t.Id = s.Id WHEN MATCHED THEN UPDATE SET t.Val = s.Val WHEN NOT MATCHED THEN INSERT (Id, DeptId, Grp, Val) VALUES (s.Id, s.DeptId, s.Grp, s.Val) OUTPUT $action, inserted.Id, inserted.Val;"
                    ),
                    1 => format!(
                        "MERGE dbo.{tbl} AS t USING (SELECT Id, Budget FROM dbo.Dept) AS s ON t.DeptId = s.Id WHEN MATCHED AND s.Budget > 300 THEN UPDATE SET t.Val = s.Budget OUTPUT $action, deleted.Id, inserted.Val;"
                    ),
                    _ => format!(
                        "MERGE dbo.{tbl} AS t USING (SELECT Id, Budget FROM dbo.Dept) AS s ON t.Id = s.Id WHEN MATCHED THEN UPDATE SET t.Val = s.Budget OUTPUT {tbl}.Id;"
                    ),
                };
                SmithCase {
                    family: "MERGE_ALIAS_OUT",
                    sql,
                    ordered: false,
                    is_dml: true,
                }
            }
        };
        out.push(case);
    }
    out
}

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn sqlsmith_scoping_grammar_differential() {
    let count: usize = std::env::var("SQLSMITH_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1800);
    let seed: u64 = std::env::var("SQLSMITH_SEED")
        .ok()
        .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok().or_else(|| s.parse().ok()))
        .unwrap_or(0x5EED_CAFE_2026_0001);
    let report_only = std::env::var("SQLSERVER_FUZZ_REPORT_ONLY").is_ok();

    let setup_sql = "
        CREATE TABLE dbo.Dept (Id INT PRIMARY KEY, Code VARCHAR(16) NOT NULL, Budget INT NULL);
        CREATE TABLE dbo.Emp (Id INT PRIMARY KEY, DeptId INT NULL, Grp INT NULL, Val INT NULL);
        CREATE TABLE dbo.LogT (Id INT PRIMARY KEY, DeptId INT NULL, Grp INT NULL, Val INT NULL);
        CREATE TABLE dbo.Dup (Id INT NULL, DeptId INT NULL, Grp INT NULL, Val INT NULL);
        INSERT INTO dbo.Dept VALUES (1, 'ENG', 500), (2, 'SLS', 300), (3, 'OPS', NULL);
        INSERT INTO dbo.Emp VALUES (1, 1, 10, 100), (2, 1, 10, 200), (3, 2, 20, 150), (4, 2, NULL, NULL), (5, NULL, 30, 50);
        INSERT INTO dbo.Dup VALUES (1, 1, 10, 100), (1, 1, 10, NULL), (2, NULL, NULL, 200), (NULL, 2, 20, NULL);
    ";

    let mut rng = Rng::new(seed);
    let cases = gen_sqlsmith_cases(&mut rng, count);

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async move {
        let cfg = LiveSqlServerConfig::from_env();
        let mut client = connect_sqlserver(&cfg).await.expect("connect sqlserver");
        let db_name = format!("tsql_lite_smith_{}", std::process::id());
        let drop_sql = format!(
            "IF DB_ID('{db_name}') IS NOT NULL BEGIN ALTER DATABASE [{db_name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db_name}]; END;"
        );
        let _ = run_sqlserver_batch_detailed(&mut client, "USE master;").await;
        let _ = run_sqlserver_batch_detailed(&mut client, &drop_sql).await;
        run_sqlserver_batch_detailed(&mut client, &format!("CREATE DATABASE [{db_name}];"))
            .await
            .unwrap();
        run_sqlserver_batch_detailed(&mut client, &format!("USE [{db_name}];"))
            .await
            .unwrap();
        run_sqlserver_batch_detailed(&mut client, setup_sql)
            .await
            .unwrap();

        let base_engine = Engine::new();
        run_tsql_lite_batch_detailed(&base_engine, setup_sql).unwrap();

        let mut pass = 0usize;
        let mut fail = 0usize;
        let mut by_bucket: BTreeMap<String, (usize, String, String, String)> = BTreeMap::new();

        for c in &cases {
            let (ss_res, tl_res) = if c.is_dml {
                let wrapped = format!("BEGIN TRAN;\n{}\nROLLBACK;", c.sql);
                let ss = run_sqlserver_batch_detailed(&mut client, &wrapped).await;
                if ss.is_err() {
                    let _ = run_sqlserver_batch_detailed(&mut client, "IF @@TRANCOUNT > 0 ROLLBACK;").await;
                }
                let tl_eng = Engine::new();
                run_tsql_lite_batch_detailed(&tl_eng, setup_sql).unwrap();
                let tl = run_tsql_lite_batch_detailed(&tl_eng, &c.sql);
                (ss, tl)
            } else {
                let ss = run_sqlserver_batch_detailed(&mut client, &c.sql).await;
                let tl = run_tsql_lite_batch_detailed(&base_engine, &c.sql);
                (ss, tl)
            };

            let matched = match (&ss_res, &tl_res) {
                (Ok(s), Ok(t)) => exact_rows_equal(s, t, c.ordered),
                (Err(se), Err(te)) => se.code == te.code,
                _ => false,
            };

            if matched {
                pass += 1;
            } else {
                fail += 1;
                let ss_tag = match &ss_res {
                    Ok(r) => format!("OK({}r)", r.len()),
                    Err(e) => format!("ERR({:?})", e.code),
                };
                let tl_tag = match &tl_res {
                    Ok(r) => format!("OK({}r)", r.len()),
                    Err(e) => format!("ERR({:?})", e.code),
                };
                let key = format!("{} | ss={ss_tag} vs tl={tl_tag}", c.family);
                let entry = by_bucket.entry(key).or_insert_with(|| {
                    let ss_detail = match &ss_res {
                        Ok(r) => format!("{:?}", &r[..r.len().min(3)]),
                        Err(e) => format!("code={:?} msg={}", e.code, e.message),
                    };
                    let tl_detail = match &tl_res {
                        Ok(r) => format!("{:?}", &r[..r.len().min(3)]),
                        Err(e) => format!("code={:?} msg={}", e.code, e.message),
                    };
                    (0, c.sql.clone(), ss_detail, tl_detail)
                });
                entry.0 += 1;
            }
        }

        let _ = run_sqlserver_batch_detailed(&mut client, "USE master;").await;
        let _ = run_sqlserver_batch_detailed(&mut client, &drop_sql).await;

        println!("=== SQLSMITH SCOPING GRAMMAR FUZZER (seed=0x{seed:X}, cases={count}) ===");
        println!("PASS: {pass}/{count} | FAIL: {fail}/{count} | DISTINCT BUCKETS: {}", by_bucket.len());
        let mut sorted: Vec<_> = by_bucket.into_iter().collect();
        sorted.sort_by_key(|a| std::cmp::Reverse(a.1.0));
        for (k, (cnt, sql, ss_d, tl_d)) in &sorted {
            println!("\n[{cnt:4}x] {k}\n  SQL: {sql}\n  SS : {ss_d}\n  TL : {tl_d}");
        }
        if !report_only {
            assert_eq!(fail, 0, "{fail}/{count} SQLsmith scoping divergences found");
        }
    });
}

// ---------------------------------------------------------------------------
// Trigger semantics matrix (items 1-4: @@TRANCOUNT, ROLLBACK Msg 3609,
// nesting limit 32 / Msg 217, SCOPE_IDENTITY, UPDATE(col))
// ---------------------------------------------------------------------------

const TRIGGER_SEMANTICS_CASES: &[MegaCase] = &[
    MegaCase {
        name: "trigger_autocommit_trancount_is_1",
        sql: "CREATE TABLE dbo.T1 (Id INT);
              CREATE TABLE dbo.T1Log (Tc INT);
              GO
              CREATE TRIGGER TR_T1 ON dbo.T1 AFTER INSERT AS BEGIN
                  DECLARE @tc INT = @@TRANCOUNT;
                  INSERT INTO dbo.T1Log VALUES (@tc);
              END;
              GO
              INSERT INTO dbo.T1 VALUES (1);
              SELECT Tc FROM dbo.T1Log;",
        ordered: true,
    },
    MegaCase {
        name: "trigger_in_tx_trancount_is_1",
        sql: "CREATE TABLE dbo.T1 (Id INT);
              CREATE TABLE dbo.T1Log (Tc INT);
              GO
              CREATE TRIGGER TR_T1 ON dbo.T1 AFTER INSERT AS BEGIN
                  DECLARE @tc INT = @@TRANCOUNT;
                  INSERT INTO dbo.T1Log VALUES (@tc);
              END;
              GO
              BEGIN TRAN;
              INSERT INTO dbo.T1 VALUES (1);
              COMMIT TRAN;
              SELECT Tc FROM dbo.T1Log;",
        ordered: true,
    },
    MegaCase {
        name: "trigger_rollback_autocommit_msg_3609",
        sql: "CREATE TABLE dbo.T2 (Id INT PRIMARY KEY, V INT);
              GO
              CREATE TRIGGER TR_T2 ON dbo.T2 AFTER INSERT AS BEGIN
                  ROLLBACK TRANSACTION;
              END;
              GO
              BEGIN TRY
                  INSERT INTO dbo.T2 VALUES (1, 10);
                  SELECT -1, -1, -1;
              END TRY
              BEGIN CATCH
                  SELECT ERROR_NUMBER(), @@TRANCOUNT, (SELECT COUNT(*) FROM dbo.T2);
              END CATCH;",
        ordered: true,
    },
    MegaCase {
        name: "trigger_rollback_in_outer_tx_msg_3609",
        sql: "CREATE TABLE dbo.T2 (Id INT PRIMARY KEY, V INT);
              CREATE TABLE dbo.T2Outer (Id INT);
              INSERT INTO dbo.T2Outer VALUES (1);
              GO
              CREATE TRIGGER TR_T2 ON dbo.T2 AFTER INSERT AS BEGIN
                  ROLLBACK TRANSACTION;
              END;
              GO
              BEGIN TRAN;
              INSERT INTO dbo.T2Outer VALUES (2);
              BEGIN TRY
                  INSERT INTO dbo.T2 VALUES (9, 99);
                  SELECT -1, -1, -1, -1;
              END TRY
              BEGIN CATCH
                  SELECT ERROR_NUMBER(), @@TRANCOUNT, (SELECT COUNT(*) FROM dbo.T2), (SELECT COUNT(*) FROM dbo.T2Outer);
              END CATCH;",
        ordered: true,
    },
    MegaCase {
        name: "trigger_scope_identity_null_inside_outer_preserved",
        sql: "CREATE TABLE dbo.T3 (Id INT IDENTITY(1,1) PRIMARY KEY, V INT);
              CREATE TABLE dbo.T3Log (Si INT NULL);
              GO
              CREATE TRIGGER TR_T3 ON dbo.T3 AFTER INSERT AS BEGIN
                  INSERT INTO dbo.T3Log SELECT CAST(SCOPE_IDENTITY() AS INT);
              END;
              GO
              INSERT INTO dbo.T3 (V) VALUES (42);
              SELECT ISNULL(CAST(Si AS VARCHAR(10)), 'NULL'), CAST(SCOPE_IDENTITY() AS INT) FROM dbo.T3Log;",
        ordered: true,
    },
    MegaCase {
        name: "trigger_update_same_value_sets_update_bit",
        sql: "CREATE TABLE dbo.T4 (Id INT PRIMARY KEY, A INT, B INT);
              CREATE TABLE dbo.T4Log (UpdA INT, UpdB INT);
              INSERT INTO dbo.T4 VALUES (1, 10, 20);
              GO
              CREATE TRIGGER TR_T4 ON dbo.T4 AFTER UPDATE AS BEGIN
                  INSERT INTO dbo.T4Log VALUES (CASE WHEN UPDATE(A) THEN 1 ELSE 0 END, CASE WHEN UPDATE(B) THEN 1 ELSE 0 END);
              END;
              GO
              UPDATE dbo.T4 SET A = A WHERE Id = 1;
              SELECT UpdA, UpdB FROM dbo.T4Log;",
        ordered: true,
    },
    MegaCase {
        name: "trigger_savepoint_rollback_no_msg_3609",
        sql: "CREATE TABLE dbo.C1 (Id INT);
              CREATE TABLE dbo.C1Log (V INT);
              GO
              CREATE TRIGGER TR_C1 ON dbo.C1 AFTER INSERT AS BEGIN
                  SAVE TRAN tsp;
                  INSERT INTO dbo.C1Log VALUES (1);
                  ROLLBACK TRAN tsp;
                  INSERT INTO dbo.C1Log VALUES (2);
              END;
              GO
              INSERT INTO dbo.C1 VALUES (10);
              SELECT (SELECT COUNT(*) FROM dbo.C1), (SELECT V FROM dbo.C1Log), @@TRANCOUNT;",
        ordered: true,
    },
    MegaCase {
        name: "trigger_instead_of_rollback_msg_3609",
        sql: "CREATE TABLE dbo.C2 (Id INT);
              GO
              CREATE TRIGGER TR_C2 ON dbo.C2 INSTEAD OF INSERT AS BEGIN
                  ROLLBACK TRANSACTION;
              END;
              GO
              BEGIN TRY
                  INSERT INTO dbo.C2 VALUES (1);
                  SELECT -1, -1;
              END TRY
              BEGIN CATCH
                  SELECT ERROR_NUMBER(), @@TRANCOUNT;
              END CATCH;",
        ordered: true,
    },
    MegaCase {
        name: "trigger_multi_first_rollback_aborts_second",
        sql: "CREATE TABLE dbo.C3 (Id INT);
              CREATE TABLE dbo.C3Log (N INT);
              GO
              CREATE TRIGGER TR_C3_A ON dbo.C3 AFTER INSERT AS BEGIN
                  INSERT INTO dbo.C3Log VALUES (1);
                  ROLLBACK TRANSACTION;
              END;
              GO
              CREATE TRIGGER TR_C3_B ON dbo.C3 AFTER INSERT AS BEGIN
                  INSERT INTO dbo.C3Log VALUES (2);
              END;
              GO
              BEGIN TRY
                  INSERT INTO dbo.C3 VALUES (1);
                  SELECT -1, -1;
              END TRY
              BEGIN CATCH
                  SELECT ERROR_NUMBER(), (SELECT COUNT(*) FROM dbo.C3Log);
              END CATCH;",
        ordered: true,
    },
    MegaCase {
        name: "trigger_zero_row_insert_still_fires",
        sql: "CREATE TABLE dbo.C4 (Id INT);
              CREATE TABLE dbo.C4Log (Cnt INT);
              GO
              CREATE TRIGGER TR_C4 ON dbo.C4 AFTER INSERT AS BEGIN
                  INSERT INTO dbo.C4Log SELECT COUNT(*) FROM inserted;
              END;
              GO
              INSERT INTO dbo.C4 SELECT 1 WHERE 1=0;
              SELECT COUNT(*), ISNULL(MIN(Cnt), -1) FROM dbo.C4Log;",
        ordered: true,
    },
    MegaCase {
        name: "trigger_pingpong_nestlevel_32_msg_217",
        sql: "CREATE TABLE dbo.C5A (Id INT);
              CREATE TABLE dbo.C5B (Id INT);
              GO
              CREATE TRIGGER TR_C5A ON dbo.C5A AFTER INSERT AS BEGIN
                  INSERT INTO dbo.C5B SELECT Id FROM inserted;
              END;
              GO
              CREATE TRIGGER TR_C5B ON dbo.C5B AFTER INSERT AS BEGIN
                  INSERT INTO dbo.C5A SELECT Id FROM inserted;
              END;
              GO
              BEGIN TRY
                  INSERT INTO dbo.C5A VALUES (1);
                  SELECT -1, -1;
              END TRY
              BEGIN CATCH
                  SELECT ERROR_NUMBER(), @@TRANCOUNT;
              END CATCH;",
        ordered: true,
    },
    MegaCase {
        name: "trigger_insert_update_bit_is_1",
        sql: "CREATE TABLE dbo.C6 (Id INT, A INT);
              CREATE TABLE dbo.C6Log (UpdA INT);
              GO
              CREATE TRIGGER TR_C6 ON dbo.C6 AFTER INSERT AS BEGIN
                  INSERT INTO dbo.C6Log VALUES (CASE WHEN UPDATE(A) THEN 1 ELSE 0 END);
              END;
              GO
              INSERT INTO dbo.C6 VALUES (1, NULL);
              SELECT UpdA FROM dbo.C6Log;",
        ordered: true,
    },
    MegaCase {
        name: "trigger_rollback_inside_try_in_trigger_msg_3609",
        sql: "CREATE TABLE dbo.C8 (Id INT);
              GO
              CREATE TRIGGER TR_C8 ON dbo.C8 AFTER INSERT AS BEGIN
                  BEGIN TRY
                      ROLLBACK TRANSACTION;
                  END TRY
                  BEGIN CATCH
                      SELECT 99;
                  END CATCH;
              END;
              GO
              BEGIN TRY
                  INSERT INTO dbo.C8 VALUES (1);
                  SELECT -1, -1;
              END TRY
              BEGIN CATCH
                  SELECT ERROR_NUMBER(), @@TRANCOUNT;
              END CATCH;",
        ordered: true,
    },
    MegaCase {
        name: "trigger_insert_throw_in_tx_dooms_and_rolls_back_on_rollback",
        sql: "CREATE TABLE dbo.T7 (Id INT, V INT);
              CREATE TABLE dbo.T7Outer (Id INT);
              GO
              CREATE TRIGGER TR_T7 ON dbo.T7 AFTER INSERT AS BEGIN
                  IF EXISTS (SELECT 1 FROM inserted WHERE V < 0)
                      THROW 50002, 'neg', 1;
              END;
              GO
              BEGIN TRAN;
              INSERT INTO dbo.T7Outer VALUES (1);
              BEGIN TRY
                  INSERT INTO dbo.T7 VALUES (1, -1);
              END TRY
              BEGIN CATCH
                  IF XACT_STATE() = -1 AND @@TRANCOUNT = 1 AND (SELECT COUNT(*) FROM dbo.T7) = 1 AND (SELECT COUNT(*) FROM dbo.T7Outer) = 1 AND ERROR_NUMBER() = 50002
                      ROLLBACK TRAN;
              END CATCH;
              SELECT @@TRANCOUNT, (SELECT COUNT(*) FROM dbo.T7), (SELECT COUNT(*) FROM dbo.T7Outer);",
        ordered: true,
    },
    MegaCase {
        name: "trigger_insert_throw_autocommit_rolls_back_immediately",
        sql: "CREATE TABLE dbo.T7A (Id INT, V INT);
              GO
              CREATE TRIGGER TR_T7A ON dbo.T7A AFTER INSERT AS BEGIN
                  IF EXISTS (SELECT 1 FROM inserted WHERE V < 0)
                      THROW 50002, 'neg', 1;
              END;
              GO
              BEGIN TRY
                  INSERT INTO dbo.T7A VALUES (2, -1);
                  SELECT -1, -1, -1;
              END TRY
              BEGIN CATCH
                  SELECT ERROR_NUMBER(), @@TRANCOUNT, (SELECT COUNT(*) FROM dbo.T7A);
              END CATCH;",
        ordered: true,
    },
    MegaCase {
        name: "trigger_update_throw_in_tx_dooms_until_rollback",
        sql: "CREATE TABLE dbo.T7U (Id INT, V INT);
              INSERT INTO dbo.T7U VALUES (10, 100);
              GO
              CREATE TRIGGER TR_T7U ON dbo.T7U AFTER UPDATE AS BEGIN
                  IF EXISTS (SELECT 1 FROM inserted WHERE V = -99)
                      THROW 50003, 'bad upd', 1;
              END;
              GO
              DECLARE @res TABLE (Err INT, Xs INT, CatchV INT);
              BEGIN TRAN;
              BEGIN TRY
                  UPDATE dbo.T7U SET V = -99 WHERE Id = 10;
              END TRY
              BEGIN CATCH
                  INSERT INTO @res SELECT ERROR_NUMBER(), XACT_STATE(), V FROM dbo.T7U WHERE Id = 10;
              END CATCH;
              IF @@TRANCOUNT > 0 ROLLBACK TRAN;
              SELECT r.Err, r.Xs, r.CatchV, (SELECT V FROM dbo.T7U WHERE Id = 10) FROM @res r;",
        ordered: true,
    },
    MegaCase {
        name: "trigger_delete_throw_in_tx_dooms_until_rollback",
        sql: "CREATE TABLE dbo.T7D (Id INT, V INT);
              INSERT INTO dbo.T7D VALUES (20, 77);
              GO
              CREATE TRIGGER TR_T7D ON dbo.T7D AFTER DELETE AS BEGIN
                  IF EXISTS (SELECT 1 FROM deleted WHERE V = 77)
                      THROW 50004, 'bad del', 1;
              END;
              GO
              DECLARE @res TABLE (Err INT, Xs INT, CatchCnt INT);
              BEGIN TRAN;
              BEGIN TRY
                  DELETE FROM dbo.T7D WHERE Id = 20;
              END TRY
              BEGIN CATCH
                  INSERT INTO @res SELECT ERROR_NUMBER(), XACT_STATE(), (SELECT COUNT(*) FROM dbo.T7D WHERE Id = 20);
              END CATCH;
              IF @@TRANCOUNT > 0 ROLLBACK TRAN;
              SELECT r.Err, r.Xs, r.CatchCnt, (SELECT COUNT(*) FROM dbo.T7D WHERE Id = 20) FROM @res r;",
        ordered: true,
    },
    MegaCase {
        name: "trigger_throw_in_tx_commit_fails_msg_3930",
        sql: "CREATE TABLE dbo.T7C (Id INT, V INT);
              INSERT INTO dbo.T7C VALUES (20, 77);
              GO
              CREATE TRIGGER TR_T7C ON dbo.T7C AFTER DELETE AS BEGIN
                  IF EXISTS (SELECT 1 FROM deleted WHERE V = 77)
                      THROW 50004, 'bad del', 1;
              END;
              GO
              DECLARE @res TABLE (CErr INT, Xs INT);
              BEGIN TRAN;
              BEGIN TRY
                  DELETE FROM dbo.T7C WHERE Id = 20;
              END TRY
              BEGIN CATCH
                  BEGIN TRY
                      COMMIT TRAN;
                  END TRY
                  BEGIN CATCH
                      INSERT INTO @res VALUES (ERROR_NUMBER(), XACT_STATE());
                  END CATCH;
              END CATCH;
              IF @@TRANCOUNT > 0 ROLLBACK TRAN;
              SELECT CErr, Xs FROM @res;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_trigger_semantics_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "TRIGGER SEMANTICS (ITEMS 1-4) MATRIX",
        TRIGGER_SEMANTICS_CASES,
        "tsql_lite_trig_sem",
    ));
}

const BINDING_EDGE_CASES: &[MegaCase] = &[
    MegaCase {
        name: "empty_outer_chained_apply_and_trailing_join",
        sql: "CREATE TABLE dbo.BeOuter (Id INT PRIMARY KEY, K INT);
              CREATE TABLE dbo.BeMid (K INT, SubK INT);
              CREATE TABLE dbo.BeLeaf (SubK INT, Label VARCHAR(20));
              CREATE TABLE dbo.BeExtra (Id INT, Note VARCHAR(20));
              SELECT o.Id, m.SubK, l.Label, e.Note
              FROM dbo.BeOuter o
              OUTER APPLY (SELECT MAX(x.SubK) AS SubK FROM dbo.BeMid x WHERE x.K = o.K) m
              OUTER APPLY (SELECT MAX(y.Label) AS Label FROM dbo.BeLeaf y WHERE y.SubK = m.SubK) l
              LEFT JOIN dbo.BeExtra e ON e.Id = o.Id;",
        ordered: true,
    },
    MegaCase {
        name: "empty_cte_window_with_wildcard_preserves_columns",
        sql: "CREATE TABLE dbo.BeEmptyW (Id INT PRIMARY KEY, Grp INT, Val INT);
              WITH Ranked AS (
                  SELECT ROW_NUMBER() OVER (PARTITION BY Grp ORDER BY Id DESC) AS Rn, *
                  FROM dbo.BeEmptyW
              )
              SELECT Id, Grp, Val FROM Ranked WHERE Rn = 1;",
        ordered: true,
    },
    MegaCase {
        name: "empty_merge_output_references_source_alias",
        sql: "CREATE TABLE dbo.BeTarget (Id INT PRIMARY KEY, Val VARCHAR(20));
              DECLARE @src TABLE (Seq INT, Id INT, Val VARCHAR(20));
              DECLARE @out TABLE (Seq INT, Id INT, Act VARCHAR(10));
              MERGE dbo.BeTarget AS T
              USING @src AS S ON T.Id = S.Id
              WHEN NOT MATCHED THEN INSERT (Id, Val) VALUES (S.Id, S.Val)
              OUTPUT S.Seq, S.Id, $action INTO @out (Seq, Id, Act);
              SELECT Seq, Id, Act FROM @out;",
        ordered: true,
    },
    MegaCase {
        name: "not_exists_join_on_references_outer_column",
        sql: "CREATE TABLE dbo.BeO (Id INT PRIMARY KEY, Kind INT);
              CREATE TABLE dbo.BeA (Id INT, RefId INT);
              CREATE TABLE dbo.BeB (Id INT, Kind INT);
              INSERT INTO dbo.BeO VALUES (1, 10), (2, 20);
              INSERT INTO dbo.BeA VALUES (100, 1), (200, 2);
              INSERT INTO dbo.BeB VALUES (100, 99), (200, 20);
              SELECT o.Id
              FROM dbo.BeO o
              WHERE NOT EXISTS (
                  SELECT 1
                  FROM dbo.BeA a
                  JOIN dbo.BeB b ON b.Id = a.Id AND b.Kind <> o.Kind
                  WHERE a.RefId = o.Id
              )
              ORDER BY o.Id;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_binding_edge_cases_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "BINDING EDGE CASES MATRIX",
        BINDING_EDGE_CASES,
        "tsql_lite_bind_edge",
    ));
}

const LIVE_PARITY_V0379_CASES: &[MegaCase] = &[
    MegaCase {
        name: "top_level_union_intersect_precedence",
        sql: "SELECT 1 AS x UNION SELECT 2 INTERSECT SELECT 2;",
        ordered: false,
    },
    MegaCase {
        name: "parenthesized_union_intersect_precedence",
        sql: "(SELECT 1 AS x) UNION (SELECT 2) INTERSECT (SELECT 2);",
        ordered: false,
    },
    MegaCase {
        name: "scalar_variable_survives_rollback",
        sql: "DECLARE @x INT = 10; BEGIN TRAN; SET @x = 20; ROLLBACK; SELECT @x AS x_after;",
        ordered: true,
    },
    MegaCase {
        name: "scalar_variable_survives_savepoint_rollback",
        sql: "CREATE TABLE dbo.LpSp (Id INT);
              DECLARE @x INT = 0;
              BEGIN TRAN;
              SET @x = 1;
              INSERT INTO dbo.LpSp VALUES (@x);
              SAVE TRAN sp1;
              SET @x = 2;
              INSERT INTO dbo.LpSp VALUES (@x);
              ROLLBACK TRAN sp1;
              COMMIT;
              SELECT (SELECT COUNT(*) FROM dbo.LpSp) AS cnt, @x AS x_after;",
        ordered: true,
    },
    MegaCase {
        name: "nested_rollback_in_proc_raises_266_and_zeroes_trancount",
        sql: "CREATE TABLE dbo.LpProcT (Id INT);
              GO
              CREATE PROCEDURE dbo.LpRbProc AS
              BEGIN
                  BEGIN TRAN;
                  INSERT INTO dbo.LpProcT VALUES (1);
                  ROLLBACK TRAN;
                  RETURN 7;
              END;
              GO
              DECLARE @err INT = 0, @rc INT = -1;
              BEGIN TRAN;
              BEGIN TRY
                  EXEC @rc = dbo.LpRbProc;
              END TRY
              BEGIN CATCH
                  SET @err = ERROR_NUMBER();
              END CATCH;
              SELECT @rc AS rc, @err AS err, @@TRANCOUNT AS tc, (SELECT COUNT(*) FROM dbo.LpProcT) AS cnt;",
        ordered: true,
    },
    MegaCase {
        name: "commit_without_tx_raises_3902",
        sql: "BEGIN TRY COMMIT TRAN; END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS err; END CATCH;",
        ordered: true,
    },
    MegaCase {
        name: "rollback_without_tx_raises_3903",
        sql: "BEGIN TRY ROLLBACK TRAN; END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS err; END CATCH;",
        ordered: true,
    },
    MegaCase {
        name: "rollback_missing_savepoint_raises_6401",
        sql: "BEGIN TRAN;
              DECLARE @err INT = 0;
              BEGIN TRY ROLLBACK TRAN no_such_sp; END TRY BEGIN CATCH SET @err = ERROR_NUMBER(); END CATCH;
              IF @@TRANCOUNT > 0 ROLLBACK TRAN;
              SELECT @err AS err;",
        ordered: true,
    },
    MegaCase {
        name: "savepoint_rollback_in_doomed_tx_raises_3931",
        sql: "CREATE TABLE dbo.LpDoom (Id INT PRIMARY KEY);
              SET XACT_ABORT ON;
              DECLARE @err INT = 0, @xs INT = 0;
              BEGIN TRAN;
              SAVE TRAN sp1;
              BEGIN TRY
                  INSERT INTO dbo.LpDoom VALUES (1);
                  INSERT INTO dbo.LpDoom VALUES (1);
              END TRY
              BEGIN CATCH
                  BEGIN TRY
                      ROLLBACK TRAN sp1;
                  END TRY
                  BEGIN CATCH
                      SET @err = ERROR_NUMBER();
                      SET @xs = XACT_STATE();
                  END CATCH;
              END CATCH;
              IF @@TRANCOUNT > 0 ROLLBACK TRAN;
              SELECT @err AS err, @xs AS xs;",
        ordered: true,
    },
    MegaCase {
        name: "empty_unpivot_invalid_column_raises_207",
        sql: "CREATE TABLE dbo.LpU (Id INT, A INT);
              SELECT Id, K, V FROM dbo.LpU UNPIVOT (V FOR K IN (A, BogusCol)) AS P;",
        ordered: true,
    },
    MegaCase {
        name: "ambiguous_column_empty_join_raises_209",
        sql: "CREATE TABLE dbo.LpA (Id INT);
              CREATE TABLE dbo.LpB (Id INT);
              SELECT Id FROM dbo.LpA JOIN dbo.LpB ON dbo.LpA.Id = dbo.LpB.Id;",
        ordered: true,
    },
    MegaCase {
        name: "ambiguous_column_matching_join_raises_209",
        sql: "CREATE TABLE dbo.LpA2 (Id INT);
              CREATE TABLE dbo.LpB2 (Id INT);
              INSERT INTO dbo.LpA2 VALUES (1);
              INSERT INTO dbo.LpB2 VALUES (1);
              SELECT Id FROM dbo.LpA2 JOIN dbo.LpB2 ON dbo.LpA2.Id = dbo.LpB2.Id;",
        ordered: true,
    },
    MegaCase {
        name: "lag_div0_propagates_8134",
        sql: "CREATE TABLE dbo.LpW1 (Id INT, D INT);
              INSERT INTO dbo.LpW1 VALUES (1, 1), (2, 0);
              SELECT Id, LAG(10 / D, 1) OVER (ORDER BY Id) AS PrevVal FROM dbo.LpW1;",
        ordered: true,
    },
    MegaCase {
        name: "within_group_div0_propagates_8134",
        sql: "CREATE TABLE dbo.LpW2 (Id INT, D INT);
              INSERT INTO dbo.LpW2 VALUES (1, 1), (2, 0);
              SELECT STRING_AGG(CAST(Id AS VARCHAR(10)), ',') WITHIN GROUP (ORDER BY 10 / D) AS Agg FROM dbo.LpW2;",
        ordered: true,
    },
    MegaCase {
        name: "window_sum_div0_propagates_8134",
        sql: "CREATE TABLE dbo.LpW3 (Id INT, D INT);
              INSERT INTO dbo.LpW3 VALUES (1, 1), (2, 0);
              SELECT Id, SUM(10 / D) OVER () AS S FROM dbo.LpW3;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_live_parity_v0379_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "LIVE PARITY V0.3.79 REGRESSION MATRIX",
        LIVE_PARITY_V0379_CASES,
        "tsql_lite_lp_v0379",
    ));
}

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_fault_unpivot_tx_fuzz_differential() {
    let seed: u64 = 0xFA01_7A20_2026_0379;
    let mut rng = Rng::new(seed);
    let report_only = std::env::var("SQLSERVER_FUZZ_REPORT_ONLY").is_ok();

    let setup_sql = "
        CREATE TABLE dbo.FzA (Id INT PRIMARY KEY, K INT, D INT, A INT, B INT);
        CREATE TABLE dbo.FzB (Id INT PRIMARY KEY, K INT, D INT, Note VARCHAR(20));
        CREATE TABLE dbo.FzEmpty (Id INT PRIMARY KEY, K INT, D INT, A INT, B INT);
        CREATE TABLE dbo.FzEmpty2 (Id INT PRIMARY KEY, K INT, D INT);
        INSERT INTO dbo.FzA VALUES (1, 10, 2, 5, NULL), (2, 20, 0, NULL, 7), (3, 30, 5, 11, 13);
        INSERT INTO dbo.FzB VALUES (1, 10, 1, 'x'), (4, 40, 0, 'y');
    ";

    let mut cases: Vec<(String, String, bool)> = Vec::new();

    // Family 1: Unqualified column ambiguity across empty, non-matching, and matching joins
    let join_kinds = ["INNER JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL OUTER JOIN", "CROSS JOIN"];
    let ambig_cols = ["Id", "K", "D"];
    let unq_pairs = [
        ("FzA", "FzB"),
        ("FzEmpty", "FzEmpty2"),
        ("FzA", "FzEmpty2"),
    ];
    for i in 0..30 {
        let (t1, t2) = *rng.pick(&unq_pairs);
        let jk = *rng.pick(&join_kinds);
        let col = *rng.pick(&ambig_cols);
        let on = if jk == "CROSS JOIN" {
            String::new()
        } else {
            " ON l.Id = r.Id".to_string()
        };
        let sel = if i % 5 == 0 {
            format!("SELECT l.Id FROM dbo.{t1} l {jk} dbo.{t2} r{on} ORDER BY {col};")
        } else {
            format!("SELECT {col} FROM dbo.{t1} l {jk} dbo.{t2} r{on};")
        };
        cases.push((format!("AMBIG_{i}"), sel, true));
    }

    // Family 2: Empty & populated UNPIVOT with valid and mutated/bogus column names
    let unpiv_tables = ["FzA", "FzEmpty"];
    let col_sets: &[&[&str]] = &[
        &["A", "B"],
        &["A", "BogusCol"],
        &["NoCol1", "NoCol2"],
        &["B", "A"],
    ];
    for i in 0..24 {
        let tbl = *rng.pick(&unpiv_tables);
        let cols = *rng.pick(col_sets);
        let col_list = cols.join(", ");
        let sql = format!(
            "SELECT Id, KName, Val FROM dbo.{tbl} UNPIVOT (Val FOR KName IN ({col_list})) AS u ORDER BY Id, KName;"
        );
        cases.push((format!("UNPIV_{i}"), sql, true));
    }

    // Family 3: Fault-injection expressions in window functions & WITHIN GROUP
    let fault_exprs = ["10 / D", "1 / 0", "CAST('not_a_num' AS INT)", "10 / NULLIF(D, 0)"];
    let win_templates = [
        "LAG({e}, 1) OVER (ORDER BY Id)",
        "LEAD({e}, 1) OVER (ORDER BY Id)",
        "FIRST_VALUE({e}) OVER (ORDER BY Id)",
        "LAST_VALUE({e}) OVER (ORDER BY Id)",
        "SUM({e}) OVER ()",
        "AVG({e}) OVER ()",
        "MIN({e}) OVER (ORDER BY Id)",
        "MAX({e}) OVER (ORDER BY Id)",
    ];
    for i in 0..32 {
        let e = *rng.pick(&fault_exprs);
        let tpl = *rng.pick(&win_templates);
        let expr_sql = tpl.replace("{e}", e);
        let tbl = if i % 4 == 0 { "FzEmpty" } else { "FzA" };
        cases.push((
            format!("WIN_FAULT_{i}"),
            format!("SELECT Id, {expr_sql} AS v FROM dbo.{tbl} ORDER BY Id;"),
            true,
        ));
    }
    for i in 0..8 {
        let e = *rng.pick(&fault_exprs);
        let tbl = if i % 4 == 0 { "FzEmpty" } else { "FzA" };
        cases.push((
            format!("WG_FAULT_{i}"),
            format!("SELECT STRING_AGG(CAST(Id AS VARCHAR(10)), ',') WITHIN GROUP (ORDER BY {e}) AS v FROM dbo.{tbl};"),
            true,
        ));
    }

    // Family 4: Randomized transaction / savepoint / @x / XACT_ABORT state-machine sequences
    let tx_ops = [
        "BEGIN TRAN;",
        "SAVE TRAN sp1;",
        "COMMIT TRAN;",
        "ROLLBACK TRAN;",
        "ROLLBACK TRAN sp1;",
        "ROLLBACK TRAN missing_sp;",
        "SET @x = @x + 1;",
    ];
    for i in 0..40 {
        let xa = if i % 2 == 0 { "ON" } else { "OFF" };
        let mut body = format!(
            "SET XACT_ABORT {xa}; DECLARE @x INT = 0, @last_err INT = 0;\n"
        );
        let steps = 3 + rng.usize(4);
        for s in 0..steps {
            let op = if s == 2 && i % 3 == 0 {
                "INSERT INTO dbo.FzTx VALUES (1); INSERT INTO dbo.FzTx VALUES (1);"
            } else {
                *rng.pick(&tx_ops)
            };
            body.push_str(&format!(
                "BEGIN TRY {op} END TRY BEGIN CATCH SET @last_err = ERROR_NUMBER(); END CATCH;\n"
            ));
        }
        body.push_str(
            "DECLARE @tc INT = @@TRANCOUNT, @xs INT = XACT_STATE();\n\
             IF @@TRANCOUNT > 0 ROLLBACK TRAN;\n\
             SELECT @x AS x_val, @last_err AS last_err, @tc AS tc, @xs AS xs, (SELECT COUNT(*) FROM dbo.FzTx) AS cnt;",
        );
        cases.push((format!("TX_SM_{i}"), body, true));
    }

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async move {
        let cfg = LiveSqlServerConfig::from_env();
        let mut client = connect_sqlserver(&cfg).await.expect("connect sqlserver");
        let db_name = format!("tsql_lite_fault_tx_{}", std::process::id());
        let drop_sql = format!(
            "IF DB_ID('{db_name}') IS NOT NULL BEGIN ALTER DATABASE [{db_name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; DROP DATABASE [{db_name}]; END;"
        );
        let _ = run_sqlserver_batch_detailed(&mut client, "USE master;").await;
        let _ = run_sqlserver_batch_detailed(&mut client, &drop_sql).await;
        run_sqlserver_batch_detailed(&mut client, &format!("CREATE DATABASE [{db_name}];"))
            .await
            .unwrap();
        run_sqlserver_batch_detailed(&mut client, &format!("USE [{db_name}];"))
            .await
            .unwrap();
        run_sqlserver_batch_detailed(&mut client, setup_sql)
            .await
            .unwrap();
        run_sqlserver_batch_detailed(&mut client, "CREATE TABLE dbo.FzTx (Id INT PRIMARY KEY);")
            .await
            .unwrap();

        let base_engine = Engine::new();
        run_tsql_lite_batch_detailed(&base_engine, setup_sql).unwrap();

        let mut pass = 0usize;
        let mut fails: Vec<String> = Vec::new();
        for (name, sql, ordered) in &cases {
            let (ss_res, tl_res) = if name.starts_with("TX_SM_") {
                let _ = run_sqlserver_batch_detailed(&mut client, "IF @@TRANCOUNT > 0 ROLLBACK TRAN; DELETE FROM dbo.FzTx;").await;
                let ss = run_sqlserver_batch_detailed(&mut client, sql).await;
                let _ = run_sqlserver_batch_detailed(&mut client, "IF @@TRANCOUNT > 0 ROLLBACK TRAN;").await;

                let eng = Engine::new();
                run_tsql_lite_batch_detailed(&eng, "CREATE TABLE dbo.FzTx (Id INT PRIMARY KEY);").unwrap();
                let tl = run_tsql_lite_batch_detailed(&eng, sql);
                (ss, tl)
            } else {
                let ss = run_sqlserver_batch_detailed(&mut client, sql).await;
                let tl = run_tsql_lite_batch_detailed(&base_engine, sql);
                (ss, tl)
            };

            match (ss_res, tl_res) {
                (Ok(s), Ok(t)) if exact_rows_equal(&s, &t, *ordered) => pass += 1,
                (Err(se), Err(te)) if se.code == te.code => pass += 1,
                (sr, tr) => fails.push(format!(
                    "[{name}] DIVERGENCE\n  sql: {sql}\n  sqlserver: {sr:?}\n  tsql-lite: {tr:?}"
                )),
            }
        }

        let _ = run_sqlserver_batch_detailed(&mut client, "USE master;").await;
        let _ = run_sqlserver_batch_detailed(&mut client, &drop_sql).await;

        println!("\n=== FAULT / UNPIVOT / AMBIG / TX-SM FUZZ: {pass}/{} ===", cases.len());
        for f in &fails {
            println!("\nFAIL: {f}");
        }
        if !report_only && !fails.is_empty() {
            panic!("{} divergence(s) in fault/unpivot/ambig/tx-sm fuzz", fails.len());
        }
    });
}

const LIVE_SWEEP_V0381_SCALAR_BOUNDARY_CASES: &[MegaCase] = &[
    MegaCase { name: "empty_str_plus_int", sql: "SELECT '' + 1;", ordered: true },
    MegaCase { name: "space_str_plus_int", sql: "SELECT '   ' + 1;", ordered: true },
    MegaCase { name: "cast_null_int_plus_bad_str_245", sql: "SELECT CAST(NULL AS INT) + 'abc';", ordered: true },
    MegaCase { name: "cast_null_int_plus_num_str", sql: "SELECT CAST(NULL AS INT) + '123';", ordered: true },
    MegaCase { name: "var_null_int_plus_bad_str_245", sql: "DECLARE @x INT = NULL; SELECT @x + 'abc';", ordered: true },
    MegaCase { name: "col_null_int_plus_bad_str_245", sql: "CREATE TABLE dbo.NpCol (n INT NULL); INSERT INTO dbo.NpCol VALUES (NULL); SELECT n + 'abc' FROM dbo.NpCol;", ordered: true },
    MegaCase { name: "cast_null_int_sub_bad_str_245", sql: "SELECT CAST(NULL AS INT) - 'abc';", ordered: true },
    MegaCase { name: "bitwise_not_bit_zero", sql: "SELECT ~CAST(0 AS BIT);", ordered: true },
    MegaCase { name: "bitwise_not_bit_one", sql: "SELECT ~CAST(1 AS BIT);", ordered: true },
    MegaCase { name: "left_neg_len_536", sql: "SELECT LEFT('abc', -1);", ordered: true },
    MegaCase { name: "right_neg_len_536", sql: "SELECT RIGHT('abc', -1);", ordered: true },
    MegaCase { name: "translate_len_mismatch_9828", sql: "SELECT TRANSLATE('abc', 'ab', 'x');", ordered: true },
    MegaCase { name: "sqrt_neg_3623", sql: "SELECT SQRT(-1);", ordered: true },
    MegaCase { name: "log_zero_3623", sql: "SELECT LOG(0);", ordered: true },
    MegaCase { name: "log_neg_3623", sql: "SELECT LOG(-1);", ordered: true },
    MegaCase { name: "log10_zero_3623", sql: "SELECT LOG10(0);", ordered: true },
    MegaCase { name: "abs_int_min_8115", sql: "SELECT ABS(-2147483647 - 1);", ordered: true },
    MegaCase { name: "power_float_overflow_8115", sql: "SELECT POWER(10.0, 400);", ordered: true },
    MegaCase { name: "power_int_overflow_232", sql: "SELECT POWER(2, 31);", ordered: true },
    MegaCase { name: "datefromparts_invalid_289", sql: "SELECT DATEFROMPARTS(2023, 2, 29);", ordered: true },
    MegaCase { name: "datetimefromparts_invalid_289", sql: "SELECT DATETIMEFROMPARTS(2023, 2, 29, 0, 0, 0, 0);", ordered: true },
    MegaCase { name: "datetimefromparts_year_oob_289", sql: "SELECT DATETIMEFROMPARTS(1752, 1, 1, 0, 0, 0, 0);", ordered: true },
    MegaCase { name: "timefromparts_invalid_289", sql: "SELECT TIMEFROMPARTS(25, 0, 0, 0, 0);", ordered: true },
    MegaCase { name: "smalldatetimefromparts_invalid_289", sql: "SELECT SMALLDATETIMEFROMPARTS(1899, 1, 1, 0, 0);", ordered: true },
    MegaCase { name: "datetimeoffsetfromparts_invalid_289", sql: "SELECT DATETIMEOFFSETFROMPARTS(2023, 2, 29, 0, 0, 0, 0, 0, 0, 0);", ordered: true },
    MegaCase { name: "json_value_bad_json_13609", sql: "SELECT JSON_VALUE('{bad', '$.a');", ordered: true },
    MegaCase { name: "json_query_scalar_strict_13624", sql: "SELECT JSON_QUERY('{\"a\":1}', 'strict $.a');", ordered: true },
    MegaCase { name: "cast_bad_guid_8169", sql: "SELECT CAST('not-a-guid' AS UNIQUEIDENTIFIER);", ordered: true },
];

const LIVE_SWEEP_V0381_NEGATIVE_CLAUSE_CASES: &[MegaCase] = &[
    MegaCase { name: "iif_null_cond_4145", sql: "SELECT IIF(NULL, 'a', 'b');", ordered: true },
    MegaCase { name: "iif_int_cond_4145", sql: "SELECT IIF(1, 'a', 'b');", ordered: true },
    MegaCase { name: "iif_bit_cast_cond_4145", sql: "SELECT IIF(CAST(1 AS BIT), 'a', 'b');", ordered: true },
    MegaCase { name: "iif_cast_null_int_cond_4145", sql: "SELECT IIF(CAST(NULL AS INT), 'a', 'b');", ordered: true },
    MegaCase { name: "iif_bool_unknown_false_branch", sql: "SELECT IIF(NULL = 1, 'a', 'b');", ordered: true },
    MegaCase { name: "order_by_ordinal_oob_108", sql: "SELECT 1 AS a ORDER BY 2;", ordered: true },
    MegaCase { name: "order_by_ordinal_zero_108", sql: "SELECT 1 AS a ORDER BY 0;", ordered: true },
    MegaCase { name: "group_by_ordinal_164", sql: "CREATE TABLE dbo.NcG (a INT); SELECT a FROM dbo.NcG GROUP BY 1;", ordered: true },
    MegaCase { name: "fetch_without_offset_153", sql: "CREATE TABLE dbo.NcF (a INT); SELECT a FROM dbo.NcF ORDER BY a FETCH NEXT 1 ROWS ONLY;", ordered: true },
    MegaCase { name: "union_arity_mismatch_205", sql: "SELECT 1 UNION SELECT 1, 2;", ordered: true },
    MegaCase { name: "ntile_zero_4116", sql: "CREATE TABLE dbo.NcN (a INT); INSERT INTO dbo.NcN VALUES (1); SELECT NTILE(0) OVER (ORDER BY a) FROM dbo.NcN;", ordered: true },
    MegaCase { name: "ntile_neg_4116", sql: "CREATE TABLE dbo.NcN2 (a INT); INSERT INTO dbo.NcN2 VALUES (1); SELECT NTILE(-1) OVER (ORDER BY a) FROM dbo.NcN2;", ordered: true },
    MegaCase { name: "percentile_cont_oob_8727", sql: "CREATE TABLE dbo.NcP (a INT); INSERT INTO dbo.NcP VALUES (1),(2); SELECT PERCENTILE_CONT(1.5) WITHIN GROUP (ORDER BY a) OVER () FROM dbo.NcP;", ordered: true },
    MegaCase { name: "row_number_no_order_4112", sql: "CREATE TABLE dbo.NcR (a INT); INSERT INTO dbo.NcR VALUES (1); SELECT ROW_NUMBER() OVER () FROM dbo.NcR;", ordered: true },
    MegaCase { name: "rank_no_order_4112", sql: "CREATE TABLE dbo.NcR2 (a INT); INSERT INTO dbo.NcR2 VALUES (1); SELECT RANK() OVER () FROM dbo.NcR2;", ordered: true },
];

const LIVE_SWEEP_V0381_DDL_DML_PROC_CASES: &[MegaCase] = &[
    MegaCase {
        name: "identity_not_rolled_back_on_rollback",
        sql: "CREATE TABLE dbo.DdId (id INT IDENTITY(1,1) PRIMARY KEY, v INT);
              BEGIN TRAN; INSERT INTO dbo.DdId (v) VALUES (1); ROLLBACK;
              INSERT INTO dbo.DdId (v) VALUES (2);
              SELECT id FROM dbo.DdId;",
        ordered: true,
    },
    MegaCase {
        name: "explicit_null_overrides_default",
        sql: "CREATE TABLE dbo.DdDef (a INT DEFAULT 9);
              INSERT INTO dbo.DdDef (a) VALUES (NULL);
              SELECT a FROM dbo.DdDef;",
        ordered: true,
    },
    MegaCase {
        name: "computed_col_update_271",
        sql: "CREATE TABLE dbo.DdCompU (a INT, b AS a * 2); INSERT INTO dbo.DdCompU (a) VALUES (3); UPDATE dbo.DdCompU SET b = 10;",
        ordered: true,
    },
    MegaCase {
        name: "computed_col_insert_271",
        sql: "CREATE TABLE dbo.DdCompI (a INT, b AS a * 2); INSERT INTO dbo.DdCompI (a, b) VALUES (3, 6);",
        ordered: true,
    },
    MegaCase {
        name: "alter_drop_missing_col_4924",
        sql: "CREATE TABLE dbo.DdDropC (a INT); ALTER TABLE dbo.DdDropC DROP COLUMN nope;",
        ordered: true,
    },
    MegaCase {
        name: "drop_missing_table_3701",
        sql: "DROP TABLE dbo.no_such_tbl_v0381;",
        ordered: true,
    },
    MegaCase {
        name: "throw_outside_catch_10704",
        sql: "THROW;",
        ordered: true,
    },
    MegaCase {
        name: "throw_below_50000_35100",
        sql: "THROW 49999, 'bad', 1;",
        ordered: true,
    },
    MegaCase {
        name: "exec_missing_param_201",
        sql: "CREATE PROCEDURE dbo.DdProc1 @a INT AS SELECT @a;\nGO\nEXEC dbo.DdProc1;",
        ordered: true,
    },
    MegaCase {
        name: "exec_too_many_args_8144",
        sql: "CREATE PROCEDURE dbo.DdProc2 @a INT AS SELECT @a;\nGO\nEXEC dbo.DdProc2 1, 2;",
        ordered: true,
    },
    MegaCase {
        name: "exec_unknown_param_required_missing_201",
        sql: "CREATE PROCEDURE dbo.DdProc3 @a INT AS SELECT @a;\nGO\nEXEC dbo.DdProc3 @nope = 1;",
        ordered: true,
    },
    MegaCase {
        name: "exec_unknown_param_optional_8145",
        sql: "CREATE PROCEDURE dbo.DdProc4 @a INT = 1 AS SELECT @a;\nGO\nEXEC dbo.DdProc4 @nope = 1;",
        ordered: true,
    },
    MegaCase {
        name: "deallocate_missing_cursor_16916",
        sql: "DEALLOCATE no_such_cur_v0381;",
        ordered: true,
    },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_scalar_boundary_v0381_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "SCALAR BOUNDARY V0.3.81 MATRIX",
        LIVE_SWEEP_V0381_SCALAR_BOUNDARY_CASES,
        "tsql_lite_sb_v0381",
    ));
}

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_negative_clause_v0381_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "NEGATIVE CLAUSE V0.3.81 MATRIX",
        LIVE_SWEEP_V0381_NEGATIVE_CLAUSE_CASES,
        "tsql_lite_nc_v0381",
    ));
}

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_ddl_dml_proc_v0381_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "DDL/DML/PROC ERROR V0.3.81 MATRIX",
        LIVE_SWEEP_V0381_DDL_DML_PROC_CASES,
        "tsql_lite_dd_v0381",
    ));
}

// ── Live Sweep V0.3.82: 35+ parity fixes & generalized matrices ─────────

const LIVE_SWEEP_V0382_SCALAR_COERCION_CASES: &[MegaCase] = &[
    MegaCase { name: "bitwise_not_tinyint_0", sql: "SELECT ~CAST(0 AS TINYINT);", ordered: true },
    MegaCase { name: "bitwise_not_tinyint_5", sql: "SELECT ~CAST(5 AS TINYINT);", ordered: true },
    MegaCase { name: "bitwise_not_tinyint_255", sql: "SELECT ~CAST(255 AS TINYINT);", ordered: true },
    MegaCase { name: "bitwise_not_smallint_5", sql: "SELECT ~CAST(5 AS SMALLINT);", ordered: true },
    MegaCase { name: "bitwise_not_int_0", sql: "SELECT ~CAST(0 AS INT);", ordered: true },
    MegaCase { name: "bitwise_not_bigint_0", sql: "SELECT ~CAST(0 AS BIGINT);", ordered: true },
    MegaCase { name: "abs_tinyint_basetype", sql: "SELECT ABS(CAST(5 AS TINYINT)), CAST(SQL_VARIANT_PROPERTY(ABS(CAST(5 AS TINYINT)), 'BaseType') AS VARCHAR(20));", ordered: true },
    MegaCase { name: "abs_smallint_min_widens_int", sql: "SELECT ABS(CAST(-32768 AS SMALLINT)), CAST(SQL_VARIANT_PROPERTY(ABS(CAST(-32768 AS SMALLINT)), 'BaseType') AS VARCHAR(20));", ordered: true },
    MegaCase { name: "abs_bigint_basetype", sql: "SELECT ABS(CAST(-5 AS BIGINT)), CAST(SQL_VARIANT_PROPERTY(ABS(CAST(-5 AS BIGINT)), 'BaseType') AS VARCHAR(20));", ordered: true },
    MegaCase { name: "abs_bigint_min_8115", sql: "SELECT ABS(CAST(-9223372036854775807 - CAST(1 AS BIGINT) AS BIGINT));", ordered: true },
    MegaCase { name: "radians_tinyint_trunc", sql: "SELECT RADIANS(CAST(180 AS TINYINT)), CAST(SQL_VARIANT_PROPERTY(RADIANS(CAST(180 AS TINYINT)), 'BaseType') AS VARCHAR(20));", ordered: true },
    MegaCase { name: "radians_smallint_trunc", sql: "SELECT RADIANS(CAST(180 AS SMALLINT)), CAST(SQL_VARIANT_PROPERTY(RADIANS(CAST(180 AS SMALLINT)), 'BaseType') AS VARCHAR(20));", ordered: true },
    MegaCase { name: "radians_int_trunc", sql: "SELECT RADIANS(180), CAST(SQL_VARIANT_PROPERTY(RADIANS(180), 'BaseType') AS VARCHAR(20));", ordered: true },
    MegaCase { name: "radians_bigint_trunc", sql: "SELECT RADIANS(CAST(180 AS BIGINT)), CAST(SQL_VARIANT_PROPERTY(RADIANS(CAST(180 AS BIGINT)), 'BaseType') AS VARCHAR(20));", ordered: true },
    MegaCase { name: "radians_decimal_float", sql: "SELECT RADIANS(180.0);", ordered: true },
    MegaCase { name: "degrees_int_trunc", sql: "SELECT DEGREES(1), CAST(SQL_VARIANT_PROPERTY(DEGREES(1), 'BaseType') AS VARCHAR(20));", ordered: true },
    MegaCase { name: "degrees_bigint_trunc", sql: "SELECT DEGREES(CAST(1 AS BIGINT)), CAST(SQL_VARIANT_PROPERTY(DEGREES(CAST(1 AS BIGINT)), 'BaseType') AS VARCHAR(20));", ordered: true },
    MegaCase { name: "exp_overflow_8115", sql: "SELECT EXP(1000);", ordered: true },
    MegaCase { name: "cast_tinyint_to_varchar_star", sql: "SELECT CAST(CAST(200 AS TINYINT) AS VARCHAR(2));", ordered: true },
    MegaCase { name: "cast_smallint_to_varchar_star", sql: "SELECT CAST(CAST(12345 AS SMALLINT) AS VARCHAR(3));", ordered: true },
    MegaCase { name: "cast_int_to_varchar_star", sql: "SELECT CAST(12345 AS VARCHAR(3));", ordered: true },
    MegaCase { name: "cast_int_to_char_star", sql: "SELECT CAST(12345 AS CHAR(3));", ordered: true },
    MegaCase { name: "cast_bigint_to_varchar_8115", sql: "SELECT CAST(CAST(12345 AS BIGINT) AS VARCHAR(3));", ordered: true },
    MegaCase { name: "cast_int_to_nvarchar_8115", sql: "SELECT CAST(12345 AS NVARCHAR(3));", ordered: true },
    MegaCase { name: "isnull_tinyint_bad_str_245", sql: "SELECT ISNULL(CAST(NULL AS TINYINT), 'abc');", ordered: true },
    MegaCase { name: "isnull_smallint_bad_str_245", sql: "SELECT ISNULL(CAST(NULL AS SMALLINT), 'abc');", ordered: true },
    MegaCase { name: "isnull_int_bad_str_245", sql: "SELECT ISNULL(CAST(NULL AS INT), 'abc');", ordered: true },
    MegaCase { name: "isnull_bit_bad_str_245", sql: "SELECT ISNULL(CAST(NULL AS BIT), 'abc');", ordered: true },
    MegaCase { name: "isnull_bigint_bad_str_8114", sql: "SELECT ISNULL(CAST(NULL AS BIGINT), 'abc');", ordered: true },
    MegaCase { name: "isnull_decimal_bad_str_8114", sql: "SELECT ISNULL(CAST(NULL AS DECIMAL(10,2)), 'abc');", ordered: true },
    MegaCase { name: "isnull_float_bad_str_8114", sql: "SELECT ISNULL(CAST(NULL AS FLOAT), 'abc');", ordered: true },
    MegaCase { name: "isnull_money_bad_str_235", sql: "SELECT ISNULL(CAST(NULL AS MONEY), 'abc');", ordered: true },
    MegaCase { name: "isnull_int_num_str_coerces", sql: "SELECT ISNULL(CAST(NULL AS INT), '42');", ordered: true },
    MegaCase { name: "isdate_min_boundary", sql: "SELECT ISDATE('1752-12-31'), ISDATE('1753-01-01'), ISDATE('2024-02-29'), ISDATE('2023-02-29'), ISDATE(''), ISDATE(NULL);", ordered: true },
    MegaCase { name: "isnumeric_fortran_d_and_edges", sql: "SELECT ISNUMERIC('1d5'), ISNUMERIC('1D5'), ISNUMERIC('1e5'), ISNUMERIC('$10'), ISNUMERIC('1,000'), ISNUMERIC('+'), ISNUMERIC('-'), ISNUMERIC('.'), ISNUMERIC(''), ISNUMERIC('abc');", ordered: true },
    MegaCase { name: "substring_len_neg_536", sql: "SELECT SUBSTRING('abc', 1, -1);", ordered: true },
];

const LIVE_SWEEP_V0382_CLAUSE_ARITY_CASES: &[MegaCase] = &[
    MegaCase { name: "concat_1_arg_189", sql: "SELECT CONCAT('a');", ordered: true },
    MegaCase { name: "concat_ws_2_args_189", sql: "SELECT CONCAT_WS(',', 'a');", ordered: true },
    MegaCase { name: "coalesce_1_arg_102", sql: "SELECT COALESCE(1);", ordered: true },
    MegaCase { name: "coalesce_all_null_4127", sql: "SELECT COALESCE(NULL, NULL);", ordered: true },
    MegaCase { name: "iif_both_null_8133", sql: "SELECT IIF(1=1, NULL, NULL);", ordered: true },
    MegaCase { name: "case_all_null_8133", sql: "SELECT CASE WHEN 1=1 THEN NULL ELSE NULL END;", ordered: true },
    MegaCase { name: "ntile_null_bucket_4116", sql: "CREATE TABLE wnn (k INT); INSERT INTO wnn VALUES (1); SELECT NTILE(NULL) OVER (ORDER BY k) FROM wnn;", ordered: true },
    MegaCase { name: "nested_window_4109", sql: "CREATE TABLE wn (k INT); SELECT ROW_NUMBER() OVER (ORDER BY ROW_NUMBER() OVER (ORDER BY k)) FROM wn;", ordered: true },
    MegaCase { name: "top_with_ties_no_order_by_1062", sql: "CREATE TABLE ttn (a INT); SELECT TOP (1) WITH TIES a FROM ttn;", ordered: true },
    MegaCase { name: "union_order_by_non_output_104", sql: "CREATE TABLE uo (a INT, b INT); SELECT a FROM uo UNION SELECT a FROM uo ORDER BY b;", ordered: true },
    MegaCase { name: "insert_col_count_mismatch_213", sql: "CREATE TABLE icm (a INT, b INT); INSERT INTO icm VALUES (1, 2, 3);", ordered: true },
];

const LIVE_SWEEP_V0382_PROC_IDENTITY_TX_CASES: &[MegaCase] = &[
    MegaCase { name: "undeclared_var_set_137", sql: "SET @nope = 1;", ordered: true },
    MegaCase { name: "sp_executesql_cant_see_caller_var_137", sql: "DECLARE @x INT = 5; EXEC sp_executesql N'SELECT @x';", ordered: true },
    MegaCase { name: "declare_batch_scoped_in_if", sql: "IF 1 = 0 DECLARE @y INT = 10; SELECT @y;", ordered: true },
    MegaCase { name: "declare_in_if_inside_sp_executesql", sql: "EXEC sp_executesql N'IF 1 = 0 DECLARE @y INT = 10; SELECT @y;';", ordered: true },
    MegaCase { name: "declare_in_if_inside_proc", sql: "CREATE PROCEDURE dbo.HpDecl AS BEGIN IF 1 = 0 DECLARE @y INT = 10; SELECT @y; END;\nGO\nEXEC dbo.HpDecl;", ordered: true },
    MegaCase { name: "select_var_where_false_keeps", sql: "DECLARE @x INT = 1; SELECT @x = 2 WHERE 1 = 0; SELECT @x;", ordered: true },
    MegaCase {
        name: "scope_identity_vs_at_identity_trigger",
        sql: "CREATE TABLE si_p (id INT IDENTITY(1,1), v INT); CREATE TABLE si_c (id INT IDENTITY(100,1), v INT);\nGO\nCREATE TRIGGER tr_si ON si_p AFTER INSERT AS INSERT INTO si_c (v) VALUES (1);\nGO\nINSERT INTO si_p (v) VALUES (10); SELECT SCOPE_IDENTITY(), @@IDENTITY;",
        ordered: true,
    },
    MegaCase {
        name: "identity_insert_advances_seed",
        sql: "CREATE TABLE iia (id INT IDENTITY(1,1), v INT); SET IDENTITY_INSERT iia ON; INSERT INTO iia (id, v) VALUES (10, 1); SET IDENTITY_INSERT iia OFF; INSERT INTO iia (v) VALUES (2); SELECT id, v FROM iia ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "xact_state_on_trailing_rollback",
        sql: "SET XACT_ABORT ON; BEGIN TRY BEGIN TRAN; SELECT 1/0; END TRY BEGIN CATCH SELECT XACT_STATE(); IF @@TRANCOUNT > 0 ROLLBACK; END CATCH;",
        ordered: true,
    },
    MegaCase {
        name: "xact_state_off_trailing_rollback",
        sql: "SET XACT_ABORT OFF; BEGIN TRY BEGIN TRAN; SELECT 1/0; END TRY BEGIN CATCH SELECT XACT_STATE(); IF @@TRANCOUNT > 0 ROLLBACK; END CATCH;",
        ordered: true,
    },
    MegaCase {
        name: "uncommittable_tx_batch_end_3998",
        sql: "SET XACT_ABORT ON; BEGIN TRY BEGIN TRAN; SELECT 1/0; END TRY BEGIN CATCH SELECT XACT_STATE(); END CATCH;",
        ordered: true,
    },
    MegaCase {
        name: "msg137_xact_abort_off_keeps_tx_committable",
        sql: "SET XACT_ABORT OFF; BEGIN TRAN; EXEC('SELECT @nope'); DECLARE @xs INT = XACT_STATE(); ROLLBACK; SELECT @xs;",
        ordered: true,
    },
];

const LIVE_SWEEP_V0382_DDL_JSON_HASH_CASES: &[MegaCase] = &[
    MegaCase {
        name: "alter_add_default_nullability_rules",
        sql: "CREATE TABLE ad1 (id INT); INSERT INTO ad1 VALUES (1), (2); ALTER TABLE ad1 ADD c_nn_def INT NOT NULL DEFAULT 7; ALTER TABLE ad1 ADD c_n_def INT NULL DEFAULT 9; ALTER TABLE ad1 ADD c_n_nodef INT NULL; SELECT id, c_nn_def, c_n_def, c_n_nodef FROM ad1 ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "alter_add_default_expr_and_with_values",
        sql: "CREATE TABLE ad2 (id INT); INSERT INTO ad2 VALUES (1), (2); ALTER TABLE ad2 ADD c_expr INT NOT NULL DEFAULT (2 + 3); ALTER TABLE ad2 ADD c_wv INT NULL DEFAULT 42 WITH VALUES; SELECT id, c_expr, c_wv FROM ad2 ORDER BY id;",
        ordered: true,
    },
    MegaCase {
        name: "alter_add_volatile_newid_distinct",
        sql: "CREATE TABLE ad3 (id INT); INSERT INTO ad3 VALUES (1), (2), (3); ALTER TABLE ad3 ADD g UNIQUEIDENTIFIER NOT NULL DEFAULT NEWID(); SELECT COUNT(DISTINCT g) FROM ad3;",
        ordered: true,
    },
    MegaCase { name: "alter_col_not_null_with_null_515", sql: "CREATE TABLE acn (id INT NULL); INSERT INTO acn VALUES (NULL); ALTER TABLE acn ALTER COLUMN id INT NOT NULL;", ordered: true },
    MegaCase { name: "drop_col_with_default_5074", sql: "CREATE TABLE dcd (id INT, c INT DEFAULT 1); ALTER TABLE dcd DROP COLUMN c;", ordered: true },
    MegaCase {
        name: "drop_default_via_sys_constraints_then_drop_col",
        sql: "CREATE TABLE dcd2 (id INT); ALTER TABLE dcd2 ADD tier VARCHAR(32) NOT NULL DEFAULT 'free'; DECLARE @df SYSNAME; SELECT @df = dc.name FROM sys.default_constraints dc JOIN sys.columns c ON dc.parent_object_id = c.object_id AND dc.parent_column_id = c.column_id WHERE dc.parent_object_id = OBJECT_ID('dbo.dcd2') AND c.name = 'tier'; IF @df IS NOT NULL BEGIN DECLARE @drop_sql NVARCHAR(MAX) = N'ALTER TABLE dbo.dcd2 DROP CONSTRAINT ' + QUOTENAME(@df); EXEC sp_executesql @drop_sql; END; ALTER TABLE dcd2 DROP COLUMN tier; SELECT 1;",
        ordered: true,
    },
    MegaCase { name: "drop_col_with_check_5074", sql: "CREATE TABLE dcc (id INT, c INT CHECK (c > 0)); ALTER TABLE dcc DROP COLUMN c;", ordered: true },
    MegaCase { name: "drop_col_with_unique_5074", sql: "CREATE TABLE dcu (id INT, c INT UNIQUE); ALTER TABLE dcu DROP COLUMN c;", ordered: true },
    MegaCase { name: "drop_col_with_index_5074", sql: "CREATE TABLE dci (id INT, c INT); CREATE INDEX ix_dci_c ON dci(c); ALTER TABLE dci DROP COLUMN c;", ordered: true },
    MegaCase { name: "drop_col_with_fk_5074", sql: "CREATE TABLE dcp (id INT PRIMARY KEY); CREATE TABLE dcf (id INT, pid INT REFERENCES dcp(id)); ALTER TABLE dcf DROP COLUMN pid;", ordered: true },
    MegaCase { name: "json_modify_strict_missing_13608", sql: "SELECT JSON_MODIFY(N'{\"a\":1}', 'strict $.nope', 2);", ordered: true },
    MegaCase { name: "json_modify_strict_null_missing_13608", sql: "SELECT JSON_MODIFY(N'{\"a\":1}', 'strict $.nope', NULL);", ordered: true },
    MegaCase { name: "json_value_invalid_path_13607", sql: "SELECT JSON_VALUE(N'{\"a\":1}', 'badpath');", ordered: true },
    MegaCase { name: "json_value_trailing_dot_13607", sql: "SELECT JSON_VALUE(N'{\"a\":1}', '$.');", ordered: true },
    MegaCase { name: "json_value_double_dot_13607", sql: "SELECT JSON_VALUE(N'{\"a\":1}', '$.a..b');", ordered: true },
    MegaCase { name: "json_value_bad_array_index_13607", sql: "SELECT JSON_VALUE(N'[1,2]', '$[abc]');", ordered: true },
    MegaCase { name: "json_query_invalid_path_13607", sql: "SELECT JSON_QUERY(N'{\"a\":{\"b\":1}}', 'badpath');", ordered: true },
    MegaCase { name: "json_modify_invalid_path_13607", sql: "SELECT JSON_MODIFY(N'{\"a\":1}', 'badpath', 2);", ordered: true },
    MegaCase { name: "hashbytes_null_lit_arg2_8116", sql: "SELECT HASHBYTES('SHA2_256', NULL);", ordered: true },
    MegaCase { name: "hashbytes_null_lit_arg1_8116", sql: "SELECT HASHBYTES(NULL, 'abc');", ordered: true },
    MegaCase { name: "hashbytes_typed_null_returns_null", sql: "SELECT HASHBYTES('SHA2_256', CAST(NULL AS VARCHAR(10)));", ordered: true },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_scalar_coercion_v0382_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "SCALAR COERCION V0.3.82 MATRIX",
        LIVE_SWEEP_V0382_SCALAR_COERCION_CASES,
        "tsql_lite_sc_v0382",
    ));
}

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_clause_arity_v0382_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "CLAUSE ARITY V0.3.82 MATRIX",
        LIVE_SWEEP_V0382_CLAUSE_ARITY_CASES,
        "tsql_lite_ca_v0382",
    ));
}

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_proc_identity_tx_v0382_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "PROC/IDENTITY/TX V0.3.82 MATRIX",
        LIVE_SWEEP_V0382_PROC_IDENTITY_TX_CASES,
        "tsql_lite_pit_v0382",
    ));
}

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_ddl_json_hash_v0382_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "DDL/JSON/HASH V0.3.82 MATRIX",
        LIVE_SWEEP_V0382_DDL_JSON_HASH_CASES,
        "tsql_lite_djh_v0382",
    ));
}

const LIVE_SWEEP_V0386_PARITY_CASES: &[MegaCase] = &[
    MegaCase { name: "json_value_strict_object_13623", sql: "SELECT JSON_VALUE(N'{\"a\":{\"b\":1}}', 'strict $.a');", ordered: true },
    MegaCase { name: "json_value_strict_array_13623", sql: "SELECT JSON_VALUE(N'{\"a\":[1,2]}', 'strict $.a');", ordered: true },
    MegaCase { name: "json_modify_bad_json_and_bad_path_13607", sql: "SELECT JSON_MODIFY(N'not json', 'badpath', 'x');", ordered: true },
    MegaCase { name: "json_value_bad_json_and_bad_path_13607", sql: "SELECT JSON_VALUE(N'not json', 'badpath');", ordered: true },
    MegaCase { name: "json_query_bad_json_and_bad_path_13607", sql: "SELECT JSON_QUERY(N'not json', 'badpath');", ordered: true },
    MegaCase { name: "json_modify_append_strict_root_obj_13621", sql: "SELECT JSON_MODIFY(N'{\"a\":1}', 'append strict $', 2);", ordered: true },
    MegaCase { name: "json_modify_append_strict_prop_scalar_13621", sql: "SELECT JSON_MODIFY(N'{\"a\":1}', 'append strict $.a', 2);", ordered: true },
    MegaCase { name: "json_modify_append_strict_missing_prop_13608", sql: "SELECT JSON_MODIFY(N'{\"a\":1}', 'append strict $.b', 2);", ordered: true },
    MegaCase { name: "json_modify_append_strict_oob_idx_13608", sql: "SELECT JSON_MODIFY(N'{\"a\":[1]}', 'append strict $.a[5]', 2);", ordered: true },
    MegaCase { name: "json_modify_append_lax_missing_creates_array", sql: "SELECT JSON_MODIFY(N'{\"a\":1}', 'append $.b', 2);", ordered: true },
    MegaCase { name: "json_modify_append_lax_missing_in_obj_creates_array", sql: "SELECT JSON_MODIFY(N'{\"a\":{}}', 'append $.a.b', 2);", ordered: true },
    MegaCase { name: "json_modify_append_lax_missing_nested_noop", sql: "SELECT JSON_MODIFY(N'{\"a\":1}', 'append $.b.c', 2);", ordered: true },
    MegaCase { name: "json_modify_append_lax_missing_null_creates_array", sql: "SELECT JSON_MODIFY(N'{\"a\":1}', 'append $.b', NULL);", ordered: true },
    MegaCase { name: "isnumeric_control_whitespace_and_currency", sql: "SELECT ISNUMERIC(CHAR(9)), ISNUMERIC(CHAR(10)), ISNUMERIC(CHAR(11)), ISNUMERIC(CHAR(12)), ISNUMERIC(CHAR(13)), ISNUMERIC(CHAR(13)+CHAR(10)), ISNUMERIC(' '), ISNUMERIC(''), ISNUMERIC(CHAR(9)+' '), ISNUMERIC(','), ISNUMERIC(N'\\'), ISNUMERIC(N'¢'), ISNUMERIC(N'¤'), ISNUMERIC(N'€'), ISNUMERIC(N'£'), ISNUMERIC(N'¥'), ISNUMERIC(N'₹'), ISNUMERIC(N'₩'), ISNUMERIC(N'€10'), ISNUMERIC(N'¢10'), ISNUMERIC(N'₹10');", ordered: true },
    MegaCase { name: "isnumeric_lexer_edge_cases", sql: "SELECT ISNUMERIC('inf'), ISNUMERIC('-inf'), ISNUMERIC('NaN'), ISNUMERIC('infinity'), ISNUMERIC('1,,,,2'), ISNUMERIC(',,,,'), ISNUMERIC(CHAR(9)+', '+CHAR(10)), ISNUMERIC('1e+2'), ISNUMERIC('1d+2'), ISNUMERIC('1e2.5'), ISNUMERIC('1e308'), ISNUMERIC('1e309'), ISNUMERIC('1d308'), ISNUMERIC('1d309'), ISNUMERIC('-1e308'), ISNUMERIC('..'), ISNUMERIC('-.'), ISNUMERIC('$.'), ISNUMERIC('1.,2'), ISNUMERIC(',.'), ISNUMERIC('$$10'), ISNUMERIC('+$10'), ISNUMERIC('$-10'), ISNUMERIC('-$10'), ISNUMERIC('-$+10'), ISNUMERIC('- $ 10'), ISNUMERIC('+ -10'), ISNUMERIC('0x10'), ISNUMERIC('10-'), ISNUMERIC('(10)'), ISNUMERIC('1 2');", ordered: true },
    MegaCase { name: "cast_float_extreme_to_short_varchar_232", sql: "SELECT CAST(CAST(1e20 AS FLOAT) AS VARCHAR(4));", ordered: true },
    MegaCase { name: "cast_float_tiny_to_short_varchar_232", sql: "SELECT CAST(CAST(1e-20 AS FLOAT) AS VARCHAR(4));", ordered: true },
    MegaCase { name: "cast_float_to_short_varchar_232", sql: "SELECT CAST(CAST(123.45 AS FLOAT) AS VARCHAR(4));", ordered: true },
    MegaCase { name: "cast_float_to_short_char_232", sql: "SELECT CAST(CAST(123.45 AS FLOAT) AS CHAR(4));", ordered: true },
    MegaCase { name: "cast_float_to_short_nvarchar_8115", sql: "SELECT CAST(CAST(123.45 AS FLOAT) AS NVARCHAR(4));", ordered: true },
    MegaCase { name: "cast_money_to_short_varchar_234", sql: "SELECT CAST(CAST(123.45 AS MONEY) AS VARCHAR(4));", ordered: true },
    MegaCase { name: "cast_money_to_short_nvarchar_234", sql: "SELECT CAST(CAST(123.45 AS MONEY) AS NVARCHAR(4));", ordered: true },
    MegaCase { name: "cast_smallmoney_to_short_varchar_292", sql: "SELECT CAST(CAST(123.45 AS SMALLMONEY) AS VARCHAR(4));", ordered: true },
    MegaCase { name: "cast_smallmoney_to_short_nvarchar_292", sql: "SELECT CAST(CAST(123.45 AS SMALLMONEY) AS NVARCHAR(4));", ordered: true },
    MegaCase { name: "xact_abort_off_div0_8134_keeps_committable", sql: "SET XACT_ABORT OFF; BEGIN TRAN; SELECT 1/0; DECLARE @xs INT = XACT_STATE(); ROLLBACK; SELECT @xs;", ordered: true },
    MegaCase { name: "xact_abort_off_8115_keeps_committable", sql: "SET XACT_ABORT OFF; BEGIN TRAN; SELECT CAST(999999999999 AS INT); DECLARE @xs INT = XACT_STATE(); ROLLBACK; SELECT @xs;", ordered: true },
    MegaCase { name: "xact_abort_off_220_keeps_committable", sql: "SET XACT_ABORT OFF; BEGIN TRAN; SELECT CAST(300 AS TINYINT); DECLARE @xs INT = XACT_STATE(); ROLLBACK; SELECT @xs;", ordered: true },
    MegaCase { name: "xact_abort_off_232_keeps_committable", sql: "SET XACT_ABORT OFF; BEGIN TRAN; SELECT CAST(CAST(123.45 AS FLOAT) AS VARCHAR(4)); DECLARE @xs INT = XACT_STATE(); ROLLBACK; SELECT @xs;", ordered: true },
];

#[test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
fn adversarial_sql2019_parity_v0386_differential() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_mega_matrix(
        "SQL2019 PARITY V0.3.86 MATRIX",
        LIVE_SWEEP_V0386_PARITY_CASES,
        "tsql_lite_p_v0386",
    ));
}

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
                // Set-op chain with NULLs, duplicates, and mixed numeric/string columns
                let op1 = rng.pick(&set_ops);
                let op2 = rng.pick(&set_ops);
                let sql = format!(
                    "SELECT q.k, q.v FROM (
                         SELECT dept_id AS k, grade AS v FROM dbo.r_emp
                         {op1}
                         SELECT id AS k, 2 AS v FROM dbo.r_dept
                         {op2}
                         SELECT dept_id AS k, 3 AS v FROM dbo.r_proj
                     ) q
                     ORDER BY COALESCE(q.k, -99), COALESCE(q.v, -99);"
                );
                ("SET_OP_CHAIN".to_string(), sql, true)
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
            (Ok(mut s), Ok(mut t)) => {
                if !c.ordered {
                    s.sort_by_key(|r| format!("{r:?}"));
                    t.sort_by_key(|r| format!("{r:?}"));
                }
                if s == t {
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
    let ss_id_a = run_sqlserver_batch_detailed(&mut sa, "SELECT CAST(SCOPE_IDENTITY() AS INT);").await;
    let tl_id_a = exec_tl(sid_a, "SELECT CAST(SCOPE_IDENTITY() AS INT);");
    check("scope_identity_isolated_session_a", ss_id_a, tl_id_a);
    let ss_id_b = run_sqlserver_batch_detailed(&mut sb, "SELECT CAST(SCOPE_IDENTITY() AS INT);").await;
    let tl_id_b = exec_tl(sid_b, "SELECT CAST(SCOPE_IDENTITY() AS INT);");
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

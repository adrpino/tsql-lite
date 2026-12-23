//! Regression and live SQL Server 2019 differential tests for `BTreeIndex`
//! and `PersistentDatabase` (`RedbStorage`) indexed seeks, ranges, collation,
//! trailing spaces, numeric ordering, composite bounds, and unique constraints.

#[allow(dead_code)]
#[path = "sqlserver_diff/harness.rs"]
mod harness;

use harness::{
    connect_sqlserver, run_sqlserver_batch_detailed, BatchError, DiffValue, LiveSqlServerConfig,
};
use tsql_lite_core::storage::btree_index::IndexKey;
use tsql_lite_core::storage::BTreeIndex;
use tsql_lite_core::types::Value;
use tsql_lite_core::PersistentDatabase;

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
    // VARCHAR equality (case-insensitive & trailing spaces)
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
    // NVARCHAR equality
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
    // FLOAT ordering (negative < 0 < positive)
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
    // DECIMAL ordering across scales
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
    // INT boundary + NULL exclusion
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
    // MONEY
    IndexDiffCase {
        label: "money_eq_and_lte",
        sql: "SELECT id FROM dbo.bt_mny WHERE amt <= 2.50 ORDER BY id;",
        ordered: true,
        expect_err: false,
    },
    // UNIQUE constraint enforcement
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
    // 1. Direct BTreeIndex seek_range (inclusive upper bound, lo == hi, composite keys, float, decimal)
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

    // Composite index upper bound must include ALL entries whose leading column equals `hi`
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

    // Float negative / -0.0 / +0.0 / positive ordering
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

    // Decimal cross-scale ordering and uniqueness
    let mut dec = BTreeIndex::new(vec![0], true, false);
    dec.insert_key(0, IndexKey::new(vec![Value::Decimal(250, 2)]))
        .unwrap(); // 2.50
    dec.insert_key(1, IndexKey::new(vec![Value::Decimal(105, 1)]))
        .unwrap(); // 10.5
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

    // 2. End-to-end PersistentDatabase (RedbStorage)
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

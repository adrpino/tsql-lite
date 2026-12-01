#[path = "sqlserver_diff/harness.rs"]
#[allow(dead_code)]
mod harness;

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};

use harness::{
    connect_sqlserver, detect_sqlserver_major_version, rows_match, run_sqlserver_batch_detailed,
    run_tsql_lite_batch_detailed, DiffValue, LiveSqlServerConfig,
};
use tsql_lite_core::Engine;

struct SourceSpecimen {
    family: &'static str,
    label: &'static str,
    expr: &'static str,
}

const CAST_SOURCES: &[SourceSpecimen] = &[
    // BIT
    SourceSpecimen {
        family: "BIT",
        label: "bit_0",
        expr: "CAST(0 AS BIT)",
    },
    SourceSpecimen {
        family: "BIT",
        label: "bit_1",
        expr: "CAST(1 AS BIT)",
    },
    // TINYINT
    SourceSpecimen {
        family: "TINYINT",
        label: "tinyint_0",
        expr: "CAST(0 AS TINYINT)",
    },
    SourceSpecimen {
        family: "TINYINT",
        label: "tinyint_255",
        expr: "CAST(255 AS TINYINT)",
    },
    // SMALLINT
    SourceSpecimen {
        family: "SMALLINT",
        label: "smallint_neg1",
        expr: "CAST(-1 AS SMALLINT)",
    },
    SourceSpecimen {
        family: "SMALLINT",
        label: "smallint_255",
        expr: "CAST(255 AS SMALLINT)",
    },
    SourceSpecimen {
        family: "SMALLINT",
        label: "smallint_max",
        expr: "CAST(32767 AS SMALLINT)",
    },
    // INT
    SourceSpecimen {
        family: "INT",
        label: "int_0",
        expr: "CAST(0 AS INT)",
    },
    SourceSpecimen {
        family: "INT",
        label: "int_1",
        expr: "CAST(1 AS INT)",
    },
    SourceSpecimen {
        family: "INT",
        label: "int_neg1",
        expr: "CAST(-1 AS INT)",
    },
    SourceSpecimen {
        family: "INT",
        label: "int_255",
        expr: "CAST(255 AS INT)",
    },
    SourceSpecimen {
        family: "INT",
        label: "int_01020304",
        expr: "CAST(16909060 AS INT)",
    },
    // BIGINT
    SourceSpecimen {
        family: "BIGINT",
        label: "bigint_0",
        expr: "CAST(0 AS BIGINT)",
    },
    SourceSpecimen {
        family: "BIGINT",
        label: "bigint_neg1",
        expr: "CAST(-1 AS BIGINT)",
    },
    SourceSpecimen {
        family: "BIGINT",
        label: "bigint_wide",
        expr: "CAST(72623859790382856 AS BIGINT)",
    },
    // DECIMAL
    SourceSpecimen {
        family: "DECIMAL",
        label: "dec_zero",
        expr: "CAST(0.00 AS DECIMAL(10,2))",
    },
    SourceSpecimen {
        family: "DECIMAL",
        label: "dec_pos",
        expr: "CAST(123.45 AS DECIMAL(10,2))",
    },
    SourceSpecimen {
        family: "DECIMAL",
        label: "dec_neg",
        expr: "CAST(-12.75 AS DECIMAL(10,2))",
    },
    // FLOAT
    SourceSpecimen {
        family: "FLOAT",
        label: "float_zero",
        expr: "CAST(0.0 AS FLOAT)",
    },
    SourceSpecimen {
        family: "FLOAT",
        label: "float_pos",
        expr: "CAST(12.5 AS FLOAT)",
    },
    SourceSpecimen {
        family: "FLOAT",
        label: "float_neg",
        expr: "CAST(-3.25 AS FLOAT)",
    },
    // MONEY / SMALLMONEY
    SourceSpecimen {
        family: "MONEY",
        label: "money_pos",
        expr: "CAST(12.3456 AS MONEY)",
    },
    SourceSpecimen {
        family: "MONEY",
        label: "money_neg",
        expr: "CAST(-1.5000 AS MONEY)",
    },
    SourceSpecimen {
        family: "SMALLMONEY",
        label: "smallmoney_pos",
        expr: "CAST(12.3456 AS SMALLMONEY)",
    },
    // VARCHAR / NVARCHAR / CHAR
    SourceSpecimen {
        family: "VARCHAR",
        label: "varchar_int",
        expr: "CAST('42' AS VARCHAR(30))",
    },
    SourceSpecimen {
        family: "VARCHAR",
        label: "varchar_neg",
        expr: "CAST('-7' AS VARCHAR(30))",
    },
    SourceSpecimen {
        family: "VARCHAR",
        label: "varchar_dec",
        expr: "CAST('12.345' AS VARCHAR(30))",
    },
    SourceSpecimen {
        family: "VARCHAR",
        label: "varchar_empty",
        expr: "CAST('' AS VARCHAR(30))",
    },
    SourceSpecimen {
        family: "VARCHAR",
        label: "varchar_spaces",
        expr: "CAST('  42  ' AS VARCHAR(30))",
    },
    SourceSpecimen {
        family: "VARCHAR",
        label: "varchar_date",
        expr: "CAST('2025-06-15' AS VARCHAR(30))",
    },
    SourceSpecimen {
        family: "VARCHAR",
        label: "varchar_dt",
        expr: "CAST('2025-06-15 14:30:45' AS VARCHAR(30))",
    },
    SourceSpecimen {
        family: "VARCHAR",
        label: "varchar_guid",
        expr: "CAST('12345678-1234-1234-1234-1234567890AB' AS VARCHAR(40))",
    },
    SourceSpecimen {
        family: "VARCHAR",
        label: "varchar_xml",
        expr: "CAST('<A id=\"1\"/>' AS VARCHAR(30))",
    },
    SourceSpecimen {
        family: "VARCHAR",
        label: "varchar_text",
        expr: "CAST('hello' AS VARCHAR(30))",
    },
    SourceSpecimen {
        family: "NVARCHAR",
        label: "nvarchar_text",
        expr: "CAST(N'hello' AS NVARCHAR(30))",
    },
    SourceSpecimen {
        family: "CHAR",
        label: "char_padded",
        expr: "CAST('hi' AS CHAR(6))",
    },
    // BINARY / VARBINARY
    SourceSpecimen {
        family: "BINARY",
        label: "binary_4",
        expr: "CAST(0x01020304 AS BINARY(4))",
    },
    SourceSpecimen {
        family: "VARBINARY",
        label: "varbinary_empty",
        expr: "CAST(0x AS VARBINARY(16))",
    },
    SourceSpecimen {
        family: "VARBINARY",
        label: "varbinary_ff",
        expr: "CAST(0xFF AS VARBINARY(16))",
    },
    SourceSpecimen {
        family: "VARBINARY",
        label: "varbinary_10",
        expr: "CAST(0x0102030405060708090A AS VARBINARY(16))",
    },
    SourceSpecimen {
        family: "VARBINARY",
        label: "varbinary_sha256",
        expr: "HASHBYTES('SHA2_256', 'hello')",
    },
    SourceSpecimen {
        family: "VARBINARY",
        label: "varbinary_ascii",
        expr: "CAST(0x68656C6C6F AS VARBINARY(16))",
    },
    // TEMPORAL
    SourceSpecimen {
        family: "DATE",
        label: "date_val",
        expr: "CAST('2025-06-15' AS DATE)",
    },
    SourceSpecimen {
        family: "TIME",
        label: "time_val",
        expr: "CAST('14:30:45.123' AS TIME(3))",
    },
    SourceSpecimen {
        family: "DATETIME",
        label: "datetime_val",
        expr: "CAST('2025-06-15 14:30:45' AS DATETIME)",
    },
    SourceSpecimen {
        family: "DATETIME2",
        label: "datetime2_val",
        expr: "CAST('2025-06-15 14:30:45.123' AS DATETIME2(3))",
    },
    SourceSpecimen {
        family: "SMALLDATETIME",
        label: "smalldatetime_val",
        expr: "CAST('2025-06-15 14:30:00' AS SMALLDATETIME)",
    },
    SourceSpecimen {
        family: "DATETIMEOFFSET",
        label: "dto_val",
        expr: "CAST('2025-06-15 14:30:45 +02:00' AS DATETIMEOFFSET(0))",
    },
    // UNIQUEIDENTIFIER / XML
    SourceSpecimen {
        family: "UNIQUEIDENTIFIER",
        label: "uuid_val",
        expr: "CAST('12345678-1234-1234-1234-1234567890AB' AS UNIQUEIDENTIFIER)",
    },
    SourceSpecimen {
        family: "XML",
        label: "xml_val",
        expr: "CAST('<Root a=\"1\"/>' AS XML)",
    },
];

const CAST_TARGETS: &[&str] = &[
    "BIT",
    "TINYINT",
    "SMALLINT",
    "INT",
    "BIGINT",
    "DECIMAL(18,2)",
    "FLOAT",
    "MONEY",
    "SMALLMONEY",
    "CHAR(8)",
    "VARCHAR(40)",
    "NCHAR(8)",
    "NVARCHAR(40)",
    "BINARY(4)",
    "BINARY(8)",
    "VARBINARY(16)",
    "DATE",
    "TIME(3)",
    "DATETIME",
    "DATETIME2(3)",
    "SMALLDATETIME",
    "DATETIMEOFFSET(0)",
    "UNIQUEIDENTIFIER",
    "XML",
];

struct ConvertStyleCase {
    category: &'static str,
    label: &'static str,
    sql: &'static str,
}

const CONVERT_STYLE_CASES: &[ConvertStyleCase] = &[
    // Date/time -> VARCHAR styles
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_0",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 0)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_1",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 1)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_2",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 2)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_3",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 3)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_4",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 4)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_5",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 5)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_8",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 8)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_10",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 10)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_11",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 11)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_12",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 12)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_20",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 20)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_21",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45.123' AS DATETIME2(3)), 21)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_23",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 23)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_101",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 101)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_102",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 102)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_103",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 103)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_104",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 104)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_105",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 105)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_106",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 106)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_107",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 107)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_108",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 108)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_110",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 110)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_111",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 111)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_112",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 112)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_120",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 120)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_121",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45.123' AS DATETIME2(3)), 121)",
    },
    ConvertStyleCase {
        category: "CONVERT_DT",
        label: "dt_style_126",
        sql: "SELECT CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 126)",
    },
    // Binary <-> hex string styles
    ConvertStyleCase {
        category: "CONVERT_BIN",
        label: "bin_to_varchar_style_0",
        sql: "SELECT CONVERT(VARCHAR(64), CAST(0x68656C6C6F AS VARBINARY(16)), 0)",
    },
    ConvertStyleCase {
        category: "CONVERT_BIN",
        label: "bin_to_varchar_style_1",
        sql: "SELECT CONVERT(VARCHAR(64), CAST(0x0102ABFF AS VARBINARY(16)), 1)",
    },
    ConvertStyleCase {
        category: "CONVERT_BIN",
        label: "bin_to_varchar_style_2",
        sql: "SELECT CONVERT(VARCHAR(64), CAST(0x0102ABFF AS VARBINARY(16)), 2)",
    },
    ConvertStyleCase {
        category: "CONVERT_BIN",
        label: "hex_to_varbinary_style_1",
        sql: "SELECT CONVERT(VARBINARY(16), '0x0102ABFF', 1)",
    },
    ConvertStyleCase {
        category: "CONVERT_BIN",
        label: "hex_to_varbinary_style_2",
        sql: "SELECT CONVERT(VARBINARY(16), '0102ABFF', 2)",
    },
    // Money -> VARCHAR styles
    ConvertStyleCase {
        category: "CONVERT_MONEY",
        label: "money_to_varchar_style_0",
        sql: "SELECT CONVERT(VARCHAR(30), CAST(1234567.89 AS MONEY), 0)",
    },
    ConvertStyleCase {
        category: "CONVERT_MONEY",
        label: "money_to_varchar_style_1",
        sql: "SELECT CONVERT(VARCHAR(30), CAST(1234567.89 AS MONEY), 1)",
    },
    ConvertStyleCase {
        category: "CONVERT_MONEY",
        label: "money_to_varchar_style_2",
        sql: "SELECT CONVERT(VARCHAR(30), CAST(1234567.89 AS MONEY), 2)",
    },
];

/// Fast offline smoke check: every cell in the SourceType x TargetType CAST/CONVERT matrix
/// parses and executes on `tsql-lite` without panicking.
#[test]
fn cast_convert_matrix_smoke_does_not_panic() {
    let engine = Engine::new();
    for src in CAST_SOURCES {
        for dst in CAST_TARGETS {
            let sql = format!("SELECT CAST({} AS {})", src.expr, dst);
            let _ = run_tsql_lite_batch_detailed(&engine, &sql);
        }
    }
    for case in CONVERT_STYLE_CASES {
        let _ = run_tsql_lite_batch_detailed(&engine, case.sql);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MismatchKind {
    Panic,
    ValueMismatch,
    SqlServerOkTsqlLiteErr,
    SqlServerErrTsqlLiteOk,
}

impl std::fmt::Display for MismatchKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MismatchKind::Panic => write!(f, "TSQLLITE_PANIC"),
            MismatchKind::ValueMismatch => write!(f, "VALUE_MISMATCH"),
            MismatchKind::SqlServerOkTsqlLiteErr => write!(f, "SS_OK_TSQLLITE_ERR"),
            MismatchKind::SqlServerErrTsqlLiteOk => write!(f, "SS_ERR_TSQLLITE_OK"),
        }
    }
}

fn run_tl_catching_panic(
    engine: &Engine,
    sql: &str,
) -> Result<Result<Vec<Vec<DiffValue>>, harness::BatchError>, String> {
    catch_unwind(AssertUnwindSafe(|| {
        run_tsql_lite_batch_detailed(engine, sql)
    }))
    .map_err(|p| {
        if let Some(s) = p.downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = p.downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic>".to_string()
        }
    })
}

fn fmt_cell(rows: &[Vec<DiffValue>]) -> String {
    match rows.first().and_then(|r| r.first()) {
        Some(v) => format!("{:?}", v),
        None => "<empty>".to_string(),
    }
}

/// Live differential oracle comparing the full SourceType x TargetType CAST matrix and CONVERT
/// style matrix against a real SQL Server instance.
///
/// Run with:
/// `SQLSERVER_PORT=1433 SQLSERVER_PASSWORD='...' cargo test -p tsql-lite-core --test cast_convert_differential_matrix cast_convert_matrix_against_live_sqlserver -- --ignored --nocapture`
#[tokio::test]
#[ignore = "requires live SQL Server (run with --ignored --nocapture)"]
async fn cast_convert_matrix_against_live_sqlserver() {
    let cfg = LiveSqlServerConfig::from_env();
    let mut client = connect_sqlserver(&cfg)
        .await
        .expect("failed to connect to live SQL Server oracle");
    let major = detect_sqlserver_major_version(&mut client)
        .await
        .expect("failed to query SQL Server ProductMajorVersion");
    let engine = Engine::new();

    println!(
        "\n=== SourceType x TargetType CAST/CONVERT Differential Matrix vs SQL Server (major={}) ===",
        major
    );

    let mut total = 0usize;
    let mut both_ok_match = 0usize;
    let mut both_err = 0usize;

    // Group mismatches by (kind, "SRC_FAMILY -> DST") for readable triage.
    let mut grouped: BTreeMap<(MismatchKind, String), Vec<String>> = BTreeMap::new();

    for src in CAST_SOURCES {
        for dst in CAST_TARGETS {
            total += 1;
            let sql = format!("SELECT CAST({} AS {})", src.expr, dst);
            let ss = run_sqlserver_batch_detailed(&mut client, &sql).await;
            let tl_res = run_tl_catching_panic(&engine, &sql);
            let pair_key = format!("{} -> {}", src.family, dst);

            let tl = match tl_res {
                Ok(inner) => inner,
                Err(panic_msg) => {
                    grouped
                        .entry((MismatchKind::Panic, pair_key))
                        .or_default()
                        .push(format!("{}: PANIC={}", src.label, panic_msg));
                    continue;
                }
            };

            match (ss, tl) {
                (Ok(ss_rows), Ok(tl_rows)) => {
                    if rows_match(&ss_rows, &tl_rows, true) {
                        both_ok_match += 1;
                    } else {
                        grouped
                            .entry((MismatchKind::ValueMismatch, pair_key))
                            .or_default()
                            .push(format!(
                                "{}: SQLServer={} | tsql-lite={}",
                                src.label,
                                fmt_cell(&ss_rows),
                                fmt_cell(&tl_rows)
                            ));
                    }
                }
                (Err(_), Err(_)) => {
                    both_err += 1;
                }
                (Ok(ss_rows), Err(tl_err)) => {
                    grouped
                        .entry((MismatchKind::SqlServerOkTsqlLiteErr, pair_key))
                        .or_default()
                        .push(format!(
                            "{}: SQLServer={} | tsql-lite ERR={}",
                            src.label,
                            fmt_cell(&ss_rows),
                            tl_err.message
                        ));
                }
                (Err(ss_err), Ok(tl_rows)) => {
                    grouped
                        .entry((MismatchKind::SqlServerErrTsqlLiteOk, pair_key))
                        .or_default()
                        .push(format!(
                            "{}: SQLServer ERR(code {:?}) | tsql-lite={}",
                            src.label,
                            ss_err.code,
                            fmt_cell(&tl_rows)
                        ));
                }
            }
        }
    }

    for case in CONVERT_STYLE_CASES {
        total += 1;
        let ss = run_sqlserver_batch_detailed(&mut client, case.sql).await;
        let tl_res = run_tl_catching_panic(&engine, case.sql);
        let pair_key = format!("{} ({})", case.category, case.label);

        let tl = match tl_res {
            Ok(inner) => inner,
            Err(panic_msg) => {
                grouped
                    .entry((MismatchKind::Panic, pair_key))
                    .or_default()
                    .push(format!("PANIC={}", panic_msg));
                continue;
            }
        };

        match (ss, tl) {
            (Ok(ss_rows), Ok(tl_rows)) => {
                if rows_match(&ss_rows, &tl_rows, true) {
                    both_ok_match += 1;
                } else {
                    grouped
                        .entry((MismatchKind::ValueMismatch, pair_key))
                        .or_default()
                        .push(format!(
                            "SQLServer={} | tsql-lite={}",
                            fmt_cell(&ss_rows),
                            fmt_cell(&tl_rows)
                        ));
                }
            }
            (Err(_), Err(_)) => {
                both_err += 1;
            }
            (Ok(ss_rows), Err(tl_err)) => {
                grouped
                    .entry((MismatchKind::SqlServerOkTsqlLiteErr, pair_key))
                    .or_default()
                    .push(format!(
                        "SQLServer={} | tsql-lite ERR={}",
                        fmt_cell(&ss_rows),
                        tl_err.message
                    ));
            }
            (Err(ss_err), Ok(tl_rows)) => {
                grouped
                    .entry((MismatchKind::SqlServerErrTsqlLiteOk, pair_key))
                    .or_default()
                    .push(format!(
                        "SQLServer ERR(code {:?}) | tsql-lite={}",
                        ss_err.code,
                        fmt_cell(&tl_rows)
                    ));
            }
        }
    }

    let mut count_panic = 0usize;
    let mut count_val = 0usize;
    let mut count_ss_ok = 0usize;
    let mut count_ss_err = 0usize;
    for ((kind, pair), samples) in &grouped {
        match kind {
            MismatchKind::Panic => count_panic += samples.len(),
            MismatchKind::ValueMismatch => count_val += samples.len(),
            MismatchKind::SqlServerOkTsqlLiteErr => count_ss_ok += samples.len(),
            MismatchKind::SqlServerErrTsqlLiteOk => count_ss_err += samples.len(),
        }
        println!("\n[{}] {} ({} cases):", kind, pair, samples.len());
        for s in samples {
            println!("    {}", s);
        }
    }

    let total_mismatches = count_panic + count_val + count_ss_ok + count_ss_err;
    println!(
        "\n=== MATRIX SUMMARY (total={}) ===\n  PASS (both OK & equal):   {}\n  PASS (both ERR):          {}\n  FAIL TSQLLITE_PANIC:      {}\n  FAIL VALUE_MISMATCH:      {}\n  FAIL SS_OK_TSQLLITE_ERR:  {}\n  FAIL SS_ERR_TSQLLITE_OK:  {}\n  TOTAL MISMATCHES:         {} ({:.1}% parity)",
        total,
        both_ok_match,
        both_err,
        count_panic,
        count_val,
        count_ss_ok,
        count_ss_err,
        total_mismatches,
        100.0 * (both_ok_match + both_err) as f64 / total as f64
    );

    assert_eq!(
        total_mismatches, 0,
        "CAST/CONVERT differential matrix found {} mismatches out of {} cells",
        total_mismatches, total
    );
}

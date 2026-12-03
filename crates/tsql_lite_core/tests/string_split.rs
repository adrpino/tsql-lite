use tsql_lite_core::{parse_batch, parse_sql, Engine};

fn query(engine: &mut Engine, sql: &str) -> tsql_lite_core::QueryResult {
    let stmt = parse_sql(sql).unwrap_or_else(|_| panic!("parse failed: {}", sql));
    engine
        .execute(stmt)
        .unwrap_or_else(|_| panic!("execute failed: {}", sql))
        .expect("expected result")
}

#[test]
fn test_string_split_no_match() {
    let mut e = Engine::new();

    let r = query(&mut e, "SELECT * FROM STRING_SPLIT('abc', ',')");
    assert_eq!(r.rows.len(), 1);
}

#[test]
fn test_string_split_comma_separator() {
    let mut e = Engine::new();

    let r = query(&mut e, "SELECT * FROM STRING_SPLIT('a,b,c', ',')");
    assert_eq!(r.rows.len(), 3);
    assert_eq!(
        r.rows[0][0],
        tsql_lite_core::types::Value::VarChar("a".into())
    );
    assert_eq!(
        r.rows[1][0],
        tsql_lite_core::types::Value::VarChar("b".into())
    );
    assert_eq!(
        r.rows[2][0],
        tsql_lite_core::types::Value::VarChar("c".into())
    );
}

#[test]
fn test_string_split_pipe_separator() {
    let mut e = Engine::new();

    let r = query(&mut e, "SELECT * FROM STRING_SPLIT('x|y|z', '|')");
    assert_eq!(r.rows.len(), 3);
}

#[test]
fn test_string_split_multi_char_separator() {
    let e = Engine::new();
    // SQL Server STRING_SPLIT enforces single-character nchar(1)/nvarchar(1) separator (Msg 214).
    for bad_sql in [
        "SELECT * FROM STRING_SPLIT('a::b::c', '::')",
        "SELECT * FROM STRING_SPLIT('a,b', '')",
    ] {
        let err = e
            .execute_batch(parse_batch(bad_sql).unwrap())
            .expect_err(&format!("expected Msg 214 for: {bad_sql}"));
        assert_eq!(
            err.number(),
            214,
            "expected Msg 214 for {bad_sql}, got {err}"
        );
    }
}

#[test]
fn test_string_split_with_alias() {
    let mut e = Engine::new();

    let r = query(&mut e, "SELECT s.value FROM STRING_SPLIT('a,b', ',') AS s");
    assert_eq!(r.rows.len(), 2);
}

#[test]
fn test_string_split_ordinal_disabled() {
    let mut e = Engine::new();

    let r = query(&mut e, "SELECT value FROM STRING_SPLIT('a,b,c', ',', 0)");
    assert_eq!(r.columns.len(), 1);
    assert_eq!(r.columns[0], "value");
    assert_eq!(r.rows.len(), 3);
}

#[test]
fn test_string_split_ordinal_enabled() {
    let mut e = Engine::new();

    let r = query(
        &mut e,
        "SELECT value, ordinal FROM STRING_SPLIT('a,b,c', ',', 1)",
    );
    assert_eq!(r.columns.len(), 2);
    assert_eq!(r.columns[0], "value");
    assert_eq!(r.columns[1], "ordinal");
    assert_eq!(r.rows.len(), 3);

    assert_eq!(
        r.rows[0][0],
        tsql_lite_core::types::Value::VarChar("a".into())
    );
    assert_eq!(r.rows[0][1], tsql_lite_core::types::Value::Int(1));

    assert_eq!(
        r.rows[1][0],
        tsql_lite_core::types::Value::VarChar("b".into())
    );
    assert_eq!(r.rows[1][1], tsql_lite_core::types::Value::Int(2));

    assert_eq!(
        r.rows[2][0],
        tsql_lite_core::types::Value::VarChar("c".into())
    );
    assert_eq!(r.rows[2][1], tsql_lite_core::types::Value::Int(3));
}

#[test]
fn test_string_split_ordinal_only() {
    let mut e = Engine::new();

    let r = query(&mut e, "SELECT ordinal FROM STRING_SPLIT('x|y', '|', 1)");
    assert_eq!(r.columns.len(), 1);
    assert_eq!(r.columns[0], "ordinal");
    assert_eq!(r.rows.len(), 2);
    assert_eq!(r.rows[0][0], tsql_lite_core::types::Value::Int(1));
    assert_eq!(r.rows[1][0], tsql_lite_core::types::Value::Int(2));
}

#[test]
fn test_string_split_null_and_empty_input_semantics() {
    let e = Engine::new();

    // 1. Direct NULL literal and typed CAST(NULL AS VARCHAR/NVARCHAR) return 0 rows
    for sql in [
        "SELECT [value] FROM STRING_SPLIT(NULL, ',')",
        "SELECT [value] FROM STRING_SPLIT(CAST(NULL AS VARCHAR(100)), ',')",
        "SELECT [value], [ordinal] FROM STRING_SPLIT(CAST(NULL AS NVARCHAR(MAX)), ',', 1)",
    ] {
        let stmts = parse_batch(sql).unwrap();
        let res = e.execute_batch(stmts).unwrap().unwrap();
        assert_eq!(res.rows.len(), 0, "expected 0 rows for: {sql}");
    }

    // 2. Nullable variable and stored procedure parameter return 0 rows
    let stmts = parse_batch(
        "DECLARE @Csv NVARCHAR(MAX) = NULL;
         SELECT COUNT(*) AS RowCnt FROM STRING_SPLIT(@Csv, ',');",
    )
    .unwrap();
    let res = e.execute_batch(stmts).unwrap().unwrap();
    assert_eq!(res.rows[0][0].to_integer_i64(), Some(0));

    e.execute_batch(
        parse_batch(
            "CREATE PROCEDURE dbo.usp_SplitTokens @Csv NVARCHAR(MAX) AS
             BEGIN
                 SET NOCOUNT ON;
                 SELECT [value] FROM STRING_SPLIT(@Csv, ',');
             END;",
        )
        .unwrap(),
    )
    .unwrap();
    let proc_res = e
        .execute_batch(parse_batch("EXEC dbo.usp_SplitTokens @Csv = NULL;").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(proc_res.rows.len(), 0);
    assert_eq!(proc_res.columns, vec!["value".to_string()]);

    // 3. Empty string returns 1 row containing ''
    let empty_res = e
        .execute_batch(parse_batch("SELECT [value] FROM STRING_SPLIT('', ',');").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(empty_res.rows.len(), 1);
    assert_eq!(
        empty_res.rows[0][0],
        tsql_lite_core::types::Value::VarChar(String::new())
    );

    // 4. NULL separator always raises error (Msg 214), even when first arg is NULL
    for bad_sql in [
        "SELECT [value] FROM STRING_SPLIT('a,b', NULL)",
        "SELECT [value] FROM STRING_SPLIT('a,b', CAST(NULL AS NVARCHAR(1)))",
        "SELECT [value] FROM STRING_SPLIT(NULL, NULL)",
    ] {
        let err = e
            .execute_batch(parse_batch(bad_sql).unwrap())
            .expect_err(&format!("expected Msg 214 error for: {bad_sql}"));
        assert_eq!(
            err.number(),
            214,
            "expected Msg 214 for {bad_sql}, got {err}"
        );
    }
}

#[test]
fn test_openjson_null_input_returns_zero_rows() {
    let e = Engine::new();

    let r1 = e
        .execute_batch(parse_batch("SELECT [key], [value], [type] FROM OPENJSON(NULL);").unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(r1.rows.len(), 0);
    assert_eq!(r1.columns.len(), 3);

    let r2 = e
        .execute_batch(
            parse_batch(
                "DECLARE @doc NVARCHAR(MAX) = NULL;
                 SELECT Id, Label FROM OPENJSON(@doc) WITH (Id INT '$.id', Label NVARCHAR(20) '$.label');",
            )
            .unwrap(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(r2.rows.len(), 0);
    assert_eq!(r2.columns, vec!["Id".to_string(), "Label".to_string()]);

    // SQL Server raises Msg 8116 when OPENJSON's 2nd argument (path) is NULL
    let err = e
        .execute_batch(
            parse_batch(
                "SELECT [key], [value], [type] FROM OPENJSON('{\"a\":1}', CAST(NULL AS NVARCHAR(10)));",
            )
            .unwrap(),
        )
        .expect_err("expected Msg 8116 error for NULL OPENJSON path");
    assert!(
        err.to_string()
            .contains("invalid for argument 2 of OPENJSON"),
        "unexpected error: {err}"
    );
}

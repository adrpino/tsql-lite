#[path = "sqlserver_diff/harness.rs"]
#[allow(dead_code)]
mod harness;

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};

use harness::{connect_sqlserver, LiveSqlServerConfig};
use tsql_lite_core::{parse_batch, Engine};

struct GrammarCase {
    category: &'static str,
    label: &'static str,
    sql: &'static str,
}

macro_rules! gcase {
    ($cat:expr, $label:expr, $sql:expr) => {
        GrammarCase {
            category: $cat,
            label: $label,
            sql: $sql,
        }
    };
}

/// Phase 1: Pure Grammar Matrix (SQL Server `SET PARSEONLY ON` vs `tsql_lite_core::parse_batch`).
const GRAMMAR_MATRIX: &[GrammarCase] = &[
    // =========================================================================
    // 1. RESERVED KEYWORDS IN REMAINING IDENTIFIER POSITIONS (negative)
    // =========================================================================
    gcase!("RESERVED_IDENT", "cte_name_rowcount", "WITH RowCount AS (SELECT 1 AS a) SELECT * FROM RowCount"),
    gcase!("RESERVED_IDENT", "cte_name_order", "WITH Order AS (SELECT 1 AS a) SELECT * FROM Order"),
    gcase!("RESERVED_IDENT", "cte_col_rowcount", "WITH c(RowCount) AS (SELECT 1) SELECT * FROM c"),
    gcase!("RESERVED_IDENT", "cte_col_key", "WITH c(Key) AS (SELECT 1) SELECT * FROM c"),
    gcase!("RESERVED_IDENT", "create_table_name_rowcount", "CREATE TABLE dbo.RowCount (Id INT)"),
    gcase!("RESERVED_IDENT", "create_table_name_order", "CREATE TABLE dbo.Order (Id INT)"),
    gcase!("RESERVED_IDENT", "create_view_name_rowcount", "CREATE VIEW dbo.RowCount AS SELECT 1 AS a"),
    gcase!("RESERVED_IDENT", "create_view_col_rowcount", "CREATE VIEW dbo.v_test (RowCount) AS SELECT 1"),
    gcase!("RESERVED_IDENT", "create_proc_name_rowcount", "CREATE PROCEDURE dbo.RowCount AS BEGIN SELECT 1; END"),
    gcase!("RESERVED_IDENT", "create_func_name_rowcount", "CREATE FUNCTION dbo.RowCount() RETURNS INT AS BEGIN RETURN 1; END"),
    gcase!("RESERVED_IDENT", "create_trigger_name_rowcount", "CREATE TRIGGER dbo.RowCount ON dbo.T AFTER INSERT AS BEGIN SELECT 1; END"),
    gcase!("RESERVED_IDENT", "create_index_name_rowcount", "CREATE INDEX RowCount ON dbo.T (Id)"),
    gcase!("RESERVED_IDENT", "create_index_col_rowcount", "CREATE INDEX IX_T ON dbo.T (RowCount)"),
    gcase!("RESERVED_IDENT", "create_schema_name_rowcount", "CREATE SCHEMA RowCount"),
    gcase!("RESERVED_IDENT", "create_type_name_rowcount", "CREATE TYPE dbo.RowCount AS TABLE (Id INT)"),
    gcase!("RESERVED_IDENT", "create_type_col_rowcount", "CREATE TYPE dbo.MyTvp AS TABLE (RowCount INT)"),
    gcase!("RESERVED_IDENT", "create_sequence_name_rowcount", "CREATE SEQUENCE dbo.RowCount AS INT"),
    gcase!("RESERVED_IDENT", "create_synonym_name_rowcount", "CREATE SYNONYM dbo.RowCount FOR dbo.T"),
    gcase!("RESERVED_IDENT", "constraint_name_rowcount", "CREATE TABLE #T (Id INT, CONSTRAINT RowCount PRIMARY KEY (Id))"),
    gcase!("RESERVED_IDENT", "pk_col_rowcount", "CREATE TABLE #T ([RowCount] INT, PRIMARY KEY (RowCount))"),
    gcase!("RESERVED_IDENT", "fk_col_rowcount", "CREATE TABLE #T ([RowCount] INT, FOREIGN KEY (RowCount) REFERENCES dbo.Other(Id))"),
    gcase!("RESERVED_IDENT", "fk_ref_col_rowcount", "CREATE TABLE #T (Id INT, FOREIGN KEY (Id) REFERENCES dbo.Other(RowCount))"),
    gcase!("RESERVED_IDENT", "alter_drop_col_rowcount", "ALTER TABLE #T DROP COLUMN RowCount"),
    gcase!("RESERVED_IDENT", "alter_alter_col_rowcount", "ALTER TABLE #T ALTER COLUMN RowCount INT"),
    gcase!("RESERVED_IDENT", "alter_add_constraint_rowcount", "ALTER TABLE #T ADD CONSTRAINT RowCount PRIMARY KEY (Id)"),
    gcase!("RESERVED_IDENT", "cursor_name_rowcount", "DECLARE RowCount CURSOR FOR SELECT 1"),
    gcase!("RESERVED_IDENT", "cursor_name_table", "DECLARE Table CURSOR FOR SELECT 1"),
    gcase!("RESERVED_IDENT", "goto_label_rowcount", "GOTO RowCount; RowCount: SELECT 1;"),
    gcase!("RESERVED_IDENT", "save_tran_rowcount", "SAVE TRANSACTION RowCount"),
    gcase!("RESERVED_IDENT", "openjson_with_col_rowcount", "SELECT * FROM OPENJSON('{}') WITH (RowCount INT)"),
    gcase!("RESERVED_IDENT", "derived_table_alias_rowcount", "SELECT * FROM (SELECT 1 AS a) RowCount"),
    gcase!("RESERVED_IDENT", "derived_table_col_alias_rowcount", "SELECT * FROM (SELECT 1) t(RowCount)"),
    gcase!("RESERVED_IDENT", "table_alias_join_rowcount", "SELECT 1 FROM dbo.T a INNER JOIN dbo.T RowCount ON a.Id = RowCount.Id"),
    gcase!("RESERVED_IDENT", "merge_target_alias_rowcount", "MERGE INTO dbo.T AS RowCount USING dbo.S AS s ON RowCount.Id = s.Id WHEN MATCHED THEN DELETE;"),
    gcase!("RESERVED_IDENT", "group_by_rowcount", "SELECT 1 FROM #T GROUP BY RowCount"),
    gcase!("RESERVED_IDENT", "order_by_rowcount", "SELECT 1 FROM #T ORDER BY RowCount"),
    gcase!("RESERVED_IDENT", "having_rowcount", "SELECT 1 FROM #T GROUP BY a HAVING RowCount > 1"),
    gcase!("RESERVED_IDENT", "where_rowcount", "SELECT 1 FROM #T WHERE RowCount = 1"),
    gcase!("RESERVED_IDENT", "select_col_readtext", "SELECT ReadText FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_holdlock", "SELECT Holdlock FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_lineno", "SELECT Lineno FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_file", "SELECT File FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_percent", "SELECT Percent FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_public", "SELECT Public FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_option", "SELECT Option FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_tablesample", "SELECT Tablesample FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_grant", "SELECT Grant FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_deny", "SELECT Deny FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_revoke", "SELECT Revoke FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_dbcc", "SELECT Dbcc FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_waitfor", "SELECT Waitfor FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_writetext", "SELECT Writetext FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_tsequal", "SELECT Tsequal FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_freetext", "SELECT Freetext FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_contains", "SELECT Contains FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_compute", "SELECT Compute FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_browse", "SELECT Browse FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_dump", "SELECT Dump FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_load", "SELECT Load FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_print", "SELECT Print FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_raiserror", "SELECT Raiserror FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_shutdown", "SELECT Shutdown FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_kill", "SELECT Kill FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_plan", "SELECT Plan FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_rule", "SELECT Rule FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_statistics", "SELECT Statistics FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_textsize", "SELECT Textsize FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_truncate", "SELECT Truncate FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_use", "SELECT Use FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_varying", "SELECT Varying FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_errlvl", "SELECT Errlvl FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_exit", "SELECT Exit FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_fillfactor", "SELECT Fillfactor FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_nocheck", "SELECT Nocheck FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_nonclustered", "SELECT Nonclustered FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_clustered", "SELECT Clustered FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_replication", "SELECT Replication FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_restore", "SELECT Restore FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_restrict", "SELECT Restrict FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_revert", "SELECT Revert FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_securityaudit", "SELECT Securityaudit FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_semantickeyphrasetable", "SELECT Semantickeyphrasetable FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_setuser", "SELECT Setuser FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_tran", "SELECT Tran FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_transaction", "SELECT Transaction FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_trigger", "SELECT Trigger FROM #T"),
    gcase!("RESERVED_IDENT", "select_col_tsequal_alias", "SELECT 1 AS RowCount"),
    gcase!("RESERVED_IDENT", "select_alias_without_as_rowcount", "SELECT 1 RowCount"),

    // =========================================================================
    // 2. BRACKETED & CONTEXTUAL CONTROLS (positive - must BOTH_OK)
    // =========================================================================
    gcase!("CONTROL_OK", "cte_name_bracketed", "WITH [RowCount] AS (SELECT 1 AS a) SELECT * FROM [RowCount]"),
    gcase!("CONTROL_OK", "cte_col_bracketed", "WITH c([RowCount]) AS (SELECT 1) SELECT [RowCount] FROM c"),
    gcase!("CONTROL_OK", "table_name_bracketed", "CREATE TABLE dbo.[RowCount] ([RowCount] INT)"),
    gcase!("CONTROL_OK", "view_name_bracketed", "CREATE VIEW dbo.[RowCount] ([RowCount]) AS SELECT 1"),
    gcase!("CONTROL_OK", "proc_name_bracketed", "CREATE PROCEDURE dbo.[RowCount] AS BEGIN SELECT 1; END"),
    gcase!("CONTROL_OK", "constraint_bracketed", "CREATE TABLE #T ([RowCount] INT, CONSTRAINT [RowCount] PRIMARY KEY ([RowCount]))"),
    gcase!("CONTROL_OK", "openjson_with_bracketed", "SELECT * FROM OPENJSON('{}') WITH ([RowCount] INT)"),
    gcase!("CONTROL_OK", "contextual_type_col", "CREATE TABLE #T (Type INT, Value INT, Date INT, Time INT, Status INT, Source INT, Target INT, Output INT, Offset INT, Row INT, Rows INT, First INT, Next INT, Last INT, Prior INT, Data INT, Level INT, Name INT, Result INT, Count INT, Sum INT, Min INT, Max INT, Avg INT)"),
    gcase!("CONTROL_OK", "contextual_cte_name", "WITH Source AS (SELECT 1 AS Value) SELECT Value FROM Source"),
    gcase!("CONTROL_OK", "create_table_trailing_comma", "CREATE TABLE #T (Id INT,)"),
    gcase!("CONTROL_OK", "bare_niladic_current_user", "SELECT CURRENT_USER, SESSION_USER, SYSTEM_USER, USER, CURRENT_TIMESTAMP"),
    gcase!("CONTROL_OK", "qualified_identitycol_rowguidcol", "SELECT t.IDENTITYCOL, t.ROWGUIDCOL FROM dbo.T t"),
    gcase!("CONTROL_OK", "builtin_left_right_replace", "SELECT LEFT('abc', 1), RIGHT('abc', 1), REPLACE('abc', 'a', 'b'), COALESCE(NULL, 1), NULLIF(1, 2)"),

    // =========================================================================
    // 3. STRUCTURAL SYNTAX TRAPS (negative)
    // =========================================================================
    gcase!("SYNTAX_TRAP", "select_trailing_comma", "SELECT 1, 2,"),
    gcase!("SYNTAX_TRAP", "select_double_comma", "SELECT 1,, 2"),
    gcase!("SYNTAX_TRAP", "select_leading_comma", "SELECT , 1"),
    gcase!("SYNTAX_TRAP", "select_empty_list_from", "SELECT FROM dbo.T"),
    gcase!("SYNTAX_TRAP", "select_top_twice", "SELECT TOP 1 TOP 2 1"),
    gcase!("SYNTAX_TRAP", "select_top_and_offset", "SELECT TOP 1 a FROM dbo.T ORDER BY a OFFSET 0 ROWS FETCH NEXT 1 ROWS ONLY"),
    gcase!("SYNTAX_TRAP", "select_where_after_order_by", "SELECT a FROM dbo.T ORDER BY a WHERE a = 1"),
    gcase!("SYNTAX_TRAP", "select_having_before_where", "SELECT a FROM dbo.T HAVING COUNT(*) > 1 WHERE a = 1"),
    gcase!("SYNTAX_TRAP", "select_order_by_asc_desc", "SELECT a FROM dbo.T ORDER BY a ASC DESC"),
    gcase!("SYNTAX_TRAP", "select_dangling_plus", "SELECT 1 +"),
    gcase!("SYNTAX_TRAP", "select_double_equals", "SELECT 1 FROM dbo.T WHERE a = = 1"),
    gcase!("SYNTAX_TRAP", "select_tuple_in_select", "SELECT (1, 2)"),
    gcase!("SYNTAX_TRAP", "select_cast_missing_type", "SELECT CAST(1 AS)"),
    gcase!("SYNTAX_TRAP", "select_case_missing_then", "SELECT CASE WHEN 1 = 1 END"),
    gcase!("SYNTAX_TRAP", "select_case_missing_end", "SELECT CASE WHEN 1 = 1 THEN 1"),
    gcase!("SYNTAX_TRAP", "select_unclosed_paren", "SELECT (1 + 2"),
    gcase!("SYNTAX_TRAP", "select_extra_close_paren", "SELECT 1 + 2)"),
    gcase!("SYNTAX_TRAP", "select_empty_in_list", "SELECT 1 WHERE 1 IN ()"),
    gcase!("SYNTAX_TRAP", "update_missing_set", "UPDATE dbo.T WHERE Id = 1"),
    gcase!("SYNTAX_TRAP", "insert_missing_source", "INSERT INTO dbo.T (Id)"),
    gcase!("SYNTAX_TRAP", "insert_empty_values", "INSERT INTO dbo.T (Id) VALUES ()"),
    gcase!("SYNTAX_TRAP", "begin_missing_end", "BEGIN SELECT 1;"),
    gcase!("SYNTAX_TRAP", "try_missing_catch", "BEGIN TRY SELECT 1; END TRY"),
    gcase!("SYNTAX_TRAP", "catch_without_try", "BEGIN CATCH SELECT 1; END CATCH"),
    gcase!("SYNTAX_TRAP", "if_without_stmt", "IF 1 = 1"),
    gcase!("SYNTAX_TRAP", "else_without_if", "ELSE SELECT 1"),
    gcase!("SYNTAX_TRAP", "unterminated_string", "SELECT 'abc"),
    gcase!("SYNTAX_TRAP", "unterminated_bracket", "SELECT [abc FROM dbo.T"),
    gcase!("SYNTAX_TRAP", "unterminated_block_comment", "SELECT /* abc 1"),
    gcase!("SYNTAX_TRAP", "numeric_ident_start", "CREATE TABLE #T (1col INT)"),
    gcase!("SYNTAX_TRAP", "create_table_empty_cols", "CREATE TABLE #T ()"),
    gcase!("SYNTAX_TRAP", "create_table_double_comma", "CREATE TABLE #T (a INT,, b INT)"),
    gcase!("SYNTAX_TRAP", "create_table_missing_type", "CREATE TABLE #T (a)"),
    gcase!("SYNTAX_TRAP", "create_table_null_and_not_null", "CREATE TABLE #T (a INT NULL NOT NULL)"),
    gcase!("SYNTAX_TRAP", "create_table_double_pk_inline", "CREATE TABLE #T (a INT PRIMARY KEY PRIMARY KEY)"),
    gcase!("SYNTAX_TRAP", "offset_without_order_by", "SELECT a FROM dbo.T OFFSET 0 ROWS FETCH NEXT 5 ROWS ONLY"),
    gcase!("SYNTAX_TRAP", "fetch_without_offset", "SELECT a FROM dbo.T ORDER BY a FETCH NEXT 5 ROWS ONLY"),
    gcase!("SYNTAX_TRAP", "distinct_after_top", "SELECT TOP 5 DISTINCT a FROM dbo.T"),
    gcase!("SYNTAX_TRAP", "delete_with_star", "DELETE * FROM dbo.T"),
    gcase!("SYNTAX_TRAP", "merge_without_semicolon", "MERGE INTO dbo.T USING dbo.S ON dbo.T.Id = dbo.S.Id WHEN MATCHED THEN DELETE SELECT 1"),
    gcase!("SYNTAX_TRAP", "declare_missing_at", "DECLARE x INT"),
    gcase!("SYNTAX_TRAP", "set_missing_at", "SET x = 1"),
    gcase!("SYNTAX_TRAP", "with_cte_missing_query", "WITH c AS (SELECT 1 AS a)"),
    gcase!("SYNTAX_TRAP", "union_missing_rhs", "SELECT 1 UNION ALL"),
    gcase!("SYNTAX_TRAP", "order_by_in_cte_no_top", "WITH c AS (SELECT a FROM dbo.T ORDER BY a) SELECT * FROM c"),
    gcase!("SYNTAX_TRAP", "order_by_in_subquery_no_top", "SELECT * FROM (SELECT a FROM dbo.T ORDER BY a) s"),
];

struct CompileCase {
    category: &'static str,
    label: &'static str,
    setup: &'static str,
    sql: &'static str,
}

macro_rules! ccase {
    ($cat:expr, $label:expr, $sql:expr) => {
        CompileCase {
            category: $cat,
            label: $label,
            setup: "",
            sql: $sql,
        }
    };
    ($cat:expr, $label:expr, setup = $setup:expr, $sql:expr) => {
        CompileCase {
            category: $cat,
            label: $label,
            setup: $setup,
            sql: $sql,
        }
    };
}

/// Phase 2: Compile-Time DDL & Bind-Time Validation Matrix (SQL Server live execution in tempdb vs `Engine::new()`).
const COMPILE_MATRIX: &[CompileCase] = &[
    // =========================================================================
    // 1. TABLE DDL VALIDATION
    // =========================================================================
    ccase!("DDL_TABLE", "duplicate_column_names", "CREATE TABLE #T (a INT, a VARCHAR(10))"),
    ccase!("DDL_TABLE", "duplicate_column_case_insensitive", "CREATE TABLE #T (Id INT, id INT)"),
    ccase!("DDL_TABLE", "multiple_primary_keys", "CREATE TABLE #T (a INT PRIMARY KEY, b INT PRIMARY KEY)"),
    ccase!("DDL_TABLE", "multiple_identity_columns", "CREATE TABLE #T (a INT IDENTITY(1,1), b INT IDENTITY(1,1))"),
    ccase!("DDL_TABLE", "identity_on_varchar", "CREATE TABLE #T (a VARCHAR(10) IDENTITY(1,1))"),
    ccase!("DDL_TABLE", "identity_on_bit", "CREATE TABLE #T (a BIT IDENTITY(1,1))"),
    ccase!("DDL_TABLE", "identity_on_decimal_nonzero_scale", "CREATE TABLE #T (a DECIMAL(10, 2) IDENTITY(1,1))"),
    ccase!("DDL_TABLE", "identity_on_nullable_col", "CREATE TABLE #T (a INT IDENTITY(1,1) NULL)"),
    ccase!("DDL_TABLE", "identity_with_default", "CREATE TABLE #T (a INT IDENTITY(1,1) DEFAULT 1)"),
    ccase!("DDL_TABLE", "varchar_zero_len", "CREATE TABLE #T (a VARCHAR(0))"),
    ccase!("DDL_TABLE", "varchar_over_8000", "CREATE TABLE #T (a VARCHAR(8001))"),
    ccase!("DDL_TABLE", "nvarchar_zero_len", "CREATE TABLE #T (a NVARCHAR(0))"),
    ccase!("DDL_TABLE", "nvarchar_over_4000", "CREATE TABLE #T (a NVARCHAR(4001))"),
    ccase!("DDL_TABLE", "char_zero_len", "CREATE TABLE #T (a CHAR(0))"),
    ccase!("DDL_TABLE", "decimal_precision_zero", "CREATE TABLE #T (a DECIMAL(0, 0))"),
    ccase!("DDL_TABLE", "decimal_precision_39", "CREATE TABLE #T (a DECIMAL(39, 0))"),
    ccase!("DDL_TABLE", "decimal_scale_gt_precision", "CREATE TABLE #T (a DECIMAL(5, 6))"),
    ccase!("DDL_TABLE", "time_scale_8", "CREATE TABLE #T (a TIME(8))"),
    ccase!("DDL_TABLE", "datetime2_scale_8", "CREATE TABLE #T (a DATETIME2(8))"),
    ccase!("DDL_TABLE", "datetimeoffset_scale_8", "CREATE TABLE #T (a DATETIMEOFFSET(8))"),
    ccase!("DDL_TABLE", "computed_self_reference", "CREATE TABLE #T (a AS a + 1)"),
    ccase!("DDL_TABLE", "computed_ref_other_computed", "CREATE TABLE #T (x INT, a AS x + 1, b AS a + 1)"),
    ccase!("DDL_TABLE", "pk_on_nullable_col_table_constraint", "CREATE TABLE #T (a INT NULL, PRIMARY KEY (a))"),
    ccase!("DDL_TABLE", "table_var_duplicate_col", "DECLARE @t TABLE (a INT, A INT)"),
    ccase!("DDL_TABLE", "table_var_multiple_identity", "DECLARE @t TABLE (a INT IDENTITY(1,1), b INT IDENTITY(1,1))"),

    // =========================================================================
    // 2. VIEW DDL VALIDATION
    // =========================================================================
    ccase!("DDL_VIEW", "unnamed_column_in_view", "CREATE VIEW dbo.v_diff_1 AS SELECT 1"),
    ccase!("DDL_VIEW", "duplicate_column_in_view", "CREATE VIEW dbo.v_diff_2 AS SELECT 1 AS a, 2 AS a"),
    ccase!("DDL_VIEW", "order_by_without_top_in_view", "CREATE VIEW dbo.v_diff_3 AS SELECT 1 AS a ORDER BY a"),
    ccase!("DDL_VIEW", "select_into_in_view", "CREATE VIEW dbo.v_diff_4 AS SELECT 1 AS a INTO #x"),
    ccase!("DDL_VIEW", "temp_table_in_view", "CREATE VIEW dbo.v_diff_5 AS SELECT * FROM #tmp"),
    ccase!("DDL_VIEW", "view_col_list_count_mismatch", "CREATE VIEW dbo.v_diff_6 (a, b) AS SELECT 1"),

    // =========================================================================
    // 3. PROCEDURE & FUNCTION DDL VALIDATION
    // =========================================================================
    ccase!("DDL_ROUTINE", "proc_duplicate_param", "CREATE PROCEDURE dbo.p_diff_1 @a INT, @a INT AS BEGIN SELECT @a; END"),
    ccase!("DDL_ROUTINE", "proc_duplicate_param_case", "CREATE PROCEDURE dbo.p_diff_2 @Id INT, @id INT AS BEGIN SELECT @Id; END"),
    ccase!("DDL_ROUTINE", "func_duplicate_param", "CREATE FUNCTION dbo.f_diff_1(@a INT, @a INT) RETURNS INT AS BEGIN RETURN @a; END"),
    ccase!("DDL_ROUTINE", "scalar_func_create_temp_table", "CREATE FUNCTION dbo.f_diff_2() RETURNS INT AS BEGIN CREATE TABLE #T (a INT); RETURN 1; END"),
    ccase!("DDL_ROUTINE", "scalar_func_try_catch", "CREATE FUNCTION dbo.f_diff_3() RETURNS INT AS BEGIN BEGIN TRY RETURN 1; END TRY BEGIN CATCH RETURN 0; END CATCH END"),
    ccase!("DDL_ROUTINE", "scalar_func_insert_perm_table", setup = "CREATE TABLE dbo.t_udf_perm (a INT);", "CREATE FUNCTION dbo.f_diff_4() RETURNS INT AS BEGIN INSERT INTO dbo.t_udf_perm VALUES (1); RETURN 1; END"),
    ccase!("DDL_ROUTINE", "scalar_func_missing_return", "CREATE FUNCTION dbo.f_diff_5() RETURNS INT AS BEGIN DECLARE @x INT = 1; END"),
    ccase!("DDL_ROUTINE", "tvf_return_expr", "CREATE FUNCTION dbo.f_diff_6() RETURNS @t TABLE (a INT) AS BEGIN RETURN 1; END"),

    // =========================================================================
    // 4. QUERY & DML BIND-TIME VALIDATION
    // =========================================================================
    ccase!("BIND_QUERY", "group_by_missing_non_agg_col", setup = "CREATE TABLE #T (a INT, b INT); INSERT INTO #T VALUES (1, 2);", "SELECT a, b, COUNT(*) FROM #T GROUP BY a"),
    ccase!("BIND_QUERY", "aggregate_in_where", setup = "CREATE TABLE #T (a INT); INSERT INTO #T VALUES (1);", "SELECT a FROM #T WHERE COUNT(*) > 0"),
    ccase!("BIND_QUERY", "nested_aggregate", setup = "CREATE TABLE #T (a INT); INSERT INTO #T VALUES (1);", "SELECT SUM(COUNT(a)) FROM #T"),
    ccase!("BIND_QUERY", "having_references_select_alias", setup = "CREATE TABLE #T (a INT); INSERT INTO #T VALUES (1);", "SELECT a AS x, COUNT(*) AS cnt FROM #T GROUP BY a HAVING cnt > 0"),
    ccase!("BIND_QUERY", "where_references_select_alias", setup = "CREATE TABLE #T (a INT); INSERT INTO #T VALUES (1);", "SELECT a + 1 AS b FROM #T WHERE b > 1"),
    ccase!("BIND_QUERY", "ambiguous_column_in_join", setup = "CREATE TABLE #A (Id INT); CREATE TABLE #B (Id INT); INSERT INTO #A VALUES (1); INSERT INTO #B VALUES (1);", "SELECT Id FROM #A JOIN #B ON #A.Id = #B.Id"),
    ccase!("BIND_QUERY", "union_column_count_mismatch", "SELECT 1, 2 UNION ALL SELECT 1"),
    ccase!("BIND_QUERY", "cte_col_list_count_mismatch", "WITH c (a, b) AS (SELECT 1) SELECT * FROM c"),
    ccase!("BIND_QUERY", "cte_duplicate_col_name", "WITH c (a, a) AS (SELECT 1, 2) SELECT * FROM c"),
    ccase!("BIND_QUERY", "cte_unnamed_col", "WITH c AS (SELECT 1) SELECT * FROM c"),
    ccase!("BIND_QUERY", "cte_duplicate_cte_name", "WITH c AS (SELECT 1 AS a), c AS (SELECT 2 AS a) SELECT * FROM c"),
    ccase!("BIND_QUERY", "select_var_assign_and_retrieval_mix", "DECLARE @x INT; SELECT @x = 1, 2"),
    ccase!("BIND_QUERY", "subquery_returns_multiple_cols_in_scalar", setup = "CREATE TABLE #T (a INT, b INT); INSERT INTO #T VALUES (1, 2);", "SELECT (SELECT a, b FROM #T)"),
    ccase!("BIND_QUERY", "exists_not_affected_by_multi_col", setup = "CREATE TABLE #T (a INT, b INT); INSERT INTO #T VALUES (1, 2);", "SELECT 1 WHERE EXISTS (SELECT a, b FROM #T)"),

    // =========================================================================
    // 5. DML STRICTNESS
    // =========================================================================
    ccase!("BIND_DML", "insert_col_count_mismatch_values", setup = "CREATE TABLE #T (a INT, b INT);", "INSERT INTO #T (a) VALUES (1, 2)"),
    ccase!("BIND_DML", "insert_col_count_mismatch_no_col_list", setup = "CREATE TABLE #T (a INT, b INT);", "INSERT INTO #T VALUES (1)"),
    ccase!("BIND_DML", "insert_duplicate_col", setup = "CREATE TABLE #T (a INT, b INT);", "INSERT INTO #T (a, a) VALUES (1, 2)"),
    ccase!("BIND_DML", "update_duplicate_col", setup = "CREATE TABLE #T (a INT, b INT); INSERT INTO #T VALUES (1, 2);", "UPDATE #T SET a = 10, a = 20"),
    ccase!("BIND_DML", "insert_explicit_identity_without_identity_insert", setup = "CREATE TABLE #T (Id INT IDENTITY(1,1), Name VARCHAR(10));", "INSERT INTO #T (Id, Name) VALUES (1, 'a')"),
    ccase!("BIND_DML", "insert_explicit_identity_no_col_list", setup = "CREATE TABLE #T (Id INT IDENTITY(1,1), Name VARCHAR(10));", "INSERT INTO #T VALUES (1, 'a')"),
    ccase!("BIND_DML", "update_identity_column", setup = "CREATE TABLE #T (Id INT IDENTITY(1,1), Name VARCHAR(10)); INSERT INTO #T (Name) VALUES ('a');", "UPDATE #T SET Id = 2"),
    ccase!("BIND_DML", "update_computed_column", setup = "CREATE TABLE #T (a INT, b AS a + 1); INSERT INTO #T (a) VALUES (1);", "UPDATE #T SET b = 5"),
    ccase!("BIND_DML", "insert_computed_column", setup = "CREATE TABLE #T (a INT, b AS a + 1);", "INSERT INTO #T (a, b) VALUES (1, 2)"),
    ccase!("BIND_DML", "insert_missing_not_null_no_default", setup = "CREATE TABLE #T (a INT NOT NULL, b INT NOT NULL);", "INSERT INTO #T (a) VALUES (1)"),
    ccase!("BIND_DML", "insert_exec_col_count_mismatch", setup = "CREATE TABLE #T (a INT, b INT); CREATE PROCEDURE #p_m AS BEGIN SELECT 1 AS a; END;", "INSERT INTO #T EXEC #p_m"),
    ccase!("BIND_DML", "insert_exec_zero_result_sets", setup = "CREATE TABLE #T (a INT); CREATE PROCEDURE #p_z AS BEGIN DECLARE @x INT = 1; END;", "INSERT INTO #T EXEC #p_z"),
    ccase!("BIND_DML", "merge_duplicate_source_match_update", setup = "CREATE TABLE #T (Id INT, V INT); INSERT INTO #T VALUES (1, 10); CREATE TABLE #S (Id INT, V INT); INSERT INTO #S VALUES (1, 20), (1, 30);", "MERGE #T t USING #S s ON t.Id = s.Id WHEN MATCHED THEN UPDATE SET t.V = s.V;"),
    ccase!("BIND_DML", "top_negative_percent", setup = "CREATE TABLE #T (a INT); INSERT INTO #T VALUES (1);", "SELECT TOP (-1) a FROM #T"),
    ccase!("BIND_DML", "top_over_100_percent", setup = "CREATE TABLE #T (a INT); INSERT INTO #T VALUES (1);", "SELECT TOP (101) PERCENT a FROM #T"),
    ccase!("BIND_DML", "offset_negative", setup = "CREATE TABLE #T (a INT); INSERT INTO #T VALUES (1);", "SELECT a FROM #T ORDER BY a OFFSET -1 ROWS"),
    ccase!("BIND_DML", "fetch_zero", setup = "CREATE TABLE #T (a INT); INSERT INTO #T VALUES (1);", "SELECT a FROM #T ORDER BY a OFFSET 0 ROWS FETCH NEXT 0 ROWS ONLY"),
    ccase!("BIND_DML", "declared_var_used_undeclared", "SELECT @never_declared"),
    ccase!("BIND_DML", "duplicate_local_var_declare", "DECLARE @x INT; DECLARE @x INT;"),
    ccase!("BIND_DML", "duplicate_temp_table_create", "CREATE TABLE #dup (a INT); CREATE TABLE #dup (a INT);"),
    ccase!("BIND_DML", "drop_nonexistent_table", "DROP TABLE #does_not_exist_xyz"),
    ccase!("BIND_DML", "drop_if_exists_nonexistent_table", "DROP TABLE IF EXISTS #does_not_exist_xyz"),
];

async fn check_sqlserver_parseonly(
    client: &mut tiberius::Client<tokio_util::compat::Compat<tokio::net::TcpStream>>,
    sql: &str,
) -> Result<(), String> {
    // Run inside a separate batch after SET PARSEONLY ON; reset OFF afterwards.
    let _ = client.simple_query("SET PARSEONLY ON;").await;
    let res = match client.simple_query(sql).await {
        Ok(stream) => match stream.into_results().await {
            Ok(_) => Ok(()),
            Err(e) => Err(e.to_string()),
        },
        Err(e) => Err(e.to_string()),
    };
    let _ = client.simple_query("SET PARSEONLY OFF;").await;
    res
}

async fn check_sqlserver_exec_in_tempdb(
    config: &LiveSqlServerConfig,
    setup: &str,
    sql: &str,
) -> Result<(), String> {
    let mut client = connect_sqlserver(config)
        .await
        .map_err(|e| format!("connect failed: {e}"))?;
    let _ = client.simple_query("USE tempdb;").await;
    // Cleanup any named dbo objects from prior runs
    let cleanup = "
        DROP VIEW IF EXISTS dbo.v_diff_1, dbo.v_diff_2, dbo.v_diff_3, dbo.v_diff_4, dbo.v_diff_5, dbo.v_diff_6;
        DROP PROCEDURE IF EXISTS dbo.p_diff_1, dbo.p_diff_2;
        DROP FUNCTION IF EXISTS dbo.f_diff_1, dbo.f_diff_2, dbo.f_diff_3, dbo.f_diff_4, dbo.f_diff_5, dbo.f_diff_6;
        DROP TABLE IF EXISTS dbo.t_udf_perm;
    ";
    if let Ok(s) = client.simple_query(cleanup).await {
        let _ = s.into_results().await;
    }
    if !setup.is_empty() {
        for batch in setup.split(';').filter(|b| !b.trim().is_empty()) {
            let trimmed = batch.trim();
            if trimmed.to_ascii_uppercase().starts_with("CREATE PROCEDURE") {
                if let Ok(s) = client.simple_query(trimmed).await {
                    let _ = s.into_results().await;
                }
            }
        }
        // Run non-proc setup statements in one batch
        let non_proc: Vec<&str> = setup
            .split(';')
            .map(str::trim)
            .filter(|b| !b.is_empty() && !b.to_ascii_uppercase().starts_with("CREATE PROCEDURE"))
            .collect();
        if !non_proc.is_empty() {
            let joined = non_proc.join("; ");
            if let Ok(s) = client.simple_query(&joined).await {
                let _ = s.into_results().await;
            }
        }
    }
    let res = match client.simple_query(sql).await {
        Ok(stream) => match stream.into_results().await {
            Ok(_) => Ok(()),
            Err(e) => Err(e.to_string()),
        },
        Err(e) => Err(e.to_string()),
    };
    if let Ok(s) = client.simple_query(cleanup).await {
        let _ = s.into_results().await;
    }
    res
}

fn check_tsql_lite_exec(setup: &str, sql: &str) -> Result<(), String> {
    let engine = Engine::new();
    if !setup.is_empty() {
        for stmt_sql in setup.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            let parsed = parse_batch(stmt_sql).map_err(|e| format!("setup parse: {e}"))?;
            engine
                .execute_batch(parsed)
                .map_err(|e| format!("setup exec: {e}"))?;
        }
    }
    let parsed = parse_batch(sql).map_err(|e| format!("parse: {e}"))?;
    engine
        .execute_batch(parsed)
        .map(|_| ())
        .map_err(|e| format!("exec: {e}"))
}

#[tokio::test]
#[ignore = "requires live SQL Server container (SQLSERVER_PORT / SQLSERVER_PASSWORD)"]
async fn negative_grammar_and_compile_differential_matrix() {
    let config = LiveSqlServerConfig::from_env();
    let mut client = connect_sqlserver(&config)
        .await
        .expect("connect to SQL Server");

    println!(
        "\n==================== PHASE 1: GRAMMAR MATRIX ({} cells) ====================",
        GRAMMAR_MATRIX.len()
    );
    let mut g_both_ok = 0usize;
    let mut g_both_err = 0usize;
    let mut g_false_accept = Vec::new(); // SS=ERR, TL=OK (the dangerous class!)
    let mut g_false_reject = Vec::new(); // SS=OK, TL=ERR
    let mut g_panics = Vec::new();
    let mut g_cat_stats: BTreeMap<&str, (usize, usize, usize)> = BTreeMap::new();

    for c in GRAMMAR_MATRIX {
        let ss = check_sqlserver_parseonly(&mut client, c.sql).await;
        let tl_res = catch_unwind(AssertUnwindSafe(|| parse_batch(c.sql)));
        let tl = match tl_res {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => {
                g_panics.push((c.category, c.label, c.sql));
                continue;
            }
        };
        let entry = g_cat_stats.entry(c.category).or_insert((0, 0, 0));
        match (ss, tl) {
            (Ok(()), Ok(())) => {
                g_both_ok += 1;
                entry.0 += 1;
            }
            (Err(_), Err(_)) => {
                g_both_err += 1;
                entry.0 += 1;
            }
            (Err(ss_err), Ok(())) => {
                entry.1 += 1;
                g_false_accept.push((c.category, c.label, c.sql, ss_err));
            }
            (Ok(()), Err(tl_err)) => {
                entry.2 += 1;
                g_false_reject.push((c.category, c.label, c.sql, tl_err));
            }
        }
    }

    println!(
        "Phase 1 summary: BOTH_OK={}, BOTH_ERR={}, FALSE_ACCEPT(SS=ERR/TL=OK)={}, FALSE_REJECT(SS=OK/TL=ERR)={}, PANICS={}",
        g_both_ok,
        g_both_err,
        g_false_accept.len(),
        g_false_reject.len(),
        g_panics.len()
    );
    for (cat, (match_cnt, fa, fr)) in &g_cat_stats {
        println!("  [{cat}] match={match_cnt}, false_accept={fa}, false_reject={fr}");
    }
    if !g_false_accept.is_empty() {
        println!("\n--- PHASE 1 FALSE ACCEPTS (SQL Server REJECTS, tsql-lite ACCEPTS) ---");
        for (cat, label, sql, ss_err) in &g_false_accept {
            let short_err = ss_err.lines().next().unwrap_or(ss_err);
            println!("  [{cat}] {label}: {sql}\n      SS: {short_err}");
        }
    }
    if !g_false_reject.is_empty() {
        println!("\n--- PHASE 1 FALSE REJECTS (SQL Server ACCEPTS, tsql-lite REJECTS) ---");
        for (cat, label, sql, tl_err) in &g_false_reject {
            println!("  [{cat}] {label}: {sql}\n      TL: {tl_err}");
        }
    }

    println!(
        "\n==================== PHASE 2: COMPILE & BIND MATRIX ({} cells) ====================",
        COMPILE_MATRIX.len()
    );
    let mut c_both_ok = 0usize;
    let mut c_both_err = 0usize;
    let mut c_false_accept = Vec::new();
    let mut c_false_reject = Vec::new();
    let mut c_panics = Vec::new();
    let mut c_cat_stats: BTreeMap<&str, (usize, usize, usize)> = BTreeMap::new();

    for c in COMPILE_MATRIX {
        let ss = check_sqlserver_exec_in_tempdb(&config, c.setup, c.sql).await;
        let tl_res = catch_unwind(AssertUnwindSafe(|| check_tsql_lite_exec(c.setup, c.sql)));
        let tl = match tl_res {
            Ok(r) => r,
            Err(_) => {
                c_panics.push((c.category, c.label, c.sql));
                continue;
            }
        };
        let entry = c_cat_stats.entry(c.category).or_insert((0, 0, 0));
        match (ss, tl) {
            (Ok(()), Ok(())) => {
                c_both_ok += 1;
                entry.0 += 1;
            }
            (Err(_), Err(_)) => {
                c_both_err += 1;
                entry.0 += 1;
            }
            (Err(ss_err), Ok(())) => {
                entry.1 += 1;
                c_false_accept.push((c.category, c.label, c.sql, ss_err));
            }
            (Ok(()), Err(tl_err)) => {
                entry.2 += 1;
                c_false_reject.push((c.category, c.label, c.sql, tl_err));
            }
        }
    }

    println!(
        "Phase 2 summary: BOTH_OK={}, BOTH_ERR={}, FALSE_ACCEPT(SS=ERR/TL=OK)={}, FALSE_REJECT(SS=OK/TL=ERR)={}, PANICS={}",
        c_both_ok,
        c_both_err,
        c_false_accept.len(),
        c_false_reject.len(),
        c_panics.len()
    );
    for (cat, (match_cnt, fa, fr)) in &c_cat_stats {
        println!("  [{cat}] match={match_cnt}, false_accept={fa}, false_reject={fr}");
    }
    if !c_false_accept.is_empty() {
        println!("\n--- PHASE 2 FALSE ACCEPTS (SQL Server REJECTS, tsql-lite ACCEPTS) ---");
        for (cat, label, sql, ss_err) in &c_false_accept {
            let short_err = ss_err.lines().next().unwrap_or(ss_err);
            println!("  [{cat}] {label}: {sql}\n      SS: {short_err}");
        }
    }
    if !c_false_reject.is_empty() {
        println!("\n--- PHASE 2 FALSE REJECTS (SQL Server ACCEPTS, tsql-lite REJECTS) ---");
        for (cat, label, sql, tl_err) in &c_false_reject {
            println!("  [{cat}] {label}: {sql}\n      TL: {tl_err}");
        }
    }
    if !g_panics.is_empty() || !c_panics.is_empty() {
        println!("\n--- PANICS ---");
        for (cat, label, sql) in g_panics.iter().chain(c_panics.iter()) {
            println!("  [{cat}] {label}: {sql}");
        }
    }

    assert!(
        g_panics.is_empty() && c_panics.is_empty(),
        "tsql-lite panicked on negative matrix cells"
    );
    assert!(
        g_false_accept.is_empty()
            && g_false_reject.is_empty()
            && c_false_accept.is_empty()
            && c_false_reject.is_empty(),
        "parity gaps found: P1 false_accept={} false_reject={}, P2 false_accept={} false_reject={}",
        g_false_accept.len(),
        g_false_reject.len(),
        c_false_accept.len(),
        c_false_reject.len()
    );
}

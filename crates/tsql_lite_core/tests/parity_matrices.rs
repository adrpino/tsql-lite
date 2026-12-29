use std::collections::HashSet;
use tsql_lite_core::executor::registered_builtin_scalar_names;
use tsql_lite_core::types::Value;
use tsql_lite_core::{parse_batch, Engine, QueryResult};

fn exec_batch(engine: &Engine, sql: &str) -> Result<Option<QueryResult>, String> {
    let stmts = parse_batch(sql).map_err(|e| format!("parse error: {e}"))?;
    engine
        .execute_batch(stmts)
        .map_err(|e| format!("exec error: {e}"))
}

// ============================================================================
// Matrix 1: Built-in Scalar NULL-Propagation & Registry Completeness Matrix
// ============================================================================

enum NullSpec {
    /// Replacing any argument index in `strict_positions` with `NULL` must evaluate to `NULL`.
    Strict {
        sample_args: &'static [&'static str],
        strict_positions: &'static [usize],
    },
    /// Function has custom/non-strict NULL semantics verified in `verify_special_null_semantics`.
    SpecialNull,
    /// Zero-argument, internal compiler-generated, metadata, security, or subsystem function.
    Exempt,
}

const BUILTIN_NULL_MATRIX: &[(&str, NullSpec)] = &[
    // --- String functions ---
    (
        "LEN",
        NullSpec::Strict {
            sample_args: &["'hello'"],
            strict_positions: &[0],
        },
    ),
    (
        "DATALENGTH",
        NullSpec::Strict {
            sample_args: &["'hello'"],
            strict_positions: &[0],
        },
    ),
    (
        "SUBSTRING",
        NullSpec::Strict {
            sample_args: &["'abcdef'", "2", "3"],
            strict_positions: &[0, 1, 2],
        },
    ),
    (
        "UPPER",
        NullSpec::Strict {
            sample_args: &["'abc'"],
            strict_positions: &[0],
        },
    ),
    (
        "LOWER",
        NullSpec::Strict {
            sample_args: &["'ABC'"],
            strict_positions: &[0],
        },
    ),
    (
        "LTRIM",
        NullSpec::Strict {
            sample_args: &["'  abc'"],
            strict_positions: &[0],
        },
    ),
    (
        "RTRIM",
        NullSpec::Strict {
            sample_args: &["'abc  '"],
            strict_positions: &[0],
        },
    ),
    (
        "TRIM",
        NullSpec::Strict {
            sample_args: &["'  abc  '"],
            strict_positions: &[0],
        },
    ),
    (
        "REPLACE",
        NullSpec::Strict {
            sample_args: &["'abc'", "'b'", "'x'"],
            strict_positions: &[0, 1, 2],
        },
    ),
    (
        "LEFT",
        NullSpec::Strict {
            sample_args: &["'abcdef'", "3"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "RIGHT",
        NullSpec::Strict {
            sample_args: &["'abcdef'", "3"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "CHARINDEX",
        NullSpec::Strict {
            sample_args: &["'b'", "'abc'"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "UNISTR",
        NullSpec::Strict {
            sample_args: &["'abc'"],
            strict_positions: &[0],
        },
    ),
    (
        "ASCII",
        NullSpec::Strict {
            sample_args: &["'A'"],
            strict_positions: &[0],
        },
    ),
    (
        "CHAR",
        NullSpec::Strict {
            sample_args: &["65"],
            strict_positions: &[0],
        },
    ),
    (
        "NCHAR",
        NullSpec::Strict {
            sample_args: &["65"],
            strict_positions: &[0],
        },
    ),
    (
        "UNICODE",
        NullSpec::Strict {
            sample_args: &["N'A'"],
            strict_positions: &[0],
        },
    ),
    ("CONCAT", NullSpec::SpecialNull),
    ("CONCAT_WS", NullSpec::SpecialNull),
    (
        "REPLICATE",
        NullSpec::Strict {
            sample_args: &["'a'", "3"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "REVERSE",
        NullSpec::Strict {
            sample_args: &["'abc'"],
            strict_positions: &[0],
        },
    ),
    (
        "STUFF",
        NullSpec::Strict {
            sample_args: &["'abcdef'", "2", "3", "'xy'"],
            strict_positions: &[0, 1, 2],
        },
    ),
    (
        "SPACE",
        NullSpec::Strict {
            sample_args: &["4"],
            strict_positions: &[0],
        },
    ),
    (
        "STR",
        NullSpec::Strict {
            sample_args: &["12.34", "6", "2"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "TRANSLATE",
        NullSpec::Strict {
            sample_args: &["'abc'", "'ab'", "'xy'"],
            strict_positions: &[0, 1, 2],
        },
    ),
    (
        "FORMAT",
        NullSpec::Strict {
            sample_args: &["1234", "'N0'"],
            strict_positions: &[0],
        },
    ),
    (
        "FORMATMESSAGE",
        NullSpec::Strict {
            sample_args: &["'hello %s'", "'world'"],
            strict_positions: &[0],
        },
    ),
    ("ISNUMERIC", NullSpec::SpecialNull),
    (
        "PATINDEX",
        NullSpec::Strict {
            sample_args: &["'%bc%'", "'abcd'"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "SOUNDEX",
        NullSpec::Strict {
            sample_args: &["'Smith'"],
            strict_positions: &[0],
        },
    ),
    (
        "DIFFERENCE",
        NullSpec::Strict {
            sample_args: &["'Smith'", "'Smythe'"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "STRING_ESCAPE",
        NullSpec::Strict {
            sample_args: &["'a/b'", "'json'"],
            strict_positions: &[0],
        },
    ),
    (
        "PARSENAME",
        NullSpec::Strict {
            sample_args: &["'a.b.c'", "1"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "QUOTENAME",
        NullSpec::Strict {
            sample_args: &["'abc'"],
            strict_positions: &[0],
        },
    ),
    // --- Math & Bitwise functions ---
    (
        "ABS",
        NullSpec::Strict {
            sample_args: &["-5"],
            strict_positions: &[0],
        },
    ),
    (
        "CEILING",
        NullSpec::Strict {
            sample_args: &["1.2"],
            strict_positions: &[0],
        },
    ),
    (
        "FLOOR",
        NullSpec::Strict {
            sample_args: &["1.8"],
            strict_positions: &[0],
        },
    ),
    (
        "ROUND",
        NullSpec::Strict {
            sample_args: &["1.234", "2"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "SQRT",
        NullSpec::Strict {
            sample_args: &["9.0"],
            strict_positions: &[0],
        },
    ),
    (
        "SQUARE",
        NullSpec::Strict {
            sample_args: &["4.0"],
            strict_positions: &[0],
        },
    ),
    (
        "POWER",
        NullSpec::Strict {
            sample_args: &["2.0", "3.0"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "EXP",
        NullSpec::Strict {
            sample_args: &["1.0"],
            strict_positions: &[0],
        },
    ),
    (
        "LOG",
        NullSpec::Strict {
            sample_args: &["10.0"],
            strict_positions: &[0],
        },
    ),
    (
        "LOG10",
        NullSpec::Strict {
            sample_args: &["100.0"],
            strict_positions: &[0],
        },
    ),
    (
        "SIN",
        NullSpec::Strict {
            sample_args: &["0.5"],
            strict_positions: &[0],
        },
    ),
    (
        "COS",
        NullSpec::Strict {
            sample_args: &["0.5"],
            strict_positions: &[0],
        },
    ),
    (
        "TAN",
        NullSpec::Strict {
            sample_args: &["0.5"],
            strict_positions: &[0],
        },
    ),
    (
        "ASIN",
        NullSpec::Strict {
            sample_args: &["0.5"],
            strict_positions: &[0],
        },
    ),
    (
        "ACOS",
        NullSpec::Strict {
            sample_args: &["0.5"],
            strict_positions: &[0],
        },
    ),
    (
        "ATAN",
        NullSpec::Strict {
            sample_args: &["0.5"],
            strict_positions: &[0],
        },
    ),
    (
        "ATN2",
        NullSpec::Strict {
            sample_args: &["1.0", "1.0"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "COT",
        NullSpec::Strict {
            sample_args: &["1.0"],
            strict_positions: &[0],
        },
    ),
    (
        "DEGREES",
        NullSpec::Strict {
            sample_args: &["1.0"],
            strict_positions: &[0],
        },
    ),
    (
        "RADIANS",
        NullSpec::Strict {
            sample_args: &["90.0"],
            strict_positions: &[0],
        },
    ),
    (
        "SIGN",
        NullSpec::Strict {
            sample_args: &["-4"],
            strict_positions: &[0],
        },
    ),
    (
        "LEFT_SHIFT",
        NullSpec::Strict {
            sample_args: &["1", "2"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "RIGHT_SHIFT",
        NullSpec::Strict {
            sample_args: &["8", "1"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "BIT_COUNT",
        NullSpec::Strict {
            sample_args: &["7"],
            strict_positions: &[0],
        },
    ),
    (
        "GET_BIT",
        NullSpec::Strict {
            sample_args: &["7", "1"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "SET_BIT",
        NullSpec::Strict {
            sample_args: &["4", "0"],
            strict_positions: &[0, 1],
        },
    ),
    ("PI", NullSpec::Exempt),
    ("RAND", NullSpec::Exempt),
    ("CHECKSUM", NullSpec::SpecialNull),
    ("BINARY_CHECKSUM", NullSpec::SpecialNull),
    // --- Date/Time functions ---
    (
        "YEAR",
        NullSpec::Strict {
            sample_args: &["'2025-03-15'"],
            strict_positions: &[0],
        },
    ),
    (
        "MONTH",
        NullSpec::Strict {
            sample_args: &["'2025-03-15'"],
            strict_positions: &[0],
        },
    ),
    (
        "DAY",
        NullSpec::Strict {
            sample_args: &["'2025-03-15'"],
            strict_positions: &[0],
        },
    ),
    (
        "DATEPART",
        NullSpec::Strict {
            sample_args: &["DAY", "'2025-03-15'"],
            strict_positions: &[1],
        },
    ),
    (
        "DATENAME",
        NullSpec::Strict {
            sample_args: &["MONTH", "'2025-03-15'"],
            strict_positions: &[1],
        },
    ),
    (
        "DATEDIFF",
        NullSpec::Strict {
            sample_args: &["DAY", "'2025-01-01'", "'2025-01-10'"],
            strict_positions: &[1, 2],
        },
    ),
    (
        "DATEDIFF_BIG",
        NullSpec::Strict {
            sample_args: &["DAY", "'2025-01-01'", "'2025-01-10'"],
            strict_positions: &[1, 2],
        },
    ),
    (
        "DATEADD",
        NullSpec::Strict {
            sample_args: &["DAY", "5", "'2025-01-01'"],
            strict_positions: &[1, 2],
        },
    ),
    (
        "DATETRUNC",
        NullSpec::Strict {
            sample_args: &["MONTH", "'2025-03-15'"],
            strict_positions: &[1],
        },
    ),
    (
        "DATE_BUCKET",
        NullSpec::Strict {
            sample_args: &["DAY", "1", "'2025-03-15'"],
            strict_positions: &[1, 2],
        },
    ),
    (
        "EOMONTH",
        NullSpec::Strict {
            sample_args: &["'2025-03-15'"],
            strict_positions: &[0],
        },
    ),
    (
        "DATEFROMPARTS",
        NullSpec::Strict {
            sample_args: &["2025", "3", "15"],
            strict_positions: &[0, 1, 2],
        },
    ),
    (
        "TIMEFROMPARTS",
        NullSpec::Strict {
            sample_args: &["12", "30", "0", "0", "0"],
            strict_positions: &[0, 1, 2, 3],
        },
    ),
    (
        "SMALLDATETIMEFROMPARTS",
        NullSpec::Strict {
            sample_args: &["2025", "3", "15", "12", "30"],
            strict_positions: &[0, 1, 2, 3, 4],
        },
    ),
    (
        "DATETIMEFROMPARTS",
        NullSpec::Strict {
            sample_args: &["2025", "3", "15", "12", "30", "0", "0"],
            strict_positions: &[0, 1, 2, 3, 4, 5, 6],
        },
    ),
    (
        "DATETIME2FROMPARTS",
        NullSpec::Strict {
            sample_args: &["2025", "3", "15", "12", "30", "0", "0", "0"],
            strict_positions: &[0, 1, 2, 3, 4, 5, 6],
        },
    ),
    (
        "DATETIMEOFFSETFROMPARTS",
        NullSpec::Strict {
            sample_args: &["2025", "3", "15", "12", "30", "0", "0", "0", "0", "0"],
            strict_positions: &[0, 1, 2, 3, 4, 5, 6, 7, 8],
        },
    ),
    (
        "TODATETIMEOFFSET",
        NullSpec::Strict {
            sample_args: &["'2025-03-15 10:00:00'", "'+02:00'"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "SWITCHOFFSET",
        NullSpec::Strict {
            sample_args: &["'2025-03-15 10:00:00+00:00'", "'+02:00'"],
            strict_positions: &[0, 1],
        },
    ),
    ("ISDATE", NullSpec::SpecialNull),
    ("GETDATE", NullSpec::Exempt),
    ("CURRENT_TIMESTAMP", NullSpec::Exempt),
    ("CURRENT_DATE", NullSpec::Exempt),
    ("CURRENT_TIME", NullSpec::Exempt),
    ("GETUTCDATE", NullSpec::Exempt),
    ("SYSDATETIME", NullSpec::Exempt),
    ("SYSUTCDATETIME", NullSpec::Exempt),
    ("SYSDATETIMEOFFSET", NullSpec::Exempt),
    ("CURRENT_TIMEZONE", NullSpec::Exempt),
    ("CURRENT_TIMEZONE_ID", NullSpec::Exempt),
    // --- Logic functions ---
    ("ISNULL", NullSpec::SpecialNull),
    ("COALESCE", NullSpec::SpecialNull),
    ("IIF", NullSpec::SpecialNull),
    ("NULLIF", NullSpec::SpecialNull),
    ("CHOOSE", NullSpec::SpecialNull),
    ("GREATEST", NullSpec::SpecialNull),
    ("LEAST", NullSpec::SpecialNull),
    // --- JSON functions ---
    // Note: in SQL Server, NULL 1st arg returns NULL, while NULL 2nd arg (path) raises Msg 8116.
    (
        "JSON_VALUE",
        NullSpec::Strict {
            sample_args: &["'{\"a\":1}'", "'$.a'"],
            strict_positions: &[0],
        },
    ),
    (
        "JSON_QUERY",
        NullSpec::Strict {
            sample_args: &["'{\"a\":[1]}'", "'$.a'"],
            strict_positions: &[0],
        },
    ),
    (
        "JSON_MODIFY",
        NullSpec::Strict {
            sample_args: &["'{\"a\":1}'", "'$.a'", "2"],
            strict_positions: &[0],
        },
    ),
    (
        "JSON_PATH_EXISTS",
        NullSpec::Strict {
            sample_args: &["'{\"a\":1}'", "'$.a'"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "JSON_CONTAINS",
        NullSpec::Strict {
            sample_args: &["'[1,2]'", "1"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "ISJSON",
        NullSpec::Strict {
            sample_args: &["'{\"a\":1}'"],
            strict_positions: &[0],
        },
    ),
    (
        "JSON_ARRAY_LENGTH",
        NullSpec::Strict {
            sample_args: &["'[1,2]'"],
            strict_positions: &[0],
        },
    ),
    (
        "JSON_KEYS",
        NullSpec::Strict {
            sample_args: &["'{\"a\":1}'"],
            strict_positions: &[0],
        },
    ),
    ("JSON_OBJECT", NullSpec::Exempt),
    ("JSON_ARRAY", NullSpec::Exempt),
    ("__JSON_OBJECT_NULL", NullSpec::Exempt),
    ("__JSON_OBJECT_ABSENT", NullSpec::Exempt),
    ("__JSON_ARRAY_ABSENT", NullSpec::Exempt),
    ("__JSON_ARRAY_NULL", NullSpec::Exempt),
    // --- Regexp & Fuzzy & Vector ---
    (
        "REGEXP_LIKE",
        NullSpec::Strict {
            sample_args: &["'abc'", "'a.*'"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "REGEXP_REPLACE",
        NullSpec::Strict {
            sample_args: &["'abc'", "'b'", "'x'"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "REGEXP_SUBSTR",
        NullSpec::Strict {
            sample_args: &["'abc123'", "'[0-9]+'"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "REGEXP_INSTR",
        NullSpec::Strict {
            sample_args: &["'abc123'", "'[0-9]+'"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "REGEXP_COUNT",
        NullSpec::Strict {
            sample_args: &["'a1b2'", "'[0-9]'"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "EDIT_DISTANCE",
        NullSpec::Strict {
            sample_args: &["'cat'", "'cut'"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "EDIT_DISTANCE_SIMILARITY",
        NullSpec::Strict {
            sample_args: &["'cat'", "'cut'"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "JARO_WINKLER_DISTANCE",
        NullSpec::Strict {
            sample_args: &["'cat'", "'cut'"],
            strict_positions: &[0, 1],
        },
    ),
    (
        "JARO_WINKLER_SIMILARITY",
        NullSpec::Strict {
            sample_args: &["'cat'", "'cut'"],
            strict_positions: &[0, 1],
        },
    ),
    ("VECTOR_DISTANCE", NullSpec::Exempt),
    ("VECTOR_NORM", NullSpec::Exempt),
    ("VECTOR_NORMALIZE", NullSpec::Exempt),
    ("VECTORPROPERTY", NullSpec::Exempt),
    // --- Crypto / Compression ---
    // Untyped NULL literal raises Msg 8116 in SQL Server; typed NULL propagates NULL.
    ("HASHBYTES", NullSpec::Exempt),
    (
        "COMPRESS",
        NullSpec::Strict {
            sample_args: &["'abc'"],
            strict_positions: &[0],
        },
    ),
    (
        "DECOMPRESS",
        NullSpec::Strict {
            sample_args: &["COMPRESS('abc')"],
            strict_positions: &[0],
        },
    ),
    ("CRYPT_GEN_RANDOM", NullSpec::Exempt),
    ("ENCRYPTBYPASSPHRASE", NullSpec::Exempt),
    ("DECRYPTBYPASSPHRASE", NullSpec::Exempt),
    // --- System / Metadata / Security / Internal ---
    ("NEWID", NullSpec::Exempt),
    ("NEWSEQUENTIALID", NullSpec::Exempt),
    ("CONTAINS", NullSpec::Exempt),
    ("FREETEXT", NullSpec::Exempt),
    ("GEOGRAPHY::POINT", NullSpec::Exempt),
    ("GEOMETRY::POINT", NullSpec::Exempt),
    ("GEOGRAPHY::STGEOMFROMTEXT", NullSpec::Exempt),
    ("GEOMETRY::STGEOMFROMTEXT", NullSpec::Exempt),
    ("HIERARCHYID::PARSE", NullSpec::Exempt),
    ("HIERARCHYID::GETROOT", NullSpec::Exempt),
    ("__METHOD_STDISTANCE", NullSpec::Exempt),
    ("__METHOD_STASTEXT", NullSpec::Exempt),
    ("__METHOD_STAREA", NullSpec::Exempt),
    ("__METHOD_STLENGTH", NullSpec::Exempt),
    ("__METHOD_STCONTAINS", NullSpec::Exempt),
    ("__METHOD_STWITHIN", NullSpec::Exempt),
    ("__METHOD_STINTERSECTS", NullSpec::Exempt),
    ("__METHOD_STBUFFER", NullSpec::Exempt),
    ("__METHOD_STISVALID", NullSpec::Exempt),
    ("__METHOD_STUNION", NullSpec::Exempt),
    ("__METHOD_LAT", NullSpec::Exempt),
    ("__METHOD_LONG", NullSpec::Exempt),
    ("__METHOD_STX", NullSpec::Exempt),
    ("__METHOD_STY", NullSpec::Exempt),
    ("__METHOD_STSRID", NullSpec::Exempt),
    ("__METHOD_TOSTRING", NullSpec::Exempt),
    ("__METHOD_GETLEVEL", NullSpec::Exempt),
    ("__METHOD_ISDESCENDANTOF", NullSpec::Exempt),
    ("__METHOD_GETANCESTOR", NullSpec::Exempt),
    ("__METHOD_GETREPARENTEDVALUE", NullSpec::Exempt),
    ("__TRIGGER_UPDATE", NullSpec::Exempt),
    ("__IS_DISTINCT_FROM", NullSpec::Exempt),
    ("__IS_NOT_DISTINCT_FROM", NullSpec::Exempt),
    ("ROWCOUNT_BIG", NullSpec::Exempt),
    ("MIN_ACTIVE_ROWVERSION", NullSpec::Exempt),
    ("CURRENT_TRANSACTION_ID", NullSpec::Exempt),
    ("GETANSINULL", NullSpec::Exempt),
    ("OBJECT_ID", NullSpec::Exempt),
    ("OBJECT_NAME", NullSpec::Exempt),
    ("OBJECT_DEFINITION", NullSpec::Exempt),
    ("OBJECT_SCHEMA_NAME", NullSpec::Exempt),
    ("SCHEMA_NAME", NullSpec::Exempt),
    ("SCHEMA_ID", NullSpec::Exempt),
    ("TYPE_NAME", NullSpec::Exempt),
    ("TYPE_ID", NullSpec::Exempt),
    ("TYPEPROPERTY", NullSpec::Exempt),
    ("COLUMNPROPERTY", NullSpec::Exempt),
    ("OBJECTPROPERTY", NullSpec::Exempt),
    ("OBJECTPROPERTYEX", NullSpec::Exempt),
    ("INDEXPROPERTY", NullSpec::Exempt),
    ("INDEX_COL", NullSpec::Exempt),
    ("INDEXKEY_PROPERTY", NullSpec::Exempt),
    ("COL_NAME", NullSpec::Exempt),
    ("COL_LENGTH", NullSpec::Exempt),
    ("DATABASEPROPERTYEX", NullSpec::Exempt),
    ("FN_CDC_GET_MIN_LSN", NullSpec::Exempt),
    ("FN_CDC_GET_MAX_LSN", NullSpec::Exempt),
    ("FN_CDC_INCREMENT_LSN", NullSpec::Exempt),
    ("FN_CDC_DECREMENT_LSN", NullSpec::Exempt),
    ("FILEGROUP_ID", NullSpec::Exempt),
    ("FILEGROUP_NAME", NullSpec::Exempt),
    ("FILEGROUPPROPERTY", NullSpec::Exempt),
    ("FILE_ID", NullSpec::Exempt),
    ("FILE_NAME", NullSpec::Exempt),
    ("FILEPROPERTY", NullSpec::Exempt),
    ("IDENT_CURRENT", NullSpec::Exempt),
    ("IDENT_SEED", NullSpec::Exempt),
    ("IDENT_INCR", NullSpec::Exempt),
    ("SCOPE_IDENTITY", NullSpec::Exempt),
    ("XACT_STATE", NullSpec::Exempt),
    ("@@IDENTITY", NullSpec::Exempt),
    ("@@ROWCOUNT", NullSpec::Exempt),
    ("@@TRANCOUNT", NullSpec::Exempt),
    ("@@ERROR", NullSpec::Exempt),
    ("@@SPID", NullSpec::Exempt),
    ("@@MAX_CONNECTIONS", NullSpec::Exempt),
    ("@@REMSERVER", NullSpec::Exempt),
    ("@@FETCH_STATUS", NullSpec::Exempt),
    ("@@NESTLEVEL", NullSpec::Exempt),
    ("@@OPTIONS", NullSpec::Exempt),
    ("@@MAX_PRECISION", NullSpec::Exempt),
    ("@@DATEFIRST", NullSpec::Exempt),
    ("@@MICROSOFTVERSION", NullSpec::Exempt),
    ("ERROR_MESSAGE", NullSpec::Exempt),
    ("ERROR_NUMBER", NullSpec::Exempt),
    ("ERROR_SEVERITY", NullSpec::Exempt),
    ("ERROR_STATE", NullSpec::Exempt),
    ("ERROR_PROCEDURE", NullSpec::Exempt),
    ("ERROR_LINE", NullSpec::Exempt),
    ("DB_NAME", NullSpec::Exempt),
    ("DB_ID", NullSpec::Exempt),
    ("SUSER_SNAME", NullSpec::Exempt),
    ("SUSER_ID", NullSpec::Exempt),
    ("SUSER_NAME", NullSpec::Exempt),
    ("SUSER_SID", NullSpec::Exempt),
    ("USER_NAME", NullSpec::Exempt),
    ("USER_ID", NullSpec::Exempt),
    ("USER_SID", NullSpec::Exempt),
    ("DATABASE_PRINCIPAL_ID", NullSpec::Exempt),
    ("DATABASE_PRINCIPAL_NAME", NullSpec::Exempt),
    ("APP_NAME", NullSpec::Exempt),
    ("HOST_NAME", NullSpec::Exempt),
    ("HOST_ID", NullSpec::Exempt),
    ("SYSTEM_USER", NullSpec::Exempt),
    ("SESSION_USER", NullSpec::Exempt),
    ("CURRENT_USER", NullSpec::Exempt),
    ("ORIGINAL_LOGIN", NullSpec::Exempt),
    ("SQL_VARIANT_PROPERTY", NullSpec::Exempt),
    ("XML_SCHEMA_NAMESPACE", NullSpec::Exempt),
    ("ORIGINAL_DB_NAME", NullSpec::Exempt),
    ("PROCID", NullSpec::Exempt),
    ("SERVERPROPERTY", NullSpec::Exempt),
    ("FULLTEXTSERVICEPROPERTY", NullSpec::Exempt),
    ("CONNECTIONPROPERTY", NullSpec::Exempt),
    ("COLLATIONPROPERTY", NullSpec::Exempt),
    ("SESSIONPROPERTY", NullSpec::Exempt),
    ("CONTEXT_INFO", NullSpec::Exempt),
    ("SESSION_CONTEXT", NullSpec::Exempt),
    ("IS_SRVROLEMEMBER", NullSpec::Exempt),
    ("IS_MEMBER", NullSpec::Exempt),
    ("PERMISSIONS", NullSpec::Exempt),
    ("HAS_DBACCESS", NullSpec::Exempt),
    ("HAS_PERMS_BY_NAME", NullSpec::Exempt),
    ("COLUMNS_UPDATED", NullSpec::Exempt),
    ("TRIGGER_NESTLEVEL", NullSpec::Exempt),
    ("EVENTDATA", NullSpec::Exempt),
    ("APPLOCK_MODE", NullSpec::Exempt),
    ("APPLOCK_TEST", NullSpec::Exempt),
    ("__TRIM_COMMA", NullSpec::Exempt),
    ("__TRIM_MODE_LTRIM", NullSpec::Exempt),
    ("__TRIM_MODE_RTRIM", NullSpec::Exempt),
    ("__TRIM_MODE_TRIM", NullSpec::Exempt),
];

#[test]
fn matrix_01_builtin_scalar_null_propagation_and_registry_completeness() {
    // 1. Registry completeness guard: every registered scalar builtin must be classified.
    let classified: HashSet<&str> = BUILTIN_NULL_MATRIX.iter().map(|(n, _)| *n).collect();
    let registered = registered_builtin_scalar_names();
    let missing: Vec<&str> = registered
        .iter()
        .copied()
        .filter(|n| !classified.contains(n))
        .collect();
    assert!(
        missing.is_empty(),
        "Unclassified built-in scalar functions (add them to BUILTIN_NULL_MATRIX): {missing:?}"
    );

    // 2. Strict NULL propagation across every classified argument position.
    let engine = Engine::with_version(tsql_lite_core::SqlServerVersion::Sql2025);
    let mut failures = Vec::new();
    for (name, spec) in BUILTIN_NULL_MATRIX {
        let NullSpec::Strict {
            sample_args,
            strict_positions,
        } = spec
        else {
            continue;
        };
        for &pos in *strict_positions {
            let mut args: Vec<&str> = sample_args.to_vec();
            args[pos] = "NULL";
            let sql = format!("SELECT {}({});", name, args.join(", "));
            match exec_batch(&engine, &sql) {
                Ok(Some(qr)) => {
                    if !qr.rows[0][0].is_null() {
                        failures.push(format!("{sql} -> {:?} (expected NULL)", qr.rows[0][0]));
                    }
                }
                Ok(None) => failures.push(format!("{sql} -> no result set")),
                Err(e) => failures.push(format!("{sql} -> {e}")),
            }
        }
    }
    assert!(
        failures.is_empty(),
        "Built-in scalar NULL propagation failures:\n{}",
        failures.join("\n")
    );

    // 3. Special NULL-handling semantics.
    let qr = exec_batch(
        &engine,
        "SELECT
             ISNULL(NULL, 'fallback') AS c_isnull,
             COALESCE(NULL, NULL, 42) AS c_coalesce,
             CONCAT('a', NULL, 'b') AS c_concat,
             CONCAT_WS(',', 'a', NULL, 'b') AS c_concat_ws,
             CONCAT_WS(NULL, 'a', 'b') AS c_concat_ws_null_sep,
             NULLIF(5, 5) AS c_nullif_eq,
             NULLIF(5, NULL) AS c_nullif_null,
             IIF(NULL = 1, 'yes', 'no') AS c_iif_unknown,
             CHOOSE(NULL, 'a', 'b') AS c_choose_null,
             GREATEST(1, NULL, 5) AS c_greatest,
             LEAST(1, NULL, 5) AS c_least,
             ISNUMERIC(NULL) AS c_isnumeric,
             ISDATE(NULL) AS c_isdate;",
    )
    .unwrap()
    .unwrap();
    let row = &qr.rows[0];
    assert_eq!(row[0].to_string_value(), "fallback");
    assert_eq!(row[1].to_integer_i64(), Some(42));
    assert_eq!(row[2].to_string_value(), "ab");
    assert_eq!(row[3].to_string_value(), "a,b");
    assert_eq!(row[4].to_string_value(), "ab");
    assert!(row[5].is_null());
    assert_eq!(row[6].to_integer_i64(), Some(5));
    assert_eq!(row[7].to_string_value(), "no");
    assert!(row[8].is_null());
    assert_eq!(row[9].to_integer_i64(), Some(5));
    assert_eq!(row[10].to_integer_i64(), Some(1));
    assert_eq!(row[11].to_integer_i64(), Some(0));
    assert_eq!(row[12].to_integer_i64(), Some(0));
}

// ============================================================================
// Matrix 2: DML x Type-Coercion Cross-Path Consistency Matrix
// ============================================================================

#[test]
fn matrix_02_dml_type_coercion_cross_path_consistency() {
    struct Case {
        label: &'static str,
        src_type: &'static str,
        dst_type: &'static str,
        literal: &'static str,
    }

    let cases = [
        Case {
            label: "dec_13_4_to_18_6",
            src_type: "DECIMAL(13, 4)",
            dst_type: "DECIMAL(18, 6)",
            literal: "5000.00",
        },
        Case {
            label: "dec_18_6_to_18_2",
            src_type: "DECIMAL(18, 6)",
            dst_type: "DECIMAL(18, 2)",
            literal: "123.456789",
        },
        Case {
            label: "int_to_dec_10_4",
            src_type: "INT",
            dst_type: "DECIMAL(10, 4)",
            literal: "42",
        },
        Case {
            label: "varchar_to_int",
            src_type: "VARCHAR(20)",
            dst_type: "INT",
            literal: "'987'",
        },
        Case {
            label: "varchar_to_dec_12_3",
            src_type: "VARCHAR(20)",
            dst_type: "DECIMAL(12, 3)",
            literal: "'12.5'",
        },
        Case {
            label: "nvarchar_to_char_8",
            src_type: "NVARCHAR(20)",
            dst_type: "CHAR(8)",
            literal: "N'abc'",
        },
        Case {
            label: "datetime2_to_date",
            src_type: "DATETIME2(0)",
            dst_type: "DATE",
            literal: "'2025-07-19 14:30:00'",
        },
        Case {
            label: "varchar_to_xml",
            src_type: "VARCHAR(100)",
            dst_type: "XML",
            literal: "'<Box  id = ''1'' />'",
        },
    ];

    for case in cases {
        let engine = Engine::new();
        let setup_tables = format!(
            "CREATE TABLE dbo.Src (Id INT, Val {src});
             INSERT INTO dbo.Src VALUES (1, {lit});
             CREATE TABLE dbo.T_Values (Id INT, Val {dst});
             CREATE TABLE dbo.T_Select (Id INT, Val {dst});
             CREATE TABLE dbo.T_Exec   (Id INT, Val {dst});
             CREATE TABLE dbo.T_Update (Id INT, Val {dst});
             CREATE TABLE dbo.T_MergeI (Id INT, Val {dst});
             CREATE TABLE dbo.T_MergeU (Id INT, Val {dst});",
            src = case.src_type,
            dst = case.dst_type,
            lit = case.literal,
        );
        exec_batch(&engine, &setup_tables)
            .unwrap_or_else(|e| panic!("case '{}' setup tables failed: {e}", case.label));
        exec_batch(
            &engine,
            "CREATE PROCEDURE dbo.usp_EmitSrc AS BEGIN SELECT 1 AS Id, Val FROM dbo.Src; END;",
        )
        .unwrap_or_else(|e| panic!("case '{}' setup proc failed: {e}", case.label));
        let dml = format!(
            "INSERT INTO dbo.T_Values VALUES (1, {lit});
             INSERT INTO dbo.T_Select SELECT Id, Val FROM dbo.Src;
             INSERT INTO dbo.T_Exec EXEC dbo.usp_EmitSrc;

             INSERT INTO dbo.T_Update VALUES (1, NULL);
             UPDATE t SET t.Val = s.Val FROM dbo.T_Update t JOIN dbo.Src s ON s.Id = t.Id;

             MERGE INTO dbo.T_MergeI AS tgt
             USING dbo.Src AS src ON tgt.Id = src.Id
             WHEN NOT MATCHED THEN INSERT (Id, Val) VALUES (src.Id, src.Val);

             INSERT INTO dbo.T_MergeU VALUES (1, NULL);
             MERGE INTO dbo.T_MergeU AS tgt
             USING dbo.Src AS src ON tgt.Id = src.Id
             WHEN MATCHED THEN UPDATE SET tgt.Val = src.Val;",
            lit = case.literal,
        );
        exec_batch(&engine, &dml)
            .unwrap_or_else(|e| panic!("case '{}' dml failed: {e}", case.label));

        let read_val = |tbl: &str| -> Value {
            let qr = engine
                .query(&format!("SELECT Val FROM dbo.{tbl} WHERE Id = 1;"))
                .unwrap();
            qr.rows[0][0].clone()
        };

        let v_values = read_val("T_Values");
        let v_select = read_val("T_Select");
        let v_exec = read_val("T_Exec");
        let v_update = read_val("T_Update");
        let v_merge_i = read_val("T_MergeI");
        let v_merge_u = read_val("T_MergeU");

        assert_eq!(
            v_select, v_values,
            "case '{}': INSERT..SELECT ({v_select:?}) != INSERT..VALUES ({v_values:?})",
            case.label
        );
        assert_eq!(
            v_exec, v_values,
            "case '{}': INSERT..EXEC ({v_exec:?}) != INSERT..VALUES ({v_values:?})",
            case.label
        );
        assert_eq!(
            v_update, v_values,
            "case '{}': UPDATE..FROM ({v_update:?}) != INSERT..VALUES ({v_values:?})",
            case.label
        );
        assert_eq!(
            v_merge_i, v_values,
            "case '{}': MERGE INSERT ({v_merge_i:?}) != INSERT..VALUES ({v_values:?})",
            case.label
        );
        assert_eq!(
            v_merge_u, v_values,
            "case '{}': MERGE UPDATE ({v_merge_u:?}) != INSERT..VALUES ({v_values:?})",
            case.label
        );
    }
}

// ============================================================================
// Matrix 3: Constraint Cardinality Matrix (1-col, 2-col, 3-col)
// ============================================================================

#[test]
fn matrix_03_constraint_cardinality_1_2_3_columns() {
    for arity in 1usize..=3 {
        let cols_ddl: Vec<String> = (1..=arity).map(|i| format!("K{i} INT NOT NULL")).collect();
        let key_list: Vec<String> = (1..=arity).map(|i| format!("K{i}")).collect();
        let key_csv = key_list.join(", ");

        // Build rows that repeat every individual column when arity >= 2, while every tuple is distinct.
        let mut distinct_tuples: Vec<Vec<i32>> = vec![vec![1; arity]];
        for pos in 0..arity {
            let mut row = vec![1; arity];
            row[pos] = 2;
            distinct_tuples.push(row);
        }
        let format_row = |id: usize, vals: &[i32]| -> String {
            let mut parts = vec![id.to_string()];
            parts.extend(vals.iter().map(ToString::to_string));
            format!("({})", parts.join(", "))
        };
        let insert_values: Vec<String> = distinct_tuples
            .iter()
            .enumerate()
            .map(|(i, t)| format_row(i + 1, t))
            .collect();
        let dup_row = format_row(99, &distinct_tuples[0]);

        // --- 3a. PRIMARY KEY ---
        {
            let engine = Engine::new();
            let ddl = format!(
                "CREATE TABLE dbo.T_Pk (RowId INT NOT NULL, {cols}, CONSTRAINT PK_T PRIMARY KEY ({key_csv}));",
                cols = cols_ddl.join(", "),
            );
            exec_batch(&engine, &ddl).unwrap();
            exec_batch(
                &engine,
                &format!(
                    "INSERT INTO dbo.T_Pk (RowId, {key_csv}) VALUES {};",
                    insert_values.join(", ")
                ),
            )
            .unwrap_or_else(|e| panic!("PK arity={arity} distinct insert failed: {e}"));

            assert!(
                exec_batch(
                    &engine,
                    &format!("INSERT INTO dbo.T_Pk (RowId, {key_csv}) VALUES {dup_row};")
                )
                .is_err(),
                "PK arity={arity} duplicate INSERT must fail"
            );
            if arity >= 2 {
                assert!(
                    exec_batch(&engine, "UPDATE dbo.T_Pk SET K1 = 1 WHERE RowId = 2;").is_err(),
                    "PK arity={arity} duplicate UPDATE must fail"
                );
            }
        }

        // --- 3b. UNIQUE constraint (nullable cols when arity >= 2 to test NULL tuple rules too) ---
        {
            let engine = Engine::new();
            let nullable_cols: Vec<String> =
                (1..=arity).map(|i| format!("K{i} INT NULL")).collect();
            let ddl = format!(
                "CREATE TABLE dbo.T_Uq (RowId INT PRIMARY KEY, {cols}, CONSTRAINT UQ_T UNIQUE ({key_csv}));",
                cols = nullable_cols.join(", "),
            );
            exec_batch(&engine, &ddl).unwrap();
            exec_batch(
                &engine,
                &format!(
                    "INSERT INTO dbo.T_Uq (RowId, {key_csv}) VALUES {};",
                    insert_values.join(", ")
                ),
            )
            .unwrap_or_else(|e| panic!("UNIQUE arity={arity} distinct insert failed: {e}"));

            assert!(
                exec_batch(
                    &engine,
                    &format!("INSERT INTO dbo.T_Uq (RowId, {key_csv}) VALUES {dup_row};")
                )
                .is_err(),
                "UNIQUE arity={arity} duplicate INSERT must fail"
            );
            if arity >= 2 {
                assert!(
                    exec_batch(&engine, "UPDATE dbo.T_Uq SET K1 = 1 WHERE RowId = 2;").is_err(),
                    "UNIQUE arity={arity} duplicate UPDATE must fail"
                );
                // SQL Server UNIQUE with NULL: (10, NULL, ...) and (20, NULL, ...) are distinct;
                // a second (10, NULL, ...) collides.
                let nulls = vec!["NULL"; arity - 1].join(", ");
                exec_batch(
                    &engine,
                    &format!(
                        "INSERT INTO dbo.T_Uq (RowId, {key_csv}) VALUES (50, 10, {nulls}), (51, 20, {nulls});"
                    ),
                )
                .unwrap_or_else(|e| panic!("UNIQUE arity={arity} distinct NULL tuples failed: {e}"));
                assert!(
                    exec_batch(
                        &engine,
                        &format!(
                            "INSERT INTO dbo.T_Uq (RowId, {key_csv}) VALUES (52, 10, {nulls});"
                        )
                    )
                    .is_err(),
                    "UNIQUE arity={arity} duplicate (10, NULL...) tuple must fail"
                );

                // DROP CONSTRAINT lifts composite UNIQUE enforcement.
                exec_batch(&engine, "ALTER TABLE dbo.T_Uq DROP CONSTRAINT UQ_T;").unwrap();
                exec_batch(
                    &engine,
                    &format!("INSERT INTO dbo.T_Uq (RowId, {key_csv}) VALUES {dup_row};"),
                )
                .unwrap_or_else(|e| panic!("UNIQUE arity={arity} post-drop insert failed: {e}"));
            }
        }

        // --- 3c. UNIQUE INDEX ---
        {
            let engine = Engine::new();
            let ddl = format!(
                "CREATE TABLE dbo.T_Ux (RowId INT PRIMARY KEY, {cols});
                 CREATE UNIQUE INDEX UX_T ON dbo.T_Ux ({key_csv});",
                cols = cols_ddl.join(", "),
            );
            exec_batch(&engine, &ddl).unwrap();
            exec_batch(
                &engine,
                &format!(
                    "INSERT INTO dbo.T_Ux (RowId, {key_csv}) VALUES {};",
                    insert_values.join(", ")
                ),
            )
            .unwrap_or_else(|e| panic!("UNIQUE INDEX arity={arity} distinct insert failed: {e}"));
            assert!(
                exec_batch(
                    &engine,
                    &format!("INSERT INTO dbo.T_Ux (RowId, {key_csv}) VALUES {dup_row};")
                )
                .is_err(),
                "UNIQUE INDEX arity={arity} duplicate INSERT must fail"
            );
        }

        // --- 3d. FOREIGN KEY ---
        {
            let engine = Engine::new();
            let parent_ddl = format!(
                "CREATE TABLE dbo.T_Parent ({cols}, CONSTRAINT PK_Parent PRIMARY KEY ({key_csv}));",
                cols = cols_ddl.join(", "),
            );
            let child_cols: Vec<String> = (1..=arity).map(|i| format!("K{i} INT NULL")).collect();
            let child_ddl = format!(
                "CREATE TABLE dbo.T_Child (
                     RowId INT PRIMARY KEY,
                     {cols},
                     CONSTRAINT FK_Child FOREIGN KEY ({key_csv}) REFERENCES dbo.T_Parent ({key_csv})
                 );",
                cols = child_cols.join(", "),
            );
            exec_batch(&engine, &parent_ddl).unwrap();
            exec_batch(&engine, &child_ddl).unwrap();

            let p_vals = distinct_tuples[0]
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            exec_batch(
                &engine,
                &format!("INSERT INTO dbo.T_Parent ({key_csv}) VALUES ({p_vals});"),
            )
            .unwrap();
            // Valid parent match succeeds.
            exec_batch(
                &engine,
                &format!("INSERT INTO dbo.T_Child (RowId, {key_csv}) VALUES (1, {p_vals});"),
            )
            .unwrap();
            // Orphan child fails.
            let orphan = vec!["999"; arity].join(", ");
            assert!(
                exec_batch(
                    &engine,
                    &format!("INSERT INTO dbo.T_Child (RowId, {key_csv}) VALUES (2, {orphan});")
                )
                .is_err(),
                "FK arity={arity} orphan INSERT must fail"
            );
            // SQL Server MATCH SIMPLE: any NULL in composite FK bypasses check.
            if arity >= 2 {
                let partial_null = format!("999, {}", vec!["NULL"; arity - 1].join(", "));
                exec_batch(
                    &engine,
                    &format!(
                        "INSERT INTO dbo.T_Child (RowId, {key_csv}) VALUES (3, {partial_null});"
                    ),
                )
                .unwrap_or_else(|e| panic!("FK arity={arity} partial-NULL insert failed: {e}"));
            }
            // DROP CONSTRAINT lifts FK check.
            exec_batch(&engine, "ALTER TABLE dbo.T_Child DROP CONSTRAINT FK_Child;").unwrap();
            exec_batch(
                &engine,
                &format!("INSERT INTO dbo.T_Child (RowId, {key_csv}) VALUES (4, {orphan});"),
            )
            .unwrap();
        }
    }
}

// ============================================================================
// Matrix 4: Serialization & Canonicalization Matrix
// ============================================================================

#[test]
fn matrix_04_serialization_and_canonicalization() {
    let engine = Engine::new();

    let xml_cases = [
        ("<Empty />", "<Empty/>"),
        ("<Empty   />", "<Empty/>"),
        (
            "<Item  id = '7'  flag = \"true\"  />",
            "<Item id=\"7\" flag=\"true\"/>",
        ),
        (
            "<Root><Child>text</Child></Root >",
            "<Root><Child>text</Child></Root>",
        ),
        (
            "<Tag msg='say \"hi\"' />",
            "<Tag msg=\"say &quot;hi&quot;\"/>",
        ),
        ("<A /><B />", "<A/><B/>"),
        ("<!-- note --><X />", "<!-- note --><X/>"),
        (
            "<Raw><![CDATA[<not a tag />]]></Raw>",
            "<Raw><![CDATA[<not a tag />]]></Raw>",
        ),
    ];

    for (raw, expected) in xml_cases {
        let escaped = raw.replace('\'', "''");
        let sql = format!("SELECT CAST(CAST('{escaped}' AS XML) AS NVARCHAR(MAX));");
        let qr = exec_batch(&engine, &sql).unwrap().unwrap();
        assert_eq!(
            qr.rows[0][0],
            Value::NVarChar(expected.to_string()),
            "XML canonicalization mismatch for input: {raw}"
        );
    }

    // VARBINARY -> XML round-trip canonicalization
    let qr = exec_batch(
        &engine,
        "SELECT CAST(CAST(CAST('<Bin />' AS VARBINARY(MAX)) AS XML) AS NVARCHAR(MAX));",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr.rows[0][0], Value::NVarChar("<Bin/>".into()));

    // DECIMAL formatting preserves declared scale
    let qr = exec_batch(
        &engine,
        "SELECT
             CAST(CAST(5000 AS DECIMAL(18, 6)) AS VARCHAR(30)) AS d6,
             CAST(CAST(12.3456 AS DECIMAL(10, 2)) AS VARCHAR(30)) AS d2,
             CAST(CAST('2025-07-19' AS DATE) AS VARCHAR(30)) AS dt;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr.rows[0][0], Value::VarChar("5000.000000".into()));
    assert_eq!(qr.rows[0][1], Value::VarChar("12.35".into()));
    assert_eq!(qr.rows[0][2], Value::VarChar("2025-07-19".into()));
}

// ============================================================================
// Matrix 5: Routine Composition Matrix (Scalar, Inline TVF, Inline-CTE TVF, MSTVF)
// ============================================================================

#[test]
fn matrix_05_routine_composition_default_apply_and_multi_rs() {
    let engine = Engine::new();

    exec_batch(
        &engine,
        "CREATE TABLE dbo.Groups (GroupId INT, Tag VARCHAR(10));
         CREATE TABLE dbo.Entries (GroupId INT, Amount INT);
         INSERT INTO dbo.Groups VALUES (1, 'A'), (2, 'B'), (3, 'C');
         INSERT INTO dbo.Entries VALUES (1, 10), (1, 20), (2, 5);

         CREATE FUNCTION dbo.Fn_Scale(@v INT, @mult INT = 2)
         RETURNS INT
         AS BEGIN RETURN @v * @mult; END;

         CREATE FUNCTION dbo.Fn_Inline(@gid INT, @minAmt INT = 1)
         RETURNS TABLE
         AS RETURN (
             SELECT GroupId, Amount FROM dbo.Entries
             WHERE GroupId = @gid AND Amount >= @minAmt
         );

         CREATE FUNCTION dbo.Fn_InlineCte(@gid INT, @minAmt INT = 1)
         RETURNS TABLE
         AS RETURN (
             WITH Scoped AS (
                 SELECT GroupId, Amount FROM dbo.Entries
                 WHERE GroupId = @gid AND Amount >= @minAmt
             )
             SELECT GroupId, SUM(Amount) AS SumAmt
             FROM Scoped
             GROUP BY GroupId
         );

         CREATE FUNCTION dbo.Fn_MultiStmt(@gid INT, @prefix VARCHAR(10) = 'G')
         RETURNS @out TABLE (GroupId INT, Code VARCHAR(20))
         AS
         BEGIN
             IF EXISTS (SELECT 1 FROM dbo.Entries WHERE GroupId = @gid)
                 INSERT INTO @out VALUES (@gid, @prefix + '-' + CAST(@gid AS VARCHAR(10)));
             RETURN;
         END;

         CREATE PROCEDURE dbo.usp_MatrixBundle
         AS
         BEGIN
             SET NOCOUNT ON;
             -- RS1: scalar UDF with DEFAULT arg
             SELECT g.GroupId, dbo.Fn_Scale(g.GroupId, DEFAULT) AS Scaled
             FROM dbo.Groups g
             ORDER BY g.GroupId;

             -- RS2: CROSS APPLY onto Inline-CTE TVF with DEFAULT arg
             SELECT g.GroupId, c.SumAmt
             FROM dbo.Groups g
             CROSS APPLY (
                 SELECT SumAmt FROM dbo.Fn_InlineCte(g.GroupId, DEFAULT)
             ) c
             ORDER BY g.GroupId;

             -- RS3: OUTER APPLY onto Multi-Statement TVF with DEFAULT arg (group 3 has NULL Code)
             SELECT g.GroupId, m.Code
             FROM dbo.Groups g
             OUTER APPLY (
                 SELECT Code FROM dbo.Fn_MultiStmt(g.GroupId, DEFAULT)
             ) m
             ORDER BY g.GroupId;
         END;",
    )
    .unwrap();

    // Direct calls with DEFAULT vs explicit args for all 4 routine kinds.
    let qr = engine
        .query("SELECT dbo.Fn_Scale(7, DEFAULT), dbo.Fn_Scale(7, 3);")
        .unwrap();
    assert_eq!(qr.rows[0][0].to_integer_i64(), Some(14));
    assert_eq!(qr.rows[0][1].to_integer_i64(), Some(21));

    let qr = engine
        .query("SELECT Amount FROM dbo.Fn_Inline(1, DEFAULT) ORDER BY Amount;")
        .unwrap();
    assert_eq!(qr.rows, vec![vec![Value::Int(10)], vec![Value::Int(20)]]);

    let qr = engine
        .query("SELECT SumAmt FROM dbo.Fn_InlineCte(1, DEFAULT);")
        .unwrap();
    assert_eq!(qr.rows[0][0].to_integer_i64(), Some(30));

    let qr = engine
        .query("SELECT Code FROM dbo.Fn_MultiStmt(2, DEFAULT);")
        .unwrap();
    assert_eq!(qr.rows, vec![vec![Value::VarChar("G-2".into())]]);

    // Multi-RS stored procedure with CROSS APPLY + OUTER APPLY onto CTE & Multi-Stmt TVFs.
    let stmts = parse_batch("EXEC dbo.usp_MatrixBundle;").unwrap();
    let results = engine.execute_batch_all_results(stmts).unwrap();
    assert_eq!(
        results.len(),
        3,
        "expected exactly 3 result sets (no TVF sink leakage), got {}",
        results.len()
    );

    assert_eq!(results[0].rows.len(), 3);
    assert_eq!(results[0].rows[2][1].to_integer_i64(), Some(6));

    assert_eq!(results[1].rows.len(), 2);
    assert_eq!(results[1].rows[0][0].to_integer_i64(), Some(1));
    assert_eq!(results[1].rows[0][1].to_integer_i64(), Some(30));
    assert_eq!(results[1].rows[1][0].to_integer_i64(), Some(2));
    assert_eq!(results[1].rows[1][1].to_integer_i64(), Some(5));

    assert_eq!(results[2].rows.len(), 3);
    assert_eq!(results[2].rows[0][1], Value::VarChar("G-1".into()));
    assert_eq!(results[2].rows[1][1], Value::VarChar("G-2".into()));
    assert!(results[2].rows[2][1].is_null());
}

// ============================================================================
// Matrix 6: @@ROWCOUNT Statement Semantics Matrix
//
// Verifies SQL Server's exact @@ROWCOUNT transitions across every statement
// category:
//   - DML / SELECT (including top-level read-only fast path) -> rows affected/read
//   - Simple assignment (`SET @v = ...`, `SELECT @v = expr` without FROM,
//     `DECLARE @v <ty> = expr`, `RETURN <expr>`, successful `FETCH`) -> 1
//   - Control-flow / non-row statements (`IF`, `WHILE`, bare `RETURN`, `PRINT`,
//     `SET <option>`, `SET IDENTITY_INSERT`, `USE`, `RAISERROR` severity <= 10,
//     `BEGIN/SAVE/COMMIT/ROLLBACK TRAN`, `END TRY`, entering/exiting `CATCH`,
//     DDL / `TRUNCATE`, `OPEN`/`CLOSE`/`DEALLOCATE` cursor, EOF `FETCH`) -> 0
//   - Preserving statements (`DECLARE @v <ty>` without initializer,
//     `DECLARE @tv TABLE`, `DECLARE CURSOR`, `BEGIN...END` wrapper, `GOTO`,
//     labels, `BREAK`, `EXEC` when callee leaves @@ROWCOUNT untouched)
// ============================================================================

#[test]
fn matrix_rowcount_statement_semantics() {
    let engine = Engine::new();
    exec_batch(
        &engine,
        "CREATE TABLE dbo.RcItems (Id INT PRIMARY KEY, Status VARCHAR(20));
         INSERT INTO dbo.RcItems VALUES (1, 'ACTIVE'), (2, 'ACTIVE'), (3, 'OTHER');",
    )
    .unwrap();

    for proc_sql in [
        "CREATE PROCEDURE dbo.usp_DeleteItemsByStatus
             @targetStatus VARCHAR(20)
         AS
         BEGIN
             SET NOCOUNT ON;
             DECLARE @status VARCHAR(20) = 'DELETED';

             UPDATE dbo.RcItems
             SET Status = 'REMOVED'
             WHERE Status = @targetStatus;

             IF @@ROWCOUNT = 0
             BEGIN
                 SET @status = 'NOT_FOUND';
             END;

             SELECT @@ROWCOUNT AS AffectedCount, @status AS OpStatus;
         END;",
        "CREATE PROCEDURE dbo.usp_RetExpr AS
         BEGIN
             SELECT Id FROM dbo.RcItems;
             RETURN 5;
         END;",
        "CREATE PROCEDURE dbo.usp_RetRowcount AS
         BEGIN
             SELECT Id FROM dbo.RcItems;
             RETURN @@ROWCOUNT;
         END;",
        "CREATE PROCEDURE dbo.usp_RetBare AS
         BEGIN
             SELECT Id FROM dbo.RcItems;
             RETURN;
         END;",
        "CREATE PROCEDURE dbo.usp_NoReturn AS
         BEGIN
             SELECT Id FROM dbo.RcItems;
         END;",
        "CREATE PROCEDURE dbo.usp_EmptyProc AS
         BEGIN
             DECLARE @unused INT;
         END;",
    ] {
        exec_batch(&engine, proc_sql).unwrap();
    }

    // 1. Canonical IF @@ROWCOUNT = 0 pattern without saving @@ROWCOUNT first:
    //    - UPDATE hits 2 rows -> IF evaluates false and resets @@ROWCOUNT = 0 -> (0, 'DELETED')
    //    - UPDATE hits 0 rows -> IF evaluates true, SET @status sets @@ROWCOUNT = 1 -> (1, 'NOT_FOUND')
    let qr_hit = engine
        .query("EXEC dbo.usp_DeleteItemsByStatus @targetStatus = 'ACTIVE';")
        .unwrap();
    assert_eq!(qr_hit.rows[0][0].to_integer_i64(), Some(0));
    assert_eq!(qr_hit.rows[0][1], Value::VarChar("DELETED".into()));

    let qr_miss = engine
        .query("EXEC dbo.usp_DeleteItemsByStatus @targetStatus = 'MISSING';")
        .unwrap();
    assert_eq!(qr_miss.rows[0][0].to_integer_i64(), Some(1));
    assert_eq!(qr_miss.rows[0][1], Value::VarChar("NOT_FOUND".into()));

    // 2. Top-level read-only SELECT fast path updates @@ROWCOUNT
    let qr = exec_batch(
        &engine,
        "SELECT Id FROM dbo.RcItems;
         SELECT @@ROWCOUNT AS rc;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr.rows[0][0].to_integer_i64(), Some(3));

    // 3. Full statement-category transition matrix in a single batch
    let qr = exec_batch(
        &engine,
        "DECLARE @inside_if INT, @cap_decl INT, @cap_set INT, @cap_sel INT,
                     @inside_while INT, @inside_try INT, @inside_catch INT,
                     @after_if_false INT, @after_decl_noinit INT, @after_decl_init INT,
                     @after_decl_mixed INT, @after_decl_init_then_noinit INT,
                     @after_decl_tv INT, @after_set INT, @after_sel_nofrom INT,
                     @after_print INT, @after_set_opt INT, @after_begin_tran INT,
                     @after_save_tran INT, @after_rollback_sp INT, @after_commit_tran INT,
                     @after_rollback_tran INT, @after_while_done INT, @after_while_false INT,
                     @after_while_break INT, @after_begin_end INT, @after_ddl_create INT,
                     @after_ddl_drop INT, @after_goto INT, @after_raiserror_warn INT,
                     @after_try_ok INT, @after_catch_done INT, @after_ret_bare INT,
                     @after_ret_expr INT, @ret_code_expr INT, @ret_code_rc INT,
                     @after_ret_rc INT, @after_noret INT, @after_empty_proc INT,
                     @after_decl_cur INT, @after_open_cur INT, @after_fetch_hit INT,
                     @after_fetch_eof INT, @after_close_cur INT, @after_dealloc_cur INT;

             -- IF (true branch sees 0 because IF condition evaluation already reset @@ROWCOUNT)
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             IF @@ROWCOUNT = 2 BEGIN SET @inside_if = @@ROWCOUNT; END;

             -- IF (false branch leaves 0)
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             IF @@ROWCOUNT = 0 BEGIN PRINT 'nope'; END;
             SET @after_if_false = @@ROWCOUNT;

             -- DECLARE without initializer preserves @@ROWCOUNT
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             DECLARE @plain INT;
             SET @after_decl_noinit = @@ROWCOUNT;

             -- DECLARE with initializer evaluates RHS first, then sets @@ROWCOUNT = 1
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             DECLARE @with_init INT = @@ROWCOUNT;
             SET @cap_decl = @with_init;
             SET @after_decl_init = @@ROWCOUNT;

             -- Multi-variable DECLARE (mixed) -> 1
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             DECLARE @m1 INT, @m2 INT = 7;
             SET @after_decl_mixed = @@ROWCOUNT;

             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             DECLARE @m3 INT = 7, @m4 INT;
             SET @after_decl_init_then_noinit = @@ROWCOUNT;

             -- DECLARE table variable preserves @@ROWCOUNT
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             DECLARE @tv TABLE (x INT);
             SET @after_decl_tv = @@ROWCOUNT;

             -- SET @var evaluates RHS first, then sets @@ROWCOUNT = 1
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             SET @cap_set = @@ROWCOUNT;
             SET @after_set = @@ROWCOUNT;

             -- SELECT @var = expr (no FROM) evaluates RHS first, then sets @@ROWCOUNT = 1
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             SELECT @cap_sel = @@ROWCOUNT;
             SET @after_sel_nofrom = @@ROWCOUNT;

             -- PRINT resets @@ROWCOUNT = 0
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             PRINT 'msg';
             SET @after_print = @@ROWCOUNT;

             -- SET <option> resets @@ROWCOUNT = 0
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             SET NOCOUNT ON;
             SET @after_set_opt = @@ROWCOUNT;

             -- Transaction statements reset @@ROWCOUNT = 0
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             BEGIN TRAN;
             SET @after_begin_tran = @@ROWCOUNT;
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             SAVE TRAN sp_rc;
             SET @after_save_tran = @@ROWCOUNT;
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             COMMIT TRAN;
             SET @after_commit_tran = @@ROWCOUNT;

             BEGIN TRAN;
             SAVE TRAN sp_rc2;
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             ROLLBACK TRAN sp_rc2;
             SET @after_rollback_sp = @@ROWCOUNT;
             COMMIT TRAN;

             BEGIN TRAN;
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             ROLLBACK TRAN;
             SET @after_rollback_tran = @@ROWCOUNT;

             -- WHILE resets @@ROWCOUNT = 0 on every condition check; BREAK preserves body @@ROWCOUNT
             DECLARE @i INT = 0;
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             WHILE @i < 1 BEGIN SET @inside_while = @@ROWCOUNT; SET @i = 1; END;
             SET @after_while_done = @@ROWCOUNT;

             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             WHILE 1 = 0 BEGIN SET @i = 2; END;
             SET @after_while_false = @@ROWCOUNT;

             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             WHILE 1 = 1 BEGIN UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2; BREAK; END;
             SET @after_while_break = @@ROWCOUNT;

             -- BEGIN ... END wrapper preserves inner @@ROWCOUNT
             BEGIN
                 UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             END;
             SET @after_begin_end = @@ROWCOUNT;

             -- DDL resets @@ROWCOUNT = 0
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             CREATE TABLE #rc_tmp (k INT);
             SET @after_ddl_create = @@ROWCOUNT;
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             DROP TABLE #rc_tmp;
             SET @after_ddl_drop = @@ROWCOUNT;

             -- GOTO / Label preserves @@ROWCOUNT
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             GOTO lbl_rc;
             lbl_rc:
             SET @after_goto = @@ROWCOUNT;

             -- RAISERROR warning (severity <= 10) resets @@ROWCOUNT = 0
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             RAISERROR('info', 10, 1);
             SET @after_raiserror_warn = @@ROWCOUNT;

             -- TRY/CATCH: inside TRY keeps rowcount; END TRY resets to 0; entering & exiting CATCH resets to 0
             BEGIN TRY
                 UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
                 SET @inside_try = @@ROWCOUNT;
                 UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             END TRY
             BEGIN CATCH
                 SET @inside_try = -1;
             END CATCH;
             SET @after_try_ok = @@ROWCOUNT;

             BEGIN TRY
                 UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
                 RAISERROR('boom', 16, 1);
             END TRY
             BEGIN CATCH
                 SET @inside_catch = @@ROWCOUNT;
                 UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             END CATCH;
             SET @after_catch_done = @@ROWCOUNT;

             -- EXEC & RETURN semantics
             EXEC dbo.usp_RetBare;
             SET @after_ret_bare = @@ROWCOUNT;

             EXEC @ret_code_expr = dbo.usp_RetExpr;
             SET @after_ret_expr = @@ROWCOUNT;

             EXEC @ret_code_rc = dbo.usp_RetRowcount;
             SET @after_ret_rc = @@ROWCOUNT;

             EXEC dbo.usp_NoReturn;
             SET @after_noret = @@ROWCOUNT;

             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             EXEC dbo.usp_EmptyProc;
             SET @after_empty_proc = @@ROWCOUNT;

             -- Cursor statements
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             DECLARE rc_cur CURSOR FOR SELECT Id FROM dbo.RcItems WHERE Id = 1;
             SET @after_decl_cur = @@ROWCOUNT;
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             OPEN rc_cur;
             SET @after_open_cur = @@ROWCOUNT;
             DECLARE @cid INT;
             FETCH NEXT FROM rc_cur INTO @cid;
             SET @after_fetch_hit = @@ROWCOUNT;
             FETCH NEXT FROM rc_cur INTO @cid;
             SET @after_fetch_eof = @@ROWCOUNT;
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             CLOSE rc_cur;
             SET @after_close_cur = @@ROWCOUNT;
             UPDATE dbo.RcItems SET Status = Status WHERE Id <= 2;
             DEALLOCATE rc_cur;
             SET @after_dealloc_cur = @@ROWCOUNT;

             SELECT
                 @inside_if, @after_if_false,
                 @after_decl_noinit, @cap_decl, @after_decl_init,
                 @after_decl_mixed, @after_decl_init_then_noinit, @after_decl_tv,
                 @cap_set, @after_set, @cap_sel, @after_sel_nofrom,
                 @after_print, @after_set_opt,
                 @after_begin_tran, @after_save_tran, @after_rollback_sp,
                 @after_commit_tran, @after_rollback_tran,
                 @inside_while, @after_while_done, @after_while_false, @after_while_break,
                 @after_begin_end, @after_ddl_create, @after_ddl_drop, @after_goto,
                 @after_raiserror_warn, @inside_try, @after_try_ok,
                 @inside_catch, @after_catch_done,
                 @after_ret_bare, @ret_code_expr, @after_ret_expr,
                 @ret_code_rc, @after_ret_rc, @after_noret, @after_empty_proc,
                 @after_decl_cur, @after_open_cur, @after_fetch_hit, @after_fetch_eof,
                 @after_close_cur, @after_dealloc_cur;",
    )
    .unwrap()
    .unwrap();

    let actual: Vec<i64> = qr.rows[0]
        .iter()
        .map(|v| v.to_integer_i64().unwrap_or(-999))
        .collect();
    let expected: Vec<(&str, i64)> = vec![
        ("inside_if", 0),
        ("after_if_false", 0),
        ("after_decl_noinit", 2),
        ("cap_decl", 2),
        ("after_decl_init", 1),
        ("after_decl_mixed", 1),
        ("after_decl_init_then_noinit", 1),
        ("after_decl_tv", 2),
        ("cap_set", 2),
        ("after_set", 1),
        ("cap_sel", 2),
        ("after_sel_nofrom", 1),
        ("after_print", 0),
        ("after_set_opt", 0),
        ("after_begin_tran", 0),
        ("after_save_tran", 0),
        ("after_rollback_sp", 0),
        ("after_commit_tran", 0),
        ("after_rollback_tran", 0),
        ("inside_while", 0),
        ("after_while_done", 0),
        ("after_while_false", 0),
        ("after_while_break", 2),
        ("after_begin_end", 2),
        ("after_ddl_create", 0),
        ("after_ddl_drop", 0),
        ("after_goto", 2),
        ("after_raiserror_warn", 0),
        ("inside_try", 2),
        ("after_try_ok", 0),
        ("inside_catch", 0),
        ("after_catch_done", 0),
        ("after_ret_bare", 0),
        ("ret_code_expr", 5),
        ("after_ret_expr", 1),
        ("ret_code_rc", 3),
        ("after_ret_rc", 1),
        ("after_noret", 3),
        ("after_empty_proc", 2),
        ("after_decl_cur", 2),
        ("after_open_cur", 0),
        ("after_fetch_hit", 1),
        ("after_fetch_eof", 0),
        ("after_close_cur", 0),
        ("after_dealloc_cur", 0),
    ];

    let mut mismatches = Vec::new();
    for (idx, (label, exp)) in expected.iter().enumerate() {
        if actual[idx] != *exp {
            mismatches.push(format!("{label}: expected {exp}, got {}", actual[idx]));
        }
    }
    assert!(
        mismatches.is_empty(),
        "@@ROWCOUNT statement semantics mismatches ({}):\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

// ============================================================================
// Matrix 7: BINARY / VARBINARY to Integer, BIT, and MONEY Cast Semantics
//
// Verifies SQL Server's exact big-endian rightmost-N-byte semantics:
//   - Payloads longer than the target width N silently truncate leading bytes
//     (e.g. 32-byte SHA2_256 HASHBYTES cast to BIGINT/INT/SMALLINT/TINYINT).
//   - Payloads shorter than N are left-zero-padded (no premature sign-extension:
//     CAST(0xFF AS INT) = 255, CAST(0xFFFFFFFF AS BIGINT) = 4294967295).
//   - Exact-width payloads reinterpret the rightmost N bytes directly as
//     u8 (TINYINT), i16 (SMALLINT), i32 (INT), i64 (BIGINT), scaled MONEY /
//     SMALLMONEY, and rightmost-1-byte != 0 (BIT).
//   - Empty 0x evaluates to 0 across all target types.
// ============================================================================

#[test]
fn matrix_binary_to_integer_and_money_casts() {
    let engine = Engine::new();

    // Scalar UDF hashing composite key with SHA2_256 and casting 32-byte digest to BIGINT.
    exec_batch(
        &engine,
        "CREATE FUNCTION dbo.udf_HashCompositeKey(@k1 NVARCHAR(50), @k2 NVARCHAR(50))
         RETURNS BIGINT
         AS
         BEGIN
             RETURN CAST(HASHBYTES('SHA2_256', LOWER(CONCAT(@k1, '|', @k2))) AS BIGINT);
         END;",
    )
    .unwrap();

    // 1. Wide SHA2_256 digests (>8 bytes) cast to all integer widths + scalar UDF invocation
    let qr = exec_batch(
        &engine,
        "SELECT
             CAST(HASHBYTES('SHA2_256', 'hello') AS BIGINT) AS sha256_hello_bigint,
             CAST(HASHBYTES('SHA2_256', 'hello') AS INT) AS sha256_hello_int,
             CAST(HASHBYTES('SHA2_256', 'hello') AS SMALLINT) AS sha256_hello_smallint,
             CAST(HASHBYTES('SHA2_256', 'hello') AS TINYINT) AS sha256_hello_tinyint,
             CAST(HASHBYTES('SHA2_256', '') AS BIGINT) AS sha256_empty_bigint,
             dbo.udf_HashCompositeKey(N'ALPHA', N'BETA') AS udf_hash_upper,
             dbo.udf_HashCompositeKey(N'alpha', N'beta') AS udf_hash_lower;",
    )
    .unwrap()
    .unwrap();

    assert_eq!(qr.rows[0][0], Value::BigInt(8_287_805_712_743_766_052));
    assert_eq!(qr.rows[0][1], Value::Int(-1_819_568_092));
    assert_eq!(qr.rows[0][2], Value::SmallInt(-26_588));
    assert_eq!(qr.rows[0][3], Value::TinyInt(36));
    assert_eq!(qr.rows[0][4], Value::BigInt(-6_587_190_536_697_628_587));
    // Case-insensitive composite key produces identical deterministic BIGINT hash.
    assert_eq!(qr.rows[0][5], qr.rows[0][6]);
    assert!(matches!(qr.rows[0][5], Value::BigInt(_)));

    // 2. Truncation (>N bytes), left-zero-padding (<N bytes), exact-width sign bits, and empty 0x
    let qr = exec_batch(
        &engine,
        "SELECT
             -- Truncation takes rightmost N bytes
             CAST(0x0102030405060708090A AS BIGINT),
             CAST(0x030405060708090A AS BIGINT),
             CAST(0x0102030405 AS INT),
             CAST(0x02030405 AS INT),
             CAST(0x010203 AS SMALLINT),
             CAST(0x0203 AS SMALLINT),
             CAST(0x01FF AS TINYINT),
             CAST(0xFF AS TINYINT),
             -- Short payloads are left-zero-padded (no sign-extension)
             CAST(0xFF AS SMALLINT),
             CAST(0xFF AS INT),
             CAST(0xFF AS BIGINT),
             CAST(0xFFFF AS INT),
             CAST(0xFFFF AS BIGINT),
             CAST(0xFFFFFFFF AS BIGINT),
             -- Exact-width negative/min values and high unsigned byte
             CAST(0xFFFFFFFFFFFFFFFF AS BIGINT),
             CAST(0x8000000000000000 AS BIGINT),
             CAST(0xFFFFFFFF AS INT),
             CAST(0x80000000 AS INT),
             CAST(0xFFFF AS SMALLINT),
             CAST(0x8000 AS SMALLINT),
             CAST(0x80 AS TINYINT),
             -- Empty 0x -> 0
             CAST(0x AS BIGINT),
             CAST(0x AS INT),
             CAST(0x AS SMALLINT),
             CAST(0x AS TINYINT);",
    )
    .unwrap()
    .unwrap();

    let expected: &[Value] = &[
        Value::BigInt(217_304_205_466_536_202),
        Value::BigInt(217_304_205_466_536_202),
        Value::Int(33_752_069),
        Value::Int(33_752_069),
        Value::SmallInt(515),
        Value::SmallInt(515),
        Value::TinyInt(255),
        Value::TinyInt(255),
        Value::SmallInt(255),
        Value::Int(255),
        Value::BigInt(255),
        Value::Int(65_535),
        Value::BigInt(65_535),
        Value::BigInt(4_294_967_295),
        Value::BigInt(-1),
        Value::BigInt(i64::MIN),
        Value::Int(-1),
        Value::Int(i32::MIN),
        Value::SmallInt(-1),
        Value::SmallInt(i16::MIN),
        Value::TinyInt(128),
        Value::BigInt(0),
        Value::Int(0),
        Value::SmallInt(0),
        Value::TinyInt(0),
    ];
    assert_eq!(qr.rows[0].as_slice(), expected);

    // 3. BIT (rightmost 1 byte != 0), MONEY (rightmost 8 bytes scaled 10^-4), SMALLMONEY (rightmost 4 bytes)
    let qr = exec_batch(
        &engine,
        "SELECT
             CAST(0x AS BIT),
             CAST(0x00 AS BIT),
             CAST(0x01 AS BIT),
             CAST(0xFF AS BIT),
             CAST(0x0100 AS BIT),
             CAST(0x0001 AS BIT),
             CAST(0x0100000000 AS BIT),
             CAST(0x000000000000000001 AS BIT),
             CAST(0x0000000000002710 AS MONEY),
             CAST(0x010000000000002710 AS MONEY),
             CAST(0x00002710 AS SMALLMONEY),
             CAST(0x0100002710 AS SMALLMONEY);",
    )
    .unwrap()
    .unwrap();

    let expected_misc: &[Value] = &[
        Value::Bit(false),
        Value::Bit(false),
        Value::Bit(true),
        Value::Bit(true),
        Value::Bit(false),
        Value::Bit(true),
        Value::Bit(false),
        Value::Bit(true),
        Value::Money(10_000),
        Value::Money(10_000),
        Value::SmallMoney(10_000),
        Value::SmallMoney(10_000),
    ];
    assert_eq!(qr.rows[0].as_slice(), expected_misc);
}

// ============================================================================
// Matrix 8: CAST / CONVERT Tier 1 & Tier 2 Parity Matrix
//
// Regression-pins all defects surfaced by the 1,235-cell SourceType x TargetType
// live SQL Server differential matrix:
//   - Exact 64-bit BIGINT literal precision above 2^53 (no f64 rounding)
//   - No panics on BIGINT -> SMALLMONEY / MONEY / DECIMAL / DATE / DATETIME overflow
//   - BIT(1) -> DECIMAL(18,2) = 1.00 (scaled by 10^scale) and BIT -> DATETIME
//   - Big-endian fixed-width numeric/BIT/FLOAT/MONEY/SMALLMONEY -> BINARY / VARBINARY
//   - Half-away-from-zero rounding on VARCHAR -> DECIMAL, MONEY -> INT, DATETIME -> INT,
//     and 30-second rounding on SMALLDATETIME
//   - VARBINARY(max_len) truncation on VARBINARY and VARCHAR sources
//   - CONVERT binary <-> hex styles (1, 2), money styles (0, 1, 2), and datetime styles
//     (0, 1, 23, 100, 101)
//   - Empty/whitespace string casts to FLOAT/MONEY/SMALLMONEY/TIME, strict VARCHAR -> BIT,
//     and UPPERCASE UNIQUEIDENTIFIER -> VARCHAR + mixed-endian UNIQUEIDENTIFIER -> BINARY
// ============================================================================

#[test]
fn matrix_cast_convert_tier1_tier2_parity() {
    let engine = Engine::new();

    // 1. Exact 64-bit BIGINT literals (> 2^53) never lose precision through f64
    let qr = exec_batch(
        &engine,
        "SELECT
             CAST(72623859790382856 AS BIGINT),
             CAST(CAST(72623859790382856 AS BIGINT) AS VARCHAR(40)),
             CAST(CAST(72623859790382856 AS BIGINT) AS BINARY(8)),
             CAST(CAST(72623859790382856 AS BIGINT) AS BINARY(4)),
             CAST(CAST(72623859790382856 AS BIGINT) AS VARBINARY(16));",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr.rows[0][0], Value::BigInt(72_623_859_790_382_856));
    assert_eq!(qr.rows[0][1], Value::VarChar("72623859790382856".into()));
    assert_eq!(qr.rows[0][2], Value::Binary(vec![1, 2, 3, 4, 5, 6, 7, 8]));
    assert_eq!(qr.rows[0][3], Value::Binary(vec![5, 6, 7, 8]));
    assert_eq!(
        qr.rows[0][4],
        Value::VarBinary(vec![1, 2, 3, 4, 5, 6, 7, 8])
    );

    // 2. Overflow casts return clean DbError (never panic)
    for overflow_sql in [
        "SELECT CAST(CAST(72623859790382856 AS BIGINT) AS SMALLMONEY)",
        "SELECT CAST(CAST(72623859790382856 AS BIGINT) AS MONEY)",
        "SELECT CAST(CAST(72623859790382856 AS BIGINT) AS DECIMAL(18,2))",
        "SELECT CAST(CAST(72623859790382856 AS BIGINT) AS DATE)",
        "SELECT CAST(CAST(72623859790382856 AS BIGINT) AS DATETIME)",
        "SELECT CAST(CAST(72623859790382856 AS BIGINT) AS DATETIME2(3))",
        "SELECT CAST(CAST(72623859790382856 AS BIGINT) AS SMALLDATETIME)",
        "SELECT CAST(CAST(16909060 AS INT) AS SMALLMONEY)",
        "SELECT CAST(CAST(-1 AS INT) AS SMALLDATETIME)",
    ] {
        assert!(
            exec_batch(&engine, overflow_sql).is_err(),
            "expected clean overflow error for: {overflow_sql}"
        );
    }

    // 3. BIT -> DECIMAL/BINARY/VARBINARY/DATETIME & integer/FLOAT/MONEY -> BINARY/VARBINARY
    let qr = exec_batch(
        &engine,
        "SELECT
             CAST(CAST(1 AS BIT) AS DECIMAL(18,2)),
             CAST(CAST(1 AS BIT) AS BINARY(4)),
             CAST(CAST(1 AS BIT) AS VARBINARY(16)),
             CAST(CAST(0 AS BIT) AS VARBINARY(16)),
             CAST(CAST(1 AS BIT) AS DATETIME),
             CAST(CAST(16909060 AS INT) AS BINARY(4)),
             CAST(CAST(-1 AS INT) AS BINARY(8)),
             CAST(CAST(-1 AS SMALLINT) AS VARBINARY(16)),
             CAST(CAST(255 AS TINYINT) AS VARBINARY(16)),
             CAST(CAST(12.5 AS FLOAT) AS BINARY(8)),
             CAST(CAST(12.3456 AS MONEY) AS BINARY(8)),
             CAST(CAST(12.3456 AS SMALLMONEY) AS VARBINARY(16));",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr.rows[0][0], Value::Decimal(100, 2));
    assert_eq!(qr.rows[0][1], Value::Binary(vec![0, 0, 0, 1]));
    assert_eq!(qr.rows[0][2], Value::VarBinary(vec![1]));
    assert_eq!(qr.rows[0][3], Value::VarBinary(vec![0]));
    assert_eq!(qr.rows[0][4].to_string_value(), "1900-01-02 00:00:00");
    assert_eq!(qr.rows[0][5], Value::Binary(vec![1, 2, 3, 4]));
    assert_eq!(
        qr.rows[0][6],
        Value::Binary(vec![0, 0, 0, 0, 255, 255, 255, 255])
    );
    assert_eq!(qr.rows[0][7], Value::VarBinary(vec![255, 255]));
    assert_eq!(qr.rows[0][8], Value::VarBinary(vec![255]));
    assert_eq!(qr.rows[0][9], Value::Binary(vec![64, 41, 0, 0, 0, 0, 0, 0]));
    assert_eq!(
        qr.rows[0][10],
        Value::Binary(vec![0, 0, 0, 0, 0, 1, 226, 64])
    );
    assert_eq!(qr.rows[0][11], Value::VarBinary(vec![0, 1, 226, 64]));

    // 4. Rounding & truncation rules
    let qr = exec_batch(
        &engine,
        "SELECT
             CAST('12.345' AS DECIMAL(18,2)),
             CAST('-12.345' AS DECIMAL(18,2)),
             CAST(CAST(-1.5000 AS MONEY) AS INT),
             CAST(CAST(-1.5000 AS MONEY) AS BIGINT),
             CAST(CAST('2025-06-15 14:30:45' AS DATETIME) AS INT),
             CAST(CAST('2025-06-15 14:30:45' AS DATETIME) AS BIGINT),
             CAST(CAST('2025-06-15 14:30:45' AS DATETIME) AS SMALLDATETIME),
             CAST('2025-06-15 14:30:45' AS SMALLDATETIME),
             DATALENGTH(CAST(HASHBYTES('SHA2_256', 'hello') AS VARBINARY(16))),
             DATALENGTH(CAST('12345678-1234-1234-1234-1234567890AB' AS VARBINARY(16)));",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr.rows[0][0], Value::Decimal(1235, 2));
    assert_eq!(qr.rows[0][1], Value::Decimal(-1235, 2));
    assert_eq!(qr.rows[0][2], Value::Int(-2));
    assert_eq!(qr.rows[0][3], Value::BigInt(-2));
    assert_eq!(qr.rows[0][4], Value::Int(45_822));
    assert_eq!(qr.rows[0][5], Value::BigInt(45_822));
    assert_eq!(qr.rows[0][6].to_string_value(), "2025-06-15 14:31:00");
    assert_eq!(qr.rows[0][7].to_string_value(), "2025-06-15 14:31:00");
    assert_eq!(qr.rows[0][8].to_integer_i64(), Some(16));
    assert_eq!(qr.rows[0][9].to_integer_i64(), Some(16));

    // 5. CONVERT binary <-> hex, money, and datetime style codes
    let qr = exec_batch(
        &engine,
        "SELECT
             CONVERT(VARCHAR(64), CAST(0x0102ABFF AS VARBINARY(16)), 1),
             CONVERT(VARCHAR(64), CAST(0x0102ABFF AS VARBINARY(16)), 2),
             CONVERT(VARBINARY(16), '0x0102ABFF', 1),
             CONVERT(VARBINARY(16), '0102ABFF', 2),
             CONVERT(VARCHAR(30), CAST(1234567.89 AS MONEY), 1),
             CONVERT(VARCHAR(30), CAST(1234567.89 AS MONEY), 2),
             CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 0),
             CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 1),
             CONVERT(VARCHAR(40), CAST('2025-06-15 14:30:45' AS DATETIME), 23);",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr.rows[0][0], Value::VarChar("0x0102ABFF".into()));
    assert_eq!(qr.rows[0][1], Value::VarChar("0102ABFF".into()));
    assert_eq!(
        qr.rows[0][2],
        Value::VarBinary(vec![0x01, 0x02, 0xAB, 0xFF])
    );
    assert_eq!(
        qr.rows[0][3],
        Value::VarBinary(vec![0x01, 0x02, 0xAB, 0xFF])
    );
    assert_eq!(qr.rows[0][4], Value::VarChar("1,234,567.89".into()));
    assert_eq!(qr.rows[0][5], Value::VarChar("1234567.8900".into()));
    assert_eq!(qr.rows[0][6], Value::VarChar("Jun 15 2025  2:30PM".into()));
    assert_eq!(qr.rows[0][7], Value::VarChar("06/15/25".into()));
    assert_eq!(qr.rows[0][8], Value::VarChar("2025-06-15".into()));

    // 6. Empty/whitespace string casts, strict VARCHAR -> BIT, and UUID uppercase + binary
    let qr = exec_batch(
        &engine,
        "SELECT
             CAST('' AS FLOAT),
             CAST('  42  ' AS FLOAT),
             CAST('' AS MONEY),
             CAST('' AS SMALLMONEY),
             CAST('' AS TIME(3)),
             CAST('2025-06-15 14:30:45' AS TIME(3)),
             CAST('TRUE' AS BIT),
             CAST('false' AS BIT),
             CAST('' AS BIT),
             CAST(CAST('12345678-1234-1234-1234-1234567890ab' AS UNIQUEIDENTIFIER) AS VARCHAR(40)),
             CAST(CAST('12345678-1234-1234-1234-1234567890AB' AS UNIQUEIDENTIFIER) AS VARBINARY(16));",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr.rows[0][0], Value::Float(0.0_f64.to_bits()));
    assert_eq!(qr.rows[0][1], Value::Float(42.0_f64.to_bits()));
    assert_eq!(qr.rows[0][2], Value::Money(0));
    assert_eq!(qr.rows[0][3], Value::SmallMoney(0));
    assert_eq!(qr.rows[0][4].to_string_value(), "00:00:00");
    assert_eq!(qr.rows[0][5].to_string_value(), "14:30:45");
    assert_eq!(qr.rows[0][6], Value::Bit(true));
    assert_eq!(qr.rows[0][7], Value::Bit(false));
    assert_eq!(qr.rows[0][8], Value::Bit(false));
    assert_eq!(
        qr.rows[0][9],
        Value::VarChar("12345678-1234-1234-1234-1234567890AB".into())
    );
    assert_eq!(
        qr.rows[0][10],
        Value::VarBinary(vec![
            120, 86, 52, 18, 52, 18, 52, 18, 18, 52, 18, 52, 86, 120, 144, 171
        ])
    );

    for bad_bit in [
        "SELECT CAST('hello' AS BIT)",
        "SELECT CAST('12.345' AS BIT)",
        "SELECT CAST('2025-06-15' AS BIT)",
    ] {
        assert!(
            exec_batch(&engine, bad_bit).is_err(),
            "expected conversion error for: {bad_bit}"
        );
    }
}

// ============================================================================
// Matrix 9: CREATE PROCEDURE Compile-Time Computed-Column Validation (Msg 271/213)
//           & OBJECT_ID(name, type) Strict Type Discrimination
// ============================================================================

#[test]
fn matrix_proc_computed_column_validation_and_object_id_type() {
    let engine = Engine::new();

    exec_batch(
        &engine,
        "CREATE TABLE dbo.CompItems (
             Id INT PRIMARY KEY,
             BaseVal INT NOT NULL,
             DerivedKey AS (BaseVal * 2) PERSISTED NOT NULL
         );",
    )
    .unwrap();
    exec_batch(
        &engine,
        "CREATE VIEW dbo.VwCompItems AS SELECT Id, DerivedKey FROM dbo.CompItems;",
    )
    .unwrap();
    exec_batch(
        &engine,
        "CREATE FUNCTION dbo.FnScalarSb(@x INT)
         RETURNS INT WITH SCHEMABINDING
         AS BEGIN RETURN @x * 2; END;",
    )
    .unwrap();
    exec_batch(
        &engine,
        "CREATE FUNCTION dbo.FnInlineSb(@id INT)
         RETURNS TABLE WITH SCHEMABINDING
         AS RETURN (SELECT Id, BaseVal FROM dbo.CompItems WHERE Id = @id);",
    )
    .unwrap();
    exec_batch(
        &engine,
        "CREATE FUNCTION dbo.FnInlineCte(@id INT)
         RETURNS TABLE
         AS RETURN (
             WITH Scoped AS (SELECT Id FROM dbo.CompItems WHERE Id = @id)
             SELECT Id FROM Scoped
         );",
    )
    .unwrap();
    exec_batch(
        &engine,
        "CREATE FUNCTION dbo.FnMultiTvf(@id INT)
         RETURNS @out TABLE (Id INT)
         AS BEGIN
             INSERT INTO @out SELECT Id FROM dbo.CompItems WHERE Id = @id;
             RETURN;
         END;",
    )
    .unwrap();
    exec_batch(
        &engine,
        "CREATE PROCEDURE dbo.usp_ValidRead AS
         BEGIN
             SELECT Id, DerivedKey FROM dbo.CompItems WHERE DerivedKey > 0;
             INSERT INTO dbo.CompItems (Id, BaseVal) VALUES (1, 10);
             INSERT INTO dbo.CompItems VALUES (2, 20);
         END;",
    )
    .unwrap();
    exec_batch(
        &engine,
        "CREATE TRIGGER dbo.trg_CompItems ON dbo.CompItems AFTER INSERT AS
         BEGIN SET NOCOUNT ON; END;",
    )
    .unwrap();
    exec_batch(&engine, "CREATE SEQUENCE dbo.SeqComp AS INT START WITH 1;").unwrap();
    exec_batch(&engine, "CREATE SYNONYM dbo.SynComp FOR dbo.CompItems;").unwrap();

    // 1. OBJECT_ID(name, type) strict type discrimination matrix
    let qr = exec_batch(
        &engine,
        "SELECT
             CASE WHEN OBJECT_ID('dbo.CompItems', 'U') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.CompItems', 'V') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.VwCompItems', 'V') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.VwCompItems', 'U') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.usp_ValidRead', 'P') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.usp_ValidRead', 'FN') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.FnScalarSb', 'FN') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.FnScalarSb', 'IF') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.FnScalarSb', 'TF') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.FnInlineSb', 'FN') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.FnInlineSb', 'IF') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.FnInlineSb', 'TF') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.FnInlineCte', 'IF') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.FnInlineCte', 'FN') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.FnMultiTvf', 'TF') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.FnMultiTvf', 'FN') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.FnMultiTvf', 'IF') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.trg_CompItems', 'TR') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.trg_CompItems', 'P') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.SeqComp', 'SO') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.SynComp', 'SN') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.FnInlineSb') IS NOT NULL THEN 1 ELSE 0 END,
             CASE WHEN OBJECT_ID('dbo.FnInlineSb', 'if ') IS NOT NULL THEN 1 ELSE 0 END;",
    )
    .unwrap()
    .unwrap();

    let expected_flags: Vec<i64> = vec![
        1, 0, // table U / V
        1, 0, // view V / U
        1, 0, // proc P / FN
        1, 0, 0, // scalar FN / IF / TF
        0, 1, 0, // inline TVF FN / IF / TF
        1, 0, // inline CTE TVF IF / FN
        1, 0, 0, // multi-stmt TVF TF / FN / IF
        1, 0, // trigger TR / P
        1, // sequence SO
        1, // synonym SN
        1, // omitted type matches
        1, // lowercase + trailing space matches
    ];
    let actual_flags: Vec<i64> = qr.rows[0]
        .iter()
        .map(|v| v.to_integer_i64().unwrap())
        .collect();
    assert_eq!(actual_flags, expected_flags);

    // 2. sys.objects accurately reports FN / IF / TF
    let qr = exec_batch(
        &engine,
        "SELECT name, RTRIM(type) FROM sys.objects
         WHERE name IN ('FnScalarSb', 'FnInlineSb', 'FnInlineCte', 'FnMultiTvf')
         ORDER BY name;",
    )
    .unwrap()
    .unwrap();
    let sys_types: Vec<(String, String)> = qr
        .rows
        .iter()
        .map(|r| (r[0].to_string_value(), r[1].to_string_value()))
        .collect();
    assert_eq!(
        sys_types,
        vec![
            ("FnInlineCte".to_string(), "IF".to_string()),
            ("FnInlineSb".to_string(), "IF".to_string()),
            ("FnMultiTvf".to_string(), "TF".to_string()),
            ("FnScalarSb".to_string(), "FN".to_string()),
        ]
    );

    // 3. Wrong OBJECT_ID type ('FN' for inline TVF) skips DROP FUNCTION, keeping SCHEMABINDING lock active
    exec_batch(
        &engine,
        "IF OBJECT_ID('dbo.FnInlineSb', 'FN') IS NOT NULL
             DROP FUNCTION dbo.FnInlineSb;",
    )
    .unwrap();
    assert!(
        exec_batch(&engine, "DROP TABLE dbo.CompItems;").is_err(),
        "DROP TABLE must still fail while schema-bound inline TVF dbo.FnInlineSb exists"
    );

    // 4. CREATE PROCEDURE compile-time computed-column validation (Msg 271 & Msg 213)
    for (label, sql) in [
        (
            "static_insert_computed",
            "CREATE PROCEDURE dbo.usp_Bad1 AS BEGIN
                 INSERT INTO dbo.CompItems (Id, BaseVal, DerivedKey) VALUES (1, 2, 4);
             END;",
        ),
        (
            "static_update_computed_direct",
            "CREATE PROCEDURE dbo.usp_Bad2 AS BEGIN
                 UPDATE dbo.CompItems SET DerivedKey = 4 WHERE Id = 1;
             END;",
        ),
        (
            "static_update_computed_aliased",
            "CREATE PROCEDURE dbo.usp_Bad3 AS BEGIN
                 UPDATE c SET c.DerivedKey = 4 FROM dbo.CompItems c WHERE c.Id = 1;
             END;",
        ),
        (
            "nested_if_try_computed",
            "CREATE PROCEDURE dbo.usp_Bad4 AS BEGIN
                 BEGIN TRY
                     IF 1 = 0
                         INSERT INTO dbo.CompItems (Id, BaseVal, DerivedKey) VALUES (1, 2, 4);
                 END TRY
                 BEGIN CATCH
                 END CATCH;
             END;",
        ),
        (
            "cte_insert_computed",
            "CREATE PROCEDURE dbo.usp_Bad5 AS BEGIN
                 WITH Src AS (SELECT 1 AS Id, 2 AS BaseVal, 4 AS DerivedKey)
                 INSERT INTO dbo.CompItems (Id, BaseVal, DerivedKey) SELECT Id, BaseVal, DerivedKey FROM Src;
             END;",
        ),
        (
            "merge_update_computed",
            "CREATE PROCEDURE dbo.usp_Bad6 AS BEGIN
                 MERGE INTO dbo.CompItems AS tgt
                 USING (SELECT 1 AS Id, 2 AS BaseVal) AS src ON tgt.Id = src.Id
                 WHEN MATCHED THEN UPDATE SET tgt.DerivedKey = 4;
             END;",
        ),
        (
            "merge_insert_computed",
            "CREATE PROCEDURE dbo.usp_Bad7 AS BEGIN
                 MERGE INTO dbo.CompItems AS tgt
                 USING (SELECT 1 AS Id, 2 AS BaseVal) AS src ON tgt.Id = src.Id
                 WHEN NOT MATCHED THEN INSERT (Id, BaseVal, DerivedKey) VALUES (src.Id, src.BaseVal, 4);
             END;",
        ),
    ] {
        let stmts = parse_batch(sql).unwrap();
        let err = engine
            .execute_batch(stmts)
            .expect_err(&format!("expected Msg 271 failure for {label}"));
        assert_eq!(
            err.number(),
            271,
            "{label}: expected error 271, got {}: {err}",
            err.number()
        );
        assert!(
            err.to_string()
                .contains("cannot be modified because it is either a computed column"),
            "{label}: unexpected message: {err}"
        );
    }

    // Positional INSERT supplying value for computed column fails with Msg 213
    let stmts = parse_batch(
        "CREATE PROCEDURE dbo.usp_BadPositional AS BEGIN
             INSERT INTO dbo.CompItems VALUES (1, 2, 4);
         END;",
    )
    .unwrap();
    let err = engine
        .execute_batch(stmts)
        .expect_err("expected Msg 213 failure for positional insert supplying computed column");
    assert_eq!(
        err.number(),
        213,
        "expected error 213, got {}: {err}",
        err.number()
    );

    // 5. Valid dynamic SQL, deferred table, and temp table / table var procedures MUST succeed
    for valid_sql in [
        "CREATE PROCEDURE dbo.usp_DynSql AS BEGIN
             EXEC('INSERT INTO dbo.CompItems (Id, BaseVal, DerivedKey) VALUES (1, 2, 4)');
             EXEC sp_executesql N'UPDATE dbo.CompItems SET DerivedKey = 4 WHERE Id = 1';
         END;",
        "CREATE PROCEDURE dbo.usp_DeferredTable AS BEGIN
             INSERT INTO dbo.NotYetCreated (Id, DerivedKey) VALUES (1, 4);
         END;",
        "CREATE PROCEDURE dbo.usp_TempTable AS BEGIN
             CREATE TABLE #Local (Id INT, DerivedKey INT);
             INSERT INTO #Local (Id, DerivedKey) VALUES (1, 4);
         END;",
    ] {
        exec_batch(&engine, valid_sql).unwrap();
    }

    // 6. Dropping the inline TVF using the right OBJECT_ID type ('IF') unlocks DROP TABLE
    exec_batch(
        &engine,
        "IF OBJECT_ID('dbo.FnInlineSb', 'IF') IS NOT NULL
             DROP FUNCTION dbo.FnInlineSb;
         DROP TABLE dbo.CompItems;",
    )
    .unwrap();
}

// ============================================================================
// MATRIX 10: Built-in Scalar Functions & TVFs Edge-Case SQL Server Parity
// ============================================================================
#[test]
fn matrix_10_builtin_functions_edge_case_parity() {
    let engine = Engine::new();

    // 1. STRING parity (case-insensitive REPLACE, empty pat, SUBSTRING <=0 start, LTRIM/RTRIM space-only,
    //    TRIM(chars FROM str), PATINDEX char ranges, CHARINDEX NULL/neg start, CHAR/NCHAR/UNICODE/REPLICATE/SPACE/STR,
    //    PARSENAME/QUOTENAME/STRING_ESCAPE/CONCAT_WS/ISNUMERIC)
    let qr = exec_batch(
        &engine,
        "SELECT
             REPLACE('AbCaBc', 'abc', 'X') AS rep_ci,
             REPLACE('abc', '', 'x') AS rep_empty,
             SUBSTRING('abcdef', 0, 3) AS sub_0,
             SUBSTRING('abcdef', -2, 5) AS sub_neg,
             SUBSTRING('abcdef', -5, 3) AS sub_neg_empty,
             LTRIM(CHAR(9) + 'abc') AS ltrim_tab,
             RTRIM('abc' + CHAR(9)) AS rtrim_tab,
             TRIM('xy' FROM 'xyxabcyx') AS trim_chars,
             PATINDEX('%[0-9]%', 'abc42def') AS pat_digit,
             CHARINDEX('a', 'abc', -5) AS ci_neg,
             CHARINDEX('a', 'abc', NULL) AS ci_null,
             CHAR(-1) AS ch_neg,
             CHAR(256) AS ch_over,
             NCHAR(65536) AS nch_over,
             UNICODE(N'') AS uni_empty,
             REPLICATE('ab', -1) AS repl_neg,
             SPACE(-1) AS sp_neg,
             STR(12.34, -1, 2) AS str_neg_len,
             STR(12.34, 6, -1) AS str_neg_dec,
             STR(12.34, 0, 2) AS str_zero_len,
             STR(12.34, 6, NULL) AS str_null_dec,
             STR(123456, 3) AS str_stars,
             PARSENAME('[db].[dbo].[tbl]', 1) AS pn_br,
             PARSENAME('a.b.c.d.e', 1) AS pn_5,
             QUOTENAME('abc', '(') AS qn_paren,
             QUOTENAME('abc', 'x') AS qn_bad,
             QUOTENAME(REPLICATE('a', 129)) AS qn_long,
             STRING_ESCAPE('a\"b\\c/d', 'json') AS se_json,
             ISNUMERIC('.') AS isnum_dot;",
    )
    .unwrap()
    .unwrap();
    let r = &qr.rows[0];
    assert_eq!(r[0].to_string_value(), "XX");
    assert_eq!(r[1].to_string_value(), "abc");
    assert_eq!(r[2].to_string_value(), "ab");
    assert_eq!(r[3].to_string_value(), "ab");
    assert_eq!(r[4].to_string_value(), "");
    assert_eq!(r[5].to_string_value(), "\tabc");
    assert_eq!(r[6].to_string_value(), "abc\t");
    assert_eq!(r[7].to_string_value(), "abc");
    assert_eq!(r[8].to_integer_i64(), Some(4));
    assert_eq!(r[9].to_integer_i64(), Some(1));
    assert!(r[10].is_null());
    assert!(r[11].is_null());
    assert!(r[12].is_null());
    assert!(r[13].is_null());
    assert!(r[14].is_null());
    assert!(r[15].is_null());
    assert!(r[16].is_null());
    assert!(r[17].is_null());
    assert!(r[18].is_null());
    assert!(r[19].is_null());
    assert_eq!(r[20].to_string_value(), "    12");
    assert_eq!(r[21].to_string_value(), "***");
    assert_eq!(r[22].to_string_value(), "tbl");
    assert!(r[23].is_null());
    assert_eq!(r[24].to_string_value(), "(abc)");
    assert!(r[25].is_null());
    assert!(r[26].is_null());
    assert_eq!(r[27].to_string_value(), r#"a\"b\\c\/d"#);
    assert_eq!(r[28].to_integer_i64(), Some(1));

    // 2. JSON, DATETIME, MATH, LOGIC, AGG, CRYPTO parity
    let qr2 = exec_batch(
        &engine,
        "SELECT
             ISJSON('123') AS ij_num,
             ISJSON('{\"a\":1}') AS ij_obj,
             JSON_VALUE('{\"a\":null}', '$.a') AS jv_null,
             JSON_VALUE('{\"a\":{\"b\":1}}', '$.a') AS jv_obj,
             JSON_QUERY('{\"a\":1}', '$.a') AS jq_scalar,
             JSON_QUERY('{\"a\":1}') AS jq_1arg,
             JSON_MODIFY('{\"a\":1,\"b\":2}', '$.a', NULL) AS jm_del,
             JSON_MODIFY('{\"a\":1,\"b\":2}', 'strict $.a', NULL) AS jm_null,
             JSON_MODIFY('{\"a\":[1,2]}', 'append $.a', 3) AS jm_app,
             DATEPART(millisecond, CAST('2024-01-01 10:20:30.456' AS DATETIME2)) AS dp_ms,
             DATEPART(iso_week, CAST('2024-01-01' AS DATE)) AS dp_isowk,
             DATEDIFF_BIG(second, CAST('1900-01-01' AS DATETIME2), CAST('2100-01-01' AS DATETIME2)) AS ddb,
             ISDATE('2023-02-29') AS id_bad,
             ROUND(123.999, 2, 1) AS rnd_trunc,
             ROUND(12.345, 2, NULL) AS rnd_null_f,
             ISNULL(CAST(NULL AS VARCHAR(3)), 'abcdef') AS isn_trunc,
             HASHBYTES('UNKNOWN_ALG', 'abc') AS hb_bad;",
    )
    .unwrap()
    .unwrap();
    let r2 = &qr2.rows[0];
    assert_eq!(r2[0].to_integer_i64(), Some(0));
    assert_eq!(r2[1].to_integer_i64(), Some(1));
    assert!(r2[2].is_null());
    assert!(r2[3].is_null());
    assert!(r2[4].is_null());
    assert_eq!(r2[5].to_string_value(), r#"{"a":1}"#);
    assert_eq!(r2[6].to_string_value(), r#"{"b":2}"#);
    assert_eq!(r2[7].to_string_value(), r#"{"a":null,"b":2}"#);
    assert_eq!(r2[8].to_string_value(), r#"{"a":[1,2,3]}"#);
    assert_eq!(r2[9].to_integer_i64(), Some(456));
    assert_eq!(r2[10].to_integer_i64(), Some(1));
    assert_eq!(r2[11].to_integer_i64(), Some(6_311_433_600));
    assert_eq!(r2[12].to_integer_i64(), Some(0));
    assert_eq!(r2[13].to_string_value(), "123.990");
    assert_eq!(r2[14].to_string_value(), "12.350");
    assert_eq!(r2[15].to_string_value(), "abc");
    assert!(r2[16].is_null());

    // STRING_AGG with NULL separator
    let sa = exec_batch(
        &engine,
        "SELECT STRING_AGG(x, NULL) WITHIN GROUP (ORDER BY id)
         FROM (SELECT 1 AS id, 'a' AS x UNION ALL SELECT 2, 'b') t;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(sa.rows[0][0].to_string_value(), "ab");

    // 3. Runtime errors (no panics, no silent NaN/inf/wrap)
    for err_sql in [
        "SELECT ABS(CAST(-2147483648 AS INT));",
        "SELECT SQRT(-1);",
        "SELECT LOG(0);",
        "SELECT LOG(10, 1);",
        "SELECT LOG10(0);",
        "SELECT ASIN(1.5);",
        "SELECT ACOS(-2);",
        "SELECT ATN2(0, 0);",
        "SELECT COT(0);",
        "SELECT EXP(1000);",
        "SELECT POWER(-2.0, 0.5);",
        "SELECT POWER(0.0, -1);",
        "SELECT POWER(10, 10);",
        "SELECT LEFT('abc', -1);",
        "SELECT RIGHT('abc', -1);",
        "SELECT SUBSTRING('abc', 1, -1);",
        "SELECT JSON_VALUE('{\"a\":1}', 'strict $.b');",
        "SELECT JSON_QUERY('{\"a\":1}', 'strict $.a');",
        "SELECT id FROM OPENJSON('{\"a\":1}') WITH (id INT 'strict $.missing');",
        "SELECT DATEADD(year, 9000, CAST('2024-01-01' AS DATE));",
        "SELECT DATEDIFF(second, CAST('1900-01-01' AS DATETIME2), CAST('2100-01-01' AS DATETIME2));",
        "SELECT DATETIMEFROMPARTS(1700, 1, 1, 0, 0, 0, 0);",
        "SELECT TIMEFROMPARTS(10, 20, 30, 0, NULL);",
        "SELECT DATETIME2FROMPARTS(2024, 1, 1, 0, 0, 0, 0, NULL);",
    ] {
        assert!(
            exec_batch(&engine, err_sql).is_err(),
            "expected SQL Server runtime error for: {err_sql}"
        );
    }
}

// ============================================================================
// MATRIX 11: CAST/CONVERT Tier 3 Parity (CHAR padding, UTF-16LE/CP1252,
//            DATETIME style 0, DATETIMEOFFSET, temporal/decimal binary layouts,
//            and strict Msg 529/8114/8115/8170/6354/9403 rejections)
// ============================================================================
#[test]
fn matrix_11_cast_convert_tier3_parity() {
    let engine = Engine::new();

    // 1. CHAR(N)/NCHAR(N) right-padding + MONEY right-alignment + DATETIME style 0 + DATETIMEOFFSET(0)
    let qr = exec_batch(
        &engine,
        "SELECT
             CAST(CAST(42 AS INT) AS CHAR(8)) AS c_int,
             CAST(CAST(12.35 AS MONEY) AS CHAR(8)) AS c_money,
             CAST(CAST(12.35 AS SMALLMONEY) AS NCHAR(8)) AS c_smoney,
             CAST(CAST('2025-06-15 14:30:45' AS DATETIME) AS VARCHAR(40)) AS dt_str,
             CAST(CAST('2025-06-15 14:30:00' AS SMALLDATETIME) AS VARCHAR(40)) AS sdt_str,
             CAST(CAST('2025-06-15 14:30:45.123' AS DATETIME2(3)) AS DATETIMEOFFSET(0)) AS dt2_dto,
             CAST(CAST('2025-06-15' AS DATE) AS DATETIMEOFFSET(0)) AS d_dto,
             CAST('' AS DATETIMEOFFSET(0)) AS empty_dto,
             CAST(CAST(N'hello' AS NVARCHAR(20)) AS VARBINARY(16)) AS nv_vb,
             CAST(CAST(0x68006500 AS VARBINARY(8)) AS NVARCHAR(20)) AS vb_nv,
             CAST(CAST(0xFF AS VARBINARY(4)) AS VARCHAR(4)) AS vb_cp1252,
             CAST(CAST(0xFF AS VARBINARY(4)) AS NVARCHAR(4)) AS vb_odd_utf16;",
    )
    .unwrap()
    .unwrap();
    let r = &qr.rows[0];
    assert_eq!(r[0].to_string_value(), "42      ");
    assert_eq!(r[1].to_string_value(), "   12.35");
    assert_eq!(r[2].to_string_value(), "   12.35");
    assert_eq!(r[3].to_string_value(), "Jun 15 2025  2:30PM");
    assert_eq!(r[4].to_string_value(), "Jun 15 2025  2:30PM");
    assert_eq!(r[5].to_string_value(), "2025-06-15 14:30:45 +00:00");
    assert_eq!(r[6].to_string_value(), "2025-06-15 00:00:00 +00:00");
    assert_eq!(r[7].to_string_value(), "1900-01-01 00:00:00 +00:00");
    assert_eq!(
        r[8],
        tsql_lite_core::types::Value::VarBinary(vec![104, 0, 101, 0, 108, 0, 108, 0, 111, 0])
    );
    assert_eq!(r[9].to_string_value(), "he");
    assert_eq!(r[10].to_string_value(), "ÿ");
    assert_eq!(r[11].to_string_value(), "ÿ");

    // 2. DATETIME/SMALLDATETIME <-> DECIMAL/FLOAT/MONEY/BIT & binary wire layouts
    let qr2 = exec_batch(
        &engine,
        "SELECT
             CAST(CAST('2025-06-15 14:30:45' AS DATETIME) AS BIT) AS dt_bit,
             CAST(CAST('2025-06-15 14:30:45' AS DATETIME) AS DECIMAL(18,2)) AS dt_dec,
             CAST(CAST(123.45 AS DECIMAL(10,2)) AS DATETIME) AS dec_dt,
             CAST(CAST(-12.75 AS DECIMAL(10,2)) AS DATETIME) AS neg_dec_dt,
             CAST(CAST('2025-06-15' AS DATE) AS VARBINARY(16)) AS d_vb,
             CAST(CAST('2025-06-15 14:30:45' AS DATETIME) AS BINARY(8)) AS dt_b8,
             CAST(CAST(123.45 AS DECIMAL(10,2)) AS VARBINARY(16)) AS dec_vb,
             CAST(CAST('2025-06-15 14:30:45+02:00' AS DATETIMEOFFSET(0)) AS VARBINARY(16)) AS dto_vb,
             CAST(CAST(0x01020304 AS BINARY(4)) AS SMALLDATETIME) AS b4_sdt;",
    )
    .unwrap()
    .unwrap();
    let r2 = &qr2.rows[0];
    assert_eq!(r2[0], tsql_lite_core::types::Value::Bit(true));
    assert_eq!(r2[1].to_string_value(), "45821.60");
    assert_eq!(r2[2].to_string_value(), "1900-05-04 10:48:00");
    assert_eq!(r2[3].to_string_value(), "1899-12-19 06:00:00");
    assert_eq!(
        r2[4],
        tsql_lite_core::types::Value::VarBinary(vec![88, 72, 11])
    );
    assert_eq!(
        r2[5],
        tsql_lite_core::types::Value::Binary(vec![0, 0, 178, 253, 0, 239, 40, 156])
    );
    assert_eq!(
        r2[6],
        tsql_lite_core::types::Value::VarBinary(vec![10, 2, 0, 1, 57, 48, 0, 0])
    );
    assert_eq!(
        r2[7],
        tsql_lite_core::types::Value::VarBinary(vec![0, 245, 175, 0, 88, 72, 11, 120, 0])
    );
    assert_eq!(r2[8].to_string_value(), "1900-09-16 12:52:00");

    // 3. Strict SQL Server error rejections (Msg 529 / 8114 / 8115 / 8152 / 8170 / 6354 / 9400)
    for err_sql in [
        "SELECT CAST(CAST(0 AS INT) AS DATE);",
        "SELECT CAST(CAST(0 AS INT) AS DATETIME2(3));",
        "SELECT CAST(CAST(0 AS BIGINT) AS DATE);",
        "SELECT CAST(CAST('2025-06-15 14:30:45.123' AS DATETIME2(3)) AS INT);",
        "SELECT CAST(CAST('2025-06-15 14:30:45.123' AS DATETIME2(3)) AS FLOAT);",
        "SELECT CAST(CAST(0x01020304 AS BINARY(4)) AS FLOAT);",
        "SELECT CAST(CAST(0x01020304 AS BINARY(4)) AS DECIMAL(18,2));",
        "SELECT CAST(CAST(0x01020304 AS BINARY(4)) AS XML);",
        "SELECT CAST(CAST(72623859790382856 AS BIGINT) AS CHAR(8));",
        "SELECT CAST(CAST('12345678-1234-1234-1234-1234567890AB' AS UNIQUEIDENTIFIER) AS CHAR(8));",
        "SELECT CAST(CAST('<Root a=\"1\"/>' AS XML) AS CHAR(8));",
        "SELECT CAST(CAST('<Root a=\"1\"/>' AS XML) AS VARBINARY(16));",
        "SELECT CAST(CAST('2025-06-15 14:30:45+02:00' AS DATETIMEOFFSET(0)) AS BINARY(8));",
    ] {
        assert!(
            exec_batch(&engine, err_sql).is_err(),
            "expected SQL Server error for: {err_sql}"
        );
    }

    // 4. Round-trip parsing of SQL Server style-0 / month-name datetime strings across CAST, DATEADD, YEAR, ISDATE
    let rt = exec_batch(
        &engine,
        "SELECT
             CAST(CAST(CAST('2026-06-02 00:00:00' AS DATETIME) AS VARCHAR(30)) AS DATETIME) AS rt_dt,
             CAST('Jun  2 2026 12:00AM' AS DATE) AS style0_date,
             CAST('Dec 15 2025  2:30PM' AS DATETIME) AS style0_pm,
             DATEADD(day, 1, 'Jun  2 2026 12:00AM') AS add_style0,
             DATEDIFF(day, 'Jun  2 2026 12:00AM', 'Jun  5 2026 12:00AM') AS diff_style0,
             YEAR('Dec 15 2025  2:30PM') AS yr_style0,
             ISDATE('Jun  2 2026 12:00AM') AS isd_style0;",
    )
    .unwrap()
    .unwrap();
    let rr = &rt.rows[0];
    assert_eq!(rr[0].to_string_value(), "2026-06-02 00:00:00");
    assert_eq!(rr[1].to_string_value(), "2026-06-02");
    assert_eq!(rr[2].to_string_value(), "2025-12-15 14:30:00");
    assert_eq!(rr[3].to_string_value(), "2026-06-03 00:00:00");
    assert_eq!(rr[4].to_integer_i64(), Some(3));
    assert_eq!(rr[5].to_integer_i64(), Some(2025));
    assert_eq!(rr[6].to_integer_i64(), Some(1));
}

// ============================================================================
// MATRIX 12: SQL Server Reserved Keywords Rejected Unbracketed (Msg 156),
//            Allowed Bracketed/Quoted, Contextual Keywords Still Allowed
// ============================================================================
#[test]
fn matrix_12_reserved_keywords_rejected_unbracketed_allowed_bracketed() {
    let engine = Engine::new();

    // 1. Exact procedure/temp-table reproduction with unbracketed ROWCOUNT must fail with Msg 156
    let err = tsql_lite_core::parse_batch(
        "CREATE PROCEDURE dbo.usp_CheckCounts AS BEGIN
             CREATE TABLE #T (RowCount INT);
             INSERT INTO #T (RowCount) VALUES (1);
             SELECT COUNT(*) FROM #T;
         END;",
    )
    .expect_err("expected Msg 156 parse error for unbracketed RowCount column");
    assert_eq!(err.number(), 156, "expected Msg 156, got: {err}");
    assert!(
        err.to_string().contains("Incorrect syntax near the keyword"),
        "unexpected error text: {err}"
    );

    // 2. Broad family of SQL Server reserved keywords rejected unbracketed across DDL, DML, queries, and aliases
    let reserved_sample = [
        "RowCount",
        "ReadText",
        "WriteText",
        "Holdlock",
        "LineNo",
        "IdentityCol",
        "RowGuidCol",
        "File",
        "Percent",
        "Option",
        "Public",
        "Key",
        "Order",
        "Group",
        "Table",
        "User",
        "Grant",
        "Deny",
        "Revoke",
        "Waitfor",
        "Goto",
        "Dbcc",
        "Offsets",
        "Tablesample",
    ];
    for kw in reserved_sample {
        let mut cases = vec![
            format!("CREATE TABLE #T ({kw} INT);"),
            format!("INSERT INTO #T ({kw}) VALUES (1);"),
            format!("UPDATE #T SET {kw} = 1;"),
            format!("SELECT 1 AS {kw};"),
            format!("ALTER TABLE #T ADD {kw} INT;"),
            format!("ALTER TABLE #T DROP COLUMN {kw};"),
        ];
        if !kw.eq_ignore_ascii_case("IdentityCol") && !kw.eq_ignore_ascii_case("RowGuidCol") {
            cases.push(format!("SELECT t.{kw} FROM #T t;"));
        }
        for sql in cases {
            let err = tsql_lite_core::parse_batch(&sql)
                .expect_err(&format!("expected parse failure for unbracketed {kw}: {sql}"));
            assert_eq!(
                err.number(),
                156,
                "expected Msg 156 for {sql}, got {}: {err}",
                err.number()
            );
        }
    }

    // 3. Bare expression position rejects reserved keywords (except standalone expression keywords like USER / IDENTITYCOL)
    for kw in ["RowCount", "ReadText", "WriteText", "Holdlock", "LineNo", "File", "Percent"] {
        let sql = format!("SELECT {kw} FROM #T;");
        let err = tsql_lite_core::parse_batch(&sql)
            .expect_err(&format!("expected parse failure for bare {sql}"));
        assert_eq!(err.number(), 156, "expected Msg 156 for {sql}, got: {err}");
    }

    // 4. Bracketed [...] and double-quoted "..." forms MUST succeed end-to-end
    let qr = exec_batch(
        &engine,
        "CREATE TABLE #Bracketed (
             [RowCount] INT,
             [ReadText] INT,
             [Holdlock] INT,
             [IdentityCol] INT,
             [RowGuidCol] INT,
             [File] INT,
             \"Percent\" INT
         );
         INSERT INTO #Bracketed ([RowCount], [ReadText], [Holdlock], [IdentityCol], [RowGuidCol], [File], \"Percent\")
         VALUES (1, 2, 3, 4, 5, 6, 7);
         UPDATE #Bracketed SET [RowCount] = 10 WHERE [File] = 6;
         SELECT b.[RowCount] AS [RowCount], b.[ReadText] AS [Key], b.[File] AS \"Order\"
         FROM #Bracketed b;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr.rows[0][0].to_integer_i64(), Some(10));
    assert_eq!(qr.rows[0][1].to_integer_i64(), Some(2));
    assert_eq!(qr.rows[0][2].to_integer_i64(), Some(6));

    // 5. Contextual (non-reserved) keywords remain valid unbracketed, and special niladic/function keywords still work
    let qr2 = exec_batch(
        &engine,
        "CREATE TABLE #Contextual (
             Type INT,
             Value INT,
             Date INT,
             Time INT,
             Row INT,
             Rows INT,
             Source INT,
             Output INT,
             Offset INT,
             Precision INT
         );
         INSERT INTO #Contextual (Type, Value, Date, Time, Row, Rows, Source, Output, Offset, Precision)
         VALUES (1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
         SELECT c.Type AS Type, c.Value Value, CURRENT_USER AS CurUser, LEFT('abc', 2) AS L2
         FROM #Contextual c;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr2.rows[0][0].to_integer_i64(), Some(1));
    assert_eq!(qr2.rows[0][1].to_integer_i64(), Some(2));
    assert!(!qr2.rows[0][2].is_null());
    assert_eq!(qr2.rows[0][3].to_string_value(), "ab");
}

// ============================================================================
// Matrix 13: Nested INSERT ... EXEC Rejected with SQL Server Msg 8164
// ============================================================================
// SQL Server forbids nested INSERT ... EXEC across stored procedures, table
// variables, dynamic SQL (`EXEC(...)` / `sp_executesql`), and DML triggers on
// the target table, raising Msg 8164 (severity 16, state 1):
// "An INSERT EXEC statement cannot be nested."

#[test]
fn matrix_13_nested_insert_exec_rejected_msg_8164() {
    let engine = Engine::new();

    exec_batch(
        &engine,
        "CREATE PROCEDURE dbo.usp_m13_inner AS BEGIN SELECT 1 AS Val; END;",
    )
    .unwrap();
    exec_batch(
        &engine,
        "CREATE PROCEDURE dbo.usp_m13_outer AS
         BEGIN
             CREATE TABLE #Inner (Val INT);
             INSERT INTO #Inner EXEC dbo.usp_m13_inner;
             SELECT Val FROM #Inner;
         END;",
    )
    .unwrap();
    exec_batch(
        &engine,
        "CREATE PROCEDURE dbo.usp_m13_outer_tvar AS
         BEGIN
             DECLARE @Inner TABLE (Val INT);
             INSERT INTO @Inner EXEC dbo.usp_m13_inner;
             SELECT Val FROM @Inner;
         END;",
    )
    .unwrap();
    exec_batch(
        &engine,
        "CREATE PROCEDURE dbo.usp_m13_outer_catch AS
         BEGIN
             BEGIN TRY
                 CREATE TABLE #Inner (Val INT);
                 INSERT INTO #Inner EXEC dbo.usp_m13_inner;
                 SELECT 0 AS ErrNum, '' AS ErrMsg;
             END TRY
             BEGIN CATCH
                 SELECT ERROR_NUMBER() AS ErrNum, ERROR_MESSAGE() AS ErrMsg;
             END CATCH
         END;",
    )
    .unwrap();

    // 1. Direct nested INSERT ... EXEC via #temp table fails with Msg 8164
    let err = engine
        .execute_batch(
            parse_batch(
                "CREATE TABLE #Outer1 (Val INT);
                 INSERT INTO #Outer1 EXEC dbo.usp_m13_outer;",
            )
            .unwrap(),
        )
        .unwrap_err();
    assert_eq!(err.number(), 8164, "expected Msg 8164, got: {err}");
    assert_eq!(err.class_severity(), 16);
    assert_eq!(err.state(), 1);
    assert_eq!(err.to_string(), "An INSERT EXEC statement cannot be nested.");

    // 2. Nested INSERT ... EXEC via @table variables fails with Msg 8164
    let err_tv = engine
        .execute_batch(
            parse_batch(
                "DECLARE @Outer2 TABLE (Val INT);
                 INSERT INTO @Outer2 EXEC dbo.usp_m13_outer_tvar;",
            )
            .unwrap(),
        )
        .unwrap_err();
    assert_eq!(err_tv.number(), 8164, "expected Msg 8164, got: {err_tv}");

    // 3. Nested INSERT ... EXEC via EXEC(...) dynamic SQL fails with Msg 8164
    let err_dyn = engine
        .execute_batch(
            parse_batch(
                "CREATE TABLE #Outer3 (Val INT);
                 INSERT INTO #Outer3
                 EXEC ('CREATE TABLE #Inner3 (Val INT); INSERT INTO #Inner3 EXEC dbo.usp_m13_inner; SELECT Val FROM #Inner3;');",
            )
            .unwrap(),
        )
        .unwrap_err();
    assert_eq!(err_dyn.number(), 8164, "expected Msg 8164, got: {err_dyn}");

    // 4. Nested INSERT ... EXEC via sp_executesql fails with Msg 8164
    let err_sp = engine
        .execute_batch(
            parse_batch(
                "CREATE TABLE #Outer4 (Val INT);
                 INSERT INTO #Outer4
                 EXEC sp_executesql N'CREATE TABLE #Inner4 (Val INT); INSERT INTO #Inner4 EXEC dbo.usp_m13_inner; SELECT Val FROM #Inner4;';",
            )
            .unwrap(),
        )
        .unwrap_err();
    assert_eq!(err_sp.number(), 8164, "expected Msg 8164, got: {err_sp}");

    // 5. Nested INSERT ... EXEC inside an AFTER INSERT trigger on the target table fails with Msg 8164
    exec_batch(
        &engine,
        "CREATE TABLE dbo.m13_target (Val INT);
         CREATE TABLE dbo.m13_log (Val INT);",
    )
    .unwrap();
    exec_batch(
        &engine,
        "CREATE TRIGGER dbo.trg_m13_target ON dbo.m13_target AFTER INSERT AS
         BEGIN
             INSERT INTO dbo.m13_log EXEC dbo.usp_m13_inner;
         END;",
    )
    .unwrap();
    let err_trg = engine
        .execute_batch(
            parse_batch("INSERT INTO dbo.m13_target EXEC dbo.usp_m13_inner;").unwrap(),
        )
        .unwrap_err();
    assert_eq!(err_trg.number(), 8164, "expected Msg 8164, got: {err_trg}");

    // 6. Catchable inside inner TRY ... CATCH, allowing outer INSERT ... EXEC to receive caught row
    let qr_catch = exec_batch(
        &engine,
        "CREATE TABLE #OuterCatch (ErrNum INT, ErrMsg NVARCHAR(200));
         INSERT INTO #OuterCatch EXEC dbo.usp_m13_outer_catch;
         SELECT ErrNum, ErrMsg FROM #OuterCatch;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr_catch.rows.len(), 1);
    assert_eq!(qr_catch.rows[0][0].to_integer_i64(), Some(8164));
    assert_eq!(
        qr_catch.rows[0][1].to_string_value(),
        "An INSERT EXEC statement cannot be nested."
    );

    // 7. Sequential (non-nested) INSERT ... EXEC and standalone EXEC dbo.usp_m13_outer succeed after errors
    let qr_seq = exec_batch(
        &engine,
        "CREATE TABLE #SeqA (Val INT);
         CREATE TABLE #SeqB (Val INT);
         INSERT INTO #SeqA EXEC dbo.usp_m13_inner;
         INSERT INTO #SeqB EXEC dbo.usp_m13_inner;
         SELECT (SELECT Val FROM #SeqA) + (SELECT Val FROM #SeqB) AS Total;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr_seq.rows[0][0].to_integer_i64(), Some(2));
    let qr_standalone = exec_batch(&engine, "EXEC dbo.usp_m13_outer;")
        .unwrap()
        .unwrap();
    assert_eq!(qr_standalone.rows[0][0].to_integer_i64(), Some(1));

    // 8. Host-captured INSERT ... EXEC wrapper (`execute_batch_all_results_in_insert_exec`,
    //    matching CLR `tSQLt.ResultSetFilter` over `context connection=true`) MUST propagate
    //    the nesting guard (Msg 8164), while standalone `execute_batch_all_results` succeeds.
    let err_host = engine
        .execute_batch_all_results_in_insert_exec(parse_batch("EXEC dbo.usp_m13_outer;").unwrap())
        .unwrap_err();
    assert_eq!(err_host.number(), 8164, "expected Msg 8164, got: {err_host}");
    assert_eq!(
        err_host.to_string(),
        "An INSERT EXEC statement cannot be nested."
    );
    let ok_host_non_nested = engine
        .execute_batch_all_results_in_insert_exec(parse_batch("EXEC dbo.usp_m13_inner;").unwrap())
        .unwrap();
    assert_eq!(ok_host_non_nested.len(), 1);
    assert_eq!(ok_host_non_nested[0].rows[0][0].to_integer_i64(), Some(1));
    let ok_host_standalone = engine
        .execute_batch_all_results(parse_batch("EXEC dbo.usp_m13_outer;").unwrap())
        .unwrap();
    assert_eq!(ok_host_standalone.len(), 1);
    assert_eq!(ok_host_standalone[0].rows[0][0].to_integer_i64(), Some(1));
}

// ============================================================================
// Matrix 14: Negative Grammar, Type Facets, Compile-Time DDL & Bind-Time Rules
// ============================================================================
#[test]
fn matrix_14_negative_grammar_ddl_and_bind_rules() {
    // 1. Parse-time negative cases (reserved idents, structural traps, invalid type facets, Msg 141)
    let parse_err_cases: &[(&str, i32)] = &[
        ("WITH c(RowCount) AS (SELECT 1) SELECT * FROM c", 156),
        ("CREATE VIEW dbo.v_m14 (RowCount) AS SELECT 1", 156),
        ("CREATE INDEX IX_M14 ON dbo.T (RowCount)", 156),
        ("CREATE SCHEMA RowCount", 156),
        ("CREATE TABLE #T (Id INT, CONSTRAINT RowCount PRIMARY KEY (Id))", 156),
        ("ALTER TABLE #T ALTER COLUMN RowCount INT", 156),
        ("GOTO RowCount; RowCount: SELECT 1;", 156),
        ("SAVE TRANSACTION RowCount", 156),
        ("SELECT * FROM OPENJSON('{}') WITH (RowCount INT)", 156),
        ("SELECT * FROM (SELECT 1) t(RowCount)", 156),
        ("SELECT TOP 1 a FROM dbo.T ORDER BY a OFFSET 0 ROWS FETCH NEXT 1 ROWS ONLY", 10741),
        ("CREATE TABLE #T ()", 102),
        ("MERGE INTO dbo.T USING dbo.S ON dbo.T.Id = dbo.S.Id WHEN MATCHED THEN DELETE SELECT 1", 10713),
        ("SET x = 1", 102),
        ("WITH c AS (SELECT a FROM dbo.T ORDER BY a) SELECT * FROM c", 1033),
        ("SELECT * FROM (SELECT a FROM dbo.T ORDER BY a) s", 1033),
        ("CREATE VIEW dbo.v_m14_ord AS SELECT 1 AS a ORDER BY a", 1033),
        ("DECLARE @x INT; SELECT @x = 1, 2", 141),
        ("CREATE TABLE #T (a VARCHAR(0))", 1001),
        ("CREATE TABLE #T (a VARCHAR(8001))", 131),
        ("CREATE TABLE #T (a NVARCHAR(4001))", 2717),
        ("CREATE TABLE #T (a DECIMAL(39, 0))", 2750),
        ("CREATE TABLE #T (a DECIMAL(5, 6))", 183),
        ("CREATE TABLE #T (a DATETIME2(8))", 1002),
    ];
    for &(sql, expected_num) in parse_err_cases {
        let err = parse_batch(sql).unwrap_err();
        assert_eq!(
            err.number(),
            expected_num,
            "expected Msg {expected_num} for `{sql}`, got Msg {} ({err})",
            err.number()
        );
    }

    // 2. Compile-time DDL & bind-time negative cases
    let exec_err_cases: &[(&str, &str, i32)] = &[
        ("", "CREATE TABLE #T (a INT, A VARCHAR(10))", 2705),
        ("", "CREATE TABLE #T (a INT PRIMARY KEY, b INT PRIMARY KEY)", 8110),
        ("", "CREATE TABLE #T (a INT IDENTITY(1,1), b INT IDENTITY(1,1))", 2744),
        ("", "CREATE TABLE #T (a VARCHAR(10) IDENTITY(1,1))", 2749),
        ("", "CREATE TABLE #T (a INT IDENTITY(1,1) NULL)", 8147),
        ("", "CREATE TABLE #T (a INT IDENTITY(1,1) DEFAULT 1)", 1754),
        ("", "CREATE TABLE #T (a INT NULL, PRIMARY KEY (a))", 8111),
        ("", "CREATE TABLE #T (x INT, a AS x + 1, b AS a + 1)", 1759),
        ("", "DECLARE @t TABLE (a INT, A INT)", 2705),
        ("", "CREATE VIEW dbo.v_m14_1 AS SELECT 1", 4511),
        ("", "CREATE VIEW dbo.v_m14_2 AS SELECT 1 AS a, 2 AS a", 4506),
        ("", "CREATE VIEW dbo.v_m14_3 AS SELECT 1 AS a INTO #x", 156),
        ("", "CREATE VIEW dbo.v_m14_4 AS SELECT * FROM #tmp", 4508),
        ("", "CREATE PROCEDURE dbo.p_m14_1 @a INT, @A INT AS BEGIN SELECT @a; END", 134),
        ("", "CREATE FUNCTION dbo.f_m14_1(@a INT, @a INT) RETURNS INT AS BEGIN RETURN @a; END", 134),
        ("", "CREATE FUNCTION dbo.f_m14_2() RETURNS INT AS BEGIN CREATE TABLE #T (a INT); RETURN 1; END", 2772),
        ("", "CREATE FUNCTION dbo.f_m14_3() RETURNS INT AS BEGIN BEGIN TRY RETURN 1; END TRY BEGIN CATCH RETURN 0; END CATCH END", 443),
        ("", "CREATE FUNCTION dbo.f_m14_4() RETURNS INT AS BEGIN DECLARE @x INT = 1; END", 455),
        ("", "CREATE FUNCTION dbo.f_m14_5() RETURNS @t TABLE (a INT) AS BEGIN RETURN 1; END", 178),
        ("CREATE TABLE #T (a INT, b INT); INSERT INTO #T VALUES (1, 2);", "SELECT a, b, COUNT(*) FROM #T GROUP BY a", 8120),
        ("CREATE TABLE #T (a INT); INSERT INTO #T VALUES (1);", "SELECT SUM(COUNT(a)) FROM #T", 130),
        ("", "WITH c (a, b) AS (SELECT 1) SELECT * FROM c", 8159),
        ("", "WITH c (a, a) AS (SELECT 1, 2) SELECT * FROM c", 8156),
        ("", "WITH c AS (SELECT 1) SELECT * FROM c", 8155),
        ("", "WITH c AS (SELECT 1 AS a), c AS (SELECT 2 AS a) SELECT * FROM c", 239),
        ("CREATE TABLE #T (a INT, b INT); INSERT INTO #T VALUES (1, 2);", "SELECT (SELECT a, b FROM #T)", 116),
        ("CREATE TABLE #T (a INT, b INT);", "INSERT INTO #T (a, a) VALUES (1, 2)", 264),
        ("CREATE TABLE #T (a INT, b INT); INSERT INTO #T VALUES (1, 2);", "UPDATE #T SET a = 10, a = 20", 264),
        ("CREATE TABLE #T (Id INT IDENTITY(1,1), Name VARCHAR(10)); INSERT INTO #T (Name) VALUES ('a');", "UPDATE #T SET Id = 2", 8102),
        ("CREATE TABLE #T (a INT); INSERT INTO #T VALUES (1);", "SELECT TOP (-1) a FROM #T", 127),
        ("CREATE TABLE #T (a INT); INSERT INTO #T VALUES (1);", "SELECT a FROM #T ORDER BY a OFFSET -1 ROWS", 10742),
        ("CREATE TABLE #T (a INT); INSERT INTO #T VALUES (1);", "SELECT a FROM #T ORDER BY a OFFSET 0 ROWS FETCH NEXT 0 ROWS ONLY", 10744),
        ("", "DECLARE @x INT; DECLARE @x INT;", 134),
    ];
    for &(setup, sql, expected_num) in exec_err_cases {
        let engine = Engine::new();
        if !setup.is_empty() {
            engine
                .execute_batch(parse_batch(setup).unwrap())
                .expect("setup failed");
        }
        let err = parse_batch(sql)
            .and_then(|stmts| engine.execute_batch(stmts))
            .unwrap_err();
        assert_eq!(
            err.number(),
            expected_num,
            "expected Msg {expected_num} for `{sql}`, got Msg {} ({err})",
            err.number()
        );
    }
}

// ============================================================================
// Matrix 15: Local #Temp Table Scoping Across Procedures & Host Scopes
// ============================================================================
#[test]
fn matrix_15_temp_table_scoping_across_procedures_and_host_scopes() {
    let engine = Engine::new();

    // 1. Child proc creating #Actual via CREATE TABLE auto-drops on exit (repeated calls succeed)
    exec_batch(
        &engine,
        "CREATE PROCEDURE dbo.usp_m15_helper AS
         BEGIN
             CREATE TABLE #Actual (Id INT);
             INSERT INTO #Actual VALUES (1);
             SELECT Id FROM #Actual;
         END;",
    )
    .unwrap();
    let r1 = exec_batch(&engine, "EXEC dbo.usp_m15_helper;").unwrap().unwrap();
    let r2 = exec_batch(&engine, "EXEC dbo.usp_m15_helper;").unwrap().unwrap();
    assert_eq!(r1.rows[0][0].to_integer_i64(), Some(1));
    assert_eq!(r2.rows[0][0].to_integer_i64(), Some(1));
    // #Actual must NOT leak into caller scope
    assert!(engine
        .execute_batch(parse_batch("SELECT * FROM #Actual;").unwrap())
        .is_err());

    // 2. Child proc creating #Actual via SELECT ... INTO auto-drops on exit
    exec_batch(
        &engine,
        "CREATE PROCEDURE dbo.usp_m15_select_into AS
         BEGIN
             SELECT 7 AS Id INTO #Actual;
             SELECT Id FROM #Actual;
         END;",
    )
    .unwrap();
    exec_batch(&engine, "EXEC dbo.usp_m15_select_into;").unwrap();
    exec_batch(&engine, "EXEC dbo.usp_m15_select_into;").unwrap();

    // 3. Duplicate CREATE TABLE #Actual inside the SAME child proc fails with Msg 2714
    exec_batch(
        &engine,
        "CREATE PROCEDURE dbo.usp_m15_dup AS
         BEGIN
             CREATE TABLE #Dup (Id INT);
             CREATE TABLE #Dup (Id INT);
         END;",
    )
    .unwrap();
    let err_dup = engine
        .execute_batch(parse_batch("EXEC dbo.usp_m15_dup;").unwrap())
        .unwrap_err();
    assert_eq!(err_dup.number(), 2714, "expected Msg 2714, got: {err_dup}");

    // 4. Child proc shadows caller's #Actual, reads caller's #Expected, and restores caller's #Actual
    //    even if the child explicitly runs DROP TABLE #Actual before returning.
    exec_batch(
        &engine,
        "CREATE PROCEDURE dbo.usp_m15_shadow AS
         BEGIN
             CREATE TABLE #Actual (Val INT);
             INSERT INTO #Actual SELECT Val * 2 FROM #Expected;
             SELECT Val FROM #Actual;
         END;",
    )
    .unwrap();
    exec_batch(
        &engine,
        "CREATE PROCEDURE dbo.usp_m15_shadow_and_drop AS
         BEGIN
             CREATE TABLE #Actual (Val INT);
             INSERT INTO #Actual VALUES (999);
             DROP TABLE #Actual;
         END;",
    )
    .unwrap();
    exec_batch(
        &engine,
        "CREATE TABLE #Expected (Val INT);
         INSERT INTO #Expected VALUES (21);
         CREATE TABLE #Actual (Val INT);
         INSERT INTO #Actual VALUES (10);",
    )
    .unwrap();
    let sh = exec_batch(&engine, "EXEC dbo.usp_m15_shadow;").unwrap().unwrap();
    assert_eq!(sh.rows[0][0].to_integer_i64(), Some(42));
    exec_batch(&engine, "EXEC dbo.usp_m15_shadow_and_drop;").unwrap();
    let outer_after = exec_batch(&engine, "SELECT Val FROM #Actual;")
        .unwrap()
        .unwrap();
    assert_eq!(outer_after.rows[0][0].to_integer_i64(), Some(10));

    // 5. Host-managed scopes (`push_temp_table_scope` / `pop_temp_table_scope`) preserve
    //    outer visibility, isolate & auto-drop inner #temp tables, restore shadowed outer
    //    #temp tables, reject duplicates within the same host scope, and nest cleanly.
    engine.push_temp_table_scope();
    exec_batch(
        &engine,
        "CREATE TABLE #HostOnly (V INT);
         INSERT INTO #HostOnly SELECT Val FROM #Expected;",
    )
    .unwrap();
    // Duplicate in same host scope fails with Msg 2714
    let err_hdup = engine
        .execute_batch(parse_batch("CREATE TABLE #HostOnly (V INT);").unwrap())
        .unwrap_err();
    assert_eq!(err_hdup.number(), 2714, "expected Msg 2714, got: {err_hdup}");

    // Shadow outer #Actual inside host scope
    exec_batch(&engine, "CREATE TABLE #Actual (Val INT); INSERT INTO #Actual VALUES (77);").unwrap();
    // Nested host scope shadowing #Actual again
    engine.push_temp_table_scope();
    exec_batch(&engine, "CREATE TABLE #Actual (Val INT); INSERT INTO #Actual VALUES (88);").unwrap();
    let lvl2 = exec_batch(&engine, "SELECT Val FROM #Actual;").unwrap().unwrap();
    assert_eq!(lvl2.rows[0][0].to_integer_i64(), Some(88));
    engine.pop_temp_table_scope();

    let lvl1 = exec_batch(&engine, "SELECT Val FROM #Actual;").unwrap().unwrap();
    assert_eq!(lvl1.rows[0][0].to_integer_i64(), Some(77));
    let host_only = exec_batch(&engine, "SELECT V FROM #HostOnly;").unwrap().unwrap();
    assert_eq!(host_only.rows[0][0].to_integer_i64(), Some(21));
    engine.pop_temp_table_scope();

    // After popping outer host scope: #HostOnly is gone, outer #Actual is restored to 10
    assert!(engine
        .execute_batch(parse_batch("SELECT * FROM #HostOnly;").unwrap())
        .is_err());
    let outer_restored = exec_batch(&engine, "SELECT Val FROM #Actual;")
        .unwrap()
        .unwrap();
    assert_eq!(outer_restored.rows[0][0].to_integer_i64(), Some(10));

    // Re-entering a second host scope can recreate #HostOnly cleanly
    engine.push_temp_table_scope();
    exec_batch(&engine, "CREATE TABLE #HostOnly (V INT); INSERT INTO #HostOnly VALUES (5);").unwrap();
    let again = exec_batch(&engine, "SELECT V FROM #HostOnly;").unwrap().unwrap();
    assert_eq!(again.rows[0][0].to_integer_i64(), Some(5));
    engine.pop_temp_table_scope();
}

// ============================================================================
// Matrix 16: UPDATE / DELETE ... OUTPUT with Joined FROM / JOIN Aliases
// ============================================================================
#[test]
fn matrix_16_update_delete_output_from_join_aliases() {
    let engine = Engine::new();

    exec_batch(
        &engine,
        "CREATE TYPE dbo.ItemUpdates AS TABLE (
             Seq INT NOT NULL,
             Id INT NOT NULL,
             Name VARCHAR(50) NOT NULL
         );
         CREATE TABLE dbo.Items (
             Id INT NOT NULL PRIMARY KEY,
             Name VARCHAR(50) NOT NULL,
             Active BIT NOT NULL
         );
         CREATE TABLE dbo.ExtraMeta (
             Id INT NOT NULL PRIMARY KEY,
             Tag VARCHAR(20) NOT NULL
         );
         INSERT INTO dbo.Items VALUES (1, 'Old1', 1), (2, 'Inactive2', 0), (3, 'Old3', 1);
         INSERT INTO dbo.ExtraMeta VALUES (1, 'T1'), (3, 'T3');",
    )
    .unwrap();

    exec_batch(
        &engine,
        "CREATE PROCEDURE dbo.usp_UpdateItems
             @Updates dbo.ItemUpdates READONLY
         AS
         BEGIN
             SET NOCOUNT ON;
             CREATE TABLE #Results (
                 Seq INT NOT NULL,
                 Id INT NOT NULL,
                 OldName VARCHAR(50) NOT NULL,
                 Tag VARCHAR(20) NULL,
                 Status VARCHAR(20) NOT NULL
             );

             UPDATE T
             SET T.Name = S.Name
             OUTPUT S.Seq, inserted.Id, deleted.Name, M.Tag, 'UPDATE'
             INTO #Results (Seq, Id, OldName, Tag, Status)
             FROM dbo.Items T
             JOIN @Updates S
               ON T.Id = S.Id
              AND T.Active = 1
             LEFT JOIN dbo.ExtraMeta M
               ON M.Id = T.Id;

             SELECT Seq, Id, OldName, Tag, Status
             FROM #Results
             ORDER BY Seq;
         END;",
    )
    .unwrap();

    // 1. UPDATE ... OUTPUT ... INTO with joined TVP + LEFT JOIN table alias
    let qr = exec_batch(
        &engine,
        "DECLARE @Input dbo.ItemUpdates;
         INSERT INTO @Input (Seq, Id, Name) VALUES (10, 1, 'New1'), (20, 2, 'Skip2'), (30, 3, 'New3');
         EXEC dbo.usp_UpdateItems @Updates = @Input;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr.rows.len(), 2);
    assert_eq!(qr.rows[0][0].to_integer_i64(), Some(10));
    assert_eq!(qr.rows[0][1].to_integer_i64(), Some(1));
    assert_eq!(qr.rows[0][2].to_string_value(), "Old1");
    assert_eq!(qr.rows[0][3].to_string_value(), "T1");
    assert_eq!(qr.rows[0][4].to_string_value(), "UPDATE");
    assert_eq!(qr.rows[1][0].to_integer_i64(), Some(30));
    assert_eq!(qr.rows[1][1].to_integer_i64(), Some(3));
    assert_eq!(qr.rows[1][2].to_string_value(), "Old3");
    assert_eq!(qr.rows[1][3].to_string_value(), "T3");
    assert_eq!(qr.rows[1][4].to_string_value(), "UPDATE");

    // Verify table rows were actually updated
    let updated = exec_batch(&engine, "SELECT Id, Name FROM dbo.Items ORDER BY Id;")
        .unwrap()
        .unwrap();
    assert_eq!(updated.rows[0][1].to_string_value(), "New1");
    assert_eq!(updated.rows[1][1].to_string_value(), "Inactive2");
    assert_eq!(updated.rows[2][1].to_string_value(), "New3");

    // 2. Zero matching rows still succeeds cleanly
    let qr_empty = exec_batch(
        &engine,
        "DECLARE @Input dbo.ItemUpdates;
         INSERT INTO @Input (Seq, Id, Name) VALUES (99, 2, 'NoMatch');
         EXEC dbo.usp_UpdateItems @Updates = @Input;",
    )
    .unwrap()
    .unwrap();
    assert!(qr_empty.rows.is_empty());

    // 3. Direct OUTPUT (without INTO) + expression combining S.Seq & inserted.Id + S.* wildcard
    let qr_direct = exec_batch(
        &engine,
        "DECLARE @U dbo.ItemUpdates;
         INSERT INTO @U VALUES (5, 1, 'Direct1');
         UPDATE T
         SET T.Name = S.Name
         OUTPUT S.Seq + inserted.Id AS Combined, S.*
         FROM dbo.Items T
         JOIN @U S ON T.Id = S.Id;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr_direct.rows.len(), 1);
    assert_eq!(qr_direct.rows[0][0].to_integer_i64(), Some(6));
    assert_eq!(qr_direct.rows[0][1].to_integer_i64(), Some(5));
    assert_eq!(qr_direct.rows[0][2].to_integer_i64(), Some(1));
    assert_eq!(qr_direct.rows[0][3].to_string_value(), "Direct1");

    // 4. Target alias (T.Name) is NOT bound in OUTPUT (matches SQL Server Msg 4104)
    let err_target = engine.execute_batch(
        parse_batch(
            "DECLARE @U dbo.ItemUpdates;
             INSERT INTO @U VALUES (1, 1, 'Fail');
             UPDATE T SET T.Name = S.Name OUTPUT T.Name FROM dbo.Items T JOIN @U S ON T.Id = S.Id;",
        )
        .unwrap(),
    );
    assert!(
        err_target.is_err(),
        "referencing target alias T in OUTPUT must fail"
    );

    // 5. Self-join UPDATE ... OUTPUT keeps peer alias while excluding target alias
    let qr_self = exec_batch(
        &engine,
        "UPDATE T
         SET T.Name = Peer.Name
         OUTPUT Peer.Id AS PeerId, inserted.Id AS TargetId, deleted.Name AS OldName, inserted.Name AS NewName
         FROM dbo.Items T
         JOIN dbo.Items Peer ON Peer.Id = T.Id + 2
         WHERE T.Id = 1;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr_self.rows.len(), 1);
    assert_eq!(qr_self.rows[0][0].to_integer_i64(), Some(3));
    assert_eq!(qr_self.rows[0][1].to_integer_i64(), Some(1));
    assert_eq!(qr_self.rows[0][2].to_string_value(), "Direct1");
    assert_eq!(qr_self.rows[0][3].to_string_value(), "New3");

    // 6. DELETE ... OUTPUT ... INTO referencing joined TVP alias
    let qr_del = exec_batch(
        &engine,
        "DECLARE @Del dbo.ItemUpdates;
         INSERT INTO @Del VALUES (42, 3, 'DelRow');
         CREATE TABLE #DelLog (Seq INT, Id INT, OldName VARCHAR(50));
         DELETE T
         OUTPUT S.Seq, deleted.Id, deleted.Name
         INTO #DelLog (Seq, Id, OldName)
         FROM dbo.Items T
         JOIN @Del S ON T.Id = S.Id;
         SELECT Seq, Id, OldName FROM #DelLog;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr_del.rows.len(), 1);
    assert_eq!(qr_del.rows[0][0].to_integer_i64(), Some(42));
    assert_eq!(qr_del.rows[0][1].to_integer_i64(), Some(3));
    assert_eq!(qr_del.rows[0][2].to_string_value(), "New3");

    // 7. INSTEAD OF UPDATE & INSTEAD OF DELETE triggers preserve joined OUTPUT source context
    exec_batch(
        &engine,
        "CREATE TABLE dbo.IoItems (Id INT PRIMARY KEY, Name VARCHAR(50));
         INSERT INTO dbo.IoItems VALUES (1, 'Init');
         CREATE TABLE dbo.IoLog (Kind VARCHAR(10), Id INT);
         CREATE TRIGGER dbo.trg_IoItems_Upd ON dbo.IoItems INSTEAD OF UPDATE AS
         BEGIN
             INSERT INTO dbo.IoLog SELECT 'UPD', Id FROM INSERTED;
         END;
         CREATE TRIGGER dbo.trg_IoItems_Del ON dbo.IoItems INSTEAD OF DELETE AS
         BEGIN
             INSERT INTO dbo.IoLog SELECT 'DEL', Id FROM DELETED;
         END;",
    )
    .unwrap();
    let qr_io_upd = exec_batch(
        &engine,
        "DECLARE @U dbo.ItemUpdates;
         INSERT INTO @U VALUES (7, 1, 'AfterIo');
         UPDATE T
         SET T.Name = S.Name
         OUTPUT S.Seq, inserted.Id, deleted.Name, inserted.Name
         FROM dbo.IoItems T
         JOIN @U S ON T.Id = S.Id;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr_io_upd.rows.len(), 1);
    assert_eq!(qr_io_upd.rows[0][0].to_integer_i64(), Some(7));
    assert_eq!(qr_io_upd.rows[0][1].to_integer_i64(), Some(1));
    assert_eq!(qr_io_upd.rows[0][2].to_string_value(), "Init");
    assert_eq!(qr_io_upd.rows[0][3].to_string_value(), "AfterIo");

    let qr_io_del = exec_batch(
        &engine,
        "DECLARE @D dbo.ItemUpdates;
         INSERT INTO @D VALUES (8, 1, 'DelIo');
         DELETE T
         OUTPUT S.Seq, deleted.Id, deleted.Name
         FROM dbo.IoItems T
         JOIN @D S ON T.Id = S.Id;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr_io_del.rows.len(), 1);
    assert_eq!(qr_io_del.rows[0][0].to_integer_i64(), Some(8));
    assert_eq!(qr_io_del.rows[0][1].to_integer_i64(), Some(1));
    assert_eq!(qr_io_del.rows[0][2].to_string_value(), "Init");
}

// ============================================================================
// Matrix 17: Unique index creation/writes & incoming FK UPDATE validation
//            (regression tests for O(N^2) unique checks & O(rows*tables) FK scan)
// ============================================================================
#[test]
fn matrix_17_unique_index_and_incoming_fk_update_regression() {
    let engine = Engine::new();

    // 1. Bulk 1,500 rows + CREATE UNIQUE CLUSTERED INDEX + duplicate rejection on INSERT/UPDATE
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M17_Source (Id INT NOT NULL);
         CREATE TABLE dbo.M17_Events (
             Grp INT NOT NULL,
             Seq INT NOT NULL,
             Label NVARCHAR(20) NULL
         );",
    )
    .unwrap();
    let mut i = 1usize;
    while i <= 1_500 {
        let end = (i + 499).min(1_500);
        let vals: Vec<String> = (i..=end).map(|k| format!("(1, {k}, N'R{k}')")).collect();
        exec_batch(
            &engine,
            &format!(
                "INSERT INTO dbo.M17_Events (Grp, Seq, Label) VALUES {};",
                vals.join(",")
            ),
        )
        .unwrap();
        i = end + 1;
    }
    exec_batch(
        &engine,
        "CREATE UNIQUE CLUSTERED INDEX CX_M17_Events ON dbo.M17_Events (Grp, Seq);",
    )
    .unwrap();

    // Duplicate INSERT rejected
    assert!(
        exec_batch(
            &engine,
            "INSERT INTO dbo.M17_Events (Grp, Seq, Label) VALUES (1, 750, N'DUP');"
        )
        .is_err(),
        "duplicate insert must violate unique index"
    );

    // Batch INSERT ... SELECT atomicity: row 2 collides with existing Seq=1, so 0 new rows commit
    assert!(
        exec_batch(
            &engine,
            "INSERT INTO dbo.M17_Events (Grp, Seq, Label)
             SELECT 1, 9999, N'NEW1'
             UNION ALL
             SELECT 1, 1, N'COLLIDE';"
        )
        .is_err(),
        "batch insert containing duplicate key must fail"
    );
    let cnt = engine
        .query("SELECT COUNT(*) FROM dbo.M17_Events;")
        .unwrap();
    assert_eq!(cnt.rows[0][0].to_integer_i64(), Some(1_500));

    // Non-key UPDATE succeeds cleanly across all 1,500 rows
    exec_batch(&engine, "UPDATE dbo.M17_Events SET Label = N'UPDATED';").unwrap();

    // Key UPDATE collision rejected; moving to a free key succeeds
    assert!(
        exec_batch(
            &engine,
            "UPDATE dbo.M17_Events SET Seq = 2 WHERE Seq = 1;"
        )
        .is_err(),
        "colliding unique index key update must fail"
    );
    exec_batch(
        &engine,
        "UPDATE dbo.M17_Events SET Seq = 5000 WHERE Seq = 1;
         UPDATE dbo.M17_Events SET Seq = 1 WHERE Seq = 2;",
    )
    .unwrap();

    // 2. CREATE UNIQUE INDEX rejects existing duplicates (NULLs, case-insensitive strings, composite)
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M17_NullDup (Code NVARCHAR(20) NULL);
         INSERT INTO dbo.M17_NullDup VALUES (NULL), (NULL);",
    )
    .unwrap();
    assert!(
        exec_batch(&engine, "CREATE UNIQUE INDEX UX_NullDup ON dbo.M17_NullDup (Code);").is_err(),
        "duplicate NULLs must fail CREATE UNIQUE INDEX"
    );

    exec_batch(
        &engine,
        "CREATE TABLE dbo.M17_Filtered (Code NVARCHAR(20) NULL);
         INSERT INTO dbo.M17_Filtered VALUES (NULL), (NULL), (N'A'), (N'B');
         CREATE UNIQUE INDEX UX_Filtered ON dbo.M17_Filtered (Code) WHERE Code IS NOT NULL;",
    )
    .unwrap();
    assert!(
        exec_batch(&engine, "INSERT INTO dbo.M17_Filtered VALUES (N'a');").is_err(),
        "case-insensitive duplicate must fail filtered unique index"
    );
    exec_batch(&engine, "INSERT INTO dbo.M17_Filtered VALUES (NULL);").unwrap();

    // 3. Parent table with incoming FK: non-key bulk UPDATE succeeds; key UPDATE enforces NO ACTION & CASCADE
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M17_Parent (Id INT NOT NULL PRIMARY KEY, IsActive BIT NOT NULL);
         CREATE TABLE dbo.M17_ChildBlock (
             Id INT NOT NULL PRIMARY KEY,
             ParentId INT NOT NULL REFERENCES dbo.M17_Parent(Id)
         );
         CREATE TABLE dbo.M17_ParentCascade (Id INT NOT NULL PRIMARY KEY, IsActive BIT NOT NULL);
         CREATE TABLE dbo.M17_ChildCascade (
             Id INT NOT NULL PRIMARY KEY,
             ParentId INT NOT NULL REFERENCES dbo.M17_ParentCascade(Id) ON UPDATE CASCADE
         );",
    )
    .unwrap();
    let mut j = 1usize;
    while j <= 1_500 {
        let end = (j + 499).min(1_500);
        let vals: Vec<String> = (j..=end).map(|k| format!("({k}, 0)")).collect();
        exec_batch(
            &engine,
            &format!(
                "INSERT INTO dbo.M17_Parent (Id, IsActive) VALUES {};",
                vals.join(",")
            ),
        )
        .unwrap();
        j = end + 1;
    }
    exec_batch(
        &engine,
        "INSERT INTO dbo.M17_ChildBlock VALUES (1, 1);
         INSERT INTO dbo.M17_ParentCascade VALUES (10, 0);
         INSERT INTO dbo.M17_ChildCascade VALUES (1, 10);",
    )
    .unwrap();

    exec_batch(&engine, "UPDATE dbo.M17_Parent SET IsActive = 1;").unwrap();
    assert!(
        exec_batch(&engine, "UPDATE dbo.M17_Parent SET Id = 9999 WHERE Id = 1;").is_err(),
        "NO ACTION incoming FK must block referenced key update"
    );
    exec_batch(&engine, "UPDATE dbo.M17_ParentCascade SET Id = 20 WHERE Id = 10;").unwrap();
    let cascaded = engine
        .query("SELECT ParentId FROM dbo.M17_ChildCascade WHERE Id = 1;")
        .unwrap();
    assert_eq!(cascaded.rows[0][0].to_integer_i64(), Some(20));
}

// ============================================================================
// Matrix 18: Shape-only semi-join probes & statement-scoped virtual table cache
//            (verifies decorrelated NOT EXISTS on sys.* joins + DDL freshness)
// ============================================================================
#[test]
fn matrix_18_semi_join_shape_probe_and_virtual_table_cache_freshness() {
    let engine = Engine::new();

    exec_batch(
        &engine,
        "CREATE TABLE dbo.M18_Base (Id INT PRIMARY KEY, Name NVARCHAR(30) NOT NULL);
         CREATE TABLE dbo.M18_Snapshot (
             SchemaName SYSNAME NOT NULL,
             ObjectName SYSNAME NOT NULL
         );
         INSERT INTO dbo.M18_Snapshot (SchemaName, ObjectName)
         VALUES (N'dbo', N'M18_Base'),
                (N'dbo', N'usp_M18_Proc'),
                (N'dbo', N'usp_M18_Missing');",
    )
    .unwrap();
    exec_batch(
        &engine,
        "CREATE PROCEDURE dbo.usp_M18_Proc AS BEGIN SELECT 1; END;",
    )
    .unwrap();

    // 1. Decorrelated DELETE ... WHERE NOT EXISTS over multi-table (sys.schemas, sys.objects)
    exec_batch(
        &engine,
        "DELETE snap
         FROM dbo.M18_Snapshot snap
         WHERE NOT EXISTS (
             SELECT 1
             FROM sys.schemas s, sys.objects o
             WHERE s.schema_id = o.schema_id
               AND s.name = snap.SchemaName
               AND o.name = snap.ObjectName
         );",
    )
    .unwrap();
    let remaining = engine
        .query("SELECT ObjectName FROM dbo.M18_Snapshot ORDER BY ObjectName;")
        .unwrap();
    let names: Vec<String> = remaining
        .rows
        .iter()
        .map(|r| r[0].to_string_value())
        .collect();
    assert_eq!(names, vec!["M18_Base", "usp_M18_Proc"]);

    // 2. Derived-table self-join over sys.schemas + sys.objects within one statement
    let self_join = exec_batch(
        &engine,
        "SELECT c.ObjectName, p.ObjectName AS ParentName
         FROM (
             SELECT o.object_id, o.parent_object_id, s.name AS SchemaName, o.name AS ObjectName
             FROM sys.schemas s, sys.objects o
             WHERE s.schema_id = o.schema_id
         ) c
         LEFT OUTER JOIN (
             SELECT o.object_id, o.name AS ObjectName
             FROM sys.schemas s, sys.objects o
             WHERE s.schema_id = o.schema_id
         ) p ON p.object_id = c.parent_object_id
         WHERE c.ObjectName = N'M18_Base';",
    )
    .unwrap()
    .unwrap();
    assert_eq!(self_join.rows.len(), 1);
    assert_eq!(self_join.rows[0][0].to_string_value(), "M18_Base");

    // 3. Cache is statement-scoped: DDL between statements is immediately visible
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M18_LateTable (Id INT NOT NULL, Extra NVARCHAR(10) NULL);",
    )
    .unwrap();
    let after_create = engine
        .query("SELECT COUNT(*) FROM sys.objects WHERE name = N'M18_LateTable';")
        .unwrap();
    assert_eq!(after_create.rows[0][0].to_integer_i64(), Some(1));
    let cols_after_create = engine
        .query(
            "SELECT COUNT(*)
             FROM sys.all_columns A
             CROSS JOIN sys.all_columns B
             WHERE A.name = N'Extra' AND B.name = N'Extra';",
        )
        .unwrap();
    assert!(cols_after_create.rows[0][0].to_integer_i64().unwrap() >= 1);

    exec_batch(&engine, "DROP TABLE dbo.M18_LateTable;").unwrap();
    let after_drop = engine
        .query("SELECT COUNT(*) FROM sys.objects WHERE name = N'M18_LateTable';")
        .unwrap();
    assert_eq!(after_drop.rows[0][0].to_integer_i64(), Some(0));

    // 4. Newly inserted snapshot row matched by EXISTS over sys.objects after CREATE TABLE
    exec_batch(
        &engine,
        "INSERT INTO dbo.M18_Snapshot VALUES (N'dbo', N'M18_LateTable');",
    )
    .unwrap();
    let missing_cnt = engine
        .query(
            "SELECT COUNT(*)
             FROM dbo.M18_Snapshot snap
             WHERE NOT EXISTS (
                 SELECT 1
                 FROM sys.schemas s, sys.objects o
                 WHERE s.schema_id = o.schema_id
                   AND s.name = snap.SchemaName
                   AND o.name = snap.ObjectName
             );",
        )
        .unwrap();
    assert_eq!(missing_cnt.rows[0][0].to_integer_i64(), Some(1));
}

// ============================================================================
// Matrix 19: Single-row loop INSERTs into PRIMARY KEY / UNIQUE tables
//            (regression test for O(N^2) unique checks + cache invalidation)
// ============================================================================
#[test]
fn matrix_19_single_row_pk_loop_inserts_and_invalidation() {
    let engine = Engine::new();

    // 1. 900 single-row INSERTs inside a WHILE loop into a PRIMARY KEY table variable
    let qr = exec_batch(
        &engine,
        "DECLARE @tbl TABLE (listpos INT IDENTITY(1, 1) NOT NULL, number INT NOT NULL PRIMARY KEY);
         DECLARE @i INT = 1;
         WHILE @i <= 900
         BEGIN
             INSERT INTO @tbl (number) VALUES (@i);
             SET @i = @i + 1;
         END
         SELECT COUNT(*), MIN(number), MAX(number) FROM @tbl;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(qr.rows[0][0].to_integer_i64(), Some(900));
    assert_eq!(qr.rows[0][1].to_integer_i64(), Some(1));
    assert_eq!(qr.rows[0][2].to_integer_i64(), Some(900));

    // 2. Duplicate detection, DELETE/UPDATE invalidation, CHECK-failure non-poisoning, and ROLLBACK safety
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M19_Pk (
             Id INT NOT NULL PRIMARY KEY,
             Val INT NOT NULL CHECK (Val > 0)
         );
         DECLARE @k INT = 1;
         WHILE @k <= 50
         BEGIN
             INSERT INTO dbo.M19_Pk (Id, Val) VALUES (@k, @k);
             SET @k = @k + 1;
         END",
    )
    .unwrap();

    // Duplicate fails
    assert!(exec_batch(&engine, "INSERT INTO dbo.M19_Pk (Id, Val) VALUES (25, 25);").is_err());

    // Failed CHECK does not poison cache for Id=100
    assert!(exec_batch(&engine, "INSERT INTO dbo.M19_Pk (Id, Val) VALUES (100, -5);").is_err());
    exec_batch(&engine, "INSERT INTO dbo.M19_Pk (Id, Val) VALUES (100, 100);").unwrap();

    // DELETE invalidates cache -> re-inserting Id=25 succeeds
    exec_batch(&engine, "DELETE FROM dbo.M19_Pk WHERE Id = 25;").unwrap();
    exec_batch(&engine, "INSERT INTO dbo.M19_Pk (Id, Val) VALUES (25, 250);").unwrap();

    // UPDATE invalidates cache -> re-inserting old Id=30 succeeds
    exec_batch(&engine, "UPDATE dbo.M19_Pk SET Id = 300 WHERE Id = 30;").unwrap();
    exec_batch(&engine, "INSERT INTO dbo.M19_Pk (Id, Val) VALUES (30, 30);").unwrap();

    // ROLLBACK does not leak Id=400 into cache
    exec_batch(
        &engine,
        "BEGIN TRANSACTION;
         INSERT INTO dbo.M19_Pk (Id, Val) VALUES (400, 400);
         ROLLBACK TRANSACTION;",
    )
    .unwrap();
    exec_batch(&engine, "INSERT INTO dbo.M19_Pk (Id, Val) VALUES (400, 400);").unwrap();

    let final_cnt = engine.query("SELECT COUNT(*) FROM dbo.M19_Pk;").unwrap();
    assert_eq!(final_cnt.rows[0][0].to_integer_i64(), Some(53));
}

// ============================================================================
// Matrix 20: DML & Query Cliff Regressions (v0.3.47)
//            Covers indexed DELETE, OFFSET/FETCH, DISTINCT aggregates,
//            outgoing FK skip on UPDATE, MERGE hash join + fallback,
//            window+subquery RowContext fork, and read-only CTE views/iTVFs.
// ============================================================================
#[test]
fn matrix_20_dml_query_cliff_regressions() {
    let engine = Engine::new();

    // 1. Indexed DELETE removes only target row without losing other rows.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M20_Del (Id INT PRIMARY KEY, Val INT NOT NULL);
         CREATE INDEX IX_M20_Del_Val ON dbo.M20_Del (Val);
         WITH N(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM N WHERE n < 200)
         INSERT INTO dbo.M20_Del (Id, Val) SELECT n, n * 10 FROM N OPTION (MAXRECURSION 0);
         DELETE FROM dbo.M20_Del WHERE Id = 100;",
    )
    .unwrap();
    let del_chk = engine
        .query("SELECT COUNT(*), SUM(CASE WHEN Id = 100 THEN 1 ELSE 0 END) FROM dbo.M20_Del;")
        .unwrap();
    assert_eq!(del_chk.rows[0][0].to_integer_i64(), Some(199));
    assert_eq!(del_chk.rows[0][1].to_integer_i64(), Some(0));

    // 2. OFFSET / FETCH slicing, OFFSET past end, and FETCH <= 0 Msg 10744.
    let page = engine
        .query("SELECT Id FROM dbo.M20_Del ORDER BY Id OFFSET 10 ROWS FETCH NEXT 5 ROWS ONLY;")
        .unwrap();
    let page_ids: Vec<i64> = page
        .rows
        .iter()
        .map(|r| r[0].to_integer_i64().unwrap())
        .collect();
    assert_eq!(page_ids, vec![11, 12, 13, 14, 15]);
    let empty_page = engine
        .query("SELECT Id FROM dbo.M20_Del ORDER BY Id OFFSET 500 ROWS FETCH NEXT 5 ROWS ONLY;")
        .unwrap();
    assert!(empty_page.rows.is_empty());
    assert!(engine
        .query("SELECT Id FROM dbo.M20_Del ORDER BY Id OFFSET 0 ROWS FETCH NEXT 0 ROWS ONLY;")
        .is_err());

    // 3. DISTINCT aggregates (COUNT/SUM/AVG/STDEV) including string case/trailing-space folding.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M20_Agg (Val INT NOT NULL, Tag VARCHAR(20) NOT NULL);
         INSERT INTO dbo.M20_Agg (Val, Tag) VALUES
             (10, 'One'), (10, 'one  '), (20, 'TWO'), (30, 'Two'), (30, 'Three');",
    )
    .unwrap();
    let agg = engine
        .query(
            "SELECT COUNT(DISTINCT Val), SUM(DISTINCT Val), AVG(DISTINCT Val), COUNT(DISTINCT Tag)
             FROM dbo.M20_Agg;",
        )
        .unwrap();
    assert_eq!(agg.rows[0][0].to_integer_i64(), Some(3));
    assert_eq!(agg.rows[0][1].to_integer_i64(), Some(60));
    assert_eq!(agg.rows[0][2].to_integer_i64(), Some(20));
    assert_eq!(agg.rows[0][3].to_integer_i64(), Some(3));

    // 4. UPDATE on child table: non-FK update succeeds; valid FK update succeeds; invalid FK fails.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M20_Parent (Id INT PRIMARY KEY);
         INSERT INTO dbo.M20_Parent VALUES (1), (2);
         CREATE TABLE dbo.M20_Child (
             Id INT PRIMARY KEY,
             ParentId INT NOT NULL,
             Note VARCHAR(20) NOT NULL,
             CONSTRAINT FK_M20_Child_Parent FOREIGN KEY (ParentId) REFERENCES dbo.M20_Parent(Id)
         );
         INSERT INTO dbo.M20_Child VALUES (10, 1, 'old'), (11, 2, 'old');",
    )
    .unwrap();
    exec_batch(&engine, "UPDATE dbo.M20_Child SET Note = 'new';").unwrap();
    exec_batch(
        &engine,
        "UPDATE dbo.M20_Child SET ParentId = 2 WHERE Id = 10;",
    )
    .unwrap();
    assert!(exec_batch(
        &engine,
        "UPDATE dbo.M20_Child SET ParentId = 999 WHERE Id = 10;"
    )
    .is_err());

    // 5. MERGE hash join: MATCHED UPDATE/DELETE, NOT MATCHED INSERT, NOT MATCHED BY SOURCE DELETE,
    //    NULL non-match, residual ON predicate, Error 8672 duplicate match, and non-equi fallback.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M20_MT (Id INT NULL, Val INT NOT NULL);
         CREATE TABLE dbo.M20_MS (Id INT NULL, Val INT NOT NULL);
         INSERT INTO dbo.M20_MT VALUES (1, 10), (2, 20), (3, 30), (NULL, 99);
         INSERT INTO dbo.M20_MS VALUES (2, 200), (3, -1), (4, 400), (NULL, 88);
         MERGE INTO dbo.M20_MT AS t
         USING dbo.M20_MS AS s
         ON t.Id = s.Id
         WHEN MATCHED AND s.Val < 0 THEN DELETE
         WHEN MATCHED THEN UPDATE SET t.Val = s.Val
         WHEN NOT MATCHED THEN INSERT (Id, Val) VALUES (s.Id, s.Val)
         WHEN NOT MATCHED BY SOURCE THEN DELETE;",
    )
    .unwrap();
    let merged = engine
        .query("SELECT Id, Val FROM dbo.M20_MT ORDER BY Id;")
        .unwrap();
    assert_eq!(merged.rows.len(), 3);
    assert!(merged.rows[0][0].is_null());
    assert_eq!(merged.rows[0][1].to_integer_i64(), Some(88));
    assert_eq!(merged.rows[1][0].to_integer_i64(), Some(2));
    assert_eq!(merged.rows[1][1].to_integer_i64(), Some(200));
    assert_eq!(merged.rows[2][0].to_integer_i64(), Some(4));
    assert_eq!(merged.rows[2][1].to_integer_i64(), Some(400));

    // Duplicate match triggers Error 8672 under hash join path.
    exec_batch(&engine, "INSERT INTO dbo.M20_MS VALUES (2, 999);").unwrap();
    let dup_err = exec_batch(
        &engine,
        "MERGE INTO dbo.M20_MT AS t
         USING dbo.M20_MS AS s
         ON t.Id = s.Id
         WHEN MATCHED THEN UPDATE SET t.Val = s.Val;",
    );
    assert!(
        dup_err.is_err(),
        "duplicate MERGE source match must fail with Error 8672"
    );

    // Equi + residual predicate in ON.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M20_MT2 (Id INT NOT NULL, Ver INT NOT NULL, Val INT NOT NULL);
         CREATE TABLE dbo.M20_MS2 (Id INT NOT NULL, Ver INT NOT NULL, Val INT NOT NULL);
         INSERT INTO dbo.M20_MT2 VALUES (1, 1, 10), (2, 5, 20);
         INSERT INTO dbo.M20_MS2 VALUES (1, 2, 100), (2, 1, 200);
         MERGE INTO dbo.M20_MT2 AS t
         USING dbo.M20_MS2 AS s
         ON t.Id = s.Id AND s.Ver > t.Ver
         WHEN MATCHED THEN UPDATE SET t.Val = s.Val;",
    )
    .unwrap();
    let res_merge = engine
        .query("SELECT Id, Val FROM dbo.M20_MT2 ORDER BY Id;")
        .unwrap();
    assert_eq!(res_merge.rows[0][1].to_integer_i64(), Some(100));
    assert_eq!(res_merge.rows[1][1].to_integer_i64(), Some(20));

    // 6. Window function combined with scalar subquery preserves all window values.
    let win_sub = engine
        .query(
            "SELECT Id, ROW_NUMBER() OVER (ORDER BY Id) AS rn, (SELECT 42) AS k
             FROM dbo.M20_Del
             WHERE Id <= 20
             ORDER BY Id;",
        )
        .unwrap();
    assert_eq!(win_sub.rows.len(), 20);
    for (idx, row) in win_sub.rows.iter().enumerate() {
        assert_eq!(row[1].to_integer_i64(), Some((idx + 1) as i64));
        assert_eq!(row[2].to_integer_i64(), Some(42));
    }

    // 7. Read-only WITH CTE view, recursive CTE view, and InlineTableWithCte TVF via CROSS APPLY.
    exec_batch(
        &engine,
        "CREATE VIEW dbo.v_M20_Cte AS
         WITH c AS (SELECT Id, Val FROM dbo.M20_Del WHERE Id <= 5)
         SELECT Id, Val FROM c;
         GO
         CREATE VIEW dbo.v_M20_RecCte AS
         WITH n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 5)
         SELECT x FROM n;
         GO
         CREATE FUNCTION dbo.tvf_M20_Cte(@cap INT)
         RETURNS TABLE AS RETURN (
             WITH c AS (SELECT Id FROM dbo.M20_Del WHERE Id <= @cap)
             SELECT Id FROM c
         );",
    )
    .unwrap();
    let v_res = engine
        .query("SELECT COUNT(*) FROM dbo.v_M20_Cte;")
        .unwrap();
    assert_eq!(v_res.rows[0][0].to_integer_i64(), Some(5));
    let vr_res = engine
        .query("SELECT SUM(x) FROM dbo.v_M20_RecCte;")
        .unwrap();
    assert_eq!(vr_res.rows[0][0].to_integer_i64(), Some(15));
    let tvf_res = engine
        .query(
            "SELECT COUNT(*)
             FROM dbo.M20_Parent p
             CROSS APPLY dbo.tvf_M20_Cte(p.Id) f;",
        )
        .unwrap();
    assert_eq!(tvf_res.rows[0][0].to_integer_i64(), Some(3));
}

// ============================================================================
// Matrix 21: SQL Server 2019 Verified Correctness Quick Wins + TRIM/OBJECT_ID
// ============================================================================
#[test]
fn matrix_21_sqlserver_correctness_quick_wins() {
    let engine = Engine::new();

    // 1. DATENAME hour / minute / second / millisecond (verified vs SQL Server 2019: 14, 30, 45, 123)
    let dn = engine
        .query(
            "SELECT DATENAME(hour, CAST('2026-03-15 14:30:45.123' AS DATETIME2)),
                    DATENAME(minute, CAST('2026-03-15 14:30:45.123' AS DATETIME2)),
                    DATENAME(second, CAST('2026-03-15 14:30:45.123' AS DATETIME2)),
                    DATENAME(millisecond, CAST('2026-03-15 14:30:45.123' AS DATETIME2));",
        )
        .unwrap();
    assert_eq!(dn.rows[0][0].to_string_value(), "14");
    assert_eq!(dn.rows[0][1].to_string_value(), "30");
    assert_eq!(dn.rows[0][2].to_string_value(), "45");
    assert_eq!(dn.rows[0][3].to_string_value(), "123");

    // Space-separated DATETIME also resolves time parts.
    let dn_dt = engine
        .query(
            "SELECT DATENAME(hour, CAST('2026-03-15 09:05:07' AS DATETIME)),
                    DATENAME(minute, CAST('2026-03-15 09:05:07' AS DATETIME)),
                    DATENAME(second, CAST('2026-03-15 09:05:07' AS DATETIME));",
        )
        .unwrap();
    assert_eq!(dn_dt.rows[0][0].to_string_value(), "9");
    assert_eq!(dn_dt.rows[0][1].to_string_value(), "5");
    assert_eq!(dn_dt.rows[0][2].to_string_value(), "7");

    // 2. INTERSECT / EXCEPT: SqlHashKey equality + deduplication (verified vs SQL Server 2019).
    let ic = engine
        .query("SELECT 'abc' AS v INTERSECT SELECT 'ABC' AS v;")
        .unwrap();
    assert_eq!(ic.rows.len(), 1);
    let es = engine
        .query("SELECT 1 AS v EXCEPT SELECT CAST(1.0 AS DECIMAL(5,1)) AS v;")
        .unwrap();
    assert_eq!(es.rows.len(), 0);
    let ed = engine
        .query("SELECT x FROM (VALUES (1), (1)) AS a(x) EXCEPT SELECT 2;")
        .unwrap();
    assert_eq!(ed.rows.len(), 1);
    let id = engine
        .query("SELECT 1 AS x INTERSECT SELECT x FROM (VALUES (1), (1)) AS b(x);")
        .unwrap();
    assert_eq!(id.rows.len(), 1);

    // 3. ROUND: exact decimal math, NULL 3rd arg == 0, TINYINT promotion, Msg 8115 overflow (verified vs SQL Server 2019).
    let rnd = engine
        .query(
            "SELECT ROUND(123.456, 2, NULL),
                    ROUND(CAST(1.15 AS DECIMAL(10,2)), 2, 1),
                    ROUND(CAST(2.30 AS DECIMAL(10,2)), 2, 1),
                    ROUND(CAST(1.235 AS DECIMAL(10,3)), 2, 0),
                    ROUND(CAST(-1.235 AS DECIMAL(10,3)), 2, 0),
                    ROUND(CAST(125.6 AS DECIMAL(10,1)), -1, 0),
                    ROUND(CAST(125.6 AS DECIMAL(10,1)), -1, 1),
                    ROUND(CAST(250 AS TINYINT), -2);",
        )
        .unwrap();
    assert_eq!(rnd.rows[0][0].to_string_value(), "123.460");
    assert_eq!(rnd.rows[0][1].to_string_value(), "1.15");
    assert_eq!(rnd.rows[0][2].to_string_value(), "2.30");
    assert_eq!(rnd.rows[0][3].to_string_value(), "1.240");
    assert_eq!(rnd.rows[0][4].to_string_value(), "-1.240");
    assert_eq!(rnd.rows[0][5].to_string_value(), "130.0");
    assert_eq!(rnd.rows[0][6].to_string_value(), "120.0");
    assert_eq!(rnd.rows[0][7], Value::Int(300));

    let ovf_int = engine
        .query("SELECT ROUND(CAST(2147483647 AS INT), -1);")
        .unwrap_err();
    assert_eq!(ovf_int.number(), 8115);
    let ovf_big = engine
        .query("SELECT ROUND(CAST(9223372036854775807 AS BIGINT), -1);")
        .unwrap_err();
    assert_eq!(ovf_big.number(), 8115);

    // 4. COALESCE: recognizes CAST(NULL AS INT) and propagates Msg 245 instead of swallowing errors.
    let co = engine
        .query("SELECT COALESCE(CAST(NULL AS INT), '10');")
        .unwrap();
    assert_eq!(co.rows[0][0], Value::Int(10));
    let co_err = engine
        .query("SELECT COALESCE(CAST(NULL AS INT), 'abc');")
        .unwrap_err();
    assert_eq!(co_err.number(), 245);

    // 5. IIF: rejects non-boolean float/decimal/string conditions with Msg 4145.
    assert_eq!(
        engine.query("SELECT IIF(1 = 1, 'T', 'F');").unwrap().rows[0][0].to_string_value(),
        "T"
    );
    assert_eq!(
        engine.query("SELECT IIF(0.0, 'T', 'F');").unwrap_err().number(),
        4145
    );
    assert_eq!(
        engine
            .query("SELECT IIF('false', 'T', 'F');")
            .unwrap_err()
            .number(),
        4145
    );

    // 6. REPLACE: Unicode multi-codepoint lowercase expansion (verified vs SQL Server 2019: N'Xstanbul').
    let rep = engine
        .query("SELECT REPLACE(N'İstanbul', N'İ', N'X'), REPLACE('Hello World', 'world', 'SQL');")
        .unwrap();
    assert_eq!(rep.rows[0][0].to_string_value(), "Xstanbul");
    assert_eq!(rep.rows[0][1].to_string_value(), "Hello SQL");

    // 7. TRY_CAST / TRY_CONVERT: explicitly disallowed conversions still raise Msg 529.
    assert_eq!(
        engine
            .query("SELECT TRY_CAST(CAST('<a/>' AS XML) AS INT);")
            .unwrap_err()
            .number(),
        529
    );
    assert_eq!(
        engine
            .query("SELECT TRY_CONVERT(INT, CAST('<a/>' AS XML));")
            .unwrap_err()
            .number(),
        529
    );
    assert!(engine
        .query("SELECT TRY_CAST('not_an_int' AS INT);")
        .unwrap()
        .rows[0][0]
        .is_null());

    // 8. OBJECT_ID on virtual system views resolves without materializing rows.
    let oid = engine
        .query("SELECT OBJECT_ID('sys.columns'), OBJECT_ID('sys.does_not_exist');")
        .unwrap();
    assert!(!oid.rows[0][0].is_null());
    assert!(oid.rows[0][1].is_null());

    // 9. Deeply nested TRIM(...) parses linearly and evaluates accurately (including LEADING/TRAILING/column).
    let mut nested = "'  hello  '".to_string();
    for _ in 0..24 {
        nested = format!("TRIM({nested})");
    }
    let trim_deep = engine.query(&format!("SELECT {nested};")).unwrap();
    assert_eq!(trim_deep.rows[0][0].to_string_value(), "hello");

    let trim_modes = engine
        .query(
            "SELECT TRIM(LEADING 'x' FROM 'xxabxx'),
                    TRIM(TRAILING 'x' FROM 'xxabxx'),
                    TRIM('x' FROM 'xxabxx'),
                    TRIM(LEADING FROM '  ab  ');",
        )
        .unwrap();
    assert_eq!(trim_modes.rows[0][0].to_string_value(), "abxx");
    assert_eq!(trim_modes.rows[0][1].to_string_value(), "xxab");
    assert_eq!(trim_modes.rows[0][2].to_string_value(), "ab");
    assert_eq!(trim_modes.rows[0][3].to_string_value(), "ab  ");

    exec_batch(
        &engine,
        "CREATE TABLE dbo.M21_TrimCol (LEADING VARCHAR(20));
         INSERT INTO dbo.M21_TrimCol VALUES ('  ok  ');",
    )
    .unwrap();
    let trim_col = engine
        .query("SELECT TRIM(LEADING) FROM dbo.M21_TrimCol;")
        .unwrap();
    assert_eq!(trim_col.rows[0][0].to_string_value(), "ok");
}

// ============================================================================
// Matrix 22: UPDATE single-eval, MERGE constraints & triggers, inline UNIQUE index
// ============================================================================
#[test]
fn matrix_22_update_merge_inline_index_correctness() {
    let engine = Engine::new();

    // 1. UPDATE with WITH CHECK OPTION evaluates SET expressions exactly once per row
    //    and does not leak @var mutations if validation fails.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M22_Items (Id INT PRIMARY KEY, Val INT NOT NULL);
         INSERT INTO dbo.M22_Items VALUES (1, 10), (2, 20);
         GO
         CREATE VIEW dbo.v_M22_Items AS
             SELECT Id, Val FROM dbo.M22_Items WHERE Val > 0 WITH CHECK OPTION;",
    )
    .unwrap();
    let upd_cnt = exec_batch(
        &engine,
        "DECLARE @n INT = 0;
         UPDATE dbo.v_M22_Items SET @n = @n + 1, Val = Val + 1;
         SELECT @n, SUM(Val) FROM dbo.M22_Items;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(upd_cnt.rows[0][0].to_integer_i64(), Some(2));
    assert_eq!(upd_cnt.rows[0][1].to_integer_i64(), Some(32));

    // Matches live SQL Server 2019: fails with Msg 550 on row 1, stops before row 2,
    // and does NOT roll back local @var mutations (@m = 101, not 100 or 102).
    let failed_upd = exec_batch(
        &engine,
        "DECLARE @m INT = 100;
         BEGIN TRY
             UPDATE dbo.v_M22_Items SET @m = @m + 1, Val = -5;
         END TRY
         BEGIN CATCH
             SELECT ERROR_NUMBER(), @m;
         END CATCH",
    )
    .unwrap()
    .unwrap();
    assert_eq!(failed_upd.rows[0][0].to_integer_i64(), Some(550));
    assert_eq!(failed_upd.rows[0][1].to_integer_i64(), Some(101));

    // 2. MERGE enforces NOT NULL, CHECK, PK, UNIQUE, and unique indexes atomically before rewriting storage.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M22_MT (
             Id INT PRIMARY KEY,
             Code VARCHAR(10) NOT NULL UNIQUE,
             Val INT NOT NULL CHECK (Val > 0)
         );
         INSERT INTO dbo.M22_MT VALUES (1, 'A', 10), (2, 'B', 20);",
    )
    .unwrap();
    let exec_err_number = |sql: &str| {
        engine
            .execute_batch(parse_batch(sql).unwrap())
            .unwrap_err()
            .number()
    };
    // CHECK violation on UPDATE (SQL Server 2019: Msg 547)
    assert_eq!(
        exec_err_number(
            "MERGE INTO dbo.M22_MT AS t
             USING (VALUES (1, 'A', -5)) AS s(Id, Code, Val)
             ON t.Id = s.Id
             WHEN MATCHED THEN UPDATE SET t.Val = s.Val;"
        ),
        547
    );
    // NOT NULL violation on INSERT (SQL Server 2019: Msg 515)
    assert_eq!(
        exec_err_number(
            "MERGE INTO dbo.M22_MT AS t
             USING (VALUES (3, 'C', NULL)) AS s(Id, Code, Val)
             ON t.Id = s.Id
             WHEN NOT MATCHED THEN INSERT (Id, Code, Val) VALUES (s.Id, s.Code, s.Val);"
        ),
        515
    );
    // Duplicate UNIQUE constraint on INSERT (collides with existing row 'A'; SQL Server 2019: Msg 2627)
    assert_eq!(
        exec_err_number(
            "MERGE INTO dbo.M22_MT AS t
             USING (VALUES (3, 'A', 30)) AS s(Id, Code, Val)
             ON t.Id = s.Id
             WHEN NOT MATCHED THEN INSERT (Id, Code, Val) VALUES (s.Id, s.Code, s.Val);"
        ),
        2627
    );
    // Duplicate PK within two newly inserted source rows (must fail atomically; SQL Server 2019: Msg 2627)
    assert_eq!(
        exec_err_number(
            "MERGE INTO dbo.M22_MT AS t
             USING (VALUES (10, 'X', 100), (10, 'Y', 200)) AS s(Id, Code, Val)
             ON t.Id = s.Id
             WHEN NOT MATCHED THEN INSERT (Id, Code, Val) VALUES (s.Id, s.Code, s.Val);"
        ),
        2627
    );
    // Original rows remain completely intact after all failed MERGEs.
    let intact = engine
        .query("SELECT COUNT(*), SUM(Val) FROM dbo.M22_MT;")
        .unwrap();
    assert_eq!(intact.rows[0][0].to_integer_i64(), Some(2));
    assert_eq!(intact.rows[0][1].to_integer_i64(), Some(30));

    // 3. MERGE fires AFTER UPDATE (not AFTER INSERT + AFTER DELETE) for WHEN MATCHED THEN UPDATE,
    //    and fires AFTER INSERT / AFTER DELETE for INSERT / DELETE actions.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M22_Log (Evt VARCHAR(20) NOT NULL, RowId INT NOT NULL);
         CREATE TABLE dbo.M22_Trg (Id INT PRIMARY KEY, Val INT NOT NULL);
         INSERT INTO dbo.M22_Trg VALUES (1, 10), (2, 20);
         GO
         CREATE TRIGGER dbo.trg_M22_Ins ON dbo.M22_Trg AFTER INSERT AS
             INSERT INTO dbo.M22_Log SELECT 'INSERT', Id FROM INSERTED;
         GO
         CREATE TRIGGER dbo.trg_M22_Upd ON dbo.M22_Trg AFTER UPDATE AS
             INSERT INTO dbo.M22_Log SELECT 'UPDATE', Id FROM INSERTED;
         GO
         CREATE TRIGGER dbo.trg_M22_Del ON dbo.M22_Trg AFTER DELETE AS
             INSERT INTO dbo.M22_Log SELECT 'DELETE', Id FROM DELETED;
         GO
         MERGE INTO dbo.M22_Trg AS t
         USING (VALUES (1, 100), (3, 300)) AS s(Id, Val)
         ON t.Id = s.Id
         WHEN MATCHED THEN UPDATE SET t.Val = s.Val
         WHEN NOT MATCHED THEN INSERT (Id, Val) VALUES (s.Id, s.Val)
         WHEN NOT MATCHED BY SOURCE THEN DELETE;",
    )
    .unwrap();
    let log = engine
        .query("SELECT Evt, RowId FROM dbo.M22_Log ORDER BY Evt, RowId;")
        .unwrap();
    let events: Vec<(String, i64)> = log
        .rows
        .iter()
        .map(|r| (r[0].to_string_value(), r[1].to_integer_i64().unwrap()))
        .collect();
    assert_eq!(
        events,
        vec![
            ("DELETE".to_string(), 2),
            ("INSERT".to_string(), 3),
            ("UPDATE".to_string(), 1),
        ]
    );

    // 4. CREATE TABLE inline INDEX ... UNIQUE registers a real unique index (SQL Server 2019: Msg 2601),
    //    including composite and filtered inline UNIQUE indexes.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M22_InlineU (
             Id INT PRIMARY KEY,
             Email VARCHAR(50) NULL,
             INDEX IX_M22_Email UNIQUE (Email)
         );
         INSERT INTO dbo.M22_InlineU VALUES (1, 'a@example.com');",
    )
    .unwrap();
    assert_eq!(
        exec_err_number("INSERT INTO dbo.M22_InlineU VALUES (2, 'a@example.com');"),
        2601
    );

    exec_batch(
        &engine,
        "CREATE TABLE dbo.M22_InlineComp (
             A INT NOT NULL,
             B INT NOT NULL,
             INDEX IX_M22_AB UNIQUE (A, B)
         );
         INSERT INTO dbo.M22_InlineComp VALUES (1, 10), (1, 20);",
    )
    .unwrap();
    assert_eq!(
        exec_err_number("INSERT INTO dbo.M22_InlineComp VALUES (1, 10);"),
        2601
    );

    exec_batch(
        &engine,
        "CREATE TABLE dbo.M22_InlineFiltered (
             Id INT PRIMARY KEY,
             Tag VARCHAR(20) NULL,
             INDEX IX_M22_Tag UNIQUE (Tag) WHERE Tag IS NOT NULL
         );
         INSERT INTO dbo.M22_InlineFiltered VALUES (1, NULL), (2, NULL), (3, 'dup');",
    )
    .unwrap();
    assert_eq!(
        exec_err_number("INSERT INTO dbo.M22_InlineFiltered VALUES (4, 'dup');"),
        2601
    );
}

// ============================================================================
// MATRIX 23: MERGE @@ROWCOUNT / B-tree indexes / self-FK / atomic UPDATE
//            (verified 1:1 against live SQL Server 2019)
// ============================================================================
#[test]
fn matrix_23_merge_rowcount_indexes_atomic_update_fk() {
    let engine = Engine::new();
    let exec_err_number = |sql: &str| {
        engine
            .execute_batch(parse_batch(sql).unwrap())
            .unwrap_err()
            .number()
    };

    // 1. MERGE without OUTPUT sets @@ROWCOUNT = total affected rows (2 upd + 1 ins + 1 del = 4),
    //    and B-tree nonclustered indexes stay consistent with table rows after MERGE.
    let rc_qr = exec_batch(
        &engine,
        "CREATE TABLE dbo.M23_RC (Id INT PRIMARY KEY, Code VARCHAR(20) NOT NULL, Val INT NOT NULL);
         CREATE NONCLUSTERED INDEX IX_M23_RC_Code ON dbo.M23_RC (Code);
         INSERT INTO dbo.M23_RC VALUES (1, 'OLD1', 10), (2, 'OLD2', 20), (3, 'DEL3', 30);

         MERGE INTO dbo.M23_RC AS t
         USING (VALUES (1, 'NEW1', 11), (2, 'NEW2', 22), (4, 'INS4', 44)) AS s(Id, Code, Val)
         ON t.Id = s.Id
         WHEN MATCHED THEN UPDATE SET t.Code = s.Code, t.Val = s.Val
         WHEN NOT MATCHED THEN INSERT (Id, Code, Val) VALUES (s.Id, s.Code, s.Val)
         WHEN NOT MATCHED BY SOURCE THEN DELETE;
         SELECT @@ROWCOUNT AS rc;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(rc_qr.rows[0][0].to_integer_i64(), Some(4));

    // Verify indexed lookups return exact post-MERGE state (no stale deleted keys, no missing inserts).
    let idx_chk = engine
        .query(
            "SELECT
                 (SELECT COUNT(*) FROM dbo.M23_RC WITH (INDEX(IX_M23_RC_Code)) WHERE Code = 'DEL3') AS del3,
                 (SELECT COUNT(*) FROM dbo.M23_RC WITH (INDEX(IX_M23_RC_Code)) WHERE Code = 'OLD1') AS old1,
                 (SELECT COUNT(*) FROM dbo.M23_RC WITH (INDEX(IX_M23_RC_Code)) WHERE Code = 'NEW1') AS new1,
                 (SELECT COUNT(*) FROM dbo.M23_RC WITH (INDEX(IX_M23_RC_Code)) WHERE Code = 'INS4') AS ins4,
                 (SELECT COUNT(*) FROM dbo.M23_RC) AS total;",
        )
        .unwrap();
    assert_eq!(idx_chk.rows[0][0].to_integer_i64(), Some(0));
    assert_eq!(idx_chk.rows[0][1].to_integer_i64(), Some(0));
    assert_eq!(idx_chk.rows[0][2].to_integer_i64(), Some(1));
    assert_eq!(idx_chk.rows[0][3].to_integer_i64(), Some(1));
    assert_eq!(idx_chk.rows[0][4].to_integer_i64(), Some(3));

    // 2. Multi-row UPDATE failing on row 2 with CHECK (Msg 547) must roll back row 1 atomically
    //    while preserving local @var mutations (SQL Server 2019: @cnt = 2, table stays (1,10),(2,20)).
    let upd_chk = exec_batch(
        &engine,
        "CREATE TABLE dbo.M23_UChk (Id INT PRIMARY KEY, Val INT NOT NULL CHECK (Val > 0));
         INSERT INTO dbo.M23_UChk VALUES (1, 10), (2, 20);
         DECLARE @cnt INT = 0, @err INT = 0;
         BEGIN TRY
             UPDATE dbo.M23_UChk
             SET @cnt = @cnt + 1,
                 Val = CASE WHEN Id = 1 THEN 999 ELSE -5 END;
         END TRY
         BEGIN CATCH
             SET @err = ERROR_NUMBER();
         END CATCH;
         SELECT @err AS err, @cnt AS cnt;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(upd_chk.rows[0][0].to_integer_i64(), Some(547));
    assert_eq!(upd_chk.rows[0][1].to_integer_i64(), Some(2));
    let after_chk = engine
        .query("SELECT Id, Val FROM dbo.M23_UChk ORDER BY Id;")
        .unwrap();
    assert_eq!(after_chk.rows[0][1].to_integer_i64(), Some(10));
    assert_eq!(after_chk.rows[1][1].to_integer_i64(), Some(20));

    // 3. Multi-row UPDATE failing on row 2 with UNIQUE (Msg 2627) must roll back row 1 atomically.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M23_UUq (Id INT PRIMARY KEY, Code VARCHAR(20) NOT NULL UNIQUE);
         INSERT INTO dbo.M23_UUq VALUES (1, 'A'), (2, 'B'), (3, 'C');",
    )
    .unwrap();
    assert_eq!(
        exec_err_number(
            "UPDATE dbo.M23_UUq
             SET Code = CASE WHEN Id = 1 THEN 'Z' ELSE 'C' END
             WHERE Id IN (1, 2);"
        ),
        2627
    );
    let after_uq = engine
        .query("SELECT Code FROM dbo.M23_UUq ORDER BY Id;")
        .unwrap();
    assert_eq!(after_uq.rows[0][0].to_string_value(), "A");
    assert_eq!(after_uq.rows[1][0].to_string_value(), "B");
    assert_eq!(after_uq.rows[2][0].to_string_value(), "C");

    // 4. Multi-row UPDATE failing on row 2 with NOT NULL (Msg 515) must roll back row 1 atomically.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M23_UNn (Id INT PRIMARY KEY, Name VARCHAR(20) NOT NULL);
         INSERT INTO dbo.M23_UNn VALUES (1, 'One'), (2, 'Two');",
    )
    .unwrap();
    assert_eq!(
        exec_err_number(
            "UPDATE dbo.M23_UNn
             SET Name = CASE WHEN Id = 1 THEN 'Changed' ELSE NULL END;"
        ),
        515
    );
    let after_nn = engine
        .query("SELECT Name FROM dbo.M23_UNn ORDER BY Id;")
        .unwrap();
    assert_eq!(after_nn.rows[0][0].to_string_value(), "One");
    assert_eq!(after_nn.rows[1][0].to_string_value(), "Two");

    // 5. Intra-MERGE self-referencing FK: parent-before-child AND child-before-parent succeed,
    //    while a dangling FK fails with Msg 547 leaving the table intact.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M23_SelfFk (
             Id INT PRIMARY KEY,
             ParentId INT NULL REFERENCES dbo.M23_SelfFk(Id)
         );
         MERGE INTO dbo.M23_SelfFk AS t
         USING (VALUES (1, NULL), (2, 1)) AS s(Id, ParentId)
         ON t.Id = s.Id
         WHEN NOT MATCHED THEN INSERT (Id, ParentId) VALUES (s.Id, s.ParentId);",
    )
    .unwrap();
    let sf1 = engine
        .query("SELECT Id, ParentId FROM dbo.M23_SelfFk ORDER BY Id;")
        .unwrap();
    assert_eq!(sf1.rows.len(), 2);
    assert!(sf1.rows[0][1].is_null());
    assert_eq!(sf1.rows[1][1].to_integer_i64(), Some(1));

    exec_batch(
        &engine,
        "DELETE FROM dbo.M23_SelfFk;
         MERGE INTO dbo.M23_SelfFk AS t
         USING (VALUES (2, 1), (1, NULL)) AS s(Id, ParentId)
         ON t.Id = s.Id
         WHEN NOT MATCHED THEN INSERT (Id, ParentId) VALUES (s.Id, s.ParentId);",
    )
    .unwrap();
    let sf2 = engine
        .query("SELECT Id, ParentId FROM dbo.M23_SelfFk ORDER BY Id;")
        .unwrap();
    assert_eq!(sf2.rows.len(), 2);
    assert!(sf2.rows[0][1].is_null());
    assert_eq!(sf2.rows[1][1].to_integer_i64(), Some(1));

    assert_eq!(
        exec_err_number(
            "MERGE INTO dbo.M23_SelfFk AS t
             USING (VALUES (3, 999)) AS s(Id, ParentId)
             ON t.Id = s.Id
             WHEN NOT MATCHED THEN INSERT (Id, ParentId) VALUES (s.Id, s.ParentId);"
        ),
        547
    );
    let sf3 = engine.query("SELECT COUNT(*) FROM dbo.M23_SelfFk;").unwrap();
    assert_eq!(sf3.rows[0][0].to_integer_i64(), Some(2));

    // Negative check for DELETE self-FK fix: deleting only the referenced parent row still fails (Msg 547).
    assert_eq!(
        exec_err_number("DELETE FROM dbo.M23_SelfFk WHERE Id = 1;"),
        547
    );
    let sf4 = engine.query("SELECT COUNT(*) FROM dbo.M23_SelfFk;").unwrap();
    assert_eq!(sf4.rows[0][0].to_integer_i64(), Some(2));

    // 6. Multi-row UPDATE with ON UPDATE CASCADE failing on row 2 (CHECK Msg 547 / UNIQUE Msg 2627)
    //    must NOT leave cascaded child mutations behind (verified 1:1 against live SQL Server 2019).
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M23_CasParent (
             Id INT PRIMARY KEY,
             Val INT NOT NULL CHECK (Val > 0)
         );
         CREATE TABLE dbo.M23_CasChild (
             ParentId INT REFERENCES dbo.M23_CasParent(Id) ON UPDATE CASCADE
         );
         INSERT INTO dbo.M23_CasParent VALUES (1, 10), (2, 20);
         INSERT INTO dbo.M23_CasChild VALUES (1);",
    )
    .unwrap();
    assert_eq!(
        exec_err_number(
            "UPDATE dbo.M23_CasParent
             SET Id  = CASE WHEN Id = 1 THEN 100 ELSE Id END,
                 Val = CASE WHEN Id = 2 THEN -5  ELSE Val END;"
        ),
        547
    );
    let cas_p = engine
        .query("SELECT Id, Val FROM dbo.M23_CasParent ORDER BY Id;")
        .unwrap();
    let cas_c = engine
        .query("SELECT ParentId FROM dbo.M23_CasChild ORDER BY ParentId;")
        .unwrap();
    assert_eq!(cas_p.rows[0][0].to_integer_i64(), Some(1));
    assert_eq!(cas_p.rows[0][1].to_integer_i64(), Some(10));
    assert_eq!(cas_p.rows[1][0].to_integer_i64(), Some(2));
    assert_eq!(cas_p.rows[1][1].to_integer_i64(), Some(20));
    assert_eq!(cas_c.rows[0][0].to_integer_i64(), Some(1));

    // Also verify ON UPDATE CASCADE still commits child updates when the whole UPDATE succeeds.
    exec_batch(
        &engine,
        "UPDATE dbo.M23_CasParent SET Id = 100 WHERE Id = 1;",
    )
    .unwrap();
    let cas_c_ok = engine
        .query("SELECT ParentId FROM dbo.M23_CasChild ORDER BY ParentId;")
        .unwrap();
    assert_eq!(cas_c_ok.rows[0][0].to_integer_i64(), Some(100));
}

// ============================================================================
// MATRIX 24: General DML Atomicity Invariant
//            No target, child-FK cascade, or temporal-history writes before
//            every validation in DELETE / UPDATE / MERGE succeeds.
// ============================================================================
#[test]
fn matrix_24_general_dml_atomicity() {
    let engine = Engine::new();
    let exec_err_number = |sql: &str| {
        engine
            .execute_batch(parse_batch(sql).unwrap())
            .unwrap_err()
            .number()
    };

    // 1. DELETE on temporal parent with TWO incoming FKs (ChildA CASCADE, ChildB NO ACTION):
    //    when ChildB blocks the delete (Msg 547), ChildA must NOT be deleted and History must stay 0.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M24_TP (
             Id INT PRIMARY KEY,
             Val INT NOT NULL,
             SysStart DATETIME2 GENERATED ALWAYS AS ROW START NOT NULL,
             SysEnd DATETIME2 GENERATED ALWAYS AS ROW END NOT NULL,
             PERIOD FOR SYSTEM_TIME (SysStart, SysEnd)
         ) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.M24_TPHist));
         CREATE TABLE dbo.M24_ChildA (
             ParentId INT REFERENCES dbo.M24_TP(Id) ON DELETE CASCADE ON UPDATE CASCADE
         );
         CREATE TABLE dbo.M24_ChildB (
             ParentId INT REFERENCES dbo.M24_TP(Id)
         );
         INSERT INTO dbo.M24_TP (Id, Val) VALUES (1, 10), (2, 20);
         INSERT INTO dbo.M24_ChildA VALUES (1);
         INSERT INTO dbo.M24_ChildB VALUES (2);",
    )
    .unwrap();
    assert_eq!(
        exec_err_number("DELETE FROM dbo.M24_TP WHERE Id IN (1, 2);"),
        547
    );
    assert_eq!(
        engine.query("SELECT COUNT(*) FROM dbo.M24_TP;").unwrap().rows[0][0].to_integer_i64(),
        Some(2)
    );
    assert_eq!(
        engine.query("SELECT COUNT(*) FROM dbo.M24_ChildA;").unwrap().rows[0][0].to_integer_i64(),
        Some(1)
    );
    assert_eq!(
        engine.query("SELECT COUNT(*) FROM dbo.M24_TPHist;").unwrap().rows[0][0].to_integer_i64(),
        Some(0)
    );

    // Deleting only row 1 (not blocked by ChildB) succeeds: cascades ChildA and archives history.
    exec_batch(&engine, "DELETE FROM dbo.M24_TP WHERE Id = 1;").unwrap();
    assert_eq!(
        engine.query("SELECT COUNT(*) FROM dbo.M24_TP;").unwrap().rows[0][0].to_integer_i64(),
        Some(1)
    );
    assert_eq!(
        engine.query("SELECT COUNT(*) FROM dbo.M24_ChildA;").unwrap().rows[0][0].to_integer_i64(),
        Some(0)
    );
    assert_eq!(
        engine.query("SELECT COUNT(*) FROM dbo.M24_TPHist;").unwrap().rows[0][0].to_integer_i64(),
        Some(1)
    );

    // 2. Multi-row UPDATE with TWO incoming FKs (ChildA CASCADE, ChildB NO ACTION):
    //    when row 2 is blocked by ChildB (Msg 547), row 1 must NOT cascade into ChildA.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M24_UP (Id INT PRIMARY KEY, Code VARCHAR(20) NOT NULL UNIQUE);
         CREATE TABLE dbo.M24_UChildA (
             ParentId INT REFERENCES dbo.M24_UP(Id) ON UPDATE CASCADE ON DELETE CASCADE
         );
         CREATE TABLE dbo.M24_UChildB (
             ParentId INT REFERENCES dbo.M24_UP(Id)
         );
         INSERT INTO dbo.M24_UP VALUES (1, 'A'), (2, 'B'), (3, 'C');
         INSERT INTO dbo.M24_UChildA VALUES (1);
         INSERT INTO dbo.M24_UChildB VALUES (2);",
    )
    .unwrap();
    assert_eq!(
        exec_err_number(
            "UPDATE dbo.M24_UP
             SET Id = CASE WHEN Id = 1 THEN 101 ELSE 202 END
             WHERE Id IN (1, 2);"
        ),
        547
    );
    assert_eq!(
        engine.query("SELECT ParentId FROM dbo.M24_UChildA;").unwrap().rows[0][0].to_integer_i64(),
        Some(1)
    );

    // 3. MERGE combining ON UPDATE CASCADE (row 1) + ON DELETE CASCADE (row 3) + UNIQUE failure (row 2):
    //    neither child update nor child delete may persist when UNIQUE fails (Msg 2627).
    exec_batch(&engine, "INSERT INTO dbo.M24_UChildA VALUES (3);").unwrap();
    assert_eq!(
        exec_err_number(
            "MERGE INTO dbo.M24_UP AS t
             USING (VALUES (1, 100, 'A'), (2, 2, 'A')) AS s(OldId, NewId, Code)
             ON t.Id = s.OldId
             WHEN MATCHED THEN UPDATE SET t.Id = s.NewId, t.Code = s.Code
             WHEN NOT MATCHED BY SOURCE THEN DELETE;"
        ),
        2627
    );
    let ua_after_fail: Vec<i64> = engine
        .query("SELECT ParentId FROM dbo.M24_UChildA ORDER BY ParentId;")
        .unwrap()
        .rows
        .iter()
        .map(|r| r[0].to_integer_i64().unwrap())
        .collect();
    assert_eq!(ua_after_fail, vec![1, 3]);
    assert_eq!(
        engine.query("SELECT COUNT(*) FROM dbo.M24_UP;").unwrap().rows[0][0].to_integer_i64(),
        Some(3)
    );

    // Valid MERGE with both ON UPDATE CASCADE (row 1 -> 100) and ON DELETE CASCADE (row 3 deleted) commits both.
    exec_batch(
        &engine,
        "MERGE INTO dbo.M24_UP AS t
         USING (VALUES (1, 100, 'A'), (2, 2, 'B')) AS s(OldId, NewId, Code)
         ON t.Id = s.OldId
         WHEN MATCHED THEN UPDATE SET t.Id = s.NewId, t.Code = s.Code
         WHEN NOT MATCHED BY SOURCE THEN DELETE;",
    )
    .unwrap();
    let ua_after_ok: Vec<i64> = engine
        .query("SELECT ParentId FROM dbo.M24_UChildA ORDER BY ParentId;")
        .unwrap()
        .rows
        .iter()
        .map(|r| r[0].to_integer_i64().unwrap())
        .collect();
    assert_eq!(ua_after_ok, vec![100]);

    // 4. MERGE with ON UPDATE CASCADE failing self-referencing FK (Msg 547): child stays untouched.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M24_Self (
             Id INT PRIMARY KEY,
             SelfParentId INT NULL REFERENCES dbo.M24_Self(Id)
         );
         CREATE TABLE dbo.M24_SelfChild (
             SelfId INT REFERENCES dbo.M24_Self(Id) ON UPDATE CASCADE
         );
         INSERT INTO dbo.M24_Self VALUES (1, NULL), (2, 1);
         INSERT INTO dbo.M24_SelfChild VALUES (1);",
    )
    .unwrap();
    assert_eq!(
        exec_err_number(
            "MERGE INTO dbo.M24_Self AS t
             USING (VALUES (1, 100, NULL), (3, 3, 999)) AS s(OldId, NewId, SelfParentId)
             ON t.Id = s.OldId
             WHEN MATCHED THEN UPDATE SET t.Id = s.NewId, t.SelfParentId = s.SelfParentId
             WHEN NOT MATCHED THEN INSERT (Id, SelfParentId) VALUES (s.NewId, s.SelfParentId);"
        ),
        547
    );
    assert_eq!(
        engine.query("SELECT SelfId FROM dbo.M24_SelfChild;").unwrap().rows[0][0].to_integer_i64(),
        Some(1)
    );
}

// ============================================================================
// MATRIX 25: Subquery cache purity & correlated clause guards
//            (verified against live SQL Server 2019)
// ============================================================================
#[test]
fn matrix_25_subquery_cache_purity() {
    let engine = Engine::new();
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M25_T (Id INT PRIMARY KEY);
         INSERT INTO dbo.M25_T VALUES (1), (2), (3);",
    )
    .unwrap();

    // 1. NEWID() inside a scalar subquery must produce a distinct GUID per row (SQL Server 2019: 3/3).
    let g = engine
        .query(
            "SELECT COUNT(DISTINCT G) AS DistinctGuids, COUNT(*) AS TotalRows
             FROM (SELECT (SELECT NEWID()) AS G FROM dbo.M25_T) AS x;",
        )
        .unwrap();
    assert_eq!(g.rows[0][0].to_integer_i64(), Some(3));
    assert_eq!(g.rows[0][1].to_integer_i64(), Some(3));

    // 2. Two separate SELECT (SELECT RAND()) statements in the same batch must not share a cached value.
    let r_batch = engine
        .execute_batch(
            parse_batch(
                "CREATE TABLE dbo.M25_R (R FLOAT NOT NULL);
                 INSERT INTO dbo.M25_R VALUES ((SELECT RAND()));
                 INSERT INTO dbo.M25_R VALUES ((SELECT RAND()));
                 SELECT COUNT(DISTINCT R) AS DistinctRands FROM dbo.M25_R;",
            )
            .unwrap(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(r_batch.rows[0][0].to_integer_i64(), Some(2));

    // 3. Subquery whose first branch has no FROM but whose UNION branch references outer columns
    //    must NOT be cached across outer rows (SQL Server 2019: 0/1/0, 0/1/0, 1/0/0).
    let u = engine
        .query(
            "SELECT Id,
                    CASE WHEN EXISTS (SELECT 1 WHERE 1 = 0 UNION SELECT 1 WHERE t.Id = 2) THEN 1 ELSE 0 END AS ExistsHit2,
                    CASE WHEN 2 IN (SELECT 99 UNION SELECT t.Id) THEN 1 ELSE 0 END AS InHit2,
                    CASE WHEN EXISTS (SELECT 1 WHERE 1 = 0 UNION SELECT 1 WHERE t.Id = 1) THEN 1 ELSE 0 END AS ExistsHit1
             FROM dbo.M25_T AS t
             ORDER BY Id;",
        )
        .unwrap();
    let rows: Vec<(i64, i64, i64, i64)> = u
        .rows
        .iter()
        .map(|r| {
            (
                r[0].to_integer_i64().unwrap(),
                r[1].to_integer_i64().unwrap(),
                r[2].to_integer_i64().unwrap(),
                r[3].to_integer_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(rows, vec![(1, 0, 0, 1), (2, 1, 1, 0), (3, 0, 0, 0)]);

    // 4. Correlated HAVING on a FROM-less subquery must not be cached across outer rows.
    let h = engine
        .query(
            "SELECT Id, (SELECT 1 HAVING t.Id = 2) AS Hit
             FROM dbo.M25_T AS t
             ORDER BY Id;",
        )
        .unwrap();
    assert!(h.rows[0][1].is_null());
    assert_eq!(h.rows[1][1].to_integer_i64(), Some(1));
    assert!(h.rows[2][1].is_null());

    // 5. Pure literal-only subqueries continue to evaluate properly.
    let lit = engine
        .query("SELECT Id, (SELECT 1 + 2) AS Three FROM dbo.M25_T ORDER BY Id;")
        .unwrap();
    assert_eq!(lit.rows.len(), 3);
    for row in &lit.rows {
        assert_eq!(row[1].to_integer_i64(), Some(3));
    }
}

// ============================================================================
// MATRIX 26: Batch 1 — UPDATE TOP, TRUNCATE FK (4712), UNIQUE/PK swaps,
//            MERGE AFTER-trigger @@ROWCOUNT, multi-row INSERT self-FK
//            (verified 1:1 against live SQL Server 2019)
// ============================================================================
#[test]
fn matrix_26_batch1_dml_keys_top_truncate_triggers() {
    let engine = Engine::new();
    let exec_err_number = |sql: &str| {
        engine
            .execute_batch(parse_batch(sql).unwrap())
            .unwrap_err()
            .number()
    };

    // 1. UPDATE TOP (1) and DELETE TOP (1) must limit affected rows.
    let top_res = exec_batch(
        &engine,
        "CREATE TABLE dbo.M26_Top (Id INT PRIMARY KEY, Val INT NOT NULL);
         INSERT INTO dbo.M26_Top VALUES (1, 10), (2, 20), (3, 30);
         UPDATE TOP (1) dbo.M26_Top SET Val = Val + 100 WHERE Id IN (1, 2);
         SELECT @@ROWCOUNT AS upd_rc, SUM(Val) AS sum_val FROM dbo.M26_Top;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(top_res.rows[0][0].to_integer_i64(), Some(1));
    assert_eq!(top_res.rows[0][1].to_integer_i64(), Some(160));

    let del_top = exec_batch(
        &engine,
        "DELETE TOP (1) FROM dbo.M26_Top WHERE Id IN (1, 2);
         SELECT @@ROWCOUNT AS del_rc, COUNT(*) AS rem FROM dbo.M26_Top;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(del_top.rows[0][0].to_integer_i64(), Some(1));
    assert_eq!(del_top.rows[0][1].to_integer_i64(), Some(2));

    // 2. TRUNCATE TABLE referenced by a FOREIGN KEY must fail with Msg 4712.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M26_TP (Id INT PRIMARY KEY);
         CREATE TABLE dbo.M26_TC (PId INT REFERENCES dbo.M26_TP(Id));
         INSERT INTO dbo.M26_TP VALUES (1);",
    )
    .unwrap();
    assert_eq!(exec_err_number("TRUNCATE TABLE dbo.M26_TP;"), 4712);
    assert_eq!(
        engine.query("SELECT COUNT(*) FROM dbo.M26_TP;").unwrap().rows[0][0].to_integer_i64(),
        Some(1)
    );

    // 3. Multi-row UPDATE swapping UNIQUE keys and composite PK keys must succeed.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M26_Uq (Id INT PRIMARY KEY, Code VARCHAR(10) NOT NULL UNIQUE);
         INSERT INTO dbo.M26_Uq VALUES (1, 'A'), (2, 'B'), (3, 'C');
         UPDATE dbo.M26_Uq
         SET Code = CASE WHEN Id = 1 THEN 'B' WHEN Id = 2 THEN 'A' ELSE Code END
         WHERE Id IN (1, 2);",
    )
    .unwrap();
    let uq_rows = engine
        .query("SELECT Code FROM dbo.M26_Uq ORDER BY Id;")
        .unwrap();
    assert_eq!(uq_rows.rows[0][0].to_string_value(), "B");
    assert_eq!(uq_rows.rows[1][0].to_string_value(), "A");
    assert_eq!(uq_rows.rows[2][0].to_string_value(), "C");

    exec_batch(
        &engine,
        "CREATE TABLE dbo.M26_CPk (A INT NOT NULL, B INT NOT NULL, Val INT NOT NULL, PRIMARY KEY (A, B));
         INSERT INTO dbo.M26_CPk VALUES (1, 1, 10), (1, 2, 20);
         UPDATE dbo.M26_CPk SET B = CASE WHEN B = 1 THEN 2 ELSE 1 END;",
    )
    .unwrap();
    let cpk_rows = engine
        .query("SELECT B, Val FROM dbo.M26_CPk ORDER BY B;")
        .unwrap();
    assert_eq!(cpk_rows.rows[0][1].to_integer_i64(), Some(20));
    assert_eq!(cpk_rows.rows[1][1].to_integer_i64(), Some(10));

    // 4. MERGE @@ROWCOUNT must not be clobbered by AFTER triggers.
    let m_rc = exec_batch(
        &engine,
        "CREATE TABLE dbo.M26_MP (Id INT PRIMARY KEY, Val INT NOT NULL);
         CREATE TABLE dbo.M26_Log (Evt VARCHAR(10) NOT NULL, RowId INT NOT NULL);
         INSERT INTO dbo.M26_MP VALUES (1, 10), (2, 20), (3, 30);
         GO
         CREATE TRIGGER dbo.trg_M26_I ON dbo.M26_MP AFTER INSERT AS
             INSERT INTO dbo.M26_Log SELECT 'I', Id FROM INSERTED;
         GO
         CREATE TRIGGER dbo.trg_M26_U ON dbo.M26_MP AFTER UPDATE AS
             INSERT INTO dbo.M26_Log SELECT 'U', Id FROM INSERTED;
         GO
         CREATE TRIGGER dbo.trg_M26_D ON dbo.M26_MP AFTER DELETE AS
             INSERT INTO dbo.M26_Log SELECT 'D', Id FROM DELETED;
         GO
         MERGE dbo.M26_MP t
         USING (VALUES (1, 11), (4, 44)) s(Id, Val)
         ON t.Id = s.Id
         WHEN MATCHED THEN UPDATE SET t.Val = s.Val
         WHEN NOT MATCHED THEN INSERT (Id, Val) VALUES (s.Id, s.Val)
         WHEN NOT MATCHED BY SOURCE AND t.Id = 3 THEN DELETE;
         SELECT @@ROWCOUNT AS rc, (SELECT COUNT(*) FROM dbo.M26_Log) AS log_cnt;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(m_rc.rows[0][0].to_integer_i64(), Some(3));
    assert_eq!(m_rc.rows[0][1].to_integer_i64(), Some(3));

    // 5. Multi-row INSERT with child-before-parent self-referencing FK succeeds; dangling fails (547).
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M26_Self (Id INT PRIMARY KEY, ParentId INT NULL REFERENCES dbo.M26_Self(Id));
         INSERT INTO dbo.M26_Self VALUES (1, NULL);
         INSERT INTO dbo.M26_Self VALUES (3, 2), (2, 1);",
    )
    .unwrap();
    assert_eq!(
        engine.query("SELECT COUNT(*) FROM dbo.M26_Self;").unwrap().rows[0][0].to_integer_i64(),
        Some(3)
    );
    assert_eq!(
        exec_err_number("INSERT INTO dbo.M26_Self VALUES (4, 999);"),
        547
    );
}

// ============================================================================
// MATRIX 27: Batch 2 — DbError messages, updatable CTE UPDATE, XACT_ABORT ON
//            ROLLBACK var preservation, ORDER BY COALESCE, inline CHECK drop,
//            SCHEMABINDING Msg 3729, CHECK vs WITH CHECK OPTION, 2601 vs 2627
// ============================================================================
#[test]
fn matrix_27_batch2_errors_cte_tx_ddl_orderby() {
    let engine = Engine::new();
    let exec_err = |sql: &str| {
        engine
            .execute_batch(parse_batch(sql).unwrap())
            .unwrap_err()
    };

    // 1. Updatable CTE UPDATE works cleanly without false "ambiguous column" error.
    let cte = exec_batch(
        &engine,
        "CREATE TABLE dbo.M27_N (Id INT PRIMARY KEY, Val INT NOT NULL);
         INSERT INTO dbo.M27_N VALUES (1, 10), (2, 20), (3, 30), (4, 40);
         WITH T AS (SELECT Id, Val FROM dbo.M27_N WHERE Id IN (2, 4))
         UPDATE T SET Val = Val + 1;
         SELECT Id, Val FROM dbo.M27_N ORDER BY Id;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(cte.rows[0][1].to_integer_i64(), Some(10));
    assert_eq!(cte.rows[1][1].to_integer_i64(), Some(21));
    assert_eq!(cte.rows[2][1].to_integer_i64(), Some(30));
    assert_eq!(cte.rows[3][1].to_integer_i64(), Some(41));

    // 2. SET XACT_ABORT ON doomed tx + DECLARE @xs = XACT_STATE() + ROLLBACK preserves @xs.
    let tx = exec_batch(
        &engine,
        "CREATE TABLE dbo.M27_Tx (Id INT PRIMARY KEY, Val INT NOT NULL CHECK (Val > 0));
         INSERT INTO dbo.M27_Tx VALUES (1, 10);
         SET XACT_ABORT ON;
         BEGIN TRAN;
         INSERT INTO dbo.M27_Tx VALUES (2, 20);
         BEGIN TRY INSERT INTO dbo.M27_Tx VALUES (3, -1); END TRY BEGIN CATCH END CATCH;
         DECLARE @xs INT = XACT_STATE();
         IF @xs <> 0 ROLLBACK;
         SET XACT_ABORT OFF;
         SELECT @xs, (SELECT COUNT(*) FROM dbo.M27_Tx);",
    )
    .unwrap()
    .unwrap();
    assert_eq!(tx.rows[0][0].to_integer_i64(), Some(-1));
    assert_eq!(tx.rows[0][1].to_integer_i64(), Some(1));

    // 3. GROUP BY / HAVING / STRING_AGG with ORDER BY COALESCE(...) works.
    let ob = exec_batch(
        &engine,
        "CREATE TABLE dbo.M27_L (Id INT PRIMARY KEY, Grp VARCHAR(10) NULL, Amt INT NULL);
         INSERT INTO dbo.M27_L VALUES (1, 'X', 10), (2, 'X', 10), (3, 'Y', NULL), (4, NULL, 40);
         SELECT l.Grp, COUNT(*) FROM dbo.M27_L l
         GROUP BY l.Grp
         HAVING SUM(l.Amt) > 15
         ORDER BY COALESCE(l.Grp, 'ZZZ');",
    )
    .unwrap()
    .unwrap();
    assert_eq!(ob.rows[0][0].to_string_value(), "X");
    assert!(ob.rows[1][0].is_null());

    // 4. ALTER TABLE DROP CONSTRAINT finds inline column CHECK constraints.
    let dc = exec_batch(
        &engine,
        "CREATE TABLE dbo.M27_Chk (Id INT PRIMARY KEY, V INT CONSTRAINT CK_M27 CHECK (V > 0));
         ALTER TABLE dbo.M27_Chk DROP CONSTRAINT CK_M27;
         INSERT INTO dbo.M27_Chk VALUES (1, -5);
         SELECT V FROM dbo.M27_Chk;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(dc.rows[0][0].to_integer_i64(), Some(-5));

    // 5. DROP TABLE blocked by WITH SCHEMABINDING view reports exact Msg 3729.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M27_Sb (Id INT PRIMARY KEY);
         EXEC('CREATE VIEW dbo.V_M27_Sb WITH SCHEMABINDING AS SELECT Id FROM dbo.M27_Sb');",
    )
    .unwrap();
    assert_eq!(exec_err("DROP TABLE dbo.M27_Sb;").number(), 3729);

    // 6. Invalid ORDER BY column does NOT emit misleading "too long. Maximum length is 128."
    let bad_ob = exec_err("SELECT l.Grp, COUNT(*) FROM dbo.M27_L l GROUP BY l.Grp ORDER BY NoSuchCol;");
    assert!(!bad_ob.to_string().contains("Maximum length is 128"));

    // 7. UPDATE view WITH CHECK OPTION reports CHECK Msg 547 before Msg 550 when both fail.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M27_VP (Id INT PRIMARY KEY, Val INT NOT NULL CHECK (Val > 0));
         EXEC('CREATE VIEW dbo.V_M27_VP AS SELECT Id, Val FROM dbo.M27_VP WHERE Val > 0 WITH CHECK OPTION');
         INSERT INTO dbo.M27_VP VALUES (1, 10);",
    )
    .unwrap();
    assert_eq!(exec_err("UPDATE dbo.V_M27_VP SET Val = -9 WHERE Id = 1;").number(), 547);

    // 8. MERGE with both UNIQUE constraint and UNIQUE INDEX returns Msg 2601 (SQL Server 2019).
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M27_Mix (Id INT PRIMARY KEY, Code VARCHAR(10) NOT NULL UNIQUE, INDEX IX_M27 UNIQUE (Code));
         INSERT INTO dbo.M27_Mix VALUES (1, 'A');",
    )
    .unwrap();
    assert_eq!(
        exec_err(
            "MERGE dbo.M27_Mix t USING (VALUES (2, 'A')) s(Id, Code) ON t.Id = s.Id
             WHEN NOT MATCHED THEN INSERT (Id, Code) VALUES (s.Id, s.Code);"
        )
        .number(),
        2601
    );
}

// ============================================================================
// MATRIX 28: Batch 3 — SET DATEFORMAT on DECLARE, NULLIF(NULL, ...) Msg 4151,
//            SET ANSI_NULLS OFF, SET ROWCOUNT (verified vs SQL Server 2019)
// ============================================================================
#[test]
fn matrix_28_batch3_dateformat_nullif_setopts() {
    let engine = Engine::new();

    // 1. SET DATEFORMAT dmy must apply to DECLARE @d DATE = '05/08/2024' (Aug 5, not May 8).
    let df = exec_batch(
        &engine,
        "SET DATEFORMAT dmy;
         DECLARE @d DATE = '05/08/2024';
         SET DATEFORMAT mdy;
         SELECT MONTH(@d) AS m, DAY(@d) AS d;",
    )
    .unwrap()
    .unwrap();
    assert_eq!(df.rows[0][0].to_integer_i64(), Some(8));
    assert_eq!(df.rows[0][1].to_integer_i64(), Some(5));

    // 2. NULLIF(NULL, 0) must fail with exact SQL Server Error 4151 (even on a 0-row SELECT).
    let err = engine
        .query("SELECT NULLIF(NULL, 0);")
        .unwrap_err();
    assert_eq!(err.number(), 4151);
    let err_empty = engine
        .query("SELECT NULLIF(NULL, 0) WHERE 1 = 0;")
        .unwrap_err();
    assert_eq!(err_empty.number(), 4151);

    // Typed NULL as first arg must still return NULL.
    let ok_null = engine
        .query("SELECT NULLIF(CAST(NULL AS INT), 0);")
        .unwrap();
    assert!(ok_null.rows[0][0].is_null());

    // 3. SET ANSI_NULLS OFF makes V = NULL match NULL rows.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M28_An (Id INT PRIMARY KEY, V INT NULL);
         INSERT INTO dbo.M28_An VALUES (1, NULL), (2, 1);",
    )
    .unwrap();
    let an_res = engine
        .execute_batch_all_results(
            parse_batch("SET ANSI_NULLS OFF; SELECT Id FROM dbo.M28_An WHERE V = NULL; SET ANSI_NULLS ON;")
                .unwrap(),
        )
        .unwrap();
    assert_eq!(an_res.len(), 1);
    assert_eq!(an_res[0].rows.len(), 1);
    assert_eq!(an_res[0].rows[0][0].to_integer_i64(), Some(1));

    // 4. SET ROWCOUNT 2 limits SELECT rows; subsequent SET ROWCOUNT 0 must preserve prior result set.
    exec_batch(
        &engine,
        "CREATE TABLE dbo.M28_Rc (Id INT PRIMARY KEY);
         INSERT INTO dbo.M28_Rc VALUES (1), (2), (3), (4), (5);",
    )
    .unwrap();
    let rc_res = engine
        .execute_batch_all_results(
            parse_batch("SET ROWCOUNT 2; SELECT Id FROM dbo.M28_Rc ORDER BY Id; SET ROWCOUNT 0;")
                .unwrap(),
        )
        .unwrap();
    assert_eq!(rc_res.len(), 1);
    assert_eq!(rc_res[0].rows.len(), 2);
    assert_eq!(rc_res[0].rows[0][0].to_integer_i64(), Some(1));
    assert_eq!(rc_res[0].rows[1][0].to_integer_i64(), Some(2));
}

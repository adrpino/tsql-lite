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

struct BuiltinCase {
    family: &'static str,
    func: &'static str,
    label: &'static str,
    sql: &'static str,
    min_major: u32,
}

macro_rules! case {
    ($family:expr, $func:expr, $label:expr, $sql:expr) => {
        BuiltinCase {
            family: $family,
            func: $func,
            label: $label,
            sql: $sql,
            min_major: 15,
        }
    };
    ($family:expr, $func:expr, $label:expr, $sql:expr, min_major = $ver:expr) => {
        BuiltinCase {
            family: $family,
            func: $func,
            label: $label,
            sql: $sql,
            min_major: $ver,
        }
    };
}

const BUILTIN_MATRIX: &[BuiltinCase] = &[
    // =========================================================================
    // 1. STRING FUNCTIONS — NULL, empty, whitespace, boundary, negative, Unicode
    // =========================================================================
    case!("STRING", "LEN", "null", "SELECT LEN(NULL)"),
    case!("STRING", "LEN", "empty", "SELECT LEN('')"),
    case!("STRING", "LEN", "spaces_only", "SELECT LEN('   ')"),
    case!("STRING", "LEN", "trailing_spaces", "SELECT LEN('abc   ')"),
    case!("STRING", "LEN", "leading_spaces", "SELECT LEN('   abc')"),
    case!("STRING", "LEN", "unicode", "SELECT LEN(N'café  ')"),
    case!("STRING", "LEN", "int_arg", "SELECT LEN(12345)"),
    case!("STRING", "DATALENGTH", "null", "SELECT DATALENGTH(NULL)"),
    case!("STRING", "DATALENGTH", "empty_varchar", "SELECT DATALENGTH('')"),
    case!("STRING", "DATALENGTH", "empty_nvarchar", "SELECT DATALENGTH(N'')"),
    case!("STRING", "DATALENGTH", "spaces_varchar", "SELECT DATALENGTH('   ')"),
    case!("STRING", "DATALENGTH", "spaces_nvarchar", "SELECT DATALENGTH(N'abc')"),
    case!("STRING", "DATALENGTH", "int_arg", "SELECT DATALENGTH(CAST(1 AS INT))"),
    case!("STRING", "DATALENGTH", "bigint_arg", "SELECT DATALENGTH(CAST(1 AS BIGINT))"),
    case!("STRING", "DATALENGTH", "varbinary", "SELECT DATALENGTH(0x010203)"),
    case!("STRING", "SUBSTRING", "null_str", "SELECT SUBSTRING(CAST(NULL AS VARCHAR(10)), 1, 2)"),
    case!("STRING", "SUBSTRING", "null_start", "SELECT SUBSTRING('abc', NULL, 2)"),
    case!("STRING", "SUBSTRING", "null_len", "SELECT SUBSTRING('abc', 1, NULL)"),
    case!("STRING", "SUBSTRING", "empty_str", "SELECT SUBSTRING('', 1, 5)"),
    case!("STRING", "SUBSTRING", "start_zero", "SELECT SUBSTRING('abcdef', 0, 3)"),
    case!("STRING", "SUBSTRING", "start_neg", "SELECT SUBSTRING('abcdef', -2, 5)"),
    case!("STRING", "SUBSTRING", "start_neg_no_overlap", "SELECT SUBSTRING('abcdef', -5, 3)"),
    case!("STRING", "SUBSTRING", "len_zero", "SELECT SUBSTRING('abcdef', 2, 0)"),
    case!("STRING", "SUBSTRING", "len_neg_err", "SELECT SUBSTRING('abcdef', 2, -1)"),
    case!("STRING", "SUBSTRING", "start_past_end", "SELECT SUBSTRING('abc', 10, 5)"),
    case!("STRING", "SUBSTRING", "len_past_end", "SELECT SUBSTRING('abc', 2, 100)"),
    case!("STRING", "SUBSTRING", "binary_src", "SELECT SUBSTRING(0x01020304, 2, 2)"),
    case!("STRING", "LEFT", "null_str", "SELECT LEFT(NULL, 3)"),
    case!("STRING", "LEFT", "null_len", "SELECT LEFT('abc', NULL)"),
    case!("STRING", "LEFT", "empty", "SELECT LEFT('', 3)"),
    case!("STRING", "LEFT", "len_zero", "SELECT LEFT('abc', 0)"),
    case!("STRING", "LEFT", "len_neg_err", "SELECT LEFT('abc', -1)"),
    case!("STRING", "LEFT", "len_past_end", "SELECT LEFT('abc', 10)"),
    case!("STRING", "RIGHT", "null_str", "SELECT RIGHT(NULL, 3)"),
    case!("STRING", "RIGHT", "null_len", "SELECT RIGHT('abc', NULL)"),
    case!("STRING", "RIGHT", "empty", "SELECT RIGHT('', 3)"),
    case!("STRING", "RIGHT", "len_zero", "SELECT RIGHT('abc', 0)"),
    case!("STRING", "RIGHT", "len_neg_err", "SELECT RIGHT('abc', -1)"),
    case!("STRING", "RIGHT", "len_past_end", "SELECT RIGHT('abc', 10)"),
    case!("STRING", "UPPER", "null", "SELECT UPPER(NULL)"),
    case!("STRING", "UPPER", "empty", "SELECT UPPER('')"),
    case!("STRING", "LOWER", "null", "SELECT LOWER(NULL)"),
    case!("STRING", "LOWER", "empty", "SELECT LOWER('')"),
    case!("STRING", "LTRIM", "null", "SELECT LTRIM(NULL)"),
    case!("STRING", "LTRIM", "empty", "SELECT LTRIM('')"),
    case!("STRING", "LTRIM", "spaces", "SELECT LTRIM('   ')"),
    case!("STRING", "LTRIM", "tabs_not_trimmed", "SELECT LTRIM(CHAR(9) + 'abc')"),
    case!("STRING", "RTRIM", "null", "SELECT RTRIM(NULL)"),
    case!("STRING", "RTRIM", "empty", "SELECT RTRIM('')"),
    case!("STRING", "RTRIM", "spaces", "SELECT RTRIM('   ')"),
    case!("STRING", "RTRIM", "tabs_not_trimmed", "SELECT RTRIM('abc' + CHAR(9))"),
    case!("STRING", "TRIM", "null", "SELECT TRIM(NULL)"),
    case!("STRING", "TRIM", "empty", "SELECT TRIM('')"),
    case!("STRING", "TRIM", "spaces", "SELECT TRIM('  abc  ')"),
    case!("STRING", "TRIM", "chars_null_str", "SELECT TRIM('x' FROM NULL)"),
    case!("STRING", "TRIM", "chars_null_chars", "SELECT TRIM(NULL FROM 'xxabcxx')"),
    case!("STRING", "TRIM", "chars_custom", "SELECT TRIM('xy' FROM 'xyxabcyx')"),
    case!("STRING", "REPLACE", "null_src", "SELECT REPLACE(NULL, 'a', 'b')"),
    case!("STRING", "REPLACE", "null_pat", "SELECT REPLACE('abc', NULL, 'b')"),
    case!("STRING", "REPLACE", "null_rep", "SELECT REPLACE('abc', 'a', NULL)"),
    case!("STRING", "REPLACE", "empty_src", "SELECT REPLACE('', 'a', 'b')"),
    case!("STRING", "REPLACE", "empty_pat", "SELECT REPLACE('abc', '', 'x')"),
    case!("STRING", "REPLACE", "empty_rep", "SELECT REPLACE('ababa', 'a', '')"),
    case!("STRING", "REPLACE", "case_insensitive", "SELECT REPLACE('AbCaBc', 'abc', 'X')"),
    case!("STRING", "CHARINDEX", "null_pat", "SELECT CHARINDEX(NULL, 'abc')"),
    case!("STRING", "CHARINDEX", "null_str", "SELECT CHARINDEX('a', NULL)"),
    case!("STRING", "CHARINDEX", "null_start", "SELECT CHARINDEX('a', 'abc', NULL)"),
    case!("STRING", "CHARINDEX", "empty_pat", "SELECT CHARINDEX('', 'abc')"),
    case!("STRING", "CHARINDEX", "empty_str", "SELECT CHARINDEX('a', '')"),
    case!("STRING", "CHARINDEX", "both_empty", "SELECT CHARINDEX('', '')"),
    case!("STRING", "CHARINDEX", "start_zero", "SELECT CHARINDEX('a', 'abc', 0)"),
    case!("STRING", "CHARINDEX", "start_neg", "SELECT CHARINDEX('a', 'abc', -5)"),
    case!("STRING", "CHARINDEX", "start_past_end", "SELECT CHARINDEX('a', 'abc', 10)"),
    case!("STRING", "CHARINDEX", "not_found", "SELECT CHARINDEX('z', 'abc')"),
    case!("STRING", "CHARINDEX", "case_insensitive", "SELECT CHARINDEX('BC', 'abcd')"),
    case!("STRING", "PATINDEX", "null_pat", "SELECT PATINDEX(NULL, 'abc')"),
    case!("STRING", "PATINDEX", "null_str", "SELECT PATINDEX('%a%', CAST(NULL AS VARCHAR(10)))"),
    case!("STRING", "PATINDEX", "empty_pat", "SELECT PATINDEX('', 'abc')"),
    case!("STRING", "PATINDEX", "empty_str", "SELECT PATINDEX('%a%', '')"),
    case!("STRING", "PATINDEX", "digit_class", "SELECT PATINDEX('%[0-9]%', 'abc42def')"),
    case!("STRING", "PATINDEX", "not_found", "SELECT PATINDEX('%[0-9]%', 'abcdef')"),
    case!("STRING", "STUFF", "null_src", "SELECT STUFF(NULL, 1, 1, 'x')"),
    case!("STRING", "STUFF", "null_start", "SELECT STUFF('abc', NULL, 1, 'x')"),
    case!("STRING", "STUFF", "null_len", "SELECT STUFF('abc', 1, NULL, 'x')"),
    case!("STRING", "STUFF", "null_rep", "SELECT STUFF('abcdef', 2, 3, NULL)"),
    case!("STRING", "STUFF", "start_zero", "SELECT STUFF('abc', 0, 1, 'x')"),
    case!("STRING", "STUFF", "start_neg", "SELECT STUFF('abc', -1, 1, 'x')"),
    case!("STRING", "STUFF", "len_neg", "SELECT STUFF('abc', 1, -1, 'x')"),
    case!("STRING", "STUFF", "len_zero_insert", "SELECT STUFF('abc', 2, 0, 'XY')"),
    case!("STRING", "STUFF", "start_past_end", "SELECT STUFF('abc', 5, 1, 'x')"),
    case!("STRING", "STUFF", "empty_src_start1", "SELECT STUFF('', 1, 0, 'x')"),
    case!("STRING", "STUFF", "len_past_end", "SELECT STUFF('abcdef', 3, 100, 'Z')"),
    case!("STRING", "REPLICATE", "null_str", "SELECT REPLICATE(NULL, 3)"),
    case!("STRING", "REPLICATE", "null_cnt", "SELECT REPLICATE('a', NULL)"),
    case!("STRING", "REPLICATE", "empty", "SELECT REPLICATE('', 5)"),
    case!("STRING", "REPLICATE", "zero", "SELECT REPLICATE('ab', 0)"),
    case!("STRING", "REPLICATE", "neg", "SELECT REPLICATE('ab', -1)"),
    case!("STRING", "SPACE", "null", "SELECT SPACE(NULL)"),
    case!("STRING", "SPACE", "zero", "SELECT SPACE(0)"),
    case!("STRING", "SPACE", "neg", "SELECT SPACE(-1)"),
    case!("STRING", "SPACE", "three", "SELECT SPACE(3)"),
    case!("STRING", "REVERSE", "null", "SELECT REVERSE(NULL)"),
    case!("STRING", "REVERSE", "empty", "SELECT REVERSE('')"),
    case!("STRING", "REVERSE", "ascii", "SELECT REVERSE('abcd')"),
    case!("STRING", "ASCII", "null", "SELECT ASCII(NULL)"),
    case!("STRING", "ASCII", "empty", "SELECT ASCII('')"),
    case!("STRING", "ASCII", "letter_A", "SELECT ASCII('ABC')"),
    case!("STRING", "UNICODE", "null", "SELECT UNICODE(NULL)"),
    case!("STRING", "UNICODE", "empty", "SELECT UNICODE(N'')"),
    case!("STRING", "UNICODE", "letter_A", "SELECT UNICODE(N'ABC')"),
    case!("STRING", "CHAR", "null", "SELECT CHAR(NULL)"),
    case!("STRING", "CHAR", "neg", "SELECT CHAR(-1)"),
    case!("STRING", "CHAR", "over_255", "SELECT CHAR(256)"),
    case!("STRING", "CHAR", "val_65", "SELECT CHAR(65)"),
    case!("STRING", "NCHAR", "null", "SELECT NCHAR(NULL)"),
    case!("STRING", "NCHAR", "neg", "SELECT NCHAR(-1)"),
    case!("STRING", "NCHAR", "over_65535", "SELECT NCHAR(65536)"),
    case!("STRING", "NCHAR", "val_65", "SELECT NCHAR(65)"),
    case!("STRING", "CONCAT", "all_null", "SELECT CONCAT(NULL, NULL)"),
    case!("STRING", "CONCAT", "mixed_null", "SELECT CONCAT('a', NULL, 'b', 1)"),
    case!("STRING", "CONCAT", "empty", "SELECT CONCAT('', '')"),
    case!("STRING", "CONCAT_WS", "null_sep", "SELECT CONCAT_WS(NULL, 'a', 'b')"),
    case!("STRING", "CONCAT_WS", "all_null_args", "SELECT CONCAT_WS(',', NULL, NULL)"),
    case!("STRING", "CONCAT_WS", "mixed_null_empty", "SELECT CONCAT_WS(',', 'a', NULL, '', 'b')"),
    case!("STRING", "CONCAT_WS", "empty_sep", "SELECT CONCAT_WS('', 'a', 'b')"),
    case!("STRING", "STR", "null_val", "SELECT STR(NULL)"),
    case!("STRING", "STR", "null_len", "SELECT STR(12.34, NULL)"),
    case!("STRING", "STR", "null_dec", "SELECT STR(12.34, 6, NULL)"),
    case!("STRING", "STR", "neg_len", "SELECT STR(12.34, -1, 2)"),
    case!("STRING", "STR", "zero_len", "SELECT STR(12.34, 0, 2)"),
    case!("STRING", "STR", "neg_dec", "SELECT STR(12.34, 6, -1)"),
    case!("STRING", "STR", "overflow_stars", "SELECT STR(123456, 3)"),
    case!("STRING", "STR", "normal", "SELECT STR(123.45, 6, 1)"),
    case!("STRING", "TRANSLATE", "null_src", "SELECT TRANSLATE(NULL, 'ab', 'cd')"),
    case!("STRING", "TRANSLATE", "null_from", "SELECT TRANSLATE('abc', NULL, 'cd')"),
    case!("STRING", "TRANSLATE", "null_to", "SELECT TRANSLATE('abc', 'ab', NULL)"),
    case!("STRING", "TRANSLATE", "len_mismatch_err", "SELECT TRANSLATE('abc', 'ab', 'c')"),
    case!("STRING", "TRANSLATE", "empty_map", "SELECT TRANSLATE('abc', '', '')"),
    case!("STRING", "TRANSLATE", "normal", "SELECT TRANSLATE('2*[3+4]/{7-2}', '[]{}', '()()')"),
    case!("STRING", "SOUNDEX", "null", "SELECT SOUNDEX(NULL)"),
    case!("STRING", "SOUNDEX", "empty", "SELECT SOUNDEX('')"),
    case!("STRING", "SOUNDEX", "digits_only", "SELECT SOUNDEX('12345')"),
    case!("STRING", "SOUNDEX", "smith", "SELECT SOUNDEX('Smith')"),
    case!("STRING", "DIFFERENCE", "null_1", "SELECT DIFFERENCE(NULL, 'Smith')"),
    case!("STRING", "DIFFERENCE", "null_2", "SELECT DIFFERENCE('Smith', NULL)"),
    case!("STRING", "DIFFERENCE", "empty_both", "SELECT DIFFERENCE('', '')"),
    case!("STRING", "DIFFERENCE", "smith_smythe", "SELECT DIFFERENCE('Smith', 'Smythe')"),
    case!("STRING", "STRING_ESCAPE", "null_text", "SELECT STRING_ESCAPE(NULL, 'json')"),
    case!("STRING", "STRING_ESCAPE", "null_type", "SELECT STRING_ESCAPE('abc', NULL)"),
    case!("STRING", "STRING_ESCAPE", "empty", "SELECT STRING_ESCAPE('', 'json')"),
    case!("STRING", "STRING_ESCAPE", "bad_type", "SELECT STRING_ESCAPE('abc', 'xml')"),
    case!("STRING", "STRING_ESCAPE", "quotes_slash", "SELECT STRING_ESCAPE('a\"b\\c/d', 'json')"),
    case!("STRING", "ISNUMERIC", "null", "SELECT ISNUMERIC(NULL)"),
    case!("STRING", "ISNUMERIC", "empty", "SELECT ISNUMERIC('')"),
    case!("STRING", "ISNUMERIC", "spaces", "SELECT ISNUMERIC('   ')"),
    case!("STRING", "ISNUMERIC", "int", "SELECT ISNUMERIC('42')"),
    case!("STRING", "ISNUMERIC", "neg_dec", "SELECT ISNUMERIC('-12.34')"),
    case!("STRING", "ISNUMERIC", "sci", "SELECT ISNUMERIC('1e5')"),
    case!("STRING", "ISNUMERIC", "currency", "SELECT ISNUMERIC('$100.50')"),
    case!("STRING", "ISNUMERIC", "alpha", "SELECT ISNUMERIC('abc')"),
    case!("STRING", "ISNUMERIC", "dot_only", "SELECT ISNUMERIC('.')"),
    case!("STRING", "PARSENAME", "null_name", "SELECT PARSENAME(NULL, 1)"),
    case!("STRING", "PARSENAME", "null_part", "SELECT PARSENAME('a.b', NULL)"),
    case!("STRING", "PARSENAME", "empty", "SELECT PARSENAME('', 1)"),
    case!("STRING", "PARSENAME", "part_0", "SELECT PARSENAME('a.b.c.d', 0)"),
    case!("STRING", "PARSENAME", "part_5", "SELECT PARSENAME('a.b.c.d', 5)"),
    case!("STRING", "PARSENAME", "part_neg", "SELECT PARSENAME('a.b.c.d', -1)"),
    case!("STRING", "PARSENAME", "five_parts", "SELECT PARSENAME('a.b.c.d.e', 1)"),
    case!("STRING", "PARSENAME", "brackets", "SELECT PARSENAME('[db].[dbo].[tbl]', 1)"),
    case!("STRING", "PARSENAME", "missing_part", "SELECT PARSENAME('dbo.tbl', 3)"),
    case!("STRING", "QUOTENAME", "null_str", "SELECT QUOTENAME(NULL)"),
    case!("STRING", "QUOTENAME", "null_quote", "SELECT QUOTENAME('abc', NULL)"),
    case!("STRING", "QUOTENAME", "empty", "SELECT QUOTENAME('')"),
    case!("STRING", "QUOTENAME", "default_brackets", "SELECT QUOTENAME('a]b')"),
    case!("STRING", "QUOTENAME", "single_quote", "SELECT QUOTENAME('a''b', '''')"),
    case!("STRING", "QUOTENAME", "parens", "SELECT QUOTENAME('abc', '(')"),
    case!("STRING", "QUOTENAME", "invalid_quote", "SELECT QUOTENAME('abc', 'x')"),
    case!("STRING", "QUOTENAME", "over_128_chars", "SELECT QUOTENAME(REPLICATE('a', 129))"),
    case!("STRING", "FORMAT", "null_val", "SELECT FORMAT(CAST(NULL AS INT), 'N2')"),
    case!("STRING", "FORMAT", "null_fmt", "SELECT FORMAT(123, CAST(NULL AS NVARCHAR(10)))"),
    case!("STRING", "FORMAT", "date_iso", "SELECT FORMAT(CAST('2024-03-05' AS DATE), 'yyyy-MM-dd')"),
    case!("STRING", "FORMATMESSAGE", "null_msg", "SELECT FORMATMESSAGE(NULL, 'a')"),
    case!("STRING", "FORMATMESSAGE", "basic", "SELECT FORMATMESSAGE('Hello %s %d', 'world', 7)"),
    case!("STRING", "FORMATMESSAGE", "null_arg", "SELECT FORMATMESSAGE('Val=%s', NULL)"),

    // =========================================================================
    // 2. MATH FUNCTIONS — NULL, 0, negative, domain error, overflow
    // =========================================================================
    case!("MATH", "ABS", "null", "SELECT ABS(NULL)"),
    case!("MATH", "ABS", "zero", "SELECT ABS(0)"),
    case!("MATH", "ABS", "neg_int", "SELECT ABS(-42)"),
    case!("MATH", "ABS", "int_min_overflow", "SELECT ABS(CAST(-2147483648 AS INT))"),
    case!("MATH", "CEILING", "null", "SELECT CEILING(NULL)"),
    case!("MATH", "CEILING", "pos", "SELECT CEILING(1.2)"),
    case!("MATH", "CEILING", "neg", "SELECT CEILING(-1.2)"),
    case!("MATH", "CEILING", "zero", "SELECT CEILING(0.0)"),
    case!("MATH", "FLOOR", "null", "SELECT FLOOR(NULL)"),
    case!("MATH", "FLOOR", "pos", "SELECT FLOOR(1.8)"),
    case!("MATH", "FLOOR", "neg", "SELECT FLOOR(-1.2)"),
    case!("MATH", "FLOOR", "zero", "SELECT FLOOR(0.0)"),
    case!("MATH", "ROUND", "null_val", "SELECT ROUND(NULL, 2)"),
    case!("MATH", "ROUND", "null_len", "SELECT ROUND(12.345, NULL)"),
    case!("MATH", "ROUND", "null_trunc", "SELECT ROUND(12.345, 2, NULL)"),
    case!("MATH", "ROUND", "pos_len", "SELECT ROUND(123.456, 2)"),
    case!("MATH", "ROUND", "half_away_pos", "SELECT ROUND(2.5, 0)"),
    case!("MATH", "ROUND", "half_away_neg", "SELECT ROUND(-2.5, 0)"),
    case!("MATH", "ROUND", "neg_len", "SELECT ROUND(125.45, -1)"),
    case!("MATH", "ROUND", "neg_len_past_digits", "SELECT ROUND(748.58, -4)"),
    case!("MATH", "ROUND", "truncate_pos", "SELECT ROUND(123.999, 2, 1)"),
    case!("MATH", "ROUND", "truncate_neg", "SELECT ROUND(-123.999, 2, 1)"),
    case!("MATH", "SQRT", "null", "SELECT SQRT(NULL)"),
    case!("MATH", "SQRT", "zero", "SELECT SQRT(0)"),
    case!("MATH", "SQRT", "pos", "SELECT SQRT(9)"),
    case!("MATH", "SQRT", "neg_domain_err", "SELECT SQRT(-1)"),
    case!("MATH", "SQUARE", "null", "SELECT SQUARE(NULL)"),
    case!("MATH", "SQUARE", "neg", "SELECT SQUARE(-5)"),
    case!("MATH", "POWER", "null_base", "SELECT POWER(NULL, 2)"),
    case!("MATH", "POWER", "null_exp", "SELECT POWER(2, NULL)"),
    case!("MATH", "POWER", "zero_zero", "SELECT POWER(0, 0)"),
    case!("MATH", "POWER", "neg_frac_err", "SELECT POWER(-2.0, 0.5)"),
    case!("MATH", "POWER", "zero_neg_err", "SELECT POWER(0.0, -1)"),
    case!("MATH", "POWER", "int_overflow_err", "SELECT POWER(10, 10)"),
    case!("MATH", "POWER", "float_overflow_err", "SELECT POWER(10.0, 400)"),
    case!("MATH", "EXP", "null", "SELECT EXP(NULL)"),
    case!("MATH", "EXP", "zero", "SELECT EXP(0)"),
    case!("MATH", "EXP", "overflow_err", "SELECT EXP(1000)"),
    case!("MATH", "LOG", "null", "SELECT LOG(NULL)"),
    case!("MATH", "LOG", "zero_err", "SELECT LOG(0)"),
    case!("MATH", "LOG", "neg_err", "SELECT LOG(-1)"),
    case!("MATH", "LOG", "base_null", "SELECT LOG(10, NULL)"),
    case!("MATH", "LOG", "base_one_err", "SELECT LOG(10, 1)"),
    case!("MATH", "LOG", "base_zero_err", "SELECT LOG(10, 0)"),
    case!("MATH", "LOG", "base_neg_err", "SELECT LOG(10, -2)"),
    case!("MATH", "LOG", "base_2", "SELECT LOG(8, 2)"),
    case!("MATH", "LOG10", "null", "SELECT LOG10(NULL)"),
    case!("MATH", "LOG10", "zero_err", "SELECT LOG10(0)"),
    case!("MATH", "LOG10", "neg_err", "SELECT LOG10(-10)"),
    case!("MATH", "LOG10", "hundred", "SELECT LOG10(100)"),
    case!("MATH", "SIN", "null", "SELECT SIN(NULL)"),
    case!("MATH", "SIN", "zero", "SELECT SIN(0)"),
    case!("MATH", "COS", "null", "SELECT COS(NULL)"),
    case!("MATH", "COS", "zero", "SELECT COS(0)"),
    case!("MATH", "TAN", "null", "SELECT TAN(NULL)"),
    case!("MATH", "TAN", "zero", "SELECT TAN(0)"),
    case!("MATH", "ASIN", "null", "SELECT ASIN(NULL)"),
    case!("MATH", "ASIN", "zero", "SELECT ASIN(0)"),
    case!("MATH", "ASIN", "gt_one_err", "SELECT ASIN(1.5)"),
    case!("MATH", "ASIN", "lt_neg_one_err", "SELECT ASIN(-1.5)"),
    case!("MATH", "ACOS", "null", "SELECT ACOS(NULL)"),
    case!("MATH", "ACOS", "one", "SELECT ACOS(1)"),
    case!("MATH", "ACOS", "gt_one_err", "SELECT ACOS(2)"),
    case!("MATH", "ACOS", "lt_neg_one_err", "SELECT ACOS(-2)"),
    case!("MATH", "ATAN", "null", "SELECT ATAN(NULL)"),
    case!("MATH", "ATAN", "zero", "SELECT ATAN(0)"),
    case!("MATH", "ATN2", "null_1", "SELECT ATN2(NULL, 1)"),
    case!("MATH", "ATN2", "null_2", "SELECT ATN2(1, NULL)"),
    case!("MATH", "ATN2", "zero_zero_err", "SELECT ATN2(0, 0)"),
    case!("MATH", "COT", "null", "SELECT COT(NULL)"),
    case!("MATH", "COT", "zero_err", "SELECT COT(0)"),
    case!("MATH", "DEGREES", "null", "SELECT DEGREES(NULL)"),
    case!("MATH", "DEGREES", "zero", "SELECT DEGREES(0)"),
    case!("MATH", "RADIANS", "null", "SELECT RADIANS(NULL)"),
    case!("MATH", "RADIANS", "zero", "SELECT RADIANS(0)"),
    case!("MATH", "SIGN", "null", "SELECT SIGN(NULL)"),
    case!("MATH", "SIGN", "neg", "SELECT SIGN(-42)"),
    case!("MATH", "SIGN", "zero", "SELECT SIGN(0)"),
    case!("MATH", "SIGN", "pos", "SELECT SIGN(42)"),
    case!("MATH", "SIGN", "neg_dec", "SELECT SIGN(CAST(-0.01 AS DECIMAL(10,2)))"),

    // =========================================================================
    // 3. DATE/TIME FUNCTIONS — NULL, boundaries, leap year, month-end, overflow
    // =========================================================================
    case!("DATETIME", "YEAR", "null", "SELECT YEAR(NULL)"),
    case!("DATETIME", "YEAR", "zero_int_epoch", "SELECT YEAR(0)"),
    case!("DATETIME", "YEAR", "date", "SELECT YEAR(CAST('2024-02-29' AS DATE))"),
    case!("DATETIME", "MONTH", "null", "SELECT MONTH(NULL)"),
    case!("DATETIME", "MONTH", "zero_int_epoch", "SELECT MONTH(0)"),
    case!("DATETIME", "DAY", "null", "SELECT DAY(NULL)"),
    case!("DATETIME", "DAY", "zero_int_epoch", "SELECT DAY(0)"),
    case!("DATETIME", "DATEPART", "null_date", "SELECT DATEPART(year, NULL)"),
    case!("DATETIME", "DATEPART", "quarter", "SELECT DATEPART(quarter, CAST('2024-07-15' AS DATE))"),
    case!("DATETIME", "DATEPART", "dayofyear", "SELECT DATEPART(dayofyear, CAST('2024-03-01' AS DATE))"),
    case!("DATETIME", "DATEPART", "iso_week", "SELECT DATEPART(iso_week, CAST('2024-01-01' AS DATE))"),
    case!("DATETIME", "DATEPART", "millisecond", "SELECT DATEPART(millisecond, CAST('2024-01-01 10:20:30.456' AS DATETIME2))"),
    case!("DATETIME", "DATENAME", "null_date", "SELECT DATENAME(month, NULL)"),
    case!("DATETIME", "DATENAME", "month_name", "SELECT DATENAME(month, CAST('2024-03-15' AS DATE))"),
    case!("DATETIME", "DATENAME", "weekday_name", "SELECT DATENAME(weekday, CAST('2024-03-15' AS DATE))"),
    case!("DATETIME", "DATEADD", "null_num", "SELECT DATEADD(day, CAST(NULL AS INT), CAST('2024-01-01' AS DATE))"),
    case!("DATETIME", "DATEADD", "null_date", "SELECT DATEADD(day, 1, NULL)"),
    case!("DATETIME", "DATEADD", "jan31_plus_1m", "SELECT DATEADD(month, 1, CAST('2024-01-31' AS DATE))"),
    case!("DATETIME", "DATEADD", "jan31_plus_1m_nonleap", "SELECT DATEADD(month, 1, CAST('2023-01-31' AS DATE))"),
    case!("DATETIME", "DATEADD", "feb29_plus_1y", "SELECT DATEADD(year, 1, CAST('2024-02-29' AS DATE))"),
    case!("DATETIME", "DATEADD", "neg_days", "SELECT DATEADD(day, -5, CAST('2024-03-02' AS DATE))"),
    case!("DATETIME", "DATEADD", "overflow_err", "SELECT DATEADD(year, 9000, CAST('2024-01-01' AS DATE))"),
    case!("DATETIME", "DATEDIFF", "null_start", "SELECT DATEDIFF(day, NULL, CAST('2024-01-02' AS DATE))"),
    case!("DATETIME", "DATEDIFF", "null_end", "SELECT DATEDIFF(day, CAST('2024-01-01' AS DATE), NULL)"),
    case!("DATETIME", "DATEDIFF", "year_boundary", "SELECT DATEDIFF(year, CAST('2023-12-31' AS DATE), CAST('2024-01-01' AS DATE))"),
    case!("DATETIME", "DATEDIFF", "month_boundary", "SELECT DATEDIFF(month, CAST('2024-01-31' AS DATE), CAST('2024-02-01' AS DATE))"),
    case!("DATETIME", "DATEDIFF", "negative", "SELECT DATEDIFF(day, CAST('2024-01-10' AS DATE), CAST('2024-01-01' AS DATE))"),
    case!("DATETIME", "DATEDIFF", "second_overflow_err", "SELECT DATEDIFF(second, CAST('1900-01-01' AS DATETIME2), CAST('2100-01-01' AS DATETIME2))"),
    case!("DATETIME", "DATEDIFF_BIG", "null_start", "SELECT DATEDIFF_BIG(day, NULL, CAST('2024-01-02' AS DATE))"),
    case!("DATETIME", "DATEDIFF_BIG", "second_wide", "SELECT DATEDIFF_BIG(second, CAST('1900-01-01' AS DATETIME2), CAST('2100-01-01' AS DATETIME2))"),
    case!("DATETIME", "EOMONTH", "null_date", "SELECT EOMONTH(NULL)"),
    case!("DATETIME", "EOMONTH", "null_offset", "SELECT EOMONTH(CAST('2024-01-15' AS DATE), NULL)"),
    case!("DATETIME", "EOMONTH", "leap_feb", "SELECT EOMONTH(CAST('2024-02-01' AS DATE))"),
    case!("DATETIME", "EOMONTH", "nonleap_feb", "SELECT EOMONTH(CAST('2023-02-01' AS DATE))"),
    case!("DATETIME", "EOMONTH", "neg_offset", "SELECT EOMONTH(CAST('2024-03-15' AS DATE), -1)"),
    case!("DATETIME", "DATEFROMPARTS", "null_year", "SELECT DATEFROMPARTS(NULL, 1, 1)"),
    case!("DATETIME", "DATEFROMPARTS", "null_month", "SELECT DATEFROMPARTS(2024, NULL, 1)"),
    case!("DATETIME", "DATEFROMPARTS", "null_day", "SELECT DATEFROMPARTS(2024, 1, NULL)"),
    case!("DATETIME", "DATEFROMPARTS", "invalid_feb29_err", "SELECT DATEFROMPARTS(2023, 2, 29)"),
    case!("DATETIME", "DATEFROMPARTS", "invalid_month_err", "SELECT DATEFROMPARTS(2024, 13, 1)"),
    case!("DATETIME", "DATEFROMPARTS", "valid", "SELECT DATEFROMPARTS(2024, 2, 29)"),
    case!("DATETIME", "TIMEFROMPARTS", "null_hr", "SELECT TIMEFROMPARTS(NULL, 0, 0, 0, 0)"),
    case!("DATETIME", "TIMEFROMPARTS", "null_prec_err", "SELECT TIMEFROMPARTS(10, 20, 30, 0, NULL)"),
    case!("DATETIME", "TIMEFROMPARTS", "invalid_hr_err", "SELECT TIMEFROMPARTS(25, 0, 0, 0, 0)"),
    case!("DATETIME", "TIMEFROMPARTS", "valid", "SELECT TIMEFROMPARTS(10, 20, 30, 0, 0)"),
    case!("DATETIME", "DATETIMEFROMPARTS", "null_year", "SELECT DATETIMEFROMPARTS(NULL, 1, 1, 0, 0, 0, 0)"),
    case!("DATETIME", "DATETIMEFROMPARTS", "invalid_year_err", "SELECT DATETIMEFROMPARTS(1700, 1, 1, 0, 0, 0, 0)"),
    case!("DATETIME", "DATETIMEFROMPARTS", "valid", "SELECT DATETIMEFROMPARTS(2024, 3, 15, 10, 20, 30, 0)"),
    case!("DATETIME", "DATETIME2FROMPARTS", "null_year", "SELECT DATETIME2FROMPARTS(NULL, 1, 1, 0, 0, 0, 0, 0)"),
    case!("DATETIME", "DATETIME2FROMPARTS", "null_prec_err", "SELECT DATETIME2FROMPARTS(2024, 1, 1, 0, 0, 0, 0, NULL)"),
    case!("DATETIME", "SMALLDATETIMEFROMPARTS", "null_year", "SELECT SMALLDATETIMEFROMPARTS(NULL, 1, 1, 0, 0)"),
    case!("DATETIME", "SMALLDATETIMEFROMPARTS", "invalid_year_err", "SELECT SMALLDATETIMEFROMPARTS(1800, 1, 1, 0, 0)"),
    case!("DATETIME", "ISDATE", "null", "SELECT ISDATE(NULL)"),
    case!("DATETIME", "ISDATE", "empty", "SELECT ISDATE('')"),
    case!("DATETIME", "ISDATE", "valid_iso", "SELECT ISDATE('2024-02-29')"),
    case!("DATETIME", "ISDATE", "invalid_feb29", "SELECT ISDATE('2023-02-29')"),
    case!("DATETIME", "ISDATE", "garbage", "SELECT ISDATE('not-a-date')"),
    case!("DATETIME", "TODATETIMEOFFSET", "null_dt", "SELECT TODATETIMEOFFSET(NULL, '+02:00')"),
    case!("DATETIME", "TODATETIMEOFFSET", "null_off", "SELECT TODATETIMEOFFSET(CAST('2024-01-01 10:00:00' AS DATETIME2), NULL)"),
    case!("DATETIME", "SWITCHOFFSET", "null_dto", "SELECT SWITCHOFFSET(NULL, '+02:00')"),
    case!("DATETIME", "SWITCHOFFSET", "null_off", "SELECT SWITCHOFFSET(CAST('2024-01-01 10:00:00+00:00' AS DATETIMEOFFSET), NULL)"),

    // =========================================================================
    // 4. LOGIC & CONVERSION-SAFETY FUNCTIONS
    // =========================================================================
    case!("LOGIC", "ISNULL", "null_first", "SELECT ISNULL(NULL, 42)"),
    case!("LOGIC", "ISNULL", "non_null_first", "SELECT ISNULL(10, 42)"),
    case!("LOGIC", "ISNULL", "both_null", "SELECT ISNULL(NULL, NULL)"),
    case!("LOGIC", "ISNULL", "truncates_to_first_len", "SELECT ISNULL(CAST(NULL AS VARCHAR(3)), 'abcdef')"),
    case!("LOGIC", "COALESCE", "first_non_null", "SELECT COALESCE(NULL, 5, 10)"),
    case!("LOGIC", "COALESCE", "empty_string_not_null", "SELECT COALESCE('', 'fallback')"),
    case!("LOGIC", "COALESCE", "mixed_int_dec", "SELECT COALESCE(CAST(NULL AS INT), CAST(1.5 AS DECIMAL(4,1)))"),
    case!("LOGIC", "NULLIF", "equal", "SELECT NULLIF(5, 5)"),
    case!("LOGIC", "NULLIF", "unequal", "SELECT NULLIF(5, 6)"),
    case!("LOGIC", "NULLIF", "first_null", "SELECT NULLIF(CAST(NULL AS INT), 5)"),
    case!("LOGIC", "NULLIF", "second_null", "SELECT NULLIF(5, NULL)"),
    case!("LOGIC", "NULLIF", "str_case_insensitive", "SELECT NULLIF('abc', 'ABC')"),
    case!("LOGIC", "NULLIF", "str_trailing_spaces", "SELECT NULLIF('abc', 'abc   ')"),
    case!("LOGIC", "IIF", "true", "SELECT IIF(1 = 1, 'yes', 'no')"),
    case!("LOGIC", "IIF", "false", "SELECT IIF(1 = 2, 'yes', 'no')"),
    case!("LOGIC", "IIF", "unknown_null", "SELECT IIF(NULL = 1, 'yes', 'no')"),
    case!("LOGIC", "CHOOSE", "null_idx", "SELECT CHOOSE(NULL, 'a', 'b', 'c')"),
    case!("LOGIC", "CHOOSE", "zero_idx", "SELECT CHOOSE(0, 'a', 'b', 'c')"),
    case!("LOGIC", "CHOOSE", "neg_idx", "SELECT CHOOSE(-1, 'a', 'b', 'c')"),
    case!("LOGIC", "CHOOSE", "past_end", "SELECT CHOOSE(5, 'a', 'b', 'c')"),
    case!("LOGIC", "CHOOSE", "valid_2", "SELECT CHOOSE(2, 'a', 'b', 'c')"),
    case!("LOGIC", "CHOOSE", "float_idx_trunc", "SELECT CHOOSE(2.9, 'a', 'b', 'c')"),
    case!("LOGIC", "TRY_CAST", "null", "SELECT TRY_CAST(NULL AS INT)"),
    case!("LOGIC", "TRY_CAST", "invalid_int", "SELECT TRY_CAST('abc' AS INT)"),
    case!("LOGIC", "TRY_CAST", "overflow_int", "SELECT TRY_CAST('999999999999' AS INT)"),
    case!("LOGIC", "TRY_CAST", "invalid_date", "SELECT TRY_CAST('2023-02-29' AS DATE)"),
    case!("LOGIC", "TRY_CAST", "invalid_uuid", "SELECT TRY_CAST('not-a-guid' AS UNIQUEIDENTIFIER)"),
    case!("LOGIC", "TRY_CAST", "valid_int", "SELECT TRY_CAST('42' AS INT)"),
    case!("LOGIC", "TRY_CONVERT", "null", "SELECT TRY_CONVERT(INT, NULL)"),
    case!("LOGIC", "TRY_CONVERT", "invalid_int", "SELECT TRY_CONVERT(INT, 'xyz')"),
    case!("LOGIC", "TRY_CONVERT", "invalid_date", "SELECT TRY_CONVERT(DATE, '2023-02-30')"),
    case!("LOGIC", "TRY_CONVERT", "overflow_tinyint", "SELECT TRY_CONVERT(TINYINT, 300)"),
    case!("LOGIC", "TRY_CONVERT", "valid_date_101", "SELECT TRY_CONVERT(DATE, '03/15/2024', 101)"),

    // =========================================================================
    // 5. JSON SCALAR FUNCTIONS & TVFs
    // =========================================================================
    case!("JSON", "ISJSON", "null", "SELECT ISJSON(NULL)"),
    case!("JSON", "ISJSON", "empty", "SELECT ISJSON('')"),
    case!("JSON", "ISJSON", "spaces", "SELECT ISJSON('   ')"),
    case!("JSON", "ISJSON", "obj", "SELECT ISJSON('{\"a\":1}')"),
    case!("JSON", "ISJSON", "arr", "SELECT ISJSON('[1,2]')"),
    case!("JSON", "ISJSON", "scalar_num", "SELECT ISJSON('123')"),
    case!("JSON", "ISJSON", "scalar_str", "SELECT ISJSON('\"abc\"')"),
    case!("JSON", "ISJSON", "scalar_bool", "SELECT ISJSON('true')"),
    case!("JSON", "ISJSON", "scalar_null", "SELECT ISJSON('null')"),
    case!("JSON", "ISJSON", "invalid", "SELECT ISJSON('{a:1}')"),
    case!("JSON", "JSON_VALUE", "null_json", "SELECT JSON_VALUE(NULL, '$.a')"),
    case!("JSON", "JSON_VALUE", "null_path", "SELECT JSON_VALUE('{\"a\":1}', NULL)"),
    case!("JSON", "JSON_VALUE", "empty_json_err", "SELECT JSON_VALUE('', '$.a')"),
    case!("JSON", "JSON_VALUE", "invalid_json_err", "SELECT JSON_VALUE('{bad', '$.a')"),
    case!("JSON", "JSON_VALUE", "missing_lax", "SELECT JSON_VALUE('{\"a\":1}', '$.b')"),
    case!("JSON", "JSON_VALUE", "missing_strict_err", "SELECT JSON_VALUE('{\"a\":1}', 'strict $.b')"),
    case!("JSON", "JSON_VALUE", "obj_lax_null", "SELECT JSON_VALUE('{\"a\":{\"b\":1}}', '$.a')"),
    case!("JSON", "JSON_VALUE", "obj_strict_err", "SELECT JSON_VALUE('{\"a\":{\"b\":1}}', 'strict $.a')"),
    case!("JSON", "JSON_VALUE", "json_null_val", "SELECT JSON_VALUE('{\"a\":null}', '$.a')"),
    case!("JSON", "JSON_VALUE", "bool_val", "SELECT JSON_VALUE('{\"a\":true}', '$.a')"),
    case!("JSON", "JSON_VALUE", "num_val", "SELECT JSON_VALUE('{\"a\":42}', '$.a')"),
    case!("JSON", "JSON_VALUE", "empty_str_val", "SELECT JSON_VALUE('{\"a\":\"\"}', '$.a')"),
    case!("JSON", "JSON_QUERY", "null_json", "SELECT JSON_QUERY(NULL, '$.a')"),
    case!("JSON", "JSON_QUERY", "null_path", "SELECT JSON_QUERY('{\"a\":[1]}', NULL)"),
    case!("JSON", "JSON_QUERY", "invalid_json_err", "SELECT JSON_QUERY('{bad', '$')"),
    case!("JSON", "JSON_QUERY", "missing_lax", "SELECT JSON_QUERY('{\"a\":1}', '$.b')"),
    case!("JSON", "JSON_QUERY", "missing_strict_err", "SELECT JSON_QUERY('{\"a\":1}', 'strict $.b')"),
    case!("JSON", "JSON_QUERY", "scalar_lax_null", "SELECT JSON_QUERY('{\"a\":1}', '$.a')"),
    case!("JSON", "JSON_QUERY", "scalar_strict_err", "SELECT JSON_QUERY('{\"a\":1}', 'strict $.a')"),
    case!("JSON", "JSON_QUERY", "one_arg_root", "SELECT JSON_QUERY('{\"a\":1}')"),
    case!("JSON", "JSON_MODIFY", "null_json", "SELECT JSON_MODIFY(NULL, '$.a', 1)"),
    case!("JSON", "JSON_MODIFY", "null_path", "SELECT JSON_MODIFY('{\"a\":1}', NULL, 2)"),
    case!("JSON", "JSON_MODIFY", "null_val_lax_deletes", "SELECT JSON_MODIFY('{\"a\":1,\"b\":2}', '$.a', NULL)"),
    case!("JSON", "JSON_MODIFY", "null_val_strict_sets_null", "SELECT JSON_MODIFY('{\"a\":1,\"b\":2}', 'strict $.a', NULL)"),
    case!("JSON", "JSON_MODIFY", "update_int", "SELECT JSON_MODIFY('{\"a\":1}', '$.a', 2)"),
    case!("JSON", "JSON_MODIFY", "update_str", "SELECT JSON_MODIFY('{\"a\":1}', '$.a', 'hi')"),
    case!("JSON", "JSON_MODIFY", "insert_new_key", "SELECT JSON_MODIFY('{\"a\":1}', '$.b', 2)"),
    case!("JSON", "JSON_MODIFY", "append_array", "SELECT JSON_MODIFY('{\"a\":[1,2]}', 'append $.a', 3)"),
    case!("JSON", "JSON_MODIFY", "invalid_json_err", "SELECT JSON_MODIFY('{bad', '$.a', 1)"),
    case!("TVF", "OPENJSON", "null_json", "SELECT COUNT(*) FROM OPENJSON(NULL)"),
    case!("TVF", "OPENJSON", "null_path", "SELECT COUNT(*) FROM OPENJSON('{\"a\":1}', NULL)"),
    case!("TVF", "OPENJSON", "empty_str_err", "SELECT COUNT(*) FROM OPENJSON('')"),
    case!("TVF", "OPENJSON", "invalid_json_err", "SELECT COUNT(*) FROM OPENJSON('{bad')"),
    case!("TVF", "OPENJSON", "empty_obj", "SELECT COUNT(*) FROM OPENJSON('{}')"),
    case!("TVF", "OPENJSON", "empty_arr", "SELECT COUNT(*) FROM OPENJSON('[]')"),
    case!("TVF", "OPENJSON", "with_null_json", "SELECT COUNT(*) FROM OPENJSON(NULL) WITH (id INT '$.id')"),
    case!("TVF", "OPENJSON", "with_missing_lax", "SELECT id FROM OPENJSON('{\"a\":1}') WITH (id INT '$.missing')"),
    case!("TVF", "OPENJSON", "with_missing_strict_err", "SELECT id FROM OPENJSON('{\"a\":1}') WITH (id INT 'strict $.missing')"),
    case!("TVF", "OPENJSON", "default_types", "SELECT [key], [value], [type] FROM OPENJSON('{\"a\":1,\"b\":\"x\",\"c\":true,\"d\":null}') ORDER BY [key]"),
    case!("TVF", "STRING_SPLIT", "null_str", "SELECT COUNT(*) FROM STRING_SPLIT(NULL, ',')"),
    case!("TVF", "STRING_SPLIT", "null_sep_err", "SELECT COUNT(*) FROM STRING_SPLIT('a,b', NULL)"),
    case!("TVF", "STRING_SPLIT", "both_null_err", "SELECT COUNT(*) FROM STRING_SPLIT(NULL, NULL)"),
    case!("TVF", "STRING_SPLIT", "empty_str", "SELECT [value] FROM STRING_SPLIT('', ',')"),
    case!("TVF", "STRING_SPLIT", "empty_sep_err", "SELECT COUNT(*) FROM STRING_SPLIT('a,b', '')"),
    case!("TVF", "STRING_SPLIT", "multi_char_sep_err", "SELECT COUNT(*) FROM STRING_SPLIT('a,,b', ',,')"),
    case!("TVF", "STRING_SPLIT", "consecutive_delims", "SELECT COUNT(*) FROM STRING_SPLIT('a,,b,', ',')"),
    case!("TVF", "STRING_SPLIT", "no_match", "SELECT [value] FROM STRING_SPLIT('abc', ',')"),

    // =========================================================================
    // 6. CRYPTO / COMPRESSION / VARIANT
    // =========================================================================
    case!("CRYPTO", "HASHBYTES", "null_alg", "SELECT HASHBYTES(CAST(NULL AS VARCHAR(10)), 'abc')"),
    case!("CRYPTO", "HASHBYTES", "null_input", "SELECT HASHBYTES('SHA2_256', CAST(NULL AS VARCHAR(10)))"),
    case!("CRYPTO", "HASHBYTES", "empty_varchar_sha256", "SELECT HASHBYTES('SHA2_256', '')"),
    case!("CRYPTO", "HASHBYTES", "empty_nvarchar_sha256", "SELECT HASHBYTES('SHA2_256', N'')"),
    case!("CRYPTO", "HASHBYTES", "abc_varchar_sha256", "SELECT HASHBYTES('SHA2_256', 'abc')"),
    case!("CRYPTO", "HASHBYTES", "abc_nvarchar_sha256", "SELECT HASHBYTES('SHA2_256', N'abc')"),
    case!("CRYPTO", "HASHBYTES", "abc_md5", "SELECT HASHBYTES('MD5', 'abc')"),
    case!("CRYPTO", "HASHBYTES", "abc_sha1", "SELECT HASHBYTES('SHA1', 'abc')"),
    case!("CRYPTO", "HASHBYTES", "abc_sha512", "SELECT HASHBYTES('SHA2_512', 'abc')"),
    case!("CRYPTO", "HASHBYTES", "bad_alg_err", "SELECT HASHBYTES('NOT_AN_ALG', 'abc')"),
    case!("CRYPTO", "COMPRESS", "null", "SELECT COMPRESS(NULL)"),
    case!("CRYPTO", "DECOMPRESS", "null", "SELECT DECOMPRESS(NULL)"),
    case!("CRYPTO", "DECOMPRESS", "roundtrip_varchar", "SELECT CAST(DECOMPRESS(COMPRESS('hello world')) AS VARCHAR(100))"),
    case!("CRYPTO", "DECOMPRESS", "roundtrip_empty", "SELECT CAST(DECOMPRESS(COMPRESS('')) AS VARCHAR(100))"),
    case!("CRYPTO", "DECOMPRESS", "invalid_gzip_err", "SELECT DECOMPRESS(0x01020304)"),
    case!("CRYPTO", "SQL_VARIANT_PROPERTY", "null_val", "SELECT CAST(SQL_VARIANT_PROPERTY(NULL, 'BaseType') AS NVARCHAR(128))"),
    case!("CRYPTO", "SQL_VARIANT_PROPERTY", "null_prop", "SELECT CAST(SQL_VARIANT_PROPERTY(1, NULL) AS NVARCHAR(128))"),
    case!("CRYPTO", "SQL_VARIANT_PROPERTY", "unknown_prop", "SELECT CAST(SQL_VARIANT_PROPERTY(1, 'NoSuchProp') AS NVARCHAR(128))"),
    case!("CRYPTO", "SQL_VARIANT_PROPERTY", "int_basetype", "SELECT CAST(SQL_VARIANT_PROPERTY(CAST(1 AS INT), 'BaseType') AS NVARCHAR(128))"),
    case!("CRYPTO", "SQL_VARIANT_PROPERTY", "dec_scale", "SELECT CAST(SQL_VARIANT_PROPERTY(CAST(1.23 AS DECIMAL(10,2)), 'Scale') AS INT)"),

    // =========================================================================
    // 7. AGGREGATES — empty sets, all-NULL sets, mixed NULLs
    // =========================================================================
    case!("AGG", "COUNT", "empty_star", "SELECT COUNT(*) FROM (SELECT 1 AS x WHERE 1 = 0) t"),
    case!("AGG", "COUNT", "empty_col", "SELECT COUNT(x) FROM (SELECT 1 AS x WHERE 1 = 0) t"),
    case!("AGG", "COUNT", "all_null_col", "SELECT COUNT(x) FROM (SELECT CAST(NULL AS INT) AS x UNION ALL SELECT NULL) t"),
    case!("AGG", "COUNT", "distinct_with_null", "SELECT COUNT(DISTINCT x) FROM (SELECT 1 AS x UNION ALL SELECT 1 UNION ALL SELECT NULL) t"),
    case!("AGG", "SUM", "empty_set", "SELECT SUM(x) FROM (SELECT 1 AS x WHERE 1 = 0) t"),
    case!("AGG", "SUM", "all_null", "SELECT SUM(x) FROM (SELECT CAST(NULL AS INT) AS x UNION ALL SELECT NULL) t"),
    case!("AGG", "AVG", "empty_set", "SELECT AVG(x) FROM (SELECT 1 AS x WHERE 1 = 0) t"),
    case!("AGG", "AVG", "all_null", "SELECT AVG(x) FROM (SELECT CAST(NULL AS INT) AS x UNION ALL SELECT NULL) t"),
    case!("AGG", "AVG", "int_truncation", "SELECT AVG(x) FROM (SELECT 1 AS x UNION ALL SELECT 2) t"),
    case!("AGG", "MIN", "empty_set", "SELECT MIN(x) FROM (SELECT 1 AS x WHERE 1 = 0) t"),
    case!("AGG", "MIN", "all_null", "SELECT MIN(x) FROM (SELECT CAST(NULL AS INT) AS x UNION ALL SELECT NULL) t"),
    case!("AGG", "MAX", "empty_set", "SELECT MAX(x) FROM (SELECT 1 AS x WHERE 1 = 0) t"),
    case!("AGG", "MAX", "all_null", "SELECT MAX(x) FROM (SELECT CAST(NULL AS INT) AS x UNION ALL SELECT NULL) t"),
    case!("AGG", "STRING_AGG", "empty_set", "SELECT STRING_AGG(x, ',') FROM (SELECT CAST('a' AS VARCHAR(10)) AS x WHERE 1 = 0) t"),
    case!("AGG", "STRING_AGG", "all_null_vals", "SELECT STRING_AGG(x, ',') FROM (SELECT CAST(NULL AS VARCHAR(10)) AS x UNION ALL SELECT NULL) t"),
    case!("AGG", "STRING_AGG", "mixed_null_vals", "SELECT STRING_AGG(x, ',') WITHIN GROUP (ORDER BY id) FROM (SELECT 1 AS id, 'a' AS x UNION ALL SELECT 2, NULL UNION ALL SELECT 3, 'b') t"),
    case!("AGG", "STRING_AGG", "null_sep", "SELECT STRING_AGG(x, NULL) WITHIN GROUP (ORDER BY id) FROM (SELECT 1 AS id, 'a' AS x UNION ALL SELECT 2, 'b') t"),
    case!("AGG", "STRING_AGG", "empty_strings", "SELECT STRING_AGG(x, ',') WITHIN GROUP (ORDER BY id) FROM (SELECT 1 AS id, '' AS x UNION ALL SELECT 2, '') t"),

    // =========================================================================
    // 8. METADATA FUNCTIONS — NULL & nonexistent object/schema/type/column
    // =========================================================================
    case!("METADATA", "OBJECT_ID", "null_name", "SELECT OBJECT_ID(NULL)"),
    case!("METADATA", "OBJECT_ID", "empty_name", "SELECT OBJECT_ID('')"),
    case!("METADATA", "OBJECT_ID", "nonexistent", "SELECT OBJECT_ID('dbo.NoSuchObject_999999')"),
    case!("METADATA", "OBJECT_ID", "null_type", "SELECT OBJECT_ID('dbo.NoSuchObject_999999', NULL)"),
    case!("METADATA", "OBJECT_NAME", "null", "SELECT OBJECT_NAME(NULL)"),
    case!("METADATA", "OBJECT_NAME", "nonexistent", "SELECT OBJECT_NAME(-999999)"),
    case!("METADATA", "OBJECT_SCHEMA_NAME", "null", "SELECT OBJECT_SCHEMA_NAME(NULL)"),
    case!("METADATA", "OBJECT_SCHEMA_NAME", "nonexistent", "SELECT OBJECT_SCHEMA_NAME(-999999)"),
    case!("METADATA", "SCHEMA_ID", "null_returns_default_id", "SELECT CASE WHEN SCHEMA_ID(NULL) IS NULL THEN 1 ELSE 0 END"),
    case!("METADATA", "SCHEMA_ID", "dbo", "SELECT SCHEMA_ID('dbo')"),
    case!("METADATA", "SCHEMA_ID", "nonexistent", "SELECT SCHEMA_ID('no_such_schema_999999')"),
    case!("METADATA", "SCHEMA_NAME", "dbo_1", "SELECT SCHEMA_NAME(1)"),
    case!("METADATA", "SCHEMA_NAME", "null", "SELECT SCHEMA_NAME(NULL)"),
    case!("METADATA", "SCHEMA_NAME", "nonexistent", "SELECT SCHEMA_NAME(-999999)"),
    case!("METADATA", "TYPE_ID", "null", "SELECT TYPE_ID(NULL)"),
    case!("METADATA", "TYPE_ID", "int", "SELECT TYPE_ID('int')"),
    case!("METADATA", "TYPE_ID", "nonexistent", "SELECT TYPE_ID('no_such_type_999')"),
    case!("METADATA", "TYPE_NAME", "null", "SELECT TYPE_NAME(NULL)"),
    case!("METADATA", "TYPE_NAME", "int_56", "SELECT TYPE_NAME(56)"),
    case!("METADATA", "TYPE_NAME", "nonexistent", "SELECT TYPE_NAME(-999)"),
    case!("METADATA", "COL_LENGTH", "null_tbl", "SELECT COL_LENGTH(NULL, 'a')"),
    case!("METADATA", "COL_LENGTH", "null_col", "SELECT COL_LENGTH('dbo.NoSuch_999', NULL)"),
    case!("METADATA", "COL_LENGTH", "nonexistent", "SELECT COL_LENGTH('dbo.NoSuch_999', 'a')"),
    case!("METADATA", "COL_NAME", "null_id", "SELECT COL_NAME(NULL, 1)"),
    case!("METADATA", "COL_NAME", "null_colid", "SELECT COL_NAME(-999, NULL)"),
    case!("METADATA", "COLUMNPROPERTY", "null_id", "SELECT COLUMNPROPERTY(NULL, 'a', 'AllowsNull')"),
    case!("METADATA", "OBJECTPROPERTY", "null_id", "SELECT OBJECTPROPERTY(NULL, 'IsTable')"),
    case!("METADATA", "OBJECTPROPERTYEX", "null_id", "SELECT CAST(OBJECTPROPERTYEX(NULL, 'BaseType') AS NVARCHAR(128))"),
    case!("METADATA", "DB_ID", "nonexistent", "SELECT DB_ID('no_such_db_999999')"),
    case!("METADATA", "DB_NAME", "nonexistent", "SELECT DB_NAME(-999)"),
];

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

fn fmt_rows(rows: &[Vec<DiffValue>]) -> String {
    if rows.is_empty() {
        return "<0 rows>".to_string();
    }
    if rows.len() == 1 && rows[0].len() == 1 {
        return format!("{:?}", rows[0][0]);
    }
    format!("{:?}", rows)
}

fn run_tl_catching_panic(
    engine: &Engine,
    sql: &str,
) -> Result<Result<Vec<Vec<DiffValue>>, harness::BatchError>, String> {
    match catch_unwind(AssertUnwindSafe(|| {
        run_tsql_lite_batch_detailed(engine, sql)
    })) {
        Ok(res) => Ok(res),
        Err(payload) => {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "<non-string panic>".to_string()
            };
            Err(msg)
        }
    }
}

/// Offline smoke test (runs in regular `cargo test`): ensures zero cells in the
/// built-in functions matrix panic in `tsql-lite`.
#[test]
fn builtin_functions_matrix_smoke_does_not_panic() {
    let engine = Engine::new();
    let mut panics = Vec::new();
    for case in BUILTIN_MATRIX {
        if let Err(p) = run_tl_catching_panic(&engine, case.sql) {
            panics.push(format!(
                "{}.{} ({}): {} => {}",
                case.family, case.func, case.label, case.sql, p
            ));
        }
    }
    assert!(
        panics.is_empty(),
        "Built-in functions matrix produced {} panics:\n{}",
        panics.len(),
        panics.join("\n")
    );
}

#[tokio::test]
#[ignore = "Requires live SQL Server container; run with -- --ignored --nocapture"]
async fn builtin_functions_differential_matrix_report() {
    let cfg = LiveSqlServerConfig::from_env();
    let mut client = connect_sqlserver(&cfg)
        .await
        .expect("Failed to connect to live SQL Server");
    let major = detect_sqlserver_major_version(&mut client)
        .await
        .expect("Failed to detect SQL Server major version");
    println!(
        "Connected to SQL Server major={} (matrix cells={})",
        major,
        BUILTIN_MATRIX.len()
    );

    let engine = Engine::new();
    let mut total = 0usize;
    let mut skipped = 0usize;
    let mut both_ok_match = 0usize;
    let mut both_err = 0usize;
    let mut grouped: BTreeMap<(MismatchKind, String), Vec<String>> = BTreeMap::new();
    let mut family_stats: BTreeMap<&'static str, (usize, usize)> = BTreeMap::new();

    for case in BUILTIN_MATRIX {
        if major < case.min_major {
            skipped += 1;
            continue;
        }
        total += 1;
        let entry = family_stats.entry(case.family).or_insert((0, 0));
        entry.0 += 1;

        let ss = run_sqlserver_batch_detailed(&mut client, case.sql).await;
        let tl_res = run_tl_catching_panic(&engine, case.sql);
        let key = format!("{}.{}", case.family, case.func);

        let tl = match tl_res {
            Ok(inner) => inner,
            Err(panic_msg) => {
                grouped
                    .entry((MismatchKind::Panic, key))
                    .or_default()
                    .push(format!(
                        "{} [{}]: PANIC={}",
                        case.label, case.sql, panic_msg
                    ));
                continue;
            }
        };

        match (ss, tl) {
            (Ok(ss_rows), Ok(tl_rows)) => {
                if rows_match(&ss_rows, &tl_rows, true) {
                    both_ok_match += 1;
                    entry.1 += 1;
                } else {
                    grouped
                        .entry((MismatchKind::ValueMismatch, key))
                        .or_default()
                        .push(format!(
                            "{} [{}]: SQLServer={} | tsql-lite={}",
                            case.label,
                            case.sql,
                            fmt_rows(&ss_rows),
                            fmt_rows(&tl_rows)
                        ));
                }
            }
            (Err(_), Err(_)) => {
                both_err += 1;
                entry.1 += 1;
            }
            (Ok(ss_rows), Err(tl_err)) => {
                grouped
                    .entry((MismatchKind::SqlServerOkTsqlLiteErr, key))
                    .or_default()
                    .push(format!(
                        "{} [{}]: SQLServer={} | tsql-lite ERR={}",
                        case.label,
                        case.sql,
                        fmt_rows(&ss_rows),
                        tl_err.message
                    ));
            }
            (Err(ss_err), Ok(tl_rows)) => {
                grouped
                    .entry((MismatchKind::SqlServerErrTsqlLiteOk, key))
                    .or_default()
                    .push(format!(
                        "{} [{}]: SQLServer ERR(code {:?}: {}) | tsql-lite={}",
                        case.label,
                        case.sql,
                        ss_err.code,
                        ss_err.message,
                        fmt_rows(&tl_rows)
                    ));
            }
        }
    }

    let mut count_panic = 0usize;
    let mut count_val = 0usize;
    let mut count_ss_ok = 0usize;
    let mut count_ss_err = 0usize;
    for ((kind, key), samples) in &grouped {
        match kind {
            MismatchKind::Panic => count_panic += samples.len(),
            MismatchKind::ValueMismatch => count_val += samples.len(),
            MismatchKind::SqlServerOkTsqlLiteErr => count_ss_ok += samples.len(),
            MismatchKind::SqlServerErrTsqlLiteOk => count_ss_err += samples.len(),
        }
        println!("\n[{}] {} ({} cases):", kind, key, samples.len());
        for s in samples {
            println!("    {}", s);
        }
    }

    println!("\n=== BY FAMILY ===");
    for (fam, (tot, pass)) in &family_stats {
        println!(
            "  {:10} {:3}/{:3} ({:5.1}%)",
            fam,
            pass,
            tot,
            100.0 * (*pass as f64) / (*tot as f64)
        );
    }

    let total_mismatches = count_panic + count_val + count_ss_ok + count_ss_err;
    println!(
        "\n=== MATRIX SUMMARY (total={}, skipped={}) ===\n  PASS (both OK & equal):   {}\n  PASS (both ERR):          {}\n  FAIL TSQLLITE_PANIC:      {}\n  FAIL VALUE_MISMATCH:      {}\n  FAIL SS_OK_TSQLLITE_ERR:  {}\n  FAIL SS_ERR_TSQLLITE_OK:  {}\n  TOTAL MISMATCHES:         {} ({:.1}% parity)",
        total,
        skipped,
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
        "Built-in functions differential matrix found {} mismatches out of {} cells",
        total_mismatches, total
    );
}

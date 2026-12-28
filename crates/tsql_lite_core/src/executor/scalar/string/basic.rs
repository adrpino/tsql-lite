use crate::ast::Expr;
use crate::catalog::Catalog;
use crate::error::DbError;
use crate::storage::Storage;
use crate::types::Value;

use super::super::super::clock::Clock;
use super::super::super::context::ExecutionContext;
use super::super::super::evaluator::eval_expr;
use super::super::super::model::ContextTable;

pub(crate) fn eval_len(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution("LEN expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    match val {
        Value::Null => Ok(Value::Null),
        Value::Char(s) | Value::VarChar(s) | Value::NChar(s) | Value::NVarChar(s) => {
            Ok(Value::Int(s.trim_end_matches(' ').chars().count() as i32))
        }
        _ => {
            let s = val.to_string_value();
            Ok(Value::Int(s.trim_end_matches(' ').chars().count() as i32))
        }
    }
}

pub(crate) fn eval_substring(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 3 {
        return Err(DbError::Execution("SUBSTRING expects 3 arguments".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let start = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    let length = eval_expr(&args[2], row, ctx, catalog, storage, clock)?;

    if val.is_null() || start.is_null() || length.is_null() {
        return Ok(Value::Null);
    }

    let start_i = start.to_integer_i64().unwrap_or(1);
    let len_i = length.to_integer_i64().unwrap_or(0);
    if len_i < 0 {
        return Err(DbError::Custom {
            class: 16,
            number: 536,
            message: "Invalid length parameter passed to the substring function.".into(),
        });
    }

    if let Value::Binary(ref bytes) | Value::VarBinary(ref bytes) = val {
        let start_idx = if start_i <= 0 {
            0
        } else {
            ((start_i - 1) as usize).min(bytes.len())
        };
        let adj_len = if start_i <= 0 {
            (len_i + start_i - 1).max(0) as usize
        } else {
            len_i as usize
        };
        let end_idx = start_idx.saturating_add(adj_len).min(bytes.len());
        return Ok(Value::VarBinary(bytes[start_idx..end_idx].to_vec()));
    }

    let s = val.to_string_value();

    let start_idx = if start_i <= 0 {
        0
    } else {
        (start_i - 1) as usize
    };
    let adj_len = if start_i <= 0 {
        (len_i + start_i - 1).max(0) as usize
    } else {
        len_i as usize
    };
    let result: String = if adj_len == 0 {
        String::new()
    } else {
        s.chars().skip(start_idx).take(adj_len).collect()
    };

    match val {
        Value::NVarChar(_) | Value::NChar(_) => Ok(Value::NVarChar(result)),
        _ => Ok(Value::VarChar(result)),
    }
}

pub(crate) fn eval_upper(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution("UPPER expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    match val {
        Value::Null => Ok(Value::Null),
        Value::VarChar(s) | Value::NVarChar(s) | Value::Char(s) | Value::NChar(s) => {
            Ok(Value::VarChar(s.to_uppercase()))
        }
        _ => Ok(Value::VarChar(val.to_string_value().to_uppercase())),
    }
}

pub(crate) fn eval_lower(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution("LOWER expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    match val {
        Value::Null => Ok(Value::Null),
        Value::VarChar(s) | Value::NVarChar(s) | Value::Char(s) | Value::NChar(s) => {
            Ok(Value::VarChar(s.to_lowercase()))
        }
        _ => Ok(Value::VarChar(val.to_string_value().to_lowercase())),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_trim(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
    left: bool,
    right: bool,
) -> Result<Value, DbError> {
    if args.is_empty() || args.len() > 2 {
        return Err(DbError::Execution("TRIM expects 1 or 2 arguments".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let trim_chars: Option<Vec<char>> = if args.len() == 2 {
        let chars_val = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
        if chars_val.is_null() {
            return Ok(Value::Null);
        }
        Some(chars_val.to_string_value().chars().collect())
    } else {
        None
    };
    if val.is_null() {
        return Ok(Value::Null);
    }
    let s = val.to_string_value();
    let mut result = s.as_str();
    match trim_chars {
        Some(chars) => {
            if left {
                result = result.trim_start_matches(|c| chars.contains(&c));
            }
            if right {
                result = result.trim_end_matches(|c| chars.contains(&c));
            }
        }
        None => {
            // SQL Server LTRIM/RTRIM/TRIM without explicit characters strip only ASCII space (0x20).
            if left {
                result = result.trim_start_matches(' ');
            }
            if right {
                result = result.trim_end_matches(' ');
            }
        }
    }
    Ok(Value::VarChar(result.to_string()))
}

fn replace_case_insensitive(
    source: &str,
    needle: &str,
    replacement: &str,
) -> Result<String, DbError> {
    if needle.is_empty() {
        return Ok(source.to_string());
    }
    if source.is_ascii() && needle.is_ascii() {
        let src_bytes = source.as_bytes();
        let needle_bytes = needle.as_bytes();
        let nlen = needle_bytes.len();
        if nlen > src_bytes.len() {
            return Ok(source.to_string());
        }
        let mut out = String::with_capacity(source.len().min(super::MAX_STRING_RESULT_BYTES));
        let mut i = 0;
        let mut last = 0;
        while i + nlen <= src_bytes.len() {
            if src_bytes[i..i + nlen].eq_ignore_ascii_case(needle_bytes) {
                let seg_len = i - last;
                if out
                    .len()
                    .saturating_add(seg_len)
                    .saturating_add(replacement.len())
                    > super::MAX_STRING_RESULT_BYTES
                {
                    return Err(DbError::Execution(
                        "REPLACE result exceeds maximum allowed string size".into(),
                    ));
                }
                out.push_str(&source[last..i]);
                out.push_str(replacement);
                i += nlen;
                last = i;
            } else {
                i += 1;
            }
        }
        if last == 0 {
            return Ok(source.to_string());
        }
        let tail = &source[last..];
        if out.len().saturating_add(tail.len()) > super::MAX_STRING_RESULT_BYTES {
            return Err(DbError::Execution(
                "REPLACE result exceeds maximum allowed string size".into(),
            ));
        }
        out.push_str(tail);
        return Ok(out);
    }

    // Unicode path: expand each source char via full `to_lowercase()` while tracking
    // its originating `(byte_start, byte_end)` in `source` so multi-codepoint
    // lowercase expansions (e.g. 'İ' -> "i\u{307}") match accurately.
    let needle_lower: Vec<char> = needle.to_lowercase().chars().collect();
    let nlen = needle_lower.len();
    if nlen == 0 {
        return Ok(source.to_string());
    }
    let mut src_lower: Vec<char> = Vec::with_capacity(source.len());
    let mut src_ranges: Vec<(usize, usize)> = Vec::with_capacity(source.len());
    for (byte_start, ch) in source.char_indices() {
        let byte_end = byte_start + ch.len_utf8();
        for lch in ch.to_lowercase() {
            src_lower.push(lch);
            src_ranges.push((byte_start, byte_end));
        }
    }
    if nlen > src_lower.len() {
        return Ok(source.to_string());
    }
    let mut out = String::with_capacity(source.len().min(super::MAX_STRING_RESULT_BYTES));
    let mut i = 0;
    let mut last_byte = 0;
    while i < src_lower.len() {
        if i + nlen <= src_lower.len() && src_lower[i..i + nlen] == needle_lower[..] {
            let match_start = src_ranges[i].0;
            let match_end = src_ranges[i + nlen - 1].1;
            let seg = &source[last_byte..match_start];
            if out
                .len()
                .saturating_add(seg.len())
                .saturating_add(replacement.len())
                > super::MAX_STRING_RESULT_BYTES
            {
                return Err(DbError::Execution(
                    "REPLACE result exceeds maximum allowed string size".into(),
                ));
            }
            out.push_str(seg);
            out.push_str(replacement);
            last_byte = match_end;
            // Advance past every lowered code point belonging to the replaced source span.
            i += nlen;
            while i < src_lower.len() && src_ranges[i].0 < match_end {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    if last_byte == 0 {
        return Ok(source.to_string());
    }
    let tail = &source[last_byte..];
    if out.len().saturating_add(tail.len()) > super::MAX_STRING_RESULT_BYTES {
        return Err(DbError::Execution(
            "REPLACE result exceeds maximum allowed string size".into(),
        ));
    }
    out.push_str(tail);
    Ok(out)
}

pub(crate) fn eval_replace(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 3 {
        return Err(DbError::Execution("REPLACE expects 3 arguments".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let from = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    let to = eval_expr(&args[2], row, ctx, catalog, storage, clock)?;

    if val.is_null() || from.is_null() || to.is_null() {
        return Ok(Value::Null);
    }

    let s = val.to_string_value();
    let f = from.to_string_value();
    let t = to.to_string_value();
    Ok(Value::VarChar(replace_case_insensitive(&s, &f, &t)?))
}

pub(crate) fn eval_left(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution("LEFT expects 2 arguments".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let count = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;

    if val.is_null() || count.is_null() {
        return Ok(Value::Null);
    }

    let n_raw = count.to_integer_i64().unwrap_or(0);
    if n_raw < 0 {
        return Err(DbError::Custom {
            class: 16,
            number: 536,
            message: "Invalid length parameter passed to the left function.".into(),
        });
    }
    let s = val.to_string_value();
    let result: String = s.chars().take(n_raw as usize).collect();
    Ok(Value::VarChar(result))
}

pub(crate) fn eval_right(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution("RIGHT expects 2 arguments".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let count = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;

    if val.is_null() || count.is_null() {
        return Ok(Value::Null);
    }

    let n_raw = count.to_integer_i64().unwrap_or(0);
    if n_raw < 0 {
        return Err(DbError::Custom {
            class: 16,
            number: 536,
            message: "Invalid length parameter passed to the right function.".into(),
        });
    }
    let s = val.to_string_value();
    let chars: Vec<char> = s.chars().collect();
    let start = chars.len().saturating_sub(n_raw as usize);
    let result: String = chars[start..].iter().collect();
    Ok(Value::VarChar(result))
}

pub(crate) fn eval_ascii(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.is_empty() {
        return Err(DbError::Execution("ASCII expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if val.is_null() {
        return Ok(Value::Null);
    }
    let s = val.to_string_value();
    if let Some(c) = s.chars().next() {
        Ok(Value::Int(c as i32))
    } else {
        Ok(Value::Null)
    }
}

pub(crate) fn eval_char(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.is_empty() {
        return Err(DbError::Execution("CHAR expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if val.is_null() {
        return Ok(Value::Null);
    }
    let Some(code) = val.to_integer_i64() else {
        return Ok(Value::Null);
    };
    if !(0..=255).contains(&code) {
        return Ok(Value::Null);
    }
    Ok(Value::VarChar(((code as u8) as char).to_string()))
}

pub(crate) fn eval_nchar(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.is_empty() {
        return Err(DbError::Execution("NCHAR expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if val.is_null() {
        return Ok(Value::Null);
    }
    let Some(code) = val.to_integer_i64() else {
        return Ok(Value::Null);
    };
    if !(0..=65535).contains(&code) {
        return Ok(Value::Null);
    }
    if let Some(c) = std::char::from_u32(code as u32) {
        Ok(Value::NVarChar(c.to_string()))
    } else {
        Ok(Value::Null)
    }
}

pub(crate) fn eval_datalength(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution("DATALENGTH expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    match val {
        Value::Null => Ok(Value::Null),
        Value::Bit(_) | Value::TinyInt(_) => Ok(Value::Int(1)),
        Value::SmallInt(_) => Ok(Value::Int(2)),
        Value::Int(_) => Ok(Value::Int(4)),
        Value::BigInt(_) | Value::Float(_) | Value::DateTime(_) | Value::DateTime2(_) => {
            Ok(Value::Int(8))
        }
        Value::Decimal(_, _) => Ok(Value::Int(17)), // Max precision i128
        Value::Money(_) => Ok(Value::Int(8)),
        Value::SmallMoney(_) => Ok(Value::Int(4)),
        Value::Char(s) | Value::VarChar(s) => Ok(Value::Int(s.len() as i32)),
        Value::NChar(s) | Value::NVarChar(s) => Ok(Value::Int((s.encode_utf16().count() * 2) as i32)),
        Value::Binary(v) | Value::VarBinary(v) => Ok(Value::Int(v.len() as i32)),
        Value::Vector(v) => Ok(Value::Int((v.len() * 4) as i32)),
        Value::Date(_) => Ok(Value::Int(3)),
        Value::Time(_) => Ok(Value::Int(5)), // Simplified
        Value::SmallDateTime(_) => Ok(Value::Int(4)),
        Value::DateTimeOffset(_) => Ok(Value::Int(10)),
        Value::UniqueIdentifier(_) => Ok(Value::Int(16)),
        Value::SqlVariant(inner) => {
            // Recurse for SqlVariant
            eval_datalength_internal(&inner)
        }
    }
}

fn eval_datalength_internal(val: &Value) -> Result<Value, DbError> {
    match val {
        Value::Null => Ok(Value::Null),
        Value::Bit(_) | Value::TinyInt(_) => Ok(Value::Int(1)),
        Value::SmallInt(_) => Ok(Value::Int(2)),
        Value::Int(_) => Ok(Value::Int(4)),
        Value::BigInt(_) | Value::Float(_) | Value::DateTime(_) | Value::DateTime2(_) => {
            Ok(Value::Int(8))
        }
        Value::Decimal(_, _) => Ok(Value::Int(17)),
        Value::Money(_) => Ok(Value::Int(8)),
        Value::SmallMoney(_) => Ok(Value::Int(4)),
        Value::Char(s) | Value::VarChar(s) => Ok(Value::Int(s.len() as i32)),
        Value::NChar(s) | Value::NVarChar(s) => Ok(Value::Int((s.encode_utf16().count() * 2) as i32)),
        Value::Binary(v) | Value::VarBinary(v) => Ok(Value::Int(v.len() as i32)),
        Value::Vector(v) => Ok(Value::Int((v.len() * 4) as i32)),
        Value::Date(_) => Ok(Value::Int(3)),
        Value::Time(_) => Ok(Value::Int(5)),
        Value::SmallDateTime(_) => Ok(Value::Int(4)),
        Value::DateTimeOffset(_) => Ok(Value::Int(10)),
        Value::UniqueIdentifier(_) => Ok(Value::Int(16)),
        Value::SqlVariant(inner) => eval_datalength_internal(inner),
    }
}

pub(crate) fn eval_unicode(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.is_empty() {
        return Err(DbError::Execution("UNICODE expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if val.is_null() {
        return Ok(Value::Null);
    }
    let s = val.to_string_value();
    if let Some(c) = s.chars().next() {
        Ok(Value::Int(c as i32))
    } else {
        Ok(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_case_insensitive_ascii_and_unicode_expansions() {
        assert_eq!(
            replace_case_insensitive("Hello World WORLD", "world", "SQL").unwrap(),
            "Hello SQL SQL"
        );
        assert_eq!(
            replace_case_insensitive("abcdef", "xyz", "SQL").unwrap(),
            "abcdef"
        );
        assert_eq!(
            replace_case_insensitive("abcdef", "", "SQL").unwrap(),
            "abcdef"
        );
        // Unicode multi-codepoint lowercase expansion: 'İ' -> "i\u{307}".
        assert_eq!(
            replace_case_insensitive("İstanbul İ", "İ", "X").unwrap(),
            "Xstanbul X"
        );
        assert_eq!(
            replace_case_insensitive("Café", "CAFÉ", "Tea").unwrap(),
            "Tea"
        );
    }
}

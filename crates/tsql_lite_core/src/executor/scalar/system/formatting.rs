use crate::ast::Expr;
use crate::catalog::Catalog;
use crate::error::DbError;
use crate::storage::Storage;
use crate::types::Value;

use super::super::super::clock::Clock;
use super::super::super::context::ExecutionContext;
use super::super::super::evaluator::eval_expr;
use super::super::super::model::ContextTable;

fn split_parsename_parts(obj: &str) -> Option<Vec<String>> {
    if obj.is_empty() {
        return None;
    }
    let chars: Vec<char> = obj.chars().collect();
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut i = 0;
    let mut in_brackets = false;
    let mut in_dquotes = false;
    while i < chars.len() {
        let c = chars[i];
        if in_brackets {
            if c == ']' {
                if i + 1 < chars.len() && chars[i + 1] == ']' {
                    cur.push(']');
                    i += 2;
                    continue;
                }
                in_brackets = false;
                i += 1;
                continue;
            }
            cur.push(c);
            i += 1;
        } else if in_dquotes {
            if c == '"' {
                if i + 1 < chars.len() && chars[i + 1] == '"' {
                    cur.push('"');
                    i += 2;
                    continue;
                }
                in_dquotes = false;
                i += 1;
                continue;
            }
            cur.push(c);
            i += 1;
        } else if c == '[' && cur.is_empty() {
            in_brackets = true;
            i += 1;
        } else if c == '"' && cur.is_empty() {
            in_dquotes = true;
            i += 1;
        } else if c == '.' {
            parts.push(std::mem::take(&mut cur));
            i += 1;
        } else {
            cur.push(c);
            i += 1;
        }
    }
    if in_brackets || in_dquotes {
        return None;
    }
    parts.push(cur);
    if parts.len() > 4 {
        return None;
    }
    Some(parts)
}

pub(crate) fn eval_parsename(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution("PARSENAME expects 2 arguments".into()));
    }
    let obj_val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let piece_val = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;

    if obj_val.is_null() || piece_val.is_null() {
        return Ok(Value::Null);
    }

    let obj = obj_val.to_string_value();
    let piece = piece_val.to_integer_i64().unwrap_or(0);
    if !(1..=4).contains(&piece) {
        return Ok(Value::Null);
    }

    let Some(mut parts) = split_parsename_parts(&obj) else {
        return Ok(Value::Null);
    };
    parts.reverse();
    let idx = (piece - 1) as usize;
    match parts.get(idx) {
        Some(s) if !s.is_empty() => Ok(Value::NVarChar(s.clone())),
        _ => Ok(Value::Null),
    }
}

pub(crate) fn eval_quotename(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.is_empty() || args.len() > 2 {
        return Err(DbError::Execution(
            "QUOTENAME expects 1 or 2 arguments".into(),
        ));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let quote_opt = if args.len() == 2 {
        let v = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
        if v.is_null() {
            return Ok(Value::Null);
        }
        let qs = v.to_string_value();
        qs.chars().next()
    } else {
        Some('[')
    };
    if val.is_null() {
        return Ok(Value::Null);
    }
    let s = val.to_string_value();
    if s.chars().count() > 128 {
        return Ok(Value::Null);
    }
    let Some(quote_char) = quote_opt else {
        return Ok(Value::Null);
    };

    let result = match quote_char {
        '\'' => format!("'{}'", s.replace('\'', "''")),
        '[' | ']' => format!("[{}]", s.replace(']', "]]")),
        '"' => format!("\"{}\"", s.replace('"', "\"\"")),
        '(' | ')' => format!("({})", s),
        '<' | '>' => format!("<{}>", s),
        '{' | '}' => format!("{{{}}}", s),
        '`' => format!("`{}`", s.replace('`', "``")),
        _ => return Ok(Value::Null),
    };
    Ok(Value::NVarChar(result))
}

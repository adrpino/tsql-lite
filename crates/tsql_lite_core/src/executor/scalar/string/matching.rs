use crate::ast::Expr;
use crate::catalog::Catalog;
use crate::error::DbError;
use crate::storage::Storage;
use crate::types::Value;

use super::super::super::clock::Clock;
use super::super::super::context::ExecutionContext;
use super::super::super::evaluator::eval_expr;
use super::super::super::model::ContextTable;

pub(crate) fn eval_charindex(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() < 2 || args.len() > 3 {
        return Err(DbError::Execution(
            "CHARINDEX expects 2 or 3 arguments".into(),
        ));
    }
    let search = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let target = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;

    if search.is_null() || target.is_null() {
        return Ok(Value::Null);
    }

    let search_str = search.to_string_value().to_lowercase();
    let target_str = target.to_string_value().to_lowercase();

    let start_pos = if args.len() == 3 {
        let sp = eval_expr(&args[2], row, ctx, catalog, storage, clock)?;
        if sp.is_null() {
            return Ok(Value::Null);
        }
        sp.to_integer_i64().unwrap_or(1)
    } else {
        1
    };

    let start_idx = if start_pos > 1 {
        (start_pos - 1) as usize
    } else {
        0
    };
    let target_chars: Vec<char> = target_str.chars().collect();
    let search_chars: Vec<char> = search_str.chars().collect();
    let result = if search_chars.is_empty() {
        0
    } else if start_idx + search_chars.len() <= target_chars.len() {
        target_chars[start_idx..]
            .windows(search_chars.len())
            .position(|w| w == search_chars.as_slice())
            .map(|pos| (start_idx + pos + 1) as i64)
            .unwrap_or(0)
    } else {
        0
    };

    Ok(Value::Int(result as i32))
}

#[derive(Debug, Clone)]
enum PatToken {
    AnySeq,
    AnyChar,
    Literal(char),
    CharClass {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

fn compile_patindex_tokens(pat: &str) -> Vec<PatToken> {
    let chars: Vec<char> = pat.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '%' => {
                if !matches!(tokens.last(), Some(PatToken::AnySeq)) {
                    tokens.push(PatToken::AnySeq);
                }
                i += 1;
            }
            '_' => {
                tokens.push(PatToken::AnyChar);
                i += 1;
            }
            '[' => {
                if let Some(close_rel) = chars[i + 1..].iter().position(|&c| c == ']') {
                    let close = i + 1 + close_rel;
                    let mut j = i + 1;
                    let negated = if j < close && chars[j] == '^' {
                        j += 1;
                        true
                    } else {
                        false
                    };
                    let mut ranges = Vec::new();
                    while j < close {
                        let lo = chars[j].to_lowercase().next().unwrap_or(chars[j]);
                        if j + 2 < close && chars[j + 1] == '-' {
                            let hi = chars[j + 2].to_lowercase().next().unwrap_or(chars[j + 2]);
                            ranges.push((lo, hi));
                            j += 3;
                        } else {
                            ranges.push((lo, lo));
                            j += 1;
                        }
                    }
                    tokens.push(PatToken::CharClass { negated, ranges });
                    i = close + 1;
                } else {
                    let lo = '[';
                    tokens.push(PatToken::Literal(lo));
                    i += 1;
                }
            }
            c => {
                let lo = c.to_lowercase().next().unwrap_or(c);
                tokens.push(PatToken::Literal(lo));
                i += 1;
            }
        }
    }
    tokens
}

fn pat_match_tokens(tokens: &[PatToken], text: &[char], require_end: bool) -> bool {
    let mut memo = vec![vec![None; text.len() + 1]; tokens.len() + 1];
    fn go(
        ti: usize,
        si: usize,
        tokens: &[PatToken],
        text: &[char],
        require_end: bool,
        memo: &mut [Vec<Option<bool>>],
    ) -> bool {
        if let Some(cached) = memo[ti][si] {
            return cached;
        }
        let ans = if ti == tokens.len() {
            !require_end || si == text.len()
        } else {
            match &tokens[ti] {
                PatToken::AnySeq => {
                    go(ti + 1, si, tokens, text, require_end, memo)
                        || (si < text.len() && go(ti, si + 1, tokens, text, require_end, memo))
                }
                PatToken::AnyChar => {
                    si < text.len() && go(ti + 1, si + 1, tokens, text, require_end, memo)
                }
                PatToken::Literal(expected) => {
                    si < text.len()
                        && text[si] == *expected
                        && go(ti + 1, si + 1, tokens, text, require_end, memo)
                }
                PatToken::CharClass { negated, ranges } => {
                    if si >= text.len() {
                        false
                    } else {
                        let ch = text[si];
                        let in_set = ranges.iter().any(|&(lo, hi)| ch >= lo && ch <= hi);
                        let matched = if *negated { !in_set } else { in_set };
                        matched && go(ti + 1, si + 1, tokens, text, require_end, memo)
                    }
                }
            }
        };
        memo[ti][si] = Some(ans);
        ans
    }
    go(0, 0, tokens, text, require_end, &mut memo)
}

pub(crate) fn eval_patindex(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution("PATINDEX expects 2 arguments".into()));
    }
    let pattern_val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let target_val = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;

    if pattern_val.is_null() || target_val.is_null() {
        return Ok(Value::Null);
    }

    let pattern = pattern_val.to_string_value();
    let target = target_val.to_string_value();
    if pattern.is_empty() || target.is_empty() {
        return Ok(Value::Int(0));
    }

    let tokens = compile_patindex_tokens(&pattern);
    if tokens.is_empty() {
        return Ok(Value::Int(0));
    }
    let starts_with_wild = matches!(tokens.first(), Some(PatToken::AnySeq));
    let core_start = usize::from(starts_with_wild);
    let core_tokens = &tokens[core_start..];
    if core_tokens.is_empty() {
        // Pattern is just '%'
        return Ok(Value::Int(1));
    }
    let ends_with_wild = matches!(core_tokens.last(), Some(PatToken::AnySeq));
    let match_tokens = if ends_with_wild {
        &core_tokens[..core_tokens.len() - 1]
    } else {
        core_tokens
    };
    let require_end = !ends_with_wild;

    let target_lower: Vec<char> = target
        .chars()
        .map(|c| c.to_lowercase().next().unwrap_or(c))
        .collect();

    if starts_with_wild {
        for start in 0..target_lower.len() {
            if pat_match_tokens(match_tokens, &target_lower[start..], require_end) {
                return Ok(Value::Int((start + 1) as i32));
            }
        }
        Ok(Value::Int(0))
    } else if pat_match_tokens(match_tokens, &target_lower, require_end) {
        Ok(Value::Int(1))
    } else {
        Ok(Value::Int(0))
    }
}

pub(crate) fn eval_soundex(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution("SOUNDEX expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if val.is_null() {
        return Ok(Value::Null);
    }
    let s = val.to_string_value();
    Ok(Value::VarChar(soundex(&s)))
}

pub(crate) fn eval_difference(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution("DIFFERENCE expects 2 arguments".into()));
    }
    let s1 = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let s2 = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;

    if s1.is_null() || s2.is_null() {
        return Ok(Value::Null);
    }

    let snd1 = soundex(&s1.to_string_value());
    let snd2 = soundex(&s2.to_string_value());

    let mut diff = 0;
    let chars1: Vec<char> = snd1.chars().collect();
    let chars2: Vec<char> = snd2.chars().collect();

    for i in 0..4 {
        if chars1[i] == chars2[i] {
            diff += 1;
        }
    }
    Ok(Value::Int(diff))
}

fn soundex(s: &str) -> String {
    let chars: Vec<char> = s
        .to_uppercase()
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .collect();
    if chars.is_empty() {
        return "0000".to_string();
    }
    let mut result = String::with_capacity(4);
    result.push(chars[0]);

    let mut prev_code = soundex_code(chars[0]);
    for &c in &chars[1..] {
        let code = soundex_code(c);
        if code != '0' && code != prev_code {
            result.push(code);
            if result.len() == 4 {
                break;
            }
        }
        prev_code = code;
    }
    while result.len() < 4 {
        result.push('0');
    }
    result
}

fn soundex_code(c: char) -> char {
    match c {
        'B' | 'F' | 'P' | 'V' => '1',
        'C' | 'G' | 'J' | 'K' | 'Q' | 'S' | 'X' | 'Z' => '2',
        'D' | 'T' => '3',
        'L' => '4',
        'M' | 'N' => '5',
        'R' => '6',
        _ => '0',
    }
}

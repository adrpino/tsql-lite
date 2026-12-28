use crate::ast::Expr;
use crate::catalog::Catalog;
use crate::error::DbError;
use crate::storage::Storage;
use crate::types::Value;

use crate::executor::clock::Clock;
use crate::executor::context::ExecutionContext;
use crate::executor::evaluator::eval_expr;
use crate::executor::model::ContextTable;

#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_like(
    like_expr: &Expr,
    pattern: &Expr,
    escape: Option<&Expr>,
    negated: bool,
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let val = eval_expr(like_expr, row, ctx, catalog, storage, clock)?;
    let pat = eval_expr(pattern, row, ctx, catalog, storage, clock)?;

    if val.is_null() || pat.is_null() {
        return Ok(Value::Null);
    }

    let is_fixed_char = matches!(val, Value::Char(_) | Value::NChar(_));
    let raw_s = val.to_string_value();
    let trimmed_s = raw_s.trim_end_matches(' ');
    let p = pat.to_string_value();
    let esc = match escape {
        Some(e) => {
            let ev = eval_expr(e, row, ctx, catalog, storage, clock)?;
            if ev.is_null() {
                return Ok(Value::Null);
            }
            Some(ev.to_string_value())
        }
        None => None,
    };
    let col_flags = crate::executor::collation::expr_collation(like_expr)
        .or_else(|| crate::executor::collation::expr_collation(pattern))
        .unwrap_or_default();
    let matched = like_match(trimmed_s, &p, esc.as_deref(), col_flags)
        || (is_fixed_char
            && trimmed_s.len() != raw_s.len()
            && like_match(&raw_s, &p, esc.as_deref(), col_flags));
    Ok(Value::Bit(if negated { !matched } else { matched }))
}

#[derive(Debug, Clone)]
enum LikeToken {
    AnySeq,
    AnyChar,
    Literal(char),
    CharClass {
        negated: bool,
        singles: Vec<char>,
        ranges: Vec<(char, char)>,
    },
}

fn like_token_matches_char(tok: &LikeToken, ch: char) -> bool {
    match tok {
        LikeToken::AnyChar => true,
        LikeToken::Literal(c) => *c == ch,
        LikeToken::CharClass {
            negated,
            singles,
            ranges,
        } => {
            let hit = singles.contains(&ch) || ranges.iter().any(|&(lo, hi)| ch >= lo && ch <= hi);
            if *negated {
                !hit
            } else {
                hit
            }
        }
        LikeToken::AnySeq => false,
    }
}

pub(crate) fn like_match_default(s: &str, pattern: &str) -> bool {
    like_match(
        s,
        pattern,
        None,
        crate::executor::collation::CollationFlags::default(),
    )
}

/// Zero-allocation O(N) ASCII `LIKE` matcher for patterns without `ESCAPE` or `[...]` classes.
///
/// Semantically identical to `like_match_dp` for all ASCII `(s, pattern)` because Latin accent
/// stripping and combining-diacritic filtering are identity transforms on ASCII bytes.
#[inline]
fn like_match_ascii(s: &[u8], p: &[u8], case_sensitive: bool) -> bool {
    let (mut si, mut pi) = (0usize, 0usize);
    let mut star_p: Option<usize> = None;
    let mut star_s: usize = 0;

    while si < s.len() {
        if pi < p.len() && p[pi] == b'%' {
            star_p = Some(pi);
            pi += 1;
            star_s = si;
        } else if pi < p.len()
            && (p[pi] == b'_'
                || if case_sensitive {
                    s[si] == p[pi]
                } else {
                    s[si].eq_ignore_ascii_case(&p[pi])
                })
        {
            si += 1;
            pi += 1;
        } else if let Some(sp) = star_p {
            star_s += 1;
            si = star_s;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'%' {
        pi += 1;
    }
    pi == p.len()
}

fn like_match(
    s: &str,
    pattern: &str,
    escape: Option<&str>,
    flags: crate::executor::collation::CollationFlags,
) -> bool {
    if escape.is_none()
        && s.is_ascii()
        && pattern.is_ascii()
        && !pattern.as_bytes().contains(&b'[')
    {
        return like_match_ascii(s.as_bytes(), pattern.as_bytes(), flags.case_sensitive);
    }
    like_match_dp(s, pattern, escape, flags)
}

fn like_match_dp(
    s: &str,
    pattern: &str,
    escape: Option<&str>,
    flags: crate::executor::collation::CollationFlags,
) -> bool {
    let s: Vec<char> = crate::executor::collation::fold_str(s, flags, false)
        .chars()
        .collect();
    let p_raw: Vec<char> = crate::executor::collation::fold_str(pattern, flags, false)
        .chars()
        .collect();
    let esc_char = escape.and_then(|e| crate::executor::collation::fold_str(e, flags, false).chars().next());

    let mut tokens: Vec<LikeToken> = Vec::with_capacity(p_raw.len());
    let mut i = 0;
    while i < p_raw.len() {
        if let Some(ec) = esc_char {
            if p_raw[i] == ec && i + 1 < p_raw.len() {
                tokens.push(LikeToken::Literal(p_raw[i + 1]));
                i += 2;
                continue;
            }
        }
        match p_raw[i] {
            '%' => {
                tokens.push(LikeToken::AnySeq);
                i += 1;
            }
            '_' => {
                tokens.push(LikeToken::AnyChar);
                i += 1;
            }
            '[' => {
                // T-SQL LIKE character class: `[abc]`, `[a-z]`, `[^abc]`, `[%]`, `[_]`, `[[]`
                let mut j = i + 1;
                let mut negated = false;
                if j < p_raw.len() && p_raw[j] == '^' {
                    negated = true;
                    j += 1;
                }
                let mut singles = Vec::new();
                let mut ranges = Vec::new();
                let mut closed = false;
                while j < p_raw.len() {
                    if p_raw[j] == ']' {
                        closed = true;
                        j += 1;
                        break;
                    }
                    if j + 2 < p_raw.len() && p_raw[j + 1] == '-' && p_raw[j + 2] != ']' {
                        ranges.push((p_raw[j], p_raw[j + 2]));
                        j += 3;
                    } else {
                        singles.push(p_raw[j]);
                        j += 1;
                    }
                }
                if closed {
                    tokens.push(LikeToken::CharClass {
                        negated,
                        singles,
                        ranges,
                    });
                    i = j;
                } else {
                    tokens.push(LikeToken::Literal('['));
                    i += 1;
                }
            }
            c => {
                tokens.push(LikeToken::Literal(c));
                i += 1;
            }
        }
    }

    let pn = tokens.len();

    let mut dp = vec![false; pn + 1];
    dp[0] = true;
    for j in 0..pn {
        if matches!(tokens[j], LikeToken::AnySeq) {
            dp[j + 1] = dp[j];
        } else {
            break;
        }
    }

    for &ch in &s {
        let mut prev = dp[0];
        dp[0] = false;
        for j in 0..pn {
            let tmp = dp[j + 1];
            dp[j + 1] = if matches!(tokens[j], LikeToken::AnySeq) {
                tmp || dp[j]
            } else if like_token_matches_char(&tokens[j], ch) {
                prev
            } else {
                false
            };
            prev = tmp;
        }
    }

    dp[pn]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::collation::CollationFlags;

    #[test]
    fn test_like_match_ascii_matches_dp_oracle_exhaustively() {
        // Hand-picked edge shapes + deterministic pseudo-random differential fuzz (8,000 cases)
        let edge_cases = [
            ("", ""),
            ("", "%"),
            ("", "%%"),
            ("", "_"),
            ("abc", "abc"),
            ("AbC", "aBc"),
            ("abc", "%"),
            ("abc", "a%c"),
            ("abc", "a%d"),
            ("aaaaaaab", "%a%a%a%b"),
            ("aaaaaaac", "%a%a%a%b"),
            ("foo_bar", "foo_bar"),
            ("fooXbar", "foo_bar"),
            ("Café", "caf%"),
            ("abc", "[a-c]%"),
        ];
        for (s, p) in edge_cases {
            for cs in [false, true] {
                for as_flag in [false, true] {
                    let flags = CollationFlags {
                        case_sensitive: cs,
                        accent_sensitive: as_flag,
                        binary: false,
                        phonebook: false,
                        turkish: false,
                    };
                    assert_eq!(
                        like_match(s, p, None, flags),
                        like_match_dp(s, p, None, flags),
                        "mismatch for s={s:?} p={p:?} flags={flags:?}"
                    );
                }
            }
        }

        // LCG fuzz over small alphabet {'a', 'A', 'b', 'B', '%', '_'} so backtracking & collisions trigger heavily
        let mut seed: u64 = 0x5EED_CAFE_1234_5678;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 32) as u32
        };
        let s_alpha = *b"aAbBc";
        let p_alpha = *b"aAb%_";
        let mut s_buf = String::new();
        let mut p_buf = String::new();
        for _ in 0..4000 {
            s_buf.clear();
            p_buf.clear();
            let slen = (next_u32() % 12) as usize;
            let plen = (next_u32() % 10) as usize;
            for _ in 0..slen {
                s_buf.push(s_alpha[(next_u32() as usize) % s_alpha.len()] as char);
            }
            for _ in 0..plen {
                p_buf.push(p_alpha[(next_u32() as usize) % p_alpha.len()] as char);
            }
            for cs in [false, true] {
                let flags = CollationFlags {
                    case_sensitive: cs,
                    accent_sensitive: true,
                    binary: false,
                    phonebook: false,
                    turkish: false,
                };
                assert_eq!(
                    like_match(&s_buf, &p_buf, None, flags),
                    like_match_dp(&s_buf, &p_buf, None, flags),
                    "fuzz mismatch for s={s_buf:?} p={p_buf:?} cs={cs}"
                );
            }
        }
    }
}

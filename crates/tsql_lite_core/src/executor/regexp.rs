//! Pure-Rust linear-time Thompson NFA / PikeVM regex engine for SQL Server 2025
//! `REGEXP_LIKE`, `REGEXP_REPLACE`, `REGEXP_SUBSTR`, `REGEXP_INSTR`, and `REGEXP_COUNT`.
//!
//! Zero external regex dependencies; immune to catastrophic backtracking (`O(N * M)`).

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock, Mutex};

use crate::error::DbError;
use crate::types::Value;

const MAX_CACHED_REGEXES: usize = 128;

struct RegexCache {
    map: HashMap<(String, String), Arc<CompiledRegex>>,
    order: VecDeque<(String, String)>,
}

impl RegexCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn get_or_compile(
        &mut self,
        pattern: &str,
        flags: Option<&str>,
    ) -> Result<Arc<CompiledRegex>, DbError> {
        let key = (pattern.to_string(), flags.unwrap_or("").to_string());
        if let Some(hit) = self.map.get(&key) {
            return Ok(Arc::clone(hit));
        }
        let compiled = Arc::new(CompiledRegex::compile(pattern, flags)?);
        if self.map.len() >= MAX_CACHED_REGEXES {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, Arc::clone(&compiled));
        Ok(compiled)
    }
}

static REGEX_CACHE: LazyLock<Mutex<RegexCache>> = LazyLock::new(|| Mutex::new(RegexCache::new()));

fn get_compiled_regex(pattern: &str, flags: Option<&str>) -> Result<Arc<CompiledRegex>, DbError> {
    let mut cache = REGEX_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.get_or_compile(pattern, flags)
}

// ============================================================================
// Public SQL built-in functions
// ============================================================================

pub fn regexp_like(s: &str, pattern: &str, flags: Option<&str>) -> Result<Value, DbError> {
    let re = get_compiled_regex(pattern, flags)?;
    Ok(Value::Bit(re.is_match(s)))
}

pub fn eval_regexp_like(
    args: &[crate::ast::Expr],
    row: &[crate::executor::model::ContextTable],
    ctx: &mut crate::executor::context::ExecutionContext,
    catalog: &dyn crate::catalog::Catalog,
    storage: &dyn crate::storage::Storage,
    clock: &dyn crate::executor::clock::Clock,
) -> Result<Value, DbError> {
    if args.len() < 2 || args.len() > 3 {
        return Err(DbError::Execution(
            "REGEXP_LIKE expects 2 or 3 arguments".into(),
        ));
    }
    let s_val = crate::executor::evaluator::eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let pattern_val =
        crate::executor::evaluator::eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if s_val.is_null() || pattern_val.is_null() {
        return Ok(Value::Null);
    }
    let s = s_val.to_string_value();
    let pattern = pattern_val.to_string_value();
    let flags = if args.len() == 3 {
        let f_val =
            crate::executor::evaluator::eval_expr(&args[2], row, ctx, catalog, storage, clock)?;
        if f_val.is_null() {
            return Ok(Value::Null);
        }
        Some(f_val.to_string_value())
    } else {
        None
    };
    regexp_like(&s, &pattern, flags.as_deref())
}

pub fn regexp_replace(
    s: &str,
    pattern: &str,
    replacement: &str,
    flags: Option<&str>,
) -> Result<Value, DbError> {
    let re = get_compiled_regex(pattern, flags)?;
    Ok(Value::NVarChar(re.replace_all(s, replacement)))
}

pub fn eval_regexp_replace(
    args: &[crate::ast::Expr],
    row: &[crate::executor::model::ContextTable],
    ctx: &mut crate::executor::context::ExecutionContext,
    catalog: &dyn crate::catalog::Catalog,
    storage: &dyn crate::storage::Storage,
    clock: &dyn crate::executor::clock::Clock,
) -> Result<Value, DbError> {
    if args.len() < 3 || args.len() > 4 {
        return Err(DbError::Execution(
            "REGEXP_REPLACE expects 3 or 4 arguments".into(),
        ));
    }
    let s_val = crate::executor::evaluator::eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let pattern_val =
        crate::executor::evaluator::eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    let replacement_val =
        crate::executor::evaluator::eval_expr(&args[2], row, ctx, catalog, storage, clock)?;
    if s_val.is_null() || pattern_val.is_null() || replacement_val.is_null() {
        return Ok(Value::Null);
    }
    let s = s_val.to_string_value();
    let pattern = pattern_val.to_string_value();
    let replacement = replacement_val.to_string_value();
    let flags = if args.len() == 4 {
        let f_val =
            crate::executor::evaluator::eval_expr(&args[3], row, ctx, catalog, storage, clock)?;
        if f_val.is_null() {
            return Ok(Value::Null);
        }
        Some(f_val.to_string_value())
    } else {
        None
    };
    regexp_replace(&s, &pattern, &replacement, flags.as_deref())
}

pub fn regexp_substr(
    s: &str,
    pattern: &str,
    pos: usize,
    occurrence: usize,
    flags: Option<&str>,
) -> Result<Value, DbError> {
    let re = get_compiled_regex(pattern, flags)?;
    let start_char = pos.saturating_sub(1);
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    if start_char >= chars.len() {
        return Ok(Value::Null);
    }
    let start_byte = chars[start_char].0;
    let substr = &s[start_byte..];
    let matches = re.find_all(substr);

    if occurrence == 0 {
        return match matches.first() {
            Some(m) => Ok(Value::NVarChar(substr[m.start..m.end].to_string())),
            None => Ok(Value::Null),
        };
    }
    match matches.get(occurrence - 1) {
        Some(m) => Ok(Value::NVarChar(substr[m.start..m.end].to_string())),
        None => Ok(Value::Null),
    }
}

pub fn eval_regexp_substr(
    args: &[crate::ast::Expr],
    row: &[crate::executor::model::ContextTable],
    ctx: &mut crate::executor::context::ExecutionContext,
    catalog: &dyn crate::catalog::Catalog,
    storage: &dyn crate::storage::Storage,
    clock: &dyn crate::executor::clock::Clock,
) -> Result<Value, DbError> {
    if args.len() < 2 || args.len() > 5 {
        return Err(DbError::Execution(
            "REGEXP_SUBSTR expects 2 to 5 arguments".into(),
        ));
    }
    let s_val = crate::executor::evaluator::eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let pattern_val =
        crate::executor::evaluator::eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if s_val.is_null() || pattern_val.is_null() {
        return Ok(Value::Null);
    }
    let s = s_val.to_string_value();
    let pattern = pattern_val.to_string_value();
    let pos = if args.len() >= 3 {
        crate::executor::evaluator::eval_expr(&args[2], row, ctx, catalog, storage, clock)?
            .to_integer_i64()
            .unwrap_or(1)
            .max(1) as usize
    } else {
        1
    };
    let occurrence = if args.len() >= 4 {
        crate::executor::evaluator::eval_expr(&args[3], row, ctx, catalog, storage, clock)?
            .to_integer_i64()
            .unwrap_or(1)
            .max(0) as usize
    } else {
        1
    };
    let flags = if args.len() == 5 {
        Some(
            crate::executor::evaluator::eval_expr(&args[4], row, ctx, catalog, storage, clock)?
                .to_string_value(),
        )
    } else {
        None
    };
    regexp_substr(&s, &pattern, pos, occurrence, flags.as_deref())
}

pub fn regexp_instr(
    s: &str,
    pattern: &str,
    pos: usize,
    occurrence: usize,
    return_opt: usize,
    flags: Option<&str>,
) -> Result<Value, DbError> {
    let re = get_compiled_regex(pattern, flags)?;
    let start_char = pos.saturating_sub(1);
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    if start_char >= chars.len() {
        return Ok(Value::Int(0));
    }
    let start_byte = chars[start_char].0;
    let substr = &s[start_byte..];
    let matches = re.find_all(substr);

    let chosen = if occurrence == 0 {
        matches.first()
    } else {
        matches.get(occurrence - 1)
    };
    let Some(m) = chosen else {
        return Ok(Value::Int(0));
    };
    let char_offset = if return_opt == 0 {
        substr[..m.start].chars().count()
    } else {
        substr[..m.end].chars().count()
    };
    Ok(Value::Int((start_char + char_offset + 1) as i32))
}

pub fn eval_regexp_instr(
    args: &[crate::ast::Expr],
    row: &[crate::executor::model::ContextTable],
    ctx: &mut crate::executor::context::ExecutionContext,
    catalog: &dyn crate::catalog::Catalog,
    storage: &dyn crate::storage::Storage,
    clock: &dyn crate::executor::clock::Clock,
) -> Result<Value, DbError> {
    if args.len() < 2 || args.len() > 6 {
        return Err(DbError::Execution(
            "REGEXP_INSTR expects 2 to 6 arguments".into(),
        ));
    }
    let s_val = crate::executor::evaluator::eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let pattern_val =
        crate::executor::evaluator::eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if s_val.is_null() || pattern_val.is_null() {
        return Ok(Value::Null);
    }
    let s = s_val.to_string_value();
    let pattern = pattern_val.to_string_value();
    let pos = if args.len() >= 3 {
        crate::executor::evaluator::eval_expr(&args[2], row, ctx, catalog, storage, clock)?
            .to_integer_i64()
            .unwrap_or(1)
            .max(1) as usize
    } else {
        1
    };
    let occurrence = if args.len() >= 4 {
        crate::executor::evaluator::eval_expr(&args[3], row, ctx, catalog, storage, clock)?
            .to_integer_i64()
            .unwrap_or(1)
            .max(0) as usize
    } else {
        1
    };
    let return_opt = if args.len() >= 5 {
        crate::executor::evaluator::eval_expr(&args[4], row, ctx, catalog, storage, clock)?
            .to_integer_i64()
            .unwrap_or(0)
            .max(0) as usize
    } else {
        0
    };
    let flags = if args.len() == 6 {
        Some(
            crate::executor::evaluator::eval_expr(&args[5], row, ctx, catalog, storage, clock)?
                .to_string_value(),
        )
    } else {
        None
    };
    regexp_instr(&s, &pattern, pos, occurrence, return_opt, flags.as_deref())
}

pub fn regexp_count(
    s: &str,
    pattern: &str,
    pos: usize,
    flags: Option<&str>,
) -> Result<Value, DbError> {
    let re = get_compiled_regex(pattern, flags)?;
    let start_char = pos.saturating_sub(1);
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    if start_char >= chars.len() {
        return Ok(Value::Int(0));
    }
    let start_byte = chars[start_char].0;
    let count = re.find_all(&s[start_byte..]).len();
    Ok(Value::Int(count as i32))
}

pub fn eval_regexp_count(
    args: &[crate::ast::Expr],
    row: &[crate::executor::model::ContextTable],
    ctx: &mut crate::executor::context::ExecutionContext,
    catalog: &dyn crate::catalog::Catalog,
    storage: &dyn crate::storage::Storage,
    clock: &dyn crate::executor::clock::Clock,
) -> Result<Value, DbError> {
    if args.len() < 2 || args.len() > 4 {
        return Err(DbError::Execution(
            "REGEXP_COUNT expects 2 to 4 arguments".into(),
        ));
    }
    let s_val = crate::executor::evaluator::eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let pattern_val =
        crate::executor::evaluator::eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if s_val.is_null() || pattern_val.is_null() {
        return Ok(Value::Null);
    }
    let s = s_val.to_string_value();
    let pattern = pattern_val.to_string_value();
    let pos = if args.len() >= 3 {
        crate::executor::evaluator::eval_expr(&args[2], row, ctx, catalog, storage, clock)?
            .to_integer_i64()
            .unwrap_or(1)
            .max(1) as usize
    } else {
        1
    };
    let flags = if args.len() == 4 {
        Some(
            crate::executor::evaluator::eval_expr(&args[3], row, ctx, catalog, storage, clock)?
                .to_string_value(),
        )
    } else {
        None
    };
    regexp_count(&s, &pattern, pos, flags.as_deref())
}

// ============================================================================
// Pure-Rust Thompson NFA / PikeVM regex engine
// ============================================================================

const MAX_REPEAT_BOUND: usize = 1024;
const MAX_NFA_INSTS: usize = 16_384;

#[derive(Debug, Clone, Copy, Default)]
struct Flags {
    ci: bool,        // i: case-insensitive
    multiline: bool, // m: ^ and $ match line boundaries
    dot_all: bool,   // s: . matches \n
    extended: bool,  // x: ignore unescaped whitespace and # comments
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnchorKind {
    StartText,
    EndText,
    StartLine,
    EndLine,
    WordBoundary,
    NotWordBoundary,
}

#[derive(Debug, Clone)]
enum ClassItem {
    Single(char),
    Range(char, char),
    Digit,
    NotDigit,
    Word,
    NotWord,
    Space,
    NotSpace,
}

#[derive(Debug, Clone)]
struct CharClass {
    negated: bool,
    ci: bool,
    items: Vec<ClassItem>,
}

impl CharClass {
    fn matches(&self, ch: char) -> bool {
        let hit = self.items.iter().any(|item| match *item {
            ClassItem::Single(c) => chars_eq(ch, c, self.ci),
            ClassItem::Range(lo, hi) => char_in_range(ch, lo, hi, self.ci),
            ClassItem::Digit => ch.is_ascii_digit(),
            ClassItem::NotDigit => !ch.is_ascii_digit(),
            ClassItem::Word => is_word_char(ch),
            ClassItem::NotWord => !is_word_char(ch),
            ClassItem::Space => ch.is_whitespace(),
            ClassItem::NotSpace => !ch.is_whitespace(),
        });
        if self.negated {
            !hit
        } else {
            hit
        }
    }
}

#[derive(Debug, Clone)]
enum Ast {
    Empty,
    Char { ch: char, ci: bool },
    Any { dot_all: bool },
    Class(CharClass),
    Anchor(AnchorKind),
    Concat(Vec<Ast>),
    Alt(Vec<Ast>),
    Repeat {
        inner: Box<Ast>,
        min: usize,
        max: Option<usize>,
        greedy: bool,
    },
    Capture {
        group: usize,
        inner: Box<Ast>,
    },
}

#[derive(Debug, Clone)]
enum Inst {
    Char(char, bool),
    Any(bool),
    Class(CharClass),
    Anchor(AnchorKind),
    Split(usize, usize),
    Jump(usize),
    Save(usize),
    Match,
}

#[derive(Debug, Clone)]
struct MatchSpan {
    start: usize,
    end: usize,
    captures: Vec<Option<(usize, usize)>>,
}

#[derive(Debug, Clone)]
struct CompiledRegex {
    insts: Vec<Inst>,
    num_groups: usize,
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn chars_eq(a: char, b: char, ci: bool) -> bool {
    if a == b {
        return true;
    }
    if !ci {
        return false;
    }
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(&b);
    }
    a.to_lowercase().eq(b.to_lowercase())
}

fn char_in_range(ch: char, lo: char, hi: char, ci: bool) -> bool {
    if ch >= lo && ch <= hi {
        return true;
    }
    if !ci {
        return false;
    }
    if ch.is_ascii() && lo.is_ascii() && hi.is_ascii() {
        let cl = ch.to_ascii_lowercase();
        let cu = ch.to_ascii_uppercase();
        (cl >= lo && cl <= hi) || (cu >= lo && cu <= hi)
    } else {
        let lo_l = lo.to_lowercase().next().unwrap_or(lo);
        let hi_l = hi.to_lowercase().next().unwrap_or(hi);
        let ch_l = ch.to_lowercase().next().unwrap_or(ch);
        ch_l >= lo_l && ch_l <= hi_l
    }
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
    flags: Flags,
    next_group: usize,
}

impl Parser {
    fn new(pattern: &str, flags: Flags) -> Self {
        Self {
            chars: pattern.chars().collect(),
            pos: 0,
            flags,
            next_group: 1,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.chars.get(self.pos).copied()?;
        self.pos += 1;
        Some(ch)
    }

    fn skip_extended_ws(&mut self) {
        if !self.flags.extended {
            return;
        }
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    self.pos += 1;
                }
                Some('#') => {
                    while let Some(c) = self.bump() {
                        if c == '\n' {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
    }

    fn parse_all(&mut self) -> Result<Ast, DbError> {
        let ast = self.parse_alt()?;
        self.skip_extended_ws();
        if let Some(ch) = self.peek() {
            return Err(DbError::Execution(format!(
                "Invalid regex pattern: unexpected '{ch}' at position {}",
                self.pos
            )));
        }
        Ok(ast)
    }

    fn parse_alt(&mut self) -> Result<Ast, DbError> {
        let mut branches = vec![self.parse_concat()?];
        while {
            self.skip_extended_ws();
            self.peek() == Some('|')
        } {
            self.pos += 1;
            branches.push(self.parse_concat()?);
        }
        if branches.len() == 1 {
            Ok(branches.pop().unwrap())
        } else {
            Ok(Ast::Alt(branches))
        }
    }

    fn parse_concat(&mut self) -> Result<Ast, DbError> {
        let mut items = Vec::new();
        loop {
            self.skip_extended_ws();
            match self.peek() {
                None | Some('|') | Some(')') => break,
                _ => {
                    let atom = self.parse_quantified()?;
                    if !matches!(atom, Ast::Empty) {
                        items.push(atom);
                    }
                }
            }
        }
        match items.len() {
            0 => Ok(Ast::Empty),
            1 => Ok(items.pop().unwrap()),
            _ => Ok(Ast::Concat(items)),
        }
    }

    fn parse_quantified(&mut self) -> Result<Ast, DbError> {
        let mut atom = self.parse_atom()?;
        loop {
            self.skip_extended_ws();
            let (min, max) = match self.peek() {
                Some('*') => {
                    self.pos += 1;
                    (0, None)
                }
                Some('+') => {
                    self.pos += 1;
                    (1, None)
                }
                Some('?') => {
                    self.pos += 1;
                    (0, Some(1))
                }
                Some('{') => {
                    if let Some(bounds) = self.try_parse_brace_quantifier()? {
                        bounds
                    } else {
                        break;
                    }
                }
                _ => break,
            };
            if matches!(atom, Ast::Empty | Ast::Anchor(_)) {
                return Err(DbError::Execution(
                    "Invalid regex pattern: quantifier applied to unquantifiable atom".into(),
                ));
            }
            let greedy = if self.peek() == Some('?') {
                self.pos += 1;
                false
            } else {
                true
            };
            atom = Ast::Repeat {
                inner: Box::new(atom),
                min,
                max,
                greedy,
            };
        }
        Ok(atom)
    }

    fn try_parse_brace_quantifier(&mut self) -> Result<Option<(usize, Option<usize>)>, DbError> {
        let save = self.pos;
        self.pos += 1; // consume '{'
        let min_start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.pos == min_start {
            self.pos = save;
            return Ok(None);
        }
        let min: usize = self.chars[min_start..self.pos]
            .iter()
            .collect::<String>()
            .parse()
            .map_err(|_| DbError::Execution("Invalid regex pattern: quantifier overflow".into()))?;
        let max = match self.peek() {
            Some('}') => {
                self.pos += 1;
                Some(min)
            }
            Some(',') => {
                self.pos += 1;
                if self.peek() == Some('}') {
                    self.pos += 1;
                    None
                } else {
                    let max_start = self.pos;
                    while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                        self.pos += 1;
                    }
                    if self.pos == max_start || self.peek() != Some('}') {
                        self.pos = save;
                        return Ok(None);
                    }
                    let m: usize = self.chars[max_start..self.pos]
                        .iter()
                        .collect::<String>()
                        .parse()
                        .map_err(|_| {
                            DbError::Execution("Invalid regex pattern: quantifier overflow".into())
                        })?;
                    self.pos += 1; // consume '}'
                    if m < min {
                        return Err(DbError::Execution(
                            "Invalid regex pattern: quantifier max < min".into(),
                        ));
                    }
                    Some(m)
                }
            }
            _ => {
                self.pos = save;
                return Ok(None);
            }
        };
        if min > MAX_REPEAT_BOUND || max.is_some_and(|m| m > MAX_REPEAT_BOUND) {
            return Err(DbError::Execution(format!(
                "Invalid regex pattern: quantifier exceeds limit {MAX_REPEAT_BOUND}"
            )));
        }
        Ok(Some((min, max)))
    }

    fn parse_atom(&mut self) -> Result<Ast, DbError> {
        self.skip_extended_ws();
        let Some(ch) = self.bump() else {
            return Ok(Ast::Empty);
        };
        match ch {
            '.' => Ok(Ast::Any {
                dot_all: self.flags.dot_all,
            }),
            '^' => Ok(Ast::Anchor(if self.flags.multiline {
                AnchorKind::StartLine
            } else {
                AnchorKind::StartText
            })),
            '$' => Ok(Ast::Anchor(if self.flags.multiline {
                AnchorKind::EndLine
            } else {
                AnchorKind::EndText
            })),
            '[' => self.parse_class(),
            '(' => self.parse_group(),
            '\\' => self.parse_escape_atom(),
            '*' | '+' | '?' => Err(DbError::Execution(format!(
                "Invalid regex pattern: unescaped quantifier '{ch}'"
            ))),
            other => Ok(Ast::Char {
                ch: other,
                ci: self.flags.ci,
            }),
        }
    }

    fn parse_group(&mut self) -> Result<Ast, DbError> {
        let saved_flags = self.flags;
        if self.peek() == Some('?') {
            self.pos += 1;
            if self.peek() == Some(':') {
                self.pos += 1;
                let inner = self.parse_alt()?;
                if self.bump() != Some(')') {
                    return Err(DbError::Execution(
                        "Invalid regex pattern: unclosed group".into(),
                    ));
                }
                self.flags = saved_flags;
                return Ok(inner);
            }
            // Inline flags: `(?i)`, `(?-i)`, `(?im:...)`
            let mut new_flags = self.flags;
            let mut neg = false;
            loop {
                match self.peek() {
                    Some('-') => {
                        neg = true;
                        self.pos += 1;
                    }
                    Some('i') => {
                        new_flags.ci = !neg;
                        self.pos += 1;
                    }
                    Some('m') => {
                        new_flags.multiline = !neg;
                        self.pos += 1;
                    }
                    Some('s') => {
                        new_flags.dot_all = !neg;
                        self.pos += 1;
                    }
                    Some('x') => {
                        new_flags.extended = !neg;
                        self.pos += 1;
                    }
                    Some(')') => {
                        self.pos += 1;
                        self.flags = new_flags;
                        return Ok(Ast::Empty);
                    }
                    Some(':') => {
                        self.pos += 1;
                        self.flags = new_flags;
                        let inner = self.parse_alt()?;
                        if self.bump() != Some(')') {
                            return Err(DbError::Execution(
                                "Invalid regex pattern: unclosed flag group".into(),
                            ));
                        }
                        self.flags = saved_flags;
                        return Ok(inner);
                    }
                    other => {
                        return Err(DbError::Execution(format!(
                            "Invalid regex pattern: unsupported group modifier '{:?}'",
                            other
                        )));
                    }
                }
            }
        }
        let group = self.next_group;
        self.next_group += 1;
        let inner = self.parse_alt()?;
        if self.bump() != Some(')') {
            return Err(DbError::Execution(
                "Invalid regex pattern: unclosed capture group".into(),
            ));
        }
        self.flags = saved_flags;
        Ok(Ast::Capture {
            group,
            inner: Box::new(inner),
        })
    }

    fn parse_escape_atom(&mut self) -> Result<Ast, DbError> {
        let Some(esc) = self.bump() else {
            return Err(DbError::Execution(
                "Invalid regex pattern: trailing backslash".into(),
            ));
        };
        let make_single = |item: ClassItem, ci: bool| {
            Ast::Class(CharClass {
                negated: false,
                ci,
                items: vec![item],
            })
        };
        match esc {
            'd' => Ok(make_single(ClassItem::Digit, false)),
            'D' => Ok(make_single(ClassItem::NotDigit, false)),
            'w' => Ok(make_single(ClassItem::Word, false)),
            'W' => Ok(make_single(ClassItem::NotWord, false)),
            's' => Ok(make_single(ClassItem::Space, false)),
            'S' => Ok(make_single(ClassItem::NotSpace, false)),
            'b' => Ok(Ast::Anchor(AnchorKind::WordBoundary)),
            'B' => Ok(Ast::Anchor(AnchorKind::NotWordBoundary)),
            'A' => Ok(Ast::Anchor(AnchorKind::StartText)),
            'z' | 'Z' => Ok(Ast::Anchor(AnchorKind::EndText)),
            'n' => Ok(Ast::Char {
                ch: '\n',
                ci: false,
            }),
            'r' => Ok(Ast::Char {
                ch: '\r',
                ci: false,
            }),
            't' => Ok(Ast::Char {
                ch: '\t',
                ci: false,
            }),
            'x' => {
                let ch = self.parse_hex_escape(2)?;
                Ok(Ast::Char {
                    ch,
                    ci: self.flags.ci,
                })
            }
            'u' => {
                let ch = self.parse_hex_escape(4)?;
                Ok(Ast::Char {
                    ch,
                    ci: self.flags.ci,
                })
            }
            other => Ok(Ast::Char {
                ch: other,
                ci: self.flags.ci,
            }),
        }
    }

    fn parse_hex_escape(&mut self, digits: usize) -> Result<char, DbError> {
        if self.pos + digits > self.chars.len() {
            return Err(DbError::Execution(
                "Invalid regex pattern: truncated hex escape".into(),
            ));
        }
        let hex: String = self.chars[self.pos..self.pos + digits].iter().collect();
        self.pos += digits;
        let code = u32::from_str_radix(&hex, 16).map_err(|_| {
            DbError::Execution(format!("Invalid regex pattern: invalid hex escape '{hex}'"))
        })?;
        char::from_u32(code).ok_or_else(|| {
            DbError::Execution(format!(
                "Invalid regex pattern: invalid unicode scalar U+{code:04X}"
            ))
        })
    }

    fn parse_class(&mut self) -> Result<Ast, DbError> {
        let negated = if self.peek() == Some('^') {
            self.pos += 1;
            true
        } else {
            false
        };
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let Some(ch) = self.bump() else {
                return Err(DbError::Execution(
                    "Invalid regex pattern: unclosed character class".into(),
                ));
            };
            if ch == ']' && !first {
                break;
            }
            first = false;
            let item = if ch == '\\' {
                self.parse_class_escape()?
            } else {
                ClassItem::Single(ch)
            };
            // Check for range `a-z`
            if let ClassItem::Single(lo) = item {
                if self.peek() == Some('-') && self.chars.get(self.pos + 1) != Some(&']') {
                    self.pos += 1; // consume '-'
                    let Some(hi_raw) = self.bump() else {
                        return Err(DbError::Execution(
                            "Invalid regex pattern: unclosed character class range".into(),
                        ));
                    };
                    let hi = if hi_raw == '\\' {
                        match self.parse_class_escape()? {
                            ClassItem::Single(c) => c,
                            _ => {
                                return Err(DbError::Execution(
                                    "Invalid regex pattern: shorthand class in range endpoint"
                                        .into(),
                                ))
                            }
                        }
                    } else {
                        hi_raw
                    };
                    if hi < lo {
                        return Err(DbError::Execution(
                            "Invalid regex pattern: character class range out of order".into(),
                        ));
                    }
                    items.push(ClassItem::Range(lo, hi));
                    continue;
                }
            }
            items.push(item);
        }
        Ok(Ast::Class(CharClass {
            negated,
            ci: self.flags.ci,
            items,
        }))
    }

    fn parse_class_escape(&mut self) -> Result<ClassItem, DbError> {
        let Some(esc) = self.bump() else {
            return Err(DbError::Execution(
                "Invalid regex pattern: trailing backslash in class".into(),
            ));
        };
        match esc {
            'd' => Ok(ClassItem::Digit),
            'D' => Ok(ClassItem::NotDigit),
            'w' => Ok(ClassItem::Word),
            'W' => Ok(ClassItem::NotWord),
            's' => Ok(ClassItem::Space),
            'S' => Ok(ClassItem::NotSpace),
            'n' => Ok(ClassItem::Single('\n')),
            'r' => Ok(ClassItem::Single('\r')),
            't' => Ok(ClassItem::Single('\t')),
            'x' => Ok(ClassItem::Single(self.parse_hex_escape(2)?)),
            'u' => Ok(ClassItem::Single(self.parse_hex_escape(4)?)),
            other => Ok(ClassItem::Single(other)),
        }
    }
}

fn compile_ast(ast: &Ast, insts: &mut Vec<Inst>) -> Result<(), DbError> {
    if insts.len() > MAX_NFA_INSTS {
        return Err(DbError::Execution(
            "Invalid regex pattern: compiled program too large".into(),
        ));
    }
    match ast {
        Ast::Empty => {}
        Ast::Char { ch, ci } => insts.push(Inst::Char(*ch, *ci)),
        Ast::Any { dot_all } => insts.push(Inst::Any(*dot_all)),
        Ast::Class(cls) => insts.push(Inst::Class(cls.clone())),
        Ast::Anchor(kind) => insts.push(Inst::Anchor(*kind)),
        Ast::Concat(parts) => {
            for p in parts {
                compile_ast(p, insts)?;
            }
        }
        Ast::Alt(branches) => {
            if branches.is_empty() {
                return Ok(());
            }
            if branches.len() == 1 {
                return compile_ast(&branches[0], insts);
            }
            // Chain binary splits: Split(branch_i, next_split) ... Jump(end)
            let mut jump_patches = Vec::with_capacity(branches.len());
            for (i, br) in branches.iter().enumerate() {
                if i + 1 < branches.len() {
                    let split_pc = insts.len();
                    insts.push(Inst::Split(split_pc + 1, 0));
                    compile_ast(br, insts)?;
                    let jmp_pc = insts.len();
                    insts.push(Inst::Jump(0));
                    jump_patches.push(jmp_pc);
                    let next_branch_pc = insts.len();
                    if let Inst::Split(_, ref mut rhs) = insts[split_pc] {
                        *rhs = next_branch_pc;
                    }
                } else {
                    compile_ast(br, insts)?;
                }
            }
            let end_pc = insts.len();
            for jpc in jump_patches {
                insts[jpc] = Inst::Jump(end_pc);
            }
        }
        Ast::Repeat {
            inner,
            min,
            max,
            greedy,
        } => {
            // Emit `min` mandatory copies
            for _ in 0..*min {
                compile_ast(inner, insts)?;
            }
            match max {
                Some(m) => {
                    // Emit `m - min` optional copies
                    for _ in *min..*m {
                        let split_pc = insts.len();
                        insts.push(Inst::Split(0, 0));
                        let body_pc = insts.len();
                        compile_ast(inner, insts)?;
                        let end_pc = insts.len();
                        insts[split_pc] = if *greedy {
                            Inst::Split(body_pc, end_pc)
                        } else {
                            Inst::Split(end_pc, body_pc)
                        };
                    }
                }
                None => {
                    // Unbounded tail: 0 or more repetitions
                    let split_pc = insts.len();
                    insts.push(Inst::Split(0, 0));
                    let body_pc = insts.len();
                    compile_ast(inner, insts)?;
                    insts.push(Inst::Jump(split_pc));
                    let end_pc = insts.len();
                    insts[split_pc] = if *greedy {
                        Inst::Split(body_pc, end_pc)
                    } else {
                        Inst::Split(end_pc, body_pc)
                    };
                }
            }
        }
        Ast::Capture { group, inner } => {
            insts.push(Inst::Save(group * 2));
            compile_ast(inner, insts)?;
            insts.push(Inst::Save(group * 2 + 1));
        }
    }
    Ok(())
}

impl CompiledRegex {
    fn compile(pattern: &str, flag_str: Option<&str>) -> Result<Self, DbError> {
        let mut flags = Flags::default();
        if let Some(f) = flag_str {
            for ch in f.chars() {
                match ch {
                    'i' => flags.ci = true,
                    'c' => flags.ci = false,
                    'm' => flags.multiline = true,
                    's' => flags.dot_all = true,
                    'x' => flags.extended = true,
                    _ => {}
                }
            }
        }
        let mut parser = Parser::new(pattern, flags);
        let ast = parser.parse_all()?;
        let num_groups = parser.next_group;

        let mut insts = Vec::new();
        insts.push(Inst::Save(0));
        compile_ast(&ast, &mut insts)?;
        insts.push(Inst::Save(1));
        insts.push(Inst::Match);

        Ok(Self { insts, num_groups })
    }

    fn is_match(&self, text: &str) -> bool {
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        self.find_from(text, &chars, 0).is_some()
    }

    fn find_all(&self, text: &str) -> Vec<MatchSpan> {
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        let mut out = Vec::new();
        let mut search_idx = 0usize;
        while search_idx <= chars.len() {
            let Some(m) = self.find_from(text, &chars, search_idx) else {
                break;
            };
            let end_char_idx = if m.end == text.len() {
                chars.len()
            } else {
                chars
                    .binary_search_by_key(&m.end, |&(b, _)| b)
                    .unwrap_or(chars.len())
            };
            let empty = m.start == m.end;
            out.push(m);
            if empty {
                search_idx = end_char_idx + 1;
            } else {
                search_idx = end_char_idx;
            }
        }
        out
    }

    fn replace_all(&self, text: &str, replacement: &str) -> String {
        let matches = self.find_all(text);
        if matches.is_empty() {
            return text.to_string();
        }
        let mut out = String::with_capacity(text.len());
        let mut last_end = 0usize;
        for m in matches {
            out.push_str(&text[last_end..m.start]);
            expand_replacement(text, &m, replacement, &mut out);
            last_end = m.end;
        }
        out.push_str(&text[last_end..]);
        out
    }

    /// Leftmost-first PikeVM match starting at or after character index `start_char_idx`.
    fn find_from(
        &self,
        text: &str,
        chars: &[(usize, char)],
        start_char_idx: usize,
    ) -> Option<MatchSpan> {
        let slots_len = self.num_groups * 2;
        let mut cur: Vec<(usize, Vec<Option<usize>>)> = Vec::new();
        let mut next: Vec<(usize, Vec<Option<usize>>)> = Vec::new();
        let mut seen = vec![0usize; self.insts.len()];
        let mut gen = 0usize;
        let mut best: Option<Vec<Option<usize>>> = None;

        for pos in start_char_idx..=chars.len() {
            let byte_pos = chars.get(pos).map(|&(b, _)| b).unwrap_or(text.len());
            // Only spawn a fresh unanchored start thread if we have not yet found a match
            // (leftmost-first: any already-found match started strictly earlier).
            if best.is_none() {
                gen += 1;
                self.add_thread(
                    &mut cur,
                    0,
                    vec![None; slots_len],
                    chars,
                    pos,
                    byte_pos,
                    &mut seen,
                    gen,
                );
            }

            if cur.is_empty() {
                if best.is_some() {
                    break;
                }
                continue;
            }

            let cur_ch = chars.get(pos).map(|&(_, c)| c);
            let next_byte_pos = chars.get(pos + 1).map(|&(b, _)| b).unwrap_or(text.len());
            next.clear();
            gen += 1;

            for (pc, slots) in cur.drain(..) {
                match &self.insts[pc] {
                    Inst::Match => {
                        // Highest-priority active thread reached Match; discard lower-priority threads
                        best = Some(slots);
                        break;
                    }
                    Inst::Char(c, ci) => {
                        if let Some(ch) = cur_ch {
                            if chars_eq(ch, *c, *ci) {
                                self.add_thread(
                                    &mut next,
                                    pc + 1,
                                    slots,
                                    chars,
                                    pos + 1,
                                    next_byte_pos,
                                    &mut seen,
                                    gen,
                                );
                            }
                        }
                    }
                    Inst::Any(dot_all) => {
                        if let Some(ch) = cur_ch {
                            if *dot_all || ch != '\n' {
                                self.add_thread(
                                    &mut next,
                                    pc + 1,
                                    slots,
                                    chars,
                                    pos + 1,
                                    next_byte_pos,
                                    &mut seen,
                                    gen,
                                );
                            }
                        }
                    }
                    Inst::Class(cls) => {
                        if let Some(ch) = cur_ch {
                            if cls.matches(ch) {
                                self.add_thread(
                                    &mut next,
                                    pc + 1,
                                    slots,
                                    chars,
                                    pos + 1,
                                    next_byte_pos,
                                    &mut seen,
                                    gen,
                                );
                            }
                        }
                    }
                    Inst::Anchor(_) | Inst::Split(_, _) | Inst::Jump(_) | Inst::Save(_) => {}
                }
            }

            std::mem::swap(&mut cur, &mut next);
            if pos == chars.len() {
                break;
            }
        }

        let slots = best?;
        let start = slots[0]?;
        let end = slots[1]?;
        let mut captures = Vec::with_capacity(self.num_groups);
        for g in 0..self.num_groups {
            match (slots[g * 2], slots[g * 2 + 1]) {
                (Some(s), Some(e)) => captures.push(Some((s, e))),
                _ => captures.push(None),
            }
        }
        Some(MatchSpan {
            start,
            end,
            captures,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn add_thread(
        &self,
        list: &mut Vec<(usize, Vec<Option<usize>>)>,
        pc: usize,
        mut slots: Vec<Option<usize>>,
        chars: &[(usize, char)],
        pos: usize,
        byte_pos: usize,
        seen: &mut [usize],
        gen: usize,
    ) {
        if seen[pc] == gen {
            return;
        }
        seen[pc] = gen;
        match &self.insts[pc] {
            Inst::Jump(target) => {
                self.add_thread(list, *target, slots, chars, pos, byte_pos, seen, gen);
            }
            Inst::Split(a, b) => {
                self.add_thread(list, *a, slots.clone(), chars, pos, byte_pos, seen, gen);
                self.add_thread(list, *b, slots, chars, pos, byte_pos, seen, gen);
            }
            Inst::Save(slot) => {
                if *slot < slots.len() {
                    slots[*slot] = Some(byte_pos);
                }
                self.add_thread(list, pc + 1, slots, chars, pos, byte_pos, seen, gen);
            }
            Inst::Anchor(kind) => {
                if anchor_matches(*kind, chars, pos) {
                    self.add_thread(list, pc + 1, slots, chars, pos, byte_pos, seen, gen);
                }
            }
            _ => list.push((pc, slots)),
        }
    }
}

fn anchor_matches(kind: AnchorKind, chars: &[(usize, char)], pos: usize) -> bool {
    let prev = pos.checked_sub(1).and_then(|i| chars.get(i).map(|&(_, c)| c));
    let cur = chars.get(pos).map(|&(_, c)| c);
    match kind {
        AnchorKind::StartText => pos == 0,
        AnchorKind::EndText => pos == chars.len(),
        AnchorKind::StartLine => pos == 0 || prev == Some('\n'),
        AnchorKind::EndLine => pos == chars.len() || cur == Some('\n'),
        AnchorKind::WordBoundary => {
            prev.is_some_and(is_word_char) != cur.is_some_and(is_word_char)
        }
        AnchorKind::NotWordBoundary => {
            prev.is_some_and(is_word_char) == cur.is_some_and(is_word_char)
        }
    }
}

fn expand_replacement(text: &str, m: &MatchSpan, replacement: &str, out: &mut String) {
    let bytes = replacement.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'$' => {
                    out.push('$');
                    i += 2;
                    continue;
                }
                b'&' => {
                    out.push_str(&text[m.start..m.end]);
                    i += 2;
                    continue;
                }
                b'{' => {
                    if let Some(rel_end) = replacement[i + 2..].find('}') {
                        let inner = &replacement[i + 2..i + 2 + rel_end];
                        if let Ok(g) = inner.parse::<usize>() {
                            if let Some(Some((s, e))) = m.captures.get(g) {
                                out.push_str(&text[*s..*e]);
                            }
                            i += 2 + rel_end + 1;
                            continue;
                        }
                    }
                }
                d if d.is_ascii_digit() => {
                    let g = (d - b'0') as usize;
                    if let Some(Some((s, e))) = m.captures.get(g) {
                        out.push_str(&text[*s..*e]);
                    }
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        let ch = replacement[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_regexp_like() {
        assert_eq!(
            regexp_like("Hello World", r"^Hello", None).unwrap(),
            Value::Bit(true)
        );
        assert_eq!(
            regexp_like("Hello World", r"^World", None).unwrap(),
            Value::Bit(false)
        );
    }

    #[test]
    fn test_regexp_like_case_insensitive() {
        assert_eq!(
            regexp_like("Hello World", r"^hello", Some("i")).unwrap(),
            Value::Bit(true)
        );
    }

    #[test]
    fn test_regexp_replace() {
        assert_eq!(
            regexp_replace("Hello World", r"World", "Rust", None).unwrap(),
            Value::NVarChar("Hello Rust".to_string())
        );
    }

    #[test]
    fn test_regexp_substr() {
        assert_eq!(
            regexp_substr("Hello 123 World", r"\d+", 1, 0, None).unwrap(),
            Value::NVarChar("123".to_string())
        );
    }

    #[test]
    fn test_regexp_count() {
        assert_eq!(
            regexp_count("aaa bbb aaa", r"aaa", 1, None).unwrap(),
            Value::Int(2)
        );
    }

    #[test]
    fn test_quantifiers_greedy_lazy_and_braces() {
        assert_eq!(
            regexp_substr("<a><b><c>", r"<.*>", 1, 1, None).unwrap(),
            Value::NVarChar("<a><b><c>".to_string())
        );
        assert_eq!(
            regexp_substr("<a><b><c>", r"<.*?>", 1, 1, None).unwrap(),
            Value::NVarChar("<a>".to_string())
        );
        assert_eq!(
            regexp_substr("<a><b><c>", r"<.*?>", 1, 2, None).unwrap(),
            Value::NVarChar("<b>".to_string())
        );
        assert_eq!(
            regexp_like("2026-04-16", r"^\d{4}-\d{2}-\d{2}$", None).unwrap(),
            Value::Bit(true)
        );
        assert_eq!(
            regexp_like("26-4-16", r"^\d{4}-\d{2}-\d{2}$", None).unwrap(),
            Value::Bit(false)
        );
        assert_eq!(
            regexp_substr("aaaa", r"a{2,3}?", 1, 1, None).unwrap(),
            Value::NVarChar("aa".to_string())
        );
    }

    #[test]
    fn test_anchors_multiline_dotall_extended_and_word_boundaries() {
        assert_eq!(
            regexp_like("foo\nbar", r"^bar$", None).unwrap(),
            Value::Bit(false)
        );
        assert_eq!(
            regexp_like("foo\nbar", r"^bar$", Some("m")).unwrap(),
            Value::Bit(true)
        );
        assert_eq!(
            regexp_like("foo\nbar", r"foo.bar", None).unwrap(),
            Value::Bit(false)
        );
        assert_eq!(
            regexp_like("foo\nbar", r"foo.bar", Some("s")).unwrap(),
            Value::Bit(true)
        );
        assert_eq!(
            regexp_like("abc123", "abc # letters\n \\d+ # digits", Some("x")).unwrap(),
            Value::Bit(true)
        );
        assert_eq!(
            regexp_count("cat catalog scatter cat", r"\bcat\b", 1, None).unwrap(),
            Value::Int(2)
        );
    }

    #[test]
    fn test_capture_groups_alternation_and_replace_expansion() {
        assert_eq!(
            regexp_replace("2026-04-16", r"(\d{4})-(\d{2})-(\d{2})", "$3/$2/$1", None).unwrap(),
            Value::NVarChar("16/04/2026".to_string())
        );
        assert_eq!(
            regexp_replace("price=42", r"\d+", "$$$&", None).unwrap(),
            Value::NVarChar("price=$42".to_string())
        );
        assert_eq!(
            regexp_count("cat dog bird cat", r"(?:cat|dog)", 1, None).unwrap(),
            Value::Int(3)
        );
    }

    #[test]
    fn test_unicode_safe_positions_and_classes() {
        assert_eq!(
            regexp_substr("café 123 🚀 456", r"\d+", 6, 1, None).unwrap(),
            Value::NVarChar("123".to_string())
        );
        assert_eq!(
            regexp_instr("café 123 🚀", r"\d+", 1, 1, 0, None).unwrap(),
            Value::Int(6)
        );
        assert_eq!(
            regexp_like("CAFÉ", r"^[a-z]+é$", Some("i")).unwrap(),
            Value::Bit(true)
        );
    }

    #[test]
    fn test_linear_time_no_catastrophic_backtracking() {
        let evil_input = format!("{}!", "a".repeat(32));
        assert_eq!(
            regexp_like(&evil_input, r"^(a+)+b$", None).unwrap(),
            Value::Bit(false)
        );
        assert_eq!(
            regexp_like(&evil_input, r"^(a|aa)+b$", None).unwrap(),
            Value::Bit(false)
        );
    }

    #[test]
    fn test_invalid_patterns_return_error() {
        assert!(regexp_like("a", "(unclosed", None).is_err());
        assert!(regexp_like("a", "[unclosed", None).is_err());
        assert!(regexp_like("a", "*leading", None).is_err());
        assert!(regexp_like("a", "a{5,2}", None).is_err());
        assert!(regexp_like("a", r"trailing\", None).is_err());
        assert!(regexp_like("a", "[z-a]", None).is_err());
        assert!(regexp_like("a", r"\xZZ", None).is_err());
        assert!(regexp_like("a", "a{2000}", None).is_err());
    }

    #[test]
    fn test_zero_length_matches_do_not_infinite_loop() {
        assert_eq!(
            regexp_count("abc", "", 1, None).unwrap(),
            Value::Int(4) // 4 boundaries around 3 chars
        );
        assert_eq!(
            regexp_replace("ab", "", "-", None).unwrap(),
            Value::NVarChar("-a-b-".to_string())
        );
        assert_eq!(
            regexp_count("aba", "z*", 1, None).unwrap(),
            Value::Int(4)
        );
    }

    #[test]
    fn test_character_class_edge_cases_and_escapes() {
        // Literal ']' at start of class and literal '-' at start/end of class
        assert_eq!(regexp_like("]", "[]a]", None).unwrap(), Value::Bit(true));
        assert_eq!(regexp_like("-", "[-a]", None).unwrap(), Value::Bit(true));
        assert_eq!(regexp_like("-", "[a-]", None).unwrap(), Value::Bit(true));
        assert_eq!(regexp_like("x", "[^0-9]", None).unwrap(), Value::Bit(true));
        assert_eq!(regexp_like("5", "[^0-9]", None).unwrap(), Value::Bit(false));
        assert_eq!(
            regexp_like("Aé", r"^\x41\u00E9$", None).unwrap(),
            Value::Bit(true)
        );
        assert_eq!(
            regexp_count("a1 _\t!", r"[\d\s_]", 1, None).unwrap(),
            Value::Int(4) // '1', ' ', '_', '\t'
        );
    }

    #[test]
    fn test_inline_scoped_flags_and_nested_groups() {
        assert_eq!(
            regexp_like("ABCdef", r"(?i:abc)def", None).unwrap(),
            Value::Bit(true)
        );
        assert_eq!(
            regexp_like("ABCDEF", r"(?i:abc)def", None).unwrap(),
            Value::Bit(false)
        );
        assert_eq!(
            regexp_like("abcDEF", r"(?i)abc(?-i:def)", None).unwrap(),
            Value::Bit(false)
        );
        assert_eq!(
            regexp_like("abcbac", r"^((a|b)+c){2}$", None).unwrap(),
            Value::Bit(true)
        );
        // Optional capture group that did not participate expands to empty string
        assert_eq!(
            regexp_replace("b", r"(a)|(b)", "[$1|$2|${2}]", None).unwrap(),
            Value::NVarChar("[|b|b]".to_string())
        );
    }

    #[test]
    fn test_instr_substr_pos_occurrence_return_opt_and_bounds() {
        assert_eq!(
            regexp_substr("one 11 two 22 three 33", r"\d+", 1, 2, None).unwrap(),
            Value::NVarChar("22".to_string())
        );
        assert_eq!(
            regexp_substr("one 11 two 22", r"\d+", 1, 5, None).unwrap(),
            Value::Null
        );
        assert_eq!(
            regexp_substr("abc", r"a", 99, 1, None).unwrap(),
            Value::Null
        );
        assert_eq!(
            regexp_instr("one 11 two 22", r"\d+", 1, 2, 0, None).unwrap(),
            Value::Int(12)
        );
        assert_eq!(
            regexp_instr("one 11 two 22", r"\d+", 1, 2, 1, None).unwrap(),
            Value::Int(14)
        );
        assert_eq!(
            regexp_instr("abc", r"\d+", 1, 1, 0, None).unwrap(),
            Value::Int(0)
        );
        assert_eq!(
            regexp_instr("abc", r"a", 99, 1, 0, None).unwrap(),
            Value::Int(0)
        );
    }

    #[test]
    fn test_regex_cache_reuses_arc_and_evicts_cleanly_at_capacity() {
        let mut cache = RegexCache::new();
        let a1 = cache.get_or_compile(r"^\d+$", None).unwrap();
        let a2 = cache.get_or_compile(r"^\d+$", None).unwrap();
        assert!(Arc::ptr_eq(&a1, &a2), "identical pattern+flags should hit cache");

        let a_ci = cache.get_or_compile(r"^\d+$", Some("i")).unwrap();
        assert!(!Arc::ptr_eq(&a1, &a_ci), "different flags must use distinct entry");

        // Invalid patterns must not pollute the cache
        assert!(cache.get_or_compile("(bad", None).is_err());

        // Inserting beyond MAX_CACHED_REGEXES must bound cache size
        for i in 0..(MAX_CACHED_REGEXES + 20) {
            let pat = format!("pat_{i}");
            cache.get_or_compile(&pat, None).unwrap();
        }
        assert_eq!(cache.map.len(), MAX_CACHED_REGEXES);
        assert_eq!(cache.order.len(), MAX_CACHED_REGEXES);
    }
}

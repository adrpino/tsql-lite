//! SQL Server exact numeric (`DECIMAL`/`NUMERIC`) precision & scale propagation
//! and overflow-safe 256-bit arithmetic.
//!
//! Keeps `Value::Decimal(i128, u8)` wire/API-compatible while computing exact
//! operand `(precision, scale)` from the AST, column definitions, and variables.

use crate::ast::{BinaryOp, DataTypeSpec, Expr, UnaryOp};
use crate::error::DbError;
use crate::types::{DataType, Value};

use super::context::ExecutionContext;
use super::identifier::resolve_column_slot;
use super::model::ContextTable;

pub(crate) const MAX_DECIMAL_PRECISION: u8 = 38;

/// `10^38 - 1`, the largest unscaled magnitude representable in SQL Server `DECIMAL(38, s)`.
pub(crate) const MAX_DECIMAL_MAGNITUDE: u128 = 99_999_999_999_999_999_999_999_999_999_999_999_999;

/// Computes exact `(precision, scale)` for `e1 + e2` and `e1 - e2` per SQL Server rules.
pub(crate) fn decimal_add_sub_type(p1: u8, s1: u8, p2: u8, s2: u8) -> (u8, u8) {
    let scale = s1.max(s2);
    let integral = p1.saturating_sub(s1).max(p2.saturating_sub(s2));
    let precision = integral as u16 + scale as u16 + 1;
    if precision > MAX_DECIMAL_PRECISION as u16 {
        let new_scale = (MAX_DECIMAL_PRECISION as i16 - integral as i16).max(0) as u8;
        (MAX_DECIMAL_PRECISION, new_scale.min(scale))
    } else {
        (precision as u8, scale)
    }
}

/// Computes exact `(precision, scale)` for `e1 * e2` per SQL Server rules.
pub(crate) fn decimal_mul_type(p1: u8, s1: u8, p2: u8, s2: u8) -> (u8, u8) {
    let scale = s1 as u16 + s2 as u16;
    let precision = p1 as u16 + p2 as u16 + 1;
    if precision > MAX_DECIMAL_PRECISION as u16 {
        let integral = precision as i16 - scale as i16;
        let new_scale = (scale.min(6) as i16).max(MAX_DECIMAL_PRECISION as i16 - integral) as u8;
        (
            MAX_DECIMAL_PRECISION,
            new_scale.min(scale.min(MAX_DECIMAL_PRECISION as u16) as u8),
        )
    } else {
        (precision as u8, scale as u8)
    }
}

/// Computes exact `(precision, scale)` for `e1 / e2` per SQL Server rules.
pub(crate) fn decimal_div_type(p1: u8, s1: u8, p2: u8, s2: u8) -> (u8, u8) {
    let raw_scale = 6u16.max(s1 as u16 + p2 as u16 + 1);
    let integral = (p1 as i16 - s1 as i16 + s2 as i16).max(0);
    let raw_precision = integral + raw_scale as i16;
    if raw_precision > MAX_DECIMAL_PRECISION as i16 {
        let new_scale =
            (raw_scale.min(6) as i16).max(MAX_DECIMAL_PRECISION as i16 - integral) as u8;
        (MAX_DECIMAL_PRECISION, new_scale)
    } else {
        (raw_precision as u8, raw_scale as u8)
    }
}

/// Combines decimal `(precision, scale)` across conditional branches (`CASE`, `COALESCE`, `IIF`).
fn decimal_union_type(a: (u8, u8), b: (u8, u8)) -> (u8, u8) {
    let scale = a.1.max(b.1);
    let integral = a.0.saturating_sub(a.1).max(b.0.saturating_sub(b.1));
    let precision = (integral as u16 + scale as u16).min(MAX_DECIMAL_PRECISION as u16) as u8;
    (precision.max(scale).max(1), scale)
}

/// Returns SQL Server's implicit decimal `(precision, scale)` for an integer literal.
///
/// Verified against SQL Server 2019:
/// - `-999..=999` -> `(3, 0)`
/// - `-9999..=-1000` or `1000..=9999` -> `(4, 0)`
/// - `>= 10000` -> `(digits(v), 0)`
/// - `<= -10000` -> `(max(6, digits(|v|)), 0)`
pub(crate) fn int_literal_decimal_precision(v: i64) -> (u8, u8) {
    let digits = count_digits_u128(v.unsigned_abs() as u128);
    let p = if v <= -10_000 {
        digits.max(6)
    } else {
        digits.max(3)
    };
    (p.min(MAX_DECIMAL_PRECISION), 0)
}

/// Returns exact `(precision, scale)` for a SQL decimal literal string (no scientific notation).
///
/// Examples verified against SQL Server 2019:
/// - `"0.0"` -> `(1, 1)`
/// - `"0.1234"` -> `(4, 4)`
/// - `"12.0"` -> `(3, 1)`
/// - `"12.3400"` -> `(6, 4)`
pub(crate) fn decimal_literal_precision(raw: &str) -> Option<(u8, u8)> {
    let s = raw.trim();
    let s = s
        .strip_prefix('+')
        .or_else(|| s.strip_prefix('-'))
        .unwrap_or(s);
    if s.contains('e') || s.contains('E') {
        return None;
    }
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => {
            if !s.is_empty() && s.len() <= 38 && s.bytes().all(|b| b.is_ascii_digit()) {
                let trimmed = s.trim_start_matches('0');
                return Some((trimmed.len().max(1) as u8, 0));
            }
            return None;
        }
    };
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let int_trimmed = int_part.trim_start_matches('0');
    let scale = frac_part.len() as u8;
    let total = int_trimmed.len() as u16 + scale as u16;
    let precision = total.max(1).min(MAX_DECIMAL_PRECISION as u16) as u8;
    Some((precision, scale.min(precision)))
}

pub(crate) fn decimal_meta_from_data_type(dt: &DataType) -> Option<(u8, u8)> {
    match dt {
        DataType::Decimal { precision, scale } => Some((
            (*precision).clamp(1, MAX_DECIMAL_PRECISION),
            (*scale).min(*precision),
        )),
        DataType::TinyInt => Some((3, 0)),
        DataType::SmallInt => Some((5, 0)),
        DataType::Int => Some((10, 0)),
        DataType::BigInt => Some((19, 0)),
        DataType::Money => Some((19, 4)),
        DataType::SmallMoney => Some((10, 4)),
        _ => None,
    }
}

pub(crate) fn decimal_meta_from_spec(spec: &DataTypeSpec) -> Option<(u8, u8)> {
    match spec {
        DataTypeSpec::Decimal(p, s) | DataTypeSpec::Numeric(p, s) => {
            Some(((*p).clamp(1, MAX_DECIMAL_PRECISION), (*s).min(*p)))
        }
        DataTypeSpec::TinyInt => Some((3, 0)),
        DataTypeSpec::SmallInt => Some((5, 0)),
        DataTypeSpec::Int => Some((10, 0)),
        DataTypeSpec::BigInt => Some((19, 0)),
        DataTypeSpec::Money => Some((19, 4)),
        DataTypeSpec::SmallMoney => Some((10, 4)),
        _ => None,
    }
}

/// Returns `true` when `expr` statically has SQL Server type `BIT`.
/// SQL Server promotes `BIT` to the peer `DECIMAL(p, s)` type in mixed arithmetic.
fn is_bit_expr(expr: &Expr, row: &[ContextTable], ctx: &ExecutionContext<'_>) -> bool {
    match expr {
        Expr::Cast { target, .. }
        | Expr::TryCast { target, .. }
        | Expr::Convert { target, .. }
        | Expr::TryConvert { target, .. } => matches!(target, DataTypeSpec::Bit),
        Expr::Identifier(name) if name.starts_with('@') => ctx
            .session
            .get_var(name)
            .is_some_and(|(dt, _)| matches!(dt, DataType::Bit)),
        Expr::Identifier(_) | Expr::QualifiedIdentifier(_) => resolve_column_slot(expr, row)
            .is_some_and(|(t, c)| matches!(row[t].table.columns[c].data_type, DataType::Bit)),
        _ => false,
    }
}

/// Infers the SQL Server exact numeric `(precision, scale)` of `expr` from AST,
/// active row column types, and session variables.
pub(crate) fn infer_decimal_precision(
    expr: &Expr,
    row: &[ContextTable],
    ctx: &ExecutionContext<'_>,
) -> Option<(u8, u8)> {
    match expr {
        Expr::Cast { target, .. }
        | Expr::TryCast { target, .. }
        | Expr::Convert { target, .. }
        | Expr::TryConvert { target, .. } => decimal_meta_from_spec(target),
        Expr::Integer(v) => Some(int_literal_decimal_precision(*v)),
        Expr::FloatLiteral(s) => decimal_literal_precision(s),
        Expr::Unary {
            op: UnaryOp::Negate,
            expr: inner,
        } => {
            if let Expr::Integer(v) = inner.as_ref() {
                v.checked_neg().map(int_literal_decimal_precision)
            } else {
                infer_decimal_precision(inner, row, ctx)
            }
        }
        Expr::Identifier(name) if name.starts_with('@') => ctx
            .session
            .get_var(name)
            .and_then(|(dt, _)| decimal_meta_from_data_type(dt)),
        Expr::Identifier(_) | Expr::QualifiedIdentifier(_) => {
            let (t_idx, c_idx) = resolve_column_slot(expr, row)?;
            decimal_meta_from_data_type(&row[t_idx].table.columns[c_idx].data_type)
        }
        Expr::Binary { left, op, right } => {
            let lm = infer_decimal_precision(left, row, ctx);
            let rm = infer_decimal_precision(right, row, ctx);
            let (p1, s1, p2, s2) = match (lm, rm) {
                (Some((p1, s1)), Some((p2, s2))) => (p1, s1, p2, s2),
                (Some((p1, s1)), None) if is_bit_expr(right, row, ctx) => (p1, s1, p1, s1),
                (None, Some((p2, s2))) if is_bit_expr(left, row, ctx) => (p2, s2, p2, s2),
                _ => return None,
            };
            match op {
                BinaryOp::Add | BinaryOp::Subtract => Some(decimal_add_sub_type(p1, s1, p2, s2)),
                BinaryOp::Multiply => Some(decimal_mul_type(p1, s1, p2, s2)),
                BinaryOp::Divide => Some(decimal_div_type(p1, s1, p2, s2)),
                _ => None,
            }
        }
        Expr::Case {
            when_clauses,
            else_result,
            ..
        } => {
            let mut acc: Option<(u8, u8)> = None;
            for wc in when_clauses {
                if let Some(m) = infer_decimal_precision(&wc.result, row, ctx) {
                    acc = Some(match acc {
                        Some(prev) => decimal_union_type(prev, m),
                        None => m,
                    });
                }
            }
            if let Some(el) = else_result.as_deref() {
                if let Some(m) = infer_decimal_precision(el, row, ctx) {
                    acc = Some(match acc {
                        Some(prev) => decimal_union_type(prev, m),
                        None => m,
                    });
                }
            }
            acc
        }
        Expr::FunctionCall { name, args, .. } => {
            if (name.eq_ignore_ascii_case("ISNULL") || name.eq_ignore_ascii_case("NULLIF"))
                && !args.is_empty()
            {
                return infer_decimal_precision(&args[0], row, ctx);
            }
            if name.eq_ignore_ascii_case("COALESCE") {
                let mut acc: Option<(u8, u8)> = None;
                for arg in args {
                    if let Some(m) = infer_decimal_precision(arg, row, ctx) {
                        acc = Some(match acc {
                            Some(prev) => decimal_union_type(prev, m),
                            None => m,
                        });
                    }
                }
                return acc;
            }
            if name.eq_ignore_ascii_case("IIF") && args.len() == 3 {
                return match (
                    infer_decimal_precision(&args[1], row, ctx),
                    infer_decimal_precision(&args[2], row, ctx),
                ) {
                    (Some(a), Some(b)) => Some(decimal_union_type(a, b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
            }
            None
        }
        _ => None,
    }
}

/// Carries an exact numeric operand value alongside its optional declared `(precision, scale)`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DecimalOperand {
    pub(crate) raw: i128,
    pub(crate) scale: u8,
    pub(crate) meta: Option<(u8, u8)>,
}

impl DecimalOperand {
    pub(crate) fn resolved_meta(self) -> (u8, u8) {
        self.meta.unwrap_or_else(|| {
            let d = count_digits_u128(self.raw.unsigned_abs())
                .max(self.scale)
                .max(1);
            (d.min(MAX_DECIMAL_PRECISION), self.scale)
        })
    }
}

/// Evaluates `lhs + rhs` or `lhs - rhs` using exact SQL Server decimal precision/scale rules.
pub(crate) fn eval_decimal_add_sub(
    lhs: DecimalOperand,
    rhs: DecimalOperand,
    is_sub: bool,
    arithabort: bool,
    ansi_warnings: bool,
) -> Result<Value, DbError> {
    let (p1, s1) = lhs.resolved_meta();
    let (p2, s2) = rhs.resolved_meta();
    let (_, target_scale) = decimal_add_sub_type(p1, s1, p2, s2);
    let work_scale = lhs.scale.max(rhs.scale);
    let a = U256::from_u128(lhs.raw.unsigned_abs()).mul_pow10((work_scale - lhs.scale) as u32);
    let b = U256::from_u128(rhs.raw.unsigned_abs()).mul_pow10((work_scale - rhs.scale) as u32);
    let neg_a = lhs.raw < 0;
    let neg_b = if is_sub { rhs.raw >= 0 } else { rhs.raw < 0 };
    let (res_neg, res_mag) = signed_add_u256(neg_a, a, neg_b, b);
    let rounded = if work_scale > target_scale {
        res_mag.div_pow10_round_half_away((work_scale - target_scale) as u32)
    } else {
        res_mag.mul_pow10((target_scale - work_scale) as u32)
    };
    u256_to_decimal_value(rounded, res_neg, target_scale, arithabort, ansi_warnings)
}

/// Evaluates `lhs * rhs` using exact SQL Server decimal precision/scale rules.
pub(crate) fn eval_decimal_mul(
    lhs: DecimalOperand,
    rhs: DecimalOperand,
    arithabort: bool,
    ansi_warnings: bool,
) -> Result<Value, DbError> {
    let (p1, s1) = lhs.resolved_meta();
    let (p2, s2) = rhs.resolved_meta();
    let (_, target_scale) = decimal_mul_type(p1, s1, p2, s2);
    let raw_scale = lhs.scale as u16 + rhs.scale as u16;
    let prod = U256::mul_u128(lhs.raw.unsigned_abs(), rhs.raw.unsigned_abs());
    let neg = (lhs.raw < 0) ^ (rhs.raw < 0);
    let scaled = if raw_scale > target_scale as u16 {
        prod.div_pow10_round_half_away((raw_scale - target_scale as u16) as u32)
    } else {
        prod.mul_pow10((target_scale as u16 - raw_scale) as u32)
    };
    u256_to_decimal_value(scaled, neg, target_scale, arithabort, ansi_warnings)
}

/// Exact overflow-free comparison of two signed scaled decimals (`ar * 10^-as_` vs `br * 10^-bs`).
pub(crate) fn compare_decimals_exact(ar: i128, as_: u8, br: i128, bs: u8) -> std::cmp::Ordering {
    if ar == 0 && br == 0 {
        return std::cmp::Ordering::Equal;
    }
    let neg_a = ar < 0;
    let neg_b = br < 0;
    match (neg_a, neg_b) {
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        _ => {
            let max_s = as_.max(bs);
            let a = U256::from_u128(ar.unsigned_abs()).mul_pow10((max_s - as_) as u32);
            let b = U256::from_u128(br.unsigned_abs()).mul_pow10((max_s - bs) as u32);
            let ord = a.cmp(&b);
            if neg_a {
                ord.reverse()
            } else {
                ord
            }
        }
    }
}

/// Evaluates `lhs % rhs` using exact SQL Server decimal arithmetic.
pub(crate) fn eval_decimal_mod(
    lhs: DecimalOperand,
    rhs: DecimalOperand,
    arithabort: bool,
    ansi_warnings: bool,
) -> Result<Value, DbError> {
    if rhs.raw == 0 {
        return if arithabort || ansi_warnings {
            Err(DbError::divide_by_zero())
        } else {
            Ok(Value::Null)
        };
    }
    let target_scale = lhs.scale.max(rhs.scale);
    let a = U256::from_u128(lhs.raw.unsigned_abs()).mul_pow10((target_scale - lhs.scale) as u32);
    let b = U256::from_u128(rhs.raw.unsigned_abs()).mul_pow10((target_scale - rhs.scale) as u32);
    let (_, rem) = a.div_rem_u256(b);
    let neg = lhs.raw < 0;
    u256_to_decimal_value(rem, neg, target_scale, arithabort, ansi_warnings)
}

/// Evaluates `lhs / rhs` using exact SQL Server decimal precision/scale rules (truncation toward zero).
pub(crate) fn eval_decimal_div(
    lhs: DecimalOperand,
    rhs: DecimalOperand,
    arithabort: bool,
    ansi_warnings: bool,
) -> Result<Value, DbError> {
    if rhs.raw == 0 {
        return if arithabort || ansi_warnings {
            Err(DbError::divide_by_zero())
        } else {
            Ok(Value::Null)
        };
    }
    let (p1, s1) = lhs.resolved_meta();
    let (p2, s2) = rhs.resolved_meta();
    let (_, target_scale) = decimal_div_type(p1, s1, p2, s2);
    let neg = (lhs.raw < 0) ^ (rhs.raw < 0);
    let shift = target_scale as i32 + rhs.scale as i32 - lhs.scale as i32;
    let quot = if shift >= 0 {
        let num = U256::from_u128(lhs.raw.unsigned_abs()).mul_pow10(shift as u32);
        num.div_u128(rhs.raw.unsigned_abs())
    } else {
        let num = U256::from_u128(lhs.raw.unsigned_abs());
        let denom = U256::from_u128(rhs.raw.unsigned_abs()).mul_pow10((-shift) as u32);
        num.div_u256(denom)
    };
    u256_to_decimal_value(quot, neg, target_scale, arithabort, ansi_warnings)
}

fn u256_to_decimal_value(
    mag: U256,
    neg: bool,
    scale: u8,
    arithabort: bool,
    ansi_warnings: bool,
) -> Result<Value, DbError> {
    let raw = match mag.to_u128() {
        Some(v) if v <= MAX_DECIMAL_MAGNITUDE => {
            if v == 0 {
                0i128
            } else if neg {
                -(v as i128)
            } else {
                v as i128
            }
        }
        _ => {
            return if arithabort || ansi_warnings {
                Err(DbError::Custom {
                    class: 16,
                    number: 8115,
                    message:
                        "Arithmetic overflow error converting expression to data type numeric."
                            .to_string(),
                })
            } else {
                Ok(Value::Null)
            };
        }
    };
    Ok(Value::Decimal(raw, scale))
}

pub(crate) fn count_digits_u128(mut v: u128) -> u8 {
    if v == 0 {
        return 1;
    }
    let mut d = 0u8;
    while v > 0 {
        v /= 10;
        d += 1;
    }
    d
}

pub(crate) fn signed_add_u256(neg_a: bool, a: U256, neg_b: bool, b: U256) -> (bool, U256) {
    if neg_a == neg_b {
        (neg_a, a.add(b))
    } else if a >= b {
        (neg_a, a.sub(b))
    } else {
        (neg_b, b.sub(a))
    }
}

/// Minimal little-endian 256-bit unsigned integer (four `u64` limbs).
/// Covers all intermediate values for SQL Server `DECIMAL(38, s)` arithmetic
/// (products up to `10^76`, division numerators up to `10^76`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct U256([u64; 4]);

impl PartialOrd for U256 {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for U256 {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        for i in (0..4).rev() {
            let ord = self.0[i].cmp(&other.0[i]);
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    }
}

impl U256 {
    pub(crate) const ZERO: Self = Self([0; 4]);

    pub(crate) fn from_u128(v: u128) -> Self {
        Self([v as u64, (v >> 64) as u64, 0, 0])
    }

    pub(crate) fn to_u128(self) -> Option<u128> {
        if self.0[2] != 0 || self.0[3] != 0 {
            None
        } else {
            Some(self.0[0] as u128 | ((self.0[1] as u128) << 64))
        }
    }

    pub(crate) fn is_zero(self) -> bool {
        self.0[0] == 0 && self.0[1] == 0 && self.0[2] == 0 && self.0[3] == 0
    }

    pub(crate) fn add(self, rhs: Self) -> Self {
        let mut out = [0u64; 4];
        let mut carry = 0u128;
        for i in 0..4 {
            let sum = self.0[i] as u128 + rhs.0[i] as u128 + carry;
            out[i] = sum as u64;
            carry = sum >> 64;
        }
        Self(out)
    }

    fn sub(self, rhs: Self) -> Self {
        let mut out = [0u64; 4];
        let mut borrow = 0i128;
        for i in 0..4 {
            let diff = self.0[i] as i128 - rhs.0[i] as i128 - borrow;
            if diff < 0 {
                out[i] = (diff + (1i128 << 64)) as u64;
                borrow = 1;
            } else {
                out[i] = diff as u64;
                borrow = 0;
            }
        }
        Self(out)
    }

    fn mul_u64(self, rhs: u64) -> Self {
        let mut out = [0u64; 4];
        let mut carry = 0u128;
        for i in 0..4 {
            let prod = self.0[i] as u128 * rhs as u128 + carry;
            out[i] = prod as u64;
            carry = prod >> 64;
        }
        Self(out)
    }

    pub(crate) fn mul_u128(a: u128, b: u128) -> Self {
        let a_limbs = [a as u64, (a >> 64) as u64];
        let b_limbs = [b as u64, (b >> 64) as u64];
        let mut out = [0u64; 4];
        for i in 0..2 {
            let mut carry = 0u128;
            for j in 0..2 {
                let prod = a_limbs[i] as u128 * b_limbs[j] as u128 + out[i + j] as u128 + carry;
                out[i + j] = prod as u64;
                carry = prod >> 64;
            }
            out[i + 2] = (out[i + 2] as u128 + carry) as u64;
        }
        Self(out)
    }

    pub(crate) fn mul_pow10(mut self, mut exp: u32) -> Self {
        const P19: u64 = 10_000_000_000_000_000_000;
        while exp >= 19 {
            self = self.mul_u64(P19);
            exp -= 19;
        }
        if exp > 0 {
            self = self.mul_u64(10u64.pow(exp));
        }
        self
    }

    fn div_rem_u64(self, d: u64) -> (Self, u64) {
        let mut q = [0u64; 4];
        let mut rem = 0u128;
        for i in (0..4).rev() {
            let cur = (rem << 64) | self.0[i] as u128;
            q[i] = (cur / d as u128) as u64;
            rem = cur % d as u128;
        }
        (Self(q), rem as u64)
    }

    pub(crate) fn div_pow10_round_half_away(self, exp: u32) -> Self {
        let divisor = Self([1, 0, 0, 0]).mul_pow10(exp);
        let (q, r) = self.div_rem_u256(divisor);
        let two_r = r.add(r);
        if two_r >= divisor {
            q.add(Self([1, 0, 0, 0]))
        } else {
            q
        }
    }

    fn div_u128(self, d: u128) -> Self {
        if d <= u64::MAX as u128 {
            self.div_rem_u64(d as u64).0
        } else {
            self.div_u256(Self::from_u128(d))
        }
    }

    fn div_u256(self, d: Self) -> Self {
        self.div_rem_u256(d).0
    }

    fn bit_len(self) -> u32 {
        for i in (0..4).rev() {
            if self.0[i] != 0 {
                return (i as u32 + 1) * 64 - self.0[i].leading_zeros();
            }
        }
        0
    }

    fn get_bit(self, bit: u32) -> bool {
        let limb = (bit / 64) as usize;
        let off = bit % 64;
        (self.0[limb] >> off) & 1 == 1
    }

    fn set_bit(&mut self, bit: u32) {
        let limb = (bit / 64) as usize;
        let off = bit % 64;
        self.0[limb] |= 1u64 << off;
    }

    fn shl1(self) -> Self {
        let mut out = [0u64; 4];
        let mut carry = 0u64;
        for i in 0..4 {
            out[i] = (self.0[i] << 1) | carry;
            carry = self.0[i] >> 63;
        }
        Self(out)
    }

    pub(crate) fn div_rem_u256(self, d: Self) -> (Self, Self) {
        debug_assert!(!d.is_zero());
        if d.0[1] == 0 && d.0[2] == 0 && d.0[3] == 0 {
            let (q, r) = self.div_rem_u64(d.0[0]);
            return (q, Self([r, 0, 0, 0]));
        }
        if self < d {
            return (Self::ZERO, self);
        }
        let mut q = Self::ZERO;
        let mut r = Self::ZERO;
        let bits = self.bit_len();
        for bit in (0..bits).rev() {
            r = r.shl1();
            if self.get_bit(bit) {
                r.0[0] |= 1;
            }
            if r >= d {
                r = r.sub(d);
                q.set_bit(bit);
            }
        }
        (q, r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_server_2019_precision_scale_formulas() {
        // Division
        assert_eq!(decimal_div_type(10, 2, 10, 2), (23, 13));
        assert_eq!(decimal_div_type(10, 2, 3, 0), (14, 6));
        assert_eq!(decimal_div_type(2, 1, 3, 0), (7, 6));
        assert_eq!(decimal_div_type(38, 2, 10, 2), (38, 6));
        assert_eq!(decimal_div_type(28, 10, 28, 10), (38, 10));
        assert_eq!(decimal_div_type(10, 4, 10, 4), (25, 15));
        assert_eq!(decimal_div_type(38, 37, 38, 0), (38, 37));
        assert_eq!(decimal_div_type(23, 13, 10, 2), (36, 24));
        assert_eq!(decimal_div_type(10, 2, 10, 0), (21, 13));
        assert_eq!(decimal_div_type(10, 2, 19, 0), (30, 22));
        assert_eq!(decimal_div_type(10, 2, 5, 0), (16, 8));
        // Multiplication
        assert_eq!(decimal_mul_type(10, 2, 10, 3), (21, 5));
        assert_eq!(decimal_mul_type(20, 10, 20, 10), (38, 17));
        assert_eq!(decimal_mul_type(20, 5, 20, 5), (38, 7));
        assert_eq!(decimal_mul_type(30, 2, 15, 2), (38, 4));
        // Addition / Subtraction
        assert_eq!(decimal_add_sub_type(10, 2, 10, 4), (13, 4));
        assert_eq!(decimal_add_sub_type(38, 30, 38, 0), (38, 0));
        assert_eq!(decimal_add_sub_type(38, 2, 10, 4), (38, 2));
        assert_eq!(decimal_add_sub_type(38, 10, 30, 10), (38, 10));
    }

    #[test]
    fn literal_precision_rules() {
        assert_eq!(decimal_literal_precision("0.0"), Some((1, 1)));
        assert_eq!(decimal_literal_precision("0.1234"), Some((4, 4)));
        assert_eq!(decimal_literal_precision("12.0"), Some((3, 1)));
        assert_eq!(decimal_literal_precision("12.3400"), Some((6, 4)));
        assert_eq!(int_literal_decimal_precision(2), (3, 0));
        assert_eq!(int_literal_decimal_precision(999), (3, 0));
        assert_eq!(int_literal_decimal_precision(1000), (4, 0));
        assert_eq!(int_literal_decimal_precision(32768), (5, 0));
        assert_eq!(int_literal_decimal_precision(100000), (6, 0));
        assert_eq!(int_literal_decimal_precision(-999), (3, 0));
        assert_eq!(int_literal_decimal_precision(-1000), (4, 0));
        assert_eq!(int_literal_decimal_precision(-10000), (6, 0));
        assert_eq!(int_literal_decimal_precision(-32768), (6, 0));
    }

    #[test]
    fn u256_division_and_rounding_no_overflow() {
        let op = |raw, scale, meta| DecimalOperand {
            raw,
            scale,
            meta: Some(meta),
        };
        // 1.2345678901 * 1.2345678901 (DECIMAL(20,10) * DECIMAL(20,10) -> scale 17)
        let res = eval_decimal_mul(
            op(12_345_678_901, 10, (20, 10)),
            op(12_345_678_901, 10, (20, 10)),
            true,
            true,
        )
        .unwrap();
        assert_eq!(res, Value::Decimal(152_415_787_526_596_568, 17));

        // 1 / 3 with DECIMAL(18,0) -> 19 fractional digits
        let div =
            eval_decimal_div(op(1, 0, (18, 0)), op(3, 0, (18, 0)), true, true).unwrap();
        assert_eq!(div, Value::Decimal(3_333_333_333_333_333_333, 19));

        // 2 / 3 with DECIMAL(10,2) -> truncates toward zero to 13 fractional digits
        let t =
            eval_decimal_div(op(200, 2, (10, 2)), op(300, 2, (10, 2)), true, true).unwrap();
        assert_eq!(t, Value::Decimal(6_666_666_666_666, 13));

        // 1.6789 + 1.0 (DECIMAL(38,4) + DECIMAL(38,1) -> DECIMAL(38,1) rounded half-away)
        let add = eval_decimal_add_sub(
            op(16789, 4, (38, 4)),
            op(10, 1, (38, 1)),
            false,
            true,
            true,
        )
        .unwrap();
        assert_eq!(add, Value::Decimal(27, 1));
    }
}

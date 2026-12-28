use std::cmp::Ordering;

use crate::ast::{BinaryOp, UnaryOp};
use crate::error::DbError;
use crate::types::Value;

use super::decimal_precision::{
    eval_decimal_add_sub, eval_decimal_div, eval_decimal_mod, eval_decimal_mul, DecimalOperand,
    U256,
};
use super::value_helpers::{is_string_type, to_i64, value_to_f64};
use super::value_ops::coercion::numeric::{parse_decimal_string, parse_money_string};
use super::value_ops::{compare_values, truthy};

pub(crate) fn eval_binary(
    op: &BinaryOp,
    lv: Value,
    rv: Value,
    ansi_nulls: bool,
    concat_null_yields_null: bool,
    arithabort: bool,
    ansi_warnings: bool,
) -> Result<Value, DbError> {
    eval_binary_with_decimal_meta(
        op,
        lv,
        rv,
        ansi_nulls,
        concat_null_yields_null,
        arithabort,
        ansi_warnings,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_binary_with_decimal_meta(
    op: &BinaryOp,
    lv: Value,
    rv: Value,
    ansi_nulls: bool,
    concat_null_yields_null: bool,
    arithabort: bool,
    ansi_warnings: bool,
    l_meta: Option<(u8, u8)>,
    r_meta: Option<(u8, u8)>,
) -> Result<Value, DbError> {
    match op {
        BinaryOp::Eq => Ok(compare_bool(lv, rv, |o| o == Ordering::Equal, ansi_nulls)),
        BinaryOp::NotEq => Ok(compare_bool(lv, rv, |o| o != Ordering::Equal, ansi_nulls)),
        BinaryOp::Gt => Ok(compare_bool(lv, rv, |o| o == Ordering::Greater, ansi_nulls)),
        BinaryOp::Lt => Ok(compare_bool(lv, rv, |o| o == Ordering::Less, ansi_nulls)),
        BinaryOp::Gte => Ok(compare_bool(
            lv,
            rv,
            |o| matches!(o, Ordering::Greater | Ordering::Equal),
            ansi_nulls,
        )),
        BinaryOp::Lte => Ok(compare_bool(
            lv,
            rv,
            |o| matches!(o, Ordering::Less | Ordering::Equal),
            ansi_nulls,
        )),
        BinaryOp::And => eval_and(lv, rv),
        BinaryOp::Or => eval_or(lv, rv),
        BinaryOp::Add => eval_add(
            lv,
            rv,
            concat_null_yields_null,
            arithabort,
            ansi_warnings,
            l_meta,
            r_meta,
        ),
        BinaryOp::Subtract => eval_subtract(lv, rv, arithabort, ansi_warnings, l_meta, r_meta),
        BinaryOp::Multiply => eval_multiply(lv, rv, arithabort, ansi_warnings, l_meta, r_meta),
        BinaryOp::Divide => eval_divide(lv, rv, arithabort, ansi_warnings, l_meta, r_meta),
        BinaryOp::Modulo => eval_modulo(lv, rv, arithabort, ansi_warnings, l_meta, r_meta),
        BinaryOp::BitwiseAnd => eval_bitwise_and(lv, rv),
        BinaryOp::BitwiseOr => eval_bitwise_or(lv, rv),
        BinaryOp::BitwiseXor => eval_bitwise_xor(lv, rv),
    }
}

pub(crate) fn eval_unary(op: &UnaryOp, val: Value) -> Result<Value, DbError> {
    if val.is_null() {
        return Ok(Value::Null);
    }
    match op {
        UnaryOp::Negate => match val {
            Value::TinyInt(v) => Ok(Value::SmallInt(-(v as i16))),
            Value::SmallInt(v) => v
                .checked_neg()
                .map(Value::SmallInt)
                .ok_or_else(|| overflow_err("smallint")),
            Value::Int(v) => v
                .checked_neg()
                .map(Value::Int)
                .ok_or_else(|| overflow_err("int")),
            Value::BigInt(v) => v
                .checked_neg()
                .map(Value::BigInt)
                .ok_or_else(|| overflow_err("bigint")),
            Value::Float(v) => Ok(Value::Float((-f64::from_bits(v)).to_bits())),
            Value::Decimal(raw, scale) => raw
                .checked_neg()
                .map(|r| Value::Decimal(r, scale))
                .ok_or_else(|| overflow_err("numeric")),
            Value::Money(v) => (v as i64)
                .checked_neg()
                .map(|r| Value::Money(r as i128))
                .ok_or_else(|| overflow_err("money")),
            Value::SmallMoney(v) => v
                .checked_neg()
                .map(Value::SmallMoney)
                .ok_or_else(|| overflow_err("smallmoney")),
            _ => Err(DbError::Execution(format!(
                "cannot negate value of type {:?}",
                val.data_type()
            ))),
        },
        UnaryOp::Not => Ok(Value::Bit(!truthy(&val))),
        UnaryOp::BitwiseNot => eval_bitwise_not(val),
    }
}

fn datetime_add_days(dt: &Value, days_val: &Value, sign: f64) -> Result<Option<Value>, DbError> {
    let base = match dt {
        Value::DateTime(d) | Value::DateTime2(d) | Value::SmallDateTime(d) => *d,
        Value::Date(d) => d.and_hms_opt(0, 0, 0).unwrap(),
        _ => return Ok(None),
    };
    let days = value_to_f64(days_val)?;
    let millis = (days * sign * 86_400_000.0).round() as i64;
    let shifted = base + chrono::Duration::milliseconds(millis);
    Ok(Some(match dt {
        Value::DateTime(_) => Value::DateTime(shifted),
        Value::DateTime2(_) => Value::DateTime2(shifted),
        Value::SmallDateTime(_) => Value::SmallDateTime(shifted),
        Value::Date(_) => Value::Date(shifted.date()),
        _ => unreachable!(),
    }))
}

fn decimal_operands(
    lv: &Value,
    rv: &Value,
    l_meta: Option<(u8, u8)>,
    r_meta: Option<(u8, u8)>,
) -> (DecimalOperand, DecimalOperand) {
    let (ar, as_) = lv.to_decimal_parts();
    let (br, bs) = rv.to_decimal_parts();
    let l_fallback = match lv {
        Value::Money(_) => Some((19, 4)),
        Value::SmallMoney(_) => Some((10, 4)),
        _ => None,
    };
    let r_fallback = match rv {
        Value::Money(_) => Some((19, 4)),
        Value::SmallMoney(_) => Some((10, 4)),
        _ => None,
    };
    let lm = l_meta
        .or(l_fallback)
        .or_else(|| matches!(lv, Value::Bit(_)).then_some(r_meta.or(r_fallback)).flatten());
    let rm = r_meta
        .or(r_fallback)
        .or_else(|| matches!(rv, Value::Bit(_)).then_some(l_meta.or(l_fallback)).flatten());
    (
        DecimalOperand {
            raw: ar,
            scale: as_,
            meta: lm,
        },
        DecimalOperand {
            raw: br,
            scale: bs,
            meta: rm,
        },
    )
}

fn overflow_err(type_name: &str) -> DbError {
    DbError::Custom {
        class: 16,
        number: 8115,
        message: format!("Arithmetic overflow error converting expression to data type {type_name}."),
    }
}

fn coerce_str_to_peer_numeric(str_val: &Value, peer: &Value) -> Result<Value, DbError> {
    let raw = str_val.to_string_value();
    let s = raw.trim();
    match peer {
        Value::Float(_) => s
            .parse::<f64>()
            .map(|f| Value::Float(f.to_bits()))
            .map_err(|_| DbError::Custom {
                class: 16,
                number: 8114,
                message: "Error converting data type varchar to float.".to_string(),
            }),
        Value::Decimal(_, _) => {
            if let Some(dot) = s.find('.') {
                let scale = (s.len() - dot - 1).min(38) as u8;
                parse_decimal_string(s, scale).map_err(|_| DbError::Custom {
                    class: 16,
                    number: 8114,
                    message: "Error converting data type varchar to numeric.".to_string(),
                })
            } else {
                parse_decimal_string(s, 0).map_err(|_| DbError::Custom {
                    class: 16,
                    number: 8114,
                    message: "Error converting data type varchar to numeric.".to_string(),
                })
            }
        }
        Value::Money(_) => parse_money_string(s).map_err(|_| DbError::Custom {
            class: 16,
            number: 245,
            message: format!(
                "Conversion failed when converting the varchar value '{raw}' to data type money."
            ),
        }),
        Value::SmallMoney(_) => parse_money_string(s)
            .and_then(|v| match v {
                Value::Money(m) if m >= i32::MIN as i128 && m <= i32::MAX as i128 => {
                    Ok(Value::SmallMoney(m as i64))
                }
                _ => Err(overflow_err("smallmoney")),
            })
            .map_err(|_| DbError::Custom {
                class: 16,
                number: 245,
                message: format!(
                    "Conversion failed when converting the varchar value '{raw}' to data type smallmoney."
                ),
            }),
        Value::BigInt(_) => {
            if s.is_empty() {
                return Ok(Value::BigInt(0));
            }
            s.parse::<i64>()
                .map(Value::BigInt)
                .map_err(|_| DbError::Custom {
                    class: 16,
                    number: 245,
                    message: format!(
                        "Conversion failed when converting the varchar value '{raw}' to data type bigint."
                    ),
                })
        }
        Value::SmallInt(_) => {
            if s.is_empty() {
                return Ok(Value::SmallInt(0));
            }
            s.parse::<i16>()
                .map(Value::SmallInt)
                .map_err(|_| DbError::Custom {
                    class: 16,
                    number: 245,
                    message: format!(
                        "Conversion failed when converting the varchar value '{raw}' to data type smallint."
                    ),
                })
        }
        Value::TinyInt(_) => {
            if s.is_empty() {
                return Ok(Value::TinyInt(0));
            }
            s.parse::<u8>()
                .map(Value::TinyInt)
                .map_err(|_| DbError::Custom {
                    class: 16,
                    number: 245,
                    message: format!(
                        "Conversion failed when converting the varchar value '{raw}' to data type tinyint."
                    ),
                })
        }
        Value::Bit(_) => match s {
            "0" => Ok(Value::Bit(false)),
            "1" => Ok(Value::Bit(true)),
            _ if s.eq_ignore_ascii_case("false") => Ok(Value::Bit(false)),
            _ if s.eq_ignore_ascii_case("true") => Ok(Value::Bit(true)),
            _ => Err(DbError::Custom {
                class: 16,
                number: 245,
                message: format!(
                    "Conversion failed when converting the varchar value '{raw}' to data type bit."
                ),
            }),
        },
        _ => {
            if s.is_empty() {
                return Ok(Value::Int(0));
            }
            s.parse::<i32>()
                .map(Value::Int)
                .map_err(|_| DbError::Custom {
                    class: 16,
                    number: 245,
                    message: format!(
                        "Conversion failed when converting the varchar value '{raw}' to data type int."
                    ),
                })
        }
    }
}

pub(crate) fn coerce_mixed_numeric_strings(lv: Value, rv: Value) -> Result<(Value, Value), DbError> {
    if is_string_type(&lv) && is_strict_numeric(&rv) {
        Ok((coerce_str_to_peer_numeric(&lv, &rv)?, rv))
    } else if is_string_type(&rv) && is_strict_numeric(&lv) {
        Ok((lv.clone(), coerce_str_to_peer_numeric(&rv, &lv)?))
    } else {
        Ok((lv, rv))
    }
}

fn is_strict_numeric(v: &Value) -> bool {
    matches!(
        v,
        Value::Bit(_)
            | Value::TinyInt(_)
            | Value::SmallInt(_)
            | Value::Int(_)
            | Value::BigInt(_)
            | Value::Float(_)
            | Value::Decimal(_, _)
            | Value::Money(_)
            | Value::SmallMoney(_)
    )
}

fn int_type_rank(v: &Value) -> u8 {
    match v {
        Value::Bit(_) => 0,
        Value::TinyInt(_) => 1,
        Value::SmallInt(_) => 2,
        Value::Int(_) => 3,
        Value::BigInt(_) => 4,
        _ => 3,
    }
}

fn wrap_int_result(
    res: i128,
    rank: u8,
    arithabort: bool,
    ansi_warnings: bool,
) -> Result<Value, DbError> {
    let (ok, name) = match rank {
        1 => (
            (0..=u8::MAX as i128)
                .contains(&res)
                .then_some(Value::TinyInt(res as u8)),
            "tinyint",
        ),
        2 => (
            (i16::MIN as i128..=i16::MAX as i128)
                .contains(&res)
                .then_some(Value::SmallInt(res as i16)),
            "smallint",
        ),
        4 => (
            (i64::MIN as i128..=i64::MAX as i128)
                .contains(&res)
                .then_some(Value::BigInt(res as i64)),
            "bigint",
        ),
        _ => (
            (i32::MIN as i128..=i32::MAX as i128)
                .contains(&res)
                .then_some(Value::Int(res as i32)),
            "int",
        ),
    };
    match ok {
        Some(v) => Ok(v),
        None if arithabort || ansi_warnings => Err(overflow_err(name)),
        None => Ok(Value::Null),
    }
}

fn wrap_money_result(
    res: i128,
    is_small: bool,
    arithabort: bool,
    ansi_warnings: bool,
) -> Result<Value, DbError> {
    if is_small {
        if (i32::MIN as i128..=i32::MAX as i128).contains(&res) {
            Ok(Value::SmallMoney(res as i64))
        } else if arithabort || ansi_warnings {
            Err(overflow_err("smallmoney"))
        } else {
            Ok(Value::Null)
        }
    } else if (i64::MIN as i128..=i64::MAX as i128).contains(&res) {
        Ok(Value::Money(res))
    } else if arithabort || ansi_warnings {
        Err(overflow_err("money"))
    } else {
        Ok(Value::Null)
    }
}

fn is_smallmoney_result(lv: &Value, rv: &Value) -> bool {
    let has_small = matches!(lv, Value::SmallMoney(_)) || matches!(rv, Value::SmallMoney(_));
    let has_money = matches!(lv, Value::Money(_)) || matches!(rv, Value::Money(_));
    let has_bigint = matches!(lv, Value::BigInt(_)) || matches!(rv, Value::BigInt(_));
    has_small && !has_money && !has_bigint
}

fn eval_add(
    lv: Value,
    rv: Value,
    concat_null_yields_null: bool,
    arithabort: bool,
    ansi_warnings: bool,
    l_meta: Option<(u8, u8)>,
    r_meta: Option<(u8, u8)>,
) -> Result<Value, DbError> {
    let both_str_or_null = (is_string_type(&lv) && (is_string_type(&rv) || rv.is_null()))
        || (is_string_type(&rv) && lv.is_null());
    if both_str_or_null {
        if (lv.is_null() || rv.is_null()) && concat_null_yields_null {
            return Ok(Value::Null);
        }
        let ls = if lv.is_null() {
            String::new()
        } else {
            lv.to_string_value()
        };
        let rs = if rv.is_null() {
            String::new()
        } else {
            rv.to_string_value()
        };
        return Ok(Value::VarChar(format!("{}{}", ls, rs)));
    }
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    if let Some(res) = datetime_add_days(&lv, &rv, 1.0)? {
        return Ok(res);
    }
    if let Some(res) = datetime_add_days(&rv, &lv, 1.0)? {
        return Ok(res);
    }
    let (lv, rv) = coerce_mixed_numeric_strings(lv, rv)?;
    if is_float_type(&lv) || is_float_type(&rv) {
        let a = value_to_f64(&lv)?;
        let b = value_to_f64(&rv)?;
        return Ok(Value::Float((a + b).to_bits()));
    }
    match (&lv, &rv) {
        (Value::Decimal(_, _), _) | (_, Value::Decimal(_, _)) => {
            let (lhs, rhs) = decimal_operands(&lv, &rv, l_meta, r_meta);
            eval_decimal_add_sub(lhs, rhs, false, arithabort, ansi_warnings)
        }
        _ if is_money_type(&lv) || is_money_type(&rv) => {
            let a = extract_money_as_i128(&lv)?;
            let b = extract_money_as_i128(&rv)?;
            wrap_money_result(a + b, is_smallmoney_result(&lv, &rv), arithabort, ansi_warnings)
        }
        _ => {
            let rank = int_type_rank(&lv).max(int_type_rank(&rv));
            let a = to_i64(&lv)? as i128;
            let b = to_i64(&rv)? as i128;
            wrap_int_result(a + b, rank, arithabort, ansi_warnings)
        }
    }
}

fn eval_subtract(
    lv: Value,
    rv: Value,
    arithabort: bool,
    ansi_warnings: bool,
    l_meta: Option<(u8, u8)>,
    r_meta: Option<(u8, u8)>,
) -> Result<Value, DbError> {
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    if let Some(res) = datetime_add_days(&lv, &rv, -1.0)? {
        return Ok(res);
    }
    let (lv, rv) = coerce_mixed_numeric_strings(lv, rv)?;
    if is_float_type(&lv) || is_float_type(&rv) {
        let a = value_to_f64(&lv)?;
        let b = value_to_f64(&rv)?;
        return Ok(Value::Float((a - b).to_bits()));
    }
    match (&lv, &rv) {
        (Value::Decimal(_, _), _) | (_, Value::Decimal(_, _)) => {
            let (lhs, rhs) = decimal_operands(&lv, &rv, l_meta, r_meta);
            eval_decimal_add_sub(lhs, rhs, true, arithabort, ansi_warnings)
        }
        _ if is_money_type(&lv) || is_money_type(&rv) => {
            let a = extract_money_as_i128(&lv)?;
            let b = extract_money_as_i128(&rv)?;
            wrap_money_result(a - b, is_smallmoney_result(&lv, &rv), arithabort, ansi_warnings)
        }
        _ => {
            let rank = int_type_rank(&lv).max(int_type_rank(&rv));
            let a = to_i64(&lv)? as i128;
            let b = to_i64(&rv)? as i128;
            wrap_int_result(a - b, rank, arithabort, ansi_warnings)
        }
    }
}

fn eval_multiply(
    lv: Value,
    rv: Value,
    arithabort: bool,
    ansi_warnings: bool,
    l_meta: Option<(u8, u8)>,
    r_meta: Option<(u8, u8)>,
) -> Result<Value, DbError> {
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    let (lv, rv) = coerce_mixed_numeric_strings(lv, rv)?;
    if is_float_type(&lv) || is_float_type(&rv) {
        let a = value_to_f64(&lv)?;
        let b = value_to_f64(&rv)?;
        return Ok(Value::Float((a * b).to_bits()));
    }
    match (&lv, &rv) {
        (Value::Decimal(_, _), _) | (_, Value::Decimal(_, _)) => {
            let (lhs, rhs) = decimal_operands(&lv, &rv, l_meta, r_meta);
            eval_decimal_mul(lhs, rhs, arithabort, ansi_warnings)
        }
        _ if is_money_type(&lv) || is_money_type(&rv) => {
            let a = extract_money_as_i128(&lv)?;
            let b = extract_money_as_i128(&rv)?;
            let neg = (a < 0) ^ (b < 0);
            let mag = U256::mul_u128(a.unsigned_abs(), b.unsigned_abs())
                .div_pow10_round_half_away(4);
            let res = match mag.to_u128() {
                Some(v) if v <= i64::MAX as u128 + 1 => {
                    if neg {
                        -(v as i128)
                    } else {
                        v as i128
                    }
                }
                _ => {
                    return if arithabort || ansi_warnings {
                        Err(overflow_err(if is_smallmoney_result(&lv, &rv) {
                            "smallmoney"
                        } else {
                            "money"
                        }))
                    } else {
                        Ok(Value::Null)
                    };
                }
            };
            wrap_money_result(res, is_smallmoney_result(&lv, &rv), arithabort, ansi_warnings)
        }
        _ => {
            let rank = int_type_rank(&lv).max(int_type_rank(&rv));
            let a = to_i64(&lv)? as i128;
            let b = to_i64(&rv)? as i128;
            wrap_int_result(a * b, rank, arithabort, ansi_warnings)
        }
    }
}

fn eval_divide(
    lv: Value,
    rv: Value,
    arithabort: bool,
    ansi_warnings: bool,
    l_meta: Option<(u8, u8)>,
    r_meta: Option<(u8, u8)>,
) -> Result<Value, DbError> {
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    let (lv, rv) = coerce_mixed_numeric_strings(lv, rv)?;
    if is_float_type(&lv) || is_float_type(&rv) {
        let a = value_to_f64(&lv)?;
        let b = value_to_f64(&rv)?;
        if b == 0.0 {
            return divide_by_zero(arithabort, ansi_warnings);
        }
        return Ok(Value::Float((a / b).to_bits()));
    }
    match (&lv, &rv) {
        (Value::Decimal(_, _), _) | (_, Value::Decimal(_, _)) => {
            let (lhs, rhs) = decimal_operands(&lv, &rv, l_meta, r_meta);
            eval_decimal_div(lhs, rhs, arithabort, ansi_warnings)
        }
        _ if is_money_type(&lv) || is_money_type(&rv) => {
            let a = extract_money_as_i128(&lv)?;
            let b = extract_money_as_i128(&rv)?;
            if b == 0 {
                return divide_by_zero(arithabort, ansi_warnings);
            }
            let neg = (a < 0) ^ (b < 0);
            let num = U256::from_u128(a.unsigned_abs()).mul_pow10(4);
            let (q, _) = num.div_rem_u256(U256::from_u128(b.unsigned_abs()));
            let res = match q.to_u128() {
                Some(v) if v <= i64::MAX as u128 + 1 => {
                    if neg {
                        -(v as i128)
                    } else {
                        v as i128
                    }
                }
                _ => {
                    return if arithabort || ansi_warnings {
                        Err(overflow_err("money"))
                    } else {
                        Ok(Value::Null)
                    };
                }
            };
            wrap_money_result(res, is_smallmoney_result(&lv, &rv), arithabort, ansi_warnings)
        }
        _ => {
            let rank = int_type_rank(&lv).max(int_type_rank(&rv));
            let a = to_i64(&lv)? as i128;
            let b = to_i64(&rv)? as i128;
            if b == 0 {
                return divide_by_zero(arithabort, ansi_warnings);
            }
            wrap_int_result(a / b, rank, arithabort, ansi_warnings)
        }
    }
}

fn eval_modulo(
    lv: Value,
    rv: Value,
    arithabort: bool,
    ansi_warnings: bool,
    l_meta: Option<(u8, u8)>,
    r_meta: Option<(u8, u8)>,
) -> Result<Value, DbError> {
    if is_float_type(&lv) || is_float_type(&rv) {
        let lt = if is_float_type(&lv) { "float" } else { "decimal" };
        let rt = if is_float_type(&rv) { "float" } else { "decimal" };
        return Err(DbError::Custom {
            class: 16,
            number: 402,
            message: format!("The data types {lt} and {rt} are incompatible in the modulo operator."),
        });
    }
    if (lv.is_null() && matches!(rv, Value::Bit(_)))
        || (rv.is_null() && matches!(lv, Value::Bit(_)))
    {
        return Err(DbError::Custom {
            class: 16,
            number: 402,
            message: "The data types NULL and bit are incompatible in the modulo operator."
                .to_string(),
        });
    }
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    let (lv, rv) = coerce_mixed_numeric_strings(lv, rv)?;
    match (&lv, &rv) {
        (Value::Decimal(_, _), _) | (_, Value::Decimal(_, _)) => {
            let (lhs, rhs) = decimal_operands(&lv, &rv, l_meta, r_meta);
            eval_decimal_mod(lhs, rhs, arithabort, ansi_warnings)
        }
        _ if is_money_type(&lv) || is_money_type(&rv) => {
            let a = extract_money_as_i128(&lv)?;
            let b = extract_money_as_i128(&rv)?;
            if b == 0 {
                return divide_by_zero(arithabort, ansi_warnings);
            }
            wrap_money_result(a % b, is_smallmoney_result(&lv, &rv), arithabort, ansi_warnings)
        }
        _ => {
            let rank = int_type_rank(&lv).max(int_type_rank(&rv));
            let a = to_i64(&lv)?;
            let b = to_i64(&rv)?;
            if b == 0 {
                return divide_by_zero(arithabort, ansi_warnings);
            }
            wrap_int_result((a % b) as i128, rank, arithabort, ansi_warnings)
        }
    }
}

fn eval_and(lv: Value, rv: Value) -> Result<Value, DbError> {
    match (&lv, &rv) {
        (Value::Null, Value::Null) => Ok(Value::Null),
        (Value::Null, Value::Bit(false)) => Ok(Value::Bit(false)),
        (Value::Bit(false), Value::Null) => Ok(Value::Bit(false)),
        (Value::Null, _) => Ok(Value::Null),
        (_, Value::Null) => Ok(Value::Null),
        _ => Ok(Value::Bit(truthy(&lv) && truthy(&rv))),
    }
}

fn eval_or(lv: Value, rv: Value) -> Result<Value, DbError> {
    match (&lv, &rv) {
        (Value::Null, Value::Null) => Ok(Value::Null),
        (Value::Null, Value::Bit(true)) => Ok(Value::Bit(true)),
        (Value::Bit(true), Value::Null) => Ok(Value::Bit(true)),
        (Value::Null, _) => Ok(Value::Null),
        (_, Value::Null) => Ok(Value::Null),
        _ => Ok(Value::Bit(truthy(&lv) || truthy(&rv))),
    }
}

pub(crate) fn compare_bool<F>(lv: Value, rv: Value, pred: F, ansi_nulls: bool) -> Value
where
    F: FnOnce(Ordering) -> bool,
{
    if lv.is_null() || rv.is_null() {
        if ansi_nulls {
            return Value::Null;
        } else if lv.is_null() && rv.is_null() {
            return Value::Bit(pred(Ordering::Equal));
        } else {
            return Value::Bit(false);
        }
    }
    Value::Bit(pred(compare_values(&lv, &rv)))
}

fn is_float_type(v: &Value) -> bool {
    matches!(v, Value::Float(_))
}

fn is_money_type(v: &Value) -> bool {
    matches!(v, Value::Money(_) | Value::SmallMoney(_))
}

fn extract_money_as_i128(v: &Value) -> Result<i128, DbError> {
    match v {
        Value::Money(r) => Ok(*r),
        Value::SmallMoney(r) => Ok(*r as i128),
        Value::Int(v) => Ok(*v as i128 * 10000),
        Value::BigInt(v) => (*v as i128)
            .checked_mul(10000)
            .ok_or_else(|| overflow_err("money")),
        Value::TinyInt(v) => Ok(*v as i128 * 10000),
        Value::SmallInt(v) => Ok(*v as i128 * 10000),
        Value::Bit(b) => Ok(if *b { 10000 } else { 0 }),
        Value::Decimal(raw, scale) => Ok(super::value_helpers::rescale_raw(*raw, *scale, 4)),
        Value::Float(v) => Ok((f64::from_bits(*v) * 10000.0) as i128),
        _ => Err(DbError::Execution(format!(
            "cannot convert {:?} to money",
            v.data_type()
        ))),
    }
}

fn eval_bitwise_and(lv: Value, rv: Value) -> Result<Value, DbError> {
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    let a = to_i64(&lv)?;
    let b = to_i64(&rv)?;
    Ok(Value::BigInt(a & b))
}

fn eval_bitwise_or(lv: Value, rv: Value) -> Result<Value, DbError> {
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    let a = to_i64(&lv)?;
    let b = to_i64(&rv)?;
    Ok(Value::BigInt(a | b))
}

fn eval_bitwise_xor(lv: Value, rv: Value) -> Result<Value, DbError> {
    if lv.is_null() || rv.is_null() {
        return Ok(Value::Null);
    }
    let a = to_i64(&lv)?;
    let b = to_i64(&rv)?;
    Ok(Value::BigInt(a ^ b))
}

fn divide_by_zero(arithabort: bool, ansi_warnings: bool) -> Result<Value, DbError> {
    if arithabort || ansi_warnings {
        Err(DbError::divide_by_zero())
    } else {
        Ok(Value::Null)
    }
}

fn eval_bitwise_not(val: Value) -> Result<Value, DbError> {
    match val {
        Value::Null => Ok(Value::Null),
        Value::Bit(b) => Ok(Value::Bit(!b)),
        Value::TinyInt(v) => Ok(Value::TinyInt(!v)),
        Value::SmallInt(v) => Ok(Value::SmallInt(!v)),
        Value::Int(v) => Ok(Value::Int(!v)),
        Value::BigInt(v) => Ok(Value::BigInt(!v)),
        other => {
            let a = to_i64(&other)?;
            Ok(Value::BigInt(!a))
        }
    }
}

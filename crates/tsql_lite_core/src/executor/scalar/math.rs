use crate::ast::Expr;
use crate::catalog::Catalog;
use crate::error::DbError;
use crate::storage::Storage;
use crate::types::Value;

use super::super::clock::Clock;
use super::super::context::ExecutionContext;
use super::super::evaluator::eval_expr;
use super::super::model::ContextTable;
use super::super::value_helpers::value_to_f64;

#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_math_unary<F>(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
    name: &str,
    func: F,
) -> Result<Value, DbError>
where
    F: Fn(f64) -> f64,
{
    if args.len() != 1 {
        return Err(DbError::Execution(format!("{} expects 1 argument", name)));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if val.is_null() {
        return Ok(Value::Null);
    }

    match &val {
        Value::Decimal(_, scale) => {
            let f = value_to_f64(&val)?;
            let result = func(f);
            let result_raw = (result * 10f64.powi(*scale as i32)).round() as i128;
            Ok(Value::Decimal(result_raw, *scale))
        }
        Value::Float(bits) => {
            let f = f64::from_bits(*bits);
            let result = func(f);
            Ok(Value::Float(result.to_bits()))
        }
        Value::Int(v) => {
            let f = *v as f64;
            let result = func(f);
            let raw = (result * 1000000.0).round() as i128;
            Ok(Value::Decimal(raw, 6))
        }
        Value::BigInt(v) => {
            let f = *v as f64;
            let result = func(f);
            let raw = (result * 1000000.0).round() as i128;
            Ok(Value::Decimal(raw, 6))
        }
        Value::TinyInt(v) => {
            let f = *v as f64;
            let result = func(f);
            let raw = (result * 1000000.0).round() as i128;
            Ok(Value::Decimal(raw, 6))
        }
        Value::SmallInt(v) => {
            let f = *v as f64;
            let result = func(f);
            let raw = (result * 1000000.0).round() as i128;
            Ok(Value::Decimal(raw, 6))
        }
        _ => {
            let f = value_to_f64(&val)?;
            let result = func(f);
            Ok(Value::Float(result.to_bits()))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_math_unary_float<F>(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
    name: &str,
    func: F,
) -> Result<Value, DbError>
where
    F: Fn(f64) -> f64,
{
    if args.len() != 1 {
        return Err(DbError::Execution(format!("{} expects 1 argument", name)));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if val.is_null() {
        return Ok(Value::Null);
    }
    let f = value_to_f64(&val)?;
    let result = func(f);
    Ok(Value::Float(result.to_bits()))
}

pub(crate) fn eval_round(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.is_empty() || args.len() > 3 {
        return Err(DbError::Execution(
            "ROUND expects 1, 2, or 3 arguments".into(),
        ));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let precision = if args.len() >= 2 {
        let p = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
        if p.is_null() {
            return Ok(Value::Null);
        }
        match p.to_integer_i64() {
            Some(v) => v.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            None => {
                return Err(DbError::Execution(
                    "ROUND precision must be an integer".into(),
                ))
            }
        }
    } else {
        0
    };
    let truncate = if args.len() == 3 {
        let f_arg = eval_expr(&args[2], row, ctx, catalog, storage, clock)?;
        if f_arg.is_null() {
            false
        } else {
            match f_arg.to_integer_i64() {
                Some(v) => v != 0,
                None => {
                    return Err(DbError::Execution(
                        "ROUND function parameter must be an integer".into(),
                    ))
                }
            }
        }
    } else {
        false
    };

    if val.is_null() {
        return Ok(Value::Null);
    }

    let round_i128 = |raw: i128, drop_digits: i64, ty_name: &str| -> Result<i128, DbError> {
        if drop_digits <= 0 {
            return Ok(raw);
        }
        if drop_digits >= 39 {
            return Ok(0);
        }
        let divisor = 10_i128.pow(drop_digits as u32);
        let mut quot = raw / divisor;
        let rem = raw % divisor;
        if !truncate && rem.unsigned_abs() >= (divisor / 2) as u128 {
            if raw >= 0 {
                quot += 1;
            } else {
                quot -= 1;
            }
        }
        quot.checked_mul(divisor).ok_or_else(|| DbError::Custom {
            class: 16,
            number: 8115,
            message: format!("Arithmetic overflow error converting expression to data type {ty_name}."),
        })
    };

    match &val {
        Value::Decimal(raw, scale) => {
            let drop_digits = (*scale as i64) - (precision as i64);
            let result_raw = round_i128(*raw, drop_digits, "numeric")?;
            Ok(Value::Decimal(result_raw, *scale))
        }
        Value::Money(raw) => {
            let drop_digits = 4i64 - (precision as i64);
            let result_raw = round_i128(*raw, drop_digits, "money")?;
            Ok(Value::Money(result_raw))
        }
        Value::SmallMoney(raw) => {
            let drop_digits = 4i64 - (precision as i64);
            let result_raw = round_i128(*raw as i128, drop_digits, "smallmoney")?;
            let narrowed = i64::try_from(result_raw).map_err(|_| DbError::Custom {
                class: 16,
                number: 8115,
                message: "Arithmetic overflow error converting expression to data type smallmoney."
                    .into(),
            })?;
            Ok(Value::SmallMoney(narrowed))
        }
        Value::TinyInt(v) => {
            let result_raw = round_i128(*v as i128, -(precision as i64), "int")?;
            let narrowed = i32::try_from(result_raw).map_err(|_| DbError::Custom {
                class: 16,
                number: 8115,
                message: "Arithmetic overflow error converting expression to data type int.".into(),
            })?;
            Ok(Value::Int(narrowed))
        }
        Value::SmallInt(v) => {
            let result_raw = round_i128(*v as i128, -(precision as i64), "int")?;
            let narrowed = i32::try_from(result_raw).map_err(|_| DbError::Custom {
                class: 16,
                number: 8115,
                message: "Arithmetic overflow error converting expression to data type int.".into(),
            })?;
            Ok(Value::Int(narrowed))
        }
        Value::Int(v) => {
            let result_raw = round_i128(*v as i128, -(precision as i64), "int")?;
            let narrowed = i32::try_from(result_raw).map_err(|_| DbError::Custom {
                class: 16,
                number: 8115,
                message: "Arithmetic overflow error converting expression to data type int.".into(),
            })?;
            Ok(Value::Int(narrowed))
        }
        Value::BigInt(v) => {
            let result_raw = round_i128(*v as i128, -(precision as i64), "bigint")?;
            let narrowed = i64::try_from(result_raw).map_err(|_| DbError::Custom {
                class: 16,
                number: 8115,
                message: "Arithmetic overflow error converting expression to data type bigint."
                    .into(),
            })?;
            Ok(Value::BigInt(narrowed))
        }
        Value::Float(bits) => {
            let f = f64::from_bits(*bits);
            let multiplier = 10f64.powi(precision);
            let rounded = if truncate {
                (f * multiplier).trunc() / multiplier
            } else {
                (f * multiplier).round() / multiplier
            };
            Ok(Value::Float(rounded.to_bits()))
        }
        _ => Err(DbError::Execution(
            "ROUND requires a numeric argument".into(),
        )),
    }
}

pub(crate) fn eval_abs(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution("ABS expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if val.is_null() {
        return Ok(Value::Null);
    }
    match &val {
        Value::TinyInt(v) => Ok(Value::Int(*v as i32)),
        Value::SmallInt(v) => Ok(Value::Int((*v as i32).abs())),
        Value::Int(v) => v.checked_abs().map(Value::Int).ok_or_else(|| {
            DbError::Custom {
                class: 16,
                number: 8115,
                message: "Arithmetic overflow error converting expression to data type int.".into(),
            }
        }),
        Value::BigInt(v) => v.checked_abs().map(Value::BigInt).ok_or_else(|| {
            DbError::Custom {
                class: 16,
                number: 8115,
                message: "Arithmetic overflow error converting expression to data type bigint.".into(),
            }
        }),
        Value::Decimal(raw, scale) => raw
            .checked_abs()
            .map(|r| Value::Decimal(r, *scale))
            .ok_or_else(|| {
                DbError::Custom {
                    class: 16,
                    number: 8115,
                    message: "Arithmetic overflow error converting expression to data type numeric.".into(),
                }
            }),
        Value::Float(bits) => Ok(Value::Float((f64::from_bits(*bits).abs()).to_bits())),
        Value::Money(v) => {
            if *v == i64::MIN as i128 {
                Err(DbError::Custom {
                    class: 16,
                    number: 8115,
                    message: "Arithmetic overflow error converting expression to data type money.".into(),
                })
            } else {
                v.checked_abs().map(Value::Money).ok_or_else(|| {
                    DbError::Execution(
                        "Arithmetic overflow error converting expression to data type money."
                            .into(),
                    )
                })
            }
        }
        Value::SmallMoney(v) => {
            if *v == i32::MIN as i64 {
                Err(DbError::Execution(
                    "Arithmetic overflow error converting expression to data type smallmoney."
                        .into(),
                ))
            } else {
                v.checked_abs().map(Value::SmallMoney).ok_or_else(|| {
                    DbError::Execution(
                        "Arithmetic overflow error converting expression to data type smallmoney."
                            .into(),
                    )
                })
            }
        }
        _ => {
            let f = value_to_f64(&val)?;
            Ok(Value::Float(f.abs().to_bits()))
        }
    }
}

pub(crate) fn eval_power(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution("POWER expects 2 arguments".into()));
    }
    let base = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let exponent = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;

    if base.is_null() || exponent.is_null() {
        return Ok(Value::Null);
    }

    let b = value_to_f64(&base)?;
    let e = value_to_f64(&exponent)?;
    if b == 0.0 && e < 0.0 {
        return Err(DbError::Execution(
            "Divide by zero error encountered.".into(),
        ));
    }
    if b < 0.0 && e.fract() != 0.0 {
        return Err(DbError::Custom {
            class: 16,
            number: 3623,
            message: "An invalid floating point operation occurred.".into(),
        });
    }
    let result = b.powf(e);
    if !result.is_finite() {
        return Err(DbError::Custom {
            class: 16,
            number: 8115,
            message: "Arithmetic overflow error converting expression to data type float.".into(),
        });
    }
    match &base {
        Value::Int(_) | Value::SmallInt(_) | Value::TinyInt(_) => {
            if result < i32::MIN as f64 || result > i32::MAX as f64 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 232,
                    message: format!(
                        "Arithmetic overflow error for type int, value = {:.6}.",
                        result
                    ),
                });
            }
            Ok(Value::Int(result.trunc() as i32))
        }
        Value::BigInt(_) => {
            if result < i64::MIN as f64 || result >= 9223372036854775808.0 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 232,
                    message: format!(
                        "Arithmetic overflow error for type bigint, value = {:.6}.",
                        result
                    ),
                });
            }
            Ok(Value::BigInt(result.trunc() as i64))
        }
        _ => Ok(Value::Float(result.to_bits())),
    }
}

pub(crate) fn eval_sqrt(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution("SQRT expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;

    if val.is_null() {
        return Ok(Value::Null);
    }

    let f = value_to_f64(&val)?;
    if f < 0.0 {
        return Err(DbError::Custom {
            class: 16,
            number: 3623,
            message: "An invalid floating point operation occurred.".into(),
        });
    }
    let result = f.sqrt();
    Ok(Value::Float(result.to_bits()))
}

pub(crate) fn eval_sign(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution("SIGN expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;

    if val.is_null() {
        return Ok(Value::Null);
    }

    let f = value_to_f64(&val)?;
    let result: f64 = if f > 0.0 {
        1.0
    } else if f < 0.0 {
        -1.0
    } else {
        0.0
    };
    Ok(Value::Float(result.to_bits()))
}

pub(crate) fn eval_checksum(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.is_empty() {
        return Err(DbError::Execution(
            "CHECKSUM requires at least one argument".into(),
        ));
    }
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    for arg in args {
        let val = eval_expr(arg, row, ctx, catalog, storage, clock)?;
        match val {
            Value::Null => {
                0i64.hash(&mut hasher);
            }
            Value::Bit(v) => {
                v.hash(&mut hasher);
            }
            Value::TinyInt(v) => {
                v.hash(&mut hasher);
            }
            Value::SmallInt(v) => {
                v.hash(&mut hasher);
            }
            Value::Int(v) => {
                v.hash(&mut hasher);
            }
            Value::BigInt(v) => {
                v.hash(&mut hasher);
            }
            Value::Float(v) => {
                v.hash(&mut hasher);
            }
            _ => {
                val.to_string_value().hash(&mut hasher);
            }
        }
    }
    let hash = hasher.finish();
    // CHECKSUM returns INT in SQL Server
    Ok(Value::Int((hash as i64) as i32))
}

pub(crate) fn eval_atn2(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution("ATN2 expects 2 arguments".into()));
    }
    let y = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let x = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if y.is_null() || x.is_null() {
        return Ok(Value::Null);
    }
    let yf = value_to_f64(&y)?;
    let xf = value_to_f64(&x)?;
    if yf == 0.0 && xf == 0.0 {
        return Err(DbError::Custom {
            class: 16,
            number: 3623,
            message: "An invalid floating point operation occurred.".into(),
        });
    }
    Ok(Value::Float(yf.atan2(xf).to_bits()))
}

pub(crate) fn eval_log(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.is_empty() || args.len() > 2 {
        return Err(DbError::Execution("LOG expects 1 or 2 arguments".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if val.is_null() {
        return Ok(Value::Null);
    }
    let f = value_to_f64(&val)?;
    let result = if args.len() == 2 {
        let base_val = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
        if base_val.is_null() {
            return Ok(Value::Null);
        }
        let base = value_to_f64(&base_val)?;
        if f <= 0.0 || base <= 0.0 || base == 1.0 {
            return Err(DbError::Custom {
                class: 16,
                number: 3623,
                message: "An invalid floating point operation occurred.".into(),
            });
        }
        f.log(base)
    } else {
        if f <= 0.0 {
            return Err(DbError::Custom {
                class: 16,
                number: 3623,
                message: "An invalid floating point operation occurred.".into(),
            });
        }
        f.ln()
    };
    if !result.is_finite() {
        return Err(DbError::Custom {
            class: 16,
            number: 3623,
            message: "An invalid floating point operation occurred.".into(),
        });
    }
    Ok(Value::Float(result.to_bits()))
}

pub(crate) fn eval_pi(
    args: &[Expr],
    _row: &[ContextTable],
    _ctx: &mut ExecutionContext,
    _catalog: &dyn Catalog,
    _storage: &dyn Storage,
    _clock: &dyn Clock,
) -> Result<Value, DbError> {
    if !args.is_empty() {
        return Err(DbError::Execution("PI expects no arguments".into()));
    }
    Ok(Value::Float(std::f64::consts::PI.to_bits()))
}

pub(crate) fn eval_ceiling(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    eval_math_unary(args, row, ctx, catalog, storage, clock, "CEILING", |f| {
        f.ceil()
    })
}

pub(crate) fn eval_floor(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    eval_math_unary(args, row, ctx, catalog, storage, clock, "FLOOR", |f| {
        f.floor()
    })
}

pub(crate) fn eval_square(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    eval_math_unary(args, row, ctx, catalog, storage, clock, "SQUARE", |f| f * f)
}

pub(crate) fn eval_exp(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution("EXP expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if val.is_null() {
        return Ok(Value::Null);
    }
    let f = value_to_f64(&val)?;
    let result = f.exp();
    if !result.is_finite() {
        return Err(DbError::Custom {
            class: 16,
            number: 8115,
            message: "Arithmetic overflow error converting expression to data type float.".into(),
        });
    }
    Ok(Value::Float(result.to_bits()))
}

pub(crate) fn eval_log10(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution("LOG10 expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if val.is_null() {
        return Ok(Value::Null);
    }
    let f = value_to_f64(&val)?;
    if f <= 0.0 {
        return Err(DbError::Custom {
            class: 16,
            number: 3623,
            message: "An invalid floating point operation occurred.".into(),
        });
    }
    let result = f.log10();
    if !result.is_finite() {
        return Err(DbError::Custom {
            class: 16,
            number: 3623,
            message: "An invalid floating point operation occurred.".into(),
        });
    }
    Ok(Value::Float(result.to_bits()))
}

pub(crate) fn eval_sin(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    eval_math_unary_float(args, row, ctx, catalog, storage, clock, "SIN", |f| f.sin())
}

pub(crate) fn eval_cos(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    eval_math_unary_float(args, row, ctx, catalog, storage, clock, "COS", |f| f.cos())
}

pub(crate) fn eval_tan(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    eval_math_unary_float(args, row, ctx, catalog, storage, clock, "TAN", |f| f.tan())
}

pub(crate) fn eval_asin(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution("ASIN expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if val.is_null() {
        return Ok(Value::Null);
    }
    let f = value_to_f64(&val)?;
    if !(-1.0..=1.0).contains(&f) {
        return Err(DbError::Custom {
            class: 16,
            number: 3623,
            message: "An invalid floating point operation occurred.".into(),
        });
    }
    Ok(Value::Float(f.asin().to_bits()))
}

pub(crate) fn eval_acos(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution("ACOS expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if val.is_null() {
        return Ok(Value::Null);
    }
    let f = value_to_f64(&val)?;
    if !(-1.0..=1.0).contains(&f) {
        return Err(DbError::Custom {
            class: 16,
            number: 3623,
            message: "An invalid floating point operation occurred.".into(),
        });
    }
    Ok(Value::Float(f.acos().to_bits()))
}

pub(crate) fn eval_atan(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    eval_math_unary_float(args, row, ctx, catalog, storage, clock, "ATAN", |f| {
        f.atan()
    })
}

pub(crate) fn eval_cot(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution("COT expects 1 argument".into()));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if val.is_null() {
        return Ok(Value::Null);
    }
    let f = value_to_f64(&val)?;
    let t = f.tan();
    if f == 0.0 || t == 0.0 || !(1.0 / t).is_finite() {
        return Err(DbError::Custom {
            class: 16,
            number: 3623,
            message: "An invalid floating point operation occurred.".into(),
        });
    }
    Ok(Value::Float((1.0 / t).to_bits()))
}

pub(crate) fn eval_degrees(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    eval_angle_conv(args, row, ctx, catalog, storage, clock, "DEGREES", |f| {
        f.to_degrees()
    })
}

pub(crate) fn eval_radians(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    eval_angle_conv(args, row, ctx, catalog, storage, clock, "RADIANS", |f| {
        f.to_radians()
    })
}

#[allow(clippy::too_many_arguments)]
fn eval_angle_conv(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
    name: &str,
    op: impl FnOnce(f64) -> f64,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution(format!("{name} expects 1 argument")));
    }
    let val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if val.is_null() {
        return Ok(Value::Null);
    }
    let f = value_to_f64(&val)?;
    let out = op(f);
    match val {
        Value::TinyInt(_) | Value::SmallInt(_) | Value::Int(_) => Ok(Value::Int(out as i32)),
        Value::BigInt(_) => Ok(Value::BigInt(out as i64)),
        _ => Ok(Value::Float(out.to_bits())),
    }
}

pub(crate) fn eval_rand(
    _args: &[Expr],
    _row: &[ContextTable],
    ctx: &mut ExecutionContext,
    _catalog: &dyn Catalog,
    _storage: &dyn Storage,
    _clock: &dyn Clock,
) -> Result<Value, DbError> {
    use super::system::random::deterministic_rand;
    let val = deterministic_rand(&mut *ctx.session.random_state);
    Ok(Value::Float(val.to_bits()))
}

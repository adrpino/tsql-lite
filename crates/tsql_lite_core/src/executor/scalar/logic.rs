use crate::ast::Expr;
use crate::catalog::Catalog;
use crate::error::DbError;
use crate::storage::Storage;
use crate::types::Value;

use super::super::clock::Clock;
use super::super::context::ExecutionContext;
use super::super::evaluator::eval_expr;
use super::super::model::ContextTable;

pub(crate) fn eval_coalesce(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() < 2 {
        return Err(DbError::Custom {
            class: 15,
            number: 102,
            message: "Incorrect syntax near ')'.".into(),
        });
    }
    if args.iter().all(|a| matches!(a, Expr::Null)) {
        return Err(DbError::Custom {
            class: 16,
            number: 4127,
            message: "At least one of the arguments to COALESCE must be an expression that is not the NULL constant.".into(),
        });
    }
    let mut chosen = Value::Null;
    for arg in args {
        let val = eval_expr(arg, row, ctx, catalog, storage, clock)?;
        if !val.is_null() {
            chosen = val;
            break;
        }
    }
    if chosen.is_null() {
        return Ok(Value::Null);
    }
    // SQL Server COALESCE returns the highest-precedence data type among all arguments;
    // promote both string fallbacks (e.g. '' or '10') and lower-precedence numeric values
    // (e.g. INT when another arg is DECIMAL/FLOAT/MONEY) to that highest numeric type.
    if matches!(
        chosen,
        Value::Char(_)
            | Value::VarChar(_)
            | Value::NChar(_)
            | Value::NVarChar(_)
            | Value::Bit(_)
            | Value::TinyInt(_)
            | Value::SmallInt(_)
            | Value::Int(_)
            | Value::BigInt(_)
            | Value::Decimal(_, _)
            | Value::Money(_)
            | Value::SmallMoney(_)
    ) {
        if let Some(target_ty) = highest_numeric_arg_type(args, row, ctx) {
            let effective_ty = match chosen.data_type() {
                Some(ref chosen_ty) if is_numeric_data_type(chosen_ty) => {
                    crate::types::type_precedence_join(chosen_ty, &target_ty)
                }
                _ => target_ty,
            };
            if chosen.data_type().as_ref() != Some(&effective_ty) {
                return crate::executor::value_ops::coerce_value_to_type_with_dateformat(
                    chosen,
                    &effective_ty,
                    &ctx.options.dateformat,
                );
            }
        }
    }
    Ok(chosen)
}

fn is_numeric_data_type(ty: &crate::types::DataType) -> bool {
    matches!(
        ty,
        crate::types::DataType::Bit
            | crate::types::DataType::TinyInt
            | crate::types::DataType::SmallInt
            | crate::types::DataType::Int
            | crate::types::DataType::BigInt
            | crate::types::DataType::Decimal { .. }
            | crate::types::DataType::Money
            | crate::types::DataType::SmallMoney
            | crate::types::DataType::Float
    )
}

fn highest_numeric_arg_type(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &ExecutionContext,
) -> Option<crate::types::DataType> {
    let mut best: Option<crate::types::DataType> = None;
    for arg in args {
        let arg_ty = match arg {
            Expr::Integer(_) => Some(crate::types::DataType::Int),
            Expr::FloatLiteral(s) if s.contains('e') || s.contains('E') => {
                Some(crate::types::DataType::Float)
            }
            Expr::FloatLiteral(s) => {
                let (p, sc) = crate::executor::decimal_precision::decimal_literal_precision(s)?;
                Some(crate::types::DataType::Decimal {
                    precision: p,
                    scale: sc,
                })
            }
            other => declared_first_arg_type(other, row, ctx),
        };
        if let Some(ty) = arg_ty {
            if matches!(
                ty,
                crate::types::DataType::Bit
                    | crate::types::DataType::TinyInt
                    | crate::types::DataType::SmallInt
                    | crate::types::DataType::Int
                    | crate::types::DataType::BigInt
                    | crate::types::DataType::Decimal { .. }
                    | crate::types::DataType::Money
                    | crate::types::DataType::SmallMoney
                    | crate::types::DataType::Float
            ) {
                best = Some(match best {
                    None => ty,
                    Some(prev) => crate::types::type_precedence_join(&prev, &ty),
                });
            }
        }
    }
    best
}

fn declared_first_arg_type(
    expr: &Expr,
    row: &[ContextTable],
    ctx: &ExecutionContext,
) -> Option<crate::types::DataType> {
    match expr {
        Expr::Cast { target, .. }
        | Expr::TryCast { target, .. }
        | Expr::Convert { target, .. }
        | Expr::TryConvert { target, .. } => Some(
            crate::executor::type_mapping::data_type_spec_to_runtime(target),
        ),
        Expr::Identifier(name) if name.starts_with('@') => ctx
            .session
            .variables
            .get(&name.to_uppercase())
            .map(|(ty, _)| ty.clone()),
        Expr::FunctionCall { name, args, .. }
            if (name.eq_ignore_ascii_case("SUM")
                || name.eq_ignore_ascii_case("AVG")
                || name.eq_ignore_ascii_case("MIN")
                || name.eq_ignore_ascii_case("MAX"))
                && args.len() == 1 =>
        {
            declared_first_arg_type(&args[0], row, ctx)
        }
        Expr::Identifier(col) => row.iter().find_map(|ct| {
            ct.table
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(col))
                .map(|c| c.data_type.clone())
        }),
        Expr::QualifiedIdentifier(parts) if parts.len() >= 2 => {
            let col = parts.last().unwrap();
            let qual = &parts[parts.len() - 2];
            row.iter().find_map(|ct| {
                if ct.matches_qualifier(qual) {
                    ct.table
                        .columns
                        .iter()
                        .find(|c| c.name.eq_ignore_ascii_case(col))
                        .map(|c| c.data_type.clone())
                } else {
                    None
                }
            })
        }
        _ => None,
    }
}

pub(crate) fn eval_isnull(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution("ISNULL expects 2 arguments".into()));
    }
    let left = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if !left.is_null() {
        return Ok(left);
    }
    let right = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if right.is_null() {
        return Ok(Value::Null);
    }
    // SQL Server ISNULL returns the data type and length of check_expression (1st arg),
    // silently truncating replacement_value when check_expression has a bounded string/binary type.
    if let Some(target_ty) = declared_first_arg_type(&args[0], row, ctx) {
        match target_ty {
            crate::types::DataType::Char { len } if len > 0 && len < u16::MAX => {
                let s: String = right.to_string_value().chars().take(len as usize).collect();
                return Ok(Value::Char(s));
            }
            crate::types::DataType::VarChar { max_len } if max_len > 0 && max_len < u16::MAX => {
                let s: String = right
                    .to_string_value()
                    .chars()
                    .take(max_len as usize)
                    .collect();
                return Ok(Value::VarChar(s));
            }
            crate::types::DataType::NChar { len } if len > 0 && len < u16::MAX => {
                let s: String = right.to_string_value().chars().take(len as usize).collect();
                return Ok(Value::NChar(s));
            }
            crate::types::DataType::NVarChar { max_len } if max_len > 0 && max_len < u16::MAX => {
                let s: String = right
                    .to_string_value()
                    .chars()
                    .take(max_len as usize)
                    .collect();
                return Ok(Value::NVarChar(s));
            }
            crate::types::DataType::Binary { len } if len > 0 && len < u16::MAX => {
                if let Value::Binary(mut b) | Value::VarBinary(mut b) = right {
                    b.truncate(len as usize);
                    return Ok(Value::Binary(b));
                }
            }
            crate::types::DataType::VarBinary { max_len } if max_len > 0 && max_len < u16::MAX => {
                if let Value::Binary(mut b) | Value::VarBinary(mut b) = right {
                    b.truncate(max_len as usize);
                    return Ok(Value::VarBinary(b));
                }
            }
            crate::types::DataType::TinyInt
            | crate::types::DataType::SmallInt
            | crate::types::DataType::Int
            | crate::types::DataType::BigInt
            | crate::types::DataType::Bit
            | crate::types::DataType::Float
            | crate::types::DataType::Decimal { .. }
            | crate::types::DataType::Money
            | crate::types::DataType::SmallMoney => {
                let is_str = matches!(
                    right,
                    Value::Char(_) | Value::VarChar(_) | Value::NChar(_) | Value::NVarChar(_)
                );
                let coerced = crate::executor::value_ops::coerce_value_to_type_with_dateformat(
                    right,
                    &target_ty,
                    &ctx.options.dateformat,
                );
                return match coerced {
                    Ok(v) => Ok(v),
                    Err(_) if is_str => match target_ty {
                        crate::types::DataType::BigInt => Err(DbError::Custom {
                            class: 16,
                            number: 8114,
                            message: "Error converting data type varchar to bigint.".into(),
                        }),
                        crate::types::DataType::Decimal { .. } => Err(DbError::Custom {
                            class: 16,
                            number: 8114,
                            message: "Error converting data type varchar to numeric.".into(),
                        }),
                        crate::types::DataType::Float => Err(DbError::Custom {
                            class: 16,
                            number: 8114,
                            message: "Error converting data type varchar to float.".into(),
                        }),
                        crate::types::DataType::Money | crate::types::DataType::SmallMoney => {
                            Err(DbError::Custom {
                                class: 16,
                                number: 235,
                                message: "Cannot convert a char value to money. The char value has incorrect syntax.".into(),
                            })
                        }
                        _ => coerced,
                    },
                    Err(e) => Err(e),
                };
            }
            _ => {}
        }
    }
    Ok(right)
}

fn is_iif_boolean_condition(expr: &Expr) -> bool {
    match expr {
        Expr::Binary { op, .. } => matches!(
            op,
            crate::ast::BinaryOp::Eq
                | crate::ast::BinaryOp::NotEq
                | crate::ast::BinaryOp::Lt
                | crate::ast::BinaryOp::Lte
                | crate::ast::BinaryOp::Gt
                | crate::ast::BinaryOp::Gte
                | crate::ast::BinaryOp::And
                | crate::ast::BinaryOp::Or
        ),
        Expr::Unary {
            op: crate::ast::UnaryOp::Not,
            ..
        }
        | Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::Between { .. }
        | Expr::Like { .. }
        | Expr::InList { .. }
        | Expr::InSubquery { .. }
        | Expr::Exists { .. } => true,
        _ => false,
    }
}

pub(crate) fn eval_iif(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 3 {
        return Err(DbError::Execution("IIF expects 3 arguments".into()));
    }
    if !is_iif_boolean_condition(&args[0]) {
        return Err(DbError::Custom {
            class: 15,
            number: 4145,
            message: "An expression of non-boolean type specified in a context where a condition is expected.".into(),
        });
    }
    if matches!(args[1], Expr::Null) && matches!(args[2], Expr::Null) {
        return Err(DbError::Custom {
            class: 15,
            number: 8133,
            message: "At least one of the result expressions in a CASE specification must be an expression other than the NULL constant.".into(),
        });
    }
    let condition = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let is_true = match condition {
        Value::Bit(b) => b,
        Value::Null => false,
        Value::Int(v) => v != 0,
        Value::BigInt(v) => v != 0,
        Value::TinyInt(v) => v != 0,
        Value::SmallInt(v) => v != 0,
        _ => {
            return Err(DbError::Custom {
                class: 15,
                number: 4145,
                message: "An expression of non-boolean type specified in a context where a condition is expected.".into(),
            });
        }
    };
    if is_true {
        eval_expr(&args[1], row, ctx, catalog, storage, clock)
    } else {
        eval_expr(&args[2], row, ctx, catalog, storage, clock)
    }
}

pub(crate) fn eval_nullif(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution("NULLIF expects 2 arguments".into()));
    }
    if matches!(args[0], Expr::Null) {
        return Err(DbError::Custom {
            class: 16,
            number: 4151,
            message: "The type of the first argument to NULLIF cannot be the NULL constant because the type of the first argument has to be known.".to_string(),
        });
    }
    let left = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let right = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if left.is_null() {
        return Ok(Value::Null);
    }
    if !right.is_null()
        && crate::executor::value_ops::compare_values(&left, &right) == std::cmp::Ordering::Equal
    {
        Ok(Value::Null)
    } else {
        Ok(left)
    }
}

pub(crate) fn eval_choose(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() < 2 {
        return Err(DbError::Execution(
            "CHOOSE expects at least 2 arguments".into(),
        ));
    }
    let index_val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let idx = index_val.to_integer_i64().unwrap_or(0);
    if idx < 1 || idx as usize > args.len() - 1 {
        return Ok(Value::Null);
    }
    eval_expr(&args[idx as usize], row, ctx, catalog, storage, clock)
}

pub(crate) fn eval_greatest(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.is_empty() {
        return Err(DbError::Execution(
            "GREATEST requires at least 1 argument".into(),
        ));
    }
    let mut best: Option<Value> = None;
    for arg in args {
        let val = eval_expr(arg, row, ctx, catalog, storage, clock)?;
        if val.is_null() {
            continue;
        }
        match &best {
            None => best = Some(val),
            Some(cur)
                if crate::executor::value_ops::compare_values(&val, cur)
                    == std::cmp::Ordering::Greater =>
            {
                best = Some(val);
            }
            Some(_) => {}
        }
    }
    Ok(best.unwrap_or(Value::Null))
}

pub(crate) fn eval_least(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.is_empty() {
        return Err(DbError::Execution(
            "LEAST requires at least 1 argument".into(),
        ));
    }
    let mut best: Option<Value> = None;
    for arg in args {
        let val = eval_expr(arg, row, ctx, catalog, storage, clock)?;
        if val.is_null() {
            continue;
        }
        match &best {
            None => best = Some(val),
            Some(cur)
                if crate::executor::value_ops::compare_values(&val, cur)
                    == std::cmp::Ordering::Less =>
            {
                best = Some(val);
            }
            Some(_) => {}
        }
    }
    Ok(best.unwrap_or(Value::Null))
}

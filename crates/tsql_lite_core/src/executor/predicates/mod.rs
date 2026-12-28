mod like;
mod subquery;
mod subquery_cache;

pub(crate) use like::{eval_like, like_match_default};
pub(crate) use subquery::{
    eval_exists, eval_in_subquery, eval_quantified_subquery, eval_scalar_subquery,
    execute_apply_subquery_cached,
};

use std::cmp::Ordering;

use crate::ast::{Expr, WhenClause};
use crate::catalog::Catalog;
use crate::error::DbError;
use crate::storage::Storage;
use crate::types::Value;

use super::clock::Clock;
use super::context::ExecutionContext;
use super::evaluator::eval_expr;
use super::model::ContextTable;
use super::value_ops::{compare_values, truthy};

#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_case(
    operand: Option<&Expr>,
    when_clauses: &[WhenClause],
    else_result: Option<&Expr>,
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let operand_val = match operand {
        Some(e) => Some(eval_expr(e, row, ctx, catalog, storage, clock)?),
        None => None,
    };

    let check_all_null = || -> Result<(), DbError> {
        let all_null = when_clauses.iter().all(|c| matches!(c.result, Expr::Null))
            && else_result.is_none_or(|e| matches!(e, Expr::Null));
        if all_null {
            Err(DbError::Custom {
                class: 15,
                number: 8133,
                message: "At least one of the result expressions in a CASE specification must be an expression other than the NULL constant.".into(),
            })
        } else {
            Ok(())
        }
    };

    for clause in when_clauses {
        let match_found = if let Some(ref op_val) = operand_val {
            let when_val = eval_expr(&clause.condition, row, ctx, catalog, storage, clock)?;
            if op_val.is_null() || when_val.is_null() {
                !ctx.metadata.ansi_nulls && op_val.is_null() && when_val.is_null()
            } else {
                compare_values(op_val, &when_val) == Ordering::Equal
            }
        } else {
            let cond = eval_expr(&clause.condition, row, ctx, catalog, storage, clock)?;
            truthy(&cond)
        };

        if match_found {
            if matches!(clause.result, Expr::Null) {
                check_all_null()?;
                return Ok(Value::Null);
            }
            return eval_expr(&clause.result, row, ctx, catalog, storage, clock);
        }
    }

    match else_result {
        Some(Expr::Null) => {
            check_all_null()?;
            Ok(Value::Null)
        }
        Some(expr) => eval_expr(expr, row, ctx, catalog, storage, clock),
        None => {
            check_all_null()?;
            Ok(Value::Null)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_in_list(
    in_expr: &Expr,
    list: &[Expr],
    negated: bool,
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let val = eval_expr(in_expr, row, ctx, catalog, storage, clock)?;
    if list.is_empty() {
        return Ok(Value::Bit(negated));
    }
    if val.is_null() {
        return Ok(Value::Null);
    }
    let lhs_col = super::collation::expr_collation(in_expr);
    let mut has_null = false;
    for item in list {
        let item_val = eval_expr(item, row, ctx, catalog, storage, clock)?;
        if item_val.is_null() {
            has_null = true;
            continue;
        }
        let col_flags = lhs_col.or_else(|| super::collation::expr_collation(item));
        let matched = match col_flags {
            Some(flags) => {
                super::collation::compare_values_with_collation(&val, &item_val, flags)
                    == Ordering::Equal
            }
            None => compare_values(&val, &item_val) == Ordering::Equal,
        };
        if matched {
            return Ok(Value::Bit(!negated));
        }
    }
    if has_null {
        return Ok(Value::Null);
    }
    Ok(Value::Bit(negated))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_between(
    between_expr: &Expr,
    low: &Expr,
    high: &Expr,
    negated: bool,
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let val = eval_expr(between_expr, row, ctx, catalog, storage, clock)?;
    if val.is_null() {
        return Ok(Value::Null);
    }
    let low_val = eval_expr(low, row, ctx, catalog, storage, clock)?;
    let high_val = eval_expr(high, row, ctx, catalog, storage, clock)?;

    let col_flags = super::collation::expr_collation(between_expr)
        .or_else(|| super::collation::expr_collation(low))
        .or_else(|| super::collation::expr_collation(high));

    let ge_low = if low_val.is_null() {
        None
    } else {
        let ord = match col_flags {
            Some(flags) => super::collation::compare_values_with_collation(&val, &low_val, flags),
            None => compare_values(&val, &low_val),
        };
        Some(matches!(ord, Ordering::Greater | Ordering::Equal))
    };

    if ge_low == Some(false) {
        return Ok(Value::Bit(negated));
    }

    let le_high = if high_val.is_null() {
        None
    } else {
        let ord = match col_flags {
            Some(flags) => super::collation::compare_values_with_collation(&val, &high_val, flags),
            None => compare_values(&val, &high_val),
        };
        Some(matches!(ord, Ordering::Less | Ordering::Equal))
    };

    match (ge_low, le_high) {
        (Some(true), Some(true)) => Ok(Value::Bit(!negated)),
        (_, Some(false)) => Ok(Value::Bit(negated)),
        _ => Ok(Value::Null),
    }
}

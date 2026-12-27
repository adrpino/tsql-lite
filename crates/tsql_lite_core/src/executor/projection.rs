use std::cmp::Ordering;

use crate::ast::{Expr, OrderByExpr, SelectItem, TopSpec};
use crate::error::DbError;
use crate::types::Value;

use super::clock::Clock;
use super::context::ExecutionContext;
use super::evaluator::eval_constant_expr;
use super::model::JoinedRow;
use super::value_ops::compare_values;
use crate::catalog::Catalog;
use crate::storage::Storage;

pub fn eval_top_count(
    top: &TopSpec,
    total_rows: usize,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<usize, DbError> {
    let val = eval_constant_expr(&top.value, ctx, catalog, storage, clock)?;
    if top.percent {
        let pct = match val {
            Value::TinyInt(v) => v as f64,
            Value::SmallInt(v) => v as f64,
            Value::Int(v) => v as f64,
            Value::BigInt(v) => v as f64,
            Value::Float(bits) => f64::from_bits(bits),
            Value::Decimal(unscaled, scale) => (unscaled as f64) / 10_f64.powi(scale as i32),
            _ => {
                return Err(DbError::Execution(
                    "TOP PERCENT requires a numeric expression".into(),
                ));
            }
        };
        if !(0.0..=100.0).contains(&pct) {
            return Err(DbError::Execution(
                "PERCENT values must be between 0 and 100.".into(),
            ));
        }
        let exact = (pct / 100.0) * (total_rows as f64);
        Ok(exact.ceil().max(0.0) as usize)
    } else {
        let n_i128 = match val {
            Value::TinyInt(v) => v as i128,
            Value::SmallInt(v) => v as i128,
            Value::Int(v) => v as i128,
            Value::BigInt(v) => v as i128,
            Value::Decimal(unscaled, 0) => unscaled,
            _ => {
                return Err(DbError::Execution(
                    "TOP currently requires an integer expression".into(),
                ));
            }
        };
        if n_i128 < 0 {
            return Err(DbError::Custom {
                class: 15,
                number: 127,
                message: "A TOP N or FETCH rowcount value may not be negative.".to_string(),
            });
        }
        Ok(n_i128 as usize)
    }
}

pub fn expand_projection_columns(projection: &[SelectItem], sample: Option<&JoinedRow>) -> Vec<String> {
    let mut columns = Vec::new();
    for item in projection {
        columns.extend(expand_projection_labels(item, sample));
    }
    columns
}

pub fn expand_projection_columns_with_ctx(
    projection: &[SelectItem],
    sample: Option<&JoinedRow>,
    ctx: &crate::executor::context::ExecutionContext,
) -> Vec<String> {
    let mut columns = Vec::new();
    for item in projection {
        if let Expr::QualifiedWildcard(parts) = &item.expr {
            if let Some(table_name) = parts.last() {
                if let Some(row) = sample {
                    let local: Vec<String> = row
                        .iter()
                        .filter(|b| b.matches_qualifier(table_name))
                        .flat_map(|b| b.table.columns.iter().map(|c| c.name.clone()))
                        .collect();
                    if !local.is_empty() {
                        columns.extend(local);
                        continue;
                    }
                }
                if let Some(outer) = find_outer_qualified_binding(table_name, ctx) {
                    columns.extend(outer.table.columns.iter().map(|c| c.name.clone()));
                    continue;
                }
            }
        }
        columns.extend(expand_projection_labels(item, sample));
    }
    columns
}

fn find_outer_qualified_binding<'a>(
    table_name: &str,
    ctx: &'a crate::executor::context::ExecutionContext,
) -> Option<&'a crate::executor::model::ContextTable> {
    ctx.row
        .apply_stack
        .iter()
        .rev()
        .chain(ctx.row.outer_stack.iter().rev())
        .flat_map(|r| r.iter())
        .find(|b| b.matches_qualifier(table_name))
}

fn expand_projection_labels(item: &SelectItem, sample: Option<&JoinedRow>) -> Vec<String> {
    match &item.expr {
        Expr::Wildcard => {
            if let Some(row) = sample {
                row.iter()
                    .flat_map(|binding| binding.table.columns.iter().map(|c| c.name.clone()))
                    .collect()
            } else {
                vec!["*".to_string()]
            }
        }
        Expr::QualifiedWildcard(parts) => {
            if let Some(row) = sample {
                let table_name = match parts.last() {
                    Some(name) => name,
                    None => return vec!["*".to_string()],
                };
                row.iter()
                    .filter(|binding| binding.matches_qualifier(table_name))
                    .flat_map(|binding| binding.table.columns.iter().map(|c| c.name.clone()))
                    .collect()
            } else {
                vec![format!("{}.*", parts.join("."))]
            }
        }
        _ => vec![item.alias.clone().unwrap_or_else(|| expr_label(&item.expr))],
    }
}

pub fn validate_qualified_wildcard_prefixes(
    projection: &[SelectItem],
    sample: &JoinedRow,
) -> Result<(), DbError> {
    for item in projection {
        if let Expr::QualifiedWildcard(parts) = &item.expr {
            let Some(table_name) = parts.last() else {
                continue;
            };
            let matched = sample
                .iter()
                .any(|binding| binding.matches_qualifier(table_name));
            if !matched {
                return Err(DbError::Custom {
                    class: 15,
                    number: 107,
                    message: format!(
                        "The column prefix '{table_name}' does not match with a table name or alias name used in the query."
                    ),
                });
            }
        }
    }
    Ok(())
}

pub fn validate_qualified_wildcard_prefixes_with_ctx(
    projection: &[SelectItem],
    sample: &JoinedRow,
    ctx: &crate::executor::context::ExecutionContext,
) -> Result<(), DbError> {
    for item in projection {
        if let Expr::QualifiedWildcard(parts) = &item.expr {
            let Some(table_name) = parts.last() else {
                continue;
            };
            let matched = sample
                .iter()
                .any(|binding| binding.matches_qualifier(table_name))
                || find_outer_qualified_binding(table_name, ctx).is_some();
            if !matched {
                return Err(DbError::Custom {
                    class: 15,
                    number: 107,
                    message: format!(
                        "The column prefix '{table_name}' does not match with a table name or alias name used in the query."
                    ),
                });
            }
        }
    }
    Ok(())
}

pub fn expand_qualified_wildcard_values(row: &JoinedRow, table_name: &str) -> Vec<Value> {
    let mut values = Vec::new();
    for binding in row {
        if binding.matches_qualifier(table_name) {
            for (idx, _) in binding.table.columns.iter().enumerate() {
                let value = binding
                    .row
                    .as_ref()
                    .map(|r| r.values[idx].clone())
                    .unwrap_or(Value::Null);
                values.push(value);
            }
        }
    }
    values
}

pub fn expand_qualified_wildcard_values_with_ctx(
    row: &JoinedRow,
    table_name: &str,
    ctx: &crate::executor::context::ExecutionContext,
) -> Vec<Value> {
    let local = expand_qualified_wildcard_values(row, table_name);
    if !local.is_empty() {
        return local;
    }
    if let Some(binding) = find_outer_qualified_binding(table_name, ctx) {
        return (0..binding.table.columns.len())
            .map(|idx| {
                binding
                    .row
                    .as_ref()
                    .map(|r| r.values[idx].clone())
                    .unwrap_or(Value::Null)
            })
            .collect();
    }
    Vec::new()
}

pub fn expand_wildcard_values(row: &JoinedRow) -> Vec<Value> {
    let mut values = Vec::new();
    for binding in row {
        for (idx, _) in binding.table.columns.iter().enumerate() {
            let value = binding
                .row
                .as_ref()
                .map(|r| r.values[idx].clone())
                .unwrap_or(Value::Null);
            values.push(value);
        }
    }
    values
}

pub fn expr_label(expr: &Expr) -> String {
    match expr {
        Expr::Identifier(name) => name.clone(),
        Expr::QualifiedIdentifier(parts) => {
            parts.last().cloned().unwrap_or_else(|| "expr".to_string())
        }
        Expr::FunctionCall { name, .. } => name.clone(),
        Expr::Cast { .. } => "CAST".to_string(),
        Expr::TryCast { .. } => "TRY_CAST".to_string(),
        Expr::Convert { .. } => "CONVERT".to_string(),
        Expr::TryConvert { .. } => "TRY_CONVERT".to_string(),
        Expr::Wildcard => "*".to_string(),
        Expr::QualifiedWildcard(parts) => format!("{}.*", parts.join(".")),
        Expr::Case { .. } => "CASE".to_string(),
        Expr::InList { .. } => "IN".to_string(),
        Expr::Between { .. } => "BETWEEN".to_string(),
        Expr::Like { .. } => "LIKE".to_string(),
        Expr::Unary { expr: inner, .. } => expr_label(inner),
        Expr::Subquery(_) => "subquery".to_string(),
        Expr::Exists { .. } => "EXISTS".to_string(),
        Expr::InSubquery { .. } => "IN".to_string(),
        _ => "expr".to_string(),
    }
}

pub fn compare_projected_rows(
    a: &[Value],
    b: &[Value],
    columns: &[String],
    order_by: &[OrderByExpr],
) -> Result<Ordering, DbError> {
    compare_projected_rows_with_projection(a, b, columns, &[], order_by)
}

pub fn compare_projected_rows_with_projection(
    a: &[Value],
    b: &[Value],
    columns: &[String],
    projection: &[crate::ast::SelectItem],
    order_by: &[OrderByExpr],
) -> Result<Ordering, DbError> {
    for item in order_by {
        let idx = resolve_projected_order_index_with_projection(columns, projection, item)
            .ok_or_else(|| {
                DbError::Execution(format!(
                    "invalid column in ORDER BY: {}",
                    expr_label(&item.expr)
                ))
            })?;
        let ord = if let Some(flags) = super::collation::expr_collation(&item.expr) {
            super::collation::compare_values_with_collation(
                a.get(idx).unwrap_or(&Value::Null),
                b.get(idx).unwrap_or(&Value::Null),
                flags,
            )
        } else {
            compare_values(
                a.get(idx).unwrap_or(&Value::Null),
                b.get(idx).unwrap_or(&Value::Null),
            )
        };
        if ord != Ordering::Equal {
            return Ok(if item.asc { ord } else { ord.reverse() });
        }
    }
    Ok(Ordering::Equal)
}

pub fn resolve_projected_order_index(columns: &[String], item: &OrderByExpr) -> Option<usize> {
    resolve_projected_order_index_with_projection(columns, &[], item)
}

pub fn resolve_projected_order_index_with_projection(
    columns: &[String],
    projection: &[crate::ast::SelectItem],
    item: &OrderByExpr,
) -> Option<usize> {
    let target_expr = match &item.expr {
        Expr::FunctionCall { name, args, .. } if name == "__COLLATE" && !args.is_empty() => {
            &args[0]
        }
        other => other,
    };
    if let Expr::Integer(n) = target_expr {
        if *n >= 1 && (*n as usize) <= columns.len() {
            return Some((*n - 1) as usize);
        }
    }
    resolve_projected_order_expr_index(columns, projection, target_expr)
}

pub fn resolve_projected_order_expr_index(
    columns: &[String],
    projection: &[crate::ast::SelectItem],
    target_expr: &Expr,
) -> Option<usize> {
    match target_expr {
        Expr::Identifier(name) => {
            let target_label = name.as_str();
            if let Some(idx) = columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(target_label))
            {
                return Some(idx);
            }
            // Fall back to matching an unaliased column projection (e.g.
            // `SELECT [e].[Category] AS [Key] ... GROUP BY [e].[Category] ORDER BY [e].[Category]`).
            if !projection.is_empty() {
                return projection.iter().position(|p| match &p.expr {
                    Expr::Identifier(n) => n.eq_ignore_ascii_case(target_label),
                    Expr::QualifiedIdentifier(parts) => parts
                        .last()
                        .is_some_and(|n| n.eq_ignore_ascii_case(target_label)),
                    _ => false,
                });
            }
            None
        }
        Expr::QualifiedIdentifier(parts) => {
            let target_label = parts.last().map(String::as_str).unwrap_or_default();
            if let Some(idx) = columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(target_label))
            {
                return Some(idx);
            }
            if !projection.is_empty() {
                return projection.iter().position(|p| match &p.expr {
                    Expr::Identifier(n) => n.eq_ignore_ascii_case(target_label),
                    Expr::QualifiedIdentifier(p_parts) => p_parts
                        .last()
                        .is_some_and(|n| n.eq_ignore_ascii_case(target_label)),
                    _ => false,
                });
            }
            None
        }
        // Non-column ORDER BY expressions (e.g. `-price`, `ABS(price)`, `price + 1`)
        // must only match a projected expression when it is the exact same AST expression,
        // never by a stripped fallback label such as `price` or `expr`.
        _ => projection.iter().position(|p| p.expr == *target_expr),
    }
}

pub fn deduplicate_projected_rows(rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    use std::collections::HashSet;
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for row in rows {
        let key: Vec<super::value_ops::SqlHashKey> = row
            .iter()
            .map(super::value_ops::SqlHashKey::from_value)
            .collect();
        if seen.insert(key) {
            result.push(row);
        }
    }
    result
}

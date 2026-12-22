use std::cmp::Ordering;

use crate::error::DbError;
use crate::types::Value;

use crate::executor::context::ExecutionContext;
use crate::executor::model::JoinedRow;
use crate::executor::projection::resolve_projected_order_index_with_projection;
use crate::executor::query::plan::RelationalQuery;
use crate::executor::value_ops;

use super::super::QueryExecutor;

pub(crate) fn apply_source_ordering(
    executor: &QueryExecutor<'_>,
    query: &RelationalQuery,
    source_rows: &mut [JoinedRow],
    ctx: &mut ExecutionContext,
) -> Result<(), DbError> {
    if source_rows.len() <= 1 {
        return Ok(());
    }
    let order_by = &query.sort.order_by;
    // Schwartzian transform: evaluate each row's sort keys once (N evals) rather than inside
    // the comparator (2 * N log N evals).
    let collations: Vec<Option<crate::executor::collation::CollationFlags>> = order_by
        .iter()
        .map(|item| crate::executor::collation::expr_collation(&item.expr))
        .collect();
    let keys: Vec<Vec<Value>> = extract_source_order_keys(executor, query, source_rows, ctx);
    let mut indices: Vec<usize> = (0..source_rows.len()).collect();
    indices.sort_by(|&ia, &ib| {
        let ka = &keys[ia];
        let kb = &keys[ib];
        for (idx, item) in order_by.iter().enumerate() {
            let va = &ka[idx];
            let vb = &kb[idx];
            let ord = if let Some(flags) = collations[idx] {
                crate::executor::collation::compare_values_with_collation(va, vb, flags)
            } else {
                value_ops::compare_values(va, vb)
            };
            if ord != Ordering::Equal {
                return if item.asc { ord } else { ord.reverse() };
            }
        }
        Ordering::Equal
    });
    let mut reordered: Vec<JoinedRow> = Vec::with_capacity(source_rows.len());
    for &i in &indices {
        reordered.push(std::mem::take(&mut source_rows[i]));
    }
    source_rows.swap_with_slice(&mut reordered);
    Ok(())
}

pub(crate) fn extract_source_order_keys(
    executor: &QueryExecutor<'_>,
    query: &RelationalQuery,
    source_rows: &[JoinedRow],
    ctx: &mut ExecutionContext,
) -> Vec<Vec<Value>> {
    let order_by = &query.sort.order_by;
    source_rows
        .iter()
        .map(|row| {
            order_by
                .iter()
                .map(|item| {
                    crate::executor::evaluator::eval_expr(
                        &item.expr,
                        row,
                        ctx,
                        executor.catalog,
                        executor.storage,
                        executor.clock,
                    )
                    .unwrap_or(Value::Null)
                })
                .collect()
        })
        .collect()
}

pub(crate) fn order_keys_equal(
    order_by: &[crate::ast::OrderByExpr],
    a: &[Value],
    b: &[Value],
) -> bool {
    for (idx, item) in order_by.iter().enumerate() {
        let va = a.get(idx).unwrap_or(&Value::Null);
        let vb = b.get(idx).unwrap_or(&Value::Null);
        let ord = if let Some(flags) = crate::executor::collation::expr_collation(&item.expr) {
            crate::executor::collation::compare_values_with_collation(va, vb, flags)
        } else {
            value_ops::compare_values(va, vb)
        };
        if ord != Ordering::Equal {
            return false;
        }
    }
    true
}

fn rewrite_order_expr_against_projection(
    expr: &crate::ast::Expr,
    columns: &[String],
    projection: &[crate::ast::SelectItem],
) -> Option<usize> {
    let target_label = match expr {
        crate::ast::Expr::Identifier(name) => name.clone(),
        crate::ast::Expr::QualifiedIdentifier(parts) => parts.last().cloned().unwrap_or_default(),
        _ => crate::executor::projection::expr_label(expr),
    };
    if let Some(idx) = columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case(&target_label))
    {
        return Some(idx);
    }
    projection.iter().position(|p| {
        crate::executor::projection::expr_label(&p.expr).eq_ignore_ascii_case(&target_label)
    })
}

fn eval_projected_order_expr(
    executor: &QueryExecutor<'_>,
    expr: &crate::ast::Expr,
    columns: &[String],
    projection: &[crate::ast::SelectItem],
    row_vals: &[Value],
    ctx: &mut ExecutionContext,
) -> Result<Value, DbError> {
    if let Some(idx) = rewrite_order_expr_against_projection(expr, columns, projection) {
        return Ok(row_vals.get(idx).cloned().unwrap_or(Value::Null));
    }
    match expr {
        crate::ast::Expr::Identifier(name) if name.starts_with('@') => {
            crate::executor::evaluator::eval_expr(
                expr,
                &[],
                ctx,
                executor.catalog,
                executor.storage,
                executor.clock,
            )
        }
        crate::ast::Expr::Identifier(_) | crate::ast::Expr::QualifiedIdentifier(_) => Err(
            DbError::Execution(format!(
                "invalid column in ORDER BY: {}",
                crate::executor::projection::expr_label(expr)
            )),
        ),
        crate::ast::Expr::FunctionCall { name, args, within_group } => {
            let mut new_args = Vec::with_capacity(args.len());
            for a in args {
                new_args.push(substitute_projected_order_expr(a, columns, projection, row_vals)?);
            }
            let rewritten = crate::ast::Expr::FunctionCall {
                name: name.clone(),
                args: new_args,
                within_group: within_group.clone(),
            };
            crate::executor::evaluator::eval_expr(
                &rewritten,
                &[],
                ctx,
                executor.catalog,
                executor.storage,
                executor.clock,
            )
        }
        other => {
            let rewritten = substitute_projected_order_expr(other, columns, projection, row_vals)?;
            crate::executor::evaluator::eval_expr(
                &rewritten,
                &[],
                ctx,
                executor.catalog,
                executor.storage,
                executor.clock,
            )
        }
    }
}

fn value_to_literal_expr(val: &Value) -> crate::ast::Expr {
    match val {
        Value::Null => crate::ast::Expr::Null,
        Value::Int(i) => crate::ast::Expr::Integer(*i as i64),
        Value::BigInt(i) => crate::ast::Expr::Integer(*i),
        Value::SmallInt(i) => crate::ast::Expr::Integer(*i as i64),
        Value::TinyInt(i) => crate::ast::Expr::Integer(*i as i64),
        Value::Bit(b) => crate::ast::Expr::Integer(i64::from(*b)),
        Value::VarChar(s) | Value::Char(s) => crate::ast::Expr::String(s.clone()),
        Value::NVarChar(s) | Value::NChar(s) => crate::ast::Expr::UnicodeString(s.clone()),
        other => crate::ast::Expr::String(other.to_string_value()),
    }
}

fn substitute_projected_order_expr(
    expr: &crate::ast::Expr,
    columns: &[String],
    projection: &[crate::ast::SelectItem],
    row_vals: &[Value],
) -> Result<crate::ast::Expr, DbError> {
    if let Some(idx) = rewrite_order_expr_against_projection(expr, columns, projection) {
        return Ok(value_to_literal_expr(
            row_vals.get(idx).unwrap_or(&Value::Null),
        ));
    }
    match expr {
        crate::ast::Expr::Identifier(name) if name.starts_with('@') => Ok(expr.clone()),
        crate::ast::Expr::Identifier(_) | crate::ast::Expr::QualifiedIdentifier(_) => Err(
            DbError::Execution(format!(
                "invalid column in ORDER BY: {}",
                crate::executor::projection::expr_label(expr)
            )),
        ),
        crate::ast::Expr::FunctionCall { name, args, within_group } => {
            let mut new_args = Vec::with_capacity(args.len());
            for a in args {
                new_args.push(substitute_projected_order_expr(a, columns, projection, row_vals)?);
            }
            Ok(crate::ast::Expr::FunctionCall {
                name: name.clone(),
                args: new_args,
                within_group: within_group.clone(),
            })
        }
        crate::ast::Expr::Binary { left, op, right } => Ok(crate::ast::Expr::Binary {
            left: Box::new(substitute_projected_order_expr(left, columns, projection, row_vals)?),
            op: *op,
            right: Box::new(substitute_projected_order_expr(right, columns, projection, row_vals)?),
        }),
        crate::ast::Expr::Unary { op, expr: inner } => Ok(crate::ast::Expr::Unary {
            op: *op,
            expr: Box::new(substitute_projected_order_expr(inner, columns, projection, row_vals)?),
        }),
        crate::ast::Expr::Cast { expr: inner, target } => Ok(crate::ast::Expr::Cast {
            expr: Box::new(substitute_projected_order_expr(inner, columns, projection, row_vals)?),
            target: target.clone(),
        }),
        crate::ast::Expr::Case { operand, when_clauses, else_result } => {
            let op = operand
                .as_deref()
                .map(|e| substitute_projected_order_expr(e, columns, projection, row_vals).map(Box::new))
                .transpose()?;
            let mut wc_out = Vec::with_capacity(when_clauses.len());
            for wc in when_clauses {
                wc_out.push(crate::ast::WhenClause {
                    condition: substitute_projected_order_expr(&wc.condition, columns, projection, row_vals)?,
                    result: substitute_projected_order_expr(&wc.result, columns, projection, row_vals)?,
                });
            }
            let el = else_result
                .as_deref()
                .map(|e| substitute_projected_order_expr(e, columns, projection, row_vals).map(Box::new))
                .transpose()?;
            Ok(crate::ast::Expr::Case {
                operand: op,
                when_clauses: wc_out,
                else_result: el,
            })
        }
        _ => Ok(expr.clone()),
    }
}

pub(crate) fn apply_result_ordering(
    executor: &QueryExecutor<'_>,
    query: &RelationalQuery,
    columns: &[String],
    mut final_rows: Vec<Vec<Value>>,
    ctx: &mut ExecutionContext,
) -> Result<Vec<Vec<Value>>, DbError> {
    let order_by_refs = &query.sort.order_by;
    if order_by_refs.is_empty() {
        return Ok(final_rows);
    }

    // Check whether every ORDER BY item resolves directly to a projected column index.
    let mut specs: Vec<(usize, bool, Option<crate::executor::collation::CollationFlags>)> =
        Vec::with_capacity(order_by_refs.len());
    let mut all_direct = true;
    for item in order_by_refs.iter() {
        if let Some(idx) =
            resolve_projected_order_index_with_projection(columns, &query.projection.items, item)
        {
            let flags = crate::executor::collation::expr_collation(&item.expr);
            specs.push((idx, item.asc, flags));
        } else {
            all_direct = false;
            break;
        }
    }

    if all_direct {
        if final_rows.len() <= 1 {
            return Ok(final_rows);
        }
    } else {
        // Fallback: evaluate ORDER BY expressions (e.g. COALESCE(col, 'ZZZ')) over each projected row.
        let mut keyed: Vec<(Vec<Value>, Vec<Value>)> = Vec::with_capacity(final_rows.len());
        for row_vals in final_rows {
            let mut keys = Vec::with_capacity(order_by_refs.len());
            for item in order_by_refs.iter() {
                keys.push(eval_projected_order_expr(
                    executor,
                    &item.expr,
                    columns,
                    &query.projection.items,
                    &row_vals,
                    ctx,
                )?);
            }
            keyed.push((keys, row_vals));
        }
        keyed.sort_by(|(ka, _), (kb, _)| {
            for (k_idx, item) in order_by_refs.iter().enumerate() {
                let flags = crate::executor::collation::expr_collation(&item.expr);
                let ord = if let Some(f) = flags {
                    crate::executor::collation::compare_values_with_collation(&ka[k_idx], &kb[k_idx], f)
                } else {
                    value_ops::compare_values(&ka[k_idx], &kb[k_idx])
                };
                if ord != Ordering::Equal {
                    return if item.asc { ord } else { ord.reverse() };
                }
            }
            Ordering::Equal
        });
        return Ok(keyed.into_iter().map(|(_, r)| r).collect());
    }
    if specs.len() == 1 {
        let (idx, asc, flags) = specs[0];
        final_rows.sort_by(|a, b| {
            let va = a.get(idx).unwrap_or(&Value::Null);
            let vb = b.get(idx).unwrap_or(&Value::Null);
            let ord = if let Some(f) = flags {
                crate::executor::collation::compare_values_with_collation(va, vb, f)
            } else {
                value_ops::compare_values(va, vb)
            };
            if asc {
                ord
            } else {
                ord.reverse()
            }
        });
    } else {
        final_rows.sort_by(|a, b| {
            for &(idx, asc, flags) in &specs {
                let va = a.get(idx).unwrap_or(&Value::Null);
                let vb = b.get(idx).unwrap_or(&Value::Null);
                let ord = if let Some(f) = flags {
                    crate::executor::collation::compare_values_with_collation(va, vb, f)
                } else {
                    value_ops::compare_values(va, vb)
                };
                if ord != Ordering::Equal {
                    return if asc { ord } else { ord.reverse() };
                }
            }
            Ordering::Equal
        });
    }
    Ok(final_rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{Expr, SelectItem};

    #[test]
    fn test_substitute_projected_order_expr_rewrites_coalesce_and_rejects_unknown_col() {
        let cols = vec!["Grp".to_string(), "Cnt".to_string()];
        let proj = vec![
            SelectItem {
                expr: Expr::QualifiedIdentifier(vec!["l".to_string(), "Grp".to_string()]),
                alias: None,
            },
            SelectItem {
                expr: Expr::Identifier("Cnt".to_string()),
                alias: None,
            },
        ];
        let coalesce = Expr::FunctionCall {
            name: "COALESCE".to_string(),
            args: vec![
                Expr::QualifiedIdentifier(vec!["l".to_string(), "Grp".to_string()]),
                Expr::String("ZZZ".to_string()),
            ],
            within_group: None,
        };
        let row_null = vec![Value::Null, Value::Int(1)];
        let rewritten = substitute_projected_order_expr(&coalesce, &cols, &proj, &row_null).unwrap();
        match rewritten {
            Expr::FunctionCall { args, .. } => {
                assert!(matches!(args[0], Expr::Null));
                assert!(matches!(args[1], Expr::String(ref s) if s == "ZZZ"));
            }
            other => panic!("expected FunctionCall, got {other:?}"),
        }

        let bad = Expr::Identifier("NoSuchCol".to_string());
        let err = substitute_projected_order_expr(&bad, &cols, &proj, &row_null).unwrap_err();
        assert!(err.to_string().contains("invalid column in ORDER BY"));
        assert!(!err.to_string().contains("Maximum length is 128"));
    }
}

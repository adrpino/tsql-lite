pub(crate) mod analysis;
mod distinct;
pub mod iterator;
pub(crate) mod order;
pub(crate) mod pagination;
mod pagination_value;
mod projection;

use crate::error::DbError;

use crate::executor::context::ExecutionContext;
use crate::executor::model::JoinedRow;
use crate::executor::result;

use super::plan::RelationalQuery;
use super::QueryExecutor;

pub(crate) fn execute_rows_to_result(
    executor: &QueryExecutor<'_>,
    query: &RelationalQuery,
    mut source_rows: Vec<JoinedRow>,
    source_shape: Option<&JoinedRow>,
    ctx: &mut ExecutionContext,
) -> Result<result::QueryResult, DbError> {
    let state = analysis::PipelineState::new(query);

    super::binding_check::validate_query_binding(
        executor,
        query,
        source_shape.map(Vec::as_slice),
        ctx,
        false,
    )?;

    if state.needs_pre_sort {
        order::apply_source_ordering(executor, query, &mut source_rows, ctx)?;
    }

    if let Some(rt) = ctx.session.extras.row_locks.clone() {
        let top_limit = compute_row_lock_top_limit(executor, query, &state, ctx);
        source_rows = rt.apply_select_row_locking(source_rows, top_limit, |row| {
            if let Some(ref pred) = query.filter.selection {
                crate::executor::evaluator::eval_predicate(
                    pred,
                    row,
                    ctx,
                    executor.catalog,
                    executor.storage,
                    executor.clock,
                )
            } else {
                Ok(true)
            }
        })?;
    }

    let source_order_keys = if query.pagination.top.as_ref().is_some_and(|t| t.with_ties)
        && state.needs_pre_sort
        && !query.projection.distinct
    {
        Some(order::extract_source_order_keys(
            executor,
            query,
            &source_rows,
            ctx,
        )?)
    } else {
        None
    };

    let is_grouped = !query.filter.group_by.is_empty()
        || !query.filter.grouping_sets.is_empty()
        || state.has_aggregate
        || query.filter.having.is_some();

    if query.projection.distinct && !query.sort.order_by.is_empty() {
        let base_cols = crate::executor::projection::expand_projection_columns(
            &query.projection.items,
            source_shape,
        );
        for item in query.sort.order_by.iter() {
            if crate::executor::projection::resolve_projected_order_index_with_projection(
                &base_cols,
                &query.projection.items,
                item,
            )
            .is_none()
            {
                return Err(DbError::Custom {
                    class: 15,
                    number: 145,
                    message:
                        "ORDER BY items must appear in the select list if SELECT DISTINCT is specified."
                            .to_string(),
                });
            }
        }
    }

    let (result, already_sorted) = if !query.sort.order_by.is_empty()
        && !state.needs_pre_sort
        && is_grouped
        && !query.projection.distinct
    {
        execute_grouped_with_order_by(
            executor,
            query,
            source_rows,
            source_shape,
            ctx,
            state.has_window,
        )?
    } else {
        (
            projection::execute_projection_stage(
                executor,
                query,
                source_rows,
                source_shape,
                ctx,
                &state,
            )?,
            false,
        )
    };
    let result_columns = result.columns.clone();
    let result_column_types = result.column_types.clone();
    let result_column_nullabilities = result.column_nullabilities.clone();
    let mut final_rows = result.rows;

    if query.projection.distinct {
        final_rows = distinct::deduplicate_rows(final_rows);
    }

    if !query.sort.order_by.is_empty() && !state.needs_pre_sort && !already_sorted {
        final_rows =
            order::apply_result_ordering(executor, query, &result_columns, final_rows, ctx)?;
    }

    final_rows = pagination::apply_pagination(
        executor,
        query,
        &result_columns,
        final_rows,
        source_order_keys.as_deref(),
        ctx,
    )?;

    Ok(result::QueryResult {
        columns: result_columns,
        column_types: result_column_types,
        column_nullabilities: result_column_nullabilities,
        rows: final_rows,
        ..Default::default()
    })
}

/// Evaluates grouped queries whose `ORDER BY` contains expressions not directly present
/// in the `SELECT` list (e.g. unprojected `GROUP BY` keys, unprojected aggregates like
/// `MIN(seq)` / `MAX(id)`, or expressions like `-price`) by appending hidden trailing
/// projection items, sorting on them in group context, and stripping them before return.
fn execute_grouped_with_order_by(
    executor: &QueryExecutor<'_>,
    query: &RelationalQuery,
    source_rows: Vec<JoinedRow>,
    source_shape: Option<&JoinedRow>,
    ctx: &mut ExecutionContext,
    has_window: bool,
) -> Result<(result::QueryResult, bool), DbError> {
    let base_cols = crate::executor::projection::expand_projection_columns(
        &query.projection.items,
        source_shape,
    );
    let mut sort_specs: Vec<(
        usize,
        bool,
        Option<crate::executor::collation::CollationFlags>,
    )> = Vec::with_capacity(query.sort.order_by.len());
    let mut hidden_items: Vec<crate::ast::SelectItem> = Vec::new();
    let base_col_count = base_cols.len();

    for item in query.sort.order_by.iter() {
        let flags = crate::executor::collation::expr_collation(&item.expr);
        if let Some(idx) = crate::executor::projection::resolve_projected_order_index_with_projection(
            &base_cols,
            &query.projection.items,
            item,
        ) {
            sort_specs.push((idx, item.asc, flags));
        } else {
            let hidden_idx = base_col_count + hidden_items.len();
            hidden_items.push(crate::ast::SelectItem {
                expr: item.expr.clone(),
                alias: Some(format!("__order_by_{}", hidden_items.len())),
            });
            sort_specs.push((hidden_idx, item.asc, flags));
        }
    }

    if hidden_items.is_empty() {
        let res = projection::execute_grouped_items(
            executor,
            query,
            query.projection.items.to_vec(),
            source_rows,
            source_shape,
            ctx,
            has_window,
        )?;
        return Ok((res, false));
    }

    let mut extended_proj = query.projection.items.to_vec();
    let hidden_count = hidden_items.len();
    extended_proj.extend(hidden_items);
    let mut res = projection::execute_grouped_items(
        executor,
        query,
        extended_proj,
        source_rows,
        source_shape,
        ctx,
        has_window,
    )?;

    let visible_len = res.columns.len().saturating_sub(hidden_count);
    res.rows.sort_by(|a, b| {
        for &(idx, asc, flags) in &sort_specs {
            let va = a.get(idx).unwrap_or(&crate::types::Value::Null);
            let vb = b.get(idx).unwrap_or(&crate::types::Value::Null);
            let ord = if let Some(f) = flags {
                crate::executor::collation::compare_values_with_collation(va, vb, f)
            } else {
                crate::executor::value_ops::compare_values(va, vb)
            };
            if ord != std::cmp::Ordering::Equal {
                return if asc { ord } else { ord.reverse() };
            }
        }
        std::cmp::Ordering::Equal
    });

    res.columns.truncate(visible_len);
    res.column_types.truncate(visible_len);
    res.column_nullabilities.truncate(visible_len);
    for row in &mut res.rows {
        row.truncate(visible_len);
    }

    Ok((res, true))
}

fn compute_row_lock_top_limit(
    executor: &QueryExecutor<'_>,
    query: &RelationalQuery,
    state: &analysis::PipelineState,
    ctx: &mut ExecutionContext,
) -> Option<usize> {
    if !query.filter.group_by.is_empty()
        || !query.filter.grouping_sets.is_empty()
        || query.filter.having.is_some()
        || query.projection.distinct
        || query.pagination.offset.is_some()
        || query.pagination.fetch.is_some()
        || state.has_aggregate
        || state.has_window
    {
        return None;
    }
    let mut cap: Option<usize> = None;
    if let Some(ref top) = query.pagination.top {
        if !top.percent && !top.with_ties {
            if let Ok(val) = crate::executor::evaluator::eval_expr(
                &top.value,
                &[],
                ctx,
                executor.catalog,
                executor.storage,
                executor.clock,
            ) {
                if let Some(n) = val.to_integer_i64() {
                    if n >= 0 {
                        cap = Some(n as usize);
                    }
                }
            }
        }
    }
    if ctx.options.rowcount > 0 {
        let rc = ctx.options.rowcount as usize;
        cap = Some(cap.map_or(rc, |c| c.min(rc)));
    }
    cap
}

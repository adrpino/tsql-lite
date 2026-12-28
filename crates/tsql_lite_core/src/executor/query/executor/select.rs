use crate::error::DbError;
use crate::executor::result::QueryResult;

use super::super::finalize;
use super::super::from_tree;
use super::super::plan::RelationalQuery;
use super::super::source;
use super::super::QueryExecutor;
use crate::executor::context::ExecutionContext;

fn compute_early_materialize_limit(
    executor: &QueryExecutor<'_>,
    query: &RelationalQuery,
    ctx: &mut ExecutionContext,
) -> Option<usize> {
    if ctx
        .session
        .extras
        .row_locks
        .as_ref()
        .is_some_and(|rt| rt.hints_by_table.values().any(|h| h.readpast))
    {
        return None;
    }
    if !query.sort.order_by.is_empty()
        || !query.filter.group_by.is_empty()
        || !query.filter.grouping_sets.is_empty()
        || query.filter.having.is_some()
        || query.projection.distinct
        || query.pagination.offset.is_some()
        || query.pagination.fetch.is_some()
    {
        return None;
    }
    let state = super::super::pipeline::analysis::PipelineState::new(query);
    if state.has_aggregate || (state.has_window && !state.all_windows_early_top_safe) {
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

pub(crate) fn execute_select_internal(
    executor: &QueryExecutor<'_>,
    query: &RelationalQuery,
    ctx: &mut ExecutionContext,
) -> Result<QueryResult, DbError> {
    for item in query.projection.items.iter() {
        crate::executor::schema_validation::validate_nullif_expr(&item.expr)?;
    }
    if !query.sort.order_by.is_empty()
        && query.projection.items.iter().all(|it| {
            !matches!(
                it.expr,
                crate::ast::Expr::Wildcard | crate::ast::Expr::QualifiedWildcard(_)
            )
        })
    {
        let col_count = query.projection.items.len();
        for o in query.sort.order_by.iter() {
            if let crate::ast::Expr::Integer(ord) = o.expr {
                if ord < 1 || (ord as usize) > col_count {
                    return Err(DbError::Custom {
                        class: 16,
                        number: 108,
                        message: format!(
                            "The ORDER BY position number {ord} is out of range of the number of items in the select list."
                        ),
                    });
                }
            }
        }
    }
    if let Some(ref sel) = query.filter.selection {
        crate::executor::schema_validation::validate_nullif_expr(sel)?;
        if crate::executor::window::has_window_function(sel) {
            return Err(DbError::Custom {
                class: 15,
                number: 4108,
                message: "Windowed functions can only appear in the SELECT or ORDER BY clauses."
                    .into(),
            });
        }
    }
    super::with_virtual_table_cache(ctx, |ctx| {
        from_tree::enforce_query_governor_cost_limit(query, ctx)?;
        let early_limit = compute_early_materialize_limit(executor, query, ctx);
        let mut source_eval = source::execute_source(executor, query, ctx)?;
        let source_shape = source_eval.shape.clone();
        let rows = source_eval.materialize_limited(
            early_limit,
            ctx,
            executor.catalog,
            executor.storage,
            executor.clock,
        )?;
        let shape_opt = if source_shape.is_empty() {
            None
        } else {
            Some(&source_shape)
        };
        finalize::finalize_rows(executor, query, rows, shape_opt, ctx)
    })
}

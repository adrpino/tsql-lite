use crate::error::DbError;

use crate::executor::context::ExecutionContext;
use crate::executor::grouping::GroupExecutor;
use crate::executor::model::JoinedRow;
use crate::executor::query::plan::RelationalQuery;
use crate::executor::result;
use crate::executor::window::WindowExecutor;

use super::super::QueryExecutor;
use super::analysis::PipelineState;

pub(crate) fn execute_grouped_items(
    executor: &QueryExecutor<'_>,
    query: &RelationalQuery,
    projection_items: Vec<crate::ast::SelectItem>,
    source_rows: Vec<JoinedRow>,
    source_shape: Option<&JoinedRow>,
    ctx: &mut ExecutionContext,
    has_window: bool,
) -> Result<result::QueryResult, DbError> {
    let group_executor = GroupExecutor {
        catalog: executor.catalog,
        storage: executor.storage,
        clock: executor.clock,
    };
    if !query.filter.grouping_sets.is_empty() {
        return group_executor.execute_grouping_sets_select(
            projection_items,
            source_rows,
            source_shape,
            &query.filter.group_by,
            &query.filter.grouping_sets,
            query.filter.having.as_deref(),
            ctx,
        );
    }
    if has_window {
        let surviving_groups = group_executor.collect_surviving_groups(
            source_rows,
            &query.filter.group_by,
            query.filter.having.as_deref(),
            ctx,
        )?;
        let window_executor =
            WindowExecutor::new(executor.catalog, executor.storage, executor.clock);
        return window_executor.execute_grouped(&projection_items, surviving_groups, ctx);
    }
    group_executor.execute_grouped_select(
        projection_items,
        source_rows,
        source_shape,
        query.filter.group_by.to_vec(),
        query.filter.having.as_deref().cloned(),
        ctx,
    )
}

pub(crate) fn execute_projection_stage(
    executor: &QueryExecutor<'_>,
    query: &RelationalQuery,
    source_rows: Vec<JoinedRow>,
    source_shape: Option<&JoinedRow>,
    ctx: &mut ExecutionContext,
    state: &PipelineState,
) -> Result<result::QueryResult, DbError> {
    if !query.filter.group_by.is_empty()
        || !query.filter.grouping_sets.is_empty()
        || state.has_aggregate
        || query.filter.having.is_some()
    {
        execute_grouped_items(
            executor,
            query,
            query.projection.items.to_vec(),
            source_rows,
            source_shape,
            ctx,
            state.has_window,
        )
    } else if state.has_window {
        if let Some(sample) = source_rows.first().or(source_shape) {
            crate::executor::projection::validate_qualified_wildcard_prefixes(
                &query.projection.items,
                sample,
            )?;
        }
        let window_executor =
            WindowExecutor::new(executor.catalog, executor.storage, executor.clock);
        window_executor.execute_with_shape(&query.projection.items, source_rows, source_shape, ctx)
    } else {
        crate::executor::query::projection::execute_flat_select(
            executor.catalog,
            executor.storage,
            executor.clock,
            &query.projection.items,
            source_rows,
            source_shape,
            ctx,
        )
    }
}

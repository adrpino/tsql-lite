use crate::error::DbError;

use super::super::from_tree::FromEval;
use super::super::plan::RelationalQuery;
use super::super::QueryExecutor;

pub(crate) fn execute_apply_stage(
    executor: &QueryExecutor<'_>,
    query: &RelationalQuery,
    mut source_eval: FromEval,
    ctx: &mut crate::executor::context::ExecutionContext,
) -> Result<FromEval, DbError> {
    if query.applies.is_empty() {
        return Ok(source_eval);
    }

    let mut rows =
        source_eval.materialize(ctx, executor.catalog, executor.storage, executor.clock)?;
    if rows.is_empty() {
        // Track each APPLY clause's resolved alias/columns left-to-right so chained APPLYs
        // (and JOINs after APPLY, which the parser desugars into APPLY) stay visible when
        // the outer input has 0 rows.
        let mut running_shape = source_eval.shape.clone();
        let mut all_resolved = true;
        for apply_clause in query.applies.iter() {
            super::super::binding_check::validate_apply_subquery_binding(
                executor,
                &apply_clause.subquery,
                &running_shape,
                ctx,
            )?;
            if let Some(applied_ct) = super::super::binding_check::resolve_apply_output_table(
                executor,
                apply_clause,
                &running_shape,
                ctx,
            ) {
                running_shape.push(applied_ct);
            } else {
                // Earlier APPLY has an output shape we cannot resolve statically; avoid
                // false Msg 4104 on subsequent clauses referencing its alias.
                all_resolved = false;
                break;
            }
        }
        return Ok(FromEval {
            iter: Box::new(super::super::from_tree::ScanIterator::new(rows)),
            shape: if all_resolved {
                running_shape
            } else {
                Vec::new()
            },
            enforced_predicates: Vec::new(),
        });
    }
    for apply_clause in query.applies.iter() {
        rows = super::super::transformer::execute_apply(rows, apply_clause, ctx, executor)?;
    }
    let shape = rows.first().cloned().unwrap_or_default();
    Ok(FromEval {
        iter: Box::new(super::super::from_tree::ScanIterator::new(rows)),
        shape,
        enforced_predicates: Vec::new(),
    })
}

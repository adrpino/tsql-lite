use std::cmp::Ordering;
use std::sync::Arc;

use crate::ast::Expr;
use crate::catalog::Catalog;
use crate::error::DbError;
use crate::storage::Storage;
use crate::types::Value;

use crate::executor::clock::Clock;
use crate::executor::context::ExecutionContext;
use crate::executor::evaluator::eval_expr;
use crate::executor::model::ContextTable;
use crate::executor::operators::compare_bool;
use crate::executor::query::plan::RelationalQuery;
use crate::executor::query::QueryExecutor;
use crate::executor::result::QueryResult;
use crate::executor::session::{CachedSubquery, CorrCacheEntry, UncorrCacheEntry};
use crate::executor::value_ops::{compare_values, SqlHashKey};

use super::subquery_cache::{
    build_cached_subquery, build_corr_memo_key_if_memoizable, classify_and_get_entry,
    eval_memo_key, is_subquery_validated, lookup_exists_cache, mark_subquery_validated,
    store_exists_memo, ClassifiedMode,
};

struct OuterRowGuard<'a, 'b> {
    ctx: &'a mut ExecutionContext<'b>,
    prev_window_context: Option<crate::executor::context::WindowContext>,
    prev_skip_binding: bool,
}

impl<'a, 'b> OuterRowGuard<'a, 'b> {
    fn new(ctx: &'a mut ExecutionContext<'b>, row: &[ContextTable], skip_binding: bool) -> Self {
        let prev_window_context = ctx.row.window_context.take();
        let prev_skip_binding = ctx.frame.skip_binding_check;
        if skip_binding {
            ctx.frame.skip_binding_check = true;
        }
        ctx.row.outer_stack.push(row.to_vec());
        Self {
            ctx,
            prev_window_context,
            prev_skip_binding,
        }
    }
}

impl Drop for OuterRowGuard<'_, '_> {
    fn drop(&mut self) {
        self.ctx.row.outer_stack.pop();
        self.ctx.row.window_context = self.prev_window_context.take();
        self.ctx.frame.skip_binding_check = self.prev_skip_binding;
    }
}

pub(crate) fn eval_scalar_subquery(
    stmt: &crate::ast::SelectStmt,
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let cached = execute_subquery_cached(stmt, row, ctx, catalog, storage, clock)?;
    let query_result = &cached.result;

    if query_result.columns.len() > 1 {
        return Err(DbError::Custom {
            class: 16,
            number: 116,
            message: "Only one expression can be specified in the select list when the subquery is not introduced with EXISTS.".to_string(),
        });
    }

    if query_result.rows.len() > 1 {
        return Err(DbError::Custom {
            class: 16,
            number: 512,
            message: "Subquery returned more than 1 value. This is not permitted when the subquery follows =, !=, <, <= , >, >= or when the subquery is used as an expression.".to_string(),
        });
    }

    Ok(query_result
        .rows
        .first()
        .and_then(|r| r.first())
        .cloned()
        .unwrap_or(Value::Null))
}

pub(crate) fn eval_exists(
    stmt: &crate::ast::SelectStmt,
    negated: bool,
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let stmt_key = stmt as *const crate::ast::SelectStmt as usize;

    // Check statement-scoped cache (both uncorrelated and correlated memoized bool results).
    if let Some(hit) = lookup_exists_cache(stmt, stmt_key, row, ctx, catalog) {
        return Ok(Value::Bit(if negated { !hit } else { hit }));
    }

    // Prepare memo key if this subquery is memoizable (before running short-circuit scan).
    let memo_key = build_corr_memo_key_if_memoizable(stmt, stmt_key, row, ctx, catalog);
    if let Some(ref key) = memo_key {
        if let Some(CorrCacheEntry::Memoized { exists: map, .. }) = ctx
            .session
            .extras
            .query_subquery_cache
            .as_ref()
            .and_then(|c| c.correlated.get(&stmt_key))
        {
            if let Some(&hit) = map.get(key) {
                return Ok(Value::Bit(if negated { !hit } else { hit }));
            }
        }
    }
    let skip_binding = is_subquery_validated(stmt_key, ctx);
    let guard = OuterRowGuard::new(ctx, row, skip_binding);
    let exists = if stmt.group_by.is_empty()
        && stmt.having.is_none()
        && stmt.set_op.is_none()
        && stmt.extra.is_none()
        && stmt.offset.is_none()
        && stmt.fetch.is_none()
        && stmt.top.is_none()
    {
        // Short-circuit on the first matching row without materializing the full subquery.
        let qe = QueryExecutor {
            catalog,
            storage,
            clock,
        };
        let query = RelationalQuery::from_ref(stmt);
        let mut src = crate::executor::query::source::execute_source(&qe, &query, guard.ctx)?;
        src.iter
            .next_row(guard.ctx, catalog, storage, clock)?
            .is_some()
    } else {
        let query_result = execute_subquery_select_raw(stmt, guard.ctx, catalog, storage, clock)?;
        !query_result.rows.is_empty()
    };
    drop(guard);
    mark_subquery_validated(stmt_key, ctx);

    if let Some(key) = memo_key {
        store_exists_memo(stmt_key, key, exists, ctx);
    }

    Ok(Value::Bit(if negated { !exists } else { exists }))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_quantified_subquery(
    spec: &str,
    lhs_expr: &Expr,
    stmt: &crate::ast::SelectStmt,
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let rest = spec.strip_prefix("__QUANT_").unwrap_or("");
    let (quant, op_tag) = rest
        .split_once('_')
        .ok_or_else(|| DbError::Execution(format!("invalid quantified subquery spec: {spec}")))?;
    let is_all = quant == "ALL";
    let pred: fn(Ordering) -> bool = match op_tag {
        "EQ" => |o| o == Ordering::Equal,
        "NEQ" => |o| o != Ordering::Equal,
        "GT" => |o| o == Ordering::Greater,
        "LT" => |o| o == Ordering::Less,
        "GTE" => |o| matches!(o, Ordering::Greater | Ordering::Equal),
        "LTE" => |o| matches!(o, Ordering::Less | Ordering::Equal),
        _ => return Err(DbError::Execution(format!("invalid quantified op: {op_tag}"))),
    };

    let lhs_val = eval_expr(lhs_expr, row, ctx, catalog, storage, clock)?;
    let cached = execute_subquery_cached(stmt, row, ctx, catalog, storage, clock)?;
    let query_result = &cached.result;

    if query_result.rows.is_empty() {
        return Ok(Value::Bit(is_all));
    }
    if lhs_val.is_null() {
        return Ok(Value::Null);
    }

    // O(1) fast path for `= ANY` / `!= ALL` via cached hash set when families match.
    if matches!((is_all, op_tag), (false, "EQ") | (true, "NEQ")) {
        if let Some(ref in_set) = cached.in_set {
            let hk = SqlHashKey::from_value(&lhs_val);
            if in_set.inner_family == Some(hk.family()) {
                let found = in_set.inner_set.contains(&hk);
                return Ok(if !found && in_set.has_null {
                    Value::Null
                } else {
                    Value::Bit(if is_all { !found } else { found })
                });
            }
        }
    }

    // O(1) fast path for ordered comparisons (`>`, `>=`, `<`, `<=`) via cached min/max bounds.
    if let Some(ref bounds) = cached.quant_bounds {
        let lhs_fam = SqlHashKey::from_value(&lhs_val).family();
        if !bounds.is_empty
            && bounds.family == Some(lhs_fam)
            && matches!(op_tag, "GT" | "GTE" | "LT" | "LTE")
        {
            if let (Some(ref min_v), Some(ref max_v)) = (&bounds.min_val, &bounds.max_val) {
                let target = match (is_all, op_tag) {
                    (true, "GT" | "GTE") => max_v,
                    (true, "LT" | "LTE") => min_v,
                    (false, "GT" | "GTE") => min_v,
                    (false, "LT" | "LTE") => max_v,
                    _ => unreachable!(),
                };
                let ok = pred(compare_values(&lhs_val, target));
                return Ok(if is_all {
                    if !ok {
                        Value::Bit(false)
                    } else if bounds.has_null {
                        Value::Null
                    } else {
                        Value::Bit(true)
                    }
                } else if ok {
                    Value::Bit(true)
                } else if bounds.has_null {
                    Value::Null
                } else {
                    Value::Bit(false)
                });
            }
        }
    }

    let mut has_null = false;
    for r in &query_result.rows {
        let rhs_val = r.first().cloned().unwrap_or(Value::Null);
        if rhs_val.is_null() {
            has_null = true;
            continue;
        }
        let (lv, rv) = crate::executor::operators::coerce_mixed_numeric_strings(lhs_val.clone(), rhs_val)?;
        let res = compare_bool(lv, rv, pred, ctx.metadata.ansi_nulls);
        match res {
            Value::Bit(true) if !is_all => return Ok(Value::Bit(true)),
            Value::Bit(false) if is_all => return Ok(Value::Bit(false)),
            Value::Null => has_null = true,
            _ => {}
        }
    }
    if has_null {
        Ok(Value::Null)
    } else {
        Ok(Value::Bit(is_all))
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_in_subquery(
    in_expr: &Expr,
    stmt: &crate::ast::SelectStmt,
    negated: bool,
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let val = eval_expr(in_expr, row, ctx, catalog, storage, clock)?;
    let cached = execute_subquery_cached(stmt, row, ctx, catalog, storage, clock)?;
    let query_result = &cached.result;

    if query_result.rows.is_empty() {
        return Ok(Value::Bit(negated));
    }

    if val.is_null() {
        return Ok(Value::Null);
    }

    // O(1) hash probe when the cached 1-column subquery has a uniform matching hash family.
    if let Some(ref in_set) = cached.in_set {
        let hk = SqlHashKey::from_value(&val);
        if in_set.inner_family == Some(hk.family()) {
            let found = in_set.inner_set.contains(&hk);
            if !found && in_set.has_null {
                return Ok(Value::Null);
            }
            return Ok(Value::Bit(if negated { !found } else { found }));
        }
    }

    let mut found = false;
    let mut has_null = false;

    for row_data in &query_result.rows {
        if row_data.is_empty() {
            continue;
        }
        let subq_val = &row_data[0];

        if subq_val.is_null() {
            has_null = true;
            continue;
        }

        if compare_values(&val, subq_val) == Ordering::Equal {
            found = true;
            break;
        }
    }

    if !found && has_null {
        return Ok(Value::Null);
    }

    Ok(Value::Bit(if negated { !found } else { found }))
}

/// Executes an `APPLY` subquery with statement-scoped memoization on its outer correlation keys.
pub(crate) fn execute_apply_subquery_cached(
    stmt: &crate::ast::SelectStmt,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Arc<QueryResult>, DbError> {
    let stmt_key = stmt as *const crate::ast::SelectStmt as usize;
    if ctx.session.extras.query_subquery_cache.is_some() {
        let (outer_exprs_opt, is_uncorr) = match classify_and_get_entry(stmt, stmt_key, &[], ctx, catalog) {
            ClassifiedMode::Uncorrelated => (None, true),
            ClassifiedMode::Correlated(exprs) => (Some(exprs), false),
            ClassifiedMode::Uncacheable => (None, false),
        };
        if is_uncorr {
            if let Some(UncorrCacheEntry::Cached(cached)) = ctx
                .session
                .extras
                .query_subquery_cache
                .as_ref()
                .and_then(|c| c.uncorrelated.get(&stmt_key))
            {
                return Ok(Arc::clone(&cached.result));
            }
            let result = execute_subquery_select_raw(stmt, ctx, catalog, storage, clock)?;
            let wrapped = Arc::new(build_cached_subquery(result));
            let res_arc = Arc::clone(&wrapped.result);
            if let Some(ref mut c) = ctx.session.extras.query_subquery_cache {
                c.uncorrelated
                    .insert(stmt_key, UncorrCacheEntry::Cached(wrapped));
            }
            return Ok(res_arc);
        }
        if let Some(outer_exprs) = outer_exprs_opt {
            if let Some(key) = eval_memo_key(&outer_exprs, &[], ctx, catalog, storage, clock) {
                if let Some(CorrCacheEntry::Memoized { queries, .. }) = ctx
                    .session
                    .extras
                    .query_subquery_cache
                    .as_ref()
                    .and_then(|c| c.correlated.get(&stmt_key))
                {
                    if let Some(cached) = queries.get(&key) {
                        return Ok(Arc::clone(&cached.result));
                    }
                }
                let result = execute_subquery_select_raw(stmt, ctx, catalog, storage, clock)?;
                let wrapped = Arc::new(build_cached_subquery(result));
                let res_arc = Arc::clone(&wrapped.result);
                if let Some(ref mut c) = ctx.session.extras.query_subquery_cache {
                    if let Some(CorrCacheEntry::Memoized { queries, .. }) =
                        c.correlated.get_mut(&stmt_key)
                    {
                        queries.insert(key, wrapped);
                    }
                }
                return Ok(res_arc);
            }
        }
    }
    let res = execute_subquery_select_raw(stmt, ctx, catalog, storage, clock)?;
    Ok(Arc::new(res))
}

fn execute_subquery_cached(
    stmt: &crate::ast::SelectStmt,
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Arc<CachedSubquery>, DbError> {
    let stmt_key = stmt as *const crate::ast::SelectStmt as usize;

    // Fast path: statement-scoped, zero-mutex cache (active for SELECT and DML).
    if ctx.session.extras.query_subquery_cache.is_some() {
        match classify_and_get_entry(stmt, stmt_key, row, ctx, catalog) {
            ClassifiedMode::Uncorrelated => {
                if let Some(UncorrCacheEntry::Cached(cached)) = ctx
                    .session
                    .extras
                    .query_subquery_cache
                    .as_ref()
                    .and_then(|c| c.uncorrelated.get(&stmt_key))
                {
                    return Ok(Arc::clone(cached));
                }
                let skip_binding = is_subquery_validated(stmt_key, ctx);
                let guard = OuterRowGuard::new(ctx, row, skip_binding);
                let result = execute_subquery_select_raw(stmt, guard.ctx, catalog, storage, clock)?;
                drop(guard);
                mark_subquery_validated(stmt_key, ctx);
                let wrapped = Arc::new(build_cached_subquery(result));
                if let Some(ref mut c) = ctx.session.extras.query_subquery_cache {
                    c.uncorrelated
                        .insert(stmt_key, UncorrCacheEntry::Cached(Arc::clone(&wrapped)));
                }
                return Ok(wrapped);
            }
            ClassifiedMode::Correlated(outer_exprs) => {
                if let Some(key) = eval_memo_key(&outer_exprs, row, ctx, catalog, storage, clock) {
                    if let Some(CorrCacheEntry::Memoized { queries, .. }) = ctx
                        .session
                        .extras
                        .query_subquery_cache
                        .as_ref()
                        .and_then(|c| c.correlated.get(&stmt_key))
                    {
                        if let Some(cached) = queries.get(&key) {
                            return Ok(Arc::clone(cached));
                        }
                    }
                    let skip_binding = is_subquery_validated(stmt_key, ctx);
                    let guard = OuterRowGuard::new(ctx, row, skip_binding);
                    let result =
                        execute_subquery_select_raw(stmt, guard.ctx, catalog, storage, clock)?;
                    drop(guard);
                    mark_subquery_validated(stmt_key, ctx);
                    let wrapped = Arc::new(build_cached_subquery(result));
                    if let Some(ref mut c) = ctx.session.extras.query_subquery_cache {
                        if let Some(CorrCacheEntry::Memoized { queries, .. }) =
                            c.correlated.get_mut(&stmt_key)
                        {
                            queries.insert(key, Arc::clone(&wrapped));
                        }
                    }
                    return Ok(wrapped);
                }
            }
            ClassifiedMode::Uncacheable => {}
        }
        let skip_binding = is_subquery_validated(stmt_key, ctx);
        let guard = OuterRowGuard::new(ctx, row, skip_binding);
        let result = execute_subquery_select_raw(stmt, guard.ctx, catalog, storage, clock)?;
        drop(guard);
        mark_subquery_validated(stmt_key, ctx);
        return Ok(Arc::new(build_cached_subquery(result)));
    }

    // Fallback when invoked outside a query/DML scope: reuse batch-scoped cache for pure literals.
    let guard = OuterRowGuard::new(ctx, row, false);
    let result = execute_subquery_select(stmt, guard.ctx, catalog, storage, clock)?;
    drop(guard);
    Ok(Arc::new(build_cached_subquery(result)))
}

fn execute_subquery_select_raw(
    stmt: &crate::ast::SelectStmt,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<QueryResult, DbError> {
    let qe = QueryExecutor {
        catalog,
        storage,
        clock,
    };
    qe.execute_select(RelationalQuery::from_ref(stmt), ctx)
}

fn execute_subquery_select(
    stmt: &crate::ast::SelectStmt,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<QueryResult, DbError> {
    if is_uncorrelated(stmt) {
        let key = format!("{:?}", stmt);
        {
            let cache = ctx.subquery_cache.lock();
            if let Some(cached) = cache.get(&key) {
                return Ok(cached.clone());
            }
        }

        let qe = QueryExecutor {
            catalog,
            storage,
            clock,
        };
        let result = qe.execute_select(RelationalQuery::from_ref(stmt), ctx)?;

        {
            let mut cache = ctx.subquery_cache.lock();
            cache.insert(key, result.clone());
        }
        return Ok(result);
    }

    let qe = QueryExecutor {
        catalog,
        storage,
        clock,
    };

    qe.execute_select(RelationalQuery::from_ref(stmt), ctx)
}

pub(super) fn is_uncorrelated(stmt: &crate::ast::SelectStmt) -> bool {
    let crate::ast::SelectStmt {
        from_clause,
        applies,
        projection,
        into_table,
        distinct: _,
        top,
        selection,
        group_by,
        having,
        order_by,
        offset,
        fetch,
        set_op,
        extra,
    } = stmt;
    // Destructure every field so future SelectStmt additions cannot bypass this check.
    // Only pure literal-only single-block SELECTs without FROM/APPLY/set_op/etc. are safe
    // to cache in the batch-scoped subquery_cache.
    from_clause.is_none()
        && applies.is_empty()
        && into_table.is_none()
        && top.is_none()
        && group_by.is_empty()
        && having.is_none()
        && order_by.is_empty()
        && offset.is_none()
        && fetch.is_none()
        && set_op.is_none()
        && extra.is_none()
        && projection.iter().all(|i| is_expr_uncorrelated(&i.expr))
        && selection.as_ref().is_none_or(is_expr_uncorrelated)
}

fn is_expr_uncorrelated(expr: &Expr) -> bool {
    match expr {
        Expr::Integer(_)
        | Expr::FloatLiteral(_)
        | Expr::BinaryLiteral(_)
        | Expr::String(_)
        | Expr::UnicodeString(_)
        | Expr::Null => true,
        Expr::Binary { left, right, .. } => {
            is_expr_uncorrelated(left) && is_expr_uncorrelated(right)
        }
        Expr::Unary { expr, .. } => is_expr_uncorrelated(expr),
        Expr::Cast { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::TryConvert { expr, .. } => is_expr_uncorrelated(expr),
        // Never cache FunctionCall in the batch-scoped subquery_cache: zero-arg and
        // side-effecting/volatile functions (NEWID, RAND, GETDATE, SCOPE_IDENTITY, UDFs, ...)
        // must be evaluated freshly instead of replaying a cached result.
        Expr::FunctionCall { .. } => false,
        _ => false,
    }
}

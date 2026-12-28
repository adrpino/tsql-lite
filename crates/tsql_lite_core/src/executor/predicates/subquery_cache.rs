use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::ast::{Expr, FromNode, TableFactor};
use crate::catalog::{Catalog, ColumnDef};
use crate::executor::clock::Clock;
use crate::executor::context::ExecutionContext;
use crate::executor::evaluator::eval_expr;
use crate::executor::model::{ContextTable, JoinedRow};
use crate::executor::result::QueryResult;
use crate::executor::session::{
    CachedInSet, CachedQuantBounds, CachedSubquery, CorrCacheEntry, MemoKey, UncorrCacheEntry,
};
use crate::executor::value_ops::{compare_values, HashKeyFamily, SqlHashKey};
use crate::storage::Storage;
use crate::types::Value;

use super::subquery::is_uncorrelated;

pub(super) fn build_cached_subquery(result: QueryResult) -> CachedSubquery {
    let (in_set, quant_bounds) = if result.columns.len() == 1 {
        let is_empty = result.rows.is_empty();
        let mut has_null = false;
        let mut inner_set = HashSet::with_capacity(result.rows.len());
        let mut family: Option<HashKeyFamily> = None;
        let mut uniform = true;
        let mut min_val: Option<Value> = None;
        let mut max_val: Option<Value> = None;
        for r in &result.rows {
            let Some(v) = r.first() else { continue };
            if v.is_null() {
                has_null = true;
                continue;
            }
            let hk = SqlHashKey::from_value(v);
            let fam = hk.family();
            match family {
                None => family = Some(fam),
                Some(prev) if prev != fam => {
                    uniform = false;
                }
                _ => {}
            }
            if uniform {
                match &min_val {
                    None => min_val = Some(v.clone()),
                    Some(cur) if compare_values(v, cur) == Ordering::Less => {
                        min_val = Some(v.clone());
                    }
                    _ => {}
                }
                match &max_val {
                    None => max_val = Some(v.clone()),
                    Some(cur) if compare_values(v, cur) == Ordering::Greater => {
                        max_val = Some(v.clone());
                    }
                    _ => {}
                }
            }
            inner_set.insert(hk);
        }
        let in_set = CachedInSet {
            inner_set,
            inner_family: if uniform {
                family
            } else {
                Some(HashKeyFamily::Mixed)
            },
            has_null,
        };
        let quant_bounds = CachedQuantBounds {
            min_val: if uniform { min_val } else { None },
            max_val: if uniform { max_val } else { None },
            family: if uniform { family } else { None },
            has_null,
            is_empty,
        };
        (Some(in_set), Some(quant_bounds))
    } else {
        (None, None)
    };
    CachedSubquery {
        result: Arc::new(result),
        in_set,
        quant_bounds,
    }
}

pub(super) fn is_subquery_validated(stmt_key: usize, ctx: &ExecutionContext) -> bool {
    ctx.session
        .extras
        .query_subquery_cache
        .as_ref()
        .is_some_and(|c| c.validated.contains(&stmt_key))
}

pub(super) fn mark_subquery_validated(stmt_key: usize, ctx: &mut ExecutionContext) {
    if let Some(ref mut c) = ctx.session.extras.query_subquery_cache {
        c.validated.insert(stmt_key);
    }
}

pub(super) enum ClassifiedMode {
    Uncorrelated,
    Correlated(Vec<Expr>),
    Uncacheable,
}

pub(super) fn classify_and_get_entry(
    stmt: &crate::ast::SelectStmt,
    stmt_key: usize,
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
) -> ClassifiedMode {
    if let Some(ref cache) = ctx.session.extras.query_subquery_cache {
        if let Some(entry) = cache.uncorrelated.get(&stmt_key) {
            return match entry {
                UncorrCacheEntry::Cached(_) => ClassifiedMode::Uncorrelated,
                UncorrCacheEntry::Uncacheable => match cache.correlated.get(&stmt_key) {
                    Some(CorrCacheEntry::Memoized { outer_exprs, .. }) => {
                        ClassifiedMode::Correlated(outer_exprs.clone())
                    }
                    _ => ClassifiedMode::Uncacheable,
                },
            };
        }
    }

    if is_uncorrelated(stmt) {
        return ClassifiedMode::Uncorrelated;
    }

    let mut outer_exprs = Vec::new();
    let cacheable = classify_stmt_refs(
        stmt,
        row,
        &ctx.row.outer_stack,
        &ctx.row.apply_stack,
        catalog,
        ctx,
        &mut outer_exprs,
    );

    if let Some(ref mut cache) = ctx.session.extras.query_subquery_cache {
        if !cacheable {
            cache
                .uncorrelated
                .insert(stmt_key, UncorrCacheEntry::Uncacheable);
            cache
                .correlated
                .insert(stmt_key, CorrCacheEntry::Uncacheable);
            return ClassifiedMode::Uncacheable;
        }
        if outer_exprs.is_empty() {
            return ClassifiedMode::Uncorrelated;
        }
        cache
            .uncorrelated
            .insert(stmt_key, UncorrCacheEntry::Uncacheable);
        cache.correlated.insert(
            stmt_key,
            CorrCacheEntry::Memoized {
                outer_exprs: outer_exprs.clone(),
                queries: HashMap::new(),
                exists: HashMap::new(),
            },
        );
        return ClassifiedMode::Correlated(outer_exprs);
    }
    ClassifiedMode::Uncacheable
}

pub(super) fn lookup_exists_cache(
    stmt: &crate::ast::SelectStmt,
    stmt_key: usize,
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
) -> Option<bool> {
    ctx.session.extras.query_subquery_cache.as_ref()?;
    match classify_and_get_entry(stmt, stmt_key, row, ctx, catalog) {
        ClassifiedMode::Uncorrelated => {
            if let Some(UncorrCacheEntry::Cached(cached)) = ctx
                .session
                .extras
                .query_subquery_cache
                .as_ref()
                .and_then(|c| c.uncorrelated.get(&stmt_key))
            {
                return Some(!cached.result.rows.is_empty());
            }
            None
        }
        ClassifiedMode::Correlated(_) => {
            // Checked in build_corr_memo_key_if_memoizable + store_exists_memo below;
            // here we only have no-eval cache peek when outer_exprs already known.
            None
        }
        ClassifiedMode::Uncacheable => None,
    }
}

pub(super) fn build_corr_memo_key_if_memoizable(
    stmt: &crate::ast::SelectStmt,
    stmt_key: usize,
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
) -> Option<Vec<MemoKey>> {
    // Only memoize exists when outer_exprs are simple direct column reads from `row`.
    let outer_exprs = match ctx
        .session
        .extras
        .query_subquery_cache
        .as_ref()
        .and_then(|c| c.correlated.get(&stmt_key))
    {
        Some(CorrCacheEntry::Memoized { outer_exprs, .. }) => outer_exprs.clone(),
        _ => match classify_and_get_entry(stmt, stmt_key, row, ctx, catalog) {
            ClassifiedMode::Correlated(exprs) => exprs,
            _ => return None,
        },
    };
    let mut keys = Vec::with_capacity(outer_exprs.len());
    for e in &outer_exprs {
        let val = resolve_direct_outer_col(e, row, ctx)?;
        keys.push(MemoKey::from_value(&val)?);
    }
    Some(keys)
}

pub(super) fn store_exists_memo(stmt_key: usize, key: Vec<MemoKey>, exists: bool, ctx: &mut ExecutionContext) {
    if let Some(CorrCacheEntry::Memoized {
        exists: map, ..
    }) = ctx
        .session
        .extras
        .query_subquery_cache
        .as_mut()
        .and_then(|c| c.correlated.get_mut(&stmt_key))
    {
        map.insert(key, exists);
    }
}

fn resolve_direct_outer_col(
    expr: &Expr,
    row: &[ContextTable],
    ctx: &ExecutionContext,
) -> Option<Value> {
    let Expr::QualifiedIdentifier(parts) = expr else {
        return None;
    };
    if parts.len() < 2 {
        return None;
    }
    let qual = &parts[parts.len() - 2];
    let col = &parts[parts.len() - 1];
    let find_in = |scope: &[ContextTable]| -> Option<Value> {
        for ct in scope {
            if ct.matches_qualifier(qual) {
                if let Some(idx) = ct
                    .table
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(col))
                {
                    return Some(
                        ct.row
                            .as_ref()
                            .and_then(|r| r.values.get(idx))
                            .cloned()
                            .unwrap_or(Value::Null),
                    );
                }
            }
        }
        None
    };
    if let Some(v) = find_in(row) {
        return Some(v);
    }
    for scope in ctx.row.apply_stack.iter().rev() {
        if let Some(v) = find_in(scope) {
            return Some(v);
        }
    }
    for scope in ctx.row.outer_stack.iter().rev() {
        if let Some(v) = find_in(scope) {
            return Some(v);
        }
    }
    None
}

pub(super) fn eval_memo_key(
    outer_exprs: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Option<Vec<MemoKey>> {
    let mut keys = Vec::with_capacity(outer_exprs.len());
    for e in outer_exprs {
        let val = if let Some(v) = resolve_direct_outer_col(e, row, ctx) {
            v
        } else {
            eval_expr(e, row, ctx, catalog, storage, clock).ok()?
        };
        keys.push(MemoKey::from_value(&val)?);
    }
    Some(keys)
}

fn is_deterministic_agg(name: &str) -> bool {
    matches!(
        name.to_ascii_uppercase().as_str(),
        "AVG" | "SUM" | "COUNT" | "COUNT_BIG" | "MIN" | "MAX"
    )
}

fn collect_from_tables(
    node: &FromNode,
    catalog: &dyn Catalog,
    ctx: &ExecutionContext,
    quals: &mut Vec<String>,
    table_count: &mut usize,
    single_cols: &mut Option<Vec<String>>,
) -> bool {
    match node {
        FromNode::Table(tr) => {
            if tr.pivot.is_some() || tr.unpivot.is_some() || tr.system_time.is_some() {
                return false;
            }
            let TableFactor::Named(ref obj) = tr.factor else {
                return false;
            };
            let schema = obj.schema_or_dbo();
            let resolved_name = ctx
                .resolve_table_name(&obj.name)
                .unwrap_or_else(|| obj.name.clone());
            // Do not cache a subquery reading the table currently being mutated by UPDATE/DELETE.
            let table_opt = catalog.find_table(schema, &resolved_name);
            if let (Some(mut_id), Some(t)) = (ctx.session.extras.mutation_target_id, table_opt) {
                if t.id == mut_id {
                    return false;
                }
            } else if table_opt.is_none() {
                return false;
            }
            let qual = tr.alias.as_deref().unwrap_or(&obj.name);
            quals.push(qual.to_ascii_lowercase());
            *table_count += 1;
            if *table_count == 1 {
                if let Some(t) = table_opt {
                    *single_cols = Some(
                        t.columns
                            .iter()
                            .map(|c: &ColumnDef| c.name.to_ascii_lowercase())
                            .collect(),
                    );
                }
            } else {
                *single_cols = None;
            }
            true
        }
        FromNode::Join { left, right, on, .. } => {
            if !collect_from_tables(left, catalog, ctx, quals, table_count, single_cols)
                || !collect_from_tables(right, catalog, ctx, quals, table_count, single_cols)
            {
                return false;
            }
            on.is_none()
        }
        FromNode::Aliased { .. } => false,
    }
}

fn classify_stmt_refs(
    stmt: &crate::ast::SelectStmt,
    row: &[ContextTable],
    outer_stack: &[JoinedRow],
    apply_stack: &[JoinedRow],
    catalog: &dyn Catalog,
    ctx: &ExecutionContext,
    outer_exprs: &mut Vec<Expr>,
) -> bool {
    if stmt.into_table.is_some()
        || !stmt.applies.is_empty()
        || stmt.set_op.is_some()
        || stmt.extra.is_some()
    {
        return false;
    }
    let Some(ref from_clause) = stmt.from_clause else {
        return false;
    };
    let mut quals = Vec::new();
    let mut table_count = 0usize;
    let mut single_cols: Option<Vec<String>> = None;
    if !collect_from_tables(
        from_clause,
        catalog,
        ctx,
        &mut quals,
        &mut table_count,
        &mut single_cols,
    ) {
        return false;
    }
    let proj_aliases: Vec<String> = stmt
        .projection
        .iter()
        .filter_map(|p| p.alias.as_ref().map(|a| a.to_ascii_lowercase()))
        .collect();

    let single_slice = single_cols.as_deref();
    for item in &stmt.projection {
        if !classify_expr_refs(
            &item.expr,
            &quals,
            single_slice,
            &[],
            row,
            outer_stack,
            apply_stack,
            outer_exprs,
        ) {
            return false;
        }
    }
    if let Some(ref sel) = stmt.selection {
        if !classify_expr_refs(
            sel,
            &quals,
            single_slice,
            &[],
            row,
            outer_stack,
            apply_stack,
            outer_exprs,
        ) {
            return false;
        }
    }
    for g in &stmt.group_by {
        if !classify_expr_refs(
            g,
            &quals,
            single_slice,
            &proj_aliases,
            row,
            outer_stack,
            apply_stack,
            outer_exprs,
        ) {
            return false;
        }
    }
    if let Some(ref h) = stmt.having {
        if !classify_expr_refs(
            h,
            &quals,
            single_slice,
            &[],
            row,
            outer_stack,
            apply_stack,
            outer_exprs,
        ) {
            return false;
        }
    }
    for o in &stmt.order_by {
        if !classify_expr_refs(
            &o.expr,
            &quals,
            single_slice,
            &proj_aliases,
            row,
            outer_stack,
            apply_stack,
            outer_exprs,
        ) {
            return false;
        }
    }
    if let Some(ref top) = stmt.top {
        if !classify_expr_refs(
            &top.value,
            &quals,
            single_slice,
            &[],
            row,
            outer_stack,
            apply_stack,
            outer_exprs,
        ) {
            return false;
        }
    }
    if let Some(ref off) = stmt.offset {
        if !classify_expr_refs(
            off,
            &quals,
            single_slice,
            &[],
            row,
            outer_stack,
            apply_stack,
            outer_exprs,
        ) {
            return false;
        }
    }
    if let Some(ref fetch) = stmt.fetch {
        if !classify_expr_refs(
            fetch,
            &quals,
            single_slice,
            &[],
            row,
            outer_stack,
            apply_stack,
            outer_exprs,
        ) {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn classify_expr_refs(
    expr: &Expr,
    inner_quals: &[String],
    single_cols: Option<&[String]>,
    extra_local: &[String],
    row: &[ContextTable],
    outer_stack: &[JoinedRow],
    apply_stack: &[JoinedRow],
    outer_exprs: &mut Vec<Expr>,
) -> bool {
    match expr {
        Expr::Integer(_)
        | Expr::FloatLiteral(_)
        | Expr::BinaryLiteral(_)
        | Expr::String(_)
        | Expr::UnicodeString(_)
        | Expr::Null
        | Expr::Wildcard => true,
        Expr::Identifier(name) => {
            if name.starts_with('@') {
                return true;
            }
            let lower = name.to_ascii_lowercase();
            single_cols.is_some_and(|cols| cols.iter().any(|c| c == &lower))
                || extra_local.iter().any(|a| a == &lower)
        }
        Expr::QualifiedIdentifier(parts) => {
            if parts.len() < 2 {
                return false;
            }
            let qual = &parts[parts.len() - 2];
            let col = &parts[parts.len() - 1];
            if inner_quals.iter().any(|q| q.eq_ignore_ascii_case(qual)) {
                return true;
            }
            let matches_scope = |scope: &[ContextTable]| {
                scope.iter().any(|ct| {
                    ct.matches_qualifier(qual)
                        && ct
                            .table
                            .columns
                            .iter()
                            .any(|c| c.name.eq_ignore_ascii_case(col))
                })
            };
            let in_outer = matches_scope(row)
                || apply_stack.iter().rev().any(|s| matches_scope(s))
                || outer_stack.iter().rev().any(|s| matches_scope(s));
            if !in_outer {
                return false;
            }
            if !outer_exprs.contains(expr) {
                if outer_exprs.len() >= 4 {
                    return false;
                }
                outer_exprs.push(expr.clone());
            }
            true
        }
        Expr::Binary { left, right, .. } => {
            classify_expr_refs(
                left,
                inner_quals,
                single_cols,
                extra_local,
                row,
                outer_stack,
                apply_stack,
                outer_exprs,
            ) && classify_expr_refs(
                right,
                inner_quals,
                single_cols,
                extra_local,
                row,
                outer_stack,
                apply_stack,
                outer_exprs,
            )
        }
        Expr::Unary { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::TryCast { expr: inner, .. }
        | Expr::Convert { expr: inner, .. }
        | Expr::TryConvert { expr: inner, .. }
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner) => classify_expr_refs(
            inner,
            inner_quals,
            single_cols,
            extra_local,
            row,
            outer_stack,
            apply_stack,
            outer_exprs,
        ),
        Expr::FunctionCall { name, args, .. } => {
            if !is_deterministic_agg(name) {
                return false;
            }
            args.iter().all(|a| {
                classify_expr_refs(
                    a,
                    inner_quals,
                    single_cols,
                    extra_local,
                    row,
                    outer_stack,
                    apply_stack,
                    outer_exprs,
                )
            })
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            operand.as_deref().is_none_or(|e| {
                classify_expr_refs(
                    e,
                    inner_quals,
                    single_cols,
                    extra_local,
                    row,
                    outer_stack,
                    apply_stack,
                    outer_exprs,
                )
            }) && when_clauses.iter().all(|wc| {
                classify_expr_refs(
                    &wc.condition,
                    inner_quals,
                    single_cols,
                    extra_local,
                    row,
                    outer_stack,
                    apply_stack,
                    outer_exprs,
                ) && classify_expr_refs(
                    &wc.result,
                    inner_quals,
                    single_cols,
                    extra_local,
                    row,
                    outer_stack,
                    apply_stack,
                    outer_exprs,
                )
            }) && else_result.as_deref().is_none_or(|e| {
                classify_expr_refs(
                    e,
                    inner_quals,
                    single_cols,
                    extra_local,
                    row,
                    outer_stack,
                    apply_stack,
                    outer_exprs,
                )
            })
        }
        _ => false,
    }
}

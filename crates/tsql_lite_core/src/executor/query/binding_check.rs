//! Lightweight pre-execution binding validator operating on `source_shape`
//! (even when a table has 0 rows) plus `apply_stack` / `outer_stack`.
//!
//! Catches SQL Server binding errors in precedence order before execution:
//! - Msg 1013: duplicate exposed table/alias names in a `FROM` clause
//! - Msg 164: `GROUP BY` expression containing only outer references
//! - Msg 4104: multi-part identifier prefix does not match any binding in scope
//! - Msg 207: invalid column name on a matched binding or unqualified reference
//! - Msg 107: qualified wildcard prefix does not match any binding in scope

use crate::ast::{Expr, SelectItem};
use crate::error::DbError;
use crate::executor::context::ExecutionContext;
use crate::executor::model::ContextTable;

use super::plan::RelationalQuery;

const DATEPART_FUNCS: &[&str] = &[
    "DATEADD",
    "DATEDIFF",
    "DATEDIFF_BIG",
    "DATEPART",
    "DATENAME",
    "DATETRUNC",
    "DATE_BUCKET",
];

fn msg_4104(qual: &str, col: &str) -> DbError {
    DbError::Custom {
        class: 16,
        number: 4104,
        message: format!("The multi-part identifier \"{qual}.{col}\" could not be bound."),
    }
}

fn msg_107(prefix: &str) -> DbError {
    DbError::Custom {
        class: 15,
        number: 107,
        message: format!(
            "The column prefix '{prefix}' does not match with a table name or alias name used in the query."
        ),
    }
}

fn msg_164() -> DbError {
    DbError::Custom {
        class: 15,
        number: 164,
        message: "Each GROUP BY expression must contain at least one column that is not an outer reference."
            .to_string(),
    }
}

fn msg_147() -> DbError {
    DbError::Custom {
        class: 15,
        number: 147,
        message: "An aggregate may not appear in the WHERE clause unless it is in a subquery contained in a HAVING clause or a select list, and the column being aggregated is an outer reference."
            .to_string(),
    }
}

#[inline]
fn is_aggregate_fn_name(name: &str) -> bool {
    match name.len() {
        3 => {
            name.eq_ignore_ascii_case("SUM")
                || name.eq_ignore_ascii_case("AVG")
                || name.eq_ignore_ascii_case("MIN")
                || name.eq_ignore_ascii_case("MAX")
                || name.eq_ignore_ascii_case("VAR")
        }
        4 => name.eq_ignore_ascii_case("VARP"),
        5 => name.eq_ignore_ascii_case("COUNT") || name.eq_ignore_ascii_case("STDEV"),
        6 => name.eq_ignore_ascii_case("STDEVP"),
        9 => name.eq_ignore_ascii_case("COUNT_BIG"),
        10 => name.eq_ignore_ascii_case("STRING_AGG"),
        _ => false,
    }
}

fn check_where_subquery_outer_aggregate(
    expr: &Expr,
    inner_shape: &[ContextTable],
    ctx: &ExecutionContext,
) -> Result<(), DbError> {
    match expr {
        Expr::FunctionCall { name, args, .. } if is_aggregate_fn_name(name) => {
            let mut has_local = false;
            let mut has_outer = false;
            for a in args {
                let (l, o) = scope_ref_flags(a, inner_shape, ctx);
                has_local |= l;
                has_outer |= o;
            }
            if !has_local && has_outer {
                return Err(msg_147());
            }
            Ok(())
        }
        Expr::Binary { left, right, .. } => {
            check_where_subquery_outer_aggregate(left, inner_shape, ctx)?;
            check_where_subquery_outer_aggregate(right, inner_shape, ctx)
        }
        Expr::Unary { expr: inner, .. }
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::Cast { expr: inner, .. }
        | Expr::TryCast { expr: inner, .. }
        | Expr::Convert { expr: inner, .. }
        | Expr::TryConvert { expr: inner, .. } => {
            check_where_subquery_outer_aggregate(inner, inner_shape, ctx)
        }
        Expr::FunctionCall { args, .. } => {
            for a in args {
                check_where_subquery_outer_aggregate(a, inner_shape, ctx)?;
            }
            Ok(())
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            if let Some(op) = operand {
                check_where_subquery_outer_aggregate(op, inner_shape, ctx)?;
            }
            for wc in when_clauses {
                check_where_subquery_outer_aggregate(&wc.condition, inner_shape, ctx)?;
                check_where_subquery_outer_aggregate(&wc.result, inner_shape, ctx)?;
            }
            if let Some(el) = else_result {
                check_where_subquery_outer_aggregate(el, inner_shape, ctx)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn msg_1013(left_name: &str, right_name: &str) -> DbError {
    DbError::Custom {
        class: 16,
        number: 1013,
        message: format!(
            "The objects \"{left_name}\" and \"{right_name}\" in the FROM clause have the same exposed names. Use correlation names to distinguish them."
        ),
    }
}

fn format_exposed_object(ct: &ContextTable) -> String {
    if ct.table.schema_name.is_empty() {
        ct.table.name.clone()
    } else {
        format!("{}.{}", ct.table.schema_name, ct.table.name)
    }
}

/// Rejects two joined `FROM` sources that share the same exposed correlation/table name
/// (SQL Server Msg 1013).
pub(crate) fn check_duplicate_from_aliases(
    left: &[ContextTable],
    right: &[ContextTable],
) -> Result<(), DbError> {
    for l in left {
        for r in right {
            if l.matches_alias(&r.alias) {
                return Err(msg_1013(
                    &format_exposed_object(l),
                    &format_exposed_object(r),
                ));
            }
        }
    }
    Ok(())
}

#[inline]
fn is_identity_pseudo_col(name: &str) -> bool {
    match name.len() {
        9 => name.eq_ignore_ascii_case("$IDENTITY"),
        11 => name.eq_ignore_ascii_case("IDENTITYCOL"),
        _ => false,
    }
}

fn msg_209(col: &str) -> DbError {
    DbError::Custom {
        class: 16,
        number: 209,
        message: format!("Ambiguous column name '{col}'."),
    }
}

fn count_column_matches(tables: &[ContextTable], col_name: &str) -> usize {
    tables
        .iter()
        .filter(|ct| {
            (is_identity_pseudo_col(col_name)
                && ct.table.columns.iter().any(|c| c.identity.is_some()))
                || ct
                    .table
                    .columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(col_name))
        })
        .count()
}

fn has_column(tables: &[ContextTable], col_name: &str) -> bool {
    count_column_matches(tables, col_name) > 0
}

fn has_qualifier(tables: &[ContextTable], qual: &str) -> bool {
    tables.iter().any(|ct| ct.matches_qualifier(qual))
}

fn has_qualified_column(tables: &[ContextTable], qual: &str, col_name: &str) -> bool {
    tables.iter().any(|ct| {
        ct.matches_qualifier(qual)
            && ((is_identity_pseudo_col(col_name)
                && ct.table.columns.iter().any(|c| c.identity.is_some()))
                || ct
                    .table
                    .columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(col_name)))
    })
}

fn count_output_aliases(projection: &[SelectItem], name: &str) -> usize {
    projection
        .iter()
        .filter(|item| {
            if let Some(a) = item.alias.as_deref() {
                return a.eq_ignore_ascii_case(name);
            }
            match &item.expr {
                Expr::Identifier(c) => c.eq_ignore_ascii_case(name),
                Expr::QualifiedIdentifier(parts) => {
                    parts.last().is_some_and(|c| c.eq_ignore_ascii_case(name))
                }
                _ => false,
            }
        })
        .count()
}

fn is_output_alias(projection: &[SelectItem], name: &str) -> bool {
    count_output_aliases(projection, name) == 1
}

/// Checks whether a qualified wildcard prefix exists in the local shape or any outer
/// `APPLY`/subquery scope.
pub(crate) fn qualifier_in_any_scope(
    qual: &str,
    shape: &[ContextTable],
    ctx: &ExecutionContext,
) -> bool {
    has_qualifier(shape, qual)
        || ctx.row.apply_stack.iter().any(|r| has_qualifier(r, qual))
        || ctx.row.outer_stack.iter().any(|r| has_qualifier(r, qual))
}

#[inline]
fn skip_first_datepart_arg(name: &str) -> bool {
    if !(7..=12).contains(&name.len()) {
        return false;
    }
    DATEPART_FUNCS.iter().any(|f| name.eq_ignore_ascii_case(f))
}

fn is_system_bare_ident(name: &str) -> bool {
    name.starts_with('@')
        || name.eq_ignore_ascii_case("CURRENT_TIMESTAMP")
        || name.eq_ignore_ascii_case("CURRENT_USER")
        || name.eq_ignore_ascii_case("SESSION_USER")
        || name.eq_ignore_ascii_case("SYSTEM_USER")
        || name.eq_ignore_ascii_case("USER")
        || name.eq_ignore_ascii_case("DEFAULT")
        || name.eq_ignore_ascii_case("NULL")
        || name.eq_ignore_ascii_case("TRUE")
        || name.eq_ignore_ascii_case("FALSE")
}

/// Validates column and qualifier references in `expr` against `shape` and outer scopes,
/// without descending into nested subqueries (those validate against their own shapes).
pub(crate) fn validate_expr_binding(
    expr: &Expr,
    shape: &[ContextTable],
    ctx: &ExecutionContext,
    projection_for_order: Option<&[SelectItem]>,
) -> Result<(), DbError> {
    match expr {
        Expr::Identifier(name) => {
            if is_system_bare_ident(name) {
                return Ok(());
            }
            if projection_for_order.is_some_and(|p| is_output_alias(p, name)) {
                return Ok(());
            }
            let local_matches = count_column_matches(shape, name);
            if local_matches > 1 {
                return Err(msg_209(name));
            }
            if local_matches == 1
                || ctx.row.apply_stack.iter().any(|r| has_column(r, name))
                || ctx.row.outer_stack.iter().any(|r| has_column(r, name))
            {
                return Ok(());
            }
            Err(DbError::column_not_found(name))
        }
        Expr::QualifiedIdentifier(parts) if parts.len() >= 2 => {
            let col_name = parts.last().map(String::as_str).unwrap_or("");
            let qual = parts[parts.len() - 2].as_str();
            if has_qualified_column(shape, qual, col_name)
                || ctx
                    .row
                    .apply_stack
                    .iter()
                    .any(|r| has_qualified_column(r, qual, col_name))
                || ctx
                    .row
                    .outer_stack
                    .iter()
                    .any(|r| has_qualified_column(r, qual, col_name))
            {
                return Ok(());
            }
            if qualifier_in_any_scope(qual, shape, ctx) {
                return Err(DbError::column_not_found(col_name));
            }
            Err(msg_4104(qual, col_name))
        }
        Expr::QualifiedWildcard(parts) => {
            let Some(qual) = parts.last() else {
                return Ok(());
            };
            if qualifier_in_any_scope(qual, shape, ctx) {
                return Ok(());
            }
            Err(msg_107(qual))
        }
        Expr::FunctionCall {
            name,
            args,
            within_group,
        } => {
            let skip_first = skip_first_datepart_arg(name);
            for (idx, a) in args.iter().enumerate() {
                if skip_first && idx == 0 {
                    continue;
                }
                if matches!(a, Expr::Wildcard) {
                    continue;
                }
                validate_expr_binding(a, shape, ctx, projection_for_order)?;
            }
            if let Some(wg) = within_group {
                for o in wg.iter() {
                    validate_expr_binding(&o.expr, shape, ctx, projection_for_order)?;
                }
            }
            Ok(())
        }
        Expr::WindowFunction(wf) => {
            for p in &wf.partition_by {
                validate_expr_binding(p, shape, ctx, projection_for_order)?;
            }
            for o in &wf.order_by {
                validate_expr_binding(&o.expr, shape, ctx, projection_for_order)?;
            }
            for a in &wf.args {
                validate_expr_binding(a, shape, ctx, projection_for_order)?;
            }
            Ok(())
        }
        Expr::Binary { left, right, .. } => {
            validate_expr_binding(left, shape, ctx, projection_for_order)?;
            validate_expr_binding(right, shape, ctx, projection_for_order)
        }
        Expr::Unary { expr: inner, .. }
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::Cast { expr: inner, .. }
        | Expr::TryCast { expr: inner, .. }
        | Expr::Convert { expr: inner, .. }
        | Expr::TryConvert { expr: inner, .. } => {
            validate_expr_binding(inner, shape, ctx, projection_for_order)
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            if let Some(op) = operand {
                validate_expr_binding(op, shape, ctx, projection_for_order)?;
            }
            for wc in when_clauses {
                validate_expr_binding(&wc.condition, shape, ctx, projection_for_order)?;
                validate_expr_binding(&wc.result, shape, ctx, projection_for_order)?;
            }
            if let Some(el) = else_result {
                validate_expr_binding(el, shape, ctx, projection_for_order)?;
            }
            Ok(())
        }
        Expr::InList { expr: inner, list, .. } => {
            validate_expr_binding(inner, shape, ctx, projection_for_order)?;
            for item in list {
                validate_expr_binding(item, shape, ctx, projection_for_order)?;
            }
            Ok(())
        }
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            validate_expr_binding(inner, shape, ctx, projection_for_order)?;
            validate_expr_binding(low, shape, ctx, projection_for_order)?;
            validate_expr_binding(high, shape, ctx, projection_for_order)
        }
        Expr::Like {
            expr: inner,
            pattern,
            escape,
            ..
        } => {
            validate_expr_binding(inner, shape, ctx, projection_for_order)?;
            validate_expr_binding(pattern, shape, ctx, projection_for_order)?;
            if let Some(esc) = escape {
                validate_expr_binding(esc, shape, ctx, projection_for_order)?;
            }
            Ok(())
        }
        Expr::InSubquery { expr: inner, .. } => {
            validate_expr_binding(inner, shape, ctx, projection_for_order)
        }
        Expr::NextValueFor { over_order_by, .. } => {
            for o in over_order_by {
                validate_expr_binding(&o.expr, shape, ctx, projection_for_order)?;
            }
            Ok(())
        }
        Expr::Wildcard
        | Expr::Integer(_)
        | Expr::FloatLiteral(_)
        | Expr::BinaryLiteral(_)
        | Expr::String(_)
        | Expr::UnicodeString(_)
        | Expr::Null
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::QualifiedIdentifier(_) => Ok(()),
    }
}

fn scope_ref_flags(expr: &Expr, shape: &[ContextTable], ctx: &ExecutionContext) -> (bool, bool) {
    match expr {
        Expr::Identifier(name) => {
            if is_system_bare_ident(name) {
                return (false, false);
            }
            if has_column(shape, name) {
                (true, false)
            } else if ctx.row.apply_stack.iter().any(|r| has_column(r, name))
                || ctx.row.outer_stack.iter().any(|r| has_column(r, name))
            {
                (false, true)
            } else {
                (false, false)
            }
        }
        Expr::QualifiedIdentifier(parts) if parts.len() >= 2 => {
            let col = parts.last().map(String::as_str).unwrap_or("");
            let qual = parts[parts.len() - 2].as_str();
            if has_qualified_column(shape, qual, col) {
                (true, false)
            } else if ctx
                .row
                .apply_stack
                .iter()
                .any(|r| has_qualified_column(r, qual, col))
                || ctx
                    .row
                    .outer_stack
                    .iter()
                    .any(|r| has_qualified_column(r, qual, col))
            {
                (false, true)
            } else {
                (false, false)
            }
        }
        Expr::Binary { left, right, .. } => {
            let (l1, o1) = scope_ref_flags(left, shape, ctx);
            let (l2, o2) = scope_ref_flags(right, shape, ctx);
            (l1 || l2, o1 || o2)
        }
        Expr::Unary { expr: inner, .. }
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::Cast { expr: inner, .. }
        | Expr::TryCast { expr: inner, .. }
        | Expr::Convert { expr: inner, .. }
        | Expr::TryConvert { expr: inner, .. } => scope_ref_flags(inner, shape, ctx),
        Expr::FunctionCall { name, args, .. } => {
            let skip_first = skip_first_datepart_arg(name);
            let mut local = false;
            let mut outer = false;
            for (idx, a) in args.iter().enumerate() {
                if skip_first && idx == 0 {
                    continue;
                }
                let (l, o) = scope_ref_flags(a, shape, ctx);
                local |= l;
                outer |= o;
            }
            (local, outer)
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            let mut local = false;
            let mut outer = false;
            if let Some(op) = operand {
                let (l, o) = scope_ref_flags(op, shape, ctx);
                local |= l;
                outer |= o;
            }
            for wc in when_clauses {
                let (l1, o1) = scope_ref_flags(&wc.condition, shape, ctx);
                let (l2, o2) = scope_ref_flags(&wc.result, shape, ctx);
                local |= l1 || l2;
                outer |= o1 || o2;
            }
            if let Some(el) = else_result {
                let (l, o) = scope_ref_flags(el, shape, ctx);
                local |= l;
                outer |= o;
            }
            (local, outer)
        }
        _ => (false, false),
    }
}

pub(crate) fn validate_query_binding(
    executor: &super::QueryExecutor<'_>,
    query: &RelationalQuery<'_>,
    source_shape: Option<&[ContextTable]>,
    ctx: &mut ExecutionContext,
    check_where: bool,
) -> Result<(), DbError> {
    if ctx.frame.skip_binding_check {
        return Ok(());
    }
    let Some(shape) = source_shape else {
        return Ok(());
    };
    if shape.is_empty() {
        return Ok(());
    }

    if check_where {
        if let Some(ref pred) = query.filter.selection {
            validate_expr_binding(pred, shape, ctx, None)?;
            validate_nested_subqueries_in_expr_ctx(executor, pred, shape, ctx, true)?;
        }
    }
    for g in query.filter.group_by.iter() {
        if matches!(g, Expr::Integer(_)) {
            return Err(msg_164());
        }
        validate_expr_binding(g, shape, ctx, None)?;
        let (has_local, has_outer) = scope_ref_flags(g, shape, ctx);
        if !has_local && has_outer {
            return Err(msg_164());
        }
    }
    if let Some(ref h) = query.filter.having {
        validate_expr_binding(h, shape, ctx, None)?;
        validate_nested_subqueries_in_expr_ctx(executor, h, shape, ctx, false)?;
    }
    for item in query.projection.items.iter() {
        validate_expr_binding(&item.expr, shape, ctx, None)?;
        validate_nested_subqueries_in_expr_ctx(executor, &item.expr, shape, ctx, false)?;
    }
    for o in query.sort.order_by.iter() {
        validate_expr_binding(&o.expr, shape, ctx, Some(query.projection.items.as_ref()))?;
    }
    Ok(())
}

/// Validates an `APPLY` subquery against its resolved `FROM` shape with the outer row shape
/// pushed onto `apply_stack` — catches unbound/hidden prefixes even when the outer input is empty.
pub(crate) fn validate_apply_subquery_binding(
    executor: &super::QueryExecutor<'_>,
    subquery: &crate::ast::SelectStmt,
    outer_shape: &[ContextTable],
    ctx: &mut ExecutionContext,
) -> Result<(), DbError> {
    if outer_shape.is_empty() {
        return Ok(());
    }
    let sub_query = super::plan::RelationalQuery::from_ref(subquery);
    if let Some(crate::ast::FromNode::Table(tref)) = sub_query.from_clause.as_deref() {
        if let crate::ast::TableFactor::Values { rows, .. } = &tref.factor {
            for row_exprs in rows {
                for expr in row_exprs {
                    validate_expr_binding(expr, outer_shape, ctx, None)?;
                }
            }
            return Ok(());
        }
    }
    let inner_shape = match sub_query.from_clause.as_deref() {
        Some(from_node) => match super::from_tree::resolve_from_shape(executor, from_node, ctx) {
            Some(s) => s,
            None => return Ok(()),
        },
        None => Vec::new(),
    };
    ctx.push_apply_row(outer_shape.to_vec());
    let res = if inner_shape.is_empty() {
        validate_query_binding(executor, &sub_query, Some(outer_shape), ctx, true)
    } else {
        validate_query_binding(executor, &sub_query, Some(&inner_shape), ctx, true)
    };
    ctx.pop_apply_row();
    res
}

/// Resolves the exposed alias and column list of an `APPLY` clause without executing it on rows,
/// so chained `APPLY` clauses (and `JOIN`s desugared after `APPLY`) remain visible during
/// empty-input binding validation. Returns `None` if the column set cannot be proven statically.
pub(crate) fn resolve_apply_output_table(
    executor: &super::QueryExecutor<'_>,
    apply: &crate::ast::ApplyClause,
    outer_shape: &[ContextTable],
    ctx: &mut ExecutionContext,
) -> Option<ContextTable> {
    let sub_query = super::plan::RelationalQuery::from_ref(&apply.subquery);
    let inner_shape = match sub_query.from_clause.as_deref() {
        Some(from_node) => super::from_tree::resolve_from_shape(executor, from_node, ctx)?,
        None => Vec::new(),
    };
    let scope: &[ContextTable] = if inner_shape.is_empty() {
        outer_shape
    } else {
        &inner_shape
    };
    let mut cols: Vec<String> = Vec::new();
    for item in sub_query.projection.items.iter() {
        match &item.expr {
            Expr::Wildcard => {
                if scope.is_empty() {
                    return None;
                }
                for ct in scope {
                    for c in &ct.table.columns {
                        cols.push(c.name.clone());
                    }
                }
            }
            Expr::QualifiedWildcard(parts) => {
                let prefix = parts.last()?;
                let mut matched = false;
                for ct in scope {
                    if ct.matches_qualifier(prefix) {
                        matched = true;
                        for c in &ct.table.columns {
                            cols.push(c.name.clone());
                        }
                    }
                }
                if !matched {
                    return None;
                }
            }
            _ => {
                if let Some(ref alias) = item.alias {
                    cols.push(alias.clone());
                } else if let Expr::Identifier(name) = &item.expr {
                    cols.push(name.clone());
                } else if let Expr::QualifiedIdentifier(parts) = &item.expr {
                    cols.push(parts.last()?.clone());
                } else {
                    return None;
                }
            }
        }
    }
    if cols.is_empty() {
        return None;
    }
    let table_def = crate::catalog::TableDef {
        id: 0,
        schema_id: 1,
        schema_name: "dbo".to_string(),
        name: apply.alias.clone(),
        columns: cols
            .into_iter()
            .enumerate()
            .map(|(i, name)| crate::catalog::ColumnDef {
                id: (i + 1) as u32,
                name,
                data_type: crate::types::DataType::NVarChar { max_len: 0 },
                nullable: true,
                primary_key: false,
                unique: false,
                identity: None,
                default: None,
                default_constraint_name: None,
                check: None,
                check_constraint_name: None,
                computed_expr: None,
                collation: None,
                is_clustered: false,
                ansi_padding_on: true,
                is_rowversion: false,
            })
            .collect(),
        check_constraints: Vec::new(),
        foreign_keys: Vec::new(),
        unique_constraints: Vec::new(),
    };
    Some(
        ContextTable {
            table: std::sync::Arc::new(table_def),
            alias: std::sync::Arc::from(apply.alias.as_str()),
            row: None,
            storage_index: None,
            source_aliases: Vec::new(),
        }
        .null_row(),
    )
}

pub(crate) fn validate_nested_subqueries_in_where(
    executor: &super::QueryExecutor<'_>,
    expr: &Expr,
    outer_shape: &[ContextTable],
    ctx: &mut ExecutionContext,
) -> Result<(), DbError> {
    validate_nested_subqueries_in_expr_ctx(executor, expr, outer_shape, ctx, true)
}

fn validate_nested_subqueries_in_expr_ctx(
    executor: &super::QueryExecutor<'_>,
    expr: &Expr,
    outer_shape: &[ContextTable],
    ctx: &mut ExecutionContext,
    in_where_clause: bool,
) -> Result<(), DbError> {
    let check_sub = |sub: &crate::ast::SelectStmt, ctx: &mut ExecutionContext| -> Result<(), DbError> {
        let sub_query = super::plan::RelationalQuery::from_ref(sub);
        let Some(from_node) = sub_query.from_clause.as_deref() else {
            return Ok(());
        };
        let Some(inner_shape) = super::from_tree::resolve_from_shape(executor, from_node, ctx)
        else {
            return Ok(());
        };
        ctx.row.outer_stack.push(outer_shape.to_vec());
        let mut res = validate_query_binding(executor, &sub_query, Some(&inner_shape), ctx, true);
        if res.is_ok() && in_where_clause {
            for item in sub_query.projection.items.iter() {
                res = check_where_subquery_outer_aggregate(&item.expr, &inner_shape, ctx);
                if res.is_err() {
                    break;
                }
            }
        }
        ctx.row.outer_stack.pop();
        res
    };
    match expr {
        Expr::Subquery(sub) | Expr::Exists { subquery: sub, .. } => check_sub(sub, ctx),
        Expr::InSubquery {
            expr: inner,
            subquery: sub,
            ..
        } => {
            validate_nested_subqueries_in_expr_ctx(
                executor,
                inner,
                outer_shape,
                ctx,
                in_where_clause,
            )?;
            check_sub(sub, ctx)
        }
        Expr::Binary { left, right, .. } => {
            validate_nested_subqueries_in_expr_ctx(
                executor,
                left,
                outer_shape,
                ctx,
                in_where_clause,
            )?;
            validate_nested_subqueries_in_expr_ctx(
                executor,
                right,
                outer_shape,
                ctx,
                in_where_clause,
            )
        }
        Expr::Unary { expr: inner, .. }
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::Cast { expr: inner, .. }
        | Expr::TryCast { expr: inner, .. }
        | Expr::Convert { expr: inner, .. }
        | Expr::TryConvert { expr: inner, .. } => validate_nested_subqueries_in_expr_ctx(
            executor,
            inner,
            outer_shape,
            ctx,
            in_where_clause,
        ),
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            if let Some(op) = operand {
                validate_nested_subqueries_in_expr_ctx(
                    executor,
                    op,
                    outer_shape,
                    ctx,
                    in_where_clause,
                )?;
            }
            for wc in when_clauses {
                validate_nested_subqueries_in_expr_ctx(
                    executor,
                    &wc.condition,
                    outer_shape,
                    ctx,
                    in_where_clause,
                )?;
                validate_nested_subqueries_in_expr_ctx(
                    executor,
                    &wc.result,
                    outer_shape,
                    ctx,
                    in_where_clause,
                )?;
            }
            if let Some(el) = else_result {
                validate_nested_subqueries_in_expr_ctx(
                    executor,
                    el,
                    outer_shape,
                    ctx,
                    in_where_clause,
                )?;
            }
            Ok(())
        }
        Expr::FunctionCall { args, .. } => {
            for a in args {
                validate_nested_subqueries_in_expr_ctx(
                    executor,
                    a,
                    outer_shape,
                    ctx,
                    in_where_clause,
                )?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ColumnDef, TableDef};
    use crate::types::DataType;
    use std::sync::Arc;

    fn make_ct(schema: &str, table: &str, alias: &str, cols: &[&str]) -> ContextTable {
        ContextTable {
            table: Arc::new(TableDef {
                id: 1,
                schema_id: 1,
                schema_name: schema.to_string(),
                name: table.to_string(),
                columns: cols
                    .iter()
                    .enumerate()
                    .map(|(i, c)| ColumnDef {
                        id: (i + 1) as u32,
                        name: (*c).to_string(),
                        data_type: DataType::Int,
                        nullable: true,
                        primary_key: false,
                        unique: false,
                        identity: None,
                        default: None,
                        default_constraint_name: None,
                        check: None,
                        check_constraint_name: None,
                        computed_expr: None,
                        collation: None,
                        is_clustered: false,
                        ansi_padding_on: true,
                        is_rowversion: false,
                    })
                    .collect(),
                check_constraints: Vec::new(),
                foreign_keys: Vec::new(),
                unique_constraints: Vec::new(),
            }),
            alias: Arc::from(alias),
            row: None,
            storage_index: None,
            source_aliases: Vec::new(),
        }
    }

    #[test]
    fn duplicate_from_aliases_returns_msg_1013() {
        let l = vec![make_ct("dbo", "Emp", "Emp", &["Id"])];
        let r = vec![make_ct("dbo", "Emp", "Emp", &["Id"])];
        let err = check_duplicate_from_aliases(&l, &r).unwrap_err();
        assert_eq!(err.number(), 1013);

        let r_aliased = vec![make_ct("dbo", "Emp", "e2", &["Id"])];
        assert!(check_duplicate_from_aliases(&l, &r_aliased).is_ok());
    }
}

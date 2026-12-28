use crate::ast::{BinaryOp, Expr, OrderByExpr};
use crate::catalog::Catalog;

use crate::executor::model::{BoundTable, JoinedRow};
use crate::executor::physical::ScanStrategy;

pub(crate) fn choose_scan_strategy_with_outer(
    bound: &BoundTable,
    predicate: Option<&Expr>,
    order_by: &[OrderByExpr],
    catalog: &dyn Catalog,
    outer_stack: &[JoinedRow],
    apply_stack: &[JoinedRow],
    allow_outer_seek: bool,
) -> ScanStrategy {
    let indexes: Vec<&crate::catalog::IndexDef> = catalog
        .get_indexes()
        .iter()
        .filter(|idx| idx.table_id == bound.table.id)
        .map(|idx| idx.as_ref())
        .collect();
    if indexes.is_empty() {
        return ScanStrategy::TableScan;
    }

    // P1: Try all indexes, not just the first one
    for idx in &indexes {
        let Some(first_col_id) = idx.column_ids.first() else {
            continue;
        };
        let Some(first_col) = bound.table.columns.iter().find(|c| c.id == *first_col_id) else {
            continue;
        };

        if let Some(pred) = predicate {
            if let Some((op, _)) = extract_index_predicate_rhs_with_outer(
                Some(pred),
                &bound.alias,
                &first_col.name,
                outer_stack,
                apply_stack,
                allow_outer_seek,
            ) {
                if matches!(op, BinaryOp::Eq) {
                    return ScanStrategy::IndexSeek { index_id: idx.id };
                }
                return ScanStrategy::IndexScan { index_id: idx.id };
            }
        }
    }

    // P1: Check ORDER BY with any index
    if order_by.len() == 1 {
        if let Expr::QualifiedIdentifier(parts) = &order_by[0].expr {
            for idx in &indexes {
                let Some(first_col_id) = idx.column_ids.first() else {
                    continue;
                };
                let Some(first_col) = bound.table.columns.iter().find(|c| c.id == *first_col_id)
                else {
                    continue;
                };
                if parts.len() >= 2
                    && parts[0].eq_ignore_ascii_case(&bound.alias)
                    && parts[1].eq_ignore_ascii_case(&first_col.name)
                    && order_by[0].asc
                {
                    return ScanStrategy::IndexScan { index_id: idx.id };
                }
            }
        }
    }

    // Only use an index when the predicate/ORDER BY constrains the index's leading key column.
    ScanStrategy::TableScan
}

fn flip_cmp_op(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::Gte => BinaryOp::Lte,
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::Lte => BinaryOp::Gte,
        other => other,
    }
}

fn expr_matches_column(expr: &Expr, alias: &str, column: &str, allow_unqualified: bool) -> bool {
    match expr {
        Expr::Identifier(name) => {
            allow_unqualified && !name.starts_with('@') && name.eq_ignore_ascii_case(column)
        }
        Expr::QualifiedIdentifier(parts) => {
            parts.len() >= 2
                && parts[parts.len() - 2].eq_ignore_ascii_case(alias)
                && parts[parts.len() - 1].eq_ignore_ascii_case(column)
        }
        _ => false,
    }
}

/// Returns `true` if `expr` can be evaluated without any row binding (literals, `@vars`, or pure
/// arithmetic/casts over them).
pub(crate) fn is_row_independent_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Integer(_)
        | Expr::FloatLiteral(_)
        | Expr::String(_)
        | Expr::UnicodeString(_)
        | Expr::BinaryLiteral(_)
        | Expr::Null => true,
        Expr::Identifier(name) => name.starts_with('@'),
        Expr::Unary { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::TryConvert { expr, .. } => is_row_independent_expr(expr),
        Expr::Binary { left, right, .. } => {
            is_row_independent_expr(left) && is_row_independent_expr(right)
        }
        _ => false,
    }
}

fn is_outer_bound_expr(
    expr: &Expr,
    inner_alias: &str,
    outer_stack: &[JoinedRow],
    apply_stack: &[JoinedRow],
) -> bool {
    if outer_stack.is_empty() && apply_stack.is_empty() {
        return false;
    }
    let Expr::QualifiedIdentifier(parts) = expr else {
        return false;
    };
    if parts.len() < 2 {
        return false;
    }
    let qualifier = &parts[parts.len() - 2];
    let column = &parts[parts.len() - 1];
    if qualifier.eq_ignore_ascii_case(inner_alias) {
        return false;
    }
    let matches_scope = |rows: &[JoinedRow]| {
        rows.iter().rev().any(|scope| {
            scope.iter().any(|ct| {
                ct.matches_qualifier(qualifier)
                    && ct
                        .table
                        .columns
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(column))
            })
        })
    };
    matches_scope(apply_stack) || matches_scope(outer_stack)
}

fn is_index_rhs_expr(
    expr: &Expr,
    inner_alias: &str,
    outer_stack: &[JoinedRow],
    apply_stack: &[JoinedRow],
    allow_outer_seek: bool,
) -> bool {
    is_row_independent_expr(expr)
        || (allow_outer_seek && is_outer_bound_expr(expr, inner_alias, outer_stack, apply_stack))
}

pub(crate) fn extract_index_predicate_rhs_with_outer(
    predicate: Option<&Expr>,
    alias: &str,
    column: &str,
    outer_stack: &[JoinedRow],
    apply_stack: &[JoinedRow],
    allow_outer_seek: bool,
) -> Option<(BinaryOp, Expr)> {
    extract_index_predicate_rhs_scoped(
        predicate,
        alias,
        column,
        true,
        outer_stack,
        apply_stack,
        allow_outer_seek,
    )
}

fn extract_index_predicate_rhs_scoped(
    predicate: Option<&Expr>,
    alias: &str,
    column: &str,
    allow_unqualified: bool,
    outer_stack: &[JoinedRow],
    apply_stack: &[JoinedRow],
    allow_outer_seek: bool,
) -> Option<(BinaryOp, Expr)> {
    let pred = predicate?;
    match pred {
        Expr::Binary { left, op, right } => {
            if is_supported_index_op(*op) {
                if expr_matches_column(left, alias, column, allow_unqualified)
                    && is_index_rhs_expr(right, alias, outer_stack, apply_stack, allow_outer_seek)
                {
                    return Some((*op, (**right).clone()));
                }
                if expr_matches_column(right, alias, column, allow_unqualified)
                    && is_index_rhs_expr(left, alias, outer_stack, apply_stack, allow_outer_seek)
                {
                    return Some((flip_cmp_op(*op), (**left).clone()));
                }
            }
            if *op == BinaryOp::And {
                extract_index_predicate_rhs_scoped(
                    Some(left),
                    alias,
                    column,
                    allow_unqualified,
                    outer_stack,
                    apply_stack,
                    allow_outer_seek,
                )
                .or_else(|| {
                    extract_index_predicate_rhs_scoped(
                        Some(right),
                        alias,
                        column,
                        allow_unqualified,
                        outer_stack,
                        apply_stack,
                        allow_outer_seek,
                    )
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Extracts the most selective single-column `col <op> const` conjunct from `predicate` for
/// zero-clone slice pre-filtering in `TableScanIterator`. Prefers `Eq` (especially on PK/unique
/// columns) over inequality comparisons.
pub(crate) fn extract_fast_scan_predicate(
    predicate: &Expr,
    bound: &BoundTable,
    allow_unqualified: bool,
    outer_stack: &[JoinedRow],
    apply_stack: &[JoinedRow],
    allow_outer_seek: bool,
) -> Option<(usize, BinaryOp, Expr)> {
    let mut best: Option<(u8, usize, BinaryOp, Expr)> = None;
    for (col_idx, col) in bound.table.columns.iter().enumerate() {
        // Respect custom per-column collations by leaving them to full eval_predicate.
        if col.collation.is_some() {
            continue;
        }
        if let Some((op, rhs)) = extract_index_predicate_rhs_scoped(
            Some(predicate),
            &bound.alias,
            &col.name,
            allow_unqualified,
            outer_stack,
            apply_stack,
            allow_outer_seek,
        ) {
            let score = match (op, col.primary_key || col.unique) {
                (BinaryOp::Eq, true) => 3,
                (BinaryOp::Eq, false) => 2,
                _ => 1,
            };
            if best.as_ref().is_none_or(|b| score > b.0) {
                best = Some((score, col_idx, op, rhs));
                if score == 3 {
                    break;
                }
            }
        }
    }
    best.map(|(_, col_idx, op, rhs)| (col_idx, op, rhs))
}

fn is_supported_index_op(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Eq | BinaryOp::Gt | BinaryOp::Gte | BinaryOp::Lt | BinaryOp::Lte
    )
}

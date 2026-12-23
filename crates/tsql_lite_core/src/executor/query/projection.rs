use crate::ast::{Expr, SelectItem};
use crate::catalog::Catalog;
use crate::error::DbError;
use crate::storage::Storage;
use crate::types::{DataType, Value};

use super::super::clock::Clock;
use super::super::context::ExecutionContext;
use super::super::evaluator::eval_expr;
use super::super::model::JoinedRow;
use super::super::projection::{expand_projection_columns, expand_wildcard_values};
use super::super::result::QueryResult;

pub(crate) fn execute_flat_select(
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
    projection: &[SelectItem],
    rows: Vec<JoinedRow>,
    source_shape: Option<&JoinedRow>,
    ctx: &mut ExecutionContext,
) -> Result<QueryResult, DbError> {
    let schema_row = rows.first().or(source_shape);
    let columns = expand_projection_columns(projection, schema_row);
    let projected_rows = project_flat_rows(catalog, storage, clock, projection, &rows, ctx)?;

    let mut expr_types = expand_projection_types(projection, schema_row);
    // Preserve declared XML type for @var projections (needed for unescaped FOR XML embedding).
    if expr_types.len() == projection.len() {
        for (i, item) in projection.iter().enumerate() {
            if expr_types[i].is_none() {
                if let Expr::Identifier(var_name) = &item.expr {
                    if var_name.starts_with('@') {
                        if let Some((ty, _)) = ctx.session.variables.get(var_name) {
                            if matches!(ty, DataType::Xml) {
                                expr_types[i] = Some(DataType::Xml);
                            }
                        }
                    }
                }
            }
        }
    }
    let expr_nulls = expand_projection_nullabilities(projection, schema_row);
    let row_types = derive_types_from_rows(&projected_rows, columns.len());

    let mut column_types = Vec::with_capacity(columns.len());
    let mut column_nullabilities = Vec::with_capacity(columns.len());
    for i in 0..columns.len() {
        column_types.push(
            expr_types
                .get(i)
                .and_then(|t| t.clone())
                .or_else(|| row_types.get(i).and_then(|t| t.clone()))
                .unwrap_or(DataType::VarChar { max_len: 4000 }),
        );
        column_nullabilities.push(expr_nulls.get(i).copied().unwrap_or(true));
    }

    Ok(QueryResult {
        columns,
        column_types,
        column_nullabilities,
        rows: projected_rows,
        ..Default::default()
    })
}

/// Precomputed sequence values for `NEXT VALUE FOR seq OVER (ORDER BY ...)`,
/// stored column-wise (`(schema, name, values_by_row_idx)`) so there is one allocation
/// per sequence instead of one `HashMap` per row.
struct PrecomputedSequence {
    schema: String,
    name: String,
    values: Vec<i64>,
}

fn with_row_sequence_cache<T>(
    ctx: &mut ExecutionContext,
    initial: Vec<(String, String, i64)>,
    f: impl FnOnce(&mut ExecutionContext) -> T,
) -> T {
    let prev = ctx.session.extras.row_sequence_cache.replace(initial);
    let out = f(ctx);
    ctx.session.extras.row_sequence_cache = prev;
    out
}

fn visit_next_value_expr<'a>(
    expr: &'a Expr,
    out: &mut Vec<(&'a crate::ast::ObjectName, &'a [crate::ast::OrderByExpr])>,
) -> bool {
    match expr {
        Expr::NextValueFor {
            sequence_name,
            over_order_by,
        } => {
            if !over_order_by.is_empty() {
                out.push((sequence_name.as_ref(), over_order_by.as_slice()));
            }
            true
        }
        Expr::Binary { left, right, .. } => {
            let l = visit_next_value_expr(left, out);
            let r = visit_next_value_expr(right, out);
            l || r
        }
        Expr::Unary { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::TryConvert { expr, .. } => visit_next_value_expr(expr, out),
        Expr::FunctionCall { args, .. } => {
            let mut found = false;
            for a in args {
                if visit_next_value_expr(a, out) {
                    found = true;
                }
            }
            found
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            let mut found = operand
                .as_deref()
                .is_some_and(|e| visit_next_value_expr(e, out));
            for wc in when_clauses {
                if visit_next_value_expr(&wc.condition, out) {
                    found = true;
                }
                if visit_next_value_expr(&wc.result, out) {
                    found = true;
                }
            }
            if else_result
                .as_deref()
                .is_some_and(|e| visit_next_value_expr(e, out))
            {
                found = true;
            }
            found
        }
        _ => false,
    }
}

fn collect_ordered_sequences(
    projection: &[SelectItem],
) -> (
    Vec<(&crate::ast::ObjectName, &[crate::ast::OrderByExpr])>,
    bool,
) {
    let mut ordered = Vec::new();
    let mut any_next_value = false;
    for item in projection {
        if visit_next_value_expr(&item.expr, &mut ordered) {
            any_next_value = true;
        }
    }
    (ordered, any_next_value)
}

fn sort_indices_by_order_by(
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
    rows: &[JoinedRow],
    order_by: &[crate::ast::OrderByExpr],
    ctx: &mut ExecutionContext,
) -> Result<Vec<usize>, DbError> {
    let mut keys: Vec<(usize, Vec<Value>)> = Vec::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        let mut row_keys = Vec::with_capacity(order_by.len());
        for ob in order_by {
            row_keys.push(eval_expr(&ob.expr, row, ctx, catalog, storage, clock)?);
        }
        keys.push((idx, row_keys));
    }
    keys.sort_by(|a, b| {
        for (i, ob) in order_by.iter().enumerate() {
            let cmp = crate::executor::value_ops::compare_values(&a.1[i], &b.1[i]);
            let ord = if ob.asc { cmp } else { cmp.reverse() };
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        a.0.cmp(&b.0)
    });
    Ok(keys.into_iter().map(|(idx, _)| idx).collect())
}

fn precompute_ordered_sequences(
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
    ordered_seqs: &[(&crate::ast::ObjectName, &[crate::ast::OrderByExpr])],
    rows: &[JoinedRow],
    ctx: &mut ExecutionContext,
) -> Result<Vec<PrecomputedSequence>, DbError> {
    if ordered_seqs.is_empty() {
        return Ok(Vec::new());
    }
    let mut cols: Vec<PrecomputedSequence> = Vec::with_capacity(ordered_seqs.len());
    for &(seq_name, order_by) in ordered_seqs {
        let schema = seq_name.schema_or_dbo();
        if cols.iter().any(|c| {
            c.schema.eq_ignore_ascii_case(schema) && c.name.eq_ignore_ascii_case(&seq_name.name)
        }) {
            continue;
        }
        let indices = sort_indices_by_order_by(catalog, storage, clock, rows, order_by, ctx)?;
        let mut values = vec![0i64; rows.len()];
        for row_idx in indices {
            values[row_idx] = catalog.next_sequence_value_shared(schema, &seq_name.name)?;
        }
        cols.push(PrecomputedSequence {
            schema: schema.to_string(),
            name: seq_name.name.clone(),
            values,
        });
    }
    Ok(cols)
}

fn seed_row_sequences(precomputed: &[PrecomputedSequence], row_idx: usize) -> Vec<(String, String, i64)> {
    if precomputed.is_empty() {
        return Vec::new();
    }
    let mut seed = Vec::with_capacity(precomputed.len());
    for col in precomputed {
        seed.push((col.schema.clone(), col.name.clone(), col.values[row_idx]));
    }
    seed
}

fn project_single_row(
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
    projection: &[SelectItem],
    row: &JoinedRow,
    ctx: &mut ExecutionContext,
) -> Result<Vec<Value>, DbError> {
    let mut out = Vec::new();
    for item in projection {
        match &item.expr {
            Expr::Wildcard => out.extend(expand_wildcard_values(row)),
            Expr::QualifiedWildcard(parts) => {
                let Some(table_name) = parts.last() else {
                    continue;
                };
                out.extend(
                    crate::executor::projection::expand_qualified_wildcard_values(row, table_name),
                );
            }
            expr => {
                out.push(eval_expr(expr, row, ctx, catalog, storage, clock)?);
            }
        }
    }
    Ok(out)
}

pub(crate) fn project_flat_rows(
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
    projection: &[SelectItem],
    rows: &[JoinedRow],
    ctx: &mut ExecutionContext,
) -> Result<Vec<Vec<Value>>, DbError> {
    let masked_rows = crate::executor::masking::apply_dynamic_masking_to_rows(catalog, ctx, rows);
    let (ordered_seqs, has_next_value) = collect_ordered_sequences(projection);
    if !has_next_value {
        return masked_rows
            .iter()
            .map(|row| project_single_row(catalog, storage, clock, projection, row, ctx))
            .collect();
    }
    let precomputed =
        precompute_ordered_sequences(catalog, storage, clock, &ordered_seqs, &masked_rows, ctx)?;
    masked_rows
        .iter()
        .enumerate()
        .map(|(row_idx, row)| {
            let seed = seed_row_sequences(&precomputed, row_idx);
            with_row_sequence_cache(ctx, seed, |ctx| {
                project_single_row(catalog, storage, clock, projection, row, ctx)
            })
        })
        .collect()
}

fn derive_types_from_rows(rows: &[Vec<Value>], col_count: usize) -> Vec<Option<DataType>> {
    let mut out = vec![None; col_count];
    for row in rows {
        for (i, value) in row.iter().enumerate().take(col_count) {
            if out[i].is_none() {
                out[i] = value.data_type();
            }
        }
    }
    out
}

fn expand_projection_types(
    projection: &[SelectItem],
    sample: Option<&JoinedRow>,
) -> Vec<Option<DataType>> {
    let mut types = Vec::new();
    for item in projection {
        types.extend(expand_projection_item_types(item, sample));
    }
    types
}

fn expand_projection_item_types(
    item: &SelectItem,
    sample: Option<&JoinedRow>,
) -> Vec<Option<DataType>> {
    match &item.expr {
        Expr::Wildcard => {
            if let Some(row) = sample {
                row.iter()
                    .flat_map(|binding| {
                        binding
                            .table
                            .columns
                            .iter()
                            .map(|c| Some(c.data_type.clone()))
                    })
                    .collect()
            } else {
                vec![None]
            }
        }
        Expr::QualifiedWildcard(parts) => {
            if let Some(row) = sample {
                let table_name = match parts.last() {
                    Some(name) => name,
                    None => return vec![None],
                };
                row.iter()
                    .filter(|binding| {
                        binding.alias.eq_ignore_ascii_case(table_name)
                            || binding.table.name.eq_ignore_ascii_case(table_name)
                            || binding
                                .source_aliases
                                .iter()
                                .any(|a| a.eq_ignore_ascii_case(table_name))
                    })
                    .flat_map(|binding| {
                        binding
                            .table
                            .columns
                            .iter()
                            .map(|c| Some(c.data_type.clone()))
                    })
                    .collect()
            } else {
                vec![None]
            }
        }
        expr => vec![infer_expr_type(expr, sample)],
    }
}

fn infer_expr_type(expr: &Expr, sample: Option<&JoinedRow>) -> Option<DataType> {
    match expr {
        Expr::Identifier(name) => lookup_identifier_type(name, sample),
        Expr::QualifiedIdentifier(parts) => lookup_qualified_identifier_type(parts, sample),
        Expr::Integer(v) => Some(if *v >= i32::MIN as i64 && *v <= i32::MAX as i64 {
            DataType::Int
        } else {
            DataType::BigInt
        }),
        Expr::FloatLiteral(_) => Some(DataType::Float),
        Expr::BinaryLiteral(bytes) => Some(DataType::VarBinary {
            max_len: bytes.len().max(1) as u16,
        }),
        Expr::String(v) => Some(DataType::VarChar {
            max_len: v.len().max(1) as u16,
        }),
        Expr::UnicodeString(v) => Some(DataType::NVarChar {
            max_len: v.encode_utf16().count().max(1) as u16,
        }),
        Expr::Null => None,
        Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::InList { .. }
        | Expr::Between { .. }
        | Expr::Like { .. } => Some(DataType::Bit),
        Expr::Exists { .. } | Expr::InSubquery { .. } => Some(DataType::Bit),
        Expr::Cast { target, .. }
        | Expr::TryCast { target, .. }
        | Expr::Convert { target, .. }
        | Expr::TryConvert { target, .. } => Some(
            super::super::type_mapping::data_type_spec_to_runtime(target),
        ),
        Expr::Unary { op, expr: inner } => match op {
            crate::ast::UnaryOp::Not => Some(DataType::Bit),
            crate::ast::UnaryOp::Negate | crate::ast::UnaryOp::BitwiseNot => {
                infer_expr_type(inner, sample)
            }
        },
        Expr::Binary { left, op, right } => match op {
            crate::ast::BinaryOp::Eq
            | crate::ast::BinaryOp::NotEq
            | crate::ast::BinaryOp::Gt
            | crate::ast::BinaryOp::Lt
            | crate::ast::BinaryOp::Gte
            | crate::ast::BinaryOp::Lte
            | crate::ast::BinaryOp::And
            | crate::ast::BinaryOp::Or => Some(DataType::Bit),
            crate::ast::BinaryOp::Add => {
                let lt = infer_expr_type(left, sample);
                let rt = infer_expr_type(right, sample);
                if is_text_type(lt.as_ref()) || is_text_type(rt.as_ref()) {
                    Some(DataType::VarChar { max_len: 4000 })
                } else if matches!(lt, Some(DataType::Float)) || matches!(rt, Some(DataType::Float))
                {
                    Some(DataType::Float)
                } else {
                    Some(DataType::Int)
                }
            }
            crate::ast::BinaryOp::Subtract
            | crate::ast::BinaryOp::Multiply
            | crate::ast::BinaryOp::Divide
            | crate::ast::BinaryOp::Modulo
            | crate::ast::BinaryOp::BitwiseAnd
            | crate::ast::BinaryOp::BitwiseOr
            | crate::ast::BinaryOp::BitwiseXor => Some(DataType::Int),
        },
        Expr::FunctionCall { name, .. } => {
            if name.eq_ignore_ascii_case("COUNT") || name.eq_ignore_ascii_case("COUNT_DISTINCT") {
                Some(DataType::Int)
            } else if name.eq_ignore_ascii_case("COUNT_BIG")
                || name.eq_ignore_ascii_case("COUNT_BIG_DISTINCT")
            {
                Some(DataType::BigInt)
            } else {
                None
            }
        }
        Expr::Subquery(sub) => {
            if sub.for_xml().is_some_and(|fx| fx.type_directive) {
                Some(DataType::Xml)
            } else if sub.projection.len() == 1 {
                infer_expr_type(&sub.projection[0].expr, None)
            } else {
                None
            }
        }
        Expr::Case {
            when_clauses,
            else_result,
            ..
        } => {
            for clause in when_clauses {
                if let Some(t) = infer_expr_type(&clause.result, sample) {
                    return Some(t);
                }
            }
            else_result
                .as_ref()
                .and_then(|expr| infer_expr_type(expr, sample))
        }
        _ => None,
    }
}

fn is_text_type(t: Option<&DataType>) -> bool {
    matches!(
        t,
        Some(DataType::Char { .. })
            | Some(DataType::VarChar { .. })
            | Some(DataType::NChar { .. })
            | Some(DataType::NVarChar { .. })
            | Some(DataType::Xml)
    )
}

fn lookup_identifier_type(name: &str, sample: Option<&JoinedRow>) -> Option<DataType> {
    let row = sample?;
    for binding in row {
        if let Some(col) = binding
            .table
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
        {
            return Some(col.data_type.clone());
        }
    }
    None
}

fn lookup_qualified_identifier_type(
    parts: &[String],
    sample: Option<&JoinedRow>,
) -> Option<DataType> {
    let row = sample?;
    if parts.is_empty() {
        return None;
    }
    let col_name = parts.last()?;
    let prefix = if parts.len() > 1 {
        Some(parts[parts.len() - 2].as_str())
    } else {
        None
    };

    for binding in row {
        if let Some(prefix_name) = prefix {
            let matches_prefix = binding.alias.eq_ignore_ascii_case(prefix_name)
                || binding.table.name.eq_ignore_ascii_case(prefix_name)
                || binding
                    .source_aliases
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(prefix_name));
            if !matches_prefix {
                continue;
            }
        }
        if let Some(col) = binding
            .table
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(col_name))
        {
            return Some(col.data_type.clone());
        }
    }
    None
}

fn expand_projection_nullabilities(
    projection: &[SelectItem],
    sample: Option<&JoinedRow>,
) -> Vec<bool> {
    let mut out = Vec::new();
    for item in projection {
        match &item.expr {
            Expr::Wildcard => {
                if let Some(row) = sample {
                    out.extend(
                        row.iter()
                            .flat_map(|b| b.table.columns.iter().map(|c| c.nullable)),
                    );
                } else {
                    out.push(true);
                }
            }
            Expr::QualifiedWildcard(parts) => {
                if let Some(row) = sample {
                    if let Some(table_name) = parts.last() {
                        out.extend(
                            row.iter()
                                .filter(|b| {
                                    b.alias.eq_ignore_ascii_case(table_name)
                                        || b.table.name.eq_ignore_ascii_case(table_name)
                                        || b.source_aliases
                                            .iter()
                                            .any(|a| a.eq_ignore_ascii_case(table_name))
                                })
                                .flat_map(|b| b.table.columns.iter().map(|c| c.nullable)),
                        );
                    } else {
                        out.push(true);
                    }
                } else {
                    out.push(true);
                }
            }
            expr => out.push(infer_expr_nullable(expr, sample)),
        }
    }
    out
}

fn infer_expr_nullable(expr: &Expr, sample: Option<&JoinedRow>) -> bool {
    match expr {
        Expr::Identifier(name) => lookup_identifier_nullable(name, sample).unwrap_or(true),
        Expr::QualifiedIdentifier(parts) => {
            lookup_qualified_identifier_nullable(parts, sample).unwrap_or(true)
        }
        Expr::Integer(_)
        | Expr::FloatLiteral(_)
        | Expr::BinaryLiteral(_)
        | Expr::String(_)
        | Expr::UnicodeString(_)
        | Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::Exists { .. } => false,
        Expr::Null | Expr::TryCast { .. } | Expr::TryConvert { .. } => true,
        Expr::Cast { expr: inner, .. } | Expr::Convert { expr: inner, .. } => {
            infer_expr_nullable(inner, sample)
        }
        Expr::Unary { expr: inner, .. } => infer_expr_nullable(inner, sample),
        Expr::FunctionCall { name, args, .. } => {
            let upper = name.to_ascii_uppercase();
            if upper == "ISNULL" && args.len() == 2 {
                infer_expr_nullable(&args[0], sample) && infer_expr_nullable(&args[1], sample)
            } else if upper == "COALESCE" && !args.is_empty() {
                args.iter().all(|a| infer_expr_nullable(a, sample))
            } else {
                !matches!(upper.as_str(), "COUNT" | "COUNT_BIG")
            }
        }
        _ => true,
    }
}

fn lookup_identifier_nullable(name: &str, sample: Option<&JoinedRow>) -> Option<bool> {
    let row = sample?;
    for binding in row {
        if let Some(col) = binding
            .table
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
        {
            return Some(col.nullable);
        }
    }
    None
}

fn lookup_qualified_identifier_nullable(
    parts: &[String],
    sample: Option<&JoinedRow>,
) -> Option<bool> {
    let row = sample?;
    let col_name = parts.last()?;
    let prefix = if parts.len() > 1 {
        Some(parts[parts.len() - 2].as_str())
    } else {
        None
    };
    for binding in row {
        if let Some(prefix_name) = prefix {
            let matches_prefix = binding.alias.eq_ignore_ascii_case(prefix_name)
                || binding.table.name.eq_ignore_ascii_case(prefix_name)
                || binding
                    .source_aliases
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(prefix_name));
            if !matches_prefix {
                continue;
            }
        }
        if let Some(col) = binding
            .table
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(col_name))
        {
            return Some(col.nullable);
        }
    }
    None
}

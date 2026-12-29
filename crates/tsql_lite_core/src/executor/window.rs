use crate::ast::{Expr, OrderByExpr, SelectItem, UnaryOp, WindowFrame, WindowFunc};
use crate::error::DbError;
use crate::types::Value;

use super::clock::Clock;
use super::context::ExecutionContext;
use super::evaluator::eval_expr;
use super::model::{Group, JoinedRow};
use super::value_helpers::value_to_f64;
use super::value_ops::compare_values;
use super::window_agg::{eval_window_aggregate_partition, resolve_frame_bounds};
use std::cmp::Ordering;

fn parse_lag_lead_offset(arg: Option<&Expr>) -> Result<usize, DbError> {
    let Some(e) = arg else {
        return Ok(1);
    };
    let signed = match e {
        Expr::Integer(v) => Some(*v),
        Expr::Unary {
            op: UnaryOp::Negate,
            expr: inner,
        } => {
            if let Expr::Integer(v) = inner.as_ref() {
                v.checked_neg()
            } else {
                None
            }
        }
        _ => None,
    };
    match signed {
        Some(v) if v < 0 => Err(DbError::Custom {
            class: 16,
            number: 8730,
            message: "Offset parameter for Lag and Lead functions cannot be a negative value."
                .into(),
        }),
        Some(v) => Ok(v as usize),
        None => Ok(1),
    }
}

pub struct WindowExecutor<'a> {
    catalog: &'a dyn crate::catalog::Catalog,
    storage: &'a dyn crate::storage::Storage,
    clock: &'a dyn Clock,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct WindowSpec {
    partition_by: Vec<Expr>,
    order_by: Vec<OrderByExpr>,
    frame: Option<WindowFrame>,
}

/// A wrapper around a row and its pre-evaluated sort keys for window processing.
struct WindowRow<'a> {
    original_idx: usize,
    row: &'a JoinedRow,
    partition_values: Vec<Value>,
    order_values: Vec<Value>,
}

impl<'a> WindowExecutor<'a> {
    pub fn new(
        catalog: &'a dyn crate::catalog::Catalog,
        storage: &'a dyn crate::storage::Storage,
        clock: &'a dyn Clock,
    ) -> Self {
        Self {
            catalog,
            storage,
            clock,
        }
    }

    pub fn execute_with_shape(
        &self,
        projection: &[SelectItem],
        rows: Vec<JoinedRow>,
        source_shape: Option<&JoinedRow>,
        ctx: &mut ExecutionContext,
    ) -> Result<super::result::QueryResult, DbError> {
        self.execute_with_groups(projection, rows, None, source_shape, ctx)
    }

    pub fn execute_grouped(
        &self,
        projection: &[SelectItem],
        groups: Vec<Group>,
        ctx: &mut ExecutionContext,
    ) -> Result<super::result::QueryResult, DbError> {
        let rep_rows: Vec<JoinedRow> = groups.iter().map(|g| g.rows[0].clone()).collect();
        self.execute_with_groups(projection, rep_rows, Some(&groups), None, ctx)
    }

    fn execute_with_groups(
        &self,
        projection: &[SelectItem],
        rows: Vec<JoinedRow>,
        groups: Option<&[Group]>,
        source_shape: Option<&JoinedRow>,
        ctx: &mut ExecutionContext,
    ) -> Result<super::result::QueryResult, DbError> {
        let has_window = projection
            .iter()
            .any(|item| has_window_function(&item.expr));

        if !has_window {
            return self.execute_regular_select(projection, rows, ctx);
        }

        // Group all unique window functions by their window specification
        let mut window_specs: Vec<(WindowSpec, Vec<Expr>)> = Vec::new();
        for item in projection {
            self.collect_window_exprs(&item.expr, &mut window_specs);
        }

        for (spec, exprs) in &window_specs {
            let nested = spec
                .partition_by
                .iter()
                .any(has_window_function)
                || spec.order_by.iter().any(|o| has_window_function(&o.expr))
                || exprs.iter().any(|e| {
                    matches!(e, Expr::WindowFunction(wf) if wf.args.iter().any(has_window_function))
                });
            if nested {
                return Err(DbError::Custom {
                    class: 15,
                    number: 4109,
                    message: "Windowed functions cannot be used in the context of another windowed function or aggregate.".into(),
                });
            }
        }

        if rows.is_empty() {
            for (_, exprs) in &window_specs {
                for expr in exprs {
                    if let Expr::WindowFunction(wf) = expr {
                        for arg in &wf.args {
                            if !super::aggregates::expr_has_column_ref(arg) {
                                let _ = eval_expr(arg, &[], ctx, self.catalog, self.storage, self.clock)?;
                            }
                        }
                    }
                }
            }
        }

        // Calculated values keyed by the AST expression directly (avoids per-row Debug formatting).
        let mut results_vec: Vec<(Expr, Vec<Value>)> = Vec::new();

        // Process each window specification group
        for (spec, win_exprs) in &window_specs {
            let is_partitionless = spec.partition_by.is_empty();
            let is_const_order = spec
                .order_by
                .iter()
                .all(|o| is_constant_window_order_expr(&o.expr));
            let is_partitionless_const_order = is_partitionless && is_const_order;

            // Fast path: partitionless ROW_NUMBER() with constant/empty ORDER BY
            // preserves input order and yields 1..=N without evaluating ORDER BY,
            // allocating WindowRow wrappers, sorting, or scanning partitions.
            if is_partitionless_const_order
                && !spec.order_by.is_empty()
                && win_exprs.iter().all(|e| {
                    matches!(
                        e,
                        Expr::WindowFunction(wf) if matches!(wf.func, WindowFunc::RowNumber)
                    )
                })
            {
                let n = rows.len();
                for win_expr in win_exprs {
                    if let Expr::WindowFunction(wf) = win_expr {
                        if wf.used_named_window()
                            && ctx.sql_version() < crate::version::SqlServerVersion::Sql2022
                        {
                            return Err(DbError::Custom {
                                class: 15,
                                number: 102,
                                message: "Incorrect syntax near 'WINDOW'.".into(),
                            });
                        }
                        if wf.has_null_treatment()
                            && ctx.sql_version() < crate::version::SqlServerVersion::Sql2022
                        {
                            return Err(DbError::Custom {
                                class: 15,
                                number: 10753,
                                message: "The IGNORE/RESPECT NULLS clause requires SQL Server 2022 or later.".into(),
                            });
                        }
                    }
                    let vals = (1..=n).map(|i| Value::Int(i as i32)).collect();
                    if let Some((_, existing)) = results_vec.iter_mut().find(|(k, _)| k == win_expr)
                    {
                        *existing = vals;
                    } else {
                        results_vec.push((win_expr.clone(), vals));
                    }
                }
                continue;
            }

            // 1. Pre-evaluate all partition and order expressions (Schwartzian Transform)
            let mut window_rows: Vec<WindowRow> = Vec::with_capacity(rows.len());
            for (idx, row) in rows.iter().enumerate() {
                if let Some(gs) = groups {
                    ctx.row.current_group = Some(gs[idx].clone());
                }
                let p_vals = if is_partitionless {
                    Vec::new()
                } else {
                    let mut v = Vec::with_capacity(spec.partition_by.len());
                    for e in &spec.partition_by {
                        let res = eval_expr(e, row, ctx, self.catalog, self.storage, self.clock);
                        if res.is_err() {
                            ctx.row.current_group = None;
                        }
                        v.push(res?);
                    }
                    v
                };
                let o_vals = if is_const_order {
                    Vec::new()
                } else {
                    let mut v = Vec::with_capacity(spec.order_by.len());
                    for o in &spec.order_by {
                        let res =
                            eval_expr(&o.expr, row, ctx, self.catalog, self.storage, self.clock);
                        if res.is_err() {
                            ctx.row.current_group = None;
                        }
                        v.push(res?);
                    }
                    v
                };

                window_rows.push(WindowRow {
                    original_idx: idx,
                    row,
                    partition_values: p_vals,
                    order_values: o_vals,
                });
            }
            ctx.row.current_group = None;

            // 2. Sort rows based on cached PARTITION BY and ORDER BY values
            if !is_partitionless_const_order {
                window_rows.sort_by(|a, b| {
                    // First by partition
                    for i in 0..spec.partition_by.len() {
                        let ord = compare_values(&a.partition_values[i], &b.partition_values[i]);
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    // Then by order
                    if !is_const_order {
                        for (i, order_expr) in spec.order_by.iter().enumerate() {
                            let ord = compare_values(&a.order_values[i], &b.order_values[i]);
                            if ord != Ordering::Equal {
                                return if order_expr.asc { ord } else { ord.reverse() };
                            }
                        }
                    }
                    // Stable sort by original index
                    a.original_idx.cmp(&b.original_idx)
                });
            }

            // 3. Identify partition boundaries
            let mut partition_starts = Vec::new();
            if is_partitionless {
                if !window_rows.is_empty() {
                    partition_starts.push(0);
                }
            } else if !window_rows.is_empty() {
                partition_starts.push(0);
                for i in 1..window_rows.len() {
                    let mut in_same_partition = true;
                    for j in 0..spec.partition_by.len() {
                        if compare_values(
                            &window_rows[i - 1].partition_values[j],
                            &window_rows[i].partition_values[j],
                        ) != Ordering::Equal
                        {
                            in_same_partition = false;
                            break;
                        }
                    }
                    if !in_same_partition {
                        partition_starts.push(i);
                    }
                }
            }
            partition_starts.push(window_rows.len());

            // 4. Calculate window functions for each partition
            let mut slot_indices: Vec<usize> = Vec::with_capacity(win_exprs.len());
            for win_expr in win_exprs {
                if let Some(pos) = results_vec.iter().position(|(k, _)| k == win_expr) {
                    slot_indices.push(pos);
                } else {
                    slot_indices.push(results_vec.len());
                    results_vec.push((win_expr.clone(), vec![Value::Null; rows.len()]));
                }
            }

            for p in 0..partition_starts.len() - 1 {
                let start = partition_starts[p];
                let end = partition_starts[p + 1];
                let partition = &window_rows[start..end];
                let part_len = partition.len();
                if part_len == 0 {
                    continue;
                }

                // Precompute peer group bounds [peer_start, peer_end) in O(n) once per partition.
                let peer_bounds = if is_const_order {
                    vec![(0, part_len); part_len]
                } else {
                    self.compute_peer_bounds(partition, &spec.order_by)
                };
                let part_rows: Vec<&JoinedRow> = partition.iter().map(|w| w.row).collect();

                for (win_expr, &slot_idx) in win_exprs.iter().zip(slot_indices.iter()) {
                    let part_vals = self.eval_window_expr_for_partition(
                        win_expr,
                        partition,
                        &part_rows,
                        &peer_bounds,
                        spec,
                        ctx,
                    )?;
                    let out_col = &mut results_vec[slot_idx].1;
                    for (w_row, val) in partition.iter().zip(part_vals) {
                        out_col[w_row.original_idx] = val;
                    }
                }
            }
        }

        // 5. Final pass to evaluate all projected expressions (expanding wildcards)
        let mut final_projected_rows = Vec::with_capacity(rows.len());
        let wc = super::context::WindowContext {
            results: results_vec,
            row_idx: 0,
        };
        ctx.row.window_context = Some(wc);
        for (idx, row) in rows.iter().enumerate() {
            ctx.row.window_context.as_mut().unwrap().row_idx = idx;
            if let Some(gs) = groups {
                ctx.row.current_group = Some(gs[idx].clone());
            }
            let mut projected_row = Vec::with_capacity(projection.len());
            for item in projection {
                match &item.expr {
                    Expr::Wildcard => {
                        for ct in row {
                            if let Some(r) = &ct.row {
                                projected_row.extend(r.values.iter().cloned());
                            } else {
                                projected_row.extend(std::iter::repeat_n(
                                    Value::Null,
                                    ct.table.columns.len(),
                                ));
                            }
                        }
                    }
                    Expr::QualifiedWildcard(parts) => {
                        let table_name = parts.last().map(String::as_str).unwrap_or("");
                        let mut found_any = false;
                        for ct in row {
                            let matches = ct.matches_qualifier(table_name);
                            if matches {
                                found_any = true;
                                if let Some(r) = &ct.row {
                                    projected_row.extend(r.values.iter().cloned());
                                } else {
                                    projected_row.extend(std::iter::repeat_n(
                                        Value::Null,
                                        ct.table.columns.len(),
                                    ));
                                }
                            }
                        }
                        if !found_any {
                            return Err(DbError::Custom {
                                class: 15,
                                number: 107,
                                message: format!(
                                    "The column prefix '{table_name}' does not match with a table name or alias name used in the query."
                                ),
                            });
                        }
                    }
                    expr => {
                        projected_row.push(eval_expr(
                            expr,
                            row,
                            ctx,
                            self.catalog,
                            self.storage,
                            self.clock,
                        )?);
                    }
                }
            }
            final_projected_rows.push(projected_row);
        }
        ctx.row.current_group = None;
        ctx.row.window_context = None;

        let columns: Vec<String> =
            super::projection::expand_projection_columns(projection, rows.first().or(source_shape));

        let col_count = columns.len();
        let mut column_types = vec![crate::types::DataType::VarChar { max_len: 4000 }; col_count];
        for (col_idx, col_ty) in column_types.iter_mut().enumerate().take(col_count) {
            for row in &final_projected_rows {
                if let Some(val) = row.get(col_idx) {
                    if !val.is_null() {
                        *col_ty = val
                            .data_type()
                            .unwrap_or(crate::types::DataType::VarChar { max_len: 4000 });
                        break;
                    }
                }
            }
        }

        let column_nullabilities = vec![true; columns.len()];
        Ok(super::result::QueryResult {
            columns,
            column_types,
            column_nullabilities,
            rows: final_projected_rows,
            is_procedure: false,
            return_status: None,
        })
    }

    fn compute_peer_bounds(
        &self,
        partition: &[WindowRow],
        order_by: &[OrderByExpr],
    ) -> Vec<(usize, usize)> {
        let n = partition.len();
        if order_by.is_empty() {
            return vec![(0, n); n];
        }
        let mut bounds = vec![(0, 0); n];
        let mut start = 0;
        while start < n {
            let mut end = start + 1;
            while end < n && self.are_peers(&partition[start], &partition[end]) {
                end += 1;
            }
            for item in bounds.iter_mut().take(end).skip(start) {
                *item = (start, end);
            }
            start = end;
        }
        bounds
    }

    fn eval_window_expr_for_partition(
        &self,
        win_expr: &Expr,
        partition: &[WindowRow<'a>],
        part_rows: &[&'a JoinedRow],
        peer_bounds: &[(usize, usize)],
        spec: &WindowSpec,
        ctx: &mut ExecutionContext,
    ) -> Result<Vec<Value>, DbError> {
        let n = partition.len();
        let wf = match win_expr {
            Expr::WindowFunction(wf) => wf.as_ref(),
            _ => return Ok(vec![Value::Null; n]),
        };
        let crate::ast::WindowFunctionExpr {
            func,
            args,
            window_flags,
            ..
        } = wf;
        if (*window_flags & crate::ast::WindowFunctionExpr::FLAG_USED_NAMED_WINDOW) != 0
            && ctx.sql_version() < crate::version::SqlServerVersion::Sql2022
        {
            return Err(DbError::Custom {
                class: 15,
                number: 102,
                message: "Incorrect syntax near 'WINDOW'.".into(),
            });
        }
        if (*window_flags & crate::ast::WindowFunctionExpr::FLAG_HAS_NULL_TREATMENT) != 0
            && ctx.sql_version() < crate::version::SqlServerVersion::Sql2022
        {
            return Err(DbError::Custom {
                class: 15,
                number: 10753,
                message: "The IGNORE/RESPECT NULLS clause requires SQL Server 2022 or later.".into(),
            });
        }
        let ignore_nulls = (*window_flags & crate::ast::WindowFunctionExpr::FLAG_IGNORE_NULLS) != 0;

        match func {
            WindowFunc::RowNumber => {
                if spec.order_by.is_empty() {
                    return Err(DbError::Custom {
                        class: 15,
                        number: 4112,
                        message: "The function 'ROW_NUMBER' must have an OVER clause with ORDER BY."
                            .into(),
                    });
                }
                Ok((1..=n).map(|i| Value::Int(i as i32)).collect())
            }
            WindowFunc::Rank => {
                if spec.order_by.is_empty() {
                    return Err(DbError::Custom {
                        class: 15,
                        number: 4112,
                        message: "The function 'RANK' must have an OVER clause with ORDER BY."
                            .into(),
                    });
                }
                Ok(peer_bounds
                    .iter()
                    .map(|(peer_start, _)| Value::Int((*peer_start + 1) as i32))
                    .collect())
            }
            WindowFunc::DenseRank => {
                let mut out = Vec::with_capacity(n);
                let mut dense = 0i32;
                let mut prev_start = usize::MAX;
                for &(peer_start, _) in peer_bounds {
                    if peer_start != prev_start {
                        dense += 1;
                        prev_start = peer_start;
                    }
                    out.push(Value::Int(dense));
                }
                Ok(out)
            }
            WindowFunc::PercentileRank => {
                if n <= 1 {
                    Ok(vec![Value::Float(0.0f64.to_bits()); n])
                } else {
                    let denom = (n - 1) as f64;
                    Ok(peer_bounds
                        .iter()
                        .map(|(peer_start, _)| Value::Float((*peer_start as f64 / denom).to_bits()))
                        .collect())
                }
            }
            WindowFunc::CumeDist => {
                if spec.order_by.is_empty() {
                    Ok(vec![Value::Float(1.0f64.to_bits()); n])
                } else {
                    let denom = n as f64;
                    Ok(peer_bounds
                        .iter()
                        .map(|(_, peer_end)| Value::Float((*peer_end as f64 / denom).to_bits()))
                        .collect())
                }
            }
            WindowFunc::NTile => {
                let partition_size = n as i64;
                let mut out = Vec::with_capacity(n);
                for (i, w_row) in partition.iter().enumerate() {
                    let n_buckets = if let Some(e) = args.first() {
                        match eval_expr(e, w_row.row, ctx, self.catalog, self.storage, self.clock)? {
                            Value::Int(v) => v as i64,
                            Value::BigInt(v) => v,
                            Value::TinyInt(v) => v as i64,
                            Value::SmallInt(v) => v as i64,
                            _ => 0,
                        }
                    } else {
                        0
                    };
                    if n_buckets <= 0 {
                        return Err(DbError::Custom {
                            class: 15,
                            number: 4116,
                            message: "Argument for NTILE function must be a positive integer.".into(),
                        });
                    } else {
                        let bucket_size = partition_size / n_buckets;
                        let remainder = partition_size % n_buckets;
                        let large_rows = remainder * (bucket_size + 1);
                        let idx = i as i64;
                        let bucket = if idx < large_rows {
                            idx / (bucket_size + 1) + 1
                        } else {
                            remainder + (idx - large_rows) / bucket_size + 1
                        };
                        out.push(Value::BigInt(bucket));
                    }
                }
                Ok(out)
            }
            WindowFunc::Lag => {
                let offset = parse_lag_lead_offset(args.get(1))?;
                let mut vals = Vec::with_capacity(n);
                for w_row in partition {
                    vals.push(eval_expr(
                        &args[0],
                        w_row.row,
                        ctx,
                        self.catalog,
                        self.storage,
                        self.clock,
                    )?);
                }
                let mut out = Vec::with_capacity(n);
                if ignore_nulls && offset > 0 {
                    let mut non_nulls: Vec<&Value> = Vec::new();
                    for (i, w_row) in partition.iter().enumerate() {
                        let found = if non_nulls.len() >= offset {
                            Some(non_nulls[non_nulls.len() - offset].clone())
                        } else {
                            None
                        };
                        if !vals[i].is_null() {
                            non_nulls.push(&vals[i]);
                        }
                        let val = match found {
                            Some(v) => v,
                            None => self.eval_lag_lead_default(args, w_row.row, ctx)?,
                        };
                        out.push(val);
                    }
                } else {
                    for (i, w_row) in partition.iter().enumerate() {
                        let found = if offset == 0 {
                            Some(vals[i].clone())
                        } else if i >= offset {
                            Some(vals[i - offset].clone())
                        } else {
                            None
                        };
                        out.push(match found {
                            Some(v) => v,
                            None => self.eval_lag_lead_default(args, w_row.row, ctx)?,
                        });
                    }
                }
                Ok(out)
            }
            WindowFunc::Lead => {
                let offset = parse_lag_lead_offset(args.get(1))?;
                let mut vals = Vec::with_capacity(n);
                for w_row in partition {
                    vals.push(eval_expr(
                        &args[0],
                        w_row.row,
                        ctx,
                        self.catalog,
                        self.storage,
                        self.clock,
                    )?);
                }
                if ignore_nulls && offset > 0 {
                    let mut out = vec![Value::Null; n];
                    let mut non_nulls: Vec<&Value> = Vec::new();
                    for i in (0..n).rev() {
                        let w_row = &partition[i];
                        let found = if non_nulls.len() >= offset {
                            Some(non_nulls[non_nulls.len() - offset].clone())
                        } else {
                            None
                        };
                        if !vals[i].is_null() {
                            non_nulls.push(&vals[i]);
                        }
                        out[i] = match found {
                            Some(v) => v,
                            None => self.eval_lag_lead_default(args, w_row.row, ctx)?,
                        };
                    }
                    Ok(out)
                } else {
                    let mut out = Vec::with_capacity(n);
                    for (i, w_row) in partition.iter().enumerate() {
                        let found = if offset == 0 {
                            Some(vals[i].clone())
                        } else if i + offset < n {
                            Some(vals[i + offset].clone())
                        } else {
                            None
                        };
                        out.push(match found {
                            Some(v) => v,
                            None => self.eval_lag_lead_default(args, w_row.row, ctx)?,
                        });
                    }
                    Ok(out)
                }
            }
            WindowFunc::FirstValue => {
                let mut vals = Vec::with_capacity(n);
                for w_row in partition {
                    vals.push(eval_expr(
                        &args[0],
                        w_row.row,
                        ctx,
                        self.catalog,
                        self.storage,
                        self.clock,
                    )?);
                }
                let mut out = Vec::with_capacity(n);
                if ignore_nulls {
                    let mut next_non_null = vec![n; n + 1];
                    for i in (0..n).rev() {
                        next_non_null[i] = if !vals[i].is_null() {
                            i
                        } else {
                            next_non_null[i + 1]
                        };
                    }
                    for i in 0..n {
                        let (s, e) =
                            resolve_frame_bounds(n, i, peer_bounds, &spec.frame, &spec.order_by);
                        if s >= e {
                            out.push(Value::Null);
                        } else {
                            let idx = next_non_null[s];
                            out.push(if idx < e {
                                vals[idx].clone()
                            } else {
                                Value::Null
                            });
                        }
                    }
                } else {
                    for i in 0..n {
                        let (s, e) =
                            resolve_frame_bounds(n, i, peer_bounds, &spec.frame, &spec.order_by);
                        if s >= e {
                            out.push(Value::Null);
                        } else {
                            out.push(vals[s].clone());
                        }
                    }
                }
                Ok(out)
            }
            WindowFunc::LastValue => {
                let mut vals = Vec::with_capacity(n);
                for w_row in partition {
                    vals.push(eval_expr(
                        &args[0],
                        w_row.row,
                        ctx,
                        self.catalog,
                        self.storage,
                        self.clock,
                    )?);
                }
                let mut out = Vec::with_capacity(n);
                if ignore_nulls {
                    let mut prev_non_null: Vec<Option<usize>> = vec![None; n];
                    let mut last_seen = None;
                    for i in 0..n {
                        if !vals[i].is_null() {
                            last_seen = Some(i);
                        }
                        prev_non_null[i] = last_seen;
                    }
                    for i in 0..n {
                        let (s, e) =
                            resolve_frame_bounds(n, i, peer_bounds, &spec.frame, &spec.order_by);
                        if s >= e {
                            out.push(Value::Null);
                        } else {
                            match prev_non_null[e - 1] {
                                Some(idx) if idx >= s => out.push(vals[idx].clone()),
                                _ => out.push(Value::Null),
                            }
                        }
                    }
                } else {
                    for i in 0..n {
                        let (s, e) =
                            resolve_frame_bounds(n, i, peer_bounds, &spec.frame, &spec.order_by);
                        if s >= e {
                            out.push(Value::Null);
                        } else {
                            out.push(vals[e - 1].clone());
                        }
                    }
                }
                Ok(out)
            }
            WindowFunc::PercentileCont | WindowFunc::PercentileDisc => {
                // Extract & sort partition order values ONCE per partition (O(n log n) instead of O(n^2 log n)).
                let mut values: Vec<f64> = Vec::with_capacity(n);
                for p_row in partition {
                    if !p_row.order_values.is_empty() {
                        if let Ok(f) = value_to_f64(&p_row.order_values[0]) {
                            values.push(f);
                        }
                    }
                }
                values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(Ordering::Equal));

                let mut out = Vec::with_capacity(n);
                for w_row in partition {
                    let percentile = if let Some(e) = args.first() {
                        match eval_expr(e, w_row.row, ctx, self.catalog, self.storage, self.clock) {
                            Ok(Value::Float(v)) => f64::from_bits(v),
                            Ok(v) => value_to_f64(&v).unwrap_or(f64::NAN),
                            _ => f64::NAN,
                        }
                    } else {
                        f64::NAN
                    };

                    if !percentile.is_nan() && !(0.0..=1.0).contains(&percentile) {
                        return Err(DbError::Custom {
                            class: 16,
                            number: 8727,
                            message: "The argument passed to the percentile function must be within the range of 0.0 to 1.0.".into(),
                        });
                    }
                    if percentile.is_nan() || values.is_empty() {
                        out.push(Value::Null);
                    } else {
                        let len = values.len();
                        let exact_index = percentile * (len - 1) as f64;
                        let lo = exact_index.floor() as usize;
                        let hi = exact_index.ceil() as usize;

                        let res = if func == &WindowFunc::PercentileDisc {
                            Value::Float(values[hi].to_bits())
                        } else if lo == hi {
                            Value::Float(values[lo].to_bits())
                        } else {
                            let frac = exact_index - lo as f64;
                            let result = values[lo] * (1.0 - frac) + values[hi] * frac;
                            Value::Float(result.to_bits())
                        };
                        out.push(res);
                    }
                }
                Ok(out)
            }
            WindowFunc::Aggregate(name) => {
                if name.to_ascii_uppercase().ends_with("_DISTINCT") {
                    return Err(DbError::Custom {
                        class: 15,
                        number: 10759,
                        message: "Use of DISTINCT is not allowed with the OVER clause.".into(),
                    });
                }
                eval_window_aggregate_partition(
                name.as_str(),
                args,
                part_rows,
                peer_bounds,
                &spec.frame,
                &spec.order_by,
                ctx,
                self.catalog,
                self.storage,
                self.clock,
            )
            }
        }
    }

    fn eval_lag_lead_default(
        &self,
        args: &[Expr],
        row: &JoinedRow,
        ctx: &mut ExecutionContext,
    ) -> Result<Value, DbError> {
        match args.get(2) {
            Some(e) => eval_expr(e, row, ctx, self.catalog, self.storage, self.clock),
            None => Ok(Value::Null),
        }
    }

    fn are_peers(&self, a: &WindowRow, b: &WindowRow) -> bool {
        if a.order_values.len() != b.order_values.len() {
            return false;
        }
        for i in 0..a.order_values.len() {
            if compare_values(&a.order_values[i], &b.order_values[i]) != Ordering::Equal {
                return false;
            }
        }
        true
    }

    #[allow(clippy::only_used_in_recursion)]
    fn collect_window_exprs(&self, expr: &Expr, window_specs: &mut Vec<(WindowSpec, Vec<Expr>)>) {
        match expr {
            Expr::WindowFunction(wf) => {
                let spec = WindowSpec {
                    partition_by: wf.partition_by.clone(),
                    order_by: wf.order_by.clone(),
                    frame: wf.frame.clone(),
                };
                if let Some(existing) = window_specs.iter_mut().find(|(s, _)| s == &spec) {
                    if !existing.1.contains(expr) {
                        existing.1.push(expr.clone());
                    }
                } else {
                    window_specs.push((spec, vec![expr.clone()]));
                }
            }
            Expr::Binary { left, right, .. } => {
                self.collect_window_exprs(left, window_specs);
                self.collect_window_exprs(right, window_specs);
            }
            Expr::Unary { expr: inner, .. } => {
                self.collect_window_exprs(inner, window_specs);
            }
            Expr::IsNull(inner)
            | Expr::IsNotNull(inner)
            | Expr::Cast { expr: inner, .. }
            | Expr::Convert { expr: inner, .. }
            | Expr::TryCast { expr: inner, .. }
            | Expr::TryConvert { expr: inner, .. } => {
                self.collect_window_exprs(inner, window_specs);
            }
            Expr::Case {
                operand,
                when_clauses,
                else_result,
            } => {
                if let Some(op) = operand {
                    self.collect_window_exprs(op, window_specs);
                }
                for wc in when_clauses {
                    self.collect_window_exprs(&wc.condition, window_specs);
                    self.collect_window_exprs(&wc.result, window_specs);
                }
                if let Some(el) = else_result {
                    self.collect_window_exprs(el, window_specs);
                }
            }
            Expr::FunctionCall { args, .. } => {
                for arg in args {
                    self.collect_window_exprs(arg, window_specs);
                }
            }
            Expr::InList {
                expr: inner, list, ..
            } => {
                self.collect_window_exprs(inner, window_specs);
                for item in list {
                    self.collect_window_exprs(item, window_specs);
                }
            }
            Expr::Between {
                expr: inner,
                low,
                high,
                ..
            } => {
                self.collect_window_exprs(inner, window_specs);
                self.collect_window_exprs(low, window_specs);
                self.collect_window_exprs(high, window_specs);
            }
            Expr::Like {
                expr: inner,
                pattern,
                ..
            } => {
                self.collect_window_exprs(inner, window_specs);
                self.collect_window_exprs(pattern, window_specs);
            }
            Expr::InSubquery { expr: inner, .. } => {
                self.collect_window_exprs(inner, window_specs);
            }
            _ => {}
        }
    }

    fn execute_regular_select(
        &self,
        projection: &[SelectItem],
        rows: Vec<JoinedRow>,
        ctx: &mut ExecutionContext,
    ) -> Result<super::result::QueryResult, DbError> {
        let mut result = Vec::new();
        for row in &rows {
            let mut out = Vec::new();
            for item in projection {
                match &item.expr {
                    Expr::Wildcard => {
                        for ct in row {
                            if let Some(r) = &ct.row {
                                out.extend(r.values.clone());
                            }
                        }
                    }
                    expr => {
                        out.push(
                            eval_expr(expr, row, ctx, self.catalog, self.storage, self.clock)
                                .unwrap_or(Value::Null),
                        );
                    }
                }
            }
            result.push(out);
        }

        let columns: Vec<String> = projection
            .iter()
            .map(|i| i.alias.clone().unwrap_or_else(|| "".to_string()))
            .collect();

        let mut column_types = Vec::new();
        if !result.is_empty() {
            for val in &result[0] {
                column_types.push(
                    val.data_type()
                        .unwrap_or(crate::types::DataType::VarChar { max_len: 4000 }),
                );
            }
        } else {
            column_types = vec![crate::types::DataType::VarChar { max_len: 4000 }; columns.len()];
        }

        let column_nullabilities = vec![true; columns.len()];
        Ok(super::result::QueryResult {
            columns,
            column_types,
            column_nullabilities,
            rows: result,
            is_procedure: false,
            return_status: None,
        })
    }
}

pub fn has_window_function(expr: &Expr) -> bool {
    match expr {
        Expr::WindowFunction { .. } => true,
        Expr::Binary { left, right, .. } => has_window_function(left) || has_window_function(right),
        Expr::Unary { expr: inner, .. } => has_window_function(inner),
        Expr::Cast { expr: inner, .. }
        | Expr::Convert { expr: inner, .. }
        | Expr::TryCast { expr: inner, .. }
        | Expr::TryConvert { expr: inner, .. }
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner) => has_window_function(inner),
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            let has_in_operand = operand.as_ref().is_some_and(|e| has_window_function(e));
            let has_in_when = when_clauses
                .iter()
                .any(|wc| has_window_function(&wc.condition) || has_window_function(&wc.result));
            let has_in_else = else_result.as_ref().is_some_and(|e| has_window_function(e));
            has_in_operand || has_in_when || has_in_else
        }
        Expr::FunctionCall { args, .. } => args.iter().any(has_window_function),
        Expr::InList {
            expr: inner, list, ..
        } => has_window_function(inner) || list.iter().any(has_window_function),
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => has_window_function(inner) || has_window_function(low) || has_window_function(high),
        Expr::Like {
            expr: inner,
            pattern,
            ..
        } => has_window_function(inner) || has_window_function(pattern),
        Expr::InSubquery { expr: inner, .. } => has_window_function(inner),
        _ => false,
    }
}

/// Returns `true` if `expr` is provably row-independent and side-effect-free for
/// ordering inside a window `OVER (ORDER BY ...)` clause (e.g. `(SELECT NULL)`,
/// `(SELECT 1)`, or literal constants).
pub fn is_constant_window_order_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Null
        | Expr::Integer(_)
        | Expr::FloatLiteral(_)
        | Expr::BinaryLiteral(_)
        | Expr::String(_)
        | Expr::UnicodeString(_) => true,
        Expr::Unary { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::TryCast { expr: inner, .. }
        | Expr::Convert { expr: inner, .. }
        | Expr::TryConvert { expr: inner, .. }
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner) => is_constant_window_order_expr(inner),
        Expr::Binary { left, right, .. } => {
            is_constant_window_order_expr(left) && is_constant_window_order_expr(right)
        }
        Expr::Subquery(sub) => {
            sub.from_clause.is_none()
                && sub.applies.is_empty()
                && sub.selection.is_none()
                && sub.group_by.is_empty()
                && sub.having.is_none()
                && sub.order_by.is_empty()
                && sub.offset.is_none()
                && sub.fetch.is_none()
                && sub.top.is_none()
                && sub.set_op.is_none()
                && sub.projection.len() == 1
                && is_constant_window_order_expr(&sub.projection[0].expr)
        }
        _ => false,
    }
}

/// Returns `true` when every window expression reachable in `expr` can be
/// truncated safely by an outer `TOP (N)` / `SET ROWCOUNT` (specifically,
/// partitionless `ROW_NUMBER()` with no frame and constant/empty `ORDER BY`).
pub fn all_windows_safe_for_early_top(expr: &Expr) -> bool {
    match expr {
        Expr::WindowFunction(wf) => {
            matches!(wf.func, WindowFunc::RowNumber)
                && wf.args.is_empty()
                && wf.partition_by.is_empty()
                && wf.frame.is_none()
                && wf
                    .order_by
                    .iter()
                    .all(|o| is_constant_window_order_expr(&o.expr))
        }
        Expr::Binary { left, right, .. } => {
            all_windows_safe_for_early_top(left) && all_windows_safe_for_early_top(right)
        }
        Expr::Unary { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::Convert { expr: inner, .. }
        | Expr::TryCast { expr: inner, .. }
        | Expr::TryConvert { expr: inner, .. }
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::InSubquery { expr: inner, .. } => all_windows_safe_for_early_top(inner),
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            operand
                .as_deref()
                .is_none_or(all_windows_safe_for_early_top)
                && when_clauses.iter().all(|wc| {
                    all_windows_safe_for_early_top(&wc.condition)
                        && all_windows_safe_for_early_top(&wc.result)
                })
                && else_result
                    .as_deref()
                    .is_none_or(all_windows_safe_for_early_top)
        }
        Expr::FunctionCall { args, .. } => args.iter().all(all_windows_safe_for_early_top),
        Expr::InList {
            expr: inner, list, ..
        } => {
            all_windows_safe_for_early_top(inner)
                && list.iter().all(all_windows_safe_for_early_top)
        }
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            all_windows_safe_for_early_top(inner)
                && all_windows_safe_for_early_top(low)
                && all_windows_safe_for_early_top(high)
        }
        Expr::Like {
            expr: inner,
            pattern,
            escape,
            ..
        } => {
            all_windows_safe_for_early_top(inner)
                && all_windows_safe_for_early_top(pattern)
                && escape.as_deref().is_none_or(all_windows_safe_for_early_top)
        }
        _ => true,
    }
}

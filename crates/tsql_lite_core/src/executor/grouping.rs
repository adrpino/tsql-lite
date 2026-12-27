use std::collections::HashMap;

use crate::ast::Expr;
use crate::catalog::Catalog;
use crate::error::DbError;
use crate::storage::Storage;
use crate::types::Value;

use super::aggregates::Group;
use super::clock::Clock;
use super::context::ExecutionContext;
use super::evaluator::eval_expr;
use super::model::{ContextTable, JoinedRow};
use super::projection::expand_projection_columns;
use super::value_ops::truthy;

pub(crate) struct GroupExecutor<'a> {
    pub catalog: &'a dyn Catalog,
    pub storage: &'a dyn Storage,
    pub clock: &'a dyn Clock,
}

struct CurrentGroupGuard<'a, 'b> {
    ctx: &'a mut ExecutionContext<'b>,
    prev: Option<Group>,
    active: bool,
}

impl<'a, 'b> CurrentGroupGuard<'a, 'b> {
    fn new(ctx: &'a mut ExecutionContext<'b>, group: Group) -> Self {
        let prev = ctx.row.current_group.replace(group);
        Self {
            ctx,
            prev,
            active: true,
        }
    }

    fn restore(mut self) -> Option<Group> {
        self.active = false;
        std::mem::replace(&mut self.ctx.row.current_group, self.prev.take())
    }
}

impl Drop for CurrentGroupGuard<'_, '_> {
    fn drop(&mut self) {
        if self.active {
            self.ctx.row.current_group = self.prev.take();
        }
    }
}

fn eval_having_predicate(
    expr: &Expr,
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<bool, DbError> {
    let value = eval_expr(expr, row, ctx, catalog, storage, clock)?;
    let result = match &value {
        Value::Bit(v) => *v,
        Value::Null => false,
        other => truthy(other),
    };
    Ok(result)
}

impl<'a> GroupExecutor<'a> {
    pub fn build_groups(
        &self,
        rows: Vec<JoinedRow>,
        group_by: &[Expr],
        ctx: &mut ExecutionContext,
    ) -> Result<Vec<Group>, DbError> {
        if group_by.is_empty() {
            return Ok(vec![Group { key: vec![], rows }]);
        }
        if rows.is_empty() {
            return Ok(Vec::new());
        }

        let slots: Vec<Option<(usize, usize)>> = group_by
            .iter()
            .map(|e| super::identifier::resolve_column_slot(e, &rows[0]))
            .collect();
        let collations: Vec<Option<super::collation::CollationFlags>> = group_by
            .iter()
            .map(super::collation::expr_collation)
            .collect();

        // Single-key GROUP BY fast path: zero Vec<Value> / Vec<SqlHashKey> / Value::clone
        // allocations on existing-group hits.
        if group_by.len() == 1 {
            let slot = slots[0];
            let expr = &group_by[0];
            let collation = collations[0];
            let mut map: HashMap<super::value_ops::SqlHashKey, usize> = HashMap::new();
            let mut groups: Vec<Group> = Vec::new();
            for row in rows {
                let evaluated: Option<Value>;
                let hash_key = {
                    let val_ref: &Value = if let Some(s) = slot {
                        evaluated = None;
                        super::identifier::value_at_slot(&row, s)
                    } else {
                        evaluated = Some(eval_expr(
                            expr,
                            &row,
                            ctx,
                            self.catalog,
                            self.storage,
                            self.clock,
                        )?);
                        evaluated.as_ref().unwrap()
                    };
                    if let Some(flags) = collation {
                        super::value_ops::SqlHashKey::from_value_with_collation(val_ref, flags)
                    } else {
                        super::value_ops::SqlHashKey::from_value(val_ref)
                    }
                };
                if let Some(&idx) = map.get(&hash_key) {
                    groups[idx].rows.push(row);
                } else {
                    let idx = groups.len();
                    let key_val = evaluated.unwrap_or_else(|| {
                        super::identifier::value_at_slot(&row, slot.unwrap()).clone()
                    });
                    map.insert(hash_key, idx);
                    groups.push(Group {
                        key: vec![key_val],
                        rows: vec![row],
                    });
                }
            }
            return Ok(groups);
        }

        let mut map: HashMap<Vec<super::value_ops::SqlHashKey>, usize> = HashMap::new();
        let mut groups: Vec<Group> = Vec::new();
        let mut scratch_hash: Vec<super::value_ops::SqlHashKey> = Vec::with_capacity(group_by.len());
        let mut scratch_vals: Vec<Option<Value>> = Vec::with_capacity(group_by.len());
        for row in rows {
            scratch_hash.clear();
            scratch_vals.clear();
            for (i, expr) in group_by.iter().enumerate() {
                let evaluated = if slots[i].is_some() {
                    None
                } else {
                    Some(eval_expr(
                        expr,
                        &row,
                        ctx,
                        self.catalog,
                        self.storage,
                        self.clock,
                    )?)
                };
                let val_ref: &Value = match (&slots[i], &evaluated) {
                    (Some(s), _) => super::identifier::value_at_slot(&row, *s),
                    (_, Some(v)) => v,
                    _ => unreachable!(),
                };
                let hk = if let Some(flags) = collations[i] {
                    super::value_ops::SqlHashKey::from_value_with_collation(val_ref, flags)
                } else {
                    super::value_ops::SqlHashKey::from_value(val_ref)
                };
                scratch_hash.push(hk);
                scratch_vals.push(evaluated);
            }

            if let Some(&idx) = map.get(&scratch_hash) {
                groups[idx].rows.push(row);
            } else {
                let idx = groups.len();
                let mut key = Vec::with_capacity(group_by.len());
                for (i, ev) in scratch_vals.drain(..).enumerate() {
                    key.push(ev.unwrap_or_else(|| {
                        super::identifier::value_at_slot(&row, slots[i].unwrap()).clone()
                    }));
                }
                map.insert(scratch_hash.clone(), idx);
                groups.push(Group {
                    key,
                    rows: vec![row],
                });
            }
        }
        Ok(groups)
    }

    pub fn collect_surviving_groups(
        &self,
        rows: Vec<JoinedRow>,
        group_by: &[Expr],
        having: Option<&Expr>,
        ctx: &mut ExecutionContext,
    ) -> Result<Vec<Group>, DbError> {
        let groups = self.build_groups(rows, group_by, ctx)?;
        let mut out = Vec::with_capacity(groups.len());
        for group in groups {
            if group.rows.is_empty() {
                continue;
            }
            if let Some(having_expr) = having {
                let sample_row = group.rows[0].clone();
                let guard = CurrentGroupGuard::new(ctx, group);
                let keep = eval_having_predicate(
                    having_expr,
                    &sample_row,
                    guard.ctx,
                    self.catalog,
                    self.storage,
                    self.clock,
                )?;
                let group = guard.restore().expect("active group");
                if !keep {
                    continue;
                }
                out.push(group);
            } else {
                out.push(group);
            }
        }
        Ok(out)
    }

    pub fn execute_grouped_select(
        &self,
        projection: Vec<crate::ast::SelectItem>,
        rows: Vec<JoinedRow>,
        source_shape: Option<&JoinedRow>,
        group_by: Vec<Expr>,
        having: Option<Expr>,
        ctx: &mut ExecutionContext,
    ) -> Result<super::result::QueryResult, DbError> {
        let rewritten_proj: Vec<crate::ast::SelectItem> = projection
            .into_iter()
            .map(|item| crate::ast::SelectItem {
                expr: rewrite_grouping_expr(&item.expr, &group_by, &[]),
                alias: item.alias,
            })
            .collect();
        let rewritten_having = having
            .as_ref()
            .map(|h| rewrite_grouping_expr(h, &group_by, &[]));
        let projection = rewritten_proj;
        let having = rewritten_having;
        crate::executor::schema_validation::validate_grouped_query(
            &projection,
            &group_by,
            having.as_ref(),
            source_shape.map(Vec::as_slice),
            &ctx.row.outer_stack,
        )?;
        if rows.is_empty() {
            if let Some(shape) = source_shape {
                for item in &projection {
                    validate_expr_columns_against_shape(&item.expr, shape, ctx)?;
                }
            }
        }
        let rows = match super::masking::apply_dynamic_masking_to_rows(self.catalog, ctx, &rows) {
            std::borrow::Cow::Borrowed(_) => rows,
            std::borrow::Cow::Owned(masked) => masked,
        };
        let groups = self.build_groups(rows, &group_by, ctx)?;
        let mut projected_rows = Vec::with_capacity(groups.len());

        for group in groups {
            let owned_sample;
            let sample_row: &JoinedRow = if let Some(first) = group.rows.first() {
                owned_sample = first.clone();
                &owned_sample
            } else if let Some(shape) = source_shape {
                shape
            } else {
                owned_sample = Vec::new();
                &owned_sample
            };
            let guard = CurrentGroupGuard::new(ctx, group);
            if let Some(having_expr) = &having {
                if !eval_having_predicate(
                    having_expr,
                    sample_row,
                    guard.ctx,
                    self.catalog,
                    self.storage,
                    self.clock,
                )? {
                    continue;
                }
            }
            projected_rows.push(self.project_active_group_row(
                &projection,
                sample_row,
                guard.ctx,
            )?);
        }

        let columns = expand_projection_columns(&projection, None);
        let mut column_types = Vec::new();
        if !projected_rows.is_empty() {
            for (idx, val) in projected_rows[0].iter().enumerate() {
                let is_count_int = projection.get(idx).is_some_and(|item| {
                    matches!(
                        &item.expr,
                        Expr::FunctionCall { name, .. }
                            if name.eq_ignore_ascii_case("COUNT")
                                || name.eq_ignore_ascii_case("COUNT_DISTINCT")
                    )
                });
                let dt = if is_count_int {
                    crate::types::DataType::Int
                } else {
                    val.data_type()
                        .unwrap_or(crate::types::DataType::VarChar { max_len: 4000 })
                };
                column_types.push(dt);
            }
        } else {
            column_types = vec![crate::types::DataType::VarChar { max_len: 4000 }; columns.len()];
        }
        let column_nullabilities = vec![true; columns.len()];
        Ok(super::result::QueryResult {
            columns,
            column_types,
            column_nullabilities,
            rows: projected_rows,
            ..Default::default()
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn execute_grouping_sets_select(
        &self,
        projection: Vec<crate::ast::SelectItem>,
        rows: Vec<JoinedRow>,
        source_shape: Option<&JoinedRow>,
        all_group_by: &[Expr],
        grouping_sets: &[Vec<Expr>],
        having: Option<&Expr>,
        ctx: &mut ExecutionContext,
    ) -> Result<super::result::QueryResult, DbError> {
        if rows.is_empty() {
            if let Some(shape) = source_shape {
                for item in &projection {
                    let probe = rewrite_grouping_expr(&item.expr, all_group_by, &[]);
                    validate_expr_columns_against_shape(&probe, shape, ctx)?;
                }
            }
        }

        let mut projected_rows: Vec<Vec<Value>> = Vec::new();
        let set_count = grouping_sets.len();
        let mut remaining_rows = Some(rows);
        for (set_idx, active_set) in grouping_sets.iter().enumerate() {
            let omitted: Vec<Expr> = all_group_by
                .iter()
                .filter(|e| !expr_in_list(e, active_set))
                .cloned()
                .collect();

            let set_proj: Vec<crate::ast::SelectItem> = projection
                .iter()
                .map(|item| crate::ast::SelectItem {
                    expr: rewrite_grouping_expr(&item.expr, active_set, &omitted),
                    alias: item.alias.clone(),
                })
                .collect();
            let set_having = having.map(|h| rewrite_grouping_expr(h, active_set, &omitted));

            let input_rows = if set_idx + 1 == set_count {
                remaining_rows.take().unwrap_or_default()
            } else {
                remaining_rows.as_ref().cloned().unwrap_or_default()
            };
            let groups = self.build_groups(input_rows, active_set, ctx)?;
            for group in groups {
                if group.rows.is_empty() && !active_set.is_empty() {
                    continue;
                }
                let sample_row = group.rows.first().cloned().unwrap_or_default();
                let guard = CurrentGroupGuard::new(ctx, group);
                if let Some(ref having_expr) = set_having {
                    if !eval_having_predicate(
                        having_expr,
                        &sample_row,
                        guard.ctx,
                        self.catalog,
                        self.storage,
                        self.clock,
                    )? {
                        continue;
                    }
                }
                projected_rows.push(self.project_active_group_row(
                    &set_proj,
                    &sample_row,
                    guard.ctx,
                )?);
            }
        }

        let columns = expand_projection_columns(&projection, None);
        let mut column_types = Vec::new();
        if !projected_rows.is_empty() {
            for col_idx in 0..columns.len() {
                let ty = projected_rows
                    .iter()
                    .find_map(|r| r.get(col_idx).and_then(|v| v.data_type()))
                    .unwrap_or(crate::types::DataType::VarChar { max_len: 4000 });
                column_types.push(ty);
            }
        } else {
            column_types = vec![crate::types::DataType::VarChar { max_len: 4000 }; columns.len()];
        }
        let column_nullabilities = vec![true; columns.len()];
        Ok(super::result::QueryResult {
            columns,
            column_types,
            column_nullabilities,
            rows: projected_rows,
            ..Default::default()
        })
    }

    fn project_active_group_row(
        &self,
        projection: &[crate::ast::SelectItem],
        sample_row: &JoinedRow,
        ctx: &mut ExecutionContext,
    ) -> Result<Vec<Value>, DbError> {
        let mut out = Vec::with_capacity(projection.len());
        for item in projection {
            match &item.expr {
                Expr::Wildcard => {
                    if !sample_row.is_empty() {
                        out.extend(super::projection::expand_wildcard_values(sample_row));
                    }
                }
                expr => {
                    out.push(eval_expr(
                        expr,
                        sample_row,
                        ctx,
                        self.catalog,
                        self.storage,
                        self.clock,
                    )?);
                }
            }
        }
        Ok(out)
    }
}

fn validate_expr_columns_against_shape(
    expr: &Expr,
    shape: &[ContextTable],
    ctx: &ExecutionContext,
) -> Result<(), DbError> {
    match expr {
        Expr::Identifier(name) => {
            if name.starts_with('@') {
                return Ok(());
            }
            let found_in = |tables: &[ContextTable]| {
                tables.iter().any(|ct| {
                    ct.table
                        .columns
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(name))
                })
            };
            if found_in(shape)
                || ctx.row.outer_stack.iter().any(|r| found_in(r))
                || ctx.row.apply_stack.iter().any(|r| found_in(r))
            {
                return Ok(());
            }
            Err(DbError::column_not_found(name))
        }
        Expr::QualifiedIdentifier(parts) if parts.len() >= 2 => {
            let col_name = parts.last().unwrap();
            let qual = &parts[parts.len() - 2];
            let qual_found_in = |tables: &[ContextTable]| {
                tables.iter().any(|ct| ct.matches_qualifier(qual))
            };
            let found_in = |tables: &[ContextTable]| {
                tables.iter().any(|ct| {
                    ct.matches_qualifier(qual)
                        && ct
                            .table
                            .columns
                            .iter()
                            .any(|c| c.name.eq_ignore_ascii_case(col_name))
                })
            };
            if found_in(shape)
                || ctx.row.outer_stack.iter().any(|r| found_in(r))
                || ctx.row.apply_stack.iter().any(|r| found_in(r))
            {
                return Ok(());
            }
            if qual_found_in(shape)
                || ctx.row.outer_stack.iter().any(|r| qual_found_in(r))
                || ctx.row.apply_stack.iter().any(|r| qual_found_in(r))
            {
                return Err(DbError::column_not_found(col_name));
            }
            Err(DbError::Custom {
                class: 16,
                number: 4104,
                message: format!("The multi-part identifier \"{qual}.{col_name}\" could not be bound."),
            })
        }
        Expr::FunctionCall { name, args, .. } => {
            let skip_first = matches!(
                name.to_ascii_uppercase().as_str(),
                "DATEADD"
                    | "DATEDIFF"
                    | "DATEDIFF_BIG"
                    | "DATEPART"
                    | "DATENAME"
                    | "DATETRUNC"
                    | "DATE_BUCKET"
            );
            for (idx, a) in args.iter().enumerate() {
                if skip_first && idx == 0 {
                    continue;
                }
                validate_expr_columns_against_shape(a, shape, ctx)?;
            }
            Ok(())
        }
        Expr::Binary { left, right, .. } => {
            validate_expr_columns_against_shape(left, shape, ctx)?;
            validate_expr_columns_against_shape(right, shape, ctx)
        }
        Expr::Unary { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::TryCast { expr: inner, .. }
        | Expr::Convert { expr: inner, .. }
        | Expr::TryConvert { expr: inner, .. }
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner) => validate_expr_columns_against_shape(inner, shape, ctx),
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            if let Some(op) = operand {
                validate_expr_columns_against_shape(op, shape, ctx)?;
            }
            for wc in when_clauses {
                validate_expr_columns_against_shape(&wc.condition, shape, ctx)?;
                validate_expr_columns_against_shape(&wc.result, shape, ctx)?;
            }
            if let Some(el) = else_result {
                validate_expr_columns_against_shape(el, shape, ctx)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn expr_matches_grouping(a: &Expr, b: &Expr) -> bool {
    if a == b {
        return true;
    }
    match (a, b) {
        (Expr::Identifier(x), Expr::Identifier(y)) => x.eq_ignore_ascii_case(y),
        (Expr::QualifiedIdentifier(xs), Expr::QualifiedIdentifier(ys)) => {
            xs.len() == ys.len()
                && xs
                    .iter()
                    .zip(ys.iter())
                    .all(|(x, y)| x.eq_ignore_ascii_case(y))
        }
        (Expr::QualifiedIdentifier(xs), Expr::Identifier(y))
        | (Expr::Identifier(y), Expr::QualifiedIdentifier(xs)) => {
            xs.last().is_some_and(|last| last.eq_ignore_ascii_case(y))
        }
        _ => false,
    }
}

fn expr_in_list(target: &Expr, list: &[Expr]) -> bool {
    list.iter().any(|e| expr_matches_grouping(target, e))
}

fn rewrite_grouping_expr(expr: &Expr, active_set: &[Expr], omitted: &[Expr]) -> Expr {
    if expr_in_list(expr, omitted) {
        return Expr::Null;
    }
    match expr {
        Expr::FunctionCall {
            name,
            args,
            within_group,
        } => {
            if name.eq_ignore_ascii_case("GROUPING") && args.len() == 1 {
                let is_agg_away = !expr_in_list(&args[0], active_set);
                return Expr::Integer(if is_agg_away { 1 } else { 0 });
            }
            if name.eq_ignore_ascii_case("GROUPING_ID") && !args.is_empty() {
                let mut mask: i64 = 0;
                for arg in args {
                    mask <<= 1;
                    if !expr_in_list(arg, active_set) {
                        mask |= 1;
                    }
                }
                return Expr::Integer(mask);
            }
            // Do NOT rewrite column references inside aggregate functions like SUM(dept) / COUNT(dept).
            if super::aggregates::is_aggregate_function(name) {
                return expr.clone();
            }
            Expr::FunctionCall {
                name: name.clone(),
                args: args
                    .iter()
                    .map(|a| rewrite_grouping_expr(a, active_set, omitted))
                    .collect(),
                within_group: within_group.clone(),
            }
        }
        Expr::Binary { left, op, right } => Expr::Binary {
            left: Box::new(rewrite_grouping_expr(left, active_set, omitted)),
            op: *op,
            right: Box::new(rewrite_grouping_expr(right, active_set, omitted)),
        },
        Expr::Unary { op, expr: inner } => Expr::Unary {
            op: *op,
            expr: Box::new(rewrite_grouping_expr(inner, active_set, omitted)),
        },
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|o| Box::new(rewrite_grouping_expr(o, active_set, omitted))),
            when_clauses: when_clauses
                .iter()
                .map(|wc| crate::ast::WhenClause {
                    condition: rewrite_grouping_expr(&wc.condition, active_set, omitted),
                    result: rewrite_grouping_expr(&wc.result, active_set, omitted),
                })
                .collect(),
            else_result: else_result
                .as_ref()
                .map(|e| Box::new(rewrite_grouping_expr(e, active_set, omitted))),
        },
        Expr::Cast {
            expr: inner,
            target,
        } => Expr::Cast {
            expr: Box::new(rewrite_grouping_expr(inner, active_set, omitted)),
            target: target.clone(),
        },
        Expr::TryCast {
            expr: inner,
            target,
        } => Expr::TryCast {
            expr: Box::new(rewrite_grouping_expr(inner, active_set, omitted)),
            target: target.clone(),
        },
        Expr::Convert {
            target,
            expr: inner,
            style,
        } => Expr::Convert {
            target: target.clone(),
            expr: Box::new(rewrite_grouping_expr(inner, active_set, omitted)),
            style: *style,
        },
        Expr::TryConvert {
            target,
            expr: inner,
            style,
        } => Expr::TryConvert {
            target: target.clone(),
            expr: Box::new(rewrite_grouping_expr(inner, active_set, omitted)),
            style: *style,
        },
        Expr::IsNull(inner) => {
            Expr::IsNull(Box::new(rewrite_grouping_expr(inner, active_set, omitted)))
        }
        Expr::IsNotNull(inner) => {
            Expr::IsNotNull(Box::new(rewrite_grouping_expr(inner, active_set, omitted)))
        }
        Expr::Between {
            expr: inner,
            low,
            high,
            negated,
        } => Expr::Between {
            expr: Box::new(rewrite_grouping_expr(inner, active_set, omitted)),
            low: Box::new(rewrite_grouping_expr(low, active_set, omitted)),
            high: Box::new(rewrite_grouping_expr(high, active_set, omitted)),
            negated: *negated,
        },
        Expr::InList {
            expr: inner,
            list,
            negated,
        } => Expr::InList {
            expr: Box::new(rewrite_grouping_expr(inner, active_set, omitted)),
            list: list
                .iter()
                .map(|i| rewrite_grouping_expr(i, active_set, omitted))
                .collect(),
            negated: *negated,
        },
        Expr::Like {
            expr: inner,
            pattern,
            escape,
            negated,
        } => Expr::Like {
            expr: Box::new(rewrite_grouping_expr(inner, active_set, omitted)),
            pattern: Box::new(rewrite_grouping_expr(pattern, active_set, omitted)),
            escape: escape
                .as_ref()
                .map(|e| Box::new(rewrite_grouping_expr(e, active_set, omitted))),
            negated: *negated,
        },
        other => other.clone(),
    }
}

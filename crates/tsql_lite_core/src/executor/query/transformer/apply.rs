use crate::catalog::{ColumnDef, TableDef};
use crate::error::DbError;
use crate::storage::StoredRow;

use super::super::QueryExecutor;
use crate::executor::context::ExecutionContext;
use crate::executor::model::{ContextTable, JoinedRow};
use crate::executor::result::QueryResult;

struct ApplyRowGuard<'a, 'b> {
    ctx: &'a mut ExecutionContext<'b>,
    active: bool,
    prev_skip_binding: bool,
}

impl<'a, 'b> ApplyRowGuard<'a, 'b> {
    fn new(ctx: &'a mut ExecutionContext<'b>, row: JoinedRow, skip_binding: bool) -> Self {
        let prev_skip_binding = ctx.frame.skip_binding_check;
        if skip_binding {
            ctx.frame.skip_binding_check = true;
        }
        ctx.push_apply_row(row);
        Self {
            ctx,
            active: true,
            prev_skip_binding,
        }
    }

    fn pop(mut self) -> JoinedRow {
        self.active = false;
        self.ctx.frame.skip_binding_check = self.prev_skip_binding;
        self.ctx
            .pop_apply_row_owned()
            .expect("apply stack frame must exist")
    }
}

impl Drop for ApplyRowGuard<'_, '_> {
    fn drop(&mut self) {
        if self.active {
            self.ctx.frame.skip_binding_check = self.prev_skip_binding;
            self.ctx.pop_apply_row();
        }
    }
}

fn columns_match_table(columns: &[String], table: &TableDef) -> bool {
    columns.len() == table.columns.len()
        && columns
            .iter()
            .zip(&table.columns)
            .all(|(c, col)| c == &col.name)
}

pub(crate) fn execute_apply(
    rows: Vec<JoinedRow>,
    apply: &crate::ast::ApplyClause,
    ctx: &mut ExecutionContext,
    executor: &QueryExecutor<'_>,
) -> Result<Vec<JoinedRow>, DbError> {
    let mut result_rows = Vec::with_capacity(rows.len());
    let mut cached_table: Option<std::sync::Arc<TableDef>> = None;
    let apply_alias: std::sync::Arc<str> = std::sync::Arc::from(apply.alias.as_str());

    for (row_idx, left_row) in rows.into_iter().enumerate() {
        let guard = ApplyRowGuard::new(ctx, left_row, row_idx > 0);
        let sub_res = if apply.subquery.from_clause.is_some() {
            crate::executor::predicates::execute_apply_subquery_cached(
                &apply.subquery,
                guard.ctx,
                executor.catalog,
                executor.storage,
                executor.clock,
            )
        } else {
            executor
                .execute_select(
                    super::super::plan::RelationalQuery::from_ref(&apply.subquery),
                    guard.ctx,
                )
                .map(std::sync::Arc::new)
        };
        let left_row = guard.pop();
        let sub_result = sub_res?;

        if sub_result.rows.is_empty() {
            if apply.apply_type == crate::ast::ApplyType::Outer {
                let mut combined = left_row;
                let has_concrete_cols = !sub_result.columns.is_empty()
                    && !sub_result.columns.iter().any(|c| c == "*");
                let vtable = if let Some(ref known) = cached_table {
                    if !has_concrete_cols || columns_match_table(&sub_result.columns, known) {
                        std::sync::Arc::clone(known)
                    } else {
                        let built =
                            std::sync::Arc::new(build_virtual_table(&apply.alias, &sub_result));
                        cached_table = Some(std::sync::Arc::clone(&built));
                        built
                    }
                } else if has_concrete_cols {
                    let built =
                        std::sync::Arc::new(build_virtual_table(&apply.alias, &sub_result));
                    cached_table = Some(std::sync::Arc::clone(&built));
                    built
                } else {
                    let built = std::sync::Arc::new(
                        resolve_empty_apply_table(apply, executor, ctx)
                            .unwrap_or_else(|| build_virtual_table(&apply.alias, &sub_result)),
                    );
                    if !built.columns.is_empty() {
                        cached_table = Some(std::sync::Arc::clone(&built));
                    }
                    built
                };
                combined.push(
                    ContextTable {
                        table: vtable,
                        alias: std::sync::Arc::clone(&apply_alias),
                        row: None,
                        storage_index: None,
                        source_aliases: Vec::new(),
                    }
                    .null_row(),
                );
                result_rows.push(combined);
            }
        } else {
            let apply_table = if let Some(ref known) = cached_table {
                if columns_match_table(&sub_result.columns, known) {
                    std::sync::Arc::clone(known)
                } else {
                    let built =
                        std::sync::Arc::new(build_virtual_table(&apply.alias, &sub_result));
                    cached_table = Some(std::sync::Arc::clone(&built));
                    built
                }
            } else {
                let built = std::sync::Arc::new(build_virtual_table(&apply.alias, &sub_result));
                cached_table = Some(std::sync::Arc::clone(&built));
                built
            };
            let row_count = sub_result.rows.len();
            let mut left_row = Some(left_row);
            for (idx, sub_row_values) in sub_result.rows.iter().enumerate() {
                let mut combined = if idx + 1 == row_count {
                    left_row.take().unwrap()
                } else {
                    left_row.as_ref().unwrap().clone()
                };
                combined.push(ContextTable {
                    table: std::sync::Arc::clone(&apply_table),
                    alias: std::sync::Arc::clone(&apply_alias),
                    row: Some(std::sync::Arc::new(StoredRow {
                        values: sub_row_values.clone(),
                        deleted: false,
                    })),
                    storage_index: Some(idx),
                    source_aliases: Vec::new(),
                });
                result_rows.push(combined);
            }
        }
    }

    Ok(result_rows)
}

fn resolve_empty_apply_table(
    apply: &crate::ast::ApplyClause,
    executor: &QueryExecutor<'_>,
    ctx: &ExecutionContext,
) -> Option<TableDef> {
    if let Some(crate::ast::FromNode::Table(tref)) = &apply.subquery.from_clause {
        if let Some(obj) = tref.factor.as_object_name() {
            let name = ctx
                .resolve_table_name(&obj.name)
                .unwrap_or_else(|| obj.name.clone());
            let schema = obj.schema_or_dbo();
            if let Some(t) = executor.catalog.find_table(schema, &name) {
                let mut cloned = t.clone();
                cloned.name = apply.alias.clone();
                return Some(cloned);
            }
        }
    }
    None
}

fn build_virtual_table(alias: &str, sub_result: &QueryResult) -> TableDef {
    TableDef {
        id: 0,
        schema_id: 1,
        schema_name: "dbo".to_string(),
        name: alias.to_string(),
        columns: sub_result
            .columns
            .iter()
            .enumerate()
            .map(|(i, cname)| ColumnDef {
                id: (i + 1) as u32,
                name: cname.clone(),
                data_type: sub_result.column_types[i].clone(),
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
        check_constraints: vec![],
        foreign_keys: vec![],
        unique_constraints: vec![],
    }
}

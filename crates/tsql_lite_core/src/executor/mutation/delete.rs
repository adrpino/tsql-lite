use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use crate::ast::DeleteStmt;
use crate::error::DbError;
use crate::types::Value;

use super::super::context::ExecutionContext;
use super::super::query::QueryExecutor;
use super::super::result::QueryResult;
use super::query_source::{
    attach_base_rows_from_cte, build_mutation_query, resolve_cte_for_mutation,
    resolve_table_for_mutation,
};

use super::output::{build_output_result_with_context, validate_output_target_alias};
use super::shared::{extract_output_source_context, rowcount_limit, visit_target_rows};
use super::validation::{apply_staged_child_writes, plan_foreign_keys_on_delete_batch};
use super::MutationExecutor;

impl<'a> MutationExecutor<'a> {
    pub(crate) fn execute_delete_with_context(
        &mut self,
        stmt: &DeleteStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<QueryResult>, DbError> {
        let mut target_table = stmt.table.clone();
        if let Some(mapped) = ctx.resolve_table_name(&target_table.name) {
            target_table.name = mapped;
            if target_table.schema.is_none() {
                target_table.schema = Some("dbo".to_string());
            }
        } else if let Some(syn) = self
            .catalog
            .find_synonym(target_table.schema_or_dbo(), &target_table.name)
        {
            target_table = syn.base_object.clone();
        }
        let mut target_alias = target_table.name.clone();
        let resolved_direct =
            resolve_table_for_mutation(stmt.from.as_ref(), &target_table, |schema, name| {
                self.catalog.find_table(schema, name).cloned().or_else(|| {
                    ctx.resolve_table_name(name)
                        .and_then(|mapped| self.catalog.find_table("dbo", &mapped).cloned())
                })
            });

        let (table, joined_rows, source_shape) = match resolved_direct {
            Ok((table, resolved_name)) => {
                crate::executor::security::check_object_permission(
                    self.catalog,
                    ctx,
                    "DELETE",
                    table.schema_or_dbo(),
                    &table.name,
                    table.id as i32,
                )?;
                let query = build_mutation_query(
                    stmt.from.as_ref(),
                    &target_table,
                    &table,
                    &resolved_name,
                    stmt.selection.as_ref().map(Cow::Borrowed),
                    stmt.top.as_ref(),
                );
                let query_executor = QueryExecutor {
                    catalog: self.catalog,
                    storage: self.storage,
                    clock: self.clock,
                };
                let prev_target = ctx.session.extras.mutation_target_id.replace(table.id);
                let joined_res = query_executor.execute_to_joined_rows_with_shape(query, ctx);
                ctx.session.extras.mutation_target_id = prev_target;
                let (joined_rows, shape) = joined_res?;
                (table, joined_rows, shape)
            }
            Err(orig_err) => {
                let view_schema = target_table.schema_or_dbo().to_string();
                let view_name = target_table.name.clone();
                let is_simple_view_delete = match &stmt.from {
                    None => true,
                    Some(fc) => {
                        fc.joins.is_empty()
                            && fc.applies.is_empty()
                            && (fc.tables.is_empty()
                                || (fc.tables.len() == 1
                                    && matches!(
                                        &fc.tables[0].factor,
                                        crate::ast::TableFactor::Named(obj)
                                            if obj.name.eq_ignore_ascii_case(&view_name)
                                    )))
                    }
                };
                if is_simple_view_delete
                    && self.catalog.find_view(&view_schema, &view_name).is_some()
                {
                    let view_target = super::view_dml::resolve_updatable_view(
                        self.catalog,
                        &view_schema,
                        &view_name,
                    )?
                    .ok_or(orig_err)?;
                    let rewritten_sel = stmt.selection.as_ref().map(|sel| {
                        super::view_dml::rewrite_expr_columns(
                            sel,
                            &view_target.columns,
                            &view_name,
                            &view_target.base_table.name,
                        )
                    });
                    let combined_sel = view_target.combined_where(rewritten_sel);
                    target_table = view_target.base_table.clone();
                    target_alias = view_target.base_table.name.clone();
                    let table = view_target.base_table_def;
                    crate::executor::security::check_object_permission(
                        self.catalog,
                        ctx,
                        "DELETE",
                        table.schema_or_dbo(),
                        &table.name,
                        table.id as i32,
                    )?;
                    let query = build_mutation_query(
                        None,
                        &target_table,
                        &table,
                        &target_table.name,
                        combined_sel.map(Cow::Owned),
                        stmt.top.as_ref(),
                    );
                    let query_executor = QueryExecutor {
                        catalog: self.catalog,
                        storage: self.storage,
                        clock: self.clock,
                    };
                    let prev_target = ctx.session.extras.mutation_target_id.replace(table.id);
                    let joined_res = query_executor.execute_to_joined_rows_with_shape(query, ctx);
                    ctx.session.extras.mutation_target_id = prev_target;
                    let (joined_rows, shape) = joined_res?;
                    (table, joined_rows, shape)
                } else {
                    let Some((cte, cte_name)) =
                        resolve_cte_for_mutation(stmt.from.as_ref(), &target_table, &ctx.row.ctes)
                    else {
                        return Err(orig_err);
                    };
                    let base_target = cte.base_targets.first().cloned().ok_or_else(|| {
                        DbError::Execution(format!(
                            "CTE '{}' is not updatable: no underlying base table found",
                            cte_name
                        ))
                    })?;

                    let query = build_mutation_query(
                        stmt.from.as_ref(),
                        &target_table,
                        &cte.table_def,
                        &cte_name,
                        stmt.selection.as_ref().map(Cow::Borrowed),
                        stmt.top.as_ref(),
                    );
                    let query_executor = QueryExecutor {
                        catalog: self.catalog,
                        storage: self.storage,
                        clock: self.clock,
                    };
                    let (cte_rows, mut cte_shape) =
                        query_executor.execute_to_joined_rows_with_shape(query, ctx)?;
                    if let Some(pos) = cte_shape
                        .iter()
                        .position(|ct| ct.table.id == 0 && ct.matches_alias(&target_alias))
                    {
                        cte_shape[pos].table = std::sync::Arc::new(base_target.table_def.clone());
                    }
                    let mapped = attach_base_rows_from_cte(
                        cte_rows,
                        &cte_name,
                        &target_alias,
                        &base_target,
                        self.storage,
                    )?;
                    (base_target.table_def, mapped, cte_shape)
                }
            }
        };

        let table_id = table.id;
        if let Some(ref output) = stmt.output {
            validate_output_target_alias(output, &target_alias)?;
        }

        // Check for INSTEAD OF DELETE trigger
        let instead_of_triggers = if ctx.frame.skip_instead_of {
            vec![]
        } else {
            self.find_triggers(&table, crate::ast::TriggerEvent::Delete)
                .into_iter()
                .filter(|t| t.is_instead_of)
                .collect::<Vec<_>>()
        };

        if !instead_of_triggers.is_empty() {
            let mut deleted_rows = Vec::new();
            let mut output_source_rows = Vec::new();
            let collect_output_source = stmt.output.is_some();
            let rowcount_limit = rowcount_limit(ctx);
            let mut deleted_indices = HashSet::new();
            let deleted_count = visit_target_rows(
                joined_rows,
                table_id,
                &target_alias,
                rowcount_limit,
                &mut deleted_indices,
                |stored_row, _idx, joined_row| {
                    deleted_rows.push(stored_row.clone());
                    if collect_output_source {
                        output_source_rows.push(extract_output_source_context(
                            joined_row,
                            table_id,
                            &target_alias,
                        ));
                    }
                    Ok(())
                },
            )?;
            ctx.set_last_rowcount(deleted_count);

            self.execute_triggers(
                &table,
                crate::ast::TriggerEvent::Delete,
                true,
                &[],
                &deleted_rows,
                ctx,
            )?;

            if let Some(ref output) = stmt.output {
                let output_rows: Vec<&crate::storage::StoredRow> = deleted_rows.iter().collect();
                let result = build_output_result_with_context(
                    output,
                    &table,
                    &[],
                    &output_rows,
                    Some(&output_source_rows),
                    ctx,
                    self.catalog,
                    self.storage,
                    self.clock,
                )?;
                if let Some(ref target) = stmt.output_into {
                    if let Some(result) = result.as_ref() {
                        self.insert_output_into(target, &stmt.output_into_columns, result, ctx)?;
                    } else {
                        return Err(DbError::Execution("OUTPUT INTO produced no result".into()));
                    }
                    return Ok(None);
                }
                return Ok(result);
            }
            return Ok(None);
        }

        let has_after_triggers = !self
            .find_triggers(&table, crate::ast::TriggerEvent::Delete)
            .into_iter()
            .filter(|t| !t.is_instead_of)
            .collect::<Vec<_>>()
            .is_empty();

        let collect_rows = stmt.output.is_some() || has_after_triggers;
        let has_incoming_fks = self.catalog.get_tables().iter().any(|other| {
            other.foreign_keys.iter().any(|fk| {
                fk.enabled
                    && fk
                        .referenced_table
                        .schema_or_dbo()
                        .eq_ignore_ascii_case(table.schema_or_dbo())
                    && fk.referenced_table.name.eq_ignore_ascii_case(&table.name)
            })
        });
        let table_indexes: Vec<u32> = self
            .catalog
            .get_indexes()
            .iter()
            .filter(|i| i.table_id == table_id)
            .map(|i| i.id)
            .collect();
        let has_index_storage =
            !table_indexes.is_empty() && self.storage.as_index_storage().is_some();
        let has_dirty = ctx.session.dirty_buffer.is_some();
        let dirty_key = if has_dirty {
            Some(format!("{}\x02{}", table.schema_name, table.name))
        } else {
            None
        };
        let mut deleted_rows_for_output = Vec::new();
        let mut output_source_rows = Vec::new();
        let collect_output_source = stmt.output.is_some();
        let is_temporal = self
            .catalog
            .get_temporal_config(table_id)
            .is_some_and(|c| c.system_versioning);
        let mut rows_to_archive = Vec::new();
        let has_cdc = crate::executor::cdc::is_table_tracked_by_cdc(self.catalog, &table);
        let mut rows_for_cdc = Vec::new();
        let mut deleted_rows_for_fk = Vec::new();
        let mut deleted_values_by_idx: HashMap<usize, Vec<Value>> = HashMap::new();
        let rowcount_limit = rowcount_limit(ctx);
        let mut deleted_indices = HashSet::new();
        let deleted_count = visit_target_rows(
            joined_rows,
            table_id,
            &target_alias,
            rowcount_limit,
            &mut deleted_indices,
            |stored_row, idx, joined_row| {
                if let Some(ref rt) = ctx.session.extras.row_locks {
                    rt.acquire_write_row_lock_and_check_snapshot(
                        table_id,
                        &table.schema_name,
                        &table.name,
                        idx,
                    )?;
                }
                crate::executor::rls::enforce_rls_block_predicates(
                    &table,
                    std::slice::from_ref(stored_row),
                    crate::catalog::SecurityBlockOp::BeforeDelete,
                    ctx,
                    self.catalog,
                    self.storage,
                    self.clock,
                )?;
                if has_incoming_fks {
                    deleted_rows_for_fk.push(stored_row.clone());
                }
                if has_index_storage {
                    deleted_values_by_idx.insert(idx, stored_row.values.clone());
                }
                if is_temporal {
                    rows_to_archive.push(stored_row.clone());
                }
                if has_cdc {
                    rows_for_cdc.push(stored_row.clone());
                }
                if collect_rows {
                    deleted_rows_for_output.push(stored_row.clone());
                    if collect_output_source {
                        output_source_rows.push(extract_output_source_context(
                            joined_row,
                            table_id,
                            &target_alias,
                        ));
                    }
                }
                Ok(())
            },
        )?;
        // Plan all incoming FK checks and CASCADE / SET NULL / SET DEFAULT child writes BEFORE
        // mutating any child table, temporal history table, or target row.
        let staged_child_writes = if has_incoming_fks && !deleted_rows_for_fk.is_empty() {
            plan_foreign_keys_on_delete_batch(
                &table,
                self.catalog,
                self.storage,
                &deleted_rows_for_fk,
                &deleted_indices,
                false,
                ctx,
                self.clock,
            )?
        } else {
            Vec::new()
        };
        let (pre_trigger_snap, pre_trigger_rows) =
            self.snapshot_for_after_triggers(has_after_triggers, table_id)?;
        apply_staged_child_writes(self.storage, staged_child_writes)?;
        for archived_row in &rows_to_archive {
            crate::executor::temporal::archive_old_row_on_delete(
                &table,
                archived_row,
                self.catalog,
                self.storage,
                self.clock,
            )?;
        }
        for cdc_row in &rows_for_cdc {
            crate::executor::cdc::capture_delete(self.catalog, self.storage, &table, cdc_row)?;
        }
        ctx.set_last_rowcount(deleted_count);

        let mut indices_to_delete: Vec<usize> = deleted_indices.into_iter().collect();
        indices_to_delete.sort_unstable_by(|a, b| b.cmp(a));

        for idx in &indices_to_delete {
            self.storage.delete_row(table_id, *idx)?;

            if has_index_storage {
                if let Some(index_storage) = self.storage.as_index_storage_mut() {
                    if let Some(values) = deleted_values_by_idx.get(idx) {
                        for &idx_id in &table_indexes {
                            if let Some(bi) = index_storage.get_index_mut(table_id, idx_id) {
                                let _ = bi.delete(*idx, values);
                            }
                        }
                    }
                }
            }

            if let Some(ref key) = dirty_key {
                self.push_dirty_delete(ctx, key, *idx);
            }
        }

        if let Err(e) = self.execute_triggers(
            &table,
            crate::ast::TriggerEvent::Delete,
            false,
            &[],
            &deleted_rows_for_output,
            ctx,
        ) {
            self.restore_after_trigger_error(
                pre_trigger_snap.as_ref(),
                pre_trigger_rows,
                table_id,
                ctx,
            );
            return Err(e);
        }

        if let Some(ref output) = stmt.output {
            let output_rows: Vec<&crate::storage::StoredRow> =
                deleted_rows_for_output.iter().collect();
            let shape_fallback = if output_source_rows.is_empty() && !source_shape.is_empty() {
                vec![extract_output_source_context(
                    &source_shape,
                    table_id,
                    &target_alias,
                )]
            } else {
                Vec::new()
            };
            let extra_for_output = if output_source_rows.is_empty() {
                shape_fallback.as_slice()
            } else {
                output_source_rows.as_slice()
            };
            let result = build_output_result_with_context(
                output,
                &table,
                &[],
                &output_rows,
                Some(extra_for_output),
                ctx,
                self.catalog,
                self.storage,
                self.clock,
            )?;
            if let Some(ref target) = stmt.output_into {
                if let Some(result) = result.as_ref() {
                    self.insert_output_into(target, &stmt.output_into_columns, result, ctx)?;
                } else {
                    return Err(DbError::Execution("OUTPUT INTO produced no result".into()));
                }
                return Ok(None);
            }
            return Ok(result);
        }

        Ok(None)
    }
}

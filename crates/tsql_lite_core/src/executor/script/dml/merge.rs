use super::super::ScriptExecutor;
use super::merge_helpers::{
    merge_process_matched_phase, merge_process_not_matched_by_source_phase,
    merge_process_not_matched_phase, merge_source_rows,
};
use crate::ast::MergeStmt;
use crate::error::DbError;
use crate::executor::context::ExecutionContext;
use crate::executor::query::QueryExecutor;
use crate::executor::result::QueryResult;

impl<'a> ScriptExecutor<'a> {
    pub(crate) fn execute_merge(
        &mut self,
        stmt: &MergeStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<QueryResult>, DbError> {
        let target_object = stmt
            .target
            .name_as_object()
            .ok_or_else(|| DbError::Execution("MERGE target must be a named table".into()))?;
        if ctx.is_readonly_table_var(target_object.name.as_str()) {
            return Err(DbError::Execution(format!(
                "table-valued parameter '{}' is READONLY",
                target_object.name
            )));
        }
        let target_name = ctx
            .resolve_table_name(target_object.name.as_str())
            .unwrap_or_else(|| target_object.name.clone());
        let target_schema = target_object.schema_or_dbo();
        let (target_table, cte_row_filter) = if let Some(t) = self
            .catalog
            .find_table(target_schema, &target_name)
            .cloned()
        {
            (t, None)
        } else if target_schema.eq_ignore_ascii_case("dbo") {
            if let Some(cte) = ctx.row.ctes.get(&target_name).cloned() {
                let base = cte.base_targets.first().cloned().ok_or_else(|| {
                    DbError::Execution(format!(
                        "CTE '{}' is not updatable for MERGE: no underlying base table found",
                        target_name
                    ))
                })?;
                let idxs: std::collections::HashSet<usize> =
                    base.row_indices.into_iter().flatten().collect();
                (base.table_def, Some(idxs))
            } else {
                return Err(DbError::Semantic(format!(
                    "table '{}.{}' not found",
                    target_schema, target_name
                )));
            }
        } else {
            return Err(DbError::Semantic(format!(
                "table '{}.{}' not found",
                target_schema, target_name
            )));
        };

        // Execute source query
        let qe = QueryExecutor {
            catalog: self.catalog,
            storage: self.storage,
            clock: self.clock,
        };
        let (source_table_def, source_rows) = merge_source_rows(stmt, &qe, ctx)?;

        let target_alias = stmt
            .target
            .alias
            .clone()
            .unwrap_or_else(|| target_name.clone());

        let (target_rows, target_storage_indices, untouched_rows) =
            if let Some(ref allowed) = cte_row_filter {
                let all_rows = self.storage.get_rows(target_table.id)?;
                let mut in_cte = Vec::new();
                let mut in_cte_indices = Vec::new();
                let mut outside_cte = Vec::new();
                for (idx, row) in all_rows.into_iter().enumerate() {
                    if row.deleted {
                        continue;
                    }
                    if allowed.contains(&idx) {
                        in_cte.push(row);
                        in_cte_indices.push(idx);
                    } else {
                        outside_cte.push(row);
                    }
                }
                (in_cte, in_cte_indices, outside_cte)
            } else {
                let rows = self
                    .storage
                    .scan_rows(target_table.id)?
                    .collect::<Result<Vec<_>, DbError>>()?;
                let indices: Vec<usize> = (0..rows.len()).collect();
                (rows, indices, Vec::new())
            };
        let mut source_matched_to_target = vec![false; source_rows.len()];
        let mut target_matched_to_source = vec![false; target_rows.len()];
        let mut updated_target_rows = target_rows.clone();
        let mut merge_output_rows: Vec<crate::executor::mutation::MergeOutputRow> = Vec::new();
        let mut inserted_rows_for_trigger = Vec::new();
        let mut deleted_rows_for_trigger = Vec::new();
        let mut updated_new_rows_for_trigger = Vec::new();
        let mut updated_old_rows_for_trigger = Vec::new();
        let mut staged_child_writes: Vec<crate::executor::mutation::validation::StagedChildWrite> =
            Vec::new();

        merge_process_matched_phase(
            stmt,
            &target_table,
            &target_alias,
            &source_table_def,
            &source_rows,
            &target_rows,
            &target_storage_indices,
            ctx,
            self.catalog,
            self.storage,
            self.clock,
            &mut source_matched_to_target,
            &mut target_matched_to_source,
            &mut updated_target_rows,
            &mut merge_output_rows,
            &mut updated_new_rows_for_trigger,
            &mut updated_old_rows_for_trigger,
            &mut deleted_rows_for_trigger,
            &mut staged_child_writes,
        )?;

        // Process WHEN NOT MATCHED (source rows not matched to target)
        let mut inserted_new_rows: Vec<crate::storage::StoredRow> = Vec::new();
        merge_process_not_matched_phase(
            stmt,
            &target_table,
            &source_table_def,
            &source_rows,
            ctx,
            self.catalog,
            self.storage,
            self.clock,
            &mut source_matched_to_target,
            &mut merge_output_rows,
            &mut inserted_rows_for_trigger,
            &mut inserted_new_rows,
        )?;

        // Process WHEN NOT MATCHED BY SOURCE (target rows not matched by any source row)
        merge_process_not_matched_by_source_phase(
            stmt,
            &target_table,
            &target_alias,
            &target_rows,
            &target_storage_indices,
            &target_matched_to_source,
            ctx,
            self.catalog,
            self.storage,
            self.clock,
            &mut updated_target_rows,
            &mut merge_output_rows,
            &mut updated_new_rows_for_trigger,
            &mut updated_old_rows_for_trigger,
            &mut deleted_rows_for_trigger,
            &mut staged_child_writes,
        )?;

        // Atomically validate PK / UNIQUE constraints, unique indexes, and self-referencing
        // foreign keys across the complete post-MERGE rowset before mutating child or target storage.
        let final_row_refs: Vec<&crate::storage::StoredRow> = untouched_rows
            .iter()
            .chain(updated_target_rows.iter().filter(|r| !r.deleted))
            .chain(inserted_new_rows.iter())
            .collect();
        crate::executor::mutation::validation::validate_rows_unique_constraints_and_indexes(
            &target_table,
            self.catalog,
            self.storage,
            &final_row_refs,
            ctx,
            self.clock,
        )?;
        crate::executor::mutation::validation::validate_self_referencing_fks_on_rows(
            &target_table,
            &final_row_refs,
        )?;

        crate::executor::mutation::validation::apply_staged_child_writes(
            self.storage,
            staged_child_writes,
        )?;

        // Write all changes to storage and rebuild B-tree indexes against the new row positions.
        let table_indexes: Vec<u32> = self
            .catalog
            .get_indexes()
            .iter()
            .filter(|i| i.table_id == target_table.id)
            .map(|i| i.id)
            .collect();
        self.storage.clear_table(target_table.id)?;
        if let Some(db) = &ctx.session.dirty_buffer {
            db.lock().push_op(
                ctx.session_id(),
                target_table.name.clone(),
                crate::executor::dirty_buffer::DirtyOp::Truncate,
            );
        }
        for row in untouched_rows.iter() {
            self.storage.insert_row(target_table.id, row.clone())?;
        }
        for row in updated_target_rows.iter() {
            if !row.deleted {
                self.storage.insert_row(target_table.id, row.clone())?;
            }
        }
        for row in &inserted_new_rows {
            self.storage.insert_row(target_table.id, row.clone())?;
        }
        if !table_indexes.is_empty() {
            if let Some(index_storage) = self.storage.as_index_storage_mut() {
                for &idx_id in &table_indexes {
                    if let Some(bi) = index_storage.get_index_mut(target_table.id, idx_id) {
                        bi.clear();
                        let mut new_idx = 0usize;
                        for row in untouched_rows.iter() {
                            let _ = bi.insert(new_idx, &row.values);
                            new_idx += 1;
                        }
                        for row in updated_target_rows.iter() {
                            if !row.deleted {
                                let _ = bi.insert(new_idx, &row.values);
                                new_idx += 1;
                            }
                        }
                        for row in &inserted_new_rows {
                            let _ = bi.insert(new_idx, &row.values);
                            new_idx += 1;
                        }
                    }
                }
            }
        }
        let affected_rows = inserted_rows_for_trigger.len()
            + updated_new_rows_for_trigger.len()
            + deleted_rows_for_trigger.len();

        let mut mut_exec = crate::executor::mutation::MutationExecutor {
            catalog: self.catalog,
            storage: self.storage,
            clock: self.clock,
        };

        if !inserted_rows_for_trigger.is_empty() {
            mut_exec.execute_triggers(
                &target_table,
                crate::ast::TriggerEvent::Insert,
                false,
                &inserted_rows_for_trigger,
                &[],
                ctx,
            )?;
        }
        if !updated_new_rows_for_trigger.is_empty() {
            mut_exec.execute_triggers(
                &target_table,
                crate::ast::TriggerEvent::Update,
                false,
                &updated_new_rows_for_trigger,
                &updated_old_rows_for_trigger,
                ctx,
            )?;
        }
        if !deleted_rows_for_trigger.is_empty() {
            mut_exec.execute_triggers(
                &target_table,
                crate::ast::TriggerEvent::Delete,
                false,
                &[],
                &deleted_rows_for_trigger,
                ctx,
            )?;
        }
        // Preserve MERGE's affected row count even when AFTER triggers run DML statements.
        ctx.set_last_rowcount(affected_rows);

        if let Some(ref output) = stmt.output {
            let source_shape_fallback = if merge_output_rows.is_empty() {
                vec![crate::executor::model::ContextTable {
                    table: std::sync::Arc::new(source_table_def.clone()),
                    alias: std::sync::Arc::from(source_table_def.name.as_str()),
                    row: None,
                    storage_index: None,
                    source_aliases: Vec::new(),
                }
                .null_row()]
            } else {
                Vec::new()
            };
            let result = crate::executor::mutation::build_output_result_merge(
                output,
                &target_table,
                &merge_output_rows,
                &source_shape_fallback,
                ctx,
                mut_exec.catalog,
                mut_exec.storage,
                mut_exec.clock,
            )?;
            if let Some(ref target) = stmt.output_into {
                if let Some(result) = result.as_ref() {
                    mut_exec.insert_output_into(target, &stmt.output_into_columns, result, ctx)?;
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

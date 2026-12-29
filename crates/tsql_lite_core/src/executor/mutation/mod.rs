mod bulk;
mod delete;
mod insert;
mod insert_source;
pub(crate) mod output;
pub(crate) mod query_source;
mod shared;
mod update;
pub(crate) mod validation;
pub(crate) mod view_dml;

pub(crate) use output::{build_output_result_merge, MergeOutputRow};

use crate::catalog::Catalog;
use crate::error::DbError;
use crate::storage::Storage;

use super::clock::Clock;
use super::context::{ModuleFrame, ModuleKind};

pub(crate) struct MutationExecutor<'a> {
    pub(crate) catalog: &'a mut dyn Catalog,
    pub(crate) storage: &'a mut dyn Storage,
    pub(crate) clock: &'a dyn Clock,
}

impl<'a> MutationExecutor<'a> {
    fn find_triggers(
        &self,
        table: &crate::catalog::TableDef,
        event: crate::ast::TriggerEvent,
    ) -> Vec<crate::catalog::TriggerDef> {
        self.catalog
            .find_triggers_for_table(table.schema_or_dbo(), &table.name)
            .into_iter()
            .filter(|t| t.enabled && t.events.contains(&event))
            .cloned()
            .collect()
    }

    pub(crate) fn snapshot_for_after_triggers(
        &self,
        has_after_triggers: bool,
        table_id: u32,
    ) -> Result<
        (
            Option<crate::storage::StorageSnapshot>,
            Option<Vec<crate::storage::StoredRow>>,
        ),
        crate::error::DbError,
    > {
        if !has_after_triggers {
            return Ok((None, None));
        }
        let fast = self.storage.take_fast_snapshot();
        let fallback = if fast.is_none() {
            Some(self.storage.get_rows(table_id)?)
        } else {
            None
        };
        Ok((fast, fallback))
    }

    pub(crate) fn restore_after_trigger_error(
        &mut self,
        snap: Option<&crate::storage::StorageSnapshot>,
        prev_rows: Option<Vec<crate::storage::StoredRow>>,
        table_id: u32,
        ctx: &super::context::ExecutionContext<'_>,
    ) {
        if ctx.frame.trancount > 0 && ctx.frame.xact_state == -1 {
            // SQL Server 2019: an unhandled error inside a trigger while an outer transaction
            // is active dooms the transaction (XACT_STATE() = -1) without immediately rolling
            // back the triggering statement; changes remain visible until explicit ROLLBACK.
            return;
        }
        if let Some(snap) = snap {
            let preserve_ids: std::collections::HashSet<u32> = ctx
                .session
                .var_map
                .values()
                .filter_map(|phys| self.catalog.find_table("dbo", phys).map(|t| t.id))
                .collect();
            let target_snap = if ctx.frame.script_tx.rolled_back {
                ctx.frame.script_tx.root_snapshot.as_ref().unwrap_or(snap)
            } else {
                snap
            };
            let _ = self.storage.restore_fast_snapshot(target_snap, &preserve_ids);
        } else if let Some(prev_rows) = prev_rows {
            let _ = self.storage.replace_table(table_id, prev_rows);
        }
    }

    pub(crate) fn execute_triggers(
        &mut self,
        table: &crate::catalog::TableDef,
        event: crate::ast::TriggerEvent,
        is_instead_of: bool,
        inserted_rows: &[crate::storage::StoredRow],
        deleted_rows: &[crate::storage::StoredRow],
        ctx: &mut super::context::ExecutionContext<'_>,
    ) -> Result<(), crate::error::DbError> {
        self.execute_triggers_with_updated_cols(
            table,
            event,
            is_instead_of,
            inserted_rows,
            deleted_rows,
            None,
            ctx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn execute_triggers_with_updated_cols(
        &mut self,
        table: &crate::catalog::TableDef,
        event: crate::ast::TriggerEvent,
        is_instead_of: bool,
        inserted_rows: &[crate::storage::StoredRow],
        deleted_rows: &[crate::storage::StoredRow],
        updated_col_names: Option<&[String]>,
        ctx: &mut super::context::ExecutionContext<'_>,
    ) -> Result<(), crate::error::DbError> {
        let triggers: Vec<crate::catalog::TriggerDef> = self
            .catalog
            .find_triggers_for_table(table.schema_or_dbo(), &table.name)
            .into_iter()
            .cloned()
            .collect();
        self.run_trigger_list(
            table,
            triggers,
            event,
            is_instead_of,
            inserted_rows,
            deleted_rows,
            updated_col_names,
            ctx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_trigger_list(
        &mut self,
        table: &crate::catalog::TableDef,
        triggers: Vec<crate::catalog::TriggerDef>,
        event: crate::ast::TriggerEvent,
        is_instead_of: bool,
        inserted_rows: &[crate::storage::StoredRow],
        deleted_rows: &[crate::storage::StoredRow],
        updated_col_names: Option<&[String]>,
        ctx: &mut super::context::ExecutionContext<'_>,
    ) -> Result<(), crate::error::DbError> {
        for trigger in triggers {
            if trigger.enabled
                && trigger.events.contains(&event)
                && trigger.is_instead_of == is_instead_of
            {
                // SQL Server defaults RECURSIVE_TRIGGERS OFF: skip direct recursion of the
                // currently executing trigger.
                if !ctx.options.recursive_triggers
                    && ctx.frame.active_triggers.iter().any(|(s, n)| {
                        s.eq_ignore_ascii_case(&trigger.schema)
                            && n.eq_ignore_ascii_case(&trigger.name)
                    })
                {
                    continue;
                }
                if ctx.trigger_depth() >= 32 {
                    return Err(DbError::Custom {
                        class: 16,
                        number: 217,
                        message: "Maximum stored procedure, function, trigger, or view nesting level exceeded (limit 32).".to_string(),
                    });
                }
                let outer_trancount = ctx.frame.trancount;
                // Setup inserted/deleted pseudo-tables
                let mut trigger_ctx = ctx.subquery();
                trigger_ctx.frame.trigger_depth += 1;
                // SQL Server executes DML triggers inside an implicit transaction (@@TRANCOUNT >= 1).
                trigger_ctx.frame.trancount = outer_trancount.max(1);
                trigger_ctx.frame.script_tx.rolled_back = false;
                trigger_ctx
                    .frame
                    .active_triggers
                    .push((trigger.schema.clone(), trigger.name.clone()));
                let updated_columns: Vec<bool> = match event {
                    crate::ast::TriggerEvent::Insert => vec![true; table.columns.len()],
                    crate::ast::TriggerEvent::Delete => vec![false; table.columns.len()],
                    crate::ast::TriggerEvent::Update => match updated_col_names {
                        Some(names) => table
                            .columns
                            .iter()
                            .map(|c| names.iter().any(|n| n.eq_ignore_ascii_case(&c.name)))
                            .collect(),
                        None => vec![true; table.columns.len()],
                    },
                };
                trigger_ctx
                    .frame
                    .trigger_frames
                    .push(super::context::TriggerIntrospectionFrame {
                        object_id: trigger.object_id,
                        table_columns: table.columns.iter().map(|c| c.name.clone()).collect(),
                        updated_columns,
                    });
                if is_instead_of {
                    trigger_ctx.frame.skip_instead_of = true;
                }
                let scope_depth = trigger_ctx.frame.scope_vars.len();
                trigger_ctx.enter_scope();

                let dbo_schema_id = self.catalog.get_schema_id("dbo").unwrap_or(1);

                let prev_ins = trigger_ctx.session.temp_map.remove("INSERTED");
                let prev_del = trigger_ctx.session.temp_map.remove("DELETED");

                // SQL Server always exposes both INSERTED and DELETED pseudo-tables in
                // DML triggers (empty when the operation has no rows on that side).
                let ins_name = format!("__inserted_{}", uuid::Uuid::new_v4().simple());
                let ins_table_id = self.catalog.alloc_table_id();
                let ins_table = crate::catalog::TableDef {
                    id: ins_table_id,
                    schema_id: dbo_schema_id,
                    schema_name: "dbo".to_string(),
                    name: ins_name.clone(),
                    columns: table.columns.clone(),
                    check_constraints: vec![],
                    foreign_keys: vec![],
                    unique_constraints: vec![],
                };
                self.catalog.register_table(ins_table);
                self.storage.ensure_table(ins_table_id)?;
                for row in inserted_rows {
                    self.storage.insert_row(ins_table_id, row.clone())?;
                }
                trigger_ctx
                    .session
                    .temp_map
                    .insert("INSERTED".to_string(), ins_name.clone());
                let ins_physical = Some((ins_table_id, ins_name));

                let del_name = format!("__deleted_{}", uuid::Uuid::new_v4().simple());
                let del_table_id = self.catalog.alloc_table_id();
                let del_table = crate::catalog::TableDef {
                    id: del_table_id,
                    schema_id: dbo_schema_id,
                    schema_name: "dbo".to_string(),
                    name: del_name.clone(),
                    columns: table.columns.clone(),
                    check_constraints: vec![],
                    foreign_keys: vec![],
                    unique_constraints: vec![],
                };
                self.catalog.register_table(del_table);
                self.storage.ensure_table(del_table_id)?;
                for row in deleted_rows {
                    self.storage.insert_row(del_table_id, row.clone())?;
                }
                trigger_ctx
                    .session
                    .temp_map
                    .insert("DELETED".to_string(), del_name.clone());
                let del_physical = Some((del_table_id, del_name));

                let mut script_executor = super::script::ScriptExecutor {
                    catalog: self.catalog,
                    storage: self.storage,
                    clock: self.clock,
                };
                trigger_ctx.push_module(ModuleFrame {
                    object_id: trigger.object_id,
                    schema: trigger.schema.clone(),
                    name: trigger.name.clone(),
                    kind: ModuleKind::Trigger,
                });
                crate::executor::script::hoist_batch_declarations(
                    &trigger.body,
                    script_executor.catalog,
                    &mut trigger_ctx,
                );
                let res = script_executor.execute_batch(&trigger.body, &mut trigger_ctx);
                while trigger_ctx.frame.scope_vars.len() > scope_depth {
                    trigger_ctx.leave_scope();
                }
                trigger_ctx.pop_module();

                // Cleanup and restore any outer trigger pseudo-tables
                trigger_ctx.session.temp_map.remove("INSERTED");
                trigger_ctx.session.temp_map.remove("DELETED");
                if let Some(p) = prev_ins {
                    trigger_ctx
                        .session
                        .temp_map
                        .insert("INSERTED".to_string(), p);
                }
                if let Some(p) = prev_del {
                    trigger_ctx
                        .session
                        .temp_map
                        .insert("DELETED".to_string(), p);
                }
                if let Some((id, _name)) = ins_physical {
                    self.catalog.unregister_table_by_id(id);
                    let _ = self.storage.clear_table(id);
                }
                if let Some((id, _name)) = del_physical {
                    self.catalog.unregister_table_by_id(id);
                    let _ = self.storage.clear_table(id);
                }

                let rolled_back_in_trigger = trigger_ctx.frame.script_tx.rolled_back;
                let res_err = res.err();
                if let Some(e) = res_err {
                    if !rolled_back_in_trigger && e.number() != 3609 && outer_trancount > 0 {
                        ctx.frame.xact_state = -1;
                    }
                    return Err(e);
                }
                if rolled_back_in_trigger {
                    ctx.frame.trancount = 0;
                    ctx.frame.xact_state = 0;
                    ctx.frame.script_tx.savepoints.clear();
                    ctx.frame.script_tx.rolled_back = true;
                    return Err(DbError::Custom {
                        class: 16,
                        number: 3609,
                        message: "The transaction ended in the trigger. The batch has been aborted."
                            .to_string(),
                    });
                }
            }
        }
        Ok(())
    }

    pub(crate) fn push_dirty_insert(
        &self,
        ctx: &mut super::context::ExecutionContext<'_>,
        table_name: &str,
        row: &crate::storage::StoredRow,
    ) {
        super::dirty_buffer::push_dirty_op(
            &ctx.session.dirty_buffer,
            ctx.session_id(),
            table_name.to_string(),
            super::dirty_buffer::DirtyOp::Insert { row: row.clone() },
        );
    }

    pub(crate) fn push_dirty_update(
        &self,
        ctx: &mut super::context::ExecutionContext<'_>,
        table_name: &str,
        row_index: usize,
        new_row: &crate::storage::StoredRow,
    ) {
        super::dirty_buffer::push_dirty_op(
            &ctx.session.dirty_buffer,
            ctx.session_id(),
            table_name.to_string(),
            super::dirty_buffer::DirtyOp::Update {
                row_index,
                new_row: new_row.clone(),
            },
        );
    }

    pub(crate) fn push_dirty_delete(
        &self,
        ctx: &mut super::context::ExecutionContext<'_>,
        table_name: &str,
        row_index: usize,
    ) {
        super::dirty_buffer::push_dirty_op(
            &ctx.session.dirty_buffer,
            ctx.session_id(),
            table_name.to_string(),
            super::dirty_buffer::DirtyOp::Delete { row_index },
        );
    }

    pub(crate) fn push_dirty_truncate(
        &self,
        ctx: &mut super::context::ExecutionContext<'_>,
        table_name: &str,
    ) {
        super::dirty_buffer::push_dirty_op(
            &ctx.session.dirty_buffer,
            ctx.session_id(),
            table_name.to_string(),
            super::dirty_buffer::DirtyOp::Truncate,
        );
    }

    pub(crate) fn push_dirty_replace(
        &self,
        ctx: &mut super::context::ExecutionContext<'_>,
        table_name: &str,
        rows: Vec<crate::storage::StoredRow>,
    ) {
        super::dirty_buffer::push_dirty_op(
            &ctx.session.dirty_buffer,
            ctx.session_id(),
            table_name.to_string(),
            super::dirty_buffer::DirtyOp::ReplaceTable { rows },
        );
    }

    pub(crate) fn insert_output_into(
        &mut self,
        target: &crate::ast::ObjectName,
        into_columns: &[String],
        output_result: &crate::executor::result::QueryResult,
        ctx: &mut super::context::ExecutionContext<'_>,
    ) -> Result<(), crate::error::DbError> {
        let mut target_name = target.name.clone();
        let mut target_schema = target.schema_or_dbo().to_string();

        if let Some(mapped) = ctx.resolve_table_name(&target_name) {
            target_name = mapped;
            target_schema = "dbo".to_string();
        }

        let table = self
            .catalog
            .find_table(&target_schema, &target_name)
            .ok_or_else(|| DbError::table_not_found(&target_schema, &target_name))?
            .clone();

        let target_col_indices: Option<Vec<usize>> = if into_columns.is_empty() {
            None
        } else {
            let mut indices = Vec::with_capacity(into_columns.len());
            for col_name in into_columns {
                let idx = table
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(col_name))
                    .ok_or_else(|| DbError::column_not_found(col_name))?;
                indices.push(idx);
            }
            Some(indices)
        };

        let mut unique_index_validator = validation::UniqueIndexBatchValidator::new(
            &table,
            self.catalog,
            self.storage,
            table.id,
        )?;
        for row_values in &output_result.rows {
            let mut final_values = vec![crate::types::Value::Null; table.columns.len()];
            if let Some(ref col_indices) = target_col_indices {
                for (val, &dest_idx) in row_values.iter().zip(col_indices.iter()) {
                    final_values[dest_idx] = val.clone();
                }
            } else {
                for (idx, val) in row_values.iter().enumerate() {
                    if idx < table.columns.len() {
                        final_values[idx] = val.clone();
                    }
                }
            }

            let mut stored_row = crate::storage::StoredRow {
                values: final_values,
                deleted: false,
            };
            self.apply_missing_values(&table, &mut stored_row.values, None, ctx)?;

            // Re-validate constraints on the target table
            validation::enforce_unique_on_insert(&table, self.storage, table.id, &stored_row)?;
            unique_index_validator.validate_and_record_insert(
                &table,
                self.catalog,
                self.storage,
                table.id,
                &stored_row,
                ctx,
                self.clock,
            )?;
            validation::enforce_foreign_keys_on_insert(
                &table,
                self.catalog,
                self.storage,
                &stored_row,
            )?;
            validation::enforce_checks_on_row(
                &table,
                &stored_row,
                ctx,
                self.catalog,
                self.storage,
                self.clock,
            )?;

            crate::executor::cdc::capture_insert(self.catalog, self.storage, &table, &stored_row)?;
            self.storage.insert_row(table.id, stored_row.clone())?;
            let dirty_key = format!("{}\x02{}", table.schema_name, table.name);
            self.push_dirty_insert(ctx, &dirty_key, &stored_row);
        }

        Ok(())
    }
}

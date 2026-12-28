use crate::ast::InsertStmt;
use crate::catalog::TableDef;
use crate::error::DbError;
use crate::storage::StoredRow;
use crate::types::{DataType, Value};

use super::super::context::ExecutionContext;
use super::super::evaluator::eval_expr_to_type_constant;
use super::super::model::single_row_context;
use super::super::result::QueryResult;
use super::super::string_norm::normalize_identifier;

use super::output::build_output_result;
use super::validation::{apply_ansi_padding, enforce_string_length};
use super::MutationExecutor;

impl<'a> MutationExecutor<'a> {
    pub(crate) fn execute_insert_with_context(
        &mut self,
        stmt: &InsertStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<QueryResult>, DbError> {
        let is_insert_exec = matches!(stmt.source, crate::ast::InsertSource::Exec(_));
        if is_insert_exec {
            if ctx.frame.insert_exec_depth > 0 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 8164,
                    message: "An INSERT EXEC statement cannot be nested.".to_string(),
                });
            }
            ctx.frame.insert_exec_depth += 1;
        }
        let result = self.execute_insert_with_context_inner(stmt, ctx);
        if is_insert_exec {
            ctx.frame.insert_exec_depth -= 1;
        }
        result
    }

    fn execute_insert_with_context_inner(
        &mut self,
        stmt: &InsertStmt,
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
        let schema = target_table.schema_or_dbo().to_string();
        let table_name = target_table.name.clone();

        let mut view_check_predicates = Vec::new();
        let mut mapped_columns: Option<Option<Vec<String>>> = None;
        let orig_schema = schema.clone();
        let orig_name = table_name.clone();
        let table = if let Some(t) = self.catalog.find_table(&schema, &table_name) {
            t.clone()
        } else if let Some(view_target) =
            super::view_dml::resolve_updatable_view(self.catalog, &schema, &table_name)?
        {
            if let Some(ref cols) = stmt.columns {
                let mut mapped = Vec::with_capacity(cols.len());
                for c in cols {
                    mapped.push(view_target.map_view_column(c, &table_name)?);
                }
                mapped_columns = Some(Some(mapped));
            } else {
                mapped_columns = Some(Some(view_target.default_insert_columns(&table_name)?));
            }
            target_table = view_target.base_table;
            let _ = &target_table;
            view_check_predicates = view_target.check_predicates;
            view_target.base_table_def
        } else {
            return Err(DbError::table_not_found(&schema, &table_name));
        };

        let table_id = table.id;

        // Check for INSTEAD OF INSERT trigger (check the view itself first when inserting into a view).
        let instead_of_triggers = if ctx.frame.skip_instead_of {
            vec![]
        } else {
            let mut found = self
                .catalog
                .find_triggers_for_table(&orig_schema, &orig_name)
                .into_iter()
                .filter(|t| {
                    t.enabled
                        && t.events.contains(&crate::ast::TriggerEvent::Insert)
                        && t.is_instead_of
                })
                .cloned()
                .collect::<Vec<_>>();
            if found.is_empty() {
                found = self
                    .find_triggers(&table, crate::ast::TriggerEvent::Insert)
                    .into_iter()
                    .filter(|t| t.is_instead_of)
                    .collect::<Vec<_>>();
            }
            found
        };

        let columns_ref = mapped_columns.as_ref().unwrap_or(&stmt.columns);
        if let Some(cols) = columns_ref {
            let mut seen = std::collections::HashSet::with_capacity(cols.len());
            for col in cols {
                if !seen.insert(col.to_ascii_lowercase()) {
                    return Err(DbError::Custom {
                        class: 16,
                        number: 264,
                        message: format!(
                            "The column name '{col}' is specified more than once in the SET clause or column list of an INSERT."
                        ),
                    });
                }
            }
        }
        let insert_columns = self.get_insert_columns(&table, columns_ref);
        let rowcount_limit = if ctx.options.rowcount == 0 {
            None
        } else {
            Some(ctx.options.rowcount as usize)
        };
        let rows =
            self.collect_insert_rows(&table, &insert_columns, &stmt.source, ctx, rowcount_limit)?;
        let inserted_count = rows.len();

        if !view_check_predicates.is_empty() {
            super::view_dml::validate_view_check_option(
                &table,
                &rows,
                &view_check_predicates,
                ctx,
                self.catalog,
                self.storage,
                self.clock,
            )?;
        }
        crate::executor::rls::enforce_rls_block_predicates(
            &table,
            &rows,
            crate::catalog::SecurityBlockOp::AfterInsert,
            ctx,
            self.catalog,
            self.storage,
            self.clock,
        )?;

        if !instead_of_triggers.is_empty() {
            ctx.set_last_rowcount(inserted_count);
            self.run_trigger_list(
                &table,
                instead_of_triggers,
                crate::ast::TriggerEvent::Insert,
                true,
                &rows,
                &[],
                None,
                ctx,
            )?;

            if let Some(ref output) = stmt.output {
                let inserted: Vec<&crate::storage::StoredRow> = rows.iter().collect();
                let result = build_output_result(
                    output,
                    &table,
                    &inserted,
                    &[],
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

        let has_after_triggers = self
            .find_triggers(&table, crate::ast::TriggerEvent::Insert)
            .into_iter()
            .any(|t| !t.is_instead_of);

        let (pre_trigger_snap, pre_trigger_rows) =
            self.snapshot_for_after_triggers(has_after_triggers, table_id)?;

        let collect_rows = stmt.output.is_some() || has_after_triggers;
        let inserted_rows_for_output =
            self.commit_insert_rows(&table, table_id, rows, ctx, collect_rows)?;
        ctx.set_last_rowcount(inserted_count);

        if let Err(e) = self.execute_triggers(
            &table,
            crate::ast::TriggerEvent::Insert,
            false,
            &inserted_rows_for_output,
            &[],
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
            let inserted: Vec<&crate::storage::StoredRow> =
                inserted_rows_for_output.iter().collect();
            let result = build_output_result(
                output,
                &table,
                &inserted,
                &[],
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

    fn get_insert_columns(
        &self,
        table: &TableDef,
        stmt_columns: &Option<Vec<String>>,
    ) -> Vec<String> {
        if let Some(cols) = stmt_columns.clone() {
            cols
        } else {
            table
                .columns
                .iter()
                .filter(|c| c.computed_expr.is_none() && c.identity.is_none() && !c.is_rowversion)
                .map(|c| c.name.clone())
                .collect::<Vec<_>>()
        }
    }

    pub(crate) fn build_row_from_values_indexed(
        &mut self,
        table: &TableDef,
        col_indices: &[usize],
        row_values: Vec<Value>,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<StoredRow, DbError> {
        let mut final_values = vec![crate::types::Value::Null; table.columns.len()];
        let mut provided_cols = vec![false; table.columns.len()];
        for (&col_idx, mut value) in col_indices.iter().zip(row_values) {
            provided_cols[col_idx] = true;
            let col = &table.columns[col_idx];
            if col.computed_expr.is_some() {
                return Err(DbError::Custom {
                    class: 16,
                    number: 271,
                    message: format!(
                        "The column \"{}\" cannot be modified because it is either a computed column or is the result of a UNION operator.",
                        col.name
                    ),
                });
            }
            if col.is_rowversion {
                return Err(DbError::Execution(format!(
                    "Cannot insert an explicit value into a timestamp column '{}'.",
                    col.name
                )));
            }
            if !value.is_null() {
                if matches!(
                    value,
                    Value::Binary(_) | Value::VarBinary(_)
                ) {
                    enforce_string_length(&col.data_type, &value, &col.name)?;
                }
                value = crate::executor::value_ops::coerce_value_to_type_with_dateformat(
                    value,
                    &col.data_type,
                    &ctx.options.dateformat,
                )?;
            }
            apply_ansi_padding(&mut value, &col.data_type, col.ansi_padding_on);
            enforce_string_length(&col.data_type, &value, &col.name)?;
            final_values[col_idx] = value;
        }
        let mut temp_row = crate::storage::StoredRow {
            values: final_values,
            deleted: false,
        };
        let needs_defaults_or_computed = table.columns.iter().any(|c| {
            c.identity.is_some()
                || c.default.is_some()
                || !c.nullable
                || c.computed_expr.is_some()
                || c.is_rowversion
        });
        if needs_defaults_or_computed {
            self.apply_missing_values(table, &mut temp_row.values, Some(&provided_cols), ctx)?;
        }
        for (col, value) in table.columns.iter().zip(temp_row.values.iter_mut()) {
            enforce_string_length(&col.data_type, value, &col.name)?;
        }
        Ok(temp_row)
    }

    pub(crate) fn build_insert_row(
        &mut self,
        table: &TableDef,
        insert_columns: &[String],
        values: Vec<crate::ast::Expr>,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<StoredRow, DbError> {
        if insert_columns.len() != values.len() {
            return Err(DbError::Custom {
                class: 16,
                number: 213,
                message: "Column name or number of supplied values does not match table definition."
                    .to_string(),
            });
        }

        let mut final_values = vec![Value::Null; table.columns.len()];

        let mut provided_cols = vec![false; table.columns.len()];
        for (input_col, expr) in insert_columns.iter().zip(values.iter()) {
            let col_idx = table
                .columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(input_col))
                .ok_or_else(|| DbError::column_not_found(input_col))?;
            provided_cols[col_idx] = true;

            let col = &table.columns[col_idx];
            if col.computed_expr.is_some() {
                return Err(DbError::Custom {
                    class: 16,
                    number: 271,
                    message: format!(
                        "The column \"{}\" cannot be modified because it is either a computed column or is the result of a UNION operator.",
                        col.name
                    ),
                });
            }
            if col.is_rowversion {
                return Err(DbError::Execution(format!(
                    "Cannot insert an explicit value into a timestamp column '{}'.",
                    col.name
                )));
            }
            let value = if matches!(
                col.data_type,
                crate::types::DataType::Binary { .. } | crate::types::DataType::VarBinary { .. }
            ) {
                let raw = super::super::evaluator::eval_expr(
                    expr,
                    &[],
                    ctx,
                    self.catalog,
                    self.storage,
                    self.clock,
                )?;
                if !raw.is_null() {
                    enforce_string_length(&col.data_type, &raw, &col.name)?;
                }
                crate::executor::value_ops::coerce_value_to_type_with_dateformat(
                    raw,
                    &col.data_type,
                    &ctx.options.dateformat,
                )?
            } else {
                eval_expr_to_type_constant(
                    expr,
                    &col.data_type,
                    ctx,
                    self.catalog,
                    self.storage,
                    self.clock,
                )?
            };
            let mut value = value;
            apply_ansi_padding(&mut value, &col.data_type, col.ansi_padding_on);
            enforce_string_length(&col.data_type, &value, &col.name)?;
            final_values[col_idx] = value;
        }

        self.apply_missing_values(table, &mut final_values, Some(&provided_cols), ctx)?;
        for (col, value) in table.columns.iter().zip(final_values.iter_mut()) {
            apply_ansi_padding(value, &col.data_type, col.ansi_padding_on);
            enforce_string_length(&col.data_type, value, &col.name)?;
        }

        Ok(StoredRow {
            values: final_values,
            deleted: false,
        })
    }

    pub(crate) fn apply_missing_values(
        &mut self,
        table: &TableDef,
        final_values: &mut [Value],
        provided_cols: Option<&[bool]>,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<(), DbError> {
        crate::executor::temporal::fill_temporal_insert_values(
            table,
            final_values,
            self.catalog,
            self.clock,
        );
        for (idx, col) in table.columns.iter().enumerate() {
            if col.computed_expr.is_some() {
                continue;
            }
            if col.is_rowversion {
                let rv = self.catalog.next_rowversion();
                final_values[idx] = Value::Binary(rv.to_be_bytes().to_vec());
                continue;
            }
            if matches!(final_values[idx], Value::Null) {
                if col.identity.is_some() {
                    let next_val = self.catalog.next_identity_value(table.id, &col.name)?;
                    ctx.set_last_identity(next_val);
                    final_values[idx] = match &col.data_type {
                        DataType::TinyInt => Value::TinyInt(next_val as u8),
                        DataType::SmallInt => Value::SmallInt(next_val as i16),
                        DataType::Int => Value::Int(next_val as i32),
                        DataType::BigInt => Value::BigInt(next_val),
                        DataType::Decimal { scale, .. } => {
                            let raw = next_val as i128 * 10i128.pow(*scale as u32);
                            Value::Decimal(raw, *scale)
                        }
                        _ => {
                            return Err(DbError::Execution(format!(
                                "identity not supported for column type {:?}",
                                col.data_type
                            )))
                        }
                    };
                    continue;
                }

                let is_explicit_null = provided_cols.is_some_and(|p| p.get(idx).copied().unwrap_or(false));
                if !is_explicit_null {
                    if let Some(default_expr) = &col.default {
                        final_values[idx] = eval_expr_to_type_constant(
                            default_expr,
                            &col.data_type,
                            ctx,
                            self.catalog,
                            self.storage,
                            self.clock,
                        )?;
                        continue;
                    }
                }

                if !col.nullable {
                    return Err(DbError::Execution(format!(
                        "column '{}' does not allow NULL",
                        col.name
                    )));
                }
            } else if col.identity.is_some() {
                let table_upper = normalize_identifier(&table.name);
                if !ctx.options.identity_insert.contains(&table_upper) {
                    return Err(DbError::Custom {
                        class: 16,
                        number: 544,
                        message: format!(
                            "Cannot insert explicit value for identity column in table '{}' when IDENTITY_INSERT is set to OFF.",
                            table.name
                        ),
                    });
                }
                let explicit_val = match &final_values[idx] {
                    Value::TinyInt(v) => Some(*v as i64),
                    Value::SmallInt(v) => Some(*v as i64),
                    Value::Int(v) => Some(*v as i64),
                    Value::BigInt(v) => Some(*v),
                    Value::Decimal(raw, scale) => {
                        let divisor = 10_i128.pow(*scale as u32);
                        Some((*raw / divisor) as i64)
                    }
                    _ => None,
                };
                if let Some(v) = explicit_val {
                    self.catalog
                        .record_explicit_identity_value(table.id, &col.name, v)?;
                }
            }
        }

        for (idx, col) in table.columns.iter().enumerate() {
            if let Some(computed) = &col.computed_expr {
                let snapshot = StoredRow {
                    values: final_values.to_vec(),
                    deleted: false,
                };
                let joined = single_row_context(table, snapshot);
                let value = super::super::evaluator::eval_expr(
                    computed,
                    &joined,
                    ctx,
                    self.catalog,
                    self.storage,
                    self.clock,
                )?;
                final_values[idx] = value;
            }
        }

        for (col, value) in table.columns.iter().zip(final_values.iter_mut()) {
            apply_ansi_padding(value, &col.data_type, col.ansi_padding_on);
        }
        Ok(())
    }
}

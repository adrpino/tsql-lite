use crate::ast::Assignment;
use crate::catalog::{Catalog, TableDef};
use crate::error::DbError;
use crate::storage::{Storage, StoredRow};

use super::super::super::clock::Clock;
use super::super::super::context::ExecutionContext;
use super::super::super::evaluator::eval_expr_to_type_in_context;
use super::super::super::model::single_row_context;
use super::padding::{apply_ansi_padding, enforce_string_length};

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_assignments(
    table: &TableDef,
    row: &mut StoredRow,
    assignments: &[Assignment],
    joined: &super::super::super::model::JoinedRow,
    ctx: &mut ExecutionContext<'_>,
    catalog: &mut dyn Catalog,
    storage: &mut dyn Storage,
    clock: &dyn Clock,
) -> Result<(), DbError> {
    let mut seen_target_cols = std::collections::HashSet::with_capacity(assignments.len());
    for assignment in assignments {
        if assignment.column.starts_with('@') {
            let val = super::super::super::evaluator::eval_expr(
                &assignment.expr,
                joined,
                ctx,
                catalog,
                storage,
                clock,
            )?;
            let coerced = if let Some((var_ty, _)) = ctx.session.get_var(&assignment.column) {
                let var_ty = var_ty.clone();
                crate::executor::value_ops::coerce_value_to_type_with_dateformat(
                    val,
                    &var_ty,
                    &ctx.options.dateformat,
                )?
            } else {
                val
            };
            if let Some((_, slot)) = ctx.session.get_var_mut(&assignment.column) {
                *slot = coerced;
            }
            continue;
        }
        let idx = table
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(&assignment.column))
            .ok_or_else(|| DbError::column_not_found(&assignment.column))?;
        if !seen_target_cols.insert(idx) {
            return Err(DbError::Custom {
                class: 16,
                number: 264,
                message: format!(
                    "The column name '{}' is specified more than once in the SET clause or column list of an INSERT.",
                    table.columns[idx].name
                ),
            });
        }
        let target = &table.columns[idx].data_type;
        if table.columns[idx].identity.is_some() {
            return Err(DbError::Custom {
                class: 16,
                number: 8102,
                message: format!("Cannot update identity column '{}'.", table.columns[idx].name),
            });
        }
        if table.columns[idx].computed_expr.is_some() {
            return Err(DbError::Custom {
                class: 16,
                number: 271,
                message: format!(
                    "The column \"{}\" cannot be modified because it is either a computed column or is the result of a UNION operator.",
                    table.columns[idx].name
                ),
            });
        }
        if table.columns[idx].is_rowversion {
            return Err(DbError::Execution(format!(
                "Cannot update a timestamp column '{}'.",
                table.columns[idx].name
            )));
        }
        let value = eval_expr_to_type_in_context(
            &assignment.expr,
            target,
            joined,
            ctx,
            catalog,
            storage,
            clock,
        )?;
        let mut value = value;
        apply_ansi_padding(&mut value, target, table.columns[idx].ansi_padding_on);
        enforce_string_length(target, &value, &table.columns[idx].name)?;
        row.values[idx] = value;
    }

    for (idx, col) in table.columns.iter().enumerate() {
        if col.is_rowversion {
            let rv = catalog.next_rowversion();
            row.values[idx] = crate::types::Value::Binary(rv.to_be_bytes().to_vec());
            continue;
        }
        if let Some(computed) = &col.computed_expr {
            let snapshot = row.clone();
            let joined = single_row_context(table, snapshot);
            let value = super::super::super::evaluator::eval_expr(
                computed, &joined, ctx, catalog, storage, clock,
            )?;
            let mut value = value;
            apply_ansi_padding(&mut value, &col.data_type, col.ansi_padding_on);
            enforce_string_length(&col.data_type, &value, &col.name)?;
            row.values[idx] = value;
        }
    }

    for (col, value) in table.columns.iter().zip(row.values.iter_mut()) {
        apply_ansi_padding(value, &col.data_type, col.ansi_padding_on);
        enforce_string_length(&col.data_type, value, &col.name)?;
    }
    Ok(())
}

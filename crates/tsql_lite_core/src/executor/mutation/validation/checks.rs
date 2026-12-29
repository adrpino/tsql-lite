use crate::catalog::TableDef;
use crate::error::DbError;
use crate::storage::StoredRow;
use crate::types::Value;

use super::super::super::clock::Clock;
use super::super::super::context::ExecutionContext;
use super::super::super::model::single_row_context;

pub(crate) fn validate_row_against_table(
    table: &TableDef,
    values: &[Value],
) -> Result<(), DbError> {
    for (col, value) in table.columns.iter().zip(values.iter()) {
        if !col.nullable && value.is_null() {
            return Err(DbError::Custom {
                class: 16,
                number: 515,
                message: format!(
                    "Cannot insert the value NULL into column '{}', table '{}'; column does not allow nulls. UPDATE fails.",
                    col.name, table.name
                ),
            });
        }
    }
    Ok(())
}

pub(crate) fn enforce_checks_on_row(
    table: &TableDef,
    row: &StoredRow,
    ctx: &mut ExecutionContext<'_>,
    catalog: &mut dyn crate::catalog::Catalog,
    storage: &mut dyn crate::storage::Storage,
    clock: &dyn Clock,
) -> Result<(), DbError> {
    if table.check_constraints.is_empty() && !table.columns.iter().any(|c| c.check.is_some()) {
        return Ok(());
    }
    let joined = single_row_context(table, row.clone());
    for col in &table.columns {
        if let Some(check_expr) = &col.check {
            let check_val = super::super::super::evaluator::eval_expr(
                check_expr, &joined, ctx, catalog, storage, clock,
            )?;
            if !check_val.is_null() && !super::super::super::value_ops::truthy(&check_val) {
                let cname = col
                    .check_constraint_name
                    .as_deref()
                    .unwrap_or("unnamed_check");
                return Err(DbError::Execution(format!(
                    "CHECK constraint '{}' violated",
                    cname
                )));
            }
        }
    }

    for chk in &table.check_constraints {
        if !chk.enabled {
            continue;
        }
        let check_val = super::super::super::evaluator::eval_expr(
            &chk.expr, &joined, ctx, catalog, storage, clock,
        )?;
        if !check_val.is_null() && !super::super::super::value_ops::truthy(&check_val) {
            return Err(DbError::Execution(format!(
                "CHECK constraint '{}' violated",
                chk.name
            )));
        }
    }

    Ok(())
}

pub(crate) fn validate_check_constraint_on_rows(
    table: &TableDef,
    constraint_name: &str,
    expr: &crate::ast::Expr,
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn crate::catalog::Catalog,
    storage: &dyn crate::storage::Storage,
    clock: &dyn Clock,
) -> Result<(), DbError> {
    let table_arc = std::sync::Arc::new(table.clone());
    let alias_arc: std::sync::Arc<str> = std::sync::Arc::from(table.name.as_str());
    for entry in storage.scan_rows(table.id)? {
        let row = entry?;
        if row.deleted {
            continue;
        }
        let joined = super::super::super::model::single_row_context_arc(
            std::sync::Arc::clone(&table_arc),
            std::sync::Arc::clone(&alias_arc),
            row,
        );
        let check_val =
            super::super::super::evaluator::eval_expr(expr, &joined, ctx, catalog, storage, clock)?;
        if !check_val.is_null() && !super::super::super::value_ops::truthy(&check_val) {
            return Err(DbError::Custom {
                class: 16,
                number: 547,
                message: format!(
                    "The ALTER TABLE statement conflicted with the CHECK constraint \"{}\". The conflict occurred in table \"{}\".",
                    constraint_name, table.name
                ),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{parse_batch, Engine};

    #[test]
    fn alter_table_check_conflict_returns_547_and_update_null_returns_515() {
        let engine = Engine::new();
        engine
            .execute_batch(
                parse_batch(
                    "CREATE TABLE dbo.ChkT (Id INT NOT NULL, Amt INT NOT NULL);
                     INSERT INTO dbo.ChkT (Id, Amt) VALUES (1, -5);",
                )
                .unwrap(),
            )
            .unwrap();
        let err_547 = engine
            .execute_batch(
                parse_batch("ALTER TABLE dbo.ChkT ADD CONSTRAINT CK_Pos CHECK (Amt >= 0);")
                    .unwrap(),
            )
            .unwrap_err();
        assert_eq!(err_547.number(), 547);

        let err_515 = engine
            .execute_batch(parse_batch("UPDATE dbo.ChkT SET Amt = NULL WHERE Id = 1;").unwrap())
            .unwrap_err();
        assert_eq!(err_515.number(), 515);
    }
}

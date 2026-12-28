use crate::catalog::{ColumnDef, TableDef};
use crate::error::DbError;
use crate::storage::StoredRow;
use crate::types::Value;

use crate::executor::context::ExecutionContext;
use crate::executor::model::{ContextTable, JoinedRow};
use crate::executor::physical::PhysicalUnpivot;

pub(crate) fn execute_unpivot(
    rows: Vec<JoinedRow>,
    unpivot: &PhysicalUnpivot,
    source_shape: &[ContextTable],
    _ctx: &mut ExecutionContext,
) -> Result<Vec<JoinedRow>, DbError> {
    let spec = &unpivot.spec;
    let schema_row: &[ContextTable] = rows.first().map(Vec::as_slice).unwrap_or(source_shape);
    if !schema_row.is_empty() {
        for col_to_unpivot in &spec.column_list {
            let column_exists = schema_row.iter().any(|ct| {
                ct.table
                    .columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(col_to_unpivot))
            });
            if !column_exists {
                return Err(DbError::column_not_found(col_to_unpivot));
            }
        }
    }

    if rows.is_empty() {
        return Ok(rows);
    }

    let mut result_rows = Vec::new();
    let first_row = &rows[0];

    let mut fixed_cols = Vec::new();
    for ct in first_row {
        for (col_idx, col) in ct.table.columns.iter().enumerate() {
            if !spec
                .column_list
                .iter()
                .any(|c| c.eq_ignore_ascii_case(&col.name))
            {
                fixed_cols.push((ct.alias.clone(), col.clone(), col_idx));
            }
        }
    }

    for col_to_unpivot in &spec.column_list {
        let mut column_exists = false;
        for ct in first_row {
            if ct
                .table
                .columns
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(col_to_unpivot))
            {
                column_exists = true;
                break;
            }
        }
        if !column_exists {
            return Err(DbError::column_not_found(col_to_unpivot));
        }
    }

    let mut output_columns = Vec::new();
    for (_, col, _) in &fixed_cols {
        output_columns.push(col.clone());
    }
    output_columns.push(ColumnDef {
        id: (output_columns.len() + 1) as u32,
        name: spec.pivot_col.clone(),
        data_type: crate::types::DataType::VarChar { max_len: 128 },
        nullable: false,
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
    });
    output_columns.push(ColumnDef {
        id: (output_columns.len() + 1) as u32,
        name: spec.value_col.clone(),
        data_type: crate::types::DataType::SqlVariant,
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
    });

    let unpivot_table_def = std::sync::Arc::new(TableDef {
        id: 0,
        schema_id: 1,
        schema_name: "dbo".to_string(),
        name: unpivot.alias.clone(),
        columns: output_columns,
        check_constraints: vec![],
        foreign_keys: vec![],
        unique_constraints: vec![],
    });

    for row in rows {
        for col_to_unpivot in &spec.column_list {
            let mut val = Value::Null;
            for ct in &row {
                if let Some(pos) = ct
                    .table
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(col_to_unpivot))
                {
                    if let Some(r) = &ct.row {
                        val = r.values[pos].clone();
                        break;
                    }
                }
            }

            if matches!(val, Value::Null) {
                continue;
            }

            let mut new_values = Vec::new();
            for (alias, _col, idx) in &fixed_cols {
                let mut found_val = Value::Null;
                for ct in &row {
                    if ct.matches_alias(alias) {
                        if let Some(r) = &ct.row {
                            found_val = r.values[*idx].clone();
                        }
                        break;
                    }
                }
                new_values.push(found_val);
            }
            new_values.push(Value::VarChar(col_to_unpivot.clone()));
            new_values.push(val);

            result_rows.push(vec![ContextTable {
                table: unpivot_table_def.clone(),
                alias: std::sync::Arc::from(unpivot.alias.as_str()),
                row: Some(std::sync::Arc::new(StoredRow {
                    values: new_values,
                    deleted: false,
                })),
                storage_index: Some(0),
                source_aliases: unpivot.source_aliases.clone(),
            }]);
        }
    }

    Ok(result_rows)
}

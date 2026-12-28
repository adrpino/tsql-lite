use crate::ast::{OutputColumn, OutputSource};
use crate::catalog::{Catalog, ColumnDef, TableDef};
use crate::error::DbError;
use crate::executor::clock::Clock;
use crate::executor::context::ExecutionContext;
use crate::executor::evaluator::eval_expr;
use crate::executor::model::{ContextTable, JoinedRow};
use crate::storage::{Storage, StoredRow};
use crate::types::{DataType, Value};

use super::super::result::QueryResult;

fn expr_references_qualifier(expr: &crate::ast::Expr, qualifier: &str) -> bool {
    use crate::ast::Expr;
    match expr {
        Expr::QualifiedIdentifier(parts) if parts.len() >= 2 => parts[parts.len() - 2]
            .eq_ignore_ascii_case(qualifier),
        Expr::QualifiedWildcard(parts) => parts
            .last()
            .is_some_and(|p| p.eq_ignore_ascii_case(qualifier)),
        Expr::Binary { left, right, .. } => {
            expr_references_qualifier(left, qualifier)
                || expr_references_qualifier(right, qualifier)
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull(expr)
        | Expr::IsNotNull(expr)
        | Expr::Cast { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::TryConvert { expr, .. } => expr_references_qualifier(expr, qualifier),
        Expr::FunctionCall { args, .. } => {
            args.iter().any(|a| expr_references_qualifier(a, qualifier))
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            operand
                .as_deref()
                .is_some_and(|e| expr_references_qualifier(e, qualifier))
                || when_clauses.iter().any(|wc| {
                    expr_references_qualifier(&wc.condition, qualifier)
                        || expr_references_qualifier(&wc.result, qualifier)
                })
                || else_result
                    .as_deref()
                    .is_some_and(|e| expr_references_qualifier(e, qualifier))
        }
        Expr::InList { expr, list, .. } => {
            expr_references_qualifier(expr, qualifier)
                || list.iter().any(|e| expr_references_qualifier(e, qualifier))
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_references_qualifier(expr, qualifier)
                || expr_references_qualifier(low, qualifier)
                || expr_references_qualifier(high, qualifier)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_references_qualifier(expr, qualifier)
                || expr_references_qualifier(pattern, qualifier)
                || escape
                    .as_deref()
                    .is_some_and(|e| expr_references_qualifier(e, qualifier))
        }
        _ => false,
    }
}

/// Rejects `OUTPUT` expressions that qualify a column with the mutation target
/// table/alias itself (SQL Server Msg 4104: must use `INSERTED` / `DELETED`
/// instead). Runs before storage mutation so failed statements have no side effects.
pub(crate) fn validate_output_target_alias(
    output: &[OutputColumn],
    target_alias: &str,
) -> Result<(), DbError> {
    for col in output {
        if col.source == OutputSource::Expr {
            if let Some(ref expr) = col.expr {
                if let crate::ast::Expr::QualifiedWildcard(parts) = expr {
                    let prefix = parts.last().map(String::as_str).unwrap_or(target_alias);
                    if prefix.eq_ignore_ascii_case(target_alias) {
                        return Err(DbError::Custom {
                            class: 15,
                            number: 107,
                            message: format!(
                                "The column prefix '{prefix}' does not match with a table name or alias name used in the query."
                            ),
                        });
                    }
                } else if expr_references_qualifier(expr, target_alias) {
                    return Err(DbError::Custom {
                        class: 16,
                        number: 4104,
                        message: format!(
                            "The multi-part identifier \"{target_alias}.{}\" could not be bound.",
                            col.column
                        ),
                    });
                }
            }
        }
    }
    Ok(())
}

fn validate_empty_output_exprs(
    expanded: &[OutputColumn],
    table: &TableDef,
    extra_sample: &[ContextTable],
    action: Option<&'static str>,
    ctx: &ExecutionContext<'_>,
) -> Result<(), DbError> {
    let empty_env = build_output_eval_env(table, None, None, extra_sample, action);
    for col in expanded {
        if col.source == OutputSource::Expr {
            if let Some(ref expr) = col.expr {
                crate::executor::query::binding_check::validate_expr_binding(
                    expr, &empty_env, ctx, None,
                )?;
            }
        }
    }
    Ok(())
}

fn build_output_columns(output: &[OutputColumn]) -> Vec<String> {
    output
        .iter()
        .map(|col| {
            col.alias.clone().unwrap_or_else(|| match col.source {
                OutputSource::Inserted => format!("INSERTED.{}", col.column),
                OutputSource::Deleted => format!("DELETED.{}", col.column),
                OutputSource::Expr => col.column.clone(),
            })
        })
        .collect()
}

fn expand_wildcards(
    output: &[OutputColumn],
    table: &TableDef,
    extra_sample: &[ContextTable],
) -> Result<Vec<OutputColumn>, DbError> {
    let mut expanded = Vec::new();
    for col in output {
        if col.is_wildcard {
            for tcol in &table.columns {
                if tcol.computed_expr.is_some() {
                    continue;
                }
                expanded.push(OutputColumn {
                    source: col.source,
                    column: tcol.name.clone(),
                    expr: None,
                    alias: None,
                    is_wildcard: false,
                });
            }
        } else if col.source == OutputSource::Expr {
            if let Some(crate::ast::Expr::QualifiedWildcard(parts)) = &col.expr {
                let qualifier = parts.last().map(String::as_str).unwrap_or("");
                if let Some(ct) = extra_sample
                    .iter()
                    .find(|ct| ct.matches_qualifier(qualifier))
                {
                    for scol in &ct.table.columns {
                        expanded.push(OutputColumn {
                            source: OutputSource::Expr,
                            column: scol.name.clone(),
                            expr: Some(crate::ast::Expr::QualifiedIdentifier(vec![
                                qualifier.to_string(),
                                scol.name.clone(),
                            ])),
                            alias: None,
                            is_wildcard: false,
                        });
                    }
                    continue;
                }
                return Err(DbError::Custom {
                    class: 15,
                    number: 107,
                    message: format!(
                        "The column prefix '{qualifier}' does not match with a table name or alias name used in the query."
                    ),
                });
            }
            expanded.push(col.clone());
        } else {
            expanded.push(col.clone());
        }
    }
    Ok(expanded)
}

fn build_output_eval_env(
    table: &TableDef,
    inserted: Option<&[Value]>,
    deleted: Option<&[Value]>,
    extra: &[ContextTable],
    action: Option<&'static str>,
) -> JoinedRow {
    let mut env: JoinedRow = extra.to_vec();
    if let Some(act) = action {
        let action_table = TableDef {
            id: 0,
            schema_id: 0,
            schema_name: String::new(),
            name: "__output_meta".to_string(),
            columns: vec![ColumnDef {
                id: 1,
                name: "$action".to_string(),
                data_type: DataType::VarChar { max_len: 10 },
                nullable: false,
                default: None,
                default_constraint_name: None,
                identity: None,
                primary_key: false,
                unique: false,
                check: None,
                check_constraint_name: None,
                computed_expr: None,
                collation: None,
                ansi_padding_on: true,
                is_rowversion: false,
                is_clustered: false,
            }],
            check_constraints: Vec::new(),
            foreign_keys: Vec::new(),
            unique_constraints: Vec::new(),
        };
        env.push(ContextTable {
            table: std::sync::Arc::new(action_table),
            alias: std::sync::Arc::from("__output_meta"),
            row: Some(std::sync::Arc::new(StoredRow {
                values: vec![Value::VarChar(act.to_string())],
                deleted: false,
            })),
            storage_index: None,
            source_aliases: Vec::new(),
        });
    }
    let table_arc = std::sync::Arc::new(table.clone());
    env.push(ContextTable {
        table: std::sync::Arc::clone(&table_arc),
        alias: std::sync::Arc::from("INSERTED"),
        row: inserted.map(|vals| {
            std::sync::Arc::new(StoredRow {
                values: vals.to_vec(),
                deleted: false,
            })
        }),
        storage_index: None,
        source_aliases: Vec::new(),
    });
    env.push(ContextTable {
        table: table_arc,
        alias: std::sync::Arc::from("DELETED"),
        row: deleted.map(|vals| {
            std::sync::Arc::new(StoredRow {
                values: vals.to_vec(),
                deleted: false,
            })
        }),
        storage_index: None,
        source_aliases: Vec::new(),
    });
    env
}

fn extract_output_value(
    output_col: &OutputColumn,
    table: &TableDef,
    row: &StoredRow,
) -> Result<Value, DbError> {
    let col_idx = table
        .columns
        .iter()
        .position(|c| c.name.eq_ignore_ascii_case(&output_col.column))
        .ok_or_else(|| DbError::column_not_found(&output_col.column))?;
    Ok(row.values[col_idx].clone())
}

fn resolve_col_idx(col_name: &str, table: &TableDef) -> Result<usize, DbError> {
    table
        .columns
        .iter()
        .position(|c| c.name.eq_ignore_ascii_case(col_name))
        .ok_or_else(|| DbError::column_not_found(col_name))
}

#[allow(clippy::too_many_arguments)]
pub fn build_output_result(
    output: &[OutputColumn],
    table: &TableDef,
    inserted_rows: &[&StoredRow],
    deleted_rows: &[&StoredRow],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Option<QueryResult>, DbError> {
    build_output_result_with_context(
        output,
        table,
        inserted_rows,
        deleted_rows,
        None,
        ctx,
        catalog,
        storage,
        clock,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_output_result_with_context(
    output: &[OutputColumn],
    table: &TableDef,
    inserted_rows: &[&StoredRow],
    deleted_rows: &[&StoredRow],
    extra_rows: Option<&[JoinedRow]>,
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Option<QueryResult>, DbError> {
    if output.is_empty() {
        return Ok(None);
    }

    let extra_sample = extra_rows
        .and_then(|rows| rows.first())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let expanded = expand_wildcards(output, table, extra_sample)?;
    let columns = build_output_columns(&expanded);
    let has_expr = expanded.iter().any(|c| c.source == OutputSource::Expr);
    let mut rows = Vec::new();

    if inserted_rows.is_empty() && deleted_rows.is_empty() {
        if has_expr {
            validate_empty_output_exprs(&expanded, table, extra_sample, None, ctx)?;
        }
        let n = columns.len();
        let column_nullabilities = vec![true; columns.len()];
        return Ok(Some(QueryResult {
            columns,
            column_types: vec![crate::types::DataType::VarChar { max_len: 4000 }; n],
            column_nullabilities,
            rows,
            ..Default::default()
        }));
    }

    if !inserted_rows.is_empty() && !deleted_rows.is_empty() {
        for (i, (inserted, deleted)) in inserted_rows.iter().zip(deleted_rows.iter()).enumerate() {
            let extra = extra_rows
                .and_then(|r| r.get(i))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let env = if has_expr {
                build_output_eval_env(
                    table,
                    Some(&inserted.values),
                    Some(&deleted.values),
                    extra,
                    Some("UPDATE"),
                )
            } else {
                Vec::new()
            };
            let mut row = Vec::new();
            for col in &expanded {
                let val = match col.source {
                    OutputSource::Inserted => extract_output_value(col, table, inserted)?,
                    OutputSource::Deleted => extract_output_value(col, table, deleted)?,
                    OutputSource::Expr => match &col.expr {
                        Some(expr) => eval_expr(expr, &env, ctx, catalog, storage, clock)?,
                        None => Value::Null,
                    },
                };
                row.push(val);
            }
            rows.push(row);
        }
        let column_types = derive_column_types(&rows, columns.len());
        let column_nullabilities = vec![true; columns.len()];
        return Ok(Some(QueryResult {
            columns,
            column_types,
            column_nullabilities,
            rows,
            ..Default::default()
        }));
    }

    if !inserted_rows.is_empty() {
        for (i, inserted) in inserted_rows.iter().enumerate() {
            let extra = extra_rows
                .and_then(|r| r.get(i))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let env = if has_expr {
                build_output_eval_env(table, Some(&inserted.values), None, extra, Some("INSERT"))
            } else {
                Vec::new()
            };
            let mut row = Vec::new();
            for col in &expanded {
                let val = match col.source {
                    OutputSource::Inserted => extract_output_value(col, table, inserted)?,
                    OutputSource::Deleted => Value::Null,
                    OutputSource::Expr => match &col.expr {
                        Some(expr) => eval_expr(expr, &env, ctx, catalog, storage, clock)?,
                        None => Value::Null,
                    },
                };
                row.push(val);
            }
            rows.push(row);
        }
        let column_types = derive_column_types(&rows, columns.len());
        let column_nullabilities = vec![true; columns.len()];
        return Ok(Some(QueryResult {
            columns,
            column_types,
            column_nullabilities,
            rows,
            ..Default::default()
        }));
    }

    for (i, deleted) in deleted_rows.iter().enumerate() {
        let extra = extra_rows
            .and_then(|r| r.get(i))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let env = if has_expr {
            build_output_eval_env(table, None, Some(&deleted.values), extra, Some("DELETE"))
        } else {
            Vec::new()
        };
        let mut row = Vec::new();
        for col in &expanded {
            let val = match col.source {
                OutputSource::Inserted => Value::Null,
                OutputSource::Deleted => extract_output_value(col, table, deleted)?,
                OutputSource::Expr => match &col.expr {
                    Some(expr) => eval_expr(expr, &env, ctx, catalog, storage, clock)?,
                    None => Value::Null,
                },
            };
            row.push(val);
        }
        rows.push(row);
    }

    let column_types = derive_column_types(&rows, columns.len());
    let column_nullabilities = vec![true; columns.len()];
    Ok(Some(QueryResult {
        columns,
        column_types,
        column_nullabilities,
        rows,
        ..Default::default()
    }))
}

pub struct MergeOutputRow {
    pub inserted_values: Option<Vec<Value>>,
    pub deleted_values: Option<Vec<Value>>,
    pub source_row: JoinedRow,
    pub action: &'static str,
}

#[allow(clippy::too_many_arguments)]
pub fn build_output_result_merge(
    output: &[OutputColumn],
    table: &TableDef,
    merge_rows: &[MergeOutputRow],
    source_shape_fallback: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Option<QueryResult>, DbError> {
    if output.is_empty() {
        return Ok(None);
    }

    let merge_extra_sample = merge_rows
        .first()
        .map(|r| r.source_row.as_slice())
        .unwrap_or(source_shape_fallback);
    let expanded = expand_wildcards(output, table, merge_extra_sample)?;
    let columns = build_output_columns(&expanded);
    let has_expr = expanded.iter().any(|c| c.source == OutputSource::Expr);
    let mut rows = Vec::new();

    if merge_rows.is_empty() && has_expr {
        validate_empty_output_exprs(&expanded, table, merge_extra_sample, Some("MERGE"), ctx)?;
    }

    for merge_row in merge_rows {
        let env = if has_expr {
            build_output_eval_env(
                table,
                merge_row.inserted_values.as_deref(),
                merge_row.deleted_values.as_deref(),
                &merge_row.source_row,
                Some(merge_row.action),
            )
        } else {
            Vec::new()
        };
        let mut row = Vec::new();
        for col in &expanded {
            let val = match col.source {
                OutputSource::Inserted => match &merge_row.inserted_values {
                    Some(inserted) => inserted[resolve_col_idx(&col.column, table)?].clone(),
                    None => Value::Null,
                },
                OutputSource::Deleted => match &merge_row.deleted_values {
                    Some(deleted) => deleted[resolve_col_idx(&col.column, table)?].clone(),
                    None => Value::Null,
                },
                OutputSource::Expr => match &col.expr {
                    Some(expr) => eval_expr(expr, &env, ctx, catalog, storage, clock)?,
                    None => Value::Null,
                },
            };
            row.push(val);
        }
        rows.push(row);
    }

    let column_types = derive_column_types(&rows, columns.len());
    let column_nullabilities = vec![true; columns.len()];
    Ok(Some(QueryResult {
        columns,
        column_types,
        column_nullabilities,
        rows,
        ..Default::default()
    }))
}

fn derive_column_types(rows: &[Vec<Value>], num_cols: usize) -> Vec<crate::types::DataType> {
    let mut column_types = Vec::with_capacity(num_cols);
    if !rows.is_empty() {
        for val in &rows[0] {
            column_types.push(
                val.data_type()
                    .unwrap_or(crate::types::DataType::VarChar { max_len: 4000 }),
            );
        }
    } else {
        column_types = vec![crate::types::DataType::VarChar { max_len: 4000 }; num_cols];
    }
    column_types
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::ast::{Expr, OutputColumn, OutputSource};
    use crate::catalog::{ColumnDef, TableDef};
    use crate::executor::model::ContextTable;
    use crate::storage::StoredRow;
    use crate::types::{DataType, Value};

    use super::{build_output_eval_env, expand_wildcards, validate_output_target_alias};

    fn make_col(id: u32, name: &str, data_type: DataType) -> ColumnDef {
        ColumnDef {
            id,
            name: name.to_string(),
            data_type,
            nullable: false,
            primary_key: false,
            unique: false,
            identity: None,
            default: None,
            default_constraint_name: None,
            computed_expr: None,
            check: None,
            check_constraint_name: None,
            collation: None,
            is_clustered: false,
            ansi_padding_on: true,
            is_rowversion: false,
        }
    }

    fn sample_source_ctx() -> ContextTable {
        ContextTable {
            table: Arc::new(TableDef {
                id: 2,
                schema_id: 1,
                schema_name: "dbo".to_string(),
                name: "__tablevar_Updates".to_string(),
                columns: vec![
                    make_col(1, "Seq", DataType::Int),
                    make_col(2, "Label", DataType::VarChar { max_len: 50 }),
                ],
                check_constraints: vec![],
                foreign_keys: vec![],
                unique_constraints: vec![],
            }),
            alias: Arc::from("S"),
            row: Some(Arc::new(StoredRow {
                values: vec![Value::Int(10), Value::VarChar("New".to_string())],
                deleted: false,
            })),
            storage_index: None,
            source_aliases: vec![],
        }
    }

    fn sample_target_table() -> TableDef {
        TableDef {
            id: 1,
            schema_id: 1,
            schema_name: "dbo".to_string(),
            name: "Items".to_string(),
            columns: vec![make_col(1, "Id", DataType::Int)],
            check_constraints: vec![],
            foreign_keys: vec![],
            unique_constraints: vec![],
        }
    }

    #[test]
    fn expand_wildcards_expands_joined_source_qualified_wildcard() {
        let target = sample_target_table();
        let extra = vec![sample_source_ctx()];
        let output = vec![OutputColumn {
            source: OutputSource::Expr,
            column: String::new(),
            expr: Some(Expr::QualifiedWildcard(vec!["S".to_string()])),
            alias: None,
            is_wildcard: false,
        }];
        let expanded = expand_wildcards(&output, &target, &extra).unwrap();
        assert_eq!(expanded.len(), 2);
        assert_eq!(expanded[0].column, "Seq");
        assert_eq!(expanded[1].column, "Label");
        assert_eq!(
            expanded[0].expr,
            Some(Expr::QualifiedIdentifier(vec![
                "S".to_string(),
                "Seq".to_string()
            ]))
        );
    }

    #[test]
    fn build_output_eval_env_binds_extra_source_inserted_and_deleted() {
        let target = sample_target_table();
        let extra = vec![sample_source_ctx()];
        let env = build_output_eval_env(
            &target,
            Some(&[Value::Int(1)]),
            Some(&[Value::Int(1)]),
            &extra,
            Some("UPDATE"),
        );
        let aliases: Vec<&str> = env.iter().map(|ct| ct.alias.as_ref()).collect();
        assert_eq!(aliases, vec!["S", "__output_meta", "INSERTED", "DELETED"]);
    }

    #[test]
    fn validate_output_target_alias_rejects_target_with_4104_and_allows_source() {
        let bad = vec![OutputColumn {
            source: OutputSource::Expr,
            column: "Name".to_string(),
            expr: Some(Expr::QualifiedIdentifier(vec![
                "T".to_string(),
                "Name".to_string(),
            ])),
            alias: None,
            is_wildcard: false,
        }];
        let err = validate_output_target_alias(&bad, "t").unwrap_err();
        assert_eq!(err.number(), 4104);

        let good = vec![OutputColumn {
            source: OutputSource::Expr,
            column: "Seq".to_string(),
            expr: Some(Expr::QualifiedIdentifier(vec![
                "S".to_string(),
                "Seq".to_string(),
            ])),
            alias: None,
            is_wildcard: false,
        }];
        assert!(validate_output_target_alias(&good, "T").is_ok());
    }
}

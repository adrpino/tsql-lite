use std::collections::HashSet;

use crate::error::DbError;

use super::super::context::ExecutionContext;
use crate::executor::model::JoinedRow;
use crate::storage::StoredRow;

pub(crate) fn rowcount_limit(ctx: &ExecutionContext<'_>) -> Option<usize> {
    if ctx.options.rowcount == 0 {
        None
    } else {
        Some(ctx.options.rowcount as usize)
    }
}

fn find_target_row_index(
    joined_row: &JoinedRow,
    table_id: u32,
    target_alias: &str,
) -> Option<usize> {
    joined_row
        .iter()
        .position(|ct| ct.table.id == table_id && ct.alias.eq_ignore_ascii_case(target_alias))
        .or_else(|| joined_row.iter().position(|ct| ct.table.id == table_id))
}

pub(crate) fn find_target_row<'a>(
    joined_row: &'a JoinedRow,
    table_id: u32,
    target_alias: &str,
) -> Result<&'a crate::executor::model::ContextTable, DbError> {
    find_target_row_index(joined_row, table_id, target_alias)
        .and_then(|idx| joined_row.get(idx))
        .ok_or_else(|| DbError::Execution("target table not found in join context".into()))
}

/// Returns all joined `FROM` / `JOIN` table bindings except the mutation target
/// itself so `UPDATE ... OUTPUT` and `DELETE ... OUTPUT` can resolve joined
/// source aliases (tables, TVPs, `#temp`, CTEs, self-joins) while leaving the
/// target alias unbound (matching SQL Server Msg 4104).
pub(crate) fn extract_output_source_context(
    joined_row: &JoinedRow,
    table_id: u32,
    target_alias: &str,
) -> JoinedRow {
    let target_idx = find_target_row_index(joined_row, table_id, target_alias);
    joined_row
        .iter()
        .enumerate()
        .filter(|(idx, _)| Some(*idx) != target_idx)
        .map(|(_, ct)| ct.clone())
        .collect()
}

pub(crate) fn dedupe_row_index(indices: &mut HashSet<usize>, idx: usize) -> bool {
    if indices.contains(&idx) {
        false
    } else {
        indices.insert(idx);
        true
    }
}

pub(crate) fn visit_target_rows<F>(
    joined_rows: Vec<JoinedRow>,
    table_id: u32,
    target_alias: &str,
    rowcount_limit: Option<usize>,
    visited_indices: &mut HashSet<usize>,
    mut visitor: F,
) -> Result<usize, DbError>
where
    F: FnMut(&StoredRow, usize, &JoinedRow) -> Result<(), DbError>,
{
    let mut processed = 0usize;

    for joined_row in joined_rows {
        if let Some(limit) = rowcount_limit {
            if processed >= limit {
                break;
            }
        }

        let target_ctx = find_target_row(&joined_row, table_id, target_alias)?;

        if let (Some(stored_row), Some(idx)) = (&target_ctx.row, target_ctx.storage_index) {
            if dedupe_row_index(visited_indices, idx) {
                visitor(stored_row, idx, &joined_row)?;
                processed += 1;
            }
        }
    }

    Ok(processed)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::catalog::{ColumnDef, TableDef};
    use crate::executor::model::ContextTable;
    use crate::storage::StoredRow;
    use crate::types::{DataType, Value};

    use super::extract_output_source_context;

    fn make_ctx_table(id: u32, name: &str, alias: &str, val: i32) -> ContextTable {
        ContextTable {
            table: Arc::new(TableDef {
                id,
                schema_id: 1,
                schema_name: "dbo".to_string(),
                name: name.to_string(),
                columns: vec![ColumnDef {
                    id: 1,
                    name: "Id".to_string(),
                    data_type: DataType::Int,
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
                }],
                check_constraints: vec![],
                foreign_keys: vec![],
                unique_constraints: vec![],
            }),
            alias: Arc::from(alias),
            row: Some(Arc::new(StoredRow {
                values: vec![Value::Int(val)],
                deleted: false,
            })),
            storage_index: Some(0),
            source_aliases: vec![],
        }
    }

    #[test]
    fn extract_output_source_context_excludes_target_and_keeps_joined_sources() {
        let joined = vec![
            make_ctx_table(1, "Items", "T", 1),
            make_ctx_table(2, "__tablevar_Updates", "S", 10),
            make_ctx_table(3, "Meta", "M", 99),
        ];
        let sources = extract_output_source_context(&joined, 1, "T");
        let aliases: Vec<&str> = sources.iter().map(|ct| ct.alias.as_ref()).collect();
        assert_eq!(aliases, vec!["S", "M"]);
    }

    #[test]
    fn extract_output_source_context_preserves_self_join_peer_alias() {
        let joined = vec![
            make_ctx_table(1, "Items", "T", 1),
            make_ctx_table(1, "Items", "Peer", 2),
        ];
        let sources = extract_output_source_context(&joined, 1, "t");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].alias.as_ref(), "Peer");
    }
}

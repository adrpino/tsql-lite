use crate::error::DbError;
use crate::types::Value;

use super::schema::SchemaExecutor;

pub(crate) fn rebuild_index_for_table(
    executor: &mut SchemaExecutor<'_>,
    index_def_id: u32,
    table_id: u32,
) {
    let rows = match executor.storage.get_rows(table_id) {
        Ok(rows) => rows,
        Err(_) => return,
    };
    let row_refs: Vec<(usize, &[Value])> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| !r.deleted)
        .map(|(i, r)| (i, r.values.as_slice()))
        .collect();

    if let Some(index_storage) = executor.storage.as_index_storage_mut() {
        let index_def = executor
            .catalog
            .get_indexes()
            .iter()
            .find(|idx| idx.id == index_def_id)
            .cloned();

        if let Some(index_def) = index_def {
            let col_positions: Vec<u32> = executor
                .catalog
                .get_tables()
                .iter()
                .find(|t| t.id == table_id)
                .map(|tbl| {
                    index_def
                        .column_ids
                        .iter()
                        .filter_map(|&cid| {
                            tbl.columns
                                .iter()
                                .position(|c| c.id == cid)
                                .map(|p| p as u32)
                        })
                        .collect()
                })
                .unwrap_or_else(|| index_def.column_ids.clone());
            index_storage.register_index(
                table_id,
                index_def_id,
                col_positions,
                index_def.is_unique,
                index_def.is_clustered,
            );

            if let Some(idx) = index_storage.get_index_mut(table_id, index_def_id) {
                let _ = idx.rebuild_from_rows(row_refs.as_slice());
            }
        }
    }
}

pub(crate) fn add_column_value_to_table(
    executor: &mut SchemaExecutor<'_>,
    table_id: u32,
    value: Value,
) -> Result<(), DbError> {
    let _ = executor.storage.append_column_value(table_id, value);
    Ok(())
}

pub(crate) fn drop_column_from_table(
    executor: &mut SchemaExecutor<'_>,
    table_id: u32,
    col_idx: usize,
) -> Result<(), DbError> {
    let _ = executor.storage.remove_column_at(table_id, col_idx);
    Ok(())
}

use crate::catalog::TableDef;
use crate::storage::StoredRow;
use std::collections::HashMap;
use std::sync::Arc;

use super::string_norm::normalize_identifier;

#[derive(Debug, Clone)]
pub struct CteBaseTarget {
    pub table_def: TableDef,
    pub row_indices: Vec<Option<usize>>,
}

#[derive(Debug, Clone)]
pub struct CteTable {
    pub table_def: TableDef,
    pub rows: Vec<StoredRow>,
    pub base_targets: Vec<CteBaseTarget>,
}

#[derive(Debug, Clone, Default)]
pub struct CteStorage {
    pub tables: HashMap<String, Arc<CteTable>>,
}

impl CteStorage {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, name: &str, table_def: TableDef, rows: Vec<StoredRow>) {
        self.insert_with_base(name, table_def, rows, Vec::new());
    }

    pub fn insert_with_base(
        &mut self,
        name: &str,
        table_def: TableDef,
        rows: Vec<StoredRow>,
        base_targets: Vec<CteBaseTarget>,
    ) {
        self.tables.insert(
            normalize_identifier(name),
            Arc::new(CteTable {
                table_def,
                rows,
                base_targets,
            }),
        );
    }

    pub fn get(&self, name: &str) -> Option<&CteTable> {
        self.tables
            .get(&normalize_identifier(name))
            .map(Arc::as_ref)
    }
}

pub fn resolve_cte_table<'a>(
    ctes: &'a CteStorage,
    schema: &str,
    name: &str,
) -> Option<&'a CteTable> {
    if schema != "dbo" {
        return None;
    }
    ctes.get(name)
}

pub fn cte_to_context_rows(cte: &CteTable, alias: &str) -> Vec<crate::executor::model::JoinedRow> {
    let table_arc = std::sync::Arc::new(cte.table_def.clone());
    let alias_arc: std::sync::Arc<str> = std::sync::Arc::from(alias);
    cte.rows
        .iter()
        .enumerate()
        .filter(|(_, r)| !r.deleted)
        .map(|(i, row)| {
            vec![crate::executor::model::ContextTable {
                table: std::sync::Arc::clone(&table_arc),
                alias: std::sync::Arc::clone(&alias_arc),
                row: Some(std::sync::Arc::new(row.clone())),
                storage_index: Some(i),
                source_aliases: Vec::new(),
            }]
        })
        .collect()
}

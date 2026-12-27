use crate::catalog::TableDef;
use crate::storage::StoredRow;
use crate::types::Value;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct Group {
    pub key: Vec<Value>,
    pub rows: Vec<JoinedRow>,
}

pub(crate) type SharedVirtualRows = Arc<Vec<Arc<StoredRow>>>;

pub(crate) fn wrap_virtual_rows(rows: Vec<StoredRow>) -> SharedVirtualRows {
    Arc::new(rows.into_iter().map(Arc::new).collect())
}

#[derive(Debug, Clone)]
pub(crate) struct BoundTable {
    pub(crate) table: Arc<TableDef>,
    pub(crate) alias: Arc<str>,
    pub(crate) virtual_rows: Option<SharedVirtualRows>,
}

#[derive(Debug, Clone)]
pub struct ContextTable {
    pub table: Arc<TableDef>,
    pub alias: Arc<str>,
    pub row: Option<Arc<StoredRow>>,
    pub storage_index: Option<usize>,
    pub source_aliases: Vec<String>,
}

impl ContextTable {
    /// Returns true if `name` matches this binding's exposed alias (or unaliased table name).
    #[inline]
    pub fn matches_alias(&self, name: &str) -> bool {
        self.alias.eq_ignore_ascii_case(name)
    }

    /// Returns true if `name` matches this binding's exposed alias or any preserved source alias
    /// (e.g. from `UNPIVOT`). An explicit alias hides `self.table.name`, so `self.table.name` is
    /// intentionally not consulted here.
    #[inline]
    pub fn matches_qualifier(&self, name: &str) -> bool {
        self.alias.eq_ignore_ascii_case(name)
            || (!self.source_aliases.is_empty()
                && self
                    .source_aliases
                    .iter()
                    .any(|a| a.eq_ignore_ascii_case(name)))
    }

    pub fn null_row(&self) -> Self {
        Self {
            table: Arc::clone(&self.table),
            alias: Arc::clone(&self.alias),
            row: None,
            storage_index: None,
            source_aliases: self.source_aliases.clone(),
        }
    }
}

pub type JoinedRow = Vec<ContextTable>;

pub(crate) fn single_row_context_arc(
    table: Arc<TableDef>,
    alias: Arc<str>,
    row: StoredRow,
) -> JoinedRow {
    vec![ContextTable {
        table,
        alias,
        row: Some(Arc::new(row)),
        storage_index: None,
        source_aliases: Vec::new(),
    }]
}

pub(crate) fn single_row_context(table: &TableDef, row: StoredRow) -> JoinedRow {
    let alias: Arc<str> = Arc::from(table.name.as_str());
    single_row_context_arc(Arc::new(table.clone()), alias, row)
}

#[derive(Debug, Clone)]
pub struct Cursor {
    pub query: Option<crate::ast::SelectStmt>,
    pub query_result: super::result::QueryResult,
    pub current_row: i64,
}

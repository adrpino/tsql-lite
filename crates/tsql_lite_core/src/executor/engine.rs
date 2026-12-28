use crate::ast;
use crate::error::DbError;

#[cfg(feature = "checkpoint")]
pub use super::database::CheckpointManager;
pub use super::database::{
    Database, DatabaseInner, Engine, EngineInner, SqlAnalyzer, StatementExecutor,
};
pub use super::locks::SessionId;
pub use super::projection::deduplicate_projected_rows;
pub use super::result::QueryResult;
pub use super::session::SessionManager;

pub(crate) fn execute_set_op(
    left: QueryResult,
    right: QueryResult,
    op: ast::SetOpKind,
) -> Result<QueryResult, DbError> {
    if left.columns.len() != right.columns.len() {
        return Err(DbError::Custom {
            class: 16,
            number: 205,
            message: "All queries combined using a UNION, INTERSECT or EXCEPT operator must have an equal number of expressions in their target lists.".into(),
        });
    }

    let rows = match op {
        ast::SetOpKind::Union => {
            let mut rows = left.rows;
            rows.extend(right.rows);
            deduplicate_projected_rows(rows)
        }
        ast::SetOpKind::UnionAll => {
            let mut rows = left.rows;
            rows.extend(right.rows);
            rows
        }
        ast::SetOpKind::Intersect => {
            let left_set: std::collections::HashSet<Vec<super::value_ops::SqlHashKey>> = left
                .rows
                .iter()
                .map(|r| r.iter().map(super::value_ops::SqlHashKey::from_value).collect())
                .collect();
            let mut emitted: std::collections::HashSet<Vec<super::value_ops::SqlHashKey>> =
                std::collections::HashSet::new();
            right
                .rows
                .into_iter()
                .filter(|r| {
                    let key: Vec<super::value_ops::SqlHashKey> =
                        r.iter().map(super::value_ops::SqlHashKey::from_value).collect();
                    left_set.contains(&key) && emitted.insert(key)
                })
                .collect()
        }
        ast::SetOpKind::Except => {
            let right_set: std::collections::HashSet<Vec<super::value_ops::SqlHashKey>> = right
                .rows
                .iter()
                .map(|r| r.iter().map(super::value_ops::SqlHashKey::from_value).collect())
                .collect();
            let mut emitted: std::collections::HashSet<Vec<super::value_ops::SqlHashKey>> =
                std::collections::HashSet::new();
            left.rows
                .into_iter()
                .filter(|r| {
                    let key: Vec<super::value_ops::SqlHashKey> =
                        r.iter().map(super::value_ops::SqlHashKey::from_value).collect();
                    !right_set.contains(&key) && emitted.insert(key)
                })
                .collect()
        }
    };

    let column_nullabilities = left.column_nullabilities.clone();
    Ok(QueryResult {
        columns: left.columns,
        column_types: left.column_types,
        column_nullabilities,
        rows,
        ..Default::default()
    })
}

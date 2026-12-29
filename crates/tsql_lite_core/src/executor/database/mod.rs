pub(crate) mod analyzer;
pub(crate) mod cursor_rpc;
pub(crate) mod dispatch;
pub(crate) mod dispatch_helpers;
pub(crate) mod dispatch_paths;
pub(crate) mod engine;
pub(crate) mod execution;
pub(crate) mod execution_support;
pub(crate) mod persistence;

use crate::ast::{IsolationLevel, Statement};
use crate::catalog::CatalogImpl;
use crate::error::DbError;
use crate::storage::InMemoryStorage;
#[cfg(feature = "checkpoint")]
use serde::de::DeserializeOwned;
#[cfg(feature = "checkpoint")]
use serde::Serialize;

use super::result::QueryResult;
use super::session::SharedState;
use super::tooling::{ExecutionTrace, ExplainPlan, SessionOptions};
use crate::executor::locks::SessionId;
use std::sync::Arc;

#[cfg(feature = "checkpoint")]
pub trait CheckpointManager {
    fn export_checkpoint(&self) -> Result<String, DbError>;
    fn import_checkpoint(&self, payload: &str) -> Result<(), DbError>;
}

pub struct CursorFetchResult {
    pub handle: i32,
    pub rows: Vec<Vec<crate::types::Value>>,
    pub columns: Vec<String>,
    pub column_types: Vec<crate::types::DataType>,
    pub column_nullabilities: Vec<bool>,
    pub fetch_status: i32,
}

pub trait StatementExecutor {
    fn execute_session(
        &self,
        session_id: SessionId,
        stmt: Statement,
    ) -> Result<Option<QueryResult>, DbError>;
    fn execute_session_ref(
        &self,
        session_id: SessionId,
        stmt: &Statement,
    ) -> Result<Option<QueryResult>, DbError> {
        self.execute_session(session_id, stmt.clone())
    }
    fn execute_session_batch(
        &self,
        session_id: SessionId,
        stmts: Vec<Statement>,
    ) -> Result<Option<QueryResult>, DbError>;
    fn execute_session_batch_ref(
        &self,
        session_id: SessionId,
        stmts: &[Statement],
    ) -> Result<Option<QueryResult>, DbError> {
        self.execute_session_batch(session_id, stmts.to_vec())
    }
    fn execute_session_batch_sql(
        &self,
        session_id: SessionId,
        sql: &str,
    ) -> Result<Option<QueryResult>, DbError>;
    fn execute_session_batch_sql_multi(
        &self,
        session_id: SessionId,
        sql: &str,
    ) -> Result<Vec<Option<QueryResult>>, DbError>;
    fn execute_session_batch_sql_multi_detailed(
        &self,
        session_id: SessionId,
        sql: &str,
    ) -> Result<Vec<super::result::BatchResultItem>, DbError> {
        let items = self.execute_session_batch_sql_multi(session_id, sql)?;
        Ok(items
            .into_iter()
            .map(|result| super::result::BatchResultItem {
                result,
                rows_affected: None,
                suppress_rowcount: false,
            })
            .collect())
    }
    fn set_session_metadata(
        &self,
        session_id: SessionId,
        user: Option<String>,
        app_name: Option<String>,
        host_name: Option<String>,
        database: Option<String>,
    ) -> Result<(), DbError>;
    fn set_session_database(&self, session_id: SessionId, database: String) -> Result<(), DbError>;

    /// RPC cursor operations
    fn cursor_rpc_open(
        &self,
        session_id: SessionId,
        sql: &str,
        scroll_opt: i32,
    ) -> Result<(i32, QueryResult), DbError>;
    fn cursor_rpc_fetch(
        &self,
        session_id: SessionId,
        handle: i32,
        fetch_type: i32,
        row_num: i32,
        n_rows: i32,
    ) -> Result<CursorFetchResult, DbError>;
    fn cursor_rpc_close(&self, session_id: SessionId, handle: i32) -> Result<(), DbError>;
    fn cursor_rpc_deallocate(&self, session_id: SessionId, handle: i32) -> Result<(), DbError>;
    fn set_bulk_load_active(
        &self,
        session_id: SessionId,
        active: bool,
        table: crate::ast::ObjectName,
        columns: Vec<crate::ast::statements::ddl::ColumnSpec>,
        received_metadata: bool,
    ) -> Result<(), DbError>;
    fn get_bulk_load_state(
        &self,
        session_id: SessionId,
    ) -> (
        bool,
        Option<crate::ast::ObjectName>,
        Option<Vec<crate::ast::statements::ddl::ColumnSpec>>,
        bool,
    );
}

pub trait SqlAnalyzer {
    fn explain_sql(&self, sql: &str) -> Result<ExplainPlan, DbError>;
    fn trace_execute_session_sql(
        &self,
        session_id: SessionId,
        sql: &str,
    ) -> Result<ExecutionTrace, DbError>;
    fn session_isolation_level(&self, session_id: SessionId) -> Result<IsolationLevel, DbError>;
    fn transaction_is_active(&self, session_id: SessionId) -> Result<bool, DbError>;
    fn session_options(&self, session_id: SessionId) -> Result<SessionOptions, DbError>;
}

pub trait RandomSeed {
    fn set_session_seed(&self, session_id: SessionId, seed: u64) -> Result<(), DbError>;
}

#[cfg(feature = "checkpoint")]
pub trait EngineCatalog:
    crate::catalog::Catalog + Serialize + DeserializeOwned + Clone + 'static + Default
{
}

#[cfg(feature = "checkpoint")]
impl<T> EngineCatalog for T where
    T: crate::catalog::Catalog + Serialize + DeserializeOwned + Clone + 'static + Default
{
}

#[cfg(not(feature = "checkpoint"))]
pub trait EngineCatalog: crate::catalog::Catalog + Clone + 'static + Default {}

#[cfg(not(feature = "checkpoint"))]
impl<T> EngineCatalog for T where T: crate::catalog::Catalog + Clone + 'static + Default {}

#[cfg(feature = "checkpoint")]
pub trait EngineStorage:
    crate::storage::Storage
    + crate::storage::CheckpointableStorage
    + Serialize
    + DeserializeOwned
    + Clone
    + 'static
    + Default
{
}

#[cfg(feature = "checkpoint")]
impl<T> EngineStorage for T where
    T: crate::storage::Storage
        + crate::storage::CheckpointableStorage
        + Serialize
        + DeserializeOwned
        + Clone
        + 'static
        + Default
{
}

#[cfg(not(feature = "checkpoint"))]
pub trait EngineStorage:
    crate::storage::Storage + crate::storage::CheckpointableStorage + Clone + 'static + Default
{
}

#[cfg(not(feature = "checkpoint"))]
impl<T> EngineStorage for T where
    T: crate::storage::Storage + crate::storage::CheckpointableStorage + Clone + 'static + Default
{
}

pub struct StatementExecutorService<C, S> {
    pub(crate) state: Arc<SharedState<C, S>>,
}

#[cfg(feature = "checkpoint")]
pub struct CheckpointManagerService<C, S> {
    pub(crate) state: Arc<SharedState<C, S>>,
}

pub struct SqlAnalyzerService<C, S> {
    pub(crate) state: Arc<SharedState<C, S>>,
}

pub struct SessionManagerService<C, S> {
    pub(crate) state: Arc<SharedState<C, S>>,
}

pub use engine::EngineInner;
pub use persistence::DatabaseInner;

/// Opaque wrapper around `DatabaseInner` with in-memory storage.
/// Hides the concrete storage backend from public API consumers.
#[derive(Clone)]
pub struct Database(pub(crate) DatabaseInner<CatalogImpl, InMemoryStorage>);

impl std::ops::Deref for Database {
    type Target = DatabaseInner<CatalogImpl, InMemoryStorage>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl std::ops::DerefMut for Database {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
impl Database {
    pub fn new() -> Self {
        Self(DatabaseInner::new())
    }
    pub fn with_version(version: crate::version::SqlServerVersion) -> Self {
        Self(DatabaseInner::with_version(version))
    }
    #[cfg(feature = "checkpoint")]
    pub fn from_checkpoint(payload: &str) -> Result<Self, DbError> {
        DatabaseInner::from_checkpoint(payload).map(Self)
    }
}
impl Default for Database {
    fn default() -> Self {
        Self::new()
    }
}

/// Opaque wrapper around `DatabaseInner` with persistent (redb) storage.
#[cfg(feature = "persistence")]
pub struct PersistentDatabase(pub(crate) DatabaseInner<CatalogImpl, crate::storage::RedbStorage>);

#[cfg(feature = "persistence")]
impl std::ops::Deref for PersistentDatabase {
    type Target = DatabaseInner<CatalogImpl, crate::storage::RedbStorage>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
#[cfg(feature = "persistence")]
impl std::ops::DerefMut for PersistentDatabase {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
#[cfg(feature = "persistence")]
impl PersistentDatabase {
    pub fn new_persistent(path: &std::path::Path) -> Result<Self, DbError> {
        DatabaseInner::new_persistent(path).map(Self)
    }
    pub fn new_persistent_with_version(
        path: &std::path::Path,
        version: crate::version::SqlServerVersion,
    ) -> Result<Self, DbError> {
        DatabaseInner::new_persistent_with_version(path, version).map(Self)
    }
}

/// Opaque wrapper around `EngineInner` with in-memory storage.
pub struct Engine(pub(crate) EngineInner<CatalogImpl, InMemoryStorage>);

impl std::ops::Deref for Engine {
    type Target = EngineInner<CatalogImpl, InMemoryStorage>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl std::ops::DerefMut for Engine {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
impl Engine {
    pub fn new() -> Self {
        Self(EngineInner::new())
    }

    pub fn with_version(version: crate::version::SqlServerVersion) -> Self {
        Self(EngineInner::with_version(version))
    }

    pub fn sql_version(&self) -> crate::version::SqlServerVersion {
        self.0.sql_version()
    }

    #[cfg(feature = "checkpoint")]
    pub fn from_checkpoint(payload: &str) -> Result<Self, DbError> {
        Ok(Self(EngineInner::from_checkpoint(payload)?))
    }

    pub fn fork_isolated(&self) -> Self {
        Self(self.0.fork_isolated())
    }
}
impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

/// Opaque wrapper around `EngineInner` with persistent (redb) storage.
#[cfg(feature = "persistence")]
pub struct PersistentEngine(pub(crate) EngineInner<CatalogImpl, crate::storage::RedbStorage>);

#[cfg(feature = "persistence")]
impl std::ops::Deref for PersistentEngine {
    type Target = EngineInner<CatalogImpl, crate::storage::RedbStorage>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
#[cfg(feature = "persistence")]
impl std::ops::DerefMut for PersistentEngine {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

// Delegate public traits for opaque Database wrapper so callers can use
// `SessionManager::method(&db, …)` etc. without knowing the inner type.
macro_rules! delegate_db_traits {
    ($wrapper:ty) => {
        impl super::session::SessionManager for $wrapper {
            fn create_session(&self) -> SessionId {
                self.0.create_session()
            }
            fn reset_session(&self, sid: SessionId) -> Result<(), DbError> {
                self.0.reset_session(sid)
            }
            fn close_session(&self, sid: SessionId) -> Result<(), DbError> {
                self.0.close_session(sid)
            }
            fn set_session_journal(
                &self,
                sid: SessionId,
                j: Box<dyn super::journal::Journal>,
            ) -> Result<(), DbError> {
                self.0.set_session_journal(sid, j)
            }
            fn session_cancel_flag(
                &self,
                sid: SessionId,
            ) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
                self.0.session_cancel_flag(sid)
            }
            fn take_print_output(&self, sid: SessionId) -> Vec<String> {
                self.0.take_print_output(sid)
            }
        }
        impl StatementExecutor for $wrapper {
            fn execute_session(
                &self,
                sid: SessionId,
                stmt: Statement,
            ) -> Result<Option<QueryResult>, DbError> {
                self.0.execute_session(sid, stmt)
            }
            fn execute_session_batch(
                &self,
                sid: SessionId,
                stmts: Vec<Statement>,
            ) -> Result<Option<QueryResult>, DbError> {
                self.0.execute_session_batch(sid, stmts)
            }
            fn execute_session_batch_sql(
                &self,
                sid: SessionId,
                sql: &str,
            ) -> Result<Option<QueryResult>, DbError> {
                self.0.execute_session_batch_sql(sid, sql)
            }
            fn execute_session_batch_sql_multi(
                &self,
                sid: SessionId,
                sql: &str,
            ) -> Result<Vec<Option<QueryResult>>, DbError> {
                self.0.execute_session_batch_sql_multi(sid, sql)
            }
            fn execute_session_batch_sql_multi_detailed(
                &self,
                sid: SessionId,
                sql: &str,
            ) -> Result<Vec<super::result::BatchResultItem>, DbError> {
                self.0.execute_session_batch_sql_multi_detailed(sid, sql)
            }
            fn set_session_metadata(
                &self,
                sid: SessionId,
                user: Option<String>,
                app: Option<String>,
                host: Option<String>,
                database: Option<String>,
            ) -> Result<(), DbError> {
                self.0.set_session_metadata(sid, user, app, host, database)
            }
            fn set_session_database(
                &self,
                sid: SessionId,
                database: String,
            ) -> Result<(), DbError> {
                self.0.set_session_database(sid, database)
            }
            fn cursor_rpc_open(
                &self,
                sid: SessionId,
                sql: &str,
                scroll_opt: i32,
            ) -> Result<(i32, QueryResult), DbError> {
                self.0.cursor_rpc_open(sid, sql, scroll_opt)
            }
            fn cursor_rpc_fetch(
                &self,
                sid: SessionId,
                handle: i32,
                fetch_type: i32,
                row_num: i32,
                n_rows: i32,
            ) -> Result<CursorFetchResult, DbError> {
                self.0
                    .cursor_rpc_fetch(sid, handle, fetch_type, row_num, n_rows)
            }
            fn cursor_rpc_close(&self, sid: SessionId, handle: i32) -> Result<(), DbError> {
                self.0.cursor_rpc_close(sid, handle)
            }
            fn cursor_rpc_deallocate(&self, sid: SessionId, handle: i32) -> Result<(), DbError> {
                self.0.cursor_rpc_deallocate(sid, handle)
            }
            fn set_bulk_load_active(
                &self,
                session_id: SessionId,
                active: bool,
                table: crate::ast::ObjectName,
                columns: Vec<crate::ast::statements::ddl::ColumnSpec>,
                received_metadata: bool,
            ) -> Result<(), DbError> {
                self.0
                    .set_bulk_load_active(session_id, active, table, columns, received_metadata)
            }
            fn get_bulk_load_state(
                &self,
                session_id: SessionId,
            ) -> (
                bool,
                Option<crate::ast::ObjectName>,
                Option<Vec<crate::ast::statements::ddl::ColumnSpec>>,
                bool,
            ) {
                self.0.get_bulk_load_state(session_id)
            }
        }
        impl SqlAnalyzer for $wrapper {
            fn explain_sql(&self, sql: &str) -> Result<ExplainPlan, DbError> {
                self.0.explain_sql(sql)
            }
            fn trace_execute_session_sql(
                &self,
                sid: SessionId,
                sql: &str,
            ) -> Result<ExecutionTrace, DbError> {
                self.0.trace_execute_session_sql(sid, sql)
            }
            fn session_isolation_level(&self, sid: SessionId) -> Result<IsolationLevel, DbError> {
                self.0.session_isolation_level(sid)
            }
            fn transaction_is_active(&self, sid: SessionId) -> Result<bool, DbError> {
                self.0.transaction_is_active(sid)
            }
            fn session_options(&self, sid: SessionId) -> Result<SessionOptions, DbError> {
                self.0.session_options(sid)
            }
        }
        #[cfg(feature = "checkpoint")]
        impl CheckpointManager for $wrapper {
            fn export_checkpoint(&self) -> Result<String, DbError> {
                self.0.export_checkpoint()
            }
            fn import_checkpoint(&self, payload: &str) -> Result<(), DbError> {
                self.0.import_checkpoint(payload)
            }
        }
        impl RandomSeed for $wrapper {
            fn set_session_seed(&self, sid: SessionId, seed: u64) -> Result<(), DbError> {
                self.0.set_session_seed(sid, seed)
            }
        }
    };
}

delegate_db_traits!(Database);
#[cfg(feature = "persistence")]
delegate_db_traits!(PersistentDatabase);

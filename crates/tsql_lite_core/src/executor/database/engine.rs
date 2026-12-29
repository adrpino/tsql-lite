use crate::ast::{IsolationLevel, Statement};
use crate::catalog::CatalogImpl;
use crate::error::DbError;
use crate::parser::parse_sql_with_quoted_ident;
use crate::storage::InMemoryStorage;

use super::super::durability::DurabilitySink;
use super::super::journal::Journal;
use super::super::locks::SessionId;
use super::super::result::QueryResult;
use super::super::session::SessionManager;
use super::super::tooling::{ExecutionTrace, ExplainPlan, SessionOptions};
use super::persistence::DatabaseInner;
#[cfg(feature = "checkpoint")]
use super::CheckpointManager;
use super::{EngineCatalog, EngineStorage, SqlAnalyzer, StatementExecutor};

pub struct EngineInner<C, S>
where
    C: EngineCatalog,
    S: EngineStorage,
{
    db: DatabaseInner<C, S>,
    pub(crate) default_session: SessionId,
}

impl<C, S> std::fmt::Debug for EngineInner<C, S>
where
    C: EngineCatalog,
    S: EngineStorage,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("default_session", &self.default_session)
            .finish()
    }
}

impl Default for EngineInner<CatalogImpl, InMemoryStorage> {
    fn default() -> Self {
        Self::new()
    }
}

impl EngineInner<CatalogImpl, InMemoryStorage> {
    pub fn new() -> Self {
        Self::with_version(crate::version::SqlServerVersion::default())
    }

    pub fn with_version(version: crate::version::SqlServerVersion) -> Self {
        let db = DatabaseInner::with_version(version);
        let default_session = db.session_manager().create_session();
        Self {
            db,
            default_session,
        }
    }

    pub fn sql_version(&self) -> crate::version::SqlServerVersion {
        self.db.sql_version()
    }

    #[cfg(feature = "checkpoint")]
    pub fn from_checkpoint(payload: &str) -> Result<Self, DbError> {
        let db = DatabaseInner::from_checkpoint(payload)?;
        let default_session = db.session_manager().create_session();
        Ok(Self {
            db,
            default_session,
        })
    }

    pub fn fork_isolated(&self) -> Self {
        let recursive_triggers = self
            .db
            .session_manager()
            .state
            .get_session(self.default_session)
            .map(|s| s.lock().options.recursive_triggers)
            .unwrap_or(true);
        let db = self.db.fork_isolated();
        let default_session = db.session_manager().create_session();
        if !recursive_triggers {
            if let Some(session) = db.session_manager().state.get_session(default_session) {
                session.lock().options.recursive_triggers = false;
            }
        }
        Self {
            db,
            default_session,
        }
    }

    pub fn set_recursive_triggers(&self, enabled: bool) {
        if let Some(session) = self
            .db
            .session_manager()
            .state
            .get_session(self.default_session)
        {
            session.lock().options.recursive_triggers = enabled;
        }
    }

    pub fn reset(&self) {
        self.db.reset();
    }

    pub fn new_with_durability(durability: Box<dyn DurabilitySink<CatalogImpl>>) -> Self {
        let db = DatabaseInner::new_with_durability(durability);
        let default_session = db.session_manager().create_session();
        Self {
            db,
            default_session,
        }
    }

    pub fn database(&self) -> DatabaseInner<CatalogImpl, InMemoryStorage> {
        self.db.clone()
    }

    pub fn execute(&self, stmt: Statement) -> Result<Option<QueryResult>, DbError> {
        self.db
            .executor()
            .execute_session(self.default_session, stmt)
    }

    pub fn execute_ref(&self, stmt: &Statement) -> Result<Option<QueryResult>, DbError> {
        self.db
            .executor()
            .execute_session_ref(self.default_session, stmt)
    }

    pub fn execute_batch_ref(&self, stmts: &[Statement]) -> Result<Option<QueryResult>, DbError> {
        self.db
            .executor()
            .execute_session_batch_ref(self.default_session, stmts)
    }

    pub fn exec(&self, sql: &str) -> Result<(), DbError> {
        let quoted_ident = self.session_options().quoted_identifier;
        let stmt = parse_sql_with_quoted_ident(sql, quoted_ident)?;
        let res = self
            .db
            .executor()
            .execute_session(self.default_session, stmt)?;
        if res.is_some() {
            return Err(DbError::Execution(
                "exec() received a query statement; use query()".into(),
            ));
        }
        Ok(())
    }

    pub fn query(&self, sql: &str) -> Result<QueryResult, DbError> {
        let quoted_ident = self.session_options().quoted_identifier;
        let stmt = parse_sql_with_quoted_ident(sql, quoted_ident)?;
        let res = self
            .db
            .executor()
            .execute_session(self.default_session, stmt)?;
        res.ok_or_else(|| DbError::Execution("query() expected a result set".into()))
    }

    pub fn execute_batch(&self, stmts: Vec<Statement>) -> Result<Option<QueryResult>, DbError> {
        self.db
            .executor()
            .execute_session_batch(self.default_session, stmts)
    }

    pub fn execute_batch_all_results(
        &self,
        stmts: Vec<Statement>,
    ) -> Result<Vec<QueryResult>, DbError> {
        self.db
            .execute_session_batch_all_results(self.default_session, stmts)
    }

    pub fn execute_batch_all_results_in_insert_exec(
        &self,
        stmts: Vec<Statement>,
    ) -> Result<Vec<QueryResult>, DbError> {
        self.db
            .execute_session_batch_all_results_in_insert_exec(self.default_session, stmts)
    }

    /// Pushes a host-managed local `#temp` table scope frame (matching SQL Server
    /// child stored-procedure `#temp` lifetime/shadowing semantics for host-inlined
    /// procedures).
    pub fn push_temp_table_scope(&self) {
        self.db.push_session_temp_table_scope(self.default_session);
    }

    /// Pops the innermost host-managed `#temp` table scope frame, dropping all
    /// `#temp` tables created inside it and restoring any shadowed outer `#temp`
    /// tables.
    pub fn pop_temp_table_scope(&self) {
        self.db.pop_session_temp_table_scope(self.default_session);
    }

    pub fn execute_session_batch_sql(
        &self,
        session_id: SessionId,
        sql: &str,
    ) -> Result<Option<QueryResult>, DbError> {
        self.db
            .executor()
            .execute_session_batch_sql(session_id, sql)
    }

    pub fn execute_on_session(
        &self,
        session_id: SessionId,
        stmts: Vec<Statement>,
    ) -> Result<Option<QueryResult>, DbError> {
        self.db.executor().execute_session_batch(session_id, stmts)
    }

    pub fn execute_on_session_all_results(
        &self,
        session_id: SessionId,
        stmts: Vec<Statement>,
    ) -> Result<Vec<QueryResult>, DbError> {
        self.db.execute_session_batch_all_results(session_id, stmts)
    }

    pub fn set_journal(&self, journal: Box<dyn Journal>) {
        let _ = self
            .db
            .session_manager()
            .set_session_journal(self.default_session, journal);
    }

    pub fn set_durability_sink(&self, durability: Box<dyn DurabilitySink<CatalogImpl>>) {
        self.db.set_durability_sink(durability);
    }

    #[cfg(feature = "checkpoint")]
    pub fn export_checkpoint(&self) -> Result<String, DbError> {
        self.db.checkpoint_manager().export_checkpoint()
    }

    #[cfg(feature = "checkpoint")]
    pub fn import_checkpoint(&self, payload: &str) -> Result<(), DbError> {
        self.db.checkpoint_manager().import_checkpoint(payload)
    }

    /// Export a database as a deterministic, SQL Server-compatible T-SQL script.
    pub fn export_database_to_tsql_script(&self, db_name: &str) -> Result<String, DbError> {
        self.db.export_database_to_tsql_script(db_name)
    }

    /// Export a database as a standard SQL Server `.bacpac` archive.
    pub fn export_database_to_bacpac(&self, db_name: &str) -> Result<Vec<u8>, DbError> {
        self.db.export_database_to_bacpac(db_name)
    }

    /// Export a database as a standalone Microsoft SQL Server 2022 MTF 1.0 `.bak` archive.
    #[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
    pub fn export_database_to_bak(&self, db_name: &str) -> Result<Vec<u8>, DbError> {
        self.db.export_database_to_bak(db_name)
    }

    /// Import a `.bacpac` archive into `target_db`.
    pub fn import_database_from_bacpac(
        &self,
        target_db: &str,
        bytes: &[u8],
    ) -> Result<(), DbError> {
        self.db.import_database_from_bacpac(target_db, bytes)
    }

    pub fn session_isolation_level(&self) -> IsolationLevel {
        self.db
            .analyzer()
            .session_isolation_level(self.default_session)
            .unwrap_or(IsolationLevel::ReadCommitted)
    }

    pub fn transaction_is_active(&self) -> bool {
        self.db
            .analyzer()
            .transaction_is_active(self.default_session)
            .unwrap_or(false)
    }

    pub fn session_options(&self) -> SessionOptions {
        self.db
            .analyzer()
            .session_options(self.default_session)
            .unwrap_or_default()
    }

    pub fn explain_sql(&self, sql: &str) -> Result<ExplainPlan, DbError> {
        self.db.analyzer().explain_sql(sql)
    }

    pub fn trace_execute_sql(&self, sql: &str) -> Result<ExecutionTrace, DbError> {
        self.db
            .analyzer()
            .trace_execute_session_sql(self.default_session, sql)
    }

    pub fn print_output(&self) -> Vec<String> {
        self.db.print_output(self.default_session)
    }

    pub fn take_print_output(&self) -> Vec<String> {
        self.db.take_print_output(self.default_session)
    }

    pub fn clear_print_output(&self) {
        self.db.clear_print_output(self.default_session);
    }
}

impl<C, S> EngineInner<C, S>
where
    C: EngineCatalog,
    S: EngineStorage,
{
    pub fn create_session(&self) -> SessionId {
        self.db.session_manager().create_session()
    }

    pub fn close_session(&self, session_id: SessionId) -> Result<(), DbError> {
        self.db.session_manager().close_session(session_id)
    }

    /// Creates a fast, fully isolated writable clone of `source_db` named `target_db`,
    /// duplicating all schemas, tables, rows, indexes, views, routines, triggers, sequences,
    /// and database options. Ideal for parallel per-test E2E database isolation.
    pub fn clone_database(&self, source_db: &str, target_db: &str) -> Result<(), DbError> {
        let sql = format!(
            "CREATE DATABASE [{}] AS CLONE OF [{}];",
            target_db.replace(']', "]]"),
            source_db.replace(']', "]]")
        );
        self.db
            .execute_session_batch_sql(self.default_session, &sql)?;
        Ok(())
    }

    /// Creates a read-only database snapshot of `source_db` named `target_db`.
    pub fn create_database_snapshot(&self, source_db: &str, target_db: &str) -> Result<(), DbError> {
        let sql = format!(
            "CREATE DATABASE [{}] AS SNAPSHOT OF [{}];",
            target_db.replace(']', "]]"),
            source_db.replace(']', "]]")
        );
        self.db
            .execute_session_batch_sql(self.default_session, &sql)?;
        Ok(())
    }
}

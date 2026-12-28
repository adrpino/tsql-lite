pub(crate) mod db_scope;
pub(crate) mod ddl;
pub(crate) mod dml;
pub(crate) mod procedural;

use super::clock::Clock;
use super::context::ExecutionContext;
use super::result::QueryResult;
use super::schema::SchemaExecutor;
use crate::ast::statements::StatementVisitor;
use crate::ast::{
    CursorStatement, DdlStatement, DmlStatement, DropTableStmt, ObjectName, ProceduralStatement,
    SessionStatement, Statement, TransactionStatement, WithCteStmt,
};
use crate::catalog::Catalog;
use crate::error::{DbError, StmtOutcome, StmtResult};
use crate::storage::Storage;

pub(crate) const DECL_ANY: u8 = 1;
pub(crate) const DECL_CUSTOM: u8 = 2;
pub(crate) const DECL_NESTED: u8 = 4;

/// Single-pass scan classifying DECLARE presence in `stmts` so callers skip
/// duplicate-declare validation, hoisting, and catalog `RwLock` acquisition
/// on batches without matching declarations.
#[inline]
pub(crate) fn scan_batch_declare_flags(stmts: &[Statement]) -> u8 {
    let mut flags = 0u8;
    for stmt in stmts {
        if let Statement::Procedural(proc_stmt) = stmt {
            match proc_stmt {
                ProceduralStatement::Declare(decl) => {
                    flags |= DECL_ANY;
                    if decl.custom_type.is_some() {
                        flags |= DECL_CUSTOM;
                    }
                }
                ProceduralStatement::DeclareTableVar(_) => {
                    flags |= DECL_ANY;
                }
                ProceduralStatement::If(if_stmt) => {
                    let sub = scan_batch_declare_flags(&if_stmt.then_body)
                        | if_stmt
                            .else_body
                            .as_deref()
                            .map_or(0, scan_batch_declare_flags);
                    if sub != 0 {
                        flags |= sub | DECL_NESTED;
                    }
                }
                ProceduralStatement::While(w) => {
                    let sub = scan_batch_declare_flags(&w.body);
                    if sub != 0 {
                        flags |= sub | DECL_NESTED;
                    }
                }
                ProceduralStatement::BeginEnd(body) => {
                    let sub = scan_batch_declare_flags(body);
                    if sub != 0 {
                        flags |= sub | DECL_NESTED;
                    }
                }
                ProceduralStatement::TryCatch(tc) => {
                    let sub = scan_batch_declare_flags(&tc.try_body)
                        | scan_batch_declare_flags(&tc.catch_body);
                    if sub != 0 {
                        flags |= sub | DECL_NESTED;
                    }
                }
                _ => {}
            }
        }
        if flags == (DECL_ANY | DECL_CUSTOM | DECL_NESTED) {
            break;
        }
    }
    flags
}

pub(crate) fn hoist_batch_declarations(
    stmts: &[Statement],
    catalog: &dyn Catalog,
    ctx: &mut ExecutionContext<'_>,
) {
    if scan_batch_declare_flags(stmts) & DECL_NESTED == 0 {
        return;
    }
    hoist_batch_declarations_inner(stmts, Some(catalog), ctx);
}

pub(crate) fn hoist_batch_declarations_opt(
    stmts: &[Statement],
    catalog: Option<&dyn Catalog>,
    ctx: &mut ExecutionContext<'_>,
) {
    hoist_batch_declarations_inner(stmts, catalog, ctx);
}

fn hoist_batch_declarations_inner(
    stmts: &[Statement],
    catalog: Option<&dyn Catalog>,
    ctx: &mut ExecutionContext<'_>,
) {
    for stmt in stmts {
        let Statement::Procedural(proc_stmt) = stmt else {
            continue;
        };
        match proc_stmt {
            ProceduralStatement::Declare(decl) => {
                if ctx.session.get_var(&decl.name).is_some() {
                    continue;
                }
                let ty = if let Some(ref custom_type) = decl.custom_type {
                    let Some(cat) = catalog else {
                        continue;
                    };
                    let Some(scalar_def) =
                        cat.find_scalar_type(custom_type.schema_or_dbo(), &custom_type.name)
                    else {
                        // Table types and unknown custom types are handled at execution time.
                        continue;
                    };
                    scalar_def.base_type.clone()
                } else if let Some(cat) = catalog {
                    crate::executor::type_mapping::resolve_data_type_spec(&decl.data_type, cat)
                } else {
                    crate::executor::type_mapping::data_type_spec_to_runtime(&decl.data_type)
                };
                ctx.session.insert_var(&decl.name, ty, crate::types::Value::Null);
                ctx.register_declared_var(&decl.name);
            }
            ProceduralStatement::If(if_stmt) => {
                hoist_batch_declarations_inner(&if_stmt.then_body, catalog, ctx);
                if let Some(ref else_body) = if_stmt.else_body {
                    hoist_batch_declarations_inner(else_body, catalog, ctx);
                }
            }
            ProceduralStatement::While(w) => {
                hoist_batch_declarations_inner(&w.body, catalog, ctx);
            }
            ProceduralStatement::BeginEnd(body) => {
                hoist_batch_declarations_inner(body, catalog, ctx);
            }
            ProceduralStatement::TryCatch(tc) => {
                hoist_batch_declarations_inner(&tc.try_body, catalog, ctx);
                hoist_batch_declarations_inner(&tc.catch_body, catalog, ctx);
            }
            _ => {}
        }
    }
}

pub struct ScriptExecutor<'a> {
    pub catalog: &'a mut dyn Catalog,
    pub storage: &'a mut dyn Storage,
    pub clock: &'a dyn Clock,
}

impl<'a> ScriptExecutor<'a> {
    pub fn execute(
        &mut self,
        mut stmt: Statement,
        ctx: &mut ExecutionContext<'_>,
    ) -> StmtResult<Option<QueryResult>> {
        if !self.catalog.get_user_databases().is_empty() {
            db_scope::qualify_statement(&mut stmt, ctx, self.catalog);
        }
        self.visit_statement(stmt, ctx)
    }

    /// Zero-clone statement execution for single-database workloads (the common path).
    /// Falls back to `execute(stmt.clone(), ctx)` only when user databases are attached and
    /// cross-database qualification rewrites may be needed.
    pub fn execute_ref(
        &mut self,
        stmt: &Statement,
        ctx: &mut ExecutionContext<'_>,
    ) -> StmtResult<Option<QueryResult>> {
        if !self.catalog.get_user_databases().is_empty() {
            return self.execute(stmt.clone(), ctx);
        }
        match stmt {
            Statement::Dml(dml) => self.execute_dml_ref(dml, ctx),
            Statement::Procedural(proc_stmt) => self.execute_procedural_ref(proc_stmt, ctx),
            Statement::WithCte(cte) => self.execute_with_cte(cte, ctx).map(StmtOutcome::Ok),
            Statement::Ddl(ddl) => self.visit_ddl((**ddl).clone(), ctx),
            Statement::Transaction(tx) => self.visit_transaction(tx.clone(), ctx),
            Statement::Cursor(cur) => self.visit_cursor(cur.clone(), ctx),
            Statement::Session(sess) => self.visit_session(sess.clone(), ctx),
        }
    }

    pub fn execute_batch(
        &mut self,
        stmts: &[Statement],
        ctx: &mut ExecutionContext<'_>,
    ) -> StmtResult<Option<QueryResult>> {
        const MAX_GOTO_JUMPS: usize = 100_000;
        let mut last_result = StmtOutcome::Ok(None);
        let mut idx = 0usize;
        let mut jumps = 0usize;
        while idx < stmts.len() {
            match self.execute_ref(&stmts[idx], ctx) {
                Ok(StmtOutcome::Goto(target)) => {
                    if let Some(pos) = stmts.iter().position(|s| {
                        matches!(
                            s,
                            Statement::Procedural(crate::ast::ProceduralStatement::Label(lbl))
                                if lbl.eq_ignore_ascii_case(&target)
                        )
                    }) {
                        jumps += 1;
                        if jumps > MAX_GOTO_JUMPS {
                            return Err(DbError::Execution(format!(
                                "GOTO loop exceeded maximum jump count ({MAX_GOTO_JUMPS}) targeting label '{target}'"
                            )));
                        }
                        idx = pos + 1;
                        continue;
                    }
                    return Ok(StmtOutcome::Goto(target));
                }
                Ok(r) => {
                    if r.is_control_flow() {
                        return Ok(r);
                    }
                    if !matches!(r, StmtOutcome::Ok(None)) {
                        last_result = r;
                    }
                    idx += 1;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(last_result)
    }

    fn cleanup_scope_table_vars(&mut self, ctx: &mut ExecutionContext<'_>) -> Result<(), DbError> {
        let dropped_physical = ctx.leave_scope_collect_table_vars();
        for physical in dropped_physical {
            let Some(table) = self
                .catalog
                .get_tables()
                .iter()
                .find(|table| table.name.eq_ignore_ascii_case(&physical))
                .cloned()
            else {
                continue;
            };

            self.schema(ctx).drop_table(DropTableStmt {
                name: ObjectName {
                    database: None,
                    schema: Some(table.schema_name.clone()),
                    name: physical,
                },
                if_exists: false,
            })?;
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn push_dirty_insert(
        &self,
        ctx: &mut ExecutionContext<'_>,
        table_name: &str,
        row: &crate::storage::StoredRow,
    ) {
        super::dirty_buffer::push_dirty_op(
            &ctx.session.dirty_buffer,
            ctx.session_id(),
            table_name.to_string(),
            super::dirty_buffer::DirtyOp::Insert { row: row.clone() },
        );
    }

    fn collect_table_var_ids(&self, ctx: &ExecutionContext<'_>) -> std::collections::HashSet<u32> {
        let mut ids = std::collections::HashSet::new();
        for scope in &ctx.frame.table_vars {
            for phys in scope.values() {
                if let Some(tbl) = self.catalog.find_table("dbo", phys) {
                    ids.insert(tbl.id);
                }
            }
        }
        for phys in ctx.session.var_map.values() {
            if let Some(tbl) = self.catalog.find_table("dbo", phys) {
                ids.insert(tbl.id);
            }
        }
        ids
    }

    pub(crate) fn snapshot_transactional_tables(
        &self,
        ctx: &ExecutionContext<'_>,
    ) -> Result<crate::storage::StorageSnapshot, DbError> {
        if let Some(fast) = self.storage.take_fast_snapshot() {
            return Ok(fast);
        }
        let table_var_ids = self.collect_table_var_ids(ctx);
        let mut snapshot = std::collections::HashMap::new();
        for table in self.catalog.get_tables() {
            if table_var_ids.contains(&table.id) {
                continue;
            }
            let rows = self.storage.get_rows(table.id)?;
            snapshot.insert(table.id, rows);
        }
        Ok(crate::storage::StorageSnapshot::Tables(snapshot))
    }

    pub(crate) fn restore_transactional_tables(
        &mut self,
        snapshot: &crate::storage::StorageSnapshot,
        ctx: &ExecutionContext<'_>,
    ) -> Result<(), DbError> {
        let preserve_ids = self.collect_table_var_ids(ctx);
        if self
            .storage
            .restore_fast_snapshot(snapshot, &preserve_ids)?
        {
            return Ok(());
        }
        if let crate::storage::StorageSnapshot::Tables(tables) = snapshot {
            for (&table_id, rows) in tables {
                if !preserve_ids.contains(&table_id) {
                    self.storage.replace_table(table_id, rows.clone())?;
                }
            }
        }
        Ok(())
    }

    fn schema<'b>(&'b mut self, ctx: &'b ExecutionContext<'_>) -> SchemaExecutor<'b> {
        SchemaExecutor {
            catalog: self.catalog,
            storage: self.storage,
            session_options: &ctx.options,
        }
    }
}

impl<'a> StatementVisitor<ExecutionContext<'_>> for ScriptExecutor<'a> {
    fn visit_transaction(
        &mut self,
        stmt: TransactionStatement,
        ctx: &mut ExecutionContext<'_>,
    ) -> StmtResult<Option<QueryResult>> {
        match stmt {
            TransactionStatement::Begin(_) => {
                if ctx.frame.script_tx.root_snapshot.is_none() {
                    ctx.frame.script_tx.base_depth = ctx.frame.trancount;
                    ctx.frame.script_tx.root_snapshot =
                        Some(self.snapshot_transactional_tables(ctx)?);
                    ctx.frame.script_tx.savepoints.clear();
                }
                ctx.frame.trancount += 1;
                ctx.frame.xact_state = 1;
                ctx.set_last_rowcount(0);
                Ok(StmtOutcome::Ok(None))
            }
            TransactionStatement::Save(name) => {
                if ctx.frame.trancount == 0 {
                    return Err(DbError::Custom {
                        class: 16,
                        number: 628,
                        message: "Cannot issue SAVE TRANSACTION when there is no active transaction."
                            .to_string(),
                    });
                }
                let snap = self.snapshot_transactional_tables(ctx)?;
                ctx.frame
                    .script_tx
                    .savepoints
                    .push((name.to_ascii_lowercase(), snap));
                ctx.set_last_rowcount(0);
                Ok(StmtOutcome::Ok(None))
            }
            TransactionStatement::Commit(_) => {
                if ctx.frame.trancount == 0 {
                    return Err(DbError::Custom {
                        class: 16,
                        number: 3902,
                        message: "The COMMIT TRANSACTION request has no corresponding BEGIN TRANSACTION.".to_string(),
                    });
                }
                if ctx.frame.xact_state == -1 {
                    return Err(DbError::Custom {
                        class: 16,
                        number: 3930,
                        message: "The current transaction cannot be committed and cannot support operations that write to the log file. Roll back the transaction.".to_string(),
                    });
                }
                ctx.frame.trancount -= 1;
                if ctx.frame.trancount <= ctx.frame.script_tx.base_depth {
                    ctx.frame.script_tx.root_snapshot = None;
                    ctx.frame.script_tx.savepoints.clear();
                    if ctx.frame.trancount == 0 {
                        ctx.frame.xact_state = 0;
                        let sid = ctx.session_id();
                        ctx.session.extras.app_locks.release_transaction_locks(sid);
                    }
                }
                ctx.set_last_rowcount(0);
                Ok(StmtOutcome::Ok(None))
            }
            TransactionStatement::Rollback(savepoint) => {
                if ctx.frame.trancount == 0 {
                    if ctx.frame.ddl_event_xml.is_some() && savepoint.is_none() {
                        ctx.frame.script_tx.rolled_back = true;
                        ctx.set_last_rowcount(0);
                        return Ok(StmtOutcome::Ok(None));
                    }
                    return Err(DbError::Custom {
                        class: 16,
                        number: 3903,
                        message: "The ROLLBACK TRANSACTION request has no corresponding BEGIN TRANSACTION.".to_string(),
                    });
                }
                if let Some(ref sp_name) = savepoint {
                    if ctx.frame.xact_state == -1 {
                        return Err(DbError::Custom {
                            class: 16,
                            number: 3931,
                            message: "The current transaction cannot be committed and cannot be rolled back to a savepoint. Roll back the entire transaction.".to_string(),
                        });
                    }
                    let target = sp_name.to_ascii_lowercase();
                    if let Some(pos) = ctx
                        .frame
                        .script_tx
                        .savepoints
                        .iter()
                        .rposition(|(n, _)| *n == target)
                    {
                        let snap = ctx.frame.script_tx.savepoints[pos].1.clone();
                        self.restore_transactional_tables(&snap, ctx)?;
                        ctx.frame.script_tx.savepoints.truncate(pos + 1);
                        ctx.set_last_rowcount(0);
                        return Ok(StmtOutcome::Ok(None));
                    }
                    if ctx.frame.trancount > 0
                        && ctx.session.extras.outer_savepoints.contains(&target)
                    {
                        ctx.frame.script_tx.pending_savepoint_rollback = Some(sp_name.clone());
                        ctx.set_last_rowcount(0);
                        return Ok(StmtOutcome::Ok(None));
                    }
                    return Err(DbError::Custom {
                        class: 16,
                        number: 6401,
                        message: format!(
                            "Cannot roll back {sp_name}. No transaction or savepoint of that name was found."
                        ),
                    });
                }
                if let Some(root_snap) = ctx.frame.script_tx.root_snapshot.take() {
                    self.restore_transactional_tables(&root_snap, ctx)?;
                    ctx.frame.script_tx.savepoints.clear();
                    ctx.session.extras.outer_savepoints.clear();
                    if ctx.frame.script_tx.base_depth > 0 || ctx.frame.trigger_depth > 0 {
                        ctx.frame.script_tx.rolled_back = true;
                    }
                    ctx.frame.trancount = 0;
                } else {
                    ctx.frame.script_tx.savepoints.clear();
                    ctx.session.extras.outer_savepoints.clear();
                    ctx.frame.script_tx.rolled_back = true;
                    ctx.frame.trancount = 0;
                }
                if ctx.frame.trancount == 0 {
                    ctx.frame.xact_state = 0;
                    let sid = ctx.session_id();
                    ctx.session.extras.app_locks.release_transaction_locks(sid);
                }
                ctx.set_last_rowcount(0);
                Ok(StmtOutcome::Ok(None))
            }
        }
    }

    fn visit_cursor(
        &mut self,
        stmt: CursorStatement,
        ctx: &mut ExecutionContext<'_>,
    ) -> StmtResult<Option<QueryResult>> {
        match stmt {
            CursorStatement::OpenCursor(name) => self.execute_open_cursor(name, ctx),
            CursorStatement::FetchCursor(stmt) => self.execute_fetch_cursor(*stmt, ctx),
            CursorStatement::CloseCursor(name) => self.execute_close_cursor(name, ctx),
            CursorStatement::DeallocateCursor(name) => self.execute_deallocate_cursor(name, ctx),
        }
        .map(StmtOutcome::Ok)
    }

    /// Rejects session statements (`SET IDENTITY_INSERT`, `SET TRANSACTION ISOLATION LEVEL`,
    /// `SET` options) at runtime by design.
    ///
    /// These statements require access to shared state owned by the engine/database layer and are
    /// dispatched there (see `dispatch.rs`). `ScriptExecutor` does not hold that state, so
    /// execution here is intentionally unsupported. The visitor trait still requires this method
    /// for compile-time exhaustiveness over `SessionStatement`.
    fn visit_session(
        &mut self,
        stmt: SessionStatement,
        ctx: &mut ExecutionContext<'_>,
    ) -> StmtResult<Option<QueryResult>> {
        match stmt {
            SessionStatement::SetOption(opt) => {
                crate::executor::tooling::apply_set_option(&opt, &mut ctx.options)?;
                ctx.metadata.ansi_nulls = ctx.options.ansi_nulls;
                ctx.metadata.datefirst = ctx.options.datefirst;
                ctx.set_last_rowcount(0);
                Ok(StmtOutcome::Ok(None))
            }
            SessionStatement::SetIdentityInsert(stmt) => {
                let table_upper = stmt.table.name.to_uppercase();
                if stmt.on {
                    ctx.options.identity_insert.clear();
                    ctx.options.identity_insert.insert(table_upper);
                } else {
                    ctx.options.identity_insert.remove(&table_upper);
                }
                ctx.session.identity_insert = ctx.options.identity_insert.clone();
                ctx.set_last_rowcount(0);
                Ok(StmtOutcome::Ok(None))
            }
            SessionStatement::UseDatabase(_) => {
                Err(DbError::Execution("USE is handled at engine level".into()))
            }
            SessionStatement::SetTransactionIsolationLevel(_) => {
                ctx.set_last_rowcount(0);
                Ok(StmtOutcome::Ok(None))
            }
            SessionStatement::SetContextInfo(_) => Err(DbError::Execution(
                "session option statements are handled at engine level".into(),
            )),
            SessionStatement::ExecuteAs(principal) => {
                crate::executor::security::execute_as(&principal, self.catalog, ctx)?;
                ctx.set_last_rowcount(0);
                Ok(StmtOutcome::Ok(None))
            }
            SessionStatement::Revert => {
                crate::executor::security::revert(ctx)?;
                ctx.set_last_rowcount(0);
                Ok(StmtOutcome::Ok(None))
            }
            SessionStatement::Checkpoint => {
                ctx.set_last_rowcount(0);
                Ok(StmtOutcome::Ok(None))
            }
        }
    }

    fn visit_dml(
        &mut self,
        stmt: DmlStatement,
        ctx: &mut ExecutionContext<'_>,
    ) -> StmtResult<Option<QueryResult>> {
        self.execute_dml(stmt, ctx)
    }

    fn visit_ddl(
        &mut self,
        stmt: DdlStatement,
        ctx: &mut ExecutionContext<'_>,
    ) -> StmtResult<Option<QueryResult>> {
        let res = self.execute_ddl(stmt, ctx)?;
        ctx.set_last_rowcount(0);
        Ok(StmtOutcome::Ok(res))
    }

    fn visit_procedural(
        &mut self,
        stmt: ProceduralStatement,
        ctx: &mut ExecutionContext<'_>,
    ) -> StmtResult<Option<QueryResult>> {
        self.execute_procedural(stmt, ctx)
    }

    fn visit_with_cte(
        &mut self,
        stmt: WithCteStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> StmtResult<Option<QueryResult>> {
        self.execute_with_cte(&stmt, ctx).map(StmtOutcome::Ok)
    }
}

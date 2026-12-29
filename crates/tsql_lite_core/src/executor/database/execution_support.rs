use crate::ast::Statement;
use crate::catalog::Catalog;
use crate::error::DbError;
use crate::storage::Storage;

use super::super::context::ExecutionContext;
use super::super::locks::SessionId;
use super::super::result::{BatchResultItem, QueryResult};
use super::super::session::{SessionRuntime, SharedState};
use super::super::table_util::is_transaction_statement;
use super::super::transaction_exec;
use super::dispatch::execute_non_transaction_statement;
use super::{EngineCatalog, EngineStorage};

pub(crate) fn with_session<C, S, R, F>(
    state: &SharedState<C, S>,
    session_id: SessionId,
    f: F,
) -> Result<R, DbError>
where
    C: EngineCatalog,
    S: EngineStorage,
    F: FnOnce(&mut SessionRuntime<C, S>) -> Result<R, DbError>,
{
    let session_mutex = state
        .get_session(session_id)
        .ok_or_else(|| DbError::Execution(format!("session {} not found", session_id)))?;
    let mut session = session_mutex.lock();
    f(&mut session)
}

#[allow(deprecated)]
#[allow(clippy::type_complexity)]
pub(crate) fn build_execution_context<'a, C, S>(
    session_id: SessionId,
    session: &'a mut SessionRuntime<C, S>,
    state: &SharedState<C, S>,
) -> (
    ExecutionContext<'a>,
    &'a mut crate::executor::transaction::TransactionManager<
        C,
        S,
        crate::executor::session::SessionSnapshot,
    >,
    &'a mut Box<dyn crate::executor::journal::Journal>,
    &'a mut Option<crate::executor::locks::TxWorkspace<C, S>>,
    &'a mut Box<dyn crate::executor::clock::Clock>,
    &'a mut crate::executor::tooling::SessionOptions,
)
where
    C: EngineCatalog,
    S: EngineStorage,
{
    let dirty_buffer = if session.tx_manager.active.is_some() {
        Some(state.dirty_buffer.clone())
    } else {
        None
    };
    let (
        clock,
        tx_manager,
        journal,
        variables,
        identities,
        tables,
        cursors,
        diagnostics,
        workspace,
        options,
        random_state,
        current_database,
        original_database,
        user,
        app_name,
        host_name,
    ) = (
        &mut session.clock,
        &mut session.tx_manager,
        &mut session.journal,
        &mut session.variables,
        &mut session.identities,
        &mut session.tables,
        &mut session.cursors,
        &mut session.diagnostics,
        &mut session.workspace,
        &mut session.options,
        &mut session.random_state,
        &mut session.current_database,
        &mut session.original_database,
        &mut session.user,
        &mut session.app_name,
        &mut session.host_name,
    );

    let mut ctx = ExecutionContext::new(
        variables,
        &mut session.bulk_load,
        &mut session.extras,
        &mut identities.last_identity,
        &mut identities.scope_stack,
        &mut tables.temp_map,
        &mut tables.var_map,
        &mut tables.var_counter,
        options.ansi_nulls,
        options.datefirst,
        random_state,
        &mut cursors.map,
        &mut cursors.fetch_status,
        &mut cursors.next_cursor_handle,
        &mut cursors.handle_map,
        &mut diagnostics.print_output,
        &mut session.context_info,
        &mut session.session_context,
        dirty_buffer,
        session_id,
        current_database.clone(),
        original_database.clone(),
        user.clone(),
        app_name.clone(),
        host_name.clone(),
    );
    ctx.options = options.clone();
    ctx.metadata.sql_version = state.sql_version;
    ctx.frame.result_set_sink = diagnostics.result_set_sink.clone();
    ctx.frame.insert_exec_depth = diagnostics.insert_exec_depth;
    (ctx, tx_manager, journal, workspace, clock, options)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_stmt_loop<C, S, F>(
    state: &SharedState<C, S>,
    session_id: SessionId,
    tx_manager: &mut crate::executor::transaction::TransactionManager<
        C,
        S,
        crate::executor::session::SessionSnapshot,
    >,
    journal: &mut Box<dyn crate::executor::journal::Journal>,
    workspace: &mut Option<crate::executor::locks::TxWorkspace<C, S>>,
    clock: &dyn crate::executor::clock::Clock,
    options: &mut crate::executor::tooling::SessionOptions,
    ctx: &mut ExecutionContext,
    stmts: &[Statement],
    mut on_result: F,
) -> Result<(), DbError>
where
    C: EngineCatalog,
    S: EngineStorage,
    F: FnMut(BatchResultItem),
{
    if crate::executor::script::scan_batch_declare_flags(stmts)
        & crate::executor::script::DECL_ANY
        != 0
    {
        crate::executor::schema_validation::validate_no_duplicate_declares(stmts, &[])?;
    }
    const MAX_GOTO_JUMPS: usize = 100_000;
    let total_len = stmts.len();
    let mut idx = 0usize;
    let mut jumps = 0usize;
    while idx < total_len {
        if ctx.is_cancelled() {
            return Err(DbError::Execution("Operation cancelled by user.".into()));
        }
        let stmt = &stmts[idx];
        ctx.frame.trancount = tx_manager.depth;
        ctx.frame.xact_state = tx_manager.xact_state;
        if options.identity_insert.is_empty() {
            if !ctx.session.identity_insert.is_empty() {
                ctx.session.identity_insert.clear();
            }
        } else if ctx.session.identity_insert != options.identity_insert {
            ctx.session.identity_insert = options.identity_insert.clone();
        }
        let is_dml = matches!(
            stmt,
            Statement::Dml(
                crate::ast::DmlStatement::Insert(_)
                    | crate::ast::DmlStatement::Update(_)
                    | crate::ast::DmlStatement::Delete(_)
                    | crate::ast::DmlStatement::Merge(_)
            )
        ) || matches!(
            stmt,
            Statement::WithCte(cte)
                if matches!(
                    cte.body.as_ref(),
                    Statement::Dml(
                        crate::ast::DmlStatement::Insert(_)
                            | crate::ast::DmlStatement::Update(_)
                            | crate::ast::DmlStatement::Delete(_)
                            | crate::ast::DmlStatement::Merge(_)
                    )
                )
        );
        if is_transaction_statement(stmt) {
            match transaction_exec::execute_transaction_statement(
                state,
                session_id,
                tx_manager,
                journal.as_mut(),
                workspace,
                ctx,
                options,
                stmt.clone(),
            ) {
                Ok(r) => {
                    ctx.set_last_rowcount(0);
                    on_result(BatchResultItem {
                        result: r,
                        rows_affected: None,
                        suppress_rowcount: options.nocount,
                    });
                    idx += 1;
                }
                Err(e) => {
                    if matches!(e, DbError::Deadlock(_)) {
                        transaction_exec::force_xact_abort(
                            state,
                            session_id,
                            tx_manager,
                            journal.as_mut(),
                            workspace,
                            ctx,
                            options,
                        );
                    }
                    return Err(e);
                }
            }
        } else {
            use crate::error::StmtOutcome;
            match execute_non_transaction_statement(
                state,
                session_id,
                tx_manager,
                journal.as_mut(),
                workspace,
                clock,
                options,
                stmt,
                ctx,
            ) {
                Ok(r) => {
                    // Check if a trigger rolled back the transaction while running inside an outer tx.
                    if ctx.frame.script_tx.rolled_back && tx_manager.depth > 0 {
                        transaction_exec::force_xact_abort(
                            state,
                            session_id,
                            tx_manager,
                            journal.as_mut(),
                            workspace,
                            ctx,
                            options,
                        );
                        tx_manager.xact_state = 0;
                        ctx.frame.xact_state = 0;
                        ctx.frame.trancount = 0;
                        ctx.frame.script_tx.rolled_back = false;
                    }
                    // Propagate doomed transaction state set inside TRY/CATCH under XACT_ABORT ON
                    // back to the outer TransactionManager so subsequent statements see XACT_STATE() = -1.
                    if ctx.frame.xact_state == -1 && tx_manager.depth > 0 {
                        tx_manager.xact_state = -1;
                    }
                    match r {
                    StmtOutcome::Return(_) => {
                        on_result(BatchResultItem {
                            result: None,
                            rows_affected: None,
                            suppress_rowcount: options.nocount,
                        });
                        break;
                    }
                    StmtOutcome::Goto(target) => {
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
                        return Err(DbError::Execution(format!(
                            "Label '{}' has not been declared.",
                            target
                        )));
                    }
                    StmtOutcome::Break | StmtOutcome::Continue => {
                        return Err(DbError::Execution(if matches!(r, StmtOutcome::Break) {
                            "BREAK outside of WHILE".into()
                        } else {
                            "CONTINUE outside of WHILE".into()
                        }));
                    }
                    StmtOutcome::Ok(v) => {
                        if is_dml {
                            if let Some(ref result) = v {
                                if !result.columns.is_empty() {
                                    if let Some(ref sink) = ctx.frame.result_set_sink {
                                        sink.lock().push(result.clone());
                                    }
                                }
                            }
                        }
                        let rows_affected = if is_dml && !options.nocount {
                            Some(ctx.last_rowcount())
                        } else {
                            None
                        };
                        on_result(BatchResultItem {
                            result: v,
                            rows_affected,
                            suppress_rowcount: options.nocount,
                        });
                        idx += 1;
                    }
                    }
                }
                Err(e) => {
                    if matches!(e, DbError::Deadlock(_)) || e.number() == 3609 {
                        transaction_exec::force_xact_abort(
                            state,
                            session_id,
                            tx_manager,
                            journal.as_mut(),
                            workspace,
                            ctx,
                            options,
                        );
                        if e.number() == 3609 {
                            tx_manager.xact_state = 0;
                            ctx.frame.xact_state = 0;
                            ctx.frame.trancount = 0;
                            ctx.frame.script_tx.rolled_back = false;
                        }
                    }
                    return Err(e);
                }
            }
        }
    }
    Ok(())
}

fn cleanup_scope_tables<C, S>(
    state: &SharedState<C, S>,
    tx_active: bool,
    workspace: Option<&mut crate::executor::locks::TxWorkspace<C, S>>,
    dropped_physical: Vec<String>,
) -> Result<(), DbError>
where
    C: EngineCatalog,
    S: EngineStorage,
{
    fn drop_physical_table(
        catalog: &mut dyn Catalog,
        storage: &mut dyn Storage,
        physical: &str,
    ) -> Result<(), DbError> {
        let Some(table) = catalog
            .get_tables()
            .iter()
            .find(|table| table.name.eq_ignore_ascii_case(physical))
            .cloned()
        else {
            return Ok(());
        };

        let schema_name = table.schema_name.clone();
        let table_name = table.name.clone();
        let table_id = table.id;
        catalog.drop_table(&schema_name, &table_name)?;
        storage.remove_table(table_id)?;
        Ok(())
    }

    if tx_active {
        if let Some(workspace) = workspace {
            for physical in dropped_physical {
                drop_physical_table(&mut workspace.catalog, &mut workspace.storage, &physical)?;
            }
        }
    } else {
        let mut storage_guard = state.storage.write();
        let (cat, stor) = storage_guard.get_mut_refs();
        for physical in dropped_physical {
            drop_physical_table(cat, stor, &physical)?;
        }
    }

    Ok(())
}

pub(crate) fn execute_batch_core_inner<C, S, F>(
    state: &SharedState<C, S>,
    session_id: SessionId,
    session: &mut SessionRuntime<C, S>,
    body: F,
) -> Result<(), DbError>
where
    C: EngineCatalog,
    S: EngineStorage,
    F: FnOnce(
        &mut ExecutionContext,
        &SharedState<C, S>,
        SessionId,
        &mut crate::executor::transaction::TransactionManager<
            C,
            S,
            crate::executor::session::SessionSnapshot,
        >,
        &mut Box<dyn crate::executor::journal::Journal>,
        &mut Option<crate::executor::locks::TxWorkspace<C, S>>,
        &dyn crate::executor::clock::Clock,
        &mut crate::executor::tooling::SessionOptions,
    ) -> Result<(), DbError>,
{
    let (mut ctx, tx_manager, journal, workspace, clock, options) =
        build_execution_context(session_id, session, state);

    ctx.enter_scope();
    // Top-level batches on the same session share the session's root SCOPE_IDENTITY()
    // (child procedures, triggers, and UDFs push a fresh scope starting at NULL).
    if ctx.session.identity_stack.len() == 2 && ctx.session.identity_stack[0].is_some() {
        ctx.session.identity_stack[1] = ctx.session.identity_stack[0];
    }

    let exec_res = body(
        &mut ctx,
        state,
        session_id,
        tx_manager,
        journal,
        workspace,
        clock.as_ref(),
        options,
    );
    let exec_res = if tx_manager.xact_state == -1 && tx_manager.depth > 0 {
        transaction_exec::force_xact_abort(
            state,
            session_id,
            tx_manager,
            journal.as_mut(),
            workspace,
            &mut ctx,
            options,
        );
        tx_manager.xact_state = 0;
        ctx.frame.xact_state = 0;
        ctx.frame.trancount = 0;
        match exec_res {
            Err(e) => Err(e),
            Ok(()) => Err(DbError::Custom {
                class: 16,
                number: 3998,
                message: "Uncommittable transaction is detected at the end of the batch. The transaction is rolled back.".into(),
            }),
        }
    } else {
        exec_res
    };
    let current_database = ctx.metadata.database.clone();

    let dropped_physical = ctx.leave_scope_collect_table_vars();
    let tx_active = tx_manager.active.is_some();
    let workspace = workspace.as_mut();
    drop(ctx);
    cleanup_scope_tables(state, tx_active, workspace, dropped_physical)?;
    if let Some(current_database) = current_database {
        session.current_database = current_database;
    }

    exec_res
}

pub(crate) fn execute_batch_statements<C, S>(
    state: &SharedState<C, S>,
    session_id: SessionId,
    session: &mut SessionRuntime<C, S>,
    stmts: Vec<Statement>,
) -> Result<Option<QueryResult>, DbError>
where
    C: EngineCatalog,
    S: EngineStorage,
{
    execute_batch_statements_ref(state, session_id, session, &stmts)
}

pub(crate) fn execute_batch_statements_ref<C, S>(
    state: &SharedState<C, S>,
    session_id: SessionId,
    session: &mut SessionRuntime<C, S>,
    stmts: &[Statement],
) -> Result<Option<QueryResult>, DbError>
where
    C: EngineCatalog,
    S: EngineStorage,
{
    let mut last_res = None;
    let exec_res = execute_batch_core_inner(
        state,
        session_id,
        session,
        |ctx, state, session_id, tx_manager, journal, workspace, clock, options| {
            let decl_flags = crate::executor::script::scan_batch_declare_flags(stmts);
            if decl_flags & crate::executor::script::DECL_NESTED != 0 {
                if decl_flags & crate::executor::script::DECL_CUSTOM != 0 {
                    let storage_guard = state.storage.read();
                    let (cat, _) = storage_guard.get_refs();
                    crate::executor::script::hoist_batch_declarations(stmts, cat, ctx);
                } else {
                    crate::executor::script::hoist_batch_declarations_opt(stmts, None, ctx);
                }
            }
            execute_stmt_loop(
                state,
                session_id,
                tx_manager,
                journal,
                workspace,
                clock,
                options,
                ctx,
                stmts,
                |item| {
                    if let Some(res) = item.result {
                        last_res = Some(res);
                    }
                },
            )
        },
    );
    exec_res?;
    Ok(last_res)
}

pub(crate) fn execute_batch_statements_multi<C, S>(
    state: &SharedState<C, S>,
    session_id: SessionId,
    session: &mut SessionRuntime<C, S>,
    stmts: Vec<Statement>,
) -> Result<Vec<Option<QueryResult>>, DbError>
where
    C: EngineCatalog,
    S: EngineStorage,
{
    Ok(
        execute_batch_statements_multi_detailed(state, session_id, session, stmts)?
            .into_iter()
            .map(|item| item.result)
            .collect(),
    )
}

pub(crate) fn execute_batch_statements_multi_detailed<C, S>(
    state: &SharedState<C, S>,
    session_id: SessionId,
    session: &mut SessionRuntime<C, S>,
    stmts: Vec<Statement>,
) -> Result<Vec<BatchResultItem>, DbError>
where
    C: EngineCatalog,
    S: EngineStorage,
{
    let mut results = Vec::new();
    let exec_res = execute_batch_core_inner(
        state,
        session_id,
        session,
        |ctx, state, session_id, tx_manager, journal, workspace, clock, options| {
            execute_stmt_loop(
                state,
                session_id,
                tx_manager,
                journal,
                workspace,
                clock,
                options,
                ctx,
                &stmts,
                |item| {
                    results.push(item);
                },
            )
        },
    );
    exec_res?;
    Ok(results)
}

pub(crate) fn execute_single_statement<C, S>(
    state: &SharedState<C, S>,
    session_id: SessionId,
    session: &mut SessionRuntime<C, S>,
    stmt: Statement,
) -> Result<Option<QueryResult>, DbError>
where
    C: EngineCatalog,
    S: EngineStorage,
{
    execute_single_statement_ref(state, session_id, session, &stmt)
}

pub(crate) fn execute_single_statement_ref<C, S>(
    state: &SharedState<C, S>,
    session_id: SessionId,
    session: &mut SessionRuntime<C, S>,
    stmt: &Statement,
) -> Result<Option<QueryResult>, DbError>
where
    C: EngineCatalog,
    S: EngineStorage,
{
    let mut res = None;
    let exec_res = {
        let (mut ctx, tx_manager, journal, workspace, clock, options) =
            build_execution_context(session_id, session, state);
        let exec_res = execute_stmt_loop(
            state,
            session_id,
            tx_manager,
            journal,
            workspace,
            clock.as_ref(),
            options,
            &mut ctx,
            std::slice::from_ref(stmt),
            |item| {
                res = item.result;
            },
        );
        let current_database = ctx.metadata.database.clone();
        drop(ctx);
        if let Some(current_database) = current_database {
            session.current_database = current_database;
        }
        exec_res
    };
    exec_res?;
    Ok(res)
}

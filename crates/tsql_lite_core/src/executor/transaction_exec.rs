use std::collections::{HashMap, HashSet};

use crate::ast::{DdlStatement, DmlStatement, SessionStatement, Statement, TransactionStatement};
use crate::error::DbError;

use super::conflict::detect_conflicts;
use super::database::{EngineCatalog, EngineStorage};
use super::journal::{Journal, JournalEvent, WriteKind};
use super::locks::{SessionId, TxWorkspace};
use super::session::SharedState;
use super::table_util::{collect_read_tables, collect_write_tables};
use super::transaction::{TransactionManager, WriteIntentKind};

#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_transaction_statement<C, S>(
    state: &SharedState<C, S>,
    session_id: SessionId,
    tx_manager: &mut TransactionManager<C, S, super::session::SessionSnapshot>,
    journal: &mut dyn Journal,
    workspace_slot: &mut Option<TxWorkspace<C, S>>,
    ctx: &mut super::context::ExecutionContext,
    session_options: &mut super::tooling::SessionOptions,
    stmt: Statement,
) -> Result<Option<super::result::QueryResult>, DbError>
where
    C: EngineCatalog,
    S: EngineStorage,
{
    match stmt {
        Statement::Transaction(TransactionStatement::Begin(name)) => {
            if tx_manager.depth == 0 {
                let (workspace_catalog, workspace_storage, commit_ts, table_versions) = {
                    let storage_guard = state.storage.read();
                    (
                        storage_guard.catalog.clone(),
                        storage_guard.storage.clone(),
                        storage_guard.commit_ts,
                        storage_guard.table_versions.clone(),
                    )
                };
                tx_manager.commit_ts = commit_ts;
                let extra = ctx.create_snapshot(session_options);
                let tx_id = state.allocate_tx_id();
                tx_manager.begin(name.clone(), commit_ts, tx_id, extra)?;
                let base_catalog = workspace_catalog.clone();
                let base_storage = workspace_storage.clone();
                *workspace_slot = Some(TxWorkspace {
                    catalog: workspace_catalog,
                    storage: workspace_storage,
                    base_catalog,
                    base_storage,
                    base_table_versions: table_versions,
                    full_refresh_ts: commit_ts,
                    table_refreshed_ts: HashMap::new(),
                    read_tables: HashSet::new(),
                    write_tables: HashSet::new(),
                    acquired_locks: Vec::new(),
                });
                ctx.session.dirty_buffer = Some(std::sync::Arc::clone(&state.dirty_buffer));
                state.wal_begin(tx_id, &format!("{:?}", tx_manager.session_isolation_level));
                journal.record(JournalEvent::Begin {
                    isolation_level: tx_manager.session_isolation_level,
                    name,
                });
            } else {
                tx_manager.depth += 1;
            }
            Ok(None)
        }
        Statement::Transaction(TransactionStatement::Commit(_)) => {
            if tx_manager.depth == 0 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 3902,
                    message: "The COMMIT TRANSACTION request has no corresponding BEGIN TRANSACTION."
                        .to_string(),
                });
            }
            if tx_manager.xact_state == -1 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 3930,
                    message: "The current transaction cannot be committed and cannot support operations that write to the log file. Roll back the transaction.".to_string(),
                });
            }
            tx_manager.depth -= 1;
            if tx_manager.depth > 0 {
                return Ok(None);
            }
            let tx = tx_manager
                .active
                .as_ref()
                .ok_or_else(|| DbError::Execution("COMMIT without active transaction".into()))?;
            let tx_id = tx.id;
            let workspace = workspace_slot.take().ok_or_else(|| {
                DbError::Execution("internal error: missing transaction workspace".into())
            })?;

            let mut storage_guard = state.storage.write();

            let active_db = ctx.metadata.database.as_deref().unwrap_or("master");
            let allow_snapshot_isolation = storage_guard
                .catalog
                .get_database_options(active_db)
                .allow_snapshot_isolation;

            let conflicts = if tx.isolation_level == crate::ast::IsolationLevel::Snapshot
                && allow_snapshot_isolation
            {
                detect_snapshot_row_conflicts(
                    &workspace.catalog,
                    &workspace.base_storage,
                    &workspace.storage,
                    &storage_guard.storage,
                )
            } else {
                detect_conflicts(
                    tx.isolation_level,
                    &workspace.base_table_versions,
                    &workspace.read_tables,
                    &workspace.write_tables,
                    &storage_guard.table_versions,
                )
            };
            if conflicts {
                if tx.isolation_level == crate::ast::IsolationLevel::Snapshot {
                    drop(storage_guard);
                    state
                        .table_locks
                        .lock()
                        .release_all_for_session(session_id);
                    state.dirty_buffer.lock().clear_session(session_id);
                    ctx.session
                        .extras
                        .app_locks
                        .release_transaction_locks(session_id);
                    tx_manager.active = None;
                    tx_manager.depth = 0;
                    tx_manager.xact_state = 0;
                    return Err(DbError::Execution(format!(
                        "Snapshot isolation transaction aborted due to update conflict. You cannot use snapshot isolation to access database '{}' to update, delete, or modify a row that has been modified or deleted by another transaction. Retry the transaction.",
                        active_db
                    )));
                }
                *workspace_slot = Some(workspace);
                return Err(DbError::Execution(
                    "transaction conflict detected during COMMIT".into(),
                ));
            }

            let next_commit_ts = storage_guard.commit_ts + 1;
            let concurrent_commit = storage_guard.commit_ts != tx_manager.commit_ts;
            let write_tables = workspace.write_tables;
            let acquired_locks = workspace.acquired_locks;
            if concurrent_commit {
                storage_guard
                    .catalog
                    .merge_workspace(workspace.catalog, &workspace.base_catalog);
                storage_guard
                    .storage
                    .merge_workspace(workspace.storage, &workspace.base_storage);
            } else {
                storage_guard.catalog = workspace.catalog;
                storage_guard.storage = workspace.storage;
            }
                    storage_guard.commit_ts = next_commit_ts;
            if !write_tables.is_empty() {
                let tv = std::sync::Arc::make_mut(&mut storage_guard.table_versions);
                for table in &write_tables {
                    tv.insert(table.clone(), next_commit_ts);
                }
            }
            if !state.durability.lock().is_noop() {
                let checkpoint = super::durability::RecoveryCheckpoint {
                    catalog: storage_guard.catalog.clone(),
                    storage_data: storage_guard.storage.get_checkpoint_data(),
                    commit_ts: next_commit_ts,
                    table_versions: (*storage_guard.table_versions).clone(),
                };
                state.durability.lock().persist_checkpoint(&checkpoint)?;
            }
            state.wal_commit(tx_id);

            // Release locks held by this transaction workspace.
            let mut tmp_ws = Some(TxWorkspace {
                catalog: C::default(),
                storage: S::default(),
                base_catalog: C::default(),
                base_storage: S::default(),
                base_table_versions: std::sync::Arc::new(HashMap::new()),
                full_refresh_ts: 0,
                table_refreshed_ts: HashMap::new(),
                read_tables: HashSet::new(),
                write_tables: HashSet::new(),
                acquired_locks,
            });
            state
                .table_locks
                .lock()
                .release_workspace_locks(session_id, &mut tmp_ws, 0);
            state.dirty_buffer.lock().clear_session(session_id);
            ctx.session.dirty_buffer = None;
            if session_options.cursor_close_on_commit {
                ctx.session.cursors.clear();
                *ctx.session.fetch_status = -1;
            }
            tx_manager.active = None;
            tx_manager.commit_ts = storage_guard.commit_ts;
            tx_manager.xact_state = 0;
            ctx.session
                .extras
                .app_locks
                .release_transaction_locks(session_id);
            journal.record(JournalEvent::Commit);
            Ok(None)
        }
        Statement::Transaction(TransactionStatement::Rollback(savepoint)) => {
            {
                let tx_id = tx_manager.active.as_ref().map(|tx| tx.id).unwrap_or(0);
                let workspace = workspace_slot.as_mut().ok_or_else(|| DbError::Custom {
                    class: 16,
                    number: 3903,
                    message:
                        "The ROLLBACK TRANSACTION request has no corresponding BEGIN TRANSACTION."
                            .to_string(),
                })?;
                // Preserve @table variable definitions and rows across ROLLBACK (SQL Server semantics)
                let saved_table_vars: Vec<(
                    crate::catalog::TableDef,
                    Vec<crate::storage::StoredRow>,
                )> = ctx
                    .session
                    .var_map
                    .values()
                    .filter_map(|physical| {
                        let tdef = workspace.catalog.find_table("dbo", physical)?.clone();
                        let rows = workspace
                            .storage
                            .scan_rows(tdef.id)
                            .ok()?
                            .collect::<Result<Vec<_>, _>>()
                            .ok()?;
                        Some((tdef, rows))
                    })
                    .collect();
                let mut extra = ctx.create_snapshot(session_options);
                let full_rollback = tx_manager.rollback(
                    savepoint.clone(),
                    &mut workspace.catalog,
                    &mut workspace.storage,
                    &mut extra,
                )?;
                ctx.restore_snapshot(extra, session_options);

                if full_rollback {
                    // SQL Server does not roll back IDENTITY values allocated inside a rolled-back transaction.
                    let advanced_identities: Vec<(String, String, String, i64, Option<i64>)> =
                        workspace
                            .catalog
                            .get_tables()
                            .iter()
                            .flat_map(|t| {
                                t.columns.iter().filter_map(|c| {
                                    c.identity.as_ref().map(|id| {
                                        (
                                            t.schema_name.clone(),
                                            t.name.clone(),
                                            c.name.clone(),
                                            id.current,
                                            id.last_value,
                                        )
                                    })
                                })
                            })
                            .collect();
                    ctx.session
                        .extras
                        .app_locks
                        .release_transaction_locks(session_id);
                    state.wal_rollback(tx_id);
                    {
                        let durability = state.durability.lock();
                        if let Some(checkpoint) = durability.latest_checkpoint() {
                            drop(durability);
                            let mut storage_guard = state.storage.write();
                            storage_guard.catalog = checkpoint.catalog;
                            let _ = storage_guard
                                .storage
                                .restore_from_checkpoint(checkpoint.storage_data);
                            storage_guard.commit_ts = checkpoint.commit_ts;
                            storage_guard.table_versions =
                                std::sync::Arc::new(checkpoint.table_versions);
                            drop(storage_guard);
                        }
                    }
                    if !advanced_identities.is_empty() {
                        let mut storage_guard = state.storage.write();
                        for (schema, tname, cname, cur, last) in advanced_identities {
                            if let Some(tbl) = storage_guard.catalog.find_table_mut(&schema, &tname)
                            {
                                if let Some(col) = tbl
                                    .columns
                                    .iter_mut()
                                    .find(|c| c.name.eq_ignore_ascii_case(&cname))
                                {
                                    if let Some(id) = col.identity.as_mut() {
                                        let forward = if id.increment >= 0 {
                                            cur > id.current
                                        } else {
                                            cur < id.current
                                        };
                                        if forward {
                                            id.current = cur;
                                            id.last_value = last;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !saved_table_vars.is_empty() {
                        let mut storage_guard = state.storage.write();
                        for (tdef, rows) in saved_table_vars {
                            if storage_guard
                                .catalog
                                .find_table("dbo", &tdef.name)
                                .is_none()
                            {
                                storage_guard.catalog.register_table(tdef.clone());
                            }
                            let _ = storage_guard.storage.remove_table(tdef.id);
                            let _ = storage_guard.storage.ensure_table(tdef.id);
                            for row in rows {
                                let _ = storage_guard.storage.insert_row(tdef.id, row);
                            }
                        }
                    }
                    tx_manager.active = None;
                    tx_manager.depth = 0;
                    tx_manager.xact_state = 0;
                    state
                        .table_locks
                        .lock()
                        .release_workspace_locks(session_id, workspace_slot, 0);
                    state.dirty_buffer.lock().clear_session(session_id);
                    ctx.session.dirty_buffer = None;
                    if session_options.cursor_close_on_commit {
                        ctx.session.cursors.clear();
                        *ctx.session.fetch_status = -1;
                    }
                    *workspace_slot = None;
                } else {
                    for (tdef, rows) in saved_table_vars {
                        if workspace.catalog.find_table("dbo", &tdef.name).is_none() {
                            workspace.catalog.register_table(tdef.clone());
                        }
                        let _ = workspace.storage.remove_table(tdef.id);
                        let _ = workspace.storage.ensure_table(tdef.id);
                        for row in rows {
                            let _ = workspace.storage.insert_row(tdef.id, row);
                        }
                    }
                    if let Some(ref sp_name) = savepoint {
                        state.wal_savepoint(tx_id, sp_name);
                    }
                    if let Some(ref active_tx) = tx_manager.active {
                        let keep = active_tx.write_set.len();
                        if workspace.write_tables.len() > keep {
                            let mut names: Vec<_> =
                                workspace.write_tables.iter().cloned().collect();
                            names.sort();
                            names.truncate(keep);
                            workspace.write_tables = names.into_iter().collect();
                        }
                        let keep_depth = active_tx.savepoints.len();
                        state.table_locks.lock().release_workspace_locks(
                            session_id,
                            workspace_slot,
                            keep_depth,
                        );
                    }
                }
            }
            journal.record(JournalEvent::Rollback { savepoint });
            Ok(None)
        }
        Statement::Transaction(TransactionStatement::Save(name)) => {
            let tx_id = tx_manager.active.as_ref().map(|tx| tx.id).unwrap_or(0);
            let workspace = workspace_slot.as_ref().ok_or_else(|| DbError::Custom {
                class: 16,
                number: 628,
                message: "Cannot issue SAVE TRANSACTION when there is no active transaction."
                    .to_string(),
            })?;
            let extra = ctx.create_snapshot(session_options);
            tx_manager.save(name.clone(), &workspace.catalog, &workspace.storage, &extra)?;
            state.wal_savepoint(tx_id, &name);
            journal.record(JournalEvent::Savepoint { name });
            Ok(None)
        }
        Statement::Session(SessionStatement::SetTransactionIsolationLevel(level)) => {
            tx_manager.set_isolation_level(level)?;
            journal.record(JournalEvent::SetIsolationLevel {
                isolation_level: level,
            });
            Ok(None)
        }
        _ => Err(DbError::Execution(
            "internal error while executing transaction statement".into(),
        )),
    }
}

pub(crate) fn force_xact_abort<C, S>(
    state: &SharedState<C, S>,
    session_id: SessionId,
    tx_manager: &mut TransactionManager<C, S, super::session::SessionSnapshot>,
    journal: &mut dyn Journal,
    workspace_slot: &mut Option<TxWorkspace<C, S>>,
    ctx: &mut super::context::ExecutionContext,
    session_options: &mut super::tooling::SessionOptions,
) where
    C: EngineCatalog,
    S: EngineStorage,
{
    if tx_manager.active.is_none() {
        return;
    }
    let tx_id = tx_manager.active.as_ref().map(|tx| tx.id).unwrap_or(0);
    if let Some(workspace) = workspace_slot.as_mut() {
        let mut extra = ctx.create_snapshot(session_options);
        let _ = tx_manager.rollback(
            None,
            &mut workspace.catalog,
            &mut workspace.storage,
            &mut extra,
        );
        ctx.restore_snapshot(extra, session_options);
    }
    state.wal_rollback(tx_id);
    state
        .table_locks
        .lock()
        .release_workspace_locks(session_id, workspace_slot, 0);
    state.dirty_buffer.lock().clear_session(session_id);
    if session_options.cursor_close_on_commit {
        ctx.session.cursors.clear();
        *ctx.session.fetch_status = -1;
    }
    *workspace_slot = None;
    tx_manager.active = None;
    tx_manager.depth = 0;
    tx_manager.commit_ts = state.storage.read().commit_ts;
    tx_manager.xact_state = 0;
    journal.record(JournalEvent::Rollback { savepoint: None });
}

pub(crate) fn register_read_tables<C, S>(
    workspace_slot: &mut Option<TxWorkspace<C, S>>,
    stmt: &Statement,
) {
    if let Some(workspace) = workspace_slot.as_mut() {
        for table in collect_read_tables(stmt) {
            workspace.read_tables.insert(table);
        }
    }
}

pub(crate) fn register_workspace_write_tables<C, S>(
    workspace_slot: &mut Option<TxWorkspace<C, S>>,
    stmt: &Statement,
) {
    if let Some(workspace) = workspace_slot.as_mut() {
        for table in collect_write_tables(stmt) {
            workspace.write_tables.insert(table);
        }
    }
}

pub(crate) fn register_write_intent<C, S>(
    tx_manager: &mut TransactionManager<C, S, super::session::SessionSnapshot>,
    journal: &mut dyn Journal,
    stmt: &Statement,
) where
    C: EngineCatalog,
    S: EngineStorage,
{
    if tx_manager.active.is_none() {
        return;
    }

    let (kind, table) = match stmt {
        Statement::Dml(DmlStatement::Insert(s)) => {
            (WriteIntentKind::Insert, Some(s.table.name.clone()))
        }
        Statement::Dml(DmlStatement::Update(s)) => {
            (WriteIntentKind::Update, Some(s.table.name.clone()))
        }
        Statement::Dml(DmlStatement::Delete(s)) => {
            (WriteIntentKind::Delete, Some(s.table.name.clone()))
        }
        Statement::Ddl(ddl) => match ddl.as_ref() {
            DdlStatement::CreateTable(s) => (WriteIntentKind::Ddl, Some(s.name.name.clone())),
            DdlStatement::DropTable(s) => (WriteIntentKind::Ddl, Some(s.name.name.clone())),
            DdlStatement::AlterTable(s) => (WriteIntentKind::Ddl, Some(s.table.name.clone())),
            DdlStatement::TruncateTable(s) => (WriteIntentKind::Ddl, Some(s.name.name.clone())),
            DdlStatement::CreateIndex(s) => (WriteIntentKind::Ddl, Some(s.table.name.clone())),
            DdlStatement::DropIndex(s) => (WriteIntentKind::Ddl, Some(s.table.name.clone())),
            DdlStatement::CreateSchema(_)
            | DdlStatement::DropSchema(_)
            | DdlStatement::AlterSchemaTransfer(_) => (WriteIntentKind::Ddl, None),
            _ => return,
        },
        _ => return,
    };

    tx_manager.register_write_intent(kind, table.clone());
    journal.record(JournalEvent::WriteIntent {
        kind: map_write_kind(kind),
        table,
    });
}

fn map_write_kind(kind: WriteIntentKind) -> WriteKind {
    match kind {
        WriteIntentKind::Insert => WriteKind::Insert,
        WriteIntentKind::Update => WriteKind::Update,
        WriteIntentKind::Delete => WriteKind::Delete,
        WriteIntentKind::Ddl => WriteKind::Ddl,
    }
}

/// Checks whether any row modified by `workspace_storage` (relative to `base_storage`)
/// was concurrently modified or deleted in `committed_storage` (relative to `base_storage`).
fn detect_snapshot_row_conflicts<C: EngineCatalog, S: EngineStorage>(
    catalog: &C,
    base_storage: &S,
    workspace_storage: &S,
    committed_storage: &S,
) -> bool {
    for tbl in catalog.get_tables() {
        let tid = tbl.id;
        let Ok(base_iter) = base_storage.scan_rows(tid) else {
            continue;
        };
        let Ok(ws_iter) = workspace_storage.scan_rows(tid) else {
            continue;
        };
        let Ok(cur_iter) = committed_storage.scan_rows(tid) else {
            continue;
        };
        let Ok(base_rows) = base_iter.collect::<Result<Vec<_>, _>>() else {
            continue;
        };
        let Ok(ws_rows) = ws_iter.collect::<Result<Vec<_>, _>>() else {
            continue;
        };
        let Ok(cur_rows) = cur_iter.collect::<Result<Vec<_>, _>>() else {
            continue;
        };
        let common = base_rows.len().min(ws_rows.len()).min(cur_rows.len());
        for i in 0..common {
            if ws_rows[i] != base_rows[i] && cur_rows[i] != base_rows[i] {
                return true;
            }
        }
    }
    false
}

use crate::error::DbError;
use crate::executor::cdc;
use crate::executor::context::ExecutionContext;
use crate::executor::database_catalog::current_database_name;
use crate::executor::result::QueryResult;
use crate::executor::script::ScriptExecutor;

use super::catalog_odbc::EvalArg;

fn pick_cdc_arg(args: &[EvalArg], pos: usize, name: &str) -> Option<String> {
    for arg in args {
        if let Some(ref n) = arg.name {
            if n.trim_start_matches('@').eq_ignore_ascii_case(name) {
                return arg.value.clone();
            }
        }
    }
    let positional: Vec<&EvalArg> = args.iter().filter(|a| a.name.is_none()).collect();
    positional.get(pos).and_then(|a| a.value.clone())
}

pub(super) fn execute_sp_cdc_enable_db(
    exec: &mut ScriptExecutor<'_>,
    ctx: &mut ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    let db_name = current_database_name(ctx).to_string();
    let _enabled = cdc::enable_db(exec.catalog, exec.storage, &db_name)?;
    Ok(QueryResult::default())
}

pub(super) fn execute_sp_cdc_disable_db(
    exec: &mut ScriptExecutor<'_>,
    ctx: &mut ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    let db_name = current_database_name(ctx).to_string();
    cdc::disable_db(exec.catalog, exec.storage, &db_name)?;
    Ok(QueryResult::default())
}

pub(super) fn execute_sp_cdc_enable_table(
    exec: &mut ScriptExecutor<'_>,
    named: &[EvalArg],
    ctx: &mut ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    let db_name = current_database_name(ctx).to_string();
    let source_schema = pick_cdc_arg(named, 0, "source_schema").ok_or_else(|| {
        DbError::Execution("sp_cdc_enable_table requires @source_schema".into())
    })?;
    let source_name = pick_cdc_arg(named, 1, "source_name").ok_or_else(|| {
        DbError::Execution("sp_cdc_enable_table requires @source_name".into())
    })?;
    let role_name = pick_cdc_arg(named, 2, "role_name");
    let capture_instance = pick_cdc_arg(named, 3, "capture_instance");
    let supports_net_changes = pick_cdc_arg(named, 4, "supports_net_changes")
        .map(|s| {
            let t = s.trim();
            t == "1" || t.eq_ignore_ascii_case("true")
        })
        .unwrap_or(true);
    let captured_column_list = pick_cdc_arg(named, 6, "captured_column_list");
    cdc::enable_table(
        exec.catalog,
        exec.storage,
        exec.clock,
        &db_name,
        &source_schema,
        &source_name,
        role_name.as_deref(),
        capture_instance.as_deref(),
        supports_net_changes,
        captured_column_list.as_deref(),
    )?;
    Ok(QueryResult::default())
}

pub(super) fn execute_sp_cdc_disable_table(
    exec: &mut ScriptExecutor<'_>,
    named: &[EvalArg],
    ctx: &mut ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    let db_name = current_database_name(ctx).to_string();
    let source_schema = pick_cdc_arg(named, 0, "source_schema").ok_or_else(|| {
        DbError::Execution("sp_cdc_disable_table requires @source_schema".into())
    })?;
    let source_name = pick_cdc_arg(named, 1, "source_name").ok_or_else(|| {
        DbError::Execution("sp_cdc_disable_table requires @source_name".into())
    })?;
    let capture_instance =
        pick_cdc_arg(named, 2, "capture_instance").unwrap_or_else(|| "all".to_string());
    cdc::disable_table(
        exec.catalog,
        exec.storage,
        &db_name,
        &source_schema,
        &source_name,
        &capture_instance,
    )?;
    Ok(QueryResult::default())
}

pub(super) fn execute_sp_cdc_help_change_data_capture(
    exec: &mut ScriptExecutor<'_>,
    named: &[EvalArg],
    ctx: &mut ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    let db_name = current_database_name(ctx).to_string();
    let filter_schema = pick_cdc_arg(named, 0, "source_schema");
    let filter_table = pick_cdc_arg(named, 1, "source_name");
    cdc::help_change_data_capture(
        exec.catalog,
        exec.storage,
        &db_name,
        filter_schema.as_deref(),
        filter_table.as_deref(),
    )
}

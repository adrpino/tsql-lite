use super::common::{lower_data_type, lower_expr, lower_object_name};
use super::dml::lower_select;
use super::lower_statement;
use crate::ast as executor_ast;
use crate::error::DbError;
use crate::parser::ast;

fn custom_type_object_name(dt: &ast::DataType) -> Option<executor_ast::ObjectName> {
    if let ast::DataType::Custom(raw) = dt {
        let parts: Vec<String> = raw
            .split('.')
            .map(|p| p.trim().trim_matches(&['[', ']'][..]).to_string())
            .filter(|p| !p.is_empty())
            .collect();
        if !parts.is_empty() {
            return Some(lower_object_name(parts));
        }
    }
    None
}

pub fn lower_procedural(
    proc: ast::ProceduralStatement,
) -> Result<executor_ast::Statement, DbError> {
    match proc {
        ast::ProceduralStatement::Declare(vars) => {
            if vars.len() == 1 {
                let var = match vars.into_iter().next() {
                    Some(var) => var,
                    None => {
                        return Err(DbError::Parse(
                            "DECLARE requires at least one variable".into(),
                        ))
                    }
                };
                let custom_type = custom_type_object_name(&var.data_type);
                Ok(executor_ast::Statement::Procedural(
                    executor_ast::statements::ProceduralStatement::Declare(Box::new(
                        executor_ast::statements::procedural::DeclareStmt {
                            name: var.name,
                            data_type: lower_data_type(var.data_type)?,
                            default: var.initial_value.map(lower_expr).transpose()?,
                            custom_type,
                        },
                    )),
                ))
            } else {
                let mut stmts = Vec::new();
                for var in vars {
                    let custom_type = custom_type_object_name(&var.data_type);
                    stmts.push(executor_ast::Statement::Procedural(
                        executor_ast::statements::ProceduralStatement::Declare(Box::new(
                            executor_ast::statements::procedural::DeclareStmt {
                                name: var.name,
                                data_type: lower_data_type(var.data_type)?,
                                default: var.initial_value.map(lower_expr).transpose()?,
                                custom_type,
                            },
                        )),
                    ));
                }
                Ok(executor_ast::Statement::Procedural(
                    executor_ast::statements::ProceduralStatement::BeginEnd(stmts),
                ))
            }
        }
        ast::ProceduralStatement::DeclareTableVar {
            name,
            columns,
            constraints,
        } => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::DeclareTableVar(Box::new(
                executor_ast::statements::procedural::DeclareTableVarStmt {
                    name,
                    columns: columns
                        .into_iter()
                        .map(super::ddl::lower_column_def)
                        .collect::<Result<Vec<_>, _>>()?,
                    table_constraints: constraints
                        .into_iter()
                        .map(super::ddl::lower_table_constraint)
                        .collect::<Result<Vec<_>, _>>()?,
                },
            )),
        )),
        ast::ProceduralStatement::Synonym { name, base_object } => {
            Ok(executor_ast::Statement::Ddl(Box::new(
                executor_ast::statements::DdlStatement::CreateSynonym(
                    executor_ast::statements::ddl::CreateSynonymStmt {
                        name: lower_object_name(name),
                        base_object: lower_object_name(base_object),
                    },
                ),
            )))
        }
        ast::ProceduralStatement::Sequence {
            name,
            data_type,
            start_with,
            increment_by,
            min_value,
            max_value,
            cycle,
        } => Ok(executor_ast::Statement::Ddl(Box::new(
            executor_ast::statements::DdlStatement::CreateSequence(
                executor_ast::statements::ddl::CreateSequenceStmt {
                    name: lower_object_name(name),
                    data_type: data_type
                        .map(lower_data_type)
                        .transpose()?
                        .unwrap_or(executor_ast::data_types::DataTypeSpec::BigInt),
                    start_value: start_with.unwrap_or(1),
                    increment: increment_by.unwrap_or(1),
                    minimum_value: min_value.unwrap_or(i64::MIN),
                    maximum_value: max_value.unwrap_or(i64::MAX),
                    is_cycling: cycle,
                },
            ),
        ))),
        ast::ProceduralStatement::DeclareCursor { name, query } => {
            Ok(executor_ast::Statement::Procedural(
                executor_ast::statements::ProceduralStatement::DeclareCursor(Box::new(
                    executor_ast::statements::procedural::DeclareCursorStmt {
                        name,
                        query: lower_select(*query)?,
                    },
                )),
            ))
        }
        ast::ProceduralStatement::Set { variable, expr } => {
            Ok(executor_ast::Statement::Procedural(
                executor_ast::statements::ProceduralStatement::Set(Box::new(
                    executor_ast::statements::procedural::SetStmt {
                        name: variable,
                        expr: lower_expr(expr)?,
                    },
                )),
            ))
        }
        ast::ProceduralStatement::If {
            condition,
            then_stmt,
            else_stmt,
        } => {
            let then_body = match lower_statement(*then_stmt)? {
                executor_ast::Statement::Procedural(
                    executor_ast::statements::ProceduralStatement::BeginEnd(stmts),
                ) => stmts,
                other => vec![other],
            };
            let else_body = match else_stmt {
                Some(s) => Some(match lower_statement(*s)? {
                    executor_ast::Statement::Procedural(
                        executor_ast::statements::ProceduralStatement::BeginEnd(stmts),
                    ) => stmts,
                    other => vec![other],
                }),
                None => None,
            };
            Ok(executor_ast::Statement::Procedural(
                executor_ast::statements::ProceduralStatement::If(Box::new(
                    executor_ast::statements::procedural::IfStmt {
                        condition: lower_expr(condition)?,
                        then_body,
                        else_body,
                    },
                )),
            ))
        }
        ast::ProceduralStatement::BeginEnd(stmts) => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::BeginEnd(
                stmts
                    .into_iter()
                    .map(lower_statement)
                    .collect::<Result<Vec<_>, _>>()?,
            ),
        )),
        ast::ProceduralStatement::While { condition, stmt } => {
            let body = match lower_statement(*stmt)? {
                executor_ast::Statement::Procedural(
                    executor_ast::statements::ProceduralStatement::BeginEnd(stmts),
                ) => stmts,
                other => vec![other],
            };
            Ok(executor_ast::Statement::Procedural(
                executor_ast::statements::ProceduralStatement::While(Box::new(
                    executor_ast::statements::procedural::WhileStmt {
                        condition: lower_expr(condition)?,
                        body,
                    },
                )),
            ))
        }
        ast::ProceduralStatement::Break => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::Break,
        )),
        ast::ProceduralStatement::Continue => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::Continue,
        )),
        ast::ProceduralStatement::Goto(label) => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::Goto(label),
        )),
        ast::ProceduralStatement::Label(label) => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::Label(label),
        )),
        ast::ProceduralStatement::WaitFor { is_time, expr } => {
            Ok(executor_ast::Statement::Procedural(
                executor_ast::statements::ProceduralStatement::WaitFor(Box::new(
                    executor_ast::WaitForStmt {
                        is_time,
                        expr: lower_expr(*expr)?,
                    },
                )),
            ))
        }
        ast::ProceduralStatement::Return(expr) => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::Return(
                expr.map(lower_expr).transpose()?,
            ),
        )),
        ast::ProceduralStatement::Print(expr) => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::Print(lower_expr(expr)?),
        )),
        ast::ProceduralStatement::Raiserror {
            message,
            severity,
            state,
            args,
        } => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::Raiserror(Box::new(
                executor_ast::statements::procedural::RaiserrorStmt {
                    message: lower_expr(message)?,
                    severity: lower_expr(severity)?,
                    state: lower_expr(state)?,
                    args: args
                        .into_iter()
                        .map(lower_expr)
                        .collect::<Result<Vec<_>, _>>()?,
                },
            )),
        )),
        ast::ProceduralStatement::Throw {
            error_number,
            message,
            state,
        } => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::Throw(Box::new(
                executor_ast::statements::procedural::ThrowStmt {
                    error_number: error_number.map(lower_expr).transpose()?,
                    message: message.map(lower_expr).transpose()?,
                    state: state.map(lower_expr).transpose()?,
                },
            )),
        )),
        ast::ProceduralStatement::TryCatch {
            try_body,
            catch_body,
        } => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::TryCatch(Box::new(
                executor_ast::statements::procedural::TryCatchStmt {
                    try_body: try_body
                        .into_iter()
                        .map(lower_statement)
                        .collect::<Result<Vec<_>, _>>()?,
                    catch_body: catch_body
                        .into_iter()
                        .map(lower_statement)
                        .collect::<Result<Vec<_>, _>>()?,
                },
            )),
        )),
        ast::ProceduralStatement::ExecDynamic {
            sql_expr,
            result_sets,
        } => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::ExecDynamic(Box::new(
                executor_ast::statements::procedural::ExecStmt {
                    sql_expr: lower_expr(sql_expr)?,
                    result_sets: result_sets.map(lower_result_sets).transpose()?,
                },
            )),
        )),
        ast::ProceduralStatement::ExecProcedure {
            return_variable,
            name,
            args,
            result_sets,
        } => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::ExecProcedure(Box::new(
                executor_ast::statements::procedural::ExecProcedureStmt {
                    return_variable,
                    name: lower_object_name(name),
                    args: args
                        .into_iter()
                        .map(lower_exec_arg)
                        .collect::<Result<Vec<_>, _>>()?,
                    result_sets: result_sets.map(lower_result_sets).transpose()?,
                },
            )),
        )),
        ast::ProceduralStatement::SpExecuteSql {
            sql_expr,
            params_def,
            args,
            result_sets,
        } => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::SpExecuteSql(Box::new(
                executor_ast::statements::procedural::SpExecuteSqlStmt {
                    sql_expr: lower_expr(sql_expr)?,
                    params_def: params_def.map(lower_expr).transpose()?,
                    args: args
                        .into_iter()
                        .map(lower_exec_arg)
                        .collect::<Result<Vec<_>, _>>()?,
                    result_sets: result_sets.map(lower_result_sets).transpose()?,
                },
            )),
        )),
        ast::ProceduralStatement::DbccCheckIdent {
            table,
            reseed,
            new_reseed_value,
        } => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::DbccCheckIdent(Box::new(
                executor_ast::statements::procedural::DbccCheckIdentStmt {
                    table: lower_expr(table)?,
                    reseed,
                    new_reseed_value: new_reseed_value.map(lower_expr).transpose()?,
                },
            )),
        )),
        ast::ProceduralStatement::DbccShrinkFile {
            file,
            target_size,
            no_infomsgs,
        } => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::DbccShrinkFile(Box::new(
                executor_ast::statements::procedural::DbccShrinkFileStmt {
                    file: lower_expr(file)?,
                    target_size: target_size.map(lower_expr).transpose()?,
                    no_infomsgs,
                },
            )),
        )),
        ast::ProceduralStatement::BackupDatabase {
            database,
            database_is_var,
            disk_path,
            differential,
            compression,
            checksum,
            init,
            format,
            copy_only,
            name,
            description,
        } => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::BackupDatabase(Box::new(
                executor_ast::statements::procedural::BackupDatabaseStmt {
                    database: if database_is_var {
                        executor_ast::statements::procedural::DbNameTarget::Variable(database)
                    } else {
                        executor_ast::statements::procedural::DbNameTarget::Literal(database)
                    },
                    disk_path: lower_expr(disk_path)?,
                    differential,
                    compression,
                    checksum,
                    init,
                    format,
                    copy_only,
                    name: name.map(lower_expr).transpose()?,
                    description: description.map(lower_expr).transpose()?,
                },
            )),
        )),
        ast::ProceduralStatement::RestoreDatabase {
            database,
            database_is_var,
            disk_path,
            replace,
            recovery,
            checksum,
            file_number,
            moves,
        } => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::RestoreDatabase(Box::new(
                executor_ast::statements::procedural::RestoreDatabaseStmt {
                    database: if database_is_var {
                        executor_ast::statements::procedural::DbNameTarget::Variable(database)
                    } else {
                        executor_ast::statements::procedural::DbNameTarget::Literal(database)
                    },
                    disk_path: disk_path.map(lower_expr).transpose()?,
                    replace,
                    recovery,
                    checksum,
                    file_number: file_number.map(lower_expr).transpose()?,
                    moves: moves
                        .into_iter()
                        .map(|(l, p)| {
                            Ok(executor_ast::statements::procedural::RestoreMoveClause {
                                logical_name: lower_expr(l)?,
                                physical_name: lower_expr(p)?,
                            })
                        })
                        .collect::<Result<Vec<_>, DbError>>()?,
                },
            )),
        )),
        ast::ProceduralStatement::RestoreInspect {
            kind,
            disk_path,
            checksum,
            file_number,
        } => Ok(executor_ast::Statement::Procedural(
            executor_ast::statements::ProceduralStatement::RestoreInspect(Box::new(
                executor_ast::statements::procedural::RestoreInspectStmt {
                    kind,
                    disk_path: lower_expr(disk_path)?,
                    checksum,
                    file_number: file_number.map(lower_expr).transpose()?,
                },
            )),
        )),
    }
}

pub fn lower_transaction(
    txn: ast::TransactionStatement,
) -> Result<executor_ast::Statement, DbError> {
    match txn {
        ast::TransactionStatement::Begin(name) => Ok(executor_ast::Statement::Transaction(
            executor_ast::statements::TransactionStatement::Begin(name),
        )),
        ast::TransactionStatement::Commit(name) => Ok(executor_ast::Statement::Transaction(
            executor_ast::statements::TransactionStatement::Commit(name),
        )),
        ast::TransactionStatement::Rollback(name) => Ok(executor_ast::Statement::Transaction(
            executor_ast::statements::TransactionStatement::Rollback(name),
        )),
        ast::TransactionStatement::Save(name) => Ok(executor_ast::Statement::Transaction(
            executor_ast::statements::TransactionStatement::Save(name),
        )),
    }
}

pub fn lower_cursor(cursor: ast::CursorStatement) -> Result<executor_ast::Statement, DbError> {
    match cursor {
        ast::CursorStatement::Open(name) => Ok(executor_ast::Statement::Cursor(
            executor_ast::statements::CursorStatement::OpenCursor(name),
        )),
        ast::CursorStatement::Fetch {
            name,
            direction,
            into_vars,
        } => Ok(executor_ast::Statement::Cursor(
            executor_ast::statements::CursorStatement::FetchCursor(Box::new(
                executor_ast::statements::procedural::FetchCursorStmt {
                    name,
                    direction: lower_fetch_direction(direction)?,
                    into: into_vars,
                },
            )),
        )),
        ast::CursorStatement::Close(name) => Ok(executor_ast::Statement::Cursor(
            executor_ast::statements::CursorStatement::CloseCursor(name),
        )),
        ast::CursorStatement::Deallocate(name) => Ok(executor_ast::Statement::Cursor(
            executor_ast::statements::CursorStatement::DeallocateCursor(name),
        )),
    }
}

pub fn lower_session(session: ast::SessionStatement) -> Result<executor_ast::Statement, DbError> {
    match session {
        ast::SessionStatement::SetTransactionIsolationLevel(iso) => {
            Ok(executor_ast::Statement::Session(
                executor_ast::statements::SessionStatement::SetTransactionIsolationLevel(
                    match iso {
                        ast::IsolationLevel::ReadUncommitted => {
                            executor_ast::IsolationLevel::ReadUncommitted
                        }
                        ast::IsolationLevel::ReadCommitted => {
                            executor_ast::IsolationLevel::ReadCommitted
                        }
                        ast::IsolationLevel::RepeatableRead => {
                            executor_ast::IsolationLevel::RepeatableRead
                        }
                        ast::IsolationLevel::Serializable => {
                            executor_ast::IsolationLevel::Serializable
                        }
                        ast::IsolationLevel::Snapshot => executor_ast::IsolationLevel::Snapshot,
                    },
                ),
            ))
        }
        ast::SessionStatement::UseDatabase(database) => Ok(executor_ast::Statement::Session(
            executor_ast::statements::SessionStatement::UseDatabase(database),
        )),
        ast::SessionStatement::SetOption { option, value } => Ok(executor_ast::Statement::Session(
            executor_ast::statements::SessionStatement::SetOption(
                executor_ast::statements::procedural::SetOptionStmt {
                    option: match option {
                        ast::SessionOption::AnsiNulls => executor_ast::SessionOption::AnsiNulls,
                        ast::SessionOption::QuotedIdentifier => {
                            executor_ast::SessionOption::QuotedIdentifier
                        }
                        ast::SessionOption::NoCount => executor_ast::SessionOption::NoCount,
                        ast::SessionOption::XactAbort => executor_ast::SessionOption::XactAbort,
                        ast::SessionOption::FmtOnly => executor_ast::SessionOption::FmtOnly,
                        ast::SessionOption::NoExec => executor_ast::SessionOption::NoExec,
                        ast::SessionOption::DateFirst => executor_ast::SessionOption::DateFirst,
                        ast::SessionOption::Language => executor_ast::SessionOption::Language,
                        ast::SessionOption::DateFormat => executor_ast::SessionOption::DateFormat,
                        ast::SessionOption::LockTimeout => executor_ast::SessionOption::LockTimeout,
                        ast::SessionOption::RowCount => executor_ast::SessionOption::RowCount,
                        ast::SessionOption::TextSize => executor_ast::SessionOption::TextSize,
                        ast::SessionOption::ConcatNullYieldsNull => {
                            executor_ast::SessionOption::ConcatNullYieldsNull
                        }
                        ast::SessionOption::ArithAbort => executor_ast::SessionOption::ArithAbort,
                        ast::SessionOption::QueryGovernorCostLimit => {
                            executor_ast::SessionOption::QueryGovernorCostLimit
                        }
                        ast::SessionOption::DeadlockPriority => {
                            executor_ast::SessionOption::DeadlockPriority
                        }
                        ast::SessionOption::AnsiNullDfltOn => {
                            executor_ast::SessionOption::AnsiNullDfltOn
                        }
                        ast::SessionOption::AnsiPadding => executor_ast::SessionOption::AnsiPadding,
                        ast::SessionOption::AnsiWarnings => {
                            executor_ast::SessionOption::AnsiWarnings
                        }
                        ast::SessionOption::CursorCloseOnCommit => {
                            executor_ast::SessionOption::CursorCloseOnCommit
                        }
                        ast::SessionOption::ImplicitTransactions => {
                            executor_ast::SessionOption::ImplicitTransactions
                        }
                        ast::SessionOption::StatisticsIo => {
                            executor_ast::SessionOption::StatisticsIo
                        }
                        ast::SessionOption::StatisticsTime => {
                            executor_ast::SessionOption::StatisticsTime
                        }
                        ast::SessionOption::ShowplanAll => executor_ast::SessionOption::ShowplanAll,
                        ast::SessionOption::ShowplanXml => executor_ast::SessionOption::ShowplanXml,
                        ast::SessionOption::StatisticsXml => {
                            executor_ast::SessionOption::StatisticsXml
                        }
                        ast::SessionOption::AnsiDefaults => {
                            executor_ast::SessionOption::AnsiDefaults
                        }
                        ast::SessionOption::Unsupported(v) => {
                            executor_ast::SessionOption::Unsupported(v)
                        }
                    },
                    value: match value {
                        ast::SessionOptionValue::Bool(v) => {
                            executor_ast::SessionOptionValue::Bool(v)
                        }
                        ast::SessionOptionValue::Int(v) => executor_ast::SessionOptionValue::Int(v),
                        ast::SessionOptionValue::Text(v) => {
                            executor_ast::SessionOptionValue::Text(v)
                        }
                    },
                },
            ),
        )),
        ast::SessionStatement::SetIdentityInsert { table, on } => {
            Ok(executor_ast::Statement::Session(
                executor_ast::statements::SessionStatement::SetIdentityInsert(Box::new(
                    executor_ast::statements::SetIdentityInsertStmt {
                        table: lower_object_name(table),
                        on,
                    },
                )),
            ))
        }
        ast::SessionStatement::SetContextInfo(expr) => Ok(executor_ast::Statement::Session(
            executor_ast::statements::SessionStatement::SetContextInfo(lower_expr(expr)?),
        )),
        ast::SessionStatement::ExecuteAs(principal) => Ok(executor_ast::Statement::Session(
            executor_ast::statements::SessionStatement::ExecuteAs(principal),
        )),
        ast::SessionStatement::Revert => Ok(executor_ast::Statement::Session(
            executor_ast::statements::SessionStatement::Revert,
        )),
        ast::SessionStatement::Checkpoint => Ok(executor_ast::Statement::Session(
            executor_ast::statements::SessionStatement::Checkpoint,
        )),
    }
}

pub fn lower_exec_arg(
    a: ast::ExecArg,
) -> Result<executor_ast::statements::procedural::ExecArgument, DbError> {
    Ok(executor_ast::statements::procedural::ExecArgument {
        name: a.name,
        expr: lower_expr(a.expr)?,
        is_output: a.is_output,
    })
}

pub fn lower_result_sets(
    rs: ast::statements::other::ResultSetsClause,
) -> Result<executor_ast::statements::procedural::ExecResultSets, DbError> {
    use ast::statements::other::{ResultSetDef, ResultSetsClause};
    use executor_ast::statements::procedural::{
        ExecResultSets, ResultSetColumnSpec, ResultSetDefinition,
    };
    match rs {
        ResultSetsClause::Undefined => Ok(ExecResultSets::Undefined),
        ResultSetsClause::None => Ok(ExecResultSets::None),
        ResultSetsClause::Definitions(defs) => {
            let mut out = Vec::with_capacity(defs.len());
            for def in defs {
                match def {
                    ResultSetDef::Columns(cols) => {
                        let lowered_cols = cols
                            .into_iter()
                            .map(|c| {
                                Ok(ResultSetColumnSpec {
                                    name: c.name,
                                    data_type: lower_data_type(c.data_type)?,
                                    nullable: c.nullable,
                                })
                            })
                            .collect::<Result<Vec<_>, DbError>>()?;
                        out.push(ResultSetDefinition::Columns(lowered_cols));
                    }
                    ResultSetDef::AsObject(name) => {
                        out.push(ResultSetDefinition::AsObject(lower_object_name(name)));
                    }
                    ResultSetDef::AsType(name) => {
                        out.push(ResultSetDefinition::AsType(lower_object_name(name)));
                    }
                    ResultSetDef::AsForXml => out.push(ResultSetDefinition::AsForXml),
                }
            }
            Ok(ExecResultSets::Definitions(out))
        }
    }
}

pub fn lower_fetch_direction(
    d: ast::FetchDirection,
) -> Result<executor_ast::statements::procedural::FetchDirection, DbError> {
    match d {
        ast::FetchDirection::Next => Ok(executor_ast::statements::procedural::FetchDirection::Next),
        ast::FetchDirection::Prior => {
            Ok(executor_ast::statements::procedural::FetchDirection::Prior)
        }
        ast::FetchDirection::First => {
            Ok(executor_ast::statements::procedural::FetchDirection::First)
        }
        ast::FetchDirection::Last => Ok(executor_ast::statements::procedural::FetchDirection::Last),
        ast::FetchDirection::Absolute(expr) => {
            Ok(executor_ast::statements::procedural::FetchDirection::Absolute(lower_expr(expr)?))
        }
        ast::FetchDirection::Relative(expr) => {
            Ok(executor_ast::statements::procedural::FetchDirection::Relative(lower_expr(expr)?))
        }
    }
}

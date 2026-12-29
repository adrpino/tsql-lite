use crate::error::DbError;
use crate::executor::context::ExecutionContext;
use crate::executor::metadata::{type_max_length, type_name};
use crate::executor::result::QueryResult;
use crate::executor::script::ScriptExecutor;
use crate::types::{DataType, Value};

pub(crate) fn execute_sp_help(
    exec: &mut ScriptExecutor<'_>,
    args: &[String],
) -> Result<QueryResult, DbError> {
    if args.is_empty() {
        let mut rows = Vec::new();
        for t in exec.catalog.get_tables() {
            rows.push(vec![
                Value::VarChar(t.name.clone()),
                Value::VarChar("dbo".into()),
                Value::VarChar("user table".into()),
                Value::VarChar(String::new()),
            ]);
        }
        for v in exec.catalog.get_views() {
            rows.push(vec![
                Value::VarChar(v.name.clone()),
                Value::VarChar("dbo".into()),
                Value::VarChar("view".into()),
                Value::VarChar(String::new()),
            ]);
        }
        for r in exec.catalog.get_routines() {
            let kind_str = match &r.kind {
                crate::catalog::RoutineKind::Procedure { .. } => "stored procedure",
                crate::catalog::RoutineKind::Function { .. } => "function",
            };
            rows.push(vec![
                Value::VarChar(r.name.clone()),
                Value::VarChar("dbo".into()),
                Value::VarChar(kind_str.into()),
                Value::VarChar(String::new()),
            ]);
        }
        Ok(QueryResult {
            columns: vec![
                "Name".into(),
                "Owner".into(),
                "Object_type".into(),
                "Created_datetime".into(),
            ],
            column_types: vec![
                DataType::NVarChar { max_len: 128 },
                DataType::NVarChar { max_len: 128 },
                DataType::NVarChar { max_len: 128 },
                DataType::NVarChar { max_len: 128 },
            ],
            column_nullabilities: vec![false, false, false, true],
            rows,
            ..Default::default()
        })
    } else {
        let table_name = &args[0];
        let table = exec
            .catalog
            .find_table("dbo", table_name)
            .ok_or_else(|| DbError::object_not_found(format!("object '{}'", table_name)))?;
        let rows: Vec<Vec<Value>> = table
            .columns
            .iter()
            .map(|c| {
                vec![
                    Value::VarChar(c.name.clone()),
                    Value::VarChar(type_name(&c.data_type)),
                    Value::VarChar(
                        if c.computed_expr.is_some() {
                            "yes"
                        } else {
                            "no"
                        }
                        .into(),
                    ),
                    Value::Int(type_max_length(&c.data_type) as i32),
                    Value::VarChar(if c.nullable { "yes" } else { "no" }.into()),
                ]
            })
            .collect();
        Ok(QueryResult {
            columns: vec![
                "Column_name".into(),
                "Type".into(),
                "Computed".into(),
                "Length".into(),
                "Nullable".into(),
            ],
            column_types: vec![
                DataType::NVarChar { max_len: 128 },
                DataType::NVarChar { max_len: 128 },
                DataType::NVarChar { max_len: 3 },
                DataType::Int,
                DataType::NVarChar { max_len: 3 },
            ],
            column_nullabilities: vec![false, false, false, false, false],
            rows,
            ..Default::default()
        })
    }
}

pub(crate) fn execute_sp_helptext(
    exec: &mut ScriptExecutor<'_>,
    args: &[String],
) -> Result<QueryResult, DbError> {
    if args.is_empty() {
        return Err(DbError::Execution(
            "sp_helptext requires 1 argument: object name".into(),
        ));
    }
    let raw_obj = args[0].trim();
    let (schema, obj_name) = if let Some((s, n)) = raw_obj.split_once('.') {
        (
            s.trim().trim_matches(['[', ']']),
            n.trim().trim_matches(['[', ']']),
        )
    } else {
        ("dbo", raw_obj.trim_matches(['[', ']']))
    };

    if let Some(view) = exec.catalog.find_view(schema, obj_name) {
        let text = if !view.definition_sql.is_empty() {
            view.definition_sql.clone()
        } else {
            crate::executor::tooling::format_view_definition(view)
        };
        return Ok(QueryResult {
            columns: vec!["Text".into()],
            column_types: vec![DataType::NVarChar { max_len: 4000 }],
            column_nullabilities: vec![false],
            rows: vec![vec![Value::NVarChar(text)]],
            ..Default::default()
        });
    }

    if let Some(routine) = exec.catalog.find_routine(schema, obj_name).cloned() {
        let text = if !routine.definition_sql.is_empty() {
            routine.definition_sql.clone()
        } else {
            crate::executor::tooling::format_routine_definition(&routine)
        };
        return Ok(QueryResult {
            columns: vec!["Text".into()],
            column_types: vec![DataType::NVarChar { max_len: 4000 }],
            column_nullabilities: vec![false],
            rows: vec![vec![Value::NVarChar(text)]],
            ..Default::default()
        });
    }

    if let Some(trigger) =
        exec.catalog.get_triggers().into_iter().find(|t| {
            t.schema.eq_ignore_ascii_case(schema) && t.name.eq_ignore_ascii_case(obj_name)
        })
    {
        let text = if !trigger.definition_sql.is_empty() {
            trigger.definition_sql.clone()
        } else {
            crate::executor::tooling::format_trigger_definition(trigger)
        };
        return Ok(QueryResult {
            columns: vec!["Text".into()],
            column_types: vec![DataType::NVarChar { max_len: 4000 }],
            column_nullabilities: vec![false],
            rows: vec![vec![Value::NVarChar(text)]],
            ..Default::default()
        });
    }

    Err(DbError::object_not_found(format!(
        "object '{}' does not exist or is not a valid object for sp_helptext",
        raw_obj
    )))
}

pub(crate) fn execute_sp_columns(
    exec: &mut ScriptExecutor<'_>,
    args: &[String],
) -> Result<QueryResult, DbError> {
    if args.is_empty() {
        return Err(DbError::Execution(
            "sp_columns requires 1 argument: table name".into(),
        ));
    }
    let table_name = &args[0];
    let table = exec
        .catalog
        .find_table("dbo", table_name)
        .ok_or_else(|| DbError::object_not_found(format!("table '{}'", table_name)))?;

    let rows: Vec<Vec<Value>> = table
        .columns
        .iter()
        .map(|c| {
            let tn = type_name(&c.data_type);
            let max_len = type_max_length(&c.data_type);
            let (precision, scale) = match &c.data_type {
                DataType::Decimal { precision, scale } => (*precision as i32, *scale as i32),
                _ => (0, 0),
            };
            vec![
                Value::VarChar(c.name.clone()),
                Value::Int(crate::executor::metadata::system_type_id(&c.data_type)),
                Value::VarChar(tn),
                Value::Int(precision),
                Value::Int(max_len as i32),
                Value::Int(scale),
                Value::Int(if c.nullable { 1 } else { 0 }),
            ]
        })
        .collect();

    Ok(QueryResult {
        columns: vec![
            "COLUMN_NAME".into(),
            "DATA_TYPE".into(),
            "TYPE_NAME".into(),
            "PRECISION".into(),
            "LENGTH".into(),
            "SCALE".into(),
            "NULLABLE".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 },
            DataType::Int,
            DataType::NVarChar { max_len: 128 },
            DataType::Int,
            DataType::Int,
            DataType::Int,
            DataType::Int,
        ],
        column_nullabilities: vec![false, false, false, true, true, true, false],
        rows,
        ..Default::default()
    })
}

pub(crate) fn build_helpfile_result(
    catalog: &dyn crate::catalog::Catalog,
    db_name: &str,
) -> QueryResult {
    let files = catalog.get_database_files(db_name);
    let is_master = db_name.eq_ignore_ascii_case("master");
    let rows = files
        .into_iter()
        .map(|f| {
            let is_log = f.file_type.eq_ignore_ascii_case("L");
            let filegroup = if is_log {
                Value::Null
            } else {
                Value::NVarChar(f.filegroup_name.unwrap_or_else(|| "PRIMARY".to_string()))
            };
            let size = format!("{} KB", f.size_bytes / 1024);
            let maxsize = if !is_log || f.max_size_bytes <= 0 || f.max_size_bytes >= 35_000_000_000_000
            {
                "Unlimited".to_string()
            } else {
                format!("{} KB", f.max_size_bytes / 1024)
            };
            let growth = if is_master { "10%" } else { "65536 KB" };
            let usage = if is_log { "log only" } else { "data only" };
            vec![
                Value::NVarChar(f.logical_name),
                Value::SmallInt(f.file_id as i16),
                Value::NVarChar(f.physical_name),
                filegroup,
                Value::NVarChar(size),
                Value::NVarChar(maxsize),
                Value::NVarChar(growth.to_string()),
                Value::VarChar(usage.to_string()),
            ]
        })
        .collect();
    QueryResult {
        columns: vec![
            "name".into(),
            "fileid".into(),
            "filename".into(),
            "filegroup".into(),
            "size".into(),
            "maxsize".into(),
            "growth".into(),
            "usage".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 },
            DataType::SmallInt,
            DataType::NVarChar { max_len: 260 },
            DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 18 },
            DataType::NVarChar { max_len: 18 },
            DataType::NVarChar { max_len: 18 },
            DataType::VarChar { max_len: 9 },
        ],
        column_nullabilities: vec![false, false, false, true, false, false, false, false],
        rows,
        ..Default::default()
    }
}

pub(crate) fn execute_sp_helpdb(
    exec: &mut ScriptExecutor<'_>,
    args: &[String],
    ctx: &mut ExecutionContext<'_>,
    sql_version: crate::version::SqlServerVersion,
) -> Result<QueryResult, DbError> {
    let mut rows = Vec::new();
    let filter_name = args.first();
    let db_version = sql_version.internal_db_version();

    let mut dbs = crate::executor::database_catalog::all_databases(exec.catalog);
    dbs.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));

    let mut matched_single_db: Option<String> = None;
    for db in dbs {
        if let Some(name) = filter_name {
            if !db.name.eq_ignore_ascii_case(name) {
                continue;
            }
            matched_single_db = Some(db.name.clone());
        }
        let total_bytes: i64 = exec
            .catalog
            .get_database_files(&db.name)
            .into_iter()
            .map(|f| f.size_bytes.max(0))
            .sum();
        let db_size = format!("{:>10.2} MB", total_bytes as f64 / (1024.0 * 1024.0));
        let state_desc = match db.state {
            1 => "RESTORING",
            _ => "ONLINE",
        };
        let updateability = if db.is_read_only {
            "READ_ONLY"
        } else {
            "READ_WRITE"
        };
        let user_access = match db.user_access {
            1 => "SINGLE_USER",
            2 => "RESTRICTED_USER",
            _ => "MULTI_USER",
        };
        let status = format!(
            "Status={state_desc}, Updateability={updateability}, UserAccess={user_access}, Recovery={}, Version={db_version}, Collation=SQL_Latin1_General_CP1_CI_AS, SQLSortOrder=52, IsAutoCreateStatistics, IsAutoUpdateStatistics",
            db.recovery_model
        );
        rows.push(vec![
            Value::NVarChar(db.name),
            Value::NVarChar(db_size),       // db_size
            Value::NVarChar("sa".into()),   // owner
            Value::Int(db.id),              // dbid
            Value::NVarChar("2025-01-01 00:00:00".into()), // created
            Value::NVarChar(status),        // status
            Value::TinyInt(db.compatibility_level), // compatibility_level
        ]);
    }
    let summary = QueryResult {
        columns: vec![
            "name".into(),
            "db_size".into(),
            "owner".into(),
            "dbid".into(),
            "created".into(),
            "status".into(),
            "compatibility_level".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 13 },
            DataType::NVarChar { max_len: 128 },
            DataType::Int,
            DataType::NVarChar { max_len: 18 },
            DataType::NVarChar { max_len: 600 },
            DataType::TinyInt,
        ],
        column_nullabilities: vec![false, true, true, false, false, true, false],
        rows,
        ..Default::default()
    };

    // Match SQL Server: single-database `sp_helpdb N'<db>'` also emits `EXEC sys.sp_helpfile`.
    if let Some(target_db) = matched_single_db {
        if let Some(ref sink) = ctx.frame.result_set_sink {
            let files_res = build_helpfile_result(exec.catalog, &target_db);
            let mut guard = sink.lock();
            guard.push(summary.clone());
            guard.push(files_res);
        }
    }

    Ok(summary)
}

pub(crate) fn execute_sp_helpindex(
    exec: &mut ScriptExecutor<'_>,
    args: &[String],
) -> Result<QueryResult, DbError> {
    if args.is_empty() {
        return Err(DbError::Execution(
            "sp_helpindex requires 1 argument: table name".into(),
        ));
    }
    let table_name_raw = &args[0];
    let parts: Vec<&str> = table_name_raw.rsplitn(2, '.').collect();
    let (schema, table_name) = if parts.len() == 2 {
        (parts[1], parts[0])
    } else {
        ("dbo", parts[0])
    };

    let table = exec
        .catalog
        .find_table(schema, table_name)
        .ok_or_else(|| DbError::object_not_found(format!("table '{}.{}'", schema, table_name)))?;

    let indexes = exec.catalog.get_indexes();
    let table_indexes: Vec<_> = indexes
        .iter()
        .filter(|idx| idx.table_id == table.id)
        .collect();

    let mut rows = Vec::new();
    for idx in table_indexes {
        let mut desc = Vec::new();
        if idx.is_clustered {
            desc.push("clustered");
        } else {
            desc.push("nonclustered");
        }
        if idx.is_unique {
            desc.push("unique");
        }
        desc.push("located on PRIMARY");

        let column_names: Vec<String> = idx
            .column_ids
            .iter()
            .map(|&cid| {
                table
                    .columns
                    .iter()
                    .find(|c| c.id == cid)
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| "unknown".to_string())
            })
            .collect();

        rows.push(vec![
            Value::NVarChar(idx.name.clone()),
            Value::NVarChar(desc.join(", ")),
            Value::NVarChar(column_names.join(", ")),
        ]);
    }

    Ok(QueryResult {
        columns: vec![
            "index_name".into(),
            "index_description".into(),
            "index_keys".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 256 },
            DataType::NVarChar { max_len: 2048 },
        ],
        column_nullabilities: vec![false, false, false],
        rows,
        ..Default::default()
    })
}

pub(crate) fn execute_sp_helpconstraint(
    exec: &mut ScriptExecutor<'_>,
    args: &[String],
) -> Result<QueryResult, DbError> {
    if args.is_empty() {
        return Err(DbError::Execution(
            "sp_helpconstraint requires 1 argument: @objname".into(),
        ));
    }
    let objname = &args[0];
    let parts: Vec<&str> = objname.splitn(2, '.').collect();
    let (schema, table_name) = if parts.len() == 2 {
        (parts[0], parts[1])
    } else {
        ("dbo", parts[0])
    };

    let table = exec
        .catalog
        .find_table(schema, table_name)
        .ok_or_else(|| DbError::object_not_found(format!("table '{}'", table_name)))?;

    let mut rows = Vec::new();

    // Check constraints
    for ck in &table.check_constraints {
        rows.push(vec![
            Value::NVarChar("Check".into()),
            Value::NVarChar(ck.name.clone()),
            Value::NVarChar(format!(
                "CHECK {}",
                crate::executor::tooling::formatting::format_expr(&ck.expr)
            )),
        ]);
    }

    // Foreign keys
    for fk in &table.foreign_keys {
        rows.push(vec![
            Value::NVarChar("Foreign Key".into()),
            Value::NVarChar(fk.name.clone()),
            Value::NVarChar(format!(
                "REFERENCES {}.{} ({})",
                fk.referenced_table.schema.as_deref().unwrap_or("dbo"),
                fk.referenced_table.name,
                fk.referenced_columns.join(", ")
            )),
        ]);
    }

    Ok(QueryResult {
        columns: vec![
            "constraint_type".into(),
            "constraint_name".into(),
            "constraint_keys".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 2048 },
        ],
        column_nullabilities: vec![false, false, false],
        rows,
        ..Default::default()
    })
}

#[allow(dead_code)]
pub(crate) fn execute_sp_tables(exec: &mut ScriptExecutor<'_>) -> Result<QueryResult, DbError> {
    let rows: Vec<Vec<Value>> = exec
        .catalog
        .get_tables()
        .iter()
        .map(|t| {
            vec![
                Value::VarChar("tsql_lite".into()),
                Value::VarChar("dbo".into()),
                Value::VarChar(t.name.clone()),
                Value::VarChar("TABLE".into()),
            ]
        })
        .collect();

    Ok(QueryResult {
        columns: vec![
            "TABLE_QUALIFIER".into(),
            "TABLE_OWNER".into(),
            "TABLE_NAME".into(),
            "TABLE_TYPE".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 },
        ],
        column_nullabilities: vec![false, false, false, false],
        rows,
        ..Default::default()
    })
}

pub(crate) fn execute_sp_tablecollations_100(
    exec: &mut ScriptExecutor<'_>,
    args: &[String],
    ctx: &ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    let raw = args.first().map(|s| s.as_str()).unwrap_or_default();
    let parts: Vec<String> = raw
        .split('.')
        .map(|p| {
            p.trim()
                .trim_matches(|c| c == '[' || c == ']' || c == '"')
                .to_string()
        })
        .filter(|p| !p.is_empty())
        .collect();
    let (schema, table_name) = match parts.len() {
        0 => ("dbo".to_string(), String::new()),
        1 => ("dbo".to_string(), parts[0].clone()),
        _ => (
            parts[parts.len() - 2].clone(),
            parts[parts.len() - 1].clone(),
        ),
    };

    let active_db = ctx.metadata.database.as_deref().unwrap_or("master");
    let scoped_schema = crate::executor::database_catalog::resolve_effective_schema(
        None,
        &schema,
        active_db,
        exec.catalog,
    );
    let table_opt = exec
        .catalog
        .find_table(&scoped_schema, &table_name)
        .or_else(|| exec.catalog.find_table(&schema, &table_name));

    let default_collation = vec![0x09u8, 0x04, 0x00, 0x00, 0x00];
    let mut rows = Vec::new();
    if let Some(table) = table_opt {
        for (idx, col) in table.columns.iter().enumerate() {
            let is_char = matches!(
                col.data_type,
                DataType::Char { .. }
                    | DataType::VarChar { .. }
                    | DataType::NChar { .. }
                    | DataType::NVarChar { .. }
            );
            let (coll_val, coll_name) = if is_char {
                (
                    Value::VarBinary(default_collation.clone()),
                    Value::NVarChar("SQL_Latin1_General_CP1_CI_AS".into()),
                )
            } else {
                (Value::Null, Value::Null)
            };
            rows.push(vec![
                Value::Int((idx + 1) as i32),
                Value::NVarChar(col.name.clone()),
                coll_val,
                coll_name,
            ]);
        }
    }

    Ok(QueryResult {
        columns: vec![
            "colid".into(),
            "name".into(),
            "tds_collation".into(),
            "collation_name".into(),
        ],
        column_types: vec![
            DataType::Int,
            DataType::NVarChar { max_len: 128 },
            DataType::VarBinary { max_len: 5 },
            DataType::NVarChar { max_len: 128 },
        ],
        column_nullabilities: vec![false, false, true, true],
        rows,
        ..Default::default()
    })
}

pub(crate) fn execute_sp_helpfile(
    exec: &mut ScriptExecutor<'_>,
    ctx: &mut ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    let db_name = crate::executor::database_catalog::current_database_name(ctx);
    Ok(build_helpfile_result(exec.catalog, db_name))
}

pub(crate) fn execute_sp_helpfilegroup(
    exec: &mut ScriptExecutor<'_>,
    ctx: &mut ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    let sql = "SELECT name, data_space_id AS groupid, type_desc AS groupname FROM sys.filegroups";
    let batch = crate::parser::parse_batch(sql)?;
    match exec.execute_batch(&batch, ctx)? {
        crate::error::StmtOutcome::Ok(Some(res)) => Ok(res),
        _ => Err(DbError::Execution(
            "Failed to execute sp_helpfilegroup query".into(),
        )),
    }
}

pub(crate) fn execute_sp_rename(
    exec: &mut ScriptExecutor<'_>,
    args: &[String],
) -> Result<QueryResult, DbError> {
    if args.len() < 2 {
        return Err(DbError::Execution(
            "sp_rename requires at least 2 arguments: @objname, @newname".into(),
        ));
    }
    let objname = &args[0];
    let newname = &args[1];
    let objtype = args.get(2).map(|s| s.as_str()).unwrap_or("OBJECT");

    if objtype.eq_ignore_ascii_case("COLUMN") {
        let parts: Vec<&str> = objname
            .split('.')
            .map(|p| p.trim().trim_matches(|c| c == '[' || c == ']'))
            .collect();
        let (schema, table_name, old_col) = match parts.as_slice() {
            [t, c] => ("dbo", *t, *c),
            [s, t, c] => (*s, *t, *c),
            _ => {
                return Err(DbError::Execution(
                    "sp_rename with @objtype='COLUMN' expects @objname as 'table.column'".into(),
                ));
            }
        };
        let table = exec
            .catalog
            .find_table_mut(schema, table_name)
            .ok_or_else(|| DbError::object_not_found(format!("table '{}'", table_name)))?;
        let col = table
            .columns
            .iter_mut()
            .find(|c| c.name.eq_ignore_ascii_case(old_col))
            .ok_or_else(|| {
                DbError::object_not_found(format!("column '{}.{}'", table_name, old_col))
            })?;
        col.name = newname.trim_matches(|c| c == '[' || c == ']').to_string();
    } else {
        let parts: Vec<&str> = objname
            .split('.')
            .map(|p| p.trim().trim_matches(|c| c == '[' || c == ']'))
            .collect();
        let (schema, table_name) = match parts.as_slice() {
            [t] => ("dbo", *t),
            [s, t] => (*s, *t),
            _ => ("dbo", objname.as_str()),
        };
        let table = exec
            .catalog
            .find_table_mut(schema, table_name)
            .ok_or_else(|| DbError::object_not_found(format!("object '{}'", objname)))?;
        table.name = newname.trim_matches(|c| c == '[' || c == ']').to_string();
        exec.catalog.rebuild_maps();
    }

    Ok(QueryResult::default())
}

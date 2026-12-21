//! SQL Server 2019-compatible ODBC/JDBC catalog system procedures executed via
//! T-SQL (`EXEC sp_...`, `sp_executesql`, and `INSERT INTO @t EXEC sp_...`).

use crate::ast::{ExecArgument, ReferentialAction};
use crate::catalog::{Catalog, RoutineKind};
use crate::error::DbError;
use crate::executor::context::ExecutionContext;
use crate::executor::database_catalog::{display_schema_name, schema_belongs_to_db};
use crate::executor::evaluator::eval_expr;
use crate::executor::metadata::view_columns::resolve_view_columns;
use crate::executor::metadata::{system_type_id, type_max_length, type_name};
use crate::executor::result::QueryResult;
use crate::executor::script::ScriptExecutor;
use crate::executor::type_mapping::data_type_spec_to_runtime;
use crate::types::{DataType, Value};

#[derive(Debug, Clone)]
pub(crate) struct EvalArg {
    pub name: Option<String>,
    pub value: Option<String>,
}

pub(crate) fn eval_named_args(
    exec: &mut ScriptExecutor<'_>,
    args: &[ExecArgument],
    ctx: &mut ExecutionContext<'_>,
) -> Result<Vec<EvalArg>, DbError> {
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        let val = eval_expr(&arg.expr, &[], ctx, exec.catalog, exec.storage, exec.clock)?;
        let value = match val {
            Value::Null => None,
            other => Some(other.to_string_value()),
        };
        out.push(EvalArg {
            name: arg.name.clone(),
            value,
        });
    }
    Ok(out)
}

fn pick_arg<'a>(args: &'a [EvalArg], pos: usize, names: &[&str]) -> Option<&'a str> {
    for arg in args {
        if let Some(ref n) = arg.name {
            if names.iter().any(|cand| n.eq_ignore_ascii_case(cand)) {
                return arg.value.as_deref();
            }
        }
    }
    // Only fall back to positional lookup when no named args precede it or slot is unnamed.
    let positional: Vec<&EvalArg> = args.iter().filter(|a| a.name.is_none()).collect();
    positional.get(pos).and_then(|a| a.value.as_deref())
}

fn pick_like_pattern(args: &[EvalArg], pos: usize, names: &[&str]) -> String {
    match pick_arg(args, pos, names) {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => "%".to_string(),
    }
}

fn pick_i32_arg(args: &[EvalArg], pos: usize, names: &[&str]) -> Option<i32> {
    pick_arg(args, pos, names).and_then(|s| s.trim().parse::<i32>().ok())
}

/// Simple SQL LIKE matcher supporting `%` and `_` wildcards (case-insensitive).
pub(crate) fn sql_like_match(value: &str, pattern: &str) -> bool {
    if pattern == "%" {
        return true;
    }
    let v: Vec<char> = value.to_lowercase().chars().collect();
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let (mut vi, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_vi: usize = 0;

    while vi < v.len() {
        if pi < p.len() && (p[pi] == '_' || p[pi] == v[vi]) {
            vi += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '%' {
            star_pi = Some(pi);
            star_vi = vi;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_vi += 1;
            vi = star_vi;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '%' {
        pi += 1;
    }
    pi == p.len()
}

fn active_db_name<'a>(ctx: &'a ExecutionContext<'a>) -> &'a str {
    ctx.metadata.database.as_deref().unwrap_or("master")
}

fn schema_matches(raw_schema: &str, active_db: &str, catalog: &dyn Catalog, owner_pat: &str) -> bool {
    if !schema_belongs_to_db(raw_schema, active_db, catalog) {
        return false;
    }
    let disp = display_schema_name(raw_schema);
    sql_like_match(disp, owner_pat)
}

fn precision_scale_for(dt: &DataType) -> (u8, u8) {
    match dt {
        DataType::Bit => (1, 0),
        DataType::TinyInt => (3, 0),
        DataType::SmallInt => (5, 0),
        DataType::Int => (10, 0),
        DataType::BigInt => (19, 0),
        DataType::Float => (53, 0),
        DataType::Decimal { precision, scale } => (*precision, *scale),
        DataType::Money => (19, 4),
        DataType::SmallMoney => (10, 4),
        DataType::Date => (10, 0),
        DataType::Time => (16, 7),
        DataType::DateTime => (23, 3),
        DataType::DateTime2 => (27, 7),
        DataType::SmallDateTime => (16, 0),
        DataType::DateTimeOffset => (34, 7),
        _ => (0, 0),
    }
}

struct OdbcTypeMetrics {
    data_type: i16,
    precision: i32,
    length: i32,
    scale: Option<i16>,
    radix: Option<i16>,
    sql_data_type: i16,
    sql_datetime_sub: Option<i16>,
    char_octet_length: Option<i32>,
    ss_data_type: u8,
}

fn odbc_metrics(dt: &DataType, odbc_ver: i32) -> OdbcTypeMetrics {
    let is_v2 = odbc_ver == 2;
    let (p, s) = precision_scale_for(dt);
    let max_len = type_max_length(dt);
    let is_max = max_len == -1;
    let ml = max_len as i32;
    match dt {
        DataType::Int => OdbcTypeMetrics { data_type: 4, precision: 10, length: 4, scale: Some(0), radix: Some(10), sql_data_type: 4, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 56 },
        DataType::BigInt => OdbcTypeMetrics { data_type: -5, precision: 19, length: 8, scale: Some(0), radix: Some(10), sql_data_type: -5, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 108 },
        DataType::SmallInt => OdbcTypeMetrics { data_type: 5, precision: 5, length: 2, scale: Some(0), radix: Some(10), sql_data_type: 5, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 38 },
        DataType::TinyInt => OdbcTypeMetrics { data_type: -6, precision: 3, length: 1, scale: Some(0), radix: Some(10), sql_data_type: -6, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 48 },
        DataType::Bit => OdbcTypeMetrics { data_type: -7, precision: 1, length: 1, scale: None, radix: None, sql_data_type: -7, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 50 },
        DataType::Float => OdbcTypeMetrics { data_type: 6, precision: if is_v2 { 15 } else { 53 }, length: 8, scale: None, radix: Some(if is_v2 { 10 } else { 2 }), sql_data_type: 6, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 62 },
        DataType::Decimal { .. } => OdbcTypeMetrics { data_type: 3, precision: p as i32, length: p as i32 + 2, scale: Some(s as i16), radix: Some(10), sql_data_type: 3, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 106 },
        DataType::Money => OdbcTypeMetrics { data_type: 3, precision: 19, length: 21, scale: Some(4), radix: Some(10), sql_data_type: 3, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 60 },
        DataType::SmallMoney => OdbcTypeMetrics { data_type: 3, precision: 10, length: 12, scale: Some(4), radix: Some(10), sql_data_type: 3, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 122 },
        DataType::Char { len } => OdbcTypeMetrics { data_type: 1, precision: *len as i32, length: *len as i32, scale: None, radix: None, sql_data_type: 1, sql_datetime_sub: None, char_octet_length: Some(*len as i32), ss_data_type: 47 },
        DataType::VarChar { max_len: len } => {
            if *len == 0 || is_max {
                OdbcTypeMetrics { data_type: 12, precision: 0, length: 0, scale: None, radix: None, sql_data_type: 12, sql_datetime_sub: None, char_octet_length: Some(0), ss_data_type: 39 }
            } else {
                OdbcTypeMetrics { data_type: 12, precision: *len as i32, length: *len as i32, scale: None, radix: None, sql_data_type: 12, sql_datetime_sub: None, char_octet_length: Some(*len as i32), ss_data_type: 39 }
            }
        }
        DataType::NChar { len } => OdbcTypeMetrics { data_type: -8, precision: *len as i32, length: (*len as i32) * 2, scale: None, radix: None, sql_data_type: -8, sql_datetime_sub: None, char_octet_length: Some((*len as i32) * 2), ss_data_type: 47 },
        DataType::NVarChar { max_len: len } => {
            if *len == 0 || is_max {
                OdbcTypeMetrics { data_type: -9, precision: 0, length: 0, scale: None, radix: None, sql_data_type: -9, sql_datetime_sub: None, char_octet_length: Some(0), ss_data_type: 39 }
            } else {
                OdbcTypeMetrics { data_type: -9, precision: *len as i32, length: (*len as i32) * 2, scale: None, radix: None, sql_data_type: -9, sql_datetime_sub: None, char_octet_length: Some((*len as i32) * 2), ss_data_type: 39 }
            }
        }
        DataType::Binary { len } => OdbcTypeMetrics { data_type: -2, precision: *len as i32, length: *len as i32, scale: None, radix: None, sql_data_type: -2, sql_datetime_sub: None, char_octet_length: Some(*len as i32), ss_data_type: 45 },
        DataType::VarBinary { max_len: len } => {
            if *len == 0 || is_max {
                OdbcTypeMetrics { data_type: -3, precision: 0, length: 0, scale: None, radix: None, sql_data_type: -3, sql_datetime_sub: None, char_octet_length: Some(0), ss_data_type: 37 }
            } else {
                OdbcTypeMetrics { data_type: -3, precision: *len as i32, length: *len as i32, scale: None, radix: None, sql_data_type: -3, sql_datetime_sub: None, char_octet_length: Some(*len as i32), ss_data_type: 37 }
            }
        }
        DataType::Date => OdbcTypeMetrics { data_type: if is_v2 { 9 } else { 91 }, precision: 10, length: 6, scale: None, radix: None, sql_data_type: 9, sql_datetime_sub: Some(1), char_octet_length: None, ss_data_type: 0 },
        DataType::Time => OdbcTypeMetrics { data_type: -154, precision: 16, length: 12, scale: Some(7), radix: None, sql_data_type: -154, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 0 },
        DataType::DateTime => OdbcTypeMetrics { data_type: if is_v2 { 11 } else { 93 }, precision: 23, length: 16, scale: Some(3), radix: None, sql_data_type: 9, sql_datetime_sub: Some(3), char_octet_length: None, ss_data_type: 61 },
        DataType::DateTime2 => OdbcTypeMetrics { data_type: if is_v2 { 11 } else { 93 }, precision: 27, length: 16, scale: Some(7), radix: None, sql_data_type: 9, sql_datetime_sub: Some(3), char_octet_length: None, ss_data_type: 0 },
        DataType::SmallDateTime => OdbcTypeMetrics { data_type: if is_v2 { 11 } else { 93 }, precision: 16, length: 16, scale: Some(0), radix: None, sql_data_type: 9, sql_datetime_sub: Some(3), char_octet_length: None, ss_data_type: 58 },
        DataType::DateTimeOffset => OdbcTypeMetrics { data_type: -155, precision: 34, length: 20, scale: Some(7), radix: None, sql_data_type: -155, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 0 },
        DataType::UniqueIdentifier => OdbcTypeMetrics { data_type: -11, precision: 36, length: 16, scale: None, radix: None, sql_data_type: -11, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 36 },
        DataType::Xml => OdbcTypeMetrics { data_type: -152, precision: 0, length: 0, scale: None, radix: None, sql_data_type: -152, sql_datetime_sub: None, char_octet_length: Some(0), ss_data_type: 0 },
        DataType::SqlVariant => OdbcTypeMetrics { data_type: -150, precision: 8000, length: 8000, scale: Some(0), radix: Some(10), sql_data_type: -150, sql_datetime_sub: None, char_octet_length: Some(8000), ss_data_type: 98 },
        DataType::Vector { .. } => OdbcTypeMetrics { data_type: -3, precision: ml, length: ml, scale: None, radix: None, sql_data_type: -3, sql_datetime_sub: None, char_octet_length: Some(ml), ss_data_type: system_type_id(dt) as u8 },
    }
}

fn opt_i16(v: Option<i16>) -> Value {
    v.map(Value::SmallInt).unwrap_or(Value::Null)
}

fn opt_i32(v: Option<i32>) -> Value {
    v.map(Value::Int).unwrap_or(Value::Null)
}

fn opt_str(v: Option<&str>) -> Value {
    v.map(|s| Value::NVarChar(s.to_string()))
        .unwrap_or(Value::Null)
}

fn referential_action_code(action: ReferentialAction) -> i16 {
    match action {
        ReferentialAction::Cascade => 0,
        ReferentialAction::NoAction => 1,
        ReferentialAction::SetNull => 2,
        ReferentialAction::SetDefault => 3,
    }
}

/// `sys.sp_tables` (5 columns: TABLE_QUALIFIER, TABLE_OWNER, TABLE_NAME, TABLE_TYPE, REMARKS).
pub(crate) fn execute_sp_tables_odbc(
    exec: &mut ScriptExecutor<'_>,
    args: &[EvalArg],
    ctx: &ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    let active_db = active_db_name(ctx);
    let table_name_pat = pick_like_pattern(args, 0, &["@table_name"]);
    let table_owner_pat = pick_like_pattern(args, 1, &["@table_owner"]);
    let table_type_pat = pick_like_pattern(args, 3, &["@table_type"]).to_ascii_uppercase();
    let want_all = table_type_pat == "%";
    let want_tables = want_all || table_type_pat.contains("TABLE");
    let want_views = want_all || table_type_pat.contains("VIEW");

    let mut rows = Vec::new();
    if want_tables {
        for t in exec.catalog.get_tables() {
            if !schema_matches(&t.schema_name, active_db, exec.catalog, &table_owner_pat) {
                continue;
            }
            if !sql_like_match(&t.name, &table_name_pat) {
                continue;
            }
            rows.push(vec![
                Value::NVarChar(active_db.to_string()),
                Value::NVarChar(display_schema_name(&t.schema_name).to_string()),
                Value::NVarChar(t.name.clone()),
                Value::VarChar("TABLE".to_string()),
                Value::Null,
            ]);
        }
    }
    if want_views {
        for v in exec.catalog.get_views() {
            if !schema_matches(&v.schema, active_db, exec.catalog, &table_owner_pat) {
                continue;
            }
            if !sql_like_match(&v.name, &table_name_pat) {
                continue;
            }
            rows.push(vec![
                Value::NVarChar(active_db.to_string()),
                Value::NVarChar(display_schema_name(&v.schema).to_string()),
                Value::NVarChar(v.name.clone()),
                Value::VarChar("VIEW".to_string()),
                Value::Null,
            ]);
        }
    }
    rows.sort_by(|a, b| {
        (a[1].to_string_value(), a[2].to_string_value())
            .cmp(&(b[1].to_string_value(), b[2].to_string_value()))
    });

    Ok(QueryResult {
        columns: vec![
            "TABLE_QUALIFIER".into(),
            "TABLE_OWNER".into(),
            "TABLE_NAME".into(),
            "TABLE_TYPE".into(),
            "REMARKS".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 },
            DataType::VarChar { max_len: 32 },
            DataType::VarChar { max_len: 254 },
        ],
        column_nullabilities: vec![true, true, true, true, true],
        rows,
        ..Default::default()
    })
}

/// `sys.sp_columns_100` (29 columns matching SQL Server 2019, tables and views).
pub(crate) fn execute_sp_columns_100(
    exec: &mut ScriptExecutor<'_>,
    args: &[EvalArg],
    ctx: &ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    let active_db = active_db_name(ctx);
    let table_name_pat = pick_like_pattern(args, 0, &["@table_name"]);
    let table_owner_pat = pick_like_pattern(args, 1, &["@table_owner"]);
    let column_name_pat = pick_like_pattern(args, 3, &["@column_name"]);
    let odbc_ver = pick_i32_arg(args, 5, &["@ODBCVer"]).unwrap_or(3);

    let mut rows = Vec::new();
    for t in exec.catalog.get_tables() {
        if !schema_matches(&t.schema_name, active_db, exec.catalog, &table_owner_pat)
            || !sql_like_match(&t.name, &table_name_pat)
        {
            continue;
        }
        let owner = display_schema_name(&t.schema_name).to_string();
        for (i, c) in t.columns.iter().enumerate() {
            if !sql_like_match(&c.name, &column_name_pat) {
                continue;
            }
            let m = odbc_metrics(&c.data_type, odbc_ver);
            let tname = if c.is_rowversion {
                "timestamp".to_string()
            } else {
                type_name(&c.data_type)
            };
            let is_identity = c.identity.is_some();
            let is_computed = c.computed_expr.is_some();
            rows.push(vec![
                Value::NVarChar(active_db.to_string()),
                Value::NVarChar(owner.clone()),
                Value::NVarChar(t.name.clone()),
                Value::NVarChar(c.name.clone()),
                Value::SmallInt(m.data_type),
                Value::NVarChar(tname),
                Value::Int(m.precision),
                Value::Int(m.length),
                opt_i16(m.scale),
                opt_i16(m.radix),
                Value::SmallInt(if c.nullable { 1 } else { 0 }),
                Value::Null, // REMARKS
                Value::Null, // COLUMN_DEF
                Value::SmallInt(m.sql_data_type),
                opt_i16(m.sql_datetime_sub),
                opt_i32(m.char_octet_length),
                Value::Int((i + 1) as i32),
                Value::VarChar(if c.nullable { "YES" } else { "NO" }.to_string()),
                Value::SmallInt(0), // SS_IS_SPARSE
                Value::SmallInt(0), // SS_IS_COLUMN_SET
                Value::SmallInt(if is_computed { 1 } else { 0 }),
                Value::SmallInt(if is_identity { 1 } else { 0 }),
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::TinyInt(m.ss_data_type),
            ]);
        }
    }
    for v in exec.catalog.get_views() {
        if !schema_matches(&v.schema, active_db, exec.catalog, &table_owner_pat)
            || !sql_like_match(&v.name, &table_name_pat)
        {
            continue;
        }
        let owner = display_schema_name(&v.schema).to_string();
        let vcols = resolve_view_columns(v, exec.catalog);
        for (i, c) in vcols.iter().enumerate() {
            if !sql_like_match(&c.name, &column_name_pat) {
                continue;
            }
            let m = odbc_metrics(&c.data_type, odbc_ver);
            let tname = if c.is_rowversion {
                "timestamp".to_string()
            } else {
                type_name(&c.data_type)
            };
            rows.push(vec![
                Value::NVarChar(active_db.to_string()),
                Value::NVarChar(owner.clone()),
                Value::NVarChar(v.name.clone()),
                Value::NVarChar(c.name.clone()),
                Value::SmallInt(m.data_type),
                Value::NVarChar(tname),
                Value::Int(m.precision),
                Value::Int(m.length),
                opt_i16(m.scale),
                opt_i16(m.radix),
                Value::SmallInt(if c.nullable { 1 } else { 0 }),
                Value::Null,
                Value::Null,
                Value::SmallInt(m.sql_data_type),
                opt_i16(m.sql_datetime_sub),
                opt_i32(m.char_octet_length),
                Value::Int((i + 1) as i32),
                Value::VarChar(if c.nullable { "YES" } else { "NO" }.to_string()),
                Value::SmallInt(0),
                Value::SmallInt(0),
                Value::SmallInt(0),
                Value::SmallInt(0),
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::TinyInt(m.ss_data_type),
            ]);
        }
    }
    rows.sort_by(|a, b| {
        (
            a[1].to_string_value(),
            a[2].to_string_value(),
            match a[16] {
                Value::Int(i) => i,
                _ => 0,
            },
        )
            .cmp(&(
                b[1].to_string_value(),
                b[2].to_string_value(),
                match b[16] {
                    Value::Int(i) => i,
                    _ => 0,
                },
            ))
    });

    Ok(QueryResult {
        columns: vec![
            "TABLE_QUALIFIER".into(), "TABLE_OWNER".into(), "TABLE_NAME".into(),
            "COLUMN_NAME".into(), "DATA_TYPE".into(), "TYPE_NAME".into(),
            "PRECISION".into(), "LENGTH".into(), "SCALE".into(), "RADIX".into(),
            "NULLABLE".into(), "REMARKS".into(), "COLUMN_DEF".into(),
            "SQL_DATA_TYPE".into(), "SQL_DATETIME_SUB".into(), "CHAR_OCTET_LENGTH".into(),
            "ORDINAL_POSITION".into(), "IS_NULLABLE".into(), "SS_IS_SPARSE".into(),
            "SS_IS_COLUMN_SET".into(), "SS_IS_COMPUTED".into(), "SS_IS_IDENTITY".into(),
            "SS_UDT_CATALOG_NAME".into(), "SS_UDT_SCHEMA_NAME".into(),
            "SS_UDT_ASSEMBLY_TYPE_NAME".into(), "SS_XML_SCHEMACOLLECTION_CATALOG_NAME".into(),
            "SS_XML_SCHEMACOLLECTION_SCHEMA_NAME".into(), "SS_XML_SCHEMACOLLECTION_NAME".into(),
            "SS_DATA_TYPE".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 }, DataType::SmallInt, DataType::NVarChar { max_len: 128 },
            DataType::Int, DataType::Int, DataType::SmallInt, DataType::SmallInt,
            DataType::SmallInt, DataType::VarChar { max_len: 254 }, DataType::NVarChar { max_len: 4000 },
            DataType::SmallInt, DataType::SmallInt, DataType::Int,
            DataType::Int, DataType::VarChar { max_len: 254 }, DataType::SmallInt,
            DataType::SmallInt, DataType::SmallInt, DataType::SmallInt,
            DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 4000 }, DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 },
            DataType::TinyInt,
        ],
        column_nullabilities: vec![
            true, true, true, true, true, true, true, true, true, true, true, true, true, true,
            true, true, true, true, true, true, true, true, true, true, true, true, true, true,
            true,
        ],
        rows,
        ..Default::default()
    })
}

/// `sys.sp_pkeys` (6 columns matching SQL Server 2019).
pub(crate) fn execute_sp_pkeys(
    exec: &mut ScriptExecutor<'_>,
    args: &[EvalArg],
    ctx: &ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    let active_db = active_db_name(ctx);
    let table_name_pat = pick_like_pattern(args, 0, &["@table_name"]);
    let table_owner_pat = pick_like_pattern(args, 1, &["@table_owner"]);

    let mut rows = Vec::new();
    for t in exec.catalog.get_tables() {
        if !schema_matches(&t.schema_name, active_db, exec.catalog, &table_owner_pat)
            || !sql_like_match(&t.name, &table_name_pat)
        {
            continue;
        }
        let owner = display_schema_name(&t.schema_name).to_string();
        let pk_name = format!("PK_{}", t.name);
        let pk_cols: Vec<_> = t.columns.iter().filter(|c| c.primary_key).collect();
        for (idx, c) in pk_cols.iter().enumerate() {
            rows.push(vec![
                Value::NVarChar(active_db.to_string()),
                Value::NVarChar(owner.clone()),
                Value::NVarChar(t.name.clone()),
                Value::NVarChar(c.name.clone()),
                Value::SmallInt((idx + 1) as i16),
                Value::NVarChar(pk_name.clone()),
            ]);
        }
    }

    Ok(QueryResult {
        columns: vec![
            "TABLE_QUALIFIER".into(), "TABLE_OWNER".into(), "TABLE_NAME".into(),
            "COLUMN_NAME".into(), "KEY_SEQ".into(), "PK_NAME".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 }, DataType::SmallInt, DataType::NVarChar { max_len: 128 },
        ],
        column_nullabilities: vec![true, true, true, true, true, true],
        rows,
        ..Default::default()
    })
}

/// `sys.sp_fkeys` (14 columns matching SQL Server 2019).
pub(crate) fn execute_sp_fkeys(
    exec: &mut ScriptExecutor<'_>,
    args: &[EvalArg],
    ctx: &ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    let active_db = active_db_name(ctx);
    let pk_table = pick_arg(args, 0, &["@pktable_name"]);
    let pk_owner = pick_arg(args, 1, &["@pktable_owner"]);
    let fk_table = pick_arg(args, 3, &["@fktable_name"]);
    let fk_owner = pick_arg(args, 4, &["@fktable_owner"]);

    let mut rows = Vec::new();
    for t in exec.catalog.get_tables() {
        if !schema_belongs_to_db(&t.schema_name, active_db, exec.catalog) {
            continue;
        }
        let fk_schema = display_schema_name(&t.schema_name).to_string();
        if let Some(ft) = fk_table {
            if !sql_like_match(&t.name, ft) {
                continue;
            }
        }
        if let Some(fo) = fk_owner {
            if !sql_like_match(&fk_schema, fo) {
                continue;
            }
        }
        for fk in &t.foreign_keys {
            let ref_schema = fk.referenced_table.schema_or_dbo();
            let ref_name = &fk.referenced_table.name;
            if let Some(pt) = pk_table {
                if !sql_like_match(ref_name, pt) {
                    continue;
                }
            }
            if let Some(po) = pk_owner {
                if !sql_like_match(ref_schema, po) {
                    continue;
                }
            }
            let pk_name = format!("PK_{}", ref_name);
            let upd = referential_action_code(fk.on_update);
            let del = referential_action_code(fk.on_delete);
            for (idx, (fk_col, pk_col)) in fk
                .columns
                .iter()
                .zip(fk.referenced_columns.iter())
                .enumerate()
            {
                rows.push(vec![
                    Value::NVarChar(active_db.to_string()),
                    Value::NVarChar(ref_schema.to_string()),
                    Value::NVarChar(ref_name.clone()),
                    Value::NVarChar(pk_col.clone()),
                    Value::NVarChar(active_db.to_string()),
                    Value::NVarChar(fk_schema.clone()),
                    Value::NVarChar(t.name.clone()),
                    Value::NVarChar(fk_col.clone()),
                    Value::SmallInt((idx + 1) as i16),
                    Value::SmallInt(upd),
                    Value::SmallInt(del),
                    Value::NVarChar(fk.name.clone()),
                    Value::NVarChar(pk_name.clone()),
                    Value::SmallInt(7), // SQL_NOT_DEFERRABLE
                ]);
            }
        }
    }

    Ok(QueryResult {
        columns: vec![
            "PKTABLE_QUALIFIER".into(), "PKTABLE_OWNER".into(), "PKTABLE_NAME".into(),
            "PKCOLUMN_NAME".into(), "FKTABLE_QUALIFIER".into(), "FKTABLE_OWNER".into(),
            "FKTABLE_NAME".into(), "FKCOLUMN_NAME".into(), "KEY_SEQ".into(),
            "UPDATE_RULE".into(), "DELETE_RULE".into(), "FK_NAME".into(),
            "PK_NAME".into(), "DEFERRABILITY".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 }, DataType::SmallInt,
            DataType::SmallInt, DataType::SmallInt, DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 }, DataType::SmallInt,
        ],
        column_nullabilities: vec![true; 14],
        rows,
        ..Default::default()
    })
}

/// `sys.sp_statistics_100` / `sp_statistics` (13 columns matching SQL Server 2019).
pub(crate) fn execute_sp_statistics_100(
    exec: &mut ScriptExecutor<'_>,
    args: &[EvalArg],
    ctx: &ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    let active_db = active_db_name(ctx);
    let table_name_pat = pick_like_pattern(args, 0, &["@table_name"]);
    let table_owner_pat = pick_like_pattern(args, 1, &["@table_owner"]);
    let unique_only = pick_arg(args, 4, &["@is_unique"])
        .is_some_and(|s| s.eq_ignore_ascii_case("Y"));

    let mut rows = Vec::new();
    let indexes = exec.catalog.get_indexes();
    for t in exec.catalog.get_tables() {
        if !schema_matches(&t.schema_name, active_db, exec.catalog, &table_owner_pat)
            || !sql_like_match(&t.name, &table_name_pat)
        {
            continue;
        }
        let owner = display_schema_name(&t.schema_name).to_string();
        // Table stats row (TYPE = 0) matches SQL Server 2019 sp_statistics_100.
        rows.push(vec![
            Value::NVarChar(active_db.to_string()),
            Value::NVarChar(owner.clone()),
            Value::NVarChar(t.name.clone()),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::SmallInt(0), // SQL_TABLE_STAT
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Int(0),
            Value::Int(0),
            Value::Null,
        ]);

        let pk_cols: Vec<_> = t.columns.iter().filter(|c| c.primary_key).collect();
        if !pk_cols.is_empty() {
            let pk_name = format!("PK_{}", t.name);
            for (idx, c) in pk_cols.iter().enumerate() {
                rows.push(vec![
                    Value::NVarChar(active_db.to_string()),
                    Value::NVarChar(owner.clone()),
                    Value::NVarChar(t.name.clone()),
                    Value::SmallInt(0), // unique
                    Value::NVarChar(t.name.clone()),
                    Value::NVarChar(pk_name.clone()),
                    Value::SmallInt(1), // SQL_INDEX_CLUSTERED
                    Value::SmallInt((idx + 1) as i16),
                    Value::NVarChar(c.name.clone()),
                    Value::VarChar("A".to_string()),
                    Value::Int(0),
                    Value::Int(0),
                    Value::Null,
                ]);
            }
        }

        for idx_def in indexes.iter().filter(|ix| ix.table_id == t.id) {
            if unique_only && !idx_def.is_unique {
                continue;
            }
            for (seq, col_id) in idx_def.column_ids.iter().enumerate() {
                let col_name = t
                    .columns
                    .iter()
                    .find(|c| c.id == *col_id)
                    .map(|c| c.name.clone())
                    .unwrap_or_default();
                rows.push(vec![
                    Value::NVarChar(active_db.to_string()),
                    Value::NVarChar(owner.clone()),
                    Value::NVarChar(t.name.clone()),
                    Value::SmallInt(if idx_def.is_unique { 0 } else { 1 }),
                    Value::NVarChar(t.name.clone()),
                    Value::NVarChar(idx_def.name.clone()),
                    Value::SmallInt(if idx_def.is_clustered { 1 } else { 3 }),
                    Value::SmallInt((seq + 1) as i16),
                    Value::NVarChar(col_name),
                    Value::VarChar("A".to_string()),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                ]);
            }
        }
    }

    Ok(QueryResult {
        columns: vec![
            "TABLE_QUALIFIER".into(), "TABLE_OWNER".into(), "TABLE_NAME".into(),
            "NON_UNIQUE".into(), "INDEX_QUALIFIER".into(), "INDEX_NAME".into(),
            "TYPE".into(), "SEQ_IN_INDEX".into(), "COLUMN_NAME".into(),
            "COLLATION".into(), "CARDINALITY".into(), "PAGES".into(),
            "FILTER_CONDITION".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 },
            DataType::SmallInt, DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 },
            DataType::SmallInt, DataType::SmallInt, DataType::NVarChar { max_len: 128 },
            DataType::VarChar { max_len: 1 }, DataType::Int, DataType::Int,
            DataType::VarChar { max_len: 128 },
        ],
        column_nullabilities: vec![true; 13],
        rows,
        ..Default::default()
    })
}

/// `sys.sp_stored_procedures` (8 columns matching SQL Server 2019).
pub(crate) fn execute_sp_stored_procedures(
    exec: &mut ScriptExecutor<'_>,
    args: &[EvalArg],
    ctx: &ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    let active_db = active_db_name(ctx);
    let sp_name_pat = pick_like_pattern(args, 0, &["@sp_name"]);
    let sp_owner_pat = pick_like_pattern(args, 1, &["@sp_owner"]);

    let mut rows = Vec::new();
    for r in exec.catalog.get_routines() {
        if !matches!(r.kind, RoutineKind::Procedure { .. }) {
            continue;
        }
        if !schema_matches(&r.schema, active_db, exec.catalog, &sp_owner_pat)
            || !sql_like_match(&r.name, &sp_name_pat)
        {
            continue;
        }
        rows.push(vec![
            Value::NVarChar(active_db.to_string()),
            Value::NVarChar(display_schema_name(&r.schema).to_string()),
            Value::NVarChar(format!("{};1", r.name)),
            Value::Int(-1),
            Value::Int(-1),
            Value::Int(-1),
            Value::Null,
            Value::SmallInt(2),
        ]);
    }

    Ok(QueryResult {
        columns: vec![
            "PROCEDURE_QUALIFIER".into(), "PROCEDURE_OWNER".into(), "PROCEDURE_NAME".into(),
            "NUM_INPUT_PARAMS".into(), "NUM_OUTPUT_PARAMS".into(), "NUM_RESULT_SETS".into(),
            "REMARKS".into(), "PROCEDURE_TYPE".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 134 },
            DataType::Int, DataType::Int, DataType::Int,
            DataType::VarChar { max_len: 254 }, DataType::SmallInt,
        ],
        column_nullabilities: vec![true; 8],
        rows,
        ..Default::default()
    })
}

/// `sys.sp_sproc_columns_100` / `sp_sproc_columns` (28 columns matching SQL Server 2019).
pub(crate) fn execute_sp_sproc_columns_100(
    exec: &mut ScriptExecutor<'_>,
    args: &[EvalArg],
    ctx: &ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    let active_db = active_db_name(ctx);
    let proc_name_pat = pick_like_pattern(args, 0, &["@procedure_name"]);
    let proc_owner_pat = pick_like_pattern(args, 1, &["@procedure_owner"]);
    let col_name_pat = pick_like_pattern(args, 3, &["@column_name"]);
    let odbc_ver = pick_i32_arg(args, 4, &["@ODBCVer"]).unwrap_or(3);

    let mut rows = Vec::new();
    for r in exec.catalog.get_routines() {
        if !matches!(r.kind, RoutineKind::Procedure { .. }) {
            continue;
        }
        if !schema_matches(&r.schema, active_db, exec.catalog, &proc_owner_pat)
            || !sql_like_match(&r.name, &proc_name_pat)
        {
            continue;
        }
        let owner = display_schema_name(&r.schema).to_string();
        let proc_ver_name = format!("{};1", r.name);
        if sql_like_match("@RETURN_VALUE", &col_name_pat) {
            rows.push(vec![
                Value::NVarChar(active_db.to_string()),
                Value::NVarChar(owner.clone()),
                Value::NVarChar(proc_ver_name.clone()),
                Value::NVarChar("@RETURN_VALUE".to_string()),
                Value::SmallInt(5), // SQL_RETURN_VALUE
                Value::SmallInt(4), // SQL_INTEGER
                Value::NVarChar("int".to_string()),
                Value::Int(10),
                Value::Int(4),
                Value::SmallInt(0),
                Value::SmallInt(10),
                Value::SmallInt(0),
                Value::Null,
                Value::Null,
                Value::SmallInt(4),
                Value::Null,
                Value::Null,
                Value::Int(0),
                Value::VarChar("NO".to_string()),
                Value::Null, Value::Null, Value::Null, Value::Null,
                Value::Null, Value::Null, Value::Null, Value::Null,
                Value::TinyInt(56),
            ]);
        }
        for (idx, p) in r.params.iter().enumerate() {
            let pname = if p.name.starts_with('@') {
                p.name.clone()
            } else {
                format!("@{}", p.name)
            };
            if !sql_like_match(&pname, &col_name_pat) {
                continue;
            }
            let dt = match &p.param_type {
                crate::ast::RoutineParamType::Scalar(spec) => data_type_spec_to_runtime(spec),
                crate::ast::RoutineParamType::TableType(_) => DataType::SqlVariant,
            };
            let m = odbc_metrics(&dt, odbc_ver);
            rows.push(vec![
                Value::NVarChar(active_db.to_string()),
                Value::NVarChar(owner.clone()),
                Value::NVarChar(proc_ver_name.clone()),
                Value::NVarChar(pname),
                Value::SmallInt(if p.is_output { 2 } else { 1 }),
                Value::SmallInt(m.data_type),
                Value::NVarChar(type_name(&dt)),
                Value::Int(m.precision),
                Value::Int(m.length),
                opt_i16(m.scale),
                opt_i16(m.radix),
                Value::SmallInt(1),
                Value::Null,
                Value::Null,
                Value::SmallInt(m.sql_data_type),
                opt_i16(m.sql_datetime_sub),
                opt_i32(m.char_octet_length),
                Value::Int((idx + 1) as i32),
                Value::VarChar("YES".to_string()),
                Value::Null, Value::Null, Value::Null, Value::Null,
                Value::Null, Value::Null, Value::Null, Value::Null,
                Value::TinyInt(m.ss_data_type),
            ]);
        }
    }

    Ok(QueryResult {
        columns: vec![
            "PROCEDURE_QUALIFIER".into(), "PROCEDURE_OWNER".into(), "PROCEDURE_NAME".into(),
            "COLUMN_NAME".into(), "COLUMN_TYPE".into(), "DATA_TYPE".into(),
            "TYPE_NAME".into(), "PRECISION".into(), "LENGTH".into(), "SCALE".into(),
            "RADIX".into(), "NULLABLE".into(), "REMARKS".into(), "COLUMN_DEF".into(),
            "SQL_DATA_TYPE".into(), "SQL_DATETIME_SUB".into(), "CHAR_OCTET_LENGTH".into(),
            "ORDINAL_POSITION".into(), "IS_NULLABLE".into(), "SS_TYPE_CATALOG_NAME".into(),
            "SS_TYPE_SCHEMA_NAME".into(), "SS_UDT_CATALOG_NAME".into(), "SS_UDT_SCHEMA_NAME".into(),
            "SS_UDT_ASSEMBLY_TYPE_NAME".into(), "SS_XML_SCHEMACOLLECTION_CATALOG_NAME".into(),
            "SS_XML_SCHEMACOLLECTION_SCHEMA_NAME".into(), "SS_XML_SCHEMACOLLECTION_NAME".into(),
            "SS_DATA_TYPE".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 134 },
            DataType::NVarChar { max_len: 128 }, DataType::SmallInt, DataType::SmallInt,
            DataType::NVarChar { max_len: 128 }, DataType::Int, DataType::Int, DataType::SmallInt,
            DataType::SmallInt, DataType::SmallInt, DataType::VarChar { max_len: 254 }, DataType::NVarChar { max_len: 4000 },
            DataType::SmallInt, DataType::SmallInt, DataType::Int,
            DataType::Int, DataType::VarChar { max_len: 254 }, DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 4000 }, DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 },
            DataType::TinyInt,
        ],
        column_nullabilities: vec![true; 28],
        rows,
        ..Default::default()
    })
}

/// `sys.sp_table_privileges` (7 columns matching SQL Server 2019).
pub(crate) fn execute_sp_table_privileges(
    exec: &mut ScriptExecutor<'_>,
    args: &[EvalArg],
    ctx: &ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    const TABLE_PRIVS: &[&str] = &["DELETE", "INSERT", "REFERENCES", "SELECT", "UPDATE"];
    let active_db = active_db_name(ctx);
    let table_name_pat = pick_like_pattern(args, 0, &["@table_name"]);
    let table_owner_pat = pick_like_pattern(args, 1, &["@table_owner"]);

    let mut rows = Vec::new();
    for t in exec.catalog.get_tables() {
        if !schema_matches(&t.schema_name, active_db, exec.catalog, &table_owner_pat)
            || !sql_like_match(&t.name, &table_name_pat)
        {
            continue;
        }
        let owner = display_schema_name(&t.schema_name).to_string();
        for priv_name in TABLE_PRIVS {
            rows.push(vec![
                Value::NVarChar(active_db.to_string()),
                Value::NVarChar(owner.clone()),
                Value::NVarChar(t.name.clone()),
                Value::NVarChar("dbo".to_string()),
                Value::NVarChar("dbo".to_string()),
                Value::VarChar((*priv_name).to_string()),
                Value::VarChar("YES".to_string()),
            ]);
        }
    }
    for v in exec.catalog.get_views() {
        if !schema_matches(&v.schema, active_db, exec.catalog, &table_owner_pat)
            || !sql_like_match(&v.name, &table_name_pat)
        {
            continue;
        }
        let owner = display_schema_name(&v.schema).to_string();
        for priv_name in TABLE_PRIVS {
            rows.push(vec![
                Value::NVarChar(active_db.to_string()),
                Value::NVarChar(owner.clone()),
                Value::NVarChar(v.name.clone()),
                Value::NVarChar("dbo".to_string()),
                Value::NVarChar("dbo".to_string()),
                Value::VarChar((*priv_name).to_string()),
                Value::VarChar("YES".to_string()),
            ]);
        }
    }

    Ok(QueryResult {
        columns: vec![
            "TABLE_QUALIFIER".into(), "TABLE_OWNER".into(), "TABLE_NAME".into(),
            "GRANTOR".into(), "GRANTEE".into(), "PRIVILEGE".into(), "IS_GRANTABLE".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 }, DataType::VarChar { max_len: 32 },
            DataType::VarChar { max_len: 3 },
        ],
        column_nullabilities: vec![true; 7],
        rows,
        ..Default::default()
    })
}

/// `sys.sp_column_privileges` (8 columns matching SQL Server 2019).
pub(crate) fn execute_sp_column_privileges(
    exec: &mut ScriptExecutor<'_>,
    args: &[EvalArg],
    ctx: &ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    const COL_PRIVS: &[&str] = &["INSERT", "REFERENCES", "SELECT", "UPDATE"];
    let active_db = active_db_name(ctx);
    let table_name_pat = pick_like_pattern(args, 0, &["@table_name"]);
    let table_owner_pat = pick_like_pattern(args, 1, &["@table_owner"]);
    let col_name_pat = pick_like_pattern(args, 3, &["@column_name"]);

    let mut rows = Vec::new();
    for t in exec.catalog.get_tables() {
        if !schema_matches(&t.schema_name, active_db, exec.catalog, &table_owner_pat)
            || !sql_like_match(&t.name, &table_name_pat)
        {
            continue;
        }
        let owner = display_schema_name(&t.schema_name).to_string();
        for c in &t.columns {
            if !sql_like_match(&c.name, &col_name_pat) {
                continue;
            }
            for priv_name in COL_PRIVS {
                rows.push(vec![
                    Value::NVarChar(active_db.to_string()),
                    Value::NVarChar(owner.clone()),
                    Value::NVarChar(t.name.clone()),
                    Value::NVarChar(c.name.clone()),
                    Value::NVarChar("dbo".to_string()),
                    Value::NVarChar("dbo".to_string()),
                    Value::VarChar((*priv_name).to_string()),
                    Value::VarChar("YES".to_string()),
                ]);
            }
        }
    }
    for v in exec.catalog.get_views() {
        if !schema_matches(&v.schema, active_db, exec.catalog, &table_owner_pat)
            || !sql_like_match(&v.name, &table_name_pat)
        {
            continue;
        }
        let owner = display_schema_name(&v.schema).to_string();
        for c in resolve_view_columns(v, exec.catalog) {
            if !sql_like_match(&c.name, &col_name_pat) {
                continue;
            }
            for priv_name in COL_PRIVS {
                rows.push(vec![
                    Value::NVarChar(active_db.to_string()),
                    Value::NVarChar(owner.clone()),
                    Value::NVarChar(v.name.clone()),
                    Value::NVarChar(c.name.clone()),
                    Value::NVarChar("dbo".to_string()),
                    Value::NVarChar("dbo".to_string()),
                    Value::VarChar((*priv_name).to_string()),
                    Value::VarChar("YES".to_string()),
                ]);
            }
        }
    }

    Ok(QueryResult {
        columns: vec![
            "TABLE_QUALIFIER".into(), "TABLE_OWNER".into(), "TABLE_NAME".into(),
            "COLUMN_NAME".into(), "GRANTOR".into(), "GRANTEE".into(), "PRIVILEGE".into(),
            "IS_GRANTABLE".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 }, DataType::NVarChar { max_len: 128 },
            DataType::VarChar { max_len: 32 }, DataType::VarChar { max_len: 3 },
        ],
        column_nullabilities: vec![true; 8],
        rows,
        ..Default::default()
    })
}

/// `sys.sp_datatype_info_100` / `_90` / `sp_datatype_info` (37 SQL Server 2019 rows).
pub(crate) fn execute_sp_datatype_info_100(args: &[EvalArg]) -> QueryResult {
    let data_type_filter = pick_i32_arg(args, 0, &["@data_type"]).and_then(|v| {
        if v == 0 {
            None
        } else {
            Some(v as i16)
        }
    });
    let odbc_ver = pick_i32_arg(args, 1, &["@ODBCVer"]).unwrap_or(3);

    #[allow(clippy::type_complexity)]
    #[rustfmt::skip]
    let specs: &[(&str, i16, i32, Option<&str>, Option<&str>, Option<&str>, i16, i16, i16, Option<i16>, i16, Option<i16>, Option<i16>, Option<i16>, i16, Option<i16>, Option<i32>, i16)] = &[
        ("datetimeoffset", -155, 34, Some("'"), Some("'"), Some("scale"), 1, 0, 3, None, 0, None, Some(0), Some(7), -155, Some(0), None, 0),
        ("time", -154, 16, Some("'"), Some("'"), Some("scale"), 1, 0, 3, None, 0, None, Some(0), Some(7), -154, Some(0), None, 0),
        ("xml", -152, 0, Some("N'"), Some("'"), None, 1, 1, 0, None, 0, None, None, None, -152, None, None, 0),
        ("sql_variant", -150, 8000, None, None, None, 1, 0, 2, None, 0, None, Some(0), Some(0), -150, None, Some(10), 0),
        ("uniqueidentifier", -11, 36, Some("'"), Some("'"), None, 1, 0, 2, None, 0, None, None, None, -11, None, None, 0),
        ("ntext", -10, 1073741823, Some("N'"), Some("'"), None, 1, 0, 1, None, 0, None, None, None, -10, None, None, 0),
        ("nvarchar", -9, 4000, Some("N'"), Some("'"), Some("max length"), 1, 0, 3, None, 0, None, None, None, -9, None, None, 0),
        ("sysname", -9, 128, Some("N'"), Some("'"), None, 0, 0, 3, None, 0, None, None, None, -9, None, None, 18),
        ("nchar", -8, 4000, Some("N'"), Some("'"), Some("length"), 1, 0, 3, None, 0, None, None, None, -8, None, None, 0),
        ("bit", -7, 1, None, None, None, 1, 0, 2, None, 0, None, Some(0), Some(0), -7, None, None, 16),
        ("tinyint", -6, 3, None, None, None, 1, 0, 2, Some(1), 0, Some(0), Some(0), Some(0), -6, None, Some(10), 5),
        ("tinyint identity", -6, 3, None, None, None, 0, 0, 2, Some(1), 0, Some(1), Some(0), Some(0), -6, None, Some(10), 5),
        ("bigint", -5, 19, None, None, None, 1, 0, 2, Some(0), 0, Some(0), Some(0), Some(0), -5, None, Some(10), 0),
        ("bigint identity", -5, 19, None, None, None, 0, 0, 2, Some(0), 0, Some(1), Some(0), Some(0), -5, None, Some(10), 0),
        ("image", -4, 2147483647, Some("0x"), None, None, 1, 0, 0, None, 0, None, None, None, -4, None, None, 20),
        ("varbinary", -3, 8000, Some("0x"), None, Some("max length"), 1, 0, 2, None, 0, None, None, None, -3, None, None, 4),
        ("binary", -2, 8000, Some("0x"), None, Some("length"), 1, 0, 2, None, 0, None, None, None, -2, None, None, 3),
        ("timestamp", -2, 8, Some("0x"), None, None, 0, 0, 2, None, 0, None, None, None, -2, None, None, 80),
        ("text", -1, 2147483647, Some("'"), Some("'"), None, 1, 0, 1, None, 0, None, None, None, -1, None, None, 19),
        ("char", 1, 8000, Some("'"), Some("'"), Some("length"), 1, 0, 3, None, 0, None, None, None, 1, None, None, 1),
        ("numeric", 2, 38, None, None, Some("precision,scale"), 1, 0, 2, Some(0), 0, Some(0), Some(0), Some(38), 2, None, Some(10), 10),
        ("numeric() identity", 2, 38, None, None, Some("precision"), 0, 0, 2, Some(0), 0, Some(1), Some(0), Some(0), 2, None, Some(10), 10),
        ("decimal", 3, 38, None, None, Some("precision,scale"), 1, 0, 2, Some(0), 0, Some(0), Some(0), Some(38), 3, None, Some(10), 24),
        ("money", 3, 19, Some("$"), None, None, 1, 0, 2, Some(0), 1, Some(0), Some(4), Some(4), 3, None, Some(10), 11),
        ("smallmoney", 3, 10, Some("$"), None, None, 1, 0, 2, Some(0), 1, Some(0), Some(4), Some(4), 3, None, Some(10), 21),
        ("decimal() identity", 3, 38, None, None, Some("precision"), 0, 0, 2, Some(0), 0, Some(1), Some(0), Some(0), 3, None, Some(10), 24),
        ("int", 4, 10, None, None, None, 1, 0, 2, Some(0), 0, Some(0), Some(0), Some(0), 4, None, Some(10), 7),
        ("int identity", 4, 10, None, None, None, 0, 0, 2, Some(0), 0, Some(1), Some(0), Some(0), 4, None, Some(10), 7),
        ("smallint", 5, 5, None, None, None, 1, 0, 2, Some(0), 0, Some(0), Some(0), Some(0), 5, None, Some(10), 6),
        ("smallint identity", 5, 5, None, None, None, 0, 0, 2, Some(0), 0, Some(1), Some(0), Some(0), 5, None, Some(10), 6),
        ("float", 6, 53, None, None, None, 1, 0, 2, Some(0), 0, Some(0), None, None, 6, None, Some(2), 8),
        ("real", 7, 24, None, None, None, 1, 0, 2, Some(0), 0, Some(0), None, None, 7, None, Some(2), 23),
        ("varchar", 12, 8000, Some("'"), Some("'"), Some("max length"), 1, 0, 3, None, 0, None, None, None, 12, None, None, 2),
        ("date", 91, 10, Some("'"), Some("'"), None, 1, 0, 3, None, 0, None, None, Some(0), 9, Some(1), None, 0),
        ("datetime2", 93, 27, Some("'"), Some("'"), Some("scale"), 1, 0, 3, None, 0, None, Some(0), Some(7), 9, Some(3), None, 0),
        ("datetime", 93, 23, Some("'"), Some("'"), None, 1, 0, 3, None, 0, None, Some(3), Some(3), 9, Some(3), None, 12),
        ("smalldatetime", 93, 16, Some("'"), Some("'"), None, 1, 0, 3, None, 0, None, Some(0), Some(0), 9, Some(3), None, 22),
    ];

    let mut rows = Vec::new();
    for s in specs {
        let mut data_type = s.1;
        let mut precision = s.2;
        let mut radix = s.16;
        if odbc_ver == 2 {
            match s.0 {
                "float" => {
                    precision = 15;
                    radix = Some(10);
                }
                "real" => {
                    precision = 7;
                    radix = Some(10);
                }
                "date" => data_type = 9,
                "datetime2" | "datetime" | "smalldatetime" => data_type = 11,
                _ => {}
            }
        }
        if let Some(filter) = data_type_filter {
            if data_type != filter {
                continue;
            }
        }
        rows.push(vec![
            Value::NVarChar(s.0.to_string()),
            Value::SmallInt(data_type),
            Value::Int(precision),
            opt_str(s.3),
            opt_str(s.4),
            opt_str(s.5),
            Value::SmallInt(s.6),
            Value::SmallInt(s.7),
            Value::SmallInt(s.8),
            opt_i16(s.9),
            Value::SmallInt(s.10),
            opt_i16(s.11),
            Value::NVarChar(s.0.to_string()),
            opt_i16(s.12),
            opt_i16(s.13),
            Value::SmallInt(s.14),
            opt_i16(s.15),
            opt_i32(radix),
            Value::Null,
            Value::SmallInt(s.17),
        ]);
    }

    QueryResult {
        columns: vec![
            "TYPE_NAME".into(), "DATA_TYPE".into(), "PRECISION".into(),
            "LITERAL_PREFIX".into(), "LITERAL_SUFFIX".into(), "CREATE_PARAMS".into(),
            "NULLABLE".into(), "CASE_SENSITIVE".into(), "SEARCHABLE".into(),
            "UNSIGNED_ATTRIBUTE".into(), "MONEY".into(), "AUTO_INCREMENT".into(),
            "LOCAL_TYPE_NAME".into(), "MINIMUM_SCALE".into(), "MAXIMUM_SCALE".into(),
            "SQL_DATA_TYPE".into(), "SQL_DATETIME_SUB".into(), "NUM_PREC_RADIX".into(),
            "INTERVAL_PRECISION".into(), "USERTYPE".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 }, DataType::SmallInt, DataType::Int,
            DataType::VarChar { max_len: 32 }, DataType::VarChar { max_len: 32 }, DataType::VarChar { max_len: 32 },
            DataType::SmallInt, DataType::SmallInt, DataType::SmallInt,
            DataType::SmallInt, DataType::SmallInt, DataType::SmallInt,
            DataType::NVarChar { max_len: 128 }, DataType::SmallInt, DataType::SmallInt,
            DataType::SmallInt, DataType::SmallInt, DataType::Int,
            DataType::SmallInt, DataType::SmallInt,
        ],
        column_nullabilities: vec![true; 20],
        rows,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_like_match_handles_percent_underscore_and_case() {
        assert!(sql_like_match("JdbcOrders", "%jdbc%"));
        assert!(sql_like_match("dbo", "%"));
        assert!(sql_like_match("vJdbcOrders", "v_dbc%"));
        assert!(!sql_like_match("OtherTable", "%jdbc%"));
        assert!(!sql_like_match("ab", "a_c"));
    }

    #[test]
    fn datatype_info_returns_37_rows_and_filters_by_sql_type() {
        let all = execute_sp_datatype_info_100(&[]);
        assert_eq!(all.rows.len(), 37);
        assert_eq!(all.columns.len(), 20);

        let int_only = execute_sp_datatype_info_100(&[EvalArg {
            name: Some("@data_type".to_string()),
            value: Some("4".to_string()),
        }]);
        assert_eq!(int_only.rows.len(), 2);
    }
}

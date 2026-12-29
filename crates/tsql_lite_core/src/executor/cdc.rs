use std::collections::HashMap;
use std::sync::Arc;

use crate::catalog::{Catalog, ColumnDef, TableDef};
use crate::error::DbError;
use crate::executor::clock::Clock;
use crate::executor::database_catalog::{db_schema_key, DB_SCHEMA_SEP};
use crate::executor::model::BoundTable;
use crate::executor::result::QueryResult;
use crate::executor::value_ops::compare_values;
use crate::storage::{Storage, StoredRow};
use crate::types::{DataType, Value};

pub(crate) const CDC_SCHEMA: &str = "cdc";
pub(crate) const CHANGE_TABLES_TABLE: &str = "change_tables";

pub(crate) const OP_DELETE: i32 = 1;
pub(crate) const OP_INSERT: i32 = 2;
pub(crate) const OP_UPDATE_BEFORE: i32 = 3;
pub(crate) const OP_UPDATE_AFTER: i32 = 4;

const CT_COL_START_LSN: usize = 0;
const CT_COL_SEQVAL: usize = 2;
const CT_COL_OPERATION: usize = 3;
const CT_COL_UPDATE_MASK: usize = 4;
const CT_FIRST_DATA_COL: usize = 5;

const LSN_ZERO: [u8; 10] = [0u8; 10];

pub(crate) fn lsn_from_u128(v: u128) -> Vec<u8> {
    let bytes = v.to_be_bytes();
    bytes[6..16].to_vec()
}

pub(crate) fn lsn_to_u128(bytes: &[u8]) -> u128 {
    let mut padded = [0u8; 16];
    let len = bytes.len().min(10);
    padded[16 - len..].copy_from_slice(&bytes[bytes.len() - len..]);
    u128::from_be_bytes(padded)
}

pub(crate) fn increment_lsn(bytes: &[u8]) -> Vec<u8> {
    lsn_from_u128(lsn_to_u128(bytes).saturating_add(1))
}

pub(crate) fn decrement_lsn(bytes: &[u8]) -> Vec<u8> {
    lsn_from_u128(lsn_to_u128(bytes).saturating_sub(1))
}

pub(crate) fn cdc_schema_for_db(catalog: &dyn Catalog, db_name: &str) -> String {
    if crate::executor::database_catalog::is_user_database(catalog, db_name) {
        db_schema_key(db_name, CDC_SCHEMA)
    } else {
        CDC_SCHEMA.to_string()
    }
}

pub(crate) fn cdc_schema_for_table_schema(table_schema: &str) -> String {
    if let Some((db, _)) = table_schema.split_once(DB_SCHEMA_SEP) {
        format!("{db}{DB_SCHEMA_SEP}{CDC_SCHEMA}")
    } else {
        CDC_SCHEMA.to_string()
    }
}

fn bare_schema_name(schema: &str) -> &str {
    schema
        .split_once(DB_SCHEMA_SEP)
        .map(|(_, s)| s)
        .unwrap_or(schema)
}

pub(crate) fn is_cdc_table(table: &TableDef) -> bool {
    bare_schema_name(&table.schema_name).eq_ignore_ascii_case(CDC_SCHEMA)
}

pub(crate) fn is_cdc_enabled_for_db(catalog: &dyn Catalog, db_name: &str) -> bool {
    let cdc_schema = cdc_schema_for_db(catalog, db_name);
    catalog
        .find_table(&cdc_schema, CHANGE_TABLES_TABLE)
        .is_some()
}

pub(crate) fn is_table_tracked_by_cdc(catalog: &dyn Catalog, table: &TableDef) -> bool {
    if is_cdc_table(table) {
        return false;
    }
    let cdc_schema = cdc_schema_for_table_schema(&table.schema_name);
    if catalog
        .find_table(&cdc_schema, CHANGE_TABLES_TABLE)
        .is_none()
    {
        return false;
    }
    let default_ct = format!("{}_{}_CT", bare_schema_name(&table.schema_name), table.name);
    if catalog.find_table(&cdc_schema, &default_ct).is_some() {
        return true;
    }
    let suffix = format!("_{}_CT", table.name).to_ascii_lowercase();
    catalog.get_tables().iter().any(|t| {
        t.schema_name.eq_ignore_ascii_case(&cdc_schema)
            && t.name.to_ascii_lowercase().ends_with(&suffix)
    })
}

fn make_col(catalog: &mut dyn Catalog, name: &str, data_type: DataType, nullable: bool) -> ColumnDef {
    ColumnDef {
        id: catalog.alloc_column_id(),
        name: name.to_string(),
        data_type,
        nullable,
        primary_key: false,
        unique: false,
        identity: None,
        default: None,
        default_constraint_name: None,
        check: None,
        check_constraint_name: None,
        computed_expr: None,
        collation: None,
        is_clustered: false,
        ansi_padding_on: true,
        is_rowversion: false,
    }
}

fn change_tables_def(catalog: &mut dyn Catalog, cdc_schema: &str, schema_id: u32) -> TableDef {
    TableDef {
        id: catalog.alloc_table_id(),
        schema_id,
        schema_name: cdc_schema.to_string(),
        name: CHANGE_TABLES_TABLE.to_string(),
        columns: vec![
            make_col(catalog, "object_id", DataType::Int, false),
            make_col(catalog, "version", DataType::Int, true),
            make_col(catalog, "source_object_id", DataType::Int, true),
            make_col(catalog, "capture_instance", DataType::NVarChar { max_len: 128 }, false),
            make_col(catalog, "start_lsn", DataType::Binary { len: 10 }, true),
            make_col(catalog, "end_lsn", DataType::Binary { len: 10 }, true),
            make_col(catalog, "supports_net_changes", DataType::Bit, true),
            make_col(catalog, "has_drop_pending", DataType::Bit, true),
            make_col(catalog, "role_name", DataType::NVarChar { max_len: 128 }, true),
            make_col(catalog, "index_name", DataType::NVarChar { max_len: 128 }, true),
            make_col(catalog, "filegroup_name", DataType::NVarChar { max_len: 128 }, true),
            make_col(catalog, "create_date", DataType::DateTime, true),
            make_col(catalog, "partition_switch", DataType::Bit, true),
        ],
        check_constraints: Vec::new(),
        foreign_keys: Vec::new(),
        unique_constraints: Vec::new(),
    }
}

pub(crate) fn enable_db(
    catalog: &mut dyn Catalog,
    storage: &mut dyn Storage,
    db_name: &str,
) -> Result<bool, DbError> {
    let cdc_schema = cdc_schema_for_db(catalog, db_name);
    if catalog
        .find_table(&cdc_schema, CHANGE_TABLES_TABLE)
        .is_some()
    {
        return Ok(false);
    }
    let schema_id = if let Some(id) = catalog.get_schema_id(&cdc_schema) {
        id
    } else {
        catalog.create_schema(&cdc_schema)?;
        catalog
            .get_schema_id(&cdc_schema)
            .ok_or_else(|| DbError::schema_not_found(&cdc_schema))?
    };
    let table = change_tables_def(catalog, &cdc_schema, schema_id);
    let table_id = table.id;
    catalog.register_table(table);
    storage.ensure_table(table_id)?;
    Ok(true)
}

pub(crate) fn disable_db(
    catalog: &mut dyn Catalog,
    storage: &mut dyn Storage,
    db_name: &str,
) -> Result<(), DbError> {
    let cdc_schema = cdc_schema_for_db(catalog, db_name);
    if catalog
        .find_table(&cdc_schema, CHANGE_TABLES_TABLE)
        .is_none()
    {
        // SQL Server prints an informational message (not a TRY/CATCH-caught error).
        return Ok(());
    }
    let to_drop: Vec<(String, u32)> = catalog
        .get_tables()
        .iter()
        .filter(|t| t.schema_name.eq_ignore_ascii_case(&cdc_schema))
        .map(|t| (t.name.clone(), t.id))
        .collect();
    for (name, id) in to_drop {
        catalog.drop_table(&cdc_schema, &name)?;
        let _ = storage.remove_table(id);
    }
    Ok(())
}

struct CaptureEntry {
    ct_table_name: String,
    ct_table_id: u32,
    capture_instance: String,
    source_schema: String,
    source_table: String,
    source_object_id: u32,
    supports_net_changes: bool,
    start_lsn: Vec<u8>,
    captured_columns: Vec<String>,
    index_columns: Vec<String>,
    role_name: Option<String>,
    index_name: Option<String>,
    create_date: Value,
}

fn read_change_entries(
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    cdc_schema: &str,
) -> Result<Vec<CaptureEntry>, DbError> {
    let Some(ct_meta) = catalog.find_table(cdc_schema, CHANGE_TABLES_TABLE) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for entry in storage.scan_rows(ct_meta.id)? {
        let row = entry?;
        if row.deleted || row.values.len() < 13 {
            continue;
        }
        let ct_table_id = row.values[0].to_integer_i64().unwrap_or(0) as u32;
        let source_object_id = row.values[2].to_integer_i64().unwrap_or(0) as u32;
        let capture_instance = row.values[3].to_string_value();
        let start_lsn = match &row.values[4] {
            Value::Binary(b) | Value::VarBinary(b) => b.clone(),
            _ => LSN_ZERO.to_vec(),
        };
        let supports_net_changes = matches!(row.values[6], Value::Bit(true));
        let role_name = if row.values[8].is_null() {
            None
        } else {
            Some(row.values[8].to_string_value())
        };
        let index_name = if row.values[9].is_null() {
            None
        } else {
            Some(row.values[9].to_string_value())
        };
        let create_date = row.values[11].clone();
        let ct_table_name = format!("{capture_instance}_CT");
        let src_table_def = catalog
            .get_tables()
            .iter()
            .find(|t| t.id == source_object_id);
        let (source_schema, source_table, index_columns) = if let Some(t) = src_table_def {
            (
                bare_schema_name(&t.schema_name).to_string(),
                t.name.clone(),
                t.columns
                    .iter()
                    .filter(|c| c.primary_key)
                    .map(|c| c.name.clone())
                    .collect(),
            )
        } else {
            (String::new(), String::new(), Vec::new())
        };
        let captured_columns = catalog
            .find_table(cdc_schema, &ct_table_name)
            .map(|ct| {
                let end = ct.columns.len().saturating_sub(1);
                if end > CT_FIRST_DATA_COL {
                    ct.columns[CT_FIRST_DATA_COL..end]
                        .iter()
                        .map(|c| c.name.clone())
                        .collect()
                } else {
                    Vec::new()
                }
            })
            .unwrap_or_default();
        out.push(CaptureEntry {
            ct_table_name,
            ct_table_id,
            capture_instance,
            source_schema,
            source_table,
            source_object_id,
            supports_net_changes,
            start_lsn,
            captured_columns,
            index_columns,
            role_name,
            index_name,
            create_date,
        });
    }
    Ok(out)
}

fn parse_col_list(raw: &str) -> Vec<String> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    raw.split(',')
        .map(|s| s.trim().trim_matches(&['[', ']'][..]).to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn next_lsn_in_db(
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    cdc_schema: &str,
) -> Result<u128, DbError> {
    let entries = read_change_entries(catalog, storage, cdc_schema)?;
    let mut max_lsn = 0u128;
    for e in &entries {
        max_lsn = max_lsn.max(lsn_to_u128(&e.start_lsn));
        if let Some(ct) = catalog.find_table(cdc_schema, &e.ct_table_name) {
            for r in storage.scan_rows(ct.id)? {
                let row = r?;
                if row.deleted {
                    continue;
                }
                if let Some(Value::Binary(b) | Value::VarBinary(b)) = row.values.get(CT_COL_START_LSN) {
                    max_lsn = max_lsn.max(lsn_to_u128(b));
                }
                if let Some(Value::Binary(b) | Value::VarBinary(b)) = row.values.get(CT_COL_SEQVAL) {
                    max_lsn = max_lsn.max(lsn_to_u128(b));
                }
            }
        }
    }
    Ok(max_lsn + 1)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn enable_table(
    catalog: &mut dyn Catalog,
    storage: &mut dyn Storage,
    clock: &dyn Clock,
    db_name: &str,
    source_schema: &str,
    source_name: &str,
    role_name: Option<&str>,
    capture_instance: Option<&str>,
    supports_net_changes: bool,
    captured_column_list: Option<&str>,
) -> Result<(), DbError> {
    let cdc_schema = cdc_schema_for_db(catalog, db_name);
    let Some(meta_table_id) = catalog
        .find_table(&cdc_schema, CHANGE_TABLES_TABLE)
        .map(|t| t.id)
    else {
        return Err(DbError::Custom {
            class: 16,
            number: 22901,
            message: format!(
                "The database '{}' is not enabled for Change Data Capture. Ensure that the correct database context is set and retry the operation. To report on the databases enabled for Change Data Capture, query the is_cdc_enabled column in the sys.databases catalog view.",
                db_name
            ),
        });
    };
    let scoped_src_schema = if crate::executor::database_catalog::is_user_database(catalog, db_name)
        && !source_schema.contains(DB_SCHEMA_SEP)
    {
        db_schema_key(db_name, source_schema)
    } else {
        source_schema.to_string()
    };
    let src_table = catalog
        .find_table(&scoped_src_schema, source_name)
        .cloned()
        .ok_or_else(|| {
            DbError::Execution(format!(
                "Could not find source table '{}.{}'.",
                source_schema, source_name
            ))
        })?;
    let instance = capture_instance
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{}_{}", source_schema, src_table.name));
    let ct_table_name = format!("{}_CT", instance);
    if catalog.find_table(&cdc_schema, &ct_table_name).is_some() {
        return Err(DbError::Execution(format!(
            "A capture instance named '{}' already exists for table '{}.{}'.",
            instance, source_schema, src_table.name
        )));
    }

    let pk_cols: Vec<String> = src_table
        .columns
        .iter()
        .filter(|c| c.primary_key)
        .map(|c| c.name.clone())
        .collect();
    if supports_net_changes && pk_cols.is_empty() {
        return Err(DbError::Custom {
            class: 16,
            number: 22939,
            message: "The parameter @supports_net_changes is set to 1, but the source table does not have a primary key defined and no alternate unique index has been specified.".into(),
        });
    }

    let selected_cols: Vec<ColumnDef> = if let Some(list_raw) = captured_column_list {
        let wanted = parse_col_list(list_raw);
        let mut cols = Vec::with_capacity(wanted.len());
        for w in wanted {
            let c = src_table
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(&w))
                .ok_or_else(|| {
                    DbError::Execution(format!(
                        "Column '{}' not found in source table '{}.{}'.",
                        w, source_schema, src_table.name
                    ))
                })?;
            cols.push(c.clone());
        }
        cols
    } else {
        src_table.columns.clone()
    };

    let cdc_schema_id = catalog
        .get_schema_id(&cdc_schema)
        .ok_or_else(|| DbError::schema_not_found(&cdc_schema))?;
    let mut ct_cols = vec![
        make_col(catalog, "__$start_lsn", DataType::Binary { len: 10 }, false),
        make_col(catalog, "__$end_lsn", DataType::Binary { len: 10 }, true),
        make_col(catalog, "__$seqval", DataType::Binary { len: 10 }, false),
        make_col(catalog, "__$operation", DataType::Int, false),
        make_col(catalog, "__$update_mask", DataType::VarBinary { max_len: 128 }, true),
    ];
    for c in &selected_cols {
        ct_cols.push(make_col(catalog, &c.name, c.data_type.clone(), true));
    }
    ct_cols.push(make_col(catalog, "__$command_id", DataType::Int, true));

    let ct_table = TableDef {
        id: catalog.alloc_table_id(),
        schema_id: cdc_schema_id,
        schema_name: cdc_schema.clone(),
        name: ct_table_name.clone(),
        columns: ct_cols,
        check_constraints: Vec::new(),
        foreign_keys: Vec::new(),
        unique_constraints: Vec::new(),
    };
    let ct_table_id = ct_table.id;
    catalog.register_table(ct_table);
    storage.ensure_table(ct_table_id)?;

    let start_lsn = lsn_from_u128(next_lsn_in_db(catalog, storage, &cdc_schema)?);
    let pk_index_name = if pk_cols.is_empty() {
        Value::Null
    } else {
        Value::NVarChar(format!("PK_{}_{}", src_table.name, src_table.id))
    };
    let meta_row = StoredRow {
        values: vec![
            Value::Int(ct_table_id as i32),
            Value::Int(1),
            Value::Int(src_table.id as i32),
            Value::NVarChar(instance),
            Value::Binary(start_lsn),
            Value::Null,
            Value::Bit(supports_net_changes),
            Value::Bit(false),
            role_name
                .map(|r| Value::NVarChar(r.to_string()))
                .unwrap_or(Value::Null),
            pk_index_name,
            Value::Null,
            Value::DateTime(clock.now_datetime_literal()),
            Value::Bit(false),
        ],
        deleted: false,
    };
    storage.insert_row(meta_table_id, meta_row)?;
    Ok(())
}

pub(crate) fn disable_table(
    catalog: &mut dyn Catalog,
    storage: &mut dyn Storage,
    db_name: &str,
    source_schema: &str,
    source_name: &str,
    capture_instance: &str,
) -> Result<(), DbError> {
    let cdc_schema = cdc_schema_for_db(catalog, db_name);
    let Some(meta_table_id) = catalog
        .find_table(&cdc_schema, CHANGE_TABLES_TABLE)
        .map(|t| t.id)
    else {
        return Err(DbError::Custom {
            class: 16,
            number: 22901,
            message: format!(
                "The database '{}' is not enabled for Change Data Capture. Ensure that the correct database context is set and retry the operation. To report on the databases enabled for Change Data Capture, query the is_cdc_enabled column in the sys.databases catalog view.",
                db_name
            ),
        });
    };
    let rows: Vec<(usize, StoredRow)> = storage
        .scan_rows(meta_table_id)?
        .enumerate()
        .filter_map(|(idx, r)| r.ok().filter(|row| !row.deleted).map(|row| (idx, row)))
        .collect();
    let mut matched = None;
    for (idx, row) in rows {
        let src_obj_id = row.values[2].to_integer_i64().unwrap_or(0) as u32;
        let ci = row.values[3].to_string_value();
        let (ss, st) = catalog
            .get_tables()
            .iter()
            .find(|t| t.id == src_obj_id)
            .map(|t| (bare_schema_name(&t.schema_name).to_string(), t.name.clone()))
            .unwrap_or_default();
        if (capture_instance.eq_ignore_ascii_case("all") || ci.eq_ignore_ascii_case(capture_instance))
            && ss.eq_ignore_ascii_case(source_schema)
            && st.eq_ignore_ascii_case(source_name)
        {
            matched = Some((idx, format!("{ci}_CT")));
            break;
        }
    }
    let Some((meta_idx, ct_name)) = matched else {
        return Err(DbError::Execution(format!(
            "Capture instance '{}' not found for table '{}.{}'.",
            capture_instance, source_schema, source_name
        )));
    };
    storage.delete_row(meta_table_id, meta_idx)?;
    if let Some(ct_id) = catalog.find_table(&cdc_schema, &ct_name).map(|t| t.id) {
        catalog.drop_table(&cdc_schema, &ct_name)?;
        let _ = storage.remove_table(ct_id);
    }
    Ok(())
}

pub(crate) fn help_change_data_capture(
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    db_name: &str,
    filter_schema: Option<&str>,
    filter_table: Option<&str>,
) -> Result<QueryResult, DbError> {
    let cdc_schema = cdc_schema_for_db(catalog, db_name);
    let entries = read_change_entries(catalog, storage, &cdc_schema)?;
    let mut rows = Vec::new();
    for e in entries {
        if let Some(fs) = filter_schema {
            if !e.source_schema.eq_ignore_ascii_case(fs) {
                continue;
            }
        }
        if let Some(ft) = filter_table {
            if !e.source_table.eq_ignore_ascii_case(ft) {
                continue;
            }
        }
        let idx_list = e
            .index_columns
            .iter()
            .map(|c| format!("[{c}]"))
            .collect::<Vec<_>>()
            .join(", ");
        let cap_list = e
            .captured_columns
            .iter()
            .map(|c| format!("[{c}]"))
            .collect::<Vec<_>>()
            .join(", ");
        rows.push(vec![
            Value::NVarChar(e.source_schema),
            Value::NVarChar(e.source_table),
            Value::NVarChar(e.capture_instance),
            Value::Int(e.ct_table_id as i32),
            Value::Int(e.source_object_id as i32),
            Value::Binary(e.start_lsn),
            Value::Null,
            Value::Bit(e.supports_net_changes),
            Value::Null,
            e.role_name.map(Value::NVarChar).unwrap_or(Value::Null),
            e.index_name.map(Value::NVarChar).unwrap_or(Value::Null),
            Value::Null,
            e.create_date,
            if idx_list.is_empty() {
                Value::Null
            } else {
                Value::NVarChar(idx_list)
            },
            Value::NVarChar(cap_list),
        ]);
    }
    Ok(QueryResult {
        columns: vec![
            "source_schema".into(),
            "source_table".into(),
            "capture_instance".into(),
            "object_id".into(),
            "source_object_id".into(),
            "start_lsn".into(),
            "end_lsn".into(),
            "supports_net_changes".into(),
            "has_drop_pending".into(),
            "role_name".into(),
            "index_name".into(),
            "filegroup_name".into(),
            "create_date".into(),
            "index_column_list".into(),
            "captured_column_list".into(),
        ],
        column_types: vec![
            DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 },
            DataType::Int,
            DataType::Int,
            DataType::Binary { len: 10 },
            DataType::Binary { len: 10 },
            DataType::Bit,
            DataType::Bit,
            DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 },
            DataType::NVarChar { max_len: 128 },
            DataType::DateTime,
            DataType::NVarChar { max_len: 4000 },
            DataType::NVarChar { max_len: 4000 },
        ],
        column_nullabilities: vec![
            false, false, false, false, false, true, true, true, true, true, true, true, true,
            true, true,
        ],
        rows,
        ..Default::default()
    })
}

fn active_captures_for_table(
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    table: &TableDef,
) -> Result<Vec<CaptureEntry>, DbError> {
    if is_cdc_table(table) {
        return Ok(Vec::new());
    }
    let cdc_schema = cdc_schema_for_table_schema(&table.schema_name);
    if catalog
        .find_table(&cdc_schema, CHANGE_TABLES_TABLE)
        .is_none()
    {
        return Ok(Vec::new());
    }
    let entries = read_change_entries(catalog, storage, &cdc_schema)?;
    Ok(entries
        .into_iter()
        .filter(|e| e.source_object_id == table.id)
        .collect())
}

fn captured_col_positions(table: &TableDef, captured_columns: &[String]) -> Vec<usize> {
    captured_columns
        .iter()
        .filter_map(|cn| {
            table
                .columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(cn))
        })
        .collect()
}

fn build_update_mask(old_row: &StoredRow, new_row: &StoredRow, positions: &[usize]) -> Vec<u8> {
    let byte_len = positions.len().div_ceil(8).max(1);
    let mut mask = vec![0u8; byte_len];
    for (ordinal, &pos) in positions.iter().enumerate() {
        let ov = old_row.values.get(pos).unwrap_or(&Value::Null);
        let nv = new_row.values.get(pos).unwrap_or(&Value::Null);
        let changed = match (ov.is_null(), nv.is_null()) {
            (true, true) => false,
            (true, false) | (false, true) => true,
            (false, false) => compare_values(ov, nv) != std::cmp::Ordering::Equal,
        };
        if changed {
            mask[ordinal / 8] |= 1u8 << (ordinal % 8);
        }
    }
    mask
}

#[allow(clippy::too_many_arguments)]
fn push_ct_row(
    storage: &mut dyn Storage,
    ct_table_id: u32,
    start_lsn: &[u8],
    seqval: &[u8],
    op: i32,
    update_mask: Option<Vec<u8>>,
    src_row: &StoredRow,
    positions: &[usize],
) -> Result<(), DbError> {
    let mut values = Vec::with_capacity(CT_FIRST_DATA_COL + positions.len() + 1);
    values.push(Value::Binary(start_lsn.to_vec()));
    values.push(Value::Null);
    values.push(Value::Binary(seqval.to_vec()));
    values.push(Value::Int(op));
    values.push(update_mask.map(Value::VarBinary).unwrap_or(Value::Null));
    for &pos in positions {
        values.push(src_row.values.get(pos).cloned().unwrap_or(Value::Null));
    }
    values.push(Value::Int(1));
    storage.insert_row(
        ct_table_id,
        StoredRow {
            values,
            deleted: false,
        },
    )?;
    Ok(())
}

fn all_ones_update_mask(col_count: usize) -> Vec<u8> {
    let byte_len = col_count.div_ceil(8).max(1);
    let mut mask = vec![0u8; byte_len];
    for ordinal in 0..col_count {
        mask[ordinal / 8] |= 1u8 << (ordinal % 8);
    }
    mask
}

pub(crate) fn capture_insert(
    catalog: &dyn Catalog,
    storage: &mut dyn Storage,
    table: &TableDef,
    row: &StoredRow,
) -> Result<(), DbError> {
    let captures = active_captures_for_table(catalog, storage, table)?;
    if captures.is_empty() {
        return Ok(());
    }
    let cdc_schema = cdc_schema_for_table_schema(&table.schema_name);
    let lsn_num = next_lsn_in_db(catalog, storage, &cdc_schema)?;
    let start_lsn = lsn_from_u128(lsn_num);
    let seqval = lsn_from_u128(lsn_num + 1);
    for e in captures {
        let positions = captured_col_positions(table, &e.captured_columns);
        let mask = all_ones_update_mask(positions.len());
        push_ct_row(
            storage,
            e.ct_table_id,
            &start_lsn,
            &seqval,
            OP_INSERT,
            Some(mask),
            row,
            &positions,
        )?;
    }
    Ok(())
}

pub(crate) fn capture_update(
    catalog: &dyn Catalog,
    storage: &mut dyn Storage,
    table: &TableDef,
    old_row: &StoredRow,
    new_row: &StoredRow,
) -> Result<(), DbError> {
    let captures = active_captures_for_table(catalog, storage, table)?;
    if captures.is_empty() {
        return Ok(());
    }
    let cdc_schema = cdc_schema_for_table_schema(&table.schema_name);
    let base_lsn = next_lsn_in_db(catalog, storage, &cdc_schema)?;
    let start_lsn = lsn_from_u128(base_lsn);
    let seq_before = lsn_from_u128(base_lsn + 1);
    let seq_after = lsn_from_u128(base_lsn + 2);
    for e in captures {
        let positions = captured_col_positions(table, &e.captured_columns);
        let mask = build_update_mask(old_row, new_row, &positions);
        push_ct_row(
            storage,
            e.ct_table_id,
            &start_lsn,
            &seq_before,
            OP_UPDATE_BEFORE,
            Some(mask.clone()),
            old_row,
            &positions,
        )?;
        push_ct_row(
            storage,
            e.ct_table_id,
            &start_lsn,
            &seq_after,
            OP_UPDATE_AFTER,
            Some(mask),
            new_row,
            &positions,
        )?;
    }
    Ok(())
}

pub(crate) fn capture_delete(
    catalog: &dyn Catalog,
    storage: &mut dyn Storage,
    table: &TableDef,
    old_row: &StoredRow,
) -> Result<(), DbError> {
    let captures = active_captures_for_table(catalog, storage, table)?;
    if captures.is_empty() {
        return Ok(());
    }
    let cdc_schema = cdc_schema_for_table_schema(&table.schema_name);
    let lsn_num = next_lsn_in_db(catalog, storage, &cdc_schema)?;
    let start_lsn = lsn_from_u128(lsn_num);
    let seqval = lsn_from_u128(lsn_num + 1);
    for e in captures {
        let positions = captured_col_positions(table, &e.captured_columns);
        let mask = all_ones_update_mask(positions.len());
        push_ct_row(
            storage,
            e.ct_table_id,
            &start_lsn,
            &seqval,
            OP_DELETE,
            Some(mask),
            old_row,
            &positions,
        )?;
    }
    Ok(())
}

pub(crate) fn get_min_lsn(
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    db_name: &str,
    capture_instance: &str,
) -> Vec<u8> {
    let cdc_schema = cdc_schema_for_db(catalog, db_name);
    let Ok(entries) = read_change_entries(catalog, storage, &cdc_schema) else {
        return LSN_ZERO.to_vec();
    };
    entries
        .into_iter()
        .find(|e| e.capture_instance.eq_ignore_ascii_case(capture_instance))
        .map(|e| e.start_lsn)
        .unwrap_or_else(|| LSN_ZERO.to_vec())
}

pub(crate) fn get_max_lsn(
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    db_name: &str,
) -> Option<Vec<u8>> {
    let cdc_schema = cdc_schema_for_db(catalog, db_name);
    let entries = read_change_entries(catalog, storage, &cdc_schema).ok()?;
    let mut max_lsn: Option<u128> = None;
    for e in entries {
        let Some(ct) = catalog.find_table(&cdc_schema, &e.ct_table_name) else {
            continue;
        };
        let Ok(scan) = storage.scan_rows(ct.id) else {
            continue;
        };
        for r in scan {
            let Ok(row) = r else {
                continue;
            };
            if row.deleted {
                continue;
            }
            if let Some(Value::Binary(b) | Value::VarBinary(b)) = row.values.get(CT_COL_START_LSN) {
                let v = lsn_to_u128(b);
                max_lsn = Some(max_lsn.map_or(v, |m| m.max(v)));
            }
        }
    }
    max_lsn.map(lsn_from_u128)
}

fn find_capture_entry(
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    db_name: &str,
    capture_instance: &str,
) -> Result<(String, CaptureEntry), DbError> {
    let cdc_schema = cdc_schema_for_db(catalog, db_name);
    let entries = read_change_entries(catalog, storage, &cdc_schema)?;
    let entry = entries
        .into_iter()
        .find(|e| e.capture_instance.eq_ignore_ascii_case(capture_instance))
        .ok_or_else(|| {
            DbError::Execution(format!(
                "Capture instance '{}' does not exist.",
                capture_instance
            ))
        })?;
    Ok((cdc_schema, entry))
}

fn row_lsn_in_range(row: &StoredRow, from: u128, to: u128) -> bool {
    let Some(Value::Binary(b) | Value::VarBinary(b)) = row.values.get(CT_COL_START_LSN) else {
        return false;
    };
    let v = lsn_to_u128(b);
    v >= from && v <= to
}

fn tvf_output_table_def(
    ct_table: &TableDef,
    tvf_name: &str,
    include_seqval: bool,
) -> TableDef {
    let mut columns = vec![ct_table.columns[CT_COL_START_LSN].clone()];
    if include_seqval {
        columns.push(ct_table.columns[CT_COL_SEQVAL].clone());
    }
    columns.push(ct_table.columns[CT_COL_OPERATION].clone());
    columns.push(ct_table.columns[CT_COL_UPDATE_MASK].clone());
    for c in &ct_table.columns[CT_FIRST_DATA_COL..ct_table.columns.len() - 1] {
        columns.push(c.clone());
    }
    TableDef {
        id: 0,
        schema_id: 0,
        schema_name: CDC_SCHEMA.to_string(),
        name: tvf_name.to_string(),
        columns,
        check_constraints: Vec::new(),
        foreign_keys: Vec::new(),
        unique_constraints: Vec::new(),
    }
}

fn project_ct_row(row: &StoredRow, include_seqval: bool) -> StoredRow {
    let end = row.values.len().saturating_sub(1); // omit __$command_id
    let mut values = Vec::with_capacity(end);
    values.push(row.values[CT_COL_START_LSN].clone());
    if include_seqval {
        values.push(row.values[CT_COL_SEQVAL].clone());
    }
    values.push(row.values[CT_COL_OPERATION].clone());
    values.push(row.values[CT_COL_UPDATE_MASK].clone());
    for v in &row.values[CT_FIRST_DATA_COL..end] {
        values.push(v.clone());
    }
    StoredRow {
        values,
        deleted: false,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn bind_all_changes_tvf(
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    db_name: &str,
    capture_instance: &str,
    from_lsn: &[u8],
    to_lsn: &[u8],
    row_filter: &str,
    alias: &str,
) -> Result<BoundTable, DbError> {
    let (cdc_schema, entry) = find_capture_entry(catalog, storage, db_name, capture_instance)?;
    let ct_table = catalog
        .find_table(&cdc_schema, &entry.ct_table_name)
        .ok_or_else(|| {
            DbError::Execution(format!("Change table '{}' not found.", entry.ct_table_name))
        })?;
    let include_update_old = match row_filter.trim().to_ascii_lowercase().as_str() {
        "all" => false,
        "all update old" => true,
        other => {
            return Err(DbError::Execution(format!(
                "Invalid row filter option '{}' for cdc.fn_cdc_get_all_changes_{}.",
                other, capture_instance
            )));
        }
    };
    let from = lsn_to_u128(from_lsn);
    let to = lsn_to_u128(to_lsn);
    let mut rows = Vec::new();
    for r in storage.scan_rows(ct_table.id)? {
        let row = r?;
        if row.deleted || !row_lsn_in_range(&row, from, to) {
            continue;
        }
        let op = row.values[CT_COL_OPERATION].to_integer_i64().unwrap_or(0) as i32;
        if op == OP_UPDATE_BEFORE && !include_update_old {
            continue;
        }
        rows.push(project_ct_row(&row, true));
    }
    rows.sort_by(|a, b| {
        let la = value_as_lsn_u128(&a.values[0]);
        let lb = value_as_lsn_u128(&b.values[0]);
        la.cmp(&lb).then_with(|| {
            let sa = value_as_lsn_u128(&a.values[1]);
            let sb = value_as_lsn_u128(&b.values[1]);
            sa.cmp(&sb)
        })
    });
    Ok(BoundTable {
        table: Arc::new(tvf_output_table_def(
            ct_table,
            &format!("fn_cdc_get_all_changes_{}", capture_instance),
            true,
        )),
        alias: Arc::from(alias),
        virtual_rows: Some(crate::executor::model::wrap_virtual_rows(rows)),
    })
}

fn value_as_lsn_u128(v: &Value) -> u128 {
    match v {
        Value::Binary(b) | Value::VarBinary(b) => lsn_to_u128(b),
        _ => 0,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn bind_net_changes_tvf(
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    db_name: &str,
    capture_instance: &str,
    from_lsn: &[u8],
    to_lsn: &[u8],
    row_filter: &str,
    alias: &str,
) -> Result<BoundTable, DbError> {
    let (cdc_schema, entry) = find_capture_entry(catalog, storage, db_name, capture_instance)?;
    if !entry.supports_net_changes {
        return Err(DbError::Execution(format!(
            "Capture instance '{}' does not support net changes.",
            capture_instance
        )));
    }
    let ct_table = catalog
        .find_table(&cdc_schema, &entry.ct_table_name)
        .ok_or_else(|| {
            DbError::Execution(format!("Change table '{}' not found.", entry.ct_table_name))
        })?;
    let filter_mode = row_filter.trim().to_ascii_lowercase();
    if !matches!(
        filter_mode.as_str(),
        "all" | "all with mask" | "all with merge"
    ) {
        return Err(DbError::Execution(format!(
            "Invalid row filter option '{}' for cdc.fn_cdc_get_net_changes_{}.",
            filter_mode, capture_instance
        )));
    }

    let pk_positions: Vec<usize> = entry
        .index_columns
        .iter()
        .filter_map(|pk| {
            entry
                .captured_columns
                .iter()
                .position(|c| c.eq_ignore_ascii_case(pk))
                .map(|p| CT_FIRST_DATA_COL + p)
        })
        .collect();
    if pk_positions.is_empty() {
        return Err(DbError::Execution(format!(
            "Capture instance '{}' is missing primary key columns for net changes.",
            capture_instance
        )));
    }

    let from = lsn_to_u128(from_lsn);
    let to = lsn_to_u128(to_lsn);
    let mut events: Vec<StoredRow> = Vec::new();
    for r in storage.scan_rows(ct_table.id)? {
        let row = r?;
        if row.deleted || !row_lsn_in_range(&row, from, to) {
            continue;
        }
        let op = row.values[CT_COL_OPERATION].to_integer_i64().unwrap_or(0) as i32;
        if op == OP_UPDATE_BEFORE {
            continue;
        }
        events.push(row);
    }
    events.sort_by_key(|row| {
        let lsn = value_as_lsn_u128(&row.values[CT_COL_START_LSN]);
        let seq = value_as_lsn_u128(&row.values[CT_COL_SEQVAL]);
        (lsn, seq)
    });

    // Fold per-PK event sequence into net change:
    //   None + op      -> op
    //   I + U          -> I (keep new values)
    //   I + D          -> None (net no-op)
    //   U + U          -> U (OR update masks)
    //   U + D          -> D
    //   D + I          -> U (net update to new values)
    let mut per_pk: HashMap<String, Option<(i32, StoredRow)>> = HashMap::new();
    let mut order_keys: Vec<String> = Vec::new();
    for ev in events {
        let key = pk_positions
            .iter()
            .map(|&p| format!("{:?}", ev.values.get(p).unwrap_or(&Value::Null)))
            .collect::<Vec<_>>()
            .join("\x1f");
        let op = ev.values[CT_COL_OPERATION].to_integer_i64().unwrap_or(0) as i32;
        let slot = per_pk.entry(key.clone()).or_insert_with(|| {
            order_keys.push(key);
            None
        });
        match (slot.take(), op) {
            (None, o) => *slot = Some((o, ev)),
            (Some((OP_INSERT, _)), OP_UPDATE_AFTER) => {
                let mut r = ev;
                r.values[CT_COL_OPERATION] = Value::Int(OP_INSERT);
                r.values[CT_COL_UPDATE_MASK] = Value::Null;
                *slot = Some((OP_INSERT, r));
            }
            (Some((OP_INSERT, _)), OP_DELETE) => *slot = None,
            (Some((OP_UPDATE_AFTER, prev)), OP_UPDATE_AFTER) => {
                let mut r = ev;
                if let (
                    Some(Value::VarBinary(pm)),
                    Some(Value::VarBinary(cm)),
                ) = (
                    prev.values.get(CT_COL_UPDATE_MASK),
                    r.values.get(CT_COL_UPDATE_MASK),
                ) {
                    let len = pm.len().max(cm.len());
                    let mut merged = vec![0u8; len];
                    for (i, slot_byte) in merged.iter_mut().enumerate().take(len) {
                        *slot_byte =
                            pm.get(i).copied().unwrap_or(0) | cm.get(i).copied().unwrap_or(0);
                    }
                    r.values[CT_COL_UPDATE_MASK] = Value::VarBinary(merged);
                }
                *slot = Some((OP_UPDATE_AFTER, r));
            }
            (Some((OP_UPDATE_AFTER, _)), OP_DELETE) => *slot = Some((OP_DELETE, ev)),
            (Some((OP_DELETE, _)), OP_INSERT) => {
                let mut r = ev;
                r.values[CT_COL_OPERATION] = Value::Int(OP_UPDATE_AFTER);
                *slot = Some((OP_UPDATE_AFTER, r));
            }
            (_, o) => *slot = Some((o, ev)),
        }
    }

    let mut rows = Vec::new();
    for k in order_keys {
        if let Some(Some((op, mut row))) = per_pk.remove(&k) {
            if filter_mode == "all" {
                row.values[CT_COL_UPDATE_MASK] = Value::Null;
            } else if filter_mode == "all with merge" && matches!(op, OP_INSERT | OP_UPDATE_AFTER) {
                row.values[CT_COL_OPERATION] = Value::Int(5);
                row.values[CT_COL_UPDATE_MASK] = Value::Null;
            }
            rows.push(project_ct_row(&row, false));
        }
    }
    Ok(BoundTable {
        table: Arc::new(tvf_output_table_def(
            ct_table,
            &format!("fn_cdc_get_net_changes_{}", capture_instance),
            false,
        )),
        alias: Arc::from(alias),
        virtual_rows: Some(crate::executor::model::wrap_virtual_rows(rows)),
    })
}

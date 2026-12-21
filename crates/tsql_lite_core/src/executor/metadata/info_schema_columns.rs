use super::VirtualTable;
use super::{
    char_max_length, char_octet_length, charset_name, column_collation_name_val,
    datetime_precision_val, numeric_precision, numeric_precision_radix, numeric_scale_val,
    schema_name_by_id, type_name, virtual_table_def, DB_CATALOG,
};
use crate::catalog::Catalog;
use crate::executor::context::ExecutionContext;
use crate::storage::StoredRow;
use crate::types::{DataType, Value};

pub(super) fn lookup(name: &str) -> Option<Box<dyn VirtualTable>> {
    if name.eq_ignore_ascii_case("COLUMNS") {
        Some(Box::new(Columns))
    } else {
        None
    }
}

fn info_schema_numeric_meta(dt: &DataType) -> (Value, Value, Value) {
    if matches!(dt, DataType::Bit) {
        (Value::Null, Value::Null, Value::Null)
    } else {
        (
            numeric_precision(dt),
            numeric_precision_radix(dt),
            numeric_scale_val(dt),
        )
    }
}

struct Columns;

impl VirtualTable for Columns {
    fn definition(&self) -> crate::catalog::TableDef {
        virtual_table_def(
            "COLUMNS",
            vec![
                ("TABLE_CATALOG", DataType::VarChar { max_len: 128 }, false),
                ("TABLE_SCHEMA", DataType::VarChar { max_len: 128 }, false),
                ("TABLE_NAME", DataType::VarChar { max_len: 128 }, false),
                ("COLUMN_NAME", DataType::VarChar { max_len: 128 }, false),
                ("ORDINAL_POSITION", DataType::Int, false),
                ("COLUMN_DEFAULT", DataType::VarChar { max_len: 128 }, true),
                ("IS_NULLABLE", DataType::VarChar { max_len: 3 }, false),
                ("DATA_TYPE", DataType::VarChar { max_len: 128 }, false),
                ("CHARACTER_MAXIMUM_LENGTH", DataType::Int, true),
                ("CHARACTER_OCTET_LENGTH", DataType::Int, true),
                ("NUMERIC_PRECISION", DataType::TinyInt, true),
                ("NUMERIC_PRECISION_RADIX", DataType::SmallInt, true),
                ("NUMERIC_SCALE", DataType::Int, true),
                ("DATETIME_PRECISION", DataType::SmallInt, true),
                (
                    "CHARACTER_SET_CATALOG",
                    DataType::VarChar { max_len: 128 },
                    true,
                ),
                (
                    "CHARACTER_SET_SCHEMA",
                    DataType::VarChar { max_len: 128 },
                    true,
                ),
                (
                    "CHARACTER_SET_NAME",
                    DataType::VarChar { max_len: 128 },
                    true,
                ),
                (
                    "COLLATION_CATALOG",
                    DataType::VarChar { max_len: 128 },
                    true,
                ),
                ("COLLATION_SCHEMA", DataType::VarChar { max_len: 128 }, true),
                ("COLLATION_NAME", DataType::VarChar { max_len: 128 }, true),
                ("DOMAIN_CATALOG", DataType::VarChar { max_len: 128 }, true),
                ("DOMAIN_SCHEMA", DataType::VarChar { max_len: 128 }, true),
                ("DOMAIN_NAME", DataType::VarChar { max_len: 128 }, true),
            ],
        )
    }

    fn rows(&self, catalog: &dyn Catalog, ctx: &ExecutionContext) -> Vec<StoredRow> {
        let active_db = crate::executor::database_catalog::current_database_name(ctx);
        let catalog_name =
            if crate::executor::database_catalog::is_user_database(catalog, active_db) {
                active_db
            } else {
                DB_CATALOG
            };
        let mut rows = Vec::new();
        for t in catalog.get_tables() {
            if !crate::executor::database_catalog::schema_belongs_to_db(
                &t.schema_name,
                active_db,
                catalog,
            ) {
                continue;
            }
            let raw_schema = schema_name_by_id(catalog, t.schema_id);
            let schema =
                crate::executor::database_catalog::display_schema_name(&raw_schema).to_string();
            for (ordinal, c) in t.columns.iter().enumerate() {
                let (num_prec, num_radix, num_scale) = info_schema_numeric_meta(&c.data_type);
                let col_default = c
                    .default
                    .as_ref()
                    .map(|e| Value::VarChar(crate::executor::tooling::formatting::format_expr(e)))
                    .unwrap_or(Value::Null);
                rows.push(StoredRow {
                    values: vec![
                        Value::VarChar(catalog_name.to_string()),
                        Value::VarChar(schema.clone()),
                        Value::VarChar(t.name.clone()),
                        Value::VarChar(c.name.clone()),
                        Value::Int((ordinal + 1) as i32),
                        col_default,
                        Value::VarChar(if c.nullable { "YES" } else { "NO" }.to_string()),
                        Value::VarChar(type_name(&c.data_type)),
                        char_max_length(&c.data_type),
                        char_octet_length(&c.data_type),
                        num_prec,
                        num_radix,
                        num_scale,
                        datetime_precision_val(&c.data_type),
                        Value::Null,
                        Value::Null,
                        charset_name(&c.data_type),
                        Value::Null,
                        Value::Null,
                        column_collation_name_val(&c.data_type, c.collation.as_deref()),
                        Value::Null,
                        Value::Null,
                        Value::Null,
                    ],
                    deleted: false,
                });
            }
        }
        for v in catalog.get_views() {
            if !crate::executor::database_catalog::schema_belongs_to_db(
                &v.schema, active_db, catalog,
            ) {
                continue;
            }
            let schema =
                crate::executor::database_catalog::display_schema_name(&v.schema).to_string();
            let resolved_cols = super::view_columns::resolve_view_columns(v, catalog);
            for (ordinal, c) in resolved_cols.iter().enumerate() {
                let (num_prec, num_radix, num_scale) = info_schema_numeric_meta(&c.data_type);
                rows.push(StoredRow {
                    values: vec![
                        Value::VarChar(catalog_name.to_string()),
                        Value::VarChar(schema.clone()),
                        Value::VarChar(v.name.clone()),
                        Value::VarChar(c.name.clone()),
                        Value::Int((ordinal + 1) as i32),
                        Value::Null, // COLUMN_DEFAULT
                        Value::VarChar(if c.nullable { "YES" } else { "NO" }.to_string()),
                        Value::VarChar(type_name(&c.data_type)),
                        char_max_length(&c.data_type),
                        char_octet_length(&c.data_type),
                        num_prec,
                        num_radix,
                        num_scale,
                        datetime_precision_val(&c.data_type),
                        Value::Null,
                        Value::Null,
                        charset_name(&c.data_type),
                        Value::Null,
                        Value::Null,
                        column_collation_name_val(&c.data_type, c.collation.as_deref()),
                        Value::Null,
                        Value::Null,
                        Value::Null,
                    ],
                    deleted: false,
                });
            }
        }
        rows
    }
}

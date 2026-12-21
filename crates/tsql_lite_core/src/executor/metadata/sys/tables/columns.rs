use super::super::super::VirtualTable;
use super::super::super::{
    column_collation_name_val, system_type_id, type_max_length, virtual_table_def,
};
use crate::catalog::Catalog;
use crate::executor::context::ExecutionContext;
use crate::storage::StoredRow;
use crate::types::{DataType, Value};

pub(crate) struct SysColumns;
pub(crate) struct SysAllColumns;
pub(crate) struct SysViewColumns;

impl VirtualTable for SysColumns {
    fn definition(&self) -> crate::catalog::TableDef {
        column_table_def("columns")
    }

    fn rows(&self, catalog: &dyn Catalog, ctx: &ExecutionContext) -> Vec<StoredRow> {
        column_rows(catalog, ctx)
    }
}

impl VirtualTable for SysAllColumns {
    fn definition(&self) -> crate::catalog::TableDef {
        column_table_def("all_columns")
    }

    fn rows(&self, catalog: &dyn Catalog, ctx: &ExecutionContext) -> Vec<StoredRow> {
        column_rows(catalog, ctx)
    }
}

impl VirtualTable for SysViewColumns {
    fn definition(&self) -> crate::catalog::TableDef {
        view_column_table_def()
    }

    fn rows(&self, catalog: &dyn Catalog, _ctx: &ExecutionContext) -> Vec<StoredRow> {
        view_column_rows(catalog)
    }
}

fn column_table_def(name: &str) -> crate::catalog::TableDef {
    let cols = vec![
        ("object_id", DataType::Int, false),
        ("column_id", DataType::Int, false),
        ("name", DataType::VarChar { max_len: 128 }, false),
        ("user_type_id", DataType::Int, false),
        ("system_type_id", DataType::TinyInt, false),
        ("max_length", DataType::SmallInt, false),
        ("precision", DataType::TinyInt, false),
        ("scale", DataType::TinyInt, false),
        ("collation_name", DataType::VarChar { max_len: 128 }, true),
        ("is_nullable", DataType::Bit, false),
        ("is_ansi_padded", DataType::Bit, false),
        ("is_rowguidcol", DataType::Bit, false),
        ("is_identity", DataType::Bit, false),
        ("is_computed", DataType::Bit, false),
        ("is_filestream", DataType::Bit, false),
        ("is_replicated", DataType::Bit, false),
        ("is_non_sql_subscribed", DataType::Bit, false),
        ("is_merge_published", DataType::Bit, false),
        ("is_dts_replicated", DataType::Bit, false),
        ("is_xml_document", DataType::Bit, false),
        ("xml_collection_id", DataType::Int, true),
        ("default_object_id", DataType::Int, false),
        ("rule_object_id", DataType::Int, false),
        ("is_sparse", DataType::Bit, false),
        ("is_column_set", DataType::Bit, false),
        ("generated_always_type", DataType::TinyInt, false),
        (
            "generated_always_type_desc",
            DataType::NVarChar { max_len: 60 },
            true,
        ),
        ("encryption_type", DataType::Int, true),
        (
            "encryption_type_desc",
            DataType::NVarChar { max_len: 64 },
            true,
        ),
        (
            "encryption_algorithm_name",
            DataType::NVarChar { max_len: 128 },
            true,
        ),
        ("column_encryption_key_id", DataType::Int, true),
        (
            "column_encryption_key_database_name",
            DataType::NVarChar { max_len: 128 },
            true,
        ),
        ("is_hidden", DataType::Bit, false),
        ("is_masked", DataType::Bit, false),
        ("graph_type", DataType::Int, true),
        ("graph_type_desc", DataType::NVarChar { max_len: 60 }, true),
        ("is_dropped_ledger_column", DataType::Bit, false),
        ("vector_dimensions", DataType::Int, true),
        ("vector_base_type", DataType::TinyInt, true),
        (
            "vector_base_type_desc",
            DataType::VarChar { max_len: 10 },
            true,
        ),
    ];
    virtual_table_def(name, cols)
}

fn precision_scale(dt: &DataType) -> (u8, u8) {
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

fn column_rows(catalog: &dyn Catalog, ctx: &ExecutionContext) -> Vec<StoredRow> {
    let active_db = crate::executor::database_catalog::current_database_name(ctx);

    fn vector_metadata(dt: &DataType) -> (Value, Value, Value) {
        match dt {
            DataType::Vector { dimensions } => (
                Value::Int(*dimensions as i32),
                Value::TinyInt(0),
                Value::VarChar("float32".to_string()),
            ),
            _ => (Value::Null, Value::Null, Value::Null),
        }
    }

    let mut rows = Vec::new();
    for t in catalog.get_tables() {
        if !crate::executor::database_catalog::schema_belongs_to_db(
            &t.schema_name,
            active_db,
            catalog,
        ) {
            continue;
        }
        for c in &t.columns {
            let (precision, scale) = precision_scale(&c.data_type);
            let (vector_dimensions, vector_base_type, vector_base_type_desc) =
                vector_metadata(&c.data_type);
            let sys_type_id = if c.is_rowversion {
                189u8
            } else {
                system_type_id(&c.data_type) as u8
            };
            let values = vec![
                Value::Int(t.id as i32),
                Value::Int(c.id as i32),
                Value::VarChar(c.name.clone()),
                Value::TinyInt(sys_type_id),
                Value::TinyInt(sys_type_id),
                Value::SmallInt(type_max_length(&c.data_type)),
                Value::TinyInt(precision),
                Value::TinyInt(scale),
                column_collation_name_val(&c.data_type, c.collation.as_deref()),
                Value::Bit(c.nullable),
                Value::Bit(true),  // is_ansi_padded
                Value::Bit(false), // is_rowguidcol
                Value::Bit(c.identity.is_some()),
                Value::Bit(c.computed_expr.is_some()),
                Value::Bit(false), // is_filestream
                Value::Bit(false), // is_replicated
                Value::Bit(false), // is_non_sql_subscribed
                Value::Bit(false), // is_merge_published
                Value::Bit(false), // is_dts_replicated
                Value::Bit(false), // is_xml_document
                Value::Null,       // xml_collection_id
                Value::Int(if c.default.is_some() {
                    let table_bucket = (t.id % 100_000) as i32;
                    3_000_000 + table_bucket * 1_000 + c.id as i32
                } else {
                    0
                }),
                Value::Int(0),     // rule_object_id
                Value::Bit(false), // is_sparse
                Value::Bit(false), // is_column_set
                Value::TinyInt(0), // generated_always_type
                Value::NVarChar("NOT_APPLICABLE".to_string()),
                Value::Null,       // encryption_type
                Value::Null,       // encryption_type_desc
                Value::Null,       // encryption_algorithm_name
                Value::Null,       // column_encryption_key_id
                Value::Null,       // column_encryption_key_database_name
                Value::Bit(false), // is_hidden
                Value::Bit(false), // is_masked
                Value::Null,       // graph_type
                Value::Null,       // graph_type_desc
                Value::Bit(false), // is_dropped_ledger_column
                vector_dimensions,
                vector_base_type,
                vector_base_type_desc,
            ];
            rows.push(StoredRow {
                values,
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
        let object_id = if v.object_id != 0 {
            v.object_id
        } else {
            catalog.object_id(&v.schema, &v.name).unwrap_or(0)
        };
        let resolved_cols = super::super::super::view_columns::resolve_view_columns(v, catalog);
        for (i, c) in resolved_cols.iter().enumerate() {
            let (precision, scale) = precision_scale(&c.data_type);
            let (vector_dimensions, vector_base_type, vector_base_type_desc) =
                vector_metadata(&c.data_type);
            let sys_type_id = if c.is_rowversion {
                189u8
            } else {
                system_type_id(&c.data_type) as u8
            };
            let values = vec![
                Value::Int(object_id),
                Value::Int((i + 1) as i32),
                Value::VarChar(c.name.clone()),
                Value::TinyInt(sys_type_id),
                Value::TinyInt(sys_type_id),
                Value::SmallInt(type_max_length(&c.data_type)),
                Value::TinyInt(precision),
                Value::TinyInt(scale),
                column_collation_name_val(&c.data_type, c.collation.as_deref()),
                Value::Bit(c.nullable),
                Value::Bit(true),  // is_ansi_padded
                Value::Bit(false), // is_rowguidcol
                Value::Bit(false), // is_identity
                Value::Bit(false), // is_computed
                Value::Bit(false), // is_filestream
                Value::Bit(false), // is_replicated
                Value::Bit(false), // is_non_sql_subscribed
                Value::Bit(false), // is_merge_published
                Value::Bit(false), // is_dts_replicated
                Value::Bit(false), // is_xml_document
                Value::Null,       // xml_collection_id
                Value::Int(0),     // default_object_id
                Value::Int(0),     // rule_object_id
                Value::Bit(false), // is_sparse
                Value::Bit(false), // is_column_set
                Value::TinyInt(0), // generated_always_type
                Value::NVarChar("NOT_APPLICABLE".to_string()),
                Value::Null,       // encryption_type
                Value::Null,       // encryption_type_desc
                Value::Null,       // encryption_algorithm_name
                Value::Null,       // column_encryption_key_id
                Value::Null,       // column_encryption_key_database_name
                Value::Bit(false), // is_hidden
                Value::Bit(false), // is_masked
                Value::Null,       // graph_type
                Value::Null,       // graph_type_desc
                Value::Bit(false), // is_dropped_ledger_column
                vector_dimensions,
                vector_base_type,
                vector_base_type_desc,
            ];
            rows.push(StoredRow {
                values,
                deleted: false,
            });
        }
    }

    for tt in catalog.get_table_types() {
        for (i, c) in tt.columns.iter().enumerate() {
            let dt = crate::executor::type_mapping::data_type_spec_to_runtime(&c.data_type);
            let (precision, scale) = precision_scale(&dt);
            let (vector_dimensions, vector_base_type, vector_base_type_desc) = vector_metadata(&dt);
            let values = vec![
                Value::Int(tt.object_id),
                Value::Int((i + 1) as i32),
                Value::VarChar(c.name.clone()),
                Value::TinyInt(system_type_id(&dt) as u8),
                Value::TinyInt(system_type_id(&dt) as u8),
                Value::SmallInt(type_max_length(&dt)),
                Value::TinyInt(precision),
                Value::TinyInt(scale),
                column_collation_name_val(&dt, c.collation.as_deref()),
                Value::Bit(c.nullable),
                Value::Bit(true),  // is_ansi_padded
                Value::Bit(false), // is_rowguidcol
                Value::Bit(false), // is_identity
                Value::Bit(c.computed_expr.is_some()),
                Value::Bit(false), // is_filestream
                Value::Bit(false), // is_replicated
                Value::Bit(false), // is_non_sql_subscribed
                Value::Bit(false), // is_merge_published
                Value::Bit(false), // is_dts_replicated
                Value::Bit(false), // is_xml_document
                Value::Null,       // xml_collection_id
                Value::Int(0),
                Value::Int(0),     // rule_object_id
                Value::Bit(false), // is_sparse
                Value::Bit(false), // is_column_set
                Value::TinyInt(0), // generated_always_type
                Value::NVarChar("NOT_APPLICABLE".to_string()),
                Value::Null,       // encryption_type
                Value::Null,       // encryption_type_desc
                Value::Null,       // encryption_algorithm_name
                Value::Null,       // column_encryption_key_id
                Value::Null,       // column_encryption_key_database_name
                Value::Bit(false), // is_hidden
                Value::Bit(false), // is_masked
                Value::Null,       // graph_type
                Value::Null,       // graph_type_desc
                Value::Bit(false), // is_dropped_ledger_column
                vector_dimensions,
                vector_base_type,
                vector_base_type_desc,
            ];
            rows.push(StoredRow {
                values,
                deleted: false,
            });
        }
    }
    rows
}

fn view_column_table_def() -> crate::catalog::TableDef {
    virtual_table_def(
        "view_columns",
        vec![
            ("object_id", DataType::Int, false),
            ("column_id", DataType::Int, false),
            ("name", DataType::VarChar { max_len: 128 }, false),
            ("user_type_id", DataType::Int, false),
            ("system_type_id", DataType::TinyInt, false),
            ("max_length", DataType::SmallInt, false),
            ("precision", DataType::TinyInt, false),
            ("scale", DataType::TinyInt, false),
            ("is_nullable", DataType::Bit, false),
            ("is_computed", DataType::Bit, false),
            ("is_xml_document", DataType::Bit, false),
            ("is_column_set", DataType::Bit, false),
            ("xml_collection_id", DataType::Int, true),
            ("generated_always_type", DataType::TinyInt, false),
            (
                "generated_always_type_desc",
                DataType::NVarChar { max_len: 60 },
                true,
            ),
            ("graph_type", DataType::Int, true),
            ("graph_type_desc", DataType::NVarChar { max_len: 60 }, true),
            ("default_object_id", DataType::Int, false),
            ("is_dropped_ledger_column", DataType::Bit, false),
            ("vector_dimensions", DataType::Int, true),
            ("vector_base_type", DataType::TinyInt, true),
            (
                "vector_base_type_desc",
                DataType::VarChar { max_len: 10 },
                true,
            ),
        ],
    )
}

fn view_column_rows(catalog: &dyn Catalog) -> Vec<StoredRow> {
    let mut rows = Vec::new();
    for v in catalog.get_views() {
        let object_id = if v.object_id != 0 {
            v.object_id
        } else {
            catalog.object_id(&v.schema, &v.name).unwrap_or(0)
        };
        let resolved_cols = super::super::super::view_columns::resolve_view_columns(v, catalog);
        for (i, c) in resolved_cols.iter().enumerate() {
            let (precision, scale) = precision_scale(&c.data_type);
            let sys_type_id = if c.is_rowversion {
                189u8
            } else {
                system_type_id(&c.data_type) as u8
            };
            let (vector_dimensions, vector_base_type, vector_base_type_desc) = match &c.data_type {
                DataType::Vector { dimensions } => (
                    Value::Int(*dimensions as i32),
                    Value::TinyInt(0),
                    Value::VarChar("float32".to_string()),
                ),
                _ => (Value::Null, Value::Null, Value::Null),
            };
            rows.push(StoredRow {
                values: vec![
                    Value::Int(object_id),
                    Value::Int((i + 1) as i32),
                    Value::VarChar(c.name.clone()),
                    Value::Int(sys_type_id as i32),
                    Value::TinyInt(sys_type_id),
                    Value::SmallInt(type_max_length(&c.data_type)),
                    Value::TinyInt(precision),
                    Value::TinyInt(scale),
                    Value::Bit(c.nullable),
                    Value::Bit(false), // is_computed
                    Value::Bit(false), // is_xml_document
                    Value::Bit(false), // is_column_set
                    Value::Null,       // xml_collection_id
                    Value::TinyInt(0), // generated_always_type
                    Value::NVarChar("NOT_APPLICABLE".to_string()),
                    Value::Null,       // graph_type
                    Value::Null,       // graph_type_desc
                    Value::Int(0),     // default_object_id
                    Value::Bit(false), // is_dropped_ledger_column
                    vector_dimensions,
                    vector_base_type,
                    vector_base_type_desc,
                ],
                deleted: false,
            });
        }
    }
    rows
}

pub(crate) struct SysComputedColumns;

impl VirtualTable for SysComputedColumns {
    fn definition(&self) -> crate::catalog::TableDef {
        virtual_table_def(
            "computed_columns",
            vec![
                ("object_id", DataType::Int, false),
                ("column_id", DataType::Int, false),
                ("name", DataType::VarChar { max_len: 128 }, false),
                ("is_computed", DataType::Bit, false),
                ("is_persisted", DataType::Bit, false),
                ("definition", DataType::NVarChar { max_len: 4000 }, true),
            ],
        )
    }

    fn rows(&self, catalog: &dyn Catalog, _ctx: &ExecutionContext) -> Vec<StoredRow> {
        let mut rows = Vec::new();
        for table in catalog.get_tables() {
            for col in &table.columns {
                if let Some(_expr) = &col.computed_expr {
                    rows.push(StoredRow {
                        values: vec![
                            Value::Int(table.id as i32),
                            Value::Int(col.id as i32),
                            Value::VarChar(col.name.clone()),
                            Value::Bit(true),
                            Value::Bit(false),
                            Value::NVarChar(
                                col.computed_expr.as_ref().map_or(String::new(), |e| {
                                    crate::executor::tooling::formatting::format_expr(e)
                                }),
                            ),
                        ],
                        deleted: false,
                    });
                }
            }
        }
        rows
    }
}

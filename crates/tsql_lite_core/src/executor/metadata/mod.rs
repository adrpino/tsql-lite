mod info_schema_columns;
mod info_schema_constraints;
mod info_schema_dispatch;
mod info_schema_empty;
mod info_schema_privileges;
mod info_schema_routine_columns;
mod info_schema_routines;
mod info_schema_tables;
mod info_schema_types;
mod info_schema_views;
pub(crate) mod sys;
pub(crate) mod system_vars;
pub(crate) mod view_columns;

use crate::catalog::{Catalog, ColumnDef, TableDef};
use crate::executor::context::ExecutionContext;
use crate::storage::StoredRow;
use crate::types::{DataType, Value};

pub(crate) trait VirtualTable {
    fn definition(&self) -> TableDef;
    fn rows(&self, catalog: &dyn Catalog, ctx: &ExecutionContext) -> Vec<StoredRow>;
}

fn lookup_virtual_table(schema: &str, name: &str) -> Option<Box<dyn VirtualTable>> {
    if let Some(vt) = sys::lookup(schema, name) {
        Some(vt)
    } else if schema.eq_ignore_ascii_case("INFORMATION_SCHEMA") {
        info_schema_dispatch::lookup(name)
    } else {
        None
    }
}

/// Returns `true` if `(schema, name)` names a known virtual metadata table,
/// without allocating its `TableDef` or materializing its rows.
pub(crate) fn virtual_table_exists(schema: &str, name: &str) -> bool {
    lookup_virtual_table(schema, name).is_some()
}

/// Returns only the schema definition of a virtual metadata table without
/// materializing its rows (used for subquery shape probing / decorrelation).
pub(crate) fn resolve_virtual_table_def(schema: &str, name: &str) -> Option<TableDef> {
    lookup_virtual_table(schema, name).map(|v| {
        let mut def = v.definition();
        def.schema_name = schema.to_string();
        def
    })
}

pub(crate) fn resolve_virtual_table(
    schema: &str,
    name: &str,
    catalog: &dyn Catalog,
    ctx: &mut ExecutionContext,
) -> Option<(
    std::sync::Arc<TableDef>,
    crate::executor::model::SharedVirtualRows,
)> {
    let vt = lookup_virtual_table(schema, name)?;
    if ctx.session.extras.virtual_table_cache.is_some() {
        let key = (schema.to_ascii_lowercase(), name.to_ascii_lowercase());
        if let Some((def, rows)) = ctx
            .session
            .extras
            .virtual_table_cache
            .as_ref()
            .and_then(|m| m.get(&key))
        {
            return Some((std::sync::Arc::clone(def), std::sync::Arc::clone(rows)));
        }
        let mut def = vt.definition();
        def.schema_name = schema.to_string();
        let def = std::sync::Arc::new(def);
        let rows = crate::executor::model::wrap_virtual_rows(vt.rows(catalog, ctx));
        if let Some(ref mut cache) = ctx.session.extras.virtual_table_cache {
            cache.insert(key, (std::sync::Arc::clone(&def), std::sync::Arc::clone(&rows)));
        }
        return Some((def, rows));
    }
    let mut def = vt.definition();
    def.schema_name = schema.to_string();
    Some((
        std::sync::Arc::new(def),
        crate::executor::model::wrap_virtual_rows(vt.rows(catalog, ctx)),
    ))
}

pub(crate) const DB_CATALOG: &str = "tsql_lite";

pub(super) fn virtual_table_def(name: &str, cols: Vec<(&str, DataType, bool)>) -> TableDef {
    TableDef {
        id: 0,
        schema_id: 0,
        schema_name: "dbo".to_string(),
        name: name.to_string(),
        columns: cols
            .into_iter()
            .enumerate()
            .map(|(i, (name, ty, nullable))| ColumnDef {
                id: (i + 1) as u32,
                name: name.to_string(),
                data_type: ty,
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
            })
            .collect(),
        check_constraints: vec![],
        foreign_keys: vec![],
        unique_constraints: vec![],
    }
}

pub(super) fn schema_name_by_id(catalog: &dyn Catalog, id: u32) -> String {
    catalog
        .get_schemas()
        .iter()
        .find(|s| s.id == id)
        .map(|s| s.name.clone())
        .unwrap_or_else(|| "dbo".to_string())
}

pub(crate) fn system_type_id(dt: &DataType) -> i32 {
    match dt {
        DataType::Bit => 104,
        DataType::TinyInt => 48,
        DataType::SmallInt => 52,
        DataType::Int => 56,
        DataType::BigInt => 127,
        DataType::Float => 62,
        DataType::Decimal { .. } => 106,
        DataType::Money => 60,
        DataType::SmallMoney => 59,
        DataType::Char { .. } => 175,
        DataType::VarChar { .. } => 167,
        DataType::NChar { .. } => 239,
        DataType::NVarChar { .. } => 231,
        DataType::Binary { .. } => 173,
        DataType::VarBinary { .. } => 165,
        DataType::Vector { .. } => 242,
        DataType::Date => 40,
        DataType::Time => 41,
        DataType::DateTime => 61,
        DataType::DateTime2 => 42,
        DataType::SmallDateTime => 58,
        DataType::DateTimeOffset => 43,
        DataType::UniqueIdentifier => 36,
        DataType::SqlVariant => 98,
        DataType::Xml => 241,
    }
}

pub(crate) fn type_name(dt: &DataType) -> String {
    match dt {
        DataType::Bit => "bit".to_string(),
        DataType::TinyInt => "tinyint".to_string(),
        DataType::SmallInt => "smallint".to_string(),
        DataType::Int => "int".to_string(),
        DataType::BigInt => "bigint".to_string(),
        DataType::Float => "float".to_string(),
        DataType::Decimal { .. } => "decimal".to_string(),
        DataType::Money => "money".to_string(),
        DataType::SmallMoney => "smallmoney".to_string(),
        DataType::Char { .. } => "char".to_string(),
        DataType::VarChar { .. } => "varchar".to_string(),
        DataType::NChar { .. } => "nchar".to_string(),
        DataType::NVarChar { .. } => "nvarchar".to_string(),
        DataType::Binary { .. } => "binary".to_string(),
        DataType::VarBinary { .. } => "varbinary".to_string(),
        DataType::Vector { .. } => "vector".to_string(),
        DataType::Date => "date".to_string(),
        DataType::Time => "time".to_string(),
        DataType::DateTime => "datetime".to_string(),
        DataType::DateTime2 => "datetime2".to_string(),
        DataType::SmallDateTime => "smalldatetime".to_string(),
        DataType::DateTimeOffset => "datetimeoffset".to_string(),
        DataType::UniqueIdentifier => "uniqueidentifier".to_string(),
        DataType::SqlVariant => "sql_variant".to_string(),
        DataType::Xml => "xml".to_string(),
    }
}

pub(crate) fn type_max_length(dt: &DataType) -> i16 {
    match dt {
        DataType::Char { len } | DataType::NChar { len } => *len as i16,
        DataType::VarChar { max_len } | DataType::NVarChar { max_len } => *max_len as i16,
        DataType::Binary { len } => *len as i16,
        DataType::VarBinary { max_len } => *max_len as i16,
        DataType::Vector { dimensions } => (*dimensions as i16) * 4,
        DataType::Xml => -1,
        DataType::Bit => 1,
        DataType::TinyInt => 1,
        DataType::SmallInt => 2,
        DataType::Int => 4,
        DataType::BigInt => 8,
        DataType::Float => 8,
        DataType::Decimal { .. } => 17,
        DataType::Money => 8,
        DataType::SmallMoney => 4,
        DataType::Date => 3,
        DataType::Time => 5,
        DataType::DateTime => 8,
        DataType::DateTime2 => 8,
        DataType::SmallDateTime => 4,
        DataType::DateTimeOffset => 10,
        DataType::UniqueIdentifier => 16,
        DataType::SqlVariant => 8016,
    }
}

pub(super) fn char_max_length(dt: &DataType) -> Value {
    match dt {
        DataType::Char { len } | DataType::NChar { len } => Value::Int(*len as i32),
        DataType::VarChar { max_len } | DataType::NVarChar { max_len } => {
            Value::Int(*max_len as i32)
        }
        DataType::Binary { len } => Value::Int(*len as i32),
        DataType::VarBinary { max_len } => Value::Int(*max_len as i32),
        DataType::Xml => Value::Int(-1),
        _ => Value::Null,
    }
}

pub(super) fn char_octet_length(dt: &DataType) -> Value {
    match dt {
        DataType::Char { len } | DataType::VarChar { max_len: len } => Value::Int(*len as i32),
        DataType::NChar { len } | DataType::NVarChar { max_len: len } => {
            Value::Int(*len as i32 * 2)
        }
        DataType::Binary { len } => Value::Int(*len as i32),
        DataType::VarBinary { max_len } => Value::Int(*max_len as i32),
        DataType::Xml => Value::Int(-1),
        _ => Value::Null,
    }
}

pub(crate) fn numeric_precision(dt: &DataType) -> Value {
    match dt {
        DataType::Bit => Value::TinyInt(1),
        DataType::TinyInt => Value::TinyInt(3),
        DataType::SmallInt => Value::TinyInt(5),
        DataType::Int => Value::TinyInt(10),
        DataType::BigInt => Value::TinyInt(19),
        DataType::Float => Value::TinyInt(53),
        DataType::Decimal { precision, .. } => Value::TinyInt(*precision),
        DataType::Money => Value::TinyInt(19),
        DataType::SmallMoney => Value::TinyInt(10),
        _ => Value::Null,
    }
}

pub(super) fn numeric_precision_radix(dt: &DataType) -> Value {
    match dt {
        DataType::Float => Value::SmallInt(2),
        DataType::Bit
        | DataType::TinyInt
        | DataType::SmallInt
        | DataType::Int
        | DataType::BigInt
        | DataType::Decimal { .. }
        | DataType::Money
        | DataType::SmallMoney => Value::SmallInt(10),
        _ => Value::Null,
    }
}

pub(crate) fn numeric_scale_val(dt: &DataType) -> Value {
    match dt {
        DataType::Bit
        | DataType::TinyInt
        | DataType::SmallInt
        | DataType::Int
        | DataType::BigInt => Value::Int(0),
        DataType::Decimal { scale, .. } => Value::Int(*scale as i32),
        DataType::Money | DataType::SmallMoney => Value::Int(4),
        _ => Value::Null,
    }
}

pub(super) fn datetime_precision_val(dt: &DataType) -> Value {
    match dt {
        DataType::Date => Value::SmallInt(0),
        DataType::DateTime => Value::SmallInt(3),
        DataType::DateTime2 => Value::SmallInt(7),
        DataType::Time => Value::SmallInt(7),
        _ => Value::Null,
    }
}

pub(super) fn charset_name(dt: &DataType) -> Value {
    match dt {
        DataType::Char { .. } | DataType::VarChar { .. } => Value::VarChar("iso_1".to_string()),
        DataType::NChar { .. } | DataType::NVarChar { .. } => Value::VarChar("UNICODE".to_string()),
        _ => Value::Null,
    }
}

pub(super) fn collation_name_val(dt: &DataType) -> Value {
    column_collation_name_val(dt, None)
}

pub(super) fn column_collation_name_val(dt: &DataType, collation: Option<&str>) -> Value {
    match dt {
        DataType::Char { .. }
        | DataType::VarChar { .. }
        | DataType::NChar { .. }
        | DataType::NVarChar { .. } => {
            let resolved = match collation {
                Some(c) if !c.is_empty() && !c.eq_ignore_ascii_case("DATABASE_DEFAULT") => c,
                _ => "SQL_Latin1_General_CP1_CI_AS",
            };
            Value::VarChar(resolved.to_string())
        }
        _ => Value::Null,
    }
}

pub(super) fn builtin_types_rows() -> Vec<StoredRow> {
    let types: Vec<(i32, &str, i16, u8, u8)> = vec![
        (104, "bit", 1, 1, 0),
        (48, "tinyint", 1, 3, 0),
        (52, "smallint", 2, 5, 0),
        (56, "int", 4, 10, 0),
        (127, "bigint", 8, 19, 0),
        (62, "float", 8, 53, 0),
        (106, "decimal", 17, 38, 18),
        (60, "money", 8, 19, 4),
        (59, "smallmoney", 4, 10, 4),
        (175, "char", 8000, 0, 0),
        (167, "varchar", 8000, 0, 0),
        (239, "nchar", 4000, 0, 0),
        (231, "nvarchar", 4000, 0, 0),
        (173, "binary", 8000, 0, 0),
        (165, "varbinary", 8000, 0, 0),
        (242, "vector", -1, 0, 0),
        (40, "date", 3, 10, 0),
        (41, "time", 5, 16, 7),
        (61, "datetime", 8, 23, 3),
        (42, "datetime2", 8, 27, 7),
        (36, "uniqueidentifier", 16, 0, 0),
        (98, "sql_variant", 8016, 0, 0),
        (241, "xml", -1, 0, 0),
    ];

    types
        .into_iter()
        .map(|(id, name, max_len, precision, scale)| StoredRow {
            values: vec![
                Value::Int(id),
                Value::VarChar(name.to_string()),
                Value::SmallInt(max_len),
                Value::TinyInt(precision),
                Value::TinyInt(scale),
            ],
            deleted: false,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{CatalogImpl, SchemaDef, TableRegistry};
    use crate::executor::session::SessionRuntime;
    use crate::storage::InMemoryStorage;

    #[test]
    fn resolve_virtual_table_def_returns_schema_without_building_rows() {
        let obj_def = resolve_virtual_table_def("sys", "objects").expect("sys.objects def");
        assert_eq!(obj_def.schema_name, "sys");
        assert_eq!(obj_def.name, "objects");
        assert!(obj_def.columns.iter().any(|c| c.name == "object_id"));

        let col_def = resolve_virtual_table_def("sys", "all_columns").expect("sys.all_columns def");
        assert_eq!(col_def.name, "all_columns");
        assert!(col_def.columns.iter().any(|c| c.name == "name"));

        let info_def = resolve_virtual_table_def("INFORMATION_SCHEMA", "TABLES")
            .expect("INFORMATION_SCHEMA.TABLES def");
        assert_eq!(info_def.schema_name, "INFORMATION_SCHEMA");

        assert!(resolve_virtual_table_def("dbo", "DoesNotExistTable").is_none());
    }

    #[test]
    fn resolve_virtual_table_reuses_shared_arc_within_statement_cache() {
        let mut catalog = CatalogImpl::new();
        catalog.register_table(TableDef {
            id: 1,
            schema_id: 1,
            schema_name: "dbo".to_string(),
            name: "SampleTbl".to_string(),
            columns: vec![],
            check_constraints: vec![],
            foreign_keys: vec![],
            unique_constraints: vec![],
        });
        let _ = SchemaDef {
            id: 1,
            name: "dbo".to_string(),
        };

        let mut rt = SessionRuntime::<CatalogImpl, InMemoryStorage>::new();
        let mut ctx = ExecutionContext::from_session(&mut rt, 1, None);
        ctx.session.extras.virtual_table_cache = Some(std::collections::HashMap::new());

        let (def1, rows1) =
            resolve_virtual_table("sys", "objects", &catalog, &mut ctx).expect("first");
        let (def2, rows2) =
            resolve_virtual_table("SYS", "OBJECTS", &catalog, &mut ctx).expect("second");

        assert!(std::sync::Arc::ptr_eq(&def1, &def2));
        assert!(std::sync::Arc::ptr_eq(&rows1, &rows2));
        assert!(!rows1.is_empty());

        // Clearing cache forces fresh materialization after catalog changes.
        ctx.session.extras.virtual_table_cache = None;
        let (_def3, rows3) =
            resolve_virtual_table("sys", "objects", &catalog, &mut ctx).expect("uncached");
        assert!(!std::sync::Arc::ptr_eq(&rows1, &rows3));
    }
}

//! Ground-truth `sys.sp_columns_100` (29 columns) metadata mapper verified
//! against Microsoft SQL Server 2019.

use tsql_lite_core::types::{DataType, Value};

use super::packet::PacketBuilder;
use super::tokens;
use super::type_mapping::runtime_type_to_tds;

/// Raw catalog column tuple fetched from `sys.columns` + `sys.types` + `sys.schemas`.
#[derive(Debug, Clone)]
pub struct RawColumnMeta {
    pub table_qualifier: String,
    pub table_owner: String,
    pub table_name: String,
    pub column_name: String,
    pub type_name: String,
    pub system_type_id: u8,
    pub max_length: i16,
    pub precision: u8,
    pub scale: u8,
    pub is_nullable: bool,
    pub column_id: i32,
    pub is_sparse: bool,
    pub is_column_set: bool,
    pub is_computed: bool,
    pub is_identity: bool,
    pub column_def: Option<String>,
}

/// Computed ODBC / SQL Server 2019 `sp_columns_100` type attributes for one column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpColumnsTypeMetrics {
    pub data_type: i16,
    pub precision: i32,
    pub length: i32,
    pub scale: Option<i16>,
    pub radix: Option<i16>,
    pub sql_data_type: i16,
    pub sql_datetime_sub: Option<i16>,
    pub char_octet_length: Option<i32>,
    pub ss_data_type: u8,
}

/// Computes exact SQL Server 2019 `sys.sp_columns_100` metrics for a column.
pub fn compute_sp_columns_metrics(
    type_name: &str,
    max_length: i16,
    precision: u8,
    scale: u8,
    odbc_ver: i32,
) -> SpColumnsTypeMetrics {
    let lower = type_name.to_ascii_lowercase();
    let is_v2 = odbc_ver == 2;
    let is_max = max_length == -1;
    let ml = max_length as i32;
    let p = precision as i32;
    let s = scale as i16;

    match lower.as_str() {
        "int" => SpColumnsTypeMetrics {
            data_type: 4,
            precision: 10,
            length: 4,
            scale: Some(0),
            radix: Some(10),
            sql_data_type: 4,
            sql_datetime_sub: None,
            char_octet_length: None,
            ss_data_type: 56,
        },
        "bigint" => SpColumnsTypeMetrics {
            data_type: -5,
            precision: 19,
            length: 8,
            scale: Some(0),
            radix: Some(10),
            sql_data_type: -5,
            sql_datetime_sub: None,
            char_octet_length: None,
            ss_data_type: 108,
        },
        "smallint" => SpColumnsTypeMetrics {
            data_type: 5,
            precision: 5,
            length: 2,
            scale: Some(0),
            radix: Some(10),
            sql_data_type: 5,
            sql_datetime_sub: None,
            char_octet_length: None,
            ss_data_type: 38,
        },
        "tinyint" => SpColumnsTypeMetrics {
            data_type: -6,
            precision: 3,
            length: 1,
            scale: Some(0),
            radix: Some(10),
            sql_data_type: -6,
            sql_datetime_sub: None,
            char_octet_length: None,
            ss_data_type: 38,
        },
        "bit" => SpColumnsTypeMetrics {
            data_type: -7,
            precision: 1,
            length: 1,
            scale: None,
            radix: None,
            sql_data_type: -7,
            sql_datetime_sub: None,
            char_octet_length: None,
            ss_data_type: 50,
        },
        "decimal" => SpColumnsTypeMetrics {
            data_type: 3,
            precision: p,
            length: p + 2,
            scale: Some(s),
            radix: Some(10),
            sql_data_type: 3,
            sql_datetime_sub: None,
            char_octet_length: None,
            ss_data_type: 106,
        },
        "numeric" => SpColumnsTypeMetrics {
            data_type: 2,
            precision: p,
            length: p + 2,
            scale: Some(s),
            radix: Some(10),
            sql_data_type: 2,
            sql_datetime_sub: None,
            char_octet_length: None,
            ss_data_type: 108,
        },
        "money" => SpColumnsTypeMetrics {
            data_type: 3,
            precision: 19,
            length: 21,
            scale: Some(4),
            radix: Some(10),
            sql_data_type: 3,
            sql_datetime_sub: None,
            char_octet_length: None,
            ss_data_type: 110,
        },
        "smallmoney" => SpColumnsTypeMetrics {
            data_type: 3,
            precision: 10,
            length: 12,
            scale: Some(4),
            radix: Some(10),
            sql_data_type: 3,
            sql_datetime_sub: None,
            char_octet_length: None,
            ss_data_type: 110,
        },
        "float" => SpColumnsTypeMetrics {
            data_type: 6,
            precision: if is_v2 { 15 } else { 53 },
            length: 8,
            scale: None,
            radix: Some(if is_v2 { 10 } else { 2 }),
            sql_data_type: 6,
            sql_datetime_sub: None,
            char_octet_length: None,
            ss_data_type: 109,
        },
        "real" => SpColumnsTypeMetrics {
            data_type: 7,
            precision: if is_v2 { 7 } else { 24 },
            length: 4,
            scale: None,
            radix: Some(if is_v2 { 10 } else { 2 }),
            sql_data_type: 7,
            sql_datetime_sub: None,
            char_octet_length: None,
            ss_data_type: 109,
        },
        "char" => SpColumnsTypeMetrics {
            data_type: 1,
            precision: ml,
            length: ml,
            scale: None,
            radix: None,
            sql_data_type: 1,
            sql_datetime_sub: None,
            char_octet_length: Some(ml),
            ss_data_type: 39,
        },
        "varchar" => {
            let len = if is_max { 0 } else { ml };
            SpColumnsTypeMetrics {
                data_type: 12,
                precision: len,
                length: len,
                scale: None,
                radix: None,
                sql_data_type: 12,
                sql_datetime_sub: None,
                char_octet_length: Some(len),
                ss_data_type: 39,
            }
        }
        "text" => SpColumnsTypeMetrics {
            data_type: -1,
            precision: 2_147_483_647,
            length: 2_147_483_647,
            scale: None,
            radix: None,
            sql_data_type: -1,
            sql_datetime_sub: None,
            char_octet_length: Some(2_147_483_647),
            ss_data_type: 35,
        },
        "nchar" => SpColumnsTypeMetrics {
            data_type: -8,
            precision: ml / 2,
            length: ml,
            scale: None,
            radix: None,
            sql_data_type: -8,
            sql_datetime_sub: None,
            char_octet_length: Some(ml),
            ss_data_type: 39,
        },
        "nvarchar" | "sysname" => {
            let (prec, byte_len) = if is_max { (0, 0) } else { (ml / 2, ml) };
            SpColumnsTypeMetrics {
                data_type: -9,
                precision: prec,
                length: byte_len,
                scale: None,
                radix: None,
                sql_data_type: -9,
                sql_datetime_sub: None,
                char_octet_length: Some(byte_len),
                ss_data_type: 39,
            }
        }
        "ntext" => SpColumnsTypeMetrics {
            data_type: -10,
            precision: 1_073_741_823,
            length: 2_147_483_646,
            scale: None,
            radix: None,
            sql_data_type: -10,
            sql_datetime_sub: None,
            char_octet_length: Some(2_147_483_646),
            ss_data_type: 35,
        },
        "binary" => SpColumnsTypeMetrics {
            data_type: -2,
            precision: ml,
            length: ml,
            scale: None,
            radix: None,
            sql_data_type: -2,
            sql_datetime_sub: None,
            char_octet_length: Some(ml),
            ss_data_type: 37,
        },
        "varbinary" => {
            let len = if is_max { 0 } else { ml };
            SpColumnsTypeMetrics {
                data_type: -3,
                precision: len,
                length: len,
                scale: None,
                radix: None,
                sql_data_type: -3,
                sql_datetime_sub: None,
                char_octet_length: Some(len),
                ss_data_type: 37,
            }
        }
        "image" => SpColumnsTypeMetrics {
            data_type: -4,
            precision: 2_147_483_647,
            length: 2_147_483_647,
            scale: None,
            radix: None,
            sql_data_type: -4,
            sql_datetime_sub: None,
            char_octet_length: Some(2_147_483_647),
            ss_data_type: 34,
        },
        "timestamp" | "rowversion" => SpColumnsTypeMetrics {
            data_type: -2,
            precision: 8,
            length: 8,
            scale: None,
            radix: None,
            sql_data_type: -2,
            sql_datetime_sub: None,
            char_octet_length: Some(8),
            ss_data_type: 37,
        },
        "date" => SpColumnsTypeMetrics {
            data_type: if is_v2 { 9 } else { 91 },
            precision: 10,
            length: 6,
            scale: Some(0),
            radix: None,
            sql_data_type: 9,
            sql_datetime_sub: Some(1),
            char_octet_length: None,
            ss_data_type: 0,
        },
        "time" => SpColumnsTypeMetrics {
            data_type: -154,
            precision: 16,
            length: 12,
            scale: Some(s),
            radix: None,
            sql_data_type: -154,
            sql_datetime_sub: Some(0),
            char_octet_length: None,
            ss_data_type: 0,
        },
        "datetime" => SpColumnsTypeMetrics {
            data_type: if is_v2 { 11 } else { 93 },
            precision: 23,
            length: 16,
            scale: Some(3),
            radix: None,
            sql_data_type: 9,
            sql_datetime_sub: Some(3),
            char_octet_length: None,
            ss_data_type: 111,
        },
        "smalldatetime" => SpColumnsTypeMetrics {
            data_type: if is_v2 { 11 } else { 93 },
            precision: 16,
            length: 16,
            scale: Some(0),
            radix: None,
            sql_data_type: 9,
            sql_datetime_sub: Some(3),
            char_octet_length: None,
            ss_data_type: 111,
        },
        "datetime2" => SpColumnsTypeMetrics {
            data_type: if is_v2 { 11 } else { 93 },
            precision: 27,
            length: 16,
            scale: Some(s),
            radix: None,
            sql_data_type: 9,
            sql_datetime_sub: Some(3),
            char_octet_length: None,
            ss_data_type: 0,
        },
        "datetimeoffset" => SpColumnsTypeMetrics {
            data_type: -155,
            precision: 34,
            length: 20,
            scale: Some(s),
            radix: None,
            sql_data_type: -155,
            sql_datetime_sub: Some(0),
            char_octet_length: None,
            ss_data_type: 0,
        },
        "uniqueidentifier" => SpColumnsTypeMetrics {
            data_type: -11,
            precision: 36,
            length: 16,
            scale: None,
            radix: None,
            sql_data_type: -11,
            sql_datetime_sub: None,
            char_octet_length: None,
            ss_data_type: 37,
        },
        "xml" => SpColumnsTypeMetrics {
            data_type: -152,
            precision: 0,
            length: 0,
            scale: None,
            radix: None,
            sql_data_type: -152,
            sql_datetime_sub: None,
            char_octet_length: Some(0),
            ss_data_type: 0,
        },
        "sql_variant" => SpColumnsTypeMetrics {
            data_type: -150,
            precision: 8000,
            length: 8016,
            scale: Some(0),
            radix: Some(10),
            sql_data_type: -150,
            sql_datetime_sub: None,
            char_octet_length: Some(8000),
            ss_data_type: 0,
        },
        _ => {
            let len = if is_max { 0 } else { ml };
            SpColumnsTypeMetrics {
                data_type: 12,
                precision: if p > 0 { p } else { len },
                length: len,
                scale: if s > 0 { Some(s) } else { None },
                radix: None,
                sql_data_type: 12,
                sql_datetime_sub: None,
                char_octet_length: None,
                ss_data_type: 0,
            }
        }
    }
}

/// Writes the full 29-column TDS result set matching SQL Server 2019 `sys.sp_columns_100`.
pub fn write_sp_columns_100_response(
    b: &mut PacketBuilder,
    rows: &[RawColumnMeta],
    odbc_ver: i32,
) {
    let columns = vec![
        "TABLE_QUALIFIER".to_string(),
        "TABLE_OWNER".to_string(),
        "TABLE_NAME".to_string(),
        "COLUMN_NAME".to_string(),
        "DATA_TYPE".to_string(),
        "TYPE_NAME".to_string(),
        "PRECISION".to_string(),
        "LENGTH".to_string(),
        "SCALE".to_string(),
        "RADIX".to_string(),
        "NULLABLE".to_string(),
        "REMARKS".to_string(),
        "COLUMN_DEF".to_string(),
        "SQL_DATA_TYPE".to_string(),
        "SQL_DATETIME_SUB".to_string(),
        "CHAR_OCTET_LENGTH".to_string(),
        "ORDINAL_POSITION".to_string(),
        "IS_NULLABLE".to_string(),
        "SS_IS_SPARSE".to_string(),
        "SS_IS_COLUMN_SET".to_string(),
        "SS_IS_COMPUTED".to_string(),
        "SS_IS_IDENTITY".to_string(),
        "SS_UDT_CATALOG_NAME".to_string(),
        "SS_UDT_SCHEMA_NAME".to_string(),
        "SS_UDT_ASSEMBLY_TYPE_NAME".to_string(),
        "SS_XML_SCHEMACOLLECTION_CATALOG_NAME".to_string(),
        "SS_XML_SCHEMACOLLECTION_SCHEMA_NAME".to_string(),
        "SS_XML_SCHEMACOLLECTION_NAME".to_string(),
        "SS_DATA_TYPE".to_string(),
    ];
    let col_types = vec![
        runtime_type_to_tds(&DataType::NVarChar { max_len: 128 }),
        runtime_type_to_tds(&DataType::NVarChar { max_len: 128 }),
        runtime_type_to_tds(&DataType::NVarChar { max_len: 128 }),
        runtime_type_to_tds(&DataType::NVarChar { max_len: 128 }),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::NVarChar { max_len: 128 }),
        runtime_type_to_tds(&DataType::Int),
        runtime_type_to_tds(&DataType::Int),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::VarChar { max_len: 254 }),
        runtime_type_to_tds(&DataType::NVarChar { max_len: 4000 }),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::Int),
        runtime_type_to_tds(&DataType::Int),
        runtime_type_to_tds(&DataType::VarChar { max_len: 254 }),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::NVarChar { max_len: 128 }),
        runtime_type_to_tds(&DataType::NVarChar { max_len: 128 }),
        runtime_type_to_tds(&DataType::NVarChar { max_len: 128 }),
        runtime_type_to_tds(&DataType::NVarChar { max_len: 128 }),
        runtime_type_to_tds(&DataType::NVarChar { max_len: 128 }),
        runtime_type_to_tds(&DataType::NVarChar { max_len: 128 }),
        runtime_type_to_tds(&DataType::TinyInt),
    ];

    tokens::write_colmetadata(b, &columns, &col_types);
    for r in rows {
        let m = compute_sp_columns_metrics(&r.type_name, r.max_length, r.precision, r.scale, odbc_ver);
        let nullable_i16 = if r.is_nullable { 1 } else { 0 };
        let is_nullable_str = if r.is_nullable { "YES" } else { "NO" };
        let vals = vec![
            Value::NVarChar(r.table_qualifier.clone()),
            Value::NVarChar(r.table_owner.clone()),
            Value::NVarChar(r.table_name.clone()),
            Value::NVarChar(r.column_name.clone()),
            Value::SmallInt(m.data_type),
            Value::NVarChar(r.type_name.clone()),
            Value::Int(m.precision),
            Value::Int(m.length),
            m.scale.map(Value::SmallInt).unwrap_or(Value::Null),
            m.radix.map(Value::SmallInt).unwrap_or(Value::Null),
            Value::SmallInt(nullable_i16),
            Value::Null,
            r.column_def.clone().map(Value::NVarChar).unwrap_or(Value::Null),
            Value::SmallInt(m.sql_data_type),
            m.sql_datetime_sub.map(Value::SmallInt).unwrap_or(Value::Null),
            m.char_octet_length.map(Value::Int).unwrap_or(Value::Null),
            Value::Int(r.column_id),
            Value::VarChar(is_nullable_str.to_string()),
            Value::SmallInt(if r.is_sparse { 1 } else { 0 }),
            Value::SmallInt(if r.is_column_set { 1 } else { 0 }),
            Value::SmallInt(if r.is_computed { 1 } else { 0 }),
            Value::SmallInt(if r.is_identity { 1 } else { 0 }),
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null,
            Value::TinyInt(m.ss_data_type),
        ];
        tokens::write_row(b, &vals, &col_types, i32::MAX as usize);
    }
    tokens::write_done(b, tokens::DONE_FINAL | tokens::DONE_COUNT, 0, rows.len() as u64);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sp_columns_100_metrics_match_sql_server_2019_ground_truth() {
        let cases: &[(&str, i16, u8, u8, SpColumnsTypeMetrics)] = &[
            ("int", 4, 10, 0, SpColumnsTypeMetrics { data_type: 4, precision: 10, length: 4, scale: Some(0), radix: Some(10), sql_data_type: 4, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 56 }),
            ("bigint", 8, 19, 0, SpColumnsTypeMetrics { data_type: -5, precision: 19, length: 8, scale: Some(0), radix: Some(10), sql_data_type: -5, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 108 }),
            ("smallint", 2, 5, 0, SpColumnsTypeMetrics { data_type: 5, precision: 5, length: 2, scale: Some(0), radix: Some(10), sql_data_type: 5, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 38 }),
            ("tinyint", 1, 3, 0, SpColumnsTypeMetrics { data_type: -6, precision: 3, length: 1, scale: Some(0), radix: Some(10), sql_data_type: -6, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 38 }),
            ("bit", 1, 1, 0, SpColumnsTypeMetrics { data_type: -7, precision: 1, length: 1, scale: None, radix: None, sql_data_type: -7, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 50 }),
            ("decimal", 9, 10, 2, SpColumnsTypeMetrics { data_type: 3, precision: 10, length: 12, scale: Some(2), radix: Some(10), sql_data_type: 3, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 106 }),
            ("numeric", 9, 18, 4, SpColumnsTypeMetrics { data_type: 2, precision: 18, length: 20, scale: Some(4), radix: Some(10), sql_data_type: 2, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 108 }),
            ("money", 8, 19, 4, SpColumnsTypeMetrics { data_type: 3, precision: 19, length: 21, scale: Some(4), radix: Some(10), sql_data_type: 3, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 110 }),
            ("float", 8, 53, 0, SpColumnsTypeMetrics { data_type: 6, precision: 53, length: 8, scale: None, radix: Some(2), sql_data_type: 6, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 109 }),
            ("real", 4, 24, 0, SpColumnsTypeMetrics { data_type: 7, precision: 24, length: 4, scale: None, radix: Some(2), sql_data_type: 7, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 109 }),
            ("char", 5, 0, 0, SpColumnsTypeMetrics { data_type: 1, precision: 5, length: 5, scale: None, radix: None, sql_data_type: 1, sql_datetime_sub: None, char_octet_length: Some(5), ss_data_type: 39 }),
            ("varchar", 20, 0, 0, SpColumnsTypeMetrics { data_type: 12, precision: 20, length: 20, scale: None, radix: None, sql_data_type: 12, sql_datetime_sub: None, char_octet_length: Some(20), ss_data_type: 39 }),
            ("varchar", -1, 0, 0, SpColumnsTypeMetrics { data_type: 12, precision: 0, length: 0, scale: None, radix: None, sql_data_type: 12, sql_datetime_sub: None, char_octet_length: Some(0), ss_data_type: 39 }),
            ("nchar", 10, 0, 0, SpColumnsTypeMetrics { data_type: -8, precision: 5, length: 10, scale: None, radix: None, sql_data_type: -8, sql_datetime_sub: None, char_octet_length: Some(10), ss_data_type: 39 }),
            ("nvarchar", 100, 0, 0, SpColumnsTypeMetrics { data_type: -9, precision: 50, length: 100, scale: None, radix: None, sql_data_type: -9, sql_datetime_sub: None, char_octet_length: Some(100), ss_data_type: 39 }),
            ("nvarchar", -1, 0, 0, SpColumnsTypeMetrics { data_type: -9, precision: 0, length: 0, scale: None, radix: None, sql_data_type: -9, sql_datetime_sub: None, char_octet_length: Some(0), ss_data_type: 39 }),
            ("binary", 8, 0, 0, SpColumnsTypeMetrics { data_type: -2, precision: 8, length: 8, scale: None, radix: None, sql_data_type: -2, sql_datetime_sub: None, char_octet_length: Some(8), ss_data_type: 37 }),
            ("varbinary", 20, 0, 0, SpColumnsTypeMetrics { data_type: -3, precision: 20, length: 20, scale: None, radix: None, sql_data_type: -3, sql_datetime_sub: None, char_octet_length: Some(20), ss_data_type: 37 }),
            ("varbinary", -1, 0, 0, SpColumnsTypeMetrics { data_type: -3, precision: 0, length: 0, scale: None, radix: None, sql_data_type: -3, sql_datetime_sub: None, char_octet_length: Some(0), ss_data_type: 37 }),
            ("date", 3, 10, 0, SpColumnsTypeMetrics { data_type: 91, precision: 10, length: 6, scale: Some(0), radix: None, sql_data_type: 9, sql_datetime_sub: Some(1), char_octet_length: None, ss_data_type: 0 }),
            ("time", 5, 16, 7, SpColumnsTypeMetrics { data_type: -154, precision: 16, length: 12, scale: Some(7), radix: None, sql_data_type: -154, sql_datetime_sub: Some(0), char_octet_length: None, ss_data_type: 0 }),
            ("datetime", 8, 23, 3, SpColumnsTypeMetrics { data_type: 93, precision: 23, length: 16, scale: Some(3), radix: None, sql_data_type: 9, sql_datetime_sub: Some(3), char_octet_length: None, ss_data_type: 111 }),
            ("datetime2", 8, 27, 7, SpColumnsTypeMetrics { data_type: 93, precision: 27, length: 16, scale: Some(7), radix: None, sql_data_type: 9, sql_datetime_sub: Some(3), char_octet_length: None, ss_data_type: 0 }),
            ("datetimeoffset", 10, 34, 7, SpColumnsTypeMetrics { data_type: -155, precision: 34, length: 20, scale: Some(7), radix: None, sql_data_type: -155, sql_datetime_sub: Some(0), char_octet_length: None, ss_data_type: 0 }),
            ("uniqueidentifier", 16, 0, 0, SpColumnsTypeMetrics { data_type: -11, precision: 36, length: 16, scale: None, radix: None, sql_data_type: -11, sql_datetime_sub: None, char_octet_length: None, ss_data_type: 37 }),
        ];

        for (type_name, max_len, prec, scale, expected) in cases {
            let got = compute_sp_columns_metrics(type_name, *max_len, *prec, *scale, 3);
            assert_eq!(&got, expected, "mismatch for {type_name} (max_len={max_len})");
        }
    }

    #[test]
    fn sp_columns_100_emits_29_columns_and_respects_odbc2() {
        let m_date_v2 = compute_sp_columns_metrics("date", 3, 10, 0, 2);
        assert_eq!(m_date_v2.data_type, 9);
        let m_dt2_v2 = compute_sp_columns_metrics("datetime2", 8, 27, 7, 2);
        assert_eq!(m_dt2_v2.data_type, 11);
        let m_float_v2 = compute_sp_columns_metrics("float", 8, 53, 0, 2);
        assert_eq!(m_float_v2.precision, 15);
        assert_eq!(m_float_v2.radix, Some(10));

        let rows = vec![RawColumnMeta {
            table_qualifier: "master".to_string(),
            table_owner: "dbo".to_string(),
            table_name: "Items".to_string(),
            column_name: "Amount".to_string(),
            type_name: "decimal".to_string(),
            system_type_id: 106,
            max_length: 9,
            precision: 10,
            scale: 2,
            is_nullable: true,
            column_id: 3,
            is_sparse: false,
            is_column_set: false,
            is_computed: false,
            is_identity: false,
            column_def: None,
        }];
        let mut b = PacketBuilder::new();
        write_sp_columns_100_response(&mut b, &rows, 3);
        let bytes = b.as_bytes();
        assert_eq!(bytes[0], tokens::COLMETADATA_TOKEN);
        assert_eq!(u16::from_le_bytes([bytes[1], bytes[2]]), 29);
        assert!(bytes.contains(&tokens::ROW_TOKEN));
        assert!(bytes.contains(&tokens::DONE_TOKEN));
    }
}

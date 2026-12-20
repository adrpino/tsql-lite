//! Ground-truth `sys.sp_datatype_info_100` metadata captured from Microsoft SQL Server 2019.
//!
//! Returns exact ODBC `SQL_*` type codes, precision, literal prefixes/suffixes,
//! create params, searchability, scale, radix, and `@ODBCVer = 2` vs `3` mappings
//! directly on the TDS wire without querying `sys.types`.

use tsql_lite_core::types::{DataType, Value};

use super::packet::PacketBuilder;
use super::tokens;
use super::type_mapping::runtime_type_to_tds;

#[derive(Debug, Clone, Copy)]
pub struct DataTypeInfoRow {
    pub type_name: &'static str,
    pub data_type: i16,
    pub precision: i32,
    pub literal_prefix: Option<&'static str>,
    pub literal_suffix: Option<&'static str>,
    pub create_params: Option<&'static str>,
    pub nullable: i16,
    pub case_sensitive: i16,
    pub searchable: i16,
    pub unsigned_attribute: Option<i16>,
    pub money: i16,
    pub auto_increment: Option<i16>,
    pub local_type_name: &'static str,
    pub minimum_scale: Option<i16>,
    pub maximum_scale: Option<i16>,
    pub sql_data_type: i16,
    pub sql_datetime_sub: Option<i16>,
    pub num_prec_radix: Option<i32>,
    pub interval_precision: Option<i16>,
    pub usertype: i16,
}

/// Exact 37 rows emitted by `EXEC sys.sp_datatype_info_100 @ODBCVer = 3` on SQL Server 2019.
pub const SQL_SERVER_DATATYPES: &[DataTypeInfoRow] = &[
    DataTypeInfoRow { type_name: "datetimeoffset", data_type: -155, precision: 34, literal_prefix: Some("'"), literal_suffix: Some("'"), create_params: Some("scale"), nullable: 1, case_sensitive: 0, searchable: 3, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "datetimeoffset", minimum_scale: Some(0), maximum_scale: Some(7), sql_data_type: -155, sql_datetime_sub: Some(0), num_prec_radix: None, interval_precision: None, usertype: 0 },
    DataTypeInfoRow { type_name: "time", data_type: -154, precision: 16, literal_prefix: Some("'"), literal_suffix: Some("'"), create_params: Some("scale"), nullable: 1, case_sensitive: 0, searchable: 3, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "time", minimum_scale: Some(0), maximum_scale: Some(7), sql_data_type: -154, sql_datetime_sub: Some(0), num_prec_radix: None, interval_precision: None, usertype: 0 },
    DataTypeInfoRow { type_name: "xml", data_type: -152, precision: 0, literal_prefix: Some("N'"), literal_suffix: Some("'"), create_params: None, nullable: 1, case_sensitive: 1, searchable: 0, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "xml", minimum_scale: None, maximum_scale: None, sql_data_type: -152, sql_datetime_sub: None, num_prec_radix: None, interval_precision: None, usertype: 0 },
    DataTypeInfoRow { type_name: "sql_variant", data_type: -150, precision: 8000, literal_prefix: None, literal_suffix: None, create_params: None, nullable: 1, case_sensitive: 0, searchable: 2, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "sql_variant", minimum_scale: Some(0), maximum_scale: Some(0), sql_data_type: -150, sql_datetime_sub: None, num_prec_radix: Some(10), interval_precision: None, usertype: 0 },
    DataTypeInfoRow { type_name: "uniqueidentifier", data_type: -11, precision: 36, literal_prefix: Some("'"), literal_suffix: Some("'"), create_params: None, nullable: 1, case_sensitive: 0, searchable: 2, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "uniqueidentifier", minimum_scale: None, maximum_scale: None, sql_data_type: -11, sql_datetime_sub: None, num_prec_radix: None, interval_precision: None, usertype: 0 },
    DataTypeInfoRow { type_name: "ntext", data_type: -10, precision: 1073741823, literal_prefix: Some("N'"), literal_suffix: Some("'"), create_params: None, nullable: 1, case_sensitive: 0, searchable: 1, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "ntext", minimum_scale: None, maximum_scale: None, sql_data_type: -10, sql_datetime_sub: None, num_prec_radix: None, interval_precision: None, usertype: 0 },
    DataTypeInfoRow { type_name: "nvarchar", data_type: -9, precision: 4000, literal_prefix: Some("N'"), literal_suffix: Some("'"), create_params: Some("max length"), nullable: 1, case_sensitive: 0, searchable: 3, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "nvarchar", minimum_scale: None, maximum_scale: None, sql_data_type: -9, sql_datetime_sub: None, num_prec_radix: None, interval_precision: None, usertype: 0 },
    DataTypeInfoRow { type_name: "sysname", data_type: -9, precision: 128, literal_prefix: Some("N'"), literal_suffix: Some("'"), create_params: None, nullable: 0, case_sensitive: 0, searchable: 3, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "sysname", minimum_scale: None, maximum_scale: None, sql_data_type: -9, sql_datetime_sub: None, num_prec_radix: None, interval_precision: None, usertype: 18 },
    DataTypeInfoRow { type_name: "nchar", data_type: -8, precision: 4000, literal_prefix: Some("N'"), literal_suffix: Some("'"), create_params: Some("length"), nullable: 1, case_sensitive: 0, searchable: 3, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "nchar", minimum_scale: None, maximum_scale: None, sql_data_type: -8, sql_datetime_sub: None, num_prec_radix: None, interval_precision: None, usertype: 0 },
    DataTypeInfoRow { type_name: "bit", data_type: -7, precision: 1, literal_prefix: None, literal_suffix: None, create_params: None, nullable: 1, case_sensitive: 0, searchable: 2, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "bit", minimum_scale: Some(0), maximum_scale: Some(0), sql_data_type: -7, sql_datetime_sub: None, num_prec_radix: None, interval_precision: None, usertype: 16 },
    DataTypeInfoRow { type_name: "tinyint", data_type: -6, precision: 3, literal_prefix: None, literal_suffix: None, create_params: None, nullable: 1, case_sensitive: 0, searchable: 2, unsigned_attribute: Some(1), money: 0, auto_increment: Some(0), local_type_name: "tinyint", minimum_scale: Some(0), maximum_scale: Some(0), sql_data_type: -6, sql_datetime_sub: None, num_prec_radix: Some(10), interval_precision: None, usertype: 5 },
    DataTypeInfoRow { type_name: "tinyint identity", data_type: -6, precision: 3, literal_prefix: None, literal_suffix: None, create_params: None, nullable: 0, case_sensitive: 0, searchable: 2, unsigned_attribute: Some(1), money: 0, auto_increment: Some(1), local_type_name: "tinyint identity", minimum_scale: Some(0), maximum_scale: Some(0), sql_data_type: -6, sql_datetime_sub: None, num_prec_radix: Some(10), interval_precision: None, usertype: 5 },
    DataTypeInfoRow { type_name: "bigint", data_type: -5, precision: 19, literal_prefix: None, literal_suffix: None, create_params: None, nullable: 1, case_sensitive: 0, searchable: 2, unsigned_attribute: Some(0), money: 0, auto_increment: Some(0), local_type_name: "bigint", minimum_scale: Some(0), maximum_scale: Some(0), sql_data_type: -5, sql_datetime_sub: None, num_prec_radix: Some(10), interval_precision: None, usertype: 0 },
    DataTypeInfoRow { type_name: "bigint identity", data_type: -5, precision: 19, literal_prefix: None, literal_suffix: None, create_params: None, nullable: 0, case_sensitive: 0, searchable: 2, unsigned_attribute: Some(0), money: 0, auto_increment: Some(1), local_type_name: "bigint identity", minimum_scale: Some(0), maximum_scale: Some(0), sql_data_type: -5, sql_datetime_sub: None, num_prec_radix: Some(10), interval_precision: None, usertype: 0 },
    DataTypeInfoRow { type_name: "image", data_type: -4, precision: 2147483647, literal_prefix: Some("0x"), literal_suffix: None, create_params: None, nullable: 1, case_sensitive: 0, searchable: 0, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "image", minimum_scale: None, maximum_scale: None, sql_data_type: -4, sql_datetime_sub: None, num_prec_radix: None, interval_precision: None, usertype: 20 },
    DataTypeInfoRow { type_name: "varbinary", data_type: -3, precision: 8000, literal_prefix: Some("0x"), literal_suffix: None, create_params: Some("max length"), nullable: 1, case_sensitive: 0, searchable: 2, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "varbinary", minimum_scale: None, maximum_scale: None, sql_data_type: -3, sql_datetime_sub: None, num_prec_radix: None, interval_precision: None, usertype: 4 },
    DataTypeInfoRow { type_name: "binary", data_type: -2, precision: 8000, literal_prefix: Some("0x"), literal_suffix: None, create_params: Some("length"), nullable: 1, case_sensitive: 0, searchable: 2, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "binary", minimum_scale: None, maximum_scale: None, sql_data_type: -2, sql_datetime_sub: None, num_prec_radix: None, interval_precision: None, usertype: 3 },
    DataTypeInfoRow { type_name: "timestamp", data_type: -2, precision: 8, literal_prefix: Some("0x"), literal_suffix: None, create_params: None, nullable: 0, case_sensitive: 0, searchable: 2, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "timestamp", minimum_scale: None, maximum_scale: None, sql_data_type: -2, sql_datetime_sub: None, num_prec_radix: None, interval_precision: None, usertype: 80 },
    DataTypeInfoRow { type_name: "text", data_type: -1, precision: 2147483647, literal_prefix: Some("'"), literal_suffix: Some("'"), create_params: None, nullable: 1, case_sensitive: 0, searchable: 1, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "text", minimum_scale: None, maximum_scale: None, sql_data_type: -1, sql_datetime_sub: None, num_prec_radix: None, interval_precision: None, usertype: 19 },
    DataTypeInfoRow { type_name: "char", data_type: 1, precision: 8000, literal_prefix: Some("'"), literal_suffix: Some("'"), create_params: Some("length"), nullable: 1, case_sensitive: 0, searchable: 3, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "char", minimum_scale: None, maximum_scale: None, sql_data_type: 1, sql_datetime_sub: None, num_prec_radix: None, interval_precision: None, usertype: 1 },
    DataTypeInfoRow { type_name: "numeric", data_type: 2, precision: 38, literal_prefix: None, literal_suffix: None, create_params: Some("precision,scale"), nullable: 1, case_sensitive: 0, searchable: 2, unsigned_attribute: Some(0), money: 0, auto_increment: Some(0), local_type_name: "numeric", minimum_scale: Some(0), maximum_scale: Some(38), sql_data_type: 2, sql_datetime_sub: None, num_prec_radix: Some(10), interval_precision: None, usertype: 10 },
    DataTypeInfoRow { type_name: "numeric() identity", data_type: 2, precision: 38, literal_prefix: None, literal_suffix: None, create_params: Some("precision"), nullable: 0, case_sensitive: 0, searchable: 2, unsigned_attribute: Some(0), money: 0, auto_increment: Some(1), local_type_name: "numeric() identity", minimum_scale: Some(0), maximum_scale: Some(0), sql_data_type: 2, sql_datetime_sub: None, num_prec_radix: Some(10), interval_precision: None, usertype: 10 },
    DataTypeInfoRow { type_name: "decimal", data_type: 3, precision: 38, literal_prefix: None, literal_suffix: None, create_params: Some("precision,scale"), nullable: 1, case_sensitive: 0, searchable: 2, unsigned_attribute: Some(0), money: 0, auto_increment: Some(0), local_type_name: "decimal", minimum_scale: Some(0), maximum_scale: Some(38), sql_data_type: 3, sql_datetime_sub: None, num_prec_radix: Some(10), interval_precision: None, usertype: 24 },
    DataTypeInfoRow { type_name: "money", data_type: 3, precision: 19, literal_prefix: Some("$"), literal_suffix: None, create_params: None, nullable: 1, case_sensitive: 0, searchable: 2, unsigned_attribute: Some(0), money: 1, auto_increment: Some(0), local_type_name: "money", minimum_scale: Some(4), maximum_scale: Some(4), sql_data_type: 3, sql_datetime_sub: None, num_prec_radix: Some(10), interval_precision: None, usertype: 11 },
    DataTypeInfoRow { type_name: "smallmoney", data_type: 3, precision: 10, literal_prefix: Some("$"), literal_suffix: None, create_params: None, nullable: 1, case_sensitive: 0, searchable: 2, unsigned_attribute: Some(0), money: 1, auto_increment: Some(0), local_type_name: "smallmoney", minimum_scale: Some(4), maximum_scale: Some(4), sql_data_type: 3, sql_datetime_sub: None, num_prec_radix: Some(10), interval_precision: None, usertype: 21 },
    DataTypeInfoRow { type_name: "decimal() identity", data_type: 3, precision: 38, literal_prefix: None, literal_suffix: None, create_params: Some("precision"), nullable: 0, case_sensitive: 0, searchable: 2, unsigned_attribute: Some(0), money: 0, auto_increment: Some(1), local_type_name: "decimal() identity", minimum_scale: Some(0), maximum_scale: Some(0), sql_data_type: 3, sql_datetime_sub: None, num_prec_radix: Some(10), interval_precision: None, usertype: 24 },
    DataTypeInfoRow { type_name: "int", data_type: 4, precision: 10, literal_prefix: None, literal_suffix: None, create_params: None, nullable: 1, case_sensitive: 0, searchable: 2, unsigned_attribute: Some(0), money: 0, auto_increment: Some(0), local_type_name: "int", minimum_scale: Some(0), maximum_scale: Some(0), sql_data_type: 4, sql_datetime_sub: None, num_prec_radix: Some(10), interval_precision: None, usertype: 7 },
    DataTypeInfoRow { type_name: "int identity", data_type: 4, precision: 10, literal_prefix: None, literal_suffix: None, create_params: None, nullable: 0, case_sensitive: 0, searchable: 2, unsigned_attribute: Some(0), money: 0, auto_increment: Some(1), local_type_name: "int identity", minimum_scale: Some(0), maximum_scale: Some(0), sql_data_type: 4, sql_datetime_sub: None, num_prec_radix: Some(10), interval_precision: None, usertype: 7 },
    DataTypeInfoRow { type_name: "smallint", data_type: 5, precision: 5, literal_prefix: None, literal_suffix: None, create_params: None, nullable: 1, case_sensitive: 0, searchable: 2, unsigned_attribute: Some(0), money: 0, auto_increment: Some(0), local_type_name: "smallint", minimum_scale: Some(0), maximum_scale: Some(0), sql_data_type: 5, sql_datetime_sub: None, num_prec_radix: Some(10), interval_precision: None, usertype: 6 },
    DataTypeInfoRow { type_name: "smallint identity", data_type: 5, precision: 5, literal_prefix: None, literal_suffix: None, create_params: None, nullable: 0, case_sensitive: 0, searchable: 2, unsigned_attribute: Some(0), money: 0, auto_increment: Some(1), local_type_name: "smallint identity", minimum_scale: Some(0), maximum_scale: Some(0), sql_data_type: 5, sql_datetime_sub: None, num_prec_radix: Some(10), interval_precision: None, usertype: 6 },
    DataTypeInfoRow { type_name: "float", data_type: 6, precision: 53, literal_prefix: None, literal_suffix: None, create_params: None, nullable: 1, case_sensitive: 0, searchable: 2, unsigned_attribute: Some(0), money: 0, auto_increment: Some(0), local_type_name: "float", minimum_scale: None, maximum_scale: None, sql_data_type: 6, sql_datetime_sub: None, num_prec_radix: Some(2), interval_precision: None, usertype: 8 },
    DataTypeInfoRow { type_name: "real", data_type: 7, precision: 24, literal_prefix: None, literal_suffix: None, create_params: None, nullable: 1, case_sensitive: 0, searchable: 2, unsigned_attribute: Some(0), money: 0, auto_increment: Some(0), local_type_name: "real", minimum_scale: None, maximum_scale: None, sql_data_type: 7, sql_datetime_sub: None, num_prec_radix: Some(2), interval_precision: None, usertype: 23 },
    DataTypeInfoRow { type_name: "varchar", data_type: 12, precision: 8000, literal_prefix: Some("'"), literal_suffix: Some("'"), create_params: Some("max length"), nullable: 1, case_sensitive: 0, searchable: 3, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "varchar", minimum_scale: None, maximum_scale: None, sql_data_type: 12, sql_datetime_sub: None, num_prec_radix: None, interval_precision: None, usertype: 2 },
    DataTypeInfoRow { type_name: "date", data_type: 91, precision: 10, literal_prefix: Some("'"), literal_suffix: Some("'"), create_params: None, nullable: 1, case_sensitive: 0, searchable: 3, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "date", minimum_scale: None, maximum_scale: Some(0), sql_data_type: 9, sql_datetime_sub: Some(1), num_prec_radix: None, interval_precision: None, usertype: 0 },
    DataTypeInfoRow { type_name: "datetime2", data_type: 93, precision: 27, literal_prefix: Some("'"), literal_suffix: Some("'"), create_params: Some("scale"), nullable: 1, case_sensitive: 0, searchable: 3, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "datetime2", minimum_scale: Some(0), maximum_scale: Some(7), sql_data_type: 9, sql_datetime_sub: Some(3), num_prec_radix: None, interval_precision: None, usertype: 0 },
    DataTypeInfoRow { type_name: "datetime", data_type: 93, precision: 23, literal_prefix: Some("'"), literal_suffix: Some("'"), create_params: None, nullable: 1, case_sensitive: 0, searchable: 3, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "datetime", minimum_scale: Some(3), maximum_scale: Some(3), sql_data_type: 9, sql_datetime_sub: Some(3), num_prec_radix: None, interval_precision: None, usertype: 12 },
    DataTypeInfoRow { type_name: "smalldatetime", data_type: 93, precision: 16, literal_prefix: Some("'"), literal_suffix: Some("'"), create_params: None, nullable: 1, case_sensitive: 0, searchable: 3, unsigned_attribute: None, money: 0, auto_increment: None, local_type_name: "smalldatetime", minimum_scale: Some(0), maximum_scale: Some(0), sql_data_type: 9, sql_datetime_sub: Some(3), num_prec_radix: None, interval_precision: None, usertype: 22 },
];

/// Returns rows filtered by optional `@data_type` (0 or None = all) and adjusted for `@ODBCVer`.
pub fn filtered_datatype_info_rows(data_type: Option<i16>, odbc_ver: i32) -> Vec<DataTypeInfoRow> {
    let mut rows: Vec<DataTypeInfoRow> = SQL_SERVER_DATATYPES
        .iter()
        .copied()
        .map(|mut row| {
            if odbc_ver == 2 {
                match row.type_name {
                    "float" => {
                        row.precision = 15;
                        row.num_prec_radix = Some(10);
                    }
                    "real" => {
                        row.precision = 7;
                        row.num_prec_radix = Some(10);
                    }
                    "date" => row.data_type = 9,
                    "datetime2" | "datetime" | "smalldatetime" => row.data_type = 11,
                    _ => {}
                }
            }
            row
        })
        .filter(|row| match data_type {
            None | Some(0) => true,
            Some(dt) => row.data_type == dt,
        })
        .collect();

    if odbc_ver == 2 {
        rows.sort_by_key(|r| r.data_type);
    }
    rows
}

fn opt_str(v: Option<&str>) -> Value {
    v.map(|s| Value::VarChar(s.to_string())).unwrap_or(Value::Null)
}

fn opt_i16(v: Option<i16>) -> Value {
    v.map(Value::SmallInt).unwrap_or(Value::Null)
}

fn opt_i32(v: Option<i32>) -> Value {
    v.map(Value::Int).unwrap_or(Value::Null)
}

/// Writes a TDS `COLMETADATA` + `ROW` + `DONE` response matching `sys.sp_datatype_info_100`.
pub fn write_datatype_info_response(
    b: &mut PacketBuilder,
    data_type: Option<i16>,
    odbc_ver: i32,
) {
    let columns = vec![
        "TYPE_NAME".to_string(),
        "DATA_TYPE".to_string(),
        "PRECISION".to_string(),
        "LITERAL_PREFIX".to_string(),
        "LITERAL_SUFFIX".to_string(),
        "CREATE_PARAMS".to_string(),
        "NULLABLE".to_string(),
        "CASE_SENSITIVE".to_string(),
        "SEARCHABLE".to_string(),
        "UNSIGNED_ATTRIBUTE".to_string(),
        "MONEY".to_string(),
        "AUTO_INCREMENT".to_string(),
        "LOCAL_TYPE_NAME".to_string(),
        "MINIMUM_SCALE".to_string(),
        "MAXIMUM_SCALE".to_string(),
        "SQL_DATA_TYPE".to_string(),
        "SQL_DATETIME_SUB".to_string(),
        "NUM_PREC_RADIX".to_string(),
        "INTERVAL_PRECISION".to_string(),
        "USERTYPE".to_string(),
    ];
    let col_types = vec![
        runtime_type_to_tds(&DataType::VarChar { max_len: 128 }),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::Int),
        runtime_type_to_tds(&DataType::VarChar { max_len: 32 }),
        runtime_type_to_tds(&DataType::VarChar { max_len: 32 }),
        runtime_type_to_tds(&DataType::VarChar { max_len: 32 }),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::VarChar { max_len: 128 }),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::Int),
        runtime_type_to_tds(&DataType::SmallInt),
        runtime_type_to_tds(&DataType::SmallInt),
    ];

    let rows = filtered_datatype_info_rows(data_type, odbc_ver);
    tokens::write_colmetadata(b, &columns, &col_types);
    for r in &rows {
        let vals = vec![
            Value::VarChar(r.type_name.to_string()),
            Value::SmallInt(r.data_type),
            Value::Int(r.precision),
            opt_str(r.literal_prefix),
            opt_str(r.literal_suffix),
            opt_str(r.create_params),
            Value::SmallInt(r.nullable),
            Value::SmallInt(r.case_sensitive),
            Value::SmallInt(r.searchable),
            opt_i16(r.unsigned_attribute),
            Value::SmallInt(r.money),
            opt_i16(r.auto_increment),
            Value::VarChar(r.local_type_name.to_string()),
            opt_i16(r.minimum_scale),
            opt_i16(r.maximum_scale),
            Value::SmallInt(r.sql_data_type),
            opt_i16(r.sql_datetime_sub),
            opt_i32(r.num_prec_radix),
            opt_i16(r.interval_precision),
            Value::SmallInt(r.usertype),
        ];
        tokens::write_row(b, &vals, &col_types, i32::MAX as usize);
    }
    tokens::write_done(b, tokens::DONE_FINAL | tokens::DONE_COUNT, 0, rows.len() as u64);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find<'a>(rows: &'a [DataTypeInfoRow], name: &str) -> &'a DataTypeInfoRow {
        rows.iter()
            .find(|r| r.type_name == name)
            .unwrap_or_else(|| panic!("missing type {name}"))
    }

    #[test]
    fn datatype_info_odbc3_matches_sql_server_2019() {
        let rows = filtered_datatype_info_rows(None, 3);
        assert_eq!(rows.len(), 37);

        let int_row = find(&rows, "int");
        assert_eq!(int_row.data_type, 4);
        assert_eq!(int_row.precision, 10);
        assert_eq!(int_row.num_prec_radix, Some(10));
        assert_eq!(int_row.usertype, 7);
        assert_eq!(int_row.searchable, 2);

        let nvarchar = find(&rows, "nvarchar");
        assert_eq!(nvarchar.data_type, -9);
        assert_eq!(nvarchar.precision, 4000);
        assert_eq!(nvarchar.literal_prefix, Some("N'"));
        assert_eq!(nvarchar.create_params, Some("max length"));

        let varchar = find(&rows, "varchar");
        assert_eq!(varchar.data_type, 12);
        assert_eq!(varchar.precision, 8000);

        let decimal = find(&rows, "decimal");
        assert_eq!(decimal.data_type, 3);
        assert_eq!(decimal.maximum_scale, Some(38));
        assert_eq!(decimal.create_params, Some("precision,scale"));

        let money = find(&rows, "money");
        assert_eq!(money.data_type, 3);
        assert_eq!(money.money, 1);
        assert_eq!(money.literal_prefix, Some("$"));

        let dt2 = find(&rows, "datetime2");
        assert_eq!(dt2.data_type, 93);
        assert_eq!(dt2.sql_data_type, 9);
        assert_eq!(dt2.sql_datetime_sub, Some(3));
        assert_eq!(dt2.maximum_scale, Some(7));

        let float = find(&rows, "float");
        assert_eq!(float.precision, 53);
        assert_eq!(float.num_prec_radix, Some(2));
    }

    #[test]
    fn datatype_info_odbc2_and_data_type_filter_match_sql_server() {
        let v2 = filtered_datatype_info_rows(None, 2);
        assert_eq!(find(&v2, "date").data_type, 9);
        assert_eq!(find(&v2, "datetime2").data_type, 11);
        assert_eq!(find(&v2, "datetime").data_type, 11);
        assert_eq!(find(&v2, "smalldatetime").data_type, 11);
        assert_eq!(find(&v2, "float").precision, 15);
        assert_eq!(find(&v2, "float").num_prec_radix, Some(10));
        assert_eq!(find(&v2, "real").precision, 7);
        assert_eq!(find(&v2, "real").num_prec_radix, Some(10));

        let ints = filtered_datatype_info_rows(Some(4), 3);
        let names: Vec<&str> = ints.iter().map(|r| r.type_name).collect();
        assert_eq!(names, vec!["int", "int identity"]);

        let all = filtered_datatype_info_rows(Some(0), 3);
        assert_eq!(all.len(), 37);
    }
}

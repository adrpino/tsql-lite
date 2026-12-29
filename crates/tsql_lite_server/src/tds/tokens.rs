use super::packet::PacketBuilder;
pub use super::token_constants::*;
use super::type_mapping::{
    write_value_wire_bytes, write_value_wire_bytes_with_textsize, TypeInfo,
};
use tsql_lite_core::types::Value;

pub fn write_colmetadata(b: &mut PacketBuilder, columns: &[String], types: &[TypeInfo]) {
    b.put_u8(COLMETADATA_TOKEN);
    b.put_u16_le(columns.len() as u16);

    for (i, col_name) in columns.iter().enumerate() {
        let ti = if i < types.len() {
            &types[i]
        } else {
            // Fallback
            &TypeInfo {
                tds_type: super::type_mapping::NVARCHARTYPE,
                length_prefix: vec![0x00, 0xFF],
                collation: Some(super::type_mapping::DEFAULT_COLLATION),
                scale: None,
                precision: None,
                flags: 0x0001,
            }
        };

        // UserType: 4 bytes (ULONG)
        b.put_u32_le(0);

        // Flags: 2 bytes (USHORT LE)
        b.put_u16_le(ti.flags);

        // TYPE_INFO
        b.put_u8(ti.tds_type);
        b.put_bytes(&ti.length_prefix);

        // Collation for char types
        if let Some(collation) = &ti.collation {
            b.put_bytes(collation);
        }

        // TYPE_INFO tail:
        // - DECIMAL/NUMERIC: precision + scale
        // - TIME/DATETIME2: scale
        if let Some(precision) = ti.precision {
            b.put_u8(precision);
            b.put_u8(ti.scale.unwrap_or(0));
        } else if let Some(scale) = ti.scale {
            b.put_u8(scale);
        }

        // Column name: B_VARCHAR (UTF-16LE)
        b.put_b_vchar_utf16(col_name);
    }
}

pub fn write_row(b: &mut PacketBuilder, row: &[Value], types: &[TypeInfo], textsize: usize) {
    b.put_u8(ROW_TOKEN);
    for (i, value) in row.iter().enumerate() {
        let ti = &types[i];
        write_value_wire_bytes_with_textsize(b, value, ti, textsize);
    }
}

pub fn write_done(b: &mut PacketBuilder, status: u16, cur_cmd: u16, row_count: u64) {
    b.put_u8(DONE_TOKEN);
    b.put_u16_le(status);
    b.put_u16_le(cur_cmd);
    b.put_u64_le(row_count);
}

pub fn write_done_in_proc(b: &mut PacketBuilder, status: u16, cur_cmd: u16, row_count: u64) {
    b.put_u8(DONEINPROC_TOKEN);
    b.put_u16_le(status);
    b.put_u16_le(cur_cmd);
    b.put_u64_le(row_count);
}

pub fn write_doneproc(b: &mut PacketBuilder, status: u16, cur_cmd: u16, row_count: u64) {
    b.put_u8(DONEPROC_TOKEN);
    b.put_u16_le(status);
    b.put_u16_le(cur_cmd);
    b.put_u64_le(row_count);
}

pub fn write_returnstatus(b: &mut PacketBuilder, status: i32) {
    b.put_u8(RETURNSTATUS_TOKEN);
    b.put_i32_le(status);
}

/// Write a TDS 7.2+ `RETURNVALUE` (`0xAC`) token for an RPC `OUTPUT` / `InputOutput` parameter.
pub fn write_returnvalue(
    b: &mut PacketBuilder,
    param_ordinal: u16,
    param_name: &str,
    value: &Value,
    ti: &TypeInfo,
) {
    b.put_u8(RETURNVALUE_TOKEN);
    b.put_u16_le(param_ordinal);
    b.put_b_vchar_utf16(param_name);
    b.put_u8(0x01); // Status: 0x01 = output parameter of stored procedure
    b.put_u32_le(0); // UserType
    b.put_u16_le(ti.flags);
    b.put_u8(ti.tds_type);
    b.put_bytes(&ti.length_prefix);
    if let Some(collation) = &ti.collation {
        b.put_bytes(collation);
    }
    if let Some(precision) = ti.precision {
        b.put_u8(precision);
        b.put_u8(ti.scale.unwrap_or(0));
    } else if let Some(scale) = ti.scale {
        b.put_u8(scale);
    }
    write_value_wire_bytes(b, value, ti);
}

/// Write a TDS 7.2+ `RETURNVALUE` (`0xAC`) token for an integer output parameter
/// (e.g. cursor handle `@cursor` or prepared statement `@handle`).
pub fn write_output_int(b: &mut PacketBuilder, param_name: &str, value: i32) {
    let ti = TypeInfo {
        tds_type: super::type_mapping::INTNTYPE,
        length_prefix: vec![0x04],
        collation: None,
        scale: None,
        precision: None,
        flags: 0x0001,
    };
    write_returnvalue(b, 0, param_name, &Value::Int(value), &ti);
}

#[allow(clippy::too_many_arguments)]
pub fn write_error(
    b: &mut PacketBuilder,
    number: i32,
    state: u8,
    class: u8,
    message: &str,
    server_name: &str,
    proc_name: &str,
    line_number: i32,
) {
    // First, build the data portion to know its length
    let mut data_b = PacketBuilder::new();
    data_b.put_i32_le(number);
    data_b.put_u8(state);
    data_b.put_u8(class);
    data_b.put_us_vchar_utf16(message);
    data_b.put_b_vchar_utf16(server_name);
    data_b.put_b_vchar_utf16(proc_name);
    data_b.put_i32_le(line_number);

    let data_bytes = data_b.as_bytes();

    b.put_u8(ERROR_TOKEN);
    b.put_u16_le(data_bytes.len() as u16);
    b.put_bytes(data_bytes);
}

pub fn write_envchange_packet_size(b: &mut PacketBuilder, new_size: u16, old_size: u16) {
    b.put_u8(ENVCHANGE_TOKEN);

    let new_val = format!("{}", new_size);
    let old_val = format!("{}", old_size);

    let new_chars = new_val.encode_utf16().count();
    let old_chars = old_val.encode_utf16().count();
    // Length = 1 (type) + 1 (new_len) + new_utf16_bytes + 1 (old_len) + old_utf16_bytes
    let total_len = 1 + 1 + (new_chars * 2) + 1 + (old_chars * 2);
    b.put_u16_le(total_len as u16);

    b.put_u8(ENVCHANGE_PACKET_SIZE);

    // New value: B_VARCHAR (UTF-16 code unit count)
    b.put_u8(new_chars as u8);
    b.put_utf16le(&new_val);

    // Old value
    b.put_u8(old_chars as u8);
    b.put_utf16le(&old_val);
}

pub fn write_envchange_database(b: &mut PacketBuilder, new_db: &str, old_db: &str) {
    b.put_u8(ENVCHANGE_TOKEN);

    let new_chars = new_db.encode_utf16().count();
    let old_chars = old_db.encode_utf16().count();
    let total_len = 1 + 1 + (new_chars * 2) + 1 + (old_chars * 2);
    b.put_u16_le(total_len as u16);

    b.put_u8(ENVCHANGE_DATABASE);

    b.put_u8(new_chars as u8);
    b.put_utf16le(new_db);

    b.put_u8(old_chars as u8);
    b.put_utf16le(old_db);
}

pub fn write_envchange_collation(b: &mut PacketBuilder) {
    b.put_u8(ENVCHANGE_TOKEN);

    // SQL_Latin1_General_CP1_CI_AS: LCID=0x0409, CollationFlags=0x00D0, SortId=0x34.
    // On initial login, [MS-TDS] §2.2.7.9 specifies an empty OldValue (length 0);
    // ODBC Driver 18 rejects a non-empty OldValue on initial collation ENVCHANGE.
    let collation = super::type_mapping::DEFAULT_COLLATION;

    let total_len = 1 + 1 + 5 + 1;
    b.put_u16_le(total_len as u16);

    b.put_u8(ENVCHANGE_COLLATION);

    b.put_u8(5); // new value length
    b.put_bytes(&collation);

    b.put_u8(0); // old value length (empty on login)
}

pub fn write_envchange_language(b: &mut PacketBuilder, new_lang: &str, old_lang: &str) {
    b.put_u8(ENVCHANGE_TOKEN);

    let new_chars = new_lang.encode_utf16().count();
    let old_chars = old_lang.encode_utf16().count();
    let total_len = 1 + 1 + (new_chars * 2) + 1 + (old_chars * 2);
    b.put_u16_le(total_len as u16);

    b.put_u8(ENVCHANGE_LANGUAGE_TYPE);

    b.put_u8(new_chars as u8);
    b.put_utf16le(new_lang);

    b.put_u8(old_chars as u8);
    b.put_utf16le(old_lang);
}

/// Write an ENVCHANGE token for transaction lifecycle events:
/// - `ENVCHANGE_BEGIN_TRANSACTION` (`0x08`): `new_desc = Some(desc)`, `old_desc = None`
/// - `ENVCHANGE_COMMIT_TRANSACTION` (`0x09`): `new_desc = None`, `old_desc = Some(desc)`
/// - `ENVCHANGE_ROLLBACK_TRANSACTION` (`0x0A`): `new_desc = None`, `old_desc = Some(desc)`
pub fn write_envchange_transaction(
    b: &mut PacketBuilder,
    env_type: u8,
    new_desc: Option<u64>,
    old_desc: Option<u64>,
) {
    b.put_u8(ENVCHANGE_TOKEN);
    let new_len: u8 = if new_desc.is_some() { 8 } else { 0 };
    let old_len: u8 = if old_desc.is_some() { 8 } else { 0 };
    let total_len = 1u16 + 1u16 + (new_len as u16) + 1u16 + (old_len as u16);
    b.put_u16_le(total_len);
    b.put_u8(env_type);
    b.put_u8(new_len);
    if let Some(d) = new_desc {
        b.put_u64_le(d);
    }
    b.put_u8(old_len);
    if let Some(d) = old_desc {
        b.put_u64_le(d);
    }
}

#[allow(clippy::too_many_arguments)]
pub fn write_info(
    b: &mut PacketBuilder,
    number: i32,
    state: u8,
    class: u8,
    message: &str,
    server_name: &str,
    proc_name: &str,
    line_number: i32,
) {
    let mut data_b = PacketBuilder::new();
    data_b.put_i32_le(number);
    data_b.put_u8(state);
    data_b.put_u8(class);
    data_b.put_us_vchar_utf16(message);
    data_b.put_b_vchar_utf16(server_name);
    data_b.put_b_vchar_utf16(proc_name);
    data_b.put_i32_le(line_number);

    let data_bytes = data_b.as_bytes();

    b.put_u8(INFO_TOKEN);
    b.put_u16_le(data_bytes.len() as u16);
    b.put_bytes(data_bytes);
}

pub fn write_loginack(b: &mut PacketBuilder, tds_version: u32) {
    write_loginack_for_version(
        b,
        tds_version,
        tsql_lite_core::SqlServerVersion::default(),
    );
}

pub fn write_loginack_for_version(
    b: &mut PacketBuilder,
    tds_version: u32,
    sql_version: tsql_lite_core::SqlServerVersion,
) {
    // Build the data portion first
    let mut data_b = PacketBuilder::new();
    data_b.put_u8(0x01); // Interface: SQL_TSQL
    data_b.put_u32_be(tds_version); // TDS version (BE)

    let prog_name = "Microsoft SQL Server";
    data_b.put_u8(prog_name.encode_utf16().count() as u8); // ProgNameLen
    data_b.put_utf16le(prog_name); // ProgName

    // BuildNum is big-endian per [MS-TDS] §2.2.7.14.
    data_b.put_u8(sql_version.major_num()); // MajorVer
    data_b.put_u8(sql_version.minor_num()); // MinorVer
    data_b.put_u16_be(sql_version.build_num()); // BuildNum

    let data_bytes = data_b.as_bytes();

    b.put_u8(LOGINACK_TOKEN);
    b.put_u16_le(data_bytes.len() as u16);
    b.put_bytes(data_bytes);
}

pub fn write_result_set(
    b: &mut PacketBuilder,
    columns: &[String],
    types: &[TypeInfo],
    rows: &[Vec<Value>],
    cur_cmd: u16,
    textsize: usize,
) {
    write_colmetadata(b, columns, types);

    for row in rows {
        write_row(b, row, types, textsize);
    }

    write_done(b, DONE_COUNT, cur_cmd, rows.len() as u64);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tds::type_mapping::value_to_type_info;

    #[test]
    fn write_row_truncates_varchar_payload() {
        let mut b = PacketBuilder::new();
        let row = vec![Value::VarChar("hello".to_string())];
        let types = vec![value_to_type_info(&row[0])];

        write_row(&mut b, &row, &types, 3);

        let bytes = b.as_bytes();
        assert_eq!(bytes[0], ROW_TOKEN);
        assert!(bytes
            .windows(5)
            .any(|w| w == [0x03, 0x00, b'h', b'e', b'l']));
    }

    #[test]
    fn write_row_truncates_varbinary_payload() {
        let mut b = PacketBuilder::new();
        let row = vec![Value::VarBinary(vec![0x01, 0x02, 0x03, 0x04])];
        let types = vec![value_to_type_info(&row[0])];

        write_row(&mut b, &row, &types, 2);

        let bytes = b.as_bytes();
        assert_eq!(bytes[0], ROW_TOKEN);
        assert!(bytes.windows(4).any(|w| w == [0x02, 0x00, 0x01, 0x02]));
    }

    #[test]
    fn write_output_int_emits_tds72_returnvalue_0xac() {
        let mut b = PacketBuilder::new();
        write_output_int(&mut b, "@cursor", 42);
        let bytes = b.as_bytes();
        assert_eq!(bytes[0], RETURNVALUE_TOKEN);
        assert_ne!(bytes[0], OUTPUT_PARAM_TOKEN);
    }

    #[test]
    fn write_row_truncates_nvarchar_multibyte_and_zero_textsize() {
        let row = vec![Value::NVarChar("café_world".to_string())];
        let types = vec![value_to_type_info(&row[0])];

        // textsize = 8 bytes -> 4 UTF-16 chars ("café") = 8 bytes
        let mut b = PacketBuilder::new();
        write_row(&mut b, &row, &types, 8);
        let bytes = b.as_bytes();
        assert_eq!(bytes[0], ROW_TOKEN);
        assert_eq!(&bytes[1..3], &8u16.to_le_bytes());
        let expected_utf16: Vec<u8> = "café".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(&bytes[3..], expected_utf16.as_slice());

        // textsize = 0 -> empty string (length 0)
        let mut b0 = PacketBuilder::new();
        write_row(&mut b0, &row, &types, 0);
        assert_eq!(b0.as_bytes(), &[ROW_TOKEN, 0x00, 0x00]);
    }

    #[test]
    fn write_envchange_database_and_language_use_utf16_char_count() {
        // "café_db" is 8 UTF-8 bytes but 7 UTF-16 code units (14 bytes).
        let new_db = "café_db";
        let old_db = "master";
        let mut b = PacketBuilder::new();
        write_envchange_database(&mut b, new_db, old_db);
        let bytes = b.as_bytes();
        assert_eq!(bytes[0], ENVCHANGE_TOKEN);
        let expected_len = 1 + 1 + 7 * 2 + 1 + 6 * 2;
        assert_eq!(u16::from_le_bytes([bytes[1], bytes[2]]) as usize, expected_len);
        assert_eq!(bytes[3], ENVCHANGE_DATABASE);
        assert_eq!(bytes[4], 7, "new DB length must be UTF-16 code unit count");
        assert_eq!(bytes[5 + 14], 6, "old DB length must be UTF-16 code unit count");
        assert_eq!(bytes.len(), 3 + expected_len);

        let mut bl = PacketBuilder::new();
        write_envchange_language(&mut bl, "español", "");
        let lb = bl.as_bytes();
        let expected_lang_len = 1 + 1 + 7 * 2 + 1;
        assert_eq!(u16::from_le_bytes([lb[1], lb[2]]) as usize, expected_lang_len);
        assert_eq!(lb[4], 7);
        assert_eq!(lb.len(), 3 + expected_lang_len);
    }

    #[test]
    fn write_row_plp_nvarchar_and_null_framing() {
        use crate::tds::type_mapping::{runtime_type_to_tds, value_to_wire_bytes};
        use tsql_lite_core::types::DataType;

        let plp_type = runtime_type_to_tds(&DataType::NVarChar { max_len: u16::MAX });
        assert!(plp_type.is_plp());

        let long_str = "é".repeat(2500); // 5000 UTF-16 bytes -> 2 PLP chunks (4000 + 1000)
        let mut b = PacketBuilder::new();
        write_row(
            &mut b,
            &[Value::NVarChar(long_str.clone()), Value::Null],
            &[
                runtime_type_to_tds(&DataType::NVarChar { max_len: u16::MAX }),
                runtime_type_to_tds(&DataType::NVarChar { max_len: u16::MAX }),
            ],
            100_000,
        );
        let mut expected = vec![ROW_TOKEN];
        expected.extend_from_slice(&value_to_wire_bytes(&Value::NVarChar(long_str), &plp_type));
        expected.extend_from_slice(&value_to_wire_bytes(&Value::Null, &plp_type));
        assert_eq!(b.as_bytes(), expected.as_slice());
    }
}

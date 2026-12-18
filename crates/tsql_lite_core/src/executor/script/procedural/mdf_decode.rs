//! Pure SQL Server MDF binary type, constraint-expression, identity, and user-row decoders.
//!
//! Split out of [`super::mdf`] to keep page/stream I/O and system-catalog extraction
//! decoupled from column-level binary decoding.

use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike};

use crate::ast::ReferentialAction;
use crate::storage::StoredRow;
use crate::types::{DataType, Value};

use super::mdf::{
    decode_utf16le, resolve_complex_var_column, resolve_legacy_text_pointer, MdfPageMap, RawRecord,
    SysColPar, VarColSlice,
};

/// Pure function: decode SQL Server `syscolpars.idtval` bytes into `(seed, increment, last_value, is_unused)`.
/// SQL Server stores `[last_value: w][increment: w][seed: w][unused_flag: 1B]` where `w` is the
/// fixed byte width of the identity column (`1` TINYINT, `2` SMALLINT, `4` INT, `8` BIGINT).
pub fn decode_identity_idtval(xtype: u8, bytes: &[u8]) -> Option<(i64, i64, i64, bool)> {
    match xtype {
        48 if bytes.len() >= 4 => {
            let last = bytes[0] as i64;
            let inc = bytes[1] as i8 as i64;
            let seed = bytes[2] as i64;
            let unused = bytes[3] != 0;
            Some((seed, inc, last, unused))
        }
        52 if bytes.len() >= 7 => {
            let last = i16::from_le_bytes([bytes[0], bytes[1]]) as i64;
            let inc = i16::from_le_bytes([bytes[2], bytes[3]]) as i64;
            let seed = i16::from_le_bytes([bytes[4], bytes[5]]) as i64;
            let unused = bytes[6] != 0;
            Some((seed, inc, last, unused))
        }
        56 if bytes.len() >= 13 => {
            let last = i32::from_le_bytes(bytes[0..4].try_into().ok()?) as i64;
            let inc = i32::from_le_bytes(bytes[4..8].try_into().ok()?) as i64;
            let seed = i32::from_le_bytes(bytes[8..12].try_into().ok()?) as i64;
            let unused = bytes[12] != 0;
            Some((seed, inc, last, unused))
        }
        127 if bytes.len() >= 25 => {
            let last = i64::from_le_bytes(bytes[0..8].try_into().ok()?);
            let inc = i64::from_le_bytes(bytes[8..16].try_into().ok()?);
            let seed = i64::from_le_bytes(bytes[16..24].try_into().ok()?);
            let unused = bytes[24] != 0;
            Some((seed, inc, last, unused))
        }
        106 | 108 if bytes.len() >= 16 && (bytes.len() - 1).is_multiple_of(3) => {
            let w = (bytes.len() - 1) / 3;
            let dec_i64 = |chunk: &[u8]| -> Option<i64> {
                match decode_sql_decimal(chunk, 0) {
                    Value::Decimal(v, _) => i64::try_from(v).ok(),
                    _ => None,
                }
            };
            let last = dec_i64(&bytes[0..w])?;
            let inc = dec_i64(&bytes[w..2 * w])?;
            let seed = dec_i64(&bytes[2 * w..3 * w])?;
            let unused = bytes[3 * w] != 0;
            Some((seed, inc, last, unused))
        }
        _ => None,
    }
}

/// Pure function: decode SQL Server 2-bit FK referential action code (`0..=3`).
pub fn decode_fk_referential_action(code: u32) -> ReferentialAction {
    match code & 0x03 {
        1 => ReferentialAction::Cascade,
        2 => ReferentialAction::SetNull,
        3 => ReferentialAction::SetDefault,
        _ => ReferentialAction::NoAction,
    }
}

/// Pure function: parse a SQL Server `DEFAULT` or `CHECK` constraint expression string
/// (from `sys.sysobjvalues`, e.g. `"((1))"` or `"([Status]>(0))"`) into a `tsql-lite` AST [`Expr`].
pub fn parse_sql_constraint_expr(sql: &str, is_predicate: bool) -> Option<crate::ast::Expr> {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return None;
    }
    let wrapper = if is_predicate {
        format!("SELECT 1 WHERE {};", trimmed)
    } else {
        format!("SELECT {};", trimmed)
    };
    let stmts = crate::parser::parse_batch(&wrapper).ok()?;
    let crate::ast::Statement::Dml(crate::ast::DmlStatement::Select(sel)) =
        stmts.into_iter().next()?
    else {
        return None;
    };
    if is_predicate {
        sel.selection
    } else {
        sel.projection.into_iter().next().map(|item| item.expr)
    }
}

pub(super) fn sql_xtype_to_datatype(xtype: u8, length: i16, prec: u8, scale: u8) -> DataType {
    match xtype {
        48 => DataType::TinyInt,
        52 => DataType::SmallInt,
        56 => DataType::Int,
        127 => DataType::BigInt,
        104 => DataType::Bit,
        59 | 62 => DataType::Float,
        106 | 108 => DataType::Decimal {
            precision: prec.max(1),
            scale,
        },
        60 => DataType::Money,
        122 => DataType::SmallMoney,
        167 => DataType::VarChar {
            max_len: if length <= 0 { u16::MAX } else { length as u16 },
        },
        231 => DataType::NVarChar {
            max_len: if length <= 0 {
                u16::MAX
            } else {
                (length / 2).max(1) as u16
            },
        },
        175 => DataType::Char {
            len: length.max(1) as u16,
        },
        239 => DataType::NChar {
            len: (length / 2).max(1) as u16,
        },
        165 => DataType::VarBinary {
            max_len: if length <= 0 { u16::MAX } else { length as u16 },
        },
        173 => DataType::Binary {
            len: length.max(1) as u16,
        },
        189 => DataType::Binary { len: 8 },
        35 => DataType::VarChar { max_len: u16::MAX },
        99 => DataType::NVarChar { max_len: u16::MAX },
        34 => DataType::VarBinary { max_len: u16::MAX },
        61 => DataType::DateTime,
        58 => DataType::SmallDateTime,
        40 => DataType::Date,
        41 => DataType::Time,
        42 => DataType::DateTime2,
        43 => DataType::DateTimeOffset,
        36 => DataType::UniqueIdentifier,
        98 => DataType::SqlVariant,
        241 => DataType::Xml,
        _ => DataType::NVarChar { max_len: u16::MAX },
    }
}

/// Pure function: byte width of SQL Server's fractional-time component for `TIME(n)`,
/// `DATETIME2(n)`, and `DATETIMEOFFSET(n)` by scale `0..=7`.
pub fn sql_time_byte_len(scale: u8) -> usize {
    match scale {
        0..=2 => 3,
        3..=4 => 4,
        _ => 5,
    }
}

pub(super) fn fixed_col_byte_len(xtype: u8, length: i16, prec: u8, scale: u8) -> Option<usize> {
    match xtype {
        48 => Some(1),  // tinyint
        52 => Some(2),  // smallint
        56 => Some(4),  // int
        127 => Some(8), // bigint
        104 => Some(0), // bit (packed separately)
        59 => Some(4),  // real
        62 => Some(8),  // float
        60 => Some(8),  // money
        122 => Some(4), // smallmoney
        58 => Some(4),  // smalldatetime
        61 => Some(8),  // datetime
        40 => Some(3),  // date
        41 => Some(sql_time_byte_len(scale)),     // time(scale)
        42 => Some(sql_time_byte_len(scale) + 3), // datetime2(scale)
        43 => Some(sql_time_byte_len(scale) + 5), // datetimeoffset(scale)
        36 => Some(16), // uniqueidentifier
        189 => Some(8), // rowversion / timestamp
        106 | 108 => {
            // SQL Server decimal/numeric fixed storage length by precision
            let len = match prec {
                1..=9 => 5,
                10..=19 => 9,
                20..=28 => 13,
                _ => 17,
            };
            Some(len)
        }
        175 | 173 | 239 => Some(length.max(0) as usize), // char / binary / nchar
        _ => None, // variable-length (varchar, nvarchar, varbinary, xml, etc.)
    }
}

pub(super) fn decode_sql_decimal(bytes: &[u8], scale: u8) -> Value {
    if bytes.is_empty() {
        return Value::Null;
    }
    let positive = bytes[0] != 0;
    let mut raw_mag: u128 = 0;
    for (i, &b) in bytes[1..].iter().enumerate().take(16) {
        raw_mag |= (b as u128) << (i * 8);
    }
    let Ok(mag) = i128::try_from(raw_mag) else {
        return Value::Null;
    };
    let Some(signed) = (if positive { Some(mag) } else { mag.checked_neg() }) else {
        return Value::Null;
    };
    Value::Decimal(signed, scale)
}

pub(super) fn decode_sql_datetime(bytes: &[u8]) -> Value {
    if bytes.len() < 8 {
        return Value::Null;
    }
    // SQL Server DATETIME: 4B ticks (1/300s since midnight) + 4B days since 1900-01-01
    let ticks = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as i64;
    let days = i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as i64;
    let epoch = NaiveDateTime::new(
        NaiveDate::from_ymd_opt(1900, 1, 1).unwrap(),
        NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
    );
    let ms = (ticks * 1000 + 150) / 300;
    match epoch
        .checked_add_signed(Duration::days(days))
        .and_then(|d| d.checked_add_signed(Duration::milliseconds(ms)))
    {
        Some(dt) => Value::DateTime(dt),
        None => Value::Null,
    }
}

pub(super) fn decode_sql_smalldatetime(bytes: &[u8]) -> Value {
    if bytes.len() < 4 {
        return Value::Null;
    }
    // SQL Server SMALLDATETIME: 2B minutes since midnight + 2B days since 1900-01-01
    let mins = u16::from_le_bytes([bytes[0], bytes[1]]) as i64;
    let days = u16::from_le_bytes([bytes[2], bytes[3]]) as i64;
    let epoch = NaiveDateTime::new(
        NaiveDate::from_ymd_opt(1900, 1, 1).unwrap(),
        NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
    );
    Value::SmallDateTime(epoch + Duration::days(days) + Duration::minutes(mins))
}

fn decode_sql_date_raw(bytes: &[u8]) -> Option<NaiveDate> {
    if bytes.len() < 3 {
        return None;
    }
    let days = (bytes[0] as u32) | ((bytes[1] as u32) << 8) | ((bytes[2] as u32) << 16);
    let epoch = NaiveDate::from_ymd_opt(1, 1, 1)?;
    epoch.checked_add_days(chrono::Days::new(days as u64))
}

pub(super) fn decode_sql_date(bytes: &[u8]) -> Value {
    match decode_sql_date_raw(bytes) {
        Some(d) => Value::Date(d),
        None => Value::Null,
    }
}

fn decode_sql_time_raw(bytes: &[u8], scale: u8) -> Option<NaiveTime> {
    let tlen = sql_time_byte_len(scale);
    if bytes.len() < tlen {
        return None;
    }
    let mut ticks: u64 = 0;
    for (i, &b) in bytes[..tlen].iter().enumerate() {
        ticks |= (b as u64) << (i * 8);
    }
    let scale_pow = 10u64.pow((scale.min(7)) as u32);
    let total_secs = ticks / scale_pow;
    let frac = ticks % scale_pow;
    let nanos = frac * 10u64.pow(9u32.saturating_sub(scale.min(7) as u32));
    let hours = (total_secs / 3600) as u32;
    let mins = ((total_secs % 3600) / 60) as u32;
    let secs = (total_secs % 60) as u32;
    NaiveTime::from_hms_nano_opt(hours, mins, secs, nanos as u32)
}

pub(super) fn decode_sql_time(bytes: &[u8], scale: u8) -> Value {
    match decode_sql_time_raw(bytes, scale) {
        Some(t) => Value::Time(t),
        None => Value::Null,
    }
}

pub(super) fn decode_sql_datetime2(bytes: &[u8], scale: u8) -> Value {
    let tlen = sql_time_byte_len(scale);
    if bytes.len() < tlen + 3 {
        return Value::Null;
    }
    match (
        decode_sql_date_raw(&bytes[tlen..tlen + 3]),
        decode_sql_time_raw(&bytes[..tlen], scale),
    ) {
        (Some(d), Some(t)) => Value::DateTime2(NaiveDateTime::new(d, t)),
        _ => Value::Null,
    }
}

pub(super) fn decode_sql_datetimeoffset(bytes: &[u8], scale: u8) -> Value {
    let tlen = sql_time_byte_len(scale);
    if bytes.len() < tlen + 5 {
        return Value::Null;
    }
    let (Some(d), Some(t)) = (
        decode_sql_date_raw(&bytes[tlen..tlen + 3]),
        decode_sql_time_raw(&bytes[..tlen], scale),
    ) else {
        return Value::Null;
    };
    let offset_mins = i16::from_le_bytes([bytes[tlen + 3], bytes[tlen + 4]]);
    let Some(local_dt) =
        NaiveDateTime::new(d, t).checked_add_signed(Duration::minutes(offset_mins as i64))
    else {
        return Value::Null;
    };
    let sign = if offset_mins >= 0 { '+' } else { '-' };
    let abs_mins = offset_mins.unsigned_abs();
    let off_h = abs_mins / 60;
    let off_m = abs_mins % 60;
    let formatted = format!(
        "{}{} {}{:02}:{:02}",
        local_dt.format("%Y-%m-%d %H:%M:%S"),
        super::tsql_export::format_frac_7(local_dt.nanosecond()),
        sign,
        off_h,
        off_m
    );
    Value::DateTimeOffset(formatted)
}

pub(super) fn decode_user_row(
    rec: &RawRecord<'_>,
    cols: &[SysColPar],
    pages: &MdfPageMap,
) -> StoredRow {
    let mut values = Vec::with_capacity(cols.len());
    let mut fixed_off: usize = 0;
    let mut bit_byte_off: Option<usize> = None;
    let mut bit_idx: u8 = 0;
    let mut var_idx: usize = 0;

    for (i, col) in cols.iter().enumerate() {
        let is_null = rec.is_null(i);
        if let Some(flen) = fixed_col_byte_len(col.xtype, col.length, col.prec, col.scale) {
            if col.xtype == 104 {
                // BIT column: packed 8 bits per byte
                let b_off = match bit_byte_off {
                    Some(off) if bit_idx < 8 => off,
                    _ => {
                        let off = fixed_off;
                        fixed_off += 1;
                        bit_byte_off = Some(off);
                        bit_idx = 0;
                        off
                    }
                };
                let val = if is_null {
                    Value::Null
                } else {
                    let b = rec.fixed_data.get(b_off).copied().unwrap_or(0);
                    Value::Bit(((b >> bit_idx) & 1) != 0)
                };
                bit_idx += 1;
                values.push(val);
            } else {
                let slice = rec.fixed_data.get(fixed_off..fixed_off + flen);
                fixed_off += flen;
                if is_null {
                    values.push(Value::Null);
                } else if let Some(s) = slice {
                    let v = match col.xtype {
                        48 => Value::TinyInt(s[0]),
                        52 => Value::SmallInt(i16::from_le_bytes([s[0], s[1]])),
                        56 => Value::Int(i32::from_le_bytes([s[0], s[1], s[2], s[3]])),
                        127 => Value::BigInt(i64::from_le_bytes([
                            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
                        ])),
                        59 => Value::Float(
                            (f32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f64).to_bits(),
                        ),
                        62 => Value::Float(u64::from_le_bytes([
                            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
                        ])),
                        60 => Value::Money(i64::from_le_bytes([
                            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
                        ]) as i128),
                        122 => {
                            Value::SmallMoney(i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as i64)
                        }
                        106 | 108 => decode_sql_decimal(s, col.scale),
                        58 => decode_sql_smalldatetime(s),
                        61 => decode_sql_datetime(s),
                        40 => decode_sql_date(s),
                        41 => decode_sql_time(s, col.scale),
                        42 => decode_sql_datetime2(s, col.scale),
                        43 => decode_sql_datetimeoffset(s, col.scale),
                        36 => {
                            let mut arr = [0u8; 16];
                            arr.copy_from_slice(&s[..16]);
                            Value::UniqueIdentifier(uuid::Uuid::from_bytes_le(arr))
                        }
                        175 => Value::Char(super::tsql_export::decode_cp1252(s)),
                        239 => Value::NChar(decode_utf16le(s)),
                        173 | 189 => Value::Binary(s.to_vec()),
                        _ => Value::Null,
                    };
                    values.push(v);
                } else {
                    values.push(Value::Null);
                }
            }
        } else {
            // Variable-length column (inline or complex LOB/ROW_OVERFLOW/legacy TEXT pointer)
            let vslot = rec.var_cols.get(var_idx).copied().unwrap_or(VarColSlice::Empty);
            var_idx += 1;
            if is_null {
                values.push(Value::Null);
            } else {
                let resolved_owned: Option<Vec<u8>> = match vslot {
                    VarColSlice::Complex(ptr) => {
                        if matches!(col.xtype, 34 | 35 | 99) && ptr.len() == 16 {
                            resolve_legacy_text_pointer(ptr, pages)
                                .or_else(|| resolve_complex_var_column(ptr, pages))
                        } else {
                            resolve_complex_var_column(ptr, pages)
                        }
                    }
                    _ => None,
                };
                let slice_opt: Option<&[u8]> = match vslot {
                    VarColSlice::Inline(s) => Some(s),
                    VarColSlice::Complex(_) => resolved_owned.as_deref(),
                    VarColSlice::Empty => None,
                };
                if let Some(s) = slice_opt {
                    let v = match col.xtype {
                        167 | 35 => Value::VarChar(super::tsql_export::decode_cp1252(s)),
                        231 | 99 => Value::NVarChar(decode_utf16le(s)),
                        165 | 34 => Value::VarBinary(s.to_vec()),
                        98 => super::sql_variant_codec::decode_sql_variant(s),
                        241 => {
                            if super::binxml::is_binxml(s) {
                                match super::binxml::decode_binxml(s) {
                                    Ok(xml) => Value::NVarChar(xml),
                                    Err(_) => Value::NVarChar(decode_utf16le(s)),
                                }
                            } else {
                                Value::NVarChar(decode_utf16le(s))
                            }
                        }
                        _ => Value::NVarChar(decode_utf16le(s)),
                    };
                    values.push(v);
                } else {
                    values.push(Value::Null);
                }
            }
        }
    }

    StoredRow {
        values,
        deleted: false,
    }
}

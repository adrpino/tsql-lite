use super::format_string_for_char_target;
use super::xml::{canonicalize_xml_fragment, xml_conversion_not_allowed};
use crate::error::DbError;
use crate::executor::value_helpers::pad_binary_right;
use crate::types::{DataType, Value};
use uuid::Uuid;

/// Windows-1252 (CP1252) mapping for byte range `0x80..=0x9F`, matching SQL Server's default
/// `SQL_Latin1_General_CP1_CI_AS` single-byte decoding of `BINARY`/`VARBINARY` -> `CHAR`/`VARCHAR`.
const CP1252_80_9F: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

fn decode_cp1252(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len());
    for &b in data {
        let ch = if (0x80..=0x9F).contains(&b) {
            CP1252_80_9F[(b - 0x80) as usize]
        } else {
            b as char
        };
        out.push(ch);
    }
    out
}

/// Decodes raw bytes as UTF-16LE into `NCHAR`/`NVARCHAR`, matching SQL Server:
/// pairs `(b[2k], b[2k+1])` with an odd trailing byte zero-extended `(b[last], 0x00)`.
fn decode_utf16le_sql(data: &[u8]) -> String {
    let units: Vec<u16> = data
        .chunks(2)
        .map(|chunk| {
            let lo = chunk[0];
            let hi = chunk.get(1).copied().unwrap_or(0);
            u16::from_le_bytes([lo, hi])
        })
        .collect();
    char::decode_utf16(units)
        .map(|r| r.unwrap_or('\u{FFFD}'))
        .collect()
}

pub(crate) fn coerce_binary_with_options(
    data: &[u8],
    ty: &DataType,
    target_temporal_scale: Option<u8>,
) -> Result<Value, DbError> {
    match ty {
        DataType::Bit => Ok(Value::Bit(rightmost_bytes::<1>(data)[0] != 0)),
        DataType::TinyInt => Ok(Value::TinyInt(rightmost_bytes::<1>(data)[0])),
        DataType::SmallInt => Ok(Value::SmallInt(i16::from_be_bytes(rightmost_bytes::<2>(
            data,
        )))),
        DataType::Int => Ok(Value::Int(i32::from_be_bytes(rightmost_bytes::<4>(data)))),
        DataType::BigInt => Ok(Value::BigInt(i64::from_be_bytes(rightmost_bytes::<8>(
            data,
        )))),
        DataType::Money => Ok(Value::Money(
            i64::from_be_bytes(rightmost_bytes::<8>(data)) as i128
        )),
        DataType::SmallMoney => Ok(Value::SmallMoney(
            i32::from_be_bytes(rightmost_bytes::<4>(data)) as i64,
        )),
        DataType::Float => Err(DbError::Custom {
            class: 16,
            number: 529,
            message: "Explicit conversion from data type varbinary to float is not allowed.".into(),
        }),
        DataType::Decimal { precision, scale } => decode_sql_decimal_binary(data, *precision, *scale),
        DataType::Binary { len } => {
            let padded = pad_binary_right(data, *len as usize);
            Ok(Value::Binary(padded))
        }
        DataType::VarBinary { max_len } => {
            let bytes = if *max_len > 0 && *max_len != u16::MAX && data.len() > *max_len as usize {
                data[..*max_len as usize].to_vec()
            } else {
                data.to_vec()
            };
            Ok(Value::VarBinary(bytes))
        }
        DataType::Char { .. } | DataType::VarChar { .. } => {
            format_string_for_char_target(decode_cp1252(data), ty, false, false)
        }
        DataType::NChar { .. } | DataType::NVarChar { .. } => {
            format_string_for_char_target(decode_utf16le_sql(data), ty, false, false)
        }
        DataType::SqlVariant => Ok(Value::SqlVariant(Box::new(Value::Binary(data.to_vec())))),
        DataType::Xml => {
            let text = if data.starts_with(&[0xFF, 0xFE]) && data.len().is_multiple_of(2) {
                let units: Vec<u16> = data[2..]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&c| u16::from_le_bytes(c))
                    .collect();
                String::from_utf16(&units)
                    .map_err(|_| DbError::Execution("invalid UTF-16 XML binary".into()))?
            } else {
                let bytes = data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(data);
                String::from_utf8(bytes.to_vec())
                    .map_err(|_| DbError::Execution("invalid UTF-8 XML binary".into()))?
            };
            let canonical = canonicalize_xml_fragment(&text)?;
            Ok(Value::VarChar(canonical))
        }
        DataType::UniqueIdentifier => {
            let padded = pad_binary_right(data, 16);
            let arr: [u8; 16] = padded[..16].try_into().map_err(|_| {
                DbError::Execution("cannot convert BINARY to UNIQUEIDENTIFIER".into())
            })?;
            let uuid = uuid::Uuid::from_bytes_le(arr);
            Ok(Value::UniqueIdentifier(uuid))
        }
        DataType::DateTime => decode_datetime_binary(data),
        DataType::SmallDateTime => decode_smalldatetime_binary(data),
        DataType::Time => decode_time_binary(data, target_temporal_scale.unwrap_or(7)),
        DataType::DateTime2 | DataType::DateTimeOffset | DataType::Date => Err(DbError::Execution(
            format!("cannot convert BINARY to {:?}", ty),
        )),
        _ => Err(DbError::Execution(format!(
            "cannot convert BINARY to {:?}",
            ty
        ))),
    }
}

fn decode_sql_decimal_binary(
    data: &[u8],
    target_precision: u8,
    target_scale: u8,
) -> Result<Value, DbError> {
    // SQL Server decimal binary layout: [precision (1..=38), scale (0..=precision), 0, sign (0|1), LE mantissa (4..=16 bytes)]
    if data.len() < 5 || data.len() > 20 {
        return Err(DbError::Custom {
            class: 16,
            number: 8114,
            message: "Error converting data type varbinary to numeric.".into(),
        });
    }
    let src_p = data[0];
    let src_s = data[1];
    let pad_byte = data[2];
    let sign_byte = data[3];
    if !(1..=38).contains(&src_p) || src_s > src_p || pad_byte != 0 || (sign_byte != 0 && sign_byte != 1) {
        return Err(DbError::Custom {
            class: 16,
            number: 8114,
            message: "Error converting data type varbinary to numeric.".into(),
        });
    }
    let mut mag_bytes = [0u8; 16];
    let mantissa_slice = &data[4..];
    mag_bytes[..mantissa_slice.len()].copy_from_slice(mantissa_slice);
    let mag = u128::from_le_bytes(mag_bytes);
    if mag > i128::MAX as u128 {
        return Err(DbError::Custom {
            class: 16,
            number: 8115,
            message: "Arithmetic overflow error converting varbinary to data type numeric.".into(),
        });
    }
    let signed = if sign_byte == 0 {
        -(mag as i128)
    } else {
        mag as i128
    };
    let rescaled = crate::executor::value_helpers::rescale_raw(signed, src_s, target_scale);
    if target_precision > 0 && target_precision < 38 {
        if let Some(limit) = 10i128.checked_pow(target_precision as u32) {
            if rescaled.unsigned_abs() >= limit as u128 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 8115,
                    message: "Arithmetic overflow error converting varbinary to data type numeric."
                        .into(),
                });
            }
        }
    }
    Ok(Value::Decimal(rescaled, target_scale))
}

fn decode_datetime_binary(data: &[u8]) -> Result<Value, DbError> {
    if data.len() > 8 {
        return Err(DbError::Custom {
            class: 16,
            number: 8115,
            message: "Arithmetic overflow error converting expression to data type datetime.".into(),
        });
    }
    let buf = rightmost_bytes::<8>(data);
    let days = i32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as i64;
    let ticks = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) as i64;
    // SQL Server DATETIME range: 1753-01-01 (-53690) ..= 9999-12-31 (2958463), ticks 0..25_920_000 (1/300s)
    if !(-53_690..=2_958_463).contains(&days) || !(0..25_920_000).contains(&ticks) {
        return Err(DbError::Custom {
            class: 16,
            number: 242,
            message: "The conversion of a binary data type to a datetime data type resulted in an out-of-range value.".into(),
        });
    }
    let epoch = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    // Convert 1/300s ticks to milliseconds matching SQL Server's 3.33ms rounding (0, 3, 7 ms).
    let millis = (ticks * 1000 + 150) / 300;
    let dt = epoch + chrono::Duration::days(days) + chrono::Duration::milliseconds(millis);
    Ok(Value::DateTime(dt))
}

fn decode_smalldatetime_binary(data: &[u8]) -> Result<Value, DbError> {
    if data.len() > 4 {
        return Err(DbError::Custom {
            class: 16,
            number: 8115,
            message: "Arithmetic overflow error converting expression to data type smalldatetime."
                .into(),
        });
    }
    let buf = rightmost_bytes::<4>(data);
    let days = u16::from_be_bytes([buf[0], buf[1]]) as i64;
    let mins = u16::from_be_bytes([buf[2], buf[3]]) as i64;
    if mins >= 1440 {
        return Err(DbError::Custom {
            class: 16,
            number: 242,
            message: "The conversion of a binary data type to a smalldatetime data type resulted in an out-of-range value.".into(),
        });
    }
    let epoch = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    let dt = epoch + chrono::Duration::days(days) + chrono::Duration::minutes(mins);
    Ok(Value::SmallDateTime(dt))
}

fn decode_time_binary(data: &[u8], target_scale: u8) -> Result<Value, DbError> {
    if data.len() < 4 {
        return Err(DbError::Execution(
            "Invalid binary representation for TIME".into(),
        ));
    }
    let src_scale = data[0];
    if src_scale > 7 {
        return Err(DbError::Execution(
            "Invalid scale byte in binary representation for TIME".into(),
        ));
    }
    let payload_len = match src_scale {
        0..=2 => 3usize,
        3..=4 => 4usize,
        _ => 5usize,
    };
    if data.len() != 1 + payload_len {
        return Err(DbError::Execution(
            "Invalid binary length for TIME".into(),
        ));
    }
    let mut ticks_bytes = [0u8; 8];
    ticks_bytes[..payload_len].copy_from_slice(&data[1..1 + payload_len]);
    let ticks = u64::from_le_bytes(ticks_bytes);
    let nanos_per_tick = 10u64.pow((9 - src_scale) as u32);
    let total_nanos = ticks.saturating_mul(nanos_per_tick);
    if total_nanos >= 86_400_000_000_000 {
        return Err(DbError::Execution(
            "Out-of-range TIME value in binary conversion".into(),
        ));
    }
    let rounded_nanos = round_nanos_to_scale(total_nanos, target_scale);
    let secs = (rounded_nanos / 1_000_000_000) as u32;
    let rem_nanos = (rounded_nanos % 1_000_000_000) as u32;
    let time = chrono::NaiveTime::from_num_seconds_from_midnight_opt(secs, rem_nanos)
        .ok_or_else(|| DbError::Execution("Out-of-range TIME value".into()))?;
    Ok(Value::Time(time))
}

pub(crate) fn round_nanos_to_scale(total_nanos: u64, scale: u8) -> u64 {
    let s = scale.min(7);
    let step = 10u64.pow((9 - s) as u32);
    let rounded = ((total_nanos + step / 2) / step) * step;
    rounded.min(86_400_000_000_000 - step)
}

/// Takes the rightmost `min(data.len(), N)` bytes of `data`, left-padded with `0x00`
/// to `N` bytes, matching SQL Server's big-endian binary-to-integer/money cast layout.
fn rightmost_bytes<const N: usize>(data: &[u8]) -> [u8; N] {
    let mut buf = [0u8; N];
    let take = data.len().min(N);
    buf[N - take..].copy_from_slice(&data[data.len() - take..]);
    buf
}

pub(crate) fn coerce_uuid_value(v: Uuid, ty: &DataType) -> Result<Value, DbError> {
    let s = v.to_string().to_ascii_uppercase();
    match ty {
        DataType::Char { len } => {
            if (*len as usize) < 36 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 8170,
                    message: "Insufficient result space to convert uniqueidentifier value to char."
                        .into(),
                });
            }
            format_string_for_char_target(s, ty, false, false)
        }
        DataType::VarChar { max_len } => {
            if *max_len > 0 && *max_len < u16::MAX && (*max_len as usize) < 36 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 8170,
                    message: "Insufficient result space to convert uniqueidentifier value to char."
                        .into(),
                });
            }
            Ok(Value::VarChar(s))
        }
        DataType::NChar { len } => {
            if (*len as usize) < 36 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 8115,
                    message:
                        "Arithmetic overflow error converting expression to data type nvarchar."
                            .into(),
                });
            }
            format_string_for_char_target(s, ty, false, false)
        }
        DataType::NVarChar { max_len } => {
            if *max_len > 0 && *max_len < u16::MAX && (*max_len as usize) < 36 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 8115,
                    message:
                        "Arithmetic overflow error converting expression to data type nvarchar."
                            .into(),
                });
            }
            Ok(Value::NVarChar(s))
        }
        DataType::Binary { len } => {
            let bytes = v.to_bytes_le();
            Ok(Value::Binary(pad_binary_right(&bytes, *len as usize)))
        }
        DataType::VarBinary { max_len } => {
            let bytes = v.to_bytes_le();
            let out = if *max_len > 0 && *max_len != u16::MAX && bytes.len() > *max_len as usize {
                bytes[..*max_len as usize].to_vec()
            } else {
                bytes.to_vec()
            };
            Ok(Value::VarBinary(out))
        }
        DataType::UniqueIdentifier => Ok(Value::UniqueIdentifier(v)),
        DataType::SqlVariant => Ok(Value::SqlVariant(Box::new(Value::UniqueIdentifier(v)))),
        DataType::Xml => Err(xml_conversion_not_allowed("uniqueidentifier")),
        _ => Err(DbError::Execution(format!(
            "cannot convert UNIQUEIDENTIFIER to {:?}",
            ty
        ))),
    }
}

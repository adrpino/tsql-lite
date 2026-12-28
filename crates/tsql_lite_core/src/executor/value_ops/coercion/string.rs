use super::datetime::{
    format_datetimeoffset_parts, parse_date_string, parse_datetimeoffset_string,
    round_datetime_to_scale, round_smalldatetime,
};
use super::numeric::{parse_decimal_string, parse_money_string};
use super::xml::canonicalize_xml_fragment;
use crate::error::DbError;
use crate::executor::value_helpers::{pad_binary_right, pad_right};
use crate::executor::value_ops::formatting::parse_datetime_string;
use crate::types::{parse_vector_literal, DataType, Value};
use uuid::Uuid;

pub(crate) fn coerce_string_with_options(
    v: &str,
    is_unicode: bool,
    ty: &DataType,
    dateformat: &str,
    target_temporal_scale: Option<u8>,
) -> Result<Value, DbError> {
    match ty {
        DataType::Bit => {
            let t = v.trim();
            if t.is_empty() || t.eq_ignore_ascii_case("FALSE") {
                Ok(Value::Bit(false))
            } else if t.eq_ignore_ascii_case("TRUE") {
                Ok(Value::Bit(true))
            } else if let Ok(n) = t.parse::<i64>() {
                Ok(Value::Bit(n != 0))
            } else {
                Err(DbError::conversion_failed("varchar", v, "bit"))
            }
        }
        DataType::TinyInt => {
            let t = v.trim();
            if t.is_empty() {
                Ok(Value::TinyInt(0))
            } else {
                t.parse::<u8>()
                    .map(Value::TinyInt)
                    .map_err(|_| DbError::conversion_failed("varchar", v, "tinyint"))
            }
        }
        DataType::SmallInt => {
            let t = v.trim();
            if t.is_empty() {
                Ok(Value::SmallInt(0))
            } else {
                t.parse::<i16>()
                    .map(Value::SmallInt)
                    .map_err(|_| DbError::conversion_failed("varchar", v, "smallint"))
            }
        }
        DataType::Int => {
            let t = v.trim();
            if t.is_empty() {
                Ok(Value::Int(0))
            } else {
                t.parse::<i32>()
                    .map(Value::Int)
                    .map_err(|_| DbError::conversion_failed("varchar", v, "int"))
            }
        }
        DataType::BigInt => {
            let t = v.trim();
            if t.is_empty() {
                Ok(Value::BigInt(0))
            } else {
                t.parse::<i64>()
                    .map(Value::BigInt)
                    .map_err(|_| DbError::conversion_failed("varchar", v, "bigint"))
            }
        }
        DataType::Float => {
            let t = v.trim();
            if t.is_empty() {
                Ok(Value::Float(0.0_f64.to_bits()))
            } else {
                t.parse::<f64>()
                    .map(|f| Value::Float(f.to_bits()))
                    .map_err(|_| DbError::conversion_failed("varchar", v, "float"))
            }
        }
        DataType::Decimal { scale, .. } => parse_decimal_string(v, *scale),
        DataType::Money => parse_money_string(v),
        DataType::SmallMoney => {
            let m = parse_money_string(v)?;
            match m {
                Value::Money(raw) => {
                    if raw < i32::MIN as i128 || raw > i32::MAX as i128 {
                        Err(DbError::Execution(
                            "Arithmetic overflow error converting to SMALLMONEY".into(),
                        ))
                    } else {
                        Ok(Value::SmallMoney(raw as i64))
                    }
                }
                other => Ok(other),
            }
        }
        DataType::Char { len } => {
            let padded = pad_right(v, *len as usize);
            Ok(Value::Char(padded))
        }
        DataType::VarChar { .. } => Ok(Value::VarChar(v.to_string())),
        DataType::NChar { len } => {
            let padded = pad_right(v, *len as usize);
            Ok(Value::NChar(padded))
        }
        DataType::NVarChar { .. } => Ok(Value::NVarChar(v.to_string())),
        DataType::Binary { len } => {
            let bytes = if is_unicode {
                v.encode_utf16().flat_map(u16::to_le_bytes).collect()
            } else if v.starts_with("0x") || v.starts_with("0X") {
                parse_hex_string(&v[2..])?
            } else {
                v.as_bytes().to_vec()
            };
            let padded = pad_binary_right(&bytes, *len as usize);
            Ok(Value::Binary(padded))
        }
        DataType::VarBinary { max_len } => {
            let mut bytes = if is_unicode {
                v.encode_utf16().flat_map(u16::to_le_bytes).collect()
            } else if v.starts_with("0x") || v.starts_with("0X") {
                parse_hex_string(&v[2..])?
            } else {
                v.as_bytes().to_vec()
            };
            if *max_len > 0 && *max_len != u16::MAX && bytes.len() > *max_len as usize {
                bytes.truncate(*max_len as usize);
            }
            Ok(Value::VarBinary(bytes))
        }
        DataType::Vector { dimensions } => {
            let bits = parse_vector_literal(v)?;
            if bits.len() != *dimensions as usize {
                return Err(DbError::Execution(format!(
                    "vector dimension mismatch: expected {}, got {}",
                    dimensions,
                    bits.len()
                )));
            }
            Ok(Value::Vector(bits))
        }
        DataType::Date => {
            let parsed = parse_date_string(v, dateformat)
                .or_else(|_| parse_datetime_string(v, dateformat).map(|dt| dt.date()));
            match parsed {
                Ok(d) => Ok(Value::Date(d)),
                Err(_) => Err(DbError::Execution(format!("invalid date: {}", v))),
            }
        }
        DataType::Time => {
            let t = v.trim();
            if t.is_empty() {
                return Ok(Value::Time(
                    chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
                ));
            }
            let parsed = chrono::NaiveTime::parse_from_str(t, "%H:%M:%S")
                .or_else(|_| chrono::NaiveTime::parse_from_str(t, "%H:%M:%S%.f"))
                .or_else(|_| {
                    parse_datetime_string(t, dateformat)
                        .map(|dt| dt.time())
                        .map_err(|_| ())
                })
                .or_else(|_| {
                    parse_date_string(t, dateformat)
                        .map(|_| chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap())
                });
            match parsed {
                Ok(tm) => Ok(Value::Time(tm)),
                Err(_) => Err(DbError::Execution(format!("invalid time: {}", v))),
            }
        }
        DataType::DateTime | DataType::DateTime2 | DataType::SmallDateTime => {
            let parsed = parse_datetime_string(v, dateformat);
            match parsed {
                Ok(dt) => Ok(match ty {
                    DataType::SmallDateTime => Value::SmallDateTime(round_smalldatetime(dt)),
                    DataType::DateTime2 => Value::DateTime2(match target_temporal_scale {
                        Some(s) => round_datetime_to_scale(dt, s),
                        None => dt,
                    }),
                    _ => Value::DateTime(super::datetime::round_datetime_3ms(dt)),
                }),
                Err(_) => Err(DbError::Execution(format!("invalid datetime: {}", v))),
            }
        }
        DataType::DateTimeOffset => {
            let (dt, offset_mins) = parse_datetimeoffset_string(v, dateformat)?;
            Ok(Value::DateTimeOffset(format_datetimeoffset_parts(
                dt,
                offset_mins,
                target_temporal_scale,
            )))
        }
        DataType::UniqueIdentifier => {
            let uuid = Uuid::parse_str(v).map_err(|_| DbError::Custom {
                class: 16,
                number: 8169,
                message: "Conversion failed when converting from a character string to uniqueidentifier.".into(),
            })?;
            Ok(Value::UniqueIdentifier(uuid))
        }
        DataType::SqlVariant => Ok(Value::SqlVariant(Box::new(Value::VarChar(v.to_string())))),
        DataType::Xml => {
            let canonical = canonicalize_xml_fragment(v)?;
            Ok(Value::VarChar(canonical))
        }
    }
}

pub fn parse_hex_string(s: &str) -> Result<Vec<u8>, DbError> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return Err(DbError::Execution(
            "hex string must have even number of digits".into(),
        ));
    }
    let mut bytes = Vec::with_capacity(s.len() / 2);
    let chars: Vec<char> = s.chars().collect();
    for i in (0..chars.len()).step_by(2) {
        let hi = hex_char_to_val(chars[i])
            .ok_or_else(|| DbError::Execution(format!("invalid hex digit '{}'", chars[i])))?;
        let lo = hex_char_to_val(chars[i + 1])
            .ok_or_else(|| DbError::Execution(format!("invalid hex digit '{}'", chars[i + 1])))?;
        bytes.push((hi << 4) | lo);
    }
    Ok(bytes)
}

pub(crate) fn hex_char_to_val(c: char) -> Option<u8> {
    match c {
        '0'..='9' => Some(c as u8 - b'0'),
        'a'..='f' => Some(c as u8 - b'a' + 10),
        'A'..='F' => Some(c as u8 - b'A' + 10),
        _ => None,
    }
}

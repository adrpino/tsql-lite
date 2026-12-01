use super::numeric::coerce_int;
use super::xml::{canonicalize_xml_fragment, xml_conversion_not_allowed};
use crate::error::DbError;
use crate::executor::value_helpers::pad_binary_right;
use crate::types::{DataType, Value};
use uuid::Uuid;

pub(crate) fn coerce_binary(data: &[u8], ty: &DataType) -> Result<Value, DbError> {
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
        DataType::Float | DataType::Decimal { .. } => {
            let i = parse_binary_to_i64(data)?;
            coerce_int(i, ty)
        }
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
            Ok(Value::VarChar(String::from_utf8_lossy(data).into_owned()))
        }
        DataType::NChar { .. } | DataType::NVarChar { .. } => {
            Ok(Value::NVarChar(String::from_utf8_lossy(data).into_owned()))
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
        DataType::DateTime
        | DataType::DateTime2
        | DataType::SmallDateTime
        | DataType::DateTimeOffset
        | DataType::Date
        | DataType::Time => Err(DbError::Execution(format!(
            "cannot convert BINARY to {:?}",
            ty
        ))),
        _ => Err(DbError::Execution(format!(
            "cannot convert BINARY to {:?}",
            ty
        ))),
    }
}

/// Takes the rightmost `min(data.len(), N)` bytes of `data`, left-padded with `0x00`
/// to `N` bytes, matching SQL Server's big-endian binary-to-integer/money cast layout.
fn rightmost_bytes<const N: usize>(data: &[u8]) -> [u8; N] {
    let mut buf = [0u8; N];
    let take = data.len().min(N);
    buf[N - take..].copy_from_slice(&data[data.len() - take..]);
    buf
}

pub(crate) fn parse_binary_to_i64(data: &[u8]) -> Result<i64, DbError> {
    Ok(i64::from_be_bytes(rightmost_bytes::<8>(data)))
}

pub(crate) fn coerce_uuid_value(v: Uuid, ty: &DataType) -> Result<Value, DbError> {
    match ty {
        DataType::Char { .. } | DataType::VarChar { .. } => {
            Ok(Value::VarChar(v.to_string().to_ascii_uppercase()))
        }
        DataType::NChar { .. } | DataType::NVarChar { .. } => {
            Ok(Value::NVarChar(v.to_string().to_ascii_uppercase()))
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

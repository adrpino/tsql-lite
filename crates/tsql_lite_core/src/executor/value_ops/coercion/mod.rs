use crate::error::DbError;
use crate::types::{DataType, Value};

use super::super::value_helpers::pad_right;
pub mod binary;
pub mod datetime;
pub mod numeric;
pub mod string;
pub mod xml;

use binary::*;
use datetime::*;
use numeric::*;
use string::*;
use xml::*;

#[derive(Debug, Clone, Copy, Default)]
pub struct CoercionOptions<'a> {
    pub dateformat: &'a str,
    pub target_temporal_scale: Option<u8>,
    pub source_temporal_scale: Option<u8>,
    pub source_decimal_precision: Option<u8>,
    pub source_is_xml: bool,
}

pub fn coerce_value_to_type(value: Value, ty: &DataType) -> Result<Value, DbError> {
    coerce_value_to_type_with_dateformat(value, ty, "mdy")
}

pub fn coerce_value_to_type_with_dateformat(
    value: Value,
    ty: &DataType,
    dateformat: &str,
) -> Result<Value, DbError> {
    coerce_value_to_type_with_options(
        value,
        ty,
        CoercionOptions {
            dateformat,
            ..Default::default()
        },
    )
}

pub(crate) fn format_string_for_char_target(
    s: String,
    ty: &DataType,
    right_align: bool,
    reject_overflow: bool,
) -> Result<Value, DbError> {
    let char_len = s.chars().count();
    match ty {
        DataType::Char { len } => {
            let target = *len as usize;
            if reject_overflow && target > 0 && char_len > target {
                return Err(DbError::Custom {
                    class: 16,
                    number: 8115,
                    message: "Arithmetic overflow error converting expression to data type char."
                        .into(),
                });
            }
            let out = if right_align && char_len < target {
                format!("{}{}", " ".repeat(target - char_len), s)
            } else {
                pad_right(&s, target)
            };
            Ok(Value::Char(out))
        }
        DataType::NChar { len } => {
            let target = *len as usize;
            if reject_overflow && target > 0 && char_len > target {
                return Err(DbError::Custom {
                    class: 16,
                    number: 8115,
                    message: "Arithmetic overflow error converting expression to data type nchar."
                        .into(),
                });
            }
            let out = if right_align && char_len < target {
                format!("{}{}", " ".repeat(target - char_len), s)
            } else {
                pad_right(&s, target)
            };
            Ok(Value::NChar(out))
        }
        DataType::VarChar { max_len } => {
            let limit = *max_len as usize;
            if reject_overflow && *max_len > 0 && *max_len < u16::MAX && char_len > limit {
                return Err(DbError::Custom {
                    class: 16,
                    number: 8115,
                    message:
                        "Arithmetic overflow error converting expression to data type varchar."
                            .into(),
                });
            }
            Ok(Value::VarChar(s))
        }
        DataType::NVarChar { max_len } => {
            let limit = *max_len as usize;
            if reject_overflow && *max_len > 0 && *max_len < u16::MAX && char_len > limit {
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
        _ => unreachable!("format_string_for_char_target only handles string targets"),
    }
}

fn coerce_xml_source(v: &str, ty: &DataType) -> Result<Value, DbError> {
    let char_len = v.chars().count();
    match ty {
        DataType::Xml => Ok(Value::VarChar(v.to_string())),
        DataType::Char { len } => {
            let target = *len as usize;
            if char_len > target {
                return Err(DbError::Custom {
                    class: 16,
                    number: 6354,
                    message: "Target string size is too small to represent the XML instance."
                        .into(),
                });
            }
            Ok(Value::Char(pad_right(v, target)))
        }
        DataType::NChar { len } => {
            let target = *len as usize;
            if char_len > target {
                return Err(DbError::Custom {
                    class: 16,
                    number: 6354,
                    message: "Target string size is too small to represent the XML instance."
                        .into(),
                });
            }
            Ok(Value::NChar(pad_right(v, target)))
        }
        DataType::VarChar { max_len } => {
            if *max_len > 0 && *max_len < u16::MAX && char_len > *max_len as usize {
                return Err(DbError::Custom {
                    class: 16,
                    number: 6354,
                    message: "Target string size is too small to represent the XML instance."
                        .into(),
                });
            }
            Ok(Value::VarChar(v.to_string()))
        }
        DataType::NVarChar { max_len } => {
            if *max_len > 0 && *max_len < u16::MAX && char_len > *max_len as usize {
                return Err(DbError::Custom {
                    class: 16,
                    number: 6354,
                    message: "Target string size is too small to represent the XML instance."
                        .into(),
                });
            }
            Ok(Value::NVarChar(v.to_string()))
        }
        DataType::Binary { len } => {
            let mut bytes = Vec::with_capacity(2 + v.len() * 2);
            bytes.extend_from_slice(&[0xFF, 0xFE]);
            for u in v.encode_utf16() {
                bytes.extend_from_slice(&u.to_le_bytes());
            }
            let target = *len as usize;
            if bytes.len() > target {
                return Err(DbError::Custom {
                    class: 16,
                    number: 6354,
                    message: "Target string size is too small to represent the XML instance."
                        .into(),
                });
            }
            bytes.resize(target, 0);
            Ok(Value::Binary(bytes))
        }
        DataType::VarBinary { max_len } => {
            let mut bytes = Vec::with_capacity(2 + v.len() * 2);
            bytes.extend_from_slice(&[0xFF, 0xFE]);
            for u in v.encode_utf16() {
                bytes.extend_from_slice(&u.to_le_bytes());
            }
            if *max_len > 0 && *max_len < u16::MAX && bytes.len() > *max_len as usize {
                return Err(DbError::Custom {
                    class: 16,
                    number: 6354,
                    message: "Target string size is too small to represent the XML instance."
                        .into(),
                });
            }
            Ok(Value::VarBinary(bytes))
        }
        DataType::SqlVariant => Err(DbError::Custom {
            class: 16,
            number: 529,
            message: "Explicit conversion from data type xml to sql_variant is not allowed.".into(),
        }),
        _ => Err(DbError::Custom {
            class: 16,
            number: 529,
            message: format!(
                "Explicit conversion from data type xml to {:?} is not allowed.",
                ty
            ),
        }),
    }
}

pub fn coerce_value_to_type_with_options(
    value: Value,
    ty: &DataType,
    opts: CoercionOptions<'_>,
) -> Result<Value, DbError> {
    let dateformat = if opts.dateformat.is_empty() {
        "mdy"
    } else {
        opts.dateformat
    };
    if matches!(ty, DataType::SqlVariant) {
        let nested = match &value {
            Value::SqlVariant(inner) => inner.as_ref(),
            other => other,
        };
        if matches!(nested, Value::Vector(_)) {
            return Err(DbError::Execution(
                "cannot convert VECTOR to SQL_VARIANT".into(),
            ));
        }
        return Ok(match value {
            Value::Null => Value::Null,
            Value::SqlVariant(inner) => Value::SqlVariant(inner),
            other => Value::SqlVariant(Box::new(other)),
        });
    }

    let value = match value {
        Value::SqlVariant(inner) => *inner,
        other => other,
    };

    if opts.source_is_xml {
        if let Value::VarChar(ref s)
        | Value::NVarChar(ref s)
        | Value::Char(ref s)
        | Value::NChar(ref s) = value
        {
            return coerce_xml_source(s, ty);
        }
    }

    match value {
        Value::Null => Ok(Value::Null),
        Value::Bit(v) => coerce_bit(v, ty),
        Value::TinyInt(v) => coerce_int_with_width(v as i64, 1, ty),
        Value::SmallInt(v) => coerce_int_with_width(v as i64, 2, ty),
        Value::Int(v) => coerce_int_with_width(v as i64, 4, ty),
        Value::BigInt(v) => coerce_int_with_width(v, 8, ty),
        Value::Float(v) => coerce_float(v, ty),
        Value::Decimal(raw, scale) => {
            coerce_decimal_with_precision(raw, scale, opts.source_decimal_precision, ty)
        }
        Value::Money(v) => coerce_money_with_width(v, 8, ty),
        Value::SmallMoney(v) => coerce_money_with_width(v as i128, 4, ty),
        Value::Char(v) | Value::VarChar(v) => {
            coerce_string_with_options(&v, false, ty, dateformat, opts.target_temporal_scale)
        }
        Value::NChar(v) | Value::NVarChar(v) => {
            coerce_string_with_options(&v, true, ty, dateformat, opts.target_temporal_scale)
        }
        Value::Binary(v) | Value::VarBinary(v) => {
            coerce_binary_with_options(&v, ty, opts.target_temporal_scale)
        }
        Value::Vector(bits) => coerce_vector(Value::Vector(bits), ty),
        Value::Date(v) => coerce_date_value_with_options(v, ty, opts.target_temporal_scale),
        Value::Time(v) => {
            coerce_time_value_with_options(v, ty, opts.source_temporal_scale, opts.target_temporal_scale)
        }
        Value::DateTime(v) => coerce_datetime_value_with_kind(
            v,
            DateTimeKind::DateTime,
            ty,
            opts.source_temporal_scale,
            opts.target_temporal_scale,
        ),
        Value::DateTime2(v) => coerce_datetime_value_with_kind(
            v,
            DateTimeKind::DateTime2,
            ty,
            opts.source_temporal_scale,
            opts.target_temporal_scale,
        ),
        Value::SmallDateTime(v) => coerce_datetime_value_with_kind(
            v,
            DateTimeKind::SmallDateTime,
            ty,
            opts.source_temporal_scale,
            opts.target_temporal_scale,
        ),
        Value::DateTimeOffset(v) => {
            coerce_datetimeoffset_value(&v, ty, dateformat, opts.source_temporal_scale, opts.target_temporal_scale)
        }
        Value::UniqueIdentifier(v) => coerce_uuid_value(v, ty),
        Value::SqlVariant(inner) => coerce_value_to_type_with_options(*inner, ty, opts),
    }
}

fn coerce_bit(v: bool, ty: &DataType) -> Result<Value, DbError> {
    let int_val: i64 = if v { 1 } else { 0 };
    match ty {
        DataType::Bit => Ok(Value::Bit(v)),
        DataType::TinyInt => Ok(Value::TinyInt(int_val as u8)),
        DataType::SmallInt => Ok(Value::SmallInt(int_val as i16)),
        DataType::Int => Ok(Value::Int(int_val as i32)),
        DataType::BigInt => Ok(Value::BigInt(int_val)),
        DataType::Float => Ok(Value::Float((int_val as f64).to_bits())),
        DataType::Decimal { scale, .. } => Ok(Value::Decimal(
            int_val as i128 * 10i128.pow(*scale as u32),
            *scale,
        )),
        DataType::Money => Ok(Value::Money(int_val as i128 * 10000)),
        DataType::SmallMoney => Ok(Value::SmallMoney(int_val * 10000)),
        DataType::Char { .. }
        | DataType::VarChar { .. }
        | DataType::NChar { .. }
        | DataType::NVarChar { .. } => {
            format_string_for_char_target(int_val.to_string(), ty, false, true)
        }
        DataType::Binary { .. } | DataType::VarBinary { .. } => {
            Ok(fit_numeric_be_bytes(&[u8::from(v)], ty))
        }
        DataType::DateTime | DataType::SmallDateTime => {
            let epoch = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap();
            let shifted = epoch + chrono::Duration::days(int_val);
            match ty {
                DataType::DateTime => Ok(Value::DateTime(shifted)),
                DataType::SmallDateTime => Ok(Value::SmallDateTime(shifted)),
                _ => unreachable!(),
            }
        }
        DataType::DateTime2 | DataType::DateTimeOffset | DataType::Date | DataType::Time => Err(
            DbError::Execution(format!("cannot convert bit to {:?}", ty)),
        ),
        DataType::UniqueIdentifier => Err(DbError::Execution(
            "cannot convert bit to UNIQUEIDENTIFIER".into(),
        )),
        DataType::Vector { .. } => Err(DbError::Execution(format!(
            "cannot convert bit to {:?}",
            ty
        ))),
        DataType::SqlVariant => Ok(Value::SqlVariant(Box::new(Value::Bit(v)))),
        DataType::Xml => Err(xml_conversion_not_allowed("bit")),
    }
}

fn coerce_vector(value: Value, ty: &DataType) -> Result<Value, DbError> {
    match (value, ty) {
        (Value::Vector(bits), DataType::Vector { dimensions }) => {
            if bits.len() != *dimensions as usize {
                Err(DbError::Execution(format!(
                    "vector dimension mismatch: expected {}, got {}",
                    dimensions,
                    bits.len()
                )))
            } else {
                Ok(Value::Vector(bits))
            }
        }
        (Value::Vector(bits), DataType::Char { len }) => Ok(Value::Char(pad_right(
            &crate::types::format_vector(&bits),
            *len as usize,
        ))),
        (Value::Vector(bits), DataType::VarChar { .. }) => {
            Ok(Value::VarChar(crate::types::format_vector(&bits)))
        }
        (Value::Vector(bits), DataType::NChar { len }) => Ok(Value::NChar(pad_right(
            &crate::types::format_vector(&bits),
            *len as usize,
        ))),
        (Value::Vector(bits), DataType::NVarChar { .. }) => {
            Ok(Value::NVarChar(crate::types::format_vector(&bits)))
        }
        (Value::Vector(_), DataType::SqlVariant) => Err(DbError::Execution(
            "cannot convert VECTOR to SQL_VARIANT".into(),
        )),
        (Value::Vector(_), DataType::Xml) => Err(xml_conversion_not_allowed("vector")),
        (Value::Vector(_), other) => Err(DbError::Execution(format!(
            "cannot convert VECTOR to {:?}",
            other
        ))),
        (other, _) => Err(DbError::Execution(format!(
            "cannot convert {:?} to VECTOR",
            other.data_type()
        ))),
    }
}

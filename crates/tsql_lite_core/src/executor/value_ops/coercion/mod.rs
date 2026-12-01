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

pub fn coerce_value_to_type(value: Value, ty: &DataType) -> Result<Value, DbError> {
    coerce_value_to_type_with_dateformat(value, ty, "mdy")
}

pub fn coerce_value_to_type_with_dateformat(
    value: Value,
    ty: &DataType,
    dateformat: &str,
) -> Result<Value, DbError> {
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

    match value {
        Value::Null => Ok(Value::Null),
        Value::Bit(v) => coerce_bit(v, ty),
        Value::TinyInt(v) => coerce_int_with_width(v as i64, 1, ty),
        Value::SmallInt(v) => coerce_int_with_width(v as i64, 2, ty),
        Value::Int(v) => coerce_int_with_width(v as i64, 4, ty),
        Value::BigInt(v) => coerce_int_with_width(v, 8, ty),
        Value::Float(v) => coerce_float(v, ty),
        Value::Decimal(raw, scale) => coerce_decimal(raw, scale, ty),
        Value::Money(v) => coerce_money_with_width(v, 8, ty),
        Value::SmallMoney(v) => coerce_money_with_width(v as i128, 4, ty),
        Value::Char(v) | Value::VarChar(v) | Value::NChar(v) | Value::NVarChar(v) => {
            coerce_string(&v, ty, dateformat)
        }
        Value::Binary(v) | Value::VarBinary(v) => coerce_binary(&v, ty),
        Value::Vector(bits) => coerce_vector(Value::Vector(bits), ty),
        Value::Date(v) => coerce_date_value(v, ty),
        Value::Time(v) => coerce_time_value(v, ty),
        Value::DateTime(v) => coerce_datetime_value(v, ty),
        Value::DateTime2(v) => coerce_datetime_value(v, ty),
        Value::SmallDateTime(v) => coerce_datetime_value(v, ty),
        Value::DateTimeOffset(v) => {
            if matches!(ty, DataType::Xml) {
                Err(xml_conversion_not_allowed("datetimeoffset"))
            } else {
                coerce_string(&v, ty, dateformat)
            }
        }
        Value::UniqueIdentifier(v) => coerce_uuid_value(v, ty),
        Value::SqlVariant(inner) => coerce_value_to_type_with_dateformat(*inner, ty, dateformat),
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
        DataType::Char { .. } | DataType::VarChar { .. } => Ok(Value::VarChar(int_val.to_string())),
        DataType::NChar { .. } | DataType::NVarChar { .. } => {
            Ok(Value::NVarChar(int_val.to_string()))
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

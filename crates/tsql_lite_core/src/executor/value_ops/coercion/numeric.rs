use super::xml::xml_conversion_not_allowed;
use crate::error::DbError;
use crate::executor::value_helpers::rescale_raw;
use crate::types::{DataType, Value};
use std::fmt::Debug;

/// Fits a fixed-width numeric big-endian byte slice into `BINARY(len)` (right-aligned,
/// left-zero-padded or rightmost `len` bytes) or `VARBINARY(max_len)` (native width, or
/// rightmost `max_len` bytes when narrower), matching SQL Server's binary layout.
pub(crate) fn fit_numeric_be_bytes(native_be: &[u8], ty: &DataType) -> Value {
    match ty {
        DataType::Binary { len } => {
            let target = *len as usize;
            let mut out = vec![0u8; target];
            let take = native_be.len().min(target);
            out[target - take..].copy_from_slice(&native_be[native_be.len() - take..]);
            Value::Binary(out)
        }
        DataType::VarBinary { max_len } => {
            let limit = if *max_len == 0 || *max_len == u16::MAX {
                native_be.len()
            } else {
                (*max_len as usize).min(native_be.len())
            };
            Value::VarBinary(native_be[native_be.len() - limit..].to_vec())
        }
        _ => unreachable!("fit_numeric_be_bytes only handles Binary/VarBinary"),
    }
}

pub(crate) fn coerce_int(v: i64, ty: &DataType) -> Result<Value, DbError> {
    coerce_int_with_width(v, 8, ty)
}

pub(crate) fn coerce_int_with_width(
    v: i64,
    src_width: usize,
    ty: &DataType,
) -> Result<Value, DbError> {
    match ty {
        DataType::Bit => Ok(Value::Bit(v != 0)),
        DataType::TinyInt => check_int_range::<u8>(v, "TINYINT").map(Value::TinyInt),
        DataType::SmallInt => check_int_range::<i16>(v, "SMALLINT").map(Value::SmallInt),
        DataType::Int => check_int_range::<i32>(v, "INT").map(Value::Int),
        DataType::BigInt => Ok(Value::BigInt(v)),
        DataType::Float => Ok(Value::Float((v as f64).to_bits())),
        DataType::Decimal { precision, scale } => {
            let factor = 10i128.checked_pow(*scale as u32).ok_or_else(|| {
                DbError::Execution("Arithmetic overflow error converting integer to DECIMAL".into())
            })?;
            let raw = (v as i128).checked_mul(factor).ok_or_else(|| {
                DbError::Execution("Arithmetic overflow error converting integer to DECIMAL".into())
            })?;
            if *precision > 0 && *precision < 38 {
                if let Some(limit) = 10i128.checked_pow(*precision as u32) {
                    if raw.unsigned_abs() >= limit as u128 {
                        return Err(DbError::Execution(format!(
                            "Arithmetic overflow error converting integer to data type numeric({}, {}).",
                            precision, scale
                        )));
                    }
                }
            }
            Ok(Value::Decimal(raw, *scale))
        }
        DataType::Money => {
            let raw = v.checked_mul(10_000).ok_or_else(|| {
                DbError::Execution(
                    "Arithmetic overflow error converting expression to data type money.".into(),
                )
            })?;
            Ok(Value::Money(raw as i128))
        }
        DataType::SmallMoney => {
            let raw = v.checked_mul(10_000).ok_or_else(|| {
                DbError::Execution(
                    "Arithmetic overflow error converting expression to data type smallmoney."
                        .into(),
                )
            })?;
            if raw < i32::MIN as i64 || raw > i32::MAX as i64 {
                return Err(DbError::Execution(
                    "Arithmetic overflow error converting expression to data type smallmoney."
                        .into(),
                ));
            }
            Ok(Value::SmallMoney(raw))
        }
        DataType::Char { .. } | DataType::VarChar { .. } => Ok(Value::VarChar(v.to_string())),
        DataType::NChar { .. } | DataType::NVarChar { .. } => Ok(Value::NVarChar(v.to_string())),
        DataType::Binary { .. } | DataType::VarBinary { .. } => {
            let full_be = v.to_be_bytes();
            let width = src_width.clamp(1, 8);
            Ok(fit_numeric_be_bytes(&full_be[8 - width..], ty))
        }
        DataType::DateTime | DataType::DateTime2 | DataType::SmallDateTime => {
            let epoch = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap();
            // Validate day bounds before adding to avoid chrono::TimeDelta panics:
            // SQL Server DATETIME: 1753-01-01 (-53690) ..= 9999-12-31 (2958463)
            // SQL Server SMALLDATETIME: 1900-01-01 (0) ..= 2079-06-06 (65535)
            let (min_days, max_days, label) = match ty {
                DataType::SmallDateTime => (0i64, 65_535i64, "smalldatetime"),
                _ => (-53_690i64, 2_958_463i64, "datetime"),
            };
            if v < min_days || v > max_days {
                return Err(DbError::Execution(format!(
                    "Arithmetic overflow error converting expression to data type {}.",
                    label
                )));
            }
            let delta = chrono::Duration::try_days(v).ok_or_else(|| {
                DbError::Execution(format!(
                    "Arithmetic overflow error converting expression to data type {}.",
                    label
                ))
            })?;
            let shifted = epoch.checked_add_signed(delta).ok_or_else(|| {
                DbError::Execution(format!(
                    "Arithmetic overflow error converting expression to data type {}.",
                    label
                ))
            })?;
            match ty {
                DataType::DateTime => Ok(Value::DateTime(shifted)),
                DataType::DateTime2 => Ok(Value::DateTime2(shifted)),
                DataType::SmallDateTime => Ok(Value::SmallDateTime(shifted)),
                _ => unreachable!(),
            }
        }
        DataType::Date => {
            let epoch = chrono::NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
            if !(-693_595..=2_958_463).contains(&v) {
                return Err(DbError::Execution(
                    "Arithmetic overflow error converting expression to data type date.".into(),
                ));
            }
            let delta = chrono::Duration::try_days(v).ok_or_else(|| {
                DbError::Execution(
                    "Arithmetic overflow error converting expression to data type date.".into(),
                )
            })?;
            let shifted = epoch.checked_add_signed(delta).ok_or_else(|| {
                DbError::Execution(
                    "Arithmetic overflow error converting expression to data type date.".into(),
                )
            })?;
            Ok(Value::Date(shifted))
        }
        DataType::DateTimeOffset | DataType::Time => Err(DbError::Execution(format!(
            "cannot convert integer to {:?}",
            ty
        ))),
        DataType::UniqueIdentifier => Err(DbError::Execution(
            "cannot convert integer to UNIQUEIDENTIFIER".into(),
        )),
        DataType::Vector { .. } => Err(DbError::Execution(format!(
            "cannot convert integer to {:?}",
            ty
        ))),
        DataType::SqlVariant => Ok(Value::SqlVariant(Box::new(Value::BigInt(v)))),
        DataType::Xml => Err(xml_conversion_not_allowed("int")),
    }
}

pub(crate) fn coerce_decimal(raw: i128, scale: u8, ty: &DataType) -> Result<Value, DbError> {
    match ty {
        DataType::Decimal { scale: ts, .. } => {
            if *ts == scale {
                Ok(Value::Decimal(raw, scale))
            } else {
                let converted = rescale_raw(raw, scale, *ts);
                Ok(Value::Decimal(converted, *ts))
            }
        }
        DataType::Bit => Ok(Value::Bit(raw != 0)),
        DataType::Float => {
            let divisor = 10f64.powi(scale as i32);
            Ok(Value::Float((raw as f64 / divisor).to_bits()))
        }
        DataType::TinyInt => {
            let v = if scale > 0 {
                raw / 10i128.pow(scale as u32)
            } else {
                raw
            };
            if !(0..=255).contains(&v) {
                Err(DbError::Execution(
                    "Arithmetic overflow error converting DECIMAL to TINYINT".into(),
                ))
            } else {
                Ok(Value::TinyInt(v as u8))
            }
        }
        DataType::SmallInt => {
            let v = if scale > 0 {
                raw / 10i128.pow(scale as u32)
            } else {
                raw
            };
            if v < i16::MIN as i128 || v > i16::MAX as i128 {
                Err(DbError::Execution(
                    "Arithmetic overflow error converting DECIMAL to SMALLINT".into(),
                ))
            } else {
                Ok(Value::SmallInt(v as i16))
            }
        }
        DataType::Int => {
            let v = if scale > 0 {
                raw / 10i128.pow(scale as u32)
            } else {
                raw
            };
            if v < i32::MIN as i128 || v > i32::MAX as i128 {
                Err(DbError::Execution(
                    "Arithmetic overflow error converting DECIMAL to INT".into(),
                ))
            } else {
                Ok(Value::Int(v as i32))
            }
        }
        DataType::BigInt => {
            let v = if scale > 0 {
                raw / 10i128.pow(scale as u32)
            } else {
                raw
            };
            if v < i64::MIN as i128 || v > i64::MAX as i128 {
                Err(DbError::Execution(
                    "Arithmetic overflow error converting DECIMAL to BIGINT".into(),
                ))
            } else {
                Ok(Value::BigInt(v as i64))
            }
        }
        DataType::Money => {
            let money_scale = 4u8;
            let converted = rescale_raw(raw, scale, money_scale);
            Ok(Value::Money(converted))
        }
        DataType::SmallMoney => {
            let money_scale = 4u8;
            let converted = rescale_raw(raw, scale, money_scale);
            if converted < i64::MIN as i128 || converted > i64::MAX as i128 {
                Err(DbError::Execution(
                    "Arithmetic overflow error converting DECIMAL to SMALLMONEY".into(),
                ))
            } else {
                Ok(Value::SmallMoney(converted as i64))
            }
        }
        DataType::Char { .. } | DataType::VarChar { .. } => {
            Ok(Value::VarChar(crate::types::format_decimal(raw, scale)))
        }
        DataType::NChar { .. } | DataType::NVarChar { .. } => {
            Ok(Value::NVarChar(crate::types::format_decimal(raw, scale)))
        }
        DataType::SqlVariant => Ok(Value::SqlVariant(Box::new(Value::Decimal(raw, scale)))),
        DataType::Xml => Err(xml_conversion_not_allowed("decimal")),
        _ => Err(DbError::Execution(format!(
            "cannot convert DECIMAL to {:?}",
            ty
        ))),
    }
}

pub(crate) fn coerce_float(bits: u64, ty: &DataType) -> Result<Value, DbError> {
    let f = f64::from_bits(bits);
    match ty {
        DataType::Float => Ok(Value::Float(bits)),
        DataType::Bit => Ok(Value::Bit(f != 0.0)),
        DataType::TinyInt => {
            if !(0.0..=255.0).contains(&f) {
                Err(DbError::Execution(
                    "Arithmetic overflow error converting FLOAT to TINYINT".into(),
                ))
            } else {
                Ok(Value::TinyInt(f as u8))
            }
        }
        DataType::SmallInt => {
            if f < i16::MIN as f64 || f > i16::MAX as f64 {
                Err(DbError::Execution(
                    "Arithmetic overflow error converting FLOAT to SMALLINT".into(),
                ))
            } else {
                Ok(Value::SmallInt(f as i16))
            }
        }
        DataType::Int => {
            if f < i32::MIN as f64 || f > i32::MAX as f64 {
                Err(DbError::Execution(
                    "Arithmetic overflow error converting FLOAT to INT".into(),
                ))
            } else {
                Ok(Value::Int(f as i32))
            }
        }
        DataType::BigInt => {
            if f < i64::MIN as f64 || f > i64::MAX as f64 {
                Err(DbError::Execution(
                    "Arithmetic overflow error converting FLOAT to BIGINT".into(),
                ))
            } else {
                Ok(Value::BigInt(f as i64))
            }
        }
        DataType::Decimal { scale, .. } => {
            let raw = (f * 10f64.powi(*scale as i32)).round() as i128;
            Ok(Value::Decimal(raw, *scale))
        }
        DataType::Money => {
            let raw = (f * 10000.0) as i128;
            Ok(Value::Money(raw))
        }
        DataType::SmallMoney => {
            let raw = (f * 10000.0) as i64;
            Ok(Value::SmallMoney(raw))
        }
        DataType::Char { .. } | DataType::VarChar { .. } => {
            Ok(Value::VarChar(crate::types::format_float(f)))
        }
        DataType::NChar { .. } | DataType::NVarChar { .. } => {
            Ok(Value::NVarChar(crate::types::format_float(f)))
        }
        DataType::Binary { .. } | DataType::VarBinary { .. } => {
            Ok(fit_numeric_be_bytes(&f.to_be_bytes(), ty))
        }
        DataType::SqlVariant => Ok(Value::SqlVariant(Box::new(Value::Float(bits)))),
        DataType::Xml => Err(xml_conversion_not_allowed("float")),
        _ => Err(DbError::Execution(format!(
            "cannot convert FLOAT to {:?}",
            ty
        ))),
    }
}

pub(crate) fn coerce_money_with_width(
    raw: i128,
    src_width: usize,
    ty: &DataType,
) -> Result<Value, DbError> {
    match ty {
        DataType::Money => Ok(Value::Money(raw)),
        DataType::SmallMoney => {
            if raw < i32::MIN as i128 || raw > i32::MAX as i128 {
                Err(DbError::Execution(
                    "Arithmetic overflow error converting MONEY to SMALLMONEY".into(),
                ))
            } else {
                Ok(Value::SmallMoney(raw as i64))
            }
        }
        DataType::Bit => Ok(Value::Bit(raw != 0)),
        DataType::TinyInt => {
            let v = rescale_raw(raw, 4, 0);
            if !(0..=255).contains(&v) {
                Err(DbError::Execution(
                    "Arithmetic overflow error converting MONEY to TINYINT".into(),
                ))
            } else {
                Ok(Value::TinyInt(v as u8))
            }
        }
        DataType::SmallInt => {
            let v = rescale_raw(raw, 4, 0);
            if v < i16::MIN as i128 || v > i16::MAX as i128 {
                Err(DbError::Execution(
                    "Arithmetic overflow error converting MONEY to SMALLINT".into(),
                ))
            } else {
                Ok(Value::SmallInt(v as i16))
            }
        }
        DataType::Int => {
            let v = rescale_raw(raw, 4, 0);
            if v < i32::MIN as i128 || v > i32::MAX as i128 {
                Err(DbError::Execution(
                    "Arithmetic overflow error converting MONEY to INT".into(),
                ))
            } else {
                Ok(Value::Int(v as i32))
            }
        }
        DataType::BigInt => {
            let v = rescale_raw(raw, 4, 0);
            if v < i64::MIN as i128 || v > i64::MAX as i128 {
                Err(DbError::Execution(
                    "Arithmetic overflow error converting MONEY to BIGINT".into(),
                ))
            } else {
                Ok(Value::BigInt(v as i64))
            }
        }
        DataType::Float => Ok(Value::Float((raw as f64 / 10000.0).to_bits())),
        DataType::Decimal { scale, .. } => {
            let money_scale = 4u8;
            let converted = rescale_raw(raw, money_scale, *scale);
            Ok(Value::Decimal(converted, *scale))
        }
        DataType::Char { .. } | DataType::VarChar { .. } => {
            Ok(Value::VarChar(crate::types::format_money_varchar(raw)))
        }
        DataType::NChar { .. } | DataType::NVarChar { .. } => {
            Ok(Value::NVarChar(crate::types::format_money_varchar(raw)))
        }
        DataType::Binary { .. } | DataType::VarBinary { .. } => {
            let full_be = (raw as i64).to_be_bytes();
            let width = src_width.clamp(4, 8);
            Ok(fit_numeric_be_bytes(&full_be[8 - width..], ty))
        }
        DataType::SqlVariant => Ok(Value::SqlVariant(Box::new(Value::Money(raw)))),
        DataType::Xml => Err(xml_conversion_not_allowed("money")),
        _ => Err(DbError::Execution(format!(
            "cannot convert MONEY to {:?}",
            ty
        ))),
    }
}

pub fn parse_decimal_string(s: &str, scale: u8) -> Result<Value, DbError> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(DbError::Execution(
            "cannot convert empty string to DECIMAL".into(),
        ));
    }
    let negative = trimmed.starts_with('-');
    let abs_str = if negative || trimmed.starts_with('+') {
        &trimmed[1..]
    } else {
        trimmed
    };

    let parts: Vec<&str> = abs_str.splitn(2, '.').collect();
    let whole_str = parts[0];
    let frac_str = parts.get(1).copied().unwrap_or("");

    if !frac_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(DbError::Execution(format!(
            "cannot convert '{}' to DECIMAL",
            s
        )));
    }

    let whole: i128 = if whole_str.is_empty() && !frac_str.is_empty() {
        0
    } else {
        whole_str
            .parse()
            .map_err(|_| DbError::Execution(format!("cannot convert '{}' to DECIMAL", s)))?
    };

    let scale_usize = scale as usize;
    let mut frac: i128 = 0;
    let mut round_up = false;
    if !frac_str.is_empty() {
        if frac_str.len() > scale_usize {
            if frac_str.as_bytes()[scale_usize] >= b'5' {
                round_up = true;
            }
            if scale_usize > 0 {
                frac = frac_str[..scale_usize].parse().map_err(|_| {
                    DbError::Execution(format!("cannot convert '{}' to DECIMAL", s))
                })?;
            }
        } else if scale_usize > 0 {
            frac = frac_str
                .parse()
                .map_err(|_| DbError::Execution(format!("cannot convert '{}' to DECIMAL", s)))?;
            if frac_str.len() < scale_usize {
                frac *= 10i128.pow((scale_usize - frac_str.len()) as u32);
            }
        }
    }

    let mut raw = whole
        .checked_mul(10i128.pow(scale as u32))
        .and_then(|w| w.checked_add(frac))
        .ok_or_else(|| {
            DbError::Execution(format!("Arithmetic overflow converting '{}' to DECIMAL", s))
        })?;
    if round_up {
        raw = raw.checked_add(1).ok_or_else(|| {
            DbError::Execution(format!("Arithmetic overflow converting '{}' to DECIMAL", s))
        })?;
    }
    let raw = if negative { -raw } else { raw };
    Ok(Value::Decimal(raw, scale))
}

pub fn parse_numeric_literal(s: &str) -> Result<Value, DbError> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(DbError::Execution("invalid numeric literal ''".into()));
    }

    if trimmed.contains('e') || trimmed.contains('E') {
        let f = trimmed
            .parse::<f64>()
            .map_err(|_| DbError::Execution(format!("invalid float literal '{}'", s)))?;
        return Ok(Value::Float(f.to_bits()));
    }

    if let Some(dot_idx) = trimmed.find('.') {
        let scale = (trimmed.len() - dot_idx - 1) as u8;
        return parse_decimal_string(trimmed, scale);
    }

    let f = trimmed
        .parse::<f64>()
        .map_err(|_| DbError::Execution(format!("invalid float literal '{}'", s)))?;
    Ok(Value::Float(f.to_bits()))
}

pub fn parse_money_string(s: &str) -> Result<Value, DbError> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(Value::Money(0));
    }
    let scale = 4u8;
    // Allow optional currency sign before or after leading +/- sign (e.g. '-$25.50', '$-25.50', '$1,234.56')
    let mut rest = trimmed.trim_start_matches('$').trim_start();
    let negative = rest.starts_with('-');
    if negative || rest.starts_with('+') {
        rest = rest[1..].trim_start();
    }
    rest = rest.trim_start_matches('$').trim_start();
    let cleaned = rest.replace(',', "");
    if cleaned.is_empty() {
        return Err(DbError::Execution(format!(
            "cannot convert '{}' to MONEY",
            s
        )));
    }

    let parts: Vec<&str> = cleaned.splitn(2, '.').collect();
    let whole_str = parts[0];
    let frac_str = parts.get(1).copied().unwrap_or("");

    let whole: i128 = if whole_str.is_empty() && !frac_str.is_empty() {
        0
    } else {
        whole_str
            .parse()
            .map_err(|_| DbError::Execution(format!("cannot convert '{}' to MONEY", s)))?
    };

    let mut frac: i128 = 0;
    if !frac_str.is_empty() {
        let truncated = if frac_str.len() > scale as usize {
            &frac_str[..scale as usize]
        } else {
            frac_str
        };
        frac = truncated
            .parse()
            .map_err(|_| DbError::Execution(format!("cannot convert '{}' to MONEY", s)))?;
        if frac_str.len() < scale as usize {
            frac *= 10i128.pow((scale as usize - frac_str.len()) as u32);
        }
    }

    let raw = whole * 10i128.pow(scale as u32) + frac;
    let raw = if negative { -raw } else { raw };
    Ok(Value::Money(raw))
}

pub(crate) fn check_int_range<T: TryFrom<i64>>(v: i64, type_name: &str) -> Result<T, DbError>
where
    T::Error: Debug,
{
    T::try_from(v).map_err(|_| {
        DbError::Execution(format!(
            "Arithmetic overflow error converting value {} to {}",
            v, type_name
        ))
    })
}

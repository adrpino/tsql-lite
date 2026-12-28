use super::datetime::round_smalldatetime;
use super::format_string_for_char_target;
use super::xml::xml_conversion_not_allowed;
use crate::error::DbError;
use crate::executor::value_helpers::{pad_binary_right, rescale_raw};
use crate::types::{DataType, Value};
use std::fmt::Debug;

/// Converts fractional days since `1900-01-01 00:00:00` to `DATETIME` or `SMALLDATETIME`.
pub(crate) fn fractional_days_to_datetime(days: f64, is_smalldatetime: bool) -> Result<Value, DbError> {
    if !days.is_finite() {
        return Err(DbError::Custom {
            class: 16,
            number: 8115,
            message: "Arithmetic overflow error converting expression to data type datetime.".into(),
        });
    }
    let epoch = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    if is_smalldatetime {
        let total_mins = (days * 1440.0).round();
        if !(0.0..=(65_535.0 * 1440.0 + 1439.0)).contains(&total_mins) {
            return Err(DbError::Custom {
                class: 16,
                number: 296,
                message: "The conversion of a numeric data type to a smalldatetime data type resulted in an out-of-range value.".into(),
            });
        }
        let dt = epoch + chrono::Duration::minutes(total_mins as i64);
        return Ok(Value::SmallDateTime(dt));
    }
    // DATETIME: 1753-01-01 (-53690) ..= 9999-12-31 23:59:59.997 (2958463 + 25919999/25920000)
    if !(-53_690.0..2_958_464.0).contains(&days) {
        return Err(DbError::Custom {
            class: 16,
            number: 8115,
            message: "Arithmetic overflow error converting expression to data type datetime.".into(),
        });
    }
    let whole_days = days.floor() as i64;
    let frac_day = days - (whole_days as f64);
    let mut ticks = (frac_day * 25_920_000.0).round() as i64;
    let mut adj_days = whole_days;
    if ticks >= 25_920_000 {
        ticks -= 25_920_000;
        adj_days += 1;
    }
    if !(-53_690..=2_958_463).contains(&adj_days) {
        return Err(DbError::Custom {
            class: 16,
            number: 8115,
            message: "Arithmetic overflow error converting expression to data type datetime.".into(),
        });
    }
    let millis = (ticks * 1000 + 150) / 300;
    let dt = epoch + chrono::Duration::days(adj_days) + chrono::Duration::milliseconds(millis);
    Ok(Value::DateTime(dt))
}

fn encode_decimal_binary(raw: i128, precision: u8, scale: u8, ty: &DataType) -> Value {
    let sign_byte = u8::from(raw >= 0);
    let mag = raw.unsigned_abs();
    let mantissa_len = if mag <= u32::MAX as u128 {
        4usize
    } else if mag <= u64::MAX as u128 {
        8usize
    } else if mag < (1u128 << 96) {
        12usize
    } else {
        16usize
    };
    let mag_le = mag.to_le_bytes();
    let mut bytes = Vec::with_capacity(4 + mantissa_len);
    bytes.push(precision);
    bytes.push(scale);
    bytes.push(0);
    bytes.push(sign_byte);
    bytes.extend_from_slice(&mag_le[..mantissa_len]);
    match ty {
        DataType::Binary { len } => Value::Binary(pad_binary_right(&bytes, *len as usize)),
        DataType::VarBinary { max_len } => {
            if *max_len > 0 && *max_len != u16::MAX && bytes.len() > *max_len as usize {
                bytes.truncate(*max_len as usize);
            }
            Value::VarBinary(bytes)
        }
        _ => unreachable!(),
    }
}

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

pub(crate) fn coerce_int_with_width(
    v: i64,
    src_width: usize,
    ty: &DataType,
) -> Result<Value, DbError> {
    match ty {
        DataType::Bit => Ok(Value::Bit(v != 0)),
        DataType::TinyInt => check_int_range_with_width::<u8>(v, src_width, "tinyint").map(Value::TinyInt),
        DataType::SmallInt => check_int_range_with_width::<i16>(v, src_width, "smallint").map(Value::SmallInt),
        DataType::Int => check_int_range_with_width::<i32>(v, src_width, "int").map(Value::Int),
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
        DataType::Char { len } if src_width <= 4 => {
            let s = v.to_string();
            let target = *len as usize;
            if target > 0 && s.len() > target {
                Ok(Value::Char(super::pad_right("*", target)))
            } else {
                format_string_for_char_target(s, ty, false, true)
            }
        }
        DataType::VarChar { max_len } if src_width <= 4 => {
            let s = v.to_string();
            let limit = *max_len as usize;
            if *max_len > 0 && *max_len < u16::MAX && s.len() > limit {
                Ok(Value::VarChar("*".to_string()))
            } else {
                format_string_for_char_target(s, ty, false, true)
            }
        }
        DataType::Char { .. }
        | DataType::VarChar { .. }
        | DataType::NChar { .. }
        | DataType::NVarChar { .. } => {
            format_string_for_char_target(v.to_string(), ty, false, true)
        }
        DataType::Binary { .. } | DataType::VarBinary { .. } => {
            let full_be = v.to_be_bytes();
            let width = src_width.clamp(1, 8);
            Ok(fit_numeric_be_bytes(&full_be[8 - width..], ty))
        }
        DataType::DateTime | DataType::SmallDateTime => {
            let epoch = chrono::NaiveDate::from_ymd_opt(1900, 1, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap();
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
                DataType::SmallDateTime => Ok(Value::SmallDateTime(round_smalldatetime(shifted))),
                _ => unreachable!(),
            }
        }
        DataType::Date | DataType::DateTime2 | DataType::DateTimeOffset | DataType::Time => {
            Err(DbError::Custom {
                class: 16,
                number: 529,
                message: format!(
                    "Explicit conversion from data type int to {:?} is not allowed.",
                    ty
                ),
            })
        }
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

pub(crate) fn coerce_decimal_with_precision(
    raw: i128,
    scale: u8,
    src_precision: Option<u8>,
    ty: &DataType,
) -> Result<Value, DbError> {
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
        DataType::Char { .. }
        | DataType::VarChar { .. }
        | DataType::NChar { .. }
        | DataType::NVarChar { .. } => {
            format_string_for_char_target(crate::types::format_decimal(raw, scale), ty, false, true)
        }
        DataType::Binary { .. } | DataType::VarBinary { .. } => {
            let prec = src_precision.unwrap_or_else(|| {
                let digits = raw.unsigned_abs().to_string().len() as u8;
                digits.max(scale + 1).max(18)
            });
            Ok(encode_decimal_binary(raw, prec, scale, ty))
        }
        DataType::DateTime => {
            let days = raw as f64 / 10f64.powi(scale as i32);
            fractional_days_to_datetime(days, false)
        }
        DataType::SmallDateTime => {
            let days = raw as f64 / 10f64.powi(scale as i32);
            fractional_days_to_datetime(days, true)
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
        DataType::Char { len } => {
            let formatted = crate::types::format_float(f);
            let target = *len as usize;
            if target > 0 && formatted.chars().count() > target {
                Err(DbError::Custom {
                    class: 16,
                    number: 232,
                    message: format!("Arithmetic overflow error for type varchar, value = {f:.6}."),
                })
            } else {
                format_string_for_char_target(formatted, ty, false, true)
            }
        }
        DataType::VarChar { max_len } => {
            let formatted = crate::types::format_float(f);
            let limit = *max_len as usize;
            if *max_len > 0 && *max_len < u16::MAX && formatted.chars().count() > limit {
                Err(DbError::Custom {
                    class: 16,
                    number: 232,
                    message: format!("Arithmetic overflow error for type varchar, value = {f:.6}."),
                })
            } else {
                format_string_for_char_target(formatted, ty, false, true)
            }
        }
        DataType::NChar { .. } | DataType::NVarChar { .. } => {
            format_string_for_char_target(crate::types::format_float(f), ty, false, true)
        }
        DataType::Binary { .. } | DataType::VarBinary { .. } => {
            Ok(fit_numeric_be_bytes(&f.to_be_bytes(), ty))
        }
        DataType::DateTime => fractional_days_to_datetime(f, false),
        DataType::SmallDateTime => fractional_days_to_datetime(f, true),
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
        DataType::Char { .. }
        | DataType::VarChar { .. }
        | DataType::NChar { .. }
        | DataType::NVarChar { .. } => {
            // SQL Server right-aligns MONEY/SMALLMONEY into fixed-width CHAR(N)/NCHAR(N),
            // and raises Msg 234 (money) / Msg 292 (smallmoney) when target length is too small.
            let formatted = crate::types::format_money_varchar(raw);
            let overflows = match ty {
                DataType::Char { len } | DataType::NChar { len } => {
                    *len > 0 && formatted.chars().count() > *len as usize
                }
                DataType::VarChar { max_len } | DataType::NVarChar { max_len } => {
                    *max_len > 0 && *max_len < u16::MAX && formatted.chars().count() > *max_len as usize
                }
                _ => false,
            };
            if overflows {
                let (num, src_name) = if src_width <= 4 {
                    (292, "smallmoney")
                } else {
                    (234, "money")
                };
                let dst_name = match ty {
                    DataType::Char { .. } => "char",
                    DataType::VarChar { .. } => "varchar",
                    DataType::NChar { .. } => "nchar",
                    DataType::NVarChar { .. } => "nvarchar",
                    _ => "varchar",
                };
                Err(DbError::Custom {
                    class: 16,
                    number: num,
                    message: format!(
                        "There is insufficient result space to convert a {src_name} value to {dst_name}."
                    ),
                })
            } else {
                format_string_for_char_target(formatted, ty, true, true)
            }
        }
        DataType::Binary { .. } | DataType::VarBinary { .. } => {
            let full_be = (raw as i64).to_be_bytes();
            let width = src_width.clamp(4, 8);
            Ok(fit_numeric_be_bytes(&full_be[8 - width..], ty))
        }
        DataType::DateTime => fractional_days_to_datetime(raw as f64 / 10_000.0, false),
        DataType::SmallDateTime => fractional_days_to_datetime(raw as f64 / 10_000.0, true),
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

    let abs_digits = trimmed
        .strip_prefix('+')
        .or_else(|| trimmed.strip_prefix('-'))
        .unwrap_or(trimmed);
    if !abs_digits.is_empty()
        && abs_digits.len() <= 38
        && abs_digits.bytes().all(|b| b.is_ascii_digit())
    {
        return parse_decimal_string(trimmed, 0);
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

fn check_int_range_with_width<T: TryFrom<i64>>(
    v: i64,
    src_width: usize,
    type_name: &str,
) -> Result<T, DbError>
where
    T::Error: Debug,
{
    T::try_from(v).map_err(|_| {
        if src_width > 4 {
            DbError::Custom {
                class: 16,
                number: 8115,
                message: format!(
                    "Arithmetic overflow error converting expression to data type {}.",
                    type_name
                ),
            }
        } else {
            DbError::Execution(format!(
                "Arithmetic overflow error converting value {} to {}",
                v,
                type_name.to_ascii_uppercase()
            ))
        }
    })
}

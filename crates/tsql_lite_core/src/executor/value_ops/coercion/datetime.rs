use super::binary::round_nanos_to_scale;
use super::format_string_for_char_target;
use super::numeric::fit_numeric_be_bytes;
use super::string::coerce_string_with_options;
use super::xml::xml_conversion_not_allowed;
use crate::error::DbError;
use crate::executor::value_helpers::pad_binary_right;
use crate::types::{DataType, Value};
use chrono::{NaiveDate, NaiveDateTime, NaiveTime, Timelike};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DateTimeKind {
    DateTime,
    SmallDateTime,
    DateTime2,
}

/// Rounds a `NaiveDateTime` to SQL Server `DATETIME`'s 1/300-second tick grid
/// (`0, 3, 7, ..., 997 ms`; `.999` rounds up to the next second/day `00:00:00`).
pub(crate) fn round_datetime_3ms(dt: NaiveDateTime) -> NaiveDateTime {
    let ms = (dt.nanosecond() / 1_000_000) as i64;
    if ms == 0 && dt.nanosecond() == 0 {
        return dt;
    }
    let ticks = (ms * 300 + 500) / 1000;
    let rounded_ms = (ticks * 1000 + 150) / 300;
    let base = dt.with_nanosecond(0).unwrap_or(dt);
    base + chrono::Duration::milliseconds(rounded_ms)
}

/// Rounds a `NaiveDateTime` to minute precision per SQL Server `SMALLDATETIME` rules:
/// seconds `>= 30` (or `29.998s`) round up to the next minute; seconds `< 30` truncate.
pub(crate) fn round_smalldatetime(dt: NaiveDateTime) -> NaiveDateTime {
    let sec = dt.second();
    let base = dt
        .with_second(0)
        .and_then(|d| d.with_nanosecond(0))
        .unwrap_or(dt);
    if sec >= 30 {
        base + chrono::Duration::minutes(1)
    } else {
        base
    }
}

pub(crate) fn round_datetime_to_scale(dt: NaiveDateTime, scale: u8) -> NaiveDateTime {
    let s = scale.min(7);
    let nanos = dt.nanosecond() as u64;
    if nanos == 0 {
        return dt;
    }
    let step = 10u64.pow((9 - s) as u32);
    let rounded = ((nanos + step / 2) / step) * step;
    if rounded >= 1_000_000_000 {
        dt.with_nanosecond(0).unwrap_or(dt) + chrono::Duration::seconds(1)
    } else {
        dt.with_nanosecond(rounded as u32).unwrap_or(dt)
    }
}

pub(crate) fn format_datetimeoffset_parts(
    dt: NaiveDateTime,
    offset_mins: i32,
    scale: Option<u8>,
) -> String {
    let dt = match scale {
        Some(s) => round_datetime_to_scale(dt, s),
        None => dt,
    };
    let sign = if offset_mins < 0 { '-' } else { '+' };
    let abs_m = offset_mins.unsigned_abs();
    let off_h = abs_m / 60;
    let off_m = abs_m % 60;
    let base = dt.format("%Y-%m-%d %H:%M:%S").to_string();
    let nanos = dt.nanosecond();
    let frac = match scale {
        Some(0) => String::new(),
        Some(s) => {
            let s_clamped = s.min(7) as usize;
            let digits = format!("{:09}", nanos);
            format!(".{}", &digits[..s_clamped])
        }
        None => {
            if nanos == 0 {
                String::new()
            } else {
                let digits = format!("{:09}", nanos);
                let trimmed = digits.trim_end_matches('0');
                format!(".{}", trimmed)
            }
        }
    };
    format!("{}{} {}{:02}:{:02}", base, frac, sign, off_h, off_m)
}

fn infer_scale_from_nanos(nanos: u32, explicit: Option<u8>) -> u8 {
    if let Some(s) = explicit {
        return s.min(7);
    }
    if nanos == 0 {
        0
    } else if nanos.is_multiple_of(1_000_000) {
        3
    } else if nanos.is_multiple_of(1_000) {
        6
    } else {
        7
    }
}

fn encode_date_le3(d: NaiveDate) -> [u8; 3] {
    let origin = NaiveDate::from_ymd_opt(1, 1, 1).unwrap();
    let days = (d - origin).num_days().max(0) as u32;
    let le = days.to_le_bytes();
    [le[0], le[1], le[2]]
}

fn encode_time_payload(t: NaiveTime, scale: u8) -> Vec<u8> {
    let s = scale.min(7);
    let total_nanos = (t.num_seconds_from_midnight() as u64) * 1_000_000_000 + (t.nanosecond() as u64);
    let rounded = round_nanos_to_scale(total_nanos, s);
    let divisor = 10u64.pow((9 - s) as u32);
    let ticks = rounded / divisor;
    let payload_len = match s {
        0..=2 => 3usize,
        3..=4 => 4usize,
        _ => 5usize,
    };
    let le = ticks.to_le_bytes();
    le[..payload_len].to_vec()
}

fn fit_temporal_fixed_bytes(bytes: Vec<u8>, ty: &DataType) -> Result<Value, DbError> {
    match ty {
        DataType::Binary { len } => {
            let target = *len as usize;
            if target < bytes.len() {
                return Err(DbError::Custom {
                    class: 16,
                    number: 8152,
                    message: "String or binary data would be truncated.".into(),
                });
            }
            Ok(Value::Binary(pad_binary_right(&bytes, target)))
        }
        DataType::VarBinary { max_len } => {
            if *max_len > 0 && *max_len != u16::MAX && (*max_len as usize) < bytes.len() {
                return Err(DbError::Custom {
                    class: 16,
                    number: 8152,
                    message: "String or binary data would be truncated.".into(),
                });
            }
            Ok(Value::VarBinary(bytes))
        }
        _ => unreachable!(),
    }
}

fn datetime_serial_days(v: NaiveDateTime, kind: DateTimeKind) -> f64 {
    let epoch = NaiveDate::from_ymd_opt(1900, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    let v_adj = match kind {
        DateTimeKind::SmallDateTime => round_smalldatetime(v),
        _ => v,
    };
    let whole_days = (v_adj.date() - epoch.date()).num_days() as f64;
    let secs = v_adj.time().num_seconds_from_midnight() as f64;
    let millis = (v_adj.time().nanosecond() / 1_000_000) as f64;
    whole_days + (secs * 1000.0 + millis) / 86_400_000.0
}

pub(crate) fn coerce_date_value_with_options(
    v: NaiveDate,
    ty: &DataType,
    target_temporal_scale: Option<u8>,
) -> Result<Value, DbError> {
    match ty {
        DataType::Char { .. }
        | DataType::VarChar { .. }
        | DataType::NChar { .. }
        | DataType::NVarChar { .. } => {
            format_string_for_char_target(v.format("%Y-%m-%d").to_string(), ty, false, false)
        }
        DataType::Date => Ok(Value::Date(v)),
        DataType::DateTime => {
            let dt = v.and_hms_opt(0, 0, 0).unwrap();
            Ok(Value::DateTime(dt))
        }
        DataType::DateTime2 => {
            let dt = v.and_hms_opt(0, 0, 0).unwrap();
            Ok(Value::DateTime2(dt))
        }
        DataType::SmallDateTime => {
            let dt = v.and_hms_opt(0, 0, 0).unwrap();
            Ok(Value::SmallDateTime(dt))
        }
        DataType::DateTimeOffset => {
            let dt = v.and_hms_opt(0, 0, 0).unwrap();
            Ok(Value::DateTimeOffset(format_datetimeoffset_parts(
                dt,
                0,
                target_temporal_scale,
            )))
        }
        DataType::Binary { .. } | DataType::VarBinary { .. } => {
            let bytes = encode_date_le3(v).to_vec();
            fit_temporal_fixed_bytes(bytes, ty)
        }
        DataType::SqlVariant => Ok(Value::SqlVariant(Box::new(Value::Date(v)))),
        DataType::Xml => Err(xml_conversion_not_allowed("date")),
        _ => Err(DbError::Execution(format!(
            "cannot convert DATE value to {:?}",
            ty
        ))),
    }
}

pub(crate) fn coerce_time_value_with_options(
    v: NaiveTime,
    ty: &DataType,
    source_temporal_scale: Option<u8>,
    target_temporal_scale: Option<u8>,
) -> Result<Value, DbError> {
    match ty {
        DataType::Char { .. }
        | DataType::VarChar { .. }
        | DataType::NChar { .. }
        | DataType::NVarChar { .. } => {
            format_string_for_char_target(v.format("%H:%M:%S%.f").to_string(), ty, false, false)
        }
        DataType::Time => {
            let adjusted = if let Some(s) = target_temporal_scale {
                let total = (v.num_seconds_from_midnight() as u64) * 1_000_000_000 + v.nanosecond() as u64;
                let r = round_nanos_to_scale(total, s);
                NaiveTime::from_num_seconds_from_midnight_opt(
                    (r / 1_000_000_000) as u32,
                    (r % 1_000_000_000) as u32,
                )
                .unwrap_or(v)
            } else {
                v
            };
            Ok(Value::Time(adjusted))
        }
        DataType::DateTime => {
            let dt = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap().and_time(v);
            Ok(Value::DateTime(dt))
        }
        DataType::DateTime2 => {
            let dt = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap().and_time(v);
            let dt = match target_temporal_scale {
                Some(s) => round_datetime_to_scale(dt, s),
                None => dt,
            };
            Ok(Value::DateTime2(dt))
        }
        DataType::SmallDateTime => {
            let dt = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap().and_time(v);
            Ok(Value::SmallDateTime(round_smalldatetime(dt)))
        }
        DataType::DateTimeOffset => {
            let dt = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap().and_time(v);
            Ok(Value::DateTimeOffset(format_datetimeoffset_parts(
                dt,
                0,
                target_temporal_scale,
            )))
        }
        DataType::Binary { .. } | DataType::VarBinary { .. } => {
            let s = infer_scale_from_nanos(v.nanosecond(), source_temporal_scale);
            let mut bytes = vec![s];
            bytes.extend(encode_time_payload(v, s));
            fit_temporal_fixed_bytes(bytes, ty)
        }
        DataType::SqlVariant => Ok(Value::SqlVariant(Box::new(Value::Time(v)))),
        DataType::Xml => Err(xml_conversion_not_allowed("time")),
        _ => Err(DbError::Execution(format!(
            "cannot convert TIME value to {:?}",
            ty
        ))),
    }
}

pub(crate) fn coerce_datetime_value_with_kind(
    v: NaiveDateTime,
    kind: DateTimeKind,
    ty: &DataType,
    source_temporal_scale: Option<u8>,
    target_temporal_scale: Option<u8>,
) -> Result<Value, DbError> {
    match ty {
        DataType::Char { .. }
        | DataType::VarChar { .. }
        | DataType::NChar { .. }
        | DataType::NVarChar { .. } => {
            let formatted = match kind {
                DateTimeKind::DateTime | DateTimeKind::SmallDateTime => {
                    // SQL Server default CAST(datetime/smalldatetime AS varchar) uses style 0 ("Jun 15 2025  2:30PM").
                    v.format("%b %e %Y %l:%M%p").to_string()
                }
                DateTimeKind::DateTime2 => v.format("%Y-%m-%d %H:%M:%S%.f").to_string(),
            };
            format_string_for_char_target(formatted, ty, false, false)
        }
        DataType::DateTime => Ok(Value::DateTime(round_datetime_3ms(v))),
        DataType::DateTime2 => {
            let dt = match target_temporal_scale {
                Some(s) => round_datetime_to_scale(v, s),
                None => v,
            };
            Ok(Value::DateTime2(dt))
        }
        DataType::SmallDateTime => Ok(Value::SmallDateTime(round_smalldatetime(v))),
        DataType::DateTimeOffset => Ok(Value::DateTimeOffset(format_datetimeoffset_parts(
            v,
            0,
            target_temporal_scale,
        ))),
        DataType::Date => Ok(Value::Date(v.date())),
        DataType::Time => Ok(Value::Time(v.time())),
        DataType::Bit => {
            if kind == DateTimeKind::DateTime2 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 529,
                    message: "Explicit conversion from data type datetime2 to bit is not allowed."
                        .into(),
                });
            }
            let epoch = NaiveDate::from_ymd_opt(1900, 1, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap();
            Ok(Value::Bit(v != epoch))
        }
        DataType::Float => {
            if kind == DateTimeKind::DateTime2 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 529,
                    message:
                        "Explicit conversion from data type datetime2 to float is not allowed."
                            .into(),
                });
            }
            let days = datetime_serial_days(v, kind);
            Ok(Value::Float(days.to_bits()))
        }
        DataType::Decimal { precision, scale } => {
            if kind == DateTimeKind::DateTime2 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 529,
                    message:
                        "Explicit conversion from data type datetime2 to decimal is not allowed."
                            .into(),
                });
            }
            let days = datetime_serial_days(v, kind);
            let factor = 10f64.powi(*scale as i32);
            let raw = (days * factor).round() as i128;
            if *precision > 0 && *precision < 38 {
                if let Some(limit) = 10i128.checked_pow(*precision as u32) {
                    if raw.unsigned_abs() >= limit as u128 {
                        return Err(DbError::Custom {
                            class: 16,
                            number: 8115,
                            message: "Arithmetic overflow error converting datetime to numeric."
                                .into(),
                        });
                    }
                }
            }
            Ok(Value::Decimal(raw, *scale))
        }
        DataType::Money => {
            if kind == DateTimeKind::DateTime2 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 529,
                    message:
                        "Explicit conversion from data type datetime2 to money is not allowed."
                            .into(),
                });
            }
            let days = datetime_serial_days(v, kind);
            let raw = (days * 10_000.0).round() as i128;
            Ok(Value::Money(raw))
        }
        DataType::SmallMoney => {
            if kind == DateTimeKind::DateTime2 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 529,
                    message:
                        "Explicit conversion from data type datetime2 to smallmoney is not allowed."
                            .into(),
                });
            }
            let days = datetime_serial_days(v, kind);
            let raw = (days * 10_000.0).round() as i64;
            if raw < i32::MIN as i64 || raw > i32::MAX as i64 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 8115,
                    message: "Arithmetic overflow error converting datetime to smallmoney.".into(),
                });
            }
            Ok(Value::SmallMoney(raw))
        }
        DataType::Int | DataType::BigInt => {
            if kind == DateTimeKind::DateTime2 {
                return Err(DbError::Custom {
                    class: 16,
                    number: 529,
                    message: format!(
                        "Explicit conversion from data type datetime2 to {:?} is not allowed.",
                        ty
                    ),
                });
            }
            let epoch = NaiveDate::from_ymd_opt(1900, 1, 1)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap();
            let mut days = (v.date() - epoch.date()).num_days();
            // SQL Server rounds DATETIME/SMALLDATETIME to nearest integer day at noon (12:00:00).
            if v.time().num_seconds_from_midnight() >= 43_200 {
                days += 1;
            }
            if matches!(ty, DataType::Int) {
                Ok(Value::Int(days as i32))
            } else {
                Ok(Value::BigInt(days))
            }
        }
        DataType::Binary { .. } | DataType::VarBinary { .. } => match kind {
            DateTimeKind::DateTime => {
                let epoch = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
                let days = (v.date() - epoch).num_days() as i32;
                let millis = (v.time().num_seconds_from_midnight() as i64) * 1000
                    + (v.time().nanosecond() / 1_000_000) as i64;
                let ticks = ((millis * 300 + 500) / 1000) as u32;
                let mut buf = [0u8; 8];
                buf[0..4].copy_from_slice(&days.to_be_bytes());
                buf[4..8].copy_from_slice(&ticks.to_be_bytes());
                Ok(fit_numeric_be_bytes(&buf, ty))
            }
            DateTimeKind::SmallDateTime => {
                let epoch = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
                let rounded = round_smalldatetime(v);
                let days = (rounded.date() - epoch).num_days().max(0) as u16;
                let mins = (rounded.time().num_seconds_from_midnight() / 60) as u16;
                let mut buf = [0u8; 4];
                buf[0..2].copy_from_slice(&days.to_be_bytes());
                buf[2..4].copy_from_slice(&mins.to_be_bytes());
                Ok(fit_numeric_be_bytes(&buf, ty))
            }
            DateTimeKind::DateTime2 => {
                let s = infer_scale_from_nanos(v.nanosecond(), source_temporal_scale);
                let mut bytes = vec![s];
                bytes.extend(encode_time_payload(v.time(), s));
                bytes.extend_from_slice(&encode_date_le3(v.date()));
                fit_temporal_fixed_bytes(bytes, ty)
            }
        },
        DataType::SqlVariant => {
            let wrapped = match kind {
                DateTimeKind::DateTime => Value::DateTime(v),
                DateTimeKind::SmallDateTime => Value::SmallDateTime(v),
                DateTimeKind::DateTime2 => Value::DateTime2(v),
            };
            Ok(Value::SqlVariant(Box::new(wrapped)))
        }
        DataType::Xml => Err(xml_conversion_not_allowed("datetime")),
        _ => Err(DbError::Execution(format!(
            "cannot convert DATETIME value to {:?}",
            ty
        ))),
    }
}

pub(crate) fn parse_datetimeoffset_string(
    raw: &str,
    dateformat: &str,
) -> Result<(NaiveDateTime, i32), DbError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        let epoch = NaiveDate::from_ymd_opt(1900, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        return Ok((epoch, 0));
    }
    if let Ok(fixed) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        let offset_mins = fixed.offset().local_minus_utc() / 60;
        return Ok((fixed.naive_local(), offset_mins));
    }
    // Check trailing `±HH:MM` or `Z`
    let (body, offset_mins) = if let Some(stripped) = trimmed.strip_suffix(['Z', 'z']) {
        (stripped.trim_end(), 0i32)
    } else if trimmed.len() >= 6 {
        let tail = &trimmed[trimmed.len() - 6..];
        let b = tail.as_bytes();
        if (b[0] == b'+' || b[0] == b'-') && b[3] == b':' {
            if let (Ok(h), Ok(m)) = (tail[1..3].parse::<i32>(), tail[4..6].parse::<i32>()) {
                let total = h * 60 + m;
                let signed = if b[0] == b'-' { -total } else { total };
                (trimmed[..trimmed.len() - 6].trim_end(), signed)
            } else {
                (trimmed, 0)
            }
        } else {
            (trimmed, 0)
        }
    } else {
        (trimmed, 0)
    };
    let dt = crate::executor::value_ops::formatting::parse_datetime_string(body, dateformat)
        .map_err(|_| DbError::Execution(format!("invalid datetimeoffset: {}", raw)))?;
    Ok((dt, offset_mins))
}

pub(crate) fn coerce_datetimeoffset_value(
    v: &str,
    ty: &DataType,
    dateformat: &str,
    source_temporal_scale: Option<u8>,
    target_temporal_scale: Option<u8>,
) -> Result<Value, DbError> {
    match ty {
        DataType::Xml => Err(xml_conversion_not_allowed("datetimeoffset")),
        DataType::Binary { .. } | DataType::VarBinary { .. } => {
            let (local_dt, offset_mins) = parse_datetimeoffset_string(v, dateformat)?;
            let utc_dt = local_dt - chrono::Duration::minutes(offset_mins as i64);
            let s = infer_scale_from_nanos(utc_dt.nanosecond(), source_temporal_scale);
            let mut bytes = vec![s];
            bytes.extend(encode_time_payload(utc_dt.time(), s));
            bytes.extend_from_slice(&encode_date_le3(utc_dt.date()));
            bytes.extend_from_slice(&(offset_mins as i16).to_le_bytes());
            fit_temporal_fixed_bytes(bytes, ty)
        }
        DataType::DateTimeOffset => {
            let (local_dt, offset_mins) = parse_datetimeoffset_string(v, dateformat)?;
            Ok(Value::DateTimeOffset(format_datetimeoffset_parts(
                local_dt,
                offset_mins,
                target_temporal_scale,
            )))
        }
        _ => coerce_string_with_options(v, false, ty, dateformat, target_temporal_scale),
    }
}

pub(crate) fn parse_date_string(v: &str, dateformat: &str) -> Result<chrono::NaiveDate, ()> {
    if let Ok(date) = chrono::NaiveDate::parse_from_str(v, "%Y-%m-%d") {
        return Ok(date);
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(v, "%Y/%m/%d") {
        return Ok(date);
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(v, "%Y.%m.%d") {
        return Ok(date);
    }

    let fmt = match dateformat.to_ascii_lowercase().as_str() {
        "dmy" => ["%d/%m/%Y", "%d-%m-%Y", "%d.%m.%Y"],
        "ymd" => ["%Y/%m/%d", "%Y-%m-%d", "%Y.%m.%d"],
        "ydm" => ["%Y/%d/%m", "%Y-%d-%m", "%Y.%d.%m"],
        "myd" => ["%m/%Y/%d", "%m-%Y-%d", "%m.%Y.%d"],
        "dym" => ["%d/%Y/%m", "%d-%Y-%m", "%d.%Y.%m"],
        _ => ["%m/%d/%Y", "%m-%d-%Y", "%m.%d.%Y"],
    };

    for candidate in fmt {
        if let Ok(date) = chrono::NaiveDate::parse_from_str(v, candidate) {
            return Ok(date);
        }
    }

    chrono::NaiveDate::parse_from_str(v, "%d/%m/%Y").map_err(|_| ())
}

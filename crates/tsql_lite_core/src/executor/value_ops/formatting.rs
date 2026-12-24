use super::super::value_helpers::{pad_binary_right, pad_right};
use super::coercion::coerce_value_to_type;
use super::coercion::string::parse_hex_string;
use crate::error::DbError;
use crate::types::{DataType, Value};
use chrono::{NaiveDate, NaiveDateTime, NaiveTime};

pub fn convert_with_style(
    value: Value,
    ty: &DataType,
    style: i32,
    dateformat: &str,
) -> Result<Value, DbError> {
    match value {
        Value::Null => Ok(Value::Null),
        Value::Date(v) => convert_date_to_string(v, ty, style),
        Value::Time(v) => convert_time_to_string(v, ty, style),
        Value::DateTime(v) | Value::DateTime2(v) | Value::SmallDateTime(v) => {
            convert_datetime_to_string(v, ty, style)
        }
        Value::Binary(ref b) | Value::VarBinary(ref b)
            if matches!(
                ty,
                DataType::Char { .. }
                    | DataType::VarChar { .. }
                    | DataType::NChar { .. }
                    | DataType::NVarChar { .. }
            ) && (style == 1 || style == 2) =>
        {
            let mut hex = String::with_capacity(b.len() * 2 + if style == 1 { 2 } else { 0 });
            if style == 1 {
                hex.push_str("0x");
            }
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            for &byte in b {
                hex.push(HEX[(byte >> 4) as usize] as char);
                hex.push(HEX[(byte & 0x0F) as usize] as char);
            }
            match ty {
                DataType::Char { len } => Ok(Value::Char(pad_right(&hex, *len as usize))),
                DataType::VarChar { max_len } => {
                    Ok(Value::VarChar(truncate_to_max_len(hex, *max_len)))
                }
                DataType::NChar { len } => Ok(Value::NChar(pad_right(&hex, *len as usize))),
                DataType::NVarChar { max_len } => {
                    Ok(Value::NVarChar(truncate_to_max_len(hex, *max_len)))
                }
                _ => unreachable!(),
            }
        }
        Value::Money(raw)
            if matches!(
                ty,
                DataType::Char { .. }
                    | DataType::VarChar { .. }
                    | DataType::NChar { .. }
                    | DataType::NVarChar { .. }
            ) =>
        {
            format_money_with_style(raw, ty, style)
        }
        Value::SmallMoney(raw)
            if matches!(
                ty,
                DataType::Char { .. }
                    | DataType::VarChar { .. }
                    | DataType::NChar { .. }
                    | DataType::NVarChar { .. }
            ) =>
        {
            format_money_with_style(raw as i128, ty, style)
        }
        Value::DateTimeOffset(ref s)
            if matches!(
                ty,
                DataType::Char { .. }
                    | DataType::VarChar { .. }
                    | DataType::NChar { .. }
                    | DataType::NVarChar { .. }
            ) && matches!(style, 126 | 127) =>
        {
            if let Some(utc) = crate::executor::evaluator::parse_datetimeoffset_utc(s) {
                let text = format!("{}Z", utc.format("%Y-%m-%dT%H:%M:%S%.f"));
                return super::coercion::format_string_for_char_target(text, ty, false, false);
            }
            convert_string_to_datetime(s, ty, style, dateformat)
        }
        Value::DateTimeOffset(ref s) => convert_string_to_datetime(s, ty, style, dateformat),
        Value::VarChar(ref s)
        | Value::NVarChar(ref s)
        | Value::Char(ref s)
        | Value::NChar(ref s) => {
            if matches!(ty, DataType::Binary { .. } | DataType::VarBinary { .. }) {
                return convert_string_to_binary_with_style(s, ty, style);
            }
            convert_string_to_datetime(s, ty, style, dateformat)
        }
        _ => coerce_value_to_type(value, ty),
    }
}

fn format_money_with_style(raw: i128, ty: &DataType, style: i32) -> Result<Value, DbError> {
    let formatted = match style {
        1 => {
            // 2 decimal places with thousands separator commas (e.g. 1,234,567.89)
            let plain = crate::types::format_money_varchar(raw);
            let (sign, rest) = if let Some(stripped) = plain.strip_prefix('-') {
                ("-", stripped)
            } else {
                ("", plain.as_str())
            };
            let (whole, frac) = rest.split_once('.').unwrap_or((rest, "00"));
            let mut with_commas = String::with_capacity(whole.len() + whole.len() / 3);
            for (idx, ch) in whole.chars().rev().enumerate() {
                if idx > 0 && idx % 3 == 0 {
                    with_commas.push(',');
                }
                with_commas.push(ch);
            }
            let whole_fmt: String = with_commas.chars().rev().collect();
            format!("{}{}.{}", sign, whole_fmt, frac)
        }
        2 => {
            // 4 decimal places, no commas (e.g. 1234567.8900)
            let neg = raw < 0;
            let abs = raw.unsigned_abs();
            let whole = abs / 10_000;
            let frac = abs % 10_000;
            if neg {
                format!("-{}.{:04}", whole, frac)
            } else {
                format!("{}.{:04}", whole, frac)
            }
        }
        _ => crate::types::format_money_varchar(raw),
    };
    match ty {
        DataType::Char { len } => Ok(Value::Char(pad_right(&formatted, *len as usize))),
        DataType::VarChar { max_len } => {
            Ok(Value::VarChar(truncate_to_max_len(formatted, *max_len)))
        }
        DataType::NChar { len } => Ok(Value::NChar(pad_right(&formatted, *len as usize))),
        DataType::NVarChar { max_len } => {
            Ok(Value::NVarChar(truncate_to_max_len(formatted, *max_len)))
        }
        _ => unreachable!(),
    }
}

fn convert_string_to_binary_with_style(
    s: &str,
    ty: &DataType,
    style: i32,
) -> Result<Value, DbError> {
    let mut bytes = match style {
        1 => {
            let trimmed = s.trim();
            let hex = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
                .ok_or_else(|| {
                    DbError::Execution(format!(
                        "Error converting data type varchar to varbinary (style 1 requires 0x prefix): '{}'",
                        s
                    ))
                })?;
            parse_hex_string(hex)?
        }
        2 => parse_hex_string(s)?,
        _ => s.as_bytes().to_vec(),
    };
    match ty {
        DataType::Binary { len } => Ok(Value::Binary(pad_binary_right(&bytes, *len as usize))),
        DataType::VarBinary { max_len } => {
            if *max_len > 0 && *max_len != u16::MAX && bytes.len() > *max_len as usize {
                bytes.truncate(*max_len as usize);
            }
            Ok(Value::VarBinary(bytes))
        }
        _ => unreachable!(),
    }
}

fn truncate_to_max_len(s: String, max_len: u16) -> String {
    if max_len > 0 && max_len != u16::MAX {
        s.chars().take(max_len as usize).collect()
    } else {
        s
    }
}

fn convert_date_to_string(d: NaiveDate, ty: &DataType, style: i32) -> Result<Value, DbError> {
    let formatted = format_date(&d, style);
    match ty {
        DataType::Char { len } => Ok(Value::Char(pad_right(&formatted, *len as usize))),
        DataType::VarChar { max_len } => {
            Ok(Value::VarChar(truncate_to_max_len(formatted, *max_len)))
        }
        DataType::NChar { len } => Ok(Value::NChar(pad_right(&formatted, *len as usize))),
        DataType::NVarChar { max_len } => {
            Ok(Value::NVarChar(truncate_to_max_len(formatted, *max_len)))
        }
        DataType::Date => Ok(Value::Date(d)),
        DataType::SqlVariant => Ok(Value::SqlVariant(Box::new(Value::Date(d)))),
        _ => coerce_value_to_type(Value::VarChar(formatted), ty),
    }
}

fn convert_time_to_string(t: NaiveTime, ty: &DataType, style: i32) -> Result<Value, DbError> {
    let formatted = format_time(&t, style);
    match ty {
        DataType::Char { len } => Ok(Value::Char(pad_right(&formatted, *len as usize))),
        DataType::VarChar { max_len } => {
            Ok(Value::VarChar(truncate_to_max_len(formatted, *max_len)))
        }
        DataType::NChar { len } => Ok(Value::NChar(pad_right(&formatted, *len as usize))),
        DataType::NVarChar { max_len } => {
            Ok(Value::NVarChar(truncate_to_max_len(formatted, *max_len)))
        }
        DataType::Time => Ok(Value::Time(t)),
        DataType::SqlVariant => Ok(Value::SqlVariant(Box::new(Value::Time(t)))),
        _ => coerce_value_to_type(Value::VarChar(formatted), ty),
    }
}

fn convert_datetime_to_string(
    dt: NaiveDateTime,
    ty: &DataType,
    style: i32,
) -> Result<Value, DbError> {
    let formatted = format_datetime(&dt, style);

    match ty {
        DataType::Char { len } => Ok(Value::Char(pad_right(&formatted, *len as usize))),
        DataType::VarChar { max_len } => {
            Ok(Value::VarChar(truncate_to_max_len(formatted, *max_len)))
        }
        DataType::NChar { len } => Ok(Value::NChar(pad_right(&formatted, *len as usize))),
        DataType::NVarChar { max_len } => {
            Ok(Value::NVarChar(truncate_to_max_len(formatted, *max_len)))
        }
        DataType::DateTime | DataType::DateTime2 | DataType::SmallDateTime => {
            Ok(Value::DateTime(dt))
        }
        DataType::DateTimeOffset => Ok(Value::DateTimeOffset(formatted)),
        DataType::SqlVariant => Ok(Value::SqlVariant(Box::new(Value::DateTime(dt)))),
        _ => coerce_value_to_type(Value::VarChar(formatted), ty),
    }
}

pub fn format_date(d: &NaiveDate, style: i32) -> String {
    match style {
        1 => d.format("%m/%d/%y").to_string(),
        101 => d.format("%m/%d/%Y").to_string(),
        102 => d.format("%Y.%m.%d").to_string(),
        103 => d.format("%d/%m/%Y").to_string(),
        110 => d.format("%m-%d-%Y").to_string(),
        111 => d.format("%Y/%m/%d").to_string(),
        112 => d.format("%Y%m%d").to_string(),
        20 | 21 | 23 | 120 | 121 => d.format("%Y-%m-%d").to_string(),
        _ => d.format("%Y-%m-%d").to_string(),
    }
}

pub fn format_time(t: &NaiveTime, style: i32) -> String {
    match style {
        108 => t.format("%H:%M:%S").to_string(),
        114 => t.format("%H:%M:%S:%3f").to_string(),
        _ => t.format("%H:%M:%S%.f").to_string(),
    }
}

pub fn format_datetime(dt: &NaiveDateTime, style: i32) -> String {
    match style {
        0 | 100 => dt.format("%b %e %Y %l:%M%p").to_string(),
        1 => dt.format("%m/%d/%y").to_string(),
        2 => dt.format("%y.%m.%d").to_string(),
        3 => dt.format("%d/%m/%y").to_string(),
        4 => dt.format("%d.%m.%y").to_string(),
        5 => dt.format("%d-%m-%y").to_string(),
        6 => dt.format("%d %b %y").to_string(),
        7 => dt.format("%b %d, %y").to_string(),
        8 | 24 | 108 => dt.format("%H:%M:%S").to_string(),
        9 | 109 => dt.format("%b %e %Y %l:%M:%S:%3f%p").to_string(),
        10 => dt.format("%m-%d-%y").to_string(),
        11 => dt.format("%y/%m/%d").to_string(),
        12 => dt.format("%y%m%d").to_string(),
        13 | 113 => dt.format("%d %b %Y %H:%M:%S:%3f").to_string(),
        14 | 114 => dt.format("%H:%M:%S:%3f").to_string(),
        20 | 120 => dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        21 | 25 | 121 => {
            if dt
                .and_utc()
                .timestamp_subsec_nanos()
                .is_multiple_of(1_000_000)
            {
                dt.format("%Y-%m-%d %H:%M:%S%.3f").to_string()
            } else {
                dt.format("%Y-%m-%d %H:%M:%S%.f").to_string()
            }
        }
        22 => dt.format("%m/%d/%y %l:%M:%S %p").to_string(),
        23 => dt.format("%Y-%m-%d").to_string(),
        101 => dt.format("%m/%d/%Y").to_string(),
        102 => dt.format("%Y.%m.%d").to_string(),
        103 => dt.format("%d/%m/%Y").to_string(),
        104 => dt.format("%d.%m.%Y").to_string(),
        105 => dt.format("%d-%m-%Y").to_string(),
        106 => dt.format("%d %b %Y").to_string(),
        107 => dt.format("%b %d, %Y").to_string(),
        110 => dt.format("%m-%d-%Y").to_string(),
        111 => dt.format("%Y/%m/%d").to_string(),
        112 => dt.format("%Y%m%d").to_string(),
        126 => dt.format("%Y-%m-%dT%H:%M:%S%.f").to_string(),
        127 => dt.format("%Y-%m-%dT%H:%M:%S%.f").to_string(),
        130 => dt.format("%d %b %Y %H:%M:%S:%3f").to_string(),
        131 => dt.format("%d/%m/%Y %H:%M:%S:%3f").to_string(),
        _ => dt.format("%Y-%m-%d %H:%M:%S%.f").to_string(),
    }
}

fn convert_string_to_datetime(
    s: &str,
    ty: &DataType,
    _style: i32,
    dateformat: &str,
) -> Result<Value, DbError> {
    match ty {
        DataType::Date => {
            let parsed = parse_date_string(s, dateformat);
            match parsed {
                Ok(d) => Ok(Value::Date(d)),
                Err(_) => Err(DbError::Execution(format!("invalid date: {}", s))),
            }
        }
        DataType::Time => {
            let parsed = NaiveTime::parse_from_str(s, "%H:%M:%S")
                .or_else(|_| NaiveTime::parse_from_str(s, "%H:%M:%S%.f"));
            match parsed {
                Ok(t) => Ok(Value::Time(t)),
                Err(_) => Err(DbError::Execution(format!("invalid time: {}", s))),
            }
        }
        DataType::DateTime | DataType::DateTime2 | DataType::SmallDateTime => {
            let parsed = parse_datetime_string(s, dateformat);
            match parsed {
                Ok(dt) => Ok(Value::DateTime(dt)),
                Err(_) => Err(DbError::Execution(format!("invalid datetime: {}", s))),
            }
        }
        DataType::DateTimeOffset => Ok(Value::DateTimeOffset(s.to_string())),
        DataType::SqlVariant => Ok(Value::SqlVariant(Box::new(Value::VarChar(s.to_string())))),
        _ => coerce_value_to_type(Value::VarChar(s.to_string()), ty),
    }
}

fn parse_date_string(v: &str, dateformat: &str) -> Result<NaiveDate, ()> {
    let v = v.trim();
    NaiveDate::parse_from_str(v, "%Y-%m-%d")
        .or_else(|_| NaiveDate::parse_from_str(v, "%Y%m%d"))
        .or_else(|_| NaiveDate::parse_from_str(v, "%m/%d/%Y"))
        .or_else(|_| NaiveDate::parse_from_str(v, "%d/%m/%Y"))
        .or_else(|_| NaiveDate::parse_from_str(v, "%m-%d-%Y"))
        .or_else(|_| NaiveDate::parse_from_str(v, "%d-%m-%Y"))
        .or_else(|_| NaiveDate::parse_from_str(v, "%Y/%m/%d"))
        .or_else(|_| {
            let fmt = match dateformat.to_ascii_lowercase().as_str() {
                "dmy" => "%d/%m/%Y",
                "ymd" => "%Y/%m/%d",
                "ydm" => "%Y/%d/%m",
                "myd" => "%m/%Y/%d",
                "dym" => "%d/%Y/%m",
                _ => "%m/%d/%Y",
            };
            NaiveDate::parse_from_str(v, fmt)
        })
        .or_else(|_| {
            if v.len() == 4 && v.bytes().all(|b| b.is_ascii_digit()) {
                v.parse::<i32>()
                    .ok()
                    .and_then(|y| NaiveDate::from_ymd_opt(y, 1, 1))
                    .ok_or(())
            } else {
                Err(())
            }
        })
        .map_err(|_| ())
}

fn collapse_ascii_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for ch in s.trim().chars() {
        if ch.is_ascii_whitespace() {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    out
}

fn parse_month_name_datetime(v: &str) -> Result<NaiveDateTime, ()> {
    if !v.bytes().any(|b| b.is_ascii_alphabetic()) {
        return Err(());
    }
    let norm = collapse_ascii_ws(v);
    const DT_FMTS: &[&str] = &[
        "%b %d %Y %I:%M%p",
        "%b %d %Y %I:%M %p",
        "%b %d %Y %I:%M:%S%p",
        "%b %d %Y %I:%M:%S %p",
        "%b %d %Y %I:%M:%S:%3f%p",
        "%b %d %Y %I:%M:%S.%f%p",
        "%b %d %Y %H:%M:%S",
        "%b %d %Y %H:%M:%S%.f",
        "%b %d %Y %H:%M",
        "%B %d %Y %I:%M%p",
        "%B %d %Y %I:%M %p",
        "%B %d %Y %I:%M:%S%p",
        "%B %d %Y %H:%M:%S",
        "%B %d %Y %H:%M",
        "%b %d, %Y %I:%M%p",
        "%b %d, %Y %H:%M:%S",
        "%B %d, %Y %I:%M%p",
        "%B %d, %Y %H:%M:%S",
        "%d %b %Y %H:%M:%S",
        "%d %b %Y %H:%M:%S:%3f",
        "%d %b %Y %H:%M:%S%.f",
        "%d %b %Y %H:%M",
        "%d %b %Y %I:%M%p",
        "%d %B %Y %H:%M:%S",
    ];
    for fmt in DT_FMTS {
        if let Ok(dt) = NaiveDateTime::parse_from_str(&norm, fmt) {
            return Ok(dt);
        }
    }
    const D_FMTS: &[&str] = &[
        "%b %d %Y",
        "%B %d %Y",
        "%b %d, %Y",
        "%B %d, %Y",
        "%d %b %Y",
        "%d %B %Y",
        "%d-%b-%Y",
        "%d-%B-%Y",
    ];
    for fmt in D_FMTS {
        if let Ok(d) = NaiveDate::parse_from_str(&norm, fmt) {
            return d.and_hms_opt(0, 0, 0).ok_or(());
        }
    }
    Err(())
}

pub(crate) fn parse_datetime_string(v: &str, dateformat: &str) -> Result<NaiveDateTime, ()> {
    let v = v.trim();
    if v.is_empty() {
        return NaiveDate::from_ymd_opt(1900, 1, 1)
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .ok_or(());
    }
    NaiveDateTime::parse_from_str(v, "%Y-%m-%d %H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(v, "%Y-%m-%d %H:%M:%S%.f"))
        .or_else(|_| {
            chrono::DateTime::parse_from_str(v, "%Y-%m-%d %H:%M:%S%.f %:z")
                .or_else(|_| chrono::DateTime::parse_from_str(v, "%Y-%m-%d %H:%M:%S %:z"))
                .map(|dt| dt.naive_local())
        })
        .or_else(|_| NaiveDateTime::parse_from_str(v, "%Y-%m-%dT%H:%M:%S"))
        .or_else(|_| NaiveDateTime::parse_from_str(v, "%Y-%m-%dT%H:%M:%S%.f"))
        .or_else(|_| NaiveDateTime::parse_from_str(v, "%Y-%m-%d %H:%M"))
        .or_else(|_| NaiveDateTime::parse_from_str(v, "%Y-%m-%dT%H:%M"))
        .or_else(|_| NaiveDateTime::parse_from_str(v, "%m/%d/%Y %H:%M:%S"))
        .or_else(|_| NaiveDateTime::parse_from_str(v, "%m/%d/%Y %H:%M"))
        .or_else(|_| NaiveDateTime::parse_from_str(v, "%d/%m/%Y %H:%M:%S"))
        .or_else(|_| NaiveDateTime::parse_from_str(v, "%d/%m/%Y %H:%M"))
        .or_else(|_| parse_month_name_datetime(v).map_err(|_| ()))
        .or_else(|_| parse_date_string(v, dateformat).map(|d| d.and_hms_opt(0, 0, 0).unwrap()))
        .or_else(|_| {
            let t = NaiveTime::parse_from_str(v, "%H:%M:%S")
                .or_else(|_| NaiveTime::parse_from_str(v, "%H:%M:%S%.f"))
                .or_else(|_| NaiveTime::parse_from_str(v, "%H:%M"))
                .map_err(|_| ())?;
            NaiveDate::from_ymd_opt(1900, 1, 1)
                .map(|d| d.and_time(t))
                .ok_or(())
        })
        .map_err(|_| ())
}

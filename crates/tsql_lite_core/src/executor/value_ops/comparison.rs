use super::super::value_helpers::{rescale_raw, value_to_f64};
use crate::types::{format_vector, Value};
use chrono::{NaiveDate, NaiveDateTime};
use std::borrow::Cow;
use std::cmp::Ordering;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueCategory {
    Integer,
    Float,
    Decimal,
    Money,
    String,
    Binary,
    Vector,
    DateTime,
    Uuid,
    Null,
}

pub fn categorize(v: &Value) -> ValueCategory {
    match v {
        Value::Null => ValueCategory::Null,
        Value::Bit(_)
        | Value::TinyInt(_)
        | Value::SmallInt(_)
        | Value::Int(_)
        | Value::BigInt(_) => ValueCategory::Integer,
        Value::Float(_) => ValueCategory::Float,
        Value::Decimal(_, _) => ValueCategory::Decimal,
        Value::Money(_) | Value::SmallMoney(_) => ValueCategory::Money,
        Value::Char(_) | Value::VarChar(_) | Value::NChar(_) | Value::NVarChar(_) => {
            ValueCategory::String
        }
        Value::Binary(_) | Value::VarBinary(_) => ValueCategory::Binary,
        Value::Vector(_) => ValueCategory::Vector,
        Value::Date(_)
        | Value::Time(_)
        | Value::DateTime(_)
        | Value::DateTime2(_)
        | Value::SmallDateTime(_)
        | Value::DateTimeOffset(_) => ValueCategory::DateTime,
        Value::UniqueIdentifier(_) => ValueCategory::Uuid,
        Value::SqlVariant(inner) => categorize(inner),
    }
}

pub fn compare_values(a: &Value, b: &Value) -> Ordering {
    let a = unwrap_sql_variant(a);
    let b = unwrap_sql_variant(b);

    let cat_a = categorize(a);
    let cat_b = categorize(b);

    match (cat_a, cat_b) {
        (ValueCategory::Null, ValueCategory::Null) => Ordering::Equal,
        (ValueCategory::Null, _) => Ordering::Less,
        (_, ValueCategory::Null) => Ordering::Greater,

        (ValueCategory::Integer, ValueCategory::Integer) => {
            let ai = a.to_integer_i64().unwrap_or(0);
            let bi = b.to_integer_i64().unwrap_or(0);
            ai.cmp(&bi)
        }

        (ValueCategory::Float, ValueCategory::Float)
        | (ValueCategory::Float, ValueCategory::Integer)
        | (ValueCategory::Integer, ValueCategory::Float)
        | (ValueCategory::Float, ValueCategory::Decimal)
        | (ValueCategory::Decimal, ValueCategory::Float) => {
            let af = value_to_f64(a).unwrap_or(0.0);
            let bf = value_to_f64(b).unwrap_or(0.0);
            af.partial_cmp(&bf).unwrap_or(Ordering::Equal)
        }

        (ValueCategory::Decimal, ValueCategory::Decimal)
        | (ValueCategory::Decimal, ValueCategory::Integer)
        | (ValueCategory::Integer, ValueCategory::Decimal)
        | (ValueCategory::Money, ValueCategory::Decimal)
        | (ValueCategory::Decimal, ValueCategory::Money) => {
            let (ar, as_) = a.to_decimal_parts();
            let (br, bs) = b.to_decimal_parts();
            crate::executor::decimal_precision::compare_decimals_exact(ar, as_, br, bs)
        }

        (ValueCategory::Money, ValueCategory::Money)
        | (ValueCategory::Money, ValueCategory::Integer)
        | (ValueCategory::Integer, ValueCategory::Money) => {
            let am = extract_money_raw(a);
            let bm = extract_money_raw(b);
            am.cmp(&bm)
        }

        (ValueCategory::Money, ValueCategory::Float)
        | (ValueCategory::Float, ValueCategory::Money) => {
            let af = value_to_f64(a).unwrap_or(0.0);
            let bf = value_to_f64(b).unwrap_or(0.0);
            af.partial_cmp(&bf).unwrap_or(Ordering::Equal)
        }

        (ValueCategory::String, ValueCategory::String) => {
            compare_sql_strings(&extract_string(a), &extract_string(b))
        }

        (ValueCategory::Integer, ValueCategory::String)
        | (ValueCategory::Decimal, ValueCategory::String)
        | (ValueCategory::Float, ValueCategory::String)
        | (ValueCategory::Money, ValueCategory::String) => compare_numeric_with_string(a, b),

        (ValueCategory::String, ValueCategory::Integer)
        | (ValueCategory::String, ValueCategory::Decimal)
        | (ValueCategory::String, ValueCategory::Float)
        | (ValueCategory::String, ValueCategory::Money) => {
            compare_numeric_with_string(b, a).reverse()
        }

        (ValueCategory::DateTime, ValueCategory::DateTime) => {
            if let (Some(da), Some(db)) = (normalize_datetime(a), normalize_datetime(b)) {
                da.cmp(&db)
            } else {
                extract_string(a).cmp(&extract_string(b))
            }
        }

        (ValueCategory::DateTime, ValueCategory::String) => {
            if let (Some(da), Ok(db)) = (
                normalize_datetime(a),
                super::formatting::parse_datetime_string(&extract_string(b), "mdy"),
            ) {
                da.cmp(&db)
            } else {
                a.to_string_value().cmp(&b.to_string_value())
            }
        }

        (ValueCategory::String, ValueCategory::DateTime) => {
            if let (Ok(da), Some(db)) = (
                super::formatting::parse_datetime_string(&extract_string(a), "mdy"),
                normalize_datetime(b),
            ) {
                da.cmp(&db)
            } else {
                a.to_string_value().cmp(&b.to_string_value())
            }
        }

        (ValueCategory::Uuid, ValueCategory::Uuid) => match (a, b) {
            (Value::UniqueIdentifier(ua), Value::UniqueIdentifier(ub)) => ua.cmp(ub),
            _ => extract_string(a).cmp(&extract_string(b)),
        },

        (ValueCategory::Uuid, ValueCategory::String) => {
            if let (Value::UniqueIdentifier(ua), Ok(ub)) =
                (a, uuid::Uuid::parse_str(extract_string(b).trim()))
            {
                ua.cmp(&ub)
            } else {
                extract_string(a)
                    .to_ascii_lowercase()
                    .cmp(&extract_string(b).trim().to_ascii_lowercase())
            }
        }

        (ValueCategory::String, ValueCategory::Uuid) => {
            if let (Ok(ua), Value::UniqueIdentifier(ub)) =
                (uuid::Uuid::parse_str(extract_string(a).trim()), b)
            {
                ua.cmp(ub)
            } else {
                extract_string(a)
                    .trim()
                    .to_ascii_lowercase()
                    .cmp(&extract_string(b).to_ascii_lowercase())
            }
        }

        (ValueCategory::Binary, ValueCategory::Binary) => extract_bytes(a).cmp(extract_bytes(b)),
        (ValueCategory::Vector, ValueCategory::Vector) => {
            extract_vector(a).cmp(extract_vector(b))
        }

        _ => value_key(a).cmp(&value_key(b)),
    }
}

pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bit(v) => *v,
        Value::TinyInt(v) => *v != 0,
        Value::SmallInt(v) => *v != 0,
        Value::Int(v) => *v != 0,
        Value::BigInt(v) => *v != 0,
        Value::Float(v) => f64::from_bits(*v) != 0.0,
        Value::Decimal(raw, _) => *raw != 0,
        Value::Money(v) => *v != 0,
        Value::SmallMoney(v) => *v != 0,
        Value::Char(v) | Value::VarChar(v) | Value::NChar(v) | Value::NVarChar(v) => !v.is_empty(),
        Value::Binary(v) | Value::VarBinary(v) => !v.is_empty(),
        Value::Vector(v) => !v.is_empty(),
        Value::Date(_)
        | Value::Time(_)
        | Value::DateTime(_)
        | Value::DateTime2(_)
        | Value::SmallDateTime(_)
        | Value::DateTimeOffset(_)
        | Value::UniqueIdentifier(_) => true,
        Value::SqlVariant(inner) => truthy(inner),
    }
}

pub fn value_key(v: &Value) -> String {
    match v {
        Value::Null => "NULL".to_string(),
        Value::Bit(v) => format!("BIT:{}", v),
        Value::TinyInt(v) => format!("TINYINT:{}", v),
        Value::SmallInt(v) => format!("SMALLINT:{}", v),
        Value::Int(v) => format!("INT:{}", v),
        Value::BigInt(v) => format!("BIGINT:{}", v),
        Value::Float(v) => {
            let f = f64::from_bits(*v);
            let bits = if f == 0.0 {
                0u64
            } else if f.is_nan() {
                f64::NAN.to_bits()
            } else {
                *v
            };
            format!("FLOAT:{bits}")
        }
        Value::Decimal(raw, scale) => format!("DECIMAL:{}:{}", raw, scale),
        Value::Money(v) => format!("MONEY:{}", v),
        Value::SmallMoney(v) => format!("SMALLMONEY:{}", v),
        Value::Char(v) => format!("CHAR:{}", v),
        Value::VarChar(v) => format!("VARCHAR:{}", v),
        Value::NChar(v) => format!("NCHAR:{}", v),
        Value::NVarChar(v) => format!("NVARCHAR:{}", v),
        Value::Binary(v) => format!("BINARY:{}", crate::types::format_binary(v)),
        Value::VarBinary(v) => format!("VARBINARY:{}", crate::types::format_binary(v)),
        Value::Vector(v) => format!("VECTOR:{}", format_vector(v)),
        Value::Date(v) => format!("DATE:{}", v),
        Value::Time(v) => format!("TIME:{}", v),
        Value::DateTime(v) => format!("DATETIME:{}", v),
        Value::DateTime2(v) => format!("DATETIME2:{}", v),
        Value::SmallDateTime(v) => format!("SMALLDATETIME:{}", v),
        Value::DateTimeOffset(v) => format!("DATETIMEOFFSET:{}", v),
        Value::UniqueIdentifier(v) => format!("UNIQUEIDENTIFIER:{}", v),
        Value::SqlVariant(inner) => format!("SQL_VARIANT:{}", value_key(inner)),
    }
}

fn compare_sql_strings(a: &str, b: &str) -> Ordering {
    let a = a.trim_end_matches(' ');
    let b = b.trim_end_matches(' ');
    if a.is_ascii() && b.is_ascii() {
        let ab = a.as_bytes();
        let bb = b.as_bytes();
        let min_len = ab.len().min(bb.len());
        for i in 0..min_len {
            let la = ab[i].to_ascii_lowercase();
            let lb = bb[i].to_ascii_lowercase();
            if la != lb {
                return la.cmp(&lb);
            }
        }
        return ab.len().cmp(&bb.len());
    }
    let mut ai = a.chars();
    let mut bi = b.chars();
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ca), Some(cb)) => {
                if ca == cb {
                    continue;
                }
                let ord = if ca.is_ascii() && cb.is_ascii() {
                    ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase())
                } else {
                    ca.to_lowercase().cmp(cb.to_lowercase())
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

fn unwrap_sql_variant(v: &Value) -> &Value {
    match v {
        Value::SqlVariant(inner) => unwrap_sql_variant(inner),
        other => other,
    }
}

fn compare_numeric_with_string(num: &Value, str_val: &Value) -> Ordering {
    let s = extract_string(str_val);
    if let Some((br, bs)) = parse_string_as_numeric(&s) {
        match num {
            Value::Float(_) => {
                let af = value_to_f64(num).unwrap_or(0.0);
                let bf = br as f64 / 10_f64.powi(bs as i32);
                return af.partial_cmp(&bf).unwrap_or(Ordering::Equal);
            }
            _ => {
                let (ar, as_) = num.to_decimal_parts();
                return crate::executor::decimal_precision::compare_decimals_exact(ar, as_, br, bs);
            }
        }
    }
    let num_str = num.to_string_value();
    num_str.cmp(&str_val.to_string_value())
}

fn extract_string(v: &Value) -> Cow<'_, str> {
    match v {
        Value::Char(s) | Value::VarChar(s) | Value::NChar(s) | Value::NVarChar(s) => {
            Cow::Borrowed(s.as_str())
        }
        Value::Date(d) => Cow::Owned(d.format("%Y-%m-%d").to_string()),
        Value::Time(t) => Cow::Owned(t.format("%H:%M:%S%.f").to_string()),
        Value::DateTime(dt) | Value::DateTime2(dt) | Value::SmallDateTime(dt) => {
            Cow::Owned(dt.format("%Y-%m-%d %H:%M:%S%.f").to_string())
        }
        Value::DateTimeOffset(s) => Cow::Borrowed(s.as_str()),
        Value::UniqueIdentifier(u) => Cow::Owned(u.to_string()),
        _ => Cow::Borrowed(""),
    }
}

fn extract_bytes(v: &Value) -> &[u8] {
    match v {
        Value::Binary(b) | Value::VarBinary(b) => b,
        _ => &[],
    }
}

fn extract_vector(v: &Value) -> &[u32] {
    match v {
        Value::Vector(bits) => bits,
        _ => &[],
    }
}

fn normalize_datetime(v: &Value) -> Option<NaiveDateTime> {
    match v {
        Value::Date(d) => d.and_hms_opt(0, 0, 0),
        Value::Time(t) => NaiveDate::from_ymd_opt(1900, 1, 1).map(|d| d.and_time(*t)),
        Value::DateTime(dt) | Value::DateTime2(dt) | Value::SmallDateTime(dt) => Some(*dt),
        Value::DateTimeOffset(s) => crate::executor::evaluator::parse_datetimeoffset_utc(s),
        Value::SqlVariant(inner) => normalize_datetime(inner),
        _ => None,
    }
}

fn extract_money_raw(v: &Value) -> i128 {
    match v {
        Value::Money(r) => *r,
        Value::SmallMoney(r) => *r as i128,
        Value::Decimal(raw, scale) => rescale_raw(*raw, *scale, 4),
        Value::Int(v) => *v as i128 * 10000,
        Value::BigInt(v) => *v as i128 * 10000,
        Value::TinyInt(v) => *v as i128 * 10000,
        Value::SmallInt(v) => *v as i128 * 10000,
        Value::Bit(true) => 10000,
        Value::Bit(false) => 0,
        _ => 0,
    }
}

fn parse_string_as_numeric(input: &str) -> Option<(i128, u8)> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(i) = s.parse::<i128>() {
        return Some((i, 0));
    }
    let negative = s.starts_with('-');
    let core = if negative || s.starts_with('+') {
        &s[1..]
    } else {
        s
    };
    let parts: Vec<&str> = core.splitn(2, '.').collect();
    if parts.len() != 2 {
        return None;
    }
    let whole = if parts[0].is_empty() {
        0
    } else {
        parts[0].parse::<i128>().ok()?
    };
    let frac_raw = parts[1];
    if frac_raw.is_empty() || !frac_raw.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let scale = frac_raw.len() as u8;
    let frac = frac_raw.parse::<i128>().ok()?;
    let mut raw = whole * 10i128.pow(scale as u32) + frac;
    if negative {
        raw = -raw;
    }
    Some((raw, scale))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashKeyFamily {
    Null,
    ExactNum,
    Float,
    String,
    DateTime,
    DateTimeOffset,
    Binary,
    Vector,
    Uuid,
    Mixed,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SqlHashKey {
    Null,
    ExactNum(i128, u8),
    Float(u64),
    /// Stack-inline folded string for UTF-8 lengths <= 24 bytes (zero heap alloc).
    /// Canonical invariant: folded length <= 24 ALWAYS uses `ShortString`, > 24 ALWAYS uses `String`.
    ShortString([u8; 24], u8),
    String(String),
    DateTime(NaiveDateTime),
    DateTimeOffset(String),
    Binary(Vec<u8>),
    Vector(Vec<u32>),
    Uuid(uuid::Uuid),
}

#[inline]
fn folded_str_to_hash_key(s: &str) -> SqlHashKey {
    let trimmed = s.trim_end_matches(' ');
    if trimmed.len() <= 24 && trimmed.is_ascii() {
        let mut buf = [0u8; 24];
        for (dst, &b) in buf.iter_mut().zip(trimmed.as_bytes()) {
            *dst = b.to_ascii_lowercase();
        }
        return SqlHashKey::ShortString(buf, trimmed.len() as u8);
    }
    let folded = trimmed.to_lowercase();
    if folded.len() <= 24 {
        let mut buf = [0u8; 24];
        buf[..folded.len()].copy_from_slice(folded.as_bytes());
        SqlHashKey::ShortString(buf, folded.len() as u8)
    } else {
        SqlHashKey::String(folded)
    }
}

#[inline]
fn already_folded_to_hash_key(folded: String) -> SqlHashKey {
    if folded.len() <= 24 {
        let mut buf = [0u8; 24];
        buf[..folded.len()].copy_from_slice(folded.as_bytes());
        SqlHashKey::ShortString(buf, folded.len() as u8)
    } else {
        SqlHashKey::String(folded)
    }
}

fn canonical_decimal(mut raw: i128, mut scale: u8) -> SqlHashKey {
    if raw == 0 {
        return SqlHashKey::ExactNum(0, 0);
    }
    while scale > 0 && raw % 10 == 0 {
        raw /= 10;
        scale -= 1;
    }
    SqlHashKey::ExactNum(raw, scale)
}

impl SqlHashKey {
    pub fn from_value(v: &Value) -> Self {
        match v {
            Value::SqlVariant(inner) => Self::from_value(inner),
            Value::Null => SqlHashKey::Null,
            Value::Bit(b) => SqlHashKey::ExactNum(if *b { 1 } else { 0 }, 0),
            Value::TinyInt(n) => SqlHashKey::ExactNum(*n as i128, 0),
            Value::SmallInt(n) => SqlHashKey::ExactNum(*n as i128, 0),
            Value::Int(n) => SqlHashKey::ExactNum(*n as i128, 0),
            Value::BigInt(n) => SqlHashKey::ExactNum(*n as i128, 0),
            Value::Decimal(raw, scale) => canonical_decimal(*raw, *scale),
            Value::Money(raw) => canonical_decimal(*raw, 4),
            Value::SmallMoney(raw) => canonical_decimal(*raw as i128, 4),
            Value::Float(bits) => {
                let f = f64::from_bits(*bits);
                if f == 0.0 {
                    SqlHashKey::Float(0.0f64.to_bits())
                } else {
                    SqlHashKey::Float(*bits)
                }
            }
            Value::Char(s) | Value::VarChar(s) | Value::NChar(s) | Value::NVarChar(s) => {
                folded_str_to_hash_key(s)
            }
            Value::Date(_)
            | Value::Time(_)
            | Value::DateTime(_)
            | Value::DateTime2(_)
            | Value::SmallDateTime(_) => {
                if let Some(dt) = normalize_datetime(v) {
                    SqlHashKey::DateTime(dt)
                } else {
                    folded_str_to_hash_key(&extract_string(v))
                }
            }
            Value::DateTimeOffset(s) => SqlHashKey::DateTimeOffset(s.clone()),
            Value::Binary(b) | Value::VarBinary(b) => SqlHashKey::Binary(b.clone()),
            Value::Vector(vec) => SqlHashKey::Vector(vec.clone()),
            Value::UniqueIdentifier(u) => SqlHashKey::Uuid(*u),
        }
    }

    pub(crate) fn from_value_with_collation(
        v: &Value,
        flags: crate::executor::collation::CollationFlags,
    ) -> Self {
        match v {
            Value::SqlVariant(inner) => Self::from_value_with_collation(inner, flags),
            Value::Char(s) | Value::VarChar(s) | Value::NChar(s) | Value::NVarChar(s) => {
                already_folded_to_hash_key(crate::executor::collation::fold_str(s, flags, true))
            }
            other => Self::from_value(other),
        }
    }

    pub fn family(&self) -> HashKeyFamily {
        match self {
            SqlHashKey::Null => HashKeyFamily::Null,
            SqlHashKey::ExactNum(_, _) => HashKeyFamily::ExactNum,
            SqlHashKey::Float(_) => HashKeyFamily::Float,
            SqlHashKey::ShortString(_, _) | SqlHashKey::String(_) => HashKeyFamily::String,
            SqlHashKey::DateTime(_) => HashKeyFamily::DateTime,
            SqlHashKey::DateTimeOffset(_) => HashKeyFamily::DateTimeOffset,
            SqlHashKey::Binary(_) => HashKeyFamily::Binary,
            SqlHashKey::Vector(_) => HashKeyFamily::Vector,
            SqlHashKey::Uuid(_) => HashKeyFamily::Uuid,
        }
    }
}

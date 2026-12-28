//! Pure, zero-dependency SQL Server `SQL_VARIANT` (`xtype = 98`) binary codec.
//!
//! Encodes and decodes SQL Server's MDF `SQL_VARIANT` variable-length column wire format:
//! `[base_xtype: u8][version: u8 = 1][type-specific properties][value payload]`.
//! Verified byte-for-byte against Microsoft SQL Server 2022 (`DatabaseVersion = 957`).

use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use uuid::Uuid;

use crate::types::Value;

use super::tsql_export::{decode_cp1252, encode_cp1252, format_frac_7};

/// Default `SQL_Latin1_General_CP1_CI_AS` collation ID used in `SQL_VARIANT` string headers.
const DEFAULT_COLLATION_ID: u32 = 0x3400_D008;

/// Byte width of SQL Server's fractional-time component for `TIME(n)`, `DATETIME2(n)`,
/// and `DATETIMEOFFSET(n)` by scale `0..=7`.
pub(crate) fn variant_time_byte_len(scale: u8) -> usize {
    match scale {
        0..=2 => 3,
        3..=4 => 4,
        _ => 5,
    }
}

fn encode_utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}

fn decode_utf16le(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    String::from_utf16_lossy(&units)
}

fn encode_date_3b(d: NaiveDate) -> [u8; 3] {
    let epoch = NaiveDate::from_ymd_opt(1, 1, 1).unwrap();
    let days = (d - epoch).num_days().max(0) as u32;
    [
        (days & 0xFF) as u8,
        ((days >> 8) & 0xFF) as u8,
        ((days >> 16) & 0xFF) as u8,
    ]
}

fn decode_date_3b(bytes: &[u8]) -> Option<NaiveDate> {
    if bytes.len() < 3 {
        return None;
    }
    let days = (bytes[0] as u32) | ((bytes[1] as u32) << 8) | ((bytes[2] as u32) << 16);
    NaiveDate::from_ymd_opt(1, 1, 1)?.checked_add_days(chrono::Days::new(days as u64))
}

fn encode_time_scaled(t: NaiveTime, scale: u8) -> Vec<u8> {
    let tlen = variant_time_byte_len(scale);
    let secs = t.num_seconds_from_midnight() as u64;
    let nanos = t.nanosecond() as u64;
    let sc = scale.min(7) as u32;
    let pow10 = 10u64.pow(sc);
    let div = 10u64.pow(9 - sc);
    let ticks = secs * pow10 + (nanos / div);
    ticks.to_le_bytes()[..tlen].to_vec()
}

fn decode_time_scaled(bytes: &[u8], scale: u8) -> Option<NaiveTime> {
    let tlen = variant_time_byte_len(scale);
    if bytes.len() < tlen {
        return None;
    }
    let mut ticks: u64 = 0;
    for (i, &b) in bytes[..tlen].iter().enumerate() {
        ticks |= (b as u64) << (i * 8);
    }
    let scale_pow = 10u64.pow((scale.min(7)) as u32);
    let total_secs = ticks / scale_pow;
    let frac = ticks % scale_pow;
    let nanos = frac * 10u64.pow(9u32.saturating_sub(scale.min(7) as u32));
    let hours = (total_secs / 3600) as u32;
    let mins = ((total_secs % 3600) / 60) as u32;
    let secs = (total_secs % 60) as u32;
    NaiveTime::from_hms_nano_opt(hours, mins, secs, nanos as u32)
}

/// Parse a `Value::DateTimeOffset(s)` string (`YYYY-MM-DD[T ]HH:MM:SS[.frac][ ][+-]HH:MM` or `Z`)
/// into `(utc_dt, offset_mins)`.
pub(crate) fn parse_datetimeoffset_parts(raw: &str) -> Option<(NaiveDateTime, i16)> {
    let s = raw.trim();
    let (dt_part, offset_mins): (&str, i16) = if let Some(stripped) = s.strip_suffix('Z') {
        (stripped.trim(), 0)
    } else if let Some(stripped) = s.strip_suffix('z') {
        (stripped.trim(), 0)
    } else if let Some(sign_pos) = s.rfind(['+', '-']).filter(|&pos| pos >= 10) {
        let tz = &s[sign_pos..];
        if tz.len() < 6 {
            return None;
        }
        let sign: i16 = if tz.starts_with('-') { -1 } else { 1 };
        let hh: i16 = tz[1..3].parse().ok()?;
        let mm: i16 = tz[4..6].parse().ok()?;
        (s[..sign_pos].trim(), sign * (hh * 60 + mm))
    } else {
        (s, 0)
    };

    let normalized = dt_part.replace('T', " ");
    let mut parts = normalized.split_whitespace();
    let date_str = parts.next()?;
    let time_str = parts.next().unwrap_or("00:00:00");
    let local_date = NaiveDate::parse_from_str(date_str, "%Y-%m-%d").ok()?;
    let local_time = NaiveTime::parse_from_str(time_str, "%H:%M:%S%.f")
        .or_else(|_| NaiveTime::parse_from_str(time_str, "%H:%M:%S"))
        .ok()?;
    let local_dt = NaiveDateTime::new(local_date, local_time);
    let utc_dt = local_dt.checked_sub_signed(Duration::minutes(offset_mins as i64))?;
    Some((utc_dt, offset_mins))
}

/// Format `(utc_dt, offset_mins)` into canonical `tsql-lite` `Value::DateTimeOffset` text.
pub(crate) fn format_datetimeoffset_parts(utc_dt: NaiveDateTime, offset_mins: i16) -> Option<String> {
    let local_dt = utc_dt.checked_add_signed(Duration::minutes(offset_mins as i64))?;
    let sign = if offset_mins >= 0 { '+' } else { '-' };
    let abs_mins = offset_mins.unsigned_abs();
    let off_h = abs_mins / 60;
    let off_m = abs_mins % 60;
    Some(format!(
        "{}{} {}{:02}:{:02}",
        local_dt.format("%Y-%m-%d %H:%M:%S"),
        format_frac_7(local_dt.nanosecond()),
        sign,
        off_h,
        off_m
    ))
}

/// Pure function: encode any non-null [`Value`] (unwrapping nested [`Value::SqlVariant`])
/// into SQL Server's binary MDF `SQL_VARIANT` wire format.
/// Returns `None` for `Value::Null`.
pub(crate) fn encode_sql_variant(val: &Value) -> Option<Vec<u8>> {
    let mut inner = val;
    while let Value::SqlVariant(boxed) = inner {
        inner = boxed.as_ref();
    }
    if matches!(inner, Value::Null) {
        return None;
    }

    let mut out = Vec::with_capacity(24);
    match inner {
        Value::Null | Value::SqlVariant(_) => return None,
        Value::Bit(b) => {
            out.push(104);
            out.push(1);
            out.push(if *b { 1 } else { 0 });
        }
        Value::TinyInt(v) => {
            out.push(48);
            out.push(1);
            out.push(*v);
        }
        Value::SmallInt(v) => {
            out.push(52);
            out.push(1);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Value::Int(v) => {
            out.push(56);
            out.push(1);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Value::BigInt(v) => {
            out.push(127);
            out.push(1);
            out.extend_from_slice(&v.to_le_bytes());
        }
        Value::Float(bits) => {
            out.push(62);
            out.push(1);
            out.extend_from_slice(&bits.to_le_bytes());
        }
        Value::Money(scaled) => {
            out.push(60);
            out.push(1);
            out.extend_from_slice(&(*scaled as i64).to_le_bytes());
        }
        Value::SmallMoney(scaled) => {
            out.push(122);
            out.push(1);
            out.extend_from_slice(&(*scaled as i32).to_le_bytes());
        }
        Value::Decimal(unscaled, scale) => {
            let mag = unscaled.unsigned_abs();
            let digits = if mag == 0 {
                1u8
            } else {
                mag.to_string().len().min(38) as u8
            };
            let sc = (*scale).min(38);
            let prec = digits.max(sc).clamp(1, 38);
            // Compact magnitude width in 4-byte multiples (4, 8, 12, or 16 bytes) matching SQL Server
            let mag_len = if mag <= u32::MAX as u128 {
                4usize
            } else if mag <= u64::MAX as u128 {
                8usize
            } else if mag < (1u128 << 96) {
                12usize
            } else {
                16usize
            };
            let sign: u8 = if *unscaled >= 0 { 1 } else { 0 };
            out.push(106); // DECIMAL
            out.push(1);
            out.push(prec);
            out.push(sc);
            out.push(sign);
            out.extend_from_slice(&mag.to_le_bytes()[..mag_len]);
        }
        Value::Date(d) => {
            out.push(40);
            out.push(1);
            out.extend_from_slice(&encode_date_3b(*d));
        }
        Value::Time(t) => {
            let sc = 7u8;
            out.push(41);
            out.push(1);
            out.push(sc);
            out.extend_from_slice(&encode_time_scaled(*t, sc));
        }
        Value::SmallDateTime(dt) => {
            let epoch = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
            let days = (dt.date() - epoch).num_days().max(0) as u16;
            let mins = (dt.time().hour() * 60 + dt.time().minute()) as u16;
            out.push(58);
            out.push(1);
            out.extend_from_slice(&mins.to_le_bytes());
            out.extend_from_slice(&days.to_le_bytes());
        }
        Value::DateTime(dt) => {
            let epoch = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
            let mut days = (dt.date() - epoch).num_days() as i32;
            let ms = (dt.time().num_seconds_from_midnight() as u64) * 1000
                + (dt.time().nanosecond() as u64) / 1_000_000;
            let mut ticks = ((ms * 300 + 500) / 1000) as u32;
            if ticks >= 25_920_000 {
                days = days.saturating_add(1);
                ticks = 0;
            }
            out.push(61);
            out.push(1);
            out.extend_from_slice(&ticks.to_le_bytes());
            out.extend_from_slice(&days.to_le_bytes());
        }
        Value::DateTime2(dt) => {
            let sc = 7u8;
            out.push(42);
            out.push(1);
            out.push(sc);
            out.extend_from_slice(&encode_time_scaled(dt.time(), sc));
            out.extend_from_slice(&encode_date_3b(dt.date()));
        }
        Value::DateTimeOffset(s) => {
            let (utc_dt, offset_mins) = parse_datetimeoffset_parts(s)?;
            let sc = 7u8;
            out.push(43);
            out.push(1);
            out.push(sc);
            out.extend_from_slice(&encode_time_scaled(utc_dt.time(), sc));
            out.extend_from_slice(&encode_date_3b(utc_dt.date()));
            out.extend_from_slice(&offset_mins.to_le_bytes());
        }
        Value::UniqueIdentifier(u) => {
            out.push(36);
            out.push(1);
            out.extend_from_slice(&u.to_bytes_le());
        }
        Value::Char(s) => {
            let bytes = encode_cp1252(s);
            let max_len = (bytes.len().clamp(1, 8000)) as u16;
            out.push(175);
            out.push(1);
            out.extend_from_slice(&max_len.to_le_bytes());
            out.extend_from_slice(&DEFAULT_COLLATION_ID.to_le_bytes());
            out.extend_from_slice(&bytes[..bytes.len().min(8000)]);
        }
        Value::VarChar(s) => {
            let bytes = encode_cp1252(s);
            let max_len = (bytes.len().clamp(1, 8000)) as u16;
            out.push(167);
            out.push(1);
            out.extend_from_slice(&max_len.to_le_bytes());
            out.extend_from_slice(&DEFAULT_COLLATION_ID.to_le_bytes());
            out.extend_from_slice(&bytes[..bytes.len().min(8000)]);
        }
        Value::NChar(s) => {
            let bytes = encode_utf16le(s);
            let capped = &bytes[..bytes.len().min(8000)];
            let max_len = (capped.len().clamp(2, 8000)) as u16;
            out.push(239);
            out.push(1);
            out.extend_from_slice(&max_len.to_le_bytes());
            out.extend_from_slice(&DEFAULT_COLLATION_ID.to_le_bytes());
            out.extend_from_slice(capped);
        }
        Value::NVarChar(s) => {
            let bytes = encode_utf16le(s);
            let capped = &bytes[..bytes.len().min(8000)];
            let max_len = (capped.len().clamp(2, 8000)) as u16;
            out.push(231);
            out.push(1);
            out.extend_from_slice(&max_len.to_le_bytes());
            out.extend_from_slice(&DEFAULT_COLLATION_ID.to_le_bytes());
            out.extend_from_slice(capped);
        }
        Value::Binary(b) => {
            let capped = &b[..b.len().min(8000)];
            let max_len = (capped.len().clamp(1, 8000)) as u16;
            out.push(173);
            out.push(1);
            out.extend_from_slice(&max_len.to_le_bytes());
            out.extend_from_slice(capped);
        }
        Value::VarBinary(b) => {
            let capped = &b[..b.len().min(8000)];
            let max_len = (capped.len().clamp(1, 8000)) as u16;
            out.push(165);
            out.push(1);
            out.extend_from_slice(&max_len.to_le_bytes());
            out.extend_from_slice(capped);
        }
        Value::Vector(_) => {
            // SQL Server SQL_VARIANT does not natively store VECTOR; serialize as NVARCHAR
            let text = inner.to_string_value();
            let bytes = encode_utf16le(&text);
            let capped = &bytes[..bytes.len().min(8000)];
            let max_len = (capped.len().clamp(2, 8000)) as u16;
            out.push(231);
            out.push(1);
            out.extend_from_slice(&max_len.to_le_bytes());
            out.extend_from_slice(&DEFAULT_COLLATION_ID.to_le_bytes());
            out.extend_from_slice(capped);
        }
    }
    Some(out)
}

/// Pure function: decode SQL Server's binary MDF `SQL_VARIANT` bytes into
/// `Value::SqlVariant(Box::new(inner))` (or `Value::Null` on empty/corrupt payload).
pub(crate) fn decode_sql_variant(bytes: &[u8]) -> Value {
    if bytes.len() < 2 {
        return Value::Null;
    }
    let base_type = bytes[0];
    let _version = bytes[1];
    let body = &bytes[2..];

    let inner = match base_type {
        104 if !body.is_empty() => Value::Bit(body[0] != 0),
        48 if !body.is_empty() => Value::TinyInt(body[0]),
        52 if body.len() >= 2 => Value::SmallInt(i16::from_le_bytes([body[0], body[1]])),
        56 if body.len() >= 4 => {
            Value::Int(i32::from_le_bytes([body[0], body[1], body[2], body[3]]))
        }
        127 if body.len() >= 8 => Value::BigInt(i64::from_le_bytes([
            body[0], body[1], body[2], body[3], body[4], body[5], body[6], body[7],
        ])),
        59 if body.len() >= 4 => {
            let f = f32::from_le_bytes([body[0], body[1], body[2], body[3]]) as f64;
            Value::Float(f.to_bits())
        }
        62 if body.len() >= 8 => Value::Float(u64::from_le_bytes([
            body[0], body[1], body[2], body[3], body[4], body[5], body[6], body[7],
        ])),
        60 if body.len() >= 8 => Value::Money(i64::from_le_bytes([
            body[0], body[1], body[2], body[3], body[4], body[5], body[6], body[7],
        ]) as i128),
        122 if body.len() >= 4 => {
            Value::SmallMoney(i32::from_le_bytes([body[0], body[1], body[2], body[3]]) as i64)
        }
        106 | 108 if body.len() >= 4 => {
            let _prec = body[0];
            let scale = body[1];
            let positive = body[2] != 0;
            let mut raw_mag: u128 = 0;
            for (i, &b) in body[3..].iter().enumerate().take(16) {
                raw_mag |= (b as u128) << (i * 8);
            }
            let Ok(mag) = i128::try_from(raw_mag) else {
                return Value::Null;
            };
            let Some(signed) = (if positive { Some(mag) } else { mag.checked_neg() }) else {
                return Value::Null;
            };
            Value::Decimal(signed, scale)
        }
        40 if body.len() >= 3 => match decode_date_3b(body) {
            Some(d) => Value::Date(d),
            None => return Value::Null,
        },
        41 if !body.is_empty() => {
            let scale = body[0];
            match decode_time_scaled(&body[1..], scale) {
                Some(t) => Value::Time(t),
                None => return Value::Null,
            }
        }
        58 if body.len() >= 4 => {
            let mins = u16::from_le_bytes([body[0], body[1]]) as i64;
            let days = u16::from_le_bytes([body[2], body[3]]) as i64;
            let epoch = NaiveDateTime::new(
                NaiveDate::from_ymd_opt(1900, 1, 1).unwrap(),
                NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
            );
            Value::SmallDateTime(epoch + Duration::days(days) + Duration::minutes(mins))
        }
        61 if body.len() >= 8 => {
            let ticks = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as i64;
            let days = i32::from_le_bytes([body[4], body[5], body[6], body[7]]) as i64;
            let epoch = NaiveDateTime::new(
                NaiveDate::from_ymd_opt(1900, 1, 1).unwrap(),
                NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
            );
            let ms = (ticks * 1000 + 150) / 300;
            match epoch
                .checked_add_signed(Duration::days(days))
                .and_then(|d| d.checked_add_signed(Duration::milliseconds(ms)))
            {
                Some(dt) => Value::DateTime(dt),
                None => return Value::Null,
            }
        }
        42 if !body.is_empty() => {
            let scale = body[0];
            let tlen = variant_time_byte_len(scale);
            if body.len() < 1 + tlen + 3 {
                return Value::Null;
            }
            match (
                decode_date_3b(&body[1 + tlen..1 + tlen + 3]),
                decode_time_scaled(&body[1..1 + tlen], scale),
            ) {
                (Some(d), Some(t)) => Value::DateTime2(NaiveDateTime::new(d, t)),
                _ => return Value::Null,
            }
        }
        43 if !body.is_empty() => {
            let scale = body[0];
            let tlen = variant_time_byte_len(scale);
            if body.len() < 1 + tlen + 5 {
                return Value::Null;
            }
            let (Some(d), Some(t)) = (
                decode_date_3b(&body[1 + tlen..1 + tlen + 3]),
                decode_time_scaled(&body[1..1 + tlen], scale),
            ) else {
                return Value::Null;
            };
            let offset_mins = i16::from_le_bytes([body[1 + tlen + 3], body[1 + tlen + 4]]);
            match format_datetimeoffset_parts(NaiveDateTime::new(d, t), offset_mins) {
                Some(s) => Value::DateTimeOffset(s),
                None => return Value::Null,
            }
        }
        36 => {
            let Ok(arr): Result<[u8; 16], _> = body.get(..16).unwrap_or(&[]).try_into() else {
                return Value::Null;
            };
            Value::UniqueIdentifier(Uuid::from_bytes_le(arr))
        }
        167 if body.len() >= 6 => Value::VarChar(decode_cp1252(&body[6..])),
        175 if body.len() >= 6 => Value::Char(decode_cp1252(&body[6..])),
        231 if body.len() >= 6 => Value::NVarChar(decode_utf16le(&body[6..])),
        239 if body.len() >= 6 => Value::NChar(decode_utf16le(&body[6..])),
        165 if body.len() >= 2 => Value::VarBinary(body[2..].to_vec()),
        173 if body.len() >= 2 => Value::Binary(body[2..].to_vec()),
        _ => return Value::Null,
    };

    Value::SqlVariant(Box::new(inner))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn roundtrips_all_supported_sql_variant_base_types() {
        let samples = vec![
            Value::Bit(true),
            Value::Bit(false),
            Value::TinyInt(255),
            Value::SmallInt(-32000),
            Value::Int(123456),
            Value::BigInt(9_876_543_210_123),
            Value::Float(12.3456789f64.to_bits()),
            Value::Money(1_234_567),
            Value::SmallMoney(-123_400),
            Value::Decimal(-123_456_789, 4),
            Value::Decimal(123_456_789_012_345_678_901_234_567_890, 10),
            Value::Date(NaiveDate::from_ymd_opt(2026, 4, 16).unwrap()),
            Value::Time(NaiveTime::from_hms_nano_opt(14, 35, 22, 123_456_700).unwrap()),
            Value::SmallDateTime(NaiveDateTime::new(
                NaiveDate::from_ymd_opt(2026, 4, 16).unwrap(),
                NaiveTime::from_hms_opt(14, 35, 0).unwrap(),
            )),
            Value::DateTime(NaiveDateTime::new(
                NaiveDate::from_ymd_opt(2026, 4, 16).unwrap(),
                NaiveTime::from_hms_milli_opt(14, 35, 22, 123).unwrap(),
            )),
            Value::DateTime2(NaiveDateTime::new(
                NaiveDate::from_ymd_opt(2026, 4, 16).unwrap(),
                NaiveTime::from_hms_nano_opt(14, 35, 22, 123_456_700).unwrap(),
            )),
            Value::DateTimeOffset("2026-04-16 14:35:22.1234567 +02:00".to_string()),
            Value::UniqueIdentifier(
                Uuid::parse_str("6F9619FF-8B86-D011-B42D-00C04FC964FF").unwrap(),
            ),
            Value::VarChar("café €100 — naïve".to_string()),
            Value::Char("abc   ".to_string()),
            Value::NVarChar("café 日本語 🚀".to_string()),
            Value::NChar("hi   ".to_string()),
            Value::VarBinary(vec![0xCA, 0xFE, 0xBA, 0xBE]),
            Value::Binary(vec![1, 2, 3, 4]),
        ];

        for sample in samples {
            let wrapped = Value::SqlVariant(Box::new(sample.clone()));
            let enc = encode_sql_variant(&wrapped).expect("encode variant");
            let dec = decode_sql_variant(&enc);
            assert_eq!(dec, wrapped, "roundtrip mismatch for {:?}", sample);
        }

        assert!(encode_sql_variant(&Value::Null).is_none());
        assert_eq!(decode_sql_variant(&[]), Value::Null);
        assert_eq!(decode_sql_variant(&[0xFF]), Value::Null);
    }

    #[test]
    fn decodes_live_sql_server_2022_sql_variant_binary_vectors() {
        // Exact bytes captured from live SQL Server 2022 ProbeP12.dbo.TVariant
        assert_eq!(
            decode_sql_variant(&hex("680101")),
            Value::SqlVariant(Box::new(Value::Bit(true)))
        );
        assert_eq!(
            decode_sql_variant(&hex("3b0100006040")),
            Value::SqlVariant(Box::new(Value::Float(3.5f64.to_bits())))
        );
        assert_eq!(
            decode_sql_variant(&hex("6a0112040015cd5b07")),
            Value::SqlVariant(Box::new(Value::Decimal(-123_456_789, 4)))
        );
        assert_eq!(
            decode_sql_variant(&hex("2b01038b8fb30289490b7800")),
            Value::SqlVariant(Box::new(Value::DateTimeOffset(
                "2026-04-16 14:35:22.123 +02:00".to_string()
            )))
        );
        assert_eq!(
            decode_sql_variant(&hex("a701140008d0003468656c6c6f")),
            Value::SqlVariant(Box::new(Value::VarChar("hello".to_string())))
        );
        assert_eq!(
            decode_sql_variant(&hex("e701280008d00034630061006600e90020003dd880de")),
            Value::SqlVariant(Box::new(Value::NVarChar("café 🚀".to_string())))
        );
        assert_eq!(
            decode_sql_variant(&hex("a5010a00cafebabe")),
            Value::SqlVariant(Box::new(Value::VarBinary(vec![0xCA, 0xFE, 0xBA, 0xBE])))
        );
    }
}

use super::packet::{PacketBuilder, PacketReader};
use std::borrow::Cow;
use std::io;
use tsql_lite_core::types::Value;

pub const INTNTYPE: u8 = 0x26;
pub const GUIDTYPE: u8 = 0x24;
pub const BITNTYPE: u8 = 0x68;
pub const FLTNTYPE: u8 = 0x6D;
pub const MONEYNTYPE: u8 = 0x6E;
pub const DECIMALNTYPE: u8 = 0x6A;
pub const NUMERICNTYPE: u8 = 0x6C;
pub const BIGVARCHARTYPE: u8 = 0xA7;
pub const BIGCHARTYPE: u8 = 0xAF;
pub const NVARCHARTYPE: u8 = 0xE7;
pub const NCHARTYPE: u8 = 0xEF;
pub const BIGBINARYTYPE: u8 = 0xAD;
pub const BIGVARBINARYTYPE: u8 = 0xA5;
pub const DATENTYPE: u8 = 0x28;
pub const TIMENTYPE: u8 = 0x29;
pub const DATETIME2NTYPE: u8 = 0x2A;
pub const DATETIMEOFFSETNTYPE: u8 = 0x2B;
pub const DATETIMNTYPE: u8 = 0x6F;
pub const XMLTYPE: u8 = 0xF1;

/// Default collation: Latin1_General_CI_AS (LCID=0x0409)
/// SQL_Latin1_General_CP1_CI_AS collation descriptor (`LCID=0x0409, Flags=0x00D0, SortId=0x34`).
pub const DEFAULT_COLLATION: [u8; 5] = [0x09, 0x04, 0xD0, 0x00, 0x34];

pub struct TypeInfo {
    pub tds_type: u8,
    pub length_prefix: Vec<u8>,
    pub collation: Option<[u8; 5]>,
    pub scale: Option<u8>,
    pub precision: Option<u8>,
    pub flags: u16,
}

impl TypeInfo {
    /// Returns true when this column uses MS-TDS Partially Length-Prefixed
    /// (PLP) framing (`VARCHAR(MAX)`, `NVARCHAR(MAX)`, `VARBINARY(MAX)`, `XML`).
    #[inline]
    pub fn is_plp(&self) -> bool {
        self.length_prefix == [0xFF, 0xFF]
    }
}

fn write_plp_bytes(b: &mut PacketBuilder, payload: &[u8]) {
    const CHUNK_SIZE: usize = 4_000;
    b.put_u64_le(payload.len() as u64);
    for chunk in payload.chunks(CHUNK_SIZE) {
        b.put_u32_le(chunk.len() as u32);
        b.put_bytes(chunk);
    }
    b.put_u32_le(0); // PLP_TERMINATOR
}

fn write_plp_utf16(b: &mut PacketBuilder, s: &str) {
    const CHUNK_UNITS: usize = 2_000; // 4,000 bytes
    let total_units = if s.is_ascii() {
        s.len()
    } else {
        s.encode_utf16().count()
    };
    b.put_u64_le((total_units * 2) as u64);
    if total_units == 0 {
        b.put_u32_le(0);
        return;
    }
    if s.is_ascii() {
        for chunk in s.as_bytes().chunks(CHUNK_UNITS) {
            b.put_u32_le((chunk.len() * 2) as u32);
            for &byte in chunk {
                b.put_u16_le(u16::from(byte));
            }
        }
    } else {
        let mut iter = s.encode_utf16();
        let mut remaining = total_units;
        while remaining > 0 {
            let take = remaining.min(CHUNK_UNITS);
            b.put_u32_le((take * 2) as u32);
            for unit in iter.by_ref().take(take) {
                b.put_u16_le(unit);
            }
            remaining -= take;
        }
    }
    b.put_u32_le(0); // PLP_TERMINATOR
}

fn truncate_str_chars(s: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    if s.len() <= max_chars {
        return s;
    }
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

fn value_as_str(value: &Value) -> Cow<'_, str> {
    match value {
        Value::Char(s) | Value::VarChar(s) | Value::NChar(s) | Value::NVarChar(s) => {
            Cow::Borrowed(s.as_str())
        }
        _ => Cow::Owned(value.to_string_value()),
    }
}

pub fn value_to_type_info(value: &Value) -> TypeInfo {
    match value {
        Value::Bit(_) => TypeInfo {
            tds_type: BITNTYPE,
            length_prefix: vec![0x01],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        Value::TinyInt(_) => TypeInfo {
            tds_type: INTNTYPE,
            length_prefix: vec![0x01],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        Value::SmallInt(_) => TypeInfo {
            tds_type: INTNTYPE,
            length_prefix: vec![0x02],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        Value::Int(_) => TypeInfo {
            tds_type: INTNTYPE,
            length_prefix: vec![0x04],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        Value::BigInt(_) => TypeInfo {
            tds_type: INTNTYPE,
            length_prefix: vec![0x08],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        Value::Float(_) => TypeInfo {
            tds_type: FLTNTYPE,
            length_prefix: vec![0x08],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        Value::Decimal(_, scale) => {
            let precision = 38;
            let len = 17;
            TypeInfo {
                tds_type: NUMERICNTYPE,
                length_prefix: vec![len],
                collation: None,
                scale: Some(*scale),
                precision: Some(precision),
                flags: 0x0001,
            }
        }
        Value::Money(_) => TypeInfo {
            tds_type: MONEYNTYPE,
            length_prefix: vec![0x08],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        Value::SmallMoney(_) => TypeInfo {
            tds_type: MONEYNTYPE,
            length_prefix: vec![0x04],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        Value::Char(_) | Value::VarChar(_) => TypeInfo {
            tds_type: BIGVARCHARTYPE,
            length_prefix: 8000u16.to_le_bytes().to_vec(),
            collation: Some(DEFAULT_COLLATION),
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        Value::NChar(_) | Value::NVarChar(_) => TypeInfo {
            tds_type: NVARCHARTYPE,
            length_prefix: 8000u16.to_le_bytes().to_vec(),
            collation: Some(DEFAULT_COLLATION),
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        Value::Binary(v) => {
            let len = v.len().max(1) as u16;
            TypeInfo {
                tds_type: BIGBINARYTYPE,
                length_prefix: len.to_le_bytes().to_vec(),
                collation: None,
                scale: None,
                precision: None,
                flags: 0x0001,
            }
        }
        Value::VarBinary(v) => {
            let len = v.len().max(1) as u16;
            TypeInfo {
                tds_type: BIGVARBINARYTYPE,
                length_prefix: len.to_le_bytes().to_vec(),
                collation: None,
                scale: None,
                precision: None,
                flags: 0x0001,
            }
        }
        Value::Date(_) => TypeInfo {
            tds_type: DATENTYPE,
            length_prefix: vec![],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        Value::Time(_) => TypeInfo {
            tds_type: TIMENTYPE,
            length_prefix: vec![],
            collation: None,
            scale: Some(7),
            precision: None,
            flags: 0x0001,
        },
        Value::DateTime(_) | Value::SmallDateTime(_) => TypeInfo {
            tds_type: DATETIMNTYPE,
            length_prefix: vec![0x08],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        Value::DateTime2(_) => TypeInfo {
            tds_type: DATETIME2NTYPE,
            length_prefix: vec![],
            collation: None,
            scale: Some(7),
            precision: None,
            flags: 0x0001,
        },
        Value::DateTimeOffset(_) => TypeInfo {
            tds_type: DATETIMEOFFSETNTYPE,
            length_prefix: vec![],
            collation: None,
            scale: Some(7),
            precision: None,
            flags: 0x0001,
        },
        Value::UniqueIdentifier(_) => TypeInfo {
            tds_type: GUIDTYPE,
            length_prefix: vec![0x10],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        Value::Null | Value::SqlVariant(_) | Value::Vector(_) => TypeInfo {
            tds_type: NVARCHARTYPE,
            length_prefix: 510u16.to_le_bytes().to_vec(),
            collation: Some(DEFAULT_COLLATION),
            scale: None,
            precision: None,
            flags: 0x0001,
        },
    }
}

pub fn value_to_wire_bytes(value: &Value, ti: &TypeInfo) -> Vec<u8> {
    let mut b = PacketBuilder::new();
    write_value_wire_bytes(&mut b, value, ti);
    b.into_vec()
}

pub fn write_value_wire_bytes(b: &mut PacketBuilder, value: &Value, ti: &TypeInfo) {
    write_value_wire_bytes_inner(b, value, ti, None);
}

pub fn write_value_wire_bytes_with_textsize(
    b: &mut PacketBuilder,
    value: &Value,
    ti: &TypeInfo,
    textsize: usize,
) {
    write_value_wire_bytes_inner(b, value, ti, Some(textsize));
}

fn write_value_wire_bytes_inner(
    b: &mut PacketBuilder,
    value: &Value,
    ti: &TypeInfo,
    textsize: Option<usize>,
) {
    if value.is_null() {
        if ti.is_plp() || ti.tds_type == XMLTYPE {
            b.put_u64_le(0xFFFF_FFFF_FFFF_FFFF);
            return;
        }
        match ti.tds_type {
            BIGVARCHARTYPE | BIGCHARTYPE | NVARCHARTYPE | NCHARTYPE | BIGVARBINARYTYPE
            | BIGBINARYTYPE => {
                b.put_bytes(&[0xFF, 0xFF]);
            }
            _ => {
                b.put_u8(0x00);
            }
        }
        return;
    }

    match ti.tds_type {
        BITNTYPE => {
            let bit = match value {
                Value::Bit(v) => *v,
                _ => value.to_integer_i64().unwrap_or(0) != 0,
            };
            b.put_bytes(&[0x01, if bit { 0x01 } else { 0x00 }]);
        }
        INTNTYPE => {
            let len = ti.length_prefix[0];
            b.put_u8(len);
            let v = value.to_integer_i64().unwrap_or(0);
            match len {
                1 => {
                    b.put_u8(v as u8);
                }
                2 => {
                    b.put_bytes(&(v as i16).to_le_bytes());
                }
                4 => {
                    b.put_i32_le(v as i32);
                }
                8 => {
                    b.put_i64_le(v);
                }
                _ => {}
            }
        }
        FLTNTYPE => {
            let len = ti.length_prefix[0];
            b.put_u8(len);
            let f = match value {
                Value::Float(bits) => f64::from_bits(*bits),
                _ => value.to_integer_i64().unwrap_or(0) as f64,
            };
            match len {
                4 => {
                    b.put_bytes(&(f as f32).to_le_bytes());
                }
                8 => {
                    b.put_bytes(&f.to_le_bytes());
                }
                _ => {}
            }
        }
        NUMERICNTYPE | DECIMALNTYPE => {
            let len = ti.length_prefix[0];
            b.put_u8(len);
            let target_scale = ti.scale.unwrap_or(0);
            let raw = match value {
                Value::Decimal(r, s) => {
                    if *s == target_scale {
                        *r
                    } else if target_scale > *s {
                        r.saturating_mul(10i128.pow((target_scale - *s) as u32))
                    } else {
                        *r / 10i128.pow((*s - target_scale) as u32)
                    }
                }
                _ => value.to_integer_i64().unwrap_or(0) as i128 * 10i128.pow(target_scale as u32),
            };
            let negative = raw < 0;
            let abs_val = raw.unsigned_abs();
            b.put_u8(if negative { 0x00 } else { 0x01 });
            let limb_count = (len - 1) / 4;
            for i in 0..limb_count {
                let shift = (i as u32) * 32;
                let limb = ((abs_val >> shift) & 0xFFFFFFFF) as u32;
                b.put_u32_le(limb);
            }
        }
        MONEYNTYPE => {
            let len = ti.length_prefix[0];
            b.put_u8(len);
            let m = match value {
                Value::Money(v) => *v,
                Value::SmallMoney(v) => *v as i128,
                Value::Decimal(r, s) => {
                    if *s == 4 {
                        *r
                    } else if *s < 4 {
                        r.saturating_mul(10i128.pow((4 - *s) as u32))
                    } else {
                        *r / 10i128.pow((*s - 4) as u32)
                    }
                }
                _ => value.to_integer_i64().unwrap_or(0) as i128 * 10000,
            };
            match len {
                4 => {
                    b.put_i32_le(m as i32);
                }
                8 => {
                    // MS-TDS 8-byte MONEY encodes high 32 bits FIRST, then low 32 bits (both LE).
                    let val64 = m as i64;
                    let high = (val64 >> 32) as i32;
                    let low = val64 as u32;
                    b.put_i32_le(high);
                    b.put_u32_le(low);
                }
                _ => {}
            }
        }
        BIGVARCHARTYPE | BIGCHARTYPE | NVARCHARTYPE | NCHARTYPE => {
            let s_cow = value_as_str(value);
            let s = match (value, ti.tds_type, textsize) {
                (Value::Char(_), BIGCHARTYPE, Some(ts))
                | (Value::VarChar(_), BIGVARCHARTYPE, Some(ts)) => {
                    truncate_str_chars(s_cow.as_ref(), ts)
                }
                (Value::NChar(_), NCHARTYPE, Some(ts))
                | (Value::NVarChar(_), NVARCHARTYPE, Some(ts)) => {
                    truncate_str_chars(s_cow.as_ref(), ts / 2)
                }
                _ => s_cow.as_ref(),
            };
            let is_unicode = ti.tds_type == NVARCHARTYPE || ti.tds_type == NCHARTYPE;
            if is_unicode {
                if ti.is_plp() {
                    write_plp_utf16(b, s);
                } else if s.is_ascii() {
                    let bytes = s.as_bytes();
                    let take = bytes.len().min(4000);
                    b.put_u16_le((take * 2) as u16);
                    for &byte in &bytes[..take] {
                        b.put_u16_le(u16::from(byte));
                    }
                } else {
                    let len_pos = b.len();
                    b.put_u16_le(0);
                    let mut written_bytes: usize = 0;
                    for unit in s.encode_utf16().take(4000) {
                        b.put_u16_le(unit);
                        written_bytes += 2;
                    }
                    b.patch_u16_le(len_pos, written_bytes as u16);
                }
            } else {
                let bytes = s.as_bytes();
                if ti.is_plp() {
                    write_plp_bytes(b, bytes);
                } else {
                    let slice = &bytes[..bytes.len().min(8000)];
                    b.put_u16_le(slice.len() as u16);
                    b.put_bytes(slice);
                }
            }
        }
        BIGVARBINARYTYPE | BIGBINARYTYPE => {
            let owned_fallback;
            let raw_bytes: &[u8] = match value {
                Value::Binary(v) | Value::VarBinary(v) => v.as_slice(),
                _ => {
                    owned_fallback = value.to_string_value();
                    owned_fallback.as_bytes()
                }
            };
            let bytes = match (value, ti.tds_type, textsize) {
                (Value::Binary(_), BIGBINARYTYPE, Some(ts))
                | (Value::VarBinary(_), BIGVARBINARYTYPE, Some(ts)) => {
                    &raw_bytes[..raw_bytes.len().min(ts)]
                }
                _ => raw_bytes,
            };
            if ti.is_plp() {
                write_plp_bytes(b, bytes);
            } else {
                let slice = &bytes[..bytes.len().min(8000)];
                b.put_u16_le(slice.len() as u16);
                b.put_bytes(slice);
            }
        }
        DATENTYPE => {
            let s = value.to_string_value();
            let days = parse_date_to_days_since_0001(&s);
            b.put_u8(0x03);
            b.put_bytes(&days.to_le_bytes()[..3]);
        }
        TIMENTYPE => {
            let s = value.to_string_value();
            let ticks = parse_time_to_ticks(&s);
            b.put_u8(0x05);
            b.put_bytes(&ticks.to_le_bytes()[..5]);
        }
        DATETIMNTYPE => {
            let s = value.to_string_value();
            let (days, ticks) = parse_datetime(&s);
            b.put_u8(0x08);
            b.put_i32_le(days);
            b.put_u32_le(ticks);
        }
        DATETIME2NTYPE => {
            let s = value.to_string_value();
            let (days, ticks) = parse_datetime2(&s);
            b.put_u8(0x08);
            b.put_bytes(&ticks.to_le_bytes()[..5]);
            b.put_bytes(&days.to_le_bytes()[..3]);
        }
        DATETIMEOFFSETNTYPE => {
            let s = value.to_string_value();
            let (utc_days, utc_ticks, offset_min) = parse_datetimeoffset_utc(&s);
            b.put_u8(0x0A);
            b.put_bytes(&utc_ticks.to_le_bytes()[..5]);
            b.put_bytes(&utc_days.to_le_bytes()[..3]);
            b.put_bytes(&offset_min.to_le_bytes());
        }
        XMLTYPE => {
            let s = value_as_str(value);
            write_plp_utf16(b, s.as_ref());
        }
        GUIDTYPE => {
            let bytes = match value {
                Value::UniqueIdentifier(u) => u.to_bytes_le(),
                _ => parse_guid(&value.to_string_value()),
            };
            b.put_u8(0x10);
            b.put_bytes(&bytes);
        }
        _ => {
            b.put_u8(0x00);
        }
    }
}

fn parse_date_to_days_since_0001(s: &str) -> u32 {
    let date_part = s.split([' ', 'T']).next().unwrap_or(s);
    let parts: Vec<&str> = date_part.split('-').collect();
    if parts.len() < 3 {
        return 0;
    }
    let y: i32 = parts[0].parse().unwrap_or(1);
    let m: i32 = parts[1].parse().unwrap_or(1);
    let d: i32 = parts[2].parse().unwrap_or(1);

    let total_days = date_to_days(y, m, d);
    let base_days = date_to_days(1, 1, 1);
    (total_days - base_days).max(0) as u32
}

fn parse_date_to_days_since_1900(s: &str) -> i32 {
    let date_part = s.split([' ', 'T']).next().unwrap_or(s);
    let parts: Vec<&str> = date_part.split('-').collect();
    if parts.len() < 3 {
        return 0;
    }
    let y: i32 = parts[0].parse().unwrap_or(1900);
    let m: i32 = parts[1].parse().unwrap_or(1);
    let d: i32 = parts[2].parse().unwrap_or(1);

    let total_days = date_to_days(y, m, d);
    let base_days = date_to_days(1900, 1, 1);
    total_days - base_days
}

fn date_to_days(y: i32, m: i32, d: i32) -> i32 {
    let a = (14 - m) / 12;
    let yy = y + 4800 - a;
    let mm = m + 12 * a - 3;
    d + (153 * mm + 2) / 5 + 365 * yy + yy / 4 - yy / 100 + yy / 400 - 32045
}

fn parse_time_to_ticks(s: &str) -> u64 {
    let main_frac: Vec<&str> = s.split('.').collect();
    let parts: Vec<&str> = main_frac[0].split(':').collect();
    if parts.len() < 3 {
        return 0;
    }
    let h: u64 = parts[0].parse().unwrap_or(0);
    let mi: u64 = parts[1].parse().unwrap_or(0);
    let sec: u64 = parts[2].parse().unwrap_or(0);

    let mut ticks = h * 3600 + mi * 60 + sec;
    ticks *= 10_000_000;

    if main_frac.len() > 1 {
        let frac_str: String = main_frac[1]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .take(7)
            .collect();
        if !frac_str.is_empty() {
            let frac: u64 = frac_str.parse().unwrap_or(0);
            let scale_factor = 10u64.pow(7 - frac_str.len() as u32);
            ticks += frac * scale_factor;
        }
    }

    ticks
}

fn parse_datetime(s: &str) -> (i32, u32) {
    let parts: Vec<&str> = s.split([' ', 'T']).collect();
    if parts.is_empty() {
        return (0, 0);
    }
    let days = parse_date_to_days_since_1900(parts[0]);

    if parts.len() < 2 {
        return (days, 0);
    }

    let time_part = parts[1];
    let main_frac: Vec<&str> = time_part.split('.').collect();
    let hms: Vec<&str> = main_frac[0].split(':').collect();
    if hms.len() < 3 {
        return (days, 0);
    }
    let h: u32 = hms[0].parse().unwrap_or(0);
    let m: u32 = hms[1].parse().unwrap_or(0);
    let sec: u32 = hms[2].parse().unwrap_or(0);

    let mut ticks = (h * 3600 + m * 60 + sec) * 300;

    if main_frac.len() > 1 {
        let digits: String = main_frac[1]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .take(3)
            .collect();
        if !digits.is_empty() {
            let ms: u32 = match digits.len() {
                1 => digits.parse::<u32>().unwrap_or(0) * 100,
                2 => digits.parse::<u32>().unwrap_or(0) * 10,
                _ => digits.parse::<u32>().unwrap_or(0),
            };
            ticks += (ms * 300 + 500) / 1000;
        }
    }

    (days, ticks)
}

fn parse_datetime2(s: &str) -> (u32, u64) {
    let parts: Vec<&str> = s.split([' ', 'T']).collect();
    if parts.is_empty() {
        return (0, 0);
    }
    let days = parse_date_to_days_since_0001(parts[0]);

    if parts.len() < 2 {
        return (days, 0);
    }

    let ticks = parse_time_to_ticks(parts[1]);
    (days, ticks)
}

fn parse_datetimeoffset_utc(s: &str) -> (u32, u64, i16) {
    let trimmed = s.trim();
    let (dt_part, offset_min): (&str, i16) = if let Some(stripped) = trimmed
        .strip_suffix('Z')
        .or_else(|| trimmed.strip_suffix('z'))
    {
        (stripped.trim(), 0)
    } else if trimmed.len() >= 6 {
        let tail = &trimmed[trimmed.len() - 6..];
        let b = tail.as_bytes();
        if (b[0] == b'+' || b[0] == b'-') && b[3] == b':' {
            let h = tail[1..3].parse::<i16>().unwrap_or(0);
            let m = tail[4..6].parse::<i16>().unwrap_or(0);
            let mins = h * 60 + m;
            let signed = if b[0] == b'-' { -mins } else { mins };
            (trimmed[..trimmed.len() - 6].trim(), signed)
        } else {
            (trimmed, 0)
        }
    } else {
        (trimmed, 0)
    };

    let (local_days, local_ticks) = parse_datetime2(dt_part);
    const TICKS_PER_DAY: i128 = 86_400 * 10_000_000;
    let total_local: i128 = (local_days as i128) * TICKS_PER_DAY + (local_ticks as i128);
    // MS-TDS stores DATETIMEOFFSET in UTC: utc = local - offset
    let total_utc = total_local - (offset_min as i128) * 60 * 10_000_000;
    let utc_days = total_utc.div_euclid(TICKS_PER_DAY).max(0) as u32;
    let utc_ticks = total_utc.rem_euclid(TICKS_PER_DAY) as u64;
    (utc_days, utc_ticks, offset_min)
}

fn parse_guid(s: &str) -> [u8; 16] {
    let hex: String = s.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() < 32 {
        return [0u8; 16];
    }
    let mut bytes = [0u8; 16];
    for i in 0..16 {
        let byte_str = &hex[i * 2..i * 2 + 2];
        bytes[i] = u8::from_str_radix(byte_str, 16).unwrap_or(0);
    }

    let mut result = [0u8; 16];
    result[0..4].copy_from_slice(&bytes[0..4].iter().rev().cloned().collect::<Vec<_>>());
    result[4..6].copy_from_slice(&bytes[4..6].iter().rev().cloned().collect::<Vec<_>>());
    result[6..8].copy_from_slice(&bytes[6..8].iter().rev().cloned().collect::<Vec<_>>());
    result[8..16].copy_from_slice(&bytes[8..16]);
    result
}

pub fn runtime_type_to_tds(ty: &tsql_lite_core::types::DataType) -> TypeInfo {
    match ty {
        tsql_lite_core::types::DataType::Bit => TypeInfo {
            tds_type: BITNTYPE,
            length_prefix: vec![0x01],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::TinyInt => TypeInfo {
            tds_type: INTNTYPE,
            length_prefix: vec![0x01],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::SmallInt => TypeInfo {
            tds_type: INTNTYPE,
            length_prefix: vec![0x02],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::Int => TypeInfo {
            tds_type: INTNTYPE,
            length_prefix: vec![0x04],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::BigInt => TypeInfo {
            tds_type: INTNTYPE,
            length_prefix: vec![0x08],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::Float => TypeInfo {
            tds_type: FLTNTYPE,
            length_prefix: vec![0x08],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::Decimal { precision, scale } => {
            let len = if *precision <= 9 {
                5
            } else if *precision <= 19 {
                9
            } else if *precision <= 28 {
                13
            } else {
                17
            };
            TypeInfo {
                tds_type: NUMERICNTYPE,
                length_prefix: vec![len],
                collation: None,
                scale: Some(*scale),
                precision: Some(*precision),
                flags: 0x0001,
            }
        }
        tsql_lite_core::types::DataType::Money => TypeInfo {
            tds_type: MONEYNTYPE,
            length_prefix: vec![0x08],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::SmallMoney => TypeInfo {
            tds_type: MONEYNTYPE,
            length_prefix: vec![0x04],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::Char { len } => TypeInfo {
            tds_type: BIGCHARTYPE,
            length_prefix: len.to_le_bytes().to_vec(),
            collation: Some(DEFAULT_COLLATION),
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::VarChar { max_len } => TypeInfo {
            tds_type: BIGVARCHARTYPE,
            length_prefix: if *max_len == 0 || *max_len > 8000 {
                vec![0xFF, 0xFF]
            } else {
                max_len.to_le_bytes().to_vec()
            },
            collation: Some(DEFAULT_COLLATION),
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::NChar { len } => TypeInfo {
            tds_type: NCHARTYPE,
            length_prefix: (len.saturating_mul(2).min(8000)).to_le_bytes().to_vec(),
            collation: Some(DEFAULT_COLLATION),
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::NVarChar { max_len } => TypeInfo {
            tds_type: NVARCHARTYPE,
            length_prefix: if *max_len == 0 || *max_len > 4000 {
                vec![0xFF, 0xFF]
            } else {
                (max_len * 2).to_le_bytes().to_vec()
            },
            collation: Some(DEFAULT_COLLATION),
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::Binary { len } => TypeInfo {
            tds_type: BIGBINARYTYPE,
            length_prefix: len.to_le_bytes().to_vec(),
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::VarBinary { max_len } => TypeInfo {
            tds_type: BIGVARBINARYTYPE,
            length_prefix: if *max_len == 0 || *max_len > 8000 {
                vec![0xFF, 0xFF]
            } else {
                max_len.to_le_bytes().to_vec()
            },
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::Date => TypeInfo {
            tds_type: DATENTYPE,
            length_prefix: vec![],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::Time => TypeInfo {
            tds_type: TIMENTYPE,
            length_prefix: vec![],
            collation: None,
            scale: Some(7),
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::DateTime | tsql_lite_core::types::DataType::SmallDateTime => {
            TypeInfo {
                tds_type: DATETIMNTYPE,
                length_prefix: vec![0x08],
                collation: None,
                scale: None,
                precision: None,
                flags: 0x0001,
            }
        }
        tsql_lite_core::types::DataType::DateTime2 => TypeInfo {
            tds_type: DATETIME2NTYPE,
            length_prefix: vec![],
            collation: None,
            scale: Some(7),
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::DateTimeOffset => TypeInfo {
            tds_type: DATETIMEOFFSETNTYPE,
            length_prefix: vec![],
            collation: None,
            scale: Some(7),
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::UniqueIdentifier => TypeInfo {
            tds_type: GUIDTYPE,
            length_prefix: vec![0x10],
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::Vector { .. } => TypeInfo {
            tds_type: NVARCHARTYPE,
            length_prefix: 510u16.to_le_bytes().to_vec(),
            collation: Some(DEFAULT_COLLATION),
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::SqlVariant => TypeInfo {
            tds_type: NVARCHARTYPE,
            length_prefix: 510u16.to_le_bytes().to_vec(),
            collation: Some(DEFAULT_COLLATION),
            scale: None,
            precision: None,
            flags: 0x0001,
        },
        tsql_lite_core::types::DataType::Xml => TypeInfo {
            tds_type: XMLTYPE,
            length_prefix: vec![0x00], // SCHEMA_PRESENT = 0
            collation: None,
            scale: None,
            precision: None,
            flags: 0x0001,
        },
    }
}

pub fn infer_column_types(columns: &[String], rows: &[Vec<Value>]) -> Vec<TypeInfo> {
    columns
        .iter()
        .enumerate()
        .map(|(col_idx, _col_name)| {
            for row in rows {
                if col_idx < row.len() && !row[col_idx].is_null() {
                    return value_to_type_info(&row[col_idx]);
                }
            }
            TypeInfo {
                tds_type: NVARCHARTYPE,
                length_prefix: 510u16.to_le_bytes().to_vec(),
                collation: Some(DEFAULT_COLLATION),
                scale: None,
                precision: None,
                flags: 0x0001,
            }
        })
        .collect()
}

pub fn read_type_info(reader: &mut PacketReader) -> io::Result<TypeInfo> {
    let tds_type = reader.read_u8()?;
    let mut length_prefix = Vec::new();
    let mut scale = None;
    let mut precision = None;
    let mut collation = None;

    match tds_type {
        0x26 | 0x68 | 0x6D | 0x6E | 0x6F | 0x24 => {
            length_prefix.push(reader.read_u8()?);
        }
        0x28 => {} // DATENTYPE has no extra TYPE_INFO bytes
        0x29..=0x2B => {
            let s = reader.read_u8()?;
            scale = Some(s);
        }
        0x6A | 0x6C => {
            length_prefix.push(reader.read_u8()?);
            precision = Some(reader.read_u8()?);
            scale = Some(reader.read_u8()?);
        }
        0xA7 | 0xAF | 0xE7 | 0xEF | 0xA5 | 0xAD => {
            length_prefix.extend_from_slice(reader.read_bytes(2)?);
            if matches!(tds_type, 0xA7 | 0xAF | 0xE7 | 0xEF) {
                let mut coll = [0u8; 5];
                coll.copy_from_slice(reader.read_bytes(5)?);
                collation = Some(coll);
            }
        }
        _ => {
            // Fix-length types
            match tds_type {
                0x30 | 0x32 | 0x34 | 0x38 | 0x3B | 0x3C | 0x3D | 0x3E | 0x7A | 0x7F => {}
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("Unsupported TDS type: 0x{:02X}", tds_type),
                    ))
                }
            }
        }
    }

    Ok(TypeInfo {
        tds_type,
        length_prefix,
        collation,
        scale,
        precision,
        flags: 0,
    })
}

pub fn read_value(reader: &mut PacketReader, ti: &TypeInfo) -> io::Result<Value> {
    match ti.tds_type {
        INTNTYPE => {
            let len = reader.read_u8()?;
            match len {
                0 => Ok(Value::Null),
                1 => Ok(Value::TinyInt(reader.read_u8()?)),
                2 => Ok(Value::SmallInt(reader.read_u16_le()? as i16)),
                4 => Ok(Value::Int(reader.read_u32_le()? as i32)),
                8 => Ok(Value::BigInt(reader.read_u64_le()? as i64)),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Invalid INTN length: {}", len),
                )),
            }
        }
        BITNTYPE => {
            let len = reader.read_u8()?;
            match len {
                0 => Ok(Value::Null),
                1 => Ok(Value::Bit(reader.read_u8()? != 0)),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Invalid BITN length: {}", len),
                )),
            }
        }
        NVARCHARTYPE | NCHARTYPE => {
            if ti.is_plp() {
                return match read_bulk_plp(reader)? {
                    Some(bytes) => {
                        let u16s: Vec<u16> = bytes
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|&c| u16::from_le_bytes(c))
                            .collect();
                        Ok(Value::NVarChar(String::from_utf16_lossy(&u16s)))
                    }
                    None => Ok(Value::Null),
                };
            }
            let len = reader.read_u16_le()?;
            if len == 0xFFFF {
                Ok(Value::Null)
            } else {
                Ok(Value::NVarChar(reader.read_utf16le(len as usize / 2)?))
            }
        }
        BIGVARCHARTYPE | BIGCHARTYPE => {
            if ti.is_plp() {
                return match read_bulk_plp(reader)? {
                    Some(bytes) => Ok(Value::VarChar(String::from_utf8_lossy(&bytes).into_owned())),
                    None => Ok(Value::Null),
                };
            }
            let len = reader.read_u16_le()?;
            if len == 0xFFFF {
                Ok(Value::Null)
            } else {
                let bytes = reader.read_bytes(len as usize)?;
                Ok(Value::VarChar(String::from_utf8_lossy(bytes).into_owned()))
            }
        }
        BIGVARBINARYTYPE | BIGBINARYTYPE => {
            if ti.is_plp() {
                return match read_bulk_plp(reader)? {
                    Some(bytes) => Ok(Value::VarBinary(bytes)),
                    None => Ok(Value::Null),
                };
            }
            let len = reader.read_u16_le()?;
            if len == 0xFFFF {
                Ok(Value::Null)
            } else {
                Ok(Value::VarBinary(reader.read_bytes(len as usize)?.to_vec()))
            }
        }
        DECIMALNTYPE | NUMERICNTYPE => {
            let len = reader.read_u8()? as usize;
            if len == 0 {
                return Ok(Value::Null);
            }
            // In BULK_LOAD (0x07), SqlClient writes `col.length` (e.g. 5/9/13/17) as the
            // length prefix byte followed by the full 17-byte SqlDecimal payload (1 sign + 4*u32).
            let wire_len = if reader.remaining() >= 17 && len < 17 {
                17
            } else {
                len
            };
            let bytes = reader.read_bytes(wire_len)?;
            let sign = bytes[0];
            let mut val: i128 = 0;
            for i in (1..bytes.len()).rev() {
                val = (val << 8) | bytes[i] as i128;
            }
            if sign == 0 {
                val = -val;
            }
            Ok(Value::Decimal(val, ti.scale.unwrap_or(0)))
        }
        FLTNTYPE => {
            let len = reader.read_u8()? as usize;
            match len {
                0 => Ok(Value::Null),
                4 => {
                    let b = reader.read_bytes(4)?;
                    let f = f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64;
                    Ok(Value::Float(f.to_bits()))
                }
                8 => {
                    let b = reader.read_bytes(8)?;
                    let f = f64::from_le_bytes(b.try_into().unwrap_or([0u8; 8]));
                    Ok(Value::Float(f.to_bits()))
                }
                _ => Ok(Value::Null),
            }
        }
        MONEYNTYPE => {
            let len = reader.read_u8()? as usize;
            if len == 0 {
                return Ok(Value::Null);
            }
            let b = reader.read_bytes(len)?;
            match super::rpc::temporal::decode_money_bytes(b) {
                Some(v) => Ok(Value::Money(v)),
                None => Ok(Value::Null),
            }
        }
        DATENTYPE => {
            let len = reader.read_u8()? as usize;
            if len == 0 {
                return Ok(Value::Null);
            }
            let b = reader.read_bytes(len)?;
            Ok(super::rpc::temporal::decode_date_bytes(b)
                .map(Value::VarChar)
                .unwrap_or(Value::Null))
        }
        TIMENTYPE => {
            let len = reader.read_u8()? as usize;
            if len == 0 {
                return Ok(Value::Null);
            }
            let b = reader.read_bytes(len)?;
            Ok(
                super::rpc::temporal::decode_time_bytes(b, ti.scale.unwrap_or(7))
                    .map(Value::VarChar)
                    .unwrap_or(Value::Null),
            )
        }
        DATETIME2NTYPE => {
            let len = reader.read_u8()? as usize;
            if len == 0 {
                return Ok(Value::Null);
            }
            let b = reader.read_bytes(len)?;
            Ok(
                super::rpc::temporal::decode_datetime2_bytes(b, ti.scale.unwrap_or(7))
                    .map(Value::VarChar)
                    .unwrap_or(Value::Null),
            )
        }
        0x2B => {
            let len = reader.read_u8()? as usize;
            if len == 0 {
                return Ok(Value::Null);
            }
            let b = reader.read_bytes(len)?;
            Ok(
                super::rpc::temporal::decode_datetimeoffset_bytes(b, ti.scale.unwrap_or(7))
                    .map(Value::DateTimeOffset)
                    .unwrap_or(Value::Null),
            )
        }
        DATETIMNTYPE => {
            let len = reader.read_u8()? as usize;
            if len == 0 {
                return Ok(Value::Null);
            }
            let b = reader.read_bytes(len)?;
            Ok(super::rpc::temporal::decode_datetime_bytes(b)
                .map(Value::VarChar)
                .unwrap_or(Value::Null))
        }
        GUIDTYPE => {
            let len = reader.read_u8()? as usize;
            if len < 16 {
                return Ok(Value::Null);
            }
            let b = reader.read_bytes(len)?;
            let s = format!(
                "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
                b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
            );
            Ok(Value::VarChar(s))
        }
        0x30 => Ok(Value::TinyInt(reader.read_u8()?)),
        0x32 => Ok(Value::Bit(reader.read_u8()? != 0)),
        0x34 => Ok(Value::SmallInt(reader.read_u16_le()? as i16)),
        0x38 => Ok(Value::Int(reader.read_u32_le()? as i32)),
        0x3B => {
            let b = reader.read_bytes(4)?;
            let f = f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64;
            Ok(Value::Float(f.to_bits()))
        }
        0x3E => {
            let b = reader.read_bytes(8)?;
            let f = f64::from_le_bytes(b.try_into().unwrap_or([0u8; 8]));
            Ok(Value::Float(f.to_bits()))
        }
        0x7F => Ok(Value::BigInt(reader.read_u64_le()? as i64)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Unsupported TDS type for bulk read: 0x{:02X}", ti.tds_type),
        )),
    }
}

fn read_bulk_plp(reader: &mut PacketReader) -> io::Result<Option<Vec<u8>>> {
    let total = reader.read_u64_le()?;
    if total == u64::MAX {
        return Ok(None);
    }
    let mut out = Vec::new();
    loop {
        let chunk_len = reader.read_u32_le()? as usize;
        if chunk_len == 0 {
            break;
        }
        out.extend_from_slice(reader.read_bytes(chunk_len)?);
    }
    Ok(Some(out))
}

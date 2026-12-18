//! Clean-room SQL Server `PRIMARY_RECORD`, `TEXT_MIX` LOB, and 8KB data page encoder.
//!
//! Exact inverse of [`super::mdf`]: encodes `tsql-lite` [`ColumnDef`] schemas and
//! [`Value`] rows into binary SQL Server MDF records and 8KB leaf data pages.

use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike};

use crate::catalog::ColumnDef;
use crate::types::{DataType, Value};

use super::mdf::{sql_time_byte_len, MDF_HEADER_SIZE, MDF_PAGE_SIZE};
use super::mdf_alloc::{pfs_fullness_code, MdfFileImage, PFS_ALLOCATED_UNIFORM};
use super::mdf_checksum::{
    apply_mdf_page_checksum, write_mdf_page_header, MdfPageHeaderSpec, MDF_FLAG_CHECKSUM,
};
use super::tsql_export::encode_cp1252;

/// SQL Server `SQL_Latin1_General_CP1_CI_AS` collation ID used in `syscolpars` and `sysrscols`.
pub const DEFAULT_SQL_COLLATION_ID: u32 = 0x3400_D008;

/// Physical SQL Server type metadata for one user table column, matching `syscolpars` and `sysrscols`.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct MdfColumnLayout {
    pub colid: i32,
    pub xtype: u8,
    pub length: i16,
    pub prec: u8,
    pub scale: u8,
    pub collation_id: u32,
    pub max_in_row: i16,
    pub is_var: bool,
    pub is_max: bool,
    /// Packed `ti` column in `sys.sysrscols`.
    pub rscols_ti: u32,
    /// Leaf record offset: positive byte offset for fixed columns (`4, 8, ...`),
    /// negative 1-based index (`-1, -2, ...`) for variable-length columns.
    pub leaf_offset: i16,
    /// Bit index (`0..8`) for packed `BIT` columns (`xtype == 104`).
    pub bit_pos: u16,
}

/// Compute the SQL Server physical storage layout (`syscolpars` + `sysrscols`) for `columns`.
#[allow(dead_code)]
pub fn compute_table_column_layouts(columns: &[ColumnDef]) -> (Vec<MdfColumnLayout>, u16) {
    let mut layouts = Vec::with_capacity(columns.len());
    let mut fixed_cursor: usize = 4; // 4-byte PRIMARY_RECORD header (statusA, statusB, fixedEnd)
    let mut bit_byte_off: Option<usize> = None;
    let mut bit_idx: u16 = 0;
    let mut var_ord: i16 = 0;

    for (i, col) in columns.iter().enumerate() {
        let colid = (i + 1) as i32;
        let (xtype, length, prec, scale, collation_id, max_in_row, is_var, is_max, fixed_width, rscols_ti) =
            if col.is_rowversion {
                (189u8, 8i16, 0u8, 0u8, 0u32, 8i16, false, false, Some(8usize), 189u32)
            } else {
            match &col.data_type {
                DataType::TinyInt => (48u8, 1i16, 3u8, 0u8, 0u32, 1i16, false, false, Some(1usize), 48u32),
                DataType::SmallInt => (52, 2, 5, 0, 0, 2, false, false, Some(2), 52),
                DataType::Int => (56, 4, 10, 0, 0, 4, false, false, Some(4), 56),
                DataType::BigInt => (127, 8, 19, 0, 0, 8, false, false, Some(8), 127),
                DataType::Bit => (104, 1, 1, 0, 0, 1, false, false, Some(0), 104),
                DataType::Float => (62, 8, 53, 0, 0, 8, false, false, Some(8), 62),
                DataType::Money => (60, 8, 19, 4, 0, 8, false, false, Some(8), 60),
                DataType::SmallMoney => (122, 4, 10, 4, 0, 4, false, false, Some(4), 122),
                DataType::Decimal { precision, scale } => {
                    let p = (*precision).clamp(1, 38);
                    let s = (*scale).min(p);
                    let flen = match p {
                        1..=9 => 5usize,
                        10..=19 => 9,
                        20..=28 => 13,
                        _ => 17,
                    };
                    let ti = 106u32 | ((p as u32) << 8) | ((s as u32) << 16);
                    (106, flen as i16, p, s, 0, flen as i16, false, false, Some(flen), ti)
                }
                DataType::Date => (40, 3, 10, 0, 0, 3, false, false, Some(3), 40),
                DataType::Time => {
                    let sc = 7u8;
                    let flen = sql_time_byte_len(sc);
                    let ti = 41u32 | ((sc as u32) << 8);
                    (41, flen as i16, 16, sc, 0, flen as i16, false, false, Some(flen), ti)
                }
                DataType::SmallDateTime => (58, 4, 16, 0, 0, 4, false, false, Some(4), 58),
                DataType::DateTime => (61, 8, 23, 3, 0, 8, false, false, Some(8), 61),
                DataType::DateTime2 => {
                    let sc = 7u8;
                    let flen = sql_time_byte_len(sc) + 3;
                    let ti = 42u32 | ((sc as u32) << 8);
                    (42, flen as i16, 27, sc, 0, flen as i16, false, false, Some(flen), ti)
                }
                DataType::DateTimeOffset => {
                    let sc = 7u8;
                    let flen = sql_time_byte_len(sc) + 5;
                    let ti = 43u32 | ((sc as u32) << 8);
                    (43, flen as i16, 34, sc, 0, flen as i16, false, false, Some(flen), ti)
                }
                DataType::UniqueIdentifier => (36, 16, 0, 0, 0, 16, false, false, Some(16), 36),
                DataType::Char { len } => {
                    let n = (*len).clamp(1, 8000);
                    let ti = 175u32 | ((n as u32) << 8);
                    (175, n as i16, 0, 0, DEFAULT_SQL_COLLATION_ID, n as i16, false, false, Some(n as usize), ti)
                }
                DataType::NChar { len } => {
                    let bytes = ((*len).clamp(1, 4000)) * 2;
                    let ti = 239u32 | ((bytes as u32) << 8);
                    (239, bytes as i16, 0, 0, DEFAULT_SQL_COLLATION_ID, bytes as i16, false, false, Some(bytes as usize), ti)
                }
                DataType::Binary { len } => {
                    let n = (*len).clamp(1, 8000);
                    let ti = 173u32 | ((n as u32) << 8);
                    (173, n as i16, 0, 0, 0, n as i16, false, false, Some(n as usize), ti)
                }
                DataType::VarChar { max_len } => {
                    let is_max = *max_len == 0 || *max_len == u16::MAX || *max_len > 8000;
                    if is_max {
                        (167, -1, 0, 0, DEFAULT_SQL_COLLATION_ID, 8000, true, true, None, 167u32)
                    } else {
                        let n = *max_len;
                        let ti = 167u32 | ((n as u32) << 8);
                        (167, n as i16, 0, 0, DEFAULT_SQL_COLLATION_ID, n as i16, true, false, None, ti)
                    }
                }
                DataType::VarBinary { max_len } => {
                    let is_max = *max_len == 0 || *max_len == u16::MAX || *max_len > 8000;
                    if is_max {
                        (165, -1, 0, 0, 0, 8000, true, true, None, 165u32)
                    } else {
                        let n = *max_len;
                        let ti = 165u32 | ((n as u32) << 8);
                        (165, n as i16, 0, 0, 0, n as i16, true, false, None, ti)
                    }
                }
                DataType::NVarChar { max_len } => {
                    let is_max = *max_len == 0 || *max_len == u16::MAX || *max_len > 4000;
                    if is_max {
                        (231, -1, 0, 0, DEFAULT_SQL_COLLATION_ID, 8000, true, true, None, 231u32)
                    } else {
                        let bytes = *max_len * 2;
                        let ti = 231u32 | ((bytes as u32) << 8);
                        (231, bytes as i16, 0, 0, DEFAULT_SQL_COLLATION_ID, bytes as i16, true, false, None, ti)
                    }
                }
                DataType::SqlVariant => (98, 8016, 0, 0, 0, 8016, true, false, None, 98u32),
                DataType::Xml => (241, -1, 0, 0, 0, 8000, true, true, None, 241u32),
                // Fallback for Vector (SQL Server 2025+): store as NVARCHAR(MAX)
                DataType::Vector { .. } => {
                    (231, -1, 0, 0, DEFAULT_SQL_COLLATION_ID, 8000, true, true, None, 231u32)
                }
            }
            };

        let (leaf_offset, bit_pos) = if let Some(fw) = fixed_width {
            if xtype == 104 {
                let (off, bp) = match bit_byte_off {
                    Some(o) if bit_idx < 8 => (o, bit_idx),
                    _ => {
                        let o = fixed_cursor;
                        fixed_cursor += 1;
                        bit_byte_off = Some(o);
                        bit_idx = 0;
                        (o, 0)
                    }
                };
                bit_idx += 1;
                (off as i16, bp)
            } else {
                let off = fixed_cursor;
                fixed_cursor += fw;
                (off as i16, 0)
            }
        } else {
            var_ord += 1;
            (-var_ord, 0)
        };

        layouts.push(MdfColumnLayout {
            colid,
            xtype,
            length,
            prec,
            scale,
            collation_id,
            max_in_row,
            is_var,
            is_max,
            rscols_ti,
            leaf_offset,
            bit_pos,
        });
    }

    (layouts, fixed_cursor as u16)
}

pub(crate) fn encode_utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}

pub(crate) fn encode_sql_decimal(
    unscaled: i128,
    val_scale: u8,
    target_scale: u8,
    byte_len: usize,
) -> Vec<u8> {
    let adjusted = if val_scale == target_scale {
        unscaled
    } else if target_scale > val_scale {
        let diff = (target_scale - val_scale) as u32;
        10i128
            .checked_pow(diff)
            .map(|p| unscaled.saturating_mul(p))
            .unwrap_or(if unscaled < 0 { i128::MIN } else { i128::MAX })
    } else {
        let diff = (val_scale - target_scale) as u32;
        10i128.checked_pow(diff).map(|p| unscaled / p).unwrap_or(0)
    };
    let mut out = vec![0u8; byte_len];
    out[0] = if adjusted >= 0 { 1 } else { 0 };
    let mag_bytes = adjusted.unsigned_abs().to_le_bytes();
    let copy_n = (byte_len - 1).min(16);
    out[1..1 + copy_n].copy_from_slice(&mag_bytes[..copy_n]);
    out
}

pub(crate) fn encode_sql_date(d: NaiveDate) -> [u8; 3] {
    let epoch = NaiveDate::from_ymd_opt(1, 1, 1).unwrap();
    let days = (d - epoch).num_days().max(0) as u32;
    [
        (days & 0xFF) as u8,
        ((days >> 8) & 0xFF) as u8,
        ((days >> 16) & 0xFF) as u8,
    ]
}

pub(crate) fn encode_sql_time(t: NaiveTime, scale: u8) -> Vec<u8> {
    let tlen = sql_time_byte_len(scale);
    let secs = t.num_seconds_from_midnight() as u64;
    let nanos = t.nanosecond() as u64;
    let sc = scale.min(7) as u32;
    let pow10 = 10u64.pow(sc);
    let div = 10u64.pow(9 - sc);
    let ticks = secs * pow10 + (nanos / div);
    ticks.to_le_bytes()[..tlen].to_vec()
}

pub(crate) fn encode_sql_datetime(dt: NaiveDateTime) -> [u8; 8] {
    let epoch = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
    let mut days = (dt.date() - epoch).num_days() as i32;
    let ms = (dt.time().num_seconds_from_midnight() as u64) * 1000
        + (dt.time().nanosecond() as u64) / 1_000_000;
    let mut ticks = ((ms * 300 + 500) / 1000) as u32;
    if ticks >= 25_920_000 {
        days = days.saturating_add(1);
        ticks = 0;
    }
    let mut out = [0u8; 8];
    // MDF DATETIME layout: 4B ticks (1/300s) + 4B days since 1900-01-01
    out[0..4].copy_from_slice(&ticks.to_le_bytes());
    out[4..8].copy_from_slice(&days.to_le_bytes());
    out
}

pub(crate) fn encode_sql_smalldatetime(dt: NaiveDateTime) -> [u8; 4] {
    let epoch = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
    let days = (dt.date() - epoch).num_days().max(0) as u16;
    let mins = (dt.time().hour() * 60 + dt.time().minute()) as u16;
    let mut out = [0u8; 4];
    out[0..2].copy_from_slice(&mins.to_le_bytes());
    out[2..4].copy_from_slice(&days.to_le_bytes());
    out
}

/// Encode a `Value::DateTimeOffset(s)` string (`YYYY-MM-DD[T ]HH:MM:SS[.frac][ ][+-]HH:MM` or `Z`)
/// into SQL Server's binary MDF `DATETIMEOFFSET(scale)` format:
/// `[time(scale): 3..5B UTC] + [date: 3B UTC] + [offset_mins: i16 LE]`.
pub(crate) fn encode_sql_datetimeoffset(raw: &str, scale: u8) -> Option<Vec<u8>> {
    let s = raw.trim();
    let (dt_part, offset_mins): (&str, i16) = if let Some(stripped) = s.strip_suffix('Z') {
        (stripped.trim(), 0)
    } else if let Some(stripped) = s.strip_suffix('z') {
        (stripped.trim(), 0)
    } else if let Some(sign_pos) = s.rfind(['+', '-']).filter(|&pos| pos >= 10) {
        // Trailing +HH:MM or -HH:MM after the YYYY-MM-DD date prefix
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

    let mut out = encode_sql_time(utc_dt.time(), scale);
    out.extend_from_slice(&encode_sql_date(utc_dt.date()));
    out.extend_from_slice(&offset_mins.to_le_bytes());
    Some(out)
}

/// Allocates `TEXT_MIX` (`page_type = 3`) pages for a table's `LOB_DATA` allocation unit
/// (`type = 2`) and returns `BLOB_INLINE_ROOT` (`0x04`) complex column pointers.
#[derive(Debug)]
#[allow(dead_code)]
pub struct MdfLobWriter {
    pub lob_obj_id: u32,
    pub lob_index_id: u16,
    pub extents: Vec<u32>,
    pub page_ids: Vec<u32>,
    remaining_in_extent: Vec<u32>,
    next_lob_id: u32,
}

#[allow(dead_code)]
impl MdfLobWriter {
    pub fn new(lob_obj_id: u32, lob_index_id: u16) -> Self {
        Self {
            lob_obj_id,
            lob_index_id,
            extents: Vec::new(),
            page_ids: Vec::new(),
            remaining_in_extent: Vec::new(),
            next_lob_id: 0x2000,
        }
    }

    fn alloc_page(&mut self, image: &mut MdfFileImage) -> Result<u32, String> {
        if let Some(pid) = self.remaining_in_extent.pop() {
            self.page_ids.push(pid);
            return Ok(pid);
        }
        let ext = image.alloc_uniform_extent()?;
        self.extents.push(ext);
        let base = ext * 8;
        for p in (base + 1..base + 8).rev() {
            self.remaining_in_extent.push(p);
        }
        self.page_ids.push(base);
        Ok(base)
    }

    fn write_text_mix_page(
        &mut self,
        image: &mut MdfFileImage,
        lob_id: u32,
        frag_type: u16,
        body: &[u8],
    ) -> Result<u32, String> {
        let pid = self.alloc_page(image)?;
        let rec_len = 14 + body.len();
        let mut page = [0u8; MDF_PAGE_SIZE];
        let free_data = (MDF_HEADER_SIZE + rec_len) as u16;
        let free_cnt = (MDF_PAGE_SIZE - (free_data as usize) - 2) as u16;
        write_mdf_page_header(
            &mut page,
            &MdfPageHeaderSpec {
                page_type: if frag_type == 2 { 4 } else { 3 }, // 4=TEXT_TREE (INTERNAL), 3=TEXT_MIX (DATA)
                type_flag_bits: 0,
                level: 0,
                flag_bits: 0x8000 | MDF_FLAG_CHECKSUM,
                index_id: self.lob_index_id,
                pminlen: 0,
                slot_cnt: 1,
                obj_id: self.lob_obj_id,
                free_cnt,
                free_data,
                page_id: pid,
                file_id: 1,
                ..Default::default()
            },
        );

        let rec = &mut page[MDF_HEADER_SIZE..MDF_HEADER_SIZE + rec_len];
        rec[0] = 0x08; // TEXT_MIX fragment statusA
        rec[1] = 0x00;
        rec[2..4].copy_from_slice(&(rec_len as u16).to_le_bytes());
        rec[4..6].copy_from_slice(&0u16.to_le_bytes());
        rec[6..10].copy_from_slice(&lob_id.to_le_bytes());
        rec[10..12].copy_from_slice(&0u16.to_le_bytes());
        rec[12..14].copy_from_slice(&frag_type.to_le_bytes());
        rec[14..].copy_from_slice(body);

        page[MDF_PAGE_SIZE - 2..MDF_PAGE_SIZE]
            .copy_from_slice(&(MDF_HEADER_SIZE as u16).to_le_bytes());
        apply_mdf_page_checksum(&mut page);
        image.pages[pid as usize] = page;
        image.set_pfs_byte(
            pid as usize,
            PFS_ALLOCATED_UNIFORM | pfs_fullness_code(rec_len + 2),
        );
        Ok(pid)
    }

    /// Write `payload` across `TEXT_MIX` pages (8040 bytes per fragment) and return the
    /// `BLOB_INLINE_ROOT` (`0x04`) complex var-column pointer bytes.
    pub fn write_lob_value(
        &mut self,
        image: &mut MdfFileImage,
        payload: &[u8],
    ) -> Result<Vec<u8>, String> {
        const CHUNK_MAX: usize = 8040;
        let lob_id = self.next_lob_id;
        self.next_lob_id = self.next_lob_id.wrapping_add(1);

        let mut leaf_links: Vec<[u8; 12]> = Vec::new();
        let mut cum_len: u32 = 0;
        for chunk in payload.chunks(CHUNK_MAX) {
            let pid = self.write_text_mix_page(image, lob_id, 3, chunk)?;
            cum_len = cum_len.saturating_add(chunk.len() as u32);
            let mut link = [0u8; 12];
            link[0..4].copy_from_slice(&cum_len.to_le_bytes());
            link[4..8].copy_from_slice(&pid.to_le_bytes());
            link[8..10].copy_from_slice(&1u16.to_le_bytes()); // file_id = 1
            link[10..12].copy_from_slice(&0u16.to_le_bytes()); // slot_id = 0
            leaf_links.push(link);
        }

        // BLOB_INLINE_ROOT supports up to 5 direct leaf links at level 0 (~40KB).
        // For larger LOBs, wrap chunks into TEXT_TREE (page_type=4) INTERNAL (frag_type=2) nodes:
        // 6-byte header (max_links=501, cur_links, level=0) + 16-byte links (cum_len: u64, page_id: u32, file_id: u16, slot_id: u16).
        let (root_level, root_links): (u8, Vec<[u8; 12]>) = if leaf_links.len() <= 5 {
            (0, leaf_links)
        } else {
            let mut internal_links = Vec::new();
            for group in leaf_links.chunks(501) {
                let mut body = Vec::with_capacity(6 + group.len() * 16);
                body.extend_from_slice(&501u16.to_le_bytes()); // max_links
                body.extend_from_slice(&(group.len() as u16).to_le_bytes()); // cur_links
                body.extend_from_slice(&0u16.to_le_bytes()); // level = 0 (children are DATA leaves)
                for lk in group {
                    let cum_u64 = u32::from_le_bytes(lk[0..4].try_into().unwrap()) as u64;
                    body.extend_from_slice(&cum_u64.to_le_bytes());
                    body.extend_from_slice(&lk[4..12]); // page_id(4) + file_id(2) + slot_id(2)
                }
                let group_cum = u32::from_le_bytes(group.last().unwrap()[0..4].try_into().unwrap());
                let pid = self.write_text_mix_page(image, lob_id, 2, &body)?;
                let mut lk = [0u8; 12];
                lk[0..4].copy_from_slice(&group_cum.to_le_bytes());
                lk[4..8].copy_from_slice(&pid.to_le_bytes());
                lk[8..10].copy_from_slice(&1u16.to_le_bytes());
                lk[10..12].copy_from_slice(&0u16.to_le_bytes());
                internal_links.push(lk);
            }
            (1, internal_links)
        };

        let mut ptr = Vec::with_capacity(12 + root_links.len() * 12);
        ptr.push(0x04); // BLOB_INLINE_ROOT (u16 type = 0x0004)
        ptr.push(0x00);
        ptr.push(root_level); // level at byte 2 (0 = leaf DATA links, 1 = TEXT_TREE INTERNAL links)
        ptr.push(0x00);
        ptr.extend_from_slice(&1u32.to_le_bytes()); // updateSeq
        ptr.extend_from_slice(&lob_id.to_le_bytes());
        for lk in root_links {
            ptr.extend_from_slice(&lk);
        }
        Ok(ptr)
    }
}

/// Encode a single row into a SQL Server `PRIMARY_RECORD` byte buffer (inline columns).
#[allow(dead_code)]
pub fn encode_primary_record(
    layouts: &[MdfColumnLayout],
    fixed_end: u16,
    values: &[Value],
) -> Vec<u8> {
    encode_primary_record_with_lobs(layouts, fixed_end, values, None).unwrap()
}

/// Encode a single row into a SQL Server `PRIMARY_RECORD`, spilling `MAX` columns larger than
/// 4000 bytes into `TEXT_MIX` pages via `lob_ctx` (`(image, lob_writer)`).
#[allow(dead_code)]
pub fn encode_primary_record_with_lobs(
    layouts: &[MdfColumnLayout],
    fixed_end: u16,
    values: &[Value],
    mut lob_ctx: Option<(&mut MdfFileImage, &mut MdfLobWriter)>,
) -> Result<Vec<u8>, String> {
    let num_cols = layouts.len();
    let bitmap_len = num_cols.div_ceil(8);
    let mut fixed = vec![0u8; fixed_end as usize];
    let mut null_bitmap = vec![0u8; bitmap_len];
    let mut var_payloads: Vec<(Vec<u8>, bool, bool)> = Vec::new(); // (bytes, is_complex_ptr, is_max)

    for (i, lay) in layouts.iter().enumerate() {
        let val = values.get(i).unwrap_or(&Value::Null);
        let is_null = matches!(val, Value::Null);
        if is_null {
            null_bitmap[i / 8] |= 1u8 << (i % 8);
            if lay.is_var {
                var_payloads.push((Vec::new(), false, lay.is_max));
            }
            continue;
        }

        if !lay.is_var {
            let off = lay.leaf_offset as usize;
            match (lay.xtype, val) {
                (104, Value::Bit(b)) => {
                    if *b {
                        fixed[off] |= 1u8 << lay.bit_pos;
                    }
                }
                (48, Value::TinyInt(v)) => fixed[off] = *v,
                (52, Value::SmallInt(v)) => fixed[off..off + 2].copy_from_slice(&v.to_le_bytes()),
                (56, Value::Int(v)) => fixed[off..off + 4].copy_from_slice(&v.to_le_bytes()),
                (127, Value::BigInt(v)) => fixed[off..off + 8].copy_from_slice(&v.to_le_bytes()),
                (62, Value::Float(bits)) => {
                    fixed[off..off + 8].copy_from_slice(&bits.to_le_bytes());
                }
                (60, Value::Money(scaled)) => {
                    fixed[off..off + 8].copy_from_slice(&(*scaled as i64).to_le_bytes());
                }
                (122, Value::SmallMoney(scaled)) => {
                    fixed[off..off + 4].copy_from_slice(&(*scaled as i32).to_le_bytes());
                }
                (106 | 108, Value::Decimal(unscaled, vscale)) => {
                    let b = encode_sql_decimal(*unscaled, *vscale, lay.scale, lay.length as usize);
                    fixed[off..off + b.len()].copy_from_slice(&b);
                }
                (40, Value::Date(d)) => {
                    fixed[off..off + 3].copy_from_slice(&encode_sql_date(*d));
                }
                (41, Value::Time(t)) => {
                    let b = encode_sql_time(*t, lay.scale);
                    fixed[off..off + b.len()].copy_from_slice(&b);
                }
                (58, Value::SmallDateTime(dt)) => {
                    fixed[off..off + 4].copy_from_slice(&encode_sql_smalldatetime(*dt));
                }
                (61, Value::DateTime(dt)) => {
                    fixed[off..off + 8].copy_from_slice(&encode_sql_datetime(*dt));
                }
                (42, Value::DateTime2(dt)) => {
                    let tb = encode_sql_time(dt.time(), lay.scale);
                    let db = encode_sql_date(dt.date());
                    fixed[off..off + tb.len()].copy_from_slice(&tb);
                    fixed[off + tb.len()..off + tb.len() + 3].copy_from_slice(&db);
                }
                (43, Value::DateTimeOffset(s)) => {
                    if let Some(b) = encode_sql_datetimeoffset(s, lay.scale) {
                        fixed[off..off + b.len()].copy_from_slice(&b);
                    } else {
                        null_bitmap[i / 8] |= 1u8 << (i % 8);
                    }
                }
                (36, Value::UniqueIdentifier(u)) => {
                    fixed[off..off + 16].copy_from_slice(&u.to_bytes_le());
                }
                (175, Value::Char(s) | Value::VarChar(s)) => {
                    let n = lay.length as usize;
                    fixed[off..off + n].fill(b' ');
                    let sb = encode_cp1252(s);
                    let cn = sb.len().min(n);
                    fixed[off..off + cn].copy_from_slice(&sb[..cn]);
                }
                (239, Value::NChar(s) | Value::NVarChar(s)) => {
                    let n = lay.length as usize;
                    for pair in fixed[off..off + n].as_chunks_mut::<2>().0 {
                        *pair = 0x0020u16.to_le_bytes();
                    }
                    let u16b = encode_utf16le(s);
                    let cn = u16b.len().min(n);
                    fixed[off..off + cn].copy_from_slice(&u16b[..cn]);
                }
                (173 | 189, Value::Binary(b) | Value::VarBinary(b)) => {
                    let n = lay.length as usize;
                    let cn = b.len().min(n);
                    fixed[off..off + cn].copy_from_slice(&b[..cn]);
                }
                _ => {
                    null_bitmap[i / 8] |= 1u8 << (i % 8);
                }
            }
        } else {
            let bytes = match (lay.xtype, val) {
                (167, Value::VarChar(s) | Value::Char(s) | Value::NVarChar(s) | Value::NChar(s)) => {
                    encode_cp1252(s)
                }
                (231, Value::NVarChar(s) | Value::NChar(s) | Value::VarChar(s) | Value::Char(s)) => {
                    encode_utf16le(s)
                }
                (231, other) => encode_utf16le(&other.to_string_value()),
                (165, Value::VarBinary(b) | Value::Binary(b)) => b.clone(),
                (98, other) => super::sql_variant_codec::encode_sql_variant(other).unwrap_or_default(),
                (241, Value::NVarChar(s) | Value::NChar(s) | Value::VarChar(s) | Value::Char(s)) => {
                    super::binxml::encode_binxml(s)?
                }
                (241, other) => super::binxml::encode_binxml(&other.to_string_value())?,
                _ => Vec::new(),
            };
            if lay.is_max && bytes.len() > 2000 {
                if let Some((ref mut img, ref mut lob_w)) = lob_ctx {
                    let ptr = lob_w.write_lob_value(img, &bytes)?;
                    var_payloads.push((ptr, true, true));
                } else {
                    var_payloads.push((bytes, false, true));
                }
            } else {
                var_payloads.push((bytes, false, lay.is_max));
            }
        }
    }

    // If multiple MAX columns each <= 2000B still push the total row over 8060 bytes,
    // iteratively spill the largest inline MAX column(s) to TEXT_MIX LOB pages.
    const MDF_MAX_INLINE_ROW_BYTES: usize = 8060;
    if let Some((ref mut img, ref mut lob_w)) = lob_ctx {
        loop {
            let var_bytes: usize = var_payloads.iter().map(|(v, _, _)| v.len()).sum();
            let est_len = fixed.len() + 2 + null_bitmap.len() + 2 + var_payloads.len() * 2 + var_bytes;
            if est_len <= MDF_MAX_INLINE_ROW_BYTES {
                break;
            }
            let largest_idx = var_payloads
                .iter()
                .enumerate()
                .filter(|(_, (v, is_complex, is_max))| *is_max && !*is_complex && v.len() > 24)
                .max_by_key(|(_, (v, _, _))| v.len())
                .map(|(idx, _)| idx);
            let Some(idx) = largest_idx else {
                break;
            };
            let payload = std::mem::take(&mut var_payloads[idx].0);
            let ptr = lob_w.write_lob_value(img, &payload)?;
            var_payloads[idx] = (ptr, true, true);
        }
    }

    let has_var_cols = !var_payloads.is_empty() && var_payloads.iter().any(|(v, _, _)| !v.is_empty());
    let mut status_a = 0x10u8; // has null bitmap
    if has_var_cols {
        status_a |= 0x20;
    }
    fixed[0] = status_a;
    fixed[1] = 0;
    fixed[2..4].copy_from_slice(&fixed_end.to_le_bytes());

    let mut rec = fixed;
    rec.extend_from_slice(&(num_cols as u16).to_le_bytes());
    rec.extend_from_slice(&null_bitmap);

    if has_var_cols {
        while var_payloads.last().is_some_and(|(v, _, _)| v.is_empty()) {
            var_payloads.pop();
        }
        rec.extend_from_slice(&(var_payloads.len() as u16).to_le_bytes());
        let mut end = rec.len() + var_payloads.len() * 2;
        for (vp, is_complex, _) in &var_payloads {
            end += vp.len();
            let raw_off = (end as u16) | if *is_complex { 0x8000 } else { 0 };
            rec.extend_from_slice(&raw_off.to_le_bytes());
        }
        for (vp, _, _) in &var_payloads {
            rec.extend_from_slice(vp);
        }
    }

    Ok(rec)
}

/// Result of writing heap data pages into an [`MdfFileImage`].
pub struct HeapPagesResult {
    pub extents: Vec<u32>,
    pub page_ids: Vec<u32>,
    pub row_rids: Vec<(u32, u16)>,
}

/// Write heap data pages (`page_type = 1`, `level = 0`, `index_id = 256` or `0`) for `records`
/// into `image`, allocating uniform extents and updating PFS/GAM as needed.
/// Returns `(allocated_extents, allocated_data_page_ids)`.
#[allow(dead_code)]
pub fn write_heap_data_pages(
    image: &mut MdfFileImage,
    obj_id: u32,
    index_id: u16,
    pminlen: u16,
    records: &[Vec<u8>],
) -> Result<(Vec<u32>, Vec<u32>), String> {
    let res = write_heap_data_pages_with_rids(image, obj_id, index_id, pminlen, records)?;
    Ok((res.extents, res.page_ids))
}

/// Write heap data pages (`page_type = 1`, `level = 0`) for `records` into `image` and also
/// return each record's `(page_id, slot_id)` Heap RID (for non-clustered indexes on a heap).
pub fn write_heap_data_pages_with_rids(
    image: &mut MdfFileImage,
    obj_id: u32,
    index_id: u16,
    pminlen: u16,
    records: &[Vec<u8>],
) -> Result<HeapPagesResult, String> {
    let mut extents: Vec<u32> = Vec::new();
    let mut page_ids: Vec<u32> = Vec::new();
    let mut row_rids: Vec<(u32, u16)> = Vec::with_capacity(records.len());
    let mut cur_ext_pages_remaining: Vec<u32> = Vec::new();

    let mut next_page_id = |img: &mut MdfFileImage| -> Result<u32, String> {
        if let Some(pid) = cur_ext_pages_remaining.pop() {
            return Ok(pid);
        }
        let ext = img.alloc_uniform_extent()?;
        extents.push(ext);
        let base = ext * 8;
        // Push in reverse so we pop base, base+1, ..., base+7 in ascending order
        for p in (base + 1..base + 8).rev() {
            cur_ext_pages_remaining.push(p);
        }
        Ok(base)
    };

    // Always allocate at least 1 data page for a non-empty (or initialized) heap
    let mut cur_pid = next_page_id(image)?;
    page_ids.push(cur_pid);
    let mut cur_page = [0u8; MDF_PAGE_SIZE];
    let mut cursor = MDF_HEADER_SIZE;
    let mut slots: Vec<u16> = Vec::new();

    let flush_page = |img: &mut MdfFileImage,
                      pid: u32,
                      page: &mut [u8; MDF_PAGE_SIZE],
                      cursor: usize,
                      slots: &[u16]| {
        let slot_bytes = slots.len() * 2;
        let free_cnt = (MDF_PAGE_SIZE - cursor - slot_bytes) as u16;
        write_mdf_page_header(
            page,
            &MdfPageHeaderSpec {
                page_type: 1,
                type_flag_bits: 0,
                level: 0,
                flag_bits: 0x8000 | MDF_FLAG_CHECKSUM,
                index_id,
                pminlen,
                slot_cnt: slots.len() as u16,
                obj_id,
                free_cnt,
                free_data: cursor as u16,
                page_id: pid,
                file_id: 1,
                ..Default::default()
            },
        );
        for (i, &off) in slots.iter().enumerate() {
            let sp = MDF_PAGE_SIZE - 2 * (i + 1);
            page[sp..sp + 2].copy_from_slice(&off.to_le_bytes());
        }
        apply_mdf_page_checksum(page);
        img.pages[pid as usize] = *page;
        let used = (cursor - MDF_HEADER_SIZE) + slot_bytes;
        img.set_pfs_byte(pid as usize, PFS_ALLOCATED_UNIFORM | pfs_fullness_code(used));
    };

    const MAX_REC_BYTES: usize = MDF_PAGE_SIZE - MDF_HEADER_SIZE - 2;
    for rec in records {
        if rec.len() > MAX_REC_BYTES {
            return Err(format!(
                "Encoded row ({} bytes) exceeds maximum 8KB MDF page capacity ({} bytes)",
                rec.len(),
                MAX_REC_BYTES
            ));
        }
        let need = rec.len() + 2; // record bytes + 2B slot entry
        let avail = MDF_PAGE_SIZE - cursor - slots.len() * 2;
        if need > avail && !slots.is_empty() {
            flush_page(image, cur_pid, &mut cur_page, cursor, &slots);
            cur_pid = next_page_id(image)?;
            page_ids.push(cur_pid);
            cur_page = [0u8; MDF_PAGE_SIZE];
            cursor = MDF_HEADER_SIZE;
            slots.clear();
        }
        cur_page[cursor..cursor + rec.len()].copy_from_slice(rec);
        let slot_id = slots.len() as u16;
        slots.push(cursor as u16);
        row_rids.push((cur_pid, slot_id));
        cursor += rec.len();
    }

    flush_page(image, cur_pid, &mut cur_page, cursor, &slots);
    Ok(HeapPagesResult {
        extents,
        page_ids,
        row_rids,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::ColumnDef;

    fn col(id: u32, name: &str, data_type: DataType, nullable: bool) -> ColumnDef {
        ColumnDef {
            id,
            name: name.to_string(),
            data_type,
            nullable,
            primary_key: false,
            unique: false,
            identity: None,
            default: None,
            default_constraint_name: None,
            check: None,
            check_constraint_name: None,
            computed_expr: None,
            collation: None,
            is_clustered: false,
            ansi_padding_on: true,
            is_rowversion: false,
        }
    }

    #[test]
    fn encode_primary_record_matches_sql_server_ref_b_byte_for_byte() {
        // Exact RefB table: CREATE TABLE dbo.T (Id INT NOT NULL); INSERT INTO dbo.T VALUES (1);
        let cols = vec![col(1, "Id", DataType::Int, false)];
        let (layouts, fixed_end) = compute_table_column_layouts(&cols);
        assert_eq!(fixed_end, 8);
        assert_eq!(layouts[0].leaf_offset, 4);

        let rec = encode_primary_record(&layouts, fixed_end, &[Value::Int(1)]);
        // Exact 11 bytes observed in RefB page (1, 336) slot 0:
        assert_eq!(rec, vec![0x10, 0x00, 0x08, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00]);
    }

    #[test]
    fn encode_primary_record_mixed_types_and_nulls() {
        let cols = vec![
            col(1, "Id", DataType::Int, false),
            col(2, "Flag", DataType::Bit, true),
            col(3, "Name", DataType::NVarChar { max_len: 50 }, true),
            col(4, "Price", DataType::Decimal { precision: 18, scale: 4 }, true),
        ];
        let (layouts, fixed_end) = compute_table_column_layouts(&cols);
        assert_eq!(layouts[0].leaf_offset, 4); // INT: 4..8
        assert_eq!(layouts[1].leaf_offset, 8); // BIT: byte 8 bit 0
        assert_eq!(layouts[2].leaf_offset, -1); // NVARCHAR: var 0
        assert_eq!(layouts[3].leaf_offset, 9); // DECIMAL(18,4): 9..18
        assert_eq!(fixed_end, 18);

        let rec = encode_primary_record(
            &layouts,
            fixed_end,
            &[
                Value::Int(42),
                Value::Bit(true),
                Value::NVarChar("Alice".into()),
                Value::Decimal(1234567, 4),
            ],
        );
        assert_eq!(rec[0], 0x30); // null bitmap + var cols
        assert_eq!(u16::from_le_bytes([rec[2], rec[3]]), 18);
        assert_eq!(i32::from_le_bytes([rec[4], rec[5], rec[6], rec[7]]), 42);
        assert_eq!(rec[8], 1); // bit true
        assert_eq!(rec[9], 1); // positive decimal sign
        assert_eq!(u32::from_le_bytes([rec[10], rec[11], rec[12], rec[13]]), 1234567);
    }

    #[test]
    fn encode_datetimeoffset_and_lob_writer_roundtrip_through_mdf_reader() {
        use crate::executor::script::procedural::mdf::{resolve_complex_var_column, MdfPageMap};
        use crate::executor::script::procedural::mdf_alloc::EXTENT_BITMAP_OFFSET;

        // 1. DATETIMEOFFSET(7) UTC conversion check (+02:00 -> 14:35 local == 12:35 UTC)
        let dto_bytes = encode_sql_datetimeoffset("2026-04-16 14:35:22.1234567 +02:00", 7)
            .expect("encode dto");
        assert_eq!(dto_bytes.len(), 10);
        assert_eq!(i16::from_le_bytes([dto_bytes[8], dto_bytes[9]]), 120);

        // 2. Multi-chunk level-0 (21KB) and level-1 (50KB) LOBs roundtrip through mdf.rs
        let mut raw = vec![0u8; 16 * MDF_PAGE_SIZE];
        for ext in 2..128usize {
            raw[2 * MDF_PAGE_SIZE + EXTENT_BITMAP_OFFSET + ext / 8] |= 1u8 << (ext % 8);
        }
        let mut img = MdfFileImage::from_contiguous_bytes(&raw, 1024).expect("img");
        let mut lob_w = MdfLobWriter::new(224, 256);

        let payload_l0: Vec<u8> = (0..21_000).map(|i| (i % 251) as u8).collect();
        let ptr_l0 = lob_w.write_lob_value(&mut img, &payload_l0).expect("write l0");
        assert_eq!(ptr_l0[0], 0x04);
        assert_eq!(ptr_l0[2], 0); // level 0

        let payload_l1: Vec<u8> = (0..50_000).map(|i| ((i * 7) % 251) as u8).collect();
        let ptr_l1 = lob_w.write_lob_value(&mut img, &payload_l1).expect("write l1");
        assert_eq!(ptr_l1[0], 0x04);
        assert_eq!(ptr_l1[2], 1); // level 1

        let mut pmap = MdfPageMap::new();
        for (pid, pg) in img.pages.iter().enumerate() {
            pmap.insert((1, pid as u32), *pg);
        }
        assert_eq!(resolve_complex_var_column(&ptr_l0, &pmap).as_deref(), Some(payload_l0.as_slice()));
        assert_eq!(resolve_complex_var_column(&ptr_l1, &pmap).as_deref(), Some(payload_l1.as_slice()));
    }

    #[test]
    fn repro_write_heap_data_pages_panics_on_record_over_8kb() {
        use crate::executor::script::procedural::mdf_alloc::EXTENT_BITMAP_OFFSET;
        // 5 NVARCHAR(MAX) columns each with 950 chars = 1900 bytes UTF-16LE (<= 2000B threshold,
        // so none spill to LOB), producing a ~9550-byte inline record that overflows an 8KB page.
        let cols: Vec<ColumnDef> = (1..=5)
            .map(|i| col(i, &format!("C{i}"), DataType::NVarChar { max_len: u16::MAX }, true))
            .collect();
        let (layouts, fixed_end) = compute_table_column_layouts(&cols);

        let mut raw = vec![0u8; 16 * MDF_PAGE_SIZE];
        for ext in 2..128usize {
            raw[2 * MDF_PAGE_SIZE + EXTENT_BITMAP_OFFSET + ext / 8] |= 1u8 << (ext % 8);
        }
        let mut img = MdfFileImage::from_contiguous_bytes(&raw, 1024).expect("img");
        let mut lob_w = MdfLobWriter::new(224, 256);

        let vals = vec![Value::NVarChar("A".repeat(950)); 5];
        let rec = encode_primary_record_with_lobs(
            &layouts,
            fixed_end,
            &vals,
            Some((&mut img, &mut lob_w)),
        )
        .expect("encode row");

        // Should either spill to LOB to fit on an 8KB page or return Err, never panic
        let res = write_heap_data_pages(&mut img, 224, 0, fixed_end, &[rec]);
        assert!(res.is_ok(), "expected row with MAX columns to spill and fit: {res:?}");
    }

    #[test]
    fn repro_datetimeoffset_without_offset_silently_becomes_null() {
        // DateTimeOffset without explicit +/-HH:MM offset matches '-' in YYYY-MM-DD and returns None
        assert!(
            encode_sql_datetimeoffset("2026-04-16 12:00:00", 7).is_some(),
            "ISO timestamp without offset should not silently become NULL"
        );
    }

    #[test]
    fn repro_vector_value_silently_erased_to_empty_bytes() {
        // DataType::Vector silently encodes to empty string instead of preserving data or erroring
        let cols = vec![col(1, "Emb", DataType::Vector { dimensions: 3 }, false)];
        let (layouts, fixed_end) = compute_table_column_layouts(&cols);
        let rec = encode_primary_record(
            &layouts,
            fixed_end,
            &[Value::Vector(vec![1.0f32.to_bits(), 2.0f32.to_bits(), 3.0f32.to_bits()])],
        );
        // Header (4) + null_cnt (2) + null_bm (1) + var_cnt (2) + var_off (2) = 11 bytes if empty
        assert!(
            rec.len() > 11,
            "Value::Vector was silently erased to empty bytes (rec.len() == {})",
            rec.len()
        );
    }

    #[test]
    fn encode_rowversion_sql_variant_xml_and_cp1252_layouts_match_sql_server_2022() {
        let mut rv_col = col(2, "Rv", DataType::Binary { len: 8 }, false);
        rv_col.is_rowversion = true;
        let cols = vec![
            col(1, "Id", DataType::Int, false),
            rv_col,
            col(3, "AfterCol", DataType::Int, false),
            col(4, "Txt", DataType::VarChar { max_len: 50 }, true),
            col(5, "VarCol", DataType::SqlVariant, true),
            col(6, "Doc", DataType::Xml, true),
        ];
        let (layouts, fixed_end) = compute_table_column_layouts(&cols);
        // Fixed section: header(4) + Id(4) + Rv(8) + AfterCol(4) = 20
        assert_eq!(fixed_end, 20);
        assert_eq!(layouts[1].xtype, 189);
        assert_eq!(layouts[1].rscols_ti, 189);
        assert_eq!(layouts[1].leaf_offset, 8);
        assert_eq!(layouts[2].leaf_offset, 16);
        assert_eq!(layouts[4].xtype, 98);
        assert_eq!(layouts[4].rscols_ti, 98);
        assert!(!layouts[4].is_max);
        assert_eq!(layouts[5].xtype, 241);
        assert_eq!(layouts[5].rscols_ti, 241);
        assert!(layouts[5].is_max);

        let rec = encode_primary_record(
            &layouts,
            fixed_end,
            &[
                Value::Int(1),
                Value::Binary(vec![0, 0, 0, 0, 0, 0, 0, 7]),
                Value::Int(999),
                Value::VarChar("café €100".to_string()),
                Value::SqlVariant(Box::new(Value::Decimal(-12345, 2))),
                Value::NVarChar("<root>ok</root>".to_string()),
            ],
        );
        assert_eq!(&rec[8..16], &[0, 0, 0, 0, 0, 0, 0, 7]);
        assert_eq!(i32::from_le_bytes(rec[16..20].try_into().unwrap()), 999);
    }
}

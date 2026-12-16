//! Clean-room 8KB SQL Server MDF page & system base table decoder.
//!
//! Extracts user table schemas (`sys.sysschobjs`, `sys.syscolpars`), allocation
//! mappings (`sys.sysrowsets`, `sys.sysallocunits`), and in-row `PRIMARY_RECORD`
//! data rows from raw 8KB MDF pages contained inside an MTF `MQDA` stream.

use crate::catalog::{ColumnDef, DatabaseCatalogSnapshot, TableDef};
use crate::error::DbError;
use crate::storage::StoredRow;
use crate::types::{DataType, Value};
use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime};
use std::collections::HashMap;

pub const MDF_PAGE_SIZE: usize = 8192;
pub const MDF_HEADER_SIZE: usize = 96;

// SQL Server 2005–2022 fixed system base table object IDs
const SYSROWSETS_OBJ_ID: u32 = 5;
const SYSALLOCUNITS_OBJ_ID: u32 = 7;
const SYSSCHOBJS_OBJ_ID: u32 = 34;
const SYSCOLPARS_OBJ_ID: u32 = 41;

/// Parsed 96-byte SQL Server MDF page header.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct MdfPageHeader {
    pub header_version: u8,
    pub page_type: u8,
    pub level: u8,
    pub index_id: u16,
    pub slot_cnt: u16,
    pub obj_id: u32,
    pub page_id: u32,
    pub file_id: u16,
}

impl MdfPageHeader {
    pub fn parse(page: &[u8]) -> Option<Self> {
        if page.len() < MDF_HEADER_SIZE {
            return None;
        }
        let header_version = page[0];
        if header_version != 1 {
            return None;
        }
        let page_type = page[1];
        // Valid SQL Server page types are 1..=20 (1=Data, 2=Index, 3/4=Text, 8=GAM, 9=SGAM, 10=IAM, 11=PFS, 13=Boot, 15=FileHeader, etc.)
        if page_type == 0 || page_type > 20 {
            return None;
        }
        let free_cnt = u16::from_le_bytes([page[28], page[29]]);
        let free_data = u16::from_le_bytes([page[30], page[31]]);
        let file_id = u16::from_le_bytes([page[36], page[37]]);
        // Sanity-check header invariants for real SQL Server pages (free_data in [96..=8192] or 0 for synthetic)
        if free_cnt as usize > MDF_PAGE_SIZE || free_data as usize > MDF_PAGE_SIZE {
            return None;
        }
        Some(Self {
            header_version,
            page_type,
            level: page[3],
            index_id: u16::from_le_bytes([page[6], page[7]]),
            slot_cnt: u16::from_le_bytes([page[22], page[23]]),
            obj_id: u32::from_le_bytes([page[24], page[25], page[26], page[27]]),
            page_id: u32::from_le_bytes([page[32], page[33], page[34], page[35]]),
            file_id,
        })
    }

    pub fn alloc_unit_id(&self) -> u64 {
        ((self.index_id as u64) << 48) | ((self.obj_id as u64) << 16)
    }
}

/// Pure function: determine the byte offset within an `MQDA` stream where contiguous
/// 8KB MDF pages begin. SQL Server prepends a small header (typically 4 bytes) before
/// the first 8192-byte MDF page, whereas synthetic page dumps start at offset 0.
pub fn find_mdf_page_alignment(mqda_bytes: &[u8]) -> Option<usize> {
    if mqda_bytes.len() < MDF_PAGE_SIZE {
        return None;
    }

    let score_offset = |off: usize| -> usize {
        if off + MDF_PAGE_SIZE > mqda_bytes.len() {
            return 0;
        }
        let mut valid_pages = 0usize;
        for chunk in mqda_bytes[off..].as_chunks::<MDF_PAGE_SIZE>().0.iter().take(64) {
            if let Some(hdr) = MdfPageHeader::parse(chunk) {
                if hdr.page_type == 1 || hdr.page_type == 15 || hdr.page_type == 13 || hdr.page_type == 8 || hdr.page_type == 11 {
                    valid_pages += 1;
                }
            }
        }
        valid_pages
    };

    // Fast path: check offset 0, exact remainder (e.g. 2 for SQL Server MQDA 2-byte pad), 2, and 4
    let rem = mqda_bytes.len() % MDF_PAGE_SIZE;
    let mut best_off: Option<usize> = None;
    let mut best_score = 0usize;

    let mut candidates = vec![0usize];
    if rem != 0 && rem < MDF_PAGE_SIZE {
        candidates.push(rem);
    }
    for &c in &[2usize, 4usize] {
        if c < MDF_PAGE_SIZE && !candidates.contains(&c) {
            candidates.push(c);
        }
    }

    for &off in &candidates {
        let s = score_offset(off);
        if s > best_score {
            best_score = s;
            best_off = Some(off);
        }
    }

    if best_score > 0 {
        return best_off;
    }

    // Fallback: scan 2-byte aligned offsets in the first page
    for off in (0..MDF_PAGE_SIZE.min(mqda_bytes.len() - MDF_PAGE_SIZE + 1)).step_by(2) {
        let s = score_offset(off);
        if s > best_score {
            best_score = s;
            best_off = Some(off);
        }
    }

    best_off
}

/// Pure function: collect all valid leaf 8KB MDF data pages (`m_type == 1`, `m_level == 0`)
/// across one or more `MQDA` streams, aligning each stream independently.
pub fn collect_leaf_data_pages(streams: &[Vec<u8>]) -> Vec<(MdfPageHeader, &[u8])> {
    let mut data_pages = Vec::new();
    for stream in streams {
        let Some(page_offset) = find_mdf_page_alignment(stream) else {
            continue;
        };
        for chunk in stream[page_offset..].as_chunks::<MDF_PAGE_SIZE>().0 {
            if let Some(hdr) = MdfPageHeader::parse(chunk) {
                if hdr.page_type == 1 && hdr.level == 0 {
                    data_pages.push((hdr, chunk.as_slice()));
                }
            }
        }
    }
    data_pages
}

/// Decoded SQL Server `PRIMARY_RECORD` parts.
#[derive(Debug)]
struct RawRecord<'a> {
    fixed_data: &'a [u8],
    null_bitmap: &'a [u8],
    var_cols: Vec<Option<&'a [u8]>>,
}

impl<'a> RawRecord<'a> {
    fn is_null(&self, zero_based_col: usize) -> bool {
        let byte_idx = zero_based_col / 8;
        let bit_idx = zero_based_col % 8;
        match self.null_bitmap.get(byte_idx) {
            Some(&b) => (b & (1 << bit_idx)) != 0,
            None => false,
        }
    }
}

fn parse_primary_record<'a>(page: &'a [u8], offset: usize) -> Option<RawRecord<'a>> {
    if offset < MDF_HEADER_SIZE || offset + 4 > MDF_PAGE_SIZE {
        return None;
    }
    let rec = &page[offset..];
    let status_a = rec[0];
    let rec_type = (status_a >> 1) & 0x07;
    // 0 = primary record, 1 = forwarded record
    if rec_type != 0 && rec_type != 1 {
        return None;
    }
    let has_null_bitmap = (status_a & 0x10) != 0;
    let has_var_cols = (status_a & 0x20) != 0;

    let fixed_end = u16::from_le_bytes([rec[2], rec[3]]) as usize;
    if fixed_end < 4 || fixed_end > rec.len() {
        return None;
    }
    let fixed_data = &rec[4..fixed_end];

    let mut pos = fixed_end;
    let null_bitmap: &[u8] = if has_null_bitmap {
        if pos + 2 > rec.len() {
            return None;
        }
        let num_cols = u16::from_le_bytes([rec[pos], rec[pos + 1]]) as usize;
        pos += 2;
        let bitmap_len = num_cols.div_ceil(8);
        if pos + bitmap_len > rec.len() {
            return None;
        }
        let bm = &rec[pos..pos + bitmap_len];
        pos += bitmap_len;
        bm
    } else {
        &[]
    };

    let mut var_cols = Vec::new();
    if has_var_cols && pos + 2 <= rec.len() {
        let num_var = u16::from_le_bytes([rec[pos], rec[pos + 1]]) as usize;
        pos += 2;
        let offsets_end = pos.checked_add(num_var.checked_mul(2)?)?;
        if offsets_end <= rec.len() {
            let mut prev_end = offsets_end;
            for i in 0..num_var {
                let raw_off = u16::from_le_bytes([rec[pos + i * 2], rec[pos + i * 2 + 1]]);
                let is_complex = (raw_off & 0x8000) != 0;
                let end = (raw_off & 0x7FFF) as usize;
                if is_complex || end < prev_end || end > rec.len() {
                    var_cols.push(None);
                } else {
                    var_cols.push(Some(&rec[prev_end..end]));
                    prev_end = end;
                }
            }
        }
    }

    Some(RawRecord {
        fixed_data,
        null_bitmap,
        var_cols,
    })
}

fn iter_page_records<'a>(page: &'a [u8], slot_cnt: u16) -> Vec<RawRecord<'a>> {
    let mut records = Vec::with_capacity(slot_cnt as usize);
    for i in 0..(slot_cnt as usize) {
        let slot_pos = MDF_PAGE_SIZE.saturating_sub(2 * (i + 1));
        if slot_pos < MDF_HEADER_SIZE {
            break;
        }
        let row_off = u16::from_le_bytes([page[slot_pos], page[slot_pos + 1]]) as usize;
        if let Some(rec) = parse_primary_record(page, row_off) {
            records.push(rec);
        }
    }
    records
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

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct SysSchObj {
    id: i32,
    nsid: i32,
    obj_type: String,
    name: String,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct SysColPar {
    table_id: i32,
    colid: i32,
    xtype: u8,
    length: i16,
    prec: u8,
    scale: u8,
    nullable: bool,
    name: String,
}

fn sql_xtype_to_datatype(xtype: u8, length: i16, prec: u8, scale: u8) -> DataType {
    match xtype {
        48 => DataType::TinyInt,
        52 => DataType::SmallInt,
        56 => DataType::Int,
        127 => DataType::BigInt,
        104 => DataType::Bit,
        59 | 62 => DataType::Float,
        106 | 108 => DataType::Decimal {
            precision: prec.max(1),
            scale,
        },
        60 => DataType::Money,
        122 => DataType::SmallMoney,
        167 => DataType::VarChar {
            max_len: if length <= 0 { u16::MAX } else { length as u16 },
        },
        231 => DataType::NVarChar {
            max_len: if length <= 0 {
                u16::MAX
            } else {
                (length / 2).max(1) as u16
            },
        },
        175 => DataType::Char {
            len: length.max(1) as u16,
        },
        239 => DataType::NChar {
            len: (length / 2).max(1) as u16,
        },
        165 => DataType::VarBinary {
            max_len: if length <= 0 { u16::MAX } else { length as u16 },
        },
        173 => DataType::Binary {
            len: length.max(1) as u16,
        },
        61 => DataType::DateTime,
        40 => DataType::Date,
        42 => DataType::DateTime2,
        36 => DataType::UniqueIdentifier,
        _ => DataType::NVarChar { max_len: u16::MAX },
    }
}

fn fixed_col_byte_len(xtype: u8, length: i16, prec: u8) -> Option<usize> {
    match xtype {
        48 => Some(1),  // tinyint
        52 => Some(2),  // smallint
        56 => Some(4),  // int
        127 => Some(8), // bigint
        104 => Some(0), // bit (packed separately)
        59 => Some(4),  // real
        62 => Some(8),  // float
        60 => Some(8),  // money
        122 => Some(4), // smallmoney
        61 => Some(8),  // datetime
        40 => Some(3),  // date
        36 => Some(16), // uniqueidentifier
        106 | 108 => {
            // SQL Server decimal/numeric fixed storage length by precision
            let len = match prec {
                1..=9 => 5,
                10..=19 => 9,
                20..=28 => 13,
                _ => 17,
            };
            Some(len)
        }
        175 | 173 | 239 => Some(length.max(0) as usize), // char / binary / nchar
        _ => None, // variable-length (varchar, nvarchar, varbinary, etc.)
    }
}

fn decode_sql_decimal(bytes: &[u8], scale: u8) -> Value {
    if bytes.is_empty() {
        return Value::Null;
    }
    let positive = bytes[0] != 0;
    let mut mag: i128 = 0;
    for (i, &b) in bytes[1..].iter().enumerate().take(16) {
        mag |= (b as i128) << (i * 8);
    }
    let signed = if positive { mag } else { -mag };
    Value::Decimal(signed, scale)
}

fn decode_sql_datetime(bytes: &[u8]) -> Value {
    if bytes.len() < 8 {
        return Value::Null;
    }
    // SQL Server DATETIME: 4B ticks (1/300s since midnight) + 4B days since 1900-01-01
    let ticks = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as i64;
    let days = i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as i64;
    let epoch = NaiveDateTime::new(
        NaiveDate::from_ymd_opt(1900, 1, 1).unwrap(),
        NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
    );
    let ms = (ticks * 1000) / 300;
    let dt = epoch + Duration::days(days) + Duration::milliseconds(ms);
    Value::DateTime(dt)
}

fn decode_sql_date(bytes: &[u8]) -> Value {
    if bytes.len() < 3 {
        return Value::Null;
    }
    let days = (bytes[0] as u32) | ((bytes[1] as u32) << 8) | ((bytes[2] as u32) << 16);
    let epoch = NaiveDate::from_ymd_opt(1, 1, 1).unwrap();
    match epoch.checked_add_days(chrono::Days::new(days as u64)) {
        Some(d) => Value::Date(d),
        None => Value::Null,
    }
}

fn decode_user_row(rec: &RawRecord<'_>, cols: &[SysColPar]) -> StoredRow {
    let mut values = Vec::with_capacity(cols.len());
    let mut fixed_off: usize = 0;
    let mut bit_byte_off: Option<usize> = None;
    let mut bit_idx: u8 = 0;
    let mut var_idx: usize = 0;

    for (i, col) in cols.iter().enumerate() {
        let is_null = rec.is_null(i);
        if let Some(flen) = fixed_col_byte_len(col.xtype, col.length, col.prec) {
            if col.xtype == 104 {
                // BIT column: packed 8 bits per byte
                let b_off = match bit_byte_off {
                    Some(off) if bit_idx < 8 => off,
                    _ => {
                        let off = fixed_off;
                        fixed_off += 1;
                        bit_byte_off = Some(off);
                        bit_idx = 0;
                        off
                    }
                };
                let val = if is_null {
                    Value::Null
                } else {
                    let b = rec.fixed_data.get(b_off).copied().unwrap_or(0);
                    Value::Bit(((b >> bit_idx) & 1) != 0)
                };
                bit_idx += 1;
                values.push(val);
            } else {
                let slice = rec.fixed_data.get(fixed_off..fixed_off + flen);
                fixed_off += flen;
                if is_null {
                    values.push(Value::Null);
                } else if let Some(s) = slice {
                    let v = match col.xtype {
                        48 => Value::TinyInt(s[0]),
                        52 => Value::SmallInt(i16::from_le_bytes([s[0], s[1]])),
                        56 => Value::Int(i32::from_le_bytes([s[0], s[1], s[2], s[3]])),
                        127 => Value::BigInt(i64::from_le_bytes([
                            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
                        ])),
                        59 => Value::Float(
                            (f32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f64).to_bits(),
                        ),
                        62 => Value::Float(u64::from_le_bytes([
                            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
                        ])),
                        106 | 108 => decode_sql_decimal(s, col.scale),
                        61 => decode_sql_datetime(s),
                        40 => decode_sql_date(s),
                        36 => {
                            let mut arr = [0u8; 16];
                            arr.copy_from_slice(&s[..16]);
                            Value::UniqueIdentifier(uuid::Uuid::from_bytes_le(arr))
                        }
                        175 => Value::Char(String::from_utf8_lossy(s).into_owned()),
                        239 => Value::NChar(decode_utf16le(s)),
                        173 => Value::Binary(s.to_vec()),
                        _ => Value::Null,
                    };
                    values.push(v);
                } else {
                    values.push(Value::Null);
                }
            }
        } else {
            // Variable-length column
            let vslice = rec.var_cols.get(var_idx).and_then(|o| *o);
            var_idx += 1;
            if is_null {
                values.push(Value::Null);
            } else if let Some(s) = vslice {
                let v = match col.xtype {
                    167 => Value::VarChar(String::from_utf8_lossy(s).into_owned()),
                    231 => Value::NVarChar(decode_utf16le(s)),
                    165 => Value::VarBinary(s.to_vec()),
                    _ => Value::NVarChar(decode_utf16le(s)),
                };
                values.push(v);
            } else {
                values.push(Value::Null);
            }
        }
    }

    StoredRow {
        values,
        deleted: false,
    }
}

fn parse_sysschobj_record(rec: &RawRecord<'_>) -> Option<SysSchObj> {
    if rec.fixed_data.len() < 15 {
        return None;
    }
    let id = i32::from_le_bytes([
        rec.fixed_data[0],
        rec.fixed_data[1],
        rec.fixed_data[2],
        rec.fixed_data[3],
    ]);
    let nsid = i32::from_le_bytes([
        rec.fixed_data[4],
        rec.fixed_data[5],
        rec.fixed_data[6],
        rec.fixed_data[7],
    ]);
    let obj_type = String::from_utf8_lossy(&rec.fixed_data[13..15])
        .trim()
        .to_string();
    let name = rec
        .var_cols
        .first()
        .and_then(|o| *o)
        .map(decode_utf16le)
        .unwrap_or_default();
    if obj_type == "U" && !name.is_empty() {
        Some(SysSchObj {
            id,
            nsid,
            obj_type,
            name,
        })
    } else {
        None
    }
}

fn parse_syscolpar_record(rec: &RawRecord<'_>) -> Option<SysColPar> {
    if rec.fixed_data.len() < 27 {
        return None;
    }
    let table_id = i32::from_le_bytes([
        rec.fixed_data[0],
        rec.fixed_data[1],
        rec.fixed_data[2],
        rec.fixed_data[3],
    ]);
    let number = i16::from_le_bytes([rec.fixed_data[4], rec.fixed_data[5]]);
    if number != 0 {
        return None;
    }
    let colid = i32::from_le_bytes([
        rec.fixed_data[6],
        rec.fixed_data[7],
        rec.fixed_data[8],
        rec.fixed_data[9],
    ]);
    let xtype = rec.fixed_data[10];
    let length = i16::from_le_bytes([rec.fixed_data[15], rec.fixed_data[16]]);
    let prec = rec.fixed_data[17];
    let scale = rec.fixed_data[18];
    let status = i32::from_le_bytes([
        rec.fixed_data[23],
        rec.fixed_data[24],
        rec.fixed_data[25],
        rec.fixed_data[26],
    ]);
    let nullable = (status & 1) != 0;
    let name = rec
        .var_cols
        .first()
        .and_then(|o| *o)
        .map(decode_utf16le)
        .unwrap_or_else(|| format!("col_{}", colid));
    Some(SysColPar {
        table_id,
        colid,
        xtype,
        length,
        prec,
        scale,
        nullable,
        name,
    })
}

fn parse_sysrowset_record(rec: &RawRecord<'_>) -> Option<(i64, i32)> {
    if rec.fixed_data.len() < 17 {
        return None;
    }
    let rowsetid = i64::from_le_bytes([
        rec.fixed_data[0],
        rec.fixed_data[1],
        rec.fixed_data[2],
        rec.fixed_data[3],
        rec.fixed_data[4],
        rec.fixed_data[5],
        rec.fixed_data[6],
        rec.fixed_data[7],
    ]);
    let idmajor = i32::from_le_bytes([
        rec.fixed_data[9],
        rec.fixed_data[10],
        rec.fixed_data[11],
        rec.fixed_data[12],
    ]);
    let idminor = i32::from_le_bytes([
        rec.fixed_data[13],
        rec.fixed_data[14],
        rec.fixed_data[15],
        rec.fixed_data[16],
    ]);
    if idminor <= 1 {
        Some((rowsetid, idmajor))
    } else {
        None
    }
}

fn parse_sysallocunit_record(rec: &RawRecord<'_>) -> Option<(u64, i64)> {
    if rec.fixed_data.len() < 17 {
        return None;
    }
    let auid = u64::from_le_bytes([
        rec.fixed_data[0],
        rec.fixed_data[1],
        rec.fixed_data[2],
        rec.fixed_data[3],
        rec.fixed_data[4],
        rec.fixed_data[5],
        rec.fixed_data[6],
        rec.fixed_data[7],
    ]);
    let au_type = rec.fixed_data[8];
    let ownerid = i64::from_le_bytes([
        rec.fixed_data[9],
        rec.fixed_data[10],
        rec.fixed_data[11],
        rec.fixed_data[12],
        rec.fixed_data[13],
        rec.fixed_data[14],
        rec.fixed_data[15],
        rec.fixed_data[16],
    ]);
    if au_type == 1 {
        Some((auid, ownerid))
    } else {
        None
    }
}

/// Extract a `tsql-lite` database snapshot and table rows from one or more
/// `MQDA` streams extracted from an MTF backup set.
pub fn extract_database_from_mdf_streams(
    mqda_streams: &[Vec<u8>],
) -> Result<(DatabaseCatalogSnapshot, HashMap<u32, Vec<StoredRow>>), DbError> {
    if mqda_streams.iter().all(|s| s.len() < MDF_PAGE_SIZE) {
        return Err(DbError::Execution(
            "MTF MQDA stream does not contain any 8KB MDF pages.".into(),
        ));
    }

    let data_pages = collect_leaf_data_pages(mqda_streams);
    if data_pages.is_empty() {
        return Err(DbError::Execution(
            "No readable 8KB MDF data pages found in MQDA stream (backup may be compressed or TDE-encrypted).".into(),
        ));
    }

    // 1. Parse sys.sysschobjs (obj_id = 34)
    let mut user_tables: Vec<SysSchObj> = Vec::new();
    for &(hdr, page) in &data_pages {
        if hdr.obj_id != SYSSCHOBJS_OBJ_ID {
            continue;
        }
        for rec in iter_page_records(page, hdr.slot_cnt) {
            if let Some(obj) = parse_sysschobj_record(&rec) {
                user_tables.push(obj);
            }
        }
    }

    // 2. Parse sys.syscolpars (obj_id = 41)
    let mut cols_by_table: HashMap<i32, Vec<SysColPar>> = HashMap::new();
    for &(hdr, page) in &data_pages {
        if hdr.obj_id != SYSCOLPARS_OBJ_ID {
            continue;
        }
        for rec in iter_page_records(page, hdr.slot_cnt) {
            if let Some(col) = parse_syscolpar_record(&rec) {
                cols_by_table.entry(col.table_id).or_default().push(col);
            }
        }
    }

    // 3. Parse sys.sysrowsets (obj_id = 5) & sys.sysallocunits (obj_id = 7)
    let mut rowset_to_table: HashMap<i64, i32> = HashMap::new();
    for &(hdr, page) in &data_pages {
        if hdr.obj_id != SYSROWSETS_OBJ_ID {
            continue;
        }
        for rec in iter_page_records(page, hdr.slot_cnt) {
            if let Some((rowsetid, idmajor)) = parse_sysrowset_record(&rec) {
                rowset_to_table.insert(rowsetid, idmajor);
            }
        }
    }

    let mut auid_to_table: HashMap<u64, i32> = HashMap::new();
    for &(hdr, page) in &data_pages {
        if hdr.obj_id != SYSALLOCUNITS_OBJ_ID {
            continue;
        }
        for rec in iter_page_records(page, hdr.slot_cnt) {
            if let Some((auid, ownerid)) = parse_sysallocunit_record(&rec) {
                if let Some(&tbl_id) = rowset_to_table.get(&ownerid) {
                    auid_to_table.insert(auid, tbl_id);
                }
            }
        }
    }

    // 4. Build TableDefs & decode user table rows
    let mut tables: Vec<TableDef> = Vec::new();
    let mut table_rows: HashMap<u32, Vec<StoredRow>> = HashMap::new();
    let mut next_synthetic_id: u32 = 1;

    for obj in &user_tables {
        let mut cols = cols_by_table.remove(&obj.id).unwrap_or_default();
        cols.sort_by_key(|c| c.colid);
        if cols.is_empty() {
            continue;
        }

        let synthetic_tbl_id = next_synthetic_id;
        next_synthetic_id += 1;

        let schema_name = if obj.nsid == 1 {
            "dbo".to_string()
        } else {
            format!("schema_{}", obj.nsid)
        };

        let col_defs: Vec<ColumnDef> = cols
            .iter()
            .enumerate()
            .map(|(idx, c)| ColumnDef {
                id: (idx + 1) as u32,
                name: c.name.clone(),
                data_type: sql_xtype_to_datatype(c.xtype, c.length, c.prec, c.scale),
                nullable: c.nullable,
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
            })
            .collect();

        tables.push(TableDef {
            id: synthetic_tbl_id,
            schema_id: 1,
            schema_name,
            name: obj.name.clone(),
            columns: col_defs,
            foreign_keys: Vec::new(),
            check_constraints: Vec::new(),
            unique_constraints: Vec::new(),
        });

        let mut rows = Vec::new();
        for &(hdr, page) in &data_pages {
            let page_belongs = auid_to_table
                .get(&hdr.alloc_unit_id())
                .map(|&tid| tid == obj.id)
                .unwrap_or_else(|| hdr.obj_id == obj.id as u32);
            if !page_belongs {
                continue;
            }
            for rec in iter_page_records(page, hdr.slot_cnt) {
                rows.push(decode_user_row(&rec, &cols));
            }
        }
        table_rows.insert(synthetic_tbl_id, rows);
    }

    let snapshot = DatabaseCatalogSnapshot {
        source_database: "mdf_import".to_string(),
        source_is_user_db: true,
        compatibility_level: 160,
        recovery_model: "FULL".to_string(),
        read_committed_snapshot: false,
        allow_snapshot_isolation: false,
        schemas: vec!["dbo".to_string()],
        tables,
        indexes: Vec::new(),
        views: Vec::new(),
        routines: Vec::new(),
        triggers: Vec::new(),
        sequences: Vec::new(),
        synonyms: Vec::new(),
    };

    Ok((snapshot, table_rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_data_page(obj_id: u32, index_id: u16, page_id: u32, records: &[Vec<u8>]) -> Vec<u8> {
        let mut page = vec![0u8; MDF_PAGE_SIZE];
        page[0] = 1; // header_version
        page[1] = 1; // DATA page
        page[3] = 0; // leaf level
        page[6..8].copy_from_slice(&index_id.to_le_bytes());
        page[22..24].copy_from_slice(&(records.len() as u16).to_le_bytes());
        page[24..28].copy_from_slice(&obj_id.to_le_bytes());
        page[32..36].copy_from_slice(&page_id.to_le_bytes());
        page[36..38].copy_from_slice(&1u16.to_le_bytes());

        let mut cursor = MDF_HEADER_SIZE;
        for (idx, rec) in records.iter().enumerate() {
            page[cursor..cursor + rec.len()].copy_from_slice(rec);
            let slot_pos = MDF_PAGE_SIZE - 2 * (idx + 1);
            page[slot_pos..slot_pos + 2].copy_from_slice(&(cursor as u16).to_le_bytes());
            cursor += rec.len();
        }
        page[30..32].copy_from_slice(&(cursor as u16).to_le_bytes());
        page
    }

    fn make_primary_record(
        fixed: &[u8],
        num_cols: u16,
        null_bitmap: &[u8],
        var_cols: &[&[u8]],
    ) -> Vec<u8> {
        let mut status_a = 0x10u8; // has null bitmap
        if !var_cols.is_empty() {
            status_a |= 0x20;
        }
        let fixed_end = (4 + fixed.len()) as u16;
        let mut rec = Vec::new();
        rec.push(status_a);
        rec.push(0);
        rec.extend_from_slice(&fixed_end.to_le_bytes());
        rec.extend_from_slice(fixed);
        rec.extend_from_slice(&num_cols.to_le_bytes());
        rec.extend_from_slice(null_bitmap);
        if !var_cols.is_empty() {
            rec.extend_from_slice(&(var_cols.len() as u16).to_le_bytes());
            let mut end = rec.len() + var_cols.len() * 2;
            for v in var_cols {
                end += v.len();
                rec.extend_from_slice(&(end as u16).to_le_bytes());
            }
            for v in var_cols {
                rec.extend_from_slice(v);
            }
        }
        rec
    }

    #[test]
    fn test_mdf_page_header_parse_and_alloc_unit_id() {
        let page = make_data_page(34, 1, 42, &[]);
        let hdr = MdfPageHeader::parse(&page).expect("valid header");
        assert_eq!(hdr.page_type, 1);
        assert_eq!(hdr.obj_id, 34);
        assert_eq!(hdr.index_id, 1);
        assert_eq!(hdr.page_id, 42);
        assert_eq!(hdr.alloc_unit_id(), (1u64 << 48) | (34u64 << 16));

        // Reject invalid header version or invalid page type
        let mut bad = page.clone();
        bad[0] = 2;
        assert!(MdfPageHeader::parse(&bad).is_none());
        let mut bad_type = page;
        bad_type[1] = 0;
        assert!(MdfPageHeader::parse(&bad_type).is_none());
    }

    #[test]
    fn test_find_mdf_page_alignment_with_zero_and_two_byte_prefix() {
        let p1 = make_data_page(34, 0, 10, &[]);
        assert_eq!(find_mdf_page_alignment(&p1), Some(0));

        // SQL Server MQDA prepends a 2-byte pad before 8KB pages
        let mut with_2b_prefix = vec![0x00, 0x00];
        with_2b_prefix.extend_from_slice(&p1);
        assert_eq!(find_mdf_page_alignment(&with_2b_prefix), Some(2));

        // Buffers smaller than 8KB return None
        assert_eq!(find_mdf_page_alignment(&[0u8; 512]), None);
    }

    #[test]
    fn test_decode_sql_decimal_datetime_and_date() {
        // Positive 123.45 (sign=1, mag=12345, scale=2)
        let mut pos_dec = vec![1u8];
        pos_dec.extend_from_slice(&12345u32.to_le_bytes());
        assert_eq!(decode_sql_decimal(&pos_dec, 2), Value::Decimal(12345, 2));

        // Negative -50.25 (sign=0, mag=5025, scale=2)
        let mut neg_dec = vec![0u8];
        neg_dec.extend_from_slice(&5025u32.to_le_bytes());
        assert_eq!(decode_sql_decimal(&neg_dec, 2), Value::Decimal(-5025, 2));

        // DATE: 2026-04-15 is 739720 days since 0001-01-01
        let d = NaiveDate::from_ymd_opt(2026, 4, 15).unwrap();
        let days = (d - NaiveDate::from_ymd_opt(1, 1, 1).unwrap()).num_days() as u32;
        let date_bytes = [
            (days & 0xFF) as u8,
            ((days >> 8) & 0xFF) as u8,
            ((days >> 16) & 0xFF) as u8,
        ];
        assert_eq!(decode_sql_date(&date_bytes), Value::Date(d));

        // DATETIME: 1900-01-02 12:00:00 (days=1, ticks=12*3600*300 = 12_960_000)
        let mut dt_bytes = Vec::new();
        dt_bytes.extend_from_slice(&(12_960_000u32).to_le_bytes());
        dt_bytes.extend_from_slice(&1i32.to_le_bytes());
        let expected_dt = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(1900, 1, 2).unwrap(),
            NaiveTime::from_hms_opt(12, 0, 0).unwrap(),
        );
        assert_eq!(decode_sql_datetime(&dt_bytes), Value::DateTime(expected_dt));
    }

    #[test]
    fn test_decode_user_row_with_fixed_packed_bit_null_and_var_cols() {
        let cols = vec![
            SysColPar {
                table_id: 100,
                colid: 1,
                xtype: 56, // INT
                length: 4,
                prec: 10,
                scale: 0,
                nullable: false,
                name: "Id".into(),
            },
            SysColPar {
                table_id: 100,
                colid: 2,
                xtype: 104, // BIT
                length: 1,
                prec: 1,
                scale: 0,
                nullable: false,
                name: "FlagA".into(),
            },
            SysColPar {
                table_id: 100,
                colid: 3,
                xtype: 104, // BIT (packed into same byte)
                length: 1,
                prec: 1,
                scale: 0,
                nullable: false,
                name: "FlagB".into(),
            },
            SysColPar {
                table_id: 100,
                colid: 4,
                xtype: 167, // VARCHAR (NULL)
                length: 50,
                prec: 0,
                scale: 0,
                nullable: true,
                name: "Note".into(),
            },
        ];

        let mut fixed = Vec::new();
        fixed.extend_from_slice(&7i32.to_le_bytes());
        fixed.push(0b0000_0001); // FlagA=1, FlagB=0
        let raw = make_primary_record(&fixed, 4, &[0b0000_1000], &[b""]);
        let page = make_data_page(100, 0, 1, &[raw]);
        let recs = iter_page_records(&page, 1);
        assert_eq!(recs.len(), 1);
        let row = decode_user_row(&recs[0], &cols);
        assert_eq!(
            row.values,
            vec![
                Value::Int(7),
                Value::Bit(true),
                Value::Bit(false),
                Value::Null,
            ]
        );
    }

    #[test]
    fn test_system_catalog_record_decoders() {
        // sysschobjs user table "Users"
        let mut sch_fixed = vec![0u8; 15];
        sch_fixed[0..4].copy_from_slice(&500i32.to_le_bytes());
        sch_fixed[4..8].copy_from_slice(&1i32.to_le_bytes());
        sch_fixed[13..15].copy_from_slice(b"U ");
        let name_utf16: Vec<u8> = "Users".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let sch_raw = make_primary_record(&sch_fixed, 2, &[0], &[&name_utf16]);
        let page = make_data_page(SYSSCHOBJS_OBJ_ID, 0, 1, &[sch_raw]);
        let obj = parse_sysschobj_record(&iter_page_records(&page, 1)[0]).expect("user table");
        assert_eq!(obj.id, 500);
        assert_eq!(obj.nsid, 1);
        assert_eq!(obj.name, "Users");

        // sysrowsets + sysallocunits
        let mut rs_fixed = vec![0u8; 17];
        rs_fixed[0..8].copy_from_slice(&9999i64.to_le_bytes());
        rs_fixed[9..13].copy_from_slice(&500i32.to_le_bytes());
        rs_fixed[13..17].copy_from_slice(&1i32.to_le_bytes());
        let rs_raw = make_primary_record(&rs_fixed, 3, &[0], &[]);
        let rs_page = make_data_page(SYSROWSETS_OBJ_ID, 0, 2, &[rs_raw]);
        assert_eq!(
            parse_sysrowset_record(&iter_page_records(&rs_page, 1)[0]),
            Some((9999, 500))
        );

        let mut au_fixed = vec![0u8; 17];
        au_fixed[0..8].copy_from_slice(&123456u64.to_le_bytes());
        au_fixed[8] = 1; // IN_ROW_DATA
        au_fixed[9..17].copy_from_slice(&9999i64.to_le_bytes());
        let au_raw = make_primary_record(&au_fixed, 3, &[0], &[]);
        let au_page = make_data_page(SYSALLOCUNITS_OBJ_ID, 0, 3, &[au_raw]);
        assert_eq!(
            parse_sysallocunit_record(&iter_page_records(&au_page, 1)[0]),
            Some((123456, 9999))
        );
    }
}

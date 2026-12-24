//! Pure SQL Server 2022 user index B-tree builder, key comparator, and constraint encoders.
//!
//! Produces `DBCC CHECKDB`-clean SQL Server 2022:
//! - Clustered (`indid = 1`) and Non-Clustered (`indid >= 2`) B-tree leaf & internal pages
//! - `rec_type = 3` (`0x16` / `0x36`) SQL Server index records (both clustered-key and 8B heap-RID locators)
//! - `syscolpars.idtval` identity seed/increment/last-value payloads
//! - `sysschobjs.status` foreign-key referential action flags

use std::cmp::Ordering;

use crate::ast::ReferentialAction;
use crate::catalog::{ColumnDef, IdentityDef};
use crate::types::{DataType, Value};

use super::mdf::{MDF_HEADER_SIZE, MDF_PAGE_SIZE};
use super::mdf_alloc::{pfs_fullness_code, MdfFileImage, PFS_ALLOCATED_UNIFORM};
use super::mdf_checksum::{
    apply_mdf_page_checksum, write_mdf_page_header, MdfPageHeaderSpec, MDF_FLAG_CHECKSUM,
};
use super::mdf_encoder::{
    compute_table_column_layouts, encode_sql_date, encode_sql_datetime, encode_sql_datetimeoffset,
    encode_sql_decimal, encode_sql_smalldatetime, encode_sql_time, encode_utf16le,
};
use super::sql_variant_codec::parse_datetimeoffset_parts;
use super::tsql_export::encode_cp1252;

/// SQL Server `UNIQUEIDENTIFIER` comparison byte order (last 6 bytes most significant, then groups 3, 2, 1).
pub fn uuid_sqlserver_sort_key(u: &uuid::Uuid) -> [u8; 16] {
    let b = u.as_bytes();
    [
        b[10], b[11], b[12], b[13], b[14], b[15], b[8], b[9], b[6], b[7], b[4], b[5], b[0], b[1],
        b[2], b[3],
    ]
}

/// Map a character to its `(primary_weight, diacritic_weight)` under SQL Server's
/// `SQL_Latin1_General_CP1_CI_AS` collation:
/// - Control/whitespace < punctuation/symbols (including `_`) < digits (`0`-`9`) < letters (`a`-`z`).
/// - Case-insensitive (`'A'` == `'a'`), accent-sensitive (base letter first, then diacritic weight).
fn sql_latin1_ci_as_weights(c: char) -> (u32, u8) {
    let lc = match c {
        'A'..='Z' => (c as u8 + 32) as char,
        '\u{00C0}'..='\u{00D6}' | '\u{00D8}'..='\u{00DE}' => {
            char::from_u32(c as u32 + 32).unwrap_or(c)
        }
        '\u{0178}' => '\u{00FF}', // Ÿ -> ÿ
        _ => c,
    };
    match lc {
        // Control & whitespace
        '\0'..=' ' => (0x0001_0000 + lc as u32, 0),
        // Punctuation & symbols (all sort BEFORE digits '0'-'9' in SQL_Latin1_General_CP1_CI_AS)
        '!'..='/' | ':'..='@' | '['..='`' | '{'..='~' => (0x0002_0000 + lc as u32, 0),
        // Digits
        '0'..='9' => (0x0003_0000 + (lc as u32 - '0' as u32), 0),
        // Basic Latin letters
        'a'..='z' => (0x0004_0000 + (lc as u32 - 'a' as u32), 0),
        // Latin-1 accented letters share primary weight with their base letter,
        // differentiated on the secondary (accent-sensitive) pass.
        'à' => (0x0004_0000, 1),
        'á' => (0x0004_0000, 2),
        'â' => (0x0004_0000, 3),
        'ã' => (0x0004_0000, 4),
        'ä' => (0x0004_0000, 5),
        'å' => (0x0004_0000, 6),
        'ç' => (0x0004_0000 + ('c' as u32 - 'a' as u32), 1),
        'è' => (0x0004_0000 + ('e' as u32 - 'a' as u32), 1),
        'é' => (0x0004_0000 + ('e' as u32 - 'a' as u32), 2),
        'ê' => (0x0004_0000 + ('e' as u32 - 'a' as u32), 3),
        'ë' => (0x0004_0000 + ('e' as u32 - 'a' as u32), 4),
        'ì' => (0x0004_0000 + ('i' as u32 - 'a' as u32), 1),
        'í' => (0x0004_0000 + ('i' as u32 - 'a' as u32), 2),
        'î' => (0x0004_0000 + ('i' as u32 - 'a' as u32), 3),
        'ï' => (0x0004_0000 + ('i' as u32 - 'a' as u32), 4),
        'ñ' => (0x0004_0000 + ('n' as u32 - 'a' as u32), 1),
        'ò' => (0x0004_0000 + ('o' as u32 - 'a' as u32), 1),
        'ó' => (0x0004_0000 + ('o' as u32 - 'a' as u32), 2),
        'ô' => (0x0004_0000 + ('o' as u32 - 'a' as u32), 3),
        'õ' => (0x0004_0000 + ('o' as u32 - 'a' as u32), 4),
        'ö' => (0x0004_0000 + ('o' as u32 - 'a' as u32), 5),
        'ø' => (0x0004_0000 + ('o' as u32 - 'a' as u32), 6),
        'ù' => (0x0004_0000 + ('u' as u32 - 'a' as u32), 1),
        'ú' => (0x0004_0000 + ('u' as u32 - 'a' as u32), 2),
        'û' => (0x0004_0000 + ('u' as u32 - 'a' as u32), 3),
        'ü' => (0x0004_0000 + ('u' as u32 - 'a' as u32), 4),
        'ý' => (0x0004_0000 + ('y' as u32 - 'a' as u32), 1),
        'ÿ' => (0x0004_0000 + ('y' as u32 - 'a' as u32), 2),
        other => (0x0005_0000 + other.to_lowercase().next().unwrap_or(other) as u32, 0),
    }
}

fn compare_sql_latin1_ci_as(a: &str, b: &str) -> Ordering {
    let ta = a.trim_end_matches(' ');
    let tb = b.trim_end_matches(' ');
    let mut ia = ta.chars();
    let mut ib = tb.chars();
    let mut secondary_ord = Ordering::Equal;
    loop {
        match (ia.next(), ib.next()) {
            (Some(ca), Some(cb)) => {
                let (pa, da) = sql_latin1_ci_as_weights(ca);
                let (pb, db) = sql_latin1_ci_as_weights(cb);
                match pa.cmp(&pb) {
                    Ordering::Equal => {
                        if secondary_ord == Ordering::Equal {
                            secondary_ord = da.cmp(&db);
                        }
                    }
                    ord => return ord,
                }
            }
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return secondary_ord,
        }
    }
}

/// Pure SQL Server `SQL_Latin1_General_CP1_CI_AS` index key comparator (`NULL` sorts first).
pub fn compare_sql_key_values(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,
        (Value::Bit(x), Value::Bit(y)) => x.cmp(y),
        (Value::TinyInt(x), Value::TinyInt(y)) => x.cmp(y),
        (Value::SmallInt(x), Value::SmallInt(y)) => x.cmp(y),
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (Value::BigInt(x), Value::BigInt(y)) => x.cmp(y),
        (Value::Float(x), Value::Float(y)) => f64::from_bits(*x).total_cmp(&f64::from_bits(*y)),
        (Value::Money(x), Value::Money(y)) => x.cmp(y),
        (Value::SmallMoney(x), Value::SmallMoney(y)) => x.cmp(y),
        (Value::Decimal(ux, sx), Value::Decimal(uy, sy)) => {
            if sx == sy {
                ux.cmp(uy)
            } else if sx < sy {
                let mul = 10i128.checked_pow((*sy - *sx) as u32).unwrap_or(1);
                ux.saturating_mul(mul).cmp(uy)
            } else {
                let mul = 10i128.checked_pow((*sx - *sy) as u32).unwrap_or(1);
                ux.cmp(&uy.saturating_mul(mul))
            }
        }
        (Value::Date(x), Value::Date(y)) => x.cmp(y),
        (Value::Time(x), Value::Time(y)) => x.cmp(y),
        (Value::SmallDateTime(x), Value::SmallDateTime(y)) => x.cmp(y),
        (Value::DateTime(x), Value::DateTime(y)) => x.cmp(y),
        (Value::DateTime2(x), Value::DateTime2(y)) => x.cmp(y),
        (Value::DateTimeOffset(x), Value::DateTimeOffset(y)) => {
            match (parse_datetimeoffset_parts(x), parse_datetimeoffset_parts(y)) {
                (Some((ux, ox)), Some((uy, oy))) => ux.cmp(&uy).then_with(|| ox.cmp(&oy)),
                _ => x.cmp(y),
            }
        }
        (Value::UniqueIdentifier(x), Value::UniqueIdentifier(y)) => {
            uuid_sqlserver_sort_key(x).cmp(&uuid_sqlserver_sort_key(y))
        }
        (
            Value::Char(x) | Value::VarChar(x) | Value::NChar(x) | Value::NVarChar(x),
            Value::Char(y) | Value::VarChar(y) | Value::NChar(y) | Value::NVarChar(y),
        ) => compare_sql_latin1_ci_as(x, y),
        (Value::Binary(x) | Value::VarBinary(x), Value::Binary(y) | Value::VarBinary(y)) => {
            x.cmp(y)
        }
        _ => a.to_string_value().cmp(&b.to_string_value()),
    }
}

/// Pure function: returns `true` if `ty` can serve as a SQL Server B-tree index key column.
pub fn is_indexable_key_type(ty: &DataType) -> bool {
    match ty {
        DataType::VarChar { max_len } | DataType::VarBinary { max_len } => {
            *max_len > 0 && *max_len <= 8000 && *max_len != u16::MAX
        }
        DataType::NVarChar { max_len } => *max_len > 0 && *max_len <= 4000 && *max_len != u16::MAX,
        DataType::Xml | DataType::SqlVariant | DataType::Vector { .. } => false,
        _ => true,
    }
}

/// Pure function: encode SQL Server `syscolpars.idtval` bytes
/// (`[last_val: w][increment: w][seed: w][is_unused: 1B]`).
pub fn encode_identity_idtval(
    xtype: u8,
    ident: &IdentityDef,
    last_val_opt: Option<i64>,
) -> Option<Vec<u8>> {
    let (last, unused): (i64, u8) = match last_val_opt {
        Some(v) => (v, 0u8),
        None => (0i64, 1u8),
    };
    let mut out = Vec::with_capacity(25);
    match xtype {
        48 => {
            out.push(last as u8);
            out.push(ident.increment as i8 as u8);
            out.push(ident.seed as u8);
            out.push(unused);
        }
        52 => {
            out.extend_from_slice(&(last as i16).to_le_bytes());
            out.extend_from_slice(&(ident.increment as i16).to_le_bytes());
            out.extend_from_slice(&(ident.seed as i16).to_le_bytes());
            out.push(unused);
        }
        56 => {
            out.extend_from_slice(&(last as i32).to_le_bytes());
            out.extend_from_slice(&(ident.increment as i32).to_le_bytes());
            out.extend_from_slice(&(ident.seed as i32).to_le_bytes());
            out.push(unused);
        }
        127 => {
            out.extend_from_slice(&last.to_le_bytes());
            out.extend_from_slice(&ident.increment.to_le_bytes());
            out.extend_from_slice(&ident.seed.to_le_bytes());
            out.push(unused);
        }
        _ => return None,
    }
    Some(out)
}

/// Pure function: encode SQL Server `sysschobjs.status` for a `FOREIGN KEY` (`type = 'F '`).
pub fn encode_fk_status(
    on_delete: &ReferentialAction,
    on_update: &ReferentialAction,
    enabled: bool,
) -> u32 {
    let bits = |a: &ReferentialAction| -> u32 {
        match a {
            ReferentialAction::NoAction => 0,
            ReferentialAction::Cascade => 1,
            ReferentialAction::SetNull => 2,
            ReferentialAction::SetDefault => 3,
        }
    };
    let mut st = (bits(on_delete) << 14) | (bits(on_update) << 12);
    if !enabled {
        st |= 0x01;
    }
    st
}

/// Physical layout for one column inside a SQL Server `rec_type = 3` index record (`0x16`/`0x36`).
#[derive(Debug, Clone)]
pub struct MdfIndexColLayout {
    pub rscolid: u32,
    pub xtype: u8,
    pub length: i16,
    pub scale: u8,
    pub collation_id: u32,
    pub is_var: bool,
    pub rscols_ti: u32,
    /// Offset inside `rec_type = 3` record (`1, 5, ...` for fixed; `-1, -2, ...` for var).
    pub leaf_offset: i16,
    pub bit_pos: u16,
    pub nullable: bool,
    /// 1-based key ordinal (`1..=K`) for index key columns, `0` for non-key included/locator columns.
    pub ordkey: u16,
    /// `sys.sysrscols.nullbit`: `(ordkey << 16) | rscolid` when `ordkey > 0`, else `rscolid`.
    pub nullbit: u32,
}

/// Pure function: compute physical `rec_type = 3` index record column layouts and `pminlen`
/// (1-byte `status_a` + total fixed column bytes).
///
/// Each entry in `cols` is `(col_def_or_rid, ordkey)` where `None` represents a synthetic 8-byte
/// Heap RID locator (`BINARY(8)`, `ti = 0x08AD`, `NOT NULL`).
pub fn compute_index_column_layouts(
    cols: &[(Option<&ColumnDef>, u16)],
) -> (Vec<MdfIndexColLayout>, u16) {
    let mut out = Vec::with_capacity(cols.len());
    let mut fixed_cursor: usize = 1; // 1-byte statusA header in rec_type=3 index records
    let mut bit_byte_off: Option<usize> = None;
    let mut bit_idx: u16 = 0;
    let mut var_ord: i16 = 0;

    for (i, &(col_opt, ordkey)) in cols.iter().enumerate() {
        let rscolid = (i + 1) as u32;
        let nullbit = if ordkey > 0 {
            ((ordkey as u32) << 16) | rscolid
        } else {
            rscolid
        };

        if let Some(col) = col_opt {
            let (single_lay, _) = compute_table_column_layouts(std::slice::from_ref(col));
            let lay = &single_lay[0];
            let (leaf_offset, bit_pos) = if !lay.is_var {
                if lay.xtype == 104 {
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
                    fixed_cursor += lay.length as usize;
                    (off as i16, 0)
                }
            } else {
                var_ord += 1;
                (-var_ord, 0)
            };

            out.push(MdfIndexColLayout {
                rscolid,
                xtype: lay.xtype,
                length: lay.length,
                scale: lay.scale,
                collation_id: lay.collation_id,
                is_var: lay.is_var,
                rscols_ti: lay.rscols_ti,
                leaf_offset,
                bit_pos,
                nullable: col.nullable,
                ordkey,
                nullbit,
            });
        } else {
            // Synthetic 8-byte Heap RID locator: BINARY(8), ti = 0x08AD
            let off = fixed_cursor;
            fixed_cursor += 8;
            out.push(MdfIndexColLayout {
                rscolid,
                xtype: 173,
                length: 8,
                scale: 0,
                collation_id: 0,
                is_var: false,
                rscols_ti: 0x08AD,
                leaf_offset: off as i16,
                bit_pos: 0,
                nullable: false,
                ordkey,
                nullbit,
            });
        }
    }

    (out, fixed_cursor as u16)
}

/// Encode a single fixed or variable value into an index record buffer.
fn encode_index_fixed_slot(fixed: &mut [u8], lay: &MdfIndexColLayout, val: &Value) -> bool {
    let off = lay.leaf_offset as usize;
    match (lay.xtype, val) {
        (104, Value::Bit(b)) => {
            if *b {
                fixed[off] |= 1u8 << lay.bit_pos;
            }
            true
        }
        (48, Value::TinyInt(v)) => {
            fixed[off] = *v;
            true
        }
        (52, Value::SmallInt(v)) => {
            fixed[off..off + 2].copy_from_slice(&v.to_le_bytes());
            true
        }
        (56, Value::Int(v)) => {
            fixed[off..off + 4].copy_from_slice(&v.to_le_bytes());
            true
        }
        (127, Value::BigInt(v)) => {
            fixed[off..off + 8].copy_from_slice(&v.to_le_bytes());
            true
        }
        (62, Value::Float(bits)) => {
            fixed[off..off + 8].copy_from_slice(&bits.to_le_bytes());
            true
        }
        (60, Value::Money(scaled)) => {
            fixed[off..off + 8].copy_from_slice(&(*scaled as i64).to_le_bytes());
            true
        }
        (122, Value::SmallMoney(scaled)) => {
            fixed[off..off + 4].copy_from_slice(&(*scaled as i32).to_le_bytes());
            true
        }
        (106 | 108, Value::Decimal(unscaled, vscale)) => {
            let b = encode_sql_decimal(*unscaled, *vscale, lay.scale, lay.length as usize);
            fixed[off..off + b.len()].copy_from_slice(&b);
            true
        }
        (40, Value::Date(d)) => {
            fixed[off..off + 3].copy_from_slice(&encode_sql_date(*d));
            true
        }
        (41, Value::Time(t)) => {
            let b = encode_sql_time(*t, lay.scale);
            fixed[off..off + b.len()].copy_from_slice(&b);
            true
        }
        (58, Value::SmallDateTime(dt)) => {
            fixed[off..off + 4].copy_from_slice(&encode_sql_smalldatetime(*dt));
            true
        }
        (61, Value::DateTime(dt)) => {
            fixed[off..off + 8].copy_from_slice(&encode_sql_datetime(*dt));
            true
        }
        (42, Value::DateTime2(dt)) => {
            let tb = encode_sql_time(dt.time(), lay.scale);
            let db = encode_sql_date(dt.date());
            fixed[off..off + tb.len()].copy_from_slice(&tb);
            fixed[off + tb.len()..off + tb.len() + 3].copy_from_slice(&db);
            true
        }
        (43, Value::DateTimeOffset(s)) => {
            if let Some(b) = encode_sql_datetimeoffset(s, lay.scale) {
                fixed[off..off + b.len()].copy_from_slice(&b);
                true
            } else {
                false
            }
        }
        (36, Value::UniqueIdentifier(u)) => {
            fixed[off..off + 16].copy_from_slice(&u.to_bytes_le());
            true
        }
        (175, Value::Char(s) | Value::VarChar(s)) => {
            let n = lay.length as usize;
            fixed[off..off + n].fill(b' ');
            let sb = encode_cp1252(s);
            let cn = sb.len().min(n);
            fixed[off..off + cn].copy_from_slice(&sb[..cn]);
            true
        }
        (239, Value::NChar(s) | Value::NVarChar(s)) => {
            let n = lay.length as usize;
            for pair in fixed[off..off + n].as_chunks_mut::<2>().0 {
                *pair = 0x0020u16.to_le_bytes();
            }
            let u16b = encode_utf16le(s);
            let cn = u16b.len().min(n);
            fixed[off..off + cn].copy_from_slice(&u16b[..cn]);
            true
        }
        (173 | 189, Value::Binary(b) | Value::VarBinary(b)) => {
            let n = lay.length as usize;
            let cn = b.len().min(n);
            fixed[off..off + cn].copy_from_slice(&b[..cn]);
            true
        }
        _ => false,
    }
}

fn encode_index_var_slot(lay: &MdfIndexColLayout, val: &Value) -> Vec<u8> {
    match (lay.xtype, val) {
        (167, Value::VarChar(s) | Value::Char(s) | Value::NVarChar(s) | Value::NChar(s)) => {
            encode_cp1252(s)
        }
        (231, Value::NVarChar(s) | Value::NChar(s) | Value::VarChar(s) | Value::Char(s)) => {
            encode_utf16le(s)
        }
        (165, Value::VarBinary(b) | Value::Binary(b)) => b.clone(),
        _ => Vec::new(),
    }
}

/// Pure function: encode a SQL Server non-clustered index **leaf** record (`rec_type = 3`:
/// `0x16` when fixed-only, `0x36` when variable-length columns are present).
pub fn encode_index_leaf_record(
    layouts: &[MdfIndexColLayout],
    pminlen: u16,
    values: &[Value],
) -> Vec<u8> {
    let num_cols = layouts.len();
    let bitmap_len = num_cols.div_ceil(8);
    let mut fixed = vec![0u8; pminlen as usize];
    let mut null_bitmap = vec![0u8; bitmap_len];
    let mut var_payloads: Vec<Vec<u8>> = Vec::new();

    for (i, lay) in layouts.iter().enumerate() {
        let val = values.get(i).unwrap_or(&Value::Null);
        if matches!(val, Value::Null) {
            null_bitmap[i / 8] |= 1u8 << (i % 8);
            if lay.is_var {
                var_payloads.push(Vec::new());
            }
            continue;
        }
        if !lay.is_var {
            if !encode_index_fixed_slot(&mut fixed, lay, val) {
                null_bitmap[i / 8] |= 1u8 << (i % 8);
            }
        } else {
            var_payloads.push(encode_index_var_slot(lay, val));
        }
    }

    let has_var = !var_payloads.is_empty() && var_payloads.iter().any(|v| !v.is_empty());
    fixed[0] = if has_var { 0x36 } else { 0x16 };

    let mut rec = fixed;
    rec.extend_from_slice(&(num_cols as u16).to_le_bytes());
    rec.extend_from_slice(&null_bitmap);
    if has_var {
        while var_payloads.last().is_some_and(|v| v.is_empty()) {
            var_payloads.pop();
        }
        rec.extend_from_slice(&(var_payloads.len() as u16).to_le_bytes());
        let mut end = rec.len() + var_payloads.len() * 2;
        for vp in &var_payloads {
            end += vp.len();
            rec.extend_from_slice(&(end as u16).to_le_bytes());
        }
        for vp in &var_payloads {
            rec.extend_from_slice(vp);
        }
    }
    rec
}

/// Pure function: encode a SQL Server internal B-tree separator record (`rec_type = 3`,
/// `0x16`/`0x36`) pointing to `(child_page_id, file_id = 1)`.
///
/// For slot 0 of an internal page (`is_first == true`), key columns are zero/empty.
/// The 6-byte child page pointer (`child_page_id: u32 LE, file_id=1: u16 LE`) immediately
/// follows the fixed key columns (so `internal_pminlen = key_pminlen + 6`).
pub fn encode_index_internal_record(
    key_layouts: &[MdfIndexColLayout],
    key_pminlen: u16,
    key_values: &[Value],
    child_page_id: u32,
    is_first: bool,
) -> Vec<u8> {
    let internal_fixed_len = (key_pminlen as usize) + 6;
    let num_cols = key_layouts.len() + 1; // key columns + 6-byte child page pointer
    let bitmap_len = num_cols.div_ceil(8);
    let mut fixed = vec![0u8; internal_fixed_len];
    let mut null_bitmap = vec![0u8; bitmap_len];
    let mut var_payloads: Vec<Vec<u8>> = Vec::new();

    if !is_first {
        for (i, lay) in key_layouts.iter().enumerate() {
            let val = key_values.get(i).unwrap_or(&Value::Null);
            if matches!(val, Value::Null) {
                null_bitmap[i / 8] |= 1u8 << (i % 8);
                if lay.is_var {
                    var_payloads.push(Vec::new());
                }
                continue;
            }
            if !lay.is_var {
                if !encode_index_fixed_slot(&mut fixed, lay, val) {
                    null_bitmap[i / 8] |= 1u8 << (i % 8);
                }
            } else {
                var_payloads.push(encode_index_var_slot(lay, val));
            }
        }
    }

    // 6-byte child page pointer at end of fixed portion
    let ptr_off = key_pminlen as usize;
    fixed[ptr_off..ptr_off + 4].copy_from_slice(&child_page_id.to_le_bytes());
    fixed[ptr_off + 4..ptr_off + 6].copy_from_slice(&1u16.to_le_bytes());

    let has_var = !var_payloads.is_empty() && var_payloads.iter().any(|v| !v.is_empty());
    fixed[0] = if has_var { 0x36 } else { 0x16 };

    let mut rec = fixed;
    rec.extend_from_slice(&(num_cols as u16).to_le_bytes());
    rec.extend_from_slice(&null_bitmap);
    if has_var {
        while var_payloads.last().is_some_and(|v| v.is_empty()) {
            var_payloads.pop();
        }
        rec.extend_from_slice(&(var_payloads.len() as u16).to_le_bytes());
        let mut end = rec.len() + var_payloads.len() * 2;
        for vp in &var_payloads {
            end += vp.len();
            rec.extend_from_slice(&(end as u16).to_le_bytes());
        }
        for vp in &var_payloads {
            rec.extend_from_slice(vp);
        }
    }
    rec
}

/// Encode an 8-byte SQL Server Heap RID (`page_id: u32 LE, file_id: u16 LE, slot_id: u16 LE`).
pub fn encode_heap_rid(page_id: u32, file_id: u16, slot_id: u16) -> Value {
    let mut b = [0u8; 8];
    b[0..4].copy_from_slice(&page_id.to_le_bytes());
    b[4..6].copy_from_slice(&file_id.to_le_bytes());
    b[6..8].copy_from_slice(&slot_id.to_le_bytes());
    Value::Binary(b.to_vec())
}

/// Compare two 8-byte Heap RID values in SQL Server's numeric `(file_id, page_id, slot_id)` order
/// rather than raw little-endian byte order.
pub fn compare_heap_rid(a: &Value, b: &Value) -> Ordering {
    let decode = |v: &Value| -> Option<(u16, u32, u16)> {
        if let Value::Binary(bytes) = v {
            if bytes.len() == 8 {
                let page_id = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
                let file_id = u16::from_le_bytes(bytes[4..6].try_into().ok()?);
                let slot_id = u16::from_le_bytes(bytes[6..8].try_into().ok()?);
                return Some((file_id, page_id, slot_id));
            }
        }
        None
    };
    match (decode(a), decode(b)) {
        (Some(ra), Some(rb)) => ra.cmp(&rb),
        _ => compare_sql_key_values(a, b),
    }
}

/// Compare two index leaf value tuples; when `has_trailing_heap_rid` is `true`, the final element
/// is compared as an 8-byte Heap RID `(file_id, page_id, slot_id)` instead of raw LE bytes.
pub fn compare_index_entry_values(a: &[Value], b: &[Value], has_trailing_heap_rid: bool) -> Ordering {
    let len = a.len().min(b.len());
    for i in 0..len {
        let ord = if has_trailing_heap_rid && i + 1 == len {
            compare_heap_rid(&a[i], &b[i])
        } else {
            compare_sql_key_values(&a[i], &b[i])
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

/// Result of writing a user clustered (`page_type = 1`) or non-clustered (`page_type = 2`) B-tree.
#[derive(Debug, Clone)]
pub struct UserBTreeResult {
    pub extents: Vec<u32>,
    pub first_leaf_pid: u32,
    pub root_pid: u32,
    pub leaf_page_count: usize,
    pub total_page_count: usize,
    pub max_leaf_len: u32,
    pub max_int_len: u16,
    pub min_int_len: u16,
}

/// Write a doubly-linked multi-level SQL Server B-tree for a user clustered or non-clustered index.
///
/// `entries` must already be sorted in index key order; each item is `(encoded_leaf_record, key_values)`.
/// Returns allocation/page stats for `sys.sysallocunits`, `sys.sysrowsets`, and `IAM`.
#[allow(clippy::too_many_arguments)]
pub fn write_user_btree_pages(
    image: &mut MdfFileImage,
    au_obj_id: u32,
    au_index_id: u16,
    leaf_page_type: u8, // 1 = clustered data leaf, 2 = non-clustered index leaf
    leaf_pminlen: u16,
    key_layouts: &[MdfIndexColLayout],
    key_pminlen: u16,
    entries: &[(Vec<u8>, Vec<Value>)],
) -> Result<UserBTreeResult, String> {
    let mut extents: Vec<u32> = Vec::new();
    let mut cur_ext_pages_remaining: Vec<u32> = Vec::new();
    let mut total_pages: usize = 0;

    let mut alloc_page = |img: &mut MdfFileImage| -> Result<u32, String> {
        total_pages += 1;
        if let Some(pid) = cur_ext_pages_remaining.pop() {
            return Ok(pid);
        }
        let ext = img.alloc_uniform_extent()?;
        extents.push(ext);
        let base = ext * 8;
        for p in (base + 1..base + 8).rev() {
            cur_ext_pages_remaining.push(p);
        }
        Ok(base)
    };

    const MAX_REC_BYTES: usize = MDF_PAGE_SIZE - MDF_HEADER_SIZE - 2;

    // 1. Pack leaf records into pages (always at least 1 leaf page, even for empty tables/indexes)
    let mut leaf_batches: Vec<(Vec<&[u8]>, Vec<Value>)> = Vec::new();
    let mut max_leaf_len: u32 = leaf_pminlen as u32;
    {
        let mut cur_recs: Vec<&[u8]> = Vec::new();
        let mut cur_first_key: Vec<Value> = Vec::new();
        let mut cur_bytes = MDF_HEADER_SIZE;
        for (rec, keys) in entries {
            if rec.len() > MAX_REC_BYTES {
                return Err(format!(
                    "Index leaf record ({} bytes) exceeds 8KB MDF page capacity",
                    rec.len()
                ));
            }
            if (rec.len() as u32) > max_leaf_len {
                max_leaf_len = rec.len() as u32;
            }
            let need = rec.len() + 2;
            let avail = MDF_PAGE_SIZE - cur_bytes - cur_recs.len() * 2;
            if need > avail && !cur_recs.is_empty() {
                leaf_batches.push((std::mem::take(&mut cur_recs), std::mem::take(&mut cur_first_key)));
                cur_bytes = MDF_HEADER_SIZE;
            }
            if cur_recs.is_empty() {
                cur_first_key = keys.clone();
            }
            cur_recs.push(rec.as_slice());
            cur_bytes += rec.len();
        }
        leaf_batches.push((cur_recs, cur_first_key));
    }

    let mut leaf_pids: Vec<u32> = Vec::with_capacity(leaf_batches.len());
    for _ in 0..leaf_batches.len() {
        leaf_pids.push(alloc_page(image)?);
    }

    let mut level_nodes: Vec<(u32, Vec<Value>)> = Vec::with_capacity(leaf_batches.len());
    for (idx, ((recs, first_key), &pid)) in leaf_batches.iter().zip(&leaf_pids).enumerate() {
        let prev_pid = if idx > 0 { leaf_pids[idx - 1] } else { 0 };
        let prev_fid = if idx > 0 { 1u16 } else { 0u16 };
        let next_pid = if idx + 1 < leaf_pids.len() {
            leaf_pids[idx + 1]
        } else {
            0
        };
        let next_fid = if idx + 1 < leaf_pids.len() { 1u16 } else { 0u16 };

        let mut pg = [0u8; MDF_PAGE_SIZE];
        let mut cur = MDF_HEADER_SIZE;
        for (si, rec) in recs.iter().enumerate() {
            pg[cur..cur + rec.len()].copy_from_slice(rec);
            let sp = MDF_PAGE_SIZE - 2 * (si + 1);
            pg[sp..sp + 2].copy_from_slice(&(cur as u16).to_le_bytes());
            cur += rec.len();
        }
        let slot_b = recs.len() * 2;
        write_mdf_page_header(
            &mut pg,
            &MdfPageHeaderSpec {
                page_type: leaf_page_type,
                type_flag_bits: 0,
                level: 0,
                flag_bits: 0x8000 | MDF_FLAG_CHECKSUM,
                index_id: au_index_id,
                prev_page_id: prev_pid,
                prev_file_id: prev_fid,
                pminlen: leaf_pminlen,
                next_page_id: next_pid,
                next_file_id: next_fid,
                slot_cnt: recs.len() as u16,
                obj_id: au_obj_id,
                free_cnt: (MDF_PAGE_SIZE - cur - slot_b) as u16,
                free_data: cur as u16,
                page_id: pid,
                file_id: 1,
                ..Default::default()
            },
        );
        apply_mdf_page_checksum(&mut pg);
        image.pages[pid as usize] = pg;
        image.set_pfs_byte(
            pid as usize,
            PFS_ALLOCATED_UNIFORM | pfs_fullness_code((cur - MDF_HEADER_SIZE) + slot_b),
        );
        level_nodes.push((pid, first_key.clone()));
    }

    // 2. Build internal B-tree levels bottom-up until a single root page remains
    let internal_pminlen = key_pminlen + 6;
    let mut max_int_len: u16 = internal_pminlen + 2 + (key_layouts.len() + 1).div_ceil(8) as u16;
    let mut cur_level: u8 = 1;

    while level_nodes.len() > 1 {
        let mut parent_batches: Vec<(Vec<Vec<u8>>, Vec<Value>)> = Vec::new();
        let mut cur_recs: Vec<Vec<u8>> = Vec::new();
        let mut cur_first_key: Vec<Value> = Vec::new();
        let mut cur_bytes = MDF_HEADER_SIZE;

        for (child_pid, child_key) in &level_nodes {
            let is_first_on_page = cur_recs.is_empty();
            let rec = encode_index_internal_record(
                key_layouts,
                key_pminlen,
                child_key,
                *child_pid,
                is_first_on_page,
            );
            let need = rec.len() + 2;
            let avail = MDF_PAGE_SIZE - cur_bytes - cur_recs.len() * 2;
            if need > avail && !cur_recs.is_empty() {
                parent_batches.push((std::mem::take(&mut cur_recs), std::mem::take(&mut cur_first_key)));
                cur_bytes = MDF_HEADER_SIZE;
                // Re-encode as slot 0 of the new page
                let first_rec = encode_index_internal_record(
                    key_layouts,
                    key_pminlen,
                    child_key,
                    *child_pid,
                    true,
                );
                if (first_rec.len() as u16) > max_int_len {
                    max_int_len = first_rec.len() as u16;
                }
                cur_first_key = child_key.clone();
                cur_bytes += first_rec.len();
                cur_recs.push(first_rec);
            } else {
                if (rec.len() as u16) > max_int_len {
                    max_int_len = rec.len() as u16;
                }
                if cur_recs.is_empty() {
                    cur_first_key = child_key.clone();
                }
                cur_bytes += rec.len();
                cur_recs.push(rec);
            }
        }
        if !cur_recs.is_empty() {
            parent_batches.push((cur_recs, cur_first_key));
        }

        let mut parent_pids: Vec<u32> = Vec::with_capacity(parent_batches.len());
        for _ in 0..parent_batches.len() {
            parent_pids.push(alloc_page(image)?);
        }

        let mut next_level_nodes = Vec::with_capacity(parent_batches.len());
        for (idx, ((recs, first_key), &pid)) in parent_batches.iter().zip(&parent_pids).enumerate() {
            let prev_pid = if idx > 0 { parent_pids[idx - 1] } else { 0 };
            let prev_fid = if idx > 0 { 1u16 } else { 0u16 };
            let next_pid = if idx + 1 < parent_pids.len() {
                parent_pids[idx + 1]
            } else {
                0
            };
            let next_fid = if idx + 1 < parent_pids.len() {
                1u16
            } else {
                0u16
            };

            let mut pg = [0u8; MDF_PAGE_SIZE];
            let mut cur = MDF_HEADER_SIZE;
            for (si, rec) in recs.iter().enumerate() {
                pg[cur..cur + rec.len()].copy_from_slice(rec);
                let sp = MDF_PAGE_SIZE - 2 * (si + 1);
                pg[sp..sp + 2].copy_from_slice(&(cur as u16).to_le_bytes());
                cur += rec.len();
            }
            let slot_b = recs.len() * 2;
            write_mdf_page_header(
                &mut pg,
                &MdfPageHeaderSpec {
                    page_type: 2, // INDEX_PAGE
                    type_flag_bits: 0,
                    level: cur_level,
                    flag_bits: 0x8000 | MDF_FLAG_CHECKSUM,
                    index_id: au_index_id,
                    prev_page_id: prev_pid,
                    prev_file_id: prev_fid,
                    pminlen: internal_pminlen,
                    next_page_id: next_pid,
                    next_file_id: next_fid,
                    slot_cnt: recs.len() as u16,
                    obj_id: au_obj_id,
                    free_cnt: (MDF_PAGE_SIZE - cur - slot_b) as u16,
                    free_data: cur as u16,
                    page_id: pid,
                    file_id: 1,
                    ..Default::default()
                },
            );
            apply_mdf_page_checksum(&mut pg);
            image.pages[pid as usize] = pg;
            image.set_pfs_byte(
                pid as usize,
                PFS_ALLOCATED_UNIFORM | pfs_fullness_code((cur - MDF_HEADER_SIZE) + slot_b),
            );
            next_level_nodes.push((pid, first_key.clone()));
        }

        level_nodes = next_level_nodes;
        cur_level = cur_level.saturating_add(1);
    }

    Ok(UserBTreeResult {
        extents,
        first_leaf_pid: leaf_pids[0],
        root_pid: level_nodes[0].0,
        leaf_page_count: leaf_pids.len(),
        total_page_count: total_pages,
        max_leaf_len,
        max_int_len,
        min_int_len: internal_pminlen,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::script::procedural::mdf::decode_identity_idtval;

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
    fn identity_idtval_matches_live_sql_server_2022_bytes_and_roundtrips() {
        // Live SQL Server 2022 ProbeSchema.dbo.Parent.Id: INT IDENTITY(10, 5), last=20
        let ident = IdentityDef {
            seed: 10,
            increment: 5,
            current: 25,
            last_value: Some(20),
        };
        let bytes = encode_identity_idtval(56, &ident, Some(20)).unwrap();
        assert_eq!(
            bytes,
            vec![0x14, 0, 0, 0, 0x05, 0, 0, 0, 0x0a, 0, 0, 0, 0x00]
        );
        assert_eq!(decode_identity_idtval(56, &bytes), Some((10, 5, 20, false)));

        // Unused BIGINT IDENTITY(0, 1) matches live SQL Server 2022 queuing_order bytes
        let unused_big = encode_identity_idtval(127, &IdentityDef::new(0, 1), None).unwrap();
        assert_eq!(unused_big.len(), 25);
        assert_eq!(unused_big[24], 1);
        assert_eq!(decode_identity_idtval(127, &unused_big), Some((0, 1, 0, true)));
    }

    #[test]
    fn fk_status_bits_match_live_sql_server_2022() {
        assert_eq!(
            encode_fk_status(&ReferentialAction::NoAction, &ReferentialAction::NoAction, true),
            0x0000
        );
        assert_eq!(
            encode_fk_status(&ReferentialAction::Cascade, &ReferentialAction::NoAction, true),
            0x4000
        );
        assert_eq!(
            encode_fk_status(&ReferentialAction::SetNull, &ReferentialAction::NoAction, true),
            0x8000
        );
        assert_eq!(
            encode_fk_status(&ReferentialAction::SetDefault, &ReferentialAction::NoAction, true),
            0xC000
        );
        assert_eq!(
            encode_fk_status(&ReferentialAction::NoAction, &ReferentialAction::Cascade, true),
            0x1000
        );
        assert_eq!(
            encode_fk_status(&ReferentialAction::NoAction, &ReferentialAction::SetNull, true),
            0x2000
        );
        assert_eq!(
            encode_fk_status(&ReferentialAction::NoAction, &ReferentialAction::SetDefault, true),
            0x3000
        );
    }

    #[test]
    fn index_leaf_records_match_live_sql_server_2022_byte_for_byte() {
        // 1. Live SQL Server 2022 ProbeSchema.dbo.Child.PK_Child (NC on heap: ChildId=10, RID=(1:384:1))
        let c_id = col(1, "ChildId", DataType::Int, false);
        let (lays, pmin) = compute_index_column_layouts(&[(Some(&c_id), 1), (None, 0)]);
        assert_eq!(pmin, 13);
        let rec = encode_index_leaf_record(&lays, pmin, &[Value::Int(10), encode_heap_rid(384, 1, 1)]);
        // Exact 16 bytes captured from SQL Server 2022 page (1:392) slot 0:
        assert_eq!(
            rec,
            vec![0x16, 0x0a, 0, 0, 0, 0x80, 0x01, 0, 0, 0x01, 0, 0x01, 0, 0x02, 0, 0x00]
        );

        // 2. Live SQL Server 2022 ProbeSchema.dbo.Parent.UQ_Parent_Code (NC on clustered: Code='alpha', Id=15)
        let c_code = col(2, "Code", DataType::NVarChar { max_len: 20 }, false);
        let c_pid = col(1, "Id", DataType::Int, false);
        let (lays2, pmin2) = compute_index_column_layouts(&[(Some(&c_code), 1), (Some(&c_pid), 0)]);
        assert_eq!(pmin2, 5);
        let rec2 = encode_index_leaf_record(
            &lays2,
            pmin2,
            &[Value::NVarChar("alpha".into()), Value::Int(15)],
        );
        // Exact 22 bytes captured from SQL Server 2022 page (1:344) slot 0:
        assert_eq!(
            rec2,
            vec![
                0x36, 0x0f, 0, 0, 0, 0x02, 0, 0x00, 0x01, 0, 0x16, 0, b'a', 0, b'l', 0, b'p', 0,
                b'h', 0, b'a', 0
            ]
        );

        // 3. Live SQL Server 2022 ProbeSchema.dbo.Parent.IX_Parent_Score (Score=NULL, Id=20)
        let c_score = col(4, "Score", DataType::Int, true);
        let (lays3, pmin3) = compute_index_column_layouts(&[(Some(&c_score), 1), (Some(&c_pid), 2)]);
        assert_eq!(pmin3, 9);
        let rec3 = encode_index_leaf_record(&lays3, pmin3, &[Value::Null, Value::Int(20)]);
        // Exact 12 bytes captured from SQL Server 2022 page (1:360) slot 0:
        assert_eq!(
            rec3,
            vec![0x16, 0, 0, 0, 0, 0x14, 0, 0, 0, 0x02, 0, 0x01]
        );
    }

    #[test]
    fn key_comparator_orders_nulls_first_ci_strings_and_decimals() {
        assert_eq!(
            compare_sql_key_values(&Value::Null, &Value::Int(-100)),
            Ordering::Less
        );
        assert_eq!(
            compare_sql_key_values(
                &Value::NVarChar("Alpha".into()),
                &Value::NVarChar("alpha   ".into())
            ),
            Ordering::Equal
        );
        assert_eq!(
            compare_sql_key_values(&Value::Decimal(150, 2), &Value::Decimal(15, 1)),
            Ordering::Equal
        );
        assert_eq!(
            compare_sql_key_values(
                &Value::DateTimeOffset("2026-04-16 14:00:00 +02:00".into()),
                &Value::DateTimeOffset("2026-04-16 12:00:00 +00:00".into()),
            ),
            Ordering::Greater // same UTC instant, +02:00 > +00:00 tiebreak
        );
    }

    #[test]
    fn write_user_btree_pages_builds_multi_leaf_linked_leaves_and_level1_root() {
        use crate::executor::script::procedural::mdf_alloc::EXTENT_BITMAP_OFFSET;
        use crate::executor::script::procedural::mdf_checksum::verify_mdf_page_checksum;

        let mut raw = vec![0u8; 16 * MDF_PAGE_SIZE];
        for ext in 2..128usize {
            raw[2 * MDF_PAGE_SIZE + EXTENT_BITMAP_OFFSET + ext / 8] |= 1u8 << (ext % 8);
        }
        let mut img = MdfFileImage::from_contiguous_bytes(&raw, 1024).unwrap();

        let c_id = col(1, "Id", DataType::Int, false);
        let c_tag = col(2, "Tag", DataType::NVarChar { max_len: 100 }, false);
        let (lays, pmin) = compute_index_column_layouts(&[(Some(&c_id), 1), (Some(&c_tag), 0)]);
        let (key_lays, key_pmin) = compute_index_column_layouts(&[(Some(&c_id), 1)]);

        // 200 rows x ~120 bytes each = ~24KB -> 3+ leaf pages + 1 level-1 internal root page!
        let entries: Vec<(Vec<u8>, Vec<Value>)> = (1..=200i32)
            .map(|i| {
                let tag = format!("row-{i:04}-{}", "x".repeat(45));
                let rec = encode_index_leaf_record(&lays, pmin, &[Value::Int(i), Value::NVarChar(tag)]);
                (rec, vec![Value::Int(i)])
            })
            .collect();

        let bt = write_user_btree_pages(&mut img, 250, 256, 2, pmin, &key_lays, key_pmin, &entries)
            .expect("write multi-leaf btree");
        assert!(bt.leaf_page_count >= 3, "expected >=3 leaf pages, got {}", bt.leaf_page_count);
        assert_ne!(bt.root_pid, bt.first_leaf_pid, "multi-leaf tree must promote a level-1 root");
        assert_eq!(bt.total_page_count, bt.leaf_page_count + 1);

        // Verify root page header, level=1, slot_cnt == leaf_page_count, and valid checksum
        let root_pg = &img.pages[bt.root_pid as usize];
        assert_eq!(root_pg[1], 2); // INDEX_PAGE
        assert_eq!(root_pg[3], 1); // level 1
        assert_eq!(u16::from_le_bytes([root_pg[22], root_pg[23]]) as usize, bt.leaf_page_count);
        assert!(verify_mdf_page_checksum(root_pg));
    }

    #[test]
    fn compare_sql_key_values_matches_sql_latin1_general_cp1_ci_as_order() {
        // In SQL_Latin1_General_CP1_CI_AS, punctuation '_' sorts BEFORE digits '0'
        assert_eq!(
            compare_sql_key_values(
                &Value::NVarChar("_a".to_string()),
                &Value::NVarChar("0a".to_string()),
            ),
            Ordering::Less,
            "SQL_Latin1_General_CP1_CI_AS sorts '_' before '0'"
        );

        // In SQL_Latin1_General_CP1_CI_AS, accented 'é' sorts between 'e' and 'f', not after 'z'
        assert_eq!(
            compare_sql_key_values(
                &Value::NVarChar("é".to_string()),
                &Value::NVarChar("f".to_string()),
            ),
            Ordering::Less,
            "SQL_Latin1_General_CP1_CI_AS sorts 'é' before 'f'"
        );
    }

    #[test]
    fn compare_sql_key_values_orders_heap_rids_numerically_across_page_256_boundary() {
        // Duplicate keys on a heap non-clustered index tie-break on RID (file_id, page_id, slot_id).
        // Page 255 (LE: FF 00 00 00) must sort BEFORE page 256 (LE: 00 01 00 00), while regular
        // BINARY(8) columns still compare byte-lexicographically.
        let rid_p255 = encode_heap_rid(255, 1, 0);
        let rid_p256 = encode_heap_rid(256, 1, 0);
        assert_eq!(
            compare_index_entry_values(
                &[Value::Int(42), rid_p255.clone()],
                &[Value::Int(42), rid_p256.clone()],
                true,
            ),
            Ordering::Less,
            "heap RID (1:255:0) must sort before (1:256:0), not by little-endian byte order"
        );
        // Same page, slot 255 < slot 256
        assert_eq!(
            compare_heap_rid(&encode_heap_rid(10, 1, 255), &encode_heap_rid(10, 1, 256)),
            Ordering::Less,
        );
        // Regular BINARY(8) comparison is untouched
        assert_eq!(
            compare_sql_key_values(
                &Value::Binary(vec![0, 0, 0, 0, 0, 0, 0x01, 0x00]),
                &Value::Binary(vec![0, 0, 0, 0, 0, 0, 0x02, 0x00]),
            ),
            Ordering::Less,
        );
    }
}

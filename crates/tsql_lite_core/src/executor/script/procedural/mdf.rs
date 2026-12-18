//! Clean-room 8KB SQL Server MDF page & system base table decoder.
//!
//! Extracts user table schemas (`sys.sysschobjs`, `sys.syscolpars`), allocation
//! mappings (`sys.sysrowsets`, `sys.sysallocunits`), and in-row `PRIMARY_RECORD`
//! data rows from raw 8KB MDF pages contained inside an MTF `MQDA` stream.

use crate::ast::{ObjectName, ReferentialAction};
use crate::catalog::{
    CheckConstraintDef, ColumnDef, DatabaseCatalogSnapshot, ForeignKeyDef, IdentityDef, IndexDef,
    TableDef, UniqueConstraintDef,
};
use crate::error::DbError;
use crate::storage::StoredRow;
use crate::types::{DataType, Value};
use chrono::{Duration, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use std::collections::{HashMap, HashSet};

pub const MDF_PAGE_SIZE: usize = 8192;
pub const MDF_HEADER_SIZE: usize = 96;

/// Map of `(file_id, page_id) -> 8KB raw MDF page bytes`.
/// Used both for LOB/overflow page lookups and for SQL Server DIFF page overlays.
pub type MdfPageMap = HashMap<(u16, u32), [u8; MDF_PAGE_SIZE]>;

/// Result of extracting a database from an MDF page map.
pub struct ExtractedMdfDatabase {
    pub catalog: DatabaseCatalogSnapshot,
    pub table_rows: HashMap<u32, Vec<StoredRow>>,
    /// Raw T-SQL `CREATE VIEW` / `CREATE PROCEDURE` / `CREATE FUNCTION` definitions
    /// recovered from `sys.sysobjvalues` (`valclass = 1`).
    pub module_ddls: Vec<String>,
}

// SQL Server 2005–2022 fixed system base table object IDs
const SYSROWSETS_OBJ_ID: u32 = 5;
const SYSALLOCUNITS_OBJ_ID: u32 = 7;
const SYSSCHOBJS_OBJ_ID: u32 = 34;
const SYSCOLPARS_OBJ_ID: u32 = 41;
const SYSIDXSTATS_OBJ_ID: u32 = 54;
const SYSISCOLS_OBJ_ID: u32 = 55;
const SYSOBJVALUES_OBJ_ID: u32 = 60;
const SYSBINOBJS_OBJ_ID: u32 = 64;
const SYSSINGLEOBJREFS_OBJ_ID: u32 = 74;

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

/// Pure function: collect all valid 8KB MDF pages across one or more `MQDA` streams
/// keyed by `(file_id, page_id)`. Later pages overwrite earlier copies of the same key.
pub fn collect_mdf_pages_map(streams: &[Vec<u8>]) -> MdfPageMap {
    let mut map = MdfPageMap::new();
    overlay_mdf_pages(&mut map, streams);
    map
}

/// Pure function: overlay changed 8KB MDF pages from `streams` (e.g. a SQL Server
/// `WITH DIFFERENTIAL` backup) onto an existing base `MdfPageMap`.
pub fn overlay_mdf_pages(base: &mut MdfPageMap, streams: &[Vec<u8>]) {
    for stream in streams {
        let Some(page_offset) = find_mdf_page_alignment(stream) else {
            continue;
        };
        for chunk in stream[page_offset..].as_chunks::<MDF_PAGE_SIZE>().0 {
            if let Some(hdr) = MdfPageHeader::parse(chunk) {
                if matches!(hdr.page_type, 1..=4) {
                    base.insert((hdr.file_id, hdr.page_id), *chunk);
                }
            }
        }
    }
}

/// Verify SQL Server 32-bit `m_tornBits` page checksums (`m_flagBits & 0x0200 != 0`) across
/// all aligned 8KB MDF pages in `MQDA` streams.
#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
pub fn verify_mdf_page_checksums(streams: &[Vec<u8>]) -> Result<(), String> {
    for stream in streams {
        let Some(page_offset) = find_mdf_page_alignment(stream) else {
            continue;
        };
        for (idx, chunk) in stream[page_offset..]
            .as_chunks::<MDF_PAGE_SIZE>()
            .0
            .iter()
            .enumerate()
        {
            if chunk.iter().all(|&b| b == 0) {
                continue;
            }
            if let Some(hdr) = MdfPageHeader::parse(chunk) {
                let flag_bits = u16::from_le_bytes([chunk[4], chunk[5]]);
                let torn_bits = u32::from_le_bytes([chunk[60], chunk[61], chunk[62], chunk[63]]);
                if (flag_bits & 0x0200) != 0 && torn_bits != 0 {
                    let computed = super::mdf_checksum::compute_mdf_page_checksum(chunk);
                    if computed != torn_bits {
                        return Err(format!(
                            "MDF page ({}:{}) checksum mismatch: stored 0x{:08x}, computed 0x{:08x}.",
                            hdr.file_id, hdr.page_id, torn_bits, computed
                        ));
                    }
                }
            } else {
                return Err(format!(
                    "Corrupt non-zero MDF page header at stream page index {}.",
                    idx
                ));
            }
        }
    }
    Ok(())
}

/// Pure function: collect all valid leaf 8KB MDF data pages (`m_type == 1`, `m_level == 0`)
/// across one or more `MQDA` streams, aligning each stream independently.
#[allow(dead_code)]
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

/// Variable-length column payload extracted from a SQL Server record.
#[derive(Debug, Clone, Copy)]
enum VarColSlice<'a> {
    Inline(&'a [u8]),
    /// Complex pointer (`raw_off & 0x8000 != 0`): `BLOB_INLINE_DATA`, `ROW_OVERFLOW`, or `BLOB_INLINE_ROOT`.
    Complex(&'a [u8]),
    Empty,
}

impl<'a> VarColSlice<'a> {
    fn as_inline(&self) -> Option<&'a [u8]> {
        match self {
            VarColSlice::Inline(b) => Some(b),
            _ => None,
        }
    }
}

/// Decoded SQL Server `PRIMARY_RECORD` parts.
#[derive(Debug)]
struct RawRecord<'a> {
    fixed_data: &'a [u8],
    null_bitmap: &'a [u8],
    var_cols: Vec<VarColSlice<'a>>,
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

/// Pure function: parse a heap `FORWARDING_STUB` (`rec_type == 2`) record and return
/// the target `(file_id, page_id, slot_id)`.
#[allow(dead_code)]
pub fn parse_forwarding_stub(page: &[u8], offset: usize) -> Option<(u16, u32, u16)> {
    if offset < MDF_HEADER_SIZE || offset + 9 > MDF_PAGE_SIZE {
        return None;
    }
    let rec_type = (page[offset] >> 1) & 0x07;
    if rec_type != 2 {
        return None;
    }
    let page_id = u32::from_le_bytes([
        page[offset + 1],
        page[offset + 2],
        page[offset + 3],
        page[offset + 4],
    ]);
    let file_id = u16::from_le_bytes([page[offset + 5], page[offset + 6]]);
    let slot_id = u16::from_le_bytes([page[offset + 7], page[offset + 8]]);
    Some((file_id, page_id, slot_id))
}

fn parse_primary_record<'a>(page: &'a [u8], offset: usize) -> Option<RawRecord<'a>> {
    if offset < MDF_HEADER_SIZE || offset + 4 > MDF_PAGE_SIZE {
        return None;
    }
    let rec = &page[offset..];
    let status_a = rec[0];
    let rec_type = (status_a >> 1) & 0x07;
    // 0 = primary record, 1 = forwarded record; skip stubs (2) and ghost records (5/6/7)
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
                if end < prev_end || end > rec.len() {
                    var_cols.push(VarColSlice::Empty);
                } else {
                    let slice = &rec[prev_end..end];
                    prev_end = end;
                    if is_complex {
                        var_cols.push(VarColSlice::Complex(slice));
                    } else {
                        var_cols.push(VarColSlice::Inline(slice));
                    }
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

/// Pure function: read a LOB fragment from a `TEXT_MIX` (`page_type == 3`) or `TEXT_TREE`
/// (`page_type == 4`) page slot. Returns `(frag_type, payload_bytes)`.
pub fn decode_lob_fragment(
    pages: &MdfPageMap,
    file_id: u16,
    page_id: u32,
    slot_id: u16,
) -> Option<(u16, &[u8])> {
    let page = pages.get(&(file_id, page_id))?;
    let hdr = MdfPageHeader::parse(page)?;
    if hdr.page_type != 3 && hdr.page_type != 4 {
        return None;
    }
    if slot_id >= hdr.slot_cnt {
        return None;
    }
    let slot_pos = MDF_PAGE_SIZE.checked_sub(2 * (slot_id as usize + 1))?;
    if slot_pos < MDF_HEADER_SIZE {
        return None;
    }
    let off = u16::from_le_bytes([page[slot_pos], page[slot_pos + 1]]) as usize;
    if off < MDF_HEADER_SIZE || off + 14 > MDF_PAGE_SIZE {
        return None;
    }
    let rec_len = u16::from_le_bytes([page[off + 2], page[off + 3]]) as usize;
    if rec_len < 14 || off + rec_len > MDF_PAGE_SIZE {
        return None;
    }
    let frag_type = u16::from_le_bytes([page[off + 12], page[off + 13]]);
    Some((frag_type, &page[off + 14..off + rec_len]))
}

/// Traverse `TEXT_TREE` `INTERNAL` (`frag_type == 2`) 16-byte child links:
/// `[cum_len: u64 LE][page_id: u32 LE][file_id: u16 LE][slot_id: u16 LE]`.
fn collect_internal_lob_links_16b(
    links_bytes: &[u8],
    node_level: u8,
    pages: &MdfPageMap,
    depth: u8,
    out: &mut Vec<u8>,
) {
    if depth > 8 {
        return;
    }
    for link in links_bytes.as_chunks::<16>().0 {
        let page_id = u32::from_le_bytes([link[8], link[9], link[10], link[11]]);
        let file_id = u16::from_le_bytes([link[12], link[13]]);
        let slot_id = u16::from_le_bytes([link[14], link[15]]);
        let Some((frag_type, body)) = decode_lob_fragment(pages, file_id, page_id, slot_id) else {
            continue;
        };
        if node_level == 0 || frag_type == 3 {
            out.extend_from_slice(body);
        } else if frag_type == 2 && body.len() >= 6 {
            let cur_links = u16::from_le_bytes([body[2], body[3]]) as usize;
            let child_level = u16::from_le_bytes([body[4], body[5]]) as u8;
            let links_end = 6usize
                .saturating_add(cur_links.saturating_mul(16))
                .min(body.len());
            collect_internal_lob_links_16b(&body[6..links_end], child_level, pages, depth + 1, out);
        }
    }
}

fn collect_lob_links(
    links_bytes: &[u8],
    level: u8,
    pages: &MdfPageMap,
    depth: u8,
    out: &mut Vec<u8>,
) {
    if depth > 8 {
        return;
    }
    for link in links_bytes.as_chunks::<12>().0 {
        let page_id = u32::from_le_bytes([link[4], link[5], link[6], link[7]]);
        let file_id = u16::from_le_bytes([link[8], link[9]]);
        let slot_id = u16::from_le_bytes([link[10], link[11]]);
        let Some((frag_type, body)) = decode_lob_fragment(pages, file_id, page_id, slot_id) else {
            continue;
        };
        if level == 0 || frag_type == 3 {
            out.extend_from_slice(body);
        } else if frag_type == 2 && body.len() >= 6 {
            // TEXT_TREE INTERNAL node: 6-byte header (max_links, cur_links, level) + 16-byte links
            let cur_links = u16::from_le_bytes([body[2], body[3]]) as usize;
            let node_level = u16::from_le_bytes([body[4], body[5]]) as u8;
            let links_end = 6usize
                .saturating_add(cur_links.saturating_mul(16))
                .min(body.len());
            collect_internal_lob_links_16b(&body[6..links_end], node_level, pages, depth + 1, out);
        }
    }
}

/// Pure function: resolve a legacy 16-byte SQL Server `TEXT`/`NTEXT`/`IMAGE` pointer
/// (`[8B timestamp][4B page_id][2B file_id][2B slot_id]`) into payload bytes from `TEXT_MIX`/`TEXT_TREE` pages.
/// Handles `SMALL_ROOT` (`frag_type == 0`), `LARGE_ROOT_YUKON` (`frag_type == 5`),
/// `INTERNAL` (`frag_type == 2`), and direct `DATA` (`frag_type == 3`) fragments.
pub fn resolve_legacy_text_pointer(ptr: &[u8], pages: &MdfPageMap) -> Option<Vec<u8>> {
    if ptr.len() != 16 {
        return None;
    }
    let page_id = u32::from_le_bytes([ptr[8], ptr[9], ptr[10], ptr[11]]);
    let file_id = u16::from_le_bytes([ptr[12], ptr[13]]);
    let slot_id = u16::from_le_bytes([ptr[14], ptr[15]]);
    let (frag_type, body) = decode_lob_fragment(pages, file_id, page_id, slot_id)?;
    match frag_type {
        0 => {
            // SMALL_ROOT: 2B data_len + 4B unused + payload
            if body.len() < 6 {
                return None;
            }
            let data_len = u16::from_le_bytes([body[0], body[1]]) as usize;
            body.get(6..6 + data_len).map(|s| s.to_vec())
        }
        5 => {
            // LARGE_ROOT_YUKON: 2B max_links + 2B cur_links + 2B level + 4B unused + 12B links
            if body.len() < 10 {
                return None;
            }
            let cur_links = u16::from_le_bytes([body[2], body[3]]) as usize;
            let level = u16::from_le_bytes([body[4], body[5]]) as u8;
            let links_end = 10usize.checked_add(cur_links.checked_mul(12)?)?;
            let links = body.get(10..links_end)?;
            let mut out = Vec::new();
            collect_lob_links(links, level, pages, 0, &mut out);
            Some(out)
        }
        2 => {
            // TEXT_TREE INTERNAL node directly referenced: 6B header + 16B links
            if body.len() < 6 {
                return None;
            }
            let cur_links = u16::from_le_bytes([body[2], body[3]]) as usize;
            let node_level = u16::from_le_bytes([body[4], body[5]]) as u8;
            let links_end = 6usize.checked_add(cur_links.checked_mul(16)?)?;
            let links = body.get(6..links_end)?;
            let mut out = Vec::new();
            collect_internal_lob_links_16b(links, node_level, pages, 0, &mut out);
            Some(out)
        }
        3 => Some(body.to_vec()),
        _ => None,
    }
}

/// Pure function: resolve a complex variable-length column pointer (`raw_off & 0x8000 != 0`):
/// - `0x00` `BLOB_INLINE_DATA`: inline payload after 8-byte header
/// - `0x02` `ROW_OVERFLOW`: 24-byte pointer to a `TEXT_MIX` `DATA` fragment
/// - `0x04` `BLOB_INLINE_ROOT`: 12-byte header + array of 12-byte LOB links (level 0 or multi-level)
pub fn resolve_complex_var_column(vbytes: &[u8], pages: &MdfPageMap) -> Option<Vec<u8>> {
    let ptr_type = *vbytes.first()?;
    match ptr_type {
        0x00 => {
            // BLOB_INLINE_DATA
            if vbytes.len() < 8 {
                return None;
            }
            Some(vbytes[8..].to_vec())
        }
        0x02 => {
            // ROW_OVERFLOW_DATA (24-byte pointer: total_len@12, page_id@16, file_id@20, slot_id@22)
            if vbytes.len() < 24 {
                return None;
            }
            let page_id = u32::from_le_bytes([vbytes[16], vbytes[17], vbytes[18], vbytes[19]]);
            let file_id = u16::from_le_bytes([vbytes[20], vbytes[21]]);
            let slot_id = u16::from_le_bytes([vbytes[22], vbytes[23]]);
            let (_frag_type, body) = decode_lob_fragment(pages, file_id, page_id, slot_id)?;
            Some(body.to_vec())
        }
        0x04 => {
            // BLOB_INLINE_ROOT (12-byte header: type:u16@0..2, level:u8@2, unused:u8@3, + 12-byte links)
            if vbytes.len() < 24 {
                return None;
            }
            let level = vbytes[2];
            let mut out = Vec::new();
            collect_lob_links(&vbytes[12..], level, pages, 0, &mut out);
            Some(out)
        }
        _ => None,
    }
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
    pid: i32,
    status: u32,
    intprop: u32,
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
    is_identity: bool,
    idtval: Option<Vec<u8>>,
    name: String,
}

#[derive(Debug, Clone)]
struct SysIdxStat {
    table_id: i32,
    indid: i32,
    status: u32,
    name: String,
}

/// Pure function: decode SQL Server `syscolpars.idtval` bytes into `(seed, increment, last_value, is_unused)`.
/// SQL Server stores `[last_value: w][increment: w][seed: w][unused_flag: 1B]` where `w` is the
/// fixed byte width of the identity column (`1` TINYINT, `2` SMALLINT, `4` INT, `8` BIGINT).
pub fn decode_identity_idtval(xtype: u8, bytes: &[u8]) -> Option<(i64, i64, i64, bool)> {
    match xtype {
        48 if bytes.len() >= 4 => {
            let last = bytes[0] as i64;
            let inc = bytes[1] as i8 as i64;
            let seed = bytes[2] as i64;
            let unused = bytes[3] != 0;
            Some((seed, inc, last, unused))
        }
        52 if bytes.len() >= 7 => {
            let last = i16::from_le_bytes([bytes[0], bytes[1]]) as i64;
            let inc = i16::from_le_bytes([bytes[2], bytes[3]]) as i64;
            let seed = i16::from_le_bytes([bytes[4], bytes[5]]) as i64;
            let unused = bytes[6] != 0;
            Some((seed, inc, last, unused))
        }
        56 if bytes.len() >= 13 => {
            let last = i32::from_le_bytes(bytes[0..4].try_into().ok()?) as i64;
            let inc = i32::from_le_bytes(bytes[4..8].try_into().ok()?) as i64;
            let seed = i32::from_le_bytes(bytes[8..12].try_into().ok()?) as i64;
            let unused = bytes[12] != 0;
            Some((seed, inc, last, unused))
        }
        127 if bytes.len() >= 25 => {
            let last = i64::from_le_bytes(bytes[0..8].try_into().ok()?);
            let inc = i64::from_le_bytes(bytes[8..16].try_into().ok()?);
            let seed = i64::from_le_bytes(bytes[16..24].try_into().ok()?);
            let unused = bytes[24] != 0;
            Some((seed, inc, last, unused))
        }
        106 | 108 if bytes.len() >= 16 && (bytes.len() - 1).is_multiple_of(3) => {
            let w = (bytes.len() - 1) / 3;
            let dec_i64 = |chunk: &[u8]| -> Option<i64> {
                match decode_sql_decimal(chunk, 0) {
                    Value::Decimal(v, _) => i64::try_from(v).ok(),
                    _ => None,
                }
            };
            let last = dec_i64(&bytes[0..w])?;
            let inc = dec_i64(&bytes[w..2 * w])?;
            let seed = dec_i64(&bytes[2 * w..3 * w])?;
            let unused = bytes[3 * w] != 0;
            Some((seed, inc, last, unused))
        }
        _ => None,
    }
}

/// Pure function: decode SQL Server 2-bit FK referential action code (`0..=3`).
pub fn decode_fk_referential_action(code: u32) -> ReferentialAction {
    match code & 0x03 {
        1 => ReferentialAction::Cascade,
        2 => ReferentialAction::SetNull,
        3 => ReferentialAction::SetDefault,
        _ => ReferentialAction::NoAction,
    }
}

/// Pure function: parse a SQL Server `DEFAULT` or `CHECK` constraint expression string
/// (from `sys.sysobjvalues`, e.g. `"((1))"` or `"([Status]>(0))"`) into a `tsql-lite` AST [`Expr`].
pub fn parse_sql_constraint_expr(sql: &str, is_predicate: bool) -> Option<crate::ast::Expr> {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return None;
    }
    let wrapper = if is_predicate {
        format!("SELECT 1 WHERE {};", trimmed)
    } else {
        format!("SELECT {};", trimmed)
    };
    let stmts = crate::parser::parse_batch(&wrapper).ok()?;
    let crate::ast::Statement::Dml(crate::ast::DmlStatement::Select(sel)) =
        stmts.into_iter().next()?
    else {
        return None;
    };
    if is_predicate {
        sel.selection
    } else {
        sel.projection.into_iter().next().map(|item| item.expr)
    }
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
        189 => DataType::Binary { len: 8 },
        35 => DataType::VarChar { max_len: u16::MAX },
        99 => DataType::NVarChar { max_len: u16::MAX },
        34 => DataType::VarBinary { max_len: u16::MAX },
        61 => DataType::DateTime,
        58 => DataType::SmallDateTime,
        40 => DataType::Date,
        41 => DataType::Time,
        42 => DataType::DateTime2,
        43 => DataType::DateTimeOffset,
        36 => DataType::UniqueIdentifier,
        98 => DataType::SqlVariant,
        241 => DataType::Xml,
        _ => DataType::NVarChar { max_len: u16::MAX },
    }
}

/// Pure function: byte width of SQL Server's fractional-time component for `TIME(n)`,
/// `DATETIME2(n)`, and `DATETIMEOFFSET(n)` by scale `0..=7`.
pub fn sql_time_byte_len(scale: u8) -> usize {
    match scale {
        0..=2 => 3,
        3..=4 => 4,
        _ => 5,
    }
}

fn fixed_col_byte_len(xtype: u8, length: i16, prec: u8, scale: u8) -> Option<usize> {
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
        58 => Some(4),  // smalldatetime
        61 => Some(8),  // datetime
        40 => Some(3),  // date
        41 => Some(sql_time_byte_len(scale)),     // time(scale)
        42 => Some(sql_time_byte_len(scale) + 3), // datetime2(scale)
        43 => Some(sql_time_byte_len(scale) + 5), // datetimeoffset(scale)
        36 => Some(16), // uniqueidentifier
        189 => Some(8), // rowversion / timestamp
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
        _ => None, // variable-length (varchar, nvarchar, varbinary, xml, etc.)
    }
}

fn decode_sql_decimal(bytes: &[u8], scale: u8) -> Value {
    if bytes.is_empty() {
        return Value::Null;
    }
    let positive = bytes[0] != 0;
    let mut raw_mag: u128 = 0;
    for (i, &b) in bytes[1..].iter().enumerate().take(16) {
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
    let ms = (ticks * 1000 + 150) / 300;
    match epoch
        .checked_add_signed(Duration::days(days))
        .and_then(|d| d.checked_add_signed(Duration::milliseconds(ms)))
    {
        Some(dt) => Value::DateTime(dt),
        None => Value::Null,
    }
}

fn decode_sql_smalldatetime(bytes: &[u8]) -> Value {
    if bytes.len() < 4 {
        return Value::Null;
    }
    // SQL Server SMALLDATETIME: 2B minutes since midnight + 2B days since 1900-01-01
    let mins = u16::from_le_bytes([bytes[0], bytes[1]]) as i64;
    let days = u16::from_le_bytes([bytes[2], bytes[3]]) as i64;
    let epoch = NaiveDateTime::new(
        NaiveDate::from_ymd_opt(1900, 1, 1).unwrap(),
        NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
    );
    Value::SmallDateTime(epoch + Duration::days(days) + Duration::minutes(mins))
}

fn decode_sql_date_raw(bytes: &[u8]) -> Option<NaiveDate> {
    if bytes.len() < 3 {
        return None;
    }
    let days = (bytes[0] as u32) | ((bytes[1] as u32) << 8) | ((bytes[2] as u32) << 16);
    let epoch = NaiveDate::from_ymd_opt(1, 1, 1)?;
    epoch.checked_add_days(chrono::Days::new(days as u64))
}

fn decode_sql_date(bytes: &[u8]) -> Value {
    match decode_sql_date_raw(bytes) {
        Some(d) => Value::Date(d),
        None => Value::Null,
    }
}

fn decode_sql_time_raw(bytes: &[u8], scale: u8) -> Option<NaiveTime> {
    let tlen = sql_time_byte_len(scale);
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

fn decode_sql_time(bytes: &[u8], scale: u8) -> Value {
    match decode_sql_time_raw(bytes, scale) {
        Some(t) => Value::Time(t),
        None => Value::Null,
    }
}

fn decode_sql_datetime2(bytes: &[u8], scale: u8) -> Value {
    let tlen = sql_time_byte_len(scale);
    if bytes.len() < tlen + 3 {
        return Value::Null;
    }
    match (
        decode_sql_date_raw(&bytes[tlen..tlen + 3]),
        decode_sql_time_raw(&bytes[..tlen], scale),
    ) {
        (Some(d), Some(t)) => Value::DateTime2(NaiveDateTime::new(d, t)),
        _ => Value::Null,
    }
}

fn decode_sql_datetimeoffset(bytes: &[u8], scale: u8) -> Value {
    let tlen = sql_time_byte_len(scale);
    if bytes.len() < tlen + 5 {
        return Value::Null;
    }
    let (Some(d), Some(t)) = (
        decode_sql_date_raw(&bytes[tlen..tlen + 3]),
        decode_sql_time_raw(&bytes[..tlen], scale),
    ) else {
        return Value::Null;
    };
    let offset_mins = i16::from_le_bytes([bytes[tlen + 3], bytes[tlen + 4]]);
    let Some(local_dt) = NaiveDateTime::new(d, t).checked_add_signed(Duration::minutes(offset_mins as i64)) else {
        return Value::Null;
    };
    let sign = if offset_mins >= 0 { '+' } else { '-' };
    let abs_mins = offset_mins.unsigned_abs();
    let off_h = abs_mins / 60;
    let off_m = abs_mins % 60;
    let formatted = format!(
        "{}{} {}{:02}:{:02}",
        local_dt.format("%Y-%m-%d %H:%M:%S"),
        super::tsql_export::format_frac_7(local_dt.nanosecond()),
        sign,
        off_h,
        off_m
    );
    Value::DateTimeOffset(formatted)
}

fn decode_user_row(rec: &RawRecord<'_>, cols: &[SysColPar], pages: &MdfPageMap) -> StoredRow {
    let mut values = Vec::with_capacity(cols.len());
    let mut fixed_off: usize = 0;
    let mut bit_byte_off: Option<usize> = None;
    let mut bit_idx: u8 = 0;
    let mut var_idx: usize = 0;

    for (i, col) in cols.iter().enumerate() {
        let is_null = rec.is_null(i);
        if let Some(flen) = fixed_col_byte_len(col.xtype, col.length, col.prec, col.scale) {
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
                        60 => Value::Money(i64::from_le_bytes([
                            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
                        ]) as i128),
                        122 => Value::SmallMoney(i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as i64),
                        106 | 108 => decode_sql_decimal(s, col.scale),
                        58 => decode_sql_smalldatetime(s),
                        61 => decode_sql_datetime(s),
                        40 => decode_sql_date(s),
                        41 => decode_sql_time(s, col.scale),
                        42 => decode_sql_datetime2(s, col.scale),
                        43 => decode_sql_datetimeoffset(s, col.scale),
                        36 => {
                            let mut arr = [0u8; 16];
                            arr.copy_from_slice(&s[..16]);
                            Value::UniqueIdentifier(uuid::Uuid::from_bytes_le(arr))
                        }
                        175 => Value::Char(super::tsql_export::decode_cp1252(s)),
                        239 => Value::NChar(decode_utf16le(s)),
                        173 | 189 => Value::Binary(s.to_vec()),
                        _ => Value::Null,
                    };
                    values.push(v);
                } else {
                    values.push(Value::Null);
                }
            }
        } else {
            // Variable-length column (inline or complex LOB/ROW_OVERFLOW/legacy TEXT pointer)
            let vslot = rec.var_cols.get(var_idx).copied().unwrap_or(VarColSlice::Empty);
            var_idx += 1;
            if is_null {
                values.push(Value::Null);
            } else {
                let resolved_owned: Option<Vec<u8>> = match vslot {
                    VarColSlice::Complex(ptr) => {
                        if matches!(col.xtype, 34 | 35 | 99) && ptr.len() == 16 {
                            resolve_legacy_text_pointer(ptr, pages)
                                .or_else(|| resolve_complex_var_column(ptr, pages))
                        } else {
                            resolve_complex_var_column(ptr, pages)
                        }
                    }
                    _ => None,
                };
                let slice_opt: Option<&[u8]> = match vslot {
                    VarColSlice::Inline(s) => Some(s),
                    VarColSlice::Complex(_) => resolved_owned.as_deref(),
                    VarColSlice::Empty => None,
                };
                if let Some(s) = slice_opt {
                    let v = match col.xtype {
                        167 | 35 => Value::VarChar(super::tsql_export::decode_cp1252(s)),
                        231 | 99 => Value::NVarChar(decode_utf16le(s)),
                        165 | 34 => Value::VarBinary(s.to_vec()),
                        98 => super::sql_variant_codec::decode_sql_variant(s),
                        241 => {
                            if super::binxml::is_binxml(s) {
                                match super::binxml::decode_binxml(s) {
                                    Ok(xml) => Value::NVarChar(xml),
                                    Err(_) => Value::NVarChar(decode_utf16le(s)),
                                }
                            } else {
                                Value::NVarChar(decode_utf16le(s))
                            }
                        }
                        _ => Value::NVarChar(decode_utf16le(s)),
                    };
                    values.push(v);
                } else {
                    values.push(Value::Null);
                }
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
    let status = if rec.fixed_data.len() >= 13 {
        u32::from_le_bytes([
            rec.fixed_data[9],
            rec.fixed_data[10],
            rec.fixed_data[11],
            rec.fixed_data[12],
        ])
    } else {
        0
    };
    let obj_type = String::from_utf8_lossy(&rec.fixed_data[13..15])
        .trim()
        .to_string();
    let pid = if rec.fixed_data.len() >= 19 {
        i32::from_le_bytes([
            rec.fixed_data[15],
            rec.fixed_data[16],
            rec.fixed_data[17],
            rec.fixed_data[18],
        ])
    } else {
        0
    };
    let intprop = if rec.fixed_data.len() >= 24 {
        u32::from_le_bytes([
            rec.fixed_data[20],
            rec.fixed_data[21],
            rec.fixed_data[22],
            rec.fixed_data[23],
        ])
    } else {
        0
    };
    let name = rec
        .var_cols
        .first()
        .and_then(|o| o.as_inline())
        .map(decode_utf16le)
        .unwrap_or_default();
    if matches!(
        obj_type.as_str(),
        "U" | "V" | "P" | "FN" | "IF" | "TF" | "PK" | "UQ" | "D" | "C" | "F"
    ) && !name.is_empty()
    {
        Some(SysSchObj {
            id,
            nsid,
            pid,
            status,
            intprop,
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
    let nullable = (status & 0x01) == 0;
    let is_identity = (status & 0x04) != 0;
    let name = rec
        .var_cols
        .first()
        .and_then(|o| o.as_inline())
        .map(decode_utf16le)
        .unwrap_or_else(|| format!("col_{}", colid));
    let idtval = if is_identity && !rec.is_null(15) {
        rec.var_cols
            .get(1)
            .and_then(|o| o.as_inline())
            .filter(|b| !b.is_empty())
            .map(|b| b.to_vec())
    } else {
        None
    };
    Some(SysColPar {
        table_id,
        colid,
        xtype,
        length,
        prec,
        scale,
        nullable,
        is_identity,
        idtval,
        name,
    })
}

/// Parse `sys.sysbinobjs` (`obj_id = 64`) schema records (`class == 0x32`).
fn parse_sysbinobj_schema(rec: &RawRecord<'_>) -> Option<(i32, String)> {
    if rec.fixed_data.len() < 5 || rec.fixed_data[0] != 0x32 {
        return None;
    }
    let schema_id = i32::from_le_bytes([
        rec.fixed_data[1],
        rec.fixed_data[2],
        rec.fixed_data[3],
        rec.fixed_data[4],
    ]);
    let name = rec
        .var_cols
        .first()
        .and_then(|o| o.as_inline())
        .map(decode_utf16le)?;
    if name.is_empty() {
        return None;
    }
    Some((schema_id, name))
}

/// Parse `sys.sysidxstats` (`obj_id = 54`) index metadata.
fn parse_sysidxstat_record(rec: &RawRecord<'_>) -> Option<SysIdxStat> {
    if rec.fixed_data.len() < 8 {
        return None;
    }
    let table_id = i32::from_le_bytes([
        rec.fixed_data[0],
        rec.fixed_data[1],
        rec.fixed_data[2],
        rec.fixed_data[3],
    ]);
    let indid = i32::from_le_bytes([
        rec.fixed_data[4],
        rec.fixed_data[5],
        rec.fixed_data[6],
        rec.fixed_data[7],
    ]);
    let status = if rec.fixed_data.len() >= 12 {
        u32::from_le_bytes([
            rec.fixed_data[8],
            rec.fixed_data[9],
            rec.fixed_data[10],
            rec.fixed_data[11],
        ])
    } else {
        0
    };
    let name = rec
        .var_cols
        .first()
        .and_then(|o| o.as_inline())
        .map(decode_utf16le)
        .unwrap_or_default();
    if indid > 0 && !name.is_empty() {
        Some(SysIdxStat {
            table_id,
            indid,
            status,
            name,
        })
    } else {
        None
    }
}

/// Parse `sys.sysiscols` (`obj_id = 55`) index key column mappings: `(table_id, indid, subid, colid)`.
/// In SQL Server's `sys.sysiscols` layout, `fixed_data[12..16]` is `status` and `fixed_data[16..20]`
/// is `intprop` (the actual table `colid` in `sys.syscolpars`).
fn parse_sysiscol_record(rec: &RawRecord<'_>) -> Option<(i32, i32, i32, i32)> {
    if rec.fixed_data.len() < 16 {
        return None;
    }
    let table_id = i32::from_le_bytes([
        rec.fixed_data[0],
        rec.fixed_data[1],
        rec.fixed_data[2],
        rec.fixed_data[3],
    ]);
    let indid = i32::from_le_bytes([
        rec.fixed_data[4],
        rec.fixed_data[5],
        rec.fixed_data[6],
        rec.fixed_data[7],
    ]);
    let subid = i32::from_le_bytes([
        rec.fixed_data[8],
        rec.fixed_data[9],
        rec.fixed_data[10],
        rec.fixed_data[11],
    ]);
    let colid = if rec.fixed_data.len() >= 20 {
        i32::from_le_bytes([
            rec.fixed_data[16],
            rec.fixed_data[17],
            rec.fixed_data[18],
            rec.fixed_data[19],
        ])
    } else {
        i32::from_le_bytes([
            rec.fixed_data[12],
            rec.fixed_data[13],
            rec.fixed_data[14],
            rec.fixed_data[15],
        ])
    };
    if indid > 0 && subid > 0 && colid > 0 {
        Some((table_id, indid, subid, colid))
    } else {
        None
    }
}

/// Parse `sys.syssingleobjrefs` (`obj_id = 74`): `(class, depid, depsubid, indepid, indepsubid)`.
fn parse_syssingleobjref_record(rec: &RawRecord<'_>) -> Option<(u8, i32, i32, i32, i32)> {
    if rec.fixed_data.len() < 17 {
        return None;
    }
    let class = rec.fixed_data[0];
    let depid = i32::from_le_bytes([
        rec.fixed_data[1],
        rec.fixed_data[2],
        rec.fixed_data[3],
        rec.fixed_data[4],
    ]);
    let depsubid = i32::from_le_bytes([
        rec.fixed_data[5],
        rec.fixed_data[6],
        rec.fixed_data[7],
        rec.fixed_data[8],
    ]);
    let indepid = i32::from_le_bytes([
        rec.fixed_data[9],
        rec.fixed_data[10],
        rec.fixed_data[11],
        rec.fixed_data[12],
    ]);
    let indepsubid = i32::from_le_bytes([
        rec.fixed_data[13],
        rec.fixed_data[14],
        rec.fixed_data[15],
        rec.fixed_data[16],
    ]);
    Some((class, depid, depsubid, indepid, indepsubid))
}

/// Decode SQL text stored in `sys.sysobjvalues` (`valclass == 1`, `imageval` at `var_cols[1]`).
/// SQL Server stores ASCII/UTF-8 or UTF-16LE (inline or LOB-backed).
fn parse_sysobjvalue_sql(rec: &RawRecord<'_>, pages: &MdfPageMap) -> Option<(i32, String)> {
    if rec.fixed_data.len() < 5 || rec.fixed_data[0] != 1 {
        return None;
    }
    let obj_id = i32::from_le_bytes([
        rec.fixed_data[1],
        rec.fixed_data[2],
        rec.fixed_data[3],
        rec.fixed_data[4],
    ]);
    let vslot = *rec.var_cols.get(1)?;
    let owned = match vslot {
        VarColSlice::Complex(ptr) => resolve_complex_var_column(ptr, pages),
        _ => None,
    };
    let raw: &[u8] = match vslot {
        VarColSlice::Inline(s) => s,
        VarColSlice::Complex(_) => owned.as_deref()?,
        VarColSlice::Empty => return None,
    };
    if raw.is_empty() {
        return None;
    }
    // Heuristic: UTF-16LE ASCII has 0x00 in odd bytes; otherwise treat as UTF-8
    let looks_utf16le = raw.len() >= 4
        && raw.len().is_multiple_of(2)
        && raw.iter().skip(1).step_by(2).take(8).filter(|&&b| b == 0).count() >= 4;
    let sql = if looks_utf16le {
        decode_utf16le(raw)
    } else {
        String::from_utf8_lossy(raw).into_owned()
    };
    let trimmed = sql.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some((obj_id, trimmed))
    }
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

/// Extract a `tsql-lite` database snapshot, table rows, and module DDLs from a pre-built
/// `(file_id, page_id) -> 8KB page` map (enabling FULL + DIFF page overlays).
pub fn extract_database_from_page_map(pages: &MdfPageMap) -> Result<ExtractedMdfDatabase, DbError> {
    let mut data_pages: Vec<(MdfPageHeader, &[u8])> = Vec::new();
    let mut sorted_keys: Vec<(u16, u32)> = pages.keys().copied().collect();
    sorted_keys.sort();
    for key in sorted_keys {
        let page = &pages[&key];
        if let Some(hdr) = MdfPageHeader::parse(page) {
            if hdr.page_type == 1 && hdr.level == 0 {
                data_pages.push((hdr, page.as_slice()));
            }
        }
    }
    if data_pages.is_empty() {
        return Err(DbError::Execution(
            "No readable 8KB MDF data pages found in MQDA stream (backup may be compressed or TDE-encrypted).".into(),
        ));
    }

    // 1. Parse sys.sysbinobjs (obj_id = 64) for real schema names
    let mut schema_names: HashMap<i32, String> = HashMap::new();
    schema_names.insert(1, "dbo".to_string());
    for &(hdr, page) in &data_pages {
        if hdr.obj_id != SYSBINOBJS_OBJ_ID {
            continue;
        }
        for rec in iter_page_records(page, hdr.slot_cnt) {
            if let Some((sid, name)) = parse_sysbinobj_schema(&rec) {
                schema_names.insert(sid, name);
            }
        }
    }

    // 2. Parse sys.sysschobjs (obj_id = 34): tables (U), constraints (PK/UQ/D/C/F), modules (V/P/FN/IF/TF)
    let mut user_tables: Vec<SysSchObj> = Vec::new();
    let mut pk_by_table_and_name: HashSet<(i32, String)> = HashSet::new();
    let mut uq_by_table_and_name: HashSet<(i32, String)> = HashSet::new();
    let mut default_objs: Vec<SysSchObj> = Vec::new();
    let mut check_objs: Vec<SysSchObj> = Vec::new();
    let mut fk_objs: Vec<SysSchObj> = Vec::new();
    let mut constraint_expr_ids: HashSet<i32> = HashSet::new();
    let mut user_module_ids: HashSet<i32> = HashSet::new();
    for &(hdr, page) in &data_pages {
        if hdr.obj_id != SYSSCHOBJS_OBJ_ID {
            continue;
        }
        for rec in iter_page_records(page, hdr.slot_cnt) {
            if let Some(obj) = parse_sysschobj_record(&rec) {
                match obj.obj_type.as_str() {
                    "U" => user_tables.push(obj),
                    "PK" => {
                        pk_by_table_and_name.insert((obj.pid, obj.name));
                    }
                    "UQ" => {
                        uq_by_table_and_name.insert((obj.pid, obj.name));
                    }
                    "D" => {
                        constraint_expr_ids.insert(obj.id);
                        default_objs.push(obj);
                    }
                    "C" => {
                        constraint_expr_ids.insert(obj.id);
                        check_objs.push(obj);
                    }
                    "F" => {
                        fk_objs.push(obj);
                    }
                    "V" | "P" | "FN" | "IF" | "TF" => {
                        // Positive object IDs are user modules; negative are internal system modules
                        if obj.id > 0 {
                            user_module_ids.insert(obj.id);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // 3. Parse sys.sysidxstats (54) & sys.sysiscols (55) for PK, UNIQUE constraints, and secondary indexes
    let mut idxstats_by_table: HashMap<i32, Vec<SysIdxStat>> = HashMap::new();
    for &(hdr, page) in &data_pages {
        if hdr.obj_id != SYSIDXSTATS_OBJ_ID {
            continue;
        }
        for rec in iter_page_records(page, hdr.slot_cnt) {
            if let Some(idx) = parse_sysidxstat_record(&rec) {
                idxstats_by_table.entry(idx.table_id).or_default().push(idx);
            }
        }
    }
    let mut iscols_by_index: HashMap<(i32, i32), Vec<(i32, i32)>> = HashMap::new();
    for &(hdr, page) in &data_pages {
        if hdr.obj_id != SYSISCOLS_OBJ_ID {
            continue;
        }
        for rec in iter_page_records(page, hdr.slot_cnt) {
            if let Some((tid, indid, subid, colid)) = parse_sysiscol_record(&rec) {
                iscols_by_index.entry((tid, indid)).or_default().push((subid, colid));
            }
        }
    }
    for cols_vec in iscols_by_index.values_mut() {
        cols_vec.sort_by_key(|&(subid, _)| subid);
    }

    // 3b. Parse sys.syssingleobjrefs (74) for FOREIGN KEY target table & column mappings
    let mut fk_ref_table: HashMap<i32, i32> = HashMap::new();
    let mut fk_child_cols: HashMap<i32, Vec<(i32, i32)>> = HashMap::new();
    let mut fk_parent_cols: HashMap<i32, Vec<(i32, i32)>> = HashMap::new();
    for &(hdr, page) in &data_pages {
        if hdr.obj_id != SYSSINGLEOBJREFS_OBJ_ID {
            continue;
        }
        for rec in iter_page_records(page, hdr.slot_cnt) {
            if let Some((class, depid, depsubid, indepid, indepsubid)) =
                parse_syssingleobjref_record(&rec)
            {
                match class {
                    27 => {
                        fk_ref_table.insert(depid, indepid);
                    }
                    28 => {
                        fk_child_cols.entry(depid).or_default().push((depsubid, indepsubid));
                    }
                    29 => {
                        fk_parent_cols.entry(depid).or_default().push((depsubid, indepsubid));
                    }
                    _ => {}
                }
            }
        }
    }

    // 4. Parse sys.sysobjvalues (60) for user views / procedures / functions AND DEFAULT/CHECK expressions
    let mut module_ddls: Vec<String> = Vec::new();
    let mut constraint_sql_by_id: HashMap<i32, String> = HashMap::new();
    for &(hdr, page) in &data_pages {
        if hdr.obj_id != SYSOBJVALUES_OBJ_ID {
            continue;
        }
        for rec in iter_page_records(page, hdr.slot_cnt) {
            if let Some((oid, sql)) = parse_sysobjvalue_sql(&rec, pages) {
                if user_module_ids.contains(&oid) {
                    module_ddls.push(sql);
                } else if constraint_expr_ids.contains(&oid) {
                    constraint_sql_by_id.insert(oid, sql);
                }
            }
        }
    }

    // 5. Parse sys.syscolpars (obj_id = 41)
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

    // Pre-index SQL Server table object IDs -> (schema_name, table_name, colid -> col_name) for FK resolution
    let mut table_meta_by_oid: HashMap<i32, (String, String, HashMap<i32, String>)> = HashMap::new();
    for obj in &user_tables {
        let sname = schema_names
            .get(&obj.nsid)
            .cloned()
            .unwrap_or_else(|| format!("schema_{}", obj.nsid));
        let cmap: HashMap<i32, String> = cols_by_table
            .get(&obj.id)
            .map(|cs| cs.iter().map(|c| (c.colid, c.name.clone())).collect())
            .unwrap_or_default();
        table_meta_by_oid.insert(obj.id, (sname, obj.name.clone(), cmap));
    }

    // Pre-index DEFAULT and CHECK constraints by parent table_id
    let mut defaults_by_table_col: HashMap<(i32, i32), (String, crate::ast::Expr)> = HashMap::new();
    for d in &default_objs {
        if let Some(sql) = constraint_sql_by_id.get(&d.id) {
            if let Some(expr) = parse_sql_constraint_expr(sql, false) {
                defaults_by_table_col.insert((d.pid, d.intprop as i32), (d.name.clone(), expr));
            }
        }
    }
    let mut checks_by_table: HashMap<i32, Vec<(String, i32, crate::ast::Expr, bool)>> = HashMap::new();
    for c in &check_objs {
        if let Some(sql) = constraint_sql_by_id.get(&c.id) {
            if let Some(expr) = parse_sql_constraint_expr(sql, true) {
                let disabled = (c.status & 0x01) != 0;
                checks_by_table.entry(c.pid).or_default().push((
                    c.name.clone(),
                    c.intprop as i32,
                    expr,
                    !disabled,
                ));
            }
        }
    }

    // 6. Parse sys.sysrowsets (obj_id = 5) & sys.sysallocunits (obj_id = 7)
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

    // 7. Build TableDefs, IndexDefs, and decode user table rows
    let mut tables: Vec<TableDef> = Vec::new();
    let mut indexes: Vec<IndexDef> = Vec::new();
    let mut table_rows: HashMap<u32, Vec<StoredRow>> = HashMap::new();
    let mut used_schemas: Vec<String> = vec!["dbo".to_string()];
    let mut next_synthetic_id: u32 = 1;
    let mut next_index_id: u32 = 1;

    for obj in &user_tables {
        let mut cols = cols_by_table.remove(&obj.id).unwrap_or_default();
        cols.sort_by_key(|c| c.colid);
        if cols.is_empty() {
            continue;
        }

        let synthetic_tbl_id = next_synthetic_id;
        next_synthetic_id += 1;

        let schema_name = schema_names
            .get(&obj.nsid)
            .cloned()
            .unwrap_or_else(|| format!("schema_{}", obj.nsid));
        if !used_schemas.iter().any(|s| s.eq_ignore_ascii_case(&schema_name)) {
            used_schemas.push(schema_name.clone());
        }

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
                rows.push(decode_user_row(&rec, &cols, pages));
            }
        }

        // Map SQL Server colid -> (1-based synthetic ColumnDef.id, col_name)
        let colid_to_synth: HashMap<i32, (u32, String)> = cols
            .iter()
            .enumerate()
            .map(|(i, c)| (c.colid, ((i + 1) as u32, c.name.clone())))
            .collect();

        // Classify all indexes on this table: PK, UQ constraint, or secondary index
        let mut pk_col_ids: HashSet<i32> = HashSet::new();
        let mut pk_is_clustered = false;
        let mut unique_constraints: Vec<UniqueConstraintDef> = Vec::new();
        let mut single_col_unique: HashSet<i32> = HashSet::new();

        if let Some(tbl_idxs) = idxstats_by_table.get(&obj.id) {
            for idx in tbl_idxs {
                let key_colids: Vec<i32> = iscols_by_index
                    .get(&(obj.id, idx.indid))
                    .map(|v| v.iter().map(|&(_, cid)| cid).collect())
                    .unwrap_or_default();
                let is_clustered = idx.indid == 1;
                let is_unique = (idx.status & 0x08) != 0;
                let is_pk = (idx.status & 0x20) != 0
                    || pk_by_table_and_name.contains(&(obj.id, idx.name.clone()));
                let is_uq = (idx.status & 0x40) != 0
                    || uq_by_table_and_name.contains(&(obj.id, idx.name.clone()));

                if is_pk {
                    pk_is_clustered = is_clustered;
                    for cid in key_colids {
                        pk_col_ids.insert(cid);
                    }
                } else if is_uq {
                    let uq_names: Vec<String> = key_colids
                        .iter()
                        .filter_map(|cid| colid_to_synth.get(cid).map(|(_, n)| n.clone()))
                        .collect();
                    if uq_names.len() == 1 {
                        single_col_unique.insert(key_colids[0]);
                    }
                    if !uq_names.is_empty() {
                        unique_constraints.push(UniqueConstraintDef {
                            name: Some(idx.name.clone()),
                            columns: uq_names,
                            is_clustered,
                        });
                    }
                } else {
                    let synth_cids: Vec<u32> = key_colids
                        .iter()
                        .filter_map(|cid| colid_to_synth.get(cid).map(|(sid, _)| *sid))
                        .collect();
                    if !synth_cids.is_empty() {
                        indexes.push(IndexDef {
                            id: next_index_id,
                            schema_id: 1,
                            table_id: synthetic_tbl_id,
                            name: idx.name.clone(),
                            column_ids: synth_cids,
                            is_unique,
                            is_clustered,
                            filter_predicate: None,
                        });
                        next_index_id += 1;
                    }
                }
            }
        }

        // Collect table-level and column-level CHECK constraints
        let mut table_checks: Vec<CheckConstraintDef> = Vec::new();
        let mut col_checks: HashMap<i32, (String, crate::ast::Expr)> = HashMap::new();
        if let Some(chks) = checks_by_table.get(&obj.id) {
            for (cname, colid, expr, enabled) in chks {
                if *colid > 0 && *enabled && !col_checks.contains_key(colid) {
                    col_checks.insert(*colid, (cname.clone(), expr.clone()));
                } else {
                    table_checks.push(CheckConstraintDef {
                        name: cname.clone(),
                        expr: expr.clone(),
                        enabled: *enabled,
                        is_not_trusted: false,
                    });
                }
            }
        }

        let col_defs: Vec<ColumnDef> = cols
            .iter()
            .enumerate()
            .map(|(idx, c)| {
                let is_pk = pk_col_ids.contains(&c.colid);
                let identity = if c.is_identity {
                    if let Some((seed, inc, last_val, is_unused)) = c
                        .idtval
                        .as_deref()
                        .and_then(|b| decode_identity_idtval(c.xtype, b))
                    {
                        let current = if is_unused {
                            seed
                        } else {
                            last_val.saturating_add(inc)
                        };
                        Some(IdentityDef {
                            seed,
                            increment: inc,
                            current,
                        })
                    } else {
                        let max_val = rows
                            .iter()
                            .filter_map(|r| match r.values.get(idx) {
                                Some(Value::Int(v)) => Some(*v as i64),
                                Some(Value::BigInt(v)) => Some(*v),
                                Some(Value::SmallInt(v)) => Some(*v as i64),
                                Some(Value::TinyInt(v)) => Some(*v as i64),
                                _ => None,
                            })
                            .max();
                        Some(IdentityDef {
                            seed: 1,
                            increment: 1,
                            current: max_val.map(|m| m.saturating_add(1)).unwrap_or(1),
                        })
                    }
                } else {
                    None
                };
                let (default_constraint_name, default) = match defaults_by_table_col.get(&(obj.id, c.colid)) {
                    Some((dname, dexpr)) => (Some(dname.clone()), Some(dexpr.clone())),
                    None => (None, None),
                };
                let (check_constraint_name, check) = match col_checks.get(&c.colid) {
                    Some((cname, cexpr)) => (Some(cname.clone()), Some(cexpr.clone())),
                    None => (None, None),
                };
                ColumnDef {
                    id: (idx + 1) as u32,
                    name: c.name.clone(),
                    data_type: sql_xtype_to_datatype(c.xtype, c.length, c.prec, c.scale),
                    nullable: c.nullable,
                    primary_key: is_pk,
                    unique: single_col_unique.contains(&c.colid),
                    identity,
                    default,
                    default_constraint_name,
                    check,
                    check_constraint_name,
                    computed_expr: None,
                    collation: None,
                    is_clustered: is_pk && pk_is_clustered,
                    ansi_padding_on: true,
                    is_rowversion: c.xtype == 189,
                }
            })
            .collect();

        // Collect FOREIGN KEY constraints owned by this table
        let mut foreign_keys: Vec<ForeignKeyDef> = Vec::new();
        for fk in fk_objs.iter().filter(|f| f.pid == obj.id) {
            let Some(&parent_oid) = fk_ref_table.get(&fk.id) else {
                continue;
            };
            let Some((parent_schema, parent_name, parent_col_map)) = table_meta_by_oid.get(&parent_oid) else {
                continue;
            };
            let mut ccols = fk_child_cols.get(&fk.id).cloned().unwrap_or_default();
            let mut pcols = fk_parent_cols.get(&fk.id).cloned().unwrap_or_default();
            ccols.sort_by_key(|&(ord, _)| ord);
            pcols.sort_by_key(|&(ord, _)| ord);
            let child_col_names: Vec<String> = ccols
                .iter()
                .filter_map(|&(_, cid)| colid_to_synth.get(&cid).map(|(_, n)| n.clone()))
                .collect();
            let parent_col_names: Vec<String> = pcols
                .iter()
                .filter_map(|&(_, cid)| parent_col_map.get(&cid).cloned())
                .collect();
            if child_col_names.is_empty() || child_col_names.len() != parent_col_names.len() {
                continue;
            }
            foreign_keys.push(ForeignKeyDef {
                name: fk.name.clone(),
                columns: child_col_names,
                referenced_table: ObjectName {
                    database: None,
                    schema: Some(parent_schema.clone()),
                    name: parent_name.clone(),
                },
                referenced_columns: parent_col_names,
                on_update: decode_fk_referential_action(fk.status >> 12),
                on_delete: decode_fk_referential_action(fk.status >> 14),
                enabled: (fk.status & 0x01) == 0,
                is_not_trusted: false,
            });
        }

        tables.push(TableDef {
            id: synthetic_tbl_id,
            schema_id: 1,
            schema_name,
            name: obj.name.clone(),
            columns: col_defs,
            foreign_keys,
            check_constraints: table_checks,
            unique_constraints,
        });

        table_rows.insert(synthetic_tbl_id, rows);
    }

    let snapshot = DatabaseCatalogSnapshot {
        source_database: "mdf_import".to_string(),
        source_is_user_db: true,
        compatibility_level: 160,
        recovery_model: "FULL".to_string(),
        read_committed_snapshot: false,
        allow_snapshot_isolation: false,
        schemas: used_schemas,
        tables,
        indexes,
        views: Vec::new(),
        routines: Vec::new(),
        triggers: Vec::new(),
        sequences: Vec::new(),
        synonyms: Vec::new(),
    };

    Ok(ExtractedMdfDatabase {
        catalog: snapshot,
        table_rows,
        module_ddls,
    })
}

/// Extract a `tsql-lite` database snapshot, table rows, and module DDLs from one or more
/// `MQDA` streams extracted from an MTF backup set.
#[allow(dead_code)]
pub fn extract_database_from_mdf_streams(
    mqda_streams: &[Vec<u8>],
) -> Result<ExtractedMdfDatabase, DbError> {
    if mqda_streams.iter().all(|s| s.len() < MDF_PAGE_SIZE) {
        return Err(DbError::Execution(
            "MTF MQDA stream does not contain any 8KB MDF pages.".into(),
        ));
    }
    let pages = collect_mdf_pages_map(mqda_streams);
    extract_database_from_page_map(&pages)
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
                is_identity: false,
                idtval: None,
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
                is_identity: false,
                idtval: None,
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
                is_identity: false,
                idtval: None,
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
                is_identity: false,
                idtval: None,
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
        let row = decode_user_row(&recs[0], &cols, &MdfPageMap::new());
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

    fn make_text_mix_page(page_id: u32, fragments: &[(u16, &[u8])]) -> [u8; MDF_PAGE_SIZE] {
        let mut page = [0u8; MDF_PAGE_SIZE];
        page[0] = 1;
        page[1] = 3; // TEXT_MIX
        page[22..24].copy_from_slice(&(fragments.len() as u16).to_le_bytes());
        page[32..36].copy_from_slice(&page_id.to_le_bytes());
        page[36..38].copy_from_slice(&1u16.to_le_bytes());
        let mut cursor = MDF_HEADER_SIZE;
        for (idx, &(frag_type, body)) in fragments.iter().enumerate() {
            let rec_len = (14 + body.len()) as u16;
            page[cursor] = 0x08;
            page[cursor + 2..cursor + 4].copy_from_slice(&rec_len.to_le_bytes());
            page[cursor + 12..cursor + 14].copy_from_slice(&frag_type.to_le_bytes());
            page[cursor + 14..cursor + 14 + body.len()].copy_from_slice(body);
            let slot_pos = MDF_PAGE_SIZE - 2 * (idx + 1);
            page[slot_pos..slot_pos + 2].copy_from_slice(&(cursor as u16).to_le_bytes());
            cursor += rec_len as usize;
        }
        page[30..32].copy_from_slice(&(cursor as u16).to_le_bytes());
        page
    }

    #[test]
    fn test_resolve_complex_var_column_blob_inline_root_and_row_overflow() {
        let mut pages = MdfPageMap::new();
        pages.insert(
            (1, 336),
            make_text_mix_page(336, &[(3, b"Hello, "), (3, b"LOB World!")]),
        );
        pages.insert(
            (1, 337),
            make_text_mix_page(337, &[(3, b"OverflowPayload")]),
        );

        // 1. BLOB_INLINE_DATA (0x00)
        let mut inline_blob = vec![0x00u8; 8];
        inline_blob.extend_from_slice(b"InlineData");
        assert_eq!(
            resolve_complex_var_column(&inline_blob, &pages).as_deref(),
            Some(b"InlineData".as_slice())
        );

        // 2. ROW_OVERFLOW (0x02, 24 bytes)
        let mut overflow_ptr = vec![0u8; 24];
        overflow_ptr[0] = 0x02;
        overflow_ptr[12..16].copy_from_slice(&15u32.to_le_bytes());
        overflow_ptr[16..20].copy_from_slice(&337u32.to_le_bytes());
        overflow_ptr[20..22].copy_from_slice(&1u16.to_le_bytes());
        overflow_ptr[22..24].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(
            resolve_complex_var_column(&overflow_ptr, &pages).as_deref(),
            Some(b"OverflowPayload".as_slice())
        );

        // 3. BLOB_INLINE_ROOT (0x04, level 0, 2 links)
        let mut root_ptr = vec![0u8; 12 + 24];
        root_ptr[0] = 0x04;
        root_ptr[1] = 0; // level 0
        // link 0 -> (1:336:0)
        root_ptr[12..16].copy_from_slice(&7u32.to_le_bytes());
        root_ptr[16..20].copy_from_slice(&336u32.to_le_bytes());
        root_ptr[20..22].copy_from_slice(&1u16.to_le_bytes());
        root_ptr[22..24].copy_from_slice(&0u16.to_le_bytes());
        // link 1 -> (1:336:1)
        root_ptr[24..28].copy_from_slice(&17u32.to_le_bytes());
        root_ptr[28..32].copy_from_slice(&336u32.to_le_bytes());
        root_ptr[32..34].copy_from_slice(&1u16.to_le_bytes());
        root_ptr[34..36].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(
            resolve_complex_var_column(&root_ptr, &pages).as_deref(),
            Some(b"Hello, LOB World!".as_slice())
        );
    }

    #[test]
    fn test_decode_sql_extra_temporal_and_money_types() {
        // SMALLDATETIME: 2026-04-15 14:30:00
        let d = NaiveDate::from_ymd_opt(2026, 4, 15).unwrap();
        let days_1900 = (d - NaiveDate::from_ymd_opt(1900, 1, 1).unwrap()).num_days() as u16;
        let mins: u16 = 14 * 60 + 30;
        let mut sdt = Vec::new();
        sdt.extend_from_slice(&mins.to_le_bytes());
        sdt.extend_from_slice(&days_1900.to_le_bytes());
        assert_eq!(
            decode_sql_smalldatetime(&sdt),
            Value::SmallDateTime(NaiveDateTime::new(
                d,
                NaiveTime::from_hms_opt(14, 30, 0).unwrap()
            ))
        );

        // TIME(3): 14:30:05.123 -> 4 bytes
        let t_ticks: u64 = ((14 * 3600 + 30 * 60 + 5) * 1000) + 123;
        let t_bytes = t_ticks.to_le_bytes();
        assert_eq!(
            decode_sql_time(&t_bytes[..4], 3),
            Value::Time(NaiveTime::from_hms_milli_opt(14, 30, 5, 123).unwrap())
        );

        // DATETIME2(3): 2026-04-15 14:30:05.123 -> 4B time + 3B date
        let days_0001 = (d - NaiveDate::from_ymd_opt(1, 1, 1).unwrap()).num_days() as u32;
        let mut dt2 = t_bytes[..4].to_vec();
        dt2.extend_from_slice(&days_0001.to_le_bytes()[..3]);
        assert_eq!(
            decode_sql_datetime2(&dt2, 3),
            Value::DateTime2(NaiveDateTime::new(
                d,
                NaiveTime::from_hms_milli_opt(14, 30, 5, 123).unwrap()
            ))
        );

        // DATETIMEOFFSET(0): UTC 14:30:05 + offset +120m => local 16:30:05 +02:00
        let t0_ticks: u64 = 14 * 3600 + 30 * 60 + 5;
        let mut dto = t0_ticks.to_le_bytes()[..3].to_vec();
        dto.extend_from_slice(&days_0001.to_le_bytes()[..3]);
        dto.extend_from_slice(&120i16.to_le_bytes());
        assert_eq!(
            decode_sql_datetimeoffset(&dto, 0),
            Value::DateTimeOffset("2026-04-15 16:30:05 +02:00".to_string())
        );
    }

    #[test]
    fn test_parse_forwarding_stub_and_skip_ghost_records() {
        let mut stub = vec![0u8; 9];
        stub[0] = 0x04; // rec_type = 2 (FORWARDING_STUB)
        stub[1..5].copy_from_slice(&400u32.to_le_bytes());
        stub[5..7].copy_from_slice(&1u16.to_le_bytes());
        stub[7..9].copy_from_slice(&3u16.to_le_bytes());

        let mut ghost = make_primary_record(&42i32.to_le_bytes(), 1, &[0], &[]);
        ghost[0] = (ghost[0] & !0x0E) | (6 << 1); // rec_type = 6 (GHOST_DATA_RECORD)

        let mut forwarded = make_primary_record(&99i32.to_le_bytes(), 1, &[0], &[]);
        forwarded[0] = (forwarded[0] & !0x0E) | (1 << 1); // rec_type = 1 (FORWARDED_RECORD)

        let page = make_data_page(200, 0, 10, &[stub, ghost, forwarded]);
        // Slot 0 is a forwarding stub
        let slot0_off = u16::from_le_bytes([page[MDF_PAGE_SIZE - 2], page[MDF_PAGE_SIZE - 1]]) as usize;
        assert_eq!(parse_forwarding_stub(&page, slot0_off), Some((1, 400, 3)));

        // iter_page_records skips both stub (2) and ghost (6), returning only the forwarded record (1)
        let recs = iter_page_records(&page, 3);
        assert_eq!(recs.len(), 1);
        assert_eq!(i32::from_le_bytes(recs[0].fixed_data[0..4].try_into().unwrap()), 99);
    }

    #[test]
    fn test_overlay_mdf_pages_for_differential_backup() {
        let base_p1 = make_data_page(100, 0, 50, &[make_primary_record(&1i32.to_le_bytes(), 1, &[0], &[])]);
        let base_p2 = make_data_page(100, 0, 51, &[make_primary_record(&2i32.to_le_bytes(), 1, &[0], &[])]);
        let mut full_stream = Vec::new();
        full_stream.extend_from_slice(&base_p1);
        full_stream.extend_from_slice(&base_p2);

        let mut map = collect_mdf_pages_map(&[full_stream]);
        assert_eq!(map.len(), 2);

        // DIFF backup modifies page (1:51) with value 222 and adds page (1:52) with value 333
        let diff_p2 = make_data_page(100, 0, 51, &[make_primary_record(&222i32.to_le_bytes(), 1, &[0], &[])]);
        let diff_p3 = make_data_page(100, 0, 52, &[make_primary_record(&333i32.to_le_bytes(), 1, &[0], &[])]);
        let mut diff_stream = Vec::new();
        diff_stream.extend_from_slice(&diff_p2);
        diff_stream.extend_from_slice(&diff_p3);

        overlay_mdf_pages(&mut map, &[diff_stream]);
        assert_eq!(map.len(), 3);
        let r50 = iter_page_records(&map[&(1, 50)], 1);
        let r51 = iter_page_records(&map[&(1, 51)], 1);
        let r52 = iter_page_records(&map[&(1, 52)], 1);
        assert_eq!(i32::from_le_bytes(r50[0].fixed_data[0..4].try_into().unwrap()), 1);
        assert_eq!(i32::from_le_bytes(r51[0].fixed_data[0..4].try_into().unwrap()), 222);
        assert_eq!(i32::from_le_bytes(r52[0].fixed_data[0..4].try_into().unwrap()), 333);
    }

    #[test]
    fn test_parse_sysbinobj_schema_and_sysobjvalue_sql() {
        // sys.sysbinobjs schema record: class=0x32, id=5, name="sales"
        let mut sb_fixed = vec![0u8; 5];
        sb_fixed[0] = 0x32;
        sb_fixed[1..5].copy_from_slice(&5i32.to_le_bytes());
        let sales_u16: Vec<u8> = "sales".encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        let sb_raw = make_primary_record(&sb_fixed, 2, &[0], &[&sales_u16]);
        let sb_page = make_data_page(SYSBINOBJS_OBJ_ID, 0, 1, &[sb_raw]);
        assert_eq!(
            parse_sysbinobj_schema(&iter_page_records(&sb_page, 1)[0]),
            Some((5, "sales".to_string()))
        );

        // sys.sysobjvalues SQL record: valclass=1, objid=777, var[1]=ASCII SQL
        let mut ov_fixed = vec![0u8; 5];
        ov_fixed[0] = 1;
        ov_fixed[1..5].copy_from_slice(&777i32.to_le_bytes());
        let sql = b"CREATE VIEW sales.v1 AS SELECT 1 AS x;";
        let ov_raw = make_primary_record(&ov_fixed, 3, &[0], &[b"meta", sql]);
        let ov_page = make_data_page(SYSOBJVALUES_OBJ_ID, 0, 2, &[ov_raw]);
        assert_eq!(
            parse_sysobjvalue_sql(&iter_page_records(&ov_page, 1)[0], &MdfPageMap::new()),
            Some((777, "CREATE VIEW sales.v1 AS SELECT 1 AS x;".to_string()))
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

    #[test]
    fn test_decode_sql_decimal_and_datetime_edge_cases() {
        // Out-of-range 17-byte negative decimal (bit 127 set) must return Null, not panic
        let mut bad_dec = vec![0u8];
        bad_dec.extend_from_slice(&(i128::MIN as u128).to_le_bytes());
        assert_eq!(decode_sql_decimal(&bad_dec, 0), Value::Null);

        // DATETIME 2 ticks (2/300s = 6.667ms) rounds to 7ms, matching SQL Server
        let mut dt_7ms = Vec::new();
        dt_7ms.extend_from_slice(&2u32.to_le_bytes());
        dt_7ms.extend_from_slice(&0i32.to_le_bytes());
        assert_eq!(
            decode_sql_datetime(&dt_7ms),
            Value::DateTime(NaiveDateTime::new(
                NaiveDate::from_ymd_opt(1900, 1, 1).unwrap(),
                NaiveTime::from_hms_milli_opt(0, 0, 0, 7).unwrap()
            ))
        );

        // Corrupt huge day count must return Null instead of panicking in chrono
        let mut bad_dt = Vec::new();
        bad_dt.extend_from_slice(&0u32.to_le_bytes());
        bad_dt.extend_from_slice(&i32::MAX.to_le_bytes());
        assert_eq!(decode_sql_datetime(&bad_dt), Value::Null);
    }

    #[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
    #[test]
    fn test_verify_mdf_page_checksums_accepts_valid_and_rejects_corrupt() {
        use super::super::mdf_checksum::apply_mdf_page_checksum;

        let mut pg0: [u8; MDF_PAGE_SIZE] = make_data_page(99, 0, 0, &[]).try_into().unwrap();
        pg0[1] = 15; // FileHeader so alignment detector scores it
        apply_mdf_page_checksum(&mut pg0);

        let mut pg1: [u8; MDF_PAGE_SIZE] = make_data_page(34, 1, 1, &[]).try_into().unwrap();
        apply_mdf_page_checksum(&mut pg1);

        let zero_pg = [0u8; MDF_PAGE_SIZE];
        let mut stream = Vec::with_capacity(MDF_PAGE_SIZE * 3);
        stream.extend_from_slice(&pg0);
        stream.extend_from_slice(&pg1);
        stream.extend_from_slice(&zero_pg);
        assert!(verify_mdf_page_checksums(&[stream.clone()]).is_ok());

        // Single bit flip inside checksummed page 1 must fail
        let mut bad_checksum = stream.clone();
        bad_checksum[MDF_PAGE_SIZE + 200] ^= 0x01;
        let err = verify_mdf_page_checksums(&[bad_checksum]).unwrap_err();
        assert!(err.contains("checksum mismatch"), "unexpected error: {err}");

        // Single non-zero byte inside unallocated zero page 2 must fail
        let mut bad_zero = stream;
        bad_zero[MDF_PAGE_SIZE * 2 + 500] = 0xFF;
        let err2 = verify_mdf_page_checksums(&[bad_zero]).unwrap_err();
        assert!(err2.contains("Corrupt non-zero MDF page header"), "unexpected error: {err2}");
    }

    #[test]
    fn test_resolve_legacy_text_pointer_small_root_large_root_and_empty() {
        let mut pages = MdfPageMap::new();

        // SMALL_ROOT (frag_type = 0): 2B len + 4B unused + payload + trailing stale slot bytes
        let mut small_body = Vec::new();
        small_body.extend_from_slice(&10u16.to_le_bytes());
        small_body.extend_from_slice(&[0u8; 4]);
        small_body.extend_from_slice(b"short text");
        small_body.extend_from_slice(b"STALE_TRAILING_GARBAGE");

        let mut empty_body = Vec::new();
        empty_body.extend_from_slice(&0u16.to_le_bytes());
        empty_body.extend_from_slice(&[0u8; 4]);
        empty_body.extend_from_slice(b"STALE_EMPTY_GARBAGE");

        // LARGE_ROOT_YUKON (frag_type = 5): 2B max_links + 2B cur_links + 2B level + 4B unused + 2x12B links + trailing garbage
        let mut large_body = Vec::new();
        large_body.extend_from_slice(&5u16.to_le_bytes()); // max_links
        large_body.extend_from_slice(&2u16.to_le_bytes()); // cur_links
        large_body.extend_from_slice(&0u16.to_le_bytes()); // level = 0
        large_body.extend_from_slice(&[0u8; 4]);
        // Link 0 -> (1:401:0)
        large_body.extend_from_slice(&6u32.to_le_bytes());
        large_body.extend_from_slice(&401u32.to_le_bytes());
        large_body.extend_from_slice(&1u16.to_le_bytes());
        large_body.extend_from_slice(&0u16.to_le_bytes());
        // Link 1 -> (1:401:1)
        large_body.extend_from_slice(&12u32.to_le_bytes());
        large_body.extend_from_slice(&401u32.to_le_bytes());
        large_body.extend_from_slice(&1u16.to_le_bytes());
        large_body.extend_from_slice(&1u16.to_le_bytes());
        large_body.extend_from_slice(&[0xAA; 20]); // trailing slot padding must be ignored

        pages.insert(
            (1, 400),
            make_text_mix_page(400, &[(0, &small_body), (0, &empty_body), (5, &large_body)]),
        );
        pages.insert(
            (1, 401),
            make_text_mix_page(401, &[(3, b"Hello,"), (3, b" World")]),
        );

        let make_ptr = |pid: u32, fid: u16, slot: u16| -> [u8; 16] {
            let mut p = [0u8; 16];
            p[8..12].copy_from_slice(&pid.to_le_bytes());
            p[12..14].copy_from_slice(&fid.to_le_bytes());
            p[14..16].copy_from_slice(&slot.to_le_bytes());
            p
        };

        assert_eq!(
            resolve_legacy_text_pointer(&make_ptr(400, 1, 0), &pages).as_deref(),
            Some(b"short text".as_slice())
        );
        assert_eq!(
            resolve_legacy_text_pointer(&make_ptr(400, 1, 1), &pages).as_deref(),
            Some(b"".as_slice())
        );
        assert_eq!(
            resolve_legacy_text_pointer(&make_ptr(400, 1, 2), &pages).as_deref(),
            Some(b"Hello, World".as_slice())
        );
        assert_eq!(resolve_legacy_text_pointer(&[0u8; 12], &pages), None);
    }

    #[test]
    fn test_decode_user_row_rowversion_alignment_cp1252_sql_variant_and_binxml() {
        let cols = vec![
            SysColPar {
                table_id: 100,
                colid: 1,
                xtype: 56, // INT
                length: 4,
                prec: 10,
                scale: 0,
                nullable: false,
                is_identity: false,
                idtval: None,
                name: "Id".into(),
            },
            SysColPar {
                table_id: 100,
                colid: 2,
                xtype: 189, // ROWVERSION (8B fixed)
                length: 8,
                prec: 0,
                scale: 0,
                nullable: false,
                is_identity: false,
                idtval: None,
                name: "Rv".into(),
            },
            SysColPar {
                table_id: 100,
                colid: 3,
                xtype: 56, // INT after ROWVERSION: verifies fixed offset didn't drift
                length: 4,
                prec: 10,
                scale: 0,
                nullable: false,
                is_identity: false,
                idtval: None,
                name: "AfterCol".into(),
            },
            SysColPar {
                table_id: 100,
                colid: 4,
                xtype: 167, // VARCHAR CP1252
                length: 50,
                prec: 0,
                scale: 0,
                nullable: true,
                is_identity: false,
                idtval: None,
                name: "Txt".into(),
            },
            SysColPar {
                table_id: 100,
                colid: 5,
                xtype: 98, // SQL_VARIANT
                length: 8016,
                prec: 0,
                scale: 0,
                nullable: true,
                is_identity: false,
                idtval: None,
                name: "VarCol".into(),
            },
            SysColPar {
                table_id: 100,
                colid: 6,
                xtype: 241, // XML (MS-BINXML)
                length: -1,
                prec: 0,
                scale: 0,
                nullable: true,
                is_identity: false,
                idtval: None,
                name: "Doc".into(),
            },
        ];

        let mut fixed = Vec::new();
        fixed.extend_from_slice(&1i32.to_le_bytes());
        fixed.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0x07, 0xD1]); // rowversion
        fixed.extend_from_slice(&999i32.to_le_bytes()); // AfterCol

        let cp1252_txt = super::super::tsql_export::encode_cp1252("café €100");
        let variant_bytes = super::super::sql_variant_codec::encode_sql_variant(&Value::Int(42)).unwrap();
        let binxml_bytes = super::super::binxml::encode_binxml("<doc k=\"1\">ok</doc>").unwrap();

        let raw = make_primary_record(
            &fixed,
            6,
            &[0],
            &[&cp1252_txt, &variant_bytes, &binxml_bytes],
        );
        let page = make_data_page(100, 0, 1, &[raw]);
        let recs = iter_page_records(&page, 1);
        let row = decode_user_row(&recs[0], &cols, &MdfPageMap::new());
        assert_eq!(row.values[0], Value::Int(1));
        assert_eq!(row.values[1], Value::Binary(vec![0, 0, 0, 0, 0, 0, 0x07, 0xD1]));
        assert_eq!(row.values[2], Value::Int(999));
        assert_eq!(row.values[3], Value::VarChar("café €100".to_string()));
        assert_eq!(row.values[4], Value::SqlVariant(Box::new(Value::Int(42))));
        assert_eq!(row.values[5], Value::NVarChar("<doc k=\"1\">ok</doc>".to_string()));
    }
}

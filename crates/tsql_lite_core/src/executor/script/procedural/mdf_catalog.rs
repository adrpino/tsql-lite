//! Clean-room SQL Server 2022 (`DatabaseVersion = 957`) system catalog injector.
//!
//! Injects user tables and rows into an [`MdfFileImage`] by writing heap data pages,
//! IAM allocation pages, and sorted B-tree leaf records across all 6 required SQL Server
//! system base tables and their secondary indexes (`sys.sysschobjs`, `sys.syscolpars`,
//! `sys.sysidxstats`, `sys.sysrowsets`, `sys.sysallocunits`, `sys.sysrscols`), maintaining
//! full `DBCC CHECKDB` consistency.

use crate::catalog::{ColumnDef, TableDef};
use crate::storage::StoredRow;

use super::mdf::{MDF_HEADER_SIZE, MDF_PAGE_SIZE};
use super::mdf_alloc::{
    pfs_fullness_code, MdfFileImage, EXTENT_BITMAP_OFFSET, PFS_ALLOCATED_UNIFORM,
};
use super::mdf_btree::encode_internal_child_record;
use super::mdf_checksum::apply_mdf_page_checksum;
use super::mdf_encoder::{
    compute_table_column_layouts, encode_primary_record_with_lobs, write_heap_data_pages,
    MdfColumnLayout, MdfLobWriter,
};

const SYS_RSCOLS_OBJ: u32 = 3;
const SYS_ROWSETS_OBJ: u32 = 5;
const SYS_ALLOCUNITS_OBJ: u32 = 7;
const SYS_SCHOBJS_OBJ: u32 = 34;
const SYS_COLPARS_OBJ: u32 = 41;
const SYS_IDXSTATS_OBJ: u32 = 54;
const SYS_OBJVALUES_OBJ: u32 = 60;
const SYS_BINOBJS_OBJ: u32 = 64;
const SYS_SINGLEOBJREFS_OBJ: u32 = 74;

/// State tracker for allocating unique SQL Server `object_id`, `rowset_id`, `alloc_unit_id`,
/// and `schema_id` values strictly above the existing maximums in an [`MdfFileImage`].
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct CatalogIdAllocator {
    pub next_object_id: i32,
    pub next_rowset_seq: u32,
    pub next_alloc_obj_id: u32,
    pub next_schema_id: i32,
}

#[allow(dead_code)]
impl CatalogIdAllocator {
    /// Scan an existing [`MdfFileImage`] to choose collision-free starting IDs strictly above
    /// all existing user/system IDs.
    pub fn from_image(image: &MdfFileImage) -> Self {
        let mut max_obj_id: i32 = 0x3600_0000;
        let mut max_rs_seq: u32 = 0x80;
        let mut max_au_obj: u32 = 0xF0;
        let mut max_schema_id: i32 = 4; // 1=dbo, 2=guest, 3=INFORMATION_SCHEMA, 4=sys

        for pg in &image.pages {
            if pg[0] != 1 || pg[1] != 1 || pg[3] != 0 {
                continue;
            }
            let obj = u32::from_le_bytes([pg[24], pg[25], pg[26], pg[27]]);
            let idx = u16::from_le_bytes([pg[6], pg[7]]);
            let slot_cnt = u16::from_le_bytes([pg[22], pg[23]]) as usize;
            for si in 0..slot_cnt {
                let sp = MDF_PAGE_SIZE - 2 * (si + 1);
                let off = u16::from_le_bytes([pg[sp], pg[sp + 1]]) as usize;
                if off < MDF_HEADER_SIZE || off + 12 > MDF_PAGE_SIZE {
                    continue;
                }
                match (obj, idx) {
                    (SYS_SCHOBJS_OBJ, 1) => {
                        let id = i32::from_le_bytes(pg[off + 4..off + 8].try_into().unwrap());
                        if id > max_obj_id {
                            max_obj_id = id;
                        }
                    }
                    (SYS_ROWSETS_OBJ, 0) => {
                        let rsid = u64::from_le_bytes(pg[off + 4..off + 12].try_into().unwrap());
                        if (rsid >> 48) == 0x0100 {
                            let seq = ((rsid >> 16) & 0xFFFF_FFFF) as u32;
                            if seq > max_rs_seq {
                                max_rs_seq = seq;
                            }
                        }
                    }
                    (SYS_ALLOCUNITS_OBJ, 0) => {
                        let auid = u64::from_le_bytes(pg[off + 4..off + 12].try_into().unwrap());
                        if (auid >> 48) == 0x0100 {
                            let au_obj = ((auid >> 16) & 0xFFFF_FFFF) as u32;
                            if au_obj > max_au_obj {
                                max_au_obj = au_obj;
                            }
                        }
                    }
                    (SYS_BINOBJS_OBJ, 1) if pg[off + 4] == 0x32 => {
                        let sid = i32::from_le_bytes(pg[off + 5..off + 9].try_into().unwrap());
                        if sid > max_schema_id && sid < 16_000 {
                            max_schema_id = sid;
                        }
                    }
                    _ => {}
                }
            }
        }

        Self {
            next_object_id: max_obj_id.saturating_add(16),
            next_rowset_seq: max_rs_seq.saturating_add(1),
            next_alloc_obj_id: max_au_obj.saturating_add(1),
            next_schema_id: max_schema_id.saturating_add(1),
        }
    }

    pub fn alloc_schema_id(&mut self) -> i32 {
        let id = self.next_schema_id;
        self.next_schema_id += 1;
        id
    }

    pub fn alloc_object_id(&mut self) -> i32 {
        let id = self.next_object_id;
        self.next_object_id += 16;
        id
    }

    pub fn alloc_rowset_id(&mut self) -> u64 {
        let seq = self.next_rowset_seq;
        self.next_rowset_seq += 1;
        (1u64 << 56) | ((seq as u64) << 16)
    }

    /// Returns `(alloc_unit_id, m_objId, m_indexId)` where `m_indexId == 256` (`0x0100`).
    pub fn alloc_unit_id(&mut self) -> (u64, u32, u16) {
        let au_obj = self.next_alloc_obj_id;
        self.next_alloc_obj_id += 1;
        let auid = (1u64 << 56) | ((au_obj as u64) << 16);
        (auid, au_obj, 256u16)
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

/// Compute the exact byte length of a SQL Server primary or index record starting at `off`
/// on `page`, excluding any dead/fragmented gap bytes after the record.
fn exact_record_len(page: &[u8; MDF_PAGE_SIZE], off: usize, fallback_end: usize) -> usize {
    let pminlen = u16::from_le_bytes([page[14], page[15]]) as usize;
    let rec = &page[off..fallback_end];
    if rec.is_empty() {
        return 0;
    }
    let status_a = rec[0];
    let rec_type = (status_a >> 1) & 0x07;
    let has_null = (status_a & 0x10) != 0;
    let has_var = (status_a & 0x20) != 0;

    let mut pos = if rec_type == 3 {
        // Index record: fixed portion length is page's pminlen (or 1-byte header + fixed key)
        pminlen.min(rec.len())
    } else if rec.len() >= 4 {
        (u16::from_le_bytes([rec[2], rec[3]]) as usize).min(rec.len())
    } else {
        return rec.len();
    };

    if has_null && pos + 2 <= rec.len() {
        let num_cols = u16::from_le_bytes([rec[pos], rec[pos + 1]]) as usize;
        pos += 2 + num_cols.div_ceil(8);
    }

    if has_var && pos + 2 <= rec.len() {
        let num_var = u16::from_le_bytes([rec[pos], rec[pos + 1]]) as usize;
        let arr_end = pos + 2 + num_var * 2;
        if num_var > 0 && arr_end <= rec.len() {
            let last_off_pos = arr_end - 2;
            let end = (u16::from_le_bytes([rec[last_off_pos], rec[last_off_pos + 1]]) & 0x7FFF) as usize;
            if end >= arr_end && end <= rec.len() {
                return end;
            }
        }
        return arr_end.min(rec.len());
    }

    pos.min(rec.len())
}

/// Extract all `(slot_index, record_bytes)` on a leaf page in slot order.
fn read_page_records(page: &[u8; MDF_PAGE_SIZE]) -> Vec<(usize, Vec<u8>)> {
    let slot_cnt = u16::from_le_bytes([page[22], page[23]]) as usize;
    let free_data = u16::from_le_bytes([page[30], page[31]]) as usize;
    let mut offs = Vec::with_capacity(slot_cnt);
    for i in 0..slot_cnt {
        let sp = MDF_PAGE_SIZE - 2 * (i + 1);
        offs.push(u16::from_le_bytes([page[sp], page[sp + 1]]) as usize);
    }
    let mut sorted_offs = offs.clone();
    sorted_offs.sort_unstable();
    sorted_offs.dedup();

    let mut out = Vec::with_capacity(slot_cnt);
    for (i, off) in offs.into_iter().enumerate() {
        let pos = sorted_offs.binary_search(&off).unwrap();
        let fallback_end = if pos + 1 < sorted_offs.len() {
            sorted_offs[pos + 1]
        } else {
            free_data
        };
        let len = exact_record_len(page, off, fallback_end);
        out.push((i, page[off..off + len].to_vec()));
    }
    out
}

/// Compact all live records on `page` tightly starting at `MDF_HEADER_SIZE`, reclaiming
/// fragmented free space without changing slot order.
fn compact_page_records(page: &mut [u8; MDF_PAGE_SIZE]) {
    let recs = read_page_records(page);
    let slot_cnt = recs.len();
    let body_end = MDF_PAGE_SIZE - slot_cnt * 2;
    page[MDF_HEADER_SIZE..body_end].fill(0);

    let mut cursor = MDF_HEADER_SIZE;
    for (i, (_, rec)) in recs.iter().enumerate() {
        let off = cursor as u16;
        page[cursor..cursor + rec.len()].copy_from_slice(rec);
        let sp = MDF_PAGE_SIZE - 2 * (i + 1);
        page[sp..sp + 2].copy_from_slice(&off.to_le_bytes());
        cursor += rec.len();
    }
    let free_cnt = (MDF_PAGE_SIZE - cursor - slot_cnt * 2) as u16;
    page[28..30].copy_from_slice(&free_cnt.to_le_bytes());
    page[30..32].copy_from_slice(&(cursor as u16).to_le_bytes());
}

/// Insert `new_rec` into `page` at `insert_slot` (shifting subsequent slots by +1),
/// compacting fragmented free space if needed, and updating header + checksum.
fn insert_record_at_slot(
    page: &mut [u8; MDF_PAGE_SIZE],
    insert_slot: usize,
    new_rec: &[u8],
) -> Result<(), String> {
    let slot_cnt = u16::from_le_bytes([page[22], page[23]]) as usize;
    let mut free_data = u16::from_le_bytes([page[30], page[31]]) as usize;
    let slot_array_start = MDF_PAGE_SIZE - slot_cnt * 2;
    let needed = new_rec.len() + 2;

    if free_data + needed > slot_array_start {
        compact_page_records(page);
        free_data = u16::from_le_bytes([page[30], page[31]]) as usize;
    }

    let free_cnt = u16::from_le_bytes([page[28], page[29]]) as usize;
    if free_data + needed > slot_array_start {
        return Err(format!(
            "Page {} has insufficient space even after compaction (free_data={}, slot_array_start={}, need={})",
            u32::from_le_bytes([page[32], page[33], page[34], page[35]]),
            free_data,
            slot_array_start,
            needed
        ));
    }

    // Write new record at free_data
    let new_off = free_data as u16;
    page[free_data..free_data + new_rec.len()].copy_from_slice(new_rec);
    let new_free_data = (free_data + new_rec.len()) as u16;

    // Rebuild slot array with new_off inserted at insert_slot
    let mut slots = Vec::with_capacity(slot_cnt + 1);
    for i in 0..slot_cnt {
        let sp = MDF_PAGE_SIZE - 2 * (i + 1);
        slots.push(u16::from_le_bytes([page[sp], page[sp + 1]]));
    }
    slots.insert(insert_slot.min(slots.len()), new_off);

    for (i, &off) in slots.iter().enumerate() {
        let sp = MDF_PAGE_SIZE - 2 * (i + 1);
        page[sp..sp + 2].copy_from_slice(&off.to_le_bytes());
    }

    let new_slot_cnt = slots.len() as u16;
    let new_free_cnt = free_cnt.saturating_sub(needed) as u16;
    page[22..24].copy_from_slice(&new_slot_cnt.to_le_bytes());
    page[28..30].copy_from_slice(&new_free_cnt.to_le_bytes());
    page[30..32].copy_from_slice(&new_free_data.to_le_bytes());
    apply_mdf_page_checksum(page);
    Ok(())
}

/// Find the leaf page chain (in linked-list order via `m_prevPage`/`m_nextPage`) for `(obj_id, idx_id, page_type)`.
fn find_leaf_chain(image: &MdfFileImage, obj_id: u32, idx_id: u16, page_type: u8) -> Vec<usize> {
    let mut matching: Vec<(usize, u32, u32)> = Vec::new();
    for (pid, pg) in image.pages.iter().enumerate() {
        if pg[0] == 1 && pg[1] == page_type && pg[3] == 0 {
            let o = u32::from_le_bytes([pg[24], pg[25], pg[26], pg[27]]);
            let i = u16::from_le_bytes([pg[6], pg[7]]);
            if o == obj_id && i == idx_id {
                let prev = u32::from_le_bytes([pg[8], pg[9], pg[10], pg[11]]);
                let next = u32::from_le_bytes([pg[16], pg[17], pg[18], pg[19]]);
                matching.push((pid, prev, next));
            }
        }
    }
    if matching.is_empty() {
        return Vec::new();
    }
    // Start at head (prev == 0) and follow next pointers
    let mut chain = Vec::with_capacity(matching.len());
    let mut cur = matching.iter().find(|&&(_, p, _)| p == 0).map(|&(id, _, _)| id);
    let mut guard = 0usize;
    while let Some(pid) = cur {
        chain.push(pid);
        guard += 1;
        if guard > matching.len() + 1 {
            break;
        }
        let next = matching
            .iter()
            .find(|&&(id, _, _)| id == pid)
            .map(|&(_, _, n)| n)
            .unwrap_or(0);
        cur = if next != 0 && matching.iter().any(|&(id, _, _)| id == next as usize) {
            Some(next as usize)
        } else {
            None
        };
    }
    chain
}

/// Insert `new_rec` into the appropriate leaf page of `(obj_id, idx_id, page_type)` using
/// a key extractor `key_fn` that returns an `Ord` key for any leaf record on that index.
fn insert_into_btree_leaf<K, F>(
    image: &mut MdfFileImage,
    obj_id: u32,
    idx_id: u16,
    page_type: u8,
    new_rec: &[u8],
    key_fn: F,
) -> Result<(), String>
where
    K: Ord,
    F: Fn(&[u8]) -> K,
{
    let chain = find_leaf_chain(image, obj_id, idx_id, page_type);
    if chain.is_empty() {
        return Err(format!(
            "No leaf pages found for system index obj={obj_id} idx={idx_id} type={page_type}"
        ));
    }
    let new_key = key_fn(new_rec);

    // Choose the last leaf page whose first record's key <= new_key (or first page if smaller than all).
    let mut target_pid = chain[0];
    for &pid in &chain {
        let recs = read_page_records(&image.pages[pid]);
        if let Some((_, first_rec)) = recs.first() {
            if key_fn(first_rec) <= new_key {
                target_pid = pid;
            } else {
                break;
            }
        }
    }

    let recs = read_page_records(&image.pages[target_pid]);
    let insert_slot = recs
        .iter()
        .position(|(_, r)| key_fn(r) > new_key)
        .unwrap_or(recs.len());

    if insert_record_at_slot(&mut image.pages[target_pid], insert_slot, new_rec).is_ok() {
        return Ok(());
    }

    split_btree_leaf_and_insert(
        image,
        obj_id,
        idx_id,
        page_type,
        target_pid,
        insert_slot,
        new_rec,
    )
}

/// Build the SQL Server internal B-tree root separator record for a system catalog index.
fn build_system_root_record(
    obj_id: u32,
    idx_id: u16,
    is_first: bool,
    leaf_rec: &[u8],
    child_pid: u32,
) -> Result<(Vec<u8>, u8, u16), String> {
    let fixed = |key_off: usize, key_len: usize, level: u8| -> (Vec<u8>, u8, u16) {
        let key = if is_first {
            vec![0u8; key_len]
        } else {
            leaf_rec[key_off..key_off + key_len].to_vec()
        };
        (
            encode_internal_child_record(&key, child_pid),
            level,
            (1 + key_len + 6) as u16,
        )
    };

    match (obj_id, idx_id) {
        (SYS_RSCOLS_OBJ, _) => {
            let mut key = [0u8; 12];
            if !is_first {
                key[0..8].copy_from_slice(&leaf_rec[4..12]);
                key[8..12].copy_from_slice(&leaf_rec[16..20]);
            }
            Ok((encode_internal_child_record(&key, child_pid), 1, 19))
        }
        (SYS_ROWSETS_OBJ, _) => Ok(fixed(4, 8, 1)),
        (SYS_ALLOCUNITS_OBJ, 0) => Ok(fixed(4, 8, 1)),
        (SYS_ALLOCUNITS_OBJ, 2) => Ok(fixed(1, 17, 1)),
        (SYS_SCHOBJS_OBJ, 1) => Ok(fixed(4, 4, 0)),
        (SYS_COLPARS_OBJ, 1) => Ok(fixed(4, 10, 0)),
        (SYS_COLPARS_OBJ, 2) => {
            let name_end = (u16::from_le_bytes([leaf_rec[16], leaf_rec[17]]) & 0x7FFF) as usize;
            let name = &leaf_rec[18..name_end];
            let mut out = Vec::with_capacity(20 + name.len());
            out.push(0x36);
            out.extend_from_slice(&leaf_rec[1..7]); // id (4B) + number (2B)
            out.extend_from_slice(&child_pid.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&[0x03, 0x00, 0x00, 0x01, 0x00]);
            let end = (out.len() + 2 + name.len()) as u16;
            out.extend_from_slice(&end.to_le_bytes());
            out.extend_from_slice(name);
            Ok((out, 1, 13))
        }
        (SYS_IDXSTATS_OBJ, 1) => Ok(fixed(4, 8, 0)),
        (SYS_OBJVALUES_OBJ, 1) => Ok(fixed(4, 13, 1)),
        (SYS_BINOBJS_OBJ, 1) => Ok(fixed(4, 5, 1)),
        (SYS_SINGLEOBJREFS_OBJ, 1) => Ok(fixed(4, 9, 1)),
        (SYS_SINGLEOBJREFS_OBJ, 2) => Ok(fixed(1, 13, 1)),
        _ => Err(format!(
            "B-tree leaf split not supported for system index obj={obj_id} idx={idx_id}"
        )),
    }
}

/// Allocate a free uniform page belonging to `(obj_id, idx_id)`'s IAM page (reusing an
/// unused page in an already-owned extent if possible, otherwise allocating a new extent
/// and registering it in the IAM page). Returns `(new_pid, added_reserved_pages)`.
fn alloc_page_in_index_iam(
    image: &mut MdfFileImage,
    obj_id: u32,
    idx_id: u16,
) -> Result<(u32, i64), String> {
    let iam_pid = image
        .pages
        .iter()
        .enumerate()
        .find_map(|(pid, pg)| {
            if pg[0] == 1 && pg[1] == 10 {
                let o = u32::from_le_bytes([pg[24], pg[25], pg[26], pg[27]]);
                let i = u16::from_le_bytes([pg[6], pg[7]]);
                if o == obj_id && i == idx_id {
                    return Some(pid);
                }
            }
            None
        })
        .ok_or_else(|| format!("No IAM page found for system index obj={obj_id} idx={idx_id}"))?;

    // First look for an unused zero page inside an extent already owned by this IAM
    let max_ext = image.pages.len() / 8;
    for ext in 2..max_ext {
        let byte_off = EXTENT_BITMAP_OFFSET + ext / 8;
        let bit = ext % 8;
        if (image.pages[iam_pid][byte_off] & (1u8 << bit)) != 0 {
            for (p, pg) in image
                .pages
                .iter()
                .enumerate()
                .take((ext + 1) * 8)
                .skip(ext * 8)
            {
                if pg[0] == 0 {
                    return Ok((p as u32, 0));
                }
            }
        }
    }

    // Otherwise allocate a brand-new uniform extent and register it in this IAM
    let new_ext = image.alloc_uniform_extent()?;
    let byte_off = EXTENT_BITMAP_OFFSET + (new_ext as usize) / 8;
    let bit = (new_ext as usize) % 8;
    image.pages[iam_pid][byte_off] |= 1u8 << bit;
    apply_mdf_page_checksum(&mut image.pages[iam_pid]);
    Ok((new_ext * 8, 8))
}

/// Update `pgroot` (optional) and `pcused`/`pcdata`/`pcreserved` for `(obj_id, idx_id)` in `sys.sysallocunits`.
fn update_sysallocunit_stats(
    image: &mut MdfFileImage,
    obj_id: u32,
    idx_id: u16,
    new_root_pid: Option<u32>,
    delta_used: i64,
    delta_data: i64,
    delta_reserved: i64,
) {
    let target_auid: u64 = ((idx_id as u64) << 48) | ((obj_id as u64) << 16);
    let au_leaves = find_leaf_chain(image, SYS_ALLOCUNITS_OBJ, 0, 1);
    for pid in au_leaves {
        let pg = &mut image.pages[pid];
        let slot_cnt = u16::from_le_bytes([pg[22], pg[23]]) as usize;
        let mut modified = false;
        for s in 0..slot_cnt {
            let sp = MDF_PAGE_SIZE - 2 * (s + 1);
            let off = u16::from_le_bytes([pg[sp], pg[sp + 1]]) as usize;
            if off + 69 > MDF_PAGE_SIZE {
                continue;
            }
            let auid = u64::from_le_bytes(pg[off + 4..off + 12].try_into().unwrap());
            if auid == target_auid {
                if let Some(rp) = new_root_pid {
                    pg[off + 33..off + 37].copy_from_slice(&rp.to_le_bytes());
                    pg[off + 37..off + 39].copy_from_slice(&1u16.to_le_bytes());
                }
                let pcused = i64::from_le_bytes(pg[off + 45..off + 53].try_into().unwrap())
                    + delta_used;
                let pcdata = i64::from_le_bytes(pg[off + 53..off + 61].try_into().unwrap())
                    + delta_data;
                let pcres = i64::from_le_bytes(pg[off + 61..off + 69].try_into().unwrap())
                    + delta_reserved;
                pg[off + 45..off + 53].copy_from_slice(&pcused.to_le_bytes());
                pg[off + 53..off + 61].copy_from_slice(&pcdata.to_le_bytes());
                pg[off + 61..off + 69].copy_from_slice(&pcres.to_le_bytes());
                modified = true;
                break;
            }
        }
        if modified {
            apply_mdf_page_checksum(pg);
            break;
        }
    }
}

/// Rewrite a leaf page in-place with `records`, preserving header metadata while updating
/// `prev_page`/`next_page`, slot array, `free_cnt`, `free_data`, checksum, and PFS fullness.
fn rewrite_leaf_page(
    image: &mut MdfFileImage,
    pid: usize,
    template_hdr: &[u8; MDF_HEADER_SIZE],
    prev: (u32, u16),
    next: (u32, u16),
    records: &[Vec<u8>],
) {
    let mut pg = [0u8; MDF_PAGE_SIZE];
    pg[..MDF_HEADER_SIZE].copy_from_slice(template_hdr);
    pg[8..12].copy_from_slice(&prev.0.to_le_bytes());
    pg[12..14].copy_from_slice(&prev.1.to_le_bytes());
    pg[16..20].copy_from_slice(&next.0.to_le_bytes());
    pg[20..22].copy_from_slice(&next.1.to_le_bytes());
    pg[32..36].copy_from_slice(&(pid as u32).to_le_bytes());
    pg[36..38].copy_from_slice(&1u16.to_le_bytes());

    let mut cur = MDF_HEADER_SIZE;
    for (i, rec) in records.iter().enumerate() {
        pg[cur..cur + rec.len()].copy_from_slice(rec);
        let sp = MDF_PAGE_SIZE - 2 * (i + 1);
        pg[sp..sp + 2].copy_from_slice(&(cur as u16).to_le_bytes());
        cur += rec.len();
    }
    let slot_bytes = records.len() * 2;
    let free_cnt = (MDF_PAGE_SIZE - cur - slot_bytes) as u16;
    pg[22..24].copy_from_slice(&(records.len() as u16).to_le_bytes());
    pg[28..30].copy_from_slice(&free_cnt.to_le_bytes());
    pg[30..32].copy_from_slice(&(cur as u16).to_le_bytes());
    apply_mdf_page_checksum(&mut pg);
    image.pages[pid] = pg;
    let used = (cur - MDF_HEADER_SIZE) + slot_bytes;
    image.set_pfs_byte(pid, PFS_ALLOCATED_UNIFORM | pfs_fullness_code(used));
}

/// Split a full B-tree leaf page `left_pid` into `(left_pid, right_pid)`, insert `new_rec`,
/// update sibling links + root separator + IAM + `sys.sysallocunits`.
fn split_btree_leaf_and_insert(
    image: &mut MdfFileImage,
    obj_id: u32,
    idx_id: u16,
    page_type: u8,
    left_pid: usize,
    insert_slot: usize,
    new_rec: &[u8],
) -> Result<(), String> {
    let template_hdr: [u8; MDF_HEADER_SIZE] = image.pages[left_pid][..MDF_HEADER_SIZE]
        .try_into()
        .unwrap();
    let old_prev_pid = u32::from_le_bytes(template_hdr[8..12].try_into().unwrap());
    let old_prev_fid = u16::from_le_bytes(template_hdr[12..14].try_into().unwrap());
    let old_next_pid = u32::from_le_bytes(template_hdr[16..20].try_into().unwrap());
    let old_next_fid = u16::from_le_bytes(template_hdr[20..22].try_into().unwrap());

    let mut all_recs: Vec<Vec<u8>> = read_page_records(&image.pages[left_pid])
        .into_iter()
        .map(|(_, r)| r)
        .collect();
    all_recs.insert(insert_slot.min(all_recs.len()), new_rec.to_vec());
    let mid = all_recs.len() / 2;
    let right_recs = all_recs.split_off(mid);
    let left_recs = all_recs;

    let (right_pid, mut delta_res) = alloc_page_in_index_iam(image, obj_id, idx_id)?;
    let mut delta_used: i64 = 1;
    let delta_data: i64 = if page_type == 1 { 1 } else { 0 };

    // Rewrite left & right leaf pages + fix old_next.prev_page_id
    rewrite_leaf_page(
        image,
        left_pid,
        &template_hdr,
        (old_prev_pid, old_prev_fid),
        (right_pid, 1),
        &left_recs,
    );
    rewrite_leaf_page(
        image,
        right_pid as usize,
        &template_hdr,
        (left_pid as u32, 1),
        (old_next_pid, old_next_fid),
        &right_recs,
    );
    if old_next_pid != 0 {
        let np = &mut image.pages[old_next_pid as usize];
        np[8..12].copy_from_slice(&right_pid.to_le_bytes());
        np[12..14].copy_from_slice(&1u16.to_le_bytes());
        apply_mdf_page_checksum(np);
    }

    // Locate existing index root page (if multi-leaf) or promote a new root page
    let existing_root = image.pages.iter().enumerate().find_map(|(pid, pg)| {
        if pg[0] == 1 && pg[1] == 2 {
            let o = u32::from_le_bytes([pg[24], pg[25], pg[26], pg[27]]);
            let i = u16::from_le_bytes([pg[6], pg[7]]);
            if o == obj_id && i == idx_id && (page_type == 1 || pg[3] >= 1) {
                return Some(pid);
            }
        }
        None
    });

    let (sep_rec, root_level, root_pminlen) =
        build_system_root_record(obj_id, idx_id, false, &right_recs[0], right_pid)?;

    let mut promoted_root: Option<u32> = None;
    if let Some(root_pid) = existing_root {
        let root_recs = read_page_records(&image.pages[root_pid]);
        // Find slot whose child_pid (bytes at [pminlen-6..pminlen-2] or end-6..end-2) == left_pid
        let pminlen = u16::from_le_bytes([
            image.pages[root_pid][14],
            image.pages[root_pid][15],
        ]) as usize;
        let child_off = pminlen.saturating_sub(6);
        let after_left = root_recs
            .iter()
            .position(|(_, r)| {
                r.len() >= child_off + 4
                    && u32::from_le_bytes(r[child_off..child_off + 4].try_into().unwrap())
                        == left_pid as u32
            })
            .map(|pos| pos + 1)
            .unwrap_or(root_recs.len());
        insert_record_at_slot(&mut image.pages[root_pid], after_left, &sep_rec)?;
    } else {
        // Single leaf just split into 2 leaves: allocate a brand-new level-1 root page
        let (root_pid, add_res) = alloc_page_in_index_iam(image, obj_id, idx_id)?;
        delta_res += add_res;
        delta_used += 1;
        let (first_rec, _, _) =
            build_system_root_record(obj_id, idx_id, true, &left_recs[0], left_pid as u32)?;
        let mut root_hdr = template_hdr;
        root_hdr[1] = 2; // INDEX_PAGE
        root_hdr[3] = root_level;
        root_hdr[14..16].copy_from_slice(&root_pminlen.to_le_bytes());
        rewrite_leaf_page(
            image,
            root_pid as usize,
            &root_hdr,
            (0, 0),
            (0, 0),
            &[first_rec, sep_rec],
        );
        promoted_root = Some(root_pid);
    }

    update_sysallocunit_stats(
        image,
        obj_id,
        idx_id,
        promoted_root,
        delta_used,
        delta_data,
        delta_res,
    );
    Ok(())
}

/// Extract UTF-16LE varcol[0] string from a non-clustered index record (`0x26`/`0x36`).
fn extract_nc_varcol0_lower(rec: &[u8], var_count_off: usize) -> String {
    if rec.len() < var_count_off + 4 {
        return String::new();
    }
    let end = (u16::from_le_bytes([rec[var_count_off + 2], rec[var_count_off + 3]]) & 0x7FFF) as usize;
    let start = var_count_off + 4;
    if end > start && end <= rec.len() {
        decode_utf16le(&rec[start..end]).to_ascii_lowercase()
    } else {
        String::new()
    }
}

/// Encode `sys.sysschobjs` clustered row (`obj=34, idx=1`) for a user table (`type = "U "`).
fn encode_sysschobj_table(obj_id: i32, nsid: i32, max_col_id: u32, name: &str) -> Vec<u8> {
    let name_u16 = encode_utf16le(name);
    let fixed_len = 48usize; // fixed_end = 0x30
    let mut rec = vec![0u8; fixed_len];
    rec[0] = 0x30; // primary record + null bitmap + var cols
    rec[1] = 0x00;
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4..8].copy_from_slice(&obj_id.to_le_bytes());
    rec[8..12].copy_from_slice(&nsid.to_le_bytes());
    rec[12] = 0; // nsclass = 0
    rec[13..17].copy_from_slice(&0x000E_0000u32.to_le_bytes()); // status (uses_ansi_nulls=1)
    rec[17..19].copy_from_slice(b"U "); // obj type (at fixed_data[13..15] == rec[17..19])
    rec[19..23].copy_from_slice(&0i32.to_le_bytes()); // pid = 0
    rec[23] = 1; // pclass = 1
    rec[24..28].copy_from_slice(&max_col_id.to_le_bytes()); // intprop = max_column_id_used
    // created / modified (2026-04-16 00:00:00 as SQL DATETIME ticks + days)
    let days: i32 = 46_126; // 2026-04-16 - 1900-01-01
    rec[28..32].copy_from_slice(&0u32.to_le_bytes());
    rec[32..36].copy_from_slice(&days.to_le_bytes());
    rec[36..40].copy_from_slice(&0u32.to_le_bytes());
    rec[40..44].copy_from_slice(&days.to_le_bytes());
    rec[44..48].copy_from_slice(&0u32.to_le_bytes()); // status2

    // Null bitmap: 12 cols -> 2 bytes of 0
    rec.extend_from_slice(&12u16.to_le_bytes());
    rec.extend_from_slice(&[0u8, 0u8]);
    // 1 var col (name)
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + name_u16.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&name_u16);
    rec
}

fn encode_sysschobj_nc1(nsid: i32, obj_id: i32, name: &str) -> Vec<u8> {
    let name_u16 = encode_utf16le(name);
    let mut rec = Vec::with_capacity(14 + name_u16.len());
    rec.push(0x26); // index record + var cols
    rec.push(0x00); // nsclass = 0
    rec.extend_from_slice(&nsid.to_le_bytes());
    rec.extend_from_slice(&obj_id.to_le_bytes());
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + name_u16.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&name_u16);
    rec
}

fn encode_sysschobj_nc2(nsid: i32, obj_id: i32, name: &str) -> Vec<u8> {
    let name_u16 = encode_utf16le(name);
    let mut rec = Vec::with_capacity(14 + name_u16.len());
    rec.push(0x26);
    rec.extend_from_slice(&nsid.to_le_bytes());
    rec.push(0x00); // nsclass = 0
    rec.extend_from_slice(&obj_id.to_le_bytes());
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + name_u16.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&name_u16);
    rec
}

fn encode_sysschobj_nc3(obj_id: i32) -> Vec<u8> {
    let mut rec = Vec::with_capacity(10);
    rec.push(0x06); // fixed-only index record
    rec.extend_from_slice(&0i32.to_le_bytes()); // pid = 0
    rec.push(0x01); // pclass = 1
    rec.extend_from_slice(&obj_id.to_le_bytes());
    rec
}

fn encode_syscolpar(obj_id: i32, name: &str, nullable: bool, is_identity: bool, lay: &MdfColumnLayout) -> Vec<u8> {
    let name_u16 = encode_utf16le(name);
    let fixed_len = 45usize; // fixed_end = 0x2D
    let mut rec = vec![0u8; fixed_len];
    rec[0] = 0x30;
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4..8].copy_from_slice(&obj_id.to_le_bytes());
    rec[8..10].copy_from_slice(&0i16.to_le_bytes()); // number = 0
    rec[10..14].copy_from_slice(&lay.colid.to_le_bytes());
    rec[14] = lay.xtype;
    rec[15..19].copy_from_slice(&(lay.xtype as u32).to_le_bytes()); // utype
    rec[19..21].copy_from_slice(&lay.length.to_le_bytes());
    rec[21] = lay.prec;
    rec[22] = lay.scale;
    rec[23..27].copy_from_slice(&lay.collation_id.to_le_bytes());
    let mut status: u32 = 0;
    if !nullable {
        status |= 0x01;
    }
    if lay.is_var {
        status |= 0x02; // ANSI_PADDING
    }
    if is_identity {
        status |= 0x04;
    }
    rec[27..31].copy_from_slice(&status.to_le_bytes());
    rec[31..33].copy_from_slice(&lay.max_in_row.to_le_bytes());
    // xmlns(33..37), dflt(37..41), chk(41..45) = 0

    // Null bitmap: 16 cols -> 2 bytes; bit 15 (0x8000) = idtval is NULL
    rec.extend_from_slice(&16u16.to_le_bytes());
    rec.extend_from_slice(&[0x00, 0x80]);
    // 1 var col (name)
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + name_u16.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&name_u16);
    rec
}

fn encode_syscolpar_nc(obj_id: i32, colid: i32, name: &str) -> Vec<u8> {
    let name_u16 = encode_utf16le(name);
    let mut rec = Vec::with_capacity(18 + name_u16.len());
    rec.push(0x36); // index record + null bitmap + var cols
    rec.extend_from_slice(&obj_id.to_le_bytes());
    rec.extend_from_slice(&0i16.to_le_bytes()); // number = 0
    rec.extend_from_slice(&colid.to_le_bytes());
    rec.extend_from_slice(&4u16.to_le_bytes()); // 4 cols in index key
    rec.push(0x00); // null bitmap (no nulls)
    rec.extend_from_slice(&1u16.to_le_bytes()); // 1 var col (name)
    let end = (rec.len() + 2 + name_u16.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&name_u16);
    rec
}

fn encode_sysidxstat_heap(obj_id: i32, rowset_id: u64) -> Vec<u8> {
    let fixed_len = 39usize; // fixed_end = 0x27
    let mut rec = vec![0u8; fixed_len];
    rec[0] = 0x10; // primary record + null bitmap (name is NULL for heap)
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4..8].copy_from_slice(&obj_id.to_le_bytes());
    rec[8..12].copy_from_slice(&0i32.to_le_bytes()); // indid = 0 (HEAP)
    rec[12..16].copy_from_slice(&0x0008_0001u32.to_le_bytes()); // status
    // intprop, fillfact, type=0, tinyprop=0, dataspace=1
    rec[22..26].copy_from_slice(&0u32.to_le_bytes());
    rec[31..39].copy_from_slice(&rowset_id.to_le_bytes());
    // Wait: check exact RefB bytes of sysidxstats slot 37 (len=43):
    // 10002700 [obj_id:4] [0:4] [01 00 08 00] [0:15] [rowset_id:8] [0b 00 04 00]
    rec[12..16].copy_from_slice(&[0x01, 0x00, 0x08, 0x00]);
    rec[31..39].copy_from_slice(&rowset_id.to_le_bytes());
    // Null bitmap: 11 cols, bit 2 (name) = 1 -> 0x04, 0x00
    rec.extend_from_slice(&11u16.to_le_bytes());
    rec.extend_from_slice(&[0x04, 0x00]);
    rec
}

fn encode_sysidxstat_nc_heap(obj_id: i32) -> Vec<u8> {
    let mut rec = Vec::with_capacity(12);
    rec.push(0x16); // index record + null bitmap
    rec.extend_from_slice(&obj_id.to_le_bytes());
    rec.extend_from_slice(&0i32.to_le_bytes()); // indid = 0
    rec.extend_from_slice(&3u16.to_le_bytes());
    rec.push(0x01); // bit 0 (name) = NULL
    rec
}

fn encode_sysrowset_heap(
    rowset_id: u64,
    obj_id: i32,
    row_count: i64,
    max_nullbit: u16,
    max_leaf: u32,
    min_leaf: u16,
) -> Vec<u8> {
    let fixed_len = 57usize; // fixed_end = 0x39
    let mut rec = vec![0u8; fixed_len];
    rec[0] = 0x10;
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4..12].copy_from_slice(&rowset_id.to_le_bytes());
    rec[12] = 1; // ownertype = 1
    rec[13..17].copy_from_slice(&obj_id.to_le_bytes());
    rec[17..21].copy_from_slice(&0i32.to_le_bytes()); // idminor = 0 (HEAP)
    rec[21..25].copy_from_slice(&1i32.to_le_bytes()); // numpart = 1
    rec[25..29].copy_from_slice(&0x3004_0202u32.to_le_bytes()); // status
    rec[29..31].copy_from_slice(&0u16.to_le_bytes()); // fgidfs
    rec[31..39].copy_from_slice(&row_count.to_le_bytes()); // rcrows
    rec[39] = 0; // cmprlevel
    rec[40] = 0; // fillfact
    rec[41..43].copy_from_slice(&max_nullbit.to_le_bytes());
    rec[43..47].copy_from_slice(&max_leaf.to_le_bytes());
    rec[47..49].copy_from_slice(&0u16.to_le_bytes()); // maxint
    rec[49..51].copy_from_slice(&min_leaf.to_le_bytes());
    rec[51..53].copy_from_slice(&0u16.to_le_bytes()); // minint
    rec[53..57].copy_from_slice(&1u32.to_le_bytes()); // lockres

    // Null bitmap: 18 cols -> 3 bytes; bit 15 & 16 set (0x00, 0x80, 0x01)
    rec.extend_from_slice(&18u16.to_le_bytes());
    rec.extend_from_slice(&[0x00, 0x80, 0x01]);
    rec
}

#[allow(clippy::too_many_arguments)]
fn encode_sysallocunit(
    auid: u64,
    au_type: u8,
    owner_rowset_id: u64,
    first_pid: u32,
    root_pid: u32,
    first_iam_pid: u32,
    pcused: i64,
    pcdata: i64,
    pcreserved: i64,
) -> Vec<u8> {
    let fixed_len = 69usize; // fixed_end = 0x45
    let mut rec = vec![0u8; fixed_len];
    rec[0] = 0x10;
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4..12].copy_from_slice(&auid.to_le_bytes());
    rec[12] = au_type; // 1 = IN_ROW_DATA, 2 = LOB_DATA
    rec[13..21].copy_from_slice(&owner_rowset_id.to_le_bytes());
    rec[21..25].copy_from_slice(&0u32.to_le_bytes()); // status
    rec[25..27].copy_from_slice(&1u16.to_le_bytes()); // fgid = 1 (PRIMARY)
    // pgfirst (6B: 4B page_id + 2B file_id)
    if first_pid != 0 {
        rec[27..31].copy_from_slice(&first_pid.to_le_bytes());
        rec[31..33].copy_from_slice(&1u16.to_le_bytes());
    }
    // pgroot (6B: 0 for heap, first_lob_pid for LOB_DATA)
    if root_pid != 0 {
        rec[33..37].copy_from_slice(&root_pid.to_le_bytes());
        rec[37..39].copy_from_slice(&1u16.to_le_bytes());
    }
    // pgfirstiam (6B: 4B page_id + 2B file_id)
    if first_iam_pid != 0 {
        rec[39..43].copy_from_slice(&first_iam_pid.to_le_bytes());
        rec[43..45].copy_from_slice(&1u16.to_le_bytes());
    }
    rec[45..53].copy_from_slice(&pcused.to_le_bytes());
    rec[53..61].copy_from_slice(&pcdata.to_le_bytes());
    rec[61..69].copy_from_slice(&pcreserved.to_le_bytes());

    // Null bitmap: 11 cols -> 2 bytes of 0
    rec.extend_from_slice(&11u16.to_le_bytes());
    rec.extend_from_slice(&[0x00, 0x00]);
    rec
}

fn encode_sysallocunit_nc(owner_rowset_id: u64, au_type: u8, auid: u64) -> Vec<u8> {
    let mut rec = Vec::with_capacity(21);
    rec.push(0x16);
    rec.extend_from_slice(&owner_rowset_id.to_le_bytes());
    rec.push(au_type);
    rec.extend_from_slice(&auid.to_le_bytes());
    rec.extend_from_slice(&3u16.to_le_bytes());
    rec.push(0x00);
    rec
}

fn encode_sysbinobj_schema(schema_id: i32, name: &str) -> Vec<u8> {
    let name_u16 = encode_utf16le(name);
    let fixed_len = 35usize; // fixed_end = 0x23
    let mut rec = vec![0u8; fixed_len];
    rec[0] = 0x30;
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4] = 0x32; // class = schema
    rec[5..9].copy_from_slice(&schema_id.to_le_bytes());
    // created / modified at 19..27 and 27..35
    let days: i32 = 46_126;
    rec[23..27].copy_from_slice(&days.to_le_bytes());
    rec[31..35].copy_from_slice(&days.to_le_bytes());
    // Null bitmap: 8 cols -> 1 byte (0)
    rec.extend_from_slice(&8u16.to_le_bytes());
    rec.push(0x00);
    // 1 var col (name)
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + name_u16.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&name_u16);
    rec
}

fn encode_sysbinobj_nc(schema_id: i32, name: &str) -> Vec<u8> {
    let name_u16 = encode_utf16le(name);
    let mut rec = Vec::with_capacity(12 + name_u16.len());
    rec.push(0x26);
    rec.push(0x32); // class = schema
    rec.extend_from_slice(&schema_id.to_le_bytes());
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + name_u16.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&name_u16);
    rec
}

fn encode_syssingleobjref(class: u8, depid: i32, indepid: i32) -> Vec<u8> {
    let fixed_len = 25usize; // fixed_end = 0x19
    let mut rec = vec![0u8; fixed_len];
    rec[0] = 0x10;
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4] = class;
    rec[5..9].copy_from_slice(&depid.to_le_bytes());
    // depsubid (9..13) = 0
    rec[13..17].copy_from_slice(&indepid.to_le_bytes());
    // indepsubid (17..21) = 0, status (21..25) = 0
    rec.extend_from_slice(&6u16.to_le_bytes());
    rec.push(0x00);
    rec
}

fn encode_syssingleobjref_nc(class: u8, depid: i32, indepid: i32) -> Vec<u8> {
    let mut rec = Vec::with_capacity(18);
    rec.push(0x06);
    rec.extend_from_slice(&indepid.to_le_bytes());
    rec.push(class);
    rec.extend_from_slice(&0i32.to_le_bytes()); // indepsubid
    rec.extend_from_slice(&depid.to_le_bytes());
    rec.extend_from_slice(&0i32.to_le_bytes()); // depsubid
    rec
}

fn encode_sysschobj_module(obj_id: i32, nsid: i32, obj_type: &[u8; 2], name: &str) -> Vec<u8> {
    let name_u16 = encode_utf16le(name);
    let fixed_len = 48usize; // fixed_end = 0x30
    let mut rec = vec![0u8; fixed_len];
    rec[0] = 0x30;
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4..8].copy_from_slice(&obj_id.to_le_bytes());
    rec[8..12].copy_from_slice(&nsid.to_le_bytes());
    rec[12] = 0; // nsclass = 0
    rec[13..17].copy_from_slice(&0x0004_0000u32.to_le_bytes()); // status for view/proc
    rec[17..19].copy_from_slice(obj_type);
    rec[19..23].copy_from_slice(&0i32.to_le_bytes()); // pid = 0
    rec[23] = 1; // pclass = 1
    rec[24..28].copy_from_slice(&0u32.to_le_bytes()); // intprop = 0
    let days: i32 = 46_126;
    rec[32..36].copy_from_slice(&days.to_le_bytes());
    rec[40..44].copy_from_slice(&days.to_le_bytes());
    rec.extend_from_slice(&12u16.to_le_bytes());
    rec.extend_from_slice(&[0u8, 0u8]);
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + name_u16.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&name_u16);
    rec
}

fn encode_sysobjvalue_sql(obj_id: i32, subobjid: i32, definition_sql: &str) -> Vec<u8> {
    let fixed_len = 17usize; // fixed_end = 0x11
    let mut rec = vec![0u8; fixed_len];
    rec[0] = 0x30;
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4] = 1; // valclass = 1 (SQL module text)
    rec[5..9].copy_from_slice(&obj_id.to_le_bytes());
    rec[9..13].copy_from_slice(&subobjid.to_le_bytes());
    rec[13..17].copy_from_slice(&0i32.to_le_bytes()); // valnum = 0

    // Null bitmap: 6 cols -> 1 byte (0)
    rec.extend_from_slice(&6u16.to_le_bytes());
    rec.push(0x00);

    // 2 var cols: var[0] = 6B metadata header (38 01 02 00 00 00), var[1] = SQL text bytes
    let meta = [0x38u8, 0x01, 0x02, 0x00, 0x00, 0x00];
    let sql_bytes: Vec<u8> = if definition_sql.is_ascii() {
        definition_sql.as_bytes().to_vec()
    } else {
        encode_utf16le(definition_sql)
    };
    rec.extend_from_slice(&2u16.to_le_bytes());
    let arr_end = rec.len() + 4;
    let end0 = (arr_end + meta.len()) as u16;
    let end1 = (arr_end + meta.len() + sql_bytes.len()) as u16;
    rec.extend_from_slice(&end0.to_le_bytes());
    rec.extend_from_slice(&end1.to_le_bytes());
    rec.extend_from_slice(&meta);
    rec.extend_from_slice(&sql_bytes);
    rec
}

/// Inject a custom schema owned by `dbo` (`principal_id = 1`) into `sys.sysbinobjs` and
/// `sys.syssingleobjrefs`. Returns the newly allocated `schema_id` (`nsid`).
#[allow(dead_code)]
pub fn inject_custom_schema(
    image: &mut MdfFileImage,
    ids: &mut CatalogIdAllocator,
    schema_name: &str,
) -> Result<i32, String> {
    let schema_id = ids.alloc_schema_id();

    let bin_rec = encode_sysbinobj_schema(schema_id, schema_name);
    insert_into_btree_leaf(image, SYS_BINOBJS_OBJ, 1, 1, &bin_rec, |r| {
        (r[4], i32::from_le_bytes(r[5..9].try_into().unwrap()))
    })?;

    let bin_nc = encode_sysbinobj_nc(schema_id, schema_name);
    insert_into_btree_leaf(image, SYS_BINOBJS_OBJ, 2, 2, &bin_nc, |r| {
        let cls = r[1];
        let id = i32::from_le_bytes(r[2..6].try_into().unwrap());
        let name = extract_nc_varcol0_lower(r, 6);
        (name, cls, id)
    })?;

    let ref_rec = encode_syssingleobjref(0x32, schema_id, 1);
    insert_into_btree_leaf(image, SYS_SINGLEOBJREFS_OBJ, 1, 1, &ref_rec, |r| {
        let cls = r[4];
        let depid = i32::from_le_bytes(r[5..9].try_into().unwrap());
        let depsub = i32::from_le_bytes(r[9..13].try_into().unwrap());
        (depid, cls, depsub)
    })?;

    let ref_nc = encode_syssingleobjref_nc(0x32, schema_id, 1);
    insert_into_btree_leaf(image, SYS_SINGLEOBJREFS_OBJ, 2, 2, &ref_nc, |r| {
        let indep = i32::from_le_bytes(r[1..5].try_into().unwrap());
        let cls = r[5];
        let indepsub = i32::from_le_bytes(r[6..10].try_into().unwrap());
        let dep = i32::from_le_bytes(r[10..14].try_into().unwrap());
        let depsub = i32::from_le_bytes(r[14..18].try_into().unwrap());
        (indep, cls, indepsub, dep, depsub)
    })?;

    Ok(schema_id)
}

/// Inject a user `VIEW` or `PROCEDURE` into `sys.sysschobjs`, `sys.sysobjvalues`,
/// and (for views) `sys.syscolpars`.
#[allow(dead_code)]
pub fn inject_module(
    image: &mut MdfFileImage,
    ids: &mut CatalogIdAllocator,
    nsid: i32,
    is_view: bool,
    name: &str,
    definition_sql: &str,
    view_columns: &[ColumnDef],
) -> Result<i32, String> {
    let obj_type = if is_view { b"V " } else { b"P " };
    inject_module_with_type(image, ids, nsid, obj_type, name, definition_sql, view_columns)
}

/// Inject a user module (`V `, `P `, `FN`, `IF`, `TF`) into `sys.sysschobjs`, `sys.sysobjvalues`,
/// and (for views) `sys.syscolpars`.
#[allow(dead_code)]
pub fn inject_module_with_type(
    image: &mut MdfFileImage,
    ids: &mut CatalogIdAllocator,
    nsid: i32,
    obj_type: &[u8; 2],
    name: &str,
    definition_sql: &str,
    view_columns: &[ColumnDef],
) -> Result<i32, String> {
    let is_view = obj_type == b"V ";
    let obj_id = ids.alloc_object_id();

    let sch_rec = encode_sysschobj_module(obj_id, nsid, obj_type, name);
    insert_into_btree_leaf(image, SYS_SCHOBJS_OBJ, 1, 1, &sch_rec, |r| {
        i32::from_le_bytes(r[4..8].try_into().unwrap())
    })?;

    let nc1 = encode_sysschobj_nc1(nsid, obj_id, name);
    insert_into_btree_leaf(image, SYS_SCHOBJS_OBJ, 2, 2, &nc1, |r| {
        let nsclass = r[1];
        let n = i32::from_le_bytes(r[2..6].try_into().unwrap());
        let nm = extract_nc_varcol0_lower(r, 10);
        (nsclass, n, nm)
    })?;

    let nc2 = encode_sysschobj_nc2(nsid, obj_id, name);
    insert_into_btree_leaf(image, SYS_SCHOBJS_OBJ, 3, 2, &nc2, |r| {
        let n = i32::from_le_bytes(r[1..5].try_into().unwrap());
        let nsclass = r[5];
        let id = i32::from_le_bytes(r[6..10].try_into().unwrap());
        let nm = extract_nc_varcol0_lower(r, 10);
        (nm, n, nsclass, id)
    })?;

    let nc3 = encode_sysschobj_nc3(obj_id);
    insert_into_btree_leaf(image, SYS_SCHOBJS_OBJ, 4, 2, &nc3, |r| {
        let pid = i32::from_le_bytes(r[1..5].try_into().unwrap());
        let pclass = r[5];
        let id = i32::from_le_bytes(r[6..10].try_into().unwrap());
        (pid, pclass, id)
    })?;

    let subobjid = if is_view { 0 } else { 1 };
    let ov_rec = encode_sysobjvalue_sql(obj_id, subobjid, definition_sql);
    insert_into_btree_leaf(image, SYS_OBJVALUES_OBJ, 1, 1, &ov_rec, |r| {
        let vc = r[4];
        let oid = i32::from_le_bytes(r[5..9].try_into().unwrap());
        let sub = i32::from_le_bytes(r[9..13].try_into().unwrap());
        let vnum = i32::from_le_bytes(r[13..17].try_into().unwrap());
        (vc, oid, sub, vnum)
    })?;

    if is_view && !view_columns.is_empty() {
        let (layouts, _) = compute_table_column_layouts(view_columns);
        for (col, lay) in view_columns.iter().zip(&layouts) {
            let cp = encode_syscolpar(obj_id, &col.name, col.nullable, false, lay);
            insert_into_btree_leaf(image, SYS_COLPARS_OBJ, 1, 1, &cp, |r| {
                let tid = i32::from_le_bytes(r[4..8].try_into().unwrap());
                let num = i16::from_le_bytes(r[8..10].try_into().unwrap());
                let cid = i32::from_le_bytes(r[10..14].try_into().unwrap());
                (tid, num, cid)
            })?;

            let cp_nc = encode_syscolpar_nc(obj_id, lay.colid, &col.name);
            insert_into_btree_leaf(image, SYS_COLPARS_OBJ, 2, 2, &cp_nc, |r| {
                let tid = i32::from_le_bytes(r[1..5].try_into().unwrap());
                let num = i16::from_le_bytes(r[5..7].try_into().unwrap());
                let nm = extract_nc_varcol0_lower(r, 14);
                (tid, num, nm)
            })?;
        }
    }

    Ok(obj_id)
}

fn encode_sysrscol(rowset_id: u64, lay: &MdfColumnLayout, nullable: bool, nullbit_1based: u32) -> Vec<u8> {
    let fixed_len = 58usize; // fixed_end = 0x3A
    let mut rec = vec![0u8; fixed_len];
    rec[0] = 0x10;
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4..12].copy_from_slice(&rowset_id.to_le_bytes());
    rec[12..16].copy_from_slice(&(lay.colid as u32).to_le_bytes()); // rscolid
    rec[16..20].copy_from_slice(&(lay.colid as u32).to_le_bytes()); // hbcolid
    // rcmodified (20..28) = 0
    rec[28..32].copy_from_slice(&lay.rscols_ti.to_le_bytes());
    rec[32..36].copy_from_slice(&lay.collation_id.to_le_bytes());
    // ordkey (36..38) = 0 for heap
    let maxinrow = if lay.is_max { 8000u16 } else { 0u16 };
    rec[38..40].copy_from_slice(&maxinrow.to_le_bytes());
    let status: u32 = if nullable { 0x00 } else { 0x80 };
    rec[40..44].copy_from_slice(&status.to_le_bytes());
    // offset (44..48): lower 16 bits = leaf_offset as i16, upper 16 bits = 0
    let leaf_u16 = lay.leaf_offset as u16;
    rec[44..48].copy_from_slice(&(leaf_u16 as u32).to_le_bytes());
    rec[48..52].copy_from_slice(&nullbit_1based.to_le_bytes());
    rec[52..54].copy_from_slice(&lay.bit_pos.to_le_bytes());
    // 54..58 = 0

    // Null bitmap: 14 cols -> 2 bytes: 0x00, 0x10 (olguid is NULL)
    rec.extend_from_slice(&14u16.to_le_bytes());
    rec.extend_from_slice(&[0x00, 0x10]);
    rec
}

/// Inject a user table (stored as a heap) in schema `dbo` (`nsid = 1`).
#[allow(dead_code)]
pub fn inject_user_heap_table(
    image: &mut MdfFileImage,
    ids: &mut CatalogIdAllocator,
    table: &TableDef,
    rows: &[StoredRow],
) -> Result<i32, String> {
    inject_user_heap_table_in_schema(image, ids, 1, table, rows)
}

/// Inject a user table (stored as a heap, with automatic `LOB_DATA` `TEXT_MIX` support
/// for `MAX` columns) and its active rows into schema `nsid` of `image`.
#[allow(dead_code)]
pub fn inject_user_heap_table_in_schema(
    image: &mut MdfFileImage,
    ids: &mut CatalogIdAllocator,
    nsid: i32,
    table: &TableDef,
    rows: &[StoredRow],
) -> Result<i32, String> {
    let active_rows: Vec<&StoredRow> = rows.iter().filter(|r| !r.deleted).collect();
    let (layouts, fixed_end) = compute_table_column_layouts(&table.columns);
    let has_max_cols = layouts.iter().any(|l| l.is_max);

    let obj_id = ids.alloc_object_id();
    let rowset_id = ids.alloc_rowset_id();
    let (auid, au_obj_id, au_index_id) = ids.alloc_unit_id();
    let lob_au = if has_max_cols {
        Some(ids.alloc_unit_id())
    } else {
        None
    };

    // 1. Encode all user rows (spilling large MAX values to TEXT_MIX LOB pages if present)
    let mut lob_writer = lob_au.map(|(_, lob_obj, lob_idx)| MdfLobWriter::new(lob_obj, lob_idx));
    let mut encoded_rows = Vec::with_capacity(active_rows.len());
    let mut max_rec_len = fixed_end as usize + 2 + table.columns.len().div_ceil(8);
    for r in &active_rows {
        let rec = if let Some(ref mut lw) = lob_writer {
            encode_primary_record_with_lobs(&layouts, fixed_end, &r.values, Some((image, lw)))?
        } else {
            encode_primary_record_with_lobs(&layouts, fixed_end, &r.values, None)?
        };
        if rec.len() > max_rec_len {
            max_rec_len = rec.len();
        }
        encoded_rows.push(rec);
    }

    let (iam_pid, _is_mixed) = image.alloc_iam_page_slot()?;
    let (extents, data_pids) =
        write_heap_data_pages(image, au_obj_id, au_index_id, fixed_end, &encoded_rows)?;
    image.write_iam_page(iam_pid, au_obj_id, au_index_id, &extents)?;

    let first_data_pid = data_pids[0];
    let pcdata = data_pids.len() as i64;
    let pcused = pcdata + 1; // data pages + 1 IAM page
    let pcreserved = (extents.len() as i64) * 8 + 1; // uniform extents + 1 IAM page

    // 2. Insert into sys.sysschobjs (clustered + 3 non-clustered indexes)
    let sch_rec = encode_sysschobj_table(obj_id, nsid, table.columns.len() as u32, &table.name);
    insert_into_btree_leaf(image, SYS_SCHOBJS_OBJ, 1, 1, &sch_rec, |r| {
        i32::from_le_bytes(r[4..8].try_into().unwrap())
    })?;

    let nc1 = encode_sysschobj_nc1(nsid, obj_id, &table.name);
    insert_into_btree_leaf(image, SYS_SCHOBJS_OBJ, 2, 2, &nc1, |r| {
        let nsclass = r[1];
        let n = i32::from_le_bytes(r[2..6].try_into().unwrap());
        let name = extract_nc_varcol0_lower(r, 10);
        (nsclass, n, name)
    })?;

    let nc2 = encode_sysschobj_nc2(nsid, obj_id, &table.name);
    insert_into_btree_leaf(image, SYS_SCHOBJS_OBJ, 3, 2, &nc2, |r| {
        let n = i32::from_le_bytes(r[1..5].try_into().unwrap());
        let nsclass = r[5];
        let id = i32::from_le_bytes(r[6..10].try_into().unwrap());
        let name = extract_nc_varcol0_lower(r, 10);
        (name, n, nsclass, id)
    })?;

    let nc3 = encode_sysschobj_nc3(obj_id);
    insert_into_btree_leaf(image, SYS_SCHOBJS_OBJ, 4, 2, &nc3, |r| {
        let pid = i32::from_le_bytes(r[1..5].try_into().unwrap());
        let pclass = r[5];
        let id = i32::from_le_bytes(r[6..10].try_into().unwrap());
        (pid, pclass, id)
    })?;

    // 3. Insert columns into sys.syscolpars (clustered + non-clustered) and sys.sysrscols
    for (i, (col, lay)) in table.columns.iter().zip(&layouts).enumerate() {
        let cp = encode_syscolpar(obj_id, &col.name, col.nullable, col.identity.is_some(), lay);
        insert_into_btree_leaf(image, SYS_COLPARS_OBJ, 1, 1, &cp, |r| {
            let tid = i32::from_le_bytes(r[4..8].try_into().unwrap());
            let num = i16::from_le_bytes(r[8..10].try_into().unwrap());
            let cid = i32::from_le_bytes(r[10..14].try_into().unwrap());
            (tid, num, cid)
        })?;

        let cp_nc = encode_syscolpar_nc(obj_id, lay.colid, &col.name);
        insert_into_btree_leaf(image, SYS_COLPARS_OBJ, 2, 2, &cp_nc, |r| {
            let tid = i32::from_le_bytes(r[1..5].try_into().unwrap());
            let num = i16::from_le_bytes(r[5..7].try_into().unwrap());
            let name = extract_nc_varcol0_lower(r, 14);
            (tid, num, name)
        })?;

        let rsc = encode_sysrscol(rowset_id, lay, col.nullable, (i + 1) as u32);
        insert_into_btree_leaf(image, SYS_RSCOLS_OBJ, 0, 1, &rsc, |r| {
            let rs = i64::from_le_bytes(r[4..12].try_into().unwrap());
            let hbcolid = i32::from_le_bytes(r[16..20].try_into().unwrap());
            (rs, hbcolid)
        })?;
    }

    // 4. Insert into sys.sysidxstats (clustered + non-clustered)
    let is_rec = encode_sysidxstat_heap(obj_id, rowset_id);
    insert_into_btree_leaf(image, SYS_IDXSTATS_OBJ, 1, 1, &is_rec, |r| {
        let tid = i32::from_le_bytes(r[4..8].try_into().unwrap());
        let iid = i32::from_le_bytes(r[8..12].try_into().unwrap());
        (tid, iid)
    })?;

    let is_nc = encode_sysidxstat_nc_heap(obj_id);
    insert_into_btree_leaf(image, SYS_IDXSTATS_OBJ, 2, 2, &is_nc, |r| {
        let tid = i32::from_le_bytes(r[1..5].try_into().unwrap());
        let iid = i32::from_le_bytes(r[5..9].try_into().unwrap());
        let is_null_name = (r[0] & 0x20) == 0;
        let name = if is_null_name {
            None
        } else {
            Some(extract_nc_varcol0_lower(r, 12))
        };
        (name, tid, iid)
    })?;

    // 5. Insert into sys.sysrowsets (clustered)
    let rs_rec = encode_sysrowset_heap(
        rowset_id,
        obj_id,
        active_rows.len() as i64,
        table.columns.len() as u16,
        max_rec_len as u32,
        fixed_end,
    );
    insert_into_btree_leaf(image, SYS_ROWSETS_OBJ, 0, 1, &rs_rec, |r| {
        i64::from_le_bytes(r[4..12].try_into().unwrap())
    })?;

    // 6. Insert IN_ROW_DATA into sys.sysallocunits (clustered + non-clustered)
    let au_rec = encode_sysallocunit(
        auid,
        1,
        rowset_id,
        first_data_pid,
        0,
        iam_pid,
        pcused,
        pcdata,
        pcreserved,
    );
    insert_into_btree_leaf(image, SYS_ALLOCUNITS_OBJ, 0, 1, &au_rec, |r| {
        u64::from_le_bytes(r[4..12].try_into().unwrap())
    })?;

    let au_nc = encode_sysallocunit_nc(rowset_id, 1, auid);
    insert_into_btree_leaf(image, SYS_ALLOCUNITS_OBJ, 2, 2, &au_nc, |r| {
        let owner = i64::from_le_bytes(r[1..9].try_into().unwrap());
        let typ = r[9];
        let a = u64::from_le_bytes(r[10..18].try_into().unwrap());
        (owner, typ, a)
    })?;

    // 7. Insert LOB_DATA (type = 2) into sys.sysallocunits if table has MAX columns
    if let (Some((lob_auid, lob_obj, lob_idx)), Some(lw)) = (lob_au, lob_writer) {
        let (lob_first, lob_iam, lob_used, lob_res) = if !lw.page_ids.is_empty() {
            let (liam, _) = image.alloc_iam_page_slot()?;
            image.write_iam_page(liam, lob_obj, lob_idx, &lw.extents)?;
            (
                lw.page_ids[0],
                liam,
                (lw.page_ids.len() + 1) as i64,
                (lw.extents.len() as i64) * 8 + 1,
            )
        } else {
            (0, 0, 0, 0)
        };
        let lob_rec = encode_sysallocunit(
            lob_auid,
            2,
            rowset_id,
            lob_first,
            lob_first,
            lob_iam,
            lob_used,
            0,
            lob_res,
        );
        insert_into_btree_leaf(image, SYS_ALLOCUNITS_OBJ, 0, 1, &lob_rec, |r| {
            u64::from_le_bytes(r[4..12].try_into().unwrap())
        })?;
        let lob_nc = encode_sysallocunit_nc(rowset_id, 2, lob_auid);
        insert_into_btree_leaf(image, SYS_ALLOCUNITS_OBJ, 2, 2, &lob_nc, |r| {
            let owner = i64::from_le_bytes(r[1..9].try_into().unwrap());
            let typ = r[9];
            let a = u64::from_le_bytes(r[10..18].try_into().unwrap());
            (owner, typ, a)
        })?;
    }

    Ok(obj_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::ColumnDef;
    use crate::executor::script::procedural::mtf::parse_mtf_backup;
    use crate::executor::script::procedural::mtf_writer::{
        build_mtf_backup, MtfBackupSpec, MtfFileEntry, MtfVlfEntry, SqlLsn,
    };
    use crate::types::{DataType, Value};
    use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
    use uuid::Uuid;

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
    #[ignore = "Milestone 2 live SQL Server verification helper (set BAK_SPIKE_DIR)"]
    fn m2_inject_table_into_ref_a_and_write_bak() {
        let dir = std::env::var("BAK_SPIKE_DIR").expect("BAK_SPIKE_DIR env var");
        let ref_bytes = std::fs::read(format!("{dir}/ref_a_empty.bak")).expect("read ref_a");
        let parsed = parse_mtf_backup(&ref_bytes);
        assert!(parsed.valid);
        let set = &parsed.sets[0];

        // Build mutable MDF image from RefA's merged pages
        let mut pages_bytes = set.mqda_streams[0][2..].to_vec();
        let overlay = &set.mqda_streams[2][2..];
        pages_bytes[..overlay.len()].copy_from_slice(overlay);
        let mut image = MdfFileImage::from_contiguous_bytes(&pages_bytes, 1024).expect("image");
        let mut ids = CatalogIdAllocator::from_image(&image);

        // Inject a multi-column, multi-row user table!
        let tbl = TableDef {
            id: 1,
            schema_id: 1,
            schema_name: "dbo".to_string(),
            name: "HelloBak".to_string(),
            columns: vec![
                col(1, "Id", DataType::Int, false),
                col(2, "Flag", DataType::Bit, true),
                col(3, "Name", DataType::NVarChar { max_len: 50 }, true),
                col(4, "Amount", DataType::Decimal { precision: 18, scale: 4 }, true),
            ],
            check_constraints: vec![],
            foreign_keys: vec![],
            unique_constraints: vec![],
        };
        let rows = vec![
            StoredRow {
                deleted: false,
                values: vec![
                    Value::Int(1),
                    Value::Bit(true),
                    Value::NVarChar("Alice".into()),
                    Value::Decimal(123_4567, 4),
                ],
            },
            StoredRow {
                deleted: false,
                values: vec![
                    Value::Int(2),
                    Value::Bit(false),
                    Value::NVarChar("Bob café 🚀".into()),
                    Value::Decimal(-98_7654, 4),
                ],
            },
            StoredRow {
                deleted: false,
                values: vec![Value::Int(3), Value::Null, Value::Null, Value::Null],
            },
        ];

        inject_user_heap_table(&mut image, &mut ids, &tbl, &rows).expect("inject table");

        // Extract RefA's LSNs, GUIDs, and MQTL log payload to wrap with mtf_writer
        let mqci_pos = ref_bytes.windows(4).rposition(|w| w == b"SCIN").unwrap();
        let scin = &ref_bytes[mqci_pos..];
        let read_lsn = |off: usize| SqlLsn {
            vlf: u32::from_le_bytes(scin[off..off + 4].try_into().unwrap()),
            blk: u32::from_le_bytes(scin[off + 4..off + 8].try_into().unwrap()),
            slot: u16::from_le_bytes(scin[off + 8..off + 10].try_into().unwrap()),
        };
        let binding_id = Uuid::from_bytes_le(scin[0x7C..0x8C].try_into().unwrap());
        let recovery_fork_id = Uuid::from_bytes_le(scin[0x9C..0xAC].try_into().unwrap());
        let mut sfin_guids = Vec::new();
        let mut o = 0usize;
        while o + 8 <= scin.len() {
            let tag = &scin[o..o + 4];
            let l = u32::from_le_bytes(scin[o + 4..o + 8].try_into().unwrap()) as usize;
            if tag == b"SFIN" {
                sfin_guids.push(Uuid::from_bytes_le(scin[o + 0xBA..o + 0xCA].try_into().unwrap()));
            }
            if tag != b"SCIN" && tag != b"SFGI" && tag != b"SFIN" {
                break;
            }
            o += l;
        }
        let mqtl_hdr_pos = ref_bytes.windows(4).position(|w| w == b"MQTL").unwrap();
        let mqtl_len = u64::from_le_bytes(ref_bytes[mqtl_hdr_pos + 8..mqtl_hdr_pos + 16].try_into().unwrap()) as usize;
        let log_payload = ref_bytes[mqtl_hdr_pos + 22 + 2..mqtl_hdr_pos + 22 + mqtl_len].to_vec();
        let mstl_pos = ref_bytes.windows(4).position(|w| w == b"MSTL").unwrap();
        let active_start = u64::from_le_bytes(ref_bytes[mstl_pos + 0x3C..mstl_pos + 0x44].try_into().unwrap());
        let active_end = u64::from_le_bytes(ref_bytes[mstl_pos + 0x44..mstl_pos + 0x4C].try_into().unwrap());
        let vlf_seq = u32::from_le_bytes(ref_bytes[mstl_pos + 0x5C..mstl_pos + 0x60].try_into().unwrap());

        let now = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap(),
            NaiveTime::from_hms_opt(19, 45, 0).unwrap(),
        );
        let spec = MtfBackupSpec {
            database_name: "M2Injected".to_string(),
            server_name: "TSQLLITE".to_string(),
            user_name: "sa".to_string(),
            backup_name: None,
            backup_description: None,
            is_differential: false,
            media_family_id: 0xDEAD_BEEF,
            media_set_guid: Uuid::new_v4(),
            backup_set_guid: Uuid::new_v4(),
            binding_id,
            recovery_fork_id,
            creation_date: now,
            backup_start_date: now,
            backup_finish_date: now,
            first_lsn: read_lsn(32),
            last_lsn: read_lsn(42),
            checkpoint_lsn: read_lsn(52),
            database_backup_lsn: SqlLsn::ZERO,
            files: vec![
                MtfFileEntry {
                    file_id: 1,
                    is_log: false,
                    filegroup_id: 1,
                    logical_name: "RefA".to_string(),
                    physical_name: "/var/opt/mssql/data/RefA.mdf".to_string(),
                    size_bytes: 8 * 1024 * 1024,
                    max_size_bytes: 0x0000_1FFF_FFFF_E000,
                    file_guid: sfin_guids[0],
                    backed_up_bytes: 0x20000,
                },
                MtfFileEntry {
                    file_id: 2,
                    is_log: true,
                    filegroup_id: 0,
                    logical_name: "RefA_log".to_string(),
                    physical_name: "/var/opt/mssql/data/RefA_log.ldf".to_string(),
                    size_bytes: 8 * 1024 * 1024,
                    max_size_bytes: 0x0000_0200_0000_0000,
                    file_guid: sfin_guids[1],
                    backed_up_bytes: active_end - active_start,
                },
            ],
            mdf_pages_bytes: image.to_contiguous_bytes(),
            vlfs: vec![
                MtfVlfEntry {
                    file_id: 2,
                    vlf_seq,
                    vlf_size: 0x001F_0000,
                    vlf_offset: 0x2000,
                    active_start_offset: active_start,
                    active_end_offset: active_end,
                    status: 0x0040_0002,
                    log_payload: Some(log_payload),
                },
                MtfVlfEntry {
                    file_id: 2,
                    vlf_seq: 0,
                    vlf_size: 0x001F_0000,
                    vlf_offset: 0x1F_2000,
                    active_start_offset: 0,
                    active_end_offset: 0,
                    status: 0x0000_0002,
                    log_payload: None,
                },
                MtfVlfEntry {
                    file_id: 2,
                    vlf_seq: 0,
                    vlf_size: 0x001F_0000,
                    vlf_offset: 0x3E_2000,
                    active_start_offset: 0,
                    active_end_offset: 0,
                    status: 0x0000_0002,
                    log_payload: None,
                },
                MtfVlfEntry {
                    file_id: 2,
                    vlf_seq: 0,
                    vlf_size: 0x0022_E000,
                    vlf_offset: 0x5D_2000,
                    active_start_offset: 0,
                    active_end_offset: 0,
                    status: 0x0000_0002,
                    log_payload: None,
                },
            ],
            raw_mqci_override: None,
            raw_mstl_override: None,
        };

        let out = build_mtf_backup(&spec);
        std::fs::write(format!("{dir}/m2_injected.bak"), &out).expect("write m2_injected.bak");
    }

    #[test]
    #[ignore = "Milestone 2b live SQL Server verification helper (set BAK_SPIKE_DIR)"]
    fn m2b_full_features_into_ref_a() {
        let dir = std::env::var("BAK_SPIKE_DIR").expect("BAK_SPIKE_DIR env var");
        let ref_bytes = std::fs::read(format!("{dir}/ref_a_empty.bak")).expect("read ref_a");
        let parsed = parse_mtf_backup(&ref_bytes);
        assert!(parsed.valid);
        let set = &parsed.sets[0];

        let mut pages_bytes = set.mqda_streams[0][2..].to_vec();
        let overlay = &set.mqda_streams[2][2..];
        pages_bytes[..overlay.len()].copy_from_slice(overlay);
        let mut image = MdfFileImage::from_contiguous_bytes(&pages_bytes, 1024).expect("image");
        let mut ids = CatalogIdAllocator::from_image(&image);

        // 1. Custom schema `app`
        let app_nsid = inject_custom_schema(&mut image, &mut ids, "app").expect("schema app");

        // 2. Table 1: dbo.AllTypes with all scalars, 10 BITs, DATETIMEOFFSET, and 3 >10KB MAX LOBs
        let all_types_tbl = TableDef {
            id: 1,
            schema_id: 1,
            schema_name: "dbo".to_string(),
            name: "AllTypes".to_string(),
            columns: vec![
                col(1, "Id", DataType::Int, false),
                col(2, "T", DataType::TinyInt, true),
                col(3, "S", DataType::SmallInt, true),
                col(4, "B", DataType::BigInt, true),
                col(5, "B0", DataType::Bit, true),
                col(6, "B1", DataType::Bit, true),
                col(7, "B2", DataType::Bit, true),
                col(8, "B3", DataType::Bit, true),
                col(9, "B4", DataType::Bit, true),
                col(10, "B5", DataType::Bit, true),
                col(11, "B6", DataType::Bit, true),
                col(12, "B7", DataType::Bit, true),
                col(13, "B8", DataType::Bit, true),
                col(14, "B9", DataType::Bit, true),
                col(15, "Flt", DataType::Float, true),
                col(16, "DecHi", DataType::Decimal { precision: 38, scale: 10 }, true),
                col(17, "Mon", DataType::Money, true),
                col(18, "SMon", DataType::SmallMoney, true),
                col(19, "Dt", DataType::Date, true),
                col(20, "Tm", DataType::Time, true),
                col(21, "SmDt", DataType::SmallDateTime, true),
                col(22, "Dtm", DataType::DateTime, true),
                col(23, "Dtm2", DataType::DateTime2, true),
                col(24, "Dto", DataType::DateTimeOffset, true),
                col(25, "Guid", DataType::UniqueIdentifier, true),
                col(26, "Ch", DataType::Char { len: 6 }, true),
                col(27, "Nch", DataType::NChar { len: 5 }, true),
                col(28, "BinFix", DataType::Binary { len: 4 }, true),
                col(29, "VarBin", DataType::VarBinary { max_len: 16 }, true),
                col(30, "VchMax", DataType::VarChar { max_len: u16::MAX }, true),
                col(31, "NvchMax", DataType::NVarChar { max_len: u16::MAX }, true),
                col(32, "VarBinMax", DataType::VarBinary { max_len: u16::MAX }, true),
            ],
            check_constraints: vec![],
            foreign_keys: vec![],
            unique_constraints: vec![],
        };

        let d = NaiveDate::from_ymd_opt(2026, 4, 16).unwrap();
        let t = NaiveTime::from_hms_nano_opt(14, 35, 22, 123_456_700).unwrap();
        let t_min = NaiveTime::from_hms_opt(14, 35, 0).unwrap();
        let t_ms = NaiveTime::from_hms_milli_opt(14, 35, 22, 123).unwrap();
        let u = Uuid::parse_str("6F9619FF-8B86-D011-B42D-00C04FC964FF").unwrap();
        let big_vch = "A".repeat(10_500);
        let big_nvch = "Ж".repeat(10_500);
        let big_bin: Vec<u8> = (0..10_500).map(|i| (i % 251) as u8).collect();

        let all_types_rows = vec![
            StoredRow {
                deleted: false,
                values: vec![
                    Value::Int(1),
                    Value::TinyInt(255),
                    Value::SmallInt(-32768),
                    Value::BigInt(i64::MIN),
                    Value::Bit(true),
                    Value::Bit(false),
                    Value::Bit(true),
                    Value::Bit(false),
                    Value::Bit(true),
                    Value::Bit(false),
                    Value::Bit(true),
                    Value::Bit(false),
                    Value::Bit(true),
                    Value::Bit(true),
                    Value::Float(std::f64::consts::PI.to_bits()),
                    Value::Decimal(-123_456_789_012_345_678_901_234_567_890, 10),
                    Value::Money(98_765_432_101_234),
                    Value::SmallMoney(-2_147_483_648),
                    Value::Date(d),
                    Value::Time(t),
                    Value::SmallDateTime(NaiveDateTime::new(d, t_min)),
                    Value::DateTime(NaiveDateTime::new(d, t_ms)),
                    Value::DateTime2(NaiveDateTime::new(d, t)),
                    Value::DateTimeOffset("2026-04-16 14:35:22.1234567 +02:00".into()),
                    Value::UniqueIdentifier(u),
                    Value::Char("AB".into()),
                    Value::NChar("Hi".into()),
                    Value::Binary(vec![0xDE, 0xAD, 0xBE, 0xEF]),
                    Value::VarBinary(vec![1, 2, 3, 4, 5]),
                    Value::VarChar(big_vch),
                    Value::NVarChar(big_nvch),
                    Value::VarBinary(big_bin),
                ],
            },
            StoredRow {
                deleted: false,
                values: {
                    let mut v = vec![Value::Null; 32];
                    v[0] = Value::Int(2);
                    v
                },
            },
        ];
        inject_user_heap_table_in_schema(&mut image, &mut ids, 1, &all_types_tbl, &all_types_rows)
            .expect("inject AllTypes");

        // 3. Table 2: app.Users inside custom schema `app`
        let users_cols = vec![
            col(1, "Id", DataType::Int, false),
            col(2, "Name", DataType::NVarChar { max_len: 50 }, false),
        ];
        let users_tbl = TableDef {
            id: 2,
            schema_id: app_nsid as u32,
            schema_name: "app".to_string(),
            name: "Users".to_string(),
            columns: users_cols.clone(),
            check_constraints: vec![],
            foreign_keys: vec![],
            unique_constraints: vec![],
        };
        let users_rows = vec![
            StoredRow {
                deleted: false,
                values: vec![Value::Int(10), Value::NVarChar("Alice".into())],
            },
            StoredRow {
                deleted: false,
                values: vec![Value::Int(20), Value::NVarChar("Bob".into())],
            },
        ];
        inject_user_heap_table_in_schema(&mut image, &mut ids, app_nsid, &users_tbl, &users_rows)
            .expect("inject app.Users");

        // 4. View app.vUsers + Procedure app.uspUsers
        inject_module(
            &mut image,
            &mut ids,
            app_nsid,
            true,
            "vUsers",
            "CREATE VIEW app.vUsers AS SELECT Id, Name FROM app.Users;",
            &users_cols,
        )
        .expect("inject view");
        inject_module(
            &mut image,
            &mut ids,
            app_nsid,
            false,
            "uspUsers",
            "CREATE PROCEDURE app.uspUsers AS BEGIN SELECT Id, Name FROM app.Users ORDER BY Id; END;",
            &[],
        )
        .expect("inject proc");

        // Wrap with pure Rust mtf_writer
        let mqci_pos = ref_bytes.windows(4).rposition(|w| w == b"SCIN").unwrap();
        let scin = &ref_bytes[mqci_pos..];
        let read_lsn = |off: usize| SqlLsn {
            vlf: u32::from_le_bytes(scin[off..off + 4].try_into().unwrap()),
            blk: u32::from_le_bytes(scin[off + 4..off + 8].try_into().unwrap()),
            slot: u16::from_le_bytes(scin[off + 8..off + 10].try_into().unwrap()),
        };
        let binding_id = Uuid::from_bytes_le(scin[0x7C..0x8C].try_into().unwrap());
        let recovery_fork_id = Uuid::from_bytes_le(scin[0x9C..0xAC].try_into().unwrap());
        let mut sfin_guids = Vec::new();
        let mut o = 0usize;
        while o + 8 <= scin.len() {
            let tag = &scin[o..o + 4];
            let l = u32::from_le_bytes(scin[o + 4..o + 8].try_into().unwrap()) as usize;
            if tag == b"SFIN" {
                sfin_guids.push(Uuid::from_bytes_le(scin[o + 0xBA..o + 0xCA].try_into().unwrap()));
            }
            if tag != b"SCIN" && tag != b"SFGI" && tag != b"SFIN" {
                break;
            }
            o += l;
        }
        let mqtl_hdr_pos = ref_bytes.windows(4).position(|w| w == b"MQTL").unwrap();
        let mqtl_len = u64::from_le_bytes(ref_bytes[mqtl_hdr_pos + 8..mqtl_hdr_pos + 16].try_into().unwrap()) as usize;
        let log_payload = ref_bytes[mqtl_hdr_pos + 22 + 2..mqtl_hdr_pos + 22 + mqtl_len].to_vec();
        let mstl_pos = ref_bytes.windows(4).position(|w| w == b"MSTL").unwrap();
        let active_start = u64::from_le_bytes(ref_bytes[mstl_pos + 0x3C..mstl_pos + 0x44].try_into().unwrap());
        let active_end = u64::from_le_bytes(ref_bytes[mstl_pos + 0x44..mstl_pos + 0x4C].try_into().unwrap());
        let vlf_seq = u32::from_le_bytes(ref_bytes[mstl_pos + 0x5C..mstl_pos + 0x60].try_into().unwrap());

        let now = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap(),
            NaiveTime::from_hms_opt(20, 0, 0).unwrap(),
        );
        let spec = MtfBackupSpec {
            database_name: "M2bFull".to_string(),
            server_name: "TSQLLITE".to_string(),
            user_name: "sa".to_string(),
            backup_name: None,
            backup_description: None,
            is_differential: false,
            media_family_id: 0xFACE_B00C,
            media_set_guid: Uuid::new_v4(),
            backup_set_guid: Uuid::new_v4(),
            binding_id,
            recovery_fork_id,
            creation_date: now,
            backup_start_date: now,
            backup_finish_date: now,
            first_lsn: read_lsn(32),
            last_lsn: read_lsn(42),
            checkpoint_lsn: read_lsn(52),
            database_backup_lsn: SqlLsn::ZERO,
            files: vec![
                MtfFileEntry {
                    file_id: 1,
                    is_log: false,
                    filegroup_id: 1,
                    logical_name: "RefA".to_string(),
                    physical_name: "/var/opt/mssql/data/RefA.mdf".to_string(),
                    size_bytes: 8 * 1024 * 1024,
                    max_size_bytes: 0x0000_1FFF_FFFF_E000,
                    file_guid: sfin_guids[0],
                    backed_up_bytes: 0x20000,
                },
                MtfFileEntry {
                    file_id: 2,
                    is_log: true,
                    filegroup_id: 0,
                    logical_name: "RefA_log".to_string(),
                    physical_name: "/var/opt/mssql/data/RefA_log.ldf".to_string(),
                    size_bytes: 8 * 1024 * 1024,
                    max_size_bytes: 0x0000_0200_0000_0000,
                    file_guid: sfin_guids[1],
                    backed_up_bytes: active_end - active_start,
                },
            ],
            mdf_pages_bytes: image.to_contiguous_bytes(),
            vlfs: vec![
                MtfVlfEntry {
                    file_id: 2,
                    vlf_seq,
                    vlf_size: 0x001F_0000,
                    vlf_offset: 0x2000,
                    active_start_offset: active_start,
                    active_end_offset: active_end,
                    status: 0x0040_0002,
                    log_payload: Some(log_payload),
                },
                MtfVlfEntry {
                    file_id: 2,
                    vlf_seq: 0,
                    vlf_size: 0x001F_0000,
                    vlf_offset: 0x1F_2000,
                    active_start_offset: 0,
                    active_end_offset: 0,
                    status: 0x0000_0002,
                    log_payload: None,
                },
                MtfVlfEntry {
                    file_id: 2,
                    vlf_seq: 0,
                    vlf_size: 0x001F_0000,
                    vlf_offset: 0x3E_2000,
                    active_start_offset: 0,
                    active_end_offset: 0,
                    status: 0x0000_0002,
                    log_payload: None,
                },
                MtfVlfEntry {
                    file_id: 2,
                    vlf_seq: 0,
                    vlf_size: 0x0022_E000,
                    vlf_offset: 0x5D_2000,
                    active_start_offset: 0,
                    active_end_offset: 0,
                    status: 0x0000_0002,
                    log_payload: None,
                },
            ],
            raw_mqci_override: None,
            raw_mstl_override: None,
        };

        let out = build_mtf_backup(&spec);
        std::fs::write(format!("{dir}/m2b_full.bak"), &out).expect("write m2b_full.bak");
    }

    #[test]
    fn btree_leaf_split_handles_many_tables_and_columns_with_valid_checksums_and_roundtrip() {
        use crate::catalog::{ColumnDef, TableDef};
        use crate::executor::script::procedural::mdf::{
            collect_mdf_pages_map, extract_database_from_page_map,
        };
        use crate::executor::script::procedural::mdf_bootstrap::{
            build_empty_sqlserver_2022_mdf, BootstrapMdfSpec,
        };
        use crate::executor::script::procedural::mdf_checksum::verify_mdf_page_checksum;
        use crate::executor::script::procedural::mtf_writer::SqlLsn;
        use crate::types::{DataType, Value};
        use chrono::NaiveDate;
        use uuid::Uuid;

        let spec = BootstrapMdfSpec {
            database_name: "SplitTestDb".to_string(),
            logical_data_name: "SplitTestDb".to_string(),
            physical_data_name: "/var/opt/mssql/data/SplitTestDb.mdf".to_string(),
            logical_log_name: "SplitTestDb_log".to_string(),
            physical_log_name: "/var/opt/mssql/data/SplitTestDb_log.ldf".to_string(),
            binding_id: Uuid::new_v4(),
            family_guid: Uuid::new_v4(),
            recovery_fork_id: Uuid::new_v4(),
            data_file_guid: Uuid::new_v4(),
            log_file_guid: Uuid::new_v4(),
            creation_time: NaiveDate::from_ymd_opt(2026, 4, 16)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap(),
            checkpoint_lsn: SqlLsn {
                vlf: 42,
                blk: 288,
                slot: 1,
            },
            max_file_pages: 2048,
        };
        let mut img = build_empty_sqlserver_2022_mdf(&spec).expect("bootstrap");
        let mut ids = CatalogIdAllocator::from_image(&img);

        let initial_colpar_leaves = find_leaf_chain(&img, SYS_COLPARS_OBJ, 1, 1).len();

        // Inject 12 tables x 30 columns = 360 columns to force multiple B-tree leaf splits
        for t in 0..12u32 {
            let cols: Vec<ColumnDef> = (0..30)
                .map(|c| {
                    col(
                        (c + 1) as u32,
                        &format!("Col_{t}_{c:02}_LongNameForSplit"),
                        if c % 2 == 0 {
                            DataType::Int
                        } else {
                            DataType::NVarChar { max_len: 50 }
                        },
                        c > 0,
                    )
                })
                .collect();
            let tbl = TableDef {
                id: t + 1,
                schema_id: 1,
                schema_name: "dbo".to_string(),
                name: format!("WideTable_{t:02}"),
                columns: cols,
                check_constraints: vec![],
                foreign_keys: vec![],
                unique_constraints: vec![],
            };
            let row = StoredRow {
                deleted: false,
                values: (0..30)
                    .map(|c| {
                        if c % 2 == 0 {
                            Value::Int((t * 100 + c) as i32)
                        } else {
                            Value::NVarChar(format!("v{t}_{c}"))
                        }
                    })
                    .collect(),
            };
            inject_user_heap_table_in_schema(&mut img, &mut ids, 1, &tbl, &[row])
                .expect("inject wide table");
        }

        // Verify leaf splits actually occurred and leaf chains remain doubly-linked + checksummed
        let final_colpar_leaves = find_leaf_chain(&img, SYS_COLPARS_OBJ, 1, 1);
        assert!(
            final_colpar_leaves.len() > initial_colpar_leaves,
            "expected syscolpars to split leaves ({initial_colpar_leaves} -> {})",
            final_colpar_leaves.len()
        );
        for (pid, pg) in img.pages.iter().enumerate() {
            if pg.iter().all(|&b| b == 0) {
                continue;
            }
            assert!(verify_mdf_page_checksum(pg), "page {pid} checksum mismatch after split");
        }

        // Round-trip through MDF reader and verify all 12 tables x 30 columns and rows survive
        let raw_pages = img.to_contiguous_bytes();
        let page_map = collect_mdf_pages_map(&[raw_pages]);
        let extracted = extract_database_from_page_map(&page_map).expect("extract split mdf");
        assert_eq!(extracted.catalog.tables.len(), 12);
        for tbl in &extracted.catalog.tables {
            assert_eq!(tbl.columns.len(), 30);
            assert_eq!(extracted.table_rows.get(&tbl.id).map(|v| v.len()), Some(1));
        }
    }

    #[test]
    fn build_system_root_record_matches_expected_keys_and_rejects_unknown_index() {
        // obj=3 (sysrscols) must extract (rsid @ 4..12, hbcolid @ 16..20), NOT rscolid @ 12..16
        let mut rsc = vec![0u8; 54];
        rsc[4..12].copy_from_slice(&0xABCD_0000_0001u64.to_le_bytes());
        rsc[12..16].copy_from_slice(&99i32.to_le_bytes());
        rsc[16..20].copy_from_slice(&7i32.to_le_bytes());
        let (rec, lvl, pmin) = build_system_root_record(SYS_RSCOLS_OBJ, 0, false, &rsc, 42).unwrap();
        assert_eq!(lvl, 1);
        assert_eq!(pmin, 19);
        assert_eq!(u64::from_le_bytes(rec[1..9].try_into().unwrap()), 0xABCD_0000_0001);
        assert_eq!(i32::from_le_bytes(rec[9..13].try_into().unwrap()), 7);
        assert_eq!(u32::from_le_bytes(rec[13..17].try_into().unwrap()), 42);

        // obj=41 idx=1 (syscolpars clustered) extracts 10-byte key at 4..14, level 0, pmin 17
        let mut cp = vec![0u8; 40];
        cp[4..8].copy_from_slice(&1234i32.to_le_bytes());
        cp[8..10].copy_from_slice(&0i16.to_le_bytes());
        cp[10..14].copy_from_slice(&5i32.to_le_bytes());
        let (rec2, lvl2, pmin2) =
            build_system_root_record(SYS_COLPARS_OBJ, 1, false, &cp, 88).unwrap();
        assert_eq!(lvl2, 0);
        assert_eq!(pmin2, 17);
        assert_eq!(&rec2[1..11], &cp[4..14]);
        assert_eq!(u32::from_le_bytes(rec2[11..15].try_into().unwrap()), 88);

        // Unknown system index returns descriptive Err
        assert!(build_system_root_record(9999, 1, false, &cp, 1).is_err());
    }

    #[test]
    fn repro_update_sysallocunit_stats_corrupts_pgfirstiam_and_counts_on_leaf_split() {
        use crate::catalog::{ColumnDef, TableDef};
        use crate::executor::script::procedural::mdf_bootstrap::{
            build_empty_sqlserver_2022_mdf, BootstrapMdfSpec,
        };
        use crate::executor::script::procedural::mtf_writer::SqlLsn;
        use crate::types::DataType;
        use chrono::NaiveDate;
        use uuid::Uuid;

        let spec = BootstrapMdfSpec {
            database_name: "AllocUnitSplitBug".to_string(),
            logical_data_name: "AllocUnitSplitBug".to_string(),
            physical_data_name: "/var/opt/mssql/data/AllocUnitSplitBug.mdf".to_string(),
            logical_log_name: "AllocUnitSplitBug_log".to_string(),
            physical_log_name: "/var/opt/mssql/data/AllocUnitSplitBug_log.ldf".to_string(),
            binding_id: Uuid::new_v4(),
            family_guid: Uuid::new_v4(),
            recovery_fork_id: Uuid::new_v4(),
            data_file_guid: Uuid::new_v4(),
            log_file_guid: Uuid::new_v4(),
            creation_time: NaiveDate::from_ymd_opt(2026, 4, 16)
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap(),
            checkpoint_lsn: SqlLsn {
                vlf: 42,
                blk: 288,
                slot: 1,
            },
            max_file_pages: 2048,
        };
        let mut img = build_empty_sqlserver_2022_mdf(&spec).expect("bootstrap");
        let mut ids = CatalogIdAllocator::from_image(&img);

        let read_au_row = |image: &MdfFileImage, obj_id: u32, idx_id: u16| -> (u16, u16, u16, i64, i64, i64) {
            let target_auid: u64 = ((idx_id as u64) << 48) | ((obj_id as u64) << 16);
            for pid in find_leaf_chain(image, SYS_ALLOCUNITS_OBJ, 0, 1) {
                let pg = &image.pages[pid];
                let slot_cnt = u16::from_le_bytes([pg[22], pg[23]]) as usize;
                for s in 0..slot_cnt {
                    let sp = MDF_PAGE_SIZE - 2 * (s + 1);
                    let off = u16::from_le_bytes([pg[sp], pg[sp + 1]]) as usize;
                    let auid = u64::from_le_bytes(pg[off + 4..off + 12].try_into().unwrap());
                    if auid == target_auid {
                        // True SQL Server sys.sysallocunits fixed layout:
                        // pgfirst: 27..33 (pid 27..31, fid 31..33)
                        // pgroot: 33..39 (pid 33..37, fid 37..39)
                        // pgfirstiam: 39..45 (pid 39..43, fid 43..45)
                        // pcused: 45..53, pcdata: 53..61, pcreserved: 61..69
                        let pgfirst_fid = u16::from_le_bytes(pg[off + 31..off + 33].try_into().unwrap());
                        let pgroot_fid = u16::from_le_bytes(pg[off + 37..off + 39].try_into().unwrap());
                        let pgiam_fid = u16::from_le_bytes(pg[off + 43..off + 45].try_into().unwrap());
                        let pcused = i64::from_le_bytes(pg[off + 45..off + 53].try_into().unwrap());
                        let pcdata = i64::from_le_bytes(pg[off + 53..off + 61].try_into().unwrap());
                        let pcres = i64::from_le_bytes(pg[off + 61..off + 69].try_into().unwrap());
                        return (pgfirst_fid, pgroot_fid, pgiam_fid, pcused, pcdata, pcres);
                    }
                }
            }
            panic!("sysallocunits row not found for obj={obj_id} idx={idx_id}");
        };

        let (f_before, r_before, iam_before, used_before, data_before, _) =
            read_au_row(&img, SYS_COLPARS_OBJ, 1);
        assert_eq!((f_before, r_before, iam_before), (1, 1, 1));

        // Force syscolpars (obj=41, idx=1) leaf split
        for t in 0..8u32 {
            let cols: Vec<ColumnDef> = (0..30)
                .map(|c| col((c + 1) as u32, &format!("Col_{t}_{c:02}_Split"), DataType::Int, true))
                .collect();
            let tbl = TableDef {
                id: t + 1,
                schema_id: 1,
                schema_name: "dbo".to_string(),
                name: format!("SplitTbl_{t:02}"),
                columns: cols,
                check_constraints: vec![],
                foreign_keys: vec![],
                unique_constraints: vec![],
            };
            inject_user_heap_table_in_schema(&mut img, &mut ids, 1, &tbl, &[])
                .expect("inject table");
        }

        let (f_after, r_after, iam_after, used_after, data_after, _) =
            read_au_row(&img, SYS_COLPARS_OBJ, 1);
        assert_eq!(f_after, 1, "pgfirst file_id must stay 1");
        assert_eq!(r_after, 1, "pgroot file_id must stay 1");
        assert_eq!(
            iam_after, 1,
            "pgfirstiam file_id (bytes 43..45) was corrupted by off-by-2 update_sysallocunit_stats"
        );
        assert!(
            used_after > used_before && used_after < used_before + 100,
            "pcused corrupted: before={used_before}, after={used_after}"
        );
        assert!(
            data_after > data_before && data_after < data_before + 100,
            "pcdata corrupted: before={data_before}, after={data_after}"
        );
    }

    #[test]
    fn repro_build_system_root_record_corrupts_sysallocunits_nc_index() {
        let owner_rowset_id: u64 = 0x0100_0000_0005_0000;
        let au_type: u8 = 1;
        let auid: u64 = 0x0001_0000_00E0_0000;
        let nc_rec = encode_sysallocunit_nc(owner_rowset_id, au_type, auid);

        // Non-clustered index idx=2 key is (owner_rowset_id @ 1..9, au_type @ 9, auid @ 10..18)
        let (sep_rec, _lvl, _pmin) =
            build_system_root_record(SYS_ALLOCUNITS_OBJ, 2, false, &nc_rec, 99)
                .expect("build separator");
        assert_eq!(
            &sep_rec[1..9],
            &owner_rowset_id.to_le_bytes(),
            "sysallocunits idx=2 separator must start with owner_rowset_id (rec[1..9]), not rec[4..12]"
        );
    }
}

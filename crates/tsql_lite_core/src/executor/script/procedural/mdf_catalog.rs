//! Clean-room SQL Server 2022 (`DatabaseVersion = 957`) system catalog injector.
//!
//! Injects user tables and rows into an [`MdfFileImage`] by writing heap data pages,
//! IAM allocation pages, and sorted B-tree leaf records across all 6 required SQL Server
//! system base tables and their secondary indexes (`sys.sysschobjs`, `sys.syscolpars`,
//! `sys.sysidxstats`, `sys.sysrowsets`, `sys.sysallocunits`, `sys.sysrscols`), maintaining
//! full `DBCC CHECKDB` consistency.

use std::collections::HashMap;

use crate::catalog::{ColumnDef, ForeignKeyDef, IndexDef, TableDef};
use crate::executor::tooling::formatting::format_expr;
use crate::storage::StoredRow;
use crate::types::Value;

use super::mdf::{MDF_HEADER_SIZE, MDF_PAGE_SIZE};
use super::mdf_alloc::{
    pfs_fullness_code, MdfFileImage, EXTENT_BITMAP_OFFSET, PFS_ALLOCATED_UNIFORM,
};
use super::mdf_btree::{
    encode_colpar_nc_root_record, encode_internal_child_record, encode_rscol_root_record,
    encode_sysallocunit_nc_record, encode_sysallocunit_record, BTreeAllocResult,
    SYSALLOCUNITS_FIXED_LEN, SYSALLOCUNITS_PCDATA_OFF, SYSALLOCUNITS_PCRESERVED_OFF,
    SYSALLOCUNITS_PCUSED_OFF, SYSALLOCUNITS_PGROOT_OFF,
};
use super::mdf_checksum::apply_mdf_page_checksum;
use super::mdf_encoder::{
    compute_table_column_layouts, encode_primary_record_with_lobs, encode_utf16le,
    write_heap_data_pages_with_rids, MdfColumnLayout, MdfLobWriter,
};
use super::mdf_index::{
    compare_sql_key_values, compute_index_column_layouts, encode_fk_status, encode_heap_rid,
    encode_identity_idtval, encode_index_leaf_record, is_indexable_key_type,
    write_user_btree_pages,
};

const SYS_RSCOLS_OBJ: u32 = 3;
const SYS_ROWSETS_OBJ: u32 = 5;
const SYS_ALLOCUNITS_OBJ: u32 = 7;
const SYS_SCHOBJS_OBJ: u32 = 34;
const SYS_COLPARS_OBJ: u32 = 41;
const SYS_IDXSTATS_OBJ: u32 = 54;
const SYS_ISCOLS_OBJ: u32 = 55;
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
        (SYS_RSCOLS_OBJ, _) => Ok((encode_rscol_root_record(is_first, leaf_rec, child_pid), 1, 19)),
        (SYS_ROWSETS_OBJ, _) => Ok(fixed(4, 8, 1)),
        (SYS_ALLOCUNITS_OBJ, 0) => Ok(fixed(4, 8, 1)),
        (SYS_ALLOCUNITS_OBJ, 2) => Ok(fixed(1, 17, 1)),
        (SYS_SCHOBJS_OBJ, 1) => Ok(fixed(4, 4, 0)),
        (SYS_COLPARS_OBJ, 1) => Ok(fixed(4, 10, 0)),
        (SYS_COLPARS_OBJ, 2) => Ok((encode_colpar_nc_root_record(leaf_rec, child_pid), 1, 13)),
        (SYS_IDXSTATS_OBJ, 1) => Ok(fixed(4, 8, 0)),
        (SYS_ISCOLS_OBJ, 1) => Ok(fixed(4, 12, 0)),
        (SYS_ISCOLS_OBJ, 2) => Ok(fixed(1, 16, 1)),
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
            if off + SYSALLOCUNITS_FIXED_LEN > MDF_PAGE_SIZE {
                continue;
            }
            let auid = u64::from_le_bytes(pg[off + 4..off + 12].try_into().unwrap());
            if auid == target_auid {
                if let Some(rp) = new_root_pid {
                    pg[off + SYSALLOCUNITS_PGROOT_OFF..off + SYSALLOCUNITS_PGROOT_OFF + 4]
                        .copy_from_slice(&rp.to_le_bytes());
                    pg[off + SYSALLOCUNITS_PGROOT_OFF + 4..off + SYSALLOCUNITS_PGROOT_OFF + 6]
                        .copy_from_slice(&1u16.to_le_bytes());
                }
                let pcused = i64::from_le_bytes(
                    pg[off + SYSALLOCUNITS_PCUSED_OFF..off + SYSALLOCUNITS_PCUSED_OFF + 8]
                        .try_into()
                        .unwrap(),
                ) + delta_used;
                let pcdata = i64::from_le_bytes(
                    pg[off + SYSALLOCUNITS_PCDATA_OFF..off + SYSALLOCUNITS_PCDATA_OFF + 8]
                        .try_into()
                        .unwrap(),
                ) + delta_data;
                let pcres = i64::from_le_bytes(
                    pg[off + SYSALLOCUNITS_PCRESERVED_OFF..off + SYSALLOCUNITS_PCRESERVED_OFF + 8]
                        .try_into()
                        .unwrap(),
                ) + delta_reserved;
                pg[off + SYSALLOCUNITS_PCUSED_OFF..off + SYSALLOCUNITS_PCUSED_OFF + 8]
                    .copy_from_slice(&pcused.to_le_bytes());
                pg[off + SYSALLOCUNITS_PCDATA_OFF..off + SYSALLOCUNITS_PCDATA_OFF + 8]
                    .copy_from_slice(&pcdata.to_le_bytes());
                pg[off + SYSALLOCUNITS_PCRESERVED_OFF..off + SYSALLOCUNITS_PCRESERVED_OFF + 8]
                    .copy_from_slice(&pcres.to_le_bytes());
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

fn encode_sysschobj_nc3(pid: i32, obj_id: i32) -> Vec<u8> {
    let mut rec = Vec::with_capacity(10);
    rec.push(0x06); // fixed-only index record
    rec.extend_from_slice(&pid.to_le_bytes());
    rec.push(0x01); // pclass = 1
    rec.extend_from_slice(&obj_id.to_le_bytes());
    rec
}

fn encode_sysschobj_constraint(
    obj_id: i32,
    nsid: i32,
    pid: i32,
    obj_type: &[u8; 2],
    status: u32,
    intprop: u32,
    name: &str,
) -> Vec<u8> {
    let name_u16 = encode_utf16le(name);
    let fixed_len = 48usize; // fixed_end = 0x30
    let mut rec = vec![0u8; fixed_len];
    rec[0] = 0x30;
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4..8].copy_from_slice(&obj_id.to_le_bytes());
    rec[8..12].copy_from_slice(&nsid.to_le_bytes());
    rec[12] = 0; // nsclass = 0
    rec[13..17].copy_from_slice(&status.to_le_bytes());
    rec[17..19].copy_from_slice(obj_type);
    rec[19..23].copy_from_slice(&pid.to_le_bytes());
    rec[23] = 1; // pclass = 1
    rec[24..28].copy_from_slice(&intprop.to_le_bytes());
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

fn encode_syscolpar(
    obj_id: i32,
    name: &str,
    nullable: bool,
    is_identity: bool,
    dflt_oid: i32,
    idtval: Option<&[u8]>,
    lay: &MdfColumnLayout,
) -> Vec<u8> {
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
    if lay.is_var && !matches!(lay.xtype, 98 | 241) {
        status |= 0x02; // ANSI_PADDING
    }
    if is_identity {
        status |= 0x04;
    }
    rec[27..31].copy_from_slice(&status.to_le_bytes());
    rec[31..33].copy_from_slice(&lay.max_in_row.to_le_bytes());
    // xmlns(33..37) = 0, dflt(37..41) = dflt_oid, chk(41..45) = 0
    rec[37..41].copy_from_slice(&dflt_oid.to_le_bytes());

    // Null bitmap: 16 cols -> 2 bytes; bit 15 (0x8000) = idtval is NULL
    rec.extend_from_slice(&16u16.to_le_bytes());
    if let Some(id_bytes) = idtval {
        rec.extend_from_slice(&[0x00, 0x00]);
        // 2 var cols: var[0] = name, var[1] = idtval
        rec.extend_from_slice(&2u16.to_le_bytes());
        let arr_end = rec.len() + 4;
        let end0 = (arr_end + name_u16.len()) as u16;
        let end1 = (arr_end + name_u16.len() + id_bytes.len()) as u16;
        rec.extend_from_slice(&end0.to_le_bytes());
        rec.extend_from_slice(&end1.to_le_bytes());
        rec.extend_from_slice(&name_u16);
        rec.extend_from_slice(id_bytes);
    } else {
        rec.extend_from_slice(&[0x00, 0x80]);
        // 1 var col (name)
        rec.extend_from_slice(&1u16.to_le_bytes());
        let end = (rec.len() + 2 + name_u16.len()) as u16;
        rec.extend_from_slice(&end.to_le_bytes());
        rec.extend_from_slice(&name_u16);
    }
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

fn encode_sysidxstat_named(
    obj_id: i32,
    indid: i32,
    status: u32,
    idx_type: u8,
    rowset_id: u64,
    name: Option<&str>,
) -> Vec<u8> {
    let fixed_len = 39usize; // fixed_end = 0x27
    let mut rec = vec![0u8; fixed_len];
    rec[0] = if name.is_some() { 0x30 } else { 0x10 };
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4..8].copy_from_slice(&obj_id.to_le_bytes());
    rec[8..12].copy_from_slice(&indid.to_le_bytes());
    rec[12..16].copy_from_slice(&status.to_le_bytes());
    rec[21] = idx_type; // 0=HEAP, 1=CLUSTERED, 2=NONCLUSTERED
    rec[31..39].copy_from_slice(&rowset_id.to_le_bytes());
    rec.extend_from_slice(&11u16.to_le_bytes());
    if let Some(nm) = name {
        let nm_u16 = encode_utf16le(nm);
        rec.extend_from_slice(&[0x00, 0x00]);
        rec.extend_from_slice(&1u16.to_le_bytes());
        let end = (rec.len() + 2 + nm_u16.len()) as u16;
        rec.extend_from_slice(&end.to_le_bytes());
        rec.extend_from_slice(&nm_u16);
    } else {
        rec.extend_from_slice(&[0x04, 0x00]); // bit 2 (name) = NULL
    }
    rec
}

fn encode_sysidxstat_nc(obj_id: i32, indid: i32, name: Option<&str>) -> Vec<u8> {
    if let Some(nm) = name {
        let nm_u16 = encode_utf16le(nm);
        let mut rec = Vec::with_capacity(16 + nm_u16.len());
        rec.push(0x36); // index record + null bitmap + var cols
        rec.extend_from_slice(&obj_id.to_le_bytes());
        rec.extend_from_slice(&indid.to_le_bytes());
        rec.extend_from_slice(&3u16.to_le_bytes());
        rec.push(0x00);
        rec.extend_from_slice(&1u16.to_le_bytes());
        let end = (rec.len() + 2 + nm_u16.len()) as u16;
        rec.extend_from_slice(&end.to_le_bytes());
        rec.extend_from_slice(&nm_u16);
        rec
    } else {
        let mut rec = Vec::with_capacity(12);
        rec.push(0x16); // index record + null bitmap
        rec.extend_from_slice(&obj_id.to_le_bytes());
        rec.extend_from_slice(&indid.to_le_bytes());
        rec.extend_from_slice(&3u16.to_le_bytes());
        rec.push(0x01); // bit 0 (name) = NULL
        rec
    }
}

fn encode_sysiscol_rec(obj_id: i32, indid: i32, subid: i32, colid: i32) -> Vec<u8> {
    let mut rec = vec![0u8; 28];
    rec[0] = 0x10;
    rec[2..4].copy_from_slice(&28u16.to_le_bytes());
    rec[4..8].copy_from_slice(&obj_id.to_le_bytes());
    rec[8..12].copy_from_slice(&indid.to_le_bytes());
    rec[12..16].copy_from_slice(&subid.to_le_bytes());
    rec[16..20].copy_from_slice(&3u32.to_le_bytes()); // status = 3 (key column)
    rec[20..24].copy_from_slice(&colid.to_le_bytes()); // intprop = table colid
    rec[24..28].copy_from_slice(&subid.to_le_bytes()); // key ordinal
    rec.extend_from_slice(&9u16.to_le_bytes());
    rec.extend_from_slice(&[0x00, 0x00]);
    rec
}

fn encode_sysiscol_nc_rec(obj_id: i32, colid: i32, subid: i32, indid: i32) -> Vec<u8> {
    let mut rec = Vec::with_capacity(20);
    rec.push(0x16);
    rec.extend_from_slice(&obj_id.to_le_bytes());
    rec.extend_from_slice(&colid.to_le_bytes());
    rec.extend_from_slice(&subid.to_le_bytes());
    rec.extend_from_slice(&indid.to_le_bytes());
    rec.extend_from_slice(&4u16.to_le_bytes());
    rec.push(0x00);
    rec
}

#[allow(clippy::too_many_arguments)]
fn encode_sysrowset_full(
    rowset_id: u64,
    obj_id: i32,
    indid: i32,
    status: u32,
    row_count: i64,
    max_nullbit: u16,
    max_leaf: u32,
    max_int: u16,
    min_leaf: u16,
    min_int: u16,
) -> Vec<u8> {
    let fixed_len = 57usize; // fixed_end = 0x39
    let mut rec = vec![0u8; fixed_len];
    rec[0] = 0x10;
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4..12].copy_from_slice(&rowset_id.to_le_bytes());
    rec[12] = 1; // ownertype = 1
    rec[13..17].copy_from_slice(&obj_id.to_le_bytes());
    rec[17..21].copy_from_slice(&indid.to_le_bytes());
    rec[21..25].copy_from_slice(&1i32.to_le_bytes()); // numpart = 1
    rec[25..29].copy_from_slice(&status.to_le_bytes());
    rec[29..31].copy_from_slice(&0u16.to_le_bytes()); // fgidfs
    rec[31..39].copy_from_slice(&row_count.to_le_bytes()); // rcrows
    rec[39] = 0; // cmprlevel
    rec[40] = 0; // fillfact
    rec[41..43].copy_from_slice(&max_nullbit.to_le_bytes());
    rec[43..47].copy_from_slice(&max_leaf.to_le_bytes());
    rec[47..49].copy_from_slice(&max_int.to_le_bytes());
    rec[49..51].copy_from_slice(&min_leaf.to_le_bytes());
    rec[51..53].copy_from_slice(&min_int.to_le_bytes());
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
    encode_sysallocunit_record(
        auid,
        au_type,
        owner_rowset_id,
        0,
        1,
        Some(BTreeAllocResult {
            pg_first: first_pid,
            pg_root: root_pid,
            pg_first_iam: first_iam_pid,
            pc_used: pcused,
            pc_data: pcdata,
            pc_reserved: pcreserved,
            row_count: 0,
        }),
    )
}

fn encode_sysallocunit_nc(owner_rowset_id: u64, au_type: u8, auid: u64) -> Vec<u8> {
    encode_sysallocunit_nc_record(owner_rowset_id, au_type, auid)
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

fn encode_syssingleobjref(
    class: u8,
    depid: i32,
    depsubid: i32,
    indepid: i32,
    indepsubid: i32,
) -> Vec<u8> {
    let fixed_len = 25usize; // fixed_end = 0x19
    let mut rec = vec![0u8; fixed_len];
    rec[0] = 0x10;
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4] = class;
    rec[5..9].copy_from_slice(&depid.to_le_bytes());
    rec[9..13].copy_from_slice(&depsubid.to_le_bytes());
    rec[13..17].copy_from_slice(&indepid.to_le_bytes());
    rec[17..21].copy_from_slice(&indepsubid.to_le_bytes());
    // status (21..25) = 0
    rec.extend_from_slice(&6u16.to_le_bytes());
    rec.push(0x00);
    rec
}

fn encode_syssingleobjref_nc(
    class: u8,
    depid: i32,
    depsubid: i32,
    indepid: i32,
    indepsubid: i32,
) -> Vec<u8> {
    let mut rec = Vec::with_capacity(18);
    rec.push(0x06);
    rec.extend_from_slice(&indepid.to_le_bytes());
    rec.push(class);
    rec.extend_from_slice(&indepsubid.to_le_bytes());
    rec.extend_from_slice(&depid.to_le_bytes());
    rec.extend_from_slice(&depsubid.to_le_bytes());
    rec
}

fn insert_syssingleobjref(
    image: &mut MdfFileImage,
    class: u8,
    depid: i32,
    depsubid: i32,
    indepid: i32,
    indepsubid: i32,
) -> Result<(), String> {
    let ref_rec = encode_syssingleobjref(class, depid, depsubid, indepid, indepsubid);
    insert_into_btree_leaf(image, SYS_SINGLEOBJREFS_OBJ, 1, 1, &ref_rec, |r| {
        let cls = r[4];
        let dep = i32::from_le_bytes(r[5..9].try_into().unwrap());
        let depsub = i32::from_le_bytes(r[9..13].try_into().unwrap());
        (dep, cls, depsub)
    })?;

    let ref_nc = encode_syssingleobjref_nc(class, depid, depsubid, indepid, indepsubid);
    insert_into_btree_leaf(image, SYS_SINGLEOBJREFS_OBJ, 2, 2, &ref_nc, |r| {
        let indep = i32::from_le_bytes(r[1..5].try_into().unwrap());
        let cls = r[5];
        let indepsub = i32::from_le_bytes(r[6..10].try_into().unwrap());
        let dep = i32::from_le_bytes(r[10..14].try_into().unwrap());
        let depsub = i32::from_le_bytes(r[14..18].try_into().unwrap());
        (indep, cls, indepsub, dep, depsub)
    })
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

    insert_syssingleobjref(image, 0x32, schema_id, 0, 1, 0)?;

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

fn insert_sysschobj_indexes(
    image: &mut MdfFileImage,
    sch_rec: &[u8],
    nsid: i32,
    pid: i32,
    obj_id: i32,
    name: &str,
) -> Result<(), String> {
    insert_into_btree_leaf(image, SYS_SCHOBJS_OBJ, 1, 1, sch_rec, |r| {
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

    let nc3 = encode_sysschobj_nc3(pid, obj_id);
    insert_into_btree_leaf(image, SYS_SCHOBJS_OBJ, 4, 2, &nc3, |r| {
        let p = i32::from_le_bytes(r[1..5].try_into().unwrap());
        let pclass = r[5];
        let id = i32::from_le_bytes(r[6..10].try_into().unwrap());
        (p, pclass, id)
    })
}

fn insert_syscolpar_indexes(
    image: &mut MdfFileImage,
    obj_id: i32,
    col: &ColumnDef,
    is_identity: bool,
    dflt_oid: i32,
    idtval: Option<&[u8]>,
    lay: &MdfColumnLayout,
) -> Result<(), String> {
    let cp = encode_syscolpar(
        obj_id,
        &col.name,
        col.nullable,
        is_identity,
        dflt_oid,
        idtval,
        lay,
    );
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
    })
}

fn insert_sysobjvalue_sql(
    image: &mut MdfFileImage,
    obj_id: i32,
    subobjid: i32,
    definition_sql: &str,
) -> Result<(), String> {
    let ov_rec = encode_sysobjvalue_sql(obj_id, subobjid, definition_sql);
    insert_into_btree_leaf(image, SYS_OBJVALUES_OBJ, 1, 1, &ov_rec, |r| {
        let vc = r[4];
        let oid = i32::from_le_bytes(r[5..9].try_into().unwrap());
        let sub = i32::from_le_bytes(r[9..13].try_into().unwrap());
        let vnum = i32::from_le_bytes(r[13..17].try_into().unwrap());
        (vc, oid, sub, vnum)
    })
}

fn insert_sysidxstat(
    image: &mut MdfFileImage,
    obj_id: i32,
    indid: i32,
    status: u32,
    idx_type: u8,
    rowset_id: u64,
    name: Option<&str>,
) -> Result<(), String> {
    let is_rec = encode_sysidxstat_named(obj_id, indid, status, idx_type, rowset_id, name);
    insert_into_btree_leaf(image, SYS_IDXSTATS_OBJ, 1, 1, &is_rec, |r| {
        let tid = i32::from_le_bytes(r[4..8].try_into().unwrap());
        let iid = i32::from_le_bytes(r[8..12].try_into().unwrap());
        (tid, iid)
    })?;

    let is_nc = encode_sysidxstat_nc(obj_id, indid, name);
    insert_into_btree_leaf(image, SYS_IDXSTATS_OBJ, 2, 2, &is_nc, |r| {
        let tid = i32::from_le_bytes(r[1..5].try_into().unwrap());
        let iid = i32::from_le_bytes(r[5..9].try_into().unwrap());
        let is_null_name = (r[0] & 0x20) == 0;
        let nm = if is_null_name {
            None
        } else {
            Some(extract_nc_varcol0_lower(r, 12))
        };
        (nm, tid, iid)
    })
}

fn insert_sysiscol(
    image: &mut MdfFileImage,
    obj_id: i32,
    indid: i32,
    subid: i32,
    colid: i32,
) -> Result<(), String> {
    let rec = encode_sysiscol_rec(obj_id, indid, subid, colid);
    insert_into_btree_leaf(image, SYS_ISCOLS_OBJ, 1, 1, &rec, |r| {
        let tid = i32::from_le_bytes(r[4..8].try_into().unwrap());
        let iid = i32::from_le_bytes(r[8..12].try_into().unwrap());
        let sid = i32::from_le_bytes(r[12..16].try_into().unwrap());
        (tid, iid, sid)
    })?;

    let nc = encode_sysiscol_nc_rec(obj_id, colid, subid, indid);
    insert_into_btree_leaf(image, SYS_ISCOLS_OBJ, 2, 2, &nc, |r| {
        let tid = i32::from_le_bytes(r[1..5].try_into().unwrap());
        let cid = i32::from_le_bytes(r[5..9].try_into().unwrap());
        let sid = i32::from_le_bytes(r[9..13].try_into().unwrap());
        let iid = i32::from_le_bytes(r[13..17].try_into().unwrap());
        (tid, cid, sid, iid)
    })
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
    insert_sysschobj_indexes(image, &sch_rec, nsid, 0, obj_id, name)?;

    let subobjid = if is_view { 0 } else { 1 };
    insert_sysobjvalue_sql(image, obj_id, subobjid, definition_sql)?;

    if is_view && !view_columns.is_empty() {
        let (layouts, _) = compute_table_column_layouts(view_columns);
        for (col, lay) in view_columns.iter().zip(&layouts) {
            insert_syscolpar_indexes(image, obj_id, col, false, 0, None, lay)?;
        }
    }

    Ok(obj_id)
}

#[allow(clippy::too_many_arguments)]
fn encode_sysrscol_full(
    rowset_id: u64,
    rscolid: u32,
    hbcolid: u32,
    ti: u32,
    collation_id: u32,
    ordkey: u16,
    maxinrow: u16,
    nullable: bool,
    leaf_offset: i16,
    internal_offset: i16,
    nullbit: u32,
    bit_pos: u16,
) -> Vec<u8> {
    let fixed_len = 58usize; // fixed_end = 0x3A
    let mut rec = vec![0u8; fixed_len];
    rec[0] = 0x10;
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4..12].copy_from_slice(&rowset_id.to_le_bytes());
    rec[12..16].copy_from_slice(&rscolid.to_le_bytes());
    rec[16..20].copy_from_slice(&hbcolid.to_le_bytes());
    rec[28..32].copy_from_slice(&ti.to_le_bytes());
    rec[32..36].copy_from_slice(&collation_id.to_le_bytes());
    rec[36..38].copy_from_slice(&ordkey.to_le_bytes());
    rec[38..40].copy_from_slice(&maxinrow.to_le_bytes());
    let status: u32 = if nullable { 0x00 } else { 0x80 };
    rec[40..44].copy_from_slice(&status.to_le_bytes());
    let packed_offset: u32 =
        (leaf_offset as u16 as u32) | ((internal_offset as u16 as u32) << 16);
    rec[44..48].copy_from_slice(&packed_offset.to_le_bytes());
    rec[48..52].copy_from_slice(&nullbit.to_le_bytes());
    rec[52..54].copy_from_slice(&bit_pos.to_le_bytes());

    // Null bitmap: 14 cols -> 2 bytes: 0x00, 0x10 (olguid is NULL)
    rec.extend_from_slice(&14u16.to_le_bytes());
    rec.extend_from_slice(&[0x00, 0x10]);
    rec
}

/// Metadata returned when a user table is injected into an [`MdfFileImage`],
/// enabling second-pass `FOREIGN KEY` resolution across tables.
#[derive(Debug, Clone)]
pub struct InjectedTableInfo {
    pub obj_id: i32,
    pub nsid: i32,
    pub col_name_to_colid: HashMap<String, i32>,
    /// `(indid, lowercased_key_column_names)` for every PK / UNIQUE index on this table.
    pub unique_indexes: Vec<(i32, Vec<String>)>,
}

struct PlannedIndex {
    name: String,
    key_col_indices: Vec<usize>,
    is_unique: bool,
    constraint_type: Option<[u8; 2]>, // Some(*b"PK"), Some(*b"UQ"), or None
}

fn rows_have_unique_keys(rows: &[&StoredRow], key_col_indices: &[usize]) -> bool {
    if rows.len() <= 1 {
        return true;
    }
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by(|&a, &b| {
        for &ci in key_col_indices {
            let va = rows[a].values.get(ci).unwrap_or(&Value::Null);
            let vb = rows[b].values.get(ci).unwrap_or(&Value::Null);
            let ord = compare_sql_key_values(va, vb);
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    });
    for pair in order.windows(2) {
        let a = pair[0];
        let b = pair[1];
        let same = key_col_indices.iter().all(|&ci| {
            let va = rows[a].values.get(ci).unwrap_or(&Value::Null);
            let vb = rows[b].values.get(ci).unwrap_or(&Value::Null);
            compare_sql_key_values(va, vb) == std::cmp::Ordering::Equal
        });
        if same {
            return false;
        }
    }
    true
}

/// Inject a user table (stored as a heap, or clustered B-tree if it has a clustered PK/UQ)
/// in schema `dbo` (`nsid = 1`).
#[allow(dead_code)]
pub fn inject_user_heap_table(
    image: &mut MdfFileImage,
    ids: &mut CatalogIdAllocator,
    table: &TableDef,
    rows: &[StoredRow],
) -> Result<i32, String> {
    inject_user_heap_table_in_schema(image, ids, 1, table, rows)
}

/// Inject a user table and its active rows into schema `nsid` of `image` (no secondary indexes).
#[allow(dead_code)]
pub fn inject_user_heap_table_in_schema(
    image: &mut MdfFileImage,
    ids: &mut CatalogIdAllocator,
    nsid: i32,
    table: &TableDef,
    rows: &[StoredRow],
) -> Result<i32, String> {
    let mut used_names = std::collections::HashSet::new();
    let info = inject_user_table_with_indexes(
        image,
        ids,
        nsid,
        table,
        rows,
        &[],
        &mut used_names,
    )?;
    Ok(info.obj_id)
}

/// Inject a user table with full SQL Server 2022 schema fidelity:
/// - Clustered B-tree (`indid = 1`) for clustered unique `PRIMARY KEY` / `UNIQUE`, or Heap (`indid = 0`)
/// - Non-clustered B-trees (`indid = 2..`) for non-clustered `PK`, `UNIQUE` constraints, and secondary indexes
/// - `IDENTITY(seed, increment)` (`syscolpars.idtval`)
/// - `DEFAULT` (`D `) and `CHECK` (`C `) constraints (`sysschobjs` + `sysobjvalues`)
/// - Automatic `LOB_DATA` (`TEXT_MIX`) support for `MAX` / `XML` columns
pub fn inject_user_table_with_indexes(
    image: &mut MdfFileImage,
    ids: &mut CatalogIdAllocator,
    nsid: i32,
    table: &TableDef,
    rows: &[StoredRow],
    secondary_indexes: &[&IndexDef],
    used_schema_obj_names: &mut std::collections::HashSet<(i32, String)>,
) -> Result<InjectedTableInfo, String> {
    let mut active_rows: Vec<&StoredRow> = rows.iter().filter(|r| !r.deleted).collect();
    let (layouts, fixed_end) = compute_table_column_layouts(&table.columns);
    let has_max_cols = layouts.iter().any(|l| l.is_max);

    let obj_id = ids.alloc_object_id();
    used_schema_obj_names.insert((nsid, table.name.to_ascii_lowercase()));

    let mut alloc_unique_obj_name = |desired: String| -> String {
        if used_schema_obj_names.insert((nsid, desired.to_ascii_lowercase())) {
            desired
        } else {
            let mut suffix = 2u32;
            loop {
                let candidate = format!("{}_{}", desired, suffix);
                if used_schema_obj_names.insert((nsid, candidate.to_ascii_lowercase())) {
                    return candidate;
                }
                suffix += 1;
            }
        }
    };

    let col_idx_by_name = |name: &str| -> Option<usize> {
        table
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    };
    let col_idx_by_id = |cid: u32| -> Option<usize> {
        table.columns.iter().position(|c| c.id == cid)
    };
    let all_indexable = |indices: &[usize]| -> bool {
        !indices.is_empty()
            && indices
                .iter()
                .all(|&i| table.columns.get(i).is_some_and(|c| is_indexable_key_type(&c.data_type)))
    };

    // 1. Plan clustered (indid=1) vs heap (indid=0) and all non-clustered indexes (indid>=2)
    let mut clustered_idx: Option<PlannedIndex> = None;
    let mut nc_indexes: Vec<PlannedIndex> = Vec::new();
    let mut used_table_idx_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut alloc_idx_name = |desired: String| -> String {
        if used_table_idx_names.insert(desired.to_ascii_lowercase()) {
            desired
        } else {
            let mut n = 2u32;
            loop {
                let c = format!("{}_{}", desired, n);
                if used_table_idx_names.insert(c.to_ascii_lowercase()) {
                    return c;
                }
                n += 1;
            }
        }
    };

    // 1a. Primary key
    let pk_indices: Vec<usize> = table
        .columns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.primary_key)
        .map(|(i, _)| i)
        .collect();
    if all_indexable(&pk_indices) && rows_have_unique_keys(&active_rows, &pk_indices) {
        let pk_name = alloc_unique_obj_name(format!("PK_{}", table.name));
        let pk_name = alloc_idx_name(pk_name);
        let wants_clustered = pk_indices.iter().any(|&i| table.columns[i].is_clustered);
        let plan = PlannedIndex {
            name: pk_name,
            key_col_indices: pk_indices.clone(),
            is_unique: true,
            constraint_type: Some(*b"PK"),
        };
        if wants_clustered && clustered_idx.is_none() {
            clustered_idx = Some(plan);
        } else {
            nc_indexes.push(plan);
        }
    }

    // 1b. Table-level UNIQUE constraints
    let mut covered_single_unique: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for (ui, uq) in table.unique_constraints.iter().enumerate() {
        let uq_indices: Vec<usize> = uq.columns.iter().filter_map(|n| col_idx_by_name(n)).collect();
        if uq_indices.len() != uq.columns.len()
            || !all_indexable(&uq_indices)
            || !rows_have_unique_keys(&active_rows, &uq_indices)
        {
            continue;
        }
        if uq_indices.len() == 1 {
            covered_single_unique.insert(uq_indices[0]);
        }
        let base_name = uq
            .name
            .clone()
            .unwrap_or_else(|| format!("UQ_{}_{}", table.name, ui + 1));
        let uq_name = alloc_idx_name(alloc_unique_obj_name(base_name));
        let plan = PlannedIndex {
            name: uq_name,
            key_col_indices: uq_indices,
            is_unique: true,
            constraint_type: Some(*b"UQ"),
        };
        if uq.is_clustered && clustered_idx.is_none() {
            clustered_idx = Some(plan);
        } else {
            nc_indexes.push(plan);
        }
    }

    // 1c. Column-level UNIQUE flags not already covered by unique_constraints
    for (i, col) in table.columns.iter().enumerate() {
        if col.unique && !col.primary_key && !covered_single_unique.contains(&i) {
            let single = vec![i];
            if all_indexable(&single) && rows_have_unique_keys(&active_rows, &single) {
                let uq_name = alloc_idx_name(alloc_unique_obj_name(format!(
                    "UQ_{}_{}",
                    table.name, col.name
                )));
                nc_indexes.push(PlannedIndex {
                    name: uq_name,
                    key_col_indices: single,
                    is_unique: true,
                    constraint_type: Some(*b"UQ"),
                });
            }
        }
    }

    // 1d. Secondary indexes from snapshot.indexes (skip duplicates of already-planned PK/UQ indexes)
    for idx in secondary_indexes {
        if idx.filter_predicate.is_some() {
            continue;
        }
        let key_indices: Vec<usize> = idx.column_ids.iter().filter_map(|&cid| col_idx_by_id(cid)).collect();
        if key_indices.len() != idx.column_ids.len() || !all_indexable(&key_indices) {
            continue;
        }
        let already_covered = clustered_idx
            .as_ref()
            .is_some_and(|c| c.key_col_indices == key_indices && c.is_unique == idx.is_unique)
            || nc_indexes
                .iter()
                .any(|n| n.key_col_indices == key_indices && n.is_unique == idx.is_unique);
        if already_covered {
            continue;
        }
        if idx.is_unique && !rows_have_unique_keys(&active_rows, &key_indices) {
            continue;
        }
        let iname = alloc_idx_name(idx.name.clone());
        let plan = PlannedIndex {
            name: iname,
            key_col_indices: key_indices,
            is_unique: idx.is_unique,
            constraint_type: None,
        };
        if idx.is_clustered && idx.is_unique && clustered_idx.is_none() {
            clustered_idx = Some(plan);
        } else {
            nc_indexes.push(plan);
        }
    }

    // 2. If clustered, sort active_rows by clustered key before encoding records!
    if let Some(ref clus) = clustered_idx {
        active_rows.sort_by(|a, b| {
            for &ci in &clus.key_col_indices {
                let va = a.values.get(ci).unwrap_or(&Value::Null);
                let vb = b.values.get(ci).unwrap_or(&Value::Null);
                let ord = compare_sql_key_values(va, vb);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            std::cmp::Ordering::Equal
        });
    }

    // 3. Encode all user rows (spilling large MAX / XML values to TEXT_MIX LOB pages if present)
    let rowset_id = ids.alloc_rowset_id();
    let (auid, au_obj_id, au_index_id) = ids.alloc_unit_id();
    let lob_au = if has_max_cols {
        Some(ids.alloc_unit_id())
    } else {
        None
    };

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

    let is_heap = clustered_idx.is_none();
    let mut row_rids: Vec<(u32, u16)> = Vec::new();
    let mut unique_indexes: Vec<(i32, Vec<String>)> = Vec::new();
    let mut clus_internal_off_by_col: HashMap<usize, i16> = HashMap::new();

    // 4. Write base data pages (clustered B-tree indid=1 OR heap indid=0) + IAM + sysrowsets + sysallocunits + sysidxstats
    let (iam_pid, _) = image.alloc_iam_page_slot()?;
    if let Some(ref clus) = clustered_idx {
        let clus_key_cols: Vec<(Option<&ColumnDef>, u16)> = clus
            .key_col_indices
            .iter()
            .enumerate()
            .map(|(k, &ci)| (Some(&table.columns[ci]), (k + 1) as u16))
            .collect();
        let (clus_key_layouts, clus_key_pmin) = compute_index_column_layouts(&clus_key_cols);
        for (&ci, klay) in clus.key_col_indices.iter().zip(&clus_key_layouts) {
            clus_internal_off_by_col.insert(ci, klay.leaf_offset);
        }
        let btree_entries: Vec<(Vec<u8>, Vec<Value>)> = encoded_rows
            .into_iter()
            .zip(&active_rows)
            .map(|(rec, r)| {
                let keys: Vec<Value> = clus
                    .key_col_indices
                    .iter()
                    .map(|&ci| r.values.get(ci).cloned().unwrap_or(Value::Null))
                    .collect();
                (rec, keys)
            })
            .collect();
        let bt = write_user_btree_pages(
            image,
            au_obj_id,
            au_index_id,
            1, // DATA leaf pages
            fixed_end,
            &clus_key_layouts,
            clus_key_pmin,
            &btree_entries,
        )?;
        image.write_iam_page(iam_pid, au_obj_id, au_index_id, &bt.extents)?;

        let pcdata = bt.leaf_page_count as i64;
        let pcused = (bt.total_page_count + 1) as i64;
        let pcreserved = (bt.extents.len() as i64) * 8 + 1;

        let idx_status: u32 = match clus.constraint_type {
            Some(ct) if ct == *b"PK" => 0x0008_002B,
            Some(ct) if ct == *b"UQ" => 0x0008_004B,
            _ => 0x0008_000B,
        };
        insert_sysidxstat(image, obj_id, 1, idx_status, 1, rowset_id, Some(&clus.name))?;
        for (k, &ci) in clus.key_col_indices.iter().enumerate() {
            insert_sysiscol(image, obj_id, 1, (k + 1) as i32, (ci + 1) as i32)?;
        }
        let rs_rec = encode_sysrowset_full(
            rowset_id,
            obj_id,
            1,
            0x1004_0246,
            active_rows.len() as i64,
            table.columns.len() as u16,
            bt.max_leaf_len.max(max_rec_len as u32),
            bt.max_int_len,
            fixed_end,
            bt.min_int_len,
        );
        insert_into_btree_leaf(image, SYS_ROWSETS_OBJ, 0, 1, &rs_rec, |r| {
            i64::from_le_bytes(r[4..12].try_into().unwrap())
        })?;
        let au_rec = encode_sysallocunit(
            auid,
            1,
            rowset_id,
            bt.first_leaf_pid,
            bt.root_pid,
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

        // PK or UQ constraint object + syssingleobjrefs class=93
        if let Some(ct) = clus.constraint_type {
            let c_oid = ids.alloc_object_id();
            let c_rec = encode_sysschobj_constraint(c_oid, nsid, obj_id, &ct, 0, 0, &clus.name);
            insert_sysschobj_indexes(image, &c_rec, nsid, obj_id, c_oid, &clus.name)?;
            insert_syssingleobjref(image, 93, c_oid, 0, 1, 0)?;
        }
        unique_indexes.push((
            1,
            clus.key_col_indices
                .iter()
                .map(|&ci| table.columns[ci].name.to_ascii_lowercase())
                .collect(),
        ));
    } else {
        let heap =
            write_heap_data_pages_with_rids(image, au_obj_id, au_index_id, fixed_end, &encoded_rows)?;
        let extents = heap.extents;
        let data_pids = heap.page_ids;
        row_rids = heap.row_rids;
        image.write_iam_page(iam_pid, au_obj_id, au_index_id, &extents)?;

        let first_data_pid = data_pids[0];
        let pcdata = data_pids.len() as i64;
        let pcused = pcdata + 1;
        let pcreserved = (extents.len() as i64) * 8 + 1;

        insert_sysidxstat(image, obj_id, 0, 0x0008_0001, 0, rowset_id, None)?;
        let rs_rec = encode_sysrowset_full(
            rowset_id,
            obj_id,
            0,
            0x3004_0202,
            active_rows.len() as i64,
            table.columns.len() as u16,
            max_rec_len as u32,
            0,
            fixed_end,
            0,
        );
        insert_into_btree_leaf(image, SYS_ROWSETS_OBJ, 0, 1, &rs_rec, |r| {
            i64::from_le_bytes(r[4..12].try_into().unwrap())
        })?;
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
    }

    // 5. Insert table into sys.sysschobjs (clustered + 3 non-clustered indexes)
    let sch_rec = encode_sysschobj_table(obj_id, nsid, table.columns.len() as u32, &table.name);
    insert_sysschobj_indexes(image, &sch_rec, nsid, 0, obj_id, &table.name)?;

    // 6. Insert columns into sys.syscolpars, DEFAULT constraints, column CHECK constraints, and sys.sysrscols
    let mut col_name_to_colid: HashMap<String, i32> = HashMap::with_capacity(table.columns.len());
    for (i, (col, lay)) in table.columns.iter().zip(&layouts).enumerate() {
        col_name_to_colid.insert(col.name.to_ascii_lowercase(), lay.colid);

        // DEFAULT constraint (if any)
        let dflt_oid = if let Some(ref dexpr) = col.default {
            let oid = ids.alloc_object_id();
            let base = col
                .default_constraint_name
                .clone()
                .unwrap_or_else(|| format!("DF_{}_{}", table.name, col.name));
            let dname = alloc_unique_obj_name(base);
            let drec = encode_sysschobj_constraint(
                oid,
                nsid,
                obj_id,
                b"D ",
                0x0002_0000,
                lay.colid as u32,
                &dname,
            );
            insert_sysschobj_indexes(image, &drec, nsid, obj_id, oid, &dname)?;
            let sql_text = format!("({})", format_expr(dexpr));
            insert_sysobjvalue_sql(image, oid, 0, &sql_text)?;
            oid
        } else {
            0
        };

        // Column-level CHECK constraint (if any)
        if let Some(ref cexpr) = col.check {
            let cid_oid = ids.alloc_object_id();
            let base = col
                .check_constraint_name
                .clone()
                .unwrap_or_else(|| format!("CK_{}_{}", table.name, col.name));
            let cname = alloc_unique_obj_name(base);
            let crec = encode_sysschobj_constraint(
                cid_oid,
                nsid,
                obj_id,
                b"C ",
                0x0012_0000,
                lay.colid as u32,
                &cname,
            );
            insert_sysschobj_indexes(image, &crec, nsid, obj_id, cid_oid, &cname)?;
            let sql_text = format!("({})", format_expr(cexpr));
            insert_sysobjvalue_sql(image, cid_oid, 0, &sql_text)?;
        }

        // IDENTITY(seed, increment) idtval bytes (if any)
        let idtval_owned: Option<Vec<u8>> = col.identity.as_ref().and_then(|ident| {
            let last_val = if active_rows.is_empty() && ident.current == ident.seed {
                None
            } else {
                let extreme = active_rows
                    .iter()
                    .filter_map(|r| r.values.get(i).and_then(|v| v.to_integer_i64()))
                    .reduce(|a, b| if ident.increment >= 0 { a.max(b) } else { a.min(b) });
                Some(extreme.unwrap_or_else(|| ident.current.saturating_sub(ident.increment)))
            };
            encode_identity_idtval(lay.xtype, ident, last_val)
        });

        insert_syscolpar_indexes(
            image,
            obj_id,
            col,
            col.identity.is_some(),
            dflt_oid,
            idtval_owned.as_deref(),
            lay,
        )?;

        // Base table sys.sysrscols entry (ordkey > 0 for clustered key columns)
        let ordkey: u16 = clustered_idx
            .as_ref()
            .and_then(|cl| cl.key_col_indices.iter().position(|&ci| ci == i))
            .map(|p| (p + 1) as u16)
            .unwrap_or(0);
        let nullbit: u32 = if ordkey > 0 {
            ((ordkey as u32) << 16) | ((i + 1) as u32)
        } else {
            (i + 1) as u32
        };
        let internal_offset: i16 = clus_internal_off_by_col.get(&i).copied().unwrap_or(0);
        let maxinrow = if lay.is_max { 8000u16 } else { 0u16 };
        let rsc = encode_sysrscol_full(
            rowset_id,
            lay.colid as u32,
            lay.colid as u32,
            lay.rscols_ti,
            lay.collation_id,
            ordkey,
            maxinrow,
            col.nullable,
            lay.leaf_offset,
            internal_offset,
            nullbit,
            lay.bit_pos,
        );
        insert_into_btree_leaf(image, SYS_RSCOLS_OBJ, 0, 1, &rsc, |r| {
            let rs = i64::from_le_bytes(r[4..12].try_into().unwrap());
            let hbcolid = i32::from_le_bytes(r[16..20].try_into().unwrap());
            (rs, hbcolid)
        })?;
    }

    // 6b. Table-level CHECK constraints
    for (ci, chk) in table.check_constraints.iter().enumerate() {
        let cid_oid = ids.alloc_object_id();
        let base = if chk.name.trim().is_empty() {
            format!("CK_{}_{}", table.name, ci + 1)
        } else {
            chk.name.clone()
        };
        let cname = alloc_unique_obj_name(base);
        let st = 0x0012_0000 | if !chk.enabled { 0x01 } else { 0 };
        let crec = encode_sysschobj_constraint(cid_oid, nsid, obj_id, b"C ", st, 0, &cname);
        insert_sysschobj_indexes(image, &crec, nsid, obj_id, cid_oid, &cname)?;
        let sql_text = format!("({})", format_expr(&chk.expr));
        insert_sysobjvalue_sql(image, cid_oid, 0, &sql_text)?;
    }

    // 7. Insert LOB_DATA (type = 2) into sys.sysallocunits if table has MAX / XML columns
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

    // 8. Build and inject all Non-Clustered B-tree indexes (indid = 2, 3, ...)
    for (nc_pos, nc) in nc_indexes.iter().enumerate() {
        let indid = (nc_pos + 2) as i32;
        let nc_rsid = ids.alloc_rowset_id();
        let (nc_auid, nc_au_obj, nc_au_idx) = ids.alloc_unit_id();

        // Determine locator columns (clustered key columns not already in nc.key_col_indices, OR 8B heap RID)
        let extra_clus_cols: Vec<usize> = match &clustered_idx {
            Some(cl) => cl
                .key_col_indices
                .iter()
                .copied()
                .filter(|ci| !nc.key_col_indices.contains(ci))
                .collect(),
            None => Vec::new(),
        };

        let mut nc_col_specs: Vec<(Option<&ColumnDef>, u16)> = Vec::new();
        for (k, &ci) in nc.key_col_indices.iter().enumerate() {
            nc_col_specs.push((Some(&table.columns[ci]), (k + 1) as u16));
        }
        let mut next_ord = (nc.key_col_indices.len() + 1) as u16;
        if clustered_idx.is_some() {
            for &ci in &extra_clus_cols {
                let ord = if nc.is_unique { 0 } else { let o = next_ord; next_ord += 1; o };
                nc_col_specs.push((Some(&table.columns[ci]), ord));
            }
        } else {
            let ord = if nc.is_unique { 0 } else { next_ord };
            nc_col_specs.push((None, ord));
        }

        let (nc_layouts, nc_pmin) = compute_index_column_layouts(&nc_col_specs);
        // Key-only layouts for internal separator pages (all columns with ordkey > 0)
        let key_only_specs: Vec<(Option<&ColumnDef>, u16)> = nc_col_specs
            .iter()
            .copied()
            .filter(|&(_, ord)| ord > 0)
            .collect();
        let (nc_key_layouts, nc_key_pmin) = compute_index_column_layouts(&key_only_specs);

        // Build leaf entries (all_values, sort_key_values) and sort in SQL Server index order
        let mut raw_entries: Vec<(Vec<Value>, Vec<Value>)> = Vec::with_capacity(active_rows.len());
        for (ri, r) in active_rows.iter().enumerate() {
            let mut vals: Vec<Value> = Vec::with_capacity(nc_col_specs.len());
            for &ci in &nc.key_col_indices {
                vals.push(r.values.get(ci).cloned().unwrap_or(Value::Null));
            }
            if clustered_idx.is_some() {
                for &ci in &extra_clus_cols {
                    vals.push(r.values.get(ci).cloned().unwrap_or(Value::Null));
                }
            } else {
                let (pid, slot) = row_rids[ri];
                vals.push(encode_heap_rid(pid, 1, slot));
            }
            let key_vals: Vec<Value> = vals
                .iter()
                .zip(&nc_col_specs)
                .filter(|(_, &(_, ord))| ord > 0)
                .map(|(v, _)| v.clone())
                .collect();
            raw_entries.push((vals, key_vals));
        }
        raw_entries.sort_by(|(va, _), (vb, _)| {
            for (x, y) in va.iter().zip(vb.iter()) {
                let ord = compare_sql_key_values(x, y);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            std::cmp::Ordering::Equal
        });

        let btree_entries: Vec<(Vec<u8>, Vec<Value>)> = raw_entries
            .into_iter()
            .map(|(vals, key_vals)| {
                let rec = encode_index_leaf_record(&nc_layouts, nc_pmin, &vals);
                (rec, key_vals)
            })
            .collect();

        let (nc_iam_pid, _) = image.alloc_iam_page_slot()?;
        let bt = write_user_btree_pages(
            image,
            nc_au_obj,
            nc_au_idx,
            2, // INDEX leaf pages
            nc_pmin,
            &nc_key_layouts,
            nc_key_pmin,
            &btree_entries,
        )?;
        image.write_iam_page(nc_iam_pid, nc_au_obj, nc_au_idx, &bt.extents)?;

        let nc_status: u32 = match nc.constraint_type {
            Some(ct) if ct == *b"PK" => 0x0008_002B,
            Some(ct) if ct == *b"UQ" => 0x0008_004B,
            _ if nc.is_unique => 0x0008_000B,
            _ => 0x0008_0003,
        };
        insert_sysidxstat(image, obj_id, indid, nc_status, 2, nc_rsid, Some(&nc.name))?;
        for (k, &ci) in nc.key_col_indices.iter().enumerate() {
            insert_sysiscol(image, obj_id, indid, (k + 1) as i32, (ci + 1) as i32)?;
        }

        let rs_status: u32 = (if is_heap { 0x3004_0000 } else { 0x1004_0000 })
            | if nc.is_unique { 0x0046 } else { 0x0042 };
        let rs_rec = encode_sysrowset_full(
            nc_rsid,
            obj_id,
            indid,
            rs_status,
            active_rows.len() as i64,
            nc_layouts.len() as u16,
            bt.max_leaf_len,
            bt.max_int_len,
            nc_pmin,
            bt.min_int_len,
        );
        insert_into_btree_leaf(image, SYS_ROWSETS_OBJ, 0, 1, &rs_rec, |r| {
            i64::from_le_bytes(r[4..12].try_into().unwrap())
        })?;

        let nc_pcused = (bt.total_page_count + 1) as i64;
        let nc_pcreserved = (bt.extents.len() as i64) * 8 + 1;
        let au_rec = encode_sysallocunit(
            nc_auid,
            1,
            nc_rsid,
            bt.first_leaf_pid,
            bt.root_pid,
            nc_iam_pid,
            nc_pcused,
            0,
            nc_pcreserved,
        );
        insert_into_btree_leaf(image, SYS_ALLOCUNITS_OBJ, 0, 1, &au_rec, |r| {
            u64::from_le_bytes(r[4..12].try_into().unwrap())
        })?;
        let au_nc = encode_sysallocunit_nc(nc_rsid, 1, nc_auid);
        insert_into_btree_leaf(image, SYS_ALLOCUNITS_OBJ, 2, 2, &au_nc, |r| {
            let owner = i64::from_le_bytes(r[1..9].try_into().unwrap());
            let typ = r[9];
            let a = u64::from_le_bytes(r[10..18].try_into().unwrap());
            (owner, typ, a)
        })?;

        let mut key_layout_iter = nc_key_layouts.iter();
        for lay in &nc_layouts {
            let internal_offset = if lay.ordkey > 0 {
                key_layout_iter
                    .next()
                    .map(|kl| kl.leaf_offset)
                    .unwrap_or(0)
            } else {
                0
            };
            let rsc = encode_sysrscol_full(
                nc_rsid,
                lay.rscolid,
                lay.rscolid,
                lay.rscols_ti,
                lay.collation_id,
                lay.ordkey,
                0,
                lay.nullable,
                lay.leaf_offset,
                internal_offset,
                lay.nullbit,
                lay.bit_pos,
            );
            insert_into_btree_leaf(image, SYS_RSCOLS_OBJ, 0, 1, &rsc, |r| {
                let rs = i64::from_le_bytes(r[4..12].try_into().unwrap());
                let hbcolid = i32::from_le_bytes(r[16..20].try_into().unwrap());
                (rs, hbcolid)
            })?;
        }

        if let Some(ct) = nc.constraint_type {
            let c_oid = ids.alloc_object_id();
            let c_rec = encode_sysschobj_constraint(c_oid, nsid, obj_id, &ct, 0, 0, &nc.name);
            insert_sysschobj_indexes(image, &c_rec, nsid, obj_id, c_oid, &nc.name)?;
            insert_syssingleobjref(image, 93, c_oid, 0, indid, 0)?;
        }
        if nc.is_unique {
            unique_indexes.push((
                indid,
                nc.key_col_indices
                    .iter()
                    .map(|&ci| table.columns[ci].name.to_ascii_lowercase())
                    .collect(),
            ));
        }
    }

    Ok(InjectedTableInfo {
        obj_id,
        nsid,
        col_name_to_colid,
        unique_indexes,
    })
}

/// Inject a `FOREIGN KEY` constraint (`type = 'F '`) into `sys.sysschobjs` and
/// `sys.syssingleobjrefs` (`class = 27` target table/index, `28` child cols, `29` parent cols).
pub fn inject_foreign_key(
    image: &mut MdfFileImage,
    ids: &mut CatalogIdAllocator,
    child: &InjectedTableInfo,
    parent: &InjectedTableInfo,
    fk: &ForeignKeyDef,
    used_schema_obj_names: &mut std::collections::HashSet<(i32, String)>,
) -> Result<Option<i32>, String> {
    if fk.columns.is_empty() || fk.columns.len() != fk.referenced_columns.len() {
        return Ok(None);
    }
    let child_colids: Vec<i32> = fk
        .columns
        .iter()
        .filter_map(|c| child.col_name_to_colid.get(&c.to_ascii_lowercase()).copied())
        .collect();
    let parent_colids: Vec<i32> = fk
        .referenced_columns
        .iter()
        .filter_map(|c| parent.col_name_to_colid.get(&c.to_ascii_lowercase()).copied())
        .collect();
    if child_colids.len() != fk.columns.len() || parent_colids.len() != fk.referenced_columns.len() {
        return Ok(None);
    }

    // Find matching unique/PK index on parent table (required by SQL Server DBCC CHECKCATALOG)
    let ref_lower: Vec<String> = fk
        .referenced_columns
        .iter()
        .map(|c| c.to_ascii_lowercase())
        .collect();
    let Some((parent_key_indid, _)) = parent
        .unique_indexes
        .iter()
        .find(|(_, cols)| cols == &ref_lower)
    else {
        return Ok(None);
    };

    let fk_oid = ids.alloc_object_id();
    let fk_name = if used_schema_obj_names.insert((child.nsid, fk.name.to_ascii_lowercase())) {
        fk.name.clone()
    } else {
        let mut n = 2u32;
        loop {
            let cand = format!("{}_{}", fk.name, n);
            if used_schema_obj_names.insert((child.nsid, cand.to_ascii_lowercase())) {
                break cand;
            }
            n += 1;
        }
    };
    let status = encode_fk_status(&fk.on_delete, &fk.on_update, fk.enabled);
    let intprop = if child_colids.len() == 1 {
        child_colids[0] as u32
    } else {
        0
    };
    let fk_rec =
        encode_sysschobj_constraint(fk_oid, child.nsid, child.obj_id, b"F ", status, intprop, &fk_name);
    insert_sysschobj_indexes(image, &fk_rec, child.nsid, child.obj_id, fk_oid, &fk_name)?;

    // class=27: FK -> (parent_table, parent_key_indid)
    insert_syssingleobjref(image, 27, fk_oid, 0, parent.obj_id, *parent_key_indid)?;
    // class=28: FK col ordinal -> (child_table, child_colid)
    // class=29: FK col ordinal -> (parent_table, parent_colid)
    for (ord0, (&ccid, &pcid)) in child_colids.iter().zip(&parent_colids).enumerate() {
        let ord = (ord0 + 1) as i32;
        insert_syssingleobjref(image, 28, fk_oid, ord, child.obj_id, ccid)?;
        insert_syssingleobjref(image, 29, fk_oid, ord, parent.obj_id, pcid)?;
    }

    Ok(Some(fk_oid))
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

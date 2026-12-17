//! Clean-room SQL Server 8KB B-tree (clustered & non-clustered) leaf/internal page builder.
//!
//! Packs sorted SQL Server records into doubly-linked leaf pages (`level = 0`), optionally
//! builds a level-1 internal root page (`level = 1`, `page_type = 2`) when records span
//! multiple leaves, allocates uniform extents + an IAM page (`page_type = 10`), and returns
//! the exact allocation metadata (`pgfirst`, `pgroot`, `pgfirstiam`, `pcused`, `pcdata`,
//! `pcreserved`) needed by `sys.sysallocunits`.

use super::mdf::{MDF_HEADER_SIZE, MDF_PAGE_SIZE};
use super::mdf_alloc::{pfs_fullness_code, MdfFileImage, PFS_ALLOCATED_UNIFORM};
use super::mdf_checksum::{
    apply_mdf_page_checksum, write_mdf_page_header, MdfPageHeaderSpec, MDF_FLAG_CHECKSUM,
};

/// Result of writing a B-tree (or single-page heap) into an [`MdfFileImage`].
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct BTreeAllocResult {
    pub pg_first: u32,
    pub pg_root: u32,
    pub pg_first_iam: u32,
    pub pc_used: i64,
    pub pc_data: i64,
    pub pc_reserved: i64,
    pub row_count: i64,
}

/// Build an internal (non-leaf) B-tree index record pointing to child page `(child_pid, file_id=1)`.
/// Format: `[status_a = 0x06] + [key_bytes] + [child_pid: u32 LE] + [file_id = 1: u16 LE]`.
pub fn encode_internal_child_record(key_bytes: &[u8], child_pid: u32) -> Vec<u8> {
    let mut rec = Vec::with_capacity(1 + key_bytes.len() + 6);
    rec.push(0x06);
    rec.extend_from_slice(key_bytes);
    rec.extend_from_slice(&child_pid.to_le_bytes());
    rec.extend_from_slice(&1u16.to_le_bytes());
    rec
}

/// Write a complete B-tree (leaf pages + optional level-1 root page + IAM page) for
/// pre-sorted `records` into `image`.
///
/// - `leaf_page_type`: `1` for clustered/data leaf pages, `2` for non-clustered index leaf pages.
/// - `key_extractor`: extracts the fixed-width internal separator key bytes from a leaf record
///   (only invoked when `records` span > 1 leaf page).
/// - `internal_key_len`: exact byte width of separator key bytes (slot 0 on root uses all zeros).
#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub fn write_btree_index<F>(
    image: &mut MdfFileImage,
    au_obj_id: u32,
    au_index_id: u16,
    leaf_page_type: u8,
    leaf_pminlen: u16,
    records: &[Vec<u8>],
    internal_key_len: usize,
    key_extractor: F,
) -> Result<BTreeAllocResult, String>
where
    F: Fn(&[u8]) -> Vec<u8>,
{
    let mut extents: Vec<u32> = Vec::new();
    let mut remaining_in_ext: Vec<u32> = Vec::new();

    let mut alloc_page = |img: &mut MdfFileImage| -> Result<u32, String> {
        if let Some(pid) = remaining_in_ext.pop() {
            return Ok(pid);
        }
        let ext = img.alloc_uniform_extent()?;
        extents.push(ext);
        let base = ext * 8;
        for p in (base + 1..base + 8).rev() {
            remaining_in_ext.push(p);
        }
        Ok(base)
    };

    // 1. Partition sorted records into leaf page batches (keeping headroom for future inserts)
    const MAX_LEAF_PAYLOAD: usize = MDF_PAGE_SIZE - MDF_HEADER_SIZE - 64;
    let mut leaf_batches: Vec<Vec<&[u8]>> = Vec::new();
    let mut cur_batch: Vec<&[u8]> = Vec::new();
    let mut cur_bytes: usize = 0;

    for rec in records {
        let need = rec.len() + 2;
        if !cur_batch.is_empty() && cur_bytes + need > MAX_LEAF_PAYLOAD {
            leaf_batches.push(std::mem::take(&mut cur_batch));
            cur_bytes = 0;
        }
        cur_batch.push(rec.as_slice());
        cur_bytes += need;
    }
    // Always allocate at least 1 leaf page
    leaf_batches.push(cur_batch);

    // 2. Allocate page IDs for all leaf pages
    let mut leaf_pids: Vec<u32> = Vec::with_capacity(leaf_batches.len());
    for _ in 0..leaf_batches.len() {
        leaf_pids.push(alloc_page(image)?);
    }

    // 3. Write doubly-linked leaf pages
    for (idx, batch) in leaf_batches.iter().enumerate() {
        let pid = leaf_pids[idx];
        let prev_pid = if idx > 0 { leaf_pids[idx - 1] } else { 0 };
        let prev_fid = if idx > 0 { 1u16 } else { 0u16 };
        let next_pid = if idx + 1 < leaf_pids.len() {
            leaf_pids[idx + 1]
        } else {
            0
        };
        let next_fid = if idx + 1 < leaf_pids.len() {
            1u16
        } else {
            0u16
        };

        let mut page = [0u8; MDF_PAGE_SIZE];
        let mut cursor = MDF_HEADER_SIZE;
        let mut slots: Vec<u16> = Vec::with_capacity(batch.len());
        for rec in batch {
            page[cursor..cursor + rec.len()].copy_from_slice(rec);
            slots.push(cursor as u16);
            cursor += rec.len();
        }
        let slot_bytes = slots.len() * 2;
        let free_cnt = (MDF_PAGE_SIZE - cursor - slot_bytes) as u16;
        write_mdf_page_header(
            &mut page,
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
                slot_cnt: slots.len() as u16,
                obj_id: au_obj_id,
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
        apply_mdf_page_checksum(&mut page);
        image.pages[pid as usize] = page;
        let used = (cursor - MDF_HEADER_SIZE) + slot_bytes;
        image.set_pfs_byte(pid as usize, PFS_ALLOCATED_UNIFORM | pfs_fullness_code(used));
    }

    // 4. If > 1 leaf page, build a level-1 internal root page (page_type = 2, level = 1)
    let (pg_root, root_count) = if leaf_pids.len() == 1 {
        (leaf_pids[0], 0i64)
    } else {
        let root_pid = alloc_page(image)?;
        let mut root_page = [0u8; MDF_PAGE_SIZE];
        let mut cursor = MDF_HEADER_SIZE;
        let mut slots: Vec<u16> = Vec::with_capacity(leaf_pids.len());
        let internal_pminlen = (1 + internal_key_len + 6) as u16;

        for (i, &child_pid) in leaf_pids.iter().enumerate() {
            let key_bytes = if i == 0 {
                vec![0u8; internal_key_len]
            } else {
                let first_rec = leaf_batches[i]
                    .first()
                    .ok_or_else(|| "Empty non-first B-tree leaf batch".to_string())?;
                key_extractor(first_rec)
            };
            let irec = encode_internal_child_record(&key_bytes, child_pid);
            if cursor + irec.len() + (slots.len() + 1) * 2 > MDF_PAGE_SIZE {
                return Err(format!(
                    "B-tree root page overflow for obj={au_obj_id} idx={au_index_id} ({} leaves)",
                    leaf_pids.len()
                ));
            }
            root_page[cursor..cursor + irec.len()].copy_from_slice(&irec);
            slots.push(cursor as u16);
            cursor += irec.len();
        }

        let slot_bytes = slots.len() * 2;
        let free_cnt = (MDF_PAGE_SIZE - cursor - slot_bytes) as u16;
        write_mdf_page_header(
            &mut root_page,
            &MdfPageHeaderSpec {
                page_type: 2, // INDEX_PAGE
                type_flag_bits: 0,
                level: 1,
                flag_bits: 0x8000 | MDF_FLAG_CHECKSUM,
                index_id: au_index_id,
                pminlen: internal_pminlen,
                slot_cnt: slots.len() as u16,
                obj_id: au_obj_id,
                free_cnt,
                free_data: cursor as u16,
                page_id: root_pid,
                file_id: 1,
                ..Default::default()
            },
        );
        for (i, &off) in slots.iter().enumerate() {
            let sp = MDF_PAGE_SIZE - 2 * (i + 1);
            root_page[sp..sp + 2].copy_from_slice(&off.to_le_bytes());
        }
        apply_mdf_page_checksum(&mut root_page);
        image.pages[root_pid as usize] = root_page;
        let used = (cursor - MDF_HEADER_SIZE) + slot_bytes;
        image.set_pfs_byte(
            root_pid as usize,
            PFS_ALLOCATED_UNIFORM | pfs_fullness_code(used),
        );
        (root_pid, 1i64)
    };

    // 5. Allocate IAM page owning all uniform extents used by this B-tree
    let (iam_pid, _) = image.alloc_iam_page_slot()?;
    image.write_iam_page(iam_pid, au_obj_id, au_index_id, &extents)?;

    let pc_data = if leaf_page_type == 1 {
        leaf_pids.len() as i64
    } else {
        0
    };
    let pc_used = (leaf_pids.len() as i64) + root_count + 1; // leaves + optional root + IAM
    let pc_reserved = (extents.len() as i64) * 8 + 1;

    Ok(BTreeAllocResult {
        pg_first: leaf_pids[0],
        pg_root,
        pg_first_iam: iam_pid,
        pc_used,
        pc_data,
        pc_reserved,
        row_count: records.len() as i64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::script::procedural::mdf_alloc::EXTENT_BITMAP_OFFSET;
    use crate::executor::script::procedural::mdf_checksum::verify_mdf_page_checksum;

    #[test]
    fn write_btree_index_single_and_multi_leaf_with_root() {
        let mut raw = vec![0u8; 16 * MDF_PAGE_SIZE];
        for ext in 2..128usize {
            raw[2 * MDF_PAGE_SIZE + EXTENT_BITMAP_OFFSET + ext / 8] |= 1u8 << (ext % 8);
        }
        let mut img = MdfFileImage::from_contiguous_bytes(&raw, 1024).expect("img");

        // 200 records of 64 bytes (~12.8KB) -> spans 2 leaf pages + 1 level-1 root page
        let mut recs = Vec::new();
        for i in 0..200i32 {
            let mut r = vec![0u8; 64];
            r[0] = 0x10;
            r[2..4].copy_from_slice(&60u16.to_le_bytes());
            r[4..8].copy_from_slice(&i.to_le_bytes());
            recs.push(r);
        }

        let res = write_btree_index(&mut img, 34, 1, 1, 60, &recs, 4, |r| r[4..8].to_vec())
            .expect("write btree");
        assert_eq!(res.pc_data, 2);
        assert_eq!(res.pc_used, 4); // 2 leaves + 1 root + 1 IAM
        assert_ne!(res.pg_first, res.pg_root);
        assert!(verify_mdf_page_checksum(&img.pages[res.pg_first as usize]));
        assert!(verify_mdf_page_checksum(&img.pages[res.pg_root as usize]));
        assert!(verify_mdf_page_checksum(&img.pages[res.pg_first_iam as usize]));

        // Verify root page level = 1 and 2 child pointers
        let root = &img.pages[res.pg_root as usize];
        assert_eq!(root[1], 2);
        assert_eq!(root[3], 1);
        assert_eq!(u16::from_le_bytes([root[22], root[23]]), 2);
    }

    #[test]
    fn encode_internal_child_record_produces_exact_sql_server_wire_layout() {
        let key = [0x11, 0x22, 0x33, 0x44];
        let rec = encode_internal_child_record(&key, 0x0000_0042);
        assert_eq!(rec.len(), 1 + 4 + 6);
        assert_eq!(rec[0], 0x06); // INDEX_RECORD
        assert_eq!(&rec[1..5], &key);
        assert_eq!(u32::from_le_bytes(rec[5..9].try_into().unwrap()), 0x42);
        assert_eq!(u16::from_le_bytes(rec[9..11].try_into().unwrap()), 1); // file_id = 1
    }
}

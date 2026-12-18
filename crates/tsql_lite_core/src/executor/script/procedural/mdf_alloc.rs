//! Clean-room SQL Server 8KB MDF page & extent allocator (`GAM`, `SGAM`, `PFS`, `IAM`).
//!
//! Manages page allocation inside a primary data file (`file_id = 1`) while keeping
//! `PFS` (page 1), `GAM` (page 2), `SGAM` (page 3), and per-allocation-unit `IAM`
//! pages (type 10) consistent with `DBCC CHECKDB`.

use super::mdf::{MDF_HEADER_SIZE, MDF_PAGE_SIZE};
use super::mdf_checksum::{
    apply_mdf_page_checksum, write_mdf_page_header, MdfPageHeaderSpec, MDF_FLAG_CHECKSUM,
};

/// Offset inside a PFS page where the 8088-byte per-page status array starts.
pub const PFS_ARRAY_OFFSET: usize = 100;
/// Number of pages tracked by each SQL Server PFS page (`1, 8088, 16176, ...`).
pub const PFS_INTERVAL: usize = 8088;
/// Maximum pages covered by a single SQL Server GAM interval (~3.994 GiB = 63,904 extents x 8 pages).
pub const MAX_SINGLE_GAM_PAGES: usize = 511_232;
/// Offset inside a GAM/SGAM/IAM page where the extent allocation bitmap starts (slot 1 + 4B header).
pub const EXTENT_BITMAP_OFFSET: usize = 194;

/// Pure function: map a `page_id` to `(pfs_page_id, index_within_pfs_array)`.
/// Interval 0 (`0..8088`) uses Page `1`; interval `k >= 1` uses Page `k * 8088`.
pub fn pfs_page_and_index(page_id: usize) -> (usize, usize) {
    if page_id < PFS_INTERVAL {
        (1, page_id)
    } else {
        let interval_start = (page_id / PFS_INTERVAL) * PFS_INTERVAL;
        (interval_start, page_id - interval_start)
    }
}

/// Pure function: returns `true` if uniform extent `ext` (`pages ext*8 .. ext*8+8`)
/// begins with a secondary PFS page (`8088, 16176, ...` i.e. `ext > 0 && ext % 1011 == 0`).
pub fn extent_contains_pfs_page(ext: usize) -> bool {
    const EXTENTS_PER_PFS: usize = PFS_INTERVAL / 8; // 1011
    ext > 0 && ext.is_multiple_of(EXTENTS_PER_PFS)
}

/// Pure function: synthesize a valid, checksummed secondary SQL Server PFS page (`page_type = 11`)
/// at `pfs_page_id` (`8088, 16176, ...`) with its own slot (`index 0`) marked allocated (`0x40`).
pub fn build_pfs_page(pfs_page_id: u32) -> [u8; MDF_PAGE_SIZE] {
    let mut page = [0u8; MDF_PAGE_SIZE];
    write_mdf_page_header(
        &mut page,
        &MdfPageHeaderSpec {
            page_type: 11,
            type_flag_bits: 1,
            flag_bits: MDF_FLAG_CHECKSUM,
            pminlen: 0,
            slot_cnt: 1,
            obj_id: 99,
            free_cnt: 2,
            free_data: 8188,
            page_id: pfs_page_id,
            file_id: 1,
            ..Default::default()
        },
    );
    page[0x60..0x64].copy_from_slice(&[0x00, 0x00, 0x9C, 0x1F]);
    page[8190..8192].copy_from_slice(&0x0060u16.to_le_bytes());
    page[PFS_ARRAY_OFFSET] = PFS_ALLOCATED_UNIFORM;
    apply_mdf_page_checksum(&mut page);
    page
}

/// PFS byte flags for an allocated page in a uniform extent.
pub const PFS_ALLOCATED_UNIFORM: u8 = 0x40;
/// PFS byte flags for an allocated IAM page in a mixed extent (`ALLOCATED | MIXED | IAM`).
pub const PFS_ALLOCATED_MIXED_IAM: u8 = 0x70;
/// PFS byte flags for an allocated IAM page in a uniform extent (`ALLOCATED | IAM`).
#[allow(dead_code)]
pub const PFS_ALLOCATED_UNIFORM_IAM: u8 = 0x50;

/// Compute the 3-bit PFS fullness code (0..=4) from bytes used on a data/LOB page.
pub fn pfs_fullness_code(bytes_used: usize) -> u8 {
    let pct = (bytes_used * 100) / (MDF_PAGE_SIZE - MDF_HEADER_SIZE);
    match pct {
        0 => 0,
        1..=50 => 1,
        51..=80 => 2,
        81..=95 => 3,
        _ => 4,
    }
}

/// Mutable image of a primary MDF file (`file_id = 1`) as contiguous 8KB pages (`page_id = 0..len`),
/// supporting extent allocation, IAM page creation, and checksum finalization.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct MdfFileImage {
    pub pages: Vec<[u8; MDF_PAGE_SIZE]>,
    /// Next extent index to check when allocating a new uniform extent from GAM.
    next_extent_hint: usize,
    /// Maximum total pages backed by the file (e.g. 1024 pages = 8 MiB).
    pub max_file_pages: usize,
}

#[allow(dead_code)]
impl MdfFileImage {
    /// Wrap a contiguous 8KB-aligned byte vector (`pages 0..N`) from an existing MDF stream.
    pub fn from_contiguous_bytes(bytes: &[u8], max_file_pages: usize) -> Result<Self, String> {
        if !bytes.len().is_multiple_of(MDF_PAGE_SIZE) || bytes.len() < 10 * MDF_PAGE_SIZE {
            return Err(format!(
                "MDF byte buffer length {} is not a valid multiple of 8192 (min 10 pages)",
                bytes.len()
            ));
        }
        let mut pages = Vec::with_capacity(bytes.len() / MDF_PAGE_SIZE);
        for chunk in bytes.as_chunks::<MDF_PAGE_SIZE>().0 {
            pages.push(*chunk);
        }
        Ok(Self {
            pages,
            next_extent_hint: 2,
            max_file_pages,
        })
    }

    /// Ensure `self.pages` is extended (in 8-page uniform extents) to include `page_id`,
    /// initializing any secondary PFS pages (`8088, 16176, ...`) crossed during growth.
    pub fn ensure_page_capacity(&mut self, page_id: usize) -> Result<(), String> {
        let needed_extents = (page_id / 8) + 1;
        let needed_pages = needed_extents * 8;
        if needed_pages > self.max_file_pages {
            return Err(format!(
                "MDF file exceeded {} pages (requested page {})",
                self.max_file_pages, page_id
            ));
        }
        if self.pages.len() < needed_pages {
            let old_len = self.pages.len();
            self.pages.resize(needed_pages, [0u8; MDF_PAGE_SIZE]);
            let mut pfs_pid = old_len.div_ceil(PFS_INTERVAL).max(1) * PFS_INTERVAL;
            while pfs_pid < needed_pages {
                if self.pages[pfs_pid][0] == 0 {
                    self.pages[pfs_pid] = build_pfs_page(pfs_pid as u32);
                }
                pfs_pid += PFS_INTERVAL;
            }
        }
        Ok(())
    }

    /// Ensure all secondary PFS pages (`8088, 16176, ...`) within `max_file_pages` exist and
    /// are initialized so SQL Server `RESTORE DATABASE` sees every PFS page for the declared file size.
    pub fn ensure_all_pfs_pages(&mut self) -> Result<(), String> {
        let mut pfs_pid = PFS_INTERVAL;
        while pfs_pid < self.max_file_pages {
            self.ensure_page_capacity(pfs_pid)?;
            if self.pages[pfs_pid][0] == 0 {
                self.pages[pfs_pid] = build_pfs_page(pfs_pid as u32);
            }
            pfs_pid += PFS_INTERVAL;
        }
        Ok(())
    }

    fn gam_bit(&self, extent_id: usize) -> bool {
        let byte_off = EXTENT_BITMAP_OFFSET + extent_id / 8;
        let bit = extent_id % 8;
        (self.pages[2][byte_off] & (1u8 << bit)) != 0
    }

    fn set_gam_allocated(&mut self, extent_id: usize) {
        let byte_off = EXTENT_BITMAP_OFFSET + extent_id / 8;
        let bit = extent_id % 8;
        self.pages[2][byte_off] &= !(1u8 << bit);
        apply_mdf_page_checksum(&mut self.pages[2]);
    }

    fn sgam_bit(&self, extent_id: usize) -> bool {
        let byte_off = EXTENT_BITMAP_OFFSET + extent_id / 8;
        let bit = extent_id % 8;
        (self.pages[3][byte_off] & (1u8 << bit)) != 0
    }

    fn clear_sgam_bit(&mut self, extent_id: usize) {
        let byte_off = EXTENT_BITMAP_OFFSET + extent_id / 8;
        let bit = extent_id % 8;
        self.pages[3][byte_off] &= !(1u8 << bit);
        apply_mdf_page_checksum(&mut self.pages[3]);
    }

    fn set_sgam_bit(&mut self, extent_id: usize) {
        let byte_off = EXTENT_BITMAP_OFFSET + extent_id / 8;
        let bit = extent_id % 8;
        self.pages[3][byte_off] |= 1u8 << bit;
        apply_mdf_page_checksum(&mut self.pages[3]);
    }

    /// Read the PFS status byte for `page_id` across any 8088-page PFS interval.
    pub fn pfs_byte(&self, page_id: usize) -> u8 {
        let (pfs_pid, idx) = pfs_page_and_index(page_id);
        self.pages
            .get(pfs_pid)
            .map(|pg| pg[PFS_ARRAY_OFFSET + idx])
            .unwrap_or(0)
    }

    /// Update the PFS status byte for `page_id` across any 8088-page PFS interval
    /// and refresh that PFS page's checksum if enabled.
    pub fn set_pfs_byte(&mut self, page_id: usize, val: u8) {
        let (pfs_pid, idx) = pfs_page_and_index(page_id);
        if pfs_pid >= self.pages.len() {
            return;
        }
        if pfs_pid >= PFS_INTERVAL && self.pages[pfs_pid][0] == 0 {
            self.pages[pfs_pid] = build_pfs_page(pfs_pid as u32);
        }
        self.pages[pfs_pid][PFS_ARRAY_OFFSET + idx] = val;
        let flags = u16::from_le_bytes([self.pages[pfs_pid][4], self.pages[pfs_pid][5]]);
        if (flags & MDF_FLAG_CHECKSUM) != 0 {
            apply_mdf_page_checksum(&mut self.pages[pfs_pid]);
        }
    }

    /// Allocate a specific 8-page uniform extent (e.g. extent 4 = page 32 for `sys.sysfiles1`).
    pub fn alloc_specific_uniform_extent(&mut self, ext: usize) -> Result<u32, String> {
        if extent_contains_pfs_page(ext) {
            return Err(format!("Extent {ext} holds a secondary PFS page and cannot be allocated"));
        }
        if !self.gam_bit(ext) {
            return Err(format!("Uniform extent {ext} is already allocated in GAM"));
        }
        self.ensure_page_capacity(ext * 8 + 7)?;
        self.set_gam_allocated(ext);
        Ok(ext as u32)
    }

    /// Allocate a fresh 8-page uniform extent (`extent_id`, first `page_id = extent_id * 8`)
    /// from the GAM bitmap (`bit == 1` means free -> flipped to `0`), automatically skipping
    /// extents that begin with secondary PFS pages (`8088, 16176, ...`).
    pub fn alloc_uniform_extent(&mut self) -> Result<u32, String> {
        let max_extents = self.max_file_pages / 8;
        for ext in self.next_extent_hint..max_extents {
            if extent_contains_pfs_page(ext) {
                continue;
            }
            if self.gam_bit(ext) {
                self.ensure_page_capacity(ext * 8 + 7)?;
                self.set_gam_allocated(ext);
                self.next_extent_hint = ext + 1;
                return Ok(ext as u32);
            }
        }
        Err("No free uniform extents left in GAM".to_string())
    }

    /// Allocate one page for an IAM page (preferring an existing free slot inside a mixed
    /// extent tracked by SGAM, otherwise converting a fresh uniform extent into a mixed extent).
    /// Returns `(page_id, is_mixed_extent)`.
    pub fn alloc_iam_page_slot(&mut self) -> Result<(u32, bool), String> {
        let max_extents = self.max_file_pages / 8;
        for ext in 1..max_extents {
            if self.sgam_bit(ext) {
                for off in 0..8usize {
                    let pid = ext * 8 + off;
                    if self.pfs_byte(pid) == 0 {
                        self.ensure_page_capacity(pid)?;
                        self.set_pfs_byte(pid, PFS_ALLOCATED_MIXED_IAM);
                        // If all 8 pages in this mixed extent are now allocated, clear SGAM bit.
                        let any_free = (0..8).any(|i| self.pfs_byte(ext * 8 + i) == 0);
                        if !any_free {
                            self.clear_sgam_bit(ext);
                        }
                        return Ok((pid as u32, true));
                    }
                }
            }
        }
        // Fallback: allocate a new extent, mark it mixed in SGAM, and take its first page.
        let ext = self.alloc_uniform_extent()? as usize;
        self.set_sgam_bit(ext);
        let pid = ext * 8;
        self.set_pfs_byte(pid, PFS_ALLOCATED_MIXED_IAM);
        Ok((pid as u32, true))
    }

    /// Build and write a SQL Server IAM page (`page_type = 10`) at `iam_page_id`,
    /// owning the given uniform `extents` for `(obj_id, index_id)`.
    pub fn write_iam_page(
        &mut self,
        iam_page_id: u32,
        obj_id: u32,
        index_id: u16,
        extents: &[u32],
    ) -> Result<(), String> {
        self.ensure_page_capacity(iam_page_id as usize)?;
        let mut page = [0u8; MDF_PAGE_SIZE];
        write_mdf_page_header(
            &mut page,
            &MdfPageHeaderSpec {
                page_type: 10, // IAM_PAGE
                type_flag_bits: 0,
                level: 0,
                flag_bits: 0x0200, // CHECKSUM
                index_id,
                pminlen: 90,
                slot_cnt: 2,
                obj_id,
                free_cnt: 6,
                free_data: 8182,
                page_id: iam_page_id,
                file_id: 1,
                ..Default::default()
            },
        );

        // Slot 0 @ 0x60 (94 bytes): IAMHeader record (status_a=0, fixed_end=94, start_pg=(file=1, page=0))
        page[0x60..0x64].copy_from_slice(&[0x00, 0x00, 0x5E, 0x00]);
        // start_pg file_id = 1 at record offset 0x2C (page offset 0x8C)
        page[0x60 + 0x2C..0x60 + 0x2E].copy_from_slice(&1u16.to_le_bytes());

        // Slot 1 @ 0xBE (7992 bytes): extent bitmap record (status_a=0, fixed_end=0x1F38)
        page[0xBE..0xC2].copy_from_slice(&[0x00, 0x00, 0x38, 0x1F]);
        for &ext in extents {
            let byte_off = EXTENT_BITMAP_OFFSET + (ext as usize) / 8;
            let bit = (ext as usize) % 8;
            if byte_off < MDF_PAGE_SIZE - 4 {
                page[byte_off] |= 1u8 << bit;
            }
        }

        // Slot array at end of page (slot 0 = 0x0060, slot 1 = 0x00BE)
        page[MDF_PAGE_SIZE - 2..MDF_PAGE_SIZE].copy_from_slice(&0x0060u16.to_le_bytes());
        page[MDF_PAGE_SIZE - 4..MDF_PAGE_SIZE - 2].copy_from_slice(&0x00BEu16.to_le_bytes());

        apply_mdf_page_checksum(&mut page);
        self.pages[iam_page_id as usize] = page;
        Ok(())
    }

    /// Flatten all 8KB pages into a contiguous byte vector ready for `MTF` `MQDA`.
    pub fn to_contiguous_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.pages.len() * MDF_PAGE_SIZE);
        for pg in &self.pages {
            out.extend_from_slice(pg);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::script::procedural::mdf_checksum::verify_mdf_page_checksum;

    fn make_minimal_image() -> MdfFileImage {
        let mut pages = vec![[0u8; MDF_PAGE_SIZE]; 16];
        // Mark extents 2..127 as FREE (1) in GAM page 2
        for ext in 2..128usize {
            pages[2][EXTENT_BITMAP_OFFSET + ext / 8] |= 1u8 << (ext % 8);
        }
        apply_mdf_page_checksum(&mut pages[2]);
        // Mark extent 1 (pages 8..15) as mixed in SGAM page 3, with page 10 free in PFS
        pages[3][EXTENT_BITMAP_OFFSET] |= 1u8 << 1;
        apply_mdf_page_checksum(&mut pages[3]);
        for p in 0..10 {
            pages[1][PFS_ARRAY_OFFSET + p] = 0x40;
        }
        MdfFileImage {
            pages,
            next_extent_hint: 2,
            max_file_pages: 1024,
        }
    }

    #[test]
    fn alloc_uniform_extent_and_iam_updates_gam_sgam_pfs_and_checksums() {
        let mut img = make_minimal_image();
        let (iam_pid, is_mixed) = img.alloc_iam_page_slot().expect("alloc iam");
        assert_eq!(iam_pid, 10);
        assert!(is_mixed);
        assert_eq!(img.pfs_byte(10), PFS_ALLOCATED_MIXED_IAM);

        let ext = img.alloc_uniform_extent().expect("alloc uniform extent");
        assert_eq!(ext, 2);
        assert!(!img.gam_bit(2), "GAM bit should be 0 (allocated)");
        assert!(verify_mdf_page_checksum(&img.pages[2]));

        img.write_iam_page(iam_pid, 222, 256, &[ext])
            .expect("write iam");
        assert!(verify_mdf_page_checksum(&img.pages[iam_pid as usize]));
        assert_ne!(img.pages[iam_pid as usize][EXTENT_BITMAP_OFFSET] & (1 << 2), 0);
    }

    #[test]
    fn alloc_specific_uniform_extent_reserves_extent_and_skips_in_sequential_alloc() {
        let mut img = make_minimal_image();
        assert_eq!(img.alloc_specific_uniform_extent(4).unwrap(), 4);
        assert!(!img.gam_bit(4), "extent 4 should be marked allocated in GAM");
        // Re-allocating the same extent must fail
        assert!(img.alloc_specific_uniform_extent(4).is_err());

        // Sequential allocator must allocate 2, 3, then skip 4 and allocate 5
        assert_eq!(img.alloc_uniform_extent().unwrap(), 2);
        assert_eq!(img.alloc_uniform_extent().unwrap(), 3);
        assert_eq!(img.alloc_uniform_extent().unwrap(), 5);
    }

    #[test]
    fn pfs_fullness_code_boundaries_match_sql_server_thresholds() {
        assert_eq!(pfs_fullness_code(0), 0);
        assert_eq!(pfs_fullness_code(4000), 1); // 1-50%
        assert_eq!(pfs_fullness_code(5000), 2); // 51-80%
        assert_eq!(pfs_fullness_code(7000), 3); // 81-95%
        assert_eq!(pfs_fullness_code(8000), 4); // 96-100%
    }

    #[test]
    fn multi_pfs_intervals_route_and_skip_secondary_pfs_extents() {
        assert_eq!(pfs_page_and_index(0), (1, 0));
        assert_eq!(pfs_page_and_index(8087), (1, 8087));
        assert_eq!(pfs_page_and_index(8088), (8088, 0));
        assert_eq!(pfs_page_and_index(8100), (8088, 12));
        assert_eq!(pfs_page_and_index(16176), (16176, 0));
        assert!(!extent_contains_pfs_page(0));
        assert!(!extent_contains_pfs_page(1010));
        assert!(extent_contains_pfs_page(1011)); // page 8088
        assert!(!extent_contains_pfs_page(1012));
        assert!(extent_contains_pfs_page(2022)); // page 16176

        let mut pages = vec![[0u8; MDF_PAGE_SIZE]; 16];
        pages[2][EXTENT_BITMAP_OFFSET..8182].fill(0xFF);
        pages[2][EXTENT_BITMAP_OFFSET] &= !0x03;
        apply_mdf_page_checksum(&mut pages[2]);
        let mut img = MdfFileImage {
            pages,
            next_extent_hint: 1010,
            max_file_pages: 10_000,
        };

        // Extent 1010 allocates normally, 1011 (page 8088) is skipped, 1012 allocates!
        assert_eq!(img.alloc_uniform_extent().unwrap(), 1010);
        assert_eq!(img.alloc_uniform_extent().unwrap(), 1012);
        // Secondary PFS page 8088 must be initialized, checksum-valid, and mark itself allocated
        assert_eq!(img.pages[8088][0], 1);
        assert_eq!(img.pages[8088][1], 11);
        assert!(verify_mdf_page_checksum(&img.pages[8088]));
        assert_eq!(img.pfs_byte(8088), PFS_ALLOCATED_UNIFORM);

        // Writing PFS byte for page 8096 (extent 1012) routes into page 8088 and keeps checksum valid
        img.set_pfs_byte(8096, PFS_ALLOCATED_UNIFORM | 2);
        assert_eq!(img.pfs_byte(8096), PFS_ALLOCATED_UNIFORM | 2);
        assert!(verify_mdf_page_checksum(&img.pages[8088]));
    }
}

//! Clean-room SQL Server 8KB MDF page checksum (`m_tornBits`) and header serializer.
//!
//! SQL Server computes a 32-bit page checksum across the 16 x 512-byte sectors of an
//! 8192-byte page: for each sector `s` in `0..16`, all 128 little-endian `u32` words
//! are XORed (treating `m_tornBits` at byte offset `0x3C` as zero), rotated left by
//! `15 - s` bits, and XORed into the final checksum.

use super::mdf::{MDF_HEADER_SIZE, MDF_PAGE_SIZE};

/// Byte offset of `m_flagBits` (`u16`) in an 8KB SQL Server MDF page header.
pub const MDF_FLAG_BITS_OFFSET: usize = 4;

/// Byte offset of `m_tornBits` (`u32`, checksum when `0x0200` flag is set) in an MDF page header.
pub const MDF_TORN_BITS_OFFSET: usize = 60;

/// `m_flagBits` mask indicating that `m_tornBits` holds a 32-bit page checksum.
pub const MDF_FLAG_CHECKSUM: u16 = 0x0200;

/// Compute the SQL Server 32-bit page checksum for an 8192-byte MDF page.
pub fn compute_mdf_page_checksum(page: &[u8; MDF_PAGE_SIZE]) -> u32 {
    let mut total: u32 = 0;
    for sector in 0..16usize {
        let mut acc: u32 = 0;
        let base = sector * 512;
        for word in 0..128usize {
            let off = base + word * 4;
            if off == MDF_TORN_BITS_OFFSET {
                continue;
            }
            let v = u32::from_le_bytes([page[off], page[off + 1], page[off + 2], page[off + 3]]);
            acc ^= v;
        }
        let rot = (15 - sector) as u32;
        total ^= acc.rotate_left(rot);
    }
    total
}

/// Set the `MDF_FLAG_CHECKSUM` bit on `page` and write its computed 32-bit checksum
/// into `m_tornBits` (`0x3C..0x40`).
#[allow(dead_code)]
pub fn apply_mdf_page_checksum(page: &mut [u8; MDF_PAGE_SIZE]) {
    let flags = u16::from_le_bytes([page[MDF_FLAG_BITS_OFFSET], page[MDF_FLAG_BITS_OFFSET + 1]])
        | MDF_FLAG_CHECKSUM;
    page[MDF_FLAG_BITS_OFFSET..MDF_FLAG_BITS_OFFSET + 2].copy_from_slice(&flags.to_le_bytes());
    let cksum = compute_mdf_page_checksum(page);
    page[MDF_TORN_BITS_OFFSET..MDF_TORN_BITS_OFFSET + 4].copy_from_slice(&cksum.to_le_bytes());
}

/// Return `true` if `page` has a valid checksum (or does not have `MDF_FLAG_CHECKSUM` set).
#[allow(dead_code)]
pub fn verify_mdf_page_checksum(page: &[u8; MDF_PAGE_SIZE]) -> bool {
    let flags = u16::from_le_bytes([page[MDF_FLAG_BITS_OFFSET], page[MDF_FLAG_BITS_OFFSET + 1]]);
    if (flags & MDF_FLAG_CHECKSUM) == 0 {
        return true;
    }
    let stored = u32::from_le_bytes([
        page[MDF_TORN_BITS_OFFSET],
        page[MDF_TORN_BITS_OFFSET + 1],
        page[MDF_TORN_BITS_OFFSET + 2],
        page[MDF_TORN_BITS_OFFSET + 3],
    ]);
    stored == compute_mdf_page_checksum(page)
}

/// Parameters for writing a 96-byte SQL Server MDF page header.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct MdfPageHeaderSpec {
    pub page_type: u8,
    pub type_flag_bits: u8,
    pub level: u8,
    pub flag_bits: u16,
    pub index_id: u16,
    pub prev_page_id: u32,
    pub prev_file_id: u16,
    pub pminlen: u16,
    pub next_page_id: u32,
    pub next_file_id: u16,
    pub slot_cnt: u16,
    pub obj_id: u32,
    pub free_cnt: u16,
    pub free_data: u16,
    pub page_id: u32,
    pub file_id: u16,
    pub reserved_cnt: u16,
    pub lsn_vlf: u32,
    pub lsn_blk: u32,
    pub lsn_slot: u16,
    pub xact_reserved: u16,
    pub xdes_id_part2: u32,
    pub xdes_id_part1: u16,
    pub ghost_rec_cnt: u16,
}

impl Default for MdfPageHeaderSpec {
    fn default() -> Self {
        Self {
            page_type: 1,
            type_flag_bits: 0,
            level: 0,
            flag_bits: 0x8000 | MDF_FLAG_CHECKSUM,
            index_id: 0,
            prev_page_id: 0,
            prev_file_id: 0,
            pminlen: 4,
            next_page_id: 0,
            next_file_id: 0,
            slot_cnt: 0,
            obj_id: 0,
            free_cnt: (MDF_PAGE_SIZE - MDF_HEADER_SIZE) as u16,
            free_data: MDF_HEADER_SIZE as u16,
            page_id: 0,
            file_id: 1,
            reserved_cnt: 0,
            lsn_vlf: 0,
            lsn_blk: 0,
            lsn_slot: 0,
            xact_reserved: 0,
            xdes_id_part2: 0,
            xdes_id_part1: 0,
            ghost_rec_cnt: 0,
        }
    }
}

/// Write a 96-byte SQL Server MDF page header into `page[..96]`.
#[allow(dead_code)]
pub fn write_mdf_page_header(page: &mut [u8; MDF_PAGE_SIZE], spec: &MdfPageHeaderSpec) {
    page[0..MDF_HEADER_SIZE].fill(0);
    page[0] = 1; // m_headerVersion = 1
    page[1] = spec.page_type;
    page[2] = spec.type_flag_bits;
    page[3] = spec.level;
    page[4..6].copy_from_slice(&spec.flag_bits.to_le_bytes());
    page[6..8].copy_from_slice(&spec.index_id.to_le_bytes());
    page[8..12].copy_from_slice(&spec.prev_page_id.to_le_bytes());
    page[12..14].copy_from_slice(&spec.prev_file_id.to_le_bytes());
    page[14..16].copy_from_slice(&spec.pminlen.to_le_bytes());
    page[16..20].copy_from_slice(&spec.next_page_id.to_le_bytes());
    page[20..22].copy_from_slice(&spec.next_file_id.to_le_bytes());
    page[22..24].copy_from_slice(&spec.slot_cnt.to_le_bytes());
    page[24..28].copy_from_slice(&spec.obj_id.to_le_bytes());
    page[28..30].copy_from_slice(&spec.free_cnt.to_le_bytes());
    page[30..32].copy_from_slice(&spec.free_data.to_le_bytes());
    page[32..36].copy_from_slice(&spec.page_id.to_le_bytes());
    page[36..38].copy_from_slice(&spec.file_id.to_le_bytes());
    page[38..40].copy_from_slice(&spec.reserved_cnt.to_le_bytes());
    page[40..44].copy_from_slice(&spec.lsn_vlf.to_le_bytes());
    page[44..48].copy_from_slice(&spec.lsn_blk.to_le_bytes());
    page[48..50].copy_from_slice(&spec.lsn_slot.to_le_bytes());
    page[50..52].copy_from_slice(&spec.xact_reserved.to_le_bytes());
    page[52..56].copy_from_slice(&spec.xdes_id_part2.to_le_bytes());
    page[56..58].copy_from_slice(&spec.xdes_id_part1.to_le_bytes());
    page[58..60].copy_from_slice(&spec.ghost_rec_cnt.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::script::procedural::mdf::MdfPageHeader;

    #[test]
    fn checksum_roundtrip_and_bitflip_detection() {
        let mut page = [0u8; MDF_PAGE_SIZE];
        let spec = MdfPageHeaderSpec {
            page_type: 1,
            obj_id: 12345,
            page_id: 328,
            file_id: 1,
            slot_cnt: 1,
            free_data: 128,
            free_cnt: 8062,
            ..Default::default()
        };
        write_mdf_page_header(&mut page, &spec);
        page[96..104].copy_from_slice(b"testdata");
        page[8190..8192].copy_from_slice(&96u16.to_le_bytes());

        apply_mdf_page_checksum(&mut page);
        assert!(verify_mdf_page_checksum(&page));

        let parsed = MdfPageHeader::parse(&page).expect("valid header");
        assert_eq!(parsed.page_type, 1);
        assert_eq!(parsed.obj_id, 12345);
        assert_eq!(parsed.page_id, 328);
        assert_eq!(parsed.file_id, 1);
        assert_eq!(parsed.slot_cnt, 1);

        // Any single-bit corruption in any sector invalidates the checksum
        for sector in 0..16usize {
            let mut corrupted = page;
            corrupted[sector * 512 + 100] ^= 0x01;
            assert!(
                !verify_mdf_page_checksum(&corrupted),
                "sector {sector} bitflip should fail checksum"
            );
        }
    }

    #[test]
    fn checksum_ignores_previous_torn_bits_value() {
        let mut p1 = [0u8; MDF_PAGE_SIZE];
        let mut p2 = [0u8; MDF_PAGE_SIZE];
        write_mdf_page_header(&mut p1, &MdfPageHeaderSpec::default());
        write_mdf_page_header(&mut p2, &MdfPageHeaderSpec::default());
        p1[MDF_TORN_BITS_OFFSET..MDF_TORN_BITS_OFFSET + 4]
            .copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        p2[MDF_TORN_BITS_OFFSET..MDF_TORN_BITS_OFFSET + 4]
            .copy_from_slice(&0x1234_5678u32.to_le_bytes());
        assert_eq!(compute_mdf_page_checksum(&p1), compute_mdf_page_checksum(&p2));
    }
}

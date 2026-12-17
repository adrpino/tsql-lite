//! Clean-room SQL Server 2022 (`DatabaseVersion = 957`) empty MDF database generator.
//!
//! Synthesizes every required 8KB MDF page from scratch in pure Rust with zero binary
//! templates:
//! - Page 0 (`FileHeader`), Page 1 (`PFS`), Page 2 (`GAM`), Page 3 (`SGAM`),
//!   Page 6 (`DCM`), Page 7 (`BCM`), Page 9 (`Boot`)
//! - Dynamic file/filegroup rows (`sysfiles1`, `sysdbfiles`, `sysphfg`, `sysprufiles`)
//! - Core system catalog B-trees (`sysrscols`, `sysrowsets`, `sysallocunits`,
//!   `sysowners`, `sysschobjs`, `syscolpars`, `sysscalartypes`, `sysidxstats`,
//!   `sysiscols`, `sysobjvalues`, `sysclsobjs`, `syssingleobjrefs`) and their
//!   secondary indexes, built dynamically via [`super::mdf_btree`].

use std::collections::HashMap;

use chrono::{NaiveDate, NaiveDateTime, Timelike};
use uuid::Uuid;

use super::mdf::{MDF_HEADER_SIZE, MDF_PAGE_SIZE};
use super::mdf_alloc::{
    pfs_fullness_code, MdfFileImage, EXTENT_BITMAP_OFFSET, PFS_ALLOCATED_UNIFORM,
    PFS_ARRAY_OFFSET,
};
use super::mdf_bootstrap_data::{
    SysColParDef, SysIdxStatDef, SysIsColDef, SysObjDef, SysObjValueDef, SysOwnerDef, SysRsColDef,
    SysRowsetDef, SysScalarTypeDef, SysSingleObjRefDef, SYS_ALLOCUNITS, SYS_CLSOBJS, SYS_COLPARS,
    SYS_IDXSTATS, SYS_ISCOLS, SYS_OBJVALUES_CORE, SYS_OWNERS, SYS_RSCOLS, SYS_ROWSETS,
    SYS_SCALARTYPES, SYS_SCHOBJS, SYS_SINGLEOBJREFS,
};
use super::mdf_btree::{encode_internal_child_record, BTreeAllocResult};
use super::mdf_checksum::{
    apply_mdf_page_checksum, write_mdf_page_header, MdfPageHeaderSpec, MDF_FLAG_CHECKSUM,
};
use super::mtf_writer::SqlLsn;

const SQL_2022_DB_VERSION: u16 = 957;
const SQL_2022_MIN_VERSION: u16 = 885;
const SQL_2022_COMPAT_LEVEL: u16 = 160;
const SQL_2022_COLLATION_ID: u32 = 0x3400_D008;
const SQL_2022_BUILD_NUMBER: u32 = 0x1000_10E5;

/// Specification for generating a clean-room empty SQL Server 2022 MDF database image.
#[derive(Debug, Clone)]
pub struct BootstrapMdfSpec {
    pub database_name: String,
    pub logical_data_name: String,
    pub physical_data_name: String,
    pub logical_log_name: String,
    pub physical_log_name: String,
    pub binding_id: Uuid,
    pub family_guid: Uuid,
    pub recovery_fork_id: Uuid,
    pub data_file_guid: Uuid,
    pub log_file_guid: Uuid,
    pub creation_time: NaiveDateTime,
    pub checkpoint_lsn: SqlLsn,
    pub max_file_pages: usize,
}

fn encode_utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}

fn encode_sql_datetime_8b(dt: NaiveDateTime) -> [u8; 8] {
    let epoch = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
    let days = (dt.date() - epoch).num_days() as i32;
    let ms = (dt.time().num_seconds_from_midnight() as u64) * 1000
        + (dt.time().nanosecond() as u64) / 1_000_000;
    let ticks = ((ms * 300 + 500) / 1000) as u32;
    let mut out = [0u8; 8];
    out[0..4].copy_from_slice(&ticks.to_le_bytes());
    out[4..8].copy_from_slice(&days.to_le_bytes());
    out
}

fn write_nchar_padded(dst: &mut [u8], s: &str) {
    for pair in dst.as_chunks_mut::<2>().0 {
        *pair = 0x0020u16.to_le_bytes();
    }
    let u16b = encode_utf16le(s);
    let n = u16b.len().min(dst.len());
    dst[..n].copy_from_slice(&u16b[..n]);
}

/// Build an initial 16-page [`MdfFileImage`] with clean `PFS` (1), `GAM` (2), `SGAM` (3),
/// `DCM` (6), and `BCM` (7) allocation pages (extents 0..1 reserved, extents 2.. free).
fn init_blank_image(max_file_pages: usize, page_lsn: SqlLsn) -> MdfFileImage {
    let mut pages = vec![[0u8; MDF_PAGE_SIZE]; 16];

    let init_bitmap_page = |pg: &mut [u8; MDF_PAGE_SIZE],
                            page_type: u8,
                            pid: u32,
                            flags: u16,
                            lsn: SqlLsn| {
        write_mdf_page_header(
            pg,
            &MdfPageHeaderSpec {
                page_type,
                flag_bits: flags,
                pminlen: 90,
                slot_cnt: 2,
                obj_id: 99,
                free_cnt: 6,
                free_data: 8182,
                page_id: pid,
                file_id: 1,
                lsn_vlf: lsn.vlf,
                lsn_blk: lsn.blk,
                lsn_slot: lsn.slot,
                ..Default::default()
            },
        );
        pg[0x60..0x64].copy_from_slice(&[0x00, 0x00, 0x5E, 0x00]);
        pg[0xBE..0xC2].copy_from_slice(&[0x00, 0x00, 0x38, 0x1F]);
        pg[8188..8190].copy_from_slice(&0x00BEu16.to_le_bytes());
        pg[8190..8192].copy_from_slice(&0x0060u16.to_le_bytes());
    };

    // Page 2: GAM (all extents 2.. free = 1, extents 0..1 allocated = 0)
    init_bitmap_page(&mut pages[2], 8, 2, MDF_FLAG_CHECKSUM, page_lsn);
    pages[2][EXTENT_BITMAP_OFFSET..8182].fill(0xFF);
    pages[2][EXTENT_BITMAP_OFFSET] &= !0x03;

    // Page 3: SGAM (extent 1 is mixed = 1 for Boot + IAM pages)
    init_bitmap_page(&mut pages[3], 9, 3, MDF_FLAG_CHECKSUM, page_lsn);
    pages[3][EXTENT_BITMAP_OFFSET] |= 0x02;

    // Page 6: DCM (extents 0..2 marked changed)
    init_bitmap_page(&mut pages[6], 16, 6, MDF_FLAG_CHECKSUM, page_lsn);
    pages[6][EXTENT_BITMAP_OFFSET] = 0x07;

    // Page 7: BCM (all zero, no checksum flag)
    init_bitmap_page(
        &mut pages[7],
        17,
        7,
        0,
        SqlLsn {
            vlf: 0,
            blk: 0,
            slot: 1,
        },
    );

    // Page 1: PFS
    write_mdf_page_header(
        &mut pages[1],
        &MdfPageHeaderSpec {
            page_type: 11,
            type_flag_bits: 1,
            flag_bits: MDF_FLAG_CHECKSUM,
            pminlen: 0,
            slot_cnt: 1,
            obj_id: 99,
            free_cnt: 2,
            free_data: 8188,
            page_id: 1,
            file_id: 1,
            lsn_vlf: page_lsn.vlf,
            lsn_blk: page_lsn.blk,
            lsn_slot: page_lsn.slot,
            ..Default::default()
        },
    );
    pages[1][0x60..0x64].copy_from_slice(&[0x00, 0x00, 0x9C, 0x1F]);
    pages[1][8190..8192].copy_from_slice(&0x0060u16.to_le_bytes());
    for p in [0usize, 1, 2, 3, 6, 7] {
        pages[1][PFS_ARRAY_OFFSET + p] = 0x44;
    }
    pages[1][PFS_ARRAY_OFFSET + 9] = 0x64; // Boot page in mixed extent 1

    apply_mdf_page_checksum(&mut pages[1]);
    apply_mdf_page_checksum(&mut pages[2]);
    apply_mdf_page_checksum(&mut pages[3]);
    apply_mdf_page_checksum(&mut pages[6]);

    let mut flat = Vec::with_capacity(16 * MDF_PAGE_SIZE);
    for p in &pages {
        flat.extend_from_slice(p);
    }
    MdfFileImage::from_contiguous_bytes(&flat, max_file_pages).unwrap()
}

/// Write Page 0 (`FileHeader`, `page_type = 15`) from scratch.
fn write_file_header_page(image: &mut MdfFileImage, spec: &BootstrapMdfSpec, page_lsn: SqlLsn) {
    // SQL Server FileHeader record: 59 variable-length slots, mostly zero-length/default.
    let logical_u16 = encode_utf16le(&spec.logical_data_name);
    let mut rec = vec![0u8; 1152];
    rec[0] = 0x30;
    rec[2..4].copy_from_slice(&8u16.to_le_bytes()); // fixed_end = 8
    rec[8..10].copy_from_slice(&60u16.to_le_bytes()); // num_cols = 60
    // 8-byte null bitmap (all 0) at 10..18
    rec[18..20].copy_from_slice(&59u16.to_le_bytes()); // 59 var cols

    // Exact variable-length slot end offsets matching SQL Server 2022 FileHeader layout
    let var_ends: [u16; 59] = [
        0x009A, 0x009A, 0x009C, 0x009E, 0x00A2, 0x00A6, 0x00AA, 0x00AE, 0x00B8, 0x00C2, 0x00CC,
        0x00CC, 0x00D0, 0x00D4, 0x00D8, 0x00DC, 0x00E6, 0x0102, 0x010C, 0x0116, 0x0120, 0x0130,
        0x013A, 0x014A, 0x014E, 0x0158, 0x0158, 0x0160, 0x0170, 0x0170, 0x0170, 0x0170, 0x0170,
        0x0170, 0x0170, 0x0180, 0x0180, 0x0180, 0x018A, 0x0194, 0x01B0, 0x01BA, 0x01CA, 0x01E6,
        0x01EE, 0x0446, 0x0446, 0x0446, 0x0448, 0x0452, 0x0456, 0x045A, 0x045E, 0x0466, 0x0470,
        0x0474, 0x0478, 0x047C, 0x0480,
    ];
    // Adjust offsets from slot 27 onward if logical_name UTF-16LE length != 8
    let name_delta = (logical_u16.len() as isize) - 8;
    let total_len = (1152isize + name_delta) as usize;
    rec.resize(total_len, 0);
    for (i, &base_end) in var_ends.iter().enumerate() {
        let adj = if i >= 27 {
            (base_end as isize + name_delta) as u16
        } else {
            base_end
        };
        rec[20 + i * 2..22 + i * 2].copy_from_slice(&adj.to_le_bytes());
    }

    // Slot 0 @ 0x8A..0x9A: BindingID (16B)
    rec[0x8A..0x9A].copy_from_slice(&spec.binding_id.to_bytes_le());
    rec[0x9A..0x9C].copy_from_slice(&1u16.to_le_bytes()); // file_id = 1
    rec[0x9C..0x9E].copy_from_slice(&1u16.to_le_bytes()); // filegroup_id = 1
    rec[0x9E..0xA2].copy_from_slice(&(spec.max_file_pages as u32).to_le_bytes()); // size pages
    rec[0xA2..0xA6].copy_from_slice(&(-1i32).to_le_bytes()); // max_size = unlimited
    rec[0xA6..0xAA].copy_from_slice(&8192u32.to_le_bytes()); // growth = 64MB (8192 pages)
    rec[0xCC..0xD0].copy_from_slice(&(spec.max_file_pages as u32).to_le_bytes()); // min_size
    rec[0xD4..0xD8].copy_from_slice(&(-1i32).to_le_bytes());
    rec[0xD8..0xDC].copy_from_slice(&4096u32.to_le_bytes()); // sector_size = 4096
    rec[0x13A..0x14A].copy_from_slice(&spec.data_file_guid.to_bytes_le());
    rec[0x158..0x158 + logical_u16.len()].copy_from_slice(&logical_u16);
    let status_off = (0x446isize + name_delta) as usize;
    rec[status_off..status_off + 2].copy_from_slice(&1u16.to_le_bytes());

    let mut page = [0u8; MDF_PAGE_SIZE];
    page[MDF_HEADER_SIZE..MDF_HEADER_SIZE + rec.len()].copy_from_slice(&rec);
    let free_data = (MDF_HEADER_SIZE + rec.len()) as u16;
    let free_cnt = (MDF_PAGE_SIZE - (free_data as usize) - 2) as u16;
    write_mdf_page_header(
        &mut page,
        &MdfPageHeaderSpec {
            page_type: 15, // FILE_HEADER
            flag_bits: MDF_FLAG_CHECKSUM,
            pminlen: 0,
            slot_cnt: 1,
            obj_id: 99,
            free_cnt,
            free_data,
            page_id: 0,
            file_id: 1,
            lsn_vlf: page_lsn.vlf,
            lsn_blk: page_lsn.blk,
            lsn_slot: page_lsn.slot,
            ..Default::default()
        },
    );
    page[MDF_PAGE_SIZE - 2..MDF_PAGE_SIZE]
        .copy_from_slice(&(MDF_HEADER_SIZE as u16).to_le_bytes());
    apply_mdf_page_checksum(&mut page);
    image.pages[0] = page;
}

/// Write Page 9 (`Boot`, `page_type = 13`) pointing `dbi_firstSysIndexes` to `sysallocunits_first_pid`.
fn write_boot_page(
    image: &mut MdfFileImage,
    spec: &BootstrapMdfSpec,
    sysallocunits_first_pid: u32,
    page_lsn: SqlLsn,
) {
    let mut rec = vec![0u8; 1786];
    rec[2..4].copy_from_slice(&1786u16.to_le_bytes()); // fixed_end = 0x06FA
    rec[4..6].copy_from_slice(&SQL_2022_DB_VERSION.to_le_bytes());
    rec[6..8].copy_from_slice(&SQL_2022_DB_VERSION.to_le_bytes());
    rec[0x24..0x28].copy_from_slice(&0x0001_0008u32.to_le_bytes()); // RECOVERY SIMPLE
    rec[0x28..0x2C].copy_from_slice(&0x7B90_5C75u32.to_le_bytes()); // dbi_nextid
    let cr_dt = encode_sql_datetime_8b(spec.creation_time);
    rec[0x2C..0x34].copy_from_slice(&cr_dt);

    // dbi_dbname (256 bytes at 0x34..0x134): UTF-16LE padded with ASCII 0x20 bytes
    rec[0x34..0x134].fill(0x20);
    let db_u16 = encode_utf16le(&spec.database_name);
    let db_copy = db_u16.len().min(256);
    rec[0x34..0x34 + db_copy].copy_from_slice(&db_u16[..db_copy]);

    rec[0x134..0x138].copy_from_slice(&8u32.to_le_bytes());
    rec[0x138..0x13A].copy_from_slice(&5u16.to_le_bytes());
    rec[0x13A..0x13C].copy_from_slice(&SQL_2022_COMPAT_LEVEL.to_le_bytes());
    rec[0x13C..0x140].copy_from_slice(&2000u32.to_le_bytes());

    let ckpt_b = spec.checkpoint_lsn.encode();
    rec[0x15C..0x166].copy_from_slice(&ckpt_b);
    rec[0x166..0x168].copy_from_slice(&2u16.to_le_bytes());
    rec[0x174..0x17E].copy_from_slice(&ckpt_b);
    rec[0x180..0x182].copy_from_slice(&SQL_2022_MIN_VERSION.to_le_bytes());
    rec[0x188..0x18C].copy_from_slice(&SQL_2022_COLLATION_ID.to_le_bytes());
    rec[0x190..0x194].copy_from_slice(&0x6100_0010u32.to_le_bytes());
    rec[0x198..0x1A8].copy_from_slice(&spec.recovery_fork_id.to_bytes_le());
    rec[0x1A8..0x1AC].copy_from_slice(&0x0007_9000u32.to_le_bytes());
    rec[0x1C8..0x1D8].copy_from_slice(&spec.recovery_fork_id.to_bytes_le());

    // dbi_firstSysIndexes = (sysallocunits_first_pid, file_id=1)
    rec[0x204..0x208].copy_from_slice(&sysallocunits_first_pid.to_le_bytes());
    rec[0x208..0x20A].copy_from_slice(&1u16.to_le_bytes());
    rec[0x20A..0x20C].copy_from_slice(&0x0263u16.to_le_bytes());
    rec[0x222..0x224].copy_from_slice(&4u16.to_le_bytes());
    rec[0x2A4..0x2AC].copy_from_slice(&cr_dt);
    rec[0x2AC..0x2B0].copy_from_slice(&SQL_2022_BUILD_NUMBER.to_le_bytes());
    rec[0x2B4..0x2C4].copy_from_slice(&spec.family_guid.to_bytes_le());
    rec[0x2C4..0x2C8].copy_from_slice(&1u32.to_le_bytes());
    rec[0x2E0..0x2E8].copy_from_slice(&0x0000_0100_0000_00DEu64.to_le_bytes());
    rec[0x5AC..0x5B0].copy_from_slice(&0x12u32.to_le_bytes());
    rec[0x5B0..0x5B4].copy_from_slice(&0x0160u32.to_le_bytes());
    rec[0x5B4..0x5B8].copy_from_slice(&0x45u32.to_le_bytes());
    rec[0x5C0..0x5C4].copy_from_slice(&0x3Cu32.to_le_bytes());
    rec[0x66C..0x674].copy_from_slice(&0x0100_0000_004C_0000u64.to_le_bytes());
    rec[0x674..0x67C].copy_from_slice(&0x0100_0000_004D_0000u64.to_le_bytes());

    let mut page = [0u8; MDF_PAGE_SIZE];
    page[MDF_HEADER_SIZE..MDF_HEADER_SIZE + rec.len()].copy_from_slice(&rec);
    let free_data = (MDF_HEADER_SIZE + rec.len()) as u16;
    let free_cnt = (MDF_PAGE_SIZE - (free_data as usize) - 2) as u16;
    write_mdf_page_header(
        &mut page,
        &MdfPageHeaderSpec {
            page_type: 13, // BOOT_PAGE
            flag_bits: MDF_FLAG_CHECKSUM,
            pminlen: 0,
            slot_cnt: 1,
            obj_id: 99,
            free_cnt,
            free_data,
            page_id: 9,
            file_id: 1,
            lsn_vlf: page_lsn.vlf,
            lsn_blk: page_lsn.blk,
            lsn_slot: page_lsn.slot,
            ..Default::default()
        },
    );
    page[MDF_PAGE_SIZE - 2..MDF_PAGE_SIZE]
        .copy_from_slice(&(MDF_HEADER_SIZE as u16).to_le_bytes());
    apply_mdf_page_checksum(&mut page);
    image.pages[9] = page;
}

// ============================================================================
// Record encoders for the 15 minimal SQL Server 2022 system tables
// ============================================================================

fn enc_sysfiles1(file_id: u16, status: u32, logical: &str, physical: &str) -> Vec<u8> {
    let mut rec = vec![0u8; 789];
    rec[0] = 0x10;
    rec[2..4].copy_from_slice(&786u16.to_le_bytes()); // fixed_end = 0x0312
    rec[4..8].copy_from_slice(&status.to_le_bytes());
    rec[8..10].copy_from_slice(&file_id.to_le_bytes());
    write_nchar_padded(&mut rec[10..266], logical);
    write_nchar_padded(&mut rec[266..786], physical);
    rec[786..788].copy_from_slice(&4u16.to_le_bytes());
    rec[788] = 0x00;
    rec
}

fn enc_sysdbfiles(file_id: i32, physical: &str) -> Vec<u8> {
    let phys_u16 = encode_utf16le(physical);
    let mut rec = vec![0u8; 28];
    rec[0] = 0x30;
    rec[2..4].copy_from_slice(&28u16.to_le_bytes());
    rec[4..8].copy_from_slice(&1i32.to_le_bytes());
    rec[8..12].copy_from_slice(&file_id.to_le_bytes());
    rec.extend_from_slice(&4u16.to_le_bytes());
    rec.push(0x00);
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + phys_u16.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&phys_u16);
    rec
}

fn enc_sysphfg() -> Vec<u8> {
    let name_u16 = encode_utf16le("PRIMARY");
    let mut rec = vec![0u8; 42];
    rec[0] = 0x30;
    rec[2..4].copy_from_slice(&42u16.to_le_bytes());
    rec[4..8].copy_from_slice(&1i32.to_le_bytes());
    rec[8..12].copy_from_slice(&1i32.to_le_bytes());
    rec[12..16].copy_from_slice(&1i32.to_le_bytes());
    rec[16..18].copy_from_slice(b"FG");
    rec.extend_from_slice(&8u16.to_le_bytes());
    rec.push(0x30);
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + name_u16.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&name_u16);
    rec
}

fn enc_sysprufiles(
    file_id: i32,
    is_log: bool,
    size_pages: u32,
    file_guid: Uuid,
    logical: &str,
    physical: &str,
) -> Vec<u8> {
    let log_u16 = encode_utf16le(logical);
    let phys_u16 = encode_utf16le(physical);
    let mut rec = vec![0u8; 248];
    rec[0] = 0x30;
    rec[2..4].copy_from_slice(&248u16.to_le_bytes());
    rec[4..8].copy_from_slice(&1i32.to_le_bytes());
    rec[8..12].copy_from_slice(&file_id.to_le_bytes());
    rec[12..16].copy_from_slice(&(if is_log { 0i32 } else { 1i32 }).to_le_bytes());
    rec[16..20].copy_from_slice(&0x0000_0200u32.to_le_bytes());
    rec[20] = if is_log { 1 } else { 0 };
    rec[22..26].copy_from_slice(&size_pages.to_le_bytes());
    let max_pages: i32 = if is_log { 0x1000_0000 } else { -1 };
    rec[26..30].copy_from_slice(&max_pages.to_le_bytes());
    rec[30..34].copy_from_slice(&8192u32.to_le_bytes()); // growth = 64MB
    rec[54..70].copy_from_slice(&file_guid.to_bytes_le());
    if !is_log {
        rec[70..74].copy_from_slice(&4u32.to_le_bytes());
    }
    // Null bitmap: 31 cols -> 4 bytes (0x00, 0x98, 0x7F, 0x5F)
    rec.extend_from_slice(&31u16.to_le_bytes());
    rec.extend_from_slice(&[0x00, 0x98, 0x7F, 0x5F]);
    rec.extend_from_slice(&2u16.to_le_bytes());
    let arr_end = rec.len() + 4;
    let end0 = (arr_end + log_u16.len()) as u16;
    let end1 = (arr_end + log_u16.len() + phys_u16.len()) as u16;
    rec.extend_from_slice(&end0.to_le_bytes());
    rec.extend_from_slice(&end1.to_le_bytes());
    rec.extend_from_slice(&log_u16);
    rec.extend_from_slice(&phys_u16);
    rec
}

fn enc_sysowner(o: &SysOwnerDef, cr_dt: &[u8; 8]) -> Vec<u8> {
    let fixed_len = if o.wide_fixed { 61 } else { 29 };
    let mut rec = vec![0u8; fixed_len];
    rec[0] = 0x30;
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4..8].copy_from_slice(&o.id.to_le_bytes());
    rec[8] = o.owner_type;
    rec[9..13].copy_from_slice(&o.status.to_le_bytes());
    rec[13..21].copy_from_slice(cr_dt);
    rec[21..29].copy_from_slice(cr_dt);

    let name_u16 = encode_utf16le(o.name);
    let sid_b = o.sid.unwrap_or(&[]);
    let dsch_u16 = o.dfltschema.map(encode_utf16le).unwrap_or_default();

    let (num_cols, nb0, nb1, vars): (u16, u8, u8, Vec<&[u8]>) = if !dsch_u16.is_empty() {
        let nc = if o.wide_fixed { 13 } else { 9 };
        (nc, 0x10, 0xFE, vec![&name_u16, sid_b, &[], &dsch_u16])
    } else if !sid_b.is_empty() {
        (9, 0x30, 0xFE, vec![&name_u16, sid_b])
    } else {
        (9, 0x38, 0xFE, vec![&name_u16])
    };

    rec.extend_from_slice(&num_cols.to_le_bytes());
    rec.push(nb0);
    rec.push(nb1);
    rec.extend_from_slice(&(vars.len() as u16).to_le_bytes());
    let mut end = rec.len() + vars.len() * 2;
    for v in &vars {
        end += v.len();
        rec.extend_from_slice(&(end as u16).to_le_bytes());
    }
    for v in &vars {
        rec.extend_from_slice(v);
    }
    rec
}

fn enc_sysowner_nc2(o: &SysOwnerDef) -> Vec<u8> {
    let nm = encode_utf16le(o.name);
    let mut rec = Vec::with_capacity(9 + nm.len());
    rec.push(0x26);
    rec.extend_from_slice(&o.id.to_le_bytes());
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + nm.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&nm);
    rec
}

fn enc_sysowner_nc3(o: &SysOwnerDef) -> Vec<u8> {
    if let Some(sid) = o.sid {
        let mut rec = Vec::with_capacity(12 + sid.len());
        rec.push(0x36);
        rec.extend_from_slice(&o.id.to_le_bytes());
        rec.extend_from_slice(&2u16.to_le_bytes());
        rec.push(if o.id == 1 { 0x00 } else { 0xFC });
        rec.extend_from_slice(&1u16.to_le_bytes());
        let end = (rec.len() + 2 + sid.len()) as u16;
        rec.extend_from_slice(&end.to_le_bytes());
        rec.extend_from_slice(sid);
        rec
    } else {
        let mut rec = Vec::with_capacity(8);
        rec.push(0x16);
        rec.extend_from_slice(&o.id.to_le_bytes());
        rec.extend_from_slice(&2u16.to_le_bytes());
        rec.push(0xFD);
        rec
    }
}

fn enc_sysschobj(o: &SysObjDef, cr_dt: &[u8; 8]) -> Vec<u8> {
    let nm = encode_utf16le(o.name);
    let mut rec = vec![0u8; 48];
    rec[0] = 0x30;
    rec[2..4].copy_from_slice(&48u16.to_le_bytes());
    rec[4..8].copy_from_slice(&o.id.to_le_bytes());
    rec[8..12].copy_from_slice(&o.nsid.to_le_bytes());
    rec[12] = o.nsclass;
    rec[13..17].copy_from_slice(&o.status.to_le_bytes());
    rec[17..19].copy_from_slice(&o.obj_type);
    rec[19..23].copy_from_slice(&o.pid.to_le_bytes());
    rec[23] = o.pclass;
    rec[24..28].copy_from_slice(&o.intprop.to_le_bytes());
    rec[28..36].copy_from_slice(cr_dt);
    rec[36..44].copy_from_slice(cr_dt);
    rec[44..48].copy_from_slice(&o.status2.to_le_bytes());
    rec.extend_from_slice(&12u16.to_le_bytes());
    rec.extend_from_slice(&[0x00, 0x00]);
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + nm.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&nm);
    rec
}

fn enc_sysschobj_nc1(o: &SysObjDef) -> Vec<u8> {
    let nm = encode_utf16le(o.name);
    let mut rec = Vec::with_capacity(14 + nm.len());
    rec.push(0x26);
    rec.push(o.nsclass);
    rec.extend_from_slice(&o.nsid.to_le_bytes());
    rec.extend_from_slice(&o.id.to_le_bytes());
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + nm.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&nm);
    rec
}

fn enc_sysschobj_nc2(o: &SysObjDef) -> Vec<u8> {
    let nm = encode_utf16le(o.name);
    let mut rec = Vec::with_capacity(14 + nm.len());
    rec.push(0x26);
    rec.extend_from_slice(&o.nsid.to_le_bytes());
    rec.push(o.nsclass);
    rec.extend_from_slice(&o.id.to_le_bytes());
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + nm.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&nm);
    rec
}

fn enc_sysschobj_nc3(o: &SysObjDef) -> Vec<u8> {
    let mut rec = Vec::with_capacity(10);
    rec.push(0x06);
    rec.extend_from_slice(&o.pid.to_le_bytes());
    rec.push(o.pclass);
    rec.extend_from_slice(&o.id.to_le_bytes());
    rec
}

fn enc_syscolpar(c: &SysColParDef) -> Vec<u8> {
    let nm = encode_utf16le(c.name);
    let mut rec = vec![0u8; 45];
    rec[0] = 0x30;
    rec[2..4].copy_from_slice(&45u16.to_le_bytes());
    rec[4..8].copy_from_slice(&c.id.to_le_bytes());
    rec[8..10].copy_from_slice(&c.number.to_le_bytes());
    rec[10..14].copy_from_slice(&c.colid.to_le_bytes());
    rec[14] = c.xtype;
    rec[15..19].copy_from_slice(&c.utype.to_le_bytes());
    rec[19..21].copy_from_slice(&c.length.to_le_bytes());
    rec[21] = c.prec;
    rec[22] = c.scale;
    rec[23..27].copy_from_slice(&c.cid.to_le_bytes());
    rec[27..31].copy_from_slice(&c.status.to_le_bytes());
    rec[31..33].copy_from_slice(&c.maxinrow.to_le_bytes());
    rec[33..37].copy_from_slice(&c.xmlns.to_le_bytes());
    rec[37..41].copy_from_slice(&c.dflt.to_le_bytes());
    rec[41..45].copy_from_slice(&c.chk.to_le_bytes());

    rec.extend_from_slice(&16u16.to_le_bytes());
    if let Some(idt) = c.idtval {
        rec.extend_from_slice(&[0x00, 0x00]);
        rec.extend_from_slice(&2u16.to_le_bytes());
        let arr_end = rec.len() + 4;
        let e0 = (arr_end + nm.len()) as u16;
        let e1 = (arr_end + nm.len() + idt.len()) as u16;
        rec.extend_from_slice(&e0.to_le_bytes());
        rec.extend_from_slice(&e1.to_le_bytes());
        rec.extend_from_slice(&nm);
        rec.extend_from_slice(idt);
    } else {
        rec.extend_from_slice(&[0x00, 0x80]);
        rec.extend_from_slice(&1u16.to_le_bytes());
        let end = (rec.len() + 2 + nm.len()) as u16;
        rec.extend_from_slice(&end.to_le_bytes());
        rec.extend_from_slice(&nm);
    }
    rec
}

fn enc_syscolpar_nc(c: &SysColParDef) -> Vec<u8> {
    let nm = encode_utf16le(c.name);
    let mut rec = Vec::with_capacity(18 + nm.len());
    rec.push(0x36);
    rec.extend_from_slice(&c.id.to_le_bytes());
    rec.extend_from_slice(&c.number.to_le_bytes());
    rec.extend_from_slice(&c.colid.to_le_bytes());
    rec.extend_from_slice(&4u16.to_le_bytes());
    rec.push(0x00);
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + nm.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&nm);
    rec
}

fn enc_sysscalartype(t: &SysScalarTypeDef, cr_dt: &[u8; 8]) -> Vec<u8> {
    let nm = encode_utf16le(t.name);
    let mut rec = vec![0u8; 49];
    rec[0] = 0x30;
    rec[2..4].copy_from_slice(&49u16.to_le_bytes());
    rec[4..8].copy_from_slice(&t.id.to_le_bytes());
    rec[8..12].copy_from_slice(&t.schid.to_le_bytes());
    rec[12] = t.xtype;
    rec[13..15].copy_from_slice(&t.length.to_le_bytes());
    rec[15] = t.prec;
    rec[16] = t.scale;
    rec[17..21].copy_from_slice(&t.cid.to_le_bytes());
    rec[21..25].copy_from_slice(&t.status.to_le_bytes());
    rec[25..33].copy_from_slice(cr_dt);
    rec[33..41].copy_from_slice(cr_dt);
    rec.extend_from_slice(&13u16.to_le_bytes());
    rec.extend_from_slice(&[0x00, 0x00]);
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + nm.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&nm);
    rec
}

fn enc_sysscalartype_nc(t: &SysScalarTypeDef) -> Vec<u8> {
    let nm = encode_utf16le(t.name);
    let mut rec = Vec::with_capacity(13 + nm.len());
    rec.push(0x26);
    rec.extend_from_slice(&t.schid.to_le_bytes());
    rec.extend_from_slice(&t.id.to_le_bytes());
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + nm.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&nm);
    rec
}

fn enc_sysidxstat(s: &SysIdxStatDef) -> Vec<u8> {
    let mut rec = vec![0u8; 39];
    rec[0] = if s.name.is_some() { 0x30 } else { 0x10 };
    rec[2..4].copy_from_slice(&39u16.to_le_bytes());
    rec[4..8].copy_from_slice(&s.id.to_le_bytes());
    rec[8..12].copy_from_slice(&s.indid.to_le_bytes());
    rec[12..16].copy_from_slice(&s.status.to_le_bytes());
    rec[16..20].copy_from_slice(&s.intprop.to_le_bytes());
    rec[20] = s.fillfact;
    rec[21] = s.idx_type;
    rec[22] = s.tinyprop;
    rec[23..27].copy_from_slice(&s.dataspace.to_le_bytes());
    rec[27..31].copy_from_slice(&s.lobds.to_le_bytes());
    rec[31..39].copy_from_slice(&s.rowset.to_le_bytes());
    rec.extend_from_slice(&11u16.to_le_bytes());
    if let Some(name) = s.name {
        let nm = encode_utf16le(name);
        rec.extend_from_slice(&[0x00, 0x00]);
        rec.extend_from_slice(&1u16.to_le_bytes());
        let end = (rec.len() + 2 + nm.len()) as u16;
        rec.extend_from_slice(&end.to_le_bytes());
        rec.extend_from_slice(&nm);
    } else {
        rec.extend_from_slice(&[0x04, 0x00]);
    }
    rec
}

fn enc_sysidxstat_nc(s: &SysIdxStatDef) -> Vec<u8> {
    if let Some(name) = s.name {
        let nm = encode_utf16le(name);
        let mut rec = Vec::with_capacity(16 + nm.len());
        rec.push(0x36);
        rec.extend_from_slice(&s.id.to_le_bytes());
        rec.extend_from_slice(&s.indid.to_le_bytes());
        rec.extend_from_slice(&3u16.to_le_bytes());
        rec.push(0x00);
        rec.extend_from_slice(&1u16.to_le_bytes());
        let end = (rec.len() + 2 + nm.len()) as u16;
        rec.extend_from_slice(&end.to_le_bytes());
        rec.extend_from_slice(&nm);
        rec
    } else {
        let mut rec = Vec::with_capacity(12);
        rec.push(0x16);
        rec.extend_from_slice(&s.id.to_le_bytes());
        rec.extend_from_slice(&s.indid.to_le_bytes());
        rec.extend_from_slice(&3u16.to_le_bytes());
        rec.push(0x01);
        rec
    }
}

fn enc_sysiscol(c: &SysIsColDef) -> Vec<u8> {
    let mut rec = vec![0u8; 28];
    rec[0] = 0x10;
    rec[2..4].copy_from_slice(&28u16.to_le_bytes());
    rec[4..8].copy_from_slice(&c.id.to_le_bytes());
    rec[8..12].copy_from_slice(&c.indid.to_le_bytes());
    rec[12..16].copy_from_slice(&c.subid.to_le_bytes());
    rec[16..20].copy_from_slice(&c.status.to_le_bytes());
    rec[20..24].copy_from_slice(&c.intprop.to_le_bytes());
    rec[24..28].copy_from_slice(&c.colid.to_le_bytes());
    rec.extend_from_slice(&9u16.to_le_bytes());
    rec.extend_from_slice(&[0x00, 0x00]);
    rec
}

fn enc_sysiscol_nc(c: &SysIsColDef) -> Vec<u8> {
    let mut rec = Vec::with_capacity(20);
    rec.push(0x16);
    rec.extend_from_slice(&c.id.to_le_bytes());
    rec.extend_from_slice(&c.intprop.to_le_bytes());
    rec.extend_from_slice(&c.subid.to_le_bytes());
    rec.extend_from_slice(&c.indid.to_le_bytes());
    rec.extend_from_slice(&4u16.to_le_bytes());
    rec.push(0x00);
    rec
}

fn enc_sysrscol(c: &SysRsColDef) -> Vec<u8> {
    let fixed_len = if c.has_col14 { 58 } else { 54 };
    let mut rec = vec![0u8; fixed_len];
    rec[0] = 0x10;
    rec[2..4].copy_from_slice(&(fixed_len as u16).to_le_bytes());
    rec[4..12].copy_from_slice(&c.rsid.to_le_bytes());
    rec[12..16].copy_from_slice(&c.rscolid.to_le_bytes());
    rec[16..20].copy_from_slice(&c.hbcolid.to_le_bytes());
    rec[28..32].copy_from_slice(&c.ti.to_le_bytes());
    rec[32..36].copy_from_slice(&c.cid.to_le_bytes());
    rec[36..38].copy_from_slice(&c.ordkey.to_le_bytes());
    rec[38..40].copy_from_slice(&c.maxinrow.to_le_bytes());
    rec[40..44].copy_from_slice(&c.status.to_le_bytes());
    rec[44..48].copy_from_slice(&c.offset.to_le_bytes());
    rec[48..52].copy_from_slice(&c.nullbit.to_le_bytes());
    rec[52..54].copy_from_slice(&c.bitpos.to_le_bytes());
    let nc: u16 = if c.has_col14 { 14 } else { 13 };
    rec.extend_from_slice(&nc.to_le_bytes());
    rec.extend_from_slice(&[0x00, 0x10]);
    rec
}

fn enc_sysrowset(r: &SysRowsetDef, rcrows: i64) -> Vec<u8> {
    let mut rec = vec![0u8; 57];
    rec[0] = 0x10;
    rec[2..4].copy_from_slice(&57u16.to_le_bytes());
    rec[4..12].copy_from_slice(&r.rowsetid.to_le_bytes());
    rec[12] = r.ownertype;
    rec[13..17].copy_from_slice(&r.idmajor.to_le_bytes());
    rec[17..21].copy_from_slice(&r.idminor.to_le_bytes());
    rec[21..25].copy_from_slice(&r.numpart.to_le_bytes());
    rec[25..29].copy_from_slice(&r.status.to_le_bytes());
    rec[29..31].copy_from_slice(&r.fgidfs.to_le_bytes());
    rec[31..39].copy_from_slice(&rcrows.to_le_bytes());
    rec[39] = r.cmprlevel;
    rec[40] = r.fillfact;
    rec[41..43].copy_from_slice(&r.maxnullbit.to_le_bytes());
    rec[43..47].copy_from_slice(&r.maxleaf.to_le_bytes());
    rec[47..49].copy_from_slice(&r.maxint.to_le_bytes());
    rec[49..51].copy_from_slice(&r.minleaf.to_le_bytes());
    rec[51..53].copy_from_slice(&r.minint.to_le_bytes());
    rec[53..57].copy_from_slice(&r.lockres.to_le_bytes());
    rec.extend_from_slice(&18u16.to_le_bytes());
    rec.extend_from_slice(&[0x00, 0x80, 0x01]);
    rec
}

fn enc_sysclsobj(class: u8, id: i32, status: u32, intprop: u32, name: &str, cr_dt: &[u8; 8]) -> Vec<u8> {
    let nm = encode_utf16le(name);
    let mut rec = vec![0u8; 35];
    rec[0] = 0x30;
    rec[2..4].copy_from_slice(&35u16.to_le_bytes());
    rec[4] = class;
    rec[5..9].copy_from_slice(&id.to_le_bytes());
    rec[9..13].copy_from_slice(&status.to_le_bytes());
    rec[13..17].copy_from_slice(&intprop.to_le_bytes());
    rec[19..27].copy_from_slice(cr_dt);
    rec[27..35].copy_from_slice(cr_dt);
    rec.extend_from_slice(&8u16.to_le_bytes());
    rec.push(0x00);
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + nm.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&nm);
    rec
}

fn enc_sysclsobj_nc(class: u8, id: i32, name: &str) -> Vec<u8> {
    let nm = encode_utf16le(name);
    let mut rec = Vec::with_capacity(10 + nm.len());
    rec.push(0x26);
    rec.push(class);
    rec.extend_from_slice(&id.to_le_bytes());
    rec.extend_from_slice(&1u16.to_le_bytes());
    let end = (rec.len() + 2 + nm.len()) as u16;
    rec.extend_from_slice(&end.to_le_bytes());
    rec.extend_from_slice(&nm);
    rec
}

fn enc_syssingleobjref(r: &SysSingleObjRefDef) -> Vec<u8> {
    let mut rec = vec![0u8; 25];
    rec[0] = 0x10;
    rec[2..4].copy_from_slice(&25u16.to_le_bytes());
    rec[4] = r.class;
    rec[5..9].copy_from_slice(&r.depid.to_le_bytes());
    rec[9..13].copy_from_slice(&r.depsubid.to_le_bytes());
    rec[13..17].copy_from_slice(&r.indepid.to_le_bytes());
    rec[17..21].copy_from_slice(&r.indepsubid.to_le_bytes());
    rec[21..25].copy_from_slice(&r.status.to_le_bytes());
    rec.extend_from_slice(&6u16.to_le_bytes());
    rec.push(0x00);
    rec
}

fn enc_syssingleobjref_nc(r: &SysSingleObjRefDef) -> Vec<u8> {
    let mut rec = Vec::with_capacity(18);
    rec.push(0x06);
    rec.extend_from_slice(&r.indepid.to_le_bytes());
    rec.push(r.class);
    rec.extend_from_slice(&r.indepsubid.to_le_bytes());
    rec.extend_from_slice(&r.depid.to_le_bytes());
    rec.extend_from_slice(&r.depsubid.to_le_bytes());
    rec
}

fn enc_sysobjvalue(v: &SysObjValueDef) -> Vec<u8> {
    let mut rec = vec![0u8; 17];
    let has_var = !v.var0.is_empty() || !v.var1.is_empty();
    rec[0] = if has_var { 0x30 } else { 0x10 };
    rec[2..4].copy_from_slice(&17u16.to_le_bytes());
    rec[4] = v.valclass;
    rec[5..9].copy_from_slice(&v.objid.to_le_bytes());
    rec[9..13].copy_from_slice(&v.subobjid.to_le_bytes());
    rec[13..17].copy_from_slice(&v.valnum.to_le_bytes());
    rec.extend_from_slice(&6u16.to_le_bytes());
    rec.push(v.null_byte);
    if has_var {
        let vars: Vec<&[u8]> = if !v.var1.is_empty() {
            vec![v.var0, v.var1]
        } else {
            vec![v.var0]
        };
        rec.extend_from_slice(&(vars.len() as u16).to_le_bytes());
        let mut end = rec.len() + vars.len() * 2;
        for vp in &vars {
            end += vp.len();
            rec.extend_from_slice(&(end as u16).to_le_bytes());
        }
        for vp in &vars {
            rec.extend_from_slice(vp);
        }
    }
    rec
}

fn enc_sysallocunit_row(
    auid: u64,
    au_type: u8,
    owner_id: u64,
    status: u32,
    fgid: u16,
    alloc: Option<BTreeAllocResult>,
) -> Vec<u8> {
    let mut rec = vec![0u8; 69];
    rec[0] = 0x10;
    rec[2..4].copy_from_slice(&69u16.to_le_bytes());
    rec[4..12].copy_from_slice(&auid.to_le_bytes());
    rec[12] = au_type;
    rec[13..21].copy_from_slice(&owner_id.to_le_bytes());
    rec[21..25].copy_from_slice(&status.to_le_bytes());
    rec[25..27].copy_from_slice(&fgid.to_le_bytes());
    if let Some(a) = alloc {
        if a.pg_first != 0 {
            rec[27..31].copy_from_slice(&a.pg_first.to_le_bytes());
            rec[31..33].copy_from_slice(&1u16.to_le_bytes());
        }
        if a.pg_root != 0 {
            rec[33..37].copy_from_slice(&a.pg_root.to_le_bytes());
            rec[37..39].copy_from_slice(&1u16.to_le_bytes());
        }
        if a.pg_first_iam != 0 {
            rec[39..43].copy_from_slice(&a.pg_first_iam.to_le_bytes());
            rec[43..45].copy_from_slice(&1u16.to_le_bytes());
        }
        rec[45..53].copy_from_slice(&a.pc_used.to_le_bytes());
        rec[53..61].copy_from_slice(&a.pc_data.to_le_bytes());
        rec[61..69].copy_from_slice(&a.pc_reserved.to_le_bytes());
    }
    rec.extend_from_slice(&11u16.to_le_bytes());
    rec.extend_from_slice(&[0x00, 0x00]);
    rec
}

/// Write a system B-tree with custom root-record builder and custom root level (`0` for
/// SQL Server system clustered `idx=1` root pages, `1` for `idx=0`/`idx=2` roots).
#[allow(clippy::too_many_arguments)]
fn write_sys_btree<F>(
    image: &mut MdfFileImage,
    au_obj: u32,
    au_idx: u16,
    leaf_ptype: u8,
    leaf_pminlen: u16,
    recs: &[Vec<u8>],
    max_leaf: usize,
    root_level: u8,
    root_pminlen: u16,
    page_lsn: SqlLsn,
    make_root_rec: F,
) -> Result<BTreeAllocResult, String>
where
    F: Fn(usize, &[u8], u32) -> Vec<u8>,
{
    let mut extents: Vec<u32> = Vec::new();
    let mut rem: Vec<u32> = Vec::new();
    let mut next_p = |img: &mut MdfFileImage| -> Result<u32, String> {
        if let Some(p) = rem.pop() {
            return Ok(p);
        }
        let ext = img.alloc_uniform_extent()?;
        extents.push(ext);
        let base = ext * 8;
        for p in (base + 1..base + 8).rev() {
            rem.push(p);
        }
        Ok(base)
    };

    let mut batches: Vec<Vec<&[u8]>> = Vec::new();
    let mut cur_b: Vec<&[u8]> = Vec::new();
    let mut cur_sz = 0usize;
    for r in recs {
        if !cur_b.is_empty() && cur_sz + r.len() + 2 > max_leaf {
            batches.push(std::mem::take(&mut cur_b));
            cur_sz = 0;
        }
        cur_b.push(r.as_slice());
        cur_sz += r.len() + 2;
    }
    batches.push(cur_b);

    let mut leaf_pids = Vec::with_capacity(batches.len());
    for _ in 0..batches.len() {
        leaf_pids.push(next_p(image)?);
    }

    for (i, batch) in batches.iter().enumerate() {
        let pid = leaf_pids[i];
        let mut pg = [0u8; MDF_PAGE_SIZE];
        let mut cur = MDF_HEADER_SIZE;
        let mut slots = Vec::with_capacity(batch.len());
        for rec in batch {
            pg[cur..cur + rec.len()].copy_from_slice(rec);
            slots.push(cur as u16);
            cur += rec.len();
        }
        let slot_b = slots.len() * 2;
        write_mdf_page_header(
            &mut pg,
            &MdfPageHeaderSpec {
                page_type: leaf_ptype,
                level: 0,
                flag_bits: 0x8000 | MDF_FLAG_CHECKSUM,
                index_id: au_idx,
                prev_page_id: if i > 0 { leaf_pids[i - 1] } else { 0 },
                prev_file_id: if i > 0 { 1 } else { 0 },
                pminlen: leaf_pminlen,
                next_page_id: if i + 1 < leaf_pids.len() {
                    leaf_pids[i + 1]
                } else {
                    0
                },
                next_file_id: if i + 1 < leaf_pids.len() { 1 } else { 0 },
                slot_cnt: slots.len() as u16,
                obj_id: au_obj,
                free_cnt: (MDF_PAGE_SIZE - cur - slot_b) as u16,
                free_data: cur as u16,
                page_id: pid,
                file_id: 1,
                lsn_vlf: page_lsn.vlf,
                lsn_blk: page_lsn.blk,
                lsn_slot: page_lsn.slot,
                ..Default::default()
            },
        );
        for (si, &off) in slots.iter().enumerate() {
            let sp = MDF_PAGE_SIZE - 2 * (si + 1);
            pg[sp..sp + 2].copy_from_slice(&off.to_le_bytes());
        }
        apply_mdf_page_checksum(&mut pg);
        image.pages[pid as usize] = pg;
        image.set_pfs_byte(
            pid as usize,
            PFS_ALLOCATED_UNIFORM | pfs_fullness_code((cur - MDF_HEADER_SIZE) + slot_b),
        );
    }

    let (pg_root, root_cnt) = if leaf_pids.len() == 1 {
        (leaf_pids[0], 0i64)
    } else {
        let rpid = next_p(image)?;
        let mut rpg = [0u8; MDF_PAGE_SIZE];
        let mut cur = MDF_HEADER_SIZE;
        let mut slots = Vec::with_capacity(leaf_pids.len());
        for (i, &cpid) in leaf_pids.iter().enumerate() {
            let irec = make_root_rec(i, batches[i][0], cpid);
            rpg[cur..cur + irec.len()].copy_from_slice(&irec);
            slots.push(cur as u16);
            cur += irec.len();
        }
        let slot_b = slots.len() * 2;
        write_mdf_page_header(
            &mut rpg,
            &MdfPageHeaderSpec {
                page_type: 2,
                level: root_level,
                flag_bits: 0x8000 | MDF_FLAG_CHECKSUM,
                index_id: au_idx,
                pminlen: root_pminlen,
                slot_cnt: slots.len() as u16,
                obj_id: au_obj,
                free_cnt: (MDF_PAGE_SIZE - cur - slot_b) as u16,
                free_data: cur as u16,
                page_id: rpid,
                file_id: 1,
                lsn_vlf: page_lsn.vlf,
                lsn_blk: page_lsn.blk,
                lsn_slot: page_lsn.slot,
                ..Default::default()
            },
        );
        for (si, &off) in slots.iter().enumerate() {
            let sp = MDF_PAGE_SIZE - 2 * (si + 1);
            rpg[sp..sp + 2].copy_from_slice(&off.to_le_bytes());
        }
        apply_mdf_page_checksum(&mut rpg);
        image.pages[rpid as usize] = rpg;
        image.set_pfs_byte(
            rpid as usize,
            PFS_ALLOCATED_UNIFORM | pfs_fullness_code((cur - MDF_HEADER_SIZE) + slot_b),
        );
        (rpid, 1i64)
    };

    let (iam_pid, _) = image.alloc_iam_page_slot()?;
    image.write_iam_page(iam_pid, au_obj, au_idx, &extents)?;
    let pc_data = if leaf_ptype == 1 {
        leaf_pids.len() as i64
    } else {
        0
    };
    let pc_used = (leaf_pids.len() as i64) + root_cnt + 1;
    let pc_reserved = (extents.len() as i64) * 8 + 1;
    Ok(BTreeAllocResult {
        pg_first: leaf_pids[0],
        pg_root,
        pg_first_iam: iam_pid,
        pc_used,
        pc_data,
        pc_reserved,
        row_count: recs.len() as i64,
    })
}

fn fixed_root_builder(
    key_off: usize,
    key_len: usize,
) -> impl Fn(usize, &[u8], u32) -> Vec<u8> {
    move |i, rec, cpid| {
        if i == 0 {
            let zeros = vec![0u8; key_len];
            encode_internal_child_record(&zeros, cpid)
        } else {
            encode_internal_child_record(&rec[key_off..key_off + key_len], cpid)
        }
    }
}

fn rscol_root_builder(i: usize, rec: &[u8], cpid: u32) -> Vec<u8> {
    if i == 0 {
        encode_internal_child_record(&[0u8; 12], cpid)
    } else {
        // sys.sysrscols clustered key is (rsid @ 4..12, hbcolid @ 16..20)
        let mut key = [0u8; 12];
        key[0..8].copy_from_slice(&rec[4..12]);
        key[8..12].copy_from_slice(&rec[16..20]);
        encode_internal_child_record(&key, cpid)
    }
}

fn colpar_nc_root_builder(_i: usize, rec: &[u8], cpid: u32) -> Vec<u8> {
    let name_end = (u16::from_le_bytes([rec[16], rec[17]]) & 0x7FFF) as usize;
    let name = &rec[18..name_end];
    let mut out = Vec::with_capacity(20 + name.len());
    out.push(0x36);
    out.extend_from_slice(&rec[1..7]); // id (4B) + number (2B)
    out.extend_from_slice(&cpid.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&[0x03, 0x00, 0x00, 0x01, 0x00]);
    let end = (out.len() + 2 + name.len()) as u16;
    out.extend_from_slice(&end.to_le_bytes());
    out.extend_from_slice(name);
    out
}

/// Build a complete, `DBCC CHECKDB`-clean empty SQL Server 2022 (`DatabaseVersion = 957`)
/// [`MdfFileImage`] completely from scratch in pure Rust with zero binary templates.
pub fn build_empty_sqlserver_2022_mdf(spec: &BootstrapMdfSpec) -> Result<MdfFileImage, String> {
    let page_lsn = SqlLsn {
        vlf: spec.checkpoint_lsn.vlf,
        blk: spec.checkpoint_lsn.blk.saturating_sub(80).max(16),
        slot: 1,
    };
    let cr_dt = encode_sql_datetime_8b(spec.creation_time);
    let mut image = init_blank_image(spec.max_file_pages, page_lsn);
    write_file_header_page(&mut image, spec, page_lsn);

    // Build lookup from rowsetid -> (idmajor, idminor)
    let rs_info: HashMap<u64, (i32, i32)> = SYS_ROWSETS
        .iter()
        .map(|r| (r.rowsetid, (r.idmajor, r.idminor)))
        .collect();

    // Prepare logical sorted record sets for each non-bootstrap system index `(idmajor, idminor)`
    let mut records_by_idx: HashMap<(i32, i32), Vec<Vec<u8>>> = HashMap::new();

    // obj=3 (sysrscols)
    let rscols: Vec<Vec<u8>> = SYS_RSCOLS.iter().map(enc_sysrscol).collect();
    records_by_idx.insert((3, 1), rscols);

    // obj=8 (sysfiles1)
    records_by_idx.insert(
        (8, 0),
        vec![
            enc_sysfiles1(1, 0x02, &spec.logical_data_name, &spec.physical_data_name),
            enc_sysfiles1(2, 0x42, &spec.logical_log_name, &spec.physical_log_name),
        ],
    );

    // obj=20 (sysdbfiles)
    records_by_idx.insert(
        (20, 1),
        vec![
            enc_sysdbfiles(1, &spec.physical_data_name),
            enc_sysdbfiles(2, &spec.physical_log_name),
        ],
    );

    // obj=23 (sysphfg)
    records_by_idx.insert((23, 1), vec![enc_sysphfg()]);

    // obj=24 (sysprufiles)
    records_by_idx.insert(
        (24, 1),
        vec![
            enc_sysprufiles(
                1,
                false,
                spec.max_file_pages as u32,
                spec.data_file_guid,
                &spec.logical_data_name,
                &spec.physical_data_name,
            ),
            enc_sysprufiles(
                2,
                true,
                spec.max_file_pages as u32,
                spec.log_file_guid,
                &spec.logical_log_name,
                &spec.physical_log_name,
            ),
        ],
    );

    // obj=27 (sysowners: idx=1, 2, 3)
    records_by_idx.insert((27, 1), SYS_OWNERS.iter().map(|o| enc_sysowner(o, &cr_dt)).collect());
    let mut ow2: Vec<(&SysOwnerDef, Vec<u8>)> = SYS_OWNERS
        .iter()
        .map(|o| (o, enc_sysowner_nc2(o)))
        .collect();
    ow2.sort_by(|a, b| {
        a.0.name
            .to_ascii_lowercase()
            .cmp(&b.0.name.to_ascii_lowercase())
            .then_with(|| a.0.id.cmp(&b.0.id))
    });
    records_by_idx.insert((27, 2), ow2.into_iter().map(|(_, r)| r).collect());
    let mut ow3: Vec<(&SysOwnerDef, Vec<u8>)> = SYS_OWNERS
        .iter()
        .map(|o| (o, enc_sysowner_nc3(o)))
        .collect();
    ow3.sort_by(|a, b| a.0.sid.cmp(&b.0.sid).then_with(|| a.0.id.cmp(&b.0.id)));
    records_by_idx.insert((27, 3), ow3.into_iter().map(|(_, r)| r).collect());

    // obj=34 (sysschobjs: idx=1, 2, 3, 4)
    records_by_idx.insert(
        (34, 1),
        SYS_SCHOBJS.iter().map(|o| enc_sysschobj(o, &cr_dt)).collect(),
    );
    let mut s2: Vec<(&SysObjDef, Vec<u8>)> =
        SYS_SCHOBJS.iter().map(|o| (o, enc_sysschobj_nc1(o))).collect();
    s2.sort_by(|a, b| {
        (a.0.nsclass, a.0.nsid, a.0.name.to_ascii_lowercase(), a.0.id).cmp(&(
            b.0.nsclass,
            b.0.nsid,
            b.0.name.to_ascii_lowercase(),
            b.0.id,
        ))
    });
    records_by_idx.insert((34, 2), s2.into_iter().map(|(_, r)| r).collect());
    let mut s3: Vec<(&SysObjDef, Vec<u8>)> =
        SYS_SCHOBJS.iter().map(|o| (o, enc_sysschobj_nc2(o))).collect();
    s3.sort_by(|a, b| {
        (a.0.name.to_ascii_lowercase(), a.0.nsid, a.0.nsclass, a.0.id).cmp(&(
            b.0.name.to_ascii_lowercase(),
            b.0.nsid,
            b.0.nsclass,
            b.0.id,
        ))
    });
    records_by_idx.insert((34, 3), s3.into_iter().map(|(_, r)| r).collect());
    let mut s4: Vec<(&SysObjDef, Vec<u8>)> =
        SYS_SCHOBJS.iter().map(|o| (o, enc_sysschobj_nc3(o))).collect();
    s4.sort_by_key(|(o, _)| (o.pid, o.pclass, o.id));
    records_by_idx.insert((34, 4), s4.into_iter().map(|(_, r)| r).collect());

    // obj=41 (syscolpars: idx=1, 2)
    records_by_idx.insert((41, 1), SYS_COLPARS.iter().map(enc_syscolpar).collect());
    let mut c2: Vec<(&SysColParDef, Vec<u8>)> =
        SYS_COLPARS.iter().map(|c| (c, enc_syscolpar_nc(c))).collect();
    c2.sort_by(|a, b| {
        (a.0.id, a.0.number, a.0.name.to_ascii_lowercase(), a.0.colid).cmp(&(
            b.0.id,
            b.0.number,
            b.0.name.to_ascii_lowercase(),
            b.0.colid,
        ))
    });
    records_by_idx.insert((41, 2), c2.into_iter().map(|(_, r)| r).collect());

    // obj=50 (sysscalartypes: idx=1, 2, 3)
    records_by_idx.insert(
        (50, 1),
        SYS_SCALARTYPES
            .iter()
            .map(|t| enc_sysscalartype(t, &cr_dt))
            .collect(),
    );
    let mut t2: Vec<(&SysScalarTypeDef, Vec<u8>)> = SYS_SCALARTYPES
        .iter()
        .map(|t| (t, enc_sysscalartype_nc(t)))
        .collect();
    t2.sort_by(|a, b| {
        (a.0.schid, a.0.name.to_ascii_lowercase(), a.0.id).cmp(&(
            b.0.schid,
            b.0.name.to_ascii_lowercase(),
            b.0.id,
        ))
    });
    let t2_recs: Vec<Vec<u8>> = t2.into_iter().map(|(_, r)| r).collect();
    records_by_idx.insert((50, 2), t2_recs.clone());
    records_by_idx.insert((50, 3), t2_recs);

    // obj=54 (sysidxstats: idx=1, 2)
    records_by_idx.insert((54, 1), SYS_IDXSTATS.iter().map(enc_sysidxstat).collect());
    let mut i2: Vec<(&SysIdxStatDef, Vec<u8>)> = SYS_IDXSTATS
        .iter()
        .map(|s| (s, enc_sysidxstat_nc(s)))
        .collect();
    i2.sort_by(|a, b| {
        let an = a.0.name.map(|s| s.to_ascii_lowercase());
        let bn = b.0.name.map(|s| s.to_ascii_lowercase());
        (an, a.0.id, a.0.indid).cmp(&(bn, b.0.id, b.0.indid))
    });
    records_by_idx.insert((54, 2), i2.into_iter().map(|(_, r)| r).collect());

    // obj=55 (sysiscols: idx=1, 2)
    records_by_idx.insert((55, 1), SYS_ISCOLS.iter().map(enc_sysiscol).collect());
    let mut ic2: Vec<(&SysIsColDef, Vec<u8>)> =
        SYS_ISCOLS.iter().map(|c| (c, enc_sysiscol_nc(c))).collect();
    ic2.sort_by_key(|(c, _)| (c.id, c.intprop, c.subid, c.indid));
    records_by_idx.insert((55, 2), ic2.into_iter().map(|(_, r)| r).collect());

    // obj=60 (sysobjvalues: 6 core valclass 7/10 rows)
    let mut ov: Vec<(&SysObjValueDef, Vec<u8>)> = SYS_OBJVALUES_CORE
        .iter()
        .map(|v| (v, enc_sysobjvalue(v)))
        .collect();
    ov.sort_by_key(|(v, _)| (v.valclass, v.objid, v.subobjid, v.valnum));
    records_by_idx.insert((60, 1), ov.into_iter().map(|(_, r)| r).collect());

    // obj=64 (sysclsobjs: idx=1, 2)
    records_by_idx.insert(
        (64, 1),
        SYS_CLSOBJS
            .iter()
            .map(|c| enc_sysclsobj(c.class, c.id, c.status, c.intprop, c.name, &cr_dt))
            .collect(),
    );
    let mut cl2: Vec<(_, Vec<u8>)> = SYS_CLSOBJS
        .iter()
        .map(|c| (c, enc_sysclsobj_nc(c.class, c.id, c.name)))
        .collect();
    cl2.sort_by(|a, b| {
        (a.0.name.to_ascii_lowercase(), a.0.class, a.0.id).cmp(&(
            b.0.name.to_ascii_lowercase(),
            b.0.class,
            b.0.id,
        ))
    });
    records_by_idx.insert((64, 2), cl2.into_iter().map(|(_, r)| r).collect());

    // obj=74 (syssingleobjrefs: idx=1, 2)
    records_by_idx.insert(
        (74, 1),
        SYS_SINGLEOBJREFS.iter().map(enc_syssingleobjref).collect(),
    );
    let mut sr2: Vec<(&SysSingleObjRefDef, Vec<u8>)> = SYS_SINGLEOBJREFS
        .iter()
        .map(|r| (r, enc_syssingleobjref_nc(r)))
        .collect();
    sr2.sort_by_key(|(r, _)| (r.indepid, r.class, r.indepsubid, r.depid, r.depsubid));
    records_by_idx.insert((74, 2), sr2.into_iter().map(|(_, r)| r).collect());

    // Pass 0: SQL Server's filemgr.cpp requires `sys.sysfiles1` (obj=8) at fixed page (1:32) (extent 4).
    let mut alloc_results: HashMap<u64, BTreeAllocResult> = HashMap::new();
    let mut rcrows_by_owner: HashMap<u64, i64> = HashMap::new();
    {
        let sf1_ext = image.alloc_specific_uniform_extent(4)?; // page 32..39
        let sf1_pid = sf1_ext * 8; // 32
        let sf1_recs = records_by_idx
            .get(&(8, 0))
            .ok_or_else(|| "Missing sysfiles1 records".to_string())?;
        let mut pg = [0u8; MDF_PAGE_SIZE];
        let mut cur = MDF_HEADER_SIZE;
        let mut slots = Vec::with_capacity(sf1_recs.len());
        for rec in sf1_recs {
            pg[cur..cur + rec.len()].copy_from_slice(rec);
            slots.push(cur as u16);
            cur += rec.len();
        }
        let slot_b = slots.len() * 2;
        write_mdf_page_header(
            &mut pg,
            &MdfPageHeaderSpec {
                page_type: 1,
                level: 0,
                flag_bits: 0x8000 | MDF_FLAG_CHECKSUM,
                index_id: 0,
                pminlen: 786,
                slot_cnt: slots.len() as u16,
                obj_id: 8,
                free_cnt: (MDF_PAGE_SIZE - cur - slot_b) as u16,
                free_data: cur as u16,
                page_id: sf1_pid,
                file_id: 1,
                lsn_vlf: page_lsn.vlf,
                lsn_blk: page_lsn.blk,
                lsn_slot: page_lsn.slot,
                ..Default::default()
            },
        );
        for (si, &off) in slots.iter().enumerate() {
            let sp = MDF_PAGE_SIZE - 2 * (si + 1);
            pg[sp..sp + 2].copy_from_slice(&off.to_le_bytes());
        }
        apply_mdf_page_checksum(&mut pg);
        image.pages[sf1_pid as usize] = pg;
        image.set_pfs_byte(
            sf1_pid as usize,
            PFS_ALLOCATED_UNIFORM | pfs_fullness_code((cur - MDF_HEADER_SIZE) + slot_b),
        );
        let (iam_pid, _) = image.alloc_iam_page_slot()?;
        image.write_iam_page(iam_pid, 8, 0, &[sf1_ext])?;
        rcrows_by_owner.insert(524288, sf1_recs.len() as i64);
        alloc_results.insert(
            524288,
            BTreeAllocResult {
                pg_first: sf1_pid,
                pg_root: sf1_pid,
                pg_first_iam: iam_pid,
                pc_used: 2,
                pc_data: 1,
                pc_reserved: 9,
                row_count: sf1_recs.len() as i64,
            },
        );
    }

    // Pass 1: Write all non-(5, 7, 8) allocation units that have pages
    for au in SYS_ALLOCUNITS {
        let &(idmajor, idminor) = rs_info.get(&au.owner_id).unwrap_or(&(0, 0));
        if idmajor == 5 || idmajor == 7 || idmajor == 8 {
            continue;
        }
        if !au.has_pages || au.au_type != 1 {
            continue;
        }
        let au_obj = ((au.auid >> 16) & 0xFFFF_FFFF) as u32;
        let au_idx = ((au.auid >> 48) & 0xFFFF) as u16;
        let leaf_ptype: u8 = if idminor <= 1 { 1 } else { 2 };
        let empty = Vec::new();
        let recs = records_by_idx.get(&(idmajor, idminor)).unwrap_or(&empty);
        rcrows_by_owner.insert(au.owner_id, recs.len() as i64);

        let res = match (idmajor, idminor) {
            (3, _) => write_sys_btree(
                &mut image,
                au_obj,
                au_idx,
                leaf_ptype,
                au.leaf_pminlen,
                recs,
                5500,
                1,
                19,
                page_lsn,
                rscol_root_builder,
            )?,
            (34, 1) => write_sys_btree(
                &mut image,
                au_obj,
                au_idx,
                leaf_ptype,
                au.leaf_pminlen,
                recs,
                5500,
                0,
                11,
                page_lsn,
                fixed_root_builder(4, 4),
            )?,
            (41, 1) => write_sys_btree(
                &mut image,
                au_obj,
                au_idx,
                leaf_ptype,
                au.leaf_pminlen,
                recs,
                5500,
                0,
                17,
                page_lsn,
                fixed_root_builder(4, 10),
            )?,
            (41, 2) => write_sys_btree(
                &mut image,
                au_obj,
                au_idx,
                leaf_ptype,
                au.leaf_pminlen,
                recs,
                5500,
                1,
                13,
                page_lsn,
                colpar_nc_root_builder,
            )?,
            (54, 1) => write_sys_btree(
                &mut image,
                au_obj,
                au_idx,
                leaf_ptype,
                au.leaf_pminlen,
                recs,
                5500,
                0,
                15,
                page_lsn,
                fixed_root_builder(4, 8),
            )?,
            (55, 1) => write_sys_btree(
                &mut image,
                au_obj,
                au_idx,
                leaf_ptype,
                au.leaf_pminlen,
                recs,
                5500,
                0,
                19,
                page_lsn,
                fixed_root_builder(4, 12),
            )?,
            (55, 2) => write_sys_btree(
                &mut image,
                au_obj,
                au_idx,
                leaf_ptype,
                au.leaf_pminlen,
                recs,
                5500,
                1,
                23,
                page_lsn,
                fixed_root_builder(1, 16),
            )?,
            _ => write_sys_btree(
                &mut image,
                au_obj,
                au_idx,
                leaf_ptype,
                au.leaf_pminlen,
                recs,
                8000,
                1,
                15,
                page_lsn,
                fixed_root_builder(4, 8),
            )?,
        };
        alloc_results.insert(au.auid, res);
    }

    // Pass 2: Write obj=5 (sysrowsets) with exact generated row counts
    let mut rs_sorted: Vec<&SysRowsetDef> = SYS_ROWSETS.iter().collect();
    rs_sorted.sort_by_key(|r| r.rowsetid);
    let rs_recs: Vec<Vec<u8>> = rs_sorted
        .iter()
        .map(|r| {
            let rc = if r.idmajor == 5 {
                SYS_ROWSETS.len() as i64
            } else if r.idmajor == 7 {
                SYS_ALLOCUNITS.len() as i64
            } else {
                *rcrows_by_owner.get(&r.rowsetid).unwrap_or(&0)
            };
            enc_sysrowset(r, rc)
        })
        .collect();
    let rs5_alloc = write_sys_btree(
        &mut image,
        5,
        0,
        1,
        39,
        &rs_recs,
        5500,
        1,
        15,
        page_lsn,
        fixed_root_builder(4, 8),
    )?;
    alloc_results.insert(0x0000_0000_0005_0000, rs5_alloc);

    // Pass 3: Pre-allocate exact pages for obj=7 idx=0 (3 leaves + 1 root + IAM) and idx=2 (1 leaf + IAM)
    let ext_au7 = image.alloc_uniform_extent()?;
    let au7_leaves = [ext_au7 * 8, ext_au7 * 8 + 1, ext_au7 * 8 + 2];
    let au7_root = ext_au7 * 8 + 3;
    let (au7_iam, _) = image.alloc_iam_page_slot()?;
    image.write_iam_page(au7_iam, 7, 0, &[ext_au7])?;

    let ext_au7_nc = image.alloc_uniform_extent()?;
    let au7_nc_leaf = ext_au7_nc * 8;
    let (au7_nc_iam, _) = image.alloc_iam_page_slot()?;
    image.write_iam_page(au7_nc_iam, 7, 2, &[ext_au7_nc])?;

    alloc_results.insert(
        0x0000_0000_0007_0000,
        BTreeAllocResult {
            pg_first: au7_leaves[0],
            pg_root: au7_root,
            pg_first_iam: au7_iam,
            pc_used: 5,
            pc_data: 3,
            pc_reserved: 9,
            row_count: SYS_ALLOCUNITS.len() as i64,
        },
    );
    alloc_results.insert(
        0x0002_0000_0007_0000,
        BTreeAllocResult {
            pg_first: au7_nc_leaf,
            pg_root: au7_nc_leaf,
            pg_first_iam: au7_nc_iam,
            pc_used: 2,
            pc_data: 0,
            pc_reserved: 9,
            row_count: SYS_ALLOCUNITS.len() as i64,
        },
    );

    // Encode and sort obj=7 idx=0 and idx=2 records
    let mut au0_rows: Vec<(u64, Vec<u8>)> = Vec::with_capacity(SYS_ALLOCUNITS.len());
    let mut au2_rows: Vec<((u64, u8, u64), Vec<u8>)> = Vec::with_capacity(SYS_ALLOCUNITS.len());
    for au in SYS_ALLOCUNITS {
        let rec = enc_sysallocunit_row(
            au.auid,
            au.au_type,
            au.owner_id,
            au.status,
            au.fgid,
            alloc_results.get(&au.auid).copied(),
        );
        au0_rows.push((au.auid, rec));

        let mut nc = Vec::with_capacity(21);
        nc.push(0x16);
        nc.extend_from_slice(&au.owner_id.to_le_bytes());
        nc.push(au.au_type);
        nc.extend_from_slice(&au.auid.to_le_bytes());
        nc.extend_from_slice(&3u16.to_le_bytes());
        nc.push(0x00);
        au2_rows.push(((au.owner_id, au.au_type, au.auid), nc));
    }
    au0_rows.sort_by_key(|(k, _)| *k);
    au2_rows.sort_by_key(|(k, _)| *k);

    // Write obj=7 idx=0 across 3 leaves + 1 root
    let split1 = au0_rows.len().min(90);
    let split2 = au0_rows.len().min(180);
    let chunks: [&[(u64, Vec<u8>)]; 3] = [
        &au0_rows[..split1],
        &au0_rows[split1..split2],
        &au0_rows[split2..],
    ];
    for (i, ch) in chunks.iter().enumerate() {
        let pid = au7_leaves[i];
        let mut pg = [0u8; MDF_PAGE_SIZE];
        let mut cur = MDF_HEADER_SIZE;
        let mut slots = Vec::with_capacity(ch.len());
        for (_, rec) in *ch {
            pg[cur..cur + rec.len()].copy_from_slice(rec);
            slots.push(cur as u16);
            cur += rec.len();
        }
        let slot_b = slots.len() * 2;
        write_mdf_page_header(
            &mut pg,
            &MdfPageHeaderSpec {
                page_type: 1,
                level: 0,
                flag_bits: 0x8000 | MDF_FLAG_CHECKSUM,
                index_id: 0,
                prev_page_id: if i > 0 { au7_leaves[i - 1] } else { 0 },
                prev_file_id: if i > 0 { 1 } else { 0 },
                pminlen: 69,
                next_page_id: if i + 1 < 3 { au7_leaves[i + 1] } else { 0 },
                next_file_id: if i + 1 < 3 { 1 } else { 0 },
                slot_cnt: slots.len() as u16,
                obj_id: 7,
                free_cnt: (MDF_PAGE_SIZE - cur - slot_b) as u16,
                free_data: cur as u16,
                page_id: pid,
                file_id: 1,
                lsn_vlf: page_lsn.vlf,
                lsn_blk: page_lsn.blk,
                lsn_slot: page_lsn.slot,
                ..Default::default()
            },
        );
        for (si, &off) in slots.iter().enumerate() {
            let sp = MDF_PAGE_SIZE - 2 * (si + 1);
            pg[sp..sp + 2].copy_from_slice(&off.to_le_bytes());
        }
        apply_mdf_page_checksum(&mut pg);
        image.pages[pid as usize] = pg;
        image.set_pfs_byte(
            pid as usize,
            PFS_ALLOCATED_UNIFORM | pfs_fullness_code((cur - MDF_HEADER_SIZE) + slot_b),
        );
    }

    let mut r7 = [0u8; MDF_PAGE_SIZE];
    let mut cur = MDF_HEADER_SIZE;
    let mut rslots = Vec::with_capacity(3);
    for (i, ch) in chunks.iter().enumerate() {
        let key = if i == 0 {
            [0u8; 8]
        } else {
            ch[0].1[4..12].try_into().unwrap()
        };
        let irec = encode_internal_child_record(&key, au7_leaves[i]);
        r7[cur..cur + irec.len()].copy_from_slice(&irec);
        rslots.push(cur as u16);
        cur += irec.len();
    }
    let rslot_b = rslots.len() * 2;
    write_mdf_page_header(
        &mut r7,
        &MdfPageHeaderSpec {
            page_type: 2,
            level: 1,
            flag_bits: 0x8000 | MDF_FLAG_CHECKSUM,
            index_id: 0,
            pminlen: 15,
            slot_cnt: rslots.len() as u16,
            obj_id: 7,
            free_cnt: (MDF_PAGE_SIZE - cur - rslot_b) as u16,
            free_data: cur as u16,
            page_id: au7_root,
            file_id: 1,
            lsn_vlf: page_lsn.vlf,
            lsn_blk: page_lsn.blk,
            lsn_slot: page_lsn.slot,
            ..Default::default()
        },
    );
    for (si, &off) in rslots.iter().enumerate() {
        let sp = MDF_PAGE_SIZE - 2 * (si + 1);
        r7[sp..sp + 2].copy_from_slice(&off.to_le_bytes());
    }
    apply_mdf_page_checksum(&mut r7);
    image.pages[au7_root as usize] = r7;
    image.set_pfs_byte(
        au7_root as usize,
        PFS_ALLOCATED_UNIFORM | pfs_fullness_code((cur - MDF_HEADER_SIZE) + rslot_b),
    );

    // Write obj=7 idx=2 leaf page
    let mut nc7 = [0u8; MDF_PAGE_SIZE];
    let mut cur2 = MDF_HEADER_SIZE;
    let mut nslots = Vec::with_capacity(au2_rows.len());
    for (_, rec) in &au2_rows {
        nc7[cur2..cur2 + rec.len()].copy_from_slice(rec);
        nslots.push(cur2 as u16);
        cur2 += rec.len();
    }
    let nslot_b = nslots.len() * 2;
    write_mdf_page_header(
        &mut nc7,
        &MdfPageHeaderSpec {
            page_type: 2,
            level: 0,
            flag_bits: 0x8000 | MDF_FLAG_CHECKSUM,
            index_id: 2,
            pminlen: 18,
            slot_cnt: nslots.len() as u16,
            obj_id: 7,
            free_cnt: (MDF_PAGE_SIZE - cur2 - nslot_b) as u16,
            free_data: cur2 as u16,
            page_id: au7_nc_leaf,
            file_id: 1,
            lsn_vlf: page_lsn.vlf,
            lsn_blk: page_lsn.blk,
            lsn_slot: page_lsn.slot,
            ..Default::default()
        },
    );
    for (si, &off) in nslots.iter().enumerate() {
        let sp = MDF_PAGE_SIZE - 2 * (si + 1);
        nc7[sp..sp + 2].copy_from_slice(&off.to_le_bytes());
    }
    apply_mdf_page_checksum(&mut nc7);
    image.pages[au7_nc_leaf as usize] = nc7;
    image.set_pfs_byte(
        au7_nc_leaf as usize,
        PFS_ALLOCATED_UNIFORM | pfs_fullness_code((cur2 - MDF_HEADER_SIZE) + nslot_b),
    );

    // Finally write Boot (page 9) referencing au7_leaves[0] and refresh allocation page checksums
    write_boot_page(&mut image, spec, au7_leaves[0], page_lsn);
    apply_mdf_page_checksum(&mut image.pages[1]);
    apply_mdf_page_checksum(&mut image.pages[2]);
    apply_mdf_page_checksum(&mut image.pages[3]);
    apply_mdf_page_checksum(&mut image.pages[6]);

    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::script::procedural::mdf_checksum::verify_mdf_page_checksum;
    use chrono::NaiveDate;

    fn sample_spec() -> BootstrapMdfSpec {
        BootstrapMdfSpec {
            database_name: "UnitTestDb".to_string(),
            logical_data_name: "UnitTestDb".to_string(),
            physical_data_name: "/var/opt/mssql/data/UnitTestDb.mdf".to_string(),
            logical_log_name: "UnitTestDb_log".to_string(),
            physical_log_name: "/var/opt/mssql/data/UnitTestDb_log.ldf".to_string(),
            binding_id: Uuid::from_u128(0x1111_2222_3333_4444_5555_6666_7777_8888),
            family_guid: Uuid::from_u128(0xAAAA_BBBB_CCCC_DDDD_EEEE_FFFF_0000_1111),
            recovery_fork_id: Uuid::from_u128(0x9999_8888_7777_6666_5555_4444_3333_2222),
            data_file_guid: Uuid::from_u128(0x0102_0304_0506_0708_090A_0B0C_0D0E_0F10),
            log_file_guid: Uuid::from_u128(0x1020_3040_5060_7080_90A0_B0C0_D0E0_F000),
            creation_time: NaiveDate::from_ymd_opt(2026, 4, 16)
                .unwrap()
                .and_hms_opt(12, 0, 0)
                .unwrap(),
            checkpoint_lsn: SqlLsn {
                vlf: 42,
                blk: 288,
                slot: 1,
            },
            max_file_pages: 1024,
        }
    }

    #[test]
    fn sysfiles1_is_always_allocated_at_fixed_page_32() {
        let spec = sample_spec();
        let img = build_empty_sqlserver_2022_mdf(&spec).expect("build bootstrap mdf");
        let p32 = &img.pages[32];
        assert_eq!(p32[0], 1, "page 32 header_version");
        assert_eq!(p32[1], 1, "page 32 must be DATA_PAGE");
        assert_eq!(u32::from_le_bytes(p32[24..28].try_into().unwrap()), 8, "obj=8 (sysfiles1)");
        assert_eq!(
            u16::from_le_bytes(p32[14..16].try_into().unwrap()),
            786,
            "sysfiles1 pminlen must equal 786"
        );
        assert_eq!(u16::from_le_bytes(p32[22..24].try_into().unwrap()), 2, "2 files (MDF+LDF)");
        assert!(verify_mdf_page_checksum(p32));
    }

    #[test]
    fn sysprufiles_file_guid_matches_page0_file_header_guid() {
        let spec = sample_spec();
        let img = build_empty_sqlserver_2022_mdf(&spec).expect("build bootstrap mdf");
        let expected = spec.data_file_guid.to_bytes_le();

        // Page 0 (FileHeader) slot 23 at rec offset 0x13A..0x14A
        let p0_rec = &img.pages[0][MDF_HEADER_SIZE..];
        assert_eq!(&p0_rec[0x13A..0x14A], &expected);

        // obj=24 (sysprufiles) slot 0 must store data_file_guid at exact rec offset 54..70
        let pru_page = img
            .pages
            .iter()
            .find(|pg| pg[0] == 1 && pg[1] == 1 && u32::from_le_bytes(pg[24..28].try_into().unwrap()) == 24)
            .expect("sysprufiles page");
        let slot0 = u16::from_le_bytes(pru_page[MDF_PAGE_SIZE - 2..MDF_PAGE_SIZE].try_into().unwrap()) as usize;
        assert_eq!(&pru_page[slot0 + 54..slot0 + 70], &expected);
    }

    #[test]
    fn sysrscols_root_separators_use_rsid_and_hbcolid_and_leaves_are_strictly_ordered() {
        let spec = sample_spec();
        let img = build_empty_sqlserver_2022_mdf(&spec).expect("build bootstrap mdf");

        let root = img
            .pages
            .iter()
            .find(|pg| pg[0] == 1 && pg[1] == 2 && pg[3] == 1 && u32::from_le_bytes(pg[24..28].try_into().unwrap()) == 3)
            .expect("sysrscols level-1 root");
        let rslots = u16::from_le_bytes(root[22..24].try_into().unwrap()) as usize;
        assert!(rslots >= 2, "sysrscols should span multiple leaves");

        let mut prev_high: Option<(u64, i32)> = None;
        for s in 0..rslots {
            let sp = MDF_PAGE_SIZE - 2 * (s + 1);
            let off = u16::from_le_bytes([root[sp], root[sp + 1]]) as usize;
            let sep_rsid = u64::from_le_bytes(root[off + 1..off + 9].try_into().unwrap());
            let sep_hbcolid = i32::from_le_bytes(root[off + 9..off + 13].try_into().unwrap());
            let child_pid = u32::from_le_bytes(root[off + 13..off + 17].try_into().unwrap()) as usize;

            let leaf = &img.pages[child_pid];
            let lslots = u16::from_le_bytes(leaf[22..24].try_into().unwrap()) as usize;
            assert!(lslots > 0);

            let first_off = u16::from_le_bytes(leaf[MDF_PAGE_SIZE - 2..MDF_PAGE_SIZE].try_into().unwrap()) as usize;
            let first_rsid = u64::from_le_bytes(leaf[first_off + 4..first_off + 12].try_into().unwrap());
            let first_hbcolid = i32::from_le_bytes(leaf[first_off + 16..first_off + 20].try_into().unwrap());
            if s > 0 {
                assert_eq!(
                    (sep_rsid, sep_hbcolid),
                    (first_rsid, first_hbcolid),
                    "root slot {s} separator must match child leaf ({child_pid}) first (rsid, hbcolid)"
                );
            }
            if let Some(prev) = prev_high {
                assert!(
                    prev < (first_rsid, first_hbcolid),
                    "leaf {child_pid} first key {:?} must exceed previous leaf high key {:?}",
                    (first_rsid, first_hbcolid),
                    prev
                );
            }

            let last_sp = MDF_PAGE_SIZE - 2 * lslots;
            let last_off = u16::from_le_bytes([leaf[last_sp], leaf[last_sp + 1]]) as usize;
            let last_rsid = u64::from_le_bytes(leaf[last_off + 4..last_off + 12].try_into().unwrap());
            let last_hbcolid = i32::from_le_bytes(leaf[last_off + 16..last_off + 20].try_into().unwrap());
            prev_high = Some((last_rsid, last_hbcolid));
        }
    }

    #[test]
    fn all_bootstrap_pages_have_valid_checksums_and_consistent_boot_and_dcm() {
        let spec = sample_spec();
        let img = build_empty_sqlserver_2022_mdf(&spec).expect("build bootstrap mdf");

        for (pid, pg) in img.pages.iter().enumerate() {
            if pg.iter().all(|&b| b == 0) {
                continue;
            }
            assert_eq!(pg[0], 1, "non-zero page {pid} must have header_version=1");
            assert!(verify_mdf_page_checksum(pg), "page {pid} checksum mismatch");
        }

        // DCM page 6 must mark extents 0..2
        assert_eq!(img.pages[6][194], 0x07);

        // Boot page 9 dbi_firstSysIndexes must point to sysallocunits (obj=7) first leaf
        let boot_rec = &img.pages[9][MDF_HEADER_SIZE..];
        let au7_first = u32::from_le_bytes(boot_rec[0x204..0x208].try_into().unwrap()) as usize;
        assert_eq!(img.pages[au7_first][1], 1);
        assert_eq!(
            u32::from_le_bytes(img.pages[au7_first][24..28].try_into().unwrap()),
            7
        );
    }

    #[test]
    fn bootstrap_mdf_generation_is_deterministic_for_identical_spec() {
        let spec = sample_spec();
        let a = build_empty_sqlserver_2022_mdf(&spec).expect("first build");
        let b = build_empty_sqlserver_2022_mdf(&spec).expect("second build");
        assert_eq!(a.to_contiguous_bytes(), b.to_contiguous_bytes());
    }

    #[test]
    fn pure_rscol_root_builder_uses_zeros_for_slot0_and_rsid_hbcolid_otherwise() {
        let mut leaf_rec = vec![0u8; 54];
        leaf_rec[4..12].copy_from_slice(&0x0100_0000_006C_0000u64.to_le_bytes()); // rsid
        leaf_rec[12..16].copy_from_slice(&1i32.to_le_bytes()); // rscolid (must NOT be used)
        leaf_rec[16..20].copy_from_slice(&5i32.to_le_bytes()); // hbcolid (MUST be used)

        let slot0 = rscol_root_builder(0, &leaf_rec, 16);
        assert_eq!(&slot0[1..13], &[0u8; 12]);
        assert_eq!(u32::from_le_bytes(slot0[13..17].try_into().unwrap()), 16);

        let slot1 = rscol_root_builder(1, &leaf_rec, 31);
        assert_eq!(
            u64::from_le_bytes(slot1[1..9].try_into().unwrap()),
            0x0100_0000_006C_0000u64
        );
        assert_eq!(i32::from_le_bytes(slot1[9..13].try_into().unwrap()), 5);
        assert_eq!(u32::from_le_bytes(slot1[13..17].try_into().unwrap()), 31);
    }
}

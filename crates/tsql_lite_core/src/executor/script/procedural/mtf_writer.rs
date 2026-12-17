//! Clean-room Microsoft Tape Format (MTF 1.0) `.bak` writer for SQL Server 2022.
//!
//! Serializes a valid uncompressed SQL Server MTF 1.0 backup stream:
//! `TAPE` (+ `RAID`) -> `SFMB` -> `SSET` -> `VOLB` -> `MSCI` (+ `MQCI`) ->
//! `MSDA` (+ `MQDA` 8KB MDF pages) -> `MSTL` (+ `MQTL` LDF log stream) ->
//! `MSLS` (+ final `MQCI`) -> `SFMB` -> `ESET` (+ `OTCP` + `TSMP`) ->
//! `ESET` -> `SFMB`.

use chrono::{Datelike, NaiveDateTime, Timelike};
use uuid::Uuid;

use super::mdf::MDF_PAGE_SIZE;
use super::mtf::mtf_xor_checksum;

const MTF_FLB: usize = 1024;
const MTF_SECTOR_ALIGN: usize = 4096;
const MTF_OS_ID_NT: u8 = 14; // 0x0E
const MTF_OS_VER: u8 = 1;
const SQL_2022_DB_VERSION: u16 = 957; // 0x03BD
const SQL_2022_COMPAT_LEVEL: u8 = 160; // 0xA0

/// 10-byte SQL Server Log Sequence Number (`vlf_seq : block_offset : slot_id`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub struct SqlLsn {
    pub vlf: u32,
    pub blk: u32,
    pub slot: u16,
}

impl SqlLsn {
    #[allow(dead_code)]
    pub const ZERO: Self = Self {
        vlf: 0,
        blk: 0,
        slot: 0,
    };

    pub fn encode(self) -> [u8; 10] {
        let mut out = [0u8; 10];
        out[0..4].copy_from_slice(&self.vlf.to_le_bytes());
        out[4..8].copy_from_slice(&self.blk.to_le_bytes());
        out[8..10].copy_from_slice(&self.slot.to_le_bytes());
        out
    }
}

/// Encode a `NaiveDateTime` into MTF 1.0 5-byte bit-packed `MTF_DATE_TIME`
/// (exact inverse of [`super::mtf::decode_mtf_datetime`]).
pub fn encode_mtf_datetime(dt: NaiveDateTime) -> [u8; 5] {
    let year = (dt.year().clamp(0, 16383)) as u64;
    let month = dt.month() as u64;
    let day = dt.day() as u64;
    let hour = dt.hour() as u64;
    let min = dt.minute() as u64;
    let sec = dt.second().min(59) as u64;
    let v: u64 = (year << 26) | (month << 22) | (day << 17) | (hour << 12) | (min << 6) | sec;
    [
        ((v >> 32) & 0xFF) as u8,
        ((v >> 24) & 0xFF) as u8,
        ((v >> 16) & 0xFF) as u8,
        ((v >> 8) & 0xFF) as u8,
        (v & 0xFF) as u8,
    ]
}

fn encode_utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
}

fn align_up(pos: usize, align: usize) -> usize {
    if align <= 1 {
        return pos;
    }
    let rem = pos % align;
    if rem == 0 {
        pos
    } else {
        pos + (align - rem)
    }
}

fn finalize_dblk(buf: &mut [u8]) {
    let cksum = mtf_xor_checksum(&buf[0..50]);
    buf[50..52].copy_from_slice(&cksum.to_le_bytes());
}

fn append_stream(out: &mut Vec<u8>, sid: &[u8; 4], payload: &[u8], attr: u16, fattr: u16) {
    let mut hdr = [0u8; 22];
    hdr[0..4].copy_from_slice(sid);
    hdr[4..6].copy_from_slice(&attr.to_le_bytes());
    hdr[6..8].copy_from_slice(&fattr.to_le_bytes());
    hdr[8..16].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    let cksum = mtf_xor_checksum(&hdr[0..20]);
    hdr[20..22].copy_from_slice(&cksum.to_le_bytes());
    out.extend_from_slice(&hdr);
    out.extend_from_slice(payload);
    let pad = align_up(out.len(), 4) - out.len();
    out.resize(out.len() + pad, 0);
}

fn pad_to_with_spad(out: &mut Vec<u8>, target: usize) {
    debug_assert!(target >= out.len() + 22);
    let payload_len = target - out.len() - 22;
    let zeros = vec![0u8; payload_len];
    append_stream(out, b"SPAD", &zeros, 0, 0);
    debug_assert_eq!(out.len(), target);
}

fn pad_to_with_apad(out: &mut Vec<u8>, target: usize) {
    debug_assert!(target >= out.len() + 22);
    let payload_len = target - out.len() - 22;
    let zeros = vec![0u8; payload_len];
    append_stream(out, b"APAD", &zeros, 0, 0x0080);
    debug_assert_eq!(out.len(), target);
}

fn make_sfmb(prev_offsets: &[u64]) -> Vec<u8> {
    let mut blk = vec![0u8; MTF_SECTOR_ALIGN];
    blk[0..4].copy_from_slice(b"SFMB");
    blk[4..8].copy_from_slice(&0x8000_0000u32.to_le_bytes());
    blk[8..10].copy_from_slice(&(MTF_SECTOR_ALIGN as u16).to_le_bytes());
    blk[10] = MTF_OS_ID_NT;
    blk[11] = MTF_OS_VER;
    finalize_dblk(&mut blk);

    blk[0x34..0x38].copy_from_slice(&503u32.to_le_bytes());
    blk[0x38..0x3C].copy_from_slice(&(prev_offsets.len() as u32).to_le_bytes());
    blk[0x3C..0x40].copy_from_slice(&0x48u32.to_le_bytes());
    for (i, &off) in prev_offsets.iter().rev().enumerate().take(503) {
        let pos = 0x48 + i * 8;
        blk[pos..pos + 8].copy_from_slice(&off.to_le_bytes());
    }
    blk
}

/// Description of one VLF entry emitted as an `MSTL` descriptor block.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct MtfVlfEntry {
    /// Raw 0x254-byte `MSTL` descriptor template (or generated VLF fields).
    pub file_id: u32,
    pub vlf_seq: u32,
    pub vlf_size: u64,
    pub vlf_offset: u64,
    pub active_start_offset: u64,
    pub active_end_offset: u64,
    pub status: u32,
    /// Optional raw `MQTL` payload (WITHOUT the 2-byte alignment prefix) for active VLFs.
    pub log_payload: Option<Vec<u8>>,
}

/// File entry serialized as an `SFIN` TLV inside `MQCI`.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct MtfFileEntry {
    pub file_id: u32,
    pub is_log: bool,
    pub filegroup_id: u32,
    pub logical_name: String,
    pub physical_name: String,
    pub size_bytes: u64,
    pub max_size_bytes: u64,
    pub file_guid: Uuid,
    pub backed_up_bytes: u64,
}

/// Complete inputs required to serialize a SQL Server 2022 MTF 1.0 `.bak` file.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct MtfBackupSpec {
    pub database_name: String,
    pub server_name: String,
    pub user_name: String,
    pub backup_name: Option<String>,
    pub backup_description: Option<String>,
    pub is_differential: bool,
    pub media_family_id: u32,
    pub media_set_guid: Uuid,
    pub backup_set_guid: Uuid,
    pub binding_id: Uuid,
    pub recovery_fork_id: Uuid,
    pub creation_date: NaiveDateTime,
    pub backup_start_date: NaiveDateTime,
    pub backup_finish_date: NaiveDateTime,
    pub first_lsn: SqlLsn,
    pub last_lsn: SqlLsn,
    pub checkpoint_lsn: SqlLsn,
    pub database_backup_lsn: SqlLsn,
    pub files: Vec<MtfFileEntry>,
    /// Contiguous 8KB MDF pages to emit in `MSDA`/`MQDA` (multiple of 8192 bytes).
    pub mdf_pages_bytes: Vec<u8>,
    /// VLF descriptors (and optional active log payload) for `MSTL`/`MQTL`.
    pub vlfs: Vec<MtfVlfEntry>,
    /// Optional raw `MQCI` override (for bit-exact re-wrapping tests in Milestone 1).
    pub raw_mqci_override: Option<Vec<u8>>,
    /// Raw `MSTL` override (`(mstl_header_bytes, optional_mqtl_bytes)`).
    #[allow(clippy::type_complexity)]
    pub raw_mstl_override: Option<Vec<(Vec<u8>, Option<Vec<u8>>)>>,
}

/// Build an `MQCI` payload (`SCIN` + `SFGI` + `SFIN`...) from [`MtfBackupSpec`].
pub fn build_mqci(spec: &MtfBackupSpec, backup_size_bytes: u64) -> Vec<u8> {
    let mut out = Vec::new();

    // 1. SCIN (400-byte fixed body + UTF-16LE db_name + server_name)
    let db_u16 = encode_utf16le(&spec.database_name);
    let srv_u16 = encode_utf16le(&spec.server_name);
    let scin_fixed = 0x190usize;
    let scin_len = scin_fixed + db_u16.len() + srv_u16.len();
    let mut scin = vec![0u8; scin_len];
    scin[0..4].copy_from_slice(b"SCIN");
    scin[4..8].copy_from_slice(&(scin_len as u32).to_le_bytes());
    let scin_flags: u32 = if spec.is_differential {
        0x0000_0A00 // Database Differential (0x0800 | 0x0200)
    } else {
        0x0000_0200 // Full database backup
    };
    scin[8..12].copy_from_slice(&scin_flags.to_le_bytes());
    scin[12..16].copy_from_slice(&1u32.to_le_bytes());
    scin[16..20].copy_from_slice(&1u32.to_le_bytes());
    scin[24..28].copy_from_slice(&0x1000_10E5u32.to_le_bytes()); // SQL Server 16.0.4325
    scin[28..32].copy_from_slice(&9u32.to_le_bytes());
    scin[32..42].copy_from_slice(&spec.first_lsn.encode());
    scin[42..52].copy_from_slice(&spec.last_lsn.encode());
    scin[52..62].copy_from_slice(&spec.checkpoint_lsn.encode());
    scin[62..72].copy_from_slice(&spec.database_backup_lsn.encode());
    scin[72..77].copy_from_slice(&encode_mtf_datetime(spec.creation_date));
    scin[77..82].copy_from_slice(&encode_mtf_datetime(spec.backup_start_date));
    scin[82..87].copy_from_slice(&encode_mtf_datetime(spec.backup_finish_date));
    scin[87..91].copy_from_slice(&0x0001_3444u32.to_le_bytes());
    scin[92] = SQL_2022_COMPAT_LEVEL;
    scin[93] = 5; // recovery model / flags
    scin[94..96].copy_from_slice(&SQL_2022_DB_VERSION.to_le_bytes());
    scin[96..104].copy_from_slice(&backup_size_bytes.to_le_bytes());
    // Database name descriptor at 0x68, server name descriptor at 0x6C
    scin[0x68..0x6A].copy_from_slice(&(db_u16.len() as u16).to_le_bytes());
    scin[0x6A..0x6C].copy_from_slice(&(scin_fixed as u16).to_le_bytes());
    scin[0x6C..0x6E].copy_from_slice(&(srv_u16.len() as u16).to_le_bytes());
    scin[0x6E..0x70].copy_from_slice(&((scin_fixed + db_u16.len()) as u16).to_le_bytes());
    // LCID / comparison flags
    scin[0x74..0x78].copy_from_slice(&0x0000_0409u32.to_le_bytes());
    scin[0x78..0x7C].copy_from_slice(&0x0003_0001u32.to_le_bytes());
    scin[0x7C..0x8C].copy_from_slice(&spec.binding_id.to_bytes_le());
    scin[0x90..0x9A].copy_from_slice(&spec.last_lsn.encode());
    scin[0x9C..0xAC].copy_from_slice(&spec.recovery_fork_id.to_bytes_le());
    scin[0xD8..0xDC].copy_from_slice(&0x00D0_0409u32.to_le_bytes());
    scin[0xDC..0xE0].copy_from_slice(&52u32.to_le_bytes());
    scin[0xE0..0xF0].copy_from_slice(&spec.recovery_fork_id.to_bytes_le());
    scin[0xF0..0xF8].copy_from_slice(&0x0001_0008_0001_0000u64.to_le_bytes());
    scin[0x14C..0x156].copy_from_slice(&spec.checkpoint_lsn.encode());
    scin[0x158..0x160].copy_from_slice(&backup_size_bytes.to_le_bytes());
    scin[0x17C..0x180].copy_from_slice(&1u32.to_le_bytes());
    scin[0x180..0x184].copy_from_slice(&2u32.to_le_bytes());
    scin[0x184..0x188].copy_from_slice(&3u32.to_le_bytes());
    scin[scin_fixed..scin_fixed + db_u16.len()].copy_from_slice(&db_u16);
    scin[scin_fixed + db_u16.len()..].copy_from_slice(&srv_u16);
    out.extend_from_slice(&scin);

    // 2. SFGI (PRIMARY filegroup)
    let fg_u16 = encode_utf16le("PRIMARY");
    let sfgi_fixed = 0xE0usize;
    let sfgi_len = sfgi_fixed + fg_u16.len();
    let mut sfgi = vec![0u8; sfgi_len];
    sfgi[0..4].copy_from_slice(b"SFGI");
    sfgi[4..8].copy_from_slice(&(sfgi_len as u32).to_le_bytes());
    sfgi[8..12].copy_from_slice(&0x10u32.to_le_bytes());
    sfgi[12..16].copy_from_slice(&1u32.to_le_bytes()); // filegroup_id = 1
    sfgi[16..18].copy_from_slice(&(fg_u16.len() as u16).to_le_bytes());
    sfgi[18..20].copy_from_slice(&(sfgi_fixed as u16).to_le_bytes());
    sfgi[20..24].copy_from_slice(&1u32.to_le_bytes());
    sfgi[40..44].copy_from_slice(&4u32.to_le_bytes());
    sfgi[0x34..0x3E].copy_from_slice(&spec.first_lsn.encode());
    sfgi[0x40..0x4A].copy_from_slice(&spec.last_lsn.encode());
    sfgi[0x4C..0x56].copy_from_slice(&spec.checkpoint_lsn.encode());
    sfgi[0x70..0x7A].copy_from_slice(&spec.first_lsn.encode());
    sfgi[0x80..0x8A].copy_from_slice(&spec.last_lsn.encode());
    sfgi[0x8C..0x9C].copy_from_slice(&spec.recovery_fork_id.to_bytes_le());
    sfgi[sfgi_fixed..].copy_from_slice(&fg_u16);
    out.extend_from_slice(&sfgi);

    // 3. SFIN per file
    for f in &spec.files {
        let log_u16 = encode_utf16le(&f.logical_name);
        let phys_u16 = encode_utf16le(&f.physical_name);
        let sfin_fixed = 0x404usize;
        let sfin_len = sfin_fixed + log_u16.len() + phys_u16.len();
        let mut sfin = vec![0u8; sfin_len];
        sfin[0..4].copy_from_slice(b"SFIN");
        sfin[4..8].copy_from_slice(&(sfin_len as u32).to_le_bytes());
        sfin[8..12].copy_from_slice(&(if f.is_log { 0x04u32 } else { 0x84u32 }).to_le_bytes());
        sfin[16..20].copy_from_slice(&(MDF_PAGE_SIZE as u32).to_le_bytes());
        sfin[20..24].copy_from_slice(&f.file_id.to_le_bytes());
        sfin[24..28].copy_from_slice(&(if f.is_log { 0x01u32 } else { 0x10u32 }).to_le_bytes());
        sfin[28..32].copy_from_slice(&(if f.is_log { 2u32 } else { 1u32 }).to_le_bytes());
        sfin[32..36].copy_from_slice(&0x1000u32.to_le_bytes());
        sfin[36..40].copy_from_slice(&f.filegroup_id.to_le_bytes());
        sfin[40..48].copy_from_slice(&f.size_bytes.to_le_bytes());
        sfin[48..50].copy_from_slice(&(log_u16.len() as u16).to_le_bytes());
        sfin[50..52].copy_from_slice(&(sfin_fixed as u16).to_le_bytes());
        sfin[52..54].copy_from_slice(&(phys_u16.len() as u16).to_le_bytes());
        sfin[54..56].copy_from_slice(&((sfin_fixed + log_u16.len()) as u16).to_le_bytes());
        sfin[86..94].copy_from_slice(&f.max_size_bytes.to_le_bytes());
        let pages = (f.size_bytes / MDF_PAGE_SIZE as u64) as u32;
        sfin[0x60..0x64].copy_from_slice(&pages.to_le_bytes());
        sfin[0x72..0x7A].copy_from_slice(&f.size_bytes.to_le_bytes());
        sfin[0x7A..0x82].copy_from_slice(&0x0000_1FFF_FFFF_E000u64.to_le_bytes());
        sfin[0x82..0x8A].copy_from_slice(&f.size_bytes.to_le_bytes());
        if !f.is_log {
            sfin[0x9E..0xA8].copy_from_slice(&spec.checkpoint_lsn.encode());
            sfin[0xAA..0xBA].copy_from_slice(&spec.backup_set_guid.to_bytes_le());
        }
        sfin[0xBA..0xCA].copy_from_slice(&f.file_guid.to_bytes_le());
        sfin[0xCA..0xD4].copy_from_slice(&spec.first_lsn.encode());
        sfin[0xDA..0xE4].copy_from_slice(&spec.last_lsn.encode());
        sfin[0xEA..0xF4].copy_from_slice(&spec.checkpoint_lsn.encode());
        sfin[0xFA..0x102].copy_from_slice(&f.backed_up_bytes.to_le_bytes());
        sfin[0x402..0x404].copy_from_slice(&0x0014u16.to_le_bytes());
        sfin[sfin_fixed..sfin_fixed + log_u16.len()].copy_from_slice(&log_u16);
        sfin[sfin_fixed + log_u16.len()..].copy_from_slice(&phys_u16);
        out.extend_from_slice(&sfin);
    }

    out
}

/// Serialize a complete uncompressed SQL Server 2022 MTF 1.0 `.bak` file.
#[allow(dead_code)]
pub fn build_mtf_backup(spec: &MtfBackupSpec) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(spec.mdf_pages_bytes.len() + 131_072);
    let mut sfmb_offsets: Vec<u64> = Vec::new();
    let write_dt = encode_mtf_datetime(spec.backup_start_date);
    let finish_dt = encode_mtf_datetime(spec.backup_finish_date);

    // 1. TAPE DBLK + RAID stream + SPAD -> 0x1000
    let sw_u16 = encode_utf16le("Microsoft SQL Server");
    let sw_off = 0x5Eu16;
    let tape_len = align_up(sw_off as usize + sw_u16.len() + 2, 4);
    let mut tape = vec![0u8; tape_len];
    tape[0..4].copy_from_slice(b"TAPE");
    tape[4..8].copy_from_slice(&0x0003_0000u32.to_le_bytes());
    tape[8..10].copy_from_slice(&(tape_len as u16).to_le_bytes());
    tape[10] = MTF_OS_ID_NT;
    tape[11] = MTF_OS_VER;
    tape[48] = 2; // UTF-16LE
    tape[0x34..0x38].copy_from_slice(&spec.media_family_id.to_le_bytes());
    tape[0x38..0x3C].copy_from_slice(&5u32.to_le_bytes()); // tape attributes
    tape[0x3C..0x3E].copy_from_slice(&1u16.to_le_bytes()); // seq num
    tape[0x40..0x42].copy_from_slice(&8u16.to_le_bytes()); // soft filemark block size (8 * 512 = 4096)
    tape[0x42..0x44].copy_from_slice(&3u16.to_le_bytes()); // media_based_catalog_type
    tape[0x50..0x52].copy_from_slice(&(sw_u16.len() as u16).to_le_bytes());
    tape[0x52..0x54].copy_from_slice(&sw_off.to_le_bytes());
    tape[0x54..0x56].copy_from_slice(&(MTF_FLB as u16).to_le_bytes());
    tape[0x56..0x58].copy_from_slice(&0x1200u16.to_le_bytes()); // software vendor id (4608 = MS)
    tape[0x58..0x5D].copy_from_slice(&write_dt);
    tape[0x5D] = 1; // MTF major version
    tape[sw_off as usize..sw_off as usize + sw_u16.len()].copy_from_slice(&sw_u16);
    finalize_dblk(&mut tape);
    out.extend_from_slice(&tape);

    let mut raid = [0u8; 32];
    raid[0..16].copy_from_slice(&spec.media_set_guid.to_bytes_le());
    raid[16..20].copy_from_slice(&0xF000_00ADu32.to_le_bytes());
    raid[20..22].copy_from_slice(&1u16.to_le_bytes());
    raid[22..24].copy_from_slice(&1u16.to_le_bytes());
    raid[24..28].copy_from_slice(&1u32.to_le_bytes());
    raid[30..32].copy_from_slice(&1u16.to_le_bytes());
    append_stream(&mut out, b"RAID", &raid, 0, 0);
    pad_to_with_spad(&mut out, MTF_SECTOR_ALIGN);

    // 2. SFMB #1
    sfmb_offsets.push(out.len() as u64);
    out.extend_from_slice(&make_sfmb(&[]));

    // 3. SSET
    let sset_off = out.len();
    let user_u16 = encode_utf16le(&spec.user_name);
    let bname_u16 = spec.backup_name.as_deref().map(encode_utf16le).unwrap_or_default();
    let bdesc_u16 = spec
        .backup_description
        .as_deref()
        .map(encode_utf16le)
        .unwrap_or_default();
    let user_off = 0x7Ausize;
    let bname_off = user_off + user_u16.len();
    let bdesc_off = bname_off + bname_u16.len();
    let sset_len = align_up(bdesc_off + bdesc_u16.len() + 2, 4);
    let mut sset = vec![0u8; sset_len];
    sset[0..4].copy_from_slice(b"SSET");
    sset[8..10].copy_from_slice(&(sset_len as u16).to_le_bytes());
    sset[10] = MTF_OS_ID_NT;
    sset[11] = MTF_OS_VER;
    sset[44..46].copy_from_slice(&0x0015u16.to_le_bytes());
    sset[46..48].copy_from_slice(&0x0064u16.to_le_bytes());
    sset[48] = 2; // UTF-16LE
    sset[0x34..0x38].copy_from_slice(&4u32.to_le_bytes()); // SSET attrs
    sset[0x3C..0x3E].copy_from_slice(&0x1200u16.to_le_bytes()); // vendor id
    sset[0x3E..0x40].copy_from_slice(&1u16.to_le_bytes()); // data set number
    if !bname_u16.is_empty() {
        sset[0x40..0x42].copy_from_slice(&(bname_u16.len() as u16).to_le_bytes());
        sset[0x42..0x44].copy_from_slice(&(bname_off as u16).to_le_bytes());
    }
    if !bdesc_u16.is_empty() {
        sset[0x44..0x46].copy_from_slice(&(bdesc_u16.len() as u16).to_le_bytes());
        sset[0x46..0x48].copy_from_slice(&(bdesc_off as u16).to_le_bytes());
    }
    sset[0x4C..0x4E].copy_from_slice(&(user_u16.len() as u16).to_le_bytes());
    sset[0x4E..0x50].copy_from_slice(&(user_off as u16).to_le_bytes());
    sset[0x50..0x58].copy_from_slice(&(sset_off as u64).to_le_bytes());
    sset[0x58..0x5D].copy_from_slice(&write_dt);
    sset[0x5D] = 16; // SQL Server 2022 major
    sset[0x5E] = 0;
    sset[0x60..0x64].copy_from_slice(&0x0000_0200u32.to_le_bytes());
    sset[0x64..0x74].copy_from_slice(&spec.backup_set_guid.to_bytes_le());
    sset[user_off..user_off + user_u16.len()].copy_from_slice(&user_u16);
    if !bname_u16.is_empty() {
        sset[bname_off..bname_off + bname_u16.len()].copy_from_slice(&bname_u16);
    }
    if !bdesc_u16.is_empty() {
        sset[bdesc_off..bdesc_off + bdesc_u16.len()].copy_from_slice(&bdesc_u16);
    }
    finalize_dblk(&mut sset);
    out.extend_from_slice(&sset);
    let target = align_up(out.len() + 22, MTF_FLB);
    pad_to_with_spad(&mut out, target);

    // 4. VOLB
    let srv_u16 = encode_utf16le(&spec.server_name);
    let vol_device_u16 = encode_utf16le("SQL");
    let dev_off = 0x49u16;
    let mach_off = dev_off + vol_device_u16.len() as u16;
    let volb_len = align_up(mach_off as usize + srv_u16.len() + 1, 4);
    let mut volb = vec![0u8; volb_len];
    volb[0..4].copy_from_slice(b"VOLB");
    volb[8..10].copy_from_slice(&(volb_len as u16).to_le_bytes());
    volb[10] = MTF_OS_ID_NT;
    volb[11] = MTF_OS_VER;
    volb[20..28].copy_from_slice(&(((out.len() - sset_off) / MTF_FLB) as u64).to_le_bytes());
    volb[36..40].copy_from_slice(&1u32.to_le_bytes()); // control_block_id
    volb[48] = 2;
    volb[0x34..0x38].copy_from_slice(&2u32.to_le_bytes());
    volb[0x3C..0x3E].copy_from_slice(&(vol_device_u16.len() as u16).to_le_bytes());
    volb[0x3E..0x40].copy_from_slice(&dev_off.to_le_bytes());
    volb[0x40..0x42].copy_from_slice(&(srv_u16.len() as u16).to_le_bytes());
    volb[0x42..0x44].copy_from_slice(&mach_off.to_le_bytes());
    volb[0x44..0x49].copy_from_slice(&write_dt);
    volb[dev_off as usize..dev_off as usize + vol_device_u16.len()]
        .copy_from_slice(&vol_device_u16);
    volb[mach_off as usize..mach_off as usize + srv_u16.len()].copy_from_slice(&srv_u16);
    finalize_dblk(&mut volb);
    out.extend_from_slice(&volb);
    let target = align_up(out.len() + 22, MTF_FLB);
    pad_to_with_spad(&mut out, target);

    // Estimate final backup size for MQCI (exact value patched after MQTL if generated)
    let est_size = (spec.mdf_pages_bytes.len() + 65_536) as u64;
    let mqci_bytes = spec
        .raw_mqci_override
        .clone()
        .unwrap_or_else(|| build_mqci(spec, est_size));

    // 5. MSCI + MQCI
    let mut msci = [0u8; 0x38];
    msci[0..4].copy_from_slice(b"MSCI");
    msci[8..10].copy_from_slice(&(0x38u16).to_le_bytes());
    msci[10] = MTF_OS_ID_NT;
    msci[11] = MTF_OS_VER;
    msci[20..28].copy_from_slice(&(((out.len() - sset_off) / MTF_FLB) as u64).to_le_bytes());
    msci[36..40].copy_from_slice(&2u32.to_le_bytes());
    msci[48] = 2;
    finalize_dblk(&mut msci);
    out.extend_from_slice(&msci);
    append_stream(&mut out, b"MQCI", &mqci_bytes, 0, 0);
    let target = align_up(out.len() + 22, MTF_FLB);
    pad_to_with_spad(&mut out, target);

    // 6. MSDA + APAD + MQDA (2-byte prefix + 8KB MDF pages) + 0-byte MQDA terminator + SPAD
    let mut msda = [0u8; 0x3C];
    msda[0..4].copy_from_slice(b"MSDA");
    msda[8..10].copy_from_slice(&(0x3Cu16).to_le_bytes());
    msda[10] = MTF_OS_ID_NT;
    msda[11] = MTF_OS_VER;
    msda[20..28].copy_from_slice(&(((out.len() - sset_off) / MTF_FLB) as u64).to_le_bytes());
    msda[36..40].copy_from_slice(&3u32.to_le_bytes());
    msda[0x3A..0x3C].copy_from_slice(&1u16.to_le_bytes()); // file_id = 1
    finalize_dblk(&mut msda);
    out.extend_from_slice(&msda);

    let next_4k = align_up(out.len() + 22 + 24, MTF_SECTOR_ALIGN);
    pad_to_with_apad(&mut out, next_4k - 24);
    let mut mqda_payload = Vec::with_capacity(2 + spec.mdf_pages_bytes.len());
    mqda_payload.extend_from_slice(&[0u8, 0u8]);
    mqda_payload.extend_from_slice(&spec.mdf_pages_bytes);
    append_stream(&mut out, b"MQDA", &mqda_payload, 0, 0x0002);
    append_stream(&mut out, b"MQDA", &[], 0, 0x0006);
    let target = align_up(out.len() + 22, MTF_FLB);
    pad_to_with_spad(&mut out, target);

    // 7. MSTL blocks (+ MQTL for active VLFs)
    let mut cbid: u32 = 4;
    if let Some(ref raw_mstls) = spec.raw_mstl_override {
        for (raw_hdr, maybe_log) in raw_mstls {
            let mut mhdr = raw_hdr.clone();
            mhdr[20..28]
                .copy_from_slice(&(((out.len() - sset_off) / MTF_FLB) as u64).to_le_bytes());
            mhdr[36..40].copy_from_slice(&cbid.to_le_bytes());
            cbid += 1;
            finalize_dblk(&mut mhdr);
            out.extend_from_slice(&mhdr);
            if let Some(log_bytes) = maybe_log {
                let next_4k = align_up(out.len() + 22 + 24, MTF_SECTOR_ALIGN);
                pad_to_with_apad(&mut out, next_4k - 24);
                append_stream(&mut out, b"MQTL", log_bytes, 0, 0);
            }
            let target = align_up(out.len() + 22, MTF_FLB);
            pad_to_with_spad(&mut out, target);
        }
    } else {
        for vlf in &spec.vlfs {
            let mut mhdr = vec![0u8; 0x254];
            mhdr[0..4].copy_from_slice(b"MSTL");
            mhdr[8..10].copy_from_slice(&(0x254u16).to_le_bytes());
            mhdr[10] = MTF_OS_ID_NT;
            mhdr[11] = MTF_OS_VER;
            mhdr[20..28]
                .copy_from_slice(&(((out.len() - sset_off) / MTF_FLB) as u64).to_le_bytes());
            mhdr[36..40].copy_from_slice(&cbid.to_le_bytes());
            cbid += 1;
            mhdr[0x3A..0x3C].copy_from_slice(&1u16.to_le_bytes());
            mhdr[0x3C..0x44].copy_from_slice(&vlf.active_start_offset.to_le_bytes());
            mhdr[0x44..0x4C].copy_from_slice(&vlf.active_end_offset.to_le_bytes());
            mhdr[0x4C..0x50].copy_from_slice(&vlf.file_id.to_le_bytes());
            mhdr[0x50..0x54].copy_from_slice(&0x005C_01F8u32.to_le_bytes());
            mhdr[0x5C..0x60].copy_from_slice(&vlf.vlf_seq.to_le_bytes());
            mhdr[0x60..0x68].copy_from_slice(&vlf.vlf_size.to_le_bytes());
            mhdr[0x68..0x70].copy_from_slice(&vlf.vlf_offset.to_le_bytes());
            mhdr[0x70..0x74].copy_from_slice(&vlf.status.to_le_bytes());
            mhdr[0x7E..0x80].copy_from_slice(&5u16.to_le_bytes());
            finalize_dblk(&mut mhdr);
            out.extend_from_slice(&mhdr);
            if let Some(ref log_bytes) = vlf.log_payload {
                let next_4k = align_up(out.len() + 22 + 24, MTF_SECTOR_ALIGN);
                pad_to_with_apad(&mut out, next_4k - 24);
                let mut mqtl = Vec::with_capacity(2 + log_bytes.len());
                mqtl.extend_from_slice(&[0u8, 0u8]);
                mqtl.extend_from_slice(log_bytes);
                append_stream(&mut out, b"MQTL", &mqtl, 0, 0);
            }
            let target = align_up(out.len() + 22, MTF_FLB);
            pad_to_with_spad(&mut out, target);
        }
    }

    let final_backup_size = out.len() as u64;
    let final_mqci = spec
        .raw_mqci_override
        .clone()
        .unwrap_or_else(|| build_mqci(spec, final_backup_size));

    // 8. MSLS + final MQCI + SPAD -> 4096
    let mut msls = [0u8; 0x38];
    msls[0..4].copy_from_slice(b"MSLS");
    msls[8..10].copy_from_slice(&(0x38u16).to_le_bytes());
    msls[10] = MTF_OS_ID_NT;
    msls[11] = MTF_OS_VER;
    msls[20..28].copy_from_slice(&(((out.len() - sset_off) / MTF_FLB) as u64).to_le_bytes());
    msls[36..40].copy_from_slice(&cbid.to_le_bytes());
    msls[48] = 2;
    finalize_dblk(&mut msls);
    out.extend_from_slice(&msls);
    append_stream(&mut out, b"MQCI", &final_mqci, 0, 0);
    let target = align_up(out.len() + 22, MTF_SECTOR_ALIGN);
    pad_to_with_spad(&mut out, target);

    // 9. SFMB #2
    sfmb_offsets.push(out.len() as u64);
    out.extend_from_slice(&make_sfmb(&sfmb_offsets[..sfmb_offsets.len() - 1]));

    // 10. ESET #1 + OTCP (zeroes to next 4K) + TSMP + SPAD -> 4096
    let make_eset = || {
        let mut eset = [0u8; 0x58];
        eset[0..4].copy_from_slice(b"ESET");
        eset[8..10].copy_from_slice(&(0x58u16).to_le_bytes());
        eset[10] = MTF_OS_ID_NT;
        eset[11] = MTF_OS_VER;
        eset[0x34..0x38].copy_from_slice(&4u32.to_le_bytes());
        eset[0x4E..0x50].copy_from_slice(&1u16.to_le_bytes()); // data set number
        eset[0x50..0x55].copy_from_slice(&finish_dt);
        finalize_dblk(&mut eset);
        eset
    };
    out.extend_from_slice(&make_eset());
    let otcp_target = align_up(out.len() + 22, MTF_SECTOR_ALIGN);
    let otcp_zeros = vec![0u8; otcp_target - out.len() - 22];
    append_stream(&mut out, b"OTCP", &otcp_zeros, 0, 0);

    // Build minimal TSMP referencing SSET offset
    let tsmp = build_tsmp(spec, sset_off as u64, final_backup_size);
    append_stream(&mut out, b"TSMP", &tsmp, 0, 0);
    let target = align_up(out.len() + 22, MTF_SECTOR_ALIGN);
    pad_to_with_spad(&mut out, target);

    // 11. ESET #2 + SPAD -> 4096
    out.extend_from_slice(&make_eset());
    let target = align_up(out.len() + 22, MTF_SECTOR_ALIGN);
    pad_to_with_spad(&mut out, target);

    // 12. SFMB #3 (final)
    sfmb_offsets.push(out.len() as u64);
    out.extend_from_slice(&make_sfmb(&sfmb_offsets[..sfmb_offsets.len() - 1]));

    out
}

fn build_tsmp(spec: &MtfBackupSpec, sset_off: u64, backup_size: u64) -> Vec<u8> {
    let user_u16 = encode_utf16le(&spec.user_name);
    let srv_u16 = encode_utf16le(&spec.server_name);
    let vol_u16 = encode_utf16le("SQL");
    let write_dt = encode_mtf_datetime(spec.backup_start_date);

    let mut tsmp = vec![0u8; 0x62];
    tsmp[0..4].copy_from_slice(&spec.media_family_id.to_le_bytes());
    tsmp[4..8].copy_from_slice(&1u32.to_le_bytes()); // entry count
    let sset_rec_off = 0x60u16;
    tsmp[8..10].copy_from_slice(&sset_rec_off.to_le_bytes());
    tsmp[10..12].copy_from_slice(&1u16.to_le_bytes());
    tsmp[16..20].copy_from_slice(&4u32.to_le_bytes());
    tsmp[20..28].copy_from_slice(&sset_off.to_le_bytes());
    tsmp[38..40].copy_from_slice(&1u16.to_le_bytes());
    tsmp[60..68].copy_from_slice(&backup_size.to_le_bytes());
    tsmp[68..72].copy_from_slice(&1u32.to_le_bytes());
    let user_off = 0x5Cu16;
    tsmp[84..86].copy_from_slice(&(user_u16.len() as u16).to_le_bytes());
    tsmp[86..88].copy_from_slice(&user_off.to_le_bytes());
    tsmp[88..93].copy_from_slice(&write_dt);
    tsmp[94] = MTF_OS_ID_NT;
    tsmp[95] = MTF_OS_VER;
    tsmp[96] = 2; // UTF-16LE
    tsmp.truncate(0x62);
    tsmp[0x60..0x62].copy_from_slice(&2u16.to_le_bytes());
    tsmp.extend_from_slice(&user_u16);
    tsmp.extend_from_slice(&[0x5C, 0x00]); // trailing separator
    // Embedded VOLB summary entry
    let vol_hdr_start = tsmp.len();
    let mut vsum = vec![0u8; 0x42];
    vsum[0..4].copy_from_slice(b"VOLB");
    vsum[4..8].copy_from_slice(&1u32.to_le_bytes());
    vsum[10..12].copy_from_slice(&1u16.to_le_bytes());
    vsum[28] = MTF_OS_ID_NT;
    vsum[29] = MTF_OS_VER;
    vsum[30] = 2;
    vsum[32..34].copy_from_slice(&2u16.to_le_bytes());
    let dev_rel = 0x3Eu16;
    let mach_rel = dev_rel + vol_u16.len() as u16;
    vsum[40..42].copy_from_slice(&(vol_u16.len() as u16).to_le_bytes());
    vsum[42..44].copy_from_slice(&dev_rel.to_le_bytes());
    vsum[44..46].copy_from_slice(&(srv_u16.len() as u16).to_le_bytes());
    vsum[46..48].copy_from_slice(&mach_rel.to_le_bytes());
    vsum[52..57].copy_from_slice(&write_dt);
    let _ = vol_hdr_start;
    tsmp.extend_from_slice(&vsum);
    tsmp.extend_from_slice(&vol_u16);
    tsmp.extend_from_slice(&srv_u16);
    tsmp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::script::procedural::mtf::{decode_mtf_datetime, decode_sql_lsn, parse_mtf_backup};
    use chrono::{NaiveDate, NaiveTime};

    #[test]
    fn mtf_datetime_and_lsn_encode_decode_roundtrip() {
        let dt = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap(),
            NaiveTime::from_hms_opt(19, 22, 45).unwrap(),
        );
        let enc = encode_mtf_datetime(dt);
        assert_eq!(decode_mtf_datetime(&enc), Some(dt));

        let lsn = SqlLsn {
            vlf: 42,
            blk: 288,
            slot: 1,
        };
        assert_eq!(decode_sql_lsn(&lsn.encode()), Some(42_000_000_028_800_001));
    }

    #[test]
    fn build_mtf_backup_parses_cleanly_with_mtf_reader() {
        let now = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap(),
            NaiveTime::from_hms_opt(12, 0, 0).unwrap(),
        );
        let spec = MtfBackupSpec {
            database_name: "SynthDb".to_string(),
            server_name: "TSQL_LITE".to_string(),
            user_name: "sa".to_string(),
            backup_name: Some("Synth-Full".to_string()),
            backup_description: None,
            is_differential: false,
            media_family_id: 0x1234_5678,
            media_set_guid: Uuid::new_v4(),
            backup_set_guid: Uuid::new_v4(),
            binding_id: Uuid::new_v4(),
            recovery_fork_id: Uuid::new_v4(),
            creation_date: now,
            backup_start_date: now,
            backup_finish_date: now,
            first_lsn: SqlLsn {
                vlf: 42,
                blk: 288,
                slot: 1,
            },
            last_lsn: SqlLsn {
                vlf: 42,
                blk: 312,
                slot: 1,
            },
            checkpoint_lsn: SqlLsn {
                vlf: 42,
                blk: 288,
                slot: 1,
            },
            database_backup_lsn: SqlLsn::ZERO,
            files: vec![
                MtfFileEntry {
                    file_id: 1,
                    is_log: false,
                    filegroup_id: 1,
                    logical_name: "SynthDb".to_string(),
                    physical_name: "/var/opt/mssql/data/SynthDb.mdf".to_string(),
                    size_bytes: 8 * 1024 * 1024,
                    max_size_bytes: 0x0000_1FFF_FFFF_E000,
                    file_guid: Uuid::new_v4(),
                    backed_up_bytes: 0x20000,
                },
                MtfFileEntry {
                    file_id: 2,
                    is_log: true,
                    filegroup_id: 0,
                    logical_name: "SynthDb_log".to_string(),
                    physical_name: "/var/opt/mssql/data/SynthDb_log.ldf".to_string(),
                    size_bytes: 8 * 1024 * 1024,
                    max_size_bytes: 0x0000_0200_0000_0000,
                    file_guid: Uuid::new_v4(),
                    backed_up_bytes: 0x3000,
                },
            ],
            mdf_pages_bytes: vec![0u8; 2 * MDF_PAGE_SIZE],
            vlfs: vec![MtfVlfEntry {
                file_id: 2,
                vlf_seq: 42,
                vlf_size: 0x001F_0000,
                vlf_offset: 0x2000,
                active_start_offset: 0x26000,
                active_end_offset: 0x29000,
                status: 0x0040_0002,
                log_payload: Some(vec![0u8; 65_536]),
            }],
            raw_mqci_override: None,
            raw_mstl_override: None,
        };

        let bak = build_mtf_backup(&spec);
        let parsed = parse_mtf_backup(&bak);
        assert!(parsed.valid, "parse error: {:?}", parsed.error_detail);
        assert_eq!(parsed.sets.len(), 1);
        let set = &parsed.sets[0];
        assert_eq!(set.backup_type, 1);
        assert_eq!(set.database_version, Some(957));
        assert_eq!(set.first_lsn, Some(42_000_000_028_800_001));
        assert_eq!(set.last_lsn, Some(42_000_000_031_200_001));
        assert_eq!(set.files.len(), 2);
        assert_eq!(set.files[0].logical_name, "SynthDb");
        assert_eq!(set.files[1].logical_name, "SynthDb_log");
        assert_eq!(set.mqda_streams.len(), 2);
        assert_eq!(set.mqda_streams[0].len(), 2 + 2 * MDF_PAGE_SIZE);
        assert!(set.mqda_streams[1].is_empty());
    }

    #[test]
    fn build_mtf_backup_differential_sets_diff_type_base_lsn_name_and_description() {
        let dt = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 4, 16).unwrap(),
            NaiveTime::from_hms_opt(18, 30, 0).unwrap(),
        );
        let base_lsn = SqlLsn {
            vlf: 42,
            blk: 288,
            slot: 1,
        };
        let spec = MtfBackupSpec {
            database_name: "DiffDb".to_string(),
            server_name: "TSQLLITE".to_string(),
            user_name: "sa".to_string(),
            backup_name: Some("DiffDb-Nightly".to_string()),
            backup_description: Some("Differential snapshot".to_string()),
            is_differential: true,
            media_family_id: 0xABCD_1234,
            media_set_guid: Uuid::new_v4(),
            backup_set_guid: Uuid::new_v4(),
            binding_id: Uuid::new_v4(),
            recovery_fork_id: Uuid::new_v4(),
            creation_date: dt,
            backup_start_date: dt,
            backup_finish_date: dt,
            first_lsn: SqlLsn { vlf: 42, blk: 320, slot: 1 },
            last_lsn: SqlLsn { vlf: 42, blk: 344, slot: 1 },
            checkpoint_lsn: SqlLsn { vlf: 42, blk: 320, slot: 1 },
            database_backup_lsn: base_lsn,
            files: vec![MtfFileEntry {
                file_id: 1,
                is_log: false,
                filegroup_id: 1,
                logical_name: "DiffDb".to_string(),
                physical_name: "/var/opt/mssql/data/DiffDb.mdf".to_string(),
                size_bytes: 8 * 1024 * 1024,
                max_size_bytes: 0x0000_1FFF_FFFF_E000,
                file_guid: Uuid::new_v4(),
                backed_up_bytes: MDF_PAGE_SIZE as u64,
            }],
            mdf_pages_bytes: vec![0u8; MDF_PAGE_SIZE],
            vlfs: vec![],
            raw_mqci_override: None,
            raw_mstl_override: None,
        };

        let bak = build_mtf_backup(&spec);
        let parsed = parse_mtf_backup(&bak);
        assert!(parsed.valid, "parse error: {:?}", parsed.error_detail);
        let set = &parsed.sets[0];
        assert_eq!(set.backup_type, 5, "differential backup must report BackupType = 5");
        assert_eq!(set.database_name, "DiffDb");
        assert_eq!(set.backup_name.as_deref(), Some("DiffDb-Nightly"));
        assert_eq!(set.backup_description.as_deref(), Some("Differential snapshot"));
        assert_eq!(set.database_backup_lsn, Some(42_000_000_028_800_001));
        assert_eq!(set.checkpoint_lsn, Some(42_000_000_032_000_001));
    }

    #[test]
    #[ignore = "Milestone 1 live SQL Server verification helper (set BAK_SPIKE_DIR)"]
    fn m1_generate_clean_rust_bak_from_ref_a() {
        use crate::executor::script::procedural::mdf_checksum::verify_mdf_page_checksum;
        let dir = std::env::var("BAK_SPIKE_DIR").expect("BAK_SPIKE_DIR env var");
        let ref_bytes = std::fs::read(format!("{dir}/ref_a_empty.bak")).expect("read ref_a");

        // Extract merged MDF pages from RefA MQDA#1 + MQDA#2
        let parsed = parse_mtf_backup(&ref_bytes);
        assert!(parsed.valid);
        let set = &parsed.sets[0];
        let mut pages_bytes = set.mqda_streams[0][2..].to_vec();
        let overlay = &set.mqda_streams[2][2..];
        pages_bytes[..overlay.len()].copy_from_slice(overlay);

        // Verify 100% of MDF page checksums with our Rust mdf_checksum::verify_mdf_page_checksum
        for chunk in pages_bytes.as_chunks::<MDF_PAGE_SIZE>().0 {
            assert!(verify_mdf_page_checksum(chunk), "MDF page checksum mismatch");
        }

        // Extract BindingID, RecoveryForkID, file GUIDs, LSNs, and raw MQTL payload from RefA
        let mqci_pos = ref_bytes.windows(4).rposition(|w| w == b"SCIN").unwrap();
        let scin = &ref_bytes[mqci_pos..];
        let read_lsn = |off: usize| SqlLsn {
            vlf: u32::from_le_bytes(scin[off..off + 4].try_into().unwrap()),
            blk: u32::from_le_bytes(scin[off + 4..off + 8].try_into().unwrap()),
            slot: u16::from_le_bytes(scin[off + 8..off + 10].try_into().unwrap()),
        };
        let binding_id = Uuid::from_bytes_le(scin[0x7C..0x8C].try_into().unwrap());
        let recovery_fork_id = Uuid::from_bytes_le(scin[0x9C..0xAC].try_into().unwrap());

        // Find the two SFIN records in final MQCI for exact file_guids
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
        assert_eq!(sfin_guids.len(), 2);

        // Find MQTL stream payload in RefA
        let mqtl_hdr_pos = ref_bytes.windows(4).position(|w| w == b"MQTL").unwrap();
        let mqtl_len = u64::from_le_bytes(ref_bytes[mqtl_hdr_pos + 8..mqtl_hdr_pos + 16].try_into().unwrap()) as usize;
        let log_payload = ref_bytes[mqtl_hdr_pos + 22 + 2..mqtl_hdr_pos + 22 + mqtl_len].to_vec();

        // Read VLF start/end from first MSTL
        let mstl_pos = ref_bytes.windows(4).position(|w| w == b"MSTL").unwrap();
        let active_start = u64::from_le_bytes(ref_bytes[mstl_pos + 0x3C..mstl_pos + 0x44].try_into().unwrap());
        let active_end = u64::from_le_bytes(ref_bytes[mstl_pos + 0x44..mstl_pos + 0x4C].try_into().unwrap());
        let vlf_seq = u32::from_le_bytes(ref_bytes[mstl_pos + 0x5C..mstl_pos + 0x60].try_into().unwrap());

        let now = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap(),
            NaiveTime::from_hms_opt(19, 30, 0).unwrap(),
        );
        let spec = MtfBackupSpec {
            database_name: "M1PureRust".to_string(),
            server_name: "TSQLLITE".to_string(),
            user_name: "sa".to_string(),
            backup_name: None,
            backup_description: None,
            is_differential: false,
            media_family_id: 0xCAFE_BABE,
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
            mdf_pages_bytes: pages_bytes,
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
        std::fs::write(format!("{dir}/m1_pure_rust.bak"), &out).expect("write m1_pure_rust.bak");
    }
}

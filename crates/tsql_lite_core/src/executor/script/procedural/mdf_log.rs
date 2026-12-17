//! Clean-room SQL Server 2022 LDF transaction log block generator (`MQTL`).
//!
//! Synthesizes the minimal 3-block (12 KiB inside a 64 KiB `MQTL` chunk) clean-checkpoint
//! log stream required by SQL Server `RESTORE DATABASE`:
//! - Block 0 (`LOP_BEGIN_CKPT`, `0x96`) at `(vlf, base_blk, 1)`
//! - Block 1 (`LOP_XACT_CKPT`, `0x98`, zero active transactions) at `(vlf, base_blk + 8, 1)`
//! - Block 2 (`LOP_END_CKPT`, `0x99`) at `(vlf, base_blk + 16, 1)`
//!
//! Each 4096-byte log block carries sector parity bytes and SQL Server's 8-sector
//! rotated-XOR 32-bit checksum (`rot = 7 - sector`) at offset `0x18..0x1C`.

use chrono::{NaiveDate, NaiveDateTime, Timelike};

use super::mtf_writer::SqlLsn;

const LOG_BLOCK_SIZE: usize = 4096;
const LOG_CHUNK_SIZE: usize = 65_536;
const LOG_BLOCK_HDR_SIZE: usize = 0x48; // 72 bytes
const LOG_CHECKSUM_OFFSET: usize = 0x18;
const SQL_2022_DB_VERSION: u16 = 957;
const SQL_2022_MIN_VERSION: u16 = 885;

/// Compute SQL Server's 32-bit checksum for a 4096-byte LDF log block
/// (8 x 512-byte sectors XORed and rotated left by `7 - sector`).
pub fn compute_log_block_checksum(block: &[u8; LOG_BLOCK_SIZE]) -> u32 {
    let mut total: u32 = 0;
    for sector in 0..8usize {
        let mut acc: u32 = 0;
        let base = sector * 512;
        for word in 0..128usize {
            let off = base + word * 4;
            if off == LOG_CHECKSUM_OFFSET {
                continue;
            }
            let v = u32::from_le_bytes([
                block[off],
                block[off + 1],
                block[off + 2],
                block[off + 3],
            ]);
            acc ^= v;
        }
        let rot = (7 - sector) as u32;
        total ^= acc.rotate_left(rot);
    }
    total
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

fn build_log_block(
    vlf_seq: u32,
    block_sector_off: u32,
    ts_8b: &[u8; 8],
    fill_ff_hdr: bool,
    record: &[u8],
) -> [u8; LOG_BLOCK_SIZE] {
    let mut blk = [0u8; LOG_BLOCK_SIZE];
    let slot_off = LOG_BLOCK_HDR_SIZE + record.len();
    let free_off = (slot_off + 2) as u16;

    // 72-byte log block header
    blk[0..2].copy_from_slice(&0x0050u16.to_le_bytes()); // parity 0x40 | checksummed 0x10
    blk[2..4].copy_from_slice(&1u16.to_le_bytes()); // slot_cnt = 1
    blk[4..6].copy_from_slice(&free_off.to_le_bytes());
    blk[6..8].copy_from_slice(&(LOG_BLOCK_SIZE as u16).to_le_bytes());
    blk[8..10].copy_from_slice(&3u16.to_le_bytes()); // version = 3
    blk[10..12].copy_from_slice(&(LOG_BLOCK_SIZE as u16).to_le_bytes());
    blk[12..16].copy_from_slice(&vlf_seq.to_le_bytes());
    blk[16..20].copy_from_slice(&block_sector_off.to_le_bytes());
    blk[20..24].copy_from_slice(&1u32.to_le_bytes()); // record count = 1
    blk[0x30..0x38].copy_from_slice(ts_8b);
    if fill_ff_hdr {
        blk[0x38..0x48].fill(0xFF);
    }

    // Record body at 0x48 + 2-byte slot array entry immediately following (before free_off)
    blk[LOG_BLOCK_HDR_SIZE..slot_off].copy_from_slice(record);
    blk[slot_off..slot_off + 2].copy_from_slice(&(LOG_BLOCK_HDR_SIZE as u16).to_le_bytes());

    // Sector parity markers at each 512-byte sector boundary (parity bit = 0x40)
    for s in 1..7usize {
        blk[s * 512] = 0x40;
    }
    blk[7 * 512] = 0x48; // last sector parity + end-of-block flag
    blk[LOG_BLOCK_SIZE - 1] = 0x06;

    let cksum = compute_log_block_checksum(&blk);
    blk[LOG_CHECKSUM_OFFSET..LOG_CHECKSUM_OFFSET + 4].copy_from_slice(&cksum.to_le_bytes());
    blk
}

/// Generated clean-checkpoint LDF log chunk + matching backup LSNs and VLF offsets.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct GeneratedCheckpointLog {
    /// 65,536-byte `MQTL` payload (3 x 4KB log blocks + zero tail).
    pub log_payload: Vec<u8>,
    pub first_lsn: SqlLsn,
    pub last_lsn: SqlLsn,
    pub checkpoint_lsn: SqlLsn,
    pub vlf_seq: u32,
    /// Byte offset inside LDF where the backed-up active log region starts (`vlf_offset + base_blk * 512`).
    pub active_start_offset: u64,
    /// Byte offset inside LDF where the backed-up active log region ends (`active_start + 12288`).
    pub active_end_offset: u64,
}

/// Build a clean-room 3-block SQL Server 2022 `SIMPLE`-recovery checkpoint LDF stream
/// (`LOP_BEGIN_CKPT` -> `LOP_XACT_CKPT` -> `LOP_END_CKPT`) at `(vlf_seq, base_blk)`.
#[allow(dead_code)]
pub fn build_clean_checkpoint_log(
    vlf_seq: u32,
    base_blk: u32,
    vlf_start_offset: u64,
    timestamp: NaiveDateTime,
) -> GeneratedCheckpointLog {
    let ts_8b = encode_sql_datetime_8b(timestamp);

    let begin_lsn = SqlLsn {
        vlf: vlf_seq,
        blk: base_blk,
        slot: 1,
    };
    let prev_ckpt_lsn = SqlLsn {
        vlf: vlf_seq,
        blk: base_blk.saturating_sub(24).max(16),
        slot: 1,
    };
    let last_lsn = SqlLsn {
        vlf: vlf_seq,
        blk: base_blk + 24,
        slot: 1,
    };

    // Record 0: LOP_BEGIN_CKPT (op = 0x96, 96 bytes -> slot at 0xA8, free_off = 0xAA)
    let mut rec0 = vec![0u8; 96];
    rec0[0..2].copy_from_slice(&0u16.to_le_bytes());
    rec0[2..4].copy_from_slice(&0x0060u16.to_le_bytes());
    rec0[4..14].copy_from_slice(&prev_ckpt_lsn.encode());
    rec0[22] = 0x96; // LOP_BEGIN_CKPT
    rec0[23] = 0x00;
    rec0[24..32].copy_from_slice(&ts_8b);
    rec0[42..44].copy_from_slice(&SQL_2022_DB_VERSION.to_le_bytes());
    rec0[44..46].copy_from_slice(&SQL_2022_MIN_VERSION.to_le_bytes());

    // Record 1: LOP_XACT_CKPT (op = 0x98, ctx = 0x17, 32 bytes -> slot at 0x68, free_off = 0x6A)
    let mut rec1 = vec![0u8; 32];
    rec1[2..4].copy_from_slice(&0x0018u16.to_le_bytes());
    rec1[22] = 0x98; // LOP_XACT_CKPT
    rec1[23] = 0x17;

    // Record 2: LOP_END_CKPT (op = 0x99, 144 bytes -> slot at 0xD8, free_off = 0xDA)
    let mut rec2 = vec![0u8; 144];
    rec2[2..4].copy_from_slice(&0x0088u16.to_le_bytes());
    rec2[4..14].copy_from_slice(&begin_lsn.encode());
    rec2[22] = 0x99; // LOP_END_CKPT
    rec2[23] = 0x00;
    rec2[24..32].copy_from_slice(&ts_8b);
    rec2[32..42].copy_from_slice(&begin_lsn.encode());
    rec2[42..44].copy_from_slice(&SQL_2022_DB_VERSION.to_le_bytes());

    let b0 = build_log_block(vlf_seq, base_blk, &ts_8b, true, &rec0);
    let b1 = build_log_block(vlf_seq, base_blk + 8, &ts_8b, true, &rec1);
    let b2 = build_log_block(vlf_seq, base_blk + 16, &ts_8b, false, &rec2);

    let mut payload = vec![0u8; LOG_CHUNK_SIZE];
    payload[0..LOG_BLOCK_SIZE].copy_from_slice(&b0);
    payload[LOG_BLOCK_SIZE..2 * LOG_BLOCK_SIZE].copy_from_slice(&b1);
    payload[2 * LOG_BLOCK_SIZE..3 * LOG_BLOCK_SIZE].copy_from_slice(&b2);

    let active_start_offset = vlf_start_offset + (base_blk as u64) * 512;
    let active_end_offset = active_start_offset + (3 * LOG_BLOCK_SIZE as u64);

    GeneratedCheckpointLog {
        log_payload: payload,
        first_lsn: begin_lsn,
        last_lsn,
        checkpoint_lsn: begin_lsn,
        vlf_seq,
        active_start_offset,
        active_end_offset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveTime;

    #[test]
    fn generated_checkpoint_log_blocks_have_valid_checksums_and_lsns() {
        let dt = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap(),
            NaiveTime::from_hms_opt(19, 0, 0).unwrap(),
        );
        let gen = build_clean_checkpoint_log(42, 288, 0x2000, dt);
        assert_eq!(gen.log_payload.len(), 65_536);
        assert_eq!(gen.active_start_offset, 0x26000);
        assert_eq!(gen.active_end_offset, 0x29000);
        for i in 0..3usize {
            let blk: &[u8; LOG_BLOCK_SIZE] =
                gen.log_payload[i * LOG_BLOCK_SIZE..(i + 1) * LOG_BLOCK_SIZE]
                    .try_into()
                    .unwrap();
            let stored = u32::from_le_bytes(blk[0x18..0x1C].try_into().unwrap());
            assert_eq!(stored, compute_log_block_checksum(blk), "block {i} checksum");
        }
    }

    #[test]
    fn log_block_checksum_detects_bit_flip_and_generation_is_deterministic() {
        let dt = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 4, 16).unwrap(),
            NaiveTime::from_hms_opt(12, 34, 56).unwrap(),
        );
        let a = build_clean_checkpoint_log(42, 320, 0x2000, dt);
        let b = build_clean_checkpoint_log(42, 320, 0x2000, dt);
        assert_eq!(a.log_payload, b.log_payload);
        assert_eq!(a.first_lsn, b.first_lsn);
        assert_eq!(a.checkpoint_lsn, b.checkpoint_lsn);
        assert_eq!(a.last_lsn, b.last_lsn);

        // Flip 1 bit in block 0 payload and verify checksum detects corruption
        let mut blk0: [u8; LOG_BLOCK_SIZE] = a.log_payload[..LOG_BLOCK_SIZE].try_into().unwrap();
        let stored = u32::from_le_bytes(blk0[0x18..0x1C].try_into().unwrap());
        blk0[0x60] ^= 0x01;
        assert_ne!(stored, compute_log_block_checksum(&blk0));
    }

    #[test]
    #[ignore = "Milestone 3b live SQL Server verification helper (set BAK_SPIKE_DIR)"]
    fn m3b_pure_rust_ldf_with_ref_a_mdf() {
        use crate::executor::script::procedural::mtf::parse_mtf_backup;
        use crate::executor::script::procedural::mtf_writer::{
            build_mtf_backup, MtfBackupSpec, MtfFileEntry, MtfVlfEntry,
        };
        use uuid::Uuid;

        let dir = std::env::var("BAK_SPIKE_DIR").expect("BAK_SPIKE_DIR env var");
        let ref_bytes = std::fs::read(format!("{dir}/ref_a_empty.bak")).expect("read ref_a");
        let parsed = parse_mtf_backup(&ref_bytes);
        assert!(parsed.valid);
        let set = &parsed.sets[0];

        let mut pages_bytes = set.mqda_streams[0][2..].to_vec();
        let overlay = &set.mqda_streams[2][2..];
        pages_bytes[..overlay.len()].copy_from_slice(overlay);

        // Read RefA's BindingID, RecoveryForkID, file GUIDs, and Boot checkpoint LSN
        let mqci_pos = ref_bytes.windows(4).rposition(|w| w == b"SCIN").unwrap();
        let scin = &ref_bytes[mqci_pos..];
        let vlf_seq = u32::from_le_bytes(scin[32..36].try_into().unwrap());
        let base_blk = u32::from_le_bytes(scin[36..40].try_into().unwrap());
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

        // Synthesize 100% pure-Rust LDF log (ZERO bytes from RefA's MQTL!)
        let now = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap(),
            NaiveTime::from_hms_opt(20, 15, 0).unwrap(),
        );
        let pure_log = build_clean_checkpoint_log(vlf_seq, base_blk, 0x2000, now);

        let spec = MtfBackupSpec {
            database_name: "M3bPureLog".to_string(),
            server_name: "TSQLLITE".to_string(),
            user_name: "sa".to_string(),
            backup_name: None,
            backup_description: None,
            is_differential: false,
            media_family_id: 0x0B0B_CAFE,
            media_set_guid: Uuid::new_v4(),
            backup_set_guid: Uuid::new_v4(),
            binding_id,
            recovery_fork_id,
            creation_date: now,
            backup_start_date: now,
            backup_finish_date: now,
            first_lsn: pure_log.first_lsn,
            last_lsn: pure_log.last_lsn,
            checkpoint_lsn: pure_log.checkpoint_lsn,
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
                    backed_up_bytes: pure_log.active_end_offset - pure_log.active_start_offset,
                },
            ],
            mdf_pages_bytes: pages_bytes,
            vlfs: vec![
                MtfVlfEntry {
                    file_id: 2,
                    vlf_seq: pure_log.vlf_seq,
                    vlf_size: 0x001F_0000,
                    vlf_offset: 0x2000,
                    active_start_offset: pure_log.active_start_offset,
                    active_end_offset: pure_log.active_end_offset,
                    status: 0x0040_0002,
                    log_payload: Some(pure_log.log_payload),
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
        std::fs::write(format!("{dir}/m3b_pure_log.bak"), &out).expect("write m3b_pure_log.bak");
    }
}

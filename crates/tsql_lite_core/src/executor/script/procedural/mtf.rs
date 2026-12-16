//! Clean-room Microsoft Tape Format (MTF 1.0) reader for inspecting and verifying
//! real Microsoft SQL Server `.bak` backup files (`RESTORE HEADERONLY`,
//! `RESTORE FILELISTONLY`, `RESTORE VERIFYONLY`).

use crate::catalog::DatabaseFileDef;
use chrono::{NaiveDate, NaiveDateTime, NaiveTime};

pub const MTF_TAPE_MAGIC: &[u8; 4] = b"TAPE";

/// Parsed metadata for a single backup set (`SSET`..`ESET`) inside an MTF `.bak` file.
#[derive(Debug, Clone)]
pub struct MtfBackupSet {
    pub position: i16,
    pub backup_name: Option<String>,
    pub backup_description: Option<String>,
    pub user_name: String,
    pub server_name: String,
    pub database_name: String,
    #[allow(dead_code)]
    pub software_name: String,
    pub software_major: u8,
    pub software_minor: u8,
    pub compressed: bool,
    pub backup_start_date: NaiveDateTime,
    pub backup_finish_date: NaiveDateTime,
    pub backup_size: i64,
    pub mqda_offset: Option<u64>,
    pub mqda_length: u64,
    pub mqda_streams: Vec<Vec<u8>>,
    pub files: Vec<DatabaseFileDef>,
    pub complete: bool,
}

/// Result of parsing an MTF 1.0 `.bak` file.
#[derive(Debug, Clone)]
pub struct MtfParseResult {
    pub format_logical_block_size: usize,
    pub media_name: Option<String>,
    pub software_name: String,
    pub sets: Vec<MtfBackupSet>,
    /// True if all encountered block/stream checksums and bounds were valid and
    /// at least one complete backup set was found.
    pub valid: bool,
    pub error_detail: Option<String>,
}

/// Compute MTF 16-bit word-wise XOR checksum over a byte slice of even length.
pub fn mtf_xor_checksum(bytes: &[u8]) -> u16 {
    let mut sum: u16 = 0;
    for chunk in bytes.as_chunks::<2>().0 {
        sum ^= u16::from_le_bytes(*chunk);
    }
    sum
}

/// Decode a 5-byte MTF_DATE_TIME bit-packed timestamp (MTF 1.0 §4.2).
///
/// Layout (40 bits, big-endian bit order):
/// - bits 39..26 (14 bits): year
/// - bits 25..22 (4 bits):  month (1..=12)
/// - bits 21..17 (5 bits):  day (1..=31)
/// - bits 16..12 (5 bits):  hour (0..=23)
/// - bits 11..6  (6 bits):  minute (0..=59)
/// - bits 5..0   (6 bits):  second (0..=59)
pub fn decode_mtf_datetime(b: &[u8]) -> Option<NaiveDateTime> {
    if b.len() < 5 {
        return None;
    }
    let v: u64 = ((b[0] as u64) << 32)
        | ((b[1] as u64) << 24)
        | ((b[2] as u64) << 16)
        | ((b[3] as u64) << 8)
        | (b[4] as u64);
    let year = ((v >> 26) & 0x3FFF) as i32;
    let month = ((v >> 22) & 0x0F) as u32;
    let day = ((v >> 17) & 0x1F) as u32;
    let hour = ((v >> 12) & 0x1F) as u32;
    let minute = ((v >> 6) & 0x3F) as u32;
    let second = (v & 0x3F) as u32;
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    let time = NaiveTime::from_hms_opt(hour, minute, second)?;
    Some(NaiveDateTime::new(date, time))
}

fn read_u16(bytes: &[u8], off: usize) -> Option<u16> {
    let s = bytes.get(off..off + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u64(bytes: &[u8], off: usize) -> Option<u64> {
    let s = bytes.get(off..off + 8)?;
    Some(u64::from_le_bytes([
        s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
    ]))
}

/// Read an MTF_TAPE_ADDRESS string (size: u16, offset: u16 relative to block start).
fn read_mtf_string(block: &[u8], addr_off: usize, string_type: u8) -> Option<String> {
    let size = read_u16(block, addr_off)? as usize;
    let offset = read_u16(block, addr_off + 2)? as usize;
    if size == 0 || offset == 0 {
        return None;
    }
    let slice = block.get(offset..offset.checked_add(size)?)?;
    let s = match string_type {
        2 => {
            // UTF-16LE
            let units: Vec<u16> = slice
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => {
            // ANSI / UTF-8
            String::from_utf8_lossy(slice).into_owned()
        }
    };
    let trimmed = s.trim_end_matches('\0').to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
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

fn is_known_dblk_type(tag: &[u8]) -> bool {
    if matches!(
        tag,
        b"TAPE"
            | b"SSET"
            | b"VOLB"
            | b"DIRB"
            | b"FILE"
            | b"ESET"
            | b"EOTM"
            | b"SFMB"
            | b"CFIL"
            | b"ESPB"
    ) {
        return true;
    }
    // Microsoft SQL Server vendor-specific MTF descriptor blocks (MSCI, MSDA, MSTL, etc.)
    tag.len() == 4
        && tag[0] == b'M'
        && tag[1] == b'S'
        && tag[2].is_ascii_uppercase()
        && tag[3].is_ascii_uppercase()
}

fn default_dt() -> NaiveDateTime {
    NaiveDateTime::new(
        NaiveDate::from_ymd_opt(2000, 1, 1).unwrap(),
        NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
    )
}

/// Parse an MTF 1.0 `.bak` byte buffer, validating descriptor block and stream
/// header checksums and extracting backup set metadata.
pub fn parse_mtf_backup(bytes: &[u8]) -> MtfParseResult {
    let mut result = MtfParseResult {
        format_logical_block_size: 1024,
        media_name: None,
        software_name: "Microsoft SQL Server".to_string(),
        sets: Vec::new(),
        valid: false,
        error_detail: None,
    };

    if bytes.len() < 52 || &bytes[0..4] != MTF_TAPE_MAGIC {
        result.error_detail = Some("Not an MTF backup file (missing TAPE header).".to_string());
        return result;
    }

    let mut pos: usize = 0;
    let mut flb: usize = 1024;
    let mut current_set: Option<MtfBackupSet> = None;
    let mut any_error: Option<String> = None;

    while pos + 52 <= bytes.len() {
        let prev_pos = pos;
        let hdr = &bytes[pos..pos + 52];
        let dblk_type = &hdr[0..4];

        // Stop on zero-filled trailing media padding
        if dblk_type == [0, 0, 0, 0] {
            break;
        }

        if !is_known_dblk_type(dblk_type) {
            any_error = Some(format!(
                "Unknown MTF descriptor block type {:?} at offset {}.",
                String::from_utf8_lossy(dblk_type),
                pos
            ));
            break;
        }

        // Validate MTF_DB_HDR 16-bit XOR checksum (bytes 0..50 vs u16 at 50..52)
        let stored_cksum = u16::from_le_bytes([hdr[50], hdr[51]]);
        if stored_cksum != 0 {
            let computed = mtf_xor_checksum(&hdr[0..50]);
            if computed != stored_cksum {
                any_error = Some(format!(
                    "MTF descriptor block {:?} checksum mismatch at offset {} (stored {:#06x}, computed {:#06x}).",
                    String::from_utf8_lossy(dblk_type),
                    pos,
                    stored_cksum,
                    computed
                ));
                break;
            }
        }

        let offset_to_first_event = u16::from_le_bytes([hdr[8], hdr[9]]) as usize;
        let displayable_size = u64::from_le_bytes([
            hdr[12], hdr[13], hdr[14], hdr[15], hdr[16], hdr[17], hdr[18], hdr[19],
        ]);
        let string_type = hdr[48];

        let block_slice_end = if offset_to_first_event >= 52 && pos + offset_to_first_event <= bytes.len() {
            pos + offset_to_first_event
        } else {
            (pos + flb).min(bytes.len())
        };
        let block = &bytes[pos..block_slice_end];

        match dblk_type {
            b"TAPE" => {
                if let Some(block_flb) = read_u16(block, 0x54) {
                    if block_flb >= 512 && block_flb.is_power_of_two() {
                        flb = block_flb as usize;
                        result.format_logical_block_size = flb;
                    }
                }
                result.media_name = read_mtf_string(block, 0x44, string_type);
                if let Some(sw) = read_mtf_string(block, 0x50, string_type) {
                    result.software_name = sw;
                }
            }
            b"SSET" => {
                if let Some(prev) = current_set.take() {
                    result.sets.push(prev);
                }
                let compression_alg = read_u16(block, 0x3A).unwrap_or(0);
                let data_set_number = read_u16(block, 0x3E).unwrap_or((result.sets.len() + 1) as u16);
                let data_set_name = read_mtf_string(block, 0x40, string_type);
                let data_set_desc = read_mtf_string(block, 0x44, string_type);
                let user_name = read_mtf_string(block, 0x4C, string_type)
                    .unwrap_or_else(|| "sa".to_string());
                let write_dt = block
                    .get(0x58..0x5D)
                    .and_then(decode_mtf_datetime)
                    .unwrap_or_else(default_dt);
                let sw_major = block.get(0x5D).copied().unwrap_or(16);
                let sw_minor = block.get(0x5E).copied().unwrap_or(0);

                // Infer database name from data_set_name when SQL Server uses default "<DB>-Full Database Backup"
                let inferred_db = data_set_name
                    .as_deref()
                    .and_then(|n| n.split('-').next())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "unknown".to_string());

                current_set = Some(MtfBackupSet {
                    position: data_set_number as i16,
                    backup_name: data_set_name,
                    backup_description: data_set_desc,
                    user_name,
                    server_name: "SQLSERVER".to_string(),
                    database_name: inferred_db,
                    software_name: result.software_name.clone(),
                    software_major: sw_major,
                    software_minor: sw_minor,
                    compressed: compression_alg != 0,
                    backup_start_date: write_dt,
                    backup_finish_date: write_dt,
                    backup_size: displayable_size as i64,
                    mqda_offset: None,
                    mqda_length: 0,
                    mqda_streams: Vec::new(),
                    files: Vec::new(),
                    complete: false,
                });
            }
            b"VOLB" => {
                // MTF_VOLB: device_name at 0x38, volume_name at 0x3C, machine_name at 0x40
                if let Some(ref mut set) = current_set {
                    if let Some(machine) = read_mtf_string(block, 0x40, string_type) {
                        if machine.chars().all(|c| !c.is_control()) {
                            set.server_name = machine;
                        }
                    }
                    if let Some(vol) = read_mtf_string(block, 0x3C, string_type) {
                        if !vol.is_empty()
                            && vol.chars().all(|c| c.is_ascii_graphic() || c == ' ')
                        {
                            set.database_name = vol;
                        }
                    }
                }
            }
            b"FILE" => {
                // MTF_FILE: file_name at 0x50
                if let Some(ref mut set) = current_set {
                    if let Some(fname) = read_mtf_string(block, 0x50, string_type) {
                        let is_log = fname.to_ascii_lowercase().ends_with(".ldf");
                        let file_id = (set.files.len() + 1) as i32;
                        let logical = std::path::Path::new(&fname)
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or(&fname)
                            .to_string();
                        set.files.push(DatabaseFileDef {
                            file_id,
                            logical_name: logical,
                            physical_name: fname,
                            file_type: if is_log { "L".to_string() } else { "D".to_string() },
                            filegroup_name: if is_log {
                                None
                            } else {
                                Some("PRIMARY".to_string())
                            },
                            size_bytes: (displayable_size as i64).max(8 * 1024 * 1024),
                            max_size_bytes: -1,
                        });
                    }
                }
            }
            b"ESET" => {
                if let Some(mut set) = current_set.take() {
                    if let Some(end_dt) = block.get(0x4C..0x51).and_then(decode_mtf_datetime) {
                        set.backup_finish_date = end_dt;
                    }
                    set.complete = true;
                    result.sets.push(set);
                }
            }
            b"EOTM" => {
                break;
            }
            _ => {}
        }

        // Walk attached streams starting at offset_to_first_event if within block
        if offset_to_first_event >= 52 && pos + offset_to_first_event <= bytes.len() {
            let mut spos = pos + offset_to_first_event;
            let mut stream_err = false;
            loop {
                if spos + 22 > bytes.len() {
                    // Truncated stream header or trailing bytes at EOF
                    if matches!(dblk_type, b"SSET" | b"VOLB" | b"FILE") {
                        any_error = Some(format!(
                            "Truncated MTF stream header at offset {}.",
                            spos
                        ));
                        stream_err = true;
                    }
                    pos = bytes.len();
                    break;
                }
                let shdr = &bytes[spos..spos + 22];
                let sid = &shdr[0..4];

                // Check if we've reached the next DBLK directly (no stream header)
                if is_known_dblk_type(sid) {
                    pos = spos;
                    break;
                }
                if sid == [0, 0, 0, 0] {
                    pos = align_up(spos + 1, flb);
                    break;
                }

                // Validate 22-byte MTF_STREAM_HDR checksum (XOR of bytes 0..20 vs u16 at 20..22)
                let shdr_cksum = u16::from_le_bytes([shdr[20], shdr[21]]);
                if shdr_cksum != 0 {
                    let computed = mtf_xor_checksum(&shdr[0..20]);
                    if computed != shdr_cksum {
                        any_error = Some(format!(
                            "MTF stream {:?} header checksum mismatch at offset {}.",
                            String::from_utf8_lossy(sid),
                            spos
                        ));
                        stream_err = true;
                        break;
                    }
                }

                let stream_len = read_u64(shdr, 8).unwrap_or(0);
                let comp_alg = read_u16(shdr, 18).unwrap_or(0);
                let data_start = spos + 22;
                let Some(data_end) = data_start.checked_add(stream_len as usize) else {
                    any_error = Some("MTF stream length overflow.".to_string());
                    stream_err = true;
                    break;
                };
                if data_end > bytes.len() {
                    any_error = Some(format!(
                        "Truncated MTF stream {:?}: expected {} bytes at offset {}, file has {} bytes.",
                        String::from_utf8_lossy(sid),
                        stream_len,
                        data_start,
                        bytes.len()
                    ));
                    stream_err = true;
                    break;
                }

                if sid == b"MQDA" {
                    if let Some(ref mut set) = current_set {
                        if set.mqda_offset.is_none() {
                            set.mqda_offset = Some(data_start as u64);
                        }
                        set.mqda_length = set.mqda_length.saturating_add(stream_len);
                        set.mqda_streams.push(bytes[data_start..data_end].to_vec());
                        if set.backup_size == 0 || (stream_len as i64) > set.backup_size {
                            set.backup_size = stream_len as i64;
                        }
                        if comp_alg != 0 {
                            set.compressed = true;
                        }
                    }
                }

                if sid == b"SPAD" {
                    // SPAD pads to the next alignment/FLB boundary. In SQL Server MTF files,
                    // another stream (e.g. MSCI, MQDA) may follow SPAD inside the same DBLK,
                    // or the next DBLK may begin immediately after. Continue the stream loop
                    // so the next 4 bytes are classified as either a DBLK or another stream.
                    spos = if stream_len == 0 {
                        align_up(data_end, flb)
                    } else {
                        align_up(data_end, 4)
                    };
                    if spos >= bytes.len() {
                        pos = spos;
                        break;
                    }
                    continue;
                }

                // Next stream starts at 4-byte aligned boundary
                spos = align_up(data_end, 4);
                if spos >= bytes.len() {
                    pos = spos;
                    break;
                }
            }
            if stream_err {
                break;
            }
        } else {
            pos = align_up(pos + 52, flb);
        }

        if pos <= prev_pos {
            any_error = Some(format!(
                "MTF parser failed to advance past offset {}.",
                prev_pos
            ));
            break;
        }
    }

    if let Some(incomplete_set) = current_set.take() {
        result.sets.push(incomplete_set);
    }

    // Ensure every set has at least synthetic data+log files if no FILE blocks were present
    for set in &mut result.sets {
        if set.files.is_empty() {
            let db = &set.database_name;
            let data_bytes = set.backup_size.max(8 * 1024 * 1024);
            set.files.push(DatabaseFileDef {
                file_id: 1,
                logical_name: db.clone(),
                physical_name: format!("/var/opt/mssql/data/{}.mdf", db),
                file_type: "D".to_string(),
                filegroup_name: Some("PRIMARY".to_string()),
                size_bytes: data_bytes,
                max_size_bytes: -1,
            });
            set.files.push(DatabaseFileDef {
                file_id: 2,
                logical_name: format!("{}_log", db),
                physical_name: format!("/var/opt/mssql/data/{}_log.ldf", db),
                file_type: "L".to_string(),
                filegroup_name: None,
                size_bytes: 8 * 1024 * 1024,
                max_size_bytes: -1,
            });
        }
    }

    if let Some(err) = any_error {
        result.valid = false;
        result.error_detail = Some(err);
    } else if result.sets.is_empty() || !result.sets.iter().any(|s| s.complete) {
        result.valid = false;
        result.error_detail = Some(
            "MTF backup file contains no complete backup sets (missing ESET).".to_string(),
        );
    } else {
        result.valid = true;
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_mtf_datetime(y: u64, m: u64, d: u64, h: u64, min: u64, s: u64) -> [u8; 5] {
        let v: u64 = (y << 26) | (m << 22) | (d << 17) | (h << 12) | (min << 6) | s;
        [
            ((v >> 32) & 0xFF) as u8,
            ((v >> 24) & 0xFF) as u8,
            ((v >> 16) & 0xFF) as u8,
            ((v >> 8) & 0xFF) as u8,
            (v & 0xFF) as u8,
        ]
    }

    fn make_dblk(tag: &[u8; 4], flb: usize, payload_len: usize) -> Vec<u8> {
        let mut blk = vec![0u8; flb];
        blk[0..4].copy_from_slice(tag);
        blk[8..10].copy_from_slice(&(payload_len as u16).to_le_bytes());
        blk[48] = 2; // UTF-16LE
        let cksum = mtf_xor_checksum(&blk[0..50]);
        blk[50..52].copy_from_slice(&cksum.to_le_bytes());
        blk
    }

    fn make_stream(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut s = vec![0u8; 22 + data.len()];
        s[0..4].copy_from_slice(id);
        s[8..16].copy_from_slice(&(data.len() as u64).to_le_bytes());
        let cksum = mtf_xor_checksum(&s[0..20]);
        s[20..22].copy_from_slice(&cksum.to_le_bytes());
        s[22..].copy_from_slice(data);
        s
    }

    #[test]
    fn test_mtf_xor_checksum_and_align_up() {
        assert_eq!(mtf_xor_checksum(&[0x34, 0x12, 0x34, 0x12]), 0x0000);
        assert_eq!(mtf_xor_checksum(&[0x01, 0x00, 0x02, 0x00]), 0x0003);
        assert_eq!(align_up(0, 1024), 0);
        assert_eq!(align_up(1, 4), 4);
        assert_eq!(align_up(1024, 1024), 1024);
        assert_eq!(align_up(1025, 1024), 2048);
    }

    #[test]
    fn test_decode_mtf_datetime_valid_and_invalid() {
        let raw = encode_mtf_datetime(2026, 4, 15, 14, 30, 59);
        let dt = decode_mtf_datetime(&raw).expect("valid datetime");
        assert_eq!(dt.to_string(), "2026-04-15 14:30:59");
        assert!(decode_mtf_datetime(&[0u8; 3]).is_none());
        // Invalid month 15
        let bad = encode_mtf_datetime(2026, 15, 1, 0, 0, 0);
        assert!(decode_mtf_datetime(&bad).is_none());
    }

    #[test]
    fn test_read_mtf_string_ansi_and_utf16le() {
        let mut blk = vec![0u8; 64];
        // ANSI string "Hello" at offset 20, size 5
        blk[0..2].copy_from_slice(&5u16.to_le_bytes());
        blk[2..4].copy_from_slice(&20u16.to_le_bytes());
        blk[20..25].copy_from_slice(b"Hello");
        assert_eq!(read_mtf_string(&blk, 0, 1).as_deref(), Some("Hello"));

        // UTF-16LE string "DB" at offset 32, size 4
        blk[4..6].copy_from_slice(&4u16.to_le_bytes());
        blk[6..8].copy_from_slice(&32u16.to_le_bytes());
        blk[32..36].copy_from_slice(&[b'D', 0, b'B', 0]);
        assert_eq!(read_mtf_string(&blk, 4, 2).as_deref(), Some("DB"));

        // Out-of-bounds offset returns None safely
        blk[8..10].copy_from_slice(&10u16.to_le_bytes());
        blk[10..12].copy_from_slice(&60u16.to_le_bytes());
        assert_eq!(read_mtf_string(&blk, 8, 1), None);
    }

    #[test]
    fn test_is_known_dblk_type_includes_sql_server_vendor_blocks() {
        assert!(is_known_dblk_type(b"TAPE"));
        assert!(is_known_dblk_type(b"SSET"));
        assert!(is_known_dblk_type(b"SFMB"));
        assert!(is_known_dblk_type(b"MSCI"));
        assert!(is_known_dblk_type(b"MSDA"));
        assert!(is_known_dblk_type(b"MSTL"));
        assert!(!is_known_dblk_type(b"MQDA"));
        assert!(!is_known_dblk_type(b"SPAD"));
        assert!(!is_known_dblk_type(b"XXXX"));
    }

    #[test]
    fn test_parse_mtf_spad_between_streams_and_multiple_mqda_streams() {
        let mut buf = Vec::new();
        // TAPE DBLK with SPAD padding to 1024
        let mut tape = make_dblk(b"TAPE", 1024, 96);
        tape[0x54..0x56].copy_from_slice(&1024u16.to_le_bytes());
        let cksum = mtf_xor_checksum(&tape[0..50]);
        tape[50..52].copy_from_slice(&cksum.to_le_bytes());
        let spad = make_stream(b"SPAD", &vec![0u8; 1024 - 96 - 22]);
        tape[96..96 + spad.len()].copy_from_slice(&spad);
        buf.extend_from_slice(&tape);

        // SSET DBLK followed by SPAD, then MSDA DBLK with TWO MQDA streams separated by SPAD
        let mut sset = make_dblk(b"SSET", 1024, 96);
        let spad2 = make_stream(b"SPAD", &vec![0u8; 1024 - 96 - 22]);
        sset[96..96 + spad2.len()].copy_from_slice(&spad2);
        buf.extend_from_slice(&sset);

        let mut msda = vec![0u8; 60];
        msda[0..4].copy_from_slice(b"MSDA");
        msda[8..10].copy_from_slice(&60u16.to_le_bytes());
        let msda_ck = mtf_xor_checksum(&msda[0..50]);
        msda[50..52].copy_from_slice(&msda_ck.to_le_bytes());
        buf.extend_from_slice(&msda);
        buf.extend_from_slice(&make_stream(b"MQDA", &[1, 2, 3, 4]));
        // 4-byte align after 26-byte stream -> 2 pad bytes, or SPAD stream
        let pad_before_spad = align_up(buf.len(), 4) - buf.len();
        buf.resize(buf.len() + pad_before_spad, 0);
        buf.extend_from_slice(&make_stream(b"SPAD", &[0, 0]));
        buf.extend_from_slice(&make_stream(b"MQDA", &[5, 6, 7, 8]));
        let pad_after = align_up(buf.len(), 4) - buf.len();
        buf.resize(buf.len() + pad_after, 0);

        // ESET DBLK at EOF with trailing bytes < 22 (regression test for EOF monotonicity)
        let mut eset = vec![0u8; 64];
        eset[0..4].copy_from_slice(b"ESET");
        eset[8..10].copy_from_slice(&60u16.to_le_bytes());
        let eset_ck = mtf_xor_checksum(&eset[0..50]);
        eset[50..52].copy_from_slice(&eset_ck.to_le_bytes());
        buf.extend_from_slice(&eset);

        let parsed = parse_mtf_backup(&buf);
        assert!(parsed.valid, "expected valid MTF, got {:?}", parsed.error_detail);
        assert_eq!(parsed.sets.len(), 1);
        assert_eq!(parsed.sets[0].mqda_streams.len(), 2);
        assert_eq!(parsed.sets[0].mqda_streams[0], vec![1, 2, 3, 4]);
        assert_eq!(parsed.sets[0].mqda_streams[1], vec![5, 6, 7, 8]);
    }

    #[test]
    fn test_parse_mtf_rejects_corrupt_checksum() {
        let mut tape = make_dblk(b"TAPE", 1024, 96);
        tape[50] ^= 0xFF; // corrupt header checksum
        let parsed = parse_mtf_backup(&tape);
        assert!(!parsed.valid);
        assert!(parsed
            .error_detail
            .as_deref()
            .unwrap_or("")
            .contains("checksum mismatch"));
    }
}

//! Pure, zero-dependency Microsoft SQL Server `WITH COMPRESSION` (`MSSQLBAK`)
//! container and MS-XCA (LZ77 + canonical 15-bit Huffman / XPRESS Huffman)
//! decompressor.
//!
//! When SQL Server executes `BACKUP DATABASE ... WITH COMPRESSION`, it wraps
//! the standard MTF 1.0 byte stream in an `MSSQLBAK` container:
//! - Bytes `0x0000..0x01e0` (480 bytes): container header starting with
//!   `b"MSSQLBAK"`, version `u32`, compression algorithm `u32` (3 = XPRESS Huffman).
//! - From `0x01e0` onward, a sequence of framed records:
//!   - `b"SFMB"` (4 bytes): raw uncompressed 4096-byte MTF filemark block.
//!   - `0x21`: compressed XPRESS Huffman chunk — 28-byte header
//!     (`flag: u8`, `sectors: u8`, `clen: u16 LE`, 24 header/checksum bytes)
//!     followed by `clen` bytes decompressing to
//!     `(if sectors == 0 { 256 } else { sectors }) * 512` bytes.
//!   - `0x20`: uncompressed chunk — 28-byte header followed by `ulen` raw bytes.
//!   - `0x24`: alignment padding record — 24-byte header (`flag: u8`, `_: u8`,
//!     `pad_len: u16 LE`, 20 bytes) followed by `pad_len` padding bytes.
//!   - `0x2c`: end-of-set trailer — advance to next 4096-byte boundary.

pub const MSSQLBAK_MAGIC: &[u8; 8] = b"MSSQLBAK";
const MSSQLBAK_FIRST_CHUNK_OFFSET: usize = 0x1e0;
const CHUNK_HEADER_LEN: usize = 28;
const PAD_HEADER_LEN: usize = 24;
const SFMB_BLOCK_LEN: usize = 4096;
const HUFFMAN_TABLE_BYTES: usize = 256;
const HUFFMAN_SYMBOLS: usize = 512;
const HUFFMAN_MAX_BITS: usize = 15;

/// Returns `true` if `bytes` begins with the SQL Server compressed backup
/// container signature (`MSSQLBAK`).
pub fn is_mssql_compressed_bak(bytes: &[u8]) -> bool {
    bytes.len() >= MSSQLBAK_MAGIC.len() && &bytes[..8] == MSSQLBAK_MAGIC
}

/// Decompress a single MS-XCA XPRESS Huffman block (`buf`) into `expected_len`
/// uncompressed bytes (MS-XCA §2.1.4.3).
///
/// Pure function with no side effects and no external dependencies.
pub fn xpress_huff_decompress(buf: &[u8], expected_len: usize) -> Result<Vec<u8>, String> {
    if buf.len() < HUFFMAN_TABLE_BYTES {
        return Err(format!(
            "XPRESS Huffman block too short ({} bytes, need at least {})",
            buf.len(),
            HUFFMAN_TABLE_BYTES
        ));
    }

    // 1. Unpack 512 4-bit code lengths from the first 256 bytes.
    let mut lengths = [0u8; HUFFMAN_SYMBOLS];
    for (i, &byte) in buf[..HUFFMAN_TABLE_BYTES].iter().enumerate() {
        lengths[i * 2] = byte & 0x0f;
        lengths[i * 2 + 1] = (byte >> 4) & 0x0f;
    }

    // 2. Build a 15-bit canonical Huffman lookup table: `(sym << 4) | bit_len`.
    let mut table = vec![0u16; 1 << HUFFMAN_MAX_BITS];
    let mut code: usize = 0;
    for bits in 1..=HUFFMAN_MAX_BITS {
        code <<= 1;
        let shift = HUFFMAN_MAX_BITS - bits;
        for (sym, &sym_len) in lengths.iter().enumerate() {
            if sym_len as usize == bits {
                let start = code << shift;
                let end = (code + 1) << shift;
                if end > table.len() {
                    return Err("Invalid XPRESS Huffman code table (code overflow)".into());
                }
                let entry = ((sym as u16) << 4) | (bits as u16);
                for slot in &mut table[start..end] {
                    *slot = entry;
                }
                code += 1;
            }
        }
    }

    // 3. Decode the 32-bit MSB-first bitstream refilled in 16-bit LE words.
    let mut pos = HUFFMAN_TABLE_BYTES;
    let read_u16 = |pos: &mut usize| -> u32 {
        if *pos + 2 <= buf.len() {
            let v = u16::from_le_bytes([buf[*pos], buf[*pos + 1]]) as u32;
            *pos += 2;
            v
        } else {
            0
        }
    };

    let mut bits_val: u32 = (read_u16(&mut pos) << 16) | read_u16(&mut pos);
    let mut valid_bits: i32 = 32;

    let mut out = Vec::with_capacity(expected_len);

    while out.len() < expected_len {
        let lookup_idx = (bits_val >> (32 - HUFFMAN_MAX_BITS)) as usize;
        let entry = table[lookup_idx];
        let bit_len = (entry & 0x0f) as i32;
        if bit_len == 0 {
            return Err(format!(
                "Invalid zero-length Huffman symbol at output offset {}",
                out.len()
            ));
        }
        let sym = (entry >> 4) as usize;

        // Consume `bit_len` bits; refill 16 bits strictly when `valid_bits < 16`.
        bits_val = bits_val.wrapping_shl(bit_len as u32);
        valid_bits -= bit_len;
        if valid_bits < 16 {
            let next_word = read_u16(&mut pos);
            bits_val |= next_word << (16 - valid_bits);
            valid_bits += 16;
        }

        if sym < 256 {
            out.push(sym as u8);
            continue;
        }

        if sym == 256 && pos >= buf.len() && out.len() == expected_len {
            break;
        }

        let rel_sym = sym - 256;
        let mut match_len = rel_sym & 0x0f;
        let off_bits = (rel_sym >> 4) as i32;

        if match_len == 15 {
            if pos >= buf.len() {
                return Err("Truncated XPRESS Huffman extended match length".into());
            }
            let b = buf[pos];
            pos += 1;
            if b == 255 {
                if pos + 2 > buf.len() {
                    return Err("Truncated XPRESS Huffman 16-bit match length".into());
                }
                let m16 = u16::from_le_bytes([buf[pos], buf[pos + 1]]) as usize;
                pos += 2;
                if m16 == 0 {
                    if pos + 4 > buf.len() {
                        return Err("Truncated XPRESS Huffman 32-bit match length".into());
                    }
                    match_len = u32::from_le_bytes([
                        buf[pos],
                        buf[pos + 1],
                        buf[pos + 2],
                        buf[pos + 3],
                    ]) as usize;
                    pos += 4;
                } else {
                    match_len = m16;
                }
            } else {
                match_len = (b as usize) + 15;
            }
        }
        match_len = match_len.saturating_add(3);

        let match_off = if off_bits == 0 {
            1usize
        } else {
            let extra = (bits_val >> (32 - off_bits)) as usize;
            bits_val = bits_val.wrapping_shl(off_bits as u32);
            valid_bits -= off_bits;
            if valid_bits < 16 {
                let next_word = read_u16(&mut pos);
                bits_val |= next_word << (16 - valid_bits);
                valid_bits += 16;
            }
            (1usize << off_bits) | extra
        };

        if match_off > out.len() {
            return Err(format!(
                "Invalid XPRESS Huffman back-reference offset {} > output len {}",
                match_off,
                out.len()
            ));
        }

        // Byte-by-byte copy handles overlapping RLE matches (`match_off < match_len`).
        for _ in 0..match_len {
            let b = out[out.len() - match_off];
            out.push(b);
            if out.len() == expected_len {
                break;
            }
        }
    }

    Ok(out)
}

/// Decompress an entire SQL Server `WITH COMPRESSION` (`MSSQLBAK`) `.bak` file
/// into its underlying MTF 1.0 byte stream.
///
/// Pure function.
pub fn decompress_mssql_bak(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if !is_mssql_compressed_bak(bytes) {
        return Err("Not a SQL Server compressed backup (missing MSSQLBAK signature)".into());
    }
    if bytes.len() < MSSQLBAK_FIRST_CHUNK_OFFSET + 4 {
        return Err("Truncated MSSQLBAK container header".into());
    }

    let mut out = Vec::with_capacity(bytes.len().saturating_mul(3));
    let mut pos = MSSQLBAK_FIRST_CHUNK_OFFSET;

    while pos + 4 <= bytes.len() {
        if &bytes[pos..pos + 4] == b"SFMB" {
            let end = (pos + SFMB_BLOCK_LEN).min(bytes.len());
            out.extend_from_slice(&bytes[pos..end]);
            pos = end;
            continue;
        }

        if pos + PAD_HEADER_LEN > bytes.len() {
            break;
        }

        let flag = bytes[pos];
        let sectors = bytes[pos + 1] as usize;
        let payload_len = u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]) as usize;

        match flag {
            0x21 => {
                // Compressed MS-XCA XPRESS Huffman chunk.
                let chunk_start = pos + CHUNK_HEADER_LEN;
                let chunk_end = chunk_start.saturating_add(payload_len);
                if chunk_end > bytes.len() {
                    return Err(format!(
                        "Truncated compressed chunk at offset 0x{:x} (need {}, have {})",
                        pos,
                        chunk_end,
                        bytes.len()
                    ));
                }
                let ulen = (if sectors == 0 { 256 } else { sectors }) * 512;
                let dec = xpress_huff_decompress(&bytes[chunk_start..chunk_end], ulen)?;
                out.extend_from_slice(&dec);
                pos = chunk_end;
            }
            0x20 => {
                // Uncompressed passthrough chunk.
                let ulen = (if sectors == 0 { 256 } else { sectors }) * 512;
                let chunk_start = pos + CHUNK_HEADER_LEN;
                let chunk_end = chunk_start.saturating_add(ulen);
                if chunk_end > bytes.len() {
                    return Err(format!(
                        "Truncated uncompressed chunk at offset 0x{:x}",
                        pos
                    ));
                }
                out.extend_from_slice(&bytes[chunk_start..chunk_end]);
                pos = chunk_end;
            }
            0x24 => {
                // Alignment padding record.
                let next = pos + PAD_HEADER_LEN + payload_len;
                if next <= pos || next > bytes.len() {
                    break;
                }
                pos = next;
            }
            0x2c => {
                // End-of-set trailer: contains a variable-length footer table that may
                // span across a 4096-byte boundary before the next `SFMB` marker.
                let mut next = (pos + SFMB_BLOCK_LEN) & !(SFMB_BLOCK_LEN - 1);
                while next + 4 <= bytes.len() && &bytes[next..next + 4] != b"SFMB" {
                    next += SFMB_BLOCK_LEN;
                }
                if next >= bytes.len() {
                    break;
                }
                pos = next;
            }
            0x00 => {
                // Trailing zero padding at end of file.
                break;
            }
            other => {
                return Err(format!(
                    "Unsupported MSSQLBAK chunk flag 0x{:02x} at offset 0x{:x}",
                    other, pos
                ));
            }
        }
    }

    if out.len() < 4 || &out[..4] != b"TAPE" {
        return Err("Decompressed MSSQLBAK stream does not begin with an MTF TAPE header".into());
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_mssql_compressed_bak_detection() {
        assert!(is_mssql_compressed_bak(b"MSSQLBAK\x02\x00\x00\x00"));
        assert!(!is_mssql_compressed_bak(b"TAPE\x00\x00\x00\x00"));
        assert!(!is_mssql_compressed_bak(b"MSSQLBA"));
    }

    #[test]
    fn test_xpress_huff_decompress_literals_and_rle_match() {
        // Construct a minimal valid XPRESS Huffman stream with 4 symbols of bit-length 2:
        //   sym 65 ('A') -> code 00
        //   sym 66 ('B') -> code 01
        //   sym 256 (match len=3, off_bits=0 -> off=1) -> code 10
        //   sym 257 (match len=4, off_bits=0 -> off=1) -> code 11
        let mut buf = vec![0u8; 256];
        // sym 65: byte 32 high nibble = 2
        buf[32] |= 2 << 4;
        // sym 66: byte 33 low nibble = 2
        buf[33] |= 2;
        // sym 256: byte 128 low nibble = 2
        buf[128] |= 2;
        // sym 257: byte 128 high nibble = 2
        buf[128] |= 2 << 4;

        // Bitstream (MSB-first in 16-bit LE words):
        // 'A' (00), 'B' (01), match len=4 off=1 (11) -> "ABBBBB" (6 bytes)
        // Bits: 00 01 11 00 00000000 -> 0x1c00
        buf.extend_from_slice(&0x1c00u16.to_le_bytes());
        buf.extend_from_slice(&0x0000u16.to_le_bytes());

        let dec = xpress_huff_decompress(&buf, 6).expect("decompress");
        assert_eq!(dec, b"ABBBBB");
    }

    #[test]
    fn test_decompress_mssql_bak_uncompressed_chunk_and_sfmb() {
        let mut bak = vec![0u8; MSSQLBAK_FIRST_CHUNK_OFFSET];
        bak[..8].copy_from_slice(MSSQLBAK_MAGIC);
        bak[8..12].copy_from_slice(&2u32.to_le_bytes());
        bak[12..16].copy_from_slice(&3u32.to_le_bytes());

        // 0x20 uncompressed chunk: 1 sector (512 bytes) starting with "TAPE"
        let mut hdr = [0u8; CHUNK_HEADER_LEN];
        hdr[0] = 0x20;
        hdr[1] = 1; // 1 * 512 = 512 bytes
        bak.extend_from_slice(&hdr);
        let mut payload = vec![0u8; 512];
        payload[..4].copy_from_slice(b"TAPE");
        bak.extend_from_slice(&payload);

        // 0x24 padding record of 8 bytes
        let mut pad_hdr = [0u8; PAD_HEADER_LEN];
        pad_hdr[0] = 0x24;
        pad_hdr[2..4].copy_from_slice(&8u16.to_le_bytes());
        bak.extend_from_slice(&pad_hdr);
        bak.extend_from_slice(&[0u8; 8]);

        // Raw SFMB block
        let mut sfmb = vec![0u8; SFMB_BLOCK_LEN];
        sfmb[..4].copy_from_slice(b"SFMB");
        bak.extend_from_slice(&sfmb);

        let dec = decompress_mssql_bak(&bak).expect("decompress container");
        assert_eq!(dec.len(), 512 + SFMB_BLOCK_LEN);
        assert_eq!(&dec[..4], b"TAPE");
        assert_eq!(&dec[512..516], b"SFMB");
    }

    #[test]
    fn test_decompress_mssql_bak_rejects_bad_magic_and_truncated() {
        assert!(decompress_mssql_bak(b"TAPE\x00\x00\x00\x00").is_err());
        assert!(decompress_mssql_bak(b"MSSQLBAK\x02\x00").is_err());
    }
}

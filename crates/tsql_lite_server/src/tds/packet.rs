use std::io;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const TDS7_LOGIN: u8 = 0x10;
pub const TDS7_PRELOGIN: u8 = 0x12;
pub const SQL_BATCH: u8 = 0x01;
pub const RPC: u8 = 0x03;
pub const TABULAR_RESULT: u8 = 0x04;
pub const ATTENTION: u8 = 0x06;
pub const BULK_LOAD: u8 = 0x07;
pub const TRANSACTION_MANAGER: u8 = 0x0E;

pub const STATUS_EOM: u8 = 0x01;
pub const STATUS_RESET: u8 = 0x08;

pub const HEADER_SIZE: usize = 8;

#[derive(Debug, Clone)]
pub struct PacketHeader {
    pub packet_type: u8,
    pub status: u8,
    pub length: u16,
    pub spid: u16,
    pub packet_id: u8,
    pub window: u8,
}

impl PacketHeader {
    pub fn new(packet_type: u8, length: u16) -> Self {
        Self {
            packet_type,
            status: STATUS_EOM,
            length,
            spid: 0,
            packet_id: 1,
            window: 0,
        }
    }

    pub fn to_bytes(&self) -> [u8; HEADER_SIZE] {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0] = self.packet_type;
        buf[1] = self.status;
        buf[2..4].copy_from_slice(&self.length.to_be_bytes());
        buf[4..6].copy_from_slice(&self.spid.to_be_bytes());
        buf[6] = self.packet_id;
        buf[7] = self.window;
        buf
    }

    pub fn from_bytes(buf: &[u8; HEADER_SIZE]) -> Self {
        Self {
            packet_type: buf[0],
            status: buf[1],
            length: u16::from_be_bytes([buf[2], buf[3]]),
            spid: u16::from_be_bytes([buf[4], buf[5]]),
            packet_id: buf[6],
            window: buf[7],
        }
    }
}

pub async fn read_packet<R: AsyncReadExt + Unpin>(
    reader: &mut R,
) -> io::Result<(PacketHeader, Vec<u8>)> {
    let mut header_buf = [0u8; HEADER_SIZE];
    reader.read_exact(&mut header_buf).await?;
    let header = PacketHeader::from_bytes(&header_buf);

    if (header.length as usize) < HEADER_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "invalid TDS packet length {} (minimum {})",
                header.length, HEADER_SIZE
            ),
        ));
    }

    let data_len = header.length as usize - HEADER_SIZE;
    let mut data = vec![0u8; data_len];
    if data_len > 0 {
        reader.read_exact(&mut data).await?;
    }

    Ok((header, data))
}

pub async fn read_message<R: AsyncReadExt + Unpin>(
    reader: &mut R,
) -> io::Result<(PacketHeader, Vec<u8>)> {
    let (header, mut data) = read_packet(reader).await?;
    let mut current_header = header.clone();

    while (current_header.status & STATUS_EOM) == 0 {
        let (next_header, next_data) = read_packet(reader).await?;
        data.extend_from_slice(&next_data);
        current_header = next_header;
    }

    // Return the first header (containing the packet type) but with final status
    let mut final_header = header;
    final_header.status = current_header.status;
    Ok((final_header, data))
}

pub async fn write_packet<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    packet_type: u8,
    data: &[u8],
) -> io::Result<()> {
    // TDS requires response fragmentation if data + header exceeds the max
    // packet size negotiated by the client (typically 8000 bytes for SSMS).
    // Use a conservative max to avoid oversized packets.
    const MAX_PACKET_SIZE: usize = 4096;
    let max_data_per_packet = MAX_PACKET_SIZE - HEADER_SIZE;

    if data.is_empty() {
        let header = PacketHeader::new(packet_type, HEADER_SIZE as u16);
        writer.write_all(&header.to_bytes()).await?;
        writer.flush().await?;
        return Ok(());
    }

    let chunks: Vec<&[u8]> = data.chunks(max_data_per_packet).collect();
    let total_chunks = chunks.len();
    let mut framed = Vec::with_capacity(data.len() + total_chunks * HEADER_SIZE);

    for (i, chunk) in chunks.iter().enumerate() {
        let is_last = i == total_chunks - 1;
        let length = (HEADER_SIZE + chunk.len()) as u16;
        let mut header = PacketHeader::new(packet_type, length);
        if !is_last {
            header.status = 0x00; // not EOM — more packets follow
        }
        // STATUS_EOM (0x01) is already set by PacketHeader::new for the last chunk
        header.packet_id = ((i + 1) & 0xFF) as u8;
        framed.extend_from_slice(&header.to_bytes());
        framed.extend_from_slice(chunk);
    }

    writer.write_all(&framed).await?;
    writer.flush().await?;
    Ok(())
}

pub struct PacketBuilder {
    buf: Vec<u8>,
}

impl Default for PacketBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl PacketBuilder {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
        }
    }

    pub fn put_u8(&mut self, v: u8) -> &mut Self {
        self.buf.push(v);
        self
    }

    pub fn put_u16_be(&mut self, v: u16) -> &mut Self {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn put_u16_le(&mut self, v: u16) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    pub fn patch_u16_le(&mut self, offset: usize, v: u16) {
        self.buf[offset..offset + 2].copy_from_slice(&v.to_le_bytes());
    }

    pub fn put_u32_le(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    pub fn put_u32_be(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn put_i32_le(&mut self, v: i32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    pub fn put_i64_le(&mut self, v: i64) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    pub fn put_u64_le(&mut self, v: u64) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    pub fn put_bytes(&mut self, data: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(data);
        self
    }

    pub fn put_b_varchar(&mut self, s: &str) -> &mut Self {
        let len = clamp_utf8_len(s, u8::MAX as usize);
        self.buf.push(len as u8);
        self.buf.extend_from_slice(&s.as_bytes()[..len]);
        self
    }

    pub fn put_us_varchar(&mut self, s: &str) -> &mut Self {
        let len = clamp_utf8_len(s, u16::MAX as usize);
        self.buf.extend_from_slice(&(len as u16).to_le_bytes());
        self.buf.extend_from_slice(&s.as_bytes()[..len]);
        self
    }

    pub fn put_b_vchar_utf16(&mut self, s: &str) -> &mut Self {
        let utf16 = clamp_utf16(s, u8::MAX as usize);
        self.buf.push(utf16.len() as u8);
        for c in &utf16 {
            self.buf.extend_from_slice(&c.to_le_bytes());
        }
        self
    }

    pub fn put_us_vchar_utf16(&mut self, s: &str) -> &mut Self {
        let utf16 = clamp_utf16(s, u16::MAX as usize);
        self.buf.extend_from_slice(&(utf16.len() as u16).to_le_bytes());
        for c in &utf16 {
            self.buf.extend_from_slice(&c.to_le_bytes());
        }
        self
    }

    pub fn put_utf16le(&mut self, s: &str) -> &mut Self {
        for c in s.encode_utf16() {
            self.buf.extend_from_slice(&c.to_le_bytes());
        }
        self
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }
}

pub struct PacketReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> PacketReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    pub fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    pub fn pos(&self) -> usize {
        self.pos
    }

    pub fn peek_u8(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    pub fn read_u8(&mut self) -> io::Result<u8> {
        if self.pos >= self.data.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF reading u8",
            ));
        }
        let v = self.data[self.pos];
        self.pos += 1;
        Ok(v)
    }

    pub fn read_u16_be(&mut self) -> io::Result<u16> {
        if self.pos + 2 > self.data.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF reading u16 BE",
            ));
        }
        let v = u16::from_be_bytes([self.data[self.pos], self.data[self.pos + 1]]);
        self.pos += 2;
        Ok(v)
    }

    pub fn read_u16_le(&mut self) -> io::Result<u16> {
        if self.pos + 2 > self.data.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF reading u16 LE",
            ));
        }
        let v = u16::from_le_bytes([self.data[self.pos], self.data[self.pos + 1]]);
        self.pos += 2;
        Ok(v)
    }

    pub fn read_u32_le(&mut self) -> io::Result<u32> {
        if self.pos + 4 > self.data.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF reading u32 LE",
            ));
        }
        let v = u32::from_le_bytes([
            self.data[self.pos],
            self.data[self.pos + 1],
            self.data[self.pos + 2],
            self.data[self.pos + 3],
        ]);
        self.pos += 4;
        Ok(v)
    }

    pub fn read_u64_le(&mut self) -> io::Result<u64> {
        if self.pos + 8 > self.data.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF reading u64 LE",
            ));
        }
        let v = u64::from_le_bytes([
            self.data[self.pos],
            self.data[self.pos + 1],
            self.data[self.pos + 2],
            self.data[self.pos + 3],
            self.data[self.pos + 4],
            self.data[self.pos + 5],
            self.data[self.pos + 6],
            self.data[self.pos + 7],
        ]);
        self.pos += 8;
        Ok(v)
    }
    pub fn read_bytes(&mut self, n: usize) -> io::Result<&[u8]> {
        if self.pos + n > self.data.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF reading bytes",
            ));
        }
        let slice = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    pub fn skip(&mut self, n: usize) -> io::Result<()> {
        if self.pos + n > self.data.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF skipping",
            ));
        }
        self.pos += n;
        Ok(())
    }

    pub fn read_utf16le(&mut self, char_count: usize) -> io::Result<String> {
        let byte_count = char_count * 2;
        let bytes = self.read_bytes(byte_count)?;
        let mut u16s = Vec::with_capacity(char_count);
        for &chunk in bytes.as_chunks::<2>().0 {
            u16s.push(u16::from_le_bytes(chunk));
        }
        Ok(String::from_utf16_lossy(&u16s))
    }
}

fn clamp_utf8_len(s: &str, max_bytes: usize) -> usize {
    if s.len() <= max_bytes {
        return s.len();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn clamp_utf16(s: &str, max_units: usize) -> Vec<u16> {
    let mut out = Vec::new();
    for ch in s.chars() {
        let mut pair = [0u16; 2];
        let encoded = ch.encode_utf16(&mut pair);
        if out.len() + encoded.len() > max_units {
            break;
        }
        out.extend_from_slice(encoded);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn read_packet_rejects_length_smaller_than_header() {
        // Malformed TDS header with length = 4 (< 8) must return InvalidData, never panic.
        let bad = [0x12u8, 0x01, 0x00, 0x04, 0x00, 0x00, 0x01, 0x00];
        let mut cursor = io::Cursor::new(&bad[..]);
        let err = read_packet(&mut cursor)
            .await
            .expect_err("length < 8 must fail cleanly");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn read_packet_accepts_empty_header_only_packet() {
        let ok = [0x01u8, 0x01, 0x00, 0x08, 0x00, 0x00, 0x01, 0x00];
        let mut cursor = io::Cursor::new(&ok[..]);
        let (hdr, data) = read_packet(&mut cursor).await.unwrap();
        assert_eq!(hdr.length, 8);
        assert!(data.is_empty());
    }

    #[test]
    fn varchar_builders_clamp_instead_of_wrapping() {
        let long_ascii = "a".repeat(300);
        let mut b = PacketBuilder::new();
        b.put_b_varchar(&long_ascii);
        let bytes = b.as_bytes();
        assert_eq!(bytes[0], 255);
        assert_eq!(bytes.len(), 1 + 255);

        let huge_ascii = "x".repeat(70_000);
        let mut bu = PacketBuilder::new();
        bu.put_us_varchar(&huge_ascii);
        let ubytes = bu.as_bytes();
        assert_eq!(u16::from_le_bytes([ubytes[0], ubytes[1]]), 65_535);
        assert_eq!(ubytes.len(), 2 + 65_535);

        // Multi-byte UTF-8 boundary must never split a code point.
        let multibyte = "é".repeat(150); // 300 bytes in UTF-8
        let mut bm = PacketBuilder::new();
        bm.put_b_varchar(&multibyte);
        let mbytes = bm.as_bytes();
        assert_eq!(mbytes[0], 254);
        assert!(std::str::from_utf8(&mbytes[1..]).is_ok());

        // Surrogate pair (4 UTF-8 bytes / 2 UTF-16 code units) must never split mid-pair.
        let emoji_tail = format!("{}🚀", "a".repeat(254));
        let mut be = PacketBuilder::new();
        be.put_b_vchar_utf16(&emoji_tail);
        let ebytes = be.as_bytes();
        assert_eq!(ebytes[0], 254, "emoji pair must not be split at unit 255");
        assert_eq!(ebytes.len(), 1 + 254 * 2);

        let huge_u16 = "z".repeat(70_000);
        let mut bu16 = PacketBuilder::new();
        bu16.put_us_vchar_utf16(&huge_u16);
        let u16bytes = bu16.as_bytes();
        assert_eq!(u16::from_le_bytes([u16bytes[0], u16bytes[1]]), 65_535);
        assert_eq!(u16bytes.len(), 2 + 65_535 * 2);
    }
}

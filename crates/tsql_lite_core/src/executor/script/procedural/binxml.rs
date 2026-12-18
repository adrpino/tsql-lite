//! Clean-room, zero-dependency Microsoft SQL Server Binary XML (`[MS-BINXML]`) codec.
//!
//! Decodes and encodes SQL Server `XML` (`xtype = 241`) MDF column payloads
//! (`0xDF 0xFF 0x01 0xB0 0x04 ...`), supporting elements, attributes, XML namespaces,
//! text nodes with entity escaping, comments, processing instructions, CDATA sections,
//! multi-root XML fragments, and full Unicode/surrogate-pair text.

use std::collections::HashMap;

use super::tsql_export::decode_cp1252;

const BINXML_HEADER: [u8; 5] = [0xDF, 0xFF, 0x01, 0xB0, 0x04];

// MS-BINXML structural tokens
const TOK_END_DOC: u8 = 0xEB;
const TOK_QNAME_DEF: u8 = 0xEF;
const TOK_NAME_DEF: u8 = 0xF0;
const TOK_EXTN: u8 = 0xF1;
const TOK_COMMENT: u8 = 0xF3;
const TOK_PI: u8 = 0xF4;
const TOK_END_ATTRS: u8 = 0xF5;
const TOK_ATTR: u8 = 0xF6;
const TOK_END_ELEM: u8 = 0xF7;
const TOK_ELEM: u8 = 0xF8;
const TOK_CDATA: u8 = 0xFA;
const TOK_END_NEST: u8 = 0xFD;
const TOK_XML_DECL: u8 = 0xFE;

// MS-BINXML value tokens
const TOK_SQL_SMALLINT: u8 = 0x01;
const TOK_SQL_INT: u8 = 0x02;
const TOK_SQL_REAL: u8 = 0x03;
const TOK_SQL_FLOAT: u8 = 0x04;
const TOK_SQL_TINYINT: u8 = 0x05;
const TOK_SQL_BIGINT: u8 = 0x08;
const TOK_SQL_UUID: u8 = 0x09;
const TOK_SQL_BIT: u8 = 0x0B;
const TOK_SQL_VARCHAR: u8 = 0x10;
const TOK_SQL_NVARCHAR: u8 = 0x11;
const TOK_SQL_VARBINARY: u8 = 0x12;

fn write_mb32(out: &mut Vec<u8>, mut val: u32) {
    loop {
        let mut byte = (val & 0x7F) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

fn read_mb32(bytes: &[u8], pos: &mut usize) -> Result<u32, String> {
    let mut val: u32 = 0;
    let mut shift: u32 = 0;
    for _ in 0..5 {
        if *pos >= bytes.len() {
            return Err("Truncated MS-BINXML MB32 integer".to_string());
        }
        let b = bytes[*pos];
        *pos += 1;
        val |= ((b & 0x7F) as u32) << shift;
        if (b & 0x80) == 0 {
            return Ok(val);
        }
        shift += 7;
    }
    Err("Overflow in MS-BINXML MB32 integer".to_string())
}

fn read_utf16le_units(bytes: &[u8], pos: &mut usize, unit_count: usize) -> Result<String, String> {
    let byte_len = unit_count
        .checked_mul(2)
        .ok_or_else(|| "MS-BINXML UTF-16 length overflow".to_string())?;
    let end = pos
        .checked_add(byte_len)
        .ok_or_else(|| "MS-BINXML UTF-16 offset overflow".to_string())?;
    if end > bytes.len() {
        return Err("Truncated MS-BINXML UTF-16 string".to_string());
    }
    let units: Vec<u16> = bytes[*pos..end]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    *pos = end;
    Ok(String::from_utf16_lossy(&units))
}

fn write_utf16le_with_len(out: &mut Vec<u8>, s: &str) {
    let units: Vec<u16> = s.encode_utf16().collect();
    write_mb32(out, units.len() as u32);
    for u in units {
        out.extend_from_slice(&u.to_le_bytes());
    }
}

fn escape_xml_text(s: &str, out: &mut String) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#x0D;"),
            _ => out.push(ch),
        }
    }
}

fn escape_xml_attr(s: &str, out: &mut String) {
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\r' => out.push_str("&#x0D;"),
            '\n' => out.push_str("&#x0A;"),
            '\t' => out.push_str("&#x09;"),
            _ => out.push(ch),
        }
    }
}

fn unescape_xml_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi_rel) = s[i..].find(';') {
                let entity = &s[i + 1..i + semi_rel];
                let decoded = match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                        u32::from_str_radix(&entity[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                    }
                    _ if entity.starts_with('#') => entity[1..]
                        .parse::<u32>()
                        .ok()
                        .and_then(char::from_u32),
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i += semi_rel + 1;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Returns `true` if `bytes` begins with the MS-BINXML header (`0xDF 0xFF 0x01`).
pub(crate) fn is_binxml(bytes: &[u8]) -> bool {
    bytes.len() >= 5 && bytes[0] == 0xDF && bytes[1] == 0xFF && bytes[2] == 0x01
}

/// Pure function: decode a SQL Server MS-BINXML byte stream into XML text.
pub(crate) fn decode_binxml(bytes: &[u8]) -> Result<String, String> {
    if !is_binxml(bytes) {
        return Err("Not a valid MS-BINXML stream (missing 0xDF 0xFF 0x01 header)".to_string());
    }

    let mut pos = 5usize;
    let mut names: Vec<String> = Vec::new();
    let mut qnames: Vec<(u32, u32, u32)> = Vec::new();
    let mut stack: Vec<(String, bool)> = Vec::new(); // (qname, start_tag_still_open)
    let mut in_attr = false;
    let mut out = String::new();

    let resolve_qname = |qid: u32, names: &[String], qnames: &[(u32, u32, u32)]| -> Result<String, String> {
        let idx = (qid as usize)
            .checked_sub(1)
            .ok_or_else(|| "Invalid MS-BINXML QNameId 0".to_string())?;
        let &(_ns_id, prefix_id, local_id) = qnames
            .get(idx)
            .ok_or_else(|| format!("Unknown MS-BINXML QNameId {}", qid))?;
        let get_name = |nid: u32| -> Option<&str> {
            if nid == 0 {
                None
            } else {
                names.get((nid - 1) as usize).map(|s| s.as_str())
            }
        };
        match (get_name(prefix_id), get_name(local_id)) {
            (Some(pfx), Some(loc)) if !pfx.is_empty() && !loc.is_empty() => {
                Ok(format!("{}:{}", pfx, loc))
            }
            (Some(pfx), None) | (Some(pfx), Some("")) => Ok(pfx.to_string()),
            (_, Some(loc)) => Ok(loc.to_string()),
            _ => Err(format!("Empty MS-BINXML QName {}", qid)),
        }
    };

    let close_attr = |in_attr: &mut bool, out: &mut String| {
        if *in_attr {
            out.push('"');
            *in_attr = false;
        }
    };

    let ensure_parent_tag_closed = |stack: &mut [(String, bool)], out: &mut String| {
        if let Some((_, open)) = stack.last_mut() {
            if *open {
                out.push('>');
                *open = false;
            }
        }
    };

    while pos < bytes.len() {
        let tok = bytes[pos];
        pos += 1;

        match tok {
            TOK_NAME_DEF => {
                let len = read_mb32(bytes, &mut pos)? as usize;
                let name = read_utf16le_units(bytes, &mut pos, len)?;
                names.push(name);
            }
            TOK_QNAME_DEF => {
                let ns_id = read_mb32(bytes, &mut pos)?;
                let prefix_id = read_mb32(bytes, &mut pos)?;
                let local_id = read_mb32(bytes, &mut pos)?;
                qnames.push((ns_id, prefix_id, local_id));
            }
            TOK_ELEM => {
                close_attr(&mut in_attr, &mut out);
                ensure_parent_tag_closed(&mut stack, &mut out);
                let qid = read_mb32(bytes, &mut pos)?;
                let qname = resolve_qname(qid, &names, &qnames)?;
                out.push('<');
                out.push_str(&qname);
                stack.push((qname, true));
            }
            TOK_ATTR => {
                close_attr(&mut in_attr, &mut out);
                let qid = read_mb32(bytes, &mut pos)?;
                let qname = resolve_qname(qid, &names, &qnames)?;
                out.push(' ');
                out.push_str(&qname);
                out.push_str("=\"");
                in_attr = true;
            }
            TOK_END_ATTRS => {
                close_attr(&mut in_attr, &mut out);
            }
            TOK_END_ELEM => {
                close_attr(&mut in_attr, &mut out);
                let (qname, was_open) = stack
                    .pop()
                    .ok_or_else(|| "Unexpected MS-BINXML EndElem on empty stack".to_string())?;
                if was_open {
                    out.push_str("/>");
                } else {
                    out.push_str("</");
                    out.push_str(&qname);
                    out.push('>');
                }
            }
            TOK_COMMENT => {
                close_attr(&mut in_attr, &mut out);
                ensure_parent_tag_closed(&mut stack, &mut out);
                let len = read_mb32(bytes, &mut pos)? as usize;
                let text = read_utf16le_units(bytes, &mut pos, len)?;
                out.push_str("<!--");
                out.push_str(&text);
                out.push_str("-->");
            }
            TOK_PI => {
                close_attr(&mut in_attr, &mut out);
                ensure_parent_tag_closed(&mut stack, &mut out);
                let target_id = read_mb32(bytes, &mut pos)?;
                let len = read_mb32(bytes, &mut pos)? as usize;
                let val = read_utf16le_units(bytes, &mut pos, len)?;
                let target = names
                    .get((target_id as usize).saturating_sub(1))
                    .map(|s| s.as_str())
                    .unwrap_or("");
                out.push_str("<?");
                out.push_str(target);
                if !val.is_empty() {
                    out.push(' ');
                    out.push_str(&val);
                }
                out.push_str("?>");
            }
            TOK_CDATA => {
                close_attr(&mut in_attr, &mut out);
                ensure_parent_tag_closed(&mut stack, &mut out);
                let len = read_mb32(bytes, &mut pos)? as usize;
                let text = read_utf16le_units(bytes, &mut pos, len)?;
                out.push_str("<![CDATA[");
                out.push_str(&text);
                out.push_str("]]>");
            }
            TOK_XML_DECL => {
                // version (UTF-16), encoding (UTF-16), standalone (u8)
                let vlen = read_mb32(bytes, &mut pos)? as usize;
                let _ = read_utf16le_units(bytes, &mut pos, vlen)?;
                let elen = read_mb32(bytes, &mut pos)? as usize;
                let _ = read_utf16le_units(bytes, &mut pos, elen)?;
                if pos < bytes.len() {
                    pos += 1;
                }
            }
            TOK_EXTN => {
                let len = read_mb32(bytes, &mut pos)? as usize;
                pos = pos
                    .checked_add(len)
                    .filter(|&e| e <= bytes.len())
                    .ok_or_else(|| "Truncated MS-BINXML extension payload".to_string())?;
            }
            TOK_END_DOC | TOK_END_NEST => {
                close_attr(&mut in_attr, &mut out);
            }
            TOK_SQL_NVARCHAR => {
                let len = read_mb32(bytes, &mut pos)? as usize;
                let s = read_utf16le_units(bytes, &mut pos, len)?;
                if in_attr {
                    escape_xml_attr(&s, &mut out);
                } else {
                    ensure_parent_tag_closed(&mut stack, &mut out);
                    escape_xml_text(&s, &mut out);
                }
            }
            TOK_SQL_VARCHAR => {
                let len = read_mb32(bytes, &mut pos)? as usize;
                let end = pos
                    .checked_add(len)
                    .filter(|&e| e <= bytes.len())
                    .ok_or_else(|| "Truncated MS-BINXML SQL_VARCHAR".to_string())?;
                let s = decode_cp1252(&bytes[pos..end]);
                pos = end;
                if in_attr {
                    escape_xml_attr(&s, &mut out);
                } else {
                    ensure_parent_tag_closed(&mut stack, &mut out);
                    escape_xml_text(&s, &mut out);
                }
            }
            TOK_SQL_BIT | TOK_SQL_TINYINT | TOK_SQL_SMALLINT | TOK_SQL_INT | TOK_SQL_BIGINT
            | TOK_SQL_REAL | TOK_SQL_FLOAT | TOK_SQL_UUID | TOK_SQL_VARBINARY => {
                let rendered = match tok {
                    TOK_SQL_BIT if pos < bytes.len() => {
                        let b = bytes[pos] != 0;
                        pos += 1;
                        if b { "1".to_string() } else { "0".to_string() }
                    }
                    TOK_SQL_TINYINT if pos < bytes.len() => {
                        let v = bytes[pos];
                        pos += 1;
                        v.to_string()
                    }
                    TOK_SQL_SMALLINT if pos + 2 <= bytes.len() => {
                        let v = i16::from_le_bytes([bytes[pos], bytes[pos + 1]]);
                        pos += 2;
                        v.to_string()
                    }
                    TOK_SQL_INT if pos + 4 <= bytes.len() => {
                        let v = i32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap());
                        pos += 4;
                        v.to_string()
                    }
                    TOK_SQL_BIGINT if pos + 8 <= bytes.len() => {
                        let v = i64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
                        pos += 8;
                        v.to_string()
                    }
                    TOK_SQL_REAL if pos + 4 <= bytes.len() => {
                        let v = f32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap());
                        pos += 4;
                        v.to_string()
                    }
                    TOK_SQL_FLOAT if pos + 8 <= bytes.len() => {
                        let v = f64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap());
                        pos += 8;
                        v.to_string()
                    }
                    TOK_SQL_UUID if pos + 16 <= bytes.len() => {
                        let arr: [u8; 16] = bytes[pos..pos + 16].try_into().unwrap();
                        pos += 16;
                        uuid::Uuid::from_bytes_le(arr).to_string()
                    }
                    TOK_SQL_VARBINARY => {
                        let len = read_mb32(bytes, &mut pos)? as usize;
                        let end = pos
                            .checked_add(len)
                            .filter(|&e| e <= bytes.len())
                            .ok_or_else(|| "Truncated MS-BINXML SQL_VARBINARY".to_string())?;
                        let mut hex = String::with_capacity(len * 2);
                        for &b in &bytes[pos..end] {
                            use std::fmt::Write;
                            let _ = write!(hex, "{:02X}", b);
                        }
                        pos = end;
                        hex
                    }
                    _ => return Err(format!("Truncated MS-BINXML scalar token 0x{:02X}", tok)),
                };
                if in_attr {
                    escape_xml_attr(&rendered, &mut out);
                } else {
                    ensure_parent_tag_closed(&mut stack, &mut out);
                    escape_xml_text(&rendered, &mut out);
                }
            }
            other => {
                return Err(format!("Unsupported MS-BINXML token 0x{:02X} at offset {}", other, pos - 1));
            }
        }
    }

    close_attr(&mut in_attr, &mut out);
    Ok(out)
}

struct BinXmlEncoder {
    out: Vec<u8>,
    name_ids: HashMap<String, u32>,
    qname_ids: HashMap<(u32, u32, u32), u32>,
    ns_scopes: Vec<Vec<(String, String)>>, // stack of (prefix, uri)
}

impl BinXmlEncoder {
    fn new() -> Self {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(&BINXML_HEADER);
        Self {
            out,
            name_ids: HashMap::new(),
            qname_ids: HashMap::new(),
            ns_scopes: Vec::new(),
        }
    }

    fn intern_name(&mut self, name: &str) -> u32 {
        if let Some(&id) = self.name_ids.get(name) {
            return id;
        }
        let id = (self.name_ids.len() + 1) as u32;
        self.name_ids.insert(name.to_string(), id);
        self.out.push(TOK_NAME_DEF);
        write_utf16le_with_len(&mut self.out, name);
        id
    }

    fn intern_qname(&mut self, ns_uri: &str, prefix: &str, local: &str) -> u32 {
        let ns_id = if ns_uri.is_empty() {
            0
        } else {
            self.intern_name(ns_uri)
        };
        let prefix_id = if prefix.is_empty() {
            0
        } else {
            self.intern_name(prefix)
        };
        let local_id = if local.is_empty() {
            0
        } else {
            self.intern_name(local)
        };
        let key = (ns_id, prefix_id, local_id);
        if let Some(&id) = self.qname_ids.get(&key) {
            return id;
        }
        let id = (self.qname_ids.len() + 1) as u32;
        self.qname_ids.insert(key, id);
        self.out.push(TOK_QNAME_DEF);
        write_mb32(&mut self.out, ns_id);
        write_mb32(&mut self.out, prefix_id);
        write_mb32(&mut self.out, local_id);
        id
    }

    fn lookup_ns(&self, prefix: &str) -> String {
        if prefix == "xml" {
            return "http://www.w3.org/XML/1998/namespace".to_string();
        }
        for scope in self.ns_scopes.iter().rev() {
            for (p, uri) in scope.iter().rev() {
                if p == prefix {
                    return uri.clone();
                }
            }
        }
        String::new()
    }

    fn emit_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.out.push(TOK_SQL_NVARCHAR);
        write_utf16le_with_len(&mut self.out, text);
    }
}

fn split_qname(raw: &str) -> (&str, &str) {
    match raw.split_once(':') {
        Some((p, l)) => (p, l),
        None => ("", raw),
    }
}

/// Parse attributes inside a start tag slice (after the element name, before `>` or `/>`).
fn parse_tag_attrs(src: &str) -> Result<Vec<(String, String)>, String> {
    let mut attrs = Vec::new();
    let bytes = src.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let name = src[name_start..i].to_string();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            return Err(format!("Expected '=' after XML attribute '{}'", name));
        }
        i += 1; // skip '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || (bytes[i] != b'"' && bytes[i] != b'\'') {
            return Err(format!("Expected quote for XML attribute '{}'", name));
        }
        let quote = bytes[i];
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if i >= bytes.len() {
            return Err(format!("Unterminated XML attribute value for '{}'", name));
        }
        let val = unescape_xml_entities(&src[val_start..i]);
        i += 1; // skip closing quote
        attrs.push((name, val));
    }
    Ok(attrs)
}

/// Pure function: encode well-formed XML text (or an XML fragment) into SQL Server
/// MS-BINXML binary format (`0xDF 0xFF 0x01 0xB0 0x04 ...`).
pub(crate) fn encode_binxml(xml: &str) -> Result<Vec<u8>, String> {
    let mut enc = BinXmlEncoder::new();
    let bytes = xml.as_bytes();
    let mut i = 0usize;
    let mut open_tags: Vec<String> = Vec::new();

    while i < bytes.len() {
        if bytes[i] != b'<' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'<' {
                i += 1;
            }
            let text = unescape_xml_entities(&xml[start..i]);
            enc.emit_text(&text);
            continue;
        }

        // Comment: <!-- ... -->
        if xml[i..].starts_with("<!--") {
            let end_rel = xml[i + 4..]
                .find("-->")
                .ok_or_else(|| "Unterminated XML comment".to_string())?;
            let comment = &xml[i + 4..i + 4 + end_rel];
            enc.out.push(TOK_COMMENT);
            write_utf16le_with_len(&mut enc.out, comment);
            i += 4 + end_rel + 3;
            continue;
        }

        // CDATA: <![CDATA[ ... ]]>
        if xml[i..].starts_with("<![CDATA[") {
            let end_rel = xml[i + 9..]
                .find("]]>")
                .ok_or_else(|| "Unterminated XML CDATA section".to_string())?;
            let cdata = &xml[i + 9..i + 9 + end_rel];
            enc.emit_text(cdata);
            i += 9 + end_rel + 3;
            continue;
        }

        // Processing Instruction or XML Declaration: <?target data?>
        if xml[i..].starts_with("<?") {
            let end_rel = xml[i + 2..]
                .find("?>")
                .ok_or_else(|| "Unterminated XML processing instruction".to_string())?;
            let inner = &xml[i + 2..i + 2 + end_rel];
            let (target, data) = match inner.find(|c: char| c.is_ascii_whitespace()) {
                Some(sp) => (&inner[..sp], inner[sp..].trim_start()),
                None => (inner, ""),
            };
            // SQL Server strips <?xml ...?> declarations when storing XML values
            if !target.eq_ignore_ascii_case("xml") {
                let target_id = enc.intern_name(target);
                enc.out.push(TOK_PI);
                write_mb32(&mut enc.out, target_id);
                write_utf16le_with_len(&mut enc.out, data);
            }
            i += 2 + end_rel + 2;
            continue;
        }

        // Closing tag: </name>
        if xml[i..].starts_with("</") {
            let end_rel = xml[i + 2..]
                .find('>')
                .ok_or_else(|| "Unterminated XML closing tag".to_string())?;
            let close_name = xml[i + 2..i + 2 + end_rel].trim();
            let expected = open_tags
                .pop()
                .ok_or_else(|| format!("Unexpected XML closing tag </{}>", close_name))?;
            if expected != close_name {
                return Err(format!(
                    "Mismatched XML closing tag: expected </{}>, found </{}>",
                    expected, close_name
                ));
            }
            enc.out.push(TOK_END_ELEM);
            enc.ns_scopes.pop();
            i += 2 + end_rel + 1;
            continue;
        }

        // Opening or self-closing tag: <name attr="val" ... [/]>
        // Scan to closing `>` while respecting quoted attribute values
        let tag_start = i + 1;
        let mut j = tag_start;
        let mut in_quote: Option<u8> = None;
        while j < bytes.len() {
            let b = bytes[j];
            if let Some(q) = in_quote {
                if b == q {
                    in_quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                in_quote = Some(b);
            } else if b == b'>' {
                break;
            }
            j += 1;
        }
        if j >= bytes.len() {
            return Err("Unterminated XML start tag".to_string());
        }
        let raw_inner = &xml[tag_start..j];
        let (inner_trimmed, self_closing) = match raw_inner.trim_end().strip_suffix('/') {
            Some(stripped) => (stripped, true),
            None => (raw_inner, false),
        };
        let (elem_name, attr_src) = match inner_trimmed.find(|c: char| c.is_ascii_whitespace()) {
            Some(sp) => (&inner_trimmed[..sp], &inner_trimmed[sp..]),
            None => (inner_trimmed.trim(), ""),
        };
        if elem_name.is_empty() {
            return Err("Empty XML element name".to_string());
        }

        let attrs = parse_tag_attrs(attr_src)?;

        // Collect namespace declarations on this element before resolving element/attr QNames
        let mut new_scope = Vec::new();
        for (aname, aval) in &attrs {
            if aname == "xmlns" {
                new_scope.push((String::new(), aval.clone()));
            } else if let Some(pfx) = aname.strip_prefix("xmlns:") {
                new_scope.push((pfx.to_string(), aval.clone()));
            }
        }
        enc.ns_scopes.push(new_scope);

        // Emit Element QName & token
        let (elem_pfx, elem_loc) = split_qname(elem_name);
        let elem_ns = enc.lookup_ns(elem_pfx);
        let elem_qid = enc.intern_qname(&elem_ns, elem_pfx, elem_loc);
        enc.out.push(TOK_ELEM);
        write_mb32(&mut enc.out, elem_qid);

        // Emit Attributes
        if !attrs.is_empty() {
            for (aname, aval) in &attrs {
                let aqid = if aname == "xmlns" || aname.starts_with("xmlns:") {
                    // SQL Server stores xmlns[:prefix] in QNameDef(ns=0, prefix=NameId("xmlns..."), local=0)
                    enc.intern_qname("", aname, "")
                } else {
                    let (apfx, aloc) = split_qname(aname);
                    let ans = if apfx.is_empty() {
                        String::new()
                    } else {
                        enc.lookup_ns(apfx)
                    };
                    enc.intern_qname(&ans, apfx, aloc)
                };
                enc.out.push(TOK_ATTR);
                write_mb32(&mut enc.out, aqid);
                if !aval.is_empty() {
                    enc.out.push(TOK_SQL_NVARCHAR);
                    write_utf16le_with_len(&mut enc.out, aval);
                }
            }
            enc.out.push(TOK_END_ATTRS);
        }

        if self_closing {
            enc.out.push(TOK_END_ELEM);
            enc.ns_scopes.pop();
        } else {
            open_tags.push(elem_name.to_string());
        }

        i = j + 1;
    }

    if let Some(unclosed) = open_tags.pop() {
        return Err(format!("Unclosed XML element <{}>", unclosed));
    }

    Ok(enc.out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn decodes_live_sql_server_2022_binxml_vectors() {
        // Exact bytes captured from live SQL Server 2022 ProbeP12.dbo.TXml
        let row1 = hex(
            "dfff01b004f00472006f006f007400ef000001f801f00269006400ef000002f60211013100\
             f00466006c0061006700ef000003f60311047400720075006500f5f0046900740065006d00\
             ef000004f804110d680065006c006c006f0020002600200077006f0072006c006400f7f005\
             65006d00700074007900ef000005f805f7f7",
        );
        assert_eq!(
            decode_binxml(&row1).unwrap(),
            "<root id=\"1\" flag=\"true\"><item>hello &amp; world</item><empty/></root>"
        );

        // Row 3: text fragment
        let row3 = hex("dfff01b00411096a0075007300740020007400650078007400");
        assert_eq!(decode_binxml(&row3).unwrap(), "just text");

        // Row 4: multi-root XML fragment
        let row4 = hex("dfff01b004f0016100ef000001f801f7f0016200ef000002f802f7");
        assert_eq!(decode_binxml(&row4).unwrap(), "<a/><b/>");
    }

    #[test]
    fn roundtrips_xml_documents_namespaces_comments_pi_and_unicode() {
        let cases = [
            "<root id=\"1\" flag=\"true\"><item>hello &amp; world</item><empty/></root>",
            "<ns:doc xmlns:ns=\"http://example.com/ns\" ns:k=\"v\"><!-- note --><?pi val?><t>café 日本語 🚀</t></ns:doc>",
            "just text",
            "<a/><b/>",
            "<el a=\"1 &lt; 2 &amp; &quot;q&quot;\" b=\"\"/>",
            &format!("<big>{}</big>", "Ж".repeat(10_500)),
        ];

        for xml in cases {
            let encoded = encode_binxml(xml).unwrap_or_else(|e| panic!("encode failed for {xml}: {e}"));
            assert!(is_binxml(&encoded));
            let decoded = decode_binxml(&encoded).unwrap_or_else(|e| panic!("decode failed: {e}"));
            assert_eq!(decoded, xml);
        }
    }

    #[test]
    fn encodes_row1_matching_sql_server_2022_byte_for_byte() {
        let xml = "<root id=\"1\" flag=\"true\"><item>hello &amp; world</item><empty/></root>";
        let expected = hex(
            "dfff01b004f00472006f006f007400ef000001f801f00269006400ef000002f60211013100\
             f00466006c0061006700ef000003f60311047400720075006500f5f0046900740065006d00\
             ef000004f804110d680065006c006c006f0020002600200077006f0072006c006400f7f005\
             65006d00700074007900ef000005f805f7f7",
        );
        assert_eq!(encode_binxml(xml).unwrap(), expected);
    }

    #[test]
    fn rejects_invalid_binxml_and_unclosed_xml() {
        assert!(decode_binxml(b"not binxml").is_err());
        assert!(encode_binxml("<unclosed>").is_err());
        assert!(encode_binxml("<a></b>").is_err());
    }
}

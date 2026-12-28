//! Pure zero-dependency OPC ZIP + SQL Server `.bacpac` writer and reader.
//!
//! Produces standards-compliant Microsoft DacFx `.bacpac` archives containing:
//! - `[Content_Types].xml`
//! - `DacMetadata.xml`
//! - `model.xml` (`DataSchemaModel` v1.2 / SchemaVersion 2.9 / Sql160)
//! - `Origin.xml` (including exact SHA-256 checksum of `/model.xml`)
//! - `Data/<schema>.<table>/TableData-000-00000.BCP` (DacFx native BCP format)
//!
//! Also parses `.bacpac` archives back into schemas, tables, typed rows, and
//! routine/view DDLs so `tsql-lite` can both export to SQL Server / `sqlpackage`
//! and natively `RESTORE DATABASE ... FROM DISK = N'*.bacpac'`.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};

use chrono::{NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::catalog::metadata_registry::DatabaseCatalogSnapshot;
use crate::catalog::{ColumnDef, IdentityDef, TableDef};
use crate::storage::StoredRow;
use crate::types::{DataType, Value};

use super::sql_variant_codec::{
    decode_sql_variant, encode_sql_variant, format_datetimeoffset_parts, parse_datetimeoffset_parts,
};
use super::tsql_export::{
    decode_cp1252, encode_cp1252, is_builtin_schema, is_max_length, logical_schema_name,
};

pub(crate) const ZIP_LOCAL_FILE_MAGIC: &[u8; 4] = b"PK\x03\x04";
const ZIP_CENTRAL_DIR_MAGIC: u32 = 0x0201_4b50;
const ZIP_EOCD_MAGIC: u32 = 0x0605_4b50;

/// Returns true if `bytes` begins with a PKZIP Local File Header (`PK\x03\x04`).
#[allow(dead_code)]
pub(crate) fn is_bacpac_archive(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && &bytes[..4] == ZIP_LOCAL_FILE_MAGIC
}

// ============================================================================
// Pure zero-dependency PKZIP writer & reader (Store + Deflate, IEEE CRC-32)
// ============================================================================

/// Compute IEEE 802.3 CRC-32 using `flate2::Crc`.
pub(crate) fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = Crc::new();
    crc.update(data);
    crc.sum()
}

/// Write a standard PKZIP archive from `(path, bytes)` entries.
/// Uses Deflate (method 8) when smaller than uncompressed, otherwise Store (method 0).
pub(crate) fn write_zip_archive(entries: &[(&str, &[u8])]) -> Result<Vec<u8>, String> {
    struct CdRecord {
        name: Vec<u8>,
        method: u16,
        crc32: u32,
        comp_size: u32,
        uncomp_size: u32,
        local_offset: u32,
    }

    let mut out: Vec<u8> = Vec::new();
    let mut cd_records: Vec<CdRecord> = Vec::with_capacity(entries.len());

    for &(name, data) in entries {
        let name_bytes = name.as_bytes();
        let crc = crc32_ieee(data);
        let uncomp_size = u32::try_from(data.len())
            .map_err(|_| format!("ZIP entry '{}' exceeds 4 GiB limit", name))?;

        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(data)
            .map_err(|e| format!("Deflate write failed for '{}': {}", name, e))?;
        let deflated = enc
            .finish()
            .map_err(|e| format!("Deflate finish failed for '{}': {}", name, e))?;

        let (method, payload): (u16, &[u8]) = if deflated.len() < data.len() {
            (8u16, deflated.as_slice())
        } else {
            (0u16, data)
        };
        let comp_size = u32::try_from(payload.len())
            .map_err(|_| format!("Compressed ZIP entry '{}' exceeds 4 GiB limit", name))?;
        let local_offset = u32::try_from(out.len())
            .map_err(|_| "ZIP archive exceeds 4 GiB limit".to_string())?;

        // Local File Header (30 bytes + name)
        out.extend_from_slice(ZIP_LOCAL_FILE_MAGIC);
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed (2.0)
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 filename flag
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0x5421u16.to_le_bytes()); // mod date (2022-01-01)
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&comp_size.to_le_bytes());
        out.extend_from_slice(&uncomp_size.to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(payload);

        cd_records.push(CdRecord {
            name: name_bytes.to_vec(),
            method,
            crc32: crc,
            comp_size,
            uncomp_size,
            local_offset,
        });
    }

    let cd_offset = u32::try_from(out.len())
        .map_err(|_| "ZIP central directory offset exceeds 4 GiB limit".to_string())?;

    for rec in &cd_records {
        // Central Directory File Header (46 bytes + name)
        out.extend_from_slice(&ZIP_CENTRAL_DIR_MAGIC.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version made by
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
        out.extend_from_slice(&rec.method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0x5421u16.to_le_bytes()); // mod date
        out.extend_from_slice(&rec.crc32.to_le_bytes());
        out.extend_from_slice(&rec.comp_size.to_le_bytes());
        out.extend_from_slice(&rec.uncomp_size.to_le_bytes());
        out.extend_from_slice(&(rec.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(&0u16.to_le_bytes()); // comment len
        out.extend_from_slice(&0u16.to_le_bytes()); // disk start
        out.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        out.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        out.extend_from_slice(&rec.local_offset.to_le_bytes());
        out.extend_from_slice(&rec.name);
    }

    let cd_size = (out.len() as u32).saturating_sub(cd_offset);
    let entry_count = u16::try_from(cd_records.len())
        .map_err(|_| "ZIP archive exceeds 65535 entries".to_string())?;

    // End of Central Directory Record (22 bytes)
    out.extend_from_slice(&ZIP_EOCD_MAGIC.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
    out.extend_from_slice(&entry_count.to_le_bytes());
    out.extend_from_slice(&entry_count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len

    Ok(out)
}

/// Read all entries from a PKZIP archive (supports Store and Deflate + verifies CRC-32).
pub(crate) fn read_zip_archive(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    if bytes.len() < 22 {
        return Err("ZIP archive is truncated (smaller than EOCD)".to_string());
    }

    // Search backwards for EOCD signature (max comment length = 65535).
    let min_pos = bytes.len().saturating_sub(22 + 65535);
    let mut eocd_pos = None;
    let mut pos = bytes.len() - 22;
    loop {
        if u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            == ZIP_EOCD_MAGIC
        {
            eocd_pos = Some(pos);
            break;
        }
        if pos == min_pos {
            break;
        }
        pos -= 1;
    }
    let eocd = eocd_pos.ok_or_else(|| "ZIP End of Central Directory not found".to_string())?;
    let total_entries = u16::from_le_bytes([bytes[eocd + 10], bytes[eocd + 11]]) as usize;
    let cd_offset = u32::from_le_bytes([
        bytes[eocd + 16],
        bytes[eocd + 17],
        bytes[eocd + 18],
        bytes[eocd + 19],
    ]) as usize;

    let mut entries = Vec::with_capacity(total_entries);
    let mut cur = cd_offset;

    for _ in 0..total_entries {
        if cur.checked_add(46).is_none_or(|e| e > bytes.len()) {
            return Err("ZIP Central Directory header is truncated".to_string());
        }
        let sig = u32::from_le_bytes([bytes[cur], bytes[cur + 1], bytes[cur + 2], bytes[cur + 3]]);
        if sig != ZIP_CENTRAL_DIR_MAGIC {
            return Err("Invalid ZIP Central Directory signature".to_string());
        }
        let method = u16::from_le_bytes([bytes[cur + 10], bytes[cur + 11]]);
        let expected_crc = u32::from_le_bytes([
            bytes[cur + 16],
            bytes[cur + 17],
            bytes[cur + 18],
            bytes[cur + 19],
        ]);
        let comp_size = u32::from_le_bytes([
            bytes[cur + 20],
            bytes[cur + 21],
            bytes[cur + 22],
            bytes[cur + 23],
        ]) as usize;
        let name_len = u16::from_le_bytes([bytes[cur + 28], bytes[cur + 29]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[cur + 30], bytes[cur + 31]]) as usize;
        let comment_len = u16::from_le_bytes([bytes[cur + 32], bytes[cur + 33]]) as usize;
        let local_offset = u32::from_le_bytes([
            bytes[cur + 42],
            bytes[cur + 43],
            bytes[cur + 44],
            bytes[cur + 45],
        ]) as usize;

        let name_start = cur + 46;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| "ZIP Central Directory entry length overflow".to_string())?;
        let next_cur = name_end
            .checked_add(extra_len)
            .and_then(|v| v.checked_add(comment_len))
            .ok_or_else(|| "ZIP Central Directory entry extends past EOF".to_string())?;
        if next_cur > bytes.len() {
            return Err("ZIP Central Directory entry extends past EOF".to_string());
        }
        let name = String::from_utf8_lossy(&bytes[name_start..name_end]).to_string();
        cur = next_cur;

        // Read Local File Header
        if local_offset.checked_add(30).is_none_or(|e| e > bytes.len())
            || &bytes[local_offset..local_offset + 4] != ZIP_LOCAL_FILE_MAGIC
        {
            return Err(format!("Invalid ZIP Local File Header for '{}'", name));
        }
        let lfh_name_len =
            u16::from_le_bytes([bytes[local_offset + 26], bytes[local_offset + 27]]) as usize;
        let lfh_extra_len =
            u16::from_le_bytes([bytes[local_offset + 28], bytes[local_offset + 29]]) as usize;
        let data_start = local_offset
            .checked_add(30)
            .and_then(|v| v.checked_add(lfh_name_len))
            .and_then(|v| v.checked_add(lfh_extra_len))
            .ok_or_else(|| format!("ZIP Local File Header overflow for '{}'", name))?;
        let data_end = data_start
            .checked_add(comp_size)
            .ok_or_else(|| format!("ZIP payload truncated for '{}'", name))?;
        if data_end > bytes.len() {
            return Err(format!("ZIP payload truncated for '{}'", name));
        }
        let compressed = &bytes[data_start..data_end];
        let uncompressed = match method {
            0 => compressed.to_vec(),
            8 => {
                let mut dec = DeflateDecoder::new(compressed);
                let mut out = Vec::new();
                dec.read_to_end(&mut out)
                    .map_err(|e| format!("Deflate decode failed for '{}': {}", name, e))?;
                out
            }
            other => {
                return Err(format!(
                    "Unsupported ZIP compression method {} for '{}'",
                    other, name
                ))
            }
        };

        let actual_crc = crc32_ieee(&uncompressed);
        if actual_crc != expected_crc {
            return Err(format!(
                "CRC-32 mismatch for ZIP entry '{}' (expected {:#010x}, got {:#010x})",
                name, expected_crc, actual_crc
            ));
        }
        entries.push((name, uncompressed));
    }

    Ok(entries)
}

// ============================================================================
// Pure DacFx XML builders
// ============================================================================

pub(crate) fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Format a SQL identifier inside DacFx `[...]` XML attribute syntax,
/// escaping embedded `]` as `]]` and XML-escaping special characters.
pub(crate) fn dac_bracket_ident(name: &str) -> String {
    format!("[{}]", xml_escape(&name.replace(']', "]]")))
}

pub(crate) fn build_content_types_xml() -> String {
    concat!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>",
        "<Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">",
        "<Default Extension=\"xml\" ContentType=\"text/xml\" />",
        "<Default Extension=\"BCP\" ContentType=\"application/octet-stream\" />",
        "</Types>"
    )
    .to_string()
}

pub(crate) fn build_dac_metadata_xml(db_name: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<DacType xmlns=\"http://schemas.microsoft.com/sqlserver/dac/Serialization/2012/02\">\
<Name>{}</Name>\
<Version>1.0.0.0</Version>\
</DacType>",
        xml_escape(db_name)
    )
}

fn dac_type_specifier_xml(ty: &DataType, is_rowversion: bool) -> String {
    if is_rowversion {
        return "<Element Type=\"SqlTypeSpecifier\"><Relationship Name=\"Type\"><Entry><References ExternalSource=\"BuiltIns\" Name=\"[timestamp]\" /></Entry></Relationship></Element>".to_string();
    }
    let (sql_name, extra_props) = match ty {
        DataType::Bit => ("bit", String::new()),
        DataType::TinyInt => ("tinyint", String::new()),
        DataType::SmallInt => ("smallint", String::new()),
        DataType::Int => ("int", String::new()),
        DataType::BigInt => ("bigint", String::new()),
        DataType::Float => ("float", String::new()),
        DataType::Decimal { precision, scale } => (
            "decimal",
            format!(
                "<Property Name=\"Precision\" Value=\"{}\" /><Property Name=\"Scale\" Value=\"{}\" />",
                precision, scale
            ),
        ),
        DataType::Money => ("money", String::new()),
        DataType::SmallMoney => ("smallmoney", String::new()),
        DataType::Char { len } => (
            "char",
            format!("<Property Name=\"Length\" Value=\"{}\" />", len),
        ),
        DataType::VarChar { max_len } => {
            if is_max_length(ty) {
                ("varchar", "<Property Name=\"IsMax\" Value=\"True\" />".to_string())
            } else {
                ("varchar", format!("<Property Name=\"Length\" Value=\"{}\" />", max_len))
            }
        }
        DataType::NChar { len } => (
            "nchar",
            format!("<Property Name=\"Length\" Value=\"{}\" />", len),
        ),
        DataType::NVarChar { max_len } => {
            if is_max_length(ty) {
                ("nvarchar", "<Property Name=\"IsMax\" Value=\"True\" />".to_string())
            } else {
                ("nvarchar", format!("<Property Name=\"Length\" Value=\"{}\" />", max_len))
            }
        }
        DataType::Binary { len } => (
            "binary",
            format!("<Property Name=\"Length\" Value=\"{}\" />", len),
        ),
        DataType::VarBinary { max_len } => {
            if is_max_length(ty) {
                ("varbinary", "<Property Name=\"IsMax\" Value=\"True\" />".to_string())
            } else {
                ("varbinary", format!("<Property Name=\"Length\" Value=\"{}\" />", max_len))
            }
        }
        DataType::Date => ("date", String::new()),
        DataType::Time => ("time", String::new()),
        DataType::DateTime => ("datetime", String::new()),
        DataType::DateTime2 => ("datetime2", String::new()),
        DataType::SmallDateTime => ("smalldatetime", String::new()),
        DataType::DateTimeOffset => ("datetimeoffset", String::new()),
        DataType::UniqueIdentifier => ("uniqueidentifier", String::new()),
        DataType::SqlVariant => ("sql_variant", String::new()),
        DataType::Xml => ("xml", String::new()),
        DataType::Vector { .. } => ("nvarchar", "<Property Name=\"IsMax\" Value=\"True\" />".to_string()),
    };

    format!(
        "<Relationship Name=\"TypeSpecifier\"><Entry><Element Type=\"SqlTypeSpecifier\">{}\
<Relationship Name=\"Type\"><Entry><References ExternalSource=\"BuiltIns\" Name=\"[{}]\" /></Entry></Relationship>\
</Element></Entry></Relationship>",
        extra_props, sql_name
    )
}

/// Build a DacFx `model.xml` document from a [`DatabaseCatalogSnapshot`].
pub(crate) fn build_model_xml(snapshot: &DatabaseCatalogSnapshot) -> String {
    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
<DataSchemaModel FileFormatVersion=\"1.2\" SchemaVersion=\"2.9\" \
DspName=\"Microsoft.Data.Tools.Schema.Sql.Sql160DatabaseSchemaProvider\" \
CollationLcid=\"1033\" CollationCaseSensitive=\"False\" \
xmlns=\"http://schemas.microsoft.com/sqlserver/dac/Serialization/2012/02\">\n\
  <Header>\n\
    <CustomData Category=\"AnsiNulls\"><Metadata Name=\"AnsiNulls\" Value=\"True\" /></CustomData>\n\
    <CustomData Category=\"QuotedIdentifier\"><Metadata Name=\"QuotedIdentifier\" Value=\"True\" /></CustomData>\n\
    <CustomData Category=\"CompatibilityMode\"><Metadata Name=\"CompatibilityMode\" Value=\"160\" /></CustomData>\n\
  </Header>\n\
  <Model>\n\
    <Element Type=\"SqlDatabaseOptions\">\n\
      <Property Name=\"Collation\" Value=\"SQL_Latin1_General_CP1_CI_AS\" />\n\
      <Property Name=\"IsAnsiNullDefaultOn\" Value=\"True\" />\n\
      <Property Name=\"IsAnsiNullsOn\" Value=\"True\" />\n\
      <Property Name=\"IsQuotedIdentifiersOn\" Value=\"True\" />\n\
    </Element>\n",
    );

    // Custom schemas
    let mut schemas: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for s in &snapshot.schemas {
        let logical = logical_schema_name(s);
        if !is_builtin_schema(logical) && seen.insert(logical.to_ascii_lowercase()) {
            schemas.push(logical.to_string());
        }
    }
    for t in &snapshot.tables {
        let logical = logical_schema_name(&t.schema_name);
        if !is_builtin_schema(logical) && seen.insert(logical.to_ascii_lowercase()) {
            schemas.push(logical.to_string());
        }
    }
    schemas.sort_by_key(|s| s.to_ascii_lowercase());
    for s in &schemas {
        xml.push_str(&format!(
            "    <Element Type=\"SqlSchema\" Name=\"{}\">\n\
      <Relationship Name=\"Authorizer\"><Entry><References ExternalSource=\"BuiltIns\" Name=\"[dbo]\" /></Entry></Relationship>\n\
    </Element>\n",
            dac_bracket_ident(s)
        ));
    }

    // Tables (sorted deterministically)
    let mut tables: Vec<&TableDef> = snapshot.tables.iter().collect();
    tables.sort_by(|a, b| {
        a.schema_name
            .to_ascii_lowercase()
            .cmp(&b.schema_name.to_ascii_lowercase())
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });

    for tbl in &tables {
        let schema = logical_schema_name(&tbl.schema_name);
        let tbl_ref = format!("{}.{}", dac_bracket_ident(schema), dac_bracket_ident(&tbl.name));
        xml.push_str(&format!(
            "    <Element Type=\"SqlTable\" Name=\"{}\">\n\
      <Property Name=\"IsAnsiNullsOn\" Value=\"True\" />\n\
      <Relationship Name=\"Columns\">\n",
            tbl_ref
        ));

        for col in &tbl.columns {
            if col.computed_expr.is_some() {
                continue;
            }
            let col_ref = format!("{}.{}", tbl_ref, dac_bracket_ident(&col.name));
            xml.push_str(&format!(
                "        <Entry><Element Type=\"SqlSimpleColumn\" Name=\"{}\">",
                col_ref
            ));
            if !col.nullable || col.primary_key {
                xml.push_str("<Property Name=\"IsNullable\" Value=\"False\" />");
            }
            if let Some(ref ident) = col.identity {
                xml.push_str("<Property Name=\"IsIdentity\" Value=\"True\" />");
                if ident.seed != 1 {
                    xml.push_str(&format!(
                        "<Property Name=\"IdentitySeed\" Value=\"{}\" />",
                        ident.seed
                    ));
                }
                if ident.increment != 1 {
                    xml.push_str(&format!(
                        "<Property Name=\"IdentityIncrement\" Value=\"{}\" />",
                        ident.increment
                    ));
                }
            }
            xml.push_str(&dac_type_specifier_xml(&col.data_type, col.is_rowversion));
            xml.push_str("</Element></Entry>\n");
        }

        xml.push_str("      </Relationship>\n");
        let schema_ext = if is_builtin_schema(schema) {
            " ExternalSource=\"BuiltIns\""
        } else {
            ""
        };
        xml.push_str(&format!(
            "      <Relationship Name=\"Schema\"><Entry><References{} Name=\"{}\" /></Entry></Relationship>\n\
    </Element>\n",
            schema_ext,
            dac_bracket_ident(schema)
        ));

        // Primary key constraint
        let pk_cols: Vec<&ColumnDef> = tbl.columns.iter().filter(|c| c.primary_key).collect();
        if !pk_cols.is_empty() {
            let pk_name = format!("PK_{}_{}", schema, tbl.name);
            xml.push_str(&format!(
                "    <Element Type=\"SqlPrimaryKeyConstraint\" Name=\"{}.{}\">\n\
      <Relationship Name=\"ColumnSpecifications\">\n",
                dac_bracket_ident(schema),
                dac_bracket_ident(&pk_name)
            ));
            for c in pk_cols {
                xml.push_str(&format!(
                    "        <Entry><Element Type=\"SqlIndexedColumnSpecification\">\
<Relationship Name=\"Column\"><Entry><References Name=\"{}.{}\" /></Entry></Relationship>\
</Element></Entry>\n",
                    tbl_ref,
                    dac_bracket_ident(&c.name)
                ));
            }
            xml.push_str(&format!(
                "      </Relationship>\n\
      <Relationship Name=\"DefiningTable\"><Entry><References Name=\"{}\" /></Entry></Relationship>\n\
    </Element>\n",
                tbl_ref
            ));
        }
    }

    // Views
    for v in &snapshot.views {
        let def = v.definition_sql.trim();
        if def.is_empty() {
            continue;
        }
        xml.push_str(&format!(
            "    <Element Type=\"SqlView\" Name=\"{}.{}\">\n\
      <Property Name=\"QueryScript\"><![CDATA[{}]]></Property>\n\
    </Element>\n",
            dac_bracket_ident(logical_schema_name(&v.schema)),
            dac_bracket_ident(&v.name),
            def.replace("]]>", "]]]]><![CDATA[>")
        ));
    }

    // Routines (procedures & functions)
    for r in &snapshot.routines {
        let def = r.definition_sql.trim();
        if def.is_empty() {
            continue;
        }
        let elem_type = match r.kind {
            crate::catalog::RoutineKind::Procedure { .. } => "SqlProcedure",
            crate::catalog::RoutineKind::Function { .. } => "SqlScalarFunction",
        };
        xml.push_str(&format!(
            "    <Element Type=\"{}\" Name=\"{}.{}\">\n\
      <Property Name=\"BodyScript\"><![CDATA[{}]]></Property>\n\
    </Element>\n",
            elem_type,
            dac_bracket_ident(logical_schema_name(&r.schema)),
            dac_bracket_ident(&r.name),
            def.replace("]]>", "]]]]><![CDATA[>")
        ));
    }

    xml.push_str("  </Model>\n</DataSchemaModel>\n");
    xml
}

/// Compute uppercase SHA-256 hex digest.
pub(crate) fn sha256_upper_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Build `Origin.xml` with exact `/model.xml` SHA-256 checksum and export statistics.
pub(crate) fn build_origin_xml(
    model_xml_bytes: &[u8],
    table_row_counts: &[(String, usize)],
    timestamp_iso: &str,
) -> String {
    let model_sha256 = sha256_upper_hex(model_xml_bytes);
    let total_rows: usize = table_row_counts.iter().map(|(_, c)| *c).sum();
    let op_id = Uuid::new_v4();

    let mut top_n = String::new();
    for (name, count) in table_row_counts.iter().take(10) {
        top_n.push_str(&format!(
            "<Table Name=\"{}\" RowCount=\"{}\" />",
            xml_escape(name),
            count
        ));
    }

    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n\
<DacOrigin xmlns=\"http://schemas.microsoft.com/sqlserver/dac/Serialization/2012/02\">\n\
  <PackageProperties>\n\
    <Version>3.1.0.0</Version>\n\
    <ContainsExportedData>true</ContainsExportedData>\n\
    <StreamVersions>\n\
      <Version StreamName=\"Data\">2.0.0.0</Version>\n\
      <Version StreamName=\"DeploymentContributors\">1.0.0.0</Version>\n\
    </StreamVersions>\n\
  </PackageProperties>\n\
  <Operation>\n\
    <Identity>{}</Identity>\n\
    <Start>{}</Start>\n\
    <End>{}</End>\n\
    <ProductName>tsql-lite</ProductName>\n\
    <ProductVersion>{}</ProductVersion>\n\
    <ProductSchema>http://schemas.microsoft.com/sqlserver/dac/Serialization/2012/02</ProductSchema>\n\
  </Operation>\n\
  <ExportStatistics>\n\
    <SourceDatabaseSize>1024</SourceDatabaseSize>\n\
    <TableRowCountTotal>{}</TableRowCountTotal>\n\
    <TableRowCountTopN>{}</TableRowCountTopN>\n\
  </ExportStatistics>\n\
  <Checksums>\n\
    <Checksum Uri=\"/model.xml\">{}</Checksum>\n\
  </Checksums>\n\
  <ModelSchemaVersion>2.9</ModelSchemaVersion>\n\
</DacOrigin>\n",
        op_id,
        xml_escape(timestamp_iso),
        xml_escape(timestamp_iso),
        env!("CARGO_PKG_VERSION"),
        total_rows,
        top_n,
        model_sha256
    )
}

// ============================================================================
// Pure DacFx native BCP binary encoder & decoder
// ============================================================================

fn date_to_days_since_0001(d: NaiveDate) -> u32 {
    let epoch = NaiveDate::from_ymd_opt(1, 1, 1).unwrap();
    (d - epoch).num_days().max(0) as u32
}

fn days_since_0001_to_date(days: u32) -> Result<NaiveDate, String> {
    let epoch = NaiveDate::from_ymd_opt(1, 1, 1).unwrap();
    epoch
        .checked_add_signed(chrono::Duration::days(days as i64))
        .ok_or_else(|| format!("Invalid BCP date day offset {}", days))
}

fn time_to_100ns_ticks(t: NaiveTime) -> u64 {
    let secs = t.num_seconds_from_midnight() as u64;
    let nanos = t.nanosecond() as u64;
    secs * 10_000_000 + (nanos / 100)
}

fn ticks_100ns_to_time(ticks: u64) -> Result<NaiveTime, String> {
    let total_secs = (ticks / 10_000_000) as u32;
    let nanos = ((ticks % 10_000_000) * 100) as u32;
    NaiveTime::from_num_seconds_from_midnight_opt(total_secs, nanos)
        .ok_or_else(|| format!("Invalid BCP time ticks {}", ticks))
}

fn uuid_to_ms_bytes(u: &Uuid) -> [u8; 16] {
    let b = *u.as_bytes();
    [
        b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9], b[10], b[11], b[12], b[13],
        b[14], b[15],
    ]
}

fn ms_bytes_to_uuid(b: &[u8]) -> Uuid {
    Uuid::from_bytes([
        b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9], b[10], b[11], b[12], b[13],
        b[14], b[15],
    ])
}

/// Encode a single [`Value`] in SQL Server DacFx native BCP wire format.
pub(crate) fn encode_bcp_value(out: &mut Vec<u8>, val: &Value, ty: &DataType) {
    let is_max = is_max_length(ty) || matches!(ty, DataType::Xml | DataType::Vector { .. });
    let is_var2 = !is_max
        && matches!(
            ty,
            DataType::Char { .. }
                | DataType::VarChar { .. }
                | DataType::NChar { .. }
                | DataType::NVarChar { .. }
                | DataType::Binary { .. }
                | DataType::VarBinary { .. }
                | DataType::SqlVariant
        );

    if matches!(val, Value::Null) {
        if is_max {
            out.extend_from_slice(&u64::MAX.to_le_bytes());
        } else if is_var2 {
            out.extend_from_slice(&u16::MAX.to_le_bytes());
        } else {
            out.push(0xFF);
        }
        return;
    }

    if is_max {
        let payload: Vec<u8> = match (ty, val) {
            (DataType::NVarChar { .. } | DataType::Xml, Value::NVarChar(s) | Value::NChar(s) | Value::VarChar(s) | Value::Char(s)) => {
                s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
            }
            (DataType::Vector { .. }, other) => {
                other
                    .to_string_value()
                    .encode_utf16()
                    .flat_map(|u| u.to_le_bytes())
                    .collect()
            }
            (DataType::VarChar { .. }, Value::VarChar(s) | Value::Char(s) | Value::NVarChar(s) | Value::NChar(s)) => {
                encode_cp1252(s)
            }
            (DataType::VarBinary { .. }, Value::VarBinary(b) | Value::Binary(b)) => b.clone(),
            _ => Vec::new(),
        };
        out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        if !payload.is_empty() {
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&payload);
        }
        out.extend_from_slice(&0u32.to_le_bytes()); // PLP chunk terminator
        return;
    }

    if is_var2 {
        let payload: Vec<u8> = match (ty, val) {
            (DataType::NChar { .. } | DataType::NVarChar { .. }, Value::NChar(s) | Value::NVarChar(s) | Value::Char(s) | Value::VarChar(s)) => {
                s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
            }
            (DataType::Char { .. } | DataType::VarChar { .. }, Value::Char(s) | Value::VarChar(s) | Value::NChar(s) | Value::NVarChar(s)) => {
                encode_cp1252(s)
            }
            (DataType::Binary { .. } | DataType::VarBinary { .. }, Value::Binary(b) | Value::VarBinary(b)) => {
                b.clone()
            }
            (DataType::SqlVariant, other) => encode_sql_variant(other).unwrap_or_default(),
            _ => Vec::new(),
        };
        let len = (payload.len().min(u16::MAX as usize - 1)) as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&payload[..len as usize]);
        return;
    }

    // Fixed-length columns: 1-byte length prefix + native LE payload.
    match (ty, val) {
        (DataType::Bit, Value::Bit(b)) => {
            out.push(1);
            out.push(if *b { 1 } else { 0 });
        }
        (DataType::TinyInt, Value::TinyInt(v)) => {
            out.push(1);
            out.push(*v);
        }
        (DataType::SmallInt, Value::SmallInt(v)) => {
            out.push(2);
            out.extend_from_slice(&v.to_le_bytes());
        }
        (DataType::Int, Value::Int(v)) => {
            out.push(4);
            out.extend_from_slice(&v.to_le_bytes());
        }
        (DataType::BigInt, Value::BigInt(v)) => {
            out.push(8);
            out.extend_from_slice(&v.to_le_bytes());
        }
        (DataType::Float, Value::Float(bits)) => {
            out.push(8);
            out.extend_from_slice(&bits.to_le_bytes());
        }
        (DataType::Decimal { precision, scale }, Value::Decimal(unscaled, val_scale)) => {
            let adjusted = if *val_scale == *scale {
                *unscaled
            } else if *scale > *val_scale {
                let diff = (*scale - *val_scale) as u32;
                10i128
                    .checked_pow(diff)
                    .map(|p| unscaled.saturating_mul(p))
                    .unwrap_or_else(|| if *unscaled < 0 { i128::MIN } else { i128::MAX })
            } else {
                let diff = (*val_scale - *scale) as u32;
                10i128.checked_pow(diff).map(|p| *unscaled / p).unwrap_or(0)
            };
            let sign: u8 = if adjusted >= 0 { 1 } else { 0 };
            let mag = adjusted.unsigned_abs();
            out.push(19);
            out.push(*precision);
            out.push(*scale);
            out.push(sign);
            out.extend_from_slice(&mag.to_le_bytes());
        }
        (DataType::Money, Value::Money(scaled)) => {
            let raw = *scaled as i64;
            let hi = (raw >> 32) as i32;
            let lo = raw as u32;
            out.push(8);
            out.extend_from_slice(&hi.to_le_bytes());
            out.extend_from_slice(&lo.to_le_bytes());
        }
        (DataType::SmallMoney, Value::SmallMoney(scaled)) => {
            out.push(4);
            out.extend_from_slice(&(*scaled as i32).to_le_bytes());
        }
        (DataType::Date, Value::Date(d)) => {
            let days = date_to_days_since_0001(*d);
            out.push(3);
            out.extend_from_slice(&days.to_le_bytes()[..3]);
        }
        (DataType::Time, Value::Time(t)) => {
            let ticks = time_to_100ns_ticks(*t);
            out.push(5);
            out.extend_from_slice(&ticks.to_le_bytes()[..5]);
        }
        (DataType::DateTime, Value::DateTime(dt)) => {
            let epoch = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
            let mut days = (dt.date() - epoch).num_days() as i32;
            let ms = (dt.time().num_seconds_from_midnight() as u64) * 1000
                + (dt.time().nanosecond() as u64) / 1_000_000;
            let mut ticks300 = ((ms * 300 + 500) / 1000) as u32;
            if ticks300 >= 25_920_000 {
                days = days.saturating_add(1);
                ticks300 = 0;
            }
            out.push(8);
            out.extend_from_slice(&days.to_le_bytes());
            out.extend_from_slice(&ticks300.to_le_bytes());
        }
        (DataType::DateTime2, Value::DateTime2(dt)) => {
            let ticks = time_to_100ns_ticks(dt.time());
            let days = date_to_days_since_0001(dt.date());
            out.push(8);
            out.extend_from_slice(&ticks.to_le_bytes()[..5]);
            out.extend_from_slice(&days.to_le_bytes()[..3]);
        }
        (DataType::SmallDateTime, Value::SmallDateTime(dt)) => {
            let epoch = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
            let days = (dt.date() - epoch).num_days().max(0) as u16;
            let mins = (dt.time().hour() * 60 + dt.time().minute()) as u16;
            out.push(4);
            out.extend_from_slice(&days.to_le_bytes());
            out.extend_from_slice(&mins.to_le_bytes());
        }
        (DataType::DateTimeOffset, Value::DateTimeOffset(s)) => {
            if let Some((utc_dt, offset_mins)) = parse_datetimeoffset_parts(s) {
                let ticks = time_to_100ns_ticks(utc_dt.time());
                let days = date_to_days_since_0001(utc_dt.date());
                out.push(10);
                out.extend_from_slice(&ticks.to_le_bytes()[..5]);
                out.extend_from_slice(&days.to_le_bytes()[..3]);
                out.extend_from_slice(&offset_mins.to_le_bytes());
            } else {
                out.push(0xFF);
            }
        }
        (DataType::UniqueIdentifier, Value::UniqueIdentifier(u)) => {
            out.push(16);
            out.extend_from_slice(&uuid_to_ms_bytes(u));
        }
        _ => {
            out.push(0xFF);
        }
    }
}

/// Decode a single [`Value`] from SQL Server DacFx native BCP wire format.
pub(crate) fn decode_bcp_value(
    data: &[u8],
    pos: &mut usize,
    ty: &DataType,
) -> Result<Value, String> {
    let is_max = is_max_length(ty) || matches!(ty, DataType::Xml | DataType::Vector { .. });
    let is_var2 = !is_max
        && matches!(
            ty,
            DataType::Char { .. }
                | DataType::VarChar { .. }
                | DataType::NChar { .. }
                | DataType::NVarChar { .. }
                | DataType::Binary { .. }
                | DataType::VarBinary { .. }
                | DataType::SqlVariant
        );

    if is_max {
        let end = pos
            .checked_add(8)
            .filter(|&e| e <= data.len())
            .ok_or_else(|| "Truncated BCP MAX length".to_string())?;
        let arr: [u8; 8] = data[*pos..end]
            .try_into()
            .map_err(|_| "Truncated BCP MAX length".to_string())?;
        let total = u64::from_le_bytes(arr);
        *pos = end;
        if total == u64::MAX {
            return Ok(Value::Null);
        }
        let mut payload = Vec::new();
        loop {
            let len_end = pos
                .checked_add(4)
                .filter(|&e| e <= data.len())
                .ok_or_else(|| "Truncated BCP MAX chunk length".to_string())?;
            let len_arr: [u8; 4] = data[*pos..len_end]
                .try_into()
                .map_err(|_| "Truncated BCP MAX chunk length".to_string())?;
            let chunk_len = u32::from_le_bytes(len_arr) as usize;
            *pos = len_end;
            if chunk_len == 0 {
                break;
            }
            let chunk_end = pos
                .checked_add(chunk_len)
                .ok_or_else(|| "BCP MAX chunk length overflow".to_string())?;
            if chunk_end > data.len() {
                return Err("Truncated BCP MAX chunk payload".to_string());
            }
            payload.extend_from_slice(&data[*pos..chunk_end]);
            *pos = chunk_end;
        }
        return match ty {
            DataType::NVarChar { .. } | DataType::Xml => {
                let units: Vec<u16> = payload
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                Ok(Value::NVarChar(String::from_utf16_lossy(&units)))
            }
            DataType::Vector { .. } => {
                let units: Vec<u16> = payload
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                let s = String::from_utf16_lossy(&units);
                match crate::types::parse_vector_literal(&s) {
                    Ok(v) => Ok(Value::Vector(v)),
                    Err(_) => Ok(Value::NVarChar(s)),
                }
            }
            DataType::VarChar { .. } => Ok(Value::VarChar(decode_cp1252(&payload))),
            DataType::VarBinary { .. } => Ok(Value::VarBinary(payload)),
            _ => Ok(Value::Null),
        };
    }

    if is_var2 {
        if pos.checked_add(2).is_none_or(|e| e > data.len()) {
            return Err("Truncated BCP 2-byte length".to_string());
        }
        let len = u16::from_le_bytes([data[*pos], data[*pos + 1]]);
        *pos += 2;
        if len == u16::MAX {
            return Ok(Value::Null);
        }
        let len = len as usize;
        let end = pos
            .checked_add(len)
            .ok_or_else(|| "BCP 2-byte length overflow".to_string())?;
        if end > data.len() {
            return Err("Truncated BCP 2-byte payload".to_string());
        }
        let slice = &data[*pos..end];
        *pos = end;
        return match ty {
            DataType::NChar { .. } | DataType::NVarChar { .. } => {
                let units: Vec<u16> = slice
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                let s = String::from_utf16_lossy(&units);
                if matches!(ty, DataType::NChar { .. }) {
                    Ok(Value::NChar(s))
                } else {
                    Ok(Value::NVarChar(s))
                }
            }
            DataType::Char { .. } => Ok(Value::Char(decode_cp1252(slice))),
            DataType::VarChar { .. } => Ok(Value::VarChar(decode_cp1252(slice))),
            DataType::Binary { .. } => Ok(Value::Binary(slice.to_vec())),
            DataType::VarBinary { .. } => Ok(Value::VarBinary(slice.to_vec())),
            DataType::SqlVariant => Ok(decode_sql_variant(slice)),
            _ => Ok(Value::Null),
        };
    }

    // 1-byte length prefix
    if *pos >= data.len() {
        return Err("Truncated BCP 1-byte length".to_string());
    }
    let len = data[*pos];
    *pos += 1;
    if len == 0xFF {
        return Ok(Value::Null);
    }
    let len = len as usize;
    let end = pos
        .checked_add(len)
        .ok_or_else(|| "BCP fixed payload length overflow".to_string())?;
    if end > data.len() {
        return Err("Truncated BCP fixed payload".to_string());
    }
    let b = &data[*pos..end];
    *pos = end;

    match ty {
        DataType::Bit if len >= 1 => Ok(Value::Bit(b[0] != 0)),
        DataType::TinyInt if len >= 1 => Ok(Value::TinyInt(b[0])),
        DataType::SmallInt if len >= 2 => Ok(Value::SmallInt(i16::from_le_bytes([b[0], b[1]]))),
        DataType::Int if len >= 4 => Ok(Value::Int(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))),
        DataType::BigInt if len >= 8 => Ok(Value::BigInt(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))),
        DataType::Float if len == 4 => {
            let f = f32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64;
            Ok(Value::Float(f.to_bits()))
        }
        DataType::Float if len >= 8 => Ok(Value::Float(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))),
        DataType::Decimal { .. } if len >= 19 => {
            let scale = b[1];
            let sign = b[2];
            let arr: [u8; 16] = b[3..19]
                .try_into()
                .map_err(|_| "Truncated BCP DECIMAL payload".to_string())?;
            let raw_mag = u128::from_le_bytes(arr);
            let mag = i128::try_from(raw_mag)
                .map_err(|_| "BCP DECIMAL magnitude exceeds i128 range".to_string())?;
            let val = if sign == 0 {
                mag.checked_neg()
                    .ok_or_else(|| "BCP DECIMAL negation overflow".to_string())?
            } else {
                mag
            };
            Ok(Value::Decimal(val, scale))
        }
        DataType::Money if len >= 8 => {
            let hi = i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i64;
            let lo = u32::from_le_bytes([b[4], b[5], b[6], b[7]]) as i64;
            Ok(Value::Money(((hi << 32) | lo) as i128))
        }
        DataType::SmallMoney if len >= 4 => {
            Ok(Value::SmallMoney(i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i64))
        }
        DataType::Date if len >= 3 => {
            let days = u32::from_le_bytes([b[0], b[1], b[2], 0]);
            Ok(Value::Date(days_since_0001_to_date(days)?))
        }
        DataType::Time if len >= 5 => {
            let mut buf = [0u8; 8];
            buf[..5].copy_from_slice(&b[..5]);
            Ok(Value::Time(ticks_100ns_to_time(u64::from_le_bytes(buf))?))
        }
        DataType::DateTime if len >= 8 => {
            let days = i32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            let ticks300 = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
            let epoch = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
            let date = epoch
                .checked_add_signed(chrono::Duration::days(days as i64))
                .ok_or_else(|| "Invalid BCP DATETIME date".to_string())?;
            let ms = ((ticks300 as u64) * 1000 + 150) / 300;
            let secs = (ms / 1000) as u32;
            let nanos = ((ms % 1000) * 1_000_000) as u32;
            let time = NaiveTime::from_num_seconds_from_midnight_opt(secs, nanos)
                .ok_or_else(|| "Invalid BCP DATETIME time".to_string())?;
            Ok(Value::DateTime(NaiveDateTime::new(date, time)))
        }
        DataType::DateTime2 if len >= 8 => {
            let mut tbuf = [0u8; 8];
            tbuf[..5].copy_from_slice(&b[..5]);
            let time = ticks_100ns_to_time(u64::from_le_bytes(tbuf))?;
            let days = u32::from_le_bytes([b[5], b[6], b[7], 0]);
            let date = days_since_0001_to_date(days)?;
            Ok(Value::DateTime2(NaiveDateTime::new(date, time)))
        }
        DataType::SmallDateTime if len >= 4 => {
            let days = u16::from_le_bytes([b[0], b[1]]);
            let mins = u16::from_le_bytes([b[2], b[3]]);
            let epoch = NaiveDate::from_ymd_opt(1900, 1, 1).unwrap();
            let date = epoch
                .checked_add_signed(chrono::Duration::days(days as i64))
                .ok_or_else(|| "Invalid BCP SMALLDATETIME date".to_string())?;
            let time = NaiveTime::from_hms_opt((mins / 60) as u32, (mins % 60) as u32, 0)
                .ok_or_else(|| "Invalid BCP SMALLDATETIME time".to_string())?;
            Ok(Value::SmallDateTime(NaiveDateTime::new(date, time)))
        }
        DataType::DateTimeOffset if len >= 10 => {
            let mut tbuf = [0u8; 8];
            tbuf[..5].copy_from_slice(&b[..5]);
            let time = ticks_100ns_to_time(u64::from_le_bytes(tbuf))?;
            let days = u32::from_le_bytes([b[5], b[6], b[7], 0]);
            let date = days_since_0001_to_date(days)?;
            let offset_mins = i16::from_le_bytes([b[8], b[9]]);
            let formatted = format_datetimeoffset_parts(NaiveDateTime::new(date, time), offset_mins)
                .ok_or_else(|| "Invalid BCP DATETIMEOFFSET".to_string())?;
            Ok(Value::DateTimeOffset(formatted))
        }
        DataType::UniqueIdentifier if len >= 16 => Ok(Value::UniqueIdentifier(ms_bytes_to_uuid(b))),
        _ => Err(format!("Unexpected BCP fixed payload len {} for {:?}", len, ty)),
    }
}

/// Encode all rows of a table into a DacFx `.BCP` byte stream.
pub(crate) fn encode_bcp_table(table: &TableDef, rows: &[StoredRow]) -> Vec<u8> {
    let cols: Vec<(usize, &ColumnDef)> = table
        .columns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.computed_expr.is_none())
        .collect();
    let mut out = Vec::new();
    for row in rows {
        if row.deleted {
            continue;
        }
        for &(idx, col) in &cols {
            let val = row.values.get(idx).unwrap_or(&Value::Null);
            encode_bcp_value(&mut out, val, &col.data_type);
        }
    }
    out
}

/// Decode all rows of a table from a DacFx `.BCP` byte stream.
pub(crate) fn decode_bcp_table(
    col_types: &[DataType],
    data: &[u8],
) -> Result<Vec<Vec<Value>>, String> {
    if col_types.is_empty() || data.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let mut row = Vec::with_capacity(col_types.len());
        for ty in col_types {
            row.push(decode_bcp_value(data, &mut pos, ty)?);
        }
        rows.push(row);
    }
    Ok(rows)
}

// ============================================================================
// High-level `.bacpac` export, inspect, and parse
// ============================================================================

/// Export a [`DatabaseCatalogSnapshot`] and its rows into a complete `.bacpac` ZIP archive.
pub(crate) fn export_bacpac(
    snapshot: &DatabaseCatalogSnapshot,
    table_rows: &HashMap<u32, Vec<StoredRow>>,
    timestamp_iso: &str,
) -> Result<Vec<u8>, String> {
    let content_types = build_content_types_xml().into_bytes();
    let dac_metadata = build_dac_metadata_xml(&snapshot.source_database).into_bytes();
    let model_xml = build_model_xml(snapshot).into_bytes();

    let mut tables: Vec<&TableDef> = snapshot.tables.iter().collect();
    tables.sort_by(|a, b| {
        a.schema_name
            .to_ascii_lowercase()
            .cmp(&b.schema_name.to_ascii_lowercase())
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });

    let mut bcp_files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut row_counts: Vec<(String, usize)> = Vec::new();
    for tbl in &tables {
        let schema = logical_schema_name(&tbl.schema_name);
        let rows = table_rows.get(&tbl.id).map(|v| v.as_slice()).unwrap_or(&[]);
        let live_count = rows.iter().filter(|r| !r.deleted).count();
        row_counts.push((format!("{}.{}", schema, tbl.name), live_count));
        if live_count > 0 {
            let bcp_path = format!(
                "Data/{}.{}/TableData-000-00000.BCP",
                schema, tbl.name
            );
            let bcp_bytes = encode_bcp_table(tbl, rows);
            bcp_files.push((bcp_path, bcp_bytes));
        }
    }

    let origin_xml = build_origin_xml(&model_xml, &row_counts, timestamp_iso).into_bytes();

    let mut zip_entries: Vec<(&str, &[u8])> = vec![
        ("[Content_Types].xml", &content_types),
        ("DacMetadata.xml", &dac_metadata),
        ("model.xml", &model_xml),
        ("Origin.xml", &origin_xml),
    ];
    for (path, bytes) in &bcp_files {
        zip_entries.push((path.as_str(), bytes.as_slice()));
    }

    write_zip_archive(&zip_entries)
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct BacpacMetadata {
    pub database_name: String,
    pub model_sha256_valid: bool,
    pub table_count: usize,
    pub total_rows: u64,
    pub compressed_size: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct ExtractedBacpacTable {
    pub schema_name: String,
    pub table_name: String,
    pub columns: Vec<ColumnDef>,
    pub rows: Vec<Vec<Value>>,
}

#[derive(Debug, Clone)]
pub(crate) struct ExtractedBacpacDatabase {
    pub database_name: String,
    pub schemas: Vec<String>,
    pub tables: Vec<ExtractedBacpacTable>,
    pub module_ddls: Vec<String>,
}

fn extract_xml_tag_text<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(&xml[start..end])
}

fn extract_xml_attr<'a>(tag_slice: &'a str, attr: &str) -> Option<&'a str> {
    let needle = format!("{}=\"", attr);
    let start = tag_slice.find(&needle)? + needle.len();
    let end = tag_slice[start..].find('"')? + start;
    Some(&tag_slice[start..end])
}

fn parse_bracketed_parts(name: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut in_bracket = false;
    let chars: Vec<char> = name.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if in_bracket {
            if ch == ']' {
                if i + 1 < chars.len() && chars[i + 1] == ']' {
                    cur.push(']');
                    i += 2;
                    continue;
                }
                in_bracket = false;
                parts.push(xml_unescape(&std::mem::take(&mut cur)));
            } else {
                cur.push(ch);
            }
        } else if ch == '[' {
            in_bracket = true;
        }
        i += 1;
    }
    if !cur.is_empty() {
        parts.push(xml_unescape(&cur));
    }
    parts
}

fn parse_dac_type(type_name: &str, len: Option<u16>, prec: Option<u8>, scale: Option<u8>, is_max: bool) -> DataType {
    match type_name.to_ascii_lowercase().as_str() {
        "bit" => DataType::Bit,
        "tinyint" => DataType::TinyInt,
        "smallint" => DataType::SmallInt,
        "int" => DataType::Int,
        "bigint" => DataType::BigInt,
        "float" | "real" => DataType::Float,
        "decimal" | "numeric" => DataType::Decimal {
            precision: prec.unwrap_or(18),
            scale: scale.unwrap_or(0),
        },
        "money" => DataType::Money,
        "smallmoney" => DataType::SmallMoney,
        "char" => DataType::Char { len: len.unwrap_or(1) },
        "varchar" => DataType::VarChar {
            max_len: if is_max { u16::MAX } else { len.unwrap_or(u16::MAX) },
        },
        "nchar" => DataType::NChar { len: len.unwrap_or(1) },
        "nvarchar" => DataType::NVarChar {
            max_len: if is_max { u16::MAX } else { len.unwrap_or(u16::MAX) },
        },
        "binary" => DataType::Binary { len: len.unwrap_or(1) },
        "timestamp" | "rowversion" => DataType::Binary { len: 8 },
        "varbinary" => DataType::VarBinary {
            max_len: if is_max { u16::MAX } else { len.unwrap_or(u16::MAX) },
        },
        "date" => DataType::Date,
        "time" => DataType::Time,
        "datetime" => DataType::DateTime,
        "datetime2" => DataType::DateTime2,
        "smalldatetime" => DataType::SmallDateTime,
        "datetimeoffset" => DataType::DateTimeOffset,
        "uniqueidentifier" => DataType::UniqueIdentifier,
        "sql_variant" => DataType::SqlVariant,
        "xml" => DataType::Xml,
        _ => DataType::NVarChar { max_len: u16::MAX },
    }
}

/// Inspect a `.bacpac` archive for `RESTORE HEADERONLY` / `RESTORE VERIFYONLY`.
#[allow(dead_code)]
pub(crate) fn inspect_bacpac(bytes: &[u8]) -> Result<BacpacMetadata, String> {
    let entries = read_zip_archive(bytes)?;
    let map: HashMap<String, Vec<u8>> = entries.into_iter().collect();

    let model_bytes = map
        .get("model.xml")
        .ok_or_else(|| "BACPAC archive is missing model.xml".to_string())?;
    let dac_meta = map
        .get("DacMetadata.xml")
        .map(|b| String::from_utf8_lossy(b).to_string())
        .unwrap_or_default();
    let database_name = extract_xml_tag_text(&dac_meta, "Name")
        .map(xml_unescape)
        .unwrap_or_else(|| "RestoredDb".to_string());

    let origin_xml = map
        .get("Origin.xml")
        .map(|b| String::from_utf8_lossy(b).to_string())
        .unwrap_or_default();
    let model_sha256_valid = if let Some(pos) = origin_xml.find("Uri=\"/model.xml\">") {
        let start = pos + "Uri=\"/model.xml\">".len();
        if let Some(end_rel) = origin_xml[start..].find("</Checksum>") {
            let expected = origin_xml[start..start + end_rel].trim();
            expected.eq_ignore_ascii_case(&sha256_upper_hex(model_bytes))
        } else {
            false
        }
    } else {
        true
    };

    let total_rows = extract_xml_tag_text(&origin_xml, "TableRowCountTotal")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let model_str = String::from_utf8_lossy(model_bytes);
    let table_count = model_str.matches("Type=\"SqlTable\"").count();

    Ok(BacpacMetadata {
        database_name,
        model_sha256_valid,
        table_count,
        total_rows,
        compressed_size: bytes.len(),
    })
}

/// Find the byte offset immediately after the matching `</Element>` closing tag
/// for an `<Element ...>` tag starting at `start`, handling nested `<Element>` tags
/// regardless of indentation or formatting.
fn find_matching_element_end(xml: &str, start: usize) -> Option<usize> {
    let bytes = xml.as_bytes();
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            if xml[i..].starts_with("<Element") {
                // Verify tag boundary
                let next = bytes.get(i + 8).copied().unwrap_or(b' ');
                if next == b' ' || next == b'>' || next == b'/' {
                    // Check if self-closing
                    if let Some(gt) = xml[i..].find('>') {
                        let self_closing = gt > 0 && bytes[i + gt - 1] == b'/';
                        if !self_closing {
                            depth += 1;
                        } else if depth == 0 {
                            return Some(i + gt + 1);
                        }
                        i += gt + 1;
                        continue;
                    }
                }
            } else if xml[i..].starts_with("</Element>") {
                depth = depth.saturating_sub(1);
                i += "</Element>".len();
                if depth == 0 {
                    return Some(i);
                }
                continue;
            }
        }
        i += 1;
    }
    None
}

/// Parse a `.bacpac` archive into schemas, tables with decoded BCP rows, and view/routine DDLs.
pub(crate) fn parse_bacpac(bytes: &[u8]) -> Result<ExtractedBacpacDatabase, String> {
    let entries = read_zip_archive(bytes)?;
    let map: HashMap<String, Vec<u8>> = entries.into_iter().collect();

    let model_bytes = map
        .get("model.xml")
        .ok_or_else(|| "BACPAC archive is missing model.xml".to_string())?;

    // Verify Origin.xml checksum if present
    if let Some(origin_bytes) = map.get("Origin.xml") {
        let origin_xml = String::from_utf8_lossy(origin_bytes);
        if let Some(pos) = origin_xml.find("Uri=\"/model.xml\">") {
            let start = pos + "Uri=\"/model.xml\">".len();
            if let Some(end_rel) = origin_xml[start..].find("</Checksum>") {
                let expected = origin_xml[start..start + end_rel].trim();
                let actual = sha256_upper_hex(model_bytes);
                if !expected.eq_ignore_ascii_case(&actual) {
                    return Err(format!(
                        "BACPAC model.xml SHA-256 checksum mismatch (expected {}, got {})",
                        expected, actual
                    ));
                }
            }
        }
    }

    let dac_meta = map
        .get("DacMetadata.xml")
        .map(|b| String::from_utf8_lossy(b).to_string())
        .unwrap_or_default();
    let database_name = extract_xml_tag_text(&dac_meta, "Name")
        .map(xml_unescape)
        .unwrap_or_else(|| "RestoredDb".to_string());

    let model_xml = String::from_utf8_lossy(model_bytes);

    // 1. Parse SqlSchema elements
    let mut schemas = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel) = model_xml[search_from..].find("<Element Type=\"SqlSchema\"") {
        let start = search_from + rel;
        let tag_end = match model_xml[start..].find('>') {
            Some(e) => start + e + 1,
            None => break,
        };
        if let Some(name_attr) = extract_xml_attr(&model_xml[start..tag_end], "Name") {
            let parts = parse_bracketed_parts(name_attr);
            if let Some(s) = parts.first() {
                if !is_builtin_schema(s) {
                    schemas.push(s.clone());
                }
            }
        }
        search_from = tag_end;
    }

    // 2. Parse SqlPrimaryKeyConstraint elements: map (schema, table) -> set of PK column names
    let mut pk_map: HashMap<(String, String), HashSet<String>> = HashMap::new();
    search_from = 0;
    while let Some(rel) = model_xml[search_from..].find("<Element Type=\"SqlPrimaryKeyConstraint\"") {
        let start = search_from + rel;
        let end = match find_matching_element_end(&model_xml, start) {
            Some(e) => e,
            None => break,
        };
        let block = &model_xml[start..end];
        let mut col_pos = 0;
        while let Some(r) = block[col_pos..].find("<References Name=\"") {
            let r_start = col_pos + r;
            let r_end = match block[r_start..].find("/>") {
                Some(e) => r_start + e + 2,
                None => break,
            };
            if let Some(n) = extract_xml_attr(&block[r_start..r_end], "Name") {
                let parts = parse_bracketed_parts(n);
                if parts.len() == 3 {
                    pk_map
                        .entry((parts[0].to_ascii_lowercase(), parts[1].to_ascii_lowercase()))
                        .or_default()
                        .insert(parts[2].to_ascii_lowercase());
                }
            }
            col_pos = r_end;
        }
        search_from = end;
    }

    // 3. Parse SqlTable elements & their SqlSimpleColumn children
    let mut tables = Vec::new();
    search_from = 0;
    while let Some(rel) = model_xml[search_from..].find("<Element Type=\"SqlTable\"") {
        let start = search_from + rel;
        let end = match find_matching_element_end(&model_xml, start) {
            Some(e) => e,
            None => break,
        };
        let block = &model_xml[start..end];
        let header_end = block.find('>').unwrap_or(block.len());
        let tbl_parts = extract_xml_attr(&block[..header_end], "Name")
            .map(parse_bracketed_parts)
            .unwrap_or_default();
        if tbl_parts.len() == 2 {
            let schema_name = tbl_parts[0].clone();
            let table_name = tbl_parts[1].clone();
            let pk_cols = pk_map
                .get(&(schema_name.to_ascii_lowercase(), table_name.to_ascii_lowercase()))
                .cloned()
                .unwrap_or_default();

            let mut columns = Vec::new();
            let mut cpos = 0usize;
            while let Some(cr) = block[cpos..].find("<Element Type=\"SqlSimpleColumn\"") {
                let cstart = cpos + cr;
                let cend = match find_matching_element_end(block, cstart) {
                    Some(e) => e,
                    None => break,
                };
                let cblock = &block[cstart..cend];
                let cheader_end = cblock.find('>').unwrap_or(cblock.len());
                let cparts = extract_xml_attr(&cblock[..cheader_end], "Name")
                    .map(parse_bracketed_parts)
                    .unwrap_or_default();
                if let Some(col_name) = cparts.last() {
                    let nullable = !cblock.contains("Name=\"IsNullable\" Value=\"False\"");
                    let is_identity = cblock.contains("Name=\"IsIdentity\" Value=\"True\"");
                    let seed = cblock
                        .find("Name=\"IdentitySeed\" Value=\"")
                        .and_then(|p| {
                            let s = p + "Name=\"IdentitySeed\" Value=\"".len();
                            let e = cblock[s..].find('"')?;
                            cblock[s..s + e].parse::<i64>().ok()
                        })
                        .unwrap_or(1);
                    let inc = cblock
                        .find("Name=\"IdentityIncrement\" Value=\"")
                        .and_then(|p| {
                            let s = p + "Name=\"IdentityIncrement\" Value=\"".len();
                            let e = cblock[s..].find('"')?;
                            cblock[s..s + e].parse::<i64>().ok()
                        })
                        .unwrap_or(1);
                    let is_max = cblock.contains("Name=\"IsMax\" Value=\"True\"");
                    let length = cblock.find("Name=\"Length\" Value=\"").and_then(|p| {
                        let s = p + "Name=\"Length\" Value=\"".len();
                        let e = cblock[s..].find('"')?;
                        cblock[s..s + e].parse::<u16>().ok()
                    });
                    let precision = cblock.find("Name=\"Precision\" Value=\"").and_then(|p| {
                        let s = p + "Name=\"Precision\" Value=\"".len();
                        let e = cblock[s..].find('"')?;
                        cblock[s..s + e].parse::<u8>().ok()
                    });
                    let scale = cblock.find("Name=\"Scale\" Value=\"").and_then(|p| {
                        let s = p + "Name=\"Scale\" Value=\"".len();
                        let e = cblock[s..].find('"')?;
                        cblock[s..s + e].parse::<u8>().ok()
                    });
                    let type_name = cblock
                        .find("ExternalSource=\"BuiltIns\" Name=\"")
                        .and_then(|p| {
                            let s = p + "ExternalSource=\"BuiltIns\" Name=\"".len();
                            let e = cblock[s..].find('"')?;
                            parse_bracketed_parts(&cblock[s..s + e]).into_iter().next()
                        })
                        .unwrap_or_else(|| "nvarchar".to_string());

                    let data_type = parse_dac_type(&type_name, length, precision, scale, is_max);
                    let is_pk = pk_cols.contains(&col_name.to_ascii_lowercase());
                    columns.push(ColumnDef {
                        id: (columns.len() + 1) as u32,
                        name: col_name.clone(),
                        data_type,
                        nullable: nullable && !is_pk,
                        primary_key: is_pk,
                        unique: false,
                        identity: if is_identity {
                            Some(IdentityDef::new(seed, inc))
                        } else {
                            None
                        },
                        default: None,
                        default_constraint_name: None,
                        check: None,
                        check_constraint_name: None,
                        computed_expr: None,
                        collation: None,
                        is_clustered: is_pk,
                        ansi_padding_on: true,
                        is_rowversion: matches!(
                            type_name.to_ascii_lowercase().as_str(),
                            "timestamp" | "rowversion"
                        ),
                    });
                }
                cpos = cend;
            }

            // Collect and decode all BCP chunks for Data/<schema>.<table>/*.BCP
            let bcp_prefix = format!("Data/{}.{}/", schema_name, table_name).to_ascii_lowercase();
            let mut bcp_keys: Vec<&String> = map
                .keys()
                .filter(|k| {
                    let kl = k.to_ascii_lowercase();
                    kl.starts_with(&bcp_prefix) && kl.ends_with(".bcp")
                })
                .collect();
            bcp_keys.sort();

            let col_types: Vec<DataType> = columns.iter().map(|c| c.data_type.clone()).collect();
            let mut rows = Vec::new();
            for key in bcp_keys {
                if let Some(bcp_bytes) = map.get(key) {
                    rows.extend(decode_bcp_table(&col_types, bcp_bytes)?);
                }
            }

            tables.push(ExtractedBacpacTable {
                schema_name,
                table_name,
                columns,
                rows,
            });
        }
        search_from = end;
    }

    // 4. Parse views and routines CDATA scripts
    let mut module_ddls = Vec::new();
    for marker in ["<Property Name=\"QueryScript\"><![CDATA[", "<Property Name=\"BodyScript\"><![CDATA["] {
        let mut pos = 0usize;
        while let Some(rel) = model_xml[pos..].find(marker) {
            let start = pos + rel + marker.len();
            if let Some(end_rel) = model_xml[start..].find("]]></Property>") {
                let raw = &model_xml[start..start + end_rel];
                let script = raw.replace("]]]]><![CDATA[>", "]]>").trim().to_string();
                if !script.is_empty() {
                    module_ddls.push(script);
                }
                pos = start + end_rel + "]]></Property>".len();
            } else {
                break;
            }
        }
    }

    Ok(ExtractedBacpacDatabase {
        database_name,
        schemas,
        tables,
        module_ddls,
    })
}

/// Convert a parsed [`ExtractedBacpacDatabase`] into a [`DatabaseCatalogSnapshot`],
/// table rows map, and list of view/routine DDL scripts ready for `tsql-lite` restore.
pub(crate) fn bacpac_to_snapshot_and_rows(
    extracted: ExtractedBacpacDatabase,
) -> (DatabaseCatalogSnapshot, HashMap<u32, Vec<StoredRow>>, Vec<String>) {
    let mut schemas = vec!["dbo".to_string()];
    let mut seen: HashSet<String> = HashSet::from(["dbo".to_string()]);
    for s in extracted.schemas {
        if seen.insert(s.to_ascii_lowercase()) {
            schemas.push(s);
        }
    }

    let mut tables = Vec::with_capacity(extracted.tables.len());
    let mut table_rows: HashMap<u32, Vec<StoredRow>> = HashMap::new();
    for (idx, tbl) in extracted.tables.into_iter().enumerate() {
        let tid = (idx + 1) as u32;
        if seen.insert(tbl.schema_name.to_ascii_lowercase()) {
            schemas.push(tbl.schema_name.clone());
        }
        let mut columns = tbl.columns;
        // Advance identity current past extreme inserted value so subsequent INSERTs don't collide.
        for (c_idx, col) in columns.iter_mut().enumerate() {
            if let Some(ref mut ident) = col.identity {
                let mut extreme: Option<i64> = None;
                for r in &tbl.rows {
                    let v = match r.get(c_idx) {
                        Some(Value::Int(n)) => Some(*n as i64),
                        Some(Value::BigInt(n)) => Some(*n),
                        Some(Value::SmallInt(n)) => Some(*n as i64),
                        Some(Value::TinyInt(n)) => Some(*n as i64),
                        _ => None,
                    };
                    if let Some(n) = v {
                        extreme = Some(match extreme {
                            None => n,
                            Some(cur) if ident.increment >= 0 => cur.max(n),
                            Some(cur) => cur.min(n),
                        });
                    }
                }
                if let Some(m) = extreme {
                    ident.current = m.saturating_add(ident.increment);
                }
            }
        }
        let stored: Vec<StoredRow> = tbl
            .rows
            .into_iter()
            .map(|values| StoredRow {
                values,
                deleted: false,
            })
            .collect();
        table_rows.insert(tid, stored);
        tables.push(TableDef {
            id: tid,
            schema_id: 1,
            schema_name: tbl.schema_name,
            name: tbl.table_name,
            columns,
            check_constraints: vec![],
            foreign_keys: vec![],
            unique_constraints: vec![],
        });
    }

    let snapshot = DatabaseCatalogSnapshot {
        source_database: extracted.database_name,
        source_is_user_db: true,
        compatibility_level: 160,
        recovery_model: "SIMPLE".to_string(),
        read_committed_snapshot: false,
        allow_snapshot_isolation: false,
        schemas,
        tables,
        indexes: vec![],
        views: vec![],
        routines: vec![],
        triggers: vec![],
        sequences: vec![],
        synonyms: vec![],
    };

    (snapshot, table_rows, extracted.module_ddls)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_col(id: u32, name: &str, data_type: DataType, nullable: bool) -> ColumnDef {
        ColumnDef {
            id,
            name: name.to_string(),
            data_type,
            nullable,
            primary_key: false,
            unique: false,
            identity: None,
            default: None,
            default_constraint_name: None,
            check: None,
            check_constraint_name: None,
            computed_expr: None,
            collation: None,
            is_clustered: false,
            ansi_padding_on: true,
            is_rowversion: false,
        }
    }

    #[test]
    fn zip_roundtrip_store_and_deflate_with_crc_verification() {
        let big = "hello world repeated ".repeat(200);
        let entries: Vec<(&str, &[u8])> = vec![
            ("tiny.txt", b"hi"),
            ("compressible.xml", big.as_bytes()),
            ("Data/dbo.Users/TableData-000-00000.BCP", &[0, 1, 2, 3, 255]),
        ];
        let zip = write_zip_archive(&entries).expect("write zip");
        assert!(is_bacpac_archive(&zip));

        let decoded = read_zip_archive(&zip).expect("read zip");
        assert_eq!(decoded.len(), 3);
        assert_eq!(decoded[0], ("tiny.txt".to_string(), b"hi".to_vec()));
        assert_eq!(decoded[1], ("compressible.xml".to_string(), big.into_bytes()));
        assert_eq!(
            decoded[2],
            (
                "Data/dbo.Users/TableData-000-00000.BCP".to_string(),
                vec![0, 1, 2, 3, 255]
            )
        );
    }

    #[test]
    fn bcp_roundtrip_covers_scalars_nulls_and_max_lobs() {
        let types = vec![
            DataType::Int,
            DataType::BigInt,
            DataType::Bit,
            DataType::Decimal { precision: 18, scale: 4 },
            DataType::Money,
            DataType::NVarChar { max_len: 50 },
            DataType::NVarChar { max_len: u16::MAX },
            DataType::VarBinary { max_len: u16::MAX },
            DataType::Date,
            DataType::DateTime2,
            DataType::UniqueIdentifier,
        ];

        let d = NaiveDate::from_ymd_opt(2025, 3, 14).unwrap();
        let t = NaiveTime::from_hms_micro_opt(9, 26, 53, 500_000).unwrap();
        let u = Uuid::parse_str("12345678-1234-5678-1234-567812345678").unwrap();
        let long_text = "LOB-payload-".repeat(1200);
        let long_bin: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();

        let row1 = vec![
            Value::Int(42),
            Value::BigInt(-9_000_000_000),
            Value::Bit(true),
            Value::Decimal(-1234567, 4),
            Value::Money(999500),
            Value::NVarChar("Alice".into()),
            Value::NVarChar(long_text.clone()),
            Value::VarBinary(long_bin.clone()),
            Value::Date(d),
            Value::DateTime2(NaiveDateTime::new(d, t)),
            Value::UniqueIdentifier(u),
        ];
        let row2 = vec![Value::Null; types.len()];

        let mut buf = Vec::new();
        for (v, ty) in row1.iter().zip(&types) {
            encode_bcp_value(&mut buf, v, ty);
        }
        for (v, ty) in row2.iter().zip(&types) {
            encode_bcp_value(&mut buf, v, ty);
        }

        let decoded = decode_bcp_table(&types, &buf).expect("decode bcp");
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0], row1);
        assert_eq!(decoded[1], row2);
    }

    #[test]
    fn bacpac_export_inspect_and_parse_roundtrip() {
        let mut id_col = test_col(1, "Id", DataType::Int, false);
        id_col.primary_key = true;
        id_col.identity = Some(IdentityDef::new(10, 5));
        let title_col = test_col(2, "Title", DataType::NVarChar { max_len: 100 }, false);
        let body_col = test_col(3, "Body", DataType::NVarChar { max_len: u16::MAX }, true);

        let table = TableDef {
            id: 1,
            schema_id: 2,
            schema_name: "app".to_string(),
            name: "Articles".to_string(),
            columns: vec![id_col, title_col, body_col],
            check_constraints: vec![],
            foreign_keys: vec![],
            unique_constraints: vec![],
        };

        let snapshot = DatabaseCatalogSnapshot {
            source_database: "BlogDb".to_string(),
            source_is_user_db: true,
            compatibility_level: 160,
            recovery_model: "SIMPLE".to_string(),
            read_committed_snapshot: false,
            allow_snapshot_isolation: false,
            schemas: vec!["dbo".to_string(), "app".to_string()],
            tables: vec![table],
            indexes: vec![],
            views: vec![],
            routines: vec![],
            triggers: vec![],
            sequences: vec![],
            synonyms: vec![],
        };

        let mut table_rows = HashMap::new();
        table_rows.insert(
            1,
            vec![
                StoredRow {
                    deleted: false,
                    values: vec![
                        Value::Int(10),
                        Value::NVarChar("Hello".into()),
                        Value::NVarChar("X".repeat(9000)),
                    ],
                },
                StoredRow {
                    deleted: false,
                    values: vec![Value::Int(15), Value::NVarChar("Empty".into()), Value::Null],
                },
            ],
        );

        let archive = export_bacpac(&snapshot, &table_rows, "2026-01-01T00:00:00Z").expect("export");
        let meta = inspect_bacpac(&archive).expect("inspect");
        assert_eq!(meta.database_name, "BlogDb");
        assert!(meta.model_sha256_valid);
        assert_eq!(meta.table_count, 1);
        assert_eq!(meta.total_rows, 2);

        let parsed = parse_bacpac(&archive).expect("parse");
        assert_eq!(parsed.database_name, "BlogDb");
        assert_eq!(parsed.schemas, vec!["app".to_string()]);
        assert_eq!(parsed.tables.len(), 1);
        let t = &parsed.tables[0];
        assert_eq!(t.schema_name, "app");
        assert_eq!(t.table_name, "Articles");
        assert_eq!(t.columns.len(), 3);
        assert!(t.columns[0].primary_key);
        assert_eq!(t.columns[0].identity.as_ref().map(|i| (i.seed, i.increment)), Some((10, 5)));
        assert_eq!(t.rows.len(), 2);
        assert_eq!(t.rows[0][0], Value::Int(10));
        assert_eq!(t.rows[0][2], Value::NVarChar("X".repeat(9000)));
        assert_eq!(t.rows[1][2], Value::Null);
    }

    #[test]
    fn dac_bracket_ident_escapes_and_roundtrips_special_identifiers() {
        let formatted = format!(
            "{}.{}.{}",
            dac_bracket_ident("edge"),
            dac_bracket_ident("Weird&<Tbl>"),
            dac_bracket_ident("A]B")
        );
        assert_eq!(formatted, "[edge].[Weird&amp;&lt;Tbl&gt;].[A]]B]");
        assert_eq!(
            parse_bracketed_parts(&formatted),
            vec!["edge", "Weird&<Tbl>", "A]B"]
        );
    }

    #[test]
    fn decode_bcp_decimal_out_of_range_magnitude_returns_err() {
        let mut buf = vec![19, 38, 0, 0]; // len=19, precision=38, scale=0, sign=negative
        buf.extend_from_slice(&(i128::MIN as u128).to_le_bytes()); // 2^127, overflows i128
        let mut pos = 0;
        let res = decode_bcp_value(&buf, &mut pos, &DataType::Decimal { precision: 38, scale: 0 });
        assert!(res.is_err(), "out-of-range decimal magnitude should error, not panic");
    }

    #[test]
    fn bcp_datetime_rounding_and_real_4byte_decode_and_tombstones() {
        // 1. DATETIME .003 and .007 ticks roundtrip accurately
        let d = NaiveDate::from_ymd_opt(2026, 4, 16).unwrap();
        for ms in [0u32, 3, 7, 10, 997] {
            let dt = NaiveDateTime::new(d, NaiveTime::from_hms_milli_opt(23, 59, 59, ms).unwrap());
            let mut buf = Vec::new();
            encode_bcp_value(&mut buf, &Value::DateTime(dt), &DataType::DateTime);
            let mut pos = 0;
            let got = decode_bcp_value(&buf, &mut pos, &DataType::DateTime).expect("decode datetime");
            assert_eq!(got, Value::DateTime(dt), "ms={ms} should roundtrip exactly");
        }

        // 2. 4-byte REAL BCP value decodes into DataType::Float
        let mut rbuf = vec![4u8];
        rbuf.extend_from_slice(&(-12.5f32).to_le_bytes());
        let mut rpos = 0;
        let rval = decode_bcp_value(&rbuf, &mut rpos, &DataType::Float).expect("decode 4-byte real");
        assert_eq!(rval, Value::Float((-12.5f64).to_bits()));

        // 3. Deleted tombstones excluded from Origin.xml row count and empty BCP files skipped
        let table = TableDef {
            id: 1,
            schema_id: 1,
            schema_name: "dbo".to_string(),
            name: "T".to_string(),
            columns: vec![test_col(1, "Id", DataType::Int, false)],
            check_constraints: vec![],
            foreign_keys: vec![],
            unique_constraints: vec![],
        };
        let snapshot = DatabaseCatalogSnapshot {
            source_database: "TombDb".to_string(),
            source_is_user_db: true,
            compatibility_level: 160,
            recovery_model: "SIMPLE".to_string(),
            read_committed_snapshot: false,
            allow_snapshot_isolation: false,
            schemas: vec!["dbo".to_string()],
            tables: vec![table],
            indexes: vec![],
            views: vec![],
            routines: vec![],
            triggers: vec![],
            sequences: vec![],
            synonyms: vec![],
        };
        let mut rows = HashMap::new();
        rows.insert(
            1,
            vec![
                StoredRow { deleted: true, values: vec![Value::Int(1)] },
                StoredRow { deleted: true, values: vec![Value::Int(2)] },
            ],
        );
        let archive = export_bacpac(&snapshot, &rows, "2026-01-01T00:00:00Z").expect("export");
        let meta = inspect_bacpac(&archive).expect("inspect");
        assert_eq!(meta.total_rows, 0);
        let entries = read_zip_archive(&archive).expect("read zip");
        assert!(
            !entries.iter().any(|(k, _)| k.ends_with(".BCP")),
            "all-deleted table should not emit an empty BCP file"
        );
    }

    #[test]
    fn bcp_roundtrip_covers_sql_variant_binary_datetimeoffset_vector_and_cp1252() {
        // 1. DATETIMEOFFSET uses 10-byte native SQL Server binary BCP format (1B len=10 + 5B UTC ticks + 3B UTC days + 2B offset_mins)
        let dto_val = Value::DateTimeOffset("2026-04-16 14:35:22.1234567 +02:00".to_string());
        let mut dto_buf = Vec::new();
        encode_bcp_value(&mut dto_buf, &dto_val, &DataType::DateTimeOffset);
        assert_eq!(dto_buf.len(), 11, "1-byte len + 10-byte binary DATETIMEOFFSET payload");
        assert_eq!(dto_buf[0], 10);
        assert_eq!(i16::from_le_bytes([dto_buf[9], dto_buf[10]]), 120);
        let mut pos = 0;
        assert_eq!(
            decode_bcp_value(&dto_buf, &mut pos, &DataType::DateTimeOffset).unwrap(),
            dto_val
        );

        let dto_neg = Value::DateTimeOffset("1999-12-31 23:59:59.999 -05:00".to_string());
        let mut dto_neg_buf = Vec::new();
        encode_bcp_value(&mut dto_neg_buf, &dto_neg, &DataType::DateTimeOffset);
        pos = 0;
        assert_eq!(
            decode_bcp_value(&dto_neg_buf, &mut pos, &DataType::DateTimeOffset).unwrap(),
            dto_neg
        );

        // 2. SQL_VARIANT preserves base types through BCP
        for inner in [
            Value::Int(77),
            Value::Decimal(-9_925, 2),
            Value::NVarChar("héllo 🚀".to_string()),
            Value::VarBinary(vec![0xDE, 0xAD]),
            Value::DateTimeOffset("2026-04-16 10:00:00 -04:00".to_string()),
        ] {
            let v = Value::SqlVariant(Box::new(inner));
            let mut vbuf = Vec::new();
            encode_bcp_value(&mut vbuf, &v, &DataType::SqlVariant);
            let mut vpos = 0;
            assert_eq!(
                decode_bcp_value(&vbuf, &mut vpos, &DataType::SqlVariant).unwrap(),
                v
            );
        }

        // 3. VECTOR(3) uses PLP is_max framing and roundtrips cleanly
        let vec_val = Value::Vector(vec![
            1.5f32.to_bits(),
            (-2.25f32).to_bits(),
            0.0f32.to_bits(),
        ]);
        let mut vec_buf = Vec::new();
        encode_bcp_value(&mut vec_buf, &vec_val, &DataType::Vector { dimensions: 3 });
        let mut vec_pos = 0;
        assert_eq!(
            decode_bcp_value(&vec_buf, &mut vec_pos, &DataType::Vector { dimensions: 3 }).unwrap(),
            vec_val
        );

        // 4. CP1252 CHAR/VARCHAR preserves € and accented characters
        let cp_val = Value::VarChar("café €100 — naïve".to_string());
        let mut cp_buf = Vec::new();
        encode_bcp_value(&mut cp_buf, &cp_val, &DataType::VarChar { max_len: 50 });
        let mut cp_pos = 0;
        assert_eq!(
            decode_bcp_value(&cp_buf, &mut cp_pos, &DataType::VarChar { max_len: 50 }).unwrap(),
            cp_val
        );
    }

    #[test]
    fn bacpac_roundtrip_preserves_rowversion_column_flag() {
        let mut id_col = test_col(1, "Id", DataType::Int, false);
        id_col.primary_key = true;
        let mut rv_col = test_col(2, "Rv", DataType::Binary { len: 8 }, false);
        rv_col.is_rowversion = true;

        let table = TableDef {
            id: 1,
            schema_id: 1,
            schema_name: "dbo".to_string(),
            name: "Items".to_string(),
            columns: vec![id_col, rv_col],
            check_constraints: vec![],
            foreign_keys: vec![],
            unique_constraints: vec![],
        };
        let snapshot = DatabaseCatalogSnapshot {
            source_database: "RvDb".to_string(),
            source_is_user_db: true,
            compatibility_level: 160,
            recovery_model: "SIMPLE".to_string(),
            read_committed_snapshot: false,
            allow_snapshot_isolation: false,
            schemas: vec!["dbo".to_string()],
            tables: vec![table],
            indexes: vec![],
            views: vec![],
            routines: vec![],
            triggers: vec![],
            sequences: vec![],
            synonyms: vec![],
        };
        let mut rows = HashMap::new();
        rows.insert(
            1,
            vec![StoredRow {
                deleted: false,
                values: vec![
                    Value::Int(1),
                    Value::Binary(vec![0, 0, 0, 0, 0, 0, 0x07, 0xD1]),
                ],
            }],
        );

        let archive = export_bacpac(&snapshot, &rows, "2026-01-01T00:00:00Z").expect("export");
        let parsed = parse_bacpac(&archive).expect("parse");
        assert!(
            parsed.tables[0].columns[1].is_rowversion,
            "ROWVERSION column exported to .bacpac must preserve is_rowversion=true on re-import"
        );
    }
}

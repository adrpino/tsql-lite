use super::ScriptExecutor;
use crate::ast::{
    BackupDatabaseStmt, DbccShrinkFileStmt, RestoreDatabaseStmt, RestoreInspectStmt,
};
#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
use crate::ast::{DbNameTarget, RestoreInspectKind};
#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
use crate::catalog::{DatabaseCatalogSnapshot, DatabaseFileDef};
use crate::error::DbError;
use crate::executor::context::ExecutionContext;
use crate::executor::database_catalog::{current_database_id_in, current_database_name};
#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
use crate::executor::database_catalog::database_id_for_name_in;
use crate::executor::evaluator::eval_expr;
use crate::executor::result::QueryResult;
#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
use crate::storage::StoredRow;
use crate::types::{DataType, Value};

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
use flate2::{read::ZlibDecoder, write::ZlibEncoder, Compression};
#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
use serde::{Deserialize, Serialize};
#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
use sha2::{Digest, Sha256};
#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
use std::collections::HashMap;
#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
use std::io::{Read, Write};

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
const MAGIC_HEADER: &[u8; 8] = b"TSQLBAK\x01";
#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
const MAGIC_FOOTER: &[u8; 8] = b"TSQLEND\x01";

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupFileHeader {
    backup_name: Option<String>,
    backup_description: Option<String>,
    /// 1 = Database (FULL), 5 = Database Differential
    backup_type: u8,
    compressed: bool,
    has_backup_checksums: bool,
    is_copy_only: bool,
    database_name: String,
    server_name: String,
    machine_name: String,
    user_name: String,
    collation: String,
    recovery_model: String,
    compatibility_level: u8,
    backup_start_date: chrono::NaiveDateTime,
    backup_finish_date: chrono::NaiveDateTime,
    first_lsn: u64,
    last_lsn: u64,
    checkpoint_lsn: u64,
    database_backup_lsn: u64,
    backup_size: i64,
    compressed_backup_size: i64,
    backup_set_guid: String,
    family_guid: String,
    binding_id: String,
    recovery_fork_id: String,
    files: Vec<DatabaseFileDef>,
}

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupPayload {
    catalog: DatabaseCatalogSnapshot,
    table_rows: HashMap<u32, Vec<StoredRow>>,
}

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
enum ParsedBackup {
    Complete {
        header: Box<BackupFileHeader>,
        payload_bytes: Vec<u8>,
    },
    Mtf(super::mtf::MtfParseResult),
    Bacpac {
        meta: super::bacpac::BacpacMetadata,
        raw_bytes: Vec<u8>,
    },
    Incomplete,
}

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
fn msg_3013(cmd: &str, detail: &str) -> DbError {
    DbError::Custom {
        class: 16,
        number: 3013,
        message: format!("{} {} is terminating abnormally.", detail, cmd),
    }
}

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
fn resolve_db_target(
    exec: &ScriptExecutor<'_>,
    target: &DbNameTarget,
    ctx: &mut ExecutionContext<'_>,
) -> Result<String, DbError> {
    match target {
        DbNameTarget::Literal(s) => Ok(s.clone()),
        DbNameTarget::Variable(var) => {
            let val = eval_expr(
                &crate::ast::Expr::Identifier(var.clone()),
                &[],
                ctx,
                exec.catalog,
                exec.storage,
                exec.clock,
            )?;
            if val.is_null() {
                return Err(DbError::Execution("Database name cannot be NULL.".into()));
            }
            Ok(val.to_string_value())
        }
    }
}

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
fn eval_string_expr(
    exec: &ScriptExecutor<'_>,
    expr: &crate::ast::Expr,
    ctx: &mut ExecutionContext<'_>,
    label: &str,
) -> Result<String, DbError> {
    let val = eval_expr(expr, &[], ctx, exec.catalog, exec.storage, exec.clock)?;
    if val.is_null() {
        return Err(DbError::Execution(format!("{} cannot be NULL.", label)));
    }
    Ok(val.to_string_value())
}

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
#[allow(dead_code)]
fn write_backup_file(
    path: &str,
    mut header: BackupFileHeader,
    payload: &BackupPayload,
) -> Result<(), DbError> {
    let raw_json = serde_json::to_vec(payload)
        .map_err(|e| DbError::Execution(format!("Failed to serialize backup payload: {}", e)))?;
    let uncompressed_len = raw_json.len() as i64;
    let payload_bytes = if header.compressed {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&raw_json)
            .map_err(|e| DbError::Execution(format!("Failed to compress backup payload: {}", e)))?;
        enc.finish()
            .map_err(|e| DbError::Execution(format!("Failed to finish backup compression: {}", e)))?
    } else {
        raw_json
    };

    header.backup_size = uncompressed_len.max(1);
    header.compressed_backup_size = payload_bytes.len() as i64;

    let header_json = serde_json::to_vec(&header)
        .map_err(|e| DbError::Execution(format!("Failed to serialize backup header: {}", e)))?;

    let mut body = Vec::with_capacity(
        MAGIC_HEADER.len() + 4 + header_json.len() + 8 + payload_bytes.len() + 32 + MAGIC_FOOTER.len(),
    );
    body.extend_from_slice(MAGIC_HEADER);
    body.extend_from_slice(&(header_json.len() as u32).to_le_bytes());
    body.extend_from_slice(&header_json);
    body.extend_from_slice(&(payload_bytes.len() as u64).to_le_bytes());
    body.extend_from_slice(&payload_bytes);

    let mut hasher = Sha256::new();
    hasher.update(&body);
    let digest = hasher.finalize();

    body.extend_from_slice(&digest);
    body.extend_from_slice(MAGIC_FOOTER);

    if let Some(parent) = std::path::Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    std::fs::write(path, &body).map_err(|e| {
        msg_3013(
            "BACKUP DATABASE",
            &format!("Cannot open backup device '{}'. Operating system error: {}.", path, e),
        )
    })
}

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
fn read_and_validate_backup(path: &str, cmd: &str) -> Result<ParsedBackup, DbError> {
    let bytes = std::fs::read(path).map_err(|e| {
        msg_3013(
            cmd,
            &format!("Cannot open backup device '{}'. Operating system error: {}.", path, e),
        )
    })?;

    if bytes.len() >= 4 && &bytes[..4] == super::mtf::MTF_TAPE_MAGIC
        || super::mtf_compress::is_mssql_compressed_bak(&bytes)
    {
        let mtf = super::mtf::parse_mtf_backup(&bytes);
        return Ok(ParsedBackup::Mtf(mtf));
    }

    if super::bacpac::is_bacpac_archive(&bytes) {
        let meta = super::bacpac::inspect_bacpac(&bytes)
            .map_err(|e| msg_3013(cmd, &format!("Invalid BACPAC archive '{}': {}", path, e)))?;
        return Ok(ParsedBackup::Bacpac {
            meta,
            raw_bytes: bytes,
        });
    }

    if bytes.len() < MAGIC_HEADER.len() + 4 {
        return Err(msg_3013(
            cmd,
            &format!("The media family on device '{}' is incorrectly formed.", path),
        ));
    }
    if &bytes[..MAGIC_HEADER.len()] != MAGIC_HEADER {
        return Err(msg_3013(
            cmd,
            &format!("The media family on device '{}' is incorrectly formed.", path),
        ));
    }

    let header_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    let header_start: usize = 12;
    let header_end = header_start.saturating_add(header_len);
    if bytes.len() < header_end {
        return Ok(ParsedBackup::Incomplete);
    }

    let header: BackupFileHeader = match serde_json::from_slice(&bytes[header_start..header_end]) {
        Ok(h) => h,
        Err(_) => return Ok(ParsedBackup::Incomplete),
    };

    let payload_len_end = header_end.saturating_add(8);
    if bytes.len() < payload_len_end {
        return Ok(ParsedBackup::Incomplete);
    }
    let payload_len = u64::from_le_bytes([
        bytes[header_end],
        bytes[header_end + 1],
        bytes[header_end + 2],
        bytes[header_end + 3],
        bytes[header_end + 4],
        bytes[header_end + 5],
        bytes[header_end + 6],
        bytes[header_end + 7],
    ]) as usize;

    let payload_start = payload_len_end;
    let payload_end = payload_start.saturating_add(payload_len);
    let digest_end = payload_end.saturating_add(32);
    let total_expected = digest_end.saturating_add(MAGIC_FOOTER.len());

    if bytes.len() != total_expected {
        return Ok(ParsedBackup::Incomplete);
    }
    if &bytes[digest_end..total_expected] != MAGIC_FOOTER {
        return Ok(ParsedBackup::Incomplete);
    }

    let mut hasher = Sha256::new();
    hasher.update(&bytes[..payload_end]);
    let computed = hasher.finalize();
    if computed.as_slice() != &bytes[payload_end..digest_end] {
        return Ok(ParsedBackup::Incomplete);
    }

    Ok(ParsedBackup::Complete {
        header: Box::new(header),
        payload_bytes: bytes[payload_start..payload_end].to_vec(),
    })
}

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
fn decode_payload(
    header: &BackupFileHeader,
    payload_bytes: &[u8],
    cmd: &str,
) -> Result<BackupPayload, DbError> {
    let raw = if header.compressed {
        let mut dec = ZlibDecoder::new(payload_bytes);
        let mut out = Vec::new();
        dec.read_to_end(&mut out)
            .map_err(|e| msg_3013(cmd, &format!("Backup stream decompression failed: {}.", e)))?;
        out
    } else {
        payload_bytes.to_vec()
    };

    let mut de = serde_json::Deserializer::from_slice(&raw);
    de.disable_recursion_limit();
    serde::Deserialize::deserialize(&mut de)
        .map_err(|e| msg_3013(cmd, &format!("Backup payload is corrupted: {}.", e)))
}

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
fn headeronly_schema() -> (Vec<String>, Vec<DataType>, Vec<bool>) {
    let cols: Vec<(&str, DataType, bool)> = vec![
        ("BackupName", DataType::NVarChar { max_len: 128 }, true),
        ("BackupDescription", DataType::NVarChar { max_len: 255 }, true),
        ("BackupType", DataType::TinyInt, true),
        ("ExpirationDate", DataType::DateTime, true),
        ("Compressed", DataType::TinyInt, true),
        ("Position", DataType::SmallInt, true),
        ("DeviceType", DataType::TinyInt, true),
        ("UserName", DataType::NVarChar { max_len: 128 }, true),
        ("ServerName", DataType::NVarChar { max_len: 128 }, true),
        ("DatabaseName", DataType::NVarChar { max_len: 128 }, true),
        ("DatabaseVersion", DataType::Int, true),
        ("DatabaseCreationDate", DataType::DateTime, true),
        ("BackupSize", DataType::BigInt, true),
        ("FirstLSN", DataType::Decimal { precision: 25, scale: 0 }, true),
        ("LastLSN", DataType::Decimal { precision: 25, scale: 0 }, true),
        ("CheckpointLSN", DataType::Decimal { precision: 25, scale: 0 }, true),
        ("DatabaseBackupLSN", DataType::Decimal { precision: 25, scale: 0 }, true),
        ("BackupStartDate", DataType::DateTime, true),
        ("BackupFinishDate", DataType::DateTime, true),
        ("SortOrder", DataType::SmallInt, true),
        ("CodePage", DataType::SmallInt, true),
        ("UnicodeLocaleId", DataType::Int, true),
        ("UnicodeComparisonStyle", DataType::Int, true),
        ("CompatibilityLevel", DataType::TinyInt, true),
        ("SoftwareVendorId", DataType::Int, true),
        ("SoftwareVersionMajor", DataType::Int, true),
        ("SoftwareVersionMinor", DataType::Int, true),
        ("SoftwareVersionBuild", DataType::Int, true),
        ("MachineName", DataType::NVarChar { max_len: 128 }, true),
        ("Flags", DataType::Int, true),
        ("BindingID", DataType::UniqueIdentifier, true),
        ("RecoveryForkID", DataType::UniqueIdentifier, true),
        ("Collation", DataType::NVarChar { max_len: 128 }, true),
        ("FamilyGUID", DataType::UniqueIdentifier, true),
        ("HasBulkLoggedData", DataType::Bit, true),
        ("IsSnapshot", DataType::Bit, true),
        ("IsReadOnly", DataType::Bit, true),
        ("IsSingleUser", DataType::Bit, true),
        ("HasBackupChecksums", DataType::Bit, true),
        ("IsDamaged", DataType::Bit, true),
        ("BeginsLogChain", DataType::Bit, true),
        ("HasIncompleteMetaData", DataType::Bit, true),
        ("IsForceOffline", DataType::Bit, true),
        ("IsCopyOnly", DataType::Bit, true),
        ("FirstRecoveryForkID", DataType::UniqueIdentifier, true),
        ("ForkPointLSN", DataType::Decimal { precision: 25, scale: 0 }, true),
        ("RecoveryModel", DataType::NVarChar { max_len: 60 }, true),
        ("DifferentialBaseLSN", DataType::Decimal { precision: 25, scale: 0 }, true),
        ("DifferentialBaseGUID", DataType::UniqueIdentifier, true),
        ("BackupTypeDescription", DataType::NVarChar { max_len: 60 }, true),
        ("BackupSetGUID", DataType::UniqueIdentifier, true),
        ("CompressedBackupSize", DataType::BigInt, true),
        ("Containment", DataType::TinyInt, true),
    ];
    let names = cols.iter().map(|(n, _, _)| (*n).to_string()).collect();
    let types = cols.iter().map(|(_, t, _)| t.clone()).collect();
    let nulls = cols.iter().map(|(_, _, b)| *b).collect();
    (names, types, nulls)
}

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
fn eval_file_number(
    exec: &ScriptExecutor<'_>,
    expr: Option<&crate::ast::Expr>,
    ctx: &mut ExecutionContext<'_>,
    cmd: &str,
) -> Result<Option<usize>, DbError> {
    let Some(e) = expr else {
        return Ok(None);
    };
    let val = eval_expr(e, &[], ctx, exec.catalog, exec.storage, exec.clock)?;
    let n = val.to_integer_i64().ok_or_else(|| {
        msg_3013(cmd, "FILE option must be a positive integer.")
    })?;
    if n < 1 {
        return Err(DbError::Custom {
            class: 16,
            number: 3250,
            message: format!(
                "The value '{}' is not within range for the FILE parameter.",
                n
            ),
        });
    }
    Ok(Some(n as usize))
}

/// Pure function: resolve 1-based `FILE = N` backup-set index into `sets`.
/// Matches explicit `set.position == target` first, falling back to `target - 1`.
#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
fn select_mtf_set_index(
    sets: &[super::mtf::MtfBackupSet],
    file_number: Option<usize>,
) -> Result<usize, DbError> {
    let target = file_number.unwrap_or(1);
    if target == 0 || sets.is_empty() {
        return Err(DbError::Custom {
            class: 16,
            number: 3250,
            message: format!(
                "Cannot find backup set at position {} on the media (media contains {} backup set(s)).",
                target,
                sets.len()
            ),
        });
    }
    if let Some(idx) = sets.iter().position(|s| s.position as usize == target) {
        return Ok(idx);
    }
    if target <= sets.len() {
        Ok(target - 1)
    } else {
        Err(DbError::Custom {
            class: 16,
            number: 3250,
            message: format!(
                "Cannot find backup set at position {} on the media (media contains {} backup set(s)).",
                target,
                sets.len()
            ),
        })
    }
}

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
fn headeronly_result(parsed: ParsedBackup, file_number: Option<usize>) -> Result<QueryResult, DbError> {
    let (columns, column_types, column_nullabilities) = headeronly_schema();
    let rows = match parsed {
        ParsedBackup::Incomplete => {
            let mut r = vec![Value::Null; columns.len()];
            r[0] = Value::NVarChar("*** INCOMPLETE ***".to_string());
            vec![r]
        }
        ParsedBackup::Mtf(mtf) if !mtf.valid => {
            let mut r = vec![Value::Null; columns.len()];
            r[0] = Value::NVarChar("*** INCOMPLETE ***".to_string());
            vec![r]
        }
        ParsedBackup::Mtf(mtf) => {
            let selected_sets: Vec<super::mtf::MtfBackupSet> = if let Some(n) = file_number {
                let idx = select_mtf_set_index(&mtf.sets, Some(n))?;
                vec![mtf.sets[idx].clone()]
            } else {
                mtf.sets
            };
            let mut out = Vec::with_capacity(selected_sets.len());
            for set in selected_sets {
                let mut r = vec![Value::Null; columns.len()];
                let type_desc = match set.backup_type {
                    5 => "Database Differential",
                    _ => "Database",
                };
                r[0] = set
                    .backup_name
                    .map(Value::NVarChar)
                    .unwrap_or(Value::Null);
                r[1] = set
                    .backup_description
                    .map(Value::NVarChar)
                    .unwrap_or(Value::Null);
                r[2] = Value::TinyInt(set.backup_type);
                r[4] = Value::TinyInt(if set.compressed { 1 } else { 0 });
                r[5] = Value::SmallInt(set.position);
                r[6] = Value::TinyInt(2); // Disk
                r[7] = Value::NVarChar(set.user_name);
                r[8] = Value::NVarChar(set.server_name.clone());
                r[9] = Value::NVarChar(set.database_name);
                if let Some(ver) = set.database_version {
                    r[10] = Value::Int(ver);
                }
                r[11] = Value::DateTime(set.backup_start_date);
                r[12] = Value::BigInt(set.backup_size);
                if let Some(lsn) = set.first_lsn {
                    r[13] = Value::Decimal(lsn, 0);
                }
                if let Some(lsn) = set.last_lsn {
                    r[14] = Value::Decimal(lsn, 0);
                }
                if let Some(lsn) = set.checkpoint_lsn {
                    r[15] = Value::Decimal(lsn, 0);
                }
                if let Some(lsn) = set.database_backup_lsn {
                    r[16] = Value::Decimal(lsn, 0);
                    if set.backup_type == 5 && lsn > 0 {
                        r[47] = Value::Decimal(lsn, 0);
                    }
                }
                r[17] = Value::DateTime(set.backup_start_date);
                r[18] = Value::DateTime(set.backup_finish_date);
                r[25] = Value::Int(set.software_major as i32);
                r[26] = Value::Int(set.software_minor as i32);
                r[28] = Value::NVarChar(set.server_name);
                if let Some(flags) = set.flags {
                    r[29] = Value::Int(flags);
                }
                r[38] = Value::Bit(true); // HasBackupChecksums (MDF 32-bit page checksums + MTF header checksums)
                r[49] = Value::NVarChar(type_desc.to_string());
                r[51] = Value::BigInt(set.backup_size);
                out.push(r);
            }
            out
        }
        ParsedBackup::Bacpac { meta, .. } => {
            if let Some(n) = file_number {
                if n != 1 {
                    return Err(DbError::Custom {
                        class: 16,
                        number: 3250,
                        message: format!(
                            "Cannot find backup set at position {} on the media (media contains 1 backup set(s)).",
                            n
                        ),
                    });
                }
            }
            let mut r = vec![Value::Null; columns.len()];
            r[0] = Value::NVarChar(format!("{}-BACPAC", meta.database_name));
            r[1] = Value::NVarChar(format!(
                "{} table(s), {} row(s)",
                meta.table_count, meta.total_rows
            ));
            r[2] = Value::TinyInt(1); // Full
            r[4] = Value::TinyInt(1); // Compressed ZIP
            r[5] = Value::SmallInt(1);
            r[6] = Value::TinyInt(2); // Disk
            r[9] = Value::NVarChar(meta.database_name.clone());
            r[10] = Value::Int(957);
            r[12] = Value::BigInt(meta.compressed_size as i64);
            r[23] = Value::TinyInt(160);
            r[49] = Value::NVarChar("BACPAC".to_string());
            r[51] = Value::BigInt(meta.compressed_size as i64);
            vec![r]
        }
        ParsedBackup::Complete { header, .. } => {
            if let Some(n) = file_number {
                if n != 1 {
                    return Err(DbError::Custom {
                        class: 16,
                        number: 3250,
                        message: format!(
                            "Cannot find backup set at position {} on the media (media contains 1 backup set(s)).",
                            n
                        ),
                    });
                }
            }
            let type_desc = match header.backup_type {
                5 => "Database Differential",
                _ => "Database",
            };
            let diff_base_lsn = if header.backup_type == 5 {
                Value::Decimal(header.database_backup_lsn as i128, 0)
            } else {
                Value::Null
            };
            vec![vec![
                header
                    .backup_name
                    .map(Value::NVarChar)
                    .unwrap_or(Value::Null),
                header
                    .backup_description
                    .map(Value::NVarChar)
                    .unwrap_or(Value::Null),
                Value::TinyInt(header.backup_type),
                Value::Null, // ExpirationDate
                Value::TinyInt(if header.compressed { 1 } else { 0 }),
                Value::SmallInt(1), // Position
                Value::TinyInt(2),  // DeviceType = Disk
                Value::NVarChar(header.user_name),
                Value::NVarChar(header.server_name),
                Value::NVarChar(header.database_name),
                Value::Int(957), // DatabaseVersion (SQL Server 2022)
                Value::DateTime(header.backup_start_date),
                Value::BigInt(header.backup_size),
                Value::Decimal(header.first_lsn as i128, 0),
                Value::Decimal(header.last_lsn as i128, 0),
                Value::Decimal(header.checkpoint_lsn as i128, 0),
                Value::Decimal(header.database_backup_lsn as i128, 0),
                Value::DateTime(header.backup_start_date),
                Value::DateTime(header.backup_finish_date),
                Value::SmallInt(52),   // SortOrder
                Value::SmallInt(0),    // CodePage
                Value::Int(1033),      // UnicodeLocaleId
                Value::Int(196609),    // UnicodeComparisonStyle
                Value::TinyInt(header.compatibility_level),
                Value::Int(4608),      // SoftwareVendorId
                Value::Int(16),        // SoftwareVersionMajor
                Value::Int(0),         // SoftwareVersionMinor
                Value::Int(1000),      // SoftwareVersionBuild
                Value::NVarChar(header.machine_name),
                Value::Int(if header.has_backup_checksums { 512 } else { 0 }),
                Value::UniqueIdentifier(
                    uuid::Uuid::parse_str(&header.binding_id).unwrap_or_else(|_| uuid::Uuid::nil()),
                ),
                Value::UniqueIdentifier(
                    uuid::Uuid::parse_str(&header.recovery_fork_id)
                        .unwrap_or_else(|_| uuid::Uuid::nil()),
                ),
                Value::NVarChar(header.collation),
                Value::UniqueIdentifier(
                    uuid::Uuid::parse_str(&header.family_guid).unwrap_or_else(|_| uuid::Uuid::nil()),
                ),
                Value::Bit(false), // HasBulkLoggedData
                Value::Bit(false), // IsSnapshot
                Value::Bit(false), // IsReadOnly
                Value::Bit(false), // IsSingleUser
                Value::Bit(header.has_backup_checksums),
                Value::Bit(false), // IsDamaged
                Value::Bit(false), // BeginsLogChain
                Value::Bit(false), // HasIncompleteMetaData
                Value::Bit(false), // IsForceOffline
                Value::Bit(header.is_copy_only),
                Value::UniqueIdentifier(
                    uuid::Uuid::parse_str(&header.recovery_fork_id)
                        .unwrap_or_else(|_| uuid::Uuid::nil()),
                ),
                Value::Null, // ForkPointLSN
                Value::NVarChar(header.recovery_model),
                diff_base_lsn,
                Value::Null, // DifferentialBaseGUID
                Value::NVarChar(type_desc.to_string()),
                Value::UniqueIdentifier(
                    uuid::Uuid::parse_str(&header.backup_set_guid)
                        .unwrap_or_else(|_| uuid::Uuid::nil()),
                ),
                Value::BigInt(header.compressed_backup_size),
                Value::TinyInt(0), // Containment
            ]]
        }
    };
    Ok(QueryResult {
        columns,
        column_types,
        column_nullabilities,
        rows,
        return_status: None,
        is_procedure: false,
    })
}

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
fn filelistonly_result_from_files(
    files: &[DatabaseFileDef],
    backup_type: u8,
    database_backup_lsn: u64,
    backup_size: i64,
) -> QueryResult {
    let cols: Vec<(&str, DataType, bool)> = vec![
        ("LogicalName", DataType::NVarChar { max_len: 128 }, false),
        ("PhysicalName", DataType::NVarChar { max_len: 260 }, false),
        ("Type", DataType::Char { len: 1 }, false),
        ("FileGroupName", DataType::NVarChar { max_len: 128 }, true),
        ("Size", DataType::BigInt, false),
        ("MaxSize", DataType::BigInt, false),
        ("FileId", DataType::BigInt, false),
        ("CreateLSN", DataType::Decimal { precision: 25, scale: 0 }, false),
        ("DropLSN", DataType::Decimal { precision: 25, scale: 0 }, true),
        ("UniqueId", DataType::UniqueIdentifier, false),
        ("ReadOnlyLSN", DataType::Decimal { precision: 25, scale: 0 }, true),
        ("ReadWriteLSN", DataType::Decimal { precision: 25, scale: 0 }, true),
        ("BackupSizeInBytes", DataType::BigInt, false),
        ("SourceBlockSize", DataType::Int, false),
        ("FileGroupId", DataType::Int, false),
        ("LogGroupGUID", DataType::UniqueIdentifier, true),
        ("DifferentialBaseLSN", DataType::Decimal { precision: 25, scale: 0 }, true),
        ("DifferentialBaseGUID", DataType::UniqueIdentifier, true),
        ("IsReadOnly", DataType::Bit, false),
        ("IsPresent", DataType::Bit, false),
        ("TDEThumbprint", DataType::VarBinary { max_len: 32 }, true),
        ("SnapshotUrl", DataType::NVarChar { max_len: 360 }, true),
    ];
    let columns = cols.iter().map(|(n, _, _)| (*n).to_string()).collect();
    let column_types = cols.iter().map(|(_, t, _)| t.clone()).collect();
    let column_nullabilities = cols.iter().map(|(_, _, b)| *b).collect();

    let rows = files
        .iter()
        .map(|f| {
            let fg_id = if f.file_type.eq_ignore_ascii_case("D") {
                1
            } else {
                0
            };
            let diff_lsn = if backup_type == 5 {
                Value::Decimal(database_backup_lsn as i128, 0)
            } else {
                Value::Null
            };
            vec![
                Value::NVarChar(f.logical_name.clone()),
                Value::NVarChar(f.physical_name.clone()),
                Value::Char(f.file_type.clone()),
                f.filegroup_name
                    .clone()
                    .map(Value::NVarChar)
                    .unwrap_or(Value::Null),
                Value::BigInt(f.size_bytes),
                Value::BigInt(f.max_size_bytes),
                Value::BigInt(f.file_id as i64),
                Value::Decimal(0, 0),
                Value::Null,
                Value::UniqueIdentifier(uuid::Uuid::new_v4()),
                Value::Null,
                Value::Null,
                Value::BigInt(backup_size),
                Value::Int(512),
                Value::Int(fg_id),
                Value::Null,
                diff_lsn,
                Value::Null,
                Value::Bit(false),
                Value::Bit(true),
                Value::Null,
                Value::Null,
            ]
        })
        .collect();

    QueryResult {
        columns,
        column_types,
        column_nullabilities,
        rows,
        return_status: None,
        is_procedure: false,
    }
}

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
#[derive(Clone, Default)]
struct RestoringBackupState {
    mdf_pages: Option<super::mdf::MdfPageMap>,
    module_ddls: Vec<String>,
}

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
static RESTORING_BACKUP_STATE: std::sync::OnceLock<
    std::sync::Mutex<HashMap<(usize, String), RestoringBackupState>>,
> = std::sync::OnceLock::new();

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
fn restoring_backup_state_store(
) -> &'static std::sync::Mutex<HashMap<(usize, String), RestoringBackupState>> {
    RESTORING_BACKUP_STATE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
fn lsn_i128_to_u64(lsn: Option<i128>, fallback: u64) -> u64 {
    match lsn {
        Some(v) if v >= 0 && v <= u64::MAX as i128 => v as u64,
        Some(v) if v > 0 => (v as u128 & (u64::MAX as u128)) as u64,
        _ => fallback,
    }
}

impl<'a> ScriptExecutor<'a> {
    pub(crate) fn execute_backup_database(
        &mut self,
        stmt: BackupDatabaseStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<QueryResult>, DbError> {
        #[cfg(not(all(feature = "checkpoint", not(target_arch = "wasm32"))))]
        {
            let _ = (stmt, ctx);
            Err(DbError::Execution(
                "BACKUP DATABASE is not supported on this build target.".into(),
            ))
        }

        #[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
        {
            let db_name = resolve_db_target(self, &stmt.database, ctx)?;
            let disk_path = eval_string_expr(self, &stmt.disk_path, ctx, "BACKUP DISK path")?;
            let backup_name = match &stmt.name {
                Some(e) => Some(eval_string_expr(self, e, ctx, "BACKUP NAME")?),
                None => Some(format!("{}-{} Database Backup", db_name, if stmt.differential { "Diff" } else { "Full" })),
            };
            let backup_description = match &stmt.description {
                Some(e) => Some(eval_string_expr(self, e, ctx, "BACKUP DESCRIPTION")?),
                None => None,
            };

            if database_id_for_name_in(self.catalog, &db_name).is_none() {
                return Err(msg_3013(
                    "BACKUP DATABASE",
                    &format!("Database '{}' does not exist.", db_name),
                ));
            }
            let opts = self.catalog.get_database_options(&db_name);
            if opts.state == 1 {
                return Err(msg_3013(
                    "BACKUP DATABASE",
                    &format!("Database '{}' cannot be backed up because it is in RESTORING state.", db_name),
                ));
            }

            let start_dt = self.clock.now_datetime_literal();
            let snapshot = self.catalog.extract_database_snapshot(&db_name)?;
            let mut table_rows: HashMap<u32, Vec<StoredRow>> = HashMap::new();
            for tbl in &snapshot.tables {
                let rows: Vec<StoredRow> = self
                    .storage
                    .scan_rows(tbl.id)?
                    .collect::<Result<Vec<_>, _>>()?;
                table_rows.insert(tbl.id, rows);
            }

            let lower_path = disk_path.to_ascii_lowercase();
            if lower_path.ends_with(".sql") {
                let script = super::tsql_export::export_database_to_tsql(&snapshot, &table_rows);
                if let Some(parent) = std::path::Path::new(&disk_path).parent() {
                    if !parent.as_os_str().is_empty() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                }
                std::fs::write(&disk_path, script.as_bytes()).map_err(|e| {
                    msg_3013(
                        "BACKUP DATABASE",
                        &format!(
                            "Cannot open backup device '{}'. Operating system error: {}.",
                            disk_path, e
                        ),
                    )
                })?;
                ctx.set_last_rowcount(0);
                return Ok(None);
            }
            if lower_path.ends_with(".bacpac") {
                let ts_iso = format!("{}Z", start_dt.format("%Y-%m-%dT%H:%M:%S"));
                let archive =
                    super::bacpac::export_bacpac(&snapshot, &table_rows, &ts_iso).map_err(|e| {
                        msg_3013(
                            "BACKUP DATABASE",
                            &format!("Failed to build BACPAC archive '{}': {}.", disk_path, e),
                        )
                    })?;
                if let Some(parent) = std::path::Path::new(&disk_path).parent() {
                    if !parent.as_os_str().is_empty() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                }
                std::fs::write(&disk_path, &archive).map_err(|e| {
                    msg_3013(
                        "BACKUP DATABASE",
                        &format!(
                            "Cannot open backup device '{}'. Operating system error: {}.",
                            disk_path, e
                        ),
                    )
                })?;
                ctx.set_last_rowcount(0);
                return Ok(None);
            }

            let (_first_lsn, _last_lsn, checkpoint_lsn, database_backup_lsn) =
                self.catalog
                    .record_database_backup(&db_name, stmt.differential, stmt.copy_only)?;

            let files = self.catalog.get_database_files(&db_name);
            let ckpt_sql_lsn = catalog_lsn_to_sql_lsn(checkpoint_lsn);
            let db_backup_sql_lsn = catalog_lsn_to_sql_lsn(database_backup_lsn);
            let data_file = files.iter().find(|f| f.file_type.eq_ignore_ascii_case("D"));
            let log_file = files.iter().find(|f| f.file_type.eq_ignore_ascii_case("L"));
            let bak_opts = super::bak_writer::BakExportOptions {
                backup_name,
                backup_description,
                is_differential: stmt.differential,
                vlf_seq: ckpt_sql_lsn.vlf,
                base_blk: ckpt_sql_lsn.blk,
                database_backup_lsn: db_backup_sql_lsn,
                user_name: ctx
                    .metadata
                    .user
                    .clone()
                    .unwrap_or_else(|| "sa".to_string()),
                server_name: "TSQLLITE".to_string(),
                logical_data_name: data_file.map(|f| f.logical_name.clone()),
                physical_data_name: data_file.map(|f| f.physical_name.clone()),
                logical_log_name: log_file.map(|f| f.logical_name.clone()),
                physical_log_name: log_file.map(|f| f.physical_name.clone()),
            };
            let bak_bytes = super::bak_writer::export_database_to_sqlserver_bak_with_options(
                &snapshot,
                &table_rows,
                start_dt,
                &bak_opts,
            )
            .map_err(|e| {
                msg_3013(
                    "BACKUP DATABASE",
                    &format!(
                        "Failed to build SQL Server MTF backup '{}': {}.",
                        disk_path, e
                    ),
                )
            })?;
            if let Some(parent) = std::path::Path::new(&disk_path).parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = std::fs::create_dir_all(parent);
                }
            }
            std::fs::write(&disk_path, &bak_bytes).map_err(|e| {
                msg_3013(
                    "BACKUP DATABASE",
                    &format!(
                        "Cannot open backup device '{}'. Operating system error: {}.",
                        disk_path, e
                    ),
                )
            })?;
            ctx.set_last_rowcount(0);
            Ok(None)
        }
    }

    pub(crate) fn execute_restore_inspect(
        &mut self,
        stmt: RestoreInspectStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<QueryResult>, DbError> {
        #[cfg(not(all(feature = "checkpoint", not(target_arch = "wasm32"))))]
        {
            let _ = (stmt, ctx);
            Err(DbError::Execution(
                "RESTORE inspection commands are not supported on this build target.".into(),
            ))
        }

        #[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
        {
            let disk_path = eval_string_expr(self, &stmt.disk_path, ctx, "RESTORE DISK path")?;
            let cmd = match stmt.kind {
                RestoreInspectKind::HeaderOnly => "RESTORE HEADERONLY",
                RestoreInspectKind::FilelistOnly => "RESTORE FILELISTONLY",
                RestoreInspectKind::VerifyOnly => "RESTORE VERIFYONLY",
            };
            let file_number = eval_file_number(self, stmt.file_number.as_ref(), ctx, cmd)?;

            let parsed = read_and_validate_backup(&disk_path, cmd)?;
            match stmt.kind {
                RestoreInspectKind::HeaderOnly => {
                    let res = headeronly_result(parsed, file_number)?;
                    ctx.set_last_rowcount(res.rows.len());
                    Ok(Some(res))
                }
                RestoreInspectKind::FilelistOnly => match parsed {
                    ParsedBackup::Complete { header, .. } => {
                        if let Some(n) = file_number {
                            if n != 1 {
                                return Err(DbError::Custom {
                                    class: 16,
                                    number: 3250,
                                    message: format!(
                                        "Cannot find backup set at position {} on the media (media contains 1 backup set(s)).",
                                        n
                                    ),
                                });
                            }
                        }
                        let res = filelistonly_result_from_files(
                            &header.files,
                            header.backup_type,
                            header.database_backup_lsn,
                            header.backup_size,
                        );
                        ctx.set_last_rowcount(res.rows.len());
                        Ok(Some(res))
                    }
                    ParsedBackup::Mtf(mtf) => {
                        if !mtf.valid {
                            return Err(msg_3013(
                                cmd,
                                &mtf.error_detail.unwrap_or_else(|| {
                                    format!("The backup file '{}' is truncated or corrupt.", disk_path)
                                }),
                            ));
                        }
                        let set_idx = select_mtf_set_index(&mtf.sets, file_number)?;
                        let set = &mtf.sets[set_idx];
                        let res = filelistonly_result_from_files(
                            set.files.as_slice(),
                            set.backup_type,
                            set.database_backup_lsn.unwrap_or(0) as u64,
                            set.backup_size,
                        );
                        ctx.set_last_rowcount(res.rows.len());
                        Ok(Some(res))
                    }
                    ParsedBackup::Bacpac { meta, .. } => {
                        if let Some(n) = file_number {
                            if n != 1 {
                                return Err(DbError::Custom {
                                    class: 16,
                                    number: 3250,
                                    message: format!(
                                        "Cannot find backup set at position {} on the media (media contains 1 backup set(s)).",
                                        n
                                    ),
                                });
                            }
                        }
                        let res = filelistonly_result_from_files(
                            &[],
                            1,
                            0,
                            meta.compressed_size as i64,
                        );
                        ctx.set_last_rowcount(res.rows.len());
                        Ok(Some(res))
                    }
                    ParsedBackup::Incomplete => Err(msg_3013(
                        cmd,
                        &format!("The backup file '{}' is truncated or corrupt.", disk_path),
                    )),
                },
                RestoreInspectKind::VerifyOnly => match parsed {
                    ParsedBackup::Complete {
                        header,
                        payload_bytes,
                    } => {
                        if let Some(n) = file_number {
                            if n != 1 {
                                return Err(DbError::Custom {
                                    class: 16,
                                    number: 3250,
                                    message: format!(
                                        "Cannot find backup set at position {} on the media (media contains 1 backup set(s)).",
                                        n
                                    ),
                                });
                            }
                        }
                        // Fully decompress & deserialize to verify stream integrity
                        let _ = decode_payload(&header, &payload_bytes, cmd)?;
                        ctx.set_last_rowcount(0);
                        Ok(None)
                    }
                    ParsedBackup::Mtf(mtf) => {
                        if !mtf.valid {
                            return Err(msg_3013(
                                cmd,
                                &mtf.error_detail.unwrap_or_else(|| {
                                    format!("MTF backup verification failed for '{}'.", disk_path)
                                }),
                            ));
                        }
                        let _ = select_mtf_set_index(&mtf.sets, file_number)?;
                        ctx.set_last_rowcount(0);
                        Ok(None)
                    }
                    ParsedBackup::Bacpac { meta, .. } => {
                        if let Some(n) = file_number {
                            if n != 1 {
                                return Err(DbError::Custom {
                                    class: 16,
                                    number: 3250,
                                    message: format!(
                                        "Cannot find backup set at position {} on the media (media contains 1 backup set(s)).",
                                        n
                                    ),
                                });
                            }
                        }
                        if !meta.model_sha256_valid {
                            return Err(msg_3013(
                                cmd,
                                &format!(
                                    "BACPAC verification failed for '{}': model.xml SHA-256 checksum mismatch.",
                                    disk_path
                                ),
                            ));
                        }
                        ctx.set_last_rowcount(0);
                        Ok(None)
                    }
                    ParsedBackup::Incomplete => Err(msg_3013(
                        cmd,
                        &format!("Backup verification failed for '{}': checksum or stream error.", disk_path),
                    )),
                },
            }
        }
    }

    pub(crate) fn execute_restore_database(
        &mut self,
        stmt: RestoreDatabaseStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<QueryResult>, DbError> {
        #[cfg(not(all(feature = "checkpoint", not(target_arch = "wasm32"))))]
        {
            let _ = (stmt, ctx);
            Err(DbError::Execution(
                "RESTORE DATABASE is not supported on this build target.".into(),
            ))
        }

        #[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
        {
            let target_db = resolve_db_target(self, &stmt.database, ctx)?;
            let Some(ref disk_expr) = stmt.disk_path else {
                // `RESTORE DATABASE <db> WITH RECOVERY` — finalize a RESTORING database
                if database_id_for_name_in(self.catalog, &target_db).is_none() {
                    return Err(msg_3013(
                        "RESTORE DATABASE",
                        &format!("Database '{}' does not exist.", target_db),
                    ));
                }
                let opts = self.catalog.get_database_options(&target_db);
                if opts.state != 1 {
                    return Err(DbError::Custom {
                        class: 16,
                        number: 3117,
                        message: format!(
                            "The database '{}' is not in RESTORING state.",
                            target_db
                        ),
                    });
                }
                if stmt.recovery {
                    self.catalog
                        .set_database_restore_state(&target_db, false, None, None)?;
                    let catalog_key = self.catalog as *const dyn crate::catalog::Catalog as *const () as usize;
                    let pending_ddls = restoring_backup_state_store()
                        .lock()
                        .ok()
                        .and_then(|mut guard| {
                            guard.remove(&(catalog_key, target_db.to_ascii_lowercase()))
                        })
                        .map(|st| st.module_ddls)
                        .unwrap_or_default();
                    if !pending_ddls.is_empty() {
                        let prev_db = ctx.metadata.database.clone();
                        ctx.metadata.database = Some(target_db.clone());
                        for ddl in &pending_ddls {
                            if let Ok(stmts) = crate::parser::parse_batch(ddl) {
                                for mut s in stmts {
                                    crate::executor::script::db_scope::qualify_statement(
                                        &mut s,
                                        ctx,
                                        self.catalog,
                                    );
                                    let _ = self.execute(s, ctx);
                                }
                            }
                        }
                        ctx.metadata.database = prev_db;
                    }
                }
                return Ok(None);
            };
            let disk_path = eval_string_expr(self, disk_expr, ctx, "RESTORE DISK path")?;
            let file_number = eval_file_number(
                self,
                stmt.file_number.as_ref(),
                ctx,
                "RESTORE DATABASE",
            )?;

            let mut move_map: Vec<(String, String)> = Vec::with_capacity(stmt.moves.len());
            for mv in &stmt.moves {
                let logical = eval_string_expr(self, &mv.logical_name, ctx, "MOVE logical name")?;
                let physical = eval_string_expr(self, &mv.physical_name, ctx, "MOVE physical name")?;
                move_map.push((logical, physical));
            }

            let parsed = read_and_validate_backup(&disk_path, "RESTORE DATABASE")?;
            let mut module_ddls: Vec<String> = Vec::new();
            let mut pending_mdf_pages: Option<super::mdf::MdfPageMap> = None;
            let (header, payload) = match parsed {
                ParsedBackup::Complete {
                    header,
                    payload_bytes,
                } => {
                    if let Some(n) = file_number {
                        if n != 1 {
                            return Err(DbError::Custom {
                                class: 16,
                                number: 3250,
                                message: format!(
                                    "Cannot find backup set at position {} on the media (media contains 1 backup set(s)).",
                                    n
                                ),
                            });
                        }
                    }
                    let payload = decode_payload(&header, &payload_bytes, "RESTORE DATABASE")?;
                    (*header, payload)
                }
                ParsedBackup::Mtf(mut mtf) => {
                    if !mtf.valid {
                        return Err(msg_3013(
                            "RESTORE DATABASE",
                            &mtf.error_detail.unwrap_or_else(|| {
                                format!("MTF backup '{}' is truncated or corrupt.", disk_path)
                            }),
                        ));
                    }
                    if mtf.sets.is_empty() {
                        return Err(msg_3013("RESTORE DATABASE", "MTF backup contains no backup sets."));
                    }
                    let set_idx = select_mtf_set_index(&mtf.sets, file_number)?;
                    let set = mtf.sets.swap_remove(set_idx);
                    let btype = if set.backup_type == 5 { 5 } else { 1 };
                    let catalog_key = self.catalog as *const dyn crate::catalog::Catalog as *const () as usize;
                    let target_key = (catalog_key, target_db.to_ascii_lowercase());
                    let page_map = if btype == 5 {
                        // Differential SQL Server backup: overlay changed pages onto base FULL page map
                        let mut base_pages = restoring_backup_state_store()
                            .lock()
                            .ok()
                            .and_then(|g| g.get(&target_key).and_then(|st| st.mdf_pages.clone()))
                            .ok_or_else(|| DbError::Custom {
                                class: 16,
                                number: 3117,
                                message: format!(
                                    "The differential backup cannot be restored because database '{}' has no base FULL backup in RESTORING state.",
                                    target_db
                                ),
                            })?;
                        super::mdf::overlay_mdf_pages(&mut base_pages, &set.mqda_streams);
                        base_pages
                    } else {
                        super::mdf::collect_mdf_pages_map(&set.mqda_streams)
                    };
                    let extracted =
                        super::mdf::extract_database_from_page_map(&page_map).map_err(|e| {
                            msg_3013(
                                "RESTORE DATABASE",
                                &format!(
                                    "Failed to extract MDF pages from Microsoft SQL Server MTF backup '{}' (database '{}', MQDA {} bytes): {}",
                                    disk_path, set.database_name, set.mqda_length, e
                                ),
                            )
                        })?;
                    module_ddls = extracted.module_ddls;
                    pending_mdf_pages = Some(page_map);
                    let synthetic_header = BackupFileHeader {
                        backup_name: set.backup_name,
                        backup_description: set.backup_description,
                        backup_type: btype,
                        compressed: set.compressed,
                        has_backup_checksums: false,
                        is_copy_only: false,
                        database_name: set.database_name,
                        server_name: set.server_name.clone(),
                        machine_name: set.server_name,
                        user_name: set.user_name,
                        collation: "SQL_Latin1_General_CP1_CI_AS".to_string(),
                        recovery_model: "FULL".to_string(),
                        compatibility_level: 160,
                        backup_start_date: set.backup_start_date,
                        backup_finish_date: set.backup_finish_date,
                        first_lsn: lsn_i128_to_u64(set.first_lsn, 1),
                        last_lsn: lsn_i128_to_u64(set.last_lsn, 1),
                        checkpoint_lsn: lsn_i128_to_u64(set.checkpoint_lsn, 1),
                        database_backup_lsn: lsn_i128_to_u64(set.database_backup_lsn, 0),
                        backup_size: set.backup_size,
                        compressed_backup_size: set.backup_size,
                        backup_set_guid: uuid::Uuid::new_v4().to_string(),
                        family_guid: uuid::Uuid::new_v4().to_string(),
                        binding_id: uuid::Uuid::new_v4().to_string(),
                        recovery_fork_id: uuid::Uuid::new_v4().to_string(),
                        files: set.files,
                    };
                    (
                        synthetic_header,
                        BackupPayload {
                            catalog: extracted.catalog,
                            table_rows: extracted.table_rows,
                        },
                    )
                }
                ParsedBackup::Bacpac { meta, raw_bytes } => {
                    if let Some(n) = file_number {
                        if n != 1 {
                            return Err(DbError::Custom {
                                class: 16,
                                number: 3250,
                                message: format!(
                                    "Cannot find backup set at position {} on the media (media contains 1 backup set(s)).",
                                    n
                                ),
                            });
                        }
                    }
                    let extracted = super::bacpac::parse_bacpac(&raw_bytes).map_err(|e| {
                        msg_3013(
                            "RESTORE DATABASE",
                            &format!("Failed to parse BACPAC archive '{}': {}", disk_path, e),
                        )
                    })?;
                    let (catalog, table_rows, ddls) =
                        super::bacpac::bacpac_to_snapshot_and_rows(extracted);
                    module_ddls = ddls;
                    let now = self.clock.now_datetime_literal();
                    let synthetic_header = BackupFileHeader {
                        backup_name: Some(format!("{}-BACPAC", meta.database_name)),
                        backup_description: None,
                        backup_type: 1,
                        compressed: true,
                        has_backup_checksums: meta.model_sha256_valid,
                        is_copy_only: false,
                        database_name: meta.database_name,
                        server_name: "localhost".to_string(),
                        machine_name: "localhost".to_string(),
                        user_name: "sa".to_string(),
                        collation: "SQL_Latin1_General_CP1_CI_AS".to_string(),
                        recovery_model: "SIMPLE".to_string(),
                        compatibility_level: 160,
                        backup_start_date: now,
                        backup_finish_date: now,
                        first_lsn: 1,
                        last_lsn: 1,
                        checkpoint_lsn: 1,
                        database_backup_lsn: 0,
                        backup_size: meta.compressed_size as i64,
                        compressed_backup_size: meta.compressed_size as i64,
                        backup_set_guid: uuid::Uuid::new_v4().to_string(),
                        family_guid: uuid::Uuid::new_v4().to_string(),
                        binding_id: uuid::Uuid::new_v4().to_string(),
                        recovery_fork_id: uuid::Uuid::new_v4().to_string(),
                        files: vec![],
                    };
                    (
                        synthetic_header,
                        BackupPayload {
                            catalog,
                            table_rows,
                        },
                    )
                }
                ParsedBackup::Incomplete => {
                    return Err(msg_3013(
                        "RESTORE DATABASE",
                        &format!("The backup file '{}' is truncated or corrupt.", disk_path),
                    ));
                }
            };

            let target_exists = database_id_for_name_in(self.catalog, &target_db).is_some();
            if header.backup_type == 5 {
                // Differential restore: target DB must exist and be in RESTORING state with matching CheckpointLSN
                if !target_exists {
                    return Err(DbError::Custom {
                        class: 16,
                        number: 3117,
                        message: format!(
                            "The differential backup cannot be restored because database '{}' does not exist or is not in RESTORING state.",
                            target_db
                        ),
                    });
                }
                let opts = self.catalog.get_database_options(&target_db);
                if opts.state != 1 {
                    return Err(DbError::Custom {
                        class: 16,
                        number: 3117,
                        message: "The log or differential backup cannot be restored because no files are ready to rollforward.".to_string(),
                    });
                }
                if opts.restoring_checkpoint_lsn != Some(header.database_backup_lsn) {
                    return Err(DbError::Custom {
                        class: 16,
                        number: 3136,
                        message: "This differential backup cannot be restored because the database has not been restored to the correct earlier state.".to_string(),
                    });
                }
            }

            // Apply catalog snapshot
            let restore_map = self.catalog.restore_database_snapshot(
                &target_db,
                payload.catalog,
                stmt.replace || header.backup_type == 5,
            )?;

            for tid in restore_map.dropped_table_ids {
                let _ = self.storage.remove_table(tid);
            }

            for (old_tid, new_tid) in &restore_map.table_pairs {
                let rows = payload
                    .table_rows
                    .get(old_tid)
                    .cloned()
                    .unwrap_or_default();
                self.storage.ensure_table(*new_tid)?;
                self.storage.replace_table(*new_tid, rows)?;
            }

            // Rebuild indexes on restored tables if storage supports indexes
            let restored_tids: std::collections::HashSet<u32> =
                restore_map.table_pairs.iter().map(|(_, new_id)| *new_id).collect();
            let restored_indexes: Vec<_> = self
                .catalog
                .get_indexes()
                .iter()
                .filter(|i| restored_tids.contains(&i.table_id))
                .map(|i| i.as_ref().clone())
                .collect();
            for idx in restored_indexes {
                let tbl_opt = self
                    .catalog
                    .get_tables()
                    .iter()
                    .find(|t| t.id == idx.table_id)
                    .map(|t| t.as_ref().clone());
                if let Some(tbl) = tbl_opt {
                    let rows: Vec<_> = self
                        .storage
                        .scan_rows(tbl.id)?
                        .collect::<Result<Vec<_>, _>>()?;
                    if let Some(idx_stor) = self.storage.as_index_storage_mut() {
                        let col_positions: Vec<u32> = idx
                            .column_ids
                            .iter()
                            .filter_map(|&cid| {
                                tbl.columns
                                    .iter()
                                    .position(|c| c.id == cid)
                                    .map(|p| p as u32)
                            })
                            .collect();
                        if !col_positions.is_empty() {
                            idx_stor.register_index(
                                tbl.id,
                                idx.id,
                                col_positions,
                                idx.is_unique,
                                idx.is_clustered,
                            );
                            if let Some(bi) = idx_stor.get_index_mut(tbl.id, idx.id) {
                                let row_refs: Vec<(usize, &[crate::types::Value])> = rows
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, r)| !r.deleted)
                                    .map(|(i, r)| (i, r.values.as_slice()))
                                    .collect();
                                let _ = bi.rebuild_from_rows(&row_refs);
                            }
                        }
                    }
                }
            }

            // Compute file list with MOVE overrides
            let mut restored_files = header.files.clone();
            for (logical, physical) in &move_map {
                if let Some(f) = restored_files
                    .iter_mut()
                    .find(|f| f.logical_name.eq_ignore_ascii_case(logical))
                {
                    f.physical_name = physical.clone();
                }
            }

            let restoring = !stmt.recovery;
            let catalog_key = self.catalog as *const dyn crate::catalog::Catalog as *const () as usize;
            if let Ok(mut guard) = restoring_backup_state_store().lock() {
                let key = (catalog_key, target_db.to_ascii_lowercase());
                if restoring {
                    if pending_mdf_pages.is_some() || !module_ddls.is_empty() {
                        guard.insert(
                            key,
                            RestoringBackupState {
                                mdf_pages: pending_mdf_pages,
                                module_ddls: module_ddls.clone(),
                            },
                        );
                    } else {
                        guard.remove(&key);
                    }
                } else {
                    guard.remove(&key);
                }
            }
            let next_checkpoint_lsn = if restoring {
                if header.backup_type == 1 {
                    Some(header.checkpoint_lsn)
                } else {
                    // Keep the full base checkpoint LSN if another diff is applied
                    Some(header.database_backup_lsn)
                }
            } else {
                None
            };

            self.catalog.set_database_restore_state(
                &target_db,
                restoring,
                next_checkpoint_lsn,
                Some(restored_files),
            )?;

            // Replay recovered SQL Server view / procedure / function DDLs once the database is ONLINE
            if !restoring && !module_ddls.is_empty() {
                let prev_db = ctx.metadata.database.clone();
                ctx.metadata.database = Some(target_db.clone());
                for ddl in &module_ddls {
                    if let Ok(stmts) = crate::parser::parse_batch(ddl) {
                        for mut s in stmts {
                            crate::executor::script::db_scope::qualify_statement(
                                &mut s,
                                ctx,
                                self.catalog,
                            );
                            let _ = self.execute(s, ctx);
                        }
                    }
                }
                ctx.metadata.database = prev_db;
            }

            ctx.set_last_rowcount(0);
            Ok(None)
        }
    }

    pub(crate) fn execute_dbcc_shrinkfile(
        &mut self,
        stmt: DbccShrinkFileStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<QueryResult>, DbError> {
        let file_val = eval_expr(&stmt.file, &[], ctx, self.catalog, self.storage, self.clock)?;
        let _target_val = match &stmt.target_size {
            Some(e) => Some(eval_expr(e, &[], ctx, self.catalog, self.storage, self.clock)?),
            None => None,
        };

        let db_name = current_database_name(ctx).to_string();
        let db_id = current_database_id_in(self.catalog, ctx);
        let files = self.catalog.get_database_files(&db_name);

        let file_id = match &file_val {
            Value::Int(i) => *i,
            Value::BigInt(i) => *i as i32,
            Value::SmallInt(i) => *i as i32,
            Value::TinyInt(i) => *i as i32,
            _ => {
                let fname = file_val.to_string_value();
                files
                    .iter()
                    .find(|f| f.logical_name.eq_ignore_ascii_case(&fname))
                    .map(|f| f.file_id)
                    .unwrap_or(1)
            }
        };

        if stmt.no_infomsgs {
            ctx.set_last_rowcount(0);
            return Ok(None);
        }

        let res = QueryResult {
            columns: vec![
                "DbId".to_string(),
                "FileId".to_string(),
                "CurrentSize".to_string(),
                "MinimumSize".to_string(),
                "UsedPages".to_string(),
                "EstimatedPages".to_string(),
            ],
            column_types: vec![
                DataType::Int,
                DataType::Int,
                DataType::Int,
                DataType::Int,
                DataType::Int,
                DataType::Int,
            ],
            column_nullabilities: vec![false; 6],
            rows: vec![vec![
                Value::Int(db_id),
                Value::Int(file_id),
                Value::Int(1024),
                Value::Int(1024),
                Value::Int(128),
                Value::Int(128),
            ]],
            return_status: None,
            is_procedure: false,
        };
        ctx.set_last_rowcount(1);
        Ok(Some(res))
    }
}

/// Maximum number of 32-sector backup slots that fit inside VLF 0 (`0x001F_0000` bytes = 3968
/// sectors) starting at block 288 without `active_end_offset` overflowing VLF 0 (`0x1F_2000`).
#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
const BACKUP_SLOTS_PER_VLF: u64 = 114;

#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
fn catalog_lsn_seq(lsn: u64) -> u64 {
    lsn.saturating_sub(37_000_000_000_000_000) / 2
}

/// Pure mapping from internal catalog backup LSN counter to a deterministic SQL Server
/// 32-bit log block number (`base_blk`) within a VLF (`288..=3904`).
#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
fn catalog_lsn_to_sql_blk(lsn: u64) -> u32 {
    let slot_in_vlf = (catalog_lsn_seq(lsn) % BACKUP_SLOTS_PER_VLF) as u32;
    288u32 + slot_in_vlf * 32
}

/// Pure mapping from internal catalog backup LSN counter to a monotonic SQL Server 10-byte
/// `SqlLsn`, advancing `vlf` whenever `base_blk` wraps within VLF 0's sector budget.
#[cfg(all(feature = "checkpoint", not(target_arch = "wasm32")))]
fn catalog_lsn_to_sql_lsn(lsn: u64) -> super::mtf_writer::SqlLsn {
    if lsn == 0 {
        super::mtf_writer::SqlLsn::ZERO
    } else {
        let vlf_offset = (catalog_lsn_seq(lsn) / BACKUP_SLOTS_PER_VLF) as u32;
        super::mtf_writer::SqlLsn {
            vlf: 42u32.saturating_add(vlf_offset),
            blk: catalog_lsn_to_sql_blk(lsn),
            slot: 1,
        }
    }
}

#[cfg(all(test, feature = "checkpoint", not(target_arch = "wasm32")))]
mod lsn_mapping_tests {
    use super::{catalog_lsn_to_sql_blk, catalog_lsn_to_sql_lsn};
    use crate::executor::script::procedural::mtf_writer::SqlLsn;

    #[test]
    fn catalog_lsn_mapping_is_monotonic_and_preserves_zero_and_diff_base() {
        assert_eq!(catalog_lsn_to_sql_lsn(0), SqlLsn::ZERO);

        let full1_ckpt = 37_000_000_000_000_001u64;
        let full2_ckpt = 37_000_000_000_000_003u64;
        let diff2_ckpt = 37_000_000_000_000_005u64;

        let b1 = catalog_lsn_to_sql_blk(full1_ckpt);
        let b2 = catalog_lsn_to_sql_blk(full2_ckpt);
        let b3 = catalog_lsn_to_sql_blk(diff2_ckpt);
        assert_eq!(b1, 288);
        assert_eq!(b2, 320);
        assert_eq!(b3, 352);
        assert!(b1 < b2 && b2 < b3);

        // DIFF base LSN mapped from full2_ckpt matches full2's CheckpointLSN
        assert_eq!(
            catalog_lsn_to_sql_lsn(full2_ckpt),
            SqlLsn {
                vlf: 42,
                blk: b2,
                slot: 1
            }
        );
    }

    #[test]
    fn repro_catalog_lsn_to_sql_blk_overflows_vlf0_after_114_backups() {
        use crate::executor::script::procedural::mdf_log::build_clean_checkpoint_log;
        use chrono::{NaiveDate, NaiveDateTime, NaiveTime};

        let ts = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 4, 16).unwrap(),
            NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
        );
        // 120th backup in a session
        let ckpt_lsn_120 = 37_000_000_000_000_001u64 + 120 * 2;
        let base_blk = catalog_lsn_to_sql_blk(ckpt_lsn_120);
        let vlf0_offset = 0x2000u64;
        let vlf0_size = 0x001F_0000u64;
        let pure_log = build_clean_checkpoint_log(42, base_blk, vlf0_offset, ts);
        assert!(
            pure_log.active_end_offset <= vlf0_offset + vlf0_size,
            "active_end_offset (0x{:X}) overflows VLF 0 end (0x{:X}) at backup #120 (base_blk={base_blk})",
            pure_log.active_end_offset,
            vlf0_offset + vlf0_size
        );
    }

    #[test]
    fn select_mtf_set_index_selects_by_position_and_errors_out_of_range() {
        use super::select_mtf_set_index;
        use crate::executor::script::procedural::mtf::MtfBackupSet;
        use chrono::{NaiveDate, NaiveDateTime, NaiveTime};

        let make_set = |pos: i16| MtfBackupSet {
            position: pos,
            backup_name: Some(format!("Set-{pos}")),
            backup_description: None,
            user_name: "sa".to_string(),
            server_name: "SRV".to_string(),
            database_name: "Db".to_string(),
            software_name: "SQL".to_string(),
            software_major: 16,
            software_minor: 0,
            compressed: false,
            backup_start_date: NaiveDateTime::new(
                NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
            ),
            backup_finish_date: NaiveDateTime::new(
                NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                NaiveTime::from_hms_opt(0, 0, 0).unwrap(),
            ),
            backup_size: 1024,
            backup_type: 1,
            database_version: Some(957),
            first_lsn: None,
            last_lsn: None,
            checkpoint_lsn: None,
            database_backup_lsn: None,
            flags: None,
            mqda_offset: None,
            mqda_length: 0,
            mqda_streams: vec![],
            files: vec![],
            complete: true,
        };

        let sets = vec![make_set(1), make_set(2)];
        assert_eq!(select_mtf_set_index(&sets, None).unwrap(), 0);
        assert_eq!(select_mtf_set_index(&sets, Some(1)).unwrap(), 0);
        assert_eq!(select_mtf_set_index(&sets, Some(2)).unwrap(), 1);
        assert!(select_mtf_set_index(&sets, Some(0)).is_err());
        assert!(select_mtf_set_index(&sets, Some(3)).is_err());
        assert!(select_mtf_set_index(&[], Some(1)).is_err());
    }
}

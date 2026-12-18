//! Top-level clean-room Microsoft SQL Server 2022 `.bak` exporter.
//!
//! Converts any `tsql-lite` [`DatabaseCatalogSnapshot`] and its [`StoredRow`] payloads
//! into a standalone, `DBCC CHECKDB`-clean Microsoft SQL Server 2022 MTF 1.0 `.bak` file
//! with zero external tools and zero binary templates:
//! 1. Synthesize a blank SQL Server 2022 (`DatabaseVersion = 957`) MDF via [`super::mdf_bootstrap`]
//! 2. Inject custom schemas, user tables, rows, `TEXT_MIX` LOBs, views, and procedures via [`super::mdf_catalog`]
//! 3. Synthesize a clean-checkpoint LDF transaction log stream via [`super::mdf_log`]
//! 4. Package MDF + LDF + `MQCI` metadata into an MTF 1.0 `.bak` archive via [`super::mtf_writer`]

use std::collections::{HashMap, HashSet};

use chrono::NaiveDateTime;
use uuid::Uuid;

use crate::catalog::metadata_registry::DatabaseCatalogSnapshot;
use crate::catalog::{IndexDef, TableDef};
use crate::storage::StoredRow;

use super::mdf::MDF_PAGE_SIZE;
use super::mdf_bootstrap::{build_empty_sqlserver_2022_mdf, BootstrapMdfSpec};
use super::mdf_catalog::{
    inject_custom_schema, inject_foreign_key, inject_module, inject_module_with_type,
    inject_user_table_with_indexes, CatalogIdAllocator, InjectedTableInfo,
};
use super::mdf_log::build_clean_checkpoint_log;
use super::mtf_writer::{build_mtf_backup, MtfBackupSpec, MtfFileEntry, MtfVlfEntry, SqlLsn};
use super::tsql_export::{is_builtin_schema, logical_schema_name};

/// Optional metadata and LSN overrides when exporting a database to a SQL Server 2022 `.bak`.
#[derive(Debug, Clone)]
pub struct BakExportOptions {
    pub backup_name: Option<String>,
    pub backup_description: Option<String>,
    pub is_differential: bool,
    pub vlf_seq: u32,
    pub base_blk: u32,
    pub database_backup_lsn: SqlLsn,
    pub user_name: String,
    pub server_name: String,
    pub logical_data_name: Option<String>,
    pub physical_data_name: Option<String>,
    pub logical_log_name: Option<String>,
    pub physical_log_name: Option<String>,
}

impl Default for BakExportOptions {
    fn default() -> Self {
        Self {
            backup_name: None,
            backup_description: None,
            is_differential: false,
            vlf_seq: 42,
            base_blk: 288,
            database_backup_lsn: SqlLsn::ZERO,
            user_name: "sa".to_string(),
            server_name: "TSQLLITE".to_string(),
            logical_data_name: None,
            physical_data_name: None,
            logical_log_name: None,
            physical_log_name: None,
        }
    }
}

/// Export a `tsql-lite` database snapshot and its rows as a standalone Microsoft SQL Server 2022
/// MTF 1.0 `.bak` archive (uncompressed, `RECOVERY SIMPLE`, `DatabaseVersion = 957`).
pub fn export_database_to_sqlserver_bak(
    snapshot: &DatabaseCatalogSnapshot,
    table_rows: &HashMap<u32, Vec<StoredRow>>,
    timestamp: NaiveDateTime,
) -> Result<Vec<u8>, String> {
    export_database_to_sqlserver_bak_with_options(
        snapshot,
        table_rows,
        timestamp,
        &BakExportOptions::default(),
    )
}

/// Export a `tsql-lite` database snapshot and its rows as a standalone Microsoft SQL Server 2022
/// MTF 1.0 `.bak` archive with explicit backup metadata and LSN chain options.
pub fn export_database_to_sqlserver_bak_with_options(
    snapshot: &DatabaseCatalogSnapshot,
    table_rows: &HashMap<u32, Vec<StoredRow>>,
    timestamp: NaiveDateTime,
    opts: &BakExportOptions,
) -> Result<Vec<u8>, String> {
    let db_name = if snapshot.source_database.trim().is_empty() {
        "TsqlLiteDb".to_string()
    } else {
        snapshot.source_database.clone()
    };
    let logical_data = opts
        .logical_data_name
        .clone()
        .unwrap_or_else(|| db_name.clone());
    let logical_log = opts
        .logical_log_name
        .clone()
        .unwrap_or_else(|| format!("{}_log", db_name));
    let physical_data = opts
        .physical_data_name
        .clone()
        .unwrap_or_else(|| format!("/var/opt/mssql/data/{}.mdf", logical_data));
    let physical_log = opts
        .physical_log_name
        .clone()
        .unwrap_or_else(|| format!("/var/opt/mssql/data/{}.ldf", logical_log));

    // Estimate required file size (minimum 8 MiB = 1024 pages, scaling up for large rows/LOBs)
    let approx_row_bytes: usize = table_rows
        .values()
        .map(|rows| {
            rows.iter()
                .filter(|r| !r.deleted)
                .map(|r| {
                    let val_bytes: usize = r
                        .values
                        .iter()
                        .map(|v| match v {
                            crate::types::Value::NVarChar(s) | crate::types::Value::NChar(s) => {
                                s.encode_utf16().count() * 2
                            }
                            crate::types::Value::VarChar(s) | crate::types::Value::Char(s) => {
                                s.len()
                            }
                            crate::types::Value::VarBinary(b) | crate::types::Value::Binary(b) => {
                                b.len()
                            }
                            crate::types::Value::Vector(v) => v.len() * 12,
                            crate::types::Value::SqlVariant(inner) => match inner.as_ref() {
                                crate::types::Value::NVarChar(s) | crate::types::Value::NChar(s) => {
                                    s.encode_utf16().count() * 2 + 16
                                }
                                crate::types::Value::VarChar(s) | crate::types::Value::Char(s) => {
                                    s.len() + 16
                                }
                                crate::types::Value::VarBinary(b)
                                | crate::types::Value::Binary(b) => b.len() + 16,
                                _ => 32,
                            },
                            _ => 16,
                        })
                        .sum();
                    val_bytes.max(64) + 32
                })
                .sum::<usize>()
        })
        .sum();
    // Account for ~15% page/LOB framing + uniform extent rounding overhead;
    // supports up to 1 full GAM interval (~4 GiB = 511,232 pages) via multi-PFS pages every 8,088 pages.
    let needed_pages = (640 + (approx_row_bytes / 6000) + table_rows.len() * 16 + snapshot.indexes.len() * 16)
        .next_multiple_of(128)
        .max(1024);
    let max_file_pages = needed_pages.min(super::mdf_alloc::MAX_SINGLE_GAM_PAGES);
    let file_size_bytes = (max_file_pages as u64) * (MDF_PAGE_SIZE as u64);

    let binding_id = Uuid::new_v4();
    let family_guid = Uuid::new_v4();
    let recovery_fork_id = Uuid::new_v4();
    let data_file_guid = Uuid::new_v4();
    let log_file_guid = Uuid::new_v4();

    // 1. Generate clean-checkpoint LDF transaction log stream
    let pure_log = build_clean_checkpoint_log(opts.vlf_seq, opts.base_blk, 0x2000, timestamp);

    // 2. Build clean-room empty SQL Server 2022 MDF image
    let boot_spec = BootstrapMdfSpec {
        database_name: db_name.clone(),
        logical_data_name: logical_data.clone(),
        physical_data_name: physical_data.clone(),
        logical_log_name: logical_log.clone(),
        physical_log_name: physical_log.clone(),
        binding_id,
        family_guid,
        recovery_fork_id,
        data_file_guid,
        log_file_guid,
        creation_time: timestamp,
        checkpoint_lsn: pure_log.checkpoint_lsn,
        max_file_pages,
    };
    let mut image = build_empty_sqlserver_2022_mdf(&boot_spec)?;
    let mut ids = CatalogIdAllocator::from_image(&image);

    // 3. Inject custom schemas
    let mut schema_ids: HashMap<String, i32> = HashMap::from([
        ("dbo".to_string(), 1),
        ("guest".to_string(), 2),
        ("information_schema".to_string(), 3),
        ("sys".to_string(), 4),
    ]);

    let mut custom_schemas: Vec<String> = Vec::new();
    for s in &snapshot.schemas {
        let logical = logical_schema_name(s);
        let key = logical.to_ascii_lowercase();
        if !is_builtin_schema(logical) && !schema_ids.contains_key(&key) {
            schema_ids.insert(key, 0);
            custom_schemas.push(logical.to_string());
        }
    }
    for t in &snapshot.tables {
        let logical = logical_schema_name(&t.schema_name);
        let key = logical.to_ascii_lowercase();
        if !is_builtin_schema(logical) && !schema_ids.contains_key(&key) {
            schema_ids.insert(key, 0);
            custom_schemas.push(logical.to_string());
        }
    }
    custom_schemas.sort_by_key(|s| s.to_ascii_lowercase());
    for s in custom_schemas {
        let sid = inject_custom_schema(&mut image, &mut ids, &s)?;
        schema_ids.insert(s.to_ascii_lowercase(), sid);
    }

    // 4. Inject user tables, rows, PK/UQ/DEFAULT/CHECK constraints & secondary indexes
    let mut tables: Vec<&TableDef> = snapshot.tables.iter().collect();
    tables.sort_by(|a, b| {
        a.schema_name
            .to_ascii_lowercase()
            .cmp(&b.schema_name.to_ascii_lowercase())
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });

    let mut used_schema_obj_names: HashSet<(i32, String)> = HashSet::new();
    let mut injected_tables: HashMap<(String, String), InjectedTableInfo> = HashMap::new();

    for tbl in &tables {
        let schema = logical_schema_name(&tbl.schema_name);
        let nsid = *schema_ids.get(&schema.to_ascii_lowercase()).unwrap_or(&1);
        let rows = table_rows.get(&tbl.id).map(|v| v.as_slice()).unwrap_or(&[]);
        let tbl_indexes: Vec<&IndexDef> = snapshot
            .indexes
            .iter()
            .filter(|idx| idx.table_id == tbl.id)
            .collect();

        // Filter out computed columns (virtual in tsql-lite) when encoding MDF physical records
        let info = if tbl.columns.iter().any(|c| c.computed_expr.is_some()) {
            let mut physical_tbl = (*tbl).clone();
            let keep_idx: Vec<usize> = tbl
                .columns
                .iter()
                .enumerate()
                .filter(|(_, c)| c.computed_expr.is_none())
                .map(|(i, _)| i)
                .collect();
            physical_tbl.columns = keep_idx.iter().map(|&i| tbl.columns[i].clone()).collect();
            let filtered_rows: Vec<StoredRow> = rows
                .iter()
                .map(|r| StoredRow {
                    deleted: r.deleted,
                    values: keep_idx
                        .iter()
                        .map(|&i| r.values.get(i).cloned().unwrap_or(crate::types::Value::Null))
                        .collect(),
                })
                .collect();
            inject_user_table_with_indexes(
                &mut image,
                &mut ids,
                nsid,
                &physical_tbl,
                &filtered_rows,
                &tbl_indexes,
                &mut used_schema_obj_names,
            )?
        } else {
            inject_user_table_with_indexes(
                &mut image,
                &mut ids,
                nsid,
                tbl,
                rows,
                &tbl_indexes,
                &mut used_schema_obj_names,
            )?
        };
        injected_tables.insert(
            (schema.to_ascii_lowercase(), tbl.name.to_ascii_lowercase()),
            info,
        );
    }

    // 4b. Second pass: inject FOREIGN KEY constraints once all tables & PK/UQ indexes exist
    for tbl in &tables {
        if tbl.foreign_keys.is_empty() {
            continue;
        }
        let schema = logical_schema_name(&tbl.schema_name).to_ascii_lowercase();
        let Some(child_info) = injected_tables.get(&(schema, tbl.name.to_ascii_lowercase())).cloned()
        else {
            continue;
        };
        for fk in &tbl.foreign_keys {
            let ref_schema = fk
                .referenced_table
                .schema
                .as_deref()
                .map(logical_schema_name)
                .unwrap_or("dbo")
                .to_ascii_lowercase();
            let ref_name = fk.referenced_table.name.to_ascii_lowercase();
            if let Some(parent_info) = injected_tables.get(&(ref_schema, ref_name)).cloned() {
                inject_foreign_key(
                    &mut image,
                    &mut ids,
                    &child_info,
                    &parent_info,
                    fk,
                    &mut used_schema_obj_names,
                )?;
            }
        }
    }

    // 5. Inject user views & routines (procedures / scalar functions)
    for v in &snapshot.views {
        let def = v.definition_sql.trim();
        if def.is_empty() {
            continue;
        }
        let schema = logical_schema_name(&v.schema);
        let nsid = *schema_ids.get(&schema.to_ascii_lowercase()).unwrap_or(&1);
        inject_module(&mut image, &mut ids, nsid, true, &v.name, def, &[])?;
    }
    for r in &snapshot.routines {
        let def = r.definition_sql.trim();
        if def.is_empty() {
            continue;
        }
        let schema = logical_schema_name(&r.schema);
        let nsid = *schema_ids.get(&schema.to_ascii_lowercase()).unwrap_or(&1);
        let obj_type: &[u8; 2] = match r.kind.sql_type_code() {
            "FN" => b"FN",
            "IF" => b"IF",
            "TF" => b"TF",
            _ => b"P ",
        };
        inject_module_with_type(&mut image, &mut ids, nsid, obj_type, &r.name, def, &[])?;
    }

    // 6. Ensure all secondary PFS pages (8088, 16176, ...) within max_file_pages are initialized
    // and wrap MDF + pure-Rust LDF into MTF 1.0 `.bak`
    image.ensure_all_pfs_pages()?;
    let mdf_bytes = image.to_contiguous_bytes();
    let log_backed_up = pure_log.active_end_offset - pure_log.active_start_offset;

    let mtf_spec = MtfBackupSpec {
        database_name: db_name,
        server_name: opts.server_name.clone(),
        user_name: opts.user_name.clone(),
        backup_name: opts.backup_name.clone(),
        backup_description: opts.backup_description.clone(),
        is_differential: opts.is_differential,
        media_family_id: 0x5453_514C, // "TSQL"
        media_set_guid: Uuid::new_v4(),
        backup_set_guid: Uuid::new_v4(),
        binding_id,
        recovery_fork_id,
        creation_date: timestamp,
        backup_start_date: timestamp,
        backup_finish_date: timestamp,
        first_lsn: pure_log.first_lsn,
        last_lsn: pure_log.last_lsn,
        checkpoint_lsn: pure_log.checkpoint_lsn,
        database_backup_lsn: opts.database_backup_lsn,
        files: vec![
            MtfFileEntry {
                file_id: 1,
                is_log: false,
                filegroup_id: 1,
                logical_name: logical_data,
                physical_name: physical_data,
                size_bytes: file_size_bytes,
                max_size_bytes: 0x0000_1FFF_FFFF_E000,
                file_guid: data_file_guid,
                backed_up_bytes: mdf_bytes.len() as u64,
            },
            MtfFileEntry {
                file_id: 2,
                is_log: true,
                filegroup_id: 0,
                logical_name: logical_log,
                physical_name: physical_log,
                size_bytes: 8 * 1024 * 1024,
                max_size_bytes: 0x0000_0200_0000_0000,
                file_guid: log_file_guid,
                backed_up_bytes: log_backed_up,
            },
        ],
        mdf_pages_bytes: mdf_bytes,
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

    Ok(build_mtf_backup(&mtf_spec))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ColumnDef, TableDef};
    use crate::executor::script::procedural::mdf::extract_database_from_mdf_streams;
    use crate::executor::script::procedural::mtf::parse_mtf_backup;
    use crate::types::{DataType, Value};
    use chrono::{NaiveDate, NaiveTime};

    fn col(id: u32, name: &str, data_type: DataType, nullable: bool) -> ColumnDef {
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
    fn clean_room_sqlserver_bak_roundtrips_through_tsql_lite_mtf_and_mdf_readers() {
        let tbl = TableDef {
            id: 1,
            schema_id: 2,
            schema_name: "app".to_string(),
            name: "Products".to_string(),
            columns: vec![
                col(1, "Id", DataType::Int, false),
                col(2, "Title", DataType::NVarChar { max_len: 100 }, false),
                col(3, "Price", DataType::Decimal { precision: 18, scale: 4 }, true),
                col(4, "Notes", DataType::NVarChar { max_len: u16::MAX }, true),
            ],
            check_constraints: vec![],
            foreign_keys: vec![],
            unique_constraints: vec![],
        };
        let snapshot = DatabaseCatalogSnapshot {
            source_database: "ShopDb".to_string(),
            source_is_user_db: true,
            compatibility_level: 160,
            recovery_model: "SIMPLE".to_string(),
            read_committed_snapshot: false,
            allow_snapshot_isolation: false,
            schemas: vec!["dbo".to_string(), "app".to_string()],
            tables: vec![tbl],
            indexes: vec![],
            views: vec![],
            routines: vec![],
            triggers: vec![],
            sequences: vec![],
            synonyms: vec![],
        };
        let big_note = "LongNote-".repeat(1200); // >10KB -> off-row TEXT_MIX LOB!
        let mut rows = HashMap::new();
        rows.insert(
            1,
            vec![
                StoredRow {
                    deleted: false,
                    values: vec![
                        Value::Int(1),
                        Value::NVarChar("Widget café 🚀".into()),
                        Value::Decimal(19_9900, 4),
                        Value::NVarChar(big_note.clone()),
                    ],
                },
                StoredRow {
                    deleted: false,
                    values: vec![
                        Value::Int(2),
                        Value::NVarChar("Gadget".into()),
                        Value::Null,
                        Value::Null,
                    ],
                },
            ],
        );

        let ts = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap(),
            NaiveTime::from_hms_opt(21, 0, 0).unwrap(),
        );
        let bak = export_database_to_sqlserver_bak(&snapshot, &rows, ts).expect("export .bak");

        // Parse back through tsql-lite's own MTF + MDF readers!
        let parsed = parse_mtf_backup(&bak);
        assert!(parsed.valid, "MTF invalid: {:?}", parsed.error_detail);
        assert_eq!(parsed.sets.len(), 1);
        let set = &parsed.sets[0];
        assert_eq!(set.database_version, Some(957));
        assert_eq!(set.files.len(), 2);
        assert_eq!(set.files[0].logical_name, "ShopDb");

        let extracted = extract_database_from_mdf_streams(&set.mqda_streams).expect("extract MDF");
        let prod_tbl = extracted
            .catalog
            .tables
            .iter()
            .find(|t| t.schema_name == "app" && t.name == "Products")
            .expect("app.Products table recovered");
        let prod_rows = extracted.table_rows.get(&prod_tbl.id).expect("rows");
        assert_eq!(prod_rows.len(), 2);
        assert_eq!(prod_rows[0].values[0], Value::Int(1));
        assert_eq!(prod_rows[0].values[1], Value::NVarChar("Widget café 🚀".into()));
        assert_eq!(prod_rows[0].values[2], Value::Decimal(19_9900, 4));
        assert_eq!(prod_rows[0].values[3], Value::NVarChar(big_note));
        assert_eq!(prod_rows[1].values[2], Value::Null);
    }

    #[test]
    #[ignore = "Milestone 3c live SQL Server verification helper (set BAK_SPIKE_DIR)"]
    fn m3c_write_standalone_zero_seed_bak_for_live_sqlserver() {
        let dir = std::env::var("BAK_SPIKE_DIR").expect("BAK_SPIKE_DIR env var");
        let tbl = TableDef {
            id: 1,
            schema_id: 2,
            schema_name: "app".to_string(),
            name: "Products".to_string(),
            columns: vec![
                col(1, "Id", DataType::Int, false),
                col(2, "Title", DataType::NVarChar { max_len: 100 }, false),
                col(3, "Price", DataType::Decimal { precision: 18, scale: 4 }, true),
                col(4, "Notes", DataType::NVarChar { max_len: u16::MAX }, true),
            ],
            check_constraints: vec![],
            foreign_keys: vec![],
            unique_constraints: vec![],
        };
        let snapshot = DatabaseCatalogSnapshot {
            source_database: "ZeroSeedShop".to_string(),
            source_is_user_db: true,
            compatibility_level: 160,
            recovery_model: "SIMPLE".to_string(),
            read_committed_snapshot: false,
            allow_snapshot_isolation: false,
            schemas: vec!["dbo".to_string(), "app".to_string()],
            tables: vec![tbl],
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
                StoredRow {
                    deleted: false,
                    values: vec![
                        Value::Int(1),
                        Value::NVarChar("Widget café 🚀".into()),
                        Value::Decimal(19_9900, 4),
                        Value::NVarChar("Ж".repeat(10_500)),
                    ],
                },
                StoredRow {
                    deleted: false,
                    values: vec![
                        Value::Int(2),
                        Value::NVarChar("Gadget".into()),
                        Value::Null,
                        Value::Null,
                    ],
                },
            ],
        );
        let ts = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap(),
            NaiveTime::from_hms_opt(21, 30, 0).unwrap(),
        );
        let bak = export_database_to_sqlserver_bak(&snapshot, &rows, ts).expect("export .bak");
        std::fs::write(format!("{dir}/m3c_zero_seed.bak"), &bak).expect("write .bak");
    }

    #[test]
    fn export_with_options_differential_custom_names_and_virtual_computed_columns() {
        let mut computed = col(3, "DoubleId", DataType::Int, true);
        computed.computed_expr = Some(crate::ast::Expr::Integer(0));

        let tbl = TableDef {
            id: 1,
            schema_id: 1,
            schema_name: "dbo".to_string(),
            name: "WithComputed".to_string(),
            columns: vec![
                col(1, "Id", DataType::Int, false),
                col(2, "Label", DataType::NVarChar { max_len: 50 }, true),
                computed,
            ],
            check_constraints: vec![],
            foreign_keys: vec![],
            unique_constraints: vec![],
        };
        let snapshot = DatabaseCatalogSnapshot {
            source_database: "OptDb".to_string(),
            source_is_user_db: true,
            recovery_model: "SIMPLE".to_string(),
            compatibility_level: 160,
            read_committed_snapshot: false,
            allow_snapshot_isolation: false,
            schemas: vec!["dbo".to_string()],
            tables: vec![tbl],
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
                    Value::Int(7),
                    Value::NVarChar("ok".to_string()),
                    Value::Int(14),
                ],
            }],
        );
        let ts = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 4, 16).unwrap(),
            NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
        );
        let opts = BakExportOptions {
            backup_name: Some("OptDb-Diff".to_string()),
            backup_description: Some("Custom differential".to_string()),
            is_differential: true,
            vlf_seq: 42,
            base_blk: 320,
            database_backup_lsn: SqlLsn {
                vlf: 42,
                blk: 288,
                slot: 1,
            },
            logical_data_name: Some("OptData".to_string()),
            physical_data_name: Some("/custom/OptData.mdf".to_string()),
            logical_log_name: Some("OptLog".to_string()),
            physical_log_name: Some("/custom/OptLog.ldf".to_string()),
            ..Default::default()
        };

        let bak =
            export_database_to_sqlserver_bak_with_options(&snapshot, &rows, ts, &opts).unwrap();
        let parsed = parse_mtf_backup(&bak);
        assert!(parsed.valid, "parse error: {:?}", parsed.error_detail);
        let set = &parsed.sets[0];
        assert_eq!(set.backup_type, 5);
        assert_eq!(set.backup_name.as_deref(), Some("OptDb-Diff"));
        assert_eq!(set.backup_description.as_deref(), Some("Custom differential"));
        assert_eq!(set.database_backup_lsn, Some(42_000_000_028_800_001));
        assert_eq!(set.files[0].logical_name, "OptData");
        assert_eq!(set.files[0].physical_name, "/custom/OptData.mdf");
        assert_eq!(set.files[1].logical_name, "OptLog");

        // Virtual computed column must have been stripped cleanly when encoding MDF physical rows
        let extracted = extract_database_from_mdf_streams(&set.mqda_streams).unwrap();
        assert_eq!(extracted.catalog.tables.len(), 1);
        assert_eq!(extracted.catalog.tables[0].columns.len(), 2);
        let out_rows = extracted.table_rows.get(&extracted.catalog.tables[0].id).unwrap();
        assert_eq!(out_rows.len(), 1);
        assert_eq!(out_rows[0].values[0], Value::Int(7));
        assert_eq!(out_rows[0].values[1], Value::NVarChar("ok".to_string()));
    }

    #[test]
    fn repro_large_lob_table_exceeds_underestimated_max_file_pages() {
        // 200 rows x 50KB NVARCHAR(MAX) = ~10 MiB LOB data (well below the 62 MiB / 8000-page cap),
        // but approx_row_bytes estimates 200 * 256 = 51KB and caps max_file_pages at 1024 (8 MiB).
        let tbl = TableDef {
            id: 1,
            schema_id: 1,
            schema_name: "dbo".to_string(),
            name: "BigLobs".to_string(),
            columns: vec![
                col(1, "Id", DataType::Int, false),
                col(2, "Body", DataType::NVarChar { max_len: u16::MAX }, true),
            ],
            check_constraints: vec![],
            foreign_keys: vec![],
            unique_constraints: vec![],
        };
        let snapshot = DatabaseCatalogSnapshot {
            source_database: "LobScaleDb".to_string(),
            source_is_user_db: true,
            compatibility_level: 160,
            recovery_model: "SIMPLE".to_string(),
            read_committed_snapshot: false,
            allow_snapshot_isolation: false,
            schemas: vec!["dbo".to_string()],
            tables: vec![tbl],
            indexes: vec![],
            views: vec![],
            routines: vec![],
            triggers: vec![],
            sequences: vec![],
            synonyms: vec![],
        };
        let payload = "X".repeat(25_000); // 50KB UTF-16LE per row
        let mut rows = HashMap::new();
        rows.insert(
            1,
            (0..200i32)
                .map(|i| StoredRow {
                    deleted: false,
                    values: vec![Value::Int(i), Value::NVarChar(payload.clone())],
                })
                .collect(),
        );
        let ts = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 4, 16).unwrap(),
            NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
        );
        let res = export_database_to_sqlserver_bak(&snapshot, &rows, ts);
        assert!(
            res.is_ok(),
            "10 MiB LOB export failed due to underestimated max_file_pages: {:?}",
            res.err()
        );
    }

    #[test]
    fn repro_scalar_function_exported_as_stored_procedure_type_p() {
        use crate::ast::{Expr, FunctionBody};
        use crate::catalog::{RoutineDef, RoutineKind};
        use crate::executor::script::procedural::mdf::collect_mdf_pages_map;

        let func = RoutineDef {
            object_id: 100,
            schema: "dbo".to_string(),
            name: "AddOne".to_string(),
            params: vec![],
            kind: RoutineKind::Function {
                returns: None,
                body: Box::new(FunctionBody::ScalarReturn(Expr::Integer(1))),
            },
            definition_sql: "CREATE FUNCTION dbo.AddOne() RETURNS INT AS BEGIN RETURN 1 END"
                .to_string(),
            is_schema_bound: false,
        };
        let snapshot = DatabaseCatalogSnapshot {
            source_database: "FuncDb".to_string(),
            source_is_user_db: true,
            compatibility_level: 160,
            recovery_model: "SIMPLE".to_string(),
            read_committed_snapshot: false,
            allow_snapshot_isolation: false,
            schemas: vec!["dbo".to_string()],
            tables: vec![],
            indexes: vec![],
            views: vec![],
            routines: vec![func],
            triggers: vec![],
            sequences: vec![],
            synonyms: vec![],
        };
        let ts = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 4, 16).unwrap(),
            NaiveTime::from_hms_opt(10, 0, 0).unwrap(),
        );
        let bak = export_database_to_sqlserver_bak(&snapshot, &HashMap::new(), ts).unwrap();
        let parsed = parse_mtf_backup(&bak);
        let page_map = collect_mdf_pages_map(&parsed.sets[0].mqda_streams);

        // Find AddOne in sys.sysschobjs (obj=34, page_type=1, idx=1)
        let needle: Vec<u8> = "AddOne"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let mut found_type: Option<[u8; 2]> = None;
        for pg in page_map.values() {
            if pg[0] == 1
                && pg[1] == 1
                && u32::from_le_bytes(pg[24..28].try_into().unwrap()) == 34
            {
                let slots = u16::from_le_bytes([pg[22], pg[23]]) as usize;
                for s in 0..slots {
                    let sp = 8192 - 2 * (s + 1);
                    let off = u16::from_le_bytes([pg[sp], pg[sp + 1]]) as usize;
                    // In sys.sysschobjs, fixed_end = 48, var_cnt = 1 at 52..54, var_end0 at 54..56, name at 56..var_end0
                    if off + 56 > 8192 {
                        continue;
                    }
                    let var_end0 =
                        (u16::from_le_bytes([pg[off + 54], pg[off + 55]]) & 0x7FFF) as usize;
                    if off + var_end0 <= 8192 && var_end0 >= 56 && &pg[off + 56..off + var_end0] == needle.as_slice() {
                        // In sys.sysschobjs fixed layout, `type` (CHAR(2)) is at offset 17..19
                        found_type = Some([pg[off + 17], pg[off + 18]]);
                        break;
                    }
                }
            }
        }
        assert_eq!(
            found_type,
            Some(*b"FN"),
            "scalar function AddOne was exported with wrong sys.sysschobjs type: {:?}",
            found_type.map(|t| String::from_utf8_lossy(&t).into_owned())
        );
    }
}

use crate::ast::{BulkInsertOption, BulkInsertStmt, InsertBulkStmt};
use crate::catalog::TableDef;
use crate::error::DbError;
use crate::storage::StoredRow;
use crate::types::Value;

use super::super::context::ExecutionContext;
use super::super::evaluator::eval_expr_to_type_constant;
use super::super::result::QueryResult;
use super::super::value_ops::coerce_value_to_type_with_dateformat;
use super::validation::{apply_ansi_padding, enforce_string_length};
use super::MutationExecutor;

#[derive(Debug, Clone)]
pub(crate) struct BulkInsertConfig {
    pub(crate) format_csv: bool,
    pub(crate) widechar: bool,
    pub(crate) field_terminator: String,
    pub(crate) row_terminator: String,
    pub(crate) first_row: usize,
    pub(crate) last_row: Option<usize>,
    pub(crate) check_constraints: bool,
    pub(crate) fire_triggers: bool,
    pub(crate) keep_identity: bool,
    pub(crate) keep_nulls: bool,
}

impl BulkInsertConfig {
    pub(crate) fn from_options(options: &[BulkInsertOption]) -> Self {
        let mut format_csv = false;
        let mut widechar = false;
        let mut field_terminator: Option<String> = None;
        let mut row_terminator: Option<String> = None;
        let mut first_row = 1usize;
        let mut last_row: Option<usize> = None;
        let mut check_constraints = false;
        let mut fire_triggers = false;
        let mut keep_identity = false;
        let mut keep_nulls = false;

        for opt in options {
            match opt {
                BulkInsertOption::CheckConstraints => check_constraints = true,
                BulkInsertOption::FireTriggers => fire_triggers = true,
                BulkInsertOption::KeepIdentity => keep_identity = true,
                BulkInsertOption::KeepNulls => keep_nulls = true,
                BulkInsertOption::TabLock | BulkInsertOption::ErrorFile(_) => {}
                BulkInsertOption::Format(fmt) => {
                    format_csv = fmt.eq_ignore_ascii_case("CSV");
                }
                BulkInsertOption::DataFiletype(ft) => {
                    widechar = ft.eq_ignore_ascii_case("widechar");
                }
                BulkInsertOption::FieldTerminator(s) => {
                    field_terminator = Some(unescape_terminator(s));
                }
                BulkInsertOption::RowTerminator(s) => {
                    row_terminator = Some(unescape_terminator(s));
                }
                BulkInsertOption::FirstRow(n) => {
                    first_row = (*n).max(1) as usize;
                }
                BulkInsertOption::LastRow(n) => {
                    last_row = Some((*n).max(0) as usize);
                }
            }
        }

        let field_terminator = field_terminator
            .unwrap_or_else(|| if format_csv { "," } else { "\t" }.to_string());
        let row_terminator = row_terminator.unwrap_or_else(|| "\n".to_string());

        Self {
            format_csv,
            widechar,
            field_terminator,
            row_terminator,
            first_row,
            last_row,
            check_constraints,
            fire_triggers,
            keep_identity,
            keep_nulls,
        }
    }
}

fn unescape_terminator(raw: &str) -> String {
    if let Some(hex) = raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X")) {
        let mut bytes = Vec::with_capacity(hex.len() / 2);
        let mut i = 0;
        let hb = hex.as_bytes();
        while i + 1 < hb.len() {
            if let Ok(b) = u8::from_str_radix(&hex[i..i + 2], 16) {
                bytes.push(b);
            }
            i += 2;
        }
        if !bytes.is_empty() {
            return String::from_utf8_lossy(&bytes).into_owned();
        }
    }

    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('0') => out.push('\0'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub(crate) fn decode_bulk_bytes(bytes: &[u8], widechar: bool) -> Result<String, DbError> {
    if widechar {
        let payload = bytes.strip_prefix(&[0xFF, 0xFE]).unwrap_or(bytes);
        if !payload.len().is_multiple_of(2) {
            return Err(DbError::Execution(
                "BULK INSERT widechar file has odd byte length".into(),
            ));
        }
        let units: Vec<u16> = payload
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16(&units)
            .map_err(|e| DbError::Execution(format!("Invalid UTF-16LE bulk insert data: {e}")))
    } else {
        let payload = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        String::from_utf8(payload.to_vec())
            .map_err(|e| DbError::Execution(format!("Invalid UTF-8 bulk insert data: {e}")))
    }
}

fn split_csv_records(text: &str, field_term: &str, row_term: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut cur_row = Vec::new();
    let mut cur_field = String::new();
    let mut in_quotes = false;
    let mut pos = 0usize;
    let bytes = text.as_bytes();
    let ft = field_term.as_bytes();
    let rt = row_term.as_bytes();

    while pos < bytes.len() {
        if in_quotes {
            if bytes[pos] == b'"' {
                if pos + 1 < bytes.len() && bytes[pos + 1] == b'"' {
                    cur_field.push('"');
                    pos += 2;
                } else {
                    in_quotes = false;
                    pos += 1;
                }
            } else {
                let ch = text[pos..].chars().next().unwrap();
                cur_field.push(ch);
                pos += ch.len_utf8();
            }
            continue;
        }

        if bytes[pos] == b'"' && cur_field.is_empty() {
            in_quotes = true;
            pos += 1;
            continue;
        }

        if !ft.is_empty() && bytes[pos..].starts_with(ft) {
            cur_row.push(std::mem::take(&mut cur_field));
            pos += ft.len();
            continue;
        }

        if !rt.is_empty() && bytes[pos..].starts_with(rt) {
            if rt == b"\n" && cur_field.ends_with('\r') {
                cur_field.pop();
            }
            cur_row.push(std::mem::take(&mut cur_field));
            rows.push(std::mem::take(&mut cur_row));
            pos += rt.len();
            continue;
        }

        let ch = text[pos..].chars().next().unwrap();
        cur_field.push(ch);
        pos += ch.len_utf8();
    }

    if !cur_field.is_empty() || !cur_row.is_empty() {
        cur_row.push(cur_field);
        rows.push(cur_row);
    }
    rows
}

pub(crate) fn parse_bulk_rows(text: &str, cfg: &BulkInsertConfig) -> Vec<Vec<String>> {
    let raw_rows: Vec<Vec<String>> = if cfg.format_csv {
        split_csv_records(text, &cfg.field_terminator, &cfg.row_terminator)
    } else {
        text.split(&cfg.row_terminator)
            .filter_map(|line| {
                let line = if cfg.row_terminator == "\n" {
                    line.strip_suffix('\r').unwrap_or(line)
                } else {
                    line
                };
                if line.is_empty() {
                    return None;
                }
                Some(
                    line.split(&cfg.field_terminator)
                        .map(str::to_string)
                        .collect(),
                )
            })
            .collect()
    };

    raw_rows
        .into_iter()
        .enumerate()
        .filter_map(|(idx, row)| {
            let row_num = idx + 1;
            if row_num < cfg.first_row {
                return None;
            }
            if let Some(last) = cfg.last_row {
                if row_num > last {
                    return None;
                }
            }
            Some(row)
        })
        .collect()
}

fn msg_4860(path: &str) -> DbError {
    DbError::Custom {
        class: 16,
        number: 4860,
        message: format!(
            "Cannot bulk load. The file \"{path}\" does not exist or you don't have file access rights."
        ),
    }
}

impl<'a> MutationExecutor<'a> {
    fn build_bulk_row(
        &mut self,
        table: &TableDef,
        fields: &[String],
        cfg: &BulkInsertConfig,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<StoredRow, DbError> {
        let mut values = vec![Value::Null; table.columns.len()];
        for (col_idx, col) in table.columns.iter().enumerate() {
            if col.computed_expr.is_some() || col.is_rowversion {
                continue;
            }
            if col.identity.is_some() && !cfg.keep_identity {
                continue;
            }
            let raw = fields.get(col_idx).map(String::as_str).unwrap_or("");
            if raw.is_empty() {
                if !cfg.keep_nulls && col.identity.is_none() {
                    if let Some(default_expr) = &col.default {
                        values[col_idx] = eval_expr_to_type_constant(
                            default_expr,
                            &col.data_type,
                            ctx,
                            self.catalog,
                            self.storage,
                            self.clock,
                        )?;
                    }
                }
                continue;
            }

            let mut coerced = coerce_value_to_type_with_dateformat(
                Value::VarChar(raw.to_string()),
                &col.data_type,
                &ctx.options.dateformat,
            )?;
            apply_ansi_padding(&mut coerced, &col.data_type, col.ansi_padding_on);
            enforce_string_length(&col.data_type, &coerced, &col.name)?;
            values[col_idx] = coerced;
        }

        // Fill identity columns (when !keep_identity), rowversion, and any non-kept defaults.
        for (col_idx, col) in table.columns.iter().enumerate() {
            if col.is_rowversion {
                let rv = self.catalog.next_rowversion();
                values[col_idx] = Value::Binary(rv.to_be_bytes().to_vec());
            } else if col.identity.is_some() && !cfg.keep_identity {
                let next_val = self.catalog.next_identity_value(table.id, &col.name)?;
                ctx.set_last_identity(next_val);
                values[col_idx] = match &col.data_type {
                    crate::types::DataType::TinyInt => Value::TinyInt(next_val as u8),
                    crate::types::DataType::SmallInt => Value::SmallInt(next_val as i16),
                    crate::types::DataType::Int => Value::Int(next_val as i32),
                    crate::types::DataType::BigInt => Value::BigInt(next_val),
                    crate::types::DataType::Decimal { scale, .. } => {
                        let raw = next_val as i128 * 10i128.pow(*scale as u32);
                        Value::Decimal(raw, *scale)
                    }
                    _ => {
                        return Err(DbError::Execution(format!(
                            "identity not supported for column type {:?}",
                            col.data_type
                        )))
                    }
                };
            } else if !col.nullable && col.computed_expr.is_none() && values[col_idx].is_null() {
                return Err(DbError::Custom {
                    class: 16,
                    number: 515,
                    message: format!(
                        "Cannot insert the value NULL into column '{}', table '{}.{}'; column does not allow nulls. INSERT fails.",
                        col.name,
                        table.schema_or_dbo(),
                        table.name
                    ),
                });
            }
        }

        Ok(StoredRow {
            values,
            deleted: false,
        })
    }

    pub(crate) fn execute_bulk_insert(
        &mut self,
        stmt: BulkInsertStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<QueryResult>, DbError> {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (stmt, ctx);
            return Err(DbError::Execution(
                "BULK INSERT from server-side file is not available in WebAssembly builds.".into(),
            ));
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut target_table = stmt.table.clone();
            if let Some(mapped) = ctx.resolve_table_name(&target_table.name) {
                target_table.name = mapped;
                if target_table.schema.is_none() {
                    target_table.schema = Some("dbo".to_string());
                }
            } else if let Some(syn) = self
                .catalog
                .find_synonym(target_table.schema_or_dbo(), &target_table.name)
            {
                target_table = syn.base_object.clone();
            }
            let schema = target_table.schema_or_dbo().to_string();
            let table_name = target_table.name.clone();
            let table = self
                .catalog
                .find_table(&schema, &table_name)
                .cloned()
                .ok_or_else(|| DbError::table_not_found(&schema, &table_name))?;
            let table_id = table.id;

            let bytes = std::fs::read(&stmt.from).map_err(|_| msg_4860(&stmt.from))?;
            let cfg = BulkInsertConfig::from_options(&stmt.options);
            let text = decode_bulk_bytes(&bytes, cfg.widechar)?;
            let parsed_rows = parse_bulk_rows(&text, &cfg);

            let mut rows = Vec::with_capacity(parsed_rows.len());
            for fields in &parsed_rows {
                rows.push(self.build_bulk_row(&table, fields, &cfg, ctx)?);
            }
            let row_count = rows.len();

            let has_after_triggers = cfg.fire_triggers
                && self
                    .find_triggers(&table, crate::ast::TriggerEvent::Insert)
                    .into_iter()
                    .any(|t| !t.is_instead_of);
            let (pre_trigger_snap, pre_trigger_rows) =
                self.snapshot_for_after_triggers(has_after_triggers, table_id)?;

            let inserted_rows = self.commit_insert_rows_with_flags(
                &table,
                table_id,
                rows,
                ctx,
                has_after_triggers,
                cfg.check_constraints,
            )?;
            ctx.set_last_rowcount(row_count);

            if has_after_triggers {
                if let Err(e) = self.execute_triggers(
                    &table,
                    crate::ast::TriggerEvent::Insert,
                    false,
                    &inserted_rows,
                    &[],
                    ctx,
                ) {
                    self.restore_after_trigger_error(
                        pre_trigger_snap.as_ref(),
                        pre_trigger_rows,
                        table_id,
                        ctx,
                    );
                    return Err(e);
                }
            }

            Ok(None)
        }
    }

    pub(crate) fn execute_insert_bulk(
        &mut self,
        stmt: InsertBulkStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<QueryResult>, DbError> {
        let schema = stmt.table.schema_or_dbo();
        let table_name = &stmt.table.name;

        let _table = self
            .catalog
            .find_table(schema, table_name)
            .ok_or_else(|| DbError::table_not_found(schema, table_name))?;

        // This statement is usually the first part of a TDS Bulk Load operation.
        // The server needs to respond with a DONE token to signal it's ready for 0x07 packets.
        // We set a flag in the context to indicate that the next packet should be 0x07.
        ctx.set_bulk_load_active(true, stmt.table.clone(), stmt.columns.clone());

        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use crate::{parse_batch, Engine};

    fn write_temp(contents: &[u8]) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().expect("create temp file");
        std::io::Write::write_all(&mut f, contents).expect("write temp file");
        f
    }

    fn exec_all(engine: &Engine, sql: &str) {
        let stmts = parse_batch(sql).expect("parse batch");
        engine.execute_batch_all_results(stmts).expect("exec batch");
    }

    fn query_strings(engine: &Engine, sql: &str) -> Vec<Vec<String>> {
        let stmts = parse_batch(sql).expect("parse query");
        let res = engine
            .execute_batch_all_results(stmts)
            .expect("exec query")
            .pop()
            .expect("result set");
        res.rows
            .into_iter()
            .map(|r| {
                r.into_iter()
                    .map(|v| {
                        if v.is_null() {
                            "<NULL>".to_string()
                        } else {
                            v.to_string_value()
                        }
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn bulk_insert_defaults_vs_keepnulls_and_first_last_row() {
        let f = write_temp(b"1,alpha,10\n2,,20\n3,gamma,\n");
        let path = f.path().to_str().unwrap();

        let engine = Engine::new();
        exec_all(
            &engine,
            "CREATE TABLE dbo.T1 (Id INT NOT NULL, Name VARCHAR(20) NULL DEFAULT 'DEF', Val INT NULL DEFAULT 99);",
        );
        exec_all(
            &engine,
            &format!("BULK INSERT dbo.T1 FROM '{path}' WITH (FIELDTERMINATOR = ',', ROWTERMINATOR = '\\n');"),
        );
        assert_eq!(
            query_strings(&engine, "SELECT Id, Name, Val FROM dbo.T1 ORDER BY Id;"),
            vec![
                vec!["1", "alpha", "10"],
                vec!["2", "DEF", "20"],
                vec!["3", "gamma", "99"],
            ]
        );

        exec_all(&engine, "TRUNCATE TABLE dbo.T1;");
        exec_all(
            &engine,
            &format!("BULK INSERT dbo.T1 FROM '{path}' WITH (FIELDTERMINATOR = ',', ROWTERMINATOR = '\\n', KEEPNULLS);"),
        );
        assert_eq!(
            query_strings(&engine, "SELECT Id, Name, Val FROM dbo.T1 ORDER BY Id;"),
            vec![
                vec!["1", "alpha", "10"],
                vec!["2", "<NULL>", "20"],
                vec!["3", "gamma", "<NULL>"],
            ]
        );

        exec_all(&engine, "TRUNCATE TABLE dbo.T1;");
        exec_all(
            &engine,
            &format!("BULK INSERT dbo.T1 FROM '{path}' WITH (FIELDTERMINATOR = ',', ROWTERMINATOR = '\\n', FIRSTROW = 2, LASTROW = 2);"),
        );
        assert_eq!(
            query_strings(&engine, "SELECT Id, Name, Val FROM dbo.T1 ORDER BY Id;"),
            vec![vec!["2", "DEF", "20"]]
        );
    }

    #[test]
    fn bulk_insert_keepidentity_and_auto_identity() {
        let f = write_temp(b"1,alpha,10\n2,,20\n3,gamma,\n");
        let path = f.path().to_str().unwrap();

        let engine = Engine::new();
        exec_all(
            &engine,
            "CREATE TABLE dbo.T2 (Id INT IDENTITY(100,1) NOT NULL, Name VARCHAR(20) NULL, Val INT NULL);",
        );
        exec_all(
            &engine,
            &format!("BULK INSERT dbo.T2 FROM '{path}' WITH (FIELDTERMINATOR = ',', ROWTERMINATOR = '\\n');"),
        );
        assert_eq!(
            query_strings(&engine, "SELECT Id, Name, Val FROM dbo.T2 ORDER BY Id;"),
            vec![
                vec!["100", "alpha", "10"],
                vec!["101", "<NULL>", "20"],
                vec!["102", "gamma", "<NULL>"],
            ]
        );

        exec_all(&engine, "TRUNCATE TABLE dbo.T2;");
        exec_all(
            &engine,
            &format!("BULK INSERT dbo.T2 FROM '{path}' WITH (FIELDTERMINATOR = ',', ROWTERMINATOR = '\\n', KEEPIDENTITY);"),
        );
        assert_eq!(
            query_strings(&engine, "SELECT Id, Name, Val FROM dbo.T2 ORDER BY Id;"),
            vec![
                vec!["1", "alpha", "10"],
                vec!["2", "<NULL>", "20"],
                vec!["3", "gamma", "<NULL>"],
            ]
        );
    }

    #[test]
    fn bulk_insert_check_constraints_triggers_pk_and_csv_quoting() {
        let basic = write_temp(b"1,alpha,10\r\n2,,20\r\n3,gamma,\r\n");
        let bpath = basic.path().to_str().unwrap();
        let quoted = write_temp(b"id,name,val\n1,\"a,b\",10\n2,\"c\"\"d\",\n");
        let qpath = quoted.path().to_str().unwrap();

        let engine = Engine::new();
        exec_all(
            &engine,
            "CREATE TABLE dbo.T3 (Id INT NOT NULL, Name VARCHAR(20) NULL, Val INT NULL CHECK (Val > 100));",
        );
        exec_all(
            &engine,
            &format!("BULK INSERT dbo.T3 FROM '{bpath}' WITH (FIELDTERMINATOR = ',', ROWTERMINATOR = '\\n');"),
        );
        assert_eq!(
            query_strings(&engine, "SELECT COUNT(*) FROM dbo.T3;"),
            vec![vec!["3"]]
        );

        exec_all(&engine, "TRUNCATE TABLE dbo.T3;");
        let stmts = parse_batch(&format!(
            "BULK INSERT dbo.T3 FROM '{bpath}' WITH (FIELDTERMINATOR = ',', ROWTERMINATOR = '\\n', CHECK_CONSTRAINTS);"
        ))
        .unwrap();
        let err = engine.execute_batch_all_results(stmts).unwrap_err();
        assert_eq!(err.number(), 547);

        exec_all(
            &engine,
            "CREATE TABLE dbo.T4 (Id INT NOT NULL, Name VARCHAR(20) NULL, Val INT NULL);",
        );
        exec_all(
            &engine,
            &format!("BULK INSERT dbo.T4 FROM '{qpath}' WITH (FORMAT = 'CSV', FIRSTROW = 2, ROWTERMINATOR = '\\n');"),
        );
        assert_eq!(
            query_strings(&engine, "SELECT Id, Name, Val FROM dbo.T4 ORDER BY Id;"),
            vec![vec!["1", "a,b", "10"], vec!["2", "c\"d", "<NULL>"]]
        );

        // Triggers fire only when FIRE_TRIGGERS is specified
        exec_all(
            &engine,
            "CREATE TABLE dbo.T5 (Id INT NOT NULL, Name VARCHAR(20) NULL, Val INT NULL);
             CREATE TABLE dbo.T5Log (Cnt INT);",
        );
        exec_all(
            &engine,
            "CREATE TRIGGER TR_T5 ON dbo.T5 AFTER INSERT AS BEGIN INSERT INTO dbo.T5Log SELECT COUNT(*) FROM inserted; END;",
        );
        exec_all(
            &engine,
            &format!("BULK INSERT dbo.T5 FROM '{bpath}' WITH (FIELDTERMINATOR = ',', ROWTERMINATOR = '\\n');"),
        );
        assert_eq!(
            query_strings(&engine, "SELECT COUNT(*) FROM dbo.T5Log;"),
            vec![vec!["0"]]
        );
        exec_all(
            &engine,
            &format!("BULK INSERT dbo.T5 FROM '{bpath}' WITH (FIELDTERMINATOR = ',', ROWTERMINATOR = '\\n', FIRE_TRIGGERS);"),
        );
        assert_eq!(
            query_strings(&engine, "SELECT Cnt FROM dbo.T5Log;"),
            vec![vec!["3"]]
        );

        // PK violation is atomic and always enforced (Msg 2627)
        exec_all(
            &engine,
            "CREATE TABLE dbo.T6 (Id INT PRIMARY KEY, Name VARCHAR(20) NULL, Val INT NULL);",
        );
        exec_all(
            &engine,
            &format!("BULK INSERT dbo.T6 FROM '{bpath}' WITH (FIELDTERMINATOR = ',', ROWTERMINATOR = '\\n');"),
        );
        let dup_stmts = parse_batch(&format!(
            "BULK INSERT dbo.T6 FROM '{bpath}' WITH (FIELDTERMINATOR = ',', ROWTERMINATOR = '\\n');"
        ))
        .unwrap();
        assert_eq!(engine.execute_batch_all_results(dup_stmts).unwrap_err().number(), 2627);
        assert_eq!(
            query_strings(&engine, "SELECT COUNT(*) FROM dbo.T6;"),
            vec![vec!["3"]]
        );
    }

    #[test]
    fn bulk_insert_missing_file_raises_uncatchable_msg_4860() {
        let engine = Engine::new();
        exec_all(&engine, "CREATE TABLE dbo.T7 (Id INT NOT NULL);");
        let stmts = parse_batch(
            "BEGIN TRY
                BULK INSERT dbo.T7 FROM '/tmp/definitely_missing_bulk_file_xyz.csv' WITH (FIELDTERMINATOR = ',');
             END TRY
             BEGIN CATCH
                SELECT 999 AS Caught;
             END CATCH;",
        )
        .unwrap();
        let err = engine.execute_batch_all_results(stmts).unwrap_err();
        assert_eq!(err.number(), 4860);
    }

    #[test]
    fn bulk_insert_widechar_and_utf8_bom() {
        let utf8_bom = write_temp(b"\xEF\xBB\xBF1,alpha\n2,beta\n");
        let mut utf16 = vec![0xFFu8, 0xFE];
        for u in "3,gamma\n4,delta\n".encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        let wide = write_temp(&utf16);

        let engine = Engine::new();
        exec_all(
            &engine,
            "CREATE TABLE dbo.T8 (Id INT NOT NULL, Name VARCHAR(20) NOT NULL);",
        );
        exec_all(
            &engine,
            &format!("BULK INSERT dbo.T8 FROM '{}' WITH (FIELDTERMINATOR = ',', ROWTERMINATOR = '\\n');", utf8_bom.path().to_str().unwrap()),
        );
        exec_all(
            &engine,
            &format!("BULK INSERT dbo.T8 FROM '{}' WITH (DATAFILETYPE = 'widechar', FIELDTERMINATOR = ',', ROWTERMINATOR = '\\n');", wide.path().to_str().unwrap()),
        );
        assert_eq!(
            query_strings(&engine, "SELECT Id, Name FROM dbo.T8 ORDER BY Id;"),
            vec![
                vec!["1", "alpha"],
                vec!["2", "beta"],
                vec!["3", "gamma"],
                vec!["4", "delta"],
            ]
        );
    }
}

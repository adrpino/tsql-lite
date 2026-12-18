//! Pure SQL Server-compatible T-SQL script exporter (`tsql-lite` -> SQL Server).
//!
//! Converts a [`DatabaseCatalogSnapshot`] and its [`StoredRow`] payloads into a
//! deterministic, `GO`-delimited T-SQL script runnable directly on SQL Server
//! (2016–2022), Azure SQL, `sqlcmd`, SSMS, or `tsql-lite`.

use std::collections::{HashMap, HashSet};

use chrono::Timelike;

use crate::ast::ReferentialAction;
use crate::catalog::metadata_registry::DatabaseCatalogSnapshot;
use crate::catalog::{IndexDef, TableDef};
use crate::executor::database_catalog::split_db_schema;
use crate::executor::tooling::formatting::format_expr;
use crate::storage::StoredRow;
use crate::types::{DataType, Value};

/// Windows-1252 (CP1252) mapping for bytes `0x80..=0x9F`.
/// Bytes `0x00..=0x7F` and `0xA0..=0xFF` map 1:1 to Unicode code points.
const CP1252_80_9F: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

/// Pure decoder for Windows-1252 (SQL Server default `SQL_Latin1_General_CP1_CI_AS` codepage)
/// bytes into UTF-8 [`String`].
pub(crate) fn decode_cp1252(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if (0x80..=0x9F).contains(&b) {
            out.push(CP1252_80_9F[(b - 0x80) as usize]);
        } else {
            out.push(b as char);
        }
    }
    out
}

/// Pure encoder from UTF-8 `&str` into Windows-1252 (CP1252) bytes.
/// Characters unrepresentable in CP1252 map to `b'?'` (matching SQL Server CP1252 conversion).
pub(crate) fn encode_cp1252(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for ch in s.chars() {
        let code = ch as u32;
        if code <= 0x7F || (0xA0..=0xFF).contains(&code) {
            out.push(code as u8);
        } else if let Some(idx) = CP1252_80_9F.iter().position(|&c| c == ch) {
            out.push((0x80 + idx) as u8);
        } else {
            out.push(b'?');
        }
    }
    out
}

/// Strip `tsql-lite`'s internal `<db>__<schema>` namespace prefix when present.
pub(crate) fn logical_schema_name(raw: &str) -> &str {
    split_db_schema(raw).1
}

/// Quote a SQL Server identifier using `[...]`, escaping embedded `]` as `]]`.
pub(crate) fn quote_ident(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

/// Returns true if a variable-length type represents SQL Server `MAX`.
pub(crate) fn is_max_length(ty: &DataType) -> bool {
    match ty {
        DataType::VarChar { max_len } | DataType::VarBinary { max_len } => {
            *max_len == 0 || *max_len == u16::MAX || *max_len > 8000
        }
        DataType::NVarChar { max_len } => {
            *max_len == 0 || *max_len == u16::MAX || *max_len > 4000
        }
        _ => false,
    }
}

/// Format a [`DataType`] into canonical SQL Server T-SQL syntax.
pub(crate) fn format_sql_data_type(ty: &DataType) -> String {
    match ty {
        DataType::Bit => "BIT".to_string(),
        DataType::TinyInt => "TINYINT".to_string(),
        DataType::SmallInt => "SMALLINT".to_string(),
        DataType::Int => "INT".to_string(),
        DataType::BigInt => "BIGINT".to_string(),
        DataType::Float => "FLOAT".to_string(),
        DataType::Decimal { precision, scale } => {
            let p = (*precision).clamp(1, 38);
            let s = (*scale).min(p);
            format!("DECIMAL({}, {})", p, s)
        }
        DataType::Money => "MONEY".to_string(),
        DataType::SmallMoney => "SMALLMONEY".to_string(),
        DataType::Char { len } => format!("CHAR({})", (*len).clamp(1, 8000)),
        DataType::VarChar { max_len } => {
            if is_max_length(ty) {
                "VARCHAR(MAX)".to_string()
            } else {
                format!("VARCHAR({})", max_len)
            }
        }
        DataType::NChar { len } => format!("NCHAR({})", (*len).clamp(1, 4000)),
        DataType::NVarChar { max_len } => {
            if is_max_length(ty) {
                "NVARCHAR(MAX)".to_string()
            } else {
                format!("NVARCHAR({})", max_len)
            }
        }
        DataType::Binary { len } => format!("BINARY({})", (*len).clamp(1, 8000)),
        DataType::VarBinary { max_len } => {
            if is_max_length(ty) {
                "VARBINARY(MAX)".to_string()
            } else {
                format!("VARBINARY({})", max_len)
            }
        }
        DataType::Vector { dimensions } => format!("VECTOR({})", dimensions),
        DataType::Date => "DATE".to_string(),
        DataType::Time => "TIME".to_string(),
        DataType::DateTime => "DATETIME".to_string(),
        DataType::DateTime2 => "DATETIME2".to_string(),
        DataType::SmallDateTime => "SMALLDATETIME".to_string(),
        DataType::DateTimeOffset => "DATETIMEOFFSET".to_string(),
        DataType::UniqueIdentifier => "UNIQUEIDENTIFIER".to_string(),
        DataType::SqlVariant => "SQL_VARIANT".to_string(),
        DataType::Xml => "XML".to_string(),
    }
}

/// Format a scaled decimal integer (`unscaled * 10^-scale`) with exact precision.
pub(crate) fn format_scaled_decimal(unscaled: i128, scale: u8) -> String {
    let neg = unscaled < 0;
    let abs = unscaled.unsigned_abs();
    let sign = if neg { "-" } else { "" };
    if scale == 0 {
        return format!("{}{}", sign, abs);
    }
    let scale_usize = scale as usize;
    let digits = abs.to_string();
    if digits.len() <= scale_usize {
        let zeros = "0".repeat(scale_usize - digits.len());
        format!("{}0.{}{}", sign, zeros, digits)
    } else {
        let split = digits.len() - scale_usize;
        format!("{}{}.{}", sign, &digits[..split], &digits[split..])
    }
}

/// Encode bytes as a SQL Server hex literal (`0x...`).
pub(crate) fn format_hex_literal(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("0x");
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Format a string literal safely for SQL Server, handling `'` escaping and
/// control characters (`\r`, `\n`, `\0`) via `NCHAR()`/`CHAR()` concatenation.
pub(crate) fn format_sql_string(s: &str, unicode: bool) -> String {
    let prefix = if unicode { "N" } else { "" };
    if !s.contains('\r') && !s.contains('\n') && !s.contains('\0') {
        return format!("{}'{}'", prefix, s.replace('\'', "''"));
    }
    let char_fn = if unicode { "NCHAR" } else { "CHAR" };
    let mut parts: Vec<String> = Vec::new();
    let mut buf = String::new();
    for ch in s.chars() {
        match ch {
            '\r' | '\n' | '\0' => {
                if !buf.is_empty() {
                    parts.push(format!("{}'{}'", prefix, buf.replace('\'', "''")));
                    buf.clear();
                }
                parts.push(format!("{}({})", char_fn, ch as u32));
            }
            _ => buf.push(ch),
        }
    }
    if !buf.is_empty() {
        parts.push(format!("{}'{}'", prefix, buf.replace('\'', "''")));
    }
    if parts.is_empty() {
        format!("{}''", prefix)
    } else {
        let needs_max_cast = parts.len() > 1
            && ((unicode && s.encode_utf16().count() > 4000) || (!unicode && s.len() > 8000));
        if needs_max_cast {
            let max_ty = if unicode {
                "NVARCHAR(MAX)"
            } else {
                "VARCHAR(MAX)"
            };
            parts[0] = format!("CAST({} AS {})", parts[0], max_ty);
        }
        parts.join(" + ")
    }
}

/// Format a [`Value`] as an unambiguous, locale-independent SQL Server T-SQL literal.
pub(crate) fn format_sql_literal(val: &Value, ty: &DataType) -> String {
    match val {
        Value::Null => "NULL".to_string(),
        Value::Bit(b) => if *b { "CAST(1 AS BIT)" } else { "CAST(0 AS BIT)" }.to_string(),
        Value::TinyInt(v) => v.to_string(),
        Value::SmallInt(v) => v.to_string(),
        Value::Int(v) => v.to_string(),
        Value::BigInt(v) => v.to_string(),
        Value::Float(bits) => {
            let f = f64::from_bits(*bits);
            if !f.is_finite() {
                "NULL".to_string()
            } else if f.abs() >= 1e15 || (f != 0.0 && f.abs() < 1e-6) {
                format!("CAST({:e} AS FLOAT)", f)
            } else {
                format!("CAST({} AS FLOAT)", f)
            }
        }
        Value::Decimal(unscaled, scale) => format_scaled_decimal(*unscaled, *scale),
        Value::Money(scaled) => format!("CAST({} AS MONEY)", format_scaled_decimal(*scaled, 4)),
        Value::SmallMoney(scaled) => format!(
            "CAST({} AS SMALLMONEY)",
            format_scaled_decimal(*scaled as i128, 4)
        ),
        Value::Char(s) | Value::VarChar(s) => {
            if matches!(ty, DataType::Xml) {
                format!("CAST({} AS XML)", format_sql_string(s, true))
            } else {
                format_sql_string(s, false)
            }
        }
        Value::NChar(s) | Value::NVarChar(s) => {
            if matches!(ty, DataType::Xml) {
                format!("CAST({} AS XML)", format_sql_string(s, true))
            } else {
                format_sql_string(s, true)
            }
        }
        Value::Binary(b) | Value::VarBinary(b) => format_hex_literal(b),
        Value::Vector(dims) => {
            let items: Vec<String> = dims
                .iter()
                .map(|bits| f32::from_bits(*bits).to_string())
                .collect();
            format!("CAST('[{}]' AS VECTOR({}))", items.join(","), dims.len())
        }
        Value::Date(d) => format!("CAST('{}' AS DATE)", d.format("%Y-%m-%d")),
        Value::Time(t) => format!(
            "CAST('{}{}' AS TIME)",
            t.format("%H:%M:%S"),
            format_frac_7(t.nanosecond())
        ),
        Value::DateTime(dt) => format!("CAST('{}' AS DATETIME)", dt.format("%Y-%m-%dT%H:%M:%S%.3f")),
        Value::DateTime2(dt) => format!(
            "CAST('{}{}' AS DATETIME2)",
            dt.format("%Y-%m-%dT%H:%M:%S"),
            format_frac_7(dt.nanosecond())
        ),
        Value::SmallDateTime(dt) => {
            format!("CAST('{}' AS SMALLDATETIME)", dt.format("%Y-%m-%dT%H:%M:00"))
        }
        Value::DateTimeOffset(s) => {
            format!("CAST('{}' AS DATETIMEOFFSET)", s.replace('\'', "''"))
        }
        Value::UniqueIdentifier(u) => format!("CAST('{}' AS UNIQUEIDENTIFIER)", u),
        Value::SqlVariant(inner) => format_sql_literal(inner, ty),
    }
}

/// Format fractional seconds at SQL Server's maximum 7-digit (100ns) precision,
/// omitting trailing zeros so `TIME`/`DATETIME2`/`DATETIMEOFFSET` never exceed scale 7.
pub(crate) fn format_frac_7(nanos: u32) -> String {
    let ticks_100ns = (nanos % 1_000_000_000) / 100;
    if ticks_100ns == 0 {
        return String::new();
    }
    let full = format!("{:07}", ticks_100ns);
    format!(".{}", full.trim_end_matches('0'))
}

/// Format a [`ReferentialAction`] into SQL Server FK action syntax.
pub(crate) fn format_referential_action(action: &ReferentialAction) -> &'static str {
    match action {
        ReferentialAction::NoAction => "NO ACTION",
        ReferentialAction::Cascade => "CASCADE",
        ReferentialAction::SetNull => "SET NULL",
        ReferentialAction::SetDefault => "SET DEFAULT",
    }
}

/// Returns true if a schema name is a SQL Server built-in schema that should not be recreated.
pub(crate) fn is_builtin_schema(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "dbo"
            | "guest"
            | "information_schema"
            | "sys"
            | "db_owner"
            | "db_accessadmin"
            | "db_securityadmin"
            | "db_ddladmin"
            | "db_backupoperator"
            | "db_datareader"
            | "db_datawriter"
            | "db_denydatareader"
            | "db_denydatawriter"
    )
}

/// Format a `CREATE TABLE` DDL statement (columns, PK, UNIQUE, DEFAULT, CHECK).
/// Foreign keys are emitted separately after data inserts to avoid cycle/order issues.
pub(crate) fn format_create_table_ddl(table: &TableDef) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut pk_cols: Vec<String> = Vec::new();

    for col in &table.columns {
        if col.primary_key {
            pk_cols.push(quote_ident(&col.name));
        }

        if let Some(ref expr) = col.computed_expr {
            lines.push(format!("    {} AS ({})", quote_ident(&col.name), format_expr(expr)));
            continue;
        }

        let type_sql = if col.is_rowversion {
            "ROWVERSION".to_string()
        } else {
            format_sql_data_type(&col.data_type)
        };
        let mut def = format!("    {} {}", quote_ident(&col.name), type_sql);
        if let Some(ref ident) = col.identity {
            def.push_str(&format!(" IDENTITY({}, {})", ident.seed, ident.increment));
        }
        if col.nullable && !col.primary_key {
            def.push_str(" NULL");
        } else {
            def.push_str(" NOT NULL");
        }
        if let Some(ref expr) = col.default {
            if let Some(ref cname) = col.default_constraint_name {
                def.push_str(&format!(" CONSTRAINT {} DEFAULT ({})", quote_ident(cname), format_expr(expr)));
            } else {
                def.push_str(&format!(" DEFAULT ({})", format_expr(expr)));
            }
        }
        if let Some(ref expr) = col.check {
            if let Some(ref cname) = col.check_constraint_name {
                def.push_str(&format!(" CONSTRAINT {} CHECK ({})", quote_ident(cname), format_expr(expr)));
            } else {
                def.push_str(&format!(" CHECK ({})", format_expr(expr)));
            }
        }
        if col.unique && !col.primary_key {
            def.push_str(" UNIQUE");
        }
        lines.push(def);
    }

    let schema = logical_schema_name(&table.schema_name);
    if !pk_cols.is_empty() {
        let pk_name = format!("PK_{}_{}", schema, table.name);
        lines.push(format!(
            "    CONSTRAINT {} PRIMARY KEY ({})",
            quote_ident(&pk_name),
            pk_cols.join(", ")
        ));
    }

    for (idx, uq) in table.unique_constraints.iter().enumerate() {
        if uq.columns.is_empty() {
            continue;
        }
        let uq_name = uq
            .name
            .clone()
            .unwrap_or_else(|| format!("UQ_{}_{}_{}", schema, table.name, idx + 1));
        let cols: Vec<String> = uq.columns.iter().map(|c| quote_ident(c)).collect();
        lines.push(format!(
            "    CONSTRAINT {} UNIQUE ({})",
            quote_ident(&uq_name),
            cols.join(", ")
        ));
    }

    for chk in &table.check_constraints {
        lines.push(format!(
            "    CONSTRAINT {} CHECK ({})",
            quote_ident(&chk.name),
            format_expr(&chk.expr)
        ));
    }

    format!(
        "CREATE TABLE {}.{} (\n{}\n);",
        quote_ident(schema),
        quote_ident(&table.name),
        lines.join(",\n")
    )
}

/// Format `INSERT INTO` statements for a table's rows, wrapping identity tables
/// in `SET IDENTITY_INSERT ... ON/OFF` and skipping computed columns.
pub(crate) fn format_table_inserts(table: &TableDef, rows: &[StoredRow]) -> String {
    let active_rows: Vec<&StoredRow> = rows.iter().filter(|r| !r.deleted).collect();
    if active_rows.is_empty() {
        return String::new();
    }

    let insertable_indices: Vec<usize> = table
        .columns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.computed_expr.is_none() && !c.is_rowversion)
        .map(|(i, _)| i)
        .collect();
    if insertable_indices.is_empty() {
        return String::new();
    }

    let full_table = format!(
        "{}.{}",
        quote_ident(logical_schema_name(&table.schema_name)),
        quote_ident(&table.name)
    );
    let col_list: Vec<String> = insertable_indices
        .iter()
        .map(|&i| quote_ident(&table.columns[i].name))
        .collect();
    let col_list_str = col_list.join(", ");
    let has_identity = insertable_indices
        .iter()
        .any(|&i| table.columns[i].identity.is_some());

    let mut out = String::new();
    if has_identity {
        out.push_str(&format!("SET IDENTITY_INSERT {} ON;\n", full_table));
    }

    for row in active_rows {
        let vals: Vec<String> = insertable_indices
            .iter()
            .map(|&i| {
                let val = row.values.get(i).unwrap_or(&Value::Null);
                format_sql_literal(val, &table.columns[i].data_type)
            })
            .collect();
        out.push_str(&format!(
            "INSERT INTO {} ({}) VALUES ({});\n",
            full_table,
            col_list_str,
            vals.join(", ")
        ));
    }

    if has_identity {
        out.push_str(&format!("SET IDENTITY_INSERT {} OFF;\n", full_table));
    }
    out
}

/// Format `ALTER TABLE ... ADD CONSTRAINT ... FOREIGN KEY` statements for a table.
pub(crate) fn format_foreign_keys_ddl(table: &TableDef) -> Vec<String> {
    let mut stmts = Vec::new();
    let full_table = format!(
        "{}.{}",
        quote_ident(logical_schema_name(&table.schema_name)),
        quote_ident(&table.name)
    );

    for fk in &table.foreign_keys {
        let cols: Vec<String> = fk.columns.iter().map(|c| quote_ident(c)).collect();
        let ref_schema = fk
            .referenced_table
            .schema
            .as_deref()
            .map(logical_schema_name)
            .unwrap_or("dbo");
        let ref_table = format!(
            "{}.{}",
            quote_ident(ref_schema),
            quote_ident(&fk.referenced_table.name)
        );
        let ref_cols: Vec<String> = fk
            .referenced_columns
            .iter()
            .map(|c| quote_ident(c))
            .collect();
        let mut stmt = format!(
            "ALTER TABLE {} ADD CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
            full_table,
            quote_ident(&fk.name),
            cols.join(", "),
            ref_table,
            ref_cols.join(", ")
        );
        if !matches!(fk.on_delete, ReferentialAction::NoAction) {
            stmt.push_str(&format!(" ON DELETE {}", format_referential_action(&fk.on_delete)));
        }
        if !matches!(fk.on_update, ReferentialAction::NoAction) {
            stmt.push_str(&format!(" ON UPDATE {}", format_referential_action(&fk.on_update)));
        }
        stmt.push(';');
        stmts.push(stmt);
    }

    stmts
}

/// Format a `CREATE INDEX` statement for a secondary index on `table`.
pub(crate) fn format_index_ddl(index: &IndexDef, table: &TableDef) -> Option<String> {
    if index.column_ids.is_empty() {
        return None;
    }
    let mut cols: Vec<String> = Vec::new();
    for &cid in &index.column_ids {
        let col = table.columns.iter().find(|c| c.id == cid)?;
        cols.push(quote_ident(&col.name));
    }
    let unique = if index.is_unique { "UNIQUE " } else { "" };
    let clustered = if index.is_clustered {
        "CLUSTERED "
    } else {
        "NONCLUSTERED "
    };
    let mut stmt = format!(
        "CREATE {}{}INDEX {} ON {}.{} ({})",
        unique,
        clustered,
        quote_ident(&index.name),
        quote_ident(logical_schema_name(&table.schema_name)),
        quote_ident(&table.name),
        cols.join(", ")
    );
    if let Some(ref filter) = index.filter_predicate {
        stmt.push_str(&format!(" WHERE {}", format_expr(filter)));
    }
    stmt.push(';');
    Some(stmt)
}

/// Export a complete [`DatabaseCatalogSnapshot`] and its rows as a SQL Server-compatible,
/// `GO`-delimited T-SQL script.
pub(crate) fn export_database_to_tsql(
    snapshot: &DatabaseCatalogSnapshot,
    table_rows: &HashMap<u32, Vec<StoredRow>>,
) -> String {
    let mut batches: Vec<String> = Vec::new();

    // 1. Custom schemas (each CREATE SCHEMA must be its own batch in SQL Server).
    let mut schemas: Vec<String> = Vec::new();
    let mut seen_schemas: HashSet<String> = HashSet::new();
    for s in &snapshot.schemas {
        let logical = logical_schema_name(s);
        let key = logical.to_ascii_lowercase();
        if !is_builtin_schema(logical) && seen_schemas.insert(key) {
            schemas.push(logical.to_string());
        }
    }
    for t in &snapshot.tables {
        let logical = logical_schema_name(&t.schema_name);
        let key = logical.to_ascii_lowercase();
        if !is_builtin_schema(logical) && seen_schemas.insert(key) {
            schemas.push(logical.to_string());
        }
    }
    schemas.sort_by_key(|a| a.to_ascii_lowercase());
    for s in schemas {
        batches.push(format!("CREATE SCHEMA {};", quote_ident(&s)));
    }

    // 2. Tables sorted deterministically by (schema, name).
    let mut tables: Vec<&TableDef> = snapshot.tables.iter().collect();
    tables.sort_by(|a, b| {
        a.schema_name
            .to_ascii_lowercase()
            .cmp(&b.schema_name.to_ascii_lowercase())
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });

    if !tables.is_empty() {
        let mut ddl_batch = String::new();
        for tbl in &tables {
            ddl_batch.push_str(&format_create_table_ddl(tbl));
            ddl_batch.push('\n');
        }
        batches.push(ddl_batch.trim_end().to_string());
    }

    // 3. Table data inserts.
    for tbl in &tables {
        if let Some(rows) = table_rows.get(&tbl.id) {
            let ins = format_table_inserts(tbl, rows);
            if !ins.is_empty() {
                batches.push(ins.trim_end().to_string());
            }
        }
    }

    // 4. Foreign keys (after data load).
    let mut fk_stmts: Vec<String> = Vec::new();
    for tbl in &tables {
        fk_stmts.extend(format_foreign_keys_ddl(tbl));
    }
    if !fk_stmts.is_empty() {
        batches.push(fk_stmts.join("\n"));
    }

    // 5. Secondary indexes (skipping auto-created PK indexes matching PK columns).
    let table_by_id: HashMap<u32, &TableDef> = tables.iter().map(|&t| (t.id, t)).collect();
    let mut idx_stmts: Vec<String> = Vec::new();
    let mut indexes: Vec<&IndexDef> = snapshot.indexes.iter().collect();
    indexes.sort_by_key(|a| a.name.to_ascii_lowercase());
    for idx in indexes {
        if let Some(&tbl) = table_by_id.get(&idx.table_id) {
            let pk_ids: Vec<u32> = tbl
                .columns
                .iter()
                .filter(|c| c.primary_key)
                .map(|c| c.id)
                .collect();
            if idx.is_unique && !pk_ids.is_empty() && idx.column_ids == pk_ids {
                continue;
            }
            if let Some(ddl) = format_index_ddl(idx, tbl) {
                idx_stmts.push(ddl);
            }
        }
    }
    if !idx_stmts.is_empty() {
        batches.push(idx_stmts.join("\n"));
    }

    // 6. Views (each CREATE VIEW must be the first statement of its own batch in SQL Server).
    let mut views: Vec<_> = snapshot.views.iter().collect();
    views.sort_by(|a, b| {
        a.schema
            .to_ascii_lowercase()
            .cmp(&b.schema.to_ascii_lowercase())
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    for v in views {
        let def = v.definition_sql.trim();
        if !def.is_empty() {
            batches.push(def.to_string());
        }
    }

    // 7. Routines (procedures & functions, each in its own batch).
    let mut routines: Vec<_> = snapshot.routines.iter().collect();
    routines.sort_by(|a, b| {
        a.schema
            .to_ascii_lowercase()
            .cmp(&b.schema.to_ascii_lowercase())
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    for r in routines {
        let def = r.definition_sql.trim();
        if !def.is_empty() {
            batches.push(def.to_string());
        }
    }

    let mut out = format!(
        "-- Exported from tsql-lite database {}\nSET ANSI_NULLS ON;\nSET QUOTED_IDENTIFIER ON;\nGO\n",
        quote_ident(&snapshot.source_database)
    );
    for batch in batches {
        out.push_str(&batch);
        out.push_str("\nGO\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ColumnDef, IdentityDef};
    use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
    use uuid::Uuid;

    fn sample_col(id: u32, name: &str, data_type: DataType, nullable: bool) -> ColumnDef {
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
    fn quote_ident_escapes_closing_bracket() {
        assert_eq!(quote_ident("Users"), "[Users]");
        assert_eq!(quote_ident("a]b"), "[a]]b]");
    }

    #[test]
    fn format_sql_data_type_handles_max_and_all_scalars() {
        assert_eq!(format_sql_data_type(&DataType::VarChar { max_len: 0 }), "VARCHAR(MAX)");
        assert_eq!(format_sql_data_type(&DataType::NVarChar { max_len: u16::MAX }), "NVARCHAR(MAX)");
        assert_eq!(format_sql_data_type(&DataType::VarBinary { max_len: u16::MAX }), "VARBINARY(MAX)");
        assert_eq!(format_sql_data_type(&DataType::NVarChar { max_len: 100 }), "NVARCHAR(100)");
        assert_eq!(
            format_sql_data_type(&DataType::Decimal { precision: 18, scale: 4 }),
            "DECIMAL(18, 4)"
        );
        assert_eq!(format_sql_data_type(&DataType::Money), "MONEY");
        assert_eq!(format_sql_data_type(&DataType::DateTime2), "DATETIME2");
        assert_eq!(format_sql_data_type(&DataType::UniqueIdentifier), "UNIQUEIDENTIFIER");
    }

    #[test]
    fn format_scaled_decimal_handles_negatives_and_leading_zeros() {
        assert_eq!(format_scaled_decimal(12345, 2), "123.45");
        assert_eq!(format_scaled_decimal(-5, 4), "-0.0005");
        assert_eq!(format_scaled_decimal(0, 2), "0.00");
        assert_eq!(format_scaled_decimal(42, 0), "42");
    }

    #[test]
    fn format_sql_literal_escapes_strings_newlines_and_types() {
        assert_eq!(
            format_sql_literal(&Value::NVarChar("O'Brien".into()), &DataType::NVarChar { max_len: 50 }),
            "N'O''Brien'"
        );
        assert_eq!(
            format_sql_literal(&Value::NVarChar("a\nb".into()), &DataType::NVarChar { max_len: 50 }),
            "N'a' + NCHAR(10) + N'b'"
        );
        assert_eq!(
            format_sql_literal(&Value::VarBinary(vec![0xDE, 0xAD, 0xBE, 0xEF]), &DataType::VarBinary { max_len: 16 }),
            "0xDEADBEEF"
        );
        let d = NaiveDate::from_ymd_opt(2025, 6, 15).unwrap();
        let t = NaiveTime::from_hms_milli_opt(14, 30, 5, 123).unwrap();
        assert_eq!(
            format_sql_literal(&Value::DateTime(NaiveDateTime::new(d, t)), &DataType::DateTime),
            "CAST('2025-06-15T14:30:05.123' AS DATETIME)"
        );
        let u = Uuid::parse_str("12345678-1234-5678-1234-567812345678").unwrap();
        assert_eq!(
            format_sql_literal(&Value::UniqueIdentifier(u), &DataType::UniqueIdentifier),
            "CAST('12345678-1234-5678-1234-567812345678' AS UNIQUEIDENTIFIER)"
        );
    }

    #[test]
    fn format_table_inserts_wraps_identity_columns() {
        let mut id_col = sample_col(1, "Id", DataType::Int, false);
        id_col.primary_key = true;
        id_col.identity = Some(IdentityDef::new(1, 1));
        let name_col = sample_col(2, "Name", DataType::NVarChar { max_len: 50 }, false);

        let table = TableDef {
            id: 10,
            schema_id: 1,
            schema_name: "sales".to_string(),
            name: "Customers".to_string(),
            columns: vec![id_col, name_col],
            check_constraints: vec![],
            foreign_keys: vec![],
            unique_constraints: vec![],
        };

        let rows = vec![StoredRow {
            deleted: false,
            values: vec![Value::Int(42), Value::NVarChar("Alice".into())],
        }];

        let ddl = format_create_table_ddl(&table);
        assert!(ddl.contains("CREATE TABLE [sales].[Customers]"));
        assert!(ddl.contains("[Id] INT IDENTITY(1, 1) NOT NULL"));
        assert!(ddl.contains("CONSTRAINT [PK_sales_Customers] PRIMARY KEY ([Id])"));

        let ins = format_table_inserts(&table, &rows);
        assert!(ins.contains("SET IDENTITY_INSERT [sales].[Customers] ON;"));
        assert!(ins.contains("INSERT INTO [sales].[Customers] ([Id], [Name]) VALUES (42, N'Alice');"));
        assert!(ins.contains("SET IDENTITY_INSERT [sales].[Customers] OFF;"));
    }

    #[test]
    fn format_time_and_datetime2_caps_fractional_seconds_at_7_digits() {
        let d = NaiveDate::from_ymd_opt(2026, 4, 16).unwrap();
        let t = NaiveTime::from_hms_nano_opt(14, 35, 22, 123_456_700).unwrap();
        assert_eq!(
            format_sql_literal(&Value::Time(t), &DataType::Time),
            "CAST('14:35:22.1234567' AS TIME)"
        );
        assert_eq!(
            format_sql_literal(&Value::DateTime2(NaiveDateTime::new(d, t)), &DataType::DateTime2),
            "CAST('2026-04-16T14:35:22.1234567' AS DATETIME2)"
        );
        let t_exact = NaiveTime::from_hms_opt(8, 0, 0).unwrap();
        assert_eq!(
            format_sql_literal(&Value::Time(t_exact), &DataType::Time),
            "CAST('08:00:00' AS TIME)"
        );
    }

    #[test]
    fn cp1252_roundtrips_ascii_latin1_and_80_9f_punctuation_and_replaces_unmappable() {
        let raw = vec![
            b'c', b'a', b'f', 0xE9, b' ', 0x80, b'1', b'0', b'0', b' ', 0x97, b' ', b'n', b'a',
            0xEF, b'v', b'e', b' ', 0x93, 0x8C, 0x99, 0x94,
        ];
        let decoded = decode_cp1252(&raw);
        assert_eq!(decoded, "café €100 — naïve “Œ™”");
        assert_eq!(encode_cp1252(&decoded), raw);

        // Characters outside CP1252 map to '?'
        assert_eq!(encode_cp1252("A🚀日本B"), b"A???B");
    }
}

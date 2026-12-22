use std::cmp::Ordering;
use std::collections::HashSet;

use crate::catalog::{Catalog, ColumnDef, TableDef};
use crate::error::DbError;
use crate::storage::{Storage, StoredRow};
use crate::types::{DataType, Value};

use super::super::super::clock::Clock;
use super::super::super::context::ExecutionContext;
use super::super::super::evaluator::eval_expr_to_type_constant;
use super::super::super::value_ops::{compare_values, SqlHashKey};
use super::padding::{apply_ansi_padding, enforce_string_length};

enum FkKeySet {
    Single(HashSet<SqlHashKey>),
    Multi(HashSet<Vec<SqlHashKey>>),
}

impl FkKeySet {
    fn new(arity: usize) -> Self {
        if arity == 1 {
            Self::Single(HashSet::new())
        } else {
            Self::Multi(HashSet::new())
        }
    }

    fn insert_row(&mut self, row: &StoredRow, cols: &[usize]) {
        match self {
            Self::Single(set) => {
                let v = &row.values[cols[0]];
                if !v.is_null() {
                    set.insert(SqlHashKey::from_value(v));
                }
            }
            Self::Multi(set) => {
                if cols.iter().all(|&ci| !row.values[ci].is_null()) {
                    let tuple = cols
                        .iter()
                        .map(|&ci| SqlHashKey::from_value(&row.values[ci]))
                        .collect();
                    set.insert(tuple);
                }
            }
        }
    }

    fn contains_row(&self, row: &StoredRow, cols: &[usize]) -> bool {
        match self {
            Self::Single(set) => set.contains(&SqlHashKey::from_value(&row.values[cols[0]])),
            Self::Multi(set) => {
                let tuple: Vec<SqlHashKey> = cols
                    .iter()
                    .map(|&ci| SqlHashKey::from_value(&row.values[ci]))
                    .collect();
                set.contains(&tuple)
            }
        }
    }
}

fn resolve_col_indices(table: &TableDef, names: &[String]) -> Result<Vec<usize>, DbError> {
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let idx = table
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| DbError::column_not_found(name))?;
        out.push(idx);
    }
    Ok(out)
}

fn types_hash_compatible(a: &DataType, b: &DataType) -> bool {
    if matches!(a, DataType::SqlVariant) || matches!(b, DataType::SqlVariant) {
        return false;
    }
    let is_float = |t: &DataType| matches!(t, DataType::Float);
    is_float(a) == is_float(b)
}

fn row_matches_values(row: &StoredRow, cols: &[usize], target: &[Value]) -> bool {
    cols.iter()
        .zip(target.iter())
        .all(|(&ci, tv)| compare_values(&row.values[ci], tv) == Ordering::Equal)
}

fn row_matches_row_cols(
    a: &StoredRow,
    a_cols: &[usize],
    b: &StoredRow,
    b_cols: &[usize],
) -> bool {
    a_cols
        .iter()
        .zip(b_cols.iter())
        .all(|(&ai, &bi)| compare_values(&a.values[ai], &b.values[bi]) == Ordering::Equal)
}

fn eval_fk_default_value(
    table: &TableDef,
    col: &ColumnDef,
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if let Some(default_expr) = &col.default {
        let mut val =
            eval_expr_to_type_constant(default_expr, &col.data_type, ctx, catalog, storage, clock)?;
        apply_ansi_padding(&mut val, &col.data_type, col.ansi_padding_on);
        enforce_string_length(&col.data_type, &val, &col.name)?;
        if val.is_null() && !col.nullable {
            return Err(DbError::Execution(format!(
                "Cannot insert the value NULL into column '{}', table '{}.{}'; column does not allow nulls. UPDATE fails.",
                col.name,
                table.schema_or_dbo(),
                table.name
            )));
        }
        Ok(val)
    } else if col.nullable {
        Ok(Value::Null)
    } else {
        Err(DbError::Execution(format!(
            "Cannot insert the value NULL into column '{}', table '{}.{}'; column does not allow nulls. UPDATE fails.",
            col.name,
            table.schema_or_dbo(),
            table.name
        )))
    }
}

fn parent_key_exists(
    storage: &dyn Storage,
    parent_table_id: u32,
    ref_cols: &[usize],
    key_vals: &[Value],
    excluded_indices: Option<&HashSet<usize>>,
    replaced_row: Option<(usize, &StoredRow)>,
) -> Result<bool, DbError> {
    if let Some(slice) = storage.get_table_slice(parent_table_id) {
        for (i, row) in slice.iter().enumerate() {
            if excluded_indices.is_some_and(|ex| ex.contains(&i)) {
                continue;
            }
            let effective: &StoredRow = match replaced_row {
                Some((rep_idx, rep_row)) if rep_idx == i => rep_row,
                _ => row.as_ref(),
            };
            if effective.deleted {
                continue;
            }
            if row_matches_values(effective, ref_cols, key_vals) {
                return Ok(true);
            }
        }
        return Ok(false);
    }

    for (i, row) in storage.scan_rows(parent_table_id)?.enumerate() {
        let row = row?;
        if excluded_indices.is_some_and(|ex| ex.contains(&i)) {
            continue;
        }
        let effective: &StoredRow = match replaced_row {
            Some((rep_idx, rep_row)) if rep_idx == i => rep_row,
            _ => &row,
        };
        if effective.deleted {
            continue;
        }
        if row_matches_values(effective, ref_cols, key_vals) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
/// A child-table mutation generated by incoming FK referential actions (`CASCADE`,
/// `SET NULL`, `SET DEFAULT`). Callers collect all staged writes during validation and
/// apply them only after every check in the statement passes.
#[derive(Debug, Clone)]
pub(crate) enum StagedChildWrite {
    Update(u32, usize, StoredRow),
    Delete(u32, usize),
}

pub(crate) fn apply_staged_child_writes(
    storage: &mut dyn Storage,
    writes: Vec<StagedChildWrite>,
) -> Result<(), DbError> {
    for write in writes {
        match write {
            StagedChildWrite::Update(table_id, idx, row) => {
                storage.update_row(table_id, idx, row)?;
            }
            StagedChildWrite::Delete(table_id, idx) => {
                storage.delete_row(table_id, idx)?;
            }
        }
    }
    Ok(())
}

/// Validates incoming FK constraints for a batch `DELETE` without mutating any child table,
/// returning all `CASCADE` / `SET NULL` / `SET DEFAULT` child writes to apply atomically.
/// When `skip_self_ref` is true (e.g. `MERGE`), self-referencing FKs are skipped because the
/// caller validates them against the complete post-statement rowset.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_foreign_keys_on_delete_batch(
    table: &TableDef,
    catalog: &mut dyn Catalog,
    storage: &mut dyn Storage,
    deleted_rows: &[StoredRow],
    deleted_indices: &HashSet<usize>,
    skip_self_ref: bool,
    ctx: &mut ExecutionContext<'_>,
    clock: &dyn Clock,
) -> Result<Vec<StagedChildWrite>, DbError> {
    let mut staged = Vec::new();
    if deleted_rows.is_empty() {
        return Ok(staged);
    }
    let tables = catalog.get_tables();
    for other_table in tables {
        if skip_self_ref && other_table.id == table.id {
            continue;
        }
        for fk in &other_table.foreign_keys {
            if !fk.enabled {
                continue;
            }
            if !(fk
                .referenced_table
                .schema_or_dbo()
                .eq_ignore_ascii_case(table.schema_or_dbo())
                && fk.referenced_table.name.eq_ignore_ascii_case(&table.name))
            {
                continue;
            }

            let ref_col_indices = resolve_col_indices(table, &fk.referenced_columns)?;
            let col_indices = resolve_col_indices(other_table, &fk.columns)?;
            let can_hash = col_indices
                .iter()
                .zip(ref_col_indices.iter())
                .all(|(&ci, &rci)| {
                    types_hash_compatible(
                        &other_table.columns[ci].data_type,
                        &table.columns[rci].data_type,
                    )
                });
            let mut deleted_keys = FkKeySet::new(ref_col_indices.len());
            if can_hash {
                for del_row in deleted_rows {
                    deleted_keys.insert_row(del_row, &ref_col_indices);
                }
            }

            let mut matching_indices: Vec<usize> = Vec::new();
            let check_child = |child_row: &StoredRow| -> bool {
                if child_row.deleted {
                    return false;
                }
                if col_indices.iter().any(|&ci| child_row.values[ci].is_null()) {
                    return false;
                }
                if can_hash {
                    deleted_keys.contains_row(child_row, &col_indices)
                } else {
                    deleted_rows.iter().any(|del_row| {
                        row_matches_row_cols(child_row, &col_indices, del_row, &ref_col_indices)
                    })
                }
            };

            if let Some(slice) = storage.get_table_slice(other_table.id) {
                for (idx, other_row) in slice.iter().enumerate() {
                    if other_table.id == table.id && deleted_indices.contains(&idx) {
                        continue;
                    }
                    if check_child(other_row) {
                        matching_indices.push(idx);
                    }
                }
            } else {
                for (idx, other_row) in storage.scan_rows(other_table.id)?.enumerate() {
                    let other_row = other_row?;
                    if other_table.id == table.id && deleted_indices.contains(&idx) {
                        continue;
                    }
                    if check_child(&other_row) {
                        matching_indices.push(idx);
                    }
                }
            }

            if matching_indices.is_empty() {
                continue;
            }

            match fk.on_delete {
                crate::ast::ReferentialAction::NoAction => {
                    return Err(DbError::Execution(format!(
                        "The DELETE statement conflicted with the REFERENCE constraint \"{}\". The conflict occurred in database \"master\", table \"{}.{}\", column '{}'.",
                        fk.name,
                        other_table.schema_or_dbo(),
                        other_table.name,
                        fk.columns[0]
                    )));
                }
                crate::ast::ReferentialAction::Cascade => {
                    for idx in matching_indices {
                        staged.push(StagedChildWrite::Delete(other_table.id, idx));
                    }
                }
                crate::ast::ReferentialAction::SetNull => {
                    for &ci in &col_indices {
                        if !other_table.columns[ci].nullable {
                            return Err(DbError::Execution(format!(
                                "Cannot insert the value NULL into column '{}', table '{}.{}'; column does not allow nulls. UPDATE fails.",
                                other_table.columns[ci].name,
                                other_table.schema_or_dbo(),
                                other_table.name
                            )));
                        }
                    }
                    for idx in matching_indices {
                        if let Some(mut new_row) = storage.get_row(other_table.id, idx)? {
                            for &ci in &col_indices {
                                new_row.values[ci] = Value::Null;
                            }
                            staged.push(StagedChildWrite::Update(other_table.id, idx, new_row));
                        }
                    }
                }
                crate::ast::ReferentialAction::SetDefault => {
                    let mut default_vals = Vec::with_capacity(col_indices.len());
                    for &ci in &col_indices {
                        default_vals.push(eval_fk_default_value(
                            other_table,
                            &other_table.columns[ci],
                            ctx,
                            catalog,
                            storage,
                            clock,
                        )?);
                    }
                    let any_null = default_vals.iter().any(|v| v.is_null());
                    if !any_null
                        && !parent_key_exists(
                            storage,
                            table.id,
                            &ref_col_indices,
                            &default_vals,
                            Some(deleted_indices),
                            None,
                        )?
                    {
                        return Err(DbError::Execution(format!(
                            "The DELETE statement conflicted with the REFERENCE constraint \"{}\". The conflict occurred in database \"master\", table \"{}.{}\", column '{}'.",
                            fk.name,
                            other_table.schema_or_dbo(),
                            other_table.name,
                            fk.columns[0]
                        )));
                    }
                    for idx in matching_indices {
                        if let Some(mut new_row) = storage.get_row(other_table.id, idx)? {
                            for (&ci, val) in col_indices.iter().zip(default_vals.iter()) {
                                new_row.values[ci] = val.clone();
                            }
                            staged.push(StagedChildWrite::Update(other_table.id, idx, new_row));
                        }
                    }
                }
            }
        }
    }
    Ok(staged)
}

pub(crate) struct IncomingForeignKey {
    other_table_id: u32,
    other_schema: String,
    other_name: String,
    fk_name: String,
    first_col: String,
    on_update: crate::ast::ReferentialAction,
    col_indices: Vec<usize>,
    ref_col_indices: Vec<usize>,
}

/// Resolves all enabled foreign keys across the catalog that reference `table`.
/// Run once per `UPDATE` statement to avoid scanning every catalog table per row.
pub(crate) fn collect_incoming_foreign_keys(
    table: &TableDef,
    catalog: &dyn Catalog,
) -> Result<Vec<IncomingForeignKey>, DbError> {
    let mut incoming = Vec::new();
    for other_table in catalog.get_tables() {
        for fk in &other_table.foreign_keys {
            if !fk.enabled {
                continue;
            }
            if !(fk
                .referenced_table
                .schema_or_dbo()
                .eq_ignore_ascii_case(table.schema_or_dbo())
                && fk.referenced_table.name.eq_ignore_ascii_case(&table.name))
            {
                continue;
            }
            let ref_col_indices = resolve_col_indices(table, &fk.referenced_columns)?;
            let col_indices = resolve_col_indices(other_table, &fk.columns)?;
            incoming.push(IncomingForeignKey {
                other_table_id: other_table.id,
                other_schema: other_table.schema_or_dbo().to_string(),
                other_name: other_table.name.clone(),
                fk_name: fk.name.clone(),
                first_col: fk.columns[0].clone(),
                on_update: fk.on_update,
                col_indices,
                ref_col_indices,
            });
        }
    }
    Ok(incoming)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_foreign_keys_on_update_with_plan(
    table: &TableDef,
    incoming_fks: &[IncomingForeignKey],
    catalog: &mut dyn Catalog,
    storage: &mut dyn Storage,
    old_row: &StoredRow,
    new_row: &StoredRow,
    updated_idx: usize,
    ctx: &mut ExecutionContext<'_>,
    clock: &dyn Clock,
) -> Result<Vec<StagedChildWrite>, DbError> {
    let mut staged_child_writes: Vec<StagedChildWrite> = Vec::new();
    for entry in incoming_fks {
        // Skip child table scan entirely if none of the referenced parent columns changed.
        if entry.ref_col_indices.iter().all(|&rci| {
            compare_values(&old_row.values[rci], &new_row.values[rci]) == Ordering::Equal
        }) {
            continue;
        }

        let mut matching_indices: Vec<usize> = Vec::new();
        let check_child = |other_row: &StoredRow| -> bool {
            if other_row.deleted {
                return false;
            }
            if entry
                .col_indices
                .iter()
                .any(|&ci| other_row.values[ci].is_null())
            {
                return false;
            }
            row_matches_row_cols(other_row, &entry.col_indices, old_row, &entry.ref_col_indices)
                && !row_matches_row_cols(
                    other_row,
                    &entry.col_indices,
                    new_row,
                    &entry.ref_col_indices,
                )
        };

        if let Some(slice) = storage.get_table_slice(entry.other_table_id) {
            for (idx, other_row) in slice.iter().enumerate() {
                if check_child(other_row) {
                    matching_indices.push(idx);
                }
            }
        } else {
            for (idx, other_row) in storage.scan_rows(entry.other_table_id)?.enumerate() {
                let other_row = other_row?;
                if check_child(&other_row) {
                    matching_indices.push(idx);
                }
            }
        }

        if matching_indices.is_empty() {
            continue;
        }

        match entry.on_update {
            crate::ast::ReferentialAction::NoAction => {
                return Err(DbError::Execution(format!(
                    "The UPDATE statement conflicted with the REFERENCE constraint \"{}\". The conflict occurred in database \"master\", table \"{}.{}\", column '{}'.",
                    entry.fk_name,
                    entry.other_schema,
                    entry.other_name,
                    entry.first_col
                )));
            }
            crate::ast::ReferentialAction::Cascade => {
                for idx in matching_indices {
                    if let Some(mut updated_row) = storage.get_row(entry.other_table_id, idx)? {
                        for (&ci, &rci) in
                            entry.col_indices.iter().zip(entry.ref_col_indices.iter())
                        {
                            updated_row.values[ci] = new_row.values[rci].clone();
                        }
                        staged_child_writes.push(StagedChildWrite::Update(
                            entry.other_table_id,
                            idx,
                            updated_row,
                        ));
                    }
                }
            }
            crate::ast::ReferentialAction::SetNull => {
                let other_table = catalog
                    .get_tables()
                    .iter()
                    .find(|t| t.id == entry.other_table_id)
                    .ok_or_else(|| DbError::table_not_found(&entry.other_schema, &entry.other_name))?;
                for &ci in &entry.col_indices {
                    if !other_table.columns[ci].nullable {
                        return Err(DbError::Execution(format!(
                            "Cannot insert the value NULL into column '{}', table '{}.{}'; column does not allow nulls. UPDATE fails.",
                            other_table.columns[ci].name,
                            entry.other_schema,
                            entry.other_name
                        )));
                    }
                }
                for idx in matching_indices {
                    if let Some(mut updated_row) = storage.get_row(entry.other_table_id, idx)? {
                        for &ci in &entry.col_indices {
                            updated_row.values[ci] = Value::Null;
                        }
                        staged_child_writes.push(StagedChildWrite::Update(
                            entry.other_table_id,
                            idx,
                            updated_row,
                        ));
                    }
                }
            }
            crate::ast::ReferentialAction::SetDefault => {
                let other_table = catalog
                    .get_tables()
                    .iter()
                    .find(|t| t.id == entry.other_table_id)
                    .ok_or_else(|| DbError::table_not_found(&entry.other_schema, &entry.other_name))?
                    .clone();
                let mut default_vals = Vec::with_capacity(entry.col_indices.len());
                for &ci in &entry.col_indices {
                    default_vals.push(eval_fk_default_value(
                        &other_table,
                        &other_table.columns[ci],
                        ctx,
                        catalog,
                        storage,
                        clock,
                    )?);
                }
                let any_null = default_vals.iter().any(|v| v.is_null());
                if !any_null
                    && !parent_key_exists(
                        storage,
                        table.id,
                        &entry.ref_col_indices,
                        &default_vals,
                        None,
                        Some((updated_idx, new_row)),
                    )?
                {
                    return Err(DbError::Execution(format!(
                        "The UPDATE statement conflicted with the REFERENCE constraint \"{}\". The conflict occurred in database \"master\", table \"{}.{}\", column '{}'.",
                        entry.fk_name,
                        entry.other_schema,
                        entry.other_name,
                        entry.first_col
                    )));
                }
                for idx in matching_indices {
                    if let Some(mut updated_row) = storage.get_row(entry.other_table_id, idx)? {
                        for (&ci, val) in entry.col_indices.iter().zip(default_vals.iter()) {
                            updated_row.values[ci] = val.clone();
                        }
                        staged_child_writes.push(StagedChildWrite::Update(
                            entry.other_table_id,
                            idx,
                            updated_row,
                        ));
                    }
                }
            }
        }
    }
    Ok(staged_child_writes)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn enforce_foreign_keys_on_update_with_plan(
    table: &TableDef,
    incoming_fks: &[IncomingForeignKey],
    catalog: &mut dyn Catalog,
    storage: &mut dyn Storage,
    old_row: &StoredRow,
    new_row: &StoredRow,
    updated_idx: usize,
    ctx: &mut ExecutionContext<'_>,
    clock: &dyn Clock,
) -> Result<(), DbError> {
    let staged = plan_foreign_keys_on_update_with_plan(
        table,
        incoming_fks,
        catalog,
        storage,
        old_row,
        new_row,
        updated_idx,
        ctx,
        clock,
    )?;
    apply_staged_child_writes(storage, staged)
}

struct CompiledFkInsertCheck {
    fk_name: String,
    ref_schema: String,
    ref_name: String,
    ref_table_id: u32,
    ref_first_col: String,
    col_indices: Vec<usize>,
    ref_col_indices: Vec<usize>,
    is_self_ref: bool,
    can_hash: bool,
    parent_keys: FkKeySet,
}

pub(crate) struct ForeignKeyBatchValidator {
    checks: Vec<CompiledFkInsertCheck>,
}

impl ForeignKeyBatchValidator {
    pub(crate) fn new(
        table: &TableDef,
        catalog: &dyn Catalog,
        storage: &dyn Storage,
    ) -> Result<Self, DbError> {
        let mut checks = Vec::new();
        for fk in &table.foreign_keys {
            if !fk.enabled {
                continue;
            }
            let col_indices = resolve_col_indices(table, &fk.columns)?;
            let ref_schema = fk.referenced_table.schema_or_dbo().to_string();
            let ref_name = fk.referenced_table.name.clone();
            let ref_table = catalog.find_table(&ref_schema, &ref_name).ok_or_else(|| {
                DbError::Execution(format!(
                    "referenced table '{}.{}' not found",
                    ref_schema, ref_name
                ))
            })?;
            let ref_col_indices = resolve_col_indices(ref_table, &fk.referenced_columns)?;
            let can_hash = col_indices
                .iter()
                .zip(ref_col_indices.iter())
                .all(|(&ci, &rci)| {
                    types_hash_compatible(
                        &table.columns[ci].data_type,
                        &ref_table.columns[rci].data_type,
                    )
                });
            let mut parent_keys = FkKeySet::new(ref_col_indices.len());
            if can_hash {
                if let Some(slice) = storage.get_table_slice(ref_table.id) {
                    for ref_row in slice {
                        if !ref_row.deleted {
                            parent_keys.insert_row(ref_row, &ref_col_indices);
                        }
                    }
                } else {
                    for ref_row in storage.scan_rows(ref_table.id)? {
                        let ref_row = ref_row?;
                        if !ref_row.deleted {
                            parent_keys.insert_row(&ref_row, &ref_col_indices);
                        }
                    }
                }
            }
            checks.push(CompiledFkInsertCheck {
                fk_name: fk.name.clone(),
                ref_schema,
                ref_name,
                ref_table_id: ref_table.id,
                ref_first_col: fk.referenced_columns[0].clone(),
                col_indices,
                ref_col_indices,
                is_self_ref: ref_table.id == table.id,
                can_hash,
                parent_keys,
            });
        }
        Ok(Self { checks })
    }

    pub(crate) fn validate_row(
        &self,
        row: &StoredRow,
        storage: &dyn Storage,
    ) -> Result<(), DbError> {
        for chk in &self.checks {
            if chk.col_indices.iter().any(|&ci| row.values[ci].is_null()) {
                continue;
            }
            let found = if chk.can_hash {
                chk.parent_keys.contains_row(row, &chk.col_indices)
            } else {
                let vals: Vec<Value> = chk
                    .col_indices
                    .iter()
                    .map(|&ci| row.values[ci].clone())
                    .collect();
                parent_key_exists(
                    storage,
                    chk.ref_table_id,
                    &chk.ref_col_indices,
                    &vals,
                    None,
                    None,
                )?
            };
            if !found {
                return Err(DbError::Execution(format!(
                    "The INSERT statement conflicted with the FOREIGN KEY constraint \"{}\". The conflict occurred in database \"master\", table \"{}.{}\", column '{}'.",
                    chk.fk_name, chk.ref_schema, chk.ref_name, chk.ref_first_col
                )));
            }
        }
        Ok(())
    }

    pub(crate) fn record_inserted_row(&mut self, row: &StoredRow) {
        for chk in &mut self.checks {
            if chk.is_self_ref && chk.can_hash {
                chk.parent_keys.insert_row(row, &chk.ref_col_indices);
            }
        }
    }
}

pub(crate) fn is_self_referencing_fk(
    table: &TableDef,
    fk: &crate::catalog::ForeignKeyDef,
) -> bool {
    fk.referenced_table
        .schema_or_dbo()
        .eq_ignore_ascii_case(table.schema_or_dbo())
        && fk.referenced_table.name.eq_ignore_ascii_case(&table.name)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_incoming_non_self_fks_on_update(
    table: &TableDef,
    catalog: &mut dyn Catalog,
    storage: &mut dyn Storage,
    old_row: &StoredRow,
    new_row: &StoredRow,
    updated_idx: usize,
    ctx: &mut ExecutionContext<'_>,
    clock: &dyn Clock,
) -> Result<Vec<StagedChildWrite>, DbError> {
    let incoming: Vec<IncomingForeignKey> = collect_incoming_foreign_keys(table, catalog)?
        .into_iter()
        .filter(|entry| entry.other_table_id != table.id)
        .collect();
    if incoming.is_empty() {
        return Ok(Vec::new());
    }
    plan_foreign_keys_on_update_with_plan(
        table,
        &incoming,
        catalog,
        storage,
        old_row,
        new_row,
        updated_idx,
        ctx,
        clock,
    )
}

pub(crate) fn enforce_outgoing_non_self_fks_on_row(
    table: &TableDef,
    catalog: &mut dyn Catalog,
    storage: &mut dyn Storage,
    row: &StoredRow,
) -> Result<(), DbError> {
    for fk in &table.foreign_keys {
        if !fk.enabled || is_self_referencing_fk(table, fk) {
            continue;
        }
        enforce_single_outgoing_fk(table, fk, catalog, storage, row)?;
    }
    Ok(())
}

/// Validates all enabled self-referencing foreign keys across a complete post-statement
/// rowset (e.g. `MERGE`), allowing parent and child rows in any order within the same statement.
pub(crate) fn validate_self_referencing_fks_on_rows(
    table: &TableDef,
    rows: &[&StoredRow],
) -> Result<(), DbError> {
    if rows.is_empty() {
        return Ok(());
    }
    for fk in &table.foreign_keys {
        if !fk.enabled || !is_self_referencing_fk(table, fk) {
            continue;
        }
        let col_indices = resolve_col_indices(table, &fk.columns)?;
        let ref_col_indices = resolve_col_indices(table, &fk.referenced_columns)?;
        let can_hash = col_indices
            .iter()
            .chain(ref_col_indices.iter())
            .all(|&ci| !matches!(table.columns[ci].data_type, DataType::SqlVariant | DataType::DateTimeOffset));
        let mut ref_keys = FkKeySet::new(ref_col_indices.len());
        if can_hash {
            for row in rows {
                if !row.deleted {
                    ref_keys.insert_row(row, &ref_col_indices);
                }
            }
        }
        for row in rows {
            if row.deleted || col_indices.iter().any(|&ci| row.values[ci].is_null()) {
                continue;
            }
            let found = if can_hash {
                ref_keys.contains_row(row, &col_indices)
            } else {
                rows.iter().any(|ref_row| {
                    !ref_row.deleted
                        && row_matches_row_cols(row, &col_indices, ref_row, &ref_col_indices)
                })
            };
            if !found {
                return Err(DbError::Custom {
                    class: 16,
                    number: 547,
                    message: format!(
                        "The MERGE statement conflicted with the FOREIGN KEY SAME TABLE constraint \"{}\". The conflict occurred in database \"master\", table \"{}.{}\", column '{}'.",
                        fk.name,
                        table.schema_or_dbo(),
                        table.name,
                        fk.referenced_columns[0]
                    ),
                });
            }
        }
    }
    Ok(())
}

pub(crate) fn enforce_foreign_keys_on_insert(
    table: &TableDef,
    catalog: &mut dyn Catalog,
    storage: &mut dyn Storage,
    row: &StoredRow,
) -> Result<(), DbError> {
    for fk in &table.foreign_keys {
        if !fk.enabled {
            continue;
        }
        enforce_single_outgoing_fk(table, fk, catalog, storage, row)?;
    }
    Ok(())
}

/// Validates outgoing foreign keys for an `UPDATE`, skipping any FK whose
/// referencing columns did not change between `old_row` and `new_row`.
pub(crate) fn enforce_outgoing_foreign_keys_on_update(
    table: &TableDef,
    outgoing_fks: &[(usize, Vec<usize>)],
    catalog: &mut dyn Catalog,
    storage: &mut dyn Storage,
    old_row: &StoredRow,
    new_row: &StoredRow,
) -> Result<(), DbError> {
    for (fk_idx, col_indices) in outgoing_fks {
        let changed = col_indices
            .iter()
            .any(|&ci| compare_values(&old_row.values[ci], &new_row.values[ci]) != Ordering::Equal);
        if !changed {
            continue;
        }
        enforce_single_outgoing_fk(table, &table.foreign_keys[*fk_idx], catalog, storage, new_row)?;
    }
    Ok(())
}

pub(crate) fn collect_outgoing_foreign_keys(
    table: &TableDef,
) -> Result<Vec<(usize, Vec<usize>)>, DbError> {
    let mut out = Vec::new();
    for (fk_idx, fk) in table.foreign_keys.iter().enumerate() {
        if !fk.enabled {
            continue;
        }
        out.push((fk_idx, resolve_col_indices(table, &fk.columns)?));
    }
    Ok(out)
}

fn enforce_single_outgoing_fk(
    table: &TableDef,
    fk: &crate::catalog::ForeignKeyDef,
    catalog: &mut dyn Catalog,
    storage: &mut dyn Storage,
    row: &StoredRow,
) -> Result<(), DbError> {
    let col_indices = resolve_col_indices(table, &fk.columns)?;
    if col_indices.iter().any(|&ci| row.values[ci].is_null()) {
        return Ok(());
    }

    let ref_schema = fk.referenced_table.schema_or_dbo();
    let ref_name = &fk.referenced_table.name;
    let ref_table = catalog.find_table(ref_schema, ref_name).ok_or_else(|| {
        DbError::Execution(format!(
            "referenced table '{}.{}' not found",
            ref_schema, ref_name
        ))
    })?;
    let ref_col_indices = resolve_col_indices(ref_table, &fk.referenced_columns)?;

    let found = if let Some(slice) = storage.get_table_slice(ref_table.id) {
        slice.iter().any(|ref_row| {
            !ref_row.deleted
                && row_matches_row_cols(row, &col_indices, ref_row, &ref_col_indices)
        })
    } else {
        let mut matched = false;
        for ref_row in storage.scan_rows(ref_table.id)? {
            let ref_row = ref_row?;
            if !ref_row.deleted
                && row_matches_row_cols(row, &col_indices, &ref_row, &ref_col_indices)
            {
                matched = true;
                break;
            }
        }
        matched
    };

    if !found {
        return Err(DbError::Execution(format!(
            "The INSERT statement conflicted with the FOREIGN KEY constraint \"{}\". The conflict occurred in database \"master\", table \"{}.{}\", column '{}'.",
            fk.name, ref_schema, ref_name, fk.referenced_columns[0]
        )));
    }
    Ok(())
}

/// Validates SQL Server Error 1762: a FOREIGN KEY with ON DELETE SET DEFAULT or
/// ON UPDATE SET DEFAULT cannot reference NOT NULL columns that lack a DEFAULT constraint.
pub(crate) fn validate_fk_set_default_columns(
    table: &TableDef,
    fk: &crate::catalog::ForeignKeyDef,
) -> Result<(), DbError> {
    let uses_set_default = matches!(fk.on_delete, crate::ast::ReferentialAction::SetDefault)
        || matches!(fk.on_update, crate::ast::ReferentialAction::SetDefault);
    if !uses_set_default {
        return Ok(());
    }
    for col_name in &fk.columns {
        if let Some(col) = table
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(col_name))
        {
            if !col.nullable && col.default.is_none() {
                return Err(DbError::Custom {
                    class: 16,
                    number: 1762,
                    message: format!(
                        "Cannot create the foreign key \"{}\" with the SET DEFAULT referential action, because one or more referencing not-nullable columns lack a default constraint.",
                        fk.name
                    ),
                });
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_foreign_key_on_rows(
    table: &TableDef,
    fk: &crate::catalog::ForeignKeyDef,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
) -> Result<(), DbError> {
    let ref_schema = fk.referenced_table.schema_or_dbo();
    let ref_name = &fk.referenced_table.name;
    let ref_table = catalog.find_table(ref_schema, ref_name).ok_or_else(|| {
        DbError::Execution(format!(
            "referenced table '{}.{}' not found",
            ref_schema, ref_name
        ))
    })?;

    let col_indices = resolve_col_indices(table, &fk.columns)?;
    let ref_col_indices = resolve_col_indices(ref_table, &fk.referenced_columns)?;
    let can_hash = col_indices
        .iter()
        .zip(ref_col_indices.iter())
        .all(|(&ci, &rci)| {
            types_hash_compatible(
                &table.columns[ci].data_type,
                &ref_table.columns[rci].data_type,
            )
        });

    let mut ref_key_set = FkKeySet::new(ref_col_indices.len());
    let mut ref_rows_fallback: Vec<StoredRow> = Vec::new();
    if let Some(slice) = storage.get_table_slice(ref_table.id) {
        if can_hash {
            for ref_row in slice {
                if !ref_row.deleted {
                    ref_key_set.insert_row(ref_row, &ref_col_indices);
                }
            }
        }
    } else {
        for ref_row in storage.scan_rows(ref_table.id)? {
            let ref_row = ref_row?;
            if ref_row.deleted {
                continue;
            }
            if can_hash {
                ref_key_set.insert_row(&ref_row, &ref_col_indices);
            } else {
                ref_rows_fallback.push(ref_row);
            }
        }
    }

    let check_row = |row: &StoredRow| -> Result<(), DbError> {
        if row.deleted || col_indices.iter().any(|&ci| row.values[ci].is_null()) {
            return Ok(());
        }
        let found = if can_hash {
            ref_key_set.contains_row(row, &col_indices)
        } else if let Some(slice) = storage.get_table_slice(ref_table.id) {
            slice.iter().any(|ref_row| {
                !ref_row.deleted
                    && row_matches_row_cols(row, &col_indices, ref_row, &ref_col_indices)
            })
        } else {
            ref_rows_fallback.iter().any(|ref_row| {
                row_matches_row_cols(row, &col_indices, ref_row, &ref_col_indices)
            })
        };
        if !found {
            return Err(DbError::Execution(format!(
                "The ALTER TABLE statement conflicted with the FOREIGN KEY constraint \"{}\". The conflict occurred in database \"master\", table \"{}.{}\", column '{}'.",
                fk.name, ref_schema, ref_name, fk.referenced_columns[0]
            )));
        }
        Ok(())
    };

    if let Some(slice) = storage.get_table_slice(table.id) {
        for row in slice {
            check_row(row)?;
        }
    } else {
        for row in storage.scan_rows(table.id)? {
            check_row(&row?)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{ObjectName, ReferentialAction};
    use crate::catalog::{CatalogImpl, ForeignKeyDef, TableRegistry};
    use crate::executor::clock::SystemClock;
    use crate::executor::session::SessionRuntime;
    use crate::storage::InMemoryStorage;

    fn col(id: u32, name: &str, primary_key: bool, nullable: bool) -> ColumnDef {
        ColumnDef {
            id,
            name: name.to_string(),
            data_type: DataType::Int,
            nullable,
            primary_key,
            unique: primary_key,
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

    fn base_table(
        id: u32,
        name: &str,
        columns: Vec<ColumnDef>,
        fks: Vec<ForeignKeyDef>,
    ) -> TableDef {
        TableDef {
            id,
            schema_id: 1,
            schema_name: "dbo".to_string(),
            name: name.to_string(),
            columns,
            check_constraints: vec![],
            foreign_keys: fks,
            unique_constraints: vec![],
        }
    }

    fn fk_def(name: &str, on_update: ReferentialAction, enabled: bool) -> ForeignKeyDef {
        ForeignKeyDef {
            name: name.to_string(),
            columns: vec!["ParentId".to_string()],
            referenced_table: ObjectName {
                database: None,
                schema: Some("dbo".to_string()),
                name: "Parent".to_string(),
            },
            referenced_columns: vec!["Id".to_string()],
            on_delete: ReferentialAction::NoAction,
            on_update,
            enabled,
            is_not_trusted: false,
        }
    }

    #[test]
    fn incoming_fk_plan_filters_enabled_and_skips_unchanged_key() {
        let mut catalog = CatalogImpl::new();
        let mut storage = InMemoryStorage::default();
        let clock = SystemClock;

        let parent = base_table(
            1,
            "Parent",
            vec![col(1, "Id", true, false), col(2, "Flag", false, false)],
            vec![],
        );
        let child_no_action = base_table(
            2,
            "ChildBlock",
            vec![col(1, "Id", true, false), col(2, "ParentId", false, false)],
            vec![fk_def("FK_ChildBlock", ReferentialAction::NoAction, true)],
        );
        let child_disabled = base_table(
            3,
            "ChildDisabled",
            vec![col(1, "Id", true, false), col(2, "ParentId", false, false)],
            vec![fk_def("FK_ChildDisabled", ReferentialAction::NoAction, false)],
        );
        catalog.register_table(parent.clone());
        catalog.register_table(child_no_action);
        catalog.register_table(child_disabled);
        storage.ensure_table(1).unwrap();
        storage.ensure_table(2).unwrap();

        storage
            .insert_row(
                1,
                StoredRow {
                    values: vec![Value::Int(1), Value::Int(0)],
                    deleted: false,
                },
            )
            .unwrap();
        storage
            .insert_row(
                2,
                StoredRow {
                    values: vec![Value::Int(10), Value::Int(1)],
                    deleted: false,
                },
            )
            .unwrap();

        let plan = collect_incoming_foreign_keys(&parent, &catalog).unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].fk_name, "FK_ChildBlock");

        let mut rt = SessionRuntime::<CatalogImpl, InMemoryStorage>::new();
        let mut ctx = ExecutionContext::from_session(&mut rt, 1, None);
        enforce_foreign_keys_on_update_with_plan(
            &parent,
            &plan,
            &mut catalog,
            &mut storage,
            &StoredRow {
                values: vec![Value::Int(1), Value::Int(0)],
                deleted: false,
            },
            &StoredRow {
                values: vec![Value::Int(1), Value::Int(1)],
                deleted: false,
            },
            0,
            &mut ctx,
            &clock,
        )
        .unwrap();

        let err = enforce_foreign_keys_on_update_with_plan(
            &parent,
            &plan,
            &mut catalog,
            &mut storage,
            &StoredRow {
                values: vec![Value::Int(1), Value::Int(0)],
                deleted: false,
            },
            &StoredRow {
                values: vec![Value::Int(2), Value::Int(0)],
                deleted: false,
            },
            0,
            &mut ctx,
            &clock,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("FK_ChildBlock"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn incoming_fk_plan_cascades_and_sets_null_on_key_update() {
        let mut catalog = CatalogImpl::new();
        let mut storage = InMemoryStorage::default();
        let clock = SystemClock;

        let parent = base_table(1, "Parent", vec![col(1, "Id", true, false)], vec![]);
        let child_cascade = base_table(
            2,
            "ChildCascade",
            vec![col(1, "Id", true, false), col(2, "ParentId", false, false)],
            vec![fk_def("FK_Cascade", ReferentialAction::Cascade, true)],
        );
        let child_set_null = base_table(
            3,
            "ChildSetNull",
            vec![col(1, "Id", true, false), col(2, "ParentId", false, true)],
            vec![fk_def("FK_SetNull", ReferentialAction::SetNull, true)],
        );
        catalog.register_table(parent.clone());
        catalog.register_table(child_cascade);
        catalog.register_table(child_set_null);
        storage.ensure_table(1).unwrap();
        storage.ensure_table(2).unwrap();
        storage.ensure_table(3).unwrap();

        storage
            .insert_row(
                1,
                StoredRow {
                    values: vec![Value::Int(1)],
                    deleted: false,
                },
            )
            .unwrap();
        storage
            .insert_row(
                2,
                StoredRow {
                    values: vec![Value::Int(10), Value::Int(1)],
                    deleted: false,
                },
            )
            .unwrap();
        storage
            .insert_row(
                3,
                StoredRow {
                    values: vec![Value::Int(20), Value::Int(1)],
                    deleted: false,
                },
            )
            .unwrap();

        let plan = collect_incoming_foreign_keys(&parent, &catalog).unwrap();
        assert_eq!(plan.len(), 2);

        let mut rt = SessionRuntime::<CatalogImpl, InMemoryStorage>::new();
        let mut ctx = ExecutionContext::from_session(&mut rt, 1, None);
        enforce_foreign_keys_on_update_with_plan(
            &parent,
            &plan,
            &mut catalog,
            &mut storage,
            &StoredRow {
                values: vec![Value::Int(1)],
                deleted: false,
            },
            &StoredRow {
                values: vec![Value::Int(99)],
                deleted: false,
            },
            0,
            &mut ctx,
            &clock,
        )
        .unwrap();

        assert_eq!(
            storage.get_row(2, 0).unwrap().unwrap().values[1],
            Value::Int(99)
        );
        assert_eq!(
            storage.get_row(3, 0).unwrap().unwrap().values[1],
            Value::Null
        );
    }
}

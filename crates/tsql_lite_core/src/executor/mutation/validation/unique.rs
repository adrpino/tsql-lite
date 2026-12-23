use std::cmp::Ordering;
use std::collections::HashSet;

use crate::ast::Expr;
use crate::catalog::{Catalog, IndexDef, TableDef};
use crate::error::DbError;
use crate::storage::{Storage, StoredRow};
use crate::types::{DataType, Value};

use super::super::super::clock::Clock;
use super::super::super::context::ExecutionContext;
use super::super::super::model::single_row_context;
use super::super::super::value_ops::{compare_values, truthy, SqlHashKey};

type CompositeUniqueEntry<'a> = (Option<&'a str>, Vec<usize>, HashSet<Vec<SqlHashKey>>);

fn col_hash_key(table: &TableDef, col_idx: usize, val: &Value) -> SqlHashKey {
    if let Some(ref coll) = table.columns[col_idx].collation {
        let flags = crate::executor::collation::CollationFlags::parse_collation_name(coll);
        return SqlHashKey::from_value_with_collation(val, flags);
    }
    SqlHashKey::from_value(val)
}

fn col_values_equal(table: &TableDef, col_idx: usize, a: &Value, b: &Value) -> bool {
    if let Some(ref coll) = table.columns[col_idx].collation {
        let flags = crate::executor::collation::CollationFlags::parse_collation_name(coll);
        return crate::executor::collation::compare_values_with_collation(a, b, flags)
            == Ordering::Equal;
    }
    compare_values(a, b) == Ordering::Equal
}

pub(crate) struct UniqueBatchValidator<'a> {
    single_uniques: Vec<(usize, &'a str, HashSet<SqlHashKey>)>,
    composite_uniques: Vec<CompositeUniqueEntry<'a>>,
    composite_pk: Option<(Vec<usize>, HashSet<Vec<SqlHashKey>>)>,
    needs_fallback: bool,
}

impl<'a> UniqueBatchValidator<'a> {
    pub(crate) fn new(
        table: &'a TableDef,
        storage: &dyn Storage,
        table_id: u32,
    ) -> Result<Self, DbError> {
        let mut needs_fallback = false;
        let mut single_uniques: Vec<(usize, &'a str, HashSet<SqlHashKey>)> = Vec::new();
        for (col_idx, col) in table.columns.iter().enumerate().filter(|(_, c)| c.unique) {
            if matches!(col.data_type, DataType::SqlVariant | DataType::DateTimeOffset) {
                needs_fallback = true;
            } else {
                single_uniques.push((col_idx, col.name.as_str(), HashSet::new()));
            }
        }

        let mut composite_uniques: Vec<CompositeUniqueEntry<'a>> = Vec::new();
        for (uq_name, uq_cols) in composite_unique_positions(table) {
            if !can_hash_unique_columns(table, &uq_cols) {
                needs_fallback = true;
            } else {
                composite_uniques.push((uq_name, uq_cols, HashSet::new()));
            }
        }

        let pk_cols: Vec<usize> = table
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| c.primary_key)
            .map(|(i, _)| i)
            .collect();
        let mut composite_pk = if pk_cols.len() >= 2 {
            if !can_hash_unique_columns(table, &pk_cols) {
                needs_fallback = true;
                None
            } else {
                Some((pk_cols, HashSet::new()))
            }
        } else {
            None
        };

        let mut seed_row = |row: &StoredRow| {
            if row.deleted {
                return;
            }
            for (col_idx, _, set) in &mut single_uniques {
                set.insert(col_hash_key(table, *col_idx, &row.values[*col_idx]));
            }
            for (_, cols, set) in &mut composite_uniques {
                let tuple = cols
                    .iter()
                    .map(|&ci| col_hash_key(table, ci, &row.values[ci]))
                    .collect();
                set.insert(tuple);
            }
            if let Some((ref cols, ref mut set)) = composite_pk {
                if cols.iter().all(|&ci| !row.values[ci].is_null()) {
                    let tuple = cols
                        .iter()
                        .map(|&ci| col_hash_key(table, ci, &row.values[ci]))
                        .collect();
                    set.insert(tuple);
                }
            }
        };

        if let Some(slice) = storage.get_table_slice(table_id) {
            for existing in slice {
                seed_row(existing);
            }
        } else {
            for existing in storage.scan_rows(table_id)? {
                let existing = existing?;
                seed_row(&existing);
            }
        }

        Ok(Self {
            single_uniques,
            composite_uniques,
            composite_pk,
            needs_fallback,
        })
    }

    pub(crate) fn validate_and_record(
        &mut self,
        table: &TableDef,
        storage: &mut dyn Storage,
        table_id: u32,
        new_row: &StoredRow,
    ) -> Result<(), DbError> {
        if self.needs_fallback {
            return enforce_unique_on_insert(table, storage, table_id, new_row);
        }
        // Check all constraints before mutating sets so a failed row never poisons the validator.
        for (col_idx, col_name, set) in &self.single_uniques {
            if set.contains(&col_hash_key(table, *col_idx, &new_row.values[*col_idx])) {
                return Err(DbError::Custom {
                    class: 14,
                    number: 2627,
                    message: format!(
                        "Violation of UNIQUE KEY constraint on column '{}'. Cannot insert duplicate key.",
                        col_name
                    ),
                });
            }
        }
        for (uq_name, cols, set) in &self.composite_uniques {
            let tuple: Vec<SqlHashKey> = cols
                .iter()
                .map(|&ci| col_hash_key(table, ci, &new_row.values[ci]))
                .collect();
            if set.contains(&tuple) {
                return Err(composite_unique_error(*uq_name));
            }
        }
        if let Some((ref cols, ref set)) = self.composite_pk {
            if cols.iter().all(|&ci| !new_row.values[ci].is_null()) {
                let tuple: Vec<SqlHashKey> = cols
                    .iter()
                    .map(|&ci| col_hash_key(table, ci, &new_row.values[ci]))
                    .collect();
                if set.contains(&tuple) {
                    return Err(DbError::Custom {
                        class: 14,
                        number: 2627,
                        message: "Violation of PRIMARY KEY constraint. Cannot insert duplicate key."
                            .to_string(),
                    });
                }
            }
        }

        for (col_idx, _, set) in &mut self.single_uniques {
            set.insert(col_hash_key(table, *col_idx, &new_row.values[*col_idx]));
        }
        for (_, cols, set) in &mut self.composite_uniques {
            let tuple = cols
                .iter()
                .map(|&ci| col_hash_key(table, ci, &new_row.values[ci]))
                .collect();
            set.insert(tuple);
        }
        if let Some((ref cols, ref mut set)) = self.composite_pk {
            if cols.iter().all(|&ci| !new_row.values[ci].is_null()) {
                let tuple = cols
                    .iter()
                    .map(|&ci| col_hash_key(table, ci, &new_row.values[ci]))
                    .collect();
                set.insert(tuple);
            }
        }
        Ok(())
    }

    /// Validates an `UPDATE` transition from `old_row` to `new_row` in O(1) per
    /// unique constraint, skipping constraints whose key columns did not change
    /// and updating the tracked key sets atomically once all constraints pass.
    pub(crate) fn validate_and_record_update(
        &mut self,
        table: &TableDef,
        storage: &mut dyn Storage,
        table_id: u32,
        old_row: &StoredRow,
        new_row: &StoredRow,
        updated_idx: usize,
    ) -> Result<(), DbError> {
        if self.needs_fallback {
            return enforce_unique_on_update(table, storage, table_id, new_row, updated_idx);
        }

        let mut single_changed = vec![false; self.single_uniques.len()];
        for (i, (col_idx, col_name, set)) in self.single_uniques.iter().enumerate() {
            if unique_values_equal(&old_row.values[*col_idx], &new_row.values[*col_idx]) {
                continue;
            }
            single_changed[i] = true;
            if set.contains(&SqlHashKey::from_value(&new_row.values[*col_idx])) {
                return Err(DbError::Execution(format!(
                    "Violation of UNIQUE KEY constraint on column '{}'. Cannot insert duplicate key.",
                    col_name
                )));
            }
        }

        let mut composite_changed = vec![false; self.composite_uniques.len()];
        for (i, (uq_name, cols, set)) in self.composite_uniques.iter().enumerate() {
            if key_tuples_equal(old_row, new_row, cols) {
                continue;
            }
            composite_changed[i] = true;
            let tuple: Vec<SqlHashKey> = cols
                .iter()
                .map(|&ci| SqlHashKey::from_value(&new_row.values[ci]))
                .collect();
            if set.contains(&tuple) {
                return Err(composite_unique_error(*uq_name));
            }
        }

        let mut pk_changed = false;
        if let Some((ref cols, ref set)) = self.composite_pk {
            if !key_tuples_equal(old_row, new_row, cols) {
                pk_changed = true;
                if cols.iter().all(|&ci| !new_row.values[ci].is_null()) {
                    let tuple: Vec<SqlHashKey> = cols
                        .iter()
                        .map(|&ci| SqlHashKey::from_value(&new_row.values[ci]))
                        .collect();
                    if set.contains(&tuple) {
                        return Err(DbError::Execution(
                            "Violation of PRIMARY KEY constraint. Cannot insert duplicate key."
                                .to_string(),
                        ));
                    }
                }
            }
        }

        for (i, (col_idx, _, set)) in self.single_uniques.iter_mut().enumerate() {
            if single_changed[i] {
                set.remove(&SqlHashKey::from_value(&old_row.values[*col_idx]));
                set.insert(SqlHashKey::from_value(&new_row.values[*col_idx]));
            }
        }
        for (i, (_, cols, set)) in self.composite_uniques.iter_mut().enumerate() {
            if composite_changed[i] {
                let old_tuple: Vec<SqlHashKey> = cols
                    .iter()
                    .map(|&ci| SqlHashKey::from_value(&old_row.values[ci]))
                    .collect();
                set.remove(&old_tuple);
                let new_tuple: Vec<SqlHashKey> = cols
                    .iter()
                    .map(|&ci| SqlHashKey::from_value(&new_row.values[ci]))
                    .collect();
                set.insert(new_tuple);
            }
        }
        if pk_changed {
            if let Some((ref cols, ref mut set)) = self.composite_pk {
                if cols.iter().all(|&ci| !old_row.values[ci].is_null()) {
                    let old_tuple: Vec<SqlHashKey> = cols
                        .iter()
                        .map(|&ci| SqlHashKey::from_value(&old_row.values[ci]))
                        .collect();
                    set.remove(&old_tuple);
                }
                if cols.iter().all(|&ci| !new_row.values[ci].is_null()) {
                    let new_tuple: Vec<SqlHashKey> = cols
                        .iter()
                        .map(|&ci| SqlHashKey::from_value(&new_row.values[ci]))
                        .collect();
                    set.insert(new_tuple);
                }
            }
        }
        Ok(())
    }
}

fn composite_unique_positions(table: &TableDef) -> Vec<(Option<&str>, Vec<usize>)> {
    table
        .unique_constraints
        .iter()
        .filter_map(|uq| {
            let mut positions = Vec::with_capacity(uq.columns.len());
            for col_name in &uq.columns {
                let pos = table
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(col_name))?;
                positions.push(pos);
            }
            if positions.len() >= 2 {
                Some((uq.name.as_deref(), positions))
            } else {
                None
            }
        })
        .collect()
}

/// SQL Server UNIQUE key equality: two NULLs are treated as equal (at most one NULL per UNIQUE key).
fn unique_values_equal(a: &Value, b: &Value) -> bool {
    if a.is_null() && b.is_null() {
        return true;
    }
    if a.is_null() || b.is_null() {
        return false;
    }
    compare_values(a, b) == std::cmp::Ordering::Equal
}

fn composite_unique_error(name: Option<&str>) -> DbError {
    match name {
        Some(n) => DbError::Execution(format!(
            "Violation of UNIQUE KEY constraint '{}'. Cannot insert duplicate key.",
            n
        )),
        None => DbError::Execution(
            "Violation of UNIQUE KEY constraint. Cannot insert duplicate key.".to_string(),
        ),
    }
}

pub(crate) fn enforce_unique_on_insert(
    table: &TableDef,
    storage: &mut dyn Storage,
    table_id: u32,
    new_row: &StoredRow,
) -> Result<(), DbError> {
    let composite_uniques = composite_unique_positions(table);
    let pk_cols: Vec<usize> = table
        .columns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.primary_key)
        .map(|(i, _)| i)
        .collect();

    if storage.get_table_slice(table_id).is_some() {
        for (col_idx, col) in table.columns.iter().enumerate().filter(|(_, c)| c.unique) {
            if can_hash_unique_columns(table, &[col_idx]) {
                if let Some(exists) =
                    storage.check_unique_key_cached(table_id, &[col_idx], false, new_row)
                {
                    if exists {
                        return Err(DbError::Execution(format!(
                            "Violation of UNIQUE KEY constraint on column '{}'. Cannot insert duplicate key.",
                            col.name
                        )));
                    }
                    continue;
                }
            }
            let new_val = &new_row.values[col_idx];
            if let Some(slice) = storage.get_table_slice(table_id) {
                for existing in slice {
                    if existing.deleted {
                        continue;
                    }
                    if unique_values_equal(new_val, &existing.values[col_idx]) {
                        return Err(DbError::Execution(format!(
                            "Violation of UNIQUE KEY constraint on column '{}'. Cannot insert duplicate key.",
                            col.name
                        )));
                    }
                }
            }
        }
        for (uq_name, uq_cols) in &composite_uniques {
            if can_hash_unique_columns(table, uq_cols) {
                if let Some(exists) =
                    storage.check_unique_key_cached(table_id, uq_cols, false, new_row)
                {
                    if exists {
                        return Err(composite_unique_error(*uq_name));
                    }
                    continue;
                }
            }
            if let Some(slice) = storage.get_table_slice(table_id) {
                for existing in slice {
                    if existing.deleted {
                        continue;
                    }
                    if key_tuples_equal(new_row, existing, uq_cols) {
                        return Err(composite_unique_error(*uq_name));
                    }
                }
            }
        }
        if pk_cols.len() >= 2 {
            if can_hash_unique_columns(table, &pk_cols) {
                if let Some(exists) =
                    storage.check_unique_key_cached(table_id, &pk_cols, true, new_row)
                {
                    if exists {
                        return Err(DbError::Execution(
                            "Violation of PRIMARY KEY constraint. Cannot insert duplicate key."
                                .to_string(),
                        ));
                    }
                    return Ok(());
                }
            }
            if let Some(slice) = storage.get_table_slice(table_id) {
                for existing in slice {
                    if existing.deleted {
                        continue;
                    }
                    let all_match = pk_cols.iter().all(|&ci| {
                        let nv = &new_row.values[ci];
                        let ev = &existing.values[ci];
                        !nv.is_null()
                            && !ev.is_null()
                            && compare_values(nv, ev) == std::cmp::Ordering::Equal
                    });
                    if all_match {
                        return Err(DbError::Execution(
                            "Violation of PRIMARY KEY constraint. Cannot insert duplicate key."
                                .to_string(),
                        ));
                    }
                }
            }
        }
        return Ok(());
    }

    for (col_idx, col) in table.columns.iter().enumerate().filter(|(_, c)| c.unique) {
        let new_val = &new_row.values[col_idx];
        for existing in storage.scan_rows(table_id)? {
            let existing = existing?;
            if existing.deleted {
                continue;
            }
            let existing_val = &existing.values[col_idx];
            if unique_values_equal(new_val, existing_val) {
                return Err(DbError::Execution(format!(
                    "Violation of UNIQUE KEY constraint on column '{}'. Cannot insert duplicate key.",
                    col.name
                )));
            }
        }
    }
    for (uq_name, uq_cols) in &composite_uniques {
        for existing in storage.scan_rows(table_id)? {
            let existing = existing?;
            if existing.deleted {
                continue;
            }
            if key_tuples_equal(new_row, &existing, uq_cols) {
                return Err(composite_unique_error(*uq_name));
            }
        }
    }
    if pk_cols.len() >= 2 {
        for existing in storage.scan_rows(table_id)? {
            let existing = existing?;
            if existing.deleted {
                continue;
            }
            let all_match = pk_cols.iter().all(|&ci| {
                let nv = &new_row.values[ci];
                let ev = &existing.values[ci];
                !nv.is_null()
                    && !ev.is_null()
                    && compare_values(nv, ev) == std::cmp::Ordering::Equal
            });
            if all_match {
                return Err(DbError::Execution(
                    "Violation of PRIMARY KEY constraint. Cannot insert duplicate key.".to_string(),
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn enforce_unique_on_update(
    table: &TableDef,
    storage: &mut dyn Storage,
    table_id: u32,
    updated_row: &StoredRow,
    updated_idx: usize,
) -> Result<(), DbError> {
    let composite_uniques = composite_unique_positions(table);
    if let Some(slice) = storage.get_table_slice(table_id) {
        for (col_idx, col) in table.columns.iter().enumerate().filter(|(_, c)| c.unique) {
            let new_val = &updated_row.values[col_idx];
            for (i, existing) in slice.iter().enumerate() {
                if i == updated_idx || existing.deleted {
                    continue;
                }
                let existing_val = &existing.values[col_idx];
                if unique_values_equal(new_val, existing_val) {
                    return Err(DbError::Execution(format!(
                        "Violation of UNIQUE KEY constraint on column '{}'. Cannot insert duplicate key.",
                        col.name
                    )));
                }
            }
        }
        for (uq_name, uq_cols) in &composite_uniques {
            for (i, existing) in slice.iter().enumerate() {
                if i == updated_idx || existing.deleted {
                    continue;
                }
                if key_tuples_equal(updated_row, existing, uq_cols) {
                    return Err(composite_unique_error(*uq_name));
                }
            }
        }
        let pk_count = table.columns.iter().filter(|c| c.primary_key).count();
        if pk_count >= 2 {
            let pk_cols: Vec<usize> = table
                .columns
                .iter()
                .enumerate()
                .filter(|(_, c)| c.primary_key)
                .map(|(i, _)| i)
                .collect();
            for (i, existing) in slice.iter().enumerate() {
                if i == updated_idx || existing.deleted {
                    continue;
                }
                let all_match = pk_cols.iter().all(|&ci| {
                    let nv = &updated_row.values[ci];
                    let ev = &existing.values[ci];
                    !nv.is_null()
                        && !ev.is_null()
                        && compare_values(nv, ev) == std::cmp::Ordering::Equal
                });
                if all_match {
                    return Err(DbError::Execution(
                        "Violation of PRIMARY KEY constraint. Cannot insert duplicate key."
                            .to_string(),
                    ));
                }
            }
        }
        return Ok(());
    }

    for (col_idx, col) in table.columns.iter().enumerate().filter(|(_, c)| c.unique) {
        let new_val = &updated_row.values[col_idx];
        for (i, existing) in storage.scan_rows(table_id)?.enumerate() {
            let existing = existing?;
            if i == updated_idx || existing.deleted {
                continue;
            }
            let existing_val = &existing.values[col_idx];
            if unique_values_equal(new_val, existing_val) {
                return Err(DbError::Execution(format!(
                    "Violation of UNIQUE KEY constraint on column '{}'. Cannot insert duplicate key.",
                    col.name
                )));
            }
        }
    }
    for (uq_name, uq_cols) in &composite_uniques {
        for (i, existing) in storage.scan_rows(table_id)?.enumerate() {
            let existing = existing?;
            if i == updated_idx || existing.deleted {
                continue;
            }
            if key_tuples_equal(updated_row, &existing, uq_cols) {
                return Err(composite_unique_error(*uq_name));
            }
        }
    }
    let pk_cols: Vec<usize> = table
        .columns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.primary_key)
        .map(|(i, _)| i)
        .collect();
    if pk_cols.len() >= 2 {
        for (i, existing) in storage.scan_rows(table_id)?.enumerate() {
            let existing = existing?;
            if i == updated_idx || existing.deleted {
                continue;
            }
            let all_match = pk_cols.iter().all(|&ci| {
                let nv = &updated_row.values[ci];
                let ev = &existing.values[ci];
                !nv.is_null()
                    && !ev.is_null()
                    && compare_values(nv, ev) == std::cmp::Ordering::Equal
            });
            if all_match {
                return Err(DbError::Execution(
                    "Violation of PRIMARY KEY constraint. Cannot insert duplicate key.".to_string(),
                ));
            }
        }
    }
    Ok(())
}

fn row_matches_filter(
    table: &TableDef,
    row: &StoredRow,
    filter: &Option<Box<Expr>>,
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<bool, DbError> {
    let Some(pred) = filter else {
        return Ok(true);
    };
    let joined = single_row_context(table, row.clone());
    let val =
        super::super::super::evaluator::eval_expr(pred, &joined, ctx, catalog, storage, clock)?;
    Ok(!val.is_null() && truthy(&val))
}

fn index_key_positions(table: &TableDef, idx: &IndexDef) -> Option<Vec<usize>> {
    let mut positions = Vec::with_capacity(idx.column_ids.len());
    for &col_id in &idx.column_ids {
        let pos = table.columns.iter().position(|c| c.id == col_id)?;
        positions.push(pos);
    }
    Some(positions)
}

fn key_tuples_equal_with_table(
    table: &TableDef,
    a: &StoredRow,
    b: &StoredRow,
    positions: &[usize],
) -> bool {
    positions.iter().all(|&pos| {
        let va = &a.values[pos];
        let vb = &b.values[pos];
        match (va.is_null(), vb.is_null()) {
            (true, true) => true,
            (true, false) | (false, true) => false,
            (false, false) => col_values_equal(table, pos, va, vb),
        }
    })
}

fn key_tuples_equal(a: &StoredRow, b: &StoredRow, positions: &[usize]) -> bool {
    positions.iter().all(|&pos| {
        let va = &a.values[pos];
        let vb = &b.values[pos];
        match (va.is_null(), vb.is_null()) {
            (true, true) => true,
            (true, false) | (false, true) => false,
            (false, false) => compare_values(va, vb) == std::cmp::Ordering::Equal,
        }
    })
}

fn can_hash_unique_columns(table: &TableDef, positions: &[usize]) -> bool {
    !positions
        .iter()
        .any(|&ci| matches!(table.columns[ci].data_type, DataType::SqlVariant | DataType::DateTimeOffset))
}

enum UniqueKeySet {
    Single(HashSet<SqlHashKey>),
    Multi(HashSet<Vec<SqlHashKey>>),
}

impl UniqueKeySet {
    fn new(arity: usize) -> Self {
        if arity == 1 {
            Self::Single(HashSet::new())
        } else {
            Self::Multi(HashSet::new())
        }
    }

    fn contains_row(&self, table: &TableDef, row: &StoredRow, positions: &[usize]) -> bool {
        match self {
            Self::Single(set) => {
                set.contains(&col_hash_key(table, positions[0], &row.values[positions[0]]))
            }
            Self::Multi(set) => {
                let tuple: Vec<SqlHashKey> = positions
                    .iter()
                    .map(|&ci| col_hash_key(table, ci, &row.values[ci]))
                    .collect();
                set.contains(&tuple)
            }
        }
    }

    fn insert_row(&mut self, table: &TableDef, row: &StoredRow, positions: &[usize]) -> bool {
        match self {
            Self::Single(set) => {
                set.insert(col_hash_key(table, positions[0], &row.values[positions[0]]))
            }
            Self::Multi(set) => {
                let tuple: Vec<SqlHashKey> = positions
                    .iter()
                    .map(|&ci| col_hash_key(table, ci, &row.values[ci]))
                    .collect();
                set.insert(tuple)
            }
        }
    }

    fn remove_row(&mut self, table: &TableDef, row: &StoredRow, positions: &[usize]) {
        match self {
            Self::Single(set) => {
                set.remove(&col_hash_key(table, positions[0], &row.values[positions[0]]));
            }
            Self::Multi(set) => {
                let tuple: Vec<SqlHashKey> = positions
                    .iter()
                    .map(|&ci| col_hash_key(table, ci, &row.values[ci]))
                    .collect();
                set.remove(&tuple);
            }
        }
    }
}

struct CompiledUniqueIndexCheck {
    index_name: String,
    positions: Vec<usize>,
    filter_predicate: Option<Box<Expr>>,
    seen_keys: Option<UniqueKeySet>,
    pending_filtered: Vec<StoredRow>,
}

/// Statement-scoped validator for unique indexes on a target table.
///
/// Resolves unique index metadata and seeds an O(1) hash set once per statement
/// for unfiltered hashable indexes, avoiding per-row catalog scans and O(N^2)
/// row comparisons. Filtered or non-hashable indexes (`sql_variant`,
/// `datetimeoffset`) fall back to the exact row-scan evaluation path.
pub(crate) struct UniqueIndexBatchValidator {
    checks: Vec<CompiledUniqueIndexCheck>,
}

impl UniqueIndexBatchValidator {
    pub(crate) fn new(
        table: &TableDef,
        catalog: &dyn Catalog,
        storage: &dyn Storage,
        table_id: u32,
    ) -> Result<Self, DbError> {
        let mut checks = Vec::new();
        for idx in catalog
            .get_indexes()
            .iter()
            .filter(|i| i.table_id == table_id && i.is_unique)
        {
            let Some(positions) = index_key_positions(table, idx) else {
                continue;
            };
            let seen_keys = if idx.filter_predicate.is_none()
                && can_hash_unique_columns(table, &positions)
            {
                Some(UniqueKeySet::new(positions.len()))
            } else {
                None
            };
            checks.push(CompiledUniqueIndexCheck {
                index_name: idx.name.clone(),
                positions,
                filter_predicate: idx.filter_predicate.clone(),
                seen_keys,
                pending_filtered: Vec::new(),
            });
        }

        if checks.iter().any(|c| c.seen_keys.is_some()) {
            let mut seed_row = |row: &StoredRow| {
                if row.deleted {
                    return;
                }
                for check in &mut checks {
                    if let Some(ref mut set) = check.seen_keys {
                        set.insert_row(table, row, &check.positions);
                    }
                }
            };
            if let Some(slice) = storage.get_table_slice(table_id) {
                for existing in slice {
                    seed_row(existing);
                }
            } else {
                for existing in storage.scan_rows(table_id)? {
                    let existing = existing?;
                    seed_row(&existing);
                }
            }
        }

        Ok(Self { checks })
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.checks.is_empty()
    }
}

/// Validates a single inserted row against every unique index on `table_id`,
/// using `Storage::check_unique_key_cached` for unfiltered hashable indexes so
/// repeated single-row `INSERT` loops run in O(1) amortized instead of O(N^2).
#[allow(clippy::too_many_arguments)]
pub(crate) fn enforce_unique_indexes_on_single_insert(
    table: &TableDef,
    catalog: &dyn Catalog,
    storage: &mut dyn Storage,
    table_id: u32,
    candidate_row: &StoredRow,
    ctx: &mut ExecutionContext<'_>,
    clock: &dyn Clock,
) -> Result<(), DbError> {
    let mut fallback_checks = Vec::new();
    for idx in catalog
        .get_indexes()
        .iter()
        .filter(|i| i.table_id == table_id && i.is_unique)
    {
        let Some(positions) = index_key_positions(table, idx) else {
            continue;
        };
        if idx.filter_predicate.is_none()
            && can_hash_unique_columns(table, &positions)
            && positions
                .iter()
                .all(|&ci| table.columns[ci].collation.is_none())
        {
            if let Some(exists) =
                storage.check_unique_key_cached(table_id, &positions, false, candidate_row)
            {
                if exists {
                    return Err(duplicate_unique_index_error(table, &idx.name));
                }
                continue;
            }
        }
        fallback_checks.push(CompiledUniqueIndexCheck {
            index_name: idx.name.clone(),
            positions,
            filter_predicate: idx.filter_predicate.clone(),
            seen_keys: None,
            pending_filtered: Vec::new(),
        });
    }
    for check in &fallback_checks {
        enforce_single_unique_index_fallback(
            table,
            check,
            catalog,
            storage,
            table_id,
            candidate_row,
            None,
            ctx,
            clock,
        )?;
    }
    Ok(())
}

impl UniqueIndexBatchValidator {

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn validate_and_record_insert(
        &mut self,
        table: &TableDef,
        catalog: &dyn Catalog,
        storage: &dyn Storage,
        table_id: u32,
        candidate_row: &StoredRow,
        ctx: &mut ExecutionContext<'_>,
        clock: &dyn Clock,
    ) -> Result<(), DbError> {
        if self.checks.is_empty() {
            return Ok(());
        }
        // Validate every unique index before mutating any hash set so a failure
        // never poisons statement-scoped state.
        for check in &self.checks {
            if let Some(ref set) = check.seen_keys {
                if set.contains_row(table, candidate_row, &check.positions) {
                    return Err(duplicate_unique_index_error(table, &check.index_name));
                }
            } else {
                enforce_single_unique_index_fallback(
                    table,
                    check,
                    catalog,
                    storage,
                    table_id,
                    candidate_row,
                    None,
                    ctx,
                    clock,
                )?;
                if check.filter_predicate.is_some()
                    && row_matches_filter(
                        table,
                        candidate_row,
                        &check.filter_predicate,
                        ctx,
                        catalog,
                        storage,
                        clock,
                    )?
                {
                    for prev in &check.pending_filtered {
                        if key_tuples_equal_with_table(table, candidate_row, prev, &check.positions)
                        {
                            return Err(duplicate_unique_index_error(table, &check.index_name));
                        }
                    }
                }
            }
        }
        for check in &mut self.checks {
            if let Some(ref mut set) = check.seen_keys {
                set.insert_row(table, candidate_row, &check.positions);
            } else if check.filter_predicate.is_some()
                && row_matches_filter(
                    table,
                    candidate_row,
                    &check.filter_predicate,
                    ctx,
                    catalog,
                    storage,
                    clock,
                )?
            {
                check.pending_filtered.push(candidate_row.clone());
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn validate_and_record_update(
        &mut self,
        table: &TableDef,
        catalog: &dyn Catalog,
        storage: &dyn Storage,
        table_id: u32,
        old_row: &StoredRow,
        new_row: &StoredRow,
        row_idx: usize,
        ctx: &mut ExecutionContext<'_>,
        clock: &dyn Clock,
    ) -> Result<(), DbError> {
        if self.checks.is_empty() {
            return Ok(());
        }
        let mut changed = vec![false; self.checks.len()];
        for (i, check) in self.checks.iter().enumerate() {
            if let Some(ref set) = check.seen_keys {
                if key_tuples_equal(old_row, new_row, &check.positions) {
                    continue;
                }
                changed[i] = true;
                if set.contains_row(table, new_row, &check.positions) {
                    return Err(duplicate_unique_index_error(table, &check.index_name));
                }
            } else {
                enforce_single_unique_index_fallback(
                    table,
                    check,
                    catalog,
                    storage,
                    table_id,
                    new_row,
                    Some(row_idx),
                    ctx,
                    clock,
                )?;
            }
        }
        for (i, check) in self.checks.iter_mut().enumerate() {
            if changed[i] {
                if let Some(ref mut set) = check.seen_keys {
                    set.remove_row(table, old_row, &check.positions);
                    set.insert_row(table, new_row, &check.positions);
                }
            }
        }
        Ok(())
    }
}

fn duplicate_unique_index_error(table: &TableDef, index_name: &str) -> DbError {
    DbError::Custom {
        class: 14,
        number: 2601,
        message: format!(
            "Cannot insert duplicate key row in object '{}.{}' with unique index '{}'.",
            table.schema_or_dbo(),
            table.name,
            index_name
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn enforce_single_unique_index_fallback(
    table: &TableDef,
    check: &CompiledUniqueIndexCheck,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    table_id: u32,
    candidate_row: &StoredRow,
    skip_row_idx: Option<usize>,
    ctx: &mut ExecutionContext<'_>,
    clock: &dyn Clock,
) -> Result<(), DbError> {
    if !row_matches_filter(
        table,
        candidate_row,
        &check.filter_predicate,
        ctx,
        catalog,
        storage,
        clock,
    )? {
        return Ok(());
    }
    if let Some(slice) = storage.get_table_slice(table_id) {
        for (i, existing) in slice.iter().enumerate() {
            if existing.deleted || skip_row_idx == Some(i) {
                continue;
            }
            if !key_tuples_equal_with_table(table, candidate_row, existing, &check.positions) {
                continue;
            }
            if row_matches_filter(
                table,
                existing,
                &check.filter_predicate,
                ctx,
                catalog,
                storage,
                clock,
            )? {
                return Err(duplicate_unique_index_error(table, &check.index_name));
            }
        }
        return Ok(());
    }
    for (i, existing) in storage.scan_rows(table_id)?.enumerate() {
        let existing = existing?;
        if existing.deleted || skip_row_idx == Some(i) {
            continue;
        }
        if !key_tuples_equal(candidate_row, &existing, &check.positions) {
            continue;
        }
        if row_matches_filter(
            table,
            &existing,
            &check.filter_predicate,
            ctx,
            catalog,
            storage,
            clock,
        )? {
            return Err(duplicate_unique_index_error(table, &check.index_name));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn validate_existing_rows_for_unique_index(
    table: &TableDef,
    index_name: &str,
    col_names: &[String],
    filter_predicate: &Option<Box<Expr>>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    ctx: &mut ExecutionContext<'_>,
    clock: &dyn Clock,
) -> Result<(), DbError> {
    let mut positions = Vec::with_capacity(col_names.len());
    for col in col_names {
        let pos = table
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(col))
            .ok_or_else(|| DbError::column_not_found(col))?;
        positions.push(pos);
    }
    let rows: Vec<StoredRow> = storage
        .scan_rows(table.id)?
        .filter_map(|r| match r {
            Ok(row) if !row.deleted => Some(Ok(row)),
            Ok(_) => None,
            Err(e) => Some(Err(e)),
        })
        .collect::<Result<Vec<_>, DbError>>()?;

    let dup_err = || {
        DbError::Execution(format!(
            "The CREATE UNIQUE INDEX statement terminated because a duplicate key was found for the object name '{}.{}' and the index name '{}'.",
            table.schema_or_dbo(),
            table.name,
            index_name
        ))
    };

    if can_hash_unique_columns(table, &positions) {
        let mut seen = UniqueKeySet::new(positions.len());
        for row in &rows {
            if row_matches_filter(table, row, filter_predicate, ctx, catalog, storage, clock)?
                && !seen.insert_row(table, row, &positions)
            {
                return Err(dup_err());
            }
        }
        return Ok(());
    }

    let mut filtered_rows: Vec<&StoredRow> = Vec::new();
    for row in &rows {
        if row_matches_filter(table, row, filter_predicate, ctx, catalog, storage, clock)? {
            for prev in &filtered_rows {
                if key_tuples_equal(prev, row, &positions) {
                    return Err(dup_err());
                }
            }
            filtered_rows.push(row);
        }
    }
    Ok(())
}

/// Distinguishes auto-created PK/UQ constraint-backing indexes (`PK__...`, `UQ__...`) from
/// explicit unique indexes (`CREATE UNIQUE INDEX` / inline `INDEX ... UNIQUE`).
#[inline]
fn is_constraint_backing_index(idx: &IndexDef) -> bool {
    idx.name.starts_with("PK__") || idx.name.starts_with("UQ__")
}

/// Validates unique indexes (including filtered unique indexes) over a candidate rowset,
/// raising exact SQL Server Error 2601 for explicit unique indexes and 2627 for
/// constraint-backing indexes.
fn validate_unique_indexes_on_rows(
    table: &TableDef,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    rows: &[&StoredRow],
    ctx: &mut ExecutionContext<'_>,
    clock: &dyn Clock,
    explicit_only: bool,
) -> Result<(), DbError> {
    for idx in catalog.get_indexes().iter().filter(|i| {
        i.table_id == table.id && i.is_unique && (!explicit_only || !is_constraint_backing_index(i))
    }) {
        let key_cols: Vec<usize> = idx
            .column_ids
            .iter()
            .filter_map(|&cid| table.columns.iter().position(|c| c.id == cid))
            .collect();
        if key_cols.len() != idx.column_ids.len() || key_cols.is_empty() {
            continue;
        }
        let mut seen = HashSet::new();
        let mut fallback: Vec<&StoredRow> = Vec::new();
        let can_hash = can_hash_unique_columns(table, &key_cols);
        for row in rows {
            if row.deleted {
                continue;
            }
            if idx.filter_predicate.is_some()
                && !row_matches_filter(table, row, &idx.filter_predicate, ctx, catalog, storage, clock)?
            {
                continue;
            }
            if can_hash {
                let key: Vec<SqlHashKey> = key_cols
                    .iter()
                    .map(|&ci| SqlHashKey::from_value(&row.values[ci]))
                    .collect();
                if !seen.insert(key) {
                    return Err(if is_constraint_backing_index(idx) {
                        DbError::Custom {
                            class: 14,
                            number: 2627,
                            message: format!(
                                "Violation of PRIMARY KEY constraint '{}'. Cannot insert duplicate key in object '{}.{}'.",
                                idx.name,
                                table.schema_or_dbo(),
                                table.name
                            ),
                        }
                    } else {
                        DbError::Custom {
                            class: 14,
                            number: 2601,
                            message: format!(
                                "Cannot insert duplicate key row in object '{}.{}' with unique index '{}'.",
                                table.schema_or_dbo(),
                                table.name,
                                idx.name
                            ),
                        }
                    });
                }
            } else {
                for prev in &fallback {
                    if key_cols
                        .iter()
                        .all(|&ci| compare_values(&row.values[ci], &prev.values[ci]) == Ordering::Equal)
                    {
                        return Err(if is_constraint_backing_index(idx) {
                            DbError::Custom {
                                class: 14,
                                number: 2627,
                                message: format!(
                                    "Violation of PRIMARY KEY constraint '{}'. Cannot insert duplicate key in object '{}.{}'.",
                                    idx.name,
                                    table.schema_or_dbo(),
                                    table.name
                                ),
                            }
                        } else {
                            DbError::Custom {
                                class: 14,
                                number: 2601,
                                message: format!(
                                    "Cannot insert duplicate key row in object '{}.{}' with unique index '{}'.",
                                    table.schema_or_dbo(),
                                    table.name,
                                    idx.name
                                ),
                            }
                        });
                    }
                }
                fallback.push(row);
            }
        }
    }
    Ok(())
}

/// Validates a complete post-statement rowset (for example `MERGE`) against all
/// `PRIMARY KEY`, `UNIQUE` constraints, and unique indexes without mutating storage.
pub(crate) fn validate_rows_unique_constraints_and_indexes(
    table: &TableDef,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    rows: &[&StoredRow],
    ctx: &mut ExecutionContext<'_>,
    clock: &dyn Clock,
) -> Result<(), DbError> {
    if rows.is_empty() {
        return Ok(());
    }

    // Check explicit unique indexes (Msg 2601) before PK / UNIQUE constraints (Msg 2627) to
    // match SQL Server 2019 error precedence when both exist on the same column(s), while
    // constraint-backing PK__/UQ__ indexes still raise Msg 2627 via the constraint checks below.
    validate_unique_indexes_on_rows(table, catalog, storage, rows, ctx, clock, true)?;

    // 1. Single-column UNIQUE constraints (NULL == NULL per SQL Server semantics).
    for (col_idx, col) in table.columns.iter().enumerate().filter(|(_, c)| c.unique) {
        if matches!(col.data_type, DataType::SqlVariant | DataType::DateTimeOffset) {
            for (i, a) in rows.iter().enumerate() {
                if a.deleted {
                    continue;
                }
                for b in &rows[..i] {
                    if !b.deleted && compare_values(&a.values[col_idx], &b.values[col_idx]) == Ordering::Equal {
                        return Err(DbError::Execution(format!(
                            "Violation of UNIQUE KEY constraint on column '{}'. Cannot insert duplicate key.",
                            col.name
                        )));
                    }
                }
            }
        } else {
            let mut seen = HashSet::with_capacity(rows.len());
            for row in rows {
                if !row.deleted && !seen.insert(col_hash_key(table, col_idx, &row.values[col_idx])) {
                    return Err(DbError::Custom {
                        class: 14,
                        number: 2627,
                        message: format!(
                            "Violation of UNIQUE KEY constraint on column '{}'. Cannot insert duplicate key.",
                            col.name
                        ),
                    });
                }
            }
        }
    }

    // 2. Composite UNIQUE constraints (NULL == NULL).
    for (uq_name, uq_cols) in composite_unique_positions(table) {
        if can_hash_unique_columns(table, &uq_cols) {
            let mut seen = HashSet::with_capacity(rows.len());
            for row in rows {
                if row.deleted {
                    continue;
                }
                let key: Vec<SqlHashKey> = uq_cols
                    .iter()
                    .map(|&ci| SqlHashKey::from_value(&row.values[ci]))
                    .collect();
                if !seen.insert(key) {
                    return Err(composite_unique_error(uq_name));
                }
            }
        } else {
            for (i, a) in rows.iter().enumerate() {
                if a.deleted {
                    continue;
                }
                for b in &rows[..i] {
                    if !b.deleted
                        && uq_cols
                            .iter()
                            .all(|&ci| compare_values(&a.values[ci], &b.values[ci]) == Ordering::Equal)
                    {
                        return Err(composite_unique_error(uq_name));
                    }
                }
            }
        }
    }

    // 3. Composite PRIMARY KEY (skip tuples with any NULL).
    let pk_cols: Vec<usize> = table
        .columns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.primary_key)
        .map(|(i, _)| i)
        .collect();
    if pk_cols.len() >= 2 {
        if can_hash_unique_columns(table, &pk_cols) {
            let mut seen = HashSet::with_capacity(rows.len());
            for row in rows {
                if row.deleted || pk_cols.iter().any(|&ci| row.values[ci].is_null()) {
                    continue;
                }
                let key: Vec<SqlHashKey> = pk_cols
                    .iter()
                    .map(|&ci| SqlHashKey::from_value(&row.values[ci]))
                    .collect();
                if !seen.insert(key) {
                    return Err(DbError::Execution(
                        "Violation of PRIMARY KEY constraint. Cannot insert duplicate key."
                            .to_string(),
                    ));
                }
            }
        } else {
            for (i, a) in rows.iter().enumerate() {
                if a.deleted || pk_cols.iter().any(|&ci| a.values[ci].is_null()) {
                    continue;
                }
                for b in &rows[..i] {
                    if !b.deleted
                        && pk_cols.iter().all(|&ci| !b.values[ci].is_null())
                        && pk_cols
                            .iter()
                            .all(|&ci| compare_values(&a.values[ci], &b.values[ci]) == Ordering::Equal)
                    {
                        return Err(DbError::Execution(
                            "Violation of PRIMARY KEY constraint. Cannot insert duplicate key."
                                .to_string(),
                        ));
                    }
                }
            }
        }
    }

    // Finally validate any constraint-backing PK__/UQ__ indexes (e.g. single-column PK),
    // raising Msg 2627.
    validate_unique_indexes_on_rows(table, catalog, storage, rows, ctx, clock, false)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{
        CatalogImpl, ColumnDef, IndexDef, IndexRegistry, TableRegistry, UniqueConstraintDef,
    };
    use crate::executor::clock::SystemClock;
    use crate::executor::context::ExecutionContext;
    use crate::executor::session::SessionRuntime;
    use crate::storage::InMemoryStorage;

    fn make_col(
        id: u32,
        name: &str,
        data_type: DataType,
        unique: bool,
        primary_key: bool,
    ) -> ColumnDef {
        ColumnDef {
            id,
            name: name.to_string(),
            data_type,
            nullable: true,
            primary_key,
            unique,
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

    fn make_table(id: u32, name: &str, columns: Vec<ColumnDef>) -> TableDef {
        TableDef {
            id,
            schema_id: 1,
            schema_name: "dbo".to_string(),
            name: name.to_string(),
            columns,
            check_constraints: vec![],
            foreign_keys: vec![],
            unique_constraints: vec![],
        }
    }

    fn row(values: Vec<Value>) -> StoredRow {
        StoredRow {
            values,
            deleted: false,
        }
    }

    fn test_session() -> SessionRuntime<CatalogImpl, InMemoryStorage> {
        SessionRuntime::new()
    }

    #[test]
    fn validate_existing_rows_for_unique_index_detects_dups_nulls_and_case_folding() {
        let mut catalog = CatalogImpl::new();
        let mut storage = InMemoryStorage::default();
        let clock = SystemClock;
        let table = make_table(
            1,
            "Items",
            vec![
                make_col(1, "Id", DataType::Int, false, false),
                make_col(2, "Code", DataType::VarChar { max_len: 20 }, false, false),
            ],
        );
        catalog.register_table(table.clone());
        storage.ensure_table(1).unwrap();
        storage
            .insert_row(1, row(vec![Value::Int(1), Value::VarChar("Alpha".into())]))
            .unwrap();
        storage
            .insert_row(1, row(vec![Value::Int(2), Value::Null]))
            .unwrap();

        let mut rt = test_session();
        let mut ctx = ExecutionContext::from_session(&mut rt, 1, None);
        validate_existing_rows_for_unique_index(
            &table,
            "UX_Code",
            &["Code".to_string()],
            &None,
            &catalog,
            &storage,
            &mut ctx,
            &clock,
        )
        .unwrap();

        // Duplicate NULL fails (SQL Server unique index allows at most one NULL).
        storage
            .insert_row(1, row(vec![Value::Int(3), Value::Null]))
            .unwrap();
        assert!(validate_existing_rows_for_unique_index(
            &table,
            "UX_Code",
            &["Code".to_string()],
            &None,
            &catalog,
            &storage,
            &mut ctx,
            &clock,
        )
        .is_err());

        // Case-insensitive duplicate string fails.
        let mut storage2 = InMemoryStorage::default();
        storage2.ensure_table(1).unwrap();
        storage2
            .insert_row(1, row(vec![Value::Int(1), Value::VarChar("Alpha".into())]))
            .unwrap();
        storage2
            .insert_row(1, row(vec![Value::Int(2), Value::VarChar("ALPHA".into())]))
            .unwrap();
        assert!(validate_existing_rows_for_unique_index(
            &table,
            "UX_Code",
            &["Code".to_string()],
            &None,
            &catalog,
            &storage2,
            &mut ctx,
            &clock,
        )
        .is_err());
    }

    #[test]
    fn unique_index_batch_validator_enforces_atomicity_and_key_moves() {
        let mut catalog = CatalogImpl::new();
        let mut storage = InMemoryStorage::default();
        let clock = SystemClock;
        let table = make_table(
            1,
            "Events",
            vec![
                make_col(1, "Grp", DataType::Int, false, false),
                make_col(2, "Seq", DataType::Int, false, false),
            ],
        );
        catalog.register_table(table.clone());
        storage.ensure_table(1).unwrap();
        catalog.register_index(IndexDef {
            id: 1,
            schema_id: 1,
            table_id: 1,
            name: "UX_GrpSeq".to_string(),
            column_ids: vec![1, 2],
            is_unique: true,
            is_clustered: true,
            filter_predicate: None,
        });
        storage
            .insert_row(1, row(vec![Value::Int(1), Value::Int(10)]))
            .unwrap();
        storage
            .insert_row(1, row(vec![Value::Int(1), Value::Int(20)]))
            .unwrap();

        let mut rt = test_session();
        let mut ctx = ExecutionContext::from_session(&mut rt, 1, None);
        let mut validator =
            UniqueIndexBatchValidator::new(&table, &catalog, &storage, 1).unwrap();
        assert!(!validator.is_empty());

        assert!(validator
            .validate_and_record_insert(
                &table,
                &catalog,
                &storage,
                1,
                &row(vec![Value::Int(1), Value::Int(10)]),
                &mut ctx,
                &clock,
            )
            .is_err());

        validator
            .validate_and_record_insert(
                &table,
                &catalog,
                &storage,
                1,
                &row(vec![Value::Int(1), Value::Int(30)]),
                &mut ctx,
                &clock,
            )
            .unwrap();

        let old_r0 = row(vec![Value::Int(1), Value::Int(10)]);
        validator
            .validate_and_record_update(
                &table, &catalog, &storage, 1, &old_r0, &old_r0, 0, &mut ctx, &clock,
            )
            .unwrap();

        assert!(validator
            .validate_and_record_update(
                &table,
                &catalog,
                &storage,
                1,
                &old_r0,
                &row(vec![Value::Int(1), Value::Int(20)]),
                0,
                &mut ctx,
                &clock,
            )
            .is_err());

        validator
            .validate_and_record_update(
                &table,
                &catalog,
                &storage,
                1,
                &old_r0,
                &row(vec![Value::Int(1), Value::Int(40)]),
                0,
                &mut ctx,
                &clock,
            )
            .unwrap();
        validator
            .validate_and_record_update(
                &table,
                &catalog,
                &storage,
                1,
                &row(vec![Value::Int(1), Value::Int(20)]),
                &old_r0,
                1,
                &mut ctx,
                &clock,
            )
            .unwrap();
    }

    #[test]
    fn unique_batch_validator_update_skips_unchanged_and_tracks_moves() {
        let mut storage = InMemoryStorage::default();
        let mut table = make_table(
            1,
            "Nodes",
            vec![
                make_col(1, "Id", DataType::Int, true, true),
                make_col(2, "Grp", DataType::Int, false, false),
                make_col(3, "Code", DataType::Int, false, false),
            ],
        );
        table.unique_constraints.push(UniqueConstraintDef {
            name: Some("UQ_GrpCode".to_string()),
            columns: vec!["Grp".to_string(), "Code".to_string()],
            is_clustered: false,
        });
        let r0 = row(vec![Value::Int(1), Value::Int(10), Value::Int(100)]);
        let r1 = row(vec![Value::Int(2), Value::Int(10), Value::Int(200)]);
        storage.ensure_table(1).unwrap();
        storage.insert_row(1, r0.clone()).unwrap();
        storage.insert_row(1, r1.clone()).unwrap();

        let mut validator = UniqueBatchValidator::new(&table, &storage, 1).unwrap();

        validator
            .validate_and_record_update(&table, &mut storage, 1, &r0, &r0, 0)
            .unwrap();

        let collide = row(vec![Value::Int(1), Value::Int(10), Value::Int(200)]);
        assert!(validator
            .validate_and_record_update(&table, &mut storage, 1, &r0, &collide, 0)
            .is_err());

        let moved = row(vec![Value::Int(1), Value::Int(10), Value::Int(300)]);
        validator
            .validate_and_record_update(&table, &mut storage, 1, &r0, &moved, 0)
            .unwrap();
        let reused = row(vec![Value::Int(2), Value::Int(10), Value::Int(100)]);
        validator
            .validate_and_record_update(&table, &mut storage, 1, &r1, &reused, 1)
            .unwrap();
    }

    #[test]
    fn enforce_unique_indexes_on_single_insert_uses_cache_and_rejects_dups() {
        let mut catalog = CatalogImpl::new();
        let mut storage = InMemoryStorage::default();
        let clock = SystemClock;
        let table = make_table(
            1,
            "IndexedItems",
            vec![
                make_col(1, "Id", DataType::Int, false, false),
                make_col(2, "Val", DataType::Int, false, false),
            ],
        );
        catalog.register_table(table.clone());
        catalog.register_index(IndexDef {
            id: 1,
            schema_id: 1,
            table_id: 1,
            name: "UX_Id".to_string(),
            column_ids: vec![1],
            is_unique: true,
            is_clustered: true,
            filter_predicate: None,
        });
        storage.ensure_table(1).unwrap();

        let mut rt = test_session();
        let mut ctx = ExecutionContext::from_session(&mut rt, 1, None);
        for i in 0..40 {
            let r = row(vec![Value::Int(i), Value::Int(i * 2)]);
            enforce_unique_indexes_on_single_insert(
                &table,
                &catalog,
                &mut storage,
                1,
                &r,
                &mut ctx,
                &clock,
            )
            .unwrap();
            storage.insert_row(1, r).unwrap();
        }
        // Duplicate rejected via warm cache.
        assert!(enforce_unique_indexes_on_single_insert(
            &table,
            &catalog,
            &mut storage,
            1,
            &row(vec![Value::Int(25), Value::Int(999)]),
            &mut ctx,
            &clock,
        )
        .is_err());

        // Delete frees the key.
        storage.delete_row(1, 25).unwrap();
        enforce_unique_indexes_on_single_insert(
            &table,
            &catalog,
            &mut storage,
            1,
            &row(vec![Value::Int(25), Value::Int(999)]),
            &mut ctx,
            &clock,
        )
        .unwrap();
    }

    #[test]
    fn test_validate_rows_unique_index_takes_precedence_over_unique_constraint() {
        let mut catalog = CatalogImpl::new();
        let storage = InMemoryStorage::default();
        let clock = SystemClock;
        let table = make_table(
            1,
            "Mix",
            vec![make_col(1, "K", DataType::Int, false, true)],
        );
        catalog.register_table(table.clone());
        catalog.register_index(IndexDef {
            id: 10,
            schema_id: 1,
            table_id: 1,
            name: "IX_K".to_string(),
            column_ids: vec![1],
            is_clustered: false,
            is_unique: true,
            filter_predicate: None,
        });
        let mut rt = test_session();
        let mut ctx = ExecutionContext::from_session(&mut rt, 1, None);

        let r1 = row(vec![Value::Int(7)]);
        let r2 = row(vec![Value::Int(7)]);
        let err = validate_rows_unique_constraints_and_indexes(
            &table,
            &catalog,
            &storage,
            &[&r1, &r2],
            &mut ctx,
            &clock,
        )
        .unwrap_err();
        assert_eq!(err.number(), 2601);
    }
}

pub mod btree_index;
#[cfg(feature = "persistence")]
mod redb_checkpoint;
#[cfg(feature = "persistence")]
mod redb_index_adapter;
#[cfg(feature = "persistence")]
mod redb_row_storage;
#[cfg(feature = "persistence")]
pub mod redb_storage;
pub use btree_index::{BTreeIndex, IndexStorage};
#[cfg(feature = "persistence")]
pub use redb_storage::RedbStorage;

use std::collections::HashMap;
use std::sync::Arc;

use crate::error::DbError;
use crate::types::Value;
#[cfg(feature = "checkpoint")]
use serde::{Deserialize, Serialize};

pub type StorageRowStream<'a> = Box<dyn Iterator<Item = Result<StoredRow, DbError>> + 'a>;

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "checkpoint", derive(Serialize, Deserialize))]
pub struct StoredRow {
    pub values: Vec<Value>,
    pub deleted: bool,
}

#[derive(Debug, Clone)]
#[cfg_attr(feature = "checkpoint", derive(Serialize, Deserialize))]
pub enum StorageCheckpointData {
    InMemory(HashMap<u32, Vec<StoredRow>>),
    Persistent,
}

#[derive(Debug, Clone)]
pub enum StorageSnapshot {
    /// O(1) copy-on-write snapshot for `InMemoryStorage` (`Arc::clone` of `base` + small `delta`).
    InMemory(InMemoryStorage),
    /// Fallback per-table row snapshot for non-in-memory storage backends.
    Tables(HashMap<u32, Vec<StoredRow>>),
}

pub trait Storage: std::fmt::Debug + Send + Sync {
    fn scan_rows<'a>(&'a self, table_id: u32) -> Result<StorageRowStream<'a>, DbError>;

    fn get_row(&self, table_id: u32, index: usize) -> Result<Option<StoredRow>, DbError>;

    fn get_rows(&self, table_id: u32) -> Result<Vec<StoredRow>, DbError> {
        self.scan_rows(table_id)?.collect()
    }

    /// Returns the total number of stored slots (including tombstones) for `table_id`
    /// without cloning or deserializing row payloads.
    fn row_count(&self, table_id: u32) -> Result<usize, DbError> {
        Ok(self.scan_rows(table_id)?.count())
    }

    /// Zero-copy slice access to all stored rows of `table_id` when backed by in-memory storage.
    fn get_table_slice(&self, _table_id: u32) -> Option<&[Arc<StoredRow>]> {
        None
    }

    fn insert_row(&mut self, table_id: u32, row: StoredRow) -> Result<(), DbError>;
    fn update_row(&mut self, table_id: u32, index: usize, row: StoredRow) -> Result<(), DbError>;
    fn delete_row(&mut self, table_id: u32, index: usize) -> Result<(), DbError>;
    fn replace_table(&mut self, table_id: u32, rows: Vec<StoredRow>) -> Result<(), DbError>;
    /// Appends `value` to the end of every non-deleted row's value vector (and `Value::Null`
    /// is skipped on tombstones). Backends with copy-on-write row storage mutate unshared rows
    /// in place with zero `StoredRow` or `Arc` reallocations.
    fn append_column_value(&mut self, table_id: u32, value: Value) -> Result<(), DbError> {
        let mut rows_vec = self.scan_rows(table_id)?.collect::<Result<Vec<_>, DbError>>()?;
        for row in rows_vec.iter_mut() {
            row.values.push(if row.deleted {
                Value::Null
            } else {
                value.clone()
            });
        }
        self.replace_table(table_id, rows_vec)
    }
    /// Removes the value at `col_idx` from every stored row of `table_id`. Backends with
    /// copy-on-write row storage mutate unshared rows in place.
    fn remove_column_at(&mut self, table_id: u32, col_idx: usize) -> Result<(), DbError> {
        let mut rows_vec = self.scan_rows(table_id)?.collect::<Result<Vec<_>, DbError>>()?;
        for row in rows_vec.iter_mut() {
            if col_idx < row.values.len() {
                row.values.remove(col_idx);
            }
        }
        self.replace_table(table_id, rows_vec)
    }
    fn clear_table(&mut self, table_id: u32) -> Result<(), DbError>;
    fn remove_table(&mut self, table_id: u32) -> Result<(), DbError>;
    fn ensure_table(&mut self, table_id: u32) -> Result<(), DbError>;

    fn clone_boxed(&self) -> Box<dyn Storage>;

    /// Captures a fast snapshot of storage state (O(1) `Arc` clone for `InMemoryStorage`).
    /// Returns `None` when the backend requires a catalog-guided per-table copy.
    fn take_fast_snapshot(&self) -> Option<StorageSnapshot> {
        None
    }

    /// Restores storage state from a snapshot captured by `take_fast_snapshot`, preserving
    /// any table IDs in `preserve_table_ids` (e.g. table variables that survive `ROLLBACK`).
    fn restore_fast_snapshot(
        &mut self,
        _snapshot: &StorageSnapshot,
        _preserve_table_ids: &std::collections::HashSet<u32>,
    ) -> Result<bool, DbError> {
        Ok(false)
    }

    /// Checks whether `candidate`'s key already exists under a unique constraint on
    /// `(table_id, cols)` using a storage-maintained hash cache when available.
    /// When `ignore_nulls` is `true` (composite PRIMARY KEY semantics), keys containing
    /// any NULL are neither indexed nor considered duplicates.
    /// Returns `None` if caching is unavailable or skipped (e.g. small table).
    fn check_unique_key_cached(
        &mut self,
        _table_id: u32,
        _cols: &[usize],
        _ignore_nulls: bool,
        _candidate: &StoredRow,
    ) -> Option<bool> {
        None
    }

    fn as_index_storage(&self) -> Option<&dyn IndexStorage> {
        None
    }
    fn as_index_storage_mut(&mut self) -> Option<&mut dyn IndexStorage> {
        None
    }

    /// Merges changes made in `workspace` relative to `base` into `self` during
    /// a concurrent transaction commit.
    fn merge_workspace(&mut self, workspace: Self, _base: &Self)
    where
        Self: Sized,
    {
        *self = workspace;
    }
}

pub trait CheckpointableStorage: Storage {
    fn get_checkpoint_data(&self) -> StorageCheckpointData;
    fn restore_from_checkpoint(&mut self, data: StorageCheckpointData) -> Result<(), DbError>;
    fn clone_checkpointable(&self) -> Box<dyn CheckpointableStorage>;
}

/// Copy-on-write in-memory table storage backed by a shared immutable `base` map
/// plus a small per-fork `delta` overlay (`None` = deleted table, `Some(rows)` = added/modified).
///
/// - Before any clone (`Arc::strong_count(&self.base) == 1 && self.delta.is_empty()`),
///   mutations update `base` directly in place with zero overlay overhead.
/// - After `clone()` / `fork_isolated()`, mutations record only touched table IDs in
///   `delta` in O(1), avoiding cloning the full `base` HashMap on every fork or transaction.
type SharedTableRows = Arc<Vec<Arc<StoredRow>>>;
type UniqueCacheEntry = (Vec<usize>, bool, CachedUniqueKeySet);

const UNIQUE_CACHE_MIN_ROWS: usize = 16;

#[derive(Debug)]
enum CachedUniqueKeySet {
    Single(std::collections::HashSet<crate::executor::value_ops::SqlHashKey>),
    Multi(std::collections::HashSet<Vec<crate::executor::value_ops::SqlHashKey>>),
}

impl CachedUniqueKeySet {
    fn new(arity: usize) -> Self {
        if arity == 1 {
            Self::Single(std::collections::HashSet::new())
        } else {
            Self::Multi(std::collections::HashSet::new())
        }
    }

    fn contains_row(&self, row: &StoredRow, cols: &[usize], ignore_nulls: bool) -> bool {
        if ignore_nulls && cols.iter().any(|&ci| row.values[ci].is_null()) {
            return false;
        }
        match self {
            Self::Single(set) => set.contains(&crate::executor::value_ops::SqlHashKey::from_value(
                &row.values[cols[0]],
            )),
            Self::Multi(set) => {
                let tuple: Vec<_> = cols
                    .iter()
                    .map(|&ci| crate::executor::value_ops::SqlHashKey::from_value(&row.values[ci]))
                    .collect();
                set.contains(&tuple)
            }
        }
    }

    fn insert_row(&mut self, row: &StoredRow, cols: &[usize], ignore_nulls: bool) {
        if ignore_nulls && cols.iter().any(|&ci| row.values[ci].is_null()) {
            return;
        }
        match self {
            Self::Single(set) => {
                set.insert(crate::executor::value_ops::SqlHashKey::from_value(
                    &row.values[cols[0]],
                ));
            }
            Self::Multi(set) => {
                let tuple: Vec<_> = cols
                    .iter()
                    .map(|&ci| crate::executor::value_ops::SqlHashKey::from_value(&row.values[ci]))
                    .collect();
                set.insert(tuple);
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct InMemoryStorage {
    base: Arc<HashMap<u32, SharedTableRows>>,
    delta: HashMap<u32, Option<SharedTableRows>>,
    /// Lazily populated per-table hash sets accelerating repeated single-row
    /// `INSERT` unique/PK checks from O(N^2) to O(N). Cleared on clone, snapshot
    /// restore, and any non-insert mutation on the table.
    unique_cache: HashMap<u32, Vec<UniqueCacheEntry>>,
}

impl Clone for InMemoryStorage {
    fn clone(&self) -> Self {
        Self {
            base: Arc::clone(&self.base),
            delta: self.delta.clone(),
            unique_cache: HashMap::new(),
        }
    }
}

impl InMemoryStorage {
    #[inline]
    fn is_unshared(&self) -> bool {
        self.delta.is_empty() && Arc::strong_count(&self.base) == 1
    }

    #[inline]
    fn get_table(&self, table_id: u32) -> Option<&Arc<Vec<Arc<StoredRow>>>> {
        if !self.delta.is_empty() {
            if let Some(entry) = self.delta.get(&table_id) {
                return entry.as_ref();
            }
        }
        self.base.get(&table_id)
    }

    fn get_table_mut_arc(&mut self, table_id: u32) -> Option<&mut Arc<Vec<Arc<StoredRow>>>> {
        if self.is_unshared() {
            return Arc::make_mut(&mut self.base).get_mut(&table_id);
        }
        use std::collections::hash_map::Entry;
        match self.delta.entry(table_id) {
            Entry::Occupied(entry) => entry.into_mut().as_mut(),
            Entry::Vacant(entry) => {
                let base_arc = self.base.get(&table_id)?;
                entry.insert(Some(Arc::clone(base_arc))).as_mut()
            }
        }
    }

    fn materialized_tables(&self) -> HashMap<u32, &[Arc<StoredRow>]> {
        let mut out: HashMap<u32, &[Arc<StoredRow>]> =
            HashMap::with_capacity(self.base.len() + self.delta.len());
        for (&k, v) in self.base.iter() {
            out.insert(k, v.as_slice());
        }
        for (&k, v) in &self.delta {
            match v {
                Some(rows) => {
                    out.insert(k, rows.as_slice());
                }
                None => {
                    out.remove(&k);
                }
            }
        }
        out
    }

    /// Returns `true` if `self` and `other` share the exact same underlying `base` map pointer.
    #[doc(hidden)]
    pub fn shares_base_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.base, &other.base)
    }
}

#[cfg(feature = "checkpoint")]
impl Serialize for InMemoryStorage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            tables: HashMap<u32, Vec<&'a StoredRow>>,
        }
        let tables = self
            .materialized_tables()
            .into_iter()
            .map(|(k, slice)| (k, slice.iter().map(|r| r.as_ref()).collect()))
            .collect();
        Wire { tables }.serialize(serializer)
    }
}

#[cfg(feature = "checkpoint")]
impl<'de> Deserialize<'de> for InMemoryStorage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            tables: HashMap<u32, Vec<StoredRow>>,
        }
        let wire = Wire::deserialize(deserializer)?;
        Ok(Self {
            base: Arc::new(
                wire.tables
                    .into_iter()
                    .map(|(k, v)| (k, Arc::new(v.into_iter().map(Arc::new).collect())))
                    .collect(),
            ),
            delta: HashMap::new(),
            unique_cache: HashMap::new(),
        })
    }
}

impl Storage for InMemoryStorage {
    fn scan_rows<'a>(&'a self, table_id: u32) -> Result<StorageRowStream<'a>, DbError> {
        let rows = self
            .get_table(table_id)
            .ok_or_else(|| DbError::Storage(format!("table {} not found in storage", table_id)))?;

        Ok(Box::new(rows.iter().map(|r| Ok(r.as_ref().clone()))))
    }

    fn get_row(&self, table_id: u32, index: usize) -> Result<Option<StoredRow>, DbError> {
        let rows = self
            .get_table(table_id)
            .ok_or_else(|| DbError::Storage(format!("table {} not found", table_id)))?;
        Ok(rows.get(index).map(|r| r.as_ref().clone()))
    }

    fn row_count(&self, table_id: u32) -> Result<usize, DbError> {
        self.get_table(table_id)
            .map(|rows| rows.len())
            .ok_or_else(|| DbError::Storage(format!("table {} not found in storage", table_id)))
    }

    fn insert_row(&mut self, table_id: u32, row: StoredRow) -> Result<(), DbError> {
        let has_cache = !self.unique_cache.is_empty();
        let rows = self
            .get_table_mut_arc(table_id)
            .ok_or_else(|| DbError::Storage(format!("table {} not found in storage", table_id)))?;
        if !has_cache {
            Arc::make_mut(rows).push(Arc::new(row));
            return Ok(());
        }
        let arc_row = Arc::new(row);
        Arc::make_mut(rows).push(Arc::clone(&arc_row));
        if let Some(entries) = self.unique_cache.get_mut(&table_id) {
            for (cols, ignore_nulls, set) in entries {
                set.insert_row(&arc_row, cols, *ignore_nulls);
            }
        }
        Ok(())
    }

    fn update_row(&mut self, table_id: u32, index: usize, row: StoredRow) -> Result<(), DbError> {
        let rows = self
            .get_table_mut_arc(table_id)
            .ok_or_else(|| DbError::Storage(format!("table {} not found", table_id)))?;
        if index >= rows.len() {
            return Err(DbError::Storage(format!(
                "index {} out of bounds for table {}",
                index, table_id
            )));
        }
        Arc::make_mut(rows)[index] = Arc::new(row);
        if !self.unique_cache.is_empty() {
            self.unique_cache.remove(&table_id);
        }
        Ok(())
    }

    fn delete_row(&mut self, table_id: u32, index: usize) -> Result<(), DbError> {
        let rows = self
            .get_table_mut_arc(table_id)
            .ok_or_else(|| DbError::Storage(format!("table {} not found", table_id)))?;
        if index >= rows.len() {
            return Err(DbError::Storage(format!(
                "index {} out of bounds for table {}",
                index, table_id
            )));
        }
        let slot = &mut Arc::make_mut(rows)[index];
        if Arc::strong_count(slot) == 1 {
            let row = Arc::make_mut(slot);
            row.deleted = true;
            row.values = Vec::new();
        } else {
            *slot = Arc::new(StoredRow {
                values: Vec::new(),
                deleted: true,
            });
        }
        if !self.unique_cache.is_empty() {
            self.unique_cache.remove(&table_id);
        }
        Ok(())
    }

    fn replace_table(&mut self, table_id: u32, rows: Vec<StoredRow>) -> Result<(), DbError> {
        if self.get_table(table_id).is_none() {
            return Err(DbError::Storage(format!(
                "table {} not found in storage",
                table_id
            )));
        }
        let arc_rows: Vec<Arc<StoredRow>> = rows.into_iter().map(Arc::new).collect();
        if self.is_unshared() {
            Arc::make_mut(&mut self.base).insert(table_id, Arc::new(arc_rows));
        } else {
            self.delta.insert(table_id, Some(Arc::new(arc_rows)));
        }
        self.unique_cache.remove(&table_id);
        Ok(())
    }

    fn append_column_value(&mut self, table_id: u32, value: Value) -> Result<(), DbError> {
        let Some(rows) = self.get_table_mut_arc(table_id) else {
            return Ok(());
        };
        if !rows.is_empty() {
            for slot in Arc::make_mut(rows).iter_mut() {
                let row = Arc::make_mut(slot);
                if row.deleted {
                    row.values.push(Value::Null);
                } else {
                    row.values.push(value.clone());
                }
            }
        }
        if !self.unique_cache.is_empty() {
            self.unique_cache.remove(&table_id);
        }
        Ok(())
    }

    fn remove_column_at(&mut self, table_id: u32, col_idx: usize) -> Result<(), DbError> {
        let Some(rows) = self.get_table_mut_arc(table_id) else {
            return Ok(());
        };
        if !rows.is_empty() {
            for slot in Arc::make_mut(rows).iter_mut() {
                let row = Arc::make_mut(slot);
                if col_idx < row.values.len() {
                    row.values.remove(col_idx);
                }
            }
        }
        if !self.unique_cache.is_empty() {
            self.unique_cache.remove(&table_id);
        }
        Ok(())
    }

    fn clear_table(&mut self, table_id: u32) -> Result<(), DbError> {
        let Some(existing) = self.get_table(table_id) else {
            return Err(DbError::Storage(format!("table {} not found", table_id)));
        };
        if existing.is_empty() {
            return Ok(());
        }
        if self.is_unshared() {
            if let Some(rows) = Arc::make_mut(&mut self.base).get_mut(&table_id) {
                *rows = Arc::new(Vec::new());
            }
        } else {
            self.delta.insert(table_id, Some(Arc::new(Vec::new())));
        }
        self.unique_cache.remove(&table_id);
        Ok(())
    }

    fn ensure_table(&mut self, table_id: u32) -> Result<(), DbError> {
        if self.get_table(table_id).is_some() {
            return Ok(());
        }
        if self.is_unshared() {
            Arc::make_mut(&mut self.base).insert(table_id, Arc::new(Vec::new()));
        } else {
            self.delta.insert(table_id, Some(Arc::new(Vec::new())));
        }
        Ok(())
    }

    fn remove_table(&mut self, table_id: u32) -> Result<(), DbError> {
        if self.get_table(table_id).is_none() {
            return Ok(());
        }
        if self.is_unshared() {
            Arc::make_mut(&mut self.base).remove(&table_id);
        } else if self.base.contains_key(&table_id) {
            self.delta.insert(table_id, None);
        } else {
            self.delta.remove(&table_id);
        }
        self.unique_cache.remove(&table_id);
        Ok(())
    }

    fn clone_boxed(&self) -> Box<dyn Storage> {
        Box::new(self.clone())
    }

    fn take_fast_snapshot(&self) -> Option<StorageSnapshot> {
        Some(StorageSnapshot::InMemory(self.clone()))
    }

    fn restore_fast_snapshot(
        &mut self,
        snapshot: &StorageSnapshot,
        preserve_table_ids: &std::collections::HashSet<u32>,
    ) -> Result<bool, DbError> {
        let StorageSnapshot::InMemory(snap) = snapshot else {
            return Ok(false);
        };
        let mut overrides: Vec<(u32, Arc<Vec<Arc<StoredRow>>>)> = Vec::new();
        for &tid in preserve_table_ids {
            if let Some(cur_rows) = self.get_table(tid) {
                let unchanged = snap
                    .get_table(tid)
                    .is_some_and(|s_rows| Arc::ptr_eq(cur_rows, s_rows));
                if !unchanged {
                    overrides.push((tid, Arc::clone(cur_rows)));
                }
            }
        }
        for (&tid, entry) in &self.delta {
            if entry.is_some()
                && snap.get_table(tid).is_none()
                && !preserve_table_ids.contains(&tid)
            {
                overrides.push((tid, Arc::new(Vec::new())));
            }
        }
        if !Arc::ptr_eq(&self.base, &snap.base) {
            for &tid in self.base.keys() {
                if self.get_table(tid).is_some()
                    && snap.get_table(tid).is_none()
                    && !preserve_table_ids.contains(&tid)
                {
                    overrides.push((tid, Arc::new(Vec::new())));
                }
            }
        }
        self.base = Arc::clone(&snap.base);
        self.delta = snap.delta.clone();
        for (tid, rows) in overrides {
            self.delta.insert(tid, Some(rows));
        }
        self.unique_cache.clear();
        Ok(true)
    }

    fn check_unique_key_cached(
        &mut self,
        table_id: u32,
        cols: &[usize],
        ignore_nulls: bool,
        candidate: &StoredRow,
    ) -> Option<bool> {
        if let Some(entries) = self.unique_cache.get(&table_id) {
            if let Some((_, _, set)) = entries
                .iter()
                .find(|(c, ign, _)| c.as_slice() == cols && *ign == ignore_nulls)
            {
                return Some(set.contains_row(candidate, cols, ignore_nulls));
            }
        }
        let rows = self.get_table(table_id)?;
        if rows.len() < UNIQUE_CACHE_MIN_ROWS {
            return None;
        }
        let mut set = CachedUniqueKeySet::new(cols.len());
        for existing in rows.iter() {
            if !existing.deleted {
                set.insert_row(existing, cols, ignore_nulls);
            }
        }
        let exists = set.contains_row(candidate, cols, ignore_nulls);
        self.unique_cache
            .entry(table_id)
            .or_default()
            .push((cols.to_vec(), ignore_nulls, set));
        Some(exists)
    }

    fn as_index_storage(&self) -> Option<&dyn IndexStorage> {
        None
    }
    fn as_index_storage_mut(&mut self) -> Option<&mut dyn IndexStorage> {
        None
    }

    fn get_table_slice(&self, table_id: u32) -> Option<&[Arc<StoredRow>]> {
        self.get_table(table_id).map(|arc| arc.as_slice())
    }

    fn merge_workspace(&mut self, workspace: Self, base: &Self) {
        if Arc::ptr_eq(&workspace.base, &base.base)
            && workspace.delta.is_empty()
            && base.delta.is_empty()
        {
            return;
        }
        let mut changed: Vec<(u32, Option<SharedTableRows>)> = Vec::new();
        if Arc::ptr_eq(&workspace.base, &base.base) {
            for (&tid, ws_opt) in &workspace.delta {
                let base_opt = base.get_table(tid);
                let unchanged = match (ws_opt.as_ref(), base_opt) {
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    (None, None) => true,
                    _ => false,
                };
                if !unchanged {
                    changed.push((tid, ws_opt.as_ref().map(Arc::clone)));
                }
            }
            for &tid in base.delta.keys() {
                if !workspace.delta.contains_key(&tid) {
                    let ws_opt = workspace.get_table(tid);
                    let base_opt = base.get_table(tid);
                    let unchanged = match (ws_opt, base_opt) {
                        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                        (None, None) => true,
                        _ => false,
                    };
                    if !unchanged {
                        changed.push((tid, ws_opt.map(Arc::clone)));
                    }
                }
            }
        } else {
            let mut all_ids: std::collections::HashSet<u32> = std::collections::HashSet::new();
            all_ids.extend(workspace.base.keys().copied());
            all_ids.extend(workspace.delta.keys().copied());
            all_ids.extend(base.base.keys().copied());
            all_ids.extend(base.delta.keys().copied());
            for tid in all_ids {
                let ws_opt = workspace.get_table(tid);
                let base_opt = base.get_table(tid);
                let unchanged = match (ws_opt, base_opt) {
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    (None, None) => true,
                    _ => false,
                };
                if !unchanged {
                    changed.push((tid, ws_opt.map(Arc::clone)));
                }
            }
        }
        if changed.is_empty() {
            return;
        }
        // Perform 3-way row-level merge when both `self` (latest committed state) and `workspace`
        // diverged from `base` on the same table (e.g., concurrent row-locked workers or snapshot
        // transactions modifying disjoint rows of the same table).
        let merged_changes: Vec<(u32, Option<SharedTableRows>)> = changed
            .into_iter()
            .map(|(tid, opt_ws)| {
                let merged = match (opt_ws, self.get_table(tid), base.get_table(tid)) {
                    (Some(ws_rows), Some(cur_rows), Some(base_rows))
                        if !Arc::ptr_eq(cur_rows, base_rows)
                            && ws_rows.len() >= base_rows.len() =>
                    {
                        let mut out = cur_rows.as_ref().clone();
                        let common = base_rows.len().min(out.len()).min(ws_rows.len());
                        for i in 0..common {
                            if !Arc::ptr_eq(&ws_rows[i], &base_rows[i])
                                && ws_rows[i] != base_rows[i]
                            {
                                out[i] = Arc::clone(&ws_rows[i]);
                            }
                        }
                        if ws_rows.len() > base_rows.len() {
                            out.extend(ws_rows[base_rows.len()..].iter().cloned());
                        }
                        Some(Arc::new(out))
                    }
                    (opt, _, _) => opt,
                };
                (tid, merged)
            })
            .collect();
        if self.is_unshared() {
            let map = Arc::make_mut(&mut self.base);
            for (tid, opt_rows) in merged_changes {
                match opt_rows {
                    Some(rows) => {
                        map.insert(tid, rows);
                    }
                    None => {
                        map.remove(&tid);
                    }
                }
            }
        } else {
            for (tid, opt_rows) in merged_changes {
                match opt_rows {
                    Some(rows) => {
                        self.delta.insert(tid, Some(rows));
                    }
                    None => {
                        if self.base.contains_key(&tid) {
                            self.delta.insert(tid, None);
                        } else {
                            self.delta.remove(&tid);
                        }
                    }
                }
            }
        }
    }
}

impl CheckpointableStorage for InMemoryStorage {
    fn get_checkpoint_data(&self) -> StorageCheckpointData {
        StorageCheckpointData::InMemory(
            self.materialized_tables()
                .into_iter()
                .map(|(k, v)| (k, v.iter().map(|r| r.as_ref().clone()).collect()))
                .collect(),
        )
    }

    fn restore_from_checkpoint(&mut self, data: StorageCheckpointData) -> Result<(), DbError> {
        if let StorageCheckpointData::InMemory(tables) = data {
            self.base = Arc::new(
                tables
                    .into_iter()
                    .map(|(k, v)| (k, Arc::new(v.into_iter().map(Arc::new).collect())))
                    .collect(),
            );
            self.delta.clear();
            Ok(())
        } else {
            Err(DbError::Storage(
                "invalid checkpoint data for InMemoryStorage".into(),
            ))
        }
    }

    fn clone_checkpointable(&self) -> Box<dyn CheckpointableStorage> {
        Box::new(self.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_table_releases_backing_vec_capacity() {
        let mut storage = InMemoryStorage::default();
        storage.ensure_table(1).unwrap();
        for i in 0..10_000i32 {
            storage
                .insert_row(
                    1,
                    StoredRow {
                        values: vec![Value::Int(i)],
                        deleted: false,
                    },
                )
                .unwrap();
        }
        let peak_cap = storage.get_table(1).unwrap().capacity();
        assert!(peak_cap >= 10_000);

        storage.clear_table(1).unwrap();
        let after = storage.get_table(1).unwrap();
        assert!(after.is_empty());
        assert_eq!(after.capacity(), 0);
    }

    #[test]
    fn delete_row_releases_tombstone_payload_and_preserves_snapshots() {
        let mut storage = InMemoryStorage::default();
        storage.ensure_table(1).unwrap();
        storage
            .insert_row(
                1,
                StoredRow {
                    values: vec![Value::Int(1), Value::NVarChar("x".repeat(4096))],
                    deleted: false,
                },
            )
            .unwrap();
        storage
            .insert_row(
                1,
                StoredRow {
                    values: vec![Value::Int(2), Value::NVarChar("y".repeat(4096))],
                    deleted: false,
                },
            )
            .unwrap();

        // Unshared delete frees row payload and Vec capacity in-place.
        storage.delete_row(1, 0).unwrap();
        let slice = storage.get_table_slice(1).unwrap();
        assert!(slice[0].deleted);
        assert!(slice[0].values.is_empty());
        assert_eq!(slice[0].values.capacity(), 0);

        // Snapshot-shared delete preserves snapshot payload while tombstoning the live slot empty.
        let snap = storage.clone();
        storage.delete_row(1, 1).unwrap();
        let live = storage.get_table_slice(1).unwrap();
        assert!(live[1].deleted);
        assert!(live[1].values.is_empty());
        assert_eq!(live[1].values.capacity(), 0);

        let snap_slice = snap.get_table_slice(1).unwrap();
        assert!(!snap_slice[1].deleted);
        assert_eq!(snap_slice[1].values.len(), 2);
    }

    #[test]
    fn append_and_remove_column_preserve_tombstones_and_snapshots() {
        let mut storage = InMemoryStorage::default();
        storage.ensure_table(1).unwrap();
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
                1,
                StoredRow {
                    values: vec![Value::Int(2)],
                    deleted: false,
                },
            )
            .unwrap();
        storage.delete_row(1, 0).unwrap();

        // Unshared in-place append fills live rows with the default value and tombstones with Null.
        storage.append_column_value(1, Value::Int(7)).unwrap();
        let live = storage.get_table_slice(1).unwrap();
        assert_eq!(live[0].values, vec![Value::Null]);
        assert_eq!(live[1].values, vec![Value::Int(2), Value::Int(7)]);

        // Snapshot-shared append and remove must not mutate the captured snapshot.
        let snap = storage.clone();
        storage.append_column_value(1, Value::Int(9)).unwrap();
        storage.remove_column_at(1, 1).unwrap();

        let live_after = storage.get_table_slice(1).unwrap();
        assert_eq!(live_after[1].values, vec![Value::Int(2), Value::Int(9)]);

        let snap_after = snap.get_table_slice(1).unwrap();
        assert_eq!(snap_after[1].values, vec![Value::Int(2), Value::Int(7)]);
    }

    #[test]
    fn append_and_remove_column_invalidate_unique_cache() {
        let mut storage = InMemoryStorage::default();
        storage.ensure_table(1).unwrap();
        let make_row = |a: Value| StoredRow {
            values: vec![a],
            deleted: false,
        };
        for i in 0..20 {
            storage.insert_row(1, make_row(Value::Int(i))).unwrap();
        }
        assert_eq!(
            storage.check_unique_key_cached(1, &[0], false, &make_row(Value::Int(5))),
            Some(true)
        );
        storage.append_column_value(1, Value::Int(42)).unwrap();
        assert!(storage.unique_cache.is_empty());

        let make_row2 = |a: Value, b: Value| StoredRow {
            values: vec![a, b],
            deleted: false,
        };
        assert_eq!(
            storage.check_unique_key_cached(1, &[0], false, &make_row2(Value::Int(5), Value::Int(42))),
            Some(true)
        );
        storage.remove_column_at(1, 1).unwrap();
        assert!(storage.unique_cache.is_empty());
    }

    #[test]
    fn unique_cache_tracks_inserts_and_invalidates_on_mutations_and_clone() {
        let mut storage = InMemoryStorage::default();
        storage.ensure_table(1).unwrap();
        let make_row = |a: Value, b: Value| StoredRow {
            values: vec![a, b],
            deleted: false,
        };

        // Below threshold (< 16 rows): returns None without building cache.
        for i in 0..10 {
            storage
                .insert_row(1, make_row(Value::Int(i), Value::Int(i * 10)))
                .unwrap();
        }
        assert_eq!(
            storage.check_unique_key_cached(1, &[0], false, &make_row(Value::Int(0), Value::Int(0))),
            None
        );

        // Push past threshold (>= 16 rows): builds cache and detects duplicates.
        for i in 10..20 {
            storage
                .insert_row(1, make_row(Value::Int(i), Value::Int(i * 10)))
                .unwrap();
        }
        assert_eq!(
            storage.check_unique_key_cached(1, &[0], false, &make_row(Value::Int(5), Value::Int(0))),
            Some(true)
        );
        assert_eq!(
            storage.check_unique_key_cached(1, &[0], false, &make_row(Value::Int(99), Value::Int(0))),
            Some(false)
        );

        // insert_row updates warm cache directly.
        storage
            .insert_row(1, make_row(Value::Int(99), Value::Int(990)))
            .unwrap();
        assert_eq!(
            storage.check_unique_key_cached(1, &[0], false, &make_row(Value::Int(99), Value::Int(0))),
            Some(true)
        );

        // delete_row invalidates cache so freed key is no longer reported as present.
        storage.delete_row(1, 5).unwrap();
        assert_eq!(
            storage.check_unique_key_cached(1, &[0], false, &make_row(Value::Int(5), Value::Int(0))),
            Some(false)
        );

        // update_row invalidates cache.
        storage
            .update_row(1, 0, make_row(Value::Int(500), Value::Int(0)))
            .unwrap();
        assert_eq!(
            storage.check_unique_key_cached(1, &[0], false, &make_row(Value::Int(0), Value::Int(0))),
            Some(false)
        );
        assert_eq!(
            storage.check_unique_key_cached(1, &[0], false, &make_row(Value::Int(500), Value::Int(0))),
            Some(true)
        );

        // clone starts with an empty cache (zero stale rollback leakage).
        let mut cloned = storage.clone();
        assert!(cloned.unique_cache.is_empty());
        assert_eq!(
            cloned.check_unique_key_cached(1, &[0], false, &make_row(Value::Int(500), Value::Int(0))),
            Some(true)
        );

        // Composite NULL handling: ignore_nulls=true (PK) skips NULL tuples; false (UNIQUE) treats NULLs equal.
        storage
            .insert_row(1, make_row(Value::Int(700), Value::Null))
            .unwrap();
        assert_eq!(
            storage.check_unique_key_cached(1, &[0, 1], true, &make_row(Value::Int(700), Value::Null)),
            Some(false)
        );
        assert_eq!(
            storage.check_unique_key_cached(1, &[0, 1], false, &make_row(Value::Int(700), Value::Null)),
            Some(true)
        );

        // clear_table and remove_table invalidate cache.
        storage.clear_table(1).unwrap();
        assert!(!storage.unique_cache.contains_key(&1));
        storage.remove_table(1).unwrap();
        assert!(!storage.unique_cache.contains_key(&1));
    }

    #[test]
    fn row_count_tracks_inserts_deletes_and_clear() {
        let mut storage = InMemoryStorage::default();
        storage.ensure_table(42).unwrap();
        assert_eq!(storage.row_count(42).unwrap(), 0);
        for i in 0..5 {
            storage
                .insert_row(
                    42,
                    StoredRow {
                        values: vec![Value::Int(i), Value::Int(i)],
                        deleted: false,
                    },
                )
                .unwrap();
        }
        assert_eq!(storage.row_count(42).unwrap(), 5);
        storage.delete_row(42, 2).unwrap();
        // Tombstone slot remains included so row_count matches get_rows().len().
        assert_eq!(storage.row_count(42).unwrap(), 5);
        assert_eq!(storage.get_rows(42).unwrap().len(), 5);
        storage.clear_table(42).unwrap();
        assert_eq!(storage.row_count(42).unwrap(), 0);
        assert!(storage.row_count(999).is_err());
    }
}

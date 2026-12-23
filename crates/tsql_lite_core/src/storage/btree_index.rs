use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ops::Bound;

use chrono::{NaiveDate, NaiveDateTime};

use crate::error::DbError;
use crate::executor::decimal_precision::compare_decimals_exact;
use crate::types::Value;

#[derive(Debug, Clone)]
pub struct IndexKey {
    values: Vec<Value>,
}

fn unwrap_variant_ref(mut v: &Value) -> &Value {
    while let Value::SqlVariant(inner) = v {
        v = inner;
    }
    v
}

fn index_category_rank(v: &Value) -> u8 {
    match v {
        Value::Null => 0,
        Value::Bit(_)
        | Value::TinyInt(_)
        | Value::SmallInt(_)
        | Value::Int(_)
        | Value::BigInt(_)
        | Value::Decimal(_, _)
        | Value::Money(_)
        | Value::SmallMoney(_) => 1,
        Value::Float(_) => 2,
        Value::Char(_) | Value::VarChar(_) | Value::NChar(_) | Value::NVarChar(_) => 3,
        Value::Binary(_) | Value::VarBinary(_) => 4,
        Value::Vector(_) => 5,
        Value::Date(_)
        | Value::Time(_)
        | Value::DateTime(_)
        | Value::DateTime2(_)
        | Value::SmallDateTime(_) => 6,
        Value::DateTimeOffset(_) => 7,
        Value::UniqueIdentifier(_) => 8,
        Value::SqlVariant(inner) => index_category_rank(inner),
    }
}

fn compare_sql_index_strings(a: &str, b: &str) -> Ordering {
    let a = a.trim_end_matches(' ');
    let b = b.trim_end_matches(' ');
    if a.is_ascii() && b.is_ascii() {
        return a
            .bytes()
            .map(|x| x.to_ascii_lowercase())
            .cmp(b.bytes().map(|x| x.to_ascii_lowercase()));
    }
    a.chars()
        .flat_map(char::to_lowercase)
        .cmp(b.chars().flat_map(char::to_lowercase))
}

fn normalize_index_datetime(v: &Value) -> Option<NaiveDateTime> {
    match v {
        Value::Date(d) => d.and_hms_opt(0, 0, 0),
        Value::Time(t) => NaiveDate::from_ymd_opt(1900, 1, 1).map(|d| d.and_time(*t)),
        Value::DateTime(dt) | Value::DateTime2(dt) | Value::SmallDateTime(dt) => Some(*dt),
        _ => None,
    }
}

/// Strict total ordering for `BTreeIndex` keys following SQL Server semantics:
/// - `NULL` sorts first and equals `NULL`.
/// - Exact numeric types (`BIT`..`BIGINT`, `DECIMAL`/`NUMERIC`, `MONEY`/`SMALLMONEY`)
///   compare by exact mathematical value across scales.
/// - `FLOAT` compares by numeric IEEE-754 order with `-0.0 == +0.0` (never raw `u64` bits).
/// - String types compare case-insensitively with trailing ASCII spaces ignored.
/// - Date/time types compare by normalized timestamp.
pub(crate) fn cmp_index_value(a: &Value, b: &Value) -> Ordering {
    // Fast paths for the overwhelmingly common homogeneous key comparisons (zero widening, zero U256).
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => return x.cmp(y),
        (Value::BigInt(x), Value::BigInt(y)) => return x.cmp(y),
        (Value::SmallInt(x), Value::SmallInt(y)) => return x.cmp(y),
        (Value::TinyInt(x), Value::TinyInt(y)) => return x.cmp(y),
        (Value::Bit(x), Value::Bit(y)) => return x.cmp(y),
        (Value::Decimal(xr, xs), Value::Decimal(yr, ys)) if xs == ys => return xr.cmp(yr),
        (Value::Money(x), Value::Money(y)) => return x.cmp(y),
        (Value::SmallMoney(x), Value::SmallMoney(y)) => return x.cmp(y),
        (Value::Float(xb), Value::Float(yb)) => {
            let af = f64::from_bits(*xb);
            let bf = f64::from_bits(*yb);
            return if af == 0.0 && bf == 0.0 {
                Ordering::Equal
            } else {
                af.total_cmp(&bf)
            };
        }
        (Value::VarChar(x), Value::VarChar(y)) | (Value::NVarChar(x), Value::NVarChar(y)) => {
            return compare_sql_index_strings(x, y);
        }
        (Value::Null, Value::Null) => return Ordering::Equal,
        _ => {}
    }

    let a = unwrap_variant_ref(a);
    let b = unwrap_variant_ref(b);
    let ra = index_category_rank(a);
    let rb = index_category_rank(b);
    if ra != rb {
        return ra.cmp(&rb);
    }
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (
            Value::Bit(_)
            | Value::TinyInt(_)
            | Value::SmallInt(_)
            | Value::Int(_)
            | Value::BigInt(_)
            | Value::Decimal(_, _)
            | Value::Money(_)
            | Value::SmallMoney(_),
            Value::Bit(_)
            | Value::TinyInt(_)
            | Value::SmallInt(_)
            | Value::Int(_)
            | Value::BigInt(_)
            | Value::Decimal(_, _)
            | Value::Money(_)
            | Value::SmallMoney(_),
        ) => {
            let (ar, as_) = a.to_decimal_parts();
            let (br, bs) = b.to_decimal_parts();
            compare_decimals_exact(ar, as_, br, bs)
        }
        (Value::Float(ab), Value::Float(bb)) => {
            let af = f64::from_bits(*ab);
            let bf = f64::from_bits(*bb);
            if af == 0.0 && bf == 0.0 {
                Ordering::Equal
            } else {
                af.total_cmp(&bf)
            }
        }
        (
            Value::Char(sa) | Value::VarChar(sa) | Value::NChar(sa) | Value::NVarChar(sa),
            Value::Char(sb) | Value::VarChar(sb) | Value::NChar(sb) | Value::NVarChar(sb),
        ) => compare_sql_index_strings(sa, sb),
        (Value::Binary(ba) | Value::VarBinary(ba), Value::Binary(bb) | Value::VarBinary(bb)) => {
            ba.cmp(bb)
        }
        (Value::Vector(va), Value::Vector(vb)) => va.cmp(vb),
        (
            Value::Date(_)
            | Value::Time(_)
            | Value::DateTime(_)
            | Value::DateTime2(_)
            | Value::SmallDateTime(_),
            Value::Date(_)
            | Value::Time(_)
            | Value::DateTime(_)
            | Value::DateTime2(_)
            | Value::SmallDateTime(_),
        ) => match (normalize_index_datetime(a), normalize_index_datetime(b)) {
            (Some(da), Some(db)) => da.cmp(&db),
            _ => a.to_string_value().cmp(&b.to_string_value()),
        },
        (Value::DateTimeOffset(sa), Value::DateTimeOffset(sb)) => sa.cmp(sb),
        (Value::UniqueIdentifier(ua), Value::UniqueIdentifier(ub)) => ua.cmp(ub),
        _ => a.to_string_value().cmp(&b.to_string_value()),
    }
}

impl PartialEq for IndexKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for IndexKey {}

impl PartialOrd for IndexKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for IndexKey {
    fn cmp(&self, other: &Self) -> Ordering {
        for (a, b) in self.values.iter().zip(&other.values) {
            let ord = cmp_index_value(a, b);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        self.values.len().cmp(&other.values.len())
    }
}

impl IndexKey {
    pub fn new(values: Vec<Value>) -> Self {
        Self { values }
    }

    pub fn from_row(values: &[Value], column_ids: &[u32]) -> Option<Self> {
        let key_values: Vec<Value> = column_ids
            .iter()
            .filter_map(|&cid| values.get(cid as usize).cloned())
            .collect();
        if key_values.len() != column_ids.len() {
            return None;
        }
        Some(Self::new(key_values))
    }

    pub fn as_values(&self) -> &[Value] {
        &self.values
    }
}

#[derive(Debug, Clone)]
pub struct BTreeIndex {
    pub column_ids: Vec<u32>,
    pub is_unique: bool,
    pub is_clustered: bool,
    tree: BTreeMap<IndexKey, Vec<usize>>,
}

impl BTreeIndex {
    pub fn new(column_ids: Vec<u32>, is_unique: bool, is_clustered: bool) -> Self {
        Self {
            column_ids,
            is_unique,
            is_clustered,
            tree: BTreeMap::new(),
        }
    }

    pub fn insert_key(&mut self, row_index: usize, key: IndexKey) -> Result<(), DbError> {
        if self.is_unique && self.tree.contains_key(&key) {
            return Err(DbError::Execution(
                "Cannot insert duplicate key in unique index".into(),
            ));
        }
        self.tree.entry(key).or_default().push(row_index);
        Ok(())
    }

    pub fn delete_key(&mut self, row_index: usize, key: &IndexKey) -> Result<(), DbError> {
        if let Some(indices) = self.tree.get_mut(key) {
            if let Some(pos) = indices.iter().position(|&i| i == row_index) {
                indices.remove(pos);
                if indices.is_empty() {
                    self.tree.remove(key);
                }
            }
        }
        Ok(())
    }

    pub fn insert(&mut self, row_index: usize, row_values: &[Value]) -> Result<(), DbError> {
        let key = IndexKey::from_row(row_values, &self.column_ids)
            .ok_or_else(|| DbError::Storage("failed to extract index key from row".into()))?;
        self.insert_key(row_index, key)
    }

    pub fn delete(&mut self, row_index: usize, row_values: &[Value]) -> Result<(), DbError> {
        let key = IndexKey::from_row(row_values, &self.column_ids)
            .ok_or_else(|| DbError::Storage("failed to extract index key from row".into()))?;
        self.delete_key(row_index, &key)
    }

    pub fn update(
        &mut self,
        old_row_index: usize,
        old_values: &[Value],
        new_row_index: usize,
        new_values: &[Value],
    ) -> Result<(), DbError> {
        self.delete(old_row_index, old_values)?;
        self.insert(new_row_index, new_values)
    }

    pub fn seek(&self, key: &Value) -> Option<&Vec<usize>> {
        let search_key = IndexKey::new(vec![key.clone()]);
        self.tree.get(&search_key)
    }

    pub fn seek_range(
        &self,
        lower: Option<&Value>,
        upper: Option<&Value>,
    ) -> Vec<(IndexKey, Vec<usize>)> {
        if let (Some(lo), Some(hi)) = (lower, upper) {
            if cmp_index_value(lo, hi) == Ordering::Greater {
                return Vec::new();
            }
        }

        let start_bound = match lower {
            Some(lo) => Bound::Included(IndexKey::new(vec![lo.clone()])),
            None => Bound::Unbounded,
        };
        let mut result = Vec::new();
        for (k, v) in self.tree.range((start_bound, Bound::Unbounded)) {
            if let Some(hi) = upper {
                let Some(first) = k.as_values().first() else {
                    continue;
                };
                if cmp_index_value(first, hi) == Ordering::Greater {
                    break;
                }
            }
            result.push((k.clone(), v.clone()));
        }
        result
    }

    pub fn seek_range_indices(&self, lower: Option<&Value>, upper: Option<&Value>) -> Vec<usize> {
        if let (Some(lo), Some(hi)) = (lower, upper) {
            if cmp_index_value(lo, hi) == Ordering::Greater {
                return Vec::new();
            }
        }

        let start_bound = match lower {
            Some(lo) => Bound::Included(IndexKey::new(vec![lo.clone()])),
            None => Bound::Unbounded,
        };
        let mut result = Vec::new();
        for (k, v) in self.tree.range((start_bound, Bound::Unbounded)) {
            if let Some(hi) = upper {
                let Some(first) = k.as_values().first() else {
                    continue;
                };
                if cmp_index_value(first, hi) == Ordering::Greater {
                    break;
                }
            }
            result.extend_from_slice(v);
        }
        result
    }

    pub fn all_entries(&self) -> Vec<(IndexKey, Vec<usize>)> {
        self.tree
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.tree.is_empty()
    }

    pub fn clear(&mut self) {
        self.tree.clear();
    }

    pub fn rebuild_from_rows(&mut self, rows: &[(usize, &[Value])]) -> Result<(), DbError> {
        self.clear();
        for (idx, values) in rows {
            self.insert(*idx, values)?;
        }
        Ok(())
    }
}

pub trait IndexStorage: Send + Sync {
    fn register_index(
        &mut self,
        table_id: u32,
        index_id: u32,
        column_ids: Vec<u32>,
        is_unique: bool,
        is_clustered: bool,
    );
    fn get_index(&self, table_id: u32, index_id: u32) -> Option<&BTreeIndex>;
    fn get_index_mut(&mut self, table_id: u32, index_id: u32) -> Option<&mut BTreeIndex>;
    fn seek_index(&self, table_id: u32, index_id: u32, key: &Value) -> Result<Vec<usize>, DbError>;
    fn seek_index_range(
        &self,
        table_id: u32,
        index_id: u32,
        lower: Option<&Value>,
        upper: Option<&Value>,
    ) -> Result<Vec<(Value, Vec<usize>)>, DbError>;
    fn seek_index_range_indices(
        &self,
        table_id: u32,
        index_id: u32,
        lower: Option<&Value>,
        upper: Option<&Value>,
    ) -> Result<Vec<usize>, DbError> {
        let entries = self.seek_index_range(table_id, index_id, lower, upper)?;
        Ok(entries.into_iter().flat_map(|(_, idx)| idx).collect())
    }
    fn insert_index_entry(
        &mut self,
        table_id: u32,
        index_id: u32,
        key: Value,
        row_index: usize,
    ) -> Result<(), DbError>;
    fn delete_index_entry(
        &mut self,
        table_id: u32,
        index_id: u32,
        key: &Value,
        row_index: usize,
    ) -> Result<(), DbError>;
    fn rebuild_index(
        &mut self,
        table_id: u32,
        index_id: u32,
        entries: Vec<(Value, usize)>,
    ) -> Result<(), DbError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn brute_seek_range(
        index: &BTreeIndex,
        lower: Option<&Value>,
        upper: Option<&Value>,
    ) -> Vec<(IndexKey, Vec<usize>)> {
        index
            .all_entries()
            .into_iter()
            .filter(|(k, _)| {
                let Some(first) = k.as_values().first() else {
                    return false;
                };
                lower.is_none_or(|lo| cmp_index_value(first, lo) != Ordering::Less)
                    && upper.is_none_or(|hi| cmp_index_value(first, hi) != Ordering::Greater)
            })
            .collect()
    }

    #[test]
    fn seek_range_matches_linear_scan_oracle_and_composite_keys() {
        let mut single = BTreeIndex::new(vec![0], true, true);
        for i in 0..50i32 {
            single
                .insert_key(i as usize, IndexKey::new(vec![Value::Int(i)]))
                .unwrap();
        }
        let bounds = [
            (Some(Value::Int(10)), Some(Value::Int(20))),
            (Some(Value::Int(10)), Some(Value::Int(10))),
            (Some(Value::Int(30)), Some(Value::Int(10))),
            (Some(Value::Int(45)), None),
            (None, Some(Value::Int(5))),
            (None, None),
        ];
        for (lo, hi) in &bounds {
            assert_eq!(
                single.seek_range(lo.as_ref(), hi.as_ref()),
                brute_seek_range(&single, lo.as_ref(), hi.as_ref()),
                "mismatch for bounds lo={lo:?} hi={hi:?}"
            );
        }

        let mut composite = BTreeIndex::new(vec![0, 1], true, true);
        for a in 0..10i32 {
            for b in 0..3i32 {
                composite
                    .insert_key(
                        (a * 3 + b) as usize,
                        IndexKey::new(vec![Value::Int(a), Value::Int(b)]),
                    )
                    .unwrap();
            }
        }
        assert_eq!(
            composite.seek_range(Some(&Value::Int(3)), Some(&Value::Int(6))),
            brute_seek_range(&composite, Some(&Value::Int(3)), Some(&Value::Int(6)))
        );
    }
}

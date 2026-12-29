use crate::ast::Expr;
use crate::error::DbError;
use crate::types::Value;

use std::collections::HashSet;

use super::clock::Clock;
use super::context::ExecutionContext;
use super::evaluator::eval_expr;
pub use super::model::Group;
use super::model::JoinedRow;
use super::string_norm::normalize_identifier;
use super::value_ops::{compare_values, SqlHashKey};
use crate::catalog::Catalog;
use crate::storage::Storage;

/// Typed enum for aggregate functions, replacing string-based dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggregateFn {
    Count,
    CountDistinct,
    CountBig,
    CountBigDistinct,
    Sum,
    SumDistinct,
    Avg,
    AvgDistinct,
    Min,
    Max,
    Stdev,
    StdevDistinct,
    Stdevp,
    StdevpDistinct,
    Var,
    VarDistinct,
    Varp,
    VarpDistinct,
    ChecksumAgg,
    ChecksumAggDistinct,
    StringAgg,
    JsonObjectAggNull,
    JsonObjectAggAbsent,
    JsonArrayAggAbsent,
    JsonArrayAggNull,
    ApproxCountDistinct,
    ApproxPercentileCont,
    ApproxPercentileDisc,
}

impl AggregateFn {
    /// Parse an aggregate function name (case-insensitive) into a typed enum.
    pub fn from_name(name: &str) -> Option<Self> {
        match normalize_identifier(name).as_str() {
            "COUNT" => Some(AggregateFn::Count),
            "COUNT_DISTINCT" => Some(AggregateFn::CountDistinct),
            "COUNT_BIG" => Some(AggregateFn::CountBig),
            "COUNT_BIG_DISTINCT" => Some(AggregateFn::CountBigDistinct),
            "SUM" => Some(AggregateFn::Sum),
            "SUM_DISTINCT" => Some(AggregateFn::SumDistinct),
            "AVG" => Some(AggregateFn::Avg),
            "AVG_DISTINCT" => Some(AggregateFn::AvgDistinct),
            "MIN" => Some(AggregateFn::Min),
            "MAX" => Some(AggregateFn::Max),
            "STDEV" => Some(AggregateFn::Stdev),
            "STDEV_DISTINCT" => Some(AggregateFn::StdevDistinct),
            "STDEVP" => Some(AggregateFn::Stdevp),
            "STDEVP_DISTINCT" => Some(AggregateFn::StdevpDistinct),
            "VAR" => Some(AggregateFn::Var),
            "VAR_DISTINCT" => Some(AggregateFn::VarDistinct),
            "VARP" => Some(AggregateFn::Varp),
            "VARP_DISTINCT" => Some(AggregateFn::VarpDistinct),
            "CHECKSUM_AGG" => Some(AggregateFn::ChecksumAgg),
            "CHECKSUM_AGG_DISTINCT" => Some(AggregateFn::ChecksumAggDistinct),
            "STRING_AGG" => Some(AggregateFn::StringAgg),
            "JSON_OBJECTAGG" | "__JSON_OBJECTAGG_NULL" => Some(AggregateFn::JsonObjectAggNull),
            "__JSON_OBJECTAGG_ABSENT" => Some(AggregateFn::JsonObjectAggAbsent),
            "JSON_ARRAYAGG" | "__JSON_ARRAYAGG_ABSENT" => Some(AggregateFn::JsonArrayAggAbsent),
            "__JSON_ARRAYAGG_NULL" => Some(AggregateFn::JsonArrayAggNull),
            "APPROX_COUNT_DISTINCT" => Some(AggregateFn::ApproxCountDistinct),
            "APPROX_PERCENTILE_CONT" => Some(AggregateFn::ApproxPercentileCont),
            "APPROX_PERCENTILE_DISC" => Some(AggregateFn::ApproxPercentileDisc),
            _ => None,
        }
    }
}

pub(super) fn expr_has_column_ref(expr: &Expr) -> bool {
    match expr {
        Expr::Identifier(name) => !name.starts_with('@'),
        Expr::QualifiedIdentifier(_) | Expr::Wildcard | Expr::QualifiedWildcard(_) => true,
        Expr::Binary { left, right, .. } => {
            expr_has_column_ref(left) || expr_has_column_ref(right)
        }
        Expr::Unary { expr: inner, .. }
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::Cast { expr: inner, .. }
        | Expr::TryCast { expr: inner, .. }
        | Expr::Convert { expr: inner, .. }
        | Expr::TryConvert { expr: inner, .. } => expr_has_column_ref(inner),
        Expr::FunctionCall { args, .. } => args.iter().any(expr_has_column_ref),
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            operand.as_deref().is_some_and(expr_has_column_ref)
                || when_clauses
                    .iter()
                    .any(|wc| expr_has_column_ref(&wc.condition) || expr_has_column_ref(&wc.result))
                || else_result.as_deref().is_some_and(expr_has_column_ref)
        }
        _ => false,
    }
}

pub fn sort_group_for_within_group(
    group: &Group,
    order_by: &[crate::ast::OrderByExpr],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Group, DbError> {
    if group.rows.is_empty() {
        for item in order_by {
            if !expr_has_column_ref(&item.expr) {
                let _ = eval_expr(&item.expr, &[], ctx, catalog, storage, clock)?;
            }
        }
        return Ok(group.clone());
    }
    let mut keyed: Vec<(Vec<Value>, JoinedRow)> = Vec::with_capacity(group.rows.len());
    for row in &group.rows {
        let mut keys = Vec::with_capacity(order_by.len());
        for item in order_by {
            keys.push(eval_expr(&item.expr, row, ctx, catalog, storage, clock)?);
        }
        keyed.push((keys, row.clone()));
    }
    keyed.sort_by(|(ka, _), (kb, _)| {
        for (i, item) in order_by.iter().enumerate() {
            let ord = compare_values(&ka[i], &kb[i]);
            if ord != std::cmp::Ordering::Equal {
                return if item.asc { ord } else { ord.reverse() };
            }
        }
        std::cmp::Ordering::Equal
    });
    Ok(Group {
        key: group.key.clone(),
        rows: keyed.into_iter().map(|(_, r)| r).collect(),
    })
}

pub struct RegisteredAggregate {
    pub name: &'static str,
    pub min_version: crate::version::SqlServerVersion,
}

pub const REGISTERED_AGGREGATES: &[RegisteredAggregate] = &[
    RegisteredAggregate { name: "COUNT", min_version: crate::version::SqlServerVersion::Sql2019 },
    RegisteredAggregate { name: "COUNT_BIG", min_version: crate::version::SqlServerVersion::Sql2019 },
    RegisteredAggregate { name: "SUM", min_version: crate::version::SqlServerVersion::Sql2019 },
    RegisteredAggregate { name: "AVG", min_version: crate::version::SqlServerVersion::Sql2019 },
    RegisteredAggregate { name: "MIN", min_version: crate::version::SqlServerVersion::Sql2019 },
    RegisteredAggregate { name: "MAX", min_version: crate::version::SqlServerVersion::Sql2019 },
    RegisteredAggregate { name: "STDEV", min_version: crate::version::SqlServerVersion::Sql2019 },
    RegisteredAggregate { name: "STDEVP", min_version: crate::version::SqlServerVersion::Sql2019 },
    RegisteredAggregate { name: "VAR", min_version: crate::version::SqlServerVersion::Sql2019 },
    RegisteredAggregate { name: "VARP", min_version: crate::version::SqlServerVersion::Sql2019 },
    RegisteredAggregate { name: "CHECKSUM_AGG", min_version: crate::version::SqlServerVersion::Sql2019 },
    RegisteredAggregate { name: "STRING_AGG", min_version: crate::version::SqlServerVersion::Sql2019 },
    RegisteredAggregate { name: "APPROX_COUNT_DISTINCT", min_version: crate::version::SqlServerVersion::Sql2019 },
    RegisteredAggregate { name: "APPROX_PERCENTILE_CONT", min_version: crate::version::SqlServerVersion::Sql2022 },
    RegisteredAggregate { name: "APPROX_PERCENTILE_DISC", min_version: crate::version::SqlServerVersion::Sql2022 },
    RegisteredAggregate { name: "JSON_OBJECTAGG", min_version: crate::version::SqlServerVersion::Sql2025 },
    RegisteredAggregate { name: "JSON_ARRAYAGG", min_version: crate::version::SqlServerVersion::Sql2025 },
];

pub fn is_aggregate_function(name: &str) -> bool {
    AggregateFn::from_name(name).is_some()
}

/// Centralized aggregate dispatch. Returns None if the function is not a recognized aggregate.
/// This enables OCP: add new aggregates here without modifying caller code.
#[allow(clippy::too_many_arguments)]
pub fn dispatch_aggregate(
    name: &str,
    args: &[Expr],
    within_group: Option<&[crate::ast::OrderByExpr]>,
    group: &Group,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Option<Result<Value, DbError>> {
    let agg = AggregateFn::from_name(name)?;
    match agg {
        AggregateFn::Count | AggregateFn::CountBig => Some(Ok(eval_aggregate_count(
            args, group, ctx, catalog, storage, clock,
        ))),
        AggregateFn::CountDistinct
        | AggregateFn::CountBigDistinct
        | AggregateFn::ApproxCountDistinct => Some(Ok(eval_aggregate_count_distinct(
            args, group, ctx, catalog, storage, clock,
        ))),
        AggregateFn::Sum => Some(eval_aggregate_sum_inner(
            args, false, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::SumDistinct => Some(eval_aggregate_sum_inner(
            args, true, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::Avg => Some(eval_aggregate_avg_inner(
            args, false, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::AvgDistinct => Some(eval_aggregate_avg_inner(
            args, true, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::Min => Some(eval_aggregate_min(
            args, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::Max => Some(eval_aggregate_max(
            args, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::Stdev => Some(eval_aggregate_stat(
            args, true, true, false, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::StdevDistinct => Some(eval_aggregate_stat(
            args, true, true, true, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::Stdevp => Some(eval_aggregate_stat(
            args, false, true, false, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::StdevpDistinct => Some(eval_aggregate_stat(
            args, false, true, true, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::Var => Some(eval_aggregate_stat(
            args, true, false, false, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::VarDistinct => Some(eval_aggregate_stat(
            args, true, false, true, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::Varp => Some(eval_aggregate_stat(
            args, false, false, false, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::VarpDistinct => Some(eval_aggregate_stat(
            args, false, false, true, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::ChecksumAgg => Some(eval_aggregate_checksum_agg(
            args, false, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::ChecksumAggDistinct => Some(eval_aggregate_checksum_agg(
            args, true, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::StringAgg => Some(eval_aggregate_string_agg(
            args, group, ctx, catalog, storage, clock,
        )),
        AggregateFn::JsonObjectAggNull => {
            if ctx.sql_version() < crate::version::SqlServerVersion::Sql2025 {
                return Some(Err(crate::version::SqlServerVersion::msg_195("JSON_OBJECTAGG")));
            }
            Some(eval_aggregate_json_objectagg(
                args, false, group, ctx, catalog, storage, clock,
            ))
        }
        AggregateFn::JsonObjectAggAbsent => {
            if ctx.sql_version() < crate::version::SqlServerVersion::Sql2025 {
                return Some(Err(crate::version::SqlServerVersion::msg_195("JSON_OBJECTAGG")));
            }
            Some(eval_aggregate_json_objectagg(
                args, true, group, ctx, catalog, storage, clock,
            ))
        }
        AggregateFn::JsonArrayAggAbsent => {
            if ctx.sql_version() < crate::version::SqlServerVersion::Sql2025 {
                return Some(Err(crate::version::SqlServerVersion::msg_195("JSON_ARRAYAGG")));
            }
            Some(eval_aggregate_json_arrayagg(
                args, false, group, ctx, catalog, storage, clock,
            ))
        }
        AggregateFn::JsonArrayAggNull => {
            if ctx.sql_version() < crate::version::SqlServerVersion::Sql2025 {
                return Some(Err(crate::version::SqlServerVersion::msg_195("JSON_ARRAYAGG")));
            }
            Some(eval_aggregate_json_arrayagg(
                args, true, group, ctx, catalog, storage, clock,
            ))
        }
        AggregateFn::ApproxPercentileCont => {
            if ctx.sql_version() < crate::version::SqlServerVersion::Sql2022 {
                return Some(Err(DbError::Custom {
                    class: 15,
                    number: 10757,
                    message: "The function 'APPROX_PERCENTILE_CONT' may not have a WITHIN GROUP clause.".into(),
                }));
            }
            Some(eval_aggregate_approx_percentile(
                args,
                within_group,
                true,
                group,
                ctx,
                catalog,
                storage,
                clock,
            ))
        }
        AggregateFn::ApproxPercentileDisc => {
            if ctx.sql_version() < crate::version::SqlServerVersion::Sql2022 {
                return Some(Err(DbError::Custom {
                    class: 15,
                    number: 10757,
                    message: "The function 'APPROX_PERCENTILE_DISC' may not have a WITHIN GROUP clause.".into(),
                }));
            }
            Some(eval_aggregate_approx_percentile(
                args,
                within_group,
                false,
                group,
                ctx,
                catalog,
                storage,
                clock,
            ))
        }
    }
}

pub fn collect_group_values<'a>(
    expr: &'a Expr,
    group: &'a Group,
    ctx: &'a mut ExecutionContext,
    catalog: &'a dyn Catalog,
    storage: &'a dyn Storage,
    clock: &'a dyn Clock,
) -> Vec<Value> {
    group
        .rows
        .iter()
        .filter_map(move |row| eval_expr(expr, row, ctx, catalog, storage, clock).ok())
        .filter(|v| !v.is_null())
        .collect()
}

/// Streams non-NULL values for `expr` over `group.rows` into `visitor` without allocating
/// a temporary `Vec<Value>`, using a pre-resolved `(table_idx, col_idx)` slot whenever
/// `expr` is a simple column reference.
#[inline]
fn visit_group_values<F>(
    expr: &Expr,
    group: &Group,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
    mut visitor: F,
) -> Result<(), DbError>
where
    F: FnMut(&Value) -> Result<(), DbError>,
{
    if group.rows.is_empty() {
        return Ok(());
    }
    if let Some(slot) = super::identifier::resolve_column_slot(expr, &group.rows[0]) {
        for row in &group.rows {
            let v = super::identifier::value_at_slot(row, slot);
            if !v.is_null() {
                visitor(v)?;
            }
        }
        return Ok(());
    }
    for row in &group.rows {
        if let Ok(v) = eval_expr(expr, row, ctx, catalog, storage, clock) {
            if !v.is_null() {
                visitor(&v)?;
            }
        }
    }
    Ok(())
}

pub fn eval_aggregate_count(
    args: &[Expr],
    group: &Group,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Value {
    let count = if args.first().is_some_and(|a| matches!(a, Expr::Wildcard)) {
        group.rows.len() as i64
    } else if let Some(expr) = args.first() {
        let mut cnt = 0i64;
        let _ = visit_group_values(expr, group, ctx, catalog, storage, clock, |_| {
            cnt += 1;
            Ok(())
        });
        cnt
    } else {
        group.rows.len() as i64
    };
    Value::BigInt(count)
}

#[inline]
fn value_hash_flags(v: &Value) -> (bool, bool, bool) {
    let mut cur = v;
    while let Value::SqlVariant(inner) = cur {
        cur = inner.as_ref();
    }
    let is_float = matches!(cur, Value::Float(_));
    let is_exact = matches!(
        cur,
        Value::Bit(_)
            | Value::TinyInt(_)
            | Value::SmallInt(_)
            | Value::Int(_)
            | Value::BigInt(_)
            | Value::Decimal(_, _)
            | Value::Money(_)
            | Value::SmallMoney(_)
    );
    let is_dto = matches!(cur, Value::DateTimeOffset(_));
    (is_exact, is_float, is_dto)
}

pub fn eval_aggregate_count_distinct(
    args: &[Expr],
    group: &Group,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Value {
    let count = if let Some(expr) = args.first() {
        let mut seen: HashSet<SqlHashKey> = HashSet::new();
        let mut fallback: Vec<Value> = Vec::new();
        let mut has_exact = false;
        let mut has_float = false;
        let mut use_fallback = false;
        let _ = visit_group_values(expr, group, ctx, catalog, storage, clock, |v| {
            if !use_fallback {
                let (is_exact, is_float, is_dto) = value_hash_flags(v);
                has_exact |= is_exact;
                has_float |= is_float;
                if is_dto || (has_exact && has_float) {
                    use_fallback = true;
                }
            }
            if use_fallback {
                if !fallback
                    .iter()
                    .any(|existing| compare_values(existing, v) == std::cmp::Ordering::Equal)
                {
                    fallback.push(v.clone());
                }
            } else if seen.insert(SqlHashKey::from_value(v)) {
                fallback.push(v.clone());
            }
            Ok(())
        });
        fallback.len() as i64
    } else {
        group.rows.len() as i64
    };
    Value::BigInt(count)
}

fn dedup_aggregate_values(values: Vec<Value>) -> Vec<Value> {
    let mut seen: HashSet<SqlHashKey> = HashSet::with_capacity(values.len());
    let mut out: Vec<Value> = Vec::with_capacity(values.len());
    let mut has_exact = false;
    let mut has_float = false;
    let mut use_fallback = false;
    for v in values {
        if !use_fallback {
            let (is_exact, is_float, is_dto) = value_hash_flags(&v);
            has_exact |= is_exact;
            has_float |= is_float;
            if is_dto || (has_exact && has_float) {
                use_fallback = true;
            }
        }
        if use_fallback {
            if !out
                .iter()
                .any(|existing| compare_values(existing, &v) == std::cmp::Ordering::Equal)
            {
                out.push(v);
            }
        } else if seen.insert(SqlHashKey::from_value(&v)) {
            out.push(v);
        }
    }
    out
}

#[derive(Clone, Default)]
pub(crate) struct SumAcc {
    sum_i64: i64,
    sum_i128_checked: i128,
    sum_f64: f64,
    sum_i128: i128,
    dec_neg: bool,
    dec_mag: super::decimal_precision::U256,
    dec_max_integral: u8,
    current_scale: u8,
    count: usize,
    is_decimal: bool,
    is_float: bool,
    is_money: bool,
    first_kind: u8, // 1=TinyInt, 2=SmallInt, 3=Int, 4=BigInt
}

impl SumAcc {
    #[inline]
    pub(crate) fn push(&mut self, val: &Value) -> Result<(), DbError> {
        if self.count == 0 {
            match val {
                Value::Decimal(_, s) => {
                    self.is_decimal = true;
                    self.current_scale = *s;
                }
                Value::Float(_) => self.is_float = true,
                Value::Money(_) | Value::SmallMoney(_) => self.is_money = true,
                Value::TinyInt(_) => self.first_kind = 1,
                Value::SmallInt(_) => self.first_kind = 2,
                Value::Int(_) => self.first_kind = 3,
                Value::BigInt(_) => self.first_kind = 4,
                _ => {}
            }
        }
        self.count += 1;

        match val {
            Value::Float(v) => {
                self.is_float = true;
                self.sum_f64 += f64::from_bits(*v);
            }
            Value::Decimal(raw, scale) => {
                use super::decimal_precision::{
                    count_digits_u128, signed_add_u256, MAX_DECIMAL_PRECISION, U256,
                };
                self.is_decimal = true;
                let item_int_digits =
                    count_digits_u128(raw.unsigned_abs()).saturating_sub(*scale);
                self.dec_max_integral = self.dec_max_integral.max(item_int_digits);
                let max_scale = self.current_scale.max(*scale);
                let target_scale = max_scale
                    .min(MAX_DECIMAL_PRECISION.saturating_sub(self.dec_max_integral));
                let work_scale = max_scale;
                let acc = self
                    .dec_mag
                    .mul_pow10((work_scale - self.current_scale) as u32);
                let item = U256::from_u128(raw.unsigned_abs())
                    .mul_pow10((work_scale - *scale) as u32);
                let (n, m) = signed_add_u256(self.dec_neg, acc, *raw < 0, item);
                let final_m = if work_scale > target_scale {
                    m.div_pow10_round_half_away((work_scale - target_scale) as u32)
                } else {
                    m
                };
                self.dec_neg = n;
                self.dec_mag = final_m;
                self.current_scale = target_scale;
                self.sum_i128 = self.sum_i128.saturating_add(*raw);
            }
            Value::Money(v) => {
                self.is_money = true;
                self.sum_i128 += *v;
            }
            Value::SmallMoney(v) => {
                self.is_money = true;
                self.sum_i128 += *v as i128;
            }
            Value::TinyInt(v) => {
                self.sum_i64 = self.sum_i64.saturating_add(*v as i64);
                self.sum_i128_checked += *v as i128;
            }
            Value::SmallInt(v) => {
                self.sum_i64 = self.sum_i64.saturating_add(*v as i64);
                self.sum_i128_checked += *v as i128;
            }
            Value::Int(v) => {
                self.sum_i64 = self.sum_i64.saturating_add(*v as i64);
                self.sum_i128_checked += *v as i128;
            }
            Value::BigInt(v) => {
                self.sum_i64 = self.sum_i64.saturating_add(*v);
                self.sum_i128_checked += *v as i128;
            }
            Value::Bit(_) => {
                return Err(DbError::Custom {
                    class: 16,
                    number: 8117,
                    message: "Operand data type bit is invalid for sum operator.".into(),
                });
            }
            _ => return Err(DbError::Execution("SUM requires numeric argument".into())),
        }
        Ok(())
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        if other.count == 0 {
            return;
        }
        if self.count == 0 {
            *self = other.clone();
            return;
        }
        self.count += other.count;
        self.sum_i64 = self.sum_i64.saturating_add(other.sum_i64);
        self.sum_i128_checked += other.sum_i128_checked;
        self.sum_f64 += other.sum_f64;
        if self.is_decimal || other.is_decimal {
            use super::decimal_precision::{signed_add_u256, MAX_DECIMAL_PRECISION};
            self.dec_max_integral = self.dec_max_integral.max(other.dec_max_integral);
            let max_scale = self.current_scale.max(other.current_scale);
            let target_scale = max_scale
                .min(MAX_DECIMAL_PRECISION.saturating_sub(self.dec_max_integral));
            let a = self
                .dec_mag
                .mul_pow10((max_scale - self.current_scale) as u32);
            let b = other
                .dec_mag
                .mul_pow10((max_scale - other.current_scale) as u32);
            let (n, m) = signed_add_u256(self.dec_neg, a, other.dec_neg, b);
            self.dec_neg = n;
            self.dec_mag = if max_scale > target_scale {
                m.div_pow10_round_half_away((max_scale - target_scale) as u32)
            } else {
                m
            };
            self.current_scale = target_scale;
        } else {
            self.sum_i128 += other.sum_i128;
        }
        self.is_decimal |= other.is_decimal;
        self.is_float |= other.is_float;
        self.is_money |= other.is_money;
    }

    pub(crate) fn finish_sum_checked(&self) -> Result<Value, DbError> {
        if self.count == 0 {
            return Ok(Value::Null);
        }
        if self.is_float {
            Ok(Value::Float(self.sum_f64.to_bits()))
        } else if self.is_money {
            if (i64::MIN as i128..=i64::MAX as i128).contains(&self.sum_i128) {
                Ok(Value::Money(self.sum_i128))
            } else {
                Err(DbError::Custom {
                    class: 16,
                    number: 8115,
                    message: "Arithmetic overflow error converting expression to data type money."
                        .into(),
                })
            }
        } else if self.is_decimal {
            use super::decimal_precision::MAX_DECIMAL_MAGNITUDE;
            match self.dec_mag.to_u128() {
                Some(v) if v <= MAX_DECIMAL_MAGNITUDE => {
                    let raw = if v == 0 {
                        0
                    } else if self.dec_neg {
                        -(v as i128)
                    } else {
                        v as i128
                    };
                    Ok(Value::Decimal(raw, self.current_scale))
                }
                _ => Err(DbError::Custom {
                    class: 16,
                    number: 8115,
                    message:
                        "Arithmetic overflow error converting expression to data type numeric."
                            .into(),
                }),
            }
        } else if matches!(self.first_kind, 1..=3) {
            if (i32::MIN as i128..=i32::MAX as i128).contains(&self.sum_i128_checked) {
                Ok(Value::Int(self.sum_i128_checked as i32))
            } else {
                Err(DbError::Custom {
                    class: 16,
                    number: 8115,
                    message: "Arithmetic overflow error converting expression to data type int."
                        .into(),
                })
            }
        } else if (i64::MIN as i128..=i64::MAX as i128).contains(&self.sum_i128_checked) {
            Ok(Value::BigInt(self.sum_i128_checked as i64))
        } else {
            Err(DbError::Custom {
                class: 16,
                number: 8115,
                message: "Arithmetic overflow error converting expression to data type bigint.".into(),
            })
        }
    }

    pub(crate) fn finish_sum(&self) -> Value {
        self.finish_sum_checked().unwrap_or(Value::Null)
    }

    pub(crate) fn finish_avg(&self) -> Value {
        if self.count == 0 {
            return Value::Null;
        }
        let n = self.count as i128;
        if self.is_float {
            Value::Float((self.sum_f64 / self.count as f64).to_bits())
        } else if self.is_money {
            Value::Money(self.sum_i128 / n)
        } else if self.is_decimal {
            use super::decimal_precision::U256;
            let result_scale = self.current_scale.max(6);
            let dividend = self
                .dec_mag
                .mul_pow10((result_scale - self.current_scale) as u32);
            let (q, _) = dividend.div_rem_u256(U256::from_u128(n as u128));
            let mag = q.to_u128().unwrap_or(0);
            let raw = if mag == 0 {
                0
            } else if self.dec_neg {
                -(mag as i128)
            } else {
                mag as i128
            };
            Value::Decimal(raw, result_scale)
        } else {
            let res = self.sum_i128_checked / n;
            match self.first_kind {
                1..=3 => Value::Int(res as i32),
                _ => Value::BigInt(res as i64),
            }
        }
    }
}

fn eval_aggregate_sum_inner(
    args: &[Expr],
    distinct: bool,
    group: &Group,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let expr = args
        .first()
        .ok_or_else(|| DbError::Execution("SUM requires 1 argument".into()))?;
    if !distinct {
        let mut acc = SumAcc::default();
        visit_group_values(expr, group, ctx, catalog, storage, clock, |v| acc.push(v))?;
        return acc.finish_sum_checked();
    }
    let values = dedup_aggregate_values(collect_group_values(
        expr, group, ctx, catalog, storage, clock,
    ));
    let mut acc = SumAcc::default();
    for v in &values {
        acc.push(v)?;
    }
    acc.finish_sum_checked()
}

fn eval_aggregate_avg_inner(
    args: &[Expr],
    distinct: bool,
    group: &Group,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let expr = args
        .first()
        .ok_or_else(|| DbError::Execution("AVG requires 1 argument".into()))?;
    if !distinct {
        let mut acc = SumAcc::default();
        visit_group_values(expr, group, ctx, catalog, storage, clock, |v| acc.push(v))?;
        return Ok(acc.finish_avg());
    }
    let values = dedup_aggregate_values(collect_group_values(
        expr, group, ctx, catalog, storage, clock,
    ));
    let mut acc = SumAcc::default();
    for v in &values {
        acc.push(v)?;
    }
    Ok(acc.finish_avg())
}

fn value_to_f64_numeric(val: &Value) -> Result<f64, DbError> {
    match val {
        Value::TinyInt(v) => Ok(*v as f64),
        Value::SmallInt(v) => Ok(*v as f64),
        Value::Int(v) => Ok(*v as f64),
        Value::BigInt(v) => Ok(*v as f64),
        Value::Float(bits) => Ok(f64::from_bits(*bits)),
        Value::Decimal(raw, scale) => Ok(*raw as f64 / 10_f64.powi(*scale as i32)),
        Value::Money(v) => Ok(*v as f64 / 10_000.0),
        Value::SmallMoney(v) => Ok(*v as f64 / 10_000.0),
        _ => Err(DbError::Execution(
            "Statistical aggregate requires numeric argument".into(),
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_aggregate_stat(
    args: &[Expr],
    sample: bool,
    take_sqrt: bool,
    distinct: bool,
    group: &Group,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let expr = args
        .first()
        .ok_or_else(|| DbError::Execution("Statistical aggregate requires 1 argument".into()))?;
    let mut values = collect_group_values(expr, group, ctx, catalog, storage, clock);
    if distinct {
        values = dedup_aggregate_values(values);
    }
    let n = values.len();
    if (sample && n < 2) || (!sample && n == 0) {
        return Ok(Value::Null);
    }
    let mut nums = Vec::with_capacity(n);
    for v in &values {
        nums.push(value_to_f64_numeric(v)?);
    }
    let mean = nums.iter().sum::<f64>() / n as f64;
    let sum_sq: f64 = nums.iter().map(|x| (x - mean) * (x - mean)).sum();
    let denom = if sample { (n - 1) as f64 } else { n as f64 };
    let variance = sum_sq / denom;
    let result = if take_sqrt { variance.sqrt() } else { variance };
    Ok(Value::Float(result.to_bits()))
}

fn eval_aggregate_checksum_agg(
    args: &[Expr],
    distinct: bool,
    group: &Group,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let expr = args
        .first()
        .ok_or_else(|| DbError::Execution("CHECKSUM_AGG requires 1 argument".into()))?;
    let mut values = collect_group_values(expr, group, ctx, catalog, storage, clock);
    if distinct {
        values = dedup_aggregate_values(values);
    }
    let mut acc: i32 = 0;
    for v in &values {
        let i = v
            .to_integer_i64()
            .ok_or_else(|| DbError::Execution("CHECKSUM_AGG requires integer argument".into()))?;
        acc ^= i as i32;
    }
    Ok(Value::Int(acc))
}

pub fn eval_aggregate_min(
    args: &[Expr],
    group: &Group,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let expr = args
        .first()
        .ok_or_else(|| DbError::Execution("MIN requires 1 argument".into()))?;
    let mut best: Option<Value> = None;
    visit_group_values(expr, group, ctx, catalog, storage, clock, |v| {
        if best
            .as_ref()
            .is_none_or(|b| compare_values(v, b) == std::cmp::Ordering::Less)
        {
            best = Some(v.clone());
        }
        Ok(())
    })?;
    Ok(best.unwrap_or(Value::Null))
}

pub fn eval_aggregate_max(
    args: &[Expr],
    group: &Group,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let expr = args
        .first()
        .ok_or_else(|| DbError::Execution("MAX requires 1 argument".into()))?;
    let mut best: Option<Value> = None;
    visit_group_values(expr, group, ctx, catalog, storage, clock, |v| {
        if best
            .as_ref()
            .is_none_or(|b| compare_values(v, b) == std::cmp::Ordering::Greater)
        {
            best = Some(v.clone());
        }
        Ok(())
    })?;
    Ok(best.unwrap_or(Value::Null))
}

pub fn eval_aggregate_string_agg(
    args: &[Expr],
    group: &Group,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() < 2 {
        return Err(DbError::Execution(
            "STRING_AGG requires at least 2 arguments: expression and separator".into(),
        ));
    }

    let expr = &args[0];
    let separator_expr = &args[1];

    let separator = eval_expr(separator_expr, &[], ctx, catalog, storage, clock)?;
    let separator_str = match separator {
        Value::Null => String::new(),
        Value::VarChar(s) => s,
        Value::NVarChar(s) => s,
        Value::Char(s) => s,
        Value::NChar(s) => s,
        _ => {
            return Err(DbError::Execution(
                "STRING_AGG separator must be a string".into(),
            ))
        }
    };

    let values = collect_group_values(expr, group, ctx, catalog, storage, clock);
    if values.is_empty() {
        return Ok(Value::Null);
    }

    let string_values: Vec<String> = values.iter().map(|v| v.to_string_value()).collect();

    let result = string_values.join(&separator_str);
    Ok(Value::VarChar(result))
}

fn eval_aggregate_json_objectagg(
    args: &[Expr],
    absent_on_null: bool,
    group: &Group,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution(
            "JSON_OBJECTAGG requires key and value expressions".into(),
        ));
    }
    let embed_raw = super::json::is_json_producing_expr(&args[1]);
    let mut pairs = Vec::with_capacity(group.rows.len());
    for row in &group.rows {
        let k = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
        if k.is_null() {
            return Err(DbError::Execution(
                "JSON_OBJECTAGG key cannot be NULL".into(),
            ));
        }
        let v = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
        if absent_on_null && v.is_null() {
            continue;
        }
        pairs.push((k.to_string_value(), v, embed_raw));
    }
    if pairs.is_empty() {
        return Ok(Value::Null);
    }
    Ok(super::json::build_json_object(&pairs, absent_on_null))
}

fn eval_aggregate_json_arrayagg(
    args: &[Expr],
    null_on_null: bool,
    group: &Group,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution(
            "JSON_ARRAYAGG requires 1 expression argument".into(),
        ));
    }
    let embed_raw = super::json::is_json_producing_expr(&args[0]);
    let mut items = Vec::with_capacity(group.rows.len());
    for row in &group.rows {
        let v = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
        if !null_on_null && v.is_null() {
            continue;
        }
        items.push((v, embed_raw));
    }
    if items.is_empty() {
        return Ok(Value::Null);
    }
    Ok(super::json::build_json_array(&items, null_on_null))
}

#[allow(clippy::too_many_arguments)]
fn eval_aggregate_approx_percentile(
    args: &[Expr],
    within_group: Option<&[crate::ast::OrderByExpr]>,
    continuous: bool,
    group: &Group,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let fn_name = if continuous {
        "APPROX_PERCENTILE_CONT"
    } else {
        "APPROX_PERCENTILE_DISC"
    };
    let p_expr = args
        .first()
        .ok_or_else(|| DbError::Execution(format!("{fn_name} requires a percentile argument")))?;
    let order_by = within_group.filter(|ob| !ob.is_empty()).ok_or_else(|| {
        DbError::Execution(format!("{fn_name} requires WITHIN GROUP (ORDER BY ...)"))
    })?;

    let p_val = eval_expr(p_expr, &[], ctx, catalog, storage, clock)?;
    if p_val.is_null() {
        return Ok(Value::Null);
    }
    let p = p_val
        .to_f64()
        .ok_or_else(|| DbError::Execution(format!("{fn_name} percentile must be numeric")))?;
    if !(0.0..=1.0).contains(&p) {
        return Err(DbError::Execution(format!(
            "{fn_name} percentile argument must be between 0.0 and 1.0"
        )));
    }

    let values = collect_group_values(&order_by[0].expr, group, ctx, catalog, storage, clock);
    if values.is_empty() {
        return Ok(Value::Null);
    }
    let n = values.len();
    if !continuous {
        let idx = if p == 0.0 {
            0
        } else {
            ((p * n as f64).ceil() as usize)
                .saturating_sub(1)
                .min(n - 1)
        };
        return Ok(values[idx].clone());
    }

    let pos = p * (n - 1) as f64;
    let lo = (pos.floor() as usize).min(n - 1);
    let hi = (pos.ceil() as usize).min(n - 1);
    let frac = pos - lo as f64;
    let v_lo = values[lo].to_f64().ok_or_else(|| {
        DbError::Execution(format!("{fn_name} requires numeric ORDER BY expression"))
    })?;
    let v_hi = values[hi].to_f64().ok_or_else(|| {
        DbError::Execution(format!("{fn_name} requires numeric ORDER BY expression"))
    })?;
    let interp = v_lo + (v_hi - v_lo) * frac;
    Ok(Value::Float(interp.to_bits()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedup_aggregate_values_exact_and_fallback_cases() {
        // Exact numeric equivalence across Int / BigInt / Decimal.
        let exact = vec![
            Value::Int(10),
            Value::BigInt(10),
            Value::Decimal(100, 1),
            Value::Int(20),
        ];
        assert_eq!(dedup_aggregate_values(exact).len(), 2);

        // Case-insensitive and trailing-space string folding.
        let strings = vec![
            Value::VarChar("Alpha".into()),
            Value::VarChar("alpha  ".into()),
            Value::NVarChar("ALPHA".into()),
            Value::VarChar("Beta".into()),
        ];
        assert_eq!(dedup_aggregate_values(strings).len(), 2);

        // Mixed exact + float triggers compare_values fallback so 5 == 5.0.
        let mixed = vec![
            Value::Int(5),
            Value::Float(5.0f64.to_bits()),
            Value::Decimal(50, 1),
            Value::Float(7.5f64.to_bits()),
        ];
        assert_eq!(dedup_aggregate_values(mixed).len(), 2);

        // DateTimeOffset triggers fallback without panicking or miscounting.
        let dtos = vec![
            Value::DateTimeOffset("2026-01-01 00:00:00 +00:00".into()),
            Value::DateTimeOffset("2026-01-01 00:00:00 +00:00".into()),
            Value::DateTimeOffset("2026-01-01 02:00:00 +02:00".into()),
        ];
        assert!(!dedup_aggregate_values(dtos).is_empty());
    }
}

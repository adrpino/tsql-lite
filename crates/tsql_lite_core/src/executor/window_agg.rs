use std::cmp::Ordering;

use crate::ast::{
    Expr, OrderByExpr, WindowFrame, WindowFrameBound, WindowFrameExtent, WindowFrameUnits,
};
use crate::catalog::Catalog;
use crate::error::DbError;
use crate::storage::Storage;
use crate::types::Value;

use super::aggregates::{dispatch_aggregate, AggregateFn, SumAcc};
use super::clock::Clock;
use super::context::ExecutionContext;
use super::evaluator::eval_expr;
use super::model::{Group, JoinedRow};
use super::value_ops::compare_values;

#[derive(Clone, Copy)]
enum FastAggKind {
    CountStar,
    CountExpr,
    Sum,
    Avg,
    Min,
    Max,
}

impl FastAggKind {
    fn from_name_and_args(name: &str, args: &[Expr]) -> Option<Self> {
        match AggregateFn::from_name(name)? {
            AggregateFn::Count | AggregateFn::CountBig => {
                if args.is_empty() || matches!(args.first(), Some(Expr::Wildcard)) {
                    Some(Self::CountStar)
                } else {
                    Some(Self::CountExpr)
                }
            }
            AggregateFn::Sum if args.len() == 1 => Some(Self::Sum),
            AggregateFn::Avg if args.len() == 1 => Some(Self::Avg),
            AggregateFn::Min if args.len() == 1 => Some(Self::Min),
            AggregateFn::Max if args.len() == 1 => Some(Self::Max),
            _ => None,
        }
    }
}

#[derive(Clone)]
enum AggState {
    Count(i64),
    Sum(SumAcc),
    Avg(SumAcc),
    Min(Option<Value>),
    Max(Option<Value>),
}

impl AggState {
    fn empty(kind: FastAggKind) -> Self {
        match kind {
            FastAggKind::CountStar | FastAggKind::CountExpr => Self::Count(0),
            FastAggKind::Sum => Self::Sum(SumAcc::default()),
            FastAggKind::Avg => Self::Avg(SumAcc::default()),
            FastAggKind::Min => Self::Min(None),
            FastAggKind::Max => Self::Max(None),
        }
    }

    fn push_value(&mut self, val: &Value) -> Result<(), DbError> {
        match self {
            Self::Count(c) => {
                if !val.is_null() {
                    *c += 1;
                }
            }
            Self::Sum(acc) | Self::Avg(acc) => {
                if !val.is_null() {
                    acc.push(val)?;
                }
            }
            Self::Min(best) => {
                if !val.is_null()
                    && best
                        .as_ref()
                        .is_none_or(|b| compare_values(val, b) == Ordering::Less)
                {
                    *best = Some(val.clone());
                }
            }
            Self::Max(best) => {
                if !val.is_null()
                    && best
                        .as_ref()
                        .is_none_or(|b| compare_values(val, b) == Ordering::Greater)
                {
                    *best = Some(val.clone());
                }
            }
        }
        Ok(())
    }

    fn push_count_star(&mut self) {
        if let Self::Count(c) = self {
            *c += 1;
        }
    }

    fn merge(&mut self, other: &Self) {
        match (self, other) {
            (Self::Count(a), Self::Count(b)) => *a += *b,
            (Self::Sum(a), Self::Sum(b)) | (Self::Avg(a), Self::Avg(b)) => a.merge(b),
            (Self::Min(a), Self::Min(Some(bv)))
                if a.as_ref()
                    .is_none_or(|av| compare_values(bv, av) == Ordering::Less) =>
            {
                *a = Some(bv.clone());
            }
            (Self::Max(a), Self::Max(Some(bv)))
                if a.as_ref()
                    .is_none_or(|av| compare_values(bv, av) == Ordering::Greater) =>
            {
                *a = Some(bv.clone());
            }
            _ => {}
        }
    }

    fn finish(&self) -> Value {
        match self {
            Self::Count(c) => Value::BigInt(*c),
            Self::Sum(acc) => acc.finish_sum(),
            Self::Avg(acc) => acc.finish_avg(),
            Self::Min(best) | Self::Max(best) => best.clone().unwrap_or(Value::Null),
        }
    }
}

/// Two-stack Okasaki queue supporting O(1) amortized push/pop/query for any monoid `AggState`.
struct TwoStackQueue {
    kind: FastAggKind,
    back_items: Vec<AggState>,
    back_agg: AggState,
    front_aggs: Vec<AggState>,
}

impl TwoStackQueue {
    fn new(kind: FastAggKind) -> Self {
        Self {
            kind,
            back_items: Vec::new(),
            back_agg: AggState::empty(kind),
            front_aggs: Vec::new(),
        }
    }

    fn push(&mut self, item: AggState) {
        self.back_agg.merge(&item);
        self.back_items.push(item);
    }

    fn pop(&mut self) {
        if self.front_aggs.is_empty() {
            let mut running = AggState::empty(self.kind);
            while let Some(item) = self.back_items.pop() {
                let mut combined = item;
                combined.merge(&running);
                running = combined;
                self.front_aggs.push(running.clone());
            }
            self.back_agg = AggState::empty(self.kind);
        }
        self.front_aggs.pop();
    }

    fn query(&self) -> Value {
        match self.front_aggs.last() {
            Some(front) => {
                let mut combined = front.clone();
                combined.merge(&self.back_agg);
                combined.finish()
            }
            None => self.back_agg.finish(),
        }
    }
}

enum FramePattern {
    WholePartition,
    PrefixRows,
    PrefixRange,
    SuffixRows,
    SuffixRange,
    /// Relative offsets `(start_delta, end_delta)` where frame for row `i` is
    /// `[i + start_delta, i + end_delta]` inclusive (clamped to `[0, n - 1]`).
    SlidingRows {
        start_delta: isize,
        end_delta: isize,
    },
    Generic,
}

fn bound_delta(bound: &WindowFrameBound) -> Option<isize> {
    match bound {
        WindowFrameBound::Preceding(n) => Some(-(n.unwrap_or(0) as isize)),
        WindowFrameBound::CurrentRow => Some(0),
        WindowFrameBound::Following(n) => Some(n.unwrap_or(0) as isize),
        WindowFrameBound::UnboundedPreceding | WindowFrameBound::UnboundedFollowing => None,
    }
}

fn classify_frame(frame: &Option<WindowFrame>, order_by: &[OrderByExpr]) -> FramePattern {
    match frame {
        None => {
            if order_by.is_empty() {
                FramePattern::WholePartition
            } else {
                FramePattern::PrefixRange
            }
        }
        Some(f) => {
            let (b1, b2) = match &f.extent {
                WindowFrameExtent::Bound(b) => (b, &WindowFrameBound::CurrentRow),
                WindowFrameExtent::Between(b1, b2) => (b1, b2),
            };
            match (f.units, b1, b2) {
                (_, WindowFrameBound::UnboundedPreceding, WindowFrameBound::UnboundedFollowing) => {
                    FramePattern::WholePartition
                }
                (
                    WindowFrameUnits::Rows,
                    WindowFrameBound::UnboundedPreceding,
                    WindowFrameBound::CurrentRow,
                ) => FramePattern::PrefixRows,
                (
                    WindowFrameUnits::Range | WindowFrameUnits::Groups,
                    WindowFrameBound::UnboundedPreceding,
                    WindowFrameBound::CurrentRow,
                ) => FramePattern::PrefixRange,
                (
                    WindowFrameUnits::Rows,
                    WindowFrameBound::CurrentRow,
                    WindowFrameBound::UnboundedFollowing,
                ) => FramePattern::SuffixRows,
                (
                    WindowFrameUnits::Range | WindowFrameUnits::Groups,
                    WindowFrameBound::CurrentRow,
                    WindowFrameBound::UnboundedFollowing,
                ) => FramePattern::SuffixRange,
                (WindowFrameUnits::Rows, b1, b2) => {
                    if let (Some(start_delta), Some(end_delta)) = (bound_delta(b1), bound_delta(b2))
                    {
                        FramePattern::SlidingRows {
                            start_delta,
                            end_delta,
                        }
                    } else {
                        FramePattern::Generic
                    }
                }
                _ => FramePattern::Generic,
            }
        }
    }
}

fn eval_partition_arg_values(
    kind: FastAggKind,
    args: &[Expr],
    rows: &[&JoinedRow],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Vec<Value>, DbError> {
    if matches!(kind, FastAggKind::CountStar) {
        return Ok(Vec::new());
    }
    let expr = &args[0];
    let mut vals = Vec::with_capacity(rows.len());
    if let Some(first) = rows.first() {
        if let Some(slot) = super::identifier::resolve_column_slot(expr, first) {
            for row in rows {
                vals.push(super::identifier::value_at_slot(row, slot).clone());
            }
            return Ok(vals);
        }
    }
    for row in rows {
        let v = eval_expr(expr, row, ctx, catalog, storage, clock).unwrap_or(Value::Null);
        vals.push(v);
    }
    Ok(vals)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn eval_window_aggregate_partition(
    name: &str,
    args: &[Expr],
    rows: &[&JoinedRow],
    peer_bounds: &[(usize, usize)],
    frame: &Option<WindowFrame>,
    order_by: &[OrderByExpr],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Vec<Value>, DbError> {
    let n = rows.len();
    if n == 0 {
        return Ok(Vec::new());
    }

    let pattern = classify_frame(frame, order_by);

    // 1. Whole-partition fast path works for ALL aggregate functions (single evaluation).
    if matches!(pattern, FramePattern::WholePartition) {
        if let Some(kind) = FastAggKind::from_name_and_args(name, args) {
            let mut state = AggState::empty(kind);
            if matches!(kind, FastAggKind::CountStar) {
                return Ok(vec![Value::BigInt(n as i64); n]);
            }
            let vals = eval_partition_arg_values(kind, args, rows, ctx, catalog, storage, clock)?;
            for v in &vals {
                state.push_value(v)?;
            }
            return Ok(vec![state.finish(); n]);
        }
        let group = Group {
            key: vec![],
            rows: rows.iter().map(|r| (*r).clone()).collect(),
        };
        let val = match dispatch_aggregate(name, args, None, &group, ctx, catalog, storage, clock) {
            Some(Ok(v)) => v,
            Some(Err(e)) => return Err(e),
            None => Value::Null,
        };
        return Ok(vec![val; n]);
    }

    // 2. O(n) streaming / two-stack paths for COUNT/SUM/AVG/MIN/MAX.
    if let Some(kind) = FastAggKind::from_name_and_args(name, args) {
        match pattern {
            FramePattern::PrefixRows => {
                if matches!(kind, FastAggKind::CountStar) {
                    return Ok((1..=n).map(|c| Value::BigInt(c as i64)).collect());
                }
                let vals =
                    eval_partition_arg_values(kind, args, rows, ctx, catalog, storage, clock)?;
                let mut state = AggState::empty(kind);
                let mut out = Vec::with_capacity(n);
                for v in &vals {
                    state.push_value(v)?;
                    out.push(state.finish());
                }
                return Ok(out);
            }
            FramePattern::PrefixRange => {
                let vals =
                    eval_partition_arg_values(kind, args, rows, ctx, catalog, storage, clock)?;
                let mut state = AggState::empty(kind);
                let mut out = vec![Value::Null; n];
                let mut i = 0;
                while i < n {
                    let (_, peer_end) = peer_bounds[i];
                    if matches!(kind, FastAggKind::CountStar) {
                        for _ in i..peer_end {
                            state.push_count_star();
                        }
                    } else {
                        for v in &vals[i..peer_end] {
                            state.push_value(v)?;
                        }
                    }
                    let res = state.finish();
                    for item in out.iter_mut().take(peer_end).skip(i) {
                        *item = res.clone();
                    }
                    i = peer_end;
                }
                return Ok(out);
            }
            FramePattern::SuffixRows => {
                if matches!(kind, FastAggKind::CountStar) {
                    return Ok((0..n).map(|i| Value::BigInt((n - i) as i64)).collect());
                }
                let vals =
                    eval_partition_arg_values(kind, args, rows, ctx, catalog, storage, clock)?;
                let mut state = AggState::empty(kind);
                let mut out = vec![Value::Null; n];
                for i in (0..n).rev() {
                    state.push_value(&vals[i])?;
                    out[i] = state.finish();
                }
                return Ok(out);
            }
            FramePattern::SuffixRange => {
                let vals =
                    eval_partition_arg_values(kind, args, rows, ctx, catalog, storage, clock)?;
                let mut state = AggState::empty(kind);
                let mut out = vec![Value::Null; n];
                let mut i = n;
                while i > 0 {
                    let (peer_start, peer_end) = peer_bounds[i - 1];
                    if matches!(kind, FastAggKind::CountStar) {
                        for _ in peer_start..peer_end {
                            state.push_count_star();
                        }
                    } else {
                        for v in &vals[peer_start..peer_end] {
                            state.push_value(v)?;
                        }
                    }
                    let res = state.finish();
                    for item in out.iter_mut().take(peer_end).skip(peer_start) {
                        *item = res.clone();
                    }
                    i = peer_start;
                }
                return Ok(out);
            }
            FramePattern::SlidingRows {
                start_delta,
                end_delta,
            } => {
                let vals =
                    eval_partition_arg_values(kind, args, rows, ctx, catalog, storage, clock)?;
                let mut queue = TwoStackQueue::new(kind);
                let mut out = Vec::with_capacity(n);
                let mut cur_l = 0usize;
                let mut cur_r = 0usize; // exclusive
                let n_isize = n as isize;
                for i in 0..n {
                    let i_isize = i as isize;
                    let target_l = (i_isize + start_delta).clamp(0, n_isize) as usize;
                    let target_r = (i_isize + end_delta + 1).clamp(0, n_isize) as usize;
                    if target_l >= target_r {
                        out.push(AggState::empty(kind).finish());
                        continue;
                    }
                    if cur_r < target_l {
                        // Disjoint jump: reset queue
                        queue = TwoStackQueue::new(kind);
                        cur_l = target_l;
                        cur_r = target_l;
                    }
                    while cur_r < target_r {
                        let mut item = AggState::empty(kind);
                        if matches!(kind, FastAggKind::CountStar) {
                            item.push_count_star();
                        } else {
                            item.push_value(&vals[cur_r])?;
                        }
                        queue.push(item);
                        cur_r += 1;
                    }
                    while cur_l < target_l {
                        queue.pop();
                        cur_l += 1;
                    }
                    out.push(queue.query());
                }
                return Ok(out);
            }
            FramePattern::WholePartition | FramePattern::Generic => {}
        }
    }

    // 3. Fallback for uncommon aggregates or unbounded-mixed frames.
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let (start_idx, end_idx) = resolve_frame_bounds(n, i, peer_bounds, frame, order_by);
        let group = Group {
            key: vec![],
            rows: if start_idx < end_idx {
                rows[start_idx..end_idx]
                    .iter()
                    .map(|r| (*r).clone())
                    .collect()
            } else {
                vec![]
            },
        };
        let val = match dispatch_aggregate(name, args, None, &group, ctx, catalog, storage, clock) {
            Some(Ok(v)) => v,
            Some(Err(e)) => return Err(e),
            None => Value::Null,
        };
        out.push(val);
    }
    Ok(out)
}

pub(super) fn resolve_frame_bounds(
    partition_len: usize,
    current_idx: usize,
    peer_bounds: &[(usize, usize)],
    frame_spec: &Option<WindowFrame>,
    order_by: &[OrderByExpr],
) -> (usize, usize) {
    let (start_idx, end_idx) = match frame_spec {
        None => {
            if order_by.is_empty() {
                (0, partition_len)
            } else {
                (0, peer_bounds[current_idx].1)
            }
        }
        Some(f) => match &f.extent {
            WindowFrameExtent::Bound(b) => (
                resolve_bound(partition_len, current_idx, peer_bounds, b, false, f.units),
                resolve_bound(
                    partition_len,
                    current_idx,
                    peer_bounds,
                    &WindowFrameBound::CurrentRow,
                    true,
                    f.units,
                ),
            ),
            WindowFrameExtent::Between(b1, b2) => (
                resolve_bound(partition_len, current_idx, peer_bounds, b1, false, f.units),
                resolve_bound(partition_len, current_idx, peer_bounds, b2, true, f.units),
            ),
        },
    };
    let s = start_idx.min(partition_len);
    let e = end_idx.min(partition_len);
    if s >= e {
        (0, 0)
    } else {
        (s, e)
    }
}

fn resolve_bound(
    partition_len: usize,
    current_idx: usize,
    peer_bounds: &[(usize, usize)],
    bound: &WindowFrameBound,
    is_end: bool,
    units: WindowFrameUnits,
) -> usize {
    match units {
        WindowFrameUnits::Rows => {
            let i = current_idx as i128;
            let len = partition_len as i128;
            let raw = match bound {
                WindowFrameBound::UnboundedPreceding => 0,
                WindowFrameBound::Preceding(n) => {
                    let delta = i128::from(n.unwrap_or(0));
                    if is_end {
                        i - delta + 1
                    } else {
                        i - delta
                    }
                }
                WindowFrameBound::CurrentRow => {
                    if is_end {
                        i + 1
                    } else {
                        i
                    }
                }
                WindowFrameBound::Following(n) => {
                    let delta = i128::from(n.unwrap_or(0));
                    if is_end {
                        i + delta + 1
                    } else {
                        i + delta
                    }
                }
                WindowFrameBound::UnboundedFollowing => len,
            };
            raw.clamp(0, len) as usize
        }
        WindowFrameUnits::Range | WindowFrameUnits::Groups => match bound {
            WindowFrameBound::UnboundedPreceding => 0,
            WindowFrameBound::UnboundedFollowing => partition_len,
            WindowFrameBound::CurrentRow => {
                if is_end {
                    peer_bounds[current_idx].1
                } else {
                    peer_bounds[current_idx].0
                }
            }
            _ => {
                if is_end {
                    current_idx + 1
                } else {
                    current_idx
                }
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows_between(b1: WindowFrameBound, b2: WindowFrameBound) -> Option<WindowFrame> {
        Some(WindowFrame {
            units: WindowFrameUnits::Rows,
            extent: WindowFrameExtent::Between(b1, b2),
        })
    }

    #[test]
    fn test_resolve_frame_bounds_rows_preceding_and_following() {
        let peers = vec![(0, 1), (1, 2), (2, 3), (3, 4)];
        let f_prec = rows_between(
            WindowFrameBound::Preceding(Some(2)),
            WindowFrameBound::Preceding(Some(1)),
        );
        let got_prec: Vec<(usize, usize)> = (0..4)
            .map(|i| resolve_frame_bounds(4, i, &peers, &f_prec, &[]))
            .collect();
        assert_eq!(got_prec, vec![(0, 0), (0, 1), (0, 2), (1, 3)]);

        let f_foll = rows_between(
            WindowFrameBound::Following(Some(1)),
            WindowFrameBound::Following(Some(2)),
        );
        let got_foll: Vec<(usize, usize)> = (0..4)
            .map(|i| resolve_frame_bounds(4, i, &peers, &f_foll, &[]))
            .collect();
        assert_eq!(got_foll, vec![(1, 3), (2, 4), (3, 4), (0, 0)]);

        // Huge offset must clamp cleanly without overflow
        let f_huge = rows_between(
            WindowFrameBound::Preceding(Some(i64::MAX)),
            WindowFrameBound::Following(Some(i64::MAX)),
        );
        assert_eq!(resolve_frame_bounds(4, 2, &peers, &f_huge, &[]), (0, 4));
        let f_huge_p = rows_between(
            WindowFrameBound::Preceding(Some(i64::MAX)),
            WindowFrameBound::Preceding(Some(i64::MAX - 1)),
        );
        assert_eq!(resolve_frame_bounds(4, 2, &peers, &f_huge_p, &[]), (0, 0));
    }
}

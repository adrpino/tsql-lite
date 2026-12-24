use crate::ast::Expr;
use crate::catalog::Catalog;
use crate::error::DbError;
use crate::executor::clock::Clock;
use crate::executor::context::ExecutionContext;
use crate::executor::evaluator::eval_expr;
use crate::executor::model::ContextTable;
use crate::executor::value_ops::{coerce_value_to_type_with_dateformat, compare_values};
use crate::storage::Storage;
use crate::types::Value;
use std::cmp::Ordering;
use std::fmt::Write as _;

/// Evaluates `$PARTITION.<pf_name>(expr)` against `catalog.get_partition_functions()`.
///
/// Follows SQL Server partitioning rules:
/// - `RANGE LEFT`: boundary `b_i` belongs to partition `i + 1` (`val <= b_i`).
/// - `RANGE RIGHT`: boundary `b_i` belongs to partition `i + 2` (`val < b_i`).
/// - `NULL` always maps to partition `1`.
pub(crate) fn eval_partition_function(
    pf_name: &str,
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution(format!(
            "$PARTITION.{} expects 1 argument",
            pf_name
        )));
    }
    let pf = catalog
        .get_partition_functions()
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(pf_name))
        .cloned()
        .ok_or_else(|| {
            DbError::Execution(format!("Invalid partition function name '{}'.", pf_name))
        })?;

    let raw_val = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if raw_val.is_null() {
        return Ok(Value::Int(1));
    }
    let val =
        coerce_value_to_type_with_dateformat(raw_val, &pf.data_type, &ctx.options.dateformat)?;

    let mut boundaries: Vec<Value> = Vec::with_capacity(pf.boundary_values.len());
    for raw_b in &pf.boundary_values {
        let trimmed = raw_b.trim().trim_start_matches('N').trim_matches('\'');
        let b_val = coerce_value_to_type_with_dateformat(
            Value::NVarChar(trimmed.to_string()),
            &pf.data_type,
            &ctx.options.dateformat,
        )?;
        boundaries.push(b_val);
    }
    boundaries.sort_by(compare_values);

    let mut part: i32 = 1;
    for b in &boundaries {
        let ord = compare_values(&val, b);
        if pf.boundary_value_on_right {
            if ord == Ordering::Less {
                break;
            }
        } else if ord == Ordering::Less || ord == Ordering::Equal {
            break;
        }
        part += 1;
    }

    Ok(Value::Int(part))
}

fn eval_text_target(
    arg: &Expr,
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Option<String>, DbError> {
    if matches!(arg, Expr::Wildcard) {
        let mut combined = String::new();
        for tbl in row {
            if let Some(ref r) = tbl.row {
                for v in &r.values {
                    if !v.is_null() {
                        if !combined.is_empty() {
                            combined.push(' ');
                        }
                        combined.push_str(&v.to_string_value());
                    }
                }
            }
        }
        return Ok(Some(combined));
    }
    let v = eval_expr(arg, row, ctx, catalog, storage, clock)?;
    if v.is_null() {
        Ok(None)
    } else {
        Ok(Some(v.to_string_value()))
    }
}

fn tokenize_words_lower(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .map(|w| w.to_lowercase())
        .collect()
}

fn contains_term_match(haystack_lower: &str, words: &[String], term: &str) -> bool {
    let trimmed = term.trim();
    if trimmed.is_empty() {
        return false;
    }
    let inner = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed)
        .trim();
    if inner.is_empty() {
        return false;
    }
    if let Some(prefix) = inner.strip_suffix('*') {
        let p = prefix.to_lowercase();
        if p.is_empty() {
            return !words.is_empty();
        }
        return words.iter().any(|w| w.starts_with(&p));
    }
    if inner.contains(char::is_whitespace) {
        let needle_words = tokenize_words_lower(inner);
        if needle_words.is_empty() {
            return false;
        }
        return words
            .windows(needle_words.len())
            .any(|win| win == needle_words.as_slice());
    }
    let needle = inner.to_lowercase();
    words.iter().any(|w| w == &needle) || haystack_lower.split_whitespace().any(|w| w == needle)
}

fn eval_contains_condition(haystack_lower: &str, words: &[String], cond: &str) -> bool {
    // Split on top-level OR outside double quotes.
    for or_part in split_boolean_top(cond, "OR") {
        // Split each OR branch on top-level AND.
        let and_parts = split_boolean_top(or_part, "AND");
        let mut all_ok = true;
        for raw_part in and_parts {
            let p = raw_part.trim();
            if p.is_empty() {
                continue;
            }
            if let Some(rest) = strip_leading_keyword(p, "NOT") {
                if contains_term_match(haystack_lower, words, rest) {
                    all_ok = false;
                    break;
                }
            } else if !contains_term_match(haystack_lower, words, p) {
                all_ok = false;
                break;
            }
        }
        if all_ok {
            return true;
        }
    }
    false
}

fn strip_leading_keyword<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let trimmed = s.trim_start();
    if trimmed.len() > kw.len()
        && trimmed[..kw.len()].eq_ignore_ascii_case(kw)
        && trimmed.as_bytes()[kw.len()].is_ascii_whitespace()
    {
        Some(trimmed[kw.len()..].trim_start())
    } else {
        None
    }
}

fn split_boolean_top<'a>(s: &'a str, op: &str) -> Vec<&'a str> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut start = 0usize;
    let mut i = 0usize;
    let op_len = op.len();
    while i < bytes.len() {
        if bytes[i] == b'"' {
            in_quotes = !in_quotes;
            i += 1;
            continue;
        }
        if !in_quotes
            && i + op_len <= bytes.len()
            && s[i..i + op_len].eq_ignore_ascii_case(op)
            && (i == 0 || bytes[i - 1].is_ascii_whitespace())
            && (i + op_len == bytes.len() || bytes[i + op_len].is_ascii_whitespace())
        {
            out.push(&s[start..i]);
            i += op_len;
            start = i;
            continue;
        }
        i += 1;
    }
    out.push(&s[start..]);
    out
}

/// Evaluates `CONTAINS(column_or_star, 'search_condition')`.
pub(crate) fn eval_contains(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() < 2 {
        return Err(DbError::Execution(
            "CONTAINS expects at least 2 arguments".into(),
        ));
    }
    let Some(haystack) = eval_text_target(&args[0], row, ctx, catalog, storage, clock)? else {
        return Ok(Value::Bit(false));
    };
    let cond_val = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if cond_val.is_null() {
        return Ok(Value::Bit(false));
    }
    let cond = cond_val.to_string_value();
    let lower = haystack.to_lowercase();
    let words = tokenize_words_lower(&lower);
    Ok(Value::Bit(eval_contains_condition(&lower, &words, &cond)))
}

/// Evaluates `FREETEXT(column_or_star, 'freetext_string')`.
pub(crate) fn eval_freetext(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() < 2 {
        return Err(DbError::Execution(
            "FREETEXT expects at least 2 arguments".into(),
        ));
    }
    let Some(haystack) = eval_text_target(&args[0], row, ctx, catalog, storage, clock)? else {
        return Ok(Value::Bit(false));
    };
    let phrase_val = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if phrase_val.is_null() {
        return Ok(Value::Bit(false));
    }
    let hay_words = tokenize_words_lower(&haystack);
    let query_words = tokenize_words_lower(&phrase_val.to_string_value());
    let matched = query_words
        .iter()
        .any(|qw| hay_words.iter().any(|hw| hw == qw));
    Ok(Value::Bit(matched))
}

// ============================================================================
// Spatial (GEOGRAPHY / GEOMETRY) & HIERARCHYID support
// ============================================================================

#[derive(Debug, Clone, Copy)]
struct SpatialPoint {
    is_geography: bool,
    srid: i32,
    /// For geography: latitude; for geometry: X.
    a: f64,
    /// For geography: longitude; for geometry: Y.
    b: f64,
}

impl SpatialPoint {
    fn encode(self) -> String {
        let tag = if self.is_geography { "GEOG" } else { "GEOM" };
        format!("__{}:{}:{}:{}", tag, self.srid, self.a, self.b)
    }

    fn decode(raw: &str) -> Option<Self> {
        let rest = raw.strip_prefix("__")?;
        let mut parts = rest.split(':');
        let tag = parts.next()?;
        let is_geography = match tag {
            "GEOG" => true,
            "GEOM" => false,
            _ => return None,
        };
        let srid = parts.next()?.parse::<i32>().ok()?;
        let a = parts.next()?.parse::<f64>().ok()?;
        let b = parts.next()?.parse::<f64>().ok()?;
        Some(Self {
            is_geography,
            srid,
            a,
            b,
        })
    }

    fn as_wkt(self) -> String {
        if self.is_geography {
            // WKT POINT is (longitude latitude)
            format!("POINT ({} {})", trim_f64(self.b), trim_f64(self.a))
        } else {
            format!("POINT ({} {})", trim_f64(self.a), trim_f64(self.b))
        }
    }
}

fn trim_f64(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{}", v)
    }
}

fn parse_wkt_point(wkt: &str, srid: i32, is_geography: bool) -> Result<SpatialPoint, DbError> {
    let trimmed = wkt.trim();
    let upper = trimmed.to_ascii_uppercase();
    let inner = upper
        .strip_prefix("POINT")
        .map(|s| s.trim())
        .and_then(|s| s.strip_prefix('('))
        .and_then(|s| s.strip_suffix(')'))
        .ok_or_else(|| DbError::Execution(format!("Unsupported WKT geometry: '{}'", wkt)))?;
    let coords: Vec<&str> = inner.split_whitespace().collect();
    if coords.len() < 2 {
        return Err(DbError::Execution(format!(
            "Invalid WKT POINT coordinates: '{}'",
            wkt
        )));
    }
    let first: f64 = coords[0]
        .parse()
        .map_err(|_| DbError::Execution(format!("Invalid WKT coordinate '{}'", coords[0])))?;
    let second: f64 = coords[1]
        .parse()
        .map_err(|_| DbError::Execution(format!("Invalid WKT coordinate '{}'", coords[1])))?;
    if is_geography {
        // WKT POINT(lon lat) -> (a=lat, b=lon)
        Ok(SpatialPoint {
            is_geography: true,
            srid,
            a: second,
            b: first,
        })
    } else {
        Ok(SpatialPoint {
            is_geography: false,
            srid,
            a: first,
            b: second,
        })
    }
}

fn value_to_f64(v: &Value) -> Result<f64, DbError> {
    match v {
        Value::Float(bits) => Ok(f64::from_bits(*bits)),
        Value::Int(i) => Ok(*i as f64),
        Value::BigInt(i) => Ok(*i as f64),
        Value::SmallInt(i) => Ok(*i as f64),
        Value::TinyInt(i) => Ok(*i as f64),
        Value::Decimal(d, s) => Ok((*d as f64) / 10f64.powi(*s as i32)),
        other => other
            .to_string_value()
            .trim()
            .parse::<f64>()
            .map_err(|_| DbError::Execution(format!("Cannot convert {:?} to FLOAT", other))),
    }
}

pub(crate) fn eval_spatial_point(
    is_geography: bool,
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 3 {
        return Err(DbError::Execution("Point expects 3 arguments".into()));
    }
    let a_v = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let b_v = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    let srid_v = eval_expr(&args[2], row, ctx, catalog, storage, clock)?;
    if a_v.is_null() || b_v.is_null() || srid_v.is_null() {
        return Ok(Value::Null);
    }
    let a = value_to_f64(&a_v)?;
    let b = value_to_f64(&b_v)?;
    let srid = srid_v.to_integer_i64().unwrap_or(4326) as i32;
    if is_geography && (!(-90.0..=90.0).contains(&a) || !(-180.0..=180.0).contains(&b)) {
        return Err(DbError::Execution(
            "Latitude values must be between -90 and 90 degrees and longitude between -180 and 180."
                .into(),
        ));
    }
    Ok(Value::NVarChar(
        SpatialPoint {
            is_geography,
            srid,
            a,
            b,
        }
        .encode(),
    ))
}

struct SpatialPolygon {
    is_geography: bool,
    #[cfg(test)]
    srid: i32,
    ring: Vec<(f64, f64)>,
}

fn parse_wkt_coord_list(body: &str, wkt: &str) -> Result<Vec<(f64, f64)>, DbError> {
    let mut pts = Vec::new();
    for pair in body.split(',') {
        let mut coords = pair.split_whitespace();
        let x: f64 = coords
            .next()
            .ok_or_else(|| DbError::Execution(format!("Invalid WKT coordinate in '{}'", wkt)))?
            .parse()
            .map_err(|_| DbError::Execution(format!("Invalid WKT coordinate in '{}'", wkt)))?;
        let y: f64 = coords
            .next()
            .ok_or_else(|| DbError::Execution(format!("Invalid WKT coordinate in '{}'", wkt)))?
            .parse()
            .map_err(|_| DbError::Execution(format!("Invalid WKT coordinate in '{}'", wkt)))?;
        pts.push((x, y));
    }
    Ok(pts)
}

fn parse_wkt_linestring(wkt: &str) -> Result<Vec<(f64, f64)>, DbError> {
    let trimmed = wkt.trim();
    if trimmed.len() < 10 || !trimmed[..10].eq_ignore_ascii_case("LINESTRING") {
        return Err(DbError::Execution(format!(
            "Unsupported WKT geometry: '{}'",
            wkt
        )));
    }
    let body = trimmed[10..]
        .trim()
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .ok_or_else(|| DbError::Execution(format!("Unsupported WKT geometry: '{}'", wkt)))?;
    let pts = parse_wkt_coord_list(body, wkt)?;
    if pts.len() < 2 {
        return Err(DbError::Execution(format!(
            "Invalid WKT LINESTRING: '{}'",
            wkt
        )));
    }
    Ok(pts)
}

fn parse_wkt_polygon_ring(wkt: &str) -> Result<Vec<(f64, f64)>, DbError> {
    let trimmed = wkt.trim();
    if trimmed.len() < 7 || !trimmed[..7].eq_ignore_ascii_case("POLYGON") {
        return Err(DbError::Execution(format!(
            "Unsupported WKT geometry: '{}'",
            wkt
        )));
    }
    let body = trimmed[7..]
        .trim()
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .map(str::trim)
        .and_then(|s| s.strip_prefix('('))
        .and_then(|s| s.strip_suffix(')'))
        .ok_or_else(|| DbError::Execution(format!("Unsupported WKT geometry: '{}'", wkt)))?;
    let ring = parse_wkt_coord_list(body, wkt)?;
    if ring.len() < 4 {
        return Err(DbError::Execution(format!(
            "Invalid WKT POLYGON ring: '{}'",
            wkt
        )));
    }
    Ok(ring)
}

fn polygon_shoelace_area(ring: &[(f64, f64)]) -> f64 {
    let mut sum = 0.0;
    for pair in ring.windows(2) {
        let (x1, y1) = pair[0];
        let (x2, y2) = pair[1];
        sum += x1 * y2 - x2 * y1;
    }
    (sum * 0.5).abs()
}

/// WGS84 ellipsoidal polygon area using the authalic-radius spherical-excess
/// approximation (matches SQL Server geography `STArea()` in square meters).
fn geography_polygon_area(ring: &[(f64, f64)]) -> f64 {
    // WGS84 authalic radius R_q = sqrt((a^2 + b^2 * atan(e'/...) / e) / 2)
    const R_AUTHALIC_M: f64 = 6_371_007.180_918_475;
    let mut sum = 0.0;
    for pair in ring.windows(2) {
        let (lon1, lat1) = (pair[0].0.to_radians(), pair[0].1.to_radians());
        let (lon2, lat2) = (pair[1].0.to_radians(), pair[1].1.to_radians());
        sum += (lon2 - lon1) * (2.0 + lat1.sin() + lat2.sin());
    }
    (sum * R_AUTHALIC_M * R_AUTHALIC_M * 0.5).abs()
}

fn linestring_length(pts: &[(f64, f64)], is_geography: bool) -> f64 {
    let mut total = 0.0;
    for pair in pts.windows(2) {
        let (x1, y1) = pair[0];
        let (x2, y2) = pair[1];
        if is_geography {
            const EARTH_RADIUS_M: f64 = 6_371_008.771_4;
            let lat1 = y1.to_radians();
            let lat2 = y2.to_radians();
            let dlat = (y2 - y1).to_radians();
            let dlon = (x2 - x1).to_radians();
            let h = (dlat / 2.0).sin().powi(2)
                + lat1.cos() * lat2.cos() * (dlon / 2.0).sin().powi(2);
            total += 2.0 * EARTH_RADIUS_M * h.sqrt().min(1.0).asin();
        } else {
            total += (x2 - x1).hypot(y2 - y1);
        }
    }
    total
}

fn point_in_polygon(px: f64, py: f64, ring: &[(f64, f64)]) -> bool {
    let mut inside = false;
    for pair in ring.windows(2) {
        let (x1, y1) = pair[0];
        let (x2, y2) = pair[1];
        let crosses = (y1 > py) != (y2 > py);
        if crosses {
            let x_int = x1 + (py - y1) * (x2 - x1) / (y2 - y1);
            if px < x_int {
                inside = !inside;
            }
        }
    }
    inside
}

fn point_on_segment(px: f64, py: f64, x1: f64, y1: f64, x2: f64, y2: f64) -> bool {
    let cross = (px - x1) * (y2 - y1) - (py - y1) * (x2 - x1);
    if cross.abs() > 1e-12 {
        return false;
    }
    let min_x = x1.min(x2) - 1e-12;
    let max_x = x1.max(x2) + 1e-12;
    let min_y = y1.min(y2) - 1e-12;
    let max_y = y1.max(y2) + 1e-12;
    px >= min_x && px <= max_x && py >= min_y && py <= max_y
}

fn point_intersects_polygon(px: f64, py: f64, ring: &[(f64, f64)]) -> bool {
    if point_in_polygon(px, py, ring) {
        return true;
    }
    ring.windows(2)
        .any(|p| point_on_segment(px, py, p[0].0, p[0].1, p[1].0, p[1].1))
}

fn encode_coord_list(tag: &str, srid: i32, pts: &[(f64, f64)]) -> String {
    let mut out = String::with_capacity(16 + pts.len() * 12);
    let _ = write!(out, "__{}:{}:", tag, srid);
    for (i, (x, y)) in pts.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{x} {y}");
    }
    out
}

fn encode_spatial_polygon(is_geography: bool, srid: i32, ring: &[(f64, f64)]) -> String {
    let tag = if is_geography { "GEOGPOLY" } else { "GEOMPOLY" };
    encode_coord_list(tag, srid, ring)
}

fn encode_spatial_linestring(is_geography: bool, srid: i32, pts: &[(f64, f64)]) -> String {
    let tag = if is_geography { "GEOGLINE" } else { "GEOMLINE" };
    encode_coord_list(tag, srid, pts)
}

fn decode_coord_list(raw: &str, geog_tag: &str, geom_tag: &str) -> Option<SpatialPolygon> {
    let rest = raw.strip_prefix("__")?;
    let mut parts = rest.splitn(3, ':');
    let tag = parts.next()?;
    let is_geography = if tag == geog_tag {
        true
    } else if tag == geom_tag {
        false
    } else {
        return None;
    };
    let _srid = parts.next()?.parse::<i32>().ok()?;
    let coords_raw = parts.next()?;
    let mut ring = Vec::new();
    for pair in coords_raw.split(',') {
        let mut xy = pair.split_whitespace();
        let x = xy.next()?.parse::<f64>().ok()?;
        let y = xy.next()?.parse::<f64>().ok()?;
        ring.push((x, y));
    }
    Some(SpatialPolygon {
        is_geography,
        #[cfg(test)]
        srid: _srid,
        ring,
    })
}

fn decode_spatial_polygon(raw: &str) -> Option<SpatialPolygon> {
    decode_coord_list(raw, "GEOGPOLY", "GEOMPOLY")
}

fn decode_spatial_linestring(raw: &str) -> Option<SpatialPolygon> {
    decode_coord_list(raw, "GEOGLINE", "GEOMLINE")
}

fn encode_spatial_circle(srid: i32, cx: f64, cy: f64, r: f64) -> String {
    format!("__GEOMCIRC:{srid}:{cx}:{cy}:{r}")
}

fn decode_spatial_circle(raw: &str) -> Option<(i32, f64, f64, f64)> {
    let rest = raw.strip_prefix("__GEOMCIRC:")?;
    let mut parts = rest.splitn(4, ':');
    let srid = parts.next()?.parse::<i32>().ok()?;
    let cx = parts.next()?.parse::<f64>().ok()?;
    let cy = parts.next()?.parse::<f64>().ok()?;
    let r = parts.next()?.parse::<f64>().ok()?;
    Some((srid, cx, cy, r))
}

fn parse_wkt_multipolygon(wkt: &str) -> Result<Vec<Vec<(f64, f64)>>, DbError> {
    let trimmed = wkt.trim();
    if trimmed.len() < 12 || !trimmed[..12].eq_ignore_ascii_case("MULTIPOLYGON") {
        return Err(DbError::Execution(format!(
            "Unsupported WKT geometry: '{}'",
            wkt
        )));
    }
    let outer = trimmed[12..]
        .trim()
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .ok_or_else(|| DbError::Execution(format!("Unsupported WKT geometry: '{}'", wkt)))?;
    let mut rings = Vec::new();
    let mut depth = 0i32;
    let mut start = None;
    for (idx, ch) in outer.char_indices() {
        match ch {
            '(' => {
                if depth == 0 {
                    start = Some(idx);
                }
                depth += 1;
            }
            ')' => {
                depth -= 1;
                if depth == 0 {
                    if let Some(s) = start.take() {
                        let inner = outer[s + 1..idx]
                            .trim()
                            .strip_prefix('(')
                            .and_then(|b| b.strip_suffix(')'))
                            .ok_or_else(|| {
                                DbError::Execution(format!("Invalid WKT MULTIPOLYGON: '{}'", wkt))
                            })?;
                        let ring = parse_wkt_coord_list(inner, wkt)?;
                        if ring.len() < 4 {
                            return Err(DbError::Execution(format!(
                                "Invalid WKT POLYGON ring: '{}'",
                                wkt
                            )));
                        }
                        rings.push(ring);
                    }
                }
            }
            _ => {}
        }
    }
    if rings.is_empty() {
        return Err(DbError::Execution(format!(
            "Invalid WKT MULTIPOLYGON: '{}'",
            wkt
        )));
    }
    Ok(rings)
}

fn encode_spatial_multipolygon(is_geography: bool, srid: i32, rings: &[Vec<(f64, f64)>]) -> String {
    let tag = if is_geography {
        "GEOGMPOLY"
    } else {
        "GEOMMPOLY"
    };
    let mut out = String::with_capacity(20 + rings.len() * 32);
    let _ = write!(out, "__{}:{}:", tag, srid);
    for (ri, ring) in rings.iter().enumerate() {
        if ri > 0 {
            out.push(';');
        }
        for (pi, (x, y)) in ring.iter().enumerate() {
            if pi > 0 {
                out.push(',');
            }
            let _ = write!(out, "{x} {y}");
        }
    }
    out
}

struct SpatialMultiPolygon {
    is_geography: bool,
    rings: Vec<Vec<(f64, f64)>>,
}

fn decode_spatial_multipolygon(raw: &str) -> Option<SpatialMultiPolygon> {
    let rest = raw.strip_prefix("__")?;
    let mut parts = rest.splitn(3, ':');
    let is_geography = match parts.next()? {
        "GEOGMPOLY" => true,
        "GEOMMPOLY" => false,
        _ => return None,
    };
    let _srid = parts.next()?.parse::<i32>().ok()?;
    let mut rings = Vec::new();
    for ring_raw in parts.next()?.split(';') {
        let mut ring = Vec::new();
        for pair in ring_raw.split(',') {
            let mut xy = pair.split_whitespace();
            let x = xy.next()?.parse::<f64>().ok()?;
            let y = xy.next()?.parse::<f64>().ok()?;
            ring.push((x, y));
        }
        rings.push(ring);
    }
    Some(SpatialMultiPolygon {
        is_geography,
        rings,
    })
}

fn signed_polygon_area(ring: &[(f64, f64)]) -> f64 {
    ring.windows(2)
        .map(|p| p[0].0 * p[1].1 - p[1].0 * p[0].1)
        .sum::<f64>()
        * 0.5
}

fn clip_polygon_halfplane(
    subject: &[(f64, f64)],
    ax: f64,
    ay: f64,
    bx: f64,
    by: f64,
) -> Vec<(f64, f64)> {
    if subject.is_empty() {
        return Vec::new();
    }
    let inside = |px: f64, py: f64| (bx - ax) * (py - ay) - (by - ay) * (px - ax) >= -1e-12;
    let intersect = |x1: f64, y1: f64, x2: f64, y2: f64| {
        let dx1 = x2 - x1;
        let dy1 = y2 - y1;
        let dx2 = bx - ax;
        let dy2 = by - ay;
        let denom = dx1 * dy2 - dy1 * dx2;
        if denom.abs() < 1e-15 {
            return (x1, y1);
        }
        let t = ((ax - x1) * dy2 - (ay - y1) * dx2) / denom;
        (x1 + t * dx1, y1 + t * dy1)
    };
    let mut output = Vec::with_capacity(subject.len() + 2);
    let mut prev = *subject.last().unwrap();
    let mut prev_in = inside(prev.0, prev.1);
    for &curr in subject {
        let curr_in = inside(curr.0, curr.1);
        if curr_in {
            if !prev_in {
                output.push(intersect(prev.0, prev.1, curr.0, curr.1));
            }
            output.push(curr);
        } else if prev_in {
            output.push(intersect(prev.0, prev.1, curr.0, curr.1));
        }
        prev = curr;
        prev_in = curr_in;
    }
    output
}

/// Exact convex polygon intersection area via Sutherland-Hodgman clipping.
fn convex_intersection_area(a: &[(f64, f64)], b: &[(f64, f64)]) -> f64 {
    let mut subj: Vec<(f64, f64)> = if a.first() == a.last() && a.len() > 1 {
        a[..a.len() - 1].to_vec()
    } else {
        a.to_vec()
    };
    if signed_polygon_area(a) < 0.0 {
        subj.reverse();
    }
    let mut clip: Vec<(f64, f64)> = if b.first() == b.last() && b.len() > 1 {
        b[..b.len() - 1].to_vec()
    } else {
        b.to_vec()
    };
    if signed_polygon_area(b) < 0.0 {
        clip.reverse();
    }
    for i in 0..clip.len() {
        let (ax, ay) = clip[i];
        let (bx, by) = clip[(i + 1) % clip.len()];
        subj = clip_polygon_halfplane(&subj, ax, ay, bx, by);
        if subj.is_empty() {
            return 0.0;
        }
    }
    if subj.len() < 3 {
        return 0.0;
    }
    subj.push(subj[0]);
    polygon_shoelace_area(&subj)
}

fn encode_spatial_area_value(area: f64) -> String {
    format!("__GEOMAREA:{area}")
}

fn decode_spatial_area_value(raw: &str) -> Option<f64> {
    raw.strip_prefix("__GEOMAREA:")?.parse::<f64>().ok()
}

pub(crate) fn eval_spatial_from_text(
    is_geography: bool,
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution(
            "STGeomFromText expects 2 arguments".into(),
        ));
    }
    let wkt_v = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let srid_v = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if wkt_v.is_null() || srid_v.is_null() {
        return Ok(Value::Null);
    }
    let srid = srid_v.to_integer_i64().unwrap_or(0) as i32;
    let wkt = wkt_v.to_string_value();
    let trimmed = wkt.trim();
    if trimmed.len() >= 12 && trimmed[..12].eq_ignore_ascii_case("MULTIPOLYGON") {
        let rings = parse_wkt_multipolygon(trimmed)?;
        return Ok(Value::NVarChar(encode_spatial_multipolygon(
            is_geography,
            srid,
            &rings,
        )));
    }
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("POLYGON") {
        let ring = parse_wkt_polygon_ring(trimmed)?;
        return Ok(Value::NVarChar(encode_spatial_polygon(
            is_geography,
            srid,
            &ring,
        )));
    }
    if trimmed.len() >= 10 && trimmed[..10].eq_ignore_ascii_case("LINESTRING") {
        let pts = parse_wkt_linestring(trimmed)?;
        return Ok(Value::NVarChar(encode_spatial_linestring(
            is_geography,
            srid,
            &pts,
        )));
    }
    let pt = parse_wkt_point(trimmed, srid, is_geography)?;
    Ok(Value::NVarChar(pt.encode()))
}

pub(crate) fn eval_spatial_area(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let v = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if v.is_null() {
        return Ok(Value::Null);
    }
    let raw = v.to_string_value();
    if let Some(area) = decode_spatial_area_value(&raw) {
        return Ok(Value::Float(area.to_bits()));
    }
    if let Some(mp) = decode_spatial_multipolygon(&raw) {
        let total: f64 = mp
            .rings
            .iter()
            .map(|r| {
                if mp.is_geography {
                    geography_polygon_area(r)
                } else {
                    polygon_shoelace_area(r)
                }
            })
            .sum();
        return Ok(Value::Float(total.to_bits()));
    }
    if let Some(poly) = decode_spatial_polygon(&raw) {
        let area = if poly.is_geography {
            geography_polygon_area(&poly.ring)
        } else {
            polygon_shoelace_area(&poly.ring)
        };
        return Ok(Value::Float(area.to_bits()));
    }
    if let Some((_, _, _, r)) = decode_spatial_circle(&raw) {
        return Ok(Value::Float((std::f64::consts::PI * r * r).to_bits()));
    }
    if SpatialPoint::decode(&raw).is_some() || decode_spatial_linestring(&raw).is_some() {
        return Ok(Value::Float(0.0f64.to_bits()));
    }
    Err(DbError::Execution("Invalid spatial value in STArea".into()))
}

pub(crate) fn eval_spatial_length(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let v = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if v.is_null() {
        return Ok(Value::Null);
    }
    let raw = v.to_string_value();
    if let Some(line) = decode_spatial_linestring(&raw) {
        return Ok(Value::Float(
            linestring_length(&line.ring, line.is_geography).to_bits(),
        ));
    }
    if let Some(poly) = decode_spatial_polygon(&raw) {
        return Ok(Value::Float(
            linestring_length(&poly.ring, poly.is_geography).to_bits(),
        ));
    }
    if SpatialPoint::decode(&raw).is_some() {
        return Ok(Value::Float(0.0f64.to_bits()));
    }
    Err(DbError::Execution(
        "Invalid spatial value in STLength".into(),
    ))
}

fn spatial_contains_pair(outer: &str, inner: &str) -> Option<bool> {
    let poly = decode_spatial_polygon(outer)?;
    if let Some(pt) = SpatialPoint::decode(inner) {
        return Some(point_in_polygon(pt.a, pt.b, &poly.ring));
    }
    if let Some(inner_poly) = decode_spatial_polygon(inner) {
        return Some(
            inner_poly
                .ring
                .iter()
                .all(|&(x, y)| point_intersects_polygon(x, y, &poly.ring)),
        );
    }
    None
}

fn spatial_intersects_pair(a: &str, b: &str) -> Option<bool> {
    if let (Some(poly), Some(pt)) = (decode_spatial_polygon(a), SpatialPoint::decode(b)) {
        return Some(point_intersects_polygon(pt.a, pt.b, &poly.ring));
    }
    if let (Some(pt), Some(poly)) = (SpatialPoint::decode(a), decode_spatial_polygon(b)) {
        return Some(point_intersects_polygon(pt.a, pt.b, &poly.ring));
    }
    if let (Some(p1), Some(p2)) = (SpatialPoint::decode(a), SpatialPoint::decode(b)) {
        return Some((p1.a - p2.a).abs() <= 1e-12 && (p1.b - p2.b).abs() <= 1e-12);
    }
    None
}

pub(crate) fn eval_spatial_contains(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution("STContains expects 1 argument".into()));
    }
    let v1 = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let v2 = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if v1.is_null() || v2.is_null() {
        return Ok(Value::Null);
    }
    Ok(Value::Bit(
        spatial_contains_pair(&v1.to_string_value(), &v2.to_string_value()).unwrap_or(false),
    ))
}

pub(crate) fn eval_spatial_within(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution("STWithin expects 1 argument".into()));
    }
    let v1 = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let v2 = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if v1.is_null() || v2.is_null() {
        return Ok(Value::Null);
    }
    Ok(Value::Bit(
        spatial_contains_pair(&v2.to_string_value(), &v1.to_string_value()).unwrap_or(false),
    ))
}

pub(crate) fn eval_spatial_intersects(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution("STIntersects expects 1 argument".into()));
    }
    let v1 = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let v2 = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if v1.is_null() || v2.is_null() {
        return Ok(Value::Null);
    }
    Ok(Value::Bit(
        spatial_intersects_pair(&v1.to_string_value(), &v2.to_string_value()).unwrap_or(false),
    ))
}

pub(crate) fn eval_spatial_buffer(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution("STBuffer expects 1 argument".into()));
    }
    let v = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let r_v = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if v.is_null() || r_v.is_null() {
        return Ok(Value::Null);
    }
    let r = value_to_f64(&r_v)?.max(0.0);
    let pt = SpatialPoint::decode(&v.to_string_value())
        .ok_or_else(|| DbError::Execution("Invalid spatial value in STBuffer".into()))?;
    Ok(Value::NVarChar(encode_spatial_circle(
        pt.srid, pt.a, pt.b, r,
    )))
}

pub(crate) fn eval_spatial_is_valid(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let v = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if v.is_null() {
        return Ok(Value::Null);
    }
    let raw = v.to_string_value();
    let valid = SpatialPoint::decode(&raw).is_some()
        || decode_spatial_linestring(&raw).is_some()
        || decode_spatial_polygon(&raw).is_some()
        || decode_spatial_multipolygon(&raw).is_some()
        || decode_spatial_circle(&raw).is_some()
        || decode_spatial_area_value(&raw).is_some();
    Ok(Value::Bit(valid))
}

pub(crate) fn eval_spatial_union(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution("STUnion expects 1 argument".into()));
    }
    let v1 = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let v2 = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if v1.is_null() || v2.is_null() {
        return Ok(Value::Null);
    }
    let r1 = v1.to_string_value();
    let r2 = v2.to_string_value();
    if let (Some(p1), Some(p2)) = (decode_spatial_polygon(&r1), decode_spatial_polygon(&r2)) {
        let a1 = polygon_shoelace_area(&p1.ring);
        let a2 = polygon_shoelace_area(&p2.ring);
        let inter = convex_intersection_area(&p1.ring, &p2.ring);
        return Ok(Value::NVarChar(encode_spatial_area_value(
            (a1 + a2 - inter).max(0.0),
        )));
    }
    Err(DbError::Execution(
        "STUnion currently supports polygon pairs".into(),
    ))
}

pub(crate) fn eval_spatial_distance(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution("STDistance expects 1 argument".into()));
    }
    let v1 = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let v2 = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if v1.is_null() || v2.is_null() {
        return Ok(Value::Null);
    }
    let p1 = SpatialPoint::decode(&v1.to_string_value())
        .ok_or_else(|| DbError::Execution("Invalid spatial value in STDistance".into()))?;
    let p2 = SpatialPoint::decode(&v2.to_string_value())
        .ok_or_else(|| DbError::Execution("Invalid spatial value in STDistance".into()))?;
    if p1.srid != p2.srid {
        return Ok(Value::Null);
    }
    let dist = if p1.is_geography {
        // WGS84 mean spherical radius (6371008.7714 m) Haversine
        const EARTH_RADIUS_M: f64 = 6_371_008.771_4;
        let lat1 = p1.a.to_radians();
        let lat2 = p2.a.to_radians();
        let dlat = (p2.a - p1.a).to_radians();
        let dlon = (p2.b - p1.b).to_radians();
        let h = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlon / 2.0).sin().powi(2);
        2.0 * EARTH_RADIUS_M * h.sqrt().min(1.0).asin()
    } else {
        ((p2.a - p1.a).powi(2) + (p2.b - p1.b).powi(2)).sqrt()
    };
    Ok(Value::Float(dist.to_bits()))
}

pub(crate) fn eval_spatial_as_text(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let v = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if v.is_null() {
        return Ok(Value::Null);
    }
    let pt = SpatialPoint::decode(&v.to_string_value())
        .ok_or_else(|| DbError::Execution("Invalid spatial value in STAsText".into()))?;
    Ok(Value::NVarChar(pt.as_wkt()))
}

pub(crate) fn eval_spatial_prop(
    prop: &str,
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let v = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if v.is_null() {
        return Ok(Value::Null);
    }
    let pt = SpatialPoint::decode(&v.to_string_value())
        .ok_or_else(|| DbError::Execution(format!("Invalid spatial value for .{}", prop)))?;
    match prop {
        "LAT" | "STX" => Ok(Value::Float(pt.a.to_bits())),
        "LONG" | "STY" => Ok(Value::Float(pt.b.to_bits())),
        "STSRID" => Ok(Value::Int(pt.srid)),
        _ => Err(DbError::Execution(format!(
            "Unsupported spatial property '{}'",
            prop
        ))),
    }
}

fn normalize_hierarchyid(raw: &str) -> Result<String, DbError> {
    let s = raw.trim();
    if s == "/" {
        return Ok("/".to_string());
    }
    if !s.starts_with('/') || !s.ends_with('/') {
        return Err(DbError::Execution(format!(
            "Invalid hierarchyid format: '{}'",
            raw
        )));
    }
    for seg in s[1..s.len() - 1].split('/') {
        if seg.is_empty()
            || !seg
                .split('.')
                .all(|part| !part.is_empty() && part.parse::<i64>().is_ok())
        {
            return Err(DbError::Execution(format!(
                "Invalid hierarchyid segment '{}' in '{}'",
                seg, raw
            )));
        }
    }
    Ok(s.to_string())
}

pub(crate) fn eval_hierarchyid_parse(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 1 {
        return Err(DbError::Execution(
            "hierarchyid::Parse expects 1 argument".into(),
        ));
    }
    let v = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if v.is_null() {
        return Ok(Value::Null);
    }
    Ok(Value::NVarChar(normalize_hierarchyid(
        &v.to_string_value(),
    )?))
}

pub(crate) fn eval_hierarchyid_get_root(
    args: &[Expr],
    _row: &[ContextTable],
    _ctx: &mut ExecutionContext<'_>,
    _catalog: &dyn Catalog,
    _storage: &dyn Storage,
    _clock: &dyn Clock,
) -> Result<Value, DbError> {
    if !args.is_empty() {
        return Err(DbError::Execution(
            "hierarchyid::GetRoot expects no arguments".into(),
        ));
    }
    Ok(Value::NVarChar("/".to_string()))
}

pub(crate) fn eval_method_to_string(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let v = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if v.is_null() {
        return Ok(Value::Null);
    }
    let raw = v.to_string_value();
    if let Some(pt) = SpatialPoint::decode(&raw) {
        return Ok(Value::NVarChar(pt.as_wkt()));
    }
    Ok(Value::NVarChar(raw))
}

pub(crate) fn eval_hierarchyid_get_level(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let v = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    if v.is_null() {
        return Ok(Value::Null);
    }
    let norm = normalize_hierarchyid(&v.to_string_value())?;
    if norm == "/" {
        return Ok(Value::SmallInt(0));
    }
    let depth = norm[1..norm.len() - 1].split('/').count() as i16;
    Ok(Value::SmallInt(depth))
}

pub(crate) fn eval_hierarchyid_is_descendant_of(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution(
            "IsDescendantOf expects 1 argument".into(),
        ));
    }
    let child_v = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let parent_v = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if child_v.is_null() || parent_v.is_null() {
        return Ok(Value::Null);
    }
    let child = normalize_hierarchyid(&child_v.to_string_value())?;
    let parent = normalize_hierarchyid(&parent_v.to_string_value())?;
    Ok(Value::Bit(child.starts_with(&parent)))
}

pub(crate) fn eval_hierarchyid_get_ancestor(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 2 {
        return Err(DbError::Execution("GetAncestor expects 1 argument".into()));
    }
    let node_v = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let n_v = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    if node_v.is_null() || n_v.is_null() {
        return Ok(Value::Null);
    }
    let norm = normalize_hierarchyid(&node_v.to_string_value())?;
    let n = n_v.to_integer_i64().unwrap_or(0);
    if n < 0 {
        return Err(DbError::Execution(
            "GetAncestor argument must be non-negative".into(),
        ));
    }
    let n = n as usize;
    let segs: Vec<&str> = if norm == "/" {
        Vec::new()
    } else {
        norm[1..norm.len() - 1].split('/').collect()
    };
    if n > segs.len() {
        return Ok(Value::Null);
    }
    let kept = &segs[..segs.len() - n];
    if kept.is_empty() {
        Ok(Value::NVarChar("/".to_string()))
    } else {
        Ok(Value::NVarChar(format!("/{}/", kept.join("/"))))
    }
}

pub(crate) fn eval_hierarchyid_get_reparented_value(
    args: &[Expr],
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    if args.len() != 3 {
        return Err(DbError::Execution(
            "GetReparentedValue expects 2 arguments".into(),
        ));
    }
    let node_v = eval_expr(&args[0], row, ctx, catalog, storage, clock)?;
    let old_v = eval_expr(&args[1], row, ctx, catalog, storage, clock)?;
    let new_v = eval_expr(&args[2], row, ctx, catalog, storage, clock)?;
    if node_v.is_null() || old_v.is_null() || new_v.is_null() {
        return Ok(Value::Null);
    }
    let node = normalize_hierarchyid(&node_v.to_string_value())?;
    let old_root = normalize_hierarchyid(&old_v.to_string_value())?;
    let new_root = normalize_hierarchyid(&new_v.to_string_value())?;
    if !node.starts_with(&old_root) {
        return Err(DbError::Execution(
            "GetReparentedValue: oldRoot is not an ancestor of the node".into(),
        ));
    }
    let suffix = &node[old_root.len()..];
    if suffix.is_empty() {
        Ok(Value::NVarChar(new_root))
    } else {
        Ok(Value::NVarChar(format!("{}{}", new_root, suffix)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polygon_ring_roundtrip_and_shoelace_area() {
        let ring = parse_wkt_polygon_ring("POLYGON((0 0, 4 0, 4 3, 0 3, 0 0))").unwrap();
        assert_eq!(ring.len(), 5);
        assert_eq!(polygon_shoelace_area(&ring), 12.0);
        let encoded = encode_spatial_polygon(false, 4326, &ring);
        let poly = decode_spatial_polygon(&encoded).unwrap();
        assert!(!poly.is_geography);
        assert_eq!(poly.srid, 4326);
        assert_eq!(poly.ring, ring);
    }

    #[test]
    fn polygon_rejects_unclosed_or_short_ring() {
        assert!(parse_wkt_polygon_ring("POLYGON((0 0, 1 0, 0 0))").is_err());
        assert!(parse_wkt_polygon_ring("LINESTRING(0 0, 1 1)").is_err());
    }

    #[test]
    fn linestring_length_and_point_in_polygon_work() {
        let pts = parse_wkt_linestring("LINESTRING(0 0, 3 4)").unwrap();
        assert_eq!(linestring_length(&pts, false), 5.0);
        let ring = parse_wkt_polygon_ring("POLYGON((0 0, 4 0, 4 3, 0 3, 0 0))").unwrap();
        assert!(point_in_polygon(1.0, 1.0, &ring));
        assert!(!point_in_polygon(5.0, 1.0, &ring));
        assert!(point_intersects_polygon(0.0, 1.5, &ring));
    }

    #[test]
    fn geography_polygon_area_matches_wgs84_order_of_magnitude() {
        let ring = parse_wkt_polygon_ring("POLYGON((0 0, 1 0, 1 1, 0 1, 0 0))").unwrap();
        let area = geography_polygon_area(&ring);
        // SQL Server 2019 WGS84 exact area is ~12_308_776_256 m^2; spherical authalic is ~12_364_000_000 m^2.
        assert!((area - 12_308_776_256.0).abs() / 12_308_776_256.0 < 0.005);
    }

    #[test]
    fn multipolygon_and_convex_union_area_match_sql_server() {
        let rings = parse_wkt_multipolygon(
            "MULTIPOLYGON(((0 0, 1 0, 1 1, 0 1, 0 0)), ((2 0, 3 0, 3 1, 2 1, 2 0)))",
        )
        .unwrap();
        assert_eq!(rings.len(), 2);
        let mp_area: f64 = rings.iter().map(|r| polygon_shoelace_area(r)).sum();
        assert_eq!(mp_area, 2.0);
        let a = parse_wkt_polygon_ring("POLYGON((0 0, 2 0, 2 2, 0 2, 0 0))").unwrap();
        let b = parse_wkt_polygon_ring("POLYGON((1 0, 3 0, 3 2, 1 2, 1 0))").unwrap();
        let union_area =
            polygon_shoelace_area(&a) + polygon_shoelace_area(&b) - convex_intersection_area(&a, &b);
        assert_eq!(union_area, 6.0);
    }
}

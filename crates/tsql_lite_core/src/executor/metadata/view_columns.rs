use crate::ast::statements::query::{ApplyType, FromNode, JoinType, SelectItem, SelectStmt};
use crate::ast::{
    BinaryOp, DmlStatement, Expr, ObjectName, Statement, TableFactor, UnaryOp, WindowFunc,
};
use crate::catalog::{Catalog, ViewDef};
use crate::executor::database_catalog::{db_schema_key, split_db_schema};
use crate::executor::type_mapping::data_type_spec_to_runtime;
use crate::types::DataType;
use std::collections::{HashMap, HashSet};

/// Resolved metadata for a single output column of a view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedViewColumn {
    pub name: String,
    pub data_type: DataType,
    pub nullable: bool,
    pub collation: Option<String>,
    pub is_rowversion: bool,
}

#[derive(Debug, Clone)]
struct ExprMeta {
    data_type: DataType,
    nullable: bool,
    collation: Option<String>,
    is_rowversion: bool,
}

impl ExprMeta {
    fn new(data_type: DataType, nullable: bool) -> Self {
        Self {
            data_type,
            nullable,
            collation: None,
            is_rowversion: false,
        }
    }

    fn unknown() -> Self {
        Self::new(DataType::SqlVariant, true)
    }
}

#[derive(Debug, Clone)]
struct SourceBinding {
    qualifier: String,
    columns: Vec<ResolvedViewColumn>,
}

/// Resolves all output columns of a catalog view, including wildcard expansion,
/// nested views, CTEs, joins/apply nullability, set operations, and expressions.
pub(crate) fn resolve_view_columns(view: &ViewDef, catalog: &dyn Catalog) -> Vec<ResolvedViewColumn> {
    let mut visited = HashSet::new();
    let key = view_visit_key(&view.schema, &view.name);
    visited.insert(key);
    let (default_db, _) = split_db_schema(&view.schema);
    let empty_ctes = HashMap::new();
    resolve_statement_columns(&view.query, catalog, default_db, &empty_ctes, &mut visited)
}

fn view_visit_key(schema: &str, name: &str) -> String {
    format!("{}.{}", schema.to_ascii_lowercase(), name.to_ascii_lowercase())
}

fn resolve_statement_columns(
    stmt: &Statement,
    catalog: &dyn Catalog,
    default_db: Option<&str>,
    outer_ctes: &HashMap<String, Vec<ResolvedViewColumn>>,
    visited: &mut HashSet<String>,
) -> Vec<ResolvedViewColumn> {
    match stmt {
        Statement::Dml(DmlStatement::Select(select)) => {
            resolve_select_columns(select, catalog, default_db, outer_ctes, visited)
        }
        Statement::WithCte(with_cte) => {
            let mut ctes = outer_ctes.clone();
            for cte in &with_cte.ctes {
                let mut cols =
                    resolve_statement_columns(&cte.query, catalog, default_db, &ctes, visited);
                if !cte.columns.is_empty() {
                    for (col, alias) in cols.iter_mut().zip(cte.columns.iter()) {
                        col.name = alias.clone();
                    }
                }
                ctes.insert(cte.name.to_ascii_lowercase(), cols);
            }
            resolve_statement_columns(&with_cte.body, catalog, default_db, &ctes, visited)
        }
        _ => Vec::new(),
    }
}

fn resolve_select_columns(
    select: &SelectStmt,
    catalog: &dyn Catalog,
    default_db: Option<&str>,
    ctes: &HashMap<String, Vec<ResolvedViewColumn>>,
    visited: &mut HashSet<String>,
) -> Vec<ResolvedViewColumn> {
    let mut bindings = Vec::new();
    if let Some(ref from_node) = select.from_clause {
        bindings.extend(resolve_from_bindings(
            from_node, catalog, default_db, ctes, visited,
        ));
    }
    for apply in &select.applies {
        let mut applied_cols =
            resolve_select_columns(&apply.subquery, catalog, default_db, ctes, visited);
        if matches!(apply.apply_type, ApplyType::Outer) {
            for col in &mut applied_cols {
                col.nullable = true;
            }
        }
        bindings.push(SourceBinding {
            qualifier: apply.alias.clone(),
            columns: applied_cols,
        });
    }

    let mut cols = Vec::new();
    for item in &select.projection {
        match &item.expr {
            Expr::Wildcard => {
                for binding in &bindings {
                    cols.extend(binding.columns.iter().cloned());
                }
            }
            Expr::QualifiedWildcard(parts) => {
                if let Some(target) = parts.last() {
                    if let Some(binding) = bindings
                        .iter()
                        .find(|b| b.qualifier.eq_ignore_ascii_case(target))
                    {
                        cols.extend(binding.columns.iter().cloned());
                    }
                }
            }
            _ => {
                let name = extract_column_name(item);
                let meta = infer_expr_meta(&item.expr, &bindings, catalog, default_db, ctes, visited);
                cols.push(ResolvedViewColumn {
                    name,
                    data_type: meta.data_type,
                    nullable: meta.nullable,
                    collation: meta.collation,
                    is_rowversion: meta.is_rowversion,
                });
            }
        }
    }

    if let Some(ref set_op) = select.set_op {
        let right_cols = resolve_select_columns(&set_op.right, catalog, default_db, ctes, visited);
        cols = merge_set_op_columns(cols, &right_cols);
    }

    cols
}

fn resolve_from_bindings(
    node: &FromNode,
    catalog: &dyn Catalog,
    default_db: Option<&str>,
    ctes: &HashMap<String, Vec<ResolvedViewColumn>>,
    visited: &mut HashSet<String>,
) -> Vec<SourceBinding> {
    match node {
        FromNode::Table(table_ref) => {
            let (default_qualifier, columns) = match &table_ref.factor {
                TableFactor::Named(obj) => {
                    let cols = resolve_named_source(obj, catalog, default_db, ctes, visited);
                    (obj.name.clone(), cols)
                }
                TableFactor::Derived(sub) => {
                    let cols = resolve_select_columns(sub, catalog, default_db, ctes, visited);
                    (String::new(), cols)
                }
                TableFactor::Values { rows, columns } => {
                    let cols = resolve_values_columns(rows, columns);
                    (String::new(), cols)
                }
            };
            let qualifier = table_ref.alias.clone().unwrap_or(default_qualifier);
            vec![SourceBinding { qualifier, columns }]
        }
        FromNode::Aliased { source, alias } => {
            let mut inner = resolve_from_bindings(source, catalog, default_db, ctes, visited);
            if inner.len() == 1 {
                inner[0].qualifier = alias.clone();
            } else {
                for binding in &mut inner {
                    if binding.qualifier.is_empty() {
                        binding.qualifier = alias.clone();
                    }
                }
            }
            inner
        }
        FromNode::Join {
            left,
            join_type,
            right,
            ..
        } => {
            let mut left_bindings =
                resolve_from_bindings(left, catalog, default_db, ctes, visited);
            let mut right_bindings =
                resolve_from_bindings(right, catalog, default_db, ctes, visited);
            match join_type {
                JoinType::Left => mark_bindings_nullable(&mut right_bindings),
                JoinType::Right => mark_bindings_nullable(&mut left_bindings),
                JoinType::Full => {
                    mark_bindings_nullable(&mut left_bindings);
                    mark_bindings_nullable(&mut right_bindings);
                }
                JoinType::Inner | JoinType::Cross => {}
            }
            left_bindings.extend(right_bindings);
            left_bindings
        }
    }
}

fn mark_bindings_nullable(bindings: &mut [SourceBinding]) {
    for binding in bindings {
        for col in &mut binding.columns {
            col.nullable = true;
        }
    }
}

fn resolve_named_source(
    obj: &ObjectName,
    catalog: &dyn Catalog,
    default_db: Option<&str>,
    ctes: &HashMap<String, Vec<ResolvedViewColumn>>,
    visited: &mut HashSet<String>,
) -> Vec<ResolvedViewColumn> {
    if obj.database.is_none() && obj.schema.is_none() {
        if let Some(cols) = ctes.get(&obj.name.to_ascii_lowercase()) {
            return cols.clone();
        }
    }

    let candidate_schemas = candidate_schema_names(default_db, obj);
    for schema in &candidate_schemas {
        if let Some(table) = catalog
            .get_tables()
            .iter()
            .find(|t| t.schema_name.eq_ignore_ascii_case(schema) && t.name.eq_ignore_ascii_case(&obj.name))
        {
            return table
                .columns
                .iter()
                .map(|c| ResolvedViewColumn {
                    name: c.name.clone(),
                    data_type: c.data_type.clone(),
                    nullable: c.nullable,
                    collation: c.collation.clone(),
                    is_rowversion: c.is_rowversion,
                })
                .collect();
        }

        if let Some(view) = catalog
            .get_views()
            .iter()
            .find(|v| v.schema.eq_ignore_ascii_case(schema) && v.name.eq_ignore_ascii_case(&obj.name))
        {
            let key = view_visit_key(&view.schema, &view.name);
            if !visited.insert(key.clone()) {
                return Vec::new();
            }
            let (nested_db, _) = split_db_schema(&view.schema);
            let empty_ctes = HashMap::new();
            let cols =
                resolve_statement_columns(&view.query, catalog, nested_db, &empty_ctes, visited);
            visited.remove(&key);
            return cols;
        }
    }

    Vec::new()
}

fn candidate_schema_names(default_db: Option<&str>, obj: &ObjectName) -> Vec<String> {
    let raw_schema = obj.schema_or_dbo();
    let mut schemas = Vec::with_capacity(2);
    if let Some(ref db) = obj.database {
        schemas.push(db_schema_key(db, raw_schema));
    } else if let Some(db) = default_db {
        schemas.push(db_schema_key(db, raw_schema));
    }
    if !schemas.iter().any(|s| s.eq_ignore_ascii_case(raw_schema)) {
        schemas.push(raw_schema.to_string());
    }
    schemas
}

fn resolve_values_columns(rows: &[Vec<Expr>], column_names: &[String]) -> Vec<ResolvedViewColumn> {
    let Some(first_row) = rows.first() else {
        return Vec::new();
    };
    first_row
        .iter()
        .enumerate()
        .map(|(idx, expr)| {
            let name = column_names
                .get(idx)
                .cloned()
                .unwrap_or_else(|| format!("column{}", idx + 1));
            let mut dt = infer_literal_type(expr).unwrap_or(DataType::SqlVariant);
            let mut nullable = matches!(expr, Expr::Null);
            for row in &rows[1..] {
                if let Some(other_expr) = row.get(idx) {
                    if matches!(other_expr, Expr::Null) {
                        nullable = true;
                    } else if let Some(other_dt) = infer_literal_type(other_expr) {
                        dt = unify_data_types(&dt, &other_dt);
                    }
                }
            }
            ResolvedViewColumn {
                name,
                data_type: dt,
                nullable,
                collation: None,
                is_rowversion: false,
            }
        })
        .collect()
}

fn infer_literal_type(expr: &Expr) -> Option<DataType> {
    match expr {
        Expr::Integer(v) => Some(if *v >= i32::MIN as i64 && *v <= i32::MAX as i64 {
            DataType::Int
        } else {
            DataType::BigInt
        }),
        Expr::FloatLiteral(_) => Some(DataType::Float),
        Expr::BinaryLiteral(bytes) => Some(DataType::VarBinary {
            max_len: bytes.len().max(1) as u16,
        }),
        Expr::String(s) => Some(DataType::VarChar {
            max_len: s.len().max(1) as u16,
        }),
        Expr::UnicodeString(s) => Some(DataType::NVarChar {
            max_len: s.encode_utf16().count().max(1) as u16,
        }),
        Expr::Cast { target, .. }
        | Expr::TryCast { target, .. }
        | Expr::Convert { target, .. }
        | Expr::TryConvert { target, .. } => Some(data_type_spec_to_runtime(target)),
        _ => None,
    }
}

fn merge_set_op_columns(
    mut left: Vec<ResolvedViewColumn>,
    right: &[ResolvedViewColumn],
) -> Vec<ResolvedViewColumn> {
    for (lcol, rcol) in left.iter_mut().zip(right.iter()) {
        lcol.data_type = unify_data_types(&lcol.data_type, &rcol.data_type);
        lcol.nullable = lcol.nullable || rcol.nullable;
        if lcol.collation.is_none() {
            lcol.collation = rcol.collation.clone();
        }
        lcol.is_rowversion = false;
    }
    left
}

fn infer_expr_meta(
    expr: &Expr,
    bindings: &[SourceBinding],
    catalog: &dyn Catalog,
    default_db: Option<&str>,
    ctes: &HashMap<String, Vec<ResolvedViewColumn>>,
    visited: &mut HashSet<String>,
) -> ExprMeta {
    match expr {
        Expr::Identifier(name) => lookup_unqualified_column(name, bindings)
            .map(col_to_meta)
            .unwrap_or_else(ExprMeta::unknown),
        Expr::QualifiedIdentifier(parts) => lookup_qualified_column(parts, bindings)
            .map(col_to_meta)
            .unwrap_or_else(ExprMeta::unknown),
        Expr::Integer(v) => {
            let dt = if *v >= i32::MIN as i64 && *v <= i32::MAX as i64 {
                DataType::Int
            } else {
                DataType::BigInt
            };
            ExprMeta::new(dt, false)
        }
        Expr::FloatLiteral(_) => ExprMeta::new(DataType::Float, false),
        Expr::BinaryLiteral(bytes) => ExprMeta::new(
            DataType::VarBinary {
                max_len: bytes.len().max(1) as u16,
            },
            false,
        ),
        Expr::String(s) => ExprMeta::new(
            DataType::VarChar {
                max_len: s.len().max(1) as u16,
            },
            false,
        ),
        Expr::UnicodeString(s) => ExprMeta::new(
            DataType::NVarChar {
                max_len: s.encode_utf16().count().max(1) as u16,
            },
            false,
        ),
        Expr::Null => ExprMeta::new(DataType::Int, true),
        Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::InList { .. }
        | Expr::Between { .. }
        | Expr::Like { .. }
        | Expr::Exists { .. }
        | Expr::InSubquery { .. } => ExprMeta::new(DataType::Bit, false),
        Expr::Cast { target, .. } | Expr::Convert { target, .. } => {
            // Matches SQL Server 2019 sys.columns metadata where CAST/CONVERT on a
            // column is reported nullable.
            ExprMeta::new(data_type_spec_to_runtime(target), true)
        }
        Expr::TryCast { target, .. } | Expr::TryConvert { target, .. } => {
            ExprMeta::new(data_type_spec_to_runtime(target), true)
        }
        Expr::Unary { op, expr: inner } => match op {
            UnaryOp::Not => ExprMeta::new(DataType::Bit, false),
            UnaryOp::Negate | UnaryOp::BitwiseNot => {
                let mut m = infer_expr_meta(inner, bindings, catalog, default_db, ctes, visited);
                m.is_rowversion = false;
                m
            }
        },
        Expr::Binary { left, op, right } => {
            let lm = infer_expr_meta(left, bindings, catalog, default_db, ctes, visited);
            let rm = infer_expr_meta(right, bindings, catalog, default_db, ctes, visited);
            match op {
                BinaryOp::Eq
                | BinaryOp::NotEq
                | BinaryOp::Gt
                | BinaryOp::Lt
                | BinaryOp::Gte
                | BinaryOp::Lte
                | BinaryOp::And
                | BinaryOp::Or => ExprMeta::new(DataType::Bit, lm.nullable || rm.nullable),
                BinaryOp::Add => {
                    let dt = if is_text_type(&lm.data_type) || is_text_type(&rm.data_type) {
                        unify_text_concat(&lm.data_type, &rm.data_type)
                    } else {
                        unify_data_types(&lm.data_type, &rm.data_type)
                    };
                    // Matches SQL Server 2019: arithmetic/concat expressions are nullable.
                    ExprMeta::new(dt, true)
                }
                BinaryOp::Subtract
                | BinaryOp::Multiply
                | BinaryOp::Divide
                | BinaryOp::Modulo
                | BinaryOp::BitwiseAnd
                | BinaryOp::BitwiseOr
                | BinaryOp::BitwiseXor => {
                    let dt = unify_data_types(&lm.data_type, &rm.data_type);
                    ExprMeta::new(dt, true)
                }
            }
        }
        Expr::Case {
            when_clauses,
            else_result,
            ..
        } => {
            let mut result_dt: Option<DataType> = None;
            let mut any_nullable = else_result.is_none();
            let mut collation = None;
            for wc in when_clauses {
                if matches!(wc.result, Expr::Null) {
                    any_nullable = true;
                    continue;
                }
                let m = infer_expr_meta(&wc.result, bindings, catalog, default_db, ctes, visited);
                if m.nullable {
                    any_nullable = true;
                }
                if collation.is_none() {
                    collation = m.collation;
                }
                result_dt = Some(match result_dt {
                    Some(cur) => unify_data_types(&cur, &m.data_type),
                    None => m.data_type,
                });
            }
            if let Some(ref else_expr) = else_result {
                if matches!(else_expr.as_ref(), Expr::Null) {
                    any_nullable = true;
                } else {
                    let m = infer_expr_meta(else_expr, bindings, catalog, default_db, ctes, visited);
                    if m.nullable {
                        any_nullable = true;
                    }
                    if collation.is_none() {
                        collation = m.collation;
                    }
                    result_dt = Some(match result_dt {
                        Some(cur) => unify_data_types(&cur, &m.data_type),
                        None => m.data_type,
                    });
                }
            }
            ExprMeta {
                data_type: result_dt.unwrap_or(DataType::Int),
                nullable: any_nullable,
                collation,
                is_rowversion: false,
            }
        }
        Expr::FunctionCall { name, args, .. } => {
            infer_function_meta(name, args, bindings, catalog, default_db, ctes, visited)
        }
        Expr::WindowFunction(wf) => match wf.func {
            WindowFunc::RowNumber | WindowFunc::Rank | WindowFunc::DenseRank | WindowFunc::NTile => {
                ExprMeta::new(DataType::BigInt, false)
            }
            WindowFunc::PercentileRank
            | WindowFunc::CumeDist
            | WindowFunc::PercentileCont
            | WindowFunc::PercentileDisc => ExprMeta::new(DataType::Float, true),
            WindowFunc::Lag | WindowFunc::Lead | WindowFunc::FirstValue | WindowFunc::LastValue => {
                if let Some(first) = wf.args.first() {
                    let mut m = infer_expr_meta(first, bindings, catalog, default_db, ctes, visited);
                    m.nullable = true;
                    m.is_rowversion = false;
                    m
                } else {
                    ExprMeta::unknown()
                }
            }
            WindowFunc::Aggregate(ref agg_name) => {
                infer_function_meta(agg_name, &wf.args, bindings, catalog, default_db, ctes, visited)
            }
        },
        Expr::Subquery(sub) => {
            if sub.for_xml().is_some_and(|fx| fx.type_directive) {
                ExprMeta::new(DataType::Xml, true)
            } else {
                let cols = resolve_select_columns(sub, catalog, default_db, ctes, visited);
                if let Some(first) = cols.into_iter().next() {
                    ExprMeta {
                        data_type: first.data_type,
                        nullable: true,
                        collation: first.collation,
                        is_rowversion: false,
                    }
                } else {
                    ExprMeta::unknown()
                }
            }
        }
        Expr::NextValueFor { .. } => ExprMeta::new(DataType::BigInt, false),
        Expr::Wildcard | Expr::QualifiedWildcard(_) => ExprMeta::unknown(),
    }
}

fn infer_function_meta(
    name: &str,
    args: &[Expr],
    bindings: &[SourceBinding],
    catalog: &dyn Catalog,
    default_db: Option<&str>,
    ctes: &HashMap<String, Vec<ResolvedViewColumn>>,
    visited: &mut HashSet<String>,
) -> ExprMeta {
    let lower = name.to_ascii_lowercase();
    let mut infer_arg = |i: usize| {
        args.get(i)
            .map(|a| infer_expr_meta(a, bindings, catalog, default_db, ctes, visited))
    };

    match lower.as_str() {
        "isnull" => {
            let a0 = infer_arg(0);
            let a1 = infer_arg(1);
            let first_is_null_lit = matches!(args.first(), Some(Expr::Null));
            match (a0, a1) {
                (Some(m0), Some(m1)) => {
                    let dt = if first_is_null_lit {
                        m1.data_type
                    } else {
                        m0.data_type
                    };
                    let nullable = (first_is_null_lit || m0.nullable) && m1.nullable;
                    ExprMeta {
                        data_type: dt,
                        nullable,
                        collation: m0.collation.or(m1.collation),
                        is_rowversion: false,
                    }
                }
                (Some(m0), None) => m0,
                _ => ExprMeta::unknown(),
            }
        }
        "coalesce" => {
            let mut dt: Option<DataType> = None;
            let mut collation = None;
            for arg in args {
                if matches!(arg, Expr::Null) {
                    continue;
                }
                let m = infer_expr_meta(arg, bindings, catalog, default_db, ctes, visited);
                if collation.is_none() {
                    collation = m.collation;
                }
                dt = Some(match dt {
                    Some(cur) => unify_data_types(&cur, &m.data_type),
                    None => m.data_type,
                });
            }
            // Matches SQL Server 2019: COALESCE(Email, Name) reports is_nullable = 1.
            ExprMeta {
                data_type: dt.unwrap_or(DataType::SqlVariant),
                nullable: true,
                collation,
                is_rowversion: false,
            }
        }
        "iif" => {
            let t = infer_arg(1);
            let f = infer_arg(2);
            match (t, f) {
                (Some(t), Some(f)) => ExprMeta {
                    data_type: unify_data_types(&t.data_type, &f.data_type),
                    nullable: t.nullable || f.nullable,
                    collation: t.collation.or(f.collation),
                    is_rowversion: false,
                },
                _ => ExprMeta::unknown(),
            }
        }
        "count" | "count_distinct" | "approx_count_distinct" => ExprMeta::new(DataType::Int, true),
        "count_big" | "count_big_distinct" => ExprMeta::new(DataType::BigInt, true),
        "sum" | "sum_distinct" => {
            let dt = match infer_arg(0).map(|m| m.data_type) {
                Some(DataType::Bit | DataType::TinyInt | DataType::SmallInt | DataType::Int) => {
                    DataType::Int
                }
                Some(DataType::BigInt) => DataType::BigInt,
                Some(DataType::Float) => DataType::Float,
                Some(DataType::Decimal { precision, scale }) => DataType::Decimal {
                    precision: precision.max(38),
                    scale,
                },
                Some(DataType::Money) => DataType::Money,
                Some(DataType::SmallMoney) => DataType::Money,
                Some(other) => other,
                None => DataType::Int,
            };
            ExprMeta::new(dt, true)
        }
        "avg" | "avg_distinct" => {
            let dt = match infer_arg(0).map(|m| m.data_type) {
                Some(DataType::BigInt) => DataType::BigInt,
                Some(DataType::Float) => DataType::Float,
                Some(DataType::Decimal { scale, .. }) => DataType::Decimal {
                    precision: 38,
                    scale: scale.max(6),
                },
                Some(DataType::Money | DataType::SmallMoney) => DataType::Money,
                _ => DataType::Int,
            };
            ExprMeta::new(dt, true)
        }
        "min" | "max" => infer_arg(0)
            .map(|mut m| {
                m.nullable = true;
                m.is_rowversion = false;
                m
            })
            .unwrap_or_else(ExprMeta::unknown),
        "stdev" | "stdevp" | "var" | "varp" => ExprMeta::new(DataType::Float, true),
        "upper" | "lower" | "ltrim" | "rtrim" | "trim" | "left" | "right" | "replace"
        | "reverse" | "substring" | "stuff" => infer_arg(0)
            .map(|mut m| {
                m.nullable = true;
                m.is_rowversion = false;
                m
            })
            .unwrap_or_else(|| ExprMeta::new(DataType::VarChar { max_len: 4000 }, true)),
        "concat" | "concat_ws" => {
            let has_unicode = args.iter().any(|a| {
                let m = infer_expr_meta(a, bindings, catalog, default_db, ctes, visited);
                matches!(m.data_type, DataType::NChar { .. } | DataType::NVarChar { .. })
            });
            let dt = if has_unicode {
                DataType::NVarChar { max_len: 4000 }
            } else {
                DataType::VarChar { max_len: 4000 }
            };
            ExprMeta::new(dt, false)
        }
        "len" | "charindex" | "patindex" | "ascii" | "unicode" | "difference" | "datalength"
        | "year" | "month" | "day" | "datepart" | "datediff" | "isdate" | "isnumeric"
        | "isjson" | "object_id" | "schema_id" | "db_id" | "type_id" => {
            ExprMeta::new(DataType::Int, true)
        }
        "datediff_big" | "rowcount_big" => ExprMeta::new(DataType::BigInt, true),
        "getdate" | "getutcdate" | "current_timestamp" => ExprMeta::new(DataType::DateTime, false),
        "sysdatetime" | "sysutcdatetime" => ExprMeta::new(DataType::DateTime2, false),
        "sysdatetimeoffset" => ExprMeta::new(DataType::DateTimeOffset, false),
        "eomonth" => ExprMeta::new(DataType::Date, true),
        "dateadd" | "datetrunc" => {
            let a2 = infer_arg(2);
            a2.or_else(|| infer_arg(1))
                .map(|mut m| {
                    m.nullable = true;
                    m.is_rowversion = false;
                    m
                })
                .unwrap_or_else(|| ExprMeta::new(DataType::DateTime, true))
        }
        "newid" | "newsequentialid" => ExprMeta::new(DataType::UniqueIdentifier, false),
        "string_agg" => infer_arg(0)
            .map(|m| {
                let dt = match m.data_type {
                    DataType::NChar { .. } | DataType::NVarChar { .. } => {
                        DataType::NVarChar { max_len: 4000 }
                    }
                    _ => DataType::VarChar { max_len: 8000 },
                };
                ExprMeta::new(dt, true)
            })
            .unwrap_or_else(|| ExprMeta::new(DataType::NVarChar { max_len: 4000 }, true)),
        _ => ExprMeta::unknown(),
    }
}

fn col_to_meta(col: &ResolvedViewColumn) -> ExprMeta {
    ExprMeta {
        data_type: col.data_type.clone(),
        nullable: col.nullable,
        collation: col.collation.clone(),
        is_rowversion: col.is_rowversion,
    }
}

fn lookup_unqualified_column<'a>(
    name: &str,
    bindings: &'a [SourceBinding],
) -> Option<&'a ResolvedViewColumn> {
    for binding in bindings {
        if let Some(col) = binding
            .columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
        {
            return Some(col);
        }
    }
    None
}

fn lookup_qualified_column<'a>(
    parts: &[String],
    bindings: &'a [SourceBinding],
) -> Option<&'a ResolvedViewColumn> {
    if parts.len() >= 2 {
        let qualifier = &parts[parts.len() - 2];
        let col_name = &parts[parts.len() - 1];
        if let Some(binding) = bindings
            .iter()
            .find(|b| b.qualifier.eq_ignore_ascii_case(qualifier))
        {
            if let Some(col) = binding
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(col_name))
            {
                return Some(col);
            }
        }
    }
    parts
        .last()
        .and_then(|name| lookup_unqualified_column(name, bindings))
}

fn is_text_type(dt: &DataType) -> bool {
    matches!(
        dt,
        DataType::Char { .. }
            | DataType::VarChar { .. }
            | DataType::NChar { .. }
            | DataType::NVarChar { .. }
    )
}

fn text_len(dt: &DataType) -> u16 {
    match dt {
        DataType::Char { len } | DataType::NChar { len } => *len,
        DataType::VarChar { max_len } | DataType::NVarChar { max_len } => *max_len,
        _ => 0,
    }
}

fn unify_text_concat(a: &DataType, b: &DataType) -> DataType {
    let unicode = matches!(
        a,
        DataType::NChar { .. } | DataType::NVarChar { .. }
    ) || matches!(
        b,
        DataType::NChar { .. } | DataType::NVarChar { .. }
    );
    let max_cap = if unicode { 4000u16 } else { 8000u16 };
    let la = text_len(a);
    let lb = text_len(b);
    let sum = la.saturating_add(lb).max(1).min(max_cap);
    if unicode {
        DataType::NVarChar { max_len: sum }
    } else {
        DataType::VarChar { max_len: sum }
    }
}

/// Computes the SQL Server common result type when combining two expressions
/// (`UNION`, `CASE`, `COALESCE`, `IIF`, binary arithmetic).
pub(crate) fn unify_data_types(a: &DataType, b: &DataType) -> DataType {
    if a == b {
        return a.clone();
    }
    match (a, b) {
        (DataType::SqlVariant, other) | (other, DataType::SqlVariant) => other.clone(),
        (DataType::Xml, _) | (_, DataType::Xml) => DataType::Xml,
        (DataType::NVarChar { max_len: l }, DataType::NVarChar { max_len: r }) => {
            DataType::NVarChar {
                max_len: (*l).max(*r),
            }
        }
        (DataType::NVarChar { max_len: l }, DataType::NChar { len: r })
        | (DataType::NChar { len: r }, DataType::NVarChar { max_len: l }) => DataType::NVarChar {
            max_len: (*l).max(*r),
        },
        (DataType::NVarChar { max_len: l }, DataType::VarChar { max_len: r })
        | (DataType::VarChar { max_len: r }, DataType::NVarChar { max_len: l })
        | (DataType::NVarChar { max_len: l }, DataType::Char { len: r })
        | (DataType::Char { len: r }, DataType::NVarChar { max_len: l }) => DataType::NVarChar {
            max_len: (*l).max(*r).min(4000),
        },
        (DataType::NChar { len: l }, DataType::NChar { len: r })
        | (DataType::NChar { len: l }, DataType::Char { len: r })
        | (DataType::Char { len: r }, DataType::NChar { len: l }) => DataType::NChar {
            len: (*l).max(*r).min(4000),
        },
        (DataType::NChar { len: l }, DataType::VarChar { max_len: r })
        | (DataType::VarChar { max_len: r }, DataType::NChar { len: l }) => DataType::NVarChar {
            max_len: (*l).max(*r).min(4000),
        },
        (DataType::VarChar { max_len: l }, DataType::VarChar { max_len: r }) => {
            DataType::VarChar {
                max_len: (*l).max(*r),
            }
        }
        (DataType::VarChar { max_len: l }, DataType::Char { len: r })
        | (DataType::Char { len: r }, DataType::VarChar { max_len: l }) => DataType::VarChar {
            max_len: (*l).max(*r),
        },
        (DataType::Char { len: l }, DataType::Char { len: r }) => DataType::Char {
            len: (*l).max(*r),
        },
        (
            DataType::Decimal {
                precision: p1,
                scale: s1,
            },
            DataType::Decimal {
                precision: p2,
                scale: s2,
            },
        ) => {
            let scale = (*s1).max(*s2);
            let int_digits = p1.saturating_sub(*s1).max(p2.saturating_sub(*s2));
            DataType::Decimal {
                precision: int_digits.saturating_add(scale).clamp(1, 38),
                scale,
            }
        }
        (DataType::VarBinary { max_len: l }, DataType::VarBinary { max_len: r }) => {
            DataType::VarBinary {
                max_len: (*l).max(*r),
            }
        }
        (DataType::VarBinary { max_len: l }, DataType::Binary { len: r })
        | (DataType::Binary { len: r }, DataType::VarBinary { max_len: l }) => {
            DataType::VarBinary {
                max_len: (*l).max(*r),
            }
        }
        (DataType::Binary { len: l }, DataType::Binary { len: r }) => DataType::Binary {
            len: (*l).max(*r),
        },
        _ => {
            if a.precedence() >= b.precedence() {
                a.clone()
            } else {
                b.clone()
            }
        }
    }
}

/// Extracts a view column's output name from a `SelectItem`.
pub(crate) fn extract_column_name(item: &SelectItem) -> String {
    if let Some(ref alias) = item.alias {
        return alias.clone();
    }
    match &item.expr {
        Expr::Identifier(name) => name.clone(),
        Expr::QualifiedIdentifier(parts) => parts.last().cloned().unwrap_or_default(),
        Expr::FunctionCall { name, .. } => name.clone(),
        Expr::Unary { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::TryConvert { expr, .. } => extract_name_from_expr(expr),
        _ => String::new(),
    }
}

fn extract_name_from_expr(expr: &Expr) -> String {
    match expr {
        Expr::Identifier(name) => name.clone(),
        Expr::QualifiedIdentifier(parts) => parts.last().cloned().unwrap_or_default(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unify_data_types_handles_text_numeric_and_decimal() {
        assert_eq!(
            unify_data_types(
                &DataType::VarChar { max_len: 100 },
                &DataType::NVarChar { max_len: 50 },
            ),
            DataType::NVarChar { max_len: 100 }
        );
        assert_eq!(
            unify_data_types(
                &DataType::NVarChar { max_len: 50 },
                &DataType::VarChar { max_len: 20 },
            ),
            DataType::NVarChar { max_len: 50 }
        );
        assert_eq!(
            unify_data_types(&DataType::Int, &DataType::BigInt),
            DataType::BigInt
        );
        assert_eq!(
            unify_data_types(&DataType::Int, &DataType::Float),
            DataType::Float
        );
        assert_eq!(
            unify_data_types(
                &DataType::Decimal {
                    precision: 10,
                    scale: 2,
                },
                &DataType::Decimal {
                    precision: 8,
                    scale: 4,
                },
            ),
            DataType::Decimal {
                precision: 12,
                scale: 4,
            }
        );
    }

    #[test]
    fn unify_text_concat_widens_to_unicode_when_needed() {
        assert_eq!(
            unify_text_concat(
                &DataType::VarChar { max_len: 20 },
                &DataType::VarChar { max_len: 30 },
            ),
            DataType::VarChar { max_len: 50 }
        );
        assert_eq!(
            unify_text_concat(
                &DataType::VarChar { max_len: 20 },
                &DataType::NVarChar { max_len: 30 },
            ),
            DataType::NVarChar { max_len: 50 }
        );
    }

    #[test]
    fn extract_column_name_respects_alias_and_unwraps_casts() {
        let aliased = SelectItem {
            expr: Expr::Integer(1),
            alias: Some("One".to_string()),
        };
        assert_eq!(extract_column_name(&aliased), "One");

        let qual = SelectItem {
            expr: Expr::QualifiedIdentifier(vec!["dbo".into(), "t".into(), "Name".into()]),
            alias: None,
        };
        assert_eq!(extract_column_name(&qual), "Name");

        let expr = SelectItem {
            expr: Expr::Binary {
                left: Box::new(Expr::Identifier("a".into())),
                op: BinaryOp::Add,
                right: Box::new(Expr::Integer(1)),
            },
            alias: None,
        };
        assert_eq!(extract_column_name(&expr), "");
    }
}

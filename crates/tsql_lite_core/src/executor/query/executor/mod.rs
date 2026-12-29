mod select;

use std::borrow::Cow;

use crate::error::DbError;
use crate::executor::result::QueryResult;

use super::plan::RelationalQuery;
use super::source;
use super::QueryExecutor;
use crate::executor::context::ExecutionContext;
use crate::executor::model::JoinedRow;

pub(super) fn with_virtual_table_cache<T>(
    ctx: &mut ExecutionContext,
    f: impl FnOnce(&mut ExecutionContext) -> T,
) -> T {
    let owns_cache = ctx.session.extras.virtual_table_cache.is_none();
    if owns_cache {
        ctx.session.extras.virtual_table_cache = Some(std::collections::HashMap::new());
    }
    let owns_subquery_cache = ctx.session.extras.query_subquery_cache.is_none();
    if owns_subquery_cache {
        ctx.session.extras.query_subquery_cache =
            Some(crate::executor::session::SessionSubqueryCache::default());
    }
    let res = f(ctx);
    if owns_cache {
        ctx.session.extras.virtual_table_cache = None;
    }
    if owns_subquery_cache {
        ctx.session.extras.query_subquery_cache = None;
    }
    res
}

impl<'a> QueryExecutor<'a> {
    pub fn execute_select(
        &self,
        mut query: RelationalQuery<'_>,
        ctx: &mut ExecutionContext,
    ) -> Result<QueryResult, DbError> {
        let set_op = query.set_op.take();
        let has_into = query.into_table.is_some();
        let mut for_xml = query.for_xml.take();
        let mut for_json = query.for_json.take();

        let mut result = select::execute_select_internal(self, &query, ctx)?;

        // In SQL Server, a trailing ORDER BY / OFFSET / FETCH at the end of a UNION /
        // INTERSECT / EXCEPT chain applies to the entire combined set-op result (using the
        // first branch's column names/aliases), not solely to the final branch.
        if let Some(ref head_op) = set_op {
            let mut trailing_order_by: &[crate::ast::OrderByExpr] = &[];
            let mut trailing_offset: Option<&crate::ast::Expr> = None;
            let mut trailing_fetch: Option<&crate::ast::Expr> = None;

            // SQL Server set-op precedence: INTERSECT binds tighter than UNION / UNION ALL / EXCEPT.
            let mut pending_terms: Vec<(crate::ast::SetOpKind, QueryResult)> = Vec::new();
            let mut cur_term = result;
            let mut cur_op: Option<&crate::ast::SetOpClause> = Some(head_op.as_ref());
            while let Some(op) = cur_op {
                let is_tail = op.right.set_op.is_none();
                let mut right_query = RelationalQuery::from_ref(&op.right);
                right_query.set_op = None;
                if is_tail {
                    if let Some(tail_fx) = right_query.for_xml.take() {
                        if for_xml.is_none() {
                            for_xml = Some(tail_fx);
                        }
                    }
                    if let Some(tail_fj) = right_query.for_json.take() {
                        if for_json.is_none() {
                            for_json = Some(tail_fj);
                        }
                    }
                }
                if is_tail
                    && right_query.pagination.top.is_none()
                    && (!right_query.sort.order_by.is_empty()
                        || right_query.pagination.offset.is_some()
                        || right_query.pagination.fetch.is_some())
                {
                    trailing_order_by = &op.right.order_by;
                    trailing_offset = op.right.offset.as_ref();
                    trailing_fetch = op.right.fetch.as_ref();
                    right_query.sort.order_by = Cow::Borrowed(&[]);
                    right_query.pagination.offset = None;
                    right_query.pagination.fetch = None;
                }
                let right = select::execute_select_internal(self, &right_query, ctx)?;
                if op.kind == crate::ast::SetOpKind::Intersect {
                    cur_term = crate::executor::engine::execute_set_op(cur_term, right, op.kind)?;
                } else {
                    pending_terms.push((op.kind, cur_term));
                    cur_term = right;
                }
                cur_op = op.right.set_op.as_deref();
            }
            let mut iter = pending_terms.into_iter();
            if let Some((first_op, mut acc)) = iter.next() {
                let mut prev_op = first_op;
                for (next_op, term) in iter {
                    acc = crate::executor::engine::execute_set_op(acc, term, prev_op)?;
                    prev_op = next_op;
                }
                result = crate::executor::engine::execute_set_op(acc, cur_term, prev_op)?;
            } else {
                result = cur_term;
            }

            if !trailing_order_by.is_empty()
                || trailing_offset.is_some()
                || trailing_fetch.is_some()
            {
                if let Some(from_node) = query.from_clause.as_deref() {
                    if let Some(left_shape) =
                        super::from_tree::resolve_from_shape(self, from_node, ctx)
                    {
                        for o in trailing_order_by {
                            super::binding_check::validate_expr_binding(
                                &o.expr,
                                &left_shape,
                                ctx,
                                Some(query.projection.items.as_ref()),
                            )?;
                        }
                    }
                }
                result = self.apply_set_op_post_order_and_pagination_ref(
                    result,
                    query.projection.items.as_ref(),
                    trailing_order_by,
                    trailing_offset,
                    trailing_fetch,
                    ctx,
                )?;
            }
        }

        if ctx.options.rowcount > 0 && result.rows.len() > ctx.options.rowcount as usize {
            result.rows.truncate(ctx.options.rowcount as usize);
        }

        if let Some(fx) = for_xml {
            result = format_for_xml_result(
                &result,
                &query.projection.items,
                query.from_clause.as_deref(),
                &fx,
            );
        } else if let Some(fj) = for_json {
            result = format_for_json_result(&result, &query.projection.items, &fj);
        }

        if has_into {
            return Err(DbError::Execution(
                "SELECT INTO is handled by ScriptExecutor".into(),
            ));
        }

        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_set_op_post_order_and_pagination_with_left(
        &self,
        result: QueryResult,
        left_proj: &[crate::ast::SelectItem],
        left_from: Option<&crate::ast::FromNode>,
        order_by: Vec<crate::ast::OrderByExpr>,
        offset: Option<crate::ast::Expr>,
        fetch: Option<crate::ast::Expr>,
        ctx: &mut ExecutionContext,
    ) -> Result<QueryResult, DbError> {
        if let Some(from_node) = left_from {
            if let Some(left_shape) = super::from_tree::resolve_from_shape(self, from_node, ctx) {
                for o in &order_by {
                    super::binding_check::validate_expr_binding(
                        &o.expr,
                        &left_shape,
                        ctx,
                        Some(left_proj),
                    )?;
                }
            }
        }
        for o in &order_by {
            let col_name = match &o.expr {
                crate::ast::Expr::Identifier(name) => Some(name.as_str()),
                crate::ast::Expr::QualifiedIdentifier(parts) => parts.last().map(|s| s.as_str()),
                _ => None,
            };
            if let Some(name) = col_name {
                let in_output = result
                    .columns
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(name));
                let in_left_proj = left_proj.iter().any(|item| match &item.expr {
                    crate::ast::Expr::Identifier(id) => id.eq_ignore_ascii_case(name),
                    crate::ast::Expr::QualifiedIdentifier(parts) => {
                        parts.last().is_some_and(|p| p.eq_ignore_ascii_case(name))
                    }
                    _ => false,
                });
                if !in_output && !in_left_proj {
                    return Err(DbError::Custom {
                        class: 15,
                        number: 104,
                        message: "ORDER BY items must appear in the select list if the statement contains a UNION, INTERSECT or EXCEPT operator.".into(),
                    });
                }
            }
        }
        self.apply_set_op_post_order_and_pagination_ref(
            result,
            left_proj,
            &order_by,
            offset.as_ref(),
            fetch.as_ref(),
            ctx,
        )
    }

    fn apply_set_op_post_order_and_pagination_ref(
        &self,
        mut result: QueryResult,
        left_proj: &[crate::ast::SelectItem],
        order_by: &[crate::ast::OrderByExpr],
        offset: Option<&crate::ast::Expr>,
        fetch: Option<&crate::ast::Expr>,
        ctx: &mut ExecutionContext,
    ) -> Result<QueryResult, DbError> {
        let post_query = RelationalQuery {
            from_clause: None,
            applies: Cow::Borrowed(&[]),
            projection: super::plan::ProjectionPlan {
                items: Cow::Borrowed(left_proj),
                distinct: false,
            },
            filter: super::plan::FilterPlan {
                selection: None,
                group_by: Cow::Borrowed(&[]),
                grouping_sets: Cow::Borrowed(&[]),
                having: None,
            },
            sort: super::plan::SortPlan {
                order_by: Cow::Borrowed(order_by),
            },
            pagination: super::plan::PaginationPlan {
                top: None,
                offset: offset.map(Cow::Borrowed),
                fetch: fetch.map(Cow::Borrowed),
            },
            into_table: None,
            set_op: None,
            for_xml: None,
            for_json: None,
        };
        if !post_query.sort.order_by.is_empty() {
            result.rows = super::pipeline::order::apply_result_ordering(
                self,
                &post_query,
                &result.columns,
                result.rows,
                ctx,
            )?;
        }
        if post_query.pagination.offset.is_some() || post_query.pagination.fetch.is_some() {
            result.rows = super::pipeline::pagination::apply_pagination(
                self,
                &post_query,
                &result.columns,
                result.rows,
                None,
                ctx,
            )?;
        }
        Ok(result)
    }

    pub fn execute_to_joined_rows(
        &self,
        query: RelationalQuery<'_>,
        ctx: &mut ExecutionContext,
    ) -> Result<Vec<JoinedRow>, DbError> {
        self.execute_to_joined_rows_with_shape(query, ctx)
            .map(|(rows, _)| rows)
    }

    pub fn execute_to_joined_rows_with_shape(
        &self,
        query: RelationalQuery<'_>,
        ctx: &mut ExecutionContext,
    ) -> Result<(Vec<JoinedRow>, JoinedRow), DbError> {
        let top_spec = if query.sort.order_by.is_empty() {
            query.pagination.top.as_deref().cloned()
        } else {
            None
        };
        with_virtual_table_cache(ctx, |ctx| {
            let mut source_eval = source::execute_source(self, &query, ctx)?;
            let shape = source_eval.shape.clone();
            let mut rows = source_eval.materialize(ctx, self.catalog, self.storage, self.clock)?;
            if let Some(ref top) = top_spec {
                let top_val = crate::executor::evaluator::eval_expr(
                    &top.value,
                    &[],
                    ctx,
                    self.catalog,
                    self.storage,
                    self.clock,
                )?;
                let raw_n = top_val.to_integer_i64().unwrap_or(0).max(0) as usize;
                let limit = if top.percent {
                    ((rows.len() as f64) * (raw_n as f64) / 100.0).ceil() as usize
                } else {
                    raw_n
                };
                if limit < rows.len() {
                    rows.truncate(limit);
                }
            }
            Ok((rows, shape))
        })
    }

    /// Executes a simple non-grouped, non-distinct SELECT and also captures
    /// the underlying base-table row indices for each output row so that
    /// updatable CTEs (`WITH cte AS (...) UPDATE/DELETE cte`) can map rows
    /// back to storage.
    pub fn execute_select_with_base_targets(
        &self,
        query: RelationalQuery<'_>,
        ctx: &mut ExecutionContext,
    ) -> Result<(QueryResult, Vec<crate::executor::cte::CteBaseTarget>), DbError> {
        let can_track = query.set_op.is_none()
            && query.into_table.is_none()
            && query.for_xml.is_none()
            && query.for_json.is_none()
            && query.filter.group_by.is_empty()
            && !query.projection.distinct
            && query.sort.order_by.is_empty()
            && query.pagination.top.is_none()
            && query.pagination.offset.is_none()
            && query.pagination.fetch.is_none();

        if !can_track {
            let res = self.execute_select(query, ctx)?;
            return Ok((res, Vec::new()));
        }

        with_virtual_table_cache(ctx, |ctx| {
            super::from_tree::enforce_query_governor_cost_limit(&query, ctx)?;
            let mut source_eval = source::execute_source(self, &query, ctx)?;
            let source_shape = source_eval.shape.clone();
            let source_rows =
                source_eval.materialize(ctx, self.catalog, self.storage, self.clock)?;

            // Collect base-table storage indices aligned 1:1 with source_rows before projection.
            let mut base_targets: Vec<crate::executor::cte::CteBaseTarget> = Vec::new();
            for (pos, ct) in source_shape.iter().enumerate() {
                if ct.table.id > 0 {
                    let row_indices = source_rows
                        .iter()
                        .map(|jr| jr.get(pos).and_then(|c| c.storage_index))
                        .collect();
                    base_targets.push(crate::executor::cte::CteBaseTarget {
                        table_def: ct.table.as_ref().clone(),
                        row_indices,
                    });
                }
            }

            let shape_opt = if source_shape.is_empty() {
                None
            } else {
                Some(&source_shape)
            };
            let mut result =
                super::finalize::finalize_rows(self, &query, source_rows, shape_opt, ctx)?;
            if ctx.options.rowcount > 0 && result.rows.len() > ctx.options.rowcount as usize {
                result.rows.truncate(ctx.options.rowcount as usize);
                for bt in &mut base_targets {
                    bt.row_indices.truncate(result.rows.len());
                }
            }
            // Only expose base targets when row count stayed 1:1 (no implicit aggregate collapse).
            if base_targets
                .first()
                .is_some_and(|bt| bt.row_indices.len() != result.rows.len())
            {
                base_targets.clear();
            }
            Ok((result, base_targets))
        })
    }
}

fn push_xml_escaped_text(out: &mut String, s: &str) {
    let mut last = 0;
    for (idx, b) in s.bytes().enumerate() {
        let esc = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'\r' => "&#x0D;",
            _ => continue,
        };
        out.push_str(&s[last..idx]);
        out.push_str(esc);
        last = idx + 1;
    }
    out.push_str(&s[last..]);
}

fn push_xml_escaped_attr(out: &mut String, s: &str) {
    let mut last = 0;
    for (idx, b) in s.bytes().enumerate() {
        let esc = match b {
            b'&' => "&amp;",
            b'"' => "&quot;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            _ => continue,
        };
        out.push_str(&s[last..idx]);
        out.push_str(esc);
        last = idx + 1;
    }
    out.push_str(&s[last..]);
}

fn xml_escape_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    push_xml_escaped_text(&mut out, s);
    out
}

fn first_from_table_tag(from_clause: Option<&crate::ast::FromNode>) -> Option<&str> {
    match from_clause? {
        crate::ast::FromNode::Table(tr) => tr
            .alias
            .as_deref()
            .or_else(|| tr.factor.as_object_name().map(|n| n.name.as_str())),
        crate::ast::FromNode::Join { left, .. } => first_from_table_tag(Some(left)),
        _ => None,
    }
}

fn format_serialized_datetime(val: &crate::types::Value) -> Option<String> {
    match val {
        crate::types::Value::DateTime(v)
        | crate::types::Value::DateTime2(v)
        | crate::types::Value::SmallDateTime(v) => {
            Some(v.format("%Y-%m-%dT%H:%M:%S%.f").to_string())
        }
        _ => None,
    }
}

fn format_for_xml_explicit(result: &QueryResult) -> String {
    let mut xml = String::new();
    // Each column (after Tag, Parent) has shape `Element!Tag[!Attr[!directive]]`.
    struct ExplicitCol {
        col_idx: usize,
        element: String,
        tag: i64,
        attr: Option<String>,
        is_element: bool,
    }
    let mut specs = Vec::new();
    for (i, name) in result.columns.iter().enumerate() {
        let mut parts = name.split('!');
        let Some(elem) = parts.next() else {
            continue;
        };
        let Some(tag_str) = parts.next() else {
            continue;
        };
        let Ok(tag) = tag_str.parse::<i64>() else {
            continue;
        };
        let attr = parts.next().map(ToString::to_string);
        let is_element = parts
            .next()
            .is_some_and(|d| d.eq_ignore_ascii_case("element"));
        specs.push(ExplicitCol {
            col_idx: i,
            element: elem.to_string(),
            tag,
            attr,
            is_element,
        });
    }

    // Stack of currently open (tag_id, element_name, has_child_or_body).
    let mut stack: Vec<(i64, String, bool)> = Vec::new();
    for row in &result.rows {
        let tag = row.first().and_then(|v| v.to_integer_i64()).unwrap_or(1);
        let parent = row.get(1).and_then(|v| v.to_integer_i64()).unwrap_or(0);

        while let Some((open_tag, open_name, opened)) = stack.last() {
            if *open_tag == parent && parent != 0 {
                break;
            }
            if *opened {
                xml.push_str("</");
                xml.push_str(open_name);
                xml.push('>');
            } else {
                xml.push_str("/>");
            }
            stack.pop();
        }
        if let Some(last) = stack.last_mut() {
            if !last.2 {
                xml.push('>');
                last.2 = true;
            }
        }

        let elem_name = specs
            .iter()
            .find(|s| s.tag == tag)
            .map(|s| s.element.as_str())
            .unwrap_or("row");
        xml.push('<');
        xml.push_str(elem_name);
        let mut children = Vec::new();
        for spec in specs.iter().filter(|s| s.tag == tag) {
            let Some(val) = row.get(spec.col_idx) else {
                continue;
            };
            if matches!(val, crate::types::Value::Null) {
                continue;
            }
            let text = format_serialized_datetime(val).unwrap_or_else(|| val.to_string_value());
            match &spec.attr {
                Some(attr) if !spec.is_element => {
                    xml.push(' ');
                    xml.push_str(attr);
                    xml.push_str("=\"");
                    push_xml_escaped_attr(&mut xml, &text);
                    xml.push('"');
                }
                Some(attr) => {
                    children.push(format!("<{attr}>{}</{attr}>", xml_escape_text(&text)));
                }
                None => children.push(xml_escape_text(&text)),
            }
        }
        if !children.is_empty() {
            xml.push('>');
            for c in &children {
                xml.push_str(c);
            }
            stack.push((tag, elem_name.to_string(), true));
        } else {
            stack.push((tag, elem_name.to_string(), false));
        }
    }
    while let Some((_, open_name, opened)) = stack.pop() {
        if opened {
            xml.push_str("</");
            xml.push_str(&open_name);
            xml.push('>');
        } else {
            xml.push_str("/>");
        }
    }
    xml
}

pub(crate) fn format_for_xml_result(
    result: &QueryResult,
    projection_items: &[crate::ast::SelectItem],
    from_clause: Option<&crate::ast::FromNode>,
    for_xml: &crate::ast::ForXmlClause,
) -> QueryResult {
    let xml_col = "XML_F52E2B61-18A1-11d1-B105-00805F49916B".to_string();
    let out_type = if for_xml.type_directive {
        crate::types::DataType::Xml
    } else {
        crate::types::DataType::NVarChar { max_len: 0 }
    };
    if result.rows.is_empty() && for_xml.root.is_none() {
        return QueryResult {
            columns: vec![xml_col],
            column_types: vec![out_type],
            column_nullabilities: vec![true],
            rows: Vec::new(),
            ..Default::default()
        };
    }

    if for_xml.mode.eq_ignore_ascii_case("EXPLICIT") {
        let mut xml = format_for_xml_explicit(result);
        if let Some(ref root) = for_xml.root {
            xml = format!("<{root}>{xml}</{root}>");
        }
        return QueryResult {
            columns: vec![xml_col],
            column_types: vec![out_type],
            column_nullabilities: vec![true],
            rows: vec![vec![crate::types::Value::VarChar(xml)]],
            ..Default::default()
        };
    }

    let is_raw_mode = for_xml.mode.eq_ignore_ascii_case("RAW");
    let is_auto_mode = for_xml.mode.eq_ignore_ascii_case("AUTO");
    let row_tag = match for_xml.path.as_deref() {
        Some(p) => p,
        None if is_auto_mode => first_from_table_tag(from_clause).unwrap_or("row"),
        None if for_xml.mode == "PATH" || is_raw_mode => "row",
        None => "",
    };

    let mut xml = String::with_capacity(result.rows.len().saturating_mul(64));
    if let Some(ref root) = for_xml.root {
        xml.push('<');
        xml.push_str(root);
        if for_xml.xsinil {
            xml.push_str(" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"");
        }
        xml.push('>');
    }
    let mut attrs: Vec<(&str, String)> = Vec::new();
    let mut children_buf = String::new();
    for row in &result.rows {
        attrs.clear();
        children_buf.clear();
        for (i, val) in row.iter().enumerate() {
            let col_name = result.columns.get(i).map(String::as_str).unwrap_or("");
            if matches!(val, crate::types::Value::Null) {
                if for_xml.xsinil && !col_name.is_empty() && !col_name.starts_with('@') {
                    children_buf.push('<');
                    children_buf.push_str(col_name);
                    children_buf.push_str(" xsi:nil=\"true\"/>");
                }
                continue;
            }
            let text = format_serialized_datetime(val).unwrap_or_else(|| val.to_string_value());
            let is_xml_typed = matches!(
                result.column_types.get(i),
                Some(crate::types::DataType::Xml)
            );
            let is_unnamed_expr = projection_items.get(i).is_some_and(|item| {
                item.alias.is_none()
                    && !matches!(
                        item.expr,
                        crate::ast::Expr::Identifier(_) | crate::ast::Expr::QualifiedIdentifier(_)
                    )
            });
            if let Some(attr_name) = col_name.strip_prefix('@') {
                attrs.push((attr_name, text));
            } else if (is_raw_mode || is_auto_mode)
                && !is_unnamed_expr
                && !col_name.is_empty()
                && !is_xml_typed
            {
                attrs.push((col_name, text));
            } else {
                let is_raw_text = is_unnamed_expr
                    || col_name.is_empty()
                    || col_name == "*"
                    || col_name.eq_ignore_ascii_case("text()");
                if is_raw_text {
                    if is_xml_typed {
                        children_buf.push_str(&text);
                    } else {
                        push_xml_escaped_text(&mut children_buf, &text);
                    }
                } else {
                    children_buf.push('<');
                    children_buf.push_str(col_name);
                    children_buf.push('>');
                    if is_xml_typed {
                        children_buf.push_str(&text);
                    } else {
                        push_xml_escaped_text(&mut children_buf, &text);
                    }
                    children_buf.push_str("</");
                    children_buf.push_str(col_name);
                    children_buf.push('>');
                }
            }
        }
        if !row_tag.is_empty() {
            xml.push('<');
            xml.push_str(row_tag);
            if for_xml.xsinil && for_xml.root.is_none() {
                xml.push_str(" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"");
            }
            for (k, v) in &attrs {
                xml.push(' ');
                xml.push_str(k);
                xml.push_str("=\"");
                push_xml_escaped_attr(&mut xml, v);
                xml.push('"');
            }
            if children_buf.is_empty() {
                xml.push_str("/>");
            } else {
                xml.push('>');
                xml.push_str(&children_buf);
                xml.push_str("</");
                xml.push_str(row_tag);
                xml.push('>');
            }
        } else {
            xml.push_str(&children_buf);
        }
    }
    if let Some(ref root) = for_xml.root {
        xml.push_str("</");
        xml.push_str(root);
        xml.push('>');
    }

    QueryResult {
        columns: vec![xml_col],
        column_types: vec![out_type],
        column_nullabilities: vec![true],
        rows: vec![vec![crate::types::Value::VarChar(xml)]],
        ..Default::default()
    }
}

fn value_to_for_json(val: &crate::types::Value) -> serde_json::Value {
    match val {
        crate::types::Value::Null => serde_json::Value::Null,
        crate::types::Value::Bit(b) => serde_json::Value::Bool(*b),
        crate::types::Value::TinyInt(n) => serde_json::Value::Number((*n).into()),
        crate::types::Value::SmallInt(n) => serde_json::Value::Number((*n).into()),
        crate::types::Value::Int(n) => serde_json::Value::Number((*n).into()),
        crate::types::Value::BigInt(n) => serde_json::Value::Number((*n).into()),
        crate::types::Value::Float(bits) => {
            let f = f64::from_bits(*bits);
            serde_json::Number::from_f64(f)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null)
        }
        crate::types::Value::Decimal(unscaled, scale) => {
            if *scale == 0 {
                serde_json::from_str::<serde_json::Number>(&unscaled.to_string())
                    .map(serde_json::Value::Number)
                    .unwrap_or_else(|_| serde_json::Value::String(val.to_string_value()))
            } else {
                let factor = 10i128.pow(*scale as u32);
                let sign = if *unscaled < 0 { "-" } else { "" };
                let abs = unscaled.unsigned_abs();
                let int_part = abs / (factor as u128);
                let frac_part = abs % (factor as u128);
                let raw = format!(
                    "{sign}{int_part}.{frac_part:0width$}",
                    width = *scale as usize
                );
                let trimmed = raw.trim_end_matches('0').trim_end_matches('.');
                let normalized = if trimmed.is_empty() || trimmed == "-" {
                    "0"
                } else {
                    trimmed
                };
                serde_json::from_str::<serde_json::Number>(normalized)
                    .map(serde_json::Value::Number)
                    .unwrap_or_else(|_| serde_json::Value::String(raw))
            }
        }
        other => serde_json::Value::String(
            format_serialized_datetime(other).unwrap_or_else(|| other.to_string_value()),
        ),
    }
}

fn expr_produces_raw_json(expr: &crate::ast::Expr) -> bool {
    match expr {
        crate::ast::Expr::Subquery(sub) => sub.for_json().is_some(),
        crate::ast::Expr::FunctionCall { name, args, .. } => {
            if name.eq_ignore_ascii_case("JSON_QUERY") {
                true
            } else if name.eq_ignore_ascii_case("ISNULL") || name.eq_ignore_ascii_case("COALESCE") {
                args.iter().any(expr_produces_raw_json)
            } else {
                false
            }
        }
        _ => false,
    }
}

const ORDERED_JSON_MAP_THRESHOLD: usize = 8;

enum OrderedJson<'a> {
    Obj {
        entries: Vec<(&'a str, OrderedJson<'a>)>,
        /// Lazily built once an object exceeds `ORDERED_JSON_MAP_THRESHOLD` keys,
        /// avoiding O(C^2) linear scans on wide `FOR JSON PATH` rows.
        index: Option<std::collections::HashMap<&'a str, usize>>,
    },
    Val(serde_json::Value),
}

impl<'a> OrderedJson<'a> {
    fn new_obj() -> Self {
        Self::Obj {
            entries: Vec::new(),
            index: None,
        }
    }

    fn entry_mut<'b>(
        entries: &'b mut Vec<(&'a str, OrderedJson<'a>)>,
        index: &mut Option<std::collections::HashMap<&'a str, usize>>,
        key: &'a str,
        make_default: impl FnOnce() -> OrderedJson<'a>,
    ) -> &'b mut OrderedJson<'a> {
        let existing_idx = if let Some(map) = index.as_ref() {
            map.get(key).copied()
        } else {
            entries.iter().position(|(k, _)| *k == key)
        };
        if let Some(pos) = existing_idx {
            return &mut entries[pos].1;
        }
        let pos = entries.len();
        entries.push((key, make_default()));
        if let Some(map) = index.as_mut() {
            map.insert(key, pos);
        } else if entries.len() > ORDERED_JSON_MAP_THRESHOLD {
            let map: std::collections::HashMap<&'a str, usize> = entries
                .iter()
                .enumerate()
                .map(|(i, (k, _))| (*k, i))
                .collect();
            *index = Some(map);
        }
        &mut entries[pos].1
    }

    fn insert_path(&mut self, segments: impl Iterator<Item = &'a str>, val: serde_json::Value) {
        let mut iter = segments.peekable();
        let mut cur = self;
        while let Some(seg) = iter.next() {
            if !matches!(cur, Self::Obj { .. }) {
                *cur = Self::new_obj();
            }
            let Self::Obj { entries, index } = cur else {
                unreachable!()
            };
            if iter.peek().is_none() {
                let slot =
                    Self::entry_mut(entries, index, seg, || Self::Val(serde_json::Value::Null));
                *slot = Self::Val(val);
                return;
            }
            cur = Self::entry_mut(entries, index, seg, Self::new_obj);
        }
    }

    fn write_to(&self, out: &mut String) {
        match self {
            Self::Val(v) => {
                out.push_str(&serde_json::to_string(v).unwrap_or_else(|_| "null".to_string()));
            }
            Self::Obj { entries, .. } => {
                out.push('{');
                for (idx, (k, v)) in entries.iter().enumerate() {
                    if idx > 0 {
                        out.push(',');
                    }
                    out.push_str(&serde_json::to_string(k).unwrap_or_else(|_| "\"\"".to_string()));
                    out.push(':');
                    v.write_to(out);
                }
                out.push('}');
            }
        }
    }
}

pub(crate) fn format_for_json_result(
    result: &QueryResult,
    projection: &[crate::ast::SelectItem],
    for_json: &crate::ast::ForJsonClause,
) -> QueryResult {
    let json_col = "JSON_F52E2B61-18A1-11d1-B105-00805F49916B".to_string();
    if result.rows.is_empty() && for_json.root.is_none() {
        return QueryResult {
            columns: vec![json_col],
            column_types: vec![crate::types::DataType::NVarChar { max_len: 0 }],
            column_nullabilities: vec![true],
            rows: Vec::new(),
            ..Default::default()
        };
    }

    let raw_json_cols: Vec<bool> = (0..result.columns.len())
        .map(|i| {
            projection
                .get(i)
                .is_some_and(|item| expr_produces_raw_json(&item.expr))
        })
        .collect();

    let is_path_mode = for_json.mode.eq_ignore_ascii_case("PATH");
    let mut objects: Vec<String> = Vec::with_capacity(result.rows.len());

    for row in &result.rows {
        let mut obj = OrderedJson::new_obj();
        for (i, val) in row.iter().enumerate() {
            if matches!(val, crate::types::Value::Null) && !for_json.include_null_values {
                continue;
            }
            let col_name = result
                .columns
                .get(i)
                .map(String::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("col");
            let jv = if raw_json_cols.get(i).copied().unwrap_or(false) {
                match val {
                    crate::types::Value::VarChar(s) | crate::types::Value::NVarChar(s) => {
                        serde_json::from_str::<serde_json::Value>(s)
                            .unwrap_or_else(|_| value_to_for_json(val))
                    }
                    _ => value_to_for_json(val),
                }
            } else {
                value_to_for_json(val)
            };
            if is_path_mode && col_name.contains('.') {
                obj.insert_path(col_name.split('.'), jv);
            } else {
                obj.insert_path(std::iter::once(col_name), jv);
            }
        }
        let mut serialized = String::new();
        obj.write_to(&mut serialized);
        objects.push(serialized);
    }

    let json_text = if let Some(ref root_name) = for_json.root {
        let key = serde_json::to_string(root_name).unwrap_or_else(|_| "\"root\"".to_string());
        format!("{{{key}:[{}]}}", objects.join(","))
    } else if for_json.without_array_wrapper {
        objects.join(",")
    } else {
        format!("[{}]", objects.join(","))
    };

    QueryResult {
        columns: vec![json_col],
        column_types: vec![crate::types::DataType::NVarChar { max_len: 0 }],
        column_nullabilities: vec![true],
        rows: vec![vec![crate::types::Value::NVarChar(json_text)]],
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_json_preserves_insertion_order_and_nests() {
        let mut obj = OrderedJson::new_obj();
        obj.insert_path(std::iter::once("z"), serde_json::json!(1));
        obj.insert_path("addr.city".split('.'), serde_json::json!("NY"));
        obj.insert_path("addr.zip".split('.'), serde_json::json!("10001"));
        obj.insert_path(std::iter::once("a"), serde_json::json!(true));
        let mut out = String::new();
        obj.write_to(&mut out);
        assert_eq!(
            out,
            r#"{"z":1,"addr":{"city":"NY","zip":"10001"},"a":true}"#
        );
    }

    #[test]
    fn ordered_json_upgrades_to_index_map_on_wide_objects() {
        let mut obj = OrderedJson::new_obj();
        let keys: Vec<String> = (0..16).map(|i| format!("k{i:02}")).collect();
        for (i, k) in keys.iter().enumerate() {
            obj.insert_path(std::iter::once(k.as_str()), serde_json::json!(i));
        }
        // Overwrite existing key after HashMap upgrade preserves position.
        obj.insert_path(std::iter::once(keys[2].as_str()), serde_json::json!(999));
        let mut out = String::new();
        obj.write_to(&mut out);
        assert!(out.starts_with(r#"{"k00":0,"k01":1,"k02":999,"k03":3"#));
        assert!(out.ends_with(r#""k15":15}"#));
        assert!(matches!(obj, OrderedJson::Obj { index: Some(_), .. }));
    }

    #[test]
    fn for_xml_explicit_renders_attributes_and_nesting() {
        let qr = QueryResult {
            columns: vec![
                "Tag".into(),
                "Parent".into(),
                "Row!1!val".into(),
                "Child!2!id".into(),
            ],
            rows: vec![
                vec![
                    crate::types::Value::Int(1),
                    crate::types::Value::Null,
                    crate::types::Value::VarChar("hi".into()),
                    crate::types::Value::Null,
                ],
                vec![
                    crate::types::Value::Int(2),
                    crate::types::Value::Int(1),
                    crate::types::Value::Null,
                    crate::types::Value::Int(7),
                ],
            ],
            ..Default::default()
        };
        assert_eq!(
            format_for_xml_explicit(&qr),
            "<Row val=\"hi\"><Child id=\"7\"/></Row>"
        );
    }
}

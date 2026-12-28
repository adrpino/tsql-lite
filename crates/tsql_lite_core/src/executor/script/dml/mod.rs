pub(crate) mod cte;
pub(crate) mod merge;
mod merge_helpers;

use super::ScriptExecutor;
use crate::ast::{DeleteStmt, InsertStmt, UpdateStmt};
use crate::catalog::{Catalog, TableDef};
use crate::error::DbError;
use crate::executor::context::ExecutionContext;
use crate::executor::mutation::MutationExecutor;
use crate::executor::query::plan::RelationalQuery;
use crate::executor::query::QueryExecutor;
use crate::executor::result::QueryResult;
use crate::storage::{Storage, StoredRow};

#[inline(never)]
fn execute_chained_set_op(
    qe: &QueryExecutor<'_>,
    left: QueryResult,
    right: QueryResult,
    first_op: crate::ast::SetOpKind,
    mut extra_tail: Option<Box<crate::ast::SetOpClause>>,
    ctx: &mut ExecutionContext<'_>,
) -> Result<QueryResult, DbError> {
    let mut pending_terms: Vec<(crate::ast::SetOpKind, QueryResult)> = Vec::new();
    let mut cur_term = if first_op == crate::ast::SetOpKind::Intersect {
        crate::executor::engine::execute_set_op(left, right, first_op)?
    } else {
        pending_terms.push((first_op, left));
        right
    };
    while let Some(mut next_op) = extra_tail {
        extra_tail = next_op.right.set_op.take();
        let branch_res = qe.execute_select(RelationalQuery::from(next_op.right), ctx)?;
        if next_op.kind == crate::ast::SetOpKind::Intersect {
            cur_term =
                crate::executor::engine::execute_set_op(cur_term, branch_res, next_op.kind)?;
        } else {
            pending_terms.push((next_op.kind, cur_term));
            cur_term = branch_res;
        }
    }
    let mut iter = pending_terms.into_iter();
    if let Some((op0, mut acc)) = iter.next() {
        let mut prev_op = op0;
        for (next_op, term) in iter {
            acc = crate::executor::engine::execute_set_op(acc, term, prev_op)?;
            prev_op = next_op;
        }
        crate::executor::engine::execute_set_op(acc, cur_term, prev_op)
    } else {
        Ok(cur_term)
    }
}

fn take_leftmost_into_table(stmt: &mut crate::ast::Statement) -> Option<crate::ast::ObjectName> {
    match stmt {
        crate::ast::Statement::Dml(crate::ast::DmlStatement::Select(s)) => s.into_table.take(),
        crate::ast::Statement::Dml(crate::ast::DmlStatement::SetOp(op)) => {
            take_leftmost_into_table(&mut op.left)
        }
        _ => None,
    }
}

type TrailingOrderPagination = (
    Vec<crate::ast::OrderByExpr>,
    Option<crate::ast::Expr>,
    Option<crate::ast::Expr>,
);

fn take_rightmost_order_pagination(stmt: &mut crate::ast::Statement) -> TrailingOrderPagination {
    match stmt {
        crate::ast::Statement::Dml(crate::ast::DmlStatement::Select(s)) => {
            let mut tail: &mut crate::ast::SelectStmt = s;
            while let Some(ref mut next_op) = tail.set_op {
                tail = &mut next_op.right;
            }
            if tail.top.is_none()
                && (!tail.order_by.is_empty() || tail.offset.is_some() || tail.fetch.is_some())
            {
                (
                    std::mem::take(&mut tail.order_by),
                    tail.offset.take(),
                    tail.fetch.take(),
                )
            } else {
                (Vec::new(), None, None)
            }
        }
        crate::ast::Statement::Dml(crate::ast::DmlStatement::SetOp(op)) => {
            take_rightmost_order_pagination(&mut op.right)
        }
        _ => (Vec::new(), None, None),
    }
}

impl<'a> ScriptExecutor<'a> {
    pub(crate) fn execute_dml(
        &mut self,
        dml: crate::ast::DmlStatement,
        ctx: &mut ExecutionContext<'_>,
    ) -> crate::error::StmtResult<Option<QueryResult>> {
        self.execute_dml_ref(&dml, ctx)
    }

    pub(crate) fn execute_dml_ref(
        &mut self,
        dml: &crate::ast::DmlStatement,
        ctx: &mut ExecutionContext<'_>,
    ) -> crate::error::StmtResult<Option<QueryResult>> {
        use crate::ast::DmlStatement;
        use crate::error::StmtOutcome;
        match dml {
            DmlStatement::Insert(stmt) => self.execute_insert(stmt, ctx).map(StmtOutcome::Ok),
            DmlStatement::Select(stmt) => self.execute_select_into(stmt, ctx).map(StmtOutcome::Ok),
            DmlStatement::Update(stmt) => self.execute_update(stmt, ctx).map(StmtOutcome::Ok),
            DmlStatement::Delete(stmt) => self.execute_delete(stmt, ctx).map(StmtOutcome::Ok),
            DmlStatement::Merge(stmt) => self.execute_merge(stmt, ctx).map(StmtOutcome::Ok),
            DmlStatement::SelectAssign(stmt) => {
                self.execute_select_assign(stmt, ctx).map(StmtOutcome::Ok)
            }
            DmlStatement::BulkInsert(stmt) => self
                .execute_bulk_insert((**stmt).clone(), ctx)
                .map(StmtOutcome::Ok),
            DmlStatement::InsertBulk(stmt) => self
                .execute_insert_bulk((**stmt).clone(), ctx)
                .map(StmtOutcome::Ok),
            DmlStatement::SetOp(stmt) => {
                let mut stmt = (**stmt).clone();
                // In T-SQL, `SELECT ... INTO #tbl FROM a UNION [ALL] SELECT ... FROM b`
                // attaches INTO to the leftmost SELECT, while trailing ORDER BY / OFFSET / FETCH
                // on the final branch applies to the entire combined set-op result.
                let into_table = take_leftmost_into_table(&mut stmt.left);
                let (trailing_order_by, trailing_offset, trailing_fetch) =
                    take_rightmost_order_pagination(&mut stmt.right);
                // Detach trailing FOR XML / FOR JSON so set-op branches keep matching columns
                // and serialization applies to the combined result (matches SQL Server).
                let mut trailing_for_xml: Option<crate::ast::ForXmlClause> = None;
                let mut trailing_for_json: Option<crate::ast::ForJsonClause> = None;
                let mut left_proj: Vec<crate::ast::SelectItem> = Vec::new();
                let mut left_from: Option<crate::ast::FromNode> = None;
                if let crate::ast::Statement::Dml(crate::ast::DmlStatement::Select(ref mut l_sel)) =
                    *stmt.left
                {
                    left_proj = l_sel.projection.clone();
                    left_from = l_sel.from_clause.clone();
                    if let Some(ref mut ex) = l_sel.extra {
                        trailing_for_xml = ex.for_xml.take();
                        trailing_for_json = ex.for_json.take();
                    }
                }
                // SQL Server set-op precedence: INTERSECT binds tighter than
                // UNION / UNION ALL / EXCEPT.
                let mut extra_tail: Option<Box<crate::ast::SetOpClause>> = None;
                if let crate::ast::Statement::Dml(crate::ast::DmlStatement::Select(ref mut r_sel)) =
                    *stmt.right
                {
                    if let Some(ref mut ex) = r_sel.extra {
                        if trailing_for_xml.is_none() {
                            trailing_for_xml = ex.for_xml.take();
                        }
                        if trailing_for_json.is_none() {
                            trailing_for_json = ex.for_json.take();
                        }
                    }
                    extra_tail = r_sel.set_op.take();
                }

                let left_outcome = self.execute(*stmt.left, ctx)?;
                let right_outcome = self.execute(*stmt.right, ctx)?;

                match (left_outcome, right_outcome) {
                    (StmtOutcome::Ok(Some(left)), StmtOutcome::Ok(Some(right))) => {
                        let qe = QueryExecutor {
                            catalog: self.catalog as &dyn Catalog,
                            storage: self.storage as &dyn Storage,
                            clock: self.clock,
                        };
                        let mut result = execute_chained_set_op(
                            &qe, left, right, stmt.op, extra_tail, ctx,
                        )?;
                        if !trailing_order_by.is_empty()
                            || trailing_offset.is_some()
                            || trailing_fetch.is_some()
                        {
                            result = qe.apply_set_op_post_order_and_pagination_with_left(
                                result,
                                &left_proj,
                                left_from.as_ref(),
                                trailing_order_by,
                                trailing_offset,
                                trailing_fetch,
                                ctx,
                            )?;
                        }
                        if let Some(ref fx) = trailing_for_xml {
                            result = crate::executor::query::executor::format_for_xml_result(
                                &result,
                                &left_proj,
                                None,
                                fx,
                            );
                        } else if let Some(ref fj) = trailing_for_json {
                            result = crate::executor::query::executor::format_for_json_result(
                                &result,
                                &left_proj,
                                fj,
                            );
                        }
                        ctx.set_last_rowcount(result.rows.len());
                        if let Some(target) = into_table {
                            self.materialize_select_into_table(target, &result, ctx)?;
                            return Ok(StmtOutcome::Ok(None));
                        }
                        if !result.columns.is_empty() {
                            ctx.frame.last_proc_result = Some(result.clone());
                            if let Some(ref sink) = ctx.frame.result_set_sink {
                                sink.lock().push(result.clone());
                            }
                        }
                        Ok(StmtOutcome::Ok(Some(result)))
                    }
                    (StmtOutcome::Break, _) | (_, StmtOutcome::Break) => Ok(StmtOutcome::Break),
                    (StmtOutcome::Continue, _) | (_, StmtOutcome::Continue) => {
                        Ok(StmtOutcome::Continue)
                    }
                    (StmtOutcome::Return(v), _) | (_, StmtOutcome::Return(v)) => {
                        Ok(StmtOutcome::Return(v))
                    }
                    (StmtOutcome::Goto(l), _) | (_, StmtOutcome::Goto(l)) => {
                        Ok(StmtOutcome::Goto(l))
                    }
                    _ => Err(DbError::Execution(
                        "set operations require both sides to return results".into(),
                    )),
                }
            }
        }
    }

    pub(crate) fn execute_insert(
        &mut self,
        stmt: &InsertStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<QueryResult>, DbError> {
        if ctx.is_readonly_table_var(&stmt.table.name) {
            return Err(DbError::Execution(format!(
                "table-valued parameter '{}' is READONLY",
                stmt.table.name
            )));
        }
        let mut mut_exec = MutationExecutor {
            catalog: self.catalog,
            storage: self.storage,
            clock: self.clock,
        };
        mut_exec.execute_insert_with_context(stmt, ctx)
    }

    pub(crate) fn execute_select_into(
        &mut self,
        stmt: &crate::ast::SelectStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<QueryResult>, DbError> {
        let into_table = stmt.into_table.clone();
        let mut query = RelationalQuery::from_ref(stmt);
        query.into_table = None;
        let result = QueryExecutor {
            catalog: self.catalog as &dyn Catalog,
            storage: self.storage as &dyn Storage,
            clock: self.clock,
        }
        .execute_select(query, ctx)?;

        ctx.set_last_rowcount(result.rows.len());

        if into_table.is_none() && !result.columns.is_empty() {
            ctx.frame.last_proc_result = Some(result.clone());
            if let Some(ref sink) = ctx.frame.result_set_sink {
                sink.lock().push(result.clone());
            }
        }

        if let Some(target) = into_table {
            self.materialize_select_into_table(target, &result, ctx)?;
            return Ok(None);
        }

        Ok(Some(result))
    }

    fn materialize_select_into_table(
        &mut self,
        mut target: crate::ast::ObjectName,
        result: &QueryResult,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<(), DbError> {
        if target.name.starts_with('#') {
            let logical = target.name.clone();
            let physical = ctx.register_temp_table(&logical);
            target.schema = Some("dbo".to_string());
            target.name = physical;
        }

        let schema_name = target.schema_or_dbo();
        if self.catalog.find_table(schema_name, &target.name).is_some() {
            return Err(DbError::duplicate_table(schema_name, &target.name));
        }

        let schema_id = self
            .catalog
            .get_schema_id(schema_name)
            .ok_or_else(|| DbError::schema_not_found(schema_name))?;

        let mut columns = Vec::new();
        for (i, name) in result.columns.iter().enumerate() {
            let data_type = match result.column_types[i].clone() {
                crate::types::DataType::VarChar { max_len } if max_len < 4000 => {
                    crate::types::DataType::VarChar { max_len: 4000 }
                }
                crate::types::DataType::NVarChar { max_len } if max_len < 4000 => {
                    crate::types::DataType::NVarChar { max_len: 4000 }
                }
                other => other,
            };
            columns.push(crate::catalog::ColumnDef {
                id: self.catalog.alloc_column_id(),
                name: name.clone(),
                data_type,
                nullable: true,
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
            });
        }

        let table_id = self.catalog.alloc_table_id();
        let table = TableDef {
            id: table_id,
            schema_id,
            schema_name: schema_name.to_string(),
            name: target.name.clone(),
            columns,
            check_constraints: vec![],
            foreign_keys: vec![],
            unique_constraints: vec![],
        };
        self.catalog.register_table(table);
        self.storage.ensure_table(table_id)?;

        for row_values in &result.rows {
            let row = StoredRow {
                values: row_values.clone(),
                deleted: false,
            };
            self.storage.insert_row(table_id, row.clone())?;
            if let Some(db) = &ctx.session.dirty_buffer {
                db.lock().push_op(
                    ctx.session_id(),
                    target.name.to_string(),
                    crate::executor::dirty_buffer::DirtyOp::Insert { row: row.clone() },
                );
            }
        }
        Ok(())
    }

    pub(crate) fn execute_update(
        &mut self,
        stmt: &UpdateStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<QueryResult>, DbError> {
        if ctx.is_readonly_table_var(&stmt.table.name) {
            return Err(DbError::Execution(format!(
                "table-valued parameter '{}' is READONLY",
                stmt.table.name
            )));
        }
        let mut mut_exec = MutationExecutor {
            catalog: self.catalog,
            storage: self.storage,
            clock: self.clock,
        };
        mut_exec.execute_update_with_context(stmt, ctx)
    }

    pub(crate) fn execute_delete(
        &mut self,
        stmt: &DeleteStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<QueryResult>, DbError> {
        if ctx.is_readonly_table_var(&stmt.table.name) {
            return Err(DbError::Execution(format!(
                "table-valued parameter '{}' is READONLY",
                stmt.table.name
            )));
        }
        let mut mut_exec = MutationExecutor {
            catalog: self.catalog,
            storage: self.storage,
            clock: self.clock,
        };
        mut_exec.execute_delete_with_context(stmt, ctx)
    }

    pub(crate) fn execute_bulk_insert(
        &mut self,
        stmt: crate::ast::BulkInsertStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<QueryResult>, DbError> {
        let mut mut_exec = MutationExecutor {
            catalog: self.catalog,
            storage: self.storage,
            clock: self.clock,
        };
        mut_exec.execute_bulk_insert(stmt, ctx)
    }

    pub(crate) fn execute_insert_bulk(
        &mut self,
        stmt: crate::ast::InsertBulkStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<QueryResult>, DbError> {
        let mut mut_exec = MutationExecutor {
            catalog: self.catalog,
            storage: self.storage,
            clock: self.clock,
        };
        mut_exec.execute_insert_bulk(stmt, ctx)
    }
}

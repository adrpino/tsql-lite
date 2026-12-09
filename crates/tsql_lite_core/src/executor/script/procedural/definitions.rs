use super::super::ScriptExecutor;
use crate::ast::{
    CreateFunctionStmt, CreateProcedureStmt, CreateTriggerStmt, CreateViewStmt, DmlStatement,
    InsertSource, MergeAction, ObjectName, ProceduralStatement, Statement, TableRef, UpdateStmt,
};
use crate::error::DbError;

fn strip_column_qualifier(col: &str) -> &str {
    col.rsplit('.').next().unwrap_or(col)
}

fn computed_column_modify_err(col_name: &str) -> DbError {
    DbError::Execution(format!(
        "The column \"{}\" cannot be modified because it is either a computed column or is the result of a UNION operator.",
        col_name
    ))
}

fn is_static_catalog_target(obj: &ObjectName, active_ctes: &[String]) -> bool {
    if obj.name.starts_with('#') || obj.name.starts_with('@') {
        return false;
    }
    if obj.schema.is_none()
        && active_ctes
            .iter()
            .any(|cte| cte.eq_ignore_ascii_case(&obj.name))
    {
        return false;
    }
    true
}

fn resolve_update_target(upd: &UpdateStmt) -> &ObjectName {
    if upd.table.schema.is_none() {
        if let Some(ref from) = upd.from {
            let mut candidates: Vec<&TableRef> = from.tables.iter().collect();
            for j in &from.joins {
                candidates.push(&j.table);
            }
            for tr in candidates {
                if let Some(ref alias) = tr.alias {
                    if alias.eq_ignore_ascii_case(&upd.table.name) {
                        if let Some(obj) = tr.name_as_object() {
                            return obj;
                        }
                    }
                }
            }
        }
    }
    &upd.table
}

impl<'a> ScriptExecutor<'a> {
    fn validate_computed_column_writes_in_stmts(
        &self,
        stmts: &[Statement],
        active_ctes: &[String],
    ) -> Result<(), DbError> {
        for stmt in stmts {
            self.validate_computed_column_writes_in_stmt(stmt, active_ctes)?;
        }
        Ok(())
    }

    fn check_columns_against_computed(
        &self,
        target: &ObjectName,
        cols: impl Iterator<Item = impl AsRef<str>>,
        active_ctes: &[String],
    ) -> Result<(), DbError> {
        if !is_static_catalog_target(target, active_ctes) {
            return Ok(());
        }
        let Some(table) = self
            .catalog
            .find_table(target.schema_or_dbo(), &target.name)
        else {
            return Ok(());
        };
        if !table.columns.iter().any(|c| c.computed_expr.is_some()) {
            return Ok(());
        }
        for raw_col in cols {
            let col_name = strip_column_qualifier(raw_col.as_ref());
            if let Some(def) = table
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(col_name))
            {
                if def.computed_expr.is_some() {
                    return Err(computed_column_modify_err(&def.name));
                }
            }
        }
        Ok(())
    }

    fn validate_computed_column_writes_in_stmt(
        &self,
        stmt: &Statement,
        active_ctes: &[String],
    ) -> Result<(), DbError> {
        match stmt {
            Statement::Dml(DmlStatement::Insert(ins)) => {
                if let Some(ref cols) = ins.columns {
                    self.check_columns_against_computed(&ins.table, cols.iter(), active_ctes)?;
                } else if is_static_catalog_target(&ins.table, active_ctes) {
                    if let Some(table) = self
                        .catalog
                        .find_table(ins.table.schema_or_dbo(), &ins.table.name)
                    {
                        if table.columns.iter().any(|c| c.computed_expr.is_some()) {
                            if let InsertSource::Values(ref rows) = ins.source {
                                let writable_count = table
                                    .columns
                                    .iter()
                                    .filter(|c| {
                                        c.computed_expr.is_none()
                                            && c.identity.is_none()
                                            && !c.is_rowversion
                                    })
                                    .count();
                                if rows.iter().any(|r| r.len() > writable_count) {
                                    return Err(DbError::Execution(
                                        "Column name or number of supplied values does not match table definition.".into(),
                                    ));
                                }
                            }
                        }
                    }
                }
                Ok(())
            }
            Statement::Dml(DmlStatement::Update(upd)) => {
                let target = resolve_update_target(upd);
                self.check_columns_against_computed(
                    target,
                    upd.assignments.iter().map(|a| a.column.as_str()),
                    active_ctes,
                )
            }
            Statement::Dml(DmlStatement::Merge(mrg)) => {
                if let Some(target) = mrg.target.name_as_object() {
                    for clause in &mrg.when_clauses {
                        match &clause.action {
                            MergeAction::Update { assignments } => {
                                self.check_columns_against_computed(
                                    target,
                                    assignments.iter().map(|a| a.column.as_str()),
                                    active_ctes,
                                )?;
                            }
                            MergeAction::Insert { columns, .. } => {
                                if !columns.is_empty() {
                                    self.check_columns_against_computed(
                                        target,
                                        columns.iter(),
                                        active_ctes,
                                    )?;
                                }
                            }
                            MergeAction::Delete => {}
                        }
                    }
                }
                Ok(())
            }
            Statement::WithCte(cte) => {
                let mut nested_ctes = active_ctes.to_vec();
                for c in &cte.ctes {
                    nested_ctes.push(c.name.clone());
                }
                self.validate_computed_column_writes_in_stmt(&cte.body, &nested_ctes)
            }
            Statement::Procedural(ProceduralStatement::BeginEnd(inner)) => {
                self.validate_computed_column_writes_in_stmts(inner, active_ctes)
            }
            Statement::Procedural(ProceduralStatement::If(if_stmt)) => {
                self.validate_computed_column_writes_in_stmts(&if_stmt.then_body, active_ctes)?;
                if let Some(ref else_body) = if_stmt.else_body {
                    self.validate_computed_column_writes_in_stmts(else_body, active_ctes)?;
                }
                Ok(())
            }
            Statement::Procedural(ProceduralStatement::While(w)) => {
                self.validate_computed_column_writes_in_stmts(&w.body, active_ctes)
            }
            Statement::Procedural(ProceduralStatement::TryCatch(tc)) => {
                self.validate_computed_column_writes_in_stmts(&tc.try_body, active_ctes)?;
                self.validate_computed_column_writes_in_stmts(&tc.catch_body, active_ctes)
            }
            _ => Ok(()),
        }
    }

    fn validate_routine_params(&self, params: &[crate::ast::RoutineParam]) -> Result<(), DbError> {
        let mut seen_params = std::collections::HashSet::with_capacity(params.len());
        for p in params {
            let norm = p.name.trim_start_matches('@').to_ascii_lowercase();
            if !seen_params.insert(norm) {
                return Err(DbError::Custom {
                    class: 15,
                    number: 134,
                    message: format!(
                        "The variable name '{}' has already been declared. Variable names must be unique within a query batch or stored procedure.",
                        p.name
                    ),
                });
            }
            if let crate::ast::RoutineParamType::Scalar(crate::ast::DataTypeSpec::Custom(obj)) =
                &p.param_type
            {
                if self
                    .catalog
                    .find_table_type(obj.schema_or_dbo(), &obj.name)
                    .is_some()
                    && !p.is_readonly
                {
                    return Err(DbError::Parse(format!(
                        "table-valued parameter '{}' must be READONLY",
                        p.name
                    )));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn execute_create_procedure(
        &mut self,
        stmt: CreateProcedureStmt,
    ) -> Result<(), DbError> {
        self.validate_routine_params(&stmt.params)?;
        crate::executor::schema_validation::validate_no_duplicate_declares(
            &stmt.body,
            &stmt.params,
        )?;
        self.validate_computed_column_writes_in_stmts(&stmt.body, &[])?;
        let schema = stmt.name.schema_or_dbo().to_string();
        let routine = crate::catalog::RoutineDef {
            object_id: self.catalog.alloc_object_id(),
            schema,
            name: stmt.name.name,
            params: stmt.params,
            kind: crate::catalog::RoutineKind::Procedure {
                body: std::sync::Arc::new(stmt.body),
            },
            definition_sql: stmt.definition_sql.unwrap_or_default(),
            is_schema_bound: false,
        };
        if stmt.or_alter {
            self.catalog.replace_routine(routine)?;
        } else {
            self.catalog.create_routine(routine)?;
        }
        Ok(())
    }

    pub(crate) fn execute_create_function(
        &mut self,
        stmt: CreateFunctionStmt,
    ) -> Result<(), DbError> {
        self.validate_routine_params(&stmt.params)?;
        crate::executor::schema_validation::validate_create_function_spec(&stmt)?;
        let schema = stmt.name.schema_or_dbo().to_string();
        if stmt.is_schema_bound {
            crate::executor::metadata::sys::dependencies::validate_schemabinding_function(
                &schema,
                &stmt.name.name,
                &stmt.body,
            )?;
        }
        let routine = crate::catalog::RoutineDef {
            object_id: self.catalog.alloc_object_id(),
            schema,
            name: stmt.name.name,
            params: stmt.params,
            kind: crate::catalog::RoutineKind::Function {
                returns: stmt.returns,
                body: Box::new(stmt.body),
            },
            definition_sql: stmt.definition_sql.unwrap_or_default(),
            is_schema_bound: stmt.is_schema_bound,
        };
        if stmt.or_alter {
            self.catalog.replace_routine(routine)?;
        } else {
            self.catalog.create_routine(routine)?;
        }
        Ok(())
    }

    pub(crate) fn execute_create_view(
        &mut self,
        stmt: CreateViewStmt,
        ctx: &mut crate::executor::context::ExecutionContext<'_>,
    ) -> Result<(), DbError> {
        self.schema(ctx).create_view(stmt)
    }

    pub(crate) fn execute_create_trigger(
        &mut self,
        stmt: CreateTriggerStmt,
    ) -> Result<(), DbError> {
        let schema = stmt.name.schema_or_dbo().to_string();
        let trigger = crate::catalog::TriggerDef {
            object_id: self.catalog.alloc_object_id(),
            schema,
            name: stmt.name.name,
            table_schema: stmt.table.schema_or_dbo().to_string(),
            table_name: stmt.table.name,
            events: stmt.events,
            is_instead_of: stmt.is_instead_of,
            enabled: true,
            is_database_scope: stmt.is_database_scope,
            ddl_events: stmt.ddl_events,
            body: std::sync::Arc::new(stmt.body),
            definition_sql: stmt.definition_sql.unwrap_or_default(),
        };
        if stmt.or_alter {
            self.catalog.replace_trigger(trigger)?;
        } else {
            self.catalog.create_trigger(trigger)?;
        }
        Ok(())
    }
}

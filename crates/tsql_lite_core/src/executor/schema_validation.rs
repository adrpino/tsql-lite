use std::collections::HashSet;

use crate::ast::{
    ColumnSpec, CreateFunctionStmt, CreateTableStmt, CreateViewStmt, DataTypeSpec, DdlStatement,
    DmlStatement, Expr, FunctionBody, ProceduralStatement, SelectItem, SelectStmt, Statement,
    TableConstraintSpec, TableFactor, TableRef,
};
use crate::error::DbError;

fn custom_err(class: u8, number: i32, message: impl Into<String>) -> DbError {
    DbError::Custom {
        class,
        number,
        message: message.into(),
    }
}

fn is_valid_identity_type(dt: &DataTypeSpec) -> bool {
    match dt {
        DataTypeSpec::TinyInt
        | DataTypeSpec::SmallInt
        | DataTypeSpec::Int
        | DataTypeSpec::BigInt => true,
        DataTypeSpec::Decimal(_, scale) | DataTypeSpec::Numeric(_, scale) => *scale == 0,
        _ => false,
    }
}

fn expr_references_any_column(expr: &Expr, targets: &HashSet<String>) -> Option<String> {
    match expr {
        Expr::Identifier(name) => {
            if !name.starts_with('@') && targets.contains(&name.to_ascii_lowercase()) {
                Some(name.clone())
            } else {
                None
            }
        }
        Expr::QualifiedIdentifier(parts) => parts.last().and_then(|last| {
            if targets.contains(&last.to_ascii_lowercase()) {
                Some(last.clone())
            } else {
                None
            }
        }),
        Expr::Binary { left, right, .. } => expr_references_any_column(left, targets)
            .or_else(|| expr_references_any_column(right, targets)),
        Expr::Unary { expr, .. }
        | Expr::IsNull(expr)
        | Expr::IsNotNull(expr)
        | Expr::Cast { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::TryConvert { expr, .. } => expr_references_any_column(expr, targets),
        Expr::Between {
            expr, low, high, ..
        } => expr_references_any_column(expr, targets)
            .or_else(|| expr_references_any_column(low, targets))
            .or_else(|| expr_references_any_column(high, targets)),
        Expr::InList { expr, list, .. } => expr_references_any_column(expr, targets).or_else(|| {
            list.iter()
                .find_map(|e| expr_references_any_column(e, targets))
        }),
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => expr_references_any_column(expr, targets)
            .or_else(|| expr_references_any_column(pattern, targets))
            .or_else(|| {
                escape
                    .as_deref()
                    .and_then(|e| expr_references_any_column(e, targets))
            }),
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => operand
            .as_deref()
            .and_then(|e| expr_references_any_column(e, targets))
            .or_else(|| {
                when_clauses.iter().find_map(|wc| {
                    expr_references_any_column(&wc.condition, targets)
                        .or_else(|| expr_references_any_column(&wc.result, targets))
                })
            })
            .or_else(|| {
                else_result
                    .as_deref()
                    .and_then(|e| expr_references_any_column(e, targets))
            }),
        Expr::FunctionCall { args, .. } => args
            .iter()
            .find_map(|a| expr_references_any_column(a, targets)),
        _ => None,
    }
}

/// Validates column and table constraint rules enforced by SQL Server on
/// `CREATE TABLE`, `CREATE TABLE #temp`, `DECLARE @t TABLE`, and TVF return tables.
pub(crate) fn validate_table_columns_and_constraints(
    table_name: &str,
    columns: &[ColumnSpec],
    table_constraints: &[TableConstraintSpec],
) -> Result<(), DbError> {
    let mut seen_cols: HashSet<String> = HashSet::with_capacity(columns.len());
    let mut pk_count = 0usize;
    let mut identity_count = 0usize;
    let mut computed_cols: HashSet<String> = HashSet::new();

    for col in columns {
        let lower = col.name.to_ascii_lowercase();
        if !seen_cols.insert(lower.clone()) {
            return Err(DbError::duplicate_column(&col.name));
        }
        if col.primary_key {
            pk_count += 1;
            if col.nullable && col.nullable_explicit {
                return Err(custom_err(
                    16,
                    8111,
                    format!(
                        "Cannot define PRIMARY KEY constraint on nullable column in table '{table_name}'."
                    ),
                ));
            }
        }
        if col.identity.is_some() {
            identity_count += 1;
            if identity_count > 1 {
                return Err(custom_err(
                    16,
                    2744,
                    format!(
                        "Multiple identity columns specified for table '{table_name}'. Only one identity column per table is allowed."
                    ),
                ));
            }
            if !is_valid_identity_type(&col.data_type) {
                return Err(custom_err(
                    16,
                    2749,
                    format!(
                        "Identity column '{}' must be of data type int, bigint, smallint, tinyint, or decimal or numeric with a scale of 0, unencrypted, and constrained to be nonnullable.",
                        col.name
                    ),
                ));
            }
            if col.nullable && col.nullable_explicit {
                return Err(custom_err(
                    16,
                    8147,
                    format!(
                        "Could not create IDENTITY attribute on nullable column '{}', table '{table_name}'.",
                        col.name
                    ),
                ));
            }
            if col.default.is_some() {
                return Err(custom_err(
                    16,
                    1754,
                    format!(
                        "Defaults cannot be created on columns with an IDENTITY attribute. Table '{table_name}', column '{}'.",
                        col.name
                    ),
                ));
            }
        }
        if col.computed_expr.is_some() {
            computed_cols.insert(lower);
        }
    }

    for tc in table_constraints {
        match tc {
            TableConstraintSpec::PrimaryKey {
                columns: pk_cols, ..
            } => {
                pk_count += 1;
                for pk_col in pk_cols {
                    if let Some(c) = columns
                        .iter()
                        .find(|c| c.name.eq_ignore_ascii_case(&pk_col.name))
                    {
                        if c.nullable && c.nullable_explicit {
                            return Err(custom_err(
                                16,
                                8111,
                                format!(
                                    "Cannot define PRIMARY KEY constraint on nullable column in table '{table_name}'."
                                ),
                            ));
                        }
                    }
                }
            }
            TableConstraintSpec::Default { column, .. }
                if columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(column) && c.identity.is_some()) =>
            {
                return Err(custom_err(
                    16,
                    1754,
                    format!(
                        "Defaults cannot be created on columns with an IDENTITY attribute. Table '{table_name}', column '{column}'."
                    ),
                ));
            }
            _ => {}
        }
    }

    if pk_count > 1 {
        return Err(custom_err(
            16,
            8110,
            format!("Cannot add multiple PRIMARY KEY constraints to table '{table_name}'."),
        ));
    }

    if !computed_cols.is_empty() {
        for col in columns {
            if let Some(ref expr) = col.computed_expr {
                if let Some(ref_col) = expr_references_any_column(expr, &computed_cols) {
                    return Err(custom_err(
                        16,
                        1759,
                        format!(
                            "Computed column '{ref_col}' in table '{table_name}' is not allowed to be used in another computed-column definition."
                        ),
                    ));
                }
            }
        }
    }

    Ok(())
}

pub(crate) fn validate_create_table_spec(stmt: &CreateTableStmt) -> Result<(), DbError> {
    validate_table_columns_and_constraints(&stmt.name.name, &stmt.columns, &stmt.table_constraints)
}

pub(crate) fn derive_select_item_column_name(item: &SelectItem) -> Option<String> {
    if let Some(ref alias) = item.alias {
        return Some(alias.clone());
    }
    match &item.expr {
        Expr::Identifier(name) if !name.starts_with('@') => Some(name.clone()),
        Expr::QualifiedIdentifier(parts) => parts.last().cloned(),
        Expr::Wildcard | Expr::QualifiedWildcard(_) => Some("*".to_string()),
        _ => None,
    }
}

fn table_ref_uses_temp_table(tr: &TableRef) -> bool {
    match &tr.factor {
        TableFactor::Named(name) => name.name.starts_with('#'),
        TableFactor::Derived(sub) => select_uses_temp_table(sub),
        TableFactor::Values { .. } => false,
    }
}

fn from_node_uses_temp_table(node: &crate::ast::FromNode) -> bool {
    match node {
        crate::ast::FromNode::Table(tr) => table_ref_uses_temp_table(tr),
        crate::ast::FromNode::Aliased { source, .. } => from_node_uses_temp_table(source),
        crate::ast::FromNode::Join { left, right, .. } => {
            from_node_uses_temp_table(left) || from_node_uses_temp_table(right)
        }
    }
}

fn select_uses_temp_table(sel: &SelectStmt) -> bool {
    if let Some(ref from) = sel.from_clause {
        if from_node_uses_temp_table(from) {
            return true;
        }
    }
    if let Some(ref set_op) = sel.set_op {
        if select_uses_temp_table(&set_op.right) {
            return true;
        }
    }
    false
}

/// Validates SQL Server compile-time rules for `CREATE VIEW`.
pub(crate) fn validate_create_view_spec(stmt: &CreateViewStmt) -> Result<(), DbError> {
    if stmt.query.into_table.is_some() {
        return Err(custom_err(
            15,
            156,
            "Incorrect syntax near the keyword 'INTO'.",
        ));
    }
    if select_uses_temp_table(&stmt.query)
        || stmt.ctes.iter().any(|c| match &c.query {
            Statement::Dml(DmlStatement::Select(s)) => select_uses_temp_table(s),
            _ => false,
        })
    {
        return Err(custom_err(
            16,
            4508,
            "Views or functions are not allowed on temporary tables. Table names that begin with '#' denote temporary tables.",
        ));
    }

    let mut seen_names: HashSet<String> = HashSet::new();
    for (idx, item) in stmt.query.projection.iter().enumerate() {
        if matches!(item.expr, Expr::Wildcard | Expr::QualifiedWildcard(_)) {
            continue;
        }
        let Some(col_name) = derive_select_item_column_name(item) else {
            return Err(custom_err(
                16,
                4511,
                format!(
                    "Create View or Function failed because no column name was specified for column {}.",
                    idx + 1
                ),
            ));
        };
        if !seen_names.insert(col_name.to_ascii_lowercase()) {
            return Err(custom_err(
                16,
                4506,
                format!(
                    "Column names in each view or function must be unique. Column name '{col_name}' in view or function '{}' is specified more than once.",
                    stmt.name.name
                ),
            ));
        }
    }

    Ok(())
}

fn validate_udf_stmts(stmts: &[Statement], is_tvf: bool) -> Result<(), DbError> {
    for stmt in stmts {
        match stmt {
            Statement::Ddl(ddl) => match ddl.as_ref() {
                DdlStatement::CreateTable(ct) if ct.name.name.starts_with('#') => {
                    return Err(custom_err(
                        16,
                        2772,
                        "Cannot access temporary tables from within a function.",
                    ));
                }
                DdlStatement::DropTable(dt) if dt.name.name.starts_with('#') => {
                    return Err(custom_err(
                        16,
                        2772,
                        "Cannot access temporary tables from within a function.",
                    ));
                }
                _ => {}
            },
            Statement::Procedural(ProceduralStatement::TryCatch(_)) => {
                return Err(custom_err(
                    16,
                    443,
                    "Invalid use of a side-effecting operator 'BEGIN TRY' within a function.",
                ));
            }
            Statement::Procedural(ProceduralStatement::BeginEnd(inner)) => {
                validate_udf_stmts(inner, is_tvf)?;
            }
            Statement::Procedural(ProceduralStatement::If(if_stmt)) => {
                validate_udf_stmts(&if_stmt.then_body, is_tvf)?;
                if let Some(ref eb) = if_stmt.else_body {
                    validate_udf_stmts(eb, is_tvf)?;
                }
            }
            Statement::Procedural(ProceduralStatement::While(while_stmt)) => {
                validate_udf_stmts(&while_stmt.body, is_tvf)?;
            }
            Statement::Procedural(ProceduralStatement::Return(Some(_))) if is_tvf => {
                return Err(custom_err(
                    15,
                    178,
                    "A RETURN statement with a return value cannot be used in this context.",
                ));
            }
            Statement::Dml(DmlStatement::Insert(ins)) => {
                if ins.table.name.starts_with('#') {
                    return Err(custom_err(
                        16,
                        2772,
                        "Cannot access temporary tables from within a function.",
                    ));
                }
                if !ins.table.name.starts_with('@') {
                    return Err(custom_err(
                        16,
                        443,
                        "Invalid use of a side-effecting operator 'INSERT' within a function.",
                    ));
                }
            }
            Statement::Dml(DmlStatement::Update(upd)) => {
                if upd.table.name.starts_with('#') {
                    return Err(custom_err(
                        16,
                        2772,
                        "Cannot access temporary tables from within a function.",
                    ));
                }
                if !upd.table.name.starts_with('@') {
                    return Err(custom_err(
                        16,
                        443,
                        "Invalid use of a side-effecting operator 'UPDATE' within a function.",
                    ));
                }
            }
            Statement::Dml(DmlStatement::Delete(del)) => {
                if del.table.name.starts_with('#') {
                    return Err(custom_err(
                        16,
                        2772,
                        "Cannot access temporary tables from within a function.",
                    ));
                }
                if !del.table.name.starts_with('@') {
                    return Err(custom_err(
                        16,
                        443,
                        "Invalid use of a side-effecting operator 'DELETE' within a function.",
                    ));
                }
            }
            Statement::Dml(DmlStatement::Select(sel)) if select_uses_temp_table(sel) => {
                return Err(custom_err(
                    16,
                    2772,
                    "Cannot access temporary tables from within a function.",
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

fn ends_with_return(stmts: &[Statement]) -> bool {
    let Some(last) = stmts.last() else {
        return false;
    };
    stmt_ends_with_return(last)
}

fn stmt_ends_with_return(stmt: &Statement) -> bool {
    match stmt {
        Statement::Procedural(ProceduralStatement::Return(_)) => true,
        Statement::Procedural(ProceduralStatement::BeginEnd(inner)) => ends_with_return(inner),
        Statement::Procedural(ProceduralStatement::If(if_stmt)) => {
            ends_with_return(&if_stmt.then_body)
                && if_stmt
                    .else_body
                    .as_deref()
                    .is_some_and(ends_with_return)
        }
        _ => false,
    }
}

/// Validates SQL Server compile-time rules for `CREATE FUNCTION`.
pub(crate) fn validate_create_function_spec(stmt: &CreateFunctionStmt) -> Result<(), DbError> {
    match &stmt.body {
        FunctionBody::Scalar(stmts) => {
            validate_udf_stmts(stmts, false)?;
            if !ends_with_return(stmts) {
                return Err(custom_err(
                    16,
                    455,
                    "The last statement included within a function must be a return statement.",
                ));
            }
        }
        FunctionBody::MultiStatementTable {
            table_var,
            columns,
            constraints,
            body,
        } => {
            validate_table_columns_and_constraints(table_var, columns, constraints)?;
            validate_udf_stmts(body, true)?;
        }
        FunctionBody::InlineTable(sel) => {
            if select_uses_temp_table(sel) {
                return Err(custom_err(
                    16,
                    4508,
                    "Views or functions are not allowed on temporary tables. Table names that begin with '#' denote temporary tables.",
                ));
            }
        }
        FunctionBody::InlineTableWithCte(cte) => {
            if let Statement::Dml(DmlStatement::Select(sel)) = cte.body.as_ref() {
                if select_uses_temp_table(sel) {
                    return Err(custom_err(
                        16,
                        4508,
                        "Views or functions are not allowed on temporary tables. Table names that begin with '#' denote temporary tables.",
                    ));
                }
            }
        }
        FunctionBody::ScalarReturn(_) => {}
    }
    Ok(())
}

fn expr_contains_nested_aggregate(expr: &Expr) -> bool {
    match expr {
        Expr::FunctionCall { name, args, .. } => {
            if crate::executor::aggregates::is_aggregate_function(name) {
                return true;
            }
            args.iter().any(expr_contains_nested_aggregate)
        }
        Expr::Binary { left, right, .. } => {
            expr_contains_nested_aggregate(left) || expr_contains_nested_aggregate(right)
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull(expr)
        | Expr::IsNotNull(expr)
        | Expr::Cast { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::TryConvert { expr, .. } => expr_contains_nested_aggregate(expr),
        Expr::Between {
            expr, low, high, ..
        } => {
            expr_contains_nested_aggregate(expr)
                || expr_contains_nested_aggregate(low)
                || expr_contains_nested_aggregate(high)
        }
        Expr::InList { expr, list, .. } => {
            expr_contains_nested_aggregate(expr) || list.iter().any(expr_contains_nested_aggregate)
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            expr_contains_nested_aggregate(expr)
                || expr_contains_nested_aggregate(pattern)
                || escape
                    .as_deref()
                    .is_some_and(expr_contains_nested_aggregate)
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            operand
                .as_deref()
                .is_some_and(expr_contains_nested_aggregate)
                || when_clauses.iter().any(|wc| {
                    expr_contains_nested_aggregate(&wc.condition)
                        || expr_contains_nested_aggregate(&wc.result)
                })
                || else_result
                    .as_deref()
                    .is_some_and(expr_contains_nested_aggregate)
        }
        _ => false,
    }
}

fn expr_col_bare_name(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Identifier(s) if !s.starts_with('@') => Some(s.as_str()),
        Expr::QualifiedIdentifier(parts) => parts.last().map(String::as_str),
        _ => None,
    }
}

fn expr_matches_group_by(expr: &Expr, group_by: &[Expr]) -> bool {
    if group_by.iter().any(|gb| gb == expr) {
        return true;
    }
    if let Some(bare) = expr_col_bare_name(expr) {
        return group_by
            .iter()
            .any(|gb| expr_col_bare_name(gb).is_some_and(|gb_bare| gb_bare.eq_ignore_ascii_case(bare)));
    }
    false
}

fn is_datepart_unit_first_arg(fn_name: &str) -> bool {
    matches!(
        fn_name.to_ascii_uppercase().as_str(),
        "DATEPART" | "DATEDIFF" | "DATEDIFF_BIG" | "DATEADD" | "DATENAME" | "DATETRUNC" | "DATE_BUCKET"
    )
}

fn shape_has_col(shape: &[crate::executor::model::ContextTable], expr: &Expr) -> bool {
    match expr {
        Expr::Identifier(col) if !col.starts_with('@') => shape.iter().any(|ct| {
            ct.table
                .columns
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(col))
        }),
        Expr::QualifiedIdentifier(parts) if parts.len() >= 2 => {
            let tbl = &parts[parts.len() - 2];
            let col = &parts[parts.len() - 1];
            shape.iter().any(|ct| {
                (ct.alias.eq_ignore_ascii_case(tbl) || ct.table.name.eq_ignore_ascii_case(tbl))
                    && ct
                        .table
                        .columns
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(col))
            })
        }
        _ => false,
    }
}

fn is_outer_correlated_ref(
    expr: &Expr,
    inner_shape: Option<&[crate::executor::model::ContextTable]>,
    outer_stack: &[crate::executor::model::JoinedRow],
) -> bool {
    if outer_stack.is_empty() {
        return false;
    }
    if inner_shape.is_some_and(|s| shape_has_col(s, expr)) {
        return false;
    }
    outer_stack.iter().rev().any(|outer| shape_has_col(outer, expr))
}

fn validate_grouped_expr(
    expr: &Expr,
    group_by: &[Expr],
    inner_shape: Option<&[crate::executor::model::ContextTable]>,
    outer_stack: &[crate::executor::model::JoinedRow],
) -> Result<(), DbError> {
    if expr_matches_group_by(expr, group_by) {
        return Ok(());
    }
    match expr {
        Expr::FunctionCall { name, args, .. } => {
            if crate::executor::aggregates::is_aggregate_function(name) {
                if args.iter().any(expr_contains_nested_aggregate) {
                    return Err(custom_err(
                        15,
                        130,
                        "Cannot perform an aggregate function on an expression containing an aggregate or a subquery.",
                    ));
                }
                return Ok(());
            }
            let skip_first = is_datepart_unit_first_arg(name);
            for (idx, arg) in args.iter().enumerate() {
                if skip_first && idx == 0 {
                    continue;
                }
                validate_grouped_expr(arg, group_by, inner_shape, outer_stack)?;
            }
            Ok(())
        }
        Expr::Identifier(col) if !col.starts_with('@') => {
            if is_outer_correlated_ref(expr, inner_shape, outer_stack) {
                return Ok(());
            }
            Err(custom_err(
                16,
                8120,
                format!(
                    "Column '{col}' is invalid in the select list because it is not contained in either an aggregate function or the GROUP BY clause."
                ),
            ))
        }
        Expr::QualifiedIdentifier(parts) => {
            if is_outer_correlated_ref(expr, inner_shape, outer_stack) {
                return Ok(());
            }
            let col = parts.join(".");
            Err(custom_err(
                16,
                8120,
                format!(
                    "Column '{col}' is invalid in the select list because it is not contained in either an aggregate function or the GROUP BY clause."
                ),
            ))
        }
        Expr::Binary { left, right, .. } => {
            validate_grouped_expr(left, group_by, inner_shape, outer_stack)?;
            validate_grouped_expr(right, group_by, inner_shape, outer_stack)
        }
        Expr::Unary { expr, .. }
        | Expr::IsNull(expr)
        | Expr::IsNotNull(expr)
        | Expr::Cast { expr, .. }
        | Expr::TryCast { expr, .. }
        | Expr::Convert { expr, .. }
        | Expr::TryConvert { expr, .. } => {
            validate_grouped_expr(expr, group_by, inner_shape, outer_stack)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            validate_grouped_expr(expr, group_by, inner_shape, outer_stack)?;
            validate_grouped_expr(low, group_by, inner_shape, outer_stack)?;
            validate_grouped_expr(high, group_by, inner_shape, outer_stack)
        }
        Expr::InList { expr, list, .. } => {
            validate_grouped_expr(expr, group_by, inner_shape, outer_stack)?;
            for item in list {
                validate_grouped_expr(item, group_by, inner_shape, outer_stack)?;
            }
            Ok(())
        }
        Expr::Like {
            expr,
            pattern,
            escape,
            ..
        } => {
            validate_grouped_expr(expr, group_by, inner_shape, outer_stack)?;
            validate_grouped_expr(pattern, group_by, inner_shape, outer_stack)?;
            if let Some(esc) = escape.as_deref() {
                validate_grouped_expr(esc, group_by, inner_shape, outer_stack)?;
            }
            Ok(())
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            if let Some(op) = operand.as_deref() {
                validate_grouped_expr(op, group_by, inner_shape, outer_stack)?;
            }
            for wc in when_clauses {
                validate_grouped_expr(&wc.condition, group_by, inner_shape, outer_stack)?;
                validate_grouped_expr(&wc.result, group_by, inner_shape, outer_stack)?;
            }
            if let Some(el) = else_result.as_deref() {
                validate_grouped_expr(el, group_by, inner_shape, outer_stack)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Validates SQL Server Error 4151: the first argument to `NULLIF` cannot be an untyped `NULL`
/// literal, even when the query returns zero rows.
pub(crate) fn validate_nullif_expr(expr: &Expr) -> Result<(), DbError> {
    match expr {
        Expr::FunctionCall { name, args, .. } => {
            if name.eq_ignore_ascii_case("NULLIF")
                && args.first().is_some_and(|a| matches!(a, Expr::Null))
            {
                return Err(custom_err(
                    16,
                    4151,
                    "The type of the first argument to NULLIF cannot be the NULL constant because the type of the first argument has to be known.",
                ));
            }
            for a in args {
                validate_nullif_expr(a)?;
            }
            Ok(())
        }
        Expr::Binary { left, right, .. } => {
            validate_nullif_expr(left)?;
            validate_nullif_expr(right)
        }
        Expr::Unary { expr: inner, .. }
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::Cast { expr: inner, .. }
        | Expr::TryCast { expr: inner, .. }
        | Expr::Convert { expr: inner, .. }
        | Expr::TryConvert { expr: inner, .. } => validate_nullif_expr(inner),
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            validate_nullif_expr(inner)?;
            validate_nullif_expr(low)?;
            validate_nullif_expr(high)
        }
        Expr::InList {
            expr: inner, list, ..
        } => {
            validate_nullif_expr(inner)?;
            for item in list {
                validate_nullif_expr(item)?;
            }
            Ok(())
        }
        Expr::Case {
            operand,
            when_clauses,
            else_result,
        } => {
            if let Some(op) = operand.as_deref() {
                validate_nullif_expr(op)?;
            }
            for wc in when_clauses {
                validate_nullif_expr(&wc.condition)?;
                validate_nullif_expr(&wc.result)?;
            }
            if let Some(el) = else_result.as_deref() {
                validate_nullif_expr(el)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Validates SQL Server GROUP BY / aggregate nesting rules (Msg 130 & Msg 8120).
/// Correlated outer-scope references (present in `outer_stack` and absent from `inner_shape`)
/// are treated as constant across the inner group, matching SQL Server.
pub(crate) fn validate_grouped_query(
    projection: &[SelectItem],
    group_by: &[Expr],
    having: Option<&Expr>,
    inner_shape: Option<&[crate::executor::model::ContextTable]>,
    outer_stack: &[crate::executor::model::JoinedRow],
) -> Result<(), DbError> {
    for item in projection {
        validate_grouped_expr(&item.expr, group_by, inner_shape, outer_stack)?;
    }
    if let Some(h) = having {
        validate_grouped_expr(h, group_by, inner_shape, outer_stack)?;
    }
    Ok(())
}

fn collect_and_check_declares(
    stmts: &[Statement],
    seen: &mut HashSet<String>,
) -> Result<(), DbError> {
    for stmt in stmts {
        match stmt {
            Statement::Procedural(ProceduralStatement::Declare(decl)) => {
                let norm = decl.name.trim_start_matches('@').to_ascii_lowercase();
                if !seen.insert(norm) {
                    return Err(custom_err(
                        15,
                        134,
                        format!(
                            "The variable name '{}' has already been declared. Variable names must be unique within a query batch or stored procedure.",
                            decl.name
                        ),
                    ));
                }
            }
            Statement::Procedural(ProceduralStatement::DeclareTableVar(tv)) => {
                let norm = tv.name.trim_start_matches('@').to_ascii_lowercase();
                if !seen.insert(norm) {
                    return Err(custom_err(
                        15,
                        134,
                        format!(
                            "The variable name '{}' has already been declared. Variable names must be unique within a query batch or stored procedure.",
                            tv.name
                        ),
                    ));
                }
            }
            Statement::Procedural(ProceduralStatement::BeginEnd(inner)) => {
                collect_and_check_declares(inner, seen)?;
            }
            Statement::Procedural(ProceduralStatement::If(if_stmt)) => {
                collect_and_check_declares(&if_stmt.then_body, seen)?;
                if let Some(ref eb) = if_stmt.else_body {
                    collect_and_check_declares(eb, seen)?;
                }
            }
            Statement::Procedural(ProceduralStatement::While(while_stmt)) => {
                collect_and_check_declares(&while_stmt.body, seen)?;
            }
            Statement::Procedural(ProceduralStatement::TryCatch(tc)) => {
                collect_and_check_declares(&tc.try_body, seen)?;
                collect_and_check_declares(&tc.catch_body, seen)?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// Rejects duplicate `DECLARE @var` / `DECLARE @t TABLE` within the same batch or routine scope (Msg 134).
pub(crate) fn validate_no_duplicate_declares(
    stmts: &[Statement],
    initial_params: &[crate::ast::RoutineParam],
) -> Result<(), DbError> {
    let mut seen: HashSet<String> = initial_params
        .iter()
        .map(|p| p.name.trim_start_matches('@').to_ascii_lowercase())
        .collect();
    collect_and_check_declares(stmts, &mut seen)
}

mod dcl_declare;
pub mod expressions;
mod set_dispatch;
pub mod statements;

use dcl_declare::{is_to_token, parse_dcl_permission_stmt, parse_declare_dispatch};
use set_dispatch::parse_set_dispatch;

use crate::parser::ast::*;
use crate::parser::error::{Expected, ParseResult};
use crate::parser::parse::expressions::parse_expr;
use crate::parser::state::Parser;
use crate::parser::token::Keyword;

pub use crate::parser::parse::expressions::{parse_comma_list, parse_data_type};
pub use crate::parser::parse::statements::alter::parse_alter;
pub use crate::parser::parse::statements::ddl::{
    parse_create, parse_create_index, parse_create_schema, parse_create_sequence,
    parse_create_type, parse_table_body,
};
pub use crate::parser::parse::statements::dml::{
    parse_bulk_insert, parse_delete, parse_insert_dispatch, parse_merge, parse_update,
};
pub use crate::parser::parse::statements::drop::parse_drop;
pub use crate::parser::parse::statements::other::{
    parse_begin_end, parse_declare, parse_exec_dispatch, parse_if, parse_set, parse_try_catch,
};
pub use crate::parser::parse::statements::query::{
    parse_multipart_name as multipart_name, parse_select,
};

pub fn parse_batch(parser: &mut Parser) -> ParseResult<Vec<Statement>> {
    let mut statements = Vec::new();
    while !parser.is_empty() {
        while matches!(parser.peek(), Some(Token::Semicolon)) {
            let _ = parser.next();
        }
        if parser.is_empty() {
            break;
        }
        if matches!(parser.peek(), Some(Token::Go)) {
            let _ = parser.next();
            continue;
        }
        // In T-SQL, the first statement of a batch may invoke a stored procedure without EXEC.
        let saved = parser.save();
        match parse_statement(parser) {
            Ok(stmt) => statements.push(stmt),
            Err(err) => {
                if statements.is_empty() {
                    parser.restore(saved);
                    if matches!(parser.peek(), Some(Token::Identifier(_))) {
                        if let Ok(stmt) = parse_exec_dispatch(parser) {
                            statements.push(stmt);
                            continue;
                        }
                        parser.restore(saved);
                    }
                }
                return Err(err);
            }
        }
    }
    Ok(statements)
}

pub fn parse_statement(parser: &mut Parser) -> ParseResult<Statement> {
    parser.enter_recursion()?;
    let res = parse_statement_inner(parser);
    parser.leave_recursion();
    res
}

fn parse_statement_inner(parser: &mut Parser) -> ParseResult<Statement> {
    // Label definition: `<label>:` (must not be a `::` scope qualifier)
    if matches!(parser.peek_at(1), Some(Token::Colon))
        && !matches!(parser.peek_at(2), Some(Token::Colon))
    {
        match parser.peek() {
            Some(Token::Identifier(id)) => {
                let label = id.clone();
                let _ = parser.next();
                let _ = parser.next();
                return Ok(Statement::Procedural(ProceduralStatement::Label(label)));
            }
            Some(Token::Keyword(k)) => {
                let label = k.as_sql().to_string();
                let _ = parser.next();
                let _ = parser.next();
                return Ok(Statement::Procedural(ProceduralStatement::Label(label)));
            }
            _ => {}
        }
    }

    if parser.at_keyword(Keyword::With) {
        let _ = parser.next();
        let ctes = parse_comma_list(parser, parse_cte_def)?;
        let body = parse_statement(parser)?;
        return Ok(Statement::WithCte {
            ctes,
            body: Box::new(body),
        });
    }

    if matches!(parser.peek(), Some(Token::LParen)) {
        let s = parse_select(parser)?;
        return Ok(Statement::Dml(DmlStatement::Select(Box::new(s))));
    }

    match parser.peek() {
        Some(Token::Keyword(k)) => match *k {
            Keyword::Select => {
                let start_pos = parser.save();
                let s = parse_select(parser)?;
                match try_select_assign(&s) {
                    Ok(Some(assigns)) => Ok(Statement::Dml(DmlStatement::SelectAssign(Box::new(
                        SelectAssignStmt {
                            assignments: assigns,
                            from: s.from,
                            joins: s.joins,
                            applies: s.applies,
                            selection: s.selection,
                            order_by: s.order_by,
                            top: s.top,
                            max_recursion: s.extra.as_deref().and_then(|e| e.max_recursion),
                        },
                    )))),
                    Ok(None) => Ok(Statement::Dml(DmlStatement::Select(Box::new(s)))),
                    Err(msg) => Err(crate::parser::error::ParseError::new(start_pos)
                        .expected(Expected::Message(msg))),
                }
            }
            Keyword::Insert => {
                let _ = parser.next();
                Ok(Statement::Dml(parse_insert_dispatch(parser)?))
            }
            Keyword::Update => {
                let _ = parser.next();
                if matches!(parser.peek(), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("STATISTICS"))
                    || matches!(parser.peek(), Some(Token::Keyword(k)) if k.as_sql().eq_ignore_ascii_case("STATISTICS"))
                {
                    let _ = parser.next();
                    let _ = multipart_name(parser)?;
                    // Optional index name or parenthesized list of statistics names
                    if matches!(parser.peek(), Some(Token::LParen)) {
                        let _ = parser.next();
                        let _ = parse_comma_list(parser, |p| match p.next() {
                            Some(Token::Identifier(_)) | Some(Token::Keyword(_)) => Ok(()),
                            _ => p.backtrack(Expected::Description("statistics name")),
                        })?;
                        parser.expect_rparen()?;
                    } else if matches!(parser.peek(), Some(Token::Identifier(_))) {
                        let _ = parser.next();
                    }
                    // Optional WITH FULLSCAN / SAMPLE N PERCENT / etc.
                    if parser.at_keyword(Keyword::With) {
                        let _ = parser.next();
                        while let Some(tok) = parser.peek() {
                            if matches!(
                                tok,
                                Token::Semicolon
                                    | Token::Go
                                    | Token::Keyword(
                                        Keyword::Select
                                            | Keyword::Insert
                                            | Keyword::Update
                                            | Keyword::Delete
                                            | Keyword::Declare
                                            | Keyword::Set
                                            | Keyword::If
                                            | Keyword::Else
                                            | Keyword::End
                                            | Keyword::Begin
                                            | Keyword::Return
                                            | Keyword::Exec
                                            | Keyword::Execute
                                            | Keyword::Create
                                            | Keyword::Drop
                                            | Keyword::Alter
                                            | Keyword::While
                                            | Keyword::Merge
                                            | Keyword::With
                                    )
                            ) {
                                break;
                            }
                            let _ = parser.next();
                        }
                    }
                    return Ok(Statement::Procedural(ProceduralStatement::BeginEnd(
                        Vec::new(),
                    )));
                }
                Ok(Statement::Dml(DmlStatement::Update(Box::new(
                    parse_update(parser)?,
                ))))
            }
            Keyword::Delete => {
                let _ = parser.next();
                Ok(Statement::Dml(DmlStatement::Delete(Box::new(
                    parse_delete(parser)?,
                ))))
            }
            Keyword::Create => {
                let _ = parser.next();
                if parser.at_keyword(Keyword::Or) {
                    let saved = parser.save();
                    let _ = parser.next();
                    if parser.at_keyword(Keyword::Alter) {
                        let _ = parser.next();
                        let mut stmt = parse_create(parser)?;
                        match &mut stmt {
                            CreateStmt::Procedure { or_alter, .. }
                            | CreateStmt::View { or_alter, .. }
                            | CreateStmt::Function { or_alter, .. }
                            | CreateStmt::Trigger { or_alter, .. } => {
                                *or_alter = true;
                            }
                            _ => {}
                        }
                        return Ok(Statement::Ddl(Box::new(DdlStatement::Create(Box::new(
                            stmt,
                        )))));
                    }
                    parser.restore(saved);
                }
                if parser.at_keyword(Keyword::Unique) {
                    let _ = parser.next();
                    let mut is_clustered = false;
                    if parser.at_keyword(Keyword::Clustered) {
                        let _ = parser.next();
                        is_clustered = true;
                    } else if parser.at_keyword(Keyword::Nonclustered) {
                        let _ = parser.next();
                        is_clustered = false;
                    }
                    parser.expect_keyword(Keyword::Index)?;
                    return Ok(Statement::Ddl(Box::new(DdlStatement::CreateIndex(
                        Box::new(parse_create_index(parser, true, is_clustered)?),
                    ))));
                }
                if parser.at_keyword(Keyword::Clustered) {
                    let _ = parser.next();
                    parser.expect_keyword(Keyword::Index)?;
                    return Ok(Statement::Ddl(Box::new(DdlStatement::CreateIndex(
                        Box::new(parse_create_index(parser, false, true)?),
                    ))));
                }
                if parser.at_keyword(Keyword::Nonclustered) {
                    let _ = parser.next();
                    parser.expect_keyword(Keyword::Index)?;
                    return Ok(Statement::Ddl(Box::new(DdlStatement::CreateIndex(
                        Box::new(parse_create_index(parser, false, false)?),
                    ))));
                }
                if parser.at_keyword(Keyword::Index) {
                    let _ = parser.next();
                    return Ok(Statement::Ddl(Box::new(DdlStatement::CreateIndex(
                        Box::new(parse_create_index(parser, false, false)?),
                    ))));
                }
                if parser.at_keyword(Keyword::Type) {
                    let _ = parser.next();
                    return parse_create_type(parser);
                }
                if parser.at_keyword(Keyword::Database) {
                    let _ = parser.next();
                    let db_name = match parser.next() {
                        Some(Token::Identifier(id)) => id.clone(),
                        Some(Token::Keyword(k)) => k.as_sql().to_string(),
                        _ => return parser.backtrack(Expected::Description("database name")),
                    };
                    let mut clone_from: Option<String> = None;
                    let mut as_snapshot = false;
                    // Scan tail for optional `AS CLONE OF <src>` or `AS SNAPSHOT OF <src>`
                    // (including SQL Server file specs `ON ( NAME = ..., FILENAME = ... ) AS SNAPSHOT OF <src>`).
                    while let Some(tok) = parser.peek() {
                        if matches!(tok, Token::Semicolon) {
                            break;
                        }
                        if matches!(
                            tok,
                            Token::Keyword(
                                Keyword::Create
                                    | Keyword::Alter
                                    | Keyword::Drop
                                    | Keyword::Select
                                    | Keyword::Insert
                                    | Keyword::Update
                                    | Keyword::Delete
                                    | Keyword::Use
                                    | Keyword::Declare
                                    | Keyword::Set
                                    | Keyword::Exec
                                    | Keyword::Execute
                                    | Keyword::Begin
                                    | Keyword::End
                                    | Keyword::If
                                    | Keyword::Go
                            )
                        ) {
                            break;
                        }
                        if matches!(tok, Token::Keyword(Keyword::As)) {
                            let _ = parser.next();
                            let kind_is_snapshot = match parser.peek() {
                                Some(Token::Keyword(Keyword::Snapshot)) => {
                                    let _ = parser.next();
                                    Some(true)
                                }
                                Some(Token::Identifier(id))
                                    if id.eq_ignore_ascii_case("SNAPSHOT") =>
                                {
                                    let _ = parser.next();
                                    Some(true)
                                }
                                Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("CLONE") => {
                                    let _ = parser.next();
                                    Some(false)
                                }
                                _ => None,
                            };
                            if let Some(is_snap) = kind_is_snapshot {
                                if matches!(parser.peek(), Some(Token::Keyword(Keyword::Of)))
                                    || matches!(parser.peek(), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("OF"))
                                {
                                    let _ = parser.next();
                                }
                                match parser.next() {
                                    Some(Token::Identifier(src)) => {
                                        clone_from = Some(src.clone());
                                        as_snapshot = is_snap;
                                    }
                                    Some(Token::Keyword(k)) => {
                                        clone_from = Some(k.as_sql().to_string());
                                        as_snapshot = is_snap;
                                    }
                                    _ => {}
                                }
                            }
                            continue;
                        }
                        let _ = parser.next();
                    }
                    return Ok(Statement::Ddl(Box::new(DdlStatement::CatalogMetadata(
                        Box::new(crate::ast::CatalogMetadataAction::CreateDatabase {
                            name: db_name,
                            clone_from,
                            as_snapshot,
                        }),
                    ))));
                }
                if parser.at_keyword(Keyword::Column) {
                    let _ = parser.next();
                    return statements::column_encryption::parse_create_column_key(parser);
                }
                if parser.at_keyword(Keyword::Schema) {
                    let _ = parser.next();
                    return parse_create_schema(parser);
                }
                if parser.at_keyword(Keyword::Synonym) {
                    let _ = parser.next();
                    let name = multipart_name(parser)?;
                    parser.expect_keyword(Keyword::For)?;
                    let base_object = multipart_name(parser)?;
                    return Ok(Statement::Ddl(Box::new(DdlStatement::CreateSynonym {
                        name,
                        base_object,
                    })));
                }
                if parser.at_keyword(Keyword::Sequence) {
                    let _ = parser.next();
                    return parse_create_sequence(parser);
                }
                if parser.at_keyword(Keyword::User) {
                    let _ = parser.next();
                    let name = match parser.next() {
                        Some(Token::Identifier(id)) => id.clone(),
                        Some(Token::Keyword(k)) => k.as_sql().to_string(),
                        _ => return parser.backtrack(Expected::Description("user name")),
                    };
                    let mut default_schema = None;
                    // Consume optional FOR/FROM LOGIN <x> | WITHOUT LOGIN and WITH DEFAULT_SCHEMA = <schema>
                    while !parser.is_empty()
                        && !matches!(parser.peek(), Some(Token::Semicolon) | Some(Token::Go))
                    {
                        if matches!(
                            parser.peek(),
                            Some(Token::Keyword(
                                Keyword::Create
                                    | Keyword::Alter
                                    | Keyword::Drop
                                    | Keyword::Select
                                    | Keyword::Insert
                                    | Keyword::Update
                                    | Keyword::Delete
                                    | Keyword::Declare
                                    | Keyword::Set
                                    | Keyword::Exec
                                    | Keyword::Execute
                            ))
                        ) {
                            break;
                        }
                        if matches!(parser.peek(), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("DEFAULT_SCHEMA"))
                        {
                            let _ = parser.next();
                            if matches!(parser.peek(), Some(Token::Operator(op)) if op == "=") {
                                let _ = parser.next();
                                match parser.next() {
                                    Some(Token::Identifier(s)) => default_schema = Some(s.clone()),
                                    Some(Token::Keyword(k)) => {
                                        default_schema = Some(k.as_sql().to_string())
                                    }
                                    _ => {}
                                }
                            }
                        } else {
                            let _ = parser.next();
                        }
                    }
                    return Ok(Statement::Ddl(Box::new(DdlStatement::CatalogMetadata(
                        Box::new(crate::ast::CatalogMetadataAction::CreateUser {
                            name,
                            default_schema,
                        }),
                    ))));
                }
                if matches!(parser.peek(), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("SECURITY"))
                    && matches!(parser.peek_at(1), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("POLICY"))
                {
                    let _ = parser.next(); // SECURITY
                    let _ = parser.next(); // POLICY
                    return statements::security_policy::parse_create_security_policy(parser);
                }
                if matches!(parser.peek(), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("ROLE"))
                {
                    let _ = parser.next();
                    let name = match parser.next() {
                        Some(Token::Identifier(id)) => id.clone(),
                        Some(Token::Keyword(k)) => k.as_sql().to_string(),
                        _ => return parser.backtrack(Expected::Description("role name")),
                    };
                    statements::alter::skip_ddl_tail(parser);
                    return Ok(Statement::Ddl(Box::new(DdlStatement::CatalogMetadata(
                        Box::new(crate::ast::CatalogMetadataAction::CreateRole { name }),
                    ))));
                }
                if parser.at_keyword(Keyword::Partition) {
                    let _ = parser.next();
                    if parser.at_keyword(Keyword::Function) {
                        let _ = parser.next();
                        let name = match parser.next() {
                            Some(Token::Identifier(id)) => id.clone(),
                            Some(Token::Keyword(k)) => k.as_sql().to_string(),
                            _ => {
                                return parser
                                    .backtrack(Expected::Description("partition function name"))
                            }
                        };
                        parser.expect_lparen()?;
                        let parsed_dt = expressions::parse_data_type(parser)?;
                        parser.expect_rparen()?;
                        let data_type = crate::parser::lower::common::lower_data_type(parsed_dt)
                            .unwrap_or(crate::ast::DataTypeSpec::Int);
                        let _ = parser.at_keyword(Keyword::As).then(|| parser.next());
                        let _ = parser.at_keyword(Keyword::Range).then(|| parser.next());
                        let mut range_right = false;
                        if parser.at_keyword(Keyword::Right) {
                            let _ = parser.next();
                            range_right = true;
                        } else if parser.at_keyword(Keyword::Left) {
                            let _ = parser.next();
                            range_right = false;
                        }
                        let mut boundary_values = Vec::new();
                        if parser.at_keyword(Keyword::For) {
                            let _ = parser.next();
                            if parser.at_keyword(Keyword::Values) {
                                let _ = parser.next();
                            }
                            if matches!(parser.peek(), Some(Token::LParen)) {
                                let _ = parser.next();
                                while !parser.is_empty()
                                    && !matches!(parser.peek(), Some(Token::RParen))
                                {
                                    let mut val_text = String::new();
                                    let mut depth = 0usize;
                                    while let Some(tok) = parser.peek() {
                                        if depth == 0 && matches!(tok, Token::Comma | Token::RParen)
                                        {
                                            break;
                                        }
                                        match parser.next() {
                                            Some(Token::LParen) => {
                                                depth += 1;
                                                val_text.push('(');
                                            }
                                            Some(Token::RParen) => {
                                                depth = depth.saturating_sub(1);
                                                val_text.push(')');
                                            }
                                            Some(Token::String(s)) | Some(Token::NString(s)) => {
                                                val_text.push_str(s);
                                            }
                                            Some(Token::Number { raw, .. }) => {
                                                val_text.push_str(raw);
                                            }
                                            Some(Token::Operator(op)) => val_text.push_str(op),
                                            Some(Token::Identifier(id)) => val_text.push_str(id),
                                            Some(Token::Keyword(k)) => {
                                                val_text.push_str(k.as_sql())
                                            }
                                            _ => {}
                                        }
                                    }
                                    if !val_text.trim().is_empty() {
                                        boundary_values.push(val_text.trim().to_string());
                                    }
                                    if matches!(parser.peek(), Some(Token::Comma)) {
                                        let _ = parser.next();
                                    }
                                }
                                let _ = parser.expect_rparen();
                            }
                        }
                        return Ok(Statement::Ddl(Box::new(DdlStatement::CatalogMetadata(
                            Box::new(crate::ast::CatalogMetadataAction::CreatePartitionFunction {
                                name,
                                data_type,
                                range_right,
                                boundary_values,
                            }),
                        ))));
                    } else if matches!(parser.peek(), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("SCHEME"))
                    {
                        let _ = parser.next();
                        let name = match parser.next() {
                            Some(Token::Identifier(id)) => id.clone(),
                            Some(Token::Keyword(k)) => k.as_sql().to_string(),
                            _ => {
                                return parser
                                    .backtrack(Expected::Description("partition scheme name"))
                            }
                        };
                        let _ = parser.at_keyword(Keyword::As).then(|| parser.next());
                        let _ = parser.at_keyword(Keyword::Partition).then(|| parser.next());
                        let function_name = match parser.next() {
                            Some(Token::Identifier(id)) => id.clone(),
                            Some(Token::Keyword(k)) => k.as_sql().to_string(),
                            _ => {
                                return parser
                                    .backtrack(Expected::Description("partition function name"))
                            }
                        };
                        let all_to = if parser.at_keyword(Keyword::All) {
                            let _ = parser.next();
                            true
                        } else {
                            false
                        };
                        if is_to_token(parser.peek()) {
                            let _ = parser.next();
                        }
                        let mut filegroups = Vec::new();
                        if matches!(parser.peek(), Some(Token::LParen)) {
                            let _ = parser.next();
                            while !parser.is_empty()
                                && !matches!(parser.peek(), Some(Token::RParen))
                            {
                                match parser.next() {
                                    Some(Token::Identifier(fg)) => filegroups.push(fg.clone()),
                                    Some(Token::Keyword(k)) => {
                                        filegroups.push(k.as_sql().to_string())
                                    }
                                    Some(Token::Comma) => {}
                                    _ => {}
                                }
                            }
                            let _ = parser.expect_rparen();
                        }
                        return Ok(Statement::Ddl(Box::new(DdlStatement::CatalogMetadata(
                            Box::new(crate::ast::CatalogMetadataAction::CreatePartitionScheme {
                                name,
                                function_name,
                                all_to,
                                filegroups,
                            }),
                        ))));
                    }
                    statements::alter::skip_ddl_tail(parser);
                    return Ok(Statement::Procedural(ProceduralStatement::BeginEnd(
                        Vec::new(),
                    )));
                }
                if parser.at_keyword(Keyword::Statistics)
                    || parser.at_keyword(Keyword::Column)
                    || matches!(
                        parser.peek(),
                        Some(Token::Identifier(id))
                            if id.eq_ignore_ascii_case("LOGIN")
                                || id.eq_ignore_ascii_case("FULLTEXT")
                                || id.eq_ignore_ascii_case("MASTER")
                                || id.eq_ignore_ascii_case("CERTIFICATE")
                                || id.eq_ignore_ascii_case("SYMMETRIC")
                                || id.eq_ignore_ascii_case("ASYMMETRIC")
                                || id.eq_ignore_ascii_case("SECURITY")
                                || id.eq_ignore_ascii_case("XML")
                    )
                {
                    let _ = parser.next();
                    statements::alter::skip_ddl_tail(parser);
                    return Ok(Statement::Procedural(ProceduralStatement::BeginEnd(
                        Vec::new(),
                    )));
                }
                Ok(Statement::Ddl(Box::new(DdlStatement::Create(Box::new(
                    parse_create(parser)?,
                )))))
            }
            Keyword::Drop => {
                let _ = parser.next();
                if parser.at_keyword(Keyword::Synonym) {
                    let _ = parser.next();
                    let name = multipart_name(parser)?;
                    return Ok(Statement::Ddl(Box::new(DdlStatement::DropSynonym(name))));
                }
                if parser.at_keyword(Keyword::Sequence) {
                    let _ = parser.next();
                    let name = multipart_name(parser)?;
                    return Ok(Statement::Ddl(Box::new(DdlStatement::DropSequence(name))));
                }
                parse_drop(parser)
            }
            Keyword::Truncate => {
                let _ = parser.next();
                parser.expect_keyword(Keyword::Table)?;
                let table = multipart_name(parser)?;
                Ok(Statement::Ddl(Box::new(DdlStatement::TruncateTable(table))))
            }
            Keyword::Alter => {
                let _ = parser.next();
                parse_alter(parser)
            }
            Keyword::Declare => {
                let _ = parser.next();
                parse_declare_dispatch(parser)
            }
            Keyword::Merge => {
                let _ = parser.next();
                Ok(Statement::Dml(DmlStatement::Merge(Box::new(parse_merge(
                    parser,
                )?))))
            }
            Keyword::Bulk => {
                let _ = parser.next();
                parser.expect_keyword(Keyword::Insert)?;
                Ok(Statement::Dml(DmlStatement::BulkInsert(Box::new(
                    parse_bulk_insert(parser)?,
                ))))
            }
            Keyword::Set => {
                let _ = parser.next();
                if parser.at_keyword(Keyword::ContextInfo) {
                    let _ = parser.next();
                    let expr = parse_expr(parser)?;
                    Ok(Statement::Session(SessionStatement::SetContextInfo(expr)))
                } else {
                    parse_set_dispatch(parser)
                }
            }
            Keyword::Use => {
                let _ = parser.next();
                let database = parse_use_database_name(parser)?;
                Ok(Statement::Session(SessionStatement::UseDatabase(database)))
            }
            Keyword::If => {
                let _ = parser.next();
                Ok(parse_if(parser)?)
            }
            Keyword::While => {
                let _ = parser.next();
                let condition = parse_expr(parser)?;
                let stmt = parse_statement(parser)?;
                Ok(Statement::Procedural(ProceduralStatement::While {
                    condition,
                    stmt: Box::new(stmt),
                }))
            }
            Keyword::Exec | Keyword::Execute => {
                let _ = parser.next();
                Ok(parse_exec_dispatch(parser)?)
            }
            Keyword::Print => {
                let _ = parser.next();
                Ok(Statement::Procedural(ProceduralStatement::Print(
                    parse_expr(parser)?,
                )))
            }
            Keyword::RaiseError => {
                let _ = parser.next();
                parser.expect_lparen()?;
                let message = parse_expr(parser)?;
                parser.expect_comma()?;
                let severity = parse_expr(parser)?;
                parser.expect_comma()?;
                let state = parse_expr(parser)?;
                let mut args = Vec::new();
                while matches!(parser.peek(), Some(Token::Comma)) {
                    let _ = parser.next();
                    args.push(parse_expr(parser)?);
                }
                parser.expect_rparen()?;
                // Optional WITH NOWAIT | LOG | SETERROR (comma-separated)
                if parser.at_keyword(Keyword::With) {
                    let _ = parser.next();
                    loop {
                        match parser.peek() {
                            Some(Token::Identifier(id))
                                if id.eq_ignore_ascii_case("NOWAIT")
                                    || id.eq_ignore_ascii_case("LOG")
                                    || id.eq_ignore_ascii_case("SETERROR") =>
                            {
                                let _ = parser.next();
                            }
                            Some(Token::Keyword(k))
                                if k.as_sql().eq_ignore_ascii_case("NOWAIT")
                                    || k.as_sql().eq_ignore_ascii_case("LOG")
                                    || k.as_sql().eq_ignore_ascii_case("SETERROR") =>
                            {
                                let _ = parser.next();
                            }
                            _ => break,
                        }
                        if matches!(parser.peek(), Some(Token::Comma)) {
                            let _ = parser.next();
                        } else {
                            break;
                        }
                    }
                }
                Ok(Statement::Procedural(ProceduralStatement::Raiserror {
                    message,
                    severity,
                    state,
                    args,
                }))
            }
            Keyword::Throw => {
                let _ = parser.next();
                if parser.is_empty()
                    || matches!(
                        parser.peek(),
                        Some(Token::Semicolon)
                            | Some(Token::Go)
                            | Some(Token::Keyword(
                                Keyword::End
                                    | Keyword::Else
                                    | Keyword::Select
                                    | Keyword::Insert
                                    | Keyword::Update
                                    | Keyword::Delete
                                    | Keyword::Declare
                                    | Keyword::Set
                                    | Keyword::If
                                    | Keyword::While
                                    | Keyword::Begin
                                    | Keyword::Exec
                                    | Keyword::Execute
                                    | Keyword::Return
                                    | Keyword::Break
                                    | Keyword::Continue
                                    | Keyword::Print
                                    | Keyword::Throw
                                    | Keyword::RaiseError
                                    | Keyword::Commit
                                    | Keyword::Rollback
                                    | Keyword::Save
                                    | Keyword::Create
                                    | Keyword::Drop
                                    | Keyword::Alter
                                    | Keyword::Merge
                                    | Keyword::With
                            ))
                    )
                {
                    Ok(Statement::Procedural(ProceduralStatement::Throw {
                        error_number: None,
                        message: None,
                        state: None,
                    }))
                } else {
                    let error_number = parse_expr(parser)?;
                    parser.expect_comma()?;
                    let message = parse_expr(parser)?;
                    parser.expect_comma()?;
                    let state = parse_expr(parser)?;
                    Ok(Statement::Procedural(ProceduralStatement::Throw {
                        error_number: Some(error_number),
                        message: Some(message),
                        state: Some(state),
                    }))
                }
            }
            Keyword::Break => {
                let _ = parser.next();
                Ok(Statement::Procedural(ProceduralStatement::Break))
            }
            Keyword::Continue => {
                let _ = parser.next();
                Ok(Statement::Procedural(ProceduralStatement::Continue))
            }
            Keyword::Return => {
                let _ = parser.next();
                let next_is_label = matches!(parser.peek_at(1), Some(Token::Colon))
                    && !matches!(parser.peek_at(2), Some(Token::Colon));
                let expr = if !parser.is_empty()
                    && !next_is_label
                    && !matches!(
                        parser.peek(),
                        Some(Token::Semicolon)
                            | Some(Token::Go)
                            | Some(Token::Keyword(
                                Keyword::End
                                    | Keyword::Else
                                    | Keyword::Select
                                    | Keyword::Insert
                                    | Keyword::Update
                                    | Keyword::Delete
                                    | Keyword::Declare
                                    | Keyword::Set
                                    | Keyword::If
                                    | Keyword::While
                                    | Keyword::Begin
                                    | Keyword::Exec
                                    | Keyword::Execute
                                    | Keyword::Return
                                    | Keyword::Break
                                    | Keyword::Continue
                                    | Keyword::Print
                                    | Keyword::Throw
                                    | Keyword::RaiseError
                                    | Keyword::Commit
                                    | Keyword::Rollback
                                    | Keyword::Save
                                    | Keyword::Create
                                    | Keyword::Drop
                                    | Keyword::Alter
                                    | Keyword::Merge
                                    | Keyword::With
                            ))
                    ) {
                    Some(parse_expr(parser)?)
                } else {
                    None
                };
                Ok(Statement::Procedural(ProceduralStatement::Return(expr)))
            }
            Keyword::Begin => {
                let _ = parser.next();
                parse_begin_dispatch(parser)
            }
            Keyword::Commit => {
                let _ = parser.next();
                statements::transaction::parse_commit_transaction(parser)
            }
            Keyword::Rollback => {
                let _ = parser.next();
                statements::transaction::parse_rollback_transaction(parser)
            }
            Keyword::Save => {
                let _ = parser.next();
                statements::transaction::parse_save_transaction(parser)
            }
            Keyword::Open => {
                let _ = parser.next();
                statements::cursor::parse_open_cursor(parser)
            }
            Keyword::Close => {
                let _ = parser.next();
                statements::cursor::parse_close_cursor(parser)
            }
            Keyword::Deallocate => {
                let _ = parser.next();
                statements::cursor::parse_deallocate_cursor(parser)
            }
            Keyword::Fetch => {
                let _ = parser.next();
                statements::cursor::parse_fetch_cursor(parser)
            }
            Keyword::Checkpoint => {
                let _ = parser.next();
                // Optional checkpoint_duration (integer literal or variable).
                if matches!(
                    parser.peek(),
                    Some(Token::Number { .. }) | Some(Token::Variable(_))
                ) {
                    let _ = parser.next();
                }
                Ok(Statement::Session(SessionStatement::Checkpoint))
            }
            Keyword::Backup => {
                let _ = parser.next();
                statements::backup::parse_backup_database(parser)
            }
            Keyword::Restore => {
                let _ = parser.next();
                statements::backup::parse_restore_stmt(parser)
            }
            _ => parser.backtrack(Expected::Description("statement keyword")),
        },
        Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("REVERT") => {
            let _ = parser.next();
            if parser.at_keyword(Keyword::With) {
                let _ = parser.next();
                if matches!(parser.peek(), Some(Token::Identifier(w)) if w.eq_ignore_ascii_case("COOKIE"))
                {
                    let _ = parser.next();
                    if matches!(parser.peek(), Some(Token::Operator(op)) if op == "=") {
                        let _ = parser.next();
                        let _ = parse_expr(parser)?;
                    }
                }
            }
            Ok(Statement::Session(SessionStatement::Revert))
        }
        Some(Token::Identifier(id))
            if id.eq_ignore_ascii_case("DISABLE") || id.eq_ignore_ascii_case("ENABLE") =>
        {
            let enable = id.eq_ignore_ascii_case("ENABLE");
            let _ = parser.next();
            parser.expect_keyword(Keyword::Trigger)?;
            let trigger_name = if parser.at_keyword(Keyword::All) {
                let _ = parser.next();
                None
            } else {
                Some(multipart_name(parser)?)
            };
            parser.expect_keyword(Keyword::On)?;
            let table = if parser.at_keyword(Keyword::Database) {
                let _ = parser.next();
                vec!["__DATABASE__".to_string()]
            } else if parser.at_keyword(Keyword::All)
                && matches!(parser.peek_at(1), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("SERVER"))
            {
                let _ = parser.next();
                let _ = parser.next();
                vec!["__DATABASE__".to_string()]
            } else {
                multipart_name(parser)?
            };
            Ok(Statement::Ddl(Box::new(DdlStatement::AlterTable {
                table,
                action: AlterTableAction::ToggleTrigger {
                    trigger_name,
                    enable,
                },
            })))
        }
        Some(Token::Identifier(id))
            if id.eq_ignore_ascii_case("GRANT")
                || id.eq_ignore_ascii_case("REVOKE")
                || id.eq_ignore_ascii_case("DENY") =>
        {
            parse_dcl_permission_stmt(parser)
        }
        Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("DBCC") => {
            let _ = parser.next();
            let cmd = match parser.next() {
                Some(Token::Identifier(c)) => c.clone(),
                Some(Token::Keyword(k)) => k.as_sql().to_string(),
                _ => return parser.backtrack(Expected::Description("DBCC command")),
            };
            if cmd.eq_ignore_ascii_case("SHRINKFILE") {
                return statements::backup::parse_dbcc_shrinkfile(parser);
            }
            if !cmd.eq_ignore_ascii_case("CHECKIDENT") {
                return parser.backtrack(Expected::Description("supported DBCC command"));
            }
            parser.expect_lparen()?;
            let table = parse_expr(parser)?;
            let mut reseed = true;
            let mut new_reseed_value = None;
            if matches!(parser.peek(), Some(Token::Comma)) {
                let _ = parser.next();
                match parser.next() {
                    Some(Token::Identifier(m)) if m.eq_ignore_ascii_case("NORESEED") => {
                        reseed = false;
                    }
                    Some(Token::Identifier(m)) if m.eq_ignore_ascii_case("RESEED") => {
                        reseed = true;
                    }
                    _ => return parser.backtrack(Expected::Description("RESEED or NORESEED")),
                }
                if matches!(parser.peek(), Some(Token::Comma)) {
                    let _ = parser.next();
                    new_reseed_value = Some(parse_expr(parser)?);
                }
            }
            parser.expect_rparen()?;
            if parser.at_keyword(Keyword::With) {
                let _ = parser.next();
                if matches!(parser.peek(), Some(Token::Identifier(w)) if w.eq_ignore_ascii_case("NO_INFOMSGS"))
                {
                    let _ = parser.next();
                }
            }
            Ok(Statement::Procedural(ProceduralStatement::DbccCheckIdent {
                table,
                reseed,
                new_reseed_value,
            }))
        }
        Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("GOTO") => {
            let _ = parser.next();
            let label = parser.parse_unreserved_ident("GOTO label name")?;
            Ok(Statement::Procedural(ProceduralStatement::Goto(label)))
        }
        Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("WAITFOR") => {
            let _ = parser.next();
            // WAITFOR DELAY <expr> | WAITFOR TIME <expr>
            let is_time = match parser.next() {
                Some(Token::Identifier(k)) if k.eq_ignore_ascii_case("DELAY") => false,
                Some(Token::Keyword(Keyword::Time)) => true,
                _ => return parser.backtrack(Expected::Description("DELAY or TIME")),
            };
            let expr = parse_expr(parser)?;
            Ok(Statement::Procedural(ProceduralStatement::WaitFor {
                is_time,
                expr: Box::new(expr),
            }))
        }
        _ => parser.backtrack(Expected::Description("statement keyword")),
    }
}

fn parse_use_database_name(parser: &mut Parser) -> ParseResult<String> {
    match parser.next() {
        Some(Token::Identifier(id)) => Ok(id.clone()),
        Some(Token::Keyword(k)) => Ok(k.as_ref().to_string()),
        Some(Token::String(s)) => Ok(s.clone()),
        Some(Token::NString(s)) => Ok(s.clone()),
        _ => parser.backtrack(Expected::Description("database name")),
    }
}

fn parse_begin_dispatch(parser: &mut Parser) -> ParseResult<Statement> {
    if parser.at_keyword(Keyword::Distributed) {
        let _ = parser.next();
    }
    if let Some(Token::Keyword(k2)) = parser.peek() {
        if *k2 == Keyword::Try {
            let _ = parser.next();
            return parse_try_catch(parser);
        }
        if matches!(k2, Keyword::Tran | Keyword::Transaction) {
            return statements::transaction::parse_begin_transaction(parser);
        }
    }
    parse_begin_end(parser)
}

pub(crate) fn parse_cte_def(parser: &mut Parser) -> ParseResult<CteDef> {
    let name = parser.parse_unreserved_ident("CTE name")?;

    let mut columns = Vec::new();
    if matches!(parser.peek(), Some(Token::LParen)) {
        let _ = parser.next();
        columns = parse_comma_list(parser, |p| p.parse_unreserved_ident("column name"))?;
        parser.expect_rparen()?;
    }

    parser.expect_keyword(Keyword::As)?;
    parser.expect_lparen()?;
    let query = parse_select(parser)?;
    statements::query::validate_subquery_order_by(&query, parser.save())?;
    parser.expect_rparen()?;

    Ok(CteDef {
        name,
        columns,
        query,
    })
}

pub fn parse_routine_param(parser: &mut Parser) -> ParseResult<RoutineParam> {
    let name = if let Some(Token::Variable(v)) = parser.next() {
        v.clone()
    } else {
        return parser.backtrack(Expected::Description("variable"));
    };
    if parser.at_keyword(Keyword::As) {
        let _ = parser.next();
    }
    let data_type = parse_data_type(parser)?;
    let mut is_output = false;
    let mut is_readonly = false;
    let mut default = None;

    loop {
        if matches!(parser.peek(), Some(Token::Keyword(k)) if matches!(k, Keyword::Output | Keyword::Out))
        {
            let _ = parser.next();
            is_output = true;
            continue;
        }
        if matches!(parser.peek(), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("READONLY"))
            || matches!(parser.peek(), Some(Token::Keyword(k)) if k.as_sql().eq_ignore_ascii_case("READONLY"))
        {
            let _ = parser.next();
            is_readonly = true;
            continue;
        }
        if default.is_none() && matches!(parser.peek(), Some(Token::Operator(op)) if op == "=") {
            let _ = parser.next();
            default = Some(parse_expr(parser)?);
            continue;
        }
        if parser.at_keyword(Keyword::Null) {
            let _ = parser.next();
            if default.is_none() {
                default = Some(Expr::Null);
            }
            continue;
        }
        break;
    }

    Ok(RoutineParam {
        name,
        data_type,
        is_output,
        is_readonly,
        default,
    })
}

fn try_select_assign(select: &SelectStmt) -> Result<Option<Vec<SelectAssignTarget>>, &'static str> {
    let mut assigns = Vec::new();
    let mut has_non_assign = false;
    for item in &select.projection {
        if let Expr::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } = &item.expr
        {
            if let Expr::Variable(v) = &**left {
                assigns.push(SelectAssignTarget {
                    variable: v.clone(),
                    expr: (**right).clone(),
                });
                continue;
            }
        }
        has_non_assign = true;
    }
    if assigns.is_empty() {
        return Ok(None);
    }
    if has_non_assign {
        return Err(
            "A SELECT statement that assigns a value to a variable must not be combined with data-retrieval operations.",
        );
    }
    Ok(Some(assigns))
}

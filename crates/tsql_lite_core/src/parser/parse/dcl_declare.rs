use crate::parser::ast::*;
use crate::parser::error::{Expected, ParseResult};
use crate::parser::state::Parser;
use crate::parser::token::Keyword;

use super::{multipart_name, parse_declare, parse_select, parse_table_body};

pub(super) fn is_to_token(tok: Option<&Token>) -> bool {
    matches!(tok, Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("TO"))
}

pub(super) fn parse_dcl_permission_stmt(parser: &mut Parser) -> ParseResult<Statement> {
    let action = match parser.next() {
        Some(Token::Identifier(id)) => id.to_ascii_uppercase(),
        Some(Token::Keyword(k)) => k.as_sql().to_ascii_uppercase(),
        _ => "GRANT".to_string(),
    };
    // Parse permission list (comma-separated phrases like `SELECT`, `VIEW DEFINITION`, `EXECUTE`)
    let mut permissions: Vec<String> = Vec::new();
    let mut cur_perm = String::new();
    while !parser.is_empty()
        && !matches!(parser.peek(), Some(Token::Semicolon) | Some(Token::Go))
        && !parser.at_keyword(Keyword::On)
        && !is_to_token(parser.peek())
        && !parser.at_keyword(Keyword::From)
    {
        if matches!(parser.peek(), Some(Token::Comma)) {
            let _ = parser.next();
            let trimmed = cur_perm.trim().to_string();
            if !trimmed.is_empty() {
                permissions.push(trimmed);
            }
            cur_perm.clear();
        } else if matches!(parser.peek(), Some(Token::LParen)) {
            let _ = parser.next();
            let mut depth = 1usize;
            while depth > 0 {
                match parser.next() {
                    Some(Token::LParen) => depth += 1,
                    Some(Token::RParen) => depth -= 1,
                    Some(_) => {}
                    None => return parser.backtrack(Expected::Description(")")),
                }
            }
        } else {
            match parser.next() {
                Some(Token::Identifier(id)) => {
                    if !cur_perm.is_empty() {
                        cur_perm.push(' ');
                    }
                    cur_perm.push_str(id);
                }
                Some(Token::Keyword(k)) => {
                    if !cur_perm.is_empty() {
                        cur_perm.push(' ');
                    }
                    cur_perm.push_str(k.as_sql());
                }
                _ => {}
            }
        }
    }
    let trimmed = cur_perm.trim().to_string();
    if !trimmed.is_empty() {
        permissions.push(trimmed);
    }

    // Optional ON [class::]object[(col, ...)]
    let mut target_class: Option<String> = None;
    let mut target_name: Option<crate::ast::ObjectName> = None;
    if parser.at_keyword(Keyword::On) {
        let _ = parser.next();
        if matches!(
            parser.peek(),
            Some(Token::Identifier(_)) | Some(Token::Keyword(_))
        ) {
            let saved = parser.save();
            let cls_tok = match parser.next() {
                Some(Token::Identifier(id)) => id.to_ascii_uppercase(),
                Some(Token::Keyword(k)) => k.as_sql().to_ascii_uppercase(),
                _ => String::new(),
            };
            if matches!(parser.peek(), Some(Token::Operator(op)) if op == "::") {
                let _ = parser.next();
                target_class = Some(cls_tok);
            } else {
                parser.restore(saved);
            }
        }
        if !is_to_token(parser.peek()) && !parser.at_keyword(Keyword::From) {
            let parts = multipart_name(parser)?;
            target_name = Some(crate::parser::lower::common::lower_object_name(parts));
            if matches!(parser.peek(), Some(Token::LParen)) {
                let _ = parser.next();
                let mut depth = 1usize;
                while depth > 0 {
                    match parser.next() {
                        Some(Token::LParen) => depth += 1,
                        Some(Token::RParen) => depth -= 1,
                        Some(_) => {}
                        None => return parser.backtrack(Expected::Description(")")),
                    }
                }
            }
        }
    }
    // TO | FROM <principal>, ...
    let mut grantees: Vec<String> = Vec::new();
    if is_to_token(parser.peek()) || parser.at_keyword(Keyword::From) {
        let _ = parser.next();
        loop {
            match parser.next() {
                Some(Token::Identifier(id)) => grantees.push(id.clone()),
                Some(Token::Keyword(k)) => grantees.push(k.as_sql().to_string()),
                _ => return parser.backtrack(Expected::Description("principal name")),
            }
            if matches!(parser.peek(), Some(Token::Comma)) {
                let _ = parser.next();
            } else {
                break;
            }
        }
    }
    // Optional trailing WITH GRANT OPTION / CASCADE / AS <principal>
    let mut with_grant_option = false;
    if parser.at_keyword(Keyword::With) {
        let saved = parser.save();
        let _ = parser.next();
        if matches!(
            parser.peek(),
            Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("GRANT")
        ) {
            let _ = parser.next();
            with_grant_option = true;
            if matches!(
                parser.peek(),
                Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("OPTION")
            ) {
                let _ = parser.next();
            }
        } else {
            parser.restore(saved);
        }
    }
    if parser.at_keyword(Keyword::Cascade) {
        let _ = parser.next();
    }
    if parser.at_keyword(Keyword::As) {
        let _ = parser.next();
        let _ = parser.next();
    }
    Ok(Statement::Ddl(Box::new(DdlStatement::CatalogMetadata(
        Box::new(crate::ast::CatalogMetadataAction::Permission {
            action,
            permissions,
            target_class,
            target_name,
            grantees,
            with_grant_option,
        }),
    ))))
}

pub(super) fn parse_declare_dispatch(parser: &mut Parser) -> ParseResult<Statement> {
    if let Some(Token::Variable(var_name)) = parser.peek() {
        let var_name = var_name.clone();
        let next_is_table = matches!(parser.peek_at(1), Some(Token::Keyword(Keyword::Table)));
        let next_is_as_table = matches!(parser.peek_at(1), Some(Token::Keyword(Keyword::As)))
            && matches!(parser.peek_at(2), Some(Token::Keyword(Keyword::Table)));
        if next_is_table || next_is_as_table {
            let _ = parser.next();
            if next_is_as_table {
                let _ = parser.next();
            }
            let _ = parser.next();
            parser.expect_lparen()?;
            let (columns, constraints) = parse_table_body(parser)?;
            parser.expect_rparen()?;
            return Ok(Statement::Procedural(
                ProceduralStatement::DeclareTableVar {
                    name: var_name,
                    columns,
                    constraints,
                },
            ));
        }
    }
    if let Some(Token::Identifier(_)) = parser.peek() {
        let is_cursor_decl = matches!(parser.peek_at(1), Some(Token::Keyword(Keyword::Cursor)))
            || (matches!(
                parser.peek_at(1),
                Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("INSENSITIVE") || id.eq_ignore_ascii_case("SCROLL")
            ) && matches!(parser.peek_at(2), Some(Token::Keyword(Keyword::Cursor))));
        if is_cursor_decl {
            let cursor_name = parser.parse_unreserved_ident("cursor name")?;
            if !parser.at_keyword(Keyword::Cursor) {
                let _ = parser.next();
            }
            let _ = parser.next(); // CURSOR
            // Optional T-SQL cursor options before FOR (LOCAL, GLOBAL, FORWARD_ONLY, SCROLL,
            // STATIC, KEYSET, DYNAMIC, FAST_FORWARD, READ_ONLY, SCROLL_LOCKS, OPTIMISTIC, TYPE_WARNING).
            while !parser.at_keyword(Keyword::For) && !parser.is_empty() {
                match parser.peek() {
                    Some(Token::Identifier(id))
                        if matches!(
                            id.to_ascii_uppercase().as_str(),
                            "LOCAL"
                                | "GLOBAL"
                                | "FORWARD_ONLY"
                                | "SCROLL"
                                | "STATIC"
                                | "KEYSET"
                                | "DYNAMIC"
                                | "FAST_FORWARD"
                                | "READ_ONLY"
                                | "SCROLL_LOCKS"
                                | "OPTIMISTIC"
                                | "TYPE_WARNING"
                                | "INSENSITIVE"
                        ) =>
                    {
                        let _ = parser.next();
                    }
                    Some(Token::Keyword(k))
                        if matches!(
                            k.as_sql().to_ascii_uppercase().as_str(),
                            "LOCAL"
                                | "GLOBAL"
                                | "FORWARD_ONLY"
                                | "SCROLL"
                                | "STATIC"
                                | "KEYSET"
                                | "DYNAMIC"
                                | "FAST_FORWARD"
                                | "READ_ONLY"
                                | "SCROLL_LOCKS"
                                | "OPTIMISTIC"
                                | "TYPE_WARNING"
                                | "INSENSITIVE"
                        ) =>
                    {
                        let _ = parser.next();
                    }
                    _ => break,
                }
            }
            parser.expect_keyword(Keyword::For)?;
            let query = parse_select(parser)?;
            return Ok(Statement::Procedural(ProceduralStatement::DeclareCursor {
                name: cursor_name,
                query: Box::new(query),
            }));
        }
    }
    Ok(Statement::Procedural(ProceduralStatement::Declare(
        parse_declare(parser)?,
    )))
}

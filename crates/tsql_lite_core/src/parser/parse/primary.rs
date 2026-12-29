use crate::parser::ast::*;
use crate::parser::error::{Expected, ParseResult};
use crate::parser::state::Parser;
use crate::parser::token::Keyword;

use super::common::parse_comma_list;
use super::data_types::parse_data_type;
use super::parse_expr;
use super::window::parse_window_over;

pub fn parse_primary(parser: &mut Parser) -> ParseResult<Expr> {
    match parser.peek() {
        Some(Token::Number { is_float, raw, .. }) => {
            let is_float = *is_float;
            let raw = raw.clone();
            let _ = parser.next();
            if !is_float {
                if let Ok(iv) = raw.parse::<i64>() {
                    return Ok(Expr::Integer(iv));
                }
            }
            Ok(Expr::Float(raw))
        }
        Some(Token::String(s)) => {
            let s = s.clone();
            let _ = parser.next();
            Ok(Expr::String(s))
        }
        Some(Token::NString(s)) => {
            let s = s.clone();
            let _ = parser.next();
            Ok(Expr::UnicodeString(s))
        }
        Some(Token::Variable(v)) => {
            let v = v.clone();
            let _ = parser.next();
            parse_chained_type_methods(parser, Expr::Variable(v), true)
        }
        Some(Token::BinaryLiteral(hex)) => {
            let hex = hex.clone();
            let _ = parser.next();
            let hex_str = if hex.starts_with("0x") || hex.starts_with("0X") {
                &hex[2..]
            } else {
                hex.as_ref()
            };
            let padded;
            let normalized = if hex_str.len() % 2 != 0 {
                padded = format!("0{}", hex_str);
                padded.as_str()
            } else {
                hex_str
            };
            let bytes = (0..normalized.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&normalized[i..i + 2], 16).unwrap_or(0))
                .collect();
            Ok(Expr::BinaryLiteral(bytes))
        }
        Some(Token::Tilde) => {
            let _ = parser.next();
            let expr = super::pratt::parse_expr(parser)?;
            Ok(Expr::Unary {
                op: UnaryOp::BitwiseNot,
                expr: Box::new(expr),
            })
        }
        Some(Token::Identifier(id)) => {
            let pos = parser.save();
            let is_delim = parser.is_delimited_at(pos);
            let id = id.clone();
            let _ = parser.next();
            let is_call_or_static = matches!(
                parser.peek(),
                Some(Token::LParen) | Some(Token::Operator(_))
            ) && (matches!(parser.peek(), Some(Token::LParen))
                || matches!(parser.peek(), Some(Token::Operator(op)) if op == "::"));
            if !is_delim
                && !is_call_or_static
                && crate::parser::token::is_reserved_tsql_keyword_str(&id)
                && !crate::parser::token::is_bare_expression_keyword_str(&id)
            {
                return Err(parser.reserved_keyword_error(pos, &id));
            }
            parse_identifier_or_function(parser, id)
        }
        Some(Token::Keyword(k)) if *k == Keyword::Null => {
            let _ = parser.next();
            Ok(Expr::Null)
        }
        Some(Token::Keyword(k)) if *k == Keyword::Coalesce || *k == Keyword::Nullif => {
            let name = k.as_ref().to_string();
            let _ = parser.next();
            parser.expect_lparen()?;
            let args = parse_comma_list(parser, parse_expr)?;
            parser.expect_rparen()?;
            Ok(Expr::FunctionCall {
                name,
                args,
                within_group: None,
            })
        }
        Some(Token::Keyword(k)) if *k == Keyword::Case => {
            let _ = parser.next();
            parse_case(parser)
        }
        Some(Token::Keyword(k)) if *k == Keyword::Exists => {
            let _ = parser.next();
            parser.expect_lparen()?;
            let subquery = Box::new(crate::parser::parse::statements::query::parse_select(
                parser,
            )?);
            parser.expect_rparen()?;
            Ok(Expr::Exists {
                subquery,
                negated: false,
            })
        }
        Some(Token::Keyword(k)) if *k == Keyword::Cast => {
            let _ = parser.next();
            parse_cast(parser)
        }
        Some(Token::Keyword(k)) if *k == Keyword::Convert => {
            let _ = parser.next();
            parse_convert(parser)
        }
        Some(Token::Keyword(k)) if *k == Keyword::TryCast => {
            let _ = parser.next();
            parse_try_cast(parser)
        }
        Some(Token::Keyword(k)) if *k == Keyword::TryConvert => {
            let _ = parser.next();
            parse_try_convert(parser)
        }
        Some(Token::Keyword(k)) if *k == Keyword::Not => {
            let _ = parser.next();
            if parser.at_keyword(Keyword::Exists) {
                let _ = parser.next();
                parser.expect_lparen()?;
                let subquery = Box::new(crate::parser::parse::statements::query::parse_select(
                    parser,
                )?);
                parser.expect_rparen()?;
                Ok(Expr::Exists {
                    subquery,
                    negated: true,
                })
            } else {
                // SQL precedence: NOT binds tighter than AND (3,4) and OR (1,2),
                // and looser than comparisons (=, LIKE, IN, BETWEEN at 5,6).
                let expr = super::pratt::parse_pratt_expr(parser, 5)?;
                Ok(Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(expr),
                })
            }
        }
        Some(Token::Keyword(Keyword::Update))
            if matches!(parser.peek_at(1), Some(Token::LParen)) =>
        {
            let _ = parser.next(); // UPDATE
            let _ = parser.next(); // (
            let col_name = match parser.next() {
                Some(Token::Identifier(id)) => id.clone(),
                Some(Token::Keyword(k)) => k.as_sql().to_string(),
                _ => {
                    return parser.backtrack(Expected::Description("column name in UPDATE(column)"))
                }
            };
            parser.expect_rparen()?;
            Ok(Expr::FunctionCall {
                name: "__TRIGGER_UPDATE".to_string(),
                args: vec![Expr::String(col_name)],
                within_group: None,
            })
        }
        Some(Token::Keyword(Keyword::Next)) => {
            let _ = parser.next();
            parser.expect_keyword(Keyword::Value)?;
            parser.expect_keyword(Keyword::For)?;
            let sequence_name =
                crate::parser::parse::statements::query::parse_multipart_name(parser)?;
            let over_order_by = parse_next_value_over_order_by(parser)?;
            Ok(Expr::NextValueFor {
                sequence_name,
                over_order_by,
            })
        }
        Some(Token::Keyword(k))
            if matches!(
                k,
                Keyword::CurrentDate
                    | Keyword::CurrentTime
                    | Keyword::CurrentTimestamp
                    | Keyword::CurrentUser
                    | Keyword::SessionUser
                    | Keyword::SystemUser
            ) =>
        {
            let name = k.as_sql().to_string();
            let _ = parser.next();
            Ok(Expr::FunctionCall {
                name,
                args: vec![],
                within_group: None,
            })
        }
        Some(Token::Keyword(k)) if matches!(parser.peek_at(1), Some(Token::LParen)) => {
            let name = k.as_ref().to_string();
            let _ = parser.next();
            parse_identifier_or_function(parser, name)
        }
        Some(Token::Operator(op)) if *op == "-" => {
            let _ = parser.next();
            let expr = super::pratt::parse_pratt_expr(parser, 13)?;
            Ok(Expr::Unary {
                op: UnaryOp::Negate,
                expr: Box::new(expr),
            })
        }
        Some(Token::Operator(op)) if *op == "+" => {
            let _ = parser.next();
            super::pratt::parse_pratt_expr(parser, 13)
        }
        Some(Token::Keyword(k))
            if matches!(parser.peek_at(1), Some(Token::LParen) | Some(Token::Dot)) =>
        {
            let pos = parser.save();
            let kw = *k;
            let next_is_dot = matches!(parser.peek_at(1), Some(Token::Dot));
            if next_is_dot && kw.is_reserved() {
                return Err(parser.reserved_keyword_error(pos, kw.as_sql()));
            }
            let name = kw.as_ref().to_string().to_lowercase();
            let _ = parser.next();
            parse_identifier_or_function(parser, name)
        }
        Some(Token::Keyword(k)) => {
            let pos = parser.save();
            let kw = *k;
            if kw.is_reserved() && !kw.is_bare_expression_keyword() {
                return Err(parser.reserved_keyword_error(pos, kw.as_sql()));
            }
            let name = kw.as_ref().to_string().to_lowercase();
            let _ = parser.next();
            Ok(Expr::Identifier(name))
        }
        Some(Token::LParen) => {
            let _ = parser.next();
            let expr = if parser.at_keyword(Keyword::Select) {
                let sub = crate::parser::parse::statements::query::parse_select(parser)?;
                let is_serialized = sub
                    .extra
                    .as_deref()
                    .is_some_and(|e| e.for_xml.is_some() || e.for_json.is_some());
                if !is_serialized && sub.projection.len() > 1 {
                    return Err(crate::parser::error::ParseError::new(parser.save()).expected(
                        Expected::Message(
                            "Only one expression can be specified in the select list when the subquery is not introduced with EXISTS.",
                        ),
                    ));
                }
                Expr::Subquery(Box::new(sub))
            } else {
                parse_expr(parser)?
            };
            parser.expect_rparen()?;
            // Support SQL Server XML .value/.exist/.query postfix on parenthesized subqueries/expressions,
            // e.g. (SELECT ',' + name FROM t FOR XML PATH(''), TYPE).value('.', 'NVARCHAR(MAX)')
            let mut expr = expr;
            while matches!(parser.peek(), Some(Token::Dot))
                && matches!(parser.peek_at(2), Some(Token::LParen))
            {
                let method_name = match parser.peek_at(1) {
                    Some(Token::Identifier(id)) => Some(id.to_ascii_uppercase()),
                    Some(Token::Keyword(k)) => Some(k.as_sql().to_ascii_uppercase()),
                    _ => None,
                };
                let Some(internal_fn) = method_name.as_deref().and_then(|m| match m {
                    "VALUE" => Some("__XML_VALUE"),
                    "EXIST" => Some("__XML_EXIST"),
                    "QUERY" => Some("__XML_QUERY"),
                    _ => None,
                }) else {
                    break;
                };
                let _ = parser.next(); // .
                let _ = parser.next(); // method
                let _ = parser.next(); // (
                let mut m_args = vec![expr];
                if !matches!(parser.peek(), Some(Token::RParen)) {
                    m_args.extend(parse_comma_list(parser, parse_expr)?);
                }
                parser.expect_rparen()?;
                expr = Expr::FunctionCall {
                    name: internal_fn.to_string(),
                    args: m_args,
                    within_group: None,
                };
            }
            Ok(expr)
        }
        Some(Token::Star) => {
            let _ = parser.next();
            Ok(Expr::Wildcard)
        }
        _ => parser.backtrack(Expected::Description("expression")),
    }
}

pub fn parse_case(parser: &mut Parser) -> ParseResult<Expr> {
    let mut operand = None;
    if !parser.at_keyword(Keyword::When) {
        operand = Some(Box::new(parse_expr(parser)?));
    }

    let mut when_clauses = Vec::new();
    while parser.at_keyword(Keyword::When) {
        let _ = parser.next();
        let condition = parse_expr(parser)?;
        parser.expect_keyword(Keyword::Then)?;
        let result = parse_expr(parser)?;
        when_clauses.push(WhenClause { condition, result });
    }

    let mut else_result = None;
    if parser.at_keyword(Keyword::Else) {
        let _ = parser.next();
        else_result = Some(Box::new(parse_expr(parser)?));
    }

    parser.expect_keyword(Keyword::End)?;
    Ok(Expr::Case {
        operand,
        when_clauses,
        else_result,
    })
}

pub fn parse_cast(parser: &mut Parser) -> ParseResult<Expr> {
    parser.expect_lparen()?;
    let expr = parse_expr(parser)?;
    parser.expect_keyword(Keyword::As)?;
    let target = parse_data_type(parser)?;
    parser.expect_rparen()?;
    Ok(Expr::Cast {
        expr: Box::new(expr),
        target,
    })
}

pub fn parse_convert(parser: &mut Parser) -> ParseResult<Expr> {
    parser.expect_lparen()?;
    let target = parse_data_type(parser)?;
    parser.expect_comma()?;
    let expr = parse_expr(parser)?;
    let mut style = None;
    if matches!(parser.peek(), Some(Token::Comma)) {
        let _ = parser.next();
        if let Some(Token::Number { value: s, .. }) = parser.next() {
            style = Some(*s as i32);
        } else {
            return parser.backtrack(Expected::Description("number"));
        }
    }
    parser.expect_rparen()?;
    Ok(Expr::Convert {
        target,
        expr: Box::new(expr),
        style,
    })
}

pub fn parse_try_cast(parser: &mut Parser) -> ParseResult<Expr> {
    parser.expect_lparen()?;
    let expr = parse_expr(parser)?;
    parser.expect_keyword(Keyword::As)?;
    let target = parse_data_type(parser)?;
    parser.expect_rparen()?;
    Ok(Expr::TryCast {
        expr: Box::new(expr),
        target,
    })
}

pub fn parse_try_convert(parser: &mut Parser) -> ParseResult<Expr> {
    parser.expect_lparen()?;
    let target = parse_data_type(parser)?;
    parser.expect_comma()?;
    let expr = parse_expr(parser)?;
    let mut style = None;
    if matches!(parser.peek(), Some(Token::Comma)) {
        let _ = parser.next();
        if let Some(Token::Number { value: s, .. }) = parser.next() {
            style = Some(*s as i32);
        } else {
            return parser.backtrack(Expected::Description("number"));
        }
    }
    parser.expect_rparen()?;
    Ok(Expr::TryConvert {
        target,
        expr: Box::new(expr),
        style,
    })
}

fn parse_next_value_over_order_by(parser: &mut Parser) -> ParseResult<Vec<OrderByExpr>> {
    if !parser.at_keyword(Keyword::Over) {
        return Ok(Vec::new());
    }
    let _ = parser.next(); // OVER
    parser.expect_lparen()?;
    parser.expect_keyword(Keyword::Order)?;
    parser.expect_keyword(Keyword::By)?;
    let order_by = parse_comma_list(
        parser,
        crate::parser::parse::statements::query::parse_order_by_expr,
    )?;
    parser.expect_rparen()?;
    Ok(order_by)
}

fn map_instance_method_name(method: &str) -> Option<&'static str> {
    match method.to_ascii_uppercase().as_str() {
        "STDISTANCE" => Some("__METHOD_STDISTANCE"),
        "STASTEXT" => Some("__METHOD_STASTEXT"),
        "STAREA" => Some("__METHOD_STAREA"),
        "STLENGTH" => Some("__METHOD_STLENGTH"),
        "STCONTAINS" => Some("__METHOD_STCONTAINS"),
        "STWITHIN" => Some("__METHOD_STWITHIN"),
        "STINTERSECTS" => Some("__METHOD_STINTERSECTS"),
        "STBUFFER" => Some("__METHOD_STBUFFER"),
        "STISVALID" => Some("__METHOD_STISVALID"),
        "STUNION" => Some("__METHOD_STUNION"),
        "TOSTRING" => Some("__METHOD_TOSTRING"),
        "GETLEVEL" => Some("__METHOD_GETLEVEL"),
        "ISDESCENDANTOF" => Some("__METHOD_ISDESCENDANTOF"),
        "GETANCESTOR" => Some("__METHOD_GETANCESTOR"),
        "GETREPARENTEDVALUE" => Some("__METHOD_GETREPARENTEDVALUE"),
        _ => None,
    }
}

fn map_instance_property_name(prop: &str) -> Option<&'static str> {
    match prop.to_ascii_uppercase().as_str() {
        "LAT" => Some("__METHOD_LAT"),
        "LONG" => Some("__METHOD_LONG"),
        "STX" => Some("__METHOD_STX"),
        "STY" => Some("__METHOD_STY"),
        "STSRID" => Some("__METHOD_STSRID"),
        _ => None,
    }
}

fn parse_chained_type_methods(
    parser: &mut Parser,
    mut expr: Expr,
    allow_props: bool,
) -> ParseResult<Expr> {
    while matches!(parser.peek(), Some(Token::Dot)) {
        let member = match parser.peek_at(1) {
            Some(Token::Identifier(id)) => Some(id.to_ascii_uppercase()),
            Some(Token::Keyword(k)) => Some(k.as_sql().to_ascii_uppercase()),
            _ => None,
        };
        if matches!(parser.peek_at(2), Some(Token::LParen)) {
            let internal_fn = member.as_deref().and_then(|m| match m {
                "VALUE" => Some("__XML_VALUE"),
                "EXIST" => Some("__XML_EXIST"),
                "QUERY" => Some("__XML_QUERY"),
                other => map_instance_method_name(other),
            });
            let Some(internal_fn) = internal_fn else {
                break;
            };
            let _ = parser.next(); // .
            let _ = parser.next(); // method
            let _ = parser.next(); // (
            let mut m_args = vec![expr];
            if !matches!(parser.peek(), Some(Token::RParen)) {
                m_args.extend(parse_comma_list(parser, parse_expr)?);
            }
            parser.expect_rparen()?;
            expr = Expr::FunctionCall {
                name: internal_fn.to_string(),
                args: m_args,
                within_group: None,
            };
        } else if allow_props {
            let Some(internal_fn) = member.as_deref().and_then(map_instance_property_name) else {
                break;
            };
            let _ = parser.next(); // .
            let _ = parser.next(); // property
            expr = Expr::FunctionCall {
                name: internal_fn.to_string(),
                args: vec![expr],
                within_group: None,
            };
        } else {
            break;
        }
    }
    Ok(expr)
}

fn parse_identifier_or_function(parser: &mut Parser, name: String) -> ParseResult<Expr> {
    let mut parts = vec![name];
    loop {
        if matches!(parser.peek(), Some(Token::Dot)) {
            let _ = parser.next();
            if matches!(parser.peek(), Some(Token::Star)) {
                let _ = parser.next();
                return Ok(Expr::QualifiedWildcard(parts));
            }
            // SQL Server allows qualified pseudo-columns `t.IDENTITYCOL` and `t.ROWGUIDCOL`.
            if matches!(parser.peek(), Some(Token::Keyword(Keyword::IdentityCol))) {
                let _ = parser.next();
                parts.push("IDENTITYCOL".to_string());
            } else if matches!(parser.peek(), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("ROWGUIDCOL"))
            {
                let _ = parser.next();
                parts.push("ROWGUIDCOL".to_string());
            } else {
                let next_part = parser.parse_unreserved_ident("identifier")?;
                parts.push(next_part);
            }
        } else if matches!(parser.peek(), Some(Token::Operator(op)) if op == "::") {
            // T-SQL static CLR/spatial type method call: `geometry::STGeomFromText(...)`
            let _ = parser.next();
            let method = match parser.next() {
                Some(Token::Identifier(next_id)) => next_id.clone(),
                Some(Token::Keyword(k)) => k.as_ref().to_string(),
                _ => return parser.backtrack(Expected::Description("method name")),
            };
            if let Some(last) = parts.last_mut() {
                last.push_str("::");
                last.push_str(&method);
            }
        } else {
            break;
        }
    }

    if matches!(parser.peek(), Some(Token::LParen)) {
        if parts.len() == 1 && parts[0].eq_ignore_ascii_case("JSON_OBJECTAGG") {
            let _ = parser.next(); // consume '('
            let key_expr = parse_expr(parser)?;
            if !matches!(parser.peek(), Some(Token::Colon)) {
                return parser.backtrack(Expected::Description("':' in JSON_OBJECTAGG"));
            }
            let _ = parser.next(); // consume ':'
            let val_expr = parse_expr(parser)?;
            let mut absent_on_null = false;
            if matches!(parser.peek(), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("ABSENT"))
            {
                let _ = parser.next();
                parser.expect_keyword(Keyword::On)?;
                parser.expect_keyword(Keyword::Null)?;
                absent_on_null = true;
            } else if parser.at_keyword(Keyword::Null) {
                let _ = parser.next();
                parser.expect_keyword(Keyword::On)?;
                parser.expect_keyword(Keyword::Null)?;
                absent_on_null = false;
            }
            parser.expect_rparen()?;
            let fn_name = if absent_on_null {
                "__JSON_OBJECTAGG_ABSENT"
            } else {
                "__JSON_OBJECTAGG_NULL"
            };
            return Ok(Expr::FunctionCall {
                name: fn_name.to_string(),
                args: vec![key_expr, val_expr],
                within_group: None,
            });
        }
        if parts.len() == 1 && parts[0].eq_ignore_ascii_case("JSON_ARRAYAGG") {
            let _ = parser.next(); // consume '('
            let val_expr = parse_expr(parser)?;
            let mut order_by: Option<Box<Vec<OrderByExpr>>> = None;
            if parser.at_keyword(Keyword::Order) {
                let _ = parser.next();
                parser.expect_keyword(Keyword::By)?;
                let obs = parse_comma_list(
                    parser,
                    crate::parser::parse::statements::query::parse_order_by_expr,
                )?;
                order_by = Some(Box::new(obs));
            }
            let mut null_on_null = false;
            if matches!(parser.peek(), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("ABSENT"))
            {
                let _ = parser.next();
                parser.expect_keyword(Keyword::On)?;
                parser.expect_keyword(Keyword::Null)?;
                null_on_null = false;
            } else if parser.at_keyword(Keyword::Null) {
                let _ = parser.next();
                parser.expect_keyword(Keyword::On)?;
                parser.expect_keyword(Keyword::Null)?;
                null_on_null = true;
            }
            parser.expect_rparen()?;
            let fn_name = if null_on_null {
                "__JSON_ARRAYAGG_NULL"
            } else {
                "__JSON_ARRAYAGG_ABSENT"
            };
            return Ok(Expr::FunctionCall {
                name: fn_name.to_string(),
                args: vec![val_expr],
                within_group: order_by,
            });
        }
        if parts.len() == 1 && parts[0].eq_ignore_ascii_case("JSON_OBJECT") {
            let _ = parser.next(); // consume '('
            let mut args = Vec::new();
            let mut absent_on_null = false;
            loop {
                if matches!(parser.peek(), Some(Token::RParen)) {
                    break;
                }
                if matches!(parser.peek(), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("ABSENT"))
                {
                    let saved = parser.save();
                    let _ = parser.next();
                    if parser.at_keyword(Keyword::On) {
                        let _ = parser.next();
                        if parser.at_keyword(Keyword::Null) {
                            let _ = parser.next();
                            absent_on_null = true;
                            break;
                        }
                    }
                    parser.restore(saved);
                } else if parser.at_keyword(Keyword::Null) {
                    let saved = parser.save();
                    let _ = parser.next();
                    if parser.at_keyword(Keyword::On) {
                        let _ = parser.next();
                        if parser.at_keyword(Keyword::Null) {
                            let _ = parser.next();
                            absent_on_null = false;
                            break;
                        }
                    }
                    parser.restore(saved);
                }
                let key_expr = parse_expr(parser)?;
                if !matches!(parser.peek(), Some(Token::Colon)) {
                    return parser.backtrack(Expected::Description("':' in JSON_OBJECT"));
                }
                let _ = parser.next(); // consume ':'
                let val_expr = parse_expr(parser)?;
                args.push(key_expr);
                args.push(val_expr);
                if matches!(parser.peek(), Some(Token::Comma)) {
                    let _ = parser.next();
                } else {
                    // Check trailing NULL ON NULL / ABSENT ON NULL without preceding comma
                    if matches!(parser.peek(), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("ABSENT"))
                    {
                        let _ = parser.next();
                        parser.expect_keyword(Keyword::On)?;
                        parser.expect_keyword(Keyword::Null)?;
                        absent_on_null = true;
                    } else if parser.at_keyword(Keyword::Null) {
                        let _ = parser.next();
                        parser.expect_keyword(Keyword::On)?;
                        parser.expect_keyword(Keyword::Null)?;
                        absent_on_null = false;
                    }
                    break;
                }
            }
            parser.expect_rparen()?;
            let fn_name = if absent_on_null {
                "__JSON_OBJECT_ABSENT"
            } else {
                "__JSON_OBJECT_NULL"
            };
            return Ok(Expr::FunctionCall {
                name: fn_name.to_string(),
                args,
                within_group: None,
            });
        }
        if parts.len() == 1 && parts[0].eq_ignore_ascii_case("JSON_ARRAY") {
            let _ = parser.next(); // consume '('
            let mut args = Vec::new();
            let mut null_on_null = false;
            loop {
                if matches!(parser.peek(), Some(Token::RParen)) {
                    break;
                }
                if matches!(parser.peek(), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("ABSENT"))
                {
                    let saved = parser.save();
                    let _ = parser.next();
                    if parser.at_keyword(Keyword::On) {
                        let _ = parser.next();
                        if parser.at_keyword(Keyword::Null) {
                            let _ = parser.next();
                            null_on_null = false;
                            break;
                        }
                    }
                    parser.restore(saved);
                } else if parser.at_keyword(Keyword::Null) {
                    let saved = parser.save();
                    let _ = parser.next();
                    if parser.at_keyword(Keyword::On) {
                        let _ = parser.next();
                        if parser.at_keyword(Keyword::Null) {
                            let _ = parser.next();
                            null_on_null = true;
                            break;
                        }
                    }
                    parser.restore(saved);
                }
                let val_expr = parse_expr(parser)?;
                args.push(val_expr);
                if matches!(parser.peek(), Some(Token::Comma)) {
                    let _ = parser.next();
                } else {
                    if matches!(parser.peek(), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("ABSENT"))
                    {
                        let _ = parser.next();
                        parser.expect_keyword(Keyword::On)?;
                        parser.expect_keyword(Keyword::Null)?;
                        null_on_null = false;
                    } else if parser.at_keyword(Keyword::Null) {
                        let _ = parser.next();
                        parser.expect_keyword(Keyword::On)?;
                        parser.expect_keyword(Keyword::Null)?;
                        null_on_null = true;
                    }
                    break;
                }
            }
            parser.expect_rparen()?;
            let fn_name = if null_on_null {
                "__JSON_ARRAY_NULL"
            } else {
                "__JSON_ARRAY_ABSENT"
            };
            return Ok(Expr::FunctionCall {
                name: fn_name.to_string(),
                args,
                within_group: None,
            });
        }
        if parts.len() == 1
            && (parts[0].eq_ignore_ascii_case("TRY_PARSE")
                || parts[0].eq_ignore_ascii_case("PARSE"))
        {
            let is_try = parts[0].eq_ignore_ascii_case("TRY_PARSE");
            let _ = parser.next();
            let expr = parse_expr(parser)?;
            parser.expect_keyword(Keyword::As)?;
            let target = parse_data_type(parser)?;
            if parser.at_keyword(Keyword::Using) {
                let _ = parser.next();
                let _ = parse_expr(parser)?;
            }
            parser.expect_rparen()?;
            return Ok(if is_try {
                Expr::TryCast {
                    expr: Box::new(expr),
                    target,
                }
            } else {
                Expr::Cast {
                    expr: Box::new(expr),
                    target,
                }
            });
        }
        if parts.len() == 1 && parts[0].eq_ignore_ascii_case("ISJSON") {
            let _ = parser.next(); // consume '('
            let first = parse_expr(parser)?;
            let mut args = vec![first];
            if matches!(parser.peek(), Some(Token::Comma)) {
                let _ = parser.next();
                let second = match parser.peek() {
                    Some(Token::Keyword(Keyword::Value)) => {
                        let _ = parser.next();
                        Expr::String("VALUE".into())
                    }
                    Some(Token::Identifier(id))
                        if matches!(
                            id.to_ascii_uppercase().as_str(),
                            "VALUE" | "ARRAY" | "OBJECT" | "SCALAR"
                        ) =>
                    {
                        let s = id.to_ascii_uppercase();
                        let _ = parser.next();
                        Expr::String(s)
                    }
                    _ => parse_expr(parser)?,
                };
                args.push(second);
            }
            parser.expect_rparen()?;
            return Ok(Expr::FunctionCall {
                name: "ISJSON".into(),
                args,
                within_group: None,
            });
        }
        let _ = parser.next();
        let mut has_distinct = false;
        if parser.at_keyword(Keyword::Distinct) {
            let _ = parser.next();
            has_distinct = true;
        } else if parser.at_keyword(Keyword::All)
            && !matches!(parser.peek_at(1), Some(Token::RParen))
        {
            let _ = parser.next();
        }
        // SQL Server TRIM([LEADING | TRAILING | BOTH] [characters FROM] string)
        if parts.len() == 1 && parts[0].eq_ignore_ascii_case("TRIM") && !has_distinct {
            let trim_mode_fn = match (parser.peek(), parser.peek_at(1)) {
                (Some(Token::Identifier(id)), Some(next))
                    if (id.eq_ignore_ascii_case("LEADING")
                        || id.eq_ignore_ascii_case("TRAILING")
                        || id.eq_ignore_ascii_case("BOTH"))
                        && !matches!(next, Token::RParen | Token::Comma) =>
                {
                    if id.eq_ignore_ascii_case("LEADING") {
                        Some("__TRIM_MODE_LTRIM")
                    } else if id.eq_ignore_ascii_case("TRAILING") {
                        Some("__TRIM_MODE_RTRIM")
                    } else {
                        Some("__TRIM_MODE_TRIM")
                    }
                }
                _ => None,
            };
            if let Some(mode_fn) = trim_mode_fn {
                // Consume direction keyword (`LEADING` / `TRAILING` / `BOTH`).
                let _ = parser.next();
                if parser.at_keyword(Keyword::From) {
                    let _ = parser.next();
                    let target = parse_expr(parser)?;
                    parser.expect_rparen()?;
                    let call_expr = Expr::FunctionCall {
                        name: mode_fn.to_string(),
                        args: vec![target],
                        within_group: None,
                    };
                    return parse_chained_type_methods(parser, call_expr, true);
                }
                let chars_expr = parse_expr(parser)?;
                parser.expect_keyword(Keyword::From)?;
                let target = parse_expr(parser)?;
                parser.expect_rparen()?;
                let call_expr = Expr::FunctionCall {
                    name: mode_fn.to_string(),
                    args: vec![target, chars_expr],
                    within_group: None,
                };
                return parse_chained_type_methods(parser, call_expr, true);
            }
            // Single-pass parse for TRIM(expr), TRIM(chars FROM expr), and TRIM(a, b) —
            // eliminates exponential O(2^d) backtracking on nested TRIM(...) calls.
            if !matches!(parser.peek(), Some(Token::RParen)) {
                let first = parse_expr(parser)?;
                if parser.at_keyword(Keyword::From) {
                    let _ = parser.next();
                    let target = parse_expr(parser)?;
                    parser.expect_rparen()?;
                    let call_expr = Expr::FunctionCall {
                        name: "TRIM".to_string(),
                        args: vec![target, first],
                        within_group: None,
                    };
                    return parse_chained_type_methods(parser, call_expr, true);
                }
                let mut args = vec![first];
                while matches!(parser.peek(), Some(Token::Comma)) {
                    let _ = parser.next();
                    args.push(parse_expr(parser)?);
                }
                parser.expect_rparen()?;
                let fn_name = if args.len() > 1 {
                    "__TRIM_COMMA"
                } else {
                    "TRIM"
                };
                let call_expr = Expr::FunctionCall {
                    name: fn_name.to_string(),
                    args,
                    within_group: None,
                };
                return parse_chained_type_methods(parser, call_expr, true);
            }
        }
        let args = if matches!(parser.peek(), Some(Token::Star)) {
            let _ = parser.next();
            vec![Expr::Wildcard]
        } else if matches!(parser.peek(), Some(Token::RParen)) {
            vec![]
        } else {
            parse_comma_list(parser, parse_expr)?
        };
        parser.expect_rparen()?;
        // Check instance method call on a column/qualified column:
        // e.g. `t.Geo.STDistance(@pt)`, `Node.GetLevel()`, `t.Node.ToString()`.
        if parts.len() >= 2 {
            if let Some(internal_fn) = map_instance_method_name(parts.last().unwrap()) {
                let receiver_parts = parts[..parts.len() - 1].to_vec();
                let receiver = if receiver_parts.len() == 1 {
                    Expr::Identifier(receiver_parts.into_iter().next().unwrap())
                } else {
                    Expr::QualifiedIdentifier(receiver_parts)
                };
                let mut m_args = Vec::with_capacity(args.len() + 1);
                m_args.push(receiver);
                m_args.extend(args);
                let call_expr = Expr::FunctionCall {
                    name: internal_fn.to_string(),
                    args: m_args,
                    within_group: None,
                };
                return parse_chained_type_methods(parser, call_expr, true);
            }
        }
        let mut function_name = if parts.len() == 1 {
            parts.remove(0)
        } else {
            parts
                .iter()
                .map(|p| p.as_ref())
                .collect::<Vec<_>>()
                .join(".")
        };
        if has_distinct {
            function_name = format!("{}_DISTINCT", function_name.to_uppercase());
        }
        let within_group = if parser.at_keyword(Keyword::Within) {
            let _ = parser.next();
            parser.expect_keyword(Keyword::Group)?;
            parser.expect_lparen()?;
            parser.expect_keyword(Keyword::Order)?;
            parser.expect_keyword(Keyword::By)?;
            let order_by = parse_comma_list(
                parser,
                crate::parser::parse::statements::query::parse_order_by_expr,
            )?;
            parser.expect_rparen()?;
            Some(Box::new(order_by))
        } else {
            None
        };
        let mut ignore_nulls = false;
        let mut has_null_treatment = false;
        if matches!(parser.peek(), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("IGNORE"))
            && matches!(parser.peek_at(1), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("NULLS"))
        {
            let _ = parser.next();
            let _ = parser.next();
            ignore_nulls = true;
            has_null_treatment = true;
        } else if matches!(parser.peek(), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("RESPECT"))
            && matches!(parser.peek_at(1), Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("NULLS"))
        {
            let _ = parser.next();
            let _ = parser.next();
            ignore_nulls = false;
            has_null_treatment = true;
        }
        if parser.at_keyword(Keyword::Over) {
            return parse_window_over(parser, function_name, args, ignore_nulls, has_null_treatment);
        }
        let call_expr = Expr::FunctionCall {
            name: function_name,
            args,
            within_group,
        };
        parse_chained_type_methods(parser, call_expr, true)
    } else if parts.len() == 1 {
        let upper = parts[0].to_uppercase();
        if matches!(
            upper.as_str(),
            "CURRENT_TIMESTAMP"
                | "CURRENT_DATE"
                | "CURRENT_TIME"
                | "CURRENT_USER"
                | "SESSION_USER"
                | "SYSTEM_USER"
                | "GETDATE"
        ) {
            Ok(Expr::FunctionCall {
                name: parts.remove(0),
                args: vec![],
                within_group: None,
            })
        } else {
            Ok(Expr::Identifier(parts.remove(0)))
        }
    } else if parts.len() > 1 {
        Ok(Expr::QualifiedIdentifier(parts))
    } else {
        Ok(Expr::Identifier(parts.remove(0)))
    }
}

use crate::parser::ast::*;
use crate::parser::error::{Expected, ParseResult};
use crate::parser::state::Parser;
use crate::parser::token::Keyword;

use super::{multipart_name, parse_set};

pub(super) fn parse_set_dispatch(parser: &mut Parser) -> ParseResult<Statement> {
    if parser.at_keyword(Keyword::Transaction) {
        let _ = parser.next();
        parser.expect_keyword(Keyword::Isolation)?;
        parser.expect_keyword(Keyword::Level)?;
        let mut level_keywords = Vec::new();
        while let Some(Token::Keyword(k)) = parser.peek() {
            if matches!(
                k,
                Keyword::Read
                    | Keyword::Uncommitted
                    | Keyword::Committed
                    | Keyword::Repeatable
                    | Keyword::Serializable
                    | Keyword::Snapshot
            ) {
                level_keywords.push(*k);
                let _ = parser.next();
            } else {
                break;
            }
        }
        let iso = match level_keywords.as_slice() {
            [Keyword::Read, Keyword::Uncommitted] => {
                crate::parser::ast::IsolationLevel::ReadUncommitted
            }
            [Keyword::Read, Keyword::Committed] => {
                crate::parser::ast::IsolationLevel::ReadCommitted
            }
            [Keyword::Repeatable, Keyword::Read] => {
                crate::parser::ast::IsolationLevel::RepeatableRead
            }
            [Keyword::Serializable] => crate::parser::ast::IsolationLevel::Serializable,
            [Keyword::Snapshot] => crate::parser::ast::IsolationLevel::Snapshot,
            _ => crate::parser::ast::IsolationLevel::ReadCommitted,
        };
        return Ok(Statement::Session(
            SessionStatement::SetTransactionIsolationLevel(iso),
        ));
    }
    if matches_set_name(parser.peek(), "IDENTITY_INSERT") || parser.at_keyword(Keyword::Identity) {
        let _ = parser.next();
        if matches_set_name(parser.peek(), "INSERT") || parser.at_keyword(Keyword::Insert) {
            let _ = parser.next();
        }
        let table = multipart_name(parser)?;
        let on = match parser.next() {
            Some(Token::Keyword(k)) if *k == Keyword::On => true,
            Some(Token::Keyword(k)) if *k == Keyword::Off => false,
            _ => return parser.backtrack(Expected::Description("ON or OFF")),
        };
        return Ok(Statement::Session(SessionStatement::SetIdentityInsert {
            table,
            on,
        }));
    }

    fn matches_set_name(tok: Option<&Token>, expected: &str) -> bool {
        match tok {
            Some(Token::Identifier(id)) => id.eq_ignore_ascii_case(expected),
            Some(Token::Keyword(k)) => k.as_ref().eq_ignore_ascii_case(expected),
            _ => false,
        }
    }

    fn match_bool_session_option(tok: Option<&Token>) -> Option<crate::parser::ast::SessionOption> {
        let name = match tok {
            Some(Token::Identifier(id)) => id.as_str(),
            Some(Token::Keyword(k)) => k.as_ref(),
            _ => return None,
        };
        if name.eq_ignore_ascii_case("ANSI_DEFAULTS") {
            Some(crate::parser::ast::SessionOption::AnsiDefaults)
        } else if name.eq_ignore_ascii_case("ANSI_NULLS") {
            Some(crate::parser::ast::SessionOption::AnsiNulls)
        } else if name.eq_ignore_ascii_case("QUOTED_IDENTIFIER") {
            Some(crate::parser::ast::SessionOption::QuotedIdentifier)
        } else if name.eq_ignore_ascii_case("NOCOUNT") {
            Some(crate::parser::ast::SessionOption::NoCount)
        } else if name.eq_ignore_ascii_case("XACT_ABORT") {
            Some(crate::parser::ast::SessionOption::XactAbort)
        } else if name.eq_ignore_ascii_case("FMTONLY") {
            Some(crate::parser::ast::SessionOption::FmtOnly)
        } else if name.eq_ignore_ascii_case("NOEXEC") {
            Some(crate::parser::ast::SessionOption::NoExec)
        } else if name.eq_ignore_ascii_case("SHOWPLAN_XML") {
            Some(crate::parser::ast::SessionOption::ShowplanXml)
        } else if name.eq_ignore_ascii_case("STATISTICS_XML") {
            Some(crate::parser::ast::SessionOption::StatisticsXml)
        } else if name.eq_ignore_ascii_case("ANSI_NULL_DFLT_ON") {
            Some(crate::parser::ast::SessionOption::AnsiNullDfltOn)
        } else if name.eq_ignore_ascii_case("ANSI_PADDING") {
            Some(crate::parser::ast::SessionOption::AnsiPadding)
        } else if name.eq_ignore_ascii_case("ANSI_WARNINGS") {
            Some(crate::parser::ast::SessionOption::AnsiWarnings)
        } else if name.eq_ignore_ascii_case("ARITHABORT") {
            Some(crate::parser::ast::SessionOption::ArithAbort)
        } else if name.eq_ignore_ascii_case("CONCAT_NULL_YIELDS_NULL") {
            Some(crate::parser::ast::SessionOption::ConcatNullYieldsNull)
        } else if name.eq_ignore_ascii_case("CURSOR_CLOSE_ON_COMMIT") {
            Some(crate::parser::ast::SessionOption::CursorCloseOnCommit)
        } else if name.eq_ignore_ascii_case("IMPLICIT_TRANSACTIONS") {
            Some(crate::parser::ast::SessionOption::ImplicitTransactions)
        } else if name.eq_ignore_ascii_case("NUMERIC_ROUNDABORT")
            || name.eq_ignore_ascii_case("ARITHIGNORE")
            || name.eq_ignore_ascii_case("ANSI_NULL_DFLT_OFF")
            || name.eq_ignore_ascii_case("FORCEPLAN")
            || name.eq_ignore_ascii_case("PARSEONLY")
            || name.eq_ignore_ascii_case("REMOTE_PROC_TRANSACTIONS")
        {
            Some(crate::parser::ast::SessionOption::Unsupported(
                name.to_string(),
            ))
        } else {
            None
        }
    }

    fn parse_bool_setting(
        parser: &mut Parser,
        first_option: crate::parser::ast::SessionOption,
    ) -> ParseResult<Statement> {
        let _ = parser.next();
        let mut options = vec![first_option];
        while matches!(parser.peek(), Some(Token::Comma)) {
            let _ = parser.next();
            let Some(next_opt) = match_bool_session_option(parser.peek()) else {
                return parser.backtrack(Expected::Description("SET option name"));
            };
            let _ = parser.next();
            options.push(next_opt);
        }
        let val = match parser.next() {
            Some(Token::Keyword(k)) if *k == Keyword::On => true,
            Some(Token::Keyword(k)) if *k == Keyword::Off => false,
            Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("ON") => true,
            Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("OFF") => false,
            _ => return parser.backtrack(Expected::Description("ON or OFF")),
        };
        if options.len() == 1 {
            Ok(Statement::Session(SessionStatement::SetOption {
                option: options.into_iter().next().unwrap(),
                value: crate::parser::ast::SessionOptionValue::Bool(val),
            }))
        } else {
            let stmts = options
                .into_iter()
                .map(|option| {
                    Statement::Session(SessionStatement::SetOption {
                        option,
                        value: crate::parser::ast::SessionOptionValue::Bool(val),
                    })
                })
                .collect();
            Ok(Statement::Procedural(ProceduralStatement::BeginEnd(stmts)))
        }
    }

    fn parse_text_setting(
        parser: &mut Parser,
        option: crate::parser::ast::SessionOption,
    ) -> ParseResult<Statement> {
        let _ = parser.next();
        let text = match parser.next() {
            Some(Token::String(s)) => s.clone(),
            Some(Token::Identifier(id)) => id.clone(),
            Some(Token::Keyword(k)) => k.as_ref().to_string(),
            _ => return parser.backtrack(Expected::Description("text")),
        };
        Ok(Statement::Session(SessionStatement::SetOption {
            option,
            value: crate::parser::ast::SessionOptionValue::Text(text),
        }))
    }

    fn parse_signed_int(parser: &mut Parser) -> ParseResult<i64> {
        let sign = if matches!(parser.peek(), Some(Token::Operator(op)) if *op == "-") {
            let _ = parser.next();
            -1i64
        } else if matches!(parser.peek(), Some(Token::Operator(op)) if *op == "+") {
            let _ = parser.next();
            1i64
        } else {
            1i64
        };

        if let Some(Token::Number { value: n, .. }) = parser.next() {
            Ok(sign * (*n as i64))
        } else {
            parser.backtrack(Expected::Description("number"))
        }
    }

    fn is_set_boundary(tok: Option<&Token>) -> bool {
        matches!(tok, None | Some(Token::Semicolon) | Some(Token::Go))
            || matches!(tok, Some(Token::Keyword(Keyword::Set)))
    }

    fn parse_generic_set_option(
        parser: &mut Parser,
        option_name: String,
    ) -> ParseResult<Statement> {
        let value = match parser.peek() {
            Some(Token::Keyword(k)) if *k == Keyword::On => {
                let _ = parser.next();
                crate::parser::ast::SessionOptionValue::Bool(true)
            }
            Some(Token::Keyword(k)) if *k == Keyword::Off => {
                let _ = parser.next();
                crate::parser::ast::SessionOptionValue::Bool(false)
            }
            Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("ON") => {
                let _ = parser.next();
                crate::parser::ast::SessionOptionValue::Bool(true)
            }
            Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("OFF") => {
                let _ = parser.next();
                crate::parser::ast::SessionOptionValue::Bool(false)
            }
            Some(Token::Number { .. }) => {
                crate::parser::ast::SessionOptionValue::Int(parse_signed_int(parser)?)
            }
            Some(Token::Operator(op)) if *op == "-" || *op == "+" => {
                crate::parser::ast::SessionOptionValue::Int(parse_signed_int(parser)?)
            }
            Some(_) => {
                let mut parts = Vec::new();
                while !is_set_boundary(parser.peek()) {
                    let Some(tok) = parser.next() else { break };
                    match tok {
                        Token::Identifier(v)
                        | Token::String(v)
                        | Token::NString(v)
                        | Token::Variable(v) => parts.push(v.clone()),
                        Token::Keyword(k) => parts.push(k.as_ref().to_string()),
                        Token::Number { raw, .. } => parts.push(raw.clone()),
                        Token::Operator(op) => parts.push(op.clone()),
                        Token::Comma => parts.push(",".to_string()),
                        Token::Colon => parts.push(":".to_string()),
                        Token::Dot => parts.push(".".to_string()),
                        Token::LParen => parts.push("(".to_string()),
                        Token::RParen => parts.push(")".to_string()),
                        Token::Star => parts.push("*".to_string()),
                        Token::Tilde => parts.push("~".to_string()),
                        Token::BinaryLiteral(v) => parts.push(v.clone()),
                        Token::Semicolon | Token::Go => break,
                    }
                }
                if parts.is_empty() {
                    return parser.backtrack(Expected::Description("SET option value"));
                }
                crate::parser::ast::SessionOptionValue::Text(parts.join(" "))
            }
            None => return parser.backtrack(Expected::Description("SET option value")),
        };

        Ok(Statement::Session(SessionStatement::SetOption {
            option: crate::parser::ast::SessionOption::Unsupported(option_name),
            value,
        }))
    }

    if matches_set_name(parser.peek(), "ANSI_DEFAULTS") {
        return parse_bool_setting(parser, crate::parser::ast::SessionOption::AnsiDefaults);
    }
    if matches_set_name(parser.peek(), "ANSI_NULLS") {
        return parse_bool_setting(parser, crate::parser::ast::SessionOption::AnsiNulls);
    }
    if matches_set_name(parser.peek(), "QUOTED_IDENTIFIER") {
        return parse_bool_setting(parser, crate::parser::ast::SessionOption::QuotedIdentifier);
    }
    if matches_set_name(parser.peek(), "NOCOUNT") {
        return parse_bool_setting(parser, crate::parser::ast::SessionOption::NoCount);
    }
    if matches_set_name(parser.peek(), "XACT_ABORT") {
        return parse_bool_setting(parser, crate::parser::ast::SessionOption::XactAbort);
    }
    if matches_set_name(parser.peek(), "FMTONLY") {
        return parse_bool_setting(parser, crate::parser::ast::SessionOption::FmtOnly);
    }
    if matches_set_name(parser.peek(), "NOEXEC") {
        return parse_bool_setting(parser, crate::parser::ast::SessionOption::NoExec);
    }
    if matches_set_name(parser.peek(), "SHOWPLAN_XML") {
        return parse_bool_setting(parser, crate::parser::ast::SessionOption::ShowplanXml);
    }
    if matches_set_name(parser.peek(), "STATISTICS_XML") {
        return parse_bool_setting(parser, crate::parser::ast::SessionOption::StatisticsXml);
    }
    if matches_set_name(parser.peek(), "ANSI_NULL_DFLT_ON") {
        return parse_bool_setting(parser, crate::parser::ast::SessionOption::AnsiNullDfltOn);
    }
    if matches_set_name(parser.peek(), "ANSI_PADDING") {
        return parse_bool_setting(parser, crate::parser::ast::SessionOption::AnsiPadding);
    }
    if matches_set_name(parser.peek(), "ANSI_WARNINGS") {
        return parse_bool_setting(parser, crate::parser::ast::SessionOption::AnsiWarnings);
    }
    if matches_set_name(parser.peek(), "ARITHABORT") {
        return parse_bool_setting(parser, crate::parser::ast::SessionOption::ArithAbort);
    }
    if matches_set_name(parser.peek(), "CONCAT_NULL_YIELDS_NULL") {
        return parse_bool_setting(
            parser,
            crate::parser::ast::SessionOption::ConcatNullYieldsNull,
        );
    }
    if matches_set_name(parser.peek(), "CURSOR_CLOSE_ON_COMMIT") {
        return parse_bool_setting(
            parser,
            crate::parser::ast::SessionOption::CursorCloseOnCommit,
        );
    }
    if matches_set_name(parser.peek(), "IMPLICIT_TRANSACTIONS") {
        return parse_bool_setting(
            parser,
            crate::parser::ast::SessionOption::ImplicitTransactions,
        );
    }
    if matches_set_name(parser.peek(), "DATEFIRST") {
        let _ = parser.next();
        let val = parse_signed_int(parser)?;
        return Ok(Statement::Session(SessionStatement::SetOption {
            option: crate::parser::ast::SessionOption::DateFirst,
            value: crate::parser::ast::SessionOptionValue::Int(val),
        }));
    }
    if matches_set_name(parser.peek(), "LANGUAGE") {
        return parse_text_setting(parser, crate::parser::ast::SessionOption::Language);
    }
    if matches_set_name(parser.peek(), "DATEFORMAT") {
        return parse_text_setting(parser, crate::parser::ast::SessionOption::DateFormat);
    }
    if matches_set_name(parser.peek(), "LOCK_TIMEOUT") {
        let _ = parser.next();
        let val = parse_signed_int(parser)?;
        return Ok(Statement::Session(SessionStatement::SetOption {
            option: crate::parser::ast::SessionOption::LockTimeout,
            value: crate::parser::ast::SessionOptionValue::Int(val),
        }));
    }
    if matches_set_name(parser.peek(), "ROWCOUNT") {
        let _ = parser.next();
        let val = parse_signed_int(parser)?;
        return Ok(Statement::Session(SessionStatement::SetOption {
            option: crate::parser::ast::SessionOption::RowCount,
            value: crate::parser::ast::SessionOptionValue::Int(val),
        }));
    }
    if matches_set_name(parser.peek(), "TEXTSIZE") {
        let _ = parser.next();
        let val = parse_signed_int(parser)?;
        return Ok(Statement::Session(SessionStatement::SetOption {
            option: crate::parser::ast::SessionOption::TextSize,
            value: crate::parser::ast::SessionOptionValue::Int(val),
        }));
    }
    if matches_set_name(parser.peek(), "QUERY_GOVERNOR_COST_LIMIT") {
        let _ = parser.next();
        let val = parse_signed_int(parser)?;
        return Ok(Statement::Session(SessionStatement::SetOption {
            option: crate::parser::ast::SessionOption::QueryGovernorCostLimit,
            value: crate::parser::ast::SessionOptionValue::Int(val),
        }));
    }
    if matches_set_name(parser.peek(), "DEADLOCK_PRIORITY") {
        let _ = parser.next();
        let value = match parser.peek() {
            Some(Token::Keyword(Keyword::Low)) => {
                let _ = parser.next();
                crate::parser::ast::SessionOptionValue::Text("LOW".to_string())
            }
            Some(Token::Keyword(Keyword::Normal)) => {
                let _ = parser.next();
                crate::parser::ast::SessionOptionValue::Text("NORMAL".to_string())
            }
            Some(Token::Keyword(Keyword::High)) => {
                let _ = parser.next();
                crate::parser::ast::SessionOptionValue::Text("HIGH".to_string())
            }
            Some(Token::Number { .. }) | Some(Token::Operator(_)) => {
                crate::parser::ast::SessionOptionValue::Int(parse_signed_int(parser)?)
            }
            Some(Token::Identifier(id))
                if id.eq_ignore_ascii_case("LOW")
                    || id.eq_ignore_ascii_case("NORMAL")
                    || id.eq_ignore_ascii_case("HIGH") =>
            {
                let value = id.clone();
                let _ = parser.next();
                crate::parser::ast::SessionOptionValue::Text(value)
            }
            _ => return parser.backtrack(Expected::Description("deadlock priority")),
        };
        return Ok(Statement::Session(SessionStatement::SetOption {
            option: crate::parser::ast::SessionOption::DeadlockPriority,
            value,
        }));
    }

    if parser.at_keyword(Keyword::Statistics) {
        let _ = parser.next();
        if parser.at_keyword(Keyword::Io) {
            let _ = parser.next();
            let val = match parser.next() {
                Some(Token::Keyword(k)) if *k == Keyword::On => true,
                Some(Token::Keyword(k)) if *k == Keyword::Off => false,
                Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("ON") => true,
                Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("OFF") => false,
                _ => return parser.backtrack(Expected::Description("ON or OFF")),
            };
            return Ok(Statement::Session(SessionStatement::SetOption {
                option: crate::parser::ast::SessionOption::StatisticsIo,
                value: crate::parser::ast::SessionOptionValue::Bool(val),
            }));
        }
        if parser.at_keyword(Keyword::Time) {
            let _ = parser.next();
            let val = match parser.next() {
                Some(Token::Keyword(k)) if *k == Keyword::On => true,
                Some(Token::Keyword(k)) if *k == Keyword::Off => false,
                Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("ON") => true,
                Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("OFF") => false,
                _ => return parser.backtrack(Expected::Description("ON or OFF")),
            };
            return Ok(Statement::Session(SessionStatement::SetOption {
                option: crate::parser::ast::SessionOption::StatisticsTime,
                value: crate::parser::ast::SessionOptionValue::Bool(val),
            }));
        }
        if parser.at_keyword(Keyword::Xml) {
            let _ = parser.next();
            let val = match parser.next() {
                Some(Token::Keyword(k)) if *k == Keyword::On => true,
                Some(Token::Keyword(k)) if *k == Keyword::Off => false,
                Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("ON") => true,
                Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("OFF") => false,
                _ => return parser.backtrack(Expected::Description("ON or OFF")),
            };
            return Ok(Statement::Session(SessionStatement::SetOption {
                option: crate::parser::ast::SessionOption::StatisticsXml,
                value: crate::parser::ast::SessionOptionValue::Bool(val),
            }));
        }
    }
    if parser.at_keyword(Keyword::Showplan) {
        let _ = parser.next();
        if parser.at_keyword(Keyword::All) {
            let _ = parser.next();
            let val = match parser.next() {
                Some(Token::Keyword(k)) if *k == Keyword::On => true,
                Some(Token::Keyword(k)) if *k == Keyword::Off => false,
                Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("ON") => true,
                Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("OFF") => false,
                _ => return parser.backtrack(Expected::Description("ON or OFF")),
            };
            return Ok(Statement::Session(SessionStatement::SetOption {
                option: crate::parser::ast::SessionOption::ShowplanAll,
                value: crate::parser::ast::SessionOptionValue::Bool(val),
            }));
        }
        if parser.at_keyword(Keyword::Xml) {
            let _ = parser.next();
            let val = match parser.next() {
                Some(Token::Keyword(k)) if *k == Keyword::On => true,
                Some(Token::Keyword(k)) if *k == Keyword::Off => false,
                Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("ON") => true,
                Some(Token::Identifier(id)) if id.eq_ignore_ascii_case("OFF") => false,
                _ => return parser.backtrack(Expected::Description("ON or OFF")),
            };
            return Ok(Statement::Session(SessionStatement::SetOption {
                option: crate::parser::ast::SessionOption::ShowplanXml,
                value: crate::parser::ast::SessionOptionValue::Bool(val),
            }));
        }
    }

    if let Some(tok) = parser.peek() {
        let option_name = match tok {
            Token::Identifier(id) => Some(id.clone()),
            Token::Keyword(k) => Some(k.as_ref().to_string()),
            _ => None,
        };
        if let Some(option_name) = option_name {
            if matches!(
                parser.peek_at(1),
                Some(Token::Operator(op)) if matches!(op.as_str(), "=" | "+=" | "-=" | "*=" | "/=" | "%=" | "&=" | "|=" | "^=")
            ) {
                return parser.backtrack(Expected::Description("variable starting with '@'"));
            }
            let _ = parser.next();
            return parse_generic_set_option(parser, option_name);
        }
    }
    parse_set(parser)
}

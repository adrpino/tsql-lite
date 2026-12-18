use crate::ast::RestoreInspectKind;
use crate::parser::ast::{ProceduralStatement, Statement};
use crate::parser::error::{Expected, ParseError};
use crate::parser::parse::expressions::parse_expr;
use crate::parser::parse::Token;
use crate::parser::state::Parser;
use crate::parser::token::Keyword;

fn parse_db_name_target(parser: &mut Parser) -> Result<(String, bool), ParseError> {
    match parser.next() {
        Some(Token::Variable(v)) => Ok((v.clone(), true)),
        Some(Token::Identifier(id)) => Ok((id.clone(), false)),
        Some(Token::Keyword(k)) => Ok((k.as_sql().to_string(), false)),
        _ => parser.backtrack(Expected::Description("database name")),
    }
}

fn token_word(tok: Option<&Token>) -> Option<String> {
    match tok {
        Some(Token::Identifier(id)) => Some(id.to_ascii_uppercase()),
        Some(Token::Keyword(k)) => Some(k.as_sql().to_ascii_uppercase()),
        _ => None,
    }
}

fn consume_word(parser: &mut Parser, expected: &'static str) -> Result<(), ParseError> {
    if token_word(parser.peek()).as_deref() == Some(expected) {
        let _ = parser.next();
        Ok(())
    } else {
        parser.backtrack(Expected::Description(expected))
    }
}

fn consume_eq(parser: &mut Parser) -> Result<(), ParseError> {
    if matches!(parser.peek(), Some(Token::Operator(op)) if op == "=") {
        let _ = parser.next();
        Ok(())
    } else {
        parser.backtrack(Expected::Description("="))
    }
}

fn parse_disk_expr(parser: &mut Parser) -> Result<crate::parser::ast::Expr, ParseError> {
    consume_word(parser, "DISK")?;
    consume_eq(parser)?;
    parse_expr(parser)
}

pub fn parse_backup_database(parser: &mut Parser) -> Result<Statement, ParseError> {
    parser.expect_keyword(Keyword::Database)?;
    let (database, database_is_var) = parse_db_name_target(parser)?;
    consume_word(parser, "TO")?;
    let disk_path = parse_disk_expr(parser)?;

    let mut differential = false;
    let mut compression = false;
    let mut checksum = false;
    let mut init = false;
    let mut format = false;
    let mut copy_only = false;
    let mut name = None;
    let mut description = None;

    if parser.at_keyword(Keyword::With) {
        let _ = parser.next();
        while let Some(opt) = token_word(parser.peek()) {
            let _ = parser.next();
            match opt.as_str() {
                "DIFFERENTIAL" => differential = true,
                "COMPRESSION" => compression = true,
                "NO_COMPRESSION" => compression = false,
                "CHECKSUM" => checksum = true,
                "NO_CHECKSUM" => checksum = false,
                "INIT" => init = true,
                "NOINIT" => init = false,
                "FORMAT" => format = true,
                "NOFORMAT" => format = false,
                "COPY_ONLY" => copy_only = true,
                "SKIP" | "NOSKIP" | "NOREWIND" | "REWIND" | "NOUNLOAD" | "UNLOAD"
                | "CONTINUE_AFTER_ERROR" | "STOP_ON_ERROR" => {}
                "NAME" => {
                    consume_eq(parser)?;
                    name = Some(parse_expr(parser)?);
                }
                "DESCRIPTION" => {
                    consume_eq(parser)?;
                    description = Some(parse_expr(parser)?);
                }
                "STATS" => {
                    if matches!(parser.peek(), Some(Token::Operator(op)) if op == "=") {
                        let _ = parser.next();
                        let _ = parse_expr(parser)?;
                    }
                }
                "BUFFERCOUNT" | "MAXTRANSFERSIZE" | "BLOCKSIZE" | "EXPIREDATE" | "RETAINDAYS"
                | "MEDIADESCRIPTION" | "MEDIANAME" => {
                    consume_eq(parser)?;
                    let _ = parse_expr(parser)?;
                }
                _ => {
                    return parser.backtrack(Expected::Description("BACKUP WITH option"));
                }
            }
            if matches!(parser.peek(), Some(Token::Comma)) {
                let _ = parser.next();
            } else {
                break;
            }
        }
    }

    Ok(Statement::Procedural(ProceduralStatement::BackupDatabase {
        database,
        database_is_var,
        disk_path,
        differential,
        compression,
        checksum,
        init,
        format,
        copy_only,
        name,
        description,
    }))
}

pub fn parse_restore_stmt(parser: &mut Parser) -> Result<Statement, ParseError> {
    let subcmd = token_word(parser.peek())
        .ok_or_else(|| parser.error(Expected::Description("RESTORE subcommand")))?;
    let _ = parser.next();

    match subcmd.as_str() {
        "HEADERONLY" => parse_restore_inspect(parser, RestoreInspectKind::HeaderOnly),
        "FILELISTONLY" => parse_restore_inspect(parser, RestoreInspectKind::FilelistOnly),
        "VERIFYONLY" => parse_restore_inspect(parser, RestoreInspectKind::VerifyOnly),
        "DATABASE" => parse_restore_database(parser),
        _ => parser.backtrack(Expected::Description(
            "DATABASE, HEADERONLY, FILELISTONLY, or VERIFYONLY",
        )),
    }
}

fn parse_restore_inspect(
    parser: &mut Parser,
    kind: RestoreInspectKind,
) -> Result<Statement, ParseError> {
    parser.expect_keyword(Keyword::From)?;
    let disk_path = parse_disk_expr(parser)?;
    let mut checksum = false;
    let mut file_number = None;

    if parser.at_keyword(Keyword::With) {
        let _ = parser.next();
        while let Some(opt) = token_word(parser.peek()) {
            let _ = parser.next();
            match opt.as_str() {
                "CHECKSUM" => checksum = true,
                "NO_CHECKSUM" => checksum = false,
                "NOUNLOAD"
                | "UNLOAD"
                | "NOREWIND"
                | "REWIND"
                | "LOADHISTORY"
                | "CONTINUE_AFTER_ERROR"
                | "STOP_ON_ERROR" => {}
                "FILE" => {
                    consume_eq(parser)?;
                    file_number = Some(parse_expr(parser)?);
                }
                "BUFFERCOUNT" | "MAXTRANSFERSIZE" => {
                    consume_eq(parser)?;
                    let _ = parse_expr(parser)?;
                }
                "STATS" => {
                    if matches!(parser.peek(), Some(Token::Operator(op)) if op == "=") {
                        let _ = parser.next();
                        let _ = parse_expr(parser)?;
                    }
                }
                _ => {
                    return parser.backtrack(Expected::Description("RESTORE WITH option"));
                }
            }
            if matches!(parser.peek(), Some(Token::Comma)) {
                let _ = parser.next();
            } else {
                break;
            }
        }
    }

    Ok(Statement::Procedural(ProceduralStatement::RestoreInspect {
        kind,
        disk_path,
        checksum,
        file_number,
    }))
}

fn parse_restore_database(parser: &mut Parser) -> Result<Statement, ParseError> {
    let (database, database_is_var) = parse_db_name_target(parser)?;
    let disk_path = if parser.at_keyword(Keyword::From) {
        let _ = parser.next();
        Some(parse_disk_expr(parser)?)
    } else {
        None
    };

    let mut replace = false;
    let mut recovery = true;
    let mut checksum = false;
    let mut file_number = None;
    let mut moves = Vec::new();

    if parser.at_keyword(Keyword::With) {
        let _ = parser.next();
        while let Some(opt) = token_word(parser.peek()) {
            let _ = parser.next();
            match opt.as_str() {
                "REPLACE" => replace = true,
                "NORECOVERY" => recovery = false,
                "RECOVERY" => recovery = true,
                "CHECKSUM" => checksum = true,
                "NO_CHECKSUM" => checksum = false,
                "MOVE" => {
                    let logical = parse_expr(parser)?;
                    consume_word(parser, "TO")?;
                    let physical = parse_expr(parser)?;
                    moves.push((logical, physical));
                }
                "NOUNLOAD"
                | "UNLOAD"
                | "NOREWIND"
                | "REWIND"
                | "KEEP_REPLICATION"
                | "KEEP_CDC"
                | "RESTRICTED_USER"
                | "CONTINUE_AFTER_ERROR"
                | "STOP_ON_ERROR" => {}
                "STATS" => {
                    if matches!(parser.peek(), Some(Token::Operator(op)) if op == "=") {
                        let _ = parser.next();
                        let _ = parse_expr(parser)?;
                    }
                }
                "FILE" => {
                    consume_eq(parser)?;
                    file_number = Some(parse_expr(parser)?);
                }
                "STANDBY" | "STOPAT" | "BUFFERCOUNT" | "MAXTRANSFERSIZE" => {
                    consume_eq(parser)?;
                    let _ = parse_expr(parser)?;
                }
                _ => {
                    return parser.backtrack(Expected::Description("RESTORE DATABASE WITH option"));
                }
            }
            if matches!(parser.peek(), Some(Token::Comma)) {
                let _ = parser.next();
            } else {
                break;
            }
        }
    }

    Ok(Statement::Procedural(
        ProceduralStatement::RestoreDatabase {
            database,
            database_is_var,
            disk_path,
            replace,
            recovery,
            checksum,
            file_number,
            moves,
        },
    ))
}

pub fn parse_dbcc_shrinkfile(parser: &mut Parser) -> Result<Statement, ParseError> {
    parser.expect_lparen()?;
    let file = parse_expr(parser)?;
    let mut target_size = None;
    if matches!(parser.peek(), Some(Token::Comma)) {
        let _ = parser.next();
        match token_word(parser.peek()).as_deref() {
            Some("EMPTYFILE" | "NOTRUNCATE" | "TRUNCATEONLY") => {
                let _ = parser.next();
            }
            _ => {
                target_size = Some(parse_expr(parser)?);
                if matches!(parser.peek(), Some(Token::Comma)) {
                    let _ = parser.next();
                    if matches!(
                        token_word(parser.peek()).as_deref(),
                        Some("EMPTYFILE" | "NOTRUNCATE" | "TRUNCATEONLY")
                    ) {
                        let _ = parser.next();
                    }
                }
            }
        }
    }
    parser.expect_rparen()?;
    let mut no_infomsgs = false;
    if parser.at_keyword(Keyword::With) {
        let _ = parser.next();
        if token_word(parser.peek()).as_deref() == Some("NO_INFOMSGS") {
            let _ = parser.next();
            no_infomsgs = true;
        }
    }
    Ok(Statement::Procedural(ProceduralStatement::DbccShrinkFile {
        file,
        target_size,
        no_infomsgs,
    }))
}

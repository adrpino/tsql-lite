use crate::parser::ast::*;
use crate::parser::error::{Expected, ParseResult};
use crate::parser::state::Parser;
use crate::parser::token::Keyword;

use super::common::parse_comma_list;
use super::parse_expr;

type WindowSpecParts = (
    Option<String>,
    Vec<Expr>,
    Vec<OrderByExpr>,
    Option<WindowFrame>,
);

fn parse_window_spec_parens(parser: &mut Parser) -> ParseResult<WindowSpecParts> {
    parser.expect_lparen()?;

    let mut base_window = None;
    if let Some(Token::Identifier(id)) = parser.peek() {
        let upper = id.to_ascii_uppercase();
        if !matches!(
            upper.as_str(),
            "PARTITION" | "ORDER" | "ROWS" | "RANGE" | "GROUPS"
        ) {
            base_window = Some(id.clone());
            let _ = parser.next();
        }
    }

    let mut partition_by = Vec::new();
    if parser.at_keyword(Keyword::Partition) {
        let _ = parser.next();
        parser.expect_keyword(Keyword::By)?;
        partition_by = parse_comma_list(parser, parse_expr)?;
    }

    let mut order_by = Vec::new();
    if parser.at_keyword(Keyword::Order) {
        let _ = parser.next();
        parser.expect_keyword(Keyword::By)?;
        order_by = parse_comma_list(
            parser,
            crate::parser::parse::statements::query::parse_order_by_expr,
        )?;
    }

    let mut frame = None;
    if let Some(Token::Keyword(kw)) = parser.peek() {
        match kw {
            Keyword::Rows => {
                let units = WindowFrameUnits::Rows;
                let _ = parser.next();
                let extent = if parser.at_keyword(Keyword::Between) {
                    let _ = parser.next();
                    let start = parse_window_frame_bound(parser)?;
                    parser.expect_keyword(Keyword::And)?;
                    let end = parse_window_frame_bound(parser)?;
                    WindowFrameExtent::Between(start, end)
                } else {
                    let bound = parse_window_frame_bound(parser)?;
                    WindowFrameExtent::Bound(bound)
                };
                frame = Some(WindowFrame::new(units, extent));
            }
            Keyword::Range => {
                let units = WindowFrameUnits::Range;
                let _ = parser.next();
                let extent = if parser.at_keyword(Keyword::Between) {
                    let _ = parser.next();
                    let start = parse_window_frame_bound(parser)?;
                    parser.expect_keyword(Keyword::And)?;
                    let end = parse_window_frame_bound(parser)?;
                    WindowFrameExtent::Between(start, end)
                } else {
                    let bound = parse_window_frame_bound(parser)?;
                    WindowFrameExtent::Bound(bound)
                };
                frame = Some(WindowFrame::new(units, extent));
            }
            Keyword::Groups => {
                let units = WindowFrameUnits::Groups;
                let _ = parser.next();
                let extent = if parser.at_keyword(Keyword::Between) {
                    let _ = parser.next();
                    let start = parse_window_frame_bound(parser)?;
                    parser.expect_keyword(Keyword::And)?;
                    let end = parse_window_frame_bound(parser)?;
                    WindowFrameExtent::Between(start, end)
                } else {
                    let bound = parse_window_frame_bound(parser)?;
                    WindowFrameExtent::Bound(bound)
                };
                frame = Some(WindowFrame::new(units, extent));
            }
            _ => {}
        }
    }

    parser.expect_rparen()?;
    Ok((base_window, partition_by, order_by, frame))
}

pub(crate) fn parse_window_over(
    parser: &mut Parser,
    name: String,
    args: Vec<Expr>,
    ignore_nulls: bool,
    has_null_treatment: bool,
) -> ParseResult<Expr> {
    parser.expect_keyword(Keyword::Over)?;
    let (base_window, partition_by, order_by, frame) =
        if matches!(parser.peek(), Some(Token::LParen)) {
            parse_window_spec_parens(parser)?
        } else if let Some(Token::Identifier(win_name)) = parser.peek() {
            let w = win_name.clone();
            let _ = parser.next();
            (Some(w), Vec::new(), Vec::new(), None)
        } else {
            return parser.backtrack(Expected::Description("window specification or window name"));
        };

    Ok(Expr::WindowFunction(Box::new(WindowFunctionExpr {
        name,
        args,
        partition_by,
        order_by,
        frame,
        ignore_nulls,
        has_null_treatment,
        used_named_window: base_window.is_some(),
        base_window,
    })))
}

pub(crate) fn parse_window_clause(parser: &mut Parser) -> ParseResult<Vec<NamedWindowDef>> {
    let mut defs = Vec::new();
    loop {
        let name = match parser.next() {
            Some(Token::Identifier(id)) => id.clone(),
            _ => return parser.backtrack(Expected::Description("window name")),
        };
        parser.expect_keyword(Keyword::As)?;
        let (base_window, partition_by, order_by, frame) = parse_window_spec_parens(parser)?;
        defs.push(NamedWindowDef {
            name,
            base_window,
            partition_by,
            order_by,
            frame,
        });
        if matches!(parser.peek(), Some(Token::Comma)) {
            let _ = parser.next();
        } else {
            break;
        }
    }
    Ok(defs)
}

fn parse_window_frame_bound(parser: &mut Parser) -> ParseResult<WindowFrameBound> {
    if parser.at_keyword(Keyword::Unbounded) {
        let _ = parser.next();
        if parser.at_keyword(Keyword::Preceding) {
            let _ = parser.next();
            return Ok(WindowFrameBound::UnboundedPreceding);
        }
        if parser.at_keyword(Keyword::Following) {
            let _ = parser.next();
            return Ok(WindowFrameBound::UnboundedFollowing);
        }
        return parser.backtrack(Expected::Description("PRECEDING or FOLLOWING"));
    }
    if parser.at_keyword(Keyword::Current) {
        let _ = parser.next();
        parser.expect_keyword(Keyword::Row)?;
        return Ok(WindowFrameBound::CurrentRow);
    }
    if let Some(Token::Number { value: n, .. }) = parser.peek() {
        let n = *n as i64;
        let _ = parser.next();
        if parser.at_keyword(Keyword::Preceding) {
            let _ = parser.next();
            return Ok(WindowFrameBound::Preceding(Some(n)));
        }
        if parser.at_keyword(Keyword::Following) {
            let _ = parser.next();
            return Ok(WindowFrameBound::Following(Some(n)));
        }
    }
    parser.backtrack(Expected::Description("window frame bound"))
}

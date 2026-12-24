use super::super::ScriptExecutor;
use crate::ast::RaiserrorStmt;
use crate::error::DbError;
use crate::executor::context::ExecutionContext;
use crate::executor::evaluator::eval_expr;

impl<'a> ScriptExecutor<'a> {
    pub(crate) fn execute_raiserror(
        &mut self,
        stmt: &RaiserrorStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<crate::executor::result::QueryResult>, DbError> {
        let msg_val = eval_expr(
            &stmt.message,
            &[],
            ctx,
            self.catalog,
            self.storage,
            self.clock,
        )?;
        let severity_val = eval_expr(
            &stmt.severity,
            &[],
            ctx,
            self.catalog,
            self.storage,
            self.clock,
        )?;
        let state_val = eval_expr(
            &stmt.state,
            &[],
            ctx,
            self.catalog,
            self.storage,
            self.clock,
        )?;

        let severity = match severity_val {
            crate::types::Value::Bit(b) => i32::from(b),
            crate::types::Value::TinyInt(v) => v as i32,
            crate::types::Value::SmallInt(v) => v as i32,
            crate::types::Value::Int(v) => v,
            crate::types::Value::BigInt(v) => v as i32,
            crate::types::Value::Decimal(raw, scale) => (raw / 10i128.pow(scale as u32)) as i32,
            _ => 16,
        };

        let state = match state_val {
            crate::types::Value::Bit(b) => u8::from(b),
            crate::types::Value::TinyInt(v) => v,
            crate::types::Value::SmallInt(v) => v.clamp(0, 255) as u8,
            crate::types::Value::Int(v) => v.clamp(0, 255) as u8,
            crate::types::Value::BigInt(v) => v.clamp(0, 255) as u8,
            crate::types::Value::Decimal(raw, scale) => {
                ((raw / 10i128.pow(scale as u32)).clamp(0, 255)) as u8
            }
            _ => 1,
        };

        let mut formatted_args = Vec::with_capacity(stmt.args.len());
        for arg in &stmt.args {
            let v = eval_expr(arg, &[], ctx, self.catalog, self.storage, self.clock)?;
            formatted_args.push(v.to_string_value());
        }

        let msg = if formatted_args.is_empty() {
            msg_val.to_string_value()
        } else {
            format_raiserror_message(&msg_val.to_string_value(), &formatted_args)
        };

        if severity >= 11 {
            // Severities 11+ are user errors; 0-10 are informational messages.
            Err(DbError::Raised {
                number: 50000,
                severity: severity.clamp(11, 25) as u8,
                state,
                message: msg,
            })
        } else {
            // Informational severity prints without aborting execution.
            ctx.session.print_output.push(msg);
            ctx.set_last_rowcount(0);
            Ok(None)
        }
    }
}

fn format_arg_with_spec(
    val: &str,
    spec: char,
    left_align: bool,
    zero_pad: bool,
    width: Option<usize>,
    precision: Option<usize>,
) -> String {
    let mut rendered = match spec {
        's' => {
            if let Some(p) = precision {
                val.chars().take(p).collect::<String>()
            } else {
                val.to_string()
            }
        }
        'x' | 'X' => match val.trim().parse::<i64>() {
            Ok(n) if spec == 'x' => format!("{n:x}"),
            Ok(n) => format!("{n:X}"),
            Err(_) => val.to_string(),
        },
        'o' => match val.trim().parse::<i64>() {
            Ok(n) => format!("{n:o}"),
            Err(_) => val.to_string(),
        },
        'u' => match val.trim().parse::<i64>() {
            Ok(n) => (n as u64).to_string(),
            Err(_) => val.to_string(),
        },
        _ => val.to_string(),
    };
    if matches!(spec, 'd' | 'i' | 'u' | 'o' | 'x' | 'X') {
        if let Some(p) = precision {
            let digits = rendered.trim_start_matches('-');
            if digits.len() < p {
                let sign = if rendered.starts_with('-') { "-" } else { "" };
                rendered = format!("{sign}{}{digits}", "0".repeat(p - digits.len()));
            }
        }
    }
    if let Some(w) = width {
        let len = rendered.chars().count();
        if len < w {
            let pad_len = w - len;
            let pad_ch = if zero_pad && !left_align && spec != 's' {
                '0'
            } else {
                ' '
            };
            let pad: String = std::iter::repeat_n(pad_ch, pad_len).collect();
            return if left_align {
                format!("{rendered}{pad}")
            } else {
                format!("{pad}{rendered}")
            };
        }
    }
    rendered
}

pub(crate) fn format_raiserror_message(template: &str, args: &[String]) -> String {
    let mut out = String::with_capacity(template.len());
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0;
    let mut arg_idx = 0;
    while i < chars.len() {
        if chars[i] != '%' || i + 1 >= chars.len() {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        if chars[i + 1] == '%' {
            out.push('%');
            i += 2;
            continue;
        }
        let mut j = i + 1;
        let mut left_align = false;
        let mut zero_pad = false;
        while j < chars.len() && matches!(chars[j], '-' | '+' | ' ' | '#' | '0') {
            if chars[j] == '-' {
                left_align = true;
            } else if chars[j] == '0' {
                zero_pad = true;
            }
            j += 1;
        }
        let width = if j < chars.len() && chars[j] == '*' {
            j += 1;
            let w = args
                .get(arg_idx)
                .and_then(|s| s.trim().parse::<i64>().ok());
            arg_idx += 1;
            match w {
                Some(v) if v < 0 => {
                    left_align = true;
                    Some(v.unsigned_abs() as usize)
                }
                Some(v) => Some(v as usize),
                None => None,
            }
        } else {
            let start = j;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            if j > start {
                chars[start..j].iter().collect::<String>().parse::<usize>().ok()
            } else {
                None
            }
        };
        let precision = if j < chars.len() && chars[j] == '.' {
            j += 1;
            if j < chars.len() && chars[j] == '*' {
                j += 1;
                let p = args
                    .get(arg_idx)
                    .and_then(|s| s.trim().parse::<usize>().ok());
                arg_idx += 1;
                p
            } else {
                let start = j;
                while j < chars.len() && chars[j].is_ascii_digit() {
                    j += 1;
                }
                if j > start {
                    chars[start..j].iter().collect::<String>().parse::<usize>().ok()
                } else {
                    Some(0)
                }
            }
        } else {
            None
        };
        if j + 2 < chars.len()
            && (chars[j] == 'I' || chars[j] == 'i')
            && chars[j + 1] == '6'
            && chars[j + 2] == '4'
        {
            j += 3;
        }
        if j < chars.len() && matches!(chars[j], 'd' | 'i' | 'o' | 's' | 'u' | 'x' | 'X') {
            if let Some(val) = args.get(arg_idx) {
                out.push_str(&format_arg_with_spec(
                    val, chars[j], left_align, zero_pad, width, precision,
                ));
            }
            arg_idx += 1;
            i = j + 1;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raiserror_handles_width_precision_and_star_args() {
        assert_eq!(
            format_raiserror_message("[%6.3s]", &["abcdef".into()]),
            "[   abc]"
        );
        assert_eq!(
            format_raiserror_message("[%*.*s]", &["6".into(), "3".into(), "abcdef".into()]),
            "[   abc]"
        );
        assert_eq!(
            format_raiserror_message("[%-5s]", &["hi".into()]),
            "[hi   ]"
        );
        assert_eq!(
            format_raiserror_message("[%05d]", &["42".into()]),
            "[00042]"
        );
        assert_eq!(
            format_raiserror_message("[%x/%X]", &["255".into(), "255".into()]),
            "[ff/FF]"
        );
    }
}

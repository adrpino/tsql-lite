use crate::error::DbError;
use crate::executor::context::ExecutionContext;
use crate::types::Value;

type SystemVarHandler = fn(&ExecutionContext) -> Value;

struct SystemVariable {
    name: &'static str,
    handler: SystemVarHandler,
}

static SYSTEM_VARIABLES: &[SystemVariable] = &[
    SystemVariable {
        name: "@@FETCH_STATUS",
        handler: |ctx| Value::Int(*ctx.session.fetch_status),
    },
    SystemVariable {
        name: "@@ROWCOUNT",
        handler: |ctx| {
            Value::Int(
                ctx.session
                    .variables
                    .get("@@ROWCOUNT")
                    .and_then(|v| v.1.to_integer_i64())
                    .unwrap_or(0) as i32,
            )
        },
    },
    SystemVariable {
        name: "@@ERROR",
        handler: |ctx| {
            let code = ctx
                .frame
                .last_error
                .as_ref()
                .map(|e| e.number())
                .unwrap_or(0);
            Value::Int(code)
        },
    },
    SystemVariable {
        name: "@@LANGUAGE",
        handler: |ctx| Value::NVarChar(ctx.options.language.clone()),
    },
    SystemVariable {
        name: "@@TEXTSIZE",
        handler: |ctx| Value::Int(ctx.options.textsize),
    },
    SystemVariable {
        name: "@@MAX_PRECISION",
        handler: |_| Value::TinyInt(38),
    },
    SystemVariable {
        name: "@@DATEFIRST",
        handler: |ctx| Value::TinyInt(ctx.options.datefirst as u8),
    },
    SystemVariable {
        name: "@@TRANCOUNT",
        handler: |ctx| Value::Int(ctx.frame.trancount as i32),
    },
    SystemVariable {
        name: "@@IDENTITY",
        handler: |ctx| match *ctx.session.last_identity {
            Some(id) => Value::Decimal(id as i128, 0),
            None => Value::Null,
        },
    },
    SystemVariable {
        name: "@@PROCID",
        handler: |ctx| match ctx.current_procid() {
            Some(id) => Value::Int(id),
            None => Value::Null,
        },
    },
    SystemVariable {
        name: "@@SERVERNAME",
        handler: |_| Value::NVarChar("localhost".into()),
    },
    SystemVariable {
        name: "@@SERVICENAME",
        handler: |_| Value::NVarChar("MSSQLSERVER".into()),
    },
    SystemVariable {
        name: "@@SPID",
        handler: |ctx| Value::SmallInt(ctx.session_id() as i16),
    },
    SystemVariable {
        name: "@@VERSION",
        handler: |ctx| Value::NVarChar(ctx.sql_version().version_string().into()),
    },
    SystemVariable {
        name: "@@OPTIONS",
        handler: |ctx| Value::Int(compute_options_bitmask(ctx)),
    },
    SystemVariable {
        name: "@@NESTLEVEL",
        handler: |ctx| Value::Int(ctx.frame.depth as i32),
    },
    SystemVariable {
        name: "@@MAX_CONNECTIONS",
        handler: |_| Value::Int(32767),
    },
    SystemVariable {
        name: "@@REMSERVER",
        handler: |_| Value::Null,
    },
    SystemVariable {
        name: "@@MICROSOFTVERSION",
        handler: |ctx| Value::Int(ctx.sql_version().microsoft_version()),
    },
];

pub(crate) fn compute_options_bitmask(ctx: &ExecutionContext) -> i32 {
    let mut bits = 0i32;
    if ctx.options.implicit_transactions {
        bits |= 2;
    }
    if ctx.options.ansi_warnings {
        bits |= 8;
    }
    if ctx.options.ansi_padding {
        bits |= 16;
    }
    if ctx.options.ansi_nulls {
        bits |= 32;
    }
    if ctx.options.arithabort {
        bits |= 64;
    }
    if ctx.options.quoted_identifier {
        bits |= 256;
    }
    if ctx.options.ansi_null_dflt_on {
        bits |= 1024;
    }
    if ctx.options.concat_null_yields_null {
        bits |= 4096;
    }
    if ctx.options.xact_abort {
        bits |= 16384;
    }
    bits
}

pub(crate) fn registered_system_variable_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = SYSTEM_VARIABLES.iter().map(|v| v.name).collect();
    names.sort_unstable();
    names
}

pub fn is_system_variable_registered(name: &str) -> bool {
    SYSTEM_VARIABLES
        .iter()
        .any(|var| var.name.eq_ignore_ascii_case(name))
}

pub(crate) fn resolve_system_variable(
    name: &str,
    ctx: &ExecutionContext,
) -> Result<Option<Value>, DbError> {
    for var in SYSTEM_VARIABLES {
        if var.name.eq_ignore_ascii_case(name) {
            return Ok(Some((var.handler)(ctx)));
        }
    }
    Ok(None)
}

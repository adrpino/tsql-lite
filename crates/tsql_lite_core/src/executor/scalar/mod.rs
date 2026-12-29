pub(crate) mod bitwise;
pub(crate) mod builtin_registry;
pub(crate) mod datetime;
pub(crate) mod logic;
pub(crate) mod math;
pub(crate) mod metadata;
pub(crate) mod string;
pub(crate) mod system;
pub(crate) mod tsql_subsystems;
pub(crate) mod udf;
pub(crate) mod vector;

/// Returns `true` if `name` (case-insensitive) is registered as a built-in scalar function.
pub fn is_builtin_scalar_registered(name: &str) -> bool {
    builtin_registry::lookup_builtin_handler(&name.to_ascii_uppercase()).is_some()
}

/// Returns a sorted list of all registered built-in scalar function names (uppercase).
pub fn registered_builtin_scalar_names() -> Vec<&'static str> {
    builtin_registry::registered_builtin_scalar_names()
}

use crate::ast::Expr;
use crate::catalog::Catalog;
use crate::error::DbError;
use crate::storage::Storage;
use crate::types::Value;

use super::aggregates::{dispatch_aggregate, is_aggregate_function};
use super::clock::Clock;
use super::context::ExecutionContext;
use super::model::ContextTable;
use super::string_norm::normalize_identifier;
use builtin_registry::{lookup_builtin_entry, lookup_system_variable};

#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_function(
    name: &str,
    args: &[Expr],
    within_group: Option<&[crate::ast::OrderByExpr]>,
    row: &[ContextTable],
    ctx: &mut ExecutionContext<'_>,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    let mut stack_buf = [0u8; 64];
    let owned_upper: String;
    let upper_str: &str = if name.is_ascii() && name.len() <= stack_buf.len() {
        for (dst, &b) in stack_buf.iter_mut().zip(name.as_bytes()) {
            *dst = b.to_ascii_uppercase();
        }
        std::str::from_utf8(&stack_buf[..name.len()]).unwrap()
    } else {
        owned_upper = normalize_identifier(name);
        owned_upper.as_str()
    };

    if is_aggregate_function(upper_str) {
        if let Some(group) = ctx.row.current_group.take() {
            let result = if let Some(ob) = within_group.filter(|v| !v.is_empty()) {
                match super::aggregates::sort_group_for_within_group(
                    &group, ob, ctx, catalog, storage, clock,
                ) {
                    Ok(effective) => dispatch_aggregate(
                        upper_str,
                        args,
                        within_group,
                        &effective,
                        ctx,
                        catalog,
                        storage,
                        clock,
                    ),
                    Err(e) => {
                        ctx.row.current_group = Some(group);
                        return Err(e);
                    }
                }
            } else {
                dispatch_aggregate(
                    upper_str,
                    args,
                    within_group,
                    &group,
                    ctx,
                    catalog,
                    storage,
                    clock,
                )
            };
            ctx.row.current_group = Some(group);
            if let Some(res) = result {
                return res;
            }
        }
    }

    // Check $PARTITION.<pf_name>(value) calls
    if let Some(pf_name) = name
        .strip_prefix("$PARTITION.")
        .or_else(|| name.strip_prefix("$partition."))
        .or_else(|| {
            if upper_str.starts_with("$PARTITION.") {
                Some(&name["$PARTITION.".len()..])
            } else {
                None
            }
        })
    {
        return tsql_subsystems::eval_partition_function(
            pf_name, args, row, ctx, catalog, storage, clock,
        );
    }

    let builtin_lookup_key = upper_str
        .strip_prefix("SYS.")
        .filter(|s| s.starts_with("FN_CDC_"))
        .unwrap_or(upper_str);
    // Check built-in functions first
    if let Some((handler, min_version)) = lookup_builtin_entry(builtin_lookup_key) {
        if ctx.sql_version() < min_version {
            return Err(if upper_str == "__TRIM_COMMA" {
                DbError::Custom {
                    class: 15,
                    number: 174,
                    message: "The trim function requires 1 argument(s).".into(),
                }
            } else if upper_str.starts_with("__TRIM_MODE_") {
                DbError::Custom {
                    class: 15,
                    number: 102,
                    message: "Incorrect syntax near 'TRIM'.".into(),
                }
            } else {
                crate::version::SqlServerVersion::msg_195(name)
            });
        }
        return handler(args, row, ctx, catalog, storage, clock);
    }

    // Check system variables (@@VAR)
    if let Some(result) = lookup_system_variable(upper_str, ctx) {
        return result;
    }

    // Handle aggregates not in grouped context
    if is_aggregate_function(upper_str) {
        return match upper_str {
            "MIN" | "MAX" => Err(DbError::Execution(
                "MIN/MAX require a FROM clause when used in scalar context (use in GROUP BY)"
                    .into(),
            )),
            _ => Err(DbError::Execution(format!(
                "{} is only supported in grouped projection",
                name
            ))),
        };
    }
    udf::eval_user_scalar_function(name, args, row, ctx, catalog, storage, clock)
}

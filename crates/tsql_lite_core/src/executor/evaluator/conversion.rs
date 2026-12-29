use crate::ast::{DataTypeSpec, Expr};
use crate::catalog::Catalog;
use crate::error::DbError;
use crate::executor::clock::Clock;
use crate::executor::context::ExecutionContext;
use crate::executor::model::ContextTable;
use crate::executor::type_mapping::resolve_data_type_spec;
use crate::executor::value_ops::{
    coerce_value_to_type_with_options, convert_with_style, CoercionOptions,
};
use crate::storage::Storage;
use crate::types::{DataType, Value};

use super::eval_expr;

fn temporal_scale_from_spec(spec: &DataTypeSpec) -> Option<u8> {
    match spec {
        DataTypeSpec::Time(s) | DataTypeSpec::DateTime2(s) | DataTypeSpec::DateTimeOffset(s) => {
            Some(s.unwrap_or(7))
        }
        _ => None,
    }
}

fn infer_coercion_options<'a>(
    src_expr: &Expr,
    target_spec: &DataTypeSpec,
    row: &[ContextTable],
    ctx: &'a ExecutionContext<'a>,
) -> CoercionOptions<'a> {
    let mut opts = CoercionOptions {
        dateformat: &ctx.options.dateformat,
        target_temporal_scale: temporal_scale_from_spec(target_spec),
        source_temporal_scale: None,
        source_decimal_precision: None,
        source_is_xml: false,
    };
    match src_expr {
        Expr::Cast { target, .. }
        | Expr::TryCast { target, .. }
        | Expr::Convert { target, .. }
        | Expr::TryConvert { target, .. } => match target {
            DataTypeSpec::Xml => opts.source_is_xml = true,
            DataTypeSpec::Decimal(p, _) | DataTypeSpec::Numeric(p, _) => {
                opts.source_decimal_precision = Some(*p);
            }
            DataTypeSpec::Time(s)
            | DataTypeSpec::DateTime2(s)
            | DataTypeSpec::DateTimeOffset(s) => {
                opts.source_temporal_scale = Some(s.unwrap_or(7));
            }
            _ => {}
        },
        Expr::Identifier(name) if name.starts_with('@') => {
            if let Some((ty, _)) = ctx.session.variables.get(&name.to_uppercase()) {
                match ty {
                    DataType::Xml => opts.source_is_xml = true,
                    DataType::Decimal { precision, .. } => {
                        opts.source_decimal_precision = Some(*precision);
                    }
                    _ => {}
                }
            }
        }
        Expr::Identifier(col) => {
            if let Some(ty) = row.iter().find_map(|ct| {
                ct.table
                    .columns
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(col))
                    .map(|c| &c.data_type)
            }) {
                match ty {
                    DataType::Xml => opts.source_is_xml = true,
                    DataType::Decimal { precision, .. } => {
                        opts.source_decimal_precision = Some(*precision);
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    opts
}

pub(crate) fn eval_conversion_expr(
    expr: &Expr,
    row: &[ContextTable],
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
    storage: &dyn Storage,
    clock: &dyn Clock,
) -> Result<Value, DbError> {
    match expr {
        Expr::IsNull(inner) => Ok(Value::Bit(
            eval_expr(inner, row, ctx, catalog, storage, clock)?.is_null(),
        )),
        Expr::IsNotNull(inner) => Ok(Value::Bit(
            !eval_expr(inner, row, ctx, catalog, storage, clock)?.is_null(),
        )),
        Expr::Cast { expr, target } => {
            crate::executor::type_mapping::check_type_spec_version(target, ctx.sql_version(), true)?;
            let value = eval_expr(expr, row, ctx, catalog, storage, clock)?;
            let runtime_ty = resolve_data_type_spec(target, catalog);
            let opts = infer_coercion_options(expr, target, row, ctx);
            let coerced = coerce_value_to_type_with_options(value, &runtime_ty, opts)?;
            Ok(truncate_cast_string(coerced, &runtime_ty))
        }
        Expr::TryCast { expr, target } => {
            crate::executor::type_mapping::check_type_spec_version(target, ctx.sql_version(), true)?;
            let value = eval_expr(expr, row, ctx, catalog, storage, clock)?;
            let runtime_ty = resolve_data_type_spec(target, catalog);
            let opts = infer_coercion_options(expr, target, row, ctx);
            match coerce_value_to_type_with_options(value, &runtime_ty, opts) {
                Ok(v) => Ok(truncate_cast_string(v, &runtime_ty)),
                Err(err @ DbError::Custom { number: 529, .. }) => Err(err),
                Err(_) => Ok(Value::Null),
            }
        }
        Expr::Convert {
            target,
            expr,
            style,
        } => {
            crate::executor::type_mapping::check_type_spec_version(target, ctx.sql_version(), true)?;
            let value = eval_expr(expr, row, ctx, catalog, storage, clock)?;
            let runtime_ty = resolve_data_type_spec(target, catalog);
            let coerced = if let Some(style_code) = style {
                convert_with_style(value, &runtime_ty, *style_code, &ctx.options.dateformat)?
            } else {
                let opts = infer_coercion_options(expr, target, row, ctx);
                coerce_value_to_type_with_options(value, &runtime_ty, opts)?
            };
            Ok(truncate_cast_string(coerced, &runtime_ty))
        }
        Expr::TryConvert {
            target,
            expr,
            style,
        } => {
            crate::executor::type_mapping::check_type_spec_version(target, ctx.sql_version(), true)?;
            let value = eval_expr(expr, row, ctx, catalog, storage, clock)?;
            let runtime_ty = resolve_data_type_spec(target, catalog);
            let result = if let Some(style_code) = style {
                convert_with_style(value, &runtime_ty, *style_code, &ctx.options.dateformat)
            } else {
                let opts = infer_coercion_options(expr, target, row, ctx);
                coerce_value_to_type_with_options(value, &runtime_ty, opts)
            };
            match result {
                Ok(v) => Ok(truncate_cast_string(v, &runtime_ty)),
                Err(err @ DbError::Custom { number: 529, .. }) => Err(err),
                Err(_) => Ok(Value::Null),
            }
        }
        _ => Err(DbError::Execution(
            "eval_conversion_expr called with non-conversion expression".into(),
        )),
    }
}

fn truncate_cast_string(val: Value, ty: &crate::types::DataType) -> Value {
    let limit = match ty {
        crate::types::DataType::VarChar { max_len }
        | crate::types::DataType::NVarChar { max_len }
            if *max_len < u16::MAX =>
        {
            Some(*max_len as usize)
        }
        crate::types::DataType::Char { len } | crate::types::DataType::NChar { len } => {
            Some(*len as usize)
        }
        _ => None,
    };
    let Some(limit) = limit else {
        return val;
    };
    match val {
        Value::VarChar(s) => Value::VarChar(s.chars().take(limit).collect()),
        Value::NVarChar(s) => Value::NVarChar(s.chars().take(limit).collect()),
        Value::Char(s) => Value::Char(s.chars().take(limit).collect()),
        Value::NChar(s) => Value::NChar(s.chars().take(limit).collect()),
        other => other,
    }
}

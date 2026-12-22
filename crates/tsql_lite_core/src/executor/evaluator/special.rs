use crate::ast::Expr;
use crate::catalog::Catalog;
use crate::error::DbError;
use crate::executor::context::ExecutionContext;
use crate::types::Value;

pub(crate) fn eval_special_runtime_expr(
    expr: &Expr,
    ctx: &mut ExecutionContext,
    catalog: &dyn Catalog,
) -> Result<Value, DbError> {
    match expr {
        Expr::WindowFunction { .. } => {
            let key = format!("{:?}", expr);
            if let Some(val) = ctx.get_window_value(&key) {
                Ok(val)
            } else {
                Err(DbError::Custom {
                    class: 15,
                    number: 4108,
                    message:
                        "Windowed functions can only appear in the SELECT or ORDER BY clauses."
                            .into(),
                })
            }
        }
        Expr::NextValueFor { sequence_name } => {
            let schema = sequence_name.schema_or_dbo();
            let val = catalog.next_sequence_value_shared(schema, &sequence_name.name)?;
            Ok(Value::BigInt(val))
        }
        _ => Err(DbError::Execution(
            "eval_special_runtime_expr called with non-special expression".into(),
        )),
    }
}

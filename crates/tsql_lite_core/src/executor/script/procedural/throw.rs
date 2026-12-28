use super::super::ScriptExecutor;
use crate::ast::statements::procedural::ThrowStmt;
use crate::error::DbError;
use crate::executor::context::ExecutionContext;
use crate::executor::evaluator::eval_expr;

impl<'a> ScriptExecutor<'a> {
    pub(crate) fn execute_throw(
        &mut self,
        stmt: &ThrowStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> Result<Option<crate::executor::result::QueryResult>, DbError> {
        if stmt.error_number.is_none() {
        if let Some(ref err) = ctx.frame.last_error {
            return Err(err.clone());
        }
        return Err(DbError::Custom {
            class: 15,
            number: 10704,
            message: "To rethrow an error, a THROW statement must be used inside a CATCH block. Insert the THROW statement inside a CATCH block, or add error parameters to the THROW statement.".into(),
        });
        }
        let error_number = eval_expr(
            stmt.error_number.as_ref().unwrap(),
            &[],
            ctx,
            self.catalog,
            self.storage,
            self.clock,
        )?;
        let message = eval_expr(
            stmt.message.as_ref().unwrap(),
            &[],
            ctx,
            self.catalog,
            self.storage,
            self.clock,
        )?;
        let state_val = eval_expr(
            stmt.state.as_ref().unwrap(),
            &[],
            ctx,
            self.catalog,
            self.storage,
            self.clock,
        )?;
        let state = state_val.to_integer_i64().unwrap_or(1).clamp(0, 255) as u8;
        let msg = message.to_string_value().to_string();
        let err_num = error_number.to_integer_i64().unwrap_or(50000);
        if !(50_000..=2_147_483_647).contains(&err_num) {
            return Err(DbError::Custom {
                class: 16,
                number: 35100,
                message: "Error number 50000 or greater is required for THROW statement.".into(),
            });
        }
        Err(DbError::Raised {
            number: err_num as i32,
            severity: 16,
            state,
            message: msg,
        })
    }
}

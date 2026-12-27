use super::super::ScriptExecutor;
use crate::ast::TryCatchStmt;
use crate::error::StmtResult;
use crate::executor::context::ExecutionContext;
use crate::executor::result::QueryResult;

impl<'a> ScriptExecutor<'a> {
    pub(crate) fn execute_try_catch(
        &mut self,
        stmt: &TryCatchStmt,
        ctx: &mut ExecutionContext<'_>,
    ) -> StmtResult<Option<QueryResult>> {
        match self.execute_batch(&stmt.try_body, ctx) {
            Ok(outcome) => {
                // Control flow signals pass through TRY...CATCH unchanged
                if outcome.is_control_flow() {
                    return Ok(outcome);
                }
                ctx.set_last_rowcount(0);
                Ok(outcome)
            }
            Err(e) => {
                // SQL Server 2019 does not catch BULK INSERT file-access errors (Msg 4860) in TRY...CATCH.
                if e.number() == 4860 {
                    return Err(e);
                }
                // Under SET XACT_ABORT ON, an error inside an active transaction entering
                // CATCH dooms the transaction (XACT_STATE() = -1) until a full ROLLBACK.
                if ctx.options.xact_abort && ctx.frame.trancount > 0 {
                    ctx.frame.xact_state = -1;
                }
                // Store error for ERROR_* functions
                ctx.frame.last_error = Some(e);
                ctx.set_last_rowcount(0);

                // Execute CATCH block
                let catch_res = self.execute_batch(&stmt.catch_body, ctx)?;
                if !catch_res.is_control_flow() {
                    ctx.set_last_rowcount(0);
                }
                Ok(catch_res)
            }
        }
    }
}

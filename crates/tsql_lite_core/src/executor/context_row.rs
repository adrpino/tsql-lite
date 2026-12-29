use crate::executor::context::RowContext;
use crate::executor::model::JoinedRow;
use crate::types::Value;

impl RowContext {
    pub fn fork(&self) -> Self {
        // Subqueries / inner frames never read the outer query's window result map,
        // so dropping it here avoids O(N^2) cloning of all window rows per subquery row.
        Self {
            outer_stack: self.outer_stack.clone(),
            apply_stack: self.apply_stack.clone(),
            current_group: self.current_group.clone(),
            window_context: None,
            ctes: self.ctes.clone(),
        }
    }

    pub fn push_apply_row(&mut self, row: JoinedRow) {
        self.apply_stack.push(row);
    }

    pub fn pop_apply_row(&mut self) {
        self.apply_stack.pop();
    }

    pub(crate) fn pop_apply_row_owned(&mut self) -> Option<JoinedRow> {
        self.apply_stack.pop()
    }

    #[inline]
    pub fn get_window_value(&self, expr: &crate::ast::Expr) -> Option<Value> {
        self.window_context.as_ref().and_then(|wc| wc.get(expr))
    }
}

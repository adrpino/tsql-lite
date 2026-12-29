use crate::ast::data_types::DataTypeSpec;
use crate::ast::statements::query::OrderByExpr;
#[cfg(feature = "checkpoint")]
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "checkpoint", derive(Serialize, Deserialize))]
pub enum Expr {
    Identifier(String),
    QualifiedIdentifier(Vec<String>),
    Wildcard,
    QualifiedWildcard(Vec<String>),
    Integer(i64),
    FloatLiteral(String),
    BinaryLiteral(Vec<u8>),
    String(String),
    UnicodeString(String),
    Null,
    FunctionCall {
        name: String,
        args: Vec<Expr>,
        #[cfg_attr(feature = "checkpoint", serde(default))]
        within_group: Option<Box<Vec<OrderByExpr>>>,
    },
    Binary {
        left: Box<Expr>,
        op: BinaryOp,
        right: Box<Expr>,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    IsNull(Box<Expr>),
    IsNotNull(Box<Expr>),
    Cast {
        expr: Box<Expr>,
        target: DataTypeSpec,
    },
    TryCast {
        expr: Box<Expr>,
        target: DataTypeSpec,
    },
    Convert {
        target: DataTypeSpec,
        expr: Box<Expr>,
        style: Option<i32>,
    },
    TryConvert {
        target: DataTypeSpec,
        expr: Box<Expr>,
        style: Option<i32>,
    },
    Case {
        operand: Option<Box<Expr>>,
        when_clauses: Vec<WhenClause>,
        else_result: Option<Box<Expr>>,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        escape: Option<Box<Expr>>,
        negated: bool,
    },
    WindowFunction(Box<WindowFunctionExpr>),
    Subquery(Box<crate::ast::statements::query::SelectStmt>),
    Exists {
        subquery: Box<crate::ast::statements::query::SelectStmt>,
        negated: bool,
    },
    InSubquery {
        expr: Box<Expr>,
        subquery: Box<crate::ast::statements::query::SelectStmt>,
        negated: bool,
    },
    NextValueFor {
        sequence_name: Box<crate::ast::ObjectName>,
        #[cfg_attr(feature = "checkpoint", serde(default))]
        over_order_by: Vec<OrderByExpr>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "checkpoint", derive(Serialize, Deserialize))]
pub struct WindowFunctionExpr {
    pub func: WindowFunc,
    pub args: Vec<Expr>,
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderByExpr>,
    pub frame: Option<WindowFrame>,
    /// Packed boolean flags: bit 0 = `ignore_nulls`, bit 1 = `has_null_treatment`,
    /// bit 2 = `used_named_window`. Kept as a single byte to preserve `WindowFunctionExpr`
    /// size and `PartialEq`/`Debug` hot-path speed.
    #[cfg_attr(feature = "checkpoint", serde(default))]
    pub window_flags: u8,
}

impl WindowFunctionExpr {
    pub const FLAG_IGNORE_NULLS: u8 = 0x01;
    pub const FLAG_HAS_NULL_TREATMENT: u8 = 0x02;
    pub const FLAG_USED_NAMED_WINDOW: u8 = 0x04;

    #[inline]
    pub const fn ignore_nulls(&self) -> bool {
        (self.window_flags & Self::FLAG_IGNORE_NULLS) != 0
    }

    #[inline]
    pub const fn has_null_treatment(&self) -> bool {
        (self.window_flags & Self::FLAG_HAS_NULL_TREATMENT) != 0
    }

    #[inline]
    pub const fn used_named_window(&self) -> bool {
        (self.window_flags & Self::FLAG_USED_NAMED_WINDOW) != 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "checkpoint", derive(Serialize, Deserialize))]
pub struct WhenClause {
    pub condition: Expr,
    pub result: Expr,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "checkpoint", derive(Serialize, Deserialize))]
pub enum WindowFunc {
    RowNumber,
    Rank,
    DenseRank,
    NTile,
    Lag,
    Lead,
    FirstValue,
    LastValue,
    PercentileCont,
    PercentileDisc,
    PercentileRank,
    CumeDist,
    Aggregate(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "checkpoint", derive(Serialize, Deserialize))]
pub struct WindowFrame {
    pub units: WindowFrameUnits,
    pub extent: WindowFrameExtent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "checkpoint", derive(Serialize, Deserialize))]
pub enum WindowFrameUnits {
    Rows,
    Range,
    Groups,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "checkpoint", derive(Serialize, Deserialize))]
pub enum WindowFrameExtent {
    Bound(WindowFrameBound),
    Between(WindowFrameBound, WindowFrameBound),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "checkpoint", derive(Serialize, Deserialize))]
pub enum WindowFrameBound {
    UnboundedPreceding,
    Preceding(Option<i64>),
    CurrentRow,
    Following(Option<i64>),
    UnboundedFollowing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "checkpoint", derive(Serialize, Deserialize))]
pub enum UnaryOp {
    Negate,
    Not,
    BitwiseNot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "checkpoint", derive(Serialize, Deserialize))]
pub enum BinaryOp {
    Eq,
    NotEq,
    Gt,
    Lt,
    Gte,
    Lte,
    And,
    Or,
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulo,
    BitwiseAnd,
    BitwiseOr,
    BitwiseXor,
}

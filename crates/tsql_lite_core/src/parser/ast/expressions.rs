use super::common::DataType;
use super::statements::query::{OrderByExpr, SelectStmt};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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
    Like,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnaryOp {
    Negate,
    Not,
    BitwiseNot,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Expr {
    Identifier(String),
    QualifiedIdentifier(Vec<String>),
    Variable(String),
    Wildcard,
    QualifiedWildcard(Vec<String>),
    Integer(i64),
    Float(String),
    String(String),
    UnicodeString(String),
    BinaryLiteral(Vec<u8>),
    Null,
    Bool(bool),
    FunctionCall {
        name: String,
        args: Vec<Expr>,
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
    Cast {
        expr: Box<Expr>,
        target: DataType,
    },
    Convert {
        target: DataType,
        expr: Box<Expr>,
        style: Option<i32>,
    },
    Case {
        operand: Option<Box<Expr>>,
        when_clauses: Vec<WhenClause>,
        else_result: Option<Box<Expr>>,
    },
    Subquery(Box<SelectStmt>),
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    InSubquery {
        expr: Box<Expr>,
        subquery: Box<SelectStmt>,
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
    IsNull(Box<Expr>),
    IsNotNull(Box<Expr>),
    Exists {
        subquery: Box<SelectStmt>,
        negated: bool,
    },
    TryCast {
        expr: Box<Expr>,
        target: DataType,
    },
    TryConvert {
        target: DataType,
        expr: Box<Expr>,
        style: Option<i32>,
    },
    WindowFunction(Box<WindowFunctionExpr>),
    NextValueFor {
        sequence_name: Vec<String>,
        over_order_by: Vec<OrderByExpr>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WindowFunctionExpr {
    pub name: String,
    pub args: Vec<Expr>,
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderByExpr>,
    pub frame: Option<WindowFrame>,
    pub ignore_nulls: bool,
    pub has_null_treatment: bool,
    pub used_named_window: bool,
    pub base_window: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NamedWindowDef {
    pub name: String,
    pub base_window: Option<String>,
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderByExpr>,
    pub frame: Option<WindowFrame>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WindowFrame {
    pub units: WindowFrameUnits,
    pub extent: WindowFrameExtent,
}

impl WindowFrame {
    pub fn new(units: WindowFrameUnits, extent: WindowFrameExtent) -> Self {
        Self { units, extent }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowFrameUnits {
    Rows,
    Range,
    Groups,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WindowFrameExtent {
    Bound(WindowFrameBound),
    Between(WindowFrameBound, WindowFrameBound),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WindowFrameBound {
    UnboundedPreceding,
    Preceding(Option<i64>),
    CurrentRow,
    Following(Option<i64>),
    UnboundedFollowing,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WhenClause {
    pub condition: Expr,
    pub result: Expr,
}

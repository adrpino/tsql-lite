#[cfg(feature = "checkpoint")]
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "checkpoint", derive(Serialize, Deserialize))]
pub enum DataTypeSpec {
    Bit,
    TinyInt,
    SmallInt,
    Int,
    BigInt,
    Float,
    Decimal(u8, u8),
    Money,
    SmallMoney,
    Char(u16),
    VarChar(u16),
    NChar(u16),
    NVarChar(u16),
    Binary(u16),
    VarBinary(u16),
    Vector(u16),
    Date,
    Time(Option<u8>),
    DateTime,
    DateTime2(Option<u8>),
    SmallDateTime,
    DateTimeOffset(Option<u8>),
    UniqueIdentifier,
    SqlVariant,
    Numeric(u8, u8),
    Xml,
    RowVersion,
    Custom(Box<crate::ast::ObjectName>),
}

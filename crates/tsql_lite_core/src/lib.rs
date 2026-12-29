pub mod ast;
pub mod catalog;
pub mod error;
pub mod executor;
pub mod parser;
pub mod storage;
pub mod types;
pub mod version;
#[doc(hidden)]
pub mod version_matrix;

pub use error::{DbError, ErrorClass, StmtOutcome, StmtResult};
pub use version::SqlServerVersion;
pub use executor::database::RandomSeed;
#[cfg(feature = "checkpoint")]
pub use executor::database::CheckpointManager;
pub use executor::database::{SqlAnalyzer, StatementExecutor};
pub use executor::database::{Database, DatabaseInner, Engine, EngineInner};
#[cfg(feature = "persistence")]
pub use executor::database::{PersistentDatabase, PersistentEngine};
pub use executor::durability::{
    DurabilitySink, DurabilityWriter, InMemoryDurability, NoopDurability, RecoveryCheckpoint,
    RecoveryReader,
};
pub use executor::engine::SessionId;
pub use executor::random::{RandomProvider, SeededRandom, ThreadRng};
pub use executor::result::{BatchResultItem, QueryResult};
pub use executor::session::SessionManager;
pub use executor::tooling::{
    ExecutionTrace, ExplainOperator, ExplainPlan, SessionOptions, SourceSpan, StatementSlice,
    TraceStatementEvent,
};
pub use parser::{parse_batch, parse_sql};

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::catalog::Catalog;
use crate::error::DbError;
use crate::storage::Storage;
use crate::types::Value;

use super::clock::{Clock, SystemClock};
use super::context::Variables;
use super::durability::{DurabilitySink, NoopDurability};
use super::journal::{Journal, NoopJournal};
use super::locks::{LockTable, SessionId, TxWorkspace};
use super::tooling::SessionOptions;
use super::transaction::TransactionManager;
#[cfg(feature = "checkpoint")]
use super::wal::Wal;

pub trait SessionManager {
    fn create_session(&self) -> SessionId;
    fn reset_session(&self, session_id: SessionId) -> Result<(), DbError>;
    fn close_session(&self, session_id: SessionId) -> Result<(), DbError>;
    fn set_session_journal(
        &self,
        session_id: SessionId,
        journal: Box<dyn Journal>,
    ) -> Result<(), DbError>;
    fn session_cancel_flag(
        &self,
        _session_id: SessionId,
    ) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        None
    }
    fn take_print_output(&self, _session_id: SessionId) -> Vec<String> {
        Vec::new()
    }
}

#[derive(Debug, Clone)]
pub struct IdentityState {
    pub(crate) last_identity: Option<i64>,
    pub(crate) scope_stack: Vec<Option<i64>>,
}

impl Default for IdentityState {
    fn default() -> Self {
        Self::new()
    }
}

impl IdentityState {
    pub fn new() -> Self {
        Self {
            last_identity: None,
            scope_stack: vec![None],
        }
    }
    pub fn reset(&mut self) {
        self.last_identity = None;
        self.scope_stack = vec![None];
    }
}

#[derive(Debug, Clone)]
pub struct TableState {
    pub(crate) temp_map: HashMap<String, String>,
    pub(crate) var_map: HashMap<String, String>,
    pub(crate) var_counter: u64,
}

impl Default for TableState {
    fn default() -> Self {
        Self::new()
    }
}

impl TableState {
    pub fn new() -> Self {
        Self {
            temp_map: HashMap::new(),
            var_map: HashMap::new(),
            var_counter: 0,
        }
    }
    pub fn reset(&mut self) {
        self.temp_map.clear();
        self.var_map.clear();
        self.var_counter = 0;
    }
}

#[derive(Debug, Clone)]
pub struct BulkLoadState {
    pub active: bool,
    pub table: Option<crate::ast::ObjectName>,
    pub columns: Option<Vec<crate::ast::statements::ddl::ColumnSpec>>,
    pub received_metadata: bool,
}

impl Default for BulkLoadState {
    fn default() -> Self {
        Self::new()
    }
}

impl BulkLoadState {
    pub fn new() -> Self {
        Self {
            active: false,
            table: None,
            columns: None,
            received_metadata: false,
        }
    }
    pub fn reset(&mut self) {
        self.active = false;
        self.table = None;
        self.columns = None;
        self.received_metadata = false;
    }
}

#[derive(Debug, Clone)]
pub struct CursorState {
    pub(crate) map: HashMap<String, super::model::Cursor>,
    pub(crate) fetch_status: i32,
    pub(crate) next_cursor_handle: i32,
    pub(crate) handle_map: HashMap<i32, String>,
}

impl Default for CursorState {
    fn default() -> Self {
        Self::new()
    }
}

impl CursorState {
    pub fn new() -> Self {
        Self {
            map: HashMap::new(),
            fetch_status: -1,
            next_cursor_handle: 1,
            handle_map: HashMap::new(),
        }
    }
    pub fn reset(&mut self) {
        self.map.clear();
        self.fetch_status = -1;
        self.next_cursor_handle = 1;
        self.handle_map.clear();
    }
}

#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    pub variables: Variables,
    pub identities: IdentityState,
    pub tables: TableState,
    pub cursors: CursorState,
    pub options: SessionOptions,
    pub random_state: u64,
    pub context_info: Vec<u8>,
    pub session_context: HashMap<String, (Value, bool)>,
}

#[derive(Debug, Clone)]
pub struct DiagnosticsState {
    pub(crate) print_output: Vec<String>,
    pub(crate) result_set_sink:
        Option<std::sync::Arc<parking_lot::Mutex<Vec<super::result::QueryResult>>>>,
    pub(crate) insert_exec_depth: usize,
}

impl Default for DiagnosticsState {
    fn default() -> Self {
        Self::new()
    }
}

impl DiagnosticsState {
    pub fn new() -> Self {
        Self {
            print_output: Vec::new(),
            result_set_sink: None,
            insert_exec_depth: 0,
        }
    }
    pub fn reset(&mut self) {
        self.print_output.clear();
        self.result_set_sink = None;
        self.insert_exec_depth = 0;
    }
}

pub(crate) type VirtualTableCacheEntry = (
    std::sync::Arc<crate::catalog::TableDef>,
    super::model::SharedVirtualRows,
);
pub(crate) type VirtualTableCache = HashMap<(String, String), VirtualTableCacheEntry>;

/// Exact, collision-free key for statement-scoped correlated subquery memoization.
/// Preserves exact integer variants and raw string bytes (case & trailing spaces) so
/// cached results match SQL Server even when the subquery projects an outer value directly.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum MemoKey {
    Null,
    Bit(bool),
    TinyInt(u8),
    SmallInt(i16),
    Int(i32),
    BigInt(i64),
    Decimal(i128, u8),
    Float(u64),
    Char(String),
    VarChar(String),
    NChar(String),
    NVarChar(String),
    Date(chrono::NaiveDate),
    DateTime(chrono::NaiveDateTime),
    DateTime2(chrono::NaiveDateTime),
    SmallDateTime(chrono::NaiveDateTime),
    Time(chrono::NaiveTime),
    DateTimeOffset(String),
    UniqueIdentifier(uuid::Uuid),
    Binary(Vec<u8>),
    VarBinary(Vec<u8>),
}

impl MemoKey {
    pub(crate) fn from_value(v: &Value) -> Option<Self> {
        Some(match v {
            Value::Null => Self::Null,
            Value::Bit(b) => Self::Bit(*b),
            Value::TinyInt(n) => Self::TinyInt(*n),
            Value::SmallInt(n) => Self::SmallInt(*n),
            Value::Int(n) => Self::Int(*n),
            Value::BigInt(n) => Self::BigInt(*n),
            Value::Decimal(raw, scale) => Self::Decimal(*raw, *scale),
            Value::Float(bits) => {
                let f = f64::from_bits(*bits);
                if f.is_nan() {
                    return None;
                }
                Self::Float(if f == 0.0 { 0.0f64.to_bits() } else { *bits })
            }
            Value::Char(s) => Self::Char(s.clone()),
            Value::VarChar(s) => Self::VarChar(s.clone()),
            Value::NChar(s) => Self::NChar(s.clone()),
            Value::NVarChar(s) => Self::NVarChar(s.clone()),
            Value::Date(d) => Self::Date(*d),
            Value::DateTime(dt) => Self::DateTime(*dt),
            Value::DateTime2(dt) => Self::DateTime2(*dt),
            Value::SmallDateTime(dt) => Self::SmallDateTime(*dt),
            Value::Time(t) => Self::Time(*t),
            Value::DateTimeOffset(s) => Self::DateTimeOffset(s.clone()),
            Value::UniqueIdentifier(u) => Self::UniqueIdentifier(*u),
            Value::Binary(b) => Self::Binary(b.clone()),
            Value::VarBinary(b) => Self::VarBinary(b.clone()),
            _ => return None,
        })
    }
}

#[derive(Debug)]
pub(crate) struct CachedInSet {
    pub(crate) inner_set: HashSet<super::value_ops::SqlHashKey>,
    pub(crate) inner_family: Option<super::value_ops::HashKeyFamily>,
    pub(crate) has_null: bool,
}

#[derive(Debug)]
pub(crate) struct CachedQuantBounds {
    pub(crate) min_val: Option<Value>,
    pub(crate) max_val: Option<Value>,
    pub(crate) family: Option<super::value_ops::HashKeyFamily>,
    pub(crate) has_null: bool,
    pub(crate) is_empty: bool,
}

#[derive(Debug)]
pub(crate) struct CachedSubquery {
    pub(crate) result: Arc<super::result::QueryResult>,
    pub(crate) in_set: Option<CachedInSet>,
    pub(crate) quant_bounds: Option<CachedQuantBounds>,
}

#[derive(Debug, Clone)]
pub(crate) enum UncorrCacheEntry {
    Uncacheable,
    Cached(Arc<CachedSubquery>),
}

#[derive(Debug, Clone)]
pub(crate) enum CorrCacheEntry {
    Uncacheable,
    Memoized {
        outer_exprs: Vec<crate::ast::Expr>,
        queries: HashMap<Vec<MemoKey>, Arc<CachedSubquery>>,
        exists: HashMap<Vec<MemoKey>, bool>,
    },
}

/// Statement-scoped, zero-mutex cache for uncorrelated and correlated subqueries.
/// Created at the outermost query/DML boundary and dropped immediately on exit so
/// DDL/DML changes are always visible and AST pointer keys are valid for the whole scope.
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionSubqueryCache {
    pub(crate) validated: HashSet<usize>,
    pub(crate) uncorrelated: HashMap<usize, UncorrCacheEntry>,
    pub(crate) correlated: HashMap<usize, CorrCacheEntry>,
}

#[derive(Debug, Clone, Default)]
pub struct SessionExtras {
    pub(crate) impersonation_stack: Vec<String>,
    pub(crate) xml_documents: HashMap<i32, String>,
    pub(crate) next_xml_handle: i32,
    pub(crate) mutation_target_id: Option<u32>,
    pub(crate) app_locks: super::applock::SharedAppLocks,
    pub(crate) cancel_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub(crate) row_locks: Option<super::locks::row_runtime::RowLockRuntime>,
    pub(crate) host_temp_scopes: Vec<Vec<(String, Option<String>, String)>>,
    pub(crate) in_rls_predicate: bool,
    /// Statement-scoped cache of virtual metadata tables (e.g. `sys.objects`, `sys.all_columns`),
    /// active only during a single query or DML statement so DDL changes are always visible.
    pub(crate) virtual_table_cache: Option<VirtualTableCache>,
    /// Statement-scoped cache for uncorrelated and correlated subqueries (zero mutex).
    pub(crate) query_subquery_cache: Option<SessionSubqueryCache>,
    /// Per-row cache so multiple `NEXT VALUE FOR seq` references in the same SELECT row
    /// return the same sequence value (SQL Server increments a sequence once per row).
    pub(crate) row_sequence_cache: Option<Vec<(String, String, i64)>>,
    /// Lowercased savepoint names currently owned by the outer session transaction manager.
    pub(crate) outer_savepoints: Vec<String>,
}

impl SessionExtras {
    pub fn new() -> Self {
        Self {
            impersonation_stack: Vec::new(),
            xml_documents: HashMap::new(),
            next_xml_handle: 1,
            mutation_target_id: None,
            app_locks: super::applock::SharedAppLocks::new(),
            cancel_flag: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            row_locks: None,
            host_temp_scopes: Vec::new(),
            in_rls_predicate: false,
            virtual_table_cache: None,
            query_subquery_cache: None,
            row_sequence_cache: None,
            outer_savepoints: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.impersonation_stack.clear();
        self.host_temp_scopes.clear();
        self.xml_documents.clear();
        self.next_xml_handle = 1;
        self.mutation_target_id = None;
        self.cancel_flag
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.row_locks = None;
        self.in_rls_predicate = false;
        self.virtual_table_cache = None;
        self.query_subquery_cache = None;
        self.row_sequence_cache = None;
        self.outer_savepoints.clear();
    }
}

pub struct SessionRuntime<C, S> {
    pub(crate) clock: Box<dyn Clock>,
    pub(crate) tx_manager: TransactionManager<C, S, SessionSnapshot>,
    pub(crate) journal: Box<dyn Journal>,
    pub(crate) variables: Variables,
    pub(crate) identities: IdentityState,
    pub(crate) tables: TableState,
    pub(crate) cursors: CursorState,
    pub(crate) diagnostics: DiagnosticsState,
    pub(crate) workspace: Option<TxWorkspace<C, S>>,
    pub(crate) options: SessionOptions,
    pub(crate) random_state: u64,
    pub(crate) current_database: String,
    pub(crate) original_database: String,
    pub(crate) user: Option<String>,
    pub(crate) app_name: Option<String>,
    pub(crate) host_name: Option<String>,
    pub(crate) context_info: Vec<u8>,
    pub(crate) session_context: HashMap<String, (Value, bool)>,
    pub(crate) bulk_load: BulkLoadState,
    pub(crate) extras: SessionExtras,
}

impl<C, S> SessionRuntime<C, S>
where
    C: Catalog + Clone + 'static,
    S: Storage + Clone + 'static + Default,
{
    pub(crate) fn new() -> Self {
        Self {
            clock: Box::new(SystemClock),
            tx_manager: TransactionManager::default(),
            journal: Box::new(NoopJournal),
            variables: Variables::new(),
            identities: IdentityState::new(),
            tables: TableState::new(),
            cursors: CursorState::new(),
            diagnostics: DiagnosticsState::new(),
            workspace: None,
            options: SessionOptions::default(),
            random_state: 1,
            current_database: "master".to_string(),
            original_database: "master".to_string(),
            user: None,
            app_name: None,
            host_name: None,
            context_info: Vec::new(),
            session_context: HashMap::new(),
            bulk_load: BulkLoadState::new(),
            extras: SessionExtras::new(),
        }
    }

    pub(crate) fn reset(&mut self) {
        self.tx_manager = TransactionManager::default();
        self.variables.clear();
        self.identities.reset();
        self.tables.reset();
        self.cursors.reset();
        self.diagnostics.reset();
        self.workspace = None;
        self.options = SessionOptions::default();
        self.random_state = 1;
        self.current_database = "master".to_string();
        self.original_database = "master".to_string();
        self.user = None;
        self.app_name = None;
        self.host_name = None;
        self.context_info.clear();
        self.session_context.clear();
        self.bulk_load.reset();
        self.extras.reset();
    }
}

pub struct SharedStorage<C, S> {
    pub(crate) catalog: C,
    pub(crate) storage: S,
    pub(crate) commit_ts: u64,
    pub(crate) table_versions: std::sync::Arc<HashMap<String, u64>>,
}

impl<C, S> SharedStorage<C, S> {
    pub fn get_mut_refs(&mut self) -> (&mut C, &mut S) {
        (&mut self.catalog, &mut self.storage)
    }

    pub fn get_refs(&self) -> (&C, &S) {
        (&self.catalog, &self.storage)
    }
}

pub type SharedSessionMap<C, S> =
    parking_lot::RwLock<HashMap<SessionId, std::sync::Arc<parking_lot::Mutex<SessionRuntime<C, S>>>>>;

pub struct SharedState<C, S> {
    pub(crate) storage: std::sync::Arc<parking_lot::RwLock<SharedStorage<C, S>>>,
    pub(crate) table_locks: std::sync::Arc<parking_lot::Mutex<LockTable>>,
    pub(crate) durability: parking_lot::Mutex<Box<dyn DurabilitySink<C>>>,
    #[cfg(feature = "checkpoint")]
    pub(crate) wal: parking_lot::Mutex<Option<Wal>>,
    pub(crate) next_tx_id: std::sync::atomic::AtomicU64,
    pub(crate) sessions: SharedSessionMap<C, S>,
    pub(crate) deadlock_priorities: std::sync::Arc<parking_lot::RwLock<HashMap<SessionId, i32>>>,
    pub(crate) next_session_id: std::sync::atomic::AtomicU64,
    pub(crate) dirty_buffer: std::sync::Arc<parking_lot::Mutex<super::dirty_buffer::DirtyBuffer>>,
    pub(crate) app_locks: super::applock::SharedAppLocks,
    pub(crate) sql_version: crate::version::SqlServerVersion,
}

impl<C, S> SharedState<C, S> {
    #[inline]
    pub(crate) fn get_session(
        &self,
        session_id: SessionId,
    ) -> Option<std::sync::Arc<parking_lot::Mutex<SessionRuntime<C, S>>>> {
        self.sessions.read().get(&session_id).cloned()
    }
}

impl<C, S> SharedState<C, S>
where
    C: Catalog + Clone + 'static,
    S: Storage + Clone + 'static + Default,
{
    pub fn with_initial(catalog: C, storage: S) -> Self {
        Self {
            storage: std::sync::Arc::new(parking_lot::RwLock::new(SharedStorage {
                catalog,
                storage,
                commit_ts: 0,
                table_versions: std::sync::Arc::new(HashMap::new()),
            })),
            table_locks: std::sync::Arc::new(parking_lot::Mutex::new(LockTable::new())),
            durability: parking_lot::Mutex::new(Box::new(NoopDurability::default())),
            #[cfg(feature = "checkpoint")]
            wal: parking_lot::Mutex::new(None),
            next_tx_id: std::sync::atomic::AtomicU64::new(1),
            sessions: parking_lot::RwLock::new(HashMap::new()),
            deadlock_priorities: std::sync::Arc::new(parking_lot::RwLock::new(HashMap::new())),
            next_session_id: std::sync::atomic::AtomicU64::new(1),
            dirty_buffer: std::sync::Arc::new(parking_lot::Mutex::new(
                super::dirty_buffer::DirtyBuffer::new(),
            )),
            app_locks: super::applock::SharedAppLocks::new(),
            sql_version: crate::version::SqlServerVersion::default(),
        }
    }
}

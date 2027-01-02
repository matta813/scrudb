//! Core library and embedded public API for `scrudb`.
//!
//! This module exposes the thread-safe [`Database`] handle wired end-to-end
//! across the SQL parser (`scrudb-sql`), binder & cost-based optimizer
//! (`scrudb-planner`), and vectorized execution engine (`scrudb-exec`).

use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use scrudb_exec::{
    DataChunk, InMemoryTableStore, ScalarValue, execute_plan, execute_plan_profiled,
};
use scrudb_planner::{
    Binder, Catalog, ColumnMeta, ColumnType, ExplainFormat, InMemoryCatalog, Optimizer,
    OutputColumn, TableMeta, explain_plan,
};
use scrudb_sql::ast::{AlterTableOp, ObjectName, Statement, TableConstraint, TransactionStmt};
use scrudb_sql::lexer::split_statements;
use scrudb_sql::parse_sql;

/// Multi-threaded PostgreSQL v3 (`pgwire`) TCP server wired to [`Database`].
pub mod pgwire_server;

/// Minimal HTTP/1.1 observability (`/healthz`, `/readyz`, `/metrics`) and optional `/query` server.
pub mod http_server;

/// WAL-backed manifest & replay persistence for file-backed databases.
pub mod persistence;

use crate::persistence::WalLogStore;

/// Returns the crate version string.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Convenient result alias for embedded `scrudb` API operations.
pub type ApiResult<T> = Result<T, ApiError>;

/// Errors returned by the embedded [`Database`] API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// The provided SQL statement was empty or contained only whitespace.
    EmptySql,
    /// The supplied [`OpenOptions`] or path combination is invalid.
    InvalidOptions(String),
    /// The requested database file does not exist and `create_if_missing` is false.
    NotFound(String),
    /// A mutating operation was attempted on a read-only database.
    ReadOnly,
    /// An operation was attempted on a transaction that is no longer active.
    TransactionInactive,
    /// A nested or concurrent transaction was started while one is already active.
    TransactionActive,
    /// SQL syntax, binding, planning, or execution error.
    Sql(String),
    /// An internal synchronization or state error occurred.
    Internal(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySql => write!(f, "SQL statement must not be empty"),
            Self::InvalidOptions(msg) => write!(f, "invalid open options: {msg}"),
            Self::NotFound(path) => write!(f, "database path not found: {path}"),
            Self::ReadOnly => write!(f, "database is opened in read-only mode"),
            Self::TransactionInactive => write!(f, "transaction is no longer active"),
            Self::TransactionActive => write!(f, "a transaction is already active"),
            Self::Sql(msg) => write!(f, "{msg}"),
            Self::Internal(msg) => write!(f, "internal error: {msg}"),
        }
    }
}

impl Error for ApiError {}

/// Configuration builder for opening a [`Database`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenOptions {
    read_only: bool,
    create_if_missing: bool,
    memory: bool,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            read_only: false,
            create_if_missing: true,
            memory: false,
        }
    }
}

impl OpenOptions {
    /// Creates a new `OpenOptions` with default settings:
    /// writable, creating the database file if missing, and file-backed.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets whether the database should be opened in read-only mode.
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Sets whether a missing database file should be created on open.
    pub fn create_if_missing(mut self, create_if_missing: bool) -> Self {
        self.create_if_missing = create_if_missing;
        self
    }

    /// Sets whether the database should live strictly in memory.
    pub fn memory(mut self, memory: bool) -> Self {
        self.memory = memory;
        self
    }

    /// Returns `true` if read-only mode is enabled.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Returns `true` if missing files should be created when opening.
    pub fn should_create_if_missing(&self) -> bool {
        self.create_if_missing
    }

    /// Returns `true` if in-memory mode is enabled.
    pub fn is_memory(&self) -> bool {
        self.memory
    }
}

/// Result produced by executing a SQL statement.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QueryOutput {
    /// Column names for result rows.
    pub columns: Vec<String>,
    /// Result rows represented as stringified values per column.
    pub rows: Vec<Vec<String>>,
    /// Number of rows affected by a DML statement.
    pub affected_rows: u64,
    /// Optional status message describing the execution outcome.
    pub message: Option<String>,
}

#[derive(Debug, Clone)]
struct TrackedConstraint {
    table: String,
    name: String,
    contype: &'static str,
    columns: Vec<String>,
    used_col: Option<String>,
}

#[derive(Debug, Default)]
struct DatabaseState {
    catalog: InMemoryCatalog,
    store: InMemoryTableStore,
    table_names: Vec<String>,
    constraints: Vec<TrackedConstraint>,
    transaction_active: bool,
    tx_snapshot: Option<(InMemoryCatalog, InMemoryTableStore, Vec<String>)>,
    pending_wal: Vec<String>,
    persistence: Option<WalLogStore>,
}

#[derive(Debug)]
struct DatabaseInner {
    path: Option<PathBuf>,
    options: OpenOptions,
    state: Mutex<DatabaseState>,
}

/// Thread-safe handle to an embedded `scrudb` database.
///
/// Cloning a `Database` is cheap and shares the underlying database state
/// across clones via an [`Arc`].
#[derive(Debug, Clone)]
pub struct Database {
    inner: Arc<DatabaseInner>,
}

impl Database {
    /// Opens a file-backed database using default [`OpenOptions`].
    pub fn open(path: impl AsRef<Path>) -> ApiResult<Self> {
        Self::open_with(Some(path.as_ref()), OpenOptions::new())
    }

    /// Opens a transient in-memory database.
    ///
    /// # Examples
    ///
    /// ```
    /// use scrudb::Database;
    ///
    /// let db = Database::open_in_memory().unwrap();
    /// assert!(db.is_in_memory());
    /// assert!(db.path().is_none());
    /// ```
    pub fn open_in_memory() -> ApiResult<Self> {
        Self::open_with(None, OpenOptions::new().memory(true))
    }

    /// Opens a database with explicit path and [`OpenOptions`].
    ///
    /// When `options.is_memory()` is `true`, `path` must be `None`.
    /// When `options.is_memory()` is `false`, `path` must be `Some(...)`.
    pub fn open_with(path: Option<&Path>, options: OpenOptions) -> ApiResult<Self> {
        if options.memory {
            if path.is_some() {
                return Err(ApiError::InvalidOptions(
                    "in-memory database must not specify a file path".to_string(),
                ));
            }
            if options.read_only {
                return Err(ApiError::InvalidOptions(
                    "in-memory database cannot be opened read-only".to_string(),
                ));
            }
        } else {
            let Some(file_path) = path else {
                return Err(ApiError::InvalidOptions(
                    "file-backed database requires a path".to_string(),
                ));
            };
            if !options.create_if_missing && !file_path.exists() {
                return Err(ApiError::NotFound(file_path.display().to_string()));
            }
        }

        let mut state = DatabaseState::default();
        seed_pg_catalog(&mut state);
        if !options.memory {
            let file_path = path.expect("checked above");
            let (wal_store, replay_sql) = WalLogStore::open_and_load(file_path, options.read_only)
                .map_err(|e| ApiError::Internal(format!("failed to open WAL storage: {e}")))?;
            for sql in replay_sql {
                if let Ok(stmts) = parse_sql(&sql) {
                    for stmt in stmts {
                        let _ = execute_statement(&mut state, false, &stmt, None);
                    }
                }
            }
            state.persistence = Some(wal_store);
        }

        Ok(Self {
            inner: Arc::new(DatabaseInner {
                path: path.map(Path::to_path_buf),
                options,
                state: Mutex::new(state),
            }),
        })
    }

    /// Executes one or more SQL statements against the database and returns the
    /// output of the final statement.
    ///
    /// # Examples
    ///
    /// ```
    /// use scrudb::Database;
    ///
    /// let db = Database::open_in_memory().unwrap();
    /// let output = db.execute("SELECT 1").unwrap();
    /// assert_eq!(output.rows, vec![vec!["1".to_string()]]);
    /// assert!(db.execute("   ").is_err());
    /// ```
    pub fn execute(&self, sql: &str) -> ApiResult<QueryOutput> {
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return Err(ApiError::EmptySql);
        }

        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| ApiError::Internal("database state lock poisoned".to_string()))?;

        if let Some(out) = try_pg_introspection_query(&state, trimmed) {
            return Ok(out);
        }

        let rewritten = rewrite_insert_select_unnest(trimmed);
        let sql_to_parse = rewritten.as_deref().unwrap_or(trimmed);
        let statements = parse_sql(sql_to_parse).map_err(|e| ApiError::Sql(e.to_string()))?;
        if statements.is_empty() {
            return Err(ApiError::EmptySql);
        }

        let raw_stmts: Vec<&str> = split_statements(trimmed)
            .map(|v| v.into_iter().map(|(_, s)| s).collect())
            .unwrap_or_default();
        let mut last_output = QueryOutput::default();
        if raw_stmts.len() == statements.len() {
            for (stmt, raw_sql) in statements.iter().zip(raw_stmts.iter()) {
                last_output = execute_statement(
                    &mut state,
                    self.inner.options.read_only,
                    stmt,
                    Some(*raw_sql),
                )?;
            }
        } else {
            for stmt in &statements {
                last_output =
                    execute_statement(&mut state, self.inner.options.read_only, stmt, None)?;
            }
        }
        Ok(last_output)
    }

    /// Prepares a SQL statement for repeated execution.
    ///
    /// # Examples
    ///
    /// ```
    /// use scrudb::Database;
    ///
    /// let db = Database::open_in_memory().unwrap();
    /// let stmt = db.prepare("SELECT 42").unwrap();
    /// let output = stmt.execute().unwrap();
    /// assert_eq!(output.rows, vec![vec!["42".to_string()]]);
    /// ```
    pub fn prepare(&self, sql: &str) -> ApiResult<PreparedStatement> {
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return Err(ApiError::EmptySql);
        }
        // Validate syntax eagerly on prepare.
        let _ = parse_sql(trimmed).map_err(|e| ApiError::Sql(e.to_string()))?;

        Ok(PreparedStatement {
            db: self.clone(),
            sql: trimmed.to_string(),
        })
    }

    /// Runs a closure inside a database transaction with real snapshot rollback.
    ///
    /// If the closure returns `Ok(value)` and the transaction is still active,
    /// it is committed automatically. If the closure returns `Err(err)` and
    /// the transaction is still active, all mutations are rolled back.
    ///
    /// # Examples
    ///
    /// ```
    /// use scrudb::Database;
    ///
    /// let db = Database::open_in_memory().unwrap();
    /// let value = db
    ///     .transaction(|tx| {
    ///         let out = tx.execute("SELECT 1")?;
    ///         Ok(out.rows[0][0].clone())
    ///     })
    ///     .unwrap();
    /// assert_eq!(value, "1");
    /// ```
    pub fn transaction<T, F>(&self, f: F) -> ApiResult<T>
    where
        F: FnOnce(&mut Transaction<'_>) -> ApiResult<T>,
    {
        {
            let mut state = self
                .inner
                .state
                .lock()
                .map_err(|_| ApiError::Internal("database state lock poisoned".to_string()))?;
            if state.transaction_active {
                return Err(ApiError::TransactionActive);
            }
            state.transaction_active = true;
            state.tx_snapshot = Some((
                state.catalog.clone(),
                state.store.clone(),
                state.table_names.clone(),
            ));
        }

        let mut tx = Transaction {
            db: self,
            status: TxStatus::Active,
        };

        let result = f(&mut tx);
        match result {
            Ok(value) => {
                if tx.is_active() {
                    tx.commit()?;
                }
                Ok(value)
            }
            Err(err) => {
                if tx.is_active() {
                    let _ = tx.rollback();
                }
                Err(err)
            }
        }
    }

    /// Returns `true` if the database is backed strictly by memory.
    pub fn is_in_memory(&self) -> bool {
        self.inner.options.memory
    }

    /// Returns the database file path, or `None` for in-memory databases.
    pub fn path(&self) -> Option<&Path> {
        self.inner.path.as_deref()
    }

    /// Returns the [`OpenOptions`] used when opening this database.
    pub fn options(&self) -> OpenOptions {
        self.inner.options
    }

    /// Lists all table names currently registered in the catalog.
    pub fn list_tables(&self) -> ApiResult<Vec<String>> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ApiError::Internal("database state lock poisoned".to_string()))?;
        let mut names = state.table_names.clone();
        names.sort();
        Ok(names)
    }

    /// Describes the columns `(name, type)` of a table, if it exists.
    pub fn describe_table(&self, table: &str) -> ApiResult<Option<Vec<(String, String)>>> {
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| ApiError::Internal("database state lock poisoned".to_string()))?;
        Ok(state.catalog.get_table(None, table).map(|meta| {
            meta.columns
                .iter()
                .map(|c| (c.name.clone(), format!("{:?}", c.data_type)))
                .collect()
        }))
    }
}

/// A prepared SQL statement bound to a [`Database`].
#[derive(Debug, Clone)]
pub struct PreparedStatement {
    db: Database,
    sql: String,
}

impl PreparedStatement {
    /// Returns the normalized SQL text of this prepared statement.
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// Executes the prepared statement against its database.
    pub fn execute(&self) -> ApiResult<QueryOutput> {
        self.db.execute(&self.sql)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TxStatus {
    Active,
    Committed,
    RolledBack,
}

/// An active database transaction.
///
/// Dropping an active transaction automatically rolls it back.
pub struct Transaction<'a> {
    db: &'a Database,
    status: TxStatus,
}

impl<'a> Transaction<'a> {
    /// Returns `true` if this transaction has not yet been committed or rolled back.
    pub fn is_active(&self) -> bool {
        self.status == TxStatus::Active
    }

    /// Executes a SQL statement within this transaction.
    pub fn execute(&mut self, sql: &str) -> ApiResult<QueryOutput> {
        if !self.is_active() {
            return Err(ApiError::TransactionInactive);
        }
        self.db.execute(sql)
    }

    /// Commits the transaction.
    pub fn commit(&mut self) -> ApiResult<()> {
        if !self.is_active() {
            return Err(ApiError::TransactionInactive);
        }
        let mut state = self
            .db
            .inner
            .state
            .lock()
            .map_err(|_| ApiError::Internal("database state lock poisoned".to_string()))?;
        state.tx_snapshot = None;
        let pending = std::mem::take(&mut state.pending_wal);
        if let Some(ref mut wal) = state.persistence {
            for sql in pending {
                wal.append_statement(&sql)
                    .map_err(|e| ApiError::Internal(format!("WAL flush failed: {e}")))?;
            }
        }
        state.transaction_active = false;
        self.status = TxStatus::Committed;
        Ok(())
    }

    /// Rolls back the transaction and restores the pre-transaction state.
    pub fn rollback(&mut self) -> ApiResult<()> {
        if !self.is_active() {
            return Err(ApiError::TransactionInactive);
        }
        let mut state = self
            .db
            .inner
            .state
            .lock()
            .map_err(|_| ApiError::Internal("database state lock poisoned".to_string()))?;
        if let Some((catalog, store, table_names)) = state.tx_snapshot.take() {
            state.catalog = catalog;
            state.store = store;
            state.table_names = table_names;
        }
        state.pending_wal.clear();
        state.transaction_active = false;
        self.status = TxStatus::RolledBack;
        Ok(())
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if self.status == TxStatus::Active {
            if let Ok(mut state) = self.db.inner.state.lock() {
                if let Some((catalog, store, table_names)) = state.tx_snapshot.take() {
                    state.catalog = catalog;
                    state.store = store;
                    state.table_names = table_names;
                }
                state.pending_wal.clear();
                state.transaction_active = false;
            }
            self.status = TxStatus::RolledBack;
        }
    }
}

fn record_wal_if_needed(state: &mut DatabaseState, sql_opt: Option<&str>) -> ApiResult<()> {
    let Some(sql) = sql_opt else {
        return Ok(());
    };
    if state.transaction_active || state.tx_snapshot.is_some() {
        state.pending_wal.push(sql.to_string());
    } else if let Some(ref mut wal) = state.persistence {
        wal.append_statement(sql)
            .map_err(|e| ApiError::Internal(format!("WAL write failed: {e}")))?;
    }
    Ok(())
}

fn seed_pg_catalog(state: &mut DatabaseState) {
    let pg_ns_cols = vec![
        ColumnMeta::new("oid", ColumnType::Int),
        ColumnMeta::new("nspname", ColumnType::Text),
    ];
    let pg_ns_schema: Vec<OutputColumn> = pg_ns_cols
        .iter()
        .map(|c| OutputColumn::new(Some("pg_namespace"), &c.name, c.data_type.clone(), true))
        .collect();
    state.catalog.register_table(TableMeta::new(
        "pg_catalog",
        "pg_namespace",
        pg_ns_cols,
        2.0,
    ));
    let _ = state.store.create_table("pg_namespace", pg_ns_schema);
    let _ = state.store.insert_rows(
        "pg_namespace",
        vec![
            vec![
                ScalarValue::Int64(11),
                ScalarValue::Text("pg_catalog".into()),
            ],
            vec![ScalarValue::Int64(2200), ScalarValue::Text("public".into())],
        ],
    );

    let pg_class_cols = vec![
        ColumnMeta::new("oid", ColumnType::Int),
        ColumnMeta::new("relname", ColumnType::Text),
        ColumnMeta::new("relnamespace", ColumnType::Int),
        ColumnMeta::new("relkind", ColumnType::Text),
        ColumnMeta::new("relispartition", ColumnType::Boolean),
        ColumnMeta::new("reloptions", ColumnType::Text),
        ColumnMeta::new("relowner", ColumnType::Int),
    ];
    let pg_class_schema: Vec<OutputColumn> = pg_class_cols
        .iter()
        .map(|c| OutputColumn::new(Some("pg_class"), &c.name, c.data_type.clone(), true))
        .collect();
    state
        .catalog
        .register_table(TableMeta::new("pg_catalog", "pg_class", pg_class_cols, 0.0));
    let _ = state.store.create_table("pg_class", pg_class_schema);
}

fn register_pg_class_row(state: &mut DatabaseState, table_name: &str) {
    let oid = 16384 + state.table_names.len() as i64;
    let _ = state.store.insert_rows(
        "pg_class",
        vec![vec![
            ScalarValue::Int64(oid),
            ScalarValue::Text(table_name.to_string()),
            ScalarValue::Int64(2200),
            ScalarValue::Text("r".to_string()),
            ScalarValue::Bool(false),
            ScalarValue::Null,
            ScalarValue::Int64(10),
        ]],
    );
}

fn record_table_constraint(state: &mut DatabaseState, table_name: &str, tc: &TableConstraint) {
    let idx = state.constraints.len() + 1;
    let (name, contype, columns, used_col) = match tc {
        TableConstraint::PrimaryKey { name, columns } => (
            name.as_ref()
                .map(|i| i.value.clone())
                .unwrap_or_else(|| format!("{table_name}_pkey")),
            "p",
            columns.iter().map(|i| i.value.clone()).collect(),
            None,
        ),
        TableConstraint::Unique { name, columns } => (
            name.as_ref().map(|i| i.value.clone()).unwrap_or_else(|| {
                format!(
                    "{table_name}_{}_key",
                    columns
                        .iter()
                        .map(|c| c.value.as_str())
                        .collect::<Vec<_>>()
                        .join("_")
                )
            }),
            "u",
            columns.iter().map(|i| i.value.clone()).collect(),
            None,
        ),
        TableConstraint::ForeignKey {
            name,
            columns,
            ref_table,
            ref_columns,
        } => {
            let rt = object_table_name(ref_table);
            let rc = ref_columns
                .first()
                .map(|c| c.value.as_str())
                .unwrap_or("id");
            (
                name.as_ref()
                    .map(|i| i.value.clone())
                    .unwrap_or_else(|| format!("{table_name}_fkey_{idx}")),
                "f",
                columns.iter().map(|i| i.value.clone()).collect(),
                Some(format!("{rt}.{rc}")),
            )
        }
        TableConstraint::Check { name, .. } => (
            name.as_ref()
                .map(|i| i.value.clone())
                .unwrap_or_else(|| format!("{table_name}_check_{idx}")),
            "c",
            Vec::new(),
            None,
        ),
    };
    state.constraints.push(TrackedConstraint {
        table: table_name.to_string(),
        name,
        contype,
        columns,
        used_col,
    });
}

fn parse_pg_array_literal(lit: &str) -> Option<Vec<Option<String>>> {
    let inner = lit.strip_prefix('{')?.strip_suffix('}')?;
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    let chars: Vec<char> = inner.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '"' {
            i += 1;
            let mut s = String::new();
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    s.push(chars[i + 1]);
                    i += 2;
                } else if chars[i] == '"' {
                    i += 1;
                    break;
                } else {
                    s.push(chars[i]);
                    i += 1;
                }
            }
            out.push(Some(s));
            if i < chars.len() && chars[i] == ',' {
                i += 1;
            }
        } else {
            let start = i;
            while i < chars.len() && chars[i] != ',' {
                i += 1;
            }
            let raw: String = chars[start..i].iter().collect();
            if raw.eq_ignore_ascii_case("NULL") {
                out.push(None);
            } else {
                out.push(Some(raw));
            }
            if i < chars.len() && chars[i] == ',' {
                i += 1;
            }
        }
    }
    Some(out)
}

fn rewrite_insert_select_unnest(sql: &str) -> Option<String> {
    let upper = sql.to_ascii_uppercase();
    if !upper.starts_with("INSERT INTO ") {
        return None;
    }
    let marker = " SELECT * FROM UNNEST(";
    let marker_idx = upper.find(marker)?;
    let prefix = &sql[..marker_idx];
    let after_unnest = &sql[marker_idx + marker.len()..];

    // Find the matching closing ')' for UNNEST(...)
    let mut depth = 1usize;
    let mut in_single = false;
    let bytes = after_unnest.as_bytes();
    let mut end_idx = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if b == b'\'' {
            in_single = true;
        } else if b == b'(' {
            depth += 1;
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                end_idx = Some(i);
                break;
            }
        }
        i += 1;
    }
    let end_idx = end_idx?;
    let args_str = &after_unnest[..end_idx];
    let suffix = &after_unnest[end_idx + 1..];

    // Parse each single-quoted PG array literal argument inside UNNEST(...)
    let mut columns: Vec<Vec<Option<String>>> = Vec::new();
    let mut pos = 0;
    let ab = args_str.as_bytes();
    while pos < ab.len() {
        while pos < ab.len() && (ab[pos].is_ascii_whitespace() || ab[pos] == b'(') {
            pos += 1;
        }
        if pos >= ab.len() {
            break;
        }
        if ab[pos] != b'\'' {
            return None;
        }
        pos += 1;
        let mut lit = String::new();
        while pos < ab.len() {
            if ab[pos] == b'\'' {
                if pos + 1 < ab.len() && ab[pos + 1] == b'\'' {
                    lit.push('\'');
                    pos += 2;
                    continue;
                }
                pos += 1;
                break;
            }
            let ch = args_str[pos..].chars().next()?;
            lit.push(ch);
            pos += ch.len_utf8();
        }
        columns.push(parse_pg_array_literal(&lit)?);
        // Skip cast/whitespace/parens until next ',' or end
        while pos < ab.len() && ab[pos] != b',' {
            pos += 1;
        }
        if pos < ab.len() && ab[pos] == b',' {
            pos += 1;
        }
    }

    if columns.is_empty() {
        return None;
    }
    let row_count = columns[0].len();
    if row_count == 0 {
        return None;
    }
    let mut tuples = Vec::with_capacity(row_count);
    for r in 0..row_count {
        let mut vals = Vec::with_capacity(columns.len());
        for col in &columns {
            match col.get(r).and_then(|v| v.as_deref()) {
                None => vals.push("NULL".to_string()),
                Some(v) => vals.push(format!("'{}'", v.replace('\'', "''"))),
            }
        }
        tuples.push(format!("({})", vals.join(", ")));
    }
    Some(format!("{prefix} VALUES {}{suffix}", tuples.join(", ")))
}

fn extract_relname_filter(sql: &str) -> Option<String> {
    let lower = sql.to_ascii_lowercase();
    let needle = "relname = '";
    let start = lower.find(needle)? + needle.len();
    let rest = &sql[start..];
    let end = rest.find('\'')?;
    Some(rest[..end].to_string())
}

fn extract_quoted_filter(sql: &str, key: &str) -> Option<String> {
    let lower = sql.to_ascii_lowercase();
    let needle = format!("{key} = '");
    let start = lower.find(&needle)? + needle.len();
    let rest = &sql[start..];
    let end = rest.find('\'')?;
    Some(rest[..end].to_string())
}

fn try_pg_introspection_query(state: &DatabaseState, sql: &str) -> Option<QueryOutput> {
    let lower = sql.to_ascii_lowercase();
    if !lower.starts_with("select") {
        return None;
    }
    if lower.contains("pg_constraint") && lower.contains("conkey") {
        let filter_table = extract_relname_filter(sql);
        let rows: Vec<Vec<String>> = state
            .constraints
            .iter()
            .filter(|c| match &filter_table {
                Some(t) => c.table.eq_ignore_ascii_case(t),
                None => true,
            })
            .map(|c| {
                let arr = format!("{{{}}}", c.columns.join(","));
                vec![
                    c.name.clone(),
                    arr,
                    c.contype.to_string(),
                    c.used_col.clone().unwrap_or_else(|| "NULL".to_string()),
                    "NULL".to_string(),
                ]
            })
            .collect();
        return Some(QueryOutput {
            columns: vec![
                "conname".into(),
                "array".into(),
                "contype".into(),
                "used_cols".into(),
                "reloptions".into(),
            ],
            rows,
            affected_rows: 0,
            message: None,
        });
    }
    if lower.contains("from pg_constraint") {
        let conname_filter = extract_quoted_filter(sql, "conname");
        let rows: Vec<Vec<String>> = state
            .constraints
            .iter()
            .filter(|c| match &conname_filter {
                Some(n) => c.name.eq_ignore_ascii_case(n),
                None => true,
            })
            .take(if lower.starts_with("select 1") {
                1
            } else {
                usize::MAX
            })
            .map(|c| {
                if lower.starts_with("select 1") {
                    vec!["1".to_string()]
                } else {
                    vec![c.name.clone(), c.contype.to_string()]
                }
            })
            .collect();
        let columns = if lower.starts_with("select 1") {
            vec!["?column?".into()]
        } else {
            vec!["conname".into(), "contype".into()]
        };
        return Some(QueryOutput {
            columns,
            rows,
            affected_rows: 0,
            message: None,
        });
    }
    if lower.contains("from pg_attribute") && lower.contains("attname") {
        let table_filter = extract_relname_filter(sql);
        let mut rows: Vec<Vec<String>> = Vec::new();
        if let Some(tbl) = &table_filter
            && let Some(meta) = state.catalog.get_table(None, tbl)
        {
            for col in &meta.columns {
                rows.push(vec![
                    col.name.clone(),
                    if col.nullable { "t" } else { "f" }.to_string(),
                    "NULL".to_string(),
                    "NULL".to_string(),
                    if col.name.eq_ignore_ascii_case("id") {
                        "t"
                    } else {
                        "f"
                    }
                    .to_string(),
                    "NULL".to_string(),
                ]);
            }
        }
        return Some(QueryOutput {
            columns: vec![
                "column_name".into(),
                "is_nullable".into(),
                "column_default".into(),
                "collation".into(),
                "is_autofield".into(),
                "column_comment".into(),
            ],
            rows,
            affected_rows: 0,
            message: None,
        });
    }
    if lower.contains("information_schema.columns") {
        let table_filter = extract_quoted_filter(sql, "table_name");
        let column_filter = extract_quoted_filter(sql, "column_name");
        let mut rows: Vec<Vec<String>> = Vec::new();
        if let Some(tbl) = &table_filter
            && let Some(meta) = state.catalog.get_table(None, tbl)
        {
            for col in &meta.columns {
                if let Some(cf) = &column_filter
                    && !col.name.eq_ignore_ascii_case(cf)
                {
                    continue;
                }
                if lower.starts_with("select 1") {
                    rows.push(vec!["1".to_string()]);
                    break;
                } else {
                    rows.push(vec![tbl.clone(), col.name.clone()]);
                }
            }
        }
        let columns = if lower.starts_with("select 1") {
            vec!["?column?".into()]
        } else {
            vec!["table_name".into(), "column_name".into()]
        };
        return Some(QueryOutput {
            columns,
            rows,
            affected_rows: 0,
            message: None,
        });
    }
    if lower.contains("pg_cursors") {
        return Some(QueryOutput {
            columns: vec!["?column?".into()],
            rows: Vec::new(),
            affected_rows: 0,
            message: None,
        });
    }
    if lower.contains("pg_index") && lower.contains("indkey") {
        return Some(QueryOutput {
            columns: vec![
                "indexname".into(),
                "array".into(),
                "indisunique".into(),
                "indisprimary".into(),
                "ordering".into(),
                "amname".into(),
                "exprdef".into(),
                "attoptions".into(),
            ],
            rows: Vec::new(),
            affected_rows: 0,
            message: None,
        });
    }
    None
}

fn object_table_name(obj: &ObjectName) -> String {
    obj.parts
        .last()
        .map(|i| i.value.clone())
        .unwrap_or_default()
}

fn chunk_to_output(chunk: &DataChunk, message: Option<String>, affected_rows: u64) -> QueryOutput {
    let columns = chunk.columns.iter().map(|c| c.name.clone()).collect();
    let row_count = chunk.num_rows();
    let mut rows = Vec::with_capacity(row_count);
    for r in 0..row_count {
        let mut row = Vec::with_capacity(chunk.num_columns());
        for c in 0..chunk.num_columns() {
            if let Some(col) = chunk.column(c) {
                row.push(format_scalar(&col.get(r)));
            }
        }
        rows.push(row);
    }
    QueryOutput {
        columns,
        rows,
        affected_rows,
        message,
    }
}

fn format_scalar(v: &ScalarValue) -> String {
    match v {
        ScalarValue::Null => "NULL".to_string(),
        ScalarValue::Bool(b) => b.to_string(),
        ScalarValue::Int64(i) => i.to_string(),
        ScalarValue::Float64(f) => f.to_string(),
        ScalarValue::Text(s) => s.clone(),
        ScalarValue::Bytes(b) => format!("\\x{}", b.len()),
    }
}

fn execute_statement(
    state: &mut DatabaseState,
    read_only: bool,
    stmt: &Statement,
    raw_sql: Option<&str>,
) -> ApiResult<QueryOutput> {
    match stmt {
        Statement::CreateTable(create) => {
            if read_only {
                return Err(ApiError::ReadOnly);
            }
            let table_name = object_table_name(&create.name);
            if state.store.has_table(&table_name) {
                if create.if_not_exists {
                    return Ok(QueryOutput {
                        message: Some(format!("table '{table_name}' already exists")),
                        ..Default::default()
                    });
                }
                return Err(ApiError::Sql(format!(
                    "table '{table_name}' already exists"
                )));
            }

            let mut cols = Vec::with_capacity(create.columns.len());
            let mut schema = Vec::with_capacity(create.columns.len());
            for c in &create.columns {
                let col_type = ColumnType::from_sql_type(&c.data_type);
                cols.push(ColumnMeta::new(c.name.value.clone(), col_type.clone()));
                schema.push(OutputColumn::new(
                    Some(table_name.clone()),
                    c.name.value.clone(),
                    col_type,
                    true,
                ));
            }
            let meta = TableMeta::new("public", table_name.clone(), cols, 0.0);
            state.catalog.register_table(meta);
            state
                .store
                .create_table(table_name.clone(), schema)
                .map_err(|e| ApiError::Sql(e.to_string()))?;
            state.table_names.push(table_name.clone());
            register_pg_class_row(state, &table_name);
            for tc in &create.constraints {
                record_table_constraint(state, &table_name, tc);
            }
            record_wal_if_needed(state, raw_sql)?;

            Ok(QueryOutput {
                message: Some(format!("CREATE TABLE {table_name}")),
                ..Default::default()
            })
        }
        Statement::DropTable(drop_stmt) => {
            if read_only {
                return Err(ApiError::ReadOnly);
            }
            let mut dropped = 0usize;
            for obj in &drop_stmt.names {
                let table_name = object_table_name(obj);
                let existed = state.store.drop_table(&table_name);
                if !existed && !drop_stmt.if_exists {
                    return Err(ApiError::Sql(format!(
                        "table '{table_name}' does not exist"
                    )));
                }
                if existed {
                    state
                        .table_names
                        .retain(|n| !n.eq_ignore_ascii_case(&table_name));
                    dropped += 1;
                }
            }
            if dropped > 0 {
                record_wal_if_needed(state, raw_sql)?;
            }
            Ok(QueryOutput {
                message: Some(format!("DROP TABLE ({dropped})")),
                ..Default::default()
            })
        }
        Statement::Transaction(tx_stmt) => match tx_stmt {
            TransactionStmt::Begin { .. } => {
                if state.tx_snapshot.is_none() {
                    state.tx_snapshot = Some((
                        state.catalog.clone(),
                        state.store.clone(),
                        state.table_names.clone(),
                    ));
                }
                Ok(QueryOutput {
                    message: Some("BEGIN".to_string()),
                    ..Default::default()
                })
            }
            TransactionStmt::Commit(_) => {
                state.tx_snapshot = None;
                let pending = std::mem::take(&mut state.pending_wal);
                if let Some(ref mut wal) = state.persistence {
                    for sql in pending {
                        wal.append_statement(&sql)
                            .map_err(|e| ApiError::Internal(format!("WAL flush failed: {e}")))?;
                    }
                }
                Ok(QueryOutput {
                    message: Some("COMMIT".to_string()),
                    ..Default::default()
                })
            }
            TransactionStmt::Rollback(_) => {
                if let Some((catalog, store, table_names)) = state.tx_snapshot.take() {
                    state.catalog = catalog;
                    state.store = store;
                    state.table_names = table_names;
                }
                state.pending_wal.clear();
                Ok(QueryOutput {
                    message: Some("ROLLBACK".to_string()),
                    ..Default::default()
                })
            }
        },
        Statement::Explain(explain) => {
            let mut binder = Binder::new(&state.catalog);
            let logical = binder
                .bind_statement(&explain.statement)
                .map_err(|e| ApiError::Sql(e.to_string()))?;
            let optimizer = Optimizer::new(&state.catalog);
            let optimized = optimizer.optimize(logical);
            let fmt = match explain.format.as_deref().map(|s| s.to_ascii_uppercase()) {
                Some(ref f) if f == "JSON" => ExplainFormat::Json,
                Some(ref f) if f == "TREE" => ExplainFormat::Tree,
                _ => ExplainFormat::Text,
            };
            let rendered = explain_plan(&optimized, fmt);
            Ok(QueryOutput {
                columns: vec!["QUERY PLAN".to_string()],
                rows: rendered.lines().map(|l| vec![l.to_string()]).collect(),
                affected_rows: 0,
                message: None,
            })
        }
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) => {
            if read_only {
                return Err(ApiError::ReadOnly);
            }
            let mut binder = Binder::new(&state.catalog);
            let logical = binder
                .bind_statement(stmt)
                .map_err(|e| ApiError::Sql(e.to_string()))?;
            let optimizer = Optimizer::new(&state.catalog);
            let optimized = optimizer.optimize(logical);
            let (chunk, stats) = execute_plan_profiled(&optimized, &mut state.store)
                .map_err(|e| ApiError::Sql(e.to_string()))?;
            let affected = stats.rows_in as u64;
            record_wal_if_needed(state, raw_sql)?;
            Ok(chunk_to_output(
                &chunk,
                Some(format!("affected rows: {affected}")),
                affected,
            ))
        }
        Statement::Query(_) => {
            let mut binder = Binder::new(&state.catalog);
            let logical = binder
                .bind_statement(stmt)
                .map_err(|e| ApiError::Sql(e.to_string()))?;
            let optimizer = Optimizer::new(&state.catalog);
            let optimized = optimizer.optimize(logical);
            let chunk = execute_plan(&optimized, &mut state.store)
                .map_err(|e| ApiError::Sql(e.to_string()))?;
            Ok(chunk_to_output(&chunk, None, 0))
        }
        Statement::AlterTable(alter) => {
            if read_only {
                return Err(ApiError::ReadOnly);
            }
            let table_name = object_table_name(&alter.name);
            match &alter.operation {
                AlterTableOp::AddColumn(col_def) => {
                    if let Some(mut meta) = state.catalog.get_table(None, &table_name).cloned() {
                        let col_type = ColumnType::from_sql_type(&col_def.data_type);
                        meta.columns.push(ColumnMeta::new(
                            col_def.name.value.clone(),
                            col_type.clone(),
                        ));
                        let new_schema: Vec<OutputColumn> = meta
                            .columns
                            .iter()
                            .map(|c| {
                                OutputColumn::new(
                                    Some(table_name.clone()),
                                    c.name.clone(),
                                    c.data_type.clone(),
                                    true,
                                )
                            })
                            .collect();
                        let old_rows = state
                            .store
                            .scan_rows(&table_name)
                            .map(|r| r.to_vec())
                            .unwrap_or_default();
                        let new_rows: Vec<Vec<ScalarValue>> = old_rows
                            .into_iter()
                            .map(|mut r| {
                                r.push(ScalarValue::Null);
                                r
                            })
                            .collect();
                        state.catalog.register_table(meta);
                        let _ = state.store.drop_table(&table_name);
                        let _ = state.store.create_table(table_name.clone(), new_schema);
                        let _ = state.store.insert_rows(&table_name, new_rows);
                    }
                }
                AlterTableOp::DropColumn { name, .. } => {
                    if let Some(mut meta) = state.catalog.get_table(None, &table_name).cloned()
                        && let Some(drop_idx) = meta
                            .columns
                            .iter()
                            .position(|c| c.name.eq_ignore_ascii_case(&name.value))
                    {
                        meta.columns.remove(drop_idx);
                        let new_schema: Vec<OutputColumn> = meta
                            .columns
                            .iter()
                            .map(|c| {
                                OutputColumn::new(
                                    Some(table_name.clone()),
                                    c.name.clone(),
                                    c.data_type.clone(),
                                    true,
                                )
                            })
                            .collect();
                        let old_rows = state
                            .store
                            .scan_rows(&table_name)
                            .map(|r| r.to_vec())
                            .unwrap_or_default();
                        let new_rows: Vec<Vec<ScalarValue>> = old_rows
                            .into_iter()
                            .map(|mut r| {
                                if drop_idx < r.len() {
                                    r.remove(drop_idx);
                                }
                                r
                            })
                            .collect();
                        state.catalog.register_table(meta);
                        let _ = state.store.drop_table(&table_name);
                        let _ = state.store.create_table(table_name.clone(), new_schema);
                        let _ = state.store.insert_rows(&table_name, new_rows);
                    }
                }
                AlterTableOp::RenameColumn { old_name, new_name } => {
                    if let Some(mut meta) = state.catalog.get_table(None, &table_name).cloned()
                        && let Some(col) = meta
                            .columns
                            .iter_mut()
                            .find(|c| c.name.eq_ignore_ascii_case(&old_name.value))
                    {
                        col.name = new_name.value.clone();
                        let new_schema: Vec<OutputColumn> = meta
                            .columns
                            .iter()
                            .map(|c| {
                                OutputColumn::new(
                                    Some(table_name.clone()),
                                    c.name.clone(),
                                    c.data_type.clone(),
                                    true,
                                )
                            })
                            .collect();
                        let old_rows = state
                            .store
                            .scan_rows(&table_name)
                            .map(|r| r.to_vec())
                            .unwrap_or_default();
                        state.catalog.register_table(meta);
                        let _ = state.store.drop_table(&table_name);
                        let _ = state.store.create_table(table_name.clone(), new_schema);
                        let _ = state.store.insert_rows(&table_name, old_rows);
                        for c in &mut state.constraints {
                            if c.table.eq_ignore_ascii_case(&table_name) {
                                for cname in &mut c.columns {
                                    if cname.eq_ignore_ascii_case(&old_name.value) {
                                        *cname = new_name.value.clone();
                                    }
                                }
                            }
                        }
                    }
                }
                AlterTableOp::RenameTable(new_ident) => {
                    let new_name = new_ident.value.clone();
                    if let Some(mut meta) = state.catalog.remove_table(None, &table_name) {
                        meta.name = new_name.clone();
                        let new_schema: Vec<OutputColumn> = meta
                            .columns
                            .iter()
                            .map(|c| {
                                OutputColumn::new(
                                    Some(new_name.clone()),
                                    c.name.clone(),
                                    c.data_type.clone(),
                                    true,
                                )
                            })
                            .collect();
                        let old_rows = state
                            .store
                            .scan_rows(&table_name)
                            .map(|r| r.to_vec())
                            .unwrap_or_default();
                        state.catalog.register_table(meta);
                        let _ = state.store.drop_table(&table_name);
                        let _ = state.store.create_table(new_name.clone(), new_schema);
                        let _ = state.store.insert_rows(&new_name, old_rows);
                        for tn in &mut state.table_names {
                            if tn.eq_ignore_ascii_case(&table_name) {
                                *tn = new_name.clone();
                            }
                        }
                        register_pg_class_row(state, &new_name);
                        for c in &mut state.constraints {
                            if c.table.eq_ignore_ascii_case(&table_name) {
                                c.table = new_name.clone();
                            }
                        }
                    }
                }
                AlterTableOp::AddConstraint(tc) => {
                    record_table_constraint(state, &table_name, tc);
                }
                AlterTableOp::DropConstraint { name, .. } => {
                    state.constraints.retain(|c| {
                        !(c.table.eq_ignore_ascii_case(&table_name)
                            && c.name.eq_ignore_ascii_case(&name.value))
                    });
                }
                _ => {}
            }
            record_wal_if_needed(state, raw_sql)?;
            Ok(QueryOutput {
                message: Some(format!("ALTER TABLE {table_name}")),
                ..Default::default()
            })
        }
        other => Ok(QueryOutput {
            message: Some(format!("statement parsed (not yet wired): {other:?}")),
            ..Default::default()
        }),
    }
}

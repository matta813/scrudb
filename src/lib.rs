//! Core library and embedded public API for `scrudb`.
//!
//! This module exposes the thread-safe [`Database`] handle, [`OpenOptions`]
//! builder, [`PreparedStatement`], [`Transaction`], [`QueryOutput`], and the
//! [`ApiError`] / [`ApiResult`] error types.

use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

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

#[derive(Debug, Default)]
struct DatabaseState {
    transaction_active: bool,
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

        Ok(Self {
            inner: Arc::new(DatabaseInner {
                path: path.map(Path::to_path_buf),
                options,
                state: Mutex::new(DatabaseState::default()),
            }),
        })
    }

    /// Executes a SQL statement against the database.
    ///
    /// Returns [`ApiError::EmptySql`] if `sql` is empty or whitespace-only.
    ///
    /// # Examples
    ///
    /// ```
    /// use scrudb::Database;
    ///
    /// let db = Database::open_in_memory().unwrap();
    /// let output = db.execute("SELECT 1").unwrap();
    /// assert_eq!(output.affected_rows, 0);
    /// assert!(db.execute("   ").is_err());
    /// ```
    pub fn execute(&self, sql: &str) -> ApiResult<QueryOutput> {
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return Err(ApiError::EmptySql);
        }

        Ok(QueryOutput {
            columns: Vec::new(),
            rows: Vec::new(),
            affected_rows: 0,
            message: Some(format!("accepted: {trimmed}")),
        })
    }

    /// Prepares a SQL statement for repeated execution.
    ///
    /// Returns [`ApiError::EmptySql`] if `sql` is empty or whitespace-only.
    ///
    /// # Examples
    ///
    /// ```
    /// use scrudb::Database;
    ///
    /// let db = Database::open_in_memory().unwrap();
    /// let stmt = db.prepare("SELECT 42").unwrap();
    /// let output = stmt.execute().unwrap();
    /// assert!(output.message.is_some());
    /// ```
    pub fn prepare(&self, sql: &str) -> ApiResult<PreparedStatement> {
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return Err(ApiError::EmptySql);
        }

        Ok(PreparedStatement {
            db: self.clone(),
            sql: trimmed.to_string(),
        })
    }

    /// Runs a closure inside a database transaction.
    ///
    /// If the closure returns `Ok(value)` and the transaction is still active,
    /// it is committed automatically. If the closure returns `Err(err)` and
    /// the transaction is still active, it is rolled back automatically.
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
    ///         Ok(out.message.unwrap_or_default())
    ///     })
    ///     .unwrap();
    /// assert!(value.contains("SELECT 1"));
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

    /// Returns `true` if this database is in-memory.
    pub fn is_in_memory(&self) -> bool {
        self.inner.options.memory
    }

    /// Returns the backing file path, or `None` for in-memory databases.
    pub fn path(&self) -> Option<&Path> {
        self.inner.path.as_deref()
    }

    /// Returns the [`OpenOptions`] used to open this database.
    pub fn options(&self) -> OpenOptions {
        self.inner.options
    }

    fn finish_transaction(&self) -> ApiResult<()> {
        let mut state = self
            .inner
            .state
            .lock()
            .map_err(|_| ApiError::Internal("database state lock poisoned".to_string()))?;
        state.transaction_active = false;
        Ok(())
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

    /// Executes the prepared statement against its bound [`Database`].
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

/// An active transaction scoped to a [`Database::transaction`] call.
///
/// Dropping an active transaction automatically marks it as rolled back and
/// releases the database's transaction slot.
#[derive(Debug)]
pub struct Transaction<'a> {
    db: &'a Database,
    status: TxStatus,
}

impl Transaction<'_> {
    /// Returns `true` if the transaction has not yet been committed or rolled back.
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
    ///
    /// Returns [`ApiError::TransactionInactive`] if the transaction was already
    /// committed or rolled back.
    pub fn commit(&mut self) -> ApiResult<()> {
        if !self.is_active() {
            return Err(ApiError::TransactionInactive);
        }
        self.status = TxStatus::Committed;
        self.db.finish_transaction()
    }

    /// Rolls back the transaction.
    ///
    /// Returns [`ApiError::TransactionInactive`] if the transaction was already
    /// committed or rolled back.
    pub fn rollback(&mut self) -> ApiResult<()> {
        if !self.is_active() {
            return Err(ApiError::TransactionInactive);
        }
        self.status = TxStatus::RolledBack;
        self.db.finish_transaction()
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if self.status == TxStatus::Active {
            self.status = TxStatus::RolledBack;
            let _ = self.db.finish_transaction();
        }
    }
}

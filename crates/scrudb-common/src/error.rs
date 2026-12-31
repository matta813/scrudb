//! Typed error model and PostgreSQL-compatible SQLSTATE codes for `scrudb`.

use std::error::Error as StdError;
use std::fmt;
use std::io;

/// Convenience result alias using [`DbError`].
pub type Result<T> = std::result::Result<T, DbError>;

/// PostgreSQL-compatible 5-character SQLSTATE code.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct SqlState(&'static str);

impl SqlState {
    /// Successful completion (`00000`).
    pub const SUCCESSFUL_COMPLETION: Self = Self("00000");
    /// Feature not supported (`0A000`).
    pub const FEATURE_NOT_SUPPORTED: Self = Self("0A000");
    /// Generic data exception (`22000`).
    pub const DATA_EXCEPTION: Self = Self("22000");
    /// Division by zero (`22012`).
    pub const DIVISION_BY_ZERO: Self = Self("22012");
    /// Invalid parameter or configuration value (`22023`).
    pub const CONFIG_ERROR: Self = Self("22023");
    /// Invalid text representation (`22P02`).
    pub const INVALID_TEXT_REPRESENTATION: Self = Self("22P02");
    /// Not-null constraint violation (`23502`).
    pub const NOT_NULL_VIOLATION: Self = Self("23502");
    /// Foreign-key constraint violation (`23503`).
    pub const FOREIGN_KEY_VIOLATION: Self = Self("23503");
    /// Unique constraint violation (`23505`).
    pub const UNIQUE_VIOLATION: Self = Self("23505");
    /// Check constraint violation (`23514`).
    pub const CHECK_VIOLATION: Self = Self("23514");
    /// Write attempted in a read-only SQL transaction (`25006`).
    pub const READ_ONLY_SQL_TRANSACTION: Self = Self("25006");
    /// Serialization failure (`40001`).
    pub const SERIALIZATION_FAILURE: Self = Self("40001");
    /// Deadlock detected (`40P01`).
    pub const DEADLOCK_DETECTED: Self = Self("40P01");
    /// SQL syntax error (`42601`).
    pub const SYNTAX_ERROR: Self = Self("42601");
    /// Ambiguous column reference (`42702`).
    pub const AMBIGUOUS_COLUMN: Self = Self("42702");
    /// Undefined column (`42703`).
    pub const UNDEFINED_COLUMN: Self = Self("42703");
    /// Undefined table (`42P01`).
    pub const UNDEFINED_TABLE: Self = Self("42P01");
    /// Duplicate table (`42P07`).
    pub const DUPLICATE_TABLE: Self = Self("42P07");
    /// Out of memory (`53200`).
    pub const OUT_OF_MEMORY: Self = Self("53200");
    /// Too many connections (`53300`).
    pub const TOO_MANY_CONNECTIONS: Self = Self("53300");
    /// Query canceled (`57014`).
    pub const QUERY_CANCELED: Self = Self("57014");
    /// I/O error (`58030`).
    pub const IO_ERROR: Self = Self("58030");
    /// Internal error (`XX000`).
    pub const INTERNAL_ERROR: Self = Self("XX000");
    /// Data corrupted (`XX001`).
    pub const DATA_CORRUPTED: Self = Self("XX001");

    /// Creates a [`SqlState`] from a static 5-character code.
    ///
    /// # Panics
    /// Panics if `code` is not exactly 5 ASCII alphanumeric characters.
    pub const fn new(code: &'static str) -> Self {
        let bytes = code.as_bytes();
        assert!(bytes.len() == 5, "SQLSTATE code must be exactly 5 bytes");
        let mut i = 0;
        while i < 5 {
            assert!(
                bytes[i].is_ascii_alphanumeric(),
                "SQLSTATE code must be ASCII alphanumeric"
            );
            i += 1;
        }
        Self(code)
    }

    /// Returns the raw 5-character SQLSTATE code.
    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl fmt::Display for SqlState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// High-level error category for [`DbError`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ErrorKind {
    /// SQL syntax error (`42601`).
    Syntax,
    /// Ambiguous column reference (`42702`).
    AmbiguousColumn,
    /// Referenced table does not exist (`42P01`).
    UndefinedTable,
    /// Referenced column does not exist (`42703`).
    UndefinedColumn,
    /// Table already exists (`42P07`).
    DuplicateTable,
    /// Unique constraint violated (`23505`).
    UniqueViolation,
    /// Foreign key constraint violated (`23503`).
    FkViolation,
    /// NOT NULL constraint violated (`23502`).
    NotNullViolation,
    /// CHECK constraint violated (`23514`).
    CheckViolation,
    /// Serialization conflict requiring transaction retry (`40001`).
    SerializationFailure,
    /// Deadlock detected requiring transaction retry (`40P01`).
    DeadlockDetected,
    /// Memory budget exceeded (`53200`).
    OutOfMemory,
    /// Connection limit exceeded (`53300`).
    TooManyConnections,
    /// Query was canceled (`57014`).
    QueryCanceled,
    /// Write attempted in a read-only transaction (`25006`).
    ReadOnlySqlTransaction,
    /// Storage or checksum corruption detected (`XX001`).
    DataCorrupted,
    /// Underlying OS or filesystem I/O failure (`58030`).
    IoError,
    /// Invalid configuration (`22023`).
    ConfigError,
    /// Invalid input or text representation (`22P02`).
    InvalidInput,
    /// Feature not yet supported (`0A000`).
    NotSupported,
    /// Unexpected internal error (`XX000`).
    Internal,
}

impl ErrorKind {
    /// Returns the default PostgreSQL-compatible SQLSTATE code for this kind.
    pub const fn sql_state(self) -> SqlState {
        match self {
            Self::Syntax => SqlState::SYNTAX_ERROR,
            Self::AmbiguousColumn => SqlState::AMBIGUOUS_COLUMN,
            Self::UndefinedTable => SqlState::UNDEFINED_TABLE,
            Self::UndefinedColumn => SqlState::UNDEFINED_COLUMN,
            Self::DuplicateTable => SqlState::DUPLICATE_TABLE,
            Self::UniqueViolation => SqlState::UNIQUE_VIOLATION,
            Self::FkViolation => SqlState::FOREIGN_KEY_VIOLATION,
            Self::NotNullViolation => SqlState::NOT_NULL_VIOLATION,
            Self::CheckViolation => SqlState::CHECK_VIOLATION,
            Self::SerializationFailure => SqlState::SERIALIZATION_FAILURE,
            Self::DeadlockDetected => SqlState::DEADLOCK_DETECTED,
            Self::OutOfMemory => SqlState::OUT_OF_MEMORY,
            Self::TooManyConnections => SqlState::TOO_MANY_CONNECTIONS,
            Self::QueryCanceled => SqlState::QUERY_CANCELED,
            Self::ReadOnlySqlTransaction => SqlState::READ_ONLY_SQL_TRANSACTION,
            Self::DataCorrupted => SqlState::DATA_CORRUPTED,
            Self::IoError => SqlState::IO_ERROR,
            Self::ConfigError => SqlState::CONFIG_ERROR,
            Self::InvalidInput => SqlState::INVALID_TEXT_REPRESENTATION,
            Self::NotSupported => SqlState::FEATURE_NOT_SUPPORTED,
            Self::Internal => SqlState::INTERNAL_ERROR,
        }
    }

    /// Returns a stable snake_case identifier for this error kind.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Syntax => "syntax_error",
            Self::AmbiguousColumn => "ambiguous_column",
            Self::UndefinedTable => "undefined_table",
            Self::UndefinedColumn => "undefined_column",
            Self::DuplicateTable => "duplicate_table",
            Self::UniqueViolation => "unique_violation",
            Self::FkViolation => "fk_violation",
            Self::NotNullViolation => "not_null_violation",
            Self::CheckViolation => "check_violation",
            Self::SerializationFailure => "serialization_failure",
            Self::DeadlockDetected => "deadlock_detected",
            Self::OutOfMemory => "out_of_memory",
            Self::TooManyConnections => "too_many_connections",
            Self::QueryCanceled => "query_canceled",
            Self::ReadOnlySqlTransaction => "read_only_sql_transaction",
            Self::DataCorrupted => "data_corrupted",
            Self::IoError => "io_error",
            Self::ConfigError => "config_error",
            Self::InvalidInput => "invalid_input",
            Self::NotSupported => "not_supported",
            Self::Internal => "internal_error",
        }
    }

    /// Returns `true` if a transaction failing with this error may succeed on retry.
    pub const fn is_retryable(self) -> bool {
        matches!(self, Self::SerializationFailure | Self::DeadlockDetected)
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Typed database error with SQLSTATE code, context chain, and optional source error.
pub struct DbError {
    kind: ErrorKind,
    sql_state: SqlState,
    message: String,
    context: Vec<String>,
    source: Option<Box<dyn StdError + Send + Sync + 'static>>,
}

impl DbError {
    /// Creates a new [`DbError`] of the given kind and message.
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            sql_state: kind.sql_state(),
            message: message.into(),
            context: Vec::new(),
            source: None,
        }
    }

    /// Overrides the SQLSTATE code on this error.
    pub fn with_sql_state(mut self, sql_state: SqlState) -> Self {
        self.sql_state = sql_state;
        self
    }

    /// Appends a context label to the error chain.
    pub fn with_context(mut self, ctx: impl Into<String>) -> Self {
        self.context.push(ctx.into());
        self
    }

    /// Attaches an underlying source error.
    pub fn with_source(mut self, source: impl StdError + Send + Sync + 'static) -> Self {
        self.source = Some(Box::new(source));
        self
    }

    /// Returns the error kind.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// Returns the PostgreSQL-compatible SQLSTATE code.
    pub fn sql_state(&self) -> SqlState {
        self.sql_state
    }

    /// Returns the primary error message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the attached context entries in order added (innermost first).
    pub fn context(&self) -> &[String] {
        &self.context
    }

    /// Returns `true` if the error is retryable.
    pub fn is_retryable(&self) -> bool {
        self.kind.is_retryable()
    }

    /// Constructs a syntax error (`42601`).
    pub fn syntax(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Syntax, message)
    }

    /// Constructs an ambiguous column error (`42702`).
    pub fn ambiguous_column(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::AmbiguousColumn, message)
    }

    /// Constructs an undefined table error (`42P01`).
    pub fn undefined_table(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::UndefinedTable, message)
    }

    /// Constructs an undefined column error (`42703`).
    pub fn undefined_column(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::UndefinedColumn, message)
    }

    /// Constructs a duplicate table error (`42P07`).
    pub fn duplicate_table(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::DuplicateTable, message)
    }

    /// Constructs a unique violation error (`23505`).
    pub fn unique_violation(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::UniqueViolation, message)
    }

    /// Constructs a foreign-key violation error (`23503`).
    pub fn fk_violation(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::FkViolation, message)
    }

    /// Constructs a NOT NULL violation error (`23502`).
    pub fn not_null_violation(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotNullViolation, message)
    }

    /// Constructs a CHECK violation error (`23514`).
    pub fn check_violation(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::CheckViolation, message)
    }

    /// Constructs a serialization failure error (`40001`).
    pub fn serialization_failure(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::SerializationFailure, message)
    }

    /// Constructs a deadlock detected error (`40P01`).
    pub fn deadlock_detected(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::DeadlockDetected, message)
    }

    /// Constructs an out-of-memory error (`53200`).
    pub fn out_of_memory(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::OutOfMemory, message)
    }

    /// Constructs a too-many-connections error (`53300`).
    pub fn too_many_connections(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::TooManyConnections, message)
    }

    /// Constructs a query canceled error (`57014`).
    pub fn query_canceled(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::QueryCanceled, message)
    }

    /// Constructs a read-only SQL transaction error (`25006`).
    pub fn read_only_sql_transaction(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::ReadOnlySqlTransaction, message)
    }

    /// Constructs a data corruption error (`XX001`).
    pub fn data_corrupted(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::DataCorrupted, message)
    }

    /// Constructs an I/O error (`58030`).
    pub fn io_error(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::IoError, message)
    }

    /// Constructs a configuration error (`22023`).
    pub fn config_error(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::ConfigError, message)
    }

    /// Constructs an invalid input error (`22P02`).
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message)
    }

    /// Constructs a feature-not-supported error (`0A000`).
    pub fn not_supported(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotSupported, message)
    }

    /// Constructs an internal error (`XX000`).
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Internal, message)
    }
}

impl fmt::Debug for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbError")
            .field("kind", &self.kind)
            .field("sql_state", &self.sql_state)
            .field("message", &self.message)
            .field("context", &self.context)
            .field("has_source", &self.source.is_some())
            .finish()
    }
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for ctx in self.context.iter().rev() {
            write!(f, "{ctx}: ")?;
        }
        write!(f, "[{}] {}", self.sql_state, self.message)
    }
}

impl StdError for DbError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.source
            .as_deref()
            .map(|err| err as &(dyn StdError + 'static))
    }
}

impl From<io::Error> for DbError {
    fn from(err: io::Error) -> Self {
        let message = err.to_string();
        Self::io_error(message).with_source(err)
    }
}

/// Extension trait for attaching context messages to [`Result`] values.
pub trait ResultContext<T> {
    /// Attaches a static or precomputed context message if the result is `Err`.
    fn context(self, msg: impl Into<String>) -> Result<T>;

    /// Lazily computes and attaches a context message if the result is `Err`.
    fn with_context<F, S>(self, f: F) -> Result<T>
    where
        F: FnOnce() -> S,
        S: Into<String>;
}

impl<T> ResultContext<T> for Result<T> {
    fn context(self, msg: impl Into<String>) -> Result<T> {
        self.map_err(|err| err.with_context(msg))
    }

    fn with_context<F, S>(self, f: F) -> Result<T>
    where
        F: FnOnce() -> S,
        S: Into<String>,
    {
        self.map_err(|err| err.with_context(f()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_state_codes_match_postgres() {
        assert_eq!(ErrorKind::Syntax.sql_state().as_str(), "42601");
        assert_eq!(ErrorKind::AmbiguousColumn.sql_state().as_str(), "42702");
        assert_eq!(ErrorKind::UniqueViolation.sql_state().as_str(), "23505");
        assert_eq!(ErrorKind::FkViolation.sql_state().as_str(), "23503");
        assert_eq!(ErrorKind::NotNullViolation.sql_state().as_str(), "23502");
        assert_eq!(ErrorKind::CheckViolation.sql_state().as_str(), "23514");
        assert_eq!(
            ErrorKind::SerializationFailure.sql_state().as_str(),
            "40001"
        );
        assert_eq!(ErrorKind::DeadlockDetected.sql_state().as_str(), "40P01");
        assert_eq!(ErrorKind::OutOfMemory.sql_state().as_str(), "53200");
        assert_eq!(ErrorKind::TooManyConnections.sql_state().as_str(), "53300");
        assert_eq!(ErrorKind::QueryCanceled.sql_state().as_str(), "57014");
        assert_eq!(
            ErrorKind::ReadOnlySqlTransaction.sql_state().as_str(),
            "25006"
        );
        assert_eq!(ErrorKind::DataCorrupted.sql_state().as_str(), "XX001");
        assert_eq!(ErrorKind::IoError.sql_state().as_str(), "58030");
        assert_eq!(ErrorKind::ConfigError.sql_state().as_str(), "22023");
    }

    #[test]
    fn retryable_kinds() {
        assert!(DbError::serialization_failure("conflict").is_retryable());
        assert!(DbError::deadlock_detected("cycle").is_retryable());
        assert!(!DbError::unique_violation("dup").is_retryable());
        assert!(!DbError::syntax("bad sql").is_retryable());
    }

    #[test]
    fn context_chaining_display_order() {
        let res: Result<()> = Err(DbError::data_corrupted("checksum mismatch"));
        let err = res
            .context("reading page 42")
            .with_context(|| "loading table users")
            .unwrap_err();

        assert_eq!(err.kind(), ErrorKind::DataCorrupted);
        assert_eq!(err.context(), &["reading page 42", "loading table users"]);
        assert_eq!(
            err.to_string(),
            "loading table users: reading page 42: [XX001] checksum mismatch"
        );
    }

    #[test]
    fn io_error_conversion_preserves_source() {
        let raw = io::Error::new(io::ErrorKind::NotFound, "missing wal file");
        let err: DbError = raw.into();

        assert_eq!(err.kind(), ErrorKind::IoError);
        assert_eq!(err.sql_state(), SqlState::IO_ERROR);
        assert!(err.source().is_some());
        assert!(err.to_string().contains("missing wal file"));
    }

    #[test]
    fn custom_sql_state_override() {
        let err = DbError::internal("division by zero").with_sql_state(SqlState::DIVISION_BY_ZERO);
        assert_eq!(err.sql_state().as_str(), "22012");
        assert_eq!(err.to_string(), "[22012] division by zero");
    }

    #[test]
    #[should_panic(expected = "SQLSTATE code must be exactly 5 bytes")]
    fn invalid_sql_state_length_panics() {
        let _ = SqlState::new("1234");
    }
}

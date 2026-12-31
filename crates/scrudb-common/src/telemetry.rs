//! Lightweight structured logging and trace context helpers for `scrudb`.

use std::fmt;
use std::io::{self, Write};
use std::str::FromStr;

use crate::error::{DbError, Result};

/// Replacement string used for redacted sensitive field values.
pub const REDACTED: &str = "[REDACTED]";

/// Output format for structured log events.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum LogFormat {
    /// Human-readable single-line log output.
    #[default]
    Pretty,
    /// Structured JSON-lines log output.
    Json,
}

impl LogFormat {
    /// Returns the lowercase string name of the format.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pretty => "pretty",
            Self::Json => "json",
        }
    }
}

impl fmt::Display for LogFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LogFormat {
    type Err = DbError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pretty" | "text" => Ok(Self::Pretty),
            "json" => Ok(Self::Json),
            other => Err(DbError::config_error(format!(
                "invalid log format '{other}'; expected 'pretty' or 'json'"
            ))),
        }
    }
}

/// Severity level for structured log events.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum LogLevel {
    /// Unrecoverable or serious operation errors.
    Error = 1,
    /// Recoverable issues or degraded conditions.
    Warn = 2,
    /// High-level lifecycle and operational events.
    #[default]
    Info = 3,
    /// Detailed debugging information.
    Debug = 4,
    /// Very fine-grained diagnostic trace output.
    Trace = 5,
}

impl LogLevel {
    /// Returns the uppercase string label of the level.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
            Self::Trace => "TRACE",
        }
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LogLevel {
    type Err = DbError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "error" => Ok(Self::Error),
            "warn" | "warning" => Ok(Self::Warn),
            "info" => Ok(Self::Info),
            "debug" => Ok(Self::Debug),
            "trace" => Ok(Self::Trace),
            other => Err(DbError::config_error(format!(
                "invalid log level '{other}'; expected error|warn|info|debug|trace"
            ))),
        }
    }
}

/// Correlation identifiers attached to log events during request execution.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct TraceContext {
    /// Client request or connection-scoped request ID.
    pub request_id: Option<u64>,
    /// Active transaction ID, if inside a transaction.
    pub txn_id: Option<u64>,
    /// Query execution ID, if executing a query.
    pub query_id: Option<u64>,
}

impl TraceContext {
    /// Creates an empty [`TraceContext`].
    pub const fn new() -> Self {
        Self {
            request_id: None,
            txn_id: None,
            query_id: None,
        }
    }

    /// Sets the request correlation ID.
    pub const fn with_request_id(mut self, request_id: u64) -> Self {
        self.request_id = Some(request_id);
        self
    }

    /// Sets the transaction correlation ID.
    pub const fn with_txn_id(mut self, txn_id: u64) -> Self {
        self.txn_id = Some(txn_id);
        self
    }

    /// Sets the query correlation ID.
    pub const fn with_query_id(mut self, query_id: u64) -> Self {
        self.query_id = Some(query_id);
        self
    }
}

/// Returns `true` if `key` names a sensitive field whose value must be redacted.
pub fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "password"
            | "passwd"
            | "secret"
            | "token"
            | "api_key"
            | "apikey"
            | "tls_key"
            | "private_key"
            | "authorization"
            | "credential"
            | "credentials"
    ) || lower.ends_with("_password")
        || lower.ends_with("_secret")
        || lower.ends_with("_token")
        || lower.ends_with("_key")
}

/// Redacts `value` if `key` is considered sensitive.
pub fn redact_value<'a>(key: &str, value: &'a str) -> &'a str {
    if is_sensitive_key(key) {
        REDACTED
    } else {
        value
    }
}

fn push_json_escaped(out: &mut String, input: &str) {
    out.push('"');
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Formats a structured log event into a single line (without trailing newline).
pub fn format_event(
    level: LogLevel,
    target: &str,
    message: &str,
    ctx: &TraceContext,
    fields: &[(&str, &str)],
    format: LogFormat,
) -> String {
    use fmt::Write as _;

    match format {
        LogFormat::Pretty => {
            let mut out = String::new();
            let _ = write!(out, "[{}] {}: {}", level, target, message);
            if let Some(request_id) = ctx.request_id {
                let _ = write!(out, " request_id={request_id}");
            }
            if let Some(txn_id) = ctx.txn_id {
                let _ = write!(out, " txn_id={txn_id}");
            }
            if let Some(query_id) = ctx.query_id {
                let _ = write!(out, " query_id={query_id}");
            }
            for &(key, raw_val) in fields {
                let val = redact_value(key, raw_val);
                let _ = write!(out, " {key}={val}");
            }
            out
        }
        LogFormat::Json => {
            let mut out = String::from("{");
            out.push_str("\"level\":");
            push_json_escaped(&mut out, level.as_str());
            out.push_str(",\"target\":");
            push_json_escaped(&mut out, target);
            out.push_str(",\"message\":");
            push_json_escaped(&mut out, message);
            if let Some(request_id) = ctx.request_id {
                let _ = write!(out, ",\"request_id\":{request_id}");
            }
            if let Some(txn_id) = ctx.txn_id {
                let _ = write!(out, ",\"txn_id\":{txn_id}");
            }
            if let Some(query_id) = ctx.query_id {
                let _ = write!(out, ",\"query_id\":{query_id}");
            }
            if !fields.is_empty() {
                out.push_str(",\"fields\":{");
                for (i, &(key, raw_val)) in fields.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    push_json_escaped(&mut out, key);
                    out.push(':');
                    push_json_escaped(&mut out, redact_value(key, raw_val));
                }
                out.push('}');
            }
            out.push('}');
            out
        }
    }
}

/// Emits a structured log event to `stderr`, redacting sensitive field keys.
pub fn log_event(
    level: LogLevel,
    target: &str,
    message: &str,
    ctx: &TraceContext,
    fields: &[(&str, &str)],
    format: LogFormat,
) {
    let line = format_event(level, target, message, ctx, fields, format);
    let stderr = io::stderr();
    let mut handle = stderr.lock();
    let _ = writeln!(handle, "{line}");
}

/// Configurable logger that filters events below its configured [`LogLevel`].
#[derive(Clone, Copy, Debug)]
pub struct Logger {
    /// Maximum verbosity level emitted.
    pub level: LogLevel,
    /// Output encoding format.
    pub format: LogFormat,
}

impl Default for Logger {
    fn default() -> Self {
        Self {
            level: LogLevel::Info,
            format: LogFormat::Pretty,
        }
    }
}

impl Logger {
    /// Creates a new logger with the given level and format.
    pub const fn new(level: LogLevel, format: LogFormat) -> Self {
        Self { level, format }
    }

    /// Returns `true` if events at `level` will be emitted.
    pub fn enabled(&self, level: LogLevel) -> bool {
        level <= self.level
    }

    /// Emits an event if `level` is enabled by this logger.
    pub fn log(
        &self,
        level: LogLevel,
        target: &str,
        message: &str,
        ctx: &TraceContext,
        fields: &[(&str, &str)],
    ) {
        if self.enabled(level) {
            log_event(level, target, message, ctx, fields, self.format);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_sensitive_keys() {
        assert_eq!(redact_value("password", "hunter2"), REDACTED);
        assert_eq!(redact_value("DB_PASSWORD", "hunter2"), REDACTED);
        assert_eq!(redact_value("api_key", "sk-123"), REDACTED);
        assert_eq!(redact_value("tls_key", "pem-data"), REDACTED);
        assert_eq!(redact_value("Authorization", "Bearer abc"), REDACTED);
        assert_eq!(redact_value("username", "alice"), "alice");
    }

    #[test]
    fn formats_pretty_event_with_context_and_redaction() {
        let ctx = TraceContext::new()
            .with_request_id(7)
            .with_txn_id(42)
            .with_query_id(99);
        let line = format_event(
            LogLevel::Info,
            "scrudb::server",
            "authenticated",
            &ctx,
            &[("user", "alice"), ("password", "supersecret")],
            LogFormat::Pretty,
        );
        assert_eq!(
            line,
            "[INFO] scrudb::server: authenticated request_id=7 txn_id=42 query_id=99 user=alice password=[REDACTED]"
        );
    }

    #[test]
    fn formats_json_event_with_escaping_and_redaction() {
        let ctx = TraceContext::new().with_request_id(1);
        let line = format_event(
            LogLevel::Warn,
            "scrudb::sql",
            "bad \"query\"\nline2",
            &ctx,
            &[("token", "secret-token"), ("table", "users")],
            LogFormat::Json,
        );
        assert_eq!(
            line,
            r#"{"level":"WARN","target":"scrudb::sql","message":"bad \"query\"\nline2","request_id":1,"fields":{"token":"[REDACTED]","table":"users"}}"#
        );
    }

    #[test]
    fn level_filtering_and_parsing() {
        let logger = Logger::new(LogLevel::Warn, LogFormat::Json);
        assert!(logger.enabled(LogLevel::Error));
        assert!(logger.enabled(LogLevel::Warn));
        assert!(!logger.enabled(LogLevel::Info));
        assert!(!logger.enabled(LogLevel::Debug));

        assert_eq!("JSON".parse::<LogFormat>().unwrap(), LogFormat::Json);
        assert_eq!("warning".parse::<LogLevel>().unwrap(), LogLevel::Warn);
        assert!("invalid".parse::<LogFormat>().is_err());
        assert!("invalid".parse::<LogLevel>().is_err());
    }
}

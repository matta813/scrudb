//! Configuration loading, environment overrides, and validation for `scrudb`.

use std::env;
use std::fmt;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::error::{DbError, Result};
use crate::telemetry::{LogFormat, LogLevel};

/// Minimum valid buffer pool size (one 4 KiB page).
const MIN_BUFFER_POOL_BYTES: usize = 4 * 1024;

/// Default filename for the `scrudb` configuration file.
pub const DEFAULT_CONFIG_FILENAME: &str = "scrudb.conf";

/// Environment variable specifying the path to a `scrudb` configuration file.
pub const CONFIG_PATH_ENV: &str = "SCRUDB_CONFIG";

/// Returns the platform-idiomatic default configuration file path.
///
/// - Linux/BSD/other Unix: `/etc/scrudb/scrudb.conf`
/// - macOS (Apple Silicon): `/opt/homebrew/etc/scrudb/scrudb.conf`
/// - macOS (Intel): `/usr/local/etc/scrudb/scrudb.conf`
/// - Windows: `%ProgramData%\scrudb\scrudb.conf` (falling back to `C:\ProgramData`)
#[must_use]
pub fn default_config_path() -> PathBuf {
    platform_default_paths().0
}

/// Returns the platform-idiomatic default database data directory path.
///
/// - Linux/BSD/other Unix: `/var/lib/scrudb`
/// - macOS (Apple Silicon): `/opt/homebrew/var/scrudb`
/// - macOS (Intel): `/usr/local/var/scrudb`
/// - Windows: `%ProgramData%\scrudb\data` (falling back to `C:\ProgramData`)
#[must_use]
pub fn default_data_dir() -> PathBuf {
    platform_default_paths().1
}

#[cfg(target_os = "windows")]
fn platform_default_paths() -> (PathBuf, PathBuf) {
    let program_data = env::var("ProgramData").ok();
    windows_default_paths(program_data.as_deref())
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn platform_default_paths() -> (PathBuf, PathBuf) {
    (
        PathBuf::from("/opt/homebrew/etc/scrudb").join(DEFAULT_CONFIG_FILENAME),
        PathBuf::from("/opt/homebrew/var/scrudb"),
    )
}

#[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
fn platform_default_paths() -> (PathBuf, PathBuf) {
    (
        PathBuf::from("/usr/local/etc/scrudb").join(DEFAULT_CONFIG_FILENAME),
        PathBuf::from("/usr/local/var/scrudb"),
    )
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn platform_default_paths() -> (PathBuf, PathBuf) {
    (
        PathBuf::from("/etc/scrudb").join(DEFAULT_CONFIG_FILENAME),
        PathBuf::from("/var/lib/scrudb"),
    )
}

#[cfg(any(target_os = "windows", test))]
fn windows_default_paths(program_data: Option<&str>) -> (PathBuf, PathBuf) {
    let base = program_data
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(r"C:\ProgramData");
    let root = PathBuf::from(base).join("scrudb");
    (root.join(DEFAULT_CONFIG_FILENAME), root.join("data"))
}

/// Write-ahead log durability mode.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum WalSyncMode {
    /// Call `fsync` after every commit batch.
    #[default]
    Fsync,
    /// Call `fdatasync` after every commit batch.
    Fdatasync,
    /// Do not explicitly sync WAL writes (testing / non-durable mode).
    None,
}

impl WalSyncMode {
    /// Returns the lowercase string name of the sync mode.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fsync => "fsync",
            Self::Fdatasync => "fdatasync",
            Self::None => "none",
        }
    }
}

impl fmt::Display for WalSyncMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for WalSyncMode {
    type Err = DbError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fsync" => Ok(Self::Fsync),
            "fdatasync" => Ok(Self::Fdatasync),
            "none" | "off" => Ok(Self::None),
            other => Err(DbError::config_error(format!(
                "invalid wal_sync_mode '{other}'; expected fsync|fdatasync|none"
            ))),
        }
    }
}

/// Runtime configuration for a `scrudb` server instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Config {
    /// Directory containing database files and WAL segments.
    pub data_dir: PathBuf,
    /// Maximum size of the buffer pool in bytes.
    pub buffer_pool_size_bytes: usize,
    /// Durability mode for WAL flushes.
    pub wal_sync_mode: WalSyncMode,
    /// TCP bind address for client connections (e.g. `127.0.0.1:5432`).
    pub listen_addr: String,
    /// Maximum concurrent client connections.
    pub max_connections: usize,
    /// Optional TCP bind address for HTTP `/healthz`, `/readyz`, `/metrics`, and optional `/query`.
    pub metrics_listen_addr: Option<String>,
    /// Whether the HTTP `POST /query` JSON API is enabled on the metrics listener.
    pub http_query_enabled: bool,
    /// Optional path to a PEM-encoded TLS certificate file.
    pub tls_cert: Option<PathBuf>,
    /// Optional path to a PEM-encoded TLS private key file.
    pub tls_key: Option<PathBuf>,
    /// Structured log output format.
    pub log_format: LogFormat,
    /// Maximum verbosity level for log events.
    pub log_level: LogLevel,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            data_dir: PathBuf::from("./data"),
            buffer_pool_size_bytes: 64 * 1024 * 1024,
            wal_sync_mode: WalSyncMode::Fsync,
            listen_addr: String::from("127.0.0.1:5432"),
            max_connections: 100,
            metrics_listen_addr: None,
            http_query_enabled: false,
            tls_cert: None,
            tls_key: None,
            log_format: LogFormat::Pretty,
            log_level: LogLevel::Info,
        }
    }
}

/// Result of resolving runtime configuration across defaults, file, environment, and CLI.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedConfig {
    /// Final validated configuration.
    pub config: Config,
    /// Configuration file path that was loaded, if any.
    pub config_path: Option<PathBuf>,
}

/// CLI override values supplied to `scrudb serve`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CliConfigOverrides<'a> {
    /// Explicit `--config` file path.
    pub config_path: Option<&'a Path>,
    /// Explicit `--listen` bind address override.
    pub listen_addr: Option<&'a str>,
    /// Explicit `--data-dir` directory override.
    pub data_dir: Option<&'a Path>,
    /// Explicit `--metrics-listen` bind address override.
    pub metrics_listen_addr: Option<&'a str>,
    /// Explicit `--enable-http-query` override.
    pub http_query_enabled: Option<bool>,
}

impl Config {
    /// Parses a minimal TOML configuration document into a [`Config`].
    ///
    /// Supports `#` comments, optional `[section]` headers, quoted strings,
    /// and integer values (with optional `_` separators). Missing keys retain
    /// their [`Config::default`] values.
    pub fn from_toml_str(input: &str) -> Result<Self> {
        let mut config = Self::default();
        let mut section: Option<&str> = None;

        for (idx, raw_line) in input.lines().enumerate() {
            let line_no = idx + 1;
            let stripped = strip_toml_comment(raw_line).trim();
            if stripped.is_empty() {
                continue;
            }

            if let Some(rest) = stripped.strip_prefix('[') {
                let name = rest.strip_suffix(']').ok_or_else(|| {
                    DbError::config_error(format!("line {line_no}: unclosed TOML table header"))
                })?;
                let name = name.trim();
                if name.is_empty() {
                    return Err(DbError::config_error(format!(
                        "line {line_no}: empty TOML table header"
                    )));
                }
                section = Some(name);
                continue;
            }

            let (raw_key, raw_val) = stripped.split_once('=').ok_or_else(|| {
                DbError::config_error(format!("line {line_no}: expected 'key = value'"))
            })?;
            let key = raw_key.trim();
            if key.is_empty() {
                return Err(DbError::config_error(format!("line {line_no}: empty key")));
            }
            let val = parse_toml_scalar(raw_val.trim(), line_no)?;

            let qualified_key = match section {
                Some(sec) => format!("{sec}.{key}"),
                None => key.to_string(),
            };
            config.apply_key_value(&qualified_key, &val, line_no)?;
        }

        Ok(config)
    }

    /// Reads and parses a TOML configuration file from disk into a [`Config`].
    ///
    /// # Errors
    ///
    /// Returns a [`DbError`] with the file path in its message if the file cannot
    /// be read or contains syntax errors, unknown keys, or invalid values.
    pub fn from_toml_file(path: &Path) -> Result<Self> {
        let contents = fs::read_to_string(path).map_err(|err| {
            DbError::config_error(format!(
                "failed to read config file '{}': {err}",
                path.display()
            ))
        })?;
        Self::from_toml_str(&contents)
            .map_err(|err| err.with_context(format!("config file '{}'", path.display())))
    }

    /// Resolves server configuration using the current process environment and
    /// platform-default config path.
    ///
    /// Precedence (highest to lowest):
    /// 1. CLI flags (`--listen`, `--data-dir`)
    /// 2. Environment variables (`SCRUDB_*`)
    /// 3. Configuration file (`--config`, `SCRUDB_CONFIG`, or platform default if present)
    /// 4. Built-in defaults ([`Config::default`])
    pub fn resolve_for_serve(overrides: CliConfigOverrides<'_>) -> Result<ResolvedConfig> {
        let default_path = default_config_path();
        Self::resolve_from(overrides, env::vars(), Some(&default_path))
    }

    /// Resolves configuration from explicit CLI overrides, an iterator of environment
    /// variables, and an optional default configuration file path.
    ///
    /// An explicitly configured file (`overrides.config_path` or `SCRUDB_CONFIG`) must
    /// exist and be valid; the `default_config_path` is loaded only when it exists.
    pub fn resolve_from<I, K, V>(
        overrides: CliConfigOverrides<'_>,
        env_vars: I,
        default_config_path: Option<&Path>,
    ) -> Result<ResolvedConfig>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let env_pairs: Vec<(String, String)> = env_vars
            .into_iter()
            .map(|(k, v)| (k.as_ref().to_string(), v.as_ref().to_string()))
            .collect();

        let env_config_path = env_pairs
            .iter()
            .rev()
            .find(|(k, _)| k == CONFIG_PATH_ENV)
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);

        let (mut config, loaded_path) = if let Some(explicit) = overrides.config_path {
            (
                Self::from_toml_file(explicit)?,
                Some(explicit.to_path_buf()),
            )
        } else if let Some(from_env) = env_config_path {
            (Self::from_toml_file(&from_env)?, Some(from_env))
        } else if let Some(default_path) = default_config_path.filter(|p| p.exists()) {
            (
                Self::from_toml_file(default_path)?,
                Some(default_path.to_path_buf()),
            )
        } else {
            (Self::default(), None)
        };

        config.apply_env_from(
            env_pairs
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .filter(|(k, _)| *k != CONFIG_PATH_ENV),
        )?;

        if let Some(listen) = overrides.listen_addr {
            config.listen_addr = listen.to_string();
        }
        if let Some(data_dir) = overrides.data_dir {
            config.data_dir = data_dir.to_path_buf();
        }
        if let Some(metrics_listen) = overrides.metrics_listen_addr {
            config.metrics_listen_addr = opt_string(metrics_listen);
        }
        if let Some(http_query_enabled) = overrides.http_query_enabled {
            config.http_query_enabled = http_query_enabled;
        }

        config.validate()?;

        Ok(ResolvedConfig {
            config,
            config_path: loaded_path,
        })
    }

    /// Overrides configuration fields from process environment variables prefixed with `SCRUDB_`.
    pub fn apply_env(&mut self) -> Result<()> {
        self.apply_env_from(env::vars())
    }

    /// Overrides configuration fields from an arbitrary iterator of `(key, value)` pairs.
    pub fn apply_env_from<I, K, V>(&mut self, vars: I) -> Result<()>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        for (key, value) in vars {
            let key = key.as_ref();
            let value = value.as_ref();
            match key {
                "SCRUDB_DATA_DIR" => self.data_dir = PathBuf::from(value),
                "SCRUDB_BUFFER_POOL_SIZE_BYTES" => {
                    self.buffer_pool_size_bytes = parse_usize(key, value)?;
                }
                "SCRUDB_WAL_SYNC_MODE" => {
                    self.wal_sync_mode = WalSyncMode::from_str(value)?;
                }
                "SCRUDB_LISTEN_ADDR" => self.listen_addr = value.to_string(),
                "SCRUDB_MAX_CONNECTIONS" => {
                    self.max_connections = parse_usize(key, value)?;
                }
                "SCRUDB_METRICS_LISTEN_ADDR" => {
                    self.metrics_listen_addr = opt_string(value);
                }
                "SCRUDB_HTTP_QUERY_ENABLED" => {
                    self.http_query_enabled = parse_bool(key, value)?;
                }
                "SCRUDB_TLS_CERT" => self.tls_cert = opt_path(value),
                "SCRUDB_TLS_KEY" => self.tls_key = opt_path(value),
                "SCRUDB_LOG_FORMAT" => {
                    self.log_format = LogFormat::from_str(value)?;
                }
                "SCRUDB_LOG_LEVEL" => {
                    self.log_level = LogLevel::from_str(value)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Validates configuration invariants and returns a [`DbError`] on failure.
    pub fn validate(&self) -> Result<()> {
        if self.data_dir.as_os_str().is_empty() {
            return Err(DbError::config_error("data_dir must not be empty"));
        }
        if self.buffer_pool_size_bytes < MIN_BUFFER_POOL_BYTES {
            return Err(DbError::config_error(format!(
                "buffer_pool_size_bytes must be at least {MIN_BUFFER_POOL_BYTES}"
            )));
        }
        if self.max_connections == 0 {
            return Err(DbError::config_error(
                "max_connections must be greater than 0",
            ));
        }
        if self.listen_addr.parse::<SocketAddr>().is_err() {
            return Err(DbError::config_error(format!(
                "listen_addr '{}' is not a valid socket address",
                self.listen_addr
            )));
        }
        if let Some(ref addr) = self.metrics_listen_addr
            && addr.parse::<SocketAddr>().is_err()
        {
            return Err(DbError::config_error(format!(
                "metrics_listen_addr '{addr}' is not a valid socket address"
            )));
        }
        match (&self.tls_cert, &self.tls_key) {
            (Some(_), None) | (None, Some(_)) => {
                return Err(DbError::config_error(
                    "tls_cert and tls_key must both be set or both be omitted",
                ));
            }
            _ => {}
        }
        Ok(())
    }

    fn apply_key_value(&mut self, key: &str, value: &str, line_no: usize) -> Result<()> {
        let base_key = key.rsplit_once('.').map_or(key, |(_, k)| k);
        match base_key {
            "data_dir" => self.data_dir = PathBuf::from(value),
            "buffer_pool_size_bytes" => {
                self.buffer_pool_size_bytes = parse_usize(key, value)
                    .map_err(|e| e.with_context(format!("line {line_no}")))?;
            }
            "wal_sync_mode" => {
                self.wal_sync_mode = WalSyncMode::from_str(value)
                    .map_err(|e| e.with_context(format!("line {line_no}")))?;
            }
            "listen_addr" => self.listen_addr = value.to_string(),
            "max_connections" => {
                self.max_connections = parse_usize(key, value)
                    .map_err(|e| e.with_context(format!("line {line_no}")))?;
            }
            "metrics_listen_addr" => self.metrics_listen_addr = opt_string(value),
            "http_query_enabled" => {
                self.http_query_enabled = parse_bool(key, value)
                    .map_err(|e| e.with_context(format!("line {line_no}")))?;
            }
            "tls_cert" => self.tls_cert = opt_path(value),
            "tls_key" => self.tls_key = opt_path(value),
            "log_format" => {
                self.log_format = LogFormat::from_str(value)
                    .map_err(|e| e.with_context(format!("line {line_no}")))?;
            }
            "log_level" => {
                self.log_level = LogLevel::from_str(value)
                    .map_err(|e| e.with_context(format!("line {line_no}")))?;
            }
            _ => {
                return Err(DbError::config_error(format!(
                    "line {line_no}: unknown configuration key '{key}'"
                )));
            }
        }
        Ok(())
    }
}

fn opt_path(value: &str) -> Option<PathBuf> {
    if value.is_empty() {
        None
    } else {
        Some(PathBuf::from(value))
    }
}

fn opt_string(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn parse_bool(key: &str, value: &str) -> Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(DbError::config_error(format!(
            "invalid boolean for '{key}': '{value}'; expected true|false"
        ))),
    }
}

fn parse_usize(key: &str, value: &str) -> Result<usize> {
    let cleaned = value.replace('_', "");
    cleaned
        .parse::<usize>()
        .map_err(|_| DbError::config_error(format!("invalid integer for '{key}': '{value}'")))
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escape = false;

    for (idx, ch) in line.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        if in_double {
            match ch {
                '\\' => escape = true,
                '"' => in_double = false,
                _ => {}
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

fn parse_toml_scalar(raw: &str, line_no: usize) -> Result<String> {
    if raw.is_empty() {
        return Err(DbError::config_error(format!(
            "line {line_no}: empty value"
        )));
    }
    if let Some(inner) = raw.strip_prefix('"') {
        let content = inner.strip_suffix('"').ok_or_else(|| {
            DbError::config_error(format!("line {line_no}: unterminated double-quoted string"))
        })?;
        let mut out = String::with_capacity(content.len());
        let mut chars = content.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        return Err(DbError::config_error(format!(
                            "line {line_no}: unsupported escape '\\{other}'"
                        )));
                    }
                    None => {
                        return Err(DbError::config_error(format!(
                            "line {line_no}: dangling escape sequence"
                        )));
                    }
                }
            } else {
                out.push(ch);
            }
        }
        return Ok(out);
    }
    if let Some(inner) = raw.strip_prefix('\'') {
        let content = inner.strip_suffix('\'').ok_or_else(|| {
            DbError::config_error(format!("line {line_no}: unterminated single-quoted string"))
        })?;
        return Ok(content.to_string());
    }
    Ok(raw.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        let cfg = Config::default();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn parses_toml_with_sections_comments_and_underscores() {
        let toml = r#"
            # Top-level comment
            data_dir = "/var/lib/scrudb" # inline comment

            [storage]
            buffer_pool_size_bytes = 16_777_216
            wal_sync_mode = "fdatasync"

            [server]
            listen_addr = '0.0.0.0:6432'
            max_connections = 250
            tls_cert = "/etc/scrudb/cert.pem"
            tls_key = "/etc/scrudb/key.pem"

            [logging]
            log_format = "json"
            log_level = "debug"
        "#;

        let cfg = Config::from_toml_str(toml).unwrap();
        assert_eq!(cfg.data_dir, PathBuf::from("/var/lib/scrudb"));
        assert_eq!(cfg.buffer_pool_size_bytes, 16_777_216);
        assert_eq!(cfg.wal_sync_mode, WalSyncMode::Fdatasync);
        assert_eq!(cfg.listen_addr, "0.0.0.0:6432");
        assert_eq!(cfg.max_connections, 250);
        assert_eq!(cfg.tls_cert, Some(PathBuf::from("/etc/scrudb/cert.pem")));
        assert_eq!(cfg.tls_key, Some(PathBuf::from("/etc/scrudb/key.pem")));
        assert_eq!(cfg.log_format, LogFormat::Json);
        assert_eq!(cfg.log_level, LogLevel::Debug);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn applies_env_overrides() {
        let mut cfg = Config::default();
        cfg.apply_env_from([
            ("SCRUDB_DATA_DIR", "/tmp/db"),
            ("SCRUDB_BUFFER_POOL_SIZE_BYTES", "8192"),
            ("SCRUDB_WAL_SYNC_MODE", "none"),
            ("SCRUDB_LISTEN_ADDR", "127.0.0.1:9999"),
            ("SCRUDB_MAX_CONNECTIONS", "4"),
            ("SCRUDB_LOG_FORMAT", "json"),
            ("SCRUDB_LOG_LEVEL", "warn"),
        ])
        .unwrap();

        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/db"));
        assert_eq!(cfg.buffer_pool_size_bytes, 8192);
        assert_eq!(cfg.wal_sync_mode, WalSyncMode::None);
        assert_eq!(cfg.listen_addr, "127.0.0.1:9999");
        assert_eq!(cfg.max_connections, 4);
        assert_eq!(cfg.log_format, LogFormat::Json);
        assert_eq!(cfg.log_level, LogLevel::Warn);
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn validate_rejects_invalid_configurations() {
        let mut cfg = Config {
            tls_cert: Some(PathBuf::from("cert.pem")),
            ..Config::default()
        };
        assert!(cfg.validate().is_err());

        cfg.tls_key = Some(PathBuf::from("key.pem"));
        cfg.max_connections = 0;
        assert!(cfg.validate().is_err());

        cfg.max_connections = 10;
        cfg.listen_addr = "not-an-addr".to_string();
        assert!(cfg.validate().is_err());

        cfg.listen_addr = "127.0.0.1:5432".to_string();
        cfg.buffer_pool_size_bytes = 128;
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn rejects_unknown_toml_key() {
        let err = Config::from_toml_str("unknown_setting = 123").unwrap_err();
        assert_eq!(err.kind(), crate::error::ErrorKind::ConfigError);
        assert!(err.to_string().contains("unknown configuration key"));
    }

    #[test]
    fn platform_default_paths_are_non_empty_and_named() {
        let cfg_path = default_config_path();
        let data_dir = default_data_dir();
        assert_eq!(
            cfg_path.file_name().and_then(|s| s.to_str()),
            Some(DEFAULT_CONFIG_FILENAME)
        );
        assert!(!data_dir.as_os_str().is_empty());
        assert!(cfg_path.is_absolute());
        assert!(data_dir.is_absolute());
    }

    #[test]
    fn windows_default_paths_respect_program_data_and_fallback() {
        let (cfg, data) = windows_default_paths(Some(r"D:\AppData"));
        assert_eq!(
            cfg,
            PathBuf::from(r"D:\AppData")
                .join("scrudb")
                .join(DEFAULT_CONFIG_FILENAME)
        );
        assert_eq!(
            data,
            PathBuf::from(r"D:\AppData").join("scrudb").join("data")
        );

        let (fallback_cfg, fallback_data) = windows_default_paths(Some("   "));
        assert_eq!(
            fallback_cfg,
            PathBuf::from(r"C:\ProgramData")
                .join("scrudb")
                .join(DEFAULT_CONFIG_FILENAME)
        );
        assert_eq!(
            fallback_data,
            PathBuf::from(r"C:\ProgramData").join("scrudb").join("data")
        );
    }

    #[test]
    fn loads_toml_file_and_reports_path_on_errors() {
        let dir = env::temp_dir().join(format!("scrudb-config-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let valid = dir.join("valid.conf");
        fs::write(&valid, "data_dir = \"/tmp/custom\"\nmax_connections = 42\n").unwrap();
        let cfg = Config::from_toml_file(&valid).unwrap();
        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/custom"));
        assert_eq!(cfg.max_connections, 42);

        let missing = dir.join("missing.conf");
        let err = Config::from_toml_file(&missing).unwrap_err();
        assert_eq!(err.kind(), crate::error::ErrorKind::ConfigError);
        assert!(err.to_string().contains("missing.conf"));

        let invalid = dir.join("invalid.conf");
        fs::write(&invalid, "bogus_key = 1\n").unwrap();
        let err = Config::from_toml_file(&invalid).unwrap_err();
        assert_eq!(err.kind(), crate::error::ErrorKind::ConfigError);
        let msg = err.to_string();
        assert!(msg.contains("invalid.conf"));
        assert!(msg.contains("bogus_key"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_enforces_cli_over_env_over_file_over_defaults() {
        let dir = env::temp_dir().join(format!("scrudb-resolve-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let cfg_file = dir.join("scrudb.conf");
        fs::write(
            &cfg_file,
            r#"
                data_dir = "/from/file"
                listen_addr = "127.0.0.1:6000"
                max_connections = 50
                wal_sync_mode = "fdatasync"
            "#,
        )
        .unwrap();

        let resolved = Config::resolve_from(
            CliConfigOverrides {
                config_path: Some(&cfg_file),
                listen_addr: Some("127.0.0.1:7000"),
                data_dir: None,
                metrics_listen_addr: Some("127.0.0.1:9187"),
                http_query_enabled: Some(true),
            },
            [
                ("SCRUDB_LISTEN_ADDR", "127.0.0.1:6500"),
                ("SCRUDB_DATA_DIR", "/from/env"),
                ("SCRUDB_MAX_CONNECTIONS", "75"),
                ("SCRUDB_METRICS_LISTEN_ADDR", "127.0.0.1:9199"),
                ("SCRUDB_HTTP_QUERY_ENABLED", "false"),
            ],
            None,
        )
        .unwrap();

        assert_eq!(resolved.config_path, Some(cfg_file.clone()));
        assert_eq!(resolved.config.listen_addr, "127.0.0.1:7000");
        assert_eq!(resolved.config.data_dir, PathBuf::from("/from/env"));
        assert_eq!(resolved.config.max_connections, 75);
        assert_eq!(
            resolved.config.metrics_listen_addr.as_deref(),
            Some("127.0.0.1:9187")
        );
        assert!(resolved.config.http_query_enabled);
        assert_eq!(resolved.config.wal_sync_mode, WalSyncMode::Fdatasync);
        assert_eq!(
            resolved.config.buffer_pool_size_bytes,
            Config::default().buffer_pool_size_bytes
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_handles_env_config_and_missing_default_path() {
        let dir = env::temp_dir().join(format!("scrudb-resolve-env-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let missing_default = dir.join("nonexistent.conf");
        let resolved = Config::resolve_from(
            CliConfigOverrides::default(),
            std::iter::empty::<(&str, &str)>(),
            Some(&missing_default),
        )
        .unwrap();
        assert_eq!(resolved.config_path, None);
        assert_eq!(resolved.config, Config::default());

        let env_cfg = dir.join("env.conf");
        fs::write(&env_cfg, "max_connections = 12\n").unwrap();
        let resolved = Config::resolve_from(
            CliConfigOverrides::default(),
            [(CONFIG_PATH_ENV, env_cfg.to_str().unwrap())],
            Some(&missing_default),
        )
        .unwrap();
        assert_eq!(resolved.config_path, Some(env_cfg));
        assert_eq!(resolved.config.max_connections, 12);

        let err = Config::resolve_from(
            CliConfigOverrides::default(),
            [(CONFIG_PATH_ENV, missing_default.to_str().unwrap())],
            None,
        )
        .unwrap_err();
        assert_eq!(err.kind(), crate::error::ErrorKind::ConfigError);
        assert!(err.to_string().contains("nonexistent.conf"));

        let _ = fs::remove_dir_all(&dir);
    }
}

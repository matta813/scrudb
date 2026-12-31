//! Server runtime stubs, exit codes, and graceful shutdown helpers.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Standard Unix-style process exit codes returned by CLI handlers.
pub struct ExitCode;

impl ExitCode {
    /// Successful execution (`0`).
    pub const OK: u8 = 0;
    /// Runtime or operational error (`1`).
    pub const ERROR: u8 = 1;
    /// Invalid CLI invocation or argument error (`2`).
    pub const USAGE: u8 = 2;
}

/// Cooperative shutdown signal backed by an [`Arc<AtomicBool>`].
#[derive(Debug, Clone, Default)]
pub struct ShutdownFlag {
    flag: Arc<AtomicBool>,
}

impl ShutdownFlag {
    /// Creates a new shutdown flag initialized to the running state (`false`).
    #[must_use]
    pub fn new() -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Signals that a graceful shutdown has been requested.
    pub fn request_shutdown(&self) {
        self.flag.store(true, Ordering::Release);
    }

    /// Returns `true` if a shutdown has been requested.
    #[must_use]
    pub fn is_shutdown_requested(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    /// Returns a cloned handle to the underlying [`Arc<AtomicBool>`].
    #[must_use]
    pub fn as_arc(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.flag)
    }
}

/// Runs the stub handler for `scrudb serve`.
pub fn handle_serve(config: Option<&Path>, listen: Option<&str>, data_dir: Option<&Path>) -> u8 {
    let config_display = config.map_or("<default>".to_string(), |p| p.display().to_string());
    let listen_display = listen.unwrap_or("<default>");
    let data_dir_display = data_dir.map_or("<default>".to_string(), |p| p.display().to_string());

    println!(
        "scrudb serve: not yet implemented (config={config_display}, listen={listen_display}, data_dir={data_dir_display})"
    );
    ExitCode::ERROR
}

/// Runs the stub handler for `scrudb repl`.
pub fn handle_repl(data_dir: Option<&Path>) -> u8 {
    let data_dir_display = data_dir.map_or("<default>".to_string(), |p| p.display().to_string());
    println!("scrudb repl: not yet implemented (data_dir={data_dir_display})");
    ExitCode::ERROR
}

/// Runs the stub handler for `scrudb exec`.
pub fn handle_exec(sql: &str, data_dir: Option<&Path>) -> u8 {
    let data_dir_display = data_dir.map_or("<default>".to_string(), |p| p.display().to_string());
    println!("scrudb exec: not yet implemented (data_dir={data_dir_display}, sql={sql:?})");
    ExitCode::ERROR
}

/// Diagnostic inspection result for a `data_dir` path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorReport {
    /// Path that was checked.
    pub data_dir: String,
    /// Whether the path exists on disk.
    pub exists: bool,
    /// Whether the path is a directory.
    pub is_dir: bool,
}

impl DoctorReport {
    /// Inspects `data_dir` on the filesystem.
    #[must_use]
    pub fn check(data_dir: &Path) -> Self {
        let exists = data_dir.exists();
        let is_dir = data_dir.is_dir();
        Self {
            data_dir: data_dir.display().to_string(),
            exists,
            is_dir,
        }
    }

    /// Returns `true` when the data directory exists and is a directory.
    #[must_use]
    pub fn is_healthy(&self) -> bool {
        self.exists && self.is_dir
    }

    /// Formats the report as human-readable text.
    #[must_use]
    pub fn format_text(&self) -> String {
        let status = if self.is_healthy() { "ok" } else { "error" };
        format!(
            "status: {status}\ndata_dir: {}\nexists: {}\nis_dir: {}",
            self.data_dir, self.exists, self.is_dir
        )
    }

    /// Formats the report as a single-line JSON object.
    #[must_use]
    pub fn format_json(&self) -> String {
        let status = if self.is_healthy() { "ok" } else { "error" };
        let escaped_dir = escape_json_string(&self.data_dir);
        format!(
            "{{\"status\":\"{status}\",\"data_dir\":\"{escaped_dir}\",\"exists\":{},\"is_dir\":{}}}",
            self.exists, self.is_dir
        )
    }
}

/// Runs `scrudb doctor`, inspecting `data_dir` and printing text or JSON output.
pub fn handle_doctor(data_dir: &Path, json: bool) -> u8 {
    let report = DoctorReport::check(data_dir);
    if json {
        println!("{}", report.format_json());
    } else {
        println!("{}", report.format_text());
    }

    if report.is_healthy() {
        ExitCode::OK
    } else {
        ExitCode::ERROR
    }
}

fn escape_json_string(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_path(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("scrudb-server-test-{label}-{nanos}"))
    }

    #[test]
    fn shutdown_flag_coordinates_across_clones() {
        let flag = ShutdownFlag::new();
        let clone = flag.clone();
        let raw = flag.as_arc();

        assert!(!flag.is_shutdown_requested());
        assert!(!clone.is_shutdown_requested());
        assert!(!raw.load(Ordering::Acquire));

        clone.request_shutdown();

        assert!(flag.is_shutdown_requested());
        assert!(clone.is_shutdown_requested());
        assert!(raw.load(Ordering::Acquire));
    }

    #[test]
    fn doctor_reports_existing_directory_as_ok() {
        let dir = unique_temp_path("existing-dir");
        fs::create_dir_all(&dir).expect("create temp dir");

        let report = DoctorReport::check(&dir);
        assert!(report.exists);
        assert!(report.is_dir);
        assert!(report.is_healthy());
        assert!(report.format_text().contains("status: ok"));
        assert!(report.format_json().contains("\"status\":\"ok\""));
        assert_eq!(handle_doctor(&dir, false), ExitCode::OK);
        assert_eq!(handle_doctor(&dir, true), ExitCode::OK);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_reports_missing_directory_as_error() {
        let dir = unique_temp_path("missing-dir");
        let _ = fs::remove_dir_all(&dir);

        let report = DoctorReport::check(&dir);
        assert!(!report.exists);
        assert!(!report.is_dir);
        assert!(!report.is_healthy());
        assert!(report.format_text().contains("status: error"));
        assert!(report.format_json().contains("\"status\":\"error\""));
        assert_eq!(handle_doctor(&dir, false), ExitCode::ERROR);
        assert_eq!(handle_doctor(&dir, true), ExitCode::ERROR);
    }

    #[test]
    fn doctor_reports_regular_file_as_error() {
        let file = unique_temp_path("regular-file");
        fs::write(&file, b"not a directory").expect("write temp file");

        let report = DoctorReport::check(&file);
        assert!(report.exists);
        assert!(!report.is_dir);
        assert!(!report.is_healthy());
        assert_eq!(handle_doctor(&file, true), ExitCode::ERROR);

        let _ = fs::remove_file(&file);
    }

    #[test]
    fn doctor_json_escapes_special_characters() {
        let report = DoctorReport {
            data_dir: "a\"b\\c\nd".to_string(),
            exists: false,
            is_dir: false,
        };
        assert_eq!(
            report.format_json(),
            "{\"status\":\"error\",\"data_dir\":\"a\\\"b\\\\c\\nd\",\"exists\":false,\"is_dir\":false}"
        );
    }
}

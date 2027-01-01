//! Server runtime stubs, exit codes, and graceful shutdown helpers.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use scrudb_storage::manifest::DatabaseManifest;
use scrudb_storage::wal::read_records_tolerant;

/// Standard manifest filename inside a `scrudb` data directory.
const MANIFEST_FILENAME: &str = "manifest.scrudb";

/// Standard WAL subdirectory name inside a `scrudb` data directory.
const WAL_DIRNAME: &str = "wal";

/// Standard lockfile name inside a `scrudb` data directory.
const LOCK_FILENAME: &str = "scrudb.lock";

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

/// Status of the `manifest.scrudb` check inside [`DoctorReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestStatus {
    /// Manifest exists and passed magic, version, and CRC32C checks.
    Ok,
    /// Manifest file does not exist yet (e.g. uninitialized directory).
    Missing,
    /// Manifest exists but could not be read or failed integrity validation.
    Error,
}

impl ManifestStatus {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Missing => "missing",
            Self::Error => "error",
        }
    }
}

/// Diagnostic details for `manifest.scrudb`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestReport {
    /// Validation outcome.
    pub status: ManifestStatus,
    /// Format version when decoded successfully.
    pub format_version: Option<u32>,
    /// Configured page size in bytes when decoded successfully.
    pub page_size: Option<u32>,
    /// Number of registered tables when decoded successfully.
    pub table_count: Option<usize>,
    /// Error message when validation failed.
    pub error: Option<String>,
}

impl ManifestReport {
    fn missing() -> Self {
        Self {
            status: ManifestStatus::Missing,
            format_version: None,
            page_size: None,
            table_count: None,
            error: None,
        }
    }

    fn error(message: impl Into<String>) -> Self {
        Self {
            status: ManifestStatus::Error,
            format_version: None,
            page_size: None,
            table_count: None,
            error: Some(message.into()),
        }
    }

    /// Returns `true` when the manifest is either valid or not yet initialized.
    #[must_use]
    pub fn is_healthy(&self) -> bool {
        self.status != ManifestStatus::Error
    }
}

/// Diagnostic details for WAL `.seg` segment scanning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalReport {
    /// Whether the `wal/` subdirectory exists.
    pub dir_exists: bool,
    /// Total number of `.seg` segment files found.
    pub segment_count: usize,
    /// Total number of valid WAL records decoded across all segments.
    pub valid_records: usize,
    /// Number of segments containing a torn tail or CRC32C corruption.
    pub corrupt_segments: usize,
    /// Number of segments that could not be read.
    pub unreadable_segments: usize,
    /// Total trailing bytes rejected across corrupted segments.
    pub truncated_bytes: usize,
}

impl WalReport {
    fn empty(dir_exists: bool) -> Self {
        Self {
            dir_exists,
            segment_count: 0,
            valid_records: 0,
            corrupt_segments: 0,
            unreadable_segments: 0,
            truncated_bytes: 0,
        }
    }

    /// Returns `true` when no WAL segments are corrupt or unreadable.
    #[must_use]
    pub fn is_healthy(&self) -> bool {
        self.corrupt_segments == 0 && self.unreadable_segments == 0
    }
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
    /// Manifest integrity check result.
    pub manifest: ManifestReport,
    /// WAL segment CRC32C & torn-tail scan result.
    pub wal: WalReport,
    /// Whether a lockfile (`scrudb.lock`) is currently present.
    pub lockfile_present: bool,
    /// Whether the directory is ready for recovery/startup without manual repair.
    pub recovery_ready: bool,
    /// Human-readable findings detected during the check.
    pub findings: Vec<String>,
}

impl DoctorReport {
    /// Inspects `data_dir` on the filesystem, including manifest and WAL integrity.
    #[must_use]
    pub fn check(data_dir: &Path) -> Self {
        let exists = data_dir.exists();
        let is_dir = data_dir.is_dir();
        let mut findings = Vec::new();

        if !exists {
            findings.push(format!("data_dir does not exist: {}", data_dir.display()));
            return Self {
                data_dir: data_dir.display().to_string(),
                exists,
                is_dir,
                manifest: ManifestReport::missing(),
                wal: WalReport::empty(false),
                lockfile_present: false,
                recovery_ready: false,
                findings,
            };
        }

        if !is_dir {
            findings.push(format!(
                "data_dir is not a directory: {}",
                data_dir.display()
            ));
            return Self {
                data_dir: data_dir.display().to_string(),
                exists,
                is_dir,
                manifest: ManifestReport::missing(),
                wal: WalReport::empty(false),
                lockfile_present: false,
                recovery_ready: false,
                findings,
            };
        }

        let lockfile_present = data_dir.join(LOCK_FILENAME).exists();
        let manifest = check_manifest(data_dir, &mut findings);
        let wal = check_wal(data_dir, &mut findings);
        let recovery_ready = manifest.is_healthy() && wal.is_healthy();

        Self {
            data_dir: data_dir.display().to_string(),
            exists,
            is_dir,
            manifest,
            wal,
            lockfile_present,
            recovery_ready,
            findings,
        }
    }

    /// Returns `true` when the data directory exists, is a directory, and has no corruption findings.
    #[must_use]
    pub fn is_healthy(&self) -> bool {
        self.exists && self.is_dir && self.manifest.is_healthy() && self.wal.is_healthy()
    }

    /// Formats the report as human-readable text.
    #[must_use]
    pub fn format_text(&self) -> String {
        let status = if self.is_healthy() { "ok" } else { "error" };
        let mut out = format!(
            "status: {status}\ndata_dir: {}\nexists: {}\nis_dir: {}\nmanifest: {}\nwal_dir: {}\nwal_segments: {}\nwal_valid_records: {}\nwal_corrupt_segments: {}\nwal_truncated_bytes: {}\nlockfile_present: {}\nrecovery_ready: {}",
            self.data_dir,
            self.exists,
            self.is_dir,
            self.manifest.status.as_str(),
            self.wal.dir_exists,
            self.wal.segment_count,
            self.wal.valid_records,
            self.wal.corrupt_segments,
            self.wal.truncated_bytes,
            self.lockfile_present,
            self.recovery_ready
        );
        if let Some(version) = self.manifest.format_version {
            let _ = write!(out, "\nmanifest_version: {version}");
        }
        if let Some(page_size) = self.manifest.page_size {
            let _ = write!(out, "\nmanifest_page_size: {page_size}");
        }
        if let Some(tables) = self.manifest.table_count {
            let _ = write!(out, "\nmanifest_tables: {tables}");
        }
        if let Some(err) = &self.manifest.error {
            let _ = write!(out, "\nmanifest_error: {err}");
        }
        if !self.findings.is_empty() {
            out.push_str("\nfindings:");
            for finding in &self.findings {
                let _ = write!(out, "\n  - {finding}");
            }
        }
        out
    }

    /// Formats the report as a single-line JSON object.
    #[must_use]
    pub fn format_json(&self) -> String {
        let status = if self.is_healthy() { "ok" } else { "error" };
        let escaped_dir = escape_json_string(&self.data_dir);
        let manifest_version = opt_u32_json(self.manifest.format_version);
        let manifest_page_size = opt_u32_json(self.manifest.page_size);
        let manifest_tables = self
            .manifest
            .table_count
            .map_or_else(|| "null".to_string(), |n| n.to_string());
        let manifest_error = self.manifest.error.as_ref().map_or_else(
            || "null".to_string(),
            |e| format!("\"{}\"", escape_json_string(e)),
        );
        let findings_json = self
            .findings
            .iter()
            .map(|f| format!("\"{}\"", escape_json_string(f)))
            .collect::<Vec<_>>()
            .join(",");

        format!(
            "{{\"status\":\"{status}\",\"data_dir\":\"{escaped_dir}\",\"exists\":{},\"is_dir\":{},\"manifest\":{{\"status\":\"{}\",\"format_version\":{manifest_version},\"page_size\":{manifest_page_size},\"table_count\":{manifest_tables},\"error\":{manifest_error}}},\"wal\":{{\"dir_exists\":{},\"segment_count\":{},\"valid_records\":{},\"corrupt_segments\":{},\"unreadable_segments\":{},\"truncated_bytes\":{}}},\"lockfile_present\":{},\"recovery_ready\":{},\"findings\":[{findings_json}]}}",
            self.exists,
            self.is_dir,
            self.manifest.status.as_str(),
            self.wal.dir_exists,
            self.wal.segment_count,
            self.wal.valid_records,
            self.wal.corrupt_segments,
            self.wal.unreadable_segments,
            self.wal.truncated_bytes,
            self.lockfile_present,
            self.recovery_ready
        )
    }
}

fn opt_u32_json(value: Option<u32>) -> String {
    value.map_or_else(|| "null".to_string(), |v| v.to_string())
}

fn is_safe_relative_path(raw: &str) -> bool {
    let p = Path::new(raw);
    !p.is_absolute()
        && p.components()
            .all(|c| !matches!(c, std::path::Component::ParentDir))
}

fn check_manifest(data_dir: &Path, findings: &mut Vec<String>) -> ManifestReport {
    let path = data_dir.join(MANIFEST_FILENAME);
    if !path.exists() {
        return ManifestReport::missing();
    }

    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(err) => {
            let msg = format!("failed to read {MANIFEST_FILENAME}: {err}");
            findings.push(msg.clone());
            return ManifestReport::error(msg);
        }
    };

    let manifest = match DatabaseManifest::decode(&bytes) {
        Ok(m) => m,
        Err(err) => {
            let msg = format!("corrupt {MANIFEST_FILENAME}: {err}");
            findings.push(msg.clone());
            return ManifestReport::error(msg);
        }
    };

    let mut path_errors = Vec::new();
    for table in &manifest.tables {
        if !is_safe_relative_path(&table.data_file) {
            path_errors.push(format!(
                "manifest table '{}' has unsafe data_file path '{}'",
                table.name, table.data_file
            ));
        }
        if !is_safe_relative_path(&table.fsm_file) {
            path_errors.push(format!(
                "manifest table '{}' has unsafe fsm_file path '{}'",
                table.name, table.fsm_file
            ));
        }
    }

    if !path_errors.is_empty() {
        let joined = path_errors.join("; ");
        findings.extend(path_errors);
        return ManifestReport {
            status: ManifestStatus::Error,
            format_version: Some(manifest.format_version),
            page_size: Some(manifest.page_size),
            table_count: Some(manifest.tables.len()),
            error: Some(joined),
        };
    }

    ManifestReport {
        status: ManifestStatus::Ok,
        format_version: Some(manifest.format_version),
        page_size: Some(manifest.page_size),
        table_count: Some(manifest.tables.len()),
        error: None,
    }
}

fn check_wal(data_dir: &Path, findings: &mut Vec<String>) -> WalReport {
    let wal_dir = data_dir.join(WAL_DIRNAME);
    if !wal_dir.exists() {
        return WalReport::empty(false);
    }

    let entries = match fs::read_dir(&wal_dir) {
        Ok(e) => e,
        Err(err) => {
            let mut report = WalReport::empty(true);
            report.unreadable_segments = 1;
            findings.push(format!("failed to read {WAL_DIRNAME}/ directory: {err}"));
            return report;
        }
    };

    let mut seg_paths = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("seg") {
            seg_paths.push(path);
        }
    }
    seg_paths.sort();

    let mut report = WalReport::empty(true);
    report.segment_count = seg_paths.len();

    for path in seg_paths {
        let label = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("<unknown>");
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(err) => {
                report.unreadable_segments += 1;
                findings.push(format!("failed to read WAL segment '{label}': {err}"));
                continue;
            }
        };

        let scan = read_records_tolerant(&bytes);
        report.valid_records += scan.records.len();
        if scan.had_corrupt_tail {
            report.corrupt_segments += 1;
            report.truncated_bytes += scan.truncated_bytes;
            findings.push(format!(
                "WAL segment '{label}' has corrupt/torn tail: {} trailing byte(s) after offset {}",
                scan.truncated_bytes, scan.valid_len
            ));
        }
    }

    report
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
            manifest: ManifestReport::missing(),
            wal: WalReport::empty(false),
            lockfile_present: false,
            recovery_ready: false,
            findings: vec!["bad \"quote\"".to_string()],
        };
        assert_eq!(
            report.format_json(),
            "{\"status\":\"error\",\"data_dir\":\"a\\\"b\\\\c\\nd\",\"exists\":false,\"is_dir\":false,\"manifest\":{\"status\":\"missing\",\"format_version\":null,\"page_size\":null,\"table_count\":null,\"error\":null},\"wal\":{\"dir_exists\":false,\"segment_count\":0,\"valid_records\":0,\"corrupt_segments\":0,\"unreadable_segments\":0,\"truncated_bytes\":0},\"lockfile_present\":false,\"recovery_ready\":false,\"findings\":[\"bad \\\"quote\\\"\"]}"
        );
    }

    #[test]
    fn doctor_reports_valid_manifest_and_wal_as_ok() {
        use scrudb_storage::manifest::TableManifestEntry;
        use scrudb_storage::wal::{WalRecord, WalRecordType};

        let dir = unique_temp_path("valid-manifest-wal");
        let wal_dir = dir.join("wal");
        fs::create_dir_all(&wal_dir).expect("create wal dir");

        let mut manifest = DatabaseManifest::new(8192);
        manifest
            .register_table(TableManifestEntry {
                name: "users".to_string(),
                table_id: 1,
                data_file: "tables/users.dat".to_string(),
                fsm_file: "tables/users.fsm".to_string(),
                created_lsn: 1,
            })
            .expect("register table");
        fs::write(dir.join("manifest.scrudb"), manifest.encode()).expect("write manifest");

        let rec = WalRecord {
            lsn: 1,
            prev_lsn: 0,
            txn_id: 10,
            record_type: WalRecordType::Begin,
            timestamp_ms: 1_700_000_000_000,
            page_id: 0,
            payload: Vec::new(),
        };
        fs::write(wal_dir.join("000001.seg"), rec.encode()).expect("write wal segment");
        fs::write(dir.join("scrudb.lock"), b"1234").expect("write lockfile");

        let report = DoctorReport::check(&dir);
        assert!(report.is_healthy());
        assert!(report.recovery_ready);
        assert!(report.lockfile_present);
        assert_eq!(report.manifest.status, ManifestStatus::Ok);
        assert_eq!(report.manifest.format_version, Some(1));
        assert_eq!(report.manifest.page_size, Some(8192));
        assert_eq!(report.manifest.table_count, Some(1));
        assert_eq!(report.wal.segment_count, 1);
        assert_eq!(report.wal.valid_records, 1);
        assert_eq!(report.wal.corrupt_segments, 0);
        assert!(report.findings.is_empty());
        assert_eq!(handle_doctor(&dir, true), ExitCode::OK);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_detects_corrupt_manifest_crc() {
        let dir = unique_temp_path("corrupt-manifest");
        fs::create_dir_all(&dir).expect("create temp dir");

        let mut bytes = DatabaseManifest::new(8192).encode();
        bytes[0] ^= 0xFF;
        fs::write(dir.join("manifest.scrudb"), bytes).expect("write corrupt manifest");

        let report = DoctorReport::check(&dir);
        assert!(!report.is_healthy());
        assert!(!report.recovery_ready);
        assert_eq!(report.manifest.status, ManifestStatus::Error);
        assert!(report.manifest.error.is_some());
        assert!(!report.findings.is_empty());
        assert_eq!(handle_doctor(&dir, false), ExitCode::ERROR);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_detects_corrupt_wal_tail() {
        use scrudb_storage::wal::{WalRecord, WalRecordType};

        let dir = unique_temp_path("corrupt-wal");
        let wal_dir = dir.join("wal");
        fs::create_dir_all(&wal_dir).expect("create wal dir");

        let rec = WalRecord {
            lsn: 1,
            prev_lsn: 0,
            txn_id: 10,
            record_type: WalRecordType::Begin,
            timestamp_ms: 1_700_000_000_000,
            page_id: 0,
            payload: Vec::new(),
        };
        let mut bytes = rec.encode();
        bytes.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);
        fs::write(wal_dir.join("000001.seg"), bytes).expect("write torn wal segment");

        let report = DoctorReport::check(&dir);
        assert!(!report.is_healthy());
        assert!(!report.recovery_ready);
        assert_eq!(report.wal.segment_count, 1);
        assert_eq!(report.wal.valid_records, 1);
        assert_eq!(report.wal.corrupt_segments, 1);
        assert_eq!(report.wal.truncated_bytes, 4);
        assert!(report.format_text().contains("corrupt/torn tail"));
        assert_eq!(handle_doctor(&dir, true), ExitCode::ERROR);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn doctor_rejects_manifest_parent_dir_traversal() {
        use scrudb_storage::manifest::TableManifestEntry;

        let dir = unique_temp_path("unsafe-manifest-path");
        fs::create_dir_all(&dir).expect("create temp dir");

        let mut manifest = DatabaseManifest::new(8192);
        manifest
            .register_table(TableManifestEntry {
                name: "escape".to_string(),
                table_id: 1,
                data_file: "../escape.dat".to_string(),
                fsm_file: "tables/escape.fsm".to_string(),
                created_lsn: 1,
            })
            .expect("register table");
        fs::write(dir.join("manifest.scrudb"), manifest.encode()).expect("write manifest");

        let report = DoctorReport::check(&dir);
        assert!(!report.is_healthy());
        assert_eq!(report.manifest.status, ManifestStatus::Error);
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.contains("unsafe data_file path"))
        );

        let _ = fs::remove_dir_all(&dir);
    }
}

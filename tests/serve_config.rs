//! Integration tests for `scrudb serve` configuration loading and validation.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use scrudb_common::Config;

fn scrudb_bin() -> &'static str {
    env!("CARGO_BIN_EXE_scrudb")
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = env::temp_dir().join(format!("scrudb-serve-config-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn sample_config_example_parses_and_validates() {
    let sample = include_str!("../deploy/config/scrudb.conf.example");
    let cfg = Config::from_toml_str(sample).expect("sample config should parse");
    cfg.validate().expect("sample config should validate");
}

#[test]
fn serve_fails_fast_on_missing_explicit_config_file() {
    let dir = temp_dir("missing-flag");
    let missing = dir.join("does-not-exist.conf");

    let output = Command::new(scrudb_bin())
        .args(["serve", "--config", missing.to_str().unwrap()])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("does-not-exist.conf"),
        "expected missing config path in stderr, got: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn serve_fails_fast_on_unknown_config_key() {
    let dir = temp_dir("unknown-key");
    let cfg_path = dir.join("bad.conf");
    fs::write(&cfg_path, "nonexistent_option = true\n").unwrap();

    let output = Command::new(scrudb_bin())
        .args(["serve", "--config", cfg_path.to_str().unwrap()])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("nonexistent_option"),
        "expected unknown key name in stderr, got: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn serve_fails_fast_on_invalid_listen_addr() {
    let dir = temp_dir("invalid-addr");
    let cfg_path = dir.join("invalid-addr.conf");
    fs::write(&cfg_path, "listen_addr = \"not-a-socket-addr\"\n").unwrap();

    let output = Command::new(scrudb_bin())
        .args(["serve", "--config", cfg_path.to_str().unwrap()])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("listen_addr"),
        "expected listen_addr validation error in stderr, got: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn serve_fails_fast_on_missing_env_config_file() {
    let dir = temp_dir("missing-env");
    let missing = dir.join("env-missing.conf");

    let output = Command::new(scrudb_bin())
        .arg("serve")
        .env("SCRUDB_CONFIG", &missing)
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("env-missing.conf"),
        "expected SCRUDB_CONFIG path in stderr, got: {stderr}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn serve_fails_fast_on_invalid_env_override() {
    let output = Command::new(scrudb_bin())
        .arg("serve")
        .env_remove("SCRUDB_CONFIG")
        .env("SCRUDB_MAX_CONNECTIONS", "not-a-number")
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("SCRUDB_MAX_CONNECTIONS"),
        "expected env var name in stderr, got: {stderr}"
    );
}

#[test]
fn serve_help_documents_config_and_precedence() {
    let output = Command::new(scrudb_bin())
        .args(["serve", "--help"])
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--config"));
    assert!(stdout.contains("SCRUDB_CONFIG"));
    assert!(stdout.contains("Precedence:"));
}

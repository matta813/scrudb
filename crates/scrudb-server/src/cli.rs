//! Command-line argument parsing for `scrudb`.

use std::path::PathBuf;

/// Default data directory used by `scrudb doctor` when `--data-dir` is omitted.
pub const DEFAULT_DATA_DIR: &str = "./data";

/// Parsed CLI command and its options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Start the database server.
    Serve {
        /// Optional path to a server configuration file.
        config: Option<PathBuf>,
        /// Optional network address to bind and listen on.
        listen: Option<String>,
        /// Optional path to the database data directory.
        data_dir: Option<PathBuf>,
        /// Optional HTTP bind address for `/healthz`, `/readyz`, `/metrics`, and optional `/query`.
        metrics_listen: Option<String>,
        /// Explicitly enable the HTTP `POST /query` JSON API when the HTTP listener is active.
        enable_http_query: bool,
    },
    /// Start an interactive SQL REPL session.
    Repl {
        /// Optional path to the database data directory.
        data_dir: Option<PathBuf>,
    },
    /// Execute a single SQL statement or script.
    Exec {
        /// SQL statement text to execute.
        sql: String,
        /// Optional path to the database data directory.
        data_dir: Option<PathBuf>,
    },
    /// Print the `scrudb` version string.
    Version,
    /// Run environment and data-directory diagnostics.
    Doctor {
        /// Path to the database data directory to inspect.
        data_dir: PathBuf,
        /// Emit diagnostic output as JSON when `true`.
        json: bool,
    },
    /// Print CLI usage information.
    Help,
}

/// Returns the formatted CLI help text.
#[must_use]
pub fn help_text() -> &'static str {
    "\
scrudb - SQL database engine written in Rust

USAGE:
    scrudb [OPTIONS]
    scrudb <SUBCOMMAND> [OPTIONS]

SUBCOMMANDS:
    serve       Start the database server
    repl        Start an interactive SQL shell
    exec        Execute a SQL command non-interactively
    doctor      Inspect the data directory and runtime environment
    version     Print version information
    help        Print this help message

GLOBAL OPTIONS:
    -h, --help       Print help information
    -V, --version    Print version information

SERVE OPTIONS:
    --config <PATH>           Path to a configuration file (or set SCRUDB_CONFIG)
    --listen <ADDR>           Address to listen on (overrides SCRUDB_LISTEN_ADDR)
    --data-dir <PATH>         Path to the data directory (overrides SCRUDB_DATA_DIR)
    --metrics-listen <ADDR>   Bind HTTP /healthz, /readyz, /metrics listener
                              (overrides SCRUDB_METRICS_LISTEN_ADDR)
    --enable-http-query       Enable POST /query JSON endpoint on the HTTP listener
                              (overrides SCRUDB_HTTP_QUERY_ENABLED)

    Precedence: CLI flags > SCRUDB_* environment variables > config file > defaults.

REPL OPTIONS:
    --data-dir <PATH>    Path to the data directory

EXEC OPTIONS:
    -c, --command <SQL>  SQL statement to execute (required)
    --data-dir <PATH>    Path to the data directory

DOCTOR OPTIONS:
    --data-dir <PATH>    Path to inspect (default: ./data)
    --json               Output diagnostics as JSON
"
}

/// Parses CLI arguments (excluding the program name) into a [`Command`].
///
/// # Errors
///
/// Returns a descriptive error string when an unknown subcommand or flag is
/// supplied, a required option value is missing, or extra positional arguments
/// are encountered.
pub fn parse_args<I>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = String>,
{
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return Ok(Command::Help);
    };

    match first.as_str() {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "-V" | "--version" | "version" => {
            if let Some(extra) = iter.next() {
                if extra == "-h" || extra == "--help" {
                    return Ok(Command::Help);
                }
                return Err(format!("unexpected argument '{extra}' for version"));
            }
            Ok(Command::Version)
        }
        "serve" => parse_serve(iter),
        "repl" => parse_repl(iter),
        "exec" => parse_exec(iter),
        "doctor" => parse_doctor(iter),
        other => Err(format!("unknown subcommand or option '{other}'")),
    }
}

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((flag, value)) => (flag, Some(value)),
        None => (arg, None),
    }
}

fn take_value<I>(flag: &str, inline: Option<&str>, iter: &mut I) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    if let Some(value) = inline {
        if value.is_empty() {
            return Err(format!("missing value for {flag}"));
        }
        return Ok(value.to_string());
    }

    iter.next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("missing value for {flag}"))
}

fn parse_serve<I>(mut iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    let mut config = None;
    let mut listen = None;
    let mut data_dir = None;
    let mut metrics_listen = None;
    let mut enable_http_query = false;

    while let Some(arg) = iter.next() {
        let (flag, inline) = split_flag(&arg);
        match flag {
            "-h" | "--help" => return Ok(Command::Help),
            "--config" => {
                config = Some(PathBuf::from(take_value("--config", inline, &mut iter)?));
            }
            "--listen" => {
                listen = Some(take_value("--listen", inline, &mut iter)?);
            }
            "--data-dir" => {
                data_dir = Some(PathBuf::from(take_value("--data-dir", inline, &mut iter)?));
            }
            "--metrics-listen" => {
                metrics_listen = Some(take_value("--metrics-listen", inline, &mut iter)?);
            }
            "--enable-http-query" if inline.is_none() => {
                enable_http_query = true;
            }
            _ => return Err(format!("unknown argument '{arg}' for serve")),
        }
    }

    Ok(Command::Serve {
        config,
        listen,
        data_dir,
        metrics_listen,
        enable_http_query,
    })
}

fn parse_repl<I>(mut iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    let mut data_dir = None;

    while let Some(arg) = iter.next() {
        let (flag, inline) = split_flag(&arg);
        match flag {
            "-h" | "--help" => return Ok(Command::Help),
            "--data-dir" => {
                data_dir = Some(PathBuf::from(take_value("--data-dir", inline, &mut iter)?));
            }
            _ => return Err(format!("unknown argument '{arg}' for repl")),
        }
    }

    Ok(Command::Repl { data_dir })
}

fn parse_exec<I>(mut iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    let mut sql = None;
    let mut data_dir = None;

    while let Some(arg) = iter.next() {
        let (flag, inline) = split_flag(&arg);
        match flag {
            "-h" | "--help" => return Ok(Command::Help),
            "-c" | "--command" => {
                sql = Some(take_value(flag, inline, &mut iter)?);
            }
            "--data-dir" => {
                data_dir = Some(PathBuf::from(take_value("--data-dir", inline, &mut iter)?));
            }
            _ => return Err(format!("unknown argument '{arg}' for exec")),
        }
    }

    let Some(sql) = sql else {
        return Err("missing required option -c/--command for exec".to_string());
    };

    Ok(Command::Exec { sql, data_dir })
}

fn parse_doctor<I>(mut iter: I) -> Result<Command, String>
where
    I: Iterator<Item = String>,
{
    let mut data_dir = PathBuf::from(DEFAULT_DATA_DIR);
    let mut json = false;

    while let Some(arg) = iter.next() {
        let (flag, inline) = split_flag(&arg);
        match flag {
            "-h" | "--help" => return Ok(Command::Help),
            "--data-dir" => {
                data_dir = PathBuf::from(take_value("--data-dir", inline, &mut iter)?);
            }
            "--json" if inline.is_none() => {
                json = true;
            }
            _ => return Err(format!("unknown argument '{arg}' for doctor")),
        }
    }

    Ok(Command::Doctor { data_dir, json })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Command, String> {
        parse_args(args.iter().map(|s| (*s).to_string()))
    }

    #[test]
    fn empty_args_returns_help() {
        assert_eq!(parse(&[]), Ok(Command::Help));
    }

    #[test]
    fn help_flags_and_subcommand() {
        assert_eq!(parse(&["--help"]), Ok(Command::Help));
        assert_eq!(parse(&["-h"]), Ok(Command::Help));
        assert_eq!(parse(&["help"]), Ok(Command::Help));
        assert_eq!(parse(&["serve", "--help"]), Ok(Command::Help));
        assert_eq!(parse(&["repl", "-h"]), Ok(Command::Help));
        assert_eq!(parse(&["exec", "--help"]), Ok(Command::Help));
        assert_eq!(parse(&["doctor", "--help"]), Ok(Command::Help));
        assert_eq!(parse(&["version", "--help"]), Ok(Command::Help));
    }

    #[test]
    fn version_flags_and_subcommand() {
        assert_eq!(parse(&["--version"]), Ok(Command::Version));
        assert_eq!(parse(&["-V"]), Ok(Command::Version));
        assert_eq!(parse(&["version"]), Ok(Command::Version));
    }

    #[test]
    fn version_rejects_extra_args() {
        assert!(parse(&["--version", "extra"]).is_err());
    }

    #[test]
    fn serve_defaults_and_flags() {
        assert_eq!(
            parse(&["serve"]),
            Ok(Command::Serve {
                config: None,
                listen: None,
                data_dir: None,
                metrics_listen: None,
                enable_http_query: false,
            })
        );
        assert_eq!(
            parse(&[
                "serve",
                "--config",
                "/etc/scrudb.toml",
                "--listen",
                "127.0.0.1:5432",
                "--data-dir",
                "/var/lib/scrudb",
                "--metrics-listen",
                "127.0.0.1:9187",
                "--enable-http-query",
            ]),
            Ok(Command::Serve {
                config: Some(PathBuf::from("/etc/scrudb.toml")),
                listen: Some("127.0.0.1:5432".to_string()),
                data_dir: Some(PathBuf::from("/var/lib/scrudb")),
                metrics_listen: Some("127.0.0.1:9187".to_string()),
                enable_http_query: true,
            })
        );
        assert_eq!(
            parse(&[
                "serve",
                "--config=cfg.toml",
                "--listen=0.0.0.0:7000",
                "--data-dir=./db",
                "--metrics-listen=127.0.0.1:9188",
            ]),
            Ok(Command::Serve {
                config: Some(PathBuf::from("cfg.toml")),
                listen: Some("0.0.0.0:7000".to_string()),
                data_dir: Some(PathBuf::from("./db")),
                metrics_listen: Some("127.0.0.1:9188".to_string()),
                enable_http_query: false,
            })
        );
    }

    #[test]
    fn serve_invalid_args() {
        assert!(parse(&["serve", "--config"]).is_err());
        assert!(parse(&["serve", "--listen="]).is_err());
        assert!(parse(&["serve", "--data-dir"]).is_err());
        assert!(parse(&["serve", "--metrics-listen="]).is_err());
        assert!(parse(&["serve", "--enable-http-query=true"]).is_err());
        assert!(parse(&["serve", "--bogus"]).is_err());
    }

    #[test]
    fn repl_defaults_and_flags() {
        assert_eq!(parse(&["repl"]), Ok(Command::Repl { data_dir: None }));
        assert_eq!(
            parse(&["repl", "--data-dir", "/tmp/db"]),
            Ok(Command::Repl {
                data_dir: Some(PathBuf::from("/tmp/db")),
            })
        );
        assert!(parse(&["repl", "--data-dir"]).is_err());
        assert!(parse(&["repl", "unexpected"]).is_err());
    }

    #[test]
    fn exec_flags_and_errors() {
        assert_eq!(
            parse(&["exec", "-c", "SELECT 1;"]),
            Ok(Command::Exec {
                sql: "SELECT 1;".to_string(),
                data_dir: None,
            })
        );
        assert_eq!(
            parse(&["exec", "--command=SELECT 2;", "--data-dir", "/tmp/scrudb",]),
            Ok(Command::Exec {
                sql: "SELECT 2;".to_string(),
                data_dir: Some(PathBuf::from("/tmp/scrudb")),
            })
        );
        assert!(parse(&["exec"]).is_err());
        assert!(parse(&["exec", "-c"]).is_err());
        assert!(parse(&["exec", "--command="]).is_err());
        assert!(parse(&["exec", "--data-dir", "/tmp"]).is_err());
        assert!(parse(&["exec", "SELECT 1;"]).is_err());
    }

    #[test]
    fn doctor_defaults_and_flags() {
        assert_eq!(
            parse(&["doctor"]),
            Ok(Command::Doctor {
                data_dir: PathBuf::from(DEFAULT_DATA_DIR),
                json: false,
            })
        );
        assert_eq!(
            parse(&["doctor", "--data-dir", "/var/lib/scrudb", "--json"]),
            Ok(Command::Doctor {
                data_dir: PathBuf::from("/var/lib/scrudb"),
                json: true,
            })
        );
        assert!(parse(&["doctor", "--data-dir"]).is_err());
        assert!(parse(&["doctor", "--json=true"]).is_err());
        assert!(parse(&["doctor", "--unknown"]).is_err());
    }

    #[test]
    fn unknown_subcommand_is_rejected() {
        assert!(parse(&["status"]).is_err());
        assert!(parse(&["--nope"]).is_err());
    }

    #[test]
    fn help_text_mentions_all_subcommands() {
        let text = help_text();
        for name in ["serve", "repl", "exec", "doctor", "version", "help"] {
            assert!(text.contains(name), "help_text missing '{name}'");
        }
    }
}

//! CLI entrypoint for the `scrudb` binary.

use std::io::{self, BufRead, Write};
use std::path::Path;
use std::process::ExitCode as ProcessExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Instant;

use scrudb::http_server::HttpServer;
use scrudb::pgwire_server::PgServer;
use scrudb::{Database, QueryOutput};
use scrudb_common::{CliConfigOverrides, Config};
use scrudb_protocol::repl::{MetaCommand, format_table, parse_meta_command};
use scrudb_server::cli::{Command, help_text, parse_args};
use scrudb_server::runtime::{ExitCode, handle_doctor};

fn print_output(out: &QueryOutput) {
    if !out.columns.is_empty() {
        let cols: Vec<&str> = out.columns.iter().map(String::as_str).collect();
        print!("{}", format_table(&cols, &out.rows));
    }
    if let Some(msg) = &out.message {
        println!("{msg}");
    }
}

fn open_database(data_dir: Option<&Path>) -> Result<Database, scrudb::ApiError> {
    match data_dir {
        Some(dir) => Database::open(dir),
        None => Database::open_in_memory(),
    }
}

fn run_exec(sql: &str, data_dir: Option<&Path>) -> u8 {
    let db = match open_database(data_dir) {
        Ok(db) => db,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::ERROR;
        }
    };
    match db.execute(sql) {
        Ok(out) => {
            print_output(&out);
            ExitCode::OK
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::ERROR
        }
    }
}

fn run_repl(data_dir: Option<&Path>) -> u8 {
    let db = match open_database(data_dir) {
        Ok(db) => db,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::ERROR;
        }
    };

    println!(
        "scrudb {} (type \\? for help, \\q to quit)",
        scrudb::version()
    );
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut buffer = String::new();
    let mut timing = false;

    loop {
        let prompt = if buffer.is_empty() {
            "scrudb> "
        } else {
            "   ...> "
        };
        if write!(stdout, "{prompt}").is_err() || stdout.flush().is_err() {
            break;
        }

        let mut line = String::new();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) => {
                eprintln!("error reading input: {err}");
                return ExitCode::ERROR;
            }
        }

        let trimmed = line.trim();
        if buffer.is_empty() && trimmed.starts_with('\\') {
            match parse_meta_command(trimmed) {
                Some(Ok(MetaCommand::Quit)) => break,
                Some(Ok(MetaCommand::Help)) => {
                    println!(
                        "Meta commands: \\dt (tables), \\d <table> (describe), \\timing, \\q (quit), \\? (help)"
                    );
                }
                Some(Ok(MetaCommand::ToggleTiming)) => {
                    timing = !timing;
                    println!("Timing is {}.", if timing { "on" } else { "off" });
                }
                Some(Ok(MetaCommand::ListTables)) => match db.list_tables() {
                    Ok(tables) if tables.is_empty() => println!("Did not find any relations."),
                    Ok(tables) => {
                        let rows = tables.into_iter().map(|t| vec![t]).collect::<Vec<_>>();
                        print!("{}", format_table(&["Name"], &rows));
                    }
                    Err(e) => eprintln!("error: {e}"),
                },
                Some(Ok(MetaCommand::DescribeTable(name))) => match db.describe_table(&name) {
                    Ok(Some(cols)) => {
                        let rows = cols
                            .into_iter()
                            .map(|(n, t)| vec![n, t])
                            .collect::<Vec<_>>();
                        print!("{}", format_table(&["Column", "Type"], &rows));
                    }
                    Ok(None) => eprintln!("Did not find any relation named \"{name}\"."),
                    Err(e) => eprintln!("error: {e}"),
                },
                Some(Ok(other)) => println!("meta command not yet wired: {other:?}"),
                Some(Err(e)) => eprintln!("error: {e}"),
                None => {}
            }
            continue;
        }

        buffer.push_str(&line);
        if buffer.trim().ends_with(';') {
            let sql = buffer.trim().to_string();
            buffer.clear();
            let start = Instant::now();
            match db.execute(&sql) {
                Ok(out) => {
                    print_output(&out);
                    if timing {
                        println!("Time: {:.3} ms", start.elapsed().as_secs_f64() * 1000.0);
                    }
                }
                Err(err) => eprintln!("error: {err}"),
            }
        }
    }

    ExitCode::OK
}

fn run_serve(
    config_path: Option<&Path>,
    listen: Option<&str>,
    data_dir: Option<&Path>,
    metrics_listen: Option<&str>,
    enable_http_query: bool,
) -> u8 {
    let resolved = match Config::resolve_for_serve(CliConfigOverrides {
        config_path,
        listen_addr: listen,
        data_dir,
        metrics_listen_addr: metrics_listen,
        http_query_enabled: if enable_http_query { Some(true) } else { None },
    }) {
        Ok(resolved) => resolved,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::ERROR;
        }
    };
    let config = resolved.config;

    let ready = Arc::new(AtomicBool::new(false));
    let shutdown = Arc::new(AtomicBool::new(false));

    let db = match open_database(Some(&config.data_dir)) {
        Ok(db) => db,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::ERROR;
        }
    };
    let server = match PgServer::bind(&config.listen_addr, db.clone(), config.max_connections) {
        Ok(server) => server,
        Err(err) => {
            eprintln!("error: failed to bind {}: {err}", config.listen_addr);
            return ExitCode::ERROR;
        }
    };
    let http_handle = if let Some(ref http_addr) = config.metrics_listen_addr {
        let http_server = match HttpServer::bind(
            http_addr,
            db,
            server.connection_manager(),
            server.metrics(),
            Arc::clone(&ready),
            config.http_query_enabled,
        ) {
            Ok(http) => http,
            Err(err) => {
                eprintln!("error: failed to bind HTTP listener {http_addr}: {err}");
                return ExitCode::ERROR;
            }
        };
        let bound_http = http_server
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|_| http_addr.clone());
        println!(
            "scrudb HTTP observability listening on {bound_http} (query_api={})",
            config.http_query_enabled
        );
        let http_shutdown = Arc::clone(&shutdown);
        Some(thread::spawn(move || {
            let _ = http_server.serve_until(http_shutdown);
        }))
    } else {
        None
    };

    if let Some(path) = &resolved.config_path {
        println!("loaded config from {}", path.display());
    }
    match server.local_addr() {
        Ok(bound) => println!(
            "scrudb {} listening on {bound} (pgwire v3, data_dir={})",
            scrudb::version(),
            config.data_dir.display()
        ),
        Err(_) => println!(
            "scrudb {} listening on {} (pgwire v3, data_dir={})",
            scrudb::version(),
            config.listen_addr,
            config.data_dir.display()
        ),
    }
    ready.store(true, Ordering::Release);
    let result = server.serve_until(Arc::clone(&shutdown));
    ready.store(false, Ordering::Release);
    shutdown.store(true, Ordering::Release);
    if let Some(handle) = http_handle {
        let _ = handle.join();
    }
    if let Err(err) = result {
        eprintln!("error: server exited with error: {err}");
        return ExitCode::ERROR;
    }
    ExitCode::OK
}

fn main() -> ProcessExitCode {
    let command = match parse_args(std::env::args().skip(1)) {
        Ok(cmd) => cmd,
        Err(err) => {
            eprintln!("error: {err}");
            eprintln!("Run 'scrudb --help' for usage information.");
            return ProcessExitCode::from(ExitCode::USAGE);
        }
    };

    let code = match command {
        Command::Serve {
            config,
            listen,
            data_dir,
            metrics_listen,
            enable_http_query,
        } => run_serve(
            config.as_deref(),
            listen.as_deref(),
            data_dir.as_deref(),
            metrics_listen.as_deref(),
            enable_http_query,
        ),
        Command::Repl { data_dir } => run_repl(data_dir.as_deref()),
        Command::Exec { sql, data_dir } => run_exec(&sql, data_dir.as_deref()),
        Command::Version => {
            println!("scrudb {}", scrudb::version());
            ExitCode::OK
        }
        Command::Doctor { data_dir, json } => handle_doctor(&data_dir, json),
        Command::Help => {
            print!("{}", help_text());
            ExitCode::OK
        }
    };

    ProcessExitCode::from(code)
}

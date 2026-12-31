//! CLI entrypoint for the `scrudb` binary.

use std::process::ExitCode as ProcessExitCode;

use scrudb_server::cli::{Command, help_text, parse_args};
use scrudb_server::runtime::{ExitCode, handle_doctor, handle_exec, handle_repl, handle_serve};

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
        } => handle_serve(config.as_deref(), listen.as_deref(), data_dir.as_deref()),
        Command::Repl { data_dir } => handle_repl(data_dir.as_deref()),
        Command::Exec { sql, data_dir } => handle_exec(&sql, data_dir.as_deref()),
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

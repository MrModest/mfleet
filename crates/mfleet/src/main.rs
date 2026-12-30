mod approval;
mod cmd;
mod gateway;
mod operations;

use std::{
    env,
    io::{self, Write},
    process::ExitCode,
};

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about = "Manage agent tooling")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Work with configured connectors.
    Connector {
        #[command(subcommand)]
        command: cmd::connector::Command,
    },
    /// Run mfleet as a service for other hosts.
    Service {
        #[command(subcommand)]
        command: cmd::service::Command,
    },
}

fn main() -> ExitCode {
    let command = match Cli::try_parse() {
        Ok(cli) => cli.command,
        Err(error) => return print_parse_error(error),
    };
    let access_token = match &command {
        Command::Connector { command } => command.access_token(),
        Command::Service { .. } => None,
    }
    .filter(|token| !token.is_empty())
    .map(str::to_owned);
    let result = match command {
        Command::Connector { command } => cmd::connector::run(command),
        Command::Service { command } => cmd::service::run(command),
    };
    match result {
        Ok(code) => code,
        Err((cmd::Failure::Operation, error))
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err((code, error)) => {
            let mut message = format!("{error:#}");
            if let Some(token) = access_token {
                message = message.replace(&token, "[redacted]");
            }
            eprintln!("error: {message}");
            ExitCode::from(code as u8)
        }
    }
}

fn print_parse_error(error: clap::Error) -> ExitCode {
    let mut message = error.to_string();
    // Clap can quote an unexpected argument before a Command exists.
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let arg = arg.to_string_lossy();
        let token = if arg == "--access-token" {
            args.next()
                .map(|value| value.to_string_lossy().into_owned())
        } else {
            arg.strip_prefix("--access-token=").map(str::to_owned)
        };
        if let Some(token) = token.filter(|token| !token.is_empty()) {
            message = message.replace(&token, "[redacted]");
        }
    }
    if error.use_stderr() {
        let _ = io::stderr().write_all(message.as_bytes());
    } else {
        let _ = io::stdout().write_all(message.as_bytes());
    }
    ExitCode::from(error.exit_code() as u8)
}

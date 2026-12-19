mod cmd;

use std::{io, process::ExitCode};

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
}

fn main() -> ExitCode {
    let Command::Connector { command } = Cli::parse().command;
    match cmd::connector::run(command) {
        Ok(code) => code,
        Err((cmd::Failure::Operation, error))
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err((code, error)) => {
            eprintln!("error: {error:#}");
            ExitCode::from(code as u8)
        }
    }
}

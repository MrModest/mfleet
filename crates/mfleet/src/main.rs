mod cmd {
    pub mod connector;
}

use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about = "Manage mfleet connectors")]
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
        Err((code, error)) => {
            eprintln!("error: {error:#}");
            ExitCode::from(code as u8)
        }
    }
}

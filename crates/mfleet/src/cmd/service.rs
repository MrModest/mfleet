use std::{
    io::{self, Write},
    net::SocketAddr,
    process::ExitCode,
};

use clap::Subcommand;
use ipnet::IpNet;

use super::{CliResult, Failure, ResultExt};
use crate::gateway::{clients, server};

#[derive(Subcommand)]
pub enum Command {
    /// Run connectors for other hosts over HTTP.
    Gateway {
        #[command(subcommand)]
        command: GatewayCommand,
    },
}

#[derive(Subcommand)]
pub enum GatewayCommand {
    /// Serve this host's connectors to the clients in clients.yml.
    ///
    /// The gateway speaks plain HTTP. Put a reverse proxy that terminates TLS in front of it.
    Start {
        /// Address and port to listen on.
        #[arg(long, value_name = "ADDR:PORT", default_value = "127.0.0.1:8437")]
        listen: SocketAddr,
        /// Address or CIDR range of a proxy whose X-Forwarded-For header counts. Repeatable.
        #[arg(long = "trusted-proxy", value_name = "IP-OR-CIDR", value_parser = clients::parse_network)]
        trusted_proxies: Vec<IpNet>,
    },
    /// Manage client tokens.
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
}

#[derive(Subcommand)]
pub enum TokenCommand {
    /// Print a new token and its clients.yml entry, without saving either.
    Generate {
        /// The client's name, as it appears in the gateway's log.
        name: String,
    },
}

pub fn run(command: Command) -> CliResult<ExitCode> {
    let Command::Gateway { command } = command;
    match command {
        GatewayCommand::Start {
            listen,
            trusted_proxies,
        } => server::serve(listen, trusted_proxies),
        GatewayCommand::Token {
            command: TokenCommand::Generate { name },
        } => {
            clients::check_name(&name).code(Failure::Usage)?;
            let token = clients::generate_token().code(Failure::Operation)?;
            print_token(&name, &token).code(Failure::Operation)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn print_token(name: &str, token: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    writeln!(stdout, "Token, for the secrets file on the client host:\n")?;
    writeln!(stdout, "{token}\n")?;
    writeln!(stdout, "Entry for clients.yml on the gateway host:\n")?;
    // A JSON string is a valid YAML string, whatever the name contains.
    writeln!(stdout, "  - name: {}", serde_json::to_string(name)?)?;
    writeln!(stdout, "    token_hash: {}", clients::token_hash(token))?;
    writeln!(
        stdout,
        "    allowed_ips: [192.0.2.1] # replace with the client's address"
    )?;
    stdout.flush()
}

#![forbid(unsafe_code)]

mod commands;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "unbox", version, about = "Headless sandbox control")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    Start(commands::start::StartArgs),
    Restart(commands::restart::RestartArgs),
    Stop,
    Status,
    Exec(commands::exec::ExecArgs),
    Windows,
    Shot(commands::shot::ShotArgs),
    Grant(commands::grant::GrantArgs),
    #[command(name = "internal-grant", hide = true)]
    InternalGrant(commands::internal_grant::InternalGrantArgs),
    #[command(hide = true)]
    Script(commands::script::ScriptArgs),
    Doctor,
    Mcp,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Start(args) => commands::start::run(args),
        Command::Restart(args) => commands::restart::run(args),
        Command::Stop => commands::stop::run(),
        Command::Status => commands::status::run(),
        Command::Exec(args) => commands::exec::run(args),
        Command::Windows => commands::windows::run(),
        Command::Shot(args) => commands::shot::run(args),
        Command::Grant(args) => commands::grant::run(args),
        Command::InternalGrant(args) => commands::internal_grant::run(args),
        Command::Script(args) => commands::script::run(args),
        Command::Doctor => commands::doctor::run(),
        Command::Mcp => {
            unbox_mcp::run_stdio()?;
            Ok(())
        }
    }
}

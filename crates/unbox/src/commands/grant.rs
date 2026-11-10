use std::path::PathBuf;

use clap::{Args, Subcommand};

#[derive(Debug, Args)]
pub struct GrantArgs {
    #[command(subcommand)]
    pub command: GrantCommand,
}

#[derive(Debug, Subcommand)]
pub enum GrantCommand {
    Add {
        path: PathBuf,
        #[arg(long)]
        mode: String,
    },
    List,
    Revoke {
        path: PathBuf,
    },
}

pub fn run(_args: GrantArgs) -> anyhow::Result<()> {
    anyhow::bail!("not implemented: grant")
}

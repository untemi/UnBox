use std::path::PathBuf;

use anyhow::Context;
use clap::{Args, Subcommand};
use unbox_core::GrantMode;
use unbox_platform::grants::{DetachJob, GrantJob};

#[derive(Debug, Args)]
pub struct InternalGrantArgs {
    #[command(subcommand)]
    pub action: InternalGrantAction,
}

#[derive(Debug, Subcommand)]
pub enum InternalGrantAction {
    Add {
        #[arg(long)]
        sandbox_pid: u32,
        #[arg(long)]
        sandbox_start: u64,
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        target: PathBuf,
        #[arg(long)]
        scratch: PathBuf,
        #[arg(long)]
        mode: String,
    },
    Remove {
        #[arg(long)]
        sandbox_pid: u32,
        #[arg(long)]
        sandbox_start: u64,
        #[arg(long)]
        target: PathBuf,
    },
}

pub fn run(args: InternalGrantArgs) -> anyhow::Result<()> {
    match args.action {
        InternalGrantAction::Add {
            sandbox_pid,
            sandbox_start,
            source,
            target,
            scratch,
            mode,
        } => {
            let mode: GrantMode = mode.parse().context("invalid grant mode")?;
            unbox_platform::grants::apply_job(&GrantJob {
                sandbox_pid,
                sandbox_start,
                source,
                target,
                scratch,
                mode,
            })?;
        }
        InternalGrantAction::Remove {
            sandbox_pid,
            sandbox_start,
            target,
        } => {
            unbox_platform::grants::detach_job(&DetachJob {
                sandbox_pid,
                sandbox_start,
                target,
            })?;
        }
    }
    Ok(())
}

use std::path::PathBuf;

use anyhow::Context;
use clap::{Args, Subcommand};
use unbox_core::{Grant, GrantMode};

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
        #[arg(long)]
        no_guards: bool,
        #[arg(long)]
        tmpfs_size_mb: Option<u64>,
        #[arg(long, default_value = "300")]
        timeout_seconds: u64,
    },
    List,
    Revoke {
        path: PathBuf,
    },
}

fn print_scope(path: &std::path::Path, mode: GrantMode) {
    let scope = match mode {
        GrantMode::Read => "The agent can read this path and everything under it.",
        GrantMode::Tmpfs => {
            "The agent can write here, but host files are not changed and changes disappear at stop."
        }
        GrantMode::Write => {
            "The agent can modify or delete the real files here. This persists after stop."
        }
    };
    eprintln!("grant {} ({})", path.display(), mode.as_str());
    eprintln!("{scope}");
}

fn print_state(base: &std::path::Path, state: &unbox_core::SessionState) -> anyhow::Result<()> {
    let requests = unbox_platform::requests::list(base)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "grants": state.grants,
            "requests": requests,
        }))?
    );
    Ok(())
}

pub fn run(args: GrantArgs) -> anyhow::Result<()> {
    match args.command {
        GrantCommand::List => {
            let state = super::state()?;
            let grants = state.map(|state| state.grants).unwrap_or_default();
            let requests = unbox_platform::requests::list(&super::base())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "grants": grants,
                    "requests": requests,
                }))?
            );
            Ok(())
        }
        GrantCommand::Add {
            path,
            mode,
            no_guards,
            tmpfs_size_mb,
            timeout_seconds,
        } => {
            let mode: GrantMode = mode.parse().context("invalid grant mode")?;
            let path = super::expand_path(&path)?;
            let path = std::fs::canonicalize(&path)
                .with_context(|| format!("grant path does not exist: {}", path.display()))?;
            print_scope(&path, mode);
            let base = super::base();
            let grant = Grant::new(path, mode)?
                .with_guards(!no_guards)
                .with_tmpfs_size_mb(tmpfs_size_mb);
            if no_guards && mode == GrantMode::Write {
                eprintln!(
                    "warning: write guards are disabled for this grant; hooks and editor tasks can be changed"
                );
            }
            let state = unbox_platform::grants::add_with_timeout(&base, grant, timeout_seconds)?;
            print_state(&base, &state)
        }
        GrantCommand::Revoke { path } => {
            let path = super::expand_path(&path)?;
            let base = super::base();
            let state = unbox_platform::grants::revoke(&base, &path)?;
            print_state(&base, &state)
        }
    }
}

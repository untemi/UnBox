use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use clap::{Args, Subcommand};
use unbox_core::GrantMode;
use unbox_platform::approval;
use unbox_platform::grants::{
    self, DetachJob, EXIT_BUSY, EXIT_DENIED, EXIT_TIMED_OUT, EXIT_UNAVAILABLE, GrantJob,
};
use unbox_platform::requests::{self, AccessRequest};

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
        #[arg(long)]
        no_guards: bool,
        #[arg(long)]
        tmpfs_size_mb: Option<u64>,
        #[arg(long, default_value = "300")]
        timeout_seconds: u64,
        #[arg(long)]
        base: PathBuf,
        #[arg(long, default_value = "manual grant")]
        reason: String,
        #[arg(long, default_value = "manual")]
        request_id: String,
        #[arg(long)]
        deny_reason: PathBuf,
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
            no_guards,
            tmpfs_size_mb,
            timeout_seconds,
            base,
            reason,
            request_id,
            deny_reason,
        } => {
            let mode: GrantMode = mode.parse().context("invalid grant mode")?;
            let job = GrantJob {
                base: base.clone(),
                sandbox_pid,
                sandbox_start,
                source,
                target,
                scratch,
                mode,
                guards: !no_guards,
                tmpfs_size_mb,
                timeout_seconds,
                reason: reason.clone(),
                request_id: request_id.clone(),
            };
            grants::validate_job(&job)?;

            let _approval = match requests::try_approval_lock(&base)? {
                Some(lock) => lock,
                None => std::process::exit(EXIT_BUSY),
            };
            let request = AccessRequest {
                id: request_id,
                time: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|duration| duration.as_secs())
                    .unwrap_or(0),
                path: job.target.clone(),
                mode,
                tmpfs_size_mb,
                reason,
                timeout_seconds,
                status: "pending".into(),
                deny_reason: None,
            };
            match approval::ask_with_timeout(&request, timeout_seconds) {
                approval::Decision::Approved => grants::apply_job(&job)?,
                approval::Decision::Denied { reason } => {
                    if let Some(reason) = reason {
                        let _ = std::fs::write(&deny_reason, reason);
                    }
                    std::process::exit(EXIT_DENIED);
                }
                approval::Decision::TimedOut => std::process::exit(EXIT_TIMED_OUT),
                approval::Decision::Unavailable(error) => {
                    eprintln!("{error}");
                    std::process::exit(EXIT_UNAVAILABLE);
                }
            }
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

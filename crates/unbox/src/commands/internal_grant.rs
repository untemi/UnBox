use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use clap::{Args, Subcommand};
use unbox_core::GrantMode;
use unbox_platform::approval;
use unbox_platform::grants::{
    self, BatchGrantFailure, BatchGrantFile, BatchGrantResult, DetachJob, EXIT_APPLY_FAILED,
    EXIT_BUSY, EXIT_DENIED, EXIT_INTERNAL, EXIT_TIMED_OUT, EXIT_UNAVAILABLE, GrantJob,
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
    BatchAdd {
        #[arg(long)]
        batch: PathBuf,
        #[arg(long)]
        result: PathBuf,
        #[arg(long)]
        deny_reason: PathBuf,
    },
    /// Apply one job from a batch in a fresh process.
    ///
    /// Applying a job joins the sandbox mount namespace, which has its own
    /// `/tmp`. Doing more than one job, or writing the batch result afterwards,
    /// from the same process would resolve host paths inside that namespace and
    /// fail. One child per job keeps the parent on the host so it can report.
    ApplyOne {
        #[arg(long)]
        batch: PathBuf,
        #[arg(long)]
        index: usize,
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
                status_reason: None,
                session_id: None,
            };
            match approval::ask_with_timeout(&request, timeout_seconds) {
                approval::Decision::Approved | approval::Decision::ApprovedSelected(_) => {
                    grants::apply_job(&job)?
                }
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
        InternalGrantAction::BatchAdd {
            batch,
            result,
            deny_reason,
        } => {
            let file = read_batch(&batch)?;
            let base = file
                .jobs
                .first()
                .map(|job| job.base.clone())
                .ok_or_else(|| anyhow::anyhow!("batch file has no jobs"))?;
            let _approval = match requests::try_approval_lock(&base)? {
                Some(lock) => lock,
                None => std::process::exit(EXIT_BUSY),
            };
            let selected =
                match approval::ask_batch_with_timeout(&file.requests, file.timeout_seconds) {
                    approval::Decision::Approved => None,
                    approval::Decision::ApprovedSelected(ids) => {
                        Some(ids.into_iter().collect::<HashSet<String>>())
                    }
                    approval::Decision::Denied { reason } => {
                        if let Some(reason) = reason {
                            let _ = fs::write(&deny_reason, reason);
                        }
                        std::process::exit(EXIT_DENIED);
                    }
                    approval::Decision::TimedOut => std::process::exit(EXIT_TIMED_OUT),
                    approval::Decision::Unavailable(error) => {
                        eprintln!("{error}");
                        std::process::exit(EXIT_UNAVAILABLE);
                    }
                };
            let exe = std::env::current_exe()
                .context("could not locate the unbox binary for the batch helper")?;
            let mut outcome = BatchGrantResult::default();
            for (index, job) in file.jobs.iter().enumerate() {
                if let Some(selected) = &selected
                    && !selected.contains(&job.request_id)
                {
                    outcome.skipped.push(job.target.clone());
                    continue;
                }
                let output = Command::new(&exe)
                    .arg("internal-grant")
                    .arg("apply-one")
                    .arg("--batch")
                    .arg(&batch)
                    .arg("--index")
                    .arg(index.to_string())
                    .stdin(Stdio::null())
                    .output();
                match output {
                    Ok(output) if output.status.success() => {
                        outcome.applied.push(job.target.clone());
                    }
                    Ok(output) => outcome.failed.push(BatchGrantFailure {
                        path: job.target.clone(),
                        error: helper_failure(&output),
                    }),
                    Err(error) => outcome.failed.push(BatchGrantFailure {
                        path: job.target.clone(),
                        error: format!("could not start the apply helper: {error}"),
                    }),
                }
            }
            if let Err(error) = write_json(&result, &outcome) {
                eprintln!(
                    "unbox internal-grant: could not write batch result {}: {error}",
                    result.display()
                );
                std::process::exit(EXIT_INTERNAL);
            }
            if !outcome.failed.is_empty() {
                std::process::exit(EXIT_APPLY_FAILED);
            }
        }
        InternalGrantAction::ApplyOne { batch, index } => {
            let file = read_batch(&batch)?;
            let job = file
                .jobs
                .get(index)
                .ok_or_else(|| anyhow::anyhow!("batch index {index} is out of range"))?;
            if let Err(error) = grants::apply_job(job) {
                eprintln!("{error}");
                std::process::exit(EXIT_APPLY_FAILED);
            }
        }
    }
    Ok(())
}

fn read_batch(path: &Path) -> anyhow::Result<BatchGrantFile> {
    let bytes =
        fs::read(path).with_context(|| format!("could not read batch file {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("invalid batch file {}", path.display()))
}

fn helper_failure(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    if detail.is_empty() {
        format!("apply helper exited with {}", output.status)
    } else {
        detail.to_string()
    }
}

fn write_json(path: &Path, value: &BatchGrantResult) -> anyhow::Result<()> {
    let bytes = serde_json::to_vec_pretty(value)?;
    fs::write(path, bytes)?;
    fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

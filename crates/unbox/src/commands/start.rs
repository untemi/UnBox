use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::Args;
use unbox_core::{Grant, GrantMode, Resolution};
use unbox_platform::session::{self, StartOptions};

#[derive(Debug, Args)]
pub struct StartArgs {
    #[arg(long, default_value = "1920x1080")]
    pub res: String,
    #[arg(
        long,
        conflicts_with = "no_gpu",
        help = "Expose a usable /dev/dri (default)"
    )]
    pub gpu: bool,
    #[arg(long, conflicts_with = "gpu", help = "Force the CPU renderer")]
    pub no_gpu: bool,
    #[arg(long)]
    pub net: bool,
    #[arg(long)]
    pub allow_32bit: bool,
    #[arg(long = "pass-env")]
    pub pass_env: Vec<String>,
    #[arg(long = "grant", value_name = "PATH:MODE")]
    pub grant: Vec<String>,
    #[arg(long)]
    pub strict_home: bool,
    #[arg(long)]
    pub hide_system_paths: bool,
    #[arg(long)]
    pub no_write_guards: bool,
    #[arg(long)]
    pub config: Option<PathBuf>,
}

pub fn run(args: StartArgs) -> anyhow::Result<()> {
    if args.config.is_some() {
        bail!("not implemented: config files");
    }
    let resolution: Resolution = args.res.parse().context("invalid resolution")?;
    let mut grants = Vec::with_capacity(args.grant.len());
    for spec in &args.grant {
        grants.push(parse_grant(spec)?.with_guards(!args.no_write_guards));
    }
    let base = super::base();
    let state = session::start(&StartOptions {
        base,
        resolution,
        grants,
        gpu: args.gpu || !args.no_gpu,
        net: args.net,
        allow_32bit: args.allow_32bit,
        pass_env: args.pass_env,
        strict_home: args.strict_home,
        hide_system_paths: args.hide_system_paths,
    })?;
    println!("{}", serde_json::to_string_pretty(&state)?);
    Ok(())
}

fn parse_grant(spec: &str) -> anyhow::Result<Grant> {
    let (path, mode) = spec
        .rsplit_once(':')
        .with_context(|| format!("grant must be PATH:MODE: {spec}"))?;
    let mode: GrantMode = mode
        .parse()
        .with_context(|| format!("invalid grant mode: {mode}"))?;
    let path = expand_home(path)?;
    let path = std::fs::canonicalize(&path)
        .with_context(|| format!("grant path does not exist: {}", path.display()))?;
    Ok(Grant::new(path, mode)?)
}

fn expand_home(path: &str) -> anyhow::Result<PathBuf> {
    if path == "~" {
        return std::env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME is not set");
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return Ok(std::env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME is not set")?
            .join(rest));
    }
    Ok(PathBuf::from(path))
}

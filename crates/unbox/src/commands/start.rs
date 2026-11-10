use std::path::PathBuf;

use clap::Args;

#[derive(Debug, Args)]
pub struct StartArgs {
    #[arg(long, default_value = "1920x1080")]
    pub res: String,
    #[arg(long)]
    pub gpu: bool,
    #[arg(long)]
    pub net: bool,
    #[arg(long = "pass-env")]
    pub pass_env: Vec<String>,
    #[arg(long = "grant", value_name = "PATH:MODE")]
    pub grant: Vec<String>,
    #[arg(long)]
    pub strict_home: bool,
    #[arg(long)]
    pub hide_system_paths: bool,
    #[arg(long)]
    pub config: Option<PathBuf>,
}

pub fn run(_args: StartArgs) -> anyhow::Result<()> {
    anyhow::bail!("not implemented: start")
}

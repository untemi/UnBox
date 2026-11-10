use std::path::PathBuf;

use clap::Args;

#[derive(Debug, Args)]
pub struct ShotArgs {
    pub path: Option<PathBuf>,
    #[arg(long, default_value = "jpeg")]
    pub format: String,
    #[arg(long, default_value_t = 1.0)]
    pub scale: f32,
}

pub fn run(_args: ShotArgs) -> anyhow::Result<()> {
    anyhow::bail!("not implemented: shot")
}

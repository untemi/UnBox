use std::path::PathBuf;

use clap::Args;

#[derive(Debug, Args)]
pub struct InternalAxbridgeArgs {
    pub socket: PathBuf,
}

pub fn run(args: InternalAxbridgeArgs) -> anyhow::Result<()> {
    unbox_platform::ax::run_bridge(&args.socket).map_err(|error| anyhow::anyhow!(error))
}

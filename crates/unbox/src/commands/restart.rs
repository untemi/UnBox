use anyhow::Context;
use clap::Args;
use unbox_core::Resolution;
use unbox_platform::session::{self, RestartOptions};

#[derive(Debug, Args)]
pub struct RestartArgs {
    #[arg(long)]
    pub res: Option<String>,
    #[arg(long, conflicts_with = "no_gpu", help = "Enable GPU passthrough")]
    pub gpu: bool,
    #[arg(long, help = "Disable GPU passthrough")]
    pub no_gpu: bool,
    #[arg(long, conflicts_with = "no_net")]
    pub net: bool,
    #[arg(long)]
    pub no_net: bool,
    #[arg(long, conflicts_with = "no_allow_32bit")]
    pub allow_32bit: bool,
    #[arg(long)]
    pub no_allow_32bit: bool,
    #[arg(long, conflicts_with = "no_strict_home")]
    pub strict_home: bool,
    #[arg(long)]
    pub no_strict_home: bool,
    #[arg(long, conflicts_with = "no_hide_system_paths")]
    pub hide_system_paths: bool,
    #[arg(long)]
    pub no_hide_system_paths: bool,
}

fn flag(on: bool, off: bool) -> Option<bool> {
    if on {
        Some(true)
    } else if off {
        Some(false)
    } else {
        None
    }
}

pub fn run(args: RestartArgs) -> anyhow::Result<()> {
    let resolution = match args.res {
        Some(value) => Some(value.parse::<Resolution>().context("invalid resolution")?),
        None => None,
    };
    let base = super::base();
    let state = session::restart(
        &base,
        &RestartOptions {
            resolution,
            gpu: flag(args.gpu, args.no_gpu),
            net: flag(args.net, args.no_net),
            allow_32bit: flag(args.allow_32bit, args.no_allow_32bit),
            strict_home: flag(args.strict_home, args.no_strict_home),
            hide_system_paths: flag(args.hide_system_paths, args.no_hide_system_paths),
        },
    )?;
    println!("{}", serde_json::to_string_pretty(&state)?);
    Ok(())
}

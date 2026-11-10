use anyhow::bail;
use clap::Args;

#[derive(Debug, Args)]
pub struct ExecArgs {
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    pub command: Vec<String>,
}

pub fn run(args: ExecArgs) -> anyhow::Result<()> {
    let Some(state) = super::live_state()? else {
        bail!("no_session: run unbox start");
    };
    let socket = state
        .sway_sock
        .ok_or_else(|| anyhow::anyhow!("state has no Sway socket"))?;
    let command = args.command.join(" ");
    unbox_platform::sway::SwayClient::connect(socket)?.exec_shell(&command)?;
    Ok(())
}

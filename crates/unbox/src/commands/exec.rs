use clap::Args;

#[derive(Debug, Args)]
pub struct ExecArgs {
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
    pub command: Vec<String>,
}

pub fn run(_args: ExecArgs) -> anyhow::Result<()> {
    anyhow::bail!("not implemented: exec")
}

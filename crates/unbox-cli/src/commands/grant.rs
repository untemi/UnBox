use clap::Args;

#[derive(Debug, Args)]
pub struct GrantArgs {
    pub request_id: String,
}

pub fn run(_args: GrantArgs) -> anyhow::Result<()> {
    anyhow::bail!("not implemented: grant")
}

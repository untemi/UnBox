use anyhow::{Context, bail};

pub fn run() -> anyhow::Result<()> {
    let Some(state) = super::live_state()? else {
        bail!("no_session: run unbox start");
    };
    let socket = state
        .sway_sock
        .clone()
        .context("state has no Sway socket")?;
    let client = unbox_platform::sway::SwayClient::connect(socket)?;
    let windows = client.windows()?;
    println!("{}", serde_json::to_string_pretty(&windows)?);
    Ok(())
}

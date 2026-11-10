use std::path::PathBuf;

use anyhow::bail;
use clap::Args;
use unbox_platform::capture;

#[derive(Debug, Args)]
pub struct ShotArgs {
    pub path: Option<PathBuf>,
    #[arg(long, default_value = "jpeg")]
    pub format: String,
    #[arg(long, default_value_t = 1.0)]
    pub scale: f32,
}

pub fn run(args: ShotArgs) -> anyhow::Result<()> {
    let Some(state) = super::live_state()? else {
        bail!("no_session: run unbox start");
    };
    let path = args
        .path
        .unwrap_or_else(|| capture::shot_path(&state, &args.format));
    capture::screenshot(&state, &path, &args.format, args.scale, 80, None)?;
    println!("{}", serde_json::json!({"ok": true, "path": path}));
    Ok(())
}

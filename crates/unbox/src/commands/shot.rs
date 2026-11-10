use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use clap::Args;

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
    if args.format != "png" && args.format != "jpeg" {
        bail!("format must be png or jpeg");
    }
    let path = match args.path {
        Some(path) => path,
        None => state.paths.shots.join(format!(
            "shot-{}.{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_millis())
                .unwrap_or(0),
            args.format
        )),
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let wayland = state.wayland.context("state has no Wayland display")?;
    let status = Command::new("grim")
        .env("XDG_RUNTIME_DIR", &state.run)
        .env("WAYLAND_DISPLAY", wayland)
        .arg("-t")
        .arg(&args.format)
        .arg("-s")
        .arg(args.scale.to_string())
        .arg(&path)
        .status()
        .context("could not run grim")?;
    if !status.success() {
        bail!("screenshot_failed: grim exited with {status}");
    }
    println!("{}", serde_json::json!({"ok": true, "path": path}));
    Ok(())
}

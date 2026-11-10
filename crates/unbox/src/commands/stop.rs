pub fn run() -> anyhow::Result<()> {
    let stopped = unbox_platform::session::stop(&super::base())?;
    println!("{}", serde_json::json!({"ok": true, "stopped": stopped}));
    Ok(())
}

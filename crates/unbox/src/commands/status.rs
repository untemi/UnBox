use serde_json::json;

pub fn run() -> anyhow::Result<()> {
    let state = super::state()?;
    match state {
        Some(state) => {
            let alive = unbox_platform::session::is_alive(&state);
            let mut value = serde_json::to_value(&state)?;
            value["running"] = json!(alive);
            if !alive {
                value["stale"] = json!(true);
            }
            println!("{}", serde_json::to_string_pretty(&value)?);
        }
        None => println!(
            "{}",
            serde_json::to_string_pretty(&json!({"running": false, "stale": false}))?
        ),
    }
    Ok(())
}

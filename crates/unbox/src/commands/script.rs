use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::Args;
use serde_json::Value;
use unbox_platform::input::WaylandPointer;
use unbox_platform::session;

#[derive(Debug, Args)]
pub struct ScriptArgs {
    pub path: PathBuf,
}

pub fn run(args: ScriptArgs) -> anyhow::Result<()> {
    let text = std::fs::read_to_string(&args.path)
        .with_context(|| format!("could not read {}", args.path.display()))?;
    let script: Value = serde_json::from_str(&text).context("script is not valid JSON")?;
    let actions = script
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("script must be a JSON array"))?;
    let state = session::load(&super::base())?
        .filter(session::is_alive)
        .ok_or_else(|| anyhow::anyhow!("no_session: run unbox start"))?;
    let display = state
        .wayland
        .clone()
        .ok_or_else(|| anyhow::anyhow!("state has no Wayland display"))?;
    let mut pointer = WaylandPointer::connect(
        &state.run,
        &display,
        state.resolution.width,
        state.resolution.height,
    )?;
    for action in actions {
        let object = action
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("action must be an object"))?;
        let (name, value) = object
            .iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("action object is empty"))?;
        match name.as_str() {
            "move" | "click" => {
                let values = value
                    .as_array()
                    .ok_or_else(|| anyhow::anyhow!("{name} must be an array"))?;
                if values.len() < 2 || values.len() > 3 {
                    bail!("{name} needs x, y, and an optional button");
                }
                let x = coordinate(&values[0])?;
                let y = coordinate(&values[1])?;
                pointer.move_to(x, y)?;
                if name == "click" {
                    let button = if values.len() == 3 {
                        button(&values[2])?
                    } else {
                        1
                    };
                    pointer.click(button, 12)?;
                }
            }
            "down" | "up" => {
                let button = button(value)?;
                if name == "down" {
                    pointer.press(button)?;
                } else {
                    pointer.release(button)?;
                }
            }
            "stroke" => {
                let object = value
                    .as_object()
                    .ok_or_else(|| anyhow::anyhow!("stroke must be an object"))?;
                let points = object
                    .get("points")
                    .and_then(Value::as_array)
                    .ok_or_else(|| anyhow::anyhow!("stroke needs a points array"))?;
                let mut parsed = Vec::with_capacity(points.len());
                for point in points {
                    let values = point
                        .as_array()
                        .ok_or_else(|| anyhow::anyhow!("stroke point must be [x, y]"))?;
                    if values.len() != 2 {
                        bail!("stroke point must be [x, y]");
                    }
                    parsed.push((coordinate(&values[0])?, coordinate(&values[1])?));
                }
                let rate = object.get("rate").map(rate).transpose()?.unwrap_or(4);
                pointer.stroke(&parsed, rate)?;
            }
            other => bail!("unknown script action: {other}"),
        }
    }
    println!(
        "{}",
        serde_json::json!({"ok": true, "actions": actions.len()})
    );
    Ok(())
}

fn coordinate(value: &Value) -> anyhow::Result<i32> {
    let number = value
        .as_f64()
        .ok_or_else(|| anyhow::anyhow!("coordinate must be an integer"))?;
    if !number.is_finite() {
        bail!("coordinate must be finite");
    }
    Ok(number as i32)
}

fn button(value: &Value) -> anyhow::Result<u8> {
    let number = value
        .as_f64()
        .ok_or_else(|| anyhow::anyhow!("button must be an integer"))?;
    if !number.is_finite() || !(1.0..=9.0).contains(&number) {
        bail!("button must be 1..9");
    }
    Ok(number as u8)
}

fn rate(value: &Value) -> anyhow::Result<u64> {
    let number = value
        .as_u64()
        .ok_or_else(|| anyhow::anyhow!("stroke rate must be an integer"))?;
    if number > 1000 {
        bail!("stroke rate must be 0..1000");
    }
    Ok(number)
}

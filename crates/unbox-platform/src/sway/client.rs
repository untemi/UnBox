use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use super::{Error, Result, Window, WindowId};

const MAGIC: &[u8; 6] = b"i3-ipc";

pub struct SwayClient {
    socket: PathBuf,
}

impl SwayClient {
    pub fn connect(path: impl Into<PathBuf>) -> Result<Self> {
        Ok(Self {
            socket: path.into(),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    pub fn windows(&self) -> Result<Vec<Window>> {
        let (_, body) = self.request(4, b"")?;
        let tree: Value = serde_json::from_slice(&body)?;
        Ok(windows_from_tree(&tree))
    }

    pub fn focused(&self) -> Result<Option<Window>> {
        Ok(self.windows()?.into_iter().find(|window| window.focused))
    }

    pub fn run(&self, command: &str) -> Result<()> {
        self.request(0, command.as_bytes())?;
        Ok(())
    }

    pub fn exec(&self, command: &str) -> Result<()> {
        self.run(&format!("exec {command}"))
    }

    /// Run a shell command without letting Sway's command parser split on
    /// semicolons or other shell syntax.
    pub fn exec_shell(&self, command: &str) -> Result<()> {
        self.exec(&format!("sh -c {}", shell_quote(command)))
    }

    pub fn output_resolution(&self, width: u32, height: u32) -> Result<()> {
        self.run(&format!("output * resolution {width}x{height}"))
    }

    fn request(&self, message_type: u32, payload: &[u8]) -> Result<(u32, Vec<u8>)> {
        let mut stream = UnixStream::connect(&self.socket)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        stream.write_all(MAGIC)?;
        stream.write_all(&(payload.len() as u32).to_le_bytes())?;
        stream.write_all(&message_type.to_le_bytes())?;
        stream.write_all(payload)?;

        let mut header = [0u8; 14];
        stream.read_exact(&mut header)?;
        if &header[0..6] != MAGIC {
            return Err(Error::Ipc("bad Sway IPC magic".into()));
        }
        let length = u32::from_le_bytes(header[6..10].try_into().unwrap()) as usize;
        let response_type = u32::from_le_bytes(header[10..14].try_into().unwrap());
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body)?;
        Ok((response_type, body))
    }
}

pub fn shell_quote(argument: &str) -> String {
    if !argument.is_empty()
        && argument
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_./:=@+".contains(&byte))
    {
        return argument.to_string();
    }
    let mut out = String::from("'");
    for character in argument.chars() {
        if character == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(character);
        }
    }
    out.push('\'');
    out
}

fn windows_from_tree(tree: &Value) -> Vec<Window> {
    let mut out = Vec::new();
    collect(tree, None, &mut out);
    out
}

fn collect(node: &Value, workspace: Option<&str>, out: &mut Vec<Window>) {
    let node_type = node.get("type").and_then(Value::as_str).unwrap_or("");
    let workspace = if node_type == "workspace" {
        node.get("name").and_then(Value::as_str)
    } else {
        workspace
    };

    let has_window = node.get("name").is_some()
        || node.get("app_id").is_some()
        || node.get("pid").and_then(Value::as_u64).unwrap_or(0) > 0;
    if matches!(node_type, "con" | "floating_con") && has_window {
        let rect = node.get("rect").cloned().unwrap_or(Value::Null);
        let window_rect = node.get("window_rect").cloned().unwrap_or(Value::Null);
        let properties = node
            .get("window_properties")
            .cloned()
            .unwrap_or(Value::Null);
        out.push(Window {
            id: WindowId(node.get("id").and_then(Value::as_u64).unwrap_or(0)),
            title: node
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            name: node
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            app_id: node
                .get("app_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            x11_id: node
                .get("window")
                .and_then(Value::as_u64)
                .filter(|id| *id > 0),
            class: properties
                .get("class")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            instance: properties
                .get("instance")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            pid: node.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32,
            focused: node
                .get("focused")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            floating: node_type == "floating_con",
            fullscreen: node
                .get("fullscreen_mode")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                != 0,
            rect: super::Rect {
                x: rect.get("x").and_then(Value::as_i64).unwrap_or(0) as i32,
                y: rect.get("y").and_then(Value::as_i64).unwrap_or(0) as i32,
                width: rect.get("width").and_then(Value::as_u64).unwrap_or(0) as u32,
                height: rect.get("height").and_then(Value::as_u64).unwrap_or(0) as u32,
            },
            window_rect: super::Rect {
                x: window_rect.get("x").and_then(Value::as_i64).unwrap_or(0) as i32,
                y: window_rect.get("y").and_then(Value::as_i64).unwrap_or(0) as i32,
                width: window_rect
                    .get("width")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32,
                height: window_rect
                    .get("height")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32,
            },
            workspace: workspace.unwrap_or("").to_string(),
        });
    }

    for key in ["nodes", "floating_nodes"] {
        if let Some(children) = node.get(key).and_then(Value::as_array) {
            for child in children {
                collect(child, workspace, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::windows_from_tree;
    use serde_json::json;

    #[test]
    fn parses_windows_and_floating_nodes() {
        let tree = json!({
            "type": "root",
            "nodes": [{
                "type": "workspace",
                "name": "1",
                "nodes": [{
                    "type": "con",
                    "id": 5,
                    "name": "Terminal",
                    "app_id": "foot",
                    "pid": 10,
                    "focused": true,
                    "fullscreen_mode": 0,
                    "rect": {"x": 1, "y": 2, "width": 100, "height": 50}
                }],
                "floating_nodes": [{
                    "type": "floating_con",
                    "id": 6,
                    "name": "Dialog",
                    "app_id": "zenity",
                    "pid": 11,
                    "focused": false,
                    "fullscreen_mode": 0,
                    "rect": {"x": 3, "y": 4, "width": 20, "height": 10}
                }]
            }]
        });

        let windows = windows_from_tree(&tree);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].app_id, "foot");
        assert_eq!(windows[0].workspace, "1");
        assert!(windows[0].focused);
        assert!(windows[1].floating);
        assert_eq!(windows[1].id.0, 6);
    }
}

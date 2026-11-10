use std::io::{self, BufRead, Write};
use std::path::PathBuf;

use serde_json::{Value, json};
use unbox_core::{Grant, GrantMode};
use unbox_platform::{audit, notify, requests, session};

use crate::protocol::{Request, Response};
use crate::tools::{ToolRegistry, control, lifecycle};

const SERVER_INSTRUCTIONS: &str = "\
UnBox sandbox control. The agent can inspect the sandbox and ask the user for \
home access. request_access never grants access: the user must run \
`unbox grant add PATH --mode MODE` on the host. Do not claim a request was \
approved until the grants tool shows the grant.";

pub struct Server {
    tools: ToolRegistry,
    base: PathBuf,
}

impl Server {
    pub fn new() -> Self {
        Self::with_base(unbox_platform::base())
    }

    pub fn with_base(base: PathBuf) -> Self {
        let mut tools = ToolRegistry::new();
        lifecycle::register(&mut tools);
        control::register(&mut tools);
        Self { tools, base }
    }

    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
    }

    pub fn run_stdio(&mut self) -> io::Result<()> {
        let stdin = io::stdin();
        let stdout = io::stdout();
        let mut out = stdout.lock();

        for line in stdin.lock().lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }

            let request: Request = match serde_json::from_str(&line) {
                Ok(request) => request,
                Err(error) => {
                    let response = Response::err(None, -32700, format!("parse error: {error}"));
                    self.write_response(&mut out, &response)?;
                    continue;
                }
            };

            if let Some(response) = self.handle(request) {
                self.write_response(&mut out, &response)?;
            }
        }

        Ok(())
    }

    fn handle(&mut self, request: Request) -> Option<Response> {
        let id = request.id;
        match request.method.as_str() {
            "initialize" => Some(Response::ok(
                id,
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}},
                    "serverInfo": {
                        "name": "unbox-mcp",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": SERVER_INSTRUCTIONS
                }),
            )),
            "notifications/initialized" => None,
            "ping" => Some(Response::ok(id, json!({}))),
            "tools/list" => Some(Response::ok(id, json!({"tools": self.tools.list()}))),
            "tools/call" => {
                let params = request.params.unwrap_or(Value::Null);
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if name.is_empty() || self.tools.get(name).is_none() {
                    return Some(Response::err(id, -32602, format!("unknown tool: {name}")));
                }
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                Some(match self.call_tool(name, &arguments) {
                    Ok(value) => Response::ok(id, tool_result(value, false)),
                    Err(error) => Response::ok(id, tool_result(json!(error), true)),
                })
            }
            other => Some(Response::err(
                id,
                -32601,
                format!("method not found: {other}"),
            )),
        }
    }

    fn call_tool(&self, name: &str, arguments: &Value) -> Result<Value, String> {
        match name {
            "sandbox_status" => self.status(),
            "grants" => self.grants(),
            "request_access" => self.request_access(arguments),
            other => Err(format!("unknown tool: {other}")),
        }
    }

    fn status(&self) -> Result<Value, String> {
        let state = session::load(&self.base).map_err(|error| error.to_string())?;
        Ok(match state {
            None => json!({"running": false, "stale": false}),
            Some(state) => {
                let alive = session::is_alive(&state);
                json!({
                    "running": alive,
                    "stale": !alive,
                    "sessionId": state.session_id,
                    "pid": state.pid,
                    "sandboxPid": state.sandbox_pid,
                    "resolution": state.resolution,
                    "gpu": state.gpu,
                    "net": state.net,
                    "grants": state.grants,
                })
            }
        })
    }

    fn grants(&self) -> Result<Value, String> {
        let state = session::load(&self.base).map_err(|error| error.to_string())?;
        let grants = state.map(|state| state.grants).unwrap_or_default();
        let pending = requests::list(&self.base).map_err(|error| error.to_string())?;
        Ok(json!({
            "grants": grants,
            "requests": pending,
            "note": "Only the user can approve a request with unbox grant add.",
        }))
    }

    fn request_access(&self, arguments: &Value) -> Result<Value, String> {
        let path = arguments
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| "path is required".to_string())?;
        let mode = arguments
            .get("mode")
            .and_then(Value::as_str)
            .ok_or_else(|| "mode is required".to_string())?
            .parse::<GrantMode>()
            .map_err(|error| error.to_string())?;
        let reason = arguments
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("no reason given");

        let path = PathBuf::from(path);
        if !path.is_absolute() {
            return Err("path must be absolute".into());
        }
        let grant = Grant::new(path, mode).map_err(|error| error.to_string())?;
        let home = std::env::var_os("HOME").map(PathBuf::from);
        match home {
            Some(home) if !grant.path.starts_with(&home) || grant.path == home => {
                return Err(format!(
                    "path must be inside the user's home directory: {}",
                    grant.path.display()
                ));
            }
            None => return Err("HOME is not set".into()),
            _ => {}
        }

        let request = requests::add(&self.base, &grant.path, mode, reason)
            .map_err(|error| error.to_string())?;
        let notified = match notify::access_request(&request) {
            Ok(()) => true,
            Err(error) => {
                eprintln!("warning: {error}");
                false
            }
        };
        audit::record(
            &self.base,
            "request",
            &grant.path,
            Some(mode),
            "agent",
            Some(reason),
        )
        .map_err(|error| error.to_string())?;
        Ok(json!({
            "status": request.status,
            "request": request,
            "notified": notified,
            "note": "This is a request, not a grant. The user must run unbox grant add on the host.",
        }))
    }

    fn write_response(&self, out: &mut impl Write, response: &Response) -> io::Result<()> {
        let encoded = serde_json::to_string(response).map_err(io::Error::other)?;
        writeln!(out, "{encoded}")?;
        out.flush()
    }
}

fn tool_result(value: Value, is_error: bool) -> Value {
    let text = match value {
        Value::String(text) => text,
        other => serde_json::to_string_pretty(&other).unwrap_or_else(|_| "{}".into()),
    };
    json!({
        "content": [{"type": "text", "text": text}],
        "isError": is_error,
    })
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::Server;
    use crate::protocol::Request;
    use serde_json::json;

    fn temp_base() -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "unbox-mcp-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn call(server: &mut Server, name: &str, arguments: serde_json::Value) -> serde_json::Value {
        let request = Request {
            _jsonrpc: "2.0".into(),
            id: Some(json!(1)),
            method: "tools/call".into(),
            params: Some(json!({"name": name, "arguments": arguments})),
        };
        let response = server.handle(request).expect("response");
        response.result.expect("result")
    }

    #[test]
    fn registry_contains_status() {
        let server = Server::new();
        assert!(server.tools().get("sandbox_status").is_some());
    }

    #[test]
    fn registry_contains_grants() {
        let server = Server::new();
        assert!(server.tools().get("grants").is_some());
    }

    #[test]
    fn registry_contains_request_access() {
        let server = Server::new();
        assert!(server.tools().get("request_access").is_some());
    }

    #[test]
    fn status_reports_no_session() {
        let base = temp_base();
        let mut server = Server::with_base(base.clone());
        let result = call(&mut server, "sandbox_status", json!({}));
        assert_eq!(result["isError"], json!(false));
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("\"running\": false"));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn request_access_does_not_create_a_grant() {
        let base = temp_base();
        let home = std::env::var("HOME").unwrap();
        let path = format!("{home}/unbox-mcp-request-test");
        let mut server = Server::with_base(base.clone());
        let result = call(
            &mut server,
            "request_access",
            json!({"path": path, "mode": "read", "reason": "read a file"}),
        );
        assert_eq!(result["isError"], json!(false));
        let grants = call(&mut server, "grants", json!({}));
        let text = grants["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("\"grants\": []"));
        assert!(text.contains("\"status\": \"pending\""));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn request_access_rejects_paths_outside_home() {
        let base = temp_base();
        let mut server = Server::with_base(base.clone());
        let result = call(
            &mut server,
            "request_access",
            json!({"path": "/etc", "mode": "read"}),
        );
        assert_eq!(result["isError"], json!(true));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn request_access_rejects_parent_traversal() {
        let base = temp_base();
        let home = std::env::var("HOME").unwrap();
        let path = format!("{home}/../etc");
        let mut server = Server::with_base(base.clone());
        let result = call(
            &mut server,
            "request_access",
            json!({"path": path, "mode": "read"}),
        );
        assert_eq!(result["isError"], json!(true));
        std::fs::remove_dir_all(base).unwrap();
    }
}

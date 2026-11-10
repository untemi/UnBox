use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use unbox_core::{Error, Grant, GrantMode};
use unbox_platform::{approval, audit, grants as live_grants, notify, requests, session};

use crate::protocol::{Request, Response};
use crate::tools::{ToolRegistry, control, lifecycle};

const SERVER_INSTRUCTIONS: &str = "\
ONLY THE USER CAN APPROVE. The agent must never approve access. \
UnBox sandbox control. The agent can inspect the sandbox and ask the user for \
home access. request_access only opens a modal Approve/Deny dialog for the user. \
Never run commands, synthesize input, use namespace tools, or touch the dialog \
to approve. Do not claim access was granted until the tool returns decision \
approved and applied true. Only the user can approve. The agent must never \
approve. If the user has a host shell, the dialog is not a same-UID security \
boundary.";

pub struct Server {
    tools: ToolRegistry,
    base: PathBuf,
    interactive: bool,
}

impl Server {
    pub fn new() -> Self {
        Self::with_interactive(unbox_platform::base(), true)
    }

    pub fn with_base(base: PathBuf) -> Self {
        Self::with_interactive(base, true)
    }

    fn with_interactive(base: PathBuf, interactive: bool) -> Self {
        let mut tools = ToolRegistry::new();
        lifecycle::register(&mut tools);
        control::register(&mut tools);
        Self {
            tools,
            base,
            interactive,
        }
    }

    #[cfg(test)]
    fn test_server(base: PathBuf) -> Self {
        Self::with_interactive(base, false)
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
                    "allow32Bit": state.allow_32bit,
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
            "note": "The agent cannot approve a request. The user must click Approve in the desktop dialog.",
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
        Grant::new(path.clone(), mode).map_err(|error| error.to_string())?;
        let canonical = std::fs::canonicalize(&path)
            .map_err(|error| format!("path does not exist: {}: {error}", path.display()))?;
        let grant = Grant::new(canonical, mode).map_err(|error| error.to_string())?;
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

        let mut request = requests::add(&self.base, &grant.path, mode, reason)
            .map_err(|error| error.to_string())?;
        audit::record(
            &self.base,
            "request",
            &grant.path,
            Some(mode),
            "agent",
            Some(reason),
        )
        .map_err(|error| error.to_string())?;

        if !self.interactive {
            return Ok(json!({
                "status": request.status,
                "decision": "pending",
                "applied": false,
                "request": request,
                "note": "Headless mode: no approval dialog was opened.",
            }));
        }

        let running = session::load(&self.base)
            .map_err(|error| error.to_string())?
            .is_some_and(|state| session::is_alive(&state));
        if !running {
            if let Ok(Some(_lock)) = requests::try_approval_lock(&self.base) {
                approval::no_session();
            }
            return Ok(json!({
                "status": "pending",
                "decision": "no_session",
                "applied": false,
                "request": request,
                "note": "No sandbox session is running. Start one with unbox start and request again.",
            }));
        }

        let decision_grant =
            Grant::new(grant.path.clone(), mode).map_err(|error| error.to_string())?;
        match live_grants::add_requested(&self.base, decision_grant, reason, &request.id) {
            Ok(state) => {
                let applied = state
                    .grants
                    .iter()
                    .find(|item| item.path == grant.path && item.mode == mode)
                    .cloned();
                request.status = "approved".into();
                Ok(json!({
                    "status": "approved",
                    "decision": "approved",
                    "applied": true,
                    "request": request,
                    "grant": applied,
                    "note": "The user clicked Approve in the desktop dialog.",
                }))
            }
            Err(Error::ApprovalDenied { reason }) => {
                requests::deny(&self.base, &grant.path, Some(mode), reason.as_deref())
                    .map_err(|error| error.to_string())?;
                request.status = "denied".into();
                request.deny_reason = reason.clone();
                report_audit(&self.base, "deny", &grant.path, mode, reason.as_deref());
                let note = match &reason {
                    Some(reason) => format!("The user denied the request: {reason}"),
                    None => "The user denied the request without a reason.".into(),
                };
                Ok(json!({
                    "status": "denied",
                    "decision": "denied",
                    "applied": false,
                    "denyReason": reason,
                    "request": request,
                    "note": note,
                }))
            }
            Err(Error::ApprovalTimedOut) => {
                requests::set_status(&self.base, &grant.path, Some(mode), "expired")
                    .map_err(|error| error.to_string())?;
                request.status = "expired".into();
                report_audit(&self.base, "expire", &grant.path, mode, None);
                Ok(json!({
                    "status": "expired",
                    "decision": "timed_out",
                    "applied": false,
                    "request": request,
                    "note": "The approval dialog timed out.",
                }))
            }
            Err(Error::ApprovalBusy) => Ok(json!({
                "status": "busy",
                "decision": "busy",
                "applied": false,
                "request": request,
                "note": "Another approval dialog is already open.",
            })),
            Err(Error::ApprovalUnavailable(error)) => {
                let notified = match notify::access_request(&request) {
                    Ok(()) => true,
                    Err(notify_error) => {
                        eprintln!("warning: {notify_error}");
                        false
                    }
                };
                Ok(json!({
                    "status": "pending",
                    "decision": "unavailable",
                    "applied": false,
                    "request": request,
                    "notified": notified,
                    "note": format!(
                        "Could not open the approval dialog: {error}. The request is pending."
                    ),
                }))
            }
            Err(error) => {
                let _ = requests::set_status(&self.base, &grant.path, Some(mode), "error");
                Err(format!(
                    "the user approved the request, but the grant failed: {error}"
                ))
            }
        }
    }

    fn write_response(&self, out: &mut impl Write, response: &Response) -> io::Result<()> {
        let encoded = serde_json::to_string(response).map_err(io::Error::other)?;
        writeln!(out, "{encoded}")?;
        out.flush()
    }
}

fn report_audit(base: &Path, action: &str, path: &Path, mode: GrantMode, detail: Option<&str>) {
    if let Err(error) = audit::record(base, action, path, Some(mode), "user", detail) {
        eprintln!("warning: could not write the audit log: {error}");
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
        let mut server = Server::test_server(base.clone());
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
        let path = std::path::PathBuf::from(home).join(format!(
            ".unbox-mcp-request-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&path).unwrap();
        let path = path.display().to_string();
        let mut server = Server::test_server(base.clone());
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
        std::fs::remove_dir_all(path.as_str()).unwrap();
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn request_access_rejects_paths_outside_home() {
        let base = temp_base();
        let mut server = Server::test_server(base.clone());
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
        let mut server = Server::test_server(base.clone());
        let result = call(
            &mut server,
            "request_access",
            json!({"path": path, "mode": "read"}),
        );
        assert_eq!(result["isError"], json!(true));
        std::fs::remove_dir_all(base).unwrap();
    }
}

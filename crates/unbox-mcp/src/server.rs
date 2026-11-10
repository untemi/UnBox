use std::io::{self, BufRead, Write};

use serde_json::{Value, json};

use crate::protocol::{Request, Response};
use crate::tools::{ToolRegistry, control, lifecycle};

const SERVER_INSTRUCTIONS: &str =
    "UnBox sandbox control. This is a skeleton build. Tools are not implemented yet.";

pub struct Server {
    tools: ToolRegistry,
}

impl Server {
    pub fn new() -> Self {
        let mut tools = ToolRegistry::new();
        lifecycle::register(&mut tools);
        control::register(&mut tools);
        Self { tools }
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
                let name = request
                    .params
                    .as_ref()
                    .and_then(|params| params.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                Some(Response::err(
                    id,
                    -32601,
                    format!("not implemented: tools/call {name}"),
                ))
            }
            other => Some(Response::err(
                id,
                -32601,
                format!("method not found: {other}"),
            )),
        }
    }

    fn write_response(&self, out: &mut impl Write, response: &Response) -> io::Result<()> {
        let encoded = serde_json::to_string(response).map_err(io::Error::other)?;
        writeln!(out, "{encoded}")?;
        out.flush()
    }
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::Server;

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
}

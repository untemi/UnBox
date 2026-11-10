//! JSON-line client for the sandbox AT-SPI bridge.
//!
//! The bridge runs inside the sandbox and speaks one JSON object per line on
//! a Unix socket. Every response is bounded before it is parsed, and the peer
//! must belong to this user and to the recorded sandbox pid namespace.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use rustix::process::getuid;
use serde_json::{Value, json};

use super::{Error, Result};

const MAX_BYTES: usize = 4 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(20);

pub struct AxClient {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl AxClient {
    pub fn connect(path: &Path, sandbox_pid: u32) -> Result<Self> {
        let stream = UnixStream::connect(path).map_err(|error| {
            Error::Unavailable(format!("cannot connect to {}: {error}", path.display()))
        })?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;

        let credentials = rustix::net::sockopt::socket_peercred(&stream)
            .map_err(|error| Error::Unavailable(format!("cannot verify bridge peer: {error}")))?;
        if credentials.uid != getuid() {
            return Err(Error::Unavailable("bridge peer is not this user".into()));
        }
        let peer = credentials.pid.as_raw_nonzero().get() as u32;
        let peer_ns = fs::read_link(format!("/proc/{peer}/ns/pid")).map_err(|error| {
            Error::Unavailable(format!("cannot inspect bridge peer namespace: {error}"))
        })?;
        let sandbox_ns = fs::read_link(format!("/proc/{sandbox_pid}/ns/pid")).map_err(|error| {
            Error::Unavailable(format!("cannot inspect sandbox namespace: {error}"))
        })?;
        if peer_ns != sandbox_ns {
            return Err(Error::Unavailable(
                "bridge peer is outside the sandbox".into(),
            ));
        }
        let reader = BufReader::new(stream.try_clone()?);
        Ok(Self { stream, reader })
    }

    pub fn call(&mut self, request: &Value) -> Result<Value> {
        let payload = serde_json::to_vec(request)
            .map_err(|error| Error::Protocol(format!("could not encode request: {error}")))?;
        if payload.len() > MAX_BYTES {
            return Err(Error::Protocol("request is too large".into()));
        }
        self.stream.write_all(&payload)?;
        self.stream.write_all(b"\n")?;
        self.stream.flush()?;

        let mut line = Vec::new();
        let read = (&mut self.reader)
            .take((MAX_BYTES + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Err(Error::Unavailable("bridge closed the connection".into()));
        }
        if line.len() > MAX_BYTES {
            return Err(Error::Protocol("response is too large".into()));
        }
        let response: Value = serde_json::from_slice(&line)
            .map_err(|error| Error::Protocol(format!("invalid response: {error}")))?;
        if !response.is_object() {
            return Err(Error::Protocol("response is not an object".into()));
        }
        Ok(response)
    }

    pub fn ping(&mut self) -> Result<()> {
        let response = self.call(&json!({"cmd": "ping"}))?;
        if response.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(())
        } else {
            Err(Error::Unavailable("bridge ping failed".into()))
        }
    }

    pub fn snapshot(&mut self, request: Value) -> Result<Value> {
        self.call(&request)
    }

    pub fn action(&mut self, reference: &str, action: &str, text: Option<&str>) -> Result<Value> {
        self.call(&json!({
            "cmd": "action",
            "ref": reference,
            "action": action,
            "text": text.unwrap_or(""),
        }))
    }

    pub fn ref_window(&mut self, reference: &str) -> Result<Value> {
        self.call(&json!({"cmd": "ref_window", "ref": reference}))
    }

    pub fn bounds(&mut self, reference: &str) -> Result<Value> {
        self.call(&json!({"cmd": "bounds", "ref": reference}))
    }

    pub fn wait(&mut self, request: Value) -> Result<Value> {
        self.call(&request)
    }

    pub fn windows(&mut self) -> Result<Value> {
        self.call(&json!({"cmd": "windows"}))
    }
}

pub fn expected_uid() -> u32 {
    getuid().as_raw()
}

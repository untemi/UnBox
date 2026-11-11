use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    id: u64,
}

impl Mcp {
    fn start(base: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_unbox"))
            .arg("mcp")
            .env("AGENT_SANDBOX_BASE", base)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut mcp = Self {
            child,
            stdin,
            stdout,
            id: 0,
        };
        mcp.rpc("initialize", json!({}));
        mcp
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        writeln!(
            self.stdin,
            "{}",
            json!({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params})
        )
        .unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("response");
        serde_json::from_str(&line).expect("json")
    }

    fn text(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.rpc("tools/call", json!({"name": name, "arguments": arguments}));
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .expect("text");
        serde_json::from_str(text).unwrap_or_else(|_| json!(text))
    }

    fn close(mut self) {
        drop(self.stdin);
        let _ = self.child.wait();
    }
}

fn base() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("unbox-input-{}-{nanos:x}", std::process::id()))
}

fn available(name: &str, args: &[&str]) -> bool {
    Command::new(name)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn wait_for(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[test]
fn long_text_and_four_large_pastes_reach_a_terminal() {
    if !available("bwrap", &["--version"])
        || !available("sway", &["--version"])
        || !available("foot", &["--version"])
        || !available("wl-copy", &["-v"])
    {
        eprintln!("skipping: bwrap, sway, foot, or wl-copy is unavailable");
        return;
    }
    let base = base();
    let start = Command::new(env!("CARGO_BIN_EXE_unbox"))
        .args(["start", "--res", "900x700"])
        .env("AGENT_SANDBOX_BASE", &base)
        .output()
        .expect("start");
    assert!(
        start.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );

    let mut mcp = Mcp::start(&base);
    let launch = mcp.text(
        "app",
        json!({
            "action": "launch",
            "command": "foot -T InputTest sh -c 'stty raw -echo; head -c 110000 > /tmp/out/paste.txt; echo done > /tmp/out/paste_done'",
            "wait_ms": 5000,
            "title": "InputTest",
        }),
    );
    assert_eq!(launch["ok"], true, "launch: {launch}");

    let a = "A".repeat(30_000);
    let b = "B".repeat(60_000);
    let c = "C".repeat(10_000);
    let d = "D".repeat(10_000);
    for text in [&a, &b, &c, &d] {
        let result = mcp.text(
            "type",
            json!({
                "text": text,
                "method": "auto",
                "paste_combo": "ctrl+shift+v",
                "settle_ms": 500
            }),
        );
        assert_eq!(result["method"], "clipboard", "type: {result}");
        assert_eq!(
            result["chars"].as_u64().unwrap() as usize,
            text.chars().count()
        );
    }
    let state: Value =
        serde_json::from_slice(&fs::read(base.join("session.json")).expect("session state"))
            .unwrap();
    let out = Path::new(state["paths"]["out"].as_str().unwrap()).to_path_buf();
    assert!(
        wait_for(&out.join("paste_done"), Duration::from_secs(15)),
        "terminal did not finish"
    );
    let received = fs::read_to_string(out.join("paste.txt")).expect("paste file");
    let expected = format!("{a}{b}{c}{d}");
    assert_eq!(received.len(), expected.len(), "lost or duplicated bytes");
    assert!(received == expected, "pasted text changed");

    mcp.close();
    let _ = Command::new(env!("CARGO_BIN_EXE_unbox"))
        .arg("stop")
        .env("AGENT_SANDBOX_BASE", &base)
        .output();
    let _ = fs::remove_dir_all(base);
}

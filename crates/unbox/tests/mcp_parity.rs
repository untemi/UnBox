use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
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
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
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
        let request = json!({
            "jsonrpc": "2.0",
            "id": self.id,
            "method": method,
            "params": params,
        });
        writeln!(self.stdin, "{request}").unwrap();
        self.stdin.flush().unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("response");
        serde_json::from_str(&line).expect("json response")
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.rpc("tools/call", json!({"name": name, "arguments": arguments}))
    }

    fn text(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.call(name, arguments);
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .expect("text content");
        serde_json::from_str(text).unwrap_or_else(|_| json!(text))
    }

    fn is_error(&mut self, name: &str, arguments: Value) -> bool {
        self.call(name, arguments)["result"]["isError"]
            .as_bool()
            .unwrap_or(false)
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
    std::env::temp_dir().join(format!("unbox-mcp-{}-{nanos:x}", std::process::id()))
}

fn run(args: &[&str], base: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_unbox"))
        .args(args)
        .env("AGENT_SANDBOX_BASE", base)
        .output()
        .expect("run unbox")
}

fn available(name: &str, args: &[&str]) -> bool {
    Command::new(name)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn stop(base: &Path) {
    let _ = run(&["stop"], base);
    let _ = fs::remove_dir_all(base);
}

fn wait_until(timeout: Duration, mut check: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[test]
fn mcp_parity_lifecycle_ax_input_files_and_negative_arguments() {
    if !available("bwrap", &["--version"])
        || !available("sway", &["--version"])
        || !available("zenity", &["--version"])
        || !available("python3", &["--version"])
    {
        eprintln!("skipping: bwrap, sway, zenity, or python3 is unavailable");
        return;
    }
    let base = base();
    let grant_source = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap()
        .join(format!(".unbox-mcp-grant-{}", std::process::id()));
    let _ = fs::remove_dir_all(&grant_source);
    fs::create_dir_all(&grant_source).unwrap();
    fs::write(grant_source.join("f.txt"), "mcp-grant\n").unwrap();
    let started = run(
        &[
            "start",
            "--res",
            "800x600",
            "--grant",
            &format!("{}:read", grant_source.display()),
        ],
        &base,
    );
    assert!(
        started.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&started.stderr)
    );

    let mut mcp = Mcp::start(&base);
    let tools = mcp.rpc("tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for name in [
        "sandbox_status",
        "sandbox_start",
        "sandbox_stop",
        "sandbox_attach",
        "resolution",
        "sandbox_exec",
        "sandbox_log",
        "windows",
        "wait_window",
        "wait",
        "window",
        "app",
        "observe",
        "screenshot",
        "copy_in",
        "copy_out",
        "move",
        "click",
        "scroll",
        "drag",
        "stroke",
        "type",
        "key",
        "hotkey",
        "releasekeys",
        "clipboard",
        "set_value",
        "run",
        "guide",
        "grants",
        "request_access",
    ] {
        assert!(names.contains(&name), "missing tool {name}");
    }

    let attach = mcp.text("sandbox_attach", json!({}));
    assert_eq!(attach["running"], true);

    let launch = mcp.text(
        "app",
        json!({
            "action": "launch",
            "command": "zenity --entry --title 'Parity Test' --text 'Value:'",
            "wait_ms": 5000,
            "title": "Parity Test",
        }),
    );
    assert_eq!(launch["ok"], true, "launch: {launch}");
    assert_eq!(launch["verified"], true, "launch: {launch}");
    let launch_window = launch["window"]["id"].as_u64().expect("window id");
    let window_shot = mcp.call(
        "screenshot",
        json!({"window": launch_window, "region": [0, 0, 80, 60], "format": "png"}),
    );
    assert_eq!(window_shot["result"]["content"][1]["type"], "image");
    let window_meta: Value = serde_json::from_str(
        window_shot["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        window_meta["method"], "grim-crop",
        "window screenshot: {window_meta}"
    );

    let pending = mcp.text(
        "app",
        json!({
            "action": "launch",
            "command": "python3 -c 'import time; time.sleep(30)'",
            "wait_ms": 1000,
        }),
    );
    assert_eq!(pending["pending"], true, "pending launch: {pending}");

    let observed = mcp.call("observe", json!({"image": "none"}));
    let tree = observed["result"]["content"][0]["text"]
        .as_str()
        .expect("observe tree");
    assert!(tree.contains("Parity Test"), "tree: {tree}");

    let numeric = mcp.call("observe", json!({"window": launch_window, "image": "none"}));
    assert!(
        numeric["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Parity Test"),
        "numeric window id: {numeric}"
    );
    let numeric_string = mcp.call(
        "observe",
        json!({"window": launch_window.to_string(), "image": "none"}),
    );
    assert!(
        numeric_string["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Parity Test"),
        "numeric string window id: {numeric_string}"
    );
    let text_ref = tree
        .lines()
        .find(|line| line.contains("] text "))
        .and_then(|line| line.split('[').nth(1))
        .and_then(|value| value.split(']').next())
        .expect("text ref")
        .to_string();
    let ok_ref = tree
        .lines()
        .find(|line| line.contains("] button 'OK'"))
        .and_then(|line| line.split('[').nth(1))
        .and_then(|value| value.split(']').next())
        .expect("OK ref")
        .to_string();

    let typed = mcp.text("type", json!({"ref": text_ref, "text": "AX typed value"}));
    assert_eq!(typed["effect"], "confirmed", "type: {typed}");
    let after = mcp.call("observe", json!({"image": "none", "query": "AX typed"}));
    assert!(
        after["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("AX typed value"),
        "observe after type: {after}"
    );

    let wait_text = mcp.text(
        "wait",
        json!({"kind": "text", "text": "AX typed", "timeout_ms": 2000}),
    );
    assert_eq!(wait_text["ok"], true);
    let wait_by_id = mcp.text(
        "wait",
        json!({"kind": "text", "text": "AX typed", "window": launch_window, "timeout_ms": 2000}),
    );
    assert_eq!(wait_by_id["ok"], true, "wait by window id: {wait_by_id}");
    let wait_element = mcp.text(
        "wait",
        json!({"kind": "element", "role": "button", "name": "OK", "timeout_ms": 2000}),
    );
    assert_eq!(wait_element["ok"], true);
    let stable = mcp.text("wait", json!({"kind": "stable", "timeout_ms": 3000}));
    assert_eq!(stable["ok"], true);

    let batch = mcp.text(
        "run",
        json!({"actions": [
            {"action": "type", "ref": text_ref, "text": "batch text"},
            {"action": "wait", "kind": "text", "text": "batch text", "timeout_ms": 2000},
        ]}),
    );
    assert_eq!(batch["ok"], true, "batch: {batch}");

    let shot = mcp.call(
        "screenshot",
        json!({"format": "png", "region": [0, 0, 120, 80], "path": "region.png"}),
    );
    let text = shot["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("region.png"));
    assert_eq!(shot["result"]["content"][1]["type"], "image");
    let meta: Value = serde_json::from_str(text).unwrap();
    let out = Path::new(meta["path"].as_str().unwrap());
    assert!(out.is_file());
    assert!(fs::read(out).unwrap().starts_with(b"\x89PNG"));

    let copy = mcp.text("copy_in", json!({"name": "input.txt", "text": "one"}));
    assert_eq!(copy["ok"], true);
    assert!(mcp.is_error("copy_in", json!({"name": "input.txt", "text": "two"})));
    let copy = mcp.text(
        "copy_in",
        json!({"name": "input.txt", "text": "two", "overwrite": true}),
    );
    assert_eq!(copy["ok"], true);
    run(
        &["exec", "sh", "-c", "echo private > /tmp/private.txt"],
        &base,
    );
    assert!(wait_until(Duration::from_secs(3), || {
        base.join("out").exists()
    }));
    std::thread::sleep(Duration::from_millis(300));
    let copied = mcp.text(
        "copy_out",
        json!({"path": "/tmp/private.txt", "dest": "private.txt"}),
    );
    assert_eq!(copied["ok"], true, "copy_out: {copied}");
    let fallback = mcp.text(
        "copy_out",
        json!({"path": "/tmp/private.txt", "dest": "private-fallback.txt", "pid": 999999}),
    );
    assert_eq!(fallback["ok"], true, "copy_out pid fallback: {fallback}");
    assert!(
        fallback["warning"]
            .as_str()
            .is_some_and(|warning| warning.contains("PID namespace")),
        "copy_out pid fallback: {fallback}"
    );

    let write = mcp.text(
        "clipboard",
        json!({"action": "write", "text": "clipboard text"}),
    );
    assert_eq!(write["ok"], true);
    let read = mcp.text("clipboard", json!({"action": "read"}));
    assert_eq!(read["text"], "clipboard text");
    let types = mcp.text("clipboard", json!({"action": "types"}));
    assert!(!types["types"].as_array().unwrap().is_empty());
    let primary = mcp.text(
        "clipboard",
        json!({"action": "write", "selection": "primary", "text": "primary text"}),
    );
    assert_eq!(primary["ok"], true);
    let read = mcp.text(
        "clipboard",
        json!({"action": "read", "selection": "primary"}),
    );
    assert_eq!(read["text"], "primary text");

    let resize = mcp.text(
        "window",
        json!({"action": "resize", "title": "Parity Test", "width": 420, "height": 320}),
    );
    assert_eq!(resize["ok"], true, "resize: {resize}");
    let float = mcp.text("window", json!({"action": "float", "title": "Parity Test"}));
    assert_eq!(float["floating"], true);
    let tile = mcp.text("window", json!({"action": "tile", "title": "Parity Test"}));
    assert_eq!(tile["floating"], false);
    let list = mcp.call("window", json!({"action": "list"}));
    assert!(
        !list["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .is_empty()
    );

    let set = mcp.text(
        "set_value",
        json!({"ref": text_ref, "value": "set by value"}),
    );
    assert_eq!(set["ok"], true, "set_value: {set}");
    let click = mcp.text("click", json!({"ref": ok_ref}));
    assert_eq!(click["method"], "ax", "click: {click}");
    assert!(wait_until(Duration::from_secs(3), || {
        let windows = mcp.text("windows", json!({}));
        windows["windows"].as_array().unwrap().is_empty()
    }));

    let negatives: Vec<(&str, Value)> = vec![
        ("observe", json!({"image": "wat"})),
        ("screenshot", json!({"format": "gif"})),
        ("screenshot", json!({"scale": 9})),
        ("screenshot", json!({"region": [0, 0, -1, 10]})),
        ("request_access", json!({"paths": []})),
        ("request_access", json!({"paths": [{"path": "/home/u/x"}]})),
        (
            "request_access",
            json!({"path": "/home/u/x", "mode": "read", "paths": [{"path": "/home/u/x", "mode": "read"}]}),
        ),
        ("click", json!({})),
        ("click", json!({"x": 1, "y": 1, "verify": "wat"})),
        ("type", json!({"text": ""})),
        ("key", json!({"key": ""})),
        ("hotkey", json!({"combo": "ctrl+"})),
        ("wait", json!({"kind": "nope"})),
        ("wait", json!({"kind": "text"})),
        ("window", json!({"action": "nope"})),
        ("app", json!({"action": "nope"})),
        ("app", json!({"action": "launch"})),
        ("copy_in", json!({"name": "a/b", "text": "x"})),
        ("copy_out", json!({"path": "relative"})),
        ("clipboard", json!({"action": "nope"})),
        ("set_value", json!({"ref": "bogus", "value": 1})),
        ("run", json!({"actions": []})),
        ("run", json!({"actions": [{"action": "nope"}]})),
        (
            "request_access",
            json!({"path": "relative", "mode": "read"}),
        ),
        ("sandbox_start", json!({"res": "wat"})),
        ("resolution", json!({"value": "wat"})),
    ];
    for (name, arguments) in negatives {
        assert!(
            mcp.is_error(name, arguments.clone()),
            "expected error from {name} {arguments}"
        );
    }
    assert_eq!(
        mcp.text("sandbox_status", json!({}))["running"],
        true,
        "server must stay healthy after negative calls"
    );

    let captured = mcp.text(
        "sandbox_exec",
        json!({"command": "echo cap; echo err >&2; exit 3", "capture": true, "timeout_ms": 5000}),
    );
    assert_eq!(captured["stdout"], "cap\n", "capture: {captured}");
    assert_eq!(captured["stderr"], "err\n", "capture: {captured}");
    assert_eq!(captured["exitCode"], 3, "capture: {captured}");
    assert_eq!(captured["timedOut"], false, "capture: {captured}");
    let timed = mcp.text(
        "sandbox_exec",
        json!({"command": "sleep 5", "capture": true, "timeout_ms": 300}),
    );
    assert_eq!(timed["timedOut"], true, "capture timeout: {timed}");

    let batch_shot = mcp.call(
        "run",
        json!({"actions": [{"action": "screenshot", "format": "png", "region": [0, 0, 60, 40]}]}),
    );
    assert_eq!(batch_shot["result"]["content"][1]["type"], "image");
    let batch_meta: Value =
        serde_json::from_str(batch_shot["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(batch_meta["ok"], true, "batch screenshot: {batch_meta}");

    let restarted = mcp.text(
        "sandbox_restart",
        json!({"res": "800x600", "allow_32bit": true}),
    );
    assert_eq!(restarted["restarted"], true, "restart: {restarted}");
    assert_eq!(restarted["allow32Bit"], true, "restart: {restarted}");
    assert_eq!(
        restarted["resolution"]["width"], 800,
        "restart: {restarted}"
    );

    assert!(mcp.is_error("app", json!({"action": "close", "title": "Parity Test"})));

    let write = mcp.text(
        "clipboard",
        json!({"action": "write", "text": "survives the owner"}),
    );
    assert_eq!(write["ok"], true);
    mcp.close();
    std::thread::sleep(Duration::from_secs(1));
    let mut second = Mcp::start(&base);
    let read = second.text("clipboard", json!({"action": "read"}));
    assert_eq!(read["text"], "survives the owner");
    second.close();
    stop(&base);
    let _ = fs::remove_dir_all(&grant_source);
}

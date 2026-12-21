use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_unbox")
}

fn temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct SessionGuard {
    base: PathBuf,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        let _ = Command::new(bin())
            .args(["--base", self.base.to_str().unwrap(), "stop"])
            .status();
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn run_unbox(base: &Path, args: &[&str]) -> Value {
    let output = Command::new(bin())
        .arg("--base")
        .arg(base)
        .args(args)
        .output()
        .expect("run unbox");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "unbox {:?} failed (status {}):\nstdout: {}\nstderr: {}",
        args,
        output.status,
        stdout,
        stderr
    );
    serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid json from {:?}: {e}\nraw: {stdout}", args))
}

#[test]
fn sandbox_isolation_and_escape_defenses() {
    let base = temp_dir("unbox-e2e-sec");
    let _guard = SessionGuard { base: base.clone() };

    let start = run_unbox(&base, &["start", "--res", "800x600"]);
    assert_eq!(start["policy"]["enabled"], true);
    assert_eq!(start["policy"]["net"], false);

    // 1. Host / and /usr are read-only
    let ro = run_unbox(
        &base,
        &["exec", "touch /usr/unbox-should-fail 2>&1; echo EXIT=$?"],
    );
    let out = ro["stdout"].as_str().unwrap();
    assert!(
        !out.contains("EXIT=0"),
        "write to /usr must fail, got: {out}"
    );

    // 2. Scratch $HOME is empty and isolated from host $HOME
    let home_ls = run_unbox(&base, &["exec", "ls -A ~"]);
    assert_eq!(home_ls["stdout"].as_str().unwrap().trim(), "");

    // 3. PID namespace isolation (PID 1 is our sandbox command, not host init)
    let pid1 = run_unbox(&base, &["exec", "cat /proc/1/cmdline | tr '\\0' ' '"]);
    assert!(
        pid1["stdout"].as_str().unwrap().contains("cmdline"),
        "PID 1 should be the sandbox shell, got: {}",
        pid1["stdout"]
    );

    // 4. Network namespace isolation (default --net=false blocks external sockets)
    let net = run_unbox(
        &base,
        &[
            "exec",
            "python3 -c 'import socket; s=socket.socket(); s.settimeout(1); s.connect((\"1.1.1.1\", 80))' 2>&1; echo EXIT=$?",
        ],
    );
    assert!(
        !net["stdout"].as_str().unwrap().contains("EXIT=0"),
        "outbound network should be blocked by default: {}",
        net["stdout"]
    );

    // 5. Seccomp blocks unshare(CLONE_NEWUSER) inside sandbox
    let unshare = run_unbox(&base, &["exec", "unshare --user true 2>&1; echo EXIT=$?"]);
    assert!(
        !unshare["stdout"].as_str().unwrap().contains("EXIT=0"),
        "unshare must be blocked by seccomp: {}",
        unshare["stdout"]
    );

    // 6. Timeout kills runaway commands cleanly
    let timed = run_unbox(&base, &["exec", "--timeout-ms", "400", "sleep 30"]);
    assert_eq!(timed["timed_out"], true);
    assert_eq!(timed["ok"], false);

    let stop = run_unbox(&base, &["stop"]);
    assert_eq!(stop["stopped"], true);
}

#[test]
fn declarative_mounts_ro_cow_rw_and_write_guards() {
    let base = temp_dir("unbox-e2e-mounts");
    let _guard = SessionGuard { base: base.clone() };

    let host_ro = temp_dir("unbox-host-ro");
    let host_cow = temp_dir("unbox-host-cow");
    let host_rw = temp_dir("unbox-host-rw");

    fs::write(host_ro.join("readme.txt"), "readonly-data").unwrap();
    fs::write(host_cow.join("important.txt"), "host-original").unwrap();
    fs::write(host_rw.join("editable.txt"), "before").unwrap();
    fs::create_dir_all(host_rw.join(".git/hooks")).unwrap();
    fs::write(host_rw.join(".git/hooks/pre-commit"), "#!/bin/sh\nexit 0\n").unwrap();
    fs::write(host_rw.join(".envrc"), "export SAFE=1\n").unwrap();

    run_unbox(
        &base,
        &[
            "start",
            "--ro",
            host_ro.to_str().unwrap(),
            "--cow",
            host_cow.to_str().unwrap(),
            "--rw",
            host_rw.to_str().unwrap(),
        ],
    );

    // RO mount: readable, not writable
    let ro_read = run_unbox(
        &base,
        &["exec", &format!("cat {}/readme.txt", host_ro.display())],
    );
    assert_eq!(ro_read["stdout"].as_str().unwrap(), "readonly-data");
    let ro_write = run_unbox(
        &base,
        &[
            "exec",
            &format!(
                "echo bad > {}/readme.txt 2>&1; echo EXIT=$?",
                host_ro.display()
            ),
        ],
    );
    assert!(!ro_write["stdout"].as_str().unwrap().contains("EXIT=0"));
    assert_eq!(
        fs::read_to_string(host_ro.join("readme.txt")).unwrap(),
        "readonly-data"
    );

    // CoW mount: sandbox can freely overwrite and delete, persists across execs, HOST UNTOUCHED!
    run_unbox(
        &base,
        &[
            "exec",
            &format!(
                "echo modified-in-sandbox > {}/important.txt && echo extra > {}/new.txt",
                host_cow.display(),
                host_cow.display()
            ),
        ],
    );
    let cow_verify = run_unbox(
        &base,
        &[
            "exec",
            &format!(
                "cat {}/important.txt && cat {}/new.txt",
                host_cow.display(),
                host_cow.display()
            ),
        ],
    );
    assert_eq!(
        cow_verify["stdout"].as_str().unwrap(),
        "modified-in-sandbox\nextra\n"
    );
    // Real host files MUST be untouched!
    assert_eq!(
        fs::read_to_string(host_cow.join("important.txt")).unwrap(),
        "host-original"
    );
    assert!(!host_cow.join("new.txt").exists());

    // RW mount: regular file persists to host, write guards (.git/hooks, .envrc) are protected!
    run_unbox(
        &base,
        &[
            "exec",
            &format!("echo after > {}/editable.txt", host_rw.display()),
        ],
    );
    assert_eq!(
        fs::read_to_string(host_rw.join("editable.txt"))
            .unwrap()
            .trim(),
        "after"
    );

    let guard_hook = run_unbox(
        &base,
        &[
            "exec",
            &format!(
                "echo pwned > {}/.git/hooks/pre-commit 2>&1; echo EXIT=$?",
                host_rw.display()
            ),
        ],
    );
    assert!(
        !guard_hook["stdout"].as_str().unwrap().contains("EXIT=0"),
        "write guard must protect .git/hooks/pre-commit: {}",
        guard_hook["stdout"]
    );
    assert_eq!(
        fs::read_to_string(host_rw.join(".git/hooks/pre-commit")).unwrap(),
        "#!/bin/sh\nexit 0\n"
    );

    let guard_envrc = run_unbox(
        &base,
        &[
            "exec",
            &format!(
                "echo pwned > {}/.envrc 2>&1; echo EXIT=$?",
                host_rw.display()
            ),
        ],
    );
    assert!(!guard_envrc["stdout"].as_str().unwrap().contains("EXIT=0"));
    assert_eq!(
        fs::read_to_string(host_rw.join(".envrc")).unwrap(),
        "export SAFE=1\n"
    );

    let _ = fs::remove_dir_all(&host_ro);
    let _ = fs::remove_dir_all(&host_cow);
    let _ = fs::remove_dir_all(&host_rw);
}

struct McpClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpClient {
    fn spawn(base: &Path) -> Self {
        let mut child = Command::new(bin())
            .args(["--base", base.to_str().unwrap(), "mcp", "--res", "800x600"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn unbox mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    fn rpc(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut line = serde_json::to_vec(&req).unwrap();
        line.push(b'\n');
        self.stdin.write_all(&line).unwrap();
        self.stdin.flush().unwrap();

        let mut resp_line = String::new();
        self.stdout.read_line(&mut resp_line).unwrap();
        serde_json::from_str(&resp_line).expect("valid rpc response")
    }

    fn call(&mut self, name: &str, arguments: Value) -> (Value, Option<Value>) {
        let resp = self.rpc("tools/call", json!({"name": name, "arguments": arguments}));
        let result = &resp["result"];
        assert_eq!(result["isError"], false, "tool {name} failed: {result}");
        let content = result["content"].as_array().unwrap();
        let text: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
        let img = content.get(1).cloned();
        (text, img)
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn mcp_stdio_full_gui_workflow() {
    if Command::new("which")
        .arg("foot")
        .status()
        .is_err_and(|_| true)
    {
        return;
    }
    let has_foot = Command::new("which")
        .arg("foot")
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !has_foot {
        return;
    }

    let base = temp_dir("unbox-e2e-mcp");
    let _guard = SessionGuard { base: base.clone() };
    let mut mcp = McpClient::spawn(&base);

    // 1. Initialize & verify exact 10 tools
    let init = mcp.rpc("initialize", json!({}));
    assert_eq!(init["result"]["serverInfo"]["name"], "unbox");

    let list = mcp.rpc("tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 10);

    // 2. Start session
    let (started, _) = mcp.call("session", json!({"action": "start"}));
    assert_eq!(started["running"], true);

    // 3. Files put/get staging roundtrip
    mcp.call(
        "files",
        json!({"action": "put", "name": "hello.txt", "text": "staged-from-mcp"}),
    );
    let (copied, _) = mcp.call(
        "exec",
        json!({"command": "cp /sandbox/in/hello.txt /sandbox/out/echoed.txt"}),
    );
    assert_eq!(copied["ok"], true);
    let (got, _) = mcp.call("files", json!({"action": "get", "name": "echoed.txt"}));
    assert_eq!(got["text"], "staged-from-mcp");

    // 4. In-process clipboard write & read
    mcp.call(
        "clipboard",
        json!({"action": "write", "text": "unbox-2-clipboard"}),
    );
    let (clip, _) = mcp.call("clipboard", json!({"action": "read"}));
    assert_eq!(clip["text"], "unbox-2-clipboard");

    // 5. Launch real Wayland GUI app (`foot`) and verify window appears
    let (launched, _) = mcp.call(
        "exec",
        json!({"command": "foot", "background": true, "wait_window_ms": 5000}),
    );
    let win_id = launched["window"]["id"].as_u64().expect("foot window id");
    assert_eq!(launched["window"]["app_id"], "foot");

    // Give shell inside foot a brief moment to print its prompt
    mcp.call("wait", json!({"kind": "time", "ms": 350}));

    // 6. Type a real shell command directly into the embedded compositor -> foot!
    mcp.call(
        "type",
        json!({
            "window": win_id,
            "text": "echo COMPOSITOR_TYPED_OK > /sandbox/out/typed.txt\n",
            "delay_ms": 8
        }),
    );
    mcp.call("wait", json!({"kind": "time", "ms": 350}));

    let (typed_file, _) = mcp.call("files", json!({"action": "get", "name": "typed.txt"}));
    assert_eq!(
        typed_file["text"].as_str().unwrap().trim(),
        "COMPOSITOR_TYPED_OK"
    );

    // 7. Capture window screenshot with coordinate grid and crosshair mark in pure Rust!
    let (meta, img) = mcp.call(
        "screenshot",
        json!({
            "window": win_id,
            "format": "png",
            "grid": 100,
            "mark": [50, 50]
        }),
    );
    assert_eq!(meta["frame"], "window");
    assert!(meta["width"].as_u64().unwrap() > 100);
    assert!(meta["height"].as_u64().unwrap() > 100);
    let img_block = img.expect("image block attached");
    assert_eq!(img_block["mimeType"], "image/png");
    assert!(img_block["data"].as_str().unwrap().len() > 200);

    // 8. Batch tool test
    let (batch_res, batch_img) = mcp.call(
        "batch",
        json!({
            "steps": [
                {"tool": "click", "args": {"window": win_id, "x": 40, "y": 40}},
                {"tool": "wait", "args": {"kind": "time", "ms": 50}},
                {"tool": "screenshot", "args": {"format": "jpeg", "quality": 75}}
            ]
        }),
    );
    assert_eq!(batch_res["ok"], true);
    assert_eq!(batch_img.unwrap()["mimeType"], "image/jpeg");

    // 9. Clean stop
    let (stopped, _) = mcp.call("session", json!({"action": "stop"}));
    assert_eq!(stopped["stopped"], true);
}

#[test]
fn gui_gtk4_zenity_window_input_and_close() {
    let has_zenity = Command::new("which")
        .arg("zenity")
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !has_zenity {
        return;
    }

    let base = temp_dir("unbox-e2e-gtk");
    let _guard = SessionGuard { base: base.clone() };
    let mut mcp = McpClient::spawn(&base);

    mcp.call("session", json!({"action": "start"}));

    // Launch GTK4 zenity entry dialog and redirect its stdout to /sandbox/out/answer.txt
    let (launched, _) = mcp.call(
        "exec",
        json!({
            "command": "zenity --entry --title='UnBoxTest' --text='Say hi' > /sandbox/out/answer.txt",
            "background": true,
            "wait_window_ms": 5000
        }),
    );
    let win_id = launched["window"]["id"].as_u64().expect("zenity window id");
    assert_eq!(launched["window"]["title"], "UnBoxTest");

    // Capture a screenshot of the GTK4 window
    let (shot_meta, img) = mcp.call("screenshot", json!({"window": win_id, "format": "png"}));
    assert!(shot_meta["width"].as_u64().unwrap() > 100);
    assert!(img.is_some());

    // Type text and press Return to submit the GTK4 dialog
    mcp.call(
        "type",
        json!({"window": win_id, "text": "GTK4_WORKS", "delay_ms": 10}),
    );
    mcp.call(
        "type",
        json!({"window": win_id, "action": "key", "key": "Return"}),
    );

    // Wait for the dialog window to close
    let (gone, _) = mcp.call(
        "wait",
        json!({"kind": "window_gone", "window": win_id, "timeout_ms": 5000}),
    );
    assert_eq!(gone["gone"], true);

    // Verify zenity wrote our typed text!
    let (ans, _) = mcp.call("files", json!({"action": "get", "name": "answer.txt"}));
    assert_eq!(ans["text"].as_str().unwrap().trim(), "GTK4_WORKS");

    mcp.call("session", json!({"action": "stop"}));
}

#[test]
fn v21_computer_use_ergonomics_and_session_persistence() {
    let base = temp_dir("unbox-e2e-v21");
    let _guard = SessionGuard { base: base.clone() };

    // 1. Start session in one short-lived MCP process, exit it, then attach from a second MCP process
    {
        let mut mcp1 = McpClient::spawn(&base);
        let (started, _) = mcp1.call("session", json!({"action": "start"}));
        assert_eq!(started["running"], true);
    }

    let mut mcp = McpClient::spawn(&base);
    let (status, _) = mcp.call("session", json!({"action": "status"}));
    assert_eq!(
        status["running"], true,
        "detached daemon must persist after first mcp process exits"
    );

    // 2. Scroll direction translates cleanly to negative dy for 'up'
    let (scroll_up, _) = mcp.call(
        "click",
        json!({"action": "scroll", "x": 100, "y": 100, "direction": "up", "amount": 5}),
    );
    assert_eq!(scroll_up["scroll_dy"], -5);
    assert_eq!(scroll_up["scroll_dx"], 0);

    // 3. expect_change fails fast on blank desktop inside labeled batch
    let resp = mcp.rpc(
        "tools/call",
        json!({
            "name": "batch",
            "arguments": {
                "step_delay_ms": 10,
                "steps": [
                    {"label": "probe-click", "tool": "click", "args": {"x": 50, "y": 50, "expect_change": true, "settle_ms": 40}},
                    {"label": "should-not-run", "tool": "wait", "args": {"kind": "time", "ms": 10}}
                ]
            }
        }),
    );
    assert_eq!(resp["result"]["isError"], true);
    let err_json: Value =
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(err_json["failed_step"], 0);
    assert_eq!(err_json["label"], "probe-click");
    assert!(
        err_json["error"]
            .as_str()
            .unwrap()
            .starts_with("no_change:")
    );

    // 4. Screenshot mark='last', sample hex, no_image, and save_name
    let (probe, probe_img) = mcp.call(
        "screenshot",
        json!({
            "mark": "last",
            "grid": 100,
            "sample": [[10, 10]],
            "save_name": "saved-v21.png",
            "format": "png",
            "no_image": true
        }),
    );
    assert!(
        probe_img.is_none(),
        "no_image: true should omit image block"
    );
    assert!(probe["path"].as_str().unwrap().ends_with("saved-v21.png"));
    assert!(Path::new(probe["path"].as_str().unwrap()).is_file());
    let samples = probe["samples"].as_array().unwrap();
    assert_eq!(samples.len(), 1);
    assert!(samples[0]["hex"].as_str().unwrap().starts_with('#'));

    // 5. Batch supports exec + clipboard + label
    let (batch_ok, _) = mcp.call(
        "batch",
        json!({
            "step_delay_ms": 5,
            "steps": [
                {"label": "set-clip", "tool": "clipboard", "args": {"action": "write", "text": "batch-clip"}},
                {"label": "run-echo", "tool": "exec", "args": {"command": "echo batch-ok"}},
                {"label": "read-clip", "tool": "clipboard", "args": {"action": "read"}}
            ]
        }),
    );
    assert_eq!(batch_ok["ok"], true);
    assert_eq!(batch_ok["steps"][0]["label"], "set-clip");
    assert_eq!(batch_ok["steps"][2]["result"]["text"], "batch-clip");

    // 6. Wait for change when a window opens in the background (if foot is available)
    let has_foot = Command::new("which")
        .arg("foot")
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if has_foot {
        mcp.call(
            "exec",
            json!({"command": "sleep 0.15 && foot", "background": true, "wait_window_ms": 0}),
        );
        let (chg, _) = mcp.call("wait", json!({"kind": "change", "timeout_ms": 5000}));
        assert_eq!(chg["changed"], true);
        assert_eq!(chg["changed_box"].as_array().unwrap().len(), 4);

        // windows maximize works without passing an explicit window id (defaults to focused)
        let (maxed, _) = mcp.call("windows", json!({"action": "maximize"}));
        assert_eq!(maxed["window"]["maximized"], true);
    }

    // 7. Compact batch (default) omits noisy unlabeled click/wait steps and keeps last_screenshot
    let (compact_res, compact_img) = mcp.call(
        "batch",
        json!({
            "steps": [
                {"tool": "click", "args": {"action": "move", "x": 10, "y": 10}},
                {"tool": "wait", "args": {"kind": "time", "ms": 10}},
                {"tool": "screenshot", "args": {"format": "jpeg"}}
            ]
        }),
    );
    assert_eq!(compact_res["completed_steps"], 3);
    assert_eq!(compact_res["steps"].as_array().unwrap().len(), 0);
    assert!(compact_res["last_screenshot"]["sha256"].is_string());
    let auto_shot = compact_res["last_screenshot"]["path"]
        .as_str()
        .expect("screenshot without save_name auto-saves to meta.path");
    assert!(Path::new(auto_shot).is_file());
    assert!(compact_img.is_some());

    // no_image: true without save_name skips disk write
    let (mem_probe, mem_img) = mcp.call("screenshot", json!({"no_image": true}));
    assert!(mem_img.is_none());
    assert!(mem_probe.get("path").is_none());

    mcp.call("session", json!({"action": "stop"}));
}

#[test]
fn flatpak_native_execution_and_isolation() {
    let flatpak_apps = Path::new("/var/lib/flatpak/app");
    let Ok(entries) = fs::read_dir(flatpak_apps) else {
        return;
    };
    let Some(app_id) = entries
        .flatten()
        .filter_map(|e| {
            let active = e.path().join("current/active");
            if active.join("metadata").is_file() && active.join("files").is_dir() {
                Some(e.file_name().to_string_lossy().into_owned())
            } else {
                None
            }
        })
        .next()
    else {
        return;
    };

    let base = temp_dir("unbox-e2e-flatpak");
    let _guard = SessionGuard { base: base.clone() };
    run_unbox(&base, &["start", "--res", "800x600"]);

    // Launch via `flatpak run` with `--filesystem=host` and `--share=network` to
    // verify UnBox mounts the Flatpak runtime natively while ignoring permission-widening flags.
    let probe_cmd = format!(
        "flatpak run --filesystem=host --share=network --command=sh {app_id} -c \
         'test -d /app && test -f /.flatpak-info && echo APP_OK; \
          echo HOME_ENTRIES=$(ls -A ~ | wc -l); \
          touch /usr/should-fail 2>/dev/null; echo USR_RO=$?; \
          echo flatpak-staged > /sandbox/out/fp.txt'"
    );
    let res = run_unbox(&base, &["exec", &probe_cmd]);
    assert_eq!(res["ok"], true, "flatpak run probe failed: {res}");
    let out = res["stdout"].as_str().unwrap();
    assert!(
        out.contains("APP_OK"),
        "missing /app or /.flatpak-info: {out}"
    );
    assert!(
        out.contains("HOME_ENTRIES=0"),
        "host HOME must remain hidden even with --filesystem=host: {out}"
    );
    assert!(
        !out.contains("USR_RO=0"),
        "Flatpak runtime /usr must be read-only: {out}"
    );

    // Verify /sandbox/out staging works from inside the Flatpak container
    let staged = run_unbox(&base, &["exec", "cat /sandbox/out/fp.txt"]);
    assert_eq!(staged["stdout"].as_str().unwrap().trim(), "flatpak-staged");

    run_unbox(&base, &["stop"]);
}

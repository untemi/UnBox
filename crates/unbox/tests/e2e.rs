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

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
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

struct RegistrySessionGuard {
    base: PathBuf,
    reg_dir: PathBuf,
    default_base: PathBuf,
}

impl Drop for RegistrySessionGuard {
    fn drop(&mut self) {
        let _ = Command::new(bin())
            .env("UNBOX_REGISTRY_DIR", &self.reg_dir)
            .env("UNBOX_BASE", &self.default_base)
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
    let has_python3 = run_unbox(&base, &["exec", "command -v python3 >/dev/null 2>&1"])["ok"]
        .as_bool()
        .unwrap_or(false);
    if has_python3 {
        let net = run_unbox(
            &base,
            &[
                "exec",
                "python3 -c 'import socket; s=socket.socket(); s.settimeout(1); s.connect((\"1.1.1.1\", 80))' 2>&1; echo EXIT=$?",
            ],
        );
        let net_out = net["stdout"].as_str().unwrap();
        assert!(
            !net_out.contains("EXIT=0") && !net_out.contains("EXIT=127"),
            "outbound network should be blocked by default (not missing binary): {net_out}"
        );
    } else {
        eprintln!("skipping network isolation check: python3 not installed");
    }

    // 5. Seccomp blocks unshare(CLONE_NEWUSER) inside sandbox
    let has_unshare = run_unbox(&base, &["exec", "command -v unshare >/dev/null 2>&1"])["ok"]
        .as_bool()
        .unwrap_or(false);
    if has_unshare {
        let unshare = run_unbox(&base, &["exec", "unshare --user true 2>&1; echo EXIT=$?"]);
        let unshare_out = unshare["stdout"].as_str().unwrap();
        assert!(
            !unshare_out.contains("EXIT=0") && !unshare_out.contains("EXIT=127"),
            "unshare must be blocked by seccomp (not missing binary): {unshare_out}"
        );
    } else {
        eprintln!("skipping unshare seccomp check: unshare not installed");
    }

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
    let _ro_guard = TempDirGuard(host_ro.clone());
    let _cow_guard = TempDirGuard(host_cow.clone());
    let _rw_guard = TempDirGuard(host_rw.clone());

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
            .env("UNBOX_NO_NOTIFY", "1")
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

    // Wait briefly for foot's initial render/prompt to settle before typing.
    mcp.call(
        "wait",
        json!({"kind": "stable", "window": win_id, "quiet_ms": 100, "timeout_ms": 2000}),
    );

    // 6. Type a real shell command directly into the embedded compositor -> foot!
    mcp.call(
        "type",
        json!({
            "window": win_id,
            "text": "echo COMPOSITOR_TYPED_OK > /sandbox/out/typed.txt\n",
            "delay_ms": 8
        }),
    );
    let typed_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let typed_path = base.join("out").join("typed.txt");
    while std::time::Instant::now() < typed_deadline {
        if fs::read_to_string(&typed_path).is_ok_and(|s| s.trim() == "COMPOSITOR_TYPED_OK") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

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

    // 1. Start session in one short-lived MCP process and exit it.
    // A second MCP process must NOT implicitly adopt or see the detached daemon,
    // and must attach only when given the exact unguessable session_id.
    let detached_sid = {
        let mut mcp1 = McpClient::spawn(&base);
        let (started, _) = mcp1.call("session", json!({"action": "start"}));
        assert_eq!(started["running"], true);
        let sid = started["session_id"].as_str().unwrap().to_string();
        assert_eq!(started["stop_command"], format!("unbox stop {sid}"));
        sid
    };

    let mut mcp = McpClient::spawn(&base);
    let (blind_status, _) = mcp.call("session", json!({"action": "status"}));
    assert_eq!(
        blind_status["running"], false,
        "new MCP process must not implicitly see or hijack a detached daemon"
    );

    let (status, _) = mcp.call(
        "session",
        json!({"action": "status", "session": detached_sid}),
    );
    assert_eq!(
        status["running"], true,
        "detached daemon must persist and allow explicit attach via exact session_id"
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

#[test]
fn v22_productivity_and_reliability_upgrades() {
    use std::time::Instant;

    let base = temp_dir("unbox-e2e-v22");
    let _guard = SessionGuard { base: base.clone() };
    let mut mcp = McpClient::spawn(&base);

    let (started, _) = mcp.call("session", json!({"action": "start"}));
    assert_eq!(started["running"], true);

    // 1. Strict numeric range validation rejects out-of-range values cleanly
    let bad_q = mcp.rpc(
        "tools/call",
        json!({"name": "screenshot", "arguments": {"quality": 300}}),
    );
    assert_eq!(bad_q["result"]["isError"], true);
    assert!(
        bad_q["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("invalid_args:")
    );

    let bad_btn = mcp.rpc(
        "tools/call",
        json!({"name": "click", "arguments": {"button": 99}}),
    );
    assert_eq!(bad_btn["result"]["isError"], true);

    // 2. Batch validation error reports validation_error_step and completed_steps: 0
    let bad_batch = mcp.rpc(
        "tools/call",
        json!({
            "name": "batch",
            "arguments": {
                "steps": [
                    {"tool": "wait", "args": {"kind": "time", "ms": 10}},
                    {"label": "bad-shot", "tool": "screenshot", "args": {"quality": 999}}
                ]
            }
        }),
    );
    assert_eq!(bad_batch["result"]["isError"], true);
    let bad_report: Value =
        serde_json::from_str(bad_batch["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(bad_report["validation_error_step"], 1);
    assert_eq!(bad_report["completed_steps"], 0);
    assert_eq!(bad_report["label"], "bad-shot");

    // 3. Binary-safe files put/get + shots list + persistence across session stop
    let raw_b64 = "AP+JUE5HDQoaCg=="; // includes non-UTF-8 0xFF and PNG header bytes
    let (put_res, _) = mcp.call(
        "files",
        json!({"action": "put", "name": "bin.dat", "base64": raw_b64}),
    );
    assert_eq!(put_res["bytes"], 10);
    let (cp_res, _) = mcp.call(
        "exec",
        json!({"command": "cp /sandbox/in/bin.dat /sandbox/out/out.bin"}),
    );
    assert_eq!(cp_res["ok"], true);
    let (get_auto, _) = mcp.call("files", json!({"action": "get", "name": "out.bin"}));
    assert_eq!(get_auto["encoding"], "base64");
    assert_eq!(get_auto["base64"], raw_b64);
    let bad_utf8 = mcp.rpc(
        "tools/call",
        json!({"name": "files", "arguments": {"action": "get", "name": "out.bin", "encoding": "utf8"}}),
    );
    assert_eq!(bad_utf8["result"]["isError"], true);

    let (listed, _) = mcp.call("files", json!({"action": "list"}));
    assert!(listed["shots"].is_array());
    assert!(
        listed["out"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["name"] == "out.bin")
    );

    // 4. exec --bg fails fast on immediate non-zero exit instead of timing out
    let t0 = Instant::now();
    let dead_bg = mcp.rpc(
        "tools/call",
        json!({
            "name": "exec",
            "arguments": {
                "command": "sh -c 'echo boom-bg >&2; exit 42'",
                "background": true,
                "wait_window_ms": 5000
            }
        }),
    );
    assert!(
        t0.elapsed().as_millis() < 4000,
        "dead background process should fail fast, took {:?}",
        t0.elapsed()
    );
    assert_eq!(dead_bg["result"]["isError"], true);
    let dead_msg = dead_bg["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        dead_msg.contains("42") && dead_msg.contains("boom-bg"),
        "expected exit code and stderr in error, got: {dead_msg}"
    );

    // 5. Explicit `flatpak run` for a missing app returns a clean error (no host bwrap fallback)
    let bad_fp = mcp.rpc(
        "tools/call",
        json!({
            "name": "exec",
            "arguments": {"command": "flatpak run org.unbox.DefinitelyMissingApp"}
        }),
    );
    assert_eq!(bad_fp["result"]["isError"], false);
    let bad_fp_json: Value =
        serde_json::from_str(bad_fp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(bad_fp_json["ok"], false);
    assert!(
        bad_fp_json["stderr"]
            .as_str()
            .unwrap()
            .contains("org.unbox.DefinitelyMissingApp"),
        "expected missing flatpak error in stderr, got: {bad_fp_json}"
    );

    // 6. if_changed cache key distinguishes format & cursor changes; no_image+sample bypasses encoding
    let (jpg_meta, jpg_img) = mcp.call("screenshot", json!({"format": "jpeg", "quality": 80}));
    assert_eq!(jpg_meta["format"], "jpeg");
    assert_eq!(jpg_meta["pointer"].as_array().unwrap().len(), 2);
    assert!(jpg_img.is_some());
    let (png_meta, png_img) = mcp.call("screenshot", json!({"format": "png", "if_changed": true}));
    assert_eq!(png_meta["format"], "png");
    assert!(
        png_img.is_some(),
        "if_changed must not skip when format changes from jpeg to png"
    );
    let (png_skip, png_skip_img) =
        mcp.call("screenshot", json!({"format": "png", "if_changed": true}));
    assert_eq!(png_skip["skipped"], true);
    assert!(png_skip_img.is_none());
    let (no_cur_meta, no_cur_img) = mcp.call(
        "screenshot",
        json!({"format": "png", "if_changed": true, "cursor": false}),
    );
    assert_eq!(no_cur_meta["format"], "png");
    assert!(
        no_cur_img.is_some(),
        "if_changed must not skip when cursor overlay flag changes"
    );

    let (sample_only, sample_img) = mcp.call(
        "screenshot",
        json!({"no_image": true, "sample": [[10, 10]]}),
    );
    assert!(sample_img.is_none());
    assert_eq!(sample_only["bytes"], 0);
    let bg_hex = sample_only["samples"][0]["hex"]
        .as_str()
        .unwrap()
        .to_string();

    // 7. Parameterized batch: vars + repeat + assert
    let (param_batch, _) = mcp.call(
        "batch",
        json!({
            "vars": {"out_name": "out.bin", "bg": bg_hex},
            "steps": [
                {
                    "repeat": [{"x": 10, "y": 20}, {"x": 30, "y": 40}],
                    "steps": [
                        {"label": "mv-${index}", "tool": "click", "args": {"action": "move", "x": "${x}", "y": "${y}", "pace": "fast"}}
                    ]
                },
                {
                    "repeat": 2,
                    "steps": [
                        {"tool": "wait", "args": {"kind": "time", "ms": 5}}
                    ]
                },
                {
                    "label": "check-file",
                    "tool": "assert",
                    "args": {"kind": "file_exists", "name": "${out_name}", "min_bytes": 10}
                },
                {
                    "label": "check-no-win",
                    "tool": "assert",
                    "args": {"kind": "window_exists", "negate": true}
                },
                {
                    "label": "check-bg",
                    "tool": "assert",
                    "args": {"kind": "pixel_equals", "x": 10, "y": 10, "hex": "${bg}"}
                }
            ]
        }),
    );
    assert_eq!(param_batch["ok"], true);
    assert_eq!(param_batch["completed_steps"], 7);

    // Failing assertion stops batch with assertion_failed:
    let fail_assert = mcp.rpc(
        "tools/call",
        json!({
            "name": "batch",
            "arguments": {
                "steps": [
                    {"label": "must-fail", "tool": "assert", "args": {"kind": "file_exists", "name": "nope.txt"}}
                ]
            }
        }),
    );
    assert_eq!(fail_assert["result"]["isError"], true);
    let fail_json: Value = serde_json::from_str(
        fail_assert["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert!(
        fail_json["error"]
            .as_str()
            .unwrap()
            .starts_with("assertion_failed:"),
        "expected assertion_failed:, got: {fail_json}"
    );

    // 8. windows list includes popups, move returns fresh geometry, after='changed_crop' returns crop
    let (win_list, _) = mcp.call("windows", json!({"action": "list"}));
    assert!(win_list["popups"].is_array());

    let has_foot = Command::new("which")
        .arg("foot")
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if has_foot {
        let (launched, _) = mcp.call(
            "exec",
            json!({"command": "foot", "background": true, "wait_window_ms": 5000}),
        );
        let win_id = launched["window"]["id"].as_u64().unwrap();
        mcp.call("wait", json!({"kind": "time", "ms": 250}));

        let (moved, _) = mcp.call(
            "windows",
            json!({"action": "move", "window": win_id, "x": 40, "y": 30}),
        );
        assert_eq!(moved["window"]["x"], 40);
        assert_eq!(moved["window"]["y"], 30);

        let (typed_crop, crop_img) = mcp.call(
            "type",
            json!({
                "window": win_id,
                "text": "echo CROP_OK\n",
                "pace": "fast",
                "after": "changed_crop",
                "crop_pad": 16,
                "settle_ms": 600
            }),
        );
        assert_eq!(typed_crop["changed"], true);
        assert!(typed_crop["changed_pct"].as_f64().unwrap() > 0.0);
        assert_eq!(typed_crop["pointer"].as_array().unwrap().len(), 2);
        assert!(typed_crop["crop_rect"].as_array().unwrap().len() == 4);
        assert!(typed_crop["shot_width"].as_u64().unwrap() < 800);
        assert!(Path::new(typed_crop["shot_path"].as_str().unwrap()).is_file());
        assert_eq!(
            crop_img.expect("crop image attached")["mimeType"],
            "image/jpeg"
        );

        // after: "full" also reports changed + pointer metadata cleanly
        let (after_full, full_img) = mcp.call(
            "click",
            json!({"action": "move", "x": 120, "y": 120, "hover_ms": 0, "after": "full"}),
        );
        assert!(after_full.get("changed").is_some());
        assert_eq!(after_full["pointer"], json!([120, 120]));
        assert_eq!(
            full_img.expect("full image attached")["mimeType"],
            "image/jpeg"
        );

        // Region- and window-scoped wait stable
        let (stable, _) = mcp.call(
            "wait",
            json!({
                "kind": "stable",
                "window": win_id,
                "region": [0, 0, 120, 80],
                "quiet_ms": 80,
                "timeout_ms": 3000
            }),
        );
        assert_eq!(stable["stable"], true);
    }

    // Stop session and confirm /sandbox/out artifacts persist on host
    mcp.call("session", json!({"action": "stop"}));
    assert!(
        base.join("out").join("out.bin").is_file(),
        "exported /sandbox/out files must persist across session stop"
    );
}

#[test]
fn live_watch_registry_discovers_multi_base_and_prunes_dead() {
    use rustix::process::{Pid, Signal, kill_process};

    let reg_dir = temp_dir("unbox-e2e-reg");
    let default_base = temp_dir("unbox-e2e-defbase");
    let _reg_guard = TempDirGuard(reg_dir.clone());
    let _def_guard = TempDirGuard(default_base.clone());
    let base_a = temp_dir("unbox-e2e-watch-a");
    let base_b = temp_dir("unbox-e2e-watch-b");
    let _ga = RegistrySessionGuard {
        base: base_a.clone(),
        reg_dir: reg_dir.clone(),
        default_base: default_base.clone(),
    };
    let _gb = RegistrySessionGuard {
        base: base_b.clone(),
        reg_dir: reg_dir.clone(),
        default_base: default_base.clone(),
    };

    let run_with_reg = |base: &Path, args: &[&str]| -> Value {
        let output = Command::new(bin())
            .env("UNBOX_REGISTRY_DIR", &reg_dir)
            .env("UNBOX_BASE", &default_base)
            .arg("--base")
            .arg(base)
            .args(args)
            .output()
            .expect("run unbox with registry");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "unbox {:?} failed:\nstdout: {stdout}\nstderr: {stderr}",
            args
        );
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("invalid json: {e}\n{stdout}"))
    };

    let start_a = run_with_reg(&base_a, &["start", "--res", "640x480"]);
    let start_b = run_with_reg(&base_b, &["start", "--res", "800x600"]);
    let id_a = start_a["session_id"].as_str().unwrap().to_string();
    let id_b = start_b["session_id"].as_str().unwrap().to_string();
    let pid_b = start_b["daemon_pid"].as_u64().unwrap() as i32;

    // `unbox watch --list --json` discovers both sessions across custom --base dirs
    let listed = {
        let output = Command::new(bin())
            .env("UNBOX_REGISTRY_DIR", &reg_dir)
            .env("UNBOX_BASE", &default_base)
            .args(["watch", "--list", "--json"])
            .output()
            .expect("unbox watch --list --json");
        assert!(output.status.success());
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let arr = listed.as_array().unwrap();
    assert_eq!(arr.len(), 2, "expected 2 active sessions, got {listed}");
    let ids: Vec<&str> = arr
        .iter()
        .map(|v| v["session_id"].as_str().unwrap())
        .collect();
    assert!(ids.contains(&id_a.as_str()));
    assert!(ids.contains(&id_b.as_str()));

    // `unbox live --list` and `unbox sessions --json` work as aliases
    let live_table = Command::new(bin())
        .env("UNBOX_REGISTRY_DIR", &reg_dir)
        .env("UNBOX_BASE", &default_base)
        .args(["live", "--list"])
        .output()
        .expect("unbox live --list");
    assert!(live_table.status.success());
    let table_str = String::from_utf8_lossy(&live_table.stdout);
    assert!(table_str.contains(&id_a) && table_str.contains(&id_b));

    // Stopping session A cleanly unregisters it
    run_with_reg(&base_a, &["stop"]);
    let after_stop = {
        let output = Command::new(bin())
            .env("UNBOX_REGISTRY_DIR", &reg_dir)
            .env("UNBOX_BASE", &default_base)
            .args(["sessions", "--json"])
            .output()
            .expect("unbox sessions --json");
        assert!(output.status.success());
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let arr = after_stop.as_array().unwrap();
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["session_id"], id_b);

    // Abruptly killing daemon B simulates a crash; discovery must prune stale entry
    if let Some(p) = Pid::from_raw(pid_b) {
        let _ = kill_process(p, Signal::KILL);
    }
    for _ in 0..40 {
        if !Path::new(&format!("/proc/{pid_b}")).exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let after_kill = {
        let output = Command::new(bin())
            .env("UNBOX_REGISTRY_DIR", &reg_dir)
            .env("UNBOX_BASE", &default_base)
            .args(["watch", "--list", "--json"])
            .output()
            .expect("unbox watch --list after kill");
        assert!(output.status.success());
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    assert_eq!(after_kill.as_array().unwrap().len(), 0);
    assert!(
        fs::read_dir(&reg_dir).unwrap().next().is_none(),
        "stale registry files must be pruned"
    );
}

#[test]
fn live_watch_stream_delivers_frames_and_events_without_starving_rpcs() {
    use std::time::{Duration, Instant};
    use unbox_compositor::watch::WatchClient;
    use unbox_core::{AgentEventKind, WatchControl, WatchMessage};

    let base = temp_dir("unbox-e2e-watch-stream");
    let _guard = SessionGuard { base: base.clone() };
    let mut mcp = McpClient::spawn(&base);

    let (started, _) = mcp.call("session", json!({"action": "start"}));
    assert_eq!(started["running"], true);
    let session_id = started["session_id"].as_str().unwrap().to_string();
    let ctl_sock = base.join(&session_id).join("ctl.sock");

    // Subscribe two concurrent non-blocking watchers (one active, one paused)
    let mut active_watch = WatchClient::connect(&ctl_sock, 30, 640, 480, 75).unwrap();
    let mut paused_watch = WatchClient::connect(&ctl_sock, 30, 640, 480, 75).unwrap();
    paused_watch
        .send_control(&WatchControl {
            paused: Some(true),
            ..Default::default()
        })
        .unwrap();

    // Wait briefly for initial Hello + initial Frame
    let mut saw_hello = false;
    let mut initial_frames = 0usize;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && (!saw_hello || initial_frames == 0) {
        for msg in active_watch.drain_messages().unwrap() {
            match msg {
                WatchMessage::Hello {
                    session_id: sid, ..
                } => {
                    assert_eq!(sid, session_id);
                    saw_hello = true;
                }
                WatchMessage::Frame {
                    width,
                    height,
                    data_base64,
                    ..
                } => {
                    assert!(width > 0 && height > 0);
                    assert!(data_base64.len() > 100);
                    initial_frames += 1;
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(saw_hello, "watcher must receive Hello handshake");
    assert_eq!(initial_frames, 1, "watcher must receive initial Frame");

    // Wait for any initial compositor ticks to settle, then verify idle skipping.
    let settle_deadline = Instant::now() + Duration::from_millis(400);
    let mut quiet_since = Instant::now();
    while Instant::now() < settle_deadline && quiet_since.elapsed() < Duration::from_millis(120) {
        let saw_frame = active_watch
            .drain_messages()
            .unwrap()
            .into_iter()
            .any(|m| matches!(m, WatchMessage::Frame { .. }));
        if saw_frame {
            quiet_since = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    std::thread::sleep(Duration::from_millis(180));
    let idle_frames = active_watch
        .drain_messages()
        .unwrap()
        .into_iter()
        .filter(|m| matches!(m, WatchMessage::Frame { .. }))
        .count();
    assert_eq!(
        idle_frames, 0,
        "idle compositor must skip redundant frame encodes"
    );

    // Run MCP actions while both watchers are subscribed; verify zero RPC starvation
    let t0 = Instant::now();
    let (batch_res, _) = mcp.call(
        "batch",
        json!({
            "steps": [
                {"label": "tap-btn", "tool": "click", "args": {"x": 140, "y": 120, "pace": "fast"}},
                {"label": "drag-box", "tool": "click", "args": {"action": "drag", "x": 140, "y": 120, "to_x": 300, "to_y": 220, "duration_ms": 60, "pace": "fast"}},
                {"label": "hotkey-save", "tool": "type", "args": {"action": "hotkey", "combo": "ctrl+s", "pace": "fast"}},
                {"label": "probe-shot", "tool": "screenshot", "args": {"format": "jpeg", "quality": 70}}
            ]
        }),
    );
    assert_eq!(batch_res["ok"], true);
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "RPC batch must not be starved by active watchers"
    );

    // Collect live events streamed during the batch
    let mut events = Vec::new();
    let collect_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < collect_deadline {
        for msg in active_watch.drain_messages().unwrap() {
            if let WatchMessage::Event { event, .. } = msg {
                events.push(event.event);
            }
        }
        if events
            .iter()
            .any(|e| matches!(e, AgentEventKind::Screenshot { .. }))
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEventKind::BatchStep {
                step: 1,
                total: 4,
                ..
            }
        )),
        "expected BatchStep 1/4 event, got {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEventKind::Click { x: 140, y: 120, .. })),
        "expected Click event, got {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEventKind::DragStart { .. })),
        "expected DragStart event, got {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEventKind::DragEnd { .. })),
        "expected DragEnd event, got {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEventKind::PointerMove { .. })),
        "expected PointerMove trail events, got {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEventKind::Hotkey { combo } if combo == "ctrl+s")),
        "expected Hotkey event, got {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEventKind::Screenshot { .. })),
        "expected Screenshot event, got {events:?}"
    );

    // Verify clean Shutdown notification on session stop
    mcp.call("session", json!({"action": "stop"}));
    let mut saw_shutdown = false;
    let stop_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < stop_deadline && !saw_shutdown {
        match active_watch.drain_messages() {
            Ok(msgs) => {
                if msgs.iter().any(|m| matches!(m, WatchMessage::Shutdown)) {
                    saw_shutdown = true;
                }
            }
            Err(_) => {
                saw_shutdown = true;
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        saw_shutdown,
        "watcher should observe shutdown or disconnect cleanly"
    );
}

#[test]
fn parallel_mcp_agents_isolate_sessions_and_support_fresh_start() {
    let base = temp_dir("unbox-par");
    let _primary_guard = SessionGuard { base: base.clone() };

    let mut mcp1 = McpClient::spawn(&base);
    // Ensure mcp1 acquires the primary lease before mcp2 starts.
    assert!(mcp1.rpc("initialize", json!({}))["result"].is_object());
    let mut mcp2 = McpClient::spawn(&base);
    assert!(mcp2.rpc("initialize", json!({}))["result"].is_object());

    let (start1, _) = mcp1.call("session", json!({"action": "start", "res": "640x480"}));
    let (start2, _) = mcp2.call("session", json!({"action": "start", "res": "640x480"}));

    assert_eq!(start1["width"], 640);
    assert_eq!(start1["height"], 480);
    assert_eq!(start2["width"], 640);
    assert_eq!(start2["height"], 480);

    let base1 = PathBuf::from(start1["base"].as_str().expect("base1 string"));
    let base2 = PathBuf::from(start2["base"].as_str().expect("base2 string"));
    let _guard2 = SessionGuard {
        base: base2.clone(),
    };

    assert_eq!(start1["running"], true);
    assert_eq!(start2["running"], true);
    assert_eq!(start1["isolated"], false);
    assert_eq!(start2["isolated"], true);
    assert_eq!(base1, base);
    assert_ne!(base2, base);
    assert!(
        base2.as_os_str().len() <= 72,
        "isolated base must stay short enough for Unix socket SUN_LEN: {}",
        base2.display()
    );

    let sid1 = start1["session_id"].as_str().unwrap().to_string();
    let sid2 = start2["session_id"].as_str().unwrap().to_string();
    assert_ne!(sid1, sid2, "parallel MCP agents must get distinct sessions");

    // Both isolated parallel sessions must be discoverable via `unbox sessions --json`
    let listed = run_unbox(&base, &["sessions", "--json"]);
    let sessions = listed.as_array().expect("sessions json array");
    assert!(
        sessions.iter().any(|s| s["session_id"] == sid1),
        "primary session {sid1} missing from unbox sessions: {listed}"
    );
    assert!(
        sessions.iter().any(|s| s["session_id"] == sid2),
        "isolated session {sid2} missing from unbox sessions: {listed}"
    );

    // Stopping agent 2 must NOT disturb agent 1's live session
    let (stop2, _) = mcp2.call("session", json!({"action": "stop"}));
    assert_eq!(stop2["stopped"], true);

    let (status1, _) = mcp1.call("session", json!({"action": "status"}));
    assert_eq!(status1["running"], true);
    assert_eq!(status1["session_id"], sid1);

    // Omitting `format` with a `.png` save_name must write genuine PNG bytes and report frame_age_ms
    let (shot_meta, shot_img) = mcp1.call("screenshot", json!({"save_name": "inferred.png"}));
    assert_eq!(shot_meta["format"], "png");
    assert!(shot_meta["frame_age_ms"].is_u64());
    assert_eq!(
        shot_img.expect("png image attached")["mimeType"],
        "image/png"
    );
    let shot_bytes = fs::read(shot_meta["path"].as_str().unwrap()).expect("read inferred.png");
    assert!(
        shot_bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "expected valid PNG signature in inferred.png"
    );

    // Batch: compact per-step trace, stringified JSON args tolerance, type x/y + KP_Decimal,
    // and continue_on_error: true
    let (batch_res, _) = mcp1.call(
        "batch",
        json!({
            "continue_on_error": true,
            "steps": [
                {"tool": "type", "args": "{\"action\":\"key\",\"key\":\"KP_Decimal\",\"x\":120,\"y\":140,\"pace\":\"fast\"}"},
                {"label": "soft-fail", "tool": "assert", "args": {"kind": "file_exists", "name": "missing.txt"}},
                {"tool": "wait", "args": {"kind": "time", "ms": 5}}
            ]
        }),
    );
    assert_eq!(batch_res["ok"], false);
    assert_eq!(batch_res["completed_steps"], 2);
    assert_eq!(batch_res["failed_steps"], 1);
    let trace = batch_res["trace"].as_array().expect("compact trace array");
    assert_eq!(trace.len(), 3);
    assert!(trace[1].as_str().unwrap().contains("err:assertion_failed"));
    let (status_after_type, _) = mcp1.call("session", json!({"action": "status"}));
    assert_eq!(status_after_type["pointer"], json!([120, 140]));

    // Runtime request_access hard-blocks sensitive paths (before any popup)
    let blocked_home = mcp1.rpc(
        "tools/call",
        json!({
            "name": "session",
            "arguments": {
                "action": "request_access",
                "reason": "try to read whole home",
                "mounts": [{"source": "~", "mode": "ro"}]
            }
        }),
    );
    assert_eq!(blocked_home["result"]["isError"], true);
    let blocked_sys = mcp1.rpc(
        "tools/call",
        json!({
            "name": "session",
            "arguments": {
                "action": "request_access",
                "reason": "try to read /etc/shadow",
                "mounts": [{"source": "/etc/shadow", "mode": "ro"}]
            }
        }),
    );
    assert_eq!(blocked_sys["result"]["isError"], true);

    // `fresh: true` targeting `sid1` replaces that session cleanly with a brand-new session_id
    let (fresh1, _) = mcp1.call(
        "session",
        json!({"action": "start", "session": sid1, "res": "640x480", "fresh": true}),
    );
    assert_eq!(fresh1["running"], true);
    assert_eq!(fresh1["attached"], false);
    assert_ne!(fresh1["session_id"].as_str().unwrap(), sid1);

    mcp1.call("session", json!({"action": "stop"}));
}

#[test]
fn shared_mcp_server_isolates_multiple_concurrent_named_sessions() {
    let base = temp_dir("unbox-shared-mcp");
    let _root_guard = SessionGuard { base: base.clone() };

    // Single `unbox mcp` process shared across multiple concurrent agents
    // (the exact topology used by shared-MCP harnesses like OpenCode).
    let mut mcp = McpClient::spawn(&base);
    assert!(mcp.rpc("initialize", json!({}))["result"].is_object());

    let (s1, _) = mcp.call(
        "session",
        json!({"action": "start", "res": "640x480", "name": "agent-alpha"}),
    );
    // Same display name on a second concurrent start must STILL get a separate isolated session!
    let (s2, _) = mcp.call(
        "session",
        json!({"action": "start", "res": "640x480", "name": "agent-alpha"}),
    );
    let (s3, _) = mcp.call(
        "session",
        json!({"action": "start", "res": "640x480", "name": "agent-gamma"}),
    );

    let base1 = PathBuf::from(s1["base"].as_str().unwrap());
    let base2 = PathBuf::from(s2["base"].as_str().unwrap());
    let base3 = PathBuf::from(s3["base"].as_str().unwrap());
    let _g2 = SessionGuard {
        base: base2.clone(),
    };
    let _g3 = SessionGuard {
        base: base3.clone(),
    };

    assert_ne!(base1, base2);
    assert_ne!(base1, base3);
    assert_ne!(base2, base3);
    assert_eq!(s1["name"], "agent-alpha");
    assert_eq!(s2["name"], "agent-alpha");
    assert_eq!(s3["name"], "agent-gamma");
    assert_eq!(s3["active_sessions"], 3);

    let sid1 = s1["session_id"].as_str().unwrap().to_string();
    let sid2 = s2["session_id"].as_str().unwrap().to_string();
    let sid3 = s3["session_id"].as_str().unwrap().to_string();
    assert_ne!(sid1, sid2);
    assert_ne!(sid2, sid3);
    assert_eq!(s1["stop_command"], format!("unbox stop {sid1}"));

    // Omitting `session` while multiple sessions are live must fail fast WITHOUT leaking IDs/names.
    let ambig_exec = mcp.rpc(
        "tools/call",
        json!({"name": "exec", "arguments": {"command": "echo hi"}}),
    );
    assert_eq!(ambig_exec["result"]["isError"], true);
    let ambig_text = ambig_exec["result"]["content"][0]["text"].as_str().unwrap();
    assert!(ambig_text.contains("multiple active sessions"));
    assert!(!ambig_text.contains(&sid1));
    assert!(!ambig_text.contains("agent-alpha"));

    let ambig_stop = mcp.rpc(
        "tools/call",
        json!({"name": "session", "arguments": {"action": "stop"}}),
    );
    assert_eq!(ambig_stop["result"]["isError"], true);

    // `session {action: "status"}` without `session` reports count only (never leaks sibling IDs).
    let (multi_status, _) = mcp.call("session", json!({"action": "status"}));
    assert_eq!(multi_status["multiple"], true);
    assert_eq!(multi_status["active_count"], 3);
    assert!(multi_status.get("sessions").is_none());

    // Display name is NOT an authorized selector; only exact capability session_id works.
    let by_name_err = mcp.rpc(
        "tools/call",
        json!({"name": "clipboard", "arguments": {"session": "agent-alpha", "action": "read"}}),
    );
    assert_eq!(by_name_err["result"]["isError"], true);

    // Route tool calls strictly to each session by exact session_id with zero cross-talk.
    mcp.call(
        "clipboard",
        json!({"session": sid1, "action": "write", "text": "alpha-secret"}),
    );
    mcp.call(
        "clipboard",
        json!({"session": sid2, "action": "write", "text": "beta-secret"}),
    );
    let (c1, _) = mcp.call("clipboard", json!({"session": sid1, "action": "read"}));
    let (c2, _) = mcp.call("clipboard", json!({"session": sid2, "action": "read"}));
    let (c3, _) = mcp.call("clipboard", json!({"session": sid3, "action": "read"}));
    assert_eq!(c1["text"], "alpha-secret");
    assert_eq!(c2["text"], "beta-secret");
    assert_eq!(c3["text"], "");

    // Stop session 1 via CLI `unbox stop <sid1>` and verify sessions 2 & 3 stay alive!
    let cli_stop = run_unbox(&base, &["stop", &sid1]);
    assert_eq!(cli_stop["stopped"], true);
    assert_eq!(cli_stop["session_id"], sid1);

    let (st2_alive, _) = mcp.call("session", json!({"action": "status", "session": sid2}));
    assert_eq!(st2_alive["running"], true);

    let (stop2, _) = mcp.call("session", json!({"action": "stop", "session": sid2}));
    assert_eq!(stop2["stopped"], true);

    // With only agent-gamma left, omitting `session` works unambiguously again.
    let (stop3, _) = mcp.call("session", json!({"action": "stop"}));
    assert_eq!(stop3["stopped"], true);
}

#[test]
fn concurrent_cow_exec_avoids_ebusy_and_preserves_host_isolation() {
    use std::time::{Duration, Instant};

    let base = temp_dir("unbox-e2e-cow-conc");
    let _guard = SessionGuard { base: base.clone() };
    let host_cow = temp_dir("unbox-host-cow-conc");
    let _cow_guard = TempDirGuard(host_cow.clone());
    fs::write(host_cow.join("host.txt"), "host-untouched").unwrap();

    run_unbox(&base, &["start", "--cow", host_cow.to_str().unwrap()]);

    // 1. Seed shared session CoW upperdir with a sequential exec.
    let seed = run_unbox(
        &base,
        &[
            "exec",
            &format!("echo from-sequential > {}/seq.txt", host_cow.display()),
        ],
    );
    assert_eq!(seed["ok"], true, "seed exec failed: {seed}");

    // 2. Launch a background process that holds the --cow overlayfs mount active
    //    and signals readiness via /sandbox/out/bg-ready.txt.
    let bg_cmd = format!(
        "echo bg-active > {}/bg.txt && echo ready > /sandbox/out/bg-ready.txt && sleep 15",
        host_cow.display()
    );
    let bg = run_unbox(&base, &["exec", "--bg", "--wait-window-ms", "0", &bg_cmd]);
    assert_eq!(bg["ok"], true, "bg exec launch failed: {bg}");

    let ready_file = base.join("out").join("bg-ready.txt");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !ready_file.is_file() {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        ready_file.is_file(),
        "background sandbox process did not become ready with active --cow mount"
    );

    // 3. Run a second exec concurrently while the background process holds the
    //    --cow overlayfs mount; must succeed with zero EBUSY and still enforce
    //    Landlock/seccomp isolation.
    let conc_cmd = format!(
        "cat {d}/host.txt && echo concurrent-ok > {d}/conc.txt && cat {d}/conc.txt && \
         (touch /usr/unbox-ro-check 2>/dev/null; echo USR_RO=$?) && \
         (unshare --user true 2>/dev/null; echo UNSHARE=$?)",
        d = host_cow.display()
    );
    let conc = run_unbox(&base, &["exec", &conc_cmd]);
    assert_eq!(
        conc["ok"], true,
        "concurrent --cow exec failed (possible EBUSY): {conc}"
    );
    let stdout = conc["stdout"].as_str().unwrap();
    let stderr = conc["stderr"].as_str().unwrap();
    assert!(
        !stderr.contains("Device or resource busy"),
        "unexpected EBUSY in stderr: {stderr}"
    );
    assert!(stdout.contains("host-untouched"), "stdout: {stdout}");
    assert!(stdout.contains("concurrent-ok"), "stdout: {stdout}");
    assert!(!stdout.contains("USR_RO=0"), "stdout: {stdout}");
    assert!(!stdout.contains("UNSHARE=0"), "stdout: {stdout}");

    // 4. Verify host directory was never modified by any sequential, background,
    //    or concurrent sandbox launch.
    assert_eq!(
        fs::read_to_string(host_cow.join("host.txt")).unwrap(),
        "host-untouched"
    );
    assert!(!host_cow.join("seq.txt").exists());
    assert!(!host_cow.join("bg.txt").exists());
    assert!(!host_cow.join("conc.txt").exists());

    run_unbox(&base, &["stop"]);
}

#[test]
fn mcp_relative_pointer_move_and_batch_misplaced_key_validation() {
    let base = temp_dir("unbox-e2e-rel-batch");
    let _guard = SessionGuard { base: base.clone() };
    let mut mcp = McpClient::spawn(&base);

    let (started, _) = mcp.call("session", json!({"action": "start", "res": "800x600"}));
    assert_eq!(started["running"], true);
    for key in ["shots_dir", "out_dir", "in_dir"] {
        let dir = Path::new(
            started[key]
                .as_str()
                .unwrap_or_else(|| panic!("missing {key} in session start: {started}")),
        );
        assert!(dir.is_dir(), "{key} is not a directory: {}", dir.display());
        assert!(
            dir.starts_with(started["base"].as_str().unwrap()),
            "{key} should live under base: {}",
            dir.display()
        );
    }

    // Move to known absolute coordinates, then apply multi-step relative delta.
    mcp.call(
        "click",
        json!({"action": "move", "x": 100, "y": 120, "hover_ms": 0}),
    );
    let (rel, _) = mcp.call(
        "click",
        json!({"action": "move", "dx": 45, "dy": -20, "steps": 5, "duration_ms": 40}),
    );
    assert_eq!(rel["ok"], true);
    assert_eq!(rel["relative"], true);
    assert_eq!(rel["dx"], 45);
    assert_eq!(rel["dy"], -20);
    assert_eq!(rel["steps"], 5);
    assert_eq!(rel["x"], 145);
    assert_eq!(rel["y"], 100);

    // Relative move + click in a single call with pace='slow', wait_ms, and scaled thumbnail + grid.
    let (rel_click, rel_click_img) = mcp.call(
        "click",
        json!({
            "action": "click",
            "dx": -25,
            "dy": 15,
            "pace": "slow",
            "wait_ms": 30,
            "after": "thumbnail",
            "grid": 100
        }),
    );
    assert_eq!(rel_click["ok"], true);
    assert_eq!(rel_click["relative"], true);
    assert_eq!(rel_click["steps"], 2);
    assert_eq!(rel_click["button"], 1);
    assert_eq!(rel_click["x"], 120);
    assert_eq!(rel_click["y"], 115);
    assert_eq!(rel_click["shot_width"], 400);
    assert_eq!(rel_click["shot_height"], 300);
    assert_eq!(
        rel_click_img.expect("thumbnail image attached")["mimeType"],
        "image/jpeg"
    );

    // Wait with fused after='thumbnail' and screen-aligned grid in one round trip.
    let (waited, waited_img) = mcp.call(
        "wait",
        json!({"kind": "time", "ms": 20, "after": "thumbnail", "grid": 100}),
    );
    assert_eq!(waited["ok"], true);
    assert_eq!(waited["shot_width"], 400);
    assert_eq!(waited["shot_height"], 300);
    assert!(Path::new(waited["shot_path"].as_str().unwrap()).is_file());
    assert_eq!(
        waited_img.expect("wait image attached")["mimeType"],
        "image/jpeg"
    );

    // Screenshot supports grid and mark at non-1.0 scale.
    let (scaled_shot, scaled_img) = mcp.call(
        "screenshot",
        json!({"scale": 0.5, "grid": 100, "mark": [100, 100], "quality": 70}),
    );
    assert_eq!(scaled_shot["width"], 400);
    assert_eq!(scaled_shot["height"], 300);
    assert!(scaled_img.is_some());

    // Misplaced tool parameters on a batch step fail fast with invalid_args:.
    let bad_batch = mcp.rpc(
        "tools/call",
        json!({
            "name": "batch",
            "arguments": {
                "steps": [
                    {"tool": "click", "action": "move", "x": 50, "y": 60}
                ]
            }
        }),
    );
    assert_eq!(bad_batch["result"]["isError"], true);
    let msg = bad_batch["result"]["content"][0]["text"].as_str().unwrap();
    assert!(msg.starts_with("invalid_args:"), "got: {msg}");
    assert!(msg.contains("step 0") && msg.contains("action") && msg.contains("\"args\": {...}"));

    // Relative drag, explicit button down/up, single-key hold_ms, and redacted text_file.
    let (rel_drag, _) = mcp.call(
        "click",
        json!({"action": "drag", "dx": 30, "dy": -10, "steps": 4, "duration_ms": 40}),
    );
    assert_eq!(rel_drag["ok"], true);
    assert_eq!(rel_drag["relative"], true);
    assert_eq!(rel_drag["dx"], 30);
    assert_eq!(rel_drag["dy"], -10);

    let (btn_down, _) = mcp.call("click", json!({"action": "down", "button": 1}));
    assert_eq!(btn_down["ok"], true);
    assert_eq!(btn_down["state"], "down");
    let (btn_up, _) = mcp.call("click", json!({"action": "up", "button": 1}));
    assert_eq!(btn_up["ok"], true);
    assert_eq!(btn_up["state"], "up");

    let (held_key, _) = mcp.call("type", json!({"action": "key", "key": "w", "hold_ms": 60}));
    assert_eq!(held_key["ok"], true);
    assert_eq!(held_key["hold_ms"], 60);

    // Stage a secret file in /sandbox/in and type it via text_file; verify response is redacted.
    mcp.call(
        "files",
        json!({"action": "put", "name": "cred.txt", "text": "s3cr3t-pass\n", "overwrite": true}),
    );
    let staged_host_path = PathBuf::from(started["base"].as_str().unwrap())
        .join("in")
        .join("cred.txt");
    let (typed_file, _) = mcp.call(
        "type",
        json!({"action": "type", "text_file": staged_host_path.to_str().unwrap()}),
    );
    assert_eq!(typed_file["ok"], true);
    assert_eq!(typed_file["typed_file"], true);
    assert_eq!(typed_file["chars"], 11);
    assert_eq!(typed_file["method"], "keys");
    assert!(!typed_file.to_string().contains("s3cr3t-pass"));

    // after='region_crop' returns a 1:1 cropped JPEG of region even when unchanged.
    let (rc_click, rc_click_img) = mcp.call(
        "click",
        json!({
            "action": "click",
            "region": [100, 80, 200, 120],
            "after": "region_crop"
        }),
    );
    assert_eq!(rc_click["ok"], true);
    assert_eq!(rc_click["changed"], false);
    assert_eq!(rc_click["shot_width"], 200);
    assert_eq!(rc_click["shot_height"], 120);
    assert_eq!(rc_click["crop_rect"], json!([100, 80, 200, 120]));
    assert_eq!(
        rc_click_img.expect("region_crop image attached")["mimeType"],
        "image/jpeg"
    );

    let (rc_wait, rc_wait_img) = mcp.call(
        "wait",
        json!({
            "kind": "time",
            "ms": 20,
            "region": [50, 60, 160, 90],
            "after": "region_crop",
            "grid": 50
        }),
    );
    assert_eq!(rc_wait["ok"], true);
    assert_eq!(rc_wait["shot_width"], 160);
    assert_eq!(rc_wait["shot_height"], 90);
    assert_eq!(rc_wait["crop_rect"], json!([50, 60, 160, 90]));
    assert_eq!(
        rc_wait_img.expect("wait region_crop image attached")["mimeType"],
        "image/jpeg"
    );

    // after='region_crop' without region fails fast with invalid_args:.
    for (tool, args) in [
        ("click", json!({"action": "click", "after": "region_crop"})),
        ("wait", json!({"kind": "time", "after": "region_crop"})),
    ] {
        let bad = mcp.rpc("tools/call", json!({"name": tool, "arguments": args}));
        assert_eq!(bad["result"]["isError"], true);
        let msg = bad["result"]["content"][0]["text"].as_str().unwrap();
        assert!(msg.starts_with("invalid_args:"), "got: {msg}");
    }

    // wait kind='change' with min_change_pct times out cleanly with last observed %.
    let wait_timeout = mcp.rpc(
        "tools/call",
        json!({
            "name": "wait",
            "arguments": {
                "kind": "change",
                "region": [0, 0, 200, 200],
                "min_change_pct": 15.0,
                "timeout_ms": 120
            }
        }),
    );
    assert_eq!(wait_timeout["result"]["isError"], true);
    let wait_timeout_content = wait_timeout["result"]["content"].as_array().unwrap();
    assert_eq!(wait_timeout_content.len(), 1);
    let timeout_msg = wait_timeout_content[0]["text"].as_str().unwrap();
    assert!(timeout_msg.starts_with("timed_out:"), "got: {timeout_msg}");
    assert!(
        timeout_msg.contains("last observed: 0.00%"),
        "got: {timeout_msg}"
    );

    // wait timeout with after='thumbnail' attaches the settled capture and saved shot path.
    let wait_timeout_img = mcp.rpc(
        "tools/call",
        json!({
            "name": "wait",
            "arguments": {
                "kind": "change",
                "region": [0, 0, 200, 200],
                "min_change_pct": 15.0,
                "timeout_ms": 120,
                "after": "thumbnail",
                "grid": 100
            }
        }),
    );
    assert_eq!(wait_timeout_img["result"]["isError"], true);
    let wait_err_content = wait_timeout_img["result"]["content"].as_array().unwrap();
    let wait_err_msg = wait_err_content[0]["text"].as_str().unwrap();
    assert!(
        wait_err_msg.starts_with("timed_out:"),
        "got: {wait_err_msg}"
    );
    let wait_shot_path = wait_err_msg
        .split_once("(shot: ")
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .unwrap_or_else(|| panic!("missing shot path in: {wait_err_msg}"));
    assert!(
        Path::new(wait_shot_path).is_file(),
        "missing saved timeout shot: {wait_shot_path}"
    );
    assert_eq!(wait_err_content[1]["type"], "image");
    assert_eq!(wait_err_content[1]["mimeType"], "image/jpeg");

    // click expect_change failure with after='region_crop' attaches the crop and saved shot path.
    let no_change_img = mcp.rpc(
        "tools/call",
        json!({
            "name": "click",
            "arguments": {
                "action": "click",
                "expect_change": true,
                "settle_ms": 60,
                "region": [100, 80, 200, 120],
                "after": "region_crop"
            }
        }),
    );
    assert_eq!(no_change_img["result"]["isError"], true);
    let nc_content = no_change_img["result"]["content"].as_array().unwrap();
    let nc_msg = nc_content[0]["text"].as_str().unwrap();
    assert!(nc_msg.starts_with("no_change:"), "got: {nc_msg}");
    let nc_shot_path = nc_msg
        .split_once("(shot: ")
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .unwrap_or_else(|| panic!("missing shot path in: {nc_msg}"));
    assert!(
        Path::new(nc_shot_path).is_file(),
        "missing saved no_change shot: {nc_shot_path}"
    );
    assert_eq!(nc_content[1]["type"], "image");
    assert_eq!(nc_content[1]["mimeType"], "image/jpeg");

    // drag_path drags continuously across waypoints and leaves pointer at the final point.
    let (dp, _) = mcp.call(
        "click",
        json!({
            "action": "drag_path",
            "points": [[100, 120], [180, 140], [220, 200]],
            "duration_ms": 80
        }),
    );
    assert_eq!(dp["ok"], true);
    assert_eq!(dp["from"], json!([100, 120]));
    assert_eq!(dp["to"], json!([220, 200]));
    assert_eq!(dp["points"], 3);
    let (dp_status, _) = mcp.call("session", json!({"action": "status"}));
    assert_eq!(dp_status["pointer"], json!([220, 200]));

    // compact: true omits routine labeled click/wait/screenshot payloads while keeping trace & last_screenshot.
    let mut compact_steps = Vec::new();
    for i in 0..5 {
        compact_steps.push(json!({
            "label": format!("mv-{i}"),
            "tool": "click",
            "args": {"action": "move", "x": 20 + i * 10, "y": 40, "pace": "fast"}
        }));
        compact_steps.push(json!({
            "label": format!("wt-{i}"),
            "tool": "wait",
            "args": {"kind": "time", "ms": 5}
        }));
    }
    compact_steps.push(json!({
        "label": "final-shot",
        "tool": "screenshot",
        "args": {"format": "jpeg", "quality": 70}
    }));
    let (compact_batch, compact_img) = mcp.call("batch", json!({"steps": compact_steps}));
    assert_eq!(compact_batch["ok"], true);
    assert_eq!(compact_batch["steps"].as_array().unwrap().len(), 0);
    let compact_trace = compact_batch["trace"].as_array().unwrap();
    assert_eq!(compact_trace.len(), 11);
    assert!(compact_trace[0].as_str().unwrap().contains("mv-0"));
    assert!(Path::new(compact_batch["last_screenshot"]["path"].as_str().unwrap()).is_file());
    assert!(compact_img.is_some());

    mcp.call("session", json!({"action": "stop"}));
}

#[test]
fn headless_start_succeeds_without_xdg_runtime_dir() {
    let base = temp_dir("unbox-e2e-no-xdg");
    let _guard = SessionGuard { base: base.clone() };

    let out = Command::new(bin())
        .env_remove("XDG_RUNTIME_DIR")
        .args([
            "--base",
            base.to_str().unwrap(),
            "start",
            "--res",
            "640x480",
        ])
        .output()
        .expect("run unbox start without XDG_RUNTIME_DIR");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "unbox start failed without XDG_RUNTIME_DIR:\nstdout: {stdout}\nstderr: {stderr}"
    );

    let stop = Command::new(bin())
        .env_remove("XDG_RUNTIME_DIR")
        .args(["--base", base.to_str().unwrap(), "stop"])
        .output()
        .expect("run unbox stop without XDG_RUNTIME_DIR");
    assert!(stop.status.success());
}

#[test]
fn xwayland_isolated_x11_window_render_input_and_cleanup() {
    let has_xwayland = std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|dir| dir.join("Xwayland").is_file()));
    if !has_xwayland {
        eprintln!("skipping xwayland e2e: Xwayland binary not installed");
        return;
    }
    let has_zenity = Path::new("/usr/bin/zenity").is_file();
    if !has_zenity {
        eprintln!("skipping xwayland e2e: zenity not installed");
        return;
    }

    let base = temp_dir("unbox-e2e-xwayland");
    let _guard = SessionGuard { base: base.clone() };
    let mut mcp = McpClient::spawn(&base);

    let (started, _) = mcp.call(
        "session",
        json!({"action": "start", "res": "800x600", "xwayland": true}),
    );
    assert_eq!(started["running"], true);
    let xwl_display = started["xwayland"]
        .as_str()
        .expect("expected xwayland display string in status")
        .to_string();
    assert!(xwl_display.starts_with(':'), "got: {xwl_display}");
    let display_num = xwl_display.trim_start_matches(':');
    let host_sock = PathBuf::from(format!("/tmp/.X11-unix/X{display_num}"));
    assert!(host_sock.exists(), "Xwayland socket should exist on host");

    // Verify sandbox sees ONLY our isolated X11 socket and matching DISPLAY.
    let (env_check, _) = mcp.call(
        "exec",
        json!({"command": "printf '%s|%s' \"$DISPLAY\" \"$(ls /tmp/.X11-unix | tr '\\n' ',')\""}),
    );
    assert_eq!(env_check["ok"], true);
    assert_eq!(
        env_check["stdout"].as_str().unwrap(),
        format!("{xwl_display}|X{display_num},")
    );

    // Launch a GUI app forced strictly onto X11 (WAYLAND_DISPLAY unset, GDK_BACKEND=x11).
    let launch_cmd = "env -u WAYLAND_DISPLAY GDK_BACKEND=x11 zenity --entry --title=unbox-x11-test --text=Type > /sandbox/out/x11-typed.txt";
    let (launched, _) = mcp.call(
        "exec",
        json!({"command": launch_cmd, "background": true, "wait_window_ms": 8000}),
    );
    assert_eq!(launched["ok"], true, "launch failed: {launched}");
    let win = &launched["window"];
    assert!(
        win["width"].as_u64().unwrap_or(0) > 0 && win["height"].as_u64().unwrap_or(0) > 0,
        "expected non-zero X11 window geometry, got full launch response: {launched}"
    );
    let win_id = win["id"].as_u64().unwrap();

    // Resize, maximize, and capture a real X11 framebuffer screenshot.
    let (resized, _) = mcp.call(
        "windows",
        json!({"action": "resize", "window": win_id, "width": 600, "height": 400}),
    );
    assert_eq!(resized["ok"], true);
    let (maxed, _) = mcp.call("windows", json!({"action": "maximize", "window": win_id}));
    assert_eq!(maxed["ok"], true);

    let (shot, shot_img) = mcp.call("screenshot", json!({"format": "png"}));
    assert_eq!(shot["width"], 800);
    assert_eq!(shot["height"], 600);
    assert!(shot_img.is_some());

    // Type text + Enter into the focused X11 window and verify the X11 app received it.
    mcp.call(
        "type",
        json!({"action": "type", "text": "hello-x11", "method": "keys"}),
    );
    mcp.call("type", json!({"action": "key", "key": "Return"}));
    mcp.call(
        "wait",
        json!({"kind": "window_gone", "window": win_id, "timeout_ms": 5000}),
    );

    let out_file = PathBuf::from(started["base"].as_str().unwrap())
        .join("out")
        .join("x11-typed.txt");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut typed = String::new();
    while std::time::Instant::now() < deadline {
        if let Ok(contents) = fs::read_to_string(&out_file)
            && !contents.trim().is_empty()
        {
            typed = contents;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert_eq!(
        typed.trim(),
        "hello-x11",
        "X11 window did not receive typed keyboard input"
    );

    // Stop the session and verify Xwayland socket cleanup.
    mcp.call("session", json!({"action": "stop"}));

    // Verify Xwayland socket is cleaned up on stop.
    let clean_deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < clean_deadline && host_sock.exists() {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(
        !host_sock.exists(),
        "Xwayland socket {} was not cleaned up after session stop",
        host_sock.display()
    );
}

#[test]
fn benchmark_audit_ergonomics_coordinates_and_validation_e2e() {
    let base = temp_dir("unbox-e2e-audit");
    let _guard = SessionGuard { base: base.clone() };
    let mut mcp = McpClient::spawn(&base);

    let (started, _) = mcp.call("session", json!({"action": "start", "res": "800x600"}));
    assert_eq!(started["running"], true);

    // 1. Unknown key rejection + from_x/from_y hint on click.
    let from_err = mcp.rpc(
        "tools/call",
        json!({
            "name": "click",
            "arguments": {"action": "drag", "from_x": 10, "from_y": 20, "to_x": 80, "to_y": 90}
        }),
    );
    assert_eq!(from_err["result"]["isError"], true);
    let from_msg = from_err["result"]["content"][0]["text"].as_str().unwrap();
    assert!(from_msg.starts_with("invalid_args:") && from_msg.contains("x/y"));

    let typo_err = mcp.rpc(
        "tools/call",
        json!({"name": "screenshot", "arguments": {"bogus_flag": true}}),
    );
    assert_eq!(typo_err["result"]["isError"], true);
    assert!(
        typo_err["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("unknown argument key")
    );

    // 2. Screenshot region + screen-absolute sample & mark + >32 sample points + float rounding.
    let sample_pts: Vec<Value> = (0..64)
        .map(|i| json!([100.4 + i as f64 * 2.0, 200.6]))
        .collect();
    let (reg_shot, reg_img) = mcp.call(
        "screenshot",
        json!({
            "region": [100.0, 150.0, 200.0, 120.0],
            "sample": sample_pts,
            "mark": [150.5, 210.4],
            "grid": 20
        }),
    );
    assert!(reg_img.is_some());
    let samples = reg_shot["samples"].as_array().unwrap();
    assert_eq!(samples.len(), 64);
    assert_eq!(samples[0]["x"], 100);
    assert_eq!(samples[0]["y"], 201);

    // Screen-absolute sample outside screen framebuffer fails cleanly.
    let oob_sample = mcp.rpc(
        "tools/call",
        json!({
            "name": "screenshot",
            "arguments": {"region": [100, 100, 100, 100], "sample": [[900, 100]], "no_image": true}
        }),
    );
    assert_eq!(oob_sample["result"]["isError"], true);

    // 3. 1-point drag_path acts as a click/dab with rounded float coordinates.
    let (dab, _) = mcp.call(
        "click",
        json!({"action": "drag_path", "points": [[123.6, 234.2]]}),
    );
    assert_eq!(dab["ok"], true);
    assert_eq!(dab["points"], 1);
    assert_eq!(dab["from"], json!([124, 234]));
    assert_eq!(dab["to"], json!([124, 234]));

    // 4. Hotkey + modified click followed immediately by drag in batch leaves 0 modifiers stuck.
    let (mod_batch, _) = mcp.call(
        "batch",
        json!({
            "compact": false,
            "step_delay_ms": 0,
            "steps": [
                {"tool": "type", "args": {"action": "hotkey", "combo": "shift+u", "pace": "fast"}},
                {"tool": "type", "args": {"action": "hotkey", "combo": "ctrl+shift+n", "pace": "fast"}},
                {"tool": "click", "args": {"x": 200, "y": 200, "modifiers": ["shift", "shift"], "pace": "fast"}},
                {"tool": "click", "args": {"action": "drag", "x": 200, "y": 200, "to_x": 300, "to_y": 250, "duration_ms": 30, "pace": "fast"}},
                {"tool": "type", "args": {"action": "release"}}
            ]
        }),
    );
    assert_eq!(mod_batch["ok"], true);
    assert_eq!(mod_batch["steps"][4]["result"]["released"], 0);

    // 5. Type form-fill ergonomics (focus_click, clear, submit) and min_change_pct on click/type.
    let (typed, _) = mcp.call(
        "type",
        json!({
            "text": "abc",
            "x": 140.4,
            "y": 160.6,
            "focus_click": true,
            "clear": true,
            "submit": true,
            "pace": "fast"
        }),
    );
    assert_eq!(typed["ok"], true);
    assert_eq!(typed["focus_clicked"], 1);
    assert_eq!(typed["cleared"], true);
    assert_eq!(typed["submitted"], true);

    let no_chg = mcp.rpc(
        "tools/call",
        json!({
            "name": "click",
            "arguments": {"x": 100, "y": 100, "expect_change": true, "min_change_pct": 5.0, "settle_ms": 40}
        }),
    );
    assert_eq!(no_chg["result"]["isError"], true);
    let no_chg_msg = no_chg["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        no_chg_msg.starts_with("no_change:") && no_chg_msg.contains("5.00%"),
        "got: {no_chg_msg}"
    );

    // 6. Batch error polish (>500 expanded count + nested tool='batch' hint).
    let over_batch = mcp.rpc(
        "tools/call",
        json!({
            "name": "batch",
            "arguments": {
                "steps": [{
                    "repeat": 612,
                    "steps": [{"tool": "wait", "args": {"kind": "time", "ms": 1}}]
                }]
            }
        }),
    );
    assert_eq!(over_batch["result"]["isError"], true);
    assert_eq!(
        over_batch["result"]["content"][0]["text"].as_str().unwrap(),
        "invalid_args: batch expanded to 612 steps; max is 500"
    );

    let nested_batch = mcp.rpc(
        "tools/call",
        json!({
            "name": "batch",
            "arguments": {
                "steps": [{"tool": "batch", "args": {"steps": []}}]
            }
        }),
    );
    assert_eq!(nested_batch["result"]["isError"], true);
    assert!(
        nested_batch["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("for loops, use a repeat block with repeat + steps and no tool/args")
    );

    mcp.call("session", json!({"action": "stop"}));
}

#[test]
fn complete_clipboard_batch_after_regions_find_color_and_human_control_e2e() {
    use base64::Engine as _;
    use std::time::{Duration, Instant};
    use unbox_compositor::session;
    use unbox_compositor::watch::WatchClient;
    use unbox_core::{
        AfterAction, DaemonRequest, DaemonResponse, HumanControlAction, WatchControl, WatchInput,
        WatchMessage,
    };

    let base = temp_dir("unbox-e2e-full-suite");
    let _guard = SessionGuard { base: base.clone() };
    let mut mcp = McpClient::spawn(&base);

    let (started, _) = mcp.call("session", json!({"action": "start", "res": "800x600"}));
    assert_eq!(started["running"], true);
    let sid = started["session_id"].as_str().unwrap().to_string();
    let ctl_sock = base.join(&sid).join("ctl.sock");

    // 1. Complete MIME-aware clipboard: HTML + text, mimes, PNG via file, inline image read,
    // save_name export, clear, and memory cap.
    let (cw, _) = mcp.call(
        "clipboard",
        json!({
            "action": "write",
            "text": "hello plain",
            "html": "<b>hello html</b>"
        }),
    );
    assert_eq!(cw["ok"], true);
    let mimes_arr = cw["mimes"].as_array().unwrap();
    assert!(mimes_arr.iter().any(|m| m == "text/html"));
    assert!(mimes_arr.iter().any(|m| m == "text/plain;charset=utf-8"));

    let (cm, _) = mcp.call("clipboard", json!({"action": "mimes"}));
    assert_eq!(cm["owner"], "compositor");
    let (cr_html, _) = mcp.call("clipboard", json!({"action": "read", "mime": "text/html"}));
    assert_eq!(cr_html["text"], "<b>hello html</b>");
    let (cr_plain, _) = mcp.call("clipboard", json!({"action": "read"}));
    assert_eq!(cr_plain["text"], "hello plain");

    // Take a real PNG screenshot and round-trip it through clipboard via file -> inline image + save_name.
    let (snap, _) = mcp.call("screenshot", json!({"save_name": "clip-src.png"}));
    assert_eq!(snap["format"], "png");
    let orig_png = fs::read(snap["path"].as_str().unwrap()).unwrap();

    let (cw_png, _) = mcp.call(
        "clipboard",
        json!({"action": "write", "file": "clip-src.png", "dir": "shots"}),
    );
    assert_eq!(cw_png["ok"], true);
    assert!(
        cw_png["mimes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "image/png")
    );

    let (cr_png, cr_png_img) = mcp.call("clipboard", json!({"action": "read"}));
    assert_eq!(cr_png["mime"], "image/png");
    let attached_img = cr_png_img.expect("inline image attached for image/png clipboard");
    assert_eq!(attached_img["mimeType"], "image/png");
    let decoded_inline = base64::engine::general_purpose::STANDARD
        .decode(attached_img["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(decoded_inline, orig_png);

    let (cr_saved, _) = mcp.call(
        "clipboard",
        json!({"action": "read", "save_name": "clip-out.png"}),
    );
    let saved_png = fs::read(cr_saved["path"].as_str().unwrap()).unwrap();
    assert_eq!(saved_png, orig_png);

    let (cleared, _) = mcp.call("clipboard", json!({"action": "clear"}));
    assert_eq!(cleared["cleared"], true);
    let (cm_after, _) = mcp.call("clipboard", json!({"action": "mimes"}));
    assert_eq!(cm_after["owner"], "empty");
    assert!(cm_after["mimes"].as_array().unwrap().is_empty());

    // 2. Batch top-level `after` + `grid` on both completion AND mid-batch failure.
    let (b_ok, b_ok_img) = mcp.call(
        "batch",
        json!({
            "after": "thumbnail",
            "grid": 100,
            "steps": [
                {"tool": "click", "args": {"action": "move", "x": 150, "y": 150}}
            ]
        }),
    );
    assert_eq!(b_ok["ok"], true);
    assert!(Path::new(b_ok["shot_path"].as_str().unwrap()).is_file());
    assert_eq!(
        b_ok_img.expect("batch after thumbnail")["mimeType"],
        "image/jpeg"
    );

    let b_fail = mcp.rpc(
        "tools/call",
        json!({
            "name": "batch",
            "arguments": {
                "after": "thumbnail",
                "grid": 100,
                "steps": [
                    {"label": "bad-color", "tool": "assert", "args": {"kind": "pixel_equals", "x": 10, "y": 10, "hex": "#FF00FF", "tolerance": 0}}
                ]
            }
        }),
    );
    assert_eq!(b_fail["result"]["isError"], true);
    let fail_content = b_fail["result"]["content"].as_array().unwrap();
    assert_eq!(
        fail_content.len(),
        2,
        "mid-batch error must attach failure screenshot"
    );
    assert_eq!(fail_content[1]["type"], "image");
    let fail_json: Value = serde_json::from_str(fail_content[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(fail_json["failed_step"], 0);
    assert!(Path::new(fail_json["shot_path"].as_str().unwrap()).is_file());

    // 3. Screenshot multi-region contact sheet + pure-Rust find_color.
    let (multi, multi_img) = mcp.call(
        "screenshot",
        json!({
            "regions": [[0, 0, 200, 150], [400, 300, 220, 160]],
            "format": "png",
            "grid": 50
        }),
    );
    assert_eq!(multi["frame"], "regions");
    let reg_metas = multi["regions"].as_array().unwrap();
    assert_eq!(reg_metas.len(), 2);
    assert_eq!(reg_metas[0]["rect"], json!([0, 0, 200, 150]));
    assert_eq!(reg_metas[1]["rect"], json!([400, 300, 220, 160]));
    assert_eq!(
        multi_img.expect("contact sheet PNG")["mimeType"],
        "image/png"
    );

    // Probe actual background pixel hex, then find_color with no_image=true.
    let (sample_meta, _) = mcp.call(
        "screenshot",
        json!({"sample": [[40, 40]], "no_image": true}),
    );
    let bg_hex = sample_meta["samples"][0]["hex"]
        .as_str()
        .unwrap()
        .to_string();
    let (found_color, found_img) = mcp.call(
        "screenshot",
        json!({
            "region": [20, 20, 100, 80],
            "find_color": {"hex": bg_hex, "tolerance": 4},
            "no_image": true
        }),
    );
    assert!(found_img.is_none());
    assert_eq!(found_color["color_match"]["found"], true);
    assert_eq!(found_color["color_match"]["count"], 8000);
    assert_eq!(found_color["color_match"]["bbox"], json!([20, 20, 100, 80]));

    // 4. Interactive `unbox watch` [CONTROL] input forwarding + `request_human` pause/resume.
    let mut watcher = WatchClient::connect(&ctl_sock, 30, 800, 600, 75).expect("watch connect");
    watcher
        .send_control(&WatchControl {
            input: Some(WatchInput::PointerMove { x: 333, y: 222 }),
            ..Default::default()
        })
        .unwrap();

    // Poll until daemon processes the watch pointer move.
    let move_deadline = Instant::now() + Duration::from_secs(2);
    let mut moved = false;
    while Instant::now() < move_deadline {
        let (st, _) = mcp.call("session", json!({"action": "status"}));
        if st["pointer"] == json!([333, 222]) {
            moved = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        moved,
        "watch CONTROL PointerMove did not move daemon pointer"
    );

    // Verify interactive drag + relative motion + Copy/Cut/Paste combo over WatchClient.
    for input in [
        WatchInput::PointerMove { x: 120, y: 110 },
        WatchInput::PointerButton {
            button: 1,
            pressed: true,
        },
        WatchInput::PointerMove { x: 260, y: 190 },
        WatchInput::PointerButton {
            button: 1,
            pressed: false,
        },
        WatchInput::PointerRelative {
            dx: 15.0,
            dy: -10.0,
        },
        WatchInput::Combo {
            combo: "ctrl+c".into(),
        },
    ] {
        watcher
            .send_control(&WatchControl {
                input: Some(input),
                ..Default::default()
            })
            .unwrap();
    }
    let drag_deadline = Instant::now() + Duration::from_secs(2);
    let mut dragged = false;
    while Instant::now() < drag_deadline {
        let (st, _) = mcp.call("session", json!({"action": "status"}));
        if st["pointer"] == json!([275, 180]) {
            dragged = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        dragged,
        "watch CONTROL drag + relative move did not reach expected [275, 180]"
    );

    // Start `RequestHuman` from a worker thread and resume it via `WatchClient`.
    let base_for_human = base.clone();
    let human_handle = std::thread::spawn(move || {
        session::send(
            &base_for_human,
            &DaemonRequest::RequestHuman {
                reason: "Solve test gate".into(),
                timeout_ms: 15_000,
                after: AfterAction::Thumbnail,
                grid: 100,
            },
        )
        .expect("request_human rpc")
    });

    // Wait for watcher to receive HumanRequest { active: true }.
    let hr_deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_banner = false;
    while Instant::now() < hr_deadline {
        for msg in watcher.drain_messages().unwrap_or_default() {
            if let WatchMessage::HumanRequest {
                active: true,
                reason,
                ..
            } = msg
                && reason.as_deref() == Some("Solve test gate")
            {
                saw_banner = true;
                break;
            }
        }
        if saw_banner {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        saw_banner,
        "watcher did not receive HumanRequest active=true"
    );

    // Click Resume from watcher -> RequestHuman unblocks cleanly with after thumbnail!
    watcher
        .send_control(&WatchControl {
            human_action: Some(HumanControlAction::Resume),
            ..Default::default()
        })
        .unwrap();

    let hr_resp = human_handle.join().expect("human thread join");
    match hr_resp {
        DaemonResponse::Batch {
            data,
            image_base64,
            mime,
        } => {
            assert_eq!(data["ok"], true);
            assert_eq!(data["status"], "resumed");
            assert!(image_base64.is_some());
            assert_eq!(mime.as_deref(), Some("image/jpeg"));
        }
        other => panic!("expected Batch response from RequestHuman, got {other:?}"),
    }

    // 5. Manual [CONTROL] lockout: mutating agent calls pause while human holds CONTROL,
    // skip the stale action on release, and return human_in_control with a fresh screenshot.
    watcher
        .send_control(&WatchControl {
            control_active: Some(true),
            ..Default::default()
        })
        .unwrap();
    let ctrl_deadline = Instant::now() + Duration::from_secs(2);
    let mut locked_out = false;
    while Instant::now() < ctrl_deadline {
        let (st, _) = mcp.call("session", json!({"action": "status"}));
        if st["human_control"] == true {
            locked_out = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(locked_out, "status did not report human_control=true");

    // Fire a mutating agent move while human holds CONTROL.
    let base_for_agent = base.clone();
    let agent_handle = std::thread::spawn(move || {
        session::send(
            &base_for_agent,
            &DaemonRequest::Pointer {
                action: unbox_core::PointerOp::Move,
                x: Some(50),
                y: Some(50),
                dx: None,
                dy: None,
                steps: None,
                to_x: None,
                to_y: None,
                points: Vec::new(),
                window_id: None,
                window_query: None,
                button: 1,
                count: 1,
                hover_ms: Some(0),
                hold_ms: None,
                duration_ms: None,
                scroll_dx: 0,
                scroll_dy: 0,
                modifiers: Vec::new(),
                pace: unbox_core::InputPace::Fast,
                region: None,
                check_change: false,
                expect_change: false,
                min_change_pct: None,
                settle_ms: 50,
                wait_ms: 0,
                after: AfterAction::None,
                crop_pad: 24,
                grid: 0,
            },
        )
        .expect("agent pointer rpc")
    });

    // Give agent RPC time to connect and enter the human_control pause queue,
    // verifying it remains blocked before moving the human pointer and releasing.
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        !agent_handle.is_finished(),
        "agent RPC should stay paused while human_control is active"
    );
    watcher
        .send_control(&WatchControl {
            input: Some(WatchInput::PointerMove { x: 444, y: 333 }),
            ..Default::default()
        })
        .unwrap();
    let human_move_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < human_move_deadline {
        let (st, _) = mcp.call("session", json!({"action": "status"}));
        if st["pointer"] == json!([444, 333]) {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        !agent_handle.is_finished(),
        "agent RPC must remain blocked until CONTROL is released"
    );
    // Release manual CONTROL -> agent unblocks with human_in_control + fresh screenshot,
    // and stale (50, 50) move is NOT executed.
    watcher
        .send_control(&WatchControl {
            control_active: Some(false),
            input: Some(WatchInput::ReleaseAll),
            ..Default::default()
        })
        .unwrap();

    let agent_resp = agent_handle.join().expect("agent thread join");
    match agent_resp {
        DaemonResponse::Err {
            code,
            image_base64,
            mime,
            ..
        } => {
            assert_eq!(code, "human_in_control");
            assert!(image_base64.is_some());
            assert_eq!(mime.as_deref(), Some("image/jpeg"));
        }
        other => panic!("expected human_in_control error with screenshot, got {other:?}"),
    }
    let (after_ctrl_st, _) = mcp.call("session", json!({"action": "status"}));
    assert_eq!(after_ctrl_st["pointer"], json!([444, 333]));

    drop(watcher);
    mcp.call("session", json!({"action": "stop"}));
}

#[test]
fn watch_shm_stream_reads_zero_copy_frames() {
    use std::time::{Duration, Instant};
    use unbox_compositor::watch::WatchClient;
    use unbox_core::WatchMessage;

    let base = temp_dir("unbox-e2e-watch-shm");
    let _guard = SessionGuard { base: base.clone() };
    let started = run_unbox(&base, &["start", "--res", "640x480"]);
    let sid = started["session_id"].as_str().unwrap().to_string();
    let ctl_sock = base.join(&sid).join("ctl.sock");

    let mut client =
        WatchClient::connect_with_shm(&ctl_sock, 30, 640, 480, 70, true).expect("connect_with_shm");
    let mut scratch = Vec::new();
    let mut saw_shm = false;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !saw_shm {
        for msg in client.drain_messages().expect("drain shm watch messages") {
            if let WatchMessage::ShmFrame {
                width,
                height,
                shm_path,
                slot_offset,
                byte_len,
                ..
            } = msg
            {
                let expected = (width as usize)
                    .checked_mul(height as usize)
                    .and_then(|px| px.checked_mul(4));
                assert_eq!(expected, Some(byte_len));
                assert!(
                    client.read_shm_frame(&shm_path, slot_offset, byte_len, &mut scratch),
                    "read_shm_frame failed for {shm_path}"
                );
                assert_eq!(scratch.len(), byte_len);
                saw_shm = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(saw_shm, "expected at least one ShmFrame over watch stream");
    run_unbox(&base, &["stop"]);
}

#[test]
fn cli_doctor_stop_all_and_flag_validation_regressions() {
    // 1. `unbox doctor` passes on this host.
    let doctor = Command::new(bin())
        .arg("doctor")
        .output()
        .expect("run unbox doctor");
    assert!(
        doctor.status.success(),
        "unbox doctor failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&doctor.stdout),
        String::from_utf8_lossy(&doctor.stderr)
    );

    // 2. Conflicting mount mode suffix on --ro / --cow is rejected.
    let bad_ro = Command::new(bin())
        .args(["start", "--ro", "/tmp/data:rw"])
        .output()
        .expect("run unbox start --ro /tmp/data:rw");
    assert!(!bad_ro.status.success());

    let bad_cow = Command::new(bin())
        .args(["start", "--cow", "/tmp/data:rw"])
        .output()
        .expect("run unbox start --cow /tmp/data:rw");
    assert!(!bad_cow.status.success());

    // 3. `--max-inline-bytes 0` is rejected cleanly.
    let bad_inline = Command::new(bin())
        .args(["mcp", "--max-inline-bytes", "0"])
        .output()
        .expect("run unbox mcp --max-inline-bytes 0");
    assert!(!bad_inline.status.success());

    // 4. `unbox stop ""` does not stop a live session; `unbox stop --all` stops all.
    let reg_dir = temp_dir("unbox-e2e-cli-reg");
    let default_base = temp_dir("unbox-e2e-cli-def");
    let _reg_guard = TempDirGuard(reg_dir.clone());
    let _def_guard = TempDirGuard(default_base.clone());
    let base_a = temp_dir("unbox-e2e-cli-a");
    let base_b = temp_dir("unbox-e2e-cli-b");
    let _ga = RegistrySessionGuard {
        base: base_a.clone(),
        reg_dir: reg_dir.clone(),
        default_base: default_base.clone(),
    };
    let _gb = RegistrySessionGuard {
        base: base_b.clone(),
        reg_dir: reg_dir.clone(),
        default_base: default_base.clone(),
    };

    for b in [&base_a, &base_b] {
        let out = Command::new(bin())
            .env("UNBOX_REGISTRY_DIR", &reg_dir)
            .env("UNBOX_BASE", &default_base)
            .args(["--base", b.to_str().unwrap(), "start", "--res", "640x480"])
            .output()
            .expect("start session");
        assert!(out.status.success());
    }

    let empty_stop = Command::new(bin())
        .env("UNBOX_REGISTRY_DIR", &reg_dir)
        .env("UNBOX_BASE", &default_base)
        .args(["stop", ""])
        .output()
        .expect("unbox stop empty selector");
    assert!(empty_stop.status.success());
    let empty_json: Value = serde_json::from_slice(&empty_stop.stdout).unwrap();
    assert_eq!(empty_json["stopped"], false);

    let stop_all = Command::new(bin())
        .env("UNBOX_REGISTRY_DIR", &reg_dir)
        .env("UNBOX_BASE", &default_base)
        .args(["stop", "--all"])
        .output()
        .expect("unbox stop --all");
    assert!(
        stop_all.status.success(),
        "unbox stop --all failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&stop_all.stdout),
        String::from_utf8_lossy(&stop_all.stderr)
    );
    let stop_all_json: Value = serde_json::from_slice(&stop_all.stdout).unwrap();
    assert_eq!(stop_all_json["stopped"], 2);
}

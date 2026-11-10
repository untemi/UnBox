use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn base() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("unbox-cli-{}-{nanos:x}", std::process::id()))
}

fn run(args: &[&str], base: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_unbox"))
        .args(args)
        .env("AGENT_SANDBOX_BASE", base)
        .output()
        .expect("run unbox")
}

fn json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).expect("valid JSON")
}

fn tool_available(name: &str, args: &[&str]) -> bool {
    Command::new(name)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn start(base: &Path, extra: &[&str]) -> Value {
    let mut args = vec!["start", "--res", "640x480"];
    args.extend_from_slice(extra);
    let output = run(&args, base);
    assert!(
        output.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    json(&output.stdout)
}

fn stop(base: &Path) {
    let _ = run(&["stop"], base);
    let _ = fs::remove_dir_all(base);
}

#[test]
fn status_without_session_is_false() {
    let base = base();
    let output = run(&["status"], &base);
    assert!(output.status.success());
    let value = json(&output.stdout);
    assert_eq!(value["running"], false);
    let _ = fs::remove_dir_all(base);
}

#[test]
fn grant_list_without_session_is_empty() {
    let base = base();
    let output = run(&["grant", "list"], &base);
    assert!(output.status.success());
    let value = json(&output.stdout);
    assert_eq!(value["grants"].as_array().unwrap().len(), 0);
    assert_eq!(value["requests"].as_array().unwrap().len(), 0);
    let _ = fs::remove_dir_all(base);
}

#[test]
fn stop_without_session_is_false() {
    let base = base();
    let output = run(&["stop"], &base);
    assert!(output.status.success());
    assert_eq!(json(&output.stdout)["stopped"], false);
    let _ = fs::remove_dir_all(base);
}

#[test]
fn exec_and_windows_without_session_fail_cleanly() {
    let base = base();
    let exec = run(&["exec", "true"], &base);
    assert!(!exec.status.success());
    let windows = run(&["windows"], &base);
    assert!(!windows.status.success());
    let _ = fs::remove_dir_all(base);
}

#[test]
fn mcp_lists_the_control_tools() {
    let base = base();
    let mut child = Command::new(env!("CARGO_BIN_EXE_unbox"))
        .arg("mcp")
        .env("AGENT_SANDBOX_BASE", &base)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("mcp");
    {
        use std::io::Write;
        let stdin = child.stdin.as_mut().expect("stdin");
        writeln!(
            stdin,
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}}"
        )
        .unwrap();
    }
    child.stdin.take();
    let output = child.wait_with_output().expect("mcp output");
    assert!(
        output.status.success(),
        "mcp failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response = json(output.stdout.split(|byte| *byte == b'\n').next().unwrap());
    let tools = response["result"]["tools"].as_array().expect("tools");
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    let mut expected = vec![
        "sandbox_status",
        "sandbox_start",
        "sandbox_attach",
        "sandbox_restart",
        "sandbox_stop",
        "sandbox_exec",
        "sandbox_log",
        "resolution",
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
    ];
    expected.sort_unstable();
    let mut actual = names.clone();
    actual.sort_unstable();
    assert_eq!(
        actual, expected,
        "MCP tool contract changed; update docs/MCP.md"
    );
    let _ = fs::remove_dir_all(base);
}

#[test]
fn start_status_stop_lifecycle() {
    if !tool_available("bwrap", &["--version"]) || !tool_available("sway", &["--version"]) {
        eprintln!("skipping: bwrap or sway is unavailable");
        return;
    }
    let base = base();
    let state = start(&base, &[]);
    assert_eq!(state["running"], true);
    let pid = state["pid"].as_u64().expect("pid");
    let state_path = base.join("session.json");
    let mode = fs::metadata(&state_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "state file must be 0600");

    let status = run(&["status"], &base);
    assert!(status.status.success());
    assert_eq!(json(&status.stdout)["running"], true);

    let second = run(&["start"], &base);
    assert!(!second.status.success(), "second start must fail");

    let stopped = run(&["stop"], &base);
    assert!(stopped.status.success());
    assert_eq!(json(&stopped.stdout)["stopped"], true);
    assert!(!state_path.exists());
    assert!(!Path::new(&format!("/proc/{pid}")).exists());
    let _ = fs::remove_dir_all(base);
}

#[test]
fn allow_32bit_is_persisted() {
    if !tool_available("bwrap", &["--version"]) || !tool_available("sway", &["--version"]) {
        eprintln!("skipping: bwrap or sway is unavailable");
        return;
    }
    let base = base();
    start(&base, &["--allow-32bit"]);
    let status = run(&["status"], &base);
    let value = json(&status.stdout);
    assert_eq!(value["allow_32bit"], true);
    stop(&base);
}

#[test]
fn exec_windows_and_screenshot() {
    for tool in ["bwrap", "sway", "foot"] {
        if !tool_available(tool, &["--version"]) {
            eprintln!("skipping: {tool} is unavailable");
            return;
        }
    }
    if !tool_available("grim", &["-v"]) {
        eprintln!("skipping: grim is unavailable");
        return;
    }
    if !tool_available("foot", &["--version"]) {
        eprintln!("skipping: foot is unavailable");
        return;
    }
    let base = base();
    start(&base, &[]);
    let exec = run(&["exec", "foot"], &base);
    assert!(
        exec.status.success(),
        "exec failed: {}",
        String::from_utf8_lossy(&exec.stderr)
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut found = false;
    while Instant::now() < deadline {
        let windows = run(&["windows"], &base);
        if windows.status.success() {
            let value = json(&windows.stdout);
            if value.as_array().is_some_and(|windows| !windows.is_empty()) {
                found = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(found, "foot did not produce a window");
    let shot = base.join("shot.png");
    let output = run(&["shot", "--format", "png", shot.to_str().unwrap()], &base);
    assert!(
        output.status.success(),
        "shot failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bytes = fs::read(&shot).expect("screenshot");
    assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    stop(&base);
}

#[test]
fn doctor_reports_host_checks() {
    let base = base();
    let output = run(&["doctor"], &base);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("approval dialog"), "doctor output: {text}");
    assert!(text.contains("seccomp"), "doctor output: {text}");
    let _ = fs::remove_dir_all(base);
}

#[test]
fn write_guards_block_code_paths_and_the_override_allows_them() {
    if !tool_available("bwrap", &["--version"]) || !tool_available("sway", &["--version"]) {
        eprintln!("skipping: bwrap or sway is unavailable");
        return;
    }
    let base = base();
    let source = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap()
        .join(format!(".unbox-guard-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&source);
    fs::create_dir_all(source.join(".git/hooks")).unwrap();
    fs::create_dir_all(source.join(".vscode")).unwrap();
    fs::create_dir_all(source.join(".idea")).unwrap();
    fs::write(source.join(".git/hooks/pre-commit"), "old\n").unwrap();
    fs::write(source.join(".git/config"), "old\n").unwrap();
    fs::write(source.join(".envrc"), "old\n").unwrap();
    fs::write(source.join(".vscode/tasks.json"), "old\n").unwrap();
    fs::write(source.join(".idea/workspace.xml"), "old\n").unwrap();

    let start = run(
        &[
            "start",
            "--res",
            "640x480",
            "--grant",
            &format!("{}:write", source.display()),
        ],
        &base,
    );
    assert!(
        start.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let state = json(&start.stdout);
    let out = Path::new(state["paths"]["out"].as_str().unwrap()).to_path_buf();
    let script = r#"
for path in .git/hooks/pre-commit .git/config .envrc .vscode/tasks.json .idea/workspace.xml; do
  if echo changed > "$1/$path" 2>/dev/null; then echo "WROTE $path" >> /tmp/out/guards; else echo "BLOCKED $path" >> /tmp/out/guards; fi
done
echo new > "$1/ordinary.txt"
echo done >> /tmp/out/guards
"#;
    fs::write(base.join("in/guards.sh"), script).unwrap();
    let exec = run(
        &["exec", "sh", "/tmp/in/guards.sh", source.to_str().unwrap()],
        &base,
    );
    assert!(exec.status.success());
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !out.join("guards").exists() {
        std::thread::sleep(Duration::from_millis(50));
    }
    let report = fs::read_to_string(out.join("guards")).unwrap();
    for path in [
        ".git/hooks/pre-commit",
        ".git/config",
        ".envrc",
        ".vscode/tasks.json",
        ".idea/workspace.xml",
    ] {
        assert!(
            report.contains(&format!("BLOCKED {path}")),
            "guards: {report}"
        );
    }
    assert_eq!(
        fs::read_to_string(source.join("ordinary.txt")).unwrap(),
        "new\n"
    );
    stop(&base);

    let start = run(
        &[
            "start",
            "--res",
            "640x480",
            "--no-write-guards",
            "--grant",
            &format!("{}:write", source.display()),
        ],
        &base,
    );
    assert!(
        start.status.success(),
        "override start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    fs::write(base.join("in/guards2.sh"), script).unwrap();
    let exec = run(
        &["exec", "sh", "/tmp/in/guards2.sh", source.to_str().unwrap()],
        &base,
    );
    assert!(exec.status.success());
    let out = Path::new(json(&start.stdout)["paths"]["out"].as_str().unwrap()).to_path_buf();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !out.join("guards").exists() {
        std::thread::sleep(Duration::from_millis(50));
    }
    let report = fs::read_to_string(out.join("guards")).unwrap();
    assert!(
        report.contains("WROTE .git/hooks/pre-commit"),
        "override report: {report}"
    );
    stop(&base);
    let _ = fs::remove_dir_all(&source);
}

#[test]
fn restart_preserves_grants_and_changes_flags() {
    if !tool_available("bwrap", &["--version"]) || !tool_available("sway", &["--version"]) {
        eprintln!("skipping: bwrap or sway is unavailable");
        return;
    }
    let base = base();
    let source = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap()
        .join(format!(".unbox-restart-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&source);
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("f.txt"), "restart-data\n").unwrap();
    let start = run(
        &[
            "start",
            "--res",
            "640x480",
            "--grant",
            &format!("{}:read", source.display()),
        ],
        &base,
    );
    assert!(
        start.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let restarted = run(&["restart", "--res", "800x600", "--allow-32bit"], &base);
    assert!(
        restarted.status.success(),
        "restart failed: {}",
        String::from_utf8_lossy(&restarted.stderr)
    );
    let state = json(&restarted.stdout);
    assert_eq!(state["allow_32bit"], true);
    assert_eq!(state["resolution"]["width"], 800);
    assert_eq!(state["grants"].as_array().unwrap().len(), 1);
    assert_eq!(state["grants"][0]["path"], source.to_str().unwrap());

    let out = Path::new(state["paths"]["out"].as_str().unwrap()).to_path_buf();
    let script = format!(
        "cat '{}' > /tmp/out/restart-read\n",
        source.join("f.txt").display()
    );
    fs::write(base.join("in/restart.sh"), script).unwrap();
    assert!(
        run(&["exec", "sh", "/tmp/in/restart.sh"], &base)
            .status
            .success()
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !out.join("restart-read").exists() {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        fs::read_to_string(out.join("restart-read")).unwrap(),
        "restart-data\n"
    );
    stop(&base);
    let _ = fs::remove_dir_all(&source);
}

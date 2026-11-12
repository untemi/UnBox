use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn base() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("unbox-live-{}-{nanos:x}", std::process::id()))
}

fn run(bin: &Path, args: &[&str], base: &Path) -> Output {
    Command::new(bin)
        .args(args)
        .env("AGENT_SANDBOX_BASE", base)
        .output()
        .expect("run unbox")
}

fn json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).expect("valid JSON")
}

fn available(name: &str, args: &[&str]) -> bool {
    Command::new(name)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn approval_bin(base: &Path) -> PathBuf {
    let bin = base.join("bin/unbox");
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_unbox"), &bin).unwrap();
    let dialog = bin.with_file_name("unbox-approval");
    fs::write(&dialog, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&dialog, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn wait_for(path: &Path, needle: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(text) = fs::read_to_string(path)
            && text.contains(needle)
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn stage(base: &Path, name: &str, text: &str) {
    fs::write(base.join("in").join(name), text).unwrap();
}

fn out_file(state: &Value, name: &str) -> PathBuf {
    Path::new(state["paths"]["out"].as_str().unwrap()).join(name)
}

fn grant(bin: &Path, base: &Path, source: &Path, mode: &str) -> Output {
    run(
        bin,
        &["grant", "add", source.to_str().unwrap(), "--mode", mode],
        base,
    )
}

fn revoke(bin: &Path, base: &Path, source: &Path) -> Output {
    run(bin, &["grant", "revoke", source.to_str().unwrap()], base)
}

fn grant_tmpfs_sized(bin: &Path, base: &Path, source: &Path, size_mb: u64) -> Output {
    run(
        bin,
        &[
            "grant",
            "add",
            source.to_str().unwrap(),
            "--mode",
            "tmpfs",
            "--tmpfs-size-mb",
            &size_mb.to_string(),
        ],
        base,
    )
}

#[test]
fn live_grants_modes_revoke_open_file_inotify_git_and_rename() {
    if !available("bwrap", &["--version"])
        || !available("sway", &["--version"])
        || !available("python3", &["--version"])
    {
        eprintln!("skipping: bwrap, sway, or python3 is unavailable");
        return;
    }
    let base = base();
    let source = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap()
        .join(format!(".unbox-live-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&source);
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("f.txt"), "host-data\n").unwrap();
    fs::write(source.join("open.txt"), "open-host\n").unwrap();
    fs::write(source.join("w.txt"), "host\n").unwrap();
    fs::write(source.join("delete.txt"), "delete\n").unwrap();
    let repo = source.join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("file.txt"), "repo\n").unwrap();
    let _ = Command::new("git").args(["init", "-q"]).arg(&repo).status();
    let _ = Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "add", "file.txt"])
        .status();

    let bin = approval_bin(&base);
    let start = run(&bin, &["start", "--res", "640x480"], &base);
    assert!(
        start.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let state = json(&start.stdout);

    // Read grant, write denial, inotify, revoke.
    let grant_read = grant(&bin, &base, &source, "read");
    assert!(
        grant_read.status.success(),
        "read grant failed: {}",
        String::from_utf8_lossy(&grant_read.stderr)
    );
    assert!(
        !fs::read_to_string("/proc/self/mountinfo")
            .unwrap()
            .contains(source.to_str().unwrap()),
        "host mount table was polluted"
    );

    stage(
        &base,
        "read.sh",
        &format!(
            "cat '{}/f.txt' > /tmp/out/read 2>&1\n\
             ls -1 /tmp > /tmp/out/read_tmp\n\
             if echo x 2>/tmp/out/read_write > '{}/f.txt'; then echo wrote > /tmp/out/read_result; else echo denied > /tmp/out/read_result; fi\n\
             echo done > /tmp/out/read_done\n",
            source.display(),
            source.display()
        ),
    );
    assert!(
        run(&bin, &["exec", "sh", "/tmp/in/read.sh"], &base)
            .status
            .success()
    );
    assert!(wait_for(
        &out_file(&state, "read_done"),
        "done",
        Duration::from_secs(5)
    ));
    assert_eq!(
        fs::read_to_string(out_file(&state, "read")).unwrap(),
        "host-data\n"
    );
    let inside_tmp = fs::read_to_string(out_file(&state, "read_tmp")).unwrap();
    assert!(
        !inside_tmp.contains("unbox-grant"),
        "live grant staging leaked into the sandbox: {inside_tmp}"
    );

    // A controller crash must leave the live mount recoverable through the
    // recorded state. Kill an MCP controller with SIGKILL, then revoke below.
    let mut controller = Command::new(&bin)
        .arg("mcp")
        .env("AGENT_SANDBOX_BASE", &base)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn controller");
    {
        use std::io::Write as _;
        let stdin = controller.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{}",
            serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})
        )
        .unwrap();
    }
    controller.kill().expect("kill controller");
    controller.wait().expect("reap controller");
    assert_eq!(
        fs::read_to_string(out_file(&state, "read_result")).unwrap(),
        "denied\n"
    );

    stage(
        &base,
        "inotify.py",
        r#"import ctypes, select, sys
path, out = sys.argv[1], sys.argv[2]
libc = ctypes.CDLL("libc.so.6", use_errno=True)
fd = libc.inotify_init1(0)
libc.inotify_add_watch(fd, path.encode(), 0x100 | 0x80 | 0x40)
open(out, "w").write("ready\n")
r, _, _ = select.select([fd], [], [], 10)
open(out, "a").write("event\n" if r else "timeout\n")
"#,
    );
    stage(
        &base,
        "inotify.sh",
        &format!(
            "python3 /tmp/in/inotify.py '{}' /tmp/out/inotify\n",
            source.display()
        ),
    );
    assert!(
        run(&bin, &["exec", "sh", "/tmp/in/inotify.sh"], &base)
            .status
            .success()
    );
    assert!(wait_for(
        &out_file(&state, "inotify"),
        "ready",
        Duration::from_secs(5)
    ));
    fs::write(source.join("new.txt"), "new\n").unwrap();
    assert!(wait_for(
        &out_file(&state, "inotify"),
        "event",
        Duration::from_secs(12)
    ));

    assert!(revoke(&bin, &base, &source).status.success());
    stage(
        &base,
        "after.sh",
        &format!(
            "cat '{}/f.txt' > /tmp/out/after 2>&1\necho done > /tmp/out/after_done\n",
            source.display()
        ),
    );
    assert!(
        run(&bin, &["exec", "sh", "/tmp/in/after.sh"], &base)
            .status
            .success()
    );
    assert!(wait_for(
        &out_file(&state, "after_done"),
        "done",
        Duration::from_secs(5)
    ));
    assert!(
        !fs::read_to_string(out_file(&state, "after"))
            .unwrap()
            .contains("host-data")
    );

    // Write grant: modify, rename, delete, and git.
    let grant_write = grant(&bin, &base, &source, "write");
    assert!(
        grant_write.status.success(),
        "write grant failed: {}",
        String::from_utf8_lossy(&grant_write.stderr)
    );
    stage(
        &base,
        "write.sh",
        &format!(
            "echo changed > '{}/w.txt'\n\
             mv '{}/w.txt' '{}/moved.txt'\n\
             rm '{}/delete.txt'\n\
             git -C '{}/repo' add file.txt > /tmp/out/git_status 2>&1\n\
             git -C '{}/repo' status --short >> /tmp/out/git_status 2>&1\n\
             echo done > /tmp/out/write_done\n",
            source.display(),
            source.display(),
            source.display(),
            source.display(),
            source.display(),
            source.display()
        ),
    );
    assert!(
        run(&bin, &["exec", "sh", "/tmp/in/write.sh"], &base)
            .status
            .success()
    );
    assert!(wait_for(
        &out_file(&state, "write_done"),
        "done",
        Duration::from_secs(8)
    ));
    assert_eq!(
        fs::read_to_string(source.join("moved.txt")).unwrap(),
        "changed\n"
    );
    assert!(!source.join("w.txt").exists());
    assert!(!source.join("delete.txt").exists());
    let git_status = fs::read_to_string(out_file(&state, "git_status")).unwrap();
    assert!(
        git_status.contains("file.txt"),
        "git status did not see the repo: {git_status}"
    );
    assert!(revoke(&bin, &base, &source).status.success());

    // Tmpfs grant: host unchanged.
    fs::write(source.join("w.txt"), "host-tmp\n").unwrap();
    let grant_tmpfs = grant(&bin, &base, &source, "tmpfs");
    assert!(
        grant_tmpfs.status.success(),
        "tmpfs grant failed: {}",
        String::from_utf8_lossy(&grant_tmpfs.stderr)
    );
    stage(
        &base,
        "tmp.sh",
        &format!(
            "echo temp > '{}/w.txt'\ncat '{}/w.txt' > /tmp/out/tmp_read\necho done > /tmp/out/tmp_done\n",
            source.display(),
            source.display()
        ),
    );
    assert!(
        run(&bin, &["exec", "sh", "/tmp/in/tmp.sh"], &base)
            .status
            .success()
    );
    assert!(wait_for(
        &out_file(&state, "tmp_done"),
        "done",
        Duration::from_secs(5)
    ));
    assert_eq!(
        fs::read_to_string(out_file(&state, "tmp_read")).unwrap(),
        "temp\n"
    );
    assert_eq!(
        fs::read_to_string(source.join("w.txt")).unwrap(),
        "host-tmp\n"
    );
    assert!(revoke(&bin, &base, &source).status.success());

    // Tmpfs size is configurable and persisted in the grant state.
    let sized = grant_tmpfs_sized(&bin, &base, &source, 1024);
    assert!(
        sized.status.success(),
        "sized tmpfs grant failed: {}",
        String::from_utf8_lossy(&sized.stderr)
    );
    let state_now: Value =
        serde_json::from_slice(&fs::read(base.join("session.json")).unwrap()).unwrap();
    assert_eq!(
        state_now["grants"][0]["tmpfs_size_mb"],
        serde_json::json!(1024)
    );
    assert!(revoke(&bin, &base, &source).status.success());

    // Open file survives revoke.
    assert!(grant(&bin, &base, &source, "read").status.success());
    stage(
        &base,
        "open.sh",
        &format!(
            "exec 3< '{}/open.txt'\n\
             echo opened > /tmp/out/open_opened\n\
             sleep 3\n\
             cat <&3 > /tmp/out/open_read 2>&1\n\
             echo done > /tmp/out/open_done\n",
            source.display()
        ),
    );
    assert!(
        run(&bin, &["exec", "sh", "/tmp/in/open.sh"], &base)
            .status
            .success()
    );
    assert!(wait_for(
        &out_file(&state, "open_opened"),
        "opened",
        Duration::from_secs(5)
    ));
    assert!(revoke(&bin, &base, &source).status.success());
    assert!(wait_for(
        &out_file(&state, "open_done"),
        "done",
        Duration::from_secs(6)
    ));
    assert_eq!(
        fs::read_to_string(out_file(&state, "open_read")).unwrap(),
        "open-host\n"
    );

    let stopped = run(&bin, &["stop"], &base);
    assert!(stopped.status.success());
    let _ = fs::remove_dir_all(&base);
    let _ = fs::remove_dir_all(&source);
}

#[test]
fn live_batch_request_applies_every_path() {
    if !available("bwrap", &["--version"]) || !available("sway", &["--version"]) {
        eprintln!("skipping: bwrap or sway is unavailable");
        return;
    }
    let base = base();
    let stamp = format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
    let path_a = home.join(format!(".unbox-live-batch-a-{stamp}"));
    let path_b = home.join(format!(".unbox-live-batch-b-{stamp}"));
    fs::create_dir_all(&path_a).unwrap();
    fs::create_dir_all(&path_b).unwrap();
    fs::write(path_a.join("a.txt"), "batch-a\n").unwrap();
    fs::write(path_b.join("b.txt"), "batch-b\n").unwrap();

    let bin = approval_bin(&base);
    let start = run(&bin, &["start", "--res", "640x480"], &base);
    assert!(
        start.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );

    let mut child = Command::new(&bin)
        .arg("mcp")
        .env("AGENT_SANDBOX_BASE", &base)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut id = 0u64;
    let mut call = |method: &str, params: Value| -> Value {
        id += 1;
        writeln!(
            stdin,
            "{}",
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            })
        )
        .unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).expect("response");
        serde_json::from_str(&line).expect("json response")
    };
    call("initialize", serde_json::json!({}));

    let response = call(
        "tools/call",
        serde_json::json!({
            "name": "request_access",
            "arguments": {
                "paths": [
                    {"path": path_a.display().to_string(), "mode": "read", "reason": "batch a"},
                    {"path": path_b.display().to_string(), "mode": "read", "reason": "batch b"}
                ]
            }
        }),
    );
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("request_access text");
    let value: Value = serde_json::from_str(text).expect("request_access json");
    assert_eq!(value["decision"], "approved", "{value}");
    assert_eq!(value["appliedCount"], 2, "{value}");
    assert_eq!(value["allApplied"], true, "{value}");
    assert_eq!(value["skippedCount"], 0, "{value}");
    assert_eq!(value["failedCount"], 0, "{value}");

    let response = call(
        "tools/call",
        serde_json::json!({"name": "grants", "arguments": {}}),
    );
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("grants text");
    let value: Value = serde_json::from_str(text).expect("grants json");
    let paths: Vec<&str> = value["grants"]
        .as_array()
        .expect("grants array")
        .iter()
        .filter_map(|grant| grant["path"].as_str())
        .collect();
    assert!(paths.contains(&path_a.to_str().unwrap()), "{value}");
    assert!(paths.contains(&path_b.to_str().unwrap()), "{value}");

    drop(call);
    drop(stdin);
    let _ = child.wait();
    let stopped = run(&bin, &["stop"], &base);
    assert!(
        stopped.status.success(),
        "stop failed: {}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    let _ = fs::remove_dir_all(&base);
    let _ = fs::remove_dir_all(&path_a);
    let _ = fs::remove_dir_all(&path_b);
}

#[test]
fn live_batch_request_applies_only_selected_paths() {
    if !available("bwrap", &["--version"])
        || !available("sway", &["--version"])
        || !available("python3", &["--version"])
    {
        eprintln!("skipping: bwrap, sway, or python3 is unavailable");
        return;
    }
    let base = base();
    let stamp = format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
    let path_a = home.join(format!(".unbox-live-select-a-{stamp}"));
    let path_b = home.join(format!(".unbox-live-select-b-{stamp}"));
    fs::create_dir_all(&path_a).unwrap();
    fs::create_dir_all(&path_b).unwrap();

    let bin = approval_bin(&base);
    let dialog = base.join("bin/unbox-approval");
    fs::write(
        &dialog,
        "#!/bin/sh\n\
         python3 - \"$@\" <<'PY'\n\
         import json, sys\n\
         args = sys.argv[1:]\n\
         req = json.load(open(args[args.index('--requests-file') + 1]))\n\
         sel = args[args.index('--selection-file') + 1]\n\
         json.dump([req[0]['id']], open(sel, 'w'))\n\
         PY\n\
         exit 0\n",
    )
    .unwrap();
    fs::set_permissions(&dialog, fs::Permissions::from_mode(0o755)).unwrap();

    let start = run(&bin, &["start", "--res", "640x480"], &base);
    assert!(
        start.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );

    let mut child = Command::new(&bin)
        .arg("mcp")
        .env("AGENT_SANDBOX_BASE", &base)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut id = 0u64;
    let mut call = |method: &str, params: Value| -> Value {
        id += 1;
        writeln!(
            stdin,
            "{}",
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            })
        )
        .unwrap();
        stdin.flush().unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).expect("response");
        serde_json::from_str(&line).expect("json response")
    };
    call("initialize", serde_json::json!({}));

    let response = call(
        "tools/call",
        serde_json::json!({
            "name": "request_access",
            "arguments": {
                "paths": [
                    {"path": path_a.display().to_string(), "mode": "read", "reason": "first"},
                    {"path": path_b.display().to_string(), "mode": "read", "reason": "second"}
                ]
            }
        }),
    );
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("request_access text");
    let value: Value = serde_json::from_str(text).expect("request_access json");
    assert_eq!(value["decision"], "approved", "{value}");
    assert_eq!(value["appliedCount"], 1, "{value}");
    assert_eq!(value["skippedCount"], 1, "{value}");
    assert_eq!(value["allApplied"], false, "{value}");
    assert_eq!(
        value["requests"][0]["path"].as_str().unwrap(),
        path_a.to_str().unwrap()
    );
    assert_eq!(value["requests"][0]["applied"], true, "{value}");
    assert_eq!(value["requests"][1]["applied"], false, "{value}");
    assert_eq!(value["requests"][1]["status"], "denied", "{value}");

    let response = call(
        "tools/call",
        serde_json::json!({"name": "grants", "arguments": {}}),
    );
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .expect("grants text");
    let value: Value = serde_json::from_str(text).expect("grants json");
    let paths: Vec<&str> = value["grants"]
        .as_array()
        .expect("grants array")
        .iter()
        .filter_map(|grant| grant["path"].as_str())
        .collect();
    assert!(paths.contains(&path_a.to_str().unwrap()), "{value}");
    assert!(!paths.contains(&path_b.to_str().unwrap()), "{value}");

    drop(call);
    drop(stdin);
    let _ = child.wait();
    let stopped = run(&bin, &["stop"], &base);
    assert!(
        stopped.status.success(),
        "stop failed: {}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    let _ = fs::remove_dir_all(&base);
    let _ = fs::remove_dir_all(&path_a);
    let _ = fs::remove_dir_all(&path_b);
}

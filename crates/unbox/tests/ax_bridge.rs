use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn base() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("unbox-ax-{}-{nanos:x}", std::process::id()))
}

fn available(name: &str, args: &[&str]) -> bool {
    Command::new(name)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn run(args: &[&str], base: &Path) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_unbox"))
        .args(args)
        .env("AGENT_SANDBOX_BASE", base)
        .output()
        .expect("run unbox")
}

fn call_observe(base: &Path) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_unbox"))
        .arg("mcp")
        .env("AGENT_SANDBOX_BASE", base)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("mcp");
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{}",
            serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})
        )
        .unwrap();
        writeln!(stdin, "{}", serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"observe","arguments":{"image":"none"}}})).unwrap();
    }
    child.stdin.take();
    let output = child.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let response: Value = text
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .find(|value: &Value| value["id"] == 2)
        .expect("observe response");
    let tree = response["result"]["content"][0]["text"].as_str().unwrap();
    assert!(tree.starts_with("window "), "observe output: {text}");
}

fn connect(path: &Path) -> UnixStream {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(stream) = UnixStream::connect(path) {
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            return stream;
        }
        assert!(Instant::now() < deadline, "socket did not accept");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn line(stream: &UnixStream) -> Value {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut text = String::new();
    reader.read_line(&mut text).unwrap();
    serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!(text))
}

#[test]
fn bridge_survives_bad_json_and_abrupt_disconnects() {
    if !available("bwrap", &["--version"])
        || !available("sway", &["--version"])
        || !available("zenity", &["--version"])
    {
        eprintln!("skipping: bwrap, sway, or zenity is unavailable");
        return;
    }
    let base = base();
    let start = run(&["start", "--res", "800x600"], &base);
    assert!(start.status.success());
    let launch = run(
        &["exec", "zenity --entry --title 'AX Junk' --text 'Value:'"],
        &base,
    );
    assert!(launch.status.success());
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let windows = run(&["windows"], &base);
        if windows.status.success() && String::from_utf8_lossy(&windows.stdout).contains("AX Junk")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    call_observe(&base);

    let state: Value =
        serde_json::from_slice(&fs::read(base.join("session.json")).unwrap()).unwrap();
    let socket = Path::new(state["run"].as_str().unwrap()).join("ax.sock");
    assert!(socket.exists(), "bridge socket is missing");
    let mode = fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "bridge socket must be 0600");

    let mut first = connect(&socket);
    first.write_all(b"{not json}\n").unwrap();
    first.flush().unwrap();
    let response = line(&first);
    assert_eq!(response["error"], "bad json");
    first.write_all(b"{\"cmd\":\"ping\"}\n").unwrap();
    first.flush().unwrap();
    assert_eq!(line(&first)["ok"], true);
    let huge = format!("{}\n", "x".repeat(1024 * 1024 + 10));
    first.write_all(huge.as_bytes()).unwrap();
    first.flush().unwrap();
    let response = line(&first);
    assert_eq!(response["error"], "request too large");
    drop(first);

    let mut second = connect(&socket);
    second.write_all(b"{\"cmd\":\"ping\"}\n").unwrap();
    second.flush().unwrap();
    assert_eq!(line(&second)["ok"], true);
    second.shutdown(Shutdown::Both).unwrap();
    drop(second);

    let mut third = connect(&socket);
    third
        .write_all(b"{\"cmd\":\"snapshot\",\"max_nodes\":5}\n")
        .unwrap();
    third.flush().unwrap();
    let response = line(&third);
    assert_eq!(response["ok"], true, "snapshot: {response}");
    assert!(
        response["rows"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
    );
    drop(third);

    let mut fourth = connect(&socket);
    fourth
        .write_all(
            b"{\"cmd\":\"snapshot\",\"window\":\"AX Junk\",\"query\":\"Value\",\"bounds\":true}\n",
        )
        .unwrap();
    fourth.flush().unwrap();
    let response = line(&fourth);
    assert_eq!(response["ok"], true, "bounds snapshot: {response}");
    let row = response["rows"]
        .as_array()
        .and_then(|rows| rows.first())
        .expect("bounds row");
    assert!(
        row["bounds"]
            .as_array()
            .is_some_and(|bounds| bounds.len() == 4),
        "bounds row: {row}"
    );
    fourth
        .write_all(b"{\"cmd\":\"action\",\"ref\":\"stale\",\"action\":\"click\"}\n")
        .unwrap();
    fourth.flush().unwrap();
    let response = line(&fourth);
    assert_eq!(response["ok"], false);
    assert!(
        response["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("stale_ref"))
    );
    drop(fourth);

    let _ = run(&["stop"], &base);
    let _ = fs::remove_dir_all(base);
}

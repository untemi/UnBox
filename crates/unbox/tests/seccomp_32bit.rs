use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn base() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("unbox-seccomp-{}-{nanos:x}", std::process::id()))
}

fn run(args: &[&str], base: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_unbox"))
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

fn compile(source: &str, output: &Path) -> bool {
    let source_path = output.with_extension("c");
    fs::write(&source_path, source).unwrap();
    let status = Command::new("cc")
        .args(["-m32", "-O0", "-o"])
        .arg(output)
        .arg(&source_path)
        .status();
    status.is_ok_and(|status| status.success())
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

fn out_file(state: &Value, name: &str) -> PathBuf {
    Path::new(state["paths"]["out"].as_str().unwrap()).join(name)
}

#[test]
fn seccomp_32bit_default_kill_and_allow_mode() {
    if !available("bwrap", &["--version"]) || !available("sway", &["--version"]) {
        eprintln!("skipping: bwrap or sway is unavailable");
        return;
    }
    let base = base();
    fs::create_dir_all(&base).unwrap();
    let test32 = base.join("test32");
    let ptrace32 = base.join("ptrace32");
    if !compile("int main(void) { return 0; }\n", &test32) {
        eprintln!("skipping: cc -m32 is unavailable");
        let _ = fs::remove_dir_all(base);
        return;
    }
    let ptrace_source = r#"
#include <errno.h>
#include <stdio.h>
#include <sys/ptrace.h>
int main(void) {
    long r = ptrace(PTRACE_TRACEME, 0, 0, 0);
    printf("ptrace=%ld errno=%d\n", r, errno);
    return 0;
}
"#;
    assert!(compile(ptrace_source, &ptrace32), "compile ptrace32");

    let start = run(&["start", "--res", "640x480"], &base);
    assert!(
        start.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let state = json(&start.stdout);
    fs::copy(&test32, base.join("in/test32")).unwrap();
    fs::write(
        base.join("in/default.sh"),
        "/tmp/in/test32\necho \"test32=$?\" > /tmp/out/default\n",
    )
    .unwrap();
    assert!(
        run(&["exec", "sh", "/tmp/in/default.sh"], &base)
            .status
            .success()
    );
    assert!(wait_for(
        &out_file(&state, "default"),
        "test32=",
        Duration::from_secs(5)
    ));
    assert_eq!(
        fs::read_to_string(out_file(&state, "default"))
            .unwrap()
            .trim(),
        "test32=159"
    );
    assert!(run(&["stop"], &base).status.success());

    let start = run(&["start", "--res", "640x480", "--allow-32bit"], &base);
    assert!(
        start.status.success(),
        "allow start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let state = json(&start.stdout);
    fs::copy(&test32, base.join("in/test32")).unwrap();
    fs::copy(&ptrace32, base.join("in/ptrace32")).unwrap();
    fs::write(
        base.join("in/allow.sh"),
        "/tmp/in/test32\necho \"test32=$?\" > /tmp/out/allow\n/tmp/in/ptrace32 > /tmp/out/ptrace 2>&1\necho \"ptrace=$?\" >> /tmp/out/allow\n",
    )
    .unwrap();
    assert!(
        run(&["exec", "sh", "/tmp/in/allow.sh"], &base)
            .status
            .success()
    );
    assert!(wait_for(
        &out_file(&state, "allow"),
        "ptrace=",
        Duration::from_secs(5)
    ));
    let allow = fs::read_to_string(out_file(&state, "allow")).unwrap();
    assert!(allow.contains("test32=0"), "allow output: {allow}");
    assert!(allow.contains("ptrace=0"), "allow output: {allow}");
    let ptrace = fs::read_to_string(out_file(&state, "ptrace")).unwrap();
    assert!(
        ptrace.contains("ptrace=-1") && ptrace.contains("errno=1"),
        "ptrace output: {ptrace}"
    );
    assert!(run(&["stop"], &base).status.success());
    let _ = fs::remove_dir_all(base);
}

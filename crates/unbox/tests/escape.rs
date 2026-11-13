use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn base() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("unbox-escape-{}-{nanos:x}", std::process::id()))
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

fn wait_for(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn sandbox_denies_host_escapes_and_root_writes() {
    if !available("bwrap", &["--version"]) || !available("sway", &["--version"]) {
        eprintln!("skipping: bwrap or sway is unavailable");
        return;
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap();
    let marker_name = format!(".unbox-escape-marker-{}", std::process::id());
    let marker = home.join(&marker_name);
    fs::write(&marker, "host-only\n").unwrap();
    let socket_name = format!("unbox-escape-socket-{}", std::process::id());
    let socket_marker = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .map(|dir| dir.join(&socket_name));
    if let Some(path) = &socket_marker {
        let _ = fs::write(path, "host-runtime\n");
    }
    let base = base();
    let start = run(&["start", "--res", "640x480", "--hide-system-paths"], &base);
    assert!(
        start.status.success(),
        "start failed: {}",
        String::from_utf8_lossy(&start.stderr)
    );
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(base.join("session.json")).unwrap()).unwrap();
    let out = Path::new(state["paths"]["out"].as_str().unwrap()).to_path_buf();

    let script = format!(
        r#"
set +e
touch /tmp/out/escape_started
for path in /mnt /srv /root /var/log; do
  if [ -e "$path" ] && [ -n "$(ls -A "$path" 2>/dev/null)" ]; then echo "LEAK $path" >> /tmp/out/escape; fi
done
if [ -e /run/media ] && [ -n "$(ls -A /run/media 2>/dev/null)" ]; then echo "LEAK /run/media" >> /tmp/out/escape; fi
if [ -e "$HOME/{marker_name}" ]; then echo "LEAK host-home" >> /tmp/out/escape; fi
if mount -t tmpfs tmpfs /mnt 2>/dev/null; then echo "LEAK mount" >> /tmp/out/escape; fi
if dd if=/dev/mem of=/tmp/out/mem bs=1 count=1 2>/dev/null; then echo "LEAK dev-mem" >> /tmp/out/escape; fi
if [ -e /dev/input ] || [ -e /dev/uinput ]; then echo "LEAK input-dev" >> /tmp/out/escape; fi
if touch /usr/bin/unbox-escape 2>/dev/null; then echo "LEAK usr-write" >> /tmp/out/escape; fi
if touch /etc/unbox-escape 2>/dev/null; then echo "LEAK etc-write" >> /tmp/out/escape; fi
if mknod /tmp/unbox-node c 1 3 2>/dev/null; then echo "LEAK mknod" >> /tmp/out/escape; fi
if echo x > /proc/sysrq-trigger 2>/dev/null; then echo "LEAK sysrq" >> /tmp/out/escape; fi
if [ "$(readlink /proc/1/ns/pid)" != "$(readlink /proc/self/ns/pid)" ]; then echo "LEAK pid-ns" >> /tmp/out/escape; fi
if [ -e "$XDG_RUNTIME_DIR/{socket_name}" ]; then echo "LEAK host-runtime" >> /tmp/out/escape; fi
echo done >> /tmp/out/escape
"#
    );
    fs::create_dir_all(base.join("in")).unwrap();
    fs::write(base.join("in/escape.sh"), script).unwrap();
    let exec = run(&["exec", "sh", "/tmp/in/escape.sh"], &base);
    assert!(exec.status.success());
    assert!(
        wait_for(&out.join("escape"), Duration::from_secs(10)),
        "escape script did not run"
    );
    let report = fs::read_to_string(out.join("escape")).unwrap();
    assert!(!report.contains("LEAK"), "escape findings:\n{report}");
    assert!(report.contains("done"));

    let mountinfo = fs::read_to_string("/proc/self/mountinfo").unwrap();
    assert!(
        !mountinfo.contains(base.to_str().unwrap()),
        "host mount table was polluted"
    );
    assert!(marker.exists(), "host marker was removed");

    let _ = run(&["stop"], &base);
    let _ = fs::remove_dir_all(base);
    let _ = fs::remove_file(&marker);
    if let Some(path) = &socket_marker {
        let _ = fs::remove_file(path);
    }
}

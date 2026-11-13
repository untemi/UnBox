use std::path::{Path, PathBuf};
use std::process::Command;

fn find_in_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    for entry in std::env::split_paths(&paths) {
        let candidate = entry.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn run_version(tool: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(tool).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let first = text.lines().find(|line| !line.trim().is_empty())?;
    Some(first.trim().to_string())
}

fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let mut numbers = Vec::new();
    let mut current = String::new();
    for character in text.chars() {
        if character.is_ascii_digit() {
            current.push(character);
        } else if !current.is_empty() {
            numbers.push(current.parse::<u64>().ok()?);
            current.clear();
            if numbers.len() == 3 {
                break;
            }
        }
    }
    if numbers.len() < 2 && !current.is_empty() {
        numbers.push(current.parse::<u64>().ok()?);
    }
    while numbers.len() < 3 {
        numbers.push(0);
    }
    Some((numbers[0], numbers[1], numbers[2]))
}

fn at_least(version: (u64, u64, u64), minimum: (u64, u64, u64)) -> bool {
    version >= minimum
}

fn check_tool(name: &str, version_args: &[&str], minimum: Option<(u64, u64, u64)>) -> usize {
    let Some(path) = find_in_path(name) else {
        println!("FAIL {name}: not found");
        return 1;
    };
    if version_args.is_empty() {
        println!("ok   {name}: {}", path.display());
        return 0;
    }
    let version = run_version(name, version_args);
    match version {
        Some(version) => {
            println!("ok   {name}: {} ({version})", path.display());
            if let (Some(minimum), Some(parsed)) = (minimum, parse_version(&version))
                && !at_least(parsed, minimum)
            {
                println!("FAIL {name}: version {version} is older than {minimum:?}");
                return 1;
            }
            0
        }
        None => {
            println!("ok   {name}: {}", path.display());
            0
        }
    }
}

fn check_userns() -> usize {
    let Some(path) = find_in_path("unshare") else {
        println!("FAIL user namespaces: unshare not found");
        return 1;
    };
    let status = Command::new(&path)
        .args(["--user", "--map-root-user", "true"])
        .status();
    match status {
        Ok(status) if status.success() => {
            println!("ok   user namespaces: unprivileged unshare works");
            0
        }
        Ok(status) => {
            println!("FAIL user namespaces: unshare exited with {status}");
            1
        }
        Err(error) => {
            println!("FAIL user namespaces: {error}");
            1
        }
    }
}

fn check_seccomp() -> usize {
    let mut missing = 0;
    match unbox_platform::seccomp::filter_bytes(false) {
        Ok(bytes) => println!("ok   seccomp: x86_64 filter, {} bytes", bytes.len()),
        Err(error) => {
            println!("FAIL seccomp: default filter: {error}");
            missing += 1;
        }
    }
    match unbox_platform::seccomp::filter_bytes(true) {
        Ok(bytes) => println!("ok   seccomp: i386 opt-in filter, {} bytes", bytes.len()),
        Err(error) => {
            println!("FAIL seccomp: 32-bit filter: {error}");
            missing += 1;
        }
    }
    let loaders = ["/lib/ld-linux.so.2", "/lib32/ld-linux.so.2"];
    match loaders.iter().find(|path| Path::new(path).exists()) {
        Some(path) => println!("ok   32-bit loader: {path}"),
        None => println!("info 32-bit loader: not found (32-bit apps unavailable)"),
    }
    missing
}

fn check_cgroups() {
    let controllers = Path::new("/sys/fs/cgroup/cgroup.controllers");
    match std::fs::read_to_string(controllers) {
        Ok(text) => println!("ok   cgroups: controllers [{}]", text.trim()),
        Err(_) => println!("info cgroups: cgroup v2 controllers not readable (deferred)"),
    }
    let subtree = Path::new("/sys/fs/cgroup/cgroup.subtree_control");
    if let Ok(text) = std::fs::read_to_string(subtree) {
        println!("ok   cgroups: subtree [{}]", text.trim());
    }
}

pub fn run() -> anyhow::Result<()> {
    let mut missing = 0;
    let exe = std::env::current_exe()?;
    let approval = exe
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("unbox-approval");
    if approval.is_file() {
        println!("ok   approval dialog: {}", approval.display());
    } else {
        missing += 1;
        println!(
            "FAIL approval dialog: {} (run cargo build --workspace)",
            approval.display()
        );
    }

    missing += check_tool("bwrap", &["--version"], Some((0, 8, 0)));
    missing += check_tool("sway", &["--version"], Some((1, 8, 0)));
    missing += check_tool("dbus-daemon", &["--version"], None);
    missing += check_tool("grim", &["-v"], None);
    missing += check_tool("xkbcli", &["--version"], Some((1, 0, 0)));
    missing += check_tool("xdotool", &["--version"], None);
    missing += check_tool("import", &["-version"], None);
    missing += check_tool("convert", &["-version"], None);
    missing += check_tool("wl-copy", &["-v"], None);
    missing += check_tool("wl-paste", &["-v"], None);
    missing += check_userns();
    missing += check_seccomp();
    check_cgroups();

    if missing > 0 {
        anyhow::bail!("{missing} doctor check(s) failed");
    }
    Ok(())
}

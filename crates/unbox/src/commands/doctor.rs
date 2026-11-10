use std::path::PathBuf;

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

pub fn run() -> anyhow::Result<()> {
    let mut missing = 0;
    let exe = std::env::current_exe()?;
    let approval = exe
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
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
    for tool in [
        "bwrap",
        "sway",
        "dbus-run-session",
        "grim",
        "wtype",
        "wl-copy",
        "wl-paste",
    ] {
        match find_in_path(tool) {
            Some(path) => println!("ok   {tool}: {}", path.display()),
            None => {
                missing += 1;
                println!("FAIL {tool}: not found");
            }
        }
    }
    let bwrap = std::process::Command::new("bwrap")
        .arg("--version")
        .output();
    match bwrap {
        Ok(output) if output.status.success() => {
            print!("{}", String::from_utf8_lossy(&output.stdout));
        }
        _ => println!("FAIL bwrap: could not read version"),
    }
    if missing > 0 {
        anyhow::bail!("{missing} required tool(s) missing");
    }
    Ok(())
}
